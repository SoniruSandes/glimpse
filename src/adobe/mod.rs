//! Adobe formats: Photoshop (.psd .psb .psdt), Illustrator (.ai .ait .eps), InDesign (.indd .indt),
//! Premiere Pro (.prproj), After Effects (.aep, in `aep.rs`) and the zip-based packages (.mogrt .aegraphic .xd .idml).
//!
//! The parsers (`xmp`, `psd`, `prproj`, `ai`) know nothing about the UI. This file turns what they find into
//! what the preview shows: a picture plus a **side panel** (layers, text, fonts, swatches, document info; `L`
//! toggles it) for Photoshop, Illustrator and InDesign, and a timeline view that can *play* a Premiere sequence.

pub mod ai;
mod camera;
mod export;
mod layers;
pub mod lightroom;
pub mod prproj;
pub mod photoshop;
mod view;
pub mod xmp;

use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
};

use eframe::egui;

use crate::{
    content::{self, Loaded},
    icons,
};

pub use view::{PrprojView, SideView};

/// Longest side of a decoded picture (same limit as the other image previews).
const MAX_SIDE: u32 = 4096;

// ------------------------------------------------------------------------------------------
// What the side panel shows
// ------------------------------------------------------------------------------------------

pub enum SideRow {
    Heading(String),
    Kv(String, String),
    Layer { idx: usize, depth: u16, icon: &'static str, name: String, detail: String, visible: bool, tip: String },
    Swatch(String, [u8; 3]),
    Item(&'static str, String),
}

#[derive(Default)]
pub struct Side {
    pub rows: Vec<SideRow>,
    /// Extra status-bar items: (icon, text).
    pub chips: Vec<(&'static str, String)>,
    /// A Photoshop document whose layers can be switched on / off: (file, the layers' stored visibility).
    pub psd: Option<(std::path::PathBuf, Vec<bool>)>,
    /// Show the Inspector from the start (presets and catalogs, where the panel is the point of the file).
    pub open: bool,
}

impl Side {
    fn kv(&mut self, key: &str, value: impl Into<String>) {
        let value = value.into();
        if !value.trim().is_empty() {
            self.rows.push(SideRow::Kv(key.to_string(), value));
        }
    }

    fn heading(&mut self, text: impl Into<String>) {
        self.rows.push(SideRow::Heading(text.into()));
    }

    fn item(&mut self, icon: &'static str, text: impl Into<String>) {
        self.rows.push(SideRow::Item(icon, text.into()));
    }
}

pub(crate) fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// "2024-05-01T10:22:33+02:00" -> "2024-05-01 10:22"
fn date_text(d: &str) -> String {
    let d = d.replace('T', " ");
    d.chars().take(16).collect()
}

fn xmp_document_rows(side: &mut Side, x: &xmp::Xmp) {
    if let Some(t) = &x.creator_tool {
        side.kv("Created with", xmp::short_tool(t));
    }
    if let Some(t) = &x.title {
        side.kv("Title", t.clone());
    }
    if let Some(a) = &x.author {
        side.kv("Author", a.clone());
    }
    if let Some(d) = &x.create_date {
        side.kv("Created", date_text(d));
    }
    if let Some(d) = &x.modify_date {
        side.kv("Modified", date_text(d));
    }
    if x.history_count > 0 {
        let last = x.last_agent.as_deref().map(|a| format!(" (last: {})", xmp::short_tool(a))).unwrap_or_default();
        side.kv("Saved", format!("{} times{last}", x.history_count));
    }
}

fn xmp_resource_rows(side: &mut Side, x: &xmp::Xmp, fonts: &[String]) {
    if !x.swatches.is_empty() {
        side.heading(format!("Colors ({})", x.swatches.len()));
        for s in x.swatches.iter().take(120) {
            side.rows.push(SideRow::Swatch(s.name.clone(), s.rgb));
        }
    }
    let fonts: Vec<&String> = if fonts.is_empty() { x.fonts.iter().collect() } else { fonts.iter().collect() };
    if !fonts.is_empty() {
        side.heading(format!("Fonts ({})", fonts.len()));
        for f in fonts.iter().take(200) {
            side.item(icons::FILE_TEXT, (*f).clone());
        }
    }
    if !x.plates.is_empty() {
        side.heading("Plates / spot colors");
        for p in x.plates.iter().take(60) {
            side.item(icons::STACK, p.clone());
        }
    }
}

// ------------------------------------------------------------------------------------------
// Entry point
// ------------------------------------------------------------------------------------------

/// `None`: not an Adobe format handled here (or this file should fall back to the app's generic handling).
pub fn load(path: &Path, ext: &str, ctx: &egui::Context) -> Option<Loaded> {
    match ext {
        "psd" | "psb" | "psdt" => load_psd(path, ext),
        "ai" | "ait" => Some(load_ai(path, ctx)),
        "eps" | "epsf" | "epsi" => load_eps(path),
        "indd" | "indt" => Some(load_indesign(path)),
        "prproj" => Some(match prproj::load(path) {
            Ok(p) => Loaded::Prproj(Box::new(p)),
            Err(e) => Loaded::Failed(e),
        }),
        "mogrt" | "aegraphic" | "xd" | "idml" => load_package(path),
        "fig" => load_figma(path),
        // Photos and the Lightroom / Camera Raw files (camera.rs).
        e if crate::rawimg::is_raw(e) => Some(camera::load_raw(path, e)),
        e if crate::imgfmt::is_modern(e) => Some(camera::load_modern(path, e)),
        "xmp" => camera::load_xmp(path),
        "lrtemplate" => camera::load_lrtemplate(path),
        "lrcat" => camera::load_lrcat(path),
        _ => None,
    }
}

fn color_image(img: image::DynamicImage) -> egui::ColorImage {
    let img = crate::limits::fit(img, MAX_SIDE);
    let rgba = img.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())
}

fn decode(bytes: &[u8]) -> Option<egui::ColorImage> {
    image::load_from_memory(bytes).ok().map(color_image)
}

fn with_side(inner: Loaded, side: Side) -> Loaded {
    Loaded::WithSide { inner: Box::new(inner), side: Box::new(side) }
}

// ------------------------------------------------------------------------------------------
// Photoshop
// ------------------------------------------------------------------------------------------

fn load_psd(path: &Path, ext: &str) -> Option<Loaded> {
    let file = File::open(path).ok()?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut r = BufReader::with_capacity(256 * 1024, file);
    let info = match photoshop::parse(&mut r) {
        Ok(i) => i,
        // A plain PSD the generic reader may still manage; a PSB has no other reader.
        Err(e) => return if ext == "psb" { Some(Loaded::Failed(e)) } else { None },
    };
    let xmp = info.xmp.as_deref().map(xmp::parse);

    // 1. The flattened picture stored in the file, decoded straight to a reduced size.
    let mut inner: Option<Loaded> = None;
    let mut solid: Option<egui::ColorImage> = None;
    let mut problem: Option<String> = None;
    match photoshop::decode_composite(&mut r, &info, crate::limits::side(MAX_SIDE)) {
        Ok(c) => {
            let image = egui::ColorImage::from_rgba_unmultiplied([c.width as usize, c.height as usize], &c.rgba);
            // One flat colour with layers behind it = saved without "Maximize Compatibility".
            if c.uniform && info.layers.len() > 1 {
                solid = Some(image);
            } else {
                inner = Some(Loaded::Image(image));
            }
        }
        Err(e) => problem = Some(e),
    }
    drop(r);
    // 2. Blank composite: flatten the layers with the generic reader (PSD only, size permitting).
    if inner.is_none() && !info.big {
        let legacy = content::load_psd(path);
        if matches!(legacy, Loaded::Image(_)) {
            inner = Some(legacy);
        }
    }
    // 3. The thumbnail Photoshop keeps in the file.
    if inner.is_none() {
        let thumb = info
            .thumbnail
            .as_deref()
            .and_then(decode)
            .or_else(|| xmp.as_ref().and_then(|x| x.thumbnail.as_ref()).and_then(|(j, _, _)| decode(j)));
        if let Some(t) = thumb {
            inner = Some(Loaded::Image(t));
            problem = Some("Saved without \"Maximize Compatibility\": showing the small preview stored in the file".into());
        }
    }
    let inner = inner
        .or_else(|| solid.map(Loaded::Image))
        .unwrap_or_else(|| Loaded::Failed(problem.clone().unwrap_or_else(|| "No picture could be read from this file".into())));

    let mut side = Side::default();
    side.heading("Document");
    side.kv("Size", format!("{} × {} px", info.width, info.height));
    let mode = info.mode.map(|m| m.label()).unwrap_or("?");
    side.kv("Mode", format!("{mode} · {}-bit", info.depth));
    if let Some(dpi) = info.dpi.filter(|d| *d > 0.0) {
        side.kv("Resolution", format!("{dpi:.0} ppi"));
        side.kv(
            "Print size",
            format!("{:.1} × {:.1} cm", info.width as f32 / dpi * 2.54, info.height as f32 / dpi * 2.54),
        );
    }
    if let Some(p) = &info.icc_name {
        side.kv("Profile", p.clone());
    }
    side.kv("Format", if info.big { "Photoshop Large Document (PSB)" } else { "Photoshop document" });
    side.kv("File size", size_text(file_len));
    if let Some(x) = &xmp {
        xmp_document_rows(&mut side, x);
    }
    if let Some(p) = &problem {
        side.item(icons::WARNING, p.clone());
    }

    if !info.layers.is_empty() {
        side.heading(format!("Layers ({})", info.layers.len()));
        for (idx, l) in info.layers.iter().enumerate() {
            use photoshop::LayerKind::*;
            let icon = match l.kind {
                Group => icons::FOLDER_SIMPLE,
                Text => icons::FILE_TEXT,
                Pixel => icons::IMAGE,
                Shape | Fill => icons::SQUARE,
                SmartObject => icons::CUBE,
                Adjustment => icons::STACK,
                Artboard => icons::FILES,
            };
            let mut detail: Vec<String> = Vec::new();
            if let Some(a) = l.adjustment {
                detail.push(a.to_string());
            } else if l.kind == SmartObject {
                detail.push("Smart object".into());
            }
            if l.blend != "Normal" && l.blend != "Pass Through" {
                detail.push(l.blend.to_string());
            }
            if l.opacity < 255 {
                detail.push(format!("{}%", (l.opacity as f32 / 255.0 * 100.0).round()));
            }
            if l.clipping {
                detail.push("clipped".into());
            }
            if l.has_effects {
                detail.push("fx".into());
            }
            let mut tip = l.name.clone();
            if let Some(t) = &l.text {
                tip.push_str(&format!("\n\n{t}"));
            }
            if l.rect[2] > l.rect[0] && l.rect[3] > l.rect[1] {
                tip.push_str(&format!("\n{} × {} px", l.rect[3] - l.rect[1], l.rect[2] - l.rect[0]));
            }
            side.rows.push(SideRow::Layer { idx, depth: l.depth, icon, name: l.name.clone(), detail: detail.join(" · "), visible: l.visible, tip });
        }
        if info.layers.iter().any(|l| l.has_effects || l.adjustment.is_some()) {
            side.item(icons::EYE, "Click an eye to show / hide a layer. Effects and adjustment layers are not re-rendered.");
        }
        if info.layer_count_declared > info.layers.len() + 1 && info.layers.len() >= photoshop::MAX_LAYERS {
            side.item(icons::WARNING, format!("{} layers in all; the list stops at {}", info.layer_count_declared, photoshop::MAX_LAYERS));
        }
    }
    if let Some(e) = &info.layers_error {
        side.item(icons::WARNING, format!("Layer list incomplete: {e}"));
    }

    let texts: Vec<(String, String)> = {
        let from_layers: Vec<(String, String)> =
            info.layers.iter().filter_map(|l| l.text.as_ref().map(|t| (l.name.clone(), t.clone()))).collect();
        if from_layers.is_empty() {
            xmp.as_ref().map(|x| x.text_layers.clone()).unwrap_or_default()
        } else {
            from_layers
        }
    };
    if !texts.is_empty() {
        side.heading(format!("Text ({})", texts.len()));
        for (name, text) in texts.iter().take(300) {
            side.kv(name, text.replace('\n', " ⏎ "));
        }
    }
    if let Some(x) = &xmp {
        let mut x2 = x.clone();
        x2.swatches.clear();
        xmp_resource_rows(&mut side, &x2, &info.fonts);
    } else if !info.fonts.is_empty() {
        side.heading(format!("Fonts ({})", info.fonts.len()));
        for f in &info.fonts {
            side.item(icons::FILE_TEXT, f.clone());
        }
    }
    if !info.linked.is_empty() {
        side.heading(format!("Linked smart objects ({})", info.linked.len()));
        for l in info.linked.iter().take(200) {
            let kind = if l.external { "linked file" } else { "embedded" };
            let size = if l.size > 0 { format!(", {}", size_text(l.size)) } else { String::new() };
            side.item(icons::LINK_SIMPLE, format!("{}  ({kind}{size})", l.name));
        }
    }

    if info.layers.iter().any(|l| l.kind != photoshop::LayerKind::Adjustment) && !matches!(info.mode, Some(photoshop::ColorMode::Bitmap)) {
        side.psd = Some((path.to_path_buf(), info.layers.iter().map(|l| l.visible).collect()));
    }
    side.chips.push((icons::IMAGE, format!("{mode} {}-bit", info.depth)));
    if !info.layers.is_empty() {
        side.chips.push((icons::STACK, format!("{} layers", info.layers.len())));
    }
    if info.big {
        side.chips.push((icons::FILE, "PSB".to_string()));
    }
    Some(with_side(inner, side))
}

// ------------------------------------------------------------------------------------------
// Illustrator / EPS / InDesign
// ------------------------------------------------------------------------------------------

fn ai_side(x: Option<&xmp::Xmp>, file_len: u64, kind: &str) -> Side {
    let mut side = Side::default();
    side.heading("Document");
    side.kv("Format", kind);
    if let Some(x) = x {
        if let Some(s) = &x.page_size {
            side.kv("Size", s.clone());
        }
        if let Some(n) = x.page_count {
            side.kv(if kind.contains("InDesign") { "Pages" } else { "Artboards" }, n.to_string());
        }
        if let Some(m) = &x.color_mode {
            side.kv("Color mode", m.clone());
        }
        if let Some(p) = &x.icc_profile {
            side.kv("Profile", p.clone());
        }
        xmp_document_rows(&mut side, x);
    }
    side.kv("File size", size_text(file_len));
    if let Some(x) = x {
        xmp_resource_rows(&mut side, x, &[]);
        if let Some(m) = &x.color_mode {
            side.chips.push((icons::IMAGE, m.clone()));
        }
        if let Some(n) = x.page_count.filter(|n| *n > 1) {
            side.chips.push((icons::FILES, format!("{n} artboards")));
        }
    }
    side
}

fn load_ai(path: &Path, ctx: &egui::Context) -> Loaded {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let xmp = xmp::packet_in_file(path).map(|p| xmp::parse(&p));
    let mut head = [0u8; 1024];
    let n = File::open(path).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
    let has_pdf = head[..n].windows(5).any(|w| w == b"%PDF-");

    if has_pdf {
        // Illustrator saved with "Create PDF Compatible File": the app's PDF viewer shows it.
        let loaded = content::load_pdf(path, ctx, None);
        return match loaded {
            Loaded::Pdf(_) => with_side(loaded, ai_side(xmp.as_ref(), len, "Illustrator document")),
            other => other,
        };
    }
    // Not PDF-compatible: the embedded thumbnail is what is left to show.
    let thumb = xmp.as_ref().and_then(|x| x.thumbnail.as_ref()).and_then(|(j, _, _)| decode(j));
    match thumb {
        Some(img) => {
            let mut side = ai_side(xmp.as_ref(), len, "Illustrator document");
            side.item(icons::WARNING, "Saved without \"Create PDF Compatible File\": showing the small embedded thumbnail");
            with_side(Loaded::Image(img), side)
        }
        None => Loaded::Unsupported(
            "This Illustrator file has no PDF-compatible preview (it was saved without \"Create PDF Compatible File\").".into(),
        ),
    }
}

fn load_eps(path: &Path) -> Option<Loaded> {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    // The binary header is in the first 30 bytes, but the TIFF it points to can be at the end: read the file
    // if it is a sensible size.
    let mut head = [0u8; 4];
    File::open(path).ok()?.read_exact(&mut head).ok()?;
    let mut img = None;
    if head == [0xC5, 0xD0, 0xD3, 0xC6] && len < 256 << 20 {
        let data = std::fs::read(path).ok()?;
        img = ai::dos_eps_tiff(&data).and_then(decode);
    }
    let xmp = xmp::packet_in_file(path).map(|p| xmp::parse(&p));
    if img.is_none() {
        img = xmp.as_ref().and_then(|x| x.thumbnail.as_ref()).and_then(|(j, _, _)| decode(j));
    }
    let img = img?;
    let mut side = ai_side(xmp.as_ref(), len, "Encapsulated PostScript");
    side.item(icons::WARNING, "Showing the preview stored in the file (the PostScript itself isn't rendered)");
    Some(with_side(Loaded::Image(img), side))
}

fn load_indesign(path: &Path) -> Loaded {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let xmp = xmp::packet_in_file(path).map(|p| xmp::parse(&p));
    let thumb = xmp.as_ref().and_then(|x| x.thumbnail.as_ref()).and_then(|(j, _, _)| decode(j));
    let side = ai_side(xmp.as_ref(), len, "InDesign document");
    match thumb {
        Some(img) => with_side(Loaded::Image(img), side),
        None => with_side(Loaded::Unsupported("This InDesign file has no embedded preview.".into()), side),
    }
}

// ------------------------------------------------------------------------------------------
// Zip-based packages: Motion Graphics Templates, Adobe XD, InDesign Markup
// ------------------------------------------------------------------------------------------

fn load_package(path: &Path) -> Option<Loaded> {
    let file = File::open(path).ok()?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut zip = zip::ZipArchive::new(BufReader::new(file)).ok()?;

    let mut names: Vec<(String, u64)> = Vec::new();
    let mut best: Option<(usize, u8, u64)> = None;
    for i in 0..zip.len().min(20_000) {
        let Ok(entry) = zip.by_index(i) else { continue };
        let name = entry.name().to_string();
        let lower = name.to_lowercase();
        let is_img = lower.ends_with(".png") || lower.ends_with(".jpg") || lower.ends_with(".jpeg");
        if is_img && entry.size() < 24 << 20 {
            // Preview-like names win; among those, the biggest picture.
            let rank = if lower.contains("preview") {
                3
            } else if lower.contains("thumb") {
                2
            } else {
                0
            };
            if rank > 0 && best.map_or(true, |(_, r, s)| (rank, entry.size()) > (r, s)) {
                best = Some((i, rank, entry.size()));
            }
        }
        names.push((name, entry.size()));
    }
    let (index, _, _) = best?;
    let mut bytes = Vec::new();
    zip.by_index(index).ok()?.read_to_end(&mut bytes).ok()?;
    let img = decode(&bytes)?;

    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let kind = match ext.as_str() {
        "mogrt" => "Motion Graphics Template",
        "aegraphic" => "After Effects graphic template",
        "xd" => "Adobe XD document",
        _ => "InDesign Markup",
    };
    let mut side = Side::default();
    side.heading("Document");
    side.kv("Format", kind);
    side.kv("File size", size_text(len));
    side.kv("Files inside", names.len().to_string());
    side.heading("Contents");
    for (name, size) in names.iter().take(150) {
        side.item(icons::FILE, format!("{name}  ({})", size_text(*size)));
    }
    Some(with_side(Loaded::Image(img), side))
}

// ------------------------------------------------------------------------------------------
// Figma (.fig)
// ------------------------------------------------------------------------------------------

/// `"key":"value"` out of Figma's meta.json (a flat lookup, enough for the few fields shown).
fn json_str(text: &str, key: &str) -> Option<String> {
    let at = text.find(&format!("\"{key}\""))? + key.len() + 2;
    let rest = text[at..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push(' '),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    out.push(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32).unwrap_or('?'));
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

/// `"key":123.4` after the first `"section"` (or anywhere when `section` is empty).
fn json_num(text: &str, section: &str, key: &str) -> Option<f64> {
    let start = if section.is_empty() { 0 } else { text.find(&format!("\"{section}\""))? };
    let text = &text[start..];
    let at = text.find(&format!("\"{key}\""))? + key.len() + 2;
    let rest = text[at..].trim_start().strip_prefix(':')?.trim_start();
    let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e' || c == 'E' || c == '+')).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// A Figma file is a zip with the thumbnail Figma saved (thumbnail.png), meta.json, the pictures used in the design
/// (images/) and canvas.fig (the design itself, in Figma's own binary format: not read here).
fn load_figma(path: &Path) -> Option<Loaded> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic).ok()?;
    if &magic == b"fig-kiwi" {
        return Some(Loaded::Unsupported(
            "This Figma file is in Figma's plain single-file format, which has no preview picture. Open it in Figma and export a PNG, or save a local copy again.".into(),
        ));
    }
    if &magic[..2] != b"PK" {
        return None; // not a Figma file (e.g. a MATLAB .fig): carry on with the generic readers
    }
    let mut zip = zip::ZipArchive::new(BufReader::new(File::open(path).ok()?)).ok()?;
    let mut thumb = Vec::new();
    zip.by_name("thumbnail.png").ok()?.take(64 << 20).read_to_end(&mut thumb).ok()?;
    let img = decode(&thumb)?;
    let mut meta = String::new();
    if let Ok(e) = zip.by_name("meta.json") {
        let _ = e.take(2 << 20).read_to_string(&mut meta);
    }
    let mut images: Vec<(String, u64)> = Vec::new();
    let mut canvas = 0u64;
    for i in 0..zip.len().min(50_000) {
        let Ok(e) = zip.by_index(i) else { continue };
        if e.name().starts_with("images/") && !e.is_dir() {
            images.push((e.name().trim_start_matches("images/").to_string(), e.size()));
        } else if e.name() == "canvas.fig" {
            canvas = e.size();
        }
    }

    let mut side = Side::default();
    side.heading("Document");
    side.kv("Format", "Figma design file");
    side.kv("Name", json_str(&meta, "file_name").unwrap_or_default());
    side.kv("Exported", json_str(&meta, "exported_at").map(|d| date_text(&d)).unwrap_or_default());
    side.kv("File size", size_text(len));
    if let (Some(w), Some(h)) = (json_num(&meta, "render_coordinates", "width"), json_num(&meta, "render_coordinates", "height")) {
        side.kv("Design area", format!("{} × {} px", w.round() as i64, h.round() as i64));
    }
    side.kv("Preview", format!("{} × {} px (the picture Figma saved with the file)", img.size[0], img.size[1]));
    if canvas > 0 {
        side.kv("Design data", size_text(canvas));
    }
    side.kv("Note", "Pages, frames and layers are not read; this is Figma's saved preview.");
    if !images.is_empty() {
        side.heading(format!("Images in the design ({})", images.len()));
        for (name, size) in images.iter().take(150) {
            side.item(icons::IMAGE, format!("{name}  ({})", size_text(*size)));
        }
    }
    Some(with_side(Loaded::Image(img), side))
}
