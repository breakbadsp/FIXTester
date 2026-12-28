#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use fix_codec::{Decoder, write_utc_timestamp};
use fix_dict::Version;
use fix_session::{Role, State};
use fixtester_desktop::model::{Application, Order, OrderKind, OrderValues, Profile, now};
use fixtester_desktop::store::{Categories, Direction, Filter, Reset, SavedProfile, Store};
use fixtester_desktop::transport::{Phase, Send, Sessions};

#[path = "support/wire.rs"]
mod wire;
use wire::Wire;

fn wait(mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < Duration::from_secs(6), "Timed out.");
        thread::sleep(Duration::from_millis(15));
    }
}

fn profile(role: Role, version: Version, address: SocketAddr, index: usize) -> Profile {
    Profile {
        name: format!("Test {index}"),
        version,
        sender: format!("TEST{index}"),
        target: format!("PEER{index}"),
        role,
        address,
        heartbeat: 30,
        dictionary: None,
    }
}

fn reserve() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

fn setup(root: &Path, profile: Profile) -> (PathBuf, Store, SavedProfile) {
    let db = root.join("test.db");
    let mut store = Store::open(&db).unwrap();
    let id = store.save_profile(None, &profile).unwrap();
    (db, store, SavedProfile { id, profile })
}

fn connect(sessions: &Sessions, saved: &SavedProfile, listener: Option<&TcpListener>) -> Wire {
    let stream = if let Some(listener) = listener {
        listener.accept().unwrap().0
    } else {
        wait(|| {
            sessions
                .status(saved.id)
                .is_some_and(|s| s.phase == Phase::Listening)
        });
        TcpStream::connect(saved.profile.address).unwrap()
    };
    Wire::new(stream, &saved.profile)
}

fn handshake(sessions: &Sessions, id: i64, wire: &mut Wire, send: u64, receive: u64, reset: bool) {
    if wire.profile.role == Role::Acceptor {
        wire.logon(receive, reset);
    }
    let raw = wire.receive(b"A", send);
    let mut decoder = Decoder::new(256);
    assert_eq!(
        decoder.decode(&raw).unwrap().fields().get_bool(141),
        Some(reset)
    );
    if wire.profile.role == Role::Initiator {
        wire.logon(receive, reset);
    }
    wait(|| {
        sessions
            .status(id)
            .is_some_and(|s| s.phase == Phase::Link(State::Active))
    });
}

#[test]
fn order_flow_over_tcp_in_every_version_and_role() {
    for version in Version::ALL {
        for role in [Role::Initiator, Role::Acceptor] {
            let dir = tempfile::tempdir().unwrap();
            let listener = reserve();
            let address = listener.local_addr().unwrap();
            let listener = (role == Role::Initiator).then_some(listener);
            let (db, store, saved) = setup(dir.path(), profile(role, version, address, 1));
            let id = saved.id;
            let mut sessions = Sessions::default();
            sessions.start(&store, saved.clone()).unwrap();
            let mut wire = connect(&sessions, &saved, listener.as_ref());
            handshake(&sessions, id, &mut wire, 1, 1, false);
            let mut values = OrderValues {
                symbol: "DEMO".into(),
                side: "1".into(),
                quantity: "25".into(),
                price: "12.50".into(),
                ..OrderValues::default()
            };
            sessions
                .send(
                    id,
                    Send::Order(Order::new(OrderKind::New, values.clone(), String::new())),
                )
                .unwrap();
            let new = wire.receive(b"D", 2);
            let mut decoder = Decoder::new(256);
            let fields = decoder.decode(&new).unwrap().fields();
            for &tag in version.dictionary().message("D").unwrap().body.required {
                assert!(
                    fields.get(tag).is_some(),
                    "Missing required tag {tag} in {version:?} D"
                );
            }
            assert_eq!(fields.get(40), Some(&b"2"[..]));
            assert_eq!(fields.get(44), Some(&b"12.50"[..]));
            assert_eq!(
                fields.get(21),
                (version != Version::Fix44).then_some(&b"1"[..])
            );
            let new_id = fields.get(11).unwrap().to_vec();
            let report = wire.send(
                b"8",
                2,
                &[(11, &new_id), (55, b"DEMO"), (39, b"0"), (150, b"0")],
            );
            wait(|| store.checkpoint(id).unwrap().seq.next_target == 3);
            values.price = "12.55".into();
            sessions
                .send(
                    id,
                    Send::Order(Order::new(
                        OrderKind::Replace,
                        values.clone(),
                        String::from_utf8_lossy(&new_id).into_owned(),
                    )),
                )
                .unwrap();
            let replace = wire.receive(b"G", 3);
            let fields = decoder.decode(&replace).unwrap().fields();
            for &tag in version.dictionary().message("G").unwrap().body.required {
                assert!(
                    fields.get(tag).is_some(),
                    "Missing required tag {tag} in {version:?} G"
                );
            }
            assert_eq!(fields.get(41), Some(new_id.as_slice()));
            assert_eq!(fields.get(44), Some(&b"12.55"[..]));
            assert_eq!(fields.get(38), Some(&b"25"[..]));
            let replace_id = fields.get(11).unwrap().to_vec();
            assert_ne!(replace_id, new_id);
            sessions
                .send(
                    id,
                    Send::Order(Order::new(
                        OrderKind::Cancel,
                        values.clone(),
                        String::from_utf8_lossy(&replace_id).into_owned(),
                    )),
                )
                .unwrap();
            let cancel = wire.receive(b"F", 4);
            let fields = decoder.decode(&cancel).unwrap().fields();
            for &tag in version.dictionary().message("F").unwrap().body.required {
                assert!(
                    fields.get(tag).is_some(),
                    "Missing required tag {tag} in {version:?} F"
                );
            }
            assert_eq!(fields.get(41), Some(replace_id.as_slice()));
            assert_eq!(fields.get(44), None);
            sessions
                .send(
                    id,
                    Send::Tags(Application::tags(version, "U123", "9001=demo").unwrap()),
                )
                .unwrap();
            let custom = wire.receive(b"U123", 5);
            assert_eq!(
                decoder.decode(&custom).unwrap().fields().get(9001),
                Some(&b"demo"[..])
            );
            wire.send(b"1", 3, &[(112, b"peer-check")]);
            let heartbeat = wire.receive(b"0", 6);
            assert_eq!(
                decoder.decode(&heartbeat).unwrap().fields().get(112),
                Some(&b"peer-check"[..])
            );
            sessions.stop(id);
            wire.receive(b"5", 7);
            wire.send(b"5", 4, &[]);
            wait(|| !sessions.is_running(id));
            let reopened = Store::open(&db).unwrap();
            assert_eq!(
                reopened.last_values(id, Some("DEMO")).unwrap(),
                Some(values)
            );
            let filtered = Filter {
                text: "demo".into(),
                direction: Some(Direction::Received),
                categories: Categories::parse("application"),
                ..Filter::default()
            };
            let history = reopened.history(id, &filtered, None).unwrap();
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].raw, report);
            let export = dir.path().join("report.fix");
            assert_eq!(reopened.export(id, &filtered, &export).unwrap(), 1);
            assert_eq!(std::fs::read(export).unwrap(), report);
        }
    }
}

#[test]
fn restart_gap_fill_peer_reset_rejection_and_confirmed_reset() {
    let dir = tempfile::tempdir().unwrap();
    let listener = reserve();
    let (db, store, saved) = setup(
        dir.path(),
        profile(
            Role::Initiator,
            Version::Fix44,
            listener.local_addr().unwrap(),
            1,
        ),
    );
    let id = saved.id;
    let mut sessions = Sessions::default();
    sessions.start(&store, saved.clone()).unwrap();
    let mut wire = connect(&sessions, &saved, Some(&listener));
    handshake(&sessions, id, &mut wire, 1, 1, false);
    sessions
        .send(
            id,
            Send::Tags(Application::tags(Version::Fix44, "D", "11=NeverReplay").unwrap()),
        )
        .unwrap();
    wire.receive(b"D", 2);
    wire.stream.write_all(b"8=FIX.4").unwrap();
    drop(wire);
    wait(|| !sessions.is_running(id));
    assert!(
        store
            .history(id, &Filter::default(), None)
            .unwrap()
            .iter()
            .any(|row| row.raw == b"8=FIX.4" && row.status == "Incomplete frame")
    );
    drop(sessions);
    drop(store);

    let store = Store::open(&db).unwrap();
    let mut sessions = Sessions::default();
    sessions.start(&store, saved.clone()).unwrap();
    let mut wire = connect(&sessions, &saved, Some(&listener));
    handshake(&sessions, id, &mut wire, 3, 2, false);
    wire.send(b"2", 3, &[(7, b"2"), (16, b"2")]);
    let gap = wire.receive(b"4", 2);
    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&gap).unwrap().fields();
    assert_eq!(fields.get_bool(123), Some(true));
    assert_eq!(fields.get_bool(43), Some(true));
    assert_eq!(fields.get_u64(36), Some(3));
    wire.send(b"0", 5, &[]);
    let resend = wire.receive(b"2", 4);
    assert_eq!(
        decoder.decode(&resend).unwrap().fields().get_u64(7),
        Some(4)
    );
    let mut timestamp = [0; 21];
    wire.send(
        b"4",
        4,
        &[
            (123, b"Y"),
            (36, b"6"),
            (43, b"Y"),
            (122, write_utc_timestamp(now(), &mut timestamp)),
        ],
    );
    wait(|| store.checkpoint(id).unwrap().seq.next_target == 6);
    assert!(sessions.reset(&store, id).is_err());
    drop(wire);
    wait(|| !sessions.is_running(id));

    sessions.start(&store, saved.clone()).unwrap();
    let mut wire = connect(&sessions, &saved, Some(&listener));
    wire.receive(b"A", 5);
    wire.logon(1, true);
    wait(|| !sessions.is_running(id));
    assert_eq!(store.checkpoint(id).unwrap().seq.next_target, 6);
    sessions.reset(&store, id).unwrap();
    assert_eq!(store.checkpoint(id).unwrap().reset, Reset::Armed);
    sessions.start(&store, saved.clone()).unwrap();
    let mut wire = connect(&sessions, &saved, Some(&listener));
    handshake(&sessions, id, &mut wire, 1, 1, true);
    let checkpoint = store.checkpoint(id).unwrap();
    assert_eq!(checkpoint.reset, Reset::None);
    assert_eq!(checkpoint.seq.next_sender, 2);
    assert_eq!(checkpoint.seq.next_target, 2);
}

/// A reset Logon with no reply leaves the peer state unknown. The peer can
/// have applied the reset and lost its reply, or never seen the Logon.
#[test]
fn interrupted_reset_waits_for_the_operator_in_both_peer_outcomes() {
    for peer_applied_reset in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let listener = reserve();
        let address = listener.local_addr().unwrap();
        let (db, store, saved) = setup(
            dir.path(),
            profile(Role::Initiator, Version::Fix44, address, 1),
        );
        let id = saved.id;
        let mut sessions = Sessions::default();
        sessions.reset(&store, id).unwrap();
        sessions.start(&store, saved.clone()).unwrap();
        let mut wire = connect(&sessions, &saved, Some(&listener));
        let logon = wire.receive(b"A", 1);
        let mut decoder = Decoder::new(256);
        assert_eq!(
            decoder.decode(&logon).unwrap().fields().get_bool(141),
            Some(true)
        );
        drop(wire);
        wait(|| !sessions.is_running(id));
        drop(sessions);
        drop(store);

        // The reservation is durable: a new app instance sees it.
        let store = Store::open(&db).unwrap();
        let checkpoint = store.checkpoint(id).unwrap();
        assert_eq!(checkpoint.reset, Reset::Unconfirmed);
        assert_eq!(
            (checkpoint.seq.next_sender, checkpoint.seq.next_target),
            (2, 1)
        );
        let mut sessions = Sessions::default();
        let error = sessions.start(&store, saved.clone()).unwrap_err();
        assert!(error.to_string().contains("not confirmed"), "{error}");
        assert!(!sessions.is_running(id));
        assert_eq!(store.checkpoint(id).unwrap().reset, Reset::Unconfirmed);

        if peer_applied_reset {
            // The peer sent Logon 34=1 and it was lost.
            sessions.keep_reset_numbers(&store, id).unwrap();
            sessions.start(&store, saved.clone()).unwrap();
            let mut wire = connect(&sessions, &saved, Some(&listener));
            let logon = wire.receive(b"A", 2);
            assert_eq!(
                decoder.decode(&logon).unwrap().fields().get_bool(141),
                Some(false)
            );
            wire.logon(2, false);
            let resend = wire.receive(b"2", 3);
            assert_eq!(
                decoder.decode(&resend).unwrap().fields().get_u64(7),
                Some(1)
            );
            let mut timestamp = [0; 21];
            wire.send(
                b"4",
                1,
                &[
                    (123, b"Y"),
                    (36, b"3"),
                    (43, b"Y"),
                    (122, write_utc_timestamp(now(), &mut timestamp)),
                ],
            );
            wait(|| store.checkpoint(id).unwrap().seq.next_target == 3);
            assert_eq!(store.checkpoint(id).unwrap().seq.next_sender, 4);
        } else {
            sessions.reset(&store, id).unwrap();
            sessions.start(&store, saved.clone()).unwrap();
            let mut wire = connect(&sessions, &saved, Some(&listener));
            handshake(&sessions, id, &mut wire, 1, 1, true);
            let checkpoint = store.checkpoint(id).unwrap();
            assert_eq!(
                (checkpoint.seq.next_sender, checkpoint.seq.next_target),
                (2, 2)
            );
        }
        assert_eq!(store.checkpoint(id).unwrap().reset, Reset::None);
    }
}

#[test]
fn eight_active_sessions_in_a_mix_and_unique_identity() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("test.db");
    let mut store = Store::open(&db).unwrap();
    let mut sessions = Sessions::default();
    let mut peers = Vec::new();
    for index in 0..8 {
        let role = if index % 2 == 0 {
            Role::Acceptor
        } else {
            Role::Initiator
        };
        let listener = reserve();
        let profile = profile(role, Version::Fix43, listener.local_addr().unwrap(), index);
        let listener = (role == Role::Initiator).then_some(listener);
        let id = store.save_profile(None, &profile).unwrap();
        assert!(store.save_profile(None, &profile).is_err());
        let saved = SavedProfile { id, profile };
        sessions.start(&store, saved.clone()).unwrap();
        let mut wire = connect(&sessions, &saved, listener.as_ref());
        handshake(&sessions, id, &mut wire, 1, 1, false);
        peers.push(wire);
    }
    assert_eq!(sessions.count(), 8);
    let nine = profile(
        Role::Acceptor,
        Version::Fix44,
        reserve().local_addr().unwrap(),
        9,
    );
    let id = store.save_profile(None, &nine).unwrap();
    assert!(
        sessions
            .start(&store, SavedProfile { id, profile: nine })
            .is_err()
    );
}

#[test]
fn acceptor_requires_armed_reset_and_reconnects_after_heartbeat_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let mut profile = profile(
        Role::Acceptor,
        Version::Fix44,
        reserve().local_addr().unwrap(),
        1,
    );
    profile.heartbeat = 1;
    let (_db, store, saved) = setup(dir.path(), profile);
    let id = saved.id;
    let mut sessions = Sessions::default();
    sessions.reset(&store, id).unwrap();
    sessions.start(&store, saved.clone()).unwrap();
    let mut wrong_peer = connect(&sessions, &saved, None);
    wrong_peer.logon(1, false);
    let mut bytes = [0; 128];
    assert_eq!(
        std::io::Read::read(&mut wrong_peer.stream, &mut bytes).unwrap(),
        0
    );
    assert_eq!(store.checkpoint(id).unwrap().reset, Reset::Armed);
    assert_eq!(store.checkpoint(id).unwrap().seq.next_target, 1);

    let mut peer = connect(&sessions, &saved, None);
    handshake(&sessions, id, &mut peer, 1, 1, true);
    assert_eq!(store.checkpoint(id).unwrap().reset, Reset::None);
    peer.receive(b"0", 2);
    let test = peer.receive(b"1", 3);
    let mut decoder = Decoder::new(256);
    let fields = decoder.decode(&test).unwrap().fields();
    peer.send(b"0", 2, &[(112, fields.get(112).unwrap())]);
    peer.receive(b"0", 4);
    peer.receive(b"1", 5);
    wait(|| {
        sessions.status(id).is_some_and(|status| {
            status.phase == Phase::Listening && status.notice.contains("HeartbeatTimeout")
        })
    });
    let mut peer = connect(&sessions, &saved, None);
    handshake(&sessions, id, &mut peer, 6, 3, false);
    assert_eq!(store.checkpoint(id).unwrap().seq.next_target, 4);
}

#[test]
fn checksum_error_preserves_the_following_frame_and_requests_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let listener = reserve();
    let (_db, store, saved) = setup(
        dir.path(),
        profile(
            Role::Initiator,
            Version::Fix44,
            listener.local_addr().unwrap(),
            1,
        ),
    );
    let id = saved.id;
    let mut sessions = Sessions::default();
    sessions.start(&store, saved.clone()).unwrap();
    let mut peer = connect(&sessions, &saved, Some(&listener));
    handshake(&sessions, id, &mut peer, 1, 1, false);

    let mut bad = peer.message(b"8", 2, &[(11, b"CORRUPTED"), (150, b"0")]);
    let checksum_digit = bad.len() - 2;
    bad[checksum_digit] = if bad[checksum_digit] == b'0' {
        b'1'
    } else {
        b'0'
    };
    let good = peer.message(b"8", 3, &[(11, b"NEXT"), (150, b"0")]);
    peer.stream
        .write_all(&[bad.as_slice(), good.as_slice()].concat())
        .unwrap();
    let resend = peer.receive(b"2", 2);
    let mut decoder = Decoder::new(256);
    assert_eq!(
        decoder.decode(&resend).unwrap().fields().get_u64(7),
        Some(2)
    );
    let rows = store
        .history(
            id,
            &Filter {
                direction: Some(Direction::Received),
                text: String::new(),
                categories: Categories::parse("application"),
                ..Filter::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].raw, good);
    assert_eq!(rows[0].status, "Received");
    assert_eq!(rows[1].raw, bad);
    assert_eq!(rows[1].status, "Invalid checksum");
    assert_eq!(store.checkpoint(id).unwrap().seq.next_target, 2);

    let mut timestamp = [0; 21];
    peer.send(
        b"4",
        2,
        &[
            (43, b"Y"),
            (122, write_utc_timestamp(now(), &mut timestamp)),
            (123, b"Y"),
            (36, b"4"),
        ],
    );
    wait(|| store.checkpoint(id).unwrap().seq.next_target == 4);
    assert!(sessions.is_running(id));

    let malformed = [b"8=FIX.4.4\x019=X\x01".as_slice(), &good].concat();
    peer.stream.write_all(&malformed).unwrap();
    wait(|| !sessions.is_running(id));
    let rows = store.history(id, &Filter::default(), None).unwrap();
    assert_eq!(rows[0].status, "Invalid frame");
    assert_eq!(store.checkpoint(id).unwrap().seq.next_target, 4);
}

type ExpectedLeg<'a> = (
    &'a [u8],
    &'a [u8],
    &'a [u8],
    &'a [u8],
    Option<&'a [u8]>,
    &'a [u8],
);

#[test]
fn grouped_orders_send_versioned_counts_and_entries() {
    use fixtester_desktop::model::grouped::{Contract, GroupedOrder, Leg, MultilegOrder, Side};

    for version in Version::ALL {
        let dir = tempfile::tempdir().unwrap();
        let listener = reserve();
        let profile = profile(Role::Initiator, version, listener.local_addr().unwrap(), 1);
        let (_, store, saved) = setup(dir.path(), profile);
        let mut sessions = Sessions::default();
        sessions.start(&store, saved.clone()).unwrap();
        let mut peer = connect(&sessions, &saved, Some(&listener));
        handshake(&sessions, saved.id, &mut peer, 1, 1, false);

        let orders = ["ALPHA", "BETA"].map(|symbol| OrderValues {
            symbol: symbol.into(),
            quantity: "10".into(),
            price: "5.50".into(),
            ..OrderValues::default()
        });
        sessions
            .send(
                saved.id,
                Send::GroupedOrder(GroupedOrder::List(orders.into())),
            )
            .unwrap();

        let raw = peer.receive(b"E", 2);
        let mut decoder = Decoder::new(256);
        let list = decoder.decode(&raw).unwrap().fields();
        assert_eq!(list.get(394), Some(b"3".as_slice()));
        assert_eq!(list.get_u64(68), Some(2));
        let definition = version.dictionary().message("E").unwrap().body.groups[0];
        let group = list.group(definition).unwrap().unwrap();
        assert_eq!(group.len(), 2);
        let list_id = std::str::from_utf8(list.get(66).unwrap()).unwrap();
        for (index, (entry, symbol)) in group.entries().zip(["ALPHA", "BETA"]).enumerate() {
            let id = format!("{list_id}-{}", index + 1);
            let number = (index + 1).to_string();
            let time = entry.get(60).unwrap();
            assert!(fix_codec::parse_utc_timestamp(time).is_some());
            let mut expected = vec![(11, id.as_bytes()), (67, number.as_bytes())];
            if version != Version::Fix44 {
                expected.push((21, b"1"));
            }
            expected.extend([
                (55, symbol.as_bytes()),
                (54, b"1"),
                (60, time),
                (38, b"10"),
                (40, b"2"),
                (44, b"5.50"),
            ]);
            assert_eq!(entry.iter().collect::<Vec<_>>(), expected);
        }

        let mut multileg = MultilegOrder {
            symbol: "DEMO-SPREAD".into(),
            quantity: "5".into(),
            price: "-0.25".into(),
            cfi: String::new(),
            legs: [
                (Contract::Future, "FUT-Z", Side::Buy, "", "202712"),
                (Contract::Call, "OPT-C", Side::Sell, "100", "20271217"),
                (Contract::Put, "OPT-P", Side::Buy, "95", "202712"),
            ]
            .map(|(contract, symbol, side, strike, maturity)| Leg {
                contract,
                symbol: symbol.into(),
                side,
                strike: strike.into(),
                maturity: maturity.into(),
                ratio: "2".into(),
            })
            .into(),
        };
        sessions
            .send(
                saved.id,
                Send::GroupedOrder(GroupedOrder::Multileg(multileg.clone())),
            )
            .unwrap();
        if version == Version::Fix42 {
            wait(|| {
                sessions
                    .status(saved.id)
                    .is_some_and(|state| state.send_error.is_some())
            });
            assert_eq!(store.checkpoint(saved.id).unwrap().seq.next_sender, 3);
        } else {
            let raw = peer.receive(b"AB", 3);
            let order = decoder.decode(&raw).unwrap().fields();
            assert_eq!(order.get(54), Some(&b"B"[..]));
            assert_eq!(order.get(44), Some(&b"-0.25"[..]));
            assert_eq!(
                order.get(21),
                (version == Version::Fix43).then_some(&b"1"[..])
            );
            let definition = version
                .dictionary()
                .message("AB")
                .unwrap()
                .body
                .groups
                .iter()
                .find(|group| group.count_tag == 555)
                .unwrap();
            let group = order.group(definition).unwrap().unwrap();
            assert_eq!(group.len(), 3);
            assert_eq!(order.get(167), Some(b"MLEG".as_slice()));
            assert_eq!(order.get(461), Some(b"OMXXXN".as_slice()));
            let expected_legs: [ExpectedLeg<'_>; 3] = [
                (b"FUT-Z", b"FXXXXX", b"FUT", b"202712", None, b"1"),
                (b"OPT-C", b"OCXXXX", b"OPT", b"20271217", Some(b"100"), b"2"),
                (b"OPT-P", b"OPXXXX", b"OPT", b"202712", Some(b"95"), b"1"),
            ];
            for (leg, (symbol, cfi, security, maturity, strike, side)) in
                group.entries().zip(expected_legs)
            {
                let mut expected = vec![(600, symbol), (608, cfi)];
                if version == Version::Fix44 {
                    expected.push((609, security));
                }
                let maturity_tag = if version == Version::Fix43 && maturity.len() == 8 {
                    611
                } else {
                    610
                };
                expected.push((maturity_tag, maturity));
                if let Some(strike) = strike {
                    expected.push((612, strike));
                }
                expected.extend([(623, b"2".as_slice()), (624, side)]);
                assert_eq!(leg.iter().collect::<Vec<_>>(), expected);
            }

            multileg.legs = vec![multileg.legs[0].clone(); 2];
            multileg.legs[1].side = Side::Sell;
            sessions
                .send(
                    saved.id,
                    Send::GroupedOrder(GroupedOrder::Multileg(multileg)),
                )
                .unwrap();
            let raw = peer.receive(b"AB", 4);
            let order = decoder.decode(&raw).unwrap().fields();
            assert_eq!(order.get(461), Some(b"FMXXS".as_slice()));
            assert_eq!(order.get_u64(555), Some(2));
        }
    }
}

#[path = "support/automation.rs"]
mod automation;

#[path = "support/oms.rs"]
mod oms;

#[test]
fn auto_match_syncs_inbound_and_outbound_sequences_for_initiator_and_acceptor() {
    use fixtester_desktop::transport::StartOptions;

    // 1. Initiator: TX too low (1 vs peer expected 45) & RX too high (50 vs peer 13).
    let dir = tempfile::tempdir().unwrap();
    let listener = reserve();
    let (_, store, saved) = setup(
        dir.path(),
        profile(
            Role::Initiator,
            Version::Fix44,
            listener.local_addr().unwrap(),
            1,
        ),
    );
    let id = saved.id;
    let mut sessions = Sessions::default();
    sessions.set_sequences(&store, id, 1, 50).unwrap();
    sessions
        .start_with_options(
            &store,
            saved.clone(),
            &StartOptions {
                auto_match: true,
                ..StartOptions::default()
            },
        )
        .unwrap();

    // First attempt: peer rejects Logon(1) with Logout specifying expected 45.
    let mut peer1 = connect(&sessions, &saved, Some(&listener));
    peer1.receive(b"A", 1);
    peer1.send(
        b"5",
        12,
        &[(58, b"MsgSeqNum too low, expecting 45 but received 1")],
    );
    drop(peer1);

    // Second attempt: initiator automatically reconnects with 34=45 and accepts peer 34=13.
    let mut peer2 = connect(&sessions, &saved, Some(&listener));
    peer2.receive(b"A", 45);
    peer2.logon(13, false);
    wait(|| {
        sessions
            .status(id)
            .is_some_and(|s| s.phase == Phase::Link(State::Active))
    });
    let cp = store.checkpoint(id).unwrap();
    assert_eq!((cp.seq.next_sender, cp.seq.next_target), (46, 14));
    sessions.stop(id);
    peer2.receive(b"5", 46);
    peer2.send(b"5", 14, &[]);
    wait(|| !sessions.is_running(id));

    // 2. Acceptor: peer sends Logon(34=7, 789=25) -> Acceptor matches both on first try.
    let acceptor_listener = reserve();
    let acceptor_addr = acceptor_listener.local_addr().unwrap();
    drop(acceptor_listener);
    let acc_dir = dir.path().join("acc");
    std::fs::create_dir_all(&acc_dir).unwrap();
    let (_, a_store, a_saved) = setup(
        &acc_dir,
        profile(Role::Acceptor, Version::Fix44, acceptor_addr, 2),
    );
    let aid = a_saved.id;
    let mut a_sessions = Sessions::default();
    a_sessions.set_sequences(&a_store, aid, 1, 50).unwrap();
    a_sessions
        .start_with_options(
            &a_store,
            a_saved.clone(),
            &StartOptions {
                auto_match: true,
                ..StartOptions::default()
            },
        )
        .unwrap();
    let mut peer = connect(&a_sessions, &a_saved, None);
    peer.send(b"A", 7, &[(98, b"0"), (108, b"30"), (789, b"25")]);
    peer.receive(b"A", 25);
    wait(|| {
        a_sessions
            .status(aid)
            .is_some_and(|s| s.phase == Phase::Link(State::Active))
    });
    let cp = a_store.checkpoint(aid).unwrap();
    assert_eq!((cp.seq.next_sender, cp.seq.next_target), (26, 8));

    // 3. Acceptor Logout mismatch: peer reconnects after reporting expecting 60.
    peer.send(
        b"5",
        8,
        &[(58, b"MsgSeqNum too low, expecting 60 but received 25")],
    );
    peer.receive(b"5", 26);
    drop(peer);
    wait(|| {
        a_sessions
            .status(aid)
            .is_some_and(|s| s.phase == Phase::Listening)
            && a_store.checkpoint(aid).unwrap().seq.next_sender == 60
    });
    let mut peer = connect(&a_sessions, &a_saved, None);
    peer.logon(9, false);
    peer.receive(b"A", 60);
    wait(|| {
        a_sessions
            .status(aid)
            .is_some_and(|s| s.phase == Phase::Link(State::Active))
    });
    let cp = a_store.checkpoint(aid).unwrap();
    assert_eq!((cp.seq.next_sender, cp.seq.next_target), (61, 10));
}

/// An initiator started right after an acceptor in the same process must never find the
/// port closed: the acceptor listens before `start` returns, and a busy port fails `start`.
#[test]
fn acceptor_listens_before_start_returns() {
    let dir = tempfile::tempdir().unwrap();
    let busy = reserve();
    let address = busy.local_addr().unwrap();
    let (_, store, saved) = setup(
        dir.path(),
        profile(Role::Acceptor, Version::Fix44, address, 1),
    );
    let mut sessions = Sessions::default();
    let error = sessions.start(&store, saved.clone()).unwrap_err();
    assert!(!sessions.is_running(saved.id), "{error}");
    drop(busy);

    sessions.start(&store, saved.clone()).unwrap();
    let stream = TcpStream::connect(address).expect("the acceptor was not listening");
    let mut wire = Wire::new(stream, &saved.profile);
    handshake(&sessions, saved.id, &mut wire, 1, 1, false);
}

#[test]
fn manual_test_request_heartbeat_and_force_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let listener = reserve();
    let (_, store, saved) = setup(
        dir.path(),
        profile(
            Role::Initiator,
            Version::Fix44,
            listener.local_addr().unwrap(),
            1,
        ),
    );
    let id = saved.id;
    let mut sessions = Sessions::default();
    sessions.start(&store, saved.clone()).unwrap();
    let mut wire = connect(&sessions, &saved, Some(&listener));
    handshake(&sessions, id, &mut wire, 1, 1, false);

    sessions.send_test_request(id).unwrap();
    let tr = wire.receive(b"1", 2);
    let mut decoder = Decoder::new(64);
    let tr_id = decoder
        .decode(&tr)
        .unwrap()
        .fields()
        .get(112)
        .unwrap()
        .to_vec();
    wire.send(b"0", 2, &[(112, &tr_id)]);
    wait(|| store.checkpoint(id).unwrap().seq.next_target == 3);

    sessions.send_heartbeat(id).unwrap();
    wire.receive(b"0", 3);

    // Force disconnect closes TCP immediately without sending Logout (35=5).
    sessions.force_stop(id);
    let mut buf = [0u8; 64];
    assert_eq!(std::io::Read::read(&mut wire.stream, &mut buf).unwrap(), 0);
    wait(|| !sessions.is_running(id));
}

/// Bulk Cancel and Replace on the wire: one message for each eligible order, built by the
/// single-row builders (I1, I2, I3).
#[test]
fn bulk_cancel_and_replace_send_one_message_per_eligible_order() {
    use fixtester_desktop::engine::{Engine, OrderRequest, ProfileInput, ReplaceOverrides};
    use fixtester_desktop::model::bulk::{BulkAction, PriceMode, ReplaceTicket};

    let dir = tempfile::tempdir().unwrap();
    let listener = reserve();
    let address = listener.local_addr().unwrap();
    let peer = profile(Role::Initiator, Version::Fix44, address, 1);
    let engine = Engine::open(&dir.path().join("bulk.db")).unwrap();
    let id = engine
        .save_profile(&ProfileInput {
            id: None,
            name: peer.name.clone(),
            version: "FIX.4.4".into(),
            sender: peer.sender.clone(),
            target: peer.target.clone(),
            role: "initiator".into(),
            address: address.to_string(),
            heartbeat: 30,
            dictionary: fixtester_desktop::engine::DictionaryInput::Keep,
        })
        .unwrap();
    engine.start_session(id, false).unwrap();
    let mut wire = Wire::new(listener.accept().unwrap().0, &peer);
    wire.receive(b"A", 1);
    wire.logon(1, false);
    wait(|| {
        engine
            .profiles()
            .unwrap()
            .iter()
            .any(|p| p.id == id && p.active)
    });

    let field = |raw: &[u8], tag: u32| {
        let mut decoder = Decoder::new(256);
        decoder
            .decode(raw)
            .unwrap()
            .fields()
            .get(tag)
            .map_or_else(Vec::new, <[u8]>::to_vec)
    };
    let body = |raw: &[u8]| {
        let mut decoder = Decoder::new(256);
        decoder
            .decode(raw)
            .unwrap()
            .fields()
            .iter()
            .filter(|(tag, _)| !matches!(tag, 9 | 10 | 11 | 34 | 41 | 52 | 60))
            .map(|(tag, value)| (tag, value.to_vec()))
            .collect::<Vec<_>>()
    };
    let snapshot = || engine.snapshot(Some(id), &Filter::default(), None).unwrap();

    let mut ids = Vec::new();
    for seq in 2..=5 {
        engine
            .send_order(
                id,
                OrderRequest {
                    kind: "new".into(),
                    symbol: "BULK".into(),
                    side: "1".into(),
                    order_type: "2".into(),
                    quantity: "100".into(),
                    price: "10.00".into(),
                    ..OrderRequest::default()
                },
            )
            .unwrap();
        ids.push(field(&wire.receive(b"D", seq), 11));
    }
    for (seq, cl_ord_id) in (2..).zip(&ids) {
        let filled = seq == 5;
        let (status, cum, leaves) = if filled {
            (b"2", b"100".as_slice(), b"0".as_slice())
        } else {
            (b"0", b"0".as_slice(), b"100".as_slice())
        };
        wire.send(
            b"8",
            seq,
            &[
                (37, format!("O{seq}").as_bytes()),
                (17, format!("E{seq}").as_bytes()),
                (11, cl_ord_id),
                (55, b"BULK"),
                (54, b"1"),
                (38, b"100"),
                (39, status),
                (150, status),
                (14, cum),
                (151, leaves),
                (6, b"0"),
            ],
        );
    }
    wait(|| {
        let mut statuses: Vec<_> = snapshot()
            .blotter
            .into_iter()
            .map(|o| o.ord_status)
            .collect();
        statuses.sort();
        statuses == ["0", "0", "0", "2"]
    });
    let roots: Vec<String> = ids
        .iter()
        .map(|id| String::from_utf8(id.clone()).unwrap())
        .collect();

    // Replace selected (orders 1, 2, and the filled 4) by +2 ticks: G for 1 and 2 only.
    let selected = [roots[0].clone(), roots[1].clone(), roots[3].clone()];
    let ticket = ReplaceTicket {
        price_mode: PriceMode::Ticks,
        price: "+2".into(),
        ..ReplaceTicket::default()
    };
    let report = engine
        .send_bulk(id, &selected, &BulkAction::Replace(ticket))
        .unwrap();
    assert_eq!(
        (report.sent, report.total, report.skipped.len()),
        (2, 3, 1),
        "{}",
        report.notice()
    );
    assert_eq!(report.notice(), "Sent 2 of 3; skipped 1 (not eligible: 1)");
    // The plan follows the blotter order: newest order first.
    let mut replaces = [wire.receive(b"G", 6), wire.receive(b"G", 7)];
    replaces.sort_by_key(|raw| field(raw, 41));
    for (raw, original) in replaces.iter().zip(&ids) {
        assert_eq!(&field(raw, 41), original);
        assert_eq!(field(raw, 44), b"10.02");
        assert_eq!(field(raw, 38), b"100");
        assert!(!ids.contains(&field(raw, 11)));
    }
    assert_ne!(field(&replaces[0], 11), field(&replaces[1], 11));

    // The single-row Replace of order 3 with the same price builds the same message.
    let third = snapshot()
        .blotter
        .into_iter()
        .find(|o| o.root_cl_ord_id == roots[2])
        .unwrap();
    engine
        .send_replace_from_entry(
            id,
            third.latest_order_entry_id,
            &ReplaceOverrides {
                price: Some("10.02".into()),
                ..ReplaceOverrides::default()
            },
        )
        .unwrap();
    let single = wire.receive(b"G", 8);
    assert_eq!(field(&single, 41), ids[2]);
    assert_eq!(body(&replaces[0]), body(&single));

    // While the replaces wait for a report, the orders are not eligible.
    let report = engine.send_bulk(id, &roots, &BulkAction::Cancel).unwrap();
    assert_eq!((report.sent, report.total), (0, 4));
    assert!(wire.poll().is_none());

    let mut latest = Vec::new();
    for (seq, (raw, original)) in (6..).zip(replaces.iter().chain([&single]).zip(&ids)) {
        let cl_ord_id = field(raw, 11);
        wire.send(
            b"8",
            seq,
            &[
                (37, b"O"),
                (17, format!("R{seq}").as_bytes()),
                (11, &cl_ord_id),
                (41, original),
                (55, b"BULK"),
                (54, b"1"),
                (38, b"100"),
                (39, b"5"),
                (150, b"5"),
                (14, b"0"),
                (151, b"100"),
                (6, b"0"),
            ],
        );
        latest.push(cl_ord_id);
    }
    wait(|| snapshot().blotter.iter().filter(|o| o.eligible).count() == 3);

    // Cancel all: exactly one F for each open order, at its latest ClOrdID.
    let report = engine.send_bulk(id, &roots, &BulkAction::Cancel).unwrap();
    assert_eq!((report.sent, report.total, report.skipped.len()), (3, 4, 1));
    let mut cancelled: Vec<_> = (9..=11)
        .map(|seq| field(&wire.receive(b"F", seq), 41))
        .collect();
    cancelled.sort();
    latest.sort();
    assert_eq!(cancelled, latest);
    thread::sleep(Duration::from_millis(100));
    assert!(wire.poll().is_none(), "no message for the filled order");
    engine.shutdown();
}
