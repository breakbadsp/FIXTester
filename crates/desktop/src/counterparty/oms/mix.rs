//! Several scenarios at the same time on the same two sessions. A seed fixes the order in which
//! the requests and the venue replies go out, and each received message goes to the order that
//! it belongs to. A message that fits one order but carries the ID of another names both.
use super::{
    Key, Leg, Msg, Options, Order, Out, Request, Run, SCALE, Scenario, Step, Taken, Verdict, Wait,
    Want, faulty, kind_name, leg_name, parse_qty, profile, script::Reply,
};
use crate::model::sendable;
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;

/// The most orders that a run can keep open at the same time.
pub const ORDERS_MAX: usize = 10;

/// A small generator, so that a seed gives the same mix in every build.
pub(super) struct Rng(u64);

impl Rng {
    pub fn new(seed: u32, round: usize) -> Self {
        Self(u64::from(seed) << 20 ^ round as u64)
    }

    /// A number below `limit`, by SplitMix64.
    pub fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        usize::try_from(z % limit.max(1) as u64).unwrap_or_default()
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for last in (1..items.len()).rev() {
            items.swap(last, self.below(last + 1));
        }
    }
}

/// Splits `items` into rounds of at most `size`, in a random order. No round is much smaller than
/// another, so an order runs alone only when there is one.
pub(super) fn rounds(mut items: Vec<usize>, size: usize, seed: u32) -> Vec<Vec<usize>> {
    Rng::new(seed, 0).shuffle(&mut items);
    let count = items.len().div_ceil(size.max(1));
    (0..count)
        .map(|round| items.iter().skip(round).step_by(count).copied().collect())
        .collect()
}

/// Gives each order of a round its own quantity. It is the only value that names an order on the
/// venue leg before the OMS has shown which ClOrdID it uses, and it makes every CumQty and
/// LeavesQty different.
pub(super) fn own_quantities(options: &mut [Options]) {
    let mut used = Vec::with_capacity(options.len());
    for one in options {
        while used.contains(&one.qty) {
            one.qty += one.lot * 10;
        }
        used.push(one.qty);
    }
}

/// The quantity pairs a venue order with its client order, so the profile cannot free it.
pub(super) fn check<'o>(mut options: impl Iterator<Item = &'o Options>) -> crate::Result<()> {
    let free = options.any(|one| {
        ["D", "AB"].iter().any(|kind| {
            let rules = profile::rules_of(one, Leg::Venue);
            let want = profile::rule(rules, one.venue, kind, Key::Tag(38));
            want.is_some_and(|want| *want != Want::Same)
        })
    });
    if free {
        return Err(crate::invalid(
            "Several orders at the same time need the client's OrderQty (38) at the venue, because it tells them apart. Remove its expected value.",
        ));
    }
    Ok(())
}

/// How one message fits what an order waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fit {
    /// The order waits for exactly this message.
    Yes,
    /// The order can take it without a fault, for example an answer of the OMS's own.
    Allowed,
    /// The order waits for something else.
    No,
}

/// A message that fits one order and has the ID of another.
#[derive(Debug)]
struct Crossed {
    fits: usize,
    reached: usize,
    text: String,
    /// The step at which `fits` waited for it. It lost the message only if it failed there.
    step: usize,
}

#[derive(Debug)]
pub(super) struct Mix<'a> {
    pub runs: Vec<Run<'a>>,
    /// Which run may start its next step, in this order. Empty for a run on its own.
    pub turns: VecDeque<usize>,
    alone: bool,
    /// The first order that used an ID which must be unique on its leg.
    ids: HashMap<(u32, String), usize>,
    /// MsgSeqNum on the client leg of each request, for a business reject that names no order.
    requests: HashMap<String, usize>,
    crossed: Vec<Crossed>,
    /// Each new order that reached the venue, by its ClOrdID there, and the run that answers for
    /// it. One that no run took over is also here by the OrderID that the venue gave it.
    arrived: Vec<(String, usize)>,
    /// Cancels of the new orders that no run took over.
    refused: Vec<Out>,
    place: String,
}

impl<'a> Mix<'a> {
    /// One scenario on its own. Each message belongs to it.
    pub fn alone(run: Run<'a>) -> Self {
        Self {
            runs: vec![run],
            turns: VecDeque::new(),
            alone: true,
            ids: HashMap::new(),
            requests: HashMap::new(),
            crossed: Vec::new(),
            arrived: Vec::new(),
            refused: Vec::new(),
            place: String::new(),
        }
    }

    /// `place` names the round in the reason of a failure.
    pub fn new(runs: Vec<Run<'a>>, rng: &mut Rng, place: String) -> Self {
        let mut turns: Vec<usize> = Vec::new();
        for (index, run) in runs.iter().enumerate() {
            // The last turn closes the order.
            turns.extend(std::iter::repeat_n(index, run.steps.len() + 1));
        }
        rng.shuffle(&mut turns);
        Self::in_turn(runs, turns, place)
    }

    /// `turns` names the run of each step, in order.
    pub fn in_turn(mut runs: Vec<Run<'a>>, turns: Vec<usize>, place: String) -> Self {
        for run in &mut runs {
            run.turns = Some(0);
        }
        Self {
            runs,
            turns: turns.into(),
            alone: false,
            ids: HashMap::new(),
            requests: HashMap::new(),
            crossed: Vec::new(),
            arrived: Vec::new(),
            refused: Vec::new(),
            place,
        }
    }

    pub fn done(&self, now: u64) -> bool {
        self.runs.iter().all(|run| run.done(now))
    }

    /// Advances every run. The seed alone decides the order of the messages to send: a turn waits
    /// for the turns before it, also when the OMS answers another order first.
    pub fn poll(&mut self, now: u64) -> Vec<Out> {
        let mut out = std::mem::take(&mut self.refused);
        loop {
            for index in 0..self.runs.len() {
                out.extend(self.runs[index].poll(now));
                out.extend(self.tidy(index, now));
            }
            let Some(&next) = self.turns.front() else {
                return out;
            };
            let run = &mut self.runs[next];
            if run.end.is_none() {
                let waits = run.waiting.is_some() || !run.later.is_empty();
                if (waits && !run.ahead) || run.turns != Some(0) {
                    return out;
                }
                run.turns = Some(1);
            }
            self.turns.pop_front();
        }
    }

    /// A failed or refused run stops its script. The venue then cancels its open order.
    fn tidy(&mut self, index: usize, now: u64) -> Option<Out> {
        let run = &mut self.runs[index];
        let stopped = run.failure.is_some() || run.declined.is_some();
        if self.alone || !stopped || !run.order.open() {
            return None;
        }
        run.ignore_rest = true;
        let mut order = run.order.clone();
        let out = reply(run, &mut order, Reply::UnsolicitedCancel, now);
        run.order = order;
        Some(out)
    }

    /// The venue cancels a new order that no run took over: one with a wrong field, a second one,
    /// or one that came too late. Nothing else would close it.
    fn refuse(&mut self, index: usize, msg: &Msg, now: u64) {
        let run = &mut self.runs[index];
        let order_id = run.next_id("V");
        self.arrived.push((order_id.clone(), index));
        let mut order = Order::new(
            run.options,
            run.order.price,
            run.order.spec,
            run.order.expire_date.clone(),
            order_id,
        );
        order.venue.start(msg.get(11).unwrap_or_default());
        for (tag, own) in [(55, &mut order.venue_symbol), (54, &mut order.side)] {
            if let Some(value) = msg.get(tag).filter(|value| sendable(value)) {
                value.clone_into(own);
            }
        }
        let qty = msg.get(38).and_then(parse_qty).map(|qty| qty / SCALE);
        if let Some(qty) = qty.and_then(|qty| u64::try_from(qty).ok()) {
            order.qty = qty;
        }
        let out = reply(run, &mut order, Reply::UnsolicitedCancel, now);
        self.refused.push(out);
    }

    /// The run that sent this message, by the IDs on it.
    pub fn sender(&mut self, leg: Leg, msg: &Msg) -> usize {
        let found = self.by_id(leg, msg).unwrap_or_default();
        if leg == Leg::Client
            && let Some(seq) = msg.get(34)
        {
            self.requests.insert(seq.to_owned(), found);
        }
        found
    }

    /// The run whose own ID the message carries. A new venue order has no known ID yet.
    pub fn by_id(&self, leg: Leg, msg: &Msg) -> Option<usize> {
        let tags: &[u32] = match msg.kind.as_str() {
            "j" => &[379],
            "F" | "G" | "AC" => &[41, 11],
            _ => &[11, 41],
        };
        let owner = |id: &str| {
            self.runs.iter().position(|run| {
                let chain = match leg {
                    Leg::Client => &run.order.client,
                    Leg::Venue => &run.order.venue,
                };
                let mass = match leg {
                    Leg::Client => &run.order.mass.0,
                    Leg::Venue => &run.order.mass.1,
                };
                chain.used.iter().any(|used| used == id) || (!id.is_empty() && mass == id)
            })
        };
        tags.iter()
            .find_map(|&tag| owner(msg.get(tag)?))
            .or_else(|| {
                let business = leg == Leg::Client && msg.kind == "j";
                business
                    .then(|| self.requests.get(msg.get(45)?))
                    .flatten()
                    .copied()
            })
            .or_else(|| {
                let arrived = |tag| {
                    let id = msg.get(tag).filter(|_| leg == Leg::Venue)?;
                    let mut arrived = self.arrived.iter();
                    arrived.find(|(own, _)| own == id).map(|(_, run)| *run)
                };
                arrived(11).or_else(|| arrived(37))
            })
    }

    /// Gives a received message to its order. Returns the runs that it concerns, the owner first.
    pub fn received(&mut self, leg: Leg, msg: Msg, now: u64) -> Vec<usize> {
        if self.alone {
            self.runs[0].received(leg, msg);
            return vec![0];
        }
        if leg == Leg::Client || !matches!(msg.kind.as_str(), "D" | "AB") {
            return self.deliver(leg, msg, false, now);
        }
        let placed = |mix: &Self| {
            let runs = mix.runs.iter();
            runs.filter(|run| !run.order.venue.current.is_empty())
                .count()
        };
        let before = placed(self);
        let concerned = self.deliver(leg, msg.clone(), true, now);
        let id = msg.get(11).unwrap_or_default().to_owned();
        self.arrived.push((id, concerned[0]));
        if placed(self) == before {
            self.refuse(concerned[0], &msg, now);
        }
        concerned
    }

    fn deliver(&mut self, leg: Leg, msg: Msg, new_order: bool, now: u64) -> Vec<usize> {
        let text = msg.summary();
        let owner = if new_order {
            self.by_terms(&msg)
        } else {
            self.by_id(leg, &msg)
        };
        let fit = owner.map_or(Fit::No, |owner| {
            // What still arrives for a stopped order says nothing new.
            let run = &self.runs[owner];
            if run.failure.is_some() || run.declined.is_some() {
                Fit::Yes
            } else {
                self.fit(owner, leg, &msg, now)
            }
        });
        // The first new order of a run is its own, also with a wrong field.
        let first = new_order && owner.is_some_and(|owner| self.awaits_new(owner));
        let meant = if fit == Fit::Yes || first {
            None
        } else {
            self.meant(owner, leg, &msg, new_order, now)
        };
        if let (Some(fits), Some(reached)) = (meant, owner) {
            self.crossed.push(Crossed {
                fits,
                reached,
                text: text.clone(),
                step: self.runs[fits].step,
            });
        }
        // It can be the OMS's own answer to this order, unless the other one then misses it.
        let meant = meant.filter(|_| fit == Fit::No);
        // An unknown ID goes to the order that the message fits, which says what it expected.
        let index = owner.or(meant).unwrap_or_else(|| self.stray(leg));
        if let Some(meant) = meant.filter(|meant| *meant != index) {
            let reason = if new_order {
                format!(
                    "A second new order for {} reached the venue: {text}. At this time {} has not reached it.",
                    self.runs[index].options.qty,
                    self.name(meant)
                )
            } else {
                format!(
                    "{text} on the {} leg has the ID of this order, but it fits {}.",
                    leg_name(leg),
                    self.name(meant)
                )
            };
            self.stop(index, now, reason);
            return vec![index, meant];
        }
        if let Some((other, reason)) = self.shared_id(index, leg, &msg) {
            self.stop(index, now, reason);
            return vec![index, other];
        }
        let sums = self.sums(index, leg, &msg);
        let run = &mut self.runs[index];
        let failed = run.failure.is_some();
        run.received(leg, msg);
        // Read it now, so that a failure can name the order that it mixes up. This run has no
        // turn, so it sends nothing.
        let sent = run.poll(now);
        debug_assert_eq!(sent, []);
        if !failed && let (Some(reason), Some(sums)) = (&mut run.failure, sums) {
            let _ = write!(reason, " {sums}");
        }
        vec![index]
    }

    /// The order that a message with a wrong ID belongs to, by everything but its IDs.
    fn meant(
        &self,
        owner: Option<usize>,
        leg: Leg,
        msg: &Msg,
        new_order: bool,
        now: u64,
    ) -> Option<usize> {
        (0..self.runs.len())
            .filter(|&index| Some(index) != owner)
            .find(|&index| {
                if new_order {
                    return self.awaits_new(index);
                }
                let own = self.with_ids_of(index, leg, msg);
                self.fit(index, leg, &own, now) == Fit::Yes
            })
    }

    fn awaits_new(&self, index: usize) -> bool {
        let waiting = &self.runs[index].waiting;
        matches!(waiting, Some((Wait::Venue(Request::New), _)))
    }

    fn stop(&mut self, index: usize, now: u64, reason: String) {
        let run = &mut self.runs[index];
        if run.failure.is_none() {
            run.closing = false;
            run.fail(now, reason);
        }
    }

    /// The order of a new venue order: by the client's ClOrdID if the OMS keeps it, or by its
    /// quantity, which no other order of the round has.
    fn by_terms(&self, msg: &Msg) -> Option<usize> {
        let qty = msg.get(38).and_then(parse_qty);
        let kept = |run: &Run<'_>| msg.get(11) == Some(&run.order.client.current);
        let same = |run: &Run<'_>| qty == Some(u128::from(run.options.qty) * SCALE);
        let mut runs = self.runs.iter();
        let kept = runs.position(kept);
        kept.or_else(|| self.runs.iter().position(same))
    }

    /// The order that must answer for a message which fits none: the first that waits on this
    /// leg, or the first that is not over.
    pub fn stray(&self, leg: Leg) -> usize {
        let waits = |run: &Run<'_>| match &run.waiting {
            Some((Wait::Venue(_), _)) => leg == Leg::Venue,
            Some((Wait::Client(_) | Wait::Refusal(_), _)) => leg == Leg::Client,
            None => false,
        };
        let runs = &self.runs;
        runs.iter()
            .position(waits)
            .or_else(|| runs.iter().position(|run| run.end.is_none()))
            .unwrap_or_default()
    }

    /// Tries the message on a copy of the run.
    pub fn fit(&self, index: usize, leg: Leg, msg: &Msg, now: u64) -> Fit {
        let mut run = self.runs[index].clone();
        let unread = run.inbox[leg.index()].len();
        run.received(leg, msg.clone());
        if run.inbox[leg.index()].len() == unread {
            return Fit::Allowed;
        }
        let Some((wait, _)) = run.waiting.take() else {
            return if leg == Leg::Client && msg.local_pending() {
                Fit::Allowed
            } else {
                Fit::No
            };
        };
        let here = match wait {
            Wait::Venue(_) => Leg::Venue,
            Wait::Client(_) | Wait::Refusal(_) => Leg::Client,
        };
        if here != leg {
            let allowed = leg == Leg::Client && (msg.local_pending() || run.own_answer(&wait, now));
            return if allowed { Fit::Allowed } else { Fit::No };
        }
        match run.take(&wait) {
            Taken::Match(msg) if run.check(&wait, &msg).is_ok() => Fit::Yes,
            Taken::Empty => Fit::Allowed,
            Taken::Match(_) | Taken::Unexpected(_) => Fit::No,
        }
    }

    /// The message with the IDs that this order expects on it.
    fn with_ids_of(&self, index: usize, leg: Leg, msg: &Msg) -> Msg {
        let run = &self.runs[index];
        let mut msg = msg.clone();
        let mut put = |tag: u32, value: Option<&str>| {
            let field = msg.fields.iter_mut().find(|(t, _)| *t == tag);
            if let (Some(field), Some(value)) = (field, value) {
                value.clone_into(&mut field.1);
            }
        };
        match (&run.waiting, leg) {
            (Some((Wait::Client(report), _)), Leg::Client) => {
                put(11, Some(&report.client.0));
                put(41, report.client.1.as_deref());
                put(37, run.client_order.as_deref());
                put(379, Some(&report.client.0));
                let fill = report.reference.and_then(|i| run.order.fills.get(i));
                put(19, fill.and_then(|fill| fill.client_exec.as_deref()));
            }
            (Some((Wait::Venue(request), _)), Leg::Venue) => {
                put(41, Some(&run.order.venue.current));
                if *request == Request::Status {
                    put(11, Some(&run.order.venue.current));
                }
            }
            _ => {}
        }
        msg
    }

    /// Two orders cannot share an OrderID or an ExecID on the client leg, or a ClOrdID on the
    /// venue leg.
    pub fn shared_id(&mut self, index: usize, leg: Leg, msg: &Msg) -> Option<(usize, String)> {
        let (tag, name) = match (leg, msg.kind.as_str()) {
            // A rejected order can have a placeholder in place of an OrderID.
            (Leg::Client, "8") if msg.get(150) != Some("8") && msg.get(39) != Some("8") => {
                let rules = profile::rules_of(self.runs[index].options, leg);
                let version = self.runs[index].options.client;
                let order = profile::rule(rules, version, "8", Key::Tag(37));
                if self.first_use(index, 17, msg).is_some() || order == Some(&Want::Any) {
                    (17, "ExecID (17)")
                } else {
                    (37, "OrderID (37)")
                }
            }
            (Leg::Venue, "D" | "AB" | "F" | "G" | "AC") => (11, "ClOrdID (11)"),
            _ => return None,
        };
        let other = self.first_use(index, tag, msg)?;
        Some((
            other,
            format!(
                "{} on the {} leg: {name} is {:?}, and {} already has it. Each order needs its own.",
                kind_name(&msg.kind),
                leg_name(leg),
                msg.get(tag).unwrap_or_default(),
                self.name(other)
            ),
        ))
    }

    /// Records an ID. Returns the other order that used it first.
    fn first_use(&mut self, index: usize, tag: u32, msg: &Msg) -> Option<usize> {
        let id = msg.get(tag)?;
        // Placeholders of reports that name no order or execution.
        if matches!(id, "" | "0" | "NONE" | "UNKNOWN") {
            return None;
        }
        let first = *self.ids.entry((tag, id.to_owned())).or_insert(index);
        (first != index).then_some(first)
    }

    /// Says that a wrong CumQty is the CumQty of other orders, or includes it.
    pub fn sums(&self, index: usize, leg: Leg, msg: &Msg) -> Option<String> {
        if leg != Leg::Client || msg.kind != "8" {
            return None;
        }
        let actual = msg.get(14).and_then(parse_qty)?;
        let cum = |i: usize| u128::from(self.runs[i].order.cum) * SCALE;
        let own = cum(index);
        let others: Vec<usize> = (0..self.runs.len())
            .filter(|&i| i != index && cum(i) > 0)
            .collect();
        if let Some(&other) = others.iter().find(|&&i| actual == cum(i) && actual != own) {
            return Some(format!("This is the CumQty of {}.", self.name(other)));
        }
        if let Some(&other) = others.iter().find(|&&i| actual == own + cum(i)) {
            return Some(format!("This CumQty includes {}.", self.name(other)));
        }
        let all: u128 = others.iter().map(|&i| cum(i)).sum();
        (!others.is_empty() && actual == own + all).then(|| {
            let names: Vec<_> = others.iter().map(|&i| self.name(i)).collect();
            format!("This CumQty includes {}.", names.join(", "))
        })
    }

    /// The order as a person finds it on both legs. It has no ID, because an ID differs in the
    /// next run and a baseline comparison reads this text.
    pub fn name(&self, index: usize) -> String {
        let run = &self.runs[index];
        format!("the order for {} ({})", run.options.qty, run.title)
    }

    pub fn verdict(&self, index: usize) -> Verdict {
        let mut verdict = self.judge(index);
        if self.alone || verdict.pass {
            return verdict;
        }
        let others: Vec<_> = (0..self.runs.len())
            .filter(|&i| i != index)
            .map(|i| self.name(i))
            .collect();
        let _ = write!(verdict.reason, " {}", self.place);
        if !others.is_empty() {
            let _ = write!(verdict.reason, " At the same time: {}.", others.join(", "));
        }
        verdict
    }

    /// The verdict of one order, and the order that it was mixed up with.
    pub fn judge(&self, index: usize) -> Verdict {
        let run = &self.runs[index];
        let mut verdict = run.verdict();
        if self.alone || verdict.pass {
            return verdict;
        }
        let arrived = self.arrived.iter().any(|(_, owner)| *owner == index);
        if !arrived && !run.asked.is_empty() && run.failure.is_some() {
            verdict.notes.push(
                "The order never reached the venue, so it can still be open in the OMS.".into(),
            );
        }
        for crossed in &self.crossed {
            let lost = &self.runs[crossed.fits];
            if lost.failure.is_none() || lost.step != crossed.step {
                continue;
            }
            if crossed.fits == index {
                let _ = write!(
                    verdict.reason,
                    " {} fits this order but has the ID of {}.",
                    crossed.text,
                    self.name(crossed.reached)
                );
            } else if crossed.reached == index && verdict.declined {
                verdict.declined = false;
                verdict.reason = format!(
                    "{} has the ID of this order, but it fits {}, which did not get it.",
                    crossed.text,
                    self.name(crossed.fits)
                );
            }
        }
        verdict
    }
}

/// The venue's reply about an order of this run, outside the script.
pub(super) fn reply(run: &mut Run<'_>, order: &mut Order, reply: Reply, now: u64) -> Out {
    let report = order.apply(reply);
    let exec_id = run.next_id("E");
    let time = run.time(now);
    let mut fields = order.venue_report(&report, run.options.venue, &exec_id, &time);
    run.append_venue_extra(report.kind(), &mut fields);
    Out {
        leg: Leg::Venue,
        kind: report.kind(),
        fields: faulty::can_send(fields),
    }
}

/// FIXTester sends a wrong message in this scenario. The message can lack the field that names its
/// order, and the scenario judges and closes the order itself.
pub(super) fn judges_itself(scenario: Scenario) -> bool {
    scenario.steps().iter().any(|step| step.is_faulty())
}

/// The scenario cannot run beside another order. A mass cancel closes each order in the symbol.
pub(super) fn runs_alone(scenario: Scenario) -> bool {
    judges_itself(scenario)
        || scenario
            .steps()
            .contains(&Step::Client(Request::MassCancel))
}
