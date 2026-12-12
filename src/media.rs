//! Audio and video through libmpv, loaded at run time (libmpv-2.dll on Windows, libmpv.so.2 on Linux).
//! Video is drawn by mpv's *software* renderer into a buffer on a render thread and shown as an egui
//! texture, so there are no native child windows and it behaves the same on Windows and Linux
//! (X11 and Wayland, x86-64 and ARM). The controls are egui widgets.

use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    path::{Path, PathBuf},
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc, Arc, Condvar, Mutex, OnceLock,
    },
    thread::JoinHandle,
    time::Duration,
};

use eframe::egui::{self, pos2, vec2, Align2, Color32, CursorIcon, FontId, Key, Rect, RichText, Sense, TextureHandle};
use libloading::Library;

use crate::{icons, theme};

pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "webm", "flv", "m4v", "mpg", "mpeg", "ts", "m2ts", "3gp", "ogv",
];
pub const AUDIO_EXTS: &[&str] = &["mp3", "wav", "flac", "ogg", "oga", "opus", "m4a", "aac", "wma", "aiff", "ape", "mka"];

#[cfg(windows)]
const LIB_NAMES: &[&str] = &["libmpv-2.dll", "mpv-2.dll", "libmpv.dll", "mpv-1.dll"];
#[cfg(target_os = "linux")]
const LIB_NAMES: &[&str] = &["libmpv.so.2", "libmpv.so.1", "libmpv.so"];
#[cfg(not(any(windows, target_os = "linux")))]
const LIB_NAMES: &[&str] = &["libmpv.dylib"];

#[cfg(windows)]
const MISSING_LIB: &str = "Audio and video need libmpv. Download a libmpv build for Windows (mpv.io -> Installation -> \
Windows, \"libmpv\" / mpv-dev), extract libmpv-2.dll and put it next to quicklook.exe.";
#[cfg(not(windows))]
const MISSING_LIB: &str = "Audio and video need libmpv. Install it with your package manager \
(Debian/Ubuntu: sudo apt install libmpv2, or libmpv1 on older releases; Fedora: sudo dnf install mpv-libs).";

// ---------------------------------------------------------------------------------------
// libmpv, loaded at run time
// ---------------------------------------------------------------------------------------

type MpvHandle = *mut c_void;

/// `mpv_event`: only the id is read (end of file / shutdown, for the waveform analysis).
#[repr(C)]
struct MpvEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct RenderParam {
    kind: c_int,
    data: *mut c_void,
}

struct Api {
    create: unsafe extern "C" fn() -> MpvHandle,
    initialize: unsafe extern "C" fn(MpvHandle) -> c_int,
    set_option_string: unsafe extern "C" fn(MpvHandle, *const c_char, *const c_char) -> c_int,
    set_property_string: unsafe extern "C" fn(MpvHandle, *const c_char, *const c_char) -> c_int,
    command: unsafe extern "C" fn(MpvHandle, *const *const c_char) -> c_int,
    get_property: unsafe extern "C" fn(MpvHandle, *const c_char, c_int, *mut c_void) -> c_int,
    get_property_string: unsafe extern "C" fn(MpvHandle, *const c_char) -> *mut c_char,
    free: unsafe extern "C" fn(*mut c_void),
    wait_event: unsafe extern "C" fn(MpvHandle, f64) -> *mut MpvEvent,
    terminate_destroy: unsafe extern "C" fn(MpvHandle),
    render_context_create: unsafe extern "C" fn(*mut *mut c_void, MpvHandle, *mut RenderParam) -> c_int,
    render_context_render: unsafe extern "C" fn(*mut c_void, *mut RenderParam) -> c_int,
    render_context_update: unsafe extern "C" fn(*mut c_void) -> u64,
    render_context_set_update_callback:
        unsafe extern "C" fn(*mut c_void, Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void),
    render_context_free: unsafe extern "C" fn(*mut c_void),
    _lib: Library, // keep last: must outlive the function pointers above
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

fn api() -> Result<&'static Api, String> {
    API.get_or_init(load_api).as_ref().map_err(|e| e.clone())
}

unsafe fn sym<T: Copy>(lib: &Library, name: &[u8]) -> Result<T, String> {
    lib.get::<T>(name).map(|s| *s).map_err(|e| format!("libmpv: {e}"))
}

fn load_api() -> Result<Api, String> {
    let exe_dir: Option<PathBuf> = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    for name in LIB_NAMES {
        let candidates = exe_dir
            .iter()
            .map(|d| d.join(name))
            .chain(std::iter::once(PathBuf::from(name)));
        for candidate in candidates {
            if let Ok(lib) = unsafe { Library::new(&candidate) } {
                return unsafe { bind(lib) };
            }
        }
    }
    Err(MISSING_LIB.to_string())
}

unsafe fn bind(lib: Library) -> Result<Api, String> {
    Ok(Api {
        create: sym(&lib, b"mpv_create\0")?,
        initialize: sym(&lib, b"mpv_initialize\0")?,
        set_option_string: sym(&lib, b"mpv_set_option_string\0")?,
        set_property_string: sym(&lib, b"mpv_set_property_string\0")?,
        command: sym(&lib, b"mpv_command\0")?,
        get_property: sym(&lib, b"mpv_get_property\0")?,
        get_property_string: sym(&lib, b"mpv_get_property_string\0")?,
        free: sym(&lib, b"mpv_free\0")?,
        wait_event: sym(&lib, b"mpv_wait_event\0")?,
        terminate_destroy: sym(&lib, b"mpv_terminate_destroy\0")?,
        render_context_create: sym(&lib, b"mpv_render_context_create\0")?,
        render_context_render: sym(&lib, b"mpv_render_context_render\0")?,
        render_context_update: sym(&lib, b"mpv_render_context_update\0")?,
        render_context_set_update_callback: sym(&lib, b"mpv_render_context_set_update_callback\0")?,
        render_context_free: sym(&lib, b"mpv_render_context_free\0")?,
        _lib: lib,
    })
}

const FMT_FLAG: c_int = 3;
const FMT_DOUBLE: c_int = 5;
const PARAM_API_TYPE: c_int = 1;
const PARAM_SW_SIZE: c_int = 17;
const PARAM_SW_FORMAT: c_int = 18;
const PARAM_SW_STRIDE: c_int = 19;
const PARAM_SW_POINTER: c_int = 20;
const UPDATE_FRAME: u64 = 1;
const MAX_VIDEO_WIDTH: u32 = 1920;

// ---------------------------------------------------------------------------------------
// Render thread
// ---------------------------------------------------------------------------------------

struct Frame {
    w: usize,
    h: usize,
    rgba: Vec<u8>,
}

struct Shared {
    stop: AtomicBool,
    want_w: AtomicU32,
    want_h: AtomicU32,
    wake: (Mutex<bool>, Condvar),
    frame: Mutex<Option<Frame>>,
    ctx: egui::Context,
}

impl Shared {
    fn wake_up(&self) {
        if let Ok(mut flag) = self.wake.0.lock() {
            *flag = true;
        }
        self.wake.1.notify_all();
    }
}

/// Called by mpv (from any thread) when a new video frame is ready.
unsafe extern "C" fn on_update(data: *mut c_void) {
    let shared = &*(data as *const Shared);
    shared.wake_up();
}

fn render_loop(api: &'static Api, render: usize, shared: Arc<Shared>) {
    let render = render as *mut c_void;
    let mut buffer: Vec<u8> = Vec::new();
    let mut last_size = (0u32, 0u32);
    let format = CString::new("rgb0").unwrap();

    loop {
        {
            let (lock, cv) = &shared.wake;
            let Ok(mut flag) = lock.lock() else { return };
            while !*flag && !shared.stop.load(Ordering::Relaxed) {
                match cv.wait_timeout(flag, Duration::from_millis(100)) {
                    Ok((guard, _)) => flag = guard,
                    Err(_) => return,
                }
            }
            *flag = false;
        }
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }

        let new_frame = unsafe { (api.render_context_update)(render) } & UPDATE_FRAME != 0;
        let (w, h) = (shared.want_w.load(Ordering::Relaxed), shared.want_h.load(Ordering::Relaxed));
        if w < 16 || h < 16 {
            continue;
        }
        // Also redraw when only the size changed (window resized while paused).
        if !new_frame && (w, h) == last_size {
            continue;
        }
        last_size = (w, h);

        let stride = ((w as usize * 4) + 63) / 64 * 64; // 64-byte aligned rows
        buffer.resize(stride * h as usize, 0);
        let mut size: [c_int; 2] = [w as c_int, h as c_int];
        let mut stride_param: usize = stride;
        let mut params = [
            RenderParam { kind: PARAM_SW_SIZE, data: size.as_mut_ptr() as *mut c_void },
            RenderParam { kind: PARAM_SW_FORMAT, data: format.as_ptr() as *mut c_void },
            RenderParam { kind: PARAM_SW_STRIDE, data: &mut stride_param as *mut usize as *mut c_void },
            RenderParam { kind: PARAM_SW_POINTER, data: buffer.as_mut_ptr() as *mut c_void },
            RenderParam { kind: 0, data: ptr::null_mut() },
        ];
        if unsafe { (api.render_context_render)(render, params.as_mut_ptr()) } < 0 {
            continue;
        }

        // rgb0 -> tightly packed RGBA with opaque alpha.
        let (wu, hu) = (w as usize, h as usize);
        let mut rgba = Vec::with_capacity(wu * hu * 4);
        for row in 0..hu {
            let line = &buffer[row * stride..row * stride + wu * 4];
            for px in line.chunks_exact(4) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        if let Ok(mut slot) = shared.frame.lock() {
            *slot = Some(Frame { w: wu, h: hu, rgba });
        }
        shared.ctx.request_repaint();
    }
}

// ---------------------------------------------------------------------------------------
// MediaView
// ---------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------
// Audio waveform: the real audio, decoded by a second (silent) libmpv instance
// ---------------------------------------------------------------------------------------

const WAVE_BUCKETS: usize = 900;
const WAVE_RATE: u32 = 4000;
/// Give up on files whose decoded envelope would take more than this much temp space (about 9 hours at 4 kHz).
const WAVE_MAX_BYTES: u64 = 256 << 20;

enum WaveState {
    Pending,
    Ready(Vec<f32>),
    Failed,
}

struct WaveShared {
    state: Mutex<WaveState>,
    cancel: AtomicBool,
}

struct MpvGuard(&'static Api, MpvHandle);

impl Drop for MpvGuard {
    fn drop(&mut self) {
        unsafe { (self.0.terminate_destroy)(self.1) };
    }
}

/// Decodes the whole file as fast as possible (mpv's `pcm` audio output is not tied to the clock) to mono 4 kHz
/// 16-bit samples in a temp file, then reduces them to `WAVE_BUCKETS` peak values between 0 and 1.
fn analyse_waveform(source: &str, shared: &WaveShared) -> Option<Vec<f32>> {
    use std::io::Read;
    let api = api().ok()?;
    let handle = unsafe { (api.create)() };
    if handle.is_null() {
        return None;
    }
    let _guard = MpvGuard(api, handle);
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("glimpse-wave-{}-{nonce}.pcm", std::process::id()));
    let tmp_text = tmp.to_string_lossy().into_owned();
    let remove = || {
        let _ = std::fs::remove_file(&tmp);
    };
    let set = |key: &str, value: &str| {
        if let (Ok(k), Ok(v)) = (CString::new(key), CString::new(value)) {
            unsafe { (api.set_option_string)(handle, k.as_ptr(), v.as_ptr()) };
        }
    };
    let filter = format!("lavfi=[aformat=sample_fmts=s16:sample_rates={WAVE_RATE}:channel_layouts=mono]");
    let rate = WAVE_RATE.to_string();
    for (key, value) in [
        ("config", "no"),
        ("terminal", "no"),
        ("msg-level", "all=no"),
        ("load-scripts", "no"),
        ("ytdl", "no"),
        ("osc", "no"),
        ("input-default-bindings", "no"),
        ("sub-auto", "no"),
        ("audio-file-auto", "no"),
        ("audio-display", "no"),
        ("vid", "no"),
        ("sid", "no"),
        ("vo", "null"),
        ("ao", "pcm"),
        ("ao-pcm-file", tmp_text.as_str()),
        ("ao-pcm-waveheader", "no"),
        ("audio-format", "s16"),
        ("audio-channels", "mono"),
        ("audio-samplerate", rate.as_str()),
        ("af", filter.as_str()),
        ("cache", "no"),
        ("demuxer-max-bytes", "16MiB"),
        ("demuxer-max-back-bytes", "4MiB"),
        ("keep-open", "no"),
        ("idle", "no"),
        ("volume", "100"),
    ] {
        set(key, value);
    }
    if unsafe { (api.initialize)(handle) } < 0 {
        remove();
        return None;
    }
    {
        let owned: Vec<CString> = ["loadfile", source].iter().filter_map(|a| CString::new(*a).ok()).collect();
        let mut pointers: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        pointers.push(ptr::null());
        unsafe { (api.command)(handle, pointers.as_ptr()) };
    }
    let started = std::time::Instant::now();
    loop {
        if shared.cancel.load(Ordering::Relaxed) || started.elapsed() > Duration::from_secs(900) {
            remove();
            return None;
        }
        if std::fs::metadata(&tmp).map_or(false, |m| m.len() > WAVE_MAX_BYTES) {
            remove();
            return None;
        }
        let event = unsafe { (api.wait_event)(handle, 0.1) };
        if !event.is_null() {
            let id = unsafe { (*event).event_id };
            // 7 = end of file (also after an error), 1 = shutdown.
            if id == 7 || id == 1 {
                break;
            }
        }
    }
    let total = std::fs::metadata(&tmp).map(|m| m.len() / 2).unwrap_or(0);
    if total < 64 {
        remove();
        return None;
    }
    let mut peaks = vec![0f32; WAVE_BUCKETS];
    let result = (|| -> std::io::Result<()> {
        let mut file = std::io::BufReader::with_capacity(1 << 16, std::fs::File::open(&tmp)?);
        let mut buf = vec![0u8; 1 << 16];
        let (mut index, mut leftover): (u64, Option<u8>) = (0, None);
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let mut bytes: &[u8] = &buf[..n];
            if let Some(low) = leftover.take() {
                let sample = i16::from_le_bytes([low, bytes[0]]);
                bytes = &bytes[1..];
                let bucket = ((index * WAVE_BUCKETS as u64) / total) as usize;
                let b = bucket.min(WAVE_BUCKETS - 1);
                peaks[b] = peaks[b].max(sample.unsigned_abs() as f32 / 32768.0);
                index += 1;
            }
            let mut pairs = bytes.chunks_exact(2);
            for pair in &mut pairs {
                let sample = i16::from_le_bytes([pair[0], pair[1]]);
                let bucket = ((index * WAVE_BUCKETS as u64) / total) as usize;
                let b = bucket.min(WAVE_BUCKETS - 1);
                peaks[b] = peaks[b].max(sample.unsigned_abs() as f32 / 32768.0);
                index += 1;
            }
            leftover = pairs.remainder().first().copied();
        }
        Ok(())
    })();
    remove();
    result.ok()?;
    let max = peaks.iter().cloned().fold(0.0f32, f32::max);
    if max > 1e-4 {
        for p in peaks.iter_mut() {
            *p = (*p / max).powf(0.65);
        }
    }
    Some(peaks)
}

// ---------------------------------------------------------------------------------------
// Audio / subtitle tracks
// ---------------------------------------------------------------------------------------

#[derive(Clone)]
struct Track {
    id: i64,
    label: String,
    selected: bool,
}

fn language_name(code: &str) -> String {
    let name = match code.to_ascii_lowercase().as_str() {
        "eng" | "en" => "English",
        "sin" | "si" => "Sinhala",
        "tam" | "ta" => "Tamil",
        "hin" | "hi" => "Hindi",
        "jpn" | "ja" => "Japanese",
        "kor" | "ko" => "Korean",
        "chi" | "zho" | "zh" => "Chinese",
        "fre" | "fra" | "fr" => "French",
        "ger" | "deu" | "de" => "German",
        "spa" | "es" => "Spanish",
        "por" | "pt" => "Portuguese",
        "ita" | "it" => "Italian",
        "rus" | "ru" => "Russian",
        "ara" | "ar" => "Arabic",
        "tha" | "th" => "Thai",
        "tur" | "tr" => "Turkish",
        "dut" | "nld" | "nl" => "Dutch",
        "pol" | "pl" => "Polish",
        "swe" | "sv" => "Swedish",
        "vie" | "vi" => "Vietnamese",
        "ind" | "id" => "Indonesian",
        "heb" | "he" => "Hebrew",
        "ukr" | "uk" => "Ukrainian",
        "ben" | "bn" => "Bengali",
        "urd" | "ur" => "Urdu",
        "may" | "msa" | "ms" => "Malay",
        "und" | "" => return String::new(),
        other => return other.to_uppercase(),
    };
    name.to_string()
}

/// What size the preview window should have for this media.
#[derive(Clone, Copy)]
pub enum WindowHint {
    /// A compact player window.
    Audio,
    /// The mini player: just the file name, seek bar and controls, in the bottom right corner of the screen.
    Mini,
    /// Same shape as the picture, so there are no black bars. (display width, height of the video)
    Video { w: f32, h: f32, extra_w: f32 },
    /// The small folder card.
    FolderCard,
    /// The big browsing window (after clicking the folder on the card).
    Browser,
}

/// The part of the seek / volume bar that has been played.
const PLAYED: Color32 = Color32::from_rgb(124, 112, 240);

struct PlayState {
    pos: f64,
    dur: f64,
    paused: bool,
    ended: bool,
    muted: bool,
    volume: f64,
}

#[derive(Default)]
struct Actions {
    toggle_play: bool,
    toggle_mute: bool,
}

pub struct MediaView {
    api: &'static Api,
    mpv: MpvHandle,
    render: *mut c_void,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    texture: Option<TextureHandle>,
    /// None until mpv has opened the file; then whether it has a real video track.
    /// (A .webm or .mkv can be audio only; cover art doesn't count as video.)
    has_video: Option<bool>,
    /// When the first frame was drawn (to give mpv a moment to list the tracks).
    first_seen: Option<f64>,
    /// Audio only: the small player (file name, seek bar, controls).
    mini: bool,
    /// The file's name, shown in the mini player.
    name: String,
    video_size: Option<(f32, f32)>,
    seek_drag: Option<f64>,
    /// Project sequences: silence the sound while the seek bar / timeline is being dragged.
    scrub_mute: bool,
    scrub_muted: bool,
    /// A video is on screen and actually playing (drives the keep-awake request).
    playing_video: bool,
    scrub_until: f64,
    scrub_req: bool,
    title: String,
    detail: String,
    pos: f64,
    dur: f64,
    /// When the pointer last moved over the picture (the controls show for a moment after that).
    last_motion: f64,
    /// A short message in the corner of the picture ("Volume 65%").
    osd: Option<(String, f64)>,
    /// What mpv was asked to play (the waveform analysis opens the same source).
    source: String,
    /// Audio only: the real waveform, computed in the background.
    wave: Option<Arc<WaveShared>>,
    /// Video: the audio and subtitle tracks in the file (refreshed about every 1.5 s and after a change).
    audio_tracks: Vec<Track>,
    sub_tracks: Vec<Track>,
    tracks_at: f64,
    /// The open "Load subtitle file" dialog.
    sub_dialog: Option<mpsc::Receiver<Option<PathBuf>>>,
}

impl MediaView {
    pub fn new(path: &Path, ctx: &egui::Context) -> Result<Self, String> {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Self::new_source(&path.to_string_lossy(), &name, ctx)
    }

    /// Play anything mpv can open: a path, or an `edl://` cut list (how a Premiere sequence is played).
    pub fn new_source(source: &str, display_name: &str, ctx: &egui::Context) -> Result<Self, String> {
        let api = api()?;
        let mpv = unsafe { (api.create)() };
        if mpv.is_null() {
            return Err("libmpv: mpv_create failed".into());
        }
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            want_w: AtomicU32::new(0),
            want_h: AtomicU32::new(0),
            wake: (Mutex::new(false), Condvar::new()),
            frame: Mutex::new(None),
            ctx: ctx.clone(),
        });
        // From here on, Drop cleans up (also on the error paths below).
        let mut view = Self {
            api,
            mpv,
            render: ptr::null_mut(),
            shared,
            thread: None,
            texture: None,
            has_video: None,
            first_seen: None,
            mini: false,
            name: display_name.to_string(),
            video_size: None,
            seek_drag: None,
            scrub_mute: false,
            scrub_muted: false,
            playing_video: false,
            scrub_until: 0.0,
            scrub_req: false,
            title: String::new(),
            detail: String::new(),
            pos: 0.0,
            dur: 0.0,
            last_motion: -10.0,
            osd: None,
            source: source.to_string(),
            wave: None,
            audio_tracks: Vec::new(),
            sub_tracks: Vec::new(),
            tracks_at: -10.0,
            sub_dialog: None,
        };

        for (key, value) in [
            ("config", "no"),
            ("terminal", "no"),
            ("msg-level", "all=no"),
            ("load-scripts", "no"),
            ("ytdl", "no"),
            ("osc", "no"),
            ("osd-level", "0"),
            ("input-default-bindings", "no"),
            ("input-vo-keyboard", "no"),
            ("sub-auto", "no"),
            ("audio-file-auto", "no"),
            ("audio-display", "no"),
            ("vo", "libmpv"),
            ("keep-open", "yes"),
            ("hwdec", "auto-copy-safe"),
            ("volume", "80"),
            // Keep memory low: a preview doesn't need a big read-ahead cache.
            ("cache", "no"),
            ("demuxer-max-bytes", "16MiB"),
            ("demuxer-max-back-bytes", "4MiB"),
            ("vd-lavc-threads", "3"),
            ("sws-scaler", "fast-bilinear"),
        ] {
            view.set_option(key, value);
        }

        // Animated pictures (GIF / APNG / WebP) keep playing in a loop.
        if matches!(Path::new(source).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref(), Some("gif" | "png" | "apng" | "webp")) {
            view.set_option("loop-file", "inf");
        }

        if unsafe { (api.initialize)(mpv) } < 0 {
            return Err("libmpv: initialisation failed".into());
        }

        let api_type = CString::new("sw").unwrap();
        let mut params = [
            RenderParam { kind: PARAM_API_TYPE, data: api_type.as_ptr() as *mut c_void },
            RenderParam { kind: 0, data: ptr::null_mut() },
        ];
        let mut render: *mut c_void = ptr::null_mut();
        let created = unsafe { (api.render_context_create)(&mut render, mpv, params.as_mut_ptr()) };
        if created < 0 || render.is_null() {
            return Err("libmpv: the software video renderer isn't available (libmpv too old?)".into());
        }
        view.render = render;
        unsafe {
            (api.render_context_set_update_callback)(render, Some(on_update), Arc::as_ptr(&view.shared) as *mut c_void);
        }
        let (addr, shared) = (render as usize, view.shared.clone());
        view.thread = Some(std::thread::spawn(move || render_loop(api, addr, shared)));

        view.command(&["loadfile", source]);
        Ok(view)
    }

    /// Current playback position, seconds (as of the last frame drawn).
    pub fn position(&self) -> f64 {
        self.pos
    }

    /// Jump to an absolute position (seconds), exact rather than to the nearest keyframe.
    pub fn seek_abs(&mut self, seconds: f64) {
        self.scrub_req = true;
        let target = seconds.max(0.0);
        self.pos = target;
        self.command(&["seek", &format!("{target:.3}"), "absolute+exact"]);
    }

    /// Mute the sound while seeking (used for project sequences, where scrubbing would only crackle).
    pub fn set_scrub_mute(&mut self, on: bool) {
        self.scrub_mute = on;
    }

    fn scrub(&mut self, now: f64) {
        if !self.scrub_mute {
            return;
        }
        if !self.scrub_muted && self.get_flag("mute") != Some(true) {
            self.set_prop("mute", "yes");
            self.scrub_muted = true;
        }
        self.scrub_until = now + 0.35;
    }

    // ---- thin wrappers over the C API ----

    fn set_option(&self, key: &str, value: &str) {
        if let (Ok(k), Ok(v)) = (CString::new(key), CString::new(value)) {
            unsafe { (self.api.set_option_string)(self.mpv, k.as_ptr(), v.as_ptr()) };
        }
    }

    fn set_prop(&self, key: &str, value: &str) {
        if let (Ok(k), Ok(v)) = (CString::new(key), CString::new(value)) {
            unsafe { (self.api.set_property_string)(self.mpv, k.as_ptr(), v.as_ptr()) };
        }
    }

    fn command(&self, args: &[&str]) {
        let owned: Vec<CString> = args.iter().filter_map(|a| CString::new(*a).ok()).collect();
        let mut pointers: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        pointers.push(ptr::null());
        unsafe { (self.api.command)(self.mpv, pointers.as_ptr()) };
    }

    fn get_f64(&self, key: &str) -> Option<f64> {
        let k = CString::new(key).ok()?;
        let mut value = 0f64;
        let rc = unsafe { (self.api.get_property)(self.mpv, k.as_ptr(), FMT_DOUBLE, &mut value as *mut f64 as *mut c_void) };
        (rc >= 0).then_some(value)
    }

    /// This file has a picture (a video, not a sound).
    pub fn is_video(&self) -> bool {
        self.has_video == Some(true)
    }

    /// True while a video (not a sound) is playing: the window then asks the system not to sleep.
    pub fn playing_video(&self) -> bool {
        self.playing_video
    }

    fn get_flag(&self, key: &str) -> Option<bool> {
        let k = CString::new(key).ok()?;
        let mut value: c_int = 0;
        let rc = unsafe { (self.api.get_property)(self.mpv, k.as_ptr(), FMT_FLAG, &mut value as *mut c_int as *mut c_void) };
        (rc >= 0).then_some(value != 0)
    }

    fn get_string(&self, key: &str) -> Option<String> {
        let k = CString::new(key).ok()?;
        unsafe {
            let raw = (self.api.get_property_string)(self.mpv, k.as_ptr());
            if raw.is_null() {
                return None;
            }
            let text = CStr::from_ptr(raw).to_string_lossy().into_owned();
            (self.api.free)(raw as *mut c_void);
            Some(text)
        }
    }

    pub fn status(&self) -> String {
        let kind = match self.has_video {
            Some(true) => "Video",
            Some(false) => "Audio",
            None => "Media",
        };
        format!("{kind}  {} / {}", fmt_time(self.pos), fmt_time(self.dur))
    }

    /// The window shape this media wants (audio: a small player; video: the picture's shape).
    pub fn window_hint(&self) -> Option<WindowHint> {
        match self.has_video {
            Some(false) => Some(if self.mini { WindowHint::Mini } else { WindowHint::Audio }),
            Some(true) => self.video_size.map(|(w, h)| WindowHint::Video { w, h, extra_w: 0.0 }),
            None => None,
        }
    }

    /// Look at every track mpv found in the file. `Some(true)`: a real video track; `Some(false)`: audio only;
    /// `None`: the track list isn't there yet.
    ///
    /// A video track counts when it is not cover art (`albumart`) and either is not a still picture (`image`) or has
    /// a frame rate, so an mp3 / m4a with an embedded cover stays audio and a .webm / .mkv / .mp4 with moving
    /// pictures is video.
    fn probe_kind(&self) -> Option<bool> {
        let count = self.get_f64("track-list/count")? as usize;
        if count == 0 {
            return None;
        }
        let (mut audio, mut video) = (false, false);
        for i in 0..count.min(64) {
            match self.get_string(&format!("track-list/{i}/type")).as_deref() {
                Some("video") => {
                    let flag = |name: &str| self.get_string(&format!("track-list/{i}/{name}")).map_or(false, |v| v == "yes");
                    let fps = self.get_f64(&format!("track-list/{i}/demux-fps")).unwrap_or(0.0);
                    if !flag("albumart") && (!flag("image") || fps > 1.0) {
                        video = true;
                    }
                }
                Some("audio") => audio = true,
                _ => {}
            }
        }
        if video {
            Some(true)
        } else if audio {
            Some(false)
        } else {
            None
        }
    }

    fn current_track_is_video(&self) -> bool {
        let has_track = self.get_string("current-tracks/video/id").is_some();
        let cover = self.get_string("current-tracks/video/albumart").map(|v| v == "yes").unwrap_or(false);
        has_track && !cover
    }

    /// Audio only (no real video track): the title bar then offers the mini player.
    pub fn is_audio(&self) -> bool {
        self.has_video == Some(false)
    }

    pub fn is_mini(&self) -> bool {
        self.mini && self.has_video == Some(false)
    }

    pub fn set_mini(&mut self, on: bool) {
        self.mini = on;
    }

    // ---- tracks and subtitles ----

    fn refresh_tracks(&mut self, now: f64) {
        self.tracks_at = now;
        let count = self.get_f64("track-list/count").unwrap_or(0.0) as usize;
        let (mut audio, mut subs) = (Vec::new(), Vec::new());
        for i in 0..count.min(128) {
            let kind = self.get_string(&format!("track-list/{i}/type")).unwrap_or_default();
            if kind != "audio" && kind != "sub" {
                continue;
            }
            let field = |name: &str| self.get_string(&format!("track-list/{i}/{name}")).unwrap_or_default();
            let Some(id) = self.get_f64(&format!("track-list/{i}/id")) else { continue };
            let id = id as i64;
            let (lang, title, codec) = (language_name(&field("lang")), field("title"), field("codec"));
            let selected = field("selected") == "yes";
            let external = field("external") == "yes";
            let label = if kind == "sub" && external {
                let file = field("external-filename");
                let name = Path::new(&file).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(file);
                format!("{} (file)", if name.is_empty() { format!("Subtitle {id}") } else { name })
            } else {
                let mut label = if lang.is_empty() { format!("Track {id}") } else { lang };
                if !title.is_empty() && !label.eq_ignore_ascii_case(&title) {
                    label = format!("{label} - {title}");
                }
                let channels = self.get_f64(&format!("track-list/{i}/demux-channel-count")).unwrap_or(0.0) as u32;
                let mut extra = Vec::new();
                if !codec.is_empty() {
                    extra.push(codec);
                }
                if kind == "audio" && channels > 0 {
                    extra.push(format!("{channels} ch"));
                }
                if extra.is_empty() { label } else { format!("{label} ({})", extra.join(", ")) }
            };
            let track = Track { id, label, selected };
            if kind == "audio" { audio.push(track) } else { subs.push(track) }
        }
        self.audio_tracks = audio;
        self.sub_tracks = subs;
    }

    fn set_audio_track(&mut self, id: i64, now: f64) {
        self.set_prop("aid", &id.to_string());
        let label = self.audio_tracks.iter().find(|t| t.id == id).map(|t| t.label.clone()).unwrap_or_default();
        self.show_osd(format!("Audio: {label}"), now);
        self.tracks_at = -10.0;
    }

    /// `None` switches the subtitles off.
    fn set_sub_track(&mut self, id: Option<i64>, now: f64) {
        match id {
            Some(id) => {
                self.set_prop("sid", &id.to_string());
                self.set_prop("sub-visibility", "yes");
                let label = self.sub_tracks.iter().find(|t| t.id == id).map(|t| t.label.clone()).unwrap_or_default();
                self.show_osd(format!("Subtitles: {label}"), now);
            }
            None => {
                self.set_prop("sid", "no");
                self.show_osd("Subtitles: off".to_string(), now);
            }
        }
        self.tracks_at = -10.0;
    }

    /// Key J: off -> first subtitle track -> next ... -> off.
    fn cycle_subtitles(&mut self, now: f64) {
        let current = self.sub_tracks.iter().position(|t| t.selected);
        let next = match current {
            None => self.sub_tracks.first().map(|t| t.id),
            Some(i) => self.sub_tracks.get(i + 1).map(|t| t.id),
        };
        if self.sub_tracks.is_empty() {
            self.show_osd("No subtitles in this file (use the Subtitles button to load a file)".to_string(), now);
        } else {
            self.set_sub_track(next, now);
        }
    }

    /// Key A: the next audio track.
    fn cycle_audio(&mut self, now: f64) {
        if self.audio_tracks.len() < 2 {
            self.show_osd("Only one audio track".to_string(), now);
            return;
        }
        let current = self.audio_tracks.iter().position(|t| t.selected).unwrap_or(0);
        let next = self.audio_tracks[(current + 1) % self.audio_tracks.len()].id;
        self.set_audio_track(next, now);
    }

    fn pick_subtitle_file(&mut self, ctx: &egui::Context) {
        if self.sub_dialog.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let job_ctx = ctx.clone();
        std::thread::spawn(move || {
            let picked = rfd::FileDialog::new()
                .set_title("Choose a subtitle file")
                .add_filter("Subtitles (SRT, ASS, SSA, VTT)", &["srt", "ass", "ssa", "vtt", "sub"])
                .pick_file();
            let _ = tx.send(picked);
            job_ctx.request_repaint();
        });
        self.sub_dialog = Some(rx);
    }

    fn add_subtitle_file(&mut self, path: &Path, now: f64) {
        self.command(&["sub-add", &path.to_string_lossy(), "select"]);
        self.set_prop("sub-visibility", "yes");
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.show_osd(format!("Subtitles: {name}"), now);
        self.tracks_at = -10.0;
    }

    /// True while the "Load subtitle file" dialog is open (the window must not treat the lost focus as "click away").
    pub fn dialog_open(&self) -> bool {
        self.sub_dialog.is_some()
    }

    /// Status bar (right end), videos only: the "Audio" and "Subtitles" menus. The first thing added is the
    /// right-most, so Audio sits right of Subtitles.
    pub fn track_buttons(&mut self, ui: &mut egui::Ui) {
        if self.has_video != Some(true) {
            return;
        }
        use egui::text::{LayoutJob, TextFormat};
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        let gray = Color32::from_gray(215);
        let button_text = |icon: &str, text: &str| {
            let mut job = LayoutJob::default();
            job.append(icon, 0.0, TextFormat {
                font_id: FontId::new(16.0, theme::icon_family()),
                color: gray,
                valign: egui::Align::Center,
                ..Default::default()
            });
            job.append(&format!("  {text}"), 0.0, TextFormat {
                font_id: FontId::proportional(13.5),
                color: gray,
                valign: egui::Align::Center,
                ..Default::default()
            });
            job
        };

        // Audio track (language): only when there is a choice.
        if self.audio_tracks.len() > 1 {
            let mut pick: Option<i64> = None;
            let tracks = self.audio_tracks.clone();
            let reply = ui.menu_button(button_text(icons::SPEAKER_HIGH, "Audio"), |ui| {
                ui.set_min_width(240.0);
                for t in &tracks {
                    if ui.selectable_label(t.selected, &t.label).clicked() {
                        pick = Some(t.id);
                        ui.close_menu();
                    }
                }
            });
            reply.response.on_hover_text("Audio track / language (key A)");
            if let Some(id) = pick {
                self.set_audio_track(id, now);
            }
        }

        // Subtitles: embedded tracks, off, or a file.
        let mut pick: Option<Option<i64>> = None;
        let mut load = false;
        let tracks = self.sub_tracks.clone();
        let none_selected = !tracks.iter().any(|t| t.selected);
        let busy = self.sub_dialog.is_some();
        let reply = ui.menu_button(button_text(icons::FILE_TXT, "Subtitles"), |ui| {
            ui.set_min_width(260.0);
            if ui.selectable_label(none_selected, "Off").clicked() {
                pick = Some(None);
                ui.close_menu();
            }
            for t in &tracks {
                if ui.selectable_label(t.selected, &t.label).clicked() {
                    pick = Some(Some(t.id));
                    ui.close_menu();
                }
            }
            ui.separator();
            if ui.add_enabled(!busy, egui::Button::new("Load subtitle file… (SRT, ASS, SSA)")).clicked() {
                load = true;
                ui.close_menu();
            }
            if tracks.is_empty() {
                ui.add(egui::Label::new(RichText::new("No subtitles in this file.").small().weak()));
            }
        });
        reply.response.on_hover_text("Subtitles (key J)");
        if let Some(choice) = pick {
            self.set_sub_track(choice, now);
        }
        if load {
            self.pick_subtitle_file(&ctx);
        }
    }

    // ---- waveform ----

    fn start_waveform(&mut self, ctx: &egui::Context) {
        if self.wave.is_some() || self.source.starts_with("edl://") {
            return;
        }
        let shared = Arc::new(WaveShared { state: Mutex::new(WaveState::Pending), cancel: AtomicBool::new(false) });
        let (source, job, job_ctx) = (self.source.clone(), shared.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| analyse_waveform(&source, &job))).ok().flatten();
            if let Ok(mut state) = job.state.lock() {
                *state = match result {
                    Some(peaks) => WaveState::Ready(peaks),
                    None => WaveState::Failed,
                };
            }
            job_ctx.request_repaint();
        });
        self.wave = Some(shared);
    }

    /// The real waveform of the file, the played part in colour; click or drag to seek.
    fn waveform(&mut self, ui: &mut egui::Ui, rect: Rect, state: &PlayState) {
        let Some(wave) = self.wave.clone() else { return };
        let response = ui.interact(rect, ui.id().with("waveform"), Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        let mid = rect.center().y;
        let mut seek_to: Option<f64> = None;
        if let Ok(guard) = wave.state.lock() {
            match &*guard {
                WaveState::Pending => {
                    painter.line_segment([pos2(rect.left(), mid), pos2(rect.right(), mid)], egui::Stroke::new(2.0, Color32::from_gray(60)));
                    painter.text(rect.center() - vec2(0.0, 14.0), Align2::CENTER_CENTER, "Analysing audio…", FontId::proportional(13.0), Color32::from_gray(130));
                    ui.ctx().request_repaint_after(Duration::from_millis(150));
                }
                WaveState::Failed => {
                    painter.line_segment([pos2(rect.left(), mid), pos2(rect.right(), mid)], egui::Stroke::new(2.0, Color32::from_gray(60)));
                }
                WaveState::Ready(peaks) => {
                    let frac = if state.dur > 0.0 { (state.pos / state.dur).clamp(0.0, 1.0) as f32 } else { 0.0 };
                    // One solid shape: hills and valleys of the loudness, mirrored around the middle line.
                    let n = ((rect.width() / 2.0).floor() as usize).clamp(24, 600);
                    let raw: Vec<f32> = (0..n)
                        .map(|i| {
                            let from = i * peaks.len() / n;
                            let to = (((i + 1) * peaks.len()) / n).max(from + 1).min(peaks.len());
                            (peaks[from..to].iter().sum::<f32>() / (to - from) as f32).clamp(0.0, 1.0)
                        })
                        .collect();
                    // Smooth with a small moving window so it flows instead of spiking.
                    let smooth: Vec<f32> = (0..n)
                        .map(|i| {
                            let (mut sum, mut weight) = (0.0f32, 0.0f32);
                            for d in -2i32..=2 {
                                let j = (i as i32 + d).clamp(0, n as i32 - 1) as usize;
                                let w = 3.0 - d.abs() as f32;
                                sum += raw[j] * w;
                                weight += w;
                            }
                            sum / weight
                        })
                        .collect();
                    // Stretch so the loudest hill reaches the top and quiet parts fall into real valleys.
                    let top_value = smooth.iter().cloned().fold(0.0f32, f32::max).max(0.05);
                    let smooth: Vec<f32> = smooth.iter().map(|v| ((v / top_value).clamp(0.0, 1.0)).powf(1.7).max(0.04)).collect();
                    let step = rect.width() / (n - 1) as f32;
                    let half_max = rect.height() * 0.5;
                    let top_line: Vec<egui::Pos2> = smooth.iter().enumerate().map(|(i, v)| pos2(rect.left() + i as f32 * step, mid - (v * half_max).max(1.0))).collect();
                    let bottom_line: Vec<egui::Pos2> = smooth.iter().enumerate().map(|(i, v)| pos2(rect.left() + i as f32 * step, mid + (v * half_max).max(1.0))).collect();
                    let head_x = rect.left() + frac * rect.width();
                    for (clip, color) in [
                        (Rect::from_min_max(rect.left_top(), pos2(head_x, rect.bottom())), PLAYED),
                        (Rect::from_min_max(pos2(head_x, rect.top()), rect.right_bottom()), Color32::from_gray(92)),
                    ] {
                        let p = painter.with_clip_rect(clip.intersect(rect));
                        let mut mesh = egui::Mesh::default();
                        for i in 0..n {
                            mesh.colored_vertex(top_line[i], color);
                            mesh.colored_vertex(bottom_line[i], color);
                        }
                        for i in 0..n - 1 {
                            let k = (i * 2) as u32;
                            mesh.add_triangle(k, k + 1, k + 2);
                            mesh.add_triangle(k + 1, k + 3, k + 2);
                        }
                        p.add(egui::Shape::mesh(mesh));
                        // A thin edge line in the same colour smooths the outline.
                        p.add(egui::Shape::line(top_line.clone(), egui::Stroke::new(1.2, color)));
                        p.add(egui::Shape::line(bottom_line.clone(), egui::Stroke::new(1.2, color)));
                    }
                    let head = rect.left() + frac * rect.width();
                    painter.line_segment([pos2(head, rect.top()), pos2(head, rect.bottom())], egui::Stroke::new(1.5, Color32::from_white_alpha(200)));
                }
            }
        }
        if response.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if (response.clicked() || response.dragged()) && state.dur > 0.0 {
            if let Some(p) = response.interact_pointer_pos() {
                seek_to = Some((((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64) * state.dur);
            }
        }
        if let Some(t) = seek_to {
            self.seek_abs(t);
        }
    }

    fn show_osd(&mut self, text: String, now: f64) {
        self.osd = Some((text, now));
    }

    fn set_volume(&mut self, volume: f64, now: f64) {
        let v = volume.clamp(0.0, 100.0);
        self.set_prop("volume", &format!("{v:.0}"));
        self.show_osd(format!("Volume {v:.0}%"), now);
    }

    fn seek_by(&mut self, seconds: f64, now: f64) {
        self.scrub(now);
        self.command(&["seek", &format!("{seconds:.3}"), "relative+keyframes"]);
        let target = (self.pos + seconds).clamp(0.0, self.dur.max(0.0));
        self.show_osd(format!("{} / {}", fmt_time(target), fmt_time(self.dur)), now);
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        ctx.request_repaint_after(Duration::from_millis(100));

        if self.scrub_req {
            self.scrub_req = false;
            self.scrub(now);
        }
        if self.scrub_muted && now >= self.scrub_until && self.seek_drag.is_none() {
            self.set_prop("mute", "no");
            self.scrub_muted = false;
        }
        self.pos = self.get_f64("time-pos").unwrap_or(self.pos);
        self.dur = self.get_f64("duration").unwrap_or(self.dur);
        let state = PlayState {
            pos: self.pos,
            dur: self.dur,
            paused: self.get_flag("pause").unwrap_or(false),
            ended: self.get_flag("eof-reached").unwrap_or(false),
            muted: self.get_flag("mute").unwrap_or(false) && !self.scrub_muted,
            volume: self.get_f64("volume").unwrap_or(80.0),
        };

        self.playing_video = self.has_video == Some(true) && !state.paused && !state.ended;
        if self.has_video.is_none() {
            // Audio or video? Decided from the file's own track list, and only once mpv has filled it in (the
            // duration is known a moment before the tracks are chosen: deciding on that made some videos look like
            // audio).
            let first = *self.first_seen.get_or_insert(now);
            self.has_video = self.probe_kind().or_else(|| {
                // Safety net for an odd file whose track list never shows up: after a few seconds use the playing track.
                if now - first > 4.0 && self.dur > 0.0 {
                    Some(self.current_track_is_video())
                } else {
                    None
                }
            });
        }
        if self.has_video == Some(false) {
            self.start_waveform(&ctx);
        }
        if self.has_video == Some(true) && now - self.tracks_at > 1.5 {
            self.refresh_tracks(now);
        }
        // The subtitle file dialog finished?
        let polled = self.sub_dialog.as_ref().map(|rx| rx.try_recv());
        match polled {
            Some(Ok(picked)) => {
                self.sub_dialog = None;
                if let Some(path) = picked {
                    self.add_subtitle_file(&path, now);
                }
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => self.sub_dialog = None,
            _ => {}
        }
        // A subtitle file dropped onto the video.
        if self.has_video == Some(true) {
            let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
            for path in dropped {
                let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
                if matches!(ext.as_str(), "srt" | "ass" | "ssa" | "vtt" | "sub") {
                    self.add_subtitle_file(&path, now);
                }
            }
        }
        if self.has_video == Some(true) && self.video_size.is_none() {
            let size = |w: Option<f64>, h: Option<f64>| match (w, h) {
                (Some(w), Some(h)) if w > 1.0 && h > 1.0 => Some((w as f32, h as f32)),
                _ => None,
            };
            self.video_size = size(self.get_f64("video-params/dw"), self.get_f64("video-params/dh"))
                .or_else(|| size(self.get_f64("video-params/w"), self.get_f64("video-params/h")));
        }
        if self.title.is_empty() {
            if let Some(t) = self.get_string("media-title") {
                self.title = t;
            }
            let artist = self.get_string("metadata/by-key/artist").unwrap_or_default();
            let album = self.get_string("metadata/by-key/album").unwrap_or_default();
            self.detail = [artist, album].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("  ·  ");
        }

        // Keyboard: Enter/K play-pause (Space too in a hand-pinned window), Left/Right seek 5 s,
        // + / - volume, M mute, Home restart.
        let space_plays = crate::window::space_plays_media();
        let (toggle, left, right, louder, quieter, mute_key, home) = ctx.input(|i| {
            (
                i.key_pressed(Key::Enter) || i.key_pressed(Key::K) || (space_plays && i.key_pressed(Key::Space)),
                i.key_pressed(Key::ArrowLeft),
                i.key_pressed(Key::ArrowRight),
                i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals),
                i.key_pressed(Key::Minus),
                i.key_pressed(Key::M),
                i.key_pressed(Key::Home),
            )
        });
        let mut acts = Actions { toggle_play: toggle, toggle_mute: mute_key };
        if left {
            self.seek_by(-5.0, now);
        }
        if right {
            self.seek_by(5.0, now);
        }
        if home {
            self.command(&["seek", "0", "absolute"]);
        }
        if self.has_video == Some(true) && !ctx.wants_keyboard_input() {
            let (sub_key, audio_key) = ctx.input(|i| (i.key_pressed(Key::J), i.key_pressed(Key::A) && !i.modifiers.command));
            if sub_key {
                self.cycle_subtitles(now);
            }
            if audio_key {
                self.cycle_audio(now);
            }
        }
        if louder || quieter {
            self.set_volume(state.volume + if louder { 5.0 } else { -5.0 }, now);
        }

        // Newest video frame -> texture.
        let frame = self.shared.frame.lock().ok().and_then(|mut slot| slot.take());
        if let Some(frame) = frame {
            let image = egui::ColorImage::from_rgba_unmultiplied([frame.w, frame.h], &frame.rgba);
            match self.texture.as_mut() {
                Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                None => self.texture = Some(ctx.load_texture("video", image, egui::TextureOptions::LINEAR)),
            }
        }

        let area = ui.available_rect_before_wrap();
        ui.allocate_rect(area, Sense::hover());

        // Touchpad gestures over the player: two-finger swipe up/down = volume,
        // left/right = seek at half the speed of the finger (a swipe across the seek bar moves half the track).
        let over = ctx.input(|i| i.pointer.hover_pos()).map_or(false, |p| area.contains(p));
        if over {
            let (scroll, modifier) = ctx.input(|i| (i.raw_scroll_delta, i.modifiers.ctrl || i.modifiers.alt));
            if !modifier && (scroll.x != 0.0 || scroll.y != 0.0) {
                if scroll.y.abs() >= scroll.x.abs() {
                    self.set_volume(state.volume + scroll.y as f64 * 0.12, now);
                } else if state.dur > 0.0 {
                    let bar_width = (area.width() - 130.0).max(100.0) as f64;
                    self.seek_by(scroll.x as f64 / bar_width * 0.5 * state.dur, now);
                }
            }
        }

        match self.has_video {
            Some(true) => self.video_surface(ui, &ctx, area, &state, now, &mut acts),
            Some(false) if self.mini => self.mini_panel(ui, area, &state, &mut acts),
            Some(false) => self.audio_panel(ui, area, &state, &mut acts),
            None => {
                ui.painter().text(
                    area.center(),
                    Align2::CENTER_CENTER,
                    "Opening…",
                    FontId::proportional(16.0),
                    Color32::GRAY,
                );
            }
        }

        // The little message ("Volume 65%").
        if let Some((text, started)) = self.osd.clone() {
            let age = now - started;
            if age < 1.4 {
                let alpha = ((1.4 - age) / 0.4).clamp(0.0, 1.0) as f32;
                let galley = ui.painter().layout_no_wrap(
                    text,
                    FontId::proportional(18.0),
                    Color32::from_white_alpha((255.0 * alpha) as u8),
                );
                let size = galley.size() + vec2(28.0, 14.0);
                let rect = Rect::from_center_size(pos2(area.center().x, area.top() + 44.0), size);
                ui.painter().rect_filled(rect, 14.0, Color32::from_black_alpha((190.0 * alpha) as u8));
                ui.painter().galley(rect.center() - galley.size() / 2.0, galley, Color32::WHITE);
                ctx.request_repaint();
            } else {
                self.osd = None;
            }
        }

        if acts.toggle_play {
            if state.ended {
                self.command(&["seek", "0", "absolute"]);
                self.set_prop("pause", "no");
            } else {
                self.set_prop("pause", if state.paused { "no" } else { "yes" });
            }
        }
        if acts.toggle_mute {
            self.set_prop("mute", if state.muted { "no" } else { "yes" });
        }
    }

    /// The picture fills the whole area; the controls fade in over its bottom edge while the pointer is
    /// moving (or the video is paused) and fade out again.
    fn video_surface(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, area: Rect, state: &PlayState, now: f64, acts: &mut Actions) {
        // Tell the render thread what size to draw at (physical pixels, capped for speed).
        let ppp = ctx.pixels_per_point();
        let mut w = (area.width() * ppp).round().max(16.0) as u32;
        let mut h = (area.height() * ppp).round().max(16.0) as u32;
        if w > MAX_VIDEO_WIDTH {
            h = (h as f32 * MAX_VIDEO_WIDTH as f32 / w as f32).round().max(16.0) as u32;
            w = MAX_VIDEO_WIDTH;
        }
        if self.shared.want_w.swap(w, Ordering::Relaxed) != w || self.shared.want_h.swap(h, Ordering::Relaxed) != h {
            self.shared.wake_up();
        }
        ui.painter().rect_filled(area, 6.0, Color32::BLACK);
        if let Some(texture) = &self.texture {
            ui.painter().image(texture.id(), area, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        }

        let hover = ctx.input(|i| i.pointer.hover_pos()).filter(|p| area.contains(*p));
        if hover.is_some() && ctx.input(|i| i.pointer.delta() != egui::Vec2::ZERO || i.pointer.any_pressed()) {
            self.last_motion = now;
        }
        let controls_height = 100.0;
        let controls = Rect::from_min_max(pos2(area.min.x, area.max.y - controls_height), area.max);
        let over_controls = hover.map_or(false, |p| controls.contains(p));
        let show = state.paused || state.ended || self.seek_drag.is_some() || over_controls || now - self.last_motion < 2.5;
        let alpha = ctx.animate_bool_with_time(ui.id().with("controls_fade"), show, 0.2);

        // Click the picture to play / pause (the controls, drawn after this, take their own clicks).
        let surface = ui.interact(area, ui.id().with("video_surface"), Sense::click());
        if surface.clicked() {
            acts.toggle_play = true;
        }

        if alpha > 0.01 {
            // A soft dark gradient behind the controls.
            let mut mesh = egui::epaint::Mesh::default();
            let top = Color32::from_black_alpha(0);
            let bottom = Color32::from_black_alpha((205.0 * alpha) as u8);
            mesh.colored_vertex(controls.left_top(), top);
            mesh.colored_vertex(controls.right_top(), top);
            mesh.colored_vertex(controls.right_bottom(), bottom);
            mesh.colored_vertex(controls.left_bottom(), bottom);
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(0, 2, 3);
            ui.painter().add(egui::Shape::mesh(mesh));
            self.controls(ui, controls, state, acts, alpha);
        } else if hover.is_some() && !state.paused {
            ctx.set_cursor_icon(CursorIcon::None);
        }
    }

    /// The mini player: the file name (drag it to move the window) with "back" and "close" buttons, and under it the
    /// seek bar, play / pause, mute and volume.
    fn mini_panel(&mut self, ui: &mut egui::Ui, area: Rect, state: &PlayState, acts: &mut Actions) {
        let ctx = ui.ctx().clone();
        let top = Rect::from_min_size(area.min, vec2(area.width(), 36.0));
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(top.shrink2(vec2(10.0, 3.0))), |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let width = (ui.available_width() - 2.0 * 36.0 - 4.0).max(10.0);
                let (rect, response) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click_and_drag());
                ui.painter().text(
                    rect.left_center() + vec2(2.0, 0.0),
                    Align2::LEFT_CENTER,
                    icons::MUSIC_NOTE,
                    FontId::new(16.0, theme::icon_family()),
                    Color32::from_rgb(168, 158, 255),
                );
                let name = if self.name.is_empty() { self.title.as_str() } else { self.name.as_str() };
                ui.painter().with_clip_rect(rect).text(
                    rect.left_center() + vec2(24.0, 0.0),
                    Align2::LEFT_CENTER,
                    name,
                    FontId::proportional(13.5),
                    Color32::from_gray(235),
                );
                if response.drag_started() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                if theme::icon_button(ui, icons::ARROWS_OUT, "Back to the full player", false, true).clicked() {
                    self.mini = false;
                }
                if theme::icon_button(ui, icons::X, "Close", false, true).clicked() {
                    crate::window::fast_exit();
                }
            });
        });
        let controls = Rect::from_min_max(pos2(area.min.x, area.min.y + 36.0), area.max);
        self.controls(ui, controls, state, acts, 1.0);
    }

    /// A compact player: a cover tile and the title on top, the controls underneath.
    fn audio_panel(&mut self, ui: &mut egui::Ui, area: Rect, state: &PlayState, acts: &mut Actions) {
        let controls_height = 84.0;
        let top = Rect::from_min_max(area.min, pos2(area.max.x, area.max.y - controls_height));
        let tile_side = (top.height() - 36.0).clamp(80.0, 150.0);
        let tile = Rect::from_min_size(top.min + vec2(22.0, 18.0), vec2(tile_side, tile_side));
        ui.painter().rect_filled(tile, 14.0, Color32::from_rgb(46, 46, 58));
        ui.painter().text(
            tile.center(),
            Align2::CENTER_CENTER,
            icons::MUSIC_NOTE,
            FontId::new(tile_side * 0.46, theme::icon_family()),
            Color32::from_rgb(168, 158, 255),
        );

        let text_rect = Rect::from_min_max(pos2(tile.right() + 22.0, tile.top()), pos2(top.right() - 22.0, tile.bottom()));
        // The title never takes more than two lines. A longer one ends after a whole word with "…" (never in the
        // middle of a word); the full name is in the tooltip. The window keeps its size.
        let full_title = if self.title.is_empty() { "Audio" } else { self.title.as_str() };
        let title = theme::word_fit(ui, full_title, FontId::proportional(21.0), text_rect.width(), 2);
        let title_rect = ui
            .allocate_new_ui(egui::UiBuilder::new().max_rect(text_rect), |ui| {
                ui.add(egui::Label::new(RichText::new(title).size(21.0).strong().color(Color32::WHITE)).wrap_mode(egui::TextWrapMode::Wrap))
                    .on_hover_text(full_title)
                    .rect
            })
            .inner;
        let mut y = title_rect.bottom() + 4.0;
        if !self.detail.is_empty() {
            let r = ui.painter().text(pos2(text_rect.left(), y), Align2::LEFT_TOP, self.detail.as_str(), FontId::proportional(13.5), Color32::GRAY);
            y = r.bottom() + 2.0;
        }
        let r = ui.painter().text(pos2(text_rect.left(), y), Align2::LEFT_TOP, fmt_time(state.dur), FontId::monospace(13.0), Color32::GRAY);
        y = r.bottom() + 6.0;

        // The waveform: a low band under the text, above the seek bar (at most 44 px high).
        let wave_bottom = top.bottom() - 8.0;
        let wave_h = (wave_bottom - y).min(44.0);
        let mut content_bottom = tile.bottom();
        if wave_h >= 18.0 && text_rect.width() > 80.0 {
            content_bottom = content_bottom.max(y + wave_h);
            // Right under the text (the free room is below it), not down against the seek bar.
            let wave_rect = Rect::from_min_max(pos2(text_rect.left(), y), pos2(text_rect.right(), y + wave_h));
            self.waveform(ui, wave_rect, state);
        }

        // The seek bar and buttons follow right under the cover and waveform (no gap), and never sink below the
        // bottom of the window.
        let controls_top = (content_bottom + 6.0).min(area.max.y - controls_height);
        let controls = Rect::from_min_max(pos2(area.min.x, controls_top), pos2(area.max.x, controls_top + controls_height));
        self.controls(ui, controls, state, acts, 1.0);
    }

    /// Seek bar with times, then play / mute / volume centred underneath.
    fn controls(&mut self, ui: &mut egui::Ui, rect: Rect, state: &PlayState, acts: &mut Actions, alpha: f32) {
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(rect.shrink2(vec2(18.0, 8.0))), |ui| {
            ui.set_opacity(alpha);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    let shown = self.seek_drag.unwrap_or(state.pos);
                    ui.label(RichText::new(fmt_time(shown)).monospace().color(Color32::from_gray(235)));
                    let bar_width = (ui.available_width() - 66.0).max(60.0);
                    let fraction = if state.dur > 0.0 { (shown / state.dur) as f32 } else { 0.0 };
                    let (response, new) = progress_bar(ui, bar_width, fraction);
                    if let Some(f) = new {
                        let target = f as f64 * state.dur;
                        if response.dragged() {
                            self.scrub(ui.ctx().input(|i| i.time));
                            self.seek_drag = Some(target);
                            self.command(&["seek", &format!("{target:.3}"), "absolute+keyframes"]);
                        }
                        if response.drag_stopped() || (response.clicked() && !response.dragged()) {
                            self.scrub(ui.ctx().input(|i| i.time));
                            self.command(&["seek", &format!("{target:.3}"), "absolute+exact"]);
                            self.seek_drag = None;
                        }
                    }
                    if response.drag_stopped() {
                        self.seek_drag = None;
                    }
                    ui.label(RichText::new(fmt_time(state.dur)).monospace().color(Color32::from_gray(235)));
                });

                ui.horizontal(|ui| {
                    ui.add_space(((ui.available_width() - 300.0) / 2.0).max(0.0));
                    let play_icon = if state.ended {
                        icons::ARROW_COUNTER_CLOCKWISE
                    } else if state.paused {
                        icons::PLAY
                    } else {
                        icons::PAUSE
                    };
                    if theme::icon_button(ui, play_icon, "Play / pause (Enter, K)", false, true).clicked() {
                        acts.toggle_play = true;
                    }
                    let speaker = if state.muted || state.volume <= 0.5 {
                        icons::SPEAKER_X
                    } else if state.volume < 40.0 {
                        icons::SPEAKER_LOW
                    } else {
                        icons::SPEAKER_HIGH
                    };
                    if theme::icon_button(ui, speaker, "Mute (M)", state.muted, true).clicked() {
                        acts.toggle_mute = true;
                    }
                    let (response, new) = progress_bar(ui, 130.0, (state.volume / 100.0) as f32);
                    if let (Some(f), true) = (new, response.dragged() || response.clicked()) {
                        let now = ui.ctx().input(|i| i.time);
                        self.set_volume(f as f64 * 100.0, now);
                    }
                    ui.label(RichText::new(format!("{:.0}%", state.volume)).color(Color32::from_gray(225)));
                });
            });
        });
    }
}

/// A thin bar whose played part is coloured, with a round handle. Returns the response and, while the
/// pointer is pressing / dragging, the position under it as 0..=1.
fn progress_bar(ui: &mut egui::Ui, width: f32, fraction: f32) -> (egui::Response, Option<f32>) {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 26.0), Sense::click_and_drag());
    let active = response.hovered() || response.dragged();
    let track_height = if active { 6.0 } else { 4.0 };
    let track = Rect::from_center_size(rect.center(), vec2((rect.width() - 12.0).max(1.0), track_height));
    let fraction = fraction.clamp(0.0, 1.0);
    let x = track.min.x + track.width() * fraction;

    let painter = ui.painter();
    painter.rect_filled(track, 3.0, Color32::from_white_alpha(60));
    painter.rect_filled(Rect::from_min_max(track.min, pos2(x, track.max.y)), 3.0, PLAYED);
    painter.circle_filled(pos2(x, track.center().y), if active { 7.5 } else { 5.5 }, Color32::WHITE);

    let new = response
        .interact_pointer_pos()
        .map(|p| ((p.x - track.min.x) / track.width()).clamp(0.0, 1.0));
    (response, new)
}

impl Drop for MediaView {
    fn drop(&mut self) {
        if let Some(wave) = &self.wave {
            wave.cancel.store(true, Ordering::SeqCst);
        }
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.wake_up();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        unsafe {
            if !self.render.is_null() {
                (self.api.render_context_set_update_callback)(self.render, None, ptr::null_mut());
                (self.api.render_context_free)(self.render);
            }
            (self.api.terminate_destroy)(self.mpv);
        }
    }
}

fn fmt_time(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}
