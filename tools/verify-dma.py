"""Check DMA timing through a TCP proxy with fixed delays and optional ID changes."""

import argparse
from contextlib import ExitStack
import errno
import json
from pathlib import Path
import select
import shutil
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request

SOH = b"\x01"


def api(url, path, body=None):
    request = urllib.request.Request(url + path, data=None if body is None else json.dumps(body).encode(),
                                     headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=5) as response:
        return json.load(response)


def unused_address():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def change_ids(frame, forward, rewrite):
    fields = frame.split(SOH)[:-1]
    for index, field in enumerate(fields):
        tag, value = field.split(b"=", 1)
        if tag == b"11" and rewrite == "order":
            fields[index] = tag + b"=" + (b"OMS-" + value if forward else value.removeprefix(b"OMS-"))
        if tag == b"17" and not forward and rewrite == "exec":
            fields[index] = tag + b"=OMS-" + value
    body = SOH.join(fields[2:-1]) + SOH
    message = fields[0] + SOH + b"9=" + str(len(body)).encode() + SOH + body
    return message + b"10=" + f"{sum(message) % 256:03}".encode() + SOH


class Forwarder:
    def __init__(self, broker, rewrite, delays=(0.005, 0.007)):
        self.listener = socket.socket()
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(1)
        self.listener.settimeout(5)
        self.address = self.listener.getsockname()
        self.broker = broker
        self.rewrite = rewrite
        self.delays = delays
        self.stopping = threading.Event()
        self.streams = []
        self.errors = []
        self.thread = threading.Thread(target=self.serve, daemon=True)
        self.thread.start()

    def pump(self, source, target, forward):
        data = b""
        try:
            while not self.stopping.is_set():
                try:
                    chunk = source.recv(65536)
                except socket.timeout:
                    continue
                if not chunk:
                    try:
                        target.shutdown(socket.SHUT_WR)
                    except OSError as error:
                        if error.errno != errno.ENOTCONN:
                            raise
                    return
                data += chunk
                assert len(data) <= 1024 * 1024
                while True:
                    first = data.find(SOH)
                    second = data.find(SOH, first + 1) if first >= 0 else -1
                    if second < 0:
                        break
                    assert data[first + 1:second].startswith(b"9=")
                    size = second + 1 + int(data[first + 3:second]) + 7
                    if len(data) < size:
                        break
                    frame, data = data[:size], data[size:]
                    time.sleep(self.delays[0] if forward else self.delays[1])
                    target.sendall(change_ids(frame, forward, self.rewrite))
        except Exception as error:
            if not self.stopping.is_set():
                self.errors.append(error)

    def serve(self):
        try:
            client, _ = self.listener.accept()
            broker = socket.create_connection(self.broker, timeout=5)
            self.streams = [client, broker]
            for stream in self.streams:
                stream.settimeout(0.2)
                stream.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            reverse = threading.Thread(target=self.pump, args=(broker, client, False), daemon=True)
            reverse.start()
            self.pump(client, broker, True)
            reverse.join(timeout=5)
        except Exception as error:
            if not self.stopping.is_set():
                self.errors.append(error)

    def close(self):
        self.stopping.set()
        self.listener.close()
        for stream in self.streams:
            stream.close()
        self.thread.join(timeout=6)


def inspect_browser(url, screenshot):
    from playwright.sync_api import expect, sync_playwright

    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
        page = browser.new_page(viewport={"width": 1440, "height": 1000})
        errors = []
        page.on("pageerror", lambda error: errors.append(str(error)))
        page.goto(url)
        page.locator("#nav-load").click()
        expect(page.locator("#lt-dma")).not_to_be_checked()
        page.locator("#lt-dma").check()
        assert page.evaluate("readLoadConfig().dma") is True
        page.evaluate("applyLoadConfig({...readLoadConfig(), dma: false})")
        expect(page.locator("#lt-dma")).not_to_be_checked()
        page.evaluate("applyLoadConfig({...readLoadConfig(), dma: true})")
        expect(page.locator("#lt-dma")).to_be_checked()
        expect(page.get_by_text("DMA correlation: complete", exact=True)).to_be_visible()
        for label in ["DMA order forward", "DMA Ack return", "DMA fill return"]:
            expect(page.get_by_role("cell", name=label, exact=True)).to_be_visible()
        if screenshot:
            page.evaluate("""() => {
              const config = S.loadReports.find(r => r.dma).config;
              applyLoadConfig(config);
              S.selectedInitIds = new Set(config.initiator_profile_ids);
              S.selectedAccIds = new Set(config.acceptor_profile_ids);
              renderLoadSessionPickers();
            }""")
            page.screenshot(path=str(screenshot), full_page=True)
        assert not errors, errors
        browser.close()


def run_case(binary, destination, rewrite, browser, headless=False):
    destination.mkdir()
    with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
        log = stack.enter_context((destination / "app.log").open("w"))
        process = subprocess.Popen([binary, "--web", "--data-dir", directory, "--listen", "127.0.0.1:0"],
                                   stdout=subprocess.PIPE, stderr=log, text=True)
        stack.callback(stop, process)
        assert select.select([process.stdout], [], [], 10)[0], "No web startup output"
        url = process.stdout.readline().strip().split()[-1]
        broker_address = unused_address()
        proxy = Forwarder(broker_address, rewrite)
        stack.callback(proxy.close)
        ids = []
        for role, sender, target, address in [
            ("initiator", "DMA_CLIENT", "DMA_BROKER", proxy.address),
            ("acceptor", "DMA_BROKER", "DMA_CLIENT", broker_address),
        ]:
            ids.append(api(url, "/api/profiles", dict(id=None, name=role, version="FIX.4.4", sender=sender,
                       target=target, role=role, address=f"{address[0]}:{address[1]}", heartbeat=30))["id"])
        config = api(url, "/api/load/presets")[0]["config"]
        config.update(name=f"DMA proxy {rewrite}", dma=True, initiator_profile_ids=ids[:1], acceptor_profile_ids=ids[1:],
                      warmup_secs=0, drain_timeout_secs=2, sla={})
        config["schedule"] = dict(type="count_in_duration", count=20, duration_secs=2)
        config["orders"].update(replace_pct=0, cancel_pct=0)
        config["broker"].update(partial_fills=1, full_fill_remainder=True, auto_ack=True,
                                venue_delay_min_us=20000, venue_delay_max_us=20000)
        (destination / "config.json").write_text(json.dumps(config, indent=2) + "\n")
        if headless:
            stop(process)
            command = [binary, "--data-dir", directory, "--load-config", destination / "config.json",
                       "--load-report-out", destination / "report.json"]
            completed = subprocess.run(command, stdout=log, stderr=log, timeout=15, check=True)
            assert completed.returncode == 0
            process = subprocess.Popen([binary, "--web", "--data-dir", directory, "--listen", "127.0.0.1:0"],
                                       stdout=subprocess.PIPE, stderr=log, text=True)
            stack.callback(stop, process)
            assert select.select([process.stdout], [], [], 10)[0]
            url = process.stdout.readline().strip().split()[-1]
            report = api(url, "/api/load/reports")[0]
        else:
            api(url, "/api/load/start", config)
            deadline = time.monotonic() + 15
            while True:
                status = api(url, "/api/load/status")
                if not status["running"]:
                    break
                assert time.monotonic() < deadline, "DMA run timed out"
                time.sleep(0.03)
            report = status["latest_report"]
            assert report and not status["last_error"], status
        assert report["funnel"]["orders_sent"] == report["funnel"]["acked"] == report["funnel"]["full_fills"] == 20
        dma = report["dma"]
        error_keys = (
            "unmatched_order_sends",
            "unmatched_order_receives",
            "unmatched_response_sends",
            "unmatched_response_receives",
            "duplicate_events",
            "capacity_exceeded",
            "invalid_ids",
            "invalid_timestamps",
        )
        assert not any(dma["diagnostics"].get(k, 0) for k in error_keys), dma
        assert report["status"] == "Passed", report["status"]
        for name, count, floor in [("order_forward", 20, 5000), ("ack_return", 20, 7000), ("fill_return", 40, 7000)]:
            assert dma[name]["count"] == count and dma[name]["min_us"] >= floor, dma
        if rewrite == "none":
            assert dma["diagnostics"].get("translated_order_matches", 0) == 0, dma
            assert dma["diagnostics"].get("translated_response_matches", 0) == 0, dma
            if browser:
                inspect_browser(url, destination / "web-dma.png")
        elif rewrite == "order":
            assert dma["diagnostics"]["translated_order_matches"] == 20, dma
            assert any(w["code"] == "dma_id_translated" for w in report["warnings"])
        elif rewrite == "exec":
            assert dma["diagnostics"]["translated_response_matches"] == 60, dma
            assert any(w["code"] == "dma_id_translated" for w in report["warnings"])
        for format in ["json", "csv", "html"]:
            with urllib.request.urlopen(f"{url}/api/load/reports/{report['id']}/export?format={format}", timeout=5) as response:
                exported = response.read()
            (destination / f"report.{format}").write_bytes(exported)
            assert b"dma" in exported.lower()
        assert not proxy.errors, proxy.errors
        print("headless" if headless else rewrite, report["status"], json.dumps(dma), flush=True)


def run_ladder(binary, destination, browser, drain=False):
    """The proxy forwards one frame each 10 ms (under 100 frames/s), so a ladder of 25, 150 and 275 orders/s
    must pass step 1 and fail step 2 on the order-forward limit. With `drain`, each step waits for its
    queue to empty, and the run stops after step 2 because Stop at First Failing Step is on."""
    destination.mkdir()
    with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
        log = stack.enter_context((destination / "app.log").open("w"))
        process = subprocess.Popen([binary, "--web", "--data-dir", directory, "--listen", "127.0.0.1:0"],
                                   stdout=subprocess.PIPE, stderr=log, text=True)
        stack.callback(stop, process)
        assert select.select([process.stdout], [], [], 10)[0], "No web startup output"
        url = process.stdout.readline().strip().split()[-1]
        broker_address = unused_address()
        proxy = Forwarder(broker_address, "none", delays=(0.01, 0))
        stack.callback(proxy.close)
        ids = []
        for role, sender, target, address in [
            ("initiator", "DMA_CLIENT", "DMA_BROKER", proxy.address),
            ("acceptor", "DMA_BROKER", "DMA_CLIENT", broker_address),
        ]:
            ids.append(api(url, "/api/profiles", dict(id=None, name=role, version="FIX.4.4", sender=sender,
                       target=target, role=role, address=f"{address[0]}:{address[1]}", heartbeat=30))["id"])
        config = api(url, "/api/load/presets")[0]["config"]
        config.update(name="DMA capacity ladder", dma=True, initiator_profile_ids=ids[:1], acceptor_profile_ids=ids[1:],
                      warmup_secs=0, drain_timeout_secs=15, sla=dict(dma_forward_p99_us=50000))
        config["schedule"] = dict(type="step_ladder", start_rate=25, end_rate=275, step_rate=125, step_secs=2,
                                  drain_secs=10 if drain else 0, stop_at_first_fail=drain)
        config["injection"] = dict(type="open_loop")
        config["orders"].update(replace_pct=0, cancel_pct=0)
        config["broker"].update(partial_fills=0, full_fill_remainder=True, auto_ack=True,
                                venue_delay_min_us=0, venue_delay_max_us=0)
        live_page = None
        if browser and drain:
            from playwright.sync_api import expect, sync_playwright

            playwright = stack.enter_context(sync_playwright())
            chromium = playwright.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
            stack.callback(chromium.close)
            live_page = chromium.new_page(viewport={"width": 1440, "height": 1000})
            errors = []
            live_page.on("pageerror", lambda error: errors.append(str(error)))
            live_page.goto(url)
            live_page.locator("#nav-load").click()
            # The form sends the drain options, and Stop needs a drain.
            live_page.select_option("#lt-sched-type", "step_ladder")
            live_page.fill("#lt-step-drain", "10")
            live_page.check("#lt-step-stop")
            schedule = live_page.evaluate("readLoadConfig().schedule")
            assert (schedule["drain_secs"], schedule["stop_at_first_fail"]) == (10, True), schedule
            live_page.fill("#lt-step-drain", "0")
            expect(live_page.locator("#lt-step-stop")).to_be_disabled()
            expect(live_page.locator("#lt-step-stop")).not_to_be_checked()
            assert live_page.evaluate("readLoadConfig().schedule.stop_at_first_fail") is False
        api(url, "/api/load/start", config)
        deadline = time.monotonic() + 40
        live_rows = []
        while True:
            status = api(url, "/api/load/status")
            if not status["running"]:
                break
            if len(status["capacity_ladder"]) > len(live_rows):
                live_rows = status["capacity_ladder"]
                if live_page:
                    expect(live_page.locator("#lt-live-ladder")).to_contain_text("PASS")
                    live_page.screenshot(path=str(destination / "web-live-ladder.png"), full_page=True)
            assert time.monotonic() < deadline, "Ladder run timed out"
            time.sleep(0.1)
        report = status["latest_report"]
        assert report and not status["last_error"], status
        steps = report["capacity_ladder"]
        if drain:
            # Step 1 is judged live while step 2 runs. Step 2 fails, so step 3 never starts.
            assert live_rows and live_rows[0]["verdict"] == "pass", live_rows
            assert [s["target_rate"] for s in steps] == [25, 150], steps
            assert [s["verdict"] for s in steps] == ["pass", "fail"], steps
            assert all(s["drain"]["open_orders"] == 0 for s in steps), steps
            # The proxy holds about 100 of the 300 orders of step 2, so that step drains for about a second.
            assert steps[1]["drain"]["secs"] > 0.3, steps[1]
            assert abs(steps[1]["achieved_rate"] - 150) < 1, steps[1]
            if live_page:
                assert not errors, errors
                live_page.close()
        else:
            assert [s["target_rate"] for s in steps] == [25, 150, 275], steps
            assert [s["verdict"] for s in steps] == ["pass", "fail", "fail"], steps
        assert steps[0]["dma"]["forward_p99_us"] >= 10000, steps[0]
        assert any(f.startswith("DMA forward p99 ") for f in steps[1]["failures"]), steps[1]
        capacity = report["capacity"]
        assert capacity["max_rate_per_sec"] == 25 and capacity["limit_found"], capacity
        assert capacity["summary"].startswith("Max sustained rate: 25 ord/s (DMA forward p99 ≤ 50.00 ms). Step 2 (150 ord/s) failed: DMA forward p99 "), capacity
        exports = {}
        for format in ["json", "csv", "html"]:
            with urllib.request.urlopen(f"{url}/api/load/reports/{report['id']}/export?format={format}", timeout=5) as response:
                exports[format] = response.read().decode()
            (destination / f"report.{format}").write_text(exports[format])
        assert "<h2>Capacity Ladder</h2>" in exports["html"] and "Max sustained rate: 25 ord/s" in exports["html"]
        assert "\n# Capacity Ladder\n# Max sustained rate: 25 ord/s" in exports["csv"]
        if browser and not drain:
            from playwright.sync_api import expect, sync_playwright

            with sync_playwright() as playwright:
                chromium = playwright.chromium.launch(executable_path=shutil.which("chromium") or shutil.which("google-chrome"))
                page = chromium.new_page(viewport={"width": 1440, "height": 1000})
                errors = []
                page.on("pageerror", lambda error: errors.append(str(error)))
                page.goto(url)
                page.locator("#nav-load").click()
                expect(page.locator("#capacity-summary")).to_contain_text("Max sustained rate: 25 ord/s")
                expect(page.get_by_role("columnheader", name="Fwd p99", exact=True)).to_be_visible()
                page.screenshot(path=str(destination / "web-ladder.png"), full_page=True)
                assert not errors, errors
                chromium.close()
        assert not proxy.errors, proxy.errors
        print("ladder", capacity["summary"], flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--browser", action="store_true", help="Also check the web form and report using Playwright")
    options = parser.parse_args()
    options.out.mkdir(parents=True, exist_ok=False)
    binary = options.binary.resolve(strict=True)
    for rewrite in ["none", "order", "exec"]:
        run_case(binary, options.out / rewrite, rewrite, options.browser and rewrite == "none")
    run_case(binary, options.out / "headless", "none", False, headless=True)
    run_ladder(binary, options.out / "ladder", options.browser)
    run_ladder(binary, options.out / "ladder-drain", options.browser, drain=True)


if __name__ == "__main__":
    main()
