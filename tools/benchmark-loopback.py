"""Compare release binaries using temporary FIX loopback pairs. A rate of 0 runs Max Burst."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import urllib.request


def pin_workers(process, pair, cpus):
    pending = {
        f"fix-load-{pair['initiator_id']}": cpus[0],
        f"fix-broker-{pair['acceptor_id']}": cpus[1],
    }
    deadline = time.monotonic() + 5
    while pending and time.monotonic() < deadline and process.poll() is None:
        for task in Path(f"/proc/{process.pid}/task").glob("*"):
            try:
                name = (task / "comm").read_text().strip()
                if name in pending:
                    os.sched_setaffinity(int(task.name), {pending[name]})
                    del pending[name]
            except (FileNotFoundError, ProcessLookupError):
                continue
        if pending:
            time.sleep(0.001)
    if pending:
        raise RuntimeError(f"Could not pin workers: {list(pending)}")


def measure(binary, rate, options):
    seconds = options.seconds
    with tempfile.TemporaryDirectory() as directory:
        cmd = [binary, "--data-dir", directory]
        server = subprocess.Popen(
            cmd + ["--listen", "127.0.0.1:0", "--no-auth"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
        )
        try:
            url = server.stdout.readline().strip().split()[-1]
            with urllib.request.urlopen(url + "/api/load/presets", timeout=5) as response:
                presets = json.load(response)
            req = urllib.request.Request(url + "/api/load/loopback", method="POST")
            with urllib.request.urlopen(req, timeout=5) as response:
                pair = json.load(response)
        finally:
            server.terminate()
            server.wait(timeout=5)
        preset = "Quick Smoke" if rate else "Max Burst Storm"
        config = next(p["config"] for p in presets if p["name"].startswith(preset))
        config["initiator_profile_ids"] = [pair["initiator_id"]]
        config["acceptor_profile_ids"] = [pair["acceptor_id"]]
        config["orders"].update(replace_pct=0, cancel_pct=0)
        config["sla"] = {key: None for key in config["sla"]}
        config["warmup_secs"] = min(1, seconds / 10) if rate else 0
        if rate:
            config["schedule"] = dict(type="target_rate", rate_per_sec=rate, duration_secs=seconds)
        else:
            config["schedule"] = dict(type="max_burst", count=100000)
        if options.inflight:
            config["injection"] = dict(type="closed_loop", max_inflight=options.inflight)
        if options.flush_us is not None:
            config["batching"]["flush_interval_us"] = options.flush_us
        if options.busy_poll is not None:
            config["batching"]["busy_poll"] = options.busy_poll
        source = Path(directory) / "input.json"
        report = Path(directory) / "report.json"
        source.write_text(json.dumps(config))
        with subprocess.Popen(
            cmd + ["--load-config", source, "--load-report-out", report],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        ) as process:
            try:
                if options.cpus:
                    pin_workers(process, pair, options.cpus)
                stdout, stderr = process.communicate(timeout=seconds + 30)
            finally:
                if process.poll() is None:
                    process.kill()
            if process.returncode:
                raise RuntimeError(stdout + stderr)
        data = json.loads(report.read_text())
        funnel = data["funnel"]
        expected = rate * seconds if rate else 100000
        assert funnel["orders_sent"] == funnel["acked"] == funnel["full_fills"] == expected, funnel
        assert not funnel["rejected"] and not funnel["unacked_or_orphan"], funnel
        assert sum(p["tx_orders"] for p in data["time_series"]) == expected
        service = data["ack_service"]
        assert 0 < service["count"] == data["ack_corrected"]["count"] <= expected
        assert all(not session.get("error") for session in data["sessions"]), data["sessions"]
        return (binary, rate or "burst", config["batching"]["flush_interval_us"],
                round(data["sustained_orders_per_sec"]), service["count"], service["p50_us"],
                service["p99_us"], data["ack_corrected"]["p99_us"],
                sum(s["pacing_slips"] for s in data["sessions"]))


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("binaries", nargs="+")
parser.add_argument("--rates", type=int, nargs="+", default=[500, 5000, 0])
parser.add_argument("--seconds", type=int, default=10)
parser.add_argument("--repeat", type=int, default=3)
parser.add_argument("--flush-us", type=int)
parser.add_argument("--inflight", type=int)
parser.add_argument("--busy-poll", action=argparse.BooleanOptionalAction)
parser.add_argument("--cpus", nargs=2, type=int, metavar=("INITIATOR", "BROKER"),
                    help="Linux CPU numbers for the two workers")
args = parser.parse_args()
print("binary target flush_us orders/s samples p50_us p99_us corrected_p99_us slips")
for rate in args.rates:
    for iteration in range(args.repeat):
        for binary in args.binaries[::1 if iteration % 2 == 0 else -1]:
            print(*measure(binary, rate, args), flush=True)
