//! High-speed non-blocking `mio` FIX wire transport with batch coalescing and cached timestamps.

use std::io::{ErrorKind, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use fix_codec::{Body, Decoder, Fields, UtcMillis, frame, write_utc_timestamp};
use fix_dict::Version;
use fix_session::{Config, Disposition, Event, Session, SessionTime, State};
use mio::net::TcpStream;
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::dialect::Dialect;
use crate::model::{MESSAGE_MAX, Profile, now};
use crate::store::SEQ_MAX;
use crate::transport::sync::{TAG_NEXT_EXPECTED_MSG_SEQ_NUM, parse_expected_seq};
use crate::{Result, invalid};

use super::config::BatchingConfig;

const READ_CHUNK: usize = 65_536;
const TX_BUF_MAX: usize = 64 * 1024 * 1024;

/// Fast xorshift64 PRNG (zero-allocation, deterministic when seeded).
#[derive(Debug, Clone)]
pub struct FastRng(u64);

impl FastRng {
    pub fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    #[inline]
    pub fn range_u64(&mut self, min: u64, max: u64) -> u64 {
        if max <= min {
            return min;
        }
        let span = u128::from(max - min) + 1;
        let offset = u64::try_from(u128::from(self.next_u64()) % span).unwrap_or(0);
        min.saturating_add(offset)
    }

    #[inline]
    pub fn pct_hit(&mut self, pct: u8) -> bool {
        if pct == 0 {
            return false;
        }
        if pct >= 100 {
            return true;
        }
        (self.next_u64() % 100) < u64::from(pct)
    }
}

/// Millisecond-cached UTC FIX timestamp formatter (`YYYYMMDD-HH:MM:SS.mmm`).
#[derive(Debug)]
pub struct CachedTimestamp {
    last_ms: u64,
    buf: [u8; 21],
}

impl Default for CachedTimestamp {
    fn default() -> Self {
        Self {
            last_ms: u64::MAX,
            buf: [b'0'; 21],
        }
    }
}

impl CachedTimestamp {
    #[inline]
    pub fn format(&mut self, utc: UtcMillis) -> &[u8] {
        if utc.0 != self.last_ms {
            self.last_ms = utc.0;
            let _ = write_utc_timestamp(utc, &mut self.buf);
        }
        &self.buf
    }
}

/// Non-blocking FIX session link with coalesced TX batch buffer and zero-copy RX frame loop.
#[derive(Debug)]
pub struct FastLink {
    pub stream: TcpStream,
    pub session: Session,
    pub version: Version,
    pub epoch: Instant,
    pub tx_buf: Vec<u8>,
    pub tx_offset: usize,
    pub pending_frames: usize,
    pub batch_since: Option<Instant>,
    pub batching: BatchingConfig,
    pub ts_cache: CachedTimestamp,
    pub tx_msgs: u64,
    pub rx_msgs: u64,
    pub backpressure_events: u64,
    pub max_write_stall_us: u64,
    pub seq_gaps: u64,
    pub auto_match: bool,
    pub retry_next_sender: Option<u64>,
    sender: String,
    target: String,
    last_io: Instant,
    tx_blocked: bool,
    stall_started: Option<Instant>,
}

impl FastLink {
    pub fn new(
        stream: TcpStream,
        profile: &Profile,
        seq: fix_session::SequenceNumbers,
        batching: BatchingConfig,
    ) -> Result<Self> {
        Self::new_with_auto_match(stream, profile, seq, batching, false)
    }

    pub fn new_with_auto_match(
        stream: TcpStream,
        profile: &Profile,
        seq: fix_session::SequenceNumbers,
        batching: BatchingConfig,
        auto_match: bool,
    ) -> Result<Self> {
        let _ = stream.set_nodelay(batching.tcp_nodelay);
        // Only the dedicated benchmark workers need precise wakeups.
        #[cfg(target_os = "linux")]
        let _ = rustix::thread::set_current_timer_slack(std::num::NonZeroU64::new(1));

        let mut cfg = Config::new(
            profile.role,
            profile.version.begin_string().as_bytes(),
            profile.sender.as_bytes(),
            profile.target.as_bytes(),
        );
        cfg.heartbeat_interval_ms = u64::from(profile.heartbeat) * 1000;
        cfg.logout_timeout_ms = 1_500;
        cfg.message_len_max = MESSAGE_MAX;
        cfg.output_len_max = 64 * MESSAGE_MAX;

        let epoch = Instant::now();
        let session = Session::new(cfg, seq);
        let mut link = Self {
            stream,
            session,
            version: profile.version,
            epoch,
            tx_buf: Vec::with_capacity(READ_CHUNK * 4),
            tx_offset: 0,
            pending_frames: 0,
            batch_since: None,
            batching,
            ts_cache: CachedTimestamp::default(),
            tx_msgs: 0,
            rx_msgs: 0,
            backpressure_events: 0,
            max_write_stall_us: 0,
            seq_gaps: 0,
            auto_match,
            retry_next_sender: None,
            sender: profile.sender.clone(),
            target: profile.target.clone(),
            last_io: epoch,
            tx_blocked: false,
            stall_started: None,
        };
        let t = link.session_time();
        link.session.on_connected_at(t);
        link.drain_session_output();
        link.flush_tx()?;
        Ok(link)
    }

    #[inline]
    pub fn session_time(&self) -> SessionTime {
        SessionTime {
            elapsed_ms: u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX),
            utc: now(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.session.state() == State::Active
    }

    pub fn is_disconnected(&self) -> bool {
        self.session.disconnect_requested() || self.session.state() == State::Disconnected
    }

    pub fn reset_run_stats(&mut self) {
        self.tx_msgs = 0;
        self.rx_msgs = 0;
        self.backpressure_events = 0;
        self.max_write_stall_us = 0;
        self.seq_gaps = 0;
    }

    pub fn set_batching(&mut self, batching: BatchingConfig) {
        let _ = self.stream.set_nodelay(batching.tcp_nodelay);
        self.batching = batching;
    }

    pub fn poll_once(&mut self, timeout: Duration) -> Result<()> {
        let effective = if self.should_flush_now() {
            Duration::ZERO
        } else if !self.tx_blocked
            && let Some(since) = self.batch_since
        {
            let flush_dur = Duration::from_micros(self.batching.flush_interval_us);
            timeout.min(flush_dur.saturating_sub(since.elapsed()))
        } else {
            timeout
        };
        if effective.is_zero() && !self.tx_blocked {
            return Ok(());
        }
        // Idle or blocked peers must not occupy a core indefinitely.
        if self.batching.busy_poll
            && !self.tx_blocked
            && self.is_active()
            && self.last_io.elapsed() < Duration::from_millis(3)
        {
            std::hint::spin_loop();
            return Ok(());
        }
        // On Linux ppoll preserves sub-millisecond flush and pacing deadlines.
        let mut interest = PollFlags::IN;
        if self.tx_blocked {
            interest |= PollFlags::OUT;
        }
        let mut fds = [PollFd::new(&self.stream, interest)];
        let wait = Timespec::try_from(effective).map_err(|_| invalid("Invalid poll timeout."))?;
        match poll(&mut fds, Some(&wait)) {
            Ok(_) => {
                if fds[0].revents().contains(PollFlags::OUT) {
                    self.tx_blocked = false;
                }
                Ok(())
            }
            Err(rustix::io::Errno::INTR) => Ok(()),
            Err(err) => Err(std::io::Error::from(err).into()),
        }
    }

    pub fn queue_app_frame(
        &mut self,
        msg_type: &[u8],
        fill: impl FnOnce(&mut Body<'_>, &[u8]),
    ) -> Result<()> {
        let t = self.session_time();
        let timestamp = self.ts_cache.format(t.utc);
        self.session
            .send_app_at(t, msg_type, |body| fill(body, timestamp))
            .map_err(|err| invalid(format!("FIX encode error: {err:?}")))?;
        // send_app_at emits exactly one frame. Admin output is drained separately.
        self.session.take_output(&mut self.tx_buf);
        self.tx_msgs += 1;
        if self.tx_buf.len().saturating_sub(self.tx_offset) > TX_BUF_MAX {
            return Err(invalid(
                "Outbound TCP buffer exceeded 64 MiB under sustained backpressure.",
            ));
        }
        self.pending_frames += 1;
        if self.batching.flush_interval_us > 0 && self.batch_since.is_none() {
            self.batch_since = Some(Instant::now());
        }
        // With no timer, coalesce only work already ready in this turn.
        // Both workers flush the remainder before waiting for the next event.
        if !self.tx_blocked
            && (self.pending_frames >= self.batching.batch_size
                || self.batch_since.is_some() && self.should_flush_now())
        {
            self.flush_tx()?;
        }
        Ok(())
    }

    pub fn should_flush_now(&self) -> bool {
        if self.tx_blocked {
            return false;
        }
        if self.pending_frames == 0 {
            // Session/admin output (Logon, Heartbeat, Logout) or writable residual bytes flush immediately.
            return self.tx_offset < self.tx_buf.len();
        }
        if self.pending_frames >= self.batching.batch_size {
            return true;
        }
        if self.batching.flush_interval_us == 0 {
            return true;
        }
        self.batch_since.is_some_and(|since| {
            since.elapsed() >= Duration::from_micros(self.batching.flush_interval_us)
        })
    }

    pub fn drain_session_output(&mut self) {
        let prev_len = self.tx_buf.len();
        self.session.take_output(&mut self.tx_buf);
        let added = &self.tx_buf[prev_len..];
        let mut pos = 0;
        while pos < added.len() {
            if let Ok(Some(sz)) = frame(&added[pos..], MESSAGE_MAX) {
                self.tx_msgs += 1;
                pos += sz;
            } else {
                self.tx_msgs += 1;
                break;
            }
        }
    }

    pub fn flush_tx(&mut self) -> Result<()> {
        self.drain_session_output();
        self.pending_frames = 0;
        self.batch_since = None;
        while self.tx_offset < self.tx_buf.len() {
            match self.stream.write(&self.tx_buf[self.tx_offset..]) {
                Ok(0) => {
                    return Err(invalid("Peer closed connection during write."));
                }
                Ok(n) => {
                    self.last_io = Instant::now();
                    self.tx_offset += n;
                    if let Some(started) = self.stall_started.take() {
                        let stall_us =
                            u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                        self.max_write_stall_us = self.max_write_stall_us.max(stall_us);
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    self.backpressure_events += 1;
                    self.tx_blocked = true;
                    if self.tx_offset >= 65_536 || self.tx_offset * 2 >= self.tx_buf.len() {
                        self.tx_buf.drain(..self.tx_offset);
                        self.tx_offset = 0;
                    }
                    if self.stall_started.is_none() {
                        self.stall_started = Some(Instant::now());
                    }
                    return Ok(());
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err.into()),
            }
        }
        self.tx_buf.clear();
        self.tx_offset = 0;
        self.tx_blocked = false;
        Ok(())
    }

    pub fn send_logout_and_flush(&mut self) {
        if self.session.state() == State::Active {
            let t = self.session_time();
            self.session.logout_at(t, b"Load test complete");
            self.drain_session_output();
            let _ = self.flush_tx();
        }
    }

    pub(super) fn logout_and_wait(&mut self, receiver: &mut Receiver, abort: &AtomicBool) {
        self.send_logout_and_flush();
        if abort.load(Ordering::Relaxed) || self.is_disconnected() {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while !abort.load(Ordering::Relaxed) && !self.is_disconnected() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if self
                .poll_once(remaining.min(Duration::from_millis(10)))
                .is_err()
            {
                break;
            }
            match receiver.read_and_process(self, |_, _, _| Ok(())) {
                Ok(true) | Err(_) => break,
                Ok(false) => {}
            }
            if self.flush_tx().is_err() {
                break;
            }
        }
    }
}

/// The callback can write replies while borrowing decoded fields from this buffer.
pub(super) struct Receiver {
    decoder: Decoder,
    buffer: Box<[u8]>,
    filled: usize,
}

impl Receiver {
    pub(super) fn new(dialect: impl Into<Dialect>) -> Self {
        Self {
            decoder: dialect.into().decoder(),
            buffer: vec![0; READ_CHUNK + MESSAGE_MAX].into_boxed_slice(),
            filled: 0,
        }
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn read_and_process(
        &mut self,
        link: &mut FastLink,
        mut on_app: impl FnMut(&[u8], Fields<'_>, &mut FastLink) -> Result<()>,
    ) -> Result<bool> {
        // Limit each turn so a busy peer cannot starve pacing or timer deadlines.
        match link
            .stream
            .read(&mut self.buffer[self.filled..self.filled + READ_CHUNK])
        {
            Ok(0) => return Ok(true),
            Ok(n) => {
                link.last_io = Instant::now();
                self.filled += n;
            }
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(err) => return Err(err.into()),
        }

        let mut consumed = 0;
        while consumed < self.filled {
            let bytes = &self.buffer[consumed..self.filled];
            let Some(len) = frame(bytes, MESSAGE_MAX)
                .map_err(|err| invalid(format!("Invalid inbound FIX frame: {err:?}")))?
            else {
                break;
            };
            consumed += len;
            link.rx_msgs += 1;
            let Ok(message) = self.decoder.decode(&bytes[..len]) else {
                continue;
            };
            if link.auto_match
                && message.begin_string() == link.version.begin_string().as_bytes()
                && message.fields().get(49) == Some(link.target.as_bytes())
                && message.fields().get(56) == Some(link.sender.as_bytes())
            {
                let msg_fields = message.fields();
                if matches!(
                    link.session.state(),
                    State::LogonSent | State::AwaitingLogon
                ) && message.msg_type() == b"A"
                {
                    if let Some(peer_seq) = msg_fields
                        .get_u64(34)
                        .filter(|&seq| (1..=SEQ_MAX).contains(&seq))
                        && peer_seq != link.session.sequence_numbers().next_target
                    {
                        link.session.set_next_target(peer_seq);
                    }
                    if link.session.state() == State::AwaitingLogon
                        && let Some(expected) = msg_fields
                            .get_u64(TAG_NEXT_EXPECTED_MSG_SEQ_NUM)
                            .filter(|&seq| (1..=SEQ_MAX).contains(&seq))
                        && expected != link.session.sequence_numbers().next_sender
                    {
                        link.session.set_next_sender(expected);
                    }
                } else if message.msg_type() == b"5"
                    && let Some(expected) = parse_expected_seq(&message)
                {
                    link.retry_next_sender = Some(expected);
                }
            }
            let disposition = link.session.on_message_at(link.session_time(), &message);
            for event in link.session.take_events() {
                if matches!(event, Event::GapDetected { .. }) {
                    link.seq_gaps += 1;
                }
            }
            link.drain_session_output();
            if matches!(disposition, Disposition::Deliver) {
                on_app(message.msg_type(), message.fields(), link)?;
            }
        }
        self.buffer.copy_within(consumed..self.filled, 0);
        self.filled -= consumed;
        if self.filled > MESSAGE_MAX {
            return Err(invalid("Incomplete FIX frame exceeds the message limit."));
        }
        if link
            .session
            .next_deadline_ms()
            .is_some_and(|due| link.epoch.elapsed().as_millis() >= u128::from(due))
        {
            link.session.on_timer_at(link.session_time());
            link.drain_session_output();
        }
        Ok(false)
    }
}

#[inline]
pub(super) fn tag_str(fields: Fields<'_>, tag: u32) -> Option<&str> {
    std::str::from_utf8(fields.get(tag)?).ok()
}

/// Connects a non-blocking `mio::net::TcpStream` with a bounded timeout.
pub fn connect_nonblocking(addr: std::net::SocketAddr, timeout: Duration) -> Result<TcpStream> {
    let std_stream = std::net::TcpStream::connect_timeout(&addr, timeout)?;
    std_stream.set_nonblocking(true)?;
    Ok(TcpStream::from_std(std_stream))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// The decoder skips a message that it cannot read. So it must know the length fields of the
    /// session, or a load test loses each such report.
    #[test]
    fn a_load_session_reads_with_the_length_fields_of_its_dictionary() {
        let raw = crate::dialect::tests::frame("35=8|49=A|56=B|34=2|95=T01|96=Taipei");
        let mut standard = Receiver::new(Version::Fix44);
        assert!(standard.decoder.decode(&raw).is_err());
        let mut own = Receiver::new(crate::dialect::tests::venue().dialect());
        assert!(own.decoder.decode(&raw).is_ok());
    }
}
