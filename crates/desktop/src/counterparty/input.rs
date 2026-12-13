use crate::{
    Result, invalid,
    model::MESSAGE_MAX,
    store::{Direction, SavedProfile, Store},
};
use fixreagent::{
    Capture, ConnectionId, Event, EventId, EventKind, Flow, Policy, Profile, RecordedMessage,
    Recording, Version,
};

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_EVENTS: usize = 20_000;

pub(super) fn version(saved: &SavedProfile) -> Version {
    match saved.profile.version {
        fix_dict::Version::Fix42 => Version::Fix42,
        fix_dict::Version::Fix43 => Version::Fix43,
        fix_dict::Version::Fix44 => Version::Fix44,
    }
}

pub(super) fn empty(saved: &SavedProfile) -> Recording {
    let policy = Policy {
        local_id: Some(saved.profile.sender.clone()),
        peer_id: Some(saved.profile.target.clone()),
        ..Policy::default()
    };
    Recording::new(&Profile::standard(version(saved)), policy, 0, vec![])
}

pub(super) fn received(raw: Vec<u8>, status: &str) -> RecordedMessage {
    let mut m = RecordedMessage::wire(Flow::Received, raw);
    m.capture = match status {
        "Incomplete frame" => Capture::Truncated,
        "Invalid frame" | "After disconnect" => Capture::Unknown,
        _ => Capture::Complete,
    };
    m
}

pub(super) fn history(
    store: &Store,
    saved: &SavedProfile,
    focus: Option<i64>,
) -> Result<Recording> {
    let mut log = empty(saved);
    let mut first = None;
    for row in store.evidence_rows(saved.id, focus, MAX_EVENTS)? {
        let mut m = match row.direction {
            Direction::Received => received(row.raw, &row.status),
            Direction::Sent => {
                let flow = match row.status.as_str() {
                    "Sent" if row.raw.len() == row.transferred => Flow::Sent,
                    _ if row.transferred > 0 => Flow::Partial,
                    "Write failed" => Flow::Failed,
                    _ => Flow::Unconfirmed,
                };
                let mut m = RecordedMessage::wire(flow, row.raw);
                m.time_before_write = true;
                m
            }
        };
        m.utc_ms = i64::try_from(row.time.0).ok();
        let id = u64::try_from(row.id).map_err(|_| invalid("Invalid history ID"))?;
        let ms = row.time.0.saturating_sub(*first.get_or_insert(row.time.0));
        log.header.end_ms = ms.max(log.header.end_ms);
        // A profile can span reconnects. A row is the only proven observation scope.
        log.events.push(Event {
            id: EventId(id),
            session: format!("history/{}/{id}", saved.id),
            connection: ConnectionId(id),
            elapsed_ms: log.header.end_ms,
            kind: EventKind::Message(m),
        });
    }
    if log.events.is_empty() {
        return Err(invalid("No saved messages for this session."));
    }
    if focus.is_some_and(|id| !log.events.iter().any(|e| i64::try_from(e.id.0) == Ok(id))) {
        return Err(invalid("The selected message expired."));
    }
    Ok(log)
}

pub fn import(data: &[u8], version: Version) -> Result<Recording> {
    if data.len() > MAX_BYTES {
        return Err(invalid("Recording exceeds 16 MiB."));
    }
    let mut bytes = data.trim_ascii_start();
    if bytes.starts_with(b"{") {
        if bytes.split(|b| *b == b'\n').count() > MAX_EVENTS + 2 {
            return Err(invalid("Too many events."));
        }
        let log = Recording::read(bytes).map_err(invalid)?;
        if log.header.policy.reply_ms == 0
            || log.events.len() > MAX_EVENTS
            || log.events.iter().any(|e| {
                let (EventKind::Attempt(m) | EventKind::Message(m)) = &e.kind else {
                    return false;
                };
                m.delimiter.as_ref().is_some_and(String::is_empty) || m.bytes.len() > MESSAGE_MAX
            })
        {
            return Err(invalid(
                "Check the reply deadline, delimiter, event count or 16 KiB frame limit.",
            ));
        }
        return Ok(log);
    }
    if data.len() > 6 * 1024 * 1024 {
        return Err(invalid(
            "Raw imports are limited to 6 MiB to allow JSONL replay.",
        ));
    }
    let mut log = Recording::new(&Profile::standard(version), Policy::default(), 0, vec![]);
    let wire = bytes.contains(&1);
    while !bytes.is_empty() {
        let n = if wire {
            fix_codec::frame_with_checksum(bytes, MESSAGE_MAX)
                .ok()
                .flatten()
                .ok_or_else(|| {
                    invalid("Unknown boundary. Import a complete .fix stream or JSONL.")
                })?
                .len
        } else {
            bytes
                .iter()
                .position(|b| *b == b'\n')
                .unwrap_or(bytes.len())
        };
        if n == 0 || n > MESSAGE_MAX || log.events.len() >= MAX_EVENTS {
            return Err(invalid("Check the 16 KiB frame and 20,000 event limits."));
        }
        let mut m = RecordedMessage::wire(Flow::Unknown, bytes[..n].to_vec());
        if !wire {
            if !m.bytes.contains(&b'|') {
                return Err(invalid(
                    "Expected JSONL, FIX wire frames or one pipe-delimited message per line.",
                ));
            }
            if m.bytes.last() == Some(&b'\r') {
                m.bytes.pop();
            }
            m.delimiter = Some("|".into());
            m.capture = Capture::Unknown;
        }
        log.push_message(0, m).map_err(invalid)?;
        bytes = bytes[n..].trim_ascii_start();
    }
    if log.events.is_empty() {
        return Err(invalid("Empty recording."));
    }
    Ok(log)
}
