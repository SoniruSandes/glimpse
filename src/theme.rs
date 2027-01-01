//! Shared look: theme, icon font, icon buttons, list rows, the floating page switcher.

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontFamily, FontId, Margin, Rect, Response, RichText, Rounding, Sense,
};

use crate::icons;

// Font fallbacks and shaped text live in their own files; they are declared here (not in main.rs) on purpose.
#[path = "fallback_fonts.rs"]
pub mod fallback_fonts;
#[path = "shaped.rs"]
pub mod shaped;

pub const ACCENT: Color32 = Color32::from_rgb(86, 140, 255);
/// The window has one solid surface: the bars and the frame around the content share a colour, with no divider lines.
pub const PANEL_FILL: Color32 = Color32::from_rgb(30, 30, 34);
pub const BAR_FILL: Color32 = PANEL_FILL;
pub const CARD_FILL: Color32 = Color32::from_rgb(35, 35, 41);

/// Height of the title bar and of the status bar.
pub const TITLE_HEIGHT: f32 = 36.0;
pub const STATUS_HEIGHT: f32 = 30.0;
/// The frame around the content.
pub const FRAME: f32 = 4.0;
/// Corner radius of the window. Windows 11 rounds the window itself at 8; on Linux we paint the corners.
pub const WINDOW_RADIUS: f32 = if cfg!(windows) { 8.0 } else { 12.0 };
/// Corner radius of pictures and video inside the frame.
pub const MEDIA_RADIUS: f32 = 6.0;
/// Corner radius of buttons.
pub const BUTTON_RADIUS: f32 = 7.0;

/// A picture with rounded corners. Only the part inside `clip` is drawn, so the corners stay round when zoomed in.
pub fn rounded_image(painter: &egui::Painter, texture: egui::TextureId, image: Rect, clip: Rect) {
    let visible = image.intersect(clip);
    if !visible.is_positive() {
        return;
    }
    let uv = Rect::from_min_max(
        ((visible.min - image.min) / image.size()).to_pos2(),
        ((visible.max - image.min) / image.size()).to_pos2(),
    );
    painter.add(egui::epaint::RectShape {
        fill_texture_id: texture,
        uv,
        ..egui::epaint::RectShape::filled(visible, Rounding::same(MEDIA_RADIUS), Color32::WHITE)
    });
}

pub fn icon_family() -> FontFamily {
    FontFamily::Name("icons".into())
}

pub fn icon_text(glyph: &str, size: f32) -> RichText {
    RichText::new(glyph).family(icon_family()).size(size)
}

/// Fonts that ship inside the program, for the text of the file being shown (all SIL Open Font License, see
/// assets/fonts). IBM Plex has no Sinhala, so Noto Sans Sinhala stands beside it.
pub const BUNDLED_FONTS: [(&str, &[u8]); 5] = [
    ("plex", include_bytes!("../assets/fonts/IBMPlexSans-Regular.ttf")),
    ("plex-semibold", include_bytes!("../assets/fonts/IBMPlexSans-SemiBold.ttf")),
    ("plex-mono", include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf")),
    ("noto-sinhala", include_bytes!("../assets/fonts/NotoSansSinhala-Regular.ttf")),
    ("noto-sinhala-bold", include_bytes!("../assets/fonts/NotoSansSinhala-Bold.ttf")),
];

/// The family of file text (proportional / monospace). The app's own title bar, buttons and tags keep egui's font.
pub fn output_family(mono: bool) -> FontFamily {
    FontFamily::Name(if mono { "output-mono" } else { "output" }.into())
}

pub fn output_font(size: f32) -> FontId {
    FontId::new(size, output_family(false))
}

pub fn output_mono(size: f32) -> FontId {
    FontId::new(size, output_family(true))
}

/// Make the labels in `ui` use the file-text fonts.
pub fn use_output_fonts(ui: &mut egui::Ui) {
    for (style, font) in ui.style_mut().text_styles.iter_mut() {
        font.family = output_family(*style == egui::TextStyle::Monospace);
    }
}

/// egui's fonts + the icon font + the given system fallback fonts (other scripts).
fn definitions(fallbacks: &[(String, egui::FontData)]) -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "phosphor".to_owned(),
        egui::FontData::from_static(include_bytes!("../assets/Phosphor.ttf")),
    );
    fonts.families.insert(icon_family(), vec!["phosphor".to_owned()]);
    fallback_fonts::add(&mut fonts, fallbacks);
    for (name, data) in BUNDLED_FONTS {
        fonts.font_data.insert(name.to_owned(), egui::FontData::from_static(data));
    }
    // Last resort for the app's own text too (a Sinhala file name on a computer without a Sinhala font).
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        if let Some(list) = fonts.families.get_mut(&family) {
            list.push("noto-sinhala".to_owned());
        }
    }
    // File text: IBM Plex first, then Sinhala, then everything the normal families can draw.
    for (mono, first, base) in [(false, "plex", FontFamily::Proportional), (true, "plex-mono", FontFamily::Monospace)] {
        let mut list = vec![first.to_owned(), "noto-sinhala".to_owned()];
        list.extend(fonts.families.get(&base).cloned().unwrap_or_default());
        fonts.families.insert(output_family(mono), list);
    }
    // The font being previewed (font preview only): a family of its own, so it never changes the app's own text.
    if let Some(data) = PREVIEW_FONT.lock().ok().and_then(|g| g.clone()) {
        fonts.font_data.insert("preview-font".to_owned(), data);
        fonts.families.insert(preview_family(), vec!["preview-font".to_owned()]);
    }
    fonts
}

static PREVIEW_FONT: std::sync::Mutex<Option<egui::FontData>> = std::sync::Mutex::new(None);
static HEAVY_FONTS: std::sync::OnceLock<Vec<(String, egui::FontData)>> = std::sync::OnceLock::new();

/// The family that draws the font that is being previewed.
pub fn preview_family() -> egui::FontFamily {
    egui::FontFamily::Name("preview-font".into())
}

/// Make `bytes` (a .ttf / .otf that was already checked) available as `preview_family()` from the next frame on.
pub fn set_preview_font(ctx: &egui::Context, bytes: &'static [u8]) {
    if let Ok(mut g) = PREVIEW_FONT.lock() {
        *g = Some(egui::FontData::from_static(bytes));
    }
    let mut all = LIGHT_FONTS.get().cloned().unwrap_or_default();
    if let Some(heavy) = HEAVY_FONTS.get() {
        all.extend(heavy.iter().cloned());
    }
    ctx.set_fonts(definitions(&all));
    ctx.request_repaint();
}

static FONT_CTX: std::sync::OnceLock<egui::Context> = std::sync::OnceLock::new();
static LIGHT_FONTS: std::sync::OnceLock<Vec<(String, egui::FontData)>> = std::sync::OnceLock::new();
static HEAVY_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Plain-text kinds whose content we scan ourselves: the big CJK fonts (tens of MB of RAM) are only loaded for
/// them when the text really contains Chinese / Japanese / Korean characters.
pub fn is_plain_text_path(path: &std::path::Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(
        ext.as_str(),
        "txt" | "log" | "ini" | "cfg" | "conf" | "json" | "xml" | "yaml" | "yml" | "toml" | "md" | "markdown"
            | "rs" | "py" | "js" | "ts" | "c" | "h" | "cpp" | "hpp" | "java" | "css" | "sh" | "bat" | "ps1"
            | "ttf" | "otf" | "ttc" | "html" | "htm" | "sql" | "go" | "cs" | "php" | "rb" | "lua" | "kt" | "swift"
    )
}

/// True when `text` has characters that only the CJK fallback fonts can draw.
pub fn needs_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        let u = c as u32;
        (0x2E80..=0x9FFF).contains(&u)      // CJK radicals, kana, punctuation, ideographs
            || (0xA960..=0xA97F).contains(&u)
            || (0xAC00..=0xD7FF).contains(&u) // Hangul
            || (0xF900..=0xFAFF).contains(&u)
            || (0xFE30..=0xFE4F).contains(&u)
            || (0xFF00..=0xFFEF).contains(&u)
            || (0x20000..=0x2FFFF).contains(&u)
    })
}

/// Load the big CJK fonts now (once). Safe to call from any thread, any number of times.
pub fn ensure_heavy_fonts() {
    use std::sync::atomic::Ordering;
    let (Some(ctx), Some(light)) = (FONT_CTX.get(), LIGHT_FONTS.get()) else { return };
    if HEAVY_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let (font_ctx, light) = (ctx.clone(), light.clone());
    std::thread::spawn(move || {
        let heavy = fallback_fonts::heavy();
        if heavy.is_empty() {
            return;
        }
        let _ = HEAVY_FONTS.set(heavy.clone());
        let mut all = light;
        all.extend(heavy);
        font_ctx.set_fonts(definitions(&all));
        font_ctx.request_repaint();
    });
}

/// `eager_heavy_fonts`: load the CJK fonts right away (in the background) instead of waiting until the text needs them.
pub fn install(ctx: &egui::Context, eager_heavy_fonts: bool) {
    // Small system fonts (Sinhala, Tamil, Arabic, Thai...) right away; the big CJK fonts follow from a background
    // thread (or only when the content needs them), so opening a preview never waits for tens of megabytes.
    let light = fallback_fonts::light();
    ctx.set_fonts(definitions(&light));
    let _ = FONT_CTX.set(ctx.clone());
    let _ = LIGHT_FONTS.set(light);
    if eager_heavy_fonts {
        ensure_heavy_fonts();
    }

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = PANEL_FILL;
    visuals.window_fill = PANEL_FILL;
    visuals.extreme_bg_color = Color32::from_rgb(17, 17, 20);
    visuals.faint_bg_color = Color32::from_rgb(31, 31, 36);
    visuals.selection.bg_fill = ACCENT.gamma_multiply(0.55);
    let round = Rounding::same(8.0);
    visuals.widgets.noninteractive.rounding = round;
    visuals.widgets.inactive.rounding = round;
    visuals.widgets.hovered.rounding = round;
    visuals.widgets.active.rounding = round;
    visuals.widgets.open.rounding = round;
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(46, 46, 55);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(46, 46, 55);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(60, 60, 72);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(60, 60, 72);
    ctx.set_visuals(visuals);

    ctx.style_mut(|style| {
        style.spacing.item_spacing = vec2(8.0, 6.0);
        style.spacing.button_padding = vec2(12.0, 6.0);
        style.text_styles.insert(egui::TextStyle::Body, FontId::proportional(14.5));
        style.text_styles.insert(egui::TextStyle::Button, FontId::proportional(14.5));
        style.text_styles.insert(egui::TextStyle::Small, FontId::proportional(12.5));
        style.text_styles.insert(egui::TextStyle::Heading, FontId::proportional(22.0));
        style.text_styles.insert(egui::TextStyle::Monospace, FontId::monospace(13.5));
    });
}

/// Width of minimise / maximise / close.
pub const WINDOW_BUTTON_WIDTH: f32 = 44.0;

/// Minimise / maximise / close as Windows draws them: a full-height block with no gaps, red for close.
/// `corner` rounds the top right so the close button follows the window's own corner.
pub fn window_button(ui: &mut egui::Ui, rect: Rect, glyph: &str, tooltip: &str, corner: f32) -> Response {
    let response = ui.interact(rect, ui.id().with(("window_button", glyph)), Sense::click());
    let close = glyph == icons::X;
    let fill = match (response.is_pointer_button_down_on(), response.hovered()) {
        (true, _) if close => Color32::from_rgb(180, 20, 32),
        (_, true) if close => Color32::from_rgb(232, 17, 35),
        (true, _) => Color32::from_white_alpha(40),
        (_, true) => Color32::from_white_alpha(24),
        _ => Color32::TRANSPARENT,
    };
    ui.painter().rect_filled(rect, Rounding { ne: corner, ..Rounding::ZERO }, fill);
    let color = if response.hovered() { Color32::WHITE } else { Color32::from_gray(215) };
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::new(15.0, icon_family()), color);
    response.on_hover_text(tooltip)
}

/// A flat icon button with a hover/active background. `active` shows it as toggled on.
pub fn icon_button(ui: &mut egui::Ui, glyph: &str, tooltip: &str, active: bool, enabled: bool) -> Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(30.0, 28.0), sense);
    if ui.is_rect_visible(rect) {
        let hovered = enabled && response.hovered();
        let pressed = enabled && response.is_pointer_button_down_on();
        let fill = if pressed {
            Color32::from_white_alpha(40)
        } else if active {
            ACCENT.gamma_multiply(0.38)
        } else if hovered {
            Color32::from_white_alpha(24)
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect_filled(rect, BUTTON_RADIUS, fill);
        let color = if !enabled {
            Color32::from_gray(85)
        } else if active {
            Color32::WHITE
        } else if hovered {
            Color32::WHITE
        } else {
            Color32::from_gray(205)
        };
        ui.painter()
            .text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::new(16.0, icon_family()), color);
    }
    if tooltip.is_empty() {
        response
    } else {
        response.on_hover_text(tooltip)
    }
}

pub const ROW_HEIGHT: f32 = 30.0;

/// One row of a file list: icon, name (clipped), size on the right.
pub fn list_row(ui: &mut egui::Ui, selected: bool, glyph: &str, name: &str, trailing: &str, dim: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::click());
    if ui.is_rect_visible(rect) {
        if selected {
            ui.painter().rect_filled(rect, 7.0, ACCENT.gamma_multiply(0.32));
        } else if response.hovered() {
            ui.painter().rect_filled(rect, 7.0, Color32::from_white_alpha(14));
        }
        let text_color = if dim { Color32::from_gray(170) } else { Color32::from_gray(230) };
        let icon_color = if selected { Color32::WHITE } else { Color32::from_gray(160) };
        ui.painter().text(
            pos2(rect.left() + 18.0, rect.center().y),
            Align2::CENTER_CENTER,
            glyph,
            FontId::new(17.0, icon_family()),
            icon_color,
        );
        let trailing_width = if trailing.is_empty() { 0.0 } else { 74.0 };
        let clip = Rect::from_min_max(
            pos2(rect.left() + 34.0, rect.top()),
            pos2(rect.right() - trailing_width - 6.0, rect.bottom()),
        );
        ui.painter().with_clip_rect(clip).text(
            pos2(rect.left() + 34.0, rect.center().y),
            Align2::LEFT_CENTER,
            name,
            FontId::proportional(14.5),
            text_color,
        );
        if !trailing.is_empty() {
            ui.painter().text(
                pos2(rect.right() - 8.0, rect.center().y),
                Align2::RIGHT_CENTER,
                trailing,
                FontId::proportional(12.5),
                Color32::from_gray(140),
            );
        }
    }
    response
}

/// A quiet pill centred at the bottom of `area`: previous, "3 / 12", next. It fades out when the mouse has been still
/// for a moment and returns on movement or when the page changes. Returns (previous clicked, next clicked).
pub fn floating_pager(
    ctx: &egui::Context,
    id: egui::Id,
    area: Rect,
    label: &str,
    can_prev: bool,
    can_next: bool,
) -> (bool, bool) {
    const IDLE_SECONDS: f64 = 2.2;
    let now = ctx.input(|i| i.time);
    let active = ctx.input(|i| {
        i.pointer.delta() != egui::Vec2::ZERO || i.pointer.any_pressed() || i.smooth_scroll_delta != egui::Vec2::ZERO
    });
    let state_id = id.with("pager_state");
    let (mut last_active, last_label) = ctx
        .data_mut(|d| d.get_temp::<(f64, String)>(state_id))
        .unwrap_or((now, label.to_string()));
    if active || last_label != label {
        last_active = now;
    }
    ctx.data_mut(|d| d.insert_temp(state_id, (last_active, label.to_string())));
    let idle = now - last_active;
    let alpha = ctx.animate_value_with_time(id.with("pager_alpha"), if idle < IDLE_SECONDS { 1.0 } else { 0.0 }, 0.3);
    if idle < IDLE_SECONDS {
        ctx.request_repaint_after(std::time::Duration::from_secs_f64((IDLE_SECONDS - idle).max(0.05)));
    }
    if alpha < 0.02 {
        return (false, false);
    }

    let mut prev = false;
    let mut next = false;
    egui::Area::new(id)
        .order(egui::Order::Foreground)
        .pivot(Align2::CENTER_BOTTOM)
        .fixed_pos(pos2(area.center().x, area.bottom() - 18.0))
        .show(ctx, |ui| {
            egui::Frame::none()
                .fill(Color32::from_rgba_unmultiplied(22, 22, 27, 205).gamma_multiply(alpha))
                .rounding(Rounding::same(10.0))
                .inner_margin(Margin::symmetric(4.0, 2.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        prev = pager_button(ui, icons::CARET_LEFT, can_prev, alpha);
                        ui.add_sized(
                            [58.0, 28.0],
                            egui::Label::new(RichText::new(label).size(13.0).color(Color32::from_gray(185).gamma_multiply(alpha))),
                        );
                        next = pager_button(ui, icons::CARET_RIGHT, can_next, alpha);
                    });
                });
        });
    (prev, next)
}

/// A borderless chevron button for the pager.
fn pager_button(ui: &mut egui::Ui, glyph: &str, enabled: bool, alpha: f32) -> bool {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(28.0, 28.0), sense);
    if enabled && response.hovered() {
        ui.painter().rect_filled(rect, BUTTON_RADIUS, Color32::from_white_alpha(26).gamma_multiply(alpha));
    }
    let tint = if enabled { Color32::from_gray(220) } else { Color32::from_gray(85) };
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::new(14.0, icon_family()), tint.gamma_multiply(alpha));
    enabled && response.clicked()
}

/// Icon for a file, by extension.
pub fn file_icon(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff" | "psd" | "psb" | "psdt" | "ai" | "ait" | "eps" | "indd" | "indt" | "svg" | "fig" | "apng"
        | "heic" | "heif" | "hif" | "avif" | "avifs" | "jxl" | "dng" | "cr2" | "cr3" | "nef" | "nrw" | "arw" | "sr2" | "srf" | "orf" | "rw2" | "pef" | "raf" => icons::FILE_IMAGE,
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "webm" | "flv" | "m4v" | "mpg" | "mpeg" | "ts" | "m2ts" | "3gp" | "ogv" => {
            icons::FILE_VIDEO
        }
        "mp3" | "wav" | "flac" | "ogg" | "oga" | "opus" | "m4a" | "aac" | "wma" | "aiff" | "ape" | "mka" => icons::FILE_AUDIO,
        "exe" | "msi" | "dll" => icons::FILE_CODE,
        "lnk" => icons::LINK_SIMPLE,
        "aep" | "aepx" | "prproj" | "mogrt" | "aegraphic" => icons::FILM_STRIP,
        "obj" | "stl" | "ply" | "gltf" | "glb" | "fbx" | "blend" => icons::CUBE,
        "pdf" => icons::FILE_PDF,
        "zip" | "7z" | "rar" | "jar" | "apk" | "cbz" | "cbr" | "war" => icons::FILE_ZIP,
        "doc" | "docx" | "docm" => icons::FILE_DOC,
        "xls" | "xlsx" | "xlsm" | "xlsb" | "ods" => icons::FILE_XLS,
        "csv" | "tsv" => icons::FILE_CSV,
        "ppt" | "pptx" | "pptm" => icons::FILE_PPT,
        "html" | "htm" | "xhtml" => icons::FILE_HTML,
        "js" => icons::FILE_JS,
        "css" => icons::FILE_CSS,
        "tsx" => icons::FILE_TSX,
        "jsx" => icons::FILE_JSX,
        "py" => icons::FILE_PY,
        "rs" => icons::FILE_RS,
        "c" | "h" => icons::FILE_C,
        "cpp" | "hpp" | "cc" => icons::FILE_CPP,
        "sql" => icons::FILE_SQL,
        "ttf" | "otf" | "ttc" => icons::FILE_TXT,
        "db" | "sqlite" | "sqlite3" | "db3" | "s3db" | "sl3" | "sqlitedb" | "gpkg" | "mbtiles" | "vscdb" | "torrent" => icons::DATABASE,
        "md" => icons::FILE_MD,
        "txt" | "log" => icons::FILE_TXT,
        "vue" => icons::FILE_VUE,
        "json" | "xml" | "toml" | "yaml" | "yml" | "java" | "go" | "cs" | "sh" | "bat" | "ps1" | "kt" | "kts" | "swift"
        | "php" | "rb" | "lua" | "dart" | "scala" | "sbt" | "groovy" | "gradle" | "r" | "m" | "mm" | "pl" | "pm" | "vb"
        | "vbs" | "fs" | "fsx" | "clj" | "cljs" | "erl" | "hrl" | "ex" | "exs" | "jl" | "hs" | "ml" | "mli" | "lisp"
        | "el" | "scm" | "rkt" | "zig" | "sol" | "f90" | "f95" | "pas" | "asm" | "s" | "graphql" | "gql" | "proto" | "tf"
        | "tfvars" | "hcl" | "cmake" | "glsl" | "hlsl" | "wgsl" => icons::FILE_CODE,
        _ => icons::FILE,
    }
}

/// Shorten `text` to fit `max_width` without cutting a word in half: it ends after a whole word (a space, `_`,
/// `-`, `.`, `|`, `,` ends a word) followed by "…". `max_rows` > 1 allows that many wrapped lines. Only when not
/// even the first word fits is a word cut (nothing else is possible then).
pub fn word_fit(ui: &egui::Ui, text: &str, font: egui::FontId, max_width: f32, max_rows: usize) -> String {
    let rows = |s: &str| -> usize {
        let mut job = egui::text::LayoutJob::single_section(s.to_owned(), egui::TextFormat::simple(font.clone(), egui::Color32::WHITE));
        job.wrap.max_width = max_width.max(10.0);
        ui.fonts(|f| f.layout_job(job)).rows.len().max(1)
    };
    if rows(text) <= max_rows {
        return text.to_owned();
    }
    // Candidate ends: right after each separator.
    let ends: Vec<usize> = text
        .char_indices()
        .filter(|(_, c)| c.is_whitespace() || matches!(c, '_' | '-' | '.' | '|' | ','))
        .map(|(i, c)| i + c.len_utf8())
        .collect();
    for &end in ends.iter().rev() {
        let head = text[..end].trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '|' | ',' | '-' | '_' | '.'));
        if head.is_empty() {
            continue;
        }
        let candidate = format!("{head}…");
        if rows(&candidate) <= max_rows {
            return candidate;
        }
    }
    text.to_owned() // the first word alone is too long: the label's own truncation takes over
}

#[cfg(test)]
mod word_fit_tests {
    use super::*;
    #[test]
    fn never_cuts_inside_a_word() {
        let ctx = egui::Context::default();
        install(&ctx, false);
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let t = "Uvindu Ayshcharya Ft. @DILUBeats - Noyanu Hitha Ma (mama asama numba gawama) | Official Music Video [H2w_5SI9Awg] [142.752kbps].webm";
                let one = word_fit(ui, t, egui::FontId::proportional(15.0), 300.0, 1);
                let two = word_fit(ui, t, egui::FontId::proportional(21.0), 400.0, 2);
                println!("{one}\n{two}");
                for s in [&one, &two] {
                    let head = s.trim_end_matches('…');
                    assert!(t.starts_with(head));
                    let rest = &t[head.len()..];
                    assert!(head.is_empty() || head.ends_with(|c: char| !c.is_alphanumeric()) || rest.starts_with(|c: char| !c.is_alphanumeric()), "{s}");
                }
            });
        });
    }
}
