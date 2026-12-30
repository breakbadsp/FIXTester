# FIXTester OMS Negative, Garbage & Fuzz Testing Guide

> **Core QA Principle:** *Nothing FIXTester sends over the wire — no malformed byte, no truncated frame, no invalid tag value, no corrupted repeating group, no state-machine contradiction, and no randomized fuzz storm — should crash, deadlock, corrupt, or permanently break the OMS.*

This document provides the complete research, test taxonomy, per-message / per-tag hostile value matrix, seeded random fuzzing design, and survival-oracle methodology implemented in FIXTester's **OMS Negative & Fuzz Suite** (`FIX Conformance → OMS negative & fuzz`).

---

## 1. All Testing Categories From the FIXTester Side

FIXTester can test an OMS from **both sides** of the wire:
- **Client side (Initiator profile → OMS inbound port):** Tests how the OMS handles hostile client traffic (`D`, `G`, `F`, `H`, `AB`, `AC`, `E`, `q`, plus admin/wire faults).
- **Venue side (Acceptor profile ← OMS outbound session):** Tests how the OMS handles hostile exchange/broker traffic (`8` ExecutionReport, `9` OrderCancelReject, plus admin/wire faults).

Across both sides, FIXTester organizes testing into **seven distinct categories**, plus an automated **Liveness & Survival Oracle**:

| # | Category | Protocol Layer | Disruptive? | Primary Bug Classes Targeted |
|---|----------|----------------|-------------|------------------------------|
| 1 | **Wire & Framing Garbage** (`wire_framing`) | TCP / L4–L5 Frame Parser | Yes (may drop TCP) | Buffer overflows, infinite framing loops, integer overflow in `BodyLength (9)`, NUL/non-UTF-8 crashes, partial-read state corruption, oversized-message OOM |
| 2 | **Session, Header & Trailer Abuse** (`session_header`) | FIX Session Layer | Yes (may Logout/drop) | Missing/unknown `35`, CompID spoofing, negative/overflow `34`, bad `SendingTime (52)` parsers, duplicate header tags, backwards `SequenceReset`, bad `ResendRequest` ranges |
| 3 | **Per-Tag Type, Boundary & Injection** (`field_types`) | Field Decoder & Business Parsers | No (usually rejected) | `NaN`/`Inf`/negative/overflow decimal & integer parsing, impossible calendar dates, out-of-range enums, SQLi/XSS/format-string/log-injection/4KB strings |
| 4 | **Missing Required, Duplicate & Unknown Tags** (`required_duplicate`) | Schema & Dictionary Validation | No | Null-pointer dereference on absent required fields, last-write-wins vs first-write-wins ambiguity on duplicate `55`/`54`/`38`/`44`, unknown tag crashes, cross-message tag leakage |
| 5 | **Repeating Group & Structural Corruption** (`repeating_groups`) | Nested Group Parser | Partially | `NoPartyIDs (453)=999999` OOM pre-allocation, count-vs-entry mismatch, missing delimiter tag (`448`, `600`, `11`), out-of-order group tags, nested group (`802`) stack corruption |
| 6 | **Cross-Tag Semantic & State-Machine Chaos** (`semantic_state`) | OMS Core & Order Book | No | Limit without price, `MinQty > OrderQty`, GTD without expiry, duplicate `ClOrdID`, replace/cancel of unknown orders, illegal Side/Symbol replace, `CumQty + LeavesQty != OrderQty`, overfills, conflicting `150`/`39` |
| 7 | **Seeded Random Fuzzing Engine** (`random_fuzz`) | Full Stack (Combinatorial) | Configurable | Unexpected multi-tag interactions, unanticipated tag combinations, chaotic wire+value mutations reproducible via 64-bit seed |

---

## 2. Per-Message & Per-Tag Hostile Value Matrix

### 2.1 Hostile Value Banks by FIX Data Type

Every FIX field maps to a typed value bank of hostile inputs designed to trip C++, Java, C#, Python, Go, and Rust parsers:

- **Quantity (`Qty`: `38`, `32`, `14`, `151`, `110`, `111`, `152`, `623`):**
  - Zero & negatives: `"0"`, `"-1"`, `"-100"`, `"-999999999"`
  - Fractional / precision edge: `"0.0000000001"`, `"100.5"`, `"0.0"`, `"-0.0"`
  - Overflow & scientific: `"2147483648"`, `"9223372036854775808"`, `"99999999999999999999999"`, `"1e18"`, `"1e308"`
  - Non-numeric / float traps: `"NaN"`, `"Infinity"`, `"-Infinity"`, `"ABC"`, `""`, `"+100"`, `"100.1.2"`, `" 100 "`
- **Price (`Price`: `44`, `99`, `31`, `6`, `211`, `664`):**
  - Zero & negatives: `"0"`, `"-0.01"`, `"-999999.99"`
  - Extreme precision / scale: `"0.000000000001"`, `"999999999999.999999"`, `"1e-12"`, `"1e308"`
  - Non-numeric / currency traps: `"NaN"`, `"Inf"`, `"FREE"`, `"$100.00"`, `"10..5"`, `""`, `"100,50"`
- **Integer / SeqNum / Group Count (`Int`: `34`, `7`, `16`, `36`, `45`, `108`, `453`, `555`, `73`, `454`, `78`, `802`):**
  - `"0"`, `"-1"`, `"-2147483649"`, `"2147483648"`, `"999999"`, `"99999999999999999999"`, `"1.5"`, `"ABC"`, `""`
- **Enumerations (`Char`/`String` enum: `54`, `40`, `59`, `21`, `22`, `18`, `39`, `150`, `20`, `102`, `103`, `434`, `167`, `528`, `530`):**
  - Out-of-range single chars: `"Z"`, `"9"`, `"0"`, `"?"`, `" "`
  - Wrong case / multi-char / numeric overflow: `"a"`, `"f"`, `"99"`, `"-1"`, `"00"`, `"BUY"`, `"LIMIT"`, `""`
  - Version-mismatched enums: FIX 4.4 `ExecType=F` or `OrdType=P` sent on a FIX 4.2 session
- **Dates & Timestamps (`UTCTimestamp`/`LocalMktDate`: `52`, `60`, `126`, `432`, `64`, `75`, `200`, `541`):**
  - Impossible calendar dates: `"20260229-12:00:00.000"` (non-leap year), `"20261301-00:00:00.000"`, `"20260132-25:61:61.999"`, `"20260000"`, `"20260229"`
  - Temporal extremes: `"19700101-00:00:00.000"`, `"19000101-00:00:00.000"`, `"99991231-23:59:59.999"`, stale `-24h`, future `+24h`
  - Malformed format: `"2026-01-01T00:00:00Z"`, `"TODAY"`, `"0"`, `""`
- **Strings, Identifiers & Security Payloads (`String`: `11`, `41`, `37`, `17`, `19`, `55`, `48`, `1`, `58`, `109`, `448`, `112`):**
  - Length boundaries: `""`, `"   "` (whitespace), 256-byte string, 1024-byte string, 4096-byte string
  - Injection & parser traps: `"' OR 1=1;--"`, `"%s%s%n%x"`, `"<script>alert(1)</script>"`, `"{\"k\":\"v\"}"`, `"../../etc/passwd"`, `"A|B;C\\D\"E"`, `"A=B=C"`, `"LINE1\r\n8=FIX.4.4"`, `"SYM\x00TAIL"`, `"AAPL\u{1F680}"` (non-ASCII UTF-8)

### 2.2 Target Message Types & Specific Negative Cases

| MsgType | Name | Side | Required Tags Omitted | Key Semantic / Structural Faults |
|---------|------|------|-----------------------|----------------------------------|
| `D` | NewOrderSingle | Client | `11`, `55`, `54`, `38`, `40`, `60`, `21` (4.2) | Limit w/o `44`, Stop w/o `99`, GTD w/o `432`/`126` or past expiry, `110 > 38`, `111 > 38`, `48` w/o `22`, `38` + `152` conflict, duplicate `11`, duplicate conflicting `55`/`54`/`38`/`44`, corrupted `453` Parties group |
| `G` | OrderCancelReplaceRequest | Client | `11`, `41`, `55`, `54`, `38`, `40` | Unknown `41`, self-referencing `11 == 41`, Side flip (`54`), Symbol change (`55`), `38=0`/`-5`, Limit w/o `44` |
| `F` | OrderCancelRequest | Client | `11`, `41`, `55`, `54`, `38` | Unknown `41`, self-referencing `11 == 41`, invalid `54`, negative `38` |
| `H` | OrderStatusRequest | Client | `11`, `55`, `54` | Unknown `11`, invalid `54`, oversized `11` |
| `AB` | NewOrderMultileg | Client | `11`, `54`, `38`, `40`, `555` | `555=3` with 1 leg, `555=0`, `555=99999`, missing `600` LegSymbol delimiter, negative `623` LegRatioQty |
| `E` | NewOrderList | Client | `66`, `68`, `73` | `73=10` with 1 entry, `68` != `73`, missing `67` ListSeqNo |
| `q` | OrderMassCancelRequest | Client | `11`, `530`, `60` | Invalid `530=9`, missing `55` when `530=1` |
| `8` | ExecutionReport | Venue | `37`, `17`, `150`, `39`, `55`, `54`, `151`, `14`, `6` | `150`/`39` mismatch (`150=0` + `39=2`, `150=F` + `39=0`), `14 + 151 != 38`, overfill (`14 > 38`), negative `151`/`32`/`31`, unsolicited `RPLD`/`CXLD`/`TradeCancel` (`150=H`) for unknown order/exec, duplicate `17` |
| `9` | OrderCancelReject | Venue | `37`, `11`, `41`, `39`, `434` | Unknown `11`/`41`/`37`, invalid `434=9`, invalid `102=99`, conflicting `39=2` |
| `0`/`1`/`2`/`4`/`A` | Admin Messages | Both | `112` on `1`, `36` on `4`, `7`/`16` on `2` | Order tags inside Heartbeat, `7 > 16` ResendRequest, backwards `36`, duplicate `Logon` with `108=-5` |

---

## 3. Seeded Random Fuzzing Engine Architecture

To generate random FIX messages with random tags and random values that stay **100% reproducible** for bug reports and regression verification, FIXTester uses a deterministic **SplitMix64 PRNG** seeded by a 64-bit integer (`seed`).

Every generated random case `i` (from `0..random_count`) derives its sub-stream from `(seed, i)` so QA can replay **just case `#i`** directly without re-running cases `0..i-1`.

### Four Combinatorial Generation Strategies

1. **Template Mutation (`mutate`):** Starts with a valid message template for the selected side (`D`, `G`, `F`, `H`, `AB`, `E`, `q`, `8`, `9`) and applies 1–4 random mutations: replace a tag value with a hostile corpus value, delete a required tag, duplicate an existing tag with a conflicting value, swap field order, or inject a custom user-defined tag.
2. **Random Tag Soup (`tag_soup`):** Constructs a valid FIX framing envelope (`8`/`9`/`35`/`49`/`56`/`34`/`52`...`10`) with a valid or random `MsgType` and fills the body with 2–25 randomly drawn standard FIX tags (`1..1200`), custom user tags, and high custom tags (`5000..99999`) paired with random hostile values, random ASCII/UTF-8 strings, and deliberate duplicates.
3. **Repeating-Group Chaos (`group_chaos`):** Injects randomized repeating groups (`453` Parties, `555` Legs, `73` Orders, `454` SecurityAltID, `78` Allocs, `802` PartySubIDs) with mismatched counts (`0`, `-1`, `count+N`, `99999`), missing delimiters, shuffled group members, or orphan member tags.
4. **Wire & Byte Corruption (`wire_corrupt` — disruptive):** Takes a valid or mutated frame and corrupts it at the byte level: flips random bits/bytes, strips or doubles SOH (`0x01`), injects `NUL` (`0x00`) or invalid UTF-8 bytes, corrupts `BodyLength (9)` or `CheckSum (10)`, truncates mid-frame, or glues two frames together.

---

## 4. The Survival & Liveness Oracle ("Nothing Should Break the OMS")

Traditional conformance tests assert a strict single FIX reject reason. In negative/fuzz testing, an OMS has multiple **safe** ways to survive garbage (Session Reject `35=3`, Business Reject `35=j`, Order/Cancel Reject `35=8`/`35=9`, silent ignore of garbled bytes per FIX spec, or clean Logout/disconnect).

FIXTester's oracle judges **OMS survival**, not rigid reject-code pedantry:

1. **Per-case reaction capture:** Records every reply received within a short reaction window (or disconnect/garbled bytes).
2. **Automatic reconnect & session recovery:** If a wire/framing/session case drops the TCP connection, FIXTester reconnects (or waits for the OMS outbound session on Venue side) and completes a clean `Logon`.
3. **Liveness Health Probe (`TestRequest 35=1` → `Heartbeat 35=0`):** Runs after every disconnect, every `probe_every` cases (default `10`; set `1` to pinpoint an exact crasher!), and at the end of the suite. Proves the OMS parser/engine is neither crashed nor deadlocked.
4. **Optional Canary Valid Order (`canary_order`, Client side):** After the entire negative/fuzz storm finishes, sends one clean, valid `NewOrderSingle (35=D)` and verifies the OMS responds normally (not stuck, not out of sequence, not poisoned).

### Clear QA Verdicts

- **`Pass` (Survived):** OMS rejected cleanly, ignored garbled bytes, or disconnected cleanly **and** passed the liveness probe.
- **`Warning` (Accepted / Unvalidated):** OMS did not crash, **but** appeared to accept a blatantly invalid application message (e.g., `35=8 New` in response to negative `OrderQty=-100` or invalid `Side=Z`). Highlighted for QA as a validation gap!
- **`Fail` (OMS Broke):** OMS crashed / refused reconnect / timed out on `TestRequest` liveness probe / emitted garbled FIX bytes back / failed the final Canary valid order. The report pinpoints the **exact culprit case, category, seed, and escaped wire bytes**.
- **`Skipped`:** Case skipped due to side mismatch, disruptive toggle off, or early halt after OMS failure / operator Stop.

---

## 5. UI-First QA Workflow (No Code Changes Required)

Following `docs/DESIGN.md`, every aspect of negative & fuzz testing is controllable directly from both Desktop and Web UIs:
- **1-click presets** (`Quick Smoke`, `Full Negative Matrix`, `Aggressive Fuzz & Garbage`, `Custom`)
- **Per-category checkboxes** + **safe vs disruptive wire-corruption toggle**
- **Target MsgType selector**, **random case count**, **reproducible Seed**, and **single-case replay index**
- **Custom tags to fuzz** (e.g. `9001, 5002`) and **custom hostile values** (comma-separated) for proprietary OMS fields
- **Liveness probe cadence**, **pacing (ms)**, **Canary order toggle**, and **Stop** button
- **Copy wire bytes / export JSON report** directly from the results panel for instant bug filing
