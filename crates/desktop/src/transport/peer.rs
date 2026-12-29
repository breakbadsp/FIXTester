use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use fix_codec::{Decoder, Message, UtcMillis, frame, frame_with_checksum, tag};
use fix_session::{
    Config, DisconnectReason, Disposition, Event, Role, Session, SessionTime, State,
};

use super::line::{Line, Outbox, Resend, keep};
use super::sync::{TAG_NEXT_EXPECTED_MSG_SEQ_NUM, parse_expected_seq};
use super::{Command, Control, POLL, Phase, Send, SendRequest};
use crate::model::{
    Application, MESSAGE_MAX, OrderKind, OrderValues, Profile,
    execution::automation::{Automation, Plan, SKIPPED},
    now,
};
use crate::store::{
    Checkpoint, Direction, Packet, Reset, SEQ_MAX, SavedProfile, Store, Transition,
};
use crate::{Error, Result, invalid, logging};

const CHUNK: usize = 8192;
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_millis(750);

pub(super) enum ConnectOutcome {
    Done,
    RetryWithSender(u64),
}

#[derive(Debug, Default)]
struct AutoMatchState {
    /// The MsgSeqNum used on our Logon, for loop-safe outbound auto-matching.
    sent_logon_seq: Option<u64>,
    /// Outbound sequence requested by peer Logout when auto-match is active.
    retry_with_sender: Option<u64>,
    matched_inbound: Option<u64>,
    matched_outbound: Option<u64>,
}

struct Peer<'a> {
    capture: crate::counterparty::Connection,
    stream: TcpStream,
    epoch: Instant,
    session: Session,
    /// The peer Logon must have ResetSeqNumFlag=Y: the operator armed a reset.
    reset_expected: bool,
    /// The reset state that each commit stores with the sequence numbers.
    reset: Reset,
    sync: AutoMatchState,
    decoder: Decoder,
    input: Vec<u8>,
    output: Vec<u8>,
    store: &'a mut Store,
    saved: &'a SavedProfile,
    control: &'a Control,
    outbox: &'a mut Outbox,
    automation: Option<Automation<'a>>,
}

pub(super) fn connect(
    stream: TcpStream,
    store: &mut Store,
    saved: &SavedProfile,
    control: &Control,
    prior_matched_outbound: Option<u64>,
    outbox: &mut Outbox,
) -> Result<ConnectOutcome> {
    stream.set_read_timeout(Some(POLL))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    stream.set_nodelay(true)?;
    let profile = &saved.profile;
    let checkpoint = store.checkpoint(saved.id)?;
    let auto_match = control.auto_matching();
    if checkpoint.reset == Reset::Unconfirmed && !auto_match {
        return Err(invalid(super::UNCONFIRMED_RESET));
    }
    let armed = !auto_match && checkpoint.reset == Reset::Armed;
    let sends_reset = armed && profile.role == Role::Initiator;
    let mut config = session_config(profile, sends_reset);
    config.host_resends = control.line.get() != Line::Normal;
    let sent_logon_seq = (profile.role == Role::Initiator).then_some(if sends_reset {
        1
    } else {
        checkpoint.seq.next_sender
    });
    let mut peer = Peer {
        capture: store.lab.tap.connect(saved.id),
        stream,
        epoch: Instant::now(),
        session: Session::new(config, checkpoint.seq),
        reset_expected: armed,
        // The first commit of an initiator reserves its reset Logon. Until a
        // valid reply arrives, the outcome at the peer is not known.
        reset: if sends_reset {
            Reset::Unconfirmed
        } else if auto_match {
            Reset::None
        } else {
            checkpoint.reset
        },
        sync: AutoMatchState {
            sent_logon_seq,
            retry_with_sender: None,
            matched_inbound: None,
            matched_outbound: prior_matched_outbound,
        },
        decoder: profile.dialect().decoder(),
        input: Vec::with_capacity(MESSAGE_MAX + CHUNK),
        output: Vec::new(),
        store,
        saved,
        control,
        outbox,
        automation: control.rules.as_ref().map(Automation::new),
    };
    control.update(|status| status.notice.clear());
    let time = peer.time();
    peer.session.on_connected_at(time);
    peer.commit(time.utc, None, None)?;
    let result = peer.run();
    if !peer.input.is_empty() && !matches!(result, Err(Error::Database(_))) {
        let raw = std::mem::take(&mut peer.input);
        peer.capture.incomplete(&raw);
        peer.commit(now(), Some((&raw, "Incomplete frame")), None)?;
    }
    if let Some(expected) = peer.sync.retry_with_sender {
        return Ok(ConnectOutcome::RetryWithSender(expected));
    }
    result?;
    if peer.session.state() == State::Active
        || peer.sync.matched_inbound.is_some()
        || peer.sync.matched_outbound.is_some()
    {
        control.finish_one_shot_match();
    }
    Ok(ConnectOutcome::Done)
}

fn session_config(profile: &Profile, sends_reset: bool) -> Config {
    let mut config = Config::new(
        profile.role,
        profile.version.begin_string().as_bytes(),
        profile.sender.as_bytes(),
        profile.target.as_bytes(),
    );
    config.heartbeat_interval_ms = u64::from(profile.heartbeat) * 1000;
    config.reset_on_logon = sends_reset;
    config.logout_timeout_ms = 1500;
    config.message_len_max = MESSAGE_MAX;
    config.output_len_max = 4 * MESSAGE_MAX;
    config
}

impl Peer<'_> {
    fn time(&self) -> SessionTime {
        SessionTime {
            elapsed_ms: u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX),
            utc: now(),
        }
    }

    fn run(&mut self) -> Result<()> {
        let mut chunk = [0; CHUNK];
        let mut partial_since = None::<Instant>;
        while !self.session.disconnect_requested() {
            if self.control.force_stopping() {
                break;
            }
            if self.control.stopping() && !self.stop()? {
                break;
            }
            // Read it before the queue, so that a message which came first still goes out. A kept
            // line leaves a command in the queue until the Logon.
            let line = self.control.line.get();
            let ready = line == Line::Normal || self.session.state() == State::Active;
            if ready && let Ok(command) = self.control.commands.try_recv() {
                match command {
                    Command::App(request) => self.send(*request)?,
                    Command::Burst(messages) => self.send_burst(messages)?,
                    Command::TestRequest => self.send_admin_command(true)?,
                    Command::Heartbeat => self.send_admin_command(false)?,
                }
            } else if line == Line::Down {
                break;
            }
            let time = self.time();
            if self
                .session
                .next_deadline_ms()
                .is_some_and(|due| due <= time.elapsed_ms)
            {
                self.session.on_timer_at(time);
                self.commit(time.utc, None, None)?;
                continue;
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    if self.control.stopping() {
                        break;
                    }
                    return Err(invalid("Peer closed the TCP connection."));
                }
                Ok(count) => {
                    self.input.extend_from_slice(&chunk[..count]);
                    self.capture.read(&self.input);
                    if self.receive()? || self.input.is_empty() {
                        partial_since = None;
                    }
                    if !self.input.is_empty() {
                        partial_since.get_or_insert_with(Instant::now);
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) =>
                {
                    if self.input.is_empty() {
                        self.capture.tick();
                    }
                }
                Err(error) => return Err(error.into()),
            }
            if partial_since.is_some_and(|start| start.elapsed() > FRAME_TIMEOUT) {
                return Err(invalid(
                    "The peer did not finish a FIX frame within five seconds.",
                ));
            }
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<bool> {
        match self.session.state() {
            State::Active => {
                let time = self.time();
                self.session.logout_at(time, b"");
                self.commit(time.utc, None, None)?;
                Ok(true)
            }
            State::LogoutSent => Ok(true),
            _ => Ok(false),
        }
    }

    fn receive(&mut self) -> Result<bool> {
        let mut bytes = std::mem::take(&mut self.input);
        let mut offset = 0;
        let result = self.receive_frames(&bytes, &mut offset);
        bytes.drain(..offset);
        self.input = bytes;
        result.map(|()| offset > 0)
    }

    fn receive_frames(&mut self, bytes: &[u8], offset: &mut usize) -> Result<()> {
        while *offset < bytes.len() {
            let rest = &bytes[*offset..];
            if self.session.disconnect_requested() {
                *offset = bytes.len();
                return self.commit(now(), Some((rest, "After disconnect")), None);
            }
            let framed = match frame_with_checksum(rest, MESSAGE_MAX) {
                Ok(Some(framed)) => framed,
                Ok(None) => return Ok(()),
                Err(error) => {
                    *offset = bytes.len();
                    self.commit(now(), Some((rest, "Invalid frame")), None)?;
                    return Err(invalid(format!("Invalid FIX frame: {error:?}")));
                }
            };
            *offset += framed.len;
            let raw = &rest[..framed.len];
            if framed.checksum.is_ok() {
                self.receive_message(raw)?;
            } else {
                self.commit(now(), Some((raw, "Invalid checksum")), None)?;
            }
        }
        Ok(())
    }

    fn receive_message(&mut self, raw: &[u8]) -> Result<()> {
        let time = self.time();
        let Ok(message) = self.decoder.decode(raw) else {
            return self.commit(time.utc, Some((raw, "Invalid fields")), None);
        };
        let auto_match = self.control.auto_matching();
        if let Err(error) = check_receive(
            self.session.state(),
            self.reset_expected,
            auto_match,
            &message,
        ) {
            self.commit(time.utc, Some((raw, "Rejected input")), None)?;
            return Err(error);
        }
        let expected_sender_override = prepare_auto_match(
            &mut self.session,
            &self.saved.profile,
            auto_match,
            &message,
            &mut self.sync,
        );
        log_reject(self.saved.id, &message);
        let reset_mode_target = (message.msg_type() == tag::msg_type::SEQUENCE_RESET
            && message.fields().get_bool(tag::GAP_FILL_FLAG) == Some(false))
        .then(|| self.session.sequence_numbers().next_target);
        let disposition = self.session.on_message_at(time, &message);
        apply_auto_match_after(
            &mut self.session,
            self.control,
            &message,
            expected_sender_override,
            &mut self.reset,
            &mut self.sync,
        );
        if self.session.state() == State::Active {
            self.reset = Reset::None;
        }
        let plan = match &mut self.automation {
            Some(automation)
                if disposition == Disposition::Deliver
                    && self.session.state() == State::Active
                    && !self.control.stopping() =>
            {
                automation.plan(self.saved.profile.version, &message, || {
                    self.store.next_order_id(time.utc)
                })
            }
            _ => Ok(None),
        };
        let note = match &plan {
            Err(Error::Invalid(reason)) => format!("{SKIPPED}{reason}"),
            _ => "Received".into(),
        };
        self.commit_transition(time.utc, Some((raw, &note)), None, reset_mode_target)?;
        self.answer_resend_request(time)?;
        match plan {
            Ok(Some(plan)) => self.send_automatic(time, plan),
            Err(Error::Invalid(_)) => {
                self.control.update(|status| status.notice = note);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Sends the kept messages of the range again and skips the others.
    fn answer_resend_request(&mut self, time: SessionTime) -> Result<()> {
        let Some(range) = self.session.take_resend_request() else {
            return Ok(());
        };
        let outbox = std::mem::take(self.outbox);
        let mut result = Ok(());
        for part in outbox.answer(range) {
            let written = match part {
                Resend::Message(seq, original, message) => {
                    let kind = message.kind.as_bytes();
                    self.session
                        .resend_app_at(time, seq, original, kind, |body| {
                            for (tag, value) in &message.fields {
                                body.field(*tag, value.as_bytes());
                            }
                        })
                }
                Resend::GapFill(from, to) => self.session.gap_fill_at(time, from, to),
            };
            result = written
                .map_err(|error| invalid(format!("Cannot answer the ResendRequest: {error:?}")))
                .and_then(|()| self.commit(time.utc, None, None));
            if result.is_err() {
                break;
            }
        }
        *self.outbox = outbox;
        result
    }

    fn send_admin_command(&mut self, test_request: bool) -> Result<()> {
        let time = self.time();
        let result = if test_request {
            self.session.send_test_request_at(time)
        } else {
            self.session.send_heartbeat_at(time)
        };
        match result {
            Ok(_) => {
                let commit_result = self.commit(time.utc, None, None);
                let label = if test_request {
                    "TestRequest sent."
                } else {
                    "Heartbeat sent."
                };
                self.control.update(|status| {
                    status.completed += 1;
                    status.notice = commit_result
                        .as_ref()
                        .err()
                        .map_or_else(|| label.into(), ToString::to_string);
                    status.send_error = commit_result.as_ref().err().map(ToString::to_string);
                });
                commit_result
            }
            Err(error) => {
                self.complete_command(Some(format!("Cannot send admin message: {error:?}")));
                Ok(())
            }
        }
    }

    fn send_automatic(&mut self, time: SessionTime, mut plan: Plan) -> Result<()> {
        // Build the complete response before writing any frame. A write failure
        // ends the connection and drops all simulated order state.
        let applications = std::mem::take(&mut plan.reports)
            .into_iter()
            .map(|report| {
                self.prepare(Send::Execution(report), time.utc)
                    .map(|(message, _)| message)
            })
            .collect::<Result<Vec<_>>>()?;
        if self.control.stopping() {
            return Ok(());
        }
        for application in applications {
            self.queue_application(time, &application)?;
            self.commit(time.utc, None, None)?;
        }
        if let Some(automation) = &mut self.automation {
            automation.apply(plan);
        }
        self.control
            .update(|status| status.notice = "Automation sent a response.".into());
        Ok(())
    }

    fn queue_application(&mut self, time: SessionTime, application: &Application) -> Result<()> {
        self.session
            .send_app_at(time, application.kind.as_bytes(), |body| {
                for (tag, value) in &application.fields {
                    body.field(*tag, value.as_bytes());
                }
            })
            .map(|seq| {
                if self.control.line.get() != Line::Normal {
                    self.outbox.push(seq, time.utc, application);
                }
            })
            .map_err(|error| invalid(format!("Cannot send application message: {error:?}")))
    }

    fn send(&mut self, command: SendRequest) -> Result<()> {
        let SendRequest {
            message,
            additional,
            ack,
        } = command;
        let finish = |peer: &Self, error: Option<String>| {
            peer.complete_command(error.clone());
            if let Some(ack) = &ack {
                let _ = ack.send(error);
            }
        };
        let time = self.time();
        let result = self
            .prepare(message, time.utc)
            .and_then(|(application, values)| {
                let application = application.with_additional_tags(&additional)?;
                self.queue_application(time, &application)?;
                Ok((application, values))
            });
        let result = match result {
            Ok((application, values)) => {
                let result = self.commit(time.utc, None, values.as_ref());
                if result.is_ok()
                    && application.kind == "8"
                    && let Some(automation) = &mut self.automation
                {
                    automation.clear_live();
                }
                result
            }
            Err(error @ Error::Database(_)) => return Err(error),
            Err(error) => {
                finish(self, Some(error.to_string()));
                return Ok(());
            }
        };
        finish(self, result.as_ref().err().map(ToString::to_string));
        result
    }

    fn send_burst(&mut self, messages: Vec<Application>) -> Result<()> {
        let mut left = messages.into_iter();
        while let Some(message) = left.next() {
            let sent = self.send(SendRequest {
                message: Send::Tags(message),
                additional: String::new(),
                ack: None,
            });
            if sent.is_err() && self.control.line.get() != Line::Normal {
                // The connection ended in the middle. The outbox has the failed message.
                let rest = Command::Burst(left.collect());
                keep(self.store, self.saved, self.control, self.outbox, rest)?;
                return sent;
            }
            sent?;
        }
        Ok(())
    }

    fn prepare(
        &self,
        command: Send,
        time: UtcMillis,
    ) -> Result<(crate::model::Application, Option<OrderValues>)> {
        if !matches!(command, Send::Tags(_)) {
            self.saved.profile.dialect().require_standard_orders()?;
        }
        match command {
            Send::Tags(message) if message.version == self.saved.profile.version => {
                Ok((message, None))
            }
            Send::Tags(_) => Err(invalid(
                "Build the application message for the selected FIX version.",
            )),
            Send::Execution(report) => {
                if report.version() != self.saved.profile.version {
                    return Err(invalid("Build the report for the selected FIX version."));
                }
                report.validate()?;
                let exec_id = match report.exec_id() {
                    Some(value) => value.into(),
                    None => self.store.next_order_id(time)?,
                };
                Ok((report.application(time, exec_id)?, None))
            }
            Send::GroupedOrder(order) => {
                let id = self.store.next_order_id(time)?;
                Ok((
                    order.application(self.saved.profile.version, id, time)?,
                    None,
                ))
            }
            Send::Order(order) => {
                order.validate()?;
                let id = self.store.next_order_id(time)?;
                let application = order.application(self.saved.profile.version, id, time)?;
                let values = (order.kind != OrderKind::Cancel).then_some(order.values);
                Ok((application, values))
            }
        }
    }

    fn complete_command(&self, error: Option<String>) {
        self.control.update(|status| {
            status.completed += 1;
            status.notice = error.clone().unwrap_or_else(|| "Message sent.".into());
            status.send_error = error;
        });
    }

    fn commit(
        &mut self,
        time: UtcMillis,
        received: Option<(&[u8], &str)>,
        values: Option<&OrderValues>,
    ) -> Result<()> {
        self.commit_transition(time, received, values, None)
    }

    fn commit_transition(
        &mut self,
        time: UtcMillis,
        received: Option<(&[u8], &str)>,
        values: Option<&OrderValues>,
        reset_mode_target: Option<u64>,
    ) -> Result<()> {
        self.output.clear();
        self.session.take_output(&mut self.output);
        let seq = self.session.sequence_numbers();
        let outgoing = frames(&self.output)?;
        let had_io = received.is_some() || !outgoing.is_empty();
        if had_io {
            let pending = self.store.commit(
                self.saved.id,
                &Transition {
                    dialect: self.saved.profile.dialect(),
                    time,
                    checkpoint: Checkpoint {
                        seq,
                        reset: self.reset,
                    },
                    outgoing: &outgoing,
                    received: received.map(|(raw, status)| Packet {
                        raw,
                        status,
                        direction: Direction::Received,
                    }),
                    values,
                },
            )?;
            if let Some((raw, note)) = received {
                log_received(self.saved.id, raw, note);
            }
            let result = write_outgoing(
                self.saved.id,
                &mut self.stream,
                self.store,
                outgoing.into_iter().zip(pending.ids().iter().copied()),
                Some(&self.capture),
            );
            drop(pending);
            self.control.update(|status| {
                status.seq = seq;
                status.revision += 1;
            });
            result?;
        }
        let mut note = None;
        for event in self.session.take_events() {
            log_event(self.saved.id, event);
            if let Event::SequenceReset { new_seq } = event
                && reset_mode_target.is_some_and(|previous| new_seq > previous)
                && let Some(automation) = &mut self.automation
            {
                automation.clear_live();
            }
            if let Some(event_note) =
                event_note(event, self.sync.matched_outbound, self.sync.matched_inbound)
            {
                note = Some(event_note);
            }
        }
        self.control.update(|status| {
            status.phase = Phase::Link(self.session.state());
            status.seq = seq;
            if let Some(note) = note {
                status.notice = note;
            }
        });
        Ok(())
    }
}

fn frames(mut bytes: &[u8]) -> Result<Vec<&[u8]>> {
    let mut frames = Vec::new();
    while !bytes.is_empty() {
        let size = frame(bytes, MESSAGE_MAX)
            .ok()
            .flatten()
            .ok_or_else(|| invalid("Session generated an invalid FIX frame."))?;
        let (message, rest) = bytes.split_at(size);
        frames.push(message);
        bytes = rest;
    }
    Ok(frames)
}

fn prepare_auto_match(
    session: &mut Session,
    profile: &Profile,
    auto_match: bool,
    message: &Message<'_>,
    sync: &mut AutoMatchState,
) -> Option<u64> {
    if !auto_match
        || message.begin_string() != profile.version.begin_string().as_bytes()
        || !comp_ids_match(profile, message)
    {
        return None;
    }
    let fields = message.fields();
    let kind = message.msg_type();
    if matches!(session.state(), State::LogonSent | State::AwaitingLogon)
        && kind == tag::msg_type::LOGON
    {
        if let Some(peer_seq) = fields
            .get_u64(tag::MSG_SEQ_NUM)
            .filter(|&seq| (1..=SEQ_MAX).contains(&seq))
            && peer_seq != session.sequence_numbers().next_target
        {
            session.set_next_target(peer_seq);
            sync.matched_inbound = Some(peer_seq);
        }
        if session.state() == State::AwaitingLogon {
            if let Some(expected) = fields
                .get_u64(TAG_NEXT_EXPECTED_MSG_SEQ_NUM)
                .filter(|&seq| (1..=SEQ_MAX).contains(&seq))
                && expected != session.sequence_numbers().next_sender
            {
                session.set_next_sender(expected);
                sync.matched_outbound = Some(expected);
            }
            sync.sent_logon_seq = Some(session.sequence_numbers().next_sender);
        }
        return None;
    }
    if kind == tag::msg_type::LOGOUT
        && let Some(expected) = parse_expected_seq(message)
        && sync.sent_logon_seq != Some(expected)
    {
        return Some(expected);
    }
    None
}

fn apply_auto_match_after(
    session: &mut Session,
    control: &Control,
    message: &Message<'_>,
    expected_sender: Option<u64>,
    reset: &mut Reset,
    sync: &mut AutoMatchState,
) {
    if let Some(expected) = expected_sender {
        session.set_next_sender(expected);
        *reset = Reset::None;
        sync.retry_with_sender = Some(expected);
        return;
    }
    if !control.auto_matching() || session.state() != State::Active {
        return;
    }
    if message.msg_type() == tag::msg_type::LOGON {
        if let Some(expected) = message
            .fields()
            .get_u64(TAG_NEXT_EXPECTED_MSG_SEQ_NUM)
            .filter(|&seq| seq > session.sequence_numbers().next_sender && seq <= SEQ_MAX)
        {
            session.set_next_sender(expected);
            sync.matched_outbound = Some(expected);
        }
    } else {
        control.finish_one_shot_match();
    }
}

fn comp_ids_match(profile: &Profile, message: &Message<'_>) -> bool {
    let fields = message.fields();
    fields.get(tag::SENDER_COMP_ID) == Some(profile.target.as_bytes())
        && fields.get(tag::TARGET_COMP_ID) == Some(profile.sender.as_bytes())
}

fn check_receive(
    state: State,
    reset_expected: bool,
    auto_match: bool,
    message: &Message<'_>,
) -> Result<()> {
    let fields = message.fields();
    for number in [
        tag::MSG_SEQ_NUM,
        tag::NEW_SEQ_NO,
        tag::BEGIN_SEQ_NO,
        tag::END_SEQ_NO,
    ] {
        if fields.get_u64(number).is_some_and(|seq| seq > SEQ_MAX) {
            return Err(invalid(
                "The peer sequence number exceeds the storage limit.",
            ));
        }
    }
    // The operator decides whether a reset may occur. The session checks the
    // reset handshake: MsgSeqNum=1, and ResetSeqNumFlag=Y in a reply.
    if message.msg_type() == tag::msg_type::LOGON
        && matches!(state, State::LogonSent | State::AwaitingLogon)
    {
        let reset = fields.get_bool(tag::RESET_SEQ_NUM_FLAG) == Some(true);
        if reset && !reset_expected && !auto_match {
            return Err(invalid(
                "The peer requested a reset. Stop the session and confirm a coordinated reset.",
            ));
        }
        if !reset && reset_expected && state == State::AwaitingLogon {
            return Err(invalid(
                "The armed reset requires a peer Logon with ResetSeqNumFlag=Y.",
            ));
        }
    }
    Ok(())
}

fn write_outgoing<'a>(
    session: i64,
    stream: &mut impl Write,
    store: &Store,
    frames: impl IntoIterator<Item = (&'a [u8], i64)>,
    capture: Option<&crate::counterparty::Connection>,
) -> Result<()> {
    for (raw, id) in frames {
        let (count, result) = write_frame(stream, raw);
        if let Some(c) = capture {
            c.write(raw, count);
        }
        if tracing::enabled!(target: logging::SESSION, tracing::Level::TRACE) {
            let (kind, seq) = envelope(raw);
            if result.is_ok() {
                tracing::trace!(target: logging::SESSION, "Session {session} TX 35={kind} 34={seq} ({count} bytes)");
            } else {
                tracing::trace!(target: logging::SESSION, "Session {session} TX failed 35={kind} 34={seq} ({count}/{} bytes)", raw.len());
            }
        }
        store.finish_write(id, count, result.is_ok())?;
        result?;
    }
    Ok(())
}

fn write_frame(stream: &mut impl Write, raw: &[u8]) -> (usize, std::io::Result<()>) {
    let started = Instant::now();
    let mut count = 0;
    while count < raw.len() {
        let result = stream.write(&raw[count..]);
        match result {
            Ok(0) => return (count, Err(ErrorKind::WriteZero.into())),
            Ok(size) => count += size,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return (count, Err(err)),
        }
        if count < raw.len() && started.elapsed() >= WRITE_TIMEOUT {
            return (count, Err(ErrorKind::TimedOut.into()));
        }
    }
    (count, Ok(()))
}

fn log_received(id: i64, raw: &[u8], note: &str) {
    if note.starts_with(SKIPPED) {
        tracing::warn!(target: logging::SESSION, "Session {id}: a request got no automatic reply; the timeline has the reason");
    } else if note != "Received" {
        tracing::warn!(target: logging::SESSION, "Session {id}: {note} ({} bytes received)", raw.len());
    }
    if tracing::enabled!(target: logging::SESSION, tracing::Level::TRACE) {
        let (kind, seq) = envelope(raw);
        tracing::trace!(target: logging::SESSION, "Session {id} RX 35={kind} 34={seq} ({} bytes)", raw.len());
    }
}

/// `MsgType (35)` and `MsgSeqNum (34)`. A peer controls both, so any other form gives `?` or 0.
fn envelope(raw: &[u8]) -> (&str, u64) {
    let value = |tag: &[u8]| {
        raw.split(|&byte| byte == 1)
            .find_map(|field| field.strip_prefix(tag))
            .and_then(|value| std::str::from_utf8(value).ok())
    };
    let kind = value(b"35=")
        .filter(|kind| kind.len() <= 3 && kind.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .unwrap_or("?");
    let seq = value(b"34=").and_then(|seq| seq.parse().ok()).unwrap_or(0);
    (kind, seq)
}

/// A received reject, as its numeric codes. The peer writes the Text (58), so it stays out.
fn log_reject(id: i64, message: &Message<'_>) {
    let fields = message.fields();
    let code = |tag| fields.get_u64(tag).unwrap_or(0);
    match message.msg_type() {
        b"3" => {
            tracing::warn!(target: logging::SESSION, "Session {id}: the peer rejected message {} (reason {}, tag {})", code(45), code(373), code(371));
        }
        b"j" => {
            tracing::warn!(target: logging::SESSION, "Session {id}: the peer rejected business message {} (reason {})", code(45), code(380));
        }
        // The level check comes first: most messages are execution reports.
        b"8" if tracing::enabled!(target: logging::SESSION, tracing::Level::DEBUG)
            && fields.get(39) == Some(b"8") =>
        {
            tracing::debug!(target: logging::SESSION, "Session {id}: order rejected (message {}, reason {})", code(34), code(103));
        }
        b"9" => {
            tracing::debug!(target: logging::SESSION, "Session {id}: cancel or replace rejected (message {}, reason {})", code(34), code(102));
        }
        _ => {}
    }
}

fn log_event(id: i64, event: Event) {
    match event {
        Event::LoggedOn => {
            tracing::info!(target: logging::SESSION, "Session {id} logged on");
        }
        Event::GapDetected { begin, received } => {
            tracing::warn!(target: logging::SESSION, "Session {id} sequence gap: expected {begin}, received {received}; asked for a resend");
        }
        Event::GapClosed => {
            tracing::info!(target: logging::SESSION, "Session {id} sequence gap closed");
        }
        Event::ResendRequested { begin, end, .. } => {
            tracing::warn!(target: logging::SESSION, "Session {id}: the peer asked for a resend of {begin} to {end}");
        }
        Event::SequenceReset { new_seq } => {
            tracing::debug!(target: logging::SESSION, "Session {id}: the peer set its next sequence number to {new_seq}");
        }
        Event::RejectSent { ref_seq, reason } => {
            tracing::warn!(target: logging::SESSION, "Session {id} rejected message {ref_seq} (reason {reason})");
        }
        Event::DisconnectRequested(DisconnectReason::LoggedOut) => {
            tracing::info!(target: logging::SESSION, "Session {id} logged out");
        }
        Event::DisconnectRequested(reason) => {
            tracing::warn!(target: logging::SESSION, "Session {id} disconnects: {reason:?}");
        }
    }
}

fn event_note(
    event: Event,
    matched_outbound: Option<u64>,
    matched_inbound: Option<u64>,
) -> Option<String> {
    match event {
        Event::LoggedOn => Some(match (matched_outbound, matched_inbound) {
            (Some(tx), Some(rx)) => {
                format!("Auto-matched sequences (TX {tx}, RX {rx}). Logon complete.")
            }
            (Some(tx), None) => format!("Auto-matched outbound seq to {tx}. Logon complete."),
            (None, Some(rx)) => format!("Auto-matched inbound seq to {rx}. Logon complete."),
            (None, None) => "Logon complete.".into(),
        }),
        Event::GapDetected { begin, received } => Some(format!(
            "Sequence gap: expected {begin}, received {received}."
        )),
        Event::GapClosed => Some("Sequence gap closed.".into()),
        Event::DisconnectRequested(reason) => Some(format!("Session closed: {reason:?}.")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex, atomic::AtomicBool, mpsc};

    use crate::model::Profile;
    use crate::store::Filter;
    use fix_dict::Version;
    use fix_session::SequenceNumbers;

    struct BrokenWire {
        written: Vec<u8>,
    }

    impl Write for BrokenWire {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if !self.written.is_empty() {
                return Err(ErrorKind::BrokenPipe.into());
            }
            self.written.extend_from_slice(&bytes[..6]);
            Ok(6)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A reset Logon that SQLite cannot reserve does not reach TCP, and the
    /// reset stays armed: the peer cannot have seen it.
    #[test]
    fn failed_reservation_sends_no_logon() {
        for armed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.db");
            let mut store = Store::open(&path).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let profile = Profile {
                name: "Failed Logon reservation".into(),
                version: Version::Fix44,
                role: Role::Initiator,
                sender: "TEST".into(),
                target: "PEER".into(),
                address: listener.local_addr().unwrap(),
                heartbeat: 30,
                dictionary: None,
            };
            let id = store.save_profile(None, &profile).unwrap();
            if armed {
                store.arm_reset(id).unwrap();
            }
            let before = store.checkpoint(id).unwrap();
            let database = rusqlite::Connection::open(path).unwrap();
            database
                .execute_batch(
                    "CREATE TRIGGER fail_reservation BEFORE INSERT ON history
                     BEGIN SELECT raise(ABORT, 'test reservation failure'); END;",
                )
                .unwrap();
            let stream = TcpStream::connect(profile.address).unwrap();
            let (mut other, _) = listener.accept().unwrap();
            other
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let (_commands, receiver) = mpsc::channel();
            let control = Control {
                stop: Arc::new(AtomicBool::new(false)),
                force_stop: Arc::new(AtomicBool::new(false)),
                status: Arc::new(Mutex::new(super::super::Status::default())),
                line: Arc::default(),
                commands: receiver,
                rules: None,
                auto_match: AtomicBool::new(false),
                auto_match_once: false,
            };
            let error = connect(
                stream,
                &mut store,
                &SavedProfile { id, profile },
                &control,
                None,
                &mut Outbox::default(),
            )
            .err()
            .unwrap();
            assert!(error.to_string().contains("test reservation failure"));
            assert_eq!(other.read(&mut [0]).unwrap(), 0, "Logon reached TCP");
            let after = store.checkpoint(id).unwrap();
            assert_eq!((after.seq, after.reset), (before.seq, before.reset));
            assert_eq!(after.reset == Reset::Armed, armed);
            assert!(
                store
                    .history(id, &Filter::default(), None)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn partial_write_preserves_the_reserved_sequence_and_captured_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let mut store = Store::open(&path).unwrap();
        let profile = Profile {
            name: "Partial TCP write".into(),
            version: Version::Fix44,
            role: Role::Initiator,
            sender: "TEST".into(),
            target: "PEER".into(),
            address: "127.0.0.1:9876".parse().unwrap(),
            heartbeat: 30,
            dictionary: None,
        };
        let id = store.save_profile(None, &profile).unwrap();
        let raw = b"8=FIX.4.4\x019=5\x0135=D\x0110=180\x01";
        let rows = store
            .commit(
                id,
                &Transition {
                    time: now(),
                    checkpoint: Checkpoint {
                        seq: SequenceNumbers {
                            next_sender: 12,
                            next_target: 5,
                        },
                        reset: Reset::None,
                    },
                    received: None,
                    outgoing: &[raw],
                    values: None,
                    dialect: Version::Fix44.into(),
                },
            )
            .unwrap();
        let mut wire = BrokenWire {
            written: Vec::new(),
        };
        let trace = dir.path().join("trace");
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(std::fs::File::create(&trace).unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let frames = [(raw.as_slice(), rows.ids()[0]); 2];
            assert!(write_outgoing(id, &mut wire, &store, frames, None).is_err());
        });
        let logged = std::fs::read_to_string(trace).unwrap();
        assert_eq!(logged.matches(" TX ").count(), 1, "{logged}");
        assert!(
            logged.contains(&format!("TX failed 35=D 34=0 (6/{} bytes)", raw.len())),
            "{logged}"
        );
        drop(rows);
        drop(store);

        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.checkpoint(id).unwrap().seq.next_sender, 12);
        let row = reopened
            .history(id, &Filter::default(), None)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(row.status, "Write failed");
        assert_eq!(row.raw, raw);
        assert_eq!(row.transferred, 6);
        let export = dir.path().join("partial.fix");
        assert_eq!(reopened.export(id, &Filter::default(), &export).unwrap(), 1);
        assert_eq!(std::fs::read(&export).unwrap(), wire.written);
        assert!(reopened.export(id, &Filter::default(), &export).is_err());
        assert_eq!(std::fs::read(export).unwrap(), wire.written);
    }
}
