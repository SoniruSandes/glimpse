// No console window on Windows. The same executable runs in three modes:
//   quicklook                       -> tray app (Space trigger, tray icon, and the IPC listener other programs use)
//   quicklook <path>                -> ask the tray app to show the file (starting it if needed; see doc.md). If that
//                                      is not possible, a standalone preview window.
//   quicklook --preview <path>      -> the preview window itself (started by the tray app; flags: --always-pin,
//                                      --via-shortcut, --no-status-bar)
#![windows_subsystem = "windows"]

mod adobe;
mod aep;
mod anim;
mod appinfo;
mod archive;
mod cards;
mod content;
mod db;
mod find;
mod folder;
mod highlight;
mod htmlview;
mod icons;
mod imgfmt;
mod ipc;
mod launcher;
mod limits;
mod markdown;
mod media;
mod folder_order;
mod help;
mod spectrum;
mod textsel;
mod model;
mod office;
mod openwith;
mod passwords;
mod pathsetup;
mod pdf;
mod preview;
mod rawimg;
mod settings;
mod shortcut;
mod theme;
mod fontview;
mod torrent;
mod tray;
mod window;

#[cfg(windows)]
mod explorer;
#[cfg(windows)]
mod hook;
#[cfg(target_os = "linux")]
mod trigger_linux;

use std::path::PathBuf;

fn main() {
    let mut options = preview::Options { path: PathBuf::new(), always_pin: false, via_shortcut: false, hide_status_bar: false };
    let mut have_path = false;
    let mut engine = false; // --preview or an explicit flag: this process is the window, not a request
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_string_lossy().as_ref() {
            "--always-pin" => {
                options.always_pin = true;
                engine = true;
            }
            "--via-shortcut" => {
                options.via_shortcut = true;
                engine = true;
            }
            "--no-status-bar" => {
                options.hide_status_bar = true;
                engine = true;
            }
            "--tray" => {}
            "--preview" => {
                engine = true;
                if let Some(path) = args.next() {
                    options.path = PathBuf::from(path);
                    have_path = true;
                }
            }
            _ => {
                options.path = PathBuf::from(arg);
                have_path = true;
            }
        }
    }

    if have_path {
        // A plain `quicklook <path>` is a request: hand it to the running app (or start it) so there is only ever
        // one instance. Any failure falls back to showing the file in this process, as before.
        if !engine && previewer::open(&options.path).is_ok() {
            return;
        }
        preview::run(options);
    } else {
        archive::cleanup_stale();
        tray::run();
    }
}
