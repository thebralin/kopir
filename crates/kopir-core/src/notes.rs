//! Заметки синхронизируются между доверенными устройствами.
//! У каждой версии есть список предков: если новая версия знает нашу — это перемотка,
//! если обе разошлись — конфликт, проигравшая копия сохраняется отдельной заметкой.
//! ID копии детерминирован, поэтому все устройства приходят к одному состоянию.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_HISTORY: usize = 128;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    pub id: String,
    pub title: String,
    pub body: String,
    pub updated_at: u64,
    pub author: String,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub history: Vec<String>,
}

impl Note {
    pub fn hash(&self) -> String {
        let mut h = blake3::Hasher::new();
        h.update(self.title.as_bytes());
        h.update(&[0]);
        h.update(self.body.as_bytes());
        h.update(&[self.deleted as u8]);
        h.finalize().to_hex()[..16].to_string()
    }

    fn push_history(&mut self, hash: String) {
        if !self.history.contains(&hash) {
            self.history.push(hash);
        }
        if self.history.len() > MAX_HISTORY {
            let cut = self.history.len() - MAX_HISTORY;
            self.history.drain(..cut);
        }
    }
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct NotesDb {
    pub notes: BTreeMap<String, Note>,
}

impl NotesDb {
    /// Локальная правка. Возвращает новую версию, если содержимое изменилось.
    pub fn edit(&mut self, id: &str, title: &str, body: &str, deleted: bool, author: &str, now: u64) -> Option<Note> {
        let note = match self.notes.get(id) {
            Some(old) => {
                let mut n = old.clone();
                let old_hash = old.hash();
                n.title = title.to_string();
                n.body = body.to_string();
                n.deleted = deleted;
                if n.hash() == old_hash {
                    return None;
                }
                n.push_history(old_hash);
                n.updated_at = now.max(old.updated_at + 1);
                n.author = author.to_string();
                n
            }
            None => Note {
                id: id.to_string(),
                title: title.to_string(),
                body: body.to_string(),
                updated_at: now,
                author: author.to_string(),
                deleted,
                history: vec![],
            },
        };
        self.notes.insert(id.to_string(), note.clone());
        Some(note)
    }

    /// Слияние чужой версии. Возвращает заметки, которые у нас изменились.
    pub fn merge(&mut self, incoming: Note) -> Vec<Note> {
        let Some(local) = self.notes.get(&incoming.id).cloned() else {
            self.notes.insert(incoming.id.clone(), incoming.clone());
            return vec![incoming];
        };
        let (lh, ih) = (local.hash(), incoming.hash());
        if lh == ih || local.history.contains(&ih) {
            return vec![];
        }
        if incoming.history.contains(&lh) {
            self.notes.insert(incoming.id.clone(), incoming.clone());
            return vec![incoming];
        }

        // Правки разошлись: побеждает более свежая, проигравшая не пропадает.
        let local_wins = (local.updated_at, &local.author, &lh) > (incoming.updated_at, &incoming.author, &ih);
        let (mut winner, loser, loser_hash) = if local_wins { (local, incoming, ih) } else { (incoming, local, lh) };
        winner.push_history(loser_hash.clone());
        let mut changed = vec![winner.clone()];
        self.notes.insert(winner.id.clone(), winner.clone());

        if !loser.deleted {
            let copy_id = format!("c-{}", &blake3::hash(format!("{}:{}", loser.id, loser_hash).as_bytes()).to_hex()[..24]);
            if !self.notes.contains_key(&copy_id) {
                let copy = Note {
                    id: copy_id.clone(),
                    title: format!("{} (конфликт)", if loser.title.is_empty() { "Без названия" } else { &loser.title }),
                    body: loser.body,
                    updated_at: loser.updated_at,
                    author: loser.author,
                    deleted: false,
                    history: vec![],
                };
                self.notes.insert(copy_id, copy.clone());
                changed.push(copy);
            }
        }
        changed
    }

    pub fn all(&self) -> Vec<Note> {
        self.notes.values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_with(n: &Note) -> NotesDb {
        let mut d = NotesDb::default();
        d.notes.insert(n.id.clone(), n.clone());
        d
    }

    #[test]
    fn fast_forward_through_many_edits() {
        let mut a = NotesDb::default();
        let base = a.edit("n", "t", "v1", false, "A", 1).unwrap();
        let mut b = db_with(&base);
        a.edit("n", "t", "v2", false, "A", 2);
        let v3 = a.edit("n", "t", "v3", false, "A", 3).unwrap();
        assert_eq!(b.merge(v3.clone()).len(), 1);
        assert_eq!(b.notes["n"].body, "v3");
        assert!(b.merge(base).is_empty(), "старая версия не откатывает новую");
        assert_eq!(b.notes["n"].body, "v3");
    }

    #[test]
    fn concurrent_edits_converge_and_keep_both() {
        let mut a = NotesDb::default();
        let base = a.edit("n", "t", "v1", false, "A", 1).unwrap();
        let mut b = db_with(&base);
        let va = a.edit("n", "t", "от A", false, "A", 10).unwrap();
        let vb = b.edit("n", "t", "от B", false, "B", 20).unwrap();
        a.merge(vb);
        b.merge(va);
        assert_eq!(a.notes["n"].body, "от B");
        assert_eq!(b.notes["n"].body, "от B");
        assert_eq!(a.notes.len(), 2);
        assert_eq!(a.notes, b.notes.clone().into_iter().map(|(k, v)| (k, v)).collect::<BTreeMap<_, _>>().into_iter().map(|(k, mut v)| {
            v.history = a.notes[&k].history.clone();
            (k, v)
        }).collect());
        let copy = a.notes.values().find(|n| n.id != "n").unwrap();
        assert_eq!(copy.body, "от A");
        // Повторное слияние ничего не меняет.
        let again = b.notes["n"].clone();
        assert!(a.merge(again).is_empty());
    }

    #[test]
    fn delete_beats_stale_edit_only_by_time() {
        let mut a = NotesDb::default();
        let base = a.edit("n", "t", "v1", false, "A", 1).unwrap();
        let mut b = db_with(&base);
        let del = a.edit("n", "t", "v1", true, "A", 5).unwrap();
        let ed = b.edit("n", "t", "правка", false, "B", 3).unwrap();
        a.merge(ed);
        b.merge(del);
        assert!(a.notes["n"].deleted && b.notes["n"].deleted);
        assert!(a.notes.values().any(|n| n.body == "правка" && !n.deleted), "правка не потеряна");
    }
}
