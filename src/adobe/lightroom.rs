//! Lightroom and Camera Raw files, read by our own small parsers (no Adobe software needed):
//!   * `.xmp`        Camera Raw presets / Lightroom develop settings (`crs:` attributes) and ordinary XMP sidecars
//!   * `.lrtemplate` Lightroom Classic presets (a Lua table: develop, export, metadata, print ... templates)
//!   * `.lrcat`      Lightroom Classic catalogs (SQLite): a summary in the Inspector, the tables in the browser
//!   * DNG / RAW     the Camera Raw settings stored in a raw file's XMP (see `camera.rs`)

use std::collections::BTreeMap;

use super::Side;
use crate::{db, icons};

// ------------------------------------------------------------------------------------------
// Camera Raw settings (crs:)
// ------------------------------------------------------------------------------------------

#[derive(Default, Clone)]
pub struct Crs {
    pub name: Option<String>,
    pub group: Option<String>,
    pub preset_type: Option<String>,
    pub process_version: Option<String>,
    pub profile: Option<String>,
    /// (group, label, value) in display order.
    pub rows: Vec<(&'static str, String, String)>,
    pub rating: Option<String>,
    pub label: Option<String>,
    pub keywords: Vec<String>,
    pub creator_tool: Option<String>,
    /// The XMP looks like Camera Raw / Lightroom develop data.
    pub has_develop: bool,
}

const GROUP_ORDER: &[&str] = &[
    "Basic", "Tone curve", "Color mixer", "Color grading", "Detail", "Lens corrections", "Transform", "Effects",
    "Calibration", "Crop", "Masks & local adjustments", "Preset", "Other",
];

fn group_of(key: &str) -> &'static str {
    let k = key;
    let starts = |p: &[&str]| p.iter().any(|x| k.starts_with(x));
    if starts(&["PresetType", "Name", "Group", "UUID", "Supports", "Cluster", "ProcessVersion", "Version", "CameraModelRestriction", "HasSettings", "RequiresRGB", "LookTable", "RGBTable", "Table_", "ToolkitVersion", "Look"]) {
        "Preset"
    } else if starts(&["ToneCurve", "Parametric"]) {
        "Tone curve"
    } else if starts(&["HueAdjustment", "SaturationAdjustment", "LuminanceAdjustment", "ConvertToGrayscale", "GrayMixer", "EnableColorAdjustments"]) {
        "Color mixer"
    } else if starts(&["SplitToning", "ColorGrade"]) {
        "Color grading"
    } else if starts(&["Sharpness", "SharpenRadius", "SharpenDetail", "SharpenEdgeMasking", "LuminanceSmoothing", "LuminanceNoise", "ColorNoise", "EnableDetail"]) {
        "Detail"
    } else if starts(&["LensProfile", "AutoLateralCA", "LensManual", "Defringe", "VignetteAmount", "VignetteMidpoint", "EnableLensCorrections", "ChromaticAberration"]) {
        "Lens corrections"
    } else if starts(&["Perspective", "UprightVersion", "Upright", "AutoPerspective"]) {
        "Transform"
    } else if starts(&["PostCropVignette", "Grain"]) {
        "Effects"
    } else if starts(&["CameraProfile", "ShadowTint", "RedHue", "RedSaturation", "GreenHue", "GreenSaturation", "BlueHue", "BlueSaturation", "EnableCalibration"]) {
        "Calibration"
    } else if starts(&["Crop", "HasCrop", "OverrideLook"]) {
        "Crop"
    } else if starts(&["MaskGroupBased", "GradientBased", "PaintBased", "CircularGradient", "RetouchAreas", "RedEye", "Correction"]) {
        "Masks & local adjustments"
    } else if starts(&["Temperature", "Tint", "Exposure", "Contrast", "Highlights", "Shadows", "Whites", "Blacks", "Texture", "Clarity", "Dehaze", "Vibrance", "Saturation", "WhiteBalance", "IncrementalTemperature", "IncrementalTint", "AutoExposure", "AutoContrast", "AutoBrightness", "AutoShadows", "Brightness", "Defaults"]) {
        "Basic"
    } else {
        "Other"
    }
}

/// "Exposure2012" -> "Exposure", "HueAdjustmentRed" -> "Hue Adjustment Red", "ToneCurvePV2012Red" -> "Tone Curve Red".
fn label_of(key: &str) -> String {
    let mut k = key.to_string();
    for junk in ["PV2012", "PV2010", "2012", "2010"] {
        k = k.replace(junk, "");
    }
    let mut out = String::new();
    let mut prev_lower = false;
    for c in k.chars() {
        if c.is_ascii_uppercase() && prev_lower {
            out.push(' ');
        }
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        out.push(c);
    }
    out
}

fn short(v: &str) -> String {
    let v = v.trim();
    if v.len() > 90 {
        let cut: String = v.chars().take(80).collect();
        format!("{cut}… ({} chars)", v.len())
    } else {
        v.to_string()
    }
}

fn unescape(s: &str) -> String {
    s.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'")
}

/// The text of the `<rdf:li>` items inside the element `<tag>...</tag>` (Seq / Bag / Alt), or its plain text.
fn element_values(xml: &str, tag: &str) -> Option<Vec<String>> {
    let open = format!("<{tag}");
    let start = xml.find(&open)?;
    let after = &xml[start + open.len()..];
    // `<crs:Name>` or `<crs:Name rdf:parseType=...>`; a self-closing `<crs:Name/>` has no value.
    let gt = after.find('>')?;
    if after[..gt].ends_with('/') {
        return None;
    }
    let inner_start = start + open.len() + gt + 1;
    let close = format!("</{tag}>");
    let end = xml[inner_start..].find(&close)? + inner_start;
    let inner = &xml[inner_start..end];
    if inner.contains("<rdf:li") {
        let mut out = Vec::new();
        let mut rest = inner;
        while let Some(i) = rest.find("<rdf:li") {
            let r = &rest[i..];
            let Some(g) = r.find('>') else { break };
            if r[..g].ends_with('/') {
                rest = &r[g..];
                continue;
            }
            let Some(e) = r.find("</rdf:li>") else { break };
            let text = r[g + 1..e].trim();
            if !text.is_empty() && !text.starts_with('<') {
                out.push(unescape(text));
            }
            rest = &r[e + 9..];
        }
        Some(out)
    } else {
        let t = inner.trim();
        (!t.is_empty() && !t.starts_with('<')).then(|| vec![unescape(t)])
    }
}

fn first_attr_or_element(xml: &str, tag: &str) -> Option<String> {
    let pat = format!("{tag}=\"");
    if let Some(i) = xml.find(&pat) {
        let r = &xml[i + pat.len()..];
        return r.find('"').map(|e| unescape(&r[..e]));
    }
    element_values(xml, tag).and_then(|v| v.into_iter().next())
}

pub fn parse_xmp(bytes: &[u8]) -> Crs {
    let xml = String::from_utf8_lossy(bytes);
    let xml: &str = &xml;
    let mut out = Crs::default();
    out.creator_tool = first_attr_or_element(xml, "xmp:CreatorTool");
    out.rating = first_attr_or_element(xml, "xmp:Rating").filter(|r| r != "0");
    out.label = first_attr_or_element(xml, "xmp:Label");
    if let Some(k) = element_values(xml, "dc:subject") {
        out.keywords = k;
    }

    // Attributes: crs:Key="value"
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    let mut at = 0;
    while let Some(i) = xml[at..].find("crs:") {
        let s = at + i + 4;
        let rest = &xml[s..];
        let name_end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
        let name = &rest[..name_end];
        let after = &rest[name_end..];
        if !name.is_empty() && after.starts_with("=\"") {
            if let Some(e) = after[2..].find('"') {
                found.entry(name.to_string()).or_insert_with(|| unescape(&after[2..2 + e]));
            }
            at = s + name_end;
        } else if !name.is_empty() && (after.starts_with('>') || after.starts_with(' ')) && xml[..at + i].ends_with('<') {
            // Element form: <crs:Name>value</crs:Name> (lists, tone curves, localized names).
            let tag = format!("crs:{name}");
            if let Some(vals) = element_values(xml, &tag) {
                let v = if name.starts_with("ToneCurve") {
                    format!("{} points", vals.len())
                } else if vals.len() > 1 {
                    vals.join(", ")
                } else {
                    vals.into_iter().next().unwrap_or_default()
                };
                found.entry(name.to_string()).or_insert(v);
            }
            at = s + name_end;
        } else {
            at = s + name_end.max(1);
        }
    }
    // Local adjustments live in nested elements: count them.
    for tag in ["MaskGroupBasedCorrections", "GradientBasedCorrections", "PaintBasedCorrections", "CircularGradientBasedCorrections"] {
        let key = format!("crs:{tag}");
        if let Some(vals) = element_values(xml, &key) {
            found.entry(tag.to_string()).or_insert_with(|| format!("{} item(s)", vals.len().max(1)));
        } else if xml.contains(&format!("<{key}>")) {
            found.entry(tag.to_string()).or_insert_with(|| "yes".to_string());
        }
    }

    out.name = found.remove("Name").or_else(|| first_attr_or_element(xml, "crs:Name"));
    out.group = found.remove("Group").or_else(|| first_attr_or_element(xml, "crs:Group"));
    out.preset_type = found.get("PresetType").cloned();
    out.process_version = found.get("ProcessVersion").cloned();
    out.profile = found.get("CameraProfile").cloned();
    out.has_develop = !found.is_empty();

    let mut rows: Vec<(&'static str, String, String)> = Vec::new();
    for (k, v) in &found {
        if matches!(k.as_str(), "UUID" | "Version" | "ToolkitVersion") {
            continue;
        }
        let v = if v.len() > 200 && v.chars().all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c)) {
            format!("(table, {} bytes)", v.len() * 3 / 4)
        } else {
            short(v)
        };
        rows.push((group_of(k), label_of(k), v));
    }
    rows.sort_by_key(|(g, _, _)| GROUP_ORDER.iter().position(|x| x == g).unwrap_or(99));
    out.rows = rows;
    out
}

/// Add the settings of `crs` to the Inspector.
pub fn crs_rows(side: &mut Side, crs: &Crs, with_preset_header: bool) {
    if with_preset_header {
        side.heading("Preset");
        if let Some(n) = &crs.name {
            side.kv("Name", n.clone());
        }
        if let Some(g) = &crs.group {
            side.kv("Group", g.clone());
        }
        if let Some(t) = &crs.preset_type {
            side.kv("Type", t.clone());
        }
    }
    if let Some(p) = &crs.process_version {
        side.kv("Process version", p.clone());
    }
    if let Some(p) = &crs.profile {
        side.kv("Camera profile", p.clone());
    }
    if crs.rows.is_empty() {
        return;
    }
    let mut group = "";
    let mut count = 0;
    for (g, label, value) in &crs.rows {
        if *g == "Preset" {
            continue;
        }
        if *g != group {
            let n = crs.rows.iter().filter(|(x, _, _)| x == g).count();
            side.heading(format!("{g} ({n})"));
            group = g;
        }
        side.kv(label, value.clone());
        count += 1;
    }
    if count == 0 {
        side.item(icons::WARNING, "This preset stores no develop settings (it may only set a profile or look).");
    }
}

pub fn xmp_side(bytes: &[u8]) -> Option<Side> {
    let crs = parse_xmp(bytes);
    let mut side = Side { open: true, ..Side::default() };
    if crs.has_develop {
        let is_preset = crs.preset_type.is_some() || crs.name.is_some();
        side.heading(if is_preset { "Camera Raw preset" } else { "Camera Raw settings" });
        if let Some(t) = &crs.creator_tool {
            side.kv("Created with", super::xmp::short_tool(t));
        }
        crs_rows(&mut side, &crs, is_preset);
    } else if crs.rating.is_some() || crs.label.is_some() || !crs.keywords.is_empty() {
        side.heading("Photo info (XMP sidecar)");
        if let Some(t) = &crs.creator_tool {
            side.kv("Created with", super::xmp::short_tool(t));
        }
    } else {
        return None;
    }
    if let Some(r) = &crs.rating {
        side.kv("Rating", format!("{r} / 5"));
    }
    if let Some(l) = &crs.label {
        side.kv("Color label", l.clone());
    }
    if !crs.keywords.is_empty() {
        side.heading(format!("Keywords ({})", crs.keywords.len()));
        for k in crs.keywords.iter().take(200) {
            side.item(icons::FILE_TEXT, k.clone());
        }
    }
    Some(side)
}

// ------------------------------------------------------------------------------------------
// .lrtemplate (a Lua table)
// ------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Lua {
    Str(String),
    Num(String),
    Bool(bool),
    Nil,
    Table(Vec<(Option<String>, Lua)>),
}

impl Lua {
    fn get(&self, key: &str) -> Option<&Lua> {
        match self {
            Lua::Table(items) => items.iter().find(|(k, _)| k.as_deref() == Some(key)).map(|(_, v)| v),
            _ => None,
        }
    }
    fn text(&self) -> Option<String> {
        match self {
            Lua::Str(s) | Lua::Num(s) => Some(s.clone()),
            Lua::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }
}

struct LuaParser<'a> {
    b: &'a [u8],
    p: usize,
    depth: u32,
}

impl<'a> LuaParser<'a> {
    fn ws(&mut self) {
        loop {
            while self.p < self.b.len() && self.b[self.p].is_ascii_whitespace() {
                self.p += 1;
            }
            if self.b[self.p.min(self.b.len())..].starts_with(b"--") {
                while self.p < self.b.len() && self.b[self.p] != b'\n' {
                    self.p += 1;
                }
            } else {
                break;
            }
        }
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.p).copied()
    }
    fn string(&mut self) -> Option<String> {
        let q = self.peek()?;
        self.p += 1;
        let mut out = Vec::new();
        while let Some(c) = self.peek() {
            self.p += 1;
            if c == q {
                return Some(String::from_utf8_lossy(&out).into_owned());
            }
            if c == b'\\' {
                let n = self.peek()?;
                self.p += 1;
                out.push(match n {
                    b'n' => b'\n',
                    b't' => b'\t',
                    b'r' => b'\r',
                    other => other,
                });
            } else {
                out.push(c);
            }
        }
        None
    }
    fn ident(&mut self) -> String {
        let s = self.p;
        while self.p < self.b.len() && (self.b[self.p].is_ascii_alphanumeric() || self.b[self.p] == b'_' || self.b[self.p] == b'.' || self.b[self.p] == b'-' || self.b[self.p] == b'+') {
            self.p += 1;
        }
        String::from_utf8_lossy(&self.b[s..self.p]).into_owned()
    }
    fn value(&mut self) -> Option<Lua> {
        self.ws();
        match self.peek()? {
            b'{' => {
                self.depth += 1;
                if self.depth > 24 {
                    return None;
                }
                self.p += 1;
                let mut items = Vec::new();
                loop {
                    self.ws();
                    match self.peek()? {
                        b'}' => {
                            self.p += 1;
                            break;
                        }
                        b',' | b';' => {
                            self.p += 1;
                        }
                        b'[' => {
                            self.p += 1;
                            self.ws();
                            let key = if matches!(self.peek(), Some(b'"') | Some(b'\'')) { self.string()? } else { self.ident() };
                            self.ws();
                            if self.peek()? != b']' {
                                return None;
                            }
                            self.p += 1;
                            self.ws();
                            if self.peek()? != b'=' {
                                return None;
                            }
                            self.p += 1;
                            let v = self.value()?;
                            items.push((Some(key), v));
                        }
                        _ => {
                            // `name = value` or a positional value.
                            let save = self.p;
                            let c = self.peek()?;
                            if c.is_ascii_alphabetic() || c == b'_' {
                                let id = self.ident();
                                self.ws();
                                if self.peek() == Some(b'=') {
                                    self.p += 1;
                                    let v = self.value()?;
                                    items.push((Some(id), v));
                                    continue;
                                }
                                self.p = save;
                            }
                            let v = self.value()?;
                            items.push((None, v));
                        }
                    }
                }
                self.depth -= 1;
                Some(Lua::Table(items))
            }
            b'"' | b'\'' => self.string().map(Lua::Str),
            _ => {
                let id = self.ident();
                if id.is_empty() {
                    return None;
                }
                Some(match id.as_str() {
                    "true" => Lua::Bool(true),
                    "false" => Lua::Bool(false),
                    "nil" => Lua::Nil,
                    _ => Lua::Num(id),
                })
            }
        }
    }
}

pub fn parse_lua(text: &str) -> Option<Lua> {
    let mut p = LuaParser { b: text.as_bytes(), p: 0, depth: 0 };
    p.ws();
    // `s = { ... }` (the template is assigned to a variable) or a bare table.
    let save = p.p;
    let id = p.ident();
    p.ws();
    if !id.is_empty() && p.peek() == Some(b'=') {
        p.p += 1;
    } else {
        p.p = save;
    }
    p.value()
}

fn lua_scalar(v: &Lua) -> String {
    match v {
        Lua::Table(items) => {
            let scalars: Vec<String> = items.iter().filter_map(|(_, v)| v.text()).take(8).collect();
            if items.iter().all(|(_, v)| v.text().is_some()) && !items.is_empty() {
                if items.len() > 8 {
                    format!("{}, … ({} values)", scalars.join(", "), items.len())
                } else {
                    scalars.join(", ")
                }
            } else {
                format!("{} item(s)", items.len())
            }
        }
        Lua::Nil => "nil".into(),
        other => short(&other.text().unwrap_or_default()),
    }
}

pub fn lrtemplate_side(bytes: &[u8]) -> Option<Side> {
    let text = String::from_utf8_lossy(bytes);
    let root = parse_lua(&text)?;
    let mut side = Side { open: true, ..Side::default() };
    let title = root.get("title").and_then(|t| t.text());
    let kind = root.get("type").and_then(|t| t.text()).unwrap_or_else(|| "Template".into());
    side.heading(format!("Lightroom {kind} preset"));
    if let Some(t) = title {
        side.kv("Name", t);
    }
    if let Some(n) = root.get("internalName").and_then(|t| t.text()) {
        side.kv("Internal name", n);
    }
    side.kv("Type", kind.clone());
    if let Some(v) = root.get("version").and_then(|t| t.text()) {
        side.kv("Template version", v);
    }
    let value = root.get("value");
    if let Some(v) = value.and_then(|v| v.get("uuid")).and_then(|u| u.text()) {
        side.kv("UUID", v);
    }
    // Develop presets keep their adjustments in value.settings; other types list value's own entries.
    let settings = value.and_then(|v| v.get("settings")).or(value);
    if let Some(Lua::Table(items)) = settings {
        let mut crs = Crs::default();
        let mut other: Vec<(String, String)> = Vec::new();
        for (k, v) in items {
            let Some(k) = k else { continue };
            if k == "settings" || k == "uuid" {
                continue;
            }
            if kind.eq_ignore_ascii_case("Develop") {
                let shown = if k.starts_with("ToneCurve") && matches!(v, Lua::Table(_)) {
                    if let Lua::Table(pts) = v { format!("{} values", pts.len()) } else { String::new() }
                } else {
                    lua_scalar(v)
                };
                crs.rows.push((group_of(k), label_of(k), shown));
            } else {
                other.push((k.clone(), lua_scalar(v)));
            }
        }
        if !crs.rows.is_empty() {
            crs.rows.sort_by_key(|(g, _, _)| GROUP_ORDER.iter().position(|x| x == g).unwrap_or(99));
            if let Some((_, _, v)) = crs.rows.iter().find(|(_, l, _)| l == "Process Version") {
                crs.process_version = Some(v.clone());
            }
            crs_rows(&mut side, &crs, false);
        }
        if !other.is_empty() {
            side.heading(format!("Settings ({})", other.len()));
            for (k, v) in other.iter().take(400) {
                side.kv(&label_of(k), v.clone());
            }
        }
    }
    Some(side)
}

// ------------------------------------------------------------------------------------------
// .lrcat (SQLite)
// ------------------------------------------------------------------------------------------

fn text_of(v: &db::Value) -> Option<String> {
    match v {
        db::Value::Text(s, _) => Some(s.clone()),
        db::Value::Int(i) => Some(i.to_string()),
        db::Value::Real(r) => Some(r.to_string()),
        _ => None,
    }
}

fn int_of(v: &db::Value) -> Option<i64> {
    match v {
        db::Value::Int(i) => Some(*i),
        db::Value::Real(r) => Some(*r as i64),
        db::Value::Text(s, _) => s.trim().parse().ok(),
        _ => None,
    }
}

fn col(t: &db::Table, name: &str) -> Option<usize> {
    t.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))
}

fn top(map: &BTreeMap<String, u64>, n: usize) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = map.iter().map(|(k, c)| (k.clone(), *c)).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v.truncate(n);
    v
}

/// A summary of a Lightroom Classic catalog. Every query is optional: other versions name things differently,
/// and a table or column that isn't there is simply left out.
pub fn catalog_side(db: &db::Database) -> Side {
    let mut side = Side { open: true, ..Side::default() };
    side.heading("Lightroom Classic catalog");
    side.kv("File size", db::human_bytes(db.file_size));

    // Version information.
    db.scan_table("Adobe_variablesTable", 400, |t, r| {
        let (Some(n), Some(v)) = (col(t, "name").and_then(|i| r.values.get(i)), col(t, "value").and_then(|i| r.values.get(i))) else { return };
        if let (Some(n), Some(v)) = (text_of(n), text_of(v)) {
            match n.as_str() {
                "Adobe_DBVersion" => side.rows.push(super::SideRow::Kv("Catalog version".into(), v)),
                "AgLibraryCatalogVersion" | "catalogVersion" => side.rows.push(super::SideRow::Kv("Catalog version".into(), v)),
                _ => {}
            }
        }
    });

    // Photos.
    let cap = crate::limits::count(300_000) as u64;
    let mut formats: BTreeMap<String, u64> = BTreeMap::new();
    let mut ratings: BTreeMap<String, u64> = BTreeMap::new();
    let mut flagged = 0u64;
    let (mut first, mut last): (Option<String>, Option<String>) = (None, None);
    let photos = db.scan_table("Adobe_images", cap, |t, r| {
        if let Some(f) = col(t, "fileFormat").and_then(|i| r.values.get(i)).and_then(text_of) {
            *formats.entry(f).or_default() += 1;
        }
        if let Some(n) = col(t, "rating").and_then(|i| r.values.get(i)).and_then(int_of) {
            *ratings.entry(format!("{n} star{}", if n == 1 { "" } else { "s" })).or_default() += 1;
        }
        if col(t, "pick").and_then(|i| r.values.get(i)).and_then(int_of) == Some(1) {
            flagged += 1;
        }
        if let Some(d) = col(t, "captureTime").and_then(|i| r.values.get(i)).and_then(text_of) {
            if d.len() >= 10 && d.as_bytes()[0].is_ascii_digit() {
                let d = d[..10].to_string();
                if first.as_ref().map_or(true, |f| d < *f) {
                    first = Some(d.clone());
                }
                if last.as_ref().map_or(true, |l| d > *l) {
                    last = Some(d);
                }
            }
        }
    });
    if let Some(n) = photos {
        side.kv("Photos", n.to_string());
        if n > cap {
            side.item(icons::WARNING, format!("The statistics below use the first {cap} photos."));
        }
    }
    if let (Some(a), Some(b)) = (&first, &last) {
        side.kv("Captured", format!("{a}  →  {b}"));
    }
    if flagged > 0 {
        side.kv("Flagged picks", flagged.to_string());
    }

    // Folders.
    let mut roots: Vec<String> = Vec::new();
    let nroots = db.scan_table("AgLibraryRootFolder", 400, |t, r| {
        if let Some(p) = col(t, "absolutePath").and_then(|i| r.values.get(i)).and_then(text_of) {
            roots.push(p);
        }
    });
    let nfolders = db.scan_table("AgLibraryFolder", 0, |_, _| {});
    if let Some(n) = nfolders {
        side.kv("Folders", n.to_string());
    }
    // Collections, keywords.
    let mut collections: Vec<(String, bool)> = Vec::new();
    let ncol = db.scan_table("AgLibraryCollection", 3000, |t, r| {
        let name = col(t, "name").and_then(|i| r.values.get(i)).and_then(text_of);
        let kind = col(t, "creationId").and_then(|i| r.values.get(i)).and_then(text_of).unwrap_or_default();
        if let Some(name) = name {
            if !kind.ends_with("group") && !name.is_empty() {
                collections.push((name, kind.contains("smart")));
            }
        }
    });
    if ncol.is_some() {
        side.kv("Collections", collections.len().to_string());
    }
    let mut keywords: Vec<String> = Vec::new();
    let nkw = db.scan_table("AgLibraryKeyword", 3000, |t, r| {
        if let Some(n) = col(t, "name").and_then(|i| r.values.get(i)).and_then(text_of) {
            keywords.push(n);
        }
    });
    if let Some(n) = nkw {
        side.kv("Keywords", n.to_string());
    }
    let nvc = db.scan_table("Adobe_imageDevelopSettings", 0, |_, _| {});
    if let Some(n) = nvc {
        side.kv("Develop histories", n.to_string());
    }

    if !formats.is_empty() {
        side.heading("File formats");
        for (k, v) in top(&formats, 12) {
            side.kv(&k, v.to_string());
        }
    }
    if !ratings.is_empty() {
        side.heading("Ratings");
        for (k, v) in top(&ratings, 6) {
            side.kv(&k, v.to_string());
        }
    }
    // Cameras.
    let mut camera_names: BTreeMap<i64, String> = BTreeMap::new();
    db.scan_table("AgInternedExifCameraModel", 5000, |t, r| {
        if let (Some(id), Some(v)) = (col(t, "id_local").and_then(|i| r.values.get(i)).and_then(int_of), col(t, "value").and_then(|i| r.values.get(i)).and_then(text_of)) {
            camera_names.insert(id, v);
        }
    });
    if !camera_names.is_empty() {
        let mut cams: BTreeMap<String, u64> = BTreeMap::new();
        db.scan_table("AgHarvestedExifMetadata", cap, |t, r| {
            if let Some(id) = col(t, "cameraModelRef").and_then(|i| r.values.get(i)).and_then(int_of) {
                if let Some(n) = camera_names.get(&id) {
                    *cams.entry(n.clone()).or_default() += 1;
                }
            }
        });
        if !cams.is_empty() {
            side.heading("Cameras");
            for (k, v) in top(&cams, 10) {
                side.kv(&k, v.to_string());
            }
        }
    }
    if !roots.is_empty() {
        side.heading(format!("Root folders ({})", nroots.unwrap_or(roots.len() as u64)));
        for r in roots.iter().take(40) {
            side.item(icons::FOLDER_SIMPLE, r.clone());
        }
    }
    if !collections.is_empty() {
        side.heading(format!("Collections ({})", collections.len()));
        for (n, smart) in collections.iter().take(80) {
            side.item(icons::STACK, if *smart { format!("{n}  (smart)") } else { n.clone() });
        }
    }
    if !keywords.is_empty() {
        side.heading(format!("Keywords ({})", keywords.len()));
        keywords.sort();
        for k in keywords.iter().take(120) {
            side.item(icons::FILE_TEXT, k.clone());
        }
    }
    side.item(icons::EYE, "Read-only: the catalog is never opened for writing or locked. Use the table list to browse the raw data.");
    side
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lrtemplate_and_xmp() {
        let lua = "s = {\n\tid = \"AB-12\",\n\tinternalName = \"Warm Matte\",\n\ttitle = \"Warm Matte\",\n\ttype = \"Develop\",\n\tvalue = {\n\t\tsettings = {\n\t\t\tExposure2012 = 0.5,\n\t\t\tContrast2012 = -20,\n\t\t\tToneCurvePV2012 = { 0, 10, 255, 240, },\n\t\t\tProcessVersion = \"11.0\",\n\t\t\tVignetteAmount = -12,\n\t\t},\n\t\tuuid = \"AB-12\",\n\t},\n\tversion = 0,\n}\n";
        let side = lrtemplate_side(lua.as_bytes()).expect("parsed");
        let text: Vec<String> = side.rows.iter().map(|r| match r {
            super::super::SideRow::Heading(h) => format!("# {h}"),
            super::super::SideRow::Kv(k, v) => format!("{k}={v}"),
            _ => String::new(),
        }).collect();
        println!("{}", text.join("\n"));
        assert!(text.iter().any(|t| t == "Exposure=0.5"));
        assert!(text.iter().any(|t| t == "Name=Warm Matte"));

        let xmp = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/" crs:PresetType="Normal" crs:Cluster="" crs:UUID="X" crs:SupportsAmount="True" crs:ProcessVersion="15.4" crs:Exposure2012="+0.35" crs:Contrast2012="+12" crs:Temperature="5500" crs:HueAdjustmentRed="-10" crs:GrainAmount="20"><crs:Name><rdf:Alt><rdf:li xml:lang="x-default">Film Look</rdf:li></rdf:Alt></crs:Name><crs:Group><rdf:Alt><rdf:li xml:lang="x-default">My Presets</rdf:li></rdf:Alt></crs:Group><crs:ToneCurvePV2012><rdf:Seq><rdf:li>0, 0</rdf:li><rdf:li>128, 140</rdf:li><rdf:li>255, 255</rdf:li></rdf:Seq></crs:ToneCurvePV2012></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let c = parse_xmp(xmp.as_bytes());
        assert_eq!(c.name.as_deref(), Some("Film Look"));
        assert_eq!(c.group.as_deref(), Some("My Presets"));
        for (g, l, v) in &c.rows { println!("{g} | {l} = {v}"); }
        assert!(c.rows.iter().any(|(g, l, v)| *g == "Basic" && l == "Exposure" && v == "+0.35"));
        assert!(c.rows.iter().any(|(_, l, v)| l == "Tone Curve" && v == "3 points"));
    }
}
