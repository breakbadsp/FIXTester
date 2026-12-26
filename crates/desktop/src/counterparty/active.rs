use super::{input, runner::Lab};
use crate::{
    Result, invalid,
    model::{MESSAGE_MAX, now},
    store::{Reset, SavedProfile, Store},
};
use fixreagent::{
    Action, ConnectionId, Event, EventId, EventKind, Flow, Mode, Outcome, Plan, PlanOptions,
    Profile, RecordedMessage, Recording, Scenario,
};
use serde::Serialize;
use std::{
    fmt::Write as _,
    io::{ErrorKind, Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

#[derive(Debug, Serialize)]
pub struct Preview {
    pub target: String,
    pub scenario: Option<Scenario>,
    pub include_isolated: bool,
    pub isolated: bool,
    pub frames: Vec<String>,
    pub reply_ms: u64,
}

pub fn scenarios(include_isolated: bool) -> Vec<Scenario> {
    fixreagent::catalogue()
        .filter(|s| s.mode == Mode::Active || (include_isolated && s.mode == Mode::Isolated))
        .map(|s| s.scenario)
        .collect()
}

fn target(saved: &SavedProfile) -> String {
    let p = &saved.profile;
    format!(
        "{} · {} → {} · {} · {}s",
        input::version(saved).begin_string(),
        p.sender,
        p.target,
        p.address,
        p.heartbeat
    )
}

fn plan(saved: &SavedProfile, scenario: Scenario, reply_ms: u64) -> Result<(Profile, Plan)> {
    let p = &saved.profile;
    if p.role != fix_session::Role::Initiator {
        return Err(invalid("Choose a dedicated test initiator."));
    }
    if !(1..=60_000).contains(&reply_ms) {
        return Err(invalid("Use a deadline of 1 to 60000 ms."));
    }
    let utc = i64::try_from(now().0).map_err(|_| invalid("Invalid system time"))?;
    let mut options = PlanOptions::new(&p.sender, &p.target, utc);
    options.heartbeat_secs = p.heartbeat.into();
    options.seed = now().0;
    options.reply_ms = reply_ms;
    options.isolated = scenario.specification().mode == Mode::Isolated;
    let profile = Profile::standard(input::version(saved));
    let plan = profile.plan(scenario, &options).map_err(invalid)?;
    Ok((profile, plan))
}

fn plan_frames(plan: &Plan) -> Result<Vec<String>> {
    // Preview the library's actual templates, including deliberate wire damage.
    let value = serde_json::to_value(plan).map_err(|e| invalid(e.to_string()))?;
    let mut frames = Vec::new();
    for step in value["steps"]
        .as_array()
        .ok_or_else(|| invalid("Missing plan steps"))?
    {
        let sends: Vec<RecordedMessage> =
            serde_json::from_value(step["send"].clone()).map_err(|e| invalid(e.to_string()))?;
        for m in sends {
            frames.push(crate::store::escape(&m.bytes).replace("\\x01", "|"));
        }
    }
    Ok(frames)
}

fn check_fresh(store: &Store, saved: &SavedProfile) -> Result<()> {
    let cp = store.checkpoint(saved.id)?;
    if cp.seq.next_sender != 1 || cp.seq.next_target != 1 || cp.reset != Reset::None {
        return Err(invalid(
            "Choose a fresh test profile with both sequences at 1 and no pending reset.",
        ));
    }
    Ok(())
}

pub fn preview(
    store: &Store,
    saved: &SavedProfile,
    scenario: Scenario,
    reply_ms: u64,
) -> Result<Preview> {
    check_fresh(store, saved)?;
    let (_, plan) = plan(saved, scenario, reply_ms)?;
    let frames = plan_frames(&plan)?;
    Ok(Preview {
        target: format!(
            "#{} · {} · {scenario:?} · {reply_ms} ms",
            saved.id,
            target(saved)
        ),
        scenario: Some(scenario),
        include_isolated: scenario.specification().mode == Mode::Isolated,
        reply_ms,
        frames,
        isolated: scenario.specification().mode == Mode::Isolated,
    })
}

pub fn preview_all(
    store: &Store,
    saved: &SavedProfile,
    include_isolated: bool,
    reply_ms: u64,
) -> Result<Preview> {
    check_fresh(store, saved)?;
    let list = scenarios(include_isolated);
    let mut frames = Vec::new();
    for scenario in &list {
        let (_, plan) = plan(saved, *scenario, reply_ms)?;
        frames.push(format!("--- {scenario:?} ---"));
        frames.extend(plan_frames(&plan)?);
    }
    let scope = if include_isolated {
        "All (incl. isolated)"
    } else {
        "All safe"
    };
    Ok(Preview {
        target: format!(
            "#{} · {} · {scope} ({}) · {reply_ms} ms",
            saved.id,
            target(saved),
            list.len()
        ),
        scenario: None,
        include_isolated,
        isolated: include_isolated,
        frames,
        reply_ms,
    })
}

/// How one scenario ended.
pub(super) struct End {
    /// The plan reached a pass or a fail.
    scored: bool,
    pub text: String,
}

impl End {
    fn early(text: impl Into<String>) -> Self {
        Self {
            scored: false,
            text: text.into(),
        }
    }
}

struct Exchange {
    stream: TcpStream,
    start: Instant,
    pending: Vec<u8>,
    last_read: u64,
    utc: Vec<u64>,
    log: Recording,
}

impl Exchange {
    fn elapsed(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn send(&mut self, mut message: RecordedMessage) -> Result<()> {
        let mut n = 0;
        while n < message.bytes.len() {
            match self.stream.write(&message.bytes[n..]) {
                Ok(0) | Err(_) => break,
                Ok(written) => n += written,
            }
        }
        message.flow = if n == message.bytes.len() {
            Flow::Sent
        } else if n == 0 {
            Flow::Failed
        } else {
            Flow::Partial
        };
        let complete = message.flow == Flow::Sent;
        self.utc.push(now().0);
        self.log
            .push_message(self.elapsed(), message)
            .map_err(invalid)?;
        if !complete {
            return Err(invalid(format!("Write stopped after {n} bytes. No retry.")));
        }
        Ok(())
    }

    fn receive(&mut self, deadline: u64, lab: &Lab) -> Result<Option<&'static str>> {
        let mut buf = [0; 8192];
        loop {
            if lab.stopped() {
                return Ok(Some("Stopped during observation."));
            }
            let room = buf.len().min(MESSAGE_MAX - self.pending.len());
            match self.stream.read(&mut buf[..room]) {
                Ok(0) => return Ok(Some("Inconclusive. Peer closed the connection.")),
                Ok(n) => {
                    let at = self.elapsed();
                    let utc = now().0;
                    self.last_read = at;
                    self.pending.extend_from_slice(&buf[..n]);
                    while !self.pending.is_empty() {
                        match fix_codec::frame_with_checksum(&self.pending, MESSAGE_MAX) {
                            Ok(Some(frame)) => {
                                let bytes = self.pending.drain(..frame.len).collect();
                                self.utc.push(utc);
                                self.log
                                    .push_message(at, RecordedMessage::wire(Flow::Received, bytes))
                                    .map_err(invalid)?;
                            }
                            Ok(None) if self.pending.len() < MESSAGE_MAX => break,
                            _ => return Ok(Some("Inconclusive. Unknown reply boundary.")),
                        }
                    }
                    // Score the entire deadline millisecond, even across TCP reads.
                    if at == deadline && self.elapsed() == deadline {
                        continue;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e.into()),
            }
            if self.elapsed() > deadline && self.log.header.end_ms <= deadline {
                if !self.pending.is_empty() {
                    return Ok(Some("Inconclusive. Unfinished frame at deadline."));
                }
                self.log.header.end_ms = deadline;
            }
            return Ok(None);
        }
    }

    fn drive(
        &mut self,
        lab: &Lab,
        profile: &Profile,
        plan: &Plan,
        scenario: Scenario,
    ) -> Result<End> {
        loop {
            if lab.stopped() {
                return Ok(End::early("Stopped. Observation ended early."));
            }
            if self.log.events.len() >= 512 {
                return Ok(End::early("Inconclusive. Reply limit reached."));
            }
            match plan.next(profile, &self.log).map_err(invalid)? {
                Action::Send { message } => {
                    if lab.stopped() {
                        return Ok(End::early("Stopped before send."));
                    }
                    self.send(message)?;
                }
                Action::Wait {
                    deadline_ms,
                    scenario: step,
                } => {
                    lab.progress(&format!("Waiting for {step:?} · deadline {deadline_ms} ms"));
                    if let Some(reason) = self.receive(deadline_ms, lab)? {
                        return Ok(End::early(reason));
                    }
                }
                Action::Done { outcome } => {
                    return Ok(End {
                        scored: matches!(outcome, Outcome::Pass | Outcome::Fail),
                        text: format!("{scenario:?} plan · {outcome:?}"),
                    });
                }
            }
        }
    }

    fn finish(mut self, id: i64) -> Result<Recording> {
        if !self.pending.is_empty() {
            let mut gap = self
                .log
                .events
                .last()
                .cloned()
                .ok_or_else(|| invalid("Missing send"))?;
            gap.id.0 += 1;
            gap.kind = fixreagent::EventKind::Gap;
            gap.elapsed_ms = self.last_read;
            self.log.events.push(gap);
            self.log
                .push_message(
                    self.last_read,
                    input::received(self.pending, "Incomplete frame"),
                )
                .map_err(invalid)?;
        }
        // The plan compares completed sends with its exact templates. Add capture metadata afterwards.
        for (index, event) in self.log.events.iter_mut().enumerate() {
            event.session = format!("test/{id}");
            if let fixreagent::EventKind::Message(m) = &mut event.kind {
                m.utc_ms = self.utc.get(index).and_then(|v| i64::try_from(*v).ok());
            }
        }
        Ok(self.log)
    }
}

pub(super) fn run(
    lab: &Lab,
    saved: &SavedProfile,
    scenario: Scenario,
    reply_ms: u64,
) -> Result<(Recording, End)> {
    lab.progress("Connecting to test initiator target");
    if lab.stopped() {
        return Err(invalid("Stopped before connecting."));
    }
    let stream = TcpStream::connect_timeout(&saved.profile.address, Duration::from_secs(3))?;
    stream.set_write_timeout(Some(Duration::from_millis(750)))?;
    stream.set_read_timeout(Some(Duration::from_millis(10)))?;
    let (profile, plan) = plan(saved, scenario, reply_ms)?;
    let mut exchange = Exchange {
        stream,
        start: Instant::now(),
        pending: Vec::new(),
        last_read: 0,
        utc: vec![],
        log: plan.recording(),
    };
    let end = exchange
        .drive(lab, &profile, &plan, scenario)
        .unwrap_or_else(|e| End::early(format!("Test error · {e}")));
    Ok((exchange.finish(saved.id)?, end))
}

pub(super) fn run_all(
    lab: &Lab,
    saved: &SavedProfile,
    include_isolated: bool,
    reply_ms: u64,
) -> Result<(Recording, String)> {
    let list = scenarios(include_isolated);
    let mut combined = input::empty(saved);
    combined.header.policy.reply_ms = reply_ms;
    let mut next_id = 1_u64;
    let mut offset_ms = 0_u64;
    let mut ran = 0_usize;
    let mut unscored = 0_usize;
    let mut errors = 0_usize;
    let mut last_error: Option<crate::Error> = None;

    for (index, &scenario) in list.iter().enumerate() {
        if lab.stopped() {
            break;
        }
        lab.progress(&format!(
            "Active regression · {}/{} · {scenario:?}",
            index + 1,
            list.len()
        ));
        match run(lab, saved, scenario, reply_ms) {
            Ok((log, end)) => {
                if end.scored {
                    ran += 1;
                } else {
                    unscored += 1;
                }
                let conn = ConnectionId(index as u64 + 1);
                let session = format!("test/{}", saved.id);
                for mut event in log.events {
                    event.id = EventId(next_id);
                    next_id += 1;
                    event.session.clone_from(&session);
                    event.connection = conn;
                    event.elapsed_ms = offset_ms.saturating_add(event.elapsed_ms);
                    combined.header.end_ms = combined.header.end_ms.max(event.elapsed_ms);
                    combined.events.push(event);
                }
                let end = offset_ms.saturating_add(log.header.end_ms);
                combined.header.end_ms = combined.header.end_ms.max(end);
                combined.events.push(Event {
                    id: EventId(next_id),
                    session,
                    connection: conn,
                    elapsed_ms: combined.header.end_ms,
                    kind: EventKind::Close,
                });
                next_id += 1;
                offset_ms = combined.header.end_ms.saturating_add(1);
            }
            Err(err) => {
                errors += 1;
                last_error = Some(err);
            }
        }
    }
    if combined.events.is_empty() {
        return Err(last_error.unwrap_or_else(|| invalid("No active tests ran.")));
    }
    let mut summary = format!(
        "Active regression · {ran}/{} scenarios completed",
        list.len()
    );
    for (count, label) in [(unscored, "inconclusive"), (errors, "connection error(s)")] {
        if count > 0 {
            let _ = write!(summary, " · {count} {label}");
        }
    }
    if lab.stopped() {
        summary.push_str(" · stopped");
    }
    Ok((combined, summary))
}
