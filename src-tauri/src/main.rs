#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(desktop)]
    if std::env::args().nth(1).as_deref() == Some("--mcp") {
        return kopir_lib::run_mcp();
    }
    kopir_lib::run();
}
