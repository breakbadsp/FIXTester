---
name: verify-fix-session
description: Check FIXTester send durability and receive recovery when session, transport, sequence allocation, or SQLite history changes.
disable-model-invocation: true
---

# Verify FIX session and send durability

Last confirmed against production code at `d3fc19c25c8bccb9a5a3c51c58bf2eb289120ce5`. Move this commit only after confirming each mapped action against the implementation and rerunning both models and linked tests. Use `maintain-formal-verification-skill` to review drift since this commit.

Use the shared `statechart` skill to read TLC results. Replay any failure's shortest path against Rust with a test or fault injection; an unreproducible trace can indicate a model error, so verify code and scope before changing a property.

## Send durability

```sh
tools/check-tla.sh verification/send-durability/SendDurability.tla
cargo test --locked -p fixtester-desktop --lib
```

- `WireHasReservedSequence`: SQLite reserves a sequence before TCP can accept bytes for it (`failed_reservation_sends_no_logon`).
- `LiveRowsSurvive`: cleanup keeps committed outgoing rows until their write batch ends (`outgoing_rows_are_pinned_before_the_commit_releases_the_write_lock`).
- Covered code:
  - [`peer.rs`](../../../crates/desktop/src/transport/peer.rs): `Peer::commit_transition` commits before `write_outgoing`; dropping `PendingWrites` maps to `ReleaseBatch`; `peer::connect` reopens from the saved checkpoint.
  - [`store.rs`](../../../crates/desktop/src/store.rs): `Store::commit`, `Store::protect` (publishes pins under the write lock), `purge_before`, `trim_batch`.
  - [`session.rs`](../../../crates/fix-session/src/session.rs): `Session::write_message`.
- Assumptions and exclusions (bounds live in `SendDurability.cfg`): one row per batch; assumes SQLite transaction atomicity and committed recovery; excludes manual resets, resend gap fills and the messages that an OMS outage test sends again, exact quota accounting, peer receipt, and progress guarantees.
- Sensitivity (scratch copies): let `AttemptWrite` emit before commit or write to TCP before `Store::commit`; commit before `PublishPins` or move `Store::protect` after `tx.commit()`. Both TLC and Rust checks must fail.

## Receive recovery

```sh
tools/check-tla.sh verification/session-recovery/SessionRecovery.tla  # ~80s with 1 worker
cargo test --locked -p fix-session
```

Keep [`SessionRecovery.tla`](../../../verification/session-recovery/SessionRecovery.tla) equal to FIXSim's copy.

- Covered code (invariants and bounds live in `SessionRecovery.tla` and `SessionRecovery.cfg`):
  - [`session.rs`](../../../crates/fix-session/src/session.rs): `Session::on_message_at`, `Session::on_sequence_reset`, `sequence_is_next`, `advance_target`, `answers_test_request`.
  - Rust replays: `receive_recovery_rejects_jumps_across_disconnect_and_reconnect`, `matching_heartbeat_above_a_gap_answers_the_test_request_without_skipping`.
- Exclusions: Reset-on-Logon, `LogoutSent`, header validation, outgoing resends (tests in `transport/line.rs`, `oms_outage.rs` and `session.rs` cover them), timer values, and peer restarts that reuse sequence numbers.
- Sensitivity (scratch model): let `ReceiveAhead` deliver an application message, keep a TestRequest open after a matching Heartbeat, let any high message end it, or let a rejected reset rewind `expected`; each must break its invariant.
