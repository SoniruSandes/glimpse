//! Camera RAW files: DNG, CR2, CR3, NEF / NRW, ARW / SR2 / SRF, ORF, RW2, PEF, RAF.
//!
//! A quick look shows the full-size JPEG that every camera stores inside its RAW files (that is also what the
//! camera's own screen and Explorer thumbnails use), so nothing is demosaiced and a 60 MB RAW opens at once.
//! Only what is needed is read from the file: the directory entries (a few KB), then the one preview.
//!
//! How the preview is found:
//!   1. TIFF-based files (DNG, CR2, NEF, ARW, ORF, RW2, PEF ...): walk the IFDs, SubIFDs, the Exif IFD and the
//!      maker note, collecting every embedded JPEG (JPEGInterchangeFormat, single-strip JPEG, or any undefined-type
//!      tag that starts with a JPEG header, which is how Sony / Panasonic / Pentax store theirs).
//!   2. Anything else (CR3 = ISO-BMFF, RAF, odd files) or nothing found: scan the start of the file for JPEG headers.
//!   Every candidate is checked by reading its JPEG header; lossless JPEG (SOF3, the raw data of CR2 / DNG) is skipped.
//!   The best one is chosen: the largest, but in the normal mode no bigger than ~12 MP when a smaller one of at least
//!   ~2 MP exists (decoding a 50 MP preview costs time and 200 MB for nothing).
//! Uncompressed 8-bit RGB previews (some DNGs) are handled too. Files with no preview at all (rare, e.g. a DNG
//! saved without one) report that clearly.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use image::DynamicImage;

use crate::limits;

pub const EXTS: &[&str] = &["dng", "cr2", "cr3", "nef", "nrw", "arw", "sr2", "srf", "orf", "rw2", "pef", "raf"];

pub fn is_raw(ext: &str) -> bool {
    EXTS.contains(&ext)
}

/// What the file says about the shot (shown in the Inspector).
#[derive(Default, Clone)]
pub struct RawInfo {
    pub make: String,
    pub model: String,
    pub lens: String,
    pub software: String,
    pub date: String,
    pub iso: Option<u32>,
    pub exposure: Option<String>,
    pub aperture: Option<f32>,
    pub focal: Option<f32>,
    pub orientation: u16,
    /// Pixels of the sensor image (largest full-resolution IFD).
    pub raw_size: Option<(u32, u32)>,
    /// Size of the preview that is shown.
    pub preview_size: (u32, u32),
    /// DNG version, when it is a DNG.
    pub dng_version: Option<[u8; 4]>,
    pub camera_label: String,
    pub xmp: Option<Vec<u8>>,
    /// Other previews found (size only).
    pub other_previews: Vec<(u32, u32)>,
    pub file_len: u64,
}

pub struct Loaded {
    pub image: DynamicImage,
    pub info: RawInfo,
}

// ------------------------------------------------------------------------------------------
// Reading helpers
// ------------------------------------------------------------------------------------------

struct Rd {
    f: File,
    len: u64,
    le: bool,
}

impl Rd {
    fn at(&mut self, off: u64, n: usize) -> Option<Vec<u8>> {
        if off >= self.len {
            return None;
        }
        let n = n.min((self.len - off) as usize);
        self.f.seek(SeekFrom::Start(off)).ok()?;
        let mut v = vec![0u8; n];
        self.f.read_exact(&mut v).ok()?;
        Some(v)
    }
    fn u16(&self, b: &[u8]) -> u16 {
        if self.le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) }
    }
    fn u32(&self, b: &[u8]) -> u32 {
        if self.le { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) }
    }
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    tag: u16,
    typ: u16,
    count: u32,
    /// Where the value is: absolute offset, or `None` when it is inline in `inline`.
    off: Option<u64>,
    inline: [u8; 4],
}

fn type_size(t: u16) -> u64 {
    match t {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => 1,
    }
}

/// The entries of the IFD at `off`, and the offset of the next IFD (0 = none). Offsets inside are relative to `base`.
fn read_ifd(rd: &mut Rd, off: u64, base: u64) -> Option<(Vec<Entry>, u64)> {
    let head = rd.at(off, 2)?;
    let n = rd.u16(&head) as usize;
    if n == 0 || n > 600 {
        return None;
    }
    let raw = rd.at(off + 2, n * 12 + 4)?;
    if raw.len() < n * 12 {
        return None;
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let e = &raw[i * 12..i * 12 + 12];
        let (tag, typ, count) = (rd.u16(&e[0..2]), rd.u16(&e[2..4]), rd.u32(&e[4..8]));
        let size = type_size(typ).saturating_mul(count as u64);
        let inline = [e[8], e[9], e[10], e[11]];
        let off = if size <= 4 { None } else { Some(base + rd.u32(&e[8..12]) as u64) };
        out.push(Entry { tag, typ, count, off, inline });
    }
    let next = if raw.len() >= n * 12 + 4 { rd.u32(&raw[n * 12..n * 12 + 4]) as u64 } else { 0 };
    Some((out, next))
}

impl Entry {
    fn bytes(&self, rd: &mut Rd, max: usize) -> Option<Vec<u8>> {
        let size = (type_size(self.typ).saturating_mul(self.count as u64)).min(max as u64) as usize;
        match self.off {
            None => Some(self.inline[..size.min(4)].to_vec()),
            Some(o) => rd.at(o, size),
        }
    }
    fn uints(&self, rd: &mut Rd, max: usize) -> Vec<u64> {
        let n = (self.count as usize).min(max);
        let Some(b) = self.bytes(rd, n * type_size(self.typ) as usize) else { return Vec::new() };
        match self.typ {
            1 | 7 => b.iter().take(n).map(|&x| x as u64).collect(),
            3 => b.chunks_exact(2).take(n).map(|c| rd.u16(c) as u64).collect(),
            4 | 13 => b.chunks_exact(4).take(n).map(|c| rd.u32(c) as u64).collect(),
            _ => Vec::new(),
        }
    }
    fn first(&self, rd: &mut Rd) -> Option<u64> {
        self.uints(rd, 1).first().copied()
    }
    fn text(&self, rd: &mut Rd) -> String {
        let b = self.bytes(rd, 256).unwrap_or_default();
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf8_lossy(&b[..end]).trim().to_string()
    }
    fn rational(&self, rd: &mut Rd) -> Option<f64> {
        if self.typ != 5 && self.typ != 10 {
            return None;
        }
        let b = self.bytes(rd, 8)?;
        if b.len() < 8 {
            return None;
        }
        let (n, d) = (rd.u32(&b[0..4]) as f64, rd.u32(&b[4..8]) as f64);
        (d != 0.0).then(|| n / d)
    }
}

// ------------------------------------------------------------------------------------------
// JPEG header check
// ------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct JpegHead {
    w: u32,
    h: u32,
    /// Offset (from the start of the JPEG) just after the header segments, where the scan data begins.
    #[allow(dead_code)]
    sof: u8,
}

/// Walks the JPEG segments at `off` up to the first SOF. `None` unless it is a baseline / extended / progressive JPEG.
fn jpeg_head(rd: &mut Rd, off: u64) -> Option<JpegHead> {
    let buf = rd.at(off, 1 << 16)?;
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 {
        return None;
    }
    let mut p = 2usize;
    loop {
        // Not enough bytes in this window (a huge APP segment): give up rather than read on.
        if p + 4 > buf.len() {
            return None;
        }
        if buf[p] != 0xFF {
            return None;
        }
        let m = buf[p + 1];
        if m == 0xFF {
            p += 1;
            continue;
        }
        if m == 0x01 || (0xD0..=0xD8).contains(&m) {
            p += 2;
            continue;
        }
        if m == 0xD9 || m == 0xDA {
            return None;
        }
        let len = u16::from_be_bytes([buf[p + 2], buf[p + 3]]) as usize;
        if matches!(m, 0xC0..=0xCF) && !matches!(m, 0xC4 | 0xC8 | 0xCC) {
            if p + 9 > buf.len() {
                return None;
            }
            if !matches!(m, 0xC0..=0xC2) {
                return None; // lossless (C3), arithmetic, hierarchical: not a picture we can show
            }
            let h = u16::from_be_bytes([buf[p + 5], buf[p + 6]]) as u32;
            let w = u16::from_be_bytes([buf[p + 7], buf[p + 8]]) as u32;
            return (w > 0 && h > 0).then_some(JpegHead { w, h, sof: m });
        }
        p += 2 + len;
    }
}

/// Length of the JPEG that starts at `off`: follows the segments and then the entropy data up to the closing EOI.
fn jpeg_len(rd: &mut Rd, off: u64, cap: u64) -> Option<u64> {
    let mut pos = off + 2;
    let end = rd.len.min(off.saturating_add(cap));
    // Header segments first.
    loop {
        let h = rd.at(pos, 4)?;
        if h.len() < 4 || h[0] != 0xFF {
            return None;
        }
        let m = h[1];
        if m == 0xFF {
            pos += 1;
            continue;
        }
        if m == 0xD9 {
            return Some(pos + 2 - off);
        }
        if m == 0x01 || (0xD0..=0xD8).contains(&m) {
            pos += 2;
            continue;
        }
        let len = u16::from_be_bytes([h[2], h[3]]) as u64;
        pos += 2 + len;
        if m == 0xDA {
            break;
        }
        if pos >= end {
            return None;
        }
    }
    // Entropy-coded data: the next FF xx that is not a stuffed zero / restart marker is a real marker.
    let mut chunk;
    loop {
        if pos >= end {
            return None;
        }
        chunk = rd.at(pos, 1 << 20)?;
        if chunk.is_empty() {
            return None;
        }
        let mut i = 0;
        while i + 1 < chunk.len() {
            if chunk[i] == 0xFF {
                let m = chunk[i + 1];
                if m == 0xD9 {
                    return Some(pos + i as u64 + 2 - off);
                }
                // Another scan (progressive) or table: skip it as a segment by continuing the scan.
                if m == 0x00 || (0xD0..=0xD7).contains(&m) || m == 0xFF {
                    i += if m == 0xFF { 1 } else { 2 };
                    continue;
                }
                i += 2;
                continue;
            }
            i += 1;
        }
        pos += (chunk.len() - 1) as u64;
    }
}

// ------------------------------------------------------------------------------------------
// Candidates
// ------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Kind {
    Jpeg { len: Option<u64> },
    /// Uncompressed 8-bit RGB, interleaved.
    Rgb,
}

#[derive(Clone, Debug)]
struct Cand {
    off: u64,
    kind: Kind,
    w: u32,
    h: u32,
}

#[derive(Default)]
struct Walk {
    cands: Vec<Cand>,
    info: RawInfo,
    seen: Vec<u64>,
    xmp_at: Option<(u64, usize)>,
}

impl Walk {
    fn add_jpeg(&mut self, rd: &mut Rd, offs: &[u64], len: Option<u64>) {
        for &o in offs {
            if self.cands.iter().any(|c| c.off == o) {
                return;
            }
            if let Some(head) = jpeg_head(rd, o) {
                self.cands.push(Cand { off: o, kind: Kind::Jpeg { len }, w: head.w, h: head.h });
                return;
            }
        }
    }
}

fn walk_tiff(rd: &mut Rd, ifd_off: u64, base: u64, w: &mut Walk, depth: u32, top: bool) {
    let mut next = ifd_off;
    let mut index = 0;
    while next != 0 && index < 12 {
        if w.seen.contains(&(next + base)) || w.seen.len() > 96 {
            return;
        }
        w.seen.push(next + base);
        let Some((entries, following)) = read_ifd(rd, base + next, base) else { return };
        walk_entries(rd, &entries, base, w, depth, top && index == 0);
        next = following;
        index += 1;
    }
}

fn find<'a>(entries: &'a [Entry], tag: u16) -> Option<&'a Entry> {
    entries.iter().find(|e| e.tag == tag)
}

fn walk_entries(rd: &mut Rd, entries: &[Entry], base: u64, w: &mut Walk, depth: u32, ifd0: bool) {
    let info = &mut w.info;
    if ifd0 {
        for e in entries {
            match e.tag {
                0x10F if info.make.is_empty() => info.make = e.text(rd),
                0x110 if info.model.is_empty() => info.model = e.text(rd),
                0x131 if info.software.is_empty() => info.software = e.text(rd),
                0x132 if info.date.is_empty() => info.date = e.text(rd),
                0x112 => info.orientation = e.first(rd).unwrap_or(1) as u16,
                0xC612 => {
                    let b = e.bytes(rd, 4).unwrap_or_default();
                    if b.len() == 4 {
                        info.dng_version = Some([b[0], b[1], b[2], b[3]]);
                    }
                }
                0xC614 if info.camera_label.is_empty() => info.camera_label = e.text(rd),
                0x2BC => {
                    if let Some(o) = e.off {
                        w.xmp_at = Some((o, e.count as usize));
                    }
                }
                _ => {}
            }
        }
    }
    let info = &mut w.info;
    // Exif values (they live in the Exif IFD, but a few makers put them in IFD0).
    for e in entries {
        match e.tag {
            0x829A if info.exposure.is_none() => {
                if let Some(t) = e.rational(rd) {
                    info.exposure = Some(if t > 0.0 && t < 0.5 { format!("1/{:.0} s", 1.0 / t) } else { format!("{t:.1} s") });
                }
            }
            0x829D if info.aperture.is_none() => info.aperture = e.rational(rd).map(|v| v as f32),
            0x8827 if info.iso.is_none() => info.iso = e.first(rd).map(|v| v as u32),
            0x920A if info.focal.is_none() => info.focal = e.rational(rd).map(|v| v as f32),
            0xA434 if info.lens.is_empty() => info.lens = e.text(rd),
            0x9003 if info.date.is_empty() => info.date = e.text(rd),
            _ => {}
        }
    }

    let compression = find(entries, 0x103).and_then(|e| e.first(rd));
    let width = find(entries, 0x100).and_then(|e| e.first(rd)).unwrap_or(0) as u32;
    let height = find(entries, 0x101).and_then(|e| e.first(rd)).unwrap_or(0) as u32;
    let subfile = find(entries, 0xFE).and_then(|e| e.first(rd)).unwrap_or(0);
    // The sensor image: the biggest IFD that is not a reduced-resolution copy.
    if width > 0 && height > 0 && subfile & 1 == 0 && compression != Some(6) || (subfile == 0 && width > 0 && compression == Some(7)) {
        let better = w.info.raw_size.map_or(true, |(a, b)| (width as u64) * (height as u64) > (a as u64) * (b as u64));
        if better && width >= 800 {
            w.info.raw_size = Some((width, height));
        }
    }

    // JPEGInterchangeFormat (old-style JPEG thumbnail / preview).
    if let (Some(o), Some(l)) = (find(entries, 0x201), find(entries, 0x202)) {
        if let (Some(o), Some(l)) = (o.first(rd), l.first(rd)) {
            w.add_jpeg(rd, &[base + o, o], Some(l));
        }
    }
    // A JPEG stored as the strip of an image directory (compression 6 / 7).
    if matches!(compression, Some(6) | Some(7)) {
        if let (Some(so), Some(sc)) = (find(entries, 0x111), find(entries, 0x117)) {
            let (offs, lens) = (so.uints(rd, 4), sc.uints(rd, 4));
            if offs.len() == 1 && lens.len() == 1 {
                w.add_jpeg(rd, &[offs[0], base + offs[0]], Some(lens[0]));
            }
        }
    }
    // Uncompressed 8-bit RGB preview (e.g. a DNG's thumbnail).
    if compression == Some(1) && find(entries, 0x106).and_then(|e| e.first(rd)) == Some(2) && width > 0 && height > 0 {
        let bps = find(entries, 0x102).map(|e| e.uints(rd, 3)).unwrap_or_default();
        let (so, sc) = (find(entries, 0x111), find(entries, 0x117));
        if bps.iter().all(|&b| b == 8) && bps.len() == 3 {
            if let (Some(so), Some(sc)) = (so, sc) {
                let (offs, lens) = (so.uints(rd, 2), sc.uints(rd, 2));
                if offs.len() == 1 && lens.len() == 1 && lens[0] >= width as u64 * height as u64 * 3 {
                    w.cands.push(Cand { off: offs[0], kind: Kind::Rgb, w: width, h: height });
                }
            }
        }
    }
    // Any undefined / byte tag holding a JPEG (Sony 0x2001, Panasonic 0x2E, Pentax, ...).
    for e in entries {
        if (e.typ == 7 || e.typ == 1) && e.count > 4000 {
            if let Some(o) = e.off {
                let l = e.count as u64;
                w.add_jpeg(rd, &[o], Some(l));
            }
        }
    }
    if depth >= 4 {
        return;
    }
    // SubIFDs, Exif IFD, maker note, Nikon preview IFD ...
    for e in entries {
        match e.tag {
            0x14A => {
                for o in e.uints(rd, 8) {
                    walk_tiff(rd, o, base, w, depth + 1, false);
                }
            }
            0x8769 | 0xA005 => {
                if let Some(o) = e.first(rd) {
                    walk_tiff(rd, o, base, w, depth + 1, false);
                }
            }
            0x927C => {
                if let Some(off) = e.off {
                    walk_makernote(rd, off, e.count as usize, base, w, depth + 1);
                }
            }
            _ => {}
        }
    }
}

fn walk_makernote(rd: &mut Rd, off: u64, len: usize, _base: u64, w: &mut Walk, depth: u32) {
    let Some(head) = rd.at(off, 16.min(len)) else { return };
    let (ifd, mn_base): (u64, u64) = if head.starts_with(b"Nikon\0") {
        // Type 3: a complete little TIFF header follows 10 bytes in; its offsets are relative to that header.
        let tiff = off + 10;
        let Some(h) = rd.at(tiff, 8) else { return };
        let saved = rd.le;
        rd.le = &h[0..2] == b"II";
        walk_tiff(rd, rd.u32(&h[4..8]) as u64, tiff, w, depth, false);
        // Nikon's PreviewIFD is a tag inside the maker note's IFD.
        if let Some((entries, _)) = read_ifd(rd, tiff + rd.u32(&h[4..8]) as u64, tiff) {
            if let Some(e) = find(&entries, 0x11) {
                if let Some(o) = e.first(rd) {
                    walk_tiff(rd, o, tiff, w, depth, false);
                }
            }
        }
        rd.le = saved;
        return;
    } else if head.starts_with(b"OLYMP\0") || head.starts_with(b"OLYMPUS\0") {
        (off + 12, off)
    } else if head.starts_with(b"OM SYSTEM\0") {
        (off + 16, off)
    } else if head.starts_with(b"SONY ") {
        (off + 12, 0)
    } else if head.starts_with(b"Panasonic\0") {
        (off + 12, 0)
    } else if head.starts_with(b"PENTAX \0") {
        (off + 10, 0)
    } else {
        (off, 0)
    };
    // Olympus / OM: the "II\3\0" after "OLYMPUS\0" says nothing new; offsets are relative to the maker note.
    if let Some((entries, _)) = read_ifd(rd, ifd, mn_base) {
        // Olympus: CameraSettings (0x2020) holds PreviewImageStart (0x101) / Length (0x102).
        if let Some(cs) = find(&entries, 0x2020) {
            if let Some(o) = cs.first(rd) {
                if let Some((sub, _)) = read_ifd(rd, mn_base + o, mn_base) {
                    if let (Some(s), Some(l)) = (find(&sub, 0x101), find(&sub, 0x102)) {
                        if let (Some(s), Some(l)) = (s.first(rd), l.first(rd)) {
                            w.add_jpeg(rd, &[mn_base + s, s], Some(l));
                        }
                    }
                }
            }
        }
        walk_entries(rd, &entries, mn_base, w, depth, false);
    }
}

// ------------------------------------------------------------------------------------------
// Whole-file strategies
// ------------------------------------------------------------------------------------------

/// Scan the start of the file for JPEG headers (CR3, RAF, and any file the structured walk found nothing in).
fn scan_for_jpegs(rd: &mut Rd, w: &mut Walk) {
    let window: u64 = limits::bytes(24 << 20).min(rd.len);
    let mut at = 0u64;
    let mut hits = 0;
    while at < window && hits < 48 {
        let Some(buf) = rd.at(at, (1 << 20) + 3) else { break };
        let mut i = 0;
        while i + 3 < buf.len() {
            if buf[i] == 0xFF && buf[i + 1] == 0xD8 && buf[i + 2] == 0xFF {
                let o = at + i as u64;
                if !w.cands.iter().any(|c| c.off == o) {
                    if let Some(head) = jpeg_head(rd, o) {
                        // Tiny thumbnails (160 x 120) are not worth stopping for.
                        w.cands.push(Cand { off: o, kind: Kind::Jpeg { len: None }, w: head.w, h: head.h });
                        hits += 1;
                    }
                }
                i += 3;
            } else {
                i += 1;
            }
        }
        at += 1 << 20;
    }
}

fn pick(cands: &[Cand]) -> Option<Cand> {
    let px = |c: &Cand| c.w as u64 * c.h as u64;
    let largest = cands.iter().max_by_key(|c| px(c))?;
    if limits::unlimited() || px(largest) <= 12_000_000 {
        return Some(largest.clone());
    }
    // Keep decoding cheap: the smallest preview that is still at least ~2 MP, else the largest one.
    cands.iter().filter(|c| px(c) >= 2_000_000).min_by_key(|c| px(c)).or(Some(largest)).cloned()
}

pub fn load(path: &Path) -> Result<Loaded, String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut rd = Rd { f, len, le: true };
    let mut w = Walk::default();
    w.info.file_len = len;

    let head = rd.at(0, 16).ok_or("The file is empty")?;
    let tiff_based = head.len() >= 8
        && ((&head[0..2] == b"II" || &head[0..2] == b"MM")
            && {
                rd.le = &head[0..2] == b"II";
                let magic = rd.u16(&head[2..4]);
                matches!(magic, 42 | 0x4F52 | 0x5352 | 0x55)
            });
    if tiff_based {
        let ifd0 = rd.u32(&head[4..8]) as u64;
        walk_tiff(&mut rd, ifd0, 0, &mut w, 0, true);
        // CR2 keeps its own header: IFD0 offset at 4 is standard, nothing extra needed.
    }
    if w.cands.iter().all(|c| matches!(c.kind, Kind::Rgb)) || !tiff_based {
        scan_for_jpegs(&mut rd, &mut w);
    }
    if w.cands.is_empty() {
        return Err("This RAW file has no embedded preview picture, and RAW sensor data can't be developed here. \
                    (Open it in Lightroom, Camera Raw or the camera maker's software.)"
            .into());
    }
    // Remember the other sizes for the Inspector.
    let chosen = pick(&w.cands).ok_or("No preview")?;
    w.info.preview_size = (chosen.w, chosen.h);
    w.info.other_previews = w.cands.iter().filter(|c| c.off != chosen.off).map(|c| (c.w, c.h)).collect();
    if let Some((o, n)) = w.xmp_at {
        w.info.xmp = rd.at(o, n.min(4 << 20));
    }
    let mut info = w.info.clone();

    // Read and decode the chosen preview.
    let image = match chosen.kind {
        Kind::Rgb => {
            let bytes = rd.at(chosen.off, chosen.w as usize * chosen.h as usize * 3).ok_or("Unreadable preview")?;
            let img = image::RgbImage::from_raw(chosen.w, chosen.h, bytes).ok_or("Unreadable preview")?;
            DynamicImage::ImageRgb8(img)
        }
        Kind::Jpeg { len } => {
            let n = match len {
                Some(n) if n > 64 => n,
                _ => jpeg_len(&mut rd, chosen.off, limits::bytes(256 << 20)).ok_or("The embedded preview is damaged")?,
            };
            if n > limits::bytes(128 << 20) {
                return Err("The embedded preview is too large for the memory safeguards.".into());
            }
            let bytes = rd.at(chosen.off, n as usize).ok_or("Unreadable preview")?;
            let reader = image::ImageReader::with_format(std::io::Cursor::new(&bytes), image::ImageFormat::Jpeg);
            let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
            let own = image::ImageDecoder::orientation(&mut decoder).unwrap_or(image::metadata::Orientation::NoTransforms);
            let mut img = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
            // The preview usually has no orientation of its own: the camera's (IFD0) one applies.
            let orient = if own != image::metadata::Orientation::NoTransforms {
                own
            } else {
                image::metadata::Orientation::from_exif(info.orientation.clamp(1, 8) as u8)
                    .unwrap_or(image::metadata::Orientation::NoTransforms)
            };
            img.apply_orientation(orient);
            img
        }
    };
    if info.orientation == 0 {
        info.orientation = 1;
    }
    Ok(Loaded { image: limits::fit(image, crate::content::MAX_IMAGE_SIDE), info })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: &str) -> Option<std::path::PathBuf> {
        let p = std::path::Path::new("/home/claude/samples").join(name);
        p.exists().then_some(p)
    }

    #[test]
    fn real_samples() {
        let mut names: Vec<String> = ["CanonRaw.cr2", "CanonRaw.cr3", "Nikon.nef", "DNG.dng"].iter().map(|s| s.to_string()).collect();
        for e in ["cr2", "cr3", "nef", "arw", "rw2", "orf", "dng"] {
            names.push(format!("synth/t.{e}"));
        }
        for name in names.iter() {
            let Some(p) = sample(name) else { continue };
            match load(&p) {
                Ok(l) => { let _ = l.image.save(format!("/tmp/raw_{}.png", name.replace('/', "_"))); println!(
                    "{name}: OK {}x{} preview {:?} raw {:?} make={} model={} iso={:?} exp={:?} f={:?} orient={} others={:?}",
                    l.image.width(), l.image.height(), l.info.preview_size, l.info.raw_size, l.info.make, l.info.model,
                    l.info.iso, l.info.exposure, l.info.aperture, l.info.orientation, l.info.other_previews
                ) },
                Err(e) => println!("{name}: ERR {e}"),
            }
        }
    }
}
