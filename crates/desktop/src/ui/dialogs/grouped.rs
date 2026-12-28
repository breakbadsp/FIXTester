use fix_dict::Version;
use fixtester_desktop::design::panel;
use fixtester_desktop::model::OrderValues;
use fixtester_desktop::model::grouped::{
    Contract, GROUP_ROWS_MAX, GroupedOrder, Leg, MultilegOrder, Side,
};
use fixtester_desktop::status;
use fixtester_desktop::transport::Send;

use super::{Dialog, Workspace, additional, field, submit};
use crate::ui::kit;
use crate::ui::theme::Palette;

pub(in crate::ui) struct GroupedDraft {
    pub(super) id: i64,
    pub(super) waiting: Option<u64>,
    order: GroupedOrder,
    additional: String,
    version: Version,
}

impl Workspace {
    pub(in crate::ui) fn open_grouped(&mut self, multileg: bool) {
        if !self.standard_orders() {
            return;
        }
        let Some(saved) = self.selected() else {
            return;
        };
        let order = if multileg {
            if saved.profile.version == Version::Fix42 {
                return;
            }
            GroupedOrder::Multileg(MultilegOrder {
                symbol: String::new(),
                quantity: String::new(),
                price: String::new(),
                legs: vec![new_leg(Side::Buy), new_leg(Side::Sell)],
                cfi: String::new(),
            })
        } else {
            GroupedOrder::List(vec![OrderValues::default()])
        };
        self.dialog = Some(Dialog::Grouped(GroupedDraft {
            id: saved.id,
            waiting: None,
            order,
            additional: String::new(),
            version: saved.profile.version,
        }));
        self.notice.clear();
    }

    pub(super) fn grouped_dialog(&mut self, ui: &mut egui::Ui, draft: &mut GroupedDraft) -> bool {
        let p = self.palette();
        match &mut draft.order {
            GroupedOrder::Multileg(MultilegOrder {
                symbol,
                quantity,
                price,
                legs,
                cfi,
            }) => {
                ui.heading("New multileg limit order");
                ui.label("35=AB · The Buy or Sell direction comes from each leg.");
                egui::Grid::new("strategy").show(ui, |ui| {
                    field(ui, "Strategy symbol", symbol, 64);
                    field(ui, "Strategy quantity", quantity, 24);
                    field(ui, "Net limit price", price, 24);
                    field(ui, "Strategy CFI override", cfi, 6);
                });
                entries(
                    ui,
                    legs,
                    2,
                    "leg",
                    |ui, leg, number| {
                        leg_fields(ui, &p, leg, number, draft.version);
                    },
                    || new_leg(Side::Buy),
                );
            }
            GroupedOrder::List(orders) => {
                ui.heading("New list of limit orders");
                ui.label("35=E · No bidding process");
                entries(
                    ui,
                    orders,
                    1,
                    "order",
                    |ui, order, number| list_fields(ui, &p, order, number),
                    OrderValues::default,
                );
            }
        }
        additional::show(ui, &mut draft.additional, &mut self.notice);
        match submit(ui, &self.palette(), "Send") {
            Some(false) => false,
            Some(true) => {
                match self.queue(
                    draft.id,
                    Send::GroupedOrder(draft.order.clone()),
                    &draft.additional,
                ) {
                    Ok(epoch) => {
                        draft.waiting = Some(epoch);
                        self.notice.clear();
                    }
                    Err(error) => self.notice = error.to_string(),
                }
                true
            }
            None => true,
        }
    }
}

fn entries<T>(
    ui: &mut egui::Ui,
    rows: &mut Vec<T>,
    minimum: usize,
    name: &str,
    fields: impl Fn(&mut egui::Ui, &mut T, usize),
    new: impl FnOnce() -> T,
) {
    let mut remove = None;
    let can_remove = rows.len() > minimum;
    egui::ScrollArea::vertical()
        .max_height(panel::LG)
        .show(ui, |ui| {
            for (index, row) in rows.iter_mut().enumerate() {
                let label = if name == "leg" { "Leg" } else { "Order" };
                ui.push_id(index, |ui| {
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.strong(format!("{label} {}", index + 1));
                        if ui
                            .add_enabled(
                                can_remove,
                                egui::Button::new(format!("Remove {name} {}", index + 1)),
                            )
                            .clicked()
                        {
                            remove = Some(index);
                        }
                    });
                    egui::Grid::new("entry").show(ui, |ui| fields(ui, row, index + 1));
                });
            }
        });
    if let Some(index) = remove {
        rows.remove(index);
    }
    if ui
        .add_enabled(
            rows.len() < GROUP_ROWS_MAX,
            egui::Button::new(format!("Add {name}")),
        )
        .clicked()
    {
        rows.push(new());
    }
}

fn new_leg(side: Side) -> Leg {
    Leg {
        side,
        ratio: "1".into(),
        ..Leg::default()
    }
}

fn leg_fields(ui: &mut egui::Ui, p: &Palette, leg: &mut Leg, number: usize, version: Version) {
    ui.label("Contract");
    let contracts = [
        (Contract::Future, "Future"),
        (Contract::Call, "Call"),
        (Contract::Put, "Put"),
    ];
    kit::segmented(ui, p, &mut leg.contract, &contracts);
    ui.end_row();
    field(ui, &format!("Leg {number} symbol"), &mut leg.symbol, 64);
    field(ui, &format!("Leg {number} maturity"), &mut leg.maturity, 8).on_hover_text(
        if version == Version::Fix43 {
            "YYYYMM or YYYYMMDD"
        } else {
            "YYYYMM, YYYYMMDD, or YYYYMMwN"
        },
    );
    if leg.contract != Contract::Future {
        field(ui, "Strike", &mut leg.strike, 24);
    }
    field(ui, "Ratio", &mut leg.ratio, 24);
    ui.label("Side");
    let sides =
        [(Side::Buy, "1"), (Side::Sell, "2")].map(|(side, code)| (side, status::side(code).0));
    kit::segmented(ui, p, &mut leg.side, &sides);
    ui.end_row();
}

fn list_fields(ui: &mut egui::Ui, p: &Palette, order: &mut OrderValues, _number: usize) {
    field(ui, "Symbol", &mut order.symbol, 64);
    ui.label("Side");
    let sides = ["1", "2"].map(|code| (code, status::side(code).0));
    kit::segmented_code(ui, p, &mut order.side, &sides);
    ui.end_row();
    field(ui, "Quantity", &mut order.quantity, 24);
    field(ui, "Limit price", &mut order.price, 24);
}
