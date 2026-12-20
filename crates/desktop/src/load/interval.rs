//! Per-worker one-second data. Keep the run-wide SLA histograms independent.
use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::Duration;

use hdrhistogram::Histogram;

use super::measurements::Bins;
use super::metrics::{new_hist, record_us};

pub(super) type Seconds = BTreeMap<u64, Bins>;
pub(super) type Series = BTreeMap<String, Seconds>;

// At most one snapshot per metric is in transit. A sampler never waits for storage.
#[derive(Debug, Clone)]
pub(super) struct Collector(SyncSender<Snapshot>);

type Recycled = (Buffer, Option<Bins>);

#[derive(Debug)]
struct Snapshot {
    buffer: Buffer,
    recycle: SyncSender<Recycled>,
}

// Charge the map entry as well as the bins. Leave space for the original measurements,
// counters and SQLite's transient copies when the archive is written.
pub(super) const BUDGET: usize = 4_000_000;

impl Collector {
    pub fn new(mut budget: usize) -> crate::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<Snapshot>(10);
        std::thread::Builder::new()
            .name("fix-intervals".into())
            .spawn(move || {
                for mut job in rx {
                    let bins = job.buffer.drain_bins();
                    let cost = bins.0.len() + 8;
                    let result = (cost <= budget).then_some(bins);
                    budget = budget.saturating_sub(cost);
                    let _ = job.recycle.send((job.buffer, result));
                }
            })?;
        Ok(Self(tx))
    }
}

#[derive(Debug)]
struct Buffer {
    us: Histogram<u64>,
    sub_us: Box<[u64; 1000]>,
}

impl Buffer {
    fn new() -> crate::Result<Self> {
        Ok(Self {
            us: new_hist()?,
            sub_us: Box::new([0; 1000]),
        })
    }

    fn drain_bins(&mut self) -> Bins {
        let mut bins = Vec::new();
        for bin in self.us.iter_recorded() {
            let us = bin.value_iterated_to();
            let mut count = bin.count_at_value();
            if us == 1 {
                // SLA histograms clamp sub-microsecond timings into the first bin.
                for (ns, n) in self.sub_us.iter_mut().enumerate().filter(|(_, n)| **n != 0) {
                    bins.push((ns as u64, *n));
                    count -= *n;
                    *n = 0;
                }
            }
            if count != 0 {
                bins.push((us * 1000, count));
            }
        }
        self.us.reset();
        Bins(bins)
    }
}

#[derive(Debug)]
pub(super) struct Interval {
    active: Buffer,
    spare: Option<Buffer>,
    pending: Option<(u64, Receiver<Recycled>)>,
    collector: Collector,
    seconds: Option<Seconds>,
}

impl Interval {
    pub fn new(collector: &Collector) -> crate::Result<Self> {
        Ok(Self {
            active: Buffer::new()?,
            spare: Some(Buffer::new()?),
            pending: None,
            collector: collector.clone(),
            seconds: Some(Seconds::new()),
        })
    }

    pub fn us(&self) -> &Histogram<u64> {
        &self.active.us
    }

    pub fn record(&mut self, elapsed: Duration, us: u64) {
        record_us(&mut self.active.us, us);
        if us == 0 {
            self.active.sub_us[elapsed.subsec_nanos() as usize] += 1;
        }
    }

    pub fn collect(&mut self, finished: bool) {
        if let Some((second, rx)) = self.pending.take() {
            let result = if finished {
                rx.recv().ok()
            } else {
                rx.try_recv().ok()
            };
            if let Some((buffer, Some(bins))) = result {
                self.spare = Some(buffer);
                if let Some(data) = &mut self.seconds {
                    match data.entry(second) {
                        std::collections::btree_map::Entry::Vacant(slot) => {
                            slot.insert(bins);
                        }
                        std::collections::btree_map::Entry::Occupied(mut slot) => {
                            slot.get_mut().0.extend(bins.0);
                        }
                    }
                }
            } else {
                self.seconds = None;
            }
        }
    }

    pub fn flush(&mut self, second: u64) {
        if self.active.us.is_empty() {
            return;
        }
        self.collect(false);
        if let Some(spare) = self.spare.take() {
            let buffer = std::mem::replace(&mut self.active, spare);
            let (recycle, rx) = mpsc::sync_channel(1);
            if self
                .collector
                .0
                .try_send(Snapshot { buffer, recycle })
                .is_ok()
            {
                self.pending = Some((second, rx));
            } else {
                self.seconds = None;
            }
        } else {
            self.active.us.reset();
        }
    }

    pub fn take(&mut self) -> Option<Seconds> {
        self.collect(true);
        self.seconds.take()
    }
}

pub(super) struct Lifecycle {
    pub ack_service: Interval,
    pub ack_corrected: Interval,
    pub first_fill: Interval,
    pub full_fill: Interval,
    pub replace_ack: Interval,
    pub cancel_ack: Interval,
}

impl Lifecycle {
    pub fn new(workers: usize, dma: bool) -> crate::Result<Self> {
        let collector = Collector::new(BUDGET / workers.max(1) / if dma { 2 } else { 1 })?;
        Ok(Self {
            ack_service: Interval::new(&collector)?,
            ack_corrected: Interval::new(&collector)?,
            first_fill: Interval::new(&collector)?,
            full_fill: Interval::new(&collector)?,
            replace_ack: Interval::new(&collector)?,
            cancel_ack: Interval::new(&collector)?,
        })
    }

    pub fn flush(&mut self, second: u64) {
        self.ack_service.flush(second);
        self.ack_corrected.flush(second);
        self.first_fill.flush(second);
        self.full_fill.flush(second);
        self.replace_ack.flush(second);
        self.cancel_ack.flush(second);
    }

    pub fn finish(mut self) -> Option<Series> {
        Some(
            [
                ("ack_service".into(), self.ack_service.take()?),
                ("ack_corrected".into(), self.ack_corrected.take()?),
                ("first_fill".into(), self.first_fill.take()?),
                ("full_fill".into(), self.full_fill.take()?),
                ("replace_ack".into(), self.replace_ack.take()?),
                ("cancel_ack".into(), self.cancel_ack.take()?),
            ]
            .into_iter()
            .filter(|(_, bins)| !bins.is_empty())
            .collect(),
        )
    }

    pub fn settle(&mut self) {
        for series in [
            &mut self.ack_service,
            &mut self.ack_corrected,
            &mut self.first_fill,
            &mut self.full_fill,
            &mut self.replace_ack,
            &mut self.cancel_ack,
        ] {
            series.collect(true);
        }
    }
}

pub(super) fn pool_acks<'a>(
    inits: &[super::InitiatorOutcome],
    points: impl Iterator<Item = &'a mut super::TimeSeriesPoint>,
) -> crate::Result<()> {
    let mut hist = new_hist()?;
    for point in points {
        for bins in inits.iter().filter_map(|o| {
            o.intervals_ns
                .as_ref()?
                .get("ack_service")?
                .get(&point.second)
        }) {
            for &(ns, n) in &bins.0 {
                hist.record_n((ns / 1000).max(1), n)
                    .map_err(|e| crate::invalid(e.to_string()))?;
            }
        }
        point.p50_us = hist.value_at_quantile(0.50);
        point.p99_us = hist.value_at_quantile(0.99);
        point.p99_9_us = hist.value_at_quantile(0.999);
        hist.reset();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exhausted_archive_never_publishes_partial_histograms() {
        let mut h = Interval::new(&Collector::new(9).unwrap()).unwrap();
        for t in 0..2 {
            h.record(Duration::from_micros(50), 50);
            h.flush(t);
            h.collect(true);
        }
        assert!(h.take().is_none());
    }

    #[test]
    fn intervals_preserve_short_samples_without_changing_sla_resolution() {
        let mut h = Interval::new(&Collector::new(BUDGET).unwrap()).unwrap();
        for ns in [420, 420, 1000, 2500] {
            h.record(Duration::from_nanos(ns), ns / 1000);
        }
        assert_eq!(h.us().count_at(1), 3);
        h.flush(0);
        h.flush(1);
        h.record(Duration::from_micros(1), 1);
        h.collect(true);
        h.flush(2);
        let bins = h.take().unwrap();
        assert_eq!(bins[&0].0, [(420, 2), (1000, 1), (2000, 1)]);
        assert!(!bins.contains_key(&1));
        assert_eq!(bins[&2].0, [(1000, 1)]);
    }
}
