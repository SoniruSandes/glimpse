//! Tray icon, its small menu, and the platform event loop (Win32 messages / GTK).

use tray_icon::{
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, TrayIconBuilder,
};

use crate::{launcher, pathsetup, settings};

#[cfg(not(windows))]
const ENABLED_LABEL: &str = "Enabled (Space in GNOME Files)";

thread_local! {
    /// The "No memory limit" menu item (only ever used on the tray thread).
    static NO_LIMIT_ITEM: std::cell::RefCell<Option<CheckMenuItem>> = const { std::cell::RefCell::new(None) };
}
static UNCHECK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(windows)]
static LOOP_THREAD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Ask the tray thread to untick "No memory limit" (the user answered No).
fn request_uncheck() {
    UNCHECK.store(true, std::sync::atomic::Ordering::Relaxed);
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_APP};
        let _ = PostThreadMessageW(LOOP_THREAD.load(std::sync::atomic::Ordering::Relaxed), WM_APP, WPARAM(0), LPARAM(0));
    }
}

/// The "Hide status bar" item was clicked: applied on the tray thread (see `apply_pending`).
static HIDE_CLICKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
thread_local! {
    static HIDE_ITEM: std::cell::RefCell<Option<CheckMenuItem>> = std::cell::RefCell::new(None);
}

fn request_hide_status() {
    HIDE_CLICKED.store(true, std::sync::atomic::Ordering::Relaxed);
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_APP};
        let _ = PostThreadMessageW(LOOP_THREAD.load(std::sync::atomic::Ordering::Relaxed), WM_APP, WPARAM(0), LPARAM(0));
    }
}

/// Runs on the tray thread, between messages.
fn apply_pending() {
    // The setting follows what the check mark now shows (F2 in a preview may have changed it since).
    if HIDE_CLICKED.swap(false, std::sync::atomic::Ordering::Relaxed) {
        HIDE_ITEM.with(|slot| {
            if let Some(item) = slot.borrow().as_ref() {
                settings::set_hide_status_bar(item.is_checked());
            }
        });
    }
    if UNCHECK.swap(false, std::sync::atomic::Ordering::Relaxed) {
        NO_LIMIT_ITEM.with(|slot| {
            if let Some(item) = slot.borrow().as_ref() {
                item.set_checked(false);
            }
        });
    }
}

pub fn run() {
    if !is_first_instance() {
        return;
    }
    settings::load();
    // "No memory limit" is a risky mode: it never survives an app or device restart. (Done here, after the
    // single-instance check, so a second launch can't switch it off under a running tray. Preview windows read
    // the saved file, so this also writes the reset to disk.)
    settings::set_no_memory_limit(false);

    #[cfg(target_os = "linux")]
    {
        if gtk::init().is_err() {
            return;
        }
        crate::trigger_linux::start();
    }
    #[cfg(windows)]
    let Ok(hook_handle) = crate::hook::install() else {
        return;
    };

    start_ipc();
    pathsetup::apply(); // every start (so the first launch too): make `previewer` work in any terminal, silently

    let menu = Menu::new();
    // Windows: Space on the desktop and Space in File Explorer are separate switches. Linux: one (GNOME Files).
    #[cfg(windows)]
    let desktop = CheckMenuItem::new("Enable on desktop", true, settings::desktop_enabled(), None);
    #[cfg(windows)]
    let explorer = CheckMenuItem::new("Enable in File Explorer", true, settings::explorer_enabled(), None);
    #[cfg(not(windows))]
    let enabled = CheckMenuItem::new(ENABLED_LABEL, true, settings::enabled(), None);
    let always_pin = CheckMenuItem::new("Always pin previews", true, settings::always_pin(), None);
    let hide_status = CheckMenuItem::new("Hide status bar", true, settings::hide_status_bar(), None);
    let direct = CheckMenuItem::new("Folders: open in folder view", true, settings::direct_folder(), None);
    let no_memory_limit = CheckMenuItem::new("No memory limit", true, settings::no_memory_limit(), None);
    let startup = CheckMenuItem::new("Start at login", true, autostart_enabled(), None);
    let quit = MenuItem::new("Quit", true, None);
    #[cfg(windows)]
    let _ = menu.append_items(&[
        &desktop,
        &explorer,
        &PredefinedMenuItem::separator(),
        &always_pin,
        &hide_status,
        &direct,
        &no_memory_limit,
        &startup,
        &PredefinedMenuItem::separator(),
        &quit,
    ]);
    #[cfg(not(windows))]
    let _ = menu.append_items(&[
        &enabled,
        &PredefinedMenuItem::separator(),
        &always_pin,
        &hide_status,
        &direct,
        &no_memory_limit,
        &startup,
        &PredefinedMenuItem::separator(),
        &quit,
    ]);

    #[cfg(windows)]
    let (desktop_id, explorer_id) = (desktop.id().clone(), explorer.id().clone());
    #[cfg(not(windows))]
    let enabled_id = enabled.id().clone();
    let direct_id = direct.id().clone();
    let no_memory_limit_id = no_memory_limit.id().clone();
    // The "No memory limit" item must never be touched from inside its own click handler (the menu library is still
    // using it there: that crashed the app) nor from another thread. So the handler only records a request and the
    // event loop (below) applies it afterwards, on this thread.
    NO_LIMIT_ITEM.with(|slot| *slot.borrow_mut() = Some(no_memory_limit.clone()));
    HIDE_ITEM.with(|slot| *slot.borrow_mut() = Some(hide_status.clone()));
    #[cfg(windows)]
    LOOP_THREAD.store(unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }, std::sync::atomic::Ordering::Relaxed);
    let (pin_id, hide_id, startup_id, quit_id) = (
        always_pin.id().clone(),
        hide_status.id().clone(),
        startup.id().clone(),
        quit.id().clone(),
    );
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        // The check marks flip natively; keep our settings in step with them.
        if event.id == quit_id {
            quit_event_loop();
        } else if event.id == hide_id {
            request_hide_status();
        } else if event.id == direct_id {
            settings::set_direct_folder(!settings::direct_folder());
        } else if event.id == no_memory_limit_id {
            // The check mark has already flipped natively. Turning the mode OFF just saves. Turning it ON asks first
            // (in its own thread, so the keyboard hook and the menu keep running); "No" puts the mark back.
            if settings::no_memory_limit() {
                settings::set_no_memory_limit(false);
            } else {
                std::thread::spawn(|| {
                    let result = rfd::MessageDialog::new()
                        .set_title("Enable no-memory-limit mode")
                        .set_description("Are you sure you want to enable no-memory-limit mode? This bypasses the file-size, pixel and memory safeguards (pictures are still reduced to what your graphics card can show). Large or complex files may make the application slow, unresponsive, or close.")
                        .set_level(rfd::MessageLevel::Warning)
                        .set_buttons(rfd::MessageButtons::YesNo)
                        .show();
                    if matches!(result, rfd::MessageDialogResult::Yes) {
                        settings::set_no_memory_limit(true);
                    } else {
                        settings::set_no_memory_limit(false);
                        request_uncheck();
                    }
                });
            }
        } else if event.id == pin_id {
            settings::set_always_pin(!settings::always_pin());
        } else if event.id == startup_id {
            set_autostart(!autostart_enabled());
        } else {
            #[cfg(windows)]
            {
                if event.id == desktop_id {
                    settings::set_desktop_enabled(!settings::desktop_enabled());
                } else if event.id == explorer_id {
                    settings::set_explorer_enabled(!settings::explorer_enabled());
                }
            }
            #[cfg(not(windows))]
            {
                if event.id == enabled_id {
                    settings::set_enabled(!settings::enabled());
                }
            }
        }
    }));

    let Ok(_tray) = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Quick Look: press Space on a file")
        .with_icon(load_icon().unwrap_or_else(make_icon))
        .build()
    else {
        crate::ipc::stop();
        return;
    };

    event_loop();
    crate::ipc::stop();

    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::UnhookWindowsHookEx(hook_handle);
    }
    launcher::close_current();
}

// ---- other programs asking for a preview ----

/// The IPC listener (`ipc.rs`) hands valid requests to the preview engine (`launcher`). It is independent of the
/// "Enable" switches, which only control the Space key.
fn start_ipc() {
    use crate::ipc::{self, Action};
    let handler: ipc::Handler = std::sync::Arc::new(|action| match action {
        Action::Open { path, new_window, pin } => launcher::open(path, new_window, pin),
        Action::Close => {
            launcher::close_current();
            Ok(())
        }
    });
    let _ = ipc::start(handler); // no listener: the app still works, other programs just can't reach it
}

// ---- event loop ----

/// The keyboard hook and the tray icon both need this loop on the thread that created them.
#[cfg(windows)]
fn event_loop() {
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, TranslateMessage, MSG};
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
            apply_pending();
        }
    }
}

#[cfg(windows)]
fn quit_event_loop() {
    unsafe { windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0) };
}

#[cfg(target_os = "linux")]
fn event_loop() {
    gtk::glib::timeout_add_local(std::time::Duration::from_millis(200), || {
        apply_pending();
        gtk::glib::ControlFlow::Continue
    });
    gtk::main();
}

#[cfg(target_os = "linux")]
fn quit_event_loop() {
    gtk::main_quit();
}

// ---- single instance ----

#[cfg(windows)]
fn is_first_instance() -> bool {
    use windows::{
        core::w,
        Win32::{
            Foundation::{GetLastError, ERROR_ALREADY_EXISTS},
            System::Threading::CreateMutexW,
        },
    };
    unsafe {
        match CreateMutexW(None, true, w!("Local\\RustQuickLookTray")) {
            Ok(handle) => {
                let already = GetLastError() == ERROR_ALREADY_EXISTS;
                // Keep the mutex alive for the life of the process by intentionally ignoring it.
                let _ = handle;
                !already
            }
            Err(_) => true,
        }
    }
}

#[cfg(unix)]
fn is_first_instance() -> bool {
    use std::os::unix::net::{UnixListener, UnixStream};
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let path = dir.join("quicklook-rs.sock");
    if UnixStream::connect(&path).is_ok() {
        return false; // another tray is listening
    }
    let _ = std::fs::remove_file(&path); // stale socket from a crashed run
    if let Ok(listener) = UnixListener::bind(&path) {
        std::mem::forget(listener); // keep it open for the life of the process
    }
    true
}

// ---- start at login ----

#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE: &str = "RustQuickLook";

#[cfg(windows)]
fn autostart_enabled() -> bool {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN_KEY)
        .and_then(|key| key.get_value::<String, _>(RUN_VALUE))
        .is_ok()
}

#[cfg(windows)]
fn set_autostart(on: bool) {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    let Ok((key, _)) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY) else {
        return;
    };
    if on {
        if let Ok(exe) = std::env::current_exe() {
            let _ = key.set_value(RUN_VALUE, &format!("\"{}\"", exe.display()));
        }
    } else {
        let _ = key.delete_value(RUN_VALUE);
    }
}

#[cfg(not(windows))]
fn autostart_file() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("autostart").join("quicklook-rs.desktop"))
}

#[cfg(not(windows))]
fn autostart_enabled() -> bool {
    autostart_file().map(|p| p.exists()).unwrap_or(false)
}

#[cfg(not(windows))]
fn set_autostart(on: bool) {
    let Some(path) = autostart_file() else { return };
    if on {
        if let (Some(dir), Ok(exe)) = (path.parent(), std::env::current_exe()) {
            let _ = std::fs::create_dir_all(dir);
            let entry = format!(
                "[Desktop Entry]\nType=Application\nName=Quick Look\nExec=\"{}\"\nX-GNOME-Autostart-enabled=true\n",
                exe.display()
            );
            let _ = std::fs::write(path, entry);
        }
    } else {
        let _ = std::fs::remove_file(path);
    }
}

// ---- icon ----

/// icons/tray.ico (embedded at build time). The largest frame of the ICO is used.
fn load_icon() -> Option<Icon> {
    let bytes = include_bytes!("../icons/tray.ico");
    let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Ico).ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    Icon::from_rgba(image.into_raw(), width, height).ok()
}

/// Fallback: draws a 32x32 icon in code (blue rounded square, white page, spacebar), so no asset file is needed.
fn make_icon() -> Icon {
    const N: u32 = 32;
    let radius = 7.0_f32;
    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let (cx, cy) = (fx.clamp(radius, N as f32 - radius), fy.clamp(radius, N as f32 - radius));
            let inside = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt() <= radius;
            let page = (9..23).contains(&x) && (5..27).contains(&y);
            let bar = (11..21).contains(&x) && (20..24).contains(&y);
            let px: [u8; 4] = if !inside {
                [0, 0, 0, 0]
            } else if bar {
                [59, 130, 246, 255]
            } else if page {
                [255, 255, 255, 255]
            } else {
                [59, 130, 246, 255]
            };
            rgba.extend_from_slice(&px);
        }
    }
    Icon::from_rgba(rgba, N, N).expect("valid icon buffer")
}
