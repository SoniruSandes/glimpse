//! Photoshop documents: `.psd`, `.psb` (large document format) and `.psdt` (template).
//!
//! The `psd` crate this app already uses can't read PSB, CMYK, Lab, 16/32-bit or indexed files, and says nothing
//! about what is *inside* a document. This is a small reader of our own, in three independent parts:
//!
//!   * `parse`            - header, image resources (resolution, ICC profile, thumbnail, XMP) and the **layer tree**
//!                          (names, groups, visibility, opacity, blend mode, text, smart objects, fonts, linked files).
//!                          Only the headers are read; layer pixels are never touched, so a 3 GB PSB opens at once.
//!   * `decode_composite` - the flattened picture Photoshop stores in the file ("Maximize Compatibility"), decoded
//!                          row by row **straight to a reduced size**, so a 30000 x 30000 px PSB never needs
//!                          its full-size pixels in memory.
//!   * the thumbnail JPEG from the resources, used when the composite is blank.
//!
//! Everything is big-endian. PSB (version 2) is the same layout with 8-byte lengths in a few places.

use std::io::{Read, Seek, SeekFrom};

pub const MAX_LAYERS: usize = 60_000;

// ------------------------------------------------------------------------------------------
// Model
// ------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorMode {
    Bitmap,
    Gray,
    Indexed,
    Rgb,
    Cmyk,
    Multichannel,
    Duotone,
    Lab,
    Other(u16),
}

impl ColorMode {
    fn from_code(c: u16) -> Self {
        match c {
            0 => Self::Bitmap,
            1 => Self::Gray,
            2 => Self::Indexed,
            3 => Self::Rgb,
            4 => Self::Cmyk,
            7 => Self::Multichannel,
            8 => Self::Duotone,
            9 => Self::Lab,
            o => Self::Other(o),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Bitmap => "Bitmap",
            Self::Gray => "Grayscale",
            Self::Indexed => "Indexed",
            Self::Rgb => "RGB",
            Self::Cmyk => "CMYK",
            Self::Multichannel => "Multichannel",
            Self::Duotone => "Duotone",
            Self::Lab => "Lab",
            Self::Other(_) => "Unknown",
        }
    }

    /// Colour channels (without alpha) the picture needs.
    fn base_channels(self) -> usize {
        match self {
            Self::Rgb | Self::Lab => 3,
            Self::Cmyk => 4,
            _ => 1,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LayerKind {
    Pixel,
    Group,
    Text,
    Shape,
    /// A solid colour / gradient / pattern fill layer.
    Fill,
    SmartObject,
    Adjustment,
    Artboard,
}

#[derive(Clone, Debug)]
pub struct Layer {
    pub name: String,
    pub kind: LayerKind,
    /// Nesting level (0 = top level), in display order (top of the stack first).
    pub depth: u16,
    pub visible: bool,
    /// 0..=255.
    pub opacity: u8,
    pub blend: &'static str,
    pub clipping: bool,
    /// top, left, bottom, right
    pub rect: [i32; 4],
    pub text: Option<String>,
    /// "Levels", "Curves" ... for adjustment layers.
    pub adjustment: Option<&'static str>,
    pub has_effects: bool,
    pub has_mask: bool,
    /// Where each channel's pixels are stored (for re-compositing with layers switched on / off).
    pub chan: Vec<ChanInfo>,
    pub mask: Option<MaskInfo>,
}

#[derive(Clone, Copy, Debug)]
pub struct ChanInfo {
    /// 0.. colour channels, -1 transparency, -2 layer mask, -3 real (vector) mask.
    pub id: i16,
    /// Absolute file offset of the channel's data (starting with its 2-byte compression code).
    pub offset: u64,
    pub len: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct MaskInfo {
    /// top, left, bottom, right
    pub rect: [i32; 4],
    /// What the mask is outside its rectangle (0 or 255).
    pub default: u8,
    pub disabled: bool,
}

#[derive(Clone, Debug)]
pub struct LinkedFile {
    pub name: String,
    pub external: bool,
    pub size: u64,
}

#[derive(Default)]
pub struct PsdInfo {
    pub big: bool,
    pub width: u32,
    pub height: u32,
    pub channels: u16,
    pub depth: u16,
    pub mode: Option<ColorMode>,
    pub dpi: Option<f32>,
    pub icc_name: Option<String>,
    /// JPEG of the preview Photoshop keeps in the image resources.
    pub thumbnail: Option<Vec<u8>>,
    pub xmp: Option<Vec<u8>>,
    pub layers: Vec<Layer>,
    pub layer_count_declared: usize,
    pub fonts: Vec<String>,
    pub linked: Vec<LinkedFile>,
    /// The layer count was negative: the first extra channel is the transparency of the flat picture.
    pub merged_alpha: bool,
    /// Set when the layer section couldn't be fully read (the document still previews).
    pub layers_error: Option<String>,
    palette: Vec<u8>,
    image_data_pos: u64,
}

// ------------------------------------------------------------------------------------------
// Byte helpers
// ------------------------------------------------------------------------------------------

fn rd<R: Read>(r: &mut R, n: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf).map_err(|_| "unexpected end of file".to_string())?;
    Ok(buf)
}

fn u8_(r: &mut impl Read) -> Result<u8, String> {
    Ok(rd(r, 1)?[0])
}

fn u16_(r: &mut impl Read) -> Result<u16, String> {
    let b = rd(r, 2)?;
    Ok(u16::from_be_bytes([b[0], b[1]]))
}

fn u32_(r: &mut impl Read) -> Result<u32, String> {
    let b = rd(r, 4)?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn i32_(r: &mut impl Read) -> Result<i32, String> {
    Ok(u32_(r)? as i32)
}

fn u64_(r: &mut impl Read) -> Result<u64, String> {
    let b = rd(r, 8)?;
    Ok(u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

/// A length field: 4 bytes in PSD, 8 in PSB.
fn len_(r: &mut impl Read, big: bool) -> Result<u64, String> {
    if big {
        u64_(r)
    } else {
        u32_(r).map(u64::from)
    }
}

fn pos<R: Seek>(r: &mut R) -> Result<u64, String> {
    r.stream_position().map_err(|e| e.to_string())
}

fn seek<R: Seek>(r: &mut R, to: u64) -> Result<(), String> {
    r.seek(SeekFrom::Start(to)).map(|_| ()).map_err(|e| e.to_string())
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes([*b.get(at)?, *b.get(at + 1)?, *b.get(at + 2)?, *b.get(at + 3)?]))
}

/// "u32 count + UTF-16BE" (count in characters).
fn unicode_string(b: &[u8], at: usize) -> Option<(String, usize)> {
    let n = be32(b, at)? as usize;
    let start = at + 4;
    let end = start.checked_add(n.checked_mul(2)?)?;
    let raw = b.get(start..end)?;
    let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
    let s = String::from_utf16_lossy(&units);
    Some((s.trim_end_matches('\0').to_string(), end))
}

fn mac_roman_lossy(b: &[u8]) -> String {
    // Layer names saved without a Unicode copy are almost always ASCII; map the rest to Latin-1.
    b.iter().map(|&c| c as char).collect()
}

// ------------------------------------------------------------------------------------------
// Parse
// ------------------------------------------------------------------------------------------

pub fn parse<R: Read + Seek>(r: &mut R) -> Result<PsdInfo, String> {
    let head = rd(r, 26).map_err(|_| "Not a Photoshop file (too short)".to_string())?;
    if &head[0..4] != b"8BPS" {
        return Err("Not a Photoshop file (no 8BPS header)".into());
    }
    let version = be16(&head, 4).unwrap_or(0);
    if version != 1 && version != 2 {
        return Err(format!("Unknown Photoshop file version {version}"));
    }
    let mut info = PsdInfo {
        big: version == 2,
        channels: be16(&head, 12).unwrap_or(0),
        height: be32(&head, 14).unwrap_or(0),
        width: be32(&head, 18).unwrap_or(0),
        depth: be16(&head, 22).unwrap_or(0),
        mode: Some(ColorMode::from_code(be16(&head, 24).unwrap_or(3))),
        ..Default::default()
    };
    if info.width == 0 || info.height == 0 || info.channels == 0 || info.channels > 56 {
        return Err("This Photoshop file has an invalid header".into());
    }
    if !matches!(info.depth, 1 | 8 | 16 | 32) {
        return Err(format!("Unsupported colour depth ({} bits)", info.depth));
    }

    // Colour mode data: only an indexed picture's palette matters.
    let cm_len = u32_(r)? as u64;
    let cm_at = pos(r)?;
    if info.mode == Some(ColorMode::Indexed) && cm_len == 768 {
        info.palette = rd(r, 768)?;
    }
    seek(r, cm_at + cm_len)?;

    // Image resources.
    let res_len = u32_(r)? as u64;
    let res_start = pos(r)?;
    let res_end = res_start + res_len;
    read_resources(r, res_end, &mut info);
    seek(r, res_end)?;

    // Layer and mask information; a failure here must not stop the picture from showing.
    let lm_len = len_(r, info.big)?;
    let lm_start = pos(r)?;
    let lm_end = lm_start + lm_len;
    if lm_len > 0 {
        if let Err(e) = read_layer_section(r, lm_start, lm_end, &mut info) {
            info.layers_error = Some(e);
        }
    }
    info.image_data_pos = lm_end;
    Ok(info)
}

fn read_resources<R: Read + Seek>(r: &mut R, end: u64, info: &mut PsdInfo) {
    let mut at = match pos(r) {
        Ok(p) => p,
        Err(_) => return,
    };
    while at + 12 <= end {
        if seek(r, at).is_err() {
            return;
        }
        let Ok(sig) = rd(r, 4) else { return };
        if &sig[..] != b"8BIM" && &sig[..] != b"8B64" {
            return;
        }
        let (Ok(id), Ok(name_len)) = (u16_(r), u8_(r)) else { return };
        // Pascal name, padded so name length byte + name is even.
        let name_total = 1 + name_len as u64;
        let name_total = name_total + (name_total & 1);
        if r.seek(SeekFrom::Current(name_total as i64 - 1)).is_err() {
            return;
        }
        let Ok(size) = u32_(r) else { return };
        let data_at = at + 4 + 2 + name_total + 4;
        let padded = size as u64 + (size as u64 & 1);

        let wanted = matches!(id, 1005 | 1036 | 1039 | 1060);
        if wanted && size <= 24 << 20 {
            if let Ok(data) = rd(r, size as usize) {
                match id {
                    1005 => {
                        if let (Some(h), Some(unit)) = (be32(&data, 0), be16(&data, 4)) {
                            let dpi = h as f32 / 65536.0;
                            info.dpi = Some(if unit == 2 { dpi * 2.54 } else { dpi });
                        }
                    }
                    1036 => {
                        // format(1=JPEG) w h widthbytes total compressed bpp planes, then the JPEG.
                        if be32(&data, 0) == Some(1) && data.len() > 28 + 4 && data[28] == 0xFF && data[29] == 0xD8 {
                            info.thumbnail = Some(data[28..].to_vec());
                        }
                    }
                    1039 => info.icc_name = icc_description(&data),
                    1060 => info.xmp = Some(data),
                    _ => {}
                }
            }
        }
        at = data_at + padded;
    }
}

/// The profile's description ("sRGB IEC61966-2.1"): the `desc` tag of an ICC profile.
pub fn icc_description(icc: &[u8]) -> Option<String> {
    let count = be32(icc, 128)? as usize;
    for i in 0..count.min(200) {
        let e = 132 + i * 12;
        if icc.get(e..e + 4)? != b"desc" {
            continue;
        }
        let off = be32(icc, e + 4)? as usize;
        let size = be32(icc, e + 8)? as usize;
        let tag = icc.get(off..off.checked_add(size)?.min(icc.len()))?;
        match tag.get(0..4)? {
            b"desc" => {
                let n = be32(tag, 8)? as usize;
                let s = tag.get(12..12 + n.min(tag.len().saturating_sub(12)))?;
                return Some(String::from_utf8_lossy(s).trim_end_matches('\0').trim().to_string());
            }
            b"mluc" => {
                let records = be32(tag, 8)? as usize;
                if records == 0 {
                    return None;
                }
                let len = be32(tag, 20)? as usize;
                let o = be32(tag, 24)? as usize;
                let raw = tag.get(o..o.checked_add(len)?)?;
                let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                return Some(String::from_utf16_lossy(&units).trim_end_matches('\0').trim().to_string());
            }
            _ => return None,
        }
    }
    None
}

/// Tagged blocks whose length is 8 bytes in a PSB.
fn long_key(key: &[u8]) -> bool {
    matches!(
        key,
        b"LMsk" | b"Lr16" | b"Lr32" | b"Layr" | b"Mt16" | b"Mt32" | b"Mtrn" | b"Alph" | b"FMsk" | b"lnk2" | b"FEid"
            | b"FXid" | b"PxSD" | b"lnkD" | b"lnk3" | b"lnkE"
    )
}

fn read_layer_section<R: Read + Seek>(r: &mut R, lm_start: u64, lm_end: u64, info: &mut PsdInfo) -> Result<(), String> {
    let li_len = len_(r, info.big)?;
    let li_start = pos(r)?;
    if li_len > 0 {
        read_layer_records(r, li_start, li_start + li_len, info)?;
    }
    seek(r, li_start + li_len)?;

    // Global layer mask info (always a 4-byte length).
    if pos(r)? + 4 <= lm_end {
        let gl = u32_(r)? as u64;
        let at = pos(r)?;
        seek(r, at + gl)?;
    }

    // Additional layer information: 16/32-bit documents keep their layers here (Lr16 / Lr32), and the
    // linked-file list lives here too. Padded to 4 bytes.
    while pos(r)? + 12 <= lm_end {
        let Ok(sig) = rd(r, 4) else { break };
        if &sig[..] != b"8BIM" && &sig[..] != b"8B64" {
            break;
        }
        let key = rd(r, 4)?;
        let long = info.big && long_key(&key);
        let len = len_(r, long)?;
        let data_at = pos(r)?;
        let next = data_at + len + ((4 - (len & 3)) & 3);
        if next > lm_end + 4 {
            break;
        }
        match &key[..] {
            b"Lr16" | b"Lr32" | b"Layr" if info.layers.is_empty() && len > 2 => {
                read_layer_records(r, data_at, data_at + len, info)?;
            }
            b"lnk2" | b"lnkD" | b"lnk3" | b"lnkE" if len < 64 << 20 => {
                let data = rd(r, len as usize)?;
                parse_linked(&data, &mut info.linked);
            }
            _ => {}
        }
        seek(r, next)?;
    }
    let _ = lm_start;
    Ok(())
}

struct RawLayer {
    layer: Layer,
    /// lsct section type: 0 = other, 1 / 2 = group (open / closed) start, 3 = group end marker.
    section: i32,
}

fn read_layer_records<R: Read + Seek>(r: &mut R, start: u64, end: u64, info: &mut PsdInfo) -> Result<(), String> {
    seek(r, start)?;
    let count = u16_(r)? as i16;
    info.merged_alpha = count < 0;
    let n = (count as i32).unsigned_abs() as usize;
    info.layer_count_declared = n;
    let n = n.min(MAX_LAYERS);

    let mut raw: Vec<RawLayer> = Vec::with_capacity(n.min(4096));
    let mut fonts: Vec<String> = Vec::new();
    for _ in 0..n {
        if pos(r)? + 34 > end {
            break;
        }
        let top = i32_(r)?;
        let left = i32_(r)?;
        let bottom = i32_(r)?;
        let right = i32_(r)?;
        let channels = u16_(r)? as usize;
        let mut chan: Vec<ChanInfo> = Vec::with_capacity(channels.min(64));
        for _ in 0..channels {
            let id = u16_(r)? as i16;
            let len = len_(r, info.big)?;
            chan.push(ChanInfo { id, offset: 0, len });
        }
        let sig = rd(r, 4)?;
        if &sig[..] != b"8BIM" {
            return Err("layer record has a bad signature".into());
        }
        let blend_key = rd(r, 4)?;
        let opacity = u8_(r)?;
        let clipping = u8_(r)?;
        let flags = u8_(r)?;
        let _filler = u8_(r)?;
        let extra_len = u32_(r)? as u64;
        let extra_start = pos(r)?;
        let extra_end = extra_start + extra_len;

        let mask_len = u32_(r)? as u64;
        let has_mask = mask_len > 0;
        let mask_at = pos(r)?;
        let mut mask = None;
        if mask_len >= 18 {
            let t = i32_(r)?;
            let l = i32_(r)?;
            let b = i32_(r)?;
            let rr = i32_(r)?;
            let default = u8_(r)?;
            let flags = u8_(r)?;
            mask = Some(MaskInfo { rect: [t, l, b, rr], default, disabled: flags & 2 != 0 });
        }
        seek(r, mask_at + mask_len)?;
        let ranges_len = u32_(r)? as u64;
        r.seek(SeekFrom::Current(ranges_len as i64)).map_err(|e| e.to_string())?;
        let name_len = u8_(r)? as usize;
        let pascal = rd(r, name_len)?;
        // Pascal name padded to a multiple of 4 (length byte included).
        let pad = (4 - ((1 + name_len) & 3)) & 3;
        r.seek(SeekFrom::Current(pad as i64)).map_err(|e| e.to_string())?;

        let mut layer = Layer {
            name: mac_roman_lossy(&pascal),
            kind: LayerKind::Pixel,
            depth: 0,
            visible: flags & 2 == 0,
            opacity,
            blend: blend_name(&blend_key),
            clipping: clipping != 0,
            rect: [top, left, bottom, right],
            text: None,
            adjustment: None,
            has_effects: false,
            has_mask,
            chan,
            mask,
        };
        let mut section = 0i32;
        let mut has_fill = false;
        let mut has_vector = false;

        // Tagged blocks up to extra_end.
        let mut at = pos(r)?;
        while at + 12 <= extra_end {
            seek(r, at)?;
            let sig = rd(r, 4)?;
            if &sig[..] != b"8BIM" && &sig[..] != b"8B64" {
                // Some writers pad blocks to an even length; resynchronise on the next signature.
                let mut found = false;
                for skip in 1..4u64 {
                    seek(r, at + skip)?;
                    if let Ok(s) = rd(r, 4) {
                        if &s[..] == b"8BIM" || &s[..] == b"8B64" {
                            at += skip;
                            found = true;
                            break;
                        }
                    }
                }
                if !found {
                    break;
                }
                seek(r, at + 4)?;
            }
            let key = rd(r, 4)?;
            let long = info.big && long_key(&key);
            let len = len_(r, long)?;
            let data_at = pos(r)?;
            if data_at + len > extra_end + 3 {
                break;
            }
            match &key[..] {
                b"luni" if len >= 4 && len < 1 << 20 => {
                    let data = rd(r, len as usize)?;
                    if let Some((s, _)) = unicode_string(&data, 0) {
                        if !s.is_empty() {
                            layer.name = s;
                        }
                    }
                }
                b"lsct" | b"lsdk" if len >= 4 => {
                    section = i32_(r)?;
                }
                b"TySh" | b"tySh" => {
                    layer.kind = LayerKind::Text;
                    if len < 6 << 20 {
                        let data = rd(r, len as usize)?;
                        layer.text = text_of(&data);
                        for f in engine_fonts(&data) {
                            if !fonts.contains(&f) {
                                fonts.push(f);
                            }
                        }
                    }
                }
                b"SoLd" | b"PlLd" | b"plLd" | b"SoLE" => {
                    if layer.kind != LayerKind::Text {
                        layer.kind = LayerKind::SmartObject;
                    }
                }
                b"SoCo" | b"GdFl" | b"PtFl" => has_fill = true,
                b"vmsk" | b"vsms" | b"vogk" | b"vstk" | b"vscg" => has_vector = true,
                b"artb" | b"artd" | b"abdd" => layer.kind = LayerKind::Artboard,
                b"lfx2" | b"lrFX" | b"lfxs" => layer.has_effects = true,
                other => {
                    if let Some(name) = adjustment_name(other) {
                        layer.adjustment = Some(name);
                    }
                }
            }
            at = data_at + len;
        }
        if layer.kind == LayerKind::Pixel {
            if has_fill && has_vector {
                layer.kind = LayerKind::Shape;
            } else if has_fill {
                layer.kind = LayerKind::Fill;
            } else if layer.adjustment.is_some() {
                layer.kind = LayerKind::Adjustment;
            }
        }
        if matches!(section, 1 | 2) && layer.kind != LayerKind::Artboard {
            layer.kind = LayerKind::Group;
        }
        seek(r, extra_end)?;
        raw.push(RawLayer { layer, section });
    }

    // The channel pixels follow the last record, one channel after the other, in record order.
    let mut at = pos(r)?;
    for item in raw.iter_mut() {
        for c in item.layer.chan.iter_mut() {
            c.offset = at;
            at += c.len;
        }
    }
    info.layers = tree_order(raw);
    info.fonts = fonts;
    Ok(())
}

/// Records are stored bottom to top, with a group's contents between its "end" marker (type 3, hidden, no name)
/// and its "start" record (type 1 / 2, which carries the group's name). Rebuild the stack and list it top-down,
/// children right after their group, with their nesting depth.
fn tree_order(raw: Vec<RawLayer>) -> Vec<Layer> {
    struct Frame {
        items: Vec<Node>,
    }
    struct Node {
        layer: Layer,
        children: Vec<Node>,
    }
    let mut stack: Vec<Frame> = vec![Frame { items: Vec::new() }];
    for RawLayer { layer, section } in raw {
        match section {
            3 => stack.push(Frame { items: Vec::new() }),
            1 | 2 => {
                if stack.len() > 1 {
                    let frame = stack.pop().unwrap();
                    let node = Node { layer, children: frame.items };
                    stack.last_mut().unwrap().items.push(node);
                } else {
                    // A group start with no end marker: treat it as a plain, empty group.
                    stack.last_mut().unwrap().items.push(Node { layer, children: Vec::new() });
                }
            }
            _ => stack.last_mut().unwrap().items.push(Node { layer, children: Vec::new() }),
        }
    }
    // Unclosed frames (damaged file): fold them into their parents.
    while stack.len() > 1 {
        let frame = stack.pop().unwrap();
        stack.last_mut().unwrap().items.extend(frame.items);
    }
    fn flatten(items: Vec<Node>, depth: u16, out: &mut Vec<Layer>) {
        for node in items.into_iter().rev() {
            let Node { mut layer, children } = node;
            layer.depth = depth;
            out.push(layer);
            flatten(children, depth.saturating_add(1), out);
        }
    }
    let mut out = Vec::new();
    flatten(stack.pop().unwrap().items, 0, &mut out);
    out
}

fn blend_name(key: &[u8]) -> &'static str {
    match key {
        b"norm" => "Normal",
        b"pass" => "Pass Through",
        b"diss" => "Dissolve",
        b"dark" => "Darken",
        b"mul " => "Multiply",
        b"idiv" => "Color Burn",
        b"lbrn" => "Linear Burn",
        b"dkCl" => "Darker Color",
        b"lite" => "Lighten",
        b"scrn" => "Screen",
        b"div " => "Color Dodge",
        b"lddg" => "Linear Dodge",
        b"lgCl" => "Lighter Color",
        b"over" => "Overlay",
        b"sLit" => "Soft Light",
        b"hLit" => "Hard Light",
        b"vLit" => "Vivid Light",
        b"lLit" => "Linear Light",
        b"pLit" => "Pin Light",
        b"hMix" => "Hard Mix",
        b"diff" => "Difference",
        b"smud" => "Exclusion",
        b"fsub" => "Subtract",
        b"fdiv" => "Divide",
        b"hue " => "Hue",
        b"sat " => "Saturation",
        b"colr" => "Color",
        b"lum " => "Luminosity",
        _ => "Normal",
    }
}

fn adjustment_name(key: &[u8]) -> Option<&'static str> {
    Some(match key {
        b"levl" => "Levels",
        b"curv" => "Curves",
        b"brit" => "Brightness/Contrast",
        b"hue " | b"hue2" => "Hue/Saturation",
        b"blnc" => "Color Balance",
        b"blwh" => "Black & White",
        b"phfl" => "Photo Filter",
        b"mixr" => "Channel Mixer",
        b"clrL" => "Color Lookup",
        b"thrs" => "Threshold",
        b"nvrt" => "Invert",
        b"post" => "Posterize",
        b"selc" => "Selective Color",
        b"grdm" => "Gradient Map",
        b"expA" => "Exposure",
        b"vibA" => "Vibrance",
        _ => return None,
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The text of a text layer. Inside the type-tool descriptor it is the item `Txt ` of type `TEXT`.
pub fn text_of(data: &[u8]) -> Option<String> {
    let at = find(data, b"Txt TEXT")? + 8;
    let (s, _) = unicode_string(data, at)?;
    let s = s.replace("\r\n", "\n").replace('\r', "\n").replace('\u{3}', "\n");
    let s = s.trim_end_matches('\n').to_string();
    (!s.is_empty()).then_some(s)
}

/// Font names from the text engine data (`/FontSet [ << /Name (...) ... >> ]`).
pub fn engine_fonts(data: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let Some(mut at) = find(data, b"/FontSet") else { return out };
    at += 8;
    // Walk to the matching ']' of the FontSet array, skipping (strings).
    let Some(open) = data[at..].iter().position(|&b| b == b'[') else { return out };
    let mut i = at + open + 1;
    let mut depth = 1;
    while i < data.len() && depth > 0 {
        match data[i] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            b'/' if data[i..].starts_with(b"/Name (") => {
                i += 7;
                let mut s = Vec::new();
                while i < data.len() {
                    match data[i] {
                        b'\\' if i + 1 < data.len() => {
                            s.push(data[i + 1]);
                            i += 2;
                        }
                        b')' => break,
                        c => {
                            s.push(c);
                            i += 1;
                        }
                    }
                }
                let name = if s.starts_with(&[0xFE, 0xFF]) {
                    let units: Vec<u16> = s[2..].chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                    String::from_utf16_lossy(&units)
                } else {
                    String::from_utf8_lossy(&s).into_owned()
                };
                if !name.is_empty() && !out.contains(&name) {
                    out.push(name);
                }
            }
            b'(' => {
                // Skip any other string.
                i += 1;
                while i < data.len() && data[i] != b')' {
                    if data[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// Linked smart objects (`lnk2`): entries of `u64 length, type(liFD/liFE/liFA), version, uid, name, ...`.
fn parse_linked(data: &[u8], out: &mut Vec<LinkedFile>) {
    let mut at = 0usize;
    while at + 12 <= data.len() && out.len() < 2000 {
        let len = match data.get(at..at + 8) {
            Some(b) => u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as usize,
            None => break,
        };
        let body = at + 8;
        let end = body.saturating_add(len);
        if len < 12 || end > data.len() {
            break;
        }
        let kind = &data[body..body + 4];
        // version u32, uid pascal string
        let mut p = body + 8;
        let uid_len = data.get(p).copied().unwrap_or(0) as usize;
        p += 1 + uid_len;
        if let Some((name, after)) = unicode_string(data, p) {
            // file type + creator (8 bytes) then the u64 size of the data
            let size = data.get(after + 8..after + 16).map(|b| u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])).unwrap_or(0);
            out.push(LinkedFile { name, external: kind != b"liFD", size });
        }
        at = end + ((4 - (end & 3)) & 3);
    }
}

// ------------------------------------------------------------------------------------------
// Composite picture
// ------------------------------------------------------------------------------------------

pub struct Composite {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// One single colour everywhere: how Photoshop stores a file saved without "Maximize Compatibility".
    pub uniform: bool,
    /// Stored size / shown size (1 = full resolution).
    pub step: u32,
}

fn packbits_row(src: &mut impl Read, row_bytes: usize, out: &mut Vec<u8>) -> Result<(), String> {
    out.clear();
    while out.len() < row_bytes {
        let n = u8_(src)? as i8;
        if n >= 0 {
            let count = n as usize + 1;
            let lit = rd(src, count)?;
            out.extend_from_slice(&lit);
        } else if n != -128 {
            let b = u8_(src)?;
            out.extend(std::iter::repeat(b).take((1 - n as i32) as usize));
        }
    }
    out.truncate(row_bytes);
    Ok(())
}

/// A row of raw samples -> one byte per sample.
fn row_to_u8(row: &[u8], depth: u16, width: usize, bitmap: bool, out: &mut Vec<u8>) {
    out.clear();
    match depth {
        8 => out.extend_from_slice(&row[..width.min(row.len())]),
        16 => out.extend(row.chunks_exact(2).take(width).map(|c| c[0])),
        32 => out.extend(row.chunks_exact(4).take(width).map(|c| {
            let v = f32::from_be_bytes([c[0], c[1], c[2], c[3]]);
            // 32-bit documents are linear; show them with a display gamma.
            (v.clamp(0.0, 1.0).powf(1.0 / 2.2) * 255.0).round() as u8
        })),
        1 => {
            for x in 0..width {
                let bit = row.get(x / 8).map_or(0, |b| (b >> (7 - (x % 8))) & 1);
                // In a bitmap 1 = black.
                out.push(if bitmap && bit == 1 { 0 } else if bitmap { 255 } else { bit * 255 });
            }
        }
        _ => out.resize(width, 0),
    }
}

/// Decode the flattened image, reduced so that its longest side is at most `max_side`.
pub fn decode_composite<R: Read + Seek>(r: &mut R, info: &PsdInfo, max_side: u32) -> Result<Composite, String> {
    let (w, h) = (info.width as usize, info.height as usize);
    let depth = info.depth;
    let mode = info.mode.unwrap_or(ColorMode::Rgb);
    let channels = info.channels as usize;
    let base = mode.base_channels();
    if channels < base {
        return Err("The picture has fewer channels than its colour mode needs".into());
    }
    let use_alpha = info.merged_alpha && channels > base && matches!(mode, ColorMode::Rgb | ColorMode::Gray | ColorMode::Cmyk);
    let need = base + usize::from(use_alpha);
    let row_bytes = if depth == 1 { (w + 7) / 8 } else { w * (depth as usize / 8) };

    seek(r, info.image_data_pos)?;
    let compression = u16_(r)?;
    let step = ((w.max(h) as u32 + max_side - 1) / max_side).max(1) as usize;
    let (ow, oh) = ((w + step - 1) / step, (h + step - 1) / step);

    // Where each row of each channel starts / how to read it.
    enum Source {
        Raw { base: u64 },
        Rle { offsets: Vec<u64> },
        Zip { data: Vec<u8> },
    }
    let source = match compression {
        0 => Source::Raw { base: pos(r)? },
        1 => {
            let n = channels * h;
            let entry = if info.big { 4 } else { 2 };
            let table = rd(r, n * entry)?;
            let data_start = pos(r)?;
            let mut offsets = Vec::with_capacity(n);
            let mut at = data_start;
            for i in 0..n {
                offsets.push(at);
                let len = if info.big {
                    u32::from_be_bytes([table[i * 4], table[i * 4 + 1], table[i * 4 + 2], table[i * 4 + 3]]) as u64
                } else {
                    u16::from_be_bytes([table[i * 2], table[i * 2 + 1]]) as u64
                };
                at += len;
            }
            Source::Rle { offsets }
        }
        2 | 3 => {
            let total = (channels as u64) * (h as u64) * (row_bytes as u64);
            if total > 900 << 20 {
                return Err("This file stores its picture ZIP-compressed and is too large to preview".into());
            }
            let mut compressed = Vec::new();
            r.read_to_end(&mut compressed).map_err(|e| e.to_string())?;
            let mut data = Vec::with_capacity(total as usize);
            flate2::read::ZlibDecoder::new(&compressed[..])
                .take(total)
                .read_to_end(&mut data)
                .map_err(|e| format!("The picture data is damaged ({e})"))?;
            if data.len() < total as usize {
                return Err("The picture data is shorter than expected".into());
            }
            if compression == 3 {
                // Prediction: every row is stored as differences.
                match depth {
                    8 => {
                        for row in data.chunks_mut(row_bytes) {
                            for i in 1..row.len() {
                                row[i] = row[i].wrapping_add(row[i - 1]);
                            }
                        }
                    }
                    16 => {
                        for row in data.chunks_mut(row_bytes) {
                            let mut prev = 0u16;
                            for c in row.chunks_exact_mut(2) {
                                prev = prev.wrapping_add(u16::from_be_bytes([c[0], c[1]]));
                                c.copy_from_slice(&prev.to_be_bytes());
                            }
                        }
                    }
                    _ => return Err("ZIP-with-prediction at this bit depth isn't supported".into()),
                }
            }
            Source::Zip { data }
        }
        c => return Err(format!("Unknown picture compression ({c})")),
    };

    let mut planes: Vec<Vec<u8>> = (0..need).map(|_| vec![0u8; ow * oh]).collect();
    let mut acc: Vec<Vec<u32>> = (0..need).map(|_| vec![0u32; ow]).collect();
    let mut row_raw: Vec<u8> = Vec::with_capacity(row_bytes);
    let mut row_u8: Vec<u8> = Vec::with_capacity(w);
    let bitmap = mode == ColorMode::Bitmap;

    for y in 0..h {
        for c in 0..need {
            match &source {
                Source::Raw { base } => {
                    let at = base + ((c * h + y) * row_bytes) as u64;
                    seek(r, at)?;
                    row_raw.resize(row_bytes, 0);
                    r.read_exact(&mut row_raw).map_err(|_| "The picture data ends early".to_string())?;
                }
                Source::Rle { offsets } => {
                    seek(r, offsets[c * h + y])?;
                    packbits_row(r, row_bytes, &mut row_raw)?;
                }
                Source::Zip { data } => {
                    let at = (c * h + y) * row_bytes;
                    row_raw.clear();
                    row_raw.extend_from_slice(&data[at..at + row_bytes]);
                }
            }
            row_to_u8(&row_raw, depth, w, bitmap, &mut row_u8);
            let a = &mut acc[c];
            for (x, &s) in row_u8.iter().enumerate() {
                a[x / step] += s as u32;
            }
        }
        let rows_in_block = (y % step) + 1;
        if (y + 1) % step == 0 || y + 1 == h {
            let oy = y / step;
            for c in 0..need {
                for ox in 0..ow {
                    let cols = step.min(w - ox * step);
                    planes[c][oy * ow + ox] = (acc[c][ox] / (rows_in_block * cols) as u32) as u8;
                    acc[c][ox] = 0;
                }
            }
        }
    }

    // Colour conversion to RGBA8.
    let mut rgba = vec![255u8; ow * oh * 4];
    let first_rgb = {
        let (r0, g0, b0) = rgb_at(mode, &planes, &info.palette, 0);
        [r0, g0, b0]
    };
    let mut uniform = true;
    for i in 0..ow * oh {
        let (r8, g8, b8) = rgb_at(mode, &planes, &info.palette, i);
        rgba[i * 4] = r8;
        rgba[i * 4 + 1] = g8;
        rgba[i * 4 + 2] = b8;
        if use_alpha {
            rgba[i * 4 + 3] = planes[base][i];
        }
        if uniform && [r8, g8, b8] != first_rgb {
            uniform = false;
        }
    }
    Ok(Composite { width: ow as u32, height: oh as u32, rgba, uniform, step: step as u32 })
}

fn srgb_gamma(v: f32) -> u8 {
    let v = v.clamp(0.0, 1.0);
    let s = if v <= 0.0031308 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

fn lab_to_rgb(l8: u8, a8: u8, b8: u8) -> (u8, u8, u8) {
    let l = l8 as f32 / 255.0 * 100.0;
    let a = a8 as f32 - 128.0;
    let b = b8 as f32 - 128.0;
    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    let inv = |t: f32| if t * t * t > 0.008856 { t * t * t } else { (t - 16.0 / 116.0) / 7.787 };
    let (x, y, z) = (inv(fx) * 0.9642, inv(fy), inv(fz) * 0.8249);
    // XYZ (D50) -> linear sRGB, Bradford adapted.
    let r = 3.1338561 * x - 1.6168667 * y - 0.4906146 * z;
    let g = -0.9787684 * x + 1.9161415 * y + 0.0334540 * z;
    let bl = 0.0719453 * x - 0.2289914 * y + 1.4052427 * z;
    (srgb_gamma(r), srgb_gamma(g), srgb_gamma(bl))
}

fn rgb_at(mode: ColorMode, planes: &[Vec<u8>], palette: &[u8], i: usize) -> (u8, u8, u8) {
    match mode {
        ColorMode::Rgb => (planes[0][i], planes[1][i], planes[2][i]),
        ColorMode::Cmyk => {
            // Photoshop stores CMYK inverted (255 = no ink), so multiplying is the whole conversion.
            let k = planes[3][i] as u32;
            let f = |c: u8| ((c as u32 * k + 127) / 255) as u8;
            (f(planes[0][i]), f(planes[1][i]), f(planes[2][i]))
        }
        ColorMode::Lab => lab_to_rgb(planes[0][i], planes[1][i], planes[2][i]),
        ColorMode::Indexed if palette.len() == 768 => {
            let p = planes[0][i] as usize;
            (palette[p], palette[256 + p], palette[512 + p])
        }
        _ => {
            let g = planes[0][i];
            (g, g, g)
        }
    }
}

// ------------------------------------------------------------------------------------------
// Layer pixels (for switching layers on and off)
// ------------------------------------------------------------------------------------------

/// A layer's picture at reduced size: straight (not premultiplied) RGBA, placed at (x, y) of the reduced canvas.
pub struct Pix {
    pub x: i32,
    pub y: i32,
    pub w: usize,
    pub h: usize,
    pub rgba: Vec<u8>,
}

pub struct MaskPix {
    pub x: i32,
    pub y: i32,
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
    pub default: u8,
}

#[derive(Default)]
pub struct Decoded {
    pub pix: Option<Pix>,
    pub mask: Option<MaskPix>,
}

fn ceil_div(a: i32, b: i32) -> i32 {
    // b > 0
    (a + b - 1).div_euclid(b)
}

/// One channel of one layer, sampled at `cols` x `rows` (layer-relative indices) -> one byte per sample.
fn read_channel<R: Read + Seek>(
    r: &mut R,
    info: &PsdInfo,
    ch: &ChanInfo,
    lw: usize,
    lh: usize,
    cols: &[usize],
    rows: &[usize],
) -> Result<Vec<u8>, String> {
    let empty = vec![0u8; cols.len() * rows.len()];
    if lw == 0 || lh == 0 || ch.len < 2 {
        return Ok(empty);
    }
    let depth = info.depth;
    if !matches!(depth, 8 | 16 | 32) {
        return Err("Layers of this bit depth can't be re-rendered".into());
    }
    let row_bytes = lw * (depth as usize / 8);
    seek(r, ch.offset)?;
    let comp = u16_(r)?;
    let data_at = pos(r)?;
    let mut out = Vec::with_capacity(cols.len() * rows.len());
    let mut row_raw: Vec<u8> = Vec::with_capacity(row_bytes);
    let mut row_u8: Vec<u8> = Vec::with_capacity(lw);
    let take = |row_u8: &Vec<u8>, out: &mut Vec<u8>| {
        for &x in cols {
            out.push(row_u8.get(x).copied().unwrap_or(0));
        }
    };
    match comp {
        0 => {
            for &y in rows {
                seek(r, data_at + (y * row_bytes) as u64)?;
                row_raw.resize(row_bytes, 0);
                r.read_exact(&mut row_raw).map_err(|_| "A layer's pixel data ends early".to_string())?;
                row_to_u8(&row_raw, depth, lw, false, &mut row_u8);
                take(&row_u8, &mut out);
            }
        }
        1 => {
            let entry = if info.big { 4 } else { 2 };
            let table = rd(r, lh * entry)?;
            let mut offsets = Vec::with_capacity(lh);
            let mut at = data_at + (lh * entry) as u64;
            for i in 0..lh {
                offsets.push(at);
                at += if info.big {
                    u32::from_be_bytes([table[i * 4], table[i * 4 + 1], table[i * 4 + 2], table[i * 4 + 3]]) as u64
                } else {
                    u16::from_be_bytes([table[i * 2], table[i * 2 + 1]]) as u64
                };
            }
            for &y in rows {
                seek(r, offsets[y])?;
                packbits_row(r, row_bytes, &mut row_raw)?;
                row_to_u8(&row_raw, depth, lw, false, &mut row_u8);
                take(&row_u8, &mut out);
            }
        }
        2 | 3 => {
            let total = (lh as u64) * (row_bytes as u64);
            if total > 600 << 20 {
                return Err("A layer is too large to re-render".into());
            }
            let mut compressed = vec![0u8; (ch.len - 2) as usize];
            r.read_exact(&mut compressed).map_err(|_| "A layer's pixel data ends early".to_string())?;
            let mut data = Vec::with_capacity(total as usize);
            flate2::read::ZlibDecoder::new(&compressed[..])
                .take(total)
                .read_to_end(&mut data)
                .map_err(|e| format!("A layer's pixel data is damaged ({e})"))?;
            if data.len() < total as usize {
                return Err("A layer's pixel data is shorter than expected".into());
            }
            if comp == 3 {
                match depth {
                    8 => {
                        for row in data.chunks_mut(row_bytes) {
                            for i in 1..row.len() {
                                row[i] = row[i].wrapping_add(row[i - 1]);
                            }
                        }
                    }
                    16 => {
                        for row in data.chunks_mut(row_bytes) {
                            let mut prev = 0u16;
                            for c in row.chunks_exact_mut(2) {
                                prev = prev.wrapping_add(u16::from_be_bytes([c[0], c[1]]));
                                c.copy_from_slice(&prev.to_be_bytes());
                            }
                        }
                    }
                    _ => return Err("ZIP-with-prediction at this bit depth isn't supported".into()),
                }
            }
            for &y in rows {
                row_to_u8(&data[y * row_bytes..(y + 1) * row_bytes], depth, lw, false, &mut row_u8);
                take(&row_u8, &mut out);
            }
        }
        c => return Err(format!("Unknown layer compression ({c})")),
    }
    Ok(out)
}

/// The sample positions of a rectangle [lo, hi) of the document on the reduced canvas (every `step`-th pixel).
fn samples(lo: i32, hi: i32, step: i32) -> (i32, Vec<usize>) {
    let a = ceil_div(lo, step);
    let b = ceil_div(hi, step);
    let idx = (a..b.max(a)).map(|v| (v * step - lo) as usize).collect();
    (a, idx)
}

/// Decode one layer (and its mask) at 1 / `step` of the document size.
pub fn decode_layer<R: Read + Seek>(r: &mut R, info: &PsdInfo, layer: &Layer, step: i32) -> Result<Decoded, String> {
    let mut out = Decoded::default();
    let mode = info.mode.unwrap_or(ColorMode::Rgb);
    if mode == ColorMode::Bitmap {
        return Ok(out);
    }
    let [top, left, bottom, right] = layer.rect;
    let base = mode.base_channels();
    let find = |id: i16| layer.chan.iter().find(|c| c.id == id);

    if bottom > top && right > left && layer.kind != LayerKind::Group && layer.kind != LayerKind::Adjustment {
        let (lw, lh) = ((right - left) as usize, (bottom - top) as usize);
        let (x0, cols) = samples(left, right, step);
        let (y0, rows) = samples(top, bottom, step);
        let (w, h) = (cols.len(), rows.len());
        if w > 0 && h > 0 && (0..base as i16).all(|i| find(i).map_or(false, |c| c.len > 2)) {
            let mut planes: Vec<Vec<u8>> = Vec::with_capacity(base);
            for i in 0..base as i16 {
                planes.push(read_channel(r, info, find(i).unwrap(), lw, lh, &cols, &rows)?);
            }
            let alpha = match find(-1) {
                Some(c) if c.len > 2 => Some(read_channel(r, info, c, lw, lh, &cols, &rows)?),
                _ => None,
            };
            let mut rgba = vec![255u8; w * h * 4];
            for i in 0..w * h {
                let (r8, g8, b8) = rgb_at(mode, &planes, &info.palette, i);
                rgba[i * 4] = r8;
                rgba[i * 4 + 1] = g8;
                rgba[i * 4 + 2] = b8;
                if let Some(a) = &alpha {
                    rgba[i * 4 + 3] = a[i];
                }
            }
            out.pix = Some(Pix { x: x0, y: y0, w, h, rgba });
        }
    }

    if let Some(m) = layer.mask.filter(|m| !m.disabled) {
        if let Some(c) = find(-2).filter(|c| c.len > 2) {
            let [mt, ml, mb, mr] = m.rect;
            if mb > mt && mr > ml {
                let (lw, lh) = ((mr - ml) as usize, (mb - mt) as usize);
                let (x0, cols) = samples(ml, mr, step);
                let (y0, rows) = samples(mt, mb, step);
                if !cols.is_empty() && !rows.is_empty() {
                    let data = read_channel(r, info, c, lw, lh, &cols, &rows)?;
                    out.mask = Some(MaskPix { x: x0, y: y0, w: cols.len(), h: rows.len(), data, default: m.default });
                }
            } else {
                // An empty rectangle: the whole layer is multiplied by the default value.
                out.mask = Some(MaskPix { x: 0, y: 0, w: 0, h: 0, data: Vec::new(), default: m.default });
            }
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------------------------------
// Tests (the fixtures are made by the build script in the repo's test notes; see AEP_SAMPLE-style env vars)
// ------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn text_and_fonts() {
        let mut d = vec![0u8; 10];
        d.extend_from_slice(b"Txt TEXT");
        let s: Vec<u16> = "Hi\rthere".encode_utf16().collect();
        d.extend_from_slice(&(s.len() as u32).to_be_bytes());
        for u in s {
            d.extend_from_slice(&u.to_be_bytes());
        }
        assert_eq!(text_of(&d).as_deref(), Some("Hi\nthere"));
        let eng = b"/ResourceDict << /FontSet [ << /Name (ArialMT) /Script 0 >> << /Name (\xFE\xFF\x00A\x00B) >> ] /Other (x) >>";
        assert_eq!(engine_fonts(eng), vec!["ArialMT".to_string(), "AB".to_string()]);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(&mut Cursor::new(vec![0u8; 100])).is_err());
    }

    #[test]
    fn samples_from_env() {
        let Some(dir) = std::env::var_os("PSD_SAMPLES") else { return };
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let mut f = std::io::BufReader::new(std::fs::File::open(&path).unwrap());
            let info = parse(&mut f).unwrap_or_else(|e| panic!("{name}: {e}"));
            let comp = decode_composite(&mut f, &info, 64).unwrap_or_else(|e| panic!("{name}: {e}"));
            println!(
                "{name}: {}x{} {:?} {}bit big={} layers={} (declared {}) comp={}x{} uniform={} step={} px0={:?} fonts={:?} linked={:?} icc={:?} dpi={:?} err={:?}",
                info.width, info.height, info.mode, info.depth, info.big, info.layers.len(), info.layer_count_declared,
                comp.width, comp.height, comp.uniform, comp.step, &comp.rgba[..4], info.fonts, info.linked, info.icc_name, info.dpi, info.layers_error
            );
            for l in &info.layers {
                println!("   {}{:?} '{}' vis={} op={} {} text={:?} adj={:?}", "  ".repeat(l.depth as usize), l.kind, l.name, l.visible, l.opacity, l.blend, l.text, l.adjustment);
            }
        }
    }
}
