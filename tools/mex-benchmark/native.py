"""Record MEX's existing binary-protocol load generator as a separate reference."""

import argparse
from contextlib import ExitStack
import csv
import json
from pathlib import Path
import re
import socket
import subprocess
import time

from run import launch, port, proc_sample


def check_log(text, expected):
    sent, new, cancel, replace = map(int, re.search(
        r"sent (\d+) operations: NewOrder (\d+), Cancel (\d+), Replace (\d+)", text,
    ).groups())
    reports = dict((key, int(value)) for key, value in re.findall(
        r"(\w+) (\d+)", next(line for line in text.splitlines() if line.startswith("reports:")),
    ))
    if not (sent == expected == new + cancel + replace):
        raise ValueError('Check failed: sent == expected == new + cancel + replace')
    if not (reports["Ack"] == new and reports["Reject"] == reports["SystemBusy"] == 0):
        raise ValueError('Check failed: reports["Ack"] == new and reports["Reject"] == reports["SystemBusy"] == 0')
    if not (reports["CancelAck"] + reports["CancelReject"] == cancel):
        raise ValueError('Check failed: reports["CancelAck"] + reports["CancelReject"] == cancel')
    if not (reports["ReplaceAck"] + reports["ReplaceReject"] == replace):
        raise ValueError('Check failed: reports["ReplaceAck"] + reports["ReplaceReject"] == replace')


def summarize(directory):
    rows = []
    for path in sorted(directory.glob("*/loadgen.log")):
        command = json.loads((path.parent / "command.json").read_text())
        count = int(command[command.index("--orders") + 1])
        text = path.read_text()
        check_log(text, count)
        rate = float(re.search(r"([\d.]+) ops/s", text)[1])
        p50, p99, maximum = map(float, re.search(
            r"p50 ([\d.]+) us, p99 ([\d.]+) us, max ([\d.]+) us", text,
        ).groups())
        rows.append(dict(run=path.parent.name, operations=count, operations_per_second=rate,
                         p50_us=p50, p99_us=p99, max_us=maximum))
    if not (rows):
        raise ValueError("No native load generator logs")
    with (directory / "summary.csv").open("w") as output:
        writer = csv.DictWriter(output, fieldnames=list(rows[0]), lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)
    print(f"Reconciled {sum(row['operations'] for row in rows):,} native operations")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mex", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--orders", type=int, default=1_000_000)
    parser.add_argument("--repeat", type=int, default=5)
    args = parser.parse_args()
    mex = args.mex.resolve(strict=True)
    loadgen = mex.with_name("mex_loadgen")
    args.out.mkdir(parents=True, exist_ok=False)
    for repeat in range(1, args.repeat + 1):
        with ExitStack() as stack:
            directory = args.out / str(repeat)
            directory.mkdir()
            address = port()
            config = directory / "mex.cfg"
            config.write_text(
                "engine 3\nsymbol 1 0 100000 64 1 1000000\nsession bench bench\n"
                f"gateway address 127.0.0.1\ngateway port {address}\ngateway max_connections 8\n"
                "gateway inbound_queue_capacity 65536\ngateway outbound_queue_capacity 65536\n"
            )
            log = stack.enter_context((directory / "mex.log").open("w"))
            server = launch(stack, [mex, config], 2, stdout=log, stderr=log)
            deadline = time.monotonic() + 10
            while True:
                if server.poll() is not None:
                    raise RuntimeError((directory / "mex.log").read_text())
                try:
                    with socket.create_connection(("127.0.0.1", address), timeout=0.1):
                        break
                except OSError:
                    if time.monotonic() > deadline:
                        raise TimeoutError("MEX did not listen")
                    time.sleep(0.02)
            command = [loadgen, "--port", str(address), "--session", "bench", "--token", "bench",
                       "--symbols", "1", "--orders", str(args.orders), "--window", "4096", "--rate", "0"]
            (directory / "command.json").write_text(json.dumps(list(map(str, command)), indent=2) + "\n")
            output = stack.enter_context((directory / "loadgen.log").open("w"))
            client = launch(stack, command, 4, stdout=output, stderr=output)
            samples = []
            start = time.monotonic()
            while client.poll() is None:
                samples.append(dict(elapsed=time.monotonic() - start, mex=proc_sample(server), client=proc_sample(client)))
                if time.monotonic() - start > 120:
                    raise TimeoutError("Native load generator timed out")
                time.sleep(0.2)
            (directory / "cpu.json").write_text(json.dumps(samples, indent=2) + "\n")
            if client.returncode:
                raise RuntimeError((directory / "loadgen.log").read_text())
            check_log((directory / "loadgen.log").read_text(), args.orders)
            print(repeat, (directory / "loadgen.log").read_text(), flush=True)
    book = subprocess.run(["taskset", "-c", "4", str(mex.with_name("bench_book"))], capture_output=True, text=True, check=True)
    (args.out / "book.log").write_text(book.stdout + book.stderr)
    summarize(args.out)


if __name__ == "__main__":
    main()
