//! Blender `.blend` files, pure Rust, no Blender needed.
//!
//! A .blend file is a list of memory blocks plus a type table (the "DNA") describing every struct that was in
//! Blender's memory when it saved. We read the DNA, then follow the old-address pointers between blocks: scene ->
//! view layer -> collections -> objects -> mesh arrays / materials. Field positions come from the DNA by name, so
//! the many layout changes between Blender versions only matter where names or storage changed:
//!   - up to 3.4: positions / loops / polygons are legacy structs (MVert, MLoop, MPoly) in custom-data layers
//!   - 3.5 - 4.x: attributes by name ("position", ".corner_vert", "sharp_face", UV maps...) in custom-data layers
//!   - 5.0: the same names inside "attribute storage" (tried as a fallback)
//! Compressed files (File > Save As > Compress) are unpacked in memory: gzip (older Blender) and Zstandard (3.0+).
//!
//! What is shown, like Blender's viewport would:
//!   - the objects of the scene (the view layer in 2.8+, the visible layers in 2.7x), at their object transforms
//!     (parents, delta transforms; the matrix Blender saved when the file has it), including collection instances
//!   - objects hidden in the viewport or displayed as bounds / wire are left out; so are objects of hidden collections
//!   - objects of switched-off collections / layers (an excluded "Assets" collection...) are "extras": shown when they
//!     sit inside the scene, otherwise hidden behind the B key
//!   - enabled Mirror and Subdivision Surface (Catmull-Clark) modifiers are applied, in stack order, within a size
//!     budget; Auto Smooth and Edge Split angles limit the smooth shading; other modifiers (Array, Bevel, Boolean,
//!     Geometry Nodes...) are not applied
//!   - smooth / flat shading per face, material base colours and image textures from the node tree (packed images
//!     or files next to the .blend), the first UV map
//!   - the scene's light (a sun, else the strongest lamp) lights the model; without a lamp the camera light is used
//!   - big environment objects (floor, dome, studio walls) are hidden by default; B shows them
//! Not shown: procedural / node-only shaders, geometry nodes, particles, curves, text, rigs' poses, shape keys.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
};

use super::*;

/// Largest unpacked size of a compressed .blend.
const MAX_BLEND: u64 = 3 << 30;

struct Block {
    code: [u8; 4],
    off: usize,
    size: usize,
    old: u64,
    /// Index of the struct (in the DNA) stored in this block.
    sdna: usize,
}

struct Field {
    name: String,
    off: usize,
    size: usize,
}

struct Struct {
    name: String,
    size: usize,
    fields: Vec<Field>,
}

impl Struct {
    fn field(&self, name: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.name == name)
    }
}

struct Dna {
    structs: Vec<Struct>,
    by_name: HashMap<String, usize>,
}

impl Dna {
    fn get(&self, name: &str) -> Option<&Struct> {
        self.by_name.get(name).map(|&i| &self.structs[i])
    }
}

struct BlendFile {
    d: Vec<u8>,
    /// Pointer size in the file: 4 or 8.
    ptr: usize,
    be: bool,
    version: String,
    blocks: Vec<Block>,
    by_old: HashMap<u64, usize>,
    dna: Dna,
}

fn rd16(d: &[u8], be: bool, o: usize) -> Result<u16, String> {
    let a: [u8; 2] = d.get(o..o + 2).and_then(|s| s.try_into().ok()).ok_or("Truncated .blend file")?;
    Ok(if be { u16::from_be_bytes(a) } else { u16::from_le_bytes(a) })
}

fn rd32(d: &[u8], be: bool, o: usize) -> Result<u32, String> {
    let a: [u8; 4] = d.get(o..o + 4).and_then(|s| s.try_into().ok()).ok_or("Truncated .blend file")?;
    Ok(if be { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) })
}

fn rd64(d: &[u8], be: bool, o: usize) -> Result<u64, String> {
    let a: [u8; 8] = d.get(o..o + 8).and_then(|s| s.try_into().ok()).ok_or("Truncated .blend file")?;
    Ok(if be { u64::from_be_bytes(a) } else { u64::from_le_bytes(a) })
}

fn cstr_at(b: &[u8], p: usize) -> Result<(String, usize), String> {
    let rest = b.get(p..).ok_or("Damaged Blender type table")?;
    let len = rest.iter().position(|&c| c == 0).ok_or("Damaged Blender type table")?;
    Ok((String::from_utf8_lossy(&rest[..len]).into_owned(), len))
}

fn parse_dna(b: &[u8], be: bool, ptr: usize) -> Result<Dna, String> {
    let bad = || "Damaged Blender type table".to_string();
    let tag = |p: usize, t: &[u8; 4]| b.get(p..p + 4) == Some(&t[..]);
    if !tag(0, b"SDNA") || !tag(4, b"NAME") {
        return Err(bad());
    }
    let mut p = 8;
    let n = rd32(b, be, p)? as usize;
    p += 4;
    if n > 1_000_000 {
        return Err(bad());
    }
    let mut names: Vec<String> = Vec::with_capacity(n);
    for _ in 0..n {
        let (s, len) = cstr_at(b, p)?;
        names.push(s);
        p += len + 1;
    }
    p = (p + 3) & !3;
    if !tag(p, b"TYPE") {
        return Err(bad());
    }
    p += 4;
    let ntypes = rd32(b, be, p)? as usize;
    p += 4;
    if ntypes > 1_000_000 {
        return Err(bad());
    }
    let mut types: Vec<String> = Vec::with_capacity(ntypes);
    for _ in 0..ntypes {
        let (s, len) = cstr_at(b, p)?;
        types.push(s);
        p += len + 1;
    }
    p = (p + 3) & !3;
    if !tag(p, b"TLEN") {
        return Err(bad());
    }
    p += 4;
    let mut tlen: Vec<usize> = Vec::with_capacity(ntypes);
    for _ in 0..ntypes {
        tlen.push(rd16(b, be, p)? as usize);
        p += 2;
    }
    p = (p + 3) & !3;
    if !tag(p, b"STRC") {
        return Err(bad());
    }
    p += 4;
    let nstructs = rd32(b, be, p)? as usize;
    p += 4;
    if nstructs > 1_000_000 {
        return Err(bad());
    }
    let mut structs: Vec<Struct> = Vec::with_capacity(nstructs);
    let mut by_name = HashMap::new();
    for si in 0..nstructs {
        let ty = rd16(b, be, p)? as usize;
        let nf = rd16(b, be, p + 2)? as usize;
        p += 4;
        let mut fields = Vec::with_capacity(nf);
        let mut off = 0usize;
        for _ in 0..nf {
            let ft = rd16(b, be, p)? as usize;
            let fname = rd16(b, be, p + 2)? as usize;
            p += 4;
            let raw = names.get(fname).ok_or_else(bad)?;
            let tsize = *tlen.get(ft).ok_or_else(bad)?;
            let is_ptr = raw.starts_with('*') || raw.starts_with("(*");
            let dims: usize = raw
                .split('[')
                .skip(1)
                .map(|part| part.split(']').next().and_then(|n| n.trim().parse::<usize>().ok()).unwrap_or(1))
                .product();
            let unit = if is_ptr { ptr } else { tsize };
            let size = unit * dims;
            let clean: String = raw
                .trim_start_matches(|c: char| c == '*' || c == '(')
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            fields.push(Field { name: clean, off, size });
            off += size;
        }
        let name = types.get(ty).ok_or_else(bad)?.clone();
        let size = *tlen.get(ty).ok_or_else(bad)?;
        by_name.entry(name.clone()).or_insert(si);
        structs.push(Struct { name, size, fields });
    }
    Ok(Dna { structs, by_name })
}

fn pretty_version(v: &str) -> String {
    match v.len() {
        3 => format!("{}.{}", &v[..1], &v[1..]),
        4 => format!("{}.{}", v[..2].trim_start_matches('0'), &v[2..]),
        _ => v.to_string(),
    }
}

fn decode_zstd_frame(frame: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
    let mut decoder = ruzstd::decoding::StreamingDecoder::new(frame)
        .map_err(|e| format!("Can't unpack this Zstandard-compressed .blend: {e:?}"))?;
    let mut chunk = vec![0u8; 1 << 20];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&chunk[..n]);
                if out.len() as u64 > crate::limits::bytes(MAX_BLEND) {
                    return Err("This .blend is too large to unpack for a preview".into());
                }
            }
            Err(e) => return Err(format!("Can't unpack this Zstandard-compressed .blend: {e}")),
        }
    }
    Ok(())
}

/// Unpack a Zstandard-compressed .blend (pure Rust). Blender writes a sequence of frames followed by a seek table.
fn unzstd(d: &[u8]) -> Result<Vec<u8>, String> {
    let mut seek_table = None;
    if d.len() > 17 && d[d.len() - 4..] == [0xB1, 0xEA, 0x92, 0x8F] {
        // Footer: frame count (4), descriptor (1), magic (4). Entries are 8 bytes, 12 with checksums.
        let frames = rd32(d, false, d.len() - 9)? as usize;
        let descriptor = d[d.len() - 5];
        if descriptor & 0x7f != 0 {
            return Err("Unsupported Zstandard seek-table descriptor in .blend".into());
        }
        let entry_size = if descriptor & 0x80 != 0 { 12 } else { 8 };
        let table_size = frames
            .checked_mul(entry_size)
            .and_then(|n| n.checked_add(8 + 9))
            .ok_or("Invalid Zstandard seek table in .blend")?;
        if table_size > d.len() {
            return Err("Invalid Zstandard seek table in .blend".into());
        }
        let table_start = d.len() - table_size;
        if rd32(d, false, table_start)? != 0x184D_2A5E
            || rd32(d, false, table_start + 4)? as usize != table_size - 8
        {
            return Err("Invalid Zstandard seek table in .blend".into());
        }
        let mut compressed_total = 0usize;
        let mut sizes = Vec::with_capacity(frames);
        for i in 0..frames {
            let entry = table_start + 8 + i * entry_size;
            let compressed = rd32(d, false, entry)? as usize;
            let decompressed = rd32(d, false, entry + 4)? as usize;
            compressed_total = compressed_total.checked_add(compressed).ok_or("Invalid Zstandard seek table in .blend")?;
            sizes.push((compressed, decompressed));
        }
        if compressed_total != table_start {
            return Err("Invalid Zstandard seek table in .blend".into());
        }
        seek_table = Some((table_start, sizes));
    }

    if let Some((frames_end, sizes)) = seek_table {
        let mut out = Vec::new();
        let mut offset = 0usize;
        for (compressed, decompressed) in sizes {
            let end = offset.checked_add(compressed).ok_or("Invalid Zstandard seek table in .blend")?;
            let frame = d.get(offset..end).ok_or("Invalid Zstandard seek table in .blend")?;
            let before = out.len();
            decode_zstd_frame(frame, &mut out)?;
            if out.len() - before != decompressed {
                return Err("Zstandard frame size does not match the seek table in .blend".into());
            }
            offset = end;
        }
        if offset != frames_end {
            return Err("Invalid Zstandard seek table in .blend".into());
        }
        return Ok(out);
    }

    let mut decoder = ruzstd::decoding::StreamingDecoder::new(d)
        .map_err(|e| format!("Can't unpack this Zstandard-compressed .blend: {e:?}"))?;
    let mut out = Vec::new();
    let mut chunk = vec![0u8; 1 << 20];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&chunk[..n]);
                if out.len() as u64 > crate::limits::bytes(MAX_BLEND) {
                    return Err("This .blend is too large to unpack for a preview".into());
                }
            }
            Err(e) => {
                if out.starts_with(b"BLENDER") && out.len() > 1024 {
                    break;
                }
                return Err(format!("Can't unpack this Zstandard-compressed .blend: {e}"));
            }
        }
    }
    Ok(out)
}

fn open(path: &Path) -> Result<BlendFile, String> {
    let mut d = std::fs::read(fs_path(path)).map_err(|e| e.to_string())?;
    if d.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        let limit = crate::limits::bytes(MAX_BLEND);
        flate2::read::GzDecoder::new(&d[..])
            .take(limit)
            .read_to_end(&mut out)
            .map_err(|e| format!("Can't unpack this compressed .blend: {e}"))?;
        d = out;
    } else if d.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        d = unzstd(&d)?; // Blender 3.0+ "Compress" option
    }
    if d.len() < 12 || &d[..7] != b"BLENDER" {
        return Err("This isn't a Blender file".into());
    }
    // Old header: BLENDER + pointer size ('_' = 4, '-' = 8) + endianness ('v' little, 'V' big) + 3-digit version.
    // New header (5.0+): BLENDER + 2-digit header size + '-' + 2-digit format + endianness + 4-digit version.
    let (hdr_len, ptr, be, version, large) = if d[7].is_ascii_digit() {
        let hl: usize = std::str::from_utf8(&d[7..9]).ok().and_then(|s| s.parse().ok()).ok_or("Unreadable .blend header")?;
        if hl < 17 || d.len() < hl {
            return Err("Unreadable .blend header".into());
        }
        (hl, 8usize, d[12] == b'V', String::from_utf8_lossy(&d[13..17]).into_owned(), true)
    } else {
        (12usize, if d[7] == b'-' { 8usize } else { 4usize }, d[8] == b'V', String::from_utf8_lossy(&d[9..12]).into_owned(), false)
    };

    let bh = if large { 32 } else if ptr == 8 { 24 } else { 20 };
    let mut blocks: Vec<Block> = Vec::new();
    let mut off = hdr_len;
    while off + bh <= d.len() {
        let code = [d[off], d[off + 1], d[off + 2], d[off + 3]];
        if &code == b"ENDB" {
            break;
        }
        let (size, old, sdna) = if large {
            (rd64(&d, be, off + 16)? as usize, rd64(&d, be, off + 8)?, rd32(&d, be, off + 4)? as usize)
        } else if ptr == 8 {
            (rd32(&d, be, off + 4)? as usize, rd64(&d, be, off + 8)?, rd32(&d, be, off + 16)? as usize)
        } else {
            (rd32(&d, be, off + 4)? as usize, rd32(&d, be, off + 8)? as u64, rd32(&d, be, off + 12)? as usize)
        };
        let data_off = off + bh;
        let Some(end) = data_off.checked_add(size) else { break };
        if end > d.len() {
            break; // truncated file: use what is there
        }
        blocks.push(Block { code, off: data_off, size, old, sdna });
        off = end;
    }

    let dna_block = blocks.iter().find(|b| &b.code == b"DNA1").ok_or("This .blend has no type table")?;
    let dna = parse_dna(&d[dna_block.off..dna_block.off + dna_block.size], be, ptr)?;
    let mut by_old = HashMap::new();
    for (i, b) in blocks.iter().enumerate() {
        if b.old != 0 {
            by_old.entry(b.old).or_insert(i);
        }
    }
    Ok(BlendFile { d, ptr, be, version, blocks, by_old, dna })
}

impl BlendFile {
    fn arr<const N: usize>(&self, buf: &[u8], o: usize) -> Option<[u8; N]> {
        let s = buf.get(o..o.checked_add(N)?)?;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Some(a)
    }

    fn i16_at(&self, buf: &[u8], o: usize) -> Option<i16> {
        let a = self.arr::<2>(buf, o)?;
        Some(if self.be { i16::from_be_bytes(a) } else { i16::from_le_bytes(a) })
    }

    fn i32_at(&self, buf: &[u8], o: usize) -> Option<i32> {
        let a = self.arr::<4>(buf, o)?;
        Some(if self.be { i32::from_be_bytes(a) } else { i32::from_le_bytes(a) })
    }

    fn f32_at(&self, buf: &[u8], o: usize) -> Option<f32> {
        let a = self.arr::<4>(buf, o)?;
        Some(if self.be { f32::from_be_bytes(a) } else { f32::from_le_bytes(a) })
    }

    /// An old-address pointer stored at `o`.
    fn ptr_at(&self, buf: &[u8], o: usize) -> Option<u64> {
        if self.ptr == 8 {
            let a = self.arr::<8>(buf, o)?;
            Some(if self.be { u64::from_be_bytes(a) } else { u64::from_le_bytes(a) })
        } else {
            let a = self.arr::<4>(buf, o)?;
            let v = if self.be { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) };
            Some(v as u64)
        }
    }

    /// A whole-number field (1, 2, 4 or 8 bytes) of the struct that starts at `base` in `buf`.
    fn int_field(&self, buf: &[u8], base: usize, f: &Field) -> Option<i64> {
        let o = base.checked_add(f.off)?;
        match f.size {
            1 => buf.get(o).map(|&b| b as i8 as i64),
            2 => self.i16_at(buf, o).map(|v| v as i64),
            4 => self.i32_at(buf, o).map(|v| v as i64),
            8 => {
                let a = self.arr::<8>(buf, o)?;
                Some(if self.be { i64::from_be_bytes(a) } else { i64::from_le_bytes(a) })
            }
            _ => None,
        }
    }

    fn floats_field<const N: usize>(&self, buf: &[u8], base: usize, f: &Field) -> Option<[f32; N]> {
        let mut out = [0.0f32; N];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.f32_at(buf, base.checked_add(f.off)?.checked_add(i * 4)?)?;
        }
        Some(out)
    }

    fn bytes(&self, b: &Block) -> &[u8] {
        &self.d[b.off..b.off + b.size]
    }

    fn block_of(&self, ptr: u64) -> Option<&Block> {
        if ptr == 0 {
            return None;
        }
        self.by_old.get(&ptr).map(|&i| &self.blocks[i])
    }

    fn data_of(&self, ptr: u64) -> Option<&[u8]> {
        self.block_of(ptr).map(|b| self.bytes(b))
    }
}

fn code_is(b: &Block, code: &str) -> bool {
    let n = code.as_bytes();
    b.code.len() >= n.len() && &b.code[..n.len()] == n && b.code[n.len()..].iter().all(|&x| x == 0)
}

fn name_in(buf: &[u8], off: usize, max: usize) -> String {
    let end = off.saturating_add(max).min(buf.len());
    let bytes = buf.get(off..end).unwrap_or(&[]);
    let len = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..len]).into_owned()
}

// ------------------------------------------------------------------------------------------
// Mesh data
// ------------------------------------------------------------------------------------------

/// One named array of mesh data: where it lives (0 point, 1 edge, 2 face, 3 corner), its legacy layer type
/// number (or -1), its name and its raw bytes.
struct Attr<'a> {
    domain: u8,
    ty: i32,
    name: String,
    data: &'a [u8],
}

/// Layers of a CustomData struct located at `cd_off` inside the mesh block `mb`.
fn custom_layers<'a>(f: &'a BlendFile, mb: &'a [u8], cd_off: usize, domain: u8, out: &mut Vec<Attr<'a>>) {
    let Some(cd) = f.dna.get("CustomData") else { return };
    let (Some(layers_f), Some(total_f)) = (cd.field("layers"), cd.field("totlayer")) else { return };
    let Some(ptr) = f.ptr_at(mb, cd_off + layers_f.off) else { return };
    let Some(total) = f.i32_at(mb, cd_off + total_f.off) else { return };
    let Some(layer_bytes) = f.data_of(ptr) else { return };
    let Some(ls) = f.dna.get("CustomDataLayer") else { return };
    let (Some(ty_f), Some(name_f), Some(data_f)) = (ls.field("type"), ls.field("name"), ls.field("data")) else { return };
    if ls.size == 0 {
        return;
    }
    for i in 0..total.max(0) as usize {
        let base = i * ls.size;
        if base + ls.size > layer_bytes.len() {
            break;
        }
        let ty = f.i32_at(layer_bytes, base + ty_f.off).unwrap_or(-1);
        let name = name_in(layer_bytes, base + name_f.off, name_f.size);
        let data = f.ptr_at(layer_bytes, base + data_f.off).and_then(|p| f.data_of(p)).unwrap_or(&[]);
        out.push(Attr { domain, ty, name, data });
    }
}

/// Blender 5.0 style: attributes in an "attribute storage" struct of the mesh.
fn storage_attrs<'a>(f: &'a BlendFile, mesh_st: &Struct, mb: &'a [u8], out: &mut Vec<Attr<'a>>) {
    let Some(sf) = mesh_st.field("attribute_storage") else { return };
    let Some(ss) = f.dna.get("AttributeStorage") else { return };
    let (Some(list_f), Some(num_f)) = (ss.field("dna_attributes"), ss.field("dna_attributes_num")) else { return };
    let Some(ptr) = f.ptr_at(mb, sf.off + list_f.off) else { return };
    let Some(num) = f.i32_at(mb, sf.off + num_f.off) else { return };
    let Some(list) = f.data_of(ptr) else { return };
    let Some(at) = f.dna.get("Attribute") else { return };
    let (Some(name_f), Some(dom_f), Some(kind_f), Some(data_f)) =
        (at.field("name"), at.field("domain"), at.field("storage_type"), at.field("data"))
    else {
        return;
    };
    let array = f.dna.get("AttributeArray");
    let num = num.max(0) as usize;
    for i in 0..num {
        // The list is either an array of Attribute structs or an array of pointers to them.
        let (buf, base): (&[u8], usize) = if at.size > 0 && list.len() >= num * at.size {
            (list, i * at.size)
        } else {
            let Some(p) = f.ptr_at(list, i * f.ptr) else { continue };
            let Some(b) = f.data_of(p) else { continue };
            (b, 0)
        };
        let name = f
            .ptr_at(buf, base + name_f.off)
            .and_then(|p| f.data_of(p))
            .map(|s| name_in(s, 0, s.len()))
            .unwrap_or_default();
        let domain = f.int_field(buf, base, dom_f).unwrap_or(-1);
        let kind = f.int_field(buf, base, kind_f).unwrap_or(-1);
        if !(0..=3).contains(&domain) || kind != 0 {
            continue; // not point / edge / face / corner data, or not a plain array
        }
        let Some(array_st) = array else { continue };
        let (Some(ad), Some(_size)) = (array_st.field("data"), array_st.field("size")) else { continue };
        let Some(holder) = f.ptr_at(buf, base + data_f.off).and_then(|p| f.data_of(p)) else { continue };
        let data = f.ptr_at(holder, ad.off).and_then(|p| f.data_of(p)).unwrap_or(&[]);
        out.push(Attr { domain: domain as u8, ty: -1, name, data });
    }
}

#[derive(Clone)]
struct MeshData {
    pos: Vec<V3>,
    corner_vert: Vec<u32>,
    /// (first corner, corner count) per face
    faces: Vec<(usize, usize)>,
    mat: Vec<i32>,
    sharp: Vec<bool>,
    uv: Option<Vec<[f32; 2]>>,
    /// old addresses of the materials
    mats: Vec<u64>,
}

/// For error messages: the attribute names found and the mesh struct's data-related field names.
fn describe(attrs: &[Attr], st: &Struct) -> String {
    let mut names: Vec<&str> = attrs.iter().map(|a| a.name.as_str()).filter(|n| !n.is_empty()).take(16).collect();
    names.sort_unstable();
    names.dedup();
    let fields: Vec<&str> = st
        .fields
        .iter()
        .map(|f| f.name.as_str())
        .filter(|n| n.contains("data") || n.contains("attr") || n.contains("offset") || n.contains("storage"))
        .take(12)
        .collect();
    format!("{}; fields: {}", names.join(", "), fields.join(", "))
}

fn read_mesh(f: &BlendFile, b: &Block) -> Result<MeshData, String> {
    let mb = f.bytes(b);
    let st = f.dna.structs.get(b.sdna).ok_or("Mesh has no type information")?;

    let mut attrs: Vec<Attr> = Vec::new();
    let sets: [(&[&str], u8); 4] = [
        (&["vert_data", "vdata"], 0),
        (&["edge_data", "edata"], 1),
        (&["face_data", "pdata"], 2),
        (&["corner_data", "ldata"], 3),
    ];
    for (names, domain) in sets {
        if let Some(fld) = names.iter().find_map(|n| st.field(n)) {
            custom_layers(f, mb, fld.off, domain, &mut attrs);
        }
    }
    storage_attrs(f, st, mb, &mut attrs);

    // Positions
    let pos: Vec<V3> = if let Some(a) = attrs.iter().find(|a| a.name == "position") {
        a.data
            .chunks_exact(12)
            .map(|c| [f.f32_at(c, 0).unwrap_or(0.0), f.f32_at(c, 4).unwrap_or(0.0), f.f32_at(c, 8).unwrap_or(0.0)])
            .collect()
    } else if let Some(a) = attrs.iter().find(|a| a.domain == 0 && a.ty == 0) {
        let stride = f.dna.get("MVert").map_or(20, |s| s.size).max(12);
        a.data
            .chunks_exact(stride)
            .map(|c| [f.f32_at(c, 0).unwrap_or(0.0), f.f32_at(c, 4).unwrap_or(0.0), f.f32_at(c, 8).unwrap_or(0.0)])
            .collect()
    } else {
        return Err(format!("no vertex positions found (mesh attributes seen: {})", describe(&attrs, st)));
    };

    // Which vertex each face corner uses
    let corner_vert: Vec<u32> = if let Some(a) = attrs.iter().find(|a| a.name == ".corner_vert") {
        a.data.chunks_exact(4).map(|c| f.i32_at(c, 0).unwrap_or(0).max(0) as u32).collect()
    } else if let Some(a) = attrs.iter().find(|a| a.domain == 3 && a.ty == 26) {
        let stride = f.dna.get("MLoop").map_or(8, |s| s.size).max(4);
        a.data.chunks_exact(stride).map(|c| f.i32_at(c, 0).unwrap_or(0).max(0) as u32).collect()
    } else {
        return Err(format!("no face corner data found (mesh attributes seen: {})", describe(&attrs, st)));
    };

    // Faces: offsets array (3.6+), or legacy MPoly structs
    let mut faces: Vec<(usize, usize)> = Vec::new();
    let mut mat: Vec<i32> = Vec::new();
    let mut sharp: Vec<bool> = Vec::new();
    let offsets_field = st.field("face_offset_indices").or_else(|| st.field("poly_offset_indices"));
    if let Some(data) = offsets_field.and_then(|fl| f.ptr_at(mb, fl.off)).and_then(|p| f.data_of(p)) {
        let offs: Vec<usize> = data.chunks_exact(4).map(|c| f.i32_at(c, 0).unwrap_or(0).max(0) as usize).collect();
        for w in offs.windows(2) {
            faces.push((w[0], w[1].saturating_sub(w[0])));
        }
    } else if let Some(a) = attrs.iter().find(|a| a.domain == 2 && a.ty == 25) {
        let mp = f.dna.get("MPoly");
        let off = |name: &str, default: usize| mp.and_then(|s| s.field(name)).map_or(default, |x| x.off);
        let stride = mp.map_or(12, |s| s.size).max(12);
        let (o_start, o_total, o_mat, o_flag) = (off("loopstart", 0), off("totloop", 4), off("mat_nr", 8), off("flag", 10));
        for c in a.data.chunks_exact(stride) {
            faces.push((
                f.i32_at(c, o_start).unwrap_or(0).max(0) as usize,
                f.i32_at(c, o_total).unwrap_or(0).max(0) as usize,
            ));
            mat.push(f.i16_at(c, o_mat).unwrap_or(0) as i32);
            sharp.push(c.get(o_flag).map_or(false, |&fl| fl & 1 == 0)); // ME_SMOOTH = 1
        }
    }
    if faces.is_empty() {
        return Err(format!("no faces found (mesh attributes seen: {})", describe(&attrs, st)));
    }
    if mat.is_empty() {
        if let Some(a) = attrs.iter().find(|a| a.name == "material_index") {
            mat = a.data.chunks_exact(4).map(|c| f.i32_at(c, 0).unwrap_or(0)).collect();
        }
    }
    if sharp.is_empty() {
        if let Some(a) = attrs.iter().find(|a| a.name == "sharp_face") {
            sharp = a.data.iter().map(|&v| v != 0).collect();
        }
    }

    // First UV map: legacy MLoopUV layer (type 16) or a float2 corner attribute.
    let ncorner = corner_vert.len();
    let uv = attrs.iter().filter(|a| a.domain == 3).find_map(|a| {
        if a.ty == 16 {
            let stride = f.dna.get("MLoopUV").map_or(12, |s| s.size).max(8);
            let v: Vec<[f32; 2]> =
                a.data.chunks_exact(stride).map(|c| [f.f32_at(c, 0).unwrap_or(0.0), f.f32_at(c, 4).unwrap_or(0.0)]).collect();
            if v.len() == ncorner { Some(v) } else { None }
        } else if a.ty != 26 && !a.name.starts_with('.') && ncorner > 0 && a.data.len() == ncorner * 8 {
            Some(
                a.data
                    .chunks_exact(8)
                    .map(|c| [f.f32_at(c, 0).unwrap_or(0.0), f.f32_at(c, 4).unwrap_or(0.0)])
                    .collect(),
            )
        } else {
            None
        }
    });

    // Material pointers
    let mats: Vec<u64> = st
        .field("mat")
        .and_then(|fl| f.ptr_at(mb, fl.off))
        .and_then(|p| f.data_of(p))
        .map(|data| data.chunks_exact(f.ptr).filter_map(|c| f.ptr_at(c, 0)).collect())
        .unwrap_or_default();

    Ok(MeshData { pos, corner_vert, faces, mat, sharp, uv, mats })
}

/// Area-weighted normal of a polygon (also fine for concave ones).
fn newell(pts: &[V3]) -> V3 {
    let mut n = [0.0f32; 3];
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        n[0] += (a[1] - b[1]) * (a[2] + b[2]);
        n[1] += (a[2] - b[2]) * (a[0] + b[0]);
        n[2] += (a[0] - b[0]) * (a[1] + b[1]);
    }
    n
}

fn emit_mesh(
    f: &BlendFile,
    md: &MeshData,
    world: &M4,
    slots: &mut Slots,
    mesh: &mut Mesh,
    mats: &mut HashMap<u64, MatLook>,
    dir: Option<&Path>,
    smooth_angle: Option<f32>,
) -> Result<(), String> {
    // Smooth vertex normals from the smooth faces; sharp faces use their own normal. With an angle limit (auto
    // smooth, Edge Split) a corner only averages the neighbouring faces that bend away from it by less than that.
    let mut vn = vec![[0.0f32; 3]; md.pos.len()];
    let mut face_n: Vec<V3> = Vec::with_capacity(md.faces.len());
    let cos_limit = smooth_angle.map(|a| a.cos());
    let mut vert_faces: Vec<Vec<u32>> = if cos_limit.is_some() { vec![Vec::new(); md.pos.len()] } else { Vec::new() };
    let mut pts: Vec<V3> = Vec::new();
    for (i, &(start, count)) in md.faces.iter().enumerate() {
        pts.clear();
        for k in 0..count {
            if let Some(p) = md.corner_vert.get(start + k).and_then(|&v| md.pos.get(v as usize)) {
                pts.push(*p);
            }
        }
        let n = newell(&pts);
        face_n.push(n);
        if cos_limit.is_some() {
            for k in 0..count {
                if let Some(list) = md.corner_vert.get(start + k).and_then(|&v| vert_faces.get_mut(v as usize)) {
                    list.push(i as u32);
                }
            }
        }
        if !md.sharp.get(i).copied().unwrap_or(false) {
            for k in 0..count {
                if let Some(s) = md.corner_vert.get(start + k).and_then(|&v| vn.get_mut(v as usize)) {
                    s[0] += n[0];
                    s[1] += n[1];
                    s[2] += n[2];
                }
            }
        }
    }

    let face_u: Vec<V3> = face_n.iter().map(|&n| normalize_or(n, [0.0, 1.0, 0.0])).collect();
    let mut groups: BTreeMap<i32, Group> = BTreeMap::new();
    for (i, &(start, count)) in md.faces.iter().enumerate() {
        if count < 3 {
            continue;
        }
        let material = md.mat.get(i).copied().unwrap_or(0).max(0);
        let sharp = md.sharp.get(i).copied().unwrap_or(false);
        let own = face_u[i];
        let group = groups.entry(material).or_default();
        let mut ids: Vec<u32> = Vec::with_capacity(count);
        let mut valid = true;
        for k in 0..count {
            let corner = start + k;
            let Some(&v) = md.corner_vert.get(corner) else {
                valid = false;
                break;
            };
            let Some(&p) = md.pos.get(v as usize) else {
                valid = false;
                break;
            };
            let uv = md.uv.as_ref().and_then(|u| u.get(corner)).copied().unwrap_or([0.0, 0.0]);
            let normal = if sharp {
                own
            } else {
                match (cos_limit, vert_faces.get(v as usize)) {
                    (Some(cl), Some(list)) if list.len() <= 64 => {
                        let mut acc = [0.0f32; 3];
                        for &g in list {
                            let g = g as usize;
                            if !md.sharp.get(g).copied().unwrap_or(false) && dot(own, face_u[g]) >= cl {
                                acc = [acc[0] + face_n[g][0], acc[1] + face_n[g][1], acc[2] + face_n[g][2]];
                            }
                        }
                        normalize_or(acc, own)
                    }
                    _ => normalize_or(vn[v as usize], own),
                }
            };
            let key = (v, quantize_normal(normal), uv[0].to_bits(), uv[1].to_bits());
            let id = group.vertex(key, || {
                // Blender's v points up; image space points down.
                (transform_point(world, p), transform_dir(world, normal), [uv[0], 1.0 - uv[1]], [1.0; 3])
            });
            ids.push(id);
        }
        if !valid {
            continue;
        }
        for k in 1..count - 1 {
            group.idx.extend([ids[0], ids[k], ids[k + 1]]);
        }
    }

    let has_uv = md.uv.is_some();
    for (material, group) in groups {
        if group.idx.is_empty() {
            continue;
        }
        let ptr = md.mats.get(material as usize).copied().unwrap_or(0);
        let look = mats.entry(ptr).or_insert_with(|| material_look(f, ptr));
        let color = look.color;
        // A material with a picture gets its own texture slot (loaded now when the file can be found, otherwise the
        // Textures menu can supply it by name); a mesh with UVs but no picture gets the shared "unnamed" slot.
        let slot = if !has_uv {
            None
        } else {
            match &look.image {
                Some(img) => slots
                    .named(format!("img{}", img.key), |decode| Slot {
                        name: img.name.clone(),
                        image: if decode { load_image_ref(img, dir) } else { None },
                    })
                    .or_else(|| slots.unnamed()),
                None => slots.unnamed(),
            }
        };
        mesh.add(
            &group.pos,
            Some(group.nrm.as_slice()),
            None,
            color,
            has_uv.then_some(group.uv.as_slice()),
            slot,
            &group.idx,
        )?;
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------
// Objects
// ------------------------------------------------------------------------------------------

fn quat_matrix(q: [f32; 4]) -> M4 {
    // Blender quaternions are (w, x, y, z).
    let len = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if len < 1e-12 {
        return identity();
    }
    let (w, x, y, z) = (q[0] / len, q[1] / len, q[2] / len, q[3] / len);
    let mut m = identity();
    m[0] = 1.0 - 2.0 * (y * y + z * z);
    m[1] = 2.0 * (x * y + w * z);
    m[2] = 2.0 * (x * z - w * y);
    m[4] = 2.0 * (x * y - w * z);
    m[5] = 1.0 - 2.0 * (x * x + z * z);
    m[6] = 2.0 * (y * z + w * x);
    m[8] = 2.0 * (x * z + w * y);
    m[9] = 2.0 * (y * z - w * x);
    m[10] = 1.0 - 2.0 * (x * x + y * y);
    m
}

// ------------------------------------------------------------------------------------------
// Walking Blender's data: fields, linked lists, ids
// ------------------------------------------------------------------------------------------

impl BlendFile {
    fn st(&self, bi: usize) -> Option<&Struct> {
        self.dna.structs.get(self.blocks.get(bi)?.sdna)
    }

    fn fld(&self, bi: usize, name: &str) -> Option<&Field> {
        self.st(bi)?.field(name)
    }

    fn struct_name(&self, bi: usize) -> &str {
        self.st(bi).map_or("", |s| s.name.as_str())
    }

    fn block_at(&self, ptr: u64) -> Option<usize> {
        if ptr == 0 { None } else { self.by_old.get(&ptr).copied() }
    }

    /// Pointer field `name` of the struct in block `bi` (0 when missing).
    fn fptr(&self, bi: usize, name: &str) -> u64 {
        let Some(b) = self.blocks.get(bi) else { return 0 };
        self.fld(bi, name).and_then(|fl| self.ptr_at(self.bytes(b), fl.off)).unwrap_or(0)
    }

    fn fint(&self, bi: usize, name: &str) -> Option<i64> {
        let b = self.blocks.get(bi)?;
        let fl = self.fld(bi, name)?;
        self.int_field(self.bytes(b), 0, fl)
    }

    fn ffloats<const N: usize>(&self, bi: usize, name: &str) -> Option<[f32; N]> {
        let b = self.blocks.get(bi)?;
        let fl = self.fld(bi, name)?;
        self.floats_field::<N>(self.bytes(b), 0, fl)
    }

    /// Text stored in a char-array field.
    fn fstr(&self, bi: usize, name: &str) -> Option<String> {
        let b = self.blocks.get(bi)?;
        let fl = self.fld(bi, name)?;
        Some(name_in(self.bytes(b), fl.off, fl.size))
    }

    /// The items of the linked list (a ListBase) in field `name`, as block indices, following each `next` pointer.
    fn flist(&self, bi: usize, name: &str) -> Vec<usize> {
        let mut out = Vec::new();
        let Some(b) = self.blocks.get(bi) else { return out };
        let Some(fl) = self.fld(bi, name) else { return out };
        let mut p = self.ptr_at(self.bytes(b), fl.off).unwrap_or(0);
        while p != 0 && out.len() < 200_000 {
            let Some(ni) = self.block_at(p) else { break };
            out.push(ni);
            let Some(next) = self.fld(ni, "next") else { break };
            p = self.ptr_at(self.bytes(&self.blocks[ni]), next.off).unwrap_or(0);
        }
        out
    }

    /// Name of an ID block (object, material, image...) without the two-letter type prefix.
    fn id_name(&self, bi: usize) -> String {
        let Some(b) = self.blocks.get(bi) else { return String::new() };
        let (Some(idf), Some(idst)) = (self.fld(bi, "id"), self.dna.get("ID")) else { return String::new() };
        let Some(nf) = idst.field("name") else { return String::new() };
        name_in(self.bytes(b), idf.off + nf.off, nf.size).chars().skip(2).collect()
    }
}

fn base_name(s: &str) -> &str {
    s.rsplit(|c| c == '/' || c == '\\').next().unwrap_or(s)
}

// ------------------------------------------------------------------------------------------
// Materials: base colour and image texture from the node tree
// ------------------------------------------------------------------------------------------

struct ImgRef {
    /// Old address of the image block (identifies the image)
    key: u64,
    name: String,
    /// The file path as Blender stored it ("//textures/leaf.png" is relative to the .blend)
    path: String,
    packed: Option<Vec<u8>>,
}

struct MatLook {
    color: V3,
    image: Option<ImgRef>,
}

fn srgb3(c: [f32; 4]) -> V3 {
    [lin_to_srgb(c[0]), lin_to_srgb(c[1]), lin_to_srgb(c[2])]
}

fn socket_rgba(f: &BlendFile, si: usize) -> Option<[f32; 4]> {
    let data = f.data_of(f.fptr(si, "default_value"))?;
    Some([f.f32_at(data, 0)?, f.f32_at(data, 4)?, f.f32_at(data, 8)?, f.f32_at(data, 12).unwrap_or(1.0)])
}

fn image_of_node(f: &BlendFile, n: usize) -> Option<usize> {
    let ii = f.block_at(f.fptr(n, "id"))?;
    if code_is(&f.blocks[ii], "IM") { Some(ii) } else { None }
}

/// Follow links upstream from a node until an Image Texture node is found.
fn find_image(f: &BlendFile, by_ptr: &HashMap<u64, usize>, links: &[(u64, u64)], node_ptr: u64, depth: u32) -> Option<usize> {
    if depth > 8 {
        return None;
    }
    let &n = by_ptr.get(&node_ptr)?;
    if f.fstr(n, "idname").unwrap_or_default() == "ShaderNodeTexImage" {
        return image_of_node(f, n);
    }
    // Colour inputs first, so a mix node follows its colours rather than its factor.
    let (mut colour, mut other) = (Vec::new(), Vec::new());
    for si in f.flist(n, "inputs") {
        let name = f.fstr(si, "name").unwrap_or_default().to_ascii_lowercase();
        if name.contains("color") || name == "a" || name == "b" { colour.push(si) } else { other.push(si) }
    }
    for si in colour.into_iter().chain(other) {
        let sock = f.blocks[si].old;
        if let Some(&(_, from)) = links.iter().find(|l| l.0 == sock) {
            if let Some(found) = find_image(f, by_ptr, links, from, depth + 1) {
                return Some(found);
            }
        }
    }
    None
}

fn rgb_node_color(f: &BlendFile, by_ptr: &HashMap<u64, usize>, node_ptr: u64) -> Option<V3> {
    let &n = by_ptr.get(&node_ptr)?;
    if f.fstr(n, "idname")? != "ShaderNodeRGB" {
        return None;
    }
    let out = *f.flist(n, "outputs").first()?;
    Some(srgb3(socket_rgba(f, out)?))
}

fn image_ref(f: &BlendFile, ii: usize) -> ImgRef {
    let path = f
        .fstr(ii, "filepath")
        .filter(|s| !s.is_empty())
        .or_else(|| f.fstr(ii, "name").filter(|s| !s.is_empty()))
        .unwrap_or_default();
    // Pictures packed into the .blend (File > External Data > Pack)
    let mut packed_blocks: Vec<usize> =
        f.flist(ii, "packedfiles").into_iter().filter_map(|pi| f.block_at(f.fptr(pi, "packedfile"))).collect();
    if let Some(pf) = f.block_at(f.fptr(ii, "packedfile")) {
        packed_blocks.push(pf);
    }
    let mut packed = None;
    for pf in packed_blocks {
        let size = f.fint(pf, "size").unwrap_or(0).max(0) as usize;
        if let Some(data) = f.data_of(f.fptr(pf, "data")) {
            if size > 0 && !data.is_empty() {
                packed = Some(data[..size.min(data.len())].to_vec());
                break;
            }
        }
    }
    let id = f.id_name(ii);
    let name = if path.is_empty() { id } else { base_name(&path).to_string() };
    ImgRef { key: f.blocks[ii].old, name, path, packed }
}

fn material_look(f: &BlendFile, ptr: u64) -> MatLook {
    let mut look = MatLook { color: DEFAULT_COLOR, image: None };
    let Some(mi) = f.block_at(ptr) else { return look };
    if !code_is(&f.blocks[mi], "MA") {
        return look;
    }
    // Viewport colour (what Solid mode shows) as the starting point.
    if let (Some(r), Some(g), Some(b)) = (f.ffloats::<1>(mi, "r"), f.ffloats::<1>(mi, "g"), f.ffloats::<1>(mi, "b")) {
        let (r, g, b) = (r[0], g[0], b[0]);
        if r.is_finite() && g.is_finite() && b.is_finite() && r + g + b > 0.03 {
            look.color = srgb3([r, g, b, 1.0]);
        }
    }
    let Some(ti) = f.block_at(f.fptr(mi, "nodetree")) else { return look };
    let nodes = f.flist(ti, "nodes");
    let by_ptr: HashMap<u64, usize> = nodes.iter().map(|&n| (f.blocks[n].old, n)).collect();
    // (to-socket, from-node) of every link
    let links: Vec<(u64, u64)> = f.flist(ti, "links").into_iter().map(|l| (f.fptr(l, "tosock"), f.fptr(l, "fromnode"))).collect();
    let idname = |n: usize| f.fstr(n, "idname").unwrap_or_default();

    let shader = nodes
        .iter()
        .copied()
        .find(|&n| idname(n) == "ShaderNodeBsdfPrincipled")
        .or_else(|| nodes.iter().copied().find(|&n| idname(n) == "ShaderNodeBsdfDiffuse"));
    let mut image_block = None;
    if let Some(sh) = shader {
        for si in f.flist(sh, "inputs") {
            let name = f.fstr(si, "name").unwrap_or_default();
            if name != "Base Color" && name != "Color" {
                continue;
            }
            let sock = f.blocks[si].old;
            match links.iter().find(|l| l.0 == sock) {
                Some(&(_, from)) => {
                    image_block = find_image(f, &by_ptr, &links, from, 0);
                    if image_block.is_none() {
                        if let Some(c) = rgb_node_color(f, &by_ptr, from) {
                            look.color = c;
                        }
                    }
                }
                None => {
                    if let Some(c) = socket_rgba(f, si) {
                        look.color = srgb3(c);
                    }
                }
            }
            break;
        }
    } else {
        // No recognised shader: any Image Texture node in the tree.
        image_block = nodes.iter().copied().find(|&n| idname(n) == "ShaderNodeTexImage").and_then(|n| image_of_node(f, n));
    }
    if let Some(ii) = image_block {
        look.image = Some(image_ref(f, ii));
    }
    look
}

/// The picture for a material: packed in the file, or found on disk next to the .blend.
fn load_image_ref(r: &ImgRef, dir: Option<&Path>) -> Option<ImageData> {
    if let Some(bytes) = &r.packed {
        if let Ok(img) = decode_bytes(bytes) {
            return Some(img);
        }
    }
    let norm = r.path.trim().replace('\\', "/");
    if norm.is_empty() {
        return None;
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    match norm.strip_prefix("//") {
        Some(rest) => {
            if let Some(d) = dir {
                candidates.push(d.join(rest)); // "//" = relative to the .blend file
            }
        }
        None => {
            candidates.push(PathBuf::from(&norm));
            if let Some(d) = dir {
                candidates.push(d.join(&norm));
            }
        }
    }
    if let Some(d) = dir {
        let file = base_name(&norm);
        for sub in ["", "textures", "Textures", "tex", "maps"] {
            candidates.push(d.join(sub).join(file));
        }
    }
    candidates.iter().map(|p| fs_path(p)).filter(|p| p.is_file()).find_map(|p| decode_file(&p).ok())
}

// ------------------------------------------------------------------------------------------
// Objects: visibility, transforms, collections, lights, modifiers
// ------------------------------------------------------------------------------------------

/// `Object.visibility_flag` / `restrictflag` and `Collection.flag`: disabled in the viewport.
const HIDE_VIEWPORT: i64 = 1;

fn valid_matrix(m: &M4) -> bool {
    m.iter().all(|v| v.is_finite()) && m[0].abs() + m[5].abs() + m[10].abs() > 1e-8 && m[15] != 0.0
}

/// World matrix of the object in block `bi`.
fn world_matrix(f: &BlendFile, bi: usize, depth: u32) -> M4 {
    let Some(st) = f.st(bi) else { return identity() };
    let Some(b) = f.blocks.get(bi) else { return identity() };
    let buf = f.bytes(b);

    // The matrix Blender saved: "object_to_world" (3.5+), "obmat" (older). It already includes the parent chain,
    // constraints and animation, so it is the most exact source when it is there.
    for name in ["object_to_world", "obmat"] {
        if let Some(fl) = st.field(name) {
            if fl.size == 64 {
                if let Some(m) = f.floats_field::<16>(buf, 0, fl) {
                    if valid_matrix(&m) {
                        return m;
                    }
                }
            }
        }
    }

    // Otherwise rebuild it: location / rotation / scale (with the delta transforms) and the parent chain.
    let get3 = |name: &str, default: [f32; 3]| f.ffloats::<3>(bi, name).unwrap_or(default);
    let loc = get3("loc", [0.0; 3]);
    let dloc = get3("dloc", [0.0; 3]);
    let size = get3("scale", get3("size", [1.0; 3]));
    let dsize = get3("dscale", get3("dsize", [1.0; 3]));
    let rot = get3("rot", [0.0; 3]);
    let drot = get3("drot", [0.0; 3]);
    let euler = [rot[0] + drot[0], rot[1] + drot[1], rot[2] + drot[2]];
    let rotation = match f.fint(bi, "rotmode").unwrap_or(1) {
        0 => f.ffloats::<4>(bi, "quat").map_or(identity(), quat_matrix),
        1 => euler_matrix(euler, [0, 1, 2]),
        2 => euler_matrix(euler, [0, 2, 1]),
        3 => euler_matrix(euler, [1, 0, 2]),
        4 => euler_matrix(euler, [1, 2, 0]),
        5 => euler_matrix(euler, [2, 0, 1]),
        6 => euler_matrix(euler, [2, 1, 0]),
        -1 => {
            let axis = f.ffloats::<3>(bi, "rotAxis").unwrap_or([0.0, 0.0, 1.0]);
            let angle = f.ffloats::<1>(bi, "rotAngle").map_or(0.0, |a| a[0]) * 0.5;
            let s = angle.sin();
            quat_matrix([angle.cos(), axis[0] * s, axis[1] * s, axis[2] * s])
        }
        _ => identity(),
    };
    let local = mul(
        &translate([loc[0] + dloc[0], loc[1] + dloc[1], loc[2] + dloc[2]]),
        &mul(&rotation, &scale3([size[0] * dsize[0], size[1] * dsize[1], size[2] * dsize[2]])),
    );

    let parent = f.fptr(bi, "parent");
    if depth < 32 && parent != 0 {
        if let Some(pi) = f.block_at(parent) {
            if code_is(&f.blocks[pi], "OB") {
                let inverse = f.ffloats::<16>(bi, "parentinv").unwrap_or(identity());
                return mul(&world_matrix(f, pi, depth + 1), &mul(&inverse, &local));
            }
        }
    }
    local
}

/// Hidden in the viewport, or a helper shape (bounds / wire display: collision proxies, boolean cutters...).
fn skip_object(f: &BlendFile, bi: usize) -> bool {
    for name in ["visibility_flag", "restrictflag"] {
        if f.fint(bi, name).map_or(false, |v| v & HIDE_VIEWPORT != 0) {
            return true;
        }
    }
    // Object.dt: 1 bounds, 2 wire, 3 solid, 4 material, 5 texture
    if matches!(f.fint(bi, "dt"), Some(1) | Some(2)) {
        return true;
    }
    let name = f.id_name(bi).to_ascii_uppercase();
    ["UCX_", "UBX_", "USP_", "UCP_"].iter().any(|p| name.starts_with(p)) // Unreal collision shapes
}

/// The scene shown in the file's window (else the first one).
fn active_scene(f: &BlendFile) -> Option<usize> {
    for (wm, b) in f.blocks.iter().enumerate() {
        if !code_is(b, "WM") {
            continue;
        }
        for win in f.flist(wm, "windows") {
            if let Some(si) = f.block_at(f.fptr(win, "scene")) {
                if code_is(&f.blocks[si], "SC") {
                    return Some(si);
                }
            }
        }
    }
    f.blocks.iter().position(|b| code_is(b, "SC"))
}

fn shown_by_collections(f: &BlendFile, lc: usize, depth: u32, out: &mut HashSet<u64>) {
    if depth > 64 {
        return;
    }
    let mut cptr = f.fptr(lc, "collection");
    if cptr == 0 {
        cptr = f.fptr(lc, "scene_collection");
    }
    if let Some(ci) = f.block_at(cptr) {
        // A collection switched off in the viewport hides everything inside it, sub-collections too.
        if f.fint(ci, "flag").unwrap_or(0) & HIDE_VIEWPORT != 0 {
            return;
        }
        for co in f.flist(ci, "gobject") {
            let ob = f.fptr(co, "ob");
            if ob != 0 {
                out.insert(ob);
            }
        }
    }
    for child in f.flist(lc, "layer_collections") {
        shown_by_collections(f, child, depth + 1, out);
    }
}

/// Objects (old addresses) the scene shows, and objects that belong to the scene's collections / layers but are
/// switched off (excluded collections, hidden layers).
struct Scope {
    visible: HashSet<u64>,
    extras: HashSet<u64>,
}

fn scene_scope(f: &BlendFile, scene: usize) -> Option<Scope> {
    if let Some(&vl) = f.flist(scene, "view_layers").first() {
        // Blender 2.8+: the view layer's objects, minus those in collections hidden in the viewport.
        let bases: HashSet<u64> =
            f.flist(vl, "object_bases").into_iter().map(|b| f.fptr(b, "object")).filter(|&p| p != 0).collect();
        let mut shown = HashSet::new();
        for lc in f.flist(vl, "layer_collections") {
            shown_by_collections(f, lc, 0, &mut shown);
        }
        let visible: HashSet<u64> = if bases.is_empty() {
            shown
        } else {
            let both: HashSet<u64> = bases.intersection(&shown).copied().collect();
            if both.is_empty() { bases } else { both }
        };
        // Everything that sits in some collection but isn't shown (for instance an excluded "Assets" collection).
        let mut in_collection = HashSet::new();
        for (ci, b) in f.blocks.iter().enumerate() {
            if code_is(b, "GR") {
                for co in f.flist(ci, "gobject") {
                    let ob = f.fptr(co, "ob");
                    if ob != 0 {
                        in_collection.insert(ob);
                    }
                }
            }
        }
        let extras: HashSet<u64> = in_collection.difference(&visible).copied().collect();
        if visible.is_empty() && extras.is_empty() { None } else { Some(Scope { visible, extras }) }
    } else {
        // Blender 2.7x: layer bitmasks. An object is shown when one of its layers is on in the scene.
        let scene_lay = f.fint(scene, "lay");
        let (mut visible, mut extras) = (HashSet::new(), HashSet::new());
        for base in f.flist(scene, "base") {
            let ob = f.fptr(base, "object");
            if ob == 0 {
                continue;
            }
            let on = match (scene_lay, f.fint(base, "lay")) {
                (Some(s), Some(l)) => s & l != 0,
                _ => true,
            };
            if on { visible.insert(ob) } else { extras.insert(ob) };
        }
        if visible.is_empty() && extras.is_empty() { None } else { Some(Scope { visible, extras }) }
    }
}

struct Inst {
    mesh: usize,
    world: M4,
    /// Block of the object (for its modifiers); usize::MAX when there is none
    object: usize,
}

struct Lamp {
    sun: bool,
    pos: V3,
    /// Direction towards the light (the lamp shines along its local -Z)
    toward: V3,
    energy: f32,
}

#[derive(Default)]
struct Gathered {
    insts: Vec<Inst>,
    /// Objects of switched-off collections / layers (shown only when they fit the scene, or on request)
    extras: Vec<Inst>,
    lamps: Vec<Lamp>,
    /// Objects that were drawn through a collection instance
    instanced: HashSet<u64>,
}

fn add_object(f: &BlendFile, bi: usize, prefix: Option<&M4>, depth: u32, g: &mut Gathered, with_lamps: bool) {
    if skip_object(f, bi) {
        return;
    }
    let own = world_matrix(f, bi, 0);
    let world = match prefix {
        Some(p) => mul(p, &own),
        None => own,
    };
    let kind = f.fint(bi, "type");
    match kind {
        Some(1) => {
            // OB_MESH
            if let Some(mi) = f.block_at(f.fptr(bi, "data")) {
                if code_is(&f.blocks[mi], "ME") {
                    g.insts.push(Inst { mesh: mi, world, object: bi });
                }
            }
        }
        Some(10) if with_lamps && prefix.is_none() => {
            // OB_LAMP
            if let Some(li) = f.block_at(f.fptr(bi, "data")) {
                if code_is(&f.blocks[li], "LA") {
                    g.lamps.push(Lamp {
                        sun: f.fint(li, "type") == Some(1),
                        pos: [world[12], world[13], world[14]],
                        toward: normalize_or([world[8], world[9], world[10]], [0.0, 0.0, 1.0]),
                        energy: f.ffloats::<1>(li, "energy").map_or(1.0, |e| e[0]),
                    });
                }
            }
        }
        _ => {}
    }

    // Instancing of a collection (2.8+: an empty; 2.7x: any object with the "group" duplication switched on)
    if depth < 4 {
        let group = if f.fld(bi, "instance_collection").is_some() {
            if kind == Some(0) { f.fptr(bi, "instance_collection") } else { 0 }
        } else if f.fint(bi, "transflag").map_or(false, |t| t & 4096 != 0) {
            f.fptr(bi, "dup_group")
        } else {
            0
        };
        if let Some(ci) = f.block_at(group) {
            // "instance_offset" (newer) / "dupli_ofs" (3.0 and older): the point of the collection that sits at the empty
            let off = f.ffloats::<3>(ci, "instance_offset").or_else(|| f.ffloats::<3>(ci, "dupli_ofs")).unwrap_or([0.0; 3]);
            let base = mul(&world, &translate([-off[0], -off[1], -off[2]]));
            add_collection(f, ci, &base, depth + 1, g);
        }
    }
}

fn add_collection(f: &BlendFile, ci: usize, base: &M4, depth: u32, g: &mut Gathered) {
    if depth > 6 {
        return;
    }
    for co in f.flist(ci, "gobject") {
        if let Some(oi) = f.block_at(f.fptr(co, "ob")) {
            g.instanced.insert(f.blocks[oi].old);
            add_object(f, oi, Some(base), depth, g, false);
        }
    }
    for child in f.flist(ci, "children") {
        if let Some(cj) = f.block_at(f.fptr(child, "collection")) {
            add_collection(f, cj, base, depth + 1, g);
        }
    }
}

fn gather(f: &BlendFile, use_scene: bool) -> Gathered {
    let scope = if use_scene { active_scene(f).and_then(|s| scene_scope(f, s)) } else { None };
    let mut g = Gathered::default();
    for (bi, b) in f.blocks.iter().enumerate() {
        if !code_is(b, "OB") {
            continue;
        }
        if let Some(sc) = &scope {
            if !sc.visible.contains(&b.old) {
                continue;
            }
        }
        add_object(f, bi, None, 0, &mut g, true);
    }
    if let Some(sc) = &scope {
        let mut ex = Gathered::default();
        for (bi, b) in f.blocks.iter().enumerate() {
            // Objects that only appear through an instance are not extras.
            if code_is(b, "OB") && sc.extras.contains(&b.old) && !g.instanced.contains(&b.old) {
                add_object(f, bi, None, 0, &mut ex, false);
            }
        }
        g.extras = ex.insts;
    }
    g
}

/// Direction towards the light to use: the strongest sun; else the energy-weighted mean of the directions towards
/// the other lamps, seen from the middle of the model.
fn pick_light(lamps: &[Lamp], center: V3) -> Option<V3> {
    let sun = lamps
        .iter()
        .filter(|l| l.sun)
        .max_by(|a, b| a.energy.partial_cmp(&b.energy).unwrap_or(std::cmp::Ordering::Equal));
    if let Some(s) = sun {
        return Some(s.toward);
    }
    let mut sum = [0.0f32; 3];
    let mut best: Option<(f32, V3)> = None;
    for l in lamps {
        let d = sub(l.pos, center);
        let dir = normalize_or(d, l.toward);
        let w = l.energy.max(0.0) / (1.0 + dot(d, d));
        for k in 0..3 {
            sum[k] += dir[k] * w;
        }
        if best.map_or(true, |(bw, _)| w > bw) {
            best = Some((w, dir));
        }
    }
    let len = dot(sum, sum).sqrt();
    if len > 1e-6 { Some([sum[0] / len, sum[1] / len, sum[2] / len]) } else { best.map(|(_, d)| d) }
}

#[derive(Clone)]
struct MirrorSpec {
    axes: [bool; 3],
    tol: f32,
}

/// What a modifier does to the mesh, in stack order.
#[derive(Clone)]
enum Op {
    Mirror(MirrorSpec),
    /// Catmull-Clark subdivision with this many levels
    Subsurf(u32),
}

/// ModifierData is the first member of every modifier struct; its `mode` bit 0 is "show in viewport".
fn modifier_enabled(f: &BlendFile, mi: usize) -> bool {
    f.dna
        .get("ModifierData")
        .and_then(|ms| ms.field("mode"))
        .and_then(|fl| f.int_field(f.bytes(&f.blocks[mi]), 0, fl))
        .map_or(true, |m| m & 1 != 0)
}

/// The geometry-changing modifiers we reproduce (enabled ones), in stack order.
fn modifier_ops(f: &BlendFile, bi: usize) -> Vec<Op> {
    let mut out = Vec::new();
    for mi in f.flist(bi, "modifiers") {
        if !modifier_enabled(f, mi) {
            continue;
        }
        match f.struct_name(mi) {
            "MirrorModifierData" => {
                if f.fptr(mi, "mirror_ob") != 0 {
                    continue; // mirroring about another object isn't supported
                }
                let flag = f.fint(mi, "flag").unwrap_or(0);
                let mut axes = [flag & (1 << 3) != 0, flag & (1 << 4) != 0, flag & (1 << 5) != 0];
                if !axes.iter().any(|&a| a) {
                    axes[0] = true; // X is the default axis
                }
                let tol = f.ffloats::<1>(mi, "tolerance").map_or(0.001, |t| t[0]).max(1e-6);
                out.push(Op::Mirror(MirrorSpec { axes, tol }));
            }
            "SubsurfModifierData" => {
                let levels = f.fint(mi, "levels").unwrap_or(0).clamp(0, 6) as u32;
                // subdivType 0 = Catmull-Clark; "Simple" doesn't smooth anything
                if levels > 0 && f.fint(mi, "subdivType").unwrap_or(0) == 0 {
                    out.push(Op::Subsurf(levels));
                }
            }
            _ => {}
        }
    }
    out
}

/// Angle (radians) above which neighbouring faces are not smoothed together: the mesh's auto smooth setting and
/// Edge Split modifiers. None = smooth everywhere (Blender's default).
fn smooth_limit(f: &BlendFile, mesh: usize, object: usize) -> Option<f32> {
    let to_rad = |a: f32| if a > 6.3 { a.to_radians() } else { a }; // older files store degrees
    let mut limit: Option<f32> = None;
    if f.fint(mesh, "flag").map_or(false, |v| v & 32 != 0) {
        // ME_AUTOSMOOTH
        if let Some(a) = f.ffloats::<1>(mesh, "smoothresh") {
            limit = Some(to_rad(a[0]));
        }
    }
    for mi in f.flist(object, "modifiers") {
        if f.struct_name(mi) == "EdgeSplitModifierData" && modifier_enabled(f, mi) {
            if let Some(a) = f.ffloats::<1>(mi, "split_angle") {
                let a = to_rad(a[0]);
                limit = Some(limit.map_or(a, |l| l.min(a)));
            }
        }
    }
    limit.filter(|a| a.is_finite() && *a > 0.0 && *a < 3.1)
}

// ---- Catmull-Clark subdivision -----------------------------------------------------------

/// Quads one object may reach with Subdivision, and all objects together (keeps previews responsive).
const SUBDIV_OBJECT_BUDGET: usize = 600_000;
const SUBDIV_TOTAL_BUDGET: usize = 3_000_000;

/// Levels to really use: as many as asked for while the result stays inside the budgets.
fn plan_levels(corners: usize, levels: u32, remaining: usize) -> u32 {
    let cap = SUBDIV_OBJECT_BUDGET.min(remaining);
    let mut l = levels.min(6);
    while l > 0 && corners.saturating_mul(4usize.pow(l - 1)) > cap {
        l -= 1;
    }
    l
}

fn subdivide(md: &MeshData, levels: u32) -> MeshData {
    let mut cur = subdivide_once(md);
    for _ in 1..levels {
        cur = subdivide_once(&cur);
    }
    cur
}

fn add3(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn mul3(a: V3, s: f32) -> V3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

/// One Catmull-Clark step: every n-gon becomes n quads; boundaries follow the standard boundary rule. UVs are
/// interpolated per corner. Edge creases are not used.
fn subdivide_once(md: &MeshData) -> MeshData {
    let nv = md.pos.len();
    let nf = md.faces.len();
    let ncorner = md.corner_vert.len();
    let uv_src: Option<&Vec<[f32; 2]>> = md.uv.as_ref().filter(|u| u.len() == ncorner);
    let valid: Vec<bool> = md
        .faces
        .iter()
        .map(|&(s, c)| c >= 3 && s + c <= ncorner && md.corner_vert[s..s + c].iter().all(|&v| (v as usize) < nv))
        .collect();

    // Face points
    let mut fp: Vec<V3> = vec![[0.0; 3]; nf];
    for (f, &(s, c)) in md.faces.iter().enumerate() {
        if !valid[f] {
            continue;
        }
        let mut sum = [0.0f32; 3];
        for k in 0..c {
            sum = add3(sum, md.pos[md.corner_vert[s + k] as usize]);
        }
        fp[f] = mul3(sum, 1.0 / c as f32);
    }

    // Edges and the faces on each side
    let mut edge_map: HashMap<(u32, u32), u32, BuildHasherDefault<Fx>> = HashMap::default();
    let mut ev: Vec<(u32, u32)> = Vec::new();
    let mut ef: Vec<[u32; 2]> = Vec::new();
    let mut ecount: Vec<u8> = Vec::new();
    let mut corner_edge = vec![u32::MAX; ncorner];
    for (f, &(s, c)) in md.faces.iter().enumerate() {
        if !valid[f] {
            continue;
        }
        for i in 0..c {
            let a = md.corner_vert[s + i];
            let b = md.corner_vert[s + (i + 1) % c];
            if a == b {
                continue;
            }
            let key = (a.min(b), a.max(b));
            let e = *edge_map.entry(key).or_insert_with(|| {
                ev.push(key);
                ef.push([u32::MAX; 2]);
                ecount.push(0);
                (ev.len() - 1) as u32
            });
            let eu = e as usize;
            if ecount[eu] < 2 {
                ef[eu][ecount[eu] as usize] = f as u32;
            }
            ecount[eu] = ecount[eu].saturating_add(1);
            corner_edge[s + i] = e;
        }
    }

    // Edge points: smooth between two faces, the midpoint on a boundary
    let ne = ev.len();
    let mut ep: Vec<V3> = Vec::with_capacity(ne);
    for e in 0..ne {
        let (pa, pb) = (md.pos[ev[e].0 as usize], md.pos[ev[e].1 as usize]);
        if ecount[e] == 2 {
            let (f0, f1) = (fp[ef[e][0] as usize], fp[ef[e][1] as usize]);
            ep.push(mul3(add3(add3(pa, pb), add3(f0, f1)), 0.25));
        } else {
            ep.push(mul3(add3(pa, pb), 0.5));
        }
    }

    // Moved original vertices
    let mut vedges: Vec<Vec<u32>> = vec![Vec::new(); nv];
    let mut vfaces: Vec<Vec<u32>> = vec![Vec::new(); nv];
    for (e, &(a, b)) in ev.iter().enumerate() {
        vedges[a as usize].push(e as u32);
        vedges[b as usize].push(e as u32);
    }
    for (f, &(s, c)) in md.faces.iter().enumerate() {
        if valid[f] {
            for k in 0..c {
                vfaces[md.corner_vert[s + k] as usize].push(f as u32);
            }
        }
    }
    let mut newpos = md.pos.clone();
    for v in 0..nv {
        let es = &vedges[v];
        if es.is_empty() {
            continue;
        }
        let p = md.pos[v];
        let other = |e: u32| {
            let (a, b) = ev[e as usize];
            if a as usize == v { b } else { a }
        };
        let boundary: Vec<u32> = es.iter().copied().filter(|&e| ecount[e as usize] != 2).collect();
        if !boundary.is_empty() {
            if boundary.len() == 2 {
                let (o0, o1) = (md.pos[other(boundary[0]) as usize], md.pos[other(boundary[1]) as usize]);
                newpos[v] = mul3(add3(mul3(p, 6.0), add3(o0, o1)), 1.0 / 8.0);
            }
            continue;
        }
        let n = es.len();
        if n < 3 {
            continue;
        }
        let mut face_avg = [0.0f32; 3];
        for &g in &vfaces[v] {
            face_avg = add3(face_avg, fp[g as usize]);
        }
        face_avg = mul3(face_avg, 1.0 / vfaces[v].len().max(1) as f32);
        let mut edge_avg = [0.0f32; 3];
        for &e in es {
            edge_avg = add3(edge_avg, mul3(add3(p, md.pos[other(e) as usize]), 0.5));
        }
        edge_avg = mul3(edge_avg, 1.0 / n as f32);
        let nf_ = n as f32;
        newpos[v] = mul3(add3(add3(face_avg, mul3(edge_avg, 2.0)), mul3(p, nf_ - 3.0)), 1.0 / nf_);
    }

    // New quads: [vertex, next edge point, face point, previous edge point]
    let fbase = nv as u32;
    let ebase = (nv + nf) as u32;
    let mut pos = newpos;
    pos.extend(fp.iter().copied());
    pos.extend(ep.iter().copied());
    let mut corner_vert: Vec<u32> = Vec::new();
    let mut faces: Vec<(usize, usize)> = Vec::new();
    let mut mat: Vec<i32> = Vec::new();
    let mut sharp: Vec<bool> = Vec::new();
    let mut uv: Option<Vec<[f32; 2]>> = uv_src.map(|_| Vec::new());
    let mid = |a: [f32; 2], b: [f32; 2]| [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
    for (f, &(s, c)) in md.faces.iter().enumerate() {
        if !valid[f] {
            continue;
        }
        let face_uv = uv_src.map_or([0.0, 0.0], |u| {
            let mut sum = [0.0f32; 2];
            for k in 0..c {
                sum[0] += u[s + k][0];
                sum[1] += u[s + k][1];
            }
            [sum[0] / c as f32, sum[1] / c as f32]
        });
        for i in 0..c {
            let (en, ep_prev) = (corner_edge[s + i], corner_edge[s + (i + c - 1) % c]);
            if en == u32::MAX || ep_prev == u32::MAX {
                continue;
            }
            faces.push((corner_vert.len(), 4));
            corner_vert.extend([md.corner_vert[s + i], ebase + en, fbase + f as u32, ebase + ep_prev]);
            mat.push(md.mat.get(f).copied().unwrap_or(0));
            sharp.push(md.sharp.get(f).copied().unwrap_or(false));
            if let (Some(out), Some(src)) = (uv.as_mut(), uv_src) {
                let (u0, un, up) = (src[s + i], src[s + (i + 1) % c], src[s + (i + c - 1) % c]);
                out.extend([u0, mid(u0, un), face_uv, mid(up, u0)]);
            }
        }
    }
    MeshData { pos, corner_vert, faces, mat, sharp, uv, mats: md.mats.clone() }
}

/// The mesh after the modifiers, in stack order.
fn apply_ops(md: &MeshData, ops: &[Op]) -> MeshData {
    let mut cur = md.clone();
    for op in ops {
        match op {
            Op::Mirror(m) => {
                for a in 0..3 {
                    if m.axes[a] {
                        cur = mirror_mesh(&cur, a, m.tol);
                    }
                }
            }
            Op::Subsurf(levels) if *levels > 0 => cur = subdivide(&cur, *levels),
            Op::Subsurf(_) => {}
        }
    }
    cur
}

/// Normals are welded by direction: pack x, y, z into 10 bits each.
fn quantize_normal(n: V3) -> u32 {
    let q = |x: f32| (((x.clamp(-1.0, 1.0) * 511.0).round() as i32) + 512) as u32 & 0x3FF;
    (q(n[0]) << 20) | (q(n[1]) << 10) | q(n[2])
}

/// The mesh plus its mirror image across the plane `axis = 0`. Vertices on the plane are shared, so the
/// seam has no gap and shades smoothly.
fn mirror_mesh(md: &MeshData, axis: usize, tol: f32) -> MeshData {
    let n = md.pos.len();
    let mut pos = md.pos.clone();
    let mut map: Vec<u32> = Vec::with_capacity(n);
    for (i, p) in md.pos.iter().enumerate() {
        if p[axis].abs() <= tol {
            map.push(i as u32);
        } else {
            let mut q = *p;
            q[axis] = -q[axis];
            pos.push(q);
            map.push((pos.len() - 1) as u32);
        }
    }
    let nf = md.faces.len();
    let mut corner_vert = md.corner_vert.clone();
    let mut uv = md.uv.clone();
    let mut faces = md.faces.clone();
    let mut mat: Vec<i32> = (0..nf).map(|i| md.mat.get(i).copied().unwrap_or(0)).collect();
    let mut sharp: Vec<bool> = (0..nf).map(|i| md.sharp.get(i).copied().unwrap_or(false)).collect();
    for i in 0..nf {
        let (start, count) = md.faces[i];
        let new_start = corner_vert.len();
        // A reflection reverses the winding: write the corners backwards.
        for k in (0..count).rev() {
            let c = md.corner_vert.get(start + k).copied().unwrap_or(0);
            corner_vert.push(map.get(c as usize).copied().unwrap_or(c));
            if let Some(u) = uv.as_mut() {
                u.push(md.uv.as_ref().and_then(|x| x.get(start + k)).copied().unwrap_or([0.0, 0.0]));
            }
        }
        faces.push((new_start, count));
        let (m, s) = (mat[i], sharp[i]);
        mat.push(m);
        sharp.push(s);
    }
    MeshData { pos, corner_vert, faces, mat, sharp, uv, mats: md.mats.clone() }
}

fn local_bounds(md: &MeshData) -> Option<(V3, V3)> {
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for p in &md.pos {
        if !(p[0].is_finite() && p[1].is_finite() && p[2].is_finite()) {
            continue;
        }
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    if lo[0] > hi[0] { None } else { Some((lo, hi)) }
}

fn world_bounds(lo: V3, hi: V3, world: &M4) -> (V3, V3) {
    let (mut wl, mut wh) = ([f32::MAX; 3], [f32::MIN; 3]);
    for i in 0..8 {
        let c = [
            if i & 1 == 0 { lo[0] } else { hi[0] },
            if i & 2 == 0 { lo[1] } else { hi[1] },
            if i & 4 == 0 { lo[2] } else { hi[2] },
        ];
        let p = transform_point(world, c);
        for k in 0..3 {
            wl[k] = wl[k].min(p[k]);
            wh[k] = wh[k].max(p[k]);
        }
    }
    (wl, wh)
}

/// Which objects are backdrop (floor, dome, studio walls): much bigger than the part of the scene that holds
/// most of the triangles, and made of few triangles themselves. `items` = (min, max, triangles) in world space.
fn backdrop_flags(items: &[(V3, V3, usize)]) -> Vec<bool> {
    let n = items.len();
    let mut flags = vec![false; n];
    let total: usize = items.iter().map(|i| i.2).sum();
    if n < 3 || total == 0 {
        return flags;
    }
    let diag = |lo: &V3, hi: &V3| {
        let d = sub(*hi, *lo);
        dot(d, d).sqrt()
    };
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        diag(&items[a].0, &items[a].1).partial_cmp(&diag(&items[b].0, &items[b].1)).unwrap_or(std::cmp::Ordering::Equal)
    });
    // The smallest objects that together hold 85% of the triangles are the subject.
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    let mut acc = 0usize;
    for &i in &order {
        acc += items[i].2;
        for k in 0..3 {
            lo[k] = lo[k].min(items[i].0[k]);
            hi[k] = hi[k].max(items[i].1[k]);
        }
        if acc * 100 >= total * 85 {
            break;
        }
    }
    let core = diag(&lo, &hi);
    if !(core > 0.0) {
        return flags;
    }
    for i in 0..n {
        if diag(&items[i].0, &items[i].1) > 3.0 * core && items[i].2 * 100 < total * 15 {
            flags[i] = true;
        }
    }
    if flags.iter().all(|&x| x) {
        flags.iter_mut().for_each(|x| *x = false);
    }
    flags
}

struct Prepared {
    /// Index into the list of all instances
    inst: usize,
    ops: Vec<Op>,
    smooth: Option<f32>,
    min: V3,
    max: V3,
    tris: usize,
    /// Belongs to a switched-off collection / layer
    extra: bool,
}

/// Do the switched-off objects fit the scene (their middle inside its bounds, about its size)? Then they are shown by
/// default, as part of the picture; otherwise they are tucked away behind the B key.
fn extras_fit(main: (V3, V3), extra: (V3, V3)) -> bool {
    let diag = |lo: V3, hi: V3| {
        let d = sub(hi, lo);
        dot(d, d).sqrt()
    };
    let size = diag(main.0, main.1);
    if !(size > 0.0) {
        return true;
    }
    let pad = size * 0.15;
    let center = [
        (extra.0[0] + extra.1[0]) * 0.5,
        (extra.0[1] + extra.1[1]) * 0.5,
        (extra.0[2] + extra.1[2]) * 0.5,
    ];
    let inside = (0..3).all(|k| center[k] >= main.0[k] - pad && center[k] <= main.1[k] + pad);
    inside && diag(extra.0, extra.1) <= size * 2.5
}

pub(super) fn load(path: &Path) -> Result<ModelData, String> {
    let f = open(path)?;
    let dir = path.parent();

    // Objects of the scene (view layer / visible layers); if that finds nothing, every object.
    let mut g = gather(&f, true);
    if g.insts.is_empty() && g.extras.is_empty() {
        g = gather(&f, false);
    }
    // A file with meshes but no mesh objects (an asset library): show the meshes as they are.
    if g.insts.is_empty() && g.extras.is_empty() {
        for (mi, b) in f.blocks.iter().enumerate() {
            if code_is(b, "ME") {
                g.insts.push(Inst { mesh: mi, world: identity(), object: usize::MAX });
            }
        }
    }
    // Everything was switched off: then those objects are the scene.
    let promote = g.insts.is_empty();
    let all: Vec<(&Inst, bool)> =
        g.insts.iter().map(|i| (i, false)).chain(g.extras.iter().map(|i| (i, !promote))).collect();

    let mut cache: HashMap<usize, Result<MeshData, String>> = HashMap::new();
    let mut notes: Vec<String> = Vec::new();
    let mut budget = SUBDIV_TOTAL_BUDGET;

    // Pass 1: size, triangle count and modifiers of every object, to tell backdrop from subject.
    let mut prepared: Vec<Prepared> = Vec::new();
    for (i, &(inst, extra)) in all.iter().enumerate() {
        let entry = cache.entry(inst.mesh).or_insert_with(|| read_mesh(&f, &f.blocks[inst.mesh]));
        let md = match entry {
            Ok(md) => md,
            Err(e) => {
                notes.push(e.clone());
                continue;
            }
        };
        let Some((mut lo, mut hi)) = local_bounds(md) else { continue };
        let mut ops = modifier_ops(&f, inst.object);
        let mut corners: usize = md.faces.iter().map(|&(_, c)| c).sum();
        let mut tris: usize = md.faces.iter().map(|&(_, c)| c.saturating_sub(2)).sum();
        for op in ops.iter_mut() {
            match op {
                Op::Mirror(m) => {
                    for a in 0..3 {
                        if m.axes[a] {
                            let (nl, nh) = (lo[a].min(-hi[a]), hi[a].max(-lo[a]));
                            lo[a] = nl;
                            hi[a] = nh;
                            tris *= 2;
                            corners *= 2;
                        }
                    }
                }
                Op::Subsurf(levels) => {
                    let used = plan_levels(corners, *levels, budget);
                    *levels = used;
                    if used > 0 {
                        let quads = corners.saturating_mul(4usize.pow(used - 1));
                        tris = quads * 2;
                        corners = quads * 4;
                        budget = budget.saturating_sub(quads);
                    }
                }
            }
        }
        ops.retain(|o| !matches!(o, Op::Subsurf(0)));
        let smooth = smooth_limit(&f, inst.mesh, inst.object);
        let (min, max) = world_bounds(lo, hi, &inst.world);
        prepared.push(Prepared { inst: i, ops, smooth, min, max, tris, extra });
    }

    // Backdrop among the scene's own objects (floor, dome, studio walls)...
    let main_idx: Vec<usize> = prepared.iter().enumerate().filter(|(_, p)| !p.extra).map(|(i, _)| i).collect();
    let items: Vec<(V3, V3, usize)> = main_idx.iter().map(|&i| (prepared[i].min, prepared[i].max, prepared[i].tris)).collect();
    let main_flags = backdrop_flags(&items);
    let mut flags = vec![false; prepared.len()];
    for (k, &i) in main_idx.iter().enumerate() {
        flags[i] = main_flags[k];
    }
    // ...and the switched-off objects: shown when they fit the scene, else behind the B key.
    let (mut main_box, mut extra_box): (Option<(V3, V3)>, Option<(V3, V3)>) = (None, None);
    for (i, p) in prepared.iter().enumerate() {
        let slot = if p.extra {
            &mut extra_box
        } else if flags[i] {
            continue;
        } else {
            &mut main_box
        };
        let b = slot.get_or_insert((p.min, p.max));
        for k in 0..3 {
            b.0[k] = b.0[k].min(p.min[k]);
            b.1[k] = b.1[k].max(p.max[k]);
        }
    }
    if let (Some(m), Some(e)) = (main_box, extra_box) {
        if !extras_fit(m, e) {
            for (i, p) in prepared.iter().enumerate() {
                if p.extra {
                    flags[i] = true;
                }
            }
        }
    }

    // Pass 2: build the mesh.
    let mut mesh = Mesh::default();
    let mut slots = Slots::default();
    let mut mats: HashMap<u64, MatLook> = HashMap::new();
    for (pi, p) in prepared.iter().enumerate() {
        let (inst, _) = all[p.inst];
        let Some(Ok(md)) = cache.get(&inst.mesh) else { continue };
        mesh.backdrop_mode = flags[pi];
        if p.ops.is_empty() {
            emit_mesh(&f, md, &inst.world, &mut slots, &mut mesh, &mut mats, dir, p.smooth)?;
        } else {
            let current = apply_ops(md, &p.ops);
            emit_mesh(&f, &current, &inst.world, &mut slots, &mut mesh, &mut mats, dir, p.smooth)?;
        }
    }
    mesh.backdrop_mode = false;

    if mesh.pos.is_empty() {
        let why = notes.first().cloned().unwrap_or_else(|| "no visible mesh objects found".to_string());
        return Err(format!("Couldn't read any mesh from this .blend (saved by Blender {}): {why}", pretty_version(&f.version)));
    }

    // Light: the scene's sun, or the lamps seen from the middle of what is shown.
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for (pi, p) in prepared.iter().enumerate() {
        if flags[pi] {
            continue;
        }
        for k in 0..3 {
            lo[k] = lo[k].min(p.min[k]);
            hi[k] = hi[k].max(p.max[k]);
        }
    }
    let center = if lo[0] <= hi[0] { [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5, (lo[2] + hi[2]) * 0.5] } else { [0.0; 3] };
    let light = pick_light(&g.lamps, center);

    // Blender's own up axis is Z.
    Ok(ModelData { mesh, format: "Blend", zup: true, flat: false, points: false, light, slots: slots.list })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_text() {
        assert_eq!(pretty_version("293"), "2.93");
        assert_eq!(pretty_version("0500"), "5.00");
        assert_eq!(pretty_version("0402"), "4.02");
    }

    #[test]
    fn quaternion_identity_and_quarter_turn() {
        assert_eq!(quat_matrix([1.0, 0.0, 0.0, 0.0]), identity());
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let m = quat_matrix([h, 0.0, 0.0, h]); // 90 degrees about Z
        let p = transform_point(&m, [1.0, 0.0, 0.0]);
        assert!(p[0].abs() < 1e-5 && (p[1] - 1.0).abs() < 1e-5);
    }

    #[test]
    fn newell_normal_of_a_square() {
        let n = newell(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]]);
        assert!(n[0].abs() < 1e-6 && n[1].abs() < 1e-6 && n[2] > 1.0);
    }

    #[test]
    fn block_codes() {
        let b = Block { code: *b"OB\0\0", off: 0, size: 0, old: 0, sdna: 0 };
        assert!(code_is(&b, "OB"));
        assert!(!code_is(&b, "O"));
    }

    fn test_file(struct_name: &str, field: &str, field_size: usize, bytes: Vec<u8>) -> BlendFile {
        BlendFile {
            blocks: vec![Block { code: *b"OB\0\0", off: 0, size: bytes.len(), old: 0, sdna: 0 }],
            d: bytes,
            ptr: 8,
            be: false,
            version: "300".into(),
            by_old: HashMap::new(),
            dna: Dna {
                structs: vec![Struct {
                    name: struct_name.into(),
                    size: field_size,
                    fields: vec![Field { name: field.into(), off: 0, size: field_size }],
                }],
                by_name: HashMap::new(),
            },
        }
    }

    fn matrix_bytes(translation: [f32; 3]) -> Vec<u8> {
        let m: [f32; 16] = [
            1.0, 0.0, 0.0, 0.0, //
            0.0, 1.0, 0.0, 0.0, //
            0.0, 0.0, 1.0, 0.0, //
            translation[0], translation[1], translation[2], 1.0,
        ];
        m.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn saved_matrix_is_used_under_either_field_name() {
        for name in ["obmat", "object_to_world"] {
            let f = test_file("Object", name, 64, matrix_bytes([3.0, 4.0, 5.0]));
            assert_eq!(transform_point(&world_matrix(&f, 0, 0), [0.0; 3]), [3.0, 4.0, 5.0]);
        }
    }

    #[test]
    fn viewport_hidden_and_bounds_objects_are_skipped() {
        let hidden = test_file("Object", "visibility_flag", 2, 1i16.to_le_bytes().to_vec());
        assert!(skip_object(&hidden, 0));
        let old_hidden = test_file("Object", "restrictflag", 1, vec![1]);
        assert!(skip_object(&old_hidden, 0));
        let bounds = test_file("Object", "dt", 1, vec![1]);
        assert!(skip_object(&bounds, 0));
        let solid = test_file("Object", "dt", 1, vec![3]);
        assert!(!skip_object(&solid, 0));
    }

    #[test]
    fn backdrop_is_much_bigger_with_few_triangles() {
        let car = |x: f32| ([x, 0.0, 0.0], [x + 1.0, 1.0, 1.0], 20_000);
        let floor = ([-30.0, -30.0, -0.1], [30.0, 30.0, 0.0], 2);
        let items = vec![car(0.0), car(1.0), car(2.0), floor];
        assert_eq!(backdrop_flags(&items), vec![false, false, false, true]);
        // Two big things and nothing else: nothing is hidden
        assert_eq!(backdrop_flags(&[floor, floor]), vec![false, false]);
    }

    fn one_triangle() -> MeshData {
        MeshData {
            pos: vec![[1.0, 0.0, 0.0], [2.0, 0.0, 0.0], [1.0, 1.0, 0.0]],
            corner_vert: vec![0, 1, 2],
            faces: vec![(0, 3)],
            mat: vec![0],
            sharp: vec![false],
            uv: Some(vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]),
            mats: vec![],
        }
    }

    #[test]
    fn mirror_adds_a_reflected_copy_with_reversed_winding() {
        let m = mirror_mesh(&one_triangle(), 0, 0.001);
        assert_eq!(m.faces.len(), 2);
        assert_eq!(m.pos.len(), 6); // nothing lies on the plane, so nothing is shared
        assert_eq!(m.pos[3], [-1.0, 0.0, 0.0]);
        assert_eq!(&m.corner_vert[3..6], &[5, 4, 3]);
        assert_eq!(m.uv.as_ref().unwrap().len(), 6);
    }

    #[test]
    fn mirror_shares_vertices_on_the_plane() {
        let mut md = one_triangle();
        md.pos[0] = [0.0, 0.0, 0.0];
        let m = mirror_mesh(&md, 0, 0.001);
        assert_eq!(m.pos.len(), 5); // the vertex on x = 0 is reused
        assert_eq!(m.corner_vert[5], 0);
    }

    #[test]
    fn light_comes_from_the_sun_or_towards_the_lamp() {
        let sun = Lamp { sun: true, pos: [0.0; 3], toward: [0.0, 0.0, 1.0], energy: 3.0 };
        let point = Lamp { sun: false, pos: [10.0, 0.0, 0.0], toward: [0.0, 0.0, 1.0], energy: 100.0 };
        assert_eq!(pick_light(&[sun, point], [0.0; 3]), Some([0.0, 0.0, 1.0]));
        let point = Lamp { sun: false, pos: [10.0, 0.0, 0.0], toward: [0.0, 0.0, 1.0], energy: 100.0 };
        let d = pick_light(&[point], [0.0; 3]).unwrap();
        assert!((d[0] - 1.0).abs() < 1e-5 && d[1].abs() < 1e-5 && d[2].abs() < 1e-5);
        assert_eq!(pick_light(&[], [0.0; 3]), None);
    }

    #[test]
    fn blender_paths_resolve_relative_to_the_file() {
        assert_eq!(base_name("//textures\\leaf.png"), "leaf.png");
        assert_eq!(base_name("C:/art/bark.jpg"), "bark.jpg");
    }

    /// A hand-made zstd frame holding one raw (uncompressed) block.
    fn tiny_zstd_frame(payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 256);
        let mut f = vec![0x28, 0xB5, 0x2F, 0xFD, 0x20, payload.len() as u8];
        f.extend_from_slice(&[((payload.len() as u32) << 3) as u8 | 1, 0, 0]); // last raw block
        f.extend_from_slice(payload);
        f
    }

    #[test]
    fn zstd_frame_is_unpacked() {
        assert_eq!(unzstd(&tiny_zstd_frame(b"BLENDER-test")).unwrap(), b"BLENDER-test");
    }

    #[test]
    fn zstd_seek_table_single_frame_is_unpacked() {
        let mut f = tiny_zstd_frame(b"BLENDER-test");
        let frame_len = f.len() as u32;
        f.extend_from_slice(&[0x5E, 0x2A, 0x4D, 0x18]); // skippable frame
        f.extend_from_slice(&17u32.to_le_bytes()); // 1 entry (8) + footer (9)
        f.extend_from_slice(&frame_len.to_le_bytes());
        f.extend_from_slice(&12u32.to_le_bytes());
        f.extend_from_slice(&1u32.to_le_bytes()); // frame count
        f.push(0); // descriptor
        f.extend_from_slice(&[0xB1, 0xEA, 0x92, 0x8F]);
        assert_eq!(unzstd(&f).unwrap(), b"BLENDER-test");
    }

    #[test]
    fn zstd_seek_table_frames_are_all_unpacked() {
        let first = tiny_zstd_frame(b"BLENDER-");
        let second = tiny_zstd_frame(b"test");
        let mut f = first.clone();
        f.extend_from_slice(&second);
        f.extend_from_slice(&[0x5E, 0x2A, 0x4D, 0x18]); // skippable frame
        f.extend_from_slice(&25u32.to_le_bytes()); // 2 entries (16) + footer (9)
        for (frame, size) in [(&first, 8u32), (&second, 4u32)] {
            f.extend_from_slice(&(frame.len() as u32).to_le_bytes());
            f.extend_from_slice(&size.to_le_bytes());
        }
        f.extend_from_slice(&2u32.to_le_bytes());
        f.push(0);
        f.extend_from_slice(&[0xB1, 0xEA, 0x92, 0x8F]);
        assert_eq!(unzstd(&f).unwrap(), b"BLENDER-test");
    }

    #[test]
    fn subdividing_a_quad_makes_four_rounded_quads() {
        let quad = MeshData {
            pos: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]],
            corner_vert: vec![0, 1, 2, 3],
            faces: vec![(0, 4)],
            mat: vec![0],
            sharp: vec![false],
            uv: Some(vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]),
            mats: vec![],
        };
        let s = subdivide_once(&quad);
        assert_eq!(s.faces.len(), 4);
        assert_eq!(s.pos.len(), 4 + 1 + 4); // vertices + face point + edge points
        assert_eq!(s.corner_vert.len(), 16);
        assert_eq!(s.uv.as_ref().unwrap().len(), 16);
        assert_eq!(s.pos[0], [0.125, 0.125, 0.0]); // boundary rule: (6p + a + b) / 8
        assert_eq!(s.pos[4], [0.5, 0.5, 0.0]); // face point
    }

    #[test]
    fn subdividing_a_cube_keeps_it_closed_and_shrinks_it() {
        let c = [
            [-1.0, -1.0, -1.0], [1.0, -1.0, -1.0], [1.0, 1.0, -1.0], [-1.0, 1.0, -1.0],
            [-1.0, -1.0, 1.0], [1.0, -1.0, 1.0], [1.0, 1.0, 1.0], [-1.0, 1.0, 1.0],
        ];
        let quads: [[u32; 4]; 6] = [[0, 3, 2, 1], [4, 5, 6, 7], [0, 1, 5, 4], [1, 2, 6, 5], [2, 3, 7, 6], [3, 0, 4, 7]];
        let md = MeshData {
            pos: c.to_vec(),
            corner_vert: quads.iter().flatten().copied().collect(),
            faces: (0..6).map(|i| (i * 4, 4)).collect(),
            mat: vec![0; 6],
            sharp: vec![false; 6],
            uv: None,
            mats: vec![],
        };
        let s = subdivide_once(&md);
        assert_eq!(s.faces.len(), 24);
        assert_eq!(s.pos.len(), 8 + 6 + 12);
        // A corner of a closed cube is pulled inwards: (F + 2R + (n-3)P) / n = 5/9 for the cube's corners
        let want = 5.0 / 9.0;
        assert!((s.pos[6][0] - want).abs() < 1e-5 && (s.pos[6][1] - want).abs() < 1e-5 && (s.pos[6][2] - want).abs() < 1e-5);
    }

    #[test]
    fn subdivision_levels_respect_the_budget() {
        assert_eq!(plan_levels(1000, 3, 10_000_000), 3);
        assert_eq!(plan_levels(400_000, 3, 10_000_000), 1); // 400k * 4 = 1.6M quads at level 2 is over budget
        assert_eq!(plan_levels(1000, 3, 500), 0);
    }

    #[test]
    fn equal_normals_weld_and_different_ones_do_not() {
        assert_eq!(quantize_normal([0.0, 0.0, 1.0]), quantize_normal([0.0, 0.0, 1.0]));
        assert_ne!(quantize_normal([0.0, 0.0, 1.0]), quantize_normal([0.0, 1.0, 0.0]));
    }

    #[test]
    fn extras_are_shown_when_they_fit_the_scene() {
        let room = ([-1.0, -1.0, 0.0], [1.0, 1.0, 2.0]);
        assert!(extras_fit(room, ([-0.9, -0.9, 0.0], [0.9, 0.9, 1.5])));
        assert!(!extras_fit(room, ([20.0, 0.0, 0.0], [22.0, 1.0, 1.0]))); // lined up far away
        assert!(!extras_fit(room, ([-30.0, -30.0, 0.0], [30.0, 30.0, 1.0]))); // far bigger than the scene
    }

    #[test]
    fn lamps_are_blended_towards_the_stronger_one() {
        let a = Lamp { sun: false, pos: [10.0, 0.0, 0.0], toward: [0.0, 0.0, 1.0], energy: 100.0 };
        let b = Lamp { sun: false, pos: [0.0, 10.0, 0.0], toward: [0.0, 0.0, 1.0], energy: 1.0 };
        let d = pick_light(&[a, b], [0.0; 3]).unwrap();
        assert!(d[0] > 0.9 && d[1] > 0.0 && d[1] < 0.2);
    }

    #[test]
    fn rejects_other_files() {
        let dir = std::env::temp_dir().join("quicklook_blend_test.blend");
        std::fs::write(&dir, b"not a blender file at all").unwrap();
        assert!(open(&dir).is_err());
        let _ = std::fs::remove_file(&dir);
    }
}
