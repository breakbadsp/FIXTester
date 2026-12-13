"""Reconcile saved MEX benchmark evidence and write the repeat summary and chart."""

import argparse
import collections
import csv
import json
import math
from pathlib import Path
import statistics

from run import check
from native import summarize as summarize_native


def summarize(directory):
    groups = {}
    seen = set()
    for line in (directory / "runs.jsonl").read_text().splitlines():
        saved = json.loads(line)
        if saved["run"] in seen:
            raise ValueError(f"Duplicate run ID: {saved['run']}")
        seen.add(saved["run"])
        path = directory / saved["run"]
        if saved.get("valid") is False:
            groups.setdefault(saved["target"], []).append((saved, None))
            continue
        report = json.loads((path / "report.json").read_text())
        adapter = json.loads((path / "adapter.json").read_text())
        schedule = report["config"]["schedule"]
        target = schedule.get("rate_per_sec", 0)
        expected = round(target * schedule["duration_secs"]) if schedule["type"] == "target_rate" else schedule["count"]
        if type(target) is not int or type(expected) is not int or target != saved["target"] or expected != saved["expected"]:
            raise ValueError("Saved schedule does not match report configuration")
        if saved["sent"] != report["funnel"]["orders_sent"] or saved["acked"] != report["funnel"]["acked"]:
            raise ValueError("Saved order counts do not match report")
        for key in ("service_p50_us", "service_p99_us", "corrected_p99_us", "corrected_max_us", "pacing_slips", "backpressure"):
            if type(saved[key]) not in (int, float) or not math.isfinite(saved[key]) or saved[key] < 0:
                raise ValueError(f"Invalid numeric field {key}")
        if type(saved["orders_per_sec"]) not in (int, float) or not math.isfinite(saved["orders_per_sec"]) or saved["orders_per_sec"] <= 0:
            raise ValueError("Invalid throughput")
        if saved["pacing_slips"] != sum(session["pacing_slips"] for session in report["sessions"]) or saved["backpressure"] != sum(session["backpressure_events"] for session in report["sessions"]):
            raise ValueError("Saved session counts do not match report")
        check(report, adapter, saved["expected"])
        if not (report["sustained_orders_per_sec"] == saved["orders_per_sec"]):
            raise ValueError('Check failed: report["sustained_orders_per_sec"] == saved["orders_per_sec"]')
        if not (report["ack_service"]["p50_us"] == saved["service_p50_us"]):
            raise ValueError('Check failed: report["ack_service"]["p50_us"] == saved["service_p50_us"]')
        if not (report["ack_service"]["p99_us"] == saved["service_p99_us"]):
            raise ValueError('Check failed: report["ack_service"]["p99_us"] == saved["service_p99_us"]')
        if not (report["ack_corrected"]["p99_us"] == saved["corrected_p99_us"]):
            raise ValueError('Check failed: report["ack_corrected"]["p99_us"] == saved["corrected_p99_us"]')
        if not (report["ack_corrected"]["max_us"] == saved["corrected_max_us"]):
            raise ValueError('Check failed: report["ack_corrected"]["max_us"] == saved["corrected_max_us"]')
        if not (len(report["sessions"]) == 1 and not report["config"]["acceptor_profile_ids"]):
            raise ValueError('Check failed: len(report["sessions"]) == 1 and not report["config"]["acceptor_profile_ids"]')
        groups.setdefault(saved["target"], []).append((saved, report))
    rows = []
    for target, attempts in sorted(groups.items(), key=lambda item: (item[0] == 0, item[0])):
        runs = [(saved, report) for saved, report in attempts if saved.get("valid", True)]
        if not runs:
            rows.append(dict(target_orders_per_sec=target, repeats=0, attempts=len(attempts),
                             failures=len(attempts), orders=0))
            continue
        median = lambda key: statistics.median(saved[key] for saved, _ in runs)
        row = dict(
            target_orders_per_sec=target, repeats=len(runs), attempts=len(attempts),
            failures=len(attempts) - len(runs),
            orders=sum(saved["sent"] for saved, _ in runs),
            median_orders_per_sec=median("orders_per_sec"),
            min_orders_per_sec=min(saved["orders_per_sec"] for saved, _ in runs),
            max_orders_per_sec=max(saved["orders_per_sec"] for saved, _ in runs),
            median_service_p50_us=median("service_p50_us"),
            median_service_p99_us=median("service_p99_us"),
            median_corrected_p99_us=median("corrected_p99_us"),
            min_corrected_p99_us=min(saved["corrected_p99_us"] for saved, _ in runs),
            max_corrected_p99_us=max(saved["corrected_p99_us"] for saved, _ in runs),
            median_service_p99_9_us=statistics.median(report["ack_service"]["p99_9_us"] for _, report in runs),
            maximum_corrected_us=max(saved["corrected_max_us"] for saved, _ in runs),
            pacing_slips=sum(saved["pacing_slips"] for saved, _ in runs),
            backpressure_events=sum(saved["backpressure"] for saved, _ in runs),
            rejects=sum(report["funnel"]["rejected"] for _, report in runs),
            missing=sum(report["funnel"]["unacked_or_orphan"] for _, report in runs),
        )
        rows.append(row)
    return rows


def write(directory):
    if (directory / "1/loadgen.log").exists():
        summarize_native(directory)
        return
    rows = summarize(directory)
    if not (rows):
        raise ValueError("No completed runs")
    (directory / "summary.json").write_text(json.dumps(rows, indent=2) + "\n")
    with (directory / "summary.csv").open("w") as output:
        writer = csv.DictWriter(output, fieldnames=list(dict.fromkeys(key for row in rows for key in row)), lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)
    table = [
        "| Offered orders/s | Reconciled / attempts | Median orders/s (min–max) | Service p50 / p99 (µs) | Corrected p99 median (min–max, µs) | Corrected maximum (µs) |",
        "| ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for row in rows:
        label = f"{row['target_orders_per_sec']:,}" if row["target_orders_per_sec"] else "Burst"
        if not row["repeats"]:
            table.append(f"| {label} | 0 / {row['attempts']} | — | — | — | — |")
            continue
        table.append(
            f"| {label} | {row['repeats']} / {row['attempts']} | {row['median_orders_per_sec']:,.0f} ({row['min_orders_per_sec']:,.0f}–{row['max_orders_per_sec']:,.0f}) "
            f"| {row['median_service_p50_us']:,} / {row['median_service_p99_us']:,} "
            f"| {row['median_corrected_p99_us']:,} ({row['min_corrected_p99_us']:,}–{row['max_corrected_p99_us']:,}) "
            f"| {row['maximum_corrected_us']:,} |"
        )
    (directory / "table.md").write_text("\n".join(table) + "\n")
    cpu_rows = []
    for line in (directory / "runs.jsonl").read_text().splitlines():
        run = json.loads(line)["run"]
        cpu_path = directory / run / "cpu.json"
        if not cpu_path.exists():
            continue
        data = json.loads(cpu_path.read_text())
        series = collections.defaultdict(list)
        for sample in data["samples"]:
            for process in ("mex", "adapter", "fixtester"):
                for tid, value in sample[process].items():
                    series[(process, tid, value["name"])].append((sample["elapsed"], value))
        for (process, tid, name), values in series.items():
            if len(values) < 2:
                continue
            seconds = values[-1][0] - values[0][0]
            first, last = values[0][1], values[-1][1]
            user = 100 * (last["user_ticks"] - first["user_ticks"]) / data["ticks_per_second"] / seconds
            system = 100 * (last["system_ticks"] - first["system_ticks"]) / data["ticks_per_second"] / seconds
            wait = 100 * (last["wait_ns"] - first["wait_ns"]) / 1e9 / seconds
            cpu_rows.append(dict(run=run, process=process, tid=tid, thread=name,
                                 user_pct=user, system_pct=system, run_queue_wait_pct=wait,
                                 cpus=",".join(map(str, last["cpus"]))))
    if cpu_rows:
        with (directory / "cpu.csv").open("w") as output:
            writer = csv.DictWriter(output, fieldnames=list(cpu_rows[0]), lineterminator="\n")
            writer.writeheader()
            writer.writerows(cpu_rows)
    html = """<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<style>
:root{font-family:var(--font-sans,system-ui);color:var(--foreground,#222)}
body{margin:0} svg{width:100%;height:285px;overflow:visible}text{fill:currentColor;font:12px system-ui}
.axis{stroke:var(--border,#ccc)}.rate{stroke:var(--chart-1,#247ba0);fill:none;stroke-width:2}
.latency{stroke:var(--chart-2,#c46c24);fill:none;stroke-width:2}.range{stroke:var(--chart-2,#c46c24);stroke-width:1}
circle{fill:var(--chart-1,#247ba0)}.latency-point{fill:var(--chart-2,#c46c24)}
p{font-size:13px;color:var(--muted-foreground,#666)}strong{font-size:15px}
</style><strong>FIXTester → FIXSim adapter → MEX</strong>
<p>One local FIX session. Points show medians of reconciled attempts. Latency bars show the smallest and largest p99. Read the report for failed attempts. Hover for values.</p>
<div id="charts"></div><p>Both axes use log scales. The adapter and load generator are part of these results. These tests do not establish isolated MEX capacity.</p>
<script>
const rows=DATA.filter(r=>r.target_orders_per_sec>0 && r.repeats>0);
const ns='http://www.w3.org/2000/svg';
function el(tag,attrs={},text=''){const e=document.createElementNS(ns,tag);for(const [k,v]of Object.entries(attrs))e.setAttribute(k,v);e.textContent=text;return e}
function chart(title,key,cls){
 const svg=el('svg',{viewBox:'0 0 700 285',role:'img','aria-label':title});svg.append(el('text',{x:65,y:20},title));
 const X=rows.map(r=>r.target_orders_per_sec), Y=rows.flatMap(r=>key==='median_corrected_p99_us'?[r.min_corrected_p99_us,r.max_corrected_p99_us]:[r[key],r.target_orders_per_sec]);
 const xmin=Math.log10(Math.min(...X)),xmax=Math.log10(Math.max(...X)),ymin=Math.floor(Math.log10(Math.max(1,Math.min(...Y)))),ymax=Math.ceil(Math.log10(Math.max(...Y)));
 const x=v=>65+(Math.log10(v)-xmin)/(xmax-xmin||1)*610,y=v=>235-(Math.log10(Math.max(1,v))-ymin)/(ymax-ymin||1)*195;
 for(let p=ymin;p<=ymax;p++){svg.append(el('line',{x1:65,y1:y(10**p),x2:675,y2:y(10**p),class:'axis'}));svg.append(el('text',{x:3,y:y(10**p)+4},(10**p).toLocaleString()))}
 for(const r of rows){const v=r.target_orders_per_sec;svg.append(el('text',{x:x(v),y:255,'text-anchor':'middle'},v>=1000?(v/1000)+'k':v.toLocaleString()))}
 svg.append(el('text',{x:365,y:278,'text-anchor':'middle'},'Offered orders/s'));
 if(cls==='rate')svg.append(el('path',{d:rows.map((r,i)=>(i?'L':'M')+x(r.target_orders_per_sec)+','+y(r.target_orders_per_sec)).join(' '),class:'axis','stroke-dasharray':'4 4',fill:'none'}));
 svg.append(el('path',{d:rows.map((r,i)=>(i?'L':'M')+x(r.target_orders_per_sec)+','+y(r[key])).join(' '),class:cls}));
 for(const r of rows){if(cls==='latency')svg.append(el('line',{x1:x(r.target_orders_per_sec),x2:x(r.target_orders_per_sec),y1:y(r.min_corrected_p99_us),y2:y(r.max_corrected_p99_us),class:'range'}));
 const c=el('circle',{cx:x(r.target_orders_per_sec),cy:y(r[key]),r:4,class:cls==='latency'?'latency-point':''});c.append(el('title',{},`${r.target_orders_per_sec.toLocaleString()} offered/s; median ${r[key].toLocaleString()}; ${r.repeats}/${r.attempts} reconciled`));svg.append(c);
 if(r.failures)svg.append(el('text',{x:x(r.target_orders_per_sec)-5,y:y(r[key])-(r.target_orders_per_sec===Math.max(...X)?32:12),'text-anchor':'end',style:'fill:var(--destructive,#bb3030)'},`${r.failures} failed`))}
 document.getElementById('charts').append(svg)
}
chart('Delivered orders/s; dashed line = offered rate','median_orders_per_sec','rate');
chart('Scheduled-send-to-Ack p99 (µs)','median_corrected_p99_us','latency');
</script>""".replace("DATA", json.dumps(rows).replace("<", "\\u003c"))
    (directory / "chart.html").write_text(html)
    print(f"Reconciled {sum(r['repeats'] for r in rows)} of {sum(r['attempts'] for r in rows)} attempts and {sum(r['orders'] for r in rows):,} orders")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    write(parser.parse_args().directory)
