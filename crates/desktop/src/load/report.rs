//! Standalone offline HTML (with inline SVG charts), JSON, and CSV benchmark report exporters,
//! plus SQLite persistence for saved runs and load presets.

use std::fmt::Write as _;

use crate::store::Store;
use crate::{Result, invalid};

use super::charts::ChartRun;
use super::config::{LoadPreset, builtin_load_presets};
use super::measurements::{Measurements, VERSION};
use super::metrics::{BenchmarkReport, Quantiles, WarningSeverity, fmt_secs, fmt_us};

const KIND_LOAD_PRESET: &str = "load_preset";

pub(super) fn save_report(
    store: &Store,
    report: &BenchmarkReport,
    data: &Measurements,
) -> Result<()> {
    let summary = serde_json::to_string(report)
        .map_err(|err| invalid(format!("Failed to serialize benchmark report: {err}")))?;
    let inputs = serde_json::to_string(data)
        .map_err(|err| invalid(format!("Failed to serialize measurements: {err}")))?;
    store.save_benchmark(&report.id, &summary, &inputs)
}

pub fn list_reports(store: &Store) -> Result<Vec<BenchmarkReport>> {
    let rows = store.benchmark_reports()?;
    let mut out = Vec::new();
    for (_, payload) in rows {
        if let Ok(rep) = serde_json::from_str::<BenchmarkReport>(&payload) {
            out.push(rep);
        }
    }
    Ok(out)
}

pub fn get_report(store: &Store, id: &str) -> Result<BenchmarkReport> {
    let payload = store.benchmark_report(id)?;
    serde_json::from_str(&payload)
        .map_err(|err| invalid(format!("Corrupt benchmark report: {err}")))
}

pub fn delete_report(store: &Store, id: &str) -> Result<()> {
    store.delete_benchmark(id)
}

fn read_measurements(store: &Store, report: &BenchmarkReport) -> Result<Measurements> {
    if !matches!(report.measurement_version, Some(1..=VERSION)) {
        return Err(invalid(
            "This run has no supported measurements. Use the standard report.",
        ));
    }
    let inputs = store.benchmark_measurements(&report.id)?;
    let measurements: Measurements = serde_json::from_str(&inputs)
        .map_err(|err| invalid(format!("Corrupt benchmark measurements: {err}")))?;
    if Some(measurements.version) != report.measurement_version || measurements.run_id != report.id
    {
        return Err(invalid("Measurements do not match the saved run."));
    }
    Ok(measurements)
}

#[derive(serde::Serialize)]
struct Archive {
    report: BenchmarkReport,
    measurements: Measurements,
}

pub fn export_report(store: &Store, id: &str, format: &str) -> Result<(String, String, Vec<u8>)> {
    let report = get_report(store, id)?;
    let safe_id = report.id.replace(
        |c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'),
        "_",
    );
    match format.to_ascii_lowercase().as_str() {
        "charts" => {
            let data = read_measurements(store, &report)?;
            let bytes = serde_json::to_vec(&ChartRun::new(&report, &data))
                .map_err(|err| invalid(format!("Cannot export chart data: {err}")))?;
            Ok((
                format!("fixtester-load-{safe_id}-charts.json"),
                "application/json; charset=utf-8".into(),
                bytes,
            ))
        }
        "raw" | "advanced" => {
            let measurements = read_measurements(store, &report)?;
            if format.eq_ignore_ascii_case("raw") {
                let bytes = serde_json::to_vec(&Archive {
                    report,
                    measurements,
                })
                .map_err(|err| invalid(format!("Cannot export benchmark data: {err}")))?;
                Ok((
                    format!("fixtester-load-{safe_id}-raw.json"),
                    "application/json; charset=utf-8".into(),
                    bytes,
                ))
            } else {
                let html = render_html(&report, Some(&measurements), true, None);
                Ok((
                    format!("fixtester-load-{safe_id}-advanced.html"),
                    "text/html; charset=utf-8".into(),
                    html.into_bytes(),
                ))
            }
        }
        "json" => {
            let bytes = serde_json::to_vec_pretty(&report)
                .map_err(|err| invalid(format!("Failed to serialize report JSON: {err}")))?;
            Ok((
                format!("fixtester-load-{safe_id}.json"),
                "application/json; charset=utf-8".into(),
                bytes,
            ))
        }
        "csv" => Ok((
            format!("fixtester-load-{safe_id}.csv"),
            "text/csv; charset=utf-8".into(),
            render_csv_report(&report).into_bytes(),
        )),
        "html" | "" => {
            let data = report
                .has_intervals()
                .then(|| read_measurements(store, &report))
                .and_then(Result::ok);
            Ok((
                format!("fixtester-load-{safe_id}.html"),
                "text/html; charset=utf-8".into(),
                render_html(&report, data.as_ref(), false, None).into_bytes(),
            ))
        }
        other => Err(invalid(format!(
            "Unsupported report export format '{other}'. Use html, json, csv, advanced, or raw."
        ))),
    }
}

/// Built-in presets set no order-identity values, so they carry the default global group.
pub fn list_presets(store: &Store) -> Result<Vec<LoadPreset>> {
    let mut out = builtin_load_presets();
    if let Some(group) = super::globals::default_group(store) {
        for preset in &mut out {
            group.apply_to(&mut preset.config.orders);
        }
    }
    for (name, payload) in store.list_kv(KIND_LOAD_PRESET)? {
        if let Ok(mut preset) = serde_json::from_str::<LoadPreset>(&payload) {
            preset.name = name;
            out.push(preset);
        }
    }
    Ok(out)
}

pub fn save_preset(store: &Store, preset: &LoadPreset) -> Result<()> {
    let name = preset.name.trim();
    if name.is_empty() || name.len() > 80 {
        return Err(invalid("Enter a preset name (1 to 80 characters)."));
    }
    let payload = serde_json::to_string(preset)
        .map_err(|err| invalid(format!("Failed to serialize preset: {err}")))?;
    store.put_kv(KIND_LOAD_PRESET, name, &payload)
}

pub fn delete_preset(store: &Store, name: &str) -> Result<()> {
    store.delete_kv(KIND_LOAD_PRESET, name)
}

pub fn render_csv_report(report: &BenchmarkReport) -> String {
    let mut out = String::with_capacity(4096);
    out.push_str("# FIXTester Benchmark Report\n");
    let _ = writeln!(out, "# Name,{}", csv_esc(&report.name));
    let _ = writeln!(out, "# Status,{}", csv_esc(&report.status));
    let _ = writeln!(
        out,
        "# Schedule,{}",
        csv_esc(&report.config.schedule.label())
    );
    if let Some(secs) = report.completion_secs {
        let _ = writeln!(
            out,
            "# TotalTestTimeSecs,{secs:.6},WallDurationSecs,{:.3},SteadySecs,{:.3}",
            report.duration_secs, report.steady_secs,
        );
    } else {
        let _ = writeln!(
            out,
            "# WallDurationSecs,{:.3},SteadySecs,{:.3}",
            report.duration_secs, report.steady_secs,
        );
    }
    let _ = writeln!(
        out,
        "# SustainedOrdPerSec,{:.2},PeakOrdPerSec,{},OrdersSent,{},Acked,{},FullFills,{},Rejected,{},Unreconciled,{}",
        report.sustained_orders_per_sec,
        report.peak_orders_per_sec,
        report.funnel.orders_sent,
        report.funnel.acked,
        report.funnel.full_fills,
        report.funnel.rejected,
        report.funnel.unacked_or_orphan,
    );
    append_csv_quantiles(&mut out, report);
    append_csv_capacity(&mut out, report);
    if let Some(dma) = &report.dma {
        append_csv_dma(&mut out, report, dma);
    }
    out.push_str("# SLA checks\ncheck,target,actual,passed\n");
    for c in &report.sla_checks {
        let _ = writeln!(
            out,
            "{},{},{},{}",
            csv_esc(&c.name),
            csv_esc(&c.target),
            csv_esc(&c.actual),
            c.passed
        );
    }
    out.push_str("\n# Time Series (1-second buckets)\n");
    out.push_str("second,tx_orders,tx_replaces,tx_cancels,rx_acks,rx_fills,rx_rejects,inflight,p50_us,p99_us,p99_9_us,target_rate\n");
    for pt in &report.time_series {
        let _ = writeln!(
            out,
            "{},{},{},{},{},{},{},{},{},{},{},{}",
            pt.second,
            pt.tx_orders,
            pt.tx_replaces,
            pt.tx_cancels,
            pt.rx_acks,
            pt.rx_fills,
            pt.rx_rejects,
            pt.inflight,
            pt.p50_us,
            pt.p99_us,
            pt.p99_9_us,
            pt.target_rate,
        );
    }
    out
}

fn append_csv_capacity(out: &mut String, report: &BenchmarkReport) {
    if report.capacity_ladder.is_empty() {
        return;
    }
    out.push_str("\n# Capacity Ladder\n");
    if let Some(cap) = &report.capacity {
        let _ = writeln!(out, "# {}", csv_esc(&cap.summary));
    }
    out.push_str("step,target_rate,achieved_rate,orders_sent,ack_p50_us,ack_p99_us,dma_forward_p99_us,dma_ack_return_p99_us,dma_combined_p99_us,dma_fill_return_p99_us,rejects,pacing_slips,max_pacing_drift_us,backpressure_events,drain_secs,drain_open_orders,verdict,reason\n");
    let opt = |v: Option<u64>| v.map_or_else(String::new, |v| v.to_string());
    for s in &report.capacity_ladder {
        let d = s.dma.clone().unwrap_or_default();
        let _ = writeln!(
            out,
            "{},{},{:.1},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            s.step_index,
            s.target_rate,
            s.achieved_rate,
            s.orders_sent,
            s.p50_us,
            s.p99_us,
            opt(d.forward_p99_us),
            opt(d.ack_return_p99_us),
            opt(d.combined_p99_us),
            opt(d.fill_return_p99_us),
            s.rejects,
            s.pacing_slips,
            s.max_pacing_drift_us,
            s.backpressure_events,
            s.drain
                .as_ref()
                .map_or_else(String::new, |d| format!("{:.3}", d.secs)),
            s.drain
                .as_ref()
                .map_or_else(String::new, |d| d.open_orders.to_string()),
            s.verdict.map_or("", super::capacity::StepVerdict::label),
            csv_esc(&s.failures.join("; ")),
        );
    }
}

fn append_csv_dma(out: &mut String, report: &BenchmarkReport, dma: &super::DmaReport) {
    let _ = writeln!(
        out,
        "\n# DMA correlation,{}",
        csv_esc(&dma.diagnostics.summary())
    );
    let _ = writeln!(out, "# {}", csv_esc(&dma.coverage()));
    out.push_str(
        "# DMA interval p99 (microseconds)\npath,interval,index,orders_per_second,samples,p99_us\n",
    );
    for chart in &dma.charts {
        for point in &chart.seconds {
            let rate = report
                .time_series
                .binary_search_by_key(&point.index, |p| p.second)
                .map_or(0, |i| report.time_series[i].tx_orders);
            let _ = writeln!(
                out,
                "{},second,{},{},{},{}",
                csv_esc(&chart.name),
                point.index,
                rate,
                point.count,
                point.p99_us
            );
        }
        for point in &chart.steps {
            if let Some(step) = report
                .capacity_ladder
                .iter()
                .find(|s| s.step_index as u64 == point.index)
            {
                let _ = writeln!(
                    out,
                    "{},step,{},{:.1},{},{}",
                    csv_esc(&chart.name),
                    point.index,
                    step.achieved_rate,
                    point.count,
                    point.p99_us
                );
            }
        }
    }
    out.push_str("# DMA distribution\npath,bucket,count\n");
    for chart in &dma.charts {
        for b in &chart.histogram {
            let _ = writeln!(
                out,
                "{},{},{}",
                csv_esc(&chart.name),
                csv_esc(&b.label),
                b.count
            );
        }
    }
}

fn append_csv_quantiles(out: &mut String, report: &BenchmarkReport) {
    out.push_str("\n# Latency Quantiles (microseconds)\n");
    out.push_str("metric,count,min_us,mean_us,stddev_us,p50_us,p90_us,p95_us,p99_us,p99_9_us,p99_99_us,max_us\n");
    let mut rows = Vec::new();
    if let Some(dma) = &report.dma {
        rows.extend([
            ("dma_order_forward", &dma.order_forward),
            ("dma_ack_return", &dma.ack_return),
            ("dma_fill_return", &dma.fill_return),
        ]);
        if !dma.charts.is_empty() {
            rows.extend([
                ("dma_partial_fill_return", &dma.partial_fill_return),
                ("dma_full_fill_return", &dma.full_fill_return),
                ("dma_combined_ack", &dma.combined_ack),
                ("broker_ack", &dma.broker_ack),
                ("broker_first_fill", &dma.broker_first_fill),
                ("broker_full_fill", &dma.broker_full_fill),
            ]);
        }
        if let Some(q) = &dma.pending_new {
            rows.push(("dma_pending_new", q));
        }
    }
    rows.extend([
        ("new_to_ack_service", &report.ack_service),
        ("new_to_ack_corrected", &report.ack_corrected),
        ("new_to_first_fill", &report.first_fill),
        ("new_to_full_fill", &report.full_fill),
    ]);
    if report.dma.is_none() {
        rows.extend([
            ("replace_to_ack", &report.replace_ack),
            ("cancel_to_ack", &report.cancel_ack),
        ]);
    }
    for (label, q) in rows {
        let _ = writeln!(
            out,
            "{label},{},{},{:.2},{:.2},{},{},{},{},{},{},{}",
            q.count,
            q.min_us,
            q.mean_us,
            q.stddev_us,
            q.p50_us,
            q.p90_us,
            q.p95_us,
            q.p99_us,
            q.p99_9_us,
            q.p99_99_us,
            q.max_us,
        );
    }
}

fn csv_esc(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

/// Generates a self-contained offline HTML report with inline SVG histograms & tail curves.
pub fn render_html_report(r: &BenchmarkReport) -> String {
    render_html(r, None, false, None)
}

pub fn comparison_html(store: &Store, id: &str, baseline: Option<&str>) -> Result<String> {
    let report = get_report(store, id)?;
    let data = read_measurements(store, &report)?;
    let base = baseline.map(|key| get_report(store, key)).transpose()?;
    if base
        .as_ref()
        .is_some_and(|r| !r.same_workload(&report) || r.id == report.id)
    {
        return Err(invalid(
            "Select a different baseline with the same schedule and DMA mode.",
        ));
    }
    let measurements = base
        .as_ref()
        .map(|r| read_measurements(store, r))
        .transpose()?;
    let other = base
        .as_ref()
        .zip(measurements.as_ref())
        .map(|(r, d)| ChartRun::new(r, d));
    Ok(render_html(&report, Some(&data), true, other))
}

fn render_html<'a>(
    r: &'a BenchmarkReport,
    data: Option<&'a Measurements>,
    advanced: bool,
    baseline: Option<ChartRun<'a>>,
) -> String {
    let title = if advanced {
        "Advanced benchmark report"
    } else {
        "Benchmark Report"
    };
    let mut h = String::with_capacity(16_384);
    let badge_cls = if r.status == "Passed" { "pass" } else { "fail" };
    let badge_txt = html_esc(&r.status);

    let test_time_note = match r.completion_secs {
        Some(secs) => format!("Total Time: {} (1st sent → last reply) · ", fmt_secs(secs)),
        None => String::new(),
    };
    let _ = write!(
        h,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
        <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>FIXTester {title} — {}</title>\
        <style>\
        body{{margin:0;padding:24px;background:#0b0d0e;color:#e4ece8;font:13px/1.5 system-ui,sans-serif}}\
        .wrap{{max-width:1180px;margin:0 auto}}\
        h1,h2{{margin:0 0 10px;color:#34d399}} h2{{font-size:15px;margin-top:22px}}\
        .grid{{display:grid;grid-template-columns:repeat(auto-fit,minmax(170px,1fr));gap:10px;margin:14px 0}}\
        .kpi{{background:#111517;border:1px solid #202a2e;border-left:3px solid #10b981;border-radius:6px;padding:10px}}\
        .kpi .l{{font-size:11px;color:#7f948e;text-transform:uppercase}} .kpi .v{{font:700 20px/1.2 ui-monospace,monospace;margin-top:4px}}\
        .badge{{display:inline-block;padding:2px 10px;border-radius:999px;font:700 12px ui-monospace,monospace}}\
        .pass{{background:#09261c;color:#10b981;border:1px solid #10b981}}\
        .fail{{background:#2d1215;color:#f87171;border:1px solid #f87171}}\
        .warn{{background:#2c220a;color:#fbbf24;border:1px solid #fbbf24;padding:8px 10px;border-radius:6px;margin:6px 0}}\
        .crit{{background:#2d1215;color:#f87171;border:1px solid #f87171;padding:8px 10px;border-radius:6px;margin:6px 0}}\
        .info{{background:#0b2330;color:#38bdf8;border:1px solid #38bdf8;padding:8px 10px;border-radius:6px;margin:6px 0}}\
        table{{width:100%;border-collapse:collapse;background:#111517;border:1px solid #202a2e;margin:8px 0}}\
        th,td{{padding:6px 8px;border-bottom:1px solid #202a2e;text-align:right;font-family:ui-monospace,monospace;font-size:12px}}\
        th:first-child,td:first-child{{text-align:left;font-family:system-ui,sans-serif}}\
        th{{color:#7f948e;background:#080a0b}}\
        .card{{overflow:auto;background:#111517;border:1px solid #202a2e;border-radius:6px;padding:12px;margin:10px 0}}\
        </style></head><body><div class=\"wrap\">\
        <h1>FIXTester {title} — {} <span class=\"badge {badge_cls}\">{badge_txt}</span></h1>\
        <p style=\"color:#7f948e\">{test_time_note}Schedule: {} · Batch: {} · TCP_NODELAY: {} · Wall: {:.2}s (Steady: {:.2}s)</p>",
        html_esc(&r.name),
        html_esc(&r.name),
        html_esc(&r.config.schedule.label()),
        r.config.batching.batch_size,
        r.config.batching.tcp_nodelay,
        r.duration_secs,
        r.steady_secs,
    );

    append_kpis(&mut h, r);
    append_warnings(&mut h, r);
    append_sla_table(&mut h, r);
    if let Some(d) = data.filter(|d| d.version >= 2 && r.has_intervals()) {
        let mut runs = vec![ChartRun::new(r, d)];
        runs.extend(baseline);
        super::charts::append(&mut h, &runs);
    }
    append_capacity_table(&mut h, r);
    if r.dma.is_some() {
        append_quantile_table(&mut h, r);
    }
    if advanced && let Some(data) = data {
        super::advanced::append_analysis(&mut h, r, data);
    }
    if r.dma.is_none() {
        append_quantile_table(&mut h, r);
        append_svg_charts(&mut h, r);
    }
    append_sessions_table(&mut h, r);

    h.push_str("</div></body></html>");
    h
}

fn append_kpis(h: &mut String, r: &BenchmarkReport) {
    h.push_str("<div class=\"grid\">");
    let ack_time = |us| {
        if r.ack_service.count == 0 {
            "No samples".into()
        } else {
            fmt_us(us)
        }
    };
    let total_time = r.total_test_secs().map_or_else(|| "—".into(), fmt_secs);
    let mut cards = vec![
        ("Total Test Time", total_time),
        (
            "Sustained Rate",
            format!("{:.0} ord/s", r.sustained_orders_per_sec),
        ),
        ("Peak 1s Rate", format!("{} ord/s", r.peak_orders_per_sec)),
        ("Orders Sent", r.funnel.orders_sent.to_string()),
        ("Full Fills", r.funnel.full_fills.to_string()),
        ("Rejected", r.funnel.rejected.to_string()),
        ("Open after drain", r.funnel.unacked_or_orphan.to_string()),
    ];
    if let Some(dma) = &r.dma {
        for (name, q) in dma.paths() {
            cards.push((name, format!("p99 {}", q.display(q.p99_us, 1))));
        }
    } else {
        cards.extend([
            ("Ack p50", ack_time(r.ack_service.p50_us)),
            ("Ack p99", ack_time(r.ack_service.p99_us)),
            ("Ack p99.9", ack_time(r.ack_service.p99_9_us)),
            ("Ack Max", ack_time(r.ack_service.max_us)),
        ]);
    }
    for (label, val) in cards {
        let _ = write!(
            h,
            "<div class=\"kpi\"><div class=\"l\">{label}</div><div class=\"v\">{}</div></div>",
            html_esc(&val)
        );
    }
    h.push_str("</div>");
}

fn append_warnings(h: &mut String, r: &BenchmarkReport) {
    if r.warnings.is_empty() {
        h.push_str("<div class=\"card\" style=\"border-left:3px solid #10b981;color:#34d399\">No benchmark anomalies or protocol warnings detected.</div>");
        return;
    }
    h.push_str("<h2>Warnings &amp; Anomaly Detection</h2>");
    for w in &r.warnings {
        let cls = match w.severity {
            WarningSeverity::Critical => "crit",
            WarningSeverity::Warning => "warn",
            WarningSeverity::Info => "info",
        };
        let _ = write!(
            h,
            "<div class=\"{cls}\"><strong>[{}] {}</strong> — {}</div>",
            html_esc(&w.code),
            html_esc(&w.title),
            html_esc(&w.detail)
        );
    }
}

fn append_sla_table(h: &mut String, r: &BenchmarkReport) {
    if r.sla_checks.is_empty() {
        return;
    }
    h.push_str("<h2>SLA Verdict</h2><table><thead><tr><th>Check</th><th>Target</th><th>Actual</th><th>Result</th></tr></thead><tbody>");
    for c in &r.sla_checks {
        let cls = if c.passed { "pass" } else { "fail" };
        let txt = if c.passed { "PASS" } else { "FAIL" };
        let _ = write!(
            h,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td><span class=\"badge {cls}\">{txt}</span></td></tr>",
            html_esc(&c.name),
            html_esc(&c.target),
            html_esc(&c.actual),
        );
    }
    h.push_str("</tbody></table>");
}

fn append_quantile_table(h: &mut String, r: &BenchmarkReport) {
    if let Some(dma) = &r.dma {
        let _ = write!(
            h,
            "<h2>DMA correlation: {}</h2><p>{}</p><p>{}</p>",
            if dma.diagnostics.has_errors() {
                "incomplete"
            } else {
                "complete"
            },
            html_esc(&dma.coverage()),
            html_esc(&dma.diagnostics.summary())
        );
        h.push_str("<p>DMA times exclude broker processing. Forward + Ack return pairs the two intervals for each order. Latency excludes warmup. All measured samples are displayed (with fewer than 100 samples, p99/p99.9 may equal the slowest reply).</p>");
        quantile_group(h, "DMA · HdrHistogram latency", dma.paths(), true);
        append_dma_charts(h, r, dma);
        if !dma.charts.is_empty() {
            quantile_group(
                h,
                "Broker processing · receipt to submission",
                dma.broker(),
                true,
            );
        }
        let mut rows = r.lifecycle();
        if let Some(q) = &dma.pending_new {
            rows.insert(0, ("New → OMS Pending New", q));
        }
        quantile_group(h, "End-to-end latency · initiator", rows, true);
    } else {
        quantile_group(h, "HdrHistogram Latency Distribution", r.lifecycle(), false);
    }
}

fn quantile_group<'a>(
    h: &mut String,
    title: &str,
    rows: impl IntoIterator<Item = (&'a str, &'a Quantiles)>,
    dma: bool,
) {
    let _ = write!(
        h,
        "<h2>{title}</h2><div style='overflow:auto'><table><thead><tr>        <th>Metric</th><th>Count</th><th>Min</th><th>Mean</th><th>Jitter (σ)</th>        <th>p50</th><th>p90</th><th>p95</th><th>p99</th><th>p99.9</th><th>p99.99</th><th>Max</th>        </tr></thead><tbody>"
    );
    for (name, q) in rows {
        append_quantile_row(h, name, q, dma);
    }
    h.push_str("</tbody></table></div>");
}

fn append_quantile_row(h: &mut String, name: &str, q: &Quantiles, _dma: bool) {
    if q.count == 0 {
        let _ = write!(
            h,
            "<tr><td>{name}</td><td>0</td><td colspan=\"10\">No samples</td></tr>"
        );
        return;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let mean_u = q.mean_us.round().max(0.0) as u64;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let std_u = q.stddev_us.round().max(0.0) as u64;
    let _ = write!(
        h,
        "<tr><td>{name}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
        q.count,
        fmt_us(q.min_us),
        fmt_us(mean_u),
        fmt_us(std_u),
        q.display(q.p50_us, 1),
        q.display(q.p90_us, 1),
        q.display(q.p95_us, 1),
        q.display(q.p99_us, 1),
        q.display(q.p99_9_us, 1),
        q.display(q.p99_99_us, 1),
        fmt_us(q.max_us),
    );
}

fn append_capacity_table(h: &mut String, r: &BenchmarkReport) {
    if r.capacity_ladder.is_empty() {
        return;
    }
    h.push_str("<h2>Capacity Ladder</h2>");
    if let Some(cap) = &r.capacity {
        let cls = if cap.limit_found { "warn" } else { "info" };
        let _ = write!(
            h,
            "<div class=\"{cls}\" id=\"capacity-summary\">{}</div>",
            html_esc(&cap.summary)
        );
    }
    let (head, rows) = super::capacity::table(&r.capacity_ladder);
    h.push_str("<table><thead><tr>");
    for name in head {
        let _ = write!(h, "<th>{name}</th>");
    }
    h.push_str("</tr></thead><tbody>");
    for row in rows {
        h.push_str("<tr>");
        for cell in row {
            let _ = write!(h, "<td>{}</td>", html_esc(&cell));
        }
        h.push_str("</tr>");
    }
    h.push_str("</tbody></table>");
}

fn append_svg_charts(h: &mut String, r: &BenchmarkReport) {
    if !r.ack_histogram.is_empty() {
        h.push_str("<h2>New → Ack Latency Histogram</h2><div class=\"card\">");
        h.push_str(&svg_histogram(&r.ack_histogram));
        h.push_str("</div>");
    }
    if !r.tail_curve.is_empty() {
        h.push_str(
            "<h2>Percentile Tail Curve (Service vs. Open-Loop Corrected)</h2><div class=\"card\">",
        );
        h.push_str(&svg_tail_curve(r));
        h.push_str("</div>");
    }
}

fn y_axis(max: u64, top: usize, unit: &str) -> String {
    let mut axis = format!(
        r##"<g fill="#7f948e" font-size="11" text-anchor="end"><path stroke="#7f948e" d="M20 {top}V165"/><text x="12" y="11">{unit}</text>"##
    );
    for (y, value) in [(165, 0), (usize::midpoint(top, 165), max / 2), (top, max)] {
        if y != 165 && y != top && !max.is_multiple_of(2) {
            continue;
        }
        let _ = write!(
            axis,
            r##"<path stroke="#7f948e" d="M15 {y}h5"/><text x="12" y="{y}" dy="4">{value}</text>"##
        );
    }
    axis.push_str("</g>");
    axis
}

fn svg_histogram(buckets: &[super::HistogramBucket]) -> String {
    let width = 920usize;
    let height = 210usize;
    let max_count = buckets
        .iter()
        .map(|bucket| bucket.count)
        .max()
        .unwrap_or(1)
        .max(1);
    let bucket_count = buckets.len().max(1);
    let bar_width = (width - 60) / bucket_count;
    let mut svg =
        format!("<svg viewBox=\"-90 0 1010 {height}\" width=\"100%\" style=\"max-height:220px\">");
    svg.push_str(&y_axis(max_count, 20, "Samples"));
    for (idx, bucket) in buckets.iter().enumerate() {
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let bar_height = ((bucket.count as f64 / max_count as f64) * 145.0).round() as usize;
        let x_pos = 30 + idx * bar_width;
        let y_pos = 165 - bar_height;
        let _ = write!(
            svg,
            "<rect x=\"{}\" y=\"{y_pos}\" width=\"{}\" height=\"{bar_height}\" fill=\"#10b981\" rx=\"3\"/>\
            <text x=\"{}\" y=\"182\" fill=\"#7f948e\" font-size=\"10\" text-anchor=\"middle\">{}</text>\
            <text x=\"{}\" y=\"{}\" fill=\"#e4ece8\" font-size=\"10\" text-anchor=\"middle\">{:.1}%</text>",
            x_pos + 4,
            bar_width.saturating_sub(10).max(4),
            x_pos + bar_width / 2,
            html_esc(&bucket.label),
            x_pos + bar_width / 2,
            y_pos.saturating_sub(4),
            bucket.pct,
        );
    }
    svg.push_str("</svg>");
    svg
}

fn svg_tail_curve(report: &BenchmarkReport) -> String {
    let width = 920usize;
    let height = 210usize;
    let max_val = report
        .tail_curve
        .iter()
        .map(|pt| pt.service_us.max(pt.corrected_us))
        .max()
        .unwrap_or(1)
        .max(1);
    let point_count = report.tail_curve.len().max(2);
    let mut svc_pts = String::new();
    let mut cor_pts = String::new();
    let mut labels = String::new();
    for (idx, pt) in report.tail_curve.iter().enumerate() {
        let x_pos = 50 + (idx * (width - 90)) / (point_count - 1);
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let y_svc = 165 - ((pt.service_us as f64 / max_val as f64) * 140.0).round() as usize;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let y_cor = 165 - ((pt.corrected_us as f64 / max_val as f64) * 140.0).round() as usize;
        let _ = write!(svc_pts, "{x_pos},{y_svc} ");
        let _ = write!(cor_pts, "{x_pos},{y_cor} ");
        let _ = write!(
            labels,
            "<text x=\"{x_pos}\" y=\"184\" fill=\"#7f948e\" font-size=\"10\" text-anchor=\"middle\">{}</text>",
            html_esc(&pt.label)
        );
    }
    format!(
        "<svg viewBox=\"-90 0 1010 {height}\" width=\"100%\" style=\"max-height:220px\">\
        {axis}\
        <polyline fill=\"none\" stroke=\"#fbbf24\" stroke-width=\"2\" stroke-dasharray=\"5,4\" points=\"{cor_pts}\"/>\
        <polyline fill=\"none\" stroke=\"#10b981\" stroke-width=\"2.5\" points=\"{svc_pts}\"/>\
        {labels}\
        <text x=\"50\" y=\"16\" fill=\"#10b981\" font-size=\"11\">— Service Latency</text>\
        <text x=\"185\" y=\"16\" fill=\"#fbbf24\" font-size=\"11\">-- Open-Loop Corrected (max {})</text>\
        </svg>",
        fmt_us(max_val),
        axis = y_axis(max_val, 25, "µs")
    )
}

fn append_sessions_table(h: &mut String, r: &BenchmarkReport) {
    h.push_str("<h2>Per-Session Telemetry</h2><table><thead><tr>\
        <th>Session</th><th>Role</th><th>TX</th><th>RX</th><th>Orders</th><th>Acks</th>\
        <th>Partials</th><th>Full Fills</th><th>Rejects</th><th>Backpressure</th><th>Pacing Slips</th>\
        </tr></thead><tbody>");
    for s in &r.sessions {
        let _ = write!(
            h,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            html_esc(&s.name),
            html_esc(&s.role),
            s.tx_msgs,
            s.rx_msgs,
            s.orders_sent.max(s.orders_received),
            s.acks,
            s.partial_fills,
            s.full_fills,
            s.rejects,
            s.backpressure_events,
            s.pacing_slips,
        );
    }
    h.push_str("</tbody></table>");
}

pub(crate) fn html_esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[allow(clippy::cast_precision_loss)]
fn append_dma_charts(h: &mut String, r: &BenchmarkReport, dma: &super::DmaReport) {
    h.push_str("<div class='card'>");
    for ((name, q), color) in dma.paths().into_iter().zip(super::DMA_COLORS) {
        if q.count > 0 {
            let _ = write!(
                h,
                "<span style='color:{color};margin-right:16px'>● {name}</span>"
            );
        }
    }
    for plot in dma.plots(r) {
        if plot.series.iter().all(Vec::is_empty) {
            continue;
        }
        let _ = write!(
            h,
            "<h3>{}</h3><svg viewBox='-90 0 1000 194' width='100%' style='max-height:225px'>{}",
            plot.title,
            y_axis(plot.max_y, 20, "µs")
        );
        let x = |n: u64| 32.0 + n as f64 / plot.max_x as f64 * 825.0;
        for (i, label) in plot.labels {
            let _ = write!(
                h,
                "<text x='{}' y='187' fill='#9ca3af' text-anchor='middle' font-size='12'>{label}</text>",
                x(i)
            );
        }
        for ((points, color), (name, _)) in
            plot.series.iter().zip(super::DMA_COLORS).zip(dma.paths())
        {
            let mut line = String::new();
            for &(index, us) in points {
                let px = x(index);
                let py = 165.0 - us as f64 / plot.max_y as f64 * 145.0;
                let _ = write!(line, "{px:.1},{py:.1} ");
                let _ = write!(
                    h,
                    "<circle cx='{px:.1}' cy='{py:.1}' r='3' fill='{color}'><title>{name} · {us} µs</title></circle>"
                );
            }
            if !plot.scatter {
                let _ = write!(
                    h,
                    "<polyline fill='none' stroke='{color}' stroke-width='1.8' points='{line}'/>"
                );
            }
        }
        h.push_str("</svg>");
    }
    h.push_str("</div>");
    for chart in &dma.charts {
        if !chart.histogram.is_empty() {
            let _ = write!(
                h,
                "<details class='card'><summary>{} · latency distribution</summary>{}</details>",
                html_esc(&chart.name),
                svg_histogram(&chart.histogram)
            );
        }
    }
}
