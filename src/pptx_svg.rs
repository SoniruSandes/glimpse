//! PowerPoint slides drawn as they look: backgrounds, colours, gradients, shapes, pictures and positioned text.
//!
//! A slide is converted to an SVG (master shapes, layout shapes, then the slide's own, with the placeholder positions,
//! fonts and colours inherited the way PowerPoint does) and drawn by `resvg`, which is already part of the app. All of
//! it runs on a worker thread; until the picture is ready the viewer shows the slide's plain text.
//!
//! Not drawn: tables, charts, SmartArt, EMF/WMF pictures, shadows and other effects, arcs inside custom shapes, and
//! the exact shape of most preset shapes other than boxes, rounded boxes, ellipses, triangles and diamonds (they show as
//! boxes in their real colours).

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex, OnceLock},
};

use eframe::egui::{self, vec2, ColorImage, TextureHandle, TextureOptions, Vec2};
use resvg::usvg;

use super::{tokenize, unescape, Tok};

const EMU_PER_PT: f32 = 12700.0;
const MAX_IMAGE_SIDE: u32 = 2000;
const MAX_ENTRY_BYTES: u64 = 64 << 20;

// ---------------------------------------------------------------------------------------------------------------
// A small XML tree
// ---------------------------------------------------------------------------------------------------------------

#[derive(Default)]
struct El {
    name: String,
    attrs: Vec<(String, String)>,
    kids: Vec<El>,
    text: String,
}

impl El {
    fn a(&self, key: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
    fn num(&self, key: &str) -> Option<f32> {
        self.a(key)?.trim().parse().ok()
    }
    fn kid(&self, name: &str) -> Option<&El> {
        self.kids.iter().find(|e| e.name == name)
    }
    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a El> + 'a {
        self.kids.iter().filter(move |e| e.name == name)
    }
    fn at(&self, path: &[&str]) -> Option<&El> {
        let mut cur = self;
        for name in path {
            cur = cur.kid(name)?;
        }
        Some(cur)
    }
    fn is_true(&self, key: &str) -> bool {
        matches!(self.a(key), Some("1") | Some("true"))
    }
}

fn parse_attrs(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = raw.trim_start();
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq].trim().to_string();
        let after = rest[eq + 1..].trim_start();
        let Some(quote) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else { break };
        let body = &after[1..];
        let Some(end) = body.find(quote) else { break };
        out.push((key, unescape(&body[..end])));
        rest = body[end + 1..].trim_start();
    }
    out
}

/// The document element of an XML text.
fn parse_xml(xml: &str) -> Option<El> {
    let mut stack = vec![El::default()];
    for token in tokenize(xml) {
        match token {
            Tok::Open { name, attrs, empty } => {
                let el = El { name: name.to_string(), attrs: parse_attrs(attrs), ..Default::default() };
                if empty {
                    stack.last_mut()?.kids.push(el);
                } else {
                    stack.push(el);
                }
            }
            Tok::Close(_) => {
                if stack.len() > 1 {
                    let el = stack.pop()?;
                    stack.last_mut()?.kids.push(el);
                }
            }
            Tok::Text(text) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&unescape(text));
                }
            }
        }
    }
    while stack.len() > 1 {
        let el = stack.pop()?;
        stack.last_mut()?.kids.push(el);
    }
    stack.pop()?.kids.into_iter().next()
}

// ---------------------------------------------------------------------------------------------------------------
// The package (zip), relationships, parts
// ---------------------------------------------------------------------------------------------------------------

struct Pkg {
    zip: zip::ZipArchive<File>,
}

type Rels = HashMap<String, (String, String)>; // id -> (type, absolute path inside the zip)

impl Pkg {
    fn bytes(&mut self, name: &str) -> Option<Vec<u8>> {
        let mut entry = self.zip.by_name(name).ok()?;
        let mut data = Vec::new();
        let limit = crate::limits::bytes(MAX_ENTRY_BYTES);
        (&mut entry).take(limit).read_to_end(&mut data).ok()?;
        Some(data)
    }

    fn xml(&mut self, name: &str) -> Option<El> {
        let data = self.bytes(name)?;
        parse_xml(&String::from_utf8_lossy(&data))
    }

    fn rels(&mut self, part: &str) -> Rels {
        let (dir, file) = part.rsplit_once('/').unwrap_or(("", part));
        let name = if dir.is_empty() { format!("_rels/{file}.rels") } else { format!("{dir}/_rels/{file}.rels") };
        let mut out = Rels::new();
        if let Some(root) = self.xml(&name) {
            for rel in root.all("Relationship") {
                if let (Some(id), Some(kind), Some(target)) = (rel.a("Id"), rel.a("Type"), rel.a("Target")) {
                    if rel.a("TargetMode") != Some("External") {
                        out.insert(id.to_string(), (kind.to_string(), resolve(part, target)));
                    }
                }
            }
        }
        out
    }

    fn part(&mut self, name: &str) -> Option<Part> {
        Some(Part { root: self.xml(name)?, rels: self.rels(name), name: name.to_string() })
    }
}

struct Part {
    root: El,
    rels: Rels,
    #[allow(dead_code)]
    name: String,
}

fn resolve(base_part: &str, target: &str) -> String {
    if let Some(t) = target.strip_prefix('/') {
        return t.to_string();
    }
    let mut parts: Vec<&str> = base_part.split('/').collect();
    parts.pop();
    for seg in target.split('/') {
        match seg {
            ".." => {
                parts.pop();
            }
            "." | "" => {}
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn rel_of_type<'a>(rels: &'a Rels, suffix: &str) -> Option<&'a str> {
    rels.values().find(|(kind, _)| kind.ends_with(suffix)).map(|(_, target)| target.as_str())
}

// ---------------------------------------------------------------------------------------------------------------
// Colours
// ---------------------------------------------------------------------------------------------------------------

struct Theme {
    colors: HashMap<String, String>,
    major: String,
    minor: String,
}

fn load_theme(root: Option<&El>) -> Theme {
    let mut theme = Theme { colors: HashMap::new(), major: "Calibri Light".into(), minor: "Calibri".into() };
    let Some(root) = root else { return theme };
    if let Some(scheme) = root.at(&["a:themeElements", "a:clrScheme"]) {
        for c in &scheme.kids {
            let hex = c.kids.first().and_then(|k| k.a("val").filter(|_| k.name == "a:srgbClr").or_else(|| k.a("lastClr")));
            if let Some(hex) = hex {
                theme.colors.insert(c.name.trim_start_matches("a:").to_string(), hex.to_string());
            }
        }
    }
    if let Some(fonts) = root.at(&["a:themeElements", "a:fontScheme"]) {
        if let Some(f) = fonts.at(&["a:majorFont", "a:latin"]).and_then(|l| l.a("typeface")) {
            theme.major = f.to_string();
        }
        if let Some(f) = fonts.at(&["a:minorFont", "a:latin"]).and_then(|l| l.a("typeface")) {
            theme.minor = f.to_string();
        }
    }
    theme
}

fn parse_hex(s: &str) -> (f32, f32, f32) {
    let s = s.trim_start_matches('#');
    if s.len() < 6 || !s.is_ascii() {
        return (0.0, 0.0, 0.0);
    }
    let p = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).unwrap_or(0) as f32;
    (p(0), p(2), p(4))
}

fn to_hsl((r, g, b): (f32, f32, f32)) -> (f32, f32, f32) {
    let (r, g, b) = (r / 255.0, g / 255.0, b / 255.0);
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let l = (max + min) / 2.0;
    if (max - min).abs() < 1e-6 {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h / 6.0, s, l)
}

fn from_hsl((h, s, l): (f32, f32, f32)) -> (f32, f32, f32) {
    if s <= 1e-6 {
        let v = l * 255.0;
        return (v, v, v);
    }
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let hue = |mut t: f32| {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        let v = if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        };
        v * 255.0
    };
    (hue(h + 1.0 / 3.0), hue(h), hue(h - 1.0 / 3.0))
}

fn hex_of((r, g, b): (f32, f32, f32)) -> String {
    let c = |v: f32| v.round().clamp(0.0, 255.0) as u8;
    format!("#{:02x}{:02x}{:02x}", c(r), c(g), c(b))
}

fn is_color_el(name: &str) -> bool {
    matches!(name, "a:srgbClr" | "a:schemeClr" | "a:sysClr" | "a:prstClr" | "a:hslClr" | "a:scrgbClr")
}

struct Colors<'a> {
    theme: &'a Theme,
    map: HashMap<String, String>,
}

impl Colors<'_> {
    fn scheme_hex(&self, name: &str) -> Option<&str> {
        let mapped = self.map.get(name).map(String::as_str).unwrap_or(name);
        self.theme.colors.get(mapped).map(String::as_str)
    }

    /// The colour held by `holder` (e.g. an `a:solidFill`), as ("#rrggbb", opacity).
    fn of(&self, holder: &El) -> Option<(String, f32)> {
        let c = holder.kids.iter().find(|k| is_color_el(&k.name))?;
        let mut rgb = match c.name.as_str() {
            "a:srgbClr" => parse_hex(c.a("val")?),
            "a:schemeClr" => {
                let v = c.a("val")?;
                if v == "phClr" {
                    (0.0, 0.0, 0.0)
                } else {
                    parse_hex(self.scheme_hex(v)?)
                }
            }
            "a:sysClr" => match c.a("lastClr") {
                Some(h) => parse_hex(h),
                None => match c.a("val") {
                    Some("window") => (255.0, 255.0, 255.0),
                    _ => (0.0, 0.0, 0.0),
                },
            },
            "a:prstClr" => match c.a("val") {
                Some("white") => (255.0, 255.0, 255.0),
                Some("red") => (255.0, 0.0, 0.0),
                Some("green") => (0.0, 128.0, 0.0),
                Some("blue") => (0.0, 0.0, 255.0),
                Some("yellow") => (255.0, 255.0, 0.0),
                Some("gray") | Some("grey") => (128.0, 128.0, 128.0),
                _ => (0.0, 0.0, 0.0),
            },
            _ => (0.0, 0.0, 0.0),
        };
        let mut alpha = 1.0;
        for m in &c.kids {
            let v = m.num("val").unwrap_or(0.0) / 100000.0;
            match m.name.as_str() {
                "a:alpha" => alpha = v,
                "a:lumMod" => {
                    let (h, s, l) = to_hsl(rgb);
                    rgb = from_hsl((h, s, (l * v).clamp(0.0, 1.0)));
                }
                "a:lumOff" => {
                    let (h, s, l) = to_hsl(rgb);
                    rgb = from_hsl((h, s, (l + v).clamp(0.0, 1.0)));
                }
                "a:satMod" => {
                    let (h, s, l) = to_hsl(rgb);
                    rgb = from_hsl((h, (s * v).clamp(0.0, 1.0), l));
                }
                "a:tint" => rgb = (255.0 - (255.0 - rgb.0) * v, 255.0 - (255.0 - rgb.1) * v, 255.0 - (255.0 - rgb.2) * v),
                "a:shade" => rgb = (rgb.0 * v, rgb.1 * v, rgb.2 * v),
                _ => {}
            }
        }
        Some((hex_of(rgb), alpha))
    }
}

// ---------------------------------------------------------------------------------------------------------------
// SVG helpers
// ---------------------------------------------------------------------------------------------------------------

fn esc(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len() / 3 * 4 + 4);
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

fn fontdb() -> Arc<usvg::fontdb::Database> {
    static DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        for (_, data) in crate::theme::BUNDLED_FONTS {
            db.load_font_data(data.to_vec());
        }
        db.load_system_fonts();
        Arc::new(db)
    })
    .clone()
}

fn family_attr(name: &str) -> String {
    format!("{}, Arial, Liberation Sans, Noto Sans, DejaVu Sans, sans-serif", esc(name))
}

#[derive(Clone)]
enum Paint {
    None,
    Solid(String, f32),
    Grad(String),
    Blip(String), // relationship id of a picture fill
}

impl Paint {
    fn fill_attr(&self) -> String {
        match self {
            Paint::Solid(c, a) => format!(r#" fill="{c}" fill-opacity="{a}""#),
            Paint::Grad(id) => format!(r#" fill="url(#{id})""#),
            Paint::None | Paint::Blip(_) => r#" fill="none""#.to_string(),
        }
    }
}

struct Xf {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    rot: f32,
    flip_h: bool,
    flip_v: bool,
}

fn xf_of(x: &El) -> Option<Xf> {
    let off = x.kid("a:off")?;
    let ext = x.kid("a:ext")?;
    Some(Xf {
        x: off.num("x").unwrap_or(0.0) / EMU_PER_PT,
        y: off.num("y").unwrap_or(0.0) / EMU_PER_PT,
        w: ext.num("cx").unwrap_or(0.0) / EMU_PER_PT,
        h: ext.num("cy").unwrap_or(0.0) / EMU_PER_PT,
        rot: x.num("rot").unwrap_or(0.0) / 60000.0,
        flip_h: x.is_true("flipH"),
        flip_v: x.is_true("flipV"),
    })
}

/// Moves local coordinates (0..w, 0..h) to their place on the slide. `flips`: mirror the shape (not its text).
fn transform(xf: &Xf, flips: bool) -> String {
    let mut t = format!("translate({} {})", xf.x, xf.y);
    if xf.rot.abs() > 0.001 {
        t.push_str(&format!(" rotate({} {} {})", xf.rot, xf.w / 2.0, xf.h / 2.0));
    }
    if flips && (xf.flip_h || xf.flip_v) {
        let (sx, sy) = (if xf.flip_h { -1 } else { 1 }, if xf.flip_v { -1 } else { 1 });
        t.push_str(&format!(" translate({} {}) scale({sx} {sy}) translate({} {})", xf.w / 2.0, xf.h / 2.0, -xf.w / 2.0, -xf.h / 2.0));
    }
    t
}

// ---------------------------------------------------------------------------------------------------------------
// Placeholders and text-style inheritance
// ---------------------------------------------------------------------------------------------------------------

struct Deck<'a> {
    layout: &'a El,
    master: &'a El,
}

fn ph_of(sp: &El) -> Option<&El> {
    sp.at(&["p:nvSpPr", "p:nvPr", "p:ph"])
}

fn master_type(t: &str) -> &str {
    match t {
        "ctrTitle" => "title",
        "title" | "dt" | "ftr" | "sldNum" => t,
        _ => "body",
    }
}

/// The placeholder of `root` (a layout or a master) that the slide's placeholder `ph` takes its look from.
fn find_ph<'a>(root: &'a El, ph: &El, in_master: bool) -> Option<&'a El> {
    let tree = root.at(&["p:cSld", "p:spTree"])?;
    let shapes: Vec<(&El, &El)> = tree.all("p:sp").filter_map(|sp| Some((sp, ph_of(sp)?))).collect();
    let (s_type, s_idx) = (ph.a("type").unwrap_or("body"), ph.a("idx"));
    if in_master {
        let want = master_type(s_type);
        return shapes.iter().find(|(_, p)| master_type(p.a("type").unwrap_or("body")) == want).map(|(sp, _)| *sp);
    }
    if let Some(idx) = s_idx {
        if let Some((sp, _)) = shapes.iter().find(|(_, p)| p.a("idx") == Some(idx)) {
            return Some(*sp);
        }
    }
    let same = |a: &str, b: &str| a == b || master_type(a) == "title" && master_type(b) == "title";
    shapes.iter().find(|(_, p)| same(p.a("type").unwrap_or("body"), s_type)).map(|(sp, _)| *sp)
}

fn lvl_el(src: &El, lvl: usize) -> Option<&El> {
    src.kid(&format!("a:lvl{}pPr", lvl + 1))
}

fn ppr_attr<'a>(srcs: &[&'a El], lvl: usize, key: &str) -> Option<&'a str> {
    srcs.iter().find_map(|s| lvl_el(*s, lvl)?.a(key))
}

fn ppr_kid<'a>(srcs: &[&'a El], lvl: usize, name: &str) -> Option<&'a El> {
    srcs.iter().find_map(|s| lvl_el(*s, lvl)?.kid(name))
}

fn def_attr<'a>(srcs: &[&'a El], lvl: usize, key: &str) -> Option<&'a str> {
    srcs.iter().find_map(|s| lvl_el(*s, lvl)?.kid("a:defRPr")?.a(key))
}

fn def_kid<'a>(srcs: &[&'a El], lvl: usize, name: &str) -> Option<&'a El> {
    srcs.iter().find_map(|s| lvl_el(*s, lvl)?.kid("a:defRPr")?.kid(name))
}

// ---------------------------------------------------------------------------------------------------------------
// The slide builder
// ---------------------------------------------------------------------------------------------------------------

struct RunStyle {
    size: f32,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    color: String,
    alpha: f32,
    font: String,
}

struct Word {
    text: String,
    style: usize,
    space: bool,
    brk: bool,
}

struct Para {
    words: Vec<Word>,
    algn: String,
    marl: f32,
    indent: f32,
    bullet: Option<String>,
    before: (f32, bool), // (amount, is a percentage of the font size)
    after: (f32, bool),
    line_factor: f32,
    line_abs: Option<f32>,
    end_size: f32,
}

type MKey = (String, u32, u8, String);

struct Builder<'a> {
    pkg: Pkg,
    colors: Colors<'a>,
    theme: &'a Theme,
    defs: String,
    body: String,
    ids: u32,
    images: HashMap<String, Option<String>>,
    widths: HashMap<MKey, f32>,
}

impl<'a> Builder<'a> {
    fn next_id(&mut self, prefix: &str) -> String {
        self.ids += 1;
        format!("{prefix}{}", self.ids)
    }

    // ---- pictures ----

    /// A PNG data URI for the picture at `path` (decoded and re-encoded, so any format the app can read works).
    fn image_uri(&mut self, path: &str) -> Option<String> {
        if let Some(cached) = self.images.get(path) {
            return cached.clone();
        }
        let uri = (|| {
            let bytes = self.pkg.bytes(path)?;
            let mut img = image::load_from_memory(&bytes).ok()?;
            if img.width().max(img.height()) > crate::limits::side(MAX_IMAGE_SIDE) {
                img = crate::limits::fit(img, MAX_IMAGE_SIDE);
            }
            let mut png = Cursor::new(Vec::new());
            img.write_to(&mut png, image::ImageFormat::Png).ok()?;
            Some(format!("data:image/png;base64,{}", base64(&png.into_inner())))
        })();
        self.images.insert(path.to_string(), uri.clone());
        uri
    }

    // ---- fills and lines ----

    fn gradient(&mut self, g: &El) -> Paint {
        let id = self.next_id("g");
        let mut stops = String::new();
        if let Some(list) = g.kid("a:gsLst") {
            for gs in list.all("a:gs") {
                let pos = gs.num("pos").unwrap_or(0.0) / 1000.0;
                if let Some((c, a)) = self.colors.of(gs) {
                    stops.push_str(&format!(r#"<stop offset="{pos}%" stop-color="{c}" stop-opacity="{a}"/>"#));
                }
            }
        }
        if stops.is_empty() {
            return Paint::None;
        }
        if let Some(path) = g.kid("a:path") {
            // The centre is the middle of `fillToRect` (in 1/1000 %); stop 0 sits there, the last stop at the farthest corner.
            let rect = path.kid("a:fillToRect");
            let side = |k: &str, d: f32| rect.and_then(|r| r.num(k)).unwrap_or(d) / 100000.0;
            let cx = (side("l", 0.5) + (1.0 - side("r", 0.5))) / 2.0;
            let cy = (side("t", 0.5) + (1.0 - side("b", 0.5))) / 2.0;
            let radius = ((cx.max(1.0 - cx)).powi(2) + (cy.max(1.0 - cy)).powi(2)).sqrt().max(0.1);
            self.defs.push_str(&format!(
                r#"<radialGradient id="{id}" cx="{cx}" cy="{cy}" fx="{cx}" fy="{cy}" r="{radius}">{stops}</radialGradient>"#
            ));
        } else {
            let ang = g.kid("a:lin").and_then(|l| l.num("ang")).unwrap_or(0.0) / 60000.0;
            let (dx, dy) = (ang.to_radians().cos(), ang.to_radians().sin());
            self.defs.push_str(&format!(
                r#"<linearGradient id="{id}" x1="{}" y1="{}" x2="{}" y2="{}">{stops}</linearGradient>"#,
                0.5 - dx / 2.0,
                0.5 - dy / 2.0,
                0.5 + dx / 2.0,
                0.5 + dy / 2.0
            ));
        }
        Paint::Grad(id)
    }

    /// The fill written inside `holder` (a shape's `p:spPr`, a background's `p:bgPr`...). `None`: nothing written.
    fn paint_in(&mut self, holder: &El) -> Option<Paint> {
        for k in &holder.kids {
            match k.name.as_str() {
                "a:noFill" | "a:grpFill" => return Some(Paint::None),
                "a:solidFill" => return Some(self.colors.of(k).map_or(Paint::None, |(c, a)| Paint::Solid(c, a))),
                "a:gradFill" => return Some(self.gradient(k)),
                "a:pattFill" => {
                    let c = k.kid("a:fgClr").and_then(|f| self.colors.of(f));
                    return Some(c.map_or(Paint::None, |(c, a)| Paint::Solid(c, a)));
                }
                "a:blipFill" => {
                    let rid = k.kid("a:blip").and_then(|b| b.a("r:embed")).map(str::to_string);
                    return Some(rid.map_or(Paint::None, Paint::Blip));
                }
                _ => {}
            }
        }
        None
    }

    fn stroke_attr(&mut self, ln: &El) -> String {
        let width = ln.num("w").unwrap_or(12700.0) / EMU_PER_PT;
        if ln.kid("a:noFill").is_some() {
            return String::new();
        }
        let Some(fill) = ln.kid("a:solidFill") else { return String::new() };
        let Some((c, a)) = self.colors.of(fill) else { return String::new() };
        let dash = match ln.kid("a:prstDash").and_then(|d| d.a("val")) {
            Some("dash") | Some("lgDash") | Some("sysDash") => format!(r#" stroke-dasharray="{} {}""#, width * 4.0, width * 3.0),
            Some("dot") | Some("sysDot") => format!(r#" stroke-dasharray="{} {}""#, width, width * 2.0),
            _ => String::new(),
        };
        format!(r#" stroke="{c}" stroke-opacity="{a}" stroke-width="{width}"{dash}"#)
    }

    // ---- geometry ----

    fn geometry(&mut self, sp_pr: Option<&El>, w: f32, h: f32, fill: &str, stroke: &str, is_line: bool) -> String {
        let Some(sp_pr) = sp_pr else {
            return format!(r#"<rect width="{w}" height="{h}"{fill}{stroke}/>"#);
        };
        if let Some(cg) = sp_pr.kid("a:custGeom") {
            let mut out = String::new();
            if let Some(list) = cg.kid("a:pathLst") {
                for path in list.all("a:path") {
                    let (pw, ph) = (path.num("w").unwrap_or(0.0), path.num("h").unwrap_or(0.0));
                    let sx = if pw > 0.0 { w / pw } else { 1.0 / EMU_PER_PT };
                    let sy = if ph > 0.0 { h / ph } else { 1.0 / EMU_PER_PT };
                    let pt = |e: &El| format!("{} {}", e.num("x").unwrap_or(0.0) * sx, e.num("y").unwrap_or(0.0) * sy);
                    let mut d = String::new();
                    for cmd in &path.kids {
                        let pts: Vec<String> = cmd.all("a:pt").map(pt).collect();
                        match (cmd.name.as_str(), pts.len()) {
                            ("a:moveTo", 1) => d.push_str(&format!("M{} ", pts[0])),
                            ("a:lnTo", 1) => d.push_str(&format!("L{} ", pts[0])),
                            ("a:cubicBezTo", 3) => d.push_str(&format!("C{} {} {} ", pts[0], pts[1], pts[2])),
                            ("a:quadBezTo", 2) => d.push_str(&format!("Q{} {} ", pts[0], pts[1])),
                            ("a:close", _) => d.push_str("Z "),
                            _ => {} // arcs are not drawn
                        }
                    }
                    if d.is_empty() {
                        continue;
                    }
                    let path_fill = if path.a("fill") == Some("none") { r#" fill="none""#.to_string() } else { fill.to_string() };
                    let path_stroke = if matches!(path.a("stroke"), Some("0") | Some("false")) { "" } else { stroke };
                    out.push_str(&format!(r#"<path d="{d}"{path_fill}{path_stroke}/>"#));
                }
            }
            return out;
        }
        let prst = sp_pr.kid("a:prstGeom").and_then(|g| g.a("prst")).unwrap_or("rect");
        // A preset shape's adjustment values (`<a:gd name="adj1" fmla="val 16667"/>`), with their defaults.
        let gd = |name: &str, default: f32| -> f32 {
            sp_pr
                .at(&["a:prstGeom", "a:avLst"])
                .and_then(|l| l.all("a:gd").find(|g| g.a("name") == Some(name)))
                .and_then(|g| g.a("fmla"))
                .and_then(|f| f.strip_prefix("val "))
                .and_then(|v| v.trim().parse::<f32>().ok())
                .unwrap_or(default)
        };
        let ss = w.min(h);
        let polygon = |pts: &[(f32, f32)]| -> String {
            let list: Vec<String> = pts.iter().map(|(x, y)| format!("{x} {y}")).collect();
            format!(r#"<polygon points="{}"{fill}{stroke}/>"#, list.join(" "))
        };
        match prst {
            _ if is_line || matches!(prst, "line" | "straightConnector1" | "bentConnector2" | "bentConnector3" | "curvedConnector3") => {
                format!(r#"<line x1="0" y1="0" x2="{w}" y2="{h}" fill="none"{stroke}/>"#)
            }
            "ellipse" => format!(r#"<ellipse cx="{}" cy="{}" rx="{}" ry="{}"{fill}{stroke}/>"#, w / 2.0, h / 2.0, w / 2.0, h / 2.0),
            "roundRect" => {
                let r = ss * gd("adj", 16667.0) / 100000.0;
                format!(r#"<rect width="{w}" height="{h}" rx="{r}" ry="{r}"{fill}{stroke}/>"#)
            }
            "snip1Rect" => {
                let x = ss * gd("adj", 16667.0) / 100000.0;
                polygon(&[(0.0, 0.0), (w - x, 0.0), (w, x), (w, h), (0.0, h)])
            }
            "snip2SameRect" => {
                let (a, b) = (ss * gd("adj1", 16667.0) / 100000.0, ss * gd("adj2", 0.0) / 100000.0);
                polygon(&[(a, 0.0), (w - a, 0.0), (w, a), (w, h - b), (w - b, h), (b, h), (0.0, h - b), (0.0, a)])
            }
            "snip2DiagRect" => {
                let (a, b) = (ss * gd("adj1", 0.0) / 100000.0, ss * gd("adj2", 16667.0) / 100000.0);
                polygon(&[(a, 0.0), (w - b, 0.0), (w, b), (w, h - a), (w - a, h), (b, h), (0.0, h - b), (0.0, a)])
            }
            "parallelogram" => {
                let x = ss * gd("adj", 25000.0) / 100000.0;
                polygon(&[(x, 0.0), (w, 0.0), (w - x, h), (0.0, h)])
            }
            "trapezoid" => {
                let x = ss * gd("adj", 25000.0) / 100000.0;
                polygon(&[(0.0, h), (x, 0.0), (w - x, 0.0), (w, h)])
            }
            "homePlate" => {
                let x = ss * gd("adj", 50000.0) / 100000.0;
                polygon(&[(0.0, 0.0), (w - x, 0.0), (w, h / 2.0), (w - x, h), (0.0, h)])
            }
            "triangle" => format!(r#"<polygon points="{} 0 {w} {h} 0 {h}"{fill}{stroke}/>"#, w / 2.0),
            "rtTriangle" => format!(r#"<polygon points="0 0 {w} {h} 0 {h}"{fill}{stroke}/>"#),
            "diamond" => format!(r#"<polygon points="{} 0 {w} {} {} {h} 0 {}"{fill}{stroke}/>"#, w / 2.0, h / 2.0, w / 2.0, h / 2.0),
            _ => format!(r#"<rect width="{w}" height="{h}"{fill}{stroke}/>"#),
        }
    }

    // ---- shapes ----

    fn draw_tree(&mut self, tree: &El, rels: &Rels, deck: Option<&Deck>) {
        for node in &tree.kids {
            match node.name.as_str() {
                "p:sp" | "p:cxnSp" => self.draw_sp(node, rels, deck),
                "p:pic" => self.draw_pic(node, rels),
                "p:grpSp" => self.draw_group(node, rels, deck),
                _ => {}
            }
        }
    }

    fn draw_group(&mut self, g: &El, rels: &Rels, deck: Option<&Deck>) {
        let Some(x) = g.at(&["p:grpSpPr", "a:xfrm"]) else {
            self.draw_tree(g, rels, deck);
            return;
        };
        let (Some(off), Some(ext)) = (x.kid("a:off"), x.kid("a:ext")) else {
            self.draw_tree(g, rels, deck);
            return;
        };
        let pt = |e: &El, k: &str| e.num(k).unwrap_or(0.0) / EMU_PER_PT;
        let (ox, oy, ew, eh) = (pt(off, "x"), pt(off, "y"), pt(ext, "cx"), pt(ext, "cy"));
        let (cox, coy, cw, ch) = match (x.kid("a:chOff"), x.kid("a:chExt")) {
            (Some(o), Some(e)) => (pt(o, "x"), pt(o, "y"), pt(e, "cx"), pt(e, "cy")),
            _ => (ox, oy, ew, eh),
        };
        let sx = if cw > 0.0 { ew / cw } else { 1.0 };
        let sy = if ch > 0.0 { eh / ch } else { 1.0 };
        let rot = x.num("rot").unwrap_or(0.0) / 60000.0;
        let t = format!(
            "translate({} {}) rotate({rot} {} {}) translate({} {}) scale({sx} {sy}) translate({} {})",
            ox + ew / 2.0,
            oy + eh / 2.0,
            0,
            0,
            -ew / 2.0,
            -eh / 2.0,
            -cox,
            -coy
        );
        self.body.push_str(&format!(r#"<g transform="{t}">"#));
        self.draw_tree(g, rels, deck);
        self.body.push_str("</g>");
    }

    fn draw_pic(&mut self, pic: &El, rels: &Rels) {
        if pic.at(&["p:nvPicPr", "p:cNvPr"]).map_or(false, |c| c.is_true("hidden")) {
            return;
        }
        let Some(xf) = pic.at(&["p:spPr", "a:xfrm"]).and_then(xf_of) else { return };
        let Some(rid) = pic.at(&["p:blipFill", "a:blip"]).and_then(|b| b.a("r:embed")) else { return };
        let Some((_, path)) = rels.get(rid) else { return };
        let Some(uri) = self.image_uri(&path.clone()) else { return };
        let crop = pic.at(&["p:blipFill", "a:srcRect"]);
        let c = |k: &str| crop.and_then(|e| e.num(k)).unwrap_or(0.0) / 100000.0;
        let (l, t, r, b) = (c("l"), c("t"), c("r"), c("b"));
        let (fw, fh) = (xf.w / (1.0 - l - r).max(0.05), xf.h / (1.0 - t - b).max(0.05));
        self.body.push_str(&format!(
            r#"<g transform="{}"><svg x="0" y="0" width="{}" height="{}" overflow="hidden"><image x="{}" y="{}" width="{fw}" height="{fh}" preserveAspectRatio="none" href="{uri}"/></svg></g>"#,
            transform(&xf, true),
            xf.w,
            xf.h,
            -l * fw,
            -t * fh
        ));
    }

    fn draw_sp(&mut self, sp: &El, rels: &Rels, deck: Option<&Deck>) {
        let hidden = sp
            .at(&["p:nvSpPr", "p:cNvPr"])
            .or_else(|| sp.at(&["p:nvCxnSpPr", "p:cNvPr"]))
            .map_or(false, |c| c.is_true("hidden"));
        if hidden {
            return;
        }
        let ph = ph_of(sp);
        if ph.is_some() && deck.is_none() {
            return; // placeholders of layouts and masters are only templates
        }
        let is_line = sp.name == "p:cxnSp";
        let (mut layout_sp, mut master_sp) = (None, None);
        if let (Some(ph), Some(deck)) = (ph, deck) {
            layout_sp = find_ph(deck.layout, ph, false);
            master_sp = find_ph(deck.master, ph, true);
        }
        let sp_pr = sp.kid("p:spPr");
        let pr_chain: Vec<&El> =
            [sp_pr, layout_sp.and_then(|s| s.kid("p:spPr")), master_sp.and_then(|s| s.kid("p:spPr"))].into_iter().flatten().collect();

        let Some(xf) = pr_chain.iter().find_map(|p| p.kid("a:xfrm").and_then(xf_of)) else { return };
        let style = sp.kid("p:style");

        // Fill: written in the shape, else inherited from its placeholder, else the shape style's fill.
        let mut paint = None;
        for p in &pr_chain {
            if let Some(found) = self.paint_in(p) {
                paint = Some(found);
                break;
            }
        }
        let paint = paint.unwrap_or_else(|| {
            let from_style = style
                .and_then(|s| s.kid("a:fillRef"))
                .filter(|r| r.a("idx") != Some("0"))
                .and_then(|r| self.colors.of(r));
            from_style.map_or(Paint::None, |(c, a)| Paint::Solid(c, a))
        });
        // Line
        let ln = pr_chain.iter().find_map(|p| p.kid("a:ln"));
        let stroke = match ln {
            Some(ln) => self.stroke_attr(ln),
            None => match style.and_then(|s| s.kid("a:lnRef")).filter(|r| r.a("idx") != Some("0")).and_then(|r| self.colors.of(r)) {
                Some((c, a)) => format!(r#" stroke="{c}" stroke-opacity="{a}" stroke-width="0.75""#),
                None => String::new(),
            },
        };

        let geom_owner = pr_chain.iter().find(|p| p.kid("a:custGeom").is_some() || p.kid("a:prstGeom").is_some()).copied().or(sp_pr);
        let has_geom = geom_owner.map_or(false, |p| p.kid("a:custGeom").is_some() || p.kid("a:prstGeom").is_some());
        let fill_attr = paint.fill_attr();
        let mut shape = String::new();
        if has_geom || !matches!(paint, Paint::None) || !stroke.is_empty() {
            shape = self.geometry(geom_owner, xf.w, xf.h, &fill_attr, &stroke, is_line);
        }
        if let Paint::Blip(rid) = &paint {
            if let Some((_, path)) = rels.get(rid) {
                if let Some(uri) = self.image_uri(&path.clone()) {
                    shape.push_str(&format!(
                        r#"<svg x="0" y="0" width="{}" height="{}" overflow="hidden"><image width="{}" height="{}" preserveAspectRatio="none" href="{uri}"/></svg>"#,
                        xf.w, xf.h, xf.w, xf.h
                    ));
                }
            }
        }
        if !shape.is_empty() {
            self.body.push_str(&format!(r#"<g transform="{}">{shape}</g>"#, transform(&xf, true)));
        }

        // Text
        let Some(tx) = sp.kid("p:txBody") else { return };
        let own_lst = tx.kid("a:lstStyle");
        let mut srcs: Vec<&El> = Vec::new();
        let mut bps: Vec<&El> = Vec::new();
        srcs.extend(own_lst);
        bps.extend(tx.kid("a:bodyPr"));
        for owner in [layout_sp, master_sp].into_iter().flatten() {
            if let Some(t) = owner.kid("p:txBody") {
                srcs.extend(t.kid("a:lstStyle"));
                bps.extend(t.kid("a:bodyPr"));
            }
        }
        if let Some(deck) = deck {
            let kind = match ph.and_then(|p| p.a("type")) {
                Some("title") | Some("ctrTitle") => "p:titleStyle",
                Some("dt") | Some("ftr") | Some("sldNum") => "p:otherStyle",
                Some(_) => "p:bodyStyle",
                None if ph.is_some() => "p:bodyStyle",
                None => "p:otherStyle",
            };
            srcs.extend(deck.master.at(&["p:txStyles", kind]));
        }
        let font_ref = style.and_then(|s| s.kid("a:fontRef")).and_then(|f| self.colors.of(f));
        let text = self.draw_text(tx, xf.w, xf.h, &srcs, &bps, font_ref);
        if !text.is_empty() {
            self.body.push_str(&format!(r#"<g transform="{}">{text}</g>"#, transform(&xf, false)));
        }
    }

    // ---- text ----

    fn run_style(&self, rpr: Option<&El>, srcs: &[&El], lvl: usize, scale: f32, font_ref: &Option<(String, f32)>) -> RunStyle {
        let attr = |k: &str| rpr.and_then(|r| r.a(k)).or_else(|| def_attr(srcs, lvl, k));
        let size = attr("sz").and_then(|v| v.parse::<f32>().ok()).unwrap_or(1800.0) / 100.0 * scale;
        let truthy = |k: &str| matches!(attr(k), Some("1") | Some("true"));
        let kid = |n: &str| rpr.and_then(|r| r.kid(n)).or_else(|| def_kid(srcs, lvl, n));
        let (color, alpha) = kid("a:solidFill")
            .and_then(|f| self.colors.of(f))
            .or_else(|| font_ref.clone())
            .or_else(|| self.colors.scheme_hex("tx1").map(|h| (h.to_string(), 1.0)))
            .map(|(c, a)| (c, a))
            .unwrap_or(("#000000".to_string(), 1.0));
        let font = match kid("a:latin").and_then(|l| l.a("typeface")) {
            Some("+mj-lt") => self.theme.major.clone(),
            Some("+mn-lt") | None => self.theme.minor.clone(),
            Some(f) => f.to_string(),
        };
        RunStyle {
            size,
            bold: truthy("b"),
            italic: truthy("i"),
            underline: matches!(attr("u"), Some(u) if u != "none"),
            strike: matches!(attr("strike"), Some(s) if s != "noStrike"),
            color,
            alpha,
            font,
        }
    }

    fn measure(&mut self, keys: &[MKey]) -> Vec<f32> {
        let mut missing: Vec<MKey> = Vec::new();
        for k in keys {
            if !self.widths.contains_key(k) && !missing.contains(k) {
                missing.push(k.clone());
            }
        }
        if !missing.is_empty() {
            let mut svg = String::from(r#"<svg xmlns="http://www.w3.org/2000/svg" width="4000" height="1000">"#);
            for (i, (word, tenths, flags, font)) in missing.iter().enumerate() {
                let style = format!(
                    "{}{}",
                    if flags & 1 != 0 { r#" font-weight="bold""# } else { "" },
                    if flags & 2 != 0 { r#" font-style="italic""# } else { "" }
                );
                svg.push_str(&format!(
                    r#"<text id="w{i}" x="10" y="100" font-size="{}" font-family="{}"{style} xml:space="preserve">{}</text>"#,
                    *tenths as f32 / 10.0,
                    family_attr(font),
                    esc(word)
                ));
            }
            svg.push_str("</svg>");
            let mut measured: HashMap<usize, f32> = HashMap::new();
            let mut options = usvg::Options::default();
            options.fontdb = fontdb();
            if let Ok(tree) = usvg::Tree::from_str(&svg, &options) {
                fn collect(group: &usvg::Group, out: &mut HashMap<usize, f32>) {
                    for node in group.children() {
                        match node {
                            usvg::Node::Group(g) => collect(g, out),
                            usvg::Node::Text(t) => {
                                if let Some(i) = t.id().strip_prefix('w').and_then(|n| n.parse::<usize>().ok()) {
                                    out.insert(i, t.bounding_box().width());
                                }
                            }
                            _ => {}
                        }
                    }
                }
                collect(tree.root(), &mut measured);
            }
            for (i, key) in missing.into_iter().enumerate() {
                let size = key.1 as f32 / 10.0;
                let width = measured.get(&i).map(|w| w + size * 0.05).unwrap_or(key.0.chars().count() as f32 * size * 0.55);
                self.widths.insert(key, width);
            }
        }
        keys.iter().map(|k| self.widths.get(k).copied().unwrap_or(0.0)).collect()
    }

    fn draw_text(
        &mut self,
        tx: &El,
        w: f32,
        h: f32,
        srcs: &[&El],
        bps: &[&El],
        font_ref: Option<(String, f32)>,
    ) -> String {
        let bp = |k: &str| bps.iter().find_map(|b| b.a(k));
        let inset = |k: &str, d: f32| bp(k).and_then(|v| v.parse::<f32>().ok()).unwrap_or(d) / EMU_PER_PT;
        let (li, ri, ti, bi) = (inset("lIns", 91440.0), inset("rIns", 91440.0), inset("tIns", 45720.0), inset("bIns", 45720.0));
        let scale = bps
            .iter()
            .find_map(|b| b.kid("a:normAutofit"))
            .and_then(|n| n.num("fontScale"))
            .map_or(1.0, |v| v / 100000.0);
        let wrap = bp("wrap") != Some("none");
        let anchor = bp("anchor").unwrap_or("t");
        let inner_w = (w - li - ri).max(1.0);

        // 1. paragraphs -> styled words
        let mut styles: Vec<RunStyle> = Vec::new();
        let mut paras: Vec<Para> = Vec::new();
        for p in tx.all("a:p") {
            let ppr = p.kid("a:pPr");
            let lvl = ppr.and_then(|x| x.num("lvl")).unwrap_or(0.0).clamp(0.0, 8.0) as usize;
            let pa = |k: &str| ppr.and_then(|x| x.a(k)).or_else(|| ppr_attr(srcs, lvl, k));
            let pk = |n: &str| ppr.and_then(|x| x.kid(n)).or_else(|| ppr_kid(srcs, lvl, n));
            let emu = |k: &str| pa(k).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0) / EMU_PER_PT;
            // The first bullet setting found (the paragraph's own, else the inherited one) decides.
            let bullet_el = ppr
                .and_then(|x| x.kids.iter().find(|k| k.name.starts_with("a:bu") && k.name != "a:buClr" && k.name != "a:buSzPct" && k.name != "a:buFont"))
                .or_else(|| {
                    srcs.iter().find_map(|s| {
                        lvl_el(*s, lvl)?.kids.iter().find(|k| matches!(k.name.as_str(), "a:buNone" | "a:buChar" | "a:buAutoNum"))
                    })
                });
            let bullet = match bullet_el {
                Some(b) if b.name == "a:buChar" => Some(b.a("char").unwrap_or("•").to_string()),
                Some(b) if b.name == "a:buAutoNum" => Some("•".to_string()),
                _ => None,
            };
            let space = |name: &str| -> (f32, bool) {
                match pk(name) {
                    Some(s) => match (s.kid("a:spcPts"), s.kid("a:spcPct")) {
                        (Some(p), _) => (p.num("val").unwrap_or(0.0) / 100.0, false),
                        (_, Some(p)) => (p.num("val").unwrap_or(0.0) / 100000.0, true),
                        _ => (0.0, false),
                    },
                    None => (0.0, false),
                }
            };
            let (mut line_factor, mut line_abs) = (1.0, None);
            if let Some(l) = pk("a:lnSpc") {
                if let Some(p) = l.kid("a:spcPct") {
                    line_factor = p.num("val").unwrap_or(100000.0) / 100000.0;
                } else if let Some(p) = l.kid("a:spcPts") {
                    line_abs = Some(p.num("val").unwrap_or(0.0) / 100.0);
                }
            }
            let end_size = self.run_style(p.kid("a:endParaRPr"), srcs, lvl, scale, &font_ref).size;
            let mut words: Vec<Word> = Vec::new();
            let mut pending = false;
            for kid in &p.kids {
                let (rpr, text) = match kid.name.as_str() {
                    "a:r" | "a:fld" => (kid.kid("a:rPr"), kid.kid("a:t").map(|t| t.text.clone()).unwrap_or_default()),
                    "a:br" => (kid.kid("a:rPr"), "\n".to_string()),
                    _ => continue,
                };
                styles.push(self.run_style(rpr, srcs, lvl, scale, &font_ref));
                let style = styles.len() - 1;
                let mut word = String::new();
                let mut flush = |word: &mut String, words: &mut Vec<Word>, pending: &mut bool| {
                    if !word.is_empty() {
                        words.push(Word { text: std::mem::take(word), style, space: *pending && !words.is_empty(), brk: false });
                        *pending = false;
                    }
                };
                for ch in text.chars() {
                    if ch == '\n' || ch == '\u{b}' {
                        flush(&mut word, &mut words, &mut pending);
                        words.push(Word { text: String::new(), style, space: false, brk: true });
                        pending = false;
                    } else if ch.is_whitespace() {
                        flush(&mut word, &mut words, &mut pending);
                        pending = true;
                    } else {
                        word.push(ch);
                    }
                }
                flush(&mut word, &mut words, &mut pending);
            }
            paras.push(Para {
                words,
                algn: pa("algn").unwrap_or("l").to_string(),
                marl: emu("marL"),
                indent: emu("indent"),
                bullet,
                before: space("a:spcBef"),
                after: space("a:spcAft"),
                line_factor,
                line_abs,
                end_size,
            });
        }
        if paras.iter().all(|p| p.words.is_empty()) {
            return String::new();
        }

        // 2. measure every word once
        let keys: Vec<MKey> = paras
            .iter()
            .flat_map(|p| p.words.iter())
            .map(|wd| {
                let s = &styles[wd.style];
                (wd.text.clone(), (s.size * 10.0).round() as u32, s.bold as u8 | (s.italic as u8) << 1, s.font.clone())
            })
            .collect();
        let widths = self.measure(&keys);

        // 3. break into lines, place them
        struct Line {
            words: Vec<usize>, // indexes into the paragraph's words
            top: f32,
            height: f32,
            size: f32,
            left: f32,
        }
        let mut placed: Vec<(usize, Vec<Line>)> = Vec::new();
        let mut total = 0.0_f32;
        let mut cursor = 0usize;
        for (pi, p) in paras.iter().enumerate() {
            let first_size = p.words.first().map_or(p.end_size, |wd| styles[wd.style].size);
            if pi > 0 {
                total += if p.before.1 { p.before.0 * first_size * 1.2 } else { p.before.0 };
            }
            let first_left = if p.bullet.is_some() { p.marl } else { p.marl + p.indent };
            let mut lines: Vec<Vec<usize>> = vec![Vec::new()];
            let mut used = 0.0_f32;
            for (i, wd) in p.words.iter().enumerate() {
                let width = widths[cursor + i];
                if wd.brk {
                    lines.push(Vec::new());
                    used = 0.0;
                    continue;
                }
                let line_no = lines.len() - 1;
                let room = inner_w - if line_no == 0 { first_left } else { p.marl };
                let gap = if lines[line_no].is_empty() || !wd.space { 0.0 } else { styles[wd.style].size * 0.28 };
                if wrap && !lines[line_no].is_empty() && used + gap + width > room {
                    lines.push(vec![i]);
                    used = width;
                } else {
                    lines[line_no].push(i);
                    used += gap + width;
                }
            }
            let mut out = Vec::new();
            for (n, ws) in lines.into_iter().enumerate() {
                let size = ws.iter().map(|&i| styles[p.words[i].style].size).fold(0.0_f32, f32::max);
                let size = if size > 0.0 { size } else { p.end_size };
                let height = p.line_abs.unwrap_or(size * 1.2 * p.line_factor);
                out.push(Line { words: ws, top: total, height, size, left: if n == 0 { first_left } else { p.marl } });
                total += height;
            }
            total += if p.after.1 { p.after.0 * first_size * 1.2 } else { p.after.0 };
            cursor += p.words.len();
            placed.push((pi, out));
        }
        let y0 = match anchor {
            "ctr" => ti + ((h - ti - bi) - total) / 2.0,
            "b" => h - bi - total,
            _ => ti,
        };

        // 4. write the SVG text
        let mut svg = String::new();
        let mut cursor = 0usize;
        for (pi, lines) in &placed {
            let p = &paras[*pi];
            for (n, line) in lines.iter().enumerate() {
                if line.words.is_empty() {
                    continue;
                }
                let baseline = y0 + line.top + line.height * 0.5 + line.size * 0.33;
                let (x, anchor_attr) = match p.algn.as_str() {
                    "ctr" => (li + (line.left + inner_w) / 2.0, "middle"),
                    "r" => (li + inner_w, "end"),
                    _ => (li + line.left, "start"),
                };
                let tspans = |svg: &mut String, items: &[usize]| {
                    for (k, &i) in items.iter().enumerate() {
                        let wd = &p.words[i];
                        let s = &styles[wd.style];
                        let lead = if k > 0 && wd.space { " " } else { "" };
                        let mut deco = String::new();
                        if s.underline {
                            deco.push_str("underline ");
                        }
                        if s.strike {
                            deco.push_str("line-through");
                        }
                        svg.push_str(&format!(
                            r#"<tspan font-family="{}" font-size="{}" fill="{}" fill-opacity="{}"{}{}{}>{}{}</tspan>"#,
                            family_attr(&s.font),
                            s.size,
                            s.color,
                            s.alpha,
                            if s.bold { r#" font-weight="bold""# } else { "" },
                            if s.italic { r#" font-style="italic""# } else { "" },
                            if deco.is_empty() { String::new() } else { format!(r#" text-decoration="{}""#, deco.trim()) },
                            lead,
                            esc(&wd.text)
                        ));
                    }
                };
                if n == 0 {
                    if let Some(bullet) = &p.bullet {
                        let s = &styles[p.words[line.words[0]].style];
                        svg.push_str(&format!(
                            r#"<text x="{}" y="{baseline}" font-family="{}" font-size="{}" fill="{}" fill-opacity="{}">{}</text>"#,
                            li + p.marl + p.indent,
                            family_attr(&s.font),
                            s.size,
                            s.color,
                            s.alpha,
                            esc(bullet)
                        ));
                    }
                }
                svg.push_str(&format!(r#"<text x="{x}" y="{baseline}" text-anchor="{anchor_attr}" xml:space="preserve">"#));
                tspans(&mut svg, &line.words);
                svg.push_str("</text>");
            }
            cursor += p.words.len();
        }
        let _ = cursor;
        svg
    }
}

// ---------------------------------------------------------------------------------------------------------------
// One slide -> SVG -> picture
// ---------------------------------------------------------------------------------------------------------------

fn slide_names(pkg: &Pkg) -> Vec<String> {
    let mut names: Vec<(u32, String)> = pkg
        .zip
        .file_names()
        .filter_map(|n| {
            let num = n.strip_prefix("ppt/slides/slide")?.strip_suffix(".xml")?.parse::<u32>().ok()?;
            Some((num, n.to_string()))
        })
        .collect();
    names.sort();
    names.into_iter().map(|(_, n)| n).collect()
}

fn build_svg(path: &Path, index: usize) -> Option<(String, f32, f32)> {
    let mut pkg = Pkg { zip: zip::ZipArchive::new(File::open(path).ok()?).ok()? };
    let names = slide_names(&pkg);
    let slide_name = names.get(index)?.clone();

    let pres = pkg.xml("ppt/presentation.xml")?;
    let size = pres.kid("p:sldSz")?;
    let (w, h) = (size.num("cx")? / EMU_PER_PT, size.num("cy")? / EMU_PER_PT);
    if w < 1.0 || h < 1.0 {
        return None;
    }

    let slide = pkg.part(&slide_name)?;
    let layout_name = rel_of_type(&slide.rels, "/slideLayout")?.to_string();
    let layout = pkg.part(&layout_name)?;
    let master_name = rel_of_type(&layout.rels, "/slideMaster")?.to_string();
    let master = pkg.part(&master_name)?;
    let theme_root = rel_of_type(&master.rels, "/theme").map(str::to_string).and_then(|t| pkg.xml(&t));
    let theme = load_theme(theme_root.as_ref());

    let mut map: HashMap<String, String> = [("bg1", "lt1"), ("tx1", "dk1"), ("bg2", "lt2"), ("tx2", "dk2")]
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
    if let Some(cm) = master.root.kid("p:clrMap") {
        for (k, v) in &cm.attrs {
            map.insert(k.clone(), v.clone());
        }
    }
    // A layout (dark title layouts do this) or the slide itself may remap the colours: bg1 -> dk1, tx1 -> lt1 ...
    for part in [&layout, &slide] {
        if let Some(over) = part.root.at(&["p:clrMapOvr", "a:overrideClrMapping"]) {
            for (k, v) in &over.attrs {
                map.insert(k.clone(), v.clone());
            }
        }
    }
    let mut b = Builder {
        pkg,
        colors: Colors { theme: &theme, map },
        theme: &theme,
        defs: String::new(),
        body: String::new(),
        ids: 0,
        images: HashMap::new(),
        widths: HashMap::new(),
    };

    // Background: the slide's, else the layout's, else the master's.
    let mut background = Paint::Solid("#ffffff".into(), 1.0);
    for part in [&slide, &layout, &master] {
        if let Some(bg) = part.root.at(&["p:cSld", "p:bg"]) {
            let found = match bg.kid("p:bgPr") {
                Some(pr) => b.paint_in(pr),
                None => bg.kid("p:bgRef").and_then(|r| b.colors.of(r)).map(|(c, a)| Paint::Solid(c, a)),
            };
            if let Some(found) = found {
                background = found;
                break;
            }
        }
    }
    match &background {
        Paint::Blip(rid) => {
            // (the picture's relationship belongs to the part that holds the background; look in all three)
            let target = [&slide, &layout, &master].iter().find_map(|p| p.rels.get(rid).map(|(_, t)| t.clone()));
            if let Some(uri) = target.and_then(|t| b.image_uri(&t)) {
                b.body.push_str(&format!(r#"<image width="{w}" height="{h}" preserveAspectRatio="none" href="{uri}"/>"#));
            }
        }
        other => {
            let fill = other.fill_attr();
            b.body.push_str(&format!(r#"<rect width="{w}" height="{h}"{fill}/>"#));
        }
    }

    let hide_layout_shapes = slide.root.a("showMasterSp") == Some("0");
    let hide_master_shapes = hide_layout_shapes || layout.root.a("showMasterSp") == Some("0");
    if !hide_master_shapes {
        if let Some(tree) = master.root.at(&["p:cSld", "p:spTree"]) {
            b.draw_tree(tree, &master.rels, None);
        }
    }
    if !hide_layout_shapes {
        if let Some(tree) = layout.root.at(&["p:cSld", "p:spTree"]) {
            b.draw_tree(tree, &layout.rels, None);
        }
    }
    let deck = Deck { layout: &layout.root, master: &master.root };
    if let Some(tree) = slide.root.at(&["p:cSld", "p:spTree"]) {
        b.draw_tree(tree, &slide.rels, Some(&deck));
    }

    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}"><defs>{}</defs>{}</svg>"#,
        b.defs, b.body
    );
    Some((svg, w, h))
}

/// The size of the slides in points (width, height), from the presentation's `sldSz`.
pub fn slide_size(path: &Path) -> Option<(f32, f32)> {
    let mut pkg = Pkg { zip: zip::ZipArchive::new(File::open(path).ok()?).ok()? };
    let pres = pkg.xml("ppt/presentation.xml")?;
    let size = pres.kid("p:sldSz")?;
    let (w, h) = (size.num("cx")? / EMU_PER_PT, size.num("cy")? / EMU_PER_PT);
    (w >= 1.0 && h >= 1.0).then_some((w, h))
}

/// The slide drawn `px` pixels wide, and its size in points.
fn render_slide(path: &Path, index: usize, px: u32) -> Option<(ColorImage, Vec2)> {
    let (svg, w, h) = build_svg(path, index)?;
    let mut options = usvg::Options::default();
    options.fontdb = fontdb();
    let tree = usvg::Tree::from_str(&svg, &options).ok()?;
    let scale = px as f32 / w;
    let (pw, ph) = (px, (h * scale).ceil() as u32);
    if pw == 0 || ph == 0 || (pw as u64) * (ph as u64) > 40_000_000 {
        return None;
    }
    let mut pixmap = resvg::tiny_skia::Pixmap::new(pw, ph)?;
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    Some((ColorImage::from_rgba_premultiplied([pw as usize, ph as usize], pixmap.data()), vec2(w, h)))
}

// ---------------------------------------------------------------------------------------------------------------
// The viewer's side: pictures made on a worker thread
// ---------------------------------------------------------------------------------------------------------------

type Key = (usize, u32); // (slide index, width in pixels)
type Done = Vec<(Key, Option<(ColorImage, Vec2)>)>;

struct Job {
    key: Key,
    ctx: egui::Context,
}

pub struct Renderer {
    path: PathBuf,
    shared: Arc<Mutex<Done>>,
    tx: Option<mpsc::Sender<Job>>,
    ready: HashMap<Key, (TextureHandle, Vec2)>,
    pending: HashSet<Key>,
    failed: HashSet<Key>,
}

impl Renderer {
    pub fn new(path: PathBuf) -> Self {
        Self { path, shared: Arc::default(), tx: None, ready: HashMap::new(), pending: HashSet::new(), failed: HashSet::new() }
    }

    /// Turn the pictures the worker has finished into textures. Call once per frame.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let done = std::mem::take(&mut *self.shared.lock().unwrap_or_else(|e| e.into_inner()));
        for (key, result) in done {
            self.pending.remove(&key);
            match result {
                Some((image, size)) => {
                    let texture = ctx.load_texture(format!("slide-{}-{}", key.0, key.1), image, TextureOptions::LINEAR);
                    self.ready.insert(key, (texture, size));
                }
                None => {
                    self.failed.insert(key);
                }
            }
        }
    }

    pub fn get(&self, index: usize, px: u32) -> Option<(TextureHandle, Vec2)> {
        self.ready.get(&(index, px)).cloned()
    }

    /// Ask for a slide's picture (does nothing if it is ready, on its way, or could not be made).
    pub fn request(&mut self, ctx: &egui::Context, index: usize, px: u32) {
        let key = (index, px);
        if self.ready.contains_key(&key) || self.pending.contains(&key) || self.failed.contains(&key) {
            return;
        }
        if self.ready.len() > 8 {
            self.ready.retain(|k, _| k.1 == px && k.0.abs_diff(index) <= 2);
        }
        if self.tx.is_none() {
            let (tx, rx) = mpsc::channel::<Job>();
            let (shared, path) = (self.shared.clone(), self.path.clone());
            std::thread::spawn(move || {
                for job in rx {
                    // A slide that crashes the converter only loses its picture, never the window.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render_slide(&path, job.key.0, job.key.1)))
                        .ok()
                        .flatten();
                    shared.lock().unwrap_or_else(|e| e.into_inner()).push((job.key, result));
                    job.ctx.request_repaint();
                }
            });
            self.tx = Some(tx);
        }
        if let Some(tx) = &self.tx {
            if tx.send(Job { key, ctx: ctx.clone() }).is_ok() {
                self.pending.insert(key);
            } else {
                self.failed.insert(key);
            }
        }
    }
}
