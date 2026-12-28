//! Lets the OMS suite break and restore the TCP connection of a running session. The messages
//! that the session sends in this time stay in an outbox, so that a ResendRequest gets them again.
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use fix_codec::UtcMillis;
use fix_session::{ResendRange, SequenceNumbers};

use super::{Command, Control, Send};
use crate::model::{Application, now};
use crate::store::{Checkpoint, SavedProfile, Store, Transition};
use crate::{Result, invalid};

/// What a running session does with its connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Line {
    /// An initiator stops when the connection ends. An acceptor keeps listening.
    #[default]
    Normal,
    /// Connect again after each disconnect, and answer a ResendRequest from the outbox.
    Keep,
    /// As `Keep`, but the next disconnect changes the line to `Down`.
    Hold,
    /// No connection. Application messages get their MsgSeqNum and wait in the outbox.
    Down,
}

/// The line that the suite wants. The worker reads it, and changes only `Hold`.
#[derive(Debug, Default)]
pub(super) struct Switch(Mutex<Line>);

impl Switch {
    pub fn get(&self) -> Line {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set(&self, line: Line) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = line;
    }

    /// The connection ended.
    pub fn disconnected(&self) {
        let mut line = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if *line == Line::Hold {
            *line = Line::Down;
        }
    }
}

struct Sent {
    seq: u64,
    time: UtcMillis,
    message: Application,
}

/// Part of the answer to a ResendRequest.
pub(super) enum Resend<'o> {
    Message(u64, UtcMillis, &'o Application),
    /// Session messages, and what the session sent before the outbox started.
    GapFill(u64, u64),
}

/// The application messages that the session sent while its line was not `Normal`. A suite run
/// limits their number.
#[derive(Default)]
pub(super) struct Outbox(VecDeque<Sent>);

impl Outbox {
    pub fn push(&mut self, seq: u64, time: UtcMillis, message: &Application) {
        self.0.push_back(Sent {
            seq,
            time,
            message: message.clone(),
        });
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn answer(&self, range: ResendRange) -> Vec<Resend<'_>> {
        let mut answer = Vec::new();
        let mut next = range.begin;
        for sent in &self.0 {
            if sent.seq < next || sent.seq >= range.new_seq {
                continue;
            }
            if next < sent.seq {
                answer.push(Resend::GapFill(next, sent.seq));
            }
            answer.push(Resend::Message(sent.seq, sent.time, &sent.message));
            next = sent.seq + 1;
        }
        if next < range.new_seq {
            answer.push(Resend::GapFill(next, range.new_seq));
        }
        answer
    }
}

/// Waits while the line is down. Returns false when the session stops.
pub(super) fn wait_until_up(
    store: &mut Store,
    saved: &SavedProfile,
    control: &Control,
    outbox: &mut Outbox,
) -> Result<bool> {
    while !control.stopping() {
        let line = control.line.get();
        if line == Line::Normal {
            outbox.clear();
        }
        if line != Line::Down {
            return Ok(true);
        }
        control.update(|status| {
            status.phase = super::Phase::Link(fix_session::State::Disconnected);
        });
        // The line can go up between the check and the command. The message then waits in the
        // outbox all the same, and the peer sees the gap at the next Logon.
        if let Ok(command) = control.commands.recv_timeout(super::POLL) {
            keep(store, saved, control, outbox, command)?;
        }
    }
    Ok(false)
}

/// Gives each message of `command` its MsgSeqNum and keeps it for the resend.
pub(super) fn keep(
    store: &mut Store,
    saved: &SavedProfile,
    control: &Control,
    outbox: &mut Outbox,
    command: Command,
) -> Result<()> {
    let (id, dialect) = (saved.id, saved.profile.dialect());
    let messages = match command {
        Command::Burst(messages) => messages,
        Command::App(request) => match request.message {
            Send::Tags(message) if request.additional.is_empty() && request.ack.is_none() => {
                vec![message]
            }
            _ => {
                refuse(control);
                return Ok(());
            }
        },
        Command::TestRequest | Command::Heartbeat => {
            refuse(control);
            return Ok(());
        }
    };
    for message in messages {
        let Checkpoint { seq, reset } = store.checkpoint(id)?;
        let time = now();
        let next = SequenceNumbers {
            next_sender: seq.next_sender + 1,
            ..seq
        };
        let change = Transition {
            dialect,
            time,
            checkpoint: Checkpoint { seq: next, reset },
            outgoing: &[],
            received: None,
            values: None,
        };
        store.commit(id, &change)?;
        outbox.push(seq.next_sender, time, &message);
        control.update(|status| {
            status.seq = next;
            status.completed += 1;
        });
    }
    Ok(())
}

fn refuse(control: &Control) {
    let error = invalid("The session is disconnected.").to_string();
    control.update(|status| {
        status.completed += 1;
        status.send_error = Some(error);
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::{Handle, Sessions};
    use super::*;
    use crate::store::{Direction, Filter};
    use std::collections::{BTreeMap, HashSet};
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn an_answer_covers_the_range_once_and_skips_what_is_not_kept() {
        let mut outbox = Outbox::default();
        for seq in [4, 5, 8] {
            let message = Application::new(
                fix_dict::Version::Fix44,
                "8",
                vec![(11, format!("ID{seq}"))],
            );
            outbox.push(seq, UtcMillis(seq), &message.unwrap());
        }
        let answer = |begin, new_seq| {
            let answer = outbox.answer(ResendRange { begin, new_seq });
            let text = |part: &Resend<'_>| match part {
                Resend::Message(seq, time, message) => {
                    assert_eq!(
                        (*seq, format!("ID{seq}")),
                        (time.0, message.fields[0].1.clone())
                    );
                    format!("{seq}")
                }
                Resend::GapFill(from, to) => format!("{from}>{to}"),
            };
            answer.iter().map(text).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(answer(2, 10), "2>4 4 5 6>8 8 9>10");
        assert_eq!(answer(5, 6), "5");
        assert_eq!(answer(6, 8), "6>8");
        assert_eq!(answer(8, 9), "8");
        assert_eq!(answer(9, 12), "9>12");
        assert_eq!(answer(1, 4), "1>4");
    }

    /// The ClOrdIDs that a session received, by MsgSeqNum. Fails when a message comes under two
    /// numbers, or again without PossDupFlag.
    fn received(store: &Store, id: i64) -> BTreeMap<u64, String> {
        let filter = Filter {
            direction: Some(Direction::Received),
            ..Filter::default()
        };
        let mut found = BTreeMap::new();
        let mut firsts = HashSet::new();
        let mut before = None;
        loop {
            let page = store.history(id, &filter, before).unwrap();
            let Some(last) = page.last() else {
                break;
            };
            before = Some(last.id);
            for entry in page.iter().filter(|entry| entry.kind == "B") {
                let raw = String::from_utf8(entry.raw.clone()).unwrap();
                let get = |tag: &str| raw.split('\x01').find_map(|field| field.strip_prefix(tag));
                let name = get("148=").unwrap().to_owned();
                if get("43=") != Some("Y") {
                    assert!(firsts.insert(name.clone()), "{name} came again as new");
                }
                let known = found.insert(entry.seq.parse().unwrap(), name.clone());
                assert!(known.is_none_or(|known| known == name), "{raw}");
            }
        }
        let names: HashSet<_> = found.values().collect();
        assert_eq!(names.len(), found.len(), "a message has two numbers");
        found
    }

    /// Two sessions of FIXTester drop their connection at each moment of a burst.
    #[test]
    fn a_line_that_drops_again_and_again_loses_and_repeats_no_message() {
        const ROUNDS: usize = 96;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("line.db")).unwrap();
        let pair = store.create_loopback_pair().unwrap();
        let ids = [pair.acceptor_id, pair.initiator_id];
        let mut sessions = Sessions::default();
        let handles = ids.map(|id| {
            let saved = store.profiles().unwrap().into_iter().find(|p| p.id == id);
            sessions.start(&store, saved.unwrap()).unwrap();
            sessions.handle(id).unwrap()
        });
        let start = Instant::now();
        let wait = |done: &mut dyn FnMut() -> bool, what: &str| {
            while !done() {
                assert!(start.elapsed() < Duration::from_secs(60), "{what}");
                thread::sleep(Duration::from_millis(2));
            }
        };
        let active = || handles.iter().all(Handle::active);
        wait(&mut || active(), "the first Logon");
        let set = |sides: &[usize], line| {
            for side in sides {
                handles[*side].set_line(line);
            }
        };
        set(&[0, 1], Line::Keep);
        let send = |side: usize, name: String| {
            let news = |part| {
                let fields = vec![
                    (148, format!("{name}-{part}")),
                    (33, "1".into()),
                    (58, "x".into()),
                ];
                Application::new(fix_dict::Version::Fix44, "B", fields).unwrap()
            };
            let mut burst = Some(vec![news(0), news(1), news(2)]);
            wait(
                &mut || {
                    burst = burst.take().and_then(|b| handles[side].try_burst(b).err());
                    burst.is_none()
                },
                &name,
            );
        };
        for round in 0..ROUNDS {
            let sides = [&[0][..], &[1], &[0, 1]][round % 3];
            for side in [0, 1] {
                send(side, format!("up-{round}-{side}"));
            }
            thread::sleep(Duration::from_millis([0, 1, 4, 30][round % 4]));
            set(sides, Line::Down);
            for side in sides {
                send(*side, format!("away-{round}-{side}"));
            }
            set(sides, Line::Keep);
            // Without this wait, the next round starts before the Logon or in the resend.
            if round % 2 == 0 {
                wait(&mut || active(), "a Logon");
            }
        }
        wait(&mut || active(), "the last Logon");
        for (at, id) in ids.iter().enumerate() {
            let other = 1 - at;
            let away = (0..ROUNDS).filter(|round| round % 3 == other || round % 3 == 2);
            let all = 3 * (ROUNDS + away.count());
            wait(
                &mut || received(&store, *id).len() >= all,
                "the last messages",
            );
            assert_eq!(received(&store, *id).len(), all);
        }
    }
}
