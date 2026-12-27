//! The scenario table: what FIXTester does wrong, and what the peer must do about it.
use super::Options;
use super::judge::{Expect, Need};
use fix_dict::Version;
use serde::{Deserialize, Serialize};

/// The side that FIXTester plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// FIXTester connects to the peer's inbound port.
    Client,
    /// The peer's outbound session connects to FIXTester.
    Venue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    Logout,
    SplitFrames,
    CoalescedFrames,
    GarbageBytes,
    BadChecksum,
    BadBodyLength,
    Disconnect,
    Silence,
    LogonWrongCompId,
    LogonWrongCredentials,
    LogonMissingCredentials,
    LogonRefused,
    LogonBadHeartbeat,
    LogonNotFirst,
    LogonSeqTooLow,
    LogonSeqTooHigh,
    LogonReset,
    SecondLogon,
    SequenceGap,
    SeqTooLow,
    ResendFinite,
    ResendToInfinity,
    GapFill,
    SequenceReset,
    ResetBackwards,
    GapFillBackwards,
    PossDupDuplicate,
    PossDupNoOrigTime,
    PossDupLateOrigTime,
    MissingRequired,
    DuplicateTag,
    EmptyValue,
    WrongType,
    InvalidEnum,
    WrongGroupCount,
    UnknownTag,
    UnknownMsgType,
    StaleSendingTime,
    WrongCompId,
    WrongBeginString,
}

/// How the evidence of a scenario becomes a verdict.
#[derive(Debug, Clone, Copy)]
pub(super) enum Rule {
    /// The reactions that the table row allows.
    Table(Expect),
    Logout,
    Disconnect,
    Silence,
    Refused,
    LogonReset,
    /// The peer replays a range.
    Replay,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Spec {
    pub scenario: Scenario,
    pub title: &'static str,
    pub group: &'static str,
    pub client: bool,
    pub venue: bool,
    /// The scenario sends invalid data, moves sequence numbers or drops the peer session.
    pub disruptive: bool,
    /// The number of the FIX session-level test case.
    pub reference: &'static str,
    pub given: &'static str,
    pub expect: &'static str,
    #[serde(skip)]
    pub(super) rule: Rule,
}

impl Spec {
    pub fn runs_on(&self, side: Side) -> bool {
        match side {
            Side::Client => self.client,
            Side::Venue => self.venue,
        }
    }
}

const NONE: Expect = Expect {
    reject: Need::No,
    reasons: &[],
    unsupported: false,
    end: Need::No,
    resend: Need::No,
    processed: Need::No,
};
/// A garbled frame: ignored, so the next message shows a gap.
const GARBLED: Expect = Expect {
    resend: Need::Must,
    ..NONE
};
const PROCESSED: Expect = Expect {
    processed: Need::Must,
    ..NONE
};
/// The session must end. The peer can explain why first.
const ENDS: Expect = Expect {
    reject: Need::May,
    end: Need::Must,
    ..NONE
};
const ANY: Expect = Expect {
    reject: Need::May,
    end: Need::May,
    resend: Need::May,
    processed: Need::May,
    ..NONE
};

/// A Reject with one of `reasons`, then the session goes on. A peer that does not count the
/// rejected message asks for it again, which costs nothing.
const fn rejects(reasons: &'static [u64]) -> Expect {
    Expect {
        reject: Need::Must,
        reasons,
        resend: Need::May,
        ..NONE
    }
}

const fn rejects_and_ends(reasons: &'static [u64]) -> Expect {
    Expect {
        end: Need::Must,
        ..rejects(reasons)
    }
}

impl Scenario {
    pub const ALL: [Self; 40] = [
        Self::Logout,
        Self::SplitFrames,
        Self::CoalescedFrames,
        Self::GarbageBytes,
        Self::BadChecksum,
        Self::BadBodyLength,
        Self::Disconnect,
        Self::Silence,
        Self::LogonWrongCompId,
        Self::LogonWrongCredentials,
        Self::LogonMissingCredentials,
        Self::LogonRefused,
        Self::LogonBadHeartbeat,
        Self::LogonNotFirst,
        Self::LogonSeqTooLow,
        Self::LogonSeqTooHigh,
        Self::LogonReset,
        Self::SecondLogon,
        Self::SequenceGap,
        Self::SeqTooLow,
        Self::ResendFinite,
        Self::ResendToInfinity,
        Self::GapFill,
        Self::SequenceReset,
        Self::ResetBackwards,
        Self::GapFillBackwards,
        Self::PossDupDuplicate,
        Self::PossDupNoOrigTime,
        Self::PossDupLateOrigTime,
        Self::MissingRequired,
        Self::DuplicateTag,
        Self::EmptyValue,
        Self::WrongType,
        Self::InvalidEnum,
        Self::WrongGroupCount,
        Self::UnknownTag,
        Self::UnknownMsgType,
        Self::StaleSendingTime,
        Self::WrongCompId,
        Self::WrongBeginString,
    ];

    pub fn catalogue() -> impl Iterator<Item = Spec> {
        Self::ALL.into_iter().map(Self::spec)
    }

    /// Why this scenario cannot run with these options.
    pub(crate) fn skipped(self, options: &Options) -> Option<&'static str> {
        match self {
            Self::LogonWrongCredentials | Self::LogonMissingCredentials => {
                if options.version == Version::Fix42 {
                    Some("FIX.4.2 has no Username (553) and Password (554).")
                } else if options.credentials.is_none() {
                    Some("Enter the credentials that the peer requires.")
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// The fault is in the Logon exchange, so the clean session needs its own connection.
    pub(super) fn at_logon(self) -> bool {
        matches!(
            self,
            Self::LogonWrongCompId
                | Self::LogonWrongCredentials
                | Self::LogonMissingCredentials
                | Self::LogonRefused
                | Self::LogonBadHeartbeat
                | Self::LogonNotFirst
                | Self::LogonSeqTooLow
                | Self::LogonSeqTooHigh
                | Self::LogonReset
        )
    }

    #[allow(clippy::too_many_lines)] // One row for each scenario.
    pub fn spec(self) -> Spec {
        const TRANSPORT: &str = "Transport and framing";
        const LOGON: &str = "Logon";
        const SEQUENCE: &str = "Sequence and recovery";
        const MESSAGE: &str = "Bad messages";
        let (title, group, reference, given, expect, rule) = match self {
            Self::Logout => (
                "Clean session, then Logout",
                TRANSPORT,
                "FIX session test 13b",
                "Logon, TestRequest and Heartbeat, then a Logout from FIXTester",
                "A Logout reply",
                Rule::Logout,
            ),
            Self::SplitFrames => (
                "Message split over many TCP segments",
                TRANSPORT,
                "FIX session test 4b",
                "A TestRequest written a few bytes at a time",
                "One Heartbeat with the TestReqID",
                Rule::Table(PROCESSED),
            ),
            Self::CoalescedFrames => (
                "Two messages in one TCP segment",
                TRANSPORT,
                "FIX session test 4b",
                "Two TestRequests in one write",
                "Both Heartbeats, in order",
                Rule::Table(PROCESSED),
            ),
            Self::GarbageBytes => (
                "Garbage bytes between messages",
                TRANSPORT,
                "FIX session test 2d",
                "Bytes that are not FIX, then a valid TestRequest",
                "The bytes are ignored and the session goes on",
                Rule::Table(NONE),
            ),
            Self::BadChecksum => (
                "Bad CheckSum",
                TRANSPORT,
                "FIX session test 3b",
                "A TestRequest with a wrong CheckSum (10), then a valid one",
                "The message is ignored, then a ResendRequest for it",
                Rule::Table(GARBLED),
            ),
            Self::BadBodyLength => (
                "Bad BodyLength",
                TRANSPORT,
                "FIX session test 2m",
                "A TestRequest with a wrong BodyLength (9), then a valid one",
                "The message is ignored, then a ResendRequest for it",
                Rule::Table(GARBLED),
            ),
            Self::Disconnect => (
                "Disconnect without Logout",
                TRANSPORT,
                "FIX session tests 2a and 16b",
                "FIXTester closes the TCP connection, then the session connects again",
                "A Logon that continues the peer's sequence, or resets it with 141=Y",
                Rule::Disconnect,
            ),
            Self::Silence => (
                "FIXTester goes silent",
                TRANSPORT,
                "FIX session test 6",
                "FIXTester stops sending, also Heartbeats and replies",
                "A TestRequest after the heartbeat interval, then a disconnect",
                Rule::Silence,
            ),
            Self::LogonWrongCompId => (
                "Logon with a wrong SenderCompID",
                LOGON,
                "FIX session tests 1B d and 1S c",
                "A Logon with 49=WRONG",
                "The session ends. A Reject or Logout can come first",
                Rule::Table(ENDS),
            ),
            Self::LogonWrongCredentials => (
                "Logon with a wrong password",
                LOGON,
                "FIX session test 1S c",
                "A Logon with a wrong Password (554)",
                "The session ends. A Reject or Logout can come first",
                Rule::Table(ENDS),
            ),
            Self::LogonMissingCredentials => (
                "Logon without credentials",
                LOGON,
                "FIX session test 1S c",
                "A Logon without Username (553) and Password (554)",
                "The session ends. A Reject or Logout can come first",
                Rule::Table(ENDS),
            ),
            Self::LogonRefused => (
                "Venue refuses the Logon with a Logout",
                LOGON,
                "FIX session tests 1B e and 13",
                "A Logout in reply to the peer's Logon",
                "The peer does not use the session: it disconnects or sends Logout",
                Rule::Refused,
            ),
            Self::LogonBadHeartbeat => (
                "Logon with a negative HeartBtInt",
                LOGON,
                "FIX session tests 1B d and 1S d",
                "A Logon with 108=-1",
                "The session ends. A Reject or Logout can come first",
                Rule::Table(ENDS),
            ),
            Self::LogonNotFirst => (
                "First message is not a Logon",
                LOGON,
                "FIX session tests 1B e and 1S",
                "A TestRequest in place of the Logon",
                "The session ends. A Reject or Logout can come first",
                Rule::Table(ENDS),
            ),
            Self::LogonSeqTooLow => (
                "Logon with MsgSeqNum too low",
                LOGON,
                "FIX session test 2c",
                "A Logon with a MsgSeqNum that was used before, without PossDupFlag",
                "The session ends. A Logout with the expected number can come first",
                Rule::Table(ENDS),
            ),
            Self::LogonSeqTooHigh => (
                "Logon with MsgSeqNum too high",
                LOGON,
                "FIX session tests 1B c and 1S a",
                "A Logon that skips five numbers",
                "The Logon is accepted, then a ResendRequest from the first missing number",
                Rule::Table(Expect {
                    resend: Need::Must,
                    processed: Need::May,
                    ..NONE
                }),
            ),
            Self::LogonReset => (
                "Logon with ResetSeqNumFlag=Y",
                LOGON,
                "FIX ResetSeqNumFlag (141)",
                "A Logon with 141=Y and MsgSeqNum 1",
                "A reset on both sides, or a refusal that ends the session. The sides agree on this",
                Rule::LogonReset,
            ),
            Self::SecondLogon => (
                "Second Logon on a live session",
                LOGON,
                "No FIX rule",
                "A Logon with the next MsgSeqNum after the session started",
                "Any reaction, but the peer still answers or ends the session",
                Rule::Table(ANY),
            ),
            Self::SequenceGap => (
                "MsgSeqNum gap",
                SEQUENCE,
                "FIX session test 2b",
                "A TestRequest that skips one MsgSeqNum",
                "A ResendRequest from the missing number, and recovery after the GapFill",
                Rule::Table(Expect {
                    resend: Need::Must,
                    processed: Need::May,
                    ..NONE
                }),
            ),
            Self::SeqTooLow => (
                "MsgSeqNum too low without PossDupFlag",
                SEQUENCE,
                "FIX session test 2c",
                "A TestRequest with a MsgSeqNum that was used before",
                "The session ends. A Logout with the expected number can come first",
                Rule::Table(ENDS),
            ),
            Self::ResendFinite => (
                "ResendRequest for a range",
                SEQUENCE,
                "FIX session test 8",
                "A ResendRequest from the peer's Logon to its last message",
                "GapFills for session messages and resent application messages cover the range",
                Rule::Replay,
            ),
            Self::ResendToInfinity => (
                "ResendRequest to infinity (16=0)",
                SEQUENCE,
                "FIX session test 8",
                "A ResendRequest from the peer's Logon with EndSeqNo 0",
                "GapFills for session messages and resent application messages cover the range",
                Rule::Replay,
            ),
            Self::GapFill => (
                "SequenceReset GapFill forwards",
                SEQUENCE,
                "FIX session test 10b",
                "A GapFill that skips five numbers, then a TestRequest at NewSeqNo",
                "The TestRequest is answered without a ResendRequest",
                Rule::Table(NONE),
            ),
            Self::SequenceReset => (
                "SequenceReset Reset forwards",
                SEQUENCE,
                "FIX session test 11a",
                "A Reset that skips five numbers, then a TestRequest at NewSeqNo",
                "The TestRequest is answered without a ResendRequest",
                Rule::Table(NONE),
            ),
            Self::ResetBackwards => (
                "SequenceReset Reset backwards",
                SEQUENCE,
                "FIX session test 11c",
                "A Reset with NewSeqNo 1",
                "A Reject with 373=5. The expected number does not change",
                Rule::Table(Expect {
                    resend: Need::No,
                    ..rejects(&[5])
                }),
            ),
            Self::GapFillBackwards => (
                "SequenceReset GapFill backwards",
                SEQUENCE,
                "FIX session test 10e",
                "A GapFill with NewSeqNo below its MsgSeqNum",
                "A Reject",
                Rule::Table(rejects(&[])),
            ),
            Self::PossDupDuplicate => (
                "PossDup duplicate of a received message",
                SEQUENCE,
                "FIX session test 2e",
                "A TestRequest with 43=Y and a MsgSeqNum that was used before",
                "The duplicate is ignored and the session goes on",
                Rule::Table(NONE),
            ),
            Self::PossDupNoOrigTime => (
                "PossDup without OrigSendingTime",
                SEQUENCE,
                "FIX session test 2g",
                "A TestRequest with 43=Y and no OrigSendingTime (122)",
                "A Reject with 373=1",
                Rule::Table(rejects(&[1])),
            ),
            Self::PossDupLateOrigTime => (
                "PossDup with OrigSendingTime after SendingTime",
                SEQUENCE,
                "FIX session test 2f",
                "A TestRequest with 43=Y and an OrigSendingTime one hour ahead",
                "A Reject with 373=10. The session can end",
                Rule::Table(Expect {
                    end: Need::May,
                    ..rejects(&[10])
                }),
            ),
            Self::MissingRequired => (
                "Missing required tag",
                MESSAGE,
                "FIX session test 14b",
                "A TestRequest without TestReqID (112)",
                "A Reject with 373=1",
                Rule::Table(rejects(&[1])),
            ),
            Self::DuplicateTag => (
                "Tag that appears twice",
                MESSAGE,
                "FIX session test 14h",
                "A TestRequest with two TestReqID (112) values",
                "A Reject, with 373=13 from FIX 4.3",
                Rule::Table(rejects(&[13])),
            ),
            Self::EmptyValue => (
                "Tag without a value",
                MESSAGE,
                "FIX session test 14d",
                "A TestRequest with an empty TestReqID (112)",
                "A Reject with 373=4",
                Rule::Table(rejects(&[4])),
            ),
            Self::WrongType => (
                "Value of the wrong type",
                MESSAGE,
                "FIX session test 14f",
                "A ResendRequest with BeginSeqNo 7=ABC",
                "A Reject with 373=6",
                Rule::Table(rejects(&[6])),
            ),
            Self::InvalidEnum => (
                "Undefined enum value",
                MESSAGE,
                "FIX session test 14e",
                "A SequenceReset with GapFillFlag 123=X",
                "A Reject with 373=5, or 6 because the field is a Boolean",
                Rule::Table(rejects(&[5, 6])),
            ),
            Self::WrongGroupCount => (
                "Wrong repeating group count",
                MESSAGE,
                "FIX session test 14i",
                "A News (35=B) with 33=2 and one text line",
                "A Reject, with 373=16 from FIX 4.3. Inconclusive when the peer does not support News",
                Rule::Table(rejects(&[16])),
            ),
            Self::UnknownTag => (
                "Tag that FIX does not define",
                MESSAGE,
                "FIX session test 14a",
                "A TestRequest with tag 4999",
                "A Reject with 373=0",
                Rule::Table(rejects(&[0])),
            ),
            Self::UnknownMsgType => (
                "Unknown MsgType",
                MESSAGE,
                "FIX session tests 2q and 2r",
                "A message with 35=ZZ",
                "A Reject with 373=11, or a BusinessMessageReject with 380=3",
                Rule::Table(Expect {
                    unsupported: true,
                    ..rejects(&[11])
                }),
            ),
            Self::StaleSendingTime => (
                "Stale SendingTime",
                MESSAGE,
                "FIX session test 2o",
                "A TestRequest with a SendingTime one hour old",
                "A Reject with 373=10, then the session ends",
                Rule::Table(rejects_and_ends(&[10])),
            ),
            Self::WrongCompId => (
                "Wrong SenderCompID in a session",
                MESSAGE,
                "FIX session test 2k",
                "A TestRequest with 49=WRONG",
                "A Reject with 373=9, then the session ends",
                Rule::Table(rejects_and_ends(&[9])),
            ),
            Self::WrongBeginString => (
                "Wrong BeginString in a session",
                MESSAGE,
                "FIX session test 2i",
                "A TestRequest with 8=FIX.4.1",
                "The session ends. A Reject or Logout can come first",
                Rule::Table(ENDS),
            ),
        };
        let credentials = matches!(
            self,
            Self::LogonWrongCredentials | Self::LogonMissingCredentials
        );
        Spec {
            scenario: self,
            title,
            group,
            client: self != Self::LogonRefused,
            venue: !credentials,
            disruptive: !matches!(
                self,
                Self::Logout | Self::SplitFrames | Self::CoalescedFrames
            ),
            reference,
            given,
            expect,
            rule,
        }
    }
}
