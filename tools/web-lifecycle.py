"""Run with Python, Playwright and Chrome or Chromium on Linux."""
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

from playwright.sync_api import expect, sync_playwright

binary = Path(sys.argv[1]).resolve()
url = "http://127.0.0.1:18444"
env = os.environ.copy()
env.pop("FIXTESTER_WEB_TOKEN", None)
version = subprocess.check_output([binary, "--version"], text=True).strip()
assert version.startswith("FIXTester ")
for alias in ["-V", "version"]:
    assert subprocess.check_output([binary, alias], text=True).strip() == version


def check_workstation(page):
    page.set_default_timeout(8000)
    page.goto(url)
    expect(page.locator(".brand")).to_contain_text(version)
    expect(page.locator("#conn-label")).to_have_text("Live SSE")
    expect(page.locator("#auth-modal")).to_be_hidden()
    page.locator("#nav-load").click()
    expect(page.locator("#lt-flush-us")).to_have_value("0")
    expect(page.locator("#lt-busy-poll")).to_be_checked()
    presets = page.locator("#lt-preset-sel")
    throughput = presets.locator("option").filter(has_text="Throughput")
    presets.select_option(value=throughput.get_attribute("value"))
    page.locator("#lt-preset-load").click()
    expect(page.locator("#lt-inj-mode")).to_have_value("closed_loop")
    expect(page.locator("#lt-max-inflight")).to_have_value("128")
    smoke = presets.locator("option").filter(has_text="Quick Smoke")
    presets.select_option(value=smoke.get_attribute("value"))
    page.locator("#lt-preset-load").click()
    expect(page.locator("#lt-inj-mode")).to_have_value("open_loop")
    expect(page.locator("#lt-flush-us")).to_have_value("0")
    page.locator("#lt-loopback").click()
    start = page.locator("#lt-start")
    expect(start).to_be_enabled()
    broker = page.locator("#lt-acc-list")
    broker_id = broker.locator("input").get_attribute("data-lt-prof")
    endpoint = f"{url}/api/profiles/{broker_id}"

    page.locator("#nav-workstation").click()
    page.locator("#profile-list .profile-card").filter(has_text="Loopback Broker").click()
    page.get_by_role("button", name="Listen", exact=True).click()
    expect(page.locator("#session-bar")).to_contain_text("Listening")
    assert page.request.delete(endpoint).status == 400
    page.locator("#nav-load").click()
    expect(start).to_be_disabled()
    expect(page.locator("#lt-session-hint")).to_contain_text("Loopback Broker")
    broker.get_by_text("Stop in Workstation").click()
    expect(start).to_be_enabled()

    page.locator("#lt-duration").fill("60")
    start.click()
    abort = page.locator("#lt-abort")
    expect(abort).to_be_visible()
    expect(broker.get_by_text("Delete session")).to_be_disabled()
    assert page.request.delete(endpoint).status == 400
    abort.click()
    expect(start).to_be_visible()
    expect(start).to_be_enabled()

    page.locator("#lt-name").fill("CI ladder")
    page.locator("#lt-sched-type").select_option("step_ladder")
    for field, value in [("warmup", 0), ("step-start", 20), ("step-end", 40),
                         ("step-inc", 20), ("step-secs", 1.5)]:
        page.locator("#lt-" + field).fill(str(value))
    start.click()
    expect(abort).to_be_visible()
    charts = page.locator("#lt-report-body .chart-box svg")
    expect(charts).to_have_count(4, timeout=15000)
    for chart, units in zip(charts.all(), [["Samples"], ["µs"], ["ord/s", "µs"], ["µs"]]):
        for unit in units:
            axis = chart.locator("g").filter(has_text=unit)
            # Vertical SVG lines have zero width even when their stroke is visible.
            assert axis.locator("path").first.evaluate(
                "line => line.getBBox().height > 0 && getComputedStyle(line).stroke !== 'none'"
            )
            expect(axis.get_by_text(unit, exact=True)).to_be_visible()
            expect(axis.get_by_text("0", exact=True)).to_be_visible()
            assert len(axis.locator("text").all_text_contents()) >= 3

    page.once("dialog", lambda dialog: dialog.dismiss())
    broker.get_by_text("Delete session").click()
    expect(broker.locator("input")).to_be_checked()
    page.once("dialog", lambda dialog: dialog.accept())
    broker.get_by_text("Delete session").click()
    expect(broker.locator("input")).to_have_count(0)
    page.locator("#nav-workstation").click()
    page.once("dialog", lambda dialog: dialog.accept())
    page.locator("#session-bar").get_by_text("Delete session").click()
    expect(page.locator("#profile-list .profile-card")).to_have_count(0)
    page.reload()
    expect(page.locator("#profile-list")).to_contain_text("No saved profiles")
    reports = page.request.get(url + "/api/load/reports").json()
    assert any(report["name"] == "CI ladder" for report in reports)
    return broker_id


def check_web(directory):
    app = subprocess.Popen([binary, "--web", "--data-dir", directory], env=env,
                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        banner = app.stdout.readline() + app.stdout.readline()
        assert url in banner and version in banner, banner
        with urllib.request.urlopen(url + "/api/auth/status", timeout=3) as response:
            assert not json.load(response)["auth_required"]
        with sync_playwright() as playwright:
            browser = playwright.chromium.launch(
                executable_path=shutil.which("google-chrome") or shutil.which("chromium")
            )
            page = browser.new_page()
            errors = []
            page.on("pageerror", lambda error: errors.append(str(error)))
            broker_id = check_workstation(page)
            assert not errors, errors
            with urllib.request.urlopen(url + "/api/events", timeout=3):
                app.terminate()
                assert app.wait(timeout=4) == 0
            browser.close()
        log = app.stdout.read()
        for event in [f"Session {broker_id} starting", f"Session {broker_id} stopped",
                      "Load test aborted", "Load test finished", "FIXTester stopped"]:
            assert event in log, log
        assert "8=FIX" not in log
    finally:
        if app.poll() is None:
            app.kill()
            app.wait()


def check_package(directory):
    package = Path(__file__).parent / "package"
    for script in ["start.sh", "kill.sh"]:
        shutil.copy(package / script, directory)
    (directory / "fixtester").symlink_to(binary)
    stop = directory / "kill.sh"
    token = "ci-explicit-token"
    output = subprocess.check_output(
        [directory / "start.sh", "--web", "--listen", "localhost", "--data-dir", directory],
        env={**env, "FIXTESTER_WEB_TOKEN": token}, text=True,
    )
    pid_line, log_line = output.splitlines()
    pid = int(pid_line.split()[-1])
    log = Path(log_line.removeprefix("Log: "))
    try:
        deadline = time.monotonic() + 8
        while not log.exists() or url not in log.read_text():
            assert time.monotonic() < deadline, output
            time.sleep(0.05)
        assert version in log.read_text() and token not in log.read_text()
        try:
            urllib.request.urlopen(url + "/api/snapshot", timeout=3)
        except urllib.error.HTTPError as error:
            assert error.code == 401
        else:
            raise AssertionError("Explicit token was ignored")
        authorized = urllib.request.Request(
            url + "/api/snapshot", headers={"Authorization": f"Bearer {token}"}
        )
        with urllib.request.urlopen(authorized, timeout=3) as response:
            assert response.status == 200
        assert subprocess.run([stop, str(os.getpid())], capture_output=True).returncode == 1
        subprocess.run([stop, str(pid)], check=True, timeout=9)
        assert "FIXTester stopped" in log.read_text()
    finally:
        exe = Path(f"/proc/{pid}/exe")
        if exe.exists() and exe.samefile(binary):
            os.kill(pid, signal.SIGKILL)

    # Suspend our own child to exercise the five-second fallback deterministically.
    with subprocess.Popen([binary, "--web", "--listen", "localhost:0", "--data-dir", directory],
                          env=env, stdout=subprocess.PIPE, text=True) as child:
        try:
            assert "listening" in child.stdout.readline()
            child.send_signal(signal.SIGSTOP)
            os.waitpid(child.pid, os.WUNTRACED)
            started = time.monotonic()
            subprocess.run([stop, str(child.pid)], check=True, timeout=9, capture_output=True)
            assert time.monotonic() - started >= 5
            assert child.wait(timeout=2) == -signal.SIGKILL
        finally:
            if child.poll() is None:
                child.kill()


with tempfile.TemporaryDirectory() as directory:
    check_web(directory)
    print("Verified web controls, charts, session ownership, logs, and SSE shutdown.")
with tempfile.TemporaryDirectory() as directory:
    check_package(Path(directory))
    print("Verified Linux launch, authentication, normal shutdown, and forced exit.")
