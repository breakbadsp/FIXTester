//! Draws the docked Workstation panels, their grips and dividers, and the dividers of the
//! other two views. Positions come from [`fixtester_desktop::model::dock`].

use std::time::Instant;

use egui::{self, CursorIcon, Key, Pos2, Rect, RichText, Stroke, accesskit};
use fixtester_desktop::design::{control, dock, panel, radius, space, stroke};
use fixtester_desktop::model::dock::{
    Area, DockPanel, Drop, Frame, GAP, Region, Side, below_bar, columns, resize_columns,
};
use fixtester_desktop::store::SavedProfile;

use super::Workspace;
use super::theme::{self, Palette};

/// How long panels take to slide to a new arrangement.
const GLIDE_MS: f32 = 190.0;

#[derive(Debug, Default)]
pub(super) struct DockState {
    pub(super) dragging: Option<DockPanel>,
    /// Height of the session bar in the last frame, with the gap below it.
    bar: f32,
    /// Panel positions before the last rearrangement, while the panels slide.
    glide: Option<(Instant, Vec<(DockPanel, Rect)>)>,
    shown: Vec<(DockPanel, Rect)>,
}

impl DockState {
    pub(super) fn is_active(&self) -> bool {
        self.dragging.is_some() || self.glide.is_some()
    }

    /// Slides the panels from where they are now.
    pub(super) fn start_glide(&mut self) {
        self.glide = Some((Instant::now(), self.shown.clone()));
    }

    fn glided(&self, panel: DockPanel, target: Rect) -> Rect {
        let Some((since, from)) = &self.glide else {
            return target;
        };
        let left = theme::flash_factor(Some(*since), GLIDE_MS);
        from.iter()
            .find(|(shown, _)| *shown == panel)
            .map_or(target, |(_, start)| {
                start.lerp_towards(&target, 1.0 - left.powi(3))
            })
    }
}

/// A divider moved by the pointer or by an arrow key.
struct Moved {
    size: f32,
    done: bool,
}

/// Which way a drag or an arrow key makes the sized panel grow.
#[derive(Clone, Copy, PartialEq)]
enum Grow {
    Right,
    Left,
    Down,
    Up,
}

impl Grow {
    const fn vertical_line(self) -> bool {
        matches!(self, Self::Right | Self::Left)
    }

    fn along(self, delta: egui::Vec2) -> f32 {
        match self {
            Self::Right => delta.x,
            Self::Left => -delta.x,
            Self::Down => delta.y,
            Self::Up => -delta.y,
        }
    }
}

impl Workspace {
    pub(super) fn draw_workstation(&mut self, ui: &mut egui::Ui, saved: &SavedProfile) {
        let p = self.palette();
        let area = ui.available_rect_before_wrap();
        let frame = Frame {
            width: area.width(),
            height: area.height(),
            bar: self.dock.bar,
            orders: self.layout.show_blotter,
        };
        let regions = self.layout.dock.regions(frame);
        if let Some(center) = regions[Region::Center as usize] {
            self.draw_session_bar(ui, to_rect(area, center), saved);
        }
        let mut shown = Vec::new();
        for (panel, at) in self.layout.dock.solve(frame) {
            let rect = self.dock.glided(panel, to_rect(area, at));
            shown.push((panel, rect));
            panel_at(ui, panel.key(), rect, &p, |ui| match panel {
                DockPanel::Sessions => self.sidebar(ui, true),
                DockPanel::Orders => short_panel(ui, |ui| self.orders_panel(ui, saved)),
                DockPanel::Timeline => short_panel(ui, |ui| self.timeline(ui, saved)),
                DockPanel::Inspector => self.docked_inspector(ui, saved.profile.dialect()),
            });
            if self.dock.dragging == Some(panel) {
                let veil = theme::with_alpha(p.bg, 150);
                ui.painter().rect_filled(rect, radius::LG, veil);
            }
        }
        self.dock.shown = shown;
        if self.dock.glide.is_none() {
            self.region_dividers(ui, area, frame, &regions);
            self.stack_dividers(ui, area, frame, &regions);
        }
        self.drag_overlay(ui.ctx(), area, frame);
    }

    /// The bar takes the height that it needs, so its height is known only after it is drawn.
    fn draw_session_bar(&mut self, ui: &mut egui::Ui, center: Rect, saved: &SavedProfile) {
        let builder = egui::UiBuilder::new()
            .scope_id(egui::Id::unique("session-bar"))
            .max_rect(center);
        let drawn = ui.scope_builder(builder, |ui| self.session_bar(ui, saved));
        let bar = (drawn.response.rect.height() + GAP).min(center.height());
        if (bar - self.dock.bar).abs() > 0.5 {
            self.dock.bar = bar;
            ui.ctx().request_discard("session bar height");
        }
    }

    /// Ends a finished slide and a cancelled drag. This runs in every view: the layout menu
    /// starts a slide anywhere, and a view change can take the grip away during a drag.
    pub(super) fn settle_dock(&mut self, ctx: &egui::Context) {
        if self
            .dock
            .glide
            .as_ref()
            .is_some_and(|(since, _)| theme::flash_factor(Some(*since), GLIDE_MS) <= 0.0)
        {
            self.dock.glide = None;
        }
        if self.dock.dragging.is_some()
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Escape))
        {
            self.dock.dragging = None;
        }
        // A drag whose grip is gone ends here.
        if ctx.input(|input| !input.pointer.any_down() && !input.pointer.any_released()) {
            self.dock.dragging = None;
        }
    }

    fn region_dividers(
        &mut self,
        ui: &mut egui::Ui,
        area: Rect,
        frame: Frame,
        regions: &[Option<Area>; 4],
    ) {
        for (region, grow) in [
            (Region::Left, Grow::Right),
            (Region::Right, Grow::Left),
            (Region::Bottom, Grow::Up),
        ] {
            let Some(at) = regions[region as usize] else {
                continue;
            };
            let rect = to_rect(area, at);
            let (line, size) = match grow {
                Grow::Right => (
                    Rect::from_x_y_ranges(rect.right()..=rect.right() + GAP, rect.y_range()),
                    at.w,
                ),
                Grow::Left => (
                    Rect::from_x_y_ranges(rect.left() - GAP..=rect.left(), rect.y_range()),
                    at.w,
                ),
                _ => (
                    Rect::from_x_y_ranges(rect.x_range(), rect.top() - GAP..=rect.top()),
                    at.h,
                ),
            };
            let name = match region {
                Region::Bottom => "Resize bottom row".to_owned(),
                _ => format!("Resize {} column", region.label().to_lowercase()),
            };
            if let Some(moved) = divider(ui, &name, line, grow, size, &self.palette()) {
                self.layout.dock.resize_region(region, moved.size, frame);
                self.save_after(&moved);
            }
        }
    }

    fn stack_dividers(
        &mut self,
        ui: &mut egui::Ui,
        area: Rect,
        frame: Frame,
        regions: &[Option<Area>; 4],
    ) {
        for region in Region::ALL {
            let Some(at) = regions[region as usize] else {
                continue;
            };
            let at = below_bar(region, at, frame.bar);
            let stack = self.layout.dock.stack(region, at, frame.orders);
            for pair in stack.windows(2) {
                let (upper, rect) = (pair[0].0, to_rect(area, pair[0].1));
                let line =
                    Rect::from_x_y_ranges(rect.x_range(), rect.bottom()..=rect.bottom() + GAP);
                let name = format!("Resize {} and {}", upper.label(), pair[1].0.label());
                let height = pair[0].1.h;
                if let Some(moved) = divider(ui, &name, line, Grow::Down, height, &self.palette()) {
                    self.layout
                        .dock
                        .resize_stack(upper, moved.size, at.h, frame.orders);
                    self.save_after(&moved);
                }
            }
        }
    }

    fn save_after(&self, moved: &Moved) {
        if moved.done {
            self.persist_active_layout();
        }
    }

    /// The handle of a docked panel: drag it to move the panel, click it for the same moves as
    /// a menu. `title` is part of the handle.
    pub(super) fn grip(&mut self, ui: &mut egui::Ui, panel: DockPanel, title: Option<&str>) {
        let p = self.palette();
        let (rect, grip) = ui.allocate_exact_size(
            egui::vec2(space::XL, control::HEIGHT),
            egui::Sense::click_and_drag(),
        );
        let name = format!("Arrange {}", panel.label());
        grip.widget_info(|| egui::WidgetInfo::labeled(accesskit::Role::Button, true, &name));
        let mut handle = grip.clone();
        if let Some(title) = title {
            let text = RichText::new(title).strong().color(p.accent_bright);
            handle = handle.union(
                ui.add(
                    egui::Label::new(text)
                        .selectable(false)
                        .sense(egui::Sense::drag()),
                ),
            );
        }
        let lit = handle.hovered() || grip.has_focus() || self.dock.dragging == Some(panel);
        let color = if lit { p.accent_bright } else { p.muted };
        paint_grip(ui, rect, color);
        if grip.has_focus() {
            let outline = Stroke::new(stroke::THIN, p.accent);
            ui.painter()
                .rect_stroke(rect, radius::SM, outline, egui::StrokeKind::Inside);
        }
        if handle.drag_started() {
            self.dock.dragging = Some(panel);
        }
        if handle.drag_stopped() && self.dock.dragging == Some(panel) {
            self.drop_dragged(ui.ctx(), panel);
        }
        egui::Popup::menu(&grip).show(|ui| self.arrange_menu(ui, panel));
        handle
            .on_hover_cursor(CursorIcon::Grab)
            .on_hover_text("Drag to move this panel. Click for options.");
    }

    fn arrange_menu(&mut self, ui: &mut egui::Ui, panel: DockPanel) {
        let orders = self.layout.show_blotter;
        let here = self.layout.dock.place(panel).region;
        let mut target = None;
        for region in Region::ALL {
            let allowed = region != here && self.layout.dock.can_move(panel, region);
            let kind = if region == Region::Bottom {
                "row"
            } else {
                "column"
            };
            let label = format!("{} {kind}", region.label());
            let button = ui.add_enabled(allowed, egui::Button::new(label).selected(region == here));
            if button
                .on_disabled_hover_text(if region == here {
                    "The panel is here now."
                } else {
                    "Move another panel to the center first."
                })
                .clicked()
            {
                let index = self.layout.dock.slots(region).len();
                target = Some(Drop { region, index });
            }
        }
        ui.separator();
        for (label, up) in [("Move up", true), ("Move down", false)] {
            let drop = self.layout.dock.shifted(panel, up, orders);
            if ui
                .add_enabled(drop.is_some(), egui::Button::new(label))
                .clicked()
            {
                target = drop;
            }
        }
        if let Some(drop) = target {
            self.move_panel(panel, drop);
            ui.close();
        }
    }

    fn move_panel(&mut self, panel: DockPanel, drop: Drop) {
        if self.layout.dock.move_panel(panel, drop) {
            self.dock.start_glide();
            self.persist_active_layout();
        }
    }

    pub(super) fn reset_layout(&mut self) {
        self.dock.start_glide();
        self.layout.reset_panels();
        self.persist_active_layout();
    }

    fn drop_dragged(&mut self, ctx: &egui::Context, panel: DockPanel) {
        self.dock.dragging = None;
        let Some((area, frame)) = self.workstation_frame(ctx) else {
            return;
        };
        let Some(pos) = ctx.pointer_latest_pos() else {
            return;
        };
        let at = pos - area.min;
        if let Some(drop) = self.layout.dock.drop_at(panel, frame, at.x, at.y) {
            self.move_panel(panel, drop);
        }
    }

    /// The area and frame of the last drawn Workstation, for a drop inside a panel.
    fn workstation_frame(&self, ctx: &egui::Context) -> Option<(Rect, Frame)> {
        let id = egui::Id::unique("dock-area");
        let area = ctx.data(|data| data.get_temp::<Rect>(id))?;
        let frame = Frame {
            width: area.width(),
            height: area.height(),
            bar: self.dock.bar,
            orders: self.layout.show_blotter,
        };
        Some((area, frame))
    }

    /// Shows where the dragged panel would go, at its exact new size, and a tag at the pointer.
    fn drag_overlay(&self, ctx: &egui::Context, area: Rect, frame: Frame) {
        let id = egui::Id::unique("dock-area");
        ctx.data_mut(|data| data.insert_temp(id, area));
        let (Some(panel), Some(pos)) = (self.dock.dragging, ctx.pointer_latest_pos()) else {
            return;
        };
        let p = self.palette();
        let at = pos - area.min;
        let drop = self.layout.dock.drop_at(panel, frame, at.x, at.y);
        ctx.set_cursor_icon(if drop.is_some() {
            CursorIcon::Grabbing
        } else {
            CursorIcon::NotAllowed
        });
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("dock-overlay"),
        ));
        if let Some(target) = drop.and_then(|drop| self.layout.dock.preview(panel, drop, frame)) {
            let rect = eased_rect(ctx, to_rect(area, target));
            painter.rect(
                rect,
                radius::LG,
                theme::with_alpha(p.accent, 44),
                Stroke::new(stroke::THICK, p.accent_bright),
                egui::StrokeKind::Inside,
            );
        }
        let (fg, border) = if drop.is_some() {
            (p.text, p.accent)
        } else {
            (p.muted, p.border_strong)
        };
        let font = egui::TextStyle::Button.resolve(&ctx.global_style());
        let text = painter.layout_no_wrap(panel.label().to_owned(), font, fg);
        let tag = Rect::from_min_size(
            pos + egui::vec2(space::LG, space::LG),
            text.size() + egui::vec2(space::XXL + space::LG, space::LG),
        );
        painter.add(theme::shadow(&p, space::SM, space::XL).as_shape(tag, radius::LG));
        painter.rect(
            tag,
            radius::LG,
            p.surface_elevated,
            Stroke::new(stroke::THIN, border),
            egui::StrokeKind::Inside,
        );
        let dots = Rect::from_min_size(tag.min, egui::vec2(space::XXL, tag.height()));
        paint_grip_with(&painter, dots, p.accent_bright);
        let text_at = egui::pos2(dots.right(), tag.center().y - text.size().y / 2.0);
        painter.galley(text_at, text, fg);
    }

    /// The columns of Load and Conformance: the sidebar, the main view, and a right panel.
    pub(super) fn side_columns(&mut self, ui: &mut egui::Ui, right: bool) -> [Rect; 3] {
        let p = self.palette();
        let center_min = if right {
            dock::CENTER
        } else {
            dock::SETUP + GAP + dock::TABLE
        };
        let area = ui.available_rect_before_wrap();
        let side = Side {
            wish: self.layout.splits.side,
            min: dock::SIDE,
        };
        let evidence = Side {
            wish: self.layout.splits.evidence,
            min: dock::TABLE,
        };
        let sides = [Some(side), right.then_some(evidence)];
        let (left_w, center_w, right_w) = columns(area.width(), sides[0], center_min, sides[1]);
        let left_w = left_w.unwrap_or_default();
        let column = |x: f32, w: f32| {
            Rect::from_min_size(
                egui::pos2(area.left() + x, area.top()),
                egui::vec2(w, area.height()),
            )
        };
        let rects = [
            column(0.0, left_w),
            column(left_w + GAP, center_w),
            column(left_w + center_w + GAP * 2.0, right_w.unwrap_or_default()),
        ];
        let line = column(left_w, GAP);
        let resize = |own, size| resize_columns(area.width(), sides, center_min, own, size);
        if let Some(moved) = divider(ui, "Resize left column", line, Grow::Right, left_w, &p) {
            self.set_side_columns(resize(0, moved.size));
            self.save_after(&moved);
        }
        if let Some(width) = right_w {
            let line = column(left_w + center_w + GAP, GAP);
            if let Some(moved) = divider(ui, "Resize evidence", line, Grow::Left, width, &p) {
                self.set_side_columns(resize(1, moved.size));
                self.save_after(&moved);
            }
        }
        rects
    }

    fn set_side_columns(&mut self, [side, evidence]: [Option<Side>; 2]) {
        let splits = &mut self.layout.splits;
        splits.side = side.map_or(splits.side, |side| side.wish);
        splits.evidence = evidence.map_or(splits.evidence, |side| side.wish);
    }

    /// The setup and report columns of Load, inside `area`.
    pub(super) fn load_columns(&mut self, ui: &mut egui::Ui, area: Rect) -> [Rect; 2] {
        let p = self.palette();
        let side = Side {
            wish: self.layout.splits.setup,
            min: dock::SETUP,
        };
        let sides = [Some(side), None];
        let (setup, report, _) = columns(area.width(), sides[0], dock::TABLE, None);
        let setup = setup.unwrap_or_default();
        let column = |x: f32, w: f32| {
            Rect::from_min_size(
                egui::pos2(area.left() + x, area.top()),
                egui::vec2(w, area.height()),
            )
        };
        let line = column(setup, GAP);
        if let Some(moved) = divider(ui, "Resize setup", line, Grow::Right, setup, &p) {
            let [setup, _] = resize_columns(area.width(), sides, dock::TABLE, 0, moved.size);
            self.layout.splits.setup = setup.map_or(side.wish, |side| side.wish);
            self.save_after(&moved);
        }
        [column(0.0, setup), column(setup + GAP, report)]
    }
}

fn to_rect(area: Rect, at: Area) -> Rect {
    Rect::from_min_size(area.min + egui::vec2(at.x, at.y), egui::vec2(at.w, at.h))
}

/// Slides the drop highlight between two targets.
fn eased_rect(ctx: &egui::Context, target: Rect) -> Rect {
    let id = egui::Id::unique("dock-preview");
    let ease = |part: &str, value| ctx.animate_value_with_time(id.with(part), value, 0.09);
    Rect::from_min_max(
        egui::pos2(ease("x0", target.left()), ease("y0", target.top())),
        egui::pos2(ease("x1", target.right()), ease("y1", target.bottom())),
    )
}

/// The height of the rows below a table header: the rest of the panel, or a few rows in a
/// panel that is too short. See [`short_panel`].
pub(super) fn rows_height(ui: &egui::Ui) -> f32 {
    ui.available_height().max(panel::XS)
}

/// Scrolls a whole table panel that is too short for its toolbar and a few rows.
fn short_panel(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::ScrollArea::vertical()
        .id_salt("short-panel")
        .auto_shrink(false)
        .show(ui, add);
}

/// A rounded panel of exactly `rect`. Content that does not fit is cut at the panel edge.
pub(super) fn panel_at<R>(
    ui: &mut egui::Ui,
    id: &str,
    rect: Rect,
    p: &Palette,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.painter().rect(
        rect,
        radius::LG,
        p.surface,
        Stroke::new(stroke::THIN, p.border),
        egui::StrokeKind::Inside,
    );
    let inner = rect.shrink2(egui::Vec2::splat(space::MD).min(rect.size() / 2.0));
    let builder = egui::UiBuilder::new()
        .scope_id(egui::Id::unique(("panel", id)))
        .max_rect(inner);
    let mut child = ui.new_child(builder);
    child.set_clip_rect(inner.expand(space::XS).intersect(ui.clip_rect()));
    add(&mut child)
}

/// A divider in the gap `line` that sizes one panel, now `size`. Drag it, or focus it and use
/// the arrow keys.
fn divider(
    ui: &mut egui::Ui,
    name: &str,
    line: Rect,
    grow: Grow,
    size: f32,
    p: &Palette,
) -> Option<Moved> {
    let id = egui::Id::unique(("divider", name));
    let response = ui.interact(line, id, egui::Sense::click_and_drag());
    response.widget_info(|| egui::WidgetInfo::labeled(accesskit::Role::Splitter, true, name));
    if response.clicked() {
        response.request_focus();
    }
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            id,
            egui::EventFilter {
                horizontal_arrows: grow.vertical_line(),
                vertical_arrows: !grow.vertical_line(),
                ..Default::default()
            },
        );
    });
    let lit = response.hovered() || response.dragged() || response.has_focus();
    let light = if response.dragged() {
        1.0
    } else {
        ui.ctx().animate_bool_with_time(id.with("light"), lit, 0.12)
    };
    paint_divider(ui, line, grow, light, p);
    let response = response.on_hover_and_drag_cursor(if grow.vertical_line() {
        CursorIcon::ResizeHorizontal
    } else {
        CursorIcon::ResizeVertical
    });

    let start = id.with("start");
    if response.drag_started() {
        ui.data_mut(|data| data.insert_temp(start, size));
    }
    if response.dragged() || response.drag_stopped() {
        let from = ui.data(|data| data.get_temp(start)).unwrap_or(size);
        let done = response.drag_stopped();
        return match response.total_drag_delta() {
            Some(delta) => Some(Moved {
                size: from + grow.along(delta),
                done,
            }),
            None => done.then_some(Moved { size, done }),
        };
    }
    if !response.has_focus() {
        return None;
    }
    let step = ui.input_mut(|input| {
        let mut pressed = |key| f32::from(u8::from(input.consume_key(egui::Modifiers::NONE, key)));
        egui::vec2(
            pressed(Key::ArrowRight) - pressed(Key::ArrowLeft),
            pressed(Key::ArrowDown) - pressed(Key::ArrowUp),
        ) * space::XL
    });
    (grow.along(step).abs() > 0.0).then(|| Moved {
        size: size + grow.along(step),
        done: true,
    })
}

/// A short handle when `light` is 0; the full line in the accent color when it is 1.
fn paint_divider(ui: &egui::Ui, line: Rect, grow: Grow, light: f32, p: &Palette) {
    let length = if grow.vertical_line() {
        line.height()
    } else {
        line.width()
    };
    let half = egui::lerp(space::LG.min(length / 2.0)..=length / 2.0, light);
    let width = egui::lerp(space::XS..=space::XS + stroke::THIN, light) / 2.0;
    let color = theme::lerp_color(p.border_strong, p.accent, light);
    let size = if grow.vertical_line() {
        egui::vec2(width, half)
    } else {
        egui::vec2(half, width)
    };
    let mark = Rect::from_center_size(line.center(), size * 2.0);
    ui.painter().rect_filled(mark, radius::SM, color);
}

fn paint_grip(ui: &egui::Ui, rect: Rect, color: egui::Color32) {
    paint_grip_with(ui.painter(), rect, color);
}

/// Six dots in two columns.
fn paint_grip_with(painter: &egui::Painter, rect: Rect, color: egui::Color32) {
    let center: Pos2 = rect.center();
    for x in [-1.0, 1.0] {
        for y in [-1.0, 0.0, 1.0] {
            let dot = center + egui::vec2(x * space::XS, y * (space::SM + stroke::THIN));
            painter.circle_filled(dot, stroke::THIN + stroke::THIN / 4.0, color);
        }
    }
}
