//! "Open with <program>" in the title bar: the Adobe and Microsoft Office programs installed on this PC.
//! The button only exists when the program for the file's type is found (Windows; nothing elsewhere).

use std::path::{Path, PathBuf};

/// The program that opens `path` and its short name for the button ("Photoshop 2026", "Word").
pub fn for_file(path: &Path) -> Option<(PathBuf, String)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    find(&ext)
}

#[cfg(not(windows))]
fn find(_ext: &str) -> Option<(PathBuf, String)> {
    None
}

#[cfg(windows)]
enum App {
    /// Folder prefix under `Program Files\Adobe`, and where the program sits inside that folder.
    Adobe(&'static str, &'static [&'static str]),
    /// Registered program name (App Paths) and the name shown.
    Office(&'static str, &'static str),
}

#[cfg(windows)]
fn app_for(ext: &str) -> Option<App> {
    Some(match ext {
        "psd" | "psb" | "psdt" => App::Adobe("Adobe Photoshop", &["Photoshop.exe"]),
        "ai" | "ait" | "eps" | "epsf" => {
            App::Adobe("Adobe Illustrator", &["Support Files\\Contents\\Windows\\Illustrator.exe", "Illustrator.exe"])
        }
        "lrcat" | "lrtemplate" => App::Adobe("Adobe Lightroom Classic", &["Lightroom.exe"]),
        // RAW files open in Camera Raw inside Photoshop.
        "dng" | "cr2" | "cr3" | "nef" | "nrw" | "arw" | "sr2" | "srf" | "orf" | "rw2" | "pef" | "raf" => {
            App::Adobe("Adobe Photoshop", &["Photoshop.exe"])
        }
        "indd" | "indt" | "idml" => App::Adobe("Adobe InDesign", &["InDesign.exe"]),
        "prproj" => App::Adobe("Adobe Premiere Pro", &["Adobe Premiere Pro.exe"]),
        "aep" | "aet" | "aegraphic" => App::Adobe("Adobe After Effects", &["Support Files\\AfterFX.exe"]),
        "docx" | "docm" | "doc" | "dotx" | "dotm" | "rtf" => App::Office("WINWORD.EXE", "Word"),
        "xlsx" | "xlsm" | "xlsb" | "xls" | "xltx" | "csv" => App::Office("EXCEL.EXE", "Excel"),
        "pptx" | "pptm" | "ppt" | "potx" | "ppsx" => App::Office("POWERPNT.EXE", "PowerPoint"),
        _ => return None,
    })
}

#[cfg(windows)]
fn find(ext: &str) -> Option<(PathBuf, String)> {
    match app_for(ext)? {
        App::Adobe(prefix, exes) => adobe(prefix, exes),
        App::Office(exe, label) => registered(exe).map(|p| (p, label.to_string())),
    }
}

/// The newest "Adobe <name> <year>" folder (the year ranks versions: "CC 2019" must not beat "2026").
#[cfg(windows)]
fn adobe(prefix: &str, exes: &[&str]) -> Option<(PathBuf, String)> {
    let mut best: Option<((u32, String), PathBuf)> = None;
    let mut roots: Vec<PathBuf> = Vec::new();
    for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(v) = std::env::var_os(var) {
            let p = PathBuf::from(v);
            if !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    for root in roots {
        let Ok(read) = std::fs::read_dir(root.join("Adobe")) else { continue };
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(prefix) {
                continue;
            }
            let Some(exe) = exes.iter().map(|e| entry.path().join(e)).find(|p| p.is_file()) else { continue };
            let year = name
                .split(|c: char| !c.is_ascii_digit())
                .find(|t| t.len() == 4)
                .and_then(|t| t.parse::<u32>().ok())
                .unwrap_or(0);
            let key = (year, name.clone());
            if best.as_ref().map_or(true, |(k, _)| key > *k) {
                best = Some((key, exe));
            }
        }
    }
    best.map(|((_, name), exe)| (exe, name.trim_start_matches("Adobe ").trim().to_string()))
}

/// A program registered under App Paths (how Office announces itself).
#[cfg(windows)]
fn registered(exe_name: &str) -> Option<PathBuf> {
    use winreg::{enums::*, RegKey};
    let sub = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe_name}");
    for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        if let Ok(key) = RegKey::predef(hive).open_subkey(&sub) {
            if let Ok(value) = key.get_value::<String, _>("") {
                let path = PathBuf::from(value.trim_matches('"'));
                if path.is_file() {
                    return Some(path);
                }
            }
        }
    }
    None
}
