//! One place for every size / pixel / memory cap, and for the "No memory limit" switch.
//!
//! Each preview used to check `settings::no_memory_limit()` by itself, and several (the Photoshop reader, the
//! layer budget, picture side caps, spreadsheet row caps) never did, so the switch only worked for some files.
//! Now a cap is always asked through `bytes` / `count` / `side`: they return the normal cap, or the largest value
//! that is still safe when the switch is on.
//!
//! One cap can never be lifted: the graphics card's maximum texture size. A picture larger than that is
//! reduced to it (this is what `side` returns in no-limit mode); a bigger texture would crash the renderer.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::settings;

/// Largest texture side the GPU accepts. Set by the window on its first frame; 8192 until then (safe everywhere).
static GPU_MAX_SIDE: AtomicU32 = AtomicU32::new(8192);

pub fn set_gpu_max_side(side: u32) {
    if side >= 1024 {
        GPU_MAX_SIDE.store(side, Ordering::Relaxed);
    }
}

pub fn gpu_max_side() -> u32 {
    GPU_MAX_SIDE.load(Ordering::Relaxed)
}

/// "No memory limit" mode is on.
pub fn unlimited() -> bool {
    settings::no_memory_limit()
}

/// A byte cap: `normal`, or unbounded in no-limit mode.
pub fn bytes(normal: u64) -> u64 {
    if unlimited() { u64::MAX } else { normal }
}

/// An item-count cap (rows, entries, nodes ...): `normal`, or unbounded in no-limit mode.
pub fn count(normal: usize) -> usize {
    if unlimited() { usize::MAX } else { normal }
}

/// A pixel-count cap (width x height).
pub fn pixels(normal: u64) -> u64 {
    if unlimited() { u64::MAX } else { normal }
}

/// The longest side a decoded picture may keep: `normal`, or the GPU's texture limit in no-limit mode.
pub fn side(normal: u32) -> u32 {
    if unlimited() { gpu_max_side() } else { normal.min(gpu_max_side()) }
}

/// Reduce a picture to `side(normal)` when it is larger (never enlarges).
pub fn fit(img: image::DynamicImage, normal: u32) -> image::DynamicImage {
    let s = side(normal);
    if img.width() > s || img.height() > s {
        img.resize(s, s, image::imageops::FilterType::Triangle)
    } else {
        img
    }
}

/// True when `w x h` is allowed to be decoded in full.
pub fn pixels_ok(w: u64, h: u64, normal: u64) -> bool {
    w.saturating_mul(h) <= pixels(normal)
}
