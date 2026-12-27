//! A pass-through OMS that keeps its orders and messages across a lost connection.
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use fix_codec::{Decoder, UtcMillis, frame};
use fix_dict::Version;
use fix_session::{
    Config, Disposition, ResendRange, Role, SequenceNumbers, Session, SessionTime, State,
};
use fixtester_desktop::model::now;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Habit {
    Correct,
    /// Answers a ResendRequest with a gap fill, so the messages are lost.
    LosesMessages,
    /// Stays away after its restart.
    StaysDown,
}

type Fields = Vec<(u32, Vec<u8>)>;

struct Sent {
    seq: u64,
    time: UtcMillis,
    kind: Vec<u8>,
    fields: Fields,
}

/// The time in the form that the resend calls take.
fn clock() -> SessionTime {
    let utc = now();
    SessionTime {
        elapsed_ms: utc.0,
        utc,
    }
}

enum End {
    Listens(TcpListener),
    Connects(SocketAddr),
}

struct Side {
    end: End,
    stream: Option<TcpStream>,
    session: Session,
    input: Vec<u8>,
    journal: Vec<Sent>,
    waiting: Vec<(Vec<u8>, Fields)>,
    loses: bool,
}

/// Header and trailer tags that the OMS writes itself.
const ENVELOPE: [u32; 11] = [8, 9, 10, 34, 35, 43, 49, 52, 56, 97, 122];

impl Side {
    fn new(end: End, version: Version, target: &str, loses: bool) -> Self {
        let role = match end {
            End::Listens(_) => Role::Acceptor,
            End::Connects(_) => Role::Initiator,
        };
        let begin = version.begin_string().as_bytes();
        let mut config = Config::new(role, begin, b"OMS", target.as_bytes());
        config.host_resends = true;
        Self {
            end,
            stream: None,
            session: Session::new(config, SequenceNumbers::default()),
            input: Vec::new(),
            journal: Vec::new(),
            waiting: Vec::new(),
            loses,
        }
    }

    fn open(&mut self) {
        let stream = match &self.end {
            End::Listens(listener) => listener.accept().map(|(stream, _)| stream),
            End::Connects(address) => TcpStream::connect(*address),
        };
        if let Ok(stream) = stream {
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(2)))
                .unwrap();
            self.stream = Some(stream);
            self.session.on_connected(now());
        }
    }

    fn close(&mut self) {
        if self.stream.take().is_some() {
            self.input.clear();
            self.session.on_disconnected(now());
        }
    }

    /// Reads what came and returns the application messages in order.
    fn turn(&mut self) -> Vec<(Vec<u8>, Fields)> {
        if self.stream.is_none() {
            self.open();
        }
        let mut received = Vec::new();
        if let Some(stream) = &mut self.stream {
            let mut chunk = [0; 16_384];
            match stream.read(&mut chunk) {
                Ok(0) => return self.ended(),
                Ok(count) => self.input.extend_from_slice(&chunk[..count]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => return self.ended(),
            }
            let mut decoder = Decoder::new(256);
            while let Some(size) = frame(&self.input, 16_384).unwrap() {
                let raw: Vec<u8> = self.input.drain(..size).collect();
                let message = decoder.decode(&raw).unwrap();
                if self.session.on_message(now(), &message) == Disposition::Deliver {
                    let fields = message.fields();
                    let fields = fields.iter().filter(|(tag, _)| !ENVELOPE.contains(tag));
                    let fields = fields.map(|(tag, value)| (tag, value.to_vec()));
                    received.push((message.msg_type().to_vec(), fields.collect()));
                }
                if let Some(range) = self.session.take_resend_request() {
                    self.answer(range);
                }
            }
            if self.session.next_deadline().is_some_and(|due| due <= now()) {
                self.session.on_timer(now());
            }
        }
        self.send_waiting();
        self.flush();
        received
    }

    fn ended(&mut self) -> Vec<(Vec<u8>, Fields)> {
        self.close();
        Vec::new()
    }

    fn flush(&mut self) {
        let mut bytes = Vec::new();
        self.session.take_output(&mut bytes);
        let failed = self
            .stream
            .as_mut()
            .is_some_and(|stream| stream.write_all(&bytes).is_err());
        if failed || self.session.disconnect_requested() {
            self.close();
        }
    }

    /// Without a connection, a message only takes its MsgSeqNum.
    fn send_waiting(&mut self) {
        if !matches!(self.session.state(), State::Active | State::Disconnected) {
            return;
        }
        for (kind, fields) in std::mem::take(&mut self.waiting) {
            let seq = self.session.sequence_numbers().next_sender;
            if self.session.state() == State::Active {
                let sent = self.session.send_app(now(), &kind, |body| {
                    for (tag, value) in &fields {
                        body.field(*tag, value);
                    }
                });
                assert_eq!(sent, Ok(seq));
            } else {
                self.session.set_next_sender(seq + 1);
            }
            self.journal.push(Sent {
                seq,
                time: now(),
                kind,
                fields,
            });
        }
    }

    fn answer(&mut self, range: ResendRange) {
        let mut next = range.begin;
        for sent in &self.journal {
            if self.loses || sent.seq < next || sent.seq >= range.new_seq {
                continue;
            }
            if next < sent.seq {
                self.session.gap_fill_at(clock(), next, sent.seq).unwrap();
            }
            let fill = |body: &mut fix_codec::Body<'_>| {
                for (tag, value) in &sent.fields {
                    body.field(*tag, value);
                }
            };
            let time = clock();
            self.session
                .resend_app_at(time, sent.seq, sent.time, &sent.kind, fill)
                .unwrap();
            next = sent.seq + 1;
        }
        if next < range.new_seq {
            self.session
                .gap_fill_at(clock(), next, range.new_seq)
                .unwrap();
        }
    }
}

/// The OMS runs until this is dropped. It restarts when the file `restart` appears.
pub struct Oms {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Oms {
    pub fn start(
        inbound: TcpListener,
        venue: SocketAddr,
        version: Version,
        habit: Habit,
        restart: PathBuf,
    ) -> Self {
        inbound.set_nonblocking(true).unwrap();
        let loses = habit == Habit::LosesMessages;
        let mut client = Side::new(End::Listens(inbound), version, "CLIENT", loses);
        let mut venue = Side::new(End::Connects(venue), version, "VENUE", loses);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                if std::fs::remove_file(&restart).is_ok() {
                    client.close();
                    venue.close();
                    if habit == Habit::StaysDown {
                        return;
                    }
                    thread::sleep(Duration::from_millis(300));
                }
                let orders = client.turn();
                venue.waiting.extend(orders);
                let reports = venue.turn();
                client.waiting.extend(reports);
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Oms {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}
