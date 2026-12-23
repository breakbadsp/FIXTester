use super::{kit, theme::Palette};
use egui::{Align, Layout, Rect, Response, RichText, Sense, Ui, UiBuilder, vec2};
use fixtester_desktop::design::{control, field, panel, space, stroke};
use fixtester_desktop::model::blotter::{Column, Columns};

pub(super) fn picker<C: Column>(
    ui: &mut Ui,
    label: &str,
    columns: &mut Columns<C>,
    p: &Palette,
) -> bool {
    let before = columns.clone();
    ui.menu_button(label, |ui| {
        // A menu draws inactive widgets without a border; an unchecked box would vanish.
        let border = egui::Stroke::new(stroke::THIN, p.border_strong);
        ui.visuals_mut().widgets.inactive.bg_stroke = border;
        if ui.button("Fit all columns").clicked() {
            columns.fit_all();
        }
        if ui.button("Reset to default").clicked() {
            *columns = Columns::default();
        }
        egui::ScrollArea::vertical()
            .max_height(panel::LG)
            .show(ui, |ui| {
                let shown = columns.visible().to_vec();
                egui::Grid::new("columns")
                    .num_columns(2)
                    .spacing([space::SM, space::XS])
                    .show(ui, |ui| {
                        for (at, &column) in shown.iter().enumerate() {
                            let mut on = true;
                            ui.add_enabled(
                                shown.len() > 1,
                                egui::Checkbox::new(&mut on, column.label()),
                            )
                            .on_disabled_hover_text("Keep at least one column visible.");
                            if !on {
                                columns.set_visible(column, false);
                            }
                            ui.horizontal(|ui| {
                                for (up, glyph, word, enabled) in [
                                    (true, "Up", "up", at > 0),
                                    (false, "Down", "down", at + 1 < shown.len()),
                                ] {
                                    let button =
                                        ui.add_enabled(enabled, egui::Button::new(glyph).small());
                                    let name = format!("Move {} {word}", column.label());
                                    button.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::Role::Button,
                                            enabled,
                                            &name,
                                        )
                                    });
                                    if button.on_hover_text(&name).clicked() {
                                        columns.shift(column, up);
                                    }
                                }
                            });
                            ui.end_row();
                        }
                        for column in columns.hidden() {
                            let mut on = false;
                            if ui.checkbox(&mut on, column.label()).changed() && on {
                                columns.set_visible(column, true);
                            }
                            ui.end_row();
                        }
                    });
            });
    });
    *columns != before
}

pub(super) struct Table<C> {
    widths: Vec<(C, f32)>,
    width: f32,
    prefix: f32,
}

impl<C: Column> Table<C> {
    pub(super) fn measure<R>(
        ui: &mut Ui,
        layout: &Columns<C>,
        checkboxes: bool,
        rows: &[R],
        text: impl Fn(&R, C) -> (String, f32),
    ) -> Self {
        ui.spacing_mut().item_spacing.y = 0.0;
        let prefix = if checkboxes { control::HEIGHT } else { 0.0 };
        let font = egui::TextStyle::Monospace.resolve(ui.style());
        let measure = |value| {
            ui.painter()
                .layout_no_wrap(value, font.clone(), ui.visuals().text_color())
                .size()
                .x
        };
        let widths: Vec<_> = layout
            .visible()
            .iter()
            .map(|&column| {
                let width = layout.width(column).map_or_else(
                    || {
                        let header = measure(column.label().to_owned());
                        rows.iter()
                            .map(|row| {
                                let (value, padding) = text(row, column);
                                measure(value) + padding
                            })
                            .fold(header, f32::max)
                            .ceil()
                            + space::MD * 2.0
                    },
                    f32::from,
                );
                (column, width.max(control::HEIGHT))
            })
            .collect();
        let width = widths.iter().map(|(_, w)| w).sum::<f32>() + prefix;
        ui.set_min_width(width);
        Self {
            widths,
            width,
            prefix,
        }
    }

    pub(super) fn allocate(&self, ui: &mut Ui) -> Rect {
        ui.allocate_exact_size(vec2(self.width, control::HEIGHT), Sense::hover())
            .0
    }

    pub(super) fn data_rect(&self, mut rect: Rect) -> Rect {
        rect.min.x += self.prefix;
        rect
    }

    pub(super) fn checkbox(
        &self,
        ui: &mut Ui,
        mut rect: Rect,
        checked: bool,
        name: &str,
    ) -> Response {
        rect.max.x = rect.left() + self.prefix;
        let mut cell = ui.new_child(
            UiBuilder::new()
                .max_rect(rect)
                .layout(Layout::centered_and_justified(egui::Direction::LeftToRight)),
        );
        kit::row_checkbox(&mut cell, checked, name)
    }

    fn boundaries(&self, rect: Rect) -> impl Iterator<Item = (C, Rect)> + '_ {
        let mut x = self.data_rect(rect).left();
        self.widths.iter().map(move |&(column, width)| {
            let cell = Rect::from_min_size(egui::pos2(x, rect.top()), vec2(width, rect.height()));
            x += width;
            (column, cell)
        })
    }

    pub(super) fn cells(
        &self,
        ui: &mut Ui,
        rect: Rect,
        p: &Palette,
        mut draw: impl FnMut(&mut Ui, C),
    ) {
        for (column, bounds) in self.boundaries(rect) {
            ui.painter().vline(
                bounds.right(),
                bounds.y_range(),
                egui::Stroke::new(stroke::THIN, p.border),
            );
            let area = bounds.shrink2(egui::Vec2::X * space::MD);
            let layout = if column.numeric() {
                Layout::right_to_left(Align::Center)
            } else {
                Layout::left_to_right(Align::Center)
            };
            let mut cell = ui.new_child(UiBuilder::new().max_rect(area).layout(layout));
            cell.shrink_clip_rect(area);
            draw(&mut cell, column);
        }
    }

    pub(super) fn header(
        &self,
        ui: &mut Ui,
        rect: Rect,
        layout: &mut Columns<C>,
        p: &Palette,
    ) -> bool {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::ZERO, p.surface_elevated);
        self.cells(ui, rect, p, |cell, column| {
            cell.add(
                egui::Label::new(
                    RichText::new(column.label())
                        .monospace()
                        .color(p.muted)
                        .strong(),
                )
                .truncate()
                .selectable(false),
            );
        });
        let mut save = false;
        for (column, mut bounds) in self.boundaries(rect) {
            let id = ui.make_persistent_id(("column", column.key()));
            let handle =
                Rect::from_center_size(bounds.right_center(), vec2(space::MD, bounds.height()));
            let resize = ui
                .interact(handle, id.with("resize"), Sense::click_and_drag())
                .on_hover_and_drag_cursor(egui::CursorIcon::ResizeHorizontal)
                .on_hover_text("Drag to resize. Double-click to fit values.");
            if resize.hovered() || resize.dragged() {
                ui.painter().vline(
                    bounds.right(),
                    bounds.y_range(),
                    egui::Stroke::new(stroke::THICK, p.accent),
                );
            }
            if resize.double_clicked() {
                layout.resize(column, None);
                save = true;
            } else if resize.dragged() {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let width = (bounds.width() + resize.drag_delta().x)
                    .round()
                    .max(field::XS) as u16;
                layout.resize(column, Some(width));
            }
            save |= resize.drag_stopped();
            bounds = bounds.shrink2(egui::Vec2::X * space::SM);
            let drag = ui
                .interact(bounds, id, Sense::drag())
                .on_hover_and_drag_cursor(egui::CursorIcon::Grab)
                .on_hover_text("Drag to move this column.");
            if (drag.dragged() || drag.drag_stopped())
                && let Some(pos) = ui.input(|i| i.pointer.latest_pos())
                && let Some((at, (_, target))) = self
                    .boundaries(rect)
                    .enumerate()
                    .find(|(_, (_, r))| r.contains(pos))
            {
                ui.painter()
                    .rect_filled(target, egui::CornerRadius::ZERO, p.accent_fill);
                if drag.drag_stopped() {
                    layout.move_to(column, at);
                    save = true;
                }
            }
        }
        save
    }
}
