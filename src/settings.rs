//! Settings (a tiny key=value file) and per-user folders, for Windows and Linux.

use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

static ENABLED: AtomicBool = AtomicBool::new(true);
static ALWAYS_PIN: AtomicBool = AtomicBool::new(false);
/// Windows: Space on the desktop icons / Space in a File Explorer window, switched separately (both on by default).
static DESKTOP: AtomicBool = AtomicBool::new(true);
static EXPLORER: AtomicBool = AtomicBool::new(true);
/// Folders open straight in the folder view (skipping the macOS-style folder card).
static DIRECT_FOLDER: AtomicBool = AtomicBool::new(false);
static TEXT_WRAP: AtomicBool = AtomicBool::new(false);
/// Bypass app-defined file, decode, and preview memory limits.
static NO_MEMORY_LIMIT: AtomicBool = AtomicBool::new(false);
/// The folder that was put on the PATH last time (so a moved portable folder replaces the old entry).
static PATH_ENTRY: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// %APPDATA%\quicklook-rs  or  $XDG_CONFIG_HOME/quicklook-rs (~/.config/quicklook-rs)
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let dir = base?.join("quicklook-rs");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// %APPDATA%\quicklook-rs  or  $XDG_DATA_HOME/quicklook-rs (~/.local/share/quicklook-rs)
pub fn data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    let dir = base?.join("quicklook-rs");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn file() -> Option<PathBuf> {
    Some(config_dir()?.join("settings.ini"))
}

pub fn load() {
    let Some(path) = file() else { return };
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let mut have_split_keys = false;
    let mut old_hide_status = false;
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            let on = value.trim() == "true";
            match key.trim() {
                "always_pin" => ALWAYS_PIN.store(on, Ordering::Relaxed),
                "enabled" => ENABLED.store(on, Ordering::Relaxed),
                "enable_desktop" => {
                    DESKTOP.store(on, Ordering::Relaxed);
                    have_split_keys = true;
                }
                "enable_explorer" => {
                    EXPLORER.store(on, Ordering::Relaxed);
                    have_split_keys = true;
                }
                // Older versions kept this here; it is a file of its own now (see `hide_status_bar`).
                "hide_status_bar" => old_hide_status = on,
                "direct_folder" => DIRECT_FOLDER.store(on, Ordering::Relaxed),
                "no_memory_limit" => NO_MEMORY_LIMIT.store(on, Ordering::Relaxed),
                "path_entry" => {
                    if let Ok(mut entry) = PATH_ENTRY.lock() {
                        *entry = value.trim().to_string();
                    }
                }
                _ => {}
            }
        }
    }
    // A settings file from before the two switches existed: "enabled=false" meant everything was off.
    if !have_split_keys && !enabled() {
        DESKTOP.store(false, Ordering::Relaxed);
        EXPLORER.store(false, Ordering::Relaxed);
        ENABLED.store(true, Ordering::Relaxed);
    }
    if old_hide_status {
        set_hide_status_bar(true);
        save(); // drops the old line, so it can't switch the bar off again later
    }
}

fn save() {
    if let Some(path) = file() {
        let text = format!(
            "always_pin={}\nenabled={}\nenable_desktop={}\nenable_explorer={}\ndirect_folder={}\nno_memory_limit={}\npath_entry={}\n",
            always_pin(),
            enabled(),
            desktop_enabled(),
            explorer_enabled(),
            direct_folder(),
            no_memory_limit(),
            path_entry()
        );
        let _ = std::fs::write(path, text);
    }
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// The single on / off switch of the Linux tray menu (Windows has separate desktop / Explorer switches).
#[cfg_attr(windows, allow(dead_code))]
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
    save();
}

pub fn always_pin() -> bool {
    ALWAYS_PIN.load(Ordering::Relaxed)
}

pub fn set_always_pin(on: bool) {
    ALWAYS_PIN.store(on, Ordering::Relaxed);
    save();
}

pub fn desktop_enabled() -> bool {
    DESKTOP.load(Ordering::Relaxed)
}

pub fn set_desktop_enabled(on: bool) {
    DESKTOP.store(on, Ordering::Relaxed);
    save();
}

pub fn explorer_enabled() -> bool {
    EXPLORER.load(Ordering::Relaxed)
}

pub fn set_explorer_enabled(on: bool) {
    EXPLORER.store(on, Ordering::Relaxed);
    save();
}

/// Kept in a file of its own (present = hidden) and read each time: F2 changes it from a preview window, while the
/// tray process rewrites settings.ini from its own copy.
pub fn hide_status_bar() -> bool {
    config_dir().map_or(false, |d| d.join("hide_status_bar").exists())
}

pub fn set_hide_status_bar(on: bool) {
    if let Some(marker) = config_dir().map(|d| d.join("hide_status_bar")) {
        let _ = if on { std::fs::write(marker, b"on") } else { std::fs::remove_file(marker) };
    }
}

pub fn path_entry() -> String {
    PATH_ENTRY.lock().map(|e| e.clone()).unwrap_or_default()
}

pub fn set_path_entry(folder: String) {
    if let Ok(mut entry) = PATH_ENTRY.lock() {
        *entry = folder;
    }
    save();
}

pub fn direct_folder() -> bool {
    DIRECT_FOLDER.load(Ordering::Relaxed)
}

pub fn set_direct_folder(on: bool) {
    DIRECT_FOLDER.store(on, Ordering::Relaxed);
    save();
}

/// "Wrap text" in text previews, remembered between windows. Kept in a file of its own (present = on): the tray
/// process rewrites settings.ini from its own copy, which would undo a change made in a preview window.
pub fn text_wrap() -> bool {
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| {
        let on = config_dir().map_or(false, |d| d.join("text_wrap").exists());
        TEXT_WRAP.store(on, Ordering::Relaxed);
    });
    TEXT_WRAP.load(Ordering::Relaxed)
}

pub fn set_text_wrap(on: bool) {
    text_wrap(); // so a later first read can't undo this
    TEXT_WRAP.store(on, Ordering::Relaxed);
    if let Some(marker) = config_dir().map(|d| d.join("text_wrap")) {
        let _ = if on { std::fs::write(marker, b"on") } else { std::fs::remove_file(marker) };
    }
}

pub fn no_memory_limit() -> bool {
    NO_MEMORY_LIMIT.load(Ordering::Relaxed)
}

pub fn set_no_memory_limit(on: bool) {
    NO_MEMORY_LIMIT.store(on, Ordering::Relaxed);
    save();
}
