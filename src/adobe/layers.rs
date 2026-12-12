//! Re-compositing a Photoshop document with layers switched on / off.
//!
//! `Stack::build` decodes every layer once (reduced so the whole stack stays within a memory budget);
//! `Stack::render` then flattens it for any set of visible layers: groups, opacity, masks, clipping and the common
//! blend modes. Layer effects (drop shadows, strokes ...) and adjustment layers are not re-rendered.

use std::{fs::File, io::BufReader, path::Path};

use super::photoshop::{self, Decoded, Layer, LayerKind};

/// Longest side of the re-composited picture (the stored composite is used while nothing is toggled).
const MAX_SIDE: u32 = 2048;
/// Memory for all decoded layers together.
const BUDGET: u64 = 700 << 20;

pub struct Stack {
    pub w: usize,
    pub h: usize,
    layers: Vec<Layer>,
    decoded: Vec<Decoded>,
    /// Layers whose pixels could not be read (they are skipped when drawing).
    pub missing: usize,
    /// Document size / this stack's size.
    pub step: usize,
}

pub struct Flat {
    pub w: usize,
    pub h: usize,
    pub rgba: Vec<u8>,
}

impl Stack {
    pub fn build(path: &Path) -> Result<Stack, String> {
        Self::build_with(path, None, None)
    }

    /// `force_step`: decode at 1 / step instead of the memory-friendly step (1 = full size for exports).
    /// `keep`: only these layers are decoded (and they are drawn on their own, unclipped).
    pub fn build_with(path: &Path, force_step: Option<i32>, keep: Option<&[bool]>) -> Result<Stack, String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        let mut r = BufReader::with_capacity(256 * 1024, file);
        let info = photoshop::parse(&mut r)?;
        if info.layers.is_empty() {
            return Err("This document has no layers".into());
        }
        let longest = info.width.max(info.height).max(1);
        let max_side = crate::limits::side(MAX_SIDE);
        let mut step = ((longest + max_side - 1) / max_side).max(1) as i32;
        // Raise the step until all layers fit in the memory budget.
        let estimate = |step: i32| -> u64 {
            info.layers
                .iter()
                .map(|l| {
                    let w = ((l.rect[3] - l.rect[1]).max(0) as u64) / step as u64 + 1;
                    let h = ((l.rect[2] - l.rect[0]).max(0) as u64) / step as u64 + 1;
                    w * h * 5
                })
                .sum()
        };
        if let Some(f) = force_step {
            step = f.max(1);
            let need: u64 = match keep {
                Some(k) => info
                    .layers
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| k.get(*i).copied().unwrap_or(false))
                    .map(|(_, l)| {
                        let w = ((l.rect[3] - l.rect[1]).max(0) as u64) / step as u64 + 1;
                        let h = ((l.rect[2] - l.rect[0]).max(0) as u64) / step as u64 + 1;
                        w * h * 5
                    })
                    .sum(),
                None => estimate(step),
            };
            let canvas = (info.width as u64 / step as u64 + 1) * (info.height as u64 / step as u64 + 1) * 4;
            if need + canvas * 4 > crate::limits::bytes(3 << 30) {
                return Err("This document is too large to export at full size".into());
            }
        } else {
            while estimate(step) > crate::limits::bytes(BUDGET) && step < 64 {
                step += 1;
            }
        }
        let w = ((info.width as i32 + step - 1) / step) as usize;
        let h = ((info.height as i32 + step - 1) / step) as usize;
        let mut decoded = Vec::with_capacity(info.layers.len());
        let mut missing = 0;
        let mut layers = info.layers.clone();
        if let Some(k) = keep {
            for (i, l) in layers.iter_mut().enumerate() {
                if k.get(i).copied().unwrap_or(false) && l.kind != LayerKind::Group {
                    l.clipping = false; // drawn on its own
                }
            }
        }
        for (i, layer) in info.layers.iter().enumerate() {
            if keep.map_or(false, |k| !k.get(i).copied().unwrap_or(false)) {
                decoded.push(Decoded::default());
                continue;
            }
            match photoshop::decode_layer(&mut r, &info, layer, step) {
                Ok(d) => decoded.push(d),
                Err(_) => {
                    missing += 1;
                    decoded.push(Decoded::default());
                }
            }
        }
        Ok(Stack { w, h, layers, decoded, missing, step: step as usize })
    }

    /// Flatten with the given visibility (one flag per layer, in the order of the layer list).
    pub fn render(&self, vis: &[bool]) -> Flat {
        let mut canvas = Canvas::new(self.w, self.h);
        self.draw_range(0, self.layers.len(), 0, vis, &mut canvas);
        // Over white-less transparency: keep alpha, the viewer draws it as is.
        Flat { w: self.w, h: self.h, rgba: canvas.px }
    }

    /// Siblings at `depth` inside [lo, hi): (layer index, end of its children).
    fn siblings(&self, lo: usize, hi: usize, depth: u16) -> Vec<(usize, usize)> {
        let mut out: Vec<(usize, usize)> = Vec::new();
        let mut i = lo;
        while i < hi {
            if self.layers[i].depth == depth {
                if let Some(last) = out.last_mut() {
                    last.1 = i;
                }
                out.push((i, hi));
            }
            i += 1;
        }
        out
    }

    fn draw_range(&self, lo: usize, hi: usize, depth: u16, vis: &[bool], canvas: &mut Canvas) {
        let sibs = self.siblings(lo, hi, depth);
        // Bottom of the stack first (the list is top-down). A base layer is drawn together with the layers
        // clipped to it, which sit directly above it.
        let mut k = sibs.len();
        while k > 0 {
            k -= 1;
            let (i, end) = sibs[k];
            let mut clipped: Vec<(usize, usize)> = Vec::new();
            let mut j = k;
            while j > 0 && self.layers[sibs[j - 1].0].clipping {
                j -= 1;
                clipped.push(sibs[j]); // nearest above the base first = lowest first
            }
            self.draw_layer(i, end, vis, canvas, &clipped);
            k = j;
        }
    }

    fn draw_layer(&self, i: usize, end: usize, vis: &[bool], canvas: &mut Canvas, clipped: &[(usize, usize)]) {
        let layer = &self.layers[i];
        if !vis.get(i).copied().unwrap_or(layer.visible) {
            return;
        }
        let dec = &self.decoded[i];
        let blend = Blend::of(layer.blend);
        let opacity = layer.opacity as f32 / 255.0;
        if layer.kind == LayerKind::Group {
            let has_mask = dec.mask.is_some();
            if layer.blend == "Pass Through" && layer.opacity == 255 && !has_mask {
                self.draw_range(i + 1, end, layer.depth + 1, vis, canvas);
            } else {
                let mut group = Canvas::new(self.w, self.h);
                self.draw_range(i + 1, end, layer.depth + 1, vis, &mut group);
                let blend = if layer.blend == "Pass Through" { Blend::Normal } else { blend };
                canvas.composite(&group, opacity, blend, dec.mask.as_ref());
            }
            return;
        }
        let Some(pix) = &dec.pix else { return };
        let mut layer_canvas = Canvas::new(self.w, self.h);
        layer_canvas.put(pix);
        for &(ci, _) in clipped {
            if !vis.get(ci).copied().unwrap_or(self.layers[ci].visible) {
                continue;
            }
            let cdec = &self.decoded[ci];
            if let Some(cpix) = &cdec.pix {
                let mut c = Canvas::new(self.w, self.h);
                c.put(cpix);
                if let Some(m) = &cdec.mask {
                    c.apply_mask(m);
                }
                // Only where the base layer has pixels.
                c.clip_to(&layer_canvas);
                layer_canvas.composite(&c, self.layers[ci].opacity as f32 / 255.0, Blend::of(self.layers[ci].blend), None);
            }
        }
        canvas.composite(&layer_canvas, opacity, blend, dec.mask.as_ref());
    }
}

// ------------------------------------------------------------------------------------------

struct Canvas {
    w: usize,
    h: usize,
    /// Straight RGBA.
    px: Vec<u8>,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Self {
        Self { w, h, px: vec![0; w * h * 4] }
    }

    fn put(&mut self, p: &photoshop::Pix) {
        for y in 0..p.h {
            let cy = p.y + y as i32;
            if cy < 0 || cy as usize >= self.h {
                continue;
            }
            for x in 0..p.w {
                let cx = p.x + x as i32;
                if cx < 0 || cx as usize >= self.w {
                    continue;
                }
                let s = (y * p.w + x) * 4;
                let d = (cy as usize * self.w + cx as usize) * 4;
                self.px[d..d + 4].copy_from_slice(&p.rgba[s..s + 4]);
            }
        }
    }

    fn mask_at(m: &photoshop::MaskPix, x: usize, y: usize) -> f32 {
        let (mx, my) = (x as i32 - m.x, y as i32 - m.y);
        if mx < 0 || my < 0 || mx as usize >= m.w || my as usize >= m.h {
            m.default as f32 / 255.0
        } else {
            m.data[my as usize * m.w + mx as usize] as f32 / 255.0
        }
    }

    fn apply_mask(&mut self, m: &photoshop::MaskPix) {
        for y in 0..self.h {
            for x in 0..self.w {
                let i = (y * self.w + x) * 4 + 3;
                if self.px[i] != 0 {
                    self.px[i] = (self.px[i] as f32 * Self::mask_at(m, x, y)).round() as u8;
                }
            }
        }
    }

    fn clip_to(&mut self, base: &Canvas) {
        for i in 0..self.w * self.h {
            let a = self.px[i * 4 + 3] as u32 * base.px[i * 4 + 3] as u32 / 255;
            self.px[i * 4 + 3] = a as u8;
        }
    }

    /// Draw `src` over self with an opacity, blend mode and optional layer mask.
    fn composite(&mut self, src: &Canvas, opacity: f32, blend: Blend, mask: Option<&photoshop::MaskPix>) {
        for y in 0..self.h {
            for x in 0..self.w {
                let i = (y * self.w + x) * 4;
                let sa8 = src.px[i + 3];
                if sa8 == 0 {
                    continue;
                }
                let mut sa = sa8 as f32 / 255.0 * opacity;
                if let Some(m) = mask {
                    sa *= Self::mask_at(m, x, y);
                }
                if sa <= 0.0 {
                    continue;
                }
                let ab = self.px[i + 3] as f32 / 255.0;
                let ar = sa + ab * (1.0 - sa);
                let mut out = [0u8; 3];
                for c in 0..3 {
                    let cs = src.px[i + c] as f32 / 255.0;
                    let cb = self.px[i + c] as f32 / 255.0;
                    let mixed = if ab > 0.0 { blend.apply(cb, cs) } else { cs };
                    let v = ((1.0 - sa) * ab * cb + sa * ((1.0 - ab) * cs + ab * mixed)) / ar;
                    out[c] = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
                self.px[i..i + 3].copy_from_slice(&out);
                self.px[i + 3] = (ar.clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Blend {
    Normal,
    Darken,
    Multiply,
    ColorBurn,
    LinearBurn,
    Lighten,
    Screen,
    ColorDodge,
    LinearDodge,
    Overlay,
    SoftLight,
    HardLight,
    VividLight,
    LinearLight,
    Difference,
    Exclusion,
    Subtract,
    Divide,
}

impl Blend {
    fn of(name: &str) -> Self {
        match name {
            "Darken" => Self::Darken,
            "Multiply" => Self::Multiply,
            "Color Burn" => Self::ColorBurn,
            "Linear Burn" => Self::LinearBurn,
            "Lighten" => Self::Lighten,
            "Screen" => Self::Screen,
            "Color Dodge" => Self::ColorDodge,
            "Linear Dodge" => Self::LinearDodge,
            "Overlay" => Self::Overlay,
            "Soft Light" => Self::SoftLight,
            "Hard Light" => Self::HardLight,
            "Vivid Light" => Self::VividLight,
            "Linear Light" => Self::LinearLight,
            "Difference" => Self::Difference,
            "Exclusion" => Self::Exclusion,
            "Subtract" => Self::Subtract,
            "Divide" => Self::Divide,
            _ => Self::Normal, // Hue / Saturation / Color / Luminosity / Dissolve ...: drawn as Normal
        }
    }

    /// Per-channel blend of backdrop `b` and source `s` (0..1).
    fn apply(self, b: f32, s: f32) -> f32 {
        match self {
            Self::Normal => s,
            Self::Darken => b.min(s),
            Self::Multiply => b * s,
            Self::ColorBurn => {
                if s <= 0.0 {
                    0.0
                } else {
                    1.0 - ((1.0 - b) / s).min(1.0)
                }
            }
            Self::LinearBurn => (b + s - 1.0).max(0.0),
            Self::Lighten => b.max(s),
            Self::Screen => b + s - b * s,
            Self::ColorDodge => {
                if s >= 1.0 {
                    1.0
                } else {
                    (b / (1.0 - s)).min(1.0)
                }
            }
            Self::LinearDodge => (b + s).min(1.0),
            Self::Overlay => Self::HardLight.apply(s, b),
            Self::HardLight => {
                if s <= 0.5 {
                    b * 2.0 * s
                } else {
                    let t = 2.0 * s - 1.0;
                    b + t - b * t
                }
            }
            Self::SoftLight => {
                if s <= 0.5 {
                    b - (1.0 - 2.0 * s) * b * (1.0 - b)
                } else {
                    let d = if b <= 0.25 { ((16.0 * b - 12.0) * b + 4.0) * b } else { b.sqrt() };
                    b + (2.0 * s - 1.0) * (d - b)
                }
            }
            Self::VividLight => {
                if s <= 0.5 {
                    Self::ColorBurn.apply(b, 2.0 * s)
                } else {
                    Self::ColorDodge.apply(b, 2.0 * (s - 0.5))
                }
            }
            Self::LinearLight => (b + 2.0 * s - 1.0).clamp(0.0, 1.0),
            Self::Difference => (b - s).abs(),
            Self::Exclusion => b + s - 2.0 * b * s,
            Self::Subtract => (b - s).max(0.0),
            Self::Divide => {
                if s <= 0.0 {
                    1.0
                } else {
                    (b / s).min(1.0)
                }
            }
        }
    }
}


// ------------------------------------------------------------------------------------------
// Export helpers
// ------------------------------------------------------------------------------------------

/// What to draw when `sel` are exported on their own: the layers themselves (shown even when hidden), everything
/// inside a selected group (as currently shown) and the layers clipped to a selected one.
pub fn export_vis(layers: &[Layer], cur: &[bool], sel: &[usize]) -> (Vec<bool>, Vec<bool>) {
    let n = layers.len();
    let mut vis = vec![false; n];
    let mut keep = vec![false; n];
    for &i in sel {
        if i >= n {
            continue;
        }
        vis[i] = true;
        keep[i] = true;
        if layers[i].kind == LayerKind::Group {
            let mut j = i + 1;
            while j < n && layers[j].depth > layers[i].depth {
                vis[j] = cur.get(j).copied().unwrap_or(layers[j].visible);
                keep[j] = true;
                j += 1;
            }
        }
    }
    (vis, keep)
}

/// Bounds (document pixels, clipped to the canvas) of a layer or of everything inside a group:
/// (left, top, width, height).
pub fn layer_box(layers: &[Layer], i: usize, doc_w: u32, doc_h: u32) -> Option<(i32, i32, u32, u32)> {
    let l = layers.get(i)?;
    let (mut t, mut le, mut b, mut r) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    let mut add = |rc: [i32; 4]| {
        if rc[2] > rc[0] && rc[3] > rc[1] {
            t = t.min(rc[0]);
            le = le.min(rc[1]);
            b = b.max(rc[2]);
            r = r.max(rc[3]);
        }
    };
    if l.kind == LayerKind::Group {
        let mut j = i + 1;
        while j < layers.len() && layers[j].depth > l.depth {
            if layers[j].kind != LayerKind::Group {
                add(layers[j].rect);
            }
            j += 1;
        }
    } else {
        add(l.rect);
    }
    if t == i32::MAX {
        return None;
    }
    let (le, t) = (le.max(0), t.max(0));
    let (r, b) = (r.min(doc_w as i32), b.min(doc_h as i32));
    if r <= le || b <= t {
        return None;
    }
    Some((le, t, (r - le) as u32, (b - t) as u32))
}

impl Flat {
    /// Cut out (x, y, w, h) given in document pixels (the picture may be reduced by `step`).
    pub fn crop(&self, step: usize, bx: (i32, i32, u32, u32)) -> Flat {
        let st = step.max(1) as i32;
        let x0 = ((bx.0 / st) as usize).min(self.w);
        let y0 = ((bx.1 / st) as usize).min(self.h);
        let x1 = (((bx.0 + bx.2 as i32 + st - 1) / st) as usize).min(self.w).max(x0 + 1).min(self.w);
        let y1 = (((bx.1 + bx.3 as i32 + st - 1) / st) as usize).min(self.h).max(y0 + 1).min(self.h);
        let (w, h) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
        let mut rgba = Vec::with_capacity(w * h * 4);
        for y in y0..y1 {
            rgba.extend_from_slice(&self.rgba[(y * self.w + x0) * 4..(y * self.w + x1) * 4]);
        }
        Flat { w, h, rgba }
    }
}
