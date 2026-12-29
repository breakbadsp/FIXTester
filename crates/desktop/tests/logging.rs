#![allow(clippy::unwrap_used)]
#![cfg(all(feature = "web", feature = "tui"))]
//! The log of a running FIXTester: what each level shows, how a level changes, and what the log
//! must never show.

use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use fix_dict::Version;
use fix_session::Role;
use fixtester_desktop::model::Profile;
use fixtester_desktop::store::Store;

#[allow(dead_code)]
#[path = "support/wire.rs"]
mod wire;
use wire::Wire;

const TOKEN: &str = "web-token-7f3a";

fn wait(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "Timed out: {what}"
        );
        thread::sleep(Duration::from_millis(15));
    }
}

fn fixtester(directory: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fixtester"));
    command.arg("--data-dir").arg(directory);
    command
}

fn set_level(directory: &Path, levels: &str) -> Output {
    fixtester(directory)
        .args(["--set-log-level", levels])
        .output()
        .unwrap()
}

fn change_level(directory: &Path, levels: &str) {
    let output = set_level(directory, levels);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("The log level is now {levels}.\n")
    );
}

/// A FIXTester web server with one acceptor session. Its stderr goes to a file.
struct App {
    directory: tempfile::TempDir,
    process: Child,
    /// FIXTester prints more lines after the address, and a closed pipe would stop it.
    _stdout: ChildStdout,
    address: String,
    profile: Profile,
}

impl App {
    fn start(arguments: &[&str]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let profile = Profile {
            name: "Log".into(),
            version: Version::Fix44,
            dictionary: None,
            sender: "TESTER".into(),
            target: "PEER".into(),
            role: Role::Acceptor,
            address: free.local_addr().unwrap(),
            heartbeat: 30,
        };
        drop(free);
        let id = Store::open(&directory.path().join("fixtester.sqlite3"))
            .unwrap()
            .save_profile(None, &profile)
            .unwrap();
        assert_eq!(id, 1);
        let mut process = fixtester(directory.path())
            .args(["--web", "--listen", "127.0.0.1:0", "--token", TOKEN])
            .args(arguments)
            .stdout(Stdio::piped())
            .stderr(File::create(directory.path().join("stderr")).unwrap())
            .spawn()
            .unwrap();
        let mut banner = String::new();
        let mut stdout = process.stdout.take().unwrap();
        while !banner.contains('\n') {
            let mut byte = [0];
            stdout.read_exact(&mut byte).unwrap();
            banner.push(char::from(byte[0]));
        }
        let address = banner.trim().rsplit("//").next().unwrap().to_owned();
        Self {
            directory,
            process,
            _stdout: stdout,
            address,
            profile,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.directory.path().join("stderr")).unwrap()
    }

    fn wait_for_log(&self, text: &str) {
        wait(&format!("{text:?} in:\n{}", self.log()), || {
            self.log().contains(text)
        });
    }

    fn post(&self, path: &str, body: &str) -> String {
        self.request("POST", path, body)
    }

    fn request(&self, method: &str, path: &str, body: &str) -> String {
        let mut stream = TcpStream::connect(&self.address).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {TOKEN}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    /// Starts the session and connects a peer to it.
    fn peer(&self) -> Wire {
        let response = self.post("/api/sessions/1/start", "{}");
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        Wire::new(
            TcpStream::connect(self.profile.address).unwrap(),
            &self.profile,
        )
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// The reply shows that FIXTester handled each earlier message.
fn test_request(wire: &mut Wire, seq: u64, reply_seq: u64) {
    wire.send(b"1", seq, &[(112, b"SYNC")]);
    wire.receive(b"0", reply_seq);
}

#[test]
fn the_level_changes_while_a_session_stays_connected() {
    let app = App::start(&[]);
    let directory = app.directory.path();
    let mut wire = app.peer();
    wire.logon(1, false);
    wire.receive(b"A", 1);
    app.wait_for_log("INFO fixtester::session: Session 1 logged on");

    // `info` is the default: no line for each message.
    test_request(&mut wire, 2, 2);
    assert!(!app.log().contains("TRACE"), "{}", app.log());
    assert!(!app.log().contains("DEBUG"), "{}", app.log());

    change_level(directory, "info,session=trace");
    test_request(&mut wire, 3, 3);
    app.wait_for_log("TRACE fixtester::session: Session 1 RX 35=1 34=3");
    app.wait_for_log("TRACE fixtester::session: Session 1 TX 35=0 34=3");
    // Another area keeps its level.
    assert!(!app.log().contains("fixtester::storage"), "{}", app.log());

    // A reject is a `warn`, so `error` hides it and `warn` shows it.
    change_level(directory, "error");
    wire.send(b"3", 4, &[(45, b"2"), (373, b"5")]);
    test_request(&mut wire, 5, 4);
    assert!(!app.log().contains("rejected message"), "{}", app.log());
    change_level(directory, "warn");
    wire.send(b"3", 6, &[(45, b"3"), (373, b"5")]);
    test_request(&mut wire, 7, 5);
    app.wait_for_log(
        "WARN fixtester::session: Session 1: the peer rejected message 3 (reason 5, tag 0)",
    );
    assert!(!app.log().contains("34=7"), "{}", app.log());

    // A wrong level names the problem and changes nothing.
    let refused = set_level(directory, "debgu");
    assert!(!refused.status.success());
    let problem = String::from_utf8(refused.stderr).unwrap();
    assert!(problem.contains("Unknown log level \"debgu\""), "{problem}");
    wire.send(b"3", 8, &[(45, b"4"), (373, b"5")]);
    app.wait_for_log("the peer rejected message 4");
    assert!(!directory.join("log-level").exists());
}

#[test]
fn a_live_area_change_preserves_other_overrides_and_the_base() {
    let app = App::start(&["--log-level", "error,web=warn,session=off"]);
    change_level(app.directory.path(), "session=trace");
    let mut wire = app.peer();
    wire.logon(1, false);
    wire.receive(b"A", 1);
    app.wait_for_log("TRACE fixtester::session: Session 1 RX 35=A");
    app.post("/api/auth/login", r#"{"token":"wrong-token"}"#);
    let log = app.log();
    assert!(!log.contains("fixtester::app"), "{log}");
    assert!(log.contains("WARN fixtester::web: Login refused"), "{log}");
}

#[test]
fn a_sequence_gap_a_resend_and_a_logout_each_log_one_line() {
    let app = App::start(&[]);
    let mut wire = app.peer();
    wire.logon(1, false);
    wire.receive(b"A", 1);
    wire.send(b"0", 5, &[]);
    wire.receive(b"2", 2);
    wire.send(b"4", 2, &[(123, b"Y"), (36, b"6")]);
    wire.send(b"2", 6, &[(7, b"1"), (16, b"0")]);
    wire.receive(b"4", 1);
    wire.send(b"5", 7, &[]);
    wire.receive(b"5", 3);
    app.wait_for_log("logged out");
    let log = app.log();
    for line in [
        "WARN fixtester::session: Session 1 sequence gap: expected 2, received 5;",
        "INFO fixtester::session: Session 1 sequence gap closed",
        "WARN fixtester::session: Session 1: the peer asked for a resend of 1 to 0\n",
        "INFO fixtester::session: Session 1 logged out",
    ] {
        assert_eq!(log.matches(line).count(), 1, "{line:?} in:\n{log}");
    }
}

#[test]
fn the_log_never_shows_a_credential_at_any_level() {
    let app = App::start(&["--log-level", "trace"]);
    let mut wire = app.peer();
    wire.send(
        b"A",
        1,
        &[
            (98, b"0"),
            (108, b"30"),
            (95, b"12"),
            (96, b"rawdata-9c1e"),
            (553, b"user-51aa"),
            (554, b"password-e07b"),
            (925, b"newpassword-22d9"),
        ],
    );
    wire.receive(b"A", 1);
    // The peer repeats the password in a Text and in the MsgType.
    let echo = b"password-e07b is wrong";
    wire.send(b"3", 2, &[(45, b"1"), (373, b"5"), (58, echo)]);
    wire.send(b"j", 3, &[(45, b"1"), (380, b"3"), (58, echo)]);
    wire.send(b"8", 4, &[(37, b"1"), (39, b"8"), (103, b"0"), (58, echo)]);
    wire.send(b"password-e07b", 5, &[(554, b"password-e07b")]);
    app.wait_for_log("34=5");
    // FIXTester sends one too.
    let raw = r#"{"raw":"35=D|11=A1|55=X|54=1|38=1|40=1|554=password-e07b|","delimiter":"|"}"#;
    let sent = app.post("/api/sessions/1/raw/send", raw);
    assert!(sent.starts_with("HTTP/1.1 200"), "{sent}");
    app.wait_for_log("TX 35=D");
    // A damaged Logon takes the paths for bad input.
    let mut damaged = wire.message(b"A", 6, &[(554, b"password-e07b")]);
    let checksum = damaged.len() - 2;
    damaged[checksum] = if damaged[checksum] == b'0' {
        b'1'
    } else {
        b'0'
    };
    wire.stream.write_all(&damaged).unwrap();
    app.wait_for_log("Invalid checksum");
    wire.stream
        .write_all(b"8=FIX.4.4\x01554=password-e07b\x01")
        .unwrap();
    app.wait_for_log("Session 1 lost its connection");
    // The parser of an imported recording quotes the value that it refuses.
    let import = r#"{"version":"8=FIX.4.4|35=A|554=password-e07b|"}"#;
    app.post("/api/tests/import/FIX.4.4", import);
    app.wait_for_log("ERROR fixtester::conformance: ");
    let mut status = String::new();
    wait("import result", || {
        status = app.request("GET", "/api/tests", "");
        status.contains("Test error")
    });
    assert!(status.contains("password-e07b"), "{status}");
    // The web token, right in each request above and wrong here.
    app.post("/api/auth/login", r#"{"token":"wrong-token-b4"}"#);
    app.wait_for_log("Login refused");

    let log = app.log();
    for line in [
        "RX 35=A 34=1",
        "the peer rejected message 1 (reason 5, tag 0)",
        "the peer rejected business message 1 (reason 3)",
        "order rejected (message 4, reason 0)",
        "RX 35=? 34=5",
    ] {
        assert!(log.contains(line), "no {line:?} in:\n{log}");
    }
    for secret in [
        "rawdata-9c1e",
        "user-51aa",
        "password-e07b",
        "newpassword-22d9",
        TOKEN,
        "wrong-token-b4",
    ] {
        assert!(!log.contains(secret), "{secret} in:\n{log}");
    }
}

#[test]
fn the_start_up_level_controls_the_first_lines_and_a_wrong_level_stops_the_start() {
    let directory = tempfile::tempdir().unwrap();
    let run = |levels: &[&str]| {
        let output = fixtester(directory.path())
            .args(levels)
            .args(["--load-config", "/nonexistent.json"])
            .output()
            .unwrap();
        String::from_utf8(output.stderr).unwrap()
    };
    assert!(run(&[]).contains("INFO fixtester::app: "));
    assert!(!run(&["--log-level", "warn"]).contains("fixtester::app"));
    assert!(run(&["--log-level", "warn,app=info"]).contains("INFO fixtester::app: "));
    let refused = run(&["--log-level", "verbose"]);
    assert!(refused.starts_with("FIXTester: Unknown log level \"verbose\". Use error, warn, info"));
    assert!(!refused.contains("starting"), "{refused}");
}

#[test]
fn two_level_changes_at_the_same_time_both_apply() {
    let app = App::start(&[]);
    let directory = app.directory.path();
    for _ in 0..4 {
        thread::scope(|scope| {
            scope.spawn(|| change_level(directory, "debug"));
            scope.spawn(|| change_level(directory, "trace"));
        });
    }
    let log = app.log();
    assert_eq!(
        log.matches("Log level changes to debug").count(),
        4,
        "{log}"
    );
    assert_eq!(
        log.matches("Log level changes to trace").count(),
        4,
        "{log}"
    );
}

#[test]
fn a_paused_terminal_delays_a_level_change_and_the_next_one_works() {
    let (mut keyboard, terminal) = open_terminal();
    let directory = tempfile::tempdir().unwrap();
    let mut process = fixtester(directory.path())
        .args(["--web", "--listen", "127.0.0.1:0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(terminal)
        .spawn()
        .unwrap();
    let mut screen = String::new();
    let mut read_until = |keyboard: &mut File, text: &str| {
        while !screen.contains(text) {
            let mut bytes = [0; 256];
            let count = keyboard.read(&mut bytes).unwrap();
            screen.push_str(&String::from_utf8_lossy(&bytes[..count]));
        }
    };
    read_until(&mut keyboard, "starting Web");

    // Ctrl-S pauses the terminal, so the process waits in its write of the next line.
    keyboard.write_all(b"\x13").unwrap();
    let late = set_level(directory.path(), "debug");
    assert!(!late.status.success());
    let problem = String::from_utf8(late.stderr).unwrap();
    assert!(problem.contains("cannot write its log now"), "{problem}");
    keyboard.write_all(b"\x11").unwrap();
    read_until(&mut keyboard, "Log level changes to debug");
    change_level(directory.path(), "trace");
    read_until(&mut keyboard, "Log level changes to trace");
    process.kill().unwrap();
    process.wait().unwrap();
}

#[test]
fn discarding_a_pending_request_during_restart_is_not_success() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    File::create(dir.join("fixtester.sqlite3")).unwrap();
    let lock = File::create(dir.join("fixtester.sqlite3.lock")).unwrap();
    lock.lock().unwrap();
    let mut command = fixtester(dir)
        .args(["--set-log-level", "debug"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let request = dir.join("log-level");
    wait("pending request", || request.exists());
    drop(lock);
    // A fresh process discards the previous process's pending request on startup.
    fixtester(dir)
        .args(["--load-config", "/nonexistent.json"])
        .output()
        .unwrap();
    assert!(!request.exists());
    assert!(!command.wait().unwrap().success());
}

#[test]
fn a_level_change_cannot_stand_in_for_a_suite_run() {
    let app = App::start(&[]);
    let output = fixtester(app.directory.path())
        .args(["--set-log-level", "trace", "--suite-config", "suite.json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(!app.log().contains("changes to trace"));
}

#[test]
fn a_stopped_process_leaves_the_level_unchanged() {
    let app = App::start(&[]);
    let signal = |name: &str| {
        let status = Command::new("kill")
            .args([name, &app.process.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    };
    signal("-STOP");
    let output = set_level(app.directory.path(), "debug");
    signal("-CONT");
    assert!(!output.status.success());
    let problem = String::from_utf8(output.stderr).unwrap();
    assert!(problem.contains("its log level is unchanged"), "{problem}");
    change_level(app.directory.path(), "trace");
    assert!(!app.log().contains("changes to debug"), "{}", app.log());
}

#[test]
fn a_failed_conformance_test_logs_one_error_line() {
    let app = App::start(&[]);
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = target.local_addr().unwrap();
    app.post(
        "/api/profiles",
        &format!(
            r#"{{"id":null,"name":"Target","version":"FIX.4.4","sender":"A","target":"B","role":"Initiator","address":"{address}","heartbeat":30}}"#
        ),
    );
    let test = "profile=2&scenario=test_request&reply_ms=500";
    let preview = app.request("GET", &format!("/api/tests/preview?{test}"), "");
    let (_, preview) = preview.split_once("\r\n\r\n").unwrap();
    let preview: serde_json::Value = serde_json::from_str(preview).unwrap();
    assert!(preview["target"].is_string(), "{preview}");
    let run = serde_json::json!({
        "op": "run", "profile": 2, "scenario": "test_request", "reply_ms": 500,
        "target": preview["target"],
    });
    let started = app.post("/api/tests", &run.to_string());
    assert!(started.starts_with("HTTP/1.1 200"), "{started}");
    // A close with the Logon unread resets the connection.
    let (stream, _) = target.accept().unwrap();
    stream.peek(&mut [0]).unwrap();
    drop(stream);
    app.wait_for_log("ERROR fixtester::conformance: Failed: Network or file error: ");
    let mut status = String::new();
    wait("test result", || {
        status = app.request("GET", "/api/tests", "");
        status.contains(r#""busy":false"#)
    });
    assert!(status.contains("Test error"), "{status}");
    let log = app.log();
    assert_eq!(
        log.matches("ERROR fixtester::conformance:").count(),
        1,
        "{log}"
    );
    assert!(!log.contains("Finished"), "{log}");
    // The page still gets the messages up to the failure.
    let results = app.request("GET", "/api/tests/results", "");
    assert!(results.contains("35=A"), "{results}");
}

#[test]
fn a_damaged_database_is_an_error_line() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("fixtester.sqlite3"), [b'x'; 8192]).unwrap();
    let output = fixtester(directory.path())
        .args(["--web", "--listen", "127.0.0.1:0"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(
        log.contains("ERROR fixtester::storage: Database error: file is not a database"),
        "{log}"
    );
}

#[test]
fn a_level_change_with_no_running_fixtester_says_so() {
    let directory = tempfile::tempdir().unwrap();
    let check = || {
        let output = set_level(directory.path(), "debug");
        assert!(!output.status.success());
        let problem = String::from_utf8(output.stderr).unwrap();
        assert!(problem.contains("No running FIXTester uses"), "{problem}");
        assert!(!directory.path().join("log-level").exists());
    };
    check();
    // A stopped FIXTester leaves its database and its lock file.
    fixtester(directory.path())
        .args(["--load-config", "/nonexistent.json"])
        .output()
        .unwrap();
    assert!(directory.path().join("fixtester.sqlite3.lock").exists());
    check();
}

/// The keyboard and screen side of a terminal, and the side for a process.
fn open_terminal() -> (File, File) {
    let master = rustix::pty::openpt(rustix::pty::OpenptFlags::RDWR).unwrap();
    rustix::pty::grantpt(&master).unwrap();
    rustix::pty::unlockpt(&master).unwrap();
    let size = rustix::termios::Winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    rustix::termios::tcsetwinsize(&master, size).unwrap();
    let name = rustix::pty::ptsname(&master, Vec::new()).unwrap();
    let terminal = File::options()
        .read(true)
        .write(true)
        .open(name.to_str().unwrap())
        .unwrap();
    (File::from(master), terminal)
}

#[test]
fn the_terminal_ui_logs_to_a_private_file_and_not_on_its_terminal() {
    check_tui_log(false);
    check_tui_log(true);
}

fn check_tui_log(redirect: bool) {
    let (mut keyboard, terminal) = open_terminal();
    let mut screen = keyboard.try_clone().unwrap();
    // The read fails with EIO when no process has the terminal open.
    let reader = thread::spawn(move || {
        let mut shown = Vec::new();
        let _ = screen.read_to_end(&mut shown);
        String::from_utf8_lossy(&shown).into_owned()
    });

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("fixtester.log");
    let stderr = directory.path().join("stderr");
    let destination = if redirect {
        File::create(&stderr).unwrap()
    } else {
        terminal.try_clone().unwrap()
    };
    let mut process = fixtester(directory.path())
        .arg("--tui")
        .stdin(terminal.try_clone().unwrap())
        .stdout(terminal)
        .stderr(destination)
        .spawn()
        .unwrap();
    let log = || std::fs::read_to_string(&path).unwrap_or_default();
    wait("start line", || log().contains("starting Tui"));
    wait("database", || {
        directory.path().join("fixtester.sqlite3-wal").exists()
    });
    change_level(directory.path(), "debug");
    assert!(log().contains("Log level changes to debug"), "{}", log());
    keyboard.write_all(b"q").unwrap();
    wait("exit", || process.try_wait().unwrap().is_some());

    assert!(log().contains("FIXTester stopped"), "{}", log());
    // A new database is not an update.
    assert!(!log().contains("Database updated"), "{}", log());
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    if redirect {
        let errors = std::fs::read_to_string(stderr).unwrap();
        assert!(!errors.contains("fixtester::"), "{errors}");
    }
    let shown = reader.join().unwrap();
    assert_ne!(shown, "");
    assert!(!shown.contains("fixtester::app"), "{shown}");
}
