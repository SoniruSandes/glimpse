//! Correct display of scripts that need text shaping: Sinhala, Hindi (Devanagari), Tamil, Bengali, Arabic, Hebrew, Thai,
//! Khmer, Myanmar ...
//!
//! egui draws one glyph per character and has no shaping engine, so vowel signs end up on the wrong side of their
//! consonant, conjuncts don't join and Arabic letters stay unjoined. `resvg` (already used for SVG files) *does* shape
//! text (rustybuzz, bidi, system fonts), so such paragraphs are laid out and drawn through it into a texture, once,
//! and the texture is cached. Text in other scripts keeps using egui's normal labels.
//!
//! The pictures are made on a background thread (the first one scans the system fonts, which takes a moment), so a
//! paragraph shows as ordinary text first and switches to the shaped picture a moment later.
//!
//! Limits: these paragraphs are pictures, so their text can't be selected or highlighted by Find; a single word wider
//! than the window (Thai or Khmer text written without spaces) is clipped instead of broken.

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, OnceLock},
};

use eframe::egui::{self, pos2, vec2, Color32, ColorImage, Rect, Response, Sense, TextureHandle, TextureOptions, Vec2};
use resvg::usvg;

/// A piece of text in one style. A `\n` in `text` is a line break.
#[derive(Clone)]
pub struct Run {
    pub text: String,
    pub size: f32,
    pub color: Color32,
    pub bold: bool,
    pub italic: bool,
    pub mono: bool,
    pub strike: bool,
}

/// Does this text contain a script that needs shaping?
pub fn needs_shaping(text: &str) -> bool {
    text.chars().any(is_complex)
}

fn is_complex(c: char) -> bool {
    matches!(c as u32,
        0x0590..=0x08FF      // Hebrew, Arabic, Syriac, Thaana, N'Ko, Arabic Extended
        | 0x0900..=0x0DFF    // Devanagari, Bengali, Gurmukhi, Gujarati, Odia, Tamil, Telugu, Kannada, Malayalam, Sinhala
        | 0x0E00..=0x0EFF    // Thai, Lao
        | 0x0F00..=0x109F    // Tibetan, Myanmar
        | 0x1780..=0x17FF    // Khmer
        | 0xFB1D..=0xFDFF    // Hebrew / Arabic presentation forms
        | 0xFE70..=0xFEFF)
}

fn is_rtl_char(c: char) -> bool {
    matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF)
}

/// One styled text, wrapped to the available width (or `max_width`), drawn with correct shaping.
pub fn label(ui: &mut egui::Ui, text: &str, size: f32, color: Color32, bold: bool, max_width: Option<f32>) -> Response {
    let run = Run { text: text.to_string(), size, color, bold, italic: false, mono: false, strike: false };
    paragraph(ui, &[run], 0.0, max_width)
}

/// A paragraph of styled runs, wrapped to the available width, drawn with correct shaping.
pub fn paragraph(ui: &mut egui::Ui, runs: &[Run], indent: f32, max_width: Option<f32>) -> Response {
    let ctx = ui.ctx().clone();
    let ppp = ctx.pixels_per_point();
    let room = max_width.map_or(ui.available_width(), |m| m.min(ui.available_width()));
    let width = (room - indent).max(48.0).floor();

    match cached(&ctx, runs, width, ppp) {
        Some((texture, size)) => {
            let (rect, response) = ui.allocate_exact_size(vec2(width + indent, size.y), Sense::hover());
            let at = Rect::from_min_size(rect.min + vec2(indent, 0.0), size);
            ui.painter().image(texture.id(), at, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            response
        }
        None => {
            // Could not shape (no font engine result): fall back to the ordinary label.
            let text: String = runs.iter().map(|r| r.text.as_str()).collect();
            let size = runs.first().map_or(14.5, |r| r.size);
            ui.label(egui::RichText::new(text).size(size))
        }
    }
}

// ---- rendered paragraphs: made on a worker thread, cached ----
//
// Scanning the system fonts and shaping can take seconds the first time. That must never block the window (it would not
// even open), so a paragraph is drawn with the ordinary label until the worker has its picture ready.

struct Entry {
    texture: TextureHandle,
    size: Vec2,
}

enum Slot {
    Pending,
    Failed,
    Ready(Entry),
}

#[derive(Default)]
struct State {
    slots: HashMap<u64, Slot>,
    /// Results from the worker, not yet turned into textures (that has to happen on the UI thread).
    finished: Vec<(u64, Option<(ColorImage, Vec2)>)>,
}

struct Job {
    key: u64,
    runs: Vec<Run>,
    width: f32,
    ppp: f32,
    ctx: egui::Context,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn worker() -> &'static Mutex<std::sync::mpsc::Sender<Job>> {
    static WORKER: OnceLock<Mutex<std::sync::mpsc::Sender<Job>>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        std::thread::spawn(move || {
            for job in rx {
                // A crash while shaping must only lose this paragraph's picture, never the window.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render(&job.runs, job.width, job.ppp)))
                    .ok()
                    .flatten();
                state().finished.push((job.key, result));
                job.ctx.request_repaint();
            }
        });
        Mutex::new(tx)
    })
}

/// The picture of this paragraph if it is ready; otherwise asks the worker for it and returns `None` (for now).
fn cached(ctx: &egui::Context, runs: &[Run], width: f32, ppp: f32) -> Option<(TextureHandle, Vec2)> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for r in runs {
        r.text.hash(&mut hasher);
        r.size.to_bits().hash(&mut hasher);
        r.color.to_array().hash(&mut hasher);
        (r.bold, r.italic, r.mono, r.strike).hash(&mut hasher);
    }
    (width as u32, (ppp * 100.0) as u32).hash(&mut hasher);
    let key = hasher.finish();

    let mut st = state();
    // Pictures the worker finished since the last call become textures now.
    for (k, result) in std::mem::take(&mut st.finished) {
        let slot = match result {
            Some((image, size)) => {
                let texture = ctx.load_texture(format!("shaped-{k:x}"), image, TextureOptions::LINEAR);
                Slot::Ready(Entry { texture, size })
            }
            None => Slot::Failed,
        };
        st.slots.insert(k, slot);
    }
    match st.slots.get(&key) {
        Some(Slot::Ready(entry)) => return Some((entry.texture.clone(), entry.size)),
        Some(Slot::Pending) | Some(Slot::Failed) => return None,
        None => {}
    }
    if st.slots.len() > 400 {
        st.slots.clear(); // window resized a lot, or a huge document: start over (frees the textures)
    }
    st.slots.insert(key, Slot::Pending);
    drop(st);
    let job = Job { key, runs: runs.to_vec(), width, ppp, ctx: ctx.clone() };
    if let Ok(tx) = worker().lock() {
        if tx.send(job).is_err() {
            state().slots.insert(key, Slot::Failed);
        }
    }
    None
}

// ---- fonts ----

fn fontdb() -> Arc<usvg::fontdb::Database> {
    static DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        #[cfg(windows)]
        {
            db.set_sans_serif_family("Segoe UI");
            db.set_monospace_family("Consolas");
        }
        #[cfg(not(windows))]
        {
            db.set_sans_serif_family("Noto Sans");
            db.set_monospace_family("DejaVu Sans Mono");
        }
        Arc::new(db)
    })
    .clone()
}

/// A glyph missing from the first family is taken from any installed font that has it.
#[cfg(windows)]
const SANS: &str = "Segoe UI, Nirmala UI, Microsoft YaHei, Malgun Gothic, Leelawadee UI, Segoe UI Symbol, sans-serif";
#[cfg(windows)]
const MONO: &str = "Consolas, Nirmala UI, Courier New, monospace";
#[cfg(not(windows))]
const SANS: &str = "Noto Sans, DejaVu Sans, sans-serif";
#[cfg(not(windows))]
const MONO: &str = "DejaVu Sans Mono, Noto Sans Mono, monospace";

fn family(mono: bool) -> &'static str {
    if mono {
        MONO
    } else {
        SANS
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn style_attrs(bold: bool, italic: bool) -> String {
    let mut s = String::new();
    if bold {
        s.push_str(r#" font-weight="bold""#);
    }
    if italic {
        s.push_str(r#" font-style="italic""#);
    }
    s
}

// ---- measuring words ----

/// (word, font size in tenths of a pixel, bold | italic << 1 | mono << 2)
type WordKey = (String, u32, u8);

static WIDTHS: OnceLock<Mutex<HashMap<WordKey, f32>>> = OnceLock::new();

fn flags(r: &Run) -> u8 {
    r.bold as u8 | (r.italic as u8) << 1 | (r.mono as u8) << 2
}

fn guess(key: &WordKey) -> f32 {
    key.0.chars().count() as f32 * (key.1 as f32 / 10.0) * 0.6
}

/// Widths of the words, shaped by the same engine that will draw them. Each new word is measured once, ever.
fn word_widths(keys: &[WordKey]) -> Vec<f32> {
    let mut map = WIDTHS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let mut missing: Vec<WordKey> = Vec::new();
    for key in keys {
        if !map.contains_key(key) && !missing.contains(key) {
            missing.push(key.clone());
        }
    }
    if !missing.is_empty() {
        let measured = measure(&missing);
        for (i, key) in missing.into_iter().enumerate() {
            let width = measured.get(&i).copied().unwrap_or_else(|| guess(&key));
            map.insert(key, width);
        }
    }
    keys.iter().map(|k| map.get(k).copied().unwrap_or_else(|| guess(k))).collect()
}

/// One SVG with a `<text>` per word; read back each one's width.
fn measure(words: &[WordKey]) -> HashMap<usize, f32> {
    let mut svg = String::from(r#"<svg xmlns="http://www.w3.org/2000/svg" width="4000" height="100000">"#);
    for (i, (word, tenths, fl)) in words.iter().enumerate() {
        let size = *tenths as f32 / 10.0;
        svg.push_str(&format!(
            r#"<text id="w{i}" x="10" y="{y}" font-size="{size}" font-family="{fam}"{style} xml:space="preserve">{text}</text>"#,
            y = 10.0 + size,
            fam = family(fl & 4 != 0),
            style = style_attrs(fl & 1 != 0, fl & 2 != 0),
            text = escape(word),
        ));
    }
    svg.push_str("</svg>");

    let mut out = HashMap::new();
    let mut options = usvg::Options::default();
    options.fontdb = fontdb();
    let Ok(tree) = usvg::Tree::from_str(&svg, &options) else { return out };
    fn collect(group: &usvg::Group, words: &[WordKey], out: &mut HashMap<usize, f32>) {
        for node in group.children() {
            match node {
                usvg::Node::Group(g) => collect(g, words, out),
                usvg::Node::Text(t) => {
                    if let Some(i) = t.id().strip_prefix('w').and_then(|n| n.parse::<usize>().ok()) {
                        let size = words.get(i).map_or(14.0, |w| w.1 as f32 / 10.0);
                        // Ink width plus a little for the side bearings.
                        out.insert(i, t.bounding_box().width() + size * 0.06);
                    }
                }
                _ => {}
            }
        }
    }
    collect(tree.root(), words, &mut out);
    out
}

// ---- layout and drawing ----

struct Tok {
    run: usize,
    word: String,
    /// A space came before this word (inside the run or between two runs).
    space: bool,
    brk: bool,
}

fn tokenize(runs: &[Run]) -> Vec<Tok> {
    fn push_word(toks: &mut Vec<Tok>, run: usize, word: &mut String, pending: &mut bool) {
        if !word.is_empty() {
            let space = *pending && !toks.is_empty();
            toks.push(Tok { run, word: std::mem::take(word), space, brk: false });
            *pending = false;
        }
    }
    let mut toks = Vec::new();
    let mut pending = false;
    for (index, run) in runs.iter().enumerate() {
        let mut word = String::new();
        for ch in run.text.chars() {
            if ch == '\n' {
                push_word(&mut toks, index, &mut word, &mut pending);
                toks.push(Tok { run: index, word: String::new(), space: false, brk: true });
                pending = false;
            } else if ch.is_whitespace() {
                push_word(&mut toks, index, &mut word, &mut pending);
                pending = true;
            } else {
                word.push(ch);
            }
        }
        push_word(&mut toks, index, &mut word, &mut pending);
    }
    toks
}

fn render(runs: &[Run], width: f32, ppp: f32) -> Option<(ColorImage, Vec2)> {
    let toks = tokenize(runs);
    if toks.is_empty() {
        return None;
    }
    let keys: Vec<WordKey> = toks
        .iter()
        .map(|t| {
            let r = &runs[t.run];
            (t.word.clone(), (r.size * 10.0).round() as u32, flags(r))
        })
        .collect();
    let widths = word_widths(&keys);

    // Greedy line breaking.
    let limit = width - 2.0;
    let mut lines: Vec<Vec<usize>> = vec![Vec::new()];
    let mut used = 0.0_f32;
    for (i, tok) in toks.iter().enumerate() {
        if tok.brk {
            lines.push(Vec::new());
            used = 0.0;
            continue;
        }
        let line = lines.last_mut()?;
        let gap = if line.is_empty() || !tok.space { 0.0 } else { runs[tok.run].size * 0.3 };
        if !line.is_empty() && used + gap + widths[i] > limit {
            lines.push(vec![i]);
            used = widths[i];
        } else {
            line.push(i);
            used += gap + widths[i];
        }
    }

    let rtl = toks.iter().flat_map(|t| t.word.chars()).find(|c| c.is_alphabetic()).map_or(false, is_rtl_char);

    let mut body = String::new();
    let mut top = 0.0_f32;
    for line in &lines {
        let max_size = line.iter().map(|&i| runs[toks[i].run].size).fold(0.0_f32, f32::max);
        let max_size = if max_size > 0.0 { max_size } else { runs.first().map_or(14.5, |r| r.size) };
        let line_height = max_size * 1.5;
        if !line.is_empty() {
            let baseline = top + line_height * 0.5 + max_size * 0.32;
            let (x, anchor) = if rtl { (width, "end") } else { (0.0, "start") };
            body.push_str(&format!(
                r#"<text x="{x}" y="{baseline}" text-anchor="{anchor}" font-family="{SANS}" xml:space="preserve">"#
            ));
            for (n, &i) in line.iter().enumerate() {
                let (tok, r) = (&toks[i], &runs[toks[i].run]);
                let lead = if n > 0 && tok.space { " " } else { "" };
                let [cr, cg, cb, ca] = r.color.to_array();
                body.push_str(&format!(
                    r##"<tspan font-size="{size}" fill="#{cr:02x}{cg:02x}{cb:02x}" fill-opacity="{alpha}" font-family="{fam}"{style}{strike}>{lead}{text}</tspan>"##,
                    size = r.size,
                    alpha = ca as f32 / 255.0,
                    fam = family(r.mono),
                    style = style_attrs(r.bold, r.italic),
                    strike = if r.strike { r#" text-decoration="line-through""# } else { "" },
                    text = escape(&tok.word),
                ));
            }
            body.push_str("</text>");
        }
        top += line_height;
    }
    let height = (top + 4.0).ceil();
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}">{body}</svg>"#
    );

    let mut options = usvg::Options::default();
    options.fontdb = fontdb();
    let tree = usvg::Tree::from_str(&svg, &options).ok()?;
    let (pw, ph) = ((width * ppp).ceil() as u32, (height * ppp).ceil() as u32);
    if pw == 0 || ph == 0 || (pw as u64) * (ph as u64) > 48_000_000 {
        return None;
    }
    let mut pixmap = resvg::tiny_skia::Pixmap::new(pw, ph)?;
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(ppp, ppp), &mut pixmap.as_mut());
    let image = ColorImage::from_rgba_premultiplied([pw as usize, ph as usize], pixmap.data());
    Some((image, vec2(width, height)))
}
