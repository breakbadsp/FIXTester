#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines
)]

use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use egui::{self, Event, Key, Modifiers, accesskit};
use fix_codec::Decoder;
use fix_dict::Version;
use fix_session::Role;
use fixtester_desktop::model::blotter::BlotterColumn;
use fixtester_desktop::model::bulk;
use fixtester_desktop::model::{Order, OrderKind, OrderValues, Profile};
use fixtester_desktop::transport::{Handle, Send};

use super::Workspace;

#[path = "../../tests/support/wire.rs"]
mod wire;
use wire::Wire;

struct Driver {
    workspace: Workspace,
    context: egui::Context,
    nodes: Vec<(accesskit::NodeId, accesskit::Node)>,
    /// Pointer activations of controls: each accesskit Click.
    clicks: usize,
}

impl Driver {
    fn new(path: &Path) -> Self {
        let context = egui::Context::default();
        super::style(&context);
        context.enable_accesskit();
        let mut driver = Self {
            workspace: Workspace::open(path, None).unwrap(),
            context,
            nodes: Vec::new(),
            clicks: 0,
        };
        driver.frame(Vec::new(), Modifiers::NONE);
        driver
    }

    fn frame(&mut self, mut events: Vec<Event>, modifiers: Modifiers) {
        events.insert(0, Event::ModifiersChanged(modifiers));
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 760.0),
            )),
            events,
            ..Default::default()
        };
        let mut result = self.context.run_ui(input, |ui| self.workspace.draw(ui));
        result.textures_delta.clear();
        self.nodes = result.platform_output.accesskit_update.unwrap().nodes;
    }

    fn find(&self, role: accesskit::Role, text: &str) -> Option<accesskit::NodeId> {
        let lookup = |exact: bool| {
            self.nodes.iter().find_map(|(id, node)| {
                let matches = |node: &accesskit::Node| {
                    let names = [node.label().or_else(|| node.value()), node.placeholder()];
                    names.into_iter().flatten().any(|value| {
                        if exact {
                            value == text
                        } else {
                            value.contains(text)
                        }
                    })
                };
                let has_label = node.labelled_by().iter().any(|label| {
                    self.nodes
                        .iter()
                        .any(|(id, node)| id == label && matches(node))
                });
                (node.role() == role && (has_label || matches(node))).then_some(*id)
            })
        };
        lookup(true).or_else(|| lookup(false))
    }

    fn wait_for(&mut self, role: accesskit::Role, text: &str) -> accesskit::NodeId {
        let since = Instant::now();
        loop {
            self.frame(Vec::new(), Modifiers::NONE);
            if let Some(node) = self.find(role, text) {
                return node;
            }
            assert!(
                since.elapsed() < Duration::from_secs(4),
                "No {role:?} containing {text:?}"
            );
            thread::sleep(Duration::from_millis(16));
        }
    }

    fn action(&mut self, id: accesskit::NodeId, action: accesskit::Action) {
        self.clicks += usize::from(action == accesskit::Action::Click);
        self.frame(
            vec![Event::AccessKitActionRequest(accesskit::ActionRequest {
                action,
                target_node: id,
                target_tree: accesskit::TreeId::ROOT,
                data: None,
            })],
            Modifiers::NONE,
        );
    }

    fn node(&self, id: accesskit::NodeId) -> &accesskit::Node {
        &self.nodes.iter().find(|(node, _)| *node == id).unwrap().1
    }

    /// Picks the option of the dropdown `label` whose hover text is `hover`. A label alone can
    /// match another button, such as Stop.
    fn choose(&mut self, label: &str, hover: &str) {
        let dropdown = self.wait_for(accesskit::Role::ComboBox, label);
        self.action(dropdown, accesskit::Action::Click);
        let since = Instant::now();
        let option = loop {
            self.frame(Vec::new(), Modifiers::NONE);
            if let Some((id, _)) = self
                .nodes
                .iter()
                .find(|(_, node)| node.description() == Some(hover))
            {
                break *id;
            }
            assert!(
                since.elapsed() < Duration::from_secs(4),
                "No option {hover:?} in {label}"
            );
        };
        self.action(option, accesskit::Action::Click);
    }

    fn click(&mut self, text: &str) {
        let id = self.wait_for(accesskit::Role::Button, text);
        self.action(id, accesskit::Action::Click);
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) {
        for pressed in [true, false] {
            self.frame(
                vec![Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed,
                    repeat: false,
                    modifiers,
                }],
                modifiers,
            );
        }
    }

    fn enter(&mut self, label: &str, text: &str) {
        let id = self.wait_for(accesskit::Role::TextInput, label);
        self.action(id, accesskit::Action::Focus);
        self.replace_text(text);
    }

    fn enter_additional_tags(&mut self, text: &str) {
        let disclosure = self.wait_for(accesskit::Role::DisclosureTriangle, "Additional FIX tags");
        self.action(disclosure, accesskit::Action::Click);
        self.enter("Tag=Value pairs separated by semicolons", text);
    }

    fn wait_for_stopped(&mut self) {
        let since = Instant::now();
        loop {
            self.frame(Vec::new(), Modifiers::NONE);
            if self
                .workspace
                .selected
                .is_some_and(|id| !self.workspace.sessions.is_running(id))
            {
                return;
            }
            assert!(
                since.elapsed() < Duration::from_secs(4),
                "The session did not stop."
            );
            thread::sleep(Duration::from_millis(16));
        }
    }

    fn wait_for_workspace(&mut self) {
        let since = Instant::now();
        loop {
            self.frame(Vec::new(), Modifiers::NONE);
            if self.workspace.dialog.is_none() {
                return;
            }
            assert!(
                since.elapsed() < Duration::from_secs(4),
                "The dialog did not close."
            );
            thread::sleep(Duration::from_millis(16));
        }
    }

    fn assert_selected_reference(&mut self, reference: &[u8]) {
        self.wait_for(accesskit::Role::Label, "OrigClOrdID (read-only)");
        self.wait_for(
            accesskit::Role::Label,
            std::str::from_utf8(reference).unwrap(),
        );
        assert!(
            self.find(accesskit::Role::TextInput, "OrigClOrdID")
                .is_none()
        );
    }

    fn toggled(&self, id: accesskit::NodeId) -> Option<accesskit::Toggled> {
        self.nodes
            .iter()
            .find(|(node_id, _)| *node_id == id)
            .and_then(|(_, node)| node.toggled())
    }

    /// Runs frames until `done` holds, for at most 4 s.
    fn wait_until(&mut self, what: &str, done: impl Fn(&Workspace) -> bool) {
        let since = Instant::now();
        loop {
            self.frame(Vec::new(), Modifiers::NONE);
            if done(&self.workspace) {
                return;
            }
            assert!(since.elapsed() < Duration::from_secs(4), "{what}");
            thread::sleep(Duration::from_millis(16));
        }
    }

    fn click_with(&mut self, role: accesskit::Role, text: &str, modifiers: Modifiers) {
        let id = self.wait_for(role, text);
        self.clicks += 1;
        self.frame(
            vec![Event::AccessKitActionRequest(accesskit::ActionRequest {
                action: accesskit::Action::Click,
                target_node: id,
                target_tree: accesskit::TreeId::ROOT,
                data: None,
            })],
            modifiers,
        );
    }

    fn replace_text(&mut self, text: &str) {
        self.key(Key::A, Modifiers::COMMAND);
        if text.is_empty() {
            self.key(Key::Backspace, Modifiers::NONE);
        } else {
            self.frame(vec![Event::Text(text.into())], Modifiers::NONE);
        }
    }
}

#[test]
fn load_sessions_are_chosen_by_order_direction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let client = Profile {
        name: "Trader".into(),
        role: Role::Initiator,
        sender: "CLIENT".into(),
        target: "BROKER".into(),
        version: Version::Fix44,
        address: "127.0.0.1:9500".parse().unwrap(),
        heartbeat: 30,
        dictionary: None,
    };
    let broker = Profile {
        name: "Venue".into(),
        role: Role::Acceptor,
        sender: client.target.clone(),
        target: client.sender.clone(),
        ..client.clone()
    };
    let mut store = fixtester_desktop::store::Store::open(&path).unwrap();
    store.save_profile(None, &client).unwrap();
    store.save_profile(None, &broker).unwrap();
    drop(store);
    let mut ui = Driver::new(&path);
    ui.workspace.view = super::WorkspaceView::Load;
    ui.wait_for(accesskit::Role::Label, "Select at least one FIX session");
    for (name, summary) in [
        ("Venue", "Receive orders: Venue"),
        ("Trader", "Send orders: Trader"),
    ] {
        let id = ui.wait_for(accesskit::Role::CheckBox, name);
        ui.action(id, accesskit::Action::Click);
        ui.wait_for(accesskit::Role::Label, summary);
    }
    let id = ui.wait_for(accesskit::Role::CheckBox, "Venue");
    ui.action(id, accesskit::Action::Click);
    ui.wait_for(accesskit::Role::Label, "Receive orders: None");
    ui.wait_for(accesskit::Role::Label, "Send orders: Trader");
    ui.click("Create Loopback Pair");
    ui.wait_for(accesskit::Role::Label, "Send orders: Loopback Client");
    ui.wait_for(accesskit::Role::Label, "Receive orders: Loopback Broker");
    assert!(
        ui.find(accesskit::Role::Label, "Send orders: Trader")
            .is_none()
    );
    assert_eq!(ui.workspace.store.profiles().unwrap().len(), 4);
}

#[test]
fn load_global_groups_prefill_new_tests_and_save_without_touching_other_groups() {
    use fixtester_desktop::load::{LoadGlobals, globals};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = fixtester_desktop::store::Store::open(&path).unwrap();
    let uat = LoadGlobals {
        label: "UAT".into(),
        symbols: "IBM,ORCL".into(),
        customer: "C1".into(),
        account: "ACC-9".into(),
        additional_tags: "100=XNYS".into(),
        suite: None,
    };
    globals::save_group(&store, uat.clone(), false).unwrap();
    drop(store);

    let mut ui = Driver::new(&path);
    ui.workspace.view = super::WorkspaceView::Load;
    ui.wait_for(accesskit::Role::Button, "Save to group");
    let orders = &ui.workspace.load_panel.config.orders;
    assert_eq!(
        LoadGlobals::from_orders("UAT", orders),
        uat,
        "a new test starts from the default group"
    );

    ui.workspace.load_panel.config.orders.symbols = "TSLA".into();
    ui.enter("UAT", "Desk");
    ui.click("Save to group");
    let book = globals::load_book(&ui.workspace.store).unwrap();
    assert_eq!(book.group("Desk").unwrap().symbols, "TSLA");
    assert_eq!(book.group("UAT"), Some(&uat));
    assert_eq!(book.default_label, "UAT");

    ui.click("Make default");
    let book = globals::load_book(&ui.workspace.store).unwrap();
    assert_eq!(book.default_label, "Desk");
    let built_in = fixtester_desktop::load::report::list_presets(&ui.workspace.store).unwrap();
    assert_eq!(built_in[0].config.orders.symbols, "TSLA");

    ui.click("Delete");
    let book = globals::load_book(&ui.workspace.store).unwrap();
    assert!(book.group("Desk").is_none());
    assert_eq!(book.groups, vec![uat]);
}

#[test]
fn load_guide_preserves_the_run_setup() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = Driver::new(&dir.path().join("test.db"));
    ui.workspace.view = super::WorkspaceView::Load;
    ui.workspace.load_panel.config.name = "Morning run".into();
    ui.click("Guide");
    ui.enter("Search guide", "Drain Timeout (s)");
    ui.wait_for(accesskit::Role::Label, "Unacked (Orphan)");
    ui.enter("Search guide", "histogram");
    ui.wait_for(accesskit::Role::Label, "Reading the report");
    assert!(ui.find(accesskit::Role::Label, "Getting started").is_none());
    ui.enter("Search guide", "backpressure");
    ui.wait_for(accesskit::Role::Label, "Per-Session Telemetry");
    ui.key(Key::Escape, Modifiers::NONE);
    ui.wait_for(accesskit::Role::TextInput, "Morning run");
    assert!(
        ui.find(accesskit::Role::Label, "Per-Session Telemetry")
            .is_none()
    );
}

#[test]
fn workspace_new_report_replace_and_cancel() {
    order_flow(false);
}

#[test]
fn an_open_order_draft_keeps_its_original_session() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("test.db"));
    let second = Profile {
        name: "Second profile".into(),
        sender: "OTHER".into(),
        ..peer.profile.clone()
    };
    let second_id = ui.workspace.store.save_profile(None, &second).unwrap();
    ui.workspace.profiles = ui.workspace.store.profiles().unwrap();

    ui.key(Key::N, Modifiers::CTRL);
    ui.enter("Symbol", "ORIGINAL");
    ui.enter("Quantity", "10");
    ui.enter("Limit price", "12.50");
    // Inject a selection update while the modal owns the user's input.
    ui.workspace.select(second_id);
    ui.click("Send");
    let raw = peer.receive(b"D", 2);
    ui.wait_for_workspace();
    let mut decoder = Decoder::new(256);
    assert_eq!(
        decoder.decode(&raw).unwrap().fields().get(55),
        Some(b"ORIGINAL".as_slice())
    );
    assert_eq!(ui.workspace.selected, Some(second_id));
    ui.wait_for(accesskit::Role::Button, "Connect");
}

#[test]
fn workspace_price_only_replace_keeps_selected_instructions() {
    order_flow(true);
}

/// The basic trading path must keep working: ticket, ack in the blotter, single-row Replace
/// and Cancel, the order's raw FIX, and a round trip through the other tabs.
/// `workspace_new_report_replace_and_cancel` covers the keyboard Replace and Cancel.
#[test]
fn basic_trading_journey_ticket_blotter_replace_cancel_inspector_and_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("journey.db"));
    ui.click("New limit");
    ui.enter("Symbol", "BULK");
    ui.enter("Quantity", "100");
    ui.enter("Limit price", "10.00");
    ui.click("Send");
    let original = String::from_utf8(field(&peer.receive(b"D", 2), 11)).unwrap();
    ui.wait_for_workspace();
    report(&mut peer, 2, &original, None, b"0");
    wait_for_blotter_status(&mut ui, "New");

    ui.click("Replace…");
    ui.assert_selected_reference(original.as_bytes());
    ui.enter("Limit price", "10.25");
    ui.click("Send");
    let raw = peer.receive(b"G", 3);
    ui.wait_for_workspace();
    assert_eq!(field(&raw, 41), original.as_bytes());
    assert_eq!(field(&raw, 44), b"10.25");
    let replace = String::from_utf8(field(&raw, 11)).unwrap();
    report(&mut peer, 3, &replace, Some(&original), b"5");
    wait_for_blotter_status(&mut ui, "Replaced");

    ui.click("Cancel…");
    ui.assert_selected_reference(replace.as_bytes());
    ui.click("Send");
    let raw = peer.receive(b"F", 4);
    ui.wait_for_workspace();
    assert_eq!(field(&raw, 41), replace.as_bytes());
    let cancel = String::from_utf8(field(&raw, 11)).unwrap();
    report(&mut peer, 4, &cancel, Some(&replace), b"4");
    wait_for_blotter_status(&mut ui, "Canceled");

    ui.click("NewOrderSingle");
    ui.click("Raw");
    ui.wait_for(
        accesskit::Role::MultilineTextInput,
        &format!("|11={original}|"),
    );
    ui.click("Fields");

    ui.click("Load & Benchmark");
    ui.wait_for(accesskit::Role::Button, "Start Load Test");
    ui.click("FIX Conformance");
    ui.wait_for(accesskit::Role::Button, "Import recording");
    ui.click("Workstation");
    wait_for_blotter_status(&mut ui, "Canceled");
    assert_eq!(ui.workspace.notice, "");
}

/// Waits for a blotter Status pill. The timeline shows the same text, but never alone.
fn wait_for_blotter_status(ui: &mut Driver, status: &str) {
    let pill = format!("[{status}]");
    let since = Instant::now();
    while !ui
        .nodes
        .iter()
        .any(|(_, node)| node.label().or_else(|| node.value()) == Some(&pill))
    {
        assert!(
            since.elapsed() < Duration::from_secs(4),
            "No blotter row shows {pill}"
        );
        thread::sleep(Duration::from_millis(16));
        ui.frame(Vec::new(), Modifiers::NONE);
    }
}

fn connected_workspace(path: &Path) -> (Driver, Wire) {
    connected_workspace_version(path, Version::Fix44)
}

fn connected_workspace_version(path: &Path, version: Version) -> (Driver, Wire) {
    let (mut ui, addr, profile) = saved_initiator(path, version);
    ui.key(Key::F5, Modifiers::NONE);
    let mut peer = Wire::new(accept(&addr), &profile);
    peer.receive(b"A", 1);
    peer.logon(1, false);
    ui.wait_for(accesskit::Role::Label, "Logon complete.");
    (ui, peer)
}

/// A saved, stopped, selected initiator profile and the listener of its peer.
fn saved_initiator(path: &Path, version: Version) -> (Driver, TcpListener, Profile) {
    let addr = TcpListener::bind("127.0.0.1:0").unwrap();
    let profile = Profile {
        name: "Loopback example".into(),
        version,
        role: Role::Initiator,
        sender: "TRAINER".into(),
        target: "VENUE".into(),
        address: addr.local_addr().unwrap(),
        heartbeat: 30,
        dictionary: None,
    };
    let mut ui = Driver::new(path);
    ui.click("Add profile");
    if version != Version::Fix44 {
        ui.click(version.begin_string());
    }
    ui.enter("Name", &profile.name);
    ui.enter("SenderCompID", &profile.sender);
    ui.enter("TargetCompID", &profile.target);
    ui.enter("Peer address", &profile.address.to_string());
    ui.click("Save profile");
    ui.wait_for_workspace();
    (ui, addr, profile)
}

/// Accepts the connection of the selected initiator profile.
fn accept(listener: &TcpListener) -> std::net::TcpStream {
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    start.elapsed() < Duration::from_secs(4),
                    "FIXTester did not connect."
                );
                thread::sleep(Duration::from_millis(15));
            }
            Err(error) => panic!("{error}"),
        }
    }
}

/// Accepts a connection while pumping workspace UI frames so pending session ops run.
fn accept_pumping(ui: &mut Driver, listener: &TcpListener) -> std::net::TcpStream {
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    loop {
        ui.frame(Vec::new(), Modifiers::NONE);
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    start.elapsed() < Duration::from_secs(4),
                    "FIXTester did not reconnect."
                );
                thread::sleep(Duration::from_millis(15));
            }
            Err(error) => panic!("{error}"),
        }
    }
}

/// The operator chooses after a reset Logon that got no reply.
#[test]
fn unconfirmed_reset_blocks_connect_until_the_operator_keeps_the_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, peer) = connected_workspace(&dir.path().join("reset.db"));
    let profile = peer.profile.clone();
    drop(peer);
    ui.wait_for_stopped();
    ui.click("Session");
    ui.click("Reset sequences (141=Y)");
    ui.click("Reset to 1");
    ui.wait_for_workspace();
    let listener = TcpListener::bind(profile.address).unwrap();
    ui.key(Key::F5, Modifiers::NONE);
    let mut peer = Wire::new(accept(&listener), &profile);
    peer.receive(b"A", 1);
    drop(peer);
    ui.wait_for_stopped();

    ui.key(Key::F5, Modifiers::NONE);
    ui.wait_for(accesskit::Role::Label, "not confirmed");
    ui.click("Resolve reset");
    ui.click("Keep reserved numbers");
    ui.wait_for_workspace();
    ui.key(Key::F5, Modifiers::NONE);
    let mut peer = Wire::new(accept(&listener), &profile);
    let logon = peer.receive(b"A", 2);
    let mut decoder = Decoder::new(64);
    assert_eq!(
        decoder.decode(&logon).unwrap().fields().get_bool(141),
        Some(false)
    );
}

#[test]
fn workspace_sends_a_multileg_order_and_an_order_list() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("grouped.db"));

    ui.click("MLEG Futures");
    ui.enter("Strategy symbol", "FUT-SPREAD");
    ui.enter("Strategy quantity", "1");
    ui.enter("Net limit price", "-0.25");
    ui.enter("Strategy CFI override", "FMXXXX");
    ui.enter("Leg 1 symbol", "FUT-Z");
    ui.enter("Leg 1 maturity", "202712");
    ui.enter("Leg 2 symbol", "FUT-H");
    ui.enter("Leg 2 maturity", "202803");
    ui.enter_additional_tags("9001=Strategy");
    ui.click("Send");

    let raw = peer.receive(b"AB", 2);
    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&raw).unwrap().fields();
    assert_eq!(fields.get_u64(555), Some(2));
    assert_eq!(fields.get(9001), Some(b"Strategy".as_slice()));
    assert!(
        fields.iter().position(|(tag, _)| tag == 9001).unwrap()
            < fields.iter().position(|(tag, _)| tag == 555).unwrap()
    );
    assert_eq!(fields.get(461), Some(b"FMXXXX".as_slice()));
    assert_eq!(fields.get(44), Some(b"-0.25".as_slice()));
    ui.click("Order list");
    ui.enter("Symbol", "ALPHA");
    ui.enter("Quantity", "12");
    ui.enter("Limit price", "19.50");
    ui.enter_additional_tags("9002=List");
    ui.click("Send");

    let raw = peer.receive(b"E", 3);
    let fields = decoder.decode(&raw).unwrap().fields();
    assert_eq!(fields.get_u64(73), Some(1));
    assert_eq!(fields.get(9001), None);
    assert_eq!(fields.get(9002), Some(b"List".as_slice()));
    assert!(
        fields.iter().position(|(tag, _)| tag == 9002).unwrap()
            < fields.iter().position(|(tag, _)| tag == 73).unwrap()
    );
    assert_eq!(fields.get(55), Some(b"ALPHA".as_slice()));
    assert_eq!(fields.get(44), Some(b"19.50".as_slice()));
}

fn order_flow(from_tags: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("workspace.db"));

    if from_tags {
        ui.key(Key::T, Modifiers::CTRL);
        let editor = ui.wait_for(
            accesskit::Role::MultilineTextInput,
            "Raw FIX message (delimiter: |",
        );
        ui.action(editor, accesskit::Action::Focus);
        ui.frame(vec![Event::Paste(
            "35=D|11=TAG-ORDER|55=WIDGET|54=1|38=40|40=2|44=19.50|18=6|59=1|22=8|48=SEC-DEMO|60=20260101-00:00:00.000|453=1|448=DEMO-PARTY|447=D|452=1".into(),
        )], Modifiers::NONE);
    } else {
        ui.key(Key::N, Modifiers::CTRL);
        ui.enter("Symbol", "WIDGET");
        ui.enter("Quantity", "40");
        ui.enter("Limit price", "19.50");
        ui.enter_additional_tags("9003=Guided limit");
    }
    ui.click("Send");
    let raw = peer.receive(b"D", 2);
    ui.wait_for_workspace();
    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&raw).unwrap().fields();
    let original = fields.get(11).unwrap().to_vec();
    assert_eq!(fields.get(55), Some(&b"WIDGET"[..]));
    assert_eq!(fields.get(44), Some(&b"19.50"[..]));
    if !from_tags {
        assert_eq!(fields.get(9003), Some(b"Guided limit".as_slice()));
    }
    peer.send(
        b"8",
        2,
        &[
            (11, &original),
            (55, b"WIDGET"),
            (39, b"0"),
            (150, b"0"),
            (58, b"Training acknowledgement"),
        ],
    );
    ui.click("ExecutionReport");
    ui.wait_for(accesskit::Role::Label, "Training acknowledgement");
    ui.click("Raw");
    ui.wait_for(
        accesskit::Role::Label,
        "Export keeps the original byte values.",
    );
    ui.click("Fields");

    ui.click("NewOrderSingle");
    ui.key(Key::R, Modifiers::CTRL);
    ui.assert_selected_reference(&original);
    ui.enter("Limit price", "19.75");
    ui.enter_additional_tags("9003=Guided replace");
    ui.click("Send");
    let raw = peer.receive(b"G", 3);
    ui.wait_for_workspace();
    let fields = decoder.decode(&raw).unwrap().fields();
    assert_eq!(fields.get(41), Some(original.as_slice()));
    assert_eq!(fields.get(38), Some(&b"40"[..]));
    assert_eq!(fields.get(44), Some(&b"19.75"[..]));
    assert_eq!(fields.get(9003), Some(b"Guided replace".as_slice()));
    if from_tags {
        assert_eq!(fields.get(18), Some(&b"6"[..]));
        assert_eq!(fields.get(59), Some(&b"1"[..]));
        assert_eq!(fields.get(48), Some(&b"SEC-DEMO"[..]));
        assert_eq!(fields.get(22), Some(&b"8"[..]));
        let parties = Version::Fix44.dictionary().group("G", 453).unwrap();
        let group = fields.group(parties).unwrap().unwrap();
        assert_eq!(
            group.entries().next().unwrap().get(448),
            Some(&b"DEMO-PARTY"[..])
        );
        assert_ne!(fields.get(60), Some(&b"20260101-00:00:00.000"[..]));
        for header in [35, 34, 49, 52, 56] {
            assert_eq!(fields.iter().filter(|(tag, _)| *tag == header).count(), 1);
        }
    }
    let replace = fields.get(11).unwrap().to_vec();

    ui.click("OrderCancelReplaceRequest");
    ui.key(Key::K, Modifiers::CTRL);
    ui.assert_selected_reference(&replace);
    ui.enter_additional_tags("9003=Guided cancel");
    ui.click("Send");
    let raw = peer.receive(b"F", 4);
    ui.wait_for_workspace();
    let fields = decoder.decode(&raw).unwrap().fields();
    assert_eq!(fields.get(41), Some(replace.as_slice()));
    assert_eq!(fields.get(9003), Some(b"Guided cancel".as_slice()));
    if from_tags {
        manual_replace(&mut ui, &mut peer, &replace);
    }
}

fn manual_replace(ui: &mut Driver, peer: &mut Wire, previous: &[u8]) {
    ui.click("OrderCancelReplaceRequest");
    ui.key(Key::R, Modifiers::CTRL);
    ui.assert_selected_reference(previous);
    let manual = ui.wait_for(accesskit::Role::Link, "Enter original details manually");
    ui.action(manual, accesskit::Action::Click);
    for label in ["OrigClOrdID", "Symbol", "Quantity", "Limit price"] {
        let id = ui.wait_for(accesskit::Role::TextInput, label);
        let input = ui.nodes.iter().find(|(node, _)| *node == id).unwrap();
        assert_eq!(input.1.value().unwrap_or_default(), "");
    }
    assert!(
        ui.find(accesskit::Role::Label, "OrigClOrdID (read-only)")
            .is_none()
    );
    ui.enter("OrigClOrdID", "MANUAL-ORDER");
    ui.enter("Symbol", "MANUAL");
    ui.enter("Quantity", "7");
    ui.enter("Limit price", "6.20");
    ui.click("Send");

    let raw = peer.receive(b"G", 5);
    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&raw).unwrap().fields();
    assert_eq!(fields.get(41), Some(&b"MANUAL-ORDER"[..]));
    assert_eq!(fields.get(55), Some(&b"MANUAL"[..]));
    for carried in [18, 22, 48, 59, 453] {
        assert_eq!(fields.get(carried), None);
    }
}

fn choose_status(ui: &mut Driver, status: &str) {
    let dropdown = ui.wait_for(accesskit::Role::ComboBox, "OrdStatus");
    ui.action(dropdown, accesskit::Action::Click);
    ui.click(status);
}

fn right_click_row(ui: &mut Driver, label: &str) {
    let id = ui.wait_for(accesskit::Role::Button, label);
    let rect = ui
        .nodes
        .iter()
        .find(|(node, _)| *node == id)
        .unwrap()
        .1
        .bounds()
        .unwrap();
    #[allow(clippy::cast_possible_truncation)]
    let pos = egui::pos2(
        f32::midpoint(rect.x0 as f32, rect.x1 as f32),
        f32::midpoint(rect.y0 as f32, rect.y1 as f32),
    );
    ui.frame(vec![Event::PointerMoved(pos)], Modifiers::NONE);
    for pressed in [true, false] {
        ui.frame(
            vec![Event::PointerButton {
                pos,
                button: egui::PointerButton::Secondary,
                pressed,
                modifiers: Modifiers::NONE,
            }],
            Modifiers::NONE,
        );
    }
}

#[test]
fn execution_context_menu_sends_reports_and_uses_sent_trade_reference() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("report.db"));
    peer.send(
        b"D",
        2,
        &[
            (11, b"ORDER-42"),
            (55, b"WIDGET"),
            (54, b"1"),
            (38, b"10"),
            (40, b"2"),
            (44, b"19.50"),
        ],
    );
    right_click_row(&mut ui, "NewOrderSingle");
    ui.click("Acknowledge");
    ui.wait_for(accesskit::Role::TextInput, "OrderID");
    ui.click("Send");

    let mut decoder = Decoder::new(256);
    let raw = peer.receive(b"8", 2);
    let ack = decoder.decode(&raw).unwrap().fields();
    let order_id = ack.get(37).unwrap().to_vec();
    let ack_id = ack.get(17).unwrap().to_vec();
    assert_eq!(ack.get(11), Some(b"ORDER-42".as_slice()));
    assert_eq!(ack.get(150), Some(b"0".as_slice()));
    assert_eq!(ack.get(39), Some(b"0".as_slice()));
    assert_eq!(ack.get(151), Some(b"10".as_slice()));
    assert_eq!(ack.get(32), None);
    ui.wait_for_workspace();

    ui.click("Execution actions");
    ui.click("Partial fill");
    ui.enter("CumQty", "");
    ui.click("Send");
    ui.wait_for(accesskit::Role::Label, "Enter CumQty");
    ui.enter("CumQty", "2");
    ui.enter("LeavesQty", "8");
    ui.enter("AvgPx", "19.25");
    ui.enter("LastQty", "2");
    ui.enter("LastPx", "19.25");
    ui.enter_additional_tags("35=8");
    ui.click("Send");
    ui.wait_for(accesskit::Role::Label, "Tag 35 is reserved");
    ui.enter(
        "Tag=Value pairs separated by semicolons",
        " 29=2 ; 58=Test fill=2; ",
    );
    ui.click("Send");

    let raw = peer.receive(b"8", 3);
    let trade = decoder.decode(&raw).unwrap().fields();
    let trade_id = trade.get(17).unwrap().to_vec();
    assert_ne!(ack_id, trade_id);
    assert!(trade_id.starts_with(b"FT-"));
    for (tag, value) in [
        (37, order_id.as_slice()),
        (150, b"F"),
        (39, b"1"),
        (32, b"2"),
        (31, b"19.25"),
        (29, b"2"),
        (58, b"Test fill=2"),
    ] {
        assert_eq!(trade.get(tag), Some(value));
    }
    ui.wait_for_workspace();

    // Both reports are listed, in no fixed order: name the trade by its Text.
    ui.click("Test fill=2");
    ui.click("Execution actions");
    ui.click("Trade bust");
    choose_status(&mut ui, "0 · New");
    ui.enter("CumQty", "0");
    ui.enter("LeavesQty", "10");
    ui.enter("AvgPx", "0");
    ui.click("Send");
    let raw = peer.receive(b"8", 4);
    let bust = decoder.decode(&raw).unwrap().fields();
    assert_eq!(bust.get(19), Some(trade_id.as_slice()));
    assert_eq!(bust.get(37), Some(order_id.as_slice()));
    assert_eq!(bust.get(150), Some(b"H".as_slice()));
    assert_eq!(bust.get(39), Some(b"0".as_slice()));
    assert_eq!(bust.get(32), None);
}

#[test]
fn execution_actions_use_the_selected_list_child() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("list-report.db"));
    peer.send(
        b"E",
        2,
        &[
            (66, b"LIST-9"),
            (394, b"1"),
            (68, b"2"),
            (73, b"2"),
            (11, b"CHILD-FIRST"),
            (67, b"1"),
            (55, b"ALPHA"),
            (54, b"1"),
            (38, b"10"),
            (40, b"2"),
            (44, b"3.50"),
            (11, b"CHILD-SECOND"),
            (67, b"2"),
            (55, b"BETA"),
            (54, b"2"),
            (38, b"20"),
            (40, b"2"),
            (44, b"4.25"),
            (59, b"6"),
            (126, b"20271120-15:00:00"),
        ],
    );
    ui.click("NewOrderList");
    ui.click("Execution actions");
    ui.wait_for(accesskit::Role::Label, "Select a list order");
    assert!(ui.find(accesskit::Role::Button, "Acknowledge").is_none());
    ui.click("CHILD-SECOND");
    ui.click("Acknowledge");
    ui.click("Send");
    let raw = peer.receive(b"8", 2);
    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&raw).unwrap().fields();
    for (tag, value) in [
        (66, b"LIST-9".as_slice()),
        (11, b"CHILD-SECOND"),
        (55, b"BETA"),
        (54, b"2"),
        (38, b"20"),
        (44, b"4.25"),
        (151, b"20"),
        (59, b"6"),
        (126, b"20271120-15:00:00"),
    ] {
        assert_eq!(fields.get(tag), Some(value));
    }
    assert_eq!(fields.get(73), None);
}

#[test]
fn multileg_execution_and_replace_reject_keep_references() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("multileg-report.db"));
    let legs = [
        (555, b"2".as_slice()),
        (600, b"FUT-Z"),
        (602, b"DEC"),
        (603, b"8"),
        (604, b"1"),
        (605, b"ALT-Z"),
        (606, b"8"),
        (610, b"202712"),
        (623, b"1"),
        (624, b"1"),
        (600, b"FUT-H"),
        (610, b"202803"),
        (623, b"2"),
        (624, b"2"),
    ];
    let mut order = vec![
        (11, b"SPREAD".as_slice()),
        (55, b"STRATEGY"),
        (54, b"B"),
        (38, b"3"),
        (40, b"2"),
        (44, b"-0.25"),
    ];
    order.extend_from_slice(&legs[..8]);
    order.extend([(618, b"4".as_slice()), (619, b"TEST".as_slice())]);
    order.extend_from_slice(&legs[8..]);
    peer.send(b"AB", 2, &order);
    ui.click("NewOrderMultileg");
    ui.click("Execution actions");
    ui.click("Acknowledge");
    ui.click("Send");
    let raw = peer.receive(b"8", 2);
    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&raw).unwrap().fields();
    let order_id = fields.get(37).unwrap().to_vec();
    assert_eq!(fields.get(11), Some(b"SPREAD".as_slice()));
    assert_eq!(fields.get(442), Some(b"3".as_slice()));
    assert_eq!(fields.get(44), Some(b"-0.25".as_slice()));
    let definition = Version::Fix44.dictionary().group("8", 555).unwrap();
    let group = fields.group(definition).unwrap().unwrap();
    let entries = group.entries().collect::<Vec<_>>();
    assert_eq!(entries.len(), 2);
    for tag in [618, 619, 621, 622] {
        assert_eq!(fields.get(tag), None);
    }
    assert_eq!(entries[0].iter().collect::<Vec<_>>(), legs[1..10]);
    assert_eq!(entries[1].iter().collect::<Vec<_>>(), legs[10..]);
    ui.wait_for_workspace();

    let mut replace = vec![
        (11, b"CHANGE".as_slice()),
        (41, b"SPREAD"),
        (37, &order_id),
        (55, b"STRATEGY"),
        (54, b"B"),
        (38, b"3"),
        (40, b"2"),
        (44, b"-0.15"),
    ];
    replace.extend(legs);
    peer.send(b"AC", 3, &replace);
    ui.click("MultilegOrderCancelReplace");
    ui.click("Execution actions");
    assert!(ui.find(accesskit::Role::Button, "Reject order").is_none());
    ui.click("Reject replace request");
    choose_status(&mut ui, "0 · New");
    ui.enter_additional_tags("58=Replace refused");
    ui.click("Send");
    let raw = peer.receive(b"9", 3);
    let fields = decoder.decode(&raw).unwrap().fields();
    for (tag, value) in [
        (37, order_id.as_slice()),
        (11, b"CHANGE"),
        (41, b"SPREAD"),
        (434, b"2"),
        (39, b"0"),
        (58, b"Replace refused"),
    ] {
        assert_eq!(fields.get(tag), Some(value));
    }
    assert_eq!(fields.get(150), None);
    assert_eq!(fields.get(555), None);
}

#[test]
fn execution_status_echoes_the_status_request_id() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("status-report.db"));
    peer.send(
        b"H",
        2,
        &[
            (11, b"ORDER-7"),
            (37, b"VENUE-7"),
            (55, b"XYZ"),
            (54, b"1"),
            (790, b"QUERY-9"),
        ],
    );
    ui.click("OrderStatusRequest");
    ui.click("Execution actions");
    assert!(ui.find(accesskit::Role::Button, "Acknowledge").is_none());
    ui.click("Order status");
    choose_status(&mut ui, "1 · PartiallyFilled");
    ui.enter("OrderQty", "12");
    ui.enter("CumQty", "3");
    ui.enter("LeavesQty", "9");
    ui.enter("AvgPx", "5.25");
    ui.click("Send");

    let raw = peer.receive(b"8", 2);
    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&raw).unwrap().fields();
    for (tag, value) in [
        (11, b"ORDER-7".as_slice()),
        (37, b"VENUE-7"),
        (790, b"QUERY-9"),
        (17, b"0"),
        (39, b"1"),
        (150, b"I"),
    ] {
        assert_eq!(fields.get(tag), Some(value));
    }
    assert_eq!(fields.get(20), None);
    assert_eq!(fields.get(31), None);
}

#[test]
fn fix42_correction_and_bust_use_resulting_fill_type_and_exec_ref() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) =
        connected_workspace_version(&dir.path().join("fix42-correction.db"), Version::Fix42);
    peer.send(
        b"D",
        2,
        &[(11, b"ORDER"), (55, b"XYZ"), (54, b"1"), (38, b"10")],
    );
    ui.click("OrderSingle");
    ui.click("Execution actions");
    ui.click("Full fill");
    ui.enter("CumQty", "9.99999999999999999");
    ui.enter("AvgPx", "109");
    ui.enter("LastShares", "9");
    ui.enter("LastPx", "110");
    ui.click("Send");
    ui.wait_for(
        accesskit::Role::Label,
        "A full fill requires CumQty to equal OrderQty.",
    );
    ui.enter("CumQty", "10.000");
    ui.click("Send");
    let raw = peer.receive(b"8", 2);
    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&raw).unwrap().fields();
    let full_id = fields.get(17).unwrap().to_vec();
    assert_eq!(fields.get(150), Some(b"2".as_slice()));
    assert_eq!(fields.get(14), Some(b"10.000".as_slice()));
    assert_eq!(fields.get(151), Some(b"0".as_slice()));
    ui.wait_for_workspace();

    ui.click(&format!("TX  {:>6}  ExecutionReport", 2));
    ui.click("Execution actions");
    ui.click("Trade correction");
    choose_status(&mut ui, "1 · PartiallyFilled");
    ui.enter("CumQty", "9");
    ui.enter("LeavesQty", "1");
    ui.enter("AvgPx", "100");
    ui.enter("LastShares", "9");
    ui.enter("LastPx", "100");
    ui.click("Send");

    let raw = peer.receive(b"8", 3);
    let fields = decoder.decode(&raw).unwrap().fields();
    for (tag, value) in [
        (20, b"2".as_slice()),
        (150, b"1"),
        (39, b"1"),
        (19, full_id.as_slice()),
        (14, b"9"),
        (151, b"1"),
    ] {
        assert_eq!(fields.get(tag), Some(value));
    }
    let correction_id = fields.get(17).unwrap().to_vec();
    ui.wait_for_workspace();
    ui.click(&format!("TX  {:>6}  ExecutionReport", 3));
    ui.click("Execution actions");
    ui.click("Trade bust");
    choose_status(&mut ui, "4 · Canceled");
    ui.enter("CumQty", "0");
    ui.enter("LeavesQty", "0");
    ui.enter("AvgPx", "0");
    ui.click("Send");
    let raw = peer.receive(b"8", 4);
    let fields = decoder.decode(&raw).unwrap().fields();
    for (tag, value) in [
        (20, b"1".as_slice()),
        (150, b"1"),
        (39, b"4"),
        (19, correction_id.as_slice()),
        (31, b"0"),
        (32, b"0"),
    ] {
        assert_eq!(fields.get(tag), Some(value));
    }
}

#[test]
fn fix42_busting_full_fill_reports_resulting_partial_fill() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) =
        connected_workspace_version(&dir.path().join("fix42-bust.db"), Version::Fix42);
    peer.send(
        b"D",
        2,
        &[(11, b"BUST-ME"), (55, b"XYZ"), (54, b"1"), (38, b"10")],
    );
    ui.click("OrderSingle");
    ui.click("Execution actions");
    ui.click("Full fill");
    ui.enter("CumQty", "10");
    ui.enter("AvgPx", "100");
    ui.enter("LastShares", "2");
    ui.enter("LastPx", "100");
    ui.click("Send");
    let mut decoder = Decoder::new(256);
    let raw = peer.receive(b"8", 2);
    let full = decoder.decode(&raw).unwrap().fields();
    assert_eq!(full.get(150), Some(b"2".as_slice()));
    let full_id = full.get(17).unwrap().to_vec();

    ui.wait_for_workspace();
    ui.click(&format!("TX  {:>6}  ExecutionReport", 2));
    ui.click("Execution actions");
    ui.click("Trade bust");
    choose_status(&mut ui, "1 · PartiallyFilled");
    ui.enter("CumQty", "8");
    ui.enter("LeavesQty", "2");
    ui.enter("AvgPx", "100");
    ui.click("Send");
    let raw = peer.receive(b"8", 3);
    let bust = decoder.decode(&raw).unwrap().fields();
    for (tag, expected) in [
        (20, b"1".as_slice()),
        (150, b"1"),
        (39, b"1"),
        (19, full_id.as_slice()),
        (14, b"8"),
        (151, b"2"),
    ] {
        assert_eq!(bust.get(tag), Some(expected));
    }
}

#[test]
fn cancel_reject_echoes_the_list_id_on_wire() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("list-reject.db"));
    peer.send(
        b"F",
        2,
        &[
            (37, b"VENUE"),
            (11, b"CANCEL"),
            (41, b"CHILD"),
            (66, b"LIST-9"),
        ],
    );
    ui.click("OrderCancelRequest");
    ui.click("Execution actions");
    ui.click("Reject cancel request");
    choose_status(&mut ui, "0 · New");
    ui.click("Send");

    let raw = peer.receive(b"9", 2);
    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&raw).unwrap().fields();
    for (tag, value) in [
        (37, b"VENUE".as_slice()),
        (11, b"CANCEL"),
        (41, b"CHILD"),
        (66, b"LIST-9"),
        (434, b"1"),
    ] {
        assert_eq!(fields.get(tag), Some(value));
    }
}

#[test]
fn acceptor_automation_from_workspace_handles_guided_order_chain() {
    let dir = tempfile::tempdir().unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    drop(socket);
    let acceptor = Profile {
        name: "Test venue".into(),
        version: Version::Fix44,
        role: Role::Acceptor,
        sender: "VENUE".into(),
        target: "TRADER".into(),
        address,
        heartbeat: 30,
        dictionary: None,
    };
    let initiator = Profile {
        name: "Test trader".into(),
        role: Role::Initiator,
        sender: acceptor.target.clone(),
        target: acceptor.sender.clone(),
        ..acceptor.clone()
    };
    let acceptor_db = dir.path().join("acceptor.db");
    let mut venue = workspace_with_profile(&acceptor_db, &acceptor);
    let mut trader = workspace_with_profile(&dir.path().join("initiator.db"), &initiator);
    venue.click("Automation off");
    choose_rule(&mut venue, "New", "Acknowledge");
    choose_rule(&mut venue, "Replace", "Partial fill");
    venue.wait_for(accesskit::Role::Label, "Accept replace, then fill.");
    venue.enter("Replace partial quantity", "3");
    choose_rule(&mut venue, "Cancel", "Full fill");
    venue.wait_for(accesskit::Role::Label, "Fill before cancel");
    let enable = venue.wait_for(accesskit::Role::CheckBox, "Enable automation");
    venue.action(enable, accesskit::Action::Click);
    venue.click("Done");
    venue.wait_for_workspace();
    venue.wait_for(accesskit::Role::Button, "Automation on");
    venue.key(Key::F5, Modifiers::NONE);
    venue.wait_for(accesskit::Role::Label, "Listening");
    trader.key(Key::F5, Modifiers::NONE);
    trader.wait_for(accesskit::Role::Label, "Logon complete.");

    send_guided_chain(&mut trader);
    assert_automated_chain(&mut trader);

    venue.key(Key::F5, Modifiers::NONE);
    venue.wait_for(accesskit::Role::Button, "Automation off");
    drop(venue);
    Driver::new(&acceptor_db).wait_for(accesskit::Role::Button, "Automation off");
}

fn workspace_with_profile(path: &Path, profile: &Profile) -> Driver {
    let mut store = fixtester_desktop::store::Store::open(path).unwrap();
    store.save_profile(None, profile).unwrap();
    drop(store);
    Driver::new(path)
}

fn choose_rule(ui: &mut Driver, request: &str, response: &str) {
    let combo = ui.wait_for(accesskit::Role::ComboBox, request);
    ui.action(combo, accesskit::Action::Click);
    ui.click(response);
}

fn send_guided_chain(trader: &mut Driver) {
    trader.key(Key::N, Modifiers::CTRL);
    trader.enter("Symbol", "WIDGET");
    trader.enter("Quantity", "10");
    trader.enter("Limit price", "12.50");
    trader.click("Send");
    trader.wait_for_workspace();

    trader.click("NewOrderSingle");
    trader.key(Key::R, Modifiers::CTRL);
    trader.enter("Limit price", "13.50");
    trader.click("Send");
    trader.wait_for_workspace();

    trader.click("OrderCancelReplaceRequest");
    trader.key(Key::K, Modifiers::CTRL);
    trader.click("Send");
    trader.wait_for_workspace();
}

fn assert_automated_chain(trader: &mut Driver) {
    use fixtester_desktop::store::{Direction, Filter};

    trader.wait_for(accesskit::Role::Button, "OrderCancelReject");
    let id = trader.workspace.selected.unwrap();
    let mut rows = trader
        .workspace
        .store
        .history(id, &Filter::default(), None)
        .unwrap();
    rows.retain(|row| {
        row.direction == Direction::Received && matches!(row.kind.as_str(), "8" | "9")
    });
    rows.reverse();
    assert_eq!(rows.len(), 5);
    let mut decoder = Decoder::new(256);
    for (row, expected) in rows.iter().zip([
        &[(150, "0"), (39, "0"), (151, "10")][..],
        &[(150, "5"), (39, "0"), (44, "13.50")],
        &[(150, "F"), (39, "1"), (32, "3"), (151, "7")],
        &[(150, "F"), (39, "2"), (32, "7"), (151, "0")],
        &[(434, "1"), (39, "2"), (102, "0")],
    ]) {
        let fields = decoder.decode(&row.raw).unwrap().fields();
        for &(tag, value) in expected {
            assert_eq!(fields.get(tag), Some(value.as_bytes()), "tag {tag}");
        }
    }
}

#[test]
fn new_order_customer_uses_parties_in_fix44_and_fix43_and_client_id_in_fix42() {
    for version in [Version::Fix42, Version::Fix43, Version::Fix44] {
        let dir = tempfile::tempdir().unwrap();
        let (mut ui, mut peer) =
            connected_workspace_version(&dir.path().join("customer.db"), version);

        // Send a new order with Customer set.
        ui.key(Key::N, Modifiers::CTRL);
        ui.enter("Symbol", "AAPL");
        ui.enter("Quantity", "25");
        ui.enter("Limit price", "180.50");
        ui.enter("Customer", "CUST-42");
        ui.click("Send");
        let raw = peer.receive(b"D", 2);
        ui.wait_for_workspace();

        let mut decoder = Decoder::new(256);
        let fields = decoder.decode(&raw).unwrap().fields();
        if version == Version::Fix42 {
            assert_eq!(fields.get(109), Some(&b"CUST-42"[..]));
            assert_eq!(fields.get(453), None);
        } else {
            assert_eq!(fields.get(109), None);
            assert_eq!(fields.get(453), Some(&b"1"[..]));
            assert_eq!(fields.get(448), Some(&b"CUST-42"[..]));
            assert_eq!(fields.get(447), Some(&b"D"[..]));
            assert_eq!(fields.get(452), Some(&b"3"[..]));
        }

        // Verify per-symbol recall populates Customer, and Replace carries it without duplicating.
        let id = ui.workspace.selected.unwrap();
        let recalled = ui
            .workspace
            .store
            .last_values(id, Some("AAPL"))
            .unwrap()
            .unwrap();
        assert_eq!(recalled.customer, "CUST-42");

        ui.click(version.dictionary().message("D").unwrap().name);
        ui.key(Key::R, Modifiers::CTRL);
        ui.enter("Limit price", "181.00");
        ui.click("Send");
        let replace_raw = peer.receive(b"G", 3);
        ui.wait_for_workspace();

        let replace_fields = decoder.decode(&replace_raw).unwrap().fields();
        if version == Version::Fix42 {
            assert_eq!(replace_fields.get(109), Some(&b"CUST-42"[..]));
        } else {
            assert_eq!(replace_fields.get(453), Some(&b"1"[..]));
            assert_eq!(replace_fields.get(448), Some(&b"CUST-42"[..]));
            assert_eq!(replace_fields.get(447), Some(&b"D"[..]));
            assert_eq!(replace_fields.get(452), Some(&b"3"[..]));
        }

        // Replace must not wipe the remembered customer for AAPL.
        let after_replace = ui
            .workspace
            .store
            .last_values(id, Some("AAPL"))
            .unwrap()
            .unwrap();
        assert_eq!(after_replace.customer, "CUST-42");

        // Sending a new order with blank customer omits both 109 and 453.
        ui.key(Key::N, Modifiers::CTRL);
        ui.enter("Symbol", "MSFT");
        ui.enter("Quantity", "10");
        ui.enter("Limit price", "400.00");
        ui.enter("Customer", "");
        ui.click("Send");
        let blank_raw = peer.receive(b"D", 4);
        ui.wait_for_workspace();

        let blank_fields = decoder.decode(&blank_raw).unwrap().fields();
        assert_eq!(blank_fields.get(109), None);
        assert_eq!(blank_fields.get(453), None);
    }
}

#[test]
fn customizable_order_dialog_templates_keep_open_and_market_ioc() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("custom-order.db");
    let (mut ui, mut peer) = connected_workspace(&db);

    ui.key(Key::N, Modifiers::CTRL);
    ui.click("Sell");
    let order_type = ui.wait_for(accesskit::Role::ComboBox, "Type");
    ui.action(order_type, accesskit::Action::Click);
    ui.click("Market");
    let tif = ui.wait_for(accesskit::Role::ComboBox, "Time in force");
    ui.action(tif, accesskit::Action::Click);
    ui.click("IOC");
    ui.enter("Symbol", "ESZ6");
    ui.enter("Quantity", "50");
    ui.enter("Customer", "DESK-A");
    // Account (1) is visible by default; also enable MinQty (110) via Customize fields.
    ui.click("Customize fields");
    let min_qty = ui.wait_for(accesskit::Role::CheckBox, "MinQty (110)");
    ui.action(min_qty, accesskit::Action::Click);
    ui.enter("Account (1)", "ACC-99");
    ui.enter("MinQty (110)", "10");

    // Save as a reusable template and send with Keep open enabled.
    ui.click("Save template");
    ui.click("Save");
    let keep = ui.wait_for(accesskit::Role::CheckBox, "Keep open");
    ui.action(keep, accesskit::Action::Click);
    ui.click("Send");

    let raw = peer.receive(b"D", 2);
    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&raw).unwrap().fields();
    assert_eq!(fields.get(55), Some(&b"ESZ6"[..]));
    assert_eq!(fields.get(54), Some(&b"2"[..]));
    assert_eq!(fields.get(40), Some(&b"1"[..]));
    assert_eq!(fields.get(44), None);
    assert_eq!(fields.get(59), Some(&b"3"[..]));
    assert_eq!(fields.get(1), Some(&b"ACC-99"[..]));
    assert_eq!(fields.get(110), Some(&b"10"[..]));
    assert_eq!(fields.get(448), Some(&b"DESK-A"[..]));

    // Dialog stays open after Send when Keep open is checked.
    ui.frame(Vec::new(), Modifiers::NONE);
    assert!(ui.workspace.dialog.is_some());
    ui.click("Close");
    ui.wait_for_workspace();

    // Persistence check on reopen: visible optional tags and saved order template survive.
    drop(ui);
    drop(peer);
    let reopened = Driver::new(&db);
    assert!(
        reopened
            .workspace
            .layout
            .visible_optional_tags
            .contains(&110)
    );
    assert_eq!(reopened.workspace.order_templates.len(), 1);
    assert_eq!(reopened.workspace.order_templates[0].name, "ESZ6 Sell");
}

#[test]
fn new_order_handling_instructions_templates_and_last_draft_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("handl-persist.db");
    let (mut ui, mut peer) = connected_workspace(&db);

    // Send a DMA (21=1) order with additional tags, save as template, and keep dialog open.
    ui.key(Key::N, Modifiers::CTRL);
    ui.click("DMA");
    ui.enter("Symbol", "MSFT");
    ui.enter("Quantity", "200");
    ui.enter("Limit price", "415.00");
    ui.enter_additional_tags("9001=DeskA");
    ui.click("Save template");
    ui.click("Save");
    let keep = ui.wait_for(accesskit::Role::CheckBox, "Keep open");
    ui.action(keep, accesskit::Action::Click);
    ui.click("Send");

    let mut decoder = Decoder::new(256);
    let dma_raw = peer.receive(b"D", 2);
    let dma_fields = decoder.decode(&dma_raw).unwrap().fields();
    assert_eq!(dma_fields.get(55), Some(&b"MSFT"[..]));
    assert_eq!(dma_fields.get(38), Some(&b"200"[..]));
    assert_eq!(dma_fields.get(21), Some(&b"1"[..]));
    assert_eq!(dma_fields.get(9001), Some(&b"DeskA"[..]));

    // Dialog stays open: switch to CARE (21=3) and send immediately.
    ui.frame(Vec::new(), Modifiers::NONE);
    assert!(ui.workspace.dialog.is_some());
    ui.click("CARE");
    ui.click("Send");
    let care_raw = peer.receive(b"D", 3);
    let care_fields = decoder.decode(&care_raw).unwrap().fields();
    assert_eq!(care_fields.get(21), Some(&b"3"[..]));

    // Edit to Algo (21=2) and Qty=350, then close without sending.
    ui.frame(Vec::new(), Modifiers::NONE);
    ui.click("Algo");
    ui.enter("Quantity", "350");
    ui.click("Close");
    ui.wait_for_workspace();

    // Reopen New Order: last data (Algo, Qty=350, 9001=DeskA, Keep open) persists as is.
    ui.key(Key::N, Modifiers::CTRL);
    ui.click("Send");
    let algo_raw = peer.receive(b"D", 4);
    let algo_fields = decoder.decode(&algo_raw).unwrap().fields();
    assert_eq!(algo_fields.get(55), Some(&b"MSFT"[..]));
    assert_eq!(algo_fields.get(38), Some(&b"350"[..]));
    assert_eq!(algo_fields.get(21), Some(&b"2"[..]));
    assert_eq!(algo_fields.get(9001), Some(&b"DeskA"[..]));

    // Dialog remained open because Keep open preference persisted; now select saved template.
    ui.frame(Vec::new(), Modifiers::NONE);
    assert!(ui.workspace.dialog.is_some());
    let picker = ui.wait_for(accesskit::Role::ComboBox, "MSFT Buy");
    ui.action(picker, accesskit::Action::Click);
    ui.click("MSFT Buy");
    ui.click("Send");
    let tpl_raw = peer.receive(b"D", 5);
    let tpl_fields = decoder.decode(&tpl_raw).unwrap().fields();
    assert_eq!(tpl_fields.get(38), Some(&b"200"[..]));
    assert_eq!(tpl_fields.get(21), Some(&b"1"[..]));

    // Custom HandlInst code works as well.
    ui.frame(Vec::new(), Modifiers::NONE);
    ui.click("Custom");
    ui.enter("Custom HandlInst (21)", "4");
    ui.click("Send");
    let custom_raw = peer.receive(b"D", 6);
    let custom_fields = decoder.decode(&custom_raw).unwrap().fields();
    assert_eq!(custom_fields.get(21), Some(&b"4"[..]));
}

#[test]
fn multileg_options_and_futures_new_replace_and_cancel_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("mleg-lifecycle.db"));
    let mut decoder = Decoder::new(256);

    // 1. Options MLEG: New (35=AB) with Options-specific Capacity (528=A), RptType (563=1), PosEff (564=O).
    ui.click("MLEG Options");
    ui.wait_for(accesskit::Role::Label, "Options Strategy");
    ui.enter("Strategy symbol", "AAPL");
    ui.enter("Strategy quantity", "2");
    ui.enter("Net limit price", "-1.25");
    ui.click("Send");

    let new_wire = peer.receive(b"AB", 2);
    ui.wait_for_workspace();
    let new_fields = decoder.decode(&new_wire).unwrap().fields();
    let orig_opt_id = new_fields.get(11).unwrap().to_vec();
    assert_eq!(new_fields.get(167), Some(&b"MLEG"[..]));
    assert_eq!(new_fields.get(461), Some(&b"OMXXXN"[..]));
    assert_eq!(new_fields.get(528), Some(&b"A"[..]));
    assert_eq!(new_fields.get(563), Some(&b"1"[..]));
    assert_eq!(new_fields.get(44), Some(&b"-1.25"[..]));
    assert_eq!(new_fields.get_u64(555), Some(2));

    // 2. Options MLEG: Replace (35=AC) via Ctrl+R on selected 35=AB row.
    ui.click("NewOrderMultileg");
    ui.key(Key::R, Modifiers::CTRL);
    ui.wait_for(accesskit::Role::Label, "Options Strategy");
    ui.enter("Net limit price", "-1.10");
    ui.click("Send Replace");

    let rpl_wire = peer.receive(b"AC", 3);
    ui.wait_for_workspace();
    let rpl_fields = decoder.decode(&rpl_wire).unwrap().fields();
    let rpl_opt_id = rpl_fields.get(11).unwrap().to_vec();
    assert_eq!(rpl_fields.get(41), Some(orig_opt_id.as_slice()));
    assert_eq!(rpl_fields.get(44), Some(&b"-1.10"[..]));
    assert_eq!(rpl_fields.get_u64(555), Some(2));

    // 3. Options MLEG: Cancel (35=F) via Ctrl+K on selected 35=AC row.
    ui.click("MultilegOrderCancelReplace");
    ui.key(Key::K, Modifiers::CTRL);
    ui.click("Send Cancel");

    let wire_f = peer.receive(b"F", 4);
    ui.wait_for_workspace();
    let f_cxl = decoder.decode(&wire_f).unwrap().fields();
    assert_eq!(f_cxl.get(41), Some(rpl_opt_id.as_slice()));
    assert_eq!(f_cxl.get(167), Some(&b"MLEG"[..]));
    assert_eq!(f_cxl.get(461), Some(&b"OMXXXN"[..]));

    // 4. Futures MLEG: New (35=AB) -> Replace (35=AC) -> Cancel (35=F).
    ui.click("MLEG Futures");
    ui.wait_for(accesskit::Role::Label, "Futures Spread");
    ui.click("Send");
    let fut_ab = peer.receive(b"AB", 5);
    ui.wait_for_workspace();
    let ff = decoder.decode(&fut_ab).unwrap().fields();
    assert_eq!(ff.get(54), Some(&b"B"[..]));
    assert_eq!(ff.get(461), Some(&b"FMXXS"[..]));
    assert_eq!(ff.get(44), Some(&b"-0.25"[..]));
}

#[test]
fn raw_fix_dialog_validates_delimiters_and_sends_orders() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("raw-fix.db"));

    // Open Raw FIX dialog (default delimiter is `|`).
    ui.click("Raw FIX");
    let editor = ui.wait_for(
        accesskit::Role::MultilineTextInput,
        "Raw FIX message (delimiter: |",
    );
    ui.action(editor, accesskit::Action::Focus);

    // Invalid message: bad Side (54=Z) and Limit order (40=2) missing Price (44).
    ui.frame(
        vec![Event::Paste(
            "35=D|11=BAD-1|55=AAPL|54=Z|38=100|40=2".into(),
        )],
        Modifiers::NONE,
    );
    ui.wait_for(
        accesskit::Role::Label,
        "Invalid value 'Z' for tag 54 (Side)",
    );
    ui.wait_for(accesskit::Role::Label, "Price (44) is required");

    // Clear and paste a full SOH-delimited FIX message -> auto-detect suggests SOH (^A).
    ui.click("Clear");
    let editor = ui.wait_for(
        accesskit::Role::MultilineTextInput,
        "Raw FIX message (delimiter: |",
    );
    ui.action(editor, accesskit::Action::Focus);
    ui.frame(
        vec![Event::Paste(
            "8=FIX.4.4^A9=112^A35=D^A49=OLD^A56=PEER^A34=9^A52=20250101-00:00:00.000^A11=SOH-1^A55=NVDA^A54=1^A38=25^A40=2^A44=130.00^A59=0^A10=000^A".into(),
        )],
        Modifiers::NONE,
    );
    ui.click("Switch to SOH (^A / \\x01)");
    ui.wait_for(accesskit::Role::Label, "Valid");
    ui.click("Send");

    let wire1 = peer.receive(b"D", 2);
    ui.wait_for_workspace();
    let mut decoder = Decoder::new(256);
    let fields1 = decoder.decode(&wire1).unwrap().fields();
    assert_eq!(fields1.get(11), Some(&b"SOH-1"[..]));
    assert_eq!(fields1.get(55), Some(&b"NVDA"[..]));
    assert_eq!(fields1.get(44), Some(&b"130.00"[..]));
    assert_eq!(fields1.get(49), Some(&b"TRAINER"[..]));
    assert_eq!(fields1.get(56), Some(&b"VENUE"[..]));
    assert!(fields1.get(60).is_some());

    // Reopen, use Sample D + Fresh 11 + Keep open to send two distinct orders back-to-back.
    ui.key(Key::T, Modifiers::CTRL);
    ui.click("Sample D");
    let fresh11 = ui.wait_for(accesskit::Role::CheckBox, "Fresh 11 (ClOrdID)");
    ui.action(fresh11, accesskit::Action::Click);
    let keep = ui.wait_for(accesskit::Role::CheckBox, "Keep open");
    ui.action(keep, accesskit::Action::Click);
    ui.click("Send");
    let wire2 = peer.receive(b"D", 3);
    ui.wait_for(accesskit::Role::Label, "Valid");
    ui.click("Send");
    let wire3 = peer.receive(b"D", 4);
    ui.click("Close");
    ui.wait_for_workspace();

    let id2 = decoder
        .decode(&wire2)
        .unwrap()
        .fields()
        .get(11)
        .unwrap()
        .to_vec();
    let id3 = decoder
        .decode(&wire3)
        .unwrap()
        .fields()
        .get(11)
        .unwrap()
        .to_vec();
    assert_ne!(id2, id3);
}

#[test]
fn new_order_and_replace_support_22_48_defaults_common_tags_and_keep_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("replace-common-tags.db");
    let (mut ui, mut peer) = connected_workspace(&db);

    // New Order: click Fill defaults, switch to Short (54=5), set ISIN (22=4) & SecurityID (48).
    ui.key(Key::N, Modifiers::CTRL);
    ui.click("Fill defaults");
    ui.click("Sell short");
    ui.enter("SecurityID (48)", "US0378331005");
    let id_src = ui.wait_for(accesskit::Role::ComboBox, "ExchSym (8)");
    ui.action(id_src, accesskit::Action::Click);
    ui.click("ISIN (4)");
    ui.enter("ExecInst (18)", "6");
    ui.click("Send");

    let mut decoder = Decoder::new(256);
    let new_raw = peer.receive(b"D", 2);
    ui.wait_for_workspace();
    let new_fields = decoder.decode(&new_raw).unwrap().fields();
    assert_eq!(new_fields.get(55), Some(&b"AAPL"[..]));
    assert_eq!(new_fields.get(54), Some(&b"5"[..]));
    assert_eq!(new_fields.get(21), Some(&b"1"[..]));
    assert_eq!(new_fields.get(22), Some(&b"4"[..]));
    assert_eq!(new_fields.get(48), Some(&b"US0378331005"[..]));
    assert_eq!(new_fields.get(1), Some(&b"ACCT1"[..]));
    assert_eq!(new_fields.get(15), Some(&b"USD"[..]));
    assert_eq!(new_fields.get(100), Some(&b"XNAS"[..]));
    assert_eq!(new_fields.get(167), Some(&b"CS"[..]));
    assert_eq!(new_fields.get(207), Some(&b"XNAS"[..]));
    assert_eq!(new_fields.get(63), Some(&b"0"[..]));
    assert_eq!(new_fields.get(528), Some(&b"A"[..]));
    assert_eq!(new_fields.get(18), Some(&b"6"[..]));

    // Replace the sent order: edit HandlInst to CARE (21=3), ExecInst (18) to 1, Price, and Keep open.
    ui.click("NewOrderSingle");
    ui.key(Key::R, Modifiers::CTRL);
    ui.click("CARE");
    ui.enter("Limit price", "192.00");
    ui.enter("ExecInst (18)", "1");
    let keep = ui.wait_for(accesskit::Role::CheckBox, "Keep open");
    ui.action(keep, accesskit::Action::Click);
    ui.click("Send");

    let rpl_raw = peer.receive(b"G", 3);
    let rpl_msg = decoder.decode(&rpl_raw).unwrap();
    let rpl_fields = rpl_msg.fields();
    assert_eq!(rpl_fields.get(21), Some(&b"3"[..]));
    assert_eq!(rpl_fields.get(22), Some(&b"4"[..]));
    assert_eq!(rpl_fields.get(48), Some(&b"US0378331005"[..]));
    assert_eq!(rpl_fields.get(18), Some(&b"1"[..]));
    assert_eq!(rpl_fields.get(44), Some(&b"192.00"[..]));
    assert_eq!(rpl_fields.get(528), Some(&b"A"[..]));
    // Verify zero duplicate tags on wire for 21, 22, 48, 18.
    for tag in [21_u32, 22, 48, 18, 528] {
        let count = rpl_fields.iter().filter(|(t, _)| *t == tag).count();
        assert_eq!(count, 1, "expected tag {tag} once on 35=G, got {count}");
    }

    // Replace dialog stays open because Keep open is checked.
    ui.frame(Vec::new(), Modifiers::NONE);
    assert!(ui.workspace.dialog.is_some());
    ui.click("Close");
    ui.wait_for_workspace();

    // Replace must preserve remembered optional tags (22, 48) in order_values.
    let id = ui.workspace.selected.unwrap();
    let recalled = ui
        .workspace
        .store
        .last_values(id, Some("AAPL"))
        .unwrap()
        .unwrap();
    assert_eq!(recalled.optional.get(&22).map(String::as_str), Some("4"));
    assert_eq!(
        recalled.optional.get(&48).map(String::as_str),
        Some("US0378331005")
    );
    assert!(ui.workspace.store.load_replace_keep_open(id));
}

#[test]
fn docked_inspector_diagnosis_diff_pipe_raw_and_dock_toggle() {
    use fixtester_desktop::model::dock::{DockPanel, Region};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("inspector.db");
    let (mut ui, mut peer) = connected_workspace(&db);

    ui.key(Key::N, Modifiers::CTRL);
    ui.enter("Symbol", "AAPL");
    ui.enter("Quantity", "100");
    ui.enter("Limit price", "182.50");
    ui.click("Send");
    let _ = peer.receive(b"D", 2);
    ui.wait_for_workspace();

    // Peer sends a Session Reject (35=3) pointing at RefSeqNum=2, RefTagID=44.
    peer.send(
        b"3",
        2,
        &[
            (45, b"2"),
            (371, b"44"),
            (372, b"D"),
            (373, b"5"),
            (58, b"Price outside band"),
        ],
    );

    ui.click("Reject");
    ui.wait_for(accesskit::Role::Label, "RefTagID (371): 44 (Price)");
    ui.wait_for(accesskit::Role::Label, "Price outside band");

    // Diff tab automatically compares against Seq 2.
    ui.click("Diff");
    ui.wait_for(accesskit::Role::Label, "Comparing against Seq 2");

    // Raw tab defaults to pipe-delimited view.
    ui.click("Raw");
    ui.wait_for(accesskit::Role::Button, "Pipe (|)");

    // The Bottom row move persists to SQLite.
    ui.click("Arrange Inspector");
    ui.click("Bottom row");
    let region = |ui: &Driver| ui.workspace.layout.dock.place(DockPanel::Inspector).region;
    assert_eq!(region(&ui), Region::Bottom);
    drop(ui);
    drop(peer);
    let reopened = Driver::new(&db);
    assert_eq!(region(&reopened), Region::Bottom);
}

#[test]
fn acceptor_one_click_queue_acknowledges_incoming_order() {
    let dir = tempfile::tempdir().unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    drop(socket);
    let acceptor = Profile {
        name: "Queue venue".into(),
        version: Version::Fix44,
        role: Role::Acceptor,
        sender: "VENUE".into(),
        target: "TRADER".into(),
        address,
        heartbeat: 30,
        dictionary: None,
    };
    let mut ui = workspace_with_profile(&dir.path().join("queue.db"), &acceptor);
    ui.key(Key::F5, Modifiers::NONE);
    ui.wait_for(accesskit::Role::Label, "Listening");
    let stream = std::net::TcpStream::connect(address).unwrap();
    let mut peer = Wire::new(stream, &acceptor);
    peer.logon(1, false);
    peer.receive(b"A", 1);
    ui.wait_for(accesskit::Role::Label, "Logon complete.");

    peer.send(
        b"D",
        2,
        &[
            (11, b"IN-101"),
            (55, b"MSFT"),
            (54, b"1"),
            (38, b"50"),
            (40, b"2"),
            (44, b"415.00"),
            (60, b"20260101-00:00:00.000"),
        ],
    );

    ui.wait_for(accesskit::Role::Label, "Incoming Orders Queue (1)");
    // The queue has the column picker, but no bulk selection or bulk bar.
    ui.wait_for(accesskit::Role::Button, "Columns");
    for absent in [
        "Cancel all",
        "Replace all",
        "Cancel selected",
        "Replace selected",
    ] {
        assert!(
            ui.find(accesskit::Role::Button, absent).is_none(),
            "{absent}"
        );
    }
    assert!(
        ui.find(accesskit::Role::CheckBox, "Select all rows")
            .is_none()
    );
    right_click_row(&mut ui, "IN-101");
    ui.click("Acknowledge");
    ui.click("Send");
    let raw = peer.receive(b"8", 2);
    ui.wait_for_workspace();

    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&raw).unwrap().fields();
    assert_eq!(fields.get(11), Some(&b"IN-101"[..]));
    assert_eq!(fields.get(150), Some(&b"0"[..]));
    assert_eq!(fields.get(39), Some(&b"0"[..]));
}

#[test]
fn acceptor_queue_offers_every_execution_action() {
    let dir = tempfile::tempdir().unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    drop(socket);
    let acceptor = Profile {
        name: "Queue venue".into(),
        version: Version::Fix44,
        role: Role::Acceptor,
        sender: "VENUE".into(),
        target: "TRADER".into(),
        address,
        heartbeat: 30,
        dictionary: None,
    };
    let mut ui = workspace_with_profile(&dir.path().join("queue-more.db"), &acceptor);
    ui.key(Key::F5, Modifiers::NONE);
    ui.wait_for(accesskit::Role::Label, "Listening");
    let stream = std::net::TcpStream::connect(address).unwrap();
    let mut peer = Wire::new(stream, &acceptor);
    peer.logon(1, false);
    peer.receive(b"A", 1);
    ui.wait_for(accesskit::Role::Label, "Logon complete.");
    peer.send(
        b"D",
        2,
        &[
            (11, b"IN-202"),
            (55, b"MSFT"),
            (54, b"1"),
            (38, b"50"),
            (40, b"2"),
            (44, b"415.00"),
            (60, b"20260101-00:00:00.000"),
        ],
    );

    ui.wait_for(accesskit::Role::Label, "Incoming Orders Queue (1)");
    ui.click("IN-202");
    let all = ui.wait_for(accesskit::Role::CheckBox, "All actions");
    ui.action(all, accesskit::Action::Click);
    ui.click("Suspend");
    ui.click("Send");
    let raw = peer.receive(b"8", 2);

    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&raw).unwrap().fields();
    assert_eq!(fields.get(11), Some(&b"IN-202"[..]));
    assert_eq!(fields.get(150), Some(&b"9"[..]));
    assert_eq!(fields.get(39), Some(&b"9"[..]));
}

#[test]
fn acceptor_quick_actions_populate_calculate_and_persist_across_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("quick-defaults.db");
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    drop(socket);
    let acceptor = Profile {
        name: "Broker desk".into(),
        version: Version::Fix44,
        role: Role::Acceptor,
        sender: "BROKER".into(),
        target: "TRADER".into(),
        address,
        heartbeat: 30,
        dictionary: None,
    };
    let mut ui = workspace_with_profile(&db, &acceptor);
    ui.key(Key::F5, Modifiers::NONE);
    ui.wait_for(accesskit::Role::Label, "Listening");
    let stream = std::net::TcpStream::connect(address).unwrap();
    let mut peer = Wire::new(stream, &acceptor);
    peer.logon(1, false);
    peer.receive(b"A", 1);
    ui.wait_for(accesskit::Role::Label, "Logon complete.");

    peer.send(
        b"D",
        2,
        &[
            (11, b"ORD-100"),
            (55, b"AAPL"),
            (54, b"1"),
            (38, b"100"),
            (40, b"2"),
            (44, b"150.00"),
            (60, b"20260101-00:00:00.000"),
        ],
    );
    ui.wait_for(accesskit::Role::Label, "Incoming Orders Queue (1)");

    ui.click("ORD-100");
    // 1. Ack with zero input.
    ui.click("Ack");
    ui.click("Send");
    let mut decoder = Decoder::new(256);
    let ack_raw = peer.receive(b"8", 2);
    let ack = decoder.decode(&ack_raw).unwrap().fields();
    let order_id = ack.get(37).unwrap().to_vec();
    ui.wait_for_workspace();

    // 2. Partial fill opens pre-populated; changing LastQty & LastPx recalculates CumQty/LeavesQty/AvgPx.
    ui.click("Part");
    ui.enter("LastQty", "25");
    ui.enter("LastPx", "149.80");
    ui.enter_additional_tags("30=XNAS");
    ui.click("Send");
    let p1_raw = peer.receive(b"8", 3);
    let p1 = decoder.decode(&p1_raw).unwrap().fields();
    assert_eq!(p1.get(37), Some(order_id.as_slice()));
    assert_eq!(p1.get(32), Some(&b"25"[..]));
    assert_eq!(p1.get(31), Some(&b"149.80"[..]));
    assert_eq!(p1.get(14), Some(&b"25"[..]));
    assert_eq!(p1.get(151), Some(&b"75"[..]));
    assert_eq!(p1.get(6), Some(&b"149.8"[..]));
    assert_eq!(p1.get(30), Some(&b"XNAS"[..]));
    ui.wait_for_workspace();

    // 3. Reopening Partial fill… recalls LastQty=25 & 30=XNAS and calculates CumQty=50, LeavesQty=50, AvgPx=149.9.
    ui.click("Part");
    ui.click("Send");
    let p2_raw = peer.receive(b"8", 4);
    let p2 = decoder.decode(&p2_raw).unwrap().fields();
    assert_eq!(p2.get(37), Some(order_id.as_slice()));
    assert_eq!(p2.get(32), Some(&b"25"[..]));
    assert_eq!(p2.get(31), Some(&b"150.00"[..]));
    assert_eq!(p2.get(14), Some(&b"50"[..]));
    assert_eq!(p2.get(151), Some(&b"50"[..]));
    assert_eq!(p2.get(6), Some(&b"149.9"[..]));
    assert_eq!(p2.get(30), Some(&b"XNAS"[..]));
    ui.wait_for_workspace();

    // 4. Full fill calculates remaining 50 and exact weighted AvgPx=149.95 with zero input.
    ui.click("Fill");
    ui.click("Send");
    let full_raw = peer.receive(b"8", 5);
    let full = decoder.decode(&full_raw).unwrap().fields();
    assert_eq!(full.get(37), Some(order_id.as_slice()));
    assert_eq!(full.get(32), Some(&b"50"[..]));
    assert_eq!(full.get(14), Some(&b"100"[..]));
    assert_eq!(full.get(151), Some(&b"0"[..]));
    assert_eq!(full.get(6), Some(&b"149.95"[..]));
    ui.wait_for_workspace();

    peer.send(
        b"D",
        3,
        &[
            (11, b"ORD-101"),
            (55, b"AAPL"),
            (54, b"1"),
            (38, b"100"),
            (40, b"2"),
            (44, b"150.00"),
            (60, b"20260101-00:00:00.000"),
        ],
    );
    ui.click("ORD-101");
    // 5. Edited preference on a closed (unsent) dialog also persists across dialog opens.
    ui.click("Reject");
    let disc = ui.wait_for(accesskit::Role::DisclosureTriangle, "Additional FIX fields");
    ui.action(disc, accesskit::Action::Click);
    ui.enter("Text (58)", "Risk limit exceeded");
    ui.click("Close");
    ui.wait_for_workspace();

    ui.click("Reject");
    ui.click("Send");
    let rej_raw = peer.receive(b"8", 6);
    let rej = decoder.decode(&rej_raw).unwrap().fields();
    assert_eq!(rej.get(58), Some(&b"Risk limit exceeded"[..]));
    ui.wait_for_workspace();

    // 6. Persisted execution defaults survive closing and reopening the workspace.
    drop(peer);
    ui.key(Key::F5, Modifiers::NONE);
    ui.wait_for_stopped();
    let profile_id = ui.workspace.selected.unwrap();
    drop(ui);

    let reopened = Driver::new(&db);
    let saved = reopened
        .workspace
        .execution_defaults
        .get(&profile_id)
        .unwrap();
    assert_eq!(
        saved
            .for_action(fixtester_desktop::model::execution::Action::PartialFill)
            .last_qty,
        "25"
    );
    assert_eq!(
        saved
            .for_action(fixtester_desktop::model::execution::Action::PartialFill)
            .additional,
        "30=XNAS"
    );
    assert_eq!(
        saved
            .for_action(fixtester_desktop::model::execution::Action::Reject)
            .text,
        "Risk limit exceeded"
    );
    assert_eq!(saved.symbol_price("AAPL"), Some("150.00"));
}

#[test]
fn session_management_custom_sequences_reset_to_zero_and_clean_start() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("session-controls.db");
    let (mut ui, mut peer) = connected_workspace(&db);
    let profile = peer.profile.clone();
    let id = ui.workspace.selected.unwrap();

    // Send one order so history and sequences advance.
    ui.key(Key::N, Modifiers::CTRL);
    ui.enter("Symbol", "NVDA");
    ui.enter("Quantity", "10");
    ui.enter("Limit price", "140.00");
    ui.click("Send");
    let _ = peer.receive(b"D", 2);
    ui.wait_for_workspace();
    assert!(!ui.workspace.entries.is_empty());

    // Stop and set custom outbound/inbound sequence numbers via Session menu.
    drop(peer);
    ui.wait_for_stopped();
    ui.click("Session");
    ui.enter("Outbound (TX)", "40");
    ui.enter("Inbound (RX)", "15");
    ui.click("Apply Seq");
    let cp = ui.workspace.store.checkpoint(id).unwrap();
    assert_eq!((cp.seq.next_sender, cp.seq.next_target), (40, 15));

    // Reconnect and verify wire Logon uses 34=40 and accepts peer 34=15.
    let listener = TcpListener::bind(profile.address).unwrap();
    ui.key(Key::F5, Modifiers::NONE);
    let mut peer = Wire::new(accept(&listener), &profile);
    peer.receive(b"A", 40);
    peer.logon(15, false);
    ui.wait_for(accesskit::Role::Label, "Logon complete.");

    // 1-click Clean Start while active: stops, clears history, resets to 0 (next 1), reconnects.
    ui.click("Clean Start");
    peer.receive(b"5", 41);
    peer.send(b"5", 16, &[]);
    drop(peer);
    let mut peer = Wire::new(accept_pumping(&mut ui, &listener), &profile);
    let logon = peer.receive(b"A", 1);
    let mut decoder = Decoder::new(64);
    assert_eq!(
        decoder.decode(&logon).unwrap().fields().get_bool(141),
        Some(false)
    );
    peer.logon(1, false);
    ui.wait_for(accesskit::Role::Label, "Logon complete.");
    let cp = ui.workspace.store.checkpoint(id).unwrap();
    assert_eq!((cp.seq.next_sender, cp.seq.next_target), (2, 2));
    // Only the new Logon exchange should be in history (previous NVDA order was cleared).
    let rows = ui
        .workspace
        .store
        .history(id, &fixtester_desktop::store::Filter::default(), None)
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.kind == "A"));

    // Reset to 0 button when stopped sets TX/RX back to 1/1.
    drop(peer);
    ui.wait_for_stopped();
    ui.click("Session");
    ui.click("Reset to 0");
    let cp = ui.workspace.store.checkpoint(id).unwrap();
    assert_eq!((cp.seq.next_sender, cp.seq.next_target), (1, 1));
}

#[test]
fn session_management_match_peer_auto_match_toggle_and_test_request() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("match-peer.db");
    let (mut ui, peer) = connected_workspace(&db);
    let profile = peer.profile.clone();
    let id = ui.workspace.selected.unwrap();
    drop(peer);
    ui.wait_for_stopped();

    // Set mismatched local sequences (TX=1, RX=30), while peer expects TX=25 and sends 34=9.
    ui.workspace.store.set_sequences(id, 1, 30).unwrap();
    let listener = TcpListener::bind(profile.address).unwrap();

    // 1-click Match Peer syncs both directions automatically.
    ui.click("Match Peer");
    let mut peer1 = Wire::new(accept(&listener), &profile);
    peer1.receive(b"A", 1);
    peer1.send(
        b"5",
        8,
        &[(58, b"MsgSeqNum too low, expecting 25 but received 1")],
    );
    drop(peer1);
    let mut peer2 = Wire::new(accept(&listener), &profile);
    peer2.receive(b"A", 25);
    peer2.logon(9, false);
    ui.wait_for(accesskit::Role::Label, "Logon complete.");
    let cp = ui.workspace.store.checkpoint(id).unwrap();
    assert_eq!((cp.seq.next_sender, cp.seq.next_target), (26, 10));

    // Send TestRequest and Clear history from Session menu while Active.
    ui.click("Session");
    ui.click("Send TestRequest");
    let tr = peer2.receive(b"1", 26);
    let mut decoder = Decoder::new(64);
    let tr_id = decoder
        .decode(&tr)
        .unwrap()
        .fields()
        .get(112)
        .unwrap()
        .to_vec();
    peer2.send(b"0", 10, &[(112, &tr_id)]);
    ui.frame(Vec::new(), Modifiers::NONE);

    // Toggle persistent Auto-match checkbox and verify it survives reopening the workspace.
    ui.click("Session");
    let checkbox = ui.wait_for(accesskit::Role::CheckBox, "Auto-match peer seq on connect");
    ui.action(checkbox, accesskit::Action::Click);
    ui.click("Clear history");
    ui.wait_for(accesskit::Role::Label, "[AUTO-MATCH]");
    drop(peer2);
    ui.wait_for_stopped();
    drop(ui);

    let mut reopened = Driver::new(&db);
    reopened.wait_for(accesskit::Role::Label, "[AUTO-MATCH]");
}

#[test]
fn theme_picker_defaults_to_dark_and_persists_light_and_meadow_jade() {
    use super::Palette;
    use fixtester_desktop::model::templates::ThemeId;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("theme.db");
    let (mut ui, peer) = connected_workspace(&db);
    assert_eq!(ui.workspace.layout.theme, ThemeId::Dark);
    assert_eq!(ui.workspace.applied_theme, Some(ThemeId::Dark));
    assert!(ui.context.global_style().visuals.dark_mode);
    assert_eq!(
        ui.context.global_style().visuals.panel_fill,
        Palette::for_theme(ThemeId::Dark).bg
    );
    assert!(ui.workspace.motion.tx_flash.is_some());

    ui.wait_for(accesskit::Role::Button, "Dark");
    let labels: Vec<&str> = ui
        .nodes
        .iter()
        .filter_map(|(_, node)| node.label())
        .collect();
    let themes: Vec<&str> = ["Dark", "Light", "Meadow Jade"]
        .into_iter()
        .filter(|theme| labels.contains(theme))
        .collect();
    assert_eq!(themes, ["Dark", "Light", "Meadow Jade"]);
    for removed in [
        "Matte Emerald",
        "Matrix Neon",
        "Bloomberg Carbon",
        "Tokyo Midnight",
        "Crimson Tape",
    ] {
        assert!(
            !labels.iter().any(|label| label.contains(removed)),
            "{removed} is still offered"
        );
    }

    ui.click("Light");
    ui.frame(Vec::new(), Modifiers::NONE);
    assert_eq!(ui.workspace.layout.theme, ThemeId::Light);
    assert_eq!(ui.workspace.applied_theme, Some(ThemeId::Light));
    assert!(!ui.context.global_style().visuals.dark_mode);
    assert_eq!(
        ui.context.global_style().visuals.panel_fill,
        Palette::for_theme(ThemeId::Light).bg
    );

    ui.click("Meadow Jade");
    ui.frame(Vec::new(), Modifiers::NONE);
    assert_eq!(ui.workspace.layout.theme, ThemeId::MeadowJade);
    assert_eq!(ui.workspace.applied_theme, Some(ThemeId::MeadowJade));
    assert!(ui.context.global_style().visuals.dark_mode);
    assert_eq!(
        ui.context.global_style().visuals.panel_fill,
        Palette::for_theme(ThemeId::MeadowJade).bg
    );
    assert_eq!(
        ui.context.global_style().visuals.hyperlink_color,
        Palette::for_theme(ThemeId::MeadowJade).accent_bright
    );

    drop(peer);
    ui.wait_for_stopped();
    drop(ui);

    let mut reopened = Driver::new(&db);
    assert_eq!(reopened.workspace.layout.theme, ThemeId::MeadowJade);
    assert_eq!(reopened.workspace.applied_theme, Some(ThemeId::MeadowJade));
    assert!(reopened.context.global_style().visuals.dark_mode);
    assert_eq!(
        reopened.context.global_style().visuals.panel_fill,
        Palette::for_theme(ThemeId::MeadowJade).bg
    );

    // Switching from Meadow Jade back to Dark replaces the shared egui::Theme::Dark style.
    reopened.click("Dark");
    reopened.frame(Vec::new(), Modifiers::NONE);
    assert_eq!(reopened.workspace.layout.theme, ThemeId::Dark);
    assert_eq!(
        reopened.context.global_style().visuals.panel_fill,
        Palette::for_theme(ThemeId::Dark).bg
    );
}

#[test]
fn top_bar_controls_do_not_overlap_at_minimum_width() {
    use fixtester_desktop::model::templates::{ThemeId, builtin_layouts};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("topbar_960.db");
    let mut ui = Driver::new(&db);
    ui.workspace.set_theme(ThemeId::MeadowJade);
    ui.workspace.apply_layout(builtin_layouts()[1].clone());
    // The bar places the pickers by their width in the last frame, so draw the new layout once.
    ui.frame(Vec::new(), Modifiers::NONE);

    let badge = format!("0/{}", fixtester_desktop::model::SESSIONS_MAX);
    let wanted = [
        "Workstation",
        "Load & Benchmark",
        "FIX Conformance",
        "Dark",
        "Light",
        "Meadow Jade",
        "Layout",
        "Help",
        badge.as_str(),
    ];
    for (width, version, frame) in [
        (960.0_f32, fixtester_desktop::RELEASE),
        (1280.0, fixtester_desktop::VERSION),
    ]
    .into_iter()
    .flat_map(|(width, version)| (0..3).map(move |frame| (width, version, frame)))
    {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 600.0),
            )),
            ..Default::default()
        };
        let mut result = ui.context.run_ui(input, |ui_ctx| ui.workspace.draw(ui_ctx));
        result.textures_delta.clear();
        ui.nodes = result.platform_output.accesskit_update.unwrap().nodes;

        let mut rects: Vec<(&str, accesskit::Rect)> = Vec::new();
        for text in wanted.into_iter().chain([version]) {
            let rect = ui
                .nodes
                .iter()
                .find_map(|(_, node)| {
                    let name = node.label().or_else(|| node.value());
                    (name == Some(text)
                        || name.is_some_and(|l| l.starts_with("Layout")) && text == "Layout")
                        .then(|| node.bounds())
                        .flatten()
                })
                .unwrap_or_else(|| {
                    panic!("top-bar item {text:?} missing at {width} px (frame {frame})")
                });
            assert!(
                rect.x0 >= 0.0 && rect.x1 <= f64::from(width),
                "top-bar item {text:?} out of bounds on frame {frame}: {rect:?}"
            );
            rects.push((text, rect));
        }
        rects.sort_by(|(_, a), (_, b)| a.x0.total_cmp(&b.x0));
        for pair in rects.windows(2) {
            let (left_name, left) = pair[0];
            let (right_name, right) = pair[1];
            assert!(
                left.x1 <= right.x0 + 0.5,
                "top-bar overlap at {width} px (frame {frame}): {left_name:?} ({left:?}) overlaps {right_name:?} ({right:?})"
            );
        }
    }
}

#[test]
fn help_opens_in_every_view_and_closes_before_the_dialog_under_it() {
    use accesskit::Role::{Button, Label, Window};

    let dir = tempfile::tempdir().unwrap();
    let mut ui = Driver::new(&dir.path().join("help.db"));
    for view in [
        super::WorkspaceView::Workstation,
        super::WorkspaceView::Load,
        super::WorkspaceView::Tests,
    ] {
        ui.workspace.view = view;
        ui.click("Help");
        for text in [
            fixtester_desktop::VERSION,
            fixtester_desktop::ABOUT,
            "Main actions",
            "Shift+F5",
        ] {
            ui.wait_for(Label, text);
        }
        ui.key(Key::Escape, Modifiers::NONE);
        assert!(!ui.workspace.help_open);
    }

    // The Help button takes the focus, and Enter activates it.
    let button = ui.wait_for(Button, "Help");
    ui.action(button, accesskit::Action::Focus);
    ui.key(Key::Enter, Modifiers::NONE);
    assert!(ui.workspace.help_open);
    ui.key(Key::Escape, Modifiers::NONE);

    ui.workspace.view = super::WorkspaceView::Workstation;
    ui.click("Add profile");
    ui.key(Key::F1, Modifiers::NONE);
    ui.wait_for(Window, "FIXTester Help");
    ui.key(Key::Escape, Modifiers::NONE);
    assert!(!ui.workspace.help_open);
    assert!(ui.workspace.dialog.is_some());
    ui.key(Key::Escape, Modifiers::NONE);
    assert!(ui.workspace.dialog.is_none());
}

#[test]
fn workspace_handles_maximize_extreme_resizes_and_hidpi_scales() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("resize.db");
    let (mut ui, peer) = connected_workspace(&db);

    // Open a floating dialog so panel, central area, inspector, and floating window
    // layout paths are all exercised together during viewport transitions.
    ui.key(Key::N, Modifiers::CTRL);
    ui.wait_for(accesskit::Role::Button, "Send");

    let cases = [
        (1360.0, 820.0, 1.0, false),
        (1920.0, 1080.0, 1.0, true),
        (1920.0, 1048.0, 1.25, true),
        (1920.0, 1048.0, 1.5, true),
        (1920.0, 1080.0, 2.0, true),
        (3840.0, 2160.0, 1.0, true),
        (3840.0, 2160.0, 2.0, true),
        (960.0, 600.0, 1.0, false),
        (480.0, 320.0, 1.0, false),
        (1.0, 1.0, 1.0, false),
        (0.0, 0.0, 1.0, false),
        (1920.0, 1080.0, 1.0, true),
    ];

    for (width, height, scale, maximized) in cases {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, height),
            )),
            ..Default::default()
        };
        if let Some(viewport) = input.viewports.get_mut(&egui::ViewportId::ROOT) {
            viewport.native_pixels_per_point = Some(scale);
            viewport.maximized = Some(maximized);
        }
        let mut result = ui.context.run_ui(input, |ui_ctx| ui.workspace.draw(ui_ctx));
        result.textures_delta.clear();
        assert!(result.platform_output.accesskit_update.is_some());
    }

    // Move Inspector to the bottom row and repeat maximize/unmaximize transitions.
    ui.key(Key::Escape, Modifiers::NONE);
    ui.click("Arrange Inspector");
    ui.click("Bottom row");
    for (width, height, maximized) in [(1920.0, 1080.0, true), (1200.0, 760.0, false)] {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, height),
            )),
            ..Default::default()
        };
        if let Some(viewport) = input.viewports.get_mut(&egui::ViewportId::ROOT) {
            viewport.maximized = Some(maximized);
        }
        let mut result = ui.context.run_ui(input, |ui_ctx| ui.workspace.draw(ui_ctx));
        result.textures_delta.clear();
    }

    drop(peer);
    ui.wait_for_stopped();
}

#[test]
fn abort_load_from_workstation_and_delete_stopped_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = Driver::new(&dir.path().join("test.db"));
    ui.workspace.view = super::WorkspaceView::Load;
    ui.click("Create Loopback Pair");
    ui.click("Start Load Test");
    ui.workspace.view = super::WorkspaceView::Workstation;
    ui.click("Abort load");
    let deadline = Instant::now() + Duration::from_secs(4);
    while ui.workspace.load_panel.coordinator.is_running() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    ui.workspace.view = super::WorkspaceView::Load;
    ui.click("Delete session");
    ui.click("Delete permanently");
    assert_eq!(ui.workspace.store.profiles().unwrap().len(), 1);
}

#[test]
fn workstation_abort_and_confirmed_deletion_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workstation.db");
    let (mut ui, _peer) = connected_workspace(&path);
    ui.wait_for(accesskit::Role::Label, fixtester_desktop::RELEASE);
    ui.click("Abort session");
    ui.wait_for_stopped();
    ui.click("Delete session");
    ui.wait_for(accesskit::Role::Button, "Delete permanently");
    ui.key(Key::Escape, Modifiers::NONE);
    assert_eq!(ui.workspace.store.profiles().unwrap().len(), 1);
    ui.click("Delete session");
    ui.click("Delete permanently");
    drop(ui);
    let reopened = Driver::new(&path);
    assert!(reopened.workspace.store.profiles().unwrap().is_empty());
}

#[test]
fn run_history_regenerates_a_multi_session_report_after_reopen() {
    use fixtester_desktop::load::{ScheduleKind, report};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    let store = fixtester_desktop::store::Store::open(&path).unwrap();
    let a = store.create_loopback_pair().unwrap();
    let b = store.create_loopback_pair().unwrap();
    drop(store);
    let mut ui = Driver::new(&path);
    ui.workspace.view = super::WorkspaceView::Load;
    let config = &mut ui.workspace.load_panel.config;
    config.initiator_profile_ids = vec![a.initiator_id, b.initiator_id];
    config.acceptor_profile_ids = vec![a.acceptor_id, b.acceptor_id];
    config.name = "Two <clients>".into();
    config.warmup_secs = 0.0;
    config.schedule = ScheduleKind::MaxBurst { count: 120 };
    config.orders.replace_pct = 0;
    config.orders.cancel_pct = 0;
    config.broker.reject_pct = 0;
    ui.click("Start Load Test");
    ui.wait_for(accesskit::Role::Button, "Advanced report");
    let id = ui.workspace.load_panel.selected_report_id.clone().unwrap();
    drop(ui);

    let mut reopened = Driver::new(&path);
    reopened.workspace.view = super::WorkspaceView::Load;
    reopened.wait_for(accesskit::Role::Button, "Raw JSON");
    reopened.wait_for(accesskit::Role::Button, "Explore charts");
    assert_eq!(
        reopened.workspace.load_panel.selected_report_id.as_ref(),
        Some(&id)
    );
    let (name, _, bytes) =
        report::export_report(&reopened.workspace.store, &id, "advanced").unwrap();
    assert!(name.ends_with("-advanced.html"));
    let page = String::from_utf8(bytes).unwrap();
    assert!(page.contains("Two &lt;clients&gt;"));
    assert_eq!(
        page.matches("New → Ack · service</td><td>120</td>").count(),
        2
    );
    assert_eq!(page.matches("Slowest seconds").count(), 2);
}

#[test]
fn counterparty_import_inspect_save_and_replay_offline() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = Driver::new(&dir.path().join("lab.db"));
    let path = dir.path().join("raw.log");
    std::fs::write(&path, b"35=D|54=Z|554=secret|9001=x|").unwrap();
    ui.click("FIX Conformance");
    ui.workspace.tests.set_file_for_test(&path);
    ui.click("Import recording");
    ui.wait_for(accesskit::Role::Label, "Imported offline");
    ui.click("Load & Benchmark");
    ui.wait_for(accesskit::Role::Button, "Start Load Test");
    ui.click("Workstation");
    ui.wait_for(accesskit::Role::Button, "Add profile");
    ui.click("FIX Conformance");
    ui.click("Side (54) has an undefined value in NewOrderSingle (35=D)");
    ui.wait_for(accesskit::Role::Label, "! Side (54) has an undefined value");
    let saved = dir.path().join("saved.jsonl");
    ui.workspace.tests.set_file_for_test(&saved);
    ui.click("Save recording");
    assert!(saved.exists());
    ui.enter("Allowed tags and values", "9001");
    ui.click("Replay offline");
    ui.wait_for(accesskit::Role::Label, "Replayed offline");
    ui.wait_for(accesskit::Role::Label, "Allowed tags and values · 9001");
    assert!(ui.find(accesskit::Role::Button, "Tag 9001").is_none());
    ui.wait_for(accesskit::Role::Button, "Side (54) has an undefined value");
    ui.click("Clear results");
    assert!(ui.workspace.store.lab.report().is_none());
}

#[test]
fn problem_report_names_the_message_and_hides_values_in_private_mode() {
    use accesskit::Role::{Button, CheckBox, Label};
    let dir = tempfile::tempdir().unwrap();
    let mut ui = Driver::new(&dir.path().join("lab.db"));
    let path = dir.path().join("raw.log");
    std::fs::write(&path, b"35=D|54=Z|38=ABC|554=secret|\n35=0|100=XLON|\n").unwrap();
    ui.click("FIX Conformance");
    ui.workspace.tests.set_file_for_test(&path);
    ui.click("Import recording");
    ui.wait_for(Label, "Imported offline");
    ui.wait_for(Label, "Not conformant");
    ui.click("OrderQty (38) has a value of the wrong type");
    ui.wait_for(Label, "What this means");
    ui.wait_for(Label, "Message #1 · 35=D");
    ui.wait_for(Label, "! OrderQty (38) has a value of the wrong type");
    assert!(ui.find(Label, "ABC").is_some());
    assert!(ui.find(Label, "secret").is_none());
    ui.click("Heartbeat (35=0) 1");
    ui.wait_for(Button, "ExDestination (100) is not allowed in Heartbeat");
    assert!(ui.find(Button, "OrderQty (38)").is_none());
    ui.click("All types");
    ui.click("OrderQty (38) has a value of the wrong type");
    ui.click("Also: Side (54) has an undefined value");
    ui.wait_for(Label, "Map the value to a defined FIX value");
    let private = ui.wait_for(CheckBox, "Private mode");
    ui.action(private, accesskit::Action::Click);
    ui.click("Side (54) has an undefined value");
    ui.click("OrderQty (38) has a value of the wrong type");
    ui.wait_for(Label, "Raw · private mode");
    assert!(ui.find(Label, "ABC").is_none());
    assert!(ui.find(CheckBox, "Show original bytes").is_none());
}

#[test]
fn unreadable_global_groups_leave_the_oms_tools_available() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.db");
    let mut ui = Driver::new(&path);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute(
        "INSERT INTO workstation_store(kind,name,payload) VALUES('load_globals','book','broken')",
        [],
    )
    .unwrap();
    ui.click("FIX Conformance");
    ui.click("OMS regression (DMA) · sends FIX");
    ui.wait_for(accesskit::Role::Label, "Saved global groups are unreadable");
    ui.wait_for(accesskit::Role::Button, "Analyze DMA pair");
    ui.wait_for(accesskit::Role::Button, "Check setup");
    ui.click("Advanced settings");
    let files = ui.wait_for(accesskit::Role::DisclosureTriangle, "Import or export");
    ui.action(files, accesskit::Action::Click);
    ui.wait_for(accesskit::Role::Button, "Import profile");
    db.execute(
        "DELETE FROM workstation_store WHERE kind='load_globals'",
        [],
    )
    .unwrap();
    ui.click("Use default");
    ui.wait_for(accesskit::Role::Label, "Loaded default settings.");
}

#[test]
fn oms_regression_runs_from_the_conformance_tab_and_shows_each_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = Driver::new(&dir.path().join("oms.db"));
    let inbound = TcpListener::bind("127.0.0.1:0").unwrap();
    let venue_address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let client = Profile {
        name: "OMS client".into(),
        version: Version::Fix44,
        role: Role::Initiator,
        sender: "CLIENT".into(),
        target: "OMSIN".into(),
        address: inbound.local_addr().unwrap(),
        heartbeat: 30,
        dictionary: None,
    };
    let venue = Profile {
        name: "OMS venue".into(),
        version: Version::Fix44,
        role: Role::Acceptor,
        sender: "VENUE".into(),
        target: "OMSOUT".into(),
        address: venue_address,
        heartbeat: 30,
        dictionary: None,
    };
    let mut saved = Vec::new();
    for profile in [&client, &venue] {
        let id = ui.workspace.store.save_profile(None, profile).unwrap();
        saved.push(fixtester_desktop::store::SavedProfile {
            id,
            profile: profile.clone(),
        });
    }
    ui.workspace.profiles = ui.workspace.store.profiles().unwrap();
    for profile in &saved {
        let workspace = &mut ui.workspace;
        workspace
            .sessions
            .start(&workspace.store, profile.clone())
            .unwrap();
    }
    let mut client_wire = Wire::new(accept(&inbound), &client);
    client_wire.receive(b"A", 1);
    client_wire.logon(1, false);
    let since = Instant::now();
    let stream = loop {
        if let Ok(stream) = std::net::TcpStream::connect(venue_address) {
            break stream;
        }
        assert!(
            since.elapsed() < Duration::from_secs(4),
            "No venue listener."
        );
        thread::sleep(Duration::from_millis(15));
    };
    let mut venue_wire = Wire::new(stream, &venue);
    venue_wire.logon(1, false);
    venue_wire.receive(b"A", 1);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&stop);
    let relay = thread::spawn(move || wire::relay(client_wire, venue_wire, false, &flag));

    fixtester_desktop::load::globals::save_group(
        &ui.workspace.store,
        fixtester_desktop::load::LoadGlobals {
            label: "Shared".into(),
            symbols: "ACME,IBM".into(),
            customer: "DEFAULT,SECOND".into(),
            additional_tags: "453=1;448=DESK;447=D;452=3".into(),
            ..Default::default()
        },
        true,
    )
    .unwrap();
    ui.click("FIX Conformance");
    ui.click("OMS regression (DMA) · sends FIX");
    for (combo, name) in [
        ("Client initiator", "OMS client"),
        ("Venue acceptor", "OMS venue"),
    ] {
        let id = ui.wait_for(accesskit::Role::ComboBox, combo);
        ui.action(id, accesskit::Action::Click);
        ui.click(name);
    }
    let id = ui.wait_for(accesskit::Role::ComboBox, "All scenarios");
    ui.action(id, accesskit::Action::Click);
    ui.click("Acknowledged order fills in one execution");
    ui.wait_for(accesskit::Role::Label, "55=ACME|");
    ui.wait_for(accesskit::Role::Label, "453=1|448=DESK|447=D|452=3|");
    assert!(ui.find(accesskit::Role::TextInput, "Client tags").is_none());
    ui.click("Advanced settings");
    // One profile keeps the settings of the system, of a group, and of one scenario.
    ui.enter("Account", "ACC-ALL");
    let settings = |ui: &mut Driver, level: &str| {
        let id = ui.wait_for(accesskit::Role::ComboBox, "Settings for");
        ui.action(id, accesskit::Action::Click);
        ui.click(level);
    };
    settings(&mut ui, "    Acknowledged order fills in one execution");
    ui.enter("Client tags", "9001=ONE");
    let account = ui.wait_for(accesskit::Role::TextInput, "Account");
    assert_eq!(ui.node(account).placeholder(), Some("ACC-ALL"));
    ui.enter("Label", "UAT");
    ui.click("Save profile");
    ui.wait_for(accesskit::Role::Label, "Test profile saved.");
    let files = ui.wait_for(accesskit::Role::DisclosureTriangle, "Import or export");
    ui.action(files, accesskit::Action::Click);
    let path = dir.path().join("profile.json");
    ui.enter("Profile file", path.to_str().unwrap());
    ui.click("Export profile");
    ui.wait_for(accesskit::Role::Label, "Test profile exported.");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("ACC-ALL") && text.contains("9001=ONE"),
        "{text}"
    );
    std::fs::write(&path, text.replace("9001=ONE", "9001=TWO")).unwrap();
    ui.click("Import profile");
    ui.wait_for(
        accesskit::Role::Label,
        "Test profile imported, not saved yet.",
    );

    ui.click("Check setup");
    ui.wait_for(accesskit::Role::Label, "Setup check · ready.");
    ui.wait_until("the setup check to finish", |workspace| {
        !workspace.store.lab.status().busy
    });
    ui.click("Run OMS regression");
    ui.wait_for(accesskit::Role::Label, "1 passed · 0 failed");
    let report = ui.workspace.store.lab.suite().unwrap();
    let order = &report.results[0].transcript[0].raw;
    assert!(
        order.contains("|55=ACME|") && order.contains("|448=DESK|") && !order.contains("DEFAULT"),
        "{order}"
    );
    assert!(
        order.contains("|1=ACC-ALL|") && order.contains("|9001=TWO|"),
        "{order}"
    );
    let case = ui.wait_for(
        accesskit::Role::DisclosureTriangle,
        "Pass · Acknowledged order fills in one execution",
    );
    ui.action(case, accesskit::Action::Click);
    ui.wait_for(
        accesskit::Role::Label,
        "Each request and reply was relayed once.",
    );
    ui.enter("Seed", "7");
    ui.click("Run OMS regression");
    ui.wait_for(accesskit::Role::Label, "A seed needs 2 or more orders");
    ui.enter("Orders at the same time", "3");
    ui.click("Run OMS regression");
    ui.wait_for(
        accesskit::Role::Label,
        "3 orders at a time, seed 7 · 3 passed · 0 failed",
    );
    // The form takes no text while a run is busy, also when its result is already there.
    ui.wait_until("the mix to finish", |workspace| {
        !workspace.store.lab.status().busy
    });

    ui.enter("Orders at the same time", "");
    ui.enter("Seed", "");
    let outage = ui.wait_for(accesskit::Role::ComboBox, "Outage test");
    ui.action(outage, accesskit::Action::Click);
    ui.click("The restart command of the profile restarts the OMS");
    ui.wait_for(accesskit::Role::Label, "Enter the restart command under");
    let system = ui.wait_for(accesskit::Role::DisclosureTriangle, "System under test");
    ui.action(system, accesskit::Action::Click);
    ui.enter("Restart command", "restart-oms");
    ui.wait_for(accesskit::Role::Label, "Runs on this computer: restart-oms");
    // A click by AccessKit leaves the list open, and a second one would close it.
    if ui
        .find(accesskit::Role::Button, "Drop the client leg")
        .is_none()
    {
        ui.action(outage, accesskit::Action::Click);
    }
    ui.click("Drop the client leg");
    ui.click("Run OMS regression");
    ui.wait_for(accesskit::Role::Label, "An outage test has its own orders.");
    let id = ui.wait_for(
        accesskit::Role::ComboBox,
        "Acknowledged order fills in one execution",
    );
    if ui.find(accesskit::Role::Button, "All scenarios").is_none() {
        ui.action(id, accesskit::Action::Click);
    }
    ui.click("All scenarios");
    // This relay does not log on a second time.
    ui.enter("Reconnect (ms)", "500");
    ui.click("Run OMS regression");
    ui.wait_for(
        accesskit::Role::Label,
        "OMS outage test · 0 passed · 0 failed · 1 inconclusive",
    );
    let report = ui.workspace.store.lab.suite().unwrap();
    let reason = &report.results[0].reason;
    assert!(
        reason.contains("did not log on again on the client leg within 500 ms"),
        "{reason}"
    );
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    // The relay ended with its client leg.
    let _ = relay.join();
}

#[test]
fn session_faults_run_from_the_conformance_tab_and_show_each_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = Driver::new(&dir.path().join("faults.db"));
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    // The peer is a Workstation acceptor in another FIXTester.
    let peer = fixtester_desktop::engine::Engine::open(&dir.path().join("peer.db")).unwrap();
    let peer_id = peer
        .save_profile(&fixtester_desktop::engine::ProfileInput {
            id: None,
            name: "Peer".into(),
            version: "FIX.4.4".into(),
            sender: "VENUE".into(),
            target: "CLIENT".into(),
            role: "acceptor".into(),
            address: address.to_string(),
            heartbeat: 30,
            dictionary: fixtester_desktop::engine::DictionaryInput::Keep,
        })
        .unwrap();
    peer.start_session(peer_id, false).unwrap();
    let profile = Profile {
        name: "Fault client".into(),
        version: Version::Fix44,
        role: Role::Initiator,
        sender: "CLIENT".into(),
        target: "VENUE".into(),
        address,
        heartbeat: 30,
        dictionary: None,
    };
    let id = ui.workspace.store.save_profile(None, &profile).unwrap();
    ui.workspace.profiles = ui.workspace.store.profiles().unwrap();
    ui.workspace.selected = Some(id);

    ui.click("FIX Conformance");
    ui.click("Session faults · sends FIX");
    let choice = ui.wait_for(accesskit::Role::ComboBox, "All safe scenarios");
    ui.click("Preview session faults");
    ui.wait_for(accesskit::Role::Label, "All safe scenarios (3)");
    assert!(ui.find(accesskit::Role::Label, "Disruptive · ").is_none());
    // Another choice needs another preview.
    ui.action(choice, accesskit::Action::Click);
    ui.click("Disruptive · Tag that FIX does not define");
    ui.wait_for(
        accesskit::Role::ComboBox,
        "Disruptive · Tag that FIX does not define",
    );
    assert!(
        ui.find(accesskit::Role::Button, "Run session faults")
            .is_none()
    );
    ui.click("Preview session faults");
    ui.wait_for(
        accesskit::Role::Label,
        "Disruptive · dedicated test session only",
    );
    ui.click("Run session faults");
    ui.wait_for(
        accesskit::Role::Label,
        "0 passed · 1 failed · 0 inconclusive",
    );
    let case = ui.wait_for(
        accesskit::Role::DisclosureTriangle,
        "Fail · Tag that FIX does not define",
    );
    ui.action(case, accesskit::Action::Click);
    ui.wait_for(
        accesskit::Role::Label,
        "The peer handled the faulty message as valid.",
    );
    peer.force_stop_session(peer_id);
}

#[test]
fn dma_toggle_clears_replace_and_cancel_and_smoke_test_keeps_sessions_connected() {
    let dir = tempfile::tempdir().unwrap();
    let mut ui = Driver::new(&dir.path().join("dma_smoke.db"));
    ui.workspace.view = super::WorkspaceView::Load;
    ui.click("Create Loopback Pair");
    ui.workspace.load_panel.config.orders.replace_pct = 25;
    ui.workspace.load_panel.config.orders.cancel_pct = 15;
    ui.workspace.load_panel.config.orders.symbols = "AAPL,MSFT".into();

    let dma_cb = ui.wait_for(accesskit::Role::CheckBox, "DMA timing");
    ui.action(dma_cb, accesskit::Action::Click);
    ui.wait_for(
        accesskit::Role::Label,
        "Replace & Cancel are cleared and disabled in DMA mode.",
    );
    assert!(ui.workspace.load_panel.config.dma);
    assert_eq!(ui.workspace.load_panel.config.orders.replace_pct, 0);
    assert_eq!(ui.workspace.load_panel.config.orders.cancel_pct, 0);

    ui.click("Smoke Test (1/sym)");
    ui.wait_for(accesskit::Role::Label, "2/2 symbols passed");
    assert!(ui.workspace.load_panel.coordinator.has_connected_sessions());
    ui.click("Disconnect");
    assert!(!ui.workspace.load_panel.coordinator.has_connected_sessions());
}

fn field(raw: &[u8], tag: u32) -> Vec<u8> {
    let mut decoder = Decoder::new(256);
    let message = decoder.decode(raw).unwrap();
    message.fields().get(tag).unwrap_or_default().to_vec()
}

/// Sends `count` limit orders from the selected session; returns their ClOrdIDs.
fn send_orders(ui: &mut Driver, peer: &mut Wire, count: u64, first_seq: u64) -> Vec<String> {
    let id = ui.workspace.selected.unwrap();
    (0..count)
        .map(|n| {
            let values = OrderValues {
                symbol: "BULK".into(),
                side: "1".into(),
                quantity: "100".into(),
                price: "10.00".into(),
                ..OrderValues::default()
            };
            let order = Order::new(OrderKind::New, values, String::new());
            bulk::send_and_wait(
                &ui.workspace.sessions.handle(id).unwrap(),
                Send::Order(order),
            )
            .unwrap();
            String::from_utf8(field(&peer.receive(b"D", first_seq + n), 11)).unwrap()
        })
        .collect()
}

/// The peer reports `status` (39 and 150) for `cl_ord_id`.
fn report(peer: &mut Wire, seq: u64, cl_ord_id: &str, orig: Option<&str>, status: &[u8]) {
    let filled = status == b"2";
    let mut fields: Vec<(u32, &[u8])> = vec![
        (37, b"VENUE-1"),
        (11, cl_ord_id.as_bytes()),
        (55, b"BULK"),
        (54, b"1"),
        (38, b"100"),
        (39, status),
        (150, status),
        (14, if filled { b"100" } else { b"0" }),
        (151, if filled { b"0" } else { b"100" }),
        (6, b"0"),
    ];
    let exec_id = format!("EX-{seq}");
    fields.push((17, exec_id.as_bytes()));
    if let Some(orig) = orig {
        fields.push((41, orig.as_bytes()));
    }
    peer.send(b"8", seq, &fields);
}

#[test]
fn blotter_shows_every_order_without_a_row_cap() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("rows.db"));
    let ids = send_orders(&mut ui, &mut peer, 40, 2);
    ui.wait_for(accesskit::Role::Label, "Live Order Blotter (40)");
    for id in &ids {
        assert!(
            ui.find(accesskit::Role::CheckBox, &format!("Select {id}"))
                .is_some(),
            "row {id} is not reachable"
        );
    }
}

static STALL_RELEASED: AtomicBool = AtomicBool::new(false);

/// A session that does not confirm: waits until the test releases it, or 2 s.
fn stalled_send(_: &Handle, _: Send) -> fixtester_desktop::Result<()> {
    let since = Instant::now();
    while !STALL_RELEASED.load(Ordering::SeqCst) && since.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(1));
    }
    Err(fixtester_desktop::invalid(
        "The session did not confirm the send.",
    ))
}

#[test]
fn frames_keep_running_while_a_bulk_send_waits_on_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("stall.db"));
    let ids = send_orders(&mut ui, &mut peer, 1, 2);
    report(&mut peer, 2, &ids[0], None, b"0");
    ui.wait_for(accesskit::Role::Button, "Cancel all (1)");
    ui.click_with(
        accesskit::Role::CheckBox,
        &format!("Select {}", ids[0]),
        Modifiers::NONE,
    );
    ui.workspace.bulk_send = stalled_send;
    let cancel = ui.wait_for(accesskit::Role::Button, "Cancel selected (1)");
    let begin = Instant::now();
    ui.action(cancel, accesskit::Action::Click);
    let waited = begin.elapsed();
    ui.frame(Vec::new(), Modifiers::NONE);
    let progress = ui.find(accesskit::Role::Label, "Sending 0 of 1");
    STALL_RELEASED.store(true, Ordering::SeqCst);
    assert!(
        waited < Duration::from_millis(500),
        "the frame waited {waited:?} for a bulk send"
    );
    assert!(progress.is_some(), "the bulk bar shows no progress");
    ui.wait_for(accesskit::Role::Label, "Sent 0 of 1; skipped 0; 1 failed");
}

#[test]
fn blotter_columns_selection_and_bulk_cancel_and_replace() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bulk.db");
    let (mut ui, mut peer) = connected_workspace(&path);
    let ids = send_orders(&mut ui, &mut peer, 4, 2);
    for (seq, id) in (2..).zip(&ids) {
        report(&mut peer, seq, id, None, if seq == 5 { b"2" } else { b"0" });
    }
    ui.wait_for(accesskit::Role::Label, "Live Order Blotter (4)");
    ui.wait_for(accesskit::Role::Button, "Cancel all (3)");
    ui.wait_for(accesskit::Role::Button, "Cancel selected (0)");

    // Column picker: hide Time, move Symbol up, show OrderID.
    ui.click("Columns");
    let time = ui.wait_for(accesskit::Role::CheckBox, "Time");
    ui.action(time, accesskit::Action::Click);
    ui.click("Move Symbol up");
    let order_id = ui.wait_for(accesskit::Role::CheckBox, "OrderID");
    ui.action(order_id, accesskit::Action::Click);
    ui.key(Key::Escape, Modifiers::NONE);
    let expected = "symbol,cl_ord_id,side,quantity,price,cum_qty,leaves_qty,avg_px,status,order_id";
    assert_eq!(ui.workspace.layout.blotter_columns.encode(), expected);
    ui.wait_for(accesskit::Role::Label, "VENUE-1");

    // Rows show newest first: 4 (filled), 3, 2, 1. Click 3, Shift+click 1, Ctrl+click 2.
    let select = |id: &String| format!("Select {id}");
    ui.click_with(accesskit::Role::CheckBox, &select(&ids[2]), Modifiers::NONE);
    ui.click_with(
        accesskit::Role::CheckBox,
        &select(&ids[0]),
        Modifiers::SHIFT,
    );
    ui.wait_for(accesskit::Role::Button, "Cancel selected (3)");
    ui.click_with(
        accesskit::Role::CheckBox,
        &select(&ids[1]),
        Modifiers::COMMAND,
    );
    ui.click("Cancel selected (2)");
    let mut cancelled = vec![
        field(&peer.receive(b"F", 6), 41),
        field(&peer.receive(b"F", 7), 41),
    ];
    cancelled.sort();
    assert_eq!(cancelled, [ids[0].as_bytes(), ids[2].as_bytes()]);
    ui.wait_for(accesskit::Role::Label, "Sent 2 of 2; skipped 0");
    assert!(
        ui.workspace.dialog.is_none(),
        "Cancel selected does not confirm"
    );
    report(&mut peer, 6, &ids[0], None, b"4");
    report(&mut peer, 7, &ids[2], None, b"4");
    ui.wait_for(accesskit::Role::Button, "Replace all (1)");

    // Bulk Replace ticket: +2 ticks on every shown order; only order 2 is open.
    ui.click("Replace all (1)");
    ui.click("+/- ticks");
    ui.enter("New price", "2");
    ui.wait_for(accesskit::Role::Label, "10.00 -> 10.02");
    ui.wait_for(accesskit::Role::Label, "not eligible");
    ui.click("Send");
    let replace = peer.receive(b"G", 8);
    ui.wait_for_workspace();
    assert_eq!(field(&replace, 41), ids[1].as_bytes());
    assert_eq!(field(&replace, 44), b"10.02");
    assert_eq!(field(&replace, 38), b"100");
    ui.wait_for(accesskit::Role::Label, "Sent 1 of 4; skipped 3");
    let latest = String::from_utf8(field(&replace, 11)).unwrap();
    report(&mut peer, 8, &latest, Some(&ids[1]), b"5");
    ui.wait_for(accesskit::Role::Label, "10.02");

    // Cancel all asks once: Esc closes it, Enter confirms it.
    ui.click("Cancel all (1)");
    ui.wait_for(
        accesskit::Role::Label,
        "for each of the 1 open orders in session Loopback example",
    );
    ui.key(Key::Escape, Modifiers::NONE);
    ui.wait_for_workspace();
    assert!(peer.poll().is_none());
    ui.click("Cancel all (1)");
    ui.wait_for(accesskit::Role::Label, "for each of the 1 open orders");
    ui.key(Key::Enter, Modifiers::NONE);
    let cancel = peer.receive(b"F", 9);
    assert_eq!(field(&cancel, 41), latest.as_bytes());
    ui.wait_for_workspace();
    ui.wait_for(accesskit::Role::Label, "Sent 1 of 4; skipped 3");

    // The column choice is kept in the workspace layout.
    drop(ui);
    let reopened = Driver::new(&path);
    assert_eq!(reopened.workspace.layout.blotter_columns.encode(), expected);
    assert!(
        !reopened
            .workspace
            .layout
            .blotter_columns
            .is_visible(BlotterColumn::Time)
    );
}

/// True when the timeline shows exactly the messages that carry ClOrdID `id`.
fn shows_only_order(workspace: &Workspace, id: &str, count: usize) -> bool {
    let tag = format!("\x0111={id}\x01");
    let has = |raw: &[u8]| raw.windows(tag.len()).any(|w| w == tag.as_bytes());
    workspace.entries.len() == count && workspace.entries.iter().all(|row| has(&row.raw))
}

#[test]
#[allow(clippy::cast_possible_truncation)]
fn timeline_headers_align_move_resize_and_fit() {
    use fixtester_desktop::model::blotter::MessageColumn;
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("columns.db"));
    send_orders(&mut ui, &mut peer, 1, 2);
    let bounds = |driver: &mut Driver, label: &str| {
        let id = driver.wait_for(accesskit::Role::Label, label);
        let r = driver.node(id).bounds().unwrap();
        egui::Rect::from_min_max(
            egui::pos2(r.x0 as f32, r.y0 as f32),
            egui::pos2(r.x1 as f32, r.y1 as f32),
        )
    };
    let order = bounds(&mut ui, "New order");
    let header = bounds(&mut ui, "Message");
    let seq = bounds(&mut ui, "Seq");
    let number = ui
        .nodes
        .iter()
        .map(|(_, node)| node)
        .find(|node| {
            node.label().or_else(|| node.value()) == Some("2")
                && node
                    .bounds()
                    .is_some_and(|r| (r.y0 as f32 - order.top()).abs() < 1.0)
        })
        .unwrap()
        .bounds()
        .unwrap();
    assert!((order.left() - header.left()).abs() <= 1.0);
    assert!((number.x1 as f32 - seq.right()).abs() <= 1.0);
    let gesture = |driver: &mut Driver, from, to| {
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        for event in [
            Event::PointerMoved(from),
            button(from, true),
            Event::PointerMoved(to),
            button(to, false),
        ] {
            driver.frame(vec![event], Modifiers::NONE);
        }
        driver.frame(Vec::new(), Modifiers::NONE);
    };
    let edge = egui::pos2(f32::midpoint(seq.right(), header.left()), seq.center().y);
    gesture(&mut ui, edge, edge + egui::vec2(60.0, 0.0));
    let expanded = bounds(&mut ui, "Message");
    assert!(expanded.left() > header.left() + 50.0);
    let edge = edge + egui::vec2(60.0, 0.0);
    gesture(&mut ui, edge, edge);
    gesture(&mut ui, edge, edge);
    assert!(
        ui.workspace
            .layout
            .timeline_columns
            .width(MessageColumn::Seq)
            .is_none()
    );
    gesture(&mut ui, header.center(), seq.center());
    assert!(
        ui.workspace
            .layout
            .timeline_columns
            .encode()
            .starts_with("time,direction,kind,message,seq,")
    );
}

#[test]
fn timeline_toolbar_order_row_click_shows_its_chain_and_categories_persist() {
    use accesskit::Role::{Button, CheckBox, ComboBox, TextInput};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timeline.db");
    let (mut ui, mut peer) = connected_workspace(&path);
    let ids = send_orders(&mut ui, &mut peer, 2, 2);
    for (seq, id) in (2..).zip(&ids) {
        report(&mut peer, seq, id, None, b"0");
    }
    ui.wait_for(Button, "Cancel all (2)");

    ui.wait_for(accesskit::Role::Label, "New order");
    ui.wait_for(accesskit::Role::Label, "Execution report");
    ui.click("Message columns");
    ui.click("Move Seq up");
    let symbol = ui.wait_for(CheckBox, "Symbol");
    ui.action(symbol, accesskit::Action::Click);
    ui.key(Key::Escape, Modifiers::NONE);
    let visible = ui.workspace.layout.timeline_columns.encode();
    assert!(visible.starts_with("time,direction,seq,kind,"));
    assert!(!visible.contains("symbol"));
    assert!(
        ui.workspace
            .layout
            .blotter_columns
            .is_visible(BlotterColumn::Symbol)
    );
    ui.wait_for(TextInput, "Search tags, ClOrdID, or text");
    for name in ["All", "Sent", "Received", "More"] {
        ui.wait_for(Button, name);
    }
    for name in ["Application", "Admin", "Heartbeat", "Errors only"] {
        ui.wait_for(CheckBox, name);
    }
    let removed = [
        (Button, "Chain"),
        (Button, "Show all orders"),
        (Button, "Clear chain"),
        (Button, "Hide HB"),
        (CheckBox, "Application only"),
        (ComboBox, "Both"),
        (Button, "Analyze history"),
        (Button, "Export…"),
    ];
    for (role, name) in removed {
        assert!(ui.find(role, name).is_none(), "{role:?} {name:?} is shown");
    }
    ui.click("More");
    ui.wait_for(Button, "Analyze history");
    ui.wait_for(Button, "Export…");
    ui.key(Key::Escape, Modifiers::NONE);

    // A click on a row shows only the messages of its order and selects the first one.
    let chip = format!("Order {} ×", ids[0]);
    ui.click(&ids[0]);
    ui.wait_for(Button, &chip);
    ui.wait_until("the timeline shows the order's two messages", |w| {
        shows_only_order(w, &ids[0], 2)
    });
    let first = ui.workspace.entries.last().unwrap();
    assert_eq!(first.kind, "D");
    assert_eq!(ui.workspace.selected_row, Some(first.id));

    // Esc and the chip's × show every order again.
    ui.key(Key::Escape, Modifiers::NONE);
    assert!(ui.find(Button, &chip).is_none(), "Esc keeps the order chip");
    ui.wait_until("Esc shows every order", |w| w.entries.len() > 2);
    ui.click(&ids[0]);
    ui.click(&chip);
    ui.frame(Vec::new(), Modifiers::NONE);
    assert!(ui.find(Button, &chip).is_none(), "× keeps the order chip");
    ui.wait_until("× shows every order", |w| w.entries.len() > 2);

    // Bulk selection is independent of the order chain.
    ui.click_with(CheckBox, &format!("Select {}", ids[1]), Modifiers::NONE);
    ui.frame(Vec::new(), Modifiers::NONE);
    assert!(
        ui.find(Button, &chip).is_none(),
        "the checkbox set the chain"
    );
    right_click_row(&mut ui, &ids[0]);
    ui.wait_for(Button, &chip);
    assert!(ui.workspace.blotter_selection.contains(&ids[1]));
    ui.key(Key::Escape, Modifiers::NONE);
    ui.wait_for(Button, &chip);
    ui.click("Replace…");
    ui.assert_selected_reference(ids[0].as_bytes());
    ui.key(Key::Escape, Modifiers::NONE);
    ui.wait_for_workspace();

    // Stopping the session clears the order chain.
    ui.key(Key::F5, Modifiers::NONE);
    ui.wait_for_stopped();
    ui.frame(Vec::new(), Modifiers::NONE);
    assert!(
        ui.find(Button, &chip).is_none(),
        "Stop keeps the order chip"
    );

    // The category choice is kept in the workspace layout.
    let heartbeat = ui.wait_for(CheckBox, "Heartbeat");
    assert_eq!(ui.toggled(heartbeat), Some(accesskit::Toggled::False));
    ui.action(heartbeat, accesskit::Action::Click);
    let heartbeat = ui.wait_for(CheckBox, "Heartbeat");
    assert_eq!(ui.toggled(heartbeat), Some(accesskit::Toggled::True));
    drop(ui);
    let mut reopened = Driver::new(&path);
    assert_eq!(reopened.workspace.layout.timeline_columns.encode(), visible);
    let heartbeat = reopened.wait_for(CheckBox, "Heartbeat");
    assert_eq!(reopened.toggled(heartbeat), Some(accesskit::Toggled::True));
}

/// Counted journey from a saved, stopped initiator: connect, open a new order, type it, send,
/// see the ack in the blotter, and see the order's raw FIX. Before this flow change it took 5
/// clicks. Focus moves by keyboard; the driver focuses fields through accesskit.
#[test]
fn enter_sends_only_from_a_ticket_field_and_activates_a_focused_ticket_button() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, addr, profile) = saved_initiator(&dir.path().join("enter.db"), Version::Fix44);
    ui.click("Connect");
    let mut peer = Wire::new(accept_pumping(&mut ui, &addr), &profile);
    peer.receive(b"A", 1);
    peer.logon(1, false);
    ui.wait_for(accesskit::Role::Label, "Logon complete.");
    ui.click("New limit");
    ui.enter("Symbol", "CLK");
    ui.enter("Quantity", "100");
    ui.enter("Limit price", "10.00");
    let no_order_sent = |ui: &mut Driver, peer: &mut Wire| {
        for _ in 0..20 {
            ui.frame(Vec::new(), Modifiers::NONE);
            if let Some(message) = peer.poll() {
                assert!(
                    !message.windows(6).any(|w| w == b"\x0135=D\x01"),
                    "Enter outside a ticket field sent an order"
                );
            }
            thread::sleep(Duration::from_millis(16));
        }
    };
    // Enter in a field outside the ticket leaves the ticket open and sends nothing.
    let search = ui.wait_for(accesskit::Role::TextInput, "Search tags, ClOrdID, or text");
    ui.action(search, accesskit::Action::Focus);
    ui.key(Key::Enter, Modifiers::NONE);
    no_order_sent(&mut ui, &mut peer);
    assert!(
        ui.workspace.dialog.is_some(),
        "Enter outside the ticket closed it"
    );
    // Enter on the focused Close button closes the ticket and sends nothing.
    let close = ui.wait_for(accesskit::Role::Button, "Close");
    ui.action(close, accesskit::Action::Focus);
    ui.key(Key::Enter, Modifiers::NONE);
    ui.wait_for_workspace();
    no_order_sent(&mut ui, &mut peer);
}

#[test]
fn main_flow_connect_order_ack_and_raw_takes_at_most_four_clicks() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, addr, profile) = saved_initiator(&dir.path().join("clicks.db"), Version::Fix44);
    ui.clicks = 0;
    ui.click("Connect");
    let mut peer = Wire::new(accept_pumping(&mut ui, &addr), &profile);
    peer.receive(b"A", 1);
    peer.logon(1, false);
    ui.wait_for(accesskit::Role::Label, "Logon complete.");
    ui.click("New limit");
    ui.enter("Symbol", "CLK");
    ui.enter("Quantity", "100");
    ui.enter("Limit price", "10.00");
    ui.key(Key::Enter, Modifiers::NONE);
    let id = String::from_utf8(field(&peer.receive(b"D", 2), 11)).unwrap();
    ui.wait_for_workspace();
    report(&mut peer, 2, &id, None, b"0");
    wait_for_blotter_status(&mut ui, "New");
    // The new order is selected: the timeline shows its chain and the inspector its 35=D.
    ui.wait_for(accesskit::Role::Button, &format!("Order {id} ×"));
    ui.click("Raw");
    ui.wait_for(accesskit::Role::MultilineTextInput, "|35=D|");
    ui.wait_for(accesskit::Role::MultilineTextInput, &format!("|11={id}|"));
    assert!(ui.clicks <= 4, "the main flow took {} clicks", ui.clicks);

    // The ticket keeps the last values, and Esc closes it.
    ui.click("New limit");
    let symbol = ui.wait_for(accesskit::Role::TextInput, "Symbol");
    let value = ui
        .nodes
        .iter()
        .find(|(n, _)| *n == symbol)
        .and_then(|(_, n)| n.value());
    assert_eq!(value, Some("CLK"));
    ui.key(Key::Escape, Modifiers::NONE);
    ui.wait_for_workspace();
}

/// The Templates tab loads a template into the ticket, exports and imports JSON, and deletes the template.
#[test]
fn order_templates_load_export_import_and_delete_from_the_sidebar() {
    use fixtester_desktop::model::templates::OrderTemplate;

    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("templates.db"));
    let template = OrderTemplate {
        id: None,
        name: "Desk MSFT".into(),
        values: OrderValues {
            symbol: "MSFT".into(),
            side: "2".into(),
            order_type: "2".into(),
            quantity: "7".into(),
            price: "410.25".into(),
            ..OrderValues::default()
        },
        additional: "58=Desk".into(),
    };
    ui.workspace.store.save_order_template(&template).unwrap();
    ui.workspace.reload_templates();
    ui.click("Templates");
    ui.click("Load");
    ui.click("Send");
    let raw = peer.receive(b"D", 2);
    ui.wait_for_workspace();
    for (tag, value) in [
        (55, "MSFT"),
        (54, "2"),
        (38, "7"),
        (44, "410.25"),
        (58, "Desk"),
    ] {
        assert_eq!(field(&raw, tag), value.as_bytes(), "tag {tag}");
    }

    let file = dir.path().join("templates.json");
    ui.click("Export");
    ui.enter("Path to templates.json", file.to_str().unwrap());
    ui.click("Export JSON");
    ui.wait_for_workspace();
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("Desk MSFT")
    );

    let delete = ui.wait_for(accesskit::Role::Button, "×");
    assert_eq!(ui.node(delete).description(), Some("Delete template"));
    ui.action(delete, accesskit::Action::Click);
    ui.wait_for(accesskit::Role::Label, "No saved templates yet");
    assert_eq!(
        ui.workspace.store.order_templates().unwrap(),
        Vec::<OrderTemplate>::new()
    );

    ui.click("Import");
    ui.enter("Path to templates.json", file.to_str().unwrap());
    ui.click("Import JSON");
    ui.wait_for_workspace();
    let imported = ui.workspace.store.order_templates().unwrap();
    assert_eq!(imported.len(), 1);
    assert_eq!(imported[0].values, template.values);
}

/// Edit profile saves new values on a stopped session, and Delete removes the session.
#[test]
fn profile_edit_saves_changes_and_delete_removes_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, _listener, _profile) =
        saved_initiator(&dir.path().join("edit.db"), Version::Fix44);
    ui.click("Edit profile");
    ui.enter("Name", "Renamed venue");
    ui.enter("Heartbeat (s)", "45");
    ui.click("Save profile");
    ui.wait_for_workspace();
    let saved = ui.workspace.store.profiles().unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].profile.name, "Renamed venue");
    assert_eq!(saved[0].profile.heartbeat, 45);

    ui.click("Delete session…");
    ui.click("Delete permanently");
    ui.wait_for(accesskit::Role::Label, "Set up a FIX session");
    assert!(ui.workspace.store.profiles().unwrap().is_empty());
}

/// A session with a venue dictionary sends Raw FIX with the names of the venue. Its order buttons
/// stay off, and a venue message that looks like an order does not enter the blotter.
#[test]
fn a_session_with_a_venue_dictionary_offers_only_raw_fix() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("venue.xml");
    std::fs::write(&file, include_str!("../../tests/support/venue.xml")).unwrap();
    let (mut ui, listener, profile) = saved_initiator(&dir.path().join("venue.db"), Version::Fix44);
    ui.click("Edit profile");
    ui.click("QuickFIX XML");
    ui.click("Save profile");
    ui.wait_for(accesskit::Role::Label, "Enter the path of the QuickFIX XML");
    ui.enter("Dictionary file", file.to_str().unwrap());
    ui.click("Save profile");
    ui.wait_for_workspace();
    ui.wait_for(accesskit::Role::Label, "FIX.4.4 (venue.xml)");
    // Another edit keeps the dictionary without its path.
    ui.click("Edit profile");
    ui.enter("Heartbeat (s)", "45");
    ui.click("Save profile");
    ui.wait_for_workspace();
    let saved = ui.workspace.store.profiles().unwrap().remove(0).profile;
    assert_eq!(saved.dictionary.unwrap().name(), "venue.xml");
    assert_eq!(saved.heartbeat, 45);

    ui.click("Connect");
    let mut peer = Wire::new(accept_pumping(&mut ui, &listener), &profile);
    peer.receive(b"A", 1);
    peer.logon(1, false);
    ui.wait_until("an active session", Workspace::active);
    ui.key(Key::N, Modifiers::CTRL);
    ui.wait_for(accesskit::Role::Label, "Use Raw FIX to send its messages.");
    ui.click("Raw FIX");
    assert!(ui.find(accesskit::Role::Button, "Sample D").is_none());
    let editor = ui.wait_for(accesskit::Role::MultilineTextInput, "Raw FIX message");
    ui.action(editor, accesskit::Action::Focus);
    ui.frame(
        vec![Event::Paste("35=D|11=B7|54=2|55=2330|38=1000".into())],
        Modifiers::NONE,
    );
    ui.wait_for(accesskit::Role::Label, "35=D · SettlementInstruction");
    ui.click("Send");
    let wire = peer.receive(b"D", 2);
    assert_eq!(field(&wire, 11), b"B7");
    assert_eq!(field(&wire, 54), b"2");
    ui.wait_for_workspace();
    ui.wait_until("the sent message", |workspace| {
        workspace.entries.iter().any(|row| row.kind == "D")
    });
    assert!(ui.workspace.blotter.is_empty());
}

/// Each ticket Side, OrdType, and TimeInForce choice puts its own FIX code on the wire.
#[test]
fn ticket_side_order_type_and_time_in_force_choices_put_their_codes_on_the_wire() {
    use fixtester_desktop::model::templates::{ORDER_TYPE_OPTIONS, TIF_OPTIONS};

    const SIDES: [(&str, &str); 4] = [
        ("Buy", "1"),
        ("Sell", "2"),
        ("Sell short", "5"),
        ("Sell short exempt", "6"),
    ];
    const TYPES: [(&str, &str); 5] = [
        ("Limit", "2"),
        ("Market", "1"),
        ("Stop", "3"),
        ("Stop-Lim", "4"),
        ("Pegged", "P"),
    ];
    const TIFS: [(&str, &str); 8] = [
        ("Auto", ""),
        ("DAY", "0"),
        ("IOC", "3"),
        ("GTC", "1"),
        ("FOK", "4"),
        ("OPG", "2"),
        ("CLS", "7"),
        ("GTD", "6"),
    ];
    let hover = |options: &[(&'static str, &'static str, &'static str)], label: &str| {
        options.iter().find(|option| option.1 == label).unwrap().2
    };
    let dir = tempfile::tempdir().unwrap();
    let (mut ui, mut peer) = connected_workspace(&dir.path().join("codes.db"));
    for (n, (tif_label, tif)) in TIFS.into_iter().enumerate() {
        let (side_label, side) = SIDES[n % SIDES.len()];
        let (type_label, order_type) = TYPES[n % TYPES.len()];
        ui.click("New limit");
        ui.click(side_label);
        ui.choose("Type", hover(ORDER_TYPE_OPTIONS, type_label));
        ui.choose("Time in force", hover(TIF_OPTIONS, tif_label));
        ui.enter("Symbol", "CODES");
        ui.enter("Quantity", "10");
        if matches!(order_type, "2" | "4" | "P") {
            ui.enter("Limit price", "5.00");
        }
        if matches!(order_type, "3" | "4") {
            ui.enter("Stop price", "4.50");
        }
        if tif == "6" {
            ui.enter("ExpireDate (432)", "20991231");
        }
        ui.click("Send");
        let raw = peer.receive(b"D", 2 + n as u64);
        ui.wait_for_workspace();
        let case = format!("{side_label} / {type_label} / {tif_label}");
        assert_eq!(field(&raw, 54), side.as_bytes(), "{case}");
        assert_eq!(field(&raw, 40), order_type.as_bytes(), "{case}");
        assert_eq!(field(&raw, 59), tif.as_bytes(), "{case}");
    }
}

#[test]
fn receiver_horizontal_toolbar_sends_rpld_cxld_and_allows_invalid_responses_after_close() {
    let dir = tempfile::tempdir().unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    drop(socket);
    let acceptor = Profile {
        name: "Flex venue".into(),
        version: Version::Fix44,
        role: Role::Acceptor,
        sender: "VENUE".into(),
        target: "TRADER".into(),
        address,
        heartbeat: 30,
        dictionary: None,
    };
    let mut ui = workspace_with_profile(&dir.path().join("flex-toolbar.db"), &acceptor);
    ui.key(Key::F5, Modifiers::NONE);
    ui.wait_for(accesskit::Role::Label, "Listening");
    let stream = std::net::TcpStream::connect(address).unwrap();
    let mut peer = Wire::new(stream, &acceptor);
    peer.logon(1, false);
    peer.receive(b"A", 1);
    ui.wait_for(accesskit::Role::Label, "Logon complete.");

    peer.send(
        b"D",
        2,
        &[
            (11, b"ORD-1"),
            (55, b"AAPL"),
            (54, b"1"),
            (38, b"100"),
            (40, b"2"),
            (44, b"150.00"),
            (60, b"20260101-00:00:00.000"),
        ],
    );
    ui.wait_for(accesskit::Role::Label, "Incoming Orders Queue (1)");
    ui.click("ORD-1");
    ui.click("Ack");
    ui.click("Send");
    let _ = peer.receive(b"8", 2);
    ui.wait_for_workspace();

    // Counterparty sends Replace (35=G); receiver clicks RPLD directly on horizontal toolbar.
    peer.send(
        b"G",
        3,
        &[
            (11, b"ORD-2"),
            (41, b"ORD-1"),
            (55, b"AAPL"),
            (54, b"1"),
            (38, b"120"),
            (40, b"2"),
            (44, b"155.00"),
            (60, b"20260101-00:00:01.000"),
        ],
    );
    ui.wait_for(accesskit::Role::Label, "Pending 35=G");
    ui.click("RPLD");
    ui.click("Send");
    let rpld_raw = peer.receive(b"8", 3);
    ui.wait_for_workspace();
    assert_eq!(field(&rpld_raw, 150), b"5");
    assert_eq!(field(&rpld_raw, 11), b"ORD-2");
    assert_eq!(field(&rpld_raw, 41), b"ORD-1");

    // After Replace is accepted, Fill works directly from the toolbar using the replaced terms.
    ui.click("Fill");
    ui.click("Send");
    let fill_raw = peer.receive(b"8", 4);
    ui.wait_for_workspace();
    assert_eq!(field(&fill_raw, 150), b"F");
    assert_eq!(field(&fill_raw, 39), b"2");
    assert_eq!(field(&fill_raw, 11), b"ORD-2");
    assert_eq!(field(&fill_raw, 14), b"120");

    // Negative QA scenario: order is already Filled, counterparty sends Cancel (35=F),
    // and CXLD remains enabled on the toolbar so QA can test an invalid post-fill cancel.
    peer.send(
        b"F",
        4,
        &[
            (11, b"ORD-3"),
            (41, b"ORD-2"),
            (55, b"AAPL"),
            (54, b"1"),
            (38, b"120"),
            (60, b"20260101-00:00:02.000"),
        ],
    );
    ui.wait_for(accesskit::Role::Label, "Pending 35=F");
    ui.click("CXLD");
    ui.click("Send");
    let cxld_raw = peer.receive(b"8", 5);
    ui.wait_for_workspace();
    assert_eq!(field(&cxld_raw, 150), b"4");
    assert_eq!(field(&cxld_raw, 39), b"4");
    assert_eq!(field(&cxld_raw, 11), b"ORD-3");
    assert_eq!(field(&cxld_raw, 41), b"ORD-2");
}

#[path = "dock_tests.rs"]
mod dock_tests;
