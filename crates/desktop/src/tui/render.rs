//! Matte Emerald `ratatui` layout and widget rendering for FIXTester TUI.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState, Wrap,
};

use crate::engine::FieldNodeDto;
use crate::load::{WarningSeverity, fmt_us};
use crate::store::Category;

use super::{Focus, FormModal, ModalKind, TuiApp};

const ACCENT: Color = Color::Rgb(16, 185, 129);
const ACCENT_HI: Color = Color::Rgb(52, 211, 153);
const BUY: Color = Color::Rgb(16, 185, 129);
const SELL: Color = Color::Rgb(248, 113, 113);
const RX: Color = Color::Rgb(56, 189, 248);
const WARN: Color = Color::Rgb(251, 191, 36);
const MUTED: Color = Color::Rgb(127, 148, 142);

/// Terminal color of a status tone.
const fn tone_color(tone: crate::status::Tone) -> Color {
    use crate::status::Tone;
    match tone {
        Tone::Neutral => MUTED,
        Tone::Accent => ACCENT_HI,
        Tone::Positive => BUY,
        Tone::Negative => SELL,
        Tone::Warning => WARN,
        Tone::Info => RX,
    }
}

pub(crate) fn draw(frame: &mut Frame<'_>, app: &TuiApp) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(2),
        ])
        .split(frame.area());

    draw_header(frame, app, root[0]);
    if app.load_mode {
        draw_load_studio(frame, app, root[1]);
    } else {
        draw_body(frame, app, root[1]);
    }
    draw_footer(frame, app, root[2]);

    if let Some(modal) = &app.modal {
        draw_modal(frame, modal, frame.area());
    }
}

fn border_style(focused: bool) -> Style {
    if focused {
        Style::default().fg(ACCENT_HI)
    } else {
        Style::default().fg(MUTED)
    }
}

fn draw_header(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let summary = if let Some(p) = app.current_profile() {
        let phase_color = tone_color(p.state.status().1);
        Line::from(vec![
            Span::styled(
                concat!(" FIXTester TUI ", env!("CARGO_PKG_VERSION"), " "),
                Style::default()
                    .fg(Color::Black)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(&p.name, Style::default().add_modifier(Modifier::BOLD)),
            Span::raw("  ["),
            Span::styled(
                &p.phase,
                Style::default()
                    .fg(phase_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "]  {} {}→{} {}  TX:{} RX:{}",
                p.dictionary.as_ref().map_or_else(
                    || p.version.clone(),
                    |name| format!("{} ({name})", p.version)
                ),
                p.sender,
                p.target,
                p.address,
                p.next_sender,
                p.next_target
            )),
            Span::styled(
                if p.role == "acceptor" && p.automation.enabled {
                    "  [AUTO ON]"
                } else {
                    ""
                },
                Style::default().fg(BUY).add_modifier(Modifier::BOLD),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled(
                concat!(" FIXTester TUI ", env!("CARGO_PKG_VERSION"), " "),
                Style::default()
                    .fg(Color::Black)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  No profiles yet — press 'p' to add one.",
                Style::default().fg(MUTED),
            ),
        ])
    };
    let bar = Paragraph::new(summary).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(ACCENT)),
    );
    frame.render_widget(bar, area);
}

fn draw_body(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(28),
            Constraint::Min(44),
            Constraint::Length(42),
        ])
        .split(area);

    draw_profiles(frame, app, cols[0]);
    draw_center(frame, app, cols[1]);
    draw_inspector(frame, app, cols[2]);
}

fn draw_profiles(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let items: Vec<ListItem<'_>> = app
        .snap
        .profiles
        .iter()
        .map(|p| {
            let selected = Some(p.id) == app.selected_profile;
            let dot = if p.active {
                Span::styled("● ", Style::default().fg(BUY))
            } else if p.running {
                Span::styled("◐ ", Style::default().fg(WARN))
            } else {
                Span::styled("○ ", Style::default().fg(SELL))
            };
            let role = if p.role == "acceptor" { "ACC" } else { "INI" };
            let line = Line::from(vec![
                dot,
                Span::styled(
                    &p.name,
                    if selected {
                        Style::default().fg(ACCENT_HI).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                ),
                Span::styled(
                    format!(" [{role}] {}/{}", p.next_sender, p.next_target),
                    Style::default().fg(MUTED),
                ),
            ]);
            ListItem::new(line)
        })
        .collect();
    let selected_idx = app
        .selected_profile
        .and_then(|id| app.snap.profiles.iter().position(|p| p.id == id));
    let mut state = ListState::default().with_selected(selected_idx);
    let list = List::new(items)
        .highlight_style(Style::default().bg(Color::Rgb(14, 42, 33)))
        .block(
            Block::default()
                .title(" Profiles (p:Add s:Start) ")
                .borders(Borders::ALL)
                .border_style(border_style(app.focus == Focus::Profiles)),
        );
    frame.render_stateful_widget(list, area, &mut state);
}

fn draw_center(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(10), Constraint::Min(8)])
        .split(area);
    draw_blotter(frame, app, rows[0]);
    draw_timeline(frame, app, rows[1]);
}

fn draw_blotter(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let is_acc = app.current_profile().is_some_and(|p| p.role == "acceptor");
    let title = if is_acc {
        " Incoming Queue (a:Ack f:Fill x:Rej A:Auto) "
    } else {
        " Live Order Blotter (n:New c:Cancel) "
    };
    let orders = app.visible_blotter();
    let table_rows: Vec<Row<'_>> = orders
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let (side, _) = crate::status::side(&o.side);
            let mut style = Style::default();
            if app.focus == Focus::Blotter && i == app.blotter_idx {
                style = style
                    .bg(Color::Rgb(14, 42, 33))
                    .add_modifier(Modifier::BOLD);
            }
            Row::new(vec![
                o.symbol.clone(),
                side.to_owned(),
                format!("{}/{}", o.cum_qty, o.quantity),
                o.price.clone(),
                crate::status::order_status(&o.ord_status, o.unreported)
                    .0
                    .to_owned(),
            ])
            .style(style)
        })
        .collect();

    let mut state =
        TableState::default().with_selected((!orders.is_empty()).then_some(app.blotter_idx));
    let table = Table::new(
        table_rows,
        [
            Constraint::Length(10),
            Constraint::Length(17),
            Constraint::Length(12),
            Constraint::Length(10),
            Constraint::Min(10),
        ],
    )
    .header(
        Row::new(["Symbol", "Side", "Fill/Qty", "Px", "Status"])
            .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD)),
    )
    .block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(border_style(app.focus == Focus::Blotter)),
    );
    frame.render_stateful_widget(table, area, &mut state);
}

fn draw_timeline(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let hb = if app.filter.categories.contains(Category::Heartbeat) {
        "HB:on"
    } else {
        "HB:off"
    };
    let err = if app.filter.errors_only { " ERR" } else { "" };
    let search = if app.filter.text.is_empty() {
        String::new()
    } else {
        format!(" /{}/", app.filter.text)
    };
    let title = format!(" Timeline ({hb}{err}{search}) [/ Search h:HB e:Err] ");

    let rows: Vec<Row<'_>> = app
        .snap
        .entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let mut style = match e.severity.as_str() {
                "error" => Style::default().fg(SELL),
                "warning" => Style::default().fg(WARN),
                "success" => Style::default().fg(BUY),
                _ if e.direction == "RX" => Style::default().fg(RX),
                _ => Style::default(),
            };
            if i == app.timeline_idx {
                style = style
                    .bg(Color::Rgb(14, 42, 33))
                    .add_modifier(Modifier::BOLD);
            }
            Row::new(vec![
                e.direction.clone(),
                e.kind.clone(),
                e.seq.clone(),
                e.badge.clone().unwrap_or_default(),
                e.summary.clone(),
            ])
            .style(style)
        })
        .collect();

    let mut state = TableState::default()
        .with_selected((!app.snap.entries.is_empty()).then_some(app.timeline_idx));
    let table = Table::new(
        rows,
        [
            Constraint::Length(4),
            Constraint::Length(4),
            Constraint::Length(6),
            Constraint::Length(10),
            Constraint::Min(16),
        ],
    )
    .header(
        Row::new(["Dir", "35", "Seq", "Tag", "Summary"])
            .style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD)),
    )
    .block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(border_style(app.focus == Focus::Timeline)),
    );
    frame.render_stateful_widget(table, area, &mut state);
}

fn draw_inspector(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let mut lines: Vec<Line<'_>> = Vec::new();
    if let Some(ins) = &app.inspection {
        if let Some(diag) = &ins.diagnosis {
            lines.push(Line::from(Span::styled(
                format!("! {}", diag.title),
                Style::default().fg(SELL).add_modifier(Modifier::BOLD),
            )));
            if let Some(t) = &diag.text {
                lines.push(Line::from(Span::styled(
                    format!("  Text: {t}"),
                    Style::default().fg(WARN),
                )));
            }
            lines.push(Line::raw(""));
        }
        push_field_lines(&ins.fields, 0, &mut lines);
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            "Wire (pipe):",
            Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            ins.pipe_text.clone(),
            Style::default().fg(RX),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "Select a timeline or blotter entry to inspect decoded FIX fields.",
            Style::default().fg(MUTED),
        )));
    }
    let para = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((app.inspector_scroll, 0))
        .block(
            Block::default()
                .title(" Inspector (j/k scroll) ")
                .borders(Borders::ALL)
                .border_style(border_style(app.focus == Focus::Inspector)),
        );
    frame.render_widget(para, area);
}

fn push_field_lines(nodes: &[FieldNodeDto], depth: usize, out: &mut Vec<Line<'_>>) {
    let pad = "  ".repeat(depth);
    for node in nodes {
        match node {
            FieldNodeDto::Scalar {
                tag,
                name,
                value,
                highlight,
            } => {
                let style = if *highlight {
                    Style::default().fg(WARN).add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                out.push(Line::from(vec![
                    Span::styled(format!("{pad}{tag:>4} "), Style::default().fg(ACCENT)),
                    Span::styled(format!("{name}: "), Style::default().fg(MUTED)),
                    Span::styled(value.clone(), style),
                ]));
            }
            FieldNodeDto::Group {
                count_tag,
                name,
                count,
                entries,
            } => {
                out.push(Line::from(Span::styled(
                    format!("{pad}{count_tag:>4} {name} ({count})"),
                    Style::default().fg(ACCENT_HI).add_modifier(Modifier::BOLD),
                )));
                for group in entries {
                    push_field_lines(group, depth + 1, out);
                }
            }
        }
    }
}

fn draw_footer(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let style = if app.notice_error {
        Style::default().fg(SELL).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(ACCENT_HI)
    };
    let para = Paragraph::new(Line::from(vec![
        Span::styled(format!(" {}", app.notice), style),
        Span::styled("  |  Tab:Pane  ?:Help  q:Quit", Style::default().fg(MUTED)),
    ]));
    frame.render_widget(para, area);
}

fn draw_modal(frame: &mut Frame<'_>, modal: &FormModal, area: Rect) {
    let width = area.width.saturating_sub(8).min(70);
    let height = if modal.kind == ModalKind::Help {
        18u16.min(area.height)
    } else {
        u16::try_from(modal.fields.len() + 5)
            .unwrap_or(14)
            .min(area.height)
    };
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
    .intersection(area);
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    frame.render_widget(Clear, rect);
    let mut lines = Vec::new();
    if modal.kind == ModalKind::Help {
        for help in [
            crate::VERSION,
            crate::ABOUT,
            "",
            "Tab / Shift+Tab : Switch pane (Profiles / Blotter / Timeline / Inspector)",
            "j/k or Up/Down  : Move selection or scroll Inspector",
            "s or F5         : Connect / Listen / Stop selected profile",
            "C               : Clean Start (stop, clear history, reset 0/0, reconnect)",
            "m / M           : Toggle Auto-Match / One-shot Match Peer",
            "r / T / H       : Local seq reset (0/0) / Send TestReq / Send Heartbeat",
            "p / n / t       : Add Profile / New Order (35=D) / Raw FIX Tags",
            "L               : Open Load & Benchmark Studio (configure/run/histograms)",
            "a / f / x       : Acceptor one-click Ack / Full Fill / Reject",
            "c / A           : Initiator Cancel order / Cycle Acceptor Auto preset",
            "/ / h / e       : Search timeline / Toggle Heartbeats / Errors only",
            "q or Ctrl+C     : Quit cleanly",
        ] {
            lines.push(Line::raw(format!(" {help}")));
        }
    } else {
        let offset = (modal.active + 1).saturating_sub(usize::from(height.saturating_sub(2)));
        for (i, (label, val)) in modal.fields.iter().enumerate().skip(offset) {
            let active = i == modal.active;
            let cursor = if active { "█" } else { "" };
            let style = if active {
                Style::default().fg(ACCENT_HI).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::from(vec![
                Span::styled(format!(" {label:<26}: "), Style::default().fg(MUTED)),
                Span::styled(format!("{val}{cursor}"), style),
            ]));
        }
    }
    let widget = Paragraph::new(lines).block(
        Block::default()
            .title(format!(" {} ", modal.title))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(ACCENT_HI)),
    );
    frame.render_widget(widget, rect);
}

fn draw_load_studio(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(38), Constraint::Min(40)])
        .split(area);

    draw_load_config_pane(frame, app, cols[0]);
    draw_load_results_pane(frame, app, cols[1]);
}

#[allow(clippy::too_many_lines)]
fn draw_load_config_pane(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let cfg = &app.load_config;
    let extra = if cfg.orders.additional_tags.is_empty() {
        "(none)".into()
    } else {
        cfg.orders.additional_tags.clone()
    };
    let lines = vec![
        Line::from(vec![
            Span::styled("Run: ", Style::default().fg(MUTED)),
            Span::styled(&cfg.name, Style::default().add_modifier(Modifier::BOLD)),
        ]),
        Line::from(vec![
            Span::styled("Initiators: ", Style::default().fg(MUTED)),
            Span::raw(format!("{:?}", cfg.initiator_profile_ids)),
        ]),
        Line::from(vec![
            Span::styled("Fast Brokers: ", Style::default().fg(MUTED)),
            Span::raw(format!("{:?}", cfg.acceptor_profile_ids)),
        ]),
        Line::from(vec![
            Span::styled("Schedule: ", Style::default().fg(MUTED)),
            Span::styled(cfg.schedule.label(), Style::default().fg(ACCENT_HI)),
        ]),
        Line::raw(format!(
            "DMA timing: {}",
            if cfg.dma { "on (preserved IDs)" } else { "off" }
        )),
        Line::from(vec![
            Span::styled("Batching: ", Style::default().fg(MUTED)),
            Span::raw(format!(
                "batch={} flush={}µs nodelay={} busy_poll={}",
                cfg.batching.batch_size,
                cfg.batching.flush_interval_us,
                cfg.batching.tcp_nodelay,
                cfg.batching.busy_poll
            )),
        ]),
        Line::from(vec![
            Span::styled("Symbols: ", Style::default().fg(MUTED)),
            Span::raw(&cfg.orders.symbols),
        ]),
        Line::from(vec![
            Span::styled("Lifecycle: ", Style::default().fg(MUTED)),
            Span::raw(format!(
                "Replace {}% · Cancel {}%",
                cfg.orders.replace_pct, cfg.orders.cancel_pct
            )),
        ]),
        Line::from(vec![
            Span::styled("Extra Tags: ", Style::default().fg(MUTED)),
            Span::raw(extra),
        ]),
        Line::from(vec![
            Span::styled("Fast Broker: ", Style::default().fg(MUTED)),
            Span::raw(format!(
                "partials={} delay={}..{}µs rej={}%",
                cfg.broker.partial_fills,
                cfg.broker.venue_delay_min_us,
                cfg.broker.venue_delay_max_us,
                cfg.broker.reject_pct
            )),
        ]),
        Line::raw(""),
        Line::styled(
            "Keys:",
            Style::default().fg(ACCENT_HI).add_modifier(Modifier::BOLD),
        ),
        Line::raw(" [c] Configure params & Extra Tags"),
        Line::raw(" [g] Apply next global group"),
        Line::raw(" [s / Enter] Start / Stop (Drain)"),
        Line::raw(" [x] Abort run immediately"),
        Line::raw(" [w] Export standalone HTML report"),
        Line::raw(" [↑↓] Scroll report · [←→] DMA hop"),
        Line::raw(" [L / Esc] Return to Workstation"),
    ];
    let p = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .title(" Load & Benchmark Setup ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(ACCENT)),
    );
    frame.render_widget(p, area);
}

#[allow(clippy::too_many_lines)]
fn draw_load_results_pane(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),
            Constraint::Min(9),
            Constraint::Length(11),
        ])
        .split(area);

    // Live status strip
    let st = &app.load_status;
    let phase_col = if st.running {
        BUY
    } else if st.last_error.is_some() {
        SELL
    } else {
        RX
    };
    let mut live_lines = vec![Line::from(vec![
        Span::styled(
            format!(" {} ", st.phase),
            Style::default().fg(phase_col).add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  {:.0} ord/s · {:.1}s · Sent {}/{} · InFlight {}",
            st.current_rate, st.elapsed_secs, st.orders_sent, st.planned_orders, st.inflight
        )),
    ])];
    if let Some(err) = &st.last_error {
        live_lines.push(Line::styled(
            format!(" Error: {err}"),
            Style::default().fg(SELL),
        ));
    } else {
        let dma_extra = if st.dma {
            format!(
                " · BrkRx {} · DMA Fwd/Ack/Fill {}/{}/{}",
                st.broker_received, st.dma_forward_matched, st.dma_ack_matched, st.dma_fill_matched
            )
        } else if st.broker_received > 0 || st.broker_sent > 0 {
            format!(" · BrkRx/Tx {}/{}", st.broker_received, st.broker_sent)
        } else {
            String::new()
        };
        live_lines.push(Line::raw(format!(
            " Ack {} · Part {} · Full {} · Rej {}{} · Live p50/p99/p99.9 {}/{}/{}",
            st.acked,
            st.partial_fills,
            st.full_fills,
            st.rejected,
            dma_extra,
            fmt_us(st.latest_p50_us),
            fmt_us(st.latest_p99_us),
            fmt_us(st.latest_p99_9_us),
        )));
        if !st.waiting_for.is_empty() {
            live_lines.push(Line::styled(
                format!(" {}", st.waiting_for),
                Style::default().fg(ACCENT_HI),
            ));
        }
    }
    let live_box = Paragraph::new(live_lines).block(
        Block::default()
            .title(" Live Benchmark Telemetry ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(phase_col)),
    );
    frame.render_widget(live_box, rows[0]);

    // Quantiles + Warnings, or the ladder rows of the running Step Ladder.
    if st.running && !st.capacity_ladder.is_empty() {
        let mut lines = Vec::new();
        load_capacity_rows(&mut lines, &st.capacity_ladder, st.capacity.as_ref());
        let live = Paragraph::new(lines).block(
            Block::default()
                .title(" Live Capacity Ladder ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(BUY)),
        );
        frame.render_widget(live, rows[1]);
    } else if let Some(rep) = &app.load_report {
        draw_load_quantiles_and_warnings(frame, rep, rows[1], app.load_scroll, app.load_chart);
        draw_ascii_histogram(frame, rep, rows[2], app.load_chart);
    } else {
        let empty = Paragraph::new(" No benchmark report yet. Press [c] to tune or [s] to start.")
            .style(Style::default().fg(MUTED))
            .block(
                Block::default()
                    .title(" Benchmark Report ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(MUTED)),
            );
        frame.render_widget(empty, rows[1]);
    }
}

fn load_timing_rows(lines: &mut Vec<Line<'_>>, rep: &crate::load::BenchmarkReport) {
    let row = |label: &str, q: &crate::load::Quantiles| {
        Line::raw(format!(
            " {label:<27} {:>7} {:>9} {:>9} {:>9} {:>9} {:>9}",
            q.count,
            q.display(q.p50_us, 1),
            q.display(q.p95_us, 1),
            q.display(q.p99_us, 1),
            q.display(q.p99_9_us, 1),
            q.display(q.max_us, 1)
        ))
    };
    lines.push(Line::styled(
        " Hop                           Count       p50       p95       p99     p99.9       Max",
        Style::default().fg(MUTED),
    ));
    if let Some(dma) = &rep.dma {
        for (name, q) in dma.paths() {
            lines.push(row(name, q));
        }
        lines.push(Line::raw(dma.coverage()));
        lines.push(Line::raw(dma.diagnostics.summary()));
        for c in &rep.sla_checks {
            lines.push(Line::raw(format!(
                " {} {} · {} (target {})",
                if c.passed { "PASS" } else { "FAIL" },
                c.name,
                c.actual,
                c.target
            )));
        }
        if !dma.charts.is_empty() {
            for (name, q) in dma.broker() {
                lines.push(row(name, q));
            }
        }
        lines.push(Line::styled(
            " End-to-end latency",
            Style::default().fg(ACCENT),
        ));
        if let Some(q) = &dma.pending_new {
            lines.push(row("New → OMS Pending New", q));
        }
    }
    for (label, q) in rep.lifecycle() {
        lines.push(row(label, q));
    }
}

fn load_capacity_rows(
    lines: &mut Vec<Line<'_>>,
    steps: &[crate::load::StepSummary],
    capacity: Option<&crate::load::capacity::Capacity>,
) {
    if steps.is_empty() {
        return;
    }
    lines.push(Line::styled(
        " Capacity Ladder",
        Style::default().fg(ACCENT),
    ));
    if let Some(cap) = capacity {
        let col = if cap.limit_found { WARN } else { RX };
        lines.push(Line::styled(
            format!(" {}", cap.summary),
            Style::default().fg(col),
        ));
    }
    let (head, rows) = crate::load::capacity::table(steps);
    let widths: Vec<usize> = head
        .iter()
        .enumerate()
        .map(|(i, h)| {
            rows.iter()
                .map(|r| r[i].chars().count())
                .chain([h.chars().count()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let fmt = |cells: Vec<&str>| {
        cells
            .iter()
            .zip(&widths)
            .map(|(c, w)| format!("{c:>w$}"))
            .collect::<Vec<_>>()
            .join("  ")
    };
    lines.push(Line::styled(
        format!(" {}", fmt(head.clone())),
        Style::default().fg(MUTED),
    ));
    for row in &rows {
        lines.push(Line::raw(format!(
            " {}",
            fmt(row.iter().map(String::as_str).collect())
        )));
    }
}

fn load_interval_rows(lines: &mut Vec<Line<'_>>, rep: &crate::load::BenchmarkReport, chart: usize) {
    if let Some(path) = rep.dma.as_ref().and_then(|d| d.charts.get(chart)) {
        lines.push(Line::raw(format!(
            " {} · interval p99 (all sample counts)",
            path.name
        )));
        for p in &path.steps {
            if let Some(step) = rep
                .capacity_ladder
                .iter()
                .find(|s| s.step_index as u64 == p.index)
            {
                lines.push(Line::raw(format!(
                    " Step {} · {:.1}/s · n={} · {}",
                    p.index,
                    step.achieved_rate,
                    p.count,
                    fmt_us(p.p99_us)
                )));
            }
        }
        for p in &path.seconds {
            let tx = rep
                .time_series
                .binary_search_by_key(&p.index, |s| s.second)
                .map_or(0, |i| rep.time_series[i].tx_orders);
            lines.push(Line::raw(format!(
                " Second {} · {} orders · n={} · {}",
                p.index,
                tx,
                p.count,
                fmt_us(p.p99_us)
            )));
        }
    }
}

fn draw_load_quantiles_and_warnings(
    frame: &mut Frame<'_>,
    rep: &crate::load::BenchmarkReport,
    area: Rect,
    scroll: u16,
    chart: usize,
) {
    let mut lines = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(&rep.name, Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("  ["),
        Span::styled(
            &rep.status,
            Style::default()
                .fg(if rep.status == "Passed" { BUY } else { WARN })
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "]  Time {} · Sustained {:.0}/s · Peak {}/s · Sent {} · Full {}",
            rep.total_test_secs()
                .map_or_else(|| "—".into(), crate::load::fmt_secs),
            rep.sustained_orders_per_sec,
            rep.peak_orders_per_sec,
            rep.funnel.orders_sent,
            rep.funnel.full_fills
        )),
    ]));
    for w in rep.warnings.iter().take(2) {
        let col = match w.severity {
            WarningSeverity::Critical => SELL,
            WarningSeverity::Warning => WARN,
            WarningSeverity::Info => RX,
        };
        lines.push(Line::styled(
            format!(" ! {} — {}", w.title, w.detail),
            Style::default().fg(col),
        ));
    }
    load_timing_rows(&mut lines, rep);
    load_capacity_rows(&mut lines, &rep.capacity_ladder, rep.capacity.as_ref());
    load_interval_rows(&mut lines, rep, chart);
    let max_scroll = u16::try_from(lines.len())
        .unwrap_or(u16::MAX)
        .saturating_sub(area.height.saturating_sub(2));
    let widget = Paragraph::new(lines)
        .scroll((scroll.min(max_scroll), 0))
        .block(
            Block::default()
                .title(" HdrHistogram · ↑↓ scroll · Home reset ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT_HI)),
        );
    frame.render_widget(widget, area);
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn draw_ascii_histogram(
    frame: &mut Frame<'_>,
    rep: &crate::load::BenchmarkReport,
    area: Rect,
    chart: usize,
) {
    let (name, buckets) = rep
        .dma
        .as_ref()
        .and_then(|d| d.charts.get(chart))
        .map_or(("End-to-end Ack", &rep.ack_histogram), |c| {
            (c.name.as_str(), &c.histogram)
        });
    let max_c = buckets.iter().map(|b| b.count).max().unwrap_or(1).max(1);
    let max_bar = usize::from(area.width.saturating_sub(28)).clamp(6, 48);
    let mut lines = Vec::new();
    for b in buckets {
        if b.count == 0 {
            continue;
        }
        let len = ((b.count as f64 / max_c as f64) * max_bar as f64).round() as usize;
        let bar = "█".repeat(len.max(1));
        lines.push(Line::from(vec![
            Span::styled(format!(" {:>9} ", b.label), Style::default().fg(MUTED)),
            Span::styled(bar, Style::default().fg(ACCENT)),
            Span::raw(format!(" {} ({:.1}%)", b.count, b.pct)),
        ]));
    }
    let widget = Paragraph::new(lines).block(
        Block::default()
            .title(format!(" {name} histogram · ←→ DMA hop "))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(ACCENT)),
    );
    frame.render_widget(widget, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::{SlaTargets, StepSummary, capacity};

    #[test]
    fn capacity_rows_show_the_summary_and_one_aligned_row_per_step() {
        let mut steps: Vec<StepSummary> = [(1, 100, 400), (2, 200, 4_000)]
            .map(|(i, rate, p99)| StepSummary {
                step_index: i,
                target_rate: rate,
                achieved_rate: 100.0 * f64::from(u32::try_from(i).unwrap()),
                orders_sent: rate,
                p99_us: p99,
                ..StepSummary::default()
            })
            .to_vec();
        let sla = SlaTargets {
            max_p99_ack_us: Some(1_000),
            ..SlaTargets::default()
        };
        let cap = capacity::evaluate(&sla, &mut steps, true);
        let mut lines = Vec::new();
        load_capacity_rows(&mut lines, &steps, cap.as_ref());
        let text: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert_eq!(text.len(), 5, "{text:?}");
        assert!(text[1].starts_with(" Max sustained rate: 100 ord/s"));
        assert!(text[3].contains("PASS") && text[4].contains("FAIL"));
        // Columns are right-aligned, so each verdict ends where its header ends.
        let end =
            |line: &str, word: &str| line[..line.find(word).unwrap()].chars().count() + word.len();
        assert_eq!(end(&text[3], "PASS"), end(&text[2], "Verdict"));
    }
}
