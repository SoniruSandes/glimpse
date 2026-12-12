//! .torrent preview: metadata only (nothing is ever downloaded or connected to).
//!
//! Pure-std bencode parser, SHA-1 for the info hash, v1 / v2 / hybrid file lists.

use crate::content::{chip, Chip};
use crate::icons;
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, RichText, Sense};

pub const EXTS: &[&str] = &["torrent"];

const LABEL: Color32 = Color32::from_gray(150);
const VALUE: Color32 = Color32::from_gray(228);

// ---------------------------------------------------------------------------------------------
// Bencode
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Val {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Val>),
    Dict(Vec<(Vec<u8>, Val)>),
}

impl Val {
    fn get(&self, key: &str) -> Option<&Val> {
        match self {
            Val::Dict(d) => d.iter().find(|(k, _)| k == key.as_bytes()).map(|(_, v)| v),
            _ => None,
        }
    }
    fn int(&self) -> Option<i64> {
        match self {
            Val::Int(i) => Some(*i),
            _ => None,
        }
    }
    fn bytes(&self) -> Option<&[u8]> {
        match self {
            Val::Bytes(b) => Some(b),
            _ => None,
        }
    }
    fn text(&self) -> Option<String> {
        self.bytes().map(|b| String::from_utf8_lossy(b).into_owned())
    }
    fn list(&self) -> Option<&[Val]> {
        match self {
            Val::List(l) => Some(l),
            _ => None,
        }
    }
}

struct Parser<'a> {
    d: &'a [u8],
    pos: usize,
    /// Byte range of the top-level "info" value.
    info: Option<(usize, usize)>,
}

const MAX_DEPTH: usize = 64;

impl<'a> Parser<'a> {
    fn value(&mut self, depth: usize) -> Result<Val, String> {
        if depth > MAX_DEPTH {
            return Err("Nested too deeply".into());
        }
        match self.d.get(self.pos).copied() {
            Some(b'i') => {
                self.pos += 1;
                let start = self.pos;
                while self.d.get(self.pos).is_some_and(|&c| c != b'e') {
                    self.pos += 1;
                }
                let s = std::str::from_utf8(&self.d[start..self.pos]).map_err(|_| "Bad integer")?;
                let v = s.parse::<i64>().map_err(|_| "Bad integer")?;
                if self.d.get(self.pos) != Some(&b'e') {
                    return Err("Unterminated integer".into());
                }
                self.pos += 1;
                Ok(Val::Int(v))
            }
            Some(b'l') => {
                self.pos += 1;
                let mut out = Vec::new();
                while self.d.get(self.pos).ok_or("Unterminated list")? != &b'e' {
                    out.push(self.value(depth + 1)?);
                }
                self.pos += 1;
                Ok(Val::List(out))
            }
            Some(b'd') => {
                self.pos += 1;
                let mut out = Vec::new();
                while self.d.get(self.pos).ok_or("Unterminated dictionary")? != &b'e' {
                    let key = self.bytes()?;
                    let start = self.pos;
                    let v = self.value(depth + 1)?;
                    if depth == 0 && key == b"info" {
                        self.info = Some((start, self.pos));
                    }
                    out.push((key, v));
                }
                self.pos += 1;
                Ok(Val::Dict(out))
            }
            Some(c) if c.is_ascii_digit() => Ok(Val::Bytes(self.bytes()?)),
            _ => Err("Not a bencoded file".into()),
        }
    }

    fn bytes(&mut self) -> Result<Vec<u8>, String> {
        let start = self.pos;
        while self.d.get(self.pos).is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
        }
        let len: usize = std::str::from_utf8(&self.d[start..self.pos])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or("Bad string length")?;
        if self.d.get(self.pos) != Some(&b':') {
            return Err("Bad string".into());
        }
        self.pos += 1;
        let end = self.pos.checked_add(len).filter(|&e| e <= self.d.len()).ok_or("Truncated file")?;
        let v = self.d[self.pos..end].to_vec();
        self.pos = end;
        Ok(v)
    }
}

// ---------------------------------------------------------------------------------------------
// SHA-1
// ---------------------------------------------------------------------------------------------

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn pct_encode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

// ---------------------------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------------------------

pub struct TFile {
    pub path: String,
    pub size: u64,
}

pub struct Torrent {
    pub name: String,
    pub files: Vec<TFile>,
    pub multi: bool,
    pub total: u64,
    pub piece_len: u64,
    pub pieces: u64,
    pub private: bool,
    pub version: &'static str,
    pub info_hash: Option<String>,
    pub magnet: Option<String>,
    /// Tracker tiers.
    pub trackers: Vec<Vec<String>>,
    pub web_seeds: Vec<String>,
    pub nodes: Vec<String>,
    pub created_by: Option<String>,
    pub created: Option<i64>,
    pub comment: Option<String>,
    pub source: Option<String>,
    pub encoding: Option<String>,
}

fn v2_files(node: &Val, prefix: &str, out: &mut Vec<TFile>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    if let Val::Dict(d) = node {
        for (k, v) in d {
            if k.is_empty() {
                continue;
            }
            let name = String::from_utf8_lossy(k);
            let path = if prefix.is_empty() { name.into_owned() } else { format!("{prefix}/{name}") };
            if let Some(len) = v.get("").and_then(|l| l.get("length")).and_then(Val::int) {
                out.push(TFile { path, size: len.max(0) as u64 });
            } else {
                v2_files(v, &path, out, depth + 1);
            }
        }
    }
}

pub fn parse(data: &[u8]) -> Result<Torrent, String> {
    let mut p = Parser { d: data, pos: 0, info: None };
    if p.d.first() != Some(&b'd') {
        return Err("Not a torrent file".into());
    }
    let root = p.value(0)?;
    let info = root.get("info").ok_or("No \"info\" section: not a torrent file")?;
    let (s, e) = p.info.ok_or("No \"info\" section")?;
    let info_raw = &data[s..e];

    let name = info
        .get("name.utf-8")
        .or_else(|| info.get("name"))
        .and_then(Val::text)
        .unwrap_or_else(|| "(unnamed)".into());
    let piece_len = info.get("piece length").and_then(Val::int).unwrap_or(0).max(0) as u64;
    let has_v1 = info.get("pieces").is_some();
    let has_v2 = info.get("file tree").is_some();

    let mut files = Vec::new();
    let mut multi = false;
    if has_v1 {
        if let Some(list) = info.get("files").and_then(Val::list) {
            multi = true;
            for f in list {
                let size = f.get("length").and_then(Val::int).unwrap_or(0).max(0) as u64;
                let parts = f
                    .get("path.utf-8")
                    .or_else(|| f.get("path"))
                    .and_then(Val::list)
                    .map(|l| l.iter().filter_map(Val::text).collect::<Vec<_>>())
                    .unwrap_or_default();
                if f.get("attr").and_then(Val::bytes).is_some_and(|a| a.contains(&b'p')) {
                    continue; // padding file
                }
                files.push(TFile { path: parts.join("/"), size });
            }
        } else if let Some(len) = info.get("length").and_then(Val::int) {
            files.push(TFile { path: name.clone(), size: len.max(0) as u64 });
        }
    } else if let Some(tree) = info.get("file tree") {
        v2_files(tree, "", &mut files, 0);
        multi = files.len() != 1 || files.first().is_some_and(|f| f.path != name);
    }
    let total: u64 = files.iter().map(|f| f.size).sum();
    let pieces = match info.get("pieces").and_then(Val::bytes) {
        Some(b) => (b.len() / 20) as u64,
        None if piece_len > 0 => total.div_ceil(piece_len),
        None => 0,
    };
    let version = match (has_v1, has_v2) {
        (true, true) => "v1 + v2 (hybrid)",
        (false, true) => "v2",
        _ => "v1",
    };

    let info_hash = if has_v1 { Some(hex(&sha1(info_raw))) } else { None };
    let mut trackers: Vec<Vec<String>> = Vec::new();
    if let Some(tiers) = root.get("announce-list").and_then(Val::list) {
        for t in tiers {
            let tier: Vec<String> = t.list().map(|l| l.iter().filter_map(Val::text).collect()).unwrap_or_default();
            if !tier.is_empty() {
                trackers.push(tier);
            }
        }
    }
    if let Some(a) = root.get("announce").and_then(Val::text) {
        if !a.is_empty() && !trackers.iter().flatten().any(|t| *t == a) {
            trackers.insert(0, vec![a]);
        }
    }
    let magnet = info_hash.as_ref().map(|h| {
        let mut m = format!("magnet:?xt=urn:btih:{h}&dn={}", pct_encode(&name));
        for t in trackers.iter().flatten() {
            m.push_str("&tr=");
            m.push_str(&pct_encode(t));
        }
        m
    });
    let web_seeds = match root.get("url-list") {
        Some(Val::Bytes(b)) => vec![String::from_utf8_lossy(b).into_owned()],
        Some(Val::List(l)) => l.iter().filter_map(Val::text).collect(),
        _ => Vec::new(),
    };
    let nodes = root
        .get("nodes")
        .and_then(Val::list)
        .map(|l| {
            l.iter()
                .filter_map(|n| {
                    let n = n.list()?;
                    Some(format!("{}:{}", n.first()?.text()?, n.get(1)?.int()?))
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(Torrent {
        name,
        files,
        multi,
        total,
        piece_len,
        pieces,
        private: info.get("private").and_then(Val::int) == Some(1),
        version,
        info_hash,
        magnet,
        trackers,
        web_seeds,
        nodes,
        created_by: root.get("created by").and_then(Val::text).filter(|s| !s.is_empty()),
        created: root.get("creation date").and_then(Val::int),
        comment: root.get("comment.utf-8").or_else(|| root.get("comment")).and_then(Val::text).filter(|s| !s.is_empty()),
        source: info.get("source").and_then(Val::text).filter(|s| !s.is_empty()),
        encoding: root.get("encoding").and_then(Val::text).filter(|s| !s.is_empty()),
    })
}

impl Torrent {
    pub fn open(path: &std::path::Path) -> Result<Torrent, String> {
        let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
        if len > 64 * 1024 * 1024 {
            return Err("This torrent file is unusually large".into());
        }
        let data = std::fs::read(path).map_err(|e| e.to_string())?;
        parse(&data)
    }
}

// ---------------------------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------------------------

pub struct TorrentView {
    t: Torrent,
    filter: String,
}

fn size_text(n: u64) -> String {
    crate::db::human_bytes(n)
}

fn date_text(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| ts.to_string())
}

impl TorrentView {
    pub fn new(t: Torrent) -> Self {
        Self { t, filter: String::new() }
    }

    pub fn chips(&self) -> Vec<Chip> {
        let t = &self.t;
        let mut c = vec![
            chip(icons::FILES, if t.files.len() == 1 { "1 file".to_string() } else { format!("{} files", t.files.len()) }),
            chip(icons::DATABASE, size_text(t.total)),
        ];
        if t.private {
            c.push(chip(icons::LOCK, "Private"));
        }
        c
    }

    fn kv(ui: &mut egui::Ui, key: &str, value: &str, copy: bool) {
        ui.horizontal_top(|ui| {
            ui.add_sized([110.0, 18.0], egui::Label::new(RichText::new(key).size(12.5).color(LABEL)));
            // The value wraps inside the room that is left after the copy button, so the button (and the row)
            // can no longer be pushed past the right edge of the window.
            let room = (ui.available_width() - if copy { 34.0 } else { 6.0 }).max(80.0);
            ui.scope(|ui| {
                ui.set_max_width(room);
                ui.add(egui::Label::new(RichText::new(value).size(13.0).color(VALUE)).wrap());
            });
            if copy && crate::theme::icon_button(ui, icons::COPY_SIMPLE, "Copy", false, true).clicked() {
                ui.ctx().output_mut(|o| o.copied_text = value.to_string());
            }
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let t = &self.t;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            ui.label(RichText::new(icons::DATABASE).family(crate::theme::icon_family()).size(34.0).color(Color32::from_rgb(110, 200, 130)));
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add(egui::Label::new(RichText::new(&t.name).size(18.0).strong().color(Color32::WHITE)).truncate());
                ui.label(
                    RichText::new(format!(
                        "BitTorrent metadata  ·  {}  ·  {}",
                        if t.files.len() == 1 { "1 file".to_string() } else { format!("{} files", t.files.len()) },
                        size_text(t.total)
                    ))
                    .size(13.5)
                    .color(LABEL),
                );
            });
        });
        ui.add_space(6.0);
        ui.separator();

        egui::ScrollArea::vertical().id_salt("torrent_scroll").auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            if let Some(h) = &t.info_hash {
                Self::kv(ui, "Info hash", h, true);
            }
            Self::kv(ui, "Version", t.version, false);
            if t.piece_len > 0 {
                Self::kv(ui, "Pieces", &format!("{} × {}", t.pieces, size_text(t.piece_len)), false);
            }
            if t.private {
                Self::kv(ui, "Private", "Yes (no DHT / peer exchange)", false);
            }
            if let Some(ts) = t.created {
                Self::kv(ui, "Created", &date_text(ts), false);
            }
            if let Some(s) = &t.created_by {
                Self::kv(ui, "Created by", s, false);
            }
            if let Some(s) = &t.source {
                Self::kv(ui, "Source", s, false);
            }
            if let Some(s) = &t.encoding {
                Self::kv(ui, "Encoding", s, false);
            }
            if let Some(s) = &t.comment {
                Self::kv(ui, "Comment", s, false);
            }
            if let Some(m) = &t.magnet {
                Self::kv(ui, "Magnet link", m, true);
            }

            if !t.trackers.is_empty() {
                ui.add_space(6.0);
                let n: usize = t.trackers.iter().map(Vec::len).sum();
                egui::CollapsingHeader::new(RichText::new(format!("Trackers ({n})")).strong()).id_salt("tt").default_open(n <= 8).show(ui, |ui| {
                    for (i, tier) in t.trackers.iter().enumerate() {
                        for tr in tier {
                            ui.label(RichText::new(format!("{}  {tr}", if t.trackers.len() > 1 { format!("[{}]", i + 1) } else { String::new() })).size(12.5).color(VALUE));
                        }
                    }
                });
            }
            if !t.web_seeds.is_empty() {
                egui::CollapsingHeader::new(RichText::new(format!("Web seeds ({})", t.web_seeds.len())).strong()).id_salt("tw").show(ui, |ui| {
                    for w in &t.web_seeds {
                        ui.label(RichText::new(w).size(12.5).color(VALUE));
                    }
                });
            }
            if !t.nodes.is_empty() {
                egui::CollapsingHeader::new(RichText::new(format!("DHT nodes ({})", t.nodes.len())).strong()).id_salt("tn").show(ui, |ui| {
                    for w in &t.nodes {
                        ui.label(RichText::new(w).size(12.5).color(VALUE));
                    }
                });
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("Files ({})", t.files.len())).strong().color(Color32::WHITE));
                ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter").desired_width(180.0));
            });
            let needle = self.filter.to_lowercase();
            let rows: Vec<&TFile> = t.files.iter().filter(|f| needle.is_empty() || f.path.to_lowercase().contains(&needle)).collect();
            let row_h = 22.0;
            // Never wider than what is visible, so the right-aligned sizes can't end up outside the window.
            let width = ui.available_width().min((ui.clip_rect().right() - ui.cursor().left()).max(100.0));
            // Virtualised list: only the visible rows are laid out.
            let (area, _) = ui.allocate_exact_size(vec2(width, row_h * rows.len() as f32), Sense::hover());
            let clip = ui.clip_rect();
            let first = (((clip.top() - area.top()) / row_h).floor().max(0.0) as usize).min(rows.len());
            let last = (((clip.bottom() - area.top()) / row_h).ceil().max(0.0) as usize + 1).min(rows.len());
            let painter = ui.painter();
            for (i, f) in rows.iter().enumerate().take(last).skip(first) {
                let y = area.top() + i as f32 * row_h + row_h / 2.0;
                if i % 2 == 1 {
                    painter.rect_filled(egui::Rect::from_min_size(pos2(area.left(), y - row_h / 2.0), vec2(width, row_h)), 0.0, Color32::from_white_alpha(6));
                }
                let size = size_text(f.size);
                let sg = painter.layout_no_wrap(size, FontId::proportional(12.5), LABEL);
                let sw = sg.size().x;
                painter.galley(pos2(area.right() - sw - 8.0, y - sg.size().y / 2.0), sg, LABEL);
                let (dir, file) = match f.path.rfind('/') {
                    Some(p) => (&f.path[..=p], &f.path[p + 1..]),
                    None => ("", f.path.as_str()),
                };
                let p2 = painter.with_clip_rect(egui::Rect::from_min_max(pos2(area.left(), y - row_h / 2.0), pos2(area.right() - sw - 16.0, y + row_h / 2.0)));
                let dg = p2.layout_no_wrap(dir.to_string(), FontId::proportional(13.0), LABEL);
                let dw = dg.size().x;
                p2.galley(pos2(area.left() + 6.0, y - dg.size().y / 2.0), dg, LABEL);
                p2.text(pos2(area.left() + 6.0 + dw, y), Align2::LEFT_CENTER, file, FontId::proportional(13.0), VALUE);
            }
        });
    }
}
