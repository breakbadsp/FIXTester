# FIXTester Design Guidelines

This document captures the core product, UX, and architectural principles for FIXTester across all frontends (Desktop GUI, Embedded Web UI, and TUI).

---

## 1. Core Guideline: UI-First Extensibility (No Code Changes for QA Workflows)

> **If possible, the user should be able to configure and perform their test from the UI rather than needing a code change for everything.**

FIX testing involves hundreds of venue dialects, custom tags, non-standard workflows, and adversarial edge cases. Whenever we add a convenience feature (such as auto-generating `ClOrdID (11)` or `ExecID (17)`, picking standard enum values, or showing common order tags), we must **also** provide a generic UI mechanism so a QA engineer is never blocked waiting for a code change:

- **Convenience + Escape Hatch:** Pair curated one-click controls (e.g., `Fresh 11`, `Fresh 17`, `Fresh 37`, `Auto 60`) with generic user-driven extensibility (e.g., **Custom auto-fresh tag lists** and **inline dynamic tokens** like `{{ID}}`, `{{ID:PREFIX}}`, `{{NOW}}`, `{{TODAY}}`, `{{SEQ}}` usable on *any* tag).
- **Direct Raw FIX Handoff:** Every guided dialog (New/Replace/Cancel Order, Execution Report / Cancel Reject, and Message Inspector) provides a one-click **Open in Raw FIX** action that carries the current draft—even if invalid or incomplete—into the Raw FIX editor.
- **Custom Values & Overrides:** Enum dropdowns and auto-assigned fields (`ExecID 17`, `ExecType 150`, `OrdStatus 39`, reject reasons, etc.) must allow manual overrides and custom values from the UI rather than hardcoding closed lists.
- **User-Controlled Workspace Density:** Keep defaults clean and focused while letting users toggle persisted UI preferences (expanded action bars, visible columns, optional order tags, saved templates, quick-send vs review mode) directly from the UI.

---

## 2. QA Mindset: Flexible by Default, Never Artificially Rigid

FIXTester is a **QA and OMS testing workstation**, not a production order-routing guard rail. Testers must be able to execute **both** happy-path flows and **negative / out-of-the-box / protocol-violation** scenarios effortlessly:

- **Never Disable Response or Order Actions Based on Assumed Business Validity:**
  - Only disable actions when a physical prerequisite is missing (e.g., session is not Active, or no order/message is selected).
  - Do **not** disable receiver responses (`Ack`, `Part`, `Fill`, `Reject`, `RPLD`, `Rej Rpl`, `Pend Rpl`, `CXLD`, `Rej Cxl`, `Pend Cxl`, `Status`, `Expire`, `Bust`, etc.) because an order is already `Filled`, `Canceled`, `Rejected`, `Pending`, or because the latest message was `D`, `G`, or `F`.
  - Do **not** disable initiator single-order `Replace` or `Cancel` because an order is closed or already has a pending request—QA engineers explicitly need to test "too late to cancel/replace" and in-flight race conditions.
  - Keep safety guard rails where accidental mass-damage would occur (e.g., **Bulk** operations default to eligible orders, and **Automation** disarms on stop/restart), while keeping single-order manual testing completely open.
- **Warn, Don't Block (with Explicit Opt-In for Negative Tests):**
  - Default validation catches accidental typos in normal workflows.
  - Every manual send path supports **Skip FIX validation** (downgrading business/dictionary rules to visible warnings while preserving wire framing safety: valid ASCII, frame limits, and session envelope integrity).
  - Never overwrite or discard operator input on a failed send, and never persist negative-test overrides as normal defaults.
- **Contextual Guidance Without Locking:**
  - Highlight pending counterparty requests (e.g., a `Pending 35=G` or `Pending 35=F` indicator) and smartly resolve the best reference entry per action (`Replace` targets pending `G`/`AC`, `Cancel` targets pending `F`, `Correct`/`Bust` targets last trade, `Ack`/`Fill`/`Part` target working order)—while keeping all reference fields (`41`, `37`, `11`, `19`) editable and all actions unlocked.

---

## 3. Clutter-Free, Clean, Token-Driven UI & Desktop/Web Parity

- **Single Source of Truth:** Action catalogs (`Action`), status vocabularies (`status.rs`), column catalogs (`model/blotter.rs`), and design tokens (`design.rs`) live once in Rust and drive both the Desktop GUI and Embedded Web UI.
- **Strict Design Tokens:** All spacing, typography, radii, widths, and semantic theme colors come exclusively from `crates/desktop/src/design.rs` (enforced by `crates/desktop/tests/design_tokens.rs`). Semantic tones communicate meaning consistently across Dark, Light, and Meadow Jade themes:
  - `Positive` — acceptances & buys (`Ack`, `RPLD`)
  - `Accent` — primary completions (`Fill`)
  - `Info` — partial fills, status, informational (`Part`, `Status`, `Restate`)
  - `Warning` — pending states, cancels, adjustments (`CXLD`, `Pend New/Rpl/Cxl`, `Suspend`, `Expire`, `Correct`)
  - `Negative` — rejects, busts, destructive actions (`Reject`, `Rej Rpl`, `Rej Cxl`, `Bust`)
  - `Neutral` — secondary lifecycle states (`Done`, `Stopped`, `Calc`)
- **Progressive Disclosure:** Surface the 10 everyday receiver actions (`Ack`, `Part`, `Fill`, `Reject` | `RPLD`, `Rej Rpl`, `Pend Rpl` | `CXLD`, `Rej Cxl`, `Pend Cxl`) directly on one clean horizontal toolbar row, and let the user expand the remaining 10 lifecycle/adjustment buttons (`Pend New`, `Status`, `Expire`, `Done`, `Stopped`, `Suspend`, `Calc`, `Restate`, `Correct`, `Bust`) inline as a second horizontal row with a single persisted toggle—zero buried multi-level menus.
- **Feature Parity:** Desktop GUI and Embedded Web UI expose equivalent QA capabilities, validation feedback, live recalculations, Raw FIX generators, and escape hatches.

---

## 4. OMS Resilience, Negative & Fuzz Testing

In **FIX Conformance**, alongside the DMA OMS Regression suite and Session Faults, FIXTester includes an **OMS Negative & Fuzz Suite** (see [docs/NEGATIVE_FUZZ_TESTING.md](NEGATIVE_FUZZ_TESTING.md)) designed around one rule: **nothing FIXTester sends should crash, deadlock, or permanently break the OMS.**

- **Full-Stack Hostile Coverage:** Deterministic categories cover Wire & Framing Garbage, Session/Header/Trailer Abuse, Per-Tag Types/Boundaries/Injections, Missing Required/Duplicate/Unknown Tags, Repeating-Group Corruption, and Cross-Tag/State-Machine Chaos — plus a deterministic 64-bit seeded Random Fuzzer.
- **UI-First Customization:** QA selects 1-click presets (`Quick smoke`, `Full negative matrix`, `Aggressive garbage & fuzz`, or `Custom`), toggles categories/strategies, filters MsgTypes, injects custom OMS tags and custom hostile values, sets pacing/liveness probe cadence, and replays any exact seed or single case index directly from Desktop or Web UI without code changes.
- **Survival Oracle:** Verdicts judge OMS survival via automatic reconnect recovery, periodic `TestRequest (35=1)` / `Heartbeat (35=0)` liveness probes, and an optional final valid Canary order — flagging silently accepted invalid orders as `Warning` and crashes/hangs/garbled replies as `Fail` with exact culprit wire bytes.
