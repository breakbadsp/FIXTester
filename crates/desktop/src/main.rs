#[cfg(feature = "gui")]
mod software;
#[cfg(feature = "gui")]
mod ui;

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use fixtester_desktop::counterparty::headless;
use fixtester_desktop::logging::{self, Levels};
use fixtester_desktop::{DATABASE, Result, invalid};

#[cfg(feature = "gui")]
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[cfg(feature = "gui")]
use software::{HostOptions, UnixBackend};

const LOCAL_WEB: &str = "127.0.0.1:18444";

const USAGE: &str = "Usage: fixtester [--data-dir PATH] [MODE] [OPTIONS]

  --version, -V         Print the version and exit

Modes:
  (default)             Native CPU-rendered desktop GUI (zero OpenGL/Mesa)
  --web                 Embedded Web UI server (local or external access)
  --tui                 Native Terminal UI (works over SSH, zero GUI libs)
  --load-config PATH    Headless load/benchmark runner from a LoadConfig JSON file
  --suite-config PATH   Headless OMS regression suite from a suite JSON file
  --smoke               Verify rendered desktop frame and exit
  --smoke-resize        Verify desktop resize/maximize lifecycle and exit

Log options:
  --log-level LEVELS      Log level at start (default: info)
  --set-log-level LEVELS  Change the log level of the running FIXTester and exit
                          LEVELS: error, warn, info, debug, trace or off, for all areas
                          or for one: info,session=debug
                          Areas: app, session, load, conformance, storage, web

Load options (with --load-config):
  --load-report-out PATH  Write standalone report (.html, .json, or .csv)

Suite options (with --suite-config):
  --suite-report-out PATH  Write the JSON report. It can be a later baseline
  --suite-junit-out PATH   Write JUnit XML
  --suite-baseline PATH    Compare with an earlier JSON report. Known failures do not fail the run
  --suite-strict           Every scenario must pass, also with a baseline
  Exit codes: 0 as expected, 1 failure or regression, 2 could not run or cut short

Web options (with --web):
  --listen IP:PORT      Bind address (default: 127.0.0.1:18444; use 0.0.0.0:8080 for LAN)
  --token SECRET        Access token (or FIXTESTER_WEB_TOKEN env; auto-generated on non-loopback)
  --no-auth             Disable token auth on non-loopback binds
  --tls-cert PATH       PEM certificate chain for pure-Rust HTTPS (rustls)
  --tls-key PATH        PEM private key for pure-Rust HTTPS (rustls)";

fn main() -> std::process::ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("FIXTester: {error}");
            // A suite run that never gave a verdict must not look like a regression.
            if std::env::args_os().any(|a| a.as_encoded_bytes().starts_with(b"--suite-")) {
                return (headless::Exit::Incomplete as u8).into();
            }
            std::process::ExitCode::FAILURE
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SmokeMode {
    None,
    Frame,
    Resize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppMode {
    Gui,
    Web,
    Tui,
    Load,
    Suite,
}

#[derive(Debug)]
struct CliArgs {
    directory: PathBuf,
    mode: AppMode,
    smoke: SmokeMode,
    listen: SocketAddr,
    token: Option<String>,
    no_auth: bool,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    load_config: Option<PathBuf>,
    load_report_out: Option<PathBuf>,
    log_level: Levels,
    set_log_level: Option<Levels>,
    suite: headless::Options,
    show_help: bool,
}

fn parse_arguments(args: impl IntoIterator<Item = OsString>) -> Result<CliArgs> {
    let mut iter = args.into_iter();
    let mut directory = None;
    let mut cli = CliArgs {
        directory: PathBuf::new(),
        mode: AppMode::Gui,
        smoke: SmokeMode::None,
        listen: LOCAL_WEB
            .parse()
            .map_err(|_| invalid("Invalid default listen address."))?,
        token: std::env::var("FIXTESTER_WEB_TOKEN")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty()),
        no_auth: false,
        tls_cert: None,
        tls_key: None,
        load_config: None,
        load_report_out: None,
        log_level: Levels::default(),
        set_log_level: None,
        suite: headless::Options::default(),
        show_help: false,
    };

    let mut requested_mode: Option<AppMode> = None;
    while let Some(arg) = iter.next() {
        apply_flag(
            &arg,
            &mut iter,
            &mut cli,
            &mut directory,
            &mut requested_mode,
        )?;
    }

    if cli.set_log_level.is_some() && (requested_mode.is_some() || cli.smoke != SmokeMode::None) {
        return Err(invalid(
            "--set-log-level cannot be combined with a startup mode.",
        ));
    }
    if cli.smoke != SmokeMode::None {
        if cli.mode != AppMode::Gui {
            return Err(invalid("--smoke cannot be combined with --web or --tui."));
        }
        if directory.is_none() {
            return Err(invalid("--smoke requires a separate --data-dir."));
        }
    }
    if cli.mode != AppMode::Web && (cli.no_auth || cli.tls_cert.is_some() || cli.tls_key.is_some())
    {
        return Err(invalid(
            "--no-auth, --tls-cert, and --tls-key require --web.",
        ));
    }
    let suite = &cli.suite;
    if cli.mode != AppMode::Suite
        && (suite.strict
            || suite.report_out.is_some()
            || suite.junit_out.is_some()
            || suite.baseline.is_some())
    {
        return Err(invalid("The --suite options require --suite-config."));
    }
    if !cli.show_help {
        cli.directory = directory
            .or_else(default_data_directory)
            .ok_or_else(|| invalid("Set --data-dir, XDG_DATA_HOME, or HOME."))?;
    }
    Ok(cli)
}

fn apply_flag(
    arg: &OsString,
    iter: &mut impl Iterator<Item = OsString>,
    cli: &mut CliArgs,
    directory: &mut Option<PathBuf>,
    requested_mode: &mut Option<AppMode>,
) -> Result<()> {
    if arg == "--help" || arg == "-h" {
        cli.show_help = true;
    } else if arg == "--data-dir" {
        *directory = Some(PathBuf::from(next_arg(iter, "--data-dir")?));
    } else if arg == "--web" {
        set_mode(cli, requested_mode, AppMode::Web)?;
    } else if arg == "--tui" {
        set_mode(cli, requested_mode, AppMode::Tui)?;
    } else if arg == "--listen" {
        cli.listen = next_listen_address(iter)?;
        set_mode(cli, requested_mode, AppMode::Web)?;
    } else if arg == "--token" {
        let raw = next_arg(iter, "--token")?;
        let text = raw
            .to_str()
            .ok_or_else(|| invalid("--token must be valid UTF-8."))?
            .trim()
            .to_owned();
        if text.is_empty() {
            return Err(invalid("--token cannot be empty."));
        }
        cli.token = Some(text);
    } else if arg == "--no-auth" {
        cli.no_auth = true;
    } else if arg == "--tls-cert" {
        cli.tls_cert = Some(PathBuf::from(next_arg(iter, "--tls-cert")?));
    } else if arg == "--tls-key" {
        cli.tls_key = Some(PathBuf::from(next_arg(iter, "--tls-key")?));
    } else if arg == "--load-config" {
        cli.load_config = Some(PathBuf::from(next_arg(iter, "--load-config")?));
        set_mode(cli, requested_mode, AppMode::Load)?;
    } else if arg == "--load-report-out" {
        cli.load_report_out = Some(PathBuf::from(next_arg(iter, "--load-report-out")?));
    } else if arg == "--log-level" {
        cli.log_level = next_levels(iter, "--log-level")?;
    } else if arg == "--set-log-level" {
        cli.set_log_level = Some(next_levels(iter, "--set-log-level")?);
    } else if arg == "--suite-config" {
        cli.suite.config = suite_path(iter, "--suite-config")?;
        set_mode(cli, requested_mode, AppMode::Suite)?;
    } else if arg == "--suite-report-out" {
        cli.suite.report_out = Some(suite_path(iter, "--suite-report-out")?);
    } else if arg == "--suite-junit-out" {
        cli.suite.junit_out = Some(suite_path(iter, "--suite-junit-out")?);
    } else if arg == "--suite-baseline" {
        cli.suite.baseline = Some(suite_path(iter, "--suite-baseline")?);
    } else if arg == "--suite-strict" {
        cli.suite.strict = true;
    } else if arg == "--smoke" {
        cli.smoke = SmokeMode::Frame;
    } else if arg == "--smoke-resize" {
        cli.smoke = SmokeMode::Resize;
    } else {
        return Err(invalid(USAGE));
    }
    Ok(())
}

fn set_mode(cli: &mut CliArgs, requested: &mut Option<AppMode>, mode: AppMode) -> Result<()> {
    if let Some(prev) = *requested
        && prev != mode
    {
        return Err(invalid("Choose one mode."));
    }
    *requested = Some(mode);
    cli.mode = mode;
    Ok(())
}

fn next_arg(iter: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<OsString> {
    iter.next()
        .ok_or_else(|| invalid(format!("{flag} requires a value.")))
}

fn next_listen_address(iter: &mut impl Iterator<Item = OsString>) -> Result<SocketAddr> {
    let raw = next_arg(iter, "--listen")?;
    let text = raw
        .to_str()
        .ok_or_else(|| invalid("--listen must be valid UTF-8."))?;
    let local;
    let address = if let Some(port) = text.strip_prefix("localhost:") {
        local = format!("127.0.0.1:{port}");
        &local
    } else if text == "localhost" {
        LOCAL_WEB
    } else {
        text
    };
    address
        .parse()
        .map_err(|_| invalid("Invalid --listen address (use IP:PORT, e.g. 0.0.0.0:8080)."))
}

fn next_levels(iter: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<Levels> {
    next_arg(iter, flag)?.to_string_lossy().parse()
}

/// An empty shell variable must not turn the next option, for example `--suite-strict`, into a
/// file name.
fn suite_path(iter: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<PathBuf> {
    let value = next_arg(iter, flag)?;
    if value.is_empty() || value.as_encoded_bytes().starts_with(b"--") {
        return Err(invalid(format!(
            "{flag} requires a path. Write ./--name for a name that starts with --."
        )));
    }
    Ok(PathBuf::from(value))
}

fn default_data_directory() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .map(|base| base.join("fixtester"))
}

fn lock_database(path: &Path) -> Result<(PathBuf, File)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let database = match std::fs::canonicalize(path) {
        Ok(database) => database,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)?;
            std::fs::canonicalize(path)?
        }
        Err(error) => return Err(error.into()),
    };
    if std::fs::metadata(&database)?.nlink() != 1 {
        return Err(invalid("The database must not have hard links."));
    }
    let mut lock_path = database.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)?;
    lock.try_lock()
        .map_err(|error| invalid(format!("Cannot lock the database: {error}")))?;
    Ok((database, lock))
}

#[cfg(feature = "gui")]
fn is_wsl_osrelease(osrelease: &str) -> bool {
    let lower = osrelease.to_ascii_lowercase();
    lower.contains("microsoft") || lower.contains("wsl")
}

#[cfg(feature = "gui")]
fn is_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some()
        || std::env::var_os("WSL_INTEROP").is_some()
        || Path::new("/mnt/wslg").is_dir()
        || std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|content| is_wsl_osrelease(&content))
}

#[cfg(feature = "gui")]
fn select_unix_backend(
    explicit_override: Option<&str>,
    has_x11_display: bool,
    wsl: bool,
) -> Option<UnixBackend> {
    if let Some(value) = explicit_override.map(str::trim) {
        if value.eq_ignore_ascii_case("x11") {
            return Some(UnixBackend::X11);
        }
        if value.eq_ignore_ascii_case("wayland") {
            return Some(UnixBackend::Wayland);
        }
    }
    // WSLg runs Weston with a Pixman software compositor that segfaults
    // (libpixman-1.so.0) when winit's Wayland CSD SlotPool grows via
    // wl_shm_pool::resize on maximize. Routing through WSLg's XWayland
    // avoids the compositor crash and provides native Windows decorations.
    if wsl && has_x11_display {
        return Some(UnixBackend::X11);
    }
    None
}

#[cfg(feature = "gui")]
fn configured_unix_backend() -> Option<UnixBackend> {
    let explicit = std::env::var("WINIT_UNIX_BACKEND").ok();
    let has_display = std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty());
    select_unix_backend(explicit.as_deref(), has_display, is_wsl())
}

fn run() -> Result<std::process::ExitCode> {
    use std::os::unix::fs::DirBuilderExt;

    let mut args = std::env::args_os().skip(1).peekable();
    if args
        .peek()
        .is_some_and(|a| a == "--version" || a == "-V" || a == "version")
    {
        println!("{}", fixtester_desktop::VERSION);
        return Ok(std::process::ExitCode::SUCCESS);
    }
    let cli = parse_arguments(args)?;
    if cli.show_help {
        println!("{USAGE}");
        return Ok(std::process::ExitCode::SUCCESS);
    }
    if let Some(levels) = &cli.set_log_level {
        logging::request(&cli.directory, levels)?;
        println!("The log level is now {levels}.");
        return Ok(std::process::ExitCode::SUCCESS);
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cli.directory)?;
    let (database, _lock) = lock_database(&cli.directory.join(DATABASE))?;

    // Log lines on the terminal would draw over the terminal UI.
    let to_file = cli.mode == AppMode::Tui && std::io::stderr().is_terminal();
    logging::start(&cli.log_level, &cli.directory, to_file)?;
    tracing::info!(
        target: logging::APP,
        "{} starting {:?} (PID {}), log level {}, data directory {}",
        fixtester_desktop::VERSION,
        cli.mode,
        std::process::id(),
        cli.log_level,
        cli.directory.display()
    );
    let result = match cli.mode {
        AppMode::Gui => run_gui(&database, cli.smoke),
        AppMode::Web => run_web(&database, cli),
        AppMode::Tui => run_tui(&database),
        AppMode::Load => run_headless_load(&database, &cli),
        AppMode::Suite => {
            let exit = headless::run(&database, &cli.suite);
            tracing::info!(target: logging::APP, "FIXTester stopped");
            return exit.map(|exit| (exit as u8).into());
        }
    };
    tracing::info!(target: logging::APP, "FIXTester stopped");
    result.map(|()| std::process::ExitCode::SUCCESS)
}

fn run_headless_load(database: &Path, cli: &CliArgs) -> Result<()> {
    let cfg_path = cli
        .load_config
        .as_ref()
        .ok_or_else(|| invalid("--load-config PATH is required."))?;
    let raw = std::fs::read_to_string(cfg_path)?;
    let config: fixtester_desktop::load::LoadConfig = serde_json::from_str(&raw)
        .map_err(|err| invalid(format!("Invalid load config JSON: {err}")))?;
    let engine = fixtester_desktop::engine::Engine::open(database)?;
    engine.start_load_test(config)?;
    let report = loop {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let st = engine.load_status();
        if !st.running {
            if let Some(err) = st.last_error {
                engine.shutdown();
                return Err(invalid(err));
            }
            if let Some(rep) = st.latest_report {
                break rep;
            }
            engine.shutdown();
            return Err(invalid("Load test ended without producing a report."));
        }
    };
    println!(
        "FIXTester Load Benchmark: {} [{}]",
        report.name, report.status
    );
    if let Some(secs) = report.completion_secs {
        println!(
            "  Total Time: {} (1st sent -> last reply) | Wall: {:.2}s",
            fixtester_desktop::load::fmt_secs(secs),
            report.duration_secs,
        );
    } else {
        println!("  Wall Duration: {:.2}s", report.duration_secs);
    }
    println!(
        "  Sustained: {:.0} ord/s | Peak 1s: {} ord/s | Sent: {} | Acked: {} | Full Fills: {} | Rejected: {}",
        report.sustained_orders_per_sec,
        report.peak_orders_per_sec,
        report.funnel.orders_sent,
        report.funnel.acked,
        report.funnel.full_fills,
        report.funnel.rejected,
    );
    print_latency_summary(&report);
    for w in &report.warnings {
        println!("  [WARN {:?}] {}: {}", w.severity, w.title, w.detail);
    }
    if let Some(out_path) = &cli.load_report_out {
        let ext = out_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("html");
        let (_, _, bytes) = engine.export_load_report(&report.id, ext)?;
        std::fs::write(out_path, bytes)?;
        println!("  Report written to {}", out_path.display());
    }
    engine.shutdown();
    if !report.succeeded() {
        return Err(invalid(format!("Benchmark status: {}", report.status)));
    }
    Ok(())
}

fn print_latency_summary(report: &fixtester_desktop::load::BenchmarkReport) {
    if let Some(dma) = &report.dma {
        print_dma_summary(dma);
    }
    for check in &report.sla_checks {
        println!(
            "  {} {} · {} (target {})",
            if check.passed { "PASS" } else { "FAIL" },
            check.name,
            check.actual,
            check.target
        );
    }
    let q = &report.ack_service;
    println!(
        "  End-to-end Ack latency (service):   p50={} | p95={} | p99={} | p99.9={} | max={}",
        q.display(q.p50_us, 1),
        q.display(q.p95_us, 1),
        q.display(q.p99_us, 1),
        q.display(q.p99_9_us, 1),
        q.display(q.max_us, 1),
    );
}

fn print_dma_summary(dma: &fixtester_desktop::load::DmaReport) {
    for (name, q) in dma.latencies() {
        println!(
            "  {name}: count={} p50={} p99={} max={}",
            q.count,
            q.display(q.p50_us, 1),
            q.display(q.p99_us, 1),
            q.display(q.max_us, 1)
        );
    }
    println!("  {}", dma.coverage());
    println!("  DMA correlation: {}", dma.diagnostics.summary());
}

#[cfg(feature = "gui")]
fn run_gui(database: &Path, smoke: SmokeMode) -> Result<()> {
    let rendered = Arc::new(AtomicBool::new(false));
    let smoke_config = match smoke {
        SmokeMode::None => None,
        SmokeMode::Frame => Some(ui::SmokeConfig::frame(Arc::clone(&rendered))),
        SmokeMode::Resize => Some(ui::SmokeConfig::resize(Arc::clone(&rendered))),
    };
    let mut app = ui::Workspace::open(database, smoke_config)?;
    let options = HostOptions {
        title: "FIXTester".into(),
        inner_size: [1360.0, 820.0],
        min_inner_size: [960.0, 600.0],
        backend: configured_unix_backend(),
    };
    software::run(options, ui::style, move |ui| app.draw(ui))?;
    if smoke != SmokeMode::None {
        if !rendered.load(Ordering::Relaxed) {
            return Err(invalid("The FIXTester frame was not verified."));
        }
        println!("Verified a rendered FIXTester workspace.");
    }
    Ok(())
}

#[cfg(not(feature = "gui"))]
fn run_gui(_database: &Path, _smoke: SmokeMode) -> Result<()> {
    Err(invalid(
        "This binary was built without the 'gui' feature. Run with --web or --tui.",
    ))
}

#[cfg(feature = "web")]
fn run_web(database: &Path, cli: CliArgs) -> Result<()> {
    let engine = fixtester_desktop::engine::Engine::open(database)?;
    let config = fixtester_desktop::web::WebConfig {
        listen: cli.listen,
        auth_token: cli.token,
        no_auth: cli.no_auth,
        tls_cert: cli.tls_cert,
        tls_key: cli.tls_key,
    };
    fixtester_desktop::web::run(engine, config)
}

#[cfg(not(feature = "web"))]
fn run_web(_database: &Path, _cli: CliArgs) -> Result<()> {
    Err(invalid("This binary was built without the 'web' feature."))
}

#[cfg(feature = "tui")]
fn run_tui(database: &Path) -> Result<()> {
    let engine = fixtester_desktop::engine::Engine::open(database)?;
    fixtester_desktop::tui::run(&engine)
}

#[cfg(not(feature = "tui"))]
fn run_tui(_database: &Path) -> Result<()> {
    Err(invalid("This binary was built without the 'tui' feature."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn localhost_accepts_the_default_port_or_an_explicit_port() -> Result<()> {
        for (address, port) in [("localhost", 18444), ("localhost:9876", 9876)] {
            let cli = parse_arguments(["--listen", address].map(OsString::from))?;
            assert!(cli.listen.ip().is_loopback());
            assert_eq!(cli.listen.port(), port);
        }
        Ok(())
    }

    #[test]
    fn aliases_share_the_database_lock_and_preserve_path_bytes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let name = std::ffi::OsStr::from_bytes(b"fix-\xff.sqlite3");
        let path = directory.path().join(name);
        let alias = directory.path().join("alias.sqlite3");
        let (database, lock) = lock_database(&path)?;
        let store = fixtester_desktop::store::Store::open(&database)?;
        std::os::unix::fs::symlink(&database, &alias)?;
        assert!(lock_database(&alias).is_err());
        drop(store);
        drop(lock);
        assert_eq!(lock_database(&alias)?.0, database);
        Ok(())
    }

    #[cfg(feature = "gui")]
    #[test]
    fn wsl_prefers_x11_when_display_is_available_and_respects_overrides() {
        assert_eq!(
            select_unix_backend(None, true, true),
            Some(UnixBackend::X11)
        );
        assert_eq!(select_unix_backend(None, false, true), None);
        assert_eq!(select_unix_backend(None, true, false), None);
        assert_eq!(
            select_unix_backend(Some("wayland"), true, true),
            Some(UnixBackend::Wayland)
        );
        assert_eq!(
            select_unix_backend(Some("X11"), true, false),
            Some(UnixBackend::X11)
        );
        assert!(is_wsl_osrelease("5.15.167.4-microsoft-standard-WSL2"));
        assert!(is_wsl_osrelease("6.6.36.3-WSL2"));
        assert!(!is_wsl_osrelease("7.3.6-11-omarchy"));
        assert!(!is_wsl_osrelease("4.18.0-553.el8_10.x86_64"));
    }

    #[test]
    fn cli_parses_web_tui_and_tls_modes() -> Result<()> {
        let web = parse_arguments(
            [
                "--data-dir",
                "/tmp/ft",
                "--listen",
                "0.0.0.0:9090",
                "--token",
                "abc",
            ]
            .into_iter()
            .map(OsString::from),
        )?;
        assert_eq!(web.mode, AppMode::Web);
        assert_eq!(web.listen.to_string(), "0.0.0.0:9090");
        assert_eq!(web.token.as_deref(), Some("abc"));

        let tui = parse_arguments(
            ["--data-dir", "/tmp/ft", "--tui"]
                .into_iter()
                .map(OsString::from),
        )?;
        assert_eq!(tui.mode, AppMode::Tui);
        Ok(())
    }
}
