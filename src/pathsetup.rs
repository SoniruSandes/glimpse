//! Makes the `previewer` command work from any terminal without an installer.
//!
//! On every start the app puts its own folder on the user's PATH, silently and without any setting or prompt, so a
//! portable copy sets itself up on its first launch:
//!
//! * Windows: the folder is appended to the *user* `Path` (`HKCU\Environment`, no administrator needed) and running
//!   programs are told about the change. Terminals that were already open must be reopened to see it.
//! * Linux: `previewer` and `quicklook` are linked into `~/.local/bin` (normally on the PATH).
//!
//! If the portable folder is moved, the next start replaces the old entry with the new place.

use std::path::Path;

use crate::settings;

/// Put this folder on the PATH. Errors are ignored: a read-only profile must not stop the app.
pub fn apply() {
    let Some(dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) else { return };
    let dir_text = dir.to_string_lossy().to_string();
    let old = settings::path_entry();
    platform::add(&dir, &old);
    if old != dir_text {
        settings::set_path_entry(dir_text);
    }
}

#[cfg(windows)]
mod platform {
    use std::path::Path;

    use winreg::{
        enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ},
        RegKey, RegValue,
    };

    fn decode(bytes: &[u8]) -> String {
        let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units).trim_end_matches('\0').to_string()
    }

    fn encode(text: &str) -> Vec<u8> {
        text.encode_utf16().chain(std::iter::once(0)).flat_map(|u| u.to_le_bytes()).collect()
    }

    /// Same folder? (case-insensitive, ignoring a trailing backslash and quotes)
    fn same(a: &str, b: &str) -> bool {
        let clean = |s: &str| s.trim().trim_matches('"').trim_end_matches(['\\', '/']).to_lowercase();
        clean(a) == clean(b)
    }

    /// Read the user's Path, let `edit` change the list of folders, write it back if it changed.
    fn edit_path(edit: impl FnOnce(&mut Vec<String>)) {
        let env = match RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE) {
            Ok(key) => key,
            Err(_) => return,
        };
        // Keep the value's type: the user's Path often holds %VARIABLES%, which only REG_EXPAND_SZ expands.
        let (text, expand) = match env.get_raw_value("Path") {
            Ok(value) => (decode(&value.bytes[..]), matches!(value.vtype, REG_EXPAND_SZ)),
            Err(_) => (String::new(), true),
        };
        let mut folders: Vec<String> = text.split(';').filter(|s| !s.trim().is_empty()).map(str::to_string).collect();
        let before = folders.clone();
        edit(&mut folders);
        if folders == before {
            return;
        }
        let joined = folders.join(";");
        let vtype = if expand { REG_EXPAND_SZ } else { winreg::enums::REG_SZ };
        let value = RegValue { bytes: encode(&joined).into(), vtype };
        if env.set_raw_value("Path", &value).is_ok() {
            broadcast();
        }
    }

    /// Tell Explorer and other programs that the environment changed, so programs started from now on see the new Path.
    fn broadcast() {
        #[link(name = "user32")]
        extern "system" {
            fn SendMessageTimeoutW(hwnd: isize, msg: u32, wparam: usize, lparam: isize, flags: u32, timeout: u32, result: *mut usize) -> isize;
        }
        const HWND_BROADCAST: isize = 0xffff;
        const WM_SETTINGCHANGE: u32 = 0x001A;
        const SMTO_ABORTIFHUNG: u32 = 0x0002;
        let name: Vec<u16> = "Environment".encode_utf16().chain(std::iter::once(0)).collect();
        let mut result = 0usize;
        unsafe {
            SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, name.as_ptr() as isize, SMTO_ABORTIFHUNG, 2000, &mut result);
        }
    }

    pub fn add(dir: &Path, old: &str) {
        let here = dir.to_string_lossy().to_string();
        edit_path(|folders| {
            // The portable folder was moved: drop the place we added last time.
            if !old.is_empty() && !same(old, &here) {
                folders.retain(|f| !same(f, old));
            }
            if !folders.iter().any(|f| same(f, &here)) {
                folders.push(here.clone());
            }
        });
    }

}

#[cfg(not(windows))]
mod platform {
    use std::path::{Path, PathBuf};

    const NAMES: [&str; 2] = ["previewer", "quicklook"];

    fn bin_dir() -> Option<PathBuf> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
        Some(PathBuf::from(home).join(".local/bin"))
    }

    pub fn add(dir: &Path, old: &str) {
        let Some(bin) = bin_dir() else { return };
        let _ = std::fs::create_dir_all(&bin);
        for name in NAMES {
            let (target, link) = (dir.join(name), bin.join(name));
            if !target.is_file() {
                continue;
            }
            match std::fs::symlink_metadata(&link) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    // Ours (now or from the folder it lived in before)? Point it at the current copy.
                    let pointing = std::fs::read_link(&link).unwrap_or_default();
                    let stale = !old.is_empty() && pointing.starts_with(old);
                    if pointing == target {
                        continue;
                    }
                    if stale || pointing.starts_with(dir) || !pointing.exists() {
                        let _ = std::fs::remove_file(&link);
                    } else {
                        continue; // somebody else's link: leave it
                    }
                }
                Ok(_) => continue, // a real file with that name: leave it
                Err(_) => {}
            }
            let _ = std::os::unix::fs::symlink(&target, &link);
        }
    }
}
