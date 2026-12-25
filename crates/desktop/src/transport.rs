mod peer;
pub mod sync;

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver, SyncSender, sync_channel};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use fix_session::{Role, SequenceNumbers, State};

use crate::model::{
    Application, Order, SESSIONS_MAX,
    execution::{
        Report,
        automation::{Rules, Settings},
    },
    grouped::GroupedOrder,
};
use crate::store::{Reset, SavedProfile, Store};
use crate::{Result, invalid, logging};

const POLL: Duration = Duration::from_millis(25);
const MAX_AUTO_MATCH_RETRIES: usize = 3;
/// The operator decision that an interrupted reset needs.
pub const UNCONFIRMED_RESET: &str = "The last reset Logon was not confirmed. The peer may or \
     may not have reset. Check its next numbers, then reset again or keep the reserved numbers.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Starting,
    Listening,
    Link(State),
    Stopped,
}

#[derive(Debug, Clone)]
pub struct Status {
    pub phase: Phase,
    pub seq: SequenceNumbers,
    pub notice: String,
    pub completed: u64,
    pub send_error: Option<String>,
    pub revision: u64,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            phase: Phase::Starting,
            seq: SequenceNumbers::default(),
            notice: String::new(),
            completed: 0,
            send_error: None,
            revision: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StartOptions {
    pub automation: Settings,
    /// Continuously auto-match inbound and outbound sequences to the peer on Logon.
    pub auto_match: bool,
    /// Auto-match once until synchronization completes, then revert to strict checks.
    pub auto_match_once: bool,
}

#[derive(Debug)]
pub enum Send {
    Tags(Application),
    Order(Order),
    GroupedOrder(GroupedOrder),
    Execution(Report),
}

#[derive(Debug)]
struct SendRequest {
    message: Send,
    additional: String,
    /// Gets the outcome of this command alone: `None` when sent, or the error.
    ack: Option<mpsc::Sender<Option<String>>>,
}

#[derive(Debug)]
enum Command {
    App(Box<SendRequest>),
    TestRequest,
    Heartbeat,
}

#[derive(Debug)]
struct Worker {
    quick_execution: Arc<Mutex<()>>,
    stop: Arc<AtomicBool>,
    force_stop: Arc<AtomicBool>,
    status: Arc<Mutex<Status>>,
    send: SyncSender<Command>,
    thread: JoinHandle<()>,
    automated: bool,
    /// `take_finished` returned this worker once its thread ended.
    reported: bool,
}

enum Offer {
    Inactive,
    Full(Command),
    Closed,
}

/// Queues a command for an active session.
fn offer(
    stop: &AtomicBool,
    status: &Mutex<Status>,
    send: &SyncSender<Command>,
    command: Command,
) -> std::result::Result<(), Offer> {
    let status = status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if stop.load(Ordering::Relaxed) || status.phase != Phase::Link(State::Active) {
        return Err(Offer::Inactive);
    }
    // The acceptor changes phase under this lock before it drains commands.
    send.try_send(command).map_err(|error| match error {
        std::sync::mpsc::TrySendError::Full(command) => Offer::Full(command),
        std::sync::mpsc::TrySendError::Disconnected(_) => Offer::Closed,
    })
}

/// Sends application messages on one running session from another thread.
#[derive(Debug, Clone)]
pub struct Handle {
    pub(crate) quick_execution: Arc<Mutex<()>>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<Status>>,
    send: SyncSender<Command>,
}

impl Handle {
    pub fn active(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
            && self
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .phase
                == Phase::Link(State::Active)
    }

    /// Waits up to one second for the session to take the message.
    pub fn send(&self, message: Application) -> Result<()> {
        self.queue(Send::Tags(message))
    }

    /// Waits up to one second for the session to take the message.
    pub fn queue(&self, message: Send) -> Result<()> {
        self.offer_request(SendRequest {
            message,
            additional: String::new(),
            ack: None,
        })
    }

    /// Queues `message` and waits up to `wait` for the session's outcome of this command
    /// alone, so the completion of another sender's command cannot confirm it.
    pub fn send_confirmed(&self, message: Send, wait: Duration) -> Result<()> {
        let (ack, outcome) = mpsc::channel();
        self.offer_request(SendRequest {
            message,
            additional: String::new(),
            ack: Some(ack),
        })?;
        match outcome.recv_timeout(wait) {
            Ok(None) => Ok(()),
            Ok(Some(error)) => Err(invalid(error)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(invalid("The session did not confirm the send."))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(invalid("The session stopped before it sent the message."))
            }
        }
    }

    fn offer_request(&self, request: SendRequest) -> Result<()> {
        let mut command = Command::App(Box::new(request));
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            match offer(&self.stop, &self.status, &self.send, command) {
                Ok(()) => return Ok(()),
                Err(Offer::Full(back)) if std::time::Instant::now() < deadline => {
                    command = back;
                    thread::sleep(Duration::from_millis(2));
                }
                Err(Offer::Inactive) => return Err(invalid("The session is not active.")),
                Err(_) => return Err(invalid("The session did not accept the message.")),
            }
        }
    }
}

impl Worker {
    fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[derive(Debug, Default)]
pub struct Sessions {
    workers: BTreeMap<i64, Worker>,
}

impl Sessions {
    pub fn count(&self) -> usize {
        self.workers
            .values()
            .filter(|worker| !worker.thread.is_finished())
            .count()
    }

    pub fn status(&self, id: i64) -> Option<Status> {
        self.workers.get(&id).map(Worker::status)
    }

    pub fn is_running(&self, id: i64) -> bool {
        self.workers
            .get(&id)
            .is_some_and(|worker| !worker.thread.is_finished())
    }

    /// A send handle for a running session.
    pub fn handle(&self, id: i64) -> Result<Handle> {
        let worker = self
            .workers
            .get(&id)
            .filter(|worker| !worker.thread.is_finished())
            .ok_or_else(|| invalid("Start the session in Workstation first."))?;
        Ok(Handle {
            quick_execution: Arc::clone(&worker.quick_execution),
            stop: Arc::clone(&worker.stop),
            status: Arc::clone(&worker.status),
            send: worker.send.clone(),
        })
    }

    /// Whether the session started with execution automation rules.
    pub fn is_automated(&self, id: i64) -> bool {
        self.workers.get(&id).is_some_and(|worker| worker.automated)
    }

    pub fn is_stopping(&self, id: i64) -> bool {
        self.workers.get(&id).is_some_and(|worker| {
            worker.stop.load(Ordering::Relaxed) && !worker.thread.is_finished()
        })
    }

    /// Lightweight in-memory fingerprint of all worker states (no SQLite I/O).
    pub fn status_fingerprint(&self) -> u64 {
        let mut fp = 0u64;
        for (&id, worker) in &self.workers {
            let st = worker.status();
            let phase_bits = match st.phase {
                Phase::Stopped => 0u64,
                Phase::Starting => 1,
                Phase::Listening => 2,
                Phase::Link(State::AwaitingLogon | State::LogonSent) => 3,
                Phase::Link(State::Active) => 4,
                Phase::Link(State::LogoutSent | State::Disconnecting) => 5,
                Phase::Link(State::Disconnected) => 6,
            };
            fp = fp
                .wrapping_mul(31)
                .wrapping_add(id.cast_unsigned())
                .wrapping_add(st.revision)
                .wrapping_add(st.completed)
                .wrapping_add(phase_bits)
                .wrapping_add(st.notice.len() as u64)
                .wrapping_add(u64::from(st.send_error.is_some()))
                .wrapping_add(u64::from(worker.thread.is_finished()));
        }
        fp
    }

    /// Returns, once for each run, the profile IDs whose worker thread has exited since the
    /// last call.
    pub fn take_finished(&mut self) -> Vec<i64> {
        self.workers
            .iter_mut()
            .filter(|(_, worker)| !worker.reported && worker.thread.is_finished())
            .map(|(&id, worker)| {
                worker.reported = true;
                id
            })
            .collect()
    }

    pub fn start(&mut self, store: &Store, saved: SavedProfile) -> Result<()> {
        self.start_with_options(store, saved, &StartOptions::default())
    }

    pub fn start_with_automation(
        &mut self,
        store: &Store,
        saved: SavedProfile,
        settings: &Settings,
    ) -> Result<()> {
        self.start_with_options(
            store,
            saved,
            &StartOptions {
                automation: settings.clone(),
                ..StartOptions::default()
            },
        )
    }

    pub fn start_with_options(
        &mut self,
        store: &Store,
        saved: SavedProfile,
        options: &StartOptions,
    ) -> Result<()> {
        store.lab.available(saved.id)?;
        self.require_stopped(saved.id)?;
        let rules = if saved.profile.role == Role::Acceptor {
            options.automation.compile()?
        } else {
            None
        };
        if self.count() == SESSIONS_MAX {
            return Err(invalid(
                "Eight sessions are already running. Stop one to start another.",
            ));
        }
        let automated = rules.is_some();
        let matching = options.auto_match || options.auto_match_once;
        let checkpoint = store.checkpoint(saved.id)?;
        if checkpoint.reset == Reset::Unconfirmed {
            if matching {
                store.clear_reset_state(saved.id)?;
            } else {
                return Err(invalid(UNCONFIRMED_RESET));
            }
        }
        // Listen before `start` returns, so a peer started next never finds the port closed.
        let listener = if saved.profile.role == Role::Acceptor {
            Some(bind(saved.profile.address)?)
        } else {
            None
        };
        let open = store.connector();
        let id = saved.id;
        let stop = Arc::new(AtomicBool::new(false));
        let force_stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(Status {
            seq: checkpoint.seq,
            ..Status::default()
        }));
        let (send, commands) = sync_channel(1);
        let control = Control {
            stop: Arc::clone(&stop),
            force_stop: Arc::clone(&force_stop),
            status: Arc::clone(&status),
            commands,
            rules,
            auto_match: AtomicBool::new(matching),
            auto_match_once: options.auto_match_once && !options.auto_match,
        };
        let thread = thread::Builder::new()
            .name(format!("fix-session-{id}"))
            .spawn(move || run_worker(open, &saved, &control, listener.as_ref()))?;
        self.workers.insert(
            id,
            Worker {
                quick_execution: Arc::default(),
                stop,
                force_stop,
                status,
                send,
                thread,
                automated,
                reported: false,
            },
        );
        Ok(())
    }

    pub fn stop(&self, id: i64) {
        if let Some(worker) = self.workers.get(&id) {
            worker.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Drops the TCP connection immediately without waiting for a Logout handshake.
    pub fn force_stop(&self, id: i64) {
        if let Some(worker) = self.workers.get(&id) {
            worker.force_stop.store(true, Ordering::Relaxed);
            worker.stop.store(true, Ordering::Relaxed);
            tracing::info!(target: logging::SESSION, "Session {id}: the operator dropped the connection");
        }
    }

    pub fn delete_profile(&mut self, store: &Store, id: i64) -> Result<()> {
        self.require_stopped(id)?;
        store.delete_profile(id)?;
        tracing::info!(target: logging::SESSION, "Session {id} deleted with its history");
        self.workers.remove(&id);
        Ok(())
    }

    pub fn reset(&mut self, store: &Store, id: i64) -> Result<()> {
        self.require_stopped(id)?;
        store.arm_reset(id)?;
        tracing::info!(target: logging::SESSION, "Session {id}: the next Logon resets both sequence numbers to 1");
        self.workers.remove(&id);
        Ok(())
    }

    /// Resets outbound and inbound sequences to 0 (next MsgSeqNum = 1) locally
    /// without requiring `ResetSeqNumFlag=Y`.
    pub fn reset_local(&mut self, store: &Store, id: i64) -> Result<SequenceNumbers> {
        self.set_sequences(store, id, 0, 0)
    }

    /// Sets custom outbound and inbound sequence numbers locally (`0` maps to next `1`).
    pub fn set_sequences(
        &mut self,
        store: &Store,
        id: i64,
        outbound: u64,
        inbound: u64,
    ) -> Result<SequenceNumbers> {
        self.require_stopped(id)?;
        let seq = store.set_sequences(id, outbound, inbound)?;
        tracing::info!(target: logging::SESSION, "Session {id}: the operator set the next sequence numbers to TX {} and RX {}", seq.next_sender, seq.next_target);
        self.workers.remove(&id);
        Ok(seq)
    }

    /// Removes stored timeline messages for a profile without resetting sequence numbers.
    pub fn clear_history(&self, store: &Store, id: i64) -> Result<usize> {
        let removed = store.clear_history(id)?;
        tracing::info!(target: logging::SESSION, "Session {id}: history cleared ({removed} messages)");
        Ok(removed)
    }

    /// The operator checked that the peer applied an unconfirmed reset.
    pub fn keep_reset_numbers(&mut self, store: &Store, id: i64) -> Result<()> {
        self.require_stopped(id)?;
        store.keep_reset_numbers(id)?;
        tracing::info!(target: logging::SESSION, "Session {id}: the operator confirmed the sequence reset");
        self.workers.remove(&id);
        Ok(())
    }

    pub fn send(&self, id: i64, message: Send) -> Result<()> {
        self.send_with_additional_tags(id, message, "")
    }

    pub fn send_with_additional_tags(
        &self,
        id: i64,
        message: Send,
        additional: &str,
    ) -> Result<()> {
        if !additional.is_empty() && matches!(message, Send::Tags(_)) {
            return Err(invalid("Enter raw tags in the tag editor."));
        }
        self.dispatch(
            id,
            Command::App(Box::new(SendRequest {
                message,
                additional: additional.to_owned(),
                ack: None,
            })),
        )
    }

    /// Sends a manual TestRequest (35=1) on an active session.
    pub fn send_test_request(&self, id: i64) -> Result<()> {
        self.dispatch(id, Command::TestRequest)
    }

    /// Sends an unsolicited Heartbeat (35=0) on an active session.
    pub fn send_heartbeat(&self, id: i64) -> Result<()> {
        self.dispatch(id, Command::Heartbeat)
    }

    fn dispatch(&self, id: i64, command: Command) -> Result<()> {
        let worker = self
            .workers
            .get(&id)
            .ok_or_else(|| invalid("Start the selected session."))?;
        offer(&worker.stop, &worker.status, &worker.send, command).map_err(|error| match error {
            Offer::Inactive => invalid("The selected session is not active."),
            Offer::Full(_) | Offer::Closed => invalid("The session cannot accept another command."),
        })
    }

    pub fn require_stopped(&self, id: i64) -> Result<()> {
        if self.is_running(id) {
            return Err(invalid("Stop the selected session first."));
        }
        Ok(())
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        for worker in self.workers.values() {
            worker.stop.store(true, Ordering::Relaxed);
        }
        for worker in std::mem::take(&mut self.workers).into_values() {
            let _ = worker.thread.join();
        }
    }
}

struct Control {
    stop: Arc<AtomicBool>,
    force_stop: Arc<AtomicBool>,
    status: Arc<Mutex<Status>>,
    commands: Receiver<Command>,
    rules: Option<Rules>,
    auto_match: AtomicBool,
    auto_match_once: bool,
}

impl Control {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn force_stopping(&self) -> bool {
        self.force_stop.load(Ordering::Relaxed)
    }

    fn auto_matching(&self) -> bool {
        self.auto_match.load(Ordering::Relaxed)
    }

    fn finish_one_shot_match(&self) {
        if self.auto_match_once {
            self.auto_match.store(false, Ordering::Relaxed);
        }
    }

    fn update(&self, change: impl FnOnce(&mut Status)) {
        change(
            &mut self
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }
}

fn run_worker(
    open: impl FnOnce() -> Result<Store>,
    saved: &SavedProfile,
    control: &Control,
    listener: Option<&TcpListener>,
) {
    let id = saved.id;
    tracing::info!(target: logging::SESSION, "Session {id} starting ({:?})", saved.profile.role);
    let result = open().and_then(|mut store| match listener {
        Some(listener) => listen(listener, &mut store, saved, control),
        None => run_initiator(&mut store, saved, control),
    });
    control.update(|status| {
        status.phase = Phase::Stopped;
        if let Err(error) = result {
            tracing::error!(target: logging::SESSION, "Session {id} failed: {error}");
            status.notice = error.to_string();
        } else {
            tracing::info!(target: logging::SESSION, "Session {id} stopped");
        }
    });
}

fn run_initiator(store: &mut Store, saved: &SavedProfile, control: &Control) -> Result<()> {
    let mut retries = 0;
    let mut prior_matched_outbound = None;
    loop {
        let stream = TcpStream::connect_timeout(&saved.profile.address, Duration::from_secs(3))?;
        if control.stopping() {
            return Ok(());
        }
        tracing::info!(target: logging::SESSION, "Session {} connected to {}", saved.id, saved.profile.address);
        match peer::connect(stream, store, saved, control, prior_matched_outbound)? {
            peer::ConnectOutcome::Done => return Ok(()),
            peer::ConnectOutcome::RetryWithSender(expected) => {
                retries += 1;
                if retries > MAX_AUTO_MATCH_RETRIES || control.stopping() {
                    return Err(invalid(format!(
                        "Auto-match could not synchronize outbound sequence (peer expects {expected})."
                    )));
                }
                prior_matched_outbound = Some(expected);
                tracing::warn!(target: logging::SESSION, "Session {}: the peer expects sequence number {expected}; connecting again with it", saved.id);
                control.update(|status| {
                    status.notice =
                        format!("Auto-matching outbound seq to {expected}; reconnecting…");
                });
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn bind(address: SocketAddr) -> Result<TcpListener> {
    let listener = TcpListener::bind(address)
        .map_err(|error| invalid(format!("Cannot listen on {address}: {error}.")))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn listen(
    listener: &TcpListener,
    store: &mut Store,
    saved: &SavedProfile,
    control: &Control,
) -> Result<()> {
    let mut prior_matched_outbound = None;
    while !control.stopping() {
        control.update(|status| status.phase = Phase::Listening);
        match listener.accept() {
            Ok((stream, from)) => {
                tracing::info!(target: logging::SESSION, "Session {} accepted a connection from {from}", saved.id);
                let result = peer::connect(stream, store, saved, control, prior_matched_outbound);
                if matches!(result, Err(crate::Error::Database(_))) {
                    return result.map(|_| ());
                }
                prior_matched_outbound = match &result {
                    Ok(peer::ConnectOutcome::RetryWithSender(expected)) => Some(*expected),
                    _ => None,
                };
                control.update(|status| {
                    status.phase = Phase::Listening;
                    match &result {
                        Err(error) => {
                            tracing::warn!(target: logging::SESSION, "Session {} lost its connection and listens again: {error}", saved.id);
                            status.notice = error.to_string();
                        }
                        Ok(peer::ConnectOutcome::RetryWithSender(expected)) => {
                            tracing::warn!(target: logging::SESSION, "Session {}: the peer expects sequence number {expected}; waiting for it to connect again", saved.id);
                            status.notice = format!(
                                "Auto-matched outbound seq to {expected}; waiting for peer reconnect."
                            );
                        }
                        Ok(peer::ConnectOutcome::Done) => {}
                    }
                });
                drain_pending_commands(control);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn drain_pending_commands(control: &Control) {
    while control.commands.try_recv().is_ok() {
        control.update(|status| {
            status.completed += 1;
            status.notice = "Connection closed before the send command ran.".into();
            status.send_error = Some(status.notice.clone());
        });
    }
}
