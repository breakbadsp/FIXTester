//! The Help window: what the app is for, the main actions, the shortcuts, and the version.

use egui::{Key, Modifiers, RichText};
use fixtester_desktop::design::{dialog, space};

use super::Workspace;
use super::dialogs::default_dialog_pos;

const ACTIONS: &[(&str, &str)] = &[
    (
        "Workstation",
        "Add a profile, connect or listen, send or answer orders, and inspect each message.",
    ),
    (
        "Load & Benchmark",
        "Send orders at a set rate and measure throughput and latency.",
    ),
    (
        "FIX Conformance",
        "Analyze FIX messages and test how a counterparty behaves.",
    ),
];

/// The keys of `Workspace::keyboard` and of the dialogs. README.md has the same table.
const SHORTCUTS: &[(&str, &str)] = &[
    ("F1", "Open this help"),
    ("Escape", "Close the help or the current dialog"),
    ("F5", "Connect, listen, or stop the selected session"),
    ("Shift+F5", "Clean start: clear history and reset sequences"),
    ("Ctrl+F", "Search the timeline"),
    ("Ctrl+N", "New order *"),
    ("Ctrl+R", "Replace order *"),
    ("Ctrl+K", "Cancel order *"),
    ("Ctrl+T", "Edit application tags *"),
];

impl Workspace {
    /// F1 opens the help in every view. Escape closes it before anything under it.
    pub(super) fn help_keys(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F1)) {
            self.help_open = true;
        }
        if self.help_open
            && !egui::Popup::is_any_open(ctx)
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.help_open = false;
        }
    }

    pub(super) fn draw_help(&mut self, ctx: &egui::Context) {
        let p = self.palette();
        let heading = |text| RichText::new(text).strong().color(p.accent);
        egui::Window::new("FIXTester Help")
            .open(&mut self.help_open)
            .collapsible(false)
            .default_width(dialog::MD)
            .default_pos(default_dialog_pos(ctx, dialog::MD))
            .show(ctx, |ui| {
                ui.label(RichText::new(fixtester_desktop::VERSION).strong());
                ui.label(fixtester_desktop::ABOUT);
                for (title, rows) in [("Main actions", ACTIONS), ("Shortcuts", SHORTCUTS)] {
                    ui.add_space(space::MD);
                    ui.label(heading(title));
                    let grid = egui::Grid::new(title)
                        .num_columns(2)
                        .min_row_height(0.0)
                        .spacing([space::XL, space::SM]);
                    grid.show(ui, |ui| {
                        for (name, text) in rows {
                            ui.label(RichText::new(*name).strong());
                            ui.label(*text);
                            ui.end_row();
                        }
                    });
                }
                ui.label(
                    RichText::new(
                        "* Needs a connected session. F5 and Ctrl keys work in Workstation.",
                    )
                    .small()
                    .color(p.muted),
                );
            });
    }
}
