//! Font preview (.ttf, .otf, .ttc): the font is drawn in a type specimen, and you can type your own sentence.
//!
//! The name table is read by a tiny built-in sfnt parser; `ab_glyph` (already used by egui) validates the file and
//! tells which characters the font really has.

use ab_glyph::Font as _;
use eframe::egui::{self, Color32, FontId, RichText};

use crate::content::{chip, Chip};
use crate::{icons, theme};

pub const EXTS: &[&str] = &["ttf", "otf", "ttc"];

const LABEL: Color32 = Color32::from_gray(150);
const VALUE: Color32 = Color32::from_gray(228);
const DEFAULT_TEXT: &str = "The quick brown fox jumps over the lazy dog";
const MAX_FONT_BYTES: u64 = 96 * 1024 * 1024;

pub struct FontInfo {
    pub family: String,
    pub style: String,
    pub full_name: String,
    pub version: String,
    pub designer: String,
    pub copyright: String,
    pub glyphs: usize,
    pub format: &'static str,
    /// The file, kept for the whole life of this (short-lived) preview process so egui can use it without copies.
    pub bytes: &'static [u8],
}

// ---------------------------------------------------------------------------------------------
// sfnt name table
// ---------------------------------------------------------------------------------------------

fn be16(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_be_bytes(d.get(o..o + 2)?.try_into().ok()?))
}

fn be32(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(o..o + 4)?.try_into().ok()?))
}

/// Offset of the first font (a .ttc collection starts with a list of them).
fn font_offset(d: &[u8]) -> Option<usize> {
    if d.get(0..4)? == b"ttcf" {
        Some(be32(d, 12)? as usize)
    } else {
        Some(0)
    }
}

fn table<'a>(d: &'a [u8], font: usize, tag: &[u8; 4]) -> Option<&'a [u8]> {
    let n = be16(d, font + 4)? as usize;
    for i in 0..n.min(256) {
        let r = font + 12 + i * 16;
        if d.get(r..r + 4)? == tag {
            let off = be32(d, r + 8)? as usize;
            let len = be32(d, r + 12)? as usize;
            return d.get(off..off.checked_add(len)?);
        }
    }
    None
}

/// The best string for a name id: Windows / English first, then any Unicode or Windows name, then Mac Roman.
fn name_string(d: &[u8], font: usize, name_id: u16) -> Option<String> {
    let t = table(d, font, b"name")?;
    let count = be16(t, 2)? as usize;
    let str_off = be16(t, 4)? as usize;
    let mut best: Option<(u8, String)> = None;
    for i in 0..count.min(2048) {
        let r = 6 + i * 12;
        let (pid, lid, nid) = (be16(t, r)?, be16(t, r + 4)?, be16(t, r + 6)?);
        if nid != name_id {
            continue;
        }
        let (len, off) = (be16(t, r + 8)? as usize, be16(t, r + 10)? as usize);
        let Some(raw) = t.get(str_off + off..str_off + off + len) else { continue };
        let (score, text) = match pid {
            3 | 0 => {
                let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                (if pid == 3 && lid == 0x409 { 3 } else if pid == 3 { 2 } else { 1 }, String::from_utf16_lossy(&units))
            }
            1 => (0, raw.iter().map(|&b| b as char).collect::<String>()),
            _ => continue,
        };
        let text = text.trim().to_string();
        if !text.is_empty() && best.as_ref().map_or(true, |(s, _)| score > *s) {
            best = Some((score, text));
        }
    }
    best.map(|(_, s)| s)
}

impl FontInfo {
    pub fn open(path: &std::path::Path) -> Result<FontInfo, String> {
        let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
        if len > MAX_FONT_BYTES {
            return Err("This font file is too large to preview".into());
        }
        let data = std::fs::read(path).map_err(|e| e.to_string())?;
        let collection = data.starts_with(b"ttcf");
        let font = font_offset(&data).ok_or("Not a font file")?;
        let tag = data.get(font..font + 4).ok_or("Not a font file")?;
        let format = match tag {
            b"OTTO" => "OpenType (CFF)",
            [0, 1, 0, 0] | b"true" => "TrueType",
            _ => return Err("Not a TrueType / OpenType font".into()),
        };
        // egui panics on a font it cannot read, so the file is checked here first.
        let glyphs = {
            let parsed = ab_glyph::FontRef::try_from_slice(&data).map_err(|_| "This font file is damaged or unsupported".to_string())?;
            parsed.glyph_count()
        };
        let get = |id| name_string(&data, font, id).unwrap_or_default();
        let family = {
            let f = get(1);
            if f.is_empty() { path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default() } else { f }
        };
        let info = FontInfo {
            style: get(2),
            full_name: get(4),
            version: get(5),
            designer: get(9),
            copyright: get(0),
            family,
            glyphs,
            format: if collection { "Font collection" } else { format },
            bytes: Box::leak(data.into_boxed_slice()),
        };
        Ok(info)
    }
}

// ---------------------------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------------------------

pub struct FontView {
    info: FontInfo,
    text: String,
    size: f32,
    missing: usize,
    requested: bool,
}

impl FontView {
    pub fn new(info: FontInfo) -> Self {
        Self { info, text: DEFAULT_TEXT.to_string(), size: 48.0, missing: 0, requested: false }
    }

    pub fn chips(&self) -> Vec<Chip> {
        vec![
            chip(icons::FILE_TXT, self.info.format),
            chip(icons::FILES, format!("{} glyphs", self.info.glyphs)),
        ]
    }

    fn count_missing(&self) -> usize {
        let Ok(font) = ab_glyph::FontRef::try_from_slice(self.info.bytes) else { return 0 };
        self.text.chars().filter(|c| !c.is_whitespace() && !c.is_control() && font.glyph_id(*c).0 == 0).count()
    }

    fn kv(ui: &mut egui::Ui, key: &str, value: &str) {
        if value.is_empty() {
            return;
        }
        ui.horizontal_top(|ui| {
            ui.add_sized([100.0, 18.0], egui::Label::new(RichText::new(key).size(12.5).color(LABEL)));
            let room = (ui.available_width() - 6.0).max(80.0);
            ui.scope(|ui| {
                ui.set_max_width(room);
                ui.add(egui::Label::new(RichText::new(value).size(13.0).color(VALUE)).wrap());
            });
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let family = theme::preview_family();
        if !self.requested {
            self.requested = true;
            theme::set_preview_font(&ctx, self.info.bytes);
        }
        // egui applies new fonts at the start of the next frame: drawing with the family before that would panic.
        let ready = ctx.fonts(|f| f.families().contains(&family));
        if !ready {
            ctx.request_repaint();
        }

        egui::ScrollArea::vertical().id_salt("font_scroll").auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            let title = if self.info.full_name.is_empty() { &self.info.family } else { &self.info.full_name };
            let title = RichText::new(title).size(20.0).strong().color(Color32::WHITE);
            // Size and reset sit at the right end of the title's line; under it when the pane is narrow.
            let mut reset = false;
            let size = &mut self.size;
            // Laid out from the right: reset, the number, the slider, its name.
            let mut controls = |ui: &mut egui::Ui| {
                ui.set_height(28.0); // so the first button is centred like the rest
                let icon = egui::Button::new(theme::icon_text(icons::ARROW_COUNTER_CLOCKWISE, 16.0)).min_size(egui::vec2(28.0, 22.0));
                reset = ui.add_sized([28.0, 22.0], icon).on_hover_text("Reset the text and size").clicked();
                // A fixed width, so the slider doesn't move while it is dragged.
                ui.add_sized([60.0, 22.0], egui::DragValue::new(size).range(12.0..=200.0).fixed_decimals(0).suffix(" px"));
                ui.add(egui::Slider::new(size, 12.0..=200.0).integer().show_value(false));
                ui.label(RichText::new("Size").size(12.5).color(LABEL));
            };
            let right = egui::Layout::right_to_left(egui::Align::Center);
            let width = ui.available_width() - 8.0; // clear of the scroll bar
            if width >= 440.0 {
                ui.allocate_ui_with_layout(egui::vec2(width, 28.0), right, |ui| {
                    controls(ui);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(title).truncate());
                    });
                });
            } else {
                ui.label(title);
                ui.allocate_ui_with_layout(egui::vec2(width, 28.0), right.with_main_align(egui::Align::Min), |ui| {
                    ui.with_layout(right, |ui| controls(ui));
                });
            }
            if reset {
                self.text = DEFAULT_TEXT.to_string();
                self.size = 48.0;
                self.missing = 0;
            }
            let sub = [self.info.style.as_str(), self.info.format].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join("  ·  ");
            ui.label(RichText::new(sub).size(12.5).color(LABEL));
            ui.add_space(6.0);

            // Your own text.
            ui.label(RichText::new("Type your own text to try this font").size(12.5).color(LABEL));
            let edit = ui.add(
                egui::TextEdit::multiline(&mut self.text)
                    .hint_text("Type a sentence or phrase...")
                    .desired_rows(2)
                    .desired_width(ui.available_width()),
            );
            if edit.changed() {
                self.missing = self.count_missing();
                if theme::needs_cjk(&self.text) {
                    theme::ensure_heavy_fonts(); // so the box you type in can show these characters too
                }
            }
            if self.missing > 0 {
                ui.label(
                    RichText::new(format!(
                        "{} character{} not in this font (shown as an empty box).",
                        self.missing,
                        if self.missing == 1 { " is" } else { "s are" }
                    ))
                    .size(12.5)
                    .color(Color32::from_rgb(230, 170, 70)),
                );
            }
            ui.add_space(4.0);
            ui.separator();

            if !ready {
                ui.label(RichText::new("Loading font...").color(LABEL));
                return;
            }
            let draw = |ui: &mut egui::Ui, text: &str, size: f32| {
                ui.add(egui::Label::new(RichText::new(text).font(FontId::new(size, family.clone())).color(Color32::WHITE)).wrap());
            };

            // The custom text at the chosen size.
            let shown = if self.text.trim().is_empty() { "(type something above)" } else { self.text.as_str() };
            if self.text.trim().is_empty() {
                ui.label(RichText::new(shown).size(15.0).color(LABEL));
            } else {
                draw(ui, shown, self.size);
            }
            ui.add_space(4.0);
            ui.separator();

            // Specimen.
            let sample: String = if self.text.trim().is_empty() { DEFAULT_TEXT.to_string() } else { self.text.replace('\n', " ") };
            for size in [12.0, 16.0, 24.0, 36.0] {
                ui.label(RichText::new(format!("{size:.0} px")).size(11.5).color(LABEL));
                draw(ui, &sample, size);
            }
            ui.add_space(6.0);
            ui.label(RichText::new("Characters").size(11.5).color(LABEL));
            draw(ui, "ABCDEFGHIJKLMNOPQRSTUVWXYZ", 28.0);
            draw(ui, "abcdefghijklmnopqrstuvwxyz", 28.0);
            draw(ui, "0123456789  !@#$%&*()?+-=/", 28.0);

            ui.add_space(8.0);
            ui.separator();
            Self::kv(ui, "Family", &self.info.family);
            Self::kv(ui, "Style", &self.info.style);
            Self::kv(ui, "Full name", &self.info.full_name);
            Self::kv(ui, "Version", &self.info.version);
            Self::kv(ui, "Designer", &self.info.designer);
            Self::kv(ui, "Glyphs", &self.info.glyphs.to_string());
            Self::kv(ui, "Copyright", &self.info.copyright);
        });
    }
}
