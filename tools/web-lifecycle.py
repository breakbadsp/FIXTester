"""Run with Python, Playwright and Chrome or Chromium on Linux."""
import functools
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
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


def journey(check):
    """Names the journey that failed, so the gate log shows which basic path broke."""
    @functools.wraps(check)
    def run(*args):
        try:
            return check(*args)
        except BaseException:
            print(f"FAILED journey: {check.__name__}", file=sys.stderr, flush=True)
            raise
    return run


@journey
def check_workstation(page):
    page.set_default_timeout(8000)
    page.goto(url)
    expect(page.locator(".brand")).to_contain_text(version)
    expect(page.locator("#conn-label")).to_have_text("Live SSE")
    expect(page.locator("#auth-modal")).to_be_hidden()
    page.get_by_role("button", name="FIX Conformance").click()
    expect(page.locator("#nav-tests")).to_have_attribute("aria-current", "page")
    page.locator("#ct-file").set_input_files({
        "name": "messages.log", "mimeType": "text/plain",
        "buffer": b"35=D|54=Z|38=ABC|554=private-test|109=C|9001=DESK|\n35=0|100=XLON|",
    })
    expect(page.locator("#ct-status")).to_have_text("Imported offline")
    problems = page.locator("#ct-list")
    expect(page.locator("#ct-overview .verdict")).to_contain_text("Not conformant")
    expect(page.locator(".problem-head").filter(
        has_text="ClientID (109) is not part of FIX.4.4, but is valid in a lower version (FIX.4.2)"
    )).to_have_count(1)
    page.locator(".problem-head").filter(has_text="ClientID (109)").click()
    page.get_by_role("button", name="Treat as note D:109 · Replay offline").click()
    expect(problems).to_contain_text("Agreed exception D:109")
    expect(problems).to_contain_text("OrderQty (38)")
    page.locator("#ct-strict").click()
    expect(problems).not_to_contain_text("Agreed exception")
    page.locator(".problem-head").filter(has_text="OrderQty (38)").click()
    expect(problems).to_contain_text("What this means")
    expect(problems.locator("tr.chosen")).to_contain_text("ABC")
    expect(page.locator("#ct-inspect tr.bad").filter(has_text="OrderQty")).to_contain_text("ABC")
    page.locator("#ct-private").check()
    expect(problems.locator("tr.chosen")).to_contain_text("hidden")
    expect(page.locator("#ct-inspect")).to_contain_text("private mode")
    expect(page.locator("#ct-inspect")).not_to_contain_text("ABC")
    page.locator("#ct-private").uncheck()
    expect(page.locator(".problem-head").filter(has_text="ExDestination (100)")).to_have_count(1)
    page.locator("#ct-list [data-filter=kind]").filter(has_text="NewOrderSingle (35=D)").click()
    expect(page.locator(".problem-head").first).to_contain_text("NewOrderSingle")
    expect(page.locator(".problem-head").filter(has_text="Heartbeat")).to_have_count(0)
    page.locator("#ct-list [data-filter=kind][data-value=all]").click()
    page.locator("#ct-tabs [data-tab=events]").click()
    page.locator("#ct-list button").first.click()
    expect(page.locator("#ct-inspect")).to_contain_text("554")
    expect(page.locator("#ct-inspect")).not_to_contain_text("private-test")
    page.locator("#ct-reveal").click()
    expect(page.locator("#ct-inspect")).to_contain_text("private-test")
    with page.expect_download() as download:
        page.locator("#ct-save").click()
    saved = download.value.path().read_bytes()
    assert len(saved.splitlines()) == 3
    page.locator("#ct-custom-tags").fill("9001")
    page.locator("#ct-replay").click()
    expect(page.locator("#ct-status")).to_have_text("Replayed offline")
    expect(page.locator("#ct-overview")).to_contain_text("Allowed tags and values · 9001")
    page.locator("#ct-tabs [data-tab=findings]").click()
    expect(problems).not_to_contain_text("Tag 9001")
    expect(problems).to_contain_text("OrderQty (38)")
    page.locator("#ct-custom-tags").fill("")
    page.locator("#ct-replay").click()
    expect(problems).to_contain_text("Tag 9001")
    expect(page.locator("#ct-overview")).not_to_contain_text("Allowed tags and values")
    page.locator("#ct-clear").click()
    expect(page.locator("#ct-save")).to_be_disabled()
    page.locator("#nav-load").click()
    page.locator("#lt-guide-open").click()
    fields = page.locator("#load-view label:not(:has([data-lt-prof]))")
    for label in fields.all_text_contents():
        page.locator("#lt-guide-search").fill(label.strip())
        expect(page.locator("#lt-guide-body")).to_contain_text(label.strip())
    page.locator("#lt-guide-close").click()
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

    # DMA toggle automatically clears and disables Replace & Cancel, and Account/Customer are separate.
    page.locator("#lt-rep-pct").fill("25")
    page.locator("#lt-cxl-pct").fill("15")
    page.locator("#lt-account").fill("ACCT-QA")
    page.locator("#lt-customer").fill("CUST-109")
    page.locator("#lt-dma").check()
    expect(page.locator("#lt-rep-pct")).to_have_value("0")
    expect(page.locator("#lt-cxl-pct")).to_have_value("0")
    expect(page.locator("#lt-rep-pct")).to_be_disabled()
    expect(page.locator("#lt-cxl-pct")).to_be_disabled()
    cfg = page.evaluate("readLoadConfig()")
    assert cfg["orders"]["account"] == "ACCT-QA"
    assert cfg["orders"]["customer"] == "CUST-109"
    assert cfg["orders"]["replace_pct"] == 0 and cfg["orders"]["cancel_pct"] == 0
    page.locator("#lt-dma").uncheck()
    expect(page.locator("#lt-rep-pct")).to_be_enabled()
    expect(page.locator("#lt-cxl-pct")).to_be_enabled()

    page.locator("#lt-loopback").click()
    start = page.locator("#lt-start")
    expect(start).to_be_enabled()

    # Manual Smoke Test (1/sym) verifies connectivity and keeps sessions connected for repeat runs.
    page.locator("#lt-symbols").fill("AAPL,MSFT,NVDA")
    page.locator("#lt-smoke").click()
    expect(page.locator("#lt-smoke-card")).to_be_visible(timeout=10000)
    expect(page.locator("#lt-smoke-card")).to_contain_text("3/3 symbols passed")
    expect(page.locator("#lt-disconnect")).to_be_visible()
    page.locator("#lt-disconnect").click()
    expect(page.locator("#lt-connect")).to_be_visible()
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
    analysis = page.locator("#benchmark-charts")
    expect(analysis.locator("#plot")).to_be_visible(timeout=15000)
    analysis.get_by_role("button", name="Capacity ladder").click()
    expect(analysis.locator("#detail")).to_contain_text("Step 1")
    analysis.get_by_role("button", name="Timeline", exact=True).click()
    box = analysis.locator("#plot").bounding_box()
    page.mouse.move(box["x"] + box["width"] * 0.25, box["y"] + 75)
    expect(analysis.locator("#series0")).to_have_attribute("stroke-width", "3.3")
    page.mouse.down()
    page.mouse.move(box["x"] + box["width"] * 0.65, box["y"] + 100)
    page.mouse.up()
    expect(analysis.locator("#reset")).to_be_enabled()
    analysis.locator("#reset").click()
    page.get_by_text("Whole-run distributions and static charts").click()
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


def peer_frame(body):
    data = body.replace("|", "\x01").encode()
    raw = f"8=FIX.4.4\x019={len(data)}\x01".encode() + data
    return raw + f"10={sum(raw) % 256:03}\x01".encode()


def peer_now():
    return time.strftime("%Y%m%d-%H:%M:%S", time.gmtime())


def read_message(stream, buffer, kind):
    """Reads frames until one of `kind`; returns it and keeps the rest in `buffer`."""
    while True:
        while b"\x0110=" in buffer[0]:
            end = buffer[0].index(b"\x0110=") + 8
            frame, buffer[0] = buffer[0][:end], buffer[0][end:]
            if f"\x0135={kind}\x01".encode() in frame:
                return frame
        chunk = stream.recv(4096)
        assert chunk
        buffer[0] += chunk


def read_frame(stream):
    data = b""
    while b"\x0110=" not in data or not data.endswith(b"\x01"):
        chunk = stream.recv(4096)
        assert chunk
        data += chunk
    return data


@journey
def check_counterparty(page):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(4)
        profile = page.request.post(url + "/api/profiles", data={
            "name": "Browser probe", "version": "FIX.4.4", "sender": "CLIENT",
            "target": "BROKER", "role": "initiator", "heartbeat": 30,
            "address": f"127.0.0.1:{listener.getsockname()[1]}",
        }).json()["id"]
        page.get_by_role("button", name="FIX Conformance").click()
        page.locator("#ct-profile").select_option(str(profile))
        page.locator("#ct-active summary").click()
        page.locator("#ct-case").select_option("test_request")
        page.locator("#ct-ms").fill("750")
        page.locator("#ct-preview").click()
        expect(page.locator("#ct-plan")).to_contain_text("112=FXR-")
        page.locator("#ct-run").click()
        stream, _ = listener.accept()
        with stream:
            stream.settimeout(3)
            assert b"35=A" in read_frame(stream)
            stream.sendall(peer_frame("35=A|49=BROKER|56=CLIENT|34=1|52=20261213-10:00:00|98=0|108=30|"))
            assert b"35=1" in read_frame(stream)
            stream.sendall(peer_frame("35=0|49=BROKER|56=CLIENT|34=2|52=20261213-10:00:00|112=WRONG|"))
            expect(page.locator("#ct-status")).to_contain_text("TestRequest plan · Fail")
        page.locator("#ct-tabs [data-tab=findings]").click()
        page.locator(".problem-head").filter(has_text="Test request scenario failed").click()
        expect(page.locator("#ct-inspect")).to_contain_text("FXR-")
        page.locator("#ct-tabs [data-tab=coverage]").click()
        page.locator("#ct-list button").filter(has_text="test request").first.click()
        page.locator("#ct-links button").filter(has_text="WRONG").click()
        expect(page.locator("#ct-inspect .bad")).to_contain_text("WRONG")
        page.locator("#ct-baseline").click()
        expect(page.locator("#ct-comparison")).to_contain_text("Baseline set")
        page.locator("#ct-replay").click()
        expect(page.locator("#ct-comparison")).to_contain_text("No scenario verdict changed")
        page.locator("#ct-file").set_input_files({
            "name": "other.log", "mimeType": "text/plain", "buffer": b"35=0|",
        })
        expect(page.locator("#ct-comparison")).to_contain_text("matching profiles and response deadlines")


@journey
def check_basic_trading_journey(page):
    """Ticket, ack in the blotter, single-row Replace and Cancel, raw FIX, and more order types."""
    pair = page.request.post(url + "/api/load/loopback").json()
    page.locator("#nav-workstation").click()
    for pid, action in [(pair["acceptor_id"], "Listen"), (pair["initiator_id"], "Connect")]:
        page.locator(f'#profile-list .profile-card[data-pid="{pid}"]').click()
        page.get_by_role("button", name=action, exact=True).click()
    expect(page.locator("#session-bar")).to_contain_text("Active")

    # Open New Order ticket, fill QA defaults, set ISIN (22/48), save template, send with Keep open.
    page.get_by_role("button", name="+ New Order").click()
    expect(page.locator("#modal-title")).to_have_text("New Order Single (35=D)")
    page.get_by_role("button", name="Fill Defaults").click()
    expect(page.locator("#o-sym")).to_have_value("AAPL")
    expect(page.locator("#o-handl")).to_have_value("1")
    expect(page.locator("#o-idsrc")).to_have_value("8")
    expect(page.locator("#o-tag-528")).to_have_value("A")

    page.locator("#o-idsrc").select_option("4")
    page.locator("#o-tag-48").fill("US0378331005")
    page.locator("#o-tag-18").fill("6")
    page.locator("#o-add").fill("9001=WebQA")
    page.locator("#o-tpl").fill("AAPL DMA ISIN")
    page.get_by_role("button", name="Save Template").click()
    expect(page.locator("#o-tpl-sel")).to_have_value("AAPL DMA ISIN")

    page.locator("#o-keep-open").check()
    with page.expect_response(lambda r: r.url.endswith("/order") and r.status == 200):
        page.locator("#o-send-btn").click()
    expect(page.locator("#toast")).to_contain_text("Order sent")
    expect(page.locator("#modal-bg")).to_have_class("modal-bg open")

    # A send that cannot happen shows its reason over the open ticket and claims no success.
    page.locator("#o-add").fill("35=Z")
    with page.expect_response(lambda r: r.url.endswith("/order") and r.status == 400):
        page.locator("#o-send-btn").click()
    expect(page.locator("#toast")).to_have_class("toast show err")
    expect(page.locator("#toast")).to_contain_text("Additional FIX tags")
    expect(page.locator("#toast")).not_to_contain_text("Order sent")
    expect(page.locator("#modal-bg")).to_have_class("modal-bg open")
    page.locator("#o-add").fill("9001=WebQA")

    # Mutate to CARE (21=3) & qty 250, close without sending, reload, verify persistence as-is.
    page.locator('#o-handl-grp [data-val="3"]').click()
    page.locator("#o-qty").fill("250")
    with page.expect_response(lambda r: "/order-draft" in r.url and r.status == 200):
        page.locator("#modal-bg .modal-foot").get_by_role("button", name="Close").click()
    expect(page.locator("#modal-bg")).to_be_hidden()

    page.reload()
    expect(page.locator("#conn-label")).to_have_text("Live SSE")
    new_btn = page.get_by_role("button", name="+ New Order")
    expect(new_btn).to_be_enabled()
    new_btn.click()
    expect(page.locator("#o-qty")).to_have_value("250")
    expect(page.locator("#o-handl")).to_have_value("3")
    expect(page.locator("#o-idsrc")).to_have_value("4")
    expect(page.locator("#o-tag-48")).to_have_value("US0378331005")
    expect(page.locator("#o-tag-18")).to_have_value("6")
    expect(page.locator("#o-add")).to_have_value("9001=WebQA")
    expect(page.locator("#o-keep-open")).to_be_checked()

    # Select saved template inside New Order dialog and confirm fields restore.
    page.locator("#o-tpl-sel").select_option("AAPL DMA ISIN")
    expect(page.locator("#o-qty")).to_have_value("100")
    expect(page.locator("#o-handl")).to_have_value("1")
    page.locator("#modal-bg .modal-foot").get_by_role("button", name="Close").click()

    # The acceptor acks the order from its queue; the initiator blotter shows NEW.
    page.locator(f'#profile-list .profile-card[data-pid="{pair["acceptor_id"]}"]').click()
    expect(page.locator("#blotter-title")).to_contain_text("Incoming Orders Queue")
    with page.expect_response(lambda r: r.url.endswith("/execute") and r.status == 200):
        page.locator("#blotter-table tr").filter(has_text="AAPL").first.click(button="right")
        page.locator('#blotter-menu [data-blotter-act="acknowledge"]').click()
    page.locator(f'#profile-list .profile-card[data-pid="{pair["initiator_id"]}"]').click()
    aapl = page.locator("#blotter-table tr").filter(has_text="AAPL").first
    expect(aapl.locator(".pill").last).to_have_text("New")

    # Replace from blotter: pre-populates 21/22/48/common tags, supports Algo (21=2), Keep open, no duplicates.
    aapl.click()
    page.locator('#blotter-actions [data-blotter-act="replace"]').click()
    expect(page.locator("#modal-title")).to_have_text("Replace Order (35=G)")
    expect(page.locator("#o-idsrc")).to_have_value("4")
    expect(page.locator("#o-tag-48")).to_have_value("US0378331005")
    expect(page.locator("#o-tag-18")).to_have_value("6")
    expect(page.locator("#o-tag-528")).to_have_value("A")
    page.locator('#o-handl-grp [data-val="2"]').click()
    page.locator("#o-px").fill("192.25")
    page.locator("#o-tag-111").fill("50")
    page.locator("#o-keep-open").check()
    with page.expect_response(lambda r: r.url.endswith("/order-action") and r.status == 200):
        page.locator("#o-send-btn").click()
    expect(page.locator("#toast")).to_contain_text("Replace sent")
    expect(page.locator("#modal-bg")).to_have_class("modal-bg open")
    page.locator("#modal-bg .modal-foot").get_by_role("button", name="Close").click()

    g_row = page.locator("#timeline-body tr").filter(
        has=page.locator("td:nth-child(3)", has_text="G")
    ).first
    expect(g_row).to_be_visible()
    g_row.click()
    page.locator('[data-insp="pipe"]').click()
    expect(page.locator("#insp-body .codebox")).to_contain_text("35=G")
    pipe = page.locator("#insp-body .codebox").inner_text()
    for expected in ["35=G", "21=2", "22=4", "48=US0378331005", "111=50", "44=192.25", "528=A"]:
        assert expected in pipe, pipe
    assert pipe.count("|21=") == 1 and pipe.count("|22=") == 1 and pipe.count("|48=") == 1, pipe

    def acknowledge_replace(price):
        acc = pair["acceptor_id"]
        def replacements():
            return [o for o in snapshot(page, acc)["blotter"] if o["price"] == price
                    and o["latest_cl_ord_id"] != o["root_cl_ord_id"]]
        wait_until(replacements)
        post_retry(page, f"/api/sessions/{acc}/execution", {
            "entry_id": replacements()[0]["latest_order_entry_id"], "action": "replace",
        })

    # Single-order Cancel stays enabled even while a Replace is pending (flexible QA testing).
    expect(page.locator('#blotter-actions [data-blotter-act="cancel"]')).to_be_enabled()
    acknowledge_replace("192.25")
    page.locator("#f-chain button").click()
    expect(page.locator("#f-chain")).to_be_hidden()

    # Raw FIX dialog: default pipe delimiter, live validation gating, and sending a pipe-delimited order.
    page.locator("#session-bar").get_by_role("button", name="Raw FIX").click()
    expect(page.locator("#modal-title")).to_have_text("Send Raw FIX Message")
    expect(page.locator("#raw-delim")).to_have_value("pipe")
    expect(page.locator("#raw-send-btn")).to_be_disabled()
    page.locator("#raw-input").fill("35=D|11=RAW-BAD|55=NVDA|54=Z|38=50|40=2")
    expect(page.locator("#raw-issues")).to_contain_text("Side")
    expect(page.locator("#raw-issues")).to_contain_text("Price (44)")
    expect(page.locator("#raw-send-btn")).to_be_disabled()
    page.locator("#raw-input").fill("8=FIX.4.4|35=D|49=OLD|56=PEER|11=RAW-PW-1|21=1|55=NVDA|54=1|38=50|40=2|44=140.25|59=0|10=000|")
    expect(page.locator("#raw-status-pill")).to_contain_text("Valid")
    expect(page.locator("#raw-send-btn")).to_be_enabled()
    with page.expect_response(lambda r: r.url.endswith("/raw/send") and r.status == 200):
        page.locator("#raw-send-btn").click()
    expect(page.locator("#toast")).to_contain_text("Raw FIX message sent")
    expect(page.locator("#timeline-body")).to_contain_text("NVDA")

    # Multileg Options (35=AB) -> Blotter Replace (35=AC) -> Blotter Cancel (35=F) + Multileg Futures (35=AB).
    page.locator("#session-bar").get_by_role("button", name="MLEG Options").click()
    expect(page.locator("#modal-title")).to_have_text("Multileg Options — New (35=AB)")
    page.locator("#ml-px").fill("-1.25")
    expect(page.locator("#ml-px-badge")).to_have_text("CREDIT")
    with page.expect_response(lambda r: r.url.endswith("/multileg") and r.status == 200):
        page.locator("#ml-send-btn").click()
    expect(page.locator("#toast")).to_contain_text("Multileg order (35=AB) sent")
    expect(page.locator("#blotter-table")).to_contain_text("MLEG-OPT")

    mleg_row = page.locator("#blotter-table tr").filter(has_text="MLEG-OPT").first
    mleg_row.click(button="right")
    page.locator('#blotter-menu [data-blotter-act="replace"]').click()
    expect(page.locator("#modal-title")).to_have_text("Multileg Options — Replace (35=AC)")
    page.locator("#ml-px").fill("-1.10")
    with page.expect_response(lambda r: r.url.endswith("/multileg") and r.status == 200):
        page.locator("#ml-send-btn").click()
    expect(page.locator("#toast")).to_contain_text("Multileg replace (35=AC) sent")
    expect(page.locator("#blotter-table tr").filter(has_text="MLEG-OPT").first).to_contain_text("-1.10")

    mleg_row = page.locator("#blotter-table tr").filter(has_text="MLEG-OPT").first
    acknowledge_replace("-1.10")
    mleg_row.click()
    page.locator('#blotter-actions [data-blotter-act="cancel"]').click()
    expect(page.locator("#modal-title")).to_have_text("Multileg Options — Cancel (35=F)")
    with page.expect_response(lambda r: r.url.endswith("/multileg") and r.status == 200):
        page.locator("#ml-send-btn").click()
    expect(page.locator("#toast")).to_contain_text("Multileg cancel (35=F) sent")
    expect(page.locator("#timeline-body tr").filter(
        has=page.locator("td:nth-child(3)", has_text="F")
    ).first).to_be_visible()

    page.locator("#session-bar").get_by_role("button", name="MLEG Futures").click()
    expect(page.locator("#modal-title")).to_have_text("Multileg Futures — New (35=AB)")
    with page.expect_response(lambda r: r.url.endswith("/multileg") and r.status == 200):
        page.locator("#ml-send-btn").click()
    expect(page.locator("#blotter-table")).to_contain_text("MLEG-FUT")

    # Single-row Cancel sends one OrderCancelRequest (35=F) for the replaced AAPL order.
    init = pair["initiator_id"]
    cancels = lambda: [e for e in snapshot(page, init)["entries"] if e["kind"] == "F"]
    before = {e["id"] for e in cancels()}
    with page.expect_response(lambda r: r.url.endswith("/order-action") and r.status == 200):
        page.locator("#blotter-table tr").filter(has_text="AAPL", has_not_text="MLEG").click(button="right")
        page.locator('#blotter-menu [data-blotter-act="cancel"]').click()
    wait_until(lambda: len(cancels()) == len(before) + 1)
    cancel = next(e["id"] for e in cancels() if e["id"] not in before)
    pipe = page.request.get(f"{url}/api/sessions/{init}/entries/{cancel}").json()
    assert "|55=AAPL|" in pipe["pipe_text"], pipe

    # Acceptor: every execution action is offered directly on the horizontal toolbar.
    page.locator(f'#profile-list .profile-card[data-pid="{pair["acceptor_id"]}"]').click()
    expect(page.locator("#blotter-title")).to_contain_text("Incoming Orders Queue")
    order = page.locator("#blotter-table tr").filter(has_text="MLEG-FUT").first
    order.click()
    expect(page.locator('#blotter-actions [data-blotter-act="replace"]')).to_be_enabled()
    expect(page.locator('#blotter-actions [data-blotter-act="cancel"]')).to_be_enabled()
    page.locator("#btn-receiver-all").click()
    if page.locator("#btn-receiver-quick").get_attribute("aria-pressed") == "true":
        page.locator("#btn-receiver-quick").click()
    page.locator('#blotter-actions-more [data-blotter-act="suspended"]').click()
    expect(page.locator("#modal-title")).to_have_text("Suspended")
    expect(page.locator("#ex-f-39")).to_have_value("9")
    with page.expect_response(lambda r: r.url.endswith("/execution") and r.status == 200):
        page.locator("#ex-submit").click()
    expect(page.locator("#toast")).to_contain_text("Execution message sent")
    expect(page.locator("#modal-bg")).to_be_hidden()

    # The Templates rail applies a saved template to a new ticket and deletes it.
    page.locator(f'#profile-list .profile-card[data-pid="{pair["initiator_id"]}"]').click()
    page.locator('[data-rail="templates"]').click()
    card = page.locator("#template-list .profile-card").filter(has_text="AAPL DMA ISIN")
    card.locator("[data-tpl-use]").click()
    expect(page.locator("#o-tpl-sel")).to_have_value("AAPL DMA ISIN")
    expect(page.locator("#o-qty")).to_have_value("100")
    expect(page.locator("#o-tag-48")).to_have_value("US0378331005")
    page.keyboard.press("Escape")
    card.locator("[data-tpl-del]").click()
    expect(page.locator("#toast")).to_contain_text("Template deleted.")
    expect(card).to_have_count(0)
    templates = snapshot(page, pair["initiator_id"])["templates"]
    assert all(t["name"] != "AAPL DMA ISIN" for t in templates), templates
    page.locator('[data-rail="sessions"]').click()

    for pid in [pair["initiator_id"], pair["acceptor_id"]]:
        page.request.post(f"{url}/api/sessions/{pid}/stop")


@journey
def check_main_flow_clicks(page):
    """Counted journey from a saved, stopped initiator: connect, open a new order, type it,
    send, see the ack in the blotter, and see the raw FIX. Before this flow change: 5 clicks."""
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(6)
        pid = page.request.post(url + "/api/profiles", data={
            "name": "Click count", "version": "FIX.4.4", "sender": "TRAINER",
            "target": "VENUE", "role": "initiator", "heartbeat": 30,
            "address": f"127.0.0.1:{listener.getsockname()[1]}",
        }).json()["id"]
        page.reload()
        expect(page.locator("#conn-label")).to_have_text("Live SSE")
        page.locator("#nav-workstation").click()
        page.locator(f'#profile-list .profile-card[data-pid="{pid}"]').click()
        # A shortcut follows its button: on a stopped session Ctrl+N and Ctrl+T open nothing.
        expect(page.locator("#sb-new-order")).to_be_disabled()
        for key in ["Control+n", "Control+t"]:
            page.keyboard.press(key)
            expect(page.locator("#modal-bg")).to_be_hidden()
        page.evaluate("""window.ftClicks = 0;
            document.addEventListener('click', (e) => { if (e.detail > 0) window.ftClicks++; }, true);""")
        page.get_by_role("button", name="Connect", exact=True).click()
        stream, _ = listener.accept()
        with stream:
            stream.settimeout(6)
            buffer = [b""]
            read_message(stream, buffer, "A")
            stream.sendall(peer_frame(f"35=A|49=VENUE|56=TRAINER|34=1|52={peer_now()}|98=0|108=30|"))
            expect(page.locator("#session-bar")).to_contain_text("Active")
            page.get_by_role("button", name="+ New Order").click()
            page.locator("#o-sym").fill("CLK")
            page.locator("#o-qty").fill("100")
            page.locator("#o-px").fill("10.00")
            page.keyboard.press("Enter")
            order = read_message(stream, buffer, "D").decode()
            cl = order.split("\x0111=")[1].split("\x01")[0]
            stream.sendall(peer_frame(
                f"35=8|49=VENUE|56=TRAINER|34=2|52={peer_now()}|37=O1|17=E1|11={cl}|150=0|39=0|"
                "55=CLK|54=1|38=100|151=100|14=0|6=0|"))
            expect(page.locator("#modal-bg")).to_be_hidden()
            row = page.locator("#blotter-table tbody tr").filter(has_text=cl)
            expect(row.locator(".pill").last).to_have_text("New")
            # The new order is selected: the timeline shows its chain and the inspector its 35=D.
            expect(page.locator("#f-chain")).to_contain_text(f"Order {cl}")
            if page.locator('[data-insp="raw"].active').count() == 0:
                page.locator('[data-insp="raw"]').click()
            expect(page.locator("#insp-body .codebox")).to_contain_text("35=D")
            expect(page.locator("#insp-body .codebox")).to_contain_text(f"11={cl}")
            clicks = page.evaluate("window.ftClicks")
            assert clicks <= 4, f"the main flow took {clicks} clicks"
            print(f"Main flow clicks on the web: {clicks}")

            # The ticket keeps the last values, and Esc closes it.
            page.get_by_role("button", name="+ New Order").click()
            expect(page.locator("#o-sym")).to_have_value("CLK")
            page.keyboard.press("Escape")
            expect(page.locator("#modal-bg")).to_be_hidden()

            # On an active session the shortcuts open the ticket and the raw editor.
            for key, title in [("Control+n", "New Order Single (35=D)"),
                               ("Control+t", "Send Raw FIX Message")]:
                page.keyboard.press(key)
                expect(page.locator("#modal-title")).to_have_text(title)
                page.keyboard.press("Escape")
                expect(page.locator("#modal-bg")).to_be_hidden()

            # Enter sends only from a ticket field. Enter in a field behind the ticket or on
            # Keep open sends nothing; Enter on Close closes the ticket.
            page.get_by_role("button", name="+ New Order").click()
            page.locator("#f-q").focus()
            page.keyboard.press("Enter")
            page.locator("#o-keep-open").focus()
            page.keyboard.press("Enter")
            expect(page.locator("#modal-bg")).to_be_visible()
            page.locator("#modal-bg .modal-foot").get_by_role("button", name="Close", exact=True).focus()
            page.keyboard.press("Enter")
            expect(page.locator("#modal-bg")).to_be_hidden()
            stream.settimeout(1)
            try:
                stray = read_message(stream, buffer, "D")
                raise AssertionError(f"Enter outside a ticket field sent {stray!r}")
            except TimeoutError:
                pass
        page.request.post(f"{url}/api/sessions/{pid}/stop")

    # Edit saves new values on the stopped profile.
    edit = page.locator("#session-bar").get_by_role("button", name="Edit", exact=True)
    expect(edit).to_be_enabled()
    edit.click()
    page.locator("#p-name").fill("Click count edited")
    page.get_by_role("button", name="Save Profile").click()
    expect(page.locator("#toast")).to_contain_text("Profile saved.")
    expect(page.locator(f'#profile-list .profile-card[data-pid="{pid}"]')).to_contain_text(
        "Click count edited")
    profile = next(p for p in snapshot(page, pid)["profiles"] if p["id"] == pid)
    assert profile["name"] == "Click count edited", profile


@journey
def check_venue_dictionary(page):
    """A session with a venue dictionary: the file replaces the names, turns the order actions
    off, and stays with the profile after an edit."""
    venue = Path(__file__).parent.parent / "crates/desktop/tests/support/venue.xml"
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(6)
        page.locator("#btn-add-profile").click()
        expect(page.locator("#p-dict-file")).to_be_hidden()
        page.locator("#p-name").fill("Settlement venue")
        page.locator("#p-snd").fill("MEMBER")
        page.locator("#p-tgt").fill("DEPOSIT")
        page.locator("#p-addr").fill(f"127.0.0.1:{listener.getsockname()[1]}")
        page.locator("#modal-bg").get_by_role("button", name="QuickFIX XML").click()
        page.get_by_role("button", name="Save Profile").click()
        expect(page.locator("#toast")).to_contain_text("Select the QuickFIX XML file")
        page.locator("#p-dict-file").set_input_files({
            "name": "big5.xml", "mimeType": "text/xml", "buffer": b"<fix>\xa5\xfe\xff</fix>"})
        page.get_by_role("button", name="Save Profile").click()
        expect(page.locator("#toast")).to_contain_text("save the file as UTF-8")
        page.locator("#p-dict-file").set_input_files(venue)
        page.get_by_role("button", name="Save Profile").click()
        expect(page.locator("#modal-bg")).to_be_hidden()
        bar = page.locator("#session-bar")
        expect(bar).to_contain_text("FIX.4.4 (venue.xml)")

        bar.get_by_role("button", name="Edit", exact=True).click()
        page.locator("#p-hb").fill("45")
        page.get_by_role("button", name="Save Profile").click()
        expect(page.locator("#modal-bg")).to_be_hidden()
        pid = int(page.evaluate("S.selectedProfile"))
        profile = next(p for p in snapshot(page, pid)["profiles"] if p["id"] == pid)
        assert (profile["dictionary"], profile["heartbeat"]) == ("venue.xml", 45), profile

        page.get_by_role("button", name="Connect", exact=True).click()
        stream, _ = listener.accept()
        with stream:
            stream.settimeout(6)
            buffer = [b""]
            read_message(stream, buffer, "A")
            stream.sendall(peer_frame(
                f"35=A|49=DEPOSIT|56=MEMBER|34=1|52={peer_now()}|98=0|108=45|"))
            expect(bar).to_contain_text("Active")
            for name in ["+ New Order", "Replace (35=G)", "MLEG Options", "MLEG Futures"]:
                expect(bar.get_by_role("button", name=name)).to_be_disabled()
            page.locator("#sb-raw").click()
            expect(page.get_by_role("button", name="Sample D")).to_have_count(0)
            page.locator("#raw-input").fill("35=D|11=B7|54=2|55=2330|38=1000|95=T01|96=Taipei")
            expect(page.locator("#raw-msg-pill")).to_contain_text("SettlementInstruction")
            page.locator("#raw-send-btn").click()
            sent = read_message(stream, buffer, "D").decode()
            assert "\x0195=T01\x0196=Taipei\x01" in sent, sent
            stream.sendall(peer_frame(
                f"35=U1|49=DEPOSIT|56=MEMBER|34=2|52={peer_now()}|11=B7|39=8|"))
            row = page.locator("tr.clickable").filter(has_text="U1")
            row.first.click()
            page.locator('[data-insp="fields"]').click()
            expect(page.locator("#insp-body")).to_contain_text("ResultCode")
            expect(page.locator("#insp-body")).to_contain_text("BatchNo")
        page.request.post(f"{url}/api/sessions/{pid}/stop")
    wait_until(lambda: page.request.delete(f"{url}/api/profiles/{pid}").ok)


def post_retry(page, path, body):
    """POSTs, and retries while the session still runs the previous command."""
    deadline = time.monotonic() + 8
    while True:
        response = page.request.post(url + path, data=body)
        if response.ok or "cannot accept another command" not in response.text():
            assert response.ok, response.text()
            return response.json()
        assert time.monotonic() < deadline, response.text()
        time.sleep(0.02)


def snapshot(page, pid):
    return page.request.get(f"{url}/api/snapshot?profile={pid}").json()


def wait_until(check):
    deadline = time.monotonic() + 8
    while not check():
        assert time.monotonic() < deadline, "timed out"
        time.sleep(0.05)


def messages(page, pid, kind, status):
    """The pipe text of each `kind` entry with `status` (Sent or Received), oldest first."""
    rows = [e for e in snapshot(page, pid)["entries"] if e["kind"] == kind and e["status"] == status]
    return [page.request.get(f"{url}/api/sessions/{pid}/entries/{e['id']}").json()["pipe_text"]
            for e in sorted(rows, key=lambda e: e["id"])]


@journey
def check_session_controls(page):
    """The session buttons on a loopback pair: an automation preset after Stop, Sequences,
    Reset, Arm 141=Y, TestReq, HB, Clear History, Force Drop, Match Peer, Auto-Match, and the
    acceptor's Ack, Part, Fill, and Rej."""
    pair = page.request.post(url + "/api/load/loopback").json()
    init, acc = pair["initiator_id"], pair["acceptor_id"]
    page.reload()
    expect(page.locator("#conn-label")).to_have_text("Live SSE")
    page.locator("#nav-workstation").click()
    bar = page.locator("#session-bar")

    def select(pid):
        page.locator(f'#profile-list .profile-card[data-pid="{pid}"]').click()

    def press(pid, name):
        select(pid)
        bar.get_by_role("button", name=name, exact=True).click()

    def profile(pid):
        return next(p for p in snapshot(page, pid)["profiles"] if p["id"] == pid)

    def numbers(pid):
        p = profile(pid)
        return p["next_sender"], p["next_target"]

    def sequences(pid, button):
        select(pid)
        bar.get_by_role("button", name="Sequences…").click()
        page.get_by_role("button", name=button).click()
        expect(page.locator("#modal-bg")).to_be_hidden()

    def expect_inbound(pid, inbound):
        select(pid)
        bar.get_by_role("button", name="Sequences…").click()
        page.locator("#s-in").fill(str(inbound))
        page.get_by_role("button", name="Apply Sequences").click()
        wait_until(lambda: numbers(pid)[1] == inbound)

    def connect_pair(match_peer=False):
        press(acc, "Listen")
        press(init, "Match Peer" if match_peer else "Connect")
        wait_until(lambda: profile(init)["active"] and profile(acc)["active"])

    def stop_pair():
        for pid in [init, acc]:
            press(pid, "Stop")
            wait_until(lambda: not profile(pid)["running"])

    # The acceptor has run once (Listen, Stop); a preset applied after the Stop stays armed.
    press(acc, "Listen")
    press(acc, "Stop")
    wait_until(lambda: not profile(acc)["running"])
    with page.expect_response(lambda r: r.url.endswith("/automation") and r.status == 200):
        page.locator("#auto-preset-sel").select_option(label="Instant Full Fill")
    expect(page.locator("#auto-strip")).to_contain_text("AUTO ON")

    # Sequences and Reset set the next numbers of the stopped initiator.
    select(init)
    bar.get_by_role("button", name="Sequences…").click()
    page.locator("#s-out").fill("40")
    page.locator("#s-in").fill("15")
    page.get_by_role("button", name="Apply Sequences").click()
    wait_until(lambda: numbers(init) == (40, 15))
    sequences(init, "Reset to 0 (next=1)")
    wait_until(lambda: numbers(init) == (1, 1))

    # Arm 141=Y on both sides: the next Logon resets the numbers.
    for pid in [init, acc]:
        sequences(pid, "Arm 141=Y Reset")
    expect(bar).to_contain_text("RESET ARMED")
    connect_pair()
    assert "|141=Y|" in messages(page, init, "A", "Sent")[-1]

    # The armed preset answers an order with a full fill.
    post_retry(page, f"/api/sessions/{init}/order", {
        "kind": "new", "symbol": "AUTO", "side": "1", "order_type": "2",
        "quantity": "100", "price": "10.00"})
    wait_until(lambda: any("|39=2|" in m for m in messages(page, init, "8", "Received")))

    # TestReq and HB reach the peer; the peer answers the TestRequest.
    press(init, "TestReq")
    wait_until(lambda: messages(page, acc, "1", "Received"))
    test_id = messages(page, acc, "1", "Received")[0].split("|112=")[1].split("|")[0]
    wait_until(lambda: any(f"|112={test_id}|" in m for m in messages(page, init, "0", "Received")))
    beats = len(messages(page, acc, "0", "Received"))
    press(init, "HB")
    wait_until(lambda: len(messages(page, acc, "0", "Received")) == beats + 1)

    # Clear History removes the rows and keeps the numbers.
    kept = numbers(init)
    press(init, "Clear History")
    wait_until(lambda: not snapshot(page, init)["entries"])
    assert numbers(init) == kept

    # Force Drop closes the link with no Logout; Stop disarms the acceptor's automation.
    press(init, "Force Drop")
    wait_until(lambda: not profile(init)["running"])
    wait_until(lambda: profile(acc)["running"] and not profile(acc)["active"])
    assert not messages(page, acc, "5", "Received")
    press(acc, "Stop")
    expect(page.locator("#auto-strip")).to_contain_text("AUTO OFF")

    # Match Peer takes the acceptor's Logon number once: the initiator expects 30.
    expect_inbound(init, 30)
    connect_pair(match_peer=True)
    assert numbers(init)[1] == numbers(acc)[0]
    stop_pair()

    # Auto-Match lets the acceptor take a Logon below the number it expects (80).
    expect_inbound(acc, 80)
    with page.expect_response(lambda r: r.url.endswith("/auto-match") and r.status == 200):
        bar.get_by_label("Auto-Match").check()
    connect_pair()
    assert numbers(acc)[1] == numbers(init)[0] < 80

    # The acceptor's buttons: Ack, Part, Ack again, Fill, and Rej. No report lowers CumQty.
    for symbol in ["QAPL", "QMSF"]:
        post_retry(page, f"/api/sessions/{init}/order", {
            "kind": "new", "symbol": symbol, "side": "1", "order_type": "2",
            "quantity": "100", "price": "10.00"})
    select(acc)
    expect(page.locator("#blotter-title")).to_contain_text("Incoming Orders Queue")

    quick = page.locator("#btn-receiver-quick")
    if quick.get_attribute("aria-pressed") != "true":
        quick.click()

    def act(symbol, name, expected):
        before = len(messages(page, init, "8", "Received"))
        endpoint = "/execution" if name == "partial_fill" else "/execute"
        with page.expect_response(lambda r: r.url.endswith(endpoint) and r.status == 200):
            row = page.locator("#blotter-table tr").filter(has_text=symbol).first
            row.click()
            expect(row).to_have_class(re.compile("selected"))
            page.locator(f'#blotter-actions [data-blotter-act="{name}"]').click()
            if name == "partial_fill":
                page.locator("#ex-f-32").fill("30")
                page.locator("#ex-f-31").fill("10")
                page.locator("#ex-submit").click()
        wait_until(lambda: len(messages(page, init, "8", "Received")) > before)
        report = messages(page, init, "8", "Received")[-1]
        for needle in expected:
            assert needle in report, (name, needle, report)

    act("QAPL", "acknowledge", ["|39=0|", "|14=0|", "|151=100|"])
    act("QAPL", "partial_fill", ["|39=1|", "|14=30|", "|151=70|"])
    act("QAPL", "acknowledge", ["|150=0|", "|14=30|", "|151=70|"])
    act("QAPL", "full_fill", ["|39=2|", "|14=100|", "|151=0|"])
    # Quick send refuses a second fill and leaves an editable draft.
    before = messages(page, init, "8", "Received")
    with page.expect_response(lambda r: r.url.endswith("/execute")) as refused:
        page.locator('#blotter-actions [data-blotter-act="full_fill"]').click()
    assert not refused.value.ok
    expect(page.locator("#ex-submit")).to_be_visible()
    expect(page.locator("#ex-skip-val")).not_to_be_checked()
    page.keyboard.press("Escape")
    assert messages(page, init, "8", "Received") == before
    act("QMSF", "reject", ["|39=8|", "|55=QMSF|"])
    stop_pair()


@journey
def check_blotter_bulk(page):
    """Columns, selection, and bulk Cancel/Replace on 40 orders: 3 filled, 37 open."""
    pair = page.request.post(url + "/api/load/loopback").json()
    init, acc = pair["initiator_id"], pair["acceptor_id"]
    page.evaluate("localStorage.removeItem('ft_blotter_columns')")
    page.reload()
    page.locator("#nav-workstation").click()
    for pid, action in [(acc, "Listen"), (init, "Connect")]:
        page.locator(f'#profile-list .profile-card[data-pid="{pid}"]').click()
        page.get_by_role("button", name=action, exact=True).click()
    expect(page.locator("#session-bar")).to_contain_text("Active")
    for n in range(40):
        post_retry(page, f"/api/sessions/{init}/order", {
            "kind": "new", "symbol": f"W{n:02}", "side": "1", "order_type": "2",
            "quantity": "100", "price": "10.00",
        })
    wait_until(lambda: len(snapshot(page, acc)["blotter"]) == 40)
    incoming = snapshot(page, acc)["blotter"]
    for order in [o for o in incoming if o["symbol"] in ("W00", "W01", "W02")]:
        post_retry(page, f"/api/sessions/{acc}/execute", {
            "entry_id": order["latest_order_entry_id"], "action": "fill", "price": "10.00",
        })
    wait_until(lambda: sum(o["ord_status"] == "2" for o in snapshot(page, init)["blotter"]) == 3)

    table = page.locator("#blotter-table")
    expect(page.locator("#blotter-title")).to_have_text("Live Order Blotter (40)")
    expect(table.locator("tbody tr")).to_have_count(40)
    expect(table.locator("tbody tr").last).to_contain_text("W00")
    bar = page.locator("#blotter-bulk")
    expect(bar.get_by_role("button", name="Cancel all (37)")).to_be_enabled()
    expect(bar.get_by_role("button", name="Cancel selected (0)")).to_be_disabled()

    # Column picker: hide Time, move Symbol up, show OrderID; the choice survives a reload.
    headers = table.locator("thead th")
    expect(headers).to_have_text(["", "Time", "ClOrdID", "Symbol", "Side", "Qty", "Price",
                                  "CumQty", "Leaves", "AvgPx", "Status"])
    page.get_by_role("button", name="Columns", exact=True).click()
    picker = page.locator("#blotter-cols")
    expect(picker.get_by_role("checkbox", name="Actions", exact=True)).to_have_count(0)
    picker.get_by_role("checkbox", name="Time", exact=True).uncheck()
    picker.get_by_role("button", name="Move Symbol up").click()
    picker.get_by_role("checkbox", name="OrderID", exact=True).check()
    chosen = ["", "Symbol", "ClOrdID", "Side", "Qty", "Price", "CumQty", "Leaves", "AvgPx",
              "Status", "OrderID"]
    expect(headers).to_have_text(chosen)
    page.reload()
    expect(page.locator("#conn-label")).to_have_text("Live SSE")
    page.locator(f'#profile-list .profile-card[data-pid="{init}"]').click()
    expect(headers).to_have_text(chosen)
    page.evaluate("localStorage.setItem('ft_blotter_columns', 'old_key,actions,symbol,symbol')")
    page.reload()
    page.locator(f'#profile-list .profile-card[data-pid="{init}"]').click()
    expect(headers).to_have_text(["", "Symbol"])
    page.get_by_role("button", name="Columns", exact=True).click()
    page.locator("#blotter-cols").get_by_role("button", name="Reset to default").click()
    expect(headers).to_have_text(["", "Time", "ClOrdID", "Symbol", "Side", "Qty", "Price",
                                  "CumQty", "Leaves", "AvgPx", "Status"])
    page.get_by_role("button", name="Columns", exact=True).click()

    # At 1024 px with every column: no page-level horizontal scroll, the blotter scrolls in its
    # own box, the toolbar stays visible, and Reset needs no scroll in the menu.
    every = ",".join(c["key"] for c in page.evaluate("BLOTTER_COLUMNS"))
    page.evaluate(f"localStorage.setItem('ft_blotter_columns', '{every}')")
    page.set_viewport_size({"width": 1024, "height": 768})
    page.reload()
    page.locator(f'#profile-list .profile-card[data-pid="{init}"]').click()
    expect(headers).to_have_count(len(page.evaluate("BLOTTER_COLUMNS")) + 1)
    layout = page.evaluate("""() => {
        const d = document.documentElement, box = document.querySelector('.blotter-box');
        const b = box.getBoundingClientRect();
        box.scrollLeft = box.scrollWidth;
        const a = document.querySelector('#blotter-actions').getBoundingClientRect();
        return {page: d.scrollWidth - d.clientWidth, inner: box.scrollWidth - box.clientWidth,
                actions: a.left >= b.left - 1 && a.right <= b.right + 1};
    }""")
    assert layout["page"] <= 0, layout
    assert layout["inner"] > 0 and layout["actions"], layout
    page.get_by_role("button", name="Columns", exact=True).click()
    reset_shown = page.evaluate("""() => {
        const m = document.getElementById('blotter-cols').getBoundingClientRect();
        const r = document.getElementById('blotter-cols-reset').getBoundingClientRect();
        return r.top >= m.top && r.bottom <= m.bottom && r.bottom <= innerHeight;
    }""")
    assert reset_shown, "Reset to default needs a scroll"
    page.locator("#blotter-cols").get_by_role("button", name="Reset to default").click()
    expect(headers).to_have_text(["", "Time", "ClOrdID", "Symbol", "Side", "Qty", "Price",
                                  "CumQty", "Leaves", "AvgPx", "Status"])
    page.get_by_role("button", name="Columns", exact=True).click()
    page.set_viewport_size({"width": 1280, "height": 720})

    # Selection: click row 1, Shift+click row 3, Ctrl+click row 2. Rows show newest first.
    rows = table.locator("tbody tr")
    box = lambda at: rows.nth(at).locator("input[type=checkbox]")
    box(0).click()
    box(2).click(modifiers=["Shift"])
    expect(bar.get_by_role("button", name="Cancel selected (3)")).to_be_enabled()
    box(1).click(modifiers=["Control"])
    expect(bar.get_by_role("button", name="Cancel selected (2)")).to_be_enabled()
    with page.expect_response(lambda r: r.url.endswith("/bulk") and r.status == 200):
        bar.get_by_role("button", name="Cancel selected (2)").click()
    expect(page.locator("#modal-bg")).to_be_hidden()
    expect(page.locator("#toast")).to_contain_text("Sent 2 of 2; skipped 0")
    expect(page.locator("#bulk-notice")).to_have_text("Sent 2 of 2; skipped 0")
    # The two cancels wait for an answer: those orders are not eligible now.
    expect(bar.get_by_role("button", name="Cancel all (35)")).to_be_enabled()

    # Bulk Replace of two more rows by +2 ticks, with a preview.
    page.locator("#blotter-all").click()
    page.locator("#blotter-all").click()
    box(3).click()
    box(4).click(modifiers=["Control"])
    bar.get_by_role("button", name="Replace selected (2)").click()
    expect(page.locator("#modal-title")).to_have_text("Replace selected orders")
    page.locator("#br-pmode").get_by_role("button", name="+/- ticks").click()
    page.locator("#br-px").fill("2")
    preview = page.locator("#br-preview")
    expect(preview.locator("tbody tr")).to_have_count(2)
    expect(preview.locator("tbody tr").first).to_contain_text("10.00 -> 10.02")
    expect(page.locator("#br-count")).to_have_text("2 of 2 orders get a Replace (35=G).")
    with page.expect_response(lambda r: r.url.endswith("/bulk") and r.status == 200):
        page.locator("#br-send").click()
    expect(page.locator("#toast")).to_contain_text("Sent 2 of 2; skipped 0")
    wait_until(lambda: sum(e["kind"] == "G" for e in snapshot(page, init)["entries"]) == 2)
    g_id = next(e["id"] for e in snapshot(page, init)["entries"] if e["kind"] == "G")
    pipe = page.request.get(f"{url}/api/sessions/{init}/entries/{g_id}").json()["pipe_text"]
    assert "|44=10.02|" in pipe and "|38=100|" in pipe, pipe

    # Cancel all confirms once: Esc closes, Enter sends.
    cancel_all = bar.get_by_role("button", name="Cancel all (33)")
    cancel_all.click()
    expect(page.locator("#modal-title")).to_have_text("Cancel all orders?")
    expect(page.locator("#modal-content")).to_contain_text("each of the 33 open orders in session")
    page.keyboard.press("Escape")
    expect(page.locator("#modal-bg")).to_be_hidden()
    cancel_all.click()
    with page.expect_response(lambda r: r.url.endswith("/bulk") and r.status == 200):
        page.keyboard.press("Enter")
    expect(page.locator("#toast")).to_contain_text("Sent 33 of 40; skipped 7")
    wait_until(lambda: sum(e["kind"] == "F" for e in snapshot(page, init)["entries"]) == 35)

    # The acceptor queue has the columns but no selection and no bulk bar.
    page.locator(f'#profile-list .profile-card[data-pid="{acc}"]').click()
    expect(page.locator("#blotter-title")).to_contain_text("Incoming Orders Queue")
    expect(page.locator("#blotter-bulk")).to_be_hidden()
    expect(page.locator("#blotter-all")).to_have_count(0)
    expect(page.get_by_role("button", name="Columns", exact=True)).to_be_visible()
    for pid in [init, acc]:
        page.request.post(f"{url}/api/sessions/{pid}/stop")


def check_column_geometry(page, name):
    table = page.locator(f"#{name}-table")
    expect(table.locator("tbody tr").first).to_be_visible()
    misaligned = table.evaluate("""table => {
        const headers = [...table.tHead.rows[0].cells];
        return [...table.tBodies[0].rows].flatMap(row => headers.flatMap((th, i) => {
            const td = row.cells[i], a = th.getBoundingClientRect(), b = td.getBoundingClientRect();
            return Math.abs(a.x-b.x) > 1 || Math.abs(a.width-b.width) > 1
                || getComputedStyle(th).textAlign !== getComputedStyle(td).textAlign
                ? [th.innerText] : [];
        }));
    }""")
    assert not misaligned, misaligned
    first = table.locator("th[data-key]").first
    second = table.locator("th[data-key]").nth(1)
    label = first.inner_text()
    first.drag_to(second)
    expect(second).to_have_text(label)
    second.drag_to(first)
    expect(first).to_have_text(label)
    handle = first.locator(".resize")
    before = first.bounding_box()["width"]
    point = handle.bounding_box()
    x, y = point["x"] + point["width"]/2, point["y"] + point["height"]/2
    page.mouse.move(x, y)
    page.mouse.down()
    page.mouse.move(x + 65, y, steps=5)
    page.mouse.up()
    assert first.bounding_box()["width"] > before + 50
    handle.dblclick()
    assert abs(first.bounding_box()["width"] - before) <= 1


@journey
def check_timeline_filters(page):
    """Columns, filters and the order chain on the FIX timeline."""
    pair = page.request.post(url + "/api/load/loopback").json()
    init, acc = pair["initiator_id"], pair["acceptor_id"]
    page.evaluate("localStorage.removeItem('ft_timeline_categories')")
    page.reload()
    page.locator("#nav-workstation").click()
    for pid, action in [(acc, "Listen"), (init, "Connect")]:
        page.locator(f'#profile-list .profile-card[data-pid="{pid}"]').click()
        page.get_by_role("button", name=action, exact=True).click()
    expect(page.locator("#session-bar")).to_contain_text("Active")
    for symbol in ["TLA", "TLB"]:
        post_retry(page, f"/api/sessions/{init}/order", {
            "kind": "new", "symbol": symbol, "side": "1", "order_type": "2",
            "quantity": "100", "price": "10.00",
        })
    wait_until(lambda: len(snapshot(page, acc)["blotter"]) == 2)
    for order in snapshot(page, acc)["blotter"]:
        post_retry(page, f"/api/sessions/{acc}/execute", {
            "entry_id": order["latest_order_entry_id"], "action": "ack",
        })
    wait_until(lambda: sum(o["ord_status"] == "0" for o in snapshot(page, init)["blotter"]) == 2)
    tla = next(o for o in snapshot(page, init)["blotter"] if o["symbol"] == "TLA")

    messages = page.locator("#timeline-table")
    order = messages.locator("tbody tr").filter(has_text="New order").first
    expect(order.locator('[data-key="symbol"]')).to_have_text(re.compile("TL[AB]"))
    expect(order.locator('[data-key="side"]')).to_have_text("1 Buy")
    expect(order.locator('[data-key="price"]')).to_have_text("10.00")
    check_column_geometry(page, "blotter")
    check_column_geometry(page, "timeline")
    page.locator("#timeline-cols-btn").click()
    picker = page.locator("#timeline-cols")
    picker.get_by_role("checkbox", name="Text", exact=True).check()
    expect(messages.locator("th[data-key=text]")).to_have_count(1)
    picker.get_by_role("checkbox", name="Symbol", exact=True).uncheck()
    expect(messages.locator("th[data-key=symbol]")).to_have_count(0)
    expect(page.locator("#blotter-table th[data-key=symbol]")).to_have_count(1)
    picker.get_by_role("button", name="Reset to default").click()
    page.locator("#timeline-cols-btn").click()

    # The timeline column picker is separate from the order picker.
    bar = page.locator("#timeline-bar")
    shown = bar.locator(":scope > :visible")
    expect(shown).to_have_count(6)
    expect(page.locator("#f-q")).to_be_visible()
    expect(page.locator("#f-dir button")).to_have_text(["All", "Sent", "Received"])
    expect(page.locator("#f-cat button")).to_have_text(["Application", "Admin", "Heartbeat"])
    expect(page.locator("#f-err")).to_have_text("Errors only")
    expect(page.locator("#f-more")).to_have_text("More")
    for gone in ["#f-app", "#f-hb", "select#f-dir"]:
        expect(page.locator(gone)).to_have_count(0)
    for name in ["Show all orders", "× Clear chain", "Chain", "Export .fix", "Hide HB"]:
        expect(page.get_by_role("button", name=name, exact=True)).to_have_count(0)
    page.locator("#f-more").click()
    more = page.locator("#f-more-body")
    expect(more.get_by_role("button", name="Analyze history")).to_be_visible()
    expect(more.get_by_role("button", name="Export…")).to_be_visible()
    page.locator("#f-more").click()
    expect(more).to_be_hidden()

    # A row click shows only the messages of that order and selects the first one.
    table = page.locator("#blotter-table")
    chip = page.locator("#f-chain")
    timeline = page.locator("#timeline-body tr")
    click_tla = lambda: table.locator("tbody tr").filter(has_text="TLA").locator(
        "td", has_text="TLA").click()
    click_tla()
    expect(chip).to_contain_text(f"Order {tla['latest_cl_ord_id']}")
    expect(shown).to_have_count(7)
    expect(timeline).to_have_count(2)
    for row in timeline.all():
        expect(row).to_contain_text(tla["latest_cl_ord_id"])
    expect(page.locator("#timeline-body tr.selected td:nth-child(3)")).to_have_text("D")
    expect(page.locator("#insp-body")).to_contain_text(tla["latest_cl_ord_id"])
    root = tla["root_cl_ord_id"]
    chained = page.request.get(f"{url}/api/snapshot?profile={init}&chain={root}").json()
    assert len(chained["entries"]) == 2, chained["entries"]
    exported = page.request.get(f"{url}/api/sessions/{init}/export?chain={root}").body()
    assert exported.count(b"8=FIX") == 2, exported
    # A chain whose order is no longer known exports nothing, and the timeline drops it.
    stale = page.request.get(f"{url}/api/sessions/{init}/export?chain=GONE")
    assert not stale.ok and "no longer known" in stale.text(), stale.text()
    page.evaluate("S.chain = 'GONE'; refresh()")
    expect(chip).to_be_hidden()
    expect(page.locator("#timeline-body")).to_contain_text("TLB")
    click_tla()
    expect(chip).to_be_visible()

    # The chip's × and Esc show every order again.
    chip.get_by_role("button").click()
    expect(chip).to_be_hidden()
    expect(page.locator("#timeline-body")).to_contain_text("TLB")
    click_tla()
    expect(chip).to_be_visible()
    page.keyboard.press("Escape")
    expect(chip).to_be_hidden()
    expect(page.locator("#timeline-body")).to_contain_text("TLB")

    # A right-click targets only its row and keeps the bulk selection.
    tlb = table.locator("tbody tr").filter(has_text="TLB")
    tlb.locator("input[type=checkbox]").click()
    expect(page.locator("#blotter-bulk").get_by_role("button", name="Cancel selected (1)")).to_be_visible()
    expect(chip).to_be_hidden()
    expect(page.locator('#blotter-actions [data-blotter-act="replace"]')).to_be_disabled()
    table.locator("tbody tr").filter(has_text="TLA").click(button="right")
    expect(chip).to_contain_text(tla["latest_cl_ord_id"])
    expect(tlb.locator("input[type=checkbox]")).to_be_checked()
    expect(page.locator("#blotter-menu [data-bulk]")).to_have_count(0)
    page.keyboard.press("Escape")
    expect(page.locator("#blotter-menu")).to_be_hidden()
    expect(chip).to_be_visible()
    tlb.click(button="right")
    page.locator('#blotter-menu [data-blotter-act="replace"]').click()
    expect(page.locator("#modal-title")).to_have_text("Replace Order (35=G)")
    page.keyboard.press("Escape")
    expect(page.locator("#modal-bg")).to_be_hidden()
    expect(chip).to_be_visible()
    chip.get_by_role("button").click()
    expect(chip).to_be_hidden()
    expect(page.locator("#timeline-body")).to_contain_text("TLA")

    # Sent shows only sent messages, Received only received ones, All every one; Export…
    # writes the shown messages.
    direction = page.locator("#timeline-body tr td:nth-child(2)")
    total = timeline.count()
    sender = next(p for p in snapshot(page, init)["profiles"] if p["id"] == init)["sender"]
    for name, shown_dir in [("Sent", "TX"), ("Received", "RX")]:
        page.locator("#f-dir").get_by_role("button", name=name, exact=True).click()
        expect(direction.filter(has_not_text=shown_dir)).to_have_count(0)
        rows = direction.count()
        assert 0 < rows < total, (name, rows, total)
        page.locator("#f-more").click()
        with page.expect_download() as download:
            page.locator("#f-more-body").get_by_role("button", name="Export…").click()
        frames = download.value.path().read_bytes().split(b"8=FIX")[1:]
        assert len(frames) == rows, (name, len(frames), rows)
        own = [f"\x0149={sender}\x01".encode() in frame for frame in frames]
        assert all(own) if shown_dir == "TX" else not any(own), (name, frames)
    page.locator("#f-dir").get_by_role("button", name="All", exact=True).click()
    expect(timeline).to_have_count(total)

    # A session switch and a stop clear the order chain.
    click_tla()
    expect(chip).to_be_visible()
    page.locator(f'#profile-list .profile-card[data-pid="{acc}"]').click()
    expect(chip).to_be_hidden()
    page.locator(f'#profile-list .profile-card[data-pid="{init}"]').click()
    click_tla()
    expect(chip).to_be_visible()
    page.locator("#session-bar").get_by_role("button", name="Stop", exact=True).click()
    expect(chip).to_be_hidden()

    # The category choice is kept per browser.
    heartbeat = page.locator('#f-cat [data-cat="heartbeat"]')
    expect(heartbeat).to_have_attribute("aria-pressed", "false")
    heartbeat.click()
    expect(heartbeat).to_have_attribute("aria-pressed", "true")
    page.reload()
    expect(page.locator("#conn-label")).to_have_text("Live SSE")
    expect(heartbeat).to_have_attribute("aria-pressed", "true")
    heartbeat.click()
    expect(heartbeat).to_have_attribute("aria-pressed", "false")
    page.request.post(f"{url}/api/sessions/{acc}/stop")


@journey
def check_ticket_codes(page):
    """Each ticket Side, Order Type, and TIF button puts its own FIX code on the wire."""
    sides = [("Buy (1)", "1"), ("Sell (2)", "2"), ("Short (5)", "5"), ("ShortEx (6)", "6")]
    types = [("Limit (2)", "2"), ("Market (1)", "1"), ("Stop (3)", "3"),
             ("Stop-Lim (4)", "4"), ("Pegged (P)", "P")]
    tifs = [("Auto", ""), ("DAY (0)", "0"), ("IOC (3)", "3"), ("GTC (1)", "1"),
            ("FOK (4)", "4"), ("OPG (2)", "2"), ("CLS (7)", "7"), ("GTD (6)", "6")]
    pair = page.request.post(url + "/api/load/loopback").json()
    init, acc = pair["initiator_id"], pair["acceptor_id"]
    page.locator("#nav-workstation").click()
    for pid, action in [(acc, "Listen"), (init, "Connect")]:
        page.locator(f'#profile-list .profile-card[data-pid="{pid}"]').click()
        page.get_by_role("button", name=action, exact=True).click()
    expect(page.locator("#session-bar")).to_contain_text("Active")
    for n, (tif_label, tif) in enumerate(tifs):
        side_label, side = sides[n % len(sides)]
        type_label, order_type = types[n % len(types)]
        page.get_by_role("button", name="+ New Order").click()
        for group, label in [("#o-side-grp", side_label), ("#o-type-grp", type_label),
                             ("#o-tif-grp", tif_label)]:
            page.locator(group).get_by_role("button", name=label, exact=True).click()
        symbol = f"CODE{n}"
        page.locator("#o-sym").fill(symbol)
        page.locator("#o-qty").fill("10")
        if order_type in ("2", "4", "P"):
            page.locator("#o-px").fill("5.00")
        if order_type in ("3", "4"):
            page.locator("#o-stop").fill("4.50")
        if tif == "6":
            page.locator("#o-exp").fill("20991231")
        with page.expect_response(lambda r: r.url.endswith("/order") and r.status == 200):
            page.locator("#o-send-btn").click()
        case = f"{side_label} / {type_label} / {tif_label}"
        def pipes():
            return messages(page, acc, "D", "Received")
        wait_until(lambda: any(f"|55={symbol}|" in p for p in pipes()))
        pipe = next(p for p in pipes() if f"|55={symbol}|" in p)
        assert f"|54={side}|" in pipe and f"|40={order_type}|" in pipe, (case, pipe)
        assert (f"|59={tif}|" in pipe) if tif else ("|59=" not in pipe), (case, pipe)
    for pid in [init, acc]:
        page.request.post(f"{url}/api/sessions/{pid}/stop")


@journey
def check_token_login(directory):
    """A non-loopback bind asks for its token; a wrong token shows the server's reason; Lock
    hides the session data and the live link."""
    app = subprocess.Popen([binary, "--web", "--listen", "0.0.0.0:18444", "--data-dir", directory],
                           env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        banner = [app.stdout.readline() for _ in range(3)]
        token = next(line.split(": ")[1].strip() for line in banner
                     if line.startswith("Generated access token"))
        with urllib.request.urlopen(url + "/api/auth/status", timeout=3) as response:
            assert json.load(response)["auth_required"]
        with sync_playwright() as playwright:
            browser = playwright.chromium.launch(
                executable_path=shutil.which("google-chrome") or shutil.which("chromium")
            )
            page = browser.new_page()
            page.set_default_timeout(8000)
            page.goto(url)
            locked = lambda: (expect(page.locator("#auth-modal")).to_be_visible(),
                              expect(page.locator("#auth-modal .brand-mark.silicon-die")).to_be_visible(),
                              expect(page.locator("#conn-label")).to_have_text("Locked"),
                              expect(page.locator("#sse-dot")).to_have_class("dot"),
                              expect(page.locator("#profile-list")).to_be_hidden())
            locked()
            assert page.locator("#auth-modal .brand-mark.silicon-die").evaluate(
                "svg => svg.tagName.toLowerCase() === 'svg' && svg.querySelectorAll('.die-blk').length === 5 && svg.getBoundingClientRect().width > 0"
            )
            fav = page.request.get(url + "/favicon.svg")
            assert fav.status == 200 and "image/svg+xml" in fav.headers.get("content-type", "")
            page.locator("#auth-token-input").fill("wrong-token")
            page.locator("#auth-submit").click()
            expect(page.locator("#auth-err")).to_have_text("Invalid access token.")
            page.locator("#auth-token-input").fill(token)
            page.locator("#auth-submit").click()
            expect(page.locator("#auth-modal")).to_be_hidden()
            expect(page.locator("#conn-label")).to_have_text("Live SSE")
            assert page.request.post(url + "/api/profiles", data={
                "name": "Remote desk", "version": "FIX.4.4", "sender": "R1", "target": "B1",
                "role": "initiator", "heartbeat": 30, "address": "127.0.0.1:9876",
            }).ok
            page.evaluate("refresh()")
            expect(page.locator("#profile-list")).to_contain_text("Remote desk")
            page.get_by_role("button", name="Lock", exact=True).click()
            locked()
            assert page.request.get(url + "/api/snapshot").status == 401
            browser.close()
    finally:
        app.terminate()
        app.wait(timeout=5)


@journey
def check_theme(page):
    page.goto(url)
    select, root = page.locator("#theme-sel"), page.locator("html")

    def token(name):
        return page.evaluate(
            "(n) => getComputedStyle(document.documentElement).getPropertyValue(n).trim()",
            name,
        )

    favicon = page.locator('head link[rel="icon"]')
    expect(favicon).to_have_attribute("type", "image/svg+xml")
    expect(favicon).to_have_attribute("href", "/favicon.svg")
    fav_resp = page.request.get(url + "/favicon.svg")
    assert fav_resp.status == 200
    assert "image/svg+xml" in fav_resp.headers.get("content-type", "")
    assert "#081712" in fav_resp.text() and "#34C78B" in fav_resp.text()
    expect(page.locator(".brand-mark.silicon-die")).to_have_count(2)
    expect(page.locator(".brand .brand-mark.silicon-die")).to_be_visible()
    assert page.locator(".brand .brand-mark.silicon-die").evaluate(
        "svg => svg.tagName.toLowerCase() === 'svg' && svg.querySelectorAll('.die-blk').length === 5 && svg.getBoundingClientRect().width > 0"
    )

    expect(select.locator("option")).to_have_text(["Dark", "Light", "Meadow Jade"])
    expect(select).to_have_value("dark")
    assert token("--bg") == "#0c0e0f", token("--bg")
    theme = page.get_by_role("group", name="Theme")
    expect(theme.get_by_role("button")).to_have_text(["Dark", "Light", "Meadow Jade"])
    theme.get_by_role("button", name="Light").click()
    expect(theme.get_by_role("button", name="Light")).to_have_class("seg-btn active")
    expect(root).to_have_attribute("data-theme", "light")
    assert token("--bg") == "#f6f7f9", token("--bg")
    page.reload()
    expect(select).to_have_value("light")
    expect(root).to_have_attribute("data-theme", "light")
    assert token("--bg") == "#f6f7f9", token("--bg")

    theme.get_by_role("button", name="Meadow Jade").click()
    expect(theme.get_by_role("button", name="Meadow Jade")).to_have_class("seg-btn active")
    expect(root).to_have_attribute("data-theme", "meadow_jade")
    assert token("--bg") == "#07100c", token("--bg")
    assert token("--accent") == "#34c78b", token("--accent")
    assert token("--accent-bright") == "#5ce0a8", token("--accent-bright")
    assert token("--buy") != token("--accent")
    page.reload()
    expect(select).to_have_value("meadow_jade")
    expect(root).to_have_attribute("data-theme", "meadow_jade")
    assert token("--bg") == "#07100c", token("--bg")
    assert token("--accent") == "#34c78b", token("--accent")

    for removed in ["matrix", "matte_emerald"]:
        page.evaluate("(t) => localStorage.setItem('ft_theme', t)", removed)
        page.reload()
        expect(select).to_have_value("dark")
        assert token("--bg") == "#0c0e0f", token("--bg")


@journey
def check_layout(page):
    """Panels dock, divide both ways, survive a reload, and reset, with the mouse and the keyboard."""
    page.set_viewport_size({"width": 1440, "height": 900})
    page.goto(url)
    page.evaluate("localStorage.removeItem('ft_layout')")
    page.reload()
    page.locator("#nav-workstation").click()

    def order():
        return page.evaluate("""() => Object.fromEntries([...document.querySelectorAll('[data-region]')]
            .map((r) => [r.dataset.region, [...r.querySelectorAll('[data-panel]')].map((p) => p.dataset.panel)]))""")

    def box(selector):
        return page.evaluate(
            "(s) => { const r = document.querySelector(s).getBoundingClientRect();"
            " return {x: r.x, y: r.y, width: r.width, height: r.height}; }", selector)

    def panel(name):
        return box(f'[data-panel="{name}"]')

    def settled(name, side, expected):
        wait_until(lambda: abs(panel(name)[side] - expected) < 2)

    def middle(selector):
        b = box(selector)
        return b["x"] + b["width"] / 2, b["y"] + b["height"] / 2

    def drag(selector, x, y, drop=True):
        page.mouse.move(*middle(selector))
        page.mouse.down()
        page.mouse.move(x, y, steps=8)
        if drop:
            page.mouse.up()

    def grip(name):
        return f'[data-panel="{name}"] .grip'

    def stored():
        return page.evaluate("localStorage.getItem('ft_layout')")

    def fills(scrolls=False):
        """The panels of each region use its full height, and none leaves the window. A region that
        is too short for its panels scrolls."""
        page.wait_for_timeout(250)
        for region, names in order().items():
            if not names:
                continue
            area, last = box(f'[data-region="{region}"]'), panel(names[-1])
            assert scrolls or abs(area["y"] + area["height"] - last["y"] - last["height"]) < 2, (region, area, last)
            for name in names:
                p, view = panel(name), page.viewport_size
                assert p["x"] >= 0 and p["x"] + p["width"] <= view["width"], (name, p)
                assert scrolls or p["y"] >= 0 and p["y"] + p["height"] <= view["height"], (name, p)

    default = {"left": ["sessions"], "center": ["orders", "timeline"], "right": ["inspector"],
               "bottom": []}
    assert order() == default, order()
    sizes = {name: panel(name) for name in ["sessions", "orders", "timeline", "inspector"]}

    # Escape cancels a drag. The preview shows the place that the drop then gives.
    drag(grip("inspector"), 700, 885, drop=False)
    expect(page.locator(".dock-target.on")).to_have_count(1)
    page.keyboard.press("Escape")
    page.mouse.up()
    expect(page.locator(".dock-target")).to_have_count(0)
    expect(page.locator("#dock-menu")).to_be_hidden()
    assert order() == default and stored() is None, (order(), stored())
    drag(grip("inspector"), 700, 885, drop=False)
    page.wait_for_timeout(200)
    preview = box(".dock-target")
    page.mouse.up()
    assert order() == {**default, "right": [], "bottom": ["inspector"]}, order()
    for side in ["x", "y", "width", "height"]:
        settled("inspector", side, preview[side])
    assert panel("inspector")["width"] > 1400, panel("inspector")

    # Both resize directions, then a reload.
    before = {"sessions": panel("sessions"), "inspector": panel("inspector")}
    x, y = middle('[data-divider="left"]')
    drag('[data-divider="left"]', x + 100, y)
    settled("sessions", "width", before["sessions"]["width"] + 100)
    x, y = middle('[data-divider="bottom"]')
    drag('[data-divider="bottom"]', x, y - 60)
    settled("inspector", "height", before["inspector"]["height"] + 60)
    split = page.get_by_role("separator", name="Resize Orders and Timeline")
    top = panel("orders")["height"]
    split.focus()
    page.keyboard.press("ArrowDown")
    settled("orders", "height", top + 16)
    side = panel("sessions")["width"]
    page.get_by_role("separator", name="Resize left column").focus()
    page.keyboard.press("ArrowLeft")
    settled("sessions", "width", side - 16)
    kept = {name: panel(name) for name in sizes}
    page.reload()
    assert order()["bottom"] == ["inspector"], order()
    for name, was in kept.items():
        for key, value in was.items():
            settled(name, key, value)

    # A small window shows smaller panels but keeps the stored sizes.
    page.set_viewport_size({"width": 1024, "height": 640})
    fills(scrolls=True)
    page.set_viewport_size({"width": 1440, "height": 900})
    settled("sessions", "width", kept["sessions"]["width"])

    # The menu makes the same moves from the keyboard. Center keeps its last panel.
    page.get_by_role("button", name="Arrange Orders").focus()
    page.keyboard.press("Enter")
    page.get_by_role("menuitem", name="Right column").press("Enter")
    assert order()["right"] == ["orders"], order()
    fills()
    expect(page.get_by_role("button", name="Arrange Orders")).to_be_focused()
    page.get_by_role("button", name="Arrange Timeline").click()
    menu = page.get_by_role("menu", name="Arrange Timeline")
    expect(menu.get_by_role("menuitem", name="Bottom row")).to_be_disabled()
    page.keyboard.press("Escape")
    expect(menu).to_be_hidden()
    expected = order()
    drag(grip("timeline"), *middle('[data-panel="sessions"]'))
    assert order() == expected, order()

    # A side column of tables next to the inspector needs the widest page that still docks.
    page.evaluate("""localStorage.setItem('ft_layout', JSON.stringify({
        left: [['sessions', 0.2], ['orders', 0.1]], center: [['timeline', 0.3]],
        right: [['inspector', 0.4]], size: {left: 700, right: 700}}))""")
    page.set_viewport_size({"width": 1016, "height": 900})
    page.reload()
    expect(page.locator(grip("inspector"))).to_be_visible()
    fills()
    page.set_viewport_size({"width": 1015, "height": 900})
    expect(page.locator(grip("inspector"))).to_be_hidden()

    # In a squeezed Conformance view, a divider goes the way of the pointer.
    page.evaluate("""localStorage.setItem('ft_layout',
        JSON.stringify({size: {sources: 400, evidence: 700}}))""")
    page.set_viewport_size({"width": 1000, "height": 900})
    page.reload()
    page.locator("#nav-tests").click()
    for name, by in [("sources", 30), ("sources", -10), ("sources", 6), ("evidence", 10)]:
        start, other = (box(f'[data-split="{n}"]')["width"] for n in ["sources", "evidence"])
        x, y = middle(f'[data-divider="{name}"]')
        drag(f'[data-divider="{name}"]', x + by, y)
        now, after = (box(f'[data-split="{n}"]')["width"] for n in ["sources", "evidence"])
        moved = {("sources", 30): (0, 0), ("evidence", 10): (0, -10)}.get((name, by), (by, 0))
        assert abs(now - start - moved[0]) < 2, (name, by, start, now)
        assert abs(after - other - moved[1]) < 2, (name, by, other, after)
    page.locator("#nav-workstation").click()
    page.set_viewport_size({"width": 1440, "height": 900})
    page.get_by_role("button", name="Reset layout").click()

    # Load and Conformance: dividers only. Reset layout keeps the theme.
    theme = page.get_by_role("group", name="Theme")
    theme.get_by_role("button", name="Light").click()
    for nav, name in [("load", "setup"), ("tests", "sources"), ("tests", "evidence")]:
        page.locator(f"#nav-{nav}").click()
        start = box(f'[data-split="{name}"]')["width"]
        x, y = middle(f'[data-divider="{name}"]')
        drag(f'[data-divider="{name}"]', x + (-40 if name == "evidence" else 40), y)
        now = box(f'[data-split="{name}"]')["width"]
        assert abs(now - start - 40) < 2, (name, start, now)
    page.locator("#nav-workstation").click()
    page.get_by_role("button", name="Reset layout").click()
    assert order() == default, order()
    for name, was in sizes.items():
        for key, value in was.items():
            settled(name, key, value)
    expect(page.locator("html")).to_have_attribute("data-theme", "light")
    theme.get_by_role("button", name="Dark").click()

    # Damaged storage gives every panel exactly one place.
    for damaged in ["{", "null", "[1]", '{"left":["x"],"center":"y","size":{"left":"wide"}}',
                    '{"left":[["sessions",1],["sessions",2],["timeline",-4]],"center":[["orders",1]]}',
                    '{"left":[["sessions",1],["orders",1],["timeline",1],["inspector",1]]}']:
        page.evaluate("(text) => localStorage.setItem('ft_layout', text)", damaged)
        page.reload()
        placed = order()
        assert sorted(sum(placed.values(), [])) == sorted(sizes), (damaged, placed)
        assert placed["center"], (damaged, placed)
    page.evaluate("localStorage.removeItem('ft_layout')")

    # Too narrow for columns: the panels stack, and nothing scrolls sideways.
    page.set_viewport_size({"width": 700, "height": 900})
    page.reload()
    expect(page.locator(grip("inspector"))).to_be_hidden()
    boxes = [panel(name) for name in ["sessions", "orders", "timeline", "inspector"]]
    assert all(a["y"] + a["height"] <= b["y"] for a, b in zip(boxes, boxes[1:])), boxes
    assert page.evaluate("document.documentElement.scrollWidth - innerWidth") <= 0
    page.mouse.move(*middle('[data-panel="orders"] .grip-title'))
    page.mouse.down()
    page.mouse.move(350, 300, steps=8)
    expect(page.locator(".drag-tag")).to_have_count(0)
    page.mouse.up()
    assert stored() is None and order() == default, (stored(), order())
    page.set_viewport_size({"width": 1280, "height": 720})


def load_run(page, name, fields):
    """Fills a short Count in Duration run, starts it, and waits for its report."""
    page.locator("#lt-name").fill(name)
    page.locator("#lt-sched-type").select_option("count_in_duration")
    values = {"count": 20, "duration": 0.2, "warmup": 0, "drain": 2, "sla-p99": 2000000,
              "sla-rate": "", "sla-rej": "", "sla-unacked": 0, **fields}
    for field, value in values.items():
        page.locator("#lt-" + field).fill(str(value))
    page.locator("#lt-start").click()
    expect(page.locator("#lt-report-body strong").first).to_have_text(name, timeout=10000)
    expect(page.locator("#lt-start")).to_be_visible()


@journey
def check_chart_comparison(page):
    """Inspect a warmup-only run beside a measured run, share it, and reopen the export."""
    chart = page.locator("#benchmark-charts")
    expect(chart.locator("#detail")).to_contain_text("Baseline")
    for view in ["Heatmap", "Latency vs rate", "Percentile curve", "Regression", "Timeline"]:
        chart.get_by_role("button", name=view, exact=True).click()
        expect(chart.locator("#plot")).to_have_attribute("aria-label", re.compile("^" + view))
    chart.locator("#quantile").select_option("99.9")
    chart.locator("#bucket").select_option("5")
    chart.locator("#runs button").first.click()
    expect(chart.locator("#detail tbody tr")).to_have_count(1)
    assert "show=2" in page.url
    reopened = page.context.browser.new_page()
    reopened.goto(page.url)
    other = reopened.locator("#benchmark-charts")
    expect(other.locator("#quantile")).to_have_value("99.9")
    expect(other.locator("#bucket")).to_have_value("5")
    expect(other.locator("#detail tbody tr")).to_have_count(1)
    expect(other.locator("#detail")).to_contain_text("Baseline")
    for button in ["svg", "png", "csv", "raw", "save"]:
        with page.expect_download() as download:
            chart.locator("#" + button).click()
        path = download.value.path()
        data = path.read_bytes()
        if button == "svg":
            assert b"<svg" in data and b"var(--" not in data
        elif button == "png":
            assert data.startswith(b"\x89PNG")
        elif button == "csv":
            assert b"latency_ns" in data and b",20,20,0," in data
        elif button == "raw":
            rows = json.loads(data)["runs"][0]["workers"][0]["intervals_ns"]
            assert sum(n for bins in rows.values() for _, n in bins) == 20
        else:
            with tempfile.TemporaryDirectory() as folder:
                html = Path(folder, "offline.html")
                html.write_bytes(data)
                reopened.goto(html.as_uri())
                expect(reopened.locator("#quantile")).to_have_value("99.9")
                expect(reopened.locator("#detail tbody tr")).to_have_count(1)
                expect(reopened.locator("#detail")).to_contain_text("Baseline")
    check_pooled_nodes(page, reopened)
    reopened.close()


def check_pooled_nodes(page, reopened):
    """Combine unequal generator volumes and verify the rank across time and workers."""
    def node(key, bins):
        report = {
            "id": f"run-123-{key}", "series_origin_ms": 123, "series_secs": 2,
            "config": {"dma": False, "warmup_secs": 0, "schedule": {"type": "max_burst"}},
            "time_series": [{"second": t, "tx_orders": counts[0][1], "rx_rejects": 0,
                             "inflight": 0} for t, counts in enumerate(bins)],
        }
        data = {"version": 2, "run_id": report["id"], "initiators": [{
            "profile_id": key, "intervals_ns": {"ack_service": dict(enumerate(bins))},
        }]}
        return {"name": f"node-{key}.json", "mimeType": "application/json",
                "buffer": json.dumps({"report": report, "measurements": data}).encode()}

    fast = node(1, [[[420, 50000]], [[2400000, 3]]])
    slow = node(2, [[[2400000, 3]], [[2400000, 3]]])
    files = page.locator("#benchmark-charts #files")
    files.set_input_files([fast, fast])
    expect(page.locator("#benchmark-charts #status")).to_contain_text("Duplicate")
    with page.expect_download() as download:
        files.set_input_files([fast, slow])
    with tempfile.TemporaryDirectory() as folder:
        html = Path(folder, "pooled.html")
        html.write_bytes(download.value.path().read_bytes())
        reopened.goto(html.as_uri())
        expect(reopened.locator("#detail")).to_contain_text("50,003")
        reopened.locator("#plot").press("ArrowRight")
        expect(reopened.locator("#detail")).to_contain_text("2.4000 ms")
        expect(reopened.locator("#detail")).to_contain_text("Low sample count")
        reopened.locator("#bucket").select_option("2")
        expect(reopened.locator("#detail")).to_contain_text("50,009")
        expect(reopened.locator("#detail")).to_contain_text("420 ns")
        reopened.get_by_role("button", name="Heatmap").click()
        with reopened.expect_download() as download:
            reopened.locator("#csv").click()
        cells = download.value.path().read_text().splitlines()
        assert cells[0].endswith("upper_exclusive_ns,samples")
        assert sum(int(row.split(",")[-1]) for row in cells[1:]) == 50009


@journey
def check_load_studio(page):
    """Presets, the one validation rule, the SLA verdict, baselines, downloads, Stop and Abort."""
    page.locator("#nav-load").click()
    presets = page.locator("#lt-preset-sel")
    page.once("dialog", lambda dialog: dialog.accept("Journey preset"))
    page.locator("#lt-preset-save").click()
    saved = presets.locator("option", has_text="Journey preset")
    expect(saved).to_have_count(1)
    presets.select_option(value=saved.get_attribute("value"))
    page.locator("#lt-preset-del").click()
    expect(saved).to_have_count(0)

    page.locator("#lt-loopback").click()
    expect(page.locator("#lt-start")).to_be_enabled()
    page.locator("summary", has_text="Optional SLA Pass/Fail Thresholds").click()
    page.locator("#lt-dma").uncheck()
    page.locator("#lt-keep-connected").uncheck()
    page.locator("#lt-rep-pct").fill("0")
    page.locator("#lt-cxl-pct").fill("0")
    # The page sends what was typed; the server answers with the CLI rule or the field name.
    toast = page.locator("#toast")
    for field, value, message in [("count", "0", "Order count must be > 0"),
                                  ("rep-pct", "150", "Replace % and Cancel % must be between 0 and 100."),
                                  ("sla-p99", "0.001", "sla.max_p99_ack_us")]:
        page.locator("#lt-sched-type").select_option("count_in_duration")
        for name, good in [("count", "20"), ("rep-pct", "0"), ("sla-p99", "")]:
            page.locator("#lt-" + name).fill(good)
        page.locator("#lt-" + field).fill(value)
        page.locator("#lt-start").click()
        expect(toast).to_contain_text(message)
        assert not page.request.get(url + "/api/load/status").json()["running"]
    page.locator("#lt-rep-pct").fill("0")

    status = page.locator("#lt-report-body .pill").first
    sla = page.locator("#lt-report-body tr").filter(has_text="End-to-end p99 Ack Latency")
    load_run(page, "Journey A", {})
    expect(status).to_have_text(re.compile("^(Passed|Completed with Warnings)$"))
    expect(page.locator("#lt-report-body")).to_contain_text("SLA Verification")
    expect(sla).to_contain_text("PASS")
    # All orders go out in warmup: the set p99 limit has no samples, so the run fails.
    load_run(page, "Journey B", {"warmup": 30})
    expect(status).to_have_text("SLA Failed")
    expect(sla).to_contain_text("No samples")
    expect(sla).to_contain_text("FAIL")

    base = page.locator("#lt-base-sel")
    run_a = base.locator("option", has_text="Journey A")
    expect(run_a).to_have_count(1)
    base.select_option(value=run_a.get_attribute("value"))
    expect(page.locator("#lt-report-body")).to_contain_text("vs base")
    expect(page.locator("#lt-report-body")).to_contain_text("Same Test System and Workload")
    check_chart_comparison(page)
    # Another schedule is a different workload: no baseline choice and no progress card.
    load_run(page, "Journey C", {"count": 40})
    expect(base.locator("option")).to_have_count(1)
    expect(page.locator("#lt-report-body")).not_to_contain_text("Benchmark Progress")
    expect(page.locator("#lt-report-body")).not_to_contain_text("vs base")

    for button, check in [("html", lambda data: b"Journey C" in data),
                          ("json", lambda data: json.loads(data)["name"] == "Journey C"),
                          ("csv", lambda data: data.startswith(b"# FIXTester Benchmark Report\n"
                                                              b"# Name,Journey C\n# Status,"))]:
        with page.expect_download() as download:
            page.locator("#lt-dl-" + button).click()
        assert check(download.value.path().read_bytes()), button
    page.locator("#lt-del-rep").click()
    expect(toast).to_contain_text("Report deleted.")
    expect(page.locator("#lt-rep-sel option", has_text="Journey C")).to_have_count(0)
    names = [r["name"] for r in page.request.get(url + "/api/load/reports").json()]
    assert "Journey C" not in names and "Journey A" in names, names

    phase = page.locator("#lt-phase-pill")
    for button, name, expected, ended in [("#lt-stop", "Journey stop", "^(Passed|Completed with Warnings)$", "Complete"),
                                          ("#lt-abort", "Journey abort", "^Aborted$", "Aborted")]:
        page.locator("#lt-name").fill(name)
        page.locator("#lt-count").fill("1500")
        page.locator("#lt-duration").fill("30")
        page.locator("#lt-warmup").fill("0")
        page.locator("#lt-start").click()
        expect(page.locator(button)).to_be_visible()
        wait_until(lambda: page.request.get(url + "/api/load/status").json()["orders_sent"] > 0)
        page.locator(button).click()
        expect(page.locator("#lt-report-body strong").first).to_have_text(name, timeout=10000)
        expect(status).to_have_text(re.compile(expected))
        expect(phase).to_have_text(ended)

    for role in ["init", "acc"]:
        pid = page.locator(f"#lt-{role}-list input").get_attribute("data-lt-prof")
        assert page.request.delete(f"{url}/api/profiles/{pid}").ok


def recording_with_flows(page, log, flows):
    """Imports a raw log in FIX Conformance, saves it as JSONL, and sets each message flow."""
    page.locator("#ct-file").set_input_files({"name": "m.log", "mimeType": "text/plain", "buffer": log})
    expect(page.locator("#ct-status")).to_have_text("Imported offline")
    with page.expect_download() as download:
        page.locator("#ct-save").click()
    lines = download.value.path().read_text().splitlines()
    events = [json.loads(line) for line in lines[1:]]
    for event, flow in zip(events, flows):
        event["kind"]["Message"]["flow"] = flow
    return "\n".join([lines[0], *map(json.dumps, events)]).encode()


@journey
def check_conformance_tools(page):
    """Severity, direction and type filters, Analyze history from the Workstation, and an OMS run."""
    page.get_by_role("button", name="FIX Conformance").click()
    data = recording_with_flows(page, b"35=D|54=Z|38=ABC|\n35=0|100=XLON|", ["Sent", "Received"])
    page.locator("#ct-file").set_input_files({"name": "m.jsonl", "mimeType": "text/plain", "buffer": data})
    expect(page.locator("#ct-status")).to_have_text("Imported offline")
    page.locator("#ct-tabs [data-tab=findings]").click()
    heads = page.locator(".problem-head")
    chip = lambda key, value: page.locator(f'#ct-list [data-filter={key}][data-value="{value}"]')
    texts = lambda: [" ".join(t.split()) for t in heads.all_text_contents()]
    def shown(count, *parts):
        expect(heads).to_have_count(count)
        assert all(all(p in t for p in parts) for t in texts()), texts()

    chip("sev", "MustFix").click()
    shown(5, "Must fix")
    chip("dir", "Sent").click()
    shown(2, "Must fix", "We sent", "NewOrderSingle (35=D)")
    chip("dir", "Received").click()
    shown(3, "Must fix", "Peer sent")
    expect(heads.filter(has_text="ExDestination (100) is not allowed in Heartbeat")).to_have_count(1)
    chip("dir", "all").click()
    page.locator("#ct-list [data-filter=kind]").filter(has_text="NewOrderSingle").click()
    shown(2, "Must fix", "NewOrderSingle (35=D)")
    chip("sev", "CouldNotCheck").click()
    shown(12, "Could not check", "NewOrderSingle (35=D)")
    chip("kind", "all").click()
    chip("sev", "all").click()
    page.locator("#ct-clear").click()

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(4)
        pid = page.request.post(url + "/api/profiles", data={
            "name": "History probe", "version": "FIX.4.4", "sender": "HISTORY",
            "target": "PEER", "role": "initiator", "heartbeat": 30,
            "address": f"127.0.0.1:{listener.getsockname()[1]}",
        }).json()["id"]
        post_retry(page, f"/api/sessions/{pid}/start", {"auto_match_once": False})
        stream, _ = listener.accept()
        with stream:
            stream.settimeout(3)
            assert b"35=A" in read_frame(stream)
            stream.sendall(peer_frame(f"35=A|49=PEER|56=HISTORY|34=1|52={peer_now()}|98=0|108=30|"))
            stream.sendall(peer_frame(f"35=0|49=PEER|56=HISTORY|34=2|52={peer_now()}|100=XLON|"))
            wait_until(lambda: len(snapshot(page, pid)["entries"]) >= 3)
            page.locator("#nav-workstation").click()
            page.locator(f'#profile-list .profile-card[data-pid="{pid}"]').click()
            page.locator("#f-more").click()
            page.locator("#tests-history").click()
            expect(page.locator("#nav-tests")).to_have_attribute("aria-current", "page")
            page.locator("#ct-tabs [data-tab=findings]").click()
            expect(heads.filter(has_text="ExDestination (100) is not allowed in Heartbeat")).to_have_count(1)
            post_retry(page, f"/api/sessions/{pid}/stop", {})
    page.locator("#ct-clear").click()

    pair = page.request.post(url + "/api/load/loopback").json()
    for pid in [pair["acceptor_id"], pair["initiator_id"]]:
        post_retry(page, f"/api/sessions/{pid}/start", {"auto_match_once": False})
    wait_until(lambda: all(p["active"] for p in page.request.get(url + "/api/snapshot").json()["profiles"]
                           if p["id"] in pair.values()))
    if page.locator("#ct-oms").get_attribute("open") is None:
        page.locator("#ct-oms > summary").click()
    page.locator("#ct-oms-client").select_option(str(pair["initiator_id"]))
    page.locator("#ct-oms-venue").select_option(str(pair["acceptor_id"]))
    case = page.locator("#ct-oms-case option").nth(1)
    page.locator("#ct-oms-case").select_option(case.get_attribute("value"))
    post_retry(page, "/api/load/globals", {"label": "Shared", "symbols": "ACME,IBM", "customer": "DEFAULT,SECOND",
                                           "additional_tags": "453=1;448=DESK;447=D;452=3", "make_default": True})
    page.locator("#ct-oms-default").click()
    expect(page.locator("#ct-oms-profile")).to_have_value("Shared")
    expect(page.locator("#ct-oms-layer-account")).to_be_hidden()
    for part in ["55=ACME|", "453=1|448=DESK|447=D|452=3|"]:
        expect(page.locator("#ct-oms-preview")).to_contain_text(part)
    page.locator("#ct-oms-tags").fill("109=CLIENT")
    expect(page.locator("#ct-oms-preview")).to_contain_text("|109=CLIENT|")
    page.locator("#ct-oms-system-allowed").fill("9001, 0")
    expect(page.locator("#ct-oms-error")).to_contain_text("entry 2")
    page.locator("#ct-oms-clear-allowed").click()
    page.locator("#ct-oms-system-allowed").fill("D:109")
    expect(page.locator("#ct-oms-preview")).to_contain_text("|109=CLIENT|")
    page.locator("#ct-oms-check").click()
    expect(page.locator("#ct-oms-results pre")).to_contain_text("|109=CLIENT|", timeout=15000)
    expect(page.locator("#ct-overview")).to_contain_text("D:109")
    page.locator("#ct-oms-clear-tags").click()
    expect(page.locator("#ct-oms-preview")).to_contain_text("|448=DEFAULT|")
    page.locator("#ct-oms-default").click()
    expect(page.locator("#ct-oms-preview")).to_contain_text("|448=DESK|")
    expect(page.locator("#ct-oms-system-allowed")).to_have_value("")
    page.locator("#ct-oms-check").click()
    expect(page.locator("#ct-oms-summary")).to_contain_text("Setup check · ready.", timeout=15000)
    expect(page.locator("#ct-oms-results pre")).to_contain_text("|448=DESK|")
    expect(page.locator("#ct-oms-results pre")).not_to_contain_text("|448=DEFAULT|")
    page.locator("#ct-oms-advanced > summary").click()
    page.locator("#ct-oms-layer-account").fill("ACC-ALL")
    page.locator("#ct-oms-level").select_option(":entry")
    page.locator("#ct-oms-layer-client_tags").fill("9001=GROUP")
    page.locator("#ct-oms-level").select_option(case.get_attribute("value"))
    expect(page.locator("#ct-oms-layer-account")).to_have_attribute("placeholder", "ACC-ALL")
    expect(page.locator("#ct-oms-layer-client_tags")).to_have_attribute("placeholder", "453=1;448=DESK;447=D;452=3;9001=GROUP")
    page.locator("#ct-oms-layer-side").select_option("2")
    page.locator("#ct-oms-label").fill("Regression")
    with page.expect_response("**/api/load/globals"):
        page.locator("#ct-oms-save").click()
    expect(page.locator("#ct-oms-profile")).to_have_value("Regression")
    with page.expect_download() as download:
        page.locator("#ct-oms-export").click()
    exported = download.value.path().read_bytes()
    assert json.loads(exported)["suite"]["groups"] == {"entry": {"client_tags": "9001=GROUP"}}, exported
    page.locator("#ct-oms-profile").select_option("")
    expect(page.locator("#ct-oms-layer-account")).to_have_value("")
    page.locator("#ct-oms-file").set_input_files(
        {"name": "p.json", "mimeType": "application/json", "buffer": exported.replace(b"GROUP", b"FILE")})
    expect(page.locator("#ct-oms-layer-account")).to_have_value("ACC-ALL")
    expect(page.locator("#ct-oms-label")).to_have_value("Regression")
    expect(page.locator("#ct-oms-preview")).to_contain_text("|9001=FILE|")
    page.locator("#ct-oms-check").click()
    expect(page.locator("#ct-oms-summary")).to_contain_text("Setup check · ready.", timeout=15000)
    expect(page.locator("#ct-oms-results pre")).to_contain_text("|9001=FILE|")
    expect(page.locator("#ct-oms-run")).to_be_enabled()
    page.locator("#ct-oms-run").click()
    expect(page.locator("#ct-oms-summary")).not_to_contain_text("Setup check", timeout=15000)
    expect(page.locator("#ct-oms-summary")).to_contain_text("1 pass · 0 fail", timeout=15000)
    for part in ["|1=ACC-ALL|", "|54=2|", "|9001=FILE|"]:
        expect(page.locator("#ct-oms-results pre")).to_contain_text(part)
    expect(page.locator("#ct-oms-results")).to_contain_text(case.text_content())
    expect(page.locator("#ct-oms-results pre")).to_contain_text("35=D")
    expect(page.locator("#ct-overview")).to_contain_text("OmsSuite · FIX.4.4")
    page.locator("#ct-oms-together").fill("3")
    page.locator("#ct-oms-seed").fill("7")
    page.locator("#ct-oms-run").click()
    expect(page.locator("#ct-oms-summary")).to_contain_text(
        "3 orders at a time, seed 7 · 3 pass · 0 fail", timeout=15000)
    page.locator("#ct-oms-together").fill("")
    page.locator("#ct-oms-run").click()
    expect(page.locator(".toast")).to_contain_text("A seed needs 2 or more orders")
    page.locator("#ct-oms-seed").fill("")
    # An outage test needs an OMS, and this server has no token. Both refusals reach the person.
    page.locator("#ct-oms-outage").select_option("restart_command")
    page.locator("#ct-oms summary", has_text="System under test").click()
    page.locator("#ct-oms-system-restart_command").fill("restart-oms")
    expect(page.locator("#ct-oms-command")).to_have_text("Runs on the FIXTester computer: restart-oms")
    page.locator("#ct-oms-run").click()
    expect(page.locator(".toast")).to_contain_text("a web server with an access token")
    page.locator("#ct-oms-outage").select_option("client")
    page.locator("#ct-oms-run").click()
    expect(page.locator(".toast")).to_contain_text("An outage test has its own orders")
    page.locator("#ct-oms-outage").select_option("")
    expect(page.locator("#ct-oms-command")).to_have_text("")
    page.locator("#nav-workstation").click()
    page.locator("#f-more").click()
    page.locator("#tests-dma-history").click()
    expect(page.locator("#ct-overview")).to_contain_text("DmaHistory · FIX.4.4")
    expect(page.locator("#ct-status")).to_have_text("Saved DMA history · offline")
    for pid in pair.values():
        post_retry(page, f"/api/sessions/{pid}/stop", {})


@journey
def check_session_faults(page):
    """Preview, then run, against a Workstation acceptor of the same server."""
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        address = f"127.0.0.1:{probe.getsockname()[1]}"
    ids = []
    for name, role, sender, target in [
        ("Fault peer", "acceptor", "VENUE", "FAULTS"), ("Fault client", "initiator", "FAULTS", "VENUE"),
    ]:
        ids.append(page.request.post(url + "/api/profiles", data={
            "name": name, "version": "FIX.4.4", "sender": sender, "target": target,
            "role": role, "heartbeat": 30, "address": address,
        }).json()["id"])
    peer, client = ids
    post_retry(page, f"/api/sessions/{peer}/start", {"auto_match_once": False})
    page.get_by_role("button", name="FIX Conformance").click()
    page.locator("#ct-profile").select_option(str(peer))
    if page.locator("#ct-faults").get_attribute("open") is None:
        page.locator("#ct-faults summary").first.click()
    # An acceptor profile plays the venue. It has no credentials to send.
    refuse = page.locator('#ct-faults-case option[value="logon_refused"]')
    expect(refuse).to_have_count(1)
    expect(page.locator("#ct-faults-login")).to_be_hidden()
    page.locator("#ct-profile").select_option(str(client))
    expect(refuse).to_have_count(0)
    expect(page.locator("#ct-faults-login")).to_be_visible()
    page.locator("#ct-faults-preview").click()
    expect(page.locator("#ct-faults-plan")).to_contain_text("All safe scenarios (3)")
    page.locator("#ct-faults-case").select_option("unknown_tag")
    expect(page.locator("#ct-faults-run")).to_be_hidden()
    page.locator("#ct-faults-preview").click()
    expect(page.locator("#ct-faults-plan")).to_contain_text("DISRUPTIVE · dedicated test session only")
    page.locator("#ct-faults-run").click()
    expect(page.locator("#ct-faults-summary")).to_contain_text("0 pass · 1 fail", timeout=15000)
    page.locator("#ct-faults-results summary").first.click()
    expect(page.locator("#ct-faults-results pre")).to_contain_text("35=1")
    expect(page.locator("#ct-overview")).to_contain_text("SessionFaults · FIX.4.4")
    page.locator("#ct-tabs [data-tab=findings]").click()
    expect(page.locator(".problem-head").filter(has_text="Session fault · Tag that FIX does not define · failed")).to_have_count(1)
    post_retry(page, f"/api/sessions/{peer}/stop", {})
    page.locator("#ct-clear").click()
    expect(page.locator("#ct-faults-results")).to_be_empty()


@journey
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
            check_load_studio(page)
            check_counterparty(page)
            check_conformance_tools(page)
            check_session_faults(page)
            check_basic_trading_journey(page)
            check_main_flow_clicks(page)
            check_session_controls(page)
            check_blotter_bulk(page)
            check_timeline_filters(page)
            check_ticket_codes(page)
            check_venue_dictionary(page)
            check_theme(page)
            check_layout(page)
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


@journey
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
    print("Verified web controls, charts, blotter bulk actions, themes, session ownership, logs, "
          "and SSE shutdown.")
with tempfile.TemporaryDirectory() as directory:
    check_token_login(directory)
    print("Verified token login, logout, and a non-loopback bind.")
with tempfile.TemporaryDirectory() as directory:
    check_package(Path(directory))
    print("Verified Linux launch, authentication, normal shutdown, and forced exit.")
