use super::{Lab, Source, analyze, input};
use crate::store::SavedProfile;
use fixreagent::{ConnectionId, Event, EventId, EventKind, Flow, RecordedMessage, Recording};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};

/// One captured event: when, which profile, which connection, and what.
pub(crate) type Captured = (Instant, i64, ConnectionId, EventKind);

#[derive(Debug, Default)]
pub(crate) struct Tap {
    /// The profiles under capture. 0 is an empty slot.
    profiles: [AtomicI64; 2],
    next: AtomicU64,
    sender: Mutex<Option<SyncSender<Captured>>>,
}

pub(crate) struct Connection {
    tap: Arc<Tap>,
    id: i64,
    number: ConnectionId,
}

impl Tap {
    fn watches(&self, id: i64) -> bool {
        self.profiles
            .iter()
            .any(|p| p.load(Ordering::Acquire) == id)
    }

    /// Capture both profiles into a new queue. A full queue drops the sender, so the receiver
    /// sees a disconnect instead of a hidden gap.
    pub(super) fn attach(&self, ids: [i64; 2]) -> mpsc::Receiver<Captured> {
        let (tx, rx) = mpsc::sync_channel(1024);
        *self
            .sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);
        for (slot, id) in self.profiles.iter().zip(ids) {
            slot.store(id, Ordering::Release);
        }
        rx
    }

    /// Stop the capture. Returns whether the queue was still connected.
    pub(super) fn detach(&self) -> bool {
        for slot in &self.profiles {
            slot.store(0, Ordering::Release);
        }
        self.sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .is_some()
    }

    pub(crate) fn connect(self: &Arc<Self>, id: i64) -> Connection {
        let c = Connection {
            tap: self.clone(),
            id,
            number: ConnectionId(self.next.fetch_add(1, Ordering::Relaxed) + 1),
        };
        c.emit(|| EventKind::Open);
        c
    }
}

impl Connection {
    fn emit(&self, event: impl FnOnce() -> EventKind) {
        self.emit_at(Instant::now(), event);
    }
    fn emit_at(&self, at: Instant, event: impl FnOnce() -> EventKind) {
        if !self.tap.watches(self.id) {
            return;
        }
        let mut tx = self
            .tap
            .sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.tap.watches(self.id) {
            return;
        }
        let mut kind = event();
        if let EventKind::Message(m) = &mut kind {
            m.utc_ms = i64::try_from(crate::model::now().0).ok();
        }
        if tx
            .as_ref()
            .is_some_and(|s| s.try_send((at, self.id, self.number, kind)).is_err())
        {
            // Disconnect instead of blocking the FIX worker or hiding a dropped frame.
            *tx = None;
        }
    }
    pub(crate) fn tick(&self) {
        self.emit(|| EventKind::Tick);
    }
    pub(crate) fn read(&self, mut bytes: &[u8]) {
        if !self.tap.watches(self.id) {
            return;
        }
        // Observe all completed frames in this read before any automatic reply or database write.
        let at = Instant::now();
        while !bytes.is_empty() {
            match fix_codec::frame_with_checksum(bytes, crate::model::MESSAGE_MAX) {
                Ok(Some(frame)) => {
                    self.emit_at(at, || {
                        EventKind::Message(input::received(bytes[..frame.len].to_vec(), ""))
                    });
                    bytes = &bytes[frame.len..];
                }
                Ok(None) => break,
                Err(_) => {
                    self.emit_at(at, || EventKind::Gap);
                    for chunk in bytes.chunks(crate::model::MESSAGE_MAX) {
                        self.emit_at(at, || {
                            EventKind::Message(input::received(chunk.to_vec(), "Invalid frame"))
                        });
                    }
                    break;
                }
            }
        }
    }
    pub(crate) fn incomplete(&self, bytes: &[u8]) {
        self.emit(|| EventKind::Gap);
        for chunk in bytes.chunks(crate::model::MESSAGE_MAX) {
            self.emit(|| EventKind::Message(input::received(chunk.to_vec(), "Incomplete frame")));
        }
    }
    pub(crate) fn write(&self, bytes: &[u8], count: usize) {
        self.emit(|| {
            EventKind::Message(RecordedMessage::wire(
                if count == bytes.len() {
                    Flow::Sent
                } else if count == 0 {
                    Flow::Failed
                } else {
                    Flow::Partial
                },
                bytes.to_vec(),
            ))
        });
    }
}
impl Drop for Connection {
    fn drop(&mut self) {
        self.emit(|| EventKind::Close);
    }
}

pub(super) fn observe(lab: &Lab, saved: &SavedProfile) -> (Recording, String) {
    let start = Instant::now();
    let mut last = start;
    let tap = &lab.tap;
    let rx = tap.attach([saved.id, 0]);
    let mut log = input::empty(saved);
    let mut total = 0;
    let mut dirty = false;
    lab.progress("Observing · Stop observation leaves the session running");
    let mut draining = false;
    let status = loop {
        if !draining && lab.stopped() {
            draining = tap.detach();
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok((instant, _, connection, kind)) => {
                let ms =
                    u64::try_from(instant.duration_since(start).as_millis()).unwrap_or(u64::MAX);
                log.header.end_ms = ms;
                if !matches!(kind, EventKind::Tick) {
                    if let EventKind::Message(m) = &kind {
                        total += m.bytes.len();
                    }
                    log.events.push(Event {
                        id: EventId(log.events.len() as u64 + 1),
                        session: format!("live/{}", saved.id),
                        connection,
                        elapsed_ms: ms,
                        kind,
                    });
                    dirty = true;
                    if total >= 6 * 1024 * 1024 || log.events.len() >= input::MAX_EVENTS {
                        break "Observation stopped at capture limit";
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) if draining => break "Observation stopped",
            Err(RecvTimeoutError::Disconnected) => {
                gap(&mut log);
                break "Inconclusive. Capture queue overflow.";
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if !draining
            && last.elapsed() >= Duration::from_millis(500)
            && (dirty || waiting_for_timeout(&log, last.duration_since(start)))
        {
            if let Ok(report) = analyze(log.clone(), Source::Live) {
                lab.publish(report);
            }
            dirty = false;
            last = Instant::now();
        }
    };
    tap.detach();
    (log, status.into())
}

fn gap(log: &mut Recording) {
    if let Some(e) = log.events.last() {
        log.events.push(Event {
            id: EventId(e.id.0 + 1),
            session: e.session.clone(),
            connection: e.connection,
            elapsed_ms: log.header.end_ms,
            kind: EventKind::Gap,
        });
    }
}

fn waiting_for_timeout(log: &Recording, elapsed: Duration) -> bool {
    log.events.last().is_some_and(|e| {
        elapsed.as_millis() < u128::from(e.elapsed_ms + log.header.policy.reply_ms + 500)
    })
}
