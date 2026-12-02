//! Starts the preview window as a child process (own event loop, can't leak or hang the tray).
//! A preview pinned by hand is left alone: the next preview opens next to it.
//! In "Always pin" mode previews start pinned but are still replaced/toggled by the next Space.

use std::{
    path::PathBuf,
    process::{Child, Command},
    sync::Mutex,
};

use crate::{archive, settings, window};

static CURRENT: Mutex<Option<(Child, PathBuf)>> = Mutex::new(None);

fn kill(child: &mut Child) {
    let pid = child.id();
    let _ = child.kill();
    let _ = child.wait();
    // A killed preview can't clean up its own temp files (archive entries).
    archive::cleanup_pid(pid);
}

fn is_hand_pinned(child: &Child) -> bool {
    window::pin_marker(child.id()).exists()
}

/// Open a preview for `path`. A preview that is already open is closed first (unless you pinned it by hand),
/// and if it was for the same file we stop there (Space toggles).
pub fn toggle(path: PathBuf, via_shortcut: bool) {
    let Ok(mut current) = CURRENT.lock() else { return };

    if let Some((mut child, previous)) = current.take() {
        if matches!(child.try_wait(), Ok(None)) {
            if is_hand_pinned(&child) {
                drop(child); // detach: it keeps running as a normal window
            } else {
                kill(&mut child);
                if previous == path {
                    return;
                }
            }
        }
    }

    if let Ok(child) = spawn(&path, via_shortcut, false) {
        *current = Some((child, path));
    }
}

/// Start the preview window process for `path`.
fn spawn(path: &PathBuf, via_shortcut: bool, pin: bool) -> std::io::Result<Child> {
    let exe = std::env::current_exe()?;
    let mut command = Command::new(exe);
    if pin || settings::always_pin() {
        command.arg("--always-pin");
    }
    if settings::hide_status_bar() {
        command.arg("--no-status-bar");
    }
    if via_shortcut {
        command.arg("--via-shortcut");
    }
    command.arg("--preview").arg(path);
    let child = command.spawn()?;
    #[cfg(windows)]
    unsafe {
        // Let the new process take keyboard focus.
        let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(child.id());
    }
    Ok(child)
}

/// Show `path` because another program asked (see `ipc.rs`). Unlike `toggle` this never closes the preview that is
/// already showing the same file:
///  * the file that is showing is replaced by the new one (a preview you pinned by hand is left open next to it);
///  * with `new_window` nothing is closed, the new preview is added;
///  * asking again for the file that is already showing does nothing.
pub fn open(path: PathBuf, new_window: bool, pin: bool) -> Result<(), String> {
    let mut current = CURRENT.lock().map_err(|_| "the preview list is locked".to_string())?;
    if let Some((mut child, previous)) = current.take() {
        if matches!(child.try_wait(), Ok(None)) {
            if new_window || is_hand_pinned(&child) {
                drop(child); // detach: it keeps running as a normal window
            } else if previous == path {
                *current = Some((child, previous));
                return Ok(());
            } else {
                kill(&mut child);
            }
        }
    }
    let child = spawn(&path, false, pin).map_err(|e| format!("couldn't start the preview window: {e}"))?;
    *current = Some((child, path));
    Ok(())
}

/// Close the current preview (unless pinned by hand). Used on quit and by D-Bus "Close".
pub fn close_current() {
    if let Ok(mut current) = CURRENT.lock() {
        if let Some((mut child, _)) = current.take() {
            if !is_hand_pinned(&child) {
                kill(&mut child);
            }
        }
    }
}
