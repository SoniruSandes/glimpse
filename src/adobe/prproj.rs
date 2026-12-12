//! Premiere Pro projects (`.prproj`): sequences, their tracks and clips, the media they use, and a playable cut.
//!
//! A project is gzip-compressed XML (older ones plain XML): a flat list of objects under `<PremiereData>`. An
//! object has `ObjectID="12"` or `ObjectUID="<guid>"`; other objects point to it with `ObjectRef` / `ObjectURef`.
//! There is no documented schema and it moves between releases, so nothing here depends on a fixed nesting:
//! we index every object and *follow references by the type of the object they lead to*
//! (sequence -> track groups -> tracks -> track items -> sub clip -> clip -> media source -> media -> path).
//!
//! Times are in "ticks", 254 016 000 000 per second.
//!
//! **Playing a project.** Premiere projects can't be rendered without Premiere, but their *edit* can be played:
//! [`play_plan`] flattens the sequence to "which source clip is on top at each moment" and writes it as an mpv EDL
//! (`edl://file,start=..,length=..;...`), which the existing player plays like one video, sound included.
//! Effects, transitions, speed changes, stills and nested sequences aren't rendered (they are reported).

use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

pub const TICKS_PER_SECOND: f64 = 254_016_000_000.0;
const MAX_XML_BYTES: u64 = 900 << 20;
const MAX_NODES: usize = 8_000_000;

// ------------------------------------------------------------------------------------------
// Model
// ------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MediaKind {
    Video,
    Audio,
    Still,
    Other,
}

#[derive(Clone, Debug)]
pub struct MediaFile {
    pub name: String,
    /// The path the project stores.
    pub stated: String,
    /// Where the file really is on this computer (also when it was found next to the project instead).
    pub found: Option<PathBuf>,
    pub relinked: bool,
    pub kind: MediaKind,
}

#[derive(Clone, Debug)]
pub struct Clip {
    pub name: String,
    /// Timeline position, seconds.
    pub start: f64,
    pub end: f64,
    /// Where in the source file the clip starts, seconds.
    pub src_in: f64,
    pub media: Option<usize>,
    /// Index of the sequence this clip nests.
    pub nested: Option<usize>,
    pub speed: f64,
    pub disabled: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Track {
    pub label: String,
    pub clips: Vec<Clip>,
}

#[derive(Clone, Debug, Default)]
pub struct Sequence {
    pub name: String,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub duration: f64,
    pub video: Vec<Track>,
    pub audio: Vec<Track>,
}

pub struct Project {
    pub path: PathBuf,
    pub format: Option<String>,
    pub sequences: Vec<Sequence>,
    pub media: Vec<MediaFile>,
    pub truncated: bool,
}

impl Sequence {
    pub fn clip_count(&self) -> usize {
        self.video.iter().chain(self.audio.iter()).map(|t| t.clips.len()).sum()
    }
}

pub fn kind_of(name: &str) -> MediaKind {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "mov" | "mxf" | "avi" | "mkv" | "m4v" | "mpg" | "mpeg" | "mpe" | "wmv" | "webm" | "mts" | "m2ts" | "ts"
        | "3gp" | "flv" | "ogv" | "r3d" | "braw" | "mj2" | "dv" | "vob" | "m2v" => MediaKind::Video,
        "wav" | "mp3" | "aif" | "aiff" | "m4a" | "aac" | "flac" | "ogg" | "oga" | "opus" | "wma" | "bwf" | "ac3" => MediaKind::Audio,
        "jpg" | "jpeg" | "png" | "gif" | "tif" | "tiff" | "psd" | "ai" | "bmp" | "webp" | "svg" | "exr" | "dpx" | "tga" | "eps"
        | "heic" | "heif" | "ico" => MediaKind::Still,
        _ => MediaKind::Other,
    }
}

// ------------------------------------------------------------------------------------------
// XML (just enough: elements, attributes, text; the heavy effect / property subtrees are not kept)
// ------------------------------------------------------------------------------------------

struct Node {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<u32>,
}

struct Doc {
    nodes: Vec<Node>,
    /// ObjectID / ObjectUID -> node
    ids: HashMap<String, u32>,
    truncated: bool,
}

/// Elements whose whole subtree is dropped: effect chains, parameters and property bags are the bulk of a
/// project and carry nothing we show.
fn skipped(name: &str) -> bool {
    matches!(
        name,
        "Node" | "Properties" | "Components" | "ComponentOwner" | "Keyframes" | "StartKeyframeValue" | "DVAMarker" | "Markers"
    ) || name.ends_with("Component")
        || name.ends_with("ComponentChain")
        || name.ends_with("ComponentParam")
        || name.ends_with("ParamBase")
        || name.ends_with("Param")
}

fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        match rest.find(';').filter(|&j| j <= 10) {
            Some(j) => {
                let e = &rest[1..j];
                let ch = match e {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ if e.starts_with("#x") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
                    _ if e.starts_with('#') => e[1..].parse::<u32>().ok().and_then(char::from_u32),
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
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn parse_xml(data: &[u8]) -> Doc {
    let mut doc = Doc { nodes: Vec::new(), ids: HashMap::new(), truncated: false };
    let mut stack: Vec<u32> = Vec::new();
    let mut skip_depth = 0usize;
    let n = data.len();
    let mut i = 0usize;

    while i < n {
        if data[i] != b'<' {
            // Text up to the next tag.
            let end = data[i..].iter().position(|&b| b == b'<').map_or(n, |p| i + p);
            if skip_depth == 0 {
                if let Some(&top) = stack.last() {
                    let raw = &data[i..end];
                    if raw.len() <= 4096 && raw.iter().any(|b| !b.is_ascii_whitespace()) {
                        let s = String::from_utf8_lossy(raw);
                        let node = &mut doc.nodes[top as usize];
                        node.text.push_str(unescape(s.trim()).as_str());
                    }
                }
            }
            i = end;
            continue;
        }
        // A tag.
        if data[i..].starts_with(b"<!--") {
            i = find_bytes(data, i + 4, b"-->").map_or(n, |p| p + 3);
            continue;
        }
        if data[i..].starts_with(b"<![CDATA[") {
            let end = find_bytes(data, i + 9, b"]]>").unwrap_or(n);
            if skip_depth == 0 {
                if let Some(&top) = stack.last() {
                    let raw = &data[i + 9..end.min(n)];
                    if raw.len() <= 4096 {
                        doc.nodes[top as usize].text.push_str(&String::from_utf8_lossy(raw));
                    }
                }
            }
            i = (end + 3).min(n);
            continue;
        }
        if data[i..].starts_with(b"<?") || data[i..].starts_with(b"<!") {
            i = data[i..].iter().position(|&b| b == b'>').map_or(n, |p| i + p + 1);
            continue;
        }
        // End tag.
        if data.get(i + 1) == Some(&b'/') {
            let end = data[i..].iter().position(|&b| b == b'>').map_or(n, |p| i + p + 1);
            if skip_depth > 0 {
                skip_depth -= 1;
            } else {
                stack.pop();
            }
            i = end;
            continue;
        }
        // Start tag: name, attributes, maybe '/>'.
        let mut j = i + 1;
        while j < n && !data[j].is_ascii_whitespace() && data[j] != b'>' && data[j] != b'/' {
            j += 1;
        }
        let name = String::from_utf8_lossy(&data[i + 1..j]).into_owned();
        let mut attrs: Vec<(String, String)> = Vec::new();
        let mut self_closing = false;
        loop {
            while j < n && data[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= n {
                break;
            }
            if data[j] == b'>' {
                j += 1;
                break;
            }
            if data[j] == b'/' {
                self_closing = true;
                j += 1;
                continue;
            }
            let ks = j;
            while j < n && data[j] != b'=' && !data[j].is_ascii_whitespace() && data[j] != b'>' && data[j] != b'/' {
                j += 1;
            }
            let key = String::from_utf8_lossy(&data[ks..j]).into_owned();
            while j < n && data[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < n && data[j] == b'=' {
                j += 1;
                while j < n && data[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < n && (data[j] == b'"' || data[j] == b'\'') {
                    let q = data[j];
                    let vs = j + 1;
                    let ve = data[vs..].iter().position(|&b| b == q).map_or(n, |p| vs + p);
                    attrs.push((key, unescape(&String::from_utf8_lossy(&data[vs..ve]))));
                    j = (ve + 1).min(n);
                }
            }
        }
        i = j;

        if skip_depth > 0 {
            if !self_closing {
                skip_depth += 1;
            }
            continue;
        }
        if skipped(&name) {
            if !self_closing {
                skip_depth = 1;
            }
            continue;
        }
        if doc.nodes.len() >= crate::limits::count(MAX_NODES) {
            doc.truncated = true;
            break;
        }
        let idx = doc.nodes.len() as u32;
        for (k, v) in &attrs {
            if k == "ObjectID" || k == "ObjectUID" {
                doc.ids.insert(v.clone(), idx);
            }
        }
        doc.nodes.push(Node { name, attrs, text: String::new(), children: Vec::new() });
        if let Some(&parent) = stack.last() {
            doc.nodes[parent as usize].children.push(idx);
        }
        if !self_closing {
            stack.push(idx);
        }
    }
    doc
}

fn find_bytes(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from >= hay.len() {
        return None;
    }
    hay[from..].windows(needle.len()).position(|w| w == needle).map(|p| from + p)
}

impl Doc {
    fn name(&self, n: u32) -> &str {
        &self.nodes[n as usize].name
    }

    fn attr(&self, n: u32, key: &str) -> Option<&str> {
        self.nodes[n as usize].attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    fn text(&self, n: u32) -> &str {
        self.nodes[n as usize].text.trim()
    }

    fn child(&self, n: u32, name: &str) -> Option<u32> {
        self.nodes[n as usize].children.iter().copied().find(|&c| self.name(c) == name)
    }

    /// First descendant with this name (document order).
    fn desc(&self, n: u32, name: &str) -> Option<u32> {
        let mut stack = vec![n];
        while let Some(cur) = stack.pop() {
            for &c in self.nodes[cur as usize].children.iter() {
                if self.name(c) == name {
                    return Some(c);
                }
            }
            for &c in self.nodes[cur as usize].children.iter().rev() {
                stack.push(c);
            }
        }
        None
    }

    fn desc_text(&self, n: u32, name: &str) -> Option<&str> {
        self.desc(n, name).map(|d| self.text(d)).filter(|t| !t.is_empty())
    }

    fn target(&self, n: u32) -> Option<u32> {
        let r = self.attr(n, "ObjectRef").or_else(|| self.attr(n, "ObjectURef"))?;
        self.ids.get(r).copied()
    }

    /// Every reference inside `n` whose target is one of `names`, in document order: (the referencing element, target).
    fn refs_to(&self, n: u32, names: &dyn Fn(&str) -> bool) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        let mut stack = vec![n];
        while let Some(cur) = stack.pop() {
            if cur != n {
                if let Some(t) = self.target(cur) {
                    if names(self.name(t)) {
                        out.push((cur, t));
                    }
                }
            }
            for &c in self.nodes[cur as usize].children.iter().rev() {
                stack.push(c);
            }
        }
        out
    }

    fn first_ref(&self, n: u32, names: &dyn Fn(&str) -> bool) -> Option<u32> {
        self.refs_to(n, names).into_iter().next().map(|(_, t)| t)
    }
}

// ------------------------------------------------------------------------------------------
// Loading
// ------------------------------------------------------------------------------------------

fn read_xml(path: &Path) -> Result<Vec<u8>, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut head = [0u8; 2];
    let n = file.read(&mut head).map_err(|e| e.to_string())?;
    drop(file);
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    if n == 2 && head == [0x1F, 0x8B] {
        let limit = crate::limits::bytes(MAX_XML_BYTES);
        flate2::read::GzDecoder::new(file)
            .take(limit)
            .read_to_end(&mut out)
            .map_err(|e| format!("The project's compression is damaged ({e})"))?;
    } else {
        let limit = crate::limits::bytes(MAX_XML_BYTES);
        file.take(limit).read_to_end(&mut out).map_err(|e| e.to_string())?;
    }
    if !out.windows(12).take(2048).any(|w| w == b"PremiereData") && find_bytes(&out, 0, b"<PremiereData").is_none() {
        return Err("This isn't a Premiere Pro project (no <PremiereData> inside)".into());
    }
    Ok(out)
}

pub fn load(path: &Path) -> Result<Project, String> {
    let xml = read_xml(path)?;
    let doc = parse_xml(&xml);
    drop(xml);
    let mut project = extract(&doc, path);
    project.truncated = doc.truncated;
    Ok(project)
}

fn ticks(doc: &Doc, n: Option<u32>) -> Option<f64> {
    let t = doc.text(n?);
    t.parse::<i64>().ok().map(|v| v as f64).or_else(|| t.parse::<f64>().ok())
}

fn secs(ticks: f64) -> f64 {
    ticks / TICKS_PER_SECOND
}

fn ordered(doc: &Doc, refs: Vec<(u32, u32)>) -> Vec<u32> {
    let mut keyed: Vec<(i64, usize, u32)> = refs
        .into_iter()
        .enumerate()
        .map(|(i, (r, t))| (doc.attr(r, "Index").and_then(|v| v.parse::<i64>().ok()).unwrap_or(i as i64), i, t))
        .collect();
    keyed.sort_by_key(|k| (k.0, k.1));
    let mut seen = std::collections::HashSet::new();
    keyed.into_iter().map(|k| k.2).filter(|t| seen.insert(*t)).collect()
}

fn extract(doc: &Doc, path: &Path) -> Project {
    let project_dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut resolver = Resolver::new(project_dir);

    // Format version: <PremiereData Version="3"> and <Project Version="..">.
    let mut format = None;
    for (i, node) in doc.nodes.iter().enumerate() {
        if node.name == "Project" && doc.attr(i as u32, "Version").is_some() && (doc.attr(i as u32, "ObjectID").is_some() || doc.attr(i as u32, "ObjectUID").is_some()) {
            format = doc.attr(i as u32, "Version").map(|v| format!("project format {v}"));
            break;
        }
    }

    // Sequences (object definitions only, not references).
    let seq_nodes: Vec<u32> = (0..doc.nodes.len() as u32)
        .filter(|&n| doc.name(n) == "Sequence" && (doc.attr(n, "ObjectID").is_some() || doc.attr(n, "ObjectUID").is_some()))
        .collect();
    let seq_index: HashMap<u32, usize> = seq_nodes.iter().enumerate().map(|(i, &n)| (n, i)).collect();

    let mut media: Vec<MediaFile> = Vec::new();
    let mut media_index: HashMap<u32, usize> = HashMap::new();
    let mut sequences = Vec::new();

    for (si, &sn) in seq_nodes.iter().enumerate() {
        let mut seq = Sequence { name: doc.desc_text(sn, "Name").map(str::to_string).unwrap_or_default(), fps: 0.0, ..Default::default() };
        if seq.name.is_empty() {
            seq.name = format!("Sequence {}", si + 1);
        }

        // Track groups.
        // (A group can be referenced twice by the same sequence; list each once.)
        let groups_of = |name: &str| -> Vec<u32> {
            let mut seen = std::collections::HashSet::new();
            doc.refs_to(sn, &|n| n == name).into_iter().map(|(_, t)| t).filter(|t| seen.insert(*t)).collect()
        };
        let video_groups = groups_of("VideoTrackGroup");
        let audio_groups = groups_of("AudioTrackGroup");

        if let Some(&g) = video_groups.first() {
            if let Some(rate) = ticks(doc, doc.desc(g, "FrameRate")).filter(|&r| r > 0.0) {
                seq.fps = TICKS_PER_SECOND / rate;
            }
            if let Some(rect) = doc.desc_text(g, "FrameRect") {
                let nums: Vec<i64> = rect.split(',').filter_map(|p| p.trim().parse().ok()).collect();
                if nums.len() == 4 {
                    seq.width = (nums[2] - nums[0]).max(0) as u32;
                    seq.height = (nums[3] - nums[1]).max(0) as u32;
                }
            }
        }

        let mut read_tracks = |groups: &[u32], track_type: &str, item_type: &str, prefix: &str| -> Vec<Track> {
            let mut tracks = Vec::new();
            for &g in groups {
                let refs = doc.refs_to(g, &|n| n == track_type);
                for t in ordered(doc, refs) {
                    let items = doc.refs_to(t, &|n| n == item_type);
                    let mut clips = Vec::new();
                    for item in ordered(doc, items) {
                        if let Some(clip) = read_clip(doc, item, &seq_index, &mut media, &mut media_index, &mut resolver) {
                            clips.push(clip);
                        }
                    }
                    clips.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
                    tracks.push(Track { label: format!("{prefix}{}", tracks.len() + 1), clips });
                }
            }
            tracks
        };
        seq.video = read_tracks(&video_groups, "VideoClipTrack", "VideoClipTrackItem", "V");
        seq.audio = read_tracks(&audio_groups, "AudioClipTrack", "AudioClipTrackItem", "A");
        seq.duration = seq
            .video
            .iter()
            .chain(seq.audio.iter())
            .flat_map(|t| t.clips.iter())
            .fold(0.0f64, |m, c| m.max(c.end));
        sequences.push(seq);
    }

    // Media that no sequence uses still belongs in the media list (the project panel).
    for n in 0..doc.nodes.len() as u32 {
        if doc.name(n) == "Media" && (doc.attr(n, "ObjectUID").is_some() || doc.attr(n, "ObjectID").is_some()) && !media_index.contains_key(&n) {
            if let Some(m) = read_media(doc, n, &mut resolver) {
                media_index.insert(n, media.len());
                media.push(m);
            }
        }
    }
    Project { path: path.to_path_buf(), format, sequences, media, truncated: false }
}

fn read_media(doc: &Doc, n: u32, resolver: &mut Resolver) -> Option<MediaFile> {
    let actual = doc.desc_text(n, "ActualMediaFilePath").map(str::to_string);
    let file = doc.desc_text(n, "FilePath").map(str::to_string);
    let rel = doc.desc_text(n, "RelativePath").map(str::to_string);
    let stated = actual.clone().or_else(|| file.clone()).or_else(|| rel.clone())?;
    let name = file_name_of(&stated);
    let mut candidates: Vec<String> = Vec::new();
    candidates.extend(actual);
    candidates.extend(file);
    let (found, relinked) = resolver.resolve(&candidates, rel.as_deref(), &name);
    Some(MediaFile { kind: kind_of(&name), name, stated, found, relinked })
}

fn file_name_of(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

fn read_clip(
    doc: &Doc,
    item: u32,
    seq_index: &HashMap<u32, usize>,
    media: &mut Vec<MediaFile>,
    media_index: &mut HashMap<u32, usize>,
    resolver: &mut Resolver,
) -> Option<Clip> {
    // Timeline position: <TrackItem><Start>..</Start><End>..</End>.
    let ti = doc.desc(item, "TrackItem").unwrap_or(item);
    let start = ticks(doc, doc.child(ti, "Start")).or_else(|| ticks(doc, doc.desc(item, "Start"))).unwrap_or(0.0);
    let end = ticks(doc, doc.child(ti, "End")).or_else(|| ticks(doc, doc.desc(item, "End")))?;
    if end <= start {
        return None;
    }

    let sub = doc.first_ref(item, &|n| n == "SubClip");
    let clip_node = sub
        .and_then(|s| doc.first_ref(s, &|n| n == "VideoClip" || n == "AudioClip"))
        .or_else(|| doc.first_ref(item, &|n| n == "VideoClip" || n == "AudioClip"));

    let name = sub
        .and_then(|s| doc.desc_text(s, "Name"))
        .or_else(|| doc.desc_text(item, "Name"))
        .map(str::to_string);
    let src_in = clip_node.and_then(|c| ticks(doc, doc.desc(c, "InPoint"))).unwrap_or(0.0);

    let mut speed = 1.0;
    for scope in [Some(item), sub, clip_node].into_iter().flatten() {
        if let Some(v) = doc.desc_text(scope, "PlaybackSpeed").and_then(|t| t.parse::<f64>().ok()) {
            if v > 0.0 && (v - 1.0).abs() > 1e-6 {
                speed = v;
            }
        }
    }
    let disabled = ["Disabled", "IsDisabled"].iter().any(|k| doc.desc_text(item, k).map_or(false, |t| t == "true" || t == "1"));

    let mut media_ref = None;
    let mut nested = None;
    if let Some(c) = clip_node {
        if let Some(src) = doc.first_ref(c, &|n| n.ends_with("MediaSource")) {
            if let Some(m) = doc.first_ref(src, &|n| n == "Media") {
                media_ref = Some(m);
            }
        }
        if media_ref.is_none() {
            if let Some(s) = doc.first_ref(c, &|n| n == "Sequence") {
                nested = seq_index.get(&s).copied();
            }
        }
    }
    let media_idx = media_ref.and_then(|m| {
        if let Some(&i) = media_index.get(&m) {
            return Some(i);
        }
        let file = read_media(doc, m, resolver)?;
        media_index.insert(m, media.len());
        media.push(file);
        Some(media.len() - 1)
    });

    let name = name
        .filter(|n| !n.is_empty())
        .or_else(|| media_idx.map(|i| media[i].name.clone()))
        .unwrap_or_else(|| "Clip".to_string());
    Some(Clip { name, start: secs(start), end: secs(end), src_in: secs(src_in), media: media_idx, nested, speed, disabled })
}

// ------------------------------------------------------------------------------------------
// Finding media again (smart relink)
// ------------------------------------------------------------------------------------------

/// Looks for a project's media where it says, then next to the project (editors move whole project folders
/// between computers and drives).
struct Resolver {
    project_dir: PathBuf,
    index: Option<HashMap<String, PathBuf>>,
}

impl Resolver {
    fn new(project_dir: PathBuf) -> Self {
        Self { project_dir, index: None }
    }

    fn resolve(&mut self, absolute: &[String], relative: Option<&str>, file_name: &str) -> (Option<PathBuf>, bool) {
        for p in absolute {
            let path = native_path(p);
            if path.is_absolute() && path.is_file() {
                return (Some(path), false);
            }
        }
        if let Some(rel) = relative {
            let path = self.project_dir.join(native_path(rel));
            if path.is_file() {
                return (Some(path), false);
            }
        }
        if file_name.is_empty() {
            return (None, false);
        }
        let dir = self.project_dir.clone();
        let index = self.index.get_or_insert_with(|| build_index(&dir));
        match index.get(&file_name.to_lowercase()) {
            Some(p) => (Some(p.clone()), true),
            None => (None, false),
        }
    }
}

/// A path from the project, made to work on this system: "C:\Media\a.mp4" on Linux is not a path here.
fn native_path(p: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(p.replace('/', "\\"))
    } else {
        PathBuf::from(p.replace('\\', "/"))
    }
}

fn build_index(dir: &Path) -> HashMap<String, PathBuf> {
    let mut map = HashMap::new();
    let mut budget = 40_000usize;
    // The project's own folder (4 levels), and its parent (3 levels): media often sits beside the project folder.
    let mut roots = vec![(dir.to_path_buf(), 4u32)];
    if let Some(parent) = dir.parent() {
        roots.push((parent.to_path_buf(), 3));
    }
    for (root, depth) in roots {
        let mut stack = vec![(root, depth)];
        while let Some((d, left)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&d) else { continue };
            for e in entries.flatten() {
                if budget == 0 {
                    return map;
                }
                budget -= 1;
                let p = e.path();
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_dir() {
                    if left > 1 {
                        stack.push((p, left - 1));
                    }
                } else if let Some(n) = p.file_name().and_then(|n| n.to_str()) {
                    map.entry(n.to_lowercase()).or_insert(p);
                }
            }
        }
    }
    map
}

// ------------------------------------------------------------------------------------------
// The playable cut
// ------------------------------------------------------------------------------------------

/// One piece of the played cut: `edl_start` is where it lies in the played video, `tl_start` where in the sequence.
#[derive(Clone, Debug)]
pub struct Seg {
    pub edl_start: f64,
    pub len: f64,
    pub tl_start: f64,
}

pub struct PlayPlan {
    /// "edl://..." for mpv.
    pub edl: String,
    pub segments: Vec<Seg>,
    pub audio_only: bool,
    /// What is not in the cut, in words: "2 clips with offline media", ...
    pub notes: Vec<String>,
}

impl PlayPlan {
    /// Sequence time -> played time (a gap maps to the start of the next piece).
    pub fn to_played(&self, tl: f64) -> Option<f64> {
        for s in &self.segments {
            if tl < s.tl_start + s.len {
                return Some(s.edl_start + (tl - s.tl_start).max(0.0));
            }
        }
        None
    }

    /// Played time -> sequence time.
    pub fn to_timeline(&self, played: f64) -> f64 {
        for s in &self.segments {
            if played < s.edl_start + s.len {
                return s.tl_start + (played - s.edl_start).max(0.0);
            }
        }
        self.segments.last().map_or(0.0, |s| s.tl_start + s.len)
    }
}

fn edl_str(s: &str) -> String {
    // Length-prefixed, so any character in a path is safe.
    format!("%{}%{}", s.len(), s)
}

/// Build the cut for a sequence: the topmost clip at each moment (video tracks; or audio tracks when the sequence
/// has no video).
pub fn play_plan(project: &Project, seq: &Sequence) -> Result<PlayPlan, String> {
    let has_video_clips = seq.video.iter().any(|t| !t.clips.is_empty());
    let (tracks, want, audio_only) = if has_video_clips {
        (&seq.video, MediaKind::Video, false)
    } else {
        (&seq.audio, MediaKind::Audio, true)
    };

    let mut cuts: Vec<f64> = Vec::new();
    for t in tracks.iter() {
        for c in &t.clips {
            cuts.push(c.start);
            cuts.push(c.end);
        }
    }
    cuts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    cuts.dedup_by(|a, b| (*a - *b).abs() < 1e-6);

    #[derive(Default)]
    struct Piece {
        path: PathBuf,
        src: f64,
        tl: f64,
        len: f64,
        id: (usize, usize),
    }
    let mut pieces: Vec<Piece> = Vec::new();
    let (mut offline, mut stills, mut speed, mut nested, mut generated) = (0, 0, 0, 0, 0);
    let mut counted: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();

    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        if b - a < 1e-4 {
            continue;
        }
        // Topmost enabled clip covering [a, b].
        let mut top: Option<(usize, usize)> = None;
        for (ti, t) in tracks.iter().enumerate().rev() {
            if let Some(ci) = t.clips.iter().position(|c| !c.disabled && c.start <= a + 1e-6 && c.end >= b - 1e-6) {
                top = Some((ti, ci));
                break;
            }
        }
        let Some((ti, ci)) = top else { continue };
        let clip = &tracks[ti].clips[ci];
        let first_time = counted.insert((ti, ci));
        let usable = if let Some(mi) = clip.media {
            let m = &project.media[mi];
            match (&m.found, m.kind) {
                (None, _) => {
                    if first_time {
                        offline += 1;
                    }
                    None
                }
                (Some(_), MediaKind::Still) => {
                    if first_time {
                        stills += 1;
                    }
                    None
                }
                (Some(p), k) if k == want || (want == MediaKind::Video && k == MediaKind::Other) => {
                    if (clip.speed - 1.0).abs() > 1e-6 {
                        if first_time {
                            speed += 1;
                        }
                        None
                    } else {
                        Some(p.clone())
                    }
                }
                _ => None,
            }
        } else if clip.nested.is_some() {
            if first_time {
                nested += 1;
            }
            None
        } else {
            if first_time {
                generated += 1;
            }
            None
        };
        let Some(path) = usable else { continue };
        let src = clip.src_in + (a - clip.start);
        match pieces.last_mut() {
            Some(last) if last.id == (ti, ci) && (last.tl + last.len - a).abs() < 1e-4 => last.len += b - a,
            _ => pieces.push(Piece { path, src, tl: a, len: b - a, id: (ti, ci) }),
        }
    }

    if pieces.is_empty() {
        let mut why = Vec::new();
        if offline > 0 {
            why.push(format!("{offline} clips use media that can't be found"));
        }
        if stills > 0 {
            why.push(format!("{stills} are still images"));
        }
        if speed + nested + generated > 0 {
            why.push(format!("{} are speed changes, nested sequences or titles", speed + nested + generated));
        }
        return Err(if why.is_empty() { "This sequence has no clips to play".to_string() } else { format!("Nothing can be played: {}", why.join(", ")) });
    }

    let mut edl = String::from("edl://");
    let mut segments = Vec::new();
    let mut played = 0.0f64;
    for (i, p) in pieces.iter().enumerate() {
        if i > 0 {
            edl.push(';');
        }
        edl.push_str(&format!("{},start={:.6},length={:.6}", edl_str(&p.path.to_string_lossy()), p.src.max(0.0), p.len));
        segments.push(Seg { edl_start: played, len: p.len, tl_start: p.tl });
        played += p.len;
    }

    let mut notes = Vec::new();
    let total_gap = segments.windows(2).map(|w| w[1].tl_start - (w[0].tl_start + w[0].len)).filter(|g| *g > 0.04).count();
    if total_gap > 0 {
        notes.push(format!("{total_gap} gaps or unplayable parts are skipped"));
    }
    if offline > 0 {
        notes.push(format!("{offline} clips have offline media"));
    }
    if stills > 0 {
        notes.push(format!("{stills} still images not shown"));
    }
    if speed > 0 {
        notes.push(format!("{speed} speed-changed clips not shown"));
    }
    if nested > 0 {
        notes.push(format!("{nested} nested sequences not shown"));
    }
    if generated > 0 {
        notes.push(format!("{generated} titles / generated clips not shown"));
    }
    Ok(PlayPlan { edl, segments, audio_only, notes })
}

// ------------------------------------------------------------------------------------------
// Tests
// ------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_basics() {
        let d = parse_xml(br#"<?xml version="1.0"?><R a="1 &amp; 2"><Node><X>skip</X></Node><A ObjectID="5"><B>hi &lt;there&gt;</B><C ObjectRef="5"/></A><D/></R>"#);
        let a = d.ids["5"];
        assert_eq!(d.name(a), "A");
        assert_eq!(d.text(d.child(a, "B").unwrap()), "hi <there>");
        assert_eq!(d.target(d.child(a, "C").unwrap()), Some(a));
        assert!(d.nodes.iter().all(|n| n.name != "X" && n.name != "Node"));
        assert!(d.nodes.iter().any(|n| n.name == "D"));
    }

    #[test]
    fn sample_from_env() {
        let Some(path) = std::env::var_os("PRPROJ_SAMPLE") else { return };
        let p = load(Path::new(&path)).unwrap();
        println!("format {:?}, {} sequences, {} media (truncated {})", p.format, p.sequences.len(), p.media.len(), p.truncated);
        for m in &p.media {
            println!("media {} -> {:?} relinked={} {:?}", m.name, m.found, m.relinked, m.kind);
        }
        for s in &p.sequences {
            println!("seq '{}' {}x{} @{:.3} dur {:.2}s V{} A{}", s.name, s.width, s.height, s.fps, s.duration, s.video.len(), s.audio.len());
            for t in s.video.iter().chain(s.audio.iter()) {
                for c in &t.clips {
                    println!("  {} '{}' {:.2}-{:.2} in {:.2} media {:?} nested {:?} speed {}", t.label, c.name, c.start, c.end, c.src_in, c.media, c.nested, c.speed);
                }
            }
            match play_plan(&p, s) {
                Ok(plan) => println!("  plan: {}\n  segs {:?}\n  notes {:?}", plan.edl, plan.segments, plan.notes),
                Err(e) => println!("  plan error: {e}"),
            }
        }
    }
}
