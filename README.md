# FIXTester

FIXTester is a fast, single-binary application for FIX testing on x86-64 Linux.
It uses FIX 4.2, 4.3, and 4.4 over plain TCP, keeps session state and message
history locally with bundled SQLite, and runs in **three modes from the same
binary**:

- **Native Desktop GUI (default):** Pure-Rust CPU software renderer (`egui` +
  `winit` + `softbuffer`) — zero OpenGL, EGL, Mesa, or GPU driver dependencies.
- **Embedded Web UI (`--web`):** Offline single-page workstation served locally
  or externally (`--listen 0.0.0.0:8080`) with live Server-Sent Events sync,
  automatic token authentication on non-loopback binds, and optional pure-Rust
  HTTPS (`--tls-cert` / `--tls-key` via `rustls`). Runs on stock bare-minimum
  Linux with **zero GUI or X11/Wayland libraries**.
- **Terminal UI (`--tui`):** Keyboard-driven `ratatui` workstation over pure SSH
  with live order blotter, timeline, decoded FIX inspector, and session controls.

See [docs/DESIGN.md](docs/DESIGN.md) for the UI-first extensibility and QA workflow design guidelines.

## Launch modes

```sh
# 1. Native CPU-rendered desktop GUI (zero OpenGL/Mesa)
./fixtester

# 2. Embedded Web UI on localhost (http://127.0.0.1:18444)
./fixtester --web
# Local access needs no token unless you set --token or FIXTESTER_WEB_TOKEN.

# 3. Embedded Web UI exposed externally (auto-generates access token)
./fixtester --web --listen 0.0.0.0:8080

# 4. External Web UI with explicit token & pure-Rust TLS (HTTPS)
./fixtester --web --listen 0.0.0.0:8443 --token my-qa-secret \
    --tls-cert /path/to/cert.pem --tls-key /path/to/key.pem

# 5. Native Terminal UI over SSH (zero X11/Wayland/OpenGL)
./fixtester --tui

# 6. Headless Load & Benchmark runner (CI/CD & automated QA)
./fixtester --load-config ./load-config.json --load-report-out ./report.html

# 7. Headless OMS regression suite, compared with an earlier run
./fixtester --suite-config ./suite.json --suite-baseline ./last.json --suite-report-out ./now.json
```

The headless runner exits 0 only when the run status is Passed or Completed
with Warnings. It exits 1 for an invalid configuration, a session error, or an
SLA limit that failed or had no samples, at run level or at a ladder step.

You can also compile a minimal headless binary (Web + TUI only, zero windowing
crates) with `cargo build --release --no-default-features --features web,tui`.

## Log

The log goes to stderr. The terminal UI draws on its terminal, so it writes to
`fixtester.log` in the data directory instead. The default level is `info`.

```sh
# Set the level at start, in each mode
./fixtester --web --log-level debug
# Change the level of the running FIXTester, in each mode. Sessions stay connected.
./fixtester --set-log-level info,session=trace
# Go back to the default
./fixtester --set-log-level info
```

Levels are `error`, `warn`, `info`, `debug`, `trace`, and `off`. A level alone
resets all areas to that level. With no base level, `--set-log-level AREA=LEVEL`
changes only the named area. Available areas are `app`, `session`, `load`,
`conformance`, `storage`, or `web`. If the running FIXTester uses `--data-dir`,
give the same one with `--set-log-level`. The change lasts until FIXTester stops.
There is no web control for the level: it needs a shell on the host, as the log does.

The log never shows message contents, so no Logon password or Text (58) is in it.
Use the timeline for these. `crates/desktop/src/logging.rs` has the rule for which
level to use.

## Load generation & OMS benchmarking

FIXTester includes a built-in **⚡ Load & Benchmark Studio** available in the
Desktop GUI, Embedded Web UI (`⚡ Load & Benchmark` tab), Terminal UI (`L`), and
headless CLI (`--load-config`). Every parameter is configurable before starting
a run:

- **Multi-session topology:** Select 1+ Initiator sessions (order generators)
  and/or 1+ Fast-Broker Acceptors (100k+ concurrent orders, Ack + configurable
  `0..N` partial fills + full fill + simulated venue delay in microseconds +
  Replace/Cancel/Reject rules).
- **Schedules & pacing:** Send `X` orders in `Y` seconds, sustained `TargetRate`
  (`ord/s`), `StepLadder` capacity hockey-stick curves, or uncapped `MaxBurst`,
  using industry-standard **Open-Loop pacing** (measuring both Service Latency
  and Open-Loop Corrected latency to prevent Coordinated Omission) or
  Closed-Loop max in-flight concurrency, plus configurable Warmup and Drain
  windows.
- **Configurable TCP batching & order lifecycle:** Tune `batch_size`,
  `flush_interval_us`, `TCP_NODELAY`, `Turbo` zero-SQLite hot path, symbol
  pools, side/qty/price mixes, Replace `%` & Cancel `%` triggers, plus a
  collapsible **Additional FIX Tags** (`Tag=Value;`) section.
- **Global groups:** Save symbols, customers, account, and additional tags
  once under a label. New tests start from the default group, and you can
  change the values for one test without changing the group.
- **Deep benchmark reports & warnings:** 3-sig-fig `HdrHistogram` quantiles
  (`min, mean, stddev, p50, p90, p95, p99, p99.9, p99.99, max`) across all
  lifecycle hops, automated anomaly warnings (pacing slips / Coordinated
  Omission, TCP backpressure, unacked orphans, sequence gaps, tail spikes,
  rejects), optional SLA Pass/Fail checks, Latency Distribution Histogram, Gil
  Tene `1/(1-p)` Tail Curve, 1-second Time-Series, Capacity Ladder chart,
  saved run history with Baseline Diff comparison, and standalone offline
  **HTML / JSON / CSV** report exports.

To find the highest rate that an OMS sustains within a latency budget, run
an open-loop **Capacity Step Ladder** with SLA limits set. The SLA limits
apply to each step, and the report shows a **Capacity Ladder** table with a
PASS, FAIL, or GENERATOR verdict for each step. It also shows
"Max sustained rate: N ord/s", which is the last step before the first
step that did not pass. GENERATOR marks a step where FIXTester could not
send at the target rate while the OMS drained TCP without backpressure.
That step does not measure the OMS. Set **Drain between Steps** to start
each step only after the OMS has replied to every order of the previous
step. A step that does not drain in that time fails. **Stop at First
Failing Step** ends the run at the limit. The live view adds a row as each
step ends. The **Find the OMS limit** section of the in-app guide gives the
full procedure.

For a DMA test through an OMS, enable **DMA timing**, select one Initiator
and one Fast-Broker Acceptor, and set Replace % and Cancel % to zero. The
Initiator connects to the OMS inbound endpoint. Configure the OMS outbound
connection to the Acceptor. The OMS must preserve `ClOrdID (11)` and
`ExecID (17)`. Reports add order-forward, Ack-return, and fill-return
latency. Return latency starts when the broker submits its reply, so it
excludes the broker delay. These measurements use one FIXTester process
and include its queues, network transit, and OMS handling. In headless
configuration, set `"dma": true`; old configurations keep DMA timing off.

Run `python3 tools/verify-dma.py target/release/fixtester --out /tmp/dma-check`
to check both directions through a proxy with fixed delays, then check
that changed order IDs and execution IDs fail correlation. The script also
runs a Step Ladder through a proxy that forwards fewer than 100 frames/s,
and checks each step verdict and the Max sustained rate. Add `--browser`
with Playwright and Chromium installed to check the web controls and
report. Use a new output directory. The guide in Load & Benchmark gives
the tracker bounds and the meaning of each correlation counter.

## Start a session

In the extracted Linux package, run `./start.sh` to launch FIXTester in
the background. The launcher prints the process ID and log path. Each
launch writes stdout and stderr to `logs/fixtester-<UTC timestamp>-<PID>.log`
beside the executable. Use `./fixtester --version` to check the version.
The version ends with the git commit of the build, for example
`FIXTester 0.23.0 (4b8ecbf)`. `-dirty` marks uncommitted changes, and the
commit is `unknown` for a build without git. Each UI shows the same text.
Run `./fixtester` to keep it in the foreground. To stop a packaged Linux
instance, run `./kill.sh PID` with the process ID from the launcher.
The script checks the executable and sends SIGTERM. After five seconds,
it forces the process to exit. This can interrupt a report or sequence update.

In Workstation or Load & Benchmark, select a stopped session under Sessions and
choose **Delete session**. This removes its history, sequence numbers,
and saved session settings. Saved reports remain available.

1. Run `fixtester`. Select **Add profile**.
2. Enter the local SenderCompID, the peer TargetCompID, the FIX version,
   and a numeric TCP address and port. Use brackets around IPv6 addresses.
3. Select **Initiator** to open a connection or **Acceptor** to listen.
   Give each running acceptor a different listen endpoint. A listener
   serves one connection at a time.
4. Save the profile, then select **Connect** or **Listen**. The session
   shows **Active** after Logon. The workspace shows the next TX and RX
   sequence numbers. It allows up to eight running sessions.

FIXTester manages Logon, Heartbeat, TestRequest, Logout, and resend
requests. It replies with gap fills and does not replay orders. Only the
[outage test](#lost-connections-and-restarts-with-open-orders) sends its own
messages again, because the OMS must get them after a disconnect.
A frame with a known boundary and a bad checksum stays in history.
Recovery can continue on the same connection. An unknown frame boundary
closes the connection. Session deadlines use elapsed time. FIX timestamps
use UTC.
If a connection closes, an acceptor resumes listening. For an initiator,
select **Connect** again. Select **Stop** to send Logout and stop the
connection or listener.

The FIX version and CompID pair identify a saved session. To use a
different identity, add a profile. Open **Session ▾** (or click the
**Next TX / Next RX** counter) for quick session and sequence management:

- **Set custom Outbound (TX) / Inbound (RX) sequence numbers** or select
  **Reset to 0** to reset locally to the start of a session (`next = 1`)
  without requiring `141=Y`.
- **Match Peer** (one-click on the session bar) or **Auto-match peer seq on
  connect** (persisted per profile) automatically matches inbound `34` on
  Logon and outbound `34` from `NextExpectedMsgSeqNum (789)` or peer Logout
  `Text (58)` messages when testing an OMS that restarts frequently.
- **Clean Start** (`Shift+F5`) stops the session if running, clears its
  timeline and blotter history, resets TX/RX to 0 (`next = 1`), and
  reconnects fresh.
- **Reconnect**, **Send TestRequest (`35=1`)**, **Send Heartbeat (`35=0`)**,
  **Force Disconnect** (drop TCP without waiting for Logout), and **Clear
  history** (keeps sequence numbers) are available in two clicks.

For a coordinated FIX sequence reset, stop the session, open **Session ▾ →
Reset sequences (141=Y)…**, and confirm **Reset to 1**. Arrange for the peer
to send or echo `141=Y` and `34=1` in the next Logon. The initiator reserves
its reset Logon before it tries to write it. If no valid reply arrives, the
profile shows that the reset is not confirmed, and **Connect** stays blocked:
the peer may or may not have reset. Ask the peer for its next numbers. Select
**Resolve reset…** and choose **Keep reserved numbers** if the peer applied
the reset, or **Reset to 1** to send a new reset Logon. A coordinated reset
keeps the old message history.

Use a test peer on a trusted network. The application does not require
a FIXSim process, a database server, or an Internet connection.

### Use the dictionary of a venue

Some venues use standard tags and message types for other purposes. Give such a
session its own dictionary: in **Add profile** or **Edit profile**, set
**Dictionary** to **QuickFIX XML** and select the file (desktop and TUI: enter
its path). In a [suite file](#run-it-from-the-command-line), add
`"dictionary": "/path/to/venue.xml"` to a session.

The file replaces the standard dictionary for that session. So it must be
complete: list each message, field, group and enum value that the venue uses,
not only the changes, and the session messages (Logon, Heartbeat and so on). FIXTester keeps a copy with the profile. Select the file
again after you change it.

- The timeline, the inspector, Raw FIX and the conformance checks use the names,
  types, groups and required fields of the file.
- If the file gives an order message, or a field or code of one, another meaning,
  the order forms, the blotter, automation, load tests, DMA history analysis and
  the OMS suite are off for the session. They would show or send wrong data. Use
  **Raw FIX** to send.
- FIXTester compares the names of the fields and the descriptions of the codes
  with the standard ones. If a code keeps its standard meaning, give it the
  description of the public QuickFIX files, for example `GOOD_TILL_CANCEL`, or no
  description. Another wording counts as another meaning.
- Raw FIX puts the header fields of the file first. It cannot send a repeating
  group in the header.
- The session layer stays standard: Logon, sequence numbers, resends, and the
  tags that they use. Logon carries no extra fields of the venue.
- The BeginString must be `FIX.4.2`, `FIX.4.3` or `FIX.4.4`, and equal to the FIX
  version of the profile. The file must be UTF-8, at most 4 MiB.
- A FIX log that you import for a conformance check is read with the standard
  dictionary.

## Automate acceptor responses

Select an acceptor profile and open **Automation off** (or use the inline
**Presets** bar in the workspace). Choose a rule for **New**, **Replace**,
and **Cancel**, or load a built-in / saved preset. Select **Enable
automation**, close the dialog, then select **Listen**. Saved rules and
presets persist in SQLite across restarts; for safety, **Stop** and app
startup always start disarmed (**Automation off**) until re-enabled.

| Rule | New | Replace | Cancel |
|---|---|---|---|
| Manual | Use the timeline actions. | Use the timeline actions. | Use the timeline actions. |
| Acknowledge | Accept the order. | Accept the new terms and keep earlier fills. | Cancel the remaining quantity. |
| Reject | Send an Execution Report with Rejected status. | Send an Order Cancel Reject. | Send an Order Cancel Reject. |
| Partial fill | Accept and fill part of the order. | Accept the replacement, then fill part of it. | Fill part of the active order, then cancel the remainder. |
| Full fill | Accept and fill the order. | Accept the replacement, then fill the remainder. | Fill the active order, then reject the cancel as too late. |

Enter an exact partial quantity that is smaller than the remaining
quantity. Prices and quantities support six decimal places. Leave the
fill price override blank to use the active limit price. A Market order
requires an override for a fill. Replace and Cancel use OrigClOrdID to
find the current order and check OrderID if the request includes it.
If an accepted replacement asks for less than CumQty, the report sets
OrderQty to CumQty and closes the order without an additional trade.

Automation handles single-order `D`, `G`, and `F` requests for Day and
GTC Limit or Market orders. Use the manual actions for order lists,
multileg orders, and other messages. If a rule cannot run, the timeline
shows **Automation skipped** with the reason. Examples include unknown
references, MinQty (110), unsupported terms, and partial quantities too
large to use.
An unseen request marked PossDup or PossResend also goes to manual handling.

An acceptor tracks up to 256 live automated orders and remembers up to
4,096 request IDs per TCP connection. The live order state clears on
disconnect, Stop, or a sequence reset that advances the peer's expected
number. A listener that stays active uses the same rules on reconnect.
A replace or cancel left to Manual removes its referenced chain from
automation. Sending a manual Execution Report clears all automated
chains for that connection. Use manual actions to finish a chain after
this occurs.

## Send and inspect orders

| Key | Action |
|---|---|
| F5 | Connect, listen, or stop the selected session. |
| Shift+F5 | Clean start (clear history, reset TX/RX to 0, reconnect). |
| Ctrl+N | Open New limit order. |
| Ctrl+R | Open Replace. |
| Ctrl+K | Open Cancel order. |
| Ctrl+T | Open the application tag editor. |
| Ctrl+F | Focus timeline search. |
| F1 | Open the help. The **Help** button in the top bar does the same. |
| Escape | Close the help or the current dialog. |

The desktop and the web both have **Dark**, **Light**, and **Meadow Jade** themes.

The Workstation has four panels: **Sessions**, **Orders**, **Timeline** and
**Inspector**. Drag the handle at the start of a panel header to put the
panel in the left, center or right column, or in the row across the bottom.
A highlight shows the place, and Escape cancels. Click the handle to make
the same moves from a menu. The center column always keeps one panel. In the
desktop app, that panel cannot be Orders, because you can hide Orders.

Drag the space between two panels to resize them, or focus it and use the
arrow keys. **Load & Benchmark** and **FIX Conformance** have the same dividers, but
their panels do not move. **Reset layout** puts the panels back and changes
nothing else. The desktop keeps layouts by name in the **Layout** menu
(**Save layout…**). The web keeps one layout in each browser, and stacks the
panels when the page is too narrow for three columns.

Desktop dialogs open as floating windows that do not block the workspace.

In **New order (`35=D`)**, select **Buy** or **Sell**, **Order type**
(`Limit`, `Market`, `Stop`, `Stop-Lim`), **Time in force** (`Auto`, `DAY`,
`IOC`, `GTC`, `FOK`, `GTD`), symbol, quantity, price(s), and an optional
customer ID. When a customer ID is entered, FIX 4.2 sends `109`
(`ClientID`), and FIX 4.3/4.4 send the `Parties` group (`453=1`,
`448=<Customer>`, `447=D`, `452=3`). Use **Customize fields** to show or
hide frequent optional FIX tags (`Account 1`, `MinQty 110`,
`SecurityType 167`, `Maturity 200`, `Currency 15`, `ExDestination 100`,
`HandlInst 21`, `Text 58`) and **Additional FIX tags** (`Tag=Value;`) for
infrequent overrides. A live FIX wire preview updates as you edit. Use
**Keep open** for rapid multi-order QA runs, and **Save template** (or the
**Templates** sidebar tab with JSON Export/Import) to reuse common test
orders. New recalls the most recent values per symbol automatically.

In the **Live Order Blotter** or **Incoming Orders Queue**, click an order
to show its messages and use the toolbar. Right-click an order to open
the same actions for that order. The sender checkboxes control only
**Cancel selected** and **Replace selected**.

Use **Columns** for orders and **Message columns** for the FIX timeline.
Drag a header to move the column. Drag its right edge to set a width.
Double-click the edge to fit the header and values on the current page.
**Fit all columns** restores automatic widths without changing the column order.

Press **Esc** to show all orders again. In the **Timeline**, turn off
**Heartbeat** to hide heartbeat messages or select **Errors only** to
review failures.

In the **Inspector**, switch between **Fields** (with an automatic reject diagnosis
banner, `Jump to Seq`, and collapsible repeating-group trees), **Diff**
(tag-by-tag diff against the referenced request or original order), and
**Raw** (`Pipe |` vs `SOH \x01` toggle with one-click copy).

Select a sent New or Replace to open **Use for replace** or **Use for
cancel**. The form copies that message's ClOrdID and order fields. Replace
carries valid standard instructions that the replacement supports. Expand
**Carried FIX fields** to inspect them. For a price change, edit the limit
price and send. Select the sent replacement before opening Cancel to use
its ClOrdID. OrigClOrdID is read-only when the form comes from a sent
order. Select **Enter original details manually** to clear the copied
fields and start a blank draft. Enter OrigClOrdID and the order fields.
FIXTester generates each new ClOrdID.

Select **Multileg order** on a FIX 4.3 or 4.4 session to send `35=AB`.
Enter the strategy symbol, quantity, and net limit price. Add 2 to 16
legs. Each leg has a symbol, maturity, side, and ratio. Select Future,
Call, or Put. Calls and puts also require a strike. Enter maturity as
`YYYYMM` or `YYYYMMDD`. FIX 4.4 also accepts `YYYYMMwN`. The sides of
the legs define the strategy direction. If your venue uses a specific
strategy CFI code, enter it in **Strategy CFI override**.

Select **Order list** on any supported FIX version to send `35=E`.
Enter 1 to 16 single Limit orders with no bidding process. FIXTester
assigns the list ID, the order IDs, and the group counts. Use the tag
editor when a venue requires fields outside these dialogs.

Open **Additional FIX tags** in any guided message to add optional
top-level fields. Use semicolons between the pairs, for example
`29=2;58=Test fill` on a report. A final semicolon is permitted.
FIXTester trims ASCII spaces around each tag and value. Other bytes
remain the same. The field only adds tags to the current draft. Edit
existing values in their form fields. FIXTester rejects duplicates,
protected tags, and tags that belong to repeating groups.

### Reply to received orders

On an active session, right-click a received order in the timeline or
select it and use **Execution actions** in the inspector. For a list,
select the child by ClOrdID before you choose an action. The form opens
with the selected fields. Review or edit them before you select **Send**.

- New orders (`D`, `AB`, and children of `E`) support pending new,
  acknowledgement, rejection, partial and full fills, cancel, status,
  expire, done for day, stopped, suspended, calculated, restatement,
  trade correction, and trade bust.
- Cancel (`F`) and replace (`G`, `AC`) requests offer pending, accepted,
  and rejected responses to that request. Rejection uses
  `OrderCancelReject` (`35=9`). Order status requests (`H`) offer a
  status report.
- To correct or bust a trade, select a sent fill or correction to copy
  its ExecID into ExecRefID. You can also enter ExecRefID from a received
  new order or list child. Enter the resulting order status and totals.
  For FIX 4.2, they determine the fill type in the response.

FIXTester proposes an editable OrderID from the new order's timeline
record. It proposes a different ID for each list child. On later
requests, FIXTester copies the supplied OrderID. If the request omits it,
enter the ID from the earlier report. If you changed the proposed
OrderID, reuse that value for later reports. FIXTester assigns ExecID
on Send. A status report uses ExecID `0`.

For multileg orders on FIX 4.3 and 4.4, the form builds a strategy report
and carries compatible leg fields in dictionary order. Expand
**Additional FIX fields** to inspect the leg fields. Enter cumulative
values and trade prices and quantities as the scenario requires. Use
the tag editor for individual leg executions, custom venue fields, or
manual changes to the carried leg group.

The tag editor accepts an application MsgType, such as `8` for an
Execution Report, and one `Tag=Value` per line. It accepts custom tags
and application MsgTypes. It handles the standard header, framing, and
checksum. Enter text fields in FIX wire order. Supply the fields that
your peer expects, including any group counts. Session messages,
standard header and trailer tags, and binary length/data fields are
reserved.

To try this on one machine, add two FIX 4.4 profiles with opposite
CompIDs. Use `127.0.0.1:9876` for both. Start the acceptor first.
Send New from the initiator. Select the acceptor and use its tag editor
with MsgType `8`. For an acknowledgement, paste these fields and replace
`REPLACE_WITH_CLORDID` with the received value of tag 11.

```text
37=TEST-ORDER-1
17=TEST-EXEC-1
11=REPLACE_WITH_CLORDID
150=0
39=0
55=WIDGET
54=1
151=40
14=0
6=0
```

Select the initiator to inspect the report. Send Replace and Cancel
from the sent rows as described above.

## FIX Conformance

Open the **FIX Conformance** tab on desktop or web to check counterparty
behaviour against the available FIX rules. Select **Analyze history** in
the Timeline to include the selected row and nearby messages, even when a
filter hides Heartbeats. History lacks connection IDs and write completion
times. FIXTester checks each saved row separately. Use **Observe live session**
on a running Workstation session to capture conversations and reply times.
Stopping observation leaves the connection running.

Use **Import recording** for FIXReagent JSONL with the original standard
dictionary. For a raw FIX stream or one pipe-delimited message per line,
select the FIX version. Raw logs lack direction and timing. Use their
diagnostics to inspect individual messages. Imports accept up to 20,000
events, 16 MiB of JSONL or 6 MiB of raw input. History and live capture
use a 6 MiB window. The frame limit is 16 KiB.

**Problems** groups the same error in the same message type into one card,
with every message that has it. Cards that say **Fix first** are framing or
session failures; later results can depend on them. Select a message to see
its fields with the bad field marked. **Private mode** hides order, account
and price values on screen. Credentials stay hidden until you select
**Show original bytes**. **Coverage** scores the peer.
Diagnostics include both directions. A timeout requires continuous observation
through the reply deadline. **Set comparison baseline** keeps scenario
verdicts for comparison with the next recording. Use the same dictionary
and deadline. **Replay offline** sends no messages.

Content from another FIX version is a failure, but the problem says where it
is valid: a FIX 4.4 tag, value or message type sent on FIX 4.2 names the higher
versions that define it. The check knows FIX 4.2, 4.3 and 4.4 only.

For agreed extensions, enter a comma-separated list such as `9001, 447=N` in
**Allowed tags and values** and select **Replay offline**. `9001` allows a
custom tag, also inside a repeating group. `447=N` allows one more value of a
standard field: PartyIDSource N (Legal Entity Identifier) is newer than FIX
4.4, so the strict check reports it. The list applies to both directions of the
current recording, and the fields remain visible. Clear the list and replay to restore
strict checks. Saved recordings retain the original bytes and dictionary.
Reapply the list after import or a new capture.

For a field agreed on a specific message, use **Treat as note** on a version
or placement finding. For example, `D:109` keeps ClientID on NewOrderSingle
visible as a note in both directions and on both legs. Other messages, value
checks and scenario verdicts are unchanged. Remove the entry and replay, or
choose **Replay without exceptions** to restore the original checks.

**Run test** opens a new plain TCP connection at sequence 1. Use a dedicated
test initiator and a peer that expects a fresh session without credentials.
Review the endpoint and templates in **Preview test**. Isolated scenarios
can send invalid frames and change peer sequences. The runner closes its
connection at the end. It does not reset the peer or update Workstation
sequence numbers. Coordinate a fresh peer session before repeating a test.
**All safe scenarios** and **All scenarios** run the list in one go, with a new
connection at sequence 1 for each scenario. Use them only with a peer that
resets its sequence numbers on each connection; any other peer refuses every
Logon after the first. The summary counts a scenario as completed only when it
passed or failed.

A new analysis replaces the current in-memory recording. Web clients on the
same host share it. **Save recording** includes original bytes, even in
Private mode. Protect the file as you would a FIX session log.

### Session faults

**Session faults** plays a counterparty that breaks the FIX session rules in
one way at a time, and checks how your engine reacts. The role of the selected
profile decides the side:

- An initiator profile connects to your acceptor as the client.
- An acceptor profile listens on its address and waits for your engine's
  outbound session, so it tests the client side of your engine as the venue.

The faults cover transport and framing, Logon, sequence and recovery, and bad
messages. The panel lists each one with its expected reaction, which follows
the FIX session-level test cases, not the behaviour of FIXTester's own engine.
Where FIX allows more than one reaction, the result says which one occurred.
**Run test** is separate: it starts each connection at sequence 1.

1. Save a dedicated test profile with the CompIDs and address that your engine
   expects. Keep it stopped in Workstation, with both sequence numbers at 1.
2. Use a short HeartBtInt. The silent-peer scenario waits for more than two
   heartbeat intervals. An initiator profile sets the interval itself. For an
   acceptor profile, your engine sets it in its Logon.
3. Set **First MsgSeqNum** to the number that your engine expects next, or reset
   its session. FIXTester continues the numbers from one scenario to the next,
   and accepts any number that your engine starts at.
4. For an acceptor profile, set **Wait for the peer** above the reconnect interval
   of your engine. Each scenario needs one or two new connections.
5. Select **Preview session faults**, check the target, then run.

Three scenarios are safe: a clean Logout, a split message and two joined
messages. All others are marked **Disruptive**, because the peer can drop the
session or change its sequence numbers. The suite sends no orders.

Each scenario first proves a clean session with a TestRequest. A peer that
does not get that far is **Inconclusive**, never Pass. A pass needs evidence
that the peer is still in step after the fault, or that it ended the session
where FIX allows that. A missing reaction at the deadline fails.

Constraints:

- Connections are plain TCP.
- The wrong and missing password scenarios need an initiator profile, FIX 4.3
  or 4.4, and the credentials that the peer accepts. FIXTester keeps them in memory
  only and hides them in the preview and the transcript. **Save recording** and
  **Show original bytes** include them.
- **Wrong repeating group count** uses News (35=B). It is inconclusive when the
  peer does not support that message.
- For an engine that resets its numbers on each Logon (141=Y), the two Logon
  scenarios with a wrong MsgSeqNum are inconclusive on the venue side.
- A stopped run closes the connection without a Logout.
- The suite does not test NextExpectedMsgSeqNum (789), 141=Y inside a live
  session, a second connection with the same CompIDs, or encryption and signatures.

### Negative & fuzz (OMS)

**Negative & fuzz (OMS)** sends garbage wire frames, malformed headers, hostile
per-tag values (negatives, `NaN`, overflows, impossible dates, 4 KB strings,
injections), missing/duplicate/unknown tags, repeating-group count mismatches
(including `453=999999` OOM bait), order/execution state-machine contradictions,
and a reproducible **64-bit seeded random fuzzer** (combining template mutation,
random tag soup, repeating-group chaos, and byte-level wire corruption).

- Works on both **Client** (Initiator → OMS inbound) and **Venue** (Acceptor ←
  OMS outbound) profiles.
- **UI-first controls:** choose a 1-click preset (`Quick smoke`, `Full negative
  matrix`, `Aggressive garbage & fuzz`, or `Custom`), toggle categories and
  mutation strategies, filter target `MsgType`s, inject custom OMS tags and
  custom hostile values, and replay any exact seed or single case index (`#1..N`)
  directly from Desktop or Web UI.
- **Survival oracle ("nothing should break the OMS"):** verifies OMS liveness
  via automatic reconnect recovery, periodic `TestRequest (35=1)` / `Heartbeat
  (35=0)` probes, and an optional final valid **Canary** order. Silently accepted
  invalid orders are surfaced as `Warning`; crashes, hangs, or garbled replies
  are pinpointed as `Fail` with copyable wire bytes and JSON report export.

See [docs/NEGATIVE_FUZZ_TESTING.md](docs/NEGATIVE_FUZZ_TESTING.md) for the full
taxonomy, per-message/per-tag matrix, and random generator architecture.

### OMS regression (DMA)

**OMS regression (DMA)** checks the order state machine of a DMA OMS from
both sides. FIXTester is the client on the OMS inbound leg and the venue on
its outbound leg. It runs 84 scenarios, one or two orders each: acknowledgement,
fills, venue and business rejects, order types (market, stop, stop limit),
TimeInForce (IOC, FOK, GTC, GTD), cancel and replace with their pending states
and rejects, fills while a cancel or replace is pending, unsolicited venue
changes, trade bust and correction, order status, mass cancel, and multileg
orders. In 35 of them FIXTester is a faulty client or a faulty venue. Mass cancel and multileg need FIX 4.3 or 4.4 on both legs and are
skipped otherwise.

The list covers each order state change once, not every combination of order
type, TimeInForce and event. It leaves out quotes, market data, allocations,
lists and crosses.

1. Save an initiator profile that connects to the OMS inbound port and an
   acceptor profile for the OMS outbound session.
2. Start both in Workstation. Start the venue without execution automation.
   The suite sends every venue reply.
3. Select both sessions and the **Global profile** shared with Load & Benchmark.
   The saved default is selected initially. **Use default** reloads it and
   discards unsaved profile edits. Check the preview before sending.
4. **Check setup** sends the previewed order with a fresh ID and timestamp,
   then closes it. If the OMS refuses it, inspect the refusal text. Choose
   **All scenarios** or a single scenario and click **Run OMS regression**.

A scenario passes when the OMS forwards each request to the venue with the
same terms and a linked ClOrdID/OrigClOrdID chain, and relays each venue
reply to the client exactly once with the same ExecType, OrdStatus,
quantities, AvgPx and last fill, the client's ClOrdID chain, and an
ExecRefID that names the client's ExecID. The two legs can use different FIX
versions. The suite compares meaning, for example FIX 4.4 `150=F` against
FIX 4.2 `150=1`/`2` with `20=0`. The run also fills **Problems**: failed
scenarios next to the dictionary and session checks of both legs.

#### Faulty client requests and faulty venue reports

In these two groups FIXTester sends a wrong message on purpose, and then goes on
with the order. The next correct step shows whether the order state survived.

- **Client faults** must get a refusal: a used ClOrdID, a missing or undefined
  value, a price or quantity off the tick or the lot, an instrument that the
  OMS must refuse, a cancel or replace of an unknown or closed order, one while
  another request is open, and a replace below CumQty. Any refusal message is
  right: an order reject (`35=8`), `35=9`, `35=j` or `35=3`. A PossResend
  order (`97=Y`) must go to the venue once.
- **Venue faults** must not change the order: a repeated ExecID, a late
  acknowledgement, a bust or correction of a fill that is unknown or already busted,
  and a report for an unknown order. A real trade that does not fit (an overfill, a fill
  after a cancel, reject or expiry, a fill with wrong totals) can go to the client
  with the right totals, or stay with the OMS. The latter is a note.

FIX often allows more than one reaction. The suite accepts each of them, and the
reason of a pass says which one happened.

An OMS can leave the tick, the lot and the state of an order to the venue. FIXTester
then rejects the request as the venue, and the client must get that reject. The
other faulty orders must stop at the OMS. **Who refuses a faulty request** in the
test profile changes this for a group or a scenario: `oms` means that nothing may
reach the venue, `venue` means that it may.

If a correct step fails before the fault, the scenario is inconclusive, because another
scenario judges that step. FIXTester closes the orders of a failed faulty scenario. The
faulty messages are not listed in **Problems**, but **Analyze DMA history** does not know
that they were sent on purpose.

To keep these messages away from a shared test system, set **Reason to skip** for
the two groups. The restricted and the unknown instrument scenarios run only if the
profile names those instruments. PossDup (`43=Y`) needs an old sequence number, so
**Session faults** covers it.

#### Several orders at the same time

**Orders at the same time** (2 to 10) runs that many scenarios together on the
same two sessions, with the same symbol, side and price. It finds state that
leaks from one order to another: a report with the ClOrdID of another order, a
CumQty that counts two orders, or an ID that two orders share. The failure names
both orders.

- The seed fixes the order of FIXTester's messages on each leg. The result shows
  it. Enter it to run the same mix again.
- Each order of a round has its own quantity: the first keeps yours, and each
  other one adds 10 lots. The quantity pairs a venue order with its client order,
  so the profile cannot expect another OrderQty (38) on a new order.
- One scenario runs as that many copies. Mass cancel runs alone, because it applies
  to every order in the symbol. The faulty scenarios, and the cancel or
  replace of a filled order, also run alone: a faulty message can lack the field that
  names its order.
- The venue cancels each order that a script leaves open. If the OMS does not
  relay that cancel, the scenario still passes and has a note.
- An OMS that refuses similar orders in a short time makes a scenario inconclusive.

On the command line, add `"together": 4` and `"seed": 7` to `oms`. A baseline
from a run with one order at a time is valid: a scenario that is worse only in
the mix points at shared state.

#### Lost connections and restarts with open orders

**Outage test** replaces the scenarios. It opens eight orders: acknowledged,
partly filled, pending cancel, and orders with a request or a new order that
is still on its way. Then it drops the client leg, the venue leg or both, or
waits while the OMS restarts. The venue fills, cancels, rejects and acknowledges
while a leg is down. After the logon and the resend:

- Each venue report reaches the client once, in order, with the right state.
- A message that the OMS sends again has PossDupFlag (43=Y) and OrigSendingTime (122).
- Each open order still accepts a cancel or a replace, and the venue closes all
  of them.

| Outage test | What drops |
|---|---|
| Drop the client leg, the venue leg, both legs | FIXTester closes its connection for half a second. With both, each leg returns first once. |
| Drop each leg, then both | All four of these |
| I restart the OMS | FIXTester waits up to 5 minutes for you to stop it, and 5 minutes to start it. |
| The restart command | FIXTester runs the **Restart command** of the test profile |

- The restart command runs in `/bin/sh` (`cmd` on Windows) as your user, on the
  computer that runs FIXTester. It is blank by default. It can go on running as
  the OMS: FIXTester does not wait for its end or stop it. An exit code other than 0
  before the OMS is back makes the test inconclusive.
- A web server without an access token does not run the command or change it, so
  another program on the computer cannot use it. Start the web server with a token,
  or use the desktop or the command line.
- The OMS must log on again within **Reconnect** (60 s, up to 1 hour) and keep its sequence
  numbers. FIXTester refuses a Logon with `141=Y`, and the test is then
  inconclusive, because a reset hides what was lost. A Logon with a lower MsgSeqNum
  and no reset is a failure.
- After the reconnect, the client sends new requests when the OMS has sent nothing
  for half a second, or after 5 seconds. An OMS can refuse a request while it
  still catches up, so an earlier one would prove nothing.
- These reactions pass with a note: PossResend (97=Y) on a request or a report that was
  already sent, a status report with the right state, a status request to the
  venue, and the OMS's own pending report in place of the venue's. The scenarios
  above still want the venue's.
- Some systems cancel all orders of a client that disconnects. The test is then
  inconclusive, and the reason names it.
- A request that was on its way when the leg dropped can be refused with a note. A
  cancel that the OMS refuses after the reconnect is a failure.
- An OMS that drops a leg more than 5 times after it came back stops the test, and
  the result is inconclusive.
- A stopped test can leave its orders open in the OMS. The reason says so.

On the command line, add `"outage"` to `oms`: `"client"`, `"venue"`, `"both"`,
`"all"`, `"restart"` or `"restart_command"`, and `"reconnect_ms"` for a slower OMS. The
report has its own suite name, so a baseline comes from an earlier outage test.

#### Test profile

The suite starts with the first symbol and customer from the saved global
group, its account and additional FIX tags. It keeps the same identity across
a scenario. An explicit ClientID (109) overrides Customer. An explicit Parties
group (453) replaces generated parties. Supply the whole group in order,
for example `453=1;448=DESK;447=N;452=3`. The preview shows the setup order,
before any deliberate faults or changes for concurrent orders.

Edit or clear **Global tags** in OMS regression to correct the order for this
run. Clear **Allowed tags and values** to remove explicit exceptions without
changing the order. **Use default** discards unsaved edits. **Save profile**
updates the shared group, so use a new label to keep the original.

Open **Advanced settings** for profile editing, import and export, scenario
overrides, concurrent orders and outage tests. Saving under the same label
also updates the shared values in Load & Benchmark.

**Settings for** chooses the level: every scenario, one group of scenarios, or
one scenario. A blank field shows the value of the level above. Tag lists add
up, and the last entry for a tag wins.

| Field | Entry |
|---|---|
| Instruments, multileg legs | `AAPL`, or tags such as `55=AAPL;167=OPT;200=202612;201=1;202=150` |
| Client and venue tags | `100=XNAS;D,G:9001=DESK`. `D,G:` limits a tag to those message types. `9001=` removes the tag of a higher level. |
| Order types, TimeInForce | The codes that the OMS supports. Scenarios that need another code are skipped. |
| Restricted and unknown instrument | One that the OMS must refuse, and one that it does not know. Blank skips the scenario. |
| Who refuses a faulty request | Blank as described above, the OMS, or the OMS or the venue |
| Person's deadline | Set it if a person answers cancels and replaces. A request that nobody answers is then inconclusive, not failed. |
| Restart command | Only the [outage test](#lost-connections-and-restarts-with-open-orders) uses it. |
| Expected at venue, at client | What the OMS does to a field: `1=ACC01`, `(same)`, `(present)`, `(dropped)` or `(any)`, for example `account=STREET;customer=(same);9001=(dropped)` |
| Allowed tags and values | More custom tags and values for the dictionary check |

A tag or an expected value without message types applies to each message whose
FIX version defines the field, and a custom tag to every message. A tag inside a
repeating group also needs the count tag, for example `78=1;79=ACC01;80=100`. To
expect a route only on new orders, write `D:100=XLON`. The suite
sets the order terms itself (for example TimeInForce and StopPx), so it refuses
those tags.

An OMS can lawfully map an account or drop a custom tag, and the suite cannot
know which is right. Without an expected value, these changes do not fail a
scenario. **Problems** lists them as notes:

- account, customer, trader, ExDestination and the added tags
- a lost reject text or CxlRejReason, and a changed TransactTime
- a new OrderID to the client after a replace
- a lost security identifier or exchange (for example 48, 22 and 207)
- an option field that the venue's FIX version writes in another field, when that
  field is missing too: the maturity day in 205 or 541, the security type in 167
  or CFICode (461), and call or put in 201 or CFICode (461)

An expected value turns such a note into a pass or a failure. If the OMS writes
an option field in another tag, name the tag that the venue receives, for example
`541=20261219`. Quantities,
prices, order type, TimeInForce, instrument and leg fields always fail when they
change, unless the profile expects it. So do missing leg fields and the fields that
name an option. The ID chain and the order state
(for example OrdStatus, CumQty and LeavesQty) are always checked. The profile
cannot switch them off.

**Analyze DMA history** gives the same relay check for orders that you trade by
hand. Trade through the OMS with both sessions in Workstation, then select it
in the Timeline or in this panel. It sends no messages. Saved history does not
say which venue order belongs to which client order, so FIXTester pairs them by
ID, then by order terms and arrival order. An OMS that rejects or answers a
request itself passes. Two orders with the same terms sent close together can
be paired the wrong way round when the OMS drops one of them. When a session
reaches the storage limit, both legs start at the same time. For 60 seconds after
that time, a venue request or client report without a partner is **Could not
check**, because its partner can be older.

Constraints:

- Use dedicated sessions. The suite treats every application message on
  them as part of the current scenario, so other traffic fails it.
- Extra pending reports (`39=A`, `6` or `E`) that the OMS sends on its own
  are notes. Any other extra message fails the scenario. A pending report
  that reaches the client before FIXTester sends the venue's pending reply
  cannot count as its relay. If the OMS's own ack arrives after that reply,
  the two copies look the same, so a missing relay of a pending report can
  go unseen in that case.
- When the OMS refuses a request itself, for example an order type that it does
  not support, the scenario is inconclusive and shows the refusal text. A valid
  service of the OMS's own is a note: New before an immediate fill, a status
  answer with the right state, an order reject in place of a business reject,
  or a status query to the venue.
- A program that answers cancels and replaces in the OMS must act within the
  reply deadline.
- Late messages about the order of an earlier scenario are ignored and counted
  in a note.
- Mass cancel opens one order and uses `530=1` for the chosen symbol, so it can
  cancel other open orders in that symbol. An OMS that cancels each order itself
  instead of forwarding the request is inconclusive.
- **Check setup** accepts any positive whole number of lots. Regression runs
  need multiples of 10 lots for partial fills and exact AvgPx calculations.
  Both require a price on the tick.
- Session sequence numbers stay with the Workstation sessions. A failed
  scenario of the other groups can leave its order open in the OMS.

#### Run it from the command line

`--suite-config` runs the same suite without a user interface, for example
once for each OMS build. Start the OMS first, because the client session
connects once. FIXTester waits until both sessions are active, runs the suite,
prints the result, writes the reports and logs out.

```json
{
  "client": {"version": "FIX.4.4", "sender": "CLIENT", "target": "OMS", "address": "127.0.0.1:9876"},
  "venue": {"version": "FIX.4.4", "sender": "VENUE", "target": "OMS", "address": "127.0.0.1:9877"},
  "restart_sequences": true,
  "connect_timeout_ms": 30000,
  "oms": {"symbol": "ACME", "side": "1", "qty": 100, "price": "10.25",
          "extra": "1=ACCOUNT;100=XNAS", "reply_ms": 5000}
}
```

- `client` and `venue` each hold a session or the name of a saved profile.
  `name` and `heartbeat` (30) are optional. FIXTester saves the session in the
  data directory, where it replaces the name, address, role and heartbeat of a
  profile with the same version and CompIDs. Use a separate `--data-dir` to
  leave your Workstation profiles alone and to run while Workstation is open.
- `oms` takes the settings of the form. Add `"only": "full_fill"` for one
  scenario. In place of the order settings, `"profile"` takes an exported test
  profile, or the label of one in the data directory. `"preflight": true` is
  **Check setup**.
- `restart_sequences` starts both sessions at 1, for an OMS that starts without
  saved sequence numbers. The default (`false`) continues from the last run.

```bash
# The first run makes the baseline.
./fixtester --data-dir ./suite-data --suite-config suite.json --suite-report-out build-41.json
# The next build is compared with it.
./fixtester --data-dir ./suite-data --suite-config suite.json --suite-baseline build-41.json \
    --suite-report-out build-42.json --suite-junit-out build-42.xml
```

| Exit code | Meaning |
| --- | --- |
| 0 | As expected. Each scenario passed, or none is worse than the baseline. |
| 1 | A scenario did not pass and the baseline does not explain it. |
| 2 | No verdict: a wrong option or file, no session, no scenario ran, or the run was cut short. This wins over a failure before the cut. |

A signal ends the run without a Logout or a report, with the shell's code for
that signal.

- Without a baseline, only a pass is expected. An inconclusive or skipped
  scenario also gives 1. On FIX 4.2, or with a test profile that skips scenarios or
  names no restricted or unknown instrument, the skipped ones need a baseline.
- With a baseline, a known result does not fail the run. From best to worst the
  order is pass, skipped, inconclusive, fail. A worse result, and a scenario that
  the baseline does not have and that does not pass, gives 1.
- `--suite-strict` still prints the comparison, but every scenario must pass.
- The comparison lists scenarios that are worse, newly fixed, changed otherwise,
  new, or only in the baseline. A known failure with a different reason or note
  counts as changed. IDs, times and dates in the text do not.
- A run that was cut short cannot be a baseline.
- In the JUnit file a known failure is a skipped test, so it has a failure or an
  error only when the exit code is not 0.

After exit code 2 from a run that did not start, the files of an earlier run stay
as they were. **The JSON report holds order data**: accounts, prices and each
message of a scenario. Only its owner can read it, and FIXTester masks credential
tags, but protect it as you would a FIX session log. The baseline comparison is
only for the command line. **Set comparison baseline** does not cover this suite.

## History and storage

The timeline searches the selected profile for tags, values, summaries,
or transfer status. Filter by direction or show application messages
only. Use **Raw** to display exact bytes with `\xNN` escapes. **Export…**
writes matching captured bytes from one database snapshot in timeline
order to a new file and keeps the SOH bytes. It includes any captured
fragment. A partial write exports only the prefix that TCP accepted.
An unconfirmed send keeps the planned frame for inspection. Retention
and size trimming skip frames while their write batch is active. After a
batch ends or the app restarts, its remaining unconfirmed rows can be
trimmed. If in-flight frames fill the quota, the next send fails before
it writes to TCP. TCP write success does not prove peer receipt. Export captures at most 256 MiB of
bytes in 1 MiB memory chunks. FIXTester releases the SQLite read
snapshot before it writes to the destination. One export runs at a
time. Its temporary output file is also at most 256 MiB.

Storage is in `$XDG_DATA_HOME/fixtester` or
`$HOME/.local/share/fixtester`. Use `--data-dir PATH` for a separate
database. One instance can use each database at a time. Symlinks share
the database lock. The database file must have a single hard link.

History is searchable for seven days. Maintenance removes expired rows
in batches and trims the oldest captured rows toward the 128 MiB soft
target. Before a session transition can commit, FIXTester trims older
rows as needed to stay at or below the 256 MiB hard cap. The charge per
row is the raw payload length, the byte lengths of MsgType, sequence
text, and summary, at least 16 bytes for status, and 128 bytes for the
six integer columns and a fixed metadata allowance. This charge is
independent of SQLite page allocation. On first open, FIXTester charges
existing rows and trims an over-limit database. If the legacy database
has no room for the quota schema, FIXTester removes oldest history in
small batches to free pages. Trimming keeps the profiles, sequence
checkpoints, and remembered order values.

SQLite limits the main database to 131,072 pages of 4096 bytes
(512 MiB). Deleted pages can be reused. Deletion does not shrink the
main file. The page limit includes all tables and indexes. It excludes
the WAL, the shared-memory index, and export files. SQLite attempts an
automatic checkpoint after 128 WAL pages and aims to leave at most
4 MiB of recycled WAL space. If the WAL reaches 16 MiB, FIXTester tries
a truncate checkpoint before the next write. It checks again under the
SQLite write lock. If a concurrent writer crosses the threshold,
FIXTester releases the lock and retries the checkpoint before it reports
a storage error. One bounded transaction can take the WAL past that
threshold. Export destination writes hold no database read snapshot.

The database supports 128 profiles and remembers up to 256 symbols per
profile. If SQLite cannot save a session transition, FIXTester stops
that session. The frame limit is 16 KiB and the decoder limit is 256
fields per message.

## Build and verify

Cargo needs read access to the pinned FIXReagent Git revision on the first
build. The executable runs without a separate FIXReagent installation.

The original protocol crates came from FIXSim commit
`ccf9fc1d997df840ea1f2fe9cc6066a7c6d61690`. SQLite, default fonts, FIX
dictionaries, and Web UI assets link statically; desktop GUI mode only
requires standard X11 or Wayland client libraries.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
tools/check-tla.sh verification/send-durability/SendDurability.tla
tools/check-tla.sh verification/session-recovery/SessionRecovery.tla
tools/fuzz-wire.sh
tools/native-smoke.sh alma /tmp/fixtester
tools/native-smoke.sh alma-asan
tools/native-smoke.sh host /tmp/fixtester
```

Make release packages only with `tools/package-release.sh [OUT_DIR]`. It
builds in AlmaLinux 8, runs the AlmaLinux smoke tests, and refuses a binary
that needs glibc newer than 2.28. A binary built on the host does not run on
AlmaLinux 8 or 9.

The model checks need Java 11 or later. See [`.kaizen-checks`](.kaizen-checks)
for check triggers and [`.claude/skills/verify-fix-session/SKILL.md`](.claude/skills/verify-fix-session/SKILL.md)
for model mappings and replay steps.

On WSL 2 / WSLg, FIXTester automatically selects X11 (XWayland) when `DISPLAY`
is available (unless overridden via `WINIT_UNIX_BACKEND=wayland`) to avoid
Weston's Pixman compositor crash on Wayland CSD resize. AlmaLinux 9 testing is
deferred to v2.
