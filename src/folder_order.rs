//! The order in which Left / Right walk through the pictures of a folder: the order the file manager shows.
//!
//! * Windows: the Explorer window (or the desktop) where the picture is selected is asked for its items in view
//!   order, so any column, direction and grouping is followed.
//! * Linux: the sort order GNOME Files remembers for the folder, else its default.
//! * When neither can be read: newest first (by date modified).

use std::{
    cmp::Ordering,
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::content::natural_cmp;

#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(windows, allow(dead_code))] // Explorer is asked for the order itself
pub enum By {
    Name,
    Modified,
    Size,
    Type,
}

/// `files` in the file manager's order. `current` (the picture on screen) is always kept.
pub fn arrange(mut files: Vec<PathBuf>, current: &Path) -> Vec<PathBuf> {
    #[cfg(windows)]
    if let Some(view) = explorer_order(current) {
        return like_view(files, &view, current);
    }
    let (by, descending) = saved_order(current.parent()).unwrap_or((By::Modified, true));
    sort(&mut files, by, descending);
    files
}

/// Only what the view shows (not hidden or filtered-out files), in its order.
#[cfg_attr(not(windows), allow(dead_code))]
fn like_view(files: Vec<PathBuf>, view: &[PathBuf], current: &Path) -> Vec<PathBuf> {
    // Windows paths don't care about letter case.
    let key = |p: &Path| p.to_string_lossy().to_lowercase();
    let rank: std::collections::HashMap<String, usize> = view.iter().enumerate().map(|(i, p)| (key(p), i)).collect();
    let mut shown: Vec<(usize, PathBuf)> = files
        .into_iter()
        .filter_map(|p| match rank.get(&key(&p)) {
            Some(&i) => Some((i, p)),
            None => (p.file_name() == current.file_name()).then_some((usize::MAX, p)),
        })
        .collect();
    shown.sort_by_key(|(i, _)| *i);
    shown.into_iter().map(|(_, p)| p).collect()
}

fn sort(files: &mut Vec<PathBuf>, by: By, descending: bool) {
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = |p: &Path| p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    // Each file is looked at once, not at every comparison.
    let mut keyed: Vec<(SystemTime, u64, PathBuf)> = std::mem::take(files)
        .into_iter()
        .map(|p| {
            let meta = std::fs::metadata(&p).ok();
            let when = meta.as_ref().and_then(|m| m.modified().ok()).unwrap_or(SystemTime::UNIX_EPOCH);
            (when, meta.map_or(0, |m| m.len()), p)
        })
        .collect();
    keyed.sort_by(|a, b| {
        let first = match by {
            By::Name => Ordering::Equal,
            By::Modified => a.0.cmp(&b.0),
            By::Size => a.1.cmp(&b.1),
            By::Type => ext(&a.2).cmp(&ext(&b.2)),
        };
        let order = first.then_with(|| natural_cmp(&name(&a.2), &name(&b.2)));
        if descending {
            order.reverse()
        } else {
            order
        }
    });
    files.extend(keyed.into_iter().map(|(_, _, p)| p));
}

#[cfg(windows)]
fn explorer_order(current: &Path) -> Option<Vec<PathBuf>> {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    // SAFETY: paired with CoUninitialize below when it succeeded; every COM object is gone by then.
    unsafe {
        let started = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let order = crate::explorer::view_order(current);
        if started {
            CoUninitialize();
        }
        order
    }
}

#[cfg(windows)]
fn saved_order(_folder: Option<&Path>) -> Option<(By, bool)> {
    None
}

/// What GNOME Files remembers for this folder, else its default for all folders.
#[cfg(not(windows))]
fn saved_order(folder: Option<&Path>) -> Option<(By, bool)> {
    let run = |program: &str, args: &[&std::ffi::OsStr]| {
        let out = std::process::Command::new(program).args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let own = folder.and_then(|dir| {
        const KEYS: &str = "metadata::nautilus-icon-view-sort-by,metadata::nautilus-icon-view-sort-reversed";
        let text = run("gio", &["info".as_ref(), "-a".as_ref(), KEYS.as_ref(), dir.as_os_str()])?;
        let value = |key: &str| text.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix(':').map(str::trim));
        let by = column(value("metadata::nautilus-icon-view-sort-by")?)?;
        Some((by, value("metadata::nautilus-icon-view-sort-reversed") == Some("true")))
    });
    own.or_else(|| {
        let get = |key: &str| run("gsettings", &["get".as_ref(), "org.gnome.nautilus.preferences".as_ref(), key.as_ref()]);
        let by = column(get("default-sort-order")?.trim().trim_matches('\''))?;
        Some((by, get("default-sort-in-reverse-order").is_some_and(|v| v.trim() == "true")))
    })
}

#[cfg(not(windows))]
fn column(value: &str) -> Option<By> {
    Some(match value {
        "name" => By::Name,
        "mtime" | "date_modified" | "modification date" => By::Modified,
        "size" => By::Size,
        "type" => By::Type,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(files: &[PathBuf]) -> Vec<String> {
        files.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn sorts_by_date_and_by_name() {
        let dir = std::env::temp_dir().join(format!("ql-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Name order and date order differ.
        let files: Vec<PathBuf> = [("b10.png", 100), ("a.png", 300), ("b2.png", 200)]
            .iter()
            .map(|(n, age)| {
                let path = dir.join(n);
                let file = std::fs::File::create(&path).unwrap();
                file.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(*age)).unwrap();
                path
            })
            .collect();
        let mut v = files.clone();
        sort(&mut v, By::Modified, true);
        assert_eq!(names(&v), ["a.png", "b2.png", "b10.png"]);
        sort(&mut v, By::Name, false);
        assert_eq!(names(&v), ["a.png", "b2.png", "b10.png"]);
        sort(&mut v, By::Modified, false);
        assert_eq!(names(&v), ["b10.png", "b2.png", "a.png"]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn follows_the_view_and_keeps_the_current_picture() {
        let p = |n: &str| PathBuf::from("/x").join(n);
        let files = vec![p("a.png"), p("b.png"), p("hidden.png"), p("c.png")];
        let view = vec![p("C.PNG"), p("folder"), p("a.png"), p("b.png")];
        assert_eq!(names(&like_view(files.clone(), &view, &p("a.png"))), ["c.png", "a.png", "b.png"]);
        assert_eq!(names(&like_view(files, &view, &p("hidden.png"))), ["c.png", "a.png", "b.png", "hidden.png"]);
    }
}
