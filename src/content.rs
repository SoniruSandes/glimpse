//! What the preview shows, and how each file type is loaded (background thread) and drawn (UI thread).

use std::{
    sync::Arc,
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
};

use eframe::egui::{self, pos2, text::LayoutJob, vec2, Align2, Color32, FontId, Rect, RichText, Sense, TextFormat, TextStyle};
use egui_extras::{Column, TableBuilder};

use crate::{
    adobe,
    aep::{self, AepInfo},
    highlight,
    appinfo::{self, AppInfo},
    archive::{self, Entry, Listing},
    cards::{AepView, AppView},
    find::{self, FindBar},
    folder::{self, FolderListing},
    htmlview::HtmlView,
    icons,
    markdown::{self, MarkdownView},
    media::{self, MediaView, WindowHint},
    model::{self, ModelView},
    passwords,
    theme,
    office::{self, Block, Sheet, Slide},
    pdf::{self, PdfError, PdfHit, PdfLoaded, PdfMsg, PdfReq},
};

const MAX_TEXT_BYTES: u64 = 1 << 20; // 1 MiB
const MAX_TEXT_LINES: usize = 20_000;
pub(crate) const MAX_IMAGE_SIDE: u32 = 4096;
const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tif", "tiff", "apng"];

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

// ------------------------------------------------------------------------------------------
// Loading (runs off the UI thread)
// ------------------------------------------------------------------------------------------

pub enum Loaded {
    Image(egui::ColorImage),
    /// "No memory limit": a picture bigger than one texture. `overview` is what shows at fit size; `full` (every
    /// pixel, kept in memory) is cut into tiles that are sent to the graphics card only while zoomed in on them.
    ImageTiled { overview: egui::ColorImage, full: Arc<egui::ColorImage> },
    Text { lines: Vec<String>, truncated: bool, hl: Colors },
    Html { path: PathBuf, lines: Vec<String>, truncated: bool, hl: Colors },
    Markdown { path: PathBuf, doc: markdown::MdDoc, lines: Vec<String>, truncated: bool, hl: Colors },
    Pdf(PdfLoaded),
    PdfLocked { path: PathBuf },
    Folder(FolderListing),
    /// A folder shown as a card (icon, item count, size, date) before browsing it.
    FolderCard(FolderListing),
    /// An archive (zip, rar, 7z...) shown as a card first, like a folder.
    ArchiveCard(Listing),
    Table(Vec<Sheet>),
    /// A SQLite database.
    Db(crate::db::Database),
    Torrent(crate::torrent::Torrent),
    Font(crate::fontview::FontInfo),
    Doc(Vec<Block>),
    Slides(Vec<Slide>, PathBuf),
    Archive(Listing),
    Media {
        path: PathBuf,
        #[allow(dead_code)] // the player works out for itself whether the file has a picture
        video: bool,
    },
    Model(Box<model::ModelData>),
    /// A 3D file over the size where the preview asks before opening it.
    BigModel { path: PathBuf, size: u64 },
    App(Box<AppInfo>),
    Aep(Box<AepInfo>),
    /// Any other content plus a side panel of what is inside the document (Photoshop layers, fonts, swatches).
    WithSide { inner: Box<Loaded>, side: Box<adobe::Side> },
    /// A Premiere Pro project.
    Prproj(Box<adobe::prproj::Project>),
    /// An image together with the other images in its folder (Left/Right to browse).
    Gallery { first: Box<Loaded>, files: Vec<PathBuf>, index: usize },
    Unsupported(String),
    Failed(String),
}

fn failed<T>(r: Result<T, String>, ok: impl FnOnce(T) -> Loaded) -> Loaded {
    match r {
        Ok(v) => ok(v),
        Err(e) => Loaded::Failed(e),
    }
}

pub fn load(path: &Path, ctx: &egui::Context) -> Loaded {
    if path.is_dir() {
        return failed(folder::list(path), Loaded::Folder);
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let ext = ext.as_str();

    // An animated GIF / PNG / WebP plays by itself (looping), in a window with the picture's shape: it goes to the player.
    if matches!(ext, "gif" | "png" | "apng" | "webp") && crate::anim::is_animated(path, ext) {
        return Loaded::Media { path: path.to_path_buf(), video: true };
    }
    if IMAGE_EXTS.contains(&ext) {
        return load_image(path);
    }
    // ".ts" is both MPEG transport-stream video and TypeScript source: video has a sync byte every 188 bytes.
    if ext == "ts" && !looks_like_mpeg_ts(path) {
        return load_text(path);
    }
    if media::VIDEO_EXTS.contains(&ext) {
        return Loaded::Media { path: path.to_path_buf(), video: true };
    }
    if media::AUDIO_EXTS.contains(&ext) {
        return Loaded::Media { path: path.to_path_buf(), video: false };
    }
    if model::MODEL_EXTS.contains(&ext) {
        return load_model(path, ext);
    }
    // Photoshop, Illustrator, InDesign, Premiere Pro and the Adobe packages (see adobe/mod.rs).
    if let Some(loaded) = adobe::load(path, ext, ctx) {
        return loaded;
    }
    // SQLite databases (.db, .sqlite ...). A ".db" that is something else (Thumbs.db ...) carries on to the fallbacks.
    if crate::db::EXTS.contains(&ext) && crate::db::is_sqlite(path) {
        return failed(crate::db::Database::open(path), Loaded::Db);
    }
    if crate::fontview::EXTS.contains(&ext) {
        return failed(crate::fontview::FontInfo::open(path), Loaded::Font);
    }
    if crate::torrent::EXTS.contains(&ext) {
        return failed(crate::torrent::Torrent::open(path), Loaded::Torrent);
    }
    match ext {
        "pdf" => load_pdf(path, ctx, None),
        "ai" => {
            // Illustrator files saved with "Create PDF Compatible File" (the default) are PDFs inside.
            if has_pdf_header(path) {
                load_pdf(path, ctx, None)
            } else {
                Loaded::Unsupported(
                    "This Illustrator file has no PDF-compatible preview (it was saved without \"Create PDF Compatible File\").".into(),
                )
            }
        }
        "psd" => load_psd(path),
        "aep" => failed(aep::load(path), |i| Loaded::Aep(Box::new(i))),
        "exe" => failed(appinfo::load(path), |i| Loaded::App(Box::new(i))),
        "lnk" => load_lnk(path, ctx),
        "docx" | "docm" => failed(office::load_docx(path), Loaded::Doc),
        "pptx" | "pptm" => failed(office::load_pptx(path), |slides| Loaded::Slides(slides, path.to_path_buf())),
        "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" => failed(office::load_workbook(path), Loaded::Table),
        "csv" | "tsv" => failed(office::load_csv(path, ext == "tsv"), Loaded::Table),
        "svg" | "svgz" => load_svg(path),
        "html" | "htm" | "xhtml" => match load_text(path) {
            Loaded::Text { lines, truncated, hl } => Loaded::Html { path: path.to_path_buf(), lines, truncated, hl },
            other => other,
        },
        "md" | "markdown" | "mdown" | "mkd" => match load_text(path) {
            Loaded::Text { lines, truncated, hl } => {
                let doc = markdown::parse(&lines.join("\n"), path);
                Loaded::Markdown { path: path.to_path_buf(), doc, lines, truncated, hl }
            }
            other => other,
        },
        "doc" | "ppt" => Loaded::Unsupported(
            "Legacy .doc / .ppt files aren't supported yet (.docx, .pptx and .xlsx are).".into(),
        ),
        _ => {
            if let Some(kind) = archive::kind_for_ext(ext) {
                return failed(archive::list(path, kind), Loaded::Archive);
            }
            load_text(path)
        }
    }
}

fn looks_like_mpeg_ts(path: &Path) -> bool {
    let mut head = Vec::with_capacity(400);
    let Ok(file) = File::open(path) else { return true };
    if file.take(400).read_to_end(&mut head).is_err() {
        return true;
    }
    head.first() == Some(&0x47) && (head.len() <= 188 || head[188] == 0x47)
}

/// A shortcut opened directly (the tray normally resolves it first): preview what it points to.
fn load_lnk(path: &Path, ctx: &egui::Context) -> Loaded {
    match crate::shortcut::target(path) {
        Some(target) if target.exists() => load(&target, ctx),
        Some(target) => Loaded::Failed(format!("The shortcut's target can't be found:\n{}", target.display())),
        None => Loaded::Unsupported("This shortcut doesn't point to a file on this computer".into()),
    }
}

/// 3D models. If an .obj/.stl/.ply turns out not to be a model (e.g. a compiled Windows .obj), fall back to text.
fn load_model(path: &Path, ext: &str) -> Loaded {
    if let Ok(meta) = std::fs::metadata(path) {
        if !crate::limits::unlimited() && meta.len() > model::CONFIRM_BYTES && meta.len() <= model::MAX_FILE_BYTES {
            return Loaded::BigModel { path: path.to_path_buf(), size: meta.len() };
        }
    }
    load_model_now(path, ext)
}

fn load_model_now(path: &Path, ext: &str) -> Loaded {
    match model::load(path) {
        Ok(data) => Loaded::Model(Box::new(data)),
        Err(e) if matches!(ext, "obj" | "stl" | "ply") => match load_text(path) {
            Loaded::Unsupported(_) | Loaded::Failed(_) => Loaded::Failed(e),
            text => text,
        },
        Err(e) => Loaded::Failed(e),
    }
}

const GALLERY_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tif", "tiff", "svg", "svgz", "heic", "heif", "hif", "avif", "jxl", "dng", "cr2", "cr3", "nef", "nrw", "arw", "sr2", "srf", "orf", "rw2", "pef", "raf",
];

fn is_gallery_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| GALLERY_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// "img2" before "img10".
pub(crate) fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Equal,
            (None, _) => return Less,
            (_, None) => return Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let (mut na, mut nb) = (String::new(), String::new());
                while let Some(c) = ai.peek().copied().filter(|c| c.is_ascii_digit()) {
                    na.push(c);
                    ai.next();
                }
                while let Some(c) = bi.peek().copied().filter(|c| c.is_ascii_digit()) {
                    nb.push(c);
                    bi.next();
                }
                let (na, nb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let order = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
                if order != Equal {
                    return order;
                }
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(&y);
                }
                ai.next();
                bi.next();
            }
        }
    }
}

/// Like `load`, but an image opened from a folder also gets its sibling images (Left/Right to browse),
/// like the Windows Photos app. Used for the file you press Space on, not for entries inside folder/archive views.
pub fn load_top(path: &Path, ctx: &egui::Context) -> Loaded {
    // A folder: the macOS-style card first, unless the tray option sends it straight to the folder view.
    if path.is_dir() && !crate::settings::direct_folder() {
        return failed(folder::list(path), Loaded::FolderCard);
    }
    // An archive: the same kind of card (with a zip icon), unless the tray option says "straight to the folder view".
    if !crate::settings::direct_folder() {
        if let Some(kind) = archive::card_kind(path) {
            if let Ok(listing) = archive::list(path, kind) {
                return Loaded::ArchiveCard(listing);
            }
        }
    }
    let loaded = load(path, ctx);
    if !is_gallery_image(path) {
        return loaded;
    }
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let Ok(read_dir) = std::fs::read_dir(&dir) else { return loaded };
    let mut files: Vec<PathBuf> = read_dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_gallery_image(p))
        .collect();
    if files.len() < 2 {
        return loaded;
    }
    let name_of = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    files.sort_by(|a, b| natural_cmp(&name_of(a), &name_of(b)));
    let index = files.iter().position(|p| p.file_name() == path.file_name()).unwrap_or(0);
    Loaded::Gallery { first: Box::new(loaded), files, index }
}

/// SVG: rendered with resvg (pure Rust). Small icons are scaled up, huge drawings down.
fn load_svg(path: &Path) -> Loaded {
    const MAX_SIDE: f32 = 2048.0;
    const SMALL_SIDE: f32 = 1024.0;
    let result = (|| -> Result<egui::ColorImage, String> {
        let data = std::fs::read(path).map_err(|e| e.to_string())?;
        if data.len() > 64 << 20 {
            return Err("SVG file is too large".into());
        }
        let mut options = resvg::usvg::Options::default();
        options.resources_dir = path.parent().map(Path::to_path_buf);
        // Scanning system fonts is slow; only do it when the drawing has text.
        if data.windows(5).any(|w| w == b"<text") {
            std::sync::Arc::make_mut(&mut options.fontdb).load_system_fonts();
        }
        let tree = resvg::usvg::Tree::from_data(&data, &options).map_err(|e| e.to_string())?;
        let size = tree.size();
        let (w, h) = (size.width().max(1.0), size.height().max(1.0));
        let longest = w.max(h);
        let scale = if longest < SMALL_SIDE { SMALL_SIDE / longest } else { (MAX_SIDE / longest).min(1.0) };
        let (pw, ph) = (((w * scale).round() as u32).max(1), ((h * scale).round() as u32).max(1));
        let mut pixmap = resvg::tiny_skia::Pixmap::new(pw, ph).ok_or("SVG has no drawable size")?;
        pixmap.fill(resvg::tiny_skia::Color::from_rgba8(246, 246, 248, 255)); // light paper so dark strokes show
        resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
        Ok(egui::ColorImage::from_rgba_premultiplied([pw as usize, ph as usize], pixmap.data()))
    })();
    match result {
        Ok(image) => Loaded::Image(image),
        Err(e) => Loaded::Failed(e),
    }
}

pub(crate) fn load_pdf(path: &Path, ctx: &egui::Context, password: Option<&str>) -> Loaded {
    match pdf::open(path, ctx, password) {
        Ok(p) => Loaded::Pdf(p),
        Err(PdfError::Locked) => Loaded::PdfLocked { path: path.to_path_buf() },
        Err(PdfError::Other(e)) => Loaded::Failed(e),
    }
}

fn has_pdf_header(path: &Path) -> bool {
    let mut head = [0u8; 1024];
    let Ok(mut file) = File::open(path) else { return false };
    let n = file.read(&mut head).unwrap_or(0);
    head[..n].windows(5).any(|w| w == b"%PDF-")
}

/// Photoshop: the merged preview stored in the file (needs "Maximize Compatibility"), or, if that
/// is blank, the visible layers flattened.
pub(crate) fn load_psd(path: &Path) -> Loaded {
    const MAX_FILE_BYTES: u64 = 512 << 20;
    const MAX_PIXELS: u64 = 120_000_000;
    let result = (|| -> Result<egui::ColorImage, String> {
        let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
        if meta.len() > crate::limits::bytes(MAX_FILE_BYTES) {
            return Err("PSD is too large to preview".into());
        }
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let doc = psd::Psd::from_bytes(&bytes).map_err(|e| format!("{e:?}"))?;
        let (w, h) = (doc.width(), doc.height());
        if !crate::limits::pixels_ok(w as u64, h as u64, MAX_PIXELS) {
            return Err(format!("PSD is too large to preview ({w} × {h})"));
        }
        let mut rgba = doc.rgba();
        let blank = rgba.iter().skip(3).step_by(4).all(|&a| a == 0);
        if blank {
            if let Ok(flat) = doc.flatten_layers_rgba(&|_| true) {
                rgba = flat;
            }
        }
        let buffer = image::RgbaImage::from_raw(w, h, rgba).ok_or("unexpected pixel data in PSD")?;
        let mut img = image::DynamicImage::ImageRgba8(buffer);
        img = crate::limits::fit(img, MAX_IMAGE_SIDE);
        let rgba = img.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        Ok(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
    })();
    match result {
        Ok(image) => Loaded::Image(image),
        Err(e) => Loaded::Failed(e),
    }
}

/// RGBA bytes -> egui pixels. An opaque picture keeps its buffer (egui's `Color32` is four bytes in r, g, b, a order,
/// alignment 1), so a huge picture is not copied a second time; a picture with transparency is premultiplied as before.
fn pixels_from_rgba(bytes: Vec<u8>, has_alpha: bool) -> Vec<egui::Color32> {
    use std::mem::{align_of, size_of};
    if !has_alpha
        && size_of::<egui::Color32>() == 4
        && align_of::<egui::Color32>() == 1
        && bytes.len() % 4 == 0
        && bytes.capacity() % 4 == 0
    {
        let mut bytes = std::mem::ManuallyDrop::new(bytes);
        let (ptr, len, cap) = (bytes.as_mut_ptr(), bytes.len(), bytes.capacity());
        // SAFETY: same allocation, same total byte size, element type has size 4 / align 1 and no invalid bit patterns.
        return unsafe { Vec::from_raw_parts(ptr as *mut egui::Color32, len / 4, cap / 4) };
    }
    bytes.chunks_exact(4).map(|p| egui::Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3])).collect()
}

fn load_image(path: &Path) -> Loaded {
    let result = (|| -> Result<Loaded, Box<dyn std::error::Error>> {
        let mut reader = image::ImageReader::open(path)?.with_guessed_format()?;
        if crate::limits::unlimited() {
            // The decoder's own safety net (512 MiB of working memory) is what stopped big pictures here.
            reader.no_limits();
        }
        // Phone and camera photos are often stored sideways with an orientation tag (EXIF): turn the picture the
        // way the tag says, like Windows Photos does. (A re-saved copy has no tag, which is why it looked right.)
        let mut decoder = reader.into_decoder()?;
        let orientation = image::ImageDecoder::orientation(&mut decoder).unwrap_or(image::metadata::Orientation::NoTransforms);
        let mut img = image::DynamicImage::from_decoder(decoder)?;
        img.apply_orientation(orientation);
        let overview_side = MAX_IMAGE_SIDE.min(crate::limits::gpu_max_side());
        if crate::limits::unlimited() && (img.width() > overview_side || img.height() > overview_side) {
            // Keep every pixel: a reduced overview for fitting, the full picture in tiles for zooming.
            let overview = img.resize(overview_side, overview_side, image::imageops::FilterType::Triangle).to_rgba8();
            let overview = egui::ColorImage::from_rgba_unmultiplied([overview.width() as usize, overview.height() as usize], overview.as_raw());
            let has_alpha = img.color().has_alpha();
            let rgba = img.into_rgba8(); // consumes the decoded picture (no copy when it already is RGBA)
            let size = [rgba.width() as usize, rgba.height() as usize];
            let pixels = pixels_from_rgba(rgba.into_raw(), has_alpha);
            return Ok(Loaded::ImageTiled { overview, full: Arc::new(egui::ColorImage { size, pixels }) });
        }
        let img = crate::limits::fit(img, MAX_IMAGE_SIDE);
        let rgba = img.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        Ok(Loaded::Image(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())))
    })();
    match result {
        Ok(loaded) => loaded,
        Err(e) => Loaded::Failed(e.to_string()),
    }
}

fn theme_needs_cjk(line: &str) -> bool {
    crate::theme::needs_cjk(line)
}

pub(crate) fn load_text(path: &Path) -> Loaded {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => return Loaded::Failed(e.to_string()),
    };
    let total = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut buf = Vec::new();
    let text_limit = crate::limits::bytes(MAX_TEXT_BYTES);
    if let Err(e) = file.take(text_limit).read_to_end(&mut buf) {
        return Loaded::Failed(e.to_string());
    }

    // Binary sniff: NUL bytes or lots of invalid UTF-8 means "not text".
    if buf[..buf.len().min(8192)].contains(&0) {
        return Loaded::Unsupported("No preview for this file type yet".into());
    }
    let text = String::from_utf8_lossy(&buf);
    if text.chars().take(8192).filter(|c| *c == '\u{FFFD}').count() > 8 {
        return Loaded::Unsupported("No preview for this file type yet".into());
    }

    let line_limit = crate::limits::count(MAX_TEXT_LINES);
    let mut lines: Vec<String> = text
        .lines()
        .take(line_limit)
        .map(|l| l.replace('\t', "    "))
        .collect();
    let mut truncated = total > crate::limits::bytes(MAX_TEXT_BYTES);
    if lines.len() > crate::limits::count(MAX_TEXT_LINES) {
        lines.truncate(MAX_TEXT_LINES);
        truncated = true;
    }
    // The CJK fonts are loaded lazily for plain-text files: only when a line really needs them.
    if lines.iter().any(|l| theme_needs_cjk(l)) {
        crate::theme::ensure_heavy_fonts();
    }
    // Code files get colours (computed here, off the UI thread, so multi-line comments / strings work).
    let hl = highlight::language_for_path(path)
        .and_then(|lang| highlight::Highlighted::build(lang, &lines))
        .map(Arc::new);
    Loaded::Text { lines, truncated, hl }
}

// ------------------------------------------------------------------------------------------
// Pane: a slot that loads in the background and then shows the result.
// The window uses one; an archive uses one for the selected entry.
// ------------------------------------------------------------------------------------------

pub struct Pane {
    rx: Option<Receiver<Loaded>>,
    pub content: Content,
}

impl Pane {
    pub fn spawn(ctx: &egui::Context, job: impl FnOnce() -> Loaded + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
                .unwrap_or_else(|_| Loaded::Failed("The decoder crashed on this file".into()));
            let _ = tx.send(loaded);
            ctx.request_repaint();
        });
        Self { rx: Some(rx), content: Content::Loading }
    }

    /// A pane that already holds its content.
    pub fn ready(content: Content) -> Self {
        Self { rx: None, content }
    }

    /// Pick up the loaded result if it has arrived.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let arrived = self.rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(loaded) = arrived {
            self.content = Content::from_loaded(ctx, loaded);
            self.rx = None;
        }
    }

    pub fn is_loading(&self) -> bool {
        self.rx.is_some()
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        self.content.ui(ui);
    }
}

// ------------------------------------------------------------------------------------------
// Content
// ------------------------------------------------------------------------------------------

/// One item in the status bar: an icon and a short text.
pub struct Chip {
    pub icon: &'static str,
    pub text: String,
}

pub(crate) fn chip(icon: &'static str, text: impl Into<String>) -> Chip {
    Chip { icon, text: text.into() }
}

pub enum Content {
    Loading,
    Image(ImageView),
    Text { lines: Vec<String>, truncated: bool, hl: Colors, find: TextFind },
    Html(Box<HtmlView>),
    Markdown(Box<MarkdownView>),
    Pdf(Box<PdfView>),
    PdfLocked(Box<PdfLockView>),
    BigModel(Box<BigModelView>),
    Folder(Box<FolderView>),
    FolderCard(Box<FolderCardView>),
    ArchiveCard(Box<ArchiveCardView>),
    Table(TableView),
    Db(Box<crate::db::DbView>),
    Torrent(Box<crate::torrent::TorrentView>),
    Font(Box<crate::fontview::FontView>),
    Doc(DocView),
    Slides(SlidesView),
    Archive(Box<ArchiveView>),
    Media(Box<MediaView>),
    Model(Box<ModelView>),
    App(Box<AppView>),
    Aep(Box<AepView>),
    Side(Box<adobe::SideView>),
    Prproj(Box<adobe::PrprojView>),
    Gallery(Box<GalleryView>),
    Unsupported(String),
    Failed(String),
}

impl Content {
    pub(crate) fn from_loaded(ctx: &egui::Context, loaded: Loaded) -> Self {
        match loaded {
            Loaded::Image(img) => {
                let size = img.size;
                let tex = ctx.load_texture("preview", img, egui::TextureOptions::LINEAR);
                Content::Image(ImageView { tex, size, zoom: 1.0, pan: egui::Vec2::ZERO, scale: 1.0, full: None, tiles: HashMap::new() })
            }
            Loaded::ImageTiled { overview, full } => {
                let size = full.size;
                let tex = ctx.load_texture("preview", overview, egui::TextureOptions::LINEAR);
                Content::Image(ImageView { tex, size, zoom: 1.0, pan: egui::Vec2::ZERO, scale: 1.0, full: Some(full), tiles: HashMap::new() })
            }
            Loaded::Text { lines, truncated, hl } => Content::Text { lines, truncated, hl, find: TextFind::default() },
            Loaded::Html { path, lines, truncated, hl } => Content::Html(Box::new(HtmlView::new(path, lines, truncated, hl))),
            Loaded::Markdown { path, doc, lines, truncated, hl } => {
                Content::Markdown(Box::new(MarkdownView::new(ctx, path, doc, lines, truncated, hl)))
            }
            Loaded::Pdf(p) => Content::Pdf(Box::new(PdfView::new(p))),
            Loaded::PdfLocked { path } => Content::PdfLocked(Box::new(PdfLockView::new(path))),
            Loaded::Folder(listing) => Content::Folder(Box::new(FolderView::new(ctx, listing))),
            Loaded::FolderCard(listing) => Content::FolderCard(Box::new(FolderCardView::new(ctx, listing))),
            Loaded::ArchiveCard(listing) => Content::ArchiveCard(Box::new(ArchiveCardView::new(listing))),
            Loaded::Table(sheets) => Content::Table(TableView::new(sheets)),
            Loaded::Torrent(t) => Content::Torrent(Box::new(crate::torrent::TorrentView::new(t))),
            Loaded::Font(f) => Content::Font(Box::new(crate::fontview::FontView::new(f))),
            Loaded::Db(database) => Content::Db(Box::new(crate::db::DbView::new(ctx, database))),
            Loaded::Doc(blocks) => Content::Doc(DocView::new(blocks)),
            Loaded::Slides(slides, path) => Content::Slides(SlidesView::new(slides, path)),
            Loaded::Archive(listing) => Content::Archive(Box::new(ArchiveView::new(ctx, listing))),
            Loaded::Gallery { first, files, index } => {
                Content::Gallery(Box::new(GalleryView::new(ctx, *first, files, index)))
            }
            Loaded::Media { path, .. } => match MediaView::new(&path, ctx) {
                Ok(view) => Content::Media(Box::new(view)),
                Err(e) => Content::Failed(e),
            },
            Loaded::Model(data) => Content::Model(Box::new(ModelView::new(*data))),
            Loaded::BigModel { path, size } => Content::BigModel(Box::new(BigModelView::new(path, size))),
            Loaded::App(info) => Content::App(Box::new(AppView::new(ctx, *info))),
            Loaded::Aep(info) => Content::Aep(Box::new(AepView::new(ctx, *info))),
            Loaded::WithSide { inner, side } => {
                let inner = Content::from_loaded(ctx, *inner);
                Content::Side(Box::new(adobe::SideView::new(inner, *side)))
            }
            Loaded::Prproj(project) => Content::Prproj(Box::new(adobe::PrprojView::new(*project))),
            Loaded::Unsupported(msg) => Content::Unsupported(msg),
            Loaded::Failed(e) => Content::Failed(e),
        }
    }

    /// Content that keeps running (sound, picture, GPU scene) and so must be dropped the moment the selection
    /// changes, rather than staying on screen while the next file loads.
    pub fn must_drop_on_change(&self) -> bool {
        match self {
            Content::Prproj(p) => p.playing(),
            Content::Side(s) => s.must_drop_on_change(),
            _ => matches!(self, Content::Media(_) | Content::Model(_) | Content::BigModel(_) | Content::Loading),
        }
    }

    /// The content sits next to a file list (folder / archive view) that owns the arrow keys.
    pub fn set_embedded(&mut self) {
        if let Content::Model(m) = self {
            m.set_embedded();
        }
    }

    /// What F1 lists for this file (besides the keys that work everywhere).
    pub fn help_rows(&self) -> Vec<crate::help::Row> {
        use crate::help::{Row, FIND};
        const PAGES: &[Row] = &[("PgUp  PgDn", "Previous / next page"), ("Left  Right", "Previous / next page"), ("Home  End", "First / last page")];
        let mut rows: Vec<Row> = Vec::new();
        match self {
            Content::Image(_) => rows.extend([
                ("Ctrl+wheel  pinch", "Zoom"),
                ("Alt + / -", "Zoom"),
                ("Alt+0", "Fit to window"),
                ("Double-click", "Actual size"),
                ("Drag", "Move the picture"),
            ]),
            Content::Text { .. } => {
                rows.extend([
                    ("Drag", "Select text"),
                    ("Double-click", "Select word"),
                    ("Ctrl+click", "Select sentence"),
                    ("Triple-click", "Select paragraph"),
                    ("Shift+click", "Extend selection"),
                    ("Ctrl+A", "Select all"),
                    ("Ctrl+C", "Copy"),
                    ("Ctrl+Shift+End", "Select to the end (Home: start)"),
                ]);
                rows.extend_from_slice(FIND);
            }
            Content::Html(_) => rows.extend_from_slice(FIND),
            Content::Markdown(_) => {
                rows.extend([("Ctrl+wheel  pinch", "Zoom"), ("Ctrl + / -", "Zoom"), ("Ctrl+0", "Reset zoom")]);
                rows.extend_from_slice(FIND);
            }
            Content::Pdf(_) => {
                rows.extend_from_slice(PAGES);
                rows.extend([
                    ("Ctrl+wheel  pinch", "Zoom"),
                    ("Ctrl + / -", "Zoom"),
                    ("Ctrl+0", "Fit to window"),
                    ("T", "Page thumbnails"),
                    ("D", "Dark / white pages"),
                ]);
                rows.extend_from_slice(FIND);
            }
            Content::Doc(_) | Content::Slides(_) => {
                rows.extend_from_slice(PAGES);
                rows.extend_from_slice(FIND);
            }
            Content::Table(_) | Content::Db(_) => rows.extend_from_slice(FIND),
            Content::Folder(_) => rows.extend([
                ("Up  Down", "Select"),
                ("Enter", "Open"),
                ("Double-click", "Open"),
                ("Backspace", "Folder above"),
            ]),
            Content::Archive(_) => rows.extend([("Up  Down", "Select a file")]),
            Content::Media(m) => {
                rows.extend([
                    ("Enter  K", "Play / pause"),
                    ("Left  Right", "Back / forward 5 s"),
                    ("+  -", "Volume"),
                    ("M", "Mute"),
                    ("Home", "Start again"),
                    ("Swipe up / down", "Volume"),
                    ("Swipe sideways", "Seek"),
                ]);
                if m.is_video() {
                    rows.extend([("F11", "Full screen"), ("J", "Next subtitles"), ("A", "Next audio track")]);
                }
            }
            Content::Font(_) => rows.extend([("Type in the box", "Try your own text")]),
            Content::Side(s) => {
                rows = s.inner().help_rows();
                rows.push(("L", "Show / hide the side panel"));
                if s.can_export() {
                    rows.extend([("Ctrl+Shift+'", "Quick export as PNG"), ("Ctrl+Alt+Shift+'", "Export as...")]);
                }
            }
            Content::Gallery(g) => {
                rows.push(("Left  Right", "Previous / next picture"));
                rows.extend(g.current.content.help_rows());
            }
            _ => {}
        }
        rows
    }

    /// 3D models have their own, fuller list (also on H). Returns `false` for everything else.
    pub fn toggle_model_help(&mut self) -> bool {
        match self {
            Content::Model(m) => {
                m.toggle_help();
                true
            }
            _ => false,
        }
    }

    /// Closes the 3D list if it is showing (Esc closes it before it closes the window).
    pub fn close_model_help(&mut self) -> bool {
        match self {
            Content::Model(m) => m.close_help(),
            _ => false,
        }
    }

    /// The program card and the folder card are small windows of their own: no footer.
    pub fn hides_status_bar(&self) -> bool {
        matches!(self, Content::App(_) | Content::FolderCard(_) | Content::ArchiveCard(_))
    }

    /// The folder card has no title bar of its own window controls.
    pub fn is_folder_card(&self) -> bool {
        matches!(self, Content::FolderCard(_) | Content::ArchiveCard(_))
    }

    /// The picture shown by an image view (cloned handle).
    pub fn image_texture(&self) -> Option<egui::TextureHandle> {
        match self {
            Content::Image(v) => Some(v.tex.clone()),
            _ => None,
        }
    }

    /// Show another picture of the same document in an image view (zoom and pan stay).
    pub fn set_image_texture(&mut self, tex: egui::TextureHandle) -> bool {
        match self {
            Content::Image(v) => {
                v.tex = tex;
                true
            }
            _ => false,
        }
    }

    /// The Inspector (side panel of Photoshop / Illustrator / InDesign files): (is there one, is it open).
    pub fn inspector(&self) -> Option<bool> {
        match self {
            Content::Side(s) if s.has_inspector() => Some(s.inspector_open()),
            Content::Gallery(g) => g.current.content.inspector(),
            _ => None,
        }
    }

    /// A PDF: (is there a page thumbnail sidebar to toggle, is it open). Drives the title bar's hamburger button.
    pub fn pdf_thumbs(&self) -> Option<bool> {
        match self {
            Content::Pdf(v) => Some(v.thumbs_open()),
            Content::Side(s) => s.inner().pdf_thumbs(),
            _ => None,
        }
    }

    pub fn toggle_pdf_thumbs(&mut self) {
        match self {
            Content::Pdf(v) => v.toggle_thumbs(),
            Content::Side(s) => s.inner_mut().toggle_pdf_thumbs(),
            _ => {}
        }
    }

    /// A Photoshop document: the title bar offers "Export as" for the whole picture.
    pub fn can_export(&self) -> bool {
        matches!(self, Content::Side(s) if s.can_export())
    }

    pub fn open_export(&mut self, ctx: &egui::Context) {
        if let Content::Side(s) = self {
            s.open_project_export(ctx);
        }
    }

    pub fn toggle_inspector(&mut self) {
        match self {
            Content::Side(s) => s.toggle_inspector(),
            Content::Gallery(g) => g.current.content.toggle_inspector(),
            _ => {}
        }
    }

    /// Extra controls at the right end of the status bar (the texture menu of a 3D model, also when the model
    /// is shown inside a folder or archive preview).
    pub fn footer_ui(&mut self, ui: &mut egui::Ui) {
        match self {
            Content::Model(m) => m.footer_ui(ui),
            Content::Table(t) => t.footer_ui(ui),
            Content::Text { .. } => {
                let on = crate::settings::text_wrap();
                let color = if on { Color32::WHITE } else { Color32::from_gray(215) };
                let fill = if on { theme::ACCENT.gamma_multiply(0.38) } else { Color32::from_white_alpha(10) };
                let button = egui::Button::new(RichText::new("Wrap text").size(12.5).color(color)).fill(fill).rounding(theme::BUTTON_RADIUS);
                if ui.add(button).on_hover_text("Wrap long lines to the window width").clicked() {
                    crate::settings::set_text_wrap(!on);
                    ui.ctx().request_repaint();
                }
            }
            Content::Archive(a) => {
                if let Some(pane) = a.child.as_mut() {
                    pane.content.footer_ui(ui);
                }
            }
            Content::Folder(f) => {
                if let Some(pane) = f.child.as_mut() {
                    pane.content.footer_ui(ui);
                }
            }
            _ => {}
        }
    }

    /// The player, when this content is audio or video (for the status bar menus).
    pub fn media_mut(&mut self) -> Option<&mut MediaView> {
        match self {
            Content::Media(m) => Some(&mut **m),
            _ => None,
        }
    }

    /// The content is a video (full screen is offered for it).
    pub fn is_video(&self) -> bool {
        match self {
            Content::Media(m) => m.is_video(),
            _ => false,
        }
    }

    /// A video is playing in this content (directly, or in a file previewed inside a folder / archive).
    pub fn playing_video(&self) -> bool {
        match self {
            Content::Media(m) => m.playing_video(),
            Content::Archive(a) => a.child.as_ref().map_or(false, |p| p.content.playing_video()),
            Content::Folder(f) => f.child.as_ref().map_or(false, |p| p.content.playing_video()),
            _ => false,
        }
    }

    /// A native dialog is open (the window must not close itself because it lost focus).
    pub fn modal_busy(&self) -> bool {
        match self {
            Content::Model(m) => m.modal_busy(),
            Content::Media(m) => m.dialog_open(),
            Content::Side(s) => s.modal_busy(),
            Content::Archive(a) => a.child.as_ref().map_or(false, |p| p.content.modal_busy()),
            Content::Folder(f) => f.child.as_ref().map_or(false, |p| p.content.modal_busy()),
            _ => false,
        }
    }

    /// The window shape the content wants (audio: compact player; video: the picture's shape).
    /// A sound file (no real video track): the title bar offers the mini player.
    pub fn is_audio(&self) -> bool {
        matches!(self, Content::Media(m) if m.is_audio())
    }

    /// The mini player is showing.
    pub fn is_mini(&self) -> bool {
        matches!(self, Content::Media(m) if m.is_mini())
    }

    pub fn set_mini(&mut self, on: bool) {
        if let Content::Media(m) = self {
            m.set_mini(on);
        }
    }

    pub fn window_hint(&self) -> Option<WindowHint> {
        match self {
            Content::Media(m) => m.window_hint(),
            // A presentation: a window with the slides' shape (no bars above and below the slide).
            Content::Slides(s) => s.size.map(|(w, h)| WindowHint::Video { w, h, extra_w: 0.0 }),
            // Pictures: a window with the picture's shape (never for a 1-pixel-wide sliver or a huge banner).
            Content::Image(v) if v.size[0] > 0 && v.size[1] > 0 => {
                Some(WindowHint::Video { w: v.size[0] as f32, h: v.size[1] as f32, extra_w: 0.0 })
            }
            // A picture with an Inspector that is open from the start: the panel gets its own room.
            Content::Side(s) => s.window_hint(),
            Content::Gallery(g) => g.current.content.window_hint(),
            // A PDF keeps the normal window size (no shape-to-page sizing).
            Content::FolderCard(_) | Content::ArchiveCard(_) => Some(WindowHint::FolderCard),
            Content::Archive(a) if a.from_card => Some(WindowHint::Browser),
            Content::Folder(f) if f.from_card => Some(WindowHint::Browser),
            _ => None,
        }
    }

    /// When browsing images, the title bar and status bar follow the current image: (file name, size in bytes).
    pub fn title_override(&self) -> Option<(String, u64)> {
        match self {
            Content::Gallery(g) => Some((g.name(), g.size)),
            _ => None,
        }
    }

    /// Items for the status bar (dimensions, page count, duration, ...).
    pub fn chips(&self) -> Vec<Chip> {
        match self {
            Content::Image(v) => vec![
                chip(icons::ARROWS_OUT, format!("{} × {}", v.size[0], v.size[1])),
                chip(icons::MAGNIFYING_GLASS, format!("{:.0}%", v.scale * 100.0)),
            ],
            Content::Text { lines, truncated, .. } => {
                let mut chips = vec![chip(icons::LIST_NUMBERS, format!("{} lines", lines.len()))];
                if *truncated {
                    chips.push(chip(icons::WARNING, "Truncated"));
                }
                chips
            }
            Content::Html(h) => h.chips(),
            Content::Markdown(m) => m.chips(),
            Content::Pdf(v) => vec![chip(icons::FILE_TEXT, format!("{} pages", v.page_count))],
            Content::PdfLocked(_) => vec![chip(icons::LOCK, "Password required")],
            Content::BigModel(_) => vec![chip(icons::WARNING, "Large file")],
            Content::Table(t) => t.chips(),
            Content::Db(d) => d.chips(),
            Content::Torrent(t) => t.chips(),
            Content::Font(f) => f.chips(),
            Content::Doc(d) => vec![chip(icons::FILE_TEXT, format!("~{} pages", d.page_count()))],
            Content::Slides(s) => vec![chip(icons::PRESENTATION_CHART, format!("{} slides", s.slides.len()))],
            Content::Media(m) => vec![chip(icons::CLOCK, m.status())],
            Content::Model(m) => m.chips().into_iter().map(|(icon, text)| chip(icon, text)).collect(),
            Content::App(a) => a.chips(),
            Content::Aep(a) => a.chips(),
            Content::Side(s) => s.chips(),
            Content::Prproj(p) => p.chips(),
            Content::Gallery(g) => g.current.content.chips(),
            Content::Archive(a) => {
                let mut chips = vec![chip(
                    icons::STACK,
                    format!("{} items{}", a.listing.entries.len(), if a.listing.truncated { "+" } else { "" }),
                )];
                if let Some(pane) = &a.child {
                    chips.extend(pane.content.chips());
                }
                chips
            }
            Content::Folder(f) => {
                let mut chips = vec![chip(
                    icons::FOLDER,
                    format!("{} items{}", f.listing.entries.len(), if f.listing.truncated { "+" } else { "" }),
                )];
                if let Some(pane) = &f.child {
                    chips.extend(pane.content.chips());
                }
                chips
            }
            _ => Vec::new(),
        }
    }

    /// The Find box is open (Esc then closes it instead of the window).
    pub fn find_open(&self) -> bool {
        match self {
            Content::Text { find, .. } => find.is_open(),
            Content::Html(html) => html.find_open(),
            Content::Markdown(md) => md.find_open(),
            Content::Pdf(pdf) => pdf.find.open,
            Content::Side(side) => side.find_open(),
            Content::Table(table) => table.find.open,
            Content::Db(db) => db.find.open,
            Content::Doc(doc) => doc.find.open,
            Content::Slides(slides) => slides.find.open,
            Content::Folder(folder) => folder.child.as_ref().map_or(false, |c| c.content.find_open()),
            Content::Archive(archive) => archive.child.as_ref().map_or(false, |c| c.content.find_open()),
            _ => false,
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        if matches!(
            self,
            Content::Text { .. } | Content::Html(_) | Content::Markdown(_) | Content::Table(_) | Content::Db(_) | Content::Doc(_) | Content::Slides(_)
        ) {
            ui.scope(|ui| {
                theme::use_output_fonts(ui);
                self.draw(ui);
            });
        } else {
            self.draw(ui);
        }
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        match self {
            Content::Loading => {
                ui.centered_and_justified(|ui| ui.label(RichText::new("Loading…").weak()));
            }
            Content::Image(view) => view.ui(ui),
            Content::Text { lines, hl, find, .. } => text_ui(ui, lines, hl.as_deref(), find, crate::settings::text_wrap()),
            Content::Html(html) => html.ui(ui),
            Content::Markdown(md) => md.ui(ui),
            Content::Pdf(view) => view.ui(ui),
            Content::PdfLocked(lock) => {
                // Once a password works, this view replaces itself with the PDF.
                let replacement = lock.ui(ui);
                if let Some(content) = replacement {
                    *self = content;
                }
            }
            Content::BigModel(big) => {
                // After "Open anyway" this view replaces itself with the loaded model.
                if let Some(content) = big.ui(ui) {
                    *self = content;
                }
            }
            Content::Folder(folder) => folder.ui(ui),
            Content::ArchiveCard(card) => {
                // Clicking the archive replaces the card with the browsing view.
                if let Some(content) = card.ui(ui) {
                    *self = content;
                }
            }
            Content::FolderCard(card) => {
                // Clicking the folder replaces the card with the browsing view.
                if let Some(content) = card.ui(ui) {
                    *self = content;
                }
            }
            Content::Table(table) => table.ui(ui),
            Content::Db(db) => db.ui(ui),
            Content::Torrent(t) => t.ui(ui),
            Content::Font(f) => f.ui(ui),
            Content::Doc(doc) => doc.ui(ui),
            Content::Slides(slides) => slides.ui(ui),
            Content::Archive(archive) => archive.ui(ui),
            Content::Media(media) => media.ui(ui),
            Content::Model(model) => model.ui(ui),
            Content::App(app) => app.ui(ui),
            Content::Aep(aep) => aep.ui(ui),
            Content::Side(side) => side.ui(ui),
            Content::Prproj(project) => project.ui(ui),
            Content::Gallery(gallery) => gallery.ui(ui),
            Content::Unsupported(msg) => notice(ui, icons::FILE, Color32::from_gray(150), msg, None),
            Content::Failed(error) => notice(
                ui,
                icons::WARNING,
                Color32::from_rgb(240, 170, 80),
                "Can't preview this file",
                Some(error.as_str()),
            ),
        }
    }
}

/// Centred icon + message (unsupported, errors).
fn notice(ui: &mut egui::Ui, glyph: &str, color: Color32, title: &str, detail: Option<&str>) {
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() * 0.28).max(8.0));
        ui.label(theme::icon_text(glyph, 40.0).color(color));
        ui.add_space(8.0);
        ui.label(RichText::new(title).size(17.0));
        if let Some(detail) = detail {
            ui.add_space(4.0);
            ui.add(egui::Label::new(RichText::new(detail).weak()).wrap_mode(egui::TextWrapMode::Wrap));
        }
    });
}

// ---- shared: page keys ----

/// Keys that mean "previous / next page / first / last".
fn page_keys(ctx: &egui::Context) -> (bool, bool, bool, bool) {
    if ctx.wants_keyboard_input() {
        return (false, false, false, false); // typing in the find box (or a password box)
    }
    ctx.input(|i| {
        (
            i.key_pressed(egui::Key::PageUp) || i.key_pressed(egui::Key::ArrowLeft),
            i.key_pressed(egui::Key::PageDown) || i.key_pressed(egui::Key::ArrowRight),
            i.key_pressed(egui::Key::Home),
            i.key_pressed(egui::Key::End),
        )
    })
}

// ---- images with zoom and pan ----

pub struct ImageView {
    tex: egui::TextureHandle,
    size: [usize; 2],
    /// 1.0 = fit to window.
    zoom: f32,
    pan: egui::Vec2,
    /// Actual on-screen scale relative to the image's pixels (for the footer).
    scale: f32,
    /// Every pixel of a picture too big for one texture (`tex` is then a reduced overview).
    full: Option<Arc<egui::ColorImage>>,
    /// Tiles of `full` that are on the graphics card right now (only the ones in view).
    tiles: HashMap<(usize, usize), egui::TextureHandle>,
}

/// Side of one tile of a big picture, in pixels.
const TILE: usize = 2048;

const MIN_ZOOM: f32 = 0.2;
const MAX_SCALE: f32 = 32.0;

impl ImageView {
    /// Zoomed in on a big picture: draw the real pixels of the visible tiles over the overview.
    fn paint_tiles(&mut self, ui: &egui::Ui, painter: &egui::Painter, view: Rect, image_rect: Rect) {
        let Some(full) = self.full.clone() else { return };
        let overview_scale = self.tex.size()[0] as f32 / self.size[0] as f32; // overview pixels per real pixel
        if self.scale <= overview_scale * 1.02 {
            self.tiles.clear(); // the overview is sharp enough: give the graphics memory back
            return;
        }
        let [w, h] = full.size;
        let (cols, rows) = (w.div_ceil(TILE), h.div_ceil(TILE));
        let k = self.scale; // screen points per picture pixel
        let mut visible = Vec::new();
        for ty in 0..rows {
            for tx in 0..cols {
                let (x0, y0) = (tx * TILE, ty * TILE);
                let (x1, y1) = ((x0 + TILE).min(w), (y0 + TILE).min(h));
                let r = Rect::from_min_max(
                    image_rect.min + vec2(x0 as f32 * k, y0 as f32 * k),
                    image_rect.min + vec2(x1 as f32 * k, y1 as f32 * k),
                );
                if r.intersects(view) {
                    visible.push((tx, ty, x0, y0, x1, y1, r));
                }
            }
        }
        self.tiles.retain(|key, _| visible.iter().any(|v| (v.0, v.1) == *key));
        let mut made = 0;
        for (tx, ty, x0, y0, x1, y1, r) in visible {
            if !self.tiles.contains_key(&(tx, ty)) {
                if made >= 3 {
                    ui.ctx().request_repaint(); // a few per frame, so zooming stays smooth
                    continue;
                }
                made += 1;
                let (tw, th) = (x1 - x0, y1 - y0);
                let mut pixels = Vec::with_capacity(tw * th);
                for y in y0..y1 {
                    pixels.extend_from_slice(&full.pixels[y * w + x0..y * w + x1]);
                }
                let tile = egui::ColorImage { size: [tw, th], pixels };
                self.tiles.insert((tx, ty), ui.ctx().load_texture(format!("tile-{tx}-{ty}"), tile, egui::TextureOptions::LINEAR));
            }
            if let Some(t) = self.tiles.get(&(tx, ty)) {
                // 0.5 pt of overlap hides hairline gaps between neighbouring tiles.
                painter.image(t.id(), r.expand(0.5), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        let tex_size = if self.full.is_some() { vec2(self.size[0] as f32, self.size[1] as f32) } else { self.tex.size_vec2() };
        // Never upscale small images when "fitting".
        let fit = (rect.width() / tex_size.x).min(rect.height() / tex_size.y).min(1.0);
        let hovered = ui.rect_contains_pointer(rect);
        let cursor = ctx.input(|i| i.pointer.hover_pos()).filter(|_| hovered).unwrap_or(rect.center());

        // Zoom factor from: pinch / Ctrl+wheel (egui's zoom_delta), Alt+wheel, Alt/Ctrl + "+" / "-".
        let mut factor = 1.0f32;
        let mut reset = false;
        let mut scroll_pan = egui::Vec2::ZERO;
        ctx.input(|i| {
            let modifier = i.modifiers.alt || i.modifiers.ctrl;
            if hovered {
                factor *= i.zoom_delta();
                if i.modifiers.alt {
                    factor *= (i.smooth_scroll_delta.y / 250.0).exp();
                } else if !i.modifiers.ctrl {
                    scroll_pan = i.smooth_scroll_delta;
                }
            }
            if modifier {
                if i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals) {
                    factor *= 1.25;
                }
                if i.key_pressed(egui::Key::Minus) {
                    factor /= 1.25;
                }
                if i.key_pressed(egui::Key::Num0) {
                    reset = true;
                }
            }
        });
        // Keyboard zoom goes to the window centre, mouse/touchpad zoom to the cursor.
        let anchor = if hovered { cursor } else { rect.center() };

        if reset {
            self.zoom = 1.0;
            self.pan = egui::Vec2::ZERO;
        }
        if (factor - 1.0).abs() > 1e-4 {
            let new_zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_SCALE / fit);
            let ratio = new_zoom / self.zoom;
            let c = anchor - rect.center();
            self.pan = c - (c - self.pan) * ratio; // keep the point under the cursor fixed
            self.zoom = new_zoom;
        }
        if self.zoom > 1.001 {
            self.pan += scroll_pan; // plain wheel / two-finger scroll pans when zoomed in
        }
        if response.dragged() {
            self.pan += response.drag_delta();
        }
        if response.double_clicked() {
            if (self.zoom - 1.0).abs() < 0.01 {
                self.zoom = (1.0 / fit).max(2.0).min(MAX_SCALE / fit); // actual pixels
            } else {
                self.zoom = 1.0;
                self.pan = egui::Vec2::ZERO;
            }
        }

        self.scale = fit * self.zoom;
        let shown = tex_size * self.scale;
        let limit = ((shown - rect.size()) / 2.0).max(egui::Vec2::ZERO);
        self.pan = vec2(self.pan.x.clamp(-limit.x, limit.x), self.pan.y.clamp(-limit.y, limit.y));

        let image_rect = Rect::from_center_size(rect.center() + self.pan, shown);
        let painter = ui.painter().with_clip_rect(rect);
        theme::rounded_image(&painter, self.tex.id(), image_rect, rect);
        self.paint_tiles(ui, &painter, rect, image_rect);
        if (self.zoom - 1.0).abs() > 0.01 {
            painter.text(
                rect.right_bottom() - vec2(10.0, 8.0),
                Align2::RIGHT_BOTTOM,
                format!("{:.0}%", self.scale * 100.0),
                FontId::proportional(14.0),
                Color32::from_white_alpha(200),
            );
            if hovered {
                ctx.set_cursor_icon(egui::CursorIcon::Grab);
            }
        }
    }
}

// ---- text ----

/// Optional syntax colours for a text view.
pub type Colors = Option<Arc<highlight::Highlighted>>;

/// Find state of a text / code view.
#[derive(Default)]
pub struct TextFind {
    /// What is selected with the mouse or Ctrl+A.
    sel: crate::textsel::Selection,
    bar: FindBar,
    /// Every match: (line, start byte, end byte).
    hits: Vec<(usize, usize, usize)>,
    /// Line -> index of its first match in `hits`.
    line_first: HashMap<usize, usize>,
    /// Match to scroll to on the next frame.
    jump: Option<usize>,
    top_line: usize,
    offset: egui::Vec2,
    view: egui::Vec2,
    /// Wrapped text only: each line's top edge (and the end of the last), for the width they were measured at.
    wrap_tops: Vec<f32>,
    wrap_key: (u32, u32, usize),
    /// Whether the file has Sinhala, Tamil, Arabic... lines (looked up once).
    complex: Option<bool>,
}

impl TextFind {
    pub fn is_open(&self) -> bool {
        self.bar.open
    }

    fn search(&mut self, lines: &[String]) {
        self.hits.clear();
        self.line_first.clear();
        self.bar.capped = false;
        if let Some(needle) = find::Needle::new(&self.bar.query, self.bar.case) {
            let mut found: Vec<(usize, usize)> = Vec::new();
            'lines: for (i, line) in lines.iter().enumerate() {
                found.clear();
                find::find_in(line, &needle, &mut found);
                for &(start, end) in &found {
                    if self.hits.len() >= find::MAX_HITS {
                        self.bar.capped = true;
                        break 'lines;
                    }
                    self.line_first.entry(i).or_insert(self.hits.len());
                    self.hits.push((i, start, end));
                }
            }
        }
        self.bar.count = self.hits.len();
        // Start at the first match on or below the top of the view.
        self.bar.current = self.hits.iter().position(|h| h.0 >= self.top_line).unwrap_or(0);
        self.jump = (!self.hits.is_empty()).then_some(self.bar.current);
    }
}

use crate::textsel::DrawnLine;

pub(crate) fn text_ui(ui: &mut egui::Ui, lines: &[String], hl: Option<&highlight::Highlighted>, find: &mut TextFind, wrap: bool) {
    if lines.is_empty() {
        ui.centered_and_justified(|ui| ui.weak("(empty file)"));
        return;
    }
    let ctx = ui.ctx().clone();
    // Scripts that need shaping are drawn as pictures, which need a width to wrap at: such a file is always wrapped.
    let complex = *find.complex.get_or_insert_with(|| lines.iter().any(|l| theme::shaped::needs_shaping(l)));
    let wrap = wrap || complex;

    // Find (Ctrl+F): the box, then what it asked for.
    find.bar.ui(&ctx, ui.max_rect(), ui.id().with("text_find"));
    if !find.bar.open {
        if !find.hits.is_empty() {
            find.hits.clear();
            find.line_first.clear();
        }
    } else {
        if find.bar.take_changed() {
            find.search(lines);
        }
        let step = find.bar.take_step();
        if step != 0 && find.bar.count > 0 {
            find.bar.advance(step);
            find.jump = Some(find.bar.current);
        }
    }

    let row_height = ui.text_style_height(&TextStyle::Monospace);
    let spacing = ui.spacing().item_spacing.y;
    let size = row_height * 0.92;
    // A little air between the text and the window edge.
    let mut text_rect = ui.available_rect_before_wrap();
    text_rect.min.x += 8.0;
    let ui = &mut ui.new_child(egui::UiBuilder::new().max_rect(text_rect).layout(egui::Layout::top_down(egui::Align::Min)));
    let wrap_width = (ui.available_width() - 14.0).max(40.0);
    if wrap {
        // Measure every line once per width. Only lines that might not fit are actually laid out.
        let key = (wrap_width.to_bits(), ui.ctx().pixels_per_point().to_bits(), lines.len());
        if find.wrap_key != key {
            let font = TextStyle::Monospace.resolve(ui.style());
            let (glyph, one_row) = ui.fonts(|f| (f.glyph_width(&font, 'm'), f.row_height(&font)));
            let mut y = 0.0;
            find.wrap_tops.clear();
            for line in lines {
                find.wrap_tops.push(y);
                let fits = line.is_ascii() && !line.contains('\t') && line.len() as f32 * glyph <= wrap_width;
                let height = if fits {
                    one_row
                } else {
                    ui.fonts(|f| f.layout(line.clone(), font.clone(), Color32::WHITE, wrap_width).size().y)
                };
                y += height.max(one_row) + spacing;
            }
            find.wrap_tops.push(y);
            find.wrap_key = key;
        }
    }
    let mut area = if wrap { egui::ScrollArea::vertical() } else { egui::ScrollArea::both() }.auto_shrink([false, false]);
    if let Some(index) = find.jump.take() {
        if let Some(&(line, start, _)) = find.hits.get(index) {
            let view = if find.view.y > 0.0 { find.view } else { vec2(400.0, 300.0) };
            let top = if wrap { find.wrap_tops[line] } else { line as f32 * (row_height + spacing) };
            let y = (top - view.y / 3.0).max(0.0);
            // Sideways only when the match is outside the visible columns.
            let glyph = ui.fonts(|f| f.glyph_width(&theme::output_mono(size), 'm'));
            let column = lines[line][..start].chars().count() as f32 * glyph;
            let x = if wrap {
                0.0
            } else if column < find.offset.x || column + glyph * 4.0 > find.offset.x + view.x - 24.0 {
                (column - view.x * 0.3).max(0.0)
            } else {
                find.offset.x
            };
            area = area.scroll_offset(vec2(x, y));
        }
    }

    find.sel.keys(&ctx, lines);
    // Dragging the mouse selects text here, so it must not also drag the page.
    area = area.drag_to_scroll(false);
    let selection = &find.sel;
    let mut drawn: Vec<DrawnLine> = Vec::new();
    // Added before the lines: the pointer is read over the whole visible text, and the view follows a selection
    // that is dragged to its edge.
    let pointer_area = |ui: &mut egui::Ui| {
        let view = ui.clip_rect();
        let response = ui.interact(view, ui.id().with("text_select"), Sense::click_and_drag());
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
        }
        if selection.dragging {
            let (pointer, dt) = ui.input(|i| (i.pointer.latest_pos(), i.stable_dt.min(0.05)));
            if let Some(pointer) = pointer {
                let delta = crate::textsel::autoscroll(view, pointer, dt);
                if delta != egui::Vec2::ZERO {
                    ui.scroll_with_delta(delta);
                    ui.ctx().request_repaint();
                }
            }
        }
        response
    };

    let marking = find.bar.active();
    let current = find.bar.current;
    let (hits, line_first) = (&find.hits, &find.line_first);
    let mut add_line = |ui: &mut egui::Ui, i: usize| {
        let base = ui.visuals().text_color();
            // Matches on this line (byte ranges) and which of them is the current one.
            let mut marks: Vec<(usize, usize)> = Vec::new();
            let mut marked_current: Option<usize> = None;
            if marking {
                if let Some(&first) = line_first.get(&i) {
                    for (k, h) in hits[first..].iter().enumerate() {
                        if h.0 != i {
                            break;
                        }
                        if first + k == current {
                            marked_current = Some(marks.len());
                        }
                        marks.push((h.1, h.2));
                    }
                }
            }
            if marks.is_empty() && theme::shaped::needs_shaping(&lines[i]) {
                let glyph = ui.fonts(|f| f.glyph_width(&theme::output_mono(size), 'm'));
                let spaces: usize = lines[i].chars().take_while(|c| c.is_whitespace()).map(|c| if c == '\t' { 4 } else { 1 }).sum();
                let run = theme::shaped::Run { text: lines[i].clone(), size, color: base, bold: false, italic: false, mono: true, strike: false };
                let rect = ui
                    .scope(|ui| {
                        ui.style_mut().interaction.selectable_labels = false;
                        theme::shaped::paragraph(ui, &[run], spaces as f32 * glyph, None);
                    })
                    .response
                    .rect;
                let line = DrawnLine { index: i, rect, galley: None };
                selection.paint(ui, &line, &lines[i]);
                drawn.push(line);
                return;
            }
            let mut job = match hl {
                Some(hl) => hl.line_job(i, &lines[i], size, base),
                None => LayoutJob::single_section(
                    lines[i].clone(),
                    TextFormat { font_id: TextStyle::Monospace.resolve(ui.style()), color: base, ..Default::default() },
                ),
            };
            if !marks.is_empty() {
                job = find::mark_job(job, &marks, marked_current);
            }
            job.wrap.max_width = if wrap { ui.available_width() } else { f32::INFINITY };
            let galley = ui.fonts(|f| f.layout_job(job));
            let (rect, _) = ui.allocate_exact_size(galley.size(), Sense::hover());
            let line = DrawnLine { index: i, rect, galley: Some(galley.clone()) };
            selection.paint(ui, &line, &lines[i]);
            ui.painter().galley(rect.min, galley, base);
            drawn.push(line);
    };
    // Shaped lines only know their height once drawn: remember what differs and move the lines below.
    let mut measured: Vec<(usize, f32)> = Vec::new();
    let tops = &find.wrap_tops;
    let output = if wrap {
        area.show_viewport(ui, |ui, viewport| {
            let response = pointer_area(ui);
            ui.set_height(tops.last().copied().unwrap_or(0.0));
            let origin = ui.max_rect().min;
            let first = tops.partition_point(|&t| t <= viewport.min.y).saturating_sub(1);
            for i in first..lines.len() {
                if tops[i] > viewport.max.y {
                    break;
                }
                let rect = Rect::from_min_size(origin + vec2(0.0, tops[i]), vec2(wrap_width, tops[i + 1] - tops[i]));
                let drawn = ui.allocate_new_ui(egui::UiBuilder::new().max_rect(rect).layout(egui::Layout::top_down(egui::Align::Min)), |ui| add_line(ui, i));
                if complex {
                    let change = drawn.response.rect.height() + spacing - (tops[i + 1] - tops[i]);
                    if change.abs() > 0.5 {
                        measured.push((i, change));
                    }
                }
            }
            response
        })
    } else {
        area.show_rows(ui, row_height, lines.len(), |ui, range| {
            let response = pointer_area(ui);
            for i in range {
                add_line(ui, i);
            }
            response
        })
    };
    find.sel.pointer(&ctx, &output.inner, lines, &drawn);
    if !measured.is_empty() {
        let mut shift = 0.0;
        let mut next = 0;
        for i in 0..find.wrap_tops.len() {
            let before = shift;
            if next < measured.len() && measured[next].0 == i {
                shift += measured[next].1;
                next += 1;
            }
            find.wrap_tops[i] += before;
        }
        ctx.request_repaint();
    }
    find.offset = output.state.offset;
    find.view = output.inner_rect.size();
    find.top_line = if wrap {
        find.wrap_tops.partition_point(|&t| t <= find.offset.y).saturating_sub(1)
    } else {
        (find.offset.y / (row_height + spacing)).floor().max(0.0) as usize
    };
}

// ---- PDF: continuous scrolling, pages rendered on demand ----

const PAGE_GAP: f32 = 6.0;
const MAX_CACHED_PAGES: usize = 12;
/// Zoom 1.0 is the page fitted to the window: the default, and as far out as it goes.
const PDF_MAX_ZOOM: f32 = 5.0;
/// Pixel width of a rendered page: the usual one, and the most when zoomed in (bounds the memory per page).
const PDF_RENDER_WIDTH: u32 = 1400;
const PDF_MAX_RENDER_WIDTH: u32 = 3000;

/// Dark pages for PDFs (on by default): the luminance is flipped, hues are kept.
static PDF_DARK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

fn darken(image: &mut egui::ColorImage) {
    for p in image.pixels.iter_mut() {
        let [r, g, b, a] = p.to_array();
        // Page renders are opaque, so premultiplied and straight alpha are the same here.
        let l = (r as i32 * 77 + g as i32 * 151 + b as i32 * 28) >> 8;
        let shift = 255 - 2 * l;
        let f = |c: u8| (c as i32 + shift).clamp(0, 255) as u8;
        // Slightly soft: pure black paper is hard on the eyes.
        let lift = |c: u8| (c as u32 * 232 / 255) as u8 + 16;
        *p = egui::Color32::from_rgba_premultiplied(lift(f(r)), lift(f(g)), lift(f(b)), a);
    }
}

pub struct PdfView {
    page_count: u32,
    /// Height / width per page (page 0 is exact, the rest are filled in by the worker).
    /// Shape of page 1, for the window.
    first_aspect: f32,
    aspects: Vec<f32>,
    textures: HashMap<u32, egui::TextureHandle>,
    last_requested: Vec<u32>,
    req_tx: Sender<PdfReq>,
    resp_rx: Receiver<PdfMsg>,
    current: u32,
    offset_y: f32,
    offset_x: f32,
    zoom: f32,
    /// The page width in pixels asked of the renderer, and what each cached page was drawn at.
    render_width: u32,
    texture_width: HashMap<u32, u32>,
    jump_to: Option<f32>,
    pager_clicks: (bool, bool),
    /// Messages received but not yet handled (page uploads are spread over several frames).
    stash: std::collections::VecDeque<PdfMsg>,
    /// Find (Ctrl+F): matches arrive from the worker in page order.
    pub find: FindBar,
    hits: Vec<PdfHit>,
    /// Page -> indices into `hits`.
    page_hits: HashMap<u32, Vec<usize>>,
    search_id: u64,
    searching: bool,
    scroll_hit: Option<usize>,
    view_h: f32,
    /// Page thumbnail sidebar: hidden every time a PDF is opened, shown with the title bar's hamburger button.
    thumbs_open: bool,
    thumbs: HashMap<u32, egui::TextureHandle>,
    /// The pages whose thumbnails were last asked for (so the same list isn't sent every frame).
    thumb_requested: Vec<u32>,
    /// A thumbnail was clicked: scroll the pages to it.
    goto_page: Option<u32>,
    /// The page the sidebar was last scrolled to follow, and its current scroll offset.
    thumb_followed: Option<u32>,
    thumb_offset: f32,
}

/// Sidebar width, thumbnails kept in memory (older / farther ones are dropped), and spacing.
const THUMB_PANEL_W: f32 = 168.0;
const MAX_THUMBS: usize = 80;
const THUMB_LABEL_H: f32 = 22.0;
const THUMB_GAP: f32 = 10.0;

impl PdfView {
    fn new(p: PdfLoaded) -> Self {
        Self {
            page_count: p.page_count,
            first_aspect: p.first_aspect,
            aspects: vec![p.first_aspect; p.page_count as usize],
            textures: HashMap::new(),
            last_requested: Vec::new(),
            req_tx: p.req_tx,
            resp_rx: p.resp_rx,
            current: 0,
            offset_y: 0.0,
            offset_x: 0.0,
            zoom: 1.0,
            render_width: PDF_RENDER_WIDTH,
            texture_width: HashMap::new(),
            jump_to: None,
            pager_clicks: (false, false),
            stash: std::collections::VecDeque::new(),
            find: FindBar::new(),
            hits: Vec::new(),
            page_hits: HashMap::new(),
            search_id: 0,
            searching: false,
            scroll_hit: None,
            view_h: 400.0,
            thumbs_open: false,
            thumbs: HashMap::new(),
            thumb_requested: Vec::new(),
            goto_page: None,
            thumb_followed: None,
            thumb_offset: 0.0,
        }
    }

    fn start_search(&mut self) {
        self.search_id += 1;
        self.hits.clear();
        self.page_hits.clear();
        self.find.count = 0;
        self.find.current = 0;
        self.find.capped = false;
        self.scroll_hit = None;
        self.searching = !self.find.query.is_empty();
        self.find.busy = self.searching;
        let _ = self.req_tx.send(PdfReq::Search { id: self.search_id, query: self.find.query.clone(), case: self.find.case });
    }

    /// The PDF: pages, plus (when toggled from the title bar) the thumbnail sidebar with its own scrolling.
    fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::T) && !i.modifiers.any()) {
            self.toggle_thumbs();
        }
        if !self.thumbs_open {
            self.pages_ui(ui);
            return;
        }
        let full = ui.max_rect();
        let width = THUMB_PANEL_W.min(full.width() * 0.4);
        let side_rect = Rect::from_min_max(full.min, pos2(full.min.x + width, full.max.y));
        let main_rect = Rect::from_min_max(pos2(full.min.x + width + 1.0, full.min.y), full.max);
        let mut side_ui = ui.new_child(egui::UiBuilder::new().max_rect(side_rect).layout(egui::Layout::top_down(egui::Align::Min)));
        self.thumbs_ui(&mut side_ui);
        let mut main_ui = ui.new_child(egui::UiBuilder::new().max_rect(main_rect).layout(egui::Layout::top_down(egui::Align::Min)));
        self.pages_ui(&mut main_ui);
    }

    pub fn thumbs_open(&self) -> bool {
        self.thumbs_open
    }

    pub fn toggle_thumbs(&mut self) {
        self.thumbs_open = !self.thumbs_open;
        self.thumb_followed = None;
        if !self.thumbs_open {
            // Closed: free the pictures and forget what was asked for.
            self.thumbs.clear();
            self.thumb_requested.clear();
            let _ = self.req_tx.send(PdfReq::Thumbs(Vec::new()));
        }
    }

    /// The sidebar: one small picture per page, lazily rendered (only the ones in view are asked for), scrolling by itself.
    fn thumbs_ui(&mut self, ui: &mut egui::Ui) {
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0.0, theme::BAR_FILL);
        ui.painter().vline(rect.right() - 0.5, rect.y_range(), egui::Stroke::new(1.0, Color32::from_white_alpha(18)));
        let thumb_w = (rect.width() - 36.0).clamp(70.0, 130.0);
        let mut tops = Vec::with_capacity(self.aspects.len());
        let mut y = THUMB_GAP;
        for aspect in &self.aspects {
            tops.push(y);
            y += thumb_w * aspect.clamp(0.2, 5.0) + THUMB_LABEL_H + THUMB_GAP;
        }
        let total = y;
        let current = self.current;
        let hovering = ui.rect_contains_pointer(rect);

        let mut area = egui::ScrollArea::vertical().id_salt("pdf_thumb_scroll").auto_shrink([false, false]);
        // Follow the page being read (unless the pointer is in the sidebar: the user is browsing it).
        if self.thumb_followed != Some(current) && !hovering {
            if let Some(&top) = tops.get(current as usize) {
                let item_h = thumb_w * self.aspects[current as usize].clamp(0.2, 5.0) + THUMB_LABEL_H;
                let view = rect.height();
                if top < self.thumb_offset || top + item_h > self.thumb_offset + view {
                    area = area.vertical_scroll_offset((top - view / 3.0).max(0.0));
                }
            }
            self.thumb_followed = Some(current);
        }
        let aspects = &self.aspects;
        let thumbs = &self.thumbs;
        let mut clicked: Option<u32> = None;
        let mut wanted: Vec<u32> = Vec::new();
        let output = area.show_viewport(ui, |ui, viewport| {
            ui.set_height(total);
            let origin = ui.min_rect().min;
            let x0 = origin.x + ((ui.available_width() - thumb_w) / 2.0).max(0.0);
            for (i, &top) in tops.iter().enumerate() {
                let h = thumb_w * aspects[i].clamp(0.2, 5.0);
                // Visible, or within about one screen (so thumbnails are ready when scrolled to).
                if top + h < viewport.min.y - viewport.height() || top > viewport.max.y + viewport.height() {
                    continue;
                }
                wanted.push(i as u32);
                let img = Rect::from_min_size(pos2(x0, origin.y + top), vec2(thumb_w, h));
                let item = Rect::from_min_max(pos2(img.left() - 4.0, img.top() - 4.0), pos2(img.right() + 4.0, img.bottom() + THUMB_LABEL_H));
                let response = ui.interact(item, ui.id().with(("pdf_thumb", i)), Sense::click());
                let selected = i as u32 == current;
                if response.hovered() && !selected {
                    ui.painter().rect_filled(item, 6.0, Color32::from_white_alpha(14));
                }
                match thumbs.get(&(i as u32)) {
                    Some(tex) => {
                        ui.painter().image(tex.id(), img, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                    }
                    None => {
                        ui.painter().rect_filled(img, 2.0, Color32::from_gray(52));
                    }
                }
                if selected {
                    ui.painter().rect_stroke(img.expand(2.0), 3.0, egui::Stroke::new(2.0, theme::ACCENT));
                }
                ui.painter().text(
                    pos2(img.center().x, img.bottom() + 12.0),
                    Align2::CENTER_CENTER,
                    format!("{}", i + 1),
                    FontId::proportional(12.0),
                    if selected { theme::ACCENT } else { Color32::from_gray(170) },
                );
                if response.clicked() {
                    clicked = Some(i as u32);
                }
            }
        });
        self.thumb_offset = output.state.offset.y;
        if let Some(page) = clicked {
            self.goto_page = Some(page);
            self.thumb_followed = Some(page);
            ui.ctx().request_repaint();
        }
        // Ask only for what is missing, nearest the middle of the view first.
        if wanted != self.thumb_requested {
            let mid = (output.state.offset.y + rect.height() / 2.0).max(0.0);
            let mut missing: Vec<u32> = wanted.iter().copied().filter(|p| !self.thumbs.contains_key(p)).collect();
            missing.sort_by(|a, b| {
                let da = (tops[*a as usize] - mid).abs();
                let db = (tops[*b as usize] - mid).abs();
                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
            });
            self.thumb_requested = wanted;
            let _ = self.req_tx.send(PdfReq::Thumbs(missing));
        }
    }

    fn pages_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let area_rect = ui.max_rect();

        // D switches between dark pages (white paper turned dark, colours kept) and the original white pages.
        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::D) && !i.modifiers.any()) {
            let now = !PDF_DARK.load(std::sync::atomic::Ordering::Relaxed);
            PDF_DARK.store(now, std::sync::atomic::Ordering::Relaxed);
            // Pages are drawn again in the new look.
            self.textures.clear();
            self.thumbs.clear();
            self.thumb_requested.clear();
            self.last_requested.clear();
            self.stash.clear();
            ctx.request_repaint();
        }

        // Uploading a rendered page (~11 MB) to the GPU is the expensive part, so do at most ONE per frame and
        // ask for another frame if more are waiting. Doing several in one frame is what made scrolling stutter.
        // Size messages are cheap and are all taken.
        let mut uploaded = false;
        loop {
            if uploaded {
                // Something is still queued: come back next frame for it.
                if let Ok(msg) = self.resp_rx.try_recv() {
                    self.stash.push_back(msg);
                    ctx.request_repaint();
                }
                break;
            }
            let msg = match self.stash.pop_front() {
                Some(m) => m,
                None => match self.resp_rx.try_recv() {
                    Ok(m) => m,
                    Err(_) => break,
                },
            };
            match msg {
                PdfMsg::Sizes { start, aspects } => {
                    for (k, aspect) in aspects.into_iter().enumerate() {
                        if let Some(slot) = self.aspects.get_mut(start as usize + k) {
                            *slot = aspect;
                        }
                    }
                }
                PdfMsg::Hits { id, hits, done } => {
                    if id == self.search_id && self.searching {
                        let had_none = self.hits.is_empty();
                        for hit in hits {
                            self.page_hits.entry(hit.page).or_default().push(self.hits.len());
                            self.hits.push(hit);
                        }
                        self.find.count = self.hits.len();
                        self.find.capped = self.hits.len() >= pdf::MAX_PDF_HITS;
                        self.find.busy = !done;
                        if had_none && !self.hits.is_empty() {
                            self.find.current = 0;
                            self.scroll_hit = Some(0);
                        }
                    }
                }
                PdfMsg::Thumb(index, mut image) => {
                    if !self.thumbs_open {
                        continue;
                    }
                    if PDF_DARK.load(std::sync::atomic::Ordering::Relaxed) {
                        darken(&mut image);
                    }
                    let tex = ctx.load_texture(format!("pdf-thumb-{index}"), image, egui::TextureOptions::LINEAR);
                    self.thumbs.insert(index, tex);
                    // Keep memory low: drop the thumbnails farthest from the page being read.
                    while self.thumbs.len() > MAX_THUMBS {
                        let cur = self.current as i64;
                        let Some(&far) = self.thumbs.keys().max_by_key(|&&k| (k as i64 - cur).abs()) else { break };
                        self.thumbs.remove(&far);
                    }
                }
                PdfMsg::Page(index, mut image) => {
                    let width = image.width() as u32;
                    if PDF_DARK.load(std::sync::atomic::Ordering::Relaxed) {
                        darken(&mut image);
                    }
                    // A page that scrolled far away while it was rendering is not worth uploading.
                    if !self.last_requested.contains(&index) && self.textures.len() >= 4 {
                        continue;
                    }
                    let tex = ctx.load_texture(format!("pdf-page-{index}"), image, egui::TextureOptions::LINEAR);
                    self.textures.insert(index, tex);
                    self.texture_width.insert(index, width);
                    uploaded = true;
                }
            }
        }
        if !self.stash.is_empty() {
            ctx.request_repaint();
        }

        // Find (Ctrl+F): the box, then what it asked for.
        self.find.ui(&ctx, area_rect, ui.id().with("pdf_find"));
        if !self.find.open {
            if self.searching {
                self.searching = false;
                self.search_id += 1;
                let _ = self.req_tx.send(PdfReq::Search { id: self.search_id, query: String::new(), case: false });
            }
            if !self.hits.is_empty() {
                self.hits.clear();
                self.page_hits.clear();
            }
        } else {
            if self.find.take_changed() {
                self.start_search();
            }
            let step = self.find.take_step();
            if step != 0 && self.find.count > 0 {
                self.find.advance(step);
                self.scroll_hit = Some(self.find.current);
            }
        }

        // Ctrl + wheel and touchpad pinch (both arrive as `zoom_delta`), Ctrl + "+" / "-" / "0".
        let pointer = ctx.input(|i| i.pointer.hover_pos()).filter(|_| ui.rect_contains_pointer(area_rect));
        let old_zoom = self.zoom;
        ctx.input(|i| {
            if pointer.is_some() {
                self.zoom *= i.zoom_delta();
            }
            if i.modifiers.ctrl {
                if i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals) {
                    self.zoom *= 1.25;
                }
                if i.key_pressed(egui::Key::Minus) {
                    self.zoom /= 1.25;
                }
                if i.key_pressed(egui::Key::Num0) {
                    self.zoom = 1.0;
                }
            }
        });
        self.zoom = self.zoom.clamp(1.0, PDF_MAX_ZOOM);
        if self.zoom < 1.001 {
            self.zoom = 1.0;
        }

        // Layout: every page's top edge in scroll-content coordinates.
        let view_w = ui.available_width();
        let fit_w = view_w.max(200.0);
        let page_w = fit_w * self.zoom;
        let layout = |width: f32, aspects: &[f32]| {
            let mut tops = Vec::with_capacity(aspects.len());
            let mut y = 0.0;
            for aspect in aspects {
                tops.push(y);
                y += width * aspect + PAGE_GAP;
            }
            (tops, (y - PAGE_GAP).max(0.0))
        };
        let (tops, total_height) = layout(page_w, &self.aspects);
        let content_w = view_w.max(page_w);

        // Zooming keeps the spot under the pointer (or the middle of the view) where it is.
        let mut zoom_to = None;
        if self.zoom != old_zoom {
            let anchor = pointer.unwrap_or(area_rect.center()) - area_rect.min;
            let old_w = fit_w * old_zoom;
            let (old_tops, _) = layout(old_w, &self.aspects);
            let y = self.offset_y + anchor.y;
            let k = old_tops.iter().rposition(|&t| t <= y).unwrap_or(0);
            let frac_y = (y - old_tops[k]) / (old_w * self.aspects[k]).max(1.0);
            let frac_x = (self.offset_x + anchor.x - (view_w.max(old_w) - old_w) / 2.0) / old_w;
            zoom_to = Some(vec2(
                ((content_w - page_w) / 2.0 + frac_x * page_w - anchor.x).max(0.0),
                (tops[k] + frac_y * page_w * self.aspects[k] - anchor.y).max(0.0),
            ));
        }

        // Zoomed in, pages are drawn again with more pixels so the text stays sharp.
        let tallest = self.aspects.iter().copied().fold(1.0_f32, f32::max);
        let gpu_limit = (ctx.input(|i| i.max_texture_side) as f32 / tallest) as u32;
        let needed = (page_w * ctx.pixels_per_point()).ceil() as u32;
        let render_width = (needed.div_ceil(400) * 400).clamp(PDF_RENDER_WIDTH, PDF_MAX_RENDER_WIDTH.min(gpu_limit).max(PDF_RENDER_WIDTH));
        if render_width != self.render_width {
            self.render_width = render_width;
            let _ = self.req_tx.send(PdfReq::Width(render_width));
            self.last_requested.clear();
        }

        // Keys and last frame's clicks on the page pill (drawn over the pages below).
        let (prev, next) = std::mem::take(&mut self.pager_clicks);
        let (k_prev, k_next, k_first, k_last) = page_keys(&ctx);
        let last_page = self.page_count - 1;
        let goto = if let Some(page) = self.goto_page.take() {
            Some(page.min(last_page))
        } else if next || k_next {
            Some((self.current + 1).min(last_page))
        } else if prev || k_prev {
            Some(self.current.saturating_sub(1))
        } else if k_first {
            Some(0)
        } else if k_last {
            Some(last_page)
        } else {
            None
        };
        if let Some(page) = goto {
            self.jump_to = Some(tops[page as usize]);
        }

        if let Some(k) = self.scroll_hit.take() {
            if let Some(hit) = self.hits.get(k) {
                if let Some(&top) = tops.get(hit.page as usize) {
                    // A match with a position goes about a third of the way down the view; otherwise the page top.
                    let inside = hit.rects.first().map_or(0.0, |r| r[1] * page_w * self.aspects[hit.page as usize]);
                    let y = if hit.rects.is_empty() { top } else { top + inside - self.view_h / 3.0 };
                    self.jump_to = Some(y.max(0.0));
                }
            }
        }

        let mut area = egui::ScrollArea::both().id_salt("pdf_pages").auto_shrink([false, false]);
        if let Some(offset) = zoom_to {
            area = area.scroll_offset(offset);
        }
        if let Some(offset) = self.jump_to.take() {
            area = area.vertical_scroll_offset(offset);
        }
        let aspects = &self.aspects;
        let textures = &self.textures;
        let (hits, page_hits) = (&self.hits, &self.page_hits);
        let marking = self.find.open && !hits.is_empty();
        let current_hit = self.find.current;
        let output = area.show_viewport(ui, |ui, viewport| {
            ui.set_height(total_height);
            ui.set_width(content_w);
            let origin = ui.min_rect().min;
            let x0 = origin.x + (content_w - page_w) / 2.0;
            let mut wanted: Vec<u32> = Vec::new();
            for (i, &top) in tops.iter().enumerate() {
                let height = page_w * aspects[i];
                // Visible, or within ~one page of being visible (so it's ready when scrolled to).
                if top + height < viewport.min.y - 500.0 || top > viewport.max.y + 500.0 {
                    continue;
                }
                wanted.push(i as u32);
                let rect = Rect::from_min_size(pos2(x0, origin.y + top), vec2(page_w, height));
                match textures.get(&(i as u32)) {
                    Some(tex) => {
                        theme::rounded_image(ui.painter(), tex.id(), rect, rect);
                    }
                    None => {
                        ui.painter().rect_filled(rect, theme::MEDIA_RADIUS, Color32::from_gray(245));
                        ui.painter().text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            "Rendering…",
                            FontId::proportional(14.0),
                            Color32::DARK_GRAY,
                        );
                    }
                }
                // Find: the matches on this page.
                if marking {
                    if let Some(list) = page_hits.get(&(i as u32)) {
                        for &k in list {
                            let is_current = k == current_hit;
                            if hits[k].rects.is_empty() {
                                // No word positions (Windows): a marker beside the page.
                                let (width, color) = if is_current {
                                    (5.0, Color32::from_rgb(255, 150, 40))
                                } else {
                                    (3.0, Color32::from_rgba_unmultiplied(255, 210, 0, 150))
                                };
                                let bar = Rect::from_min_size(pos2(rect.left() + 2.0, rect.top()), vec2(width, height));
                                ui.painter().rect_filled(bar, 2.0, color);
                                continue;
                            }
                            for r in &hits[k].rects {
                                let word = Rect::from_min_max(
                                    pos2(rect.left() + r[0] * page_w, rect.top() + r[1] * height),
                                    pos2(rect.left() + r[2] * page_w, rect.top() + r[3] * height),
                                )
                                .expand(1.0);
                                if is_current {
                                    ui.painter().rect_filled(word, 2.0, Color32::from_rgba_unmultiplied(255, 140, 0, 130));
                                    ui.painter().rect_stroke(word, 2.0, egui::Stroke::new(1.5_f32, Color32::from_rgb(255, 140, 0)));
                                } else {
                                    ui.painter().rect_filled(word, 2.0, Color32::from_rgba_unmultiplied(255, 215, 0, 95));
                                }
                            }
                        }
                    }
                }
            }
            wanted
        });

        self.offset_y = output.state.offset.y;
        self.offset_x = output.state.offset.x;
        let view_h = output.inner_rect.height();
        self.view_h = view_h;
        let probe = self.offset_y + view_h * 0.35;
        self.current = tops.iter().rposition(|&t| t - PAGE_GAP <= probe).unwrap_or(0) as u32;

        // Ask the worker for pages we can see but don't have, nearest first.
        let wanted = output.inner;
        let centre = self.offset_y + view_h / 2.0;
        let mut missing: Vec<u32> = wanted
            .iter()
            .copied()
            .filter(|i| !self.textures.contains_key(i) || self.texture_width.get(i).map_or(true, |w| w.abs_diff(self.render_width) > 8))
            .collect();
        missing.sort_by(|a, b| {
            let dist = |i: &u32| (tops[*i as usize] + page_w * self.aspects[*i as usize] / 2.0 - centre).abs();
            dist(a).total_cmp(&dist(b))
        });
        if missing != self.last_requested {
            let _ = self.req_tx.send(PdfReq::Pages(missing.clone()));
            self.last_requested = missing;
        }

        let (clicked_prev, clicked_next) = theme::floating_pager(
            &ctx,
            ui.id().with("pdf_pager"),
            area_rect,
            &format!("{} / {}", self.current + 1, self.page_count),
            self.current > 0,
            self.current + 1 < self.page_count,
        );
        self.pager_clicks = (clicked_prev, clicked_next);
        if clicked_prev || clicked_next {
            ctx.request_repaint();
        }

        // Keep memory bounded: drop far-away pages.
        // Big (zoomed) pages are kept only while they are near the view.
        let big = self.render_width > 2000;
        if big || self.textures.len() > MAX_CACHED_PAGES {
            let keep: HashSet<u32> = wanted.into_iter().collect();
            let current = self.current;
            let reach = if big { 0 } else { 4 };
            self.textures.retain(|k, _| keep.contains(k) || k.abs_diff(current) <= reach);
        }
    }
}

// ---- spreadsheets ----

pub struct TableView {
    sheets: Vec<Sheet>,
    active: usize,
    /// Find (Ctrl+F)
    pub find: FindBar,
    hits: Vec<TableHit>,
    /// Matches in the sheet on screen: (row, column) -> (start, end, index in `hits`).
    cell_hits: HashMap<(usize, usize), Vec<(usize, usize, usize)>>,
    cell_hits_sheet: usize,
    scroll_to: Option<usize>,
    /// Row height in pixels (slider above the table).
    row_h: f32,
    /// Rows the user resized by hand: (sheet, row) -> height.
    row_heights: HashMap<(usize, usize), f32>,
    /// Per sheet: first cell of each merged range -> (rows, columns) it covers, and the other cells it hides.
    merged: Vec<MergeMap>,
    /// Column widths seen last frame (a merged cell spreads its text over several of them).
    col_w: Vec<f32>,
}

#[derive(Default)]
struct MergeMap {
    heads: HashMap<(usize, usize), (usize, usize)>,
    covered: HashSet<(usize, usize)>,
}

struct TableHit {
    sheet: usize,
    row: usize,
    col: usize,
    start: usize,
    end: usize,
}

fn col_letter(mut n: usize) -> String {
    let mut s = String::new();
    loop {
        s.insert(0, (b'A' + (n % 26) as u8) as char);
        if n < 26 {
            break;
        }
        n = n / 26 - 1;
    }
    s
}

impl TableView {
    fn new(sheets: Vec<Sheet>) -> Self {
        let merged = sheets
            .iter()
            .map(|sh| {
                let mut m = MergeMap::default();
                for &(r0, c0, r1, c1) in &sh.merges {
                    m.heads.insert((r0, c0), (r1 - r0 + 1, c1 - c0 + 1));
                    for r in r0..=r1 {
                        for c in c0..=c1 {
                            if (r, c) != (r0, c0) {
                                m.covered.insert((r, c));
                            }
                        }
                    }
                }
                m
            })
            .collect();
        Self {
            sheets,
            merged,
            col_w: Vec::new(),
            active: 0,
            find: FindBar::new(),
            hits: Vec::new(),
            cell_hits: HashMap::new(),
            cell_hits_sheet: 0,
            scroll_to: None,
            row_h: 20.0,
            row_heights: HashMap::new(),
        }
    }

    fn search(&mut self) {
        self.hits.clear();
        self.find.capped = false;
        if let Some(needle) = find::Needle::new(&self.find.query, self.find.case) {
            let mut found: Vec<(usize, usize)> = Vec::new();
            'all: for (si, sheet) in self.sheets.iter().enumerate() {
                for (r, row) in sheet.rows.iter().enumerate() {
                    for (c, cell) in row.iter().enumerate() {
                        found.clear();
                        find::find_in(cell, &needle, &mut found);
                        for &(start, end) in &found {
                            if self.hits.len() >= find::MAX_HITS {
                                self.find.capped = true;
                                break 'all;
                            }
                            self.hits.push(TableHit { sheet: si, row: r, col: c, start, end });
                        }
                    }
                }
            }
        }
        self.find.count = self.hits.len();
        // Prefer a match in the sheet on screen.
        self.find.current = self.hits.iter().position(|h| h.sheet == self.active).unwrap_or(0);
        self.go_to_hit();
    }

    fn go_to_hit(&mut self) {
        if let Some(hit) = self.hits.get(self.find.current) {
            self.active = hit.sheet;
            self.scroll_to = Some(self.find.current);
            self.rebuild_cell_hits();
        }
    }

    fn rebuild_cell_hits(&mut self) {
        self.cell_hits.clear();
        self.cell_hits_sheet = self.active;
        for (k, h) in self.hits.iter().enumerate() {
            if h.sheet == self.active {
                self.cell_hits.entry((h.row, h.col)).or_default().push((h.start, h.end, k));
            }
        }
    }

    fn chips(&self) -> Vec<Chip> {
        let Some(sheet) = self.sheets.get(self.active) else { return Vec::new() };
        vec![
            chip(icons::TABLE, sheet.name.clone()),
            chip(
                icons::LIST_NUMBERS,
                format!("{} × {}{}", sheet.rows.len(), sheet.ncols, if sheet.truncated { "+" } else { "" }),
            ),
        ]
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        // Find (Ctrl+F): the box, then what it asked for.
        let ctx = ui.ctx().clone();
        self.find.ui(&ctx, ui.max_rect(), ui.id().with("table_find"));
        if !self.find.open {
            if !self.hits.is_empty() {
                self.hits.clear();
                self.cell_hits.clear();
            }
        } else {
            if self.find.take_changed() {
                self.search();
            }
            let step = self.find.take_step();
            if step != 0 && self.find.count > 0 {
                self.find.advance(step);
                self.go_to_hit();
            }
        }

        if self.sheets.len() > 1 {
            ui.horizontal_wrapped(|ui| {
                for (i, sheet) in self.sheets.iter().enumerate() {
                    ui.selectable_value(&mut self.active, i, &sheet.name);
                }
            });
            ui.separator();
        }
        if self.cell_hits_sheet != self.active && !self.hits.is_empty() {
            self.rebuild_cell_hits(); // another sheet tab was clicked
        }
        let row_h = self.row_h;
        let (active_sheet, heights) = (self.active, &self.row_heights);
        let prev_w = self.col_w.clone();
        let no_merges = MergeMap::default();
        let merges = self.merged.get(self.active).unwrap_or(&no_merges);
        let mut resize: Option<(usize, f32)> = None;
        let mut reset_row: Option<usize> = None;
        let scroll_row = self.scroll_to.and_then(|k| self.hits.get(k)).map(|h| h.row);
        let scrolling = self.scroll_to.take().is_some();
        let (cell_hits, current) = (&self.cell_hits, self.find.current);
        let marking = self.find.open && !cell_hits.is_empty();
        let Some(sheet) = self.sheets.get(self.active) else { return };
        if sheet.rows.is_empty() {
            ui.centered_and_justified(|ui| ui.weak("(empty sheet)"));
            return;
        }
        let mut col_w: Vec<f32> = vec![0.0; sheet.ncols];

        ui.push_id(("sheet", self.active), |ui| {
            egui::ScrollArea::horizontal().auto_shrink([false, false]).show(ui, |ui| {
                let mut builder = TableBuilder::new(ui)
                    .striped(true)
                    .resizable(true)
                    .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                    .column(Column::exact(52.0));
                for _ in 0..sheet.ncols {
                    builder = builder.column(Column::initial(120.0).at_least(40.0).clip(true));
                }
                if let Some(row) = scroll_row {
                    builder = builder.scroll_to_row(row, Some(egui::Align::Center));
                }
                builder
                    .header(22.0, |mut header| {
                        header.col(|ui| {
                            ui.label("");
                        });
                        for c in 0..sheet.ncols {
                            header.col(|ui| {
                                col_w[c] = ui.max_rect().width();
                                ui.strong(col_letter(sheet.col0 as usize + c));
                            });
                        }
                    })
                    .body(|body| {
                        let row_heights = (0..sheet.rows.len()).map(|r| heights.get(&(active_sheet, r)).copied().unwrap_or(row_h));
                        body.heterogeneous_rows(row_heights, |mut row| {
                            let r = row.index();
                            let this_h = heights.get(&(active_sheet, r)).copied().unwrap_or(row_h);
                            let cell_wrap = if this_h >= 36.0 { egui::TextWrapMode::Wrap } else { egui::TextWrapMode::Truncate };
                            row.col(|ui| {
                                ui.weak((sheet.row0 as usize + r + 1).to_string());
                                // Drag the bottom edge of the row number to change that row's height (double-click: back to normal).
                                let cell = ui.max_rect();
                                let edge = Rect::from_min_max(pos2(cell.left(), cell.bottom() - 4.0), pos2(cell.right(), cell.bottom() + 2.0));
                                let grip = ui.interact(edge, ui.id().with(("row_edge", r)), Sense::click_and_drag());
                                if grip.hovered() || grip.dragged() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
                                    ui.painter().hline(cell.x_range(), cell.bottom() - 1.0, egui::Stroke::new(2.0, theme::ACCENT));
                                }
                                if grip.dragged() {
                                    resize = Some((r, (this_h + grip.drag_delta().y).clamp(14.0, 400.0)));
                                }
                                if grip.double_clicked() {
                                    reset_row = Some(r);
                                }
                            });
                            for c in 0..sheet.ncols {
                                row.col(|ui| {
                                    if merges.covered.contains(&(r, c)) {
                                        return; // part of a merged cell: its first cell shows the text
                                    }
                                    if let (Some(&(rows, cols)), Some(value)) = (merges.heads.get(&(r, c)), sheet.rows[r].get(c)) {
                                        // A merged cell: one box over all its columns, the text spread across it.
                                        let cell = ui.max_rect();
                                        let width: f32 = (c..(c + cols).min(sheet.ncols)).map(|k| prev_w.get(k).copied().filter(|w| *w > 0.0).unwrap_or(120.0)).sum();
                                        let clip = Rect::from_min_max(pos2(cell.left(), ui.clip_rect().top()), pos2(cell.left() + width, ui.clip_rect().bottom()));
                                        let p = ui.painter().with_clip_rect(clip);
                                        p.rect_filled(Rect::from_min_size(cell.min, vec2(width, cell.height())), 0.0, Color32::from_white_alpha(12));
                                        let color = ui.visuals().text_color();
                                        let wrap = if this_h >= 36.0 || rows > 1 { (width - 10.0).max(20.0) } else { f32::INFINITY };
                                        let galley = p.layout(value.clone(), TextStyle::Body.resolve(ui.style()), color, wrap);
                                        let y = if galley.size().y + 4.0 >= cell.height() { cell.top() + 2.0 } else { cell.center().y - galley.size().y / 2.0 };
                                        p.galley(pos2(cell.left() + 4.0, y), galley, color);
                                        return;
                                    }
                                    if let Some(value) = sheet.rows[r].get(c) {
                                        let list = if marking { cell_hits.get(&(r, c)) } else { None };
                                        match list {
                                            Some(list) => {
                                                let ranges: Vec<(usize, usize)> = list.iter().map(|h| (h.0, h.1)).collect();
                                                let cur = list.iter().position(|h| h.2 == current);
                                                let job = LayoutJob::single_section(
                                                    value.clone(),
                                                    TextFormat {
                                                        font_id: TextStyle::Body.resolve(ui.style()),
                                                        color: ui.visuals().text_color(),
                                                        ..Default::default()
                                                    },
                                                );
                                                let response = ui.add(
                                                    egui::Label::new(find::mark_job(job, &ranges, cur))
                                                        .wrap_mode(cell_wrap),
                                                );
                                                if scrolling && cur.is_some() {
                                                    response.scroll_to_me(Some(egui::Align::Center)); // sideways too
                                                }
                                            }
                                            None => {
                                                ui.add(egui::Label::new(value).wrap_mode(cell_wrap));
                                            }
                                        }
                                    }
                                });
                            }
                        });
                    });
            });
        });
        if col_w.iter().any(|w| *w > 0.0) {
            self.col_w = col_w;
        }
        if let Some((r, h)) = resize {
            self.row_heights.insert((self.active, r), h);
        }
        if let Some(r) = reset_row {
            self.row_heights.remove(&(self.active, r));
        }
    }

    /// Status bar (right end): the height of all rows. Single rows are resized by dragging their number.
    /// Everything has a fixed place: the reset icon's room is always kept (empty when there is nothing to reset), and the
    /// "NN px" text has a fixed width, so the slider never moves while it is dragged.
    fn footer_ui(&mut self, ui: &mut egui::Ui) {
        let changed = (self.row_h - 20.0).abs() > 0.5 || !self.row_heights.is_empty();
        let slot = vec2(30.0, 22.0);
        if changed {
            let reset = egui::Button::new(theme::icon_text(icons::ARROW_COUNTER_CLOCKWISE, 16.0)).min_size(slot).frame(false);
            if ui.add(reset).on_hover_text("Reset the row height").clicked() {
                self.row_h = 20.0;
                self.row_heights.clear();
            }
        } else {
            ui.allocate_space(slot);
        }
        ui.allocate_ui_with_layout(vec2(46.0, 22.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(format!("{} px", self.row_h as i32)).size(12.5).color(Color32::from_gray(170)));
        });
        ui.add(egui::Slider::new(&mut self.row_h, 16.0..=120.0).integer().show_value(false).trailing_fill(true));
        ui.label(egui::RichText::new("Row height").size(12.5).color(Color32::from_gray(150)));
    }
}

// ---- Word (simplified): continuous scroll, with approximate "pages" (one screenful each) ----

pub struct DocView {
    blocks: Vec<Block>,
    offset_y: f32,
    view_h: f32,
    total_h: f32,
    jump_to: Option<f32>,
    pager_clicks: (bool, bool),
    /// Find (Ctrl+F)
    pub find: FindBar,
    hits: Vec<DocHit>,
    /// `hits[block_first[i]..block_first[i + 1]]` are the matches in block i.
    block_first: Vec<usize>,
    /// Top of each block from the last frame (scroll-content coordinates).
    block_y: Vec<f32>,
    scroll_block: Option<usize>,
}

struct DocHit {
    block: usize,
    /// (row, column) when the match is in a table cell.
    cell: Option<(usize, usize)>,
    start: usize,
    end: usize,
}

/// A bullet is drawn as "•  text": the match offsets inside the text are shifted by this.
const BULLET: &str = "•  ";

impl DocView {
    fn new(blocks: Vec<Block>) -> Self {
        Self {
            blocks,
            offset_y: 0.0,
            view_h: 1.0,
            total_h: 1.0,
            jump_to: None,
            pager_clicks: (false, false),
            find: FindBar::new(),
            hits: Vec::new(),
            block_first: Vec::new(),
            block_y: Vec::new(),
            scroll_block: None,
        }
    }

    fn search(&mut self) {
        self.hits.clear();
        self.find.capped = false;
        self.block_first = vec![0; self.blocks.len() + 1];
        if let Some(needle) = find::Needle::new(&self.find.query, self.find.case) {
            let mut found: Vec<(usize, usize)> = Vec::new();
            let mut scan = |hits: &mut Vec<DocHit>, block: usize, cell: Option<(usize, usize)>, text: &str| {
                found.clear();
                find::find_in(text, &needle, &mut found);
                for &(start, end) in &found {
                    if hits.len() < find::MAX_HITS {
                        hits.push(DocHit { block, cell, start, end });
                    }
                }
            };
            for (i, block) in self.blocks.iter().enumerate() {
                self.block_first[i] = self.hits.len();
                match block {
                    Block::Heading(_, text) | Block::Para(text) | Block::Bullet(text) => scan(&mut self.hits, i, None, text),
                    Block::Table(rows) => {
                        for (r, row) in rows.iter().enumerate() {
                            for (c, cell) in row.iter().enumerate() {
                                scan(&mut self.hits, i, Some((r, c)), cell);
                            }
                        }
                    }
                }
            }
        }
        let n = self.blocks.len();
        self.block_first[n] = self.hits.len();
        self.find.capped = self.hits.len() >= find::MAX_HITS;
        self.find.count = self.hits.len();
        // Start at the first match on or below what is on screen.
        let top = self.offset_y;
        self.find.current = self
            .hits
            .iter()
            .position(|h| self.block_y.get(h.block).map_or(true, |y| *y + 4.0 >= top))
            .unwrap_or(0);
        self.scroll_block = self.hits.get(self.find.current).map(|h| h.block);
    }

    fn page_count(&self) -> u32 {
        ((self.total_h / self.view_h.max(1.0)).ceil() as u32).max(1)
    }

    fn current_page(&self) -> u32 {
        let pages = self.page_count();
        if self.offset_y + self.view_h >= self.total_h - 2.0 {
            return pages;
        }
        ((self.offset_y / self.view_h.max(1.0)).floor() as u32 + 1).min(pages)
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        if self.blocks.is_empty() {
            notice(ui, icons::FILE_TEXT, Color32::from_gray(150), "No text found in this document", None);
            return;
        }
        let ctx = ui.ctx().clone();
        let area_rect = ui.max_rect();

        // Find (Ctrl+F): the box, then what it asked for.
        self.find.ui(&ctx, area_rect, ui.id().with("doc_find"));
        if !self.find.open {
            if !self.hits.is_empty() {
                self.hits.clear();
            }
        } else {
            if self.find.take_changed() {
                self.search();
            }
            let find_step = self.find.take_step();
            if find_step != 0 && self.find.count > 0 {
                self.find.advance(find_step);
                self.scroll_block = self.hits.get(self.find.current).map(|h| h.block);
            }
        }
        if let Some(block) = self.scroll_block.take() {
            if let Some(&y) = self.block_y.get(block) {
                self.jump_to = Some((y - self.view_h / 3.0).max(0.0));
            }
        }

        let (prev, next) = std::mem::take(&mut self.pager_clicks);
        let (k_prev, k_next, k_first, k_last) = page_keys(&ctx);
        let step = self.view_h * 0.9;
        if next || k_next {
            self.jump_to = Some(self.offset_y + step);
        } else if prev || k_prev {
            self.jump_to = Some((self.offset_y - step).max(0.0));
        } else if k_first {
            self.jump_to = Some(0.0);
        } else if k_last {
            self.jump_to = Some(self.total_h);
        }

        let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if let Some(offset) = self.jump_to.take() {
            area = area.vertical_scroll_offset(offset);
        }
        let blocks = &self.blocks;
        let marking = self.find.open && !self.hits.is_empty();
        let (hits, block_first, current) = (&self.hits, &self.block_first, self.find.current);
        // Matches of one text (a block, or a table cell) as byte ranges, and which one is the current match.
        let marks_of = |block: usize, cell: Option<(usize, usize)>, shift: usize| -> (Vec<(usize, usize)>, Option<usize>) {
            let mut ranges = Vec::new();
            let mut cur = None;
            if marking && block + 1 < block_first.len() {
                for k in block_first[block]..block_first[block + 1] {
                    let h = &hits[k];
                    if h.cell == cell {
                        if k == current {
                            cur = Some(ranges.len());
                        }
                        ranges.push((h.start + shift, h.end + shift));
                    }
                }
            }
            (ranges, cur)
        };
        let output = area.show(ui, |ui| {
            let origin = ui.min_rect().top();
            let mut ys: Vec<f32> = Vec::with_capacity(blocks.len());
            // A centred reading column.
            let side = ((ui.available_width() - 800.0) / 2.0).max(0.0);
            egui::Frame::none()
                .outer_margin(egui::Margin::symmetric(side, 10.0))
                .show(ui, |ui| {
                    for (i, block) in blocks.iter().enumerate() {
                        ys.push(ui.cursor().top() - origin);
                        match block {
                            Block::Heading(level, text) => {
                                let size = match *level {
                                    1 => 26.0,
                                    2 => 22.0,
                                    3 => 19.0,
                                    _ => 17.0,
                                };
                                ui.add_space(8.0);
                                let (ranges, cur) = marks_of(i, None, 0);
                                if ranges.is_empty() {
                                    if theme::shaped::needs_shaping(text) {
                                        let color = ui.visuals().strong_text_color();
                                        theme::shaped::label(ui, text, size, color, true, None);
                                    } else {
                                        ui.label(RichText::new(text).size(size).strong());
                                    }
                                } else {
                                    let color = ui.visuals().strong_text_color();
                                    find::label(ui, text, theme::output_font(size), color, &ranges, cur);
                                }
                            }
                            Block::Para(text) => {
                                let (ranges, cur) = marks_of(i, None, 0);
                                if ranges.is_empty() {
                                    if theme::shaped::needs_shaping(text) {
                                        let (size, color) = (TextStyle::Body.resolve(ui.style()).size, ui.visuals().text_color());
                                        theme::shaped::label(ui, text, size, color, false, None);
                                    } else {
                                        ui.label(text);
                                    }
                                } else {
                                    let (font, color) = (TextStyle::Body.resolve(ui.style()), ui.visuals().text_color());
                                    find::label(ui, text, font, color, &ranges, cur);
                                }
                            }
                            Block::Bullet(text) => {
                                let (ranges, cur) = marks_of(i, None, BULLET.len());
                                if ranges.is_empty() {
                                    if theme::shaped::needs_shaping(text) {
                                        let (size, color) = (TextStyle::Body.resolve(ui.style()).size, ui.visuals().text_color());
                                        theme::shaped::label(ui, &format!("{BULLET}{text}"), size, color, false, None);
                                    } else {
                                        ui.label(format!("{BULLET}{text}"));
                                    }
                                } else {
                                    let (font, color) = (TextStyle::Body.resolve(ui.style()), ui.visuals().text_color());
                                    find::label(ui, &format!("{BULLET}{text}"), font, color, &ranges, cur);
                                }
                            }
                            Block::Table(rows) => {
                                egui::Grid::new(("docx_table", i)).striped(true).show(ui, |ui| {
                                    for (r, row) in rows.iter().enumerate() {
                                        for (c, cell) in row.iter().enumerate() {
                                            let (ranges, cur) = marks_of(i, Some((r, c)), 0);
                                            if ranges.is_empty() {
                                                if theme::shaped::needs_shaping(cell) {
                                                    let (size, color) =
                                                        (TextStyle::Body.resolve(ui.style()).size, ui.visuals().text_color());
                                                    theme::shaped::label(ui, cell, size, color, false, Some(320.0));
                                                } else {
                                                    ui.label(cell);
                                                }
                                            } else {
                                                let (font, color) =
                                                    (TextStyle::Body.resolve(ui.style()), ui.visuals().text_color());
                                                find::label(ui, cell, font, color, &ranges, cur);
                                            }
                                        }
                                        ui.end_row();
                                    }
                                });
                            }
                        }
                        ui.add_space(4.0);
                    }
                });
            ys
        });
        self.block_y = output.inner;
        self.offset_y = output.state.offset.y;
        self.view_h = output.inner_rect.height();
        self.total_h = output.content_size.y;

        let (current, pages) = (self.current_page(), self.page_count());
        let (clicked_prev, clicked_next) = theme::floating_pager(
            &ctx,
            ui.id().with("doc_pager"),
            area_rect,
            &format!("{current} / {pages}"),
            current > 1,
            current < pages,
        );
        self.pager_clicks = (clicked_prev, clicked_next);
        if clicked_prev || clicked_next {
            ctx.request_repaint();
        }
    }
}

// ---- PowerPoint (text only): one slide at a time ----

pub struct SlidesView {
    slides: Vec<Slide>,
    current: usize,
    last_flip: f64,
    pager_clicks: (bool, bool),
    /// Find (Ctrl+F)
    pub find: FindBar,
    hits: Vec<SlideHit>,
    /// The slides as pictures (colours, shapes, images), made on a worker thread.
    renderer: office::pptx_svg::Renderer,
    /// Size of the slides in points: the window takes their shape.
    size: Option<(f32, f32)>,
}

struct SlideHit {
    slide: usize,
    para: usize,
    start: usize,
    end: usize,
}

impl SlidesView {
    fn new(slides: Vec<Slide>, path: PathBuf) -> Self {
        let size = office::pptx_svg::slide_size(&path);
        Self {
            slides,
            current: 0,
            last_flip: 0.0,
            pager_clicks: (false, false),
            find: FindBar::new(),
            hits: Vec::new(),
            renderer: office::pptx_svg::Renderer::new(path),
            size,
        }
    }

    fn search(&mut self) {
        self.hits.clear();
        if let Some(needle) = find::Needle::new(&self.find.query, self.find.case) {
            let mut found: Vec<(usize, usize)> = Vec::new();
            'all: for (si, slide) in self.slides.iter().enumerate() {
                for (pi, para) in slide.paras.iter().enumerate() {
                    found.clear();
                    find::find_in(para, &needle, &mut found);
                    for &(start, end) in &found {
                        if self.hits.len() >= find::MAX_HITS {
                            break 'all;
                        }
                        self.hits.push(SlideHit { slide: si, para: pi, start, end });
                    }
                }
            }
        }
        self.find.capped = self.hits.len() >= find::MAX_HITS;
        self.find.count = self.hits.len();
        // First match on this slide or later.
        self.find.current = self.hits.iter().position(|h| h.slide >= self.current).unwrap_or(0);
        self.go_to_hit();
    }

    fn go_to_hit(&mut self) {
        if let Some(hit) = self.hits.get(self.find.current) {
            self.current = hit.slide;
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        if self.slides.is_empty() {
            notice(ui, icons::PRESENTATION_CHART, Color32::from_gray(150), "No slides found", None);
            return;
        }
        let ctx = ui.ctx().clone();
        let area_rect = ui.max_rect();
        let last = self.slides.len() - 1;

        // Find (Ctrl+F): the box, then what it asked for.
        self.find.ui(&ctx, area_rect, ui.id().with("slides_find"));
        if !self.find.open {
            if !self.hits.is_empty() {
                self.hits.clear();
            }
        } else {
            if self.find.take_changed() {
                self.search();
            }
            let find_step = self.find.take_step();
            if find_step != 0 && self.find.count > 0 {
                self.find.advance(find_step);
                self.go_to_hit();
            }
        }

        let (prev, next) = std::mem::take(&mut self.pager_clicks);
        let (k_prev, k_next, k_first, k_last) = page_keys(&ctx);

        // Mouse wheel / two-finger scroll flips slides (with a short cooldown so inertia doesn't skip).
        let (wheel, now) = ctx.input(|i| (i.raw_scroll_delta.y, i.time));
        let hovered = ui.rect_contains_pointer(area_rect);
        let mut wheel_next = false;
        let mut wheel_prev = false;
        if hovered && wheel.abs() > 1.0 && now - self.last_flip > 0.25 {
            wheel_next = wheel < 0.0;
            wheel_prev = wheel > 0.0;
        }

        let before = self.current;
        if next || k_next || wheel_next {
            self.current = (self.current + 1).min(last);
        } else if prev || k_prev || wheel_prev {
            self.current = self.current.saturating_sub(1);
        } else if k_first {
            self.current = 0;
        } else if k_last {
            self.current = last;
        }
        if self.current != before && (wheel_next || wheel_prev) {
            self.last_flip = now;
        }

        let shown = self.current;

        // The slide as it looks in PowerPoint. Until that picture is ready (or when it can't be made, or while Find
        // has matches on this slide to show) the slide's plain text is shown instead.
        self.renderer.poll(&ctx);
        let ppp = ctx.pixels_per_point();
        let avail = ui.available_size();
        let px = (((avail.x.max(320.0) * ppp) / 256.0).ceil() * 256.0).clamp(768.0, 2560.0) as u32;
        self.renderer.request(&ctx, shown, px);
        let find_here = self.find.open && self.hits.iter().any(|h| h.slide == shown);
        let picture = if find_here { None } else { self.renderer.get(shown, px) };
        let drawn = picture.is_some();
        if let Some((texture, size_pt)) = picture {
            // Next and previous slides are prepared while this one is looked at.
            if shown < last {
                self.renderer.request(&ctx, shown + 1, px);
            }
            if shown > 0 {
                self.renderer.request(&ctx, shown - 1, px);
            }
            // The slide fills the window (which has the slide's shape); if the window is resized it is centred.
            let aspect = (size_pt.x / size_pt.y).max(0.1);
            let (max_w, max_h) = (avail.x.max(100.0), avail.y.max(100.0));
            let (w, h) = if max_w / aspect <= max_h { (max_w, max_w / aspect) } else { (max_h * aspect, max_h) };
            ui.vertical_centered(|ui| {
                ui.add_space(((avail.y - h) / 2.0).max(0.0));
                let (rect, _) = ui.allocate_exact_size(vec2(w, h), egui::Sense::hover());
                ui.painter().image(
                    texture.id(),
                    rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            });
        }

        let slide = &self.slides[self.current];
        let side = ((ui.available_width() - 900.0) / 2.0).max(12.0);
        if !drawn {
        egui::Frame::none()
            .fill(theme::CARD_FILL)
            .rounding(egui::Rounding::same(14.0))
            .inner_margin(egui::Margin::same(30.0))
            .outer_margin(egui::Margin::symmetric(side, 10.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height((ui.available_height() - 100.0).max(120.0));
                for (j, para) in slide.paras.iter().enumerate() {
                    // Matches in this paragraph (only while the box is open).
                    let mut ranges: Vec<(usize, usize)> = Vec::new();
                    let mut cur: Option<usize> = None;
                    if self.find.open {
                        for (k, h) in self.hits.iter().enumerate() {
                            if h.slide == shown && h.para == j {
                                if k == self.find.current {
                                    cur = Some(ranges.len());
                                }
                                ranges.push((h.start, h.end));
                            }
                        }
                    }
                    let size = if j == 0 { 28.0 } else { 16.0 };
                    if ranges.is_empty() {
                        if j == 0 {
                            ui.label(RichText::new(para.as_str()).size(size).strong());
                        } else {
                            ui.label(RichText::new(para.as_str()).size(size));
                        }
                    } else {
                        let color = if j == 0 { ui.visuals().strong_text_color() } else { ui.visuals().text_color() };
                        find::label(ui, para, theme::output_font(size), color, &ranges, cur);
                    }
                    if j == 0 {
                        ui.add_space(10.0);
                    }
                }
            });
        }

        let (clicked_prev, clicked_next) = theme::floating_pager(
            &ctx,
            ui.id().with("slides_pager"),
            area_rect,
            &format!("{} / {}", self.current + 1, self.slides.len()),
            self.current > 0,
            self.current < last,
        );
        self.pager_clicks = (clicked_prev, clicked_next);
        if clicked_prev || clicked_next {
            ctx.request_repaint();
        }
    }
}

// ---- archives ----

pub struct ArchiveView {
    /// Opened from the archive card: the window grows to the big browsing size.
    from_card: bool,
    listing: Listing,
    selected: Option<usize>,
    child: Option<Box<Pane>>,
    scroll_to: Option<usize>,
}

impl ArchiveView {
    fn new(ctx: &egui::Context, listing: Listing) -> Self {
        let mut view = Self { from_card: false, listing, selected: None, child: None, scroll_to: None };
        if let Some(first) = view.step(true) {
            view.select(ctx, first);
        }
        view
    }

    /// Next (or previous) file entry relative to the selection, skipping folders.
    fn step(&self, down: bool) -> Option<usize> {
        let entries = &self.listing.entries;
        match (self.selected, down) {
            (None, _) => entries.iter().position(|e| !e.is_dir),
            (Some(cur), true) => (cur + 1..entries.len()).find(|&i| !entries[i].is_dir),
            (Some(cur), false) => (0..cur).rev().find(|&i| !entries[i].is_dir),
        }
    }

    /// Extract the entry to a temp file on a background thread, then preview it like any other file.
    fn select(&mut self, ctx: &egui::Context, i: usize) {
        self.selected = Some(i);
        self.scroll_to = Some(i);
        let archive_path: PathBuf = self.listing.path.clone();
        let kind = self.listing.kind;
        let entry: Entry = self.listing.entries[i].clone();
        let job_ctx = ctx.clone();
        // Replacing the old pane drops it (this also stops any audio/video it was playing).
        self.child = None;
        self.child = Some(Box::new(Pane::spawn(ctx, move || {
            match archive::extract(&archive_path, kind, &entry) {
                Ok(tmp) => load(&tmp, &job_ctx),
                Err(e) => Loaded::Failed(e),
            }
        })));
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let typing = ctx.wants_keyboard_input();
        let (down, up) = ctx.input(|i| (i.key_pressed(egui::Key::ArrowDown), i.key_pressed(egui::Key::ArrowUp)));
        let mut clicked: Option<usize> = if !typing && (down || up) { self.step(down) } else { None };

        let scroll_to = self.scroll_to.take();
        let selected = self.selected;
        let entries = &self.listing.entries;

        egui::SidePanel::left(ui.id().with("archive_list"))
            .frame(egui::Frame::none().fill(theme::PANEL_FILL).inner_margin(egui::Margin::same(6.0)))
            .resizable(true)
            .default_width(340.0)
            .width_range(200.0..=640.0)
            .show_inside(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
                if let Some(target) = scroll_to {
                    area = area.vertical_scroll_offset((target as f32 * (theme::ROW_HEIGHT + 2.0) - 120.0).max(0.0));
                }
                area.show_rows(ui, theme::ROW_HEIGHT, entries.len(), |ui, range| {
                    for i in range {
                        let entry = &entries[i];
                        if entry.is_dir {
                            theme::list_row(ui, false, icons::FOLDER_SIMPLE, entry.name.trim_end_matches('/'), "", true);
                        } else {
                            let response = theme::list_row(
                                ui,
                                selected == Some(i),
                                theme::file_icon(&entry.name),
                                &entry.name,
                                &human_size(entry.size),
                                false,
                            );
                            if response.clicked() {
                                clicked = Some(i);
                            }
                        }
                    }
                });
            });

        if let Some(i) = clicked {
            self.select(&ctx, i);
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().inner_margin(egui::Margin::same(6.0)))
            .show_inside(ui, |ui| match self.child.as_mut() {
                Some(pane) => {
                    pane.content.set_embedded();
                    pane.ui(ui)
                }
                None => notice(ui, icons::STACK, Color32::from_gray(150), "Nothing to preview in this archive", None),
            });
    }
}

// ---- password-protected PDF ----

/// "This 3D file is big: it would use a lot of memory. Proceed?" Shown instead of loading files over
/// `model::CONFIRM_BYTES`; "Open anyway" loads the model on a background thread and replaces this view.
pub struct BigModelView {
    path: PathBuf,
    size: u64,
    attempt: Option<Receiver<Loaded>>,
}

impl BigModelView {
    fn new(path: PathBuf, size: u64) -> Self {
        Self { path, size, attempt: None }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let path = self.path.clone();
        let job_ctx = ctx.clone();
        std::thread::spawn(move || {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| load_model_now(&path, &ext)))
                .unwrap_or_else(|_| Loaded::Failed("This 3D file couldn't be read".into()));
            let _ = tx.send(loaded);
            job_ctx.request_repaint();
        });
        self.attempt = Some(rx);
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> Option<Content> {
        let ctx = ui.ctx().clone();
        let arrived = self.attempt.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(loaded) = arrived {
            self.attempt = None;
            return Some(Content::from_loaded(&ctx, loaded));
        }

        let busy = self.attempt.is_some();
        let (mut open, mut skip) = (false, false);
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.12).max(8.0));
            egui::Frame::none()
                .fill(theme::CARD_FILL)
                .rounding(egui::Rounding::same(16.0))
                .stroke(egui::Stroke::new(1.0_f32, Color32::from_white_alpha(22)))
                .inner_margin(egui::Margin::same(26.0))
                .show(ui, |ui| {
                    ui.set_width(CARD_WIDTH);
                    ui.vertical_centered(|ui| {
                        ui.label(theme::icon_text(icons::WARNING, 38.0).color(Color32::from_rgb(240, 170, 80)));
                        ui.add_space(8.0);
                        ui.label(RichText::new("Large 3D file").size(18.0).strong());
                        ui.add_space(6.0);
                        let text = if busy {
                            format!("Opening {} …", human_size(self.size))
                        } else {
                            format!(
                                "This file is {}. Opening it would consume more resources on your device \
                                 (memory and time).\n\nDo you want to proceed?",
                                human_size(self.size)
                            )
                        };
                        ui.add(
                            egui::Label::new(RichText::new(text).color(Color32::from_gray(200)))
                                .wrap_mode(egui::TextWrapMode::Wrap),
                        );
                        ui.add_space(14.0);
                        if busy {
                            ui.spinner();
                        } else {
                            if ui.add(egui::Button::new("Open anyway").min_size(vec2(180.0, 32.0))).clicked() {
                                open = true;
                            }
                            if ui.add(egui::Button::new("Skip").min_size(vec2(180.0, 32.0))).clicked() {
                                skip = true;
                            }
                        }
                    });
                });
        });
        if busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        if open {
            self.start(&ctx);
        }
        if skip {
            return Some(Content::Unsupported("Preview skipped for this large file.".into()));
        }
        None
    }
}

pub struct PdfLockView {
    path: PathBuf,
    input: String,
    show: bool,
    remember: bool,
    recent: Vec<String>,
    error: Option<String>,
    focus_pending: bool,
    /// (result, the password that worked)
    attempt: Option<Receiver<(Loaded, Option<String>)>>,
}

fn mask(password: &str) -> String {
    let first: String = password.chars().take(1).collect();
    format!("{first}{}", "•".repeat(password.chars().count().saturating_sub(1)))
}

const CARD_WIDTH: f32 = 340.0;

impl PdfLockView {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            input: String::new(),
            show: false,
            remember: passwords::remember_by_default(),
            recent: passwords::recent(),
            error: None,
            focus_pending: true,
            attempt: None,
        }
    }

    /// Try the candidates in order on a background thread; stop at the first that opens the PDF.
    fn start(&mut self, ctx: &egui::Context, candidates: Vec<String>) {
        let (tx, rx) = mpsc::channel();
        let path = self.path.clone();
        let job_ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut outcome = (Loaded::PdfLocked { path: path.clone() }, None);
            for password in candidates {
                match pdf::open(&path, &job_ctx, Some(&password)) {
                    Ok(opened) => {
                        outcome = (Loaded::Pdf(opened), Some(password));
                        break;
                    }
                    Err(PdfError::Locked) => continue,
                    Err(PdfError::Other(e)) => {
                        outcome = (Loaded::Failed(e), None);
                        break;
                    }
                }
            }
            let _ = tx.send(outcome);
            job_ctx.request_repaint();
        });
        self.attempt = Some(rx);
        self.error = None;
    }

    fn ui(&mut self, ui: &mut egui::Ui) -> Option<Content> {
        let ctx = ui.ctx().clone();

        let arrived = self.attempt.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some((loaded, used)) = arrived {
            self.attempt = None;
            match loaded {
                Loaded::PdfLocked { .. } => self.error = Some("Wrong password".into()),
                other => {
                    if self.remember {
                        if let Some(password) = used {
                            passwords::remember(&password);
                        }
                    }
                    return Some(Content::from_loaded(&ctx, other));
                }
            }
        }

        let busy = self.attempt.is_some();
        let file_name = self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut submit: Option<Vec<String>> = None;

        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.08).max(8.0));
            egui::Frame::none()
                .fill(theme::CARD_FILL)
                .rounding(egui::Rounding::same(16.0))
                .stroke(egui::Stroke::new(1.0_f32, Color32::from_white_alpha(22)))
                .inner_margin(egui::Margin::same(26.0))
                .show(ui, |ui| {
                    ui.set_width(CARD_WIDTH);

                    ui.vertical_centered(|ui| {
                        ui.label(theme::icon_text(icons::LOCK, 40.0).color(theme::ACCENT));
                        ui.add_space(6.0);
                        ui.label(RichText::new("Password required").size(20.0).strong());
                        ui.add(
                            egui::Label::new(RichText::new(file_name.as_str()).weak())
                                .wrap_mode(egui::TextWrapMode::Truncate),
                        );
                    });
                    ui.add_space(14.0);

                    // The box is drawn by a frame with equal padding top and bottom, so the text sits in the middle.
                    let field = egui::Frame::none()
                        .fill(Color32::from_rgb(17, 17, 20))
                        .rounding(egui::Rounding::same(8.0))
                        .stroke(egui::Stroke::new(1.0_f32, Color32::from_white_alpha(30)))
                        .inner_margin(egui::Margin::symmetric(12.0, 10.0))
                        .show(ui, |ui| {
                            ui.set_width(CARD_WIDTH - 24.0);
                            ui.add_enabled(
                                !busy,
                                egui::TextEdit::singleline(&mut self.input)
                                    .password(!self.show)
                                    .hint_text("Enter password")
                                    .frame(false)
                                    .desired_width(f32::INFINITY),
                            )
                        });
                    let edit = field.inner;
                    if edit.has_focus() {
                        ui.painter().rect_stroke(field.response.rect, 8.0, egui::Stroke::new(1.5_f32, theme::ACCENT));
                    }
                    if self.focus_pending {
                        edit.request_focus();
                        self.focus_pending = false;
                    }
                    if edit.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter)) && !self.input.is_empty() {
                        submit = Some(vec![self.input.clone()]);
                    }

                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.remember, "Remember");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (glyph, tip) = if self.show {
                                (icons::EYE_SLASH, "Hide password")
                            } else {
                                (icons::EYE, "Show password")
                            };
                            if theme::icon_button(ui, glyph, tip, false, true).clicked() {
                                self.show = !self.show;
                            }
                        });
                    });
                    ui.add_space(4.0);

                    let open = ui.add_enabled(
                        !busy && !self.input.is_empty(),
                        egui::Button::new(RichText::new("Open").size(15.0).strong())
                            .fill(theme::ACCENT.gamma_multiply(0.85))
                            .min_size(egui::vec2(CARD_WIDTH, 38.0)),
                    );
                    if open.clicked() {
                        submit = Some(vec![self.input.clone()]);
                    }

                    if !self.recent.is_empty() {
                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(4.0);
                        ui.label(RichText::new("Recent passwords").small().weak());
                        for password in self.recent.clone() {
                            let label = if self.show { password.clone() } else { mask(&password) };
                            let button = egui::Button::new(label).min_size(egui::vec2(CARD_WIDTH, 32.0));
                            if ui.add_enabled(!busy, button).clicked() {
                                submit = Some(vec![password]);
                            }
                        }
                        ui.horizontal(|ui| {
                            let try_all = egui::Button::new("Try all saved").min_size(egui::vec2(CARD_WIDTH - 44.0, 30.0));
                            if ui.add_enabled(!busy, try_all).clicked() {
                                submit = Some(self.recent.clone());
                            }
                            if theme::icon_button(ui, icons::TRASH, "Forget saved passwords", false, true).clicked() {
                                passwords::forget_all();
                                self.recent.clear();
                            }
                        });
                    }

                    if busy || self.error.is_some() {
                        ui.add_space(8.0);
                        ui.vertical_centered(|ui| {
                            if busy {
                                ui.label(RichText::new("Trying…").weak());
                            }
                            if let Some(error) = &self.error {
                                ui.colored_label(Color32::from_rgb(255, 120, 120), error.as_str());
                            }
                        });
                    }
                });
        });

        if let Some(candidates) = submit {
            self.start(&ctx, candidates);
        }
        None
    }
}


// ---- folder card (macOS Quick Look style) ----

pub struct FolderCardView {
    listing: Option<FolderListing>,
    name: String,
    items: usize,
    truncated: bool,
    modified: Option<std::time::SystemTime>,
    size: Option<(u64, bool)>,
    size_rx: Option<Receiver<(u64, bool)>>,
}

impl FolderCardView {
    fn new(ctx: &egui::Context, listing: FolderListing) -> Self {
        let dir = listing.dir.clone();
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| dir.display().to_string());
        let modified = std::fs::metadata(&dir).and_then(|m| m.modified()).ok();
        let (tx, rx) = mpsc::channel();
        let job_ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(folder::tree_size(&dir, std::time::Duration::from_millis(2500)));
            job_ctx.request_repaint();
        });
        Self {
            items: listing.entries.len(),
            truncated: listing.truncated,
            listing: Some(listing),
            name,
            modified,
            size: None,
            size_rx: Some(rx),
        }
    }

    fn modified_text(&self) -> String {
        use chrono::{DateTime, Local};
        let Some(t) = self.modified else { return "—".into() };
        let dt: DateTime<Local> = t.into();
        let today = Local::now().date_naive();
        let day = dt.date_naive();
        let time = dt.format("%-I:%M %p");
        if day == today {
            format!("Today at {time}")
        } else if today.pred_opt() == Some(day) {
            format!("Yesterday at {time}")
        } else {
            format!("{} at {time}", dt.format("%b %-d, %Y"))
        }
    }

    /// Draws the folder icon in `rect`.
    fn paint_folder(painter: &egui::Painter, rect: Rect, hot: bool) {
        // The folder colour of the system: yellow on Windows, the desktop's blue elsewhere.
        const BACK: [u8; 3] = if cfg!(windows) { [226, 160, 30] } else { [62, 140, 224] };
        const FRONT: [u8; 3] = if cfg!(windows) { [255, 206, 74] } else { [88, 176, 250] };
        let lift = if hot { 14 } else { 0 };
        let tint = |c: [u8; 3]| Color32::from_rgb(c[0].saturating_add(lift), c[1].saturating_add(lift), c[2].saturating_add(lift));
        let (w, h) = (rect.width(), rect.height());
        let back = Rect::from_min_size(rect.min + vec2(0.0, h * 0.10), vec2(w, h * 0.80));
        painter.rect_filled(back, 12.0, tint(BACK));
        // The tab.
        let tab = Rect::from_min_size(rect.min, vec2(w * 0.40, h * 0.22));
        painter.rect_filled(tab, 9.0, tint(BACK));
        // Paper sticking out.
        let paper = Rect::from_min_size(rect.min + vec2(w * 0.06, h * 0.18), vec2(w * 0.88, h * 0.30));
        painter.rect_filled(paper, 4.0, Color32::from_gray(238));
        // The front.
        let front = Rect::from_min_max(rect.min + vec2(0.0, h * 0.30), rect.max);
        painter.rect_filled(front, 12.0, tint(FRONT));
        painter.rect_stroke(front, 12.0, egui::Stroke::new(1.0, Color32::from_white_alpha(40)));
    }

    /// `Some(content)` once the folder was clicked: the browsing view.
    fn ui(&mut self, ui: &mut egui::Ui) -> Option<Content> {
        if let Some(rx) = &self.size_rx {
            match rx.try_recv() {
                Ok(v) => {
                    self.size = Some(v);
                    self.size_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => ui.ctx().request_repaint_after(std::time::Duration::from_millis(80)),
                Err(mpsc::TryRecvError::Disconnected) => self.size_rx = None,
            }
        }
        let area = ui.available_rect_before_wrap();
        // No title bar on the card: drag it by its background (Esc / Space close it).
        let background = ui.allocate_rect(area, Sense::click_and_drag());
        if background.drag_started() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        let painter = ui.painter_at(area);
        let cx = area.center().x;
        let icon_size = (area.height() * 0.36).clamp(90.0, 190.0);
        let icon_w = icon_size * 1.18;
        let top = area.top() + (area.height() * 0.10).max(14.0);
        let icon = Rect::from_min_size(pos2(cx - icon_w / 2.0, top), vec2(icon_w, icon_size));
        let id = ui.id().with("folder_card_icon");
        let response = ui.interact(icon.expand(8.0), id, Sense::click());
        Self::paint_folder(&painter, icon, response.hovered());
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let response = response.on_hover_text("Open the folder view");

        let mut y = icon.bottom() + 26.0;
        let name = painter.layout(
            self.name.clone(),
            FontId::proportional(22.0),
            Color32::from_gray(240),
            (area.width() - 40.0).max(60.0),
        );
        let name_h = name.size().y;
        painter.galley(pos2(cx - name.size().x / 2.0, y), name, Color32::WHITE);
        y += name_h + 6.0;

        let more = if self.truncated { "+" } else { "" };
        let items = format!("{}{} item{}", self.items, more, if self.items == 1 { "" } else { "s" });
        let sub = match self.size {
            Some((bytes, complete)) => format!("{}{}, {items}", if complete { "" } else { "≥ " }, human_size(bytes)),
            None => format!("Calculating size…, {items}"),
        };
        painter.text(pos2(cx, y), Align2::CENTER_TOP, sub, FontId::proportional(14.5), Color32::from_gray(160));
        y += 40.0;

        // Rule + "Last modified".
        let (l, r) = (area.left() + 36.0, area.right() - 36.0);
        painter.line_segment([pos2(l, y), pos2(r, y)], egui::Stroke::new(1.0, Color32::from_white_alpha(28)));
        y += 14.0;
        painter.text(pos2(l, y), Align2::LEFT_TOP, "Last modified", FontId::proportional(14.0), Color32::from_gray(150));
        painter.text(pos2(r, y), Align2::RIGHT_TOP, self.modified_text(), FontId::proportional(14.0), Color32::from_gray(225));
        y += 24.0;
        painter.text(
            pos2(cx, (y + 18.0).min(area.bottom() - 18.0)),
            Align2::CENTER_TOP,
            "Click the folder to browse it",
            FontId::proportional(12.0),
            Color32::from_gray(110),
        );

        if response.clicked() {
            if let Some(listing) = self.listing.take() {
                let mut view = FolderView::new(ui.ctx(), listing);
                view.from_card = true;
                return Some(Content::Folder(Box::new(view)));
            }
        }
        None
    }
}

// ---- archive card (like the folder card, with a zip icon) ----

pub struct ArchiveCardView {
    listing: Option<Listing>,
    name: String,
    kind_label: &'static str,
    items: usize,
    files: usize,
    unpacked: u64,
    packed: Option<u64>,
    truncated: bool,
    modified: Option<std::time::SystemTime>,
}

impl ArchiveCardView {
    fn new(listing: Listing) -> Self {
        let path = listing.path.clone();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string());
        let meta = std::fs::metadata(&path).ok();
        Self {
            kind_label: match listing.kind {
                archive::Kind::Zip => "ZIP archive",
                archive::Kind::SevenZ => "7-Zip archive",
                archive::Kind::Rar => "RAR archive",
            },
            items: listing.entries.len(),
            files: listing.entries.iter().filter(|e| !e.is_dir).count(),
            unpacked: listing.entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum(),
            packed: meta.as_ref().map(|m| m.len()),
            truncated: listing.truncated,
            modified: meta.and_then(|m| m.modified().ok()),
            listing: Some(listing),
            name,
        }
    }

    fn modified_text(&self) -> String {
        use chrono::{DateTime, Local};
        let Some(t) = self.modified else { return "—".into() };
        let dt: DateTime<Local> = t.into();
        let today = Local::now().date_naive();
        let day = dt.date_naive();
        let time = dt.format("%-I:%M %p");
        if day == today {
            format!("Today at {time}")
        } else if today.pred_opt() == Some(day) {
            format!("Yesterday at {time}")
        } else {
            format!("{} at {time}", dt.format("%b %-d, %Y"))
        }
    }

    /// The zipped-folder icon in `rect`, from assets/zip-folder.svg (drawn once per size, at screen resolution).
    fn paint_zip(painter: &egui::Painter, rect: Rect, hot: bool) {
        // The part of the 256 x 256 drawing that is used: the folder and its soft shadow.
        const ART: (f32, f32, f32, f32) = (20.0, 24.0, 216.0, 200.0);
        let rect = if hot { rect.expand(3.0) } else { rect };
        let ctx = painter.ctx();
        let scale = (rect.width() / ART.2).min(rect.height() / ART.3);
        let shown = Rect::from_center_size(rect.center(), vec2(ART.2, ART.3) * scale);
        let pixel_scale = scale * ctx.pixels_per_point();
        let size = [(ART.2 * pixel_scale).round().max(1.0) as u32, (ART.3 * pixel_scale).round().max(1.0) as u32];
        let id = egui::Id::new(("zip_icon", size));
        let cached: Option<egui::TextureHandle> = ctx.data(|d| d.get_temp(id));
        let texture = cached.or_else(|| {
            let tree = resvg::usvg::Tree::from_data(include_bytes!("../assets/zip-folder.svg"), &Default::default()).ok()?;
            let mut pixmap = resvg::tiny_skia::Pixmap::new(size[0], size[1])?;
            let transform = resvg::tiny_skia::Transform::from_row(pixel_scale, 0.0, 0.0, pixel_scale, -ART.0 * pixel_scale, -ART.1 * pixel_scale);
            resvg::render(&tree, transform, &mut pixmap.as_mut());
            let image = egui::ColorImage::from_rgba_premultiplied([size[0] as usize, size[1] as usize], pixmap.data());
            let texture = ctx.load_texture("zip-icon", image, egui::TextureOptions::LINEAR);
            ctx.data_mut(|d| d.insert_temp(id, texture.clone()));
            Some(texture)
        });
        if let Some(texture) = texture {
            painter.image(texture.id(), shown, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        }
    }

    /// `Some(content)` once the archive was clicked: the browsing view.
    fn ui(&mut self, ui: &mut egui::Ui) -> Option<Content> {
        let area = ui.available_rect_before_wrap();
        // No title bar on the card: drag it by its background (Esc / Space close it).
        let background = ui.allocate_rect(area, Sense::click_and_drag());
        if background.drag_started() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        let painter = ui.painter_at(area);
        let cx = area.center().x;
        let icon_size = (area.height() * 0.36).clamp(90.0, 190.0);
        let icon_w = icon_size * 1.18;
        let top = area.top() + (area.height() * 0.10).max(14.0);
        let icon = Rect::from_min_size(pos2(cx - icon_w / 2.0, top), vec2(icon_w, icon_size));
        let id = ui.id().with("archive_card_icon");
        let response = ui.interact(icon.expand(8.0), id, Sense::click());
        Self::paint_zip(&painter, icon, response.hovered());
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let response = response.on_hover_text("Open the archive view");

        let mut y = icon.bottom() + 26.0;
        let name = painter.layout(self.name.clone(), FontId::proportional(22.0), Color32::from_gray(240), (area.width() - 40.0).max(60.0));
        let name_h = name.size().y;
        painter.galley(pos2(cx - name.size().x / 2.0, y), name, Color32::WHITE);
        y += name_h + 6.0;

        let more = if self.truncated { "+" } else { "" };
        let sub = format!(
            "{}, {}{} file{}, {} unpacked",
            self.kind_label,
            self.files,
            more,
            if self.files == 1 { "" } else { "s" },
            human_size(self.unpacked)
        );
        painter.text(pos2(cx, y), Align2::CENTER_TOP, sub, FontId::proportional(14.5), Color32::from_gray(160));
        y += 40.0;

        // Rule, "Last modified" and "Compressed size".
        let (l, r) = (area.left() + 36.0, area.right() - 36.0);
        painter.line_segment([pos2(l, y), pos2(r, y)], egui::Stroke::new(1.0, Color32::from_white_alpha(28)));
        y += 14.0;
        painter.text(pos2(l, y), Align2::LEFT_TOP, "Last modified", FontId::proportional(14.0), Color32::from_gray(150));
        painter.text(pos2(r, y), Align2::RIGHT_TOP, self.modified_text(), FontId::proportional(14.0), Color32::from_gray(225));
        y += 24.0;
        if let Some(packed) = self.packed {
            painter.text(pos2(l, y), Align2::LEFT_TOP, "Compressed size", FontId::proportional(14.0), Color32::from_gray(150));
            painter.text(pos2(r, y), Align2::RIGHT_TOP, human_size(packed), FontId::proportional(14.0), Color32::from_gray(225));
            y += 24.0;
        }
        let _ = self.items;
        painter.text(
            pos2(cx, (y + 18.0).min(area.bottom() - 18.0)),
            Align2::CENTER_TOP,
            "Click the archive to browse it",
            FontId::proportional(12.0),
            Color32::from_gray(110),
        );

        if response.clicked() {
            if let Some(listing) = self.listing.take() {
                let mut view = ArchiveView::new(ui.ctx(), listing);
                view.from_card = true;
                return Some(Content::Archive(Box::new(view)));
            }
        }
        None
    }
}

// ---- folders ----

pub struct FolderView {
    /// Opened from the folder card: the window grows to the big browsing size.
    from_card: bool,
    listing: FolderListing,
    selected: Option<usize>,
    child: Option<Box<Pane>>,
    /// The file being loaded after a selection change. The previous preview stays on screen until it is ready,
    /// so changing the selection doesn't blank / flash the whole preview area.
    pending: Option<Box<Pane>>,
    loading: Option<Receiver<Result<FolderListing, String>>>,
    scroll_to: Option<usize>,
    /// Scroll offset and visible height of the file list as of the last frame (to scroll only when needed).
    list_offset: f32,
    list_height: f32,
    error: Option<String>,
}

impl FolderView {
    fn new(ctx: &egui::Context, listing: FolderListing) -> Self {
        let mut view = Self {
            from_card: false,
            listing,
            selected: None,
            child: None,
            pending: None,
            loading: None,
            scroll_to: None,
            list_offset: 0.0,
            list_height: 0.0,
            error: None,
        };
        view.select_first_file(ctx);
        view
    }

    fn select_first_file(&mut self, ctx: &egui::Context) {
        self.selected = None;
        self.child = None;
        self.pending = None;
        if let Some(i) = self.listing.entries.iter().position(|e| !e.is_dir) {
            self.select(ctx, i);
        }
    }

    fn select(&mut self, ctx: &egui::Context, i: usize) {
        self.selected = Some(i);
        self.scroll_to = Some(i);
        self.pending = None; // a newer choice replaces one that was still loading
        let entry = &self.listing.entries[i];
        if entry.is_dir {
            self.child = None;
            return;
        }
        // Audio / video / 3D must stop right away; everything else stays on screen until the new file is ready.
        if self.child.as_ref().map_or(true, |c| c.content.must_drop_on_change()) {
            self.child = None;
        }
        let path = entry.path.clone();
        let job_ctx = ctx.clone();
        let pane = Box::new(Pane::spawn(ctx, move || load(&path, &job_ctx)));
        if self.child.is_none() {
            self.child = Some(pane); // nothing to keep on screen: show it (and its "Loading…") directly
        } else {
            self.pending = Some(pane);
        }
    }

    /// Swap in the pending pane once it has finished loading.
    fn promote_pending(&mut self, ctx: &egui::Context) {
        if let Some(mut pane) = self.pending.take() {
            pane.poll(ctx);
            if pane.is_loading() {
                self.pending = Some(pane);
                ctx.request_repaint_after(std::time::Duration::from_millis(30));
            } else {
                self.child = Some(pane);
            }
        }
    }

    fn navigate(&mut self, ctx: &egui::Context, dir: PathBuf) {
        let (tx, rx) = mpsc::channel();
        let job_ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(folder::list(&dir));
            job_ctx.request_repaint();
        });
        self.loading = Some(rx);
        self.error = None;
        self.child = None;
        self.pending = None;
    }

    fn step(&self, down: bool) -> Option<usize> {
        let n = self.listing.entries.len();
        if n == 0 {
            return None;
        }
        Some(match (self.selected, down) {
            (None, _) => 0,
            (Some(cur), true) => (cur + 1).min(n - 1),
            (Some(cur), false) => cur.saturating_sub(1),
        })
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.promote_pending(&ctx);

        let arrived = self.loading.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(result) = arrived {
            self.loading = None;
            match result {
                Ok(listing) => {
                    self.listing = listing;
                    self.select_first_file(&ctx);
                }
                Err(e) => self.error = Some(e),
            }
        }

        // Up/Down select, Enter opens a selected folder, Backspace goes up (not while typing, e.g. a password).
        let typing = ctx.wants_keyboard_input();
        let (down, up, enter, back) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Backspace),
            )
        });
        let mut clicked: Option<usize> = None;
        let mut open: Option<usize> = None;
        let mut open_window: Option<usize> = None;
        let mut go_up = false;
        if !typing && self.loading.is_none() {
            if down || up {
                clicked = self.step(down);
            }
            if enter {
                if let Some(i) = self.selected {
                    if self.listing.entries[i].is_dir {
                        open = Some(i);
                    } else {
                        open_window = Some(i);
                    }
                }
            }
            if back {
                go_up = true;
            }
        }

        let scroll_to = self.scroll_to.take();
        let selected = self.selected;
        let loading = self.loading.is_some();
        let error = self.error.clone();
        let parent = self.listing.dir.parent().map(Path::to_path_buf);
        let dir_text = self.listing.dir.display().to_string();
        let dir_name = self
            .listing
            .dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| dir_text.clone());
        let entries = &self.listing.entries;
        let dir_selected = selected.map(|i| entries[i].is_dir).unwrap_or(false);
        let mut list_state = (self.list_offset, self.list_height);

        egui::SidePanel::left(ui.id().with("folder_list"))
            .frame(egui::Frame::none().fill(theme::PANEL_FILL).inner_margin(egui::Margin::same(6.0)))
            .resizable(true)
            .default_width(340.0)
            .width_range(200.0..=640.0)
            .show_inside(ui, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                ui.horizontal(|ui| {
                    if theme::icon_button(ui, icons::ARROW_BEND_LEFT_UP, "Up one folder (Backspace)", false, parent.is_some())
                        .clicked()
                    {
                        go_up = true;
                    }
                    ui.label(theme::icon_text(icons::FOLDER_OPEN, 18.0).color(Color32::from_gray(170)));
                    ui.label(RichText::new(dir_name.as_str()).size(15.0).strong());
                });
                ui.label(RichText::new(dir_text.as_str()).small().weak());
                if loading {
                    ui.label(RichText::new("Loading…").weak());
                }
                if let Some(e) = &error {
                    ui.colored_label(Color32::from_rgb(255, 120, 120), e.as_str());
                }
                ui.add_space(2.0);

                ui.spacing_mut().item_spacing.y = 2.0;
                let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
                // Only move the list when the selected row is off-screen (and then just far enough), so clicking
                // a visible row doesn't make the list jump.
                if let Some(target) = scroll_to {
                    let row = theme::ROW_HEIGHT + 2.0;
                    let (top, bottom) = (target as f32 * row, target as f32 * row + theme::ROW_HEIGHT);
                    if self.list_height > 0.0 {
                        if top < self.list_offset {
                            area = area.vertical_scroll_offset((top - 4.0).max(0.0));
                        } else if bottom > self.list_offset + self.list_height {
                            area = area.vertical_scroll_offset((bottom - self.list_height + 4.0).max(0.0));
                        }
                    } else {
                        area = area.vertical_scroll_offset((top - 120.0).max(0.0));
                    }
                }
                let area_output = area.show_rows(ui, theme::ROW_HEIGHT, entries.len(), |ui, range| {
                    for i in range {
                        let entry = &entries[i];
                        let (glyph, size_text) = if entry.is_dir {
                            (icons::FOLDER_SIMPLE, String::new())
                        } else {
                            (theme::file_icon(&entry.name), human_size(entry.size))
                        };
                        let response = theme::list_row(ui, selected == Some(i), glyph, &entry.name, &size_text, entry.is_dir);
                        if response.clicked() {
                            clicked = Some(i);
                        }
                        if response.double_clicked() {
                            if entry.is_dir {
                                open = Some(i);
                            } else {
                                open_window = Some(i);
                            }
                        }
                    }
                });
                list_state = (area_output.state.offset.y, area_output.inner_rect.height());
            });
        self.list_offset = list_state.0;
        self.list_height = list_state.1;

        if let Some(i) = open_window {
            // A file: open it in its own full window (stays open, has a taskbar button) and stop the preview
            // here, so a video does not play twice.
            let path = self.listing.entries[i].path.clone();
            if crate::launcher::open(path, true, true).is_ok() {
                self.child = None;
                self.pending = None;
                self.selected = Some(i);
            }
        } else if go_up {
            if let Some(dir) = parent {
                self.navigate(&ctx, dir);
            }
        } else if let Some(i) = open {
            let dir = self.listing.entries[i].path.clone();
            self.navigate(&ctx, dir);
        } else if let Some(i) = clicked {
            self.select(&ctx, i);
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().inner_margin(egui::Margin::same(6.0)))
            .show_inside(ui, |ui| match self.child.as_mut() {
                Some(pane) => {
                    pane.content.set_embedded();
                    pane.ui(ui)
                }
                None => {
                    let hint = if dir_selected {
                        "Folder: press Enter or double-click to open it"
                    } else {
                        "Nothing to preview here"
                    };
                    notice(ui, icons::FOLDER, Color32::from_gray(150), hint, None);
                }
            });
    }
}

// ---- browsing the images of a folder ----

pub struct GalleryView {
    files: Vec<PathBuf>,
    index: usize,
    current: Pane,
    /// The image being loaded after Left/Right; the old one stays on screen until it is ready.
    pending: Option<(usize, Pane)>,
    /// The picture after this one (in the direction of travel), loaded ahead of time so Left/Right is instant.
    /// One slot only, and only for small files, so it costs at most one extra picture of memory.
    prefetch: Option<(usize, Pane)>,
    forward: bool,
    /// The file manager's order, on its way: asking for it must not delay the first picture.
    order: Option<std::sync::mpsc::Receiver<Vec<PathBuf>>>,
    pager_clicks: (bool, bool),
    size: u64,
}

/// Files above this are not loaded ahead of time.
const PREFETCH_MAX_BYTES: u64 = 24 << 20;

impl GalleryView {
    fn new(ctx: &egui::Context, first: Loaded, files: Vec<PathBuf>, index: usize) -> Self {
        let size = files.get(index).and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len()).unwrap_or(0);
        let order = files.get(index).map(|current| {
            let (tx, rx) = std::sync::mpsc::channel();
            let (all, current, ctx) = (files.clone(), current.clone(), ctx.clone());
            std::thread::spawn(move || {
                let _ = tx.send(crate::folder_order::arrange(all, &current));
                ctx.request_repaint();
            });
            rx
        });
        Self {
            order,
            files,
            index,
            current: Pane::ready(Content::from_loaded(ctx, first)),
            pending: None,
            prefetch: None,
            forward: true,
            pager_clicks: (false, false),
            size,
        }
    }

    fn name(&self) -> String {
        self.files
            .get(self.index)
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Takes over the file manager's order once it is known, staying on the picture that is showing (or on the
    /// one being loaded).
    fn take_order(&mut self) {
        let Some(rx) = &self.order else { return };
        let files = match rx.try_recv() {
            Ok(files) => files,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(_) => return self.order = None,
        };
        self.order = None;
        let find = |i: usize| self.files.get(i).and_then(|p| files.iter().position(|f| f == p));
        let Some(index) = find(self.index) else { return };
        let pending = self.pending.take().and_then(|(t, pane)| Some((find(t)?, pane)));
        self.index = index;
        self.pending = pending;
        self.prefetch = None;
        self.files = files;
    }

    fn go(&mut self, ctx: &egui::Context, target: usize) {
        // Already loaded ahead of time: use it. Any other prefetched picture is dropped to free its memory.
        if let Some((t, pane)) = self.prefetch.take() {
            if t == target {
                self.pending = Some((target, pane));
                return;
            }
        }
        let path = self.files[target].clone();
        let job_ctx = ctx.clone();
        self.pending = Some((target, Pane::spawn(ctx, move || load(&path, &job_ctx))));
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let area_rect = ui.max_rect();

        self.take_order();
        if let Some((target, mut pane)) = self.pending.take() {
            pane.poll(&ctx);
            if pane.is_loading() {
                self.pending = Some((target, pane));
            } else {
                self.current = pane;
                self.index = target;
                self.size = std::fs::metadata(&self.files[target]).map(|m| m.len()).unwrap_or(0);
            }
        }

        let n = self.files.len();
        let (prev_click, next_click) = std::mem::take(&mut self.pager_clicks);
        let typing = ctx.wants_keyboard_input();
        let (left, right) =
            ctx.input(|i| (i.key_pressed(egui::Key::ArrowLeft), i.key_pressed(egui::Key::ArrowRight)));
        // Keep going from where the last key press was heading, even while an image is still loading.
        let base = self.pending.as_ref().map(|(t, _)| *t).unwrap_or(self.index);
        if !typing && (right || next_click) {
            self.forward = true;
            self.go(&ctx, (base + 1) % n);
        } else if !typing && (left || prev_click) {
            self.forward = false;
            self.go(&ctx, (base + n - 1) % n);
        }
        // Idle: load the next picture in the direction of travel in the background.
        if self.pending.is_none() && n > 1 {
            let want = if self.forward { (self.index + 1) % n } else { (self.index + n - 1) % n };
            match &mut self.prefetch {
                Some((t, pane)) if *t == want => pane.poll(&ctx),
                _ => {
                    self.prefetch = None;
                    let path = self.files[want].clone();
                    let small = std::fs::metadata(&path).map(|m| m.len() <= PREFETCH_MAX_BYTES).unwrap_or(false);
                    if small && want != self.index {
                        let job_ctx = ctx.clone();
                        self.prefetch = Some((want, Pane::spawn(&ctx, move || load(&path, &job_ctx))));
                    }
                }
            }
        }
        if self.pending.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(20));
        }

        self.current.ui(ui);

        let shown = self.pending.as_ref().map(|(t, _)| *t).unwrap_or(self.index);
        let (clicked_prev, clicked_next) = theme::floating_pager(
            &ctx,
            ui.id().with("gallery_pager"),
            area_rect,
            &format!("{} / {}", shown + 1, n),
            true,
            true,
        );
        self.pager_clicks = (clicked_prev, clicked_next);
        if clicked_prev || clicked_next {
            ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod pdf_sidebar_tests {
    use super::*;

    fn frame(ctx: &egui::Context, view: &mut PdfView, events: Vec<egui::Event>) {
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 700.0))),
            events,
            ..Default::default()
        };
        input.viewports.entry(egui::ViewportId::ROOT).or_default().native_pixels_per_point = Some(1.0);
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| view.ui(ui));
        });
    }

    #[test]
    fn sidebar_requests_only_visible_and_jumps() {
        let (req_tx, req_rx) = mpsc::channel();
        let (resp_tx, resp_rx) = mpsc::channel();
        let loaded = PdfLoaded { page_count: 500, first_aspect: 1.4, req_tx, resp_rx };
        let mut view = PdfView::new(loaded);
        let ctx = egui::Context::default();
        theme::install(&ctx, true);
        // Hidden by default: no thumbnail requests at all.
        frame(&ctx, &mut view, vec![]);
        assert!(!view.thumbs_open());
        let mut asked: Vec<Vec<u32>> = Vec::new();
        while let Ok(r) = req_rx.try_recv() {
            if let PdfReq::Thumbs(l) = r {
                asked.push(l);
            }
        }
        assert!(asked.is_empty(), "no thumbnails requested while hidden");
        // Open it.
        view.toggle_thumbs();
        frame(&ctx, &mut view, vec![]);
        frame(&ctx, &mut view, vec![]);
        let mut last = Vec::new();
        while let Ok(r) = req_rx.try_recv() {
            if let PdfReq::Thumbs(l) = r {
                last = l;
            }
        }
        println!("requested {} thumbnails of 500: {:?}", last.len(), &last[..last.len().min(12)]);
        assert!(!last.is_empty() && last.len() < 40, "lazy: only the pages near the view");
        // A thumbnail arrives and is stored.
        let img = egui::ColorImage::new([10, 14], Color32::WHITE);
        resp_tx.send(PdfMsg::Thumb(last[0], img)).unwrap();
        frame(&ctx, &mut view, vec![]);
        assert!(view.thumbs.contains_key(&last[0]));
        // Jump: set as a click would.
        view.goto_page = Some(120);
        frame(&ctx, &mut view, vec![]);
        frame(&ctx, &mut view, vec![]);
        println!("current page after jump: {}", view.current);
        assert!(view.current >= 119 && view.current <= 121);
        // Closing frees everything.
        view.toggle_thumbs();
        assert!(view.thumbs.is_empty());
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;

    fn kind(l: &Loaded) -> String {
        match l {
            Loaded::Image(i) => format!("Image {}x{}", i.size[0], i.size[1]),
            Loaded::WithSide { inner, .. } => format!("Inspector + {}", kind(inner)),
            Loaded::Gallery { first, .. } => format!("Gallery > {}", kind(first)),
            Loaded::Text { .. } => "Text".into(),
            Loaded::Db(_) => "Db".into(),
            Loaded::Failed(e) => format!("FAILED {e}"),
            Loaded::Unsupported(e) => format!("UNSUPPORTED {e}"),
            _ => "other".into(),
        }
    }

    #[test]
    fn new_formats_are_routed() {
        let ctx = egui::Context::default();
        let base = Path::new("/home/claude/samples");
        let mut bad = Vec::new();
        for (rel, want) in [
            ("gen/t.heic", "Image"), ("gen/t.avif", "Image"), ("gen/t.jxl", "Image"),
            ("synth/t.cr2", "Image"), ("synth/t.cr3", "Image"), ("synth/t.nef", "Image"), ("synth/t.arw", "Image"),
            ("synth/t.rw2", "Image"), ("synth/t.orf", "Image"), ("synth/t.dng", "Image"),
            ("XMP.xmp", "Inspector + Text"), ("synth/p.lrtemplate", "Inspector + Text"), ("synth/c.lrcat", "Inspector + Db"),
        ] {
            let p = base.join(rel);
            let got = kind(&load(&p, &ctx));
            println!("{rel:22} -> {got}");
            if !got.contains(want) {
                bad.push(rel);
            }
        }
        assert!(bad.is_empty(), "wrong routing: {bad:?}");
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn no_limit_mode_opens_oversize_psd() {
        let ctx = egui::Context::default();
        let p = Path::new("/home/claude/samples/big121mp.psd");
        crate::settings::set_no_memory_limit(false);
        let normal = format!("{}", match load(p, &ctx) { Loaded::Failed(e) => format!("FAILED {e}"), Loaded::Image(i) => format!("Image {}x{}", i.size[0], i.size[1]), Loaded::WithSide { inner, .. } => match *inner { Loaded::Image(i) => format!("Image {}x{}", i.size[0], i.size[1]), _ => "other".into() }, _ => "other".into() });
        println!("limits ON : {normal}");
        crate::settings::set_no_memory_limit(true);
        crate::limits::set_gpu_max_side(16384);
        let t = std::time::Instant::now();
        let free = match load(p, &ctx) { Loaded::Failed(e) => format!("FAILED {e}"), Loaded::Image(i) => format!("Image {}x{}", i.size[0], i.size[1]), Loaded::WithSide { inner, .. } => match *inner { Loaded::Image(i) => format!("Image {}x{}", i.size[0], i.size[1]), _ => "other".into() }, _ => "other".into() };
        println!("limits OFF: {free} in {:?}", t.elapsed());
        crate::settings::set_no_memory_limit(false);
        // Limits on: a reduced preview. Limits off: the picture at full size (up to the graphics card's texture limit).
        assert_eq!(normal, "Image 3667x3667");
        assert_eq!(free, "Image 11000x11000");
    }

    #[test]
    fn no_limit_mode_keeps_every_pixel_of_a_huge_picture() {
        let ctx = egui::Context::default();
        let p = Path::new("/home/claude/samples/big6k.png");
        if !p.exists() {
            return;
        }
        crate::settings::set_no_memory_limit(false);
        let normal = match load_image(p) { Loaded::Failed(e) => format!("FAILED {e}"), Loaded::Image(i) => format!("Image {}x{}", i.size[0], i.size[1]), _ => "other".into() };
        println!("limits ON : {normal}");
        crate::settings::set_no_memory_limit(true);
        crate::limits::set_gpu_max_side(2048); // what the test's egui context accepts
        let t = std::time::Instant::now();
        let loaded = load_image(p);
        let free = match &loaded { Loaded::ImageTiled { overview, full } => format!("Tiled overview {}x{} full {}x{}", overview.size[0], overview.size[1], full.size[0], full.size[1]), Loaded::Failed(e) => format!("FAILED {e}"), _ => "other".into() };
        println!("limits OFF: {free} in {:?}", t.elapsed());
        let content = Content::from_loaded(&ctx, loaded);
        crate::settings::set_no_memory_limit(false);
        crate::limits::set_gpu_max_side(8192);
        assert!(matches!(content, Content::Image(_)));
        assert_eq!(free, "Tiled overview 2048x1536 full 6000x4500");
    }
}
