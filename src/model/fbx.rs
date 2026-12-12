//! Autodesk FBX (binary 6100-7700+ and ASCII), pure Rust.
//!
//! An FBX file is a tree of nodes (`name`, properties, children). We read only what a preview needs:
//! `Objects` (Geometry, Model, Material, Texture, Video), `Connections` (who is attached to whom) and the up axis
//! from `GlobalSettings`. Everything else (animation, skinning, cameras, lights...) is skipped while reading, so
//! big rigged files open quickly. Meshes are drawn in their bind pose with the node transforms applied.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    io::Read,
    path::Path,
};

use super::*;

const MAX_NODES: usize = 4_000_000;
/// Largest array we unpack (bytes), as a guard against corrupt sizes.
const MAX_UNPACKED: usize = 300 << 20;
const MAX_DEPTH: u32 = 48;

enum Prop {
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    Ints(Vec<i32>),
    Floats(Vec<f64>),
}

impl Prop {
    fn num(&self) -> Option<f64> {
        match self {
            Prop::Int(i) => Some(*i as f64),
            Prop::Float(f) => Some(*f),
            _ => None,
        }
    }
}

struct Node {
    name: String,
    props: Vec<Prop>,
    children: Vec<Node>,
}

impl Node {
    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    fn int(&self, i: usize) -> Option<i64> {
        match self.props.get(i)? {
            Prop::Int(v) => Some(*v),
            Prop::Float(f) => Some(*f as i64),
            _ => None,
        }
    }

    fn string(&self, i: usize) -> Option<&str> {
        match self.props.get(i)? {
            Prop::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Numbers of an array node: binary array property, or the `a:` child of an ASCII `*N { a: ... }`.
    fn floats(&self) -> Cow<'_, [f64]> {
        for p in &self.props {
            match p {
                Prop::Floats(v) => return Cow::Borrowed(v.as_slice()),
                Prop::Ints(v) => return Cow::Owned(v.iter().map(|&i| i as f64).collect()),
                _ => {}
            }
        }
        if let Some(a) = self.child("a") {
            return Cow::Owned(a.props.iter().filter_map(Prop::num).collect());
        }
        Cow::Borrowed(&[][..])
    }

    fn ints(&self) -> Cow<'_, [i32]> {
        for p in &self.props {
            match p {
                Prop::Ints(v) => return Cow::Borrowed(v.as_slice()),
                Prop::Floats(v) => return Cow::Owned(v.iter().map(|&f| f as i32).collect()),
                _ => {}
            }
        }
        if let Some(a) = self.child("a") {
            return Cow::Owned(a.props.iter().filter_map(Prop::num).map(|f| f as i32).collect());
        }
        Cow::Borrowed(&[][..])
    }

    /// The numbers of `P: "name", "type", "label", "flags", v1, v2, ...` in this node's Properties70.
    fn property(&self, key: &str) -> Option<Vec<f64>> {
        let p70 = self.child("Properties70")?;
        for p in p70.children.iter().filter(|c| c.name == "P") {
            if p.string(0) == Some(key) {
                return Some(p.props.iter().skip(4).filter_map(Prop::num).collect());
            }
        }
        None
    }

    fn vec3(&self, key: &str, default: [f64; 3]) -> [f64; 3] {
        match self.property(key) {
            Some(v) if v.len() >= 3 => [v[0], v[1], v[2]],
            _ => default,
        }
    }
}

// ------------------------------------------------------------------------------------------
// Reading: binary
// ------------------------------------------------------------------------------------------

/// What we keep while reading: three top-level nodes, and from `Objects` only what the preview draws.
fn skip(depth: u32, parent: &str, name: &str) -> bool {
    match depth {
        0 => !matches!(name, "GlobalSettings" | "Objects" | "Connections"),
        1 => parent == "Objects" && !matches!(name, "Geometry" | "Model" | "Material" | "Texture" | "Video"),
        _ => false,
    }
}

fn take<'a>(d: &'a [u8], p: &mut usize, n: usize) -> Result<&'a [u8], String> {
    let end = p.checked_add(n).ok_or("Corrupt FBX file")?;
    let s = d.get(*p..end).ok_or("Unexpected end of FBX file")?;
    *p = end;
    Ok(s)
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn le64(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

fn fbx_string(bytes: &[u8]) -> String {
    let mut s = String::from_utf8_lossy(bytes).into_owned();
    // Object names are stored as "name\0\1Class".
    if let Some(i) = s.find("\u{0}\u{1}") {
        s.truncate(i);
    }
    s
}

struct Binary<'a> {
    d: &'a [u8],
    wide: bool,
    nodes: usize,
}

impl<'a> Binary<'a> {
    fn header_len(&self) -> usize {
        if self.wide { 25 } else { 13 }
    }

    /// Nodes in `[*pos, end)`; a record of zeros ends the list.
    fn nodes(&mut self, pos: &mut usize, end: usize, depth: u32, parent: &str) -> Result<Vec<Node>, String> {
        if depth > MAX_DEPTH {
            return Err("FBX nesting is too deep".into());
        }
        let d = self.d;
        let hdr = self.header_len();
        let mut out = Vec::new();
        while *pos + hdr <= end {
            let h = &d[*pos..*pos + hdr];
            let (node_end, nprops, plen, nlen) = if self.wide {
                (le64(&h[0..8]) as usize, le64(&h[8..16]) as usize, le64(&h[16..24]) as usize, h[24] as usize)
            } else {
                (le32(&h[0..4]) as usize, le32(&h[4..8]) as usize, le32(&h[8..12]) as usize, h[12] as usize)
            };
            if node_end == 0 {
                *pos += hdr;
                break;
            }
            let name_start = *pos + hdr;
            let props_start = name_start.checked_add(nlen).ok_or("Corrupt FBX file")?;
            let props_end = props_start.checked_add(plen).ok_or("Corrupt FBX file")?;
            if node_end > d.len() || node_end > end || props_end > node_end || name_start > d.len() {
                return Err("Corrupt FBX file (bad node size)".into());
            }
            self.nodes += 1;
            if self.nodes > crate::limits::count(MAX_NODES) {
                return Err("This FBX file has too many nodes".into());
            }
            let name = String::from_utf8_lossy(&d[name_start..props_start]).into_owned();
            if skip(depth, parent, &name) {
                *pos = node_end;
                continue;
            }
            let props = self.props(props_start, nprops)?;
            let mut child_pos = props_end;
            let children = if child_pos < node_end { self.nodes(&mut child_pos, node_end, depth + 1, &name)? } else { Vec::new() };
            *pos = node_end;
            out.push(Node { name, props, children });
        }
        Ok(out)
    }

    fn props(&self, start: usize, count: usize) -> Result<Vec<Prop>, String> {
        let d = self.d;
        let mut p = start;
        let mut out = Vec::with_capacity(count.min(64));
        for _ in 0..count {
            let t = take(d, &mut p, 1)?[0];
            let prop = match t {
                b'Y' => {
                    let b = take(d, &mut p, 2)?;
                    Prop::Int(i16::from_le_bytes([b[0], b[1]]) as i64)
                }
                b'C' => Prop::Int(take(d, &mut p, 1)?[0] as i64),
                b'I' => Prop::Int(le32(take(d, &mut p, 4)?) as i32 as i64),
                b'L' => Prop::Int(le64(take(d, &mut p, 8)?) as i64),
                b'F' => Prop::Float(f32::from_bits(le32(take(d, &mut p, 4)?)) as f64),
                b'D' => Prop::Float(f64::from_bits(le64(take(d, &mut p, 8)?))),
                b'S' => {
                    let n = le32(take(d, &mut p, 4)?) as usize;
                    Prop::Str(fbx_string(take(d, &mut p, n)?))
                }
                b'R' => {
                    let n = le32(take(d, &mut p, 4)?) as usize;
                    Prop::Bytes(take(d, &mut p, n)?.to_vec())
                }
                b'f' | b'd' | b'l' | b'i' | b'b' => {
                    let esz = match t {
                        b'f' | b'i' => 4,
                        b'd' | b'l' => 8,
                        _ => 1,
                    };
                    let alen = le32(take(d, &mut p, 4)?) as usize;
                    let enc = le32(take(d, &mut p, 4)?);
                    let clen = le32(take(d, &mut p, 4)?) as usize;
                    let raw = take(d, &mut p, clen)?;
                    let want = if crate::limits::unlimited() {
                        alen.checked_mul(esz).ok_or("FBX array is too large")?
                    } else {
                        alen.checked_mul(esz).filter(|&n| n <= MAX_UNPACKED).ok_or("FBX array is too large")?
                    };
                    let bytes: Cow<[u8]> = if enc == 1 {
                        let mut out = Vec::with_capacity(want);
                        flate2::read::ZlibDecoder::new(raw)
                            .take(want as u64)
                            .read_to_end(&mut out)
                            .map_err(|e| format!("Can't unpack an FBX array: {e}"))?;
                        Cow::Owned(out)
                    } else {
                        Cow::Borrowed(raw)
                    };
                    if bytes.len() < want {
                        return Err("FBX array is shorter than announced".into());
                    }
                    let b = &bytes[..want];
                    match t {
                        b'f' => Prop::Floats(b.chunks_exact(4).map(|c| f32::from_bits(le32(c)) as f64).collect()),
                        b'd' => Prop::Floats(b.chunks_exact(8).map(|c| f64::from_bits(le64(c))).collect()),
                        b'i' => Prop::Ints(b.chunks_exact(4).map(|c| le32(c) as i32).collect()),
                        b'l' => Prop::Ints(b.chunks_exact(8).map(|c| le64(c) as i64 as i32).collect()),
                        _ => Prop::Ints(b.iter().map(|&v| v as i32).collect()),
                    }
                }
                _ => return Err("Unknown property type in FBX file".into()),
            };
            out.push(prop);
        }
        Ok(out)
    }
}

fn parse_binary(data: &[u8]) -> Result<Vec<Node>, String> {
    if data.len() < 27 {
        return Err("This FBX file is too short".into());
    }
    let version = le32(&data[23..27]);
    let mut reader = Binary { d: data, wide: version >= 7500, nodes: 0 };
    let mut pos = 27;
    reader.nodes(&mut pos, data.len(), 0, "")
}

// ------------------------------------------------------------------------------------------
// Reading: ASCII
// ------------------------------------------------------------------------------------------

struct Ascii<'a> {
    s: &'a [u8],
    i: usize,
    nodes: usize,
}

impl<'a> Ascii<'a> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    /// Whitespace, newlines and `; comments`.
    fn skip_all(&mut self) {
        while let Some(c) = self.peek() {
            if c == b';' {
                while let Some(c) = self.peek() {
                    if c == b'\n' {
                        break;
                    }
                    self.i += 1;
                }
            } else if c.is_ascii_whitespace() {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    fn skip_inline(&mut self) {
        while matches!(self.peek(), Some(b' ') | Some(b'\t')) {
            self.i += 1;
        }
    }

    fn values(&mut self) -> Vec<Prop> {
        let mut out = Vec::new();
        self.skip_inline();
        loop {
            match self.peek() {
                None | Some(b'\n') | Some(b'\r') | Some(b'{') | Some(b'}') | Some(b';') => break,
                Some(b'"') => {
                    self.i += 1;
                    let start = self.i;
                    while let Some(c) = self.peek() {
                        if c == b'"' {
                            break;
                        }
                        self.i += 1;
                    }
                    let text = String::from_utf8_lossy(&self.s[start..self.i]).into_owned();
                    self.i += 1; // closing quote
                    out.push(Prop::Str(text));
                }
                Some(b'*') => {
                    // "*24 {": the array length, not needed
                    self.i += 1;
                    while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                        self.i += 1;
                    }
                }
                Some(b',') => {
                    self.i += 1;
                    self.skip_all(); // a value list may continue on the next line
                    continue;
                }
                Some(_) => {
                    let start = self.i;
                    while let Some(c) = self.peek() {
                        if c == b',' || c == b'{' || c == b'}' || c.is_ascii_whitespace() {
                            break;
                        }
                        self.i += 1;
                    }
                    let token = String::from_utf8_lossy(&self.s[start..self.i]).into_owned();
                    if token.is_empty() {
                        self.i += 1; // never loop in place
                    } else if let Ok(v) = token.parse::<i64>() {
                        out.push(Prop::Int(v));
                    } else if let Ok(v) = token.parse::<f64>() {
                        out.push(Prop::Float(v));
                    } else {
                        out.push(Prop::Str(token));
                    }
                }
            }
            self.skip_inline();
            if self.peek() == Some(b',') {
                continue; // handled at the top of the loop
            }
            if !matches!(self.peek(), Some(b'*') | Some(b'"')) {
                // A value was read and no comma follows: the statement ends here (or a "{" follows).
                break;
            }
        }
        out
    }

    fn nodes(&mut self, depth: u32) -> Result<Vec<Node>, String> {
        if depth > 64 {
            return Err("FBX nesting is too deep".into());
        }
        let mut out = Vec::new();
        loop {
            self.skip_all();
            match self.peek() {
                None => break,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                _ => {}
            }
            let start = self.i;
            while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || c == b'_') {
                self.i += 1;
            }
            let name = String::from_utf8_lossy(&self.s[start..self.i]).into_owned();
            self.skip_inline();
            if name.is_empty() || self.peek() != Some(b':') {
                return Err("This isn't a valid ASCII FBX file".into());
            }
            self.i += 1;
            self.nodes += 1;
            if self.nodes > crate::limits::count(MAX_NODES) {
                return Err("This FBX file has too many nodes".into());
            }
            let props = self.values();
            self.skip_inline();
            let children = if self.peek() == Some(b'{') {
                self.i += 1;
                self.nodes(depth + 1)?
            } else {
                Vec::new()
            };
            out.push(Node { name, props, children });
        }
        Ok(out)
    }
}

fn parse(data: &[u8]) -> Result<Vec<Node>, String> {
    if data.starts_with(b"Kaydara FBX Binary") {
        parse_binary(data)
    } else {
        let mut a = Ascii { s: data, i: 0, nodes: 0 };
        a.nodes(0)
    }
}

// ------------------------------------------------------------------------------------------
// Scene
// ------------------------------------------------------------------------------------------

/// How the values of one layer element (normals, uvs, colours, materials) map onto the mesh.
struct Layer<'a> {
    mapping: &'a str,
    indexed: bool,
    data: Cow<'a, [f64]>,
    index: Cow<'a, [i32]>,
}

fn layer<'a>(g: &'a Node, element: &str, data_name: &str, index_name: &str) -> Option<Layer<'a>> {
    let n = g.child(element)?;
    let mapping = n.child("MappingInformationType").and_then(|c| c.string(0)).unwrap_or("ByPolygonVertex");
    let reference = n.child("ReferenceInformationType").and_then(|c| c.string(0)).unwrap_or("Direct");
    let data = n.child(data_name)?.floats();
    let index = n.child(index_name).map(|c| c.ints()).unwrap_or_default();
    Some(Layer { mapping, indexed: reference != "Direct" && !index.is_empty(), data, index })
}

impl<'a> Layer<'a> {
    /// Which value (element number) belongs to this polygon corner.
    fn element(&self, corner: usize, vertex: usize, poly: usize) -> Option<usize> {
        let base = match self.mapping {
            "ByPolygonVertex" => corner,
            "ByVertice" | "ByVertex" => vertex,
            "ByPolygon" => poly,
            "AllSame" => 0,
            _ => corner,
        };
        if self.indexed {
            let i = *self.index.get(base)?;
            if i < 0 { None } else { Some(i as usize) }
        } else {
            Some(base)
        }
    }

    fn value(&self, element: usize, comps: usize) -> Option<&[f64]> {
        let start = element.checked_mul(comps)?;
        self.data.get(start..start.checked_add(comps)?)
    }
}

struct MatInfo {
    color: V3,
    slot: Option<usize>,
}

fn base_name(s: &str) -> &str {
    s.rsplit(|c| c == '/' || c == '\\').next().unwrap_or(s)
}

fn is_color_property(p: &str) -> bool {
    let l = p.to_ascii_lowercase();
    (l.contains("diffuse") || l.contains("base") || l == "color") && !l.contains("normal") && !l.contains("bump")
}

fn local_matrix(node: &Node) -> M4 {
    let t = node.vec3("Lcl Translation", [0.0; 3]);
    let r = node.vec3("Lcl Rotation", [0.0; 3]);
    let s = node.vec3("Lcl Scaling", [1.0; 3]);
    let pre = node.vec3("PreRotation", [0.0; 3]);
    let post = node.vec3("PostRotation", [0.0; 3]);
    let order = node.property("RotationOrder").and_then(|v| v.first().copied()).unwrap_or(0.0) as i32;
    let seq = match order {
        1 => [0, 2, 1],
        2 => [1, 2, 0],
        3 => [1, 0, 2],
        4 => [2, 0, 1],
        5 => [2, 1, 0],
        _ => [0, 1, 2],
    };
    let rad = |v: [f64; 3]| [v[0].to_radians() as f32, v[1].to_radians() as f32, v[2].to_radians() as f32];
    let rot = euler_matrix(rad(r), seq);
    let pre = euler_matrix(rad(pre), [0, 1, 2]);
    let post_inv = transpose(&euler_matrix(rad(post), [0, 1, 2]));
    let scale = scale3([s[0] as f32, s[1] as f32, s[2] as f32]);
    let translation = translate([t[0] as f32, t[1] as f32, t[2] as f32]);
    // T * Rpre * R * Rpost^-1 * S (pivots and offsets are not applied)
    mul(&translation, &mul(&pre, &mul(&rot, &mul(&post_inv, &scale))))
}

fn world_matrix(
    id: i64,
    models: &HashMap<i64, &Node>,
    parent_of: &HashMap<i64, i64>,
    cache: &mut HashMap<i64, M4>,
    depth: u32,
) -> M4 {
    if let Some(m) = cache.get(&id) {
        return *m;
    }
    let Some(node) = models.get(&id) else { return identity() };
    let local = local_matrix(node);
    let world = match parent_of.get(&id) {
        Some(&p) if depth < 64 => mul(&world_matrix(p, models, parent_of, cache, depth + 1), &local),
        _ => local,
    };
    cache.insert(id, world);
    world
}

/// Texture slot for an FBX Texture node: the picture embedded in its Video node, or the file next to the model.
fn texture_slot(tex: &Node, video: Option<&Node>, dir: Option<&Path>, decode: bool) -> Slot {
    let name_of = |n: &Node| -> Option<String> {
        ["RelativeFilename", "FileName", "Filename"]
            .iter()
            .filter_map(|k| n.child(k).and_then(|c| c.string(0)))
            .find(|s| !s.is_empty())
            .map(|s| s.to_string())
    };
    let name = name_of(tex).or_else(|| video.and_then(|v| name_of(v))).unwrap_or_default();
    let mut image = None;
    if decode {
        // 1) the picture stored inside the FBX
        if let Some(content) = video.and_then(|v| v.child("Content")) {
            match content.props.first() {
                Some(Prop::Bytes(b)) if !b.is_empty() => image = decode_bytes(b).ok(),
                Some(Prop::Str(s)) if s.len() > 16 => image = base64_decode(s).and_then(|b| decode_bytes(&b).ok()),
                _ => {}
            }
        }
        // 2) a file with that name next to the model (or at the stored path)
        if image.is_none() && !name.is_empty() {
            let mut candidates = Vec::new();
            if let Some(d) = dir {
                candidates.push(d.join(name.replace('\\', "/")));
                candidates.push(d.join(base_name(&name)));
            }
            candidates.push(Path::new(&name).to_path_buf());
            image = candidates.iter().filter(|p| p.is_file()).find_map(|p| decode_file(p).ok());
        }
    }
    Slot { name, image }
}

pub(super) fn load(path: &Path) -> Result<ModelData, String> {
    let bytes = std::fs::read(fs_path(path)).map_err(|e| e.to_string())?;
    let roots = parse(&bytes)?;
    drop(bytes);
    let dir = path.parent();

    let objects = roots.iter().find(|n| n.name == "Objects").ok_or("This FBX file has no objects")?;
    let zup = roots
        .iter()
        .find(|n| n.name == "GlobalSettings")
        .and_then(|g| g.property("UpAxis"))
        .and_then(|v| v.first().copied())
        .map_or(false, |v| v as i32 == 2);

    let mut geoms: HashMap<i64, &Node> = HashMap::new();
    let mut models: HashMap<i64, &Node> = HashMap::new();
    let mut materials: HashMap<i64, &Node> = HashMap::new();
    let mut textures: HashMap<i64, &Node> = HashMap::new();
    let mut videos: HashMap<i64, &Node> = HashMap::new();
    for n in &objects.children {
        let Some(id) = n.int(0) else { continue };
        match n.name.as_str() {
            "Geometry" => {
                geoms.insert(id, n);
            }
            "Model" => {
                models.insert(id, n);
            }
            "Material" => {
                materials.insert(id, n);
            }
            "Texture" => {
                textures.insert(id, n);
            }
            "Video" => {
                videos.insert(id, n);
            }
            _ => {}
        }
    }

    // Connections: child -> parent.
    let mut parent_of: HashMap<i64, i64> = HashMap::new();
    let mut model_geoms: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut model_mats: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut mat_tex: HashMap<i64, i64> = HashMap::new();
    let mut tex_video: HashMap<i64, i64> = HashMap::new();
    if let Some(conn) = roots.iter().find(|n| n.name == "Connections") {
        for c in conn.children.iter().filter(|c| c.name == "C") {
            let (Some(child), Some(parent)) = (c.int(1), c.int(2)) else { continue };
            let prop = c.string(3).unwrap_or("");
            if models.contains_key(&child) && models.contains_key(&parent) {
                parent_of.insert(child, parent);
            } else if geoms.contains_key(&child) && models.contains_key(&parent) {
                model_geoms.entry(parent).or_default().push(child);
            } else if materials.contains_key(&child) && models.contains_key(&parent) {
                model_mats.entry(parent).or_default().push(child);
            } else if textures.contains_key(&child) && materials.contains_key(&parent) {
                if prop.is_empty() || is_color_property(prop) {
                    mat_tex.entry(parent).or_insert(child);
                }
            } else if videos.contains_key(&child) && textures.contains_key(&parent) {
                tex_video.entry(parent).or_insert(child);
            }
        }
    }

    let mut mesh = Mesh::default();
    let mut slots = Slots::default();
    let mut world_cache: HashMap<i64, M4> = HashMap::new();
    let mut used_geoms: Vec<i64> = Vec::new();

    for node in objects.children.iter().filter(|n| n.name == "Model") {
        let Some(model_id) = node.int(0) else { continue };
        let Some(gids) = model_geoms.get(&model_id) else { continue };
        let world = world_matrix(model_id, &models, &parent_of, &mut world_cache, 0);

        // Materials in connection order: the polygons' material numbers refer to this list.
        let mut infos: Vec<MatInfo> = Vec::new();
        for mid in model_mats.get(&model_id).map(|v| v.as_slice()).unwrap_or(&[]) {
            let Some(mat) = materials.get(mid) else { continue };
            let color = {
                let c = mat.vec3("DiffuseColor", [-1.0; 3]);
                if c[0] < 0.0 || c[0] + c[1] + c[2] < 0.03 {
                    DEFAULT_COLOR
                } else {
                    [c[0] as f32, c[1] as f32, c[2] as f32]
                }
            };
            let slot = mat_tex.get(mid).and_then(|tid| {
                let tex = textures.get(tid)?;
                let video = tex_video.get(tid).and_then(|v| videos.get(v)).copied();
                slots.named(format!("tex{tid}"), |decode| texture_slot(tex, video, dir, decode))
            });
            infos.push(MatInfo { color, slot });
        }

        for gid in gids {
            let Some(g) = geoms.get(gid) else { continue };
            used_geoms.push(*gid);
            add_geometry(g, &world, &infos, &mut mesh, &mut slots)?;
        }
    }

    // Geometry that no model points at (rare): show it as it is rather than nothing.
    if mesh.pos.is_empty() {
        for (gid, g) in &geoms {
            if !used_geoms.contains(gid) {
                add_geometry(g, &identity(), &[], &mut mesh, &mut slots)?;
            }
        }
    }
    if mesh.pos.is_empty() {
        return Err("No polygon meshes found in this FBX file (curves and NURBS surfaces aren't shown)".into());
    }
    Ok(ModelData { mesh, format: "FBX", zup, flat: false, points: false, light: None, slots: slots.list })
}

fn add_geometry(g: &Node, world: &M4, infos: &[MatInfo], mesh: &mut Mesh, slots: &mut Slots) -> Result<(), String> {
    let verts = g.child("Vertices").map(|n| n.floats()).unwrap_or_default();
    let indices = g.child("PolygonVertexIndex").map(|n| n.ints()).unwrap_or_default();
    if verts.len() < 9 || indices.len() < 3 {
        return Ok(());
    }
    let normals = layer(g, "LayerElementNormal", "Normals", "NormalsIndex");
    let uvs = layer(g, "LayerElementUV", "UV", "UVIndex");
    let colors = layer(g, "LayerElementColor", "Colors", "ColorIndex");
    let material_layer = g.child("LayerElementMaterial");
    let mat_numbers = material_layer.and_then(|m| m.child("Materials")).map(|n| n.ints()).unwrap_or_default();
    let mat_all_same = material_layer
        .and_then(|m| m.child("MappingInformationType"))
        .and_then(|c| c.string(0))
        .map_or(false, |m| m == "AllSame");

    let mut groups: BTreeMap<usize, Group> = BTreeMap::new();
    let mut polygon: Vec<(usize, usize)> = Vec::new(); // (vertex, corner)
    let mut poly_no = 0usize;
    for (corner, &raw) in indices.iter().enumerate() {
        let last = raw < 0;
        let vertex = (if last { !raw } else { raw }) as usize;
        polygon.push((vertex, corner));
        if !last {
            continue;
        }
        let material = if mat_all_same {
            mat_numbers.first().copied().unwrap_or(0).max(0) as usize
        } else {
            mat_numbers.get(poly_no).copied().unwrap_or(0).max(0) as usize
        };
        let group = groups.entry(material).or_default();
        for k in 1..polygon.len().saturating_sub(1) {
            for &(vertex, corner) in &[polygon[0], polygon[k], polygon[k + 1]] {
                let Some(p) = verts.get(vertex * 3..vertex * 3 + 3) else { continue };
                let n_el = normals.as_ref().and_then(|l| l.element(corner, vertex, poly_no));
                let t_el = uvs.as_ref().and_then(|l| l.element(corner, vertex, poly_no));
                let c_el = colors.as_ref().and_then(|l| l.element(corner, vertex, poly_no));
                let key = (
                    vertex as u32,
                    n_el.map_or(u32::MAX, |e| e as u32),
                    t_el.map_or(u32::MAX, |e| e as u32),
                    c_el.map_or(u32::MAX, |e| e as u32),
                );
                let i = group.vertex(key, || {
                    let pos = transform_point(world, [p[0] as f32, p[1] as f32, p[2] as f32]);
                    let nrm = n_el
                        .and_then(|e| normals.as_ref().and_then(|l| l.value(e, 3)))
                        .map_or([0.0, 1.0, 0.0], |v| transform_dir(world, [v[0] as f32, v[1] as f32, v[2] as f32]));
                    let uv = t_el
                        .and_then(|e| uvs.as_ref().and_then(|l| l.value(e, 2)))
                        .map_or([0.0, 0.0], |v| [v[0] as f32, 1.0 - v[1] as f32]); // FBX v points up
                    let col = c_el
                        .and_then(|e| colors.as_ref().and_then(|l| l.value(e, 4)))
                        .map_or([1.0, 1.0, 1.0], |v| [v[0] as f32, v[1] as f32, v[2] as f32]);
                    (pos, nrm, uv, col)
                });
                group.idx.push(i);
            }
        }
        polygon.clear();
        poly_no += 1;
    }

    let has_n = normals.is_some();
    let has_uv = uvs.is_some();
    let has_c = colors.is_some();
    for (material, group) in groups {
        if group.idx.is_empty() {
            continue;
        }
        let info = infos.get(material);
        let color = if has_c { [1.0; 3] } else { info.map_or(DEFAULT_COLOR, |i| i.color) };
        let slot = if has_uv { info.and_then(|i| i.slot).or_else(|| slots.unnamed()) } else { None };
        mesh.add(
            &group.pos,
            has_n.then_some(group.nrm.as_slice()),
            has_c.then_some(group.col.as_slice()),
            color,
            has_uv.then_some(group.uv.as_slice()),
            slot,
            &group.idx,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_fbx_cube_face() {
        let text = br#"; FBX 7.3.0 project file
FBXHeaderExtension:  {
    FBXHeaderVersion: 1003
}
GlobalSettings:  {
    Properties70:  {
        P: "UpAxis", "int", "Integer", "",2
    }
}
Objects:  {
    Geometry: 100, "Geometry::Tri", "Mesh" {
        Vertices: *9 {
            a: 0,0,0,1,0,0,
            0,1,0
        }
        PolygonVertexIndex: *3 {
            a: 0,1,-3
        }
    }
    Model: 200, "Model::Tri", "Mesh" {
    }
}
Connections:  {
    C: "OO",100,200
    C: "OO",200,0
}
"#;
        let roots = parse(text).unwrap();
        let objects = roots.iter().find(|n| n.name == "Objects").unwrap();
        let g = objects.child("Geometry").unwrap();
        assert_eq!(g.int(0), Some(100));
        assert_eq!(g.child("Vertices").unwrap().floats().len(), 9);
        assert_eq!(&*g.child("PolygonVertexIndex").unwrap().ints(), &[0, 1, -3]);
        let gs = roots.iter().find(|n| n.name == "GlobalSettings").unwrap();
        assert_eq!(gs.property("UpAxis"), Some(vec![2.0]));
    }

    #[test]
    fn layer_mapping_by_polygon_vertex_with_index() {
        let l = Layer {
            mapping: "ByPolygonVertex",
            indexed: true,
            data: Cow::Owned(vec![0.0, 0.0, 1.0, 1.0]),
            index: Cow::Owned(vec![1, 0, 1]),
        };
        assert_eq!(l.element(0, 5, 0), Some(1));
        assert_eq!(l.value(1, 2), Some(&[1.0, 1.0][..]));
        assert_eq!(l.element(9, 0, 0), None);
    }

    #[test]
    fn object_names_lose_their_class_suffix() {
        assert_eq!(fbx_string(b"Cube\0\x01Model"), "Cube");
    }
}
