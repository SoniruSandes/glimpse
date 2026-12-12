//! Modern picture formats, all pure Rust (no libheif / dav1d / libjxl, nothing to ship next to the exe):
//!   * HEIC / HEIF / HIF and AVIF through `heifer` (HEVC and AV1 decoders written in safe Rust);
//!   * JPEG XL through `jxl-oxide`.
//!
//! Memory: HEIC / AVIF are streamed from disk and decoded **straight to the preview size** (grid tiles are written
//! into the reduced picture, so a 200 MP phone photo never needs its full canvas). JPEG XL has no such mode, so it
//! is refused above a pixel budget unless "No memory limit" is on.

use std::{fs::File, io::BufReader, path::Path};

use image::{DynamicImage, RgbaImage};

use crate::limits;

pub const EXTS: &[&str] = &["heic", "heif", "hif", "avif", "avifs", "jxl"];

/// The biggest picture (in pixels) that is decoded in full in the normal mode.
const MAX_PIXELS: u64 = 120_000_000;
const MAX_JXL_BYTES: u64 = 256 << 20;

pub fn is_modern(ext: &str) -> bool {
    EXTS.contains(&ext)
}

/// A decoded picture and a few facts about the file (for the status bar / Inspector).
pub struct Decoded {
    pub image: DynamicImage,
    /// Size of the picture in the file (before any reduction).
    pub full: (u32, u32),
    pub bit_depth: u8,
    pub has_alpha: bool,
    pub kind: &'static str,
    #[allow(dead_code)]
    pub exif: Option<Vec<u8>>,
    pub xmp: Option<Vec<u8>>,
}

pub fn load(path: &Path, ext: &str) -> Result<Decoded, String> {
    if ext == "jxl" {
        load_jxl(path)
    } else {
        load_heif(path, ext)
    }
}

fn open(path: &Path) -> Result<BufReader<File>, String> {
    File::open(path).map(|f| BufReader::with_capacity(256 * 1024, f)).map_err(|e| e.to_string())
}

fn too_large(w: u64, h: u64) -> String {
    format!(
        "This picture is {w} × {h} px ({:.0} MP): too large to preview with the memory safeguards on. \
         Turn on \"No memory limit\" in the tray menu to open it.",
        (w * h) as f64 / 1e6
    )
}

fn load_heif(path: &Path, ext: &str) -> Result<Decoded, String> {
    let info = heifer::read_info_reader(open(path)?).map_err(|e| format!("Can't read this {}: {e}", ext.to_uppercase()))?;
    let (fw, fh) = (info.width, info.height);
    if !limits::pixels_ok(fw as u64, fh as u64, MAX_PIXELS * 2) {
        return Err(too_large(fw as u64, fh as u64));
    }
    let side = limits::side(crate::content::MAX_IMAGE_SIDE);
    let decode = heifer::Options::new().with_max_pixels(limits::pixels(MAX_PIXELS * 2));
    let options = heifer::PreviewOptions::new(side, side)
        .with_decode_options(decode)
        .with_max_canvas_pixels(limits::pixels(MAX_PIXELS * 2));
    let out = heifer::decode_reader_preview_rgba8(open(path)?, &options).map_err(|e| format!("Can't decode this picture: {e}"))?;
    let (w, h) = (out.width, out.height);
    let rgba = RgbaImage::from_raw(w, h, out.data).ok_or("Unexpected pixel data")?;
    let meta = heifer::read_metadata_reader(open(path)?).ok();
    Ok(Decoded {
        image: DynamicImage::ImageRgba8(rgba),
        full: (fw, fh),
        bit_depth: info.bit_depth,
        has_alpha: info.has_alpha,
        kind: match info.kind {
            heifer::FileKind::Avif => "AVIF",
            heifer::FileKind::Heic => "HEIC",
            heifer::FileKind::Sequence => "HEIF sequence",
            _ => "HEIF",
        },
        exif: meta.as_ref().and_then(|m| m.exif.clone()),
        xmp: meta.and_then(|m| m.xmp),
    })
}

fn load_jxl(path: &Path) -> Result<Decoded, String> {
    use jxl_oxide::{AllocTracker, EnumColourEncoding, JxlImage, RenderingIntent};

    let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if len > limits::bytes(MAX_JXL_BYTES) {
        return Err("This JPEG XL file is too large to preview with the memory safeguards on.".into());
    }
    // jxl-oxide counts every buffer it allocates and stops at this budget (about 12 bytes per pixel is needed).
    let budget = if limits::unlimited() { usize::MAX } else { 3 << 30 };
    let mut image = JxlImage::builder()
        .alloc_tracker(AllocTracker::with_limit(budget))
        .read(open(path)?)
        .map_err(|e| format!("Can't read this JPEG XL file: {e}"))?;
    let (w, h) = (image.width(), image.height());
    if !limits::pixels_ok(w as u64, h as u64, MAX_PIXELS) {
        return Err(too_large(w as u64, h as u64));
    }
    image.request_color_encoding(EnumColourEncoding::srgb(RenderingIntent::Relative));
    let render = image.render_frame(0).map_err(|e| format!("Can't decode this JPEG XL file: {e}"))?;
    let mut stream = render.stream();
    let (sw, sh, channels) = (stream.width(), stream.height(), stream.channels() as usize);
    let mut samples = vec![0u8; sw as usize * sh as usize * channels];
    stream.write_to_buffer::<u8>(&mut samples);
    drop(render);
    let dynamic = match channels {
        1 => DynamicImage::ImageLuma8(image::GrayImage::from_raw(sw, sh, samples).ok_or("Unexpected pixel data")?),
        2 => DynamicImage::ImageLumaA8(image::GrayAlphaImage::from_raw(sw, sh, samples).ok_or("Unexpected pixel data")?),
        3 => DynamicImage::ImageRgb8(image::RgbImage::from_raw(sw, sh, samples).ok_or("Unexpected pixel data")?),
        _ => DynamicImage::ImageRgba8(RgbaImage::from_raw(sw, sh, samples).ok_or("Unexpected pixel data")?),
    };
    Ok(Decoded {
        image: limits::fit(dynamic, crate::content::MAX_IMAGE_SIDE),
        full: (sw, sh),
        bit_depth: 8,
        has_alpha: channels == 2 || channels == 4,
        kind: "JPEG XL",
        exif: None,
        xmp: None,
    })
}
