//! The coordinator archives worker inputs after the timed run. Keep these out of
//! status polling and history lists, which only need the ordinary report.

use std::collections::BTreeMap;

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

use super::{StepSummary, TimeSeriesPoint, initiator::InitiatorOutcome, metrics::WorkerHistograms};

pub(super) const VERSION: u32 = 2;

// Inclusive upper bound and count. The enclosing field names the unit.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Bins(pub Vec<(u64, u64)>);

impl From<&Histogram<u64>> for Bins {
    fn from(hist: &Histogram<u64>) -> Self {
        Self(
            hist.iter_recorded()
                .map(|bin| (bin.value_iterated_to(), bin.count_at_value()))
                .collect(),
        )
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Latencies {
    pub ack_service: Bins,
    pub ack_corrected: Bins,
    pub first_fill: Bins,
    pub full_fill: Bins,
    pub replace_ack: Bins,
    pub cancel_ack: Bins,
}

impl From<&WorkerHistograms> for Latencies {
    fn from(h: &WorkerHistograms) -> Self {
        Self {
            ack_service: (&h.ack_service).into(),
            ack_corrected: (&h.ack_corrected).into(),
            first_fill: (&h.first_fill).into(),
            full_fill: (&h.full_fill).into(),
            replace_ack: (&h.replace_ack).into(),
            cancel_ack: (&h.cancel_ack).into(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct InitiatorData {
    pub profile_id: i64,
    pub warmup_orders: u64,
    pub steady_secs: f64,
    pub replaces_acked: u64,
    pub cancels_acked: u64,
    pub reject_reasons: BTreeMap<String, u64>,
    pub time_series: Vec<TimeSeriesPoint>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub intervals_ns: super::interval::Series,
    pub steps: Vec<StepSummary>,
    pub step_ack_us: Vec<Bins>,
    pub latency_us: Option<Latencies>,
}

impl From<InitiatorOutcome> for InitiatorData {
    fn from(o: InitiatorOutcome) -> Self {
        Self {
            profile_id: o.stats.profile_id,
            warmup_orders: o.warmup_orders,
            steady_secs: o.steady_secs,
            replaces_acked: o.replaces_acked,
            cancels_acked: o.cancels_acked,
            reject_reasons: o.reject_reasons,
            time_series: o.time_series,
            intervals_ns: o.intervals_ns.unwrap_or_default(),
            steps: o.step_summaries,
            step_ack_us: o.step_ack_us,
            latency_us: o.histograms.as_ref().map(Into::into),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct DmaData {
    pub partial_fill_return: Bins,
    pub full_fill_return: Bins,
    pub combined_ack: Bins,
    pub broker_ack: Bins,
    pub broker_first_fill: Bins,
    pub broker_full_fill: Bins,
    pub pending_new: Option<Bins>,
    pub order_forward: Bins,
    pub ack_return: Bins,
    pub fill_return: Bins,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Measurements {
    pub version: u32,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dma_intervals_ns: super::interval::Series,
    pub initiators: Vec<InitiatorData>,
    pub dma_us: Option<DmaData>,
}
