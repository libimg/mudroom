#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![forbid(unsafe_code)]

fn main() {
    if let Err(err) = mudroom_desktop::run() {
        eprintln!("mudroom-desktop error: {err:#}");
        std::process::exit(1);
    }
}
