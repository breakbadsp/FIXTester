//! Joins the initiators of a Step Ladder run at each step boundary. Each initiator reports
//! its part of a step; when every initiator still in the run has reported, the gate adds
//! the merged row to the live Capacity Ladder table. With Drain between steps on, it also
//! judges the row and then releases the next step, or tells the initiators to stop.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::capacity::{self, Capacity, StepVerdict};
use super::config::{InjectionMode, LoadConfig, ScheduleKind, SlaTargets};
use super::dma::DmaTracker;
use super::initiator::LiveCounters;
use super::metrics::StepSummary;

#[derive(Debug)]
struct Settings {
    sla: SlaTargets,
    open_loop: bool,
    /// Steps drain before the next starts, so each row is final when it is published.
    drains: bool,
    stop_at_first_fail: bool,
}

#[derive(Debug, Default)]
pub struct LadderGate {
    /// `None` for runs that are not a Step Ladder: the gate never waits.
    settings: Option<Settings>,
    state: Mutex<GateState>,
    /// Number of published rows. A waiting initiator starts step `n` when this is above `n`.
    released: AtomicUsize,
    stop: AtomicBool,
}

impl LadderGate {
    /// `initiators` are the profile IDs of the initiators in the run.
    pub(super) fn new(config: &LoadConfig, initiators: &[i64]) -> Self {
        let settings = match config.schedule {
            ScheduleKind::StepLadder {
                drain_secs,
                stop_at_first_fail,
                ..
            } => Some(Settings {
                sla: config.sla.clone(),
                open_loop: config.injection == InjectionMode::OpenLoop,
                drains: drain_secs > 0.0,
                stop_at_first_fail,
            }),
            _ => None,
        };
        Self {
            settings,
            state: Mutex::new(GateState {
                members: initiators
                    .iter()
                    .map(|&id| (id, Member::default()))
                    .collect(),
                ..GateState::default()
            }),
            ..Self::default()
        }
    }

    /// Adds the part of a step from initiator `member`. Each initiator reports its steps in order.
    pub(super) fn arrive(&self, member: i64, part: StepSummary, dma: Option<&Mutex<DmaTracker>>) {
        if self.settings.is_some() {
            let mut state = self.lock();
            state.arrive(member, part);
            self.publish(&mut state, dma);
        }
    }

    /// Removes an initiator that ended its run, so that no step waits for it.
    pub(super) fn leave(&self, member: i64, dma: Option<&Mutex<DmaTracker>>) {
        if self.settings.is_some() {
            let mut state = self.lock();
            state.members.entry(member).or_default().left = true;
            self.publish(&mut state, dma);
        }
    }

    pub(super) fn released(&self) -> usize {
        if self.settings.is_none() {
            return usize::MAX;
        }
        self.released.load(Ordering::Acquire)
    }

    pub(super) fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Published rows and, when steps drain, the capacity found so far.
    pub(super) fn snapshot(&self) -> (Vec<StepSummary>, Option<Capacity>) {
        let state = self.lock();
        (state.rows.clone(), state.capacity.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn publish(&self, state: &mut GateState, dma: Option<&Mutex<DmaTracker>>) {
        let Some(settings) = &self.settings else {
            return;
        };
        let mut published = false;
        while let Some(mut row) = state.take_complete() {
            if let Some(dma) = dma {
                row.dma = Some(
                    dma.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .step_p99(row.step_index as u64),
                );
            }
            state.rows.push(row);
            published = true;
        }
        if !published {
            return;
        }
        if settings.drains {
            state.capacity = capacity::evaluate(&settings.sla, &mut state.rows, settings.open_loop);
            if settings.stop_at_first_fail
                && state
                    .rows
                    .iter()
                    .any(|r| r.verdict.is_some_and(|v| v != StepVerdict::Pass))
            {
                self.stop.store(true, Ordering::Release);
            }
        }
        self.released.store(state.rows.len(), Ordering::Release);
    }
}

/// Ends an initiator's membership in the gate when it is dropped, also on an error or a panic.
pub(super) struct LadderMember {
    pub live: Arc<LiveCounters>,
    pub profile_id: i64,
}

impl Drop for LadderMember {
    fn drop(&mut self) {
        self.live
            .ladder
            .leave(self.profile_id, self.live.dma.as_ref());
    }
}

#[derive(Debug, Default)]
struct Member {
    /// Highest step index that this initiator reported.
    reported: usize,
    left: bool,
}

#[derive(Debug, Default)]
struct GateState {
    members: BTreeMap<i64, Member>,
    /// Merged parts of each step not yet published, by 1-based step index.
    pending: BTreeMap<usize, StepSummary>,
    rows: Vec<StepSummary>,
    capacity: Option<Capacity>,
}

impl GateState {
    fn arrive(&mut self, member: i64, part: StepSummary) {
        let m = self.members.entry(member).or_default();
        m.reported = m.reported.max(part.step_index);
        match self.pending.entry(part.step_index) {
            Entry::Occupied(mut e) => e.get_mut().absorb(&part),
            Entry::Vacant(e) => {
                e.insert(part);
            }
        }
    }

    /// The lowest pending step, once every initiator still in the run has reported it.
    fn take_complete(&mut self) -> Option<StepSummary> {
        let entry = self.pending.first_entry()?;
        let step = *entry.key();
        self.members
            .values()
            .all(|m| m.left || m.reported >= step)
            .then(|| entry.remove())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::load::capacity::StepDrain;

    fn part(step: usize, ack_p99_us: u64, open_orders: u64) -> StepSummary {
        StepSummary {
            step_index: step,
            target_rate: 10,
            achieved_rate: 10.0,
            orders_sent: 10,
            p50_us: ack_p99_us / 2,
            p99_us: ack_p99_us,
            p99_9_us: ack_p99_us,
            drain: Some(StepDrain {
                secs: 0.1,
                open_orders,
            }),
            ..StepSummary::default()
        }
    }

    fn ladder(drain_secs: f64, stop_at_first_fail: bool, initiators: &[i64]) -> LadderGate {
        let config = LoadConfig {
            schedule: ScheduleKind::StepLadder {
                start_rate: 10,
                end_rate: 30,
                step_rate: 10,
                step_secs: 1.0,
                drain_secs,
                stop_at_first_fail,
            },
            sla: SlaTargets {
                max_p99_ack_us: Some(1_000),
                ..SlaTargets::default()
            },
            ..LoadConfig::default()
        };
        LadderGate::new(&config, initiators)
    }

    #[test]
    fn a_step_is_published_only_when_every_initiator_reported_it() {
        let gate = ladder(5.0, false, &[1, 2]);
        gate.arrive(1, part(1, 400, 0), None);
        assert_eq!((gate.released(), gate.snapshot().0.len()), (0, 0));
        gate.arrive(2, part(1, 700, 2), None);
        let (rows, cap) = gate.snapshot();
        assert_eq!(gate.released(), 1);
        assert_eq!(
            (rows[0].target_rate, rows[0].orders_sent, rows[0].p99_us),
            (20, 20, 700)
        );
        assert!((rows[0].achieved_rate - 20.0).abs() < f64::EPSILON);
        assert_eq!(rows[0].drain.as_ref().unwrap().open_orders, 2);
        assert_eq!(rows[0].verdict, Some(StepVerdict::Fail));
        assert!(cap.unwrap().limit_found);
    }

    #[test]
    fn stop_at_first_fail_stops_before_the_next_step_is_released() {
        let gate = ladder(5.0, true, &[1]);
        gate.arrive(1, part(1, 400, 0), None);
        assert!(!gate.stop_requested());
        assert_eq!(gate.released(), 1);
        gate.arrive(1, part(2, 4_000, 0), None);
        assert!(gate.stop_requested());
        assert_eq!(gate.released(), 2);
    }

    #[test]
    fn without_stop_at_first_fail_a_failed_step_does_not_stop_the_run() {
        let gate = ladder(5.0, false, &[1]);
        gate.arrive(1, part(1, 4_000, 0), None);
        assert_eq!(gate.snapshot().0[0].verdict, Some(StepVerdict::Fail));
        assert!(!gate.stop_requested());
    }

    #[test]
    fn without_drain_rows_are_published_but_not_judged() {
        let gate = ladder(0.0, false, &[1]);
        gate.arrive(1, part(1, 4_000, 0), None);
        let (rows, cap) = gate.snapshot();
        assert_eq!((rows.len(), rows[0].verdict, cap), (1, None, None));
    }

    #[test]
    fn an_initiator_that_leaves_releases_the_step_it_held() {
        let gate = ladder(5.0, false, &[1, 2]);
        gate.arrive(1, part(1, 400, 0), None);
        gate.leave(2, None);
        assert_eq!(gate.released(), 1);
    }

    #[test]
    fn an_initiator_that_reports_and_leaves_does_not_stand_in_for_the_others() {
        let gate = ladder(0.0, false, &[1, 2]);
        gate.arrive(1, part(1, 400, 0), None);
        gate.leave(1, None);
        assert_eq!(gate.released(), 0);
        gate.arrive(2, part(1, 400, 0), None);
        assert_eq!(gate.snapshot().0[0].orders_sent, 20);
    }

    #[test]
    fn a_run_that_is_not_a_ladder_never_waits() {
        let gate = LadderGate::new(&LoadConfig::default(), &[1]);
        assert_eq!(gate.released(), usize::MAX);
        gate.arrive(1, part(1, 400, 0), None);
        assert!(gate.snapshot().0.is_empty());
    }

    #[test]
    fn rows_include_the_dma_p99_of_their_step() {
        let gate = ladder(5.0, false, &[1]);
        let dma = Mutex::new(DmaTracker::new(4).unwrap());
        let t = std::time::Instant::now();
        {
            let mut tracker = dma.lock().unwrap();
            tracker.start(t, false).unwrap();
            tracker.order_sent("A", t, false, Some(1));
            tracker.order_received("A", t + std::time::Duration::from_micros(30));
        }
        gate.arrive(1, part(1, 400, 0), Some(&dma));
        let row = gate.snapshot().0.remove(0);
        assert_eq!(row.dma.unwrap().forward_p99_us, Some(30));
    }

    #[test]
    fn a_member_guard_leaves_the_gate_when_dropped() {
        let live = Arc::new(LiveCounters {
            ladder: ladder(5.0, false, &[1, 2]),
            ..LiveCounters::default()
        });
        live.ladder.arrive(1, part(1, 400, 0), None);
        drop(LadderMember {
            live: Arc::clone(&live),
            profile_id: 2,
        });
        assert_eq!(live.ladder.released(), 1);
    }

    proptest! {
        /// Initiators report steps in order and then leave, in any interleaving. With drain on,
        /// an initiator reports step k only after step k-1 was released. Every reported step is
        /// published once, in order, only after each initiator still in the run reported it,
        /// and no part arrives for a step that was already published.
        #[test]
        fn rows_publish_once_in_order_and_only_with_every_part(
            reported in proptest::collection::vec(0usize..4, 1..4),
            turns in proptest::collection::vec(0usize..8, 0..200),
            drains in any::<bool>(),
        ) {
            let n = reported.len();
            let id = |m: usize| i64::try_from(m).unwrap();
            let mut state = GateState {
                members: (0..n).map(|m| (id(m), Member::default())).collect(),
                ..GateState::default()
            };
            let mut next = vec![1usize; n];
            let mut left = vec![false; n];
            let mut published = Vec::new();
            let mut turns = turns;
            for _ in 0..n * 6 {
                turns.extend(0..n);
            }
            for t in turns {
                let m = t % n;
                if left[m] {
                    continue;
                }
                if next[m] <= reported[m] {
                    if drains && next[m] > state.rows.len() + 1 {
                        continue;
                    }
                    prop_assert!(next[m] > state.rows.len(), "part for a published step");
                    state.arrive(id(m), part(next[m], 1, 0));
                    next[m] += 1;
                } else {
                    left[m] = true;
                    state.members.get_mut(&id(m)).unwrap().left = true;
                }
                while let Some(row) = state.take_complete() {
                    let step = row.step_index;
                    let parts = (0..n).filter(|&i| next[i] > step).count() as u64;
                    for i in 0..n {
                        prop_assert!(left[i] || next[i] > step, "published before all parts");
                    }
                    prop_assert_eq!(row.orders_sent, parts * 10);
                    published.push(step);
                    state.rows.push(row);
                }
            }
            let expected: Vec<usize> = (1..=*reported.iter().max().unwrap()).collect();
            prop_assert_eq!(published, expected);
        }
    }
}
