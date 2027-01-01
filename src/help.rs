//! The F1 sheet: the keys and gestures that work for the file that is open.

use eframe::egui::{self, vec2, Color32, FontId};

/// (keys, what they do)
pub type Row = (&'static str, &'static str);

const GENERAL: &[Row] = &[
    ("F1", "Show / hide this list"),
    ("F2", "Show / hide the status bar"),
    ("P", "Pin the window"),
    ("Space  Esc", "Close an unpinned preview"),
    ("Right-click title", "Stays on Top (pinned)"),
];

pub const FIND: &[Row] = &[("Ctrl+F", "Find"), ("Enter  F3", "Next match (+Shift: back)")];

fn is_mouse(keys: &str) -> bool {
    ["wheel", "pinch", "click", "Drag", "Swipe"].iter().any(|m| keys.contains(m))
}

/// "Mouse" and "Keyboard" blocks of aligned text, laid out like the 3D viewer's list.
fn blocks(file_rows: &[Row]) -> Vec<String> {
    [("Mouse", true), ("Keyboard", false)]
        .iter()
        .filter_map(|&(title, mouse)| {
            let rows: String = file_rows
                .iter()
                .chain(GENERAL)
                .filter(|(keys, _)| is_mouse(keys) == mouse)
                .map(|(keys, what)| format!("\n  {keys:<22} {what}"))
                .collect();
            (!rows.is_empty()).then(|| format!("{title}{rows}"))
        })
        .collect()
}

/// The sheet in the top-left corner of the window, `top` points down (below the title bar), where the 3D viewer
/// shows its own. Returns `false` once it was dismissed by a click outside it.
pub fn sheet(ctx: &egui::Context, file_rows: &[Row], top: f32) -> bool {
    const EDGE: f32 = 8.0;
    const PAD: f32 = 12.0;
    let screen = ctx.screen_rect();
    let room = vec2(screen.width() - 2.0 * (EDGE + PAD), screen.height() - top - 2.0 * (EDGE + PAD));
    let text = blocks(file_rows);
    let layout = |text: &str, size: f32| {
        ctx.fonts(|f| f.layout_no_wrap(text.to_string(), FontId::monospace(size), Color32::from_gray(225)))
    };
    // One list at the 3D viewer's size. A short window (audio player, cards) first gets smaller text, then the two
    // blocks side by side.
    let one = text.join("\n\n");
    let mut size = 13.0;
    while size > 11.0 && layout(&one, size).size().y > room.y {
        size -= 0.5;
    }
    let mut columns = vec![layout(&one, size)];
    if columns[0].size().y > room.y && text.len() > 1 {
        columns = text.iter().map(|t| layout(t, size)).collect();
    }
    let area = egui::Area::new(egui::Id::new("shortcut_sheet"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.left_top() + vec2(EDGE, top + EDGE))
        .constrain(false)
        .show(ctx, |ui| {
            egui::Frame::none().fill(Color32::from_black_alpha(205)).rounding(8.0).inner_margin(PAD).show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 24.0;
                    for galley in columns {
                        ui.add(egui::Label::new(galley).extend());
                    }
                });
            });
        });
    let outside = ctx.input(|i| {
        i.pointer.any_pressed() && i.pointer.interact_pos().map_or(false, |p| !area.response.rect.contains(p))
    });
    !outside
}
