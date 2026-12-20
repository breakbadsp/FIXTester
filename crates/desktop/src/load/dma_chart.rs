use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

use super::metrics::{HistogramBucket, MAX_HIST_US, build_log_buckets, new_hist, record_us};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DmaPoint {
    pub index: u64,
    pub count: u64,
    pub p99_us: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DmaChart {
    pub name: String,
    pub histogram: Vec<HistogramBucket>,
    pub seconds: Vec<DmaPoint>,
    pub steps: Vec<DmaPoint>,
}

#[derive(Debug)]
pub(super) struct PathTiming {
    pub total: Histogram<u64>,
    current: super::interval::Interval,
    second: u64,
    seconds: Vec<DmaPoint>,
    plot_seconds: bool,
    // Replies can arrive several steps late. Keep only populated bins for each send step.
    steps: BTreeMap<u64, BTreeMap<u64, u64>>,
}

impl PathTiming {
    pub fn new(collector: &super::interval::Collector, plot_seconds: bool) -> crate::Result<Self> {
        Ok(Self {
            total: new_hist()?,
            current: super::interval::Interval::new(collector)?,
            second: 0,
            seconds: Vec::new(),
            plot_seconds,
            steps: BTreeMap::new(),
        })
    }

    fn point(&self) -> DmaPoint {
        DmaPoint {
            index: self.second,
            count: self.current.us().len(),
            p99_us: self.current.us().value_at_quantile(0.99),
        }
    }

    pub fn record(&mut self, elapsed: Duration, at: Instant, start: Instant, step: Option<u64>) {
        let second = at.saturating_duration_since(start).as_secs();
        if second != self.second {
            if !self.current.us().is_empty() {
                if self.plot_seconds {
                    self.seconds.push(self.point());
                }
                self.current.flush(self.second);
            }
            self.second = second;
        }
        let us = u64::try_from(elapsed.as_micros())
            .unwrap_or(u64::MAX)
            .min(MAX_HIST_US);
        record_us(&mut self.total, us);
        self.current.record(elapsed, us);
        if let Some(step) = step {
            let upper = self.total.highest_equivalent(us.max(1));
            *self
                .steps
                .entry(step)
                .or_default()
                .entry(upper)
                .or_default() += 1;
        }
    }

    /// p99 of the orders sent in one ladder step, or `None` when the step has no samples.
    pub fn step_p99(&self, step: u64) -> Option<u64> {
        self.steps.get(&step).map(bins_p99)
    }

    pub fn take_intervals(&mut self) -> Option<super::interval::Seconds> {
        self.current.collect(true);
        self.current.flush(self.second);
        self.current.take()
    }

    pub fn chart(&self, name: &str) -> DmaChart {
        let mut seconds = self.seconds.clone();
        if !self.current.us().is_empty() {
            seconds.push(self.point());
        }
        let steps = self
            .steps
            .iter()
            .map(|(&index, bins)| DmaPoint {
                index,
                count: bins.values().sum(),
                p99_us: bins_p99(bins),
            })
            .collect();
        DmaChart {
            name: name.into(),
            histogram: build_log_buckets(&self.total),
            seconds,
            steps,
        }
    }
}

fn bins_p99(bins: &BTreeMap<u64, u64>) -> u64 {
    let count: u64 = bins.values().sum();
    let mut rank = count - count / 100;
    bins.iter()
        .find_map(|(&upper, &n)| {
            rank = rank.saturating_sub(n);
            (rank == 0).then_some(upper)
        })
        .unwrap_or_default()
}

pub const DMA_COLORS: [&str; 6] = [
    "#34d399", "#60a5fa", "#fbbf24", "#c084fc", "#fb7185", "#22d3ee",
];

#[derive(Debug)]
pub struct DmaPlot {
    pub title: &'static str,
    pub series: Vec<Vec<(u64, u64)>>,
    pub labels: Vec<(u64, String)>,
    pub max_x: u64,
    pub max_y: u64,
    pub scatter: bool,
}

impl DmaPlot {
    fn new(title: &'static str, series: Vec<Vec<(u64, u64)>>, scatter: bool) -> Self {
        let max_x = series
            .iter()
            .flatten()
            .map(|p| p.0)
            .max()
            .unwrap_or(0)
            .max(1);
        let max_y = series
            .iter()
            .flatten()
            .map(|p| p.1)
            .max()
            .unwrap_or(0)
            .max(1);
        Self {
            title,
            series,
            max_x,
            max_y,
            scatter,
            labels: vec![(0, "0".into()), (max_x, max_x.to_string())],
        }
    }
}

impl super::DmaReport {
    fn tail_plot(&self) -> DmaPlot {
        let mut tail = DmaPlot::new(
            "DMA latency by percentile (µs)",
            self.paths()
                .into_iter()
                .map(|(_, q)| {
                    q.tail()
                        .into_iter()
                        .enumerate()
                        .filter_map(|(i, (us, _))| (q.count >= 1).then_some((i as u64, us)))
                        .collect()
                })
                .collect(),
            false,
        );
        tail.labels = ["p50", "p90", "p95", "p99", "p99.9", "p99.99", "Max"]
            .into_iter()
            .enumerate()
            .map(|(i, l)| (i as u64, l.into()))
            .collect();
        tail.max_x = 6;
        tail
    }

    pub fn plots(&self, run: &super::BenchmarkReport) -> Vec<DmaPlot> {
        let mut plots = vec![self.tail_plot()];
        if self.charts.is_empty() {
            return plots;
        }
        plots.push(DmaPlot::new(
            "DMA p99 (µs) by receipt second",
            self.charts
                .iter()
                .map(|c| c.seconds.iter().map(|p| (p.index, p.p99_us)).collect())
                .collect(),
            false,
        ));
        plots.push(DmaPlot::new(
            "DMA p99 (µs) by orders sent per second",
            self.charts
                .iter()
                .map(|c| {
                    c.seconds
                        .iter()
                        .map(|p| {
                            let rate = run
                                .time_series
                                .binary_search_by_key(&p.index, |s| s.second)
                                .map_or(0, |i| run.time_series[i].tx_orders);
                            (rate, p.p99_us)
                        })
                        .collect()
                })
                .collect(),
            true,
        ));
        if !run.capacity_ladder.is_empty() {
            plots.push(DmaPlot::new(
                "DMA p99 (µs) by send step target (orders/s)",
                self.charts
                    .iter()
                    .map(|c| {
                        c.steps
                            .iter()
                            .filter_map(|p| {
                                run.capacity_ladder
                                    .iter()
                                    .find(|s| s.step_index as u64 == p.index)
                                    .map(|s| (s.target_rate, p.p99_us))
                            })
                            .collect()
                    })
                    .collect(),
                false,
            ));
        }
        plots
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_p99_drops_the_slowest_one_percent_of_the_step() -> crate::Result<()> {
        let mut path = PathTiming::new(&super::super::interval::Collector::new(1024)?, true)?;
        let start = Instant::now();
        for us in 1..=200 {
            path.record(Duration::from_micros(us), start, start, Some(1));
        }
        // 200 samples: p99 is the 198th value.
        assert_eq!(path.step_p99(1), Some(198));
        assert_eq!(path.step_p99(2), None);
        Ok(())
    }
}
