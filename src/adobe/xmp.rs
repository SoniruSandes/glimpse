//! XMP metadata, the one thing every Adobe file format shares.
//!
//! Photoshop (image resource 1060), Illustrator, InDesign and After Effects all embed an XMP packet
//! (`<?xpacket begin ... <?xpacket end`). It carries the creating program, dates, fonts, swatches, page size and,
//! very often, a small JPEG thumbnail (`xmpGImg:image`). This module finds the packet in a file without reading all
//! of it and pulls those things out with plain text scanning (no XML parser needed for what we use).

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

const BEGIN: &[u8] = b"<?xpacket begin";
const END: &[u8] = b"<?xpacket end";
/// Packets bigger than this are cut (thumbnails are ~30-60 KB, whole histories a few hundred KB).
pub const MAX_PACKET: usize = 12 << 20;

#[derive(Default, Clone)]
pub struct Swatch {
    pub name: String,
    pub rgb: [u8; 3],
}

#[derive(Default, Clone)]
pub struct Xmp {
    pub creator_tool: Option<String>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub create_date: Option<String>,
    pub modify_date: Option<String>,
    pub format: Option<String>,
    /// Page / artboard size as the file states it, e.g. "1920 x 1080 Pixels".
    pub page_size: Option<String>,
    pub page_count: Option<u32>,
    /// "RGB", "CMYK", "Grayscale" ... (photoshop:ColorMode or the swatch mode).
    pub color_mode: Option<String>,
    pub icc_profile: Option<String>,
    pub fonts: Vec<String>,
    pub swatches: Vec<Swatch>,
    pub plates: Vec<String>,
    /// Photoshop's own list of text layers: (layer name, text).
    pub text_layers: Vec<(String, String)>,
    pub history_count: usize,
    pub last_agent: Option<String>,
    /// JPEG bytes of the largest embedded thumbnail, with its stated size.
    pub thumbnail: Option<(Vec<u8>, u32, u32)>,
}

// ------------------------------------------------------------------------------------------
// Finding the packet
// ------------------------------------------------------------------------------------------

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() || from > hay.len() - needle.len() {
        return None;
    }
    // memchr-style: jump between candidates of the first byte.
    let first = needle[0];
    let last_start = hay.len() - needle.len();
    let mut i = from;
    while i <= last_start {
        match hay[i..=last_start].iter().position(|&b| b == first) {
            None => return None,
            Some(p) => {
                i += p;
                if &hay[i..i + needle.len()] == needle {
                    return Some(i);
                }
                i += 1;
            }
        }
    }
    None
}

/// The packet in a buffer: from `<?xpacket begin` to the end of `<?xpacket end ...?>`.
pub fn packet_in(data: &[u8]) -> Option<&[u8]> {
    let start = find(data, BEGIN, 0)?;
    let end_tag = find(data, END, start)?;
    let close = find(data, b"?>", end_tag).map(|p| p + 2).unwrap_or(data.len());
    let end = close.min(start + MAX_PACKET).min(data.len());
    Some(&data[start..end])
}

/// Search a file for its XMP packet: both ends first (where programs put it), then, for files of a sane
/// size, the whole thing in 4 MB windows.
pub fn packet_in_file(path: &Path) -> Option<Vec<u8>> {
    const EDGE: u64 = 3 << 20;
    const FULL_SCAN_LIMIT: u64 = 256 << 20;
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();

    let read_at = |file: &mut File, at: u64, n: u64| -> Option<Vec<u8>> {
        file.seek(SeekFrom::Start(at)).ok()?;
        let mut buf = Vec::new();
        file.take(n).read_to_end(&mut buf).ok()?;
        Some(buf)
    };

    // A packet can straddle the edge window, so a hit whose end tag is missing falls through to the full scan.
    let head = read_at(&mut file, 0, EDGE.min(len))?;
    if let Some(p) = packet_in(&head) {
        if find(p, END, 0).is_some() {
            return Some(p.to_vec());
        }
    }
    if len > EDGE {
        let tail_start = len.saturating_sub(EDGE);
        let tail = read_at(&mut file, tail_start, EDGE)?;
        if let Some(p) = packet_in(&tail) {
            if find(p, END, 0).is_some() {
                return Some(p.to_vec());
            }
        }
    }
    if len <= EDGE * 2 || len > FULL_SCAN_LIMIT {
        return None;
    }
    // Windowed scan with an overlap so a packet header on a boundary is still seen.
    let window: u64 = 4 << 20;
    let overlap: u64 = 64;
    let mut at = 0u64;
    while at < len {
        let buf = read_at(&mut file, at, window + overlap)?;
        if let Some(begin) = find(&buf, BEGIN, 0) {
            // Read from the hit to the end of the packet.
            let hit = at + begin as u64;
            let rest = read_at(&mut file, hit, MAX_PACKET as u64)?;
            if let Some(p) = packet_in(&rest) {
                return Some(p.to_vec());
            }
        }
        at += window;
    }
    None
}

// ------------------------------------------------------------------------------------------
// Reading values
// ------------------------------------------------------------------------------------------

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        match rest.find(';') {
            Some(j) if j <= 10 => {
                let ent = &rest[1..j];
                let ch = match ent {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                        u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
                    }
                    _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                    _ => None,
                };
                match ch {
                    Some(c) => {
                        out.push(c);
                        rest = &rest[j + 1..];
                    }
                    None => {
                        out.push('&');
                        rest = &rest[1..];
                    }
                }
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Every value of `name`, as an attribute (`name="v"`) or as element text (`<name>v</name>`), in file order.
fn values(text: &str, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    // Element form.
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut from = 0;
    while let Some(p) = text[from..].find(&open) {
        let at = from + p + open.len();
        from = at;
        // Must be the whole tag name (next char is '>' / space / '/').
        match text[at..].chars().next() {
            Some('>') => {
                if let Some(e) = text[at + 1..].find(&close) {
                    let inner = &text[at + 1..at + 1 + e];
                    if !inner.contains('<') {
                        out.push(decode_entities(inner.trim()));
                    }
                }
            }
            Some(' ') | Some('\n') | Some('\r') | Some('\t') | Some('/') => {}
            _ => {}
        }
    }
    // Attribute form.
    let attr = format!(" {name}=\"");
    let mut from = 0;
    while let Some(p) = text[from..].find(&attr) {
        let at = from + p + attr.len();
        if let Some(e) = text[at..].find('"') {
            out.push(decode_entities(&text[at..at + e]));
            from = at + e;
        } else {
            break;
        }
    }
    out
}

fn first(text: &str, name: &str) -> Option<String> {
    values(text, name).into_iter().find(|v| !v.is_empty())
}

/// The `<rdf:li>` items inside `<name> ... </name>` (a Seq / Bag / Alt), e.g. dc:creator.
fn list_items(text: &str, name: &str) -> Vec<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let Some(s) = text.find(&open) else { return Vec::new() };
    let Some(e) = text[s..].find(&close) else { return Vec::new() };
    let inner = &text[s + open.len()..s + e];
    let mut out = Vec::new();
    let mut rest = inner;
    while let Some(i) = rest.find("<rdf:li") {
        let after = &rest[i..];
        let Some(gt) = after.find('>') else { break };
        if after[..gt].ends_with('/') {
            rest = &after[gt + 1..];
            continue;
        }
        let body = &after[gt + 1..];
        let Some(end) = body.find("</rdf:li>") else { break };
        let item = &body[..end];
        if !item.contains('<') {
            out.push(decode_entities(item.trim()));
        }
        rest = &body[end + 9..];
    }
    out
}

pub fn base64_decode(input: &str) -> Vec<u8> {
    // Entities for line breaks (&#xA; &#10;) can sit inside the data: drop them first.
    let cleaned: String = if input.contains('&') {
        input.replace("&#xA;", "").replace("&#xD;", "").replace("&#10;", "").replace("&#13;", "")
    } else {
        input.to_string()
    };
    let mut out = Vec::with_capacity(cleaned.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for b in cleaned.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue, // whitespace
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

/// The largest JPEG among the `xmpGImg:image` thumbnails.
fn thumbnail(text: &str) -> Option<(Vec<u8>, u32, u32)> {
    let open = "<xmpGImg:image>";
    let close = "</xmpGImg:image>";
    let mut best: Option<(Vec<u8>, u32, u32)> = None;
    let mut from = 0;
    while let Some(p) = text[from..].find(open) {
        let start = from + p;
        let body_start = start + open.len();
        let Some(e) = text[body_start..].find(close) else { break };
        let data = base64_decode(&text[body_start..body_start + e]);
        from = body_start + e + close.len();
        if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
            continue;
        }
        // Size: the tags next to the image (inside the same rdf:li), looked up around it.
        let lo = start.saturating_sub(300);
        let hi = (from + 300).min(text.len());
        let around = &text[floor_boundary(text, lo)..floor_boundary(text, hi)];
        let w = first(around, "xmpGImg:width").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        let h = first(around, "xmpGImg:height").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        if best.as_ref().map_or(true, |b| data.len() > b.0.len()) {
            best = Some((data, w, h));
        }
    }
    best
}

fn floor_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn color_mode_name(code: &str) -> String {
    match code.trim() {
        "0" => "Bitmap",
        "1" => "Grayscale",
        "2" => "Indexed",
        "3" => "RGB",
        "4" => "CMYK",
        "7" => "Multichannel",
        "8" => "Duotone",
        "9" => "Lab",
        other => other,
    }
    .to_string()
}

fn cmyk_to_rgb(c: f32, m: f32, y: f32, k: f32) -> [u8; 3] {
    let f = |v: f32| (255.0 * (1.0 - v / 100.0) * (1.0 - k / 100.0)).round().clamp(0.0, 255.0) as u8;
    [f(c), f(m), f(y)]
}

/// Swatches: every `xmpG:swatchName` starts a block that runs to the next one.
fn swatches(text: &str) -> Vec<Swatch> {
    const TAG: &str = "xmpG:swatchName";
    let mut starts: Vec<usize> = Vec::new();
    let mut from = 0;
    while let Some(p) = text[from..].find(TAG) {
        starts.push(from + p);
        from += p + TAG.len();
        if starts.len() > 4000 {
            break;
        }
    }
    let mut out = Vec::new();
    for (i, &s) in starts.iter().enumerate() {
        let e = starts.get(i + 1).copied().unwrap_or(text.len()).min(s + 1200);
        let s0 = floor_boundary(text, s.saturating_sub(1));
        let block = &text[s0..floor_boundary(text, e)];
        let Some(name) = first(block, TAG) else { continue };
        let mode = first(block, "xmpG:mode").unwrap_or_default().to_ascii_uppercase();
        let num = |k: &str| first(block, k).and_then(|v| v.trim().parse::<f32>().ok());
        let rgb = match mode.as_str() {
            "CMYK" => match (num("xmpG:cyan"), num("xmpG:magenta"), num("xmpG:yellow"), num("xmpG:black")) {
                (Some(c), Some(m), Some(y), Some(k)) => Some(cmyk_to_rgb(c, m, y, k)),
                _ => None,
            },
            "RGB" => match (num("xmpG:red"), num("xmpG:green"), num("xmpG:blue")) {
                (Some(r), Some(g), Some(b)) => Some([r as u8, g as u8, b as u8]),
                _ => None,
            },
            "GRAY" => num("xmpG:gray").map(|g| {
                let v = (255.0 * (1.0 - g / 255.0)).round().clamp(0.0, 255.0) as u8;
                [v, v, v]
            }),
            _ => None,
        };
        if let Some(rgb) = rgb {
            // Illustrator lists the same swatch in several groups; keep each name once.
            if !out.iter().any(|s: &Swatch| s.name == name) {
                out.push(Swatch { name, rgb });
            }
        }
    }
    out
}

fn dedup(mut v: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    v.retain(|s| !s.is_empty() && seen.insert(s.clone()));
    v
}

pub fn parse(packet: &[u8]) -> Xmp {
    let text = String::from_utf8_lossy(packet);
    let text = text.as_ref();
    let mut x = Xmp::default();

    x.creator_tool = first(text, "xmp:CreatorTool");
    x.title = list_items(text, "dc:title").into_iter().find(|s| !s.is_empty());
    x.author = {
        let a = list_items(text, "dc:creator");
        (!a.is_empty()).then(|| a.join(", "))
    };
    x.create_date = first(text, "xmp:CreateDate");
    x.modify_date = first(text, "xmp:ModifyDate");
    x.format = first(text, "dc:format");
    x.page_count = first(text, "xmpTPg:NPages").and_then(|v| v.trim().parse().ok());
    x.icc_profile = first(text, "photoshop:ICCProfile");
    x.color_mode = first(text, "photoshop:ColorMode").map(|c| color_mode_name(&c));

    // Page size: <xmpTPg:MaxPageSize stDim:w=".." stDim:h=".." stDim:unit="..">, or child elements.
    if let Some(p) = text.find("xmpTPg:MaxPageSize") {
        let end = floor_boundary(text, (p + 500).min(text.len()));
        let block = &text[p..end];
        let w = first(block, "stDim:w");
        let h = first(block, "stDim:h");
        let unit = first(block, "stDim:unit").unwrap_or_default();
        if let (Some(w), Some(h)) = (w, h) {
            let fmt = |v: &str| {
                v.parse::<f64>().map(|f| if f.fract() == 0.0 { format!("{}", f as i64) } else { format!("{f:.2}") }).unwrap_or_else(|_| v.to_string())
            };
            x.page_size = Some(format!("{} × {} {}", fmt(&w), fmt(&h), unit).trim().to_string());
        }
    }

    // Font names; the bare family is only a fallback (it would list "Arial" next to "Arial-BoldMT").
    x.fonts = dedup(values(text, "stFnt:fontName"));
    if x.fonts.is_empty() {
        x.fonts = dedup(values(text, "stFnt:fontFamily"));
    }
    x.plates = dedup(list_items(text, "xmpTPg:PlateNames"));
    x.swatches = swatches(text);
    if x.color_mode.is_none() {
        if let Some(mode) = first(text, "xmpG:mode") {
            x.color_mode = Some(mode);
        }
    }

    // Photoshop's text layers: <photoshop:TextLayers><rdf:Bag><rdf:li photoshop:LayerName=".." photoshop:LayerText=".."/>
    let mut from = 0;
    while let Some(p) = text[from..].find("photoshop:LayerName=\"") {
        let at = from + p;
        let end = floor_boundary(text, (at + 8000).min(text.len()));
        let seg = &text[at..end];
        let tag_end = seg.find("/>").or_else(|| seg.find('>')).unwrap_or(seg.len());
        let tag = &seg[..tag_end];
        if let (Some(name), Some(txt)) = (first(&format!(" {tag}"), "photoshop:LayerName"), first(&format!(" {tag}"), "photoshop:LayerText")) {
            if x.text_layers.len() < 500 {
                x.text_layers.push((name, txt));
            }
        }
        from = at + 20;
    }

    // History: count the stEvt:action entries; the last software agent names the program that saved last.
    let actions = values(text, "stEvt:action");
    x.history_count = actions.len();
    x.last_agent = values(text, "stEvt:softwareAgent").into_iter().last();

    x.thumbnail = thumbnail(text);
    x
}

/// Illustrator / Photoshop version text from CreatorTool, e.g. "Adobe Illustrator 28.4 (Windows)".
pub fn short_tool(tool: &str) -> String {
    tool.trim().trim_start_matches("Adobe ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmp:CreatorTool="Adobe Illustrator 28.4 (Windows)" xmp:CreateDate="2024-01-02T10:00:00+01:00"
 photoshop:ColorMode="4" photoshop:ICCProfile="U.S. Web Coated (SWOP) v2">
<dc:title><rdf:Alt><rdf:li xml:lang="x-default">Poster &amp; Flyer</rdf:li></rdf:Alt></dc:title>
<dc:creator><rdf:Seq><rdf:li>Ann</rdf:li><rdf:li>Bob</rdf:li></rdf:Seq></dc:creator>
<xmpTPg:MaxPageSize stDim:w="210.000000" stDim:h="297" stDim:unit="Millimeters"/>
<xmpTPg:NPages>3</xmpTPg:NPages>
<xmpTPg:Fonts><rdf:Bag><rdf:li stFnt:fontName="Arial-BoldMT" stFnt:fontFamily="Arial"/><rdf:li stFnt:fontName="Helvetica"/></rdf:Bag></xmpTPg:Fonts>
<xmpTPg:SwatchGroups><rdf:Seq><rdf:li><xmpG:Colorants><rdf:Seq>
<rdf:li xmpG:swatchName="Red" xmpG:mode="RGB" xmpG:type="PROCESS" xmpG:red="255" xmpG:green="0" xmpG:blue="0"/>
<rdf:li><rdf:Description xmpG:swatchName="C=0 M=100 Y=100 K=0" xmpG:mode="CMYK" xmpG:type="PROCESS" xmpG:cyan="0.000000" xmpG:magenta="100.000000" xmpG:yellow="100.000000" xmpG:black="0.000000"/></rdf:li>
</rdf:Seq></xmpG:Colorants></rdf:li></rdf:Seq></xmpTPg:SwatchGroups>
<xmpMM:History><rdf:Seq><rdf:li stEvt:action="saved" stEvt:softwareAgent="Adobe Illustrator 28.4"/><rdf:li stEvt:action="saved" stEvt:softwareAgent="Adobe Illustrator 29.0"/></rdf:Seq></xmpMM:History>
<xmp:Thumbnails><rdf:Alt><rdf:li rdf:parseType="Resource"><xmpGImg:width>256</xmpGImg:width><xmpGImg:height>128</xmpGImg:height><xmpGImg:format>JPEG</xmpGImg:format>
<xmpGImg:image>/9j/4AAQ&#xA;SkZJRgAB</xmpGImg:image></rdf:li></rdf:Alt></xmp:Thumbnails>
</rdf:Description></rdf:RDF></x:xmpmeta>
<?xpacket end="w"?>"#;

    #[test]
    fn parses_fields() {
        let x = parse(SAMPLE.as_bytes());
        assert_eq!(x.creator_tool.as_deref(), Some("Adobe Illustrator 28.4 (Windows)"));
        assert_eq!(x.title.as_deref(), Some("Poster & Flyer"));
        assert_eq!(x.author.as_deref(), Some("Ann, Bob"));
        assert_eq!(x.color_mode.as_deref(), Some("CMYK"));
        assert_eq!(x.page_size.as_deref(), Some("210 × 297 Millimeters"));
        assert_eq!(x.page_count, Some(3));
        assert_eq!(x.fonts, vec!["Arial-BoldMT", "Helvetica"]);
        assert_eq!(x.history_count, 2);
        assert_eq!(x.last_agent.as_deref(), Some("Adobe Illustrator 29.0"));
        assert_eq!(x.swatches.len(), 2);
        assert_eq!(x.swatches[0].rgb, [255, 0, 0]);
        assert_eq!(x.swatches[1].rgb, [255, 0, 0]); // CMYK 0/100/100/0
    }

    #[test]
    fn thumbnail_and_base64() {
        let x = parse(SAMPLE.as_bytes());
        let (jpeg, w, h) = x.thumbnail.expect("thumbnail");
        assert_eq!((w, h), (256, 128));
        assert_eq!(&jpeg[..4], &[0xFF, 0xD8, 0xFF, 0xE0]);
        assert_eq!(base64_decode("TWFu"), b"Man");
        assert_eq!(base64_decode("TWE="), b"Ma");
    }

    #[test]
    fn finds_packet_in_noise() {
        let mut data = vec![0u8; 500];
        data.extend_from_slice(SAMPLE.as_bytes());
        data.extend_from_slice(&[1, 2, 3]);
        let p = packet_in(&data).unwrap();
        assert!(p.starts_with(BEGIN) && p.ends_with(b"?>"));
    }

    #[test]
    fn text_layers() {
        let s = r#"<?xpacket begin=""?><photoshop:TextLayers><rdf:Bag><rdf:li photoshop:LayerName="Title" photoshop:LayerText="Hello &amp; bye"/></rdf:Bag></photoshop:TextLayers><?xpacket end="w"?>"#;
        let x = parse(s.as_bytes());
        assert_eq!(x.text_layers, vec![("Title".to_string(), "Hello & bye".to_string())]);
    }
}
