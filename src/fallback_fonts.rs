//! Fallback fonts for scripts egui's built-in fonts don't have (Sinhala, Tamil, Hindi, Arabic, Thai, Chinese, Korean...).
//!
//! Nothing is bundled: the fonts already installed on the computer are read from disk and appended to egui's font
//! families, so a character the main font lacks is drawn from the first fallback that has it.
//!
//! * `light()`: small fonts (a few MB in total), loaded before the first frame.
//! * `heavy()`: the big CJK fonts (10-30 MB each), loaded on a background thread so a preview still opens instantly.
//!
//! Limit: egui draws text without a shaping engine, so letters of Indic scripts (Sinhala, Tamil, Devanagari...) are
//! shown, but vowel signs that must move in front of a consonant and joined conjuncts are not rearranged.

use eframe::egui::{FontData, FontDefinitions, FontFamily};

/// (id, candidates): on Windows the candidates are file names in the Fonts folder, elsewhere file-name prefixes.
type Spec = (&'static str, &'static [&'static str]);

#[cfg(windows)]
const LIGHT: &[Spec] = &[
    ("nirmala", &["Nirmala.ttc", "Nirmala.ttf"]), // Sinhala, Tamil, Devanagari, Bengali, Telugu, Kannada, Malayalam ...
    ("segoeui", &["segoeui.ttf"]),                // Arabic, Hebrew, Greek, Cyrillic, Armenian, Georgian
    ("leelawadee", &["LeelawUI.ttf"]),            // Thai
    ("khmer", &["KhmerUI.ttf"]),
    ("lao", &["LaoUI.ttf"]),
    ("myanmar", &["mmrtext.ttf"]),
    ("tibetan", &["himalaya.ttf"]),
    ("ebrima", &["ebrima.ttf"]),                  // Ethiopic, N'Ko, Vai ...
    ("symbols", &["seguisym.ttf"]),
];
#[cfg(windows)]
const HEAVY: &[Spec] = &[
    ("cjk", &["msyh.ttc", "simsun.ttc", "msgothic.ttc"]), // Chinese, Japanese kana + kanji
    ("korean", &["malgun.ttf", "gulim.ttc"]),
];

#[cfg(not(windows))]
const LIGHT: &[Spec] = &[
    ("sinhala", &["notosanssinhala"]),
    ("devanagari", &["notosansdevanagari"]),
    ("tamil", &["notosanstamil"]),
    ("bengali", &["notosansbengali"]),
    ("telugu", &["notosanstelugu"]),
    ("kannada", &["notosanskannada"]),
    ("malayalam", &["notosansmalayalam"]),
    ("gujarati", &["notosansgujarati"]),
    ("gurmukhi", &["notosansgurmukhi"]),
    ("arabic", &["notosansarabic"]),
    ("hebrew", &["notosanshebrew"]),
    ("thai", &["notosansthai"]),
    ("khmer", &["notosanskhmer"]),
    ("lao", &["notosanslao"]),
    ("myanmar", &["notosansmyanmar"]),
    ("georgian", &["notosansgeorgian"]),
    ("armenian", &["notosansarmenian"]),
    ("symbols", &["notosanssymbols"]),
    ("noto", &["notosans-"]),
    ("dejavu", &["dejavusans"]),
];
#[cfg(not(windows))]
const HEAVY: &[Spec] = &[
    ("cjk", &["notosanscjk", "wqy-microhei", "wenquanyi", "droidsansfallback"]),
];

pub fn light() -> Vec<(String, FontData)> {
    load(LIGHT)
}

pub fn heavy() -> Vec<(String, FontData)> {
    load(HEAVY)
}

/// Append the fonts to the Proportional and Monospace families, after egui's own fonts (so they are only fallbacks).
pub fn add(fonts: &mut FontDefinitions, extra: &[(String, FontData)]) {
    for (name, data) in extra {
        fonts.font_data.insert(name.clone(), data.clone());
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            if let Some(list) = fonts.families.get_mut(&family) {
                if !list.contains(name) {
                    list.push(name.clone());
                }
            }
        }
    }
}

fn load(specs: &[Spec]) -> Vec<(String, FontData)> {
    let finder = Finder::new();
    let mut seen: Vec<std::path::PathBuf> = Vec::new();
    let mut out = Vec::new();
    for (id, candidates) in specs {
        let Some(path) = finder.find(candidates) else { continue };
        if seen.contains(&path) {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path) {
            // Leaked on purpose (loaded once per process): a `'static` slice makes every `FontData::clone()` and egui's own
            // parsing a pointer copy. With `from_owned` the 10-30 MB CJK fonts were copied 3-4 times (~100 MB).
            let bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
            out.push((format!("fallback-{id}"), FontData::from_static(bytes)));
            seen.push(path);
        }
    }
    out
}

#[cfg(windows)]
struct Finder(std::path::PathBuf);

#[cfg(windows)]
impl Finder {
    fn new() -> Self {
        let windir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_else(|| "C:\\Windows".into());
        Finder(windir.join("Fonts"))
    }

    fn find(&self, names: &[&str]) -> Option<std::path::PathBuf> {
        names.iter().map(|n| self.0.join(n)).find(|p| p.is_file())
    }
}

#[cfg(not(windows))]
struct Finder(Vec<(String, std::path::PathBuf)>); // (lower-case file name, path)

#[cfg(not(windows))]
impl Finder {
    fn new() -> Self {
        fn walk(dir: &std::path::Path, depth: u32, out: &mut Vec<(String, std::path::PathBuf)>) {
            let Ok(entries) = std::fs::read_dir(dir) else { return };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if depth < 6 {
                        walk(&path, depth + 1, out);
                    }
                } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    let lower = name.to_lowercase();
                    if lower.ends_with(".ttf") || lower.ends_with(".otf") || lower.ends_with(".ttc") {
                        out.push((lower, path));
                    }
                }
            }
        }
        let mut roots = vec![
            std::path::PathBuf::from("/usr/share/fonts"),
            std::path::PathBuf::from("/usr/local/share/fonts"),
        ];
        if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
            roots.push(home.join(".local/share/fonts"));
            roots.push(home.join(".fonts"));
        }
        let mut files = Vec::new();
        for root in roots {
            walk(&root, 0, &mut files);
        }
        Finder(files)
    }

    /// The regular weight whose file name starts with one of the prefixes (shortest name = no "-Bold", "UI" etc.).
    fn find(&self, prefixes: &[&str]) -> Option<std::path::PathBuf> {
        const SKIP: [&str; 8] = ["bold", "italic", "oblique", "light", "thin", "black", "condensed", "semi"];
        for prefix in prefixes {
            let best = self
                .0
                .iter()
                .filter(|(name, _)| name.starts_with(prefix) && !SKIP.iter().any(|s| name.contains(s)))
                .min_by_key(|(name, _)| name.len());
            if let Some((_, path)) = best {
                return Some(path.clone());
            }
        }
        None
    }
}
