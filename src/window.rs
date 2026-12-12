//! Process-level helpers for the preview window: pin state, a hang-proof exit, a watchdog (Windows).

use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::archive;

static PINNED: AtomicBool = AtomicBool::new(false);
static STICKY: AtomicBool = AtomicBool::new(false);

pub fn is_pinned() -> bool {
    PINNED.load(Ordering::Relaxed)
}

/// "Always pin" mode: previews start pinned and behave like Quick Look (Space/Esc close them).
pub fn set_sticky(on: bool) {
    STICKY.store(on, Ordering::Relaxed);
}

/// In a manually pinned window Space plays/pauses media (it doesn't close the window).
pub fn space_plays_media() -> bool {
    is_pinned() && !STICKY.load(Ordering::Relaxed)
}

/// The tray looks for this file to know a preview was pinned by hand and must not be replaced or killed.
pub fn pin_marker(pid: u32) -> PathBuf {
    std::env::temp_dir().join(format!("quicklook-rs-pinned-{pid}"))
}

/// `leave_alone`: write the marker so the tray keeps this window when the next preview opens.
pub fn set_pinned(on: bool, leave_alone: bool) {
    PINNED.store(on, Ordering::Relaxed);
    let marker = pin_marker(std::process::id());
    if on && leave_alone {
        let _ = std::fs::write(marker, b"pinned");
    } else {
        let _ = std::fs::remove_file(marker);
    }
}

/// Clean up, then end the process immediately. Normal shutdown (DLL detach, COM/WinRT threads,
/// the GPU context, libmpv) is what could leave a window "Not responding", so we skip it.
pub fn fast_exit() -> ! {
    archive::cleanup_current();
    keep_awake(false);
    let _ = std::fs::remove_file(pin_marker(std::process::id()));
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        let _ = TerminateProcess(GetCurrentProcess(), 0);
    }
    std::process::exit(0)
}

#[cfg(windows)]
mod win {
    use std::{
        ffi::c_void,
        sync::atomic::{AtomicIsize, Ordering},
        time::Duration,
    };

    use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::IsHungAppWindow};

    static WINDOW: AtomicIsize = AtomicIsize::new(0);

    pub fn set_window(hwnd: isize) {
        WINDOW.store(hwnd, Ordering::Relaxed);
    }

    pub fn window_hwnd() -> isize {
        WINDOW.load(Ordering::Relaxed)
    }

    /// Show or hide this window's taskbar button (the same shell call winit uses for "skip taskbar").
    /// Only an unpinned preview hides it: it is a quick peek and should not add a button to the taskbar.
    pub fn set_taskbar(visible: bool) {
        use windows::Win32::{
            System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_APARTMENTTHREADED},
            UI::Shell::{ITaskbarList, TaskbarList},
        };
        let raw = WINDOW.load(Ordering::Relaxed);
        if raw == 0 {
            return;
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED); // already initialised by the window library: harmless
            let list: ITaskbarList = match CoCreateInstance(&TaskbarList, None, CLSCTX_ALL) {
                Ok(list) => list,
                Err(_) => return,
            };
            if list.HrInit().is_err() {
                return;
            }
            let hwnd = HWND(raw as *mut c_void);
            let _ = if visible { list.AddTab(hwnd) } else { list.DeleteTab(hwnd) };
        }
    }

    /// The usable area of the primary screen (without the taskbar) in physical pixels: (left, top, right, bottom).
    pub fn work_area() -> Option<(i32, i32, i32, i32)> {
        #[repr(C)]
        struct Rect {
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
        }
        #[link(name = "user32")]
        extern "system" {
            fn SystemParametersInfoW(action: u32, param: u32, pv: *mut Rect, flags: u32) -> i32;
        }
        let mut rect = Rect { left: 0, top: 0, right: 0, bottom: 0 };
        const SPI_GETWORKAREA: u32 = 0x0030;
        let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rect, 0) } != 0;
        ok.then_some((rect.left, rect.top, rect.right, rect.bottom))
    }

    /// Windows 11: round the corners of the borderless window. Silently does nothing on older Windows.
    pub fn round_corners(hwnd: isize) {
        use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
        let preference = DWMWCP_ROUND;
        unsafe {
            let _ = DwmSetWindowAttribute(
                HWND(hwnd as *mut c_void),
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &preference as *const _ as *const c_void,
                std::mem::size_of_val(&preference) as u32,
            );
        }
    }

    /// Safety net: if our window stops responding for a few seconds, whatever the cause, end the process.
    pub fn start_watchdog() {
        std::thread::spawn(|| {
            let mut hung_checks = 0;
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let raw = WINDOW.load(Ordering::Relaxed);
                if raw == 0 {
                    continue;
                }
                let hung = unsafe { IsHungAppWindow(HWND(raw as *mut c_void)).as_bool() };
                hung_checks = if hung { hung_checks + 1 } else { 0 };
                if hung_checks >= 2 {
                    super::fast_exit();
                }
            }
        });
    }
}

#[cfg(windows)]
pub use win::{round_corners, set_taskbar, set_window, start_watchdog, window_hwnd, work_area};

/// True once the window handle is known (Windows); always true elsewhere.
#[cfg(windows)]
pub fn window_hwnd_known() -> bool {
    window_hwnd() != 0
}

#[cfg(not(windows))]
pub fn window_hwnd_known() -> bool {
    true
}

#[cfg(not(windows))]
pub fn start_watchdog() {}

/// Linux has no simple call for this: the caller falls back to the monitor size.
#[cfg(not(windows))]
pub fn work_area() -> Option<(i32, i32, i32, i32)> {
    None
}

/// Linux: the window manager decides; nothing to do.
#[cfg(not(windows))]
pub fn set_taskbar(_visible: bool) {}


/// Ask the system not to turn the screen off or go to sleep (a video is playing in a pinned window).
/// Windows: SetThreadExecutionState (must be called from the same thread each time: the UI thread).
/// Linux: a `systemd-inhibit` helper that ends by itself when this process ends.
pub fn keep_awake(on: bool) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};
        let _ = SetThreadExecutionState(if on { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS });
    }
    #[cfg(not(windows))]
    {
        use std::sync::Mutex;
        static HELPER: Mutex<Option<std::process::Child>> = Mutex::new(None);
        let Ok(mut helper) = HELPER.lock() else { return };
        if on {
            if helper.is_none() {
                let pid = std::process::id().to_string();
                *helper = std::process::Command::new("systemd-inhibit")
                    .args(["--what=idle:sleep", "--who=Glimpse", "--why=Playing a video", "--mode=block", "tail", "--pid", &pid, "-f", "/dev/null"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .ok();
            }
        } else if let Some(mut child) = helper.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
