//! Exporting Photoshop layers (or the whole picture as it is currently shown) as PNG files.
//!
//! * Quick Export as PNG: no questions, 100 %, transparency kept.
//! * Export As: a dialog like Photoshop's: the size is shown but locked, only the scale can be changed.
//!
//! Nothing is ever written to the .psd. The layer on / off state of the preview is only used to draw.

use eframe::egui::{self, pos2, vec2, Align2, Color32, Rect, RichText, Sense};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
};

use super::{
    layers::{export_vis, layer_box, Flat, Stack},
    photoshop::{self, Layer},
};

const SCALES: [(f32, &str); 8] = [
    (0.25, "25%"),
    (0.5, "50%"),
    (0.75, "75%"),
    (1.0, "100%"),
    (1.5, "150%"),
    (2.0, "200%"),
    (3.0, "300%"),
    (4.0, "400%"),
];
const VALUE: Color32 = Color32::from_gray(228);

/// A Photoshop file's layer list and size (read once, quickly: only the layer records).
pub struct Doc {
    pub path: PathBuf,
    pub w: u32,
    pub h: u32,
    pub layers: Vec<Layer>,
}

impl Doc {
    pub fn open(path: &Path) -> Result<Doc, String> {
        let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut r = std::io::BufReader::with_capacity(256 * 1024, file);
        let info = photoshop::parse(&mut r)?;
        Ok(Doc { path: path.to_path_buf(), w: info.width, h: info.height, layers: info.layers })
    }
}

#[derive(Clone)]
pub struct Item {
    pub name: String,
    /// None = the whole picture.
    pub layer: Option<usize>,
    pub w: u32,
    pub h: u32,
    pub checked: bool,
    /// Size typed in by hand (the proportions are kept); None = follow the scale.
    pub custom: Option<(u32, u32)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fmt {
    Png,
    Jpg,
}

impl Fmt {
    fn ext(self) -> &'static str {
        match self {
            Fmt::Png => "png",
            Fmt::Jpg => "jpg",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Fmt::Png => "PNG",
            Fmt::Jpg => "JPG",
        }
    }
}

pub struct ExportDialog {
    doc: Arc<Doc>,
    cur: Arc<Vec<bool>>,
    orig: Arc<Vec<bool>>,
    items: Vec<Item>,
    active: usize,
    scale: usize,
    transparent: bool,
    /// The picture the project export shows (what the previewer shows now).
    project_tex: Option<egui::TextureHandle>,
    /// Small pictures of the items (list thumbnails and the big preview).
    preview: std::collections::HashMap<usize, egui::TextureHandle>,
    zoom: Option<f32>,
    pan: egui::Vec2,
    format: Fmt,
    grown: bool,
    preview_job: Option<(usize, Receiver<Option<egui::ColorImage>>)>,
    job: Option<Job>,
    /// Shown inside the dialog (an error, or the result).
    pub message: Option<(String, bool)>,
    /// Quick export: no dialog, the result is shown as a short notice.
    pub hidden: bool,
}

struct Job {
    rx: Receiver<Result<String, String>>,
    done: Arc<AtomicUsize>,
    total: usize,
}

pub enum Outcome {
    Open,
    Close,
    /// A quick export finished: text for the notice, error flag.
    Notice(String, bool),
}

fn file_stem(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || " ._-()".contains(c) { c } else { '_' })
        .collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() {
        "layer".into()
    } else {
        s
    }
}

impl ExportDialog {
    /// `layers`: indices of the selected layers (empty = the whole picture).
    pub fn new(
        doc: Doc,
        cur: Vec<bool>,
        orig: Vec<bool>,
        layers: &[usize],
        project_name: &str,
        project_tex: Option<egui::TextureHandle>,
    ) -> Result<Self, String> {
        let mut items = Vec::new();
        if layers.is_empty() {
            items.push(Item { name: project_name.to_string(), layer: None, w: doc.w, h: doc.h, checked: true, custom: None });
        } else {
            for &i in layers {
                if let Some((_, _, w, h)) = layer_box(&doc.layers, i, doc.w, doc.h) {
                    items.push(Item { name: doc.layers[i].name.clone(), layer: Some(i), w, h, checked: true, custom: None });
                }
            }
            if items.is_empty() {
                return Err("The selected layers are empty (nothing to export)".into());
            }
        }
        Ok(Self {
            doc: Arc::new(doc),
            cur: Arc::new(cur),
            orig: Arc::new(orig),
            items,
            active: 0,
            scale: 3,
            transparent: true,
            project_tex,
            preview: std::collections::HashMap::new(),
            zoom: None,
            pan: egui::Vec2::ZERO,
            format: Fmt::Png,
            grown: false,
            preview_job: None,
            job: None,
            message: None,
            hidden: false,
        })
    }

    /// Quick Export: 100 %, transparent, straight to a file / folder chosen in the system dialog.
    pub fn start_quick(&mut self, ctx: &egui::Context) {
        self.hidden = true;
        self.start(ctx);
    }

    fn start(&mut self, ctx: &egui::Context) {
        let items: Vec<Item> = self.items.iter().filter(|i| i.checked).cloned().collect();
        if items.is_empty() {
            return;
        }
        let (doc, cur, orig) = (self.doc.clone(), self.cur.clone(), self.orig.clone());
        let scale = SCALES[self.scale].0;
        let transparent = self.transparent && self.format == Fmt::Png;
        let fmt = self.format;
        let done = Arc::new(AtomicUsize::new(0));
        let progress = done.clone();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let total = items.len();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(&doc, &cur, &orig, &items, scale, transparent, fmt, &progress, &ctx)
            }))
            .unwrap_or_else(|_| Err("The export failed".into()));
            let _ = tx.send(r);
            ctx.request_repaint();
        });
        self.job = Some(Job { rx, done, total });
        self.message = None;
    }

    fn want_preview(&mut self, ctx: &egui::Context) {
        if self.preview_job.is_some() {
            return;
        }
        // The item on screen first, then the others (their small pictures are shown in the list).
        let key = std::iter::once(self.active)
            .chain(0..self.items.len())
            .find(|k| self.items.get(*k).map_or(false, |i| i.layer.is_some()) && !self.preview.contains_key(k));
        let Some(key) = key else { return };
        let Some(layer) = self.items[key].layer else { return };
        let (doc, cur) = (self.doc.clone(), self.cur.clone());
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let img = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| preview_of(&doc, &cur, layer))).ok().flatten();
            let _ = tx.send(img);
            ctx.request_repaint();
        });
        self.preview_job = Some((key, rx));
    }

    /// The system file / folder box is open or the files are being written (the window must stay put meanwhile).
    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    /// Draws the dialog (unless hidden) and advances the work.
    pub fn ui(&mut self, ctx: &egui::Context) -> Outcome {
        // Finished work.
        if let Some(job) = &self.job {
            match job.rx.try_recv() {
                Ok(r) => {
                    self.job = None;
                    let (text, err) = match r {
                        Ok(t) => (t, false),
                        Err(e) => (e, true),
                    };
                    if self.hidden {
                        return Outcome::Notice(text, err);
                    }
                    if !err && text.starts_with("Cancelled") {
                        self.message = None;
                    } else if !err {
                        return Outcome::Notice(text, false);
                    } else {
                        self.message = Some((text, true));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(80)),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.job = None;
                    if self.hidden {
                        return Outcome::Notice("The export failed".into(), true);
                    }
                    self.message = Some(("The export failed".into(), true));
                }
            }
        }
        if self.hidden {
            return if self.job.is_some() { Outcome::Open } else { Outcome::Close };
        }
        if let Some((key, rx)) = &self.preview_job {
            match rx.try_recv() {
                Ok(img) => {
                    let key = *key;
                    self.preview_job = None;
                    if let Some(img) = img {
                        let tex = ctx.load_texture(format!("export-preview-{key}"), img, egui::TextureOptions::LINEAR);
                        self.preview.insert(key, tex);
                    } else {
                        // Nothing to show for this one: remember that, so it isn't tried again.
                        self.preview.insert(key, ctx.load_texture(format!("export-preview-{key}"), egui::ColorImage::new([1, 1], Color32::TRANSPARENT), egui::TextureOptions::LINEAR));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.preview_job = None,
            }
        }
        self.want_preview(ctx);

        let mut outcome = Outcome::Open;
        let busy = self.job.is_some();
        let screen = ctx.screen_rect();
        // Photoshop's box needs room: a small preview window grows once, so nothing is cut off.
        if !self.grown {
            self.grown = true;
            if screen.width() < 940.0 || screen.height() < 640.0 {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(screen.width().max(940.0), screen.height().max(640.0))));
            }
        }
        let w = (screen.width() - 24.0).clamp(560.0, 940.0);
        let h = (screen.height() - 70.0).clamp(330.0, 580.0);
        let mut open = true;
        egui::Window::new(RichText::new("Export As").size(14.0).color(Color32::from_gray(225)))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(Color32::from_gray(50))
                    .rounding(8.0)
                    .inner_margin(egui::Margin::same(12.0))
                    .stroke(egui::Stroke::new(1.0, Color32::from_gray(90)))
                    .shadow(egui::epaint::Shadow { offset: vec2(0.0, 8.0), blur: 30.0, spread: 2.0, color: Color32::from_black_alpha(160) }),
            )
            .show(ctx, |ui| {
                ui.add_enabled_ui(!busy, |ui| self.body(ui, vec2(w, h), &mut outcome));
                if let Some(job) = &self.job {
                    let n = job.done.load(Ordering::Relaxed);
                    ui.add(egui::ProgressBar::new(n as f32 / job.total.max(1) as f32).text(format!("Exporting {n} / {}", job.total)).desired_width(w));
                }
                if let Some((m, err)) = &self.message {
                    ui.label(RichText::new(m).size(12.5).color(if *err { Color32::from_rgb(240, 120, 100) } else { VALUE }));
                }
            });
        if !open && !busy {
            outcome = Outcome::Close;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !busy {
            outcome = Outcome::Close;
        }
        outcome
    }

    fn body(&mut self, ui: &mut egui::Ui, size: egui::Vec2, outcome: &mut Outcome) {
        let ctx = ui.ctx().clone();
        let scale = SCALES[self.scale].0;
        let fmt = self.format;
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let foot_h = 46.0;
        let gap = 10.0;
        let body_h = size.y - foot_h;
        let left_w = if size.x < 760.0 { 200.0 } else { 270.0 };
        let right_w = if size.x < 760.0 { 240.0 } else { 280.0 };
        let left = Rect::from_min_size(rect.min, vec2(left_w, body_h));
        let right = Rect::from_min_size(pos2(rect.right() - right_w, rect.top()), vec2(right_w, body_h));
        let mid = Rect::from_min_max(pos2(left.right() + gap, rect.top()), pos2(right.left() - gap, rect.top() + body_h));
        let foot = Rect::from_min_max(pos2(rect.left(), rect.top() + body_h + 8.0), rect.max);

        // ---- left: the list
        ui.painter().rect_filled(left, 3.0, Color32::from_gray(83));
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(left.shrink2(vec2(0.0, 0.0))), |ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
            egui::Frame::none().inner_margin(egui::Margin::symmetric(12.0, 10.0)).show(ui, |ui| {
                ui.set_width(left_w - 24.0);
                let mut all = self.items.iter().all(|i| i.checked);
                if ui.checkbox(&mut all, RichText::new("Select All").size(13.0).color(Color32::from_gray(235))).changed() {
                    for i in &mut self.items {
                        i.checked = all;
                    }
                }
            });
            egui::ScrollArea::vertical().id_salt("export_items").max_height(body_h - 44.0).auto_shrink([false, false]).show(ui, |ui| {
                ui.set_width(left_w);
                let mut pick = None;
                for (n, it) in self.items.iter_mut().enumerate() {
                    let active = n == self.active;
                    let thumb = if it.layer.is_none() { self.project_tex.clone() } else { self.preview.get(&n).cloned() };
                    let row_rect = ui.allocate_space(vec2(left_w, 54.0)).1;
                    let resp = ui.interact(row_rect, ui.id().with(("export_row", n)), Sense::click());
                    if active {
                        ui.painter().rect_filled(row_rect, 0.0, Color32::from_gray(62));
                    } else if resp.hovered() {
                        ui.painter().rect_filled(row_rect, 0.0, Color32::from_gray(74));
                    }
                    let mut inner = ui.new_child(egui::UiBuilder::new().max_rect(row_rect.shrink2(vec2(12.0, 6.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
                    inner.checkbox(&mut it.checked, "");
                    let (tr, _) = inner.allocate_exact_size(vec2(44.0, 40.0), Sense::hover());
                    checker(&inner, tr);
                    if let Some(t) = thumb {
                        let s = t.size_vec2();
                        let f = (tr.width() / s.x).min(tr.height() / s.y);
                        inner.painter().image(t.id(), Rect::from_center_size(tr.center(), s * f), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                    }
                    inner.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.add(egui::Label::new(RichText::new(&it.name).size(13.0).color(Color32::WHITE)).truncate());
                        let (w, h) = it.custom.unwrap_or_else(|| scaled(it.w, it.h, scale));
                        ui.label(RichText::new(format!("{}    {w} x {h}", fmt.label())).size(12.0).color(Color32::from_gray(215)));
                    });
                    if resp.clicked() {
                        pick = Some(n);
                    }
                }
                if let Some(n) = pick {
                    if n != self.active {
                        self.active = n;
                        self.zoom = None;
                        self.pan = egui::Vec2::ZERO;
                    }
                }
            });
        });

        // ---- middle: preview (the zoom control sits inside the dark box)
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(mid), |ui| {
            ui.spacing_mut().item_spacing = vec2(18.0, 0.0);
            let tab = ui.add(egui::Label::new(RichText::new("Preview").size(13.5).color(Color32::WHITE)));
            ui.painter().hline(tab.rect.x_range(), tab.rect.bottom() + 3.0, egui::Stroke::new(2.0, Color32::from_gray(225)));
            let area = Rect::from_min_max(pos2(mid.left(), mid.top() + 30.0), mid.right_bottom());
            ui.painter().rect_filled(area, 0.0, Color32::from_gray(40));
            let it = self.items.get(self.active).cloned();
            let tex = match it.as_ref().and_then(|i| i.layer) {
                None => self.project_tex.clone(),
                Some(_) => self.preview.get(&self.active).cloned(),
            };
            if let (Some(it), Some(tex)) = (it, tex) {
                let (iw, ih) = it.custom.unwrap_or_else(|| scaled(it.w, it.h, scale));
                let room = area.shrink2(vec2(12.0, 12.0));
                let fit = ((room.width()) / iw as f32).min((room.height() - 30.0) / ih as f32).clamp(0.01, 1.0);
                let resp = ui.interact(area, ui.id().with("export_pv"), Sense::click_and_drag());
                let z = self.zoom.unwrap_or(fit);
                if resp.dragged() {
                    self.pan += resp.drag_delta();
                }
                if resp.hovered() {
                    let wheel = ui.input(|i| i.smooth_scroll_delta.y);
                    if wheel != 0.0 {
                        self.zoom = Some((z * (1.0 + wheel * 0.002)).clamp(0.02, 8.0));
                    }
                }
                if resp.double_clicked() {
                    self.zoom = None; // double-click: fit again
                    self.pan = egui::Vec2::ZERO;
                }
                let shown = vec2(iw as f32, ih as f32) * z;
                let img = Rect::from_center_size(area.center() - vec2(0.0, 12.0) + self.pan, shown);
                let p = ui.painter().with_clip_rect(area);
                // Squares behind the picture show where it is see-through.
                let vis = img.intersect(area);
                if vis.width() > 0.0 && vis.height() > 0.0 {
                    let sq = 8.0;
                    let (c0, r0) = (((vis.left() - img.left()) / sq).floor() as i32, ((vis.top() - img.top()) / sq).floor() as i32);
                    let (c1, r1) = (((vis.right() - img.left()) / sq).ceil() as i32, ((vis.bottom() - img.top()) / sq).ceil() as i32);
                    if (c1 - c0) * (r1 - r0) < 40000 {
                        for ry in r0..r1 {
                            for cx in c0..c1 {
                                let col = if (cx + ry) % 2 == 0 { Color32::from_gray(204) } else { Color32::from_gray(255) };
                                let sqr = Rect::from_min_size(img.min + vec2(cx as f32 * sq, ry as f32 * sq), vec2(sq, sq)).intersect(vis);
                                p.rect_filled(sqr, 0.0, col);
                            }
                        }
                    }
                }
                p.image(tex.id(), img, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                // Zoom control: - 18.02% +
                let bar = Rect::from_center_size(pos2(area.center().x, area.bottom() - 18.0), vec2(150.0, 26.0));
                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(bar), |ui| {
                    ui.horizontal_centered(|ui| {
                        ui.spacing_mut().item_spacing.x = 14.0;
                        ui.add_space(8.0);
                        const STEPS: [f32; 12] = [0.0625, 0.125, 0.25, 0.3333, 0.5, 0.6667, 1.0, 1.5, 2.0, 3.0, 4.0, 8.0];
                        if ui.add(egui::Button::new(RichText::new("−").size(18.0)).frame(false)).clicked() {
                            self.zoom = Some(STEPS.iter().rev().copied().find(|s| *s < z - 0.001).unwrap_or(STEPS[0]));
                        }
                        ui.label(RichText::new(format!("{:.2}%", z * 100.0)).size(12.5).color(Color32::from_gray(215)));
                        if ui.add(egui::Button::new(RichText::new("+").size(18.0)).frame(false)).clicked() {
                            self.zoom = Some(STEPS.iter().copied().find(|s| *s > z + 0.001).unwrap_or(8.0));
                        }
                    });
                });
            } else {
                ui.painter().text(area.center(), Align2::CENTER_CENTER, "Preparing preview…", egui::FontId::proportional(13.0), Color32::from_gray(150));
            }
        });

        // ---- right: settings
        let section = |ui: &mut egui::Ui, title: &str, add: &mut dyn FnMut(&mut egui::Ui)| {
            egui::Frame::none()
                .fill(Color32::from_gray(58))
                .stroke(egui::Stroke::new(1.0, Color32::from_gray(80)))
                .rounding(3.0)
                .inner_margin(egui::Margin::symmetric(14.0, 10.0))
                .show(ui, |ui| {
                    ui.set_width(right_w - 30.0);
                    ui.label(RichText::new(title).size(13.0).color(Color32::from_gray(235)));
                    ui.add_space(6.0);
                    add(ui);
                });
            ui.add_space(8.0);
        };
        let active = self.active.min(self.items.len().saturating_sub(1));
        let base = self.items.get(active).map_or((1, 1), |i| (i.w.max(1), i.h.max(1)));
        let mut dims = self.items.get(active).map_or((0, 0), |i| i.custom.unwrap_or_else(|| scaled(i.w, i.h, scale)));
        let was = dims;
        let mut new_scale: Option<usize> = None;
        let custom_now = self.items.get(active).map_or(false, |i| i.custom.is_some());
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(right), |ui| {
            egui::ScrollArea::vertical().id_salt("export_right").auto_shrink([false, false]).show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                section(ui, "File Settings", &mut |ui| {
                    egui::Grid::new("fs").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                        ui.label(RichText::new("Format:").size(13.0).color(Color32::from_gray(200)));
                        egui::ComboBox::from_id_salt("fmt").width(130.0).selected_text(self.format.label()).show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.format, Fmt::Png, "PNG");
                            ui.selectable_value(&mut self.format, Fmt::Jpg, "JPG");
                        });
                        ui.end_row();
                    });
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        ui.add_space(70.0);
                        // JPG can't hold transparency: the box is off and greyed out, the picture goes over white.
                        let png = self.format == Fmt::Png;
                        let mut shown = self.transparent && png;
                        let r = ui.add_enabled(png, egui::Checkbox::new(&mut shown, RichText::new("Transparency").size(13.0).color(Color32::from_gray(235))));
                        if png && r.changed() {
                            self.transparent = shown;
                        }
                        if !png {
                            r.on_hover_text("JPG doesn't support transparency");
                        }
                    });
                });
                section(ui, "Image Size", &mut |ui| {
                    egui::Grid::new("is").num_columns(3).spacing([10.0, 8.0]).show(ui, |ui| {
                        ui.label(RichText::new("Width:").size(13.0).color(Color32::from_gray(200)));
                        ui.add_sized([118.0, 26.0], egui::DragValue::new(&mut dims.0).range(1..=30000).speed(1.0));
                        ui.label(RichText::new("px").size(12.5).color(Color32::from_gray(190)));
                        ui.end_row();
                        ui.label(RichText::new("Height:").size(13.0).color(Color32::from_gray(200)));
                        ui.add_sized([118.0, 26.0], egui::DragValue::new(&mut dims.1).range(1..=30000).speed(1.0));
                        ui.label(RichText::new("px").size(12.5).color(Color32::from_gray(190)));
                        ui.end_row();
                        ui.label(RichText::new("Scale:").size(13.0).color(Color32::from_gray(200)));
                        egui::ComboBox::from_id_salt("export_scale")
                            .width(118.0)
                            .selected_text(if custom_now { "Custom" } else { SCALES[self.scale].1 })
                            .show_ui(ui, |ui| {
                                for (n, (_, text)) in SCALES.iter().enumerate() {
                                    if ui.selectable_label(!custom_now && self.scale == n, *text).clicked() {
                                        new_scale = Some(n);
                                    }
                                }
                            });
                        ui.end_row();
                    });
                });
                section(ui, "Canvas Size", &mut |ui| {
                    egui::Grid::new("cs").num_columns(3).spacing([10.0, 8.0]).show(ui, |ui| {
                        for (label, v) in [("Width:", base.0), ("Height:", base.1)] {
                            ui.label(RichText::new(label).size(13.0).color(Color32::from_gray(200)));
                            ui.add_enabled(false, egui::TextEdit::singleline(&mut v.to_string()).desired_width(104.0).margin(vec2(8.0, 5.0)));
                            ui.label(RichText::new("px").size(12.5).color(Color32::from_gray(190)));
                            ui.end_row();
                        }
                    });
                    ui.add_space(4.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_enabled(false, egui::Button::new("Reset").min_size(vec2(64.0, 24.0)));
                    });
                });
            });
        });
        // A typed width or height: the other one follows (same proportions) and the scale becomes "Custom".
        if dims != was {
            let (w, h) = if dims.0 != was.0 {
                (dims.0, ((dims.0 as f64 * base.1 as f64 / base.0 as f64).round() as u32).max(1))
            } else {
                (((dims.1 as f64 * base.0 as f64 / base.1 as f64).round() as u32).max(1), dims.1)
            };
            if let Some(it) = self.items.get_mut(active) {
                it.custom = Some((w.clamp(1, 30000), h.clamp(1, 30000)));
            }
        }
        if let Some(n) = new_scale {
            self.scale = n;
            for it in &mut self.items {
                it.custom = None;
            }
        }

        // ---- footer
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(foot), |ui| {
            ui.horizontal_centered(|ui| {
                let n = self.items.iter().filter(|i| i.checked).count();
                ui.label(RichText::new(if n == 1 { format!("1 {} file", fmt.label()) } else { format!("{n} {} files", fmt.label()) }).size(12.5).color(Color32::from_gray(170)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    let export = egui::Button::new(RichText::new("Export").size(14.0).strong().color(Color32::WHITE)).fill(Color32::from_rgb(20, 115, 230)).rounding(16.0).min_size(vec2(96.0, 32.0));
                    if ui.add_enabled(n > 0, export).clicked() {
                        self.start(&ctx);
                    }
                    let cancel = egui::Button::new(RichText::new("Cancel").size(14.0).strong().color(Color32::WHITE)).fill(Color32::TRANSPARENT).stroke(egui::Stroke::new(1.5, Color32::from_gray(235))).rounding(16.0).min_size(vec2(88.0, 32.0));
                    if ui.add(cancel).clicked() {
                        *outcome = Outcome::Close;
                    }
                });
            });
        });
    }
}

/// A locked number box with its unit, like Photoshop's (the size only changes through the scale).
fn field(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(RichText::new(label).size(13.0).color(Color32::from_gray(200)));
    ui.add_enabled(false, egui::TextEdit::singleline(&mut value.to_string()).desired_width(118.0).margin(vec2(8.0, 5.0)));
    ui.label(RichText::new("px").size(12.5).color(Color32::from_gray(190)));
    ui.end_row();
}

fn scaled(w: u32, h: u32, scale: f32) -> (u32, u32) {
    (((w as f32 * scale).round() as u32).max(1), ((h as f32 * scale).round() as u32).max(1))
}

fn checker(ui: &egui::Ui, rect: Rect) {
    let p = ui.painter().with_clip_rect(rect);
    let s = 10.0;
    let (cols, rows) = ((rect.width() / s).ceil() as i32, (rect.height() / s).ceil() as i32);
    for y in 0..rows {
        for x in 0..cols {
            let c = if (x + y) % 2 == 0 { Color32::from_gray(70) } else { Color32::from_gray(90) };
            p.rect_filled(Rect::from_min_size(rect.min + vec2(x as f32 * s, y as f32 * s), vec2(s, s)), 0.0, c);
        }
    }
}

// ------------------------------------------------------------------------------------------
// Rendering and saving (background thread)
// ------------------------------------------------------------------------------------------

fn preview_of(doc: &Doc, cur: &[bool], layer: usize) -> Option<egui::ColorImage> {
    let (vis, keep) = export_vis(&doc.layers, cur, &[layer]);
    let bx = layer_box(&doc.layers, layer, doc.w, doc.h)?;
    let step = (doc.w.max(doc.h) / 700 + 1) as i32;
    let stack = Stack::build_with(&doc.path, Some(step), Some(&keep)).ok()?;
    let flat = stack.render(&vis).crop(stack.step, bx);
    if flat.w == 0 || flat.h == 0 {
        return None;
    }
    Some(egui::ColorImage::from_rgba_unmultiplied([flat.w, flat.h], &flat.rgba))
}

/// Full-size picture of one item (straight RGBA).
fn render_item(doc: &Doc, cur: &[bool], orig: &[bool], layer: Option<usize>) -> Result<Flat, String> {
    match layer {
        Some(i) => {
            let (vis, keep) = export_vis(&doc.layers, cur, &[i]);
            let bx = layer_box(&doc.layers, i, doc.w, doc.h).ok_or("This layer is empty")?;
            let stack = Stack::build_with(&doc.path, Some(1), Some(&keep))?;
            Ok(stack.render(&vis).crop(1, bx))
        }
        None => {
            if cur == orig {
                // Nothing toggled: Photoshop's own flattened picture is exact (effects included).
                if let Ok(file) = std::fs::File::open(&doc.path) {
                    let mut r = std::io::BufReader::with_capacity(256 * 1024, file);
                    if let Ok(info) = photoshop::parse(&mut r) {
                        if let Ok(c) = photoshop::decode_composite(&mut r, &info, 1 << 20) {
                            if c.step == 1 && !c.uniform && c.rgba.len() == c.width as usize * c.height as usize * 4 {
                                return Ok(Flat { w: c.width as usize, h: c.height as usize, rgba: c.rgba });
                            }
                        }
                    }
                }
            }
            let stack = Stack::build_with(&doc.path, Some(1), None)?;
            Ok(stack.render(cur))
        }
    }
}

fn finish(flat: Flat, target: (u32, u32), transparent: bool) -> Result<(u32, u32, Vec<u8>, bool), String> {
    let (mut w, mut h, mut rgba) = (flat.w as u32, flat.h as u32, flat.rgba);
    if target != (w, h) {
        let (nw, nh) = target;
        // Resize with premultiplied alpha, so transparent edges don't get a dark / light halo.
        for p in rgba.chunks_exact_mut(4) {
            let a = p[3] as u32;
            for c in &mut p[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
        let img = image::RgbaImage::from_raw(w, h, rgba).ok_or("Bad picture size")?;
        let img = image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Lanczos3);
        rgba = img.into_raw();
        for p in rgba.chunks_exact_mut(4) {
            let a = p[3] as u32;
            if a > 0 && a < 255 {
                for c in &mut p[..3] {
                    *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
        w = nw;
        h = nh;
    }
    if !transparent {
        // Over white, like Photoshop's export without transparency.
        for p in rgba.chunks_exact_mut(4) {
            let a = p[3] as u32;
            for c in &mut p[..3] {
                *c = ((*c as u32 * a + 255 * (255 - a) + 127) / 255) as u8;
            }
            p[3] = 255;
        }
    }
    Ok((w, h, rgba, transparent))
}

fn save(path: &Path, w: u32, h: u32, rgba: Vec<u8>, transparent: bool, fmt: Fmt) -> Result<(), String> {
    if fmt == Fmt::Png && transparent {
        image::save_buffer(path, &rgba, w, h, image::ColorType::Rgba8).map_err(|e| e.to_string())
    } else {
        // JPG has no transparency (finish() already put the picture over white); PNG without it is plain RGB.
        let rgb: Vec<u8> = rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        image::save_buffer(path, &rgb, w, h, image::ColorType::Rgb8).map_err(|e| e.to_string())
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    doc: &Doc,
    cur: &[bool],
    orig: &[bool],
    items: &[Item],
    scale: f32,
    transparent: bool,
    fmt: Fmt,
    progress: &AtomicUsize,
    ctx: &egui::Context,
) -> Result<String, String> {
    // Where to: one file -> "Save as" box; several -> a folder.
    let start_dir = doc.path.parent().map(Path::to_path_buf);
    let mut targets: Vec<PathBuf> = Vec::new();
    if items.len() == 1 {
        let mut d = rfd::FileDialog::new().set_title("Export As").set_file_name(format!("{}.{}", file_stem(&items[0].name), fmt.ext())).add_filter(fmt.label(), &[fmt.ext()]);
        if let Some(dir) = &start_dir {
            d = d.set_directory(dir);
        }
        match d.save_file() {
            Some(mut p) => {
                if p.extension().is_none() {
                    p.set_extension(fmt.ext());
                }
                targets.push(p);
            }
            None => return Ok("Cancelled".into()),
        }
    } else {
        let mut d = rfd::FileDialog::new().set_title("Choose a folder for the exported layers");
        if let Some(dir) = &start_dir {
            d = d.set_directory(dir);
        }
        let Some(dir) = d.pick_folder() else { return Ok("Cancelled".into()) };
        let mut used = std::collections::HashSet::new();
        for it in items {
            let stem = file_stem(&it.name);
            let mut name = format!("{stem}.{}", fmt.ext());
            let mut n = 2;
            while used.contains(&name.to_lowercase()) {
                name = format!("{stem} {n}.{}", fmt.ext());
                n += 1;
            }
            used.insert(name.to_lowercase());
            targets.push(dir.join(name));
        }
    }
    let mut saved = 0;
    for (it, target) in items.iter().zip(&targets) {
        let flat = render_item(doc, cur, orig, it.layer)?;
        let target_size = it.custom.unwrap_or_else(|| scaled(flat.w as u32, flat.h as u32, scale));
        let (w, h, rgba, tr) = finish(flat, target_size, transparent)?;
        save(target, w, h, rgba, tr, fmt)?;
        saved += 1;
        progress.store(saved, Ordering::Relaxed);
        ctx.request_repaint();
    }
    let place = targets.first().and_then(|p| p.parent()).map(|p| p.display().to_string()).unwrap_or_default();
    Ok(if saved == 1 {
        format!("Saved {}", targets[0].display())
    } else {
        format!("Saved {saved} {} files to {place}", fmt.label())
    })
}
