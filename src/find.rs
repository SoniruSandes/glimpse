//! Find in the previewed text (Ctrl+F) - for documents only: code / text files, Markdown, PDF, Word, Excel, PowerPoint.
//! Never for pictures, audio, video or 3D.
//!
//! This is a previewer, so there is no replace. The shortcut is not advertised anywhere in the window: pressing
//! Ctrl+F opens a small box in the top right corner (like VS Code's), Esc closes it.
//!
//! The box (`FindBar`) is shared. Each view keeps its own list of matches and tells the bar how many it found.

use eframe::egui::{
    self,
    text::{LayoutJob, LayoutSection},
    Align2, Color32, FontId, Id, Key, Margin, Rect, RichText, Rounding, TextFormat,
};

use crate::{icons, theme};

/// More matches than this are counted as "N+" (keeps a one-letter search in a huge file responsive).
pub const MAX_HITS: usize = 20_000;

/// Every match, and the current one (a warmer colour).
pub const HIT_BG: Color32 = Color32::from_rgba_premultiplied(120, 94, 0, 120);
pub const CURRENT_BG: Color32 = Color32::from_rgba_premultiplied(190, 100, 20, 235);

pub struct FindBar {
    pub open: bool,
    pub query: String,
    pub case: bool,
    allow_case: bool,
    want_focus: bool,
    changed: bool,
    step: i32,
    /// Filled in by the view after it searched.
    pub count: usize,
    pub current: usize,
    pub capped: bool,
    /// The search is still running (PDF).
    pub busy: bool,
}

impl Default for FindBar {
    fn default() -> Self {
        Self::new()
    }
}

impl FindBar {
    pub fn new() -> Self {
        Self {
            open: false,
            query: String::new(),
            case: false,
            allow_case: true,
            want_focus: false,
            changed: false,
            step: 0,
            count: 0,
            current: 0,
            capped: false,
            busy: false,
        }
    }

    /// A bar without the "match case" switch (for views that only keep lower-case text).
    pub fn without_case() -> Self {
        Self { allow_case: false, ..Self::new() }
    }

    /// The box is open and has something to look for.
    pub fn active(&self) -> bool {
        self.open && !self.query.is_empty()
    }

    /// The query or "match case" changed since the last call: the view must search again.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// +1 = next match, -1 = previous, 0 = nothing was asked.
    pub fn take_step(&mut self) -> i32 {
        std::mem::take(&mut self.step)
    }

    pub fn close(&mut self) {
        self.open = false;
        self.count = 0;
        self.current = 0;
        self.busy = false;
    }

    /// Move `current` by `step` among `count` matches (wraps around).
    pub fn advance(&mut self, step: i32) {
        if self.count == 0 || step == 0 {
            return;
        }
        let n = self.count as i64;
        self.current = ((self.current as i64 + step as i64).rem_euclid(n)) as usize;
    }

    /// Keys, and the box itself. Call once per frame from the view's `ui`; `anchor` is the view's rectangle.
    pub fn ui(&mut self, ctx: &egui::Context, anchor: Rect, id: Id) {
        let (ctrl_f, f3, shift, escape) = ctx.input(|i| {
            (
                i.modifiers.command && i.key_pressed(Key::F),
                i.key_pressed(Key::F3),
                i.modifiers.shift,
                i.key_pressed(Key::Escape),
            )
        });
        if ctrl_f {
            if !self.open {
                self.open = true;
                self.changed = !self.query.is_empty(); // bring the old search back
            }
            self.want_focus = true;
        }
        if !self.open {
            return;
        }
        if escape {
            self.close();
            return;
        }
        if f3 {
            self.step = if shift { -1 } else { 1 };
        }

        let edit_id = id.with("find_edit");
        let pos = anchor.right_top() + egui::vec2(-22.0, 8.0);
        egui::Area::new(id.with("find_area"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .pivot(Align2::RIGHT_TOP)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(8.0, 5.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let edit = ui.add(
                                egui::TextEdit::singleline(&mut self.query)
                                    .id(edit_id)
                                    .hint_text("Find")
                                    .desired_width(170.0),
                            );
                            if self.want_focus {
                                edit.request_focus();
                                self.want_focus = false;
                            }
                            if edit.changed() {
                                self.changed = true;
                                self.current = 0;
                            }
                            if edit.lost_focus() && ctx.input(|i| i.key_pressed(Key::Enter)) {
                                self.step = if shift { -1 } else { 1 };
                                edit.request_focus();
                            }
                            if self.allow_case {
                                let aa = ui.add(egui::SelectableLabel::new(self.case, "Aa"));
                                if aa.on_hover_text("Match case").clicked() {
                                    self.case = !self.case;
                                    self.changed = true;
                                    self.current = 0;
                                }
                            }
                            let (text, bad) = if self.query.is_empty() {
                                (String::new(), false)
                            } else if self.count == 0 {
                                if self.busy {
                                    ("…".to_string(), false)
                                } else {
                                    ("No results".to_string(), true)
                                }
                            } else if self.capped {
                                (format!("{} of {}+", self.current + 1, self.count), false)
                            } else {
                                (format!("{} of {}", self.current + 1, self.count), false)
                            };
                            let color = if bad { Color32::from_rgb(240, 130, 120) } else { ui.visuals().weak_text_color() };
                            ui.add_sized([62.0, 18.0], egui::Label::new(RichText::new(text).size(12.0).color(color)));
                            let has = self.count > 0;
                            if theme::icon_button(ui, icons::CARET_UP, "Previous match", false, has).clicked() {
                                self.step = -1;
                            }
                            if theme::icon_button(ui, icons::CARET_DOWN, "Next match", false, has).clicked() {
                                self.step = 1;
                            }
                            if theme::icon_button(ui, icons::X, "Close", false, true).clicked() {
                                self.close();
                            }
                        });
                    });
            });
    }
}

// ---------------------------------------------------------------------------------------
// Searching
// ---------------------------------------------------------------------------------------

/// What to look for, prepared once per search.
pub struct Needle {
    chars: Vec<char>,
    case: bool,
}

fn fold(c: char, case: bool) -> char {
    if case {
        c
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

impl Needle {
    pub fn new(query: &str, case: bool) -> Option<Self> {
        if query.is_empty() {
            return None;
        }
        Some(Self { chars: query.chars().map(|c| fold(c, case)).collect(), case })
    }
}

/// Append the byte ranges of every (non-overlapping) match of `needle` in `hay`.
pub fn find_in(hay: &str, needle: &Needle, out: &mut Vec<(usize, usize)>) {
    let m = needle.chars.len();
    if m == 0 || hay.len() < m {
        return;
    }
    let folded: Vec<(usize, char)> = hay.char_indices().map(|(i, c)| (i, fold(c, needle.case))).collect();
    if folded.len() < m {
        return;
    }
    let first = needle.chars[0];
    let mut i = 0;
    while i + m <= folded.len() {
        if folded[i].1 == first && (1..m).all(|k| folded[i + k].1 == needle.chars[k]) {
            let end = if i + m < folded.len() { folded[i + m].0 } else { hay.len() };
            out.push((folded[i].0, end));
            i += m;
        } else {
            i += 1;
        }
    }
}

// ---------------------------------------------------------------------------------------
// Drawing matches inside text
// ---------------------------------------------------------------------------------------

/// Give the byte ranges in `hits` (sorted, not overlapping) a background. `current` is the index in `hits` of the
/// match that is "the" current one.
pub fn mark_job(mut job: LayoutJob, hits: &[(usize, usize)], current: Option<usize>) -> LayoutJob {
    if hits.is_empty() {
        return job;
    }
    let old = std::mem::take(&mut job.sections);
    for section in old {
        let (start, end) = (section.byte_range.start, section.byte_range.end);
        let mut lead = section.leading_space;
        let mut pos = start;
        let mut push = |range: std::ops::Range<usize>, background: Option<Color32>, sections: &mut Vec<LayoutSection>| {
            if range.start >= range.end {
                return;
            }
            let mut format: TextFormat = section.format.clone();
            if let Some(bg) = background {
                format.background = bg;
            }
            sections.push(LayoutSection { leading_space: std::mem::take(&mut lead), byte_range: range, format });
        };
        for (k, &(hit_start, hit_end)) in hits.iter().enumerate() {
            if hit_end <= pos || hit_start >= end {
                continue;
            }
            let a = hit_start.max(pos);
            let b = hit_end.min(end);
            push(pos..a, None, &mut job.sections);
            push(a..b, Some(if current == Some(k) { CURRENT_BG } else { HIT_BG }), &mut job.sections);
            pos = b;
        }
        push(pos..end, None, &mut job.sections);
    }
    job
}

/// A label whose matches are highlighted. `hits` are byte ranges in `text`.
pub fn label(
    ui: &mut egui::Ui,
    text: &str,
    font: FontId,
    color: Color32,
    hits: &[(usize, usize)],
    current: Option<usize>,
) -> egui::Response {
    let mut job = LayoutJob::single_section(text.to_owned(), TextFormat { font_id: font, color, ..Default::default() });
    job.wrap.max_width = ui.available_width();
    ui.add(egui::Label::new(mark_job(job, hits, current)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges(hay: &str, q: &str, case: bool) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        find_in(hay, &Needle::new(q, case).unwrap(), &mut out);
        out
    }

    #[test]
    fn finds_ignoring_case_by_default() {
        assert_eq!(ranges("Hello hello", "hello", false), vec![(0, 5), (6, 11)]);
        assert_eq!(ranges("Hello hello", "hello", true), vec![(6, 11)]);
        assert!(ranges("abc", "x", false).is_empty());
    }

    #[test]
    fn byte_ranges_stay_on_char_boundaries() {
        let hay = "héé é";
        for (s, e) in ranges(hay, "é", false) {
            assert_eq!(&hay[s..e], "é");
        }
        assert_eq!(ranges(hay, "é", false).len(), 3);
    }

    #[test]
    fn marking_splits_sections() {
        let job = LayoutJob::single_section("abcdef".into(), TextFormat::default());
        let marked = mark_job(job, &[(1, 3)], Some(0));
        let parts: Vec<_> = marked.sections.iter().map(|s| (s.byte_range.start, s.byte_range.end)).collect();
        assert_eq!(parts, vec![(0, 1), (1, 3), (3, 6)]);
        assert_eq!(marked.sections[1].format.background, CURRENT_BG);
        assert_eq!(marked.sections[0].format.background, Color32::TRANSPARENT);
    }

    #[test]
    fn stepping_wraps() {
        let mut bar = FindBar::new();
        bar.count = 3;
        bar.advance(-1);
        assert_eq!(bar.current, 2);
        bar.advance(1);
        assert_eq!(bar.current, 0);
    }
}
