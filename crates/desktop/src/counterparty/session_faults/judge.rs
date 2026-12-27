//! Turns the evidence of one fault into a verdict. Pure.
use super::scenario::{Rule, Scenario};
use super::{Outcome, Side};
use fix_dict::Version;
use std::fmt::Write as _;

/// What the rule says about one reaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Need {
    No,
    May,
    Must,
}

/// The reactions that one table row allows.
#[derive(Debug, Clone, Copy)]
pub(super) struct Expect {
    pub reject: Need,
    /// The allowed `SessionRejectReason` values. Empty allows each value.
    pub reasons: &'static [u64],
    /// A BusinessMessageReject for an unsupported MsgType can replace the Reject.
    pub unsupported: bool,
    /// The peer ends the session.
    pub end: Need,
    /// A ResendRequest from the first missing number.
    pub resend: Need,
    /// The peer handles the faulty message as if it were valid.
    pub processed: Need,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Reject {
    pub reason: Option<String>,
    pub tag: Option<String>,
}

/// What the peer did after the fault.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // Independent observations.
pub(super) struct Facts {
    /// A Reject (35=3) that names the faulty message.
    pub reject: Option<Reject>,
    /// The BusinessRejectReason of a 35=j that names the faulty message.
    pub business: Option<String>,
    /// How often the peer handled the faulty message as valid.
    pub processed: usize,
    /// BeginSeqNo of the first ResendRequest.
    pub resend: Option<String>,
    /// The peer asked for the right range.
    pub resend_ok: bool,
    pub logout: Option<String>,
    pub closed: bool,
    /// The peer answered the valid TestRequest that followed the fault.
    pub alive: bool,
    /// The peer broke another rule while FIXTester watched the reaction.
    pub violation: Option<String>,
    pub test_request: bool,
    /// The reset Logon was confirmed with 141=Y and MsgSeqNum 1.
    pub reset_ok: bool,
    /// The peer covered the requested range.
    pub replayed: bool,
    /// The peer used the session although its Logon was refused.
    pub used: Option<String>,
    /// The deadline passed.
    pub late: bool,
}

impl Facts {
    pub fn ended(&self) -> bool {
        self.closed || self.logout.is_some()
    }

    /// The reactions in the order that a reader wants them.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(reject) = &self.reject {
            let mut text = "Reject".to_owned();
            if let Some(reason) = &reject.reason {
                let _ = write!(text, " 373={reason}");
            }
            if let Some(tag) = &reject.tag {
                let _ = write!(text, " for tag {tag}");
            }
            parts.push(text);
        }
        if let Some(reason) = &self.business {
            parts.push(format!("BusinessMessageReject 380={reason}"));
        }
        if self.processed > 0 {
            parts.push("Handled the message as valid".into());
        }
        if self.test_request {
            parts.push("TestRequest".into());
        }
        if let Some(begin) = &self.resend {
            parts.push(format!("ResendRequest from {begin}"));
        }
        if self.replayed {
            parts.push("Replayed the range".into());
        }
        if let Some(text) = &self.logout {
            parts.push(if text.is_empty() {
                "Logout".into()
            } else {
                format!("Logout \"{text}\"")
            });
        }
        if self.closed {
            parts.push("Disconnect".into());
        } else if self.alive {
            parts.push("Session went on".into());
        }
        if parts.is_empty() {
            "None".into()
        } else {
            parts.join(", ")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub outcome: Outcome,
    pub reason: String,
    /// What the peer did. Empty when the scenario did not reach the fault.
    pub reaction: String,
    pub notes: Vec<String>,
}

type Judged = (Outcome, String);

fn pass(text: &str) -> Judged {
    (Outcome::Pass, text.into())
}
fn fail(text: impl Into<String>) -> Judged {
    (Outcome::Fail, text.into())
}
fn unproven(text: &str) -> Judged {
    (Outcome::Inconclusive, text.into())
}

pub(super) fn judge(
    scenario: Scenario,
    side: Side,
    version: Version,
    facts: &Facts,
    notes: &mut Vec<String>,
) -> Judged {
    if let Some(text) = &facts.violation {
        return fail(text.clone());
    }
    match scenario.spec().rule {
        Rule::Table(expect) => table(scenario, version, &expect, facts, notes),
        Rule::Logout => match (&facts.logout, facts.closed) {
            (Some(_), _) => pass("The peer answered the Logout."),
            (None, true) => fail("The peer disconnected without a Logout reply."),
            (None, false) => fail("The peer did not answer the Logout by the deadline."),
        },
        Rule::Refused => {
            if let Some(used) = &facts.used {
                fail(format!(
                    "The peer used the refused session: it sent {used}."
                ))
            } else if facts.ended() {
                pass("The peer accepted the refusal.")
            } else {
                unproven(
                    "The peer sent nothing and stayed connected. FIXTester closed the connection.",
                )
            }
        }
        Rule::Silence => {
            if facts.test_request && facts.ended() {
                pass("The peer sent a TestRequest, then ended the silent session.")
            } else if facts.ended() {
                fail("The peer ended the silent session without a TestRequest.")
            } else if facts.test_request {
                fail("The peer sent a TestRequest but kept the silent session after its deadline.")
            } else {
                fail("The peer sent no TestRequest by the deadline.")
            }
        }
        Rule::Disconnect => {
            if facts.alive {
                pass("The peer connected again and continued its sequence.")
            } else if facts.ended() {
                fail("The peer refused the session after the disconnect.")
            } else {
                fail("The peer did not answer after it connected again.")
            }
        }
        Rule::LogonReset => {
            if facts.alive && (facts.reset_ok || side == Side::Venue) {
                pass("The peer accepted the reset. Both sides continue from 1.")
            } else if facts.processed > 0 && !facts.reset_ok {
                fail("The peer answered the reset Logon without 141=Y and MsgSeqNum 1.")
            } else if facts.ended() {
                pass("The peer refused the reset. FIX leaves this to the agreement of both sides.")
            } else {
                fail("The peer neither confirmed nor refused the reset by the deadline.")
            }
        }
        Rule::Replay => {
            if facts.reject.is_some() {
                fail("The peer rejected a valid ResendRequest.")
            } else if facts.ended() {
                fail("The peer ended the session after a valid ResendRequest.")
            } else if !facts.replayed {
                fail("The peer did not cover the requested range by the deadline.")
            } else if facts.alive {
                pass("The peer covered the range and the session went on.")
            } else {
                fail("The peer covered the range, then stopped answering.")
            }
        }
    }
}

/// Checks SessionRejectReason (373). Returns the defect.
fn reject_reason(
    version: Version,
    expect: &Expect,
    facts: &Facts,
    notes: &mut Vec<String>,
) -> Option<String> {
    let given = facts.reject.as_ref().and_then(|r| r.reason.as_deref());
    if let Some(given) = given {
        // FIX 4.2 defines the values 0 to 11.
        let defined = |r: &u64| *r <= 11 || version != Version::Fix42;
        let known = expect.reasons.iter().any(defined);
        let right = expect.reasons.iter().any(|r| r.to_string() == given);
        if given == "99" && known && version == Version::Fix44 {
            notes.push("SessionRejectReason (373) is 99, Other. FIX has an exact value.".into());
        } else if known && !right {
            return Some(format!(
                "The Reject has the wrong SessionRejectReason (373={given})."
            ));
        }
    } else if facts.reject.is_some() && !expect.reasons.is_empty() {
        notes.push("The Reject has no SessionRejectReason (373).".into());
    }
    None
}

fn table(
    scenario: Scenario,
    version: Version,
    expect: &Expect,
    facts: &Facts,
    notes: &mut Vec<String>,
) -> Judged {
    let reason = facts.reject.as_ref().and_then(|r| r.reason.as_deref());
    let refused_type = reason == Some("11") || facts.business.as_deref() == Some("3");
    if scenario == Scenario::WrongGroupCount && refused_type {
        return unproven(
            "The peer does not support News (35=B), so it did not check the group count.",
        );
    }
    let business_ok = expect.unsupported && facts.business.as_deref() == Some("3");
    if facts.business.is_some() && !business_ok {
        return fail("The peer used a BusinessMessageReject for a session-level fault.");
    }
    let rejected = facts.reject.is_some() || business_ok;
    if facts.resend.is_some() && !facts.resend_ok && expect.resend == Need::Must {
        return fail("The ResendRequest does not start at the first missing number.");
    }
    let wanted = if scenario == Scenario::CoalescedFrames {
        2
    } else {
        1
    };
    for (need, got, missing, extra) in [
        (
            expect.processed,
            facts.processed >= wanted,
            "The peer did not answer the TestRequest by the deadline.",
            "The peer handled the faulty message as valid.",
        ),
        (
            expect.reject,
            rejected,
            "The peer did not reject the message.",
            "The peer rejected the message. FIX requires it to be ignored or handled.",
        ),
        (
            expect.resend,
            facts.resend.is_some(),
            "The peer did not ask for the missing message.",
            "The peer asked for messages that it must not miss.",
        ),
        (
            expect.end,
            facts.ended(),
            "The peer kept the session.",
            "The peer ended the session.",
        ),
    ] {
        match need {
            Need::Must if !got => return fail(missing),
            Need::No if got => return fail(extra),
            _ => {}
        }
    }
    if let Some(wrong) = reject_reason(version, expect, facts, notes) {
        return fail(wrong);
    }
    if expect.end == Need::Must && facts.logout.is_none() && !scenario.at_logon() {
        notes.push("The peer disconnected without a Logout.".into());
    }
    if facts.ended() {
        return pass("The peer ended the session as FIX requires or allows.");
    }
    if !facts.alive {
        return fail("The peer stopped answering after the fault.");
    }
    pass("The peer reacted as FIX requires and the session went on.")
}
