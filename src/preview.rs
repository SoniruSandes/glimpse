//! The preview window shell: our own title bar (pin, minimise, maximise, close), resize handles,
//! status bar, close behaviour. What goes inside lives in content.rs.
//!
//! The window is always undecorated. Pinning only changes behaviour (not always-on-top, stays open,
//! resizable); it never switches native window decorations at runtime.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use eframe::egui::{self, vec2, Align2, Color32, CursorIcon, FontId, Margin, RichText, Sense, Stroke, Vec2};

use crate::{
    appinfo,
    content::{self, Pane},
    icons,
    media::WindowHint,
    theme, window,
};

pub struct Options {
    pub path: PathBuf,
    /// Settings: start pinned (stays open when you click away; Space / Esc / X close it).
    pub always_pin: bool,
    /// The file was reached through a .lnk shortcut: show where it really is.
    pub via_shortcut: bool,
    /// Tray setting "Hide status bar": no data line under the content, only the title bar above.
    pub hide_status_bar: bool,
}

pub fn run(mut options: Options) {
    window::set_sticky(options.always_pin);
    // Started by hand (not by the tray)? Still honour the tray setting.
    crate::settings::load();
    options.hide_status_bar |= crate::settings::hide_status_bar();

    // A .lnk opened directly previews what it points to.
    let is_lnk = options.path.extension().map(|e| e.eq_ignore_ascii_case("lnk")).unwrap_or(false);
    if is_lnk {
        if let Some(target) = crate::shortcut::target(&options.path).filter(|t| t.exists()) {
            options.path = target;
            options.via_shortcut = true;
        }
    }
    appinfo::set_via_shortcut(options.via_shortcut);

    // A program gets the small info card (650 x 300); everything else the big window.
    let is_app = options
        .path
        .extension()
        .map(|e| appinfo::APP_EXTS.contains(&e.to_string_lossy().to_ascii_lowercase().as_str()))
        .unwrap_or(false);
    // A folder opens as a small card (like macOS Quick Look) unless the tray says "straight into the folder view".
    let is_folder_card = (options.path.is_dir() || crate::archive::card_kind(&options.path).is_some()) && !crate::settings::direct_folder();
    let (size, min_size) = if is_app {
        (appinfo::WINDOW_SIZE, [420.0, 240.0])
    } else if is_folder_card {
        ([480.0, 420.0], [360.0, 320.0])
    } else {
        ([1100.0, 720.0], [520.0, 360.0])
    };

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size(size)
        .with_min_inner_size(min_size)
        .with_decorations(false)
        .with_title("Quick Look");
    // Linux: needed for rounded corners (Windows 11 rounds the window itself).
    if cfg!(target_os = "linux") {
        viewport = viewport.with_transparent(true);
    }
    // icons/window.png: the icon of the running window (taskbar button, Alt+Tab).
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    if !options.always_pin {
        viewport = viewport.with_always_on_top();
    }
    // depth_buffer: the 3D model preview needs one (egui itself doesn't).
    let native = eframe::NativeOptions { viewport, centered: true, depth_buffer: 24, ..Default::default() };
    window::start_watchdog();
    let _ = eframe::run_native(
        "Quick Look",
        native,
        Box::new(move |cc| Ok(Box::new(PreviewApp::new(cc, options)))),
    );
    // Don't rely on normal teardown (worker threads, GPU context, libmpv): end the process now.
    window::fast_exit();
}

/// What the title bar and status bar currently show.
struct Info {
    title: String,
    type_label: String,
    size_text: String,
}

struct PreviewApp {
    info: Info,
    real_path: Option<String>,
    always_pin: bool,
    pane: Pane,
    pinned: bool,
    /// "Stays on Top" (title-bar right-click menu, pinned windows only): this window only, never saved.
    stay_on_top: bool,
    /// Full screen (videos only): F11 or the status bar button. Entering it pins the window.
    fullscreen: bool,
    fs_hint_until: Option<Instant>,
    /// The keep-awake request is currently on.
    awake: bool,
    had_focus: bool,
    asked_focus: bool,
    /// A file dialog (3D texture picker) was open: don't close on lost focus while it is, or just after.
    was_modal: bool,
    modal_until: Option<Instant>,
    applied_hint: Option<(u8, i32, i32)>,
    hide_status_bar: bool,
    /// The layers panel was open in the last frame.
    inspector_was_open: bool,
    /// The F1 shortcut sheet is showing.
    help_open: bool,
    /// "Open with Photoshop 2026": the program and its name, when the file is a Photoshop document and one is installed.
    open_with: Option<(PathBuf, String)>,
    file_path: PathBuf,
    /// Taskbar button: only a pinned window has one. `None` until it has been applied.
    taskbar_shown: Option<bool>,
    frames: u32,
    /// When the touchpad / wheel last moved the content (keeps frames coming until the glide has ended).
    last_scroll: Option<Instant>,
    #[cfg(windows)]
    corners_done: bool,
}

fn type_label_of(name: &str) -> String {
    std::path::Path::new(name)
        .extension()
        .map(|e| e.to_string_lossy().to_uppercase())
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "FILE".to_string())
}

impl PreviewApp {
    fn new(cc: &eframe::CreationContext<'_>, options: Options) -> Self {
        // CJK fonts cost tens of MB: for plain text they load only if the text has CJK characters (see load_text);
        // every other kind of file (and a CJK file name) loads them in the background right away, as before.
        let eager_fonts = !theme::is_plain_text_path(&options.path)
            || theme::needs_cjk(&options.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        theme::install(&cc.egui_ctx, eager_fonts);
        // Ctrl +/- would scale the whole UI; we use those keys for image zoom instead.
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);

        let path = options.path;
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let (type_label, size_text) = match std::fs::metadata(&path) {
            Ok(m) if m.is_dir() => ("FOLDER".to_string(), String::new()),
            Ok(m) => (type_label_of(&title), content::human_size(m.len())),
            Err(_) => ("FILE".to_string(), String::new()),
        };
        let real_path = options.via_shortcut.then(|| path.display().to_string());

        if options.always_pin {
            window::set_pinned(true, false);
        }

        let open_with = crate::openwith::for_file(&path);
        let file_path = path.clone();
        let ctx = cc.egui_ctx.clone();
        let pane = Pane::spawn(&cc.egui_ctx, move || content::load_top(&path, &ctx));

        Self {
            info: Info { title, type_label, size_text },
            real_path,
            always_pin: options.always_pin,
            pane,
            pinned: options.always_pin,
            stay_on_top: false,
            fullscreen: false,
            fs_hint_until: None,
            awake: false,
            had_focus: false,
            asked_focus: false,
            was_modal: false,
            modal_until: None,
            applied_hint: None,
            hide_status_bar: options.hide_status_bar,
            help_open: false,
            inspector_was_open: false,
            open_with,
            file_path,
            taskbar_shown: None,
            frames: 0,
            last_scroll: None,
            #[cfg(windows)]
            corners_done: false,
        }
    }

    /// Pinned: not always-on-top, stays open when you click away, resizable.
    fn toggle_pin(&mut self, ctx: &egui::Context) {
        self.pinned = !self.pinned;
        // Unpinning goes back to the normal always-on-top preview, so "Stays on Top" is over.
        if !self.pinned {
            self.stay_on_top = false;
        }
        // A hand-pinned window is left alone when the next preview opens; an "always pin" one is replaced.
        window::set_pinned(self.pinned, !self.always_pin);
        self.apply_window_level(ctx);
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(if self.pinned {
            self.info.title.clone()
        } else {
            "Quick Look".to_string()
        }));
    }

    /// Full screen for a video. Entering it pins the window (it must not close when it loses focus).
    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        if on == self.fullscreen {
            return;
        }
        if on && !self.pinned {
            self.toggle_pin(ctx);
        }
        self.fullscreen = on;
        self.fs_hint_until = on.then(|| Instant::now() + Duration::from_millis(3000));
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    /// Always on top while unpinned (a normal preview) or while a pinned window has "Stays on Top" ticked.
    fn apply_window_level(&self, ctx: &egui::Context) {
        let on_top = !self.pinned || self.stay_on_top;
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if on_top {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        }));
    }

    /// Audio gets a compact player window; video gets a window with the picture's shape (no black bars).
    fn apply_window_hint(&mut self, ctx: &egui::Context, maximized: bool) {
        let Some(hint) = self.pane.content.window_hint() else { return };
        let key = match hint {
            WindowHint::Audio => (0u8, 0, 0),
            WindowHint::Mini => (2u8, 0, 0),
            WindowHint::Video { w, h, .. } => (1u8, w as i32, h as i32),
            WindowHint::FolderCard => (3u8, 0, 0),
            WindowHint::Browser => (4u8, 0, 0),
        };
        if self.applied_hint == Some(key) || maximized {
            return;
        }
        self.applied_hint = Some(key);

        let monitor = ctx.input(|i| i.viewport().monitor_size).unwrap_or(vec2(1920.0, 1080.0));
        let size = match hint {
            // Title bar + cover (150) + controls, plus the status bar when there is one: no empty band at the bottom.
            WindowHint::Audio => {
                let status = if self.hide_status_bar || self.pane.content.hides_status_bar() { theme::FRAME } else { theme::STATUS_HEIGHT };
                vec2(630.0, theme::TITLE_HEIGHT + 250.0 + status)
            }
            WindowHint::Mini => vec2(400.0, 126.0),
            WindowHint::FolderCard => vec2(480.0, 420.0),
            WindowHint::Browser => vec2(1100.0, 720.0).min(monitor * 0.92),
            WindowHint::Video { w, h, extra_w } => {
                // The window around the picture: the thin frame, title bar, status bar.
                let bottom = if self.hide_status_bar { theme::FRAME } else { theme::STATUS_HEIGHT };
                let chrome = vec2(2.0 * theme::FRAME + extra_w, theme::TITLE_HEIGHT + bottom);
                let room = vec2(monitor.x * 0.85 - chrome.x, monitor.y * 0.85 - chrome.y);
                let fit = (room.x / w).min(room.y / h);
                let scale = fit.min(1.0).max((640.0 / w).min(fit)); // up to native size, at least ~640 wide
                vec2(w * scale + chrome.x, h * scale + chrome.y)
            }
        };
        // The players are smaller than the usual minimum size: lower it first, or the window stays too big.
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(size.min(vec2(520.0, 360.0))));
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        let position = match hint {
            // The mini player sits in the bottom right corner, just above the taskbar.
            WindowHint::Mini => {
                let ppp = ctx.pixels_per_point();
                let (right, bottom) = window::work_area()
                    .map(|(_, _, r, b)| (r as f32 / ppp, b as f32 / ppp))
                    .unwrap_or((monitor.x, monitor.y - 48.0));
                egui::pos2((right - size.x - 14.0).max(0.0), (bottom - size.y - 14.0).max(0.0))
            }
            _ => egui::pos2(((monitor.x - size.x) / 2.0).max(0.0), ((monitor.y - size.y) / 2.0).max(0.0)),
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(position));
    }

    /// The small player for a sound file: pinned (so it stays), tiny, bottom right of the screen.
    fn enter_mini(&mut self, ctx: &egui::Context) {
        self.pane.content.set_mini(true);
        if !self.pinned {
            self.toggle_pin(ctx);
        }
    }

    fn title_bar(&mut self, ctx: &egui::Context, maximized: bool) {
        egui::TopBottomPanel::top("header")
            .exact_height(theme::TITLE_HEIGHT)
            .show_separator_line(false)
            .frame(egui::Frame::none().fill(theme::BAR_FILL).rounding(corners(maximized, true, false)).inner_margin(Margin { left: 8.0, right: 0.0, top: 0.0, bottom: 0.0 }))
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let audio = self.pane.content.is_audio();
                    let inspector = self.pane.content.inspector();
                    let pdf_thumbs = self.pane.content.pdf_thumbs();
                    let can_export = self.pane.content.can_export();
                    // Minimise / maximise / close sit in the corner; the other icon buttons go just left of them.
                    // A sound player has nothing to gain from a big window: no maximise button.
                    let window_buttons = 1 + if self.pinned { if audio { 1 } else { 2 } } else { 0 };
                    let window_width = window_buttons as f32 * theme::WINDOW_BUTTON_WIDTH;
                    let buttons = 1.0
                        + if pdf_thumbs.is_some() { 1.0 } else { 0.0 }
                        + if audio { 1.0 } else { 0.0 }; // pin, plus the mini player for sound
                    // "Open with Photoshop 2026" is a text button: about 7 px per letter plus padding.
                    let open_label = self.open_with.as_ref().map(|(_, name)| format!("Open with {name}"));
                    let open_width = open_label.as_ref().map_or(0.0, |l| l.chars().count() as f32 * 6.6 + 22.0);
                    // Layers, "Open with" and "Export as" move into a menu in a narrow window, so that the title,
                    // pin and close are always there.
                    let free = ui.available_width() - buttons * 32.0 - window_width - 6.0;
                    let fit = bar_fit(
                        ctx.screen_rect().width(),
                        free,
                        [inspector.map(|_| 32.0), open_label.as_ref().map(|_| open_width + 10.0), can_export.then_some(86.0)],
                    );
                    let drag_width = (free - fit.width).max(10.0);
                    let (rect, response) = ui.allocate_exact_size(vec2(drag_width, 28.0), Sense::click_and_drag());
                    let shown_title = theme::word_fit(ui, &self.info.title, FontId::proportional(13.5), (rect.width() - 16.0).max(20.0), 1);
                    ui.painter().with_clip_rect(rect).text(
                        rect.left_center() + vec2(8.0, 0.0),
                        Align2::LEFT_CENTER,
                        &shown_title,
                        FontId::proportional(13.5),
                        Color32::from_gray(235),
                    );
                    if response.drag_started() && !maximized {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                    if response.double_clicked() && self.pinned && !audio {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                    }
                    // Right-click on the title bar of a pinned window: keep it above all other windows (e.g. a
                    // tutorial video to follow along). Only for this window; closing it forgets the choice.
                    if self.pinned {
                        let mut top = self.stay_on_top;
                        response.context_menu(|ui| {
                            if ui.checkbox(&mut top, "Stays on Top").clicked() {
                                ui.close_menu();
                            }
                        });
                        if top != self.stay_on_top {
                            self.stay_on_top = top;
                            self.apply_window_level(ctx);
                        }
                    }

                    let mut open_with_clicked = false;
                    let mut export_clicked = false;
                    let mut layers_clicked = false;
                    if let Some(label) = open_label.as_ref().filter(|_| fit.inline[1]) {
                        let button = egui::Button::new(RichText::new(label).size(12.5).color(Color32::from_gray(235)))
                            .rounding(theme::BUTTON_RADIUS)
                            .min_size(vec2(open_width - 6.0, 24.0));
                        open_with_clicked = ui.add(button).on_hover_text("Open this file in the program and close the preview").clicked();
                        ui.add_space(10.0); // a gap between the button and the icons next to it
                    }
                    if can_export && fit.inline[2] {
                        if ui.add(egui::Button::new(RichText::new("Export as").size(12.5).color(Color32::from_gray(235))).rounding(theme::BUTTON_RADIUS).min_size(vec2(78.0, 24.0))).on_hover_text("Export the whole picture as PNG (as shown now: layers you switched off stay hidden). Nothing is saved to the file").clicked() {
                            export_clicked = true;
                        }
                        ui.add_space(6.0);
                    }
                    if let Some(open) = pdf_thumbs {
                        if theme::icon_button(ui, icons::LIST, "Page thumbnails (T)", open, true).clicked() {
                            self.pane.content.toggle_pdf_thumbs();
                        }
                    }
                    if let Some(open) = inspector.filter(|_| fit.inline[0]) {
                        layers_clicked = theme::icon_button(ui, icons::LIST_BULLETS, "Show / hide the Inspector (L)", open, true).clicked();
                    }
                    if fit.menu {
                        let id = ui.make_persistent_id("title_bar_more");
                        let open = ui.memory(|m| m.is_popup_open(id));
                        let more = theme::icon_button(ui, icons::CARET_DOWN, "More", open, true);
                        if more.clicked() {
                            ui.memory_mut(|m| m.toggle_popup(id));
                        }
                        egui::popup_below_widget(ui, id, &more, egui::PopupCloseBehavior::CloseOnClick, |ui| {
                            ui.set_min_width(210.0);
                            if let Some(open) = inspector.filter(|_| !fit.inline[0]) {
                                layers_clicked |= ui.selectable_label(open, "Layers / Inspector  (L)").clicked();
                            }
                            if let Some(label) = open_label.as_ref().filter(|_| !fit.inline[1]) {
                                open_with_clicked |= ui.selectable_label(false, label).clicked();
                            }
                            if can_export && !fit.inline[2] {
                                export_clicked |= ui.selectable_label(false, "Export as...").clicked();
                            }
                        });
                    }
                    if layers_clicked {
                        self.pane.content.toggle_inspector();
                    }
                    if export_clicked {
                        self.pane.content.open_export(ctx);
                    }
                    if open_with_clicked {
                        if let Some((exe, _)) = &self.open_with {
                            if std::process::Command::new(exe).arg(&self.file_path).spawn().is_ok() {
                                window::fast_exit();
                            }
                        }
                    }
                    if audio && theme::icon_button(ui, icons::ARROW_SQUARE_IN, "Mini player", false, true).clicked() {
                        self.enter_mini(ctx);
                    }
                    let pin_tip = if self.pinned { "Unpin (P)" } else { "Pin window (P)" };
                    if theme::icon_button(ui, icons::PUSH_PIN, pin_tip, self.pinned, true).clicked() {
                        self.toggle_pin(ctx);
                    }
                    // Flush with the top and right edges, so flinging the pointer into the corner hits Close.
                    let edge = ui.max_rect().right();
                    let slot = |from_right: usize| {
                        let right = edge - from_right as f32 * theme::WINDOW_BUTTON_WIDTH;
                        egui::Rect::from_min_max(egui::pos2(right - theme::WINDOW_BUTTON_WIDTH, 0.0), egui::pos2(right, theme::TITLE_HEIGHT))
                    };
                    let corner = if maximized { 0.0 } else { theme::WINDOW_RADIUS };
                    ui.set_clip_rect(ctx.screen_rect());
                    if theme::window_button(ui, slot(0), icons::X, "Close", corner).clicked() {
                        window::fast_exit();
                    }
                    if self.pinned {
                        if !audio {
                            let (glyph, tip) = if maximized { (icons::COPY_SIMPLE, "Restore") } else { (icons::SQUARE, "Maximise") };
                            if theme::window_button(ui, slot(1), glyph, tip, 0.0).clicked() {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                            }
                        }
                        if theme::window_button(ui, slot(window_buttons - 1), icons::MINUS, "Minimise", 0.0).clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                    }
                });
            });
    }

    fn status_bar(&mut self, ctx: &egui::Context, maximized: bool) {
        let chips = self.pane.content.chips();
        egui::TopBottomPanel::bottom("footer")
            .exact_height(theme::STATUS_HEIGHT)
            .show_separator_line(false)
            .frame(egui::Frame::none().fill(theme::BAR_FILL).rounding(corners(maximized, false, true)).inner_margin(Margin::symmetric(12.0, 2.0)))
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.spacing_mut().button_padding = vec2(10.0, 3.0);
                    // Right end first: actions of the current content (e.g. the 3D "Textures" menu).
                    // Everything else fills the space that is left, on the left.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.pane.content.footer_ui(ui);
                    if self.pane.content.is_video() {
                        use egui::text::{LayoutJob, TextFormat};
                        let gray = Color32::from_gray(215);
                        let mut job = LayoutJob::default();
                        job.append(icons::ARROWS_OUT, 0.0, TextFormat {
                            font_id: FontId::new(14.0, theme::icon_family()),
                            color: gray,
                            valign: egui::Align::Center,
                            ..Default::default()
                        });
                        job.append("  Full screen", 0.0, TextFormat {
                            font_id: FontId::proportional(12.5),
                            color: gray,
                            valign: egui::Align::Center,
                            ..Default::default()
                        });
                        let button = egui::Button::new(job).fill(Color32::from_white_alpha(10));
                        if ui.add(button).on_hover_text("Full screen (F11)").clicked() {
                            self.set_fullscreen(ui.ctx(), true);
                        }
                        // Audio track and subtitle menus (left of the Full screen button).
                        if let Some(media) = self.pane.content.media_mut() {
                            media.track_buttons(ui);
                        }
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(RichText::new(&self.info.type_label).size(12.5).strong().color(Color32::from_gray(230)));
                    for chip in &chips {
                        ui.add_space(8.0);
                        ui.label(theme::icon_text(chip.icon, 14.0).color(Color32::from_gray(150)));
                        ui.label(RichText::new(&chip.text).size(12.5).color(Color32::from_gray(215)));
                    }
                    if !self.info.size_text.is_empty() {
                        ui.add_space(8.0);
                        ui.label(theme::icon_text(icons::FLOPPY_DISK, 14.0).color(Color32::from_gray(150)));
                        ui.label(RichText::new(&self.info.size_text).size(12.5).color(Color32::from_gray(215)));
                    }
                    // Opened through a shortcut: show the real location.
                    if let Some(real) = &self.real_path {
                        ui.add_space(8.0);
                        ui.label(theme::icon_text(icons::LINK_SIMPLE, 14.0).color(Color32::from_gray(150)));
                        ui.add(
                            egui::Label::new(RichText::new(real).size(12.5).color(Color32::from_gray(215)))
                                .wrap_mode(egui::TextWrapMode::Truncate),
                        )
                        .on_hover_text(real);
                    }
                    });
                    });
                });
            });
    }
}

impl eframe::App for PreviewApp {
    /// Linux: the window is transparent outside our rounded corners.
    #[cfg(target_os = "linux")]
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Windows: the web view is a child window of this window; the watchdog watches it too.
        #[cfg(windows)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = frame.window_handle() {
                if let RawWindowHandle::Win32(h) = handle.as_raw() {
                    window::set_window(h.hwnd.get());
                    if !self.corners_done {
                        window::round_corners(h.hwnd.get());
                        self.corners_done = true;
                    }
                }
            }
        }
        #[cfg(not(windows))]
        let _ = frame;

        if ctx.input(|i| i.viewport().close_requested()) {
            window::fast_exit();
        }
        // The graphics card's texture limit is the one cap "No memory limit" can't lift (see limits.rs).
        crate::limits::set_gpu_max_side(ctx.input(|i| i.max_texture_side) as u32);

        // A pinned window that is playing a video keeps the screen on and the computer awake (like a video player
        // or a meeting app); released when paused, ended, unpinned or closed.
        let awake = self.pinned && self.pane.content.playing_video();
        if awake != self.awake {
            self.awake = awake;
            window::keep_awake(awake);
        }

        // Taskbar button only while pinned. The shell creates the button when the window is first shown, so the
        // call is repeated a few times early on, and again whenever the pin state changes.
        self.frames = self.frames.saturating_add(1);
        if self.taskbar_shown != Some(self.pinned) || matches!(self.frames, 3 | 10 | 30) {
            window::set_taskbar(self.pinned);
            if window::window_hwnd_known() {
                self.taskbar_shown = Some(self.pinned);
            }
        }

        // Touchpad / wheel scrolling: egui spreads a scroll over several frames, but only asks for the next frame
        // while it still sees movement. A gesture that pauses between two touchpad events could stop the glide
        // half-way ("stuck until I scroll again"). Keep frames coming for a moment after any scroll input.
        let scrolling = ctx.input(|i| i.raw_scroll_delta != Vec2::ZERO || i.smooth_scroll_delta != Vec2::ZERO);
        if scrolling {
            self.last_scroll = Some(Instant::now());
        }
        if self.last_scroll.map_or(false, |t| t.elapsed() < Duration::from_millis(400)) {
            ctx.request_repaint();
        }

        if !self.asked_focus {
            self.asked_focus = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        let typing = ctx.wants_keyboard_input(); // e.g. the PDF password box
        // Full screen (videos): F11 toggles, Esc leaves it. `fs_before` keeps that Esc from also closing the window.
        let fs_before = self.fullscreen;
        let is_video = self.pane.content.is_video();
        if self.fullscreen && !is_video {
            self.set_fullscreen(ctx, false);
        } else if is_video && !typing && ctx.input(|i| i.key_pressed(egui::Key::F11)) {
            self.set_fullscreen(ctx, !self.fullscreen);
        } else if self.fullscreen && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.set_fullscreen(ctx, false);
        }
        if !typing && ctx.input(|i| i.key_pressed(egui::Key::P)) {
            self.toggle_pin(ctx);
        }

        // F1: the shortcuts of this file. F2: the status bar, remembered for the next previews too.
        if ctx.input(|i| i.key_pressed(egui::Key::F1)) {
            if self.pane.content.is_mini() {
                self.pane.content.set_mini(false); // no room in the tiny player
                self.help_open = true;
            } else if !self.pane.content.toggle_model_help() {
                self.help_open = !self.help_open;
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::F2)) && !self.fullscreen && !self.pane.content.is_mini() && !self.pane.content.hides_status_bar() {
            self.hide_status_bar = !self.hide_status_bar;
            crate::settings::set_hide_status_bar(self.hide_status_bar);
            // The audio player is sized to its content: size it again, or an empty band is left behind.
            if matches!(self.pane.content.window_hint(), Some(WindowHint::Audio)) {
                self.applied_hint = None;
            }
        }
        // Esc first closes the sheet, not the window.
        let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let closed_help = escape && (ctx.memory(|m| m.any_popup_open()) || std::mem::take(&mut self.help_open) || self.pane.content.close_model_help());

        // Clicking away closes an unpinned preview. We poll rather than wait for a focus event:
        // a child window (the web view) can take focus without the window ever reporting that it lost it.
        let focus_state = own_focus_state(ctx);
        if focus_state == Some(true) {
            self.had_focus = true;
        }
        // A native file dialog (texture picker) takes the focus: that is not "clicking away". While it is open the
        // window also steps down from always-on-top so the dialog can't hide behind it, and afterwards it takes
        // the focus back.
        let modal = self.pane.content.modal_busy();
        if modal {
            self.modal_until = Some(Instant::now() + Duration::from_millis(1500));
        }
        if modal != self.was_modal {
            self.was_modal = modal;
            if !self.pinned || self.stay_on_top {
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if modal {
                    egui::WindowLevel::Normal
                } else {
                    egui::WindowLevel::AlwaysOnTop
                }));
            }
            if !modal {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }
        let modal_grace = modal || self.modal_until.map_or(false, |t| Instant::now() < t);
        let lost_focus = !self.pinned && !modal_grace && self.had_focus && focus_state == Some(false);
        // Esc / Space close an unpinned preview, and also an "always pin" one (like Quick Look).
        // Not while typing: Esc first leaves a text box (password, find) and only then closes the window.
        let close_key = (!self.pinned || self.always_pin)
            && !typing
            && !fs_before
            && !closed_help
            && !self.pane.content.find_open() // Esc closes the Find box first, not the window
            && ctx.input(|i| i.key_pressed(egui::Key::Escape) || i.key_pressed(egui::Key::Space));
        if lost_focus || close_key {
            window::fast_exit();
        }
        if !self.pinned {
            ctx.request_repaint_after(Duration::from_millis(150));
        }

        // Browsing images: the title and status bar follow the current image.
        if let Some((name, size)) = self.pane.content.title_override() {
            if self.info.title != name {
                self.info.type_label = type_label_of(&name);
                self.info.title = name;
            }
            self.info.size_text = content::human_size(size);
        }

        let maximized = ctx.input(|i| i.viewport().maximized).unwrap_or(false);
        self.apply_window_hint(ctx, maximized || self.fullscreen);
        // The mini player has no title or status bar of its own: it draws its own small bar.
        let mini = self.pane.content.is_mini();
        if !mini && !self.fullscreen && !self.pane.content.is_folder_card() {
            self.title_bar(ctx, maximized);
        }
        let show_status = !mini && !self.fullscreen && !self.hide_status_bar && !self.pane.content.hides_status_bar();
        if show_status {
            self.status_bar(ctx, maximized);
        }
        // A thin, even frame round the content. The title bar already gives the space above it.
        let has_title = !mini && !self.fullscreen && !self.pane.content.is_folder_card();
        let margin = if mini || self.fullscreen {
            Margin::ZERO
        } else {
            Margin {
                left: theme::FRAME,
                right: theme::FRAME,
                top: if has_title { 0.0 } else { theme::FRAME },
                bottom: if show_status { 0.0 } else { theme::FRAME },
            }
        };
        let rounding = if self.fullscreen { egui::Rounding::ZERO } else { corners(maximized, !has_title, !show_status) };
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(theme::PANEL_FILL).rounding(rounding).inner_margin(margin))
            .show(ctx, |ui| self.pane.ui(ui));

        let top = if self.fullscreen { 0.0 } else { theme::TITLE_HEIGHT };
        // The layers panel needs room beside the picture: opened (button, menu or L) in a narrow window, the window
        // is widened for it.
        let inspector_open = self.pane.content.inspector() == Some(true);
        if inspector_open && !self.inspector_was_open && !maximized && !self.fullscreen && ctx.screen_rect().width() <= 440.0 {
            const WIDE: f32 = 720.0;
            let height = ctx.screen_rect().height();
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(WIDE, height)));
            // Keep it on the screen.
            let (outer, monitor) = ctx.input(|i| (i.viewport().outer_rect, i.viewport().monitor_size));
            if let (Some(outer), Some(monitor)) = (outer, monitor) {
                if outer.left() + WIDE > monitor.x {
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2((monitor.x - WIDE - 8.0).max(0.0), outer.top())));
                }
            }
        }
        self.inspector_was_open = inspector_open;

        if self.help_open && !crate::help::sheet(ctx, &self.pane.content.help_rows(), top) {
            self.help_open = false;
        }

        // A faint window outline, and (pinned) invisible resize handles around the edges.
        if !self.fullscreen {
            ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("window_border")))
                .rect_stroke(ctx.screen_rect().shrink(0.5), corners(maximized, true, true), Stroke::new(1.0_f32, Color32::from_white_alpha(22)));
        }
        if self.pinned && !maximized && !self.fullscreen {
            resize_handles(ctx);
        }
        // A short reminder after entering full screen.
        if self.fullscreen {
            if let Some(until) = self.fs_hint_until {
                if Instant::now() < until {
                    let top = ctx.screen_rect().center_top() + vec2(0.0, 28.0);
                    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("fs_hint")));
                    let galley = painter.layout_no_wrap("Press Esc or F11 to exit full screen".to_string(), FontId::proportional(15.0), Color32::WHITE);
                    let rect = egui::Rect::from_center_size(top, galley.size() + vec2(28.0, 16.0));
                    painter.rect_filled(rect, 8.0, Color32::from_black_alpha(190));
                    painter.galley(rect.center() - galley.size() / 2.0, galley, Color32::WHITE);
                    ctx.request_repaint_after(Duration::from_millis(200));
                } else {
                    self.fs_hint_until = None;
                }
            }
        }
    }
}

/// Rounding for the parts of the window that touch its top and / or bottom edge (square when maximised).
fn corners(maximized: bool, top: bool, bottom: bool) -> egui::Rounding {
    let r = |on: bool| if on && !maximized { theme::WINDOW_RADIUS } else { 0.0 };
    egui::Rounding { nw: r(top), ne: r(top), sw: r(bottom), se: r(bottom) }
}

fn resize_handles(ctx: &egui::Context) {
    use egui::ResizeDirection as D;
    let r = ctx.screen_rect();
    let (e, c) = (5.0, 10.0);
    // Edges first, corners last so the corners win where they overlap.
    let handles = [
        ("rs_n", r.left_top() + vec2(c, 0.0), vec2(r.width() - 2.0 * c, e), CursorIcon::ResizeVertical, D::North),
        ("rs_s", r.left_bottom() + vec2(c, -e), vec2(r.width() - 2.0 * c, e), CursorIcon::ResizeVertical, D::South),
        ("rs_w", r.left_top() + vec2(0.0, c), vec2(e, r.height() - 2.0 * c), CursorIcon::ResizeHorizontal, D::West),
        ("rs_e", r.right_top() + vec2(-e, c), vec2(e, r.height() - 2.0 * c), CursorIcon::ResizeHorizontal, D::East),
        ("rs_nw", r.left_top(), vec2(c, c), CursorIcon::ResizeNwSe, D::NorthWest),
        ("rs_ne", r.right_top() + vec2(-e, 0.0), vec2(e, e), CursorIcon::ResizeNeSw, D::NorthEast),
        ("rs_sw", r.left_bottom() + vec2(0.0, -c), vec2(c, c), CursorIcon::ResizeNeSw, D::SouthWest),
        ("rs_se", r.right_bottom() + vec2(-c, -c), vec2(c, c), CursorIcon::ResizeNwSe, D::SouthEast),
    ];
    for (id, pos, size, cursor, direction) in handles {
        egui::Area::new(egui::Id::new(id))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                let (_, response) = ui.allocate_exact_size(size, Sense::drag());
                let response = response.on_hover_cursor(cursor);
                if response.drag_started_by(egui::PointerButton::Primary) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
                }
            });
    }
}

/// Does this app own the foreground window? (None: unknown.)
#[cfg(windows)]
fn own_focus_state(_ctx: &egui::Context) -> Option<bool> {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(foreground, Some(&mut pid));
        Some(pid == std::process::id())
    }
}

#[cfg(not(windows))]
fn own_focus_state(ctx: &egui::Context) -> Option<bool> {
    ctx.input(|i| i.viewport().focused)
}

/// icons/window.png -> the window icon.
fn window_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../icons/window.png");
    let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    Some(egui::IconData { rgba: image.into_raw(), width, height })
}

/// Which of the title bar's extra buttons are on the bar, in order of importance: layers, "Open with", "Export as".
struct BarFit {
    inline: [bool; 3],
    /// Room the inline ones (and the menu button) take.
    width: f32,
    menu: bool,
}

/// Each button appears from its own window width (350, 500, 600), and only while the title keeps enough room. Once
/// one is in the menu, the less important ones are too. `wanted` is each button's width, `None` if the file has none.
fn bar_fit(window: f32, free: f32, wanted: [Option<f32>; 3]) -> BarFit {
    const FROM: [f32; 3] = [350.0, 500.0, 600.0];
    const TITLE: f32 = 90.0;
    const MENU: f32 = 32.0;
    let mut fit = BarFit { inline: [false; 3], width: 0.0, menu: false };
    for (i, width) in wanted.iter().enumerate() {
        let Some(width) = *width else { continue };
        // Room for the menu button too, if anything after this one might end up in it.
        let reserve = if wanted[i + 1..].iter().any(Option::is_some) { MENU } else { 0.0 };
        if !fit.menu && window >= FROM[i] && free - fit.width - width - reserve >= TITLE {
            fit.inline[i] = true;
            fit.width += width;
        } else {
            fit.menu = true;
        }
    }
    if fit.menu {
        fit.width += MENU;
    }
    fit
}

#[cfg(test)]
mod bar_tests {
    use super::bar_fit;

    #[test]
    fn buttons_appear_one_by_one_as_the_window_widens() {
        let wanted = [Some(32.0), Some(195.0), Some(86.0)];
        // Unpinned window: pin and close take 76, plus margins.
        let at = |w: f32| bar_fit(w, w - 90.0, wanted).inline;
        assert_eq!(at(340.0), [false, false, false]);
        assert_eq!(at(360.0), [true, false, false]);
        assert_eq!(at(510.0), [true, true, false]);
        assert_eq!(at(620.0), [true, true, true]);
        assert!(!bar_fit(620.0, 530.0, wanted).menu);
        assert!(!bar_fit(300.0, 210.0, [None; 3]).menu);
    }
}
