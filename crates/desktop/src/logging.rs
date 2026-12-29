//! The log: its areas, its levels, and the control that changes the levels while FIXTester runs.
//!
//! Which level to use:
//! - `error`: an operation failed and someone must act.
//! - `warn`: unexpected, but the program carried on.
//! - `info`: a rare lifecycle event that a user wants by default.
//! - `debug`: a detail that helps with one problem.
//! - `trace`: one line for each message.
//!
//! A log line never has the bytes, the Text (58), or another free-text value of a FIX message:
//! a Logon has credentials, and a peer can repeat them in a Text. Log the MsgType, the sequence
//! number, and numeric codes. The message itself is in the timeline. A parser error can quote its
//! input, so do not log the text of one for a message or a recording.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::str::FromStr;
use std::thread;
use std::time::{Duration, Instant};

use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Registry, fmt};

use crate::{Error, Result, invalid};

pub const APP: &str = "fixtester::app";
pub const SESSION: &str = "fixtester::session";
pub const LOAD: &str = "fixtester::load";
pub const CONFORMANCE: &str = "fixtester::conformance";
pub const STORAGE: &str = "fixtester::storage";
pub const WEB: &str = "fixtester::web";

const PREFIX: &str = "fixtester";
const AREAS: [&str; 6] = [APP, SESSION, LOAD, CONFORMANCE, STORAGE, WEB];

/// `--set-log-level` writes this file in the data directory. The running FIXTester renames it to
/// `TAKEN`, applies it, then renames the same file to `APPLIED`. Removing stale files at
/// startup cannot acknowledge a change.
const REQUEST: &str = "log-level";
const TAKEN: &str = "log-level.taken";
const APPLIED: &str = "log-level.applied";
const POLL: Duration = Duration::from_millis(250);
const ANSWER_LIMIT: Duration = Duration::from_secs(5);

/// The levels as a user writes them: `debug`, or `info,session=trace`.
#[derive(Debug, Clone)]
pub struct Levels {
    text: String,
    base: Option<LevelFilter>,
    areas: Vec<(&'static str, LevelFilter)>,
}

impl Default for Levels {
    fn default() -> Self {
        Self {
            text: "info".into(),
            base: Some(LevelFilter::INFO),
            areas: Vec::new(),
        }
    }
}

impl Levels {
    fn targets(&self) -> Targets {
        let base = self.base.unwrap_or(LevelFilter::INFO);
        // Libraries log below `warn` for their own developers.
        Targets::new()
            .with_default(base.min(LevelFilter::WARN))
            .with_target(PREFIX, base)
            .with_targets(self.areas.iter().copied())
    }
}

impl std::fmt::Display for Levels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl FromStr for Levels {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let mut base = None;
        let mut areas = Vec::new();
        for item in text.split(',').map(str::trim) {
            if let Some((area, level)) = item.split_once('=') {
                let area = area.trim();
                let target = AREAS
                    .into_iter()
                    .find(|target| short(target) == area)
                    .ok_or_else(|| usage(&format!("Unknown log area {area:?}.")))?;
                areas.push((target, level_filter(level.trim())?));
            } else if base.replace(level_filter(item)?).is_some() {
                return Err(usage("Give one level for all areas."));
            }
        }
        Ok(Self {
            text: text.trim().to_owned(),
            base,
            areas,
        })
    }
}

fn short(target: &str) -> &str {
    target.rsplit("::").next().unwrap_or(target)
}

fn level_filter(level: &str) -> Result<LevelFilter> {
    Ok(match level.to_ascii_lowercase().as_str() {
        "error" => LevelFilter::ERROR,
        "warn" => LevelFilter::WARN,
        "info" => LevelFilter::INFO,
        "debug" => LevelFilter::DEBUG,
        "trace" => LevelFilter::TRACE,
        "off" => LevelFilter::OFF,
        _ => return Err(usage(&format!("Unknown log level {level:?}."))),
    })
}

fn usage(problem: &str) -> Error {
    invalid(format!(
        "{problem} Use error, warn, info, debug, trace, or off, and add an area to change only \
         that one: info,session=debug. Areas: {}.",
        AREAS.map(short).join(", ")
    ))
}

fn private_log(directory: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                .bits()
                .cast_signed(),
        )
        .open(directory.join("fixtester.log"))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(invalid(
            "The log must be a regular file without hard links.",
        ));
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Starts the log and applies each later [`request`] for `directory`.
///
/// The log goes to stderr, or to `fixtester.log` in `directory` when `to_file` is set.
pub fn start(levels: &Levels, directory: &Path, to_file: bool) -> Result<()> {
    let writer = if to_file {
        BoxMakeWriter::new(private_log(directory)?)
    } else {
        BoxMakeWriter::new(std::io::stderr)
    };
    let (filter, handle) = reload::Layer::new(levels.targets());
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(writer))
        .try_init()
        .map_err(|error| invalid(format!("The log did not start: {error}")))?;

    // A request that no process applied must not change this run.
    for name in [REQUEST, TAKEN] {
        match std::fs::remove_file(directory.join(name)) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    let directory = directory.to_owned();
    thread::Builder::new()
        .name("fixtester-log".into())
        .spawn(move || watch(&directory, &handle))?;
    Ok(())
}

fn watch(directory: &Path, handle: &reload::Handle<Targets, Registry>) {
    let taken = directory.join(TAKEN);
    loop {
        thread::sleep(POLL);
        // The rename decides between this process and a command that withdraws its request.
        match std::fs::rename(directory.join(REQUEST), &taken) {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::error!(target: APP, "The log level cannot change until the next start: {error}");
                return;
            }
            Ok(()) => {}
        }
        let result = std::fs::read_to_string(&taken)
            .map_err(Error::from)
            .and_then(|text| text.parse::<Levels>())
            .and_then(|levels| apply(&levels, handle));
        let answer = match result {
            Ok(()) => std::fs::rename(&taken, directory.join(APPLIED)),
            Err(error) => {
                tracing::warn!(target: APP, "Log level not changed: {error}");
                std::fs::remove_file(&taken)
            }
        };
        if let Err(error) = answer {
            tracing::warn!(target: APP, "Cannot confirm the log level: {error}");
        }
    }
}

fn apply(levels: &Levels, handle: &reload::Handle<Targets, Registry>) -> Result<()> {
    // One line says why the log becomes quiet or busy, at whichever side shows `info`.
    let before = tracing::enabled!(target: APP, tracing::Level::INFO);
    if before {
        tracing::info!(target: APP, "Log level changes to {levels}");
    }
    handle
        .modify(|current| {
            if levels.base.is_some() {
                *current = levels.targets();
            } else {
                current.extend(levels.areas.iter().copied());
            }
        })
        .map_err(|error| invalid(error.to_string()))?;
    if !before {
        tracing::info!(target: APP, "Log level changed to {levels}");
    }
    Ok(())
}

/// Asks the FIXTester that uses `directory` to change its log level, and waits until it did.
pub fn request(directory: &Path, levels: &Levels) -> Result<()> {
    if !in_use(directory)? {
        return Err(invalid(format!(
            "No running FIXTester uses {}. Give the --data-dir of the running one, or start it with --log-level.",
            directory.display()
        )));
    }
    // One command at a time, so each one gets the answer to its own request.
    let turn = File::open(directory)?;
    turn.lock()?;
    let (request, taken) = (directory.join(REQUEST), directory.join(TAKEN));
    // A rename shows the reader a complete file.
    let mut partial = tempfile::NamedTempFile::new_in(directory)?;
    partial.write_all(levels.text.as_bytes())?;
    let sent = partial.persist(&request).map_err(|e| e.error)?;
    let deadline = Instant::now() + ANSWER_LIMIT;
    // The order matters: a request that is gone is already `taken`.
    while request.try_exists()? || taken.try_exists()? {
        if Instant::now() >= deadline {
            return Err(invalid(if std::fs::remove_file(&request).is_ok() {
                "The running FIXTester did not answer, so its log level is unchanged."
            } else {
                "The running FIXTester has the new log level but cannot write its log now. The level changes when it can, for example when its terminal is no longer paused."
            }));
        }
        thread::sleep(Duration::from_millis(50));
    }
    // A previous command that timed out may also have left an answer.
    let applied = directory.join(APPLIED);
    let inode = sent.metadata()?.ino();
    if !std::fs::symlink_metadata(&applied).is_ok_and(|answer| answer.ino() == inode) {
        return Err(invalid("FIXTester did not confirm the log level change."));
    }
    std::fs::remove_file(applied)?;
    Ok(())
}

/// Whether a FIXTester holds the lock of the database in `directory`.
fn in_use(directory: &Path) -> Result<bool> {
    let mut lock = match std::fs::canonicalize(directory.join(crate::DATABASE)) {
        Ok(database) => database.into_os_string(),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    lock.push(".lock");
    match File::open(lock) {
        Ok(file) => Ok(file.try_lock_shared().is_err()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use tracing::Level;

    #[test]
    fn an_existing_log_becomes_private_and_links_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let path = dir.join("fixtester.log");
        let file = File::create(&path).unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o644))
            .unwrap();
        private_log(dir).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let other = dir.join("other");
        std::fs::hard_link(&path, &other).unwrap();
        assert!(private_log(dir).is_err());
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(other, &path).unwrap();
        assert!(private_log(dir).is_err());
    }

    fn shows(levels: &str, target: &str, level: Level) -> bool {
        let levels: Levels = levels.parse().unwrap();
        levels.targets().would_enable(target, &level)
    }

    #[test]
    fn one_level_sets_every_area_and_an_area_can_differ() {
        assert!(shows("info", SESSION, Level::INFO));
        assert!(!shows("info", SESSION, Level::DEBUG));
        assert!(shows("warn,session=trace", SESSION, Level::TRACE));
        assert!(!shows("warn,session=trace", LOAD, Level::INFO));
        assert!(shows("session=debug", LOAD, Level::INFO));
        assert!(!shows("off", APP, Level::ERROR));
        // The log shows its levels in capitals.
        assert!(shows("DEBUG", SESSION, Level::DEBUG));
        // A line with no area follows the base level.
        assert!(shows("debug", "fixtester_desktop::store", Level::DEBUG));
    }

    #[test]
    fn libraries_stay_at_warn_so_debug_shows_only_fixtester() {
        assert!(shows("trace", "hyper::proto", Level::WARN));
        assert!(!shows("trace", "hyper::proto", Level::INFO));
        assert!(!shows("error", "hyper::proto", Level::WARN));
    }

    #[test]
    fn a_wrong_level_or_area_names_the_problem_and_the_choices() {
        for (text, problem) in [
            ("debgu", "Unknown log level \"debgu\"."),
            ("", "Unknown log level \"\"."),
            ("info,", "Unknown log level \"\"."),
            ("session=loud", "Unknown log level \"loud\"."),
            ("info,sesion=debug", "Unknown log area \"sesion\"."),
            ("info,debug", "Give one level for all areas."),
        ] {
            let error = text.parse::<Levels>().unwrap_err().to_string();
            assert!(error.starts_with(problem), "{text:?}: {error}");
            assert!(error.contains("Use error, warn, info, debug, trace, or off"));
            assert!(error.contains("app, session, load, conformance, storage, web"));
        }
    }
}
