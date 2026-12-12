//! Всё, что приходит по сети как имя файла, считается враждебным.

use std::path::{Path, PathBuf};

const MAX_DEPTH: usize = 64;
const MAX_COMPONENT_BYTES: usize = 200;

/// Превращает путь из сети в безопасный относительный путь или отказывает.
pub fn safe_rel_path(raw: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    let mut depth = 0;
    for part in raw.split(['/', '\\']) {
        if part == ".." {
            return None;
        }
        if part.is_empty() || part == "." {
            continue;
        }
        depth += 1;
        if depth > MAX_DEPTH {
            return None;
        }
        out.push(safe_name(part)?);
    }
    if depth == 0 {
        return None;
    }
    Some(out)
}

/// Одно имя: без разделителей, управляющих символов и того, что Windows трактует особо
/// (двоеточие — это NTFS-поток, CON/NUL — устройства, точки в конце молча отрезаются).
pub fn safe_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim_end_matches(['.', ' ']).trim_start_matches(' ');
    if trimmed.is_empty() {
        return None;
    }
    let stem = trimmed.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    let mut name = if reserved { format!("_{trimmed}") } else { trimmed.to_string() };
    if name.len() > MAX_COMPONENT_BYTES {
        let keep_ext = Path::new(&name).extension().map(|e| e.to_string_lossy().to_string()).filter(|e| e.len() < 20);
        let mut cut = MAX_COMPONENT_BYTES - keep_ext.as_ref().map_or(0, |e| e.len() + 1);
        while !name.is_char_boundary(cut) {
            cut -= 1;
        }
        name.truncate(cut);
        if let Some(e) = keep_ext {
            name.push('.');
            name.push_str(&e);
        }
    }
    Some(name)
}

/// `отчёт.pdf` → `отчёт (1).pdf`, если имя занято.
pub fn unique_path(p: &Path) -> PathBuf {
    if !p.exists() && !part_of(p).exists() {
        return p.to_path_buf();
    }
    let parent = p.parent().unwrap_or(Path::new(""));
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = p.extension().map(|s| s.to_string_lossy().to_string());
    for i in 1..100_000 {
        let name = match &ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let c = parent.join(name);
        if !c.exists() && !part_of(&c).exists() {
            return c;
        }
    }
    p.to_path_buf()
}

/// Свободное имя для папки пачки: `2026-12-13 14-05-32`, при совпадении `… (1)`.
/// Двоеточий нет: Windows их в именах не допускает.
pub fn batch_dir(base: &Path) -> PathBuf {
    unique_path(&base.join(chrono::Local::now().format("%Y-%m-%d %H-%M-%S").to_string()))
}

pub fn part_of(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(".kopirpart");
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traversal_is_refused() {
        for bad in ["..", "../x", "a/../../x", "a\\..\\..\\x", "/", "", "./", "..\\windows\\system32"] {
            assert!(safe_rel_path(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn absolute_paths_stay_inside() {
        let p = safe_rel_path("/etc/passwd").unwrap();
        assert!(p.is_relative());
        assert_eq!(p, PathBuf::from("etc").join("passwd"));
        let w = safe_rel_path("C:\\Windows\\win.ini").unwrap();
        assert!(w.is_relative());
        assert_eq!(w.components().next().unwrap().as_os_str(), "C_");
    }

    #[test]
    fn windows_specials() {
        assert_eq!(safe_name("CON").unwrap(), "_CON");
        assert_eq!(safe_name("nul.txt").unwrap(), "_nul.txt");
        assert_eq!(safe_name("com1").unwrap(), "_com1");
        assert_eq!(safe_name("console.txt").unwrap(), "console.txt");
        assert_eq!(safe_name("a.txt:evil").unwrap(), "a.txt_evil");
        assert_eq!(safe_name("name. . ").unwrap(), "name");
        assert!(safe_name("...").is_none());
        assert!(safe_name("  ").is_none());
    }

    #[test]
    fn long_names_keep_extension_and_utf8() {
        let n = safe_name(&format!("{}.pdf", "я".repeat(300))).unwrap();
        assert!(n.len() <= 200);
        assert!(n.ends_with(".pdf"));
    }

    #[test]
    fn depth_is_limited() {
        assert!(safe_rel_path(&"a/".repeat(65)).is_none());
    }
}
