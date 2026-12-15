use std::fmt::Write as _;

use super::measurements::{Bins, InitiatorData, Measurements};
use super::report::html_esc;
use super::{BenchmarkReport, InjectionMode, TimeSeriesPoint, fmt_secs, fmt_us};

pub(super) fn append_analysis(h: &mut String, r: &BenchmarkReport, data: &Measurements) {
    let mode = match r.config.injection {
        InjectionMode::OpenLoop => "Open loop".to_owned(),
        InjectionMode::ClosedLoop { max_inflight } => format!("Closed loop · limit {max_inflight}"),
    };
    let total_time = r.completion_secs.map_or_else(
        || format!("wall {:.2} s", r.duration_secs),
        |secs| format!("total test time {} (1st sent → last reply)", fmt_secs(secs)),
    );
    let _ = write!(
        h,
        "<h2>Run {}</h2><p>{} · {} · {total_time} · warmup {:.2} s · drain timeout {:.2} s</p>",
        html_esc(&r.id),
        html_esc(&r.status),
        mode,
        r.config.warmup_secs,
        r.config.drain_timeout_secs
    );
    h.push_str(
        "<h2>FIX session health</h2><table><tr><th>Session</th><th>Gaps</th><th>Disconnects</th> \
        <th>Max write stall</th><th>Max slip (&gt;1 ms)</th><th>Error</th></tr>",
    );
    for s in &r.sessions {
        let _ = write!(
            h,
            "<tr><td>{} #{} · {}<br>{} · {} → {}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            html_esc(&s.name),
            s.profile_id,
            html_esc(&s.role),
            html_esc(&s.fix_version),
            html_esc(&s.sender_comp_id),
            html_esc(&s.target_comp_id),
            s.seq_gaps,
            s.disconnects,
            fmt_us(s.max_write_stall_us),
            fmt_us(s.max_pacing_drift_us),
            html_esc(s.error.as_deref().unwrap_or("—"))
        );
    }
    h.push_str("</table>");
    if let Some(dma) = &data.dma_us {
        append_dma(h, dma, r.dma.as_ref().is_some_and(|d| !d.charts.is_empty()));
    }
    if data.initiators.is_empty() {
        h.push_str("<p>No initiator recorded order latency in this run.</p>");
        return;
    }
    h.push_str("<p>Latency samples exclude warmup. Order totals include warmup. Service starts at submission. \
        Scheduled starts at the planned send time and includes pacing delay. \
        Thresholds use the upper edge of each recorded histogram bin. \
        Timing and ladder tables show p99 from 100 samples and p99.9 from 1,000. A dash means too few samples.</p>");
    for session in &data.initiators {
        let Some(s) = r
            .sessions
            .iter()
            .find(|s| s.profile_id == session.profile_id)
        else {
            continue;
        };
        append_initiator(h, session, s, r.config.sla.max_p99_ack_us, r.dma.is_some());
    }
}

fn append_dma(h: &mut String, dma: &super::measurements::DmaData, detailed: bool) {
    h.push_str("<h2>DMA · matched events</h2>");
    let mut rows = vec![
        ("Order forward", &dma.order_forward),
        ("Ack return", &dma.ack_return),
        ("Fill return", &dma.fill_return),
    ];
    if detailed {
        rows.extend([
            ("Partial fill return", &dma.partial_fill_return),
            ("Full fill return", &dma.full_fill_return),
            ("Forward + Ack return", &dma.combined_ack),
        ]);
    }
    append_tails(h, &rows);
    if detailed {
        h.push_str("<h2>Broker processing thresholds</h2>");
        append_tails(
            h,
            &[
                ("Ack", &dma.broker_ack),
                ("First fill", &dma.broker_first_fill),
                ("Full fill", &dma.broker_full_fill),
            ],
        );
    }
    h.push_str("<h2>End-to-end timing detail</h2>");
    if let Some(q) = &dma.pending_new {
        append_tails(h, &[("New → OMS Pending New", q)]);
    }
}

fn append_initiator(
    h: &mut String,
    session: &InitiatorData,
    s: &super::SessionStats,
    ack_limit: Option<u64>,
    dma: bool,
) {
    let actions = if dma {
        String::new()
    } else {
        format!(
            "Replace Acks {}/{} · Cancel Acks {}/{} · ",
            session.replaces_acked, s.replaces, session.cancels_acked, s.cancels
        )
    };
    let _ = write!(
        h,
        "<section class=\"card\"><h2>Initiator · {} #{}</h2>\
            <p>{} orders ({} warmup) · {} Acks · {} partial fills · {} full fills · {} open at end<br>\
            {actions}{} rejects</p>",
        html_esc(&s.name),
        s.profile_id,
        s.orders_sent,
        session.warmup_orders,
        s.acks,
        s.partial_fills,
        s.full_fills,
        s.unacked,
        s.rejects
    );
    for (reason, count) in &session.reject_reasons {
        let _ = write!(
            h,
            "<div class=\"warn\">{count} × {}</div>",
            html_esc(reason)
        );
    }
    if let Some(l) = &session.latency_us {
        let metrics = [
            ("New → Ack · service", &l.ack_service),
            ("New → Ack · scheduled", &l.ack_corrected),
            ("New → first fill", &l.first_fill),
            ("New → full fill", &l.full_fill),
            ("Replace → Ack", &l.replace_ack),
            ("Cancel → Ack", &l.cancel_ack),
        ];
        append_tails(h, if dma { &metrics[..4] } else { &metrics });
        if let Some(limit) = ack_limit
            && !l.ack_service.0.is_empty()
        {
            let _ = write!(
                h,
                "<p>{} service Acks exceeded the {} µs reference used for the run p99 check.</p>",
                l.ack_service.above(limit),
                limit
            );
        }
    }
    append_seconds(h, &session.time_series);
    append_steps(h, session);
    h.push_str("</section>");
}

impl Bins {
    fn above(&self, limit: u64) -> u64 {
        self.0
            .iter()
            .filter(|(upper, _)| *upper > limit)
            .map(|(_, count)| count)
            .sum()
    }

    fn percentile(&self, count: u64, tail_denominator: u64) -> String {
        if count < tail_denominator {
            return "—".into();
        }
        let mut rank = count - count / tail_denominator;
        for &(upper, n) in &self.0 {
            if rank <= n {
                return fmt_us(upper);
            }
            rank -= n;
        }
        "—".into()
    }
}

fn append_tails(h: &mut String, metrics: &[(&str, &Bins)]) {
    h.push_str(
        "<table><tr><th>Timing</th><th>Samples</th><th>p50</th><th>p95</th><th>p99</th> \
        <th>p99.9</th><th>Max</th><th>&gt;100 µs</th><th>&gt;1 ms</th><th>&gt;10 ms</th></tr>",
    );
    for &(name, bins) in metrics {
        let Some(&(max, _)) = bins.0.last() else {
            let _ = write!(
                h,
                "<tr><td>{name}</td><td colspan=\"9\">No samples</td></tr>"
            );
            continue;
        };
        let n = bins.above(0);
        let _ = write!(
            h,
            "<tr><td>{name}</td><td>{n}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td> \
        <td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            bins.percentile(n, 2),
            bins.percentile(n, 20),
            bins.percentile(n, 100),
            bins.percentile(n, 1000),
            fmt_us(max),
            bins.above(100),
            bins.above(1000),
            bins.above(10000)
        );
    }
    h.push_str("</table>");
}

fn append_seconds(h: &mut String, series: &[TimeSeriesPoint]) {
    if let Some(peak) = series.iter().max_by_key(|p| p.tx_orders) {
        let _ = write!(
            h,
            "<p>Busiest second {} · {} orders sent · {} Acks · {} fills · {} open at the end of the interval</p>",
            peak.second, peak.tx_orders, peak.rx_acks, peak.rx_fills, peak.inflight
        );
    }
    let mut measured: Vec<_> = series.iter().filter(|p| p.p99_us > 0).collect();
    if measured.is_empty() {
        h.push_str("<p>No timed acknowledgements.</p>");
        return;
    }
    measured.sort_unstable_by_key(|p| (std::cmp::Reverse(p.p99_us), p.second));
    let peak = measured[0].p99_us;
    let _ = write!(
        h,
        "<h3>Service Ack p99 over time</h3><p>0 to {} s · peak {}</p> \
        <svg viewBox=\"0 0 900 80\" width=\"100%\" role=\"img\" aria-label=\"Peak p99 per time interval\">",
        series.last().map_or(0, |p| p.second + 1),
        fmt_us(peak)
    );
    let width = series.len().div_ceil(300);
    let bars = series.len().div_ceil(width);
    for (i, group) in series.chunks(width).enumerate() {
        let p99 = group.iter().map(|p| p.p99_us).max().unwrap_or_default();
        if p99 == 0 {
            continue;
        }
        let height = (p99 * 78 / peak).max(1);
        let _ = write!(
            h,
            "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{height}\" fill=\"#34d399\"><title>From second {} · peak {}</title></rect>",
            i * 900 / bars,
            80 - height,
            900 / bars - 1,
            group[0].second,
            fmt_us(p99)
        );
    }
    h.push_str(
        "</svg><h3>Slowest seconds by service Ack p99</h3> \
        <table><tr><th>Second</th><th>Target/s</th><th>Sent</th><th>Timed Acks</th><th>Fills</th> \
        <th>Rejects</th><th>Open</th><th>p50</th><th>p99</th></tr>",
    );
    for p in measured.into_iter().take(5) {
        let _ = write!(
            h,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            p.second,
            p.target_rate,
            p.tx_orders,
            p.timed_acks,
            p.rx_fills,
            p.rx_rejects,
            p.inflight,
            fmt_us(p.p50_us),
            fmt_us(p.p99_us)
        );
    }
    h.push_str("</table><p>With fewer than 100 timed Acks, the one-second p99 can equal the slowest reply.</p>");
}

fn append_steps(h: &mut String, s: &InitiatorData) {
    if s.steps.is_empty() {
        return;
    }
    h.push_str(
        "<h3>Capacity ladder</h3><table><tr><th>Step</th><th>Target/s</th><th>Actual/s</th> \
        <th>Sent</th><th>Rejects</th><th>Timed Acks</th><th>p99</th><th>&gt;1 ms</th></tr>",
    );
    for (step, bins) in s.steps.iter().zip(&s.step_ack_us) {
        let n = bins.above(0);
        let _ = write!(
            h,
            "<tr><td>{}</td><td>{}</td><td>{:.1}</td><td>{}</td><td>{}</td><td>{n}</td><td>{}</td><td>{}</td></tr>",
            step.step_index,
            step.target_rate,
            step.achieved_rate,
            step.orders_sent,
            step.rejects,
            bins.percentile(n, 100),
            bins.above(1000)
        );
    }
    h.push_str("</table>");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_exclude_the_boundary_and_percentiles_weight_each_sample() {
        let bins = Bins(vec![(50, 980), (100, 10), (1000, 9), (10001, 1)]);
        assert_eq!(bins.above(100), 10);
        assert_eq!(bins.above(1000), 1);
        assert_eq!(bins.percentile(1000, 100), "100 µs");
        assert_eq!(bins.percentile(1000, 1000), "1.00 ms");
        assert_eq!(Bins(vec![(50, 99)]).percentile(99, 100), "—");
    }
}
