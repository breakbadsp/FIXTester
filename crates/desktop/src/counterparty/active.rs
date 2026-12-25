use super::{input, runner::Lab};
use crate::{
    Result, invalid, logging,
    model::{MESSAGE_MAX, now},
    store::{Reset, SavedProfile, Store},
};
use fixreagent::{
    Action, Flow, Mode, Plan, PlanOptions, Profile, RecordedMessage, Recording, Scenario,
};
use serde::Serialize;
use std::{
    io::{ErrorKind, Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

#[derive(Debug, Serialize)]
pub struct Preview {
    pub target: String,
    pub scenario: Scenario,
    pub isolated: bool,
    pub frames: Vec<String>,
    pub reply_ms: u64,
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

pub fn preview(
    store: &Store,
    saved: &SavedProfile,
    scenario: Scenario,
    reply_ms: u64,
) -> Result<Preview> {
    let cp = store.checkpoint(saved.id)?;
    if cp.seq.next_sender != 1 || cp.seq.next_target != 1 || cp.reset != Reset::None {
        return Err(invalid(
            "Choose a fresh test profile with both sequences at 1 and no pending reset.",
        ));
    }
    let (_, plan) = plan(saved, scenario, reply_ms)?;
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
    Ok(Preview {
        target: format!(
            "#{} · {} · {scenario:?} · {reply_ms} ms",
            saved.id,
            target(saved)
        ),
        scenario,
        reply_ms,
        frames,
        isolated: scenario.specification().mode == Mode::Isolated,
    })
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
    ) -> Result<String> {
        loop {
            if lab.stopped() {
                return Ok("Stopped. Observation ended early.".into());
            }
            if self.log.events.len() >= 512 {
                return Ok("Inconclusive. Reply limit reached.".into());
            }
            match plan.next(profile, &self.log).map_err(invalid)? {
                Action::Send { message } => {
                    if lab.stopped() {
                        return Ok("Stopped before send.".into());
                    }
                    self.send(message)?;
                }
                Action::Wait {
                    deadline_ms,
                    scenario: step,
                } => {
                    lab.progress(&format!("Waiting for {step:?} · deadline {deadline_ms} ms"));
                    if let Some(reason) = self.receive(deadline_ms, lab)? {
                        return Ok(reason.into());
                    }
                }
                Action::Done { outcome } => return Ok(format!("{scenario:?} plan · {outcome:?}")),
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
) -> Result<(Recording, String)> {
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
    let status = exchange
        .drive(lab, &profile, &plan, scenario)
        .unwrap_or_else(|e| {
            tracing::error!(target: logging::CONFORMANCE, "Test stopped: {e}");
            format!("Test error · {e}")
        });
    Ok((exchange.finish(saved.id)?, status))
}
