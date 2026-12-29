//! Session faults: one deliberate fault for each connection, on either side of the peer.
//!
//! FIXTester plays the counterparty of the selected profile: an initiator profile connects to the
//! peer, an acceptor profile waits for the peer's outbound session. Each scenario first proves a
//! clean session, because a peer that was never in step can look as if it reacted to the fault.
//!
//! [`Run`] decides and has no clock and no socket. [`drive`] owns both. The expected reactions
//! follow the FIX session-level test cases. Their numbers are in [`Scenario::spec`].
pub(crate) mod drive;
mod judge;
mod run;
mod scenario;
#[cfg(test)]
mod tests;

pub use super::oms::Outcome;
pub use drive::{Line, Report, ScenarioResult};
pub use run::Run;
pub use scenario::{Scenario, Side, Spec};

use crate::store::{Reset, SavedProfile, Store};
use crate::{Result, invalid};
use fix_dict::Version;
use fix_session::Role;
use serde::{Deserialize, Serialize};
use std::fmt;

/// A value that must not reach a log, a preview or a transcript.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(hidden)")
    }
}

/// The operator's settings.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Config {
    pub profile: i64,
    /// One scenario, or every scenario of this side.
    #[serde(default)]
    pub only: Option<Scenario>,
    /// Without `only`: also run the scenarios that disrupt the peer session.
    #[serde(default)]
    pub disruptive: bool,
    pub reply_ms: u64,
    /// How long to wait for the peer to connect, for an acceptor profile.
    pub connect_ms: u64,
    /// The first MsgSeqNum that FIXTester sends.
    pub first_seq: u64,
    /// Logon credentials that the peer requires from an initiator.
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: Secret,
    /// The target line of the preview that the operator approved.
    #[serde(default)]
    pub target: String,
}

/// What one run needs. Free of I/O.
#[derive(Debug, Clone)]
pub struct Options {
    pub side: Side,
    pub version: Version,
    pub sender: String,
    pub target: String,
    pub heartbeat: u64,
    pub reply_ms: u64,
    pub first_seq: u64,
    pub credentials: Option<(String, Secret)>,
    /// UTC at elapsed time zero.
    pub utc_ms: u64,
}

#[derive(Debug, Serialize)]
pub struct Preview {
    pub target: String,
    pub isolated: bool,
    pub frames: Vec<String>,
}

impl Config {
    pub(crate) fn options(&self, saved: &SavedProfile) -> Result<Options> {
        if !(1..=60_000).contains(&self.reply_ms) {
            return Err(invalid("Use a deadline of 1 to 60000 ms."));
        }
        if !(1_000..=600_000).contains(&self.connect_ms) {
            return Err(invalid("Wait 1000 to 600000 ms for the peer connection."));
        }
        if !(1..=1_000_000_000).contains(&self.first_seq) {
            return Err(invalid("Use a first MsgSeqNum of 1 to 1000000000."));
        }
        let p = &saved.profile;
        let username = self.username.trim();
        for text in [username, &self.password.0] {
            if text.len() > 128 || !text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
                return Err(invalid("Enter credentials in printable ASCII."));
            }
        }
        if username.is_empty() != self.password.0.is_empty() {
            return Err(invalid("Enter both the username and the password."));
        }
        if !username.is_empty() && p.version == Version::Fix42 {
            return Err(invalid("FIX.4.2 has no Username (553) and Password (554)."));
        }
        Ok(Options {
            side: match p.role {
                Role::Initiator => Side::Client,
                Role::Acceptor => Side::Venue,
            },
            version: p.version,
            sender: p.sender.clone(),
            target: p.target.clone(),
            heartbeat: p.heartbeat.into(),
            reply_ms: self.reply_ms,
            first_seq: self.first_seq,
            credentials: (!username.is_empty())
                .then(|| (username.to_owned(), self.password.clone())),
            utc_ms: crate::model::now().0,
        })
    }

    pub(crate) fn scenarios(&self, side: Side) -> Result<Vec<Scenario>> {
        if let Some(only) = self.only {
            if !only.spec().runs_on(side) {
                return Err(invalid(format!(
                    "{} needs the other side. Choose {} profile.",
                    only.spec().title,
                    match side {
                        Side::Client => "an acceptor",
                        Side::Venue => "an initiator",
                    }
                )));
            }
            return Ok(vec![only]);
        }
        Ok(Scenario::ALL
            .into_iter()
            .filter(|s| s.spec().runs_on(side) && (self.disruptive || !s.spec().disruptive))
            .collect())
    }
}

/// The preview of a run, and the text that the run command must repeat.
pub(crate) fn preview(store: &Store, saved: &SavedProfile, config: &Config) -> Result<Preview> {
    let cp = store.checkpoint(saved.id)?;
    if cp.seq.next_sender != 1 || cp.seq.next_target != 1 || cp.reset != Reset::None {
        return Err(invalid(
            "Choose a dedicated test profile with both sequences at 1 and no pending reset.",
        ));
    }
    let options = config.options(saved)?;
    let list = config.scenarios(options.side)?;
    let p = &saved.profile;
    let mut frames = Vec::new();
    for &scenario in &list {
        let spec = scenario.spec();
        frames.push(format!("--- {} ---", spec.title));
        frames.push(format!("Given {}", spec.given));
        frames.push(format!("Expected {} ({})", spec.expect, spec.reference));
        match scenario.skipped(&options) {
            Some(reason) => frames.push(format!("Skipped. {reason}")),
            None => frames.extend(Run::sample(&options, scenario).iter().map(|f| masked(f))),
        }
    }
    let Some(what) = list_name(config, &list) else {
        return Err(invalid("No scenario for this side."));
    };
    let first = match options.side {
        Side::Client => format!("connects to {}", p.address),
        Side::Venue => format!(
            "listens on {} · up to {} ms for each connection",
            p.address, config.connect_ms
        ),
    };
    Ok(Preview {
        target: format!(
            "#{} · {} · {} → {} · {first} · {what} · {} ms · 34={} first{}",
            saved.id,
            p.version.begin_string(),
            p.sender,
            p.target,
            config.reply_ms,
            config.first_seq,
            if options.credentials.is_some() {
                " · with credentials"
            } else {
                ""
            },
        ),
        isolated: list.iter().any(|s| s.spec().disruptive),
        frames,
    })
}

fn list_name(config: &Config, list: &[Scenario]) -> Option<String> {
    let first = list.first()?;
    Some(if config.only.is_some() {
        first.spec().title.to_owned()
    } else if config.disruptive {
        format!("All scenarios ({})", list.len())
    } else {
        format!("All safe scenarios ({})", list.len())
    })
}

/// A frame as text, with credentials hidden. It splits the bytes, not the text: a value can hold
/// the characters that show a separator.
pub(crate) fn masked(bytes: &[u8]) -> String {
    bytes
        .split_inclusive(|b| *b == 1)
        .map(|field| {
            let (field, end) = match field.strip_suffix(&[1]) {
                Some(field) => (field, "|"),
                None => (field, ""),
            };
            let tag = field.split(|b| *b == b'=').next();
            let tag = tag.and_then(|t| std::str::from_utf8(t).ok()?.parse().ok());
            match tag.filter(|t| super::credential(*t)) {
                Some(tag) => format!("{tag}=••••{end}"),
                None => format!("{}{end}", crate::store::escape(field)),
            }
        })
        .collect()
}
