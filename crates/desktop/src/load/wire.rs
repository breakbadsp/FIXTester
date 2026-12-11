//! High-speed non-blocking `mio` FIX wire transport with batch coalescing and cached timestamps.

use std::io::{ErrorKind, Read, Write};
use std::time::{Duration, Instant};

use fix_codec::{Body, Decoder, SOH, UtcMillis, frame, frame_with_checksum, write_utc_timestamp};
use fix_dict::Version;
use fix_session::{Config, Disposition, Event, Session, SessionTime, State};
use mio::net::TcpStream;
use mio::{Events, Interest, Poll, Token};

use crate::model::{FIELDS_MAX, MESSAGE_MAX, Profile, now};
use crate::{Result, invalid};

use super::config::BatchingConfig;

pub const STREAM_TOKEN: Token = Token(1);
const READ_CHUNK: usize = 16_384;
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
    pub poll: Poll,
    pub events: Events,
    pub stream: TcpStream,
    pub session: Session,
    pub version: Version,
    pub epoch: Instant,
    pub decoder: Decoder,
    pub rx_buf: Vec<u8>,
    pub tx_buf: Vec<u8>,
    pub tx_offset: usize,
    pub pending_frames: usize,
    pub batch_since: Option<Instant>,
    pub batching: BatchingConfig,
    pub ts_cache: CachedTimestamp,
    pub body_scratch: Vec<u8>,
    pub frame_scratch: Vec<u8>,
    pub tx_msgs: u64,
    pub rx_msgs: u64,
    pub backpressure_events: u64,
    pub max_write_stall_us: u64,
    pub seq_gaps: u64,
    write_interest: bool,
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
        let _ = stream.set_nodelay(batching.tcp_nodelay);
        let poll = Poll::new()?;
        let mut stream = stream;
        poll.registry().register(
            &mut stream,
            STREAM_TOKEN,
            Interest::READABLE | Interest::WRITABLE,
        )?;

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
            poll,
            events: Events::with_capacity(16),
            stream,
            session,
            version: profile.version,
            epoch,
            decoder: Decoder::new(FIELDS_MAX),
            rx_buf: Vec::with_capacity(READ_CHUNK * 2),
            tx_buf: Vec::with_capacity(READ_CHUNK * 4),
            tx_offset: 0,
            pending_frames: 0,
            batch_since: None,
            batching,
            ts_cache: CachedTimestamp::default(),
            body_scratch: Vec::with_capacity(512),
            frame_scratch: Vec::with_capacity(1024),
            tx_msgs: 0,
            rx_msgs: 0,
            backpressure_events: 0,
            max_write_stall_us: 0,
            seq_gaps: 0,
            write_interest: true,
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
        match self.poll.poll(&mut self.events, Some(effective)) {
            Ok(()) => {
                if self.events.iter().any(mio::event::Event::is_writable) {
                    self.tx_blocked = false;
                }
                Ok(())
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    /// Reads all currently available TCP bytes and invokes `on_app` for each valid inbound app frame.
    pub fn read_and_process(
        &mut self,
        mut on_app: impl FnMut(&[u8], &[u8], &mut Self),
    ) -> Result<bool> {
        let mut chunk = [0u8; READ_CHUNK];
        let mut closed = false;
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(n) => {
                    self.rx_buf.extend_from_slice(&chunk[..n]);
                    if self.rx_buf.len() > 8 * 1024 * 1024 {
                        return Err(invalid(
                            "Inbound FIX stream exceeded 8 MiB without framing.",
                        ));
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err.into()),
            }
        }

        let mut consumed = 0usize;
        while consumed < self.rx_buf.len() {
            match frame(&self.rx_buf[consumed..], MESSAGE_MAX) {
                Ok(Some(len)) => {
                    let raw = self.rx_buf[consumed..consumed + len].to_vec();
                    consumed += len;
                    self.rx_msgs += 1;
                    self.handle_inbound_frame(&raw, &mut on_app);
                }
                Ok(None) => break,
                Err(err) => {
                    return Err(invalid(format!("Invalid inbound FIX frame: {err:?}")));
                }
            }
        }
        if consumed > 0 {
            self.rx_buf.drain(..consumed);
        }

        let t = self.session_time();
        if self
            .session
            .next_deadline_ms()
            .is_some_and(|due| due <= t.elapsed_ms)
        {
            self.session.on_timer_at(t);
            self.drain_session_output();
        }
        Ok(closed)
    }

    fn handle_inbound_frame(
        &mut self,
        raw: &[u8],
        on_app: &mut impl FnMut(&[u8], &[u8], &mut Self),
    ) {
        if frame_with_checksum(raw, MESSAGE_MAX)
            .ok()
            .flatten()
            .is_none_or(|f| f.checksum.is_err())
        {
            return;
        }
        let t = self.session_time();
        let (disp, msg_type) = {
            let Ok(message) = self.decoder.decode(raw) else {
                return;
            };
            let disp = self.session.on_message_at(t, &message);
            let mt = matches!(disp, Disposition::Deliver).then(|| message.msg_type().to_vec());
            (disp, mt)
        };
        for ev in self.session.take_events() {
            if matches!(ev, Event::GapDetected { .. }) {
                self.seq_gaps += 1;
            }
        }
        self.drain_session_output();
        if matches!(disp, Disposition::Deliver)
            && let Some(mt) = msg_type
        {
            on_app(&mt, raw, self);
        }
    }

    /// Encodes a FIX application body (built in `body_scratch`) through `Session` into the coalesced TX buffer.
    pub fn queue_app_frame(&mut self, msg_type: &[u8], body: &[u8]) -> Result<()> {
        let t = self.session_time();
        self.session
            .send_app_at(t, msg_type, |encoder_body| {
                write_raw_fields(encoder_body, body);
            })
            .map_err(|err| invalid(format!("FIX encode error: {err:?}")))?;
        self.drain_session_output();
        if self.tx_buf.len().saturating_sub(self.tx_offset) > TX_BUF_MAX {
            return Err(invalid(
                "Outbound TCP buffer exceeded 64 MiB under sustained backpressure.",
            ));
        }
        self.pending_frames += 1;
        if self.batch_since.is_none() {
            self.batch_since = Some(Instant::now());
        }
        if self.should_flush_now() {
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
                    self.set_write_interest(true)?;
                    return Ok(());
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err.into()),
            }
        }
        self.tx_buf.clear();
        self.tx_offset = 0;
        self.tx_blocked = false;
        self.set_write_interest(false)?;
        Ok(())
    }

    fn set_write_interest(&mut self, want_write: bool) -> Result<()> {
        if self.write_interest == want_write {
            return Ok(());
        }
        let interest = if want_write {
            Interest::READABLE | Interest::WRITABLE
        } else {
            Interest::READABLE
        };
        self.poll
            .registry()
            .reregister(&mut self.stream, STREAM_TOKEN, interest)?;
        self.write_interest = want_write;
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
}

fn write_raw_fields(encoder_body: &mut Body<'_>, raw: &[u8]) {
    let mut i = 0;
    while i < raw.len() {
        let mut tag_num: u32 = 0;
        let start = i;
        while i < raw.len() && raw[i] != b'=' {
            let b = raw[i];
            if !b.is_ascii_digit() {
                break;
            }
            tag_num = tag_num
                .saturating_mul(10)
                .saturating_add(u32::from(b - b'0'));
            i += 1;
        }
        if i >= raw.len() || i == start || raw[i] != b'=' {
            while i < raw.len() && raw[i] != SOH {
                i += 1;
            }
            i += 1;
            continue;
        }
        i += 1;
        let val_start = i;
        while i < raw.len() && raw[i] != SOH {
            i += 1;
        }
        let val = &raw[val_start..i];
        if tag_num > 0 && !val.is_empty() {
            encoder_body.field(tag_num, val);
        }
        i += 1;
    }
}

/// Ultra-fast zero-allocation tag scan over a valid SOH-delimited FIX frame.
#[inline]
pub fn extract_tag_bytes(raw: &[u8], target_tag: u32) -> Option<&[u8]> {
    let mut i = 0;
    while i < raw.len() {
        let mut t: u32 = 0;
        let start = i;
        while i < raw.len() && raw[i] != b'=' {
            let b = raw[i];
            if !b.is_ascii_digit() {
                break;
            }
            t = t.saturating_mul(10).saturating_add(u32::from(b - b'0'));
            i += 1;
        }
        if i >= raw.len() || i == start || raw[i] != b'=' {
            while i < raw.len() && raw[i] != SOH {
                i += 1;
            }
            i += 1;
            continue;
        }
        i += 1; // skip '='
        let val_start = i;
        while i < raw.len() && raw[i] != SOH {
            i += 1;
        }
        if t == target_tag {
            return Some(&raw[val_start..i]);
        }
        i += 1; // skip SOH
    }
    None
}

#[inline]
pub fn extract_tag_str(raw: &[u8], target_tag: u32) -> Option<&str> {
    extract_tag_bytes(raw, target_tag).and_then(|b| std::str::from_utf8(b).ok())
}

#[inline]
pub fn push_tag_str(buf: &mut Vec<u8>, tag_num: u32, val: &str) {
    let mut tmp = itoa::Buffer::new();
    buf.extend_from_slice(tmp.format(tag_num).as_bytes());
    buf.push(b'=');
    buf.extend_from_slice(val.as_bytes());
    buf.push(SOH);
}

#[inline]
pub fn push_tag_bytes(buf: &mut Vec<u8>, tag_num: u32, val: &[u8]) {
    let mut tmp = itoa::Buffer::new();
    buf.extend_from_slice(tmp.format(tag_num).as_bytes());
    buf.push(b'=');
    buf.extend_from_slice(val);
    buf.push(SOH);
}

#[inline]
pub fn push_tag_u64(buf: &mut Vec<u8>, tag_num: u32, val: u64) {
    let mut tmp = itoa::Buffer::new();
    buf.extend_from_slice(tmp.format(tag_num).as_bytes());
    buf.push(b'=');
    buf.extend_from_slice(tmp.format(val).as_bytes());
    buf.push(SOH);
}

pub fn format_price_2dp(buf: &mut Vec<u8>, price_cents: u64) {
    let whole = price_cents / 100;
    let frac = price_cents % 100;
    let mut tmp = itoa::Buffer::new();
    buf.extend_from_slice(tmp.format(whole).as_bytes());
    buf.push(b'.');
    if frac < 10 {
        buf.push(b'0');
    }
    buf.extend_from_slice(tmp.format(frac).as_bytes());
}

/// Connects a non-blocking `mio::net::TcpStream` with a bounded timeout.
pub fn connect_nonblocking(addr: std::net::SocketAddr, timeout: Duration) -> Result<TcpStream> {
    let std_stream = std::net::TcpStream::connect_timeout(&addr, timeout)?;
    std_stream.set_nonblocking(true)?;
    Ok(TcpStream::from_std(std_stream))
}
