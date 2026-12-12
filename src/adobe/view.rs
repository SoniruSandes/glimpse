//! The two views of the Adobe support:
//!   * `SideView`    - any preview (picture / PDF) with a side panel of what is inside the document (key `L` toggles)
//!   * `PrprojView`  - a Premiere project: sequences, a timeline drawn from the real clips, and **Play sequence**

use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Rect, RichText, Sense, Stroke};

use std::sync::{
    mpsc::{self, Receiver},
    Arc,
};

use super::{
    export::{Doc, ExportDialog, Outcome},
    layers::{Flat, Stack},
    prproj::{self, MediaKind, PlayPlan, Project, Sequence},
    Side, SideRow,
};
use crate::{
    content::{Chip, Content, Loaded},
    icons,
    media::MediaView,
    theme,
};

const LABEL: Color32 = Color32::from_gray(150);
const VALUE: Color32 = Color32::from_gray(228);
const ROW: f32 = 24.0;

// ------------------------------------------------------------------------------------------
// Side panel
// ------------------------------------------------------------------------------------------

pub struct SideView {
    inner: Box<Content>,
    side: Side,
    /// The Inspector (the side panel) is shown. Hidden until the user asks for it.
    open: bool,
    /// Layer visibility with groups taken into account (index = layer).
    eff: Vec<bool>,
    ctl: Option<LayerCtl>,
    /// Selected layers (Ctrl+click adds / removes, Shift+click selects a range).
    sel: Vec<usize>,
    anchor: Option<usize>,
    export: Option<ExportDialog>,
    /// A short message at the bottom (export finished / failed): text, is error, when.
    toast: Option<(String, bool, std::time::Instant)>,
}

/// What the layer context menu / shortcuts ask for.
#[derive(Clone, Copy)]
enum Act {
    Quick(Option<usize>),
    ExportAs(Option<usize>),
}

/// Switching Photoshop layers on / off: decode the layers once in the background, then re-composite on every change.
struct LayerCtl {
    path: std::path::PathBuf,
    vis: Vec<bool>,
    orig: Vec<bool>,
    original: Option<egui::TextureHandle>,
    captured: bool,
    stack: Option<Arc<Stack>>,
    building: Option<Receiver<Result<Arc<Stack>, String>>>,
    rendering: Option<(Vec<bool>, Receiver<Flat>)>,
    dirty: bool,
    error: Option<String>,
}

/// Visibility of every layer, where a hidden group hides everything inside it.
fn effective(rows: &[SideRow], vis: &[bool]) -> Vec<bool> {
    let mut out = vis.to_vec();
    let mut hidden_at: Option<u16> = None;
    for row in rows {
        if let SideRow::Layer { idx, depth, .. } = row {
            if let Some(d) = hidden_at {
                if *depth <= d {
                    hidden_at = None;
                }
            }
            let own = vis.get(*idx).copied().unwrap_or(true);
            if let Some(slot) = out.get_mut(*idx) {
                *slot = own && hidden_at.is_none();
            }
            if !own && hidden_at.is_none() {
                hidden_at = Some(*depth);
            }
        }
    }
    out
}

impl SideView {
    pub fn new(inner: Content, side: Side) -> Self {
        let vis: Vec<bool> = side.psd.as_ref().map(|(_, v)| v.clone()).unwrap_or_default();
        let ctl = side.psd.as_ref().map(|(path, v)| LayerCtl {
            path: path.clone(),
            vis: v.clone(),
            orig: v.clone(),
            original: None,
            captured: false,
            stack: None,
            building: None,
            rendering: None,
            dirty: false,
            error: None,
        });
        let eff = effective(&side.rows, &vis);
        let open = side.open;
        Self { inner: Box::new(inner), side, open, eff, ctl, sel: Vec::new(), anchor: None, export: None, toast: None }
    }

    pub fn inner(&self) -> &Content {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut Content {
        &mut self.inner
    }

    pub fn chips(&self) -> Vec<Chip> {
        let mut chips = self.inner.chips();
        for (icon, text) in &self.side.chips {
            chips.push(Chip { icon: *icon, text: text.clone() });
        }
        chips
    }

    pub fn find_open(&self) -> bool {
        self.inner.find_open()
    }

    pub fn must_drop_on_change(&self) -> bool {
        self.inner.must_drop_on_change()
    }

    pub fn has_inspector(&self) -> bool {
        !self.side.rows.is_empty()
    }

    /// The window shape of the picture inside; an Inspector that starts open gets its own room beside it.
    pub fn window_hint(&self) -> Option<crate::media::WindowHint> {
        use crate::media::WindowHint;
        match self.inner.window_hint()? {
            WindowHint::Video { w, h, .. } => {
                let extra_w = if self.open && !self.side.rows.is_empty() { 300.0 } else { 0.0 };
                Some(WindowHint::Video { w, h, extra_w })
            }
            other => Some(other),
        }
    }

    pub fn inspector_open(&self) -> bool {
        self.open
    }

    pub fn toggle_inspector(&mut self) {
        self.open = !self.open;
    }

    /// A system dialog (where to save) is open: the previewer steps down from always-on-top.
    pub fn modal_busy(&self) -> bool {
        self.export.as_ref().map_or(false, |d| d.busy())
    }

    /// "Export as" for the whole picture is offered for Photoshop files.
    pub fn can_export(&self) -> bool {
        self.ctl.is_some()
    }

    /// The whole picture as it is shown now (the on / off state of the layers in the preview, never saved to the file).
    pub fn open_project_export(&mut self, ctx: &egui::Context) {
        self.open_export(ctx, Vec::new(), false);
    }

    fn notice(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some((text.into(), error, std::time::Instant::now()));
    }

    fn open_export(&mut self, ctx: &egui::Context, layers: Vec<usize>, quick: bool) {
        let Some(ctl) = self.ctl.as_ref() else { return };
        if quick && layers.is_empty() {
            self.notice("Select one or more layers first (Ctrl+click in the Layers list)", true);
            return;
        }
        let doc = match Doc::open(&ctl.path) {
            Ok(d) => d,
            Err(e) => {
                self.notice(format!("Can't export: {e}"), true);
                return;
            }
        };
        let name = ctl.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Picture".into());
        let tex = if layers.is_empty() { self.inner.image_texture() } else { None };
        match ExportDialog::new(doc, ctl.vis.clone(), ctl.orig.clone(), &layers, &name, tex) {
            Ok(mut d) => {
                if quick {
                    d.start_quick(ctx);
                }
                self.export = Some(d);
            }
            Err(e) => self.notice(e, true),
        }
    }

    /// Row click: plain = only this layer, Ctrl = add / remove, Shift = range from the last click.
    fn click_layer(&mut self, idx: usize, ctrl: bool, shift: bool) {
        let order: Vec<usize> = self.side.rows.iter().filter_map(|r| if let SideRow::Layer { idx, .. } = r { Some(*idx) } else { None }).collect();
        if shift {
            if let (Some(a), Some(pa), Some(pb)) = (self.anchor, order.iter().position(|&i| Some(i) == self.anchor), order.iter().position(|&i| i == idx)) {
                let _ = a;
                let (lo, hi) = (pa.min(pb), pa.max(pb));
                self.sel = order[lo..=hi].to_vec();
                return;
            }
        }
        if ctrl {
            if let Some(p) = self.sel.iter().position(|&i| i == idx) {
                self.sel.remove(p);
            } else {
                self.sel.push(idx);
            }
        } else if self.sel == [idx] {
            self.sel.clear(); // click the only selected layer again: deselect
        } else {
            self.sel = vec![idx];
        }
        self.anchor = Some(idx);
    }

    fn toggle_layer(&mut self, idx: usize) {
        let Some(ctl) = self.ctl.as_mut() else { return };
        if idx >= ctl.vis.len() {
            return;
        }
        if !ctl.captured {
            ctl.captured = true;
            ctl.original = self.inner.image_texture();
        }
        ctl.vis[idx] = !ctl.vis[idx];
        ctl.dirty = true;
        ctl.error = None;
        self.eff = effective(&self.side.rows, &ctl.vis);
    }

    /// Advance the background work; returns a short status line while something is going on.
    fn pump(&mut self, ctx: &egui::Context) -> Option<String> {
        let ctl = self.ctl.as_mut()?;
        let mut status = None;
        if ctl.dirty && ctl.stack.is_none() && ctl.building.is_none() && ctl.error.is_none() {
            let (tx, rx) = mpsc::channel();
            let path = ctl.path.clone();
            let job_ctx = ctx.clone();
            std::thread::spawn(move || {
                let r = std::panic::catch_unwind(|| Stack::build(&path))
                    .unwrap_or_else(|_| Err("The layers could not be read".into()))
                    .map(Arc::new);
                let _ = tx.send(r);
                job_ctx.request_repaint();
            });
            ctl.building = Some(rx);
        }
        if let Some(rx) = &ctl.building {
            match rx.try_recv() {
                Ok(Ok(stack)) => {
                    ctl.stack = Some(stack);
                    ctl.building = None;
                }
                Ok(Err(e)) => {
                    ctl.error = Some(e);
                    ctl.building = None;
                    ctl.dirty = false;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    status = Some("Preparing layers…".to_string());
                    ctx.request_repaint_after(std::time::Duration::from_millis(60));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    ctl.error = Some("The layers could not be read".into());
                    ctl.building = None;
                    ctl.dirty = false;
                }
            }
        }
        if ctl.dirty && ctl.rendering.is_none() {
            if let Some(stack) = ctl.stack.clone() {
                ctl.dirty = false;
                let vis = ctl.vis.clone();
                let sent = vis.clone();
                let (tx, rx) = mpsc::channel();
                let job_ctx = ctx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(stack.render(&vis));
                    job_ctx.request_repaint();
                });
                ctl.rendering = Some((sent, rx));
            }
        }
        let mut done: Option<(Vec<bool>, Flat)> = None;
        if let Some((sent, rx)) = &ctl.rendering {
            match rx.try_recv() {
                Ok(flat) => done = Some((sent.clone(), flat)),
                Err(mpsc::TryRecvError::Empty) => {
                    status = Some("Updating…".to_string());
                    ctx.request_repaint_after(std::time::Duration::from_millis(60));
                }
                Err(mpsc::TryRecvError::Disconnected) => ctl.rendering = None,
            }
        }
        if let Some((sent, flat)) = done {
            ctl.rendering = None;
            if sent == ctl.orig && ctl.original.is_some() {
                // Back to the stored picture: it is exact, the re-composite is not.
                if let Some(t) = ctl.original.clone() {
                    self.inner.set_image_texture(t);
                }
            } else {
                let img = egui::ColorImage::from_rgba_unmultiplied([flat.w, flat.h], &flat.rgba);
                if self.inner.image_texture().is_some() {
                    let tex = ctx.load_texture("psd-layers", img, egui::TextureOptions::LINEAR);
                    self.inner.set_image_texture(tex);
                } else {
                    *self.inner = Content::from_loaded(ctx, Loaded::Image(img));
                }
            }
            if ctl.dirty {
                ctx.request_repaint();
            }
        }
        if status.is_none() {
            if let Some(e) = &ctl.error {
                status = Some(format!("Layers can't be re-rendered: {e}"));
            } else if let Some(stack) = &ctl.stack {
                if stack.missing > 0 {
                    status = Some(format!("{} layer(s) could not be read and stay hidden", stack.missing));
                }
            }
        }
        status
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::L)) {
            self.open = !self.open;
        }
        let status = self.pump(&ctx);

        // Photoshop's shortcuts: Shift+Ctrl+' = Quick Export as PNG, Alt+Shift+Ctrl+' = Export As.
        let mut act: Option<Act> = None;
        if self.ctl.is_some() && self.export.is_none() && !ctx.wants_keyboard_input() {
            ctx.input(|i| {
                if i.key_pressed(egui::Key::Quote) && i.modifiers.command && i.modifiers.shift {
                    act = Some(if i.modifiers.alt { Act::ExportAs(None) } else { Act::Quick(None) });
                }
            });
        }
        // The panel takes its width from the picture, which moves over (never under it). Not on a very narrow
        // window: the picture matters more.
        if self.open && ui.available_width() > 420.0 && !self.side.rows.is_empty() {
            let mut toggled: Option<usize> = None;
            let mut clicked: Option<(usize, bool, bool)> = None;
            let editable = self.ctl.is_some();
            {
                // The panel's edge is a drag handle. A scroll bar right next to it (the picture / text on the left)
                // fought with it for the pointer, so the cursor and the line flickered. A narrower grab zone plus a
                // small gap on the left (below) keeps the two apart.
                let old_grab = ui.style().interaction.resize_grab_radius_side;
                ui.style_mut().interaction.resize_grab_radius_side = 3.0;
                let (side, eff, sel) = (&self.side, &self.eff, &self.sel);
                egui::SidePanel::right(ui.id().with("adobe_side"))
                    .frame(egui::Frame::none().fill(theme::PANEL_FILL).inner_margin(egui::Margin::same(6.0)))
                    .resizable(true)
                    .default_width(300.0)
                    .width_range(200.0..=560.0)
                    .show_inside(ui, |ui| {
                        if let Some(text) = &status {
                            ui.label(RichText::new(text).size(12.0).color(theme::ACCENT));
                        }
                        side_ui(ui, side, eff, editable, sel, &mut toggled, &mut clicked, &mut act)
                    });
                ui.style_mut().interaction.resize_grab_radius_side = old_grab;
            }
            if let Some(i) = toggled {
                self.toggle_layer(i);
            }
            if let Some((i, ctrl, shift)) = clicked {
                self.click_layer(i, ctrl, shift);
            }
        }
        if let Some(a) = act {
            let (quick, one) = match a {
                Act::Quick(o) => (true, o),
                Act::ExportAs(o) => (false, o),
            };
            let layers = match one {
                Some(i) if !self.sel.contains(&i) => vec![i],
                _ => {
                    let mut v = self.sel.clone();
                    v.sort_unstable();
                    v
                }
            };
            // Export As with nothing selected exports the whole picture.
            self.open_export(&ctx, layers, quick);
        }
        if let Some(d) = self.export.as_mut() {
            match d.ui(&ctx) {
                Outcome::Open => {}
                Outcome::Close => self.export = None,
                Outcome::Notice(text, err) => {
                    self.export = None;
                    self.notice(text, err);
                }
            }
        }
        if let Some((text, err, at)) = &self.toast {
            if at.elapsed().as_secs_f32() > 6.0 {
                self.toast = None;
            } else {
                let (text, err) = (text.clone(), *err);
                egui::Area::new(ui.id().with("export_toast")).order(egui::Order::Foreground).anchor(Align2::CENTER_BOTTOM, vec2(0.0, -14.0)).show(&ctx, |ui| {
                    egui::Frame::popup(ui.style()).fill(Color32::from_rgb(34, 34, 40)).show(ui, |ui| {
                        ui.set_max_width(520.0);
                        ui.label(RichText::new(text).size(13.0).color(if err { Color32::from_rgb(240, 120, 100) } else { VALUE }));
                    });
                });
                ctx.request_repaint_after(std::time::Duration::from_millis(500));
            }
        }
        // With the inspector open, leave a gap between the content and the panel's drag handle (see above).
        let gap = if self.open && !self.side.rows.is_empty() { 8.0 } else { 0.0 };
        egui::CentralPanel::default()
            .frame(egui::Frame::none().inner_margin(egui::Margin { left: 0.0, right: gap, top: 0.0, bottom: 0.0 }))
            .show_inside(ui, |ui| self.inner.ui(ui));
    }
}

#[allow(clippy::too_many_arguments)]
fn side_ui(
    ui: &mut egui::Ui,
    side: &Side,
    eff: &[bool],
    editable: bool,
    selected: &[usize],
    toggled: &mut Option<usize>,
    clicked: &mut Option<(usize, bool, bool)>,
    act: &mut Option<Act>,
) {
    // The value column starts after the longest key (so "Hue Adjustment Blue" never runs into its value), but
    // never takes more than just over half of the panel. Measured once per list of rows.
    let key_col = {
        let id = ui.id().with(("kv_col", side.rows.as_ptr() as usize, side.rows.len()));
        let widest = match ui.data(|d| d.get_temp::<f32>(id)) {
            Some(w) => w,
            None => {
                let font = FontId::proportional(12.5);
                let w = side
                    .rows
                    .iter()
                    .filter_map(|r| if let SideRow::Kv(k, _) = r { Some(k) } else { None })
                    .take(600)
                    .map(|k| ui.fonts(|f| f.layout_no_wrap(k.clone(), font.clone(), Color32::WHITE).size().x))
                    .fold(0.0f32, f32::max);
                ui.data_mut(|d| d.insert_temp(id, w));
                w
            }
        };
        (widest + 16.0).clamp(96.0, (ui.available_width() * 0.55).max(96.0))
    };
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show_rows(ui, ROW, side.rows.len(), |ui, range| {
            for row in &side.rows[range] {
                let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                let painter = ui.painter().with_clip_rect(rect);
                let mid = rect.center().y;
                let icon_font = |size: f32| FontId::new(size, theme::icon_family());
                let tip: Option<String> = match row {
                    SideRow::Heading(text) => {
                        painter.text(
                            rect.left_center() + vec2(2.0, 4.0),
                            Align2::LEFT_CENTER,
                            text.to_uppercase(),
                            FontId::proportional(12.0),
                            theme::ACCENT,
                        );
                        None
                    }
                    SideRow::Kv(key, value) => {
        painter
                            .with_clip_rect(Rect::from_min_max(rect.left_top(), pos2(rect.left() + key_col - 6.0, rect.bottom())))
                            .text(pos2(rect.left() + 4.0, mid), Align2::LEFT_CENTER, key, FontId::proportional(12.5), LABEL);
                        painter
                            .with_clip_rect(Rect::from_min_max(pos2(rect.left() + key_col, rect.top()), rect.right_bottom()))
                            .text(pos2(rect.left() + key_col, mid), Align2::LEFT_CENTER, value, FontId::proportional(13.0), VALUE);
                        Some(format!("{key}: {value}"))
                    }
                    SideRow::Layer { idx, depth, icon, name, detail, visible, tip } => {
                        let visible = &eff.get(*idx).copied().unwrap_or(*visible);
                        let color = if *visible { VALUE } else { Color32::from_gray(100) };
                        let indent = 4.0 + (*depth).min(12) as f32 * 12.0;
                        let is_sel = selected.contains(idx);
                        if is_sel {
                            painter.rect_filled(rect, 4.0, theme::ACCENT.gamma_multiply(0.38));
                        } else if response.hovered() {
                            painter.rect_filled(rect, 4.0, Color32::from_white_alpha(10));
                        }
                        let eye = Rect::from_center_size(pos2(rect.left() + indent + 8.0, mid), vec2(22.0, ROW));
                        if editable {
                            let on_eye = response.interact_pointer_pos().map_or(false, |p| eye.contains(p));
                            if response.clicked() && !on_eye {
                                let m = ui.input(|i| i.modifiers);
                                *clicked = Some((*idx, m.command, m.shift));
                            }
                            if response.secondary_clicked() && !is_sel {
                                *clicked = Some((*idx, false, false));
                            }
                            let one = *idx;
                            response.context_menu(|ui| {
                                if ui.add(egui::Button::new("Quick Export as PNG").shortcut_text("Shift+Ctrl+'")).clicked() {
                                    *act = Some(Act::Quick(Some(one)));
                                    ui.close_menu();
                                }
                                if ui.add(egui::Button::new("Export As...").shortcut_text("Alt+Shift+Ctrl+'")).clicked() {
                                    *act = Some(Act::ExportAs(Some(one)));
                                    ui.close_menu();
                                }
                            });
                            let over = ui.input(|i| i.pointer.hover_pos()).map_or(false, |p| eye.contains(p));
                            if over && response.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                painter.rect_filled(eye.shrink2(vec2(1.0, 3.0)), 4.0, Color32::from_white_alpha(22));
                            }
                            let clicked_eye = response.clicked()
                                && response.interact_pointer_pos().map_or(false, |p| eye.contains(p));
                            if clicked_eye {
                                *toggled = Some(*idx);
                            }
                        }
                        painter.text(
                            pos2(rect.left() + indent + 7.0, mid),
                            Align2::CENTER_CENTER,
                            if *visible { icons::EYE } else { icons::EYE_SLASH },
                            icon_font(13.0),
                            if *visible { Color32::from_gray(170) } else { Color32::from_gray(90) },
                        );
                        painter.text(pos2(rect.left() + indent + 26.0, mid), Align2::CENTER_CENTER, icon, icon_font(14.0), color);
                        let mut right = rect.right() - 4.0;
                        if !detail.is_empty() {
                            let g = painter.layout_no_wrap(detail.clone(), FontId::proportional(11.5), LABEL);
                            right -= g.size().x;
                            painter.galley(pos2(right, mid - g.size().y / 2.0), g, LABEL);
                            right -= 8.0;
                        }
                        painter
                            .with_clip_rect(Rect::from_min_max(pos2(rect.left() + indent + 40.0, rect.top()), pos2(right, rect.bottom())))
                            .text(pos2(rect.left() + indent + 40.0, mid), Align2::LEFT_CENTER, name, FontId::proportional(13.0), color);
                        Some(tip.clone())
                    }
                    SideRow::Swatch(name, rgb) => {
                        let sw = Rect::from_center_size(pos2(rect.left() + 14.0, mid), vec2(16.0, 16.0));
                        painter.rect_filled(sw, 3.0, Color32::from_rgb(rgb[0], rgb[1], rgb[2]));
                        painter.rect_stroke(sw, 3.0, Stroke::new(1.0, Color32::from_white_alpha(50)));
                        painter.text(pos2(rect.left() + 30.0, mid), Align2::LEFT_CENTER, name, FontId::proportional(13.0), VALUE);
                        Some(format!("{name}  #{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]))
                    }
                    SideRow::Item(icon, text) => {
                        painter.text(pos2(rect.left() + 12.0, mid), Align2::CENTER_CENTER, icon, icon_font(14.0), LABEL);
                        painter.text(pos2(rect.left() + 28.0, mid), Align2::LEFT_CENTER, text, FontId::proportional(13.0), VALUE);
                        Some(text.clone())
                    }
                };
                if let Some(tip) = tip {
                    response.on_hover_text(tip);
                }
            }
        });
}

// ------------------------------------------------------------------------------------------
// Premiere Pro
// ------------------------------------------------------------------------------------------

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Timeline,
    Media,
}

pub struct PrprojView {
    project: Project,
    selected: usize,
    tab: Tab,
    plan: Option<Result<PlayPlan, String>>,
    player: Option<Box<MediaView>>,
    error: Option<String>,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn fps_text(fps: f64) -> String {
    let s = format!("{fps:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

impl PrprojView {
    pub fn new(project: Project) -> Self {
        // Open on the longest sequence: that is usually the main edit.
        let selected = project
            .sequences
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.duration.partial_cmp(&b.1.duration).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(i, _)| i)
            .unwrap_or(0);
        Self { project, selected, tab: Tab::Timeline, plan: None, player: None, error: None }
    }

    /// A player is running (the view must be dropped as soon as the selection changes).
    pub fn playing(&self) -> bool {
        self.player.is_some()
    }

    fn offline_count(&self) -> usize {
        self.project.media.iter().filter(|m| m.found.is_none() && m.kind != MediaKind::Other).count()
    }

    pub fn chips(&self) -> Vec<Chip> {
        let mut chips = vec![
            Chip { icon: icons::FILM_STRIP, text: plural(self.project.sequences.len(), "sequence", "sequences") },
            Chip { icon: icons::FILES, text: plural(self.project.media.len(), "media file", "media files") },
        ];
        let off = self.offline_count();
        if off > 0 {
            chips.push(Chip { icon: icons::WARNING, text: format!("{off} offline") });
        }
        chips
    }

    fn select(&mut self, i: usize) {
        if i != self.selected {
            self.selected = i;
            self.stop();
        }
    }

    fn stop(&mut self) {
        self.player = None;
        self.plan = None;
        self.error = None;
    }

    fn start(&mut self, ctx: &egui::Context) {
        self.error = None;
        let Some(seq) = self.project.sequences.get(self.selected) else { return };
        match prproj::play_plan(&self.project, seq) {
            Ok(plan) => match MediaView::new_source(&plan.edl, &seq.name, ctx) {
                Ok(mut player) => {
                    player.set_scrub_mute(true);
                    self.player = Some(Box::new(player));
                    self.plan = Some(Ok(plan));
                }
                Err(e) => self.error = Some(e),
            },
            Err(e) => self.error = Some(e),
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();

        // Header.
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            ui.label(theme::icon_text(icons::FILM_STRIP, 34.0).color(Color32::from_rgb(154, 153, 255)));
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let title = match &self.project.format {
                    Some(f) => format!("Premiere Pro project  ·  {f}"),
                    None => "Premiere Pro project".to_string(),
                };
                ui.label(RichText::new(title).size(18.0).strong().color(Color32::WHITE));
                let off = self.offline_count();
                let mut line = format!(
                    "{}  ·  {}",
                    plural(self.project.sequences.len(), "sequence", "sequences"),
                    plural(self.project.media.len(), "media file", "media files")
                );
                if off > 0 {
                    line.push_str(&format!("  ·  {off} offline"));
                }
                ui.label(RichText::new(line).size(13.5).color(if off > 0 { Color32::from_rgb(240, 170, 80) } else { LABEL }));
            });
        });
        ui.add_space(6.0);

        if self.project.sequences.is_empty() && self.project.media.is_empty() {
            ui.separator();
            ui.centered_and_justified(|ui| ui.weak("No sequences or media found in this project"));
            return;
        }

        // Sequence picker + tabs + play.
        let mut pick = None;
        ui.horizontal_wrapped(|ui| {
            for (i, s) in self.project.sequences.iter().enumerate().take(24) {
                if ui.selectable_label(i == self.selected, &s.name).clicked() {
                    pick = Some(i);
                }
            }
            if self.project.sequences.len() > 24 {
                ui.weak(format!("+{} more", self.project.sequences.len() - 24));
            }
        });
        if let Some(i) = pick {
            self.select(i);
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Timeline, "Timeline");
            ui.selectable_value(&mut self.tab, Tab::Media, "Media");
            ui.add_space(12.0);
            if self.player.is_some() {
                if ui.button("Stop").clicked() {
                    self.stop();
                }
            } else if self.selected < self.project.sequences.len() && ui.button("Play sequence").clicked() {
                self.start(&ctx);
            }
            if let Some(Ok(plan)) = &self.plan {
                if let Some(n) = plan.notes.first() {
                    ui.add(egui::Label::new(RichText::new(n).size(12.5).color(LABEL)).truncate())
                        .on_hover_text(plan.notes.join("\n"));
                }
            }
        });
        if let Some(e) = &self.error {
            ui.label(RichText::new(e).size(13.0).color(Color32::from_rgb(240, 170, 80)));
        }
        ui.separator();

        // Premiere-style layout while playing: Project panel (source files) top left,
        // Program monitor (player) top right, timeline underneath.
        if self.player.is_some() {
            let avail = ui.available_size();
            let aspect = match self.project.sequences.get(self.selected) {
                Some(q) if q.width > 0 && q.height > 0 => q.width as f32 / q.height as f32,
                _ => 16.0 / 9.0,
            };
            // The player is exactly the sequence's shape (no black bars); the Project panel takes the rest of the width.
            let min_left = 200.0;
            let mut h = (avail.y * 0.55).clamp(140.0, 520.0).min(avail.y);
            let mut video_w = h * aspect;
            if avail.x - 8.0 - video_w < min_left {
                video_w = (avail.x - 8.0 - min_left).max(120.0);
                h = (video_w / aspect).min(avail.y);
            }
            let (rect, _) = ui.allocate_exact_size(vec2(avail.x, h), Sense::hover());
            let left_w = (rect.width() - 8.0 - video_w).max(0.0);
            let left = Rect::from_min_size(rect.min, vec2(left_w, rect.height()));
            let right = Rect::from_min_max(pos2(rect.left() + left_w + 8.0, rect.top()), rect.max);
            ui.painter().rect_filled(left, 4.0, Color32::from_rgb(30, 30, 33));
            ui.allocate_new_ui(egui::UiBuilder::new().max_rect(left.shrink2(vec2(6.0, 4.0))), |ui| {
                ui.set_clip_rect(left);
                ui.label(RichText::new("Project").size(12.5).strong().color(LABEL));
                ui.add_space(2.0);
                ui.push_id("prproj_sources", |ui| self.media_tab(ui));
            });
            if let Some(player) = self.player.as_mut() {
                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(right), |ui| player.ui(ui));
            }
            ui.add_space(4.0);
            self.timeline_tab(ui);
            return;
        }

        match self.tab {
            Tab::Timeline => self.timeline_tab(ui),
            Tab::Media => self.media_tab(ui),
        }
    }

    fn media_tab(&self, ui: &mut egui::Ui) {
        let media = &self.project.media;
        if media.is_empty() {
            ui.centered_and_justified(|ui| ui.weak("This project lists no media files"));
            return;
        }
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, 26.0, media.len(), |ui, range| {
            for m in &media[range] {
                let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
                let painter = ui.painter().with_clip_rect(rect);
                let (glyph, color, status) = match (&m.found, m.relinked) {
                    (Some(_), false) => (icons::CHECK, Color32::from_rgb(110, 200, 130), "Found"),
                    (Some(_), true) => (icons::LINK_SIMPLE, Color32::from_rgb(110, 170, 240), "Found next to the project"),
                    (None, _) => (icons::WARNING, Color32::from_rgb(240, 170, 80), "Offline"),
                };
                painter.text(pos2(rect.left() + 14.0, rect.center().y), Align2::CENTER_CENTER, glyph, FontId::new(15.0, theme::icon_family()), color);
                let st = painter.layout_no_wrap(status.to_string(), FontId::proportional(12.5), color);
                let sw = st.size().x;
                painter.galley(pos2(rect.right() - sw - 8.0, rect.center().y - st.size().y / 2.0), st, color);
                painter
                    .with_clip_rect(Rect::from_min_max(pos2(rect.left() + 30.0, rect.top()), pos2(rect.right() - sw - 16.0, rect.bottom())))
                    .text(pos2(rect.left() + 30.0, rect.center().y), Align2::LEFT_CENTER, &m.name, FontId::proportional(14.0), VALUE);
                response.on_hover_text(match &m.found {
                    Some(p) => format!("{}\n{}", m.stated, p.display()),
                    None => m.stated.clone(),
                });
            }
        });
    }

    fn timeline_tab(&mut self, ui: &mut egui::Ui) {
        let Some(seq) = self.project.sequences.get(self.selected) else {
            ui.centered_and_justified(|ui| ui.weak("This project has no sequences"));
            return;
        };
        let size = if seq.width > 0 { format!("{} × {}  ·  ", seq.width, seq.height) } else { String::new() };
        let fps = if seq.fps > 0.0 { format!("{} fps  ·  ", fps_text(seq.fps)) } else { String::new() };
        ui.label(
            RichText::new(format!("{size}{fps}{}  ·  {} video, {} audio tracks", clock(seq.duration), seq.video.len(), seq.audio.len()))
                .size(13.0)
                .color(LABEL),
        );
        if seq.duration <= 0.0 {
            ui.centered_and_justified(|ui| ui.weak("This sequence is empty"));
            return;
        }

        // The playhead follows the player, mapped from played time back to sequence time.
        let playhead = match (&self.player, &self.plan) {
            (Some(p), Some(Ok(plan))) => Some(plan.to_timeline(p.position())),
            _ => None,
        };
        let outcome = timeline(ui, seq, &self.project, playhead);
        if let (Some(t), Some(player), Some(Ok(plan))) = (outcome, self.player.as_mut(), &self.plan) {
            if let Some(played) = plan.to_played(t) {
                player.seek_abs(played);
            }
        }
    }
}

/// Draws the tracks. Returns the sequence time that was clicked / dragged to.
fn timeline(ui: &mut egui::Ui, seq: &Sequence, project: &Project, playhead: Option<f64>) -> Option<f64> {
    const LABEL_W: f32 = 34.0;
    const TRACK_H: f32 = 24.0;
    const RULER_H: f32 = 22.0;
    let tracks: Vec<(&prproj::Track, bool)> = seq
        .video
        .iter()
        .rev()
        .map(|t| (t, true))
        .chain(seq.audio.iter().map(|t| (t, false)))
        .collect();

    let width = ui.available_width();
    let height = RULER_H + tracks.len().max(1) as f32 * (TRACK_H + 2.0) + 4.0;
    let mut result = None;
    let mut hovered_text = String::new();

    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click_and_drag());
        let painter = ui.painter().with_clip_rect(rect);
        let x0 = rect.left() + LABEL_W;
        let w = (rect.width() - LABEL_W - 6.0).max(50.0);
        let dur = seq.duration.max(0.001);
        let x_of = |t: f64| x0 + (t / dur) as f32 * w;

        // Ruler.
        let steps = [1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0, 3600.0];
        let step = steps.iter().copied().find(|s| (*s / dur) as f32 * w >= 70.0).unwrap_or(3600.0);
        let mut t = 0.0;
        while t <= dur {
            let x = x_of(t);
            painter.line_segment([pos2(x, rect.top() + RULER_H - 6.0), pos2(x, rect.top() + RULER_H)], Stroke::new(1.0, LABEL));
            painter.text(pos2(x + 3.0, rect.top() + 8.0), Align2::LEFT_CENTER, clock(t), FontId::proportional(11.0), LABEL);
            t += step;
        }

        let pointer = ui.input(|i| i.pointer.hover_pos());
        for (row, (track, is_video)) in tracks.iter().enumerate() {
            let y = rect.top() + RULER_H + row as f32 * (TRACK_H + 2.0);
            let lane = Rect::from_min_size(pos2(x0, y), vec2(w, TRACK_H));
            painter.rect_filled(lane, 3.0, Color32::from_white_alpha(8));
            painter.text(pos2(rect.left() + 4.0, y + TRACK_H / 2.0), Align2::LEFT_CENTER, &track.label, FontId::proportional(12.0), LABEL);
            for c in &track.clips {
                let (xa, xb) = (x_of(c.start), x_of(c.end).max(x_of(c.start) + 2.0));
                let r = Rect::from_min_max(pos2(xa, y), pos2(xb.min(x0 + w), y + TRACK_H));
                let media = c.media.map(|i| &project.media[i]);
                let offline = media.map_or(false, |m| m.found.is_none());
                let still = media.map_or(false, |m| m.kind == MediaKind::Still);
                let base = if offline {
                    Color32::from_rgb(170, 70, 70)
                } else if c.nested.is_some() {
                    Color32::from_rgb(120, 90, 170)
                } else if still {
                    Color32::from_rgb(130, 110, 160)
                } else if *is_video {
                    Color32::from_rgb(64, 110, 180)
                } else {
                    Color32::from_rgb(54, 140, 100)
                };
                let base = if c.disabled { base.gamma_multiply(0.35) } else { base };
                painter.rect_filled(r, 3.0, base);
                painter.rect_stroke(r, 3.0, Stroke::new(1.0, Color32::from_black_alpha(90)));
                if r.width() > 36.0 {
                    painter
                        .with_clip_rect(r.shrink2(vec2(3.0, 0.0)))
                        .text(pos2(r.left() + 5.0, r.center().y), Align2::LEFT_CENTER, &c.name, FontId::proportional(12.0), Color32::WHITE);
                }
                if let Some(p) = pointer {
                    if r.contains(p) {
                        let mut s = format!("{}  ·  {}–{}", c.name, clock(c.start), clock(c.end));
                        if (c.speed - 1.0).abs() > 1e-6 {
                            s.push_str(&format!("  ·  speed {:.0}%", c.speed * 100.0));
                        }
                        if offline {
                            s.push_str("  ·  media offline");
                        }
                        if let Some(m) = media {
                            s.push_str(&format!("  ·  {}", m.name));
                        }
                        hovered_text = s;
                    }
                }
            }
        }

        if let Some(t) = playhead {
            let x = x_of(t.clamp(0.0, dur));
            painter.line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], Stroke::new(1.5, Color32::from_rgb(255, 90, 90)));
        }

        if response.clicked() || response.dragged() {
            if let Some(p) = response.interact_pointer_pos() {
                result = Some((((p.x - x0) / w) as f64 * dur).clamp(0.0, dur));
            }
        }
    });

    ui.label(RichText::new(if hovered_text.is_empty() { " ".to_string() } else { hovered_text }).size(12.5).color(VALUE));
    result
}
