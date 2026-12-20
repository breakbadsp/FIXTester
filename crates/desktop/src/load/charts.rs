//! Only chart inputs go into a shared view. Omit FIX tags, profile settings and order data.
use serde::Serialize;

use super::interval::Series;
use super::measurements::{Bins, Measurements};
use super::{BenchmarkReport, StepSummary, TimeSeriesPoint};

pub(crate) const SCRIPT: &str = include_str!("charts.js");

#[derive(Serialize)]
pub(super) struct ChartRun<'a> {
    id: &'a str,
    name: &'a str,
    origin_ms: Option<u64>,
    seconds: f64,
    warmup: f64,
    counters: &'a [TimeSeriesPoint],
    workers: Vec<Worker<'a>>,
    dma: &'a Series,
    ladder: &'a [StepSummary],
}

#[derive(Serialize)]
struct Worker<'a> {
    profile_id: i64,
    intervals_ns: &'a Series,
    step_ack_us: &'a [Bins],
}

impl<'a> ChartRun<'a> {
    pub fn new(r: &'a BenchmarkReport, data: &'a Measurements) -> Self {
        Self {
            id: &r.id,
            name: &r.name,
            origin_ms: r.series_origin_ms,
            seconds: r.series_secs,
            warmup: r.config.warmup_secs,
            counters: &r.time_series,
            workers: data
                .initiators
                .iter()
                .map(|worker| Worker {
                    profile_id: worker.profile_id,
                    intervals_ns: &worker.intervals_ns,
                    step_ack_us: &worker.step_ack_us,
                })
                .collect(),
            dma: &data.dma_intervals_ns,
            ladder: &r.capacity_ladder,
        }
    }
}

pub(super) fn append(html: &mut String, runs: &[ChartRun<'_>]) {
    let Ok(json) = serde_json::to_string(runs) else {
        html.push_str("<p>Cannot serialize the interval histograms.</p>");
        return;
    };
    html.push_str("<div id=\"benchmark-charts\"></div><script>");
    html.push_str(SCRIPT);
    html.push_str("\nbenchmarkCharts(document.getElementById('benchmark-charts'),");
    html.push_str(&json.replace('<', "\\u003c"));
    html.push_str(");</script>");
}
