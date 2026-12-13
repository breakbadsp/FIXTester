# MEX through FIXTester

This benchmark measures one FIX 4.4 session through a local FIX adapter and
the MEX binary gateway. The adapter uses FIXSim's codec and acceptor session
at the revision in `Cargo.toml`. FIXSim lists its MEX gateway as future work.

Use a clean MEX source tree at
`f20af19b14c6383f0c3106c8347a9a8594570cd9`. Build it with GCC 16 and
liburing, as its README requires:

```sh
cmake -S /path/to/mex -B /path/to/mex/build -G Ninja -DCMAKE_BUILD_TYPE=Release
cmake --build /path/to/mex/build --target mex_exchange mex_loadgen bench_book -j 3
cargo build --release --locked -p fixtester-desktop --no-default-features --features web
cargo build --release --locked --manifest-path tools/mex-benchmark/Cargo.toml
python -B tools/mex-benchmark/run.py \
  --fixtester target/release/fixtester \
  --mex /path/to/mex/build/mex_exchange \
  --out /tmp/mex-fixtester-results --burst 100000
```

The default CPU assignment needs four distinct available CPUs: gateway 2,
engine 3, FIXTester 4, and adapter 5. Use `--cpus` to change them. Each
measurement starts a fresh exchange and a separate FIXTester database.
It does not use the running workstation or its saved sessions. The MEX
configuration, FIXTester configuration, binary hashes, reports, logs, and
thread CPU samples stay in the output directory. Use a new directory for
each suite. Failed reconciliations retain their files and counters. The
suite continues, then exits with status 1 if any attempt failed.

The workload uses alternating buy and sell GTC limit orders on symbol 1.
Each order has one unit at 100 ticks. Each pair matches. These constraints
avoid book growth and let the check require one Ack and one full fill per
order. The adapter stops on an unsupported order, a binary sequence gap,
or a buffer limit. It is a benchmark tool for loopback, with the test
session `bench` and test token `bench`. It has no recovery or replay.

MEX can send the taker fill before its Ack. The adapter waits for that
real Ack, sends the FIX acceptance with the pre-fill quantity, then sends
the held fill. It never acknowledges an order before MEX does. This wait
and all conversion costs are part of the FIXTester latency.

`ack_service` starts at FIXTester's actual send time. `ack_corrected`
starts at the scheduled send time and includes generator delay. Both
exclude warmup orders. The report's sustained rate includes startup and
drain. The adapter RTT starts when the adapter prepares an order. It
includes its own send queue and receive processing, so it cannot isolate
MEX execution time. Busy-poll CPU use alone does not show saturation.

Run these checks after an adapter change:

```sh
cargo fmt --manifest-path tools/mex-benchmark/Cargo.toml --check
cargo clippy --locked --all-targets --manifest-path tools/mex-benchmark/Cargo.toml -- -D warnings
cargo test --locked --manifest-path tools/mex-benchmark/Cargo.toml
(cd tools/mex-benchmark && python -B -m unittest test_evidence)
python -B tools/mex-benchmark/run.py \
  --fixtester target/release/fixtester --mex /path/to/mex/build/mex_exchange \
  --out /tmp/mex-smoke --rates 100 --seconds 2 --repeat 1
```

Run `python -B tools/mex-benchmark/report.py /tmp/mex-fixtester-results` to
reconcile the saved evidence and regenerate the tables and chart. Failed
attempts stay in the attempt counts. Latency statistics use only fully
reconciled attempts. Use `native.py --mex /path/to/mex/build/mex_exchange
--out /tmp/mex-native` for the separate binary-protocol reference.

Keep the native MEX load generator results separate. It uses a different
order mix and measures operations per second. Its throughput cannot be
subtracted from FIX orders per second to calculate adapter cost.
