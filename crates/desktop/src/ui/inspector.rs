use egui::{self, RichText, TextStyle};
use fix_codec::Decoder;
use fix_dict::Version;
use fixtester_desktop::model::execution::Source;
use fixtester_desktop::model::inspect::{
    Diagnosis, DiffKind, FieldNode, Severity, decode_tree, diagnose, diff_against_chain,
    enum_label, format_pipe,
};
use fixtester_desktop::model::templates::InspectorDock;
use fixtester_desktop::model::{FIELDS_MAX, OrderKind};
use fixtester_desktop::store::{Direction, Entry, escape};

use super::blotter::severity_color;
use super::dialogs::execution;
use super::theme::{self, Palette};
use super::{Workspace, paint_left_accent};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct InspectorState {
    pub(super) tab: InspectorTab,
    pub(super) raw_pipe: bool,
    pub(super) diff_changes_only: bool,
    pub(super) dragging: bool,
}

impl InspectorState {
    pub(super) fn initial() -> Self {
        Self {
            tab: InspectorTab::Fields,
            raw_pipe: true,
            diff_changes_only: false,
            dragging: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub(super) enum InspectorTab {
    #[default]
    Fields,
    Diff,
    Raw,
}

impl Workspace {
    pub(super) fn docked_inspector(&mut self, ui: &mut egui::Ui, version: Version) {
        let selected = self
            .selected_row
            .and_then(|id| self.entries.iter().find(|row| row.id == id))
            .cloned();

        self.inspector_header(ui, version, selected.as_ref());
        ui.separator();

        let p = self.palette();
        let Some(entry) = selected.as_ref() else {
            ui.add_space(10.0);
            ui.label(
                RichText::new("Message details")
                    .strong()
                    .color(p.accent_bright),
            );
            ui.label(
                RichText::new("Select a message from the timeline or blotter to inspect fields, diff, or raw bytes.")
                    .color(p.muted),
            );
            return;
        };

        self.inspector_actions(ui, version, entry);
        ui.separator();

        egui::ScrollArea::both()
            .id_salt(("inspector-scroll", entry.id, self.inspector.tab))
            .show(ui, |ui| match self.inspector.tab {
                InspectorTab::Fields => self.inspector_fields_tab(ui, version, entry),
                InspectorTab::Diff => self.inspector_diff_tab(ui, version, entry),
                InspectorTab::Raw => self.inspector_raw_tab(ui, entry),
            });
    }

    fn inspector_header(&mut self, ui: &mut egui::Ui, version: Version, row: Option<&Entry>) {
        let p = self.palette();
        ui.horizontal_wrapped(|ui| {
            let drag_resp = ui
                .add(
                    egui::Label::new(RichText::new("⋮⋮").color(p.muted).strong())
                        .sense(egui::Sense::drag()),
                )
                .on_hover_text("Drag to dock Inspector Right or Bottom");
            if drag_resp.drag_started() {
                self.inspector.dragging = true;
            }
            if drag_resp.drag_stopped() {
                self.inspector.dragging = false;
                if let Some(pos) = ui.ctx().pointer_latest_pos() {
                    let rect = ui.ctx().content_rect();
                    let next = if pos.y > rect.bottom() - rect.height() * 0.34 {
                        InspectorDock::Bottom
                    } else {
                        InspectorDock::Right
                    };
                    if self.layout.inspector_dock != next {
                        self.layout.inspector_dock = next;
                        self.persist_active_layout();
                    }
                }
            }
            if ui
                .selectable_label(self.inspector.tab == InspectorTab::Fields, "Fields")
                .clicked()
            {
                self.inspector.tab = InspectorTab::Fields;
            }
            if ui
                .selectable_label(self.inspector.tab == InspectorTab::Diff, "Diff")
                .clicked()
            {
                self.inspector.tab = InspectorTab::Diff;
            }
            if ui
                .selectable_label(self.inspector.tab == InspectorTab::Raw, "Raw")
                .clicked()
            {
                self.inspector.tab = InspectorTab::Raw;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let dock_label = match self.layout.inspector_dock {
                    InspectorDock::Right => "Dock Bottom",
                    InspectorDock::Bottom => "Dock Right",
                };
                if ui.small_button(dock_label).clicked() {
                    self.layout.inspector_dock = match self.layout.inspector_dock {
                        InspectorDock::Right => InspectorDock::Bottom,
                        InspectorDock::Bottom => InspectorDock::Right,
                    };
                    self.persist_active_layout();
                }
            });
        });
        if let Some(entry) = row {
            inspector_entry_meta(ui, version, entry, &p);
        }
    }

    fn inspector_actions(&mut self, ui: &mut egui::Ui, version: Version, row: &Entry) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .small_button("Copy |")
                .on_hover_text("Copy pipe-delimited FIX string for Slack/Jira.")
                .clicked()
            {
                ui.ctx().copy_text(format_pipe(&row.raw));
                self.notice = "Copied pipe-delimited FIX message to clipboard.".into();
            }
            if ui
                .small_button("Copy raw")
                .on_hover_text("Copy bytes as printable ASCII and \\xNN escapes.")
                .clicked()
            {
                ui.ctx().copy_text(escape(&row.raw));
                self.notice = "Copied raw FIX bytes to clipboard.".into();
            }
            if self.active() && Source::identify(version, row).is_some() {
                let scope = egui::UiBuilder::new()
                    .scope_id(egui::Id::unique(("inspector-execution", row.id)));
                let selection = ui
                    .scope_builder(scope, |ui| {
                        ui.menu_button("Execution actions", |ui| execution::menu(ui, version, row))
                            .inner
                            .flatten()
                    })
                    .inner;
                self.open_execution_for(version, selection);
            }
            if self.active()
                && row.direction == Direction::Sent
                && row.status == "Sent"
                && matches!(row.kind.as_str(), "D" | "G")
            {
                if ui.small_button("Use for replace").clicked() {
                    self.open_order(OrderKind::Replace, true);
                }
                if ui.small_button("Use for cancel").clicked() {
                    self.open_order(OrderKind::Cancel, true);
                }
            }
        });
    }

    fn inspector_fields_tab(&mut self, ui: &mut egui::Ui, version: Version, row: &Entry) {
        let p = self.palette();
        let diagnosis = diagnose(version, row);
        let highlight_tag = diagnosis.as_ref().and_then(|d| d.ref_tag.map(|(t, _)| t));
        if let Some(diag) = diagnosis.as_ref() {
            self.diagnosis_banner(ui, diag, row);
            ui.add_space(6.0);
        }
        exec_summary_chips(ui, version, row, &p);
        let Some(nodes) = decode_tree(version, &row.raw, highlight_tag) else {
            ui.label(
                "These bytes do not decode as a complete FIX message. Open Raw to inspect them.",
            );
            return;
        };
        render_field_nodes(ui, &nodes, 0, row.id, &p);
    }

    fn diagnosis_banner(&mut self, ui: &mut egui::Ui, diag: &Diagnosis, row: &Entry) {
        let p = self.palette();
        let color = severity_color(diag.severity, &p);
        let fill = match diag.severity {
            Severity::Error => p.sell_fill,
            _ => p.warn_fill,
        };
        let frame = egui::Frame::NONE
            .fill(fill)
            .stroke(egui::Stroke::new(1.0, color))
            .corner_radius(egui::CornerRadius::same(7))
            .inner_margin(9.0)
            .shadow(egui::Shadow {
                offset: [0, 3],
                blur: 10,
                spread: 0,
                color: egui::Color32::from_black_alpha(90),
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(&diag.title).strong().color(color));
                if let Some((tag, name)) = diag.ref_tag {
                    ui.label(
                        RichText::new(format!("RefTagID (371): {tag} ({name})"))
                            .monospace()
                            .small()
                            .color(color),
                    );
                }
                if let Some(reason) = &diag.reason {
                    ui.label(RichText::new(reason).small().color(color));
                }
                if let Some(text) = &diag.text {
                    ui.label(RichText::new(format!("Text (58): {text}")).small());
                }
                ui.horizontal(|ui| {
                    if let Some(seq) = &diag.ref_seq
                        && ui.small_button(format!("Jump to Seq #{seq}")).clicked()
                    {
                        self.jump_to_seq(row, seq);
                    }
                    if ui.small_button("Diff vs Request").clicked() {
                        self.inspector.tab = InspectorTab::Diff;
                    }
                });
            });
        paint_left_accent(ui, frame.response.rect, color, 3.0);
    }

    fn jump_to_seq(&mut self, current: &Entry, seq: &str) {
        let wanted_dir = if current.direction == Direction::Received {
            Direction::Sent
        } else {
            Direction::Received
        };
        if let Some(target) = self
            .entries
            .iter()
            .find(|e| e.direction == wanted_dir && e.seq == seq)
        {
            self.selected_row = Some(target.id);
        }
    }

    fn inspector_diff_tab(&mut self, ui: &mut egui::Ui, version: Version, row: &Entry) {
        let p = self.palette();
        let Some(diff) = diff_against_chain(version, row, &self.entries) else {
            ui.label(
                RichText::new(
                    "No related order or referenced sequence found in the current timeline window.",
                )
                .color(p.muted),
            );
            return;
        };
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Comparing against {}", diff.base_label))
                    .small()
                    .color(p.muted),
            );
            if ui.small_button("Jump to base").clicked() {
                self.selected_row = Some(diff.base_entry_id);
            }
            ui.checkbox(&mut self.inspector.diff_changes_only, "Changes only");
        });
        ui.add_space(4.0);
        egui::Grid::new(("diff-grid", row.id))
            .num_columns(4)
            .striped(true)
            .spacing([10.0, 4.0])
            .show(ui, |ui| {
                for head in ["Tag", "Field", "Base", "Selected"] {
                    ui.strong(head);
                }
                ui.end_row();
                for item in &diff.rows {
                    if self.inspector.diff_changes_only && item.kind == DiffKind::Same {
                        continue;
                    }
                    let color = match item.kind {
                        DiffKind::Same => p.muted,
                        DiffKind::Changed => p.warn,
                        DiffKind::Added => p.buy,
                        DiffKind::Removed => p.sell_bright,
                    };
                    ui.monospace(RichText::new(item.tag.to_string()).color(color));
                    ui.label(RichText::new(item.name).color(color));
                    ui.monospace(RichText::new(&item.left).color(p.muted));
                    ui.monospace(RichText::new(&item.right).color(color));
                    ui.end_row();
                }
            });
    }

    fn inspector_raw_tab(&mut self, ui: &mut egui::Ui, row: &Entry) {
        let p = self.palette();
        if row.direction == Direction::Sent && row.status != "Sent" {
            ui.label("The raw view shows the planned frame. Bytes recorded as written are shown in the byte count.");
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.inspector.raw_pipe, true, "Pipe (|)");
            ui.selectable_value(&mut self.inspector.raw_pipe, false, "SOH (\\x01)");
        });
        ui.label(
            RichText::new("SOH is \\x01. Export keeps the original byte values.")
                .small()
                .color(p.muted),
        );
        let raw = if self.inspector.raw_pipe {
            format_pipe(&row.raw)
        } else {
            escape(&row.raw)
        };
        theme::recessed_frame(&p).show(ui, |ui| {
            ui.add(
                egui::TextEdit::multiline(&mut raw.as_str())
                    .font(TextStyle::Monospace)
                    .frame(egui::Frame::NONE)
                    .desired_width(f32::INFINITY),
            );
        });
    }
}

fn inspector_entry_meta(ui: &mut egui::Ui, version: Version, entry: &Entry, p: &Palette) {
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(message_name(version, &entry.kind))
                .strong()
                .color(p.accent_bright),
        );
        ui.label(
            RichText::new(format!(
                "Seq {} · {} · {} B",
                entry.seq, entry.status, entry.transferred
            ))
            .small()
            .monospace()
            .color(p.muted),
        );
    });
}

fn exec_summary_chips(ui: &mut egui::Ui, version: Version, row: &Entry, p: &Palette) {
    if row.kind != "8" {
        return;
    }
    let mut decoder = Decoder::new(FIELDS_MAX);
    let Ok(msg) = decoder.decode(&row.raw) else {
        return;
    };
    let fields = msg.fields();
    ui.horizontal_wrapped(|ui| {
        for (tag, label) in [
            (150, "Exec"),
            (39, "Status"),
            (14, "CumQty"),
            (151, "Leaves"),
            (32, "LastQty"),
            (31, "LastPx"),
        ] {
            if let Some(value) = fields.get(tag) {
                theme::pill_badge(
                    ui,
                    &format!("{label}: {}", enum_label(version, tag, value)),
                    p.accent_bright,
                    p.accent_fill,
                    p.border_strong,
                );
            }
        }
    });
    for tag in [58, 102, 103, 373, 380] {
        if let Some(value) = fields.get(tag) {
            let name = version
                .dictionary()
                .field(tag)
                .map_or("Text", |def| def.name);
            ui.label(
                RichText::new(format!("{name}  {}", enum_label(version, tag, value))).color(p.warn),
            );
        }
    }
    ui.add_space(4.0);
}

fn render_field_nodes(
    ui: &mut egui::Ui,
    nodes: &[FieldNode],
    depth: usize,
    row_id: i64,
    p: &Palette,
) {
    egui::Grid::new(("fields-tree", row_id, depth))
        .num_columns(3)
        .striped(true)
        .spacing([10.0, 3.0])
        .show(ui, |ui| {
            if depth == 0 {
                ui.strong("Tag");
                ui.strong("Field");
                ui.strong("Value");
                ui.end_row();
            }
            for (idx, node) in nodes.iter().enumerate() {
                match node {
                    FieldNode::Scalar {
                        tag,
                        name,
                        value,
                        highlight,
                    } => {
                        let color = if *highlight { p.sell_bright } else { p.text };
                        ui.monospace(RichText::new(tag.to_string()).color(color));
                        ui.label(RichText::new(*name).color(color));
                        ui.monospace(RichText::new(value).color(color));
                        ui.end_row();
                    }
                    FieldNode::Group {
                        count_tag,
                        name,
                        count,
                        entries,
                    } => {
                        ui.monospace(RichText::new(count_tag.to_string()).color(p.accent_bright));
                        ui.label(
                            RichText::new(format!("{name} [{count}]"))
                                .strong()
                                .color(p.accent_bright),
                        );
                        ui.vertical(|ui| {
                            egui::CollapsingHeader::new(format!("{} entries", entries.len()))
                                .id_salt(("grp", row_id, depth, idx, count_tag))
                                .default_open(true)
                                .show(ui, |ui| {
                                    for (entry_idx, children) in entries.iter().enumerate() {
                                        ui.label(
                                            RichText::new(format!("#{}", entry_idx + 1))
                                                .small()
                                                .color(p.muted),
                                        );
                                        render_field_nodes(
                                            ui,
                                            children,
                                            depth + 1 + entry_idx,
                                            row_id,
                                            p,
                                        );
                                    }
                                });
                        });
                        ui.end_row();
                    }
                }
            }
        });
}

pub(super) fn message_name(version: Version, kind: &str) -> &str {
    if kind.is_empty() {
        return "Unframed data";
    }
    version
        .dictionary()
        .message(kind)
        .map_or(kind, |message| message.name)
}
