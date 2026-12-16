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

/// A pass-through DMA OMS between two logged-on wires. Both legs continue at sequence 2.
/// `drop_fill` drops the first fill on its way to the client.
pub fn relay(
    mut client: Wire,
    mut venue: Wire,
    drop_fill: bool,
    stop: &std::sync::atomic::AtomicBool,
) {
    let mut seq = [2_u64, 2];
    let mut dropped = false;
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
            let owned: Vec<(u32, Vec<u8>)> = message
                .fields()
                .iter()
                .filter(|(tag, _)| !ENVELOPE.contains(tag))
                .map(|(tag, value)| (tag, value.to_vec()))
                .collect();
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
