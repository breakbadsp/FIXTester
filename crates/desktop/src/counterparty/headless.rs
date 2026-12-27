//! Runs the OMS regression suite without a user interface and compares it with a saved report.
use super::baseline;
use super::suite_report::{Report, Suite, junit};
use super::{Command, oms};
use crate::engine::{Engine, ProfileInput, ProfileSnapshot};
use crate::model::now;
use crate::store::SavedProfile;
use crate::{Result, invalid};
use serde::{Deserialize, Deserializer, de::Error as _};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use super::baseline::Exit;

const POLL: Duration = Duration::from_millis(50);

/// The command line of a headless run.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub config: PathBuf,
    pub report_out: Option<PathBuf>,
    pub junit_out: Option<PathBuf>,
    pub baseline: Option<PathBuf>,
    pub strict: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    client: SessionRef,
    venue: SessionRef,
    #[serde(default = "connect_timeout_ms")]
    connect_timeout_ms: u64,
    /// Start both sessions at sequence number 1, for an OMS that starts without saved state.
    #[serde(default)]
    restart_sequences: bool,
    /// [`oms::Config`] without the two session ids.
    oms: serde_json::Map<String, serde_json::Value>,
}

fn connect_timeout_ms() -> u64 {
    30_000
}

#[derive(Debug)]
enum SessionRef {
    /// The name of a saved profile.
    Saved(String),
    Defined(Definition),
}

/// A session without a role, because the leg gives the role.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    name: Option<String>,
    version: String,
    sender: String,
    target: String,
    address: String,
    #[serde(default = "heartbeat")]
    heartbeat: u16,
}

fn heartbeat() -> u16 {
    30
}

impl<'de> Deserialize<'de> for SessionRef {
    fn deserialize<D: Deserializer<'de>>(source: D) -> std::result::Result<Self, D::Error> {
        // An untagged enum would hide which field is wrong.
        match serde_json::Value::deserialize(source)? {
            serde_json::Value::String(name) => Ok(Self::Saved(name)),
            other => serde_json::from_value(other)
                .map(Self::Defined)
                .map_err(|e| D::Error::custom(format!("session: {e}"))),
        }
    }
}

impl SessionRef {
    /// Finds or saves the profile. A definition keeps the sequence numbers of a profile with the
    /// same version and CompIDs, because the database allows only one.
    fn resolve(&self, engine: &Engine, leg: &str, role: &str) -> Result<SavedProfile> {
        let saved = engine.profiles()?;
        let (id, input) = match self {
            Self::Saved(name) => {
                let mut matches = saved.into_iter().filter(|p| p.name == *name);
                let found = matches.next().ok_or_else(|| {
                    invalid(format!("No saved profile has the {leg} name {name:?}."))
                })?;
                if matches.next().is_some() {
                    return Err(invalid(format!(
                        "More than one saved profile has the {leg} name {name:?}."
                    )));
                }
                (found.id, input_of(found))
            }
            Self::Defined(session) => {
                let mut input = ProfileInput {
                    id: None,
                    name: String::new(),
                    version: session.version.clone(),
                    sender: session.sender.clone(),
                    target: session.target.clone(),
                    role: role.into(),
                    address: session.address.clone(),
                    heartbeat: session.heartbeat,
                };
                let version = crate::engine::parse_version(&session.version)?.begin_string();
                let same = saved.into_iter().find(|p| {
                    p.version == version
                        && p.sender == session.sender.trim()
                        && p.target == session.target.trim()
                });
                input.id = same.as_ref().map(|p| p.id);
                input.name = session
                    .name
                    .clone()
                    .or_else(|| same.map(|p| p.name))
                    .unwrap_or_else(|| format!("Suite {leg}"));
                (engine.save_profile(&input)?, input)
            }
        };
        let profile = input.into_profile()?;
        Ok(SavedProfile { id, profile })
    }
}

fn input_of(p: ProfileSnapshot) -> ProfileInput {
    ProfileInput {
        id: Some(p.id),
        name: p.name,
        version: p.version,
        sender: p.sender,
        target: p.target,
        role: p.role,
        address: p.address,
        heartbeat: p.heartbeat,
    }
}

/// An output file. The temporary file beside it shows before the run that the folder is
/// writable, holds order data for the owner only, and replaces the target in one step.
struct Output {
    path: PathBuf,
    file: tempfile::NamedTempFile,
}

impl Output {
    fn reserve(path: &Path) -> Result<Self> {
        let fail = |e: String| invalid(format!("Cannot write {}: {e}", path.display()));
        // The rename would replace a device such as /dev/stdout with a file.
        if std::fs::metadata(path).is_ok_and(|m| !m.is_file()) {
            return Err(fail("It is not a regular file.".into()));
        }
        let path = slot(path).map_err(|e| fail(e.to_string()))?;
        let folder = path.parent().unwrap_or(Path::new("/"));
        let file = tempfile::NamedTempFile::new_in(folder).map_err(|e| fail(e.to_string()))?;
        Ok(Self { path, file })
    }

    fn write(mut self, bytes: &[u8]) -> Result<()> {
        self.file.write_all(bytes)?;
        self.file.as_file().sync_all()?;
        self.file
            .persist(&self.path)
            .map_err(|e| invalid(format!("Cannot write {}: {e}", self.path.display())))?;
        Ok(())
    }
}

/// The folder entry that `path` names, with the folder resolved.
fn slot(path: &Path) -> std::io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("The path has no file name."))?;
    let folder = match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    Ok(std::fs::canonicalize(folder)?.join(name))
}

/// Reserves the output files. None of them may replace an input or another output.
fn reserve_outputs(options: &Options) -> Result<(Option<Output>, Option<Output>)> {
    let reserve = |path: &Option<PathBuf>| path.as_deref().map(Output::reserve).transpose();
    let outputs = (reserve(&options.report_out)?, reserve(&options.junit_out)?);
    let mut used = Vec::new();
    for input in [Some(&options.config), options.baseline.as_ref()]
        .into_iter()
        .flatten()
    {
        used.extend([slot(input)?, std::fs::canonicalize(input)?]);
    }
    for output in [&outputs.0, &outputs.1].into_iter().flatten() {
        if used.contains(&output.path) {
            return Err(invalid(format!(
                "{} is also another file of this run. Choose a new path.",
                output.path.display()
            )));
        }
        used.push(output.path.clone());
    }
    Ok(outputs)
}

fn read_config(path: &Path) -> Result<Config> {
    let raw = std::fs::read(path)
        .map_err(|e| invalid(format!("Suite config {}: {e}", path.display())))?;
    let config: Config =
        serde_json::from_slice(&raw).map_err(|e| invalid(format!("Invalid suite config: {e}")))?;
    if config.oms.contains_key("client") || config.oms.contains_key("venue") {
        return Err(invalid(
            "Invalid suite config: put client and venue beside \"oms\", not in it.",
        ));
    }
    Ok(config)
}

/// Runs the suite, writes the reports and prints the result. An error means that no verdict
/// exists: the caller must exit as for [`Exit::Incomplete`].
pub fn run(database: &Path, options: &Options) -> Result<Exit> {
    let config = read_config(&options.config)?;
    let baseline = options
        .baseline
        .as_deref()
        .map(Report::read_baseline)
        .transpose()?;
    let (report_out, junit_out) = reserve_outputs(options)?;

    let engine = Engine::open(database)?;
    let result = run_suite(&engine, &config);
    engine.shutdown();
    let mut report = result?;

    let baseline = baseline.as_ref();
    report.comparison = baseline.map(|b| baseline::compare(b, &report));
    let exit = baseline::exit(&report, baseline, options.strict);
    // A closed pipe must not lose the report files.
    let _ = std::io::stdout()
        .lock()
        .write_all(baseline::describe(&report, exit).as_bytes());
    if let Some(out) = report_out {
        out.write(&report.json()?)?;
    }
    if let Some(out) = junit_out {
        let xml = junit(&report, |suite, result| {
            baseline::expected(suite, result, baseline, options.strict)
        });
        out.write(xml.as_bytes())?;
    }
    Ok(exit)
}

fn run_suite(engine: &Engine, config: &Config) -> Result<Report> {
    let client = config.client.resolve(engine, "client", "initiator")?;
    let venue = config.venue.resolve(engine, "venue", "acceptor")?;
    if client.id == venue.id {
        return Err(invalid("The client and the venue are the same session."));
    }
    let mut value = config.oms.clone();
    value.insert("client".into(), client.id.into());
    value.insert("venue".into(), venue.id.into());
    let suite: oms::Config = serde_json::from_value(value.into())
        .map_err(|e| invalid(format!("Invalid suite config: oms: {e}")))?;
    // Find a bad setting before the OMS sees a Logon.
    let plan = suite.plan(&client, &venue, |label| {
        Ok(engine.load_globals()?.group(label).cloned())
    })?;

    // The venue listens first, so an OMS that connects out when a client logs on finds it.
    for saved in [&venue, &client] {
        if config.restart_sequences {
            engine.reset_local(saved.id)?;
        }
        engine.start_session(saved.id, false)?;
    }
    let limit = Duration::from_millis(config.connect_timeout_ms);
    wait_active(engine, [client.id, venue.id], limit)?;

    let started = now().0;
    let clock = Instant::now();
    let quiet = Duration::from_millis(plan.longest_wait_ms().max(60_000).saturating_mul(30));
    engine.counterparty(Command::Suite(suite))?;
    wait_done(engine, quiet)?;
    let lab = engine.counterparty_lab();
    let result = lab.suite().ok_or_else(|| {
        invalid(format!(
            "The suite gave no report: {}",
            lab.status().message
        ))
    })?;
    let duration = u64::try_from(clock.elapsed().as_millis()).unwrap_or(u64::MAX);
    // Log out one leg after the other, so the OMS sees an orderly end of both.
    engine.stop_session(client.id);
    engine.stop_session(venue.id);
    Ok(Report::new(started, duration, vec![Suite::from(&*result)]))
}

fn wait_active(engine: &Engine, ids: [i64; 2], limit: Duration) -> Result<()> {
    let start = Instant::now();
    loop {
        let profiles = engine.profiles()?;
        let legs: Vec<_> = profiles.iter().filter(|p| ids.contains(&p.id)).collect();
        if legs.len() == ids.len() && legs.iter().all(|p| p.active) {
            return Ok(());
        }
        let state = |p: &ProfileSnapshot| {
            let notice = if p.notice.is_empty() { "" } else { " · " };
            format!("{:?} is {}{notice}{}", p.name, p.phase, p.notice)
        };
        if let Some(stopped) = legs.iter().find(|p| !p.running) {
            return Err(invalid(format!(
                "Session {}. The suite did not run.",
                state(stopped)
            )));
        }
        if start.elapsed() >= limit {
            return Err(invalid(format!(
                "The sessions were not both active after {} ms: {}. The suite did not run.",
                limit.as_millis(),
                legs.iter().map(|p| state(p)).collect::<Vec<_>>().join("; ")
            )));
        }
        std::thread::sleep(POLL);
    }
}

/// Waits for the suite thread. No scenario needs `quiet` without progress, so a longer silence
/// means that the thread died.
fn wait_done(engine: &Engine, quiet: Duration) -> Result<()> {
    let lab = engine.counterparty_lab();
    let mut last = (String::new(), Instant::now());
    loop {
        let status = lab.status();
        if !status.busy {
            return Ok(());
        }
        if status.message != last.0 {
            eprintln!("{}", status.message);
            last = (status.message, Instant::now());
        } else if last.1.elapsed() > quiet {
            return Err(invalid(format!("The suite stopped at: {}", last.0)));
        }
        std::thread::sleep(POLL);
    }
}
