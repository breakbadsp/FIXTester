//! Drops and restores the legs of two live sessions while orders are open, or restarts the OMS.
use super::super::outage::{self, Act, Case, Limits, Link, ORDERS, Outage, SCRIPTS};
use super::{
    CaptureLog, Legs, Outcome, Plan, SuiteOutput, Trace, elapsed, field_problem, line,
    result_problem,
};
use crate::counterparty::oms::{Leg, Msg, Options, Out, leg_name};
use crate::counterparty::{Lab, live::Captured};
use crate::dialect::Dialect;
use crate::model::Application;
use crate::transport::{Handle, Line};
use fix_dict::Version;
use fixreagent::{EventKind, Flow};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How long the OMS has to log on again when the run sets no time.
pub(super) const RECONNECT_MS: u64 = 60_000;
pub(super) const RECONNECT_MS_MAX: u64 = 3_600_000;
/// How long a person can take to stop the OMS, and to start it again.
const PERSON_MS: u64 = 300_000;
/// How long the restart command can take to stop the OMS.
const COMMAND_MS: u64 = 60_000;

/// The outages of one run.
#[derive(Debug)]
pub(super) struct Outages {
    pub which: Outage,
    /// The settings of the orders, or why they cannot run.
    pub options: std::result::Result<Options, String>,
    /// The restart command, when the run uses it.
    pub command: Option<String>,
    pub reconnect_ms: u64,
}

impl Outages {
    pub fn limits(&self) -> Limits {
        match self.which {
            Outage::Restart => Limits {
                reconnect_ms: self.reconnect_ms.max(PERSON_MS),
                restart_ms: PERSON_MS,
            },
            _ => Limits {
                reconnect_ms: self.reconnect_ms,
                restart_ms: COMMAND_MS,
            },
        }
    }
}

/// Both sessions keep their connection up until this is dropped.
struct Kept<'a>([&'a Handle; 2]);

impl<'a> Kept<'a> {
    fn new(handles: [&'a Handle; 2]) -> Self {
        for handle in handles {
            handle.set_line(Line::Keep);
        }
        Self(handles)
    }
}

impl Drop for Kept<'_> {
    fn drop(&mut self) {
        for handle in self.0 {
            handle.set_line(Line::Normal);
        }
    }
}

pub(super) fn run(lab: &Lab, legs: &Legs, plan: &Plan, outages: &Outages) -> SuiteOutput {
    let (client, venue) = (&legs.client.0, &legs.venue.0);
    let mut report = plan.report(client, venue);
    let reply_ms = outages.options.as_ref().map_or(0, |one| one.reply_ms);
    let mut capture = CaptureLog::new(client, venue, reply_ms);
    let mut problems = Vec::new();
    let mut fields = BTreeMap::new();
    if let Ok(options) = &outages.options {
        let orders = outage::orders(options);
        let rx = lab.tap.attach([client.id, venue.id]);
        let mut ids = super::OrderIds::default();
        let breaks = outages.which.breaks();
        for (at, kind) in breaks.iter().enumerate() {
            let result = &mut report.results[at];
            if let Some(reason) = &report.halted {
                result.reason = format!("Not run. {reason}");
                continue;
            }
            lab.progress(&format!(
                "OMS outage test · {}/{} · {}",
                at + 1,
                breaks.len(),
                kind.title()
            ));
            let mut case = Case::new(*kind, &SCRIPTS, &orders, at * ORDERS, outages.limits());
            let mut trace = Trace::default();
            let mut drive = Drive {
                lab,
                handles: [&legs.client.1, &legs.venue.1],
                versions: plan.versions,
                dialects: [client.profile.dialect(), venue.profile.dialect()],
                client: client.id,
                rx: &rx,
                capture: &mut capture,
                ids: &mut ids,
                command: outages.command.as_deref(),
                failed: None,
                acts: VecDeque::new(),
                burst: None,
            };
            let stopped = drive.case(&mut case, &mut trace);
            ids.finish();
            result.transcript = trace.transcript;
            result.settle(case.verdict(), stopped.as_deref());
            if result.outcome != Outcome::Skipped {
                problems.extend(result_problem(result, &trace.events));
            }
            for difference in &result.differences {
                field_problem(&mut fields, difference, &trace.received);
            }
            report.halted = stopped;
        }
        lab.tap.detach();
    }
    problems.extend(fields.into_values());
    SuiteOutput {
        report,
        client_rec: capture.client_rec,
        venue_rec: capture.venue_rec,
        problems,
        deliberate: BTreeSet::new(),
    }
}

struct Drive<'a> {
    lab: &'a Lab,
    handles: [&'a Handle; 2],
    versions: [Version; 2],
    dialects: [Dialect; 2],
    client: i64,
    rx: &'a Receiver<Captured>,
    capture: &'a mut CaptureLog,
    ids: &'a mut super::OrderIds,
    command: Option<&'a str>,
    /// Gets the reason when the restart command fails.
    failed: Option<Receiver<String>>,
    /// What the sessions did not take yet.
    acts: VecDeque<Act>,
    burst: Option<(Leg, Vec<Application>)>,
}

impl Drive<'_> {
    /// Runs one outage to its end. Returns why it could not finish, if it could not.
    fn case(&mut self, case: &mut Case<'_>, trace: &mut Trace) -> Option<String> {
        let _kept = Kept::new(self.handles);
        let start = Instant::now();
        loop {
            let now = elapsed(start);
            if let Some(reason) = self.interrupted(case) {
                return Some(reason);
            }
            let links = self.handles.map(|handle| {
                if handle.active() {
                    Link::Up
                } else if handle.offline() {
                    Link::Away
                } else {
                    Link::Between
                }
            });
            self.acts.extend(case.poll(now, links));
            if let Err(error) = self.act() {
                return Some(format!("FIXTester could not send: {error}"));
            }
            if let Some(reason) = case.stopped() {
                return Some(self.with_notices(reason));
            }
            if case.done(now) {
                return None;
            }
            match self.rx.recv_timeout(Duration::from_millis(5)) {
                Ok(event) => self.event(event, start, case, trace),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Some("Inconclusive. The capture queue overflowed.".into());
                }
            }
        }
    }

    fn interrupted(&self, case: &Case<'_>) -> Option<String> {
        if self.lab.stopped() {
            return Some("Stopped by the operator.".into());
        }
        for (handle, leg) in self.handles.iter().zip([Leg::Client, Leg::Venue]) {
            if !handle.running() {
                let name = leg_name(leg);
                return Some(format!("The {name} session stopped. {}", handle.notice()));
            }
        }
        // Once the OMS is back, the end of its start command says nothing.
        let failed = self.failed.as_ref().filter(|_| !case.resumed());
        failed.and_then(|failed| failed.try_recv().ok())
    }

    /// What FIXTester's own sessions say about a leg that did not return.
    fn with_notices(&self, reason: &str) -> String {
        let mut reason = reason.to_owned();
        for (handle, leg) in self.handles.iter().zip([Leg::Client, Leg::Venue]) {
            let notice = handle.notice();
            if !handle.active() && !notice.is_empty() {
                let name = leg_name(leg);
                reason = format!("{reason} The {name} session says: {notice}");
            }
        }
        reason
    }

    /// Does the acts in order, as far as the sessions take them now. Messages for one leg that
    /// follow each other go out together.
    fn act(&mut self) -> crate::Result<()> {
        loop {
            if let Some((leg, messages)) = self.burst.take()
                && let Err(back) = self.handles[leg.index()].try_burst(messages)
            {
                // The connection just ended, or the last messages are still going out.
                self.burst = Some((leg, back));
                return Ok(());
            }
            match self.acts.pop_front() {
                None => return Ok(()),
                Some(Act::Send(first)) => {
                    let leg = first.leg;
                    let mut messages = vec![self.message(first)?];
                    let next = |act: &mut Act| matches!(act, Act::Send(out) if out.leg == leg);
                    while let Some(Act::Send(out)) = self.acts.pop_front_if(next) {
                        messages.push(self.message(out)?);
                    }
                    self.burst = Some((leg, messages));
                }
                Some(Act::Cut(leg)) => self.handles[leg.index()].set_line(Line::Down),
                Some(Act::Up(leg)) => self.handles[leg.index()].set_line(Line::Keep),
                Some(Act::Restart) => self.restart(),
            }
        }
    }

    fn message(&self, out: Out) -> crate::Result<Application> {
        Application::new(self.versions[out.leg.index()], out.kind, out.fields)
    }

    fn restart(&mut self) {
        for handle in self.handles {
            handle.set_line(Line::Hold);
        }
        if let Some(command) = self.command {
            self.lab
                .progress("OMS outage test · The restart command of the test profile runs");
            self.failed = Some(run_command(command));
        } else {
            self.lab.progress(
                "OMS outage test · Restart the OMS now. The test waits until both sessions close and return.",
            );
        }
    }

    fn event(
        &mut self,
        (at, id, connection, kind): Captured,
        start: Instant,
        case: &mut Case<'_>,
        trace: &mut Trace,
    ) {
        if matches!(kind, EventKind::Tick) {
            return;
        }
        let event_id = self.capture.record(at, id, connection, kind.clone());
        let leg = if id == self.client {
            Leg::Client
        } else {
            Leg::Venue
        };
        let message = match kind {
            EventKind::Open => return case.opened(leg),
            EventKind::Message(message) => message,
            _ => return,
        };
        let Some(msg) = Msg::parse(self.dialects[leg.index()], &message.bytes) else {
            return;
        };
        let sent = message.flow != Flow::Received;
        let admin = super::super::ADMIN.contains(&msg.kind.as_str());
        let late = !admin && self.ids.is_late(leg, &msg, sent);
        // Heartbeats say nothing about the recovery.
        if !late && !matches!(msg.kind.as_str(), "0" | "1") {
            trace.events.push(event_id);
            trace
                .transcript
                .push(line(leg, &message.bytes, sent, start, at));
        }
        if !sent {
            if !admin && !late {
                trace.received.push((event_id, msg.clone()));
            }
            case.received(leg, &msg, late, elapsed(start));
        } else if !admin && !late {
            case.mix.sender(leg, &msg);
        }
    }
}

/// Starts the command of the person's own test profile. It may keep running as the OMS, so it
/// has no pipe to FIXTester and nothing stops it. The receiver gets the reason if it fails.
fn run_command(command: &str) -> Receiver<String> {
    let (tell, failed) = mpsc::channel();
    let (shell, flag) = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("/bin/sh", "-c")
    };
    let mut process = Command::new(shell);
    process
        .arg(flag)
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        // Ctrl+C in FIXTester's terminal must not stop the OMS.
        std::os::unix::process::CommandExt::process_group(&mut process, 0);
    }
    match process.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let end = child.wait();
                if !end.as_ref().is_ok_and(std::process::ExitStatus::success) {
                    let end = end.map_or_else(|error| error.to_string(), |s| s.to_string());
                    let _ = tell.send(format!("The restart command failed: {end}."));
                }
            });
        }
        Err(error) => {
            let _ = tell.send(format!("The restart command did not start: {error}."));
        }
    }
    failed
}
