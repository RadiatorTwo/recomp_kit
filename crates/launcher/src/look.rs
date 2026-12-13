//! How the launcher looks: every game draws its own (`Look`), in the style of its menus. The
//! defaults are egui's plain look, so a new port has a working launcher before it has a design.

use eframe::egui::{self, Color32, Frame, Painter, Rect, Response, RichText, StrokeKind, Ui, Vec2};

/// The launcher's drawing: the window, its tabs, sections, buttons and dialogs. The launcher
/// decides what is shown and where; a `Look` only how. Every method has a plain default.
pub trait Look {
    /// The window's size at start and the smallest it may get (points).
    fn window_size(&self) -> ([f32; 2], [f32; 2]) {
        ([760.0, 580.0], [640.0, 480.0])
    }

    /// Once at start: fonts and egui's style (`ctx.set_fonts`, `ctx.set_global_style`).
    fn install(&self, _ctx: &egui::Context) {}

    /// The window's background, under everything.
    fn background(&self, painter: &Painter, rect: Rect) {
        let fill = painter.ctx().global_style().visuals.panel_fill;
        painter.rect_filled(rect, 0, fill);
    }

    /// The top line: the game's name and the launcher's version.
    fn header(&self, ui: &mut Ui, title: &str, version: &str) {
        ui.horizontal(|ui| {
            ui.heading(title);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.weak(format!("v{version}"));
            });
        });
    }

    /// One tab of the row of tabs; `on`: the tab shown.
    fn tab(&self, ui: &mut Ui, text: &str, size: Vec2, on: bool) -> Response {
        ui.add_sized(size, egui::Button::selectable(on, text))
    }

    /// The frame around the tab's contents (drawn before them).
    fn panel(&self, painter: &Painter, rect: Rect) {
        let v = &painter.ctx().global_style().visuals;
        painter.rect_filled(rect, 6, v.faint_bg_color);
        painter.rect_stroke(
            rect,
            6,
            v.widgets.noninteractive.bg_stroke,
            StrokeKind::Inside,
        );
    }

    /// A section's title inside a tab.
    fn section(&self, ui: &mut Ui, text: &str) {
        ui.add_space(4.0);
        ui.strong(text);
        ui.separator();
    }

    /// An explanation in smaller or dimmer text.
    fn note(&self, ui: &mut Ui, text: &str) {
        ui.label(RichText::new(text).weak());
    }

    /// A button inside a tab.
    fn button(&self, ui: &mut Ui, text: &str) -> Response {
        ui.button(text)
    }

    /// A large button (Play, a dialog's answers); `main`: the one meant to be pressed.
    fn big_button(&self, ui: &mut Ui, text: &str, size: Vec2, main: bool) -> Response {
        let mut b = egui::Button::new(RichText::new(text).size(size.y * 0.42));
        if main {
            b = b.fill(ui.visuals().selection.bg_fill);
        }
        ui.add_sized(size, b)
    }

    /// A dialog's title.
    fn dialog_title(&self, ui: &mut Ui, text: &str) {
        ui.heading(text);
    }

    /// A dialog's frame (a question, the game's data).
    fn dialog_frame(&self, ctx: &egui::Context) -> Frame {
        Frame::popup(&ctx.global_style())
    }

    /// The colour of a failure in the status line.
    fn error_colour(&self) -> Color32 {
        Color32::from_rgb(230, 90, 80)
    }

    /// How far the status line starts from the window's left margin (clear of what the
    /// background draws there).
    fn status_inset(&self) -> f32 {
        0.0
    }
}

/// egui's own look.
pub struct Plain;

impl Look for Plain {}
