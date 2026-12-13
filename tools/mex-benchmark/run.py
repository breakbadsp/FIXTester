"""Run FIXTester's headless load feature against a fresh local MEX and FIXSim adapter."""

import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import platform
import select
import socket
import subprocess
import tempfile
import time
import urllib.request


def api(url, path, body=None):
    request = urllib.request.Request(
        url + path,
        data=None if body is None else json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        return json.load(response)


def port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def launch(stack, command, cpu=None, **kwargs):
    if cpu is not None:
        command = ["taskset", "-c", str(cpu)] + list(map(str, command))
    process = subprocess.Popen(command, **kwargs)
    stack.callback(stop, process)
    return process


def line(process, timeout=10):
    if not select.select([process.stdout], [], [], timeout)[0]:
        raise RuntimeError("No startup output from process")
    result = process.stdout.readline().strip()
    if not result:
        raise RuntimeError(f"Process exited during startup: {process.poll()}")
    return result


def initialize(binary, directory, address):
    with ExitStack() as stack:
        process = launch(
            stack, [binary, "--data-dir", directory, "--web", "--listen", "127.0.0.1:0"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        url = line(process).split()[-1]
        presets = api(url, "/api/load/presets")
        profile = api(url, "/api/profiles", dict(
            id=None, name="MEX benchmark", version="FIX.4.4", sender="BENCH",
            target="MEX", role="initiator", address=address, heartbeat=30,
        ))
        config = next(p["config"] for p in presets if p["name"].startswith("Quick Smoke"))
        config["initiator_profile_ids"] = [profile["id"]]
        config["acceptor_profile_ids"] = []
        return config


def proc_sample(process):
    tasks = {}
    for path in Path(f"/proc/{process.pid}/task").glob("*/stat"):
        try:
            raw = path.read_text()
            name = raw[raw.index("(") + 1:raw.rindex(")")]
            values = raw[raw.rindex(")") + 2:].split()
            sched = (path.parent / "schedstat").read_text().split()
            tasks[path.parent.name] = dict(
                name=name, cpus=sorted(os.sched_getaffinity(int(path.parent.name))),
                user_ticks=int(values[11]), system_ticks=int(values[12]),
                wait_ns=int(sched[1]),
            )
        except (FileNotFoundError, ProcessLookupError):
            continue
    return tasks


def check(report, adapter, expected):
    funnel = report["funnel"]
    if not (funnel["orders_sent"] == expected):
        raise ValueError(funnel)
    if not (funnel["acked"] == expected):
        raise ValueError(funnel)
    if not (funnel["full_fills"] == expected):
        raise ValueError(funnel)
    if not (funnel["rejected"] == funnel["unacked_or_orphan"] == 0):
        raise ValueError(funnel)
    if not (adapter["requests"] == adapter["acks"] == adapter["fill_reports"] == expected):
        raise ValueError(adapter)
    if not (adapter["rejects"] == adapter["resting_orders"] == 0):
        raise ValueError(adapter)
    if not (adapter["mex_sequence"] == 1 + 2 * expected):
        raise ValueError(adapter)
    if not (all(s["seq_gaps"] == s["disconnects"] == 0 and s["error"] is None for s in report["sessions"])):
        raise ValueError(report["sessions"])
    if not (adapter.get("completed", True)):
        raise ValueError(adapter)
    if not (sum(point["tx_orders"] for point in report["time_series"]) == expected):
        raise ValueError('Check failed: sum(point["tx_orders"] for point in report["time_series"]) == expected')
    if not (0 < report["ack_service"]["count"] == report["ack_corrected"]["count"] == expected - funnel["warmup_orders"]):
        raise ValueError('Check failed: 0 < report["ack_service"]["count"] == report["ack_corrected"]["count"] <= expected')


def measure_inner(options, rate, repeat, seconds, count=0):
    name = f"{'burst' if count else rate}-{repeat}"
    destination = options.out / name
    destination.mkdir()
    mex_port, fix_port = port(), port()
    with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
        config_path = Path(directory) / "mex.cfg"
        mex_config = (
            f"engine {options.cpus[1]}\nsymbol 1 0 100000 64 1 1000000\n"
            f"session bench bench\ngateway address 127.0.0.1\ngateway port {mex_port}\n"
            "gateway max_connections 8\ngateway inbound_queue_capacity 65536\n"
            "gateway outbound_queue_capacity 65536\n"
        )
        config_path.write_text(mex_config)
        (destination / "mex.cfg").write_text(mex_config)
        config = initialize(options.fixtester, directory, f"127.0.0.1:{fix_port}")
        config.update(name=f"MEX {name}", warmup_secs=0 if count else min(1, seconds / 10), drain_timeout_secs=5)
        config["schedule"] = dict(type="max_burst", count=count) if count else dict(
            type="target_rate", rate_per_sec=rate, duration_secs=seconds,
        )
        config["injection"] = dict(type="open_loop")
        config["orders"].update(
            symbols="1", random_symbols=False, side="mixed", order_type="2",
            qty_min=1, qty_max=1, price_min=100, price_max=100, time_in_force="1",
            customer="", additional_tags="", replace_pct=0, cancel_pct=0,
        )
        config["batching"].update(batch_size=16, flush_interval_us=0, busy_poll=True)
        config["sla"] = dict(max_p99_ack_us=None, max_reject_pct=0, max_unacked=0, min_sustained_rate_pct=None)
        source = destination / "load-config.json"
        source.write_text(json.dumps(config, indent=2) + "\n")
        mex_log = stack.enter_context((destination / "mex.log").open("w"))
        mex = launch(stack, [options.mex, config_path], options.cpus[0], stdout=mex_log, stderr=mex_log)
        deadline = time.monotonic() + 10
        while True:
            if mex.poll() is not None:
                raise RuntimeError((destination / "mex.log").read_text())
            try:
                with socket.create_connection(("127.0.0.1", mex_port), timeout=0.1):
                    break
            except OSError:
                if time.monotonic() > deadline:
                    raise TimeoutError("MEX did not listen")
                time.sleep(0.02)
        adapter_log = stack.enter_context((destination / "adapter.stderr").open("w"))
        adapter = launch(
            stack, [options.adapter, f"127.0.0.1:{fix_port}", f"127.0.0.1:{mex_port}"],
            options.cpus[3], stdout=subprocess.PIPE, stderr=adapter_log, text=True,
        )
        if not (line(adapter).startswith("Listening ")):
            raise ValueError('Check failed: line(adapter).startswith("Listening ")')
        load_log = stack.enter_context((destination / "fixtester.log").open("w"))
        runner = launch(
            stack, [options.fixtester, "--data-dir", directory, "--load-config", source,
                    "--load-report-out", destination / "report.json"],
            options.cpus[2], stdout=load_log, stderr=load_log,
        )
        samples = []
        start = time.monotonic()
        deadline = start + seconds + 60
        while runner.poll() is None:
            samples.append(dict(
                elapsed=time.monotonic() - start, mex=proc_sample(mex),
                adapter=proc_sample(adapter), fixtester=proc_sample(runner),
            ))
            if time.monotonic() > deadline:
                raise TimeoutError("FIXTester benchmark timed out")
            time.sleep(0.2)
        output, _ = adapter.communicate(timeout=10)
        (destination / "adapter.stdout").write_text(output)
        (destination / "cpu.json").write_text(json.dumps(dict(ticks_per_second=os.sysconf("SC_CLK_TCK"), samples=samples), indent=2) + "\n")
        report = json.loads((destination / "report.json").read_text())
        adapter_result = json.loads(output.strip().splitlines()[-1]) if output.strip() else None
        expected = count or round(rate * seconds)
        (destination / "adapter.json").write_text(json.dumps(adapter_result, indent=2) + "\n")
        try:
            if not (runner.returncode == adapter.returncode == 0):
                raise ValueError(dict(fixtester_exit=runner.returncode, adapter_exit=adapter.returncode))
            check(report, adapter_result, expected)
        except (ValueError, AssertionError) as error:
            summary = dict(run=name, target=rate, seconds=seconds, expected=expected,
                           valid=False, error=str(error), fixtester_status=report["status"])
            (destination / "failure.json").write_text(json.dumps(summary, indent=2) + "\n")
            print(json.dumps(summary), flush=True)
            return summary
        summary = dict(
            run=name, target=rate, seconds=seconds, expected=expected, valid=True,
            sent=report["funnel"]["orders_sent"], acked=report["funnel"]["acked"],
            orders_per_sec=report["sustained_orders_per_sec"],
            service_p50_us=report["ack_service"]["p50_us"], service_p99_us=report["ack_service"]["p99_us"],
            corrected_p99_us=report["ack_corrected"]["p99_us"],
            corrected_max_us=report["ack_corrected"]["max_us"],
            pacing_slips=sum(s["pacing_slips"] for s in report["sessions"]),
            backpressure=sum(s["backpressure_events"] for s in report["sessions"]),
        )
        print(json.dumps(summary), flush=True)
        return summary


def measure(options, rate, repeat, seconds, count=0):
    try:
        return measure_inner(options, rate, repeat, seconds, count)
    except (OSError, ValueError, KeyError, TypeError, RuntimeError, subprocess.SubprocessError) as error:
        name = f"{'burst' if count else rate}-{repeat}"
        destination = options.out / name
        destination.mkdir(exist_ok=True)
        summary = dict(run=name, target=rate, seconds=seconds, expected=count or round(rate * seconds),
                       valid=False, error=f"{type(error).__name__}: {error}")
        (destination / "failure.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary), flush=True)
        return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixtester", required=True, type=Path)
    parser.add_argument("--mex", required=True, type=Path)
    parser.add_argument("--adapter", type=Path, default=Path(__file__).parent / "target/release/mex-benchmark-adapter")
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--rates", type=int, nargs="+", default=[500, 5000, 20000, 50000, 100000, 200000, 400000, 600000])
    parser.add_argument("--seconds", type=int, default=10)
    parser.add_argument("--repeat", type=int, default=5)
    parser.add_argument("--burst", type=int, default=0)
    parser.add_argument("--cpus", type=int, nargs=4, default=[2, 3, 4, 5], metavar=("GATEWAY", "ENGINE", "FIXTESTER", "ADAPTER"))
    options = parser.parse_args()
    if not (options.seconds > 0 and options.repeat > 0 and all(rate > 0 and rate * options.seconds % 2 == 0 for rate in options.rates)):
        raise ValueError('Check failed: options.seconds > 0 and options.repeat > 0 and all(rate > 0 and rate * options.seconds % 2 == 0 for rate in options.rates)')
    if not (options.burst >= 0 and options.burst % 2 == 0):
        raise ValueError('Check failed: options.burst >= 0 and options.burst % 2 == 0')
    if not (len(set(options.cpus)) == 4 and set(options.cpus) <= os.sched_getaffinity(0)):
        raise ValueError('Check failed: len(set(options.cpus)) == 4 and set(options.cpus) <= os.sched_getaffinity(0)')
    options.fixtester, options.mex, options.adapter = (p.resolve(strict=True) for p in (options.fixtester, options.mex, options.adapter))
    options.out.mkdir(parents=True, exist_ok=False)
    metadata = dict(
        timestamp_utc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        host=platform.platform(), cpus=options.cpus, arguments=vars(options).copy(),
        binaries={str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in (options.fixtester, options.mex, options.adapter)},
    )
    (options.out / "metadata.json").write_text(json.dumps(metadata, default=str, indent=2) + "\n")
    failed = False
    with (options.out / "runs.jsonl").open("w") as output:
        for rate in options.rates:
            for repeat in range(1, options.repeat + 1):
                summary = measure(options, rate, repeat, options.seconds)
                failed |= not summary["valid"]
                output.write(json.dumps(summary) + "\n")
                output.flush()
        if options.burst:
            for repeat in range(1, options.repeat + 1):
                summary = measure(options, 0, repeat, options.seconds, options.burst)
                failed |= not summary["valid"]
                output.write(json.dumps(summary) + "\n")
                output.flush()
    if failed:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
