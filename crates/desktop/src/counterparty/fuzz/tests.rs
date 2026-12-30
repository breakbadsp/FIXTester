//! Unit and mock-OMS integration tests for the OMS Negative, Garbage & Fuzzing Suite.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::drive::{materialize_case, run_all};
use super::{Category, Config, FuzzStrategy, Outcome, Preset, build_plan};
use crate::counterparty::Lab;
use crate::model::Profile;
use crate::store::SavedProfile;
use fix_codec::{UtcMillis, write_utc_timestamp};
use fix_dict::Version;
use fix_session::Role;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::Duration;

fn saved_profile(role: Role, address: SocketAddr, version: Version) -> SavedProfile {
    SavedProfile {
        id: 1,
        profile: Profile {
            name: "FuzzTest".into(),
            version,
            sender: "CLIENT".into(),
            target: "OMS".into(),
            role,
            address,
            heartbeat: 30,
            dictionary: None,
        },
    }
}

fn fix_frame(
    begin: &str,
    sender: &str,
    target: &str,
    seq: u64,
    msg_type: &str,
    body_extra: &str,
) -> Vec<u8> {
    let mut ts = [0_u8; 21];
    let stamp = String::from_utf8_lossy(write_utc_timestamp(
        UtcMillis(crate::model::now().0),
        &mut ts,
    ))
    .into_owned();
    let body = format!(
        "35={msg_type}\x0149={sender}\x0156={target}\x0134={seq}\x0152={stamp}\x01{body_extra}"
    );
    let mut bytes = format!("8={begin}\x019={}\x01", body.len()).into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    let sum = bytes.iter().copied().fold(0_u8, u8::wrapping_add);
    bytes.extend_from_slice(format!("10={sum:03}\x01").as_bytes());
    bytes
}

fn extract_tag(raw: &[u8], tag: &str) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let needle = format!("{tag}=");
    text.split('\x01')
        .find_map(|part| part.strip_prefix(&needle).map(str::to_owned))
}

#[derive(Clone, Copy)]
enum MockMode {
    /// Rejects negative orders with 35=3 / 35=8(150=8), accepts canary, answers TestRequest.
    Resilient,
    /// Accepts negative orders with 35=8(150=0) (should trigger Warning, not crash).
    PermissiveAccept,
    /// Crashes (stops accepting connections and closes socket) after receiving the 2nd app message.
    CrashOnSecondApp,
    /// Stops answering TestRequest (simulates deadlock/hang).
    HangOnProbe,
}

#[allow(clippy::too_many_lines)]
fn spawn_mock_oms(mode: MockMode) -> (SocketAddr, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        let mut oms_seq = 1_u64;
        let mut app_seen = 0_usize;
        let mut crashed = false;
        while !stop_flag.load(Ordering::Relaxed) {
            if crashed {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
            let mut buf = Vec::new();
            let mut tmp = [0_u8; 4096];
            let mut probe_count = 0_usize;
            while !stop_flag.load(Ordering::Relaxed) && !crashed {
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    Err(_) => continue,
                }
                while !buf.is_empty() {
                    match fix_codec::frame(&buf, 256 * 1024) {
                        Ok(Some(n)) => {
                            let frame: Vec<u8> = buf.drain(..n).collect();
                            let msg_type = extract_tag(&frame, "35").unwrap_or_default();
                            match msg_type.as_str() {
                                "A" => {
                                    let reply = fix_frame(
                                        "FIX.4.4",
                                        "OMS",
                                        "CLIENT",
                                        oms_seq,
                                        "A",
                                        "98=0\x01108=30\x01",
                                    );
                                    oms_seq += 1;
                                    let _ = stream.write_all(&reply);
                                }
                                "1" => {
                                    probe_count += 1;
                                    // Answer initial probe (1), hang on subsequent probes in HangOnProbe mode.
                                    if matches!(mode, MockMode::HangOnProbe) && probe_count >= 2 {
                                        continue;
                                    }
                                    let id = extract_tag(&frame, "112").unwrap_or_default();
                                    let reply = fix_frame(
                                        "FIX.4.4",
                                        "OMS",
                                        "CLIENT",
                                        oms_seq,
                                        "0",
                                        &format!("112={id}\x01"),
                                    );
                                    oms_seq += 1;
                                    let _ = stream.write_all(&reply);
                                }
                                "5" => {
                                    let reply =
                                        fix_frame("FIX.4.4", "OMS", "CLIENT", oms_seq, "5", "");
                                    oms_seq += 1;
                                    let _ = stream.write_all(&reply);
                                    break;
                                }
                                "D" | "G" | "F" | "H" | "AB" | "E" | "q" => {
                                    app_seen += 1;
                                    if matches!(mode, MockMode::CrashOnSecondApp) && app_seen >= 2 {
                                        crashed = true;
                                        break;
                                    }
                                    let cl_ord =
                                        extract_tag(&frame, "11").unwrap_or_else(|| "NONE".into());
                                    let sym =
                                        extract_tag(&frame, "55").unwrap_or_else(|| "AAPL".into());
                                    let is_canary = cl_ord.starts_with("FUZZ-CANARY");
                                    let reply = if is_canary
                                        || matches!(mode, MockMode::PermissiveAccept)
                                    {
                                        fix_frame(
                                            "FIX.4.4",
                                            "OMS",
                                            "CLIENT",
                                            oms_seq,
                                            "8",
                                            &format!(
                                                "37=ORD{oms_seq}\x0117=EX{oms_seq}\x0111={cl_ord}\x01150=0\x0139=0\x0155={sym}\x0154=1\x01151=10\x0114=0\x016=0\x01"
                                            ),
                                        )
                                    } else {
                                        let seq_ref =
                                            extract_tag(&frame, "34").unwrap_or_else(|| "1".into());
                                        fix_frame(
                                            "FIX.4.4",
                                            "OMS",
                                            "CLIENT",
                                            oms_seq,
                                            "3",
                                            &format!(
                                                "45={seq_ref}\x01372={msg_type}\x01373=5\x0158=Invalid field\x01"
                                            ),
                                        )
                                    };
                                    oms_seq += 1;
                                    let _ = stream.write_all(&reply);
                                }
                                _ => {
                                    let seq_ref =
                                        extract_tag(&frame, "34").unwrap_or_else(|| "1".into());
                                    let reply = fix_frame(
                                        "FIX.4.4",
                                        "OMS",
                                        "CLIENT",
                                        oms_seq,
                                        "3",
                                        &format!("45={seq_ref}\x01373=11\x0158=Bad msg\x01"),
                                    );
                                    oms_seq += 1;
                                    let _ = stream.write_all(&reply);
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            // Drop garbled bytes safely like a resilient FIX engine.
                            buf.clear();
                            break;
                        }
                    }
                }
            }
        }
    });

    (addr, stop, handle)
}

#[test]
fn seeded_random_generation_is_deterministic_and_single_case_replay_matches() {
    let saved = saved_profile(
        Role::Initiator,
        "127.0.0.1:1".parse().unwrap(),
        Version::Fix44,
    );
    let config = Config {
        profile: 1,
        preset: Preset::Custom,
        categories: vec![Category::RandomFuzz],
        allow_disruptive: true,
        random_count: 24,
        seed: Some(0xDEAD_BEEF_1234_5678),
        custom_tags: "9001, 5002".into(),
        custom_values: "BAD_CUSTOM".into(),
        ..Config::default()
    };
    let opts1 = config.options(&saved).unwrap();
    let opts2 = config.options(&saved).unwrap();
    let plan1 = build_plan(&opts1).unwrap();
    let plan2 = build_plan(&opts2).unwrap();
    assert_eq!(plan1.len(), 24);
    for (a, b) in plan1.iter().zip(plan2.iter()) {
        assert_eq!(a.id, b.id);
        assert_eq!(a.title, b.title);
        assert_eq!(
            materialize_case(&opts1, a, 10, 1_700_000_000_000),
            materialize_case(&opts2, b, 10, 1_700_000_000_000)
        );
    }

    // Replaying just case #13 must match case #13 from the full run verbatim.
    let replay_cfg = Config {
        replay_case: Some(13),
        ..config
    };
    let replay_opts = replay_cfg.options(&saved).unwrap();
    let single = build_plan(&replay_opts).unwrap();
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].id, plan1[12].id);
    assert_eq!(
        materialize_case(&replay_opts, &single[0], 10, 1_700_000_000_000),
        materialize_case(&opts1, &plan1[12], 10, 1_700_000_000_000)
    );
}

#[test]
fn full_catalog_covers_all_categories_on_both_sides() {
    for (role, min_cases) in [(Role::Initiator, 200), (Role::Acceptor, 150)] {
        let saved = saved_profile(role, "127.0.0.1:1".parse().unwrap(), Version::Fix44);
        let config = Config {
            profile: 1,
            preset: Preset::AggressiveFuzz,
            random_count: 20,
            seed: Some(42),
            ..Config::default()
        };
        let opts = config.options(&saved).unwrap();
        let cases = build_plan(&opts).unwrap();
        assert!(
            cases.len() >= min_cases,
            "expected >= {min_cases}, got {}",
            cases.len()
        );
        for cat in Category::ALL {
            assert!(
                cases.iter().any(|c| c.category == cat),
                "missing category {cat:?} for {role:?}"
            );
        }
    }
}

#[test]
fn resilient_mock_oms_survives_negative_and_random_fuzz_with_canary() {
    let (addr, stop, handle) = spawn_mock_oms(MockMode::Resilient);
    let saved = saved_profile(Role::Initiator, addr, Version::Fix44);
    let config = Config {
        profile: 1,
        preset: Preset::Custom,
        categories: vec![
            Category::FieldTypes,
            Category::RepeatingGroups,
            Category::RandomFuzz,
        ],
        allow_disruptive: false,
        random_count: 8,
        strategies: vec![
            FuzzStrategy::TemplateMutate,
            FuzzStrategy::TagSoup,
            FuzzStrategy::GroupChaos,
        ],
        seed: Some(777),
        probe_every: 5,
        pace_ms: 0,
        reply_ms: 1_500,
        canary_order: true,
        ..Config::default()
    };
    let mut opts = config.options(&saved).unwrap();
    opts.quick_subset = true;
    let cases = build_plan(&opts).unwrap();
    let lab = Lab::default();
    let output = run_all(&lab, &saved, &opts, &cases).unwrap();
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();

    assert!(
        output.report.health.oms_survived,
        "report: {:?}",
        output.report.health
    );
    assert_eq!(output.report.count(Outcome::Fail), 0);
    assert!(output.report.count(Outcome::Pass) >= cases.len());
    assert!(output.report.health.probes_passed >= 1);
    assert!(output.report.health.canary_status.starts_with("Passed"));
}

#[test]
fn permissive_mock_oms_flags_warning_when_accepting_invalid_orders() {
    let (addr, stop, handle) = spawn_mock_oms(MockMode::PermissiveAccept);
    let saved = saved_profile(Role::Initiator, addr, Version::Fix44);
    let config = Config {
        profile: 1,
        preset: Preset::Custom,
        categories: vec![Category::FieldTypes],
        allow_disruptive: false,
        msg_types: "D".into(),
        probe_every: 10,
        pace_ms: 0,
        reply_ms: 1_500,
        canary_order: false,
        ..Config::default()
    };
    let mut opts = config.options(&saved).unwrap();
    opts.quick_subset = true;
    let cases = build_plan(&opts).unwrap();
    let lab = Lab::default();
    let output = run_all(&lab, &saved, &opts, &cases).unwrap();
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();

    assert!(output.report.health.oms_survived);
    assert_eq!(output.report.count(Outcome::Fail), 0);
    assert!(output.report.count(Outcome::Warning) > 0);
}

#[test]
fn crashing_mock_oms_is_detected_and_pinpointed() {
    let (addr, stop, handle) = spawn_mock_oms(MockMode::CrashOnSecondApp);
    let saved = saved_profile(Role::Initiator, addr, Version::Fix44);
    let config = Config {
        profile: 1,
        preset: Preset::Custom,
        categories: vec![Category::FieldTypes],
        allow_disruptive: false,
        msg_types: "D".into(),
        probe_every: 1,
        pace_ms: 0,
        reply_ms: 300,
        connect_ms: 1_000,
        canary_order: false,
        stop_on_fail: true,
        ..Config::default()
    };
    let mut opts = config.options(&saved).unwrap();
    opts.quick_subset = true;
    let cases = build_plan(&opts).unwrap();
    let lab = Lab::default();
    let output = run_all(&lab, &saved, &opts, &cases).unwrap();
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();

    assert!(!output.report.health.oms_survived);
    assert_eq!(output.report.count(Outcome::Fail), 1);
    assert!(output.report.count(Outcome::Skipped) > 0);
}

#[test]
fn hanging_mock_oms_fails_liveness_probe() {
    let (addr, stop, handle) = spawn_mock_oms(MockMode::HangOnProbe);
    let saved = saved_profile(Role::Initiator, addr, Version::Fix44);
    let config = Config {
        profile: 1,
        preset: Preset::Custom,
        categories: vec![Category::FieldTypes],
        allow_disruptive: false,
        msg_types: "D".into(),
        probe_every: 1,
        pace_ms: 0,
        reply_ms: 250,
        connect_ms: 1_000,
        canary_order: false,
        stop_on_fail: true,
        ..Config::default()
    };
    let mut opts = config.options(&saved).unwrap();
    opts.quick_subset = true;
    let cases = build_plan(&opts).unwrap();
    let lab = Lab::default();
    let output = run_all(&lab, &saved, &opts, &cases).unwrap();
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();

    assert!(!output.report.health.oms_survived);
    assert!(output.report.count(Outcome::Fail) >= 1);
}
