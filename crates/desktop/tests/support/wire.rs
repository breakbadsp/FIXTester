use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use fix_codec::{Decoder, Encoder, frame, write_utc_timestamp};
use fixtester_desktop::model::{Profile, now};

pub struct Wire {
    pub stream: TcpStream,
    input: Vec<u8>,
    pub profile: Profile,
}

impl Wire {
    pub fn new(stream: TcpStream, profile: &Profile) -> Self {
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        Self {
            stream,
            input: Vec::new(),
            profile: profile.clone(),
        }
    }

    pub fn receive(&mut self, expected: &[u8], seq: u64) -> Vec<u8> {
        while frame(&self.input, 16_384).unwrap().is_none() {
            let mut buffer = [0; 4096];
            let count = self.stream.read(&mut buffer).unwrap();
            assert_ne!(count, 0);
            self.input.extend_from_slice(&buffer[..count]);
        }
        let size = frame(&self.input, 16_384).unwrap().unwrap();
        let raw = self.input.drain(..size).collect::<Vec<_>>();
        let mut decoder = Decoder::new(256);
        let message = decoder.decode(&raw).unwrap();
        assert_eq!(message.msg_type(), expected);
        assert_eq!(message.fields().get_u64(34), Some(seq));
        assert_eq!(
            message.fields().get(49),
            Some(self.profile.sender.as_bytes())
        );
        assert_eq!(
            message.fields().get(56),
            Some(self.profile.target.as_bytes())
        );
        assert_eq!(
            message.begin_string(),
            self.profile.version.begin_string().as_bytes()
        );
        raw
    }

    /// Returns the next complete frame, or None after a short wait.
    pub fn poll(&mut self) -> Option<Vec<u8>> {
        if frame(&self.input, 16_384).unwrap().is_none() {
            self.stream
                .set_read_timeout(Some(Duration::from_millis(5)))
                .unwrap();
            let mut buffer = [0; 4096];
            match self.stream.read(&mut buffer) {
                Ok(count) => self.input.extend_from_slice(&buffer[..count]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return None,
            }
            self.stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
        }
        let size = frame(&self.input, 16_384).unwrap()?;
        Some(self.input.drain(..size).collect())
    }

    pub fn send(&mut self, kind: &[u8], seq: u64, fields: &[(u32, &[u8])]) -> Vec<u8> {
        let raw = self.message(kind, seq, fields);
        // Split inside the body-length field.
        self.stream.write_all(&raw[..10]).unwrap();
        self.stream.write_all(&raw[10..]).unwrap();
        raw
    }

    pub fn message(&self, kind: &[u8], seq: u64, fields: &[(u32, &[u8])]) -> Vec<u8> {
        let mut encoder = Encoder::new(16_384);
        let mut clock = [0; 21];
        let mut body = encoder.start(kind);
        body.field(49, self.profile.target.as_bytes())
            .field(56, self.profile.sender.as_bytes())
            .field_u64(34, seq)
            .field(52, write_utc_timestamp(now(), &mut clock));
        for &(tag, value) in fields {
            body.field(tag, value);
        }
        body.finish(self.profile.version.begin_string().as_bytes())
            .unwrap()
            .to_vec()
    }

    pub fn logon(&mut self, seq: u64, reset: bool) {
        let interval = self.profile.heartbeat.to_string();
        let mut fields = vec![(98, &b"0"[..]), (108, interval.as_bytes())];
        if reset {
            fields.push((141, b"Y"));
        }
        self.send(b"A", seq, &fields);
    }
}

/// Header and trailer tags that the relay rebuilds.
const ENVELOPE: [u32; 11] = [8, 9, 10, 34, 35, 43, 49, 52, 56, 97, 122];

/// What the relay remembers so that it does not trust its peers.
#[derive(Default)]
struct Guard {
    /// Each client ClOrdID, and whether an execution named it.
    orders: HashMap<Vec<u8>, bool>,
    /// Each venue ExecID, and whether a bust can still refer to it.
    execs: HashMap<Vec<u8>, bool>,
}

type Fields = Vec<(u32, Vec<u8>)>;

fn value(fields: &Fields, tag: u32) -> &[u8] {
    let field = fields.iter().find(|(t, _)| *t == tag);
    field.map_or(&[], |(_, value)| value)
}

fn millionths(fields: &Fields, tag: u32) -> u128 {
    let text = std::str::from_utf8(value(fields, tag)).unwrap();
    let (whole, part) = text.split_once('.').unwrap_or((text, ""));
    format!("{whole}{part:0<6}").parse().unwrap_or_default()
}

impl Guard {
    /// The reject for a client message that must not reach the venue. It has no fields if the
    /// message is a copy, which gets no answer.
    fn refusal(&mut self, kind: &[u8], fields: &Fields, resend: bool) -> Option<Fields> {
        let id = value(fields, 11).to_vec();
        let known = self.orders.contains_key(&id);
        let text = if kind != b"D" {
            self.orders.insert(id, false);
            return None;
        } else if known && resend {
            return Some(Vec::new());
        } else if known {
            "Duplicate ClOrdID"
        } else if value(fields, 54).is_empty() {
            "Side is missing"
        } else if !matches!(value(fields, 40), b"1" | b"2" | b"3" | b"4") {
            "Wrong OrdType"
        } else if millionths(fields, 38) == 0
            || !millionths(fields, 38).is_multiple_of(1_000_000)
            || !millionths(fields, 44).is_multiple_of(10_000)
        {
            "Wrong quantity or price"
        } else if value(fields, 55) == b"BLOCKED" {
            "Instrument not allowed"
        } else {
            self.orders.insert(id, false);
            return None;
        };
        let side = Some(value(fields, 54)).filter(|side| !side.is_empty());
        let exec = format!("OMS-{}", self.execs.len());
        self.execs.insert(exec.clone().into(), false);
        let reject = [
            (37, &b"NONE"[..]),
            (11, &id),
            (17, exec.as_bytes()),
            (150, b"8"),
            (39, b"8"),
            (55, value(fields, 55)),
            (54, side.unwrap_or(b"1")),
            (151, b"0"),
            (14, b"0"),
            (6, b"0"),
            (58, text.as_bytes()),
        ];
        Some(reject.map(|(tag, v)| (tag, v.to_vec())).into())
    }

    /// A venue message that has no meaning for the client.
    fn ignores(&mut self, kind: &[u8], fields: &Fields) -> bool {
        if !matches!(kind, b"8" | b"9") {
            return false;
        }
        let exec_type = value(fields, 150);
        let Some(traded) = self.orders.get_mut(value(fields, 11)) else {
            // A mass cancel has an ID of its own, but a report names an order.
            return true;
        };
        if kind == b"9" {
            return false;
        }
        if self.execs.contains_key(value(fields, 17)) {
            return true;
        }
        if exec_type == b"0" && *traded {
            return true;
        }
        *traded |= exec_type == b"F";
        if matches!(exec_type, b"H" | b"G") {
            let live = self.execs.get_mut(value(fields, 19));
            let Some(live) = live.filter(|live| **live) else {
                return true;
            };
            *live = exec_type == b"G";
        }
        let exec = value(fields, 17).to_vec();
        self.execs.insert(exec, exec_type == b"F");
        false
    }
}

/// A pass-through DMA OMS between two logged-on wires. Both legs continue at sequence 2.
/// It refuses an invalid order and ignores a venue report that makes no sense.
/// `drop_fill` drops the first fill on its way to the client.
pub fn relay(
    mut client: Wire,
    mut venue: Wire,
    drop_fill: bool,
    stop: &std::sync::atomic::AtomicBool,
) {
    let mut seq = [2_u64, 2];
    let mut dropped = false;
    let mut guard = Guard::default();
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        for from_client in [true, false] {
            let raw = if from_client {
                client.poll()
            } else {
                venue.poll()
            };
            let Some(raw) = raw else { continue };
            let mut decoder = Decoder::new(256);
            let message = decoder.decode(&raw).unwrap();
            let kind = message.msg_type().to_vec();
            if matches!(kind.as_slice(), b"0" | b"1" | b"2" | b"4" | b"5" | b"A") {
                continue;
            }
            if drop_fill && !dropped && kind == b"8" && message.fields().get(150) == Some(b"F") {
                dropped = true;
                continue;
            }
            let resend = message.fields().get(97) == Some(b"Y");
            let mut owned: Fields = message
                .fields()
                .iter()
                .filter(|(tag, _)| !ENVELOPE.contains(tag))
                .map(|(tag, value)| (tag, value.to_vec()))
                .collect();
            let mut kind = kind;
            let mut from_client = from_client;
            if from_client {
                if let Some(reject) = guard.refusal(&kind, &owned, resend) {
                    if reject.is_empty() {
                        continue;
                    }
                    (owned, kind, from_client) = (reject, b"8".to_vec(), false);
                }
            } else if guard.ignores(&kind, &owned) {
                continue;
            }
            let fields: Vec<(u32, &[u8])> = owned.iter().map(|(t, v)| (*t, v.as_slice())).collect();
            let (to, index) = if from_client {
                (&mut venue, 1)
            } else {
                (&mut client, 0)
            };
            to.send(&kind, seq[index], &fields);
            seq[index] += 1;
        }
    }
}
