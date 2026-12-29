//! Drags, menus, dividers, and saved layouts of the docked panels, through the real frames.

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, accesskit};
use fixtester_desktop::model::dock::{DockLayout, DockPanel, Region};

use super::*;

impl Driver {
    fn bounds(&mut self, role: accesskit::Role, name: &str) -> Rect {
        let id = self.wait_for(role, name);
        let at = self.node(id).bounds().unwrap();
        #[allow(clippy::cast_possible_truncation)]
        let point = |x: f64, y: f64| egui::pos2(x as f32, y as f32);
        Rect::from_min_max(point(at.x0, at.y0), point(at.x1, at.y1))
    }

    fn pointer(&mut self, at: Pos2, pressed: Option<bool>) {
        let mut events = vec![Event::PointerMoved(at)];
        events.extend(pressed.map(|pressed| Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }));
        self.frame(events, Modifiers::NONE);
    }

    /// Presses at `from` and moves to `to` without a release.
    fn drag(&mut self, from: Pos2, to: Pos2) {
        self.pointer(from, None);
        self.pointer(from, Some(true));
        for step in [0.3, 0.7, 1.0] {
            self.pointer(from.lerp(to, step), None);
        }
    }

    fn drag_and_drop(&mut self, from: Pos2, to: Pos2) {
        self.drag(from, to);
        self.pointer(to, Some(false));
        self.settle();
    }

    /// Runs frames until the panels stop sliding.
    fn settle(&mut self) {
        self.wait_until("The panels keep sliding.", |w| !w.dock.is_active());
        self.frame(Vec::new(), Modifiers::NONE);
    }

    fn grip(&mut self, panel: DockPanel) -> Pos2 {
        let name = format!("Arrange {}", panel.label());
        self.bounds(accesskit::Role::Button, &name).center()
    }

    fn divider(&mut self, name: &str) -> Rect {
        self.bounds(accesskit::Role::Splitter, name)
    }

    fn region(&self, panel: DockPanel) -> Region {
        self.workspace.layout.dock.place(panel).region
    }

    fn saved_dock(&self) -> DockLayout {
        self.workspace.store.load_active_layout().unwrap().dock
    }
}

fn idle_workspace(path: &Path) -> Driver {
    let profile = Profile {
        name: "Desk".into(),
        version: Version::Fix44,
        role: Role::Initiator,
        sender: "CLIENT".into(),
        target: "BROKER".into(),
        address: "127.0.0.1:9500".parse().unwrap(),
        heartbeat: 30,
        dictionary: None,
    };
    let mut ui = workspace_with_profile(path, &profile);
    ui.settle();
    ui
}

#[test]
fn a_panel_drags_to_every_region_and_the_layout_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dock.db");
    let mut ui = idle_workspace(&path);
    for (to, region) in [
        (egui::pos2(600.0, 740.0), Region::Bottom),
        (egui::pos2(1180.0, 300.0), Region::Right),
        (egui::pos2(600.0, 650.0), Region::Center),
        (egui::pos2(100.0, 650.0), Region::Left),
    ] {
        let from = ui.grip(DockPanel::Inspector);
        ui.drag_and_drop(from, to);
        assert_eq!(ui.region(DockPanel::Inspector), region, "dropped at {to:?}");
        assert_eq!(ui.saved_dock(), ui.workspace.layout.dock);
    }
    // Inspector is below Sessions now, so the left column has a divider of its own.
    ui.divider("Resize Sessions and Inspector");
    let layout = ui.workspace.layout.dock.clone();
    drop(ui);
    assert_eq!(Driver::new(&path).workspace.layout.dock, layout);
}

#[test]
fn escape_or_a_release_outside_the_window_cancels_a_drag() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = idle_workspace(&dir.path().join("dock.db"));
    let before = ui.workspace.layout.dock.clone();
    let from = ui.grip(DockPanel::Inspector);
    ui.drag(from, egui::pos2(600.0, 740.0));
    assert_eq!(ui.workspace.dock.dragging, Some(DockPanel::Inspector));
    ui.key(Key::Escape, Modifiers::NONE);
    assert_eq!(ui.workspace.dock.dragging, None);
    ui.pointer(egui::pos2(600.0, 740.0), Some(false));
    ui.settle();
    assert_eq!(ui.workspace.layout.dock, before);

    let from = ui.grip(DockPanel::Inspector);
    ui.drag_and_drop(from, egui::pos2(-20.0, 300.0));
    assert_eq!(ui.workspace.layout.dock, before);
    // Timeline is the last fixed panel of the center, so it cannot leave.
    let from = ui.grip(DockPanel::Timeline);
    ui.drag_and_drop(from, egui::pos2(100.0, 650.0));
    assert_eq!(ui.workspace.layout.dock, before);
}

#[test]
fn dividers_resize_both_ways_by_pointer_and_keyboard() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dock.db");
    let mut ui = idle_workspace(&path);
    let right_before = ui.divider("Resize right column");
    let line = ui.divider("Resize left column");
    ui.drag_and_drop(line.center(), line.center() + egui::Vec2::X * 60.0);
    let moved = ui.divider("Resize left column");
    assert!((moved.left() - line.left() - 60.0).abs() < 1.0, "{moved:?}");
    assert_eq!(ui.divider("Resize right column"), right_before);

    let line = ui.divider("Resize Orders and Timeline");
    ui.drag_and_drop(line.center(), line.center() + egui::Vec2::Y * 40.0);
    let moved = ui.divider("Resize Orders and Timeline");
    assert!((moved.top() - line.top() - 40.0).abs() < 1.0, "{moved:?}");
    assert_eq!(ui.saved_dock().encode(), ui.workspace.layout.dock.encode());

    // The arrow keys move the focused divider.
    let id = ui.wait_for(accesskit::Role::Splitter, "Resize Orders and Timeline");
    ui.action(id, accesskit::Action::Focus);
    ui.frame(Vec::new(), Modifiers::NONE);
    ui.key(Key::ArrowUp, Modifiers::NONE);
    ui.key(Key::ArrowUp, Modifiers::NONE);
    ui.frame(Vec::new(), Modifiers::NONE);
    let keyed = ui.divider("Resize Orders and Timeline");
    assert!((moved.top() - keyed.top() - 32.0).abs() < 1.0, "{keyed:?}");

    drop(ui);
    let mut reopened = Driver::new(&path);
    reopened.settle();
    let after = reopened.divider("Resize Orders and Timeline");
    assert!((after.top() - keyed.top()).abs() < 1.0, "{after:?}");
}

#[test]
fn a_chosen_layout_applies_its_sizes_and_reset_restores_the_first_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = idle_workspace(&dir.path().join("dock.db"));
    let first = ui.divider("Resize left column");
    ui.drag_and_drop(first.center(), first.center() + egui::Vec2::X * 70.0);
    let mut wide = ui.workspace.layout.clone();
    wide.name = "Wide".into();
    ui.workspace.store.save_workspace_layout(&wide).unwrap();
    ui.workspace.reload_templates();

    ui.click("Layout:");
    ui.click("Reset layout");
    ui.settle();
    assert_eq!(ui.divider("Resize left column"), first);
    assert_eq!(ui.saved_dock(), DockLayout::default());

    // A saved size applies although the panel already has another one on screen.
    ui.click("Layout:");
    ui.click("Wide");
    ui.settle();
    let applied = ui.divider("Resize left column");
    assert!((applied.left() - first.left() - 70.0).abs() < 1.0);
}

#[test]
fn load_and_conformance_columns_resize_and_keep_their_width() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dock.db");
    let mut ui = idle_workspace(&path);
    for (view, name, by) in [
        (crate::ui::WorkspaceView::Load, "Resize setup", -40.0),
        (crate::ui::WorkspaceView::Tests, "Resize evidence", -40.0),
        (crate::ui::WorkspaceView::Tests, "Resize left column", 30.0),
    ] {
        ui.workspace.view = view;
        ui.frame(Vec::new(), Modifiers::NONE);
        let line = ui.divider(name);
        ui.drag_and_drop(line.center(), line.center() + egui::Vec2::X * by);
        let moved = ui.divider(name);
        assert!((moved.left() - line.left() - by).abs() < 1.0, "{name}");
    }
    let splits = ui.workspace.layout.splits;
    drop(ui);
    assert_eq!(Driver::new(&path).workspace.layout.splits, splits);
}

#[test]
fn a_squeezed_conformance_column_follows_its_divider() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = idle_workspace(&dir.path().join("dock.db"));
    ui.workspace.view = crate::ui::WorkspaceView::Tests;
    ui.workspace.layout.splits.side = 400.0;
    ui.workspace.layout.splits.evidence = 900.0;
    ui.frame(Vec::new(), Modifiers::NONE);
    // Results is at its minimum, so the left column can shrink but cannot grow.
    for (by, expected) in [(30.0, 0.0), (-20.0, -20.0), (12.0, 12.0)] {
        let line = ui.divider("Resize left column");
        let other = ui.divider("Resize evidence");
        ui.drag_and_drop(line.center(), line.center() + egui::Vec2::X * by);
        let moved = ui.divider("Resize left column").left() - line.left();
        assert!((moved - expected).abs() < 1.0, "{by}: {moved}");
        assert!((ui.divider("Resize evidence").left() - other.left()).abs() < 1.0);
    }
}

#[test]
fn a_layout_change_in_another_view_does_not_keep_the_app_animating() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = idle_workspace(&dir.path().join("dock.db"));
    ui.workspace.view = crate::ui::WorkspaceView::Load;
    ui.workspace.reset_layout();
    ui.workspace.dock.dragging = Some(DockPanel::Timeline);
    std::thread::sleep(std::time::Duration::from_millis(250));
    ui.frame(Vec::new(), Modifiers::NONE);
    assert!(!ui.workspace.dock.is_active());
}

#[test]
fn hidden_orders_give_their_space_to_the_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = idle_workspace(&dir.path().join("dock.db"));
    ui.wait_for(accesskit::Role::Label, "Orders that you send show here.");
    ui.divider("Resize Orders and Timeline");
    ui.click("Hide blotter");
    ui.settle();
    assert!(ui.find(accesskit::Role::Splitter, "Orders").is_none());
    ui.click("Show blotter");
    ui.settle();
    ui.divider("Resize Orders and Timeline");
}

#[test]
fn a_short_orders_panel_still_reaches_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("dock.db"));
    peer.send(b"0", 2, &[]);
    ui.click("New limit");
    ui.enter("Symbol", "ACME");
    ui.enter("Quantity", "10");
    ui.enter("Price", "5");
    ui.click("Send");
    peer.receive(b"D", 2);
    ui.wait_for_workspace();
    // Orders at its minimum height: the toolbar and the bulk bar take all of it.
    let line = ui.divider("Resize Orders and Timeline");
    ui.drag_and_drop(line.center(), line.center() - egui::Vec2::Y * 600.0);
    let panel_bottom = ui.divider("Resize Orders and Timeline").top();
    let grip = ui.bounds(accesskit::Role::Button, "Arrange Orders");
    ui.pointer(grip.center(), None);
    let wheel = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::Vec2::Y * -400.0,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: Modifiers::NONE,
    };
    ui.frame(vec![wheel], Modifiers::NONE);
    // egui spreads a wheel step over some frames.
    for _ in 0..60 {
        ui.frame(Vec::new(), Modifiers::NONE);
    }
    let row = ui.bounds(accesskit::Role::CheckBox, "Select FT-");
    assert!(row.bottom() <= panel_bottom, "{row:?} {panel_bottom}");
}

#[test]
fn escape_cancels_a_drag_before_it_clears_the_order_filter() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = idle_workspace(&dir.path().join("dock.db"));
    ui.workspace.order_chain = Some("FT-1".into());
    let first = ui.workspace.layout.dock.clone();
    let from = ui.grip(DockPanel::Inspector);
    ui.drag(from, egui::pos2(600.0, 740.0));
    assert_eq!(ui.workspace.dock.dragging, Some(DockPanel::Inspector));
    ui.key(Key::Escape, Modifiers::NONE);
    assert_eq!(ui.workspace.dock.dragging, None);
    ui.pointer(egui::pos2(600.0, 740.0), Some(false));
    assert_eq!(ui.workspace.layout.dock, first);
    assert_eq!(ui.workspace.order_chain.as_deref(), Some("FT-1"));
    // The next Escape clears the filter as before.
    ui.key(Key::Escape, Modifiers::NONE);
    assert_eq!(ui.workspace.order_chain, None);
}
