use egui::{self, RichText};
use fix_session::Role;
use fixtester_desktop::store::{Reset, SavedProfile, normalize_sequence};
use fixtester_desktop::transport::{StartOptions, Status};

use super::dialogs::{Dialog, ProfileDraft};
use super::{Workspace, theme};

#[derive(Debug, Clone, Copy)]
pub(super) enum PendingSessionOp {
    CleanStart,
    MatchPeer,
    Reconnect,
    SetSequences {
        outbound: u64,
        inbound: u64,
        reconnect: bool,
    },
    ResetLocal {
        reconnect: bool,
    },
}

#[derive(Debug, Default)]
pub(super) struct SeqDraft {
    profile: i64,
    outbound: String,
    inbound: String,
    was_open: bool,
}

impl Workspace {
    pub(super) fn is_auto_match(&self, id: i64) -> bool {
        self.auto_match.get(&id).copied().unwrap_or(false)
    }

    pub(super) fn set_auto_match(&mut self, id: i64, enabled: bool) {
        self.auto_match.insert(id, enabled);
        if let Err(error) = self.store.save_profile_auto_match(id, enabled) {
            self.notice = error.to_string();
        } else {
            self.notice = if enabled {
                "Auto-match peer sequences enabled for this profile.".into()
            } else {
                "Auto-match peer sequences disabled.".into()
            };
        }
    }

    pub(super) fn session_popup_id(id: i64) -> egui::Id {
        egui::Id::unique(("session-management-popup", id))
    }

    pub(super) fn session_controls(
        &mut self,
        ui: &mut egui::Ui,
        saved: &SavedProfile,
        status: &Status,
        running: bool,
    ) {
        let p = self.palette();
        let active = self.active();
        let unconfirmed = self
            .store
            .checkpoint(saved.id)
            .is_ok_and(|cp| cp.reset == Reset::Unconfirmed);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!(
                    "{}  ·  {} → {}  ·  {}",
                    saved.profile.version.begin_string(),
                    saved.profile.sender,
                    saved.profile.target,
                    saved.profile.address
                ))
                .monospace()
                .small()
                .color(p.muted),
            );
            if ui
                .add(connect_stop_button(saved.profile.role, running, &p))
                .on_hover_text("F5")
                .clicked()
            {
                self.start_stop();
            }
            if running
                && ui
                    .button(RichText::new("Abort session").color(p.sell_bright))
                    .on_hover_text("Disconnect immediately without waiting for Logout.")
                    .clicked()
            {
                self.force_disconnect(saved.id);
            }
            self.quick_session_buttons(ui, saved.id, &p);
            self.session_menu_button(ui, saved, status, running, active);
            if unconfirmed
                && !running
                && ui
                    .add(theme::tinted_button(
                        RichText::new("Resolve reset…").color(p.warn).strong(),
                        p.warn_fill,
                        p.warn,
                    ))
                    .clicked()
            {
                self.open_dialog(Dialog::Reset(saved.id));
            }
            if saved.profile.role == Role::Acceptor {
                self.automation_button(ui, saved.id);
            }
            if ui
                .add_enabled(!running, egui::Button::new("Edit profile"))
                .clicked()
            {
                self.open_dialog(Dialog::Profile(ProfileDraft::from(saved)));
            }
        });
    }

    fn quick_session_buttons(&mut self, ui: &mut egui::Ui, id: i64, p: &theme::Palette) {
        if ui
            .add(theme::tinted_button(
                RichText::new("Clean Start").strong().color(p.accent_bright),
                p.accent_fill,
                p.accent,
            ))
            .on_hover_text(
                "Stop (if running), clear timeline & blotter, reset TX/RX to 0 (next 1), and start fresh (Shift+F5).",
            )
            .clicked()
        {
            self.trigger_clean_start(id);
        }
        if ui
            .add(theme::tinted_button(
                RichText::new("Match Peer").color(p.rx),
                p.rx_fill,
                p.rx,
            ))
            .on_hover_text(
                "Connect and automatically match TX & RX sequence numbers to whatever the peer expects.",
            )
            .clicked()
        {
            self.trigger_match_peer(id);
        }
    }

    fn session_menu_button(
        &mut self,
        ui: &mut egui::Ui,
        saved: &SavedProfile,
        status: &Status,
        running: bool,
        active: bool,
    ) {
        let p = self.palette();
        let popup_id = Self::session_popup_id(saved.id);
        let btn = if self.is_auto_match(saved.id) {
            theme::tinted_button(
                RichText::new("Session ▾").strong().color(p.accent_bright),
                p.accent_fill,
                p.accent,
            )
        } else {
            egui::Button::new("Session ▾")
        };
        let button = ui
            .add(btn)
            .on_hover_text("Sequence numbers, auto-match, reconnect, TestRequest, clear history");
        let is_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
        if is_open && (!self.seq_draft.was_open || self.seq_draft.profile != saved.id) {
            self.seq_draft.profile = saved.id;
            self.seq_draft.outbound = status.seq.next_sender.to_string();
            self.seq_draft.inbound = status.seq.next_target.to_string();
        }
        self.seq_draft.was_open = is_open;

        egui::Popup::menu(&button)
            .id(popup_id)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_min_width(290.0);
                self.render_sequence_section(ui, saved.id, running);
                ui.separator();
                self.render_connection_section(ui, saved.id, running, active);
                ui.separator();
                self.render_history_section(ui, saved.id);
            });
    }

    fn render_sequence_section(&mut self, ui: &mut egui::Ui, id: i64, running: bool) {
        let p = self.palette();
        ui.label(
            RichText::new("Sequence Numbers")
                .strong()
                .color(p.accent_bright),
        );
        let submit_enter = self.render_sequence_inputs(ui, id);
        ui.label(
            RichText::new("0 resets to start (next MsgSeqNum = 1).")
                .small()
                .color(p.muted),
        );
        ui.horizontal(|ui| {
            let clicked = ui
                .add(theme::tinted_button(
                    RichText::new("Apply Seq").strong().color(p.buy),
                    p.buy_fill,
                    p.buy,
                ))
                .clicked();
            if (clicked || submit_enter) && self.apply_sequence_draft(id, running) {
                ui.close();
            }
            if ui
                .add(theme::tinted_button(
                    RichText::new("Reset to 0").color(p.warn),
                    p.warn_fill,
                    p.warn,
                ))
                .on_hover_text("Reset TX & RX to 0 (next 1) locally without requiring 141=Y.")
                .clicked()
            {
                self.trigger_reset_local(id, running);
                ui.close();
            }
        });
        let mut auto_match = self.is_auto_match(id);
        if ui
            .checkbox(&mut auto_match, "Auto-match peer seq on connect")
            .on_hover_text(
                "Automatically sync TX & RX sequence numbers on every Logon/reconnect (ideal for QA OMS restarts).",
            )
            .changed()
        {
            self.set_auto_match(id, auto_match);
        }
        if ui
            .add_enabled(!running, egui::Button::new("Reset sequences (141=Y)…"))
            .on_disabled_hover_text("Stop the session to arm a coordinated 141=Y reset.")
            .clicked()
        {
            self.open_dialog(Dialog::Reset(id));
            ui.close();
        }
    }

    fn render_sequence_inputs(&mut self, ui: &mut egui::Ui, id: i64) -> bool {
        let mut submit_enter = false;
        egui::Grid::new(("seq-edit-grid", id))
            .num_columns(2)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                let tx_label = ui.label("Outbound (TX)");
                let tx_resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.seq_draft.outbound)
                            .desired_width(110.0)
                            .char_limit(20)
                            .hint_text("0 or >= 1"),
                    )
                    .labelled_by(tx_label.id);
                ui.end_row();
                let rx_label = ui.label("Inbound (RX)");
                let rx_resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.seq_draft.inbound)
                            .desired_width(110.0)
                            .char_limit(20)
                            .hint_text("0 or >= 1"),
                    )
                    .labelled_by(rx_label.id);
                ui.end_row();
                if (tx_resp.lost_focus() || rx_resp.lost_focus())
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                {
                    submit_enter = true;
                }
            });
        submit_enter
    }

    fn render_connection_section(
        &mut self,
        ui: &mut egui::Ui,
        id: i64,
        running: bool,
        active: bool,
    ) {
        let p = self.palette();
        ui.label(RichText::new("Connection").strong().color(p.accent_bright));
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("Reconnect")
                .on_hover_text("Stop (if running) and connect again keeping current sequences.")
                .clicked()
            {
                self.trigger_reconnect(id);
                ui.close();
            }
            if ui
                .add_enabled(active, egui::Button::new("Send TestRequest"))
                .on_hover_text("Send TestRequest (35=1) to verify the peer OMS is responsive.")
                .clicked()
            {
                self.send_admin_test_request(id);
                ui.close();
            }
            if ui
                .add_enabled(active, egui::Button::new("Send Heartbeat"))
                .on_hover_text("Send an unsolicited Heartbeat (35=0).")
                .clicked()
            {
                self.send_admin_heartbeat(id);
                ui.close();
            }
            let force_btn = if running {
                theme::tinted_button(
                    RichText::new("Force Disconnect").color(p.sell_bright),
                    p.sell_fill,
                    p.sell,
                )
            } else {
                egui::Button::new("Force Disconnect")
            };
            if ui
                .add_enabled(running, force_btn)
                .on_hover_text("Drop TCP immediately without waiting for a Logout reply.")
                .clicked()
            {
                self.force_disconnect(id);
                ui.close();
            }
        });
    }

    fn render_history_section(&mut self, ui: &mut egui::Ui, id: i64) {
        let p = self.palette();
        ui.label(
            RichText::new("History & Clean Start")
                .strong()
                .color(p.accent_bright),
        );
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("Clear history")
                .on_hover_text(
                    "Remove timeline and blotter rows for this session (keeps sequences).",
                )
                .clicked()
            {
                self.clear_session_history(id);
                ui.close();
            }
            if ui
                .add(theme::tinted_button(
                    RichText::new("Clean Start (Reset 0 + Connect)").color(p.accent_bright),
                    p.accent_fill,
                    p.accent,
                ))
                .on_hover_text("Stop if running, clear history, reset TX/RX to 0, and connect.")
                .clicked()
            {
                self.trigger_clean_start(id);
                ui.close();
            }
        });
    }

    pub(super) fn trigger_clean_start(&mut self, id: i64) {
        self.disarm_automation(id);
        self.run_or_queue_op(
            id,
            PendingSessionOp::CleanStart,
            "Stopping session for clean start…",
        );
    }

    pub(super) fn trigger_match_peer(&mut self, id: i64) {
        self.run_or_queue_op(
            id,
            PendingSessionOp::MatchPeer,
            "Stopping session to match peer sequences…",
        );
    }

    pub(super) fn trigger_reconnect(&mut self, id: i64) {
        self.run_or_queue_op(id, PendingSessionOp::Reconnect, "Reconnecting session…");
    }

    fn trigger_reset_local(&mut self, id: i64, reconnect: bool) {
        self.disarm_automation(id);
        self.run_or_queue_op(
            id,
            PendingSessionOp::ResetLocal { reconnect },
            "Stopping session to reset sequences to 0…",
        );
    }

    fn apply_sequence_draft(&mut self, id: i64, reconnect: bool) -> bool {
        let Some(outbound) = parse_seq_input(&self.seq_draft.outbound) else {
            self.notice = "Enter a valid non-negative integer for Outbound (TX).".into();
            return false;
        };
        let Some(inbound) = parse_seq_input(&self.seq_draft.inbound) else {
            self.notice = "Enter a valid non-negative integer for Inbound (RX).".into();
            return false;
        };
        if let Err(error) = normalize_sequence(outbound).and_then(|_| normalize_sequence(inbound)) {
            self.notice = error.to_string();
            return false;
        }
        self.run_or_queue_op(
            id,
            PendingSessionOp::SetSequences {
                outbound,
                inbound,
                reconnect,
            },
            "Stopping session to update sequence numbers…",
        );
        true
    }

    fn send_admin_test_request(&mut self, id: i64) {
        match self.sessions.send_test_request(id) {
            Ok(()) => {
                self.notice = "Sent TestRequest (35=1).".into();
                self.refresh = true;
            }
            Err(error) => self.notice = error.to_string(),
        }
    }

    fn send_admin_heartbeat(&mut self, id: i64) {
        match self.sessions.send_heartbeat(id) {
            Ok(()) => {
                self.notice = "Sent Heartbeat (35=0).".into();
                self.refresh = true;
            }
            Err(error) => self.notice = error.to_string(),
        }
    }

    fn force_disconnect(&mut self, id: i64) {
        self.pending_ops.remove(&id);
        self.sessions.force_stop(id);
        self.disarm_automation(id);
        self.notice = "Force disconnecting session…".into();
    }

    fn clear_session_history(&mut self, id: i64) {
        match self.sessions.clear_history(&self.store, id) {
            Ok(count) => {
                if self.selected == Some(id) {
                    self.chain_filter = None;
                    self.reset_page();
                }
                self.notice = format!("Cleared {count} history messages.");
            }
            Err(error) => self.notice = error.to_string(),
        }
    }

    fn run_or_queue_op(&mut self, id: i64, op: PendingSessionOp, waiting_notice: &str) {
        if self.load_panel.coordinator.uses_profile(id) {
            self.notice = "This profile is currently used by an active load test.".into();
            return;
        }
        if self.sessions.is_running(id) {
            self.sessions.stop(id);
            self.pending_ops.insert(id, op);
            self.notice = waiting_notice.into();
        } else {
            self.pending_ops.remove(&id);
            self.execute_session_op(id, op);
        }
    }

    pub(super) fn poll_pending_ops(&mut self) {
        let ready: Vec<i64> = self
            .pending_ops
            .keys()
            .copied()
            .filter(|id| !self.sessions.is_running(*id))
            .collect();
        for id in ready {
            if let Some(op) = self.pending_ops.remove(&id) {
                self.execute_session_op(id, op);
            }
        }
    }

    fn execute_session_op(&mut self, id: i64, op: PendingSessionOp) {
        match op {
            PendingSessionOp::CleanStart => {
                if let Err(error) = self.sessions.clear_history(&self.store, id) {
                    self.notice = error.to_string();
                    return;
                }
                if let Err(error) = self.sessions.reset_local(&self.store, id) {
                    self.notice = error.to_string();
                    return;
                }
                if self.selected == Some(id) {
                    self.chain_filter = None;
                    self.reset_page();
                }
                self.start_session_with_options(id, false);
            }
            PendingSessionOp::MatchPeer => {
                self.start_session_with_options(id, true);
            }
            PendingSessionOp::Reconnect => {
                self.start_session_with_options(id, false);
            }
            PendingSessionOp::SetSequences {
                outbound,
                inbound,
                reconnect,
            } => match self
                .sessions
                .set_sequences(&self.store, id, outbound, inbound)
            {
                Ok(seq) => {
                    self.refresh = true;
                    if reconnect {
                        self.start_session_with_options(id, false);
                    } else {
                        self.notice = format!(
                            "Sequences set: next TX {}, next RX {}.",
                            seq.next_sender, seq.next_target
                        );
                    }
                }
                Err(error) => self.notice = error.to_string(),
            },
            PendingSessionOp::ResetLocal { reconnect } => {
                match self.sessions.reset_local(&self.store, id) {
                    Ok(_) => {
                        self.refresh = true;
                        if reconnect {
                            self.start_session_with_options(id, false);
                        } else {
                            self.notice = "Sequences reset to 0 (next TX 1, next RX 1).".into();
                        }
                    }
                    Err(error) => self.notice = error.to_string(),
                }
            }
        }
    }

    pub(super) fn start_session_with_options(&mut self, id: i64, auto_match_once: bool) {
        if self.load_panel.coordinator.uses_profile(id) {
            self.notice = "This profile is currently used by an active load test.".into();
            return;
        }
        let Some(saved) = self.profiles.iter().find(|p| p.id == id).cloned() else {
            return;
        };
        let options = StartOptions {
            automation: self.automation.get(&id).cloned().unwrap_or_default(),
            auto_match: self.is_auto_match(id),
            auto_match_once,
        };
        let result = self
            .sessions
            .start_with_options(&self.store, saved, &options);
        self.show_result(result);
        self.refresh = true;
    }
}

fn connect_stop_button(role: Role, running: bool, p: &theme::Palette) -> egui::Button<'static> {
    if running {
        theme::tinted_button(
            RichText::new("Stop").strong().color(p.sell_bright),
            p.sell_fill,
            p.sell,
        )
    } else {
        theme::tinted_button(
            RichText::new(start_stop_label(role, false))
                .strong()
                .color(p.buy),
            p.buy_fill,
            p.buy,
        )
    }
}

fn start_stop_label(role: Role, running: bool) -> &'static str {
    if running {
        "Stop"
    } else if role == Role::Acceptor {
        "Listen"
    } else {
        "Connect"
    }
}

fn parse_seq_input(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<u64>().ok()
}
