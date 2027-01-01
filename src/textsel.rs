//! Text selection for the plain text / code view, with the click shortcuts of a word processor:
//! drag, Shift+click, double-click (word), Ctrl+click (sentence), triple-click (paragraph), Ctrl+A, Ctrl+C.
//!
//! The view only draws the lines that are on screen, so the selection is kept here as positions in the file rather
//! than in the widgets: it survives scrolling and can cover the whole document.

use eframe::egui::{self, vec2, Color32, Galley, Key, Pos2, Rect};

/// (line, character in that line)
pub type Pos = (usize, usize);
/// A stretch of text, start before end.
type Span = (Pos, Pos);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unit {
    Char,
    Word,
    Sentence,
    Paragraph,
}

#[derive(Default)]
pub struct Selection {
    /// What the drag started on (empty for a plain click, a whole word after a double-click, ...).
    anchor: Option<Span>,
    /// What is selected now.
    span: Option<Span>,
    unit: Option<Unit>,
    pub dragging: bool,
    /// Time, place and number of the last press, to count double and triple clicks.
    last_press: Option<(f64, Pos2, u32)>,
}

/// A line as it was drawn. `galley` is `None` for a shaped line (Sinhala and the like, drawn as a picture): those
/// are selected whole.
pub struct DrawnLine {
    pub index: usize,
    pub rect: Rect,
    pub galley: Option<std::sync::Arc<Galley>>,
}

fn length(line: &str) -> usize {
    line.chars().count()
}

/// The word, or the run of spaces or of punctuation, around character `at`.
pub fn word_at(line: &str, at: usize) -> (usize, usize) {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let class = |c: char| {
        if c.is_whitespace() {
            0
        } else if c.is_ascii_punctuation() && c != '_' {
            1
        } else {
            2
        }
    };
    let at = at.min(chars.len() - 1);
    let kind = class(chars[at]);
    let start = chars[..at].iter().rposition(|&c| class(c) != kind).map_or(0, |i| i + 1);
    let end = chars[at..].iter().position(|&c| class(c) != kind).map_or(chars.len(), |i| at + i);
    (start, end)
}

/// The sentence around character `at`, within its line, with the spaces that follow it (as Word does).
pub fn sentence_at(line: &str, at: usize) -> (usize, usize) {
    let chars: Vec<char> = line.chars().collect();
    let mut start = 0;
    let mut i = 0;
    while i < chars.len() {
        let ends = matches!(chars[i], '.' | '!' | '?' | '…' | '。') && chars.get(i + 1).map_or(true, |c| c.is_whitespace());
        i += 1;
        if ends {
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            if at < i {
                return (start, i);
            }
            start = i;
        }
    }
    (start.min(chars.len()), chars.len())
}

impl Selection {
    fn expand(lines: &[String], at: Pos, unit: Unit) -> Span {
        let (line, col) = at;
        let text = &lines[line];
        let (a, b) = match unit {
            Unit::Char => (col, col),
            Unit::Word => word_at(text, col),
            Unit::Sentence => sentence_at(text, col),
            Unit::Paragraph => (0, length(text)),
        };
        ((line, a), (line, b))
    }

    pub fn press(&mut self, lines: &[String], at: Pos, unit: Unit, extend: bool) {
        match self.anchor {
            Some(anchor) if extend => {
                self.drag_to_from(lines, anchor, at);
            }
            _ => {
                self.unit = Some(unit);
                let span = Self::expand(lines, at, unit);
                self.anchor = Some(span);
                self.span = Some(span);
            }
        }
        self.dragging = true;
    }

    fn drag_to_from(&mut self, lines: &[String], anchor: Span, at: Pos) {
        let now = Self::expand(lines, at, self.unit.unwrap_or(Unit::Char));
        self.span = Some((anchor.0.min(now.0), anchor.1.max(now.1)));
    }

    pub fn drag_to(&mut self, lines: &[String], at: Pos) {
        if let Some(anchor) = self.anchor {
            self.drag_to_from(lines, anchor, at);
        }
    }

    pub fn select_all(&mut self, lines: &[String]) {
        let Some(last) = lines.len().checked_sub(1) else { return };
        let all = ((0, 0), (last, length(&lines[last])));
        self.anchor = Some(((0, 0), (0, 0)));
        self.span = Some(all);
        self.unit = Some(Unit::Char);
    }

    pub fn is_empty(&self) -> bool {
        self.span.map_or(true, |(a, b)| a == b)
    }

    pub fn text(&self, lines: &[String]) -> String {
        let Some(((l0, c0), (l1, c1))) = self.span else { return String::new() };
        let mut out = String::new();
        for i in l0..=l1.min(lines.len().saturating_sub(1)) {
            let from = if i == l0 { c0 } else { 0 };
            let to = if i == l1 { c1 } else { usize::MAX };
            out.extend(lines[i].chars().skip(from).take(to.saturating_sub(from)));
            if i != l1 {
                out.push('\n');
            }
        }
        out
    }

    /// Ctrl+A, Ctrl+C, Ctrl+Shift+Home / End. Not while a text box (Find) has the keyboard.
    pub fn keys(&mut self, ctx: &egui::Context, lines: &[String]) {
        if ctx.wants_keyboard_input() {
            return;
        }
        // The modifiers are read from each key press itself: on a slow frame Ctrl may already be up again by the
        // time the frame is handled.
        let (all, copy, to_start, to_end) = ctx.input(|i| {
            let pressed = |wanted: Key, shift: bool| {
                i.events.iter().any(|e| {
                    matches!(e, egui::Event::Key { key, pressed: true, modifiers, .. }
                        if *key == wanted && modifiers.command && (!shift || modifiers.shift))
                })
            };
            (
                pressed(Key::A, false),
                i.events.iter().any(|e| matches!(e, egui::Event::Copy)),
                pressed(Key::Home, true),
                pressed(Key::End, true),
            )
        });
        if all {
            self.select_all(lines);
        }
        if let (true, Some(last)) = (to_start || to_end, lines.len().checked_sub(1)) {
            let from = self.anchor.map_or((0, 0), |a| a.0);
            let target = if to_end { (last, length(&lines[last])) } else { (0, 0) };
            self.unit = Some(Unit::Char);
            self.anchor = Some((from, from));
            self.span = Some((from.min(target), from.max(target)));
        }
        if copy && !self.is_empty() {
            let text = self.text(lines);
            ctx.output_mut(|o| o.copied_text = text);
        }
    }

    /// Presses, drags and the right-click menu. `response` covers the visible text.
    pub fn pointer(&mut self, ctx: &egui::Context, response: &egui::Response, lines: &[String], drawn: &[DrawnLine]) {
        let (presses, down, time, pos, modifiers) = ctx.input(|i| {
            let mut presses = 0;
            let mut modifiers = i.modifiers;
            for e in &i.events {
                if let egui::Event::PointerButton { button: egui::PointerButton::Primary, pressed: true, modifiers: m, .. } = e {
                    presses += 1;
                    modifiers = *m; // Ctrl / Shift as they were at the click
                }
            }
            (presses, i.pointer.primary_down(), i.time, i.pointer.latest_pos(), modifiers)
        });
        if !down {
            self.dragging = false;
        }
        let at = pos.and_then(|p| position(response.rect, drawn, lines, p));
        if let (Some(pos), Some(at)) = (pos, at) {
            // A quick tap can press and release within one frame: the button is then no longer "down on" the text,
            // but the text was clicked.
            if presses > 0 && (response.is_pointer_button_down_on() || response.clicked() || response.double_clicked() || response.triple_clicked()) {
                for _ in 0..presses {
                    let clicks = match self.last_press {
                        Some((t, p, n)) if time - t < 0.45 && p.distance(pos) < 6.0 => n % 3 + 1,
                        _ => 1,
                    };
                    self.last_press = Some((time, pos, clicks));
                    let unit = match clicks {
                        2 => Unit::Word,
                        3 => Unit::Paragraph,
                        _ if modifiers.command => Unit::Sentence,
                        _ => Unit::Char,
                    };
                    self.press(lines, at, unit, modifiers.shift);
                }
                self.dragging = down;
                ctx.request_repaint();
            } else if self.dragging {
                let before = self.span;
                self.drag_to(lines, at);
                if before != self.span {
                    ctx.request_repaint();
                }
            }
        }
        response.context_menu(|ui| {
            if ui.add_enabled(!self.is_empty(), egui::Button::new("Copy").shortcut_text("Ctrl+C")).clicked() {
                let text = self.text(lines);
                ui.ctx().output_mut(|o| o.copied_text = text);
                ui.close_menu();
            }
            if ui.add(egui::Button::new("Select all").shortcut_text("Ctrl+A")).clicked() {
                self.select_all(lines);
                ui.close_menu();
            }
        });
    }

    /// The highlight behind one line.
    pub fn paint(&self, ui: &egui::Ui, line: &DrawnLine, text: &str) {
        let Some((from, to)) = self.span.filter(|(a, b)| a != b) else { return };
        let i = line.index;
        if i < from.0 || i > to.0 {
            return;
        }
        let first = if i == from.0 { from.1 } else { 0 };
        let last = if i == to.0 { to.1 } else { usize::MAX };
        // The selection goes on to the next line: show it with a little extra at the end.
        let goes_on = i < to.0;
        let color: Color32 = ui.visuals().selection.bg_fill.gamma_multiply(0.75);
        let Some(galley) = &line.galley else {
            // Drawn after the picture, so it is kept see-through.
            if first < length(text) || goes_on {
                ui.painter().rect_filled(line.rect, 2.0, color.gamma_multiply(0.5));
            }
            return;
        };
        let mut offset = 0;
        for (n, row) in galley.rows.iter().enumerate() {
            let count = row.char_count_excluding_newline();
            let a = first.saturating_sub(offset).min(count);
            let b = last.saturating_sub(offset).min(count);
            let tail = if goes_on && n + 1 == galley.rows.len() { 7.0 } else { 0.0 };
            if b > a || tail > 0.0 {
                let left = row.x_offset(a);
                let right = row.x_offset(b) + tail;
                let rect = Rect::from_min_max(
                    line.rect.min + vec2(left, row.rect.top()),
                    line.rect.min + vec2(right, row.rect.bottom()),
                );
                ui.painter().rect_filled(rect, 0.0, color);
            }
            offset += count;
        }
    }
}

/// The place in the text under `pointer`. Above or below the visible text means its first or last visible line.
fn position(view: Rect, drawn: &[DrawnLine], lines: &[String], pointer: Pos2) -> Option<Pos> {
    let inside: Pos2 = egui::pos2(pointer.x, pointer.y.clamp(view.top() + 1.0, view.bottom() - 1.0));
    let line = drawn.iter().find(|d| inside.y < d.rect.bottom()).or_else(|| drawn.last())?;
    let text = lines.get(line.index)?;
    let col = match &line.galley {
        _ if inside.y > line.rect.bottom() => length(text),
        Some(galley) => galley.cursor_from_pos(inside - line.rect.min).ccursor.index,
        // A shaped line: its left half means its start, the right half its end.
        None if inside.x > line.rect.center().x => length(text),
        None => 0,
    };
    Some((line.index, col.min(length(text))))
}

/// How far to scroll this frame while a selection is dragged to (or past) an edge of the view.
pub fn autoscroll(view: Rect, pointer: Pos2, dt: f32) -> egui::Vec2 {
    const ZONE: f32 = 28.0;
    let speed = |past: f32| (past * 14.0).min(2400.0);
    let axis = |p: f32, lo: f32, hi: f32| {
        if p > hi - ZONE {
            -speed(p - (hi - ZONE)) * dt
        } else if p < lo + ZONE {
            speed(lo + ZONE - p) * dt
        } else {
            0.0
        }
    };
    // Sideways only past the edge itself, so that selecting near the ends of lines doesn't drift.
    let x = if pointer.x > view.right() || pointer.x < view.left() { axis(pointer.x, view.left(), view.right()) } else { 0.0 };
    vec2(x, axis(pointer.y, view.top(), view.bottom()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines() -> Vec<String> {
        ["Hello there. How are you? Fine", "", "last line"].iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn words_sentences_paragraphs_and_all() {
        let l = lines();
        let mut s = Selection::default();
        s.press(&l, (0, 2), Unit::Word, false);
        assert_eq!(s.text(&l), "Hello");
        s.press(&l, (0, 15), Unit::Sentence, false);
        assert_eq!(s.text(&l), "How are you? ");
        s.press(&l, (0, 15), Unit::Paragraph, false);
        assert_eq!(s.text(&l), l[0]);
        s.select_all(&l);
        assert_eq!(s.text(&l), l.join("\n"));
    }

    #[test]
    fn dragging_and_shift_click_go_both_ways() {
        let l = lines();
        let mut s = Selection::default();
        s.press(&l, (2, 4), Unit::Char, false);
        s.drag_to(&l, (0, 26));
        assert_eq!(s.text(&l), "Fine\n\nlast");
        // A double-click drag grows by whole words.
        s.press(&l, (0, 7), Unit::Word, false);
        s.drag_to(&l, (0, 1));
        assert_eq!(s.text(&l), "Hello there");
        s.press(&l, (0, 0), Unit::Char, false);
        s.press(&l, (0, 5), Unit::Char, true);
        assert_eq!(s.text(&l), "Hello");
    }

    #[test]
    fn scrolls_only_near_the_edges() {
        let view = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(400.0, 300.0));
        assert_eq!(autoscroll(view, egui::pos2(200.0, 150.0), 0.1), egui::Vec2::ZERO);
        assert!(autoscroll(view, egui::pos2(200.0, 290.0), 0.1).y < 0.0);
        assert!(autoscroll(view, egui::pos2(200.0, 5.0), 0.1).y > 0.0);
    }
}
