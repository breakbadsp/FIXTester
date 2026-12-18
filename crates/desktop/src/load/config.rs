//! Serializable configuration, validation, and presets for FIXTester Load & Benchmark runs.

use serde::{Deserialize, Serialize};

use crate::{Result, invalid};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScheduleKind {
    /// Send `count` total orders evenly across `duration_secs` (per initiator).
    CountInDuration { count: u64, duration_secs: f64 },
    /// Sustain `rate_per_sec` orders/sec for `duration_secs` (per initiator).
    TargetRate {
        rate_per_sec: u64,
        duration_secs: f64,
    },
    /// Capacity ladder: step rate from `start_rate` to `end_rate` by `step_rate` every `step_secs`.
    StepLadder {
        start_rate: u64,
        end_rate: u64,
        step_rate: u64,
        step_secs: f64,
        /// Longest wait after each step for its orders to drain before the next step
        /// starts. 0 starts the next step at once.
        #[serde(default)]
        drain_secs: f64,
        /// End the run after the first step that does not pass. Needs `drain_secs`.
        #[serde(default)]
        stop_at_first_fail: bool,
    },
    /// Send `count` orders as fast as TCP allows (burst absorption test).
    MaxBurst { count: u64 },
}

impl Default for ScheduleKind {
    fn default() -> Self {
        Self::CountInDuration {
            count: 5_000,
            duration_secs: 5.0,
        }
    }
}

impl ScheduleKind {
    /// Estimated total orders planned per initiator session.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    pub fn planned_orders_per_initiator(&self) -> u64 {
        match *self {
            Self::CountInDuration { count, .. } | Self::MaxBurst { count } => count,
            Self::TargetRate {
                rate_per_sec,
                duration_secs,
            } => ((rate_per_sec as f64) * duration_secs.max(0.1)).round() as u64,
            Self::StepLadder {
                start_rate,
                end_rate,
                step_rate,
                step_secs,
                ..
            } => {
                let mut total = 0u64;
                let mut rate = start_rate;
                let step = step_rate.max(1);
                let mut steps = 0usize;
                while rate <= end_rate && steps < 256 {
                    total = total.saturating_add(
                        ((rate as f64) * step_secs.clamp(0.1, 3_600.0)).round() as u64,
                    );
                    steps += 1;
                    match rate.checked_add(step) {
                        Some(next) if next > rate => rate = next,
                        _ => break,
                    }
                }
                total
            }
        }
    }

    pub fn label(&self) -> String {
        match *self {
            Self::CountInDuration {
                count,
                duration_secs,
            } => format!("{count} orders in {duration_secs:.1}s"),
            Self::TargetRate {
                rate_per_sec,
                duration_secs,
            } => format!("{rate_per_sec} ord/s for {duration_secs:.1}s"),
            Self::StepLadder {
                start_rate,
                end_rate,
                step_rate,
                step_secs,
                drain_secs,
                ..
            } => {
                let drain = if drain_secs > 0.0 {
                    format!(", drain ≤ {drain_secs:.0}s")
                } else {
                    String::new()
                };
                format!(
                    "Ladder {start_rate}→{end_rate}/s (+{step_rate} every {step_secs:.0}s{drain})"
                )
            }
            Self::MaxBurst { count } => format!("Max burst ({count} orders)"),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InjectionMode {
    /// Industry-standard open-loop pacing (eliminates Coordinated Omission).
    #[default]
    OpenLoop,
    /// Bounded in-flight concurrency (waits when open orders reach `max_inflight`).
    ClosedLoop { max_inflight: usize },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    /// Zero per-message SQLite writes during load; saves metrics, rejects, and checkpoints.
    #[default]
    Turbo,
    /// Save every Nth frame to SQLite for spot inspection.
    Sampled { every_n: u32 },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SideMix {
    Buy,
    Sell,
    #[default]
    Mixed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LifecycleTrigger {
    #[default]
    OnAck,
    AfterFirstPartial,
    AfterDelayMs {
        delay_ms: u64,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PartialSplit {
    #[default]
    Equal,
    FixedChunk {
        qty: u64,
    },
    Percent {
        pct: u8,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BrokerCancelPolicy {
    #[default]
    Ack,
    FillBeforeCancel,
    Reject,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BrokerReplacePolicy {
    #[default]
    Ack,
    Reject,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BatchingConfig {
    /// Max FIX frames coalesced before flushing to TCP (`1` = immediate min latency).
    pub batch_size: usize,
    /// Max microseconds to hold a partial batch before flushing (`0` = flush before waiting).
    pub flush_interval_us: u64,
    /// Poll continuously during active traffic to avoid scheduler wakeup delays.
    #[serde(default)]
    pub busy_poll: bool,
    pub tcp_nodelay: bool,
    /// Optional TCP buffer hint in KiB (`0` = OS default).
    pub socket_buf_kb: usize,
    pub capture_mode: CaptureMode,
}

impl Default for BatchingConfig {
    fn default() -> Self {
        Self {
            batch_size: 16,
            flush_interval_us: 0,
            busy_poll: true,
            tcp_nodelay: true,
            socket_buf_kb: 256,
            capture_mode: CaptureMode::Turbo,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OrderMixConfig {
    /// Comma-separated symbol pool (e.g., "AAPL,MSFT,NVDA").
    pub symbols: String,
    pub random_symbols: bool,
    pub side: SideMix,
    /// "2" = Limit, "1" = Market.
    pub order_type: String,
    pub qty_min: u64,
    pub qty_max: u64,
    pub price_min: f64,
    pub price_max: f64,
    pub time_in_force: String,
    /// Optional Account ID sent as FIX tag 1.
    #[serde(default)]
    pub account: String,
    /// Optional comma-separated Customer IDs, sent as ClientID (109) in FIX 4.2 or Parties
    /// (453/448) in FIX 4.3/4.4. New orders rotate through them round robin.
    pub customer: String,
    /// Optional semicolon-separated extra FIX tags (`Tag=Value;Tag2=Value2`), collapsible in UI.
    pub additional_tags: String,
    /// Percentage (`0..=100`) of orders to follow with a Replace (`35=G`).
    pub replace_pct: u8,
    pub replace_qty_delta: i64,
    pub replace_price_bps: i32,
    pub replace_trigger: LifecycleTrigger,
    /// Percentage (`0..=100`) of orders to follow with a Cancel (`35=F`).
    pub cancel_pct: u8,
    pub cancel_trigger: LifecycleTrigger,
}

impl Default for OrderMixConfig {
    fn default() -> Self {
        Self {
            symbols: "AAPL,MSFT,NVDA,TSLA".into(),
            random_symbols: false,
            side: SideMix::Mixed,
            order_type: "2".into(),
            qty_min: 100,
            qty_max: 500,
            price_min: 185.0,
            price_max: 195.0,
            time_in_force: "0".into(),
            account: String::new(),
            customer: String::new(),
            additional_tags: String::new(),
            replace_pct: 0,
            replace_qty_delta: 50,
            replace_price_bps: 10,
            replace_trigger: LifecycleTrigger::OnAck,
            cancel_pct: 0,
            cancel_trigger: LifecycleTrigger::OnAck,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FastBrokerConfig {
    pub auto_ack: bool,
    /// Number of partial fills to emit before full fill (`0` = no partials).
    pub partial_fills: u8,
    pub partial_split: PartialSplit,
    pub full_fill_remainder: bool,
    /// Simulated venue latency min/max in microseconds (`0` = max speed).
    pub venue_delay_min_us: u64,
    pub venue_delay_max_us: u64,
    pub replace_policy: BrokerReplacePolicy,
    pub cancel_policy: BrokerCancelPolicy,
    /// Percentage (`0..=100`) of incoming New orders to reject.
    pub reject_pct: u8,
    pub reject_text: String,
}

impl Default for FastBrokerConfig {
    fn default() -> Self {
        Self {
            auto_ack: true,
            partial_fills: 1,
            partial_split: PartialSplit::Equal,
            full_fill_remainder: true,
            venue_delay_min_us: 0,
            venue_delay_max_us: 0,
            replace_policy: BrokerReplacePolicy::Ack,
            cancel_policy: BrokerCancelPolicy::Ack,
            reject_pct: 0,
            reject_text: "Simulated broker reject".into(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SlaTargets {
    pub dma_forward_p99_us: Option<u64>,
    pub dma_ack_p99_us: Option<u64>,
    pub dma_fill_p99_us: Option<u64>,
    pub dma_combined_p99_us: Option<u64>,
    /// Optional max allowed p99 New→Ack latency in microseconds.
    pub max_p99_ack_us: Option<u64>,
    /// Optional max allowed reject percentage (`0.0..=100.0`).
    pub max_reject_pct: Option<f64>,
    /// Optional max allowed orphan/unacked orders after drain.
    pub max_unacked: Option<u64>,
    /// Optional minimum sustained rate as % of target (`0.0..=100.0`).
    pub min_sustained_rate_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LoadConfig {
    pub name: String,
    #[serde(default)]
    pub dma: bool,
    #[serde(default)]
    pub dma_pending_new: bool,
    /// Keep FIX sessions connected in Load Studio across repeated runs without logging out.
    #[serde(default)]
    pub keep_connected: bool,
    pub initiator_profile_ids: Vec<i64>,
    pub acceptor_profile_ids: Vec<i64>,
    pub schedule: ScheduleKind,
    pub injection: InjectionMode,
    /// Exclude first `warmup_secs` from steady-state latency histograms.
    pub warmup_secs: f64,
    /// Wait up to `drain_timeout_secs` after final send for in-flight fills/acks.
    pub drain_timeout_secs: f64,
    pub batching: BatchingConfig,
    pub orders: OrderMixConfig,
    pub broker: FastBrokerConfig,
    #[serde(default)]
    pub sla: SlaTargets,
}

impl Default for LoadConfig {
    fn default() -> Self {
        Self {
            name: "OMS Throughput & Tail-Latency Run".into(),
            dma: false,
            dma_pending_new: false,
            keep_connected: false,
            initiator_profile_ids: Vec::new(),
            acceptor_profile_ids: Vec::new(),
            schedule: ScheduleKind::default(),
            injection: InjectionMode::OpenLoop,
            warmup_secs: 1.0,
            drain_timeout_secs: 30.0,
            batching: BatchingConfig::default(),
            orders: OrderMixConfig::default(),
            broker: FastBrokerConfig::default(),
            sla: SlaTargets {
                max_p99_ack_us: Some(25_000),
                max_reject_pct: Some(0.5),
                max_unacked: Some(0),
                min_sustained_rate_pct: Some(90.0),
                ..SlaTargets::default()
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadPreset {
    pub name: String,
    pub config: LoadConfig,
}

impl LoadConfig {
    pub fn symbol_list(&self) -> Vec<String> {
        comma_list(&self.orders.symbols)
            .map(ToOwned::to_owned)
            .collect()
    }

    pub fn customer_list(&self) -> Vec<String> {
        comma_list(&self.orders.customer)
            .map(ToOwned::to_owned)
            .collect()
    }

    pub fn parsed_additional_tags(&self) -> Result<Vec<(u32, String)>> {
        parse_load_additional_tags(&self.orders.additional_tags)
    }

    pub fn validate(&self) -> Result<()> {
        if self.dma {
            if self.initiator_profile_ids.len() != 1 || self.acceptor_profile_ids.len() != 1 {
                return Err(invalid(
                    "DMA timing requires one Initiator and one Fast-Broker Acceptor in this run.",
                ));
            }
            if self.orders.replace_pct != 0 || self.orders.cancel_pct != 0 {
                return Err(invalid(
                    "DMA timing supports new orders only. Set Replace % and Cancel % to 0.",
                ));
            }
        }
        if self.initiator_profile_ids.is_empty() && self.acceptor_profile_ids.is_empty() {
            return Err(invalid(
                "Select at least one Initiator or Fast-Broker Acceptor session.",
            ));
        }
        validate_schedule(&self.schedule)?;
        if let InjectionMode::ClosedLoop { max_inflight } = self.injection
            && !(1..=1_000_000).contains(&max_inflight)
        {
            return Err(invalid(
                "Closed-loop max in-flight orders must be between 1 and 1,000,000.",
            ));
        }
        if !(1..=2048).contains(&self.batching.batch_size) {
            return Err(invalid("Batch size must be between 1 and 2048."));
        }
        if self.warmup_secs < 0.0 || self.warmup_secs > 3_600.0 || !self.warmup_secs.is_finite() {
            return Err(invalid("Warmup seconds must be between 0 and 3600."));
        }
        if self.drain_timeout_secs < 0.0
            || self.drain_timeout_secs > 3_600.0
            || !self.drain_timeout_secs.is_finite()
        {
            return Err(invalid("Drain timeout must be between 0 and 3600 seconds."));
        }
        if !self.initiator_profile_ids.is_empty() {
            validate_order_mix(&self.orders)?;
            let _ = self.parsed_additional_tags()?;
        }
        if self.broker.reject_pct > 100 || self.broker.partial_fills > 20 {
            return Err(invalid("Reject % must be 0–100 and partial fills 0–20."));
        }
        if self.broker.venue_delay_max_us < self.broker.venue_delay_min_us
            || self.broker.venue_delay_max_us > 60_000_000
        {
            return Err(invalid(
                "Broker venue delay must satisfy 0 <= min <= max <= 60,000,000 µs.",
            ));
        }
        validate_fix_value("Broker reject text", &self.broker.reject_text)?;
        Ok(())
    }
}

const MAX_LADDER_STEPS: u64 = 256;

fn validate_ladder_drain(drain_secs: f64, stop_at_first_fail: bool) -> Result<()> {
    if !drain_secs.is_finite() || !(0.0..=3_600.0).contains(&drain_secs) {
        return Err(invalid(
            "Drain between steps must be between 0 and 3600 seconds.",
        ));
    }
    // Late replies change a step's p99 until the step drains, so its verdict is final only after a drain.
    if stop_at_first_fail && drain_secs <= 0.0 {
        return Err(invalid(
            "Stop at first failing step needs Drain between steps greater than 0.",
        ));
    }
    Ok(())
}

fn validate_schedule(schedule: &ScheduleKind) -> Result<()> {
    match *schedule {
        ScheduleKind::CountInDuration {
            count,
            duration_secs,
        } => {
            if count == 0
                || !duration_secs.is_finite()
                || duration_secs <= 0.0
                || duration_secs > 86_400.0
            {
                return Err(invalid(
                    "Order count must be > 0 and duration between 0 and 86400 seconds.",
                ));
            }
        }
        ScheduleKind::TargetRate {
            rate_per_sec,
            duration_secs,
        } => {
            if rate_per_sec == 0
                || !duration_secs.is_finite()
                || duration_secs <= 0.0
                || duration_secs > 86_400.0
            {
                return Err(invalid(
                    "Target rate must be > 0 and duration between 0 and 86400 seconds.",
                ));
            }
        }
        ScheduleKind::StepLadder {
            start_rate,
            end_rate,
            step_rate,
            step_secs,
            drain_secs,
            stop_at_first_fail,
        } => {
            validate_ladder_drain(drain_secs, stop_at_first_fail)?;
            if start_rate == 0
                || end_rate < start_rate
                || step_rate == 0
                || !step_secs.is_finite()
                || step_secs <= 0.0
                || step_secs > 3_600.0
            {
                return Err(invalid(
                    "Step ladder requires positive rates, end >= start, and step duration <= 3600s.",
                ));
            }
            let step_count = (end_rate - start_rate) / step_rate + 1;
            if step_count > MAX_LADDER_STEPS {
                return Err(invalid(format!(
                    "Step ladder has {step_count} steps; maximum allowed is {MAX_LADDER_STEPS}."
                )));
            }
        }
        ScheduleKind::MaxBurst { count } => {
            if count == 0 {
                return Err(invalid("Burst order count must be positive."));
            }
        }
    }
    Ok(())
}

fn validate_fix_value(field: &str, value: &str) -> Result<()> {
    if value
        .bytes()
        .any(|b| b == 0x01 || b == b'\r' || b == b'\n' || b < 0x20 || b == 0x7f)
    {
        return Err(invalid(format!(
            "{field} must not contain SOH or ASCII control characters."
        )));
    }
    Ok(())
}

fn comma_list(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(',').map(str::trim).filter(|s| !s.is_empty())
}

pub(super) fn validate_order_mix(orders: &OrderMixConfig) -> Result<()> {
    let syms: Vec<_> = comma_list(&orders.symbols).collect();
    if syms.is_empty() {
        return Err(invalid("Enter at least one symbol (e.g. AAPL,MSFT)."));
    }
    for sym in &syms {
        validate_fix_value("Symbol", sym)?;
    }
    if orders.order_type != "1" && orders.order_type != "2" {
        return Err(invalid("Order type must be '1' (Market) or '2' (Limit)."));
    }
    if orders.time_in_force.trim().is_empty() {
        return Err(invalid("TimeInForce must not be empty."));
    }
    validate_fix_value("TimeInForce", &orders.time_in_force)?;
    validate_fix_value("Account (1)", &orders.account)?;
    for customer in comma_list(&orders.customer) {
        validate_fix_value("Customer", customer)?;
    }
    if orders.qty_min == 0 || orders.qty_max < orders.qty_min || orders.qty_max > 1_000_000_000_000
    {
        return Err(invalid(
            "Order quantity must satisfy 0 < min <= max <= 1,000,000,000,000.",
        ));
    }
    if orders.order_type != "1"
        && (!orders.price_min.is_finite()
            || !orders.price_max.is_finite()
            || orders.price_min <= 0.0
            || orders.price_max < orders.price_min
            || orders.price_max > 1_000_000_000.0)
    {
        return Err(invalid(
            "Limit price must satisfy 0 < min <= max <= 1,000,000,000.",
        ));
    }
    if orders.replace_pct > 100 || orders.cancel_pct > 100 {
        return Err(invalid("Replace % and Cancel % must be between 0 and 100."));
    }
    if !(-9_999..=50_000).contains(&orders.replace_price_bps) {
        return Err(invalid(
            "Replace price delta (bps) must be between -9999 and 50000.",
        ));
    }
    Ok(())
}

/// Parses optional semicolon-separated `Tag=Value;Tag2=Value2` overrides for load orders.
pub fn parse_load_additional_tags(raw: &str) -> Result<Vec<(u32, String)>> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for pair in text.strip_suffix(';').unwrap_or(text).split(';') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let (tag_str, val) = pair
            .split_once('=')
            .ok_or_else(|| invalid("Additional FIX tags must use Tag=Value; format."))?;
        let tag: u32 = tag_str
            .trim()
            .parse()
            .map_err(|_| invalid(format!("Invalid numeric FIX tag: '{tag_str}'.")))?;
        if matches!(tag, 8 | 9 | 10 | 11 | 34 | 35 | 41 | 49 | 52 | 56) {
            return Err(invalid(format!(
                "Tag {tag} is managed by the FIX session engine and cannot be overridden."
            )));
        }
        if val.is_empty() || !val.bytes().all(|b| (32..=126).contains(&b)) {
            return Err(invalid(format!(
                "Tag {tag} value must be non-empty printable ASCII."
            )));
        }
        out.push((tag, val.to_owned()));
    }
    Ok(out)
}

fn burst_config() -> LoadConfig {
    LoadConfig {
        name: "Max Burst Storm (20k)".into(),
        schedule: ScheduleKind::MaxBurst { count: 20_000 },
        warmup_secs: 0.0,
        drain_timeout_secs: 8.0,
        batching: BatchingConfig {
            batch_size: 64,
            flush_interval_us: 200,
            ..BatchingConfig::default()
        },
        ..LoadConfig::default()
    }
}

pub fn builtin_load_presets() -> Vec<LoadPreset> {
    vec![
        LoadPreset {
            name: "Quick Smoke (1,000 ord / 2s)".into(),
            config: LoadConfig {
                name: "Quick Smoke (1k / 2s)".into(),
                schedule: ScheduleKind::CountInDuration {
                    count: 1_000,
                    duration_secs: 2.0,
                },
                warmup_secs: 0.2,
                drain_timeout_secs: 3.0,
                ..LoadConfig::default()
            },
        },
        LoadPreset {
            name: "Sustained OMS Load (10k @ 2,000/s + Rep/Cxl)".into(),
            config: LoadConfig {
                name: "Sustained OMS Load".into(),
                orders: OrderMixConfig {
                    replace_pct: 15,
                    cancel_pct: 10,
                    ..OrderMixConfig::default()
                },
                // Allow the peer to modify orders before the final fill.
                broker: FastBrokerConfig {
                    venue_delay_min_us: 2_000,
                    venue_delay_max_us: 2_000,
                    ..FastBrokerConfig::default()
                },
                schedule: ScheduleKind::TargetRate {
                    rate_per_sec: 2_000,
                    duration_secs: 5.0,
                },
                warmup_secs: 1.0,
                drain_timeout_secs: 5.0,
                ..LoadConfig::default()
            },
        },
        LoadPreset {
            name: "Capacity Ladder (500 → 5,000/s)".into(),
            config: LoadConfig {
                name: "OMS Capacity Ladder".into(),
                schedule: ScheduleKind::StepLadder {
                    start_rate: 500,
                    end_rate: 5_000,
                    step_rate: 500,
                    step_secs: 3.0,
                    drain_secs: 0.0,
                    stop_at_first_fail: false,
                },
                warmup_secs: 1.0,
                drain_timeout_secs: 5.0,
                ..LoadConfig::default()
            },
        },
        LoadPreset {
            name: "Max Burst Storm (20k Unthrottled)".into(),
            config: burst_config(),
        },
        LoadPreset {
            name: "Throughput (20k, 128 in flight)".into(),
            config: LoadConfig {
                name: "Throughput (20k)".into(),
                injection: InjectionMode::ClosedLoop { max_inflight: 128 },
                ..burst_config()
            },
        },
    ]
}
