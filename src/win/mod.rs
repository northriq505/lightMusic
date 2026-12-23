pub mod art;
pub mod discord;
pub mod dpapi;
pub mod ips;
pub mod log;
pub mod login;
pub mod player;
pub mod settings;
pub mod smtc;
pub mod theme;
pub mod ui;

/// %APPDATA%\lightMusic\, migrating session/config from the old
/// %APPDATA%\NorthriqMusic\ folder on first run (old folder kept).
pub fn data_dir() -> Option<std::path::PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    let base = std::path::PathBuf::from(appdata);
    let new_dir = base.join("lightMusic");
    crate::appdata::ensure_data_dir(&base.join("NorthriqMusic"), &new_dir);
    Some(new_dir)
}

pub fn run() {
    log::install_panic_hook();
    log::log("main: start");
    ui::run();
    log::log("main: exit");
}
