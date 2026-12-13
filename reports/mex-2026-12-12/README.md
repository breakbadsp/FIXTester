# MEX benchmark through FIXTester — 2026-12-12

The complete FIX test path reached 50,000 orders/s for 60 seconds, with all
3 million orders acknowledged and filled. Corrected p99 latency was 74 µs.
Its p99.9 was 46.015 ms and its maximum was 90.879 ms. This is one successful
long test, not a production capacity guarantee.

The 200,000 orders/s long test disconnected after 35.291 seconds. MEX had
acknowledged 7,045,123 orders before that failure. Short tests alone would
have missed this limit. At 400,000 orders/s, two of eight attempts failed.
At 600,000 orders/s, two of five failed; the completed attempts delivered
about 416,000 orders/s and accumulated about 4.37 seconds of corrected p99
latency. The ceiling belongs to this complete test path. These tests do
not establish the isolated capacity of MEX.

## Setup

| Item | Value |
| --- | --- |
| FIXTester source | `0bb3ddc337d228f62c6d3c96d2ebbe367031f218` |
| MEX source | `f20af19b14c6383f0c3106c8347a9a8594570cd9` |
| FIXSim codec and session | `7048468e8ed07129023d8b61f9a616b9aa896e14`, pinned Git dependencies |
| CPU | Intel Core i5-9500, 6 physical cores, no SMT |
| OS | Linux `7.3.6-17-omarchy`, glibc 2.44 |
| Compilers | Rust 1.100.0; GCC 16.2.1; liburing 2.15 |
| Builds | Rust release; MEX Release with `-O3 -DNDEBUG -std=c++26 -fcontracts` |
| CPU assignment | MEX gateway 2; MEX engine 3; FIXTester worker 4; adapter 5 |
| Network | Local TCP loopback, `TCP_NODELAY`; MEX io_uring gateway |
| MEX configuration | One engine; symbol 1; 100,000 order slots; 64 price levels; 65,536-entry queues |
| FIX topology | One FIX 4.4 initiator; no FIXTester broker acceptor |
| Orders | Alternating buy/sell GTC limits; symbol 1; quantity 1; price 100 ticks |
| FIXTester settings | Open loop; batch size 16; flush interval 0; busy polling; Turbo capture |
| Timing | 10-second rate tests; first second excluded from latency; 5-second drain |

MEX has no FIX endpoint. FIXSim's requirements list its MEX gateway as
future work. The benchmark adapter therefore reuses FIXSim's existing FIX
codec and acceptor session library. It forwards each request to the real
MEX binary protocol and translates MEX responses to FIX. It does not run
a simulated matching engine. If a MEX trade arrives before its Ack, the
adapter waits for the actual Ack, then emits acceptance and trade reports
in order. All conversion, allocation, buffering, and waiting costs are
included in the FIX results.

Each attempt used a fresh MEX process and a separate FIXTester database.
The host was a shared desktop. Its governor was `powersave`; frequency,
interrupts, and background activity were not controlled. Builds and other
benchmark workloads did not run during the timed tests.

## Rate and burst results

The first six rates and the burst have five repeats each. The first
400,000 orders/s sweep stopped on its third attempt. After the harness
was changed to retain failed counters and continue, five further attempts
at 400,000 orders/s and five at 600,000 orders/s ran. All attempts are in
the table. The adapter change adds end-of-run reporting; its request and
response path is the same. Each suite records its binary hashes.

Latency and throughput columns use only fully reconciled attempts.
Reconciliation requires every planned order, Ack, and full fill, with no
rejects, sequence gaps, unexpected disconnects, or missing reports. Failed
attempts remain in the denominator. No latency SLA was supplied. A
reconciled attempt is not an SLA pass.

| Offered orders/s | Reconciled / attempts | Median orders/s (min–max) | Service p50 / p99 (µs) | Corrected p99 median (min–max, µs) | Corrected maximum (µs) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 500 | 5 / 5 | 500 (500–500) | 29 / 60 | 60 (59–10,335) | 78,335 |
| 5,000 | 5 / 5 | 4,999 (4,999–4,999) | 27 / 48 | 52 (42–11,847) | 67,967 |
| 20,000 | 5 / 5 | 19,997 (19,997–19,997) | 26 / 58 | 60 (46–61) | 3,587 |
| 50,000 | 5 / 5 | 49,992 (49,992–49,993) | 30 / 66 | 68 (67–7,027) | 66,047 |
| 100,000 | 5 / 5 | 99,986 (99,985–99,986) | 44 / 78 | 82 (81–329) | 26,559 |
| 200,000 | 5 / 5 | 199,973 (199,971–199,974) | 63 / 118 | 128 (119–170) | 12,111 |
| 400,000 | 6 / 8 | 399,937 (399,929–399,941) | 176.0 / 288.5 | 1,317.0 (841–2,046) | 6,823 |
| 600,000 | 3 / 5 | 416,370 (414,004–417,085) | 215 / 317 | 4,370,431 (4,345,855–4,452,351) | 4,493,311 |
| Burst | 5 / 5 | 414,146 (409,737–418,009) | 208 / 304 | 304 (295–314) | 407 |

The burst contains 100,000 orders, has no warmup, and lasts about 0.24
seconds. It measures short burst handling, not sustained capacity.
The rate denominator includes startup and drain. `ack_service` starts at
the actual FIXTester send time. `ack_corrected` starts at the scheduled
send time and includes generator delay. The table gives the median of
per-attempt percentiles, not a percentile of pooled samples.

The 600,000 orders/s completed attempts have service p99 around 317 µs,
but corrected p99 around 4.37 seconds. About 5,999,520 of 6 million sends
in a representative attempt missed their schedule. Service latency alone
would conceal this overload. `summary.csv` and `chart.html` contain the
repeat summaries. The chart marks failed attempts and shows the p99 range.

## Longer tests

| Offered rate | Planned duration | Result | Observed counts and latency |
| ---: | ---: | --- | --- |
| 50,000/s | 60 s | Fully reconciled | 3,000,000 sent/Acked/filled; 49,998.8 orders/s; service p50/p99 31/71 µs; corrected p99 74 µs, p99.9 46,015 µs, max 90,879 µs |
| 200,000/s | 60 s | Connection reset after 35.291 s | Adapter prepared 7,056,921 requests and received 7,045,123 Acks and fills; MEX logged 10,302 dropped reports |

The 50,000/s long test had 9,697 pacing slips, no TCP backpressure events,
no rejects, and no sequence gaps. Its full-fill p99 was 86 µs. Latency
histograms contain 2,950,000 samples after the one-second warmup. The long
latency tail prevents a claim that every order completed within 1 ms.

## Failure evidence and limits

| Attempt | Partial adapter requests / Acks | MEX dropped reports |
| --- | ---: | ---: |
| Initial 400,000/s repeat 3 | Not retained by the initial harness | 2,442 |
| Further 400,000/s repeat 2 | 3,079,078 / 3,076,274 | 49 |
| 600,000/s repeat 1 | 2,196,884 / 2,169,163 | 49,566 |
| 600,000/s repeat 5 | 3,671,034 / 3,657,617 | 19,622 |
| 200,000/s long test | 7,056,921 / 7,045,123 | 10,302 |

FIXTester reported a connection reset in these failures. The adapter reported
`BrokenPipe` in three attempts and `ConnectionReset` in two attempts.
MEX's [gateway](https://github.com/breakbadsp/modern_exchng_cpp/blob/f20af19b14c6383f0c3106c8347a9a8594570cd9/src/gateway.cpp#L490)
closes a client when a report cannot fit after a send-buffer space attempt.
It counts subsequent reports for a disconnected session as dropped. This
is consistent with the observed failures, but the log does not identify
the exact close path. A dropped report is not the same as a dropped order.
The first failed attempt has no retained CPU samples or adapter counters.
All subsequent failed attempts retain both.

FIXTester currently exports zero aggregate order counts when its load
worker returns a fatal socket error. Those zeros do not mean that no
traffic was sent. The failed report, error log, and independent adapter
counters must be read together. The harness checks both sides and never
counts these attempts as reconciled.

The four active worker threads use about one CPU each because they poll
continuously, even at low load. CPU use alone does not establish saturation.
In the representative completed 600,000/s attempt, the generator used
81.7% user / 12.9% system CPU, the adapter 72.8% / 18.7%, the gateway
81.8% / 13.2%, and the engine 99.7% / 0.0%. Run-queue wait rounded to 0.0%
for that attempt. MEX logged zero engine outbound queue stalls in every
attempt. The exact contribution of each component to the path's throughput
ceiling remains unmeasured. No isolated MEX maximum is claimed.

Coverage is limited to one session, one symbol, unit GTC limit orders,
and local TCP. FIX cancel/replace, larger orders, external network latency,
TLS, market data, replication, and persistent per-message capture were not
tested. No code change was made to MEX to remove the observed failures.

## Separate native reference

MEX's existing `mex_loadgen` ran five times with 16 million operations per
run, a 4,096-operation closed-loop window, and a fresh MEX process. Its
median was **6,190,851 operations/s**, with a range of 5,944,129–6,274,061.
Each run lasted 2.55–2.69 seconds. Median NewOrder-to-first-report p50/p99
was 302.2/425.0 µs; the largest observed latency was 5,085.3 µs.

Each run contained 6,401,067 NewOrder, 6,400,045 Cancel, and 3,198,888
Replace operations. All new orders were acknowledged, with zero NewOrder
or SystemBusy rejects. The expected workload outcomes included 1,579,026
CancelReject and 711,862 ReplaceReject reports. Ack and reject totals
reconcile with every operation. Five earlier 1-million-operation reference
runs are also retained. They are excluded from this longer reference's
summary. The book benchmark output is retained as a smoke check only.

This native reference uses a different mix, prices, quantities, pacing,
and window. Its operations/s cannot be compared directly with FIX
NewOrder/s or used to subtract an adapter cost. It does show why the
complete FIX path's observed ceiling must not be presented as MEX's
isolated capacity.

## Verification and reproduction

Workspace format, Clippy with warnings denied, and all workspace tests
passed. The adapter's format, Clippy, and two regression tests passed.
The trade-before-Ack test failed when fill deferral was removed and passed
after restoration. The evidence reducer rejected a fixture with one
missing acknowledgement. All native response counts were checked.

The load matrix reconciles 61,275,000 orders in 44 of 48 attempts. The
successful long test adds 3,000,000 orders. The five failed attempts across
the matrix and long tests remain in the evidence. The native reference
covers a separate 85,000,000 operations. These counts are not added to
FIX order throughput.

Use the [benchmark instructions](../../tools/mex-benchmark/README.md) to
build and run the same path. The raw archive contains configurations,
original JSON reports, MEX and FIXTester logs, adapter counters, thread CPU
samples, binary hashes, and native logs. It contains no workstation
database. Regenerate the load table and chart after extraction:

```sh
mkdir -p /tmp/mex-evidence
tar -xzf reports/mex-2026-12-12/evidence.tar.gz -C /tmp/mex-evidence
python -B tools/mex-benchmark/report.py /tmp/mex-evidence/evidence/load
python -B tools/mex-benchmark/report.py /tmp/mex-evidence/evidence/soak-50k
```
