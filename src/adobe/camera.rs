//! Photos: camera RAW (DNG, CR2, CR3, NEF, ARW, ORF, RW2 ...), HEIC / HEIF / AVIF / JPEG XL, and the Lightroom /
//! Camera Raw files (.xmp presets, .lrtemplate, .lrcat). Each shows its picture (or text / tables) with an Inspector.

use std::path::Path;

use eframe::egui;

use super::{lightroom, size_text, with_side, xmp, Side};
use crate::{
    content::{self, Loaded},
    icons, imgfmt, limits, rawimg,
};

fn color(img: image::DynamicImage) -> egui::ColorImage {
    let rgba = img.to_rgba8();
    egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw())
}

/// "2024:05:01 10:22:33" -> "2024-05-01 10:22:33"
fn exif_date(d: &str) -> String {
    let d: String = d.chars().take(19).collect();
    let mut n = 0;
    d.chars()
        .map(|c| {
            if c == ':' && n < 2 {
                n += 1;
                '-'
            } else {
                c
            }
        })
        .collect()
}

// ------------------------------------------------------------------------------------------
// Camera RAW
// ------------------------------------------------------------------------------------------

pub fn load_raw(path: &Path, ext: &str) -> Loaded {
    let raw = match rawimg::load(path) {
        Ok(r) => r,
        Err(e) => return Loaded::Failed(e),
    };
    let info = &raw.info;
    let mut side = Side::default();
    side.heading(if ext == "dng" { "Adobe DNG" } else { "Camera RAW" });
    let camera = [info.make.trim(), info.model.trim()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ");
    if !camera.is_empty() {
        side.kv("Camera", camera);
    } else if !info.camera_label.is_empty() {
        side.kv("Camera", info.camera_label.clone());
    }
    side.kv("Lens", info.lens.clone());
    side.kv("Taken", exif_date(&info.date));
    if let Some(iso) = info.iso {
        side.kv("ISO", iso.to_string());
    }
    if let Some(e) = &info.exposure {
        side.kv("Shutter", e.clone());
    }
    if let Some(a) = info.aperture {
        side.kv("Aperture", format!("f/{a:.1}"));
    }
    if let Some(f) = info.focal {
        side.kv("Focal length", format!("{f:.0} mm"));
    }
    if let Some((w, h)) = info.raw_size {
        side.kv("Sensor image", format!("{w} × {h} px ({:.1} MP)", (w as f64 * h as f64) / 1e6));
    }
    side.kv("Preview shown", format!("{} × {} px (the JPEG stored in the file)", info.preview_size.0, info.preview_size.1));
    if !info.other_previews.is_empty() {
        let list: Vec<String> = info.other_previews.iter().map(|(w, h)| format!("{w}×{h}")).collect();
        side.kv("Other previews", list.join(", "));
    }
    if let Some(v) = info.dng_version {
        side.kv("DNG version", format!("{}.{}.{}.{}", v[0], v[1], v[2], v[3]));
    }
    side.kv("Software", info.software.clone());
    side.kv("File size", size_text(info.file_len));
    // Camera Raw / Lightroom develop settings and ratings stored in the file's XMP.
    if let Some(bytes) = &info.xmp {
        let crs = lightroom::parse_xmp(bytes);
        if let Some(t) = &crs.creator_tool {
            side.kv("Edited with", xmp::short_tool(t));
        }
        if let Some(r) = &crs.rating {
            side.kv("Rating", format!("{r} / 5"));
        }
        if crs.has_develop {
            side.heading("Camera Raw settings");
            lightroom::crs_rows(&mut side, &crs, false);
        }
        if !crs.keywords.is_empty() {
            side.heading(format!("Keywords ({})", crs.keywords.len()));
            for k in crs.keywords.iter().take(200) {
                side.item(icons::FILE_TEXT, k.clone());
            }
        }
    }
    side.item(icons::EYE, "The picture is the preview JPEG stored by the camera; the sensor data is not developed here.");
    with_side(Loaded::Image(color(raw.image)), side)
}

// ------------------------------------------------------------------------------------------
// HEIC / HEIF / AVIF / JPEG XL
// ------------------------------------------------------------------------------------------

pub fn load_modern(path: &Path, ext: &str) -> Loaded {
    let d = match imgfmt::load(path, ext) {
        Ok(d) => d,
        Err(e) => return Loaded::Failed(e),
    };
    let mut side = Side::default();
    side.heading(d.kind);
    side.kv("Size", format!("{} × {} px ({:.1} MP)", d.full.0, d.full.1, (d.full.0 as f64 * d.full.1 as f64) / 1e6));
    if d.image.width() != d.full.0 || d.image.height() != d.full.1 {
        side.kv("Shown at", format!("{} × {} px", d.image.width(), d.image.height()));
    }
    side.kv("Bit depth", format!("{}-bit", d.bit_depth));
    side.kv("Transparency", if d.has_alpha { "yes" } else { "no" });
    side.kv("File size", size_text(std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)));
    if let Some(x) = &d.xmp {
        let crs = lightroom::parse_xmp(x);
        if let Some(t) = &crs.creator_tool {
            side.kv("Created with", xmp::short_tool(t));
        }
        if crs.has_develop {
            side.heading("Camera Raw settings");
            lightroom::crs_rows(&mut side, &crs, false);
        }
    }
    with_side(Loaded::Image(color(d.image)), side)
}

// ------------------------------------------------------------------------------------------
// Lightroom / Camera Raw files
// ------------------------------------------------------------------------------------------

fn read_capped(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path).ok()?.take(limits::bytes(32 << 20)).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// `.xmp`: a Camera Raw preset / develop settings (with an Inspector listing them) or a plain sidecar.
pub fn load_xmp(path: &Path) -> Option<Loaded> {
    let bytes = read_capped(path)?;
    let side = lightroom::xmp_side(&bytes)?;
    Some(with_side(content::load_text(path), side))
}

/// `.lrtemplate`: a Lightroom Classic preset.
pub fn load_lrtemplate(path: &Path) -> Option<Loaded> {
    let bytes = read_capped(path)?;
    let side = lightroom::lrtemplate_side(&bytes)?;
    Some(with_side(content::load_text(path), side))
}

/// `.lrcat`: a Lightroom Classic catalog; the SQLite browser plus a summary.
pub fn load_lrcat(path: &Path) -> Option<Loaded> {
    if !crate::db::is_sqlite(path) {
        return None;
    }
    let database = match crate::db::Database::open(path) {
        Ok(d) => d,
        Err(e) => return Some(Loaded::Failed(e)),
    };
    let side = lightroom::catalog_side(&database);
    Some(with_side(Loaded::Db(database), side))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn describe(l: &Loaded) -> String {
        match l {
            Loaded::Image(i) => format!("Image {}x{}", i.size[0], i.size[1]),
            Loaded::WithSide { inner, side } => format!("Side[{} rows, open={}] + {}", side.rows.len(), side.open, describe(inner)),
            Loaded::Text { lines, .. } => format!("Text {} lines", lines.len()),
            Loaded::Db(d) => format!("Db {} tables", d.tables.len()),
            Loaded::Failed(e) => format!("FAILED: {e}"),
            Loaded::Unsupported(e) => format!("UNSUPPORTED: {e}"),
            _ => "other".into(),
        }
    }

    #[test]
    fn loaders_on_samples() {
        let base = std::path::Path::new("/home/claude/samples");
        for (rel, kind) in [
            ("gen/t.heic", "m"), ("gen/t.avif", "m"), ("gen/ta.avif", "m"), ("gen/t.jxl", "m"), ("gen/big.heic", "m"), ("gen/big.avif", "m"),
            ("synth/t.cr2", "r"), ("synth/t.nef", "r"), ("synth/t.arw", "r"), ("synth/t.rw2", "r"), ("synth/t.orf", "r"), ("synth/t.cr3", "r"), ("synth/t.dng", "r"), ("DNG.dng", "r"),
        ] {
            let p = base.join(rel);
            let ext = p.extension().unwrap().to_str().unwrap().to_string();
            let t = std::time::Instant::now();
            let l = if kind == "m" { load_modern(&p, &ext) } else { load_raw(&p, &ext) };
            println!("{rel}: {} ({:?})", describe(&l), t.elapsed());
        }
        for (rel, f) in [("XMP.xmp", load_xmp as fn(&Path) -> Option<Loaded>), ("synth/p.lrtemplate", load_lrtemplate), ("synth/c.lrcat", load_lrcat)] {
            let p = base.join(rel);
            if p.exists() {
                let l = f(&p);
                println!("{rel}: {}", l.as_ref().map(|l| describe(l)).unwrap_or("None".into()));
                if let Some(Loaded::WithSide { side, .. }) = &l {
                    for r in &side.rows {
                        match r {
                            super::super::SideRow::Heading(h) => println!("  # {h}"),
                            super::super::SideRow::Kv(k, v) => println!("    {k}: {v}"),
                            super::super::SideRow::Item(_, t) => println!("    - {t}"),
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}
