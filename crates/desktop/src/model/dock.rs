//! Docked panels of the Workstation: which region holds each panel, and how big it is.
//!
//! Left, Center, and Right are columns; Bottom spans the full width. Each region holds a
//! vertical stack. Stored sizes are wishes: [`DockLayout::regions`] and [`DockLayout::stack`]
//! fit them to the window, so a small window never changes what the user chose.

use std::fmt::Write as _;

use crate::design::{dock, field, panel, space};

/// Gap between two panels. A divider fills it.
pub const GAP: f32 = space::MD;

/// The gap in a length `total`: smaller only in a window too small to use.
fn gap(total: f32) -> f32 {
    GAP.min(total.max(0.0) / 8.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DockPanel {
    Sessions,
    Orders,
    Timeline,
    Inspector,
}

impl DockPanel {
    pub const ALL: [Self; 4] = [
        Self::Sessions,
        Self::Orders,
        Self::Timeline,
        Self::Inspector,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Sessions => "sessions",
            Self::Orders => "orders",
            Self::Timeline => "timeline",
            Self::Inspector => "inspector",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Sessions => "Sessions",
            Self::Orders => "Orders",
            Self::Timeline => "Timeline",
            Self::Inspector => "Inspector",
        }
    }

    const fn min_width(self) -> f32 {
        match self {
            Self::Sessions => dock::SIDE,
            _ => dock::TABLE,
        }
    }

    const fn min_height(self) -> f32 {
        match self {
            Self::Timeline => panel::SM,
            _ => panel::XS,
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|panel| panel.key() == key)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Region {
    Left,
    Center,
    Right,
    Bottom,
}

impl Region {
    pub const ALL: [Self; 4] = [Self::Left, Self::Center, Self::Right, Self::Bottom];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Center => "Center",
            Self::Right => "Right",
            Self::Bottom => "Bottom",
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Center => "center",
            Self::Right => "right",
            Self::Bottom => "bottom",
        }
    }
}

/// A panel in a stack. `share` is its part of the height, relative to the rest of the stack.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slot {
    pub panel: DockPanel,
    pub share: f32,
}

/// An axis-aligned rectangle relative to the workspace area.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Area {
    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// What the layout needs to know about one frame.
#[derive(Debug, Clone, Copy)]
pub struct Frame {
    pub width: f32,
    pub height: f32,
    /// Height of the fixed session bar at the top of Center, with the gap below it.
    pub bar: f32,
    /// False hides Orders; its slot stays in the layout.
    pub orders: bool,
}

/// Where a dropped panel goes: before the slot `index` of `region`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drop {
    pub region: Region,
    pub index: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DockLayout {
    stacks: [Vec<Slot>; 4],
    left: f32,
    right: f32,
    bottom: f32,
}

impl Default for DockLayout {
    fn default() -> Self {
        let slot = |panel, share| Slot { panel, share };
        Self {
            stacks: [
                vec![slot(DockPanel::Sessions, 1.0)],
                vec![
                    slot(DockPanel::Orders, 0.38),
                    slot(DockPanel::Timeline, 0.62),
                ],
                vec![slot(DockPanel::Inspector, 1.0)],
                Vec::new(),
            ],
            left: 224.0,
            right: 340.0,
            bottom: 235.0,
        }
    }
}

impl DockLayout {
    /// The default arrangement with other side widths.
    pub fn with_widths(left: f32, right: f32) -> Self {
        Self {
            left,
            right,
            ..Self::default()
        }
    }

    /// The default arrangement with Inspector at the bottom.
    pub fn with_bottom_inspector() -> Self {
        let mut layout = Self::default();
        layout.move_panel(
            DockPanel::Inspector,
            Drop {
                region: Region::Bottom,
                index: 0,
            },
        );
        layout
    }

    pub fn slots(&self, region: Region) -> &[Slot] {
        &self.stacks[region as usize]
    }

    /// The region of `panel` and its place in the stack.
    pub fn place(&self, panel: DockPanel) -> Drop {
        for region in Region::ALL {
            if let Some(index) = self.slots(region).iter().position(|s| s.panel == panel) {
                return Drop { region, index };
            }
        }
        // Every constructor and move keeps each panel in exactly one stack.
        Drop {
            region: Region::Center,
            index: self.slots(Region::Center).len(),
        }
    }

    fn visible(&self, region: Region, orders: bool) -> impl Iterator<Item = &Slot> {
        self.slots(region)
            .iter()
            .filter(move |slot| orders || slot.panel != DockPanel::Orders)
    }

    /// The fixed rectangles of the four regions; `None` for a region with nothing to show.
    /// Center is always present and starts below nothing: the session bar is inside it.
    pub fn regions(&self, frame: Frame) -> [Option<Area>; 4] {
        let shown = |region| self.visible(region, frame.orders).next().is_some();
        let bottom = shown(Region::Bottom).then(|| {
            let min = self.min_height(Region::Bottom, frame);
            let top = self.min_top_height(frame);
            fit_pair(self.bottom, min, top, frame.height - gap(frame.height))
        });
        let top_h = bottom.map_or(frame.height, |h| frame.height - gap(frame.height) - h);
        let [left, right] = self.sides(frame);
        let (left, center, right) = columns(frame.width, left, dock::CENTER, right);
        let column = |x, w| Area {
            x,
            y: 0.0,
            w,
            h: top_h.max(0.0),
        };
        let center_x = left.map_or(0.0, |w| w + gap(frame.width));
        [
            left.map(|w| column(0.0, w)),
            Some(column(center_x, center)),
            right.map(|w| column(center_x + center + gap(frame.width), w)),
            bottom.map(|h| Area {
                x: 0.0,
                y: frame.height - h,
                w: frame.width.max(0.0),
                h,
            }),
        ]
    }

    /// The shown panels of `region` from top to bottom, inside `area`.
    pub fn stack(&self, region: Region, area: Area, orders: bool) -> Vec<(DockPanel, Area)> {
        let slots: Vec<Slot> = self.visible(region, orders).copied().collect();
        let mut y = area.y;
        slots
            .iter()
            .zip(heights(&slots, area.h))
            .map(|(slot, h)| {
                let at = Area { y, h, ..area };
                y += h + gap(area.h);
                (slot.panel, at)
            })
            .collect()
    }

    /// Each shown panel with its rectangle.
    pub fn solve(&self, frame: Frame) -> Vec<(DockPanel, Area)> {
        let regions = self.regions(frame);
        Region::ALL
            .into_iter()
            .filter_map(|region| Some((region, regions[region as usize]?)))
            .flat_map(|(region, area)| {
                self.stack(region, below_bar(region, area, frame.bar), frame.orders)
            })
            .collect()
    }

    fn min_width(&self, region: Region, orders: bool) -> f32 {
        self.visible(region, orders)
            .map(|slot| slot.panel.min_width())
            .fold(0.0, f32::max)
    }

    fn min_height(&self, region: Region, frame: Frame) -> f32 {
        let (count, sum) = self
            .visible(region, frame.orders)
            .fold((0.0, 0.0), |(count, sum), slot| {
                (count + 1.0, sum + slot.panel.min_height())
            });
        let bar = if region == Region::Center {
            frame.bar
        } else {
            0.0
        };
        bar + sum + GAP * f32::max(count - 1.0, 0.0)
    }

    fn min_top_height(&self, frame: Frame) -> f32 {
        [Region::Left, Region::Center, Region::Right]
            .into_iter()
            .map(|region| self.min_height(region, frame))
            .fold(0.0, f32::max)
    }

    /// True when `panel` may leave its region: Center always keeps a panel that cannot be
    /// hidden, so it is never blank.
    pub fn can_move(&self, panel: DockPanel, to: Region) -> bool {
        to == Region::Center
            || self
                .slots(Region::Center)
                .iter()
                .any(|slot| slot.panel != panel && slot.panel != DockPanel::Orders)
    }

    /// Moves `panel` to `drop`, counted before the move. Returns false when nothing changes.
    pub fn move_panel(&mut self, panel: DockPanel, drop: Drop) -> bool {
        let from = self.place(panel);
        let same = from.region == drop.region;
        if !self.can_move(panel, drop.region)
            || (same && (drop.index == from.index || drop.index == from.index + 1))
        {
            return false;
        }
        let slot = self.stacks[from.region as usize].remove(from.index);
        let stack = &mut self.stacks[drop.region as usize];
        let index = if same && drop.index > from.index {
            drop.index - 1
        } else {
            drop.index
        };
        #[allow(clippy::cast_precision_loss, reason = "a stack has at most 4 slots")]
        let share = if same {
            slot.share
        } else if stack.is_empty() {
            1.0
        } else {
            stack.iter().map(|s| s.share).sum::<f32>() / stack.len() as f32
        };
        stack.insert(index.min(stack.len()), Slot { panel, share });
        // Without this, a stack that a large panel leaves would keep only small shares.
        for region in [from.region, drop.region] {
            let stack = &mut self.stacks[region as usize];
            let sum: f32 = stack.iter().map(|slot| slot.share).sum();
            for slot in stack {
                slot.share /= sum;
            }
        }
        true
    }

    /// Where `panel` ends up after `drop`; `None` when it is hidden.
    pub fn preview(&self, panel: DockPanel, drop: Drop, frame: Frame) -> Option<Area> {
        let mut moved = self.clone();
        moved.move_panel(panel, drop);
        moved
            .solve(frame)
            .into_iter()
            .find_map(|(shown, area)| (shown == panel).then_some(area))
    }

    /// Moves `panel` one place up or down past the next shown panel of its stack.
    pub fn shift(&mut self, panel: DockPanel, up: bool, orders: bool) -> bool {
        self.shifted(panel, up, orders)
            .is_some_and(|drop| self.move_panel(panel, drop))
    }

    /// Where [`Self::shift`] would move `panel`.
    pub fn shifted(&self, panel: DockPanel, up: bool, orders: bool) -> Option<Drop> {
        let Drop { region, index } = self.place(panel);
        let slots = self.slots(region);
        let shown = |at: &usize| orders || slots[*at].panel != DockPanel::Orders;
        let next = if up {
            (0..index).rev().find(shown)
        } else {
            (index + 1..slots.len()).find(shown).map(|at| at + 1)
        };
        next.map(|index| Drop { region, index })
    }

    /// The drop place at a point while `panel` is dragged: the near edge of a region with
    /// nothing in it, or the upper or lower half of a panel.
    pub fn drop_at(&self, panel: DockPanel, frame: Frame, x: f32, y: f32) -> Option<Drop> {
        let regions = self.regions(frame);
        let edge = |region: Region, near: bool| {
            let empty = self.visible(region, frame.orders).next().is_none();
            (empty && near).then(|| Drop {
                region,
                index: self.slots(region).len(),
            })
        };
        let inside = x >= 0.0 && x <= frame.width && y >= 0.0 && y <= frame.height;
        let drop = if inside {
            edge(Region::Bottom, y > frame.height - dock::BAND)
                .or_else(|| edge(Region::Left, x < dock::BAND))
                .or_else(|| edge(Region::Right, x > frame.width - dock::BAND))
                .or_else(|| self.drop_in_stack(regions, frame, x, y))
        } else {
            None
        }?;
        self.can_move(panel, drop.region).then_some(drop)
    }

    fn drop_in_stack(
        &self,
        regions: [Option<Area>; 4],
        frame: Frame,
        x: f32,
        y: f32,
    ) -> Option<Drop> {
        let region = Region::ALL
            .into_iter()
            .find(|&r| regions[r as usize].is_some_and(|area| area.contains(x, y)))?;
        let area = below_bar(region, regions[region as usize]?, frame.bar);
        let mut last = Drop { region, index: 0 };
        for (panel, at) in self.stack(region, area, frame.orders) {
            last = self.place(panel);
            if y < at.y + at.h / 2.0 {
                return Some(last);
            }
            last.index += 1;
        }
        Some(last)
    }

    /// Sets the width of Left or Right, or the height of Bottom, within what `frame` allows.
    pub fn resize_region(&mut self, region: Region, size: f32, frame: Frame) {
        let own = match region {
            Region::Left => 0,
            Region::Right => 1,
            Region::Bottom => {
                let max = frame.height - GAP - self.min_top_height(frame);
                self.bottom = size.min(max).max(self.min_height(region, frame));
                return;
            }
            Region::Center => return,
        };
        let sides = self.sides(frame);
        let [left, right] = resize_columns(frame.width, sides, dock::CENTER, own, size);
        self.left = left.map_or(self.left, |side| side.wish);
        self.right = right.map_or(self.right, |side| side.wish);
    }

    /// The side columns that have a panel to show.
    fn sides(&self, frame: Frame) -> [Option<Side>; 2] {
        [(Region::Left, self.left), (Region::Right, self.right)].map(|(region, wish)| {
            self.visible(region, frame.orders).next()?;
            let min = self.min_width(region, frame.orders);
            Some(Side { wish, min })
        })
    }

    /// Gives `upper` the height `size` and takes the difference from the panel below it.
    pub fn resize_stack(&mut self, upper: DockPanel, size: f32, height: f32, orders: bool) {
        let region = self.place(upper).region;
        let slots: Vec<Slot> = self.visible(region, orders).copied().collect();
        let mut sizes = heights(&slots, height);
        let Some(at) = slots.iter().position(|slot| slot.panel == upper) else {
            return;
        };
        if at + 1 >= slots.len() || sizes[at] + sizes[at + 1] <= 0.0 {
            return;
        }
        let both = sizes[at] + sizes[at + 1];
        sizes[at] = fit_pair(
            size,
            slots[at].panel.min_height(),
            slots[at + 1].panel.min_height(),
            both,
        );
        sizes[at + 1] = both - sizes[at];
        let old: f32 = slots.iter().map(|slot| slot.share).sum();
        let new: f32 = sizes.iter().sum();
        for slot in &mut self.stacks[region as usize] {
            if let Some(at) = slots.iter().position(|shown| shown.panel == slot.panel) {
                slot.share = (sizes[at] / new * old).max(MIN_SHARE);
            }
        }
    }

    /// One line, such as `left:sessions*1;center:orders*0.38,timeline*0.62;…`, then the
    /// region sizes.
    pub fn encode(&self) -> String {
        let mut out = String::new();
        for region in Region::ALL {
            let _ = write!(out, "{}:", region.key());
            for (at, slot) in self.slots(region).iter().enumerate() {
                let comma = if at == 0 { "" } else { "," };
                let _ = write!(out, "{comma}{}*{}", slot.panel.key(), slot.share);
            }
            out.push(';');
        }
        let _ = write!(
            out,
            "size:{:.1},{:.1},{:.1}",
            self.left, self.right, self.bottom
        );
        out
    }

    /// Reads [`Self::encode`]. Unknown or repeated panels are dropped, a missing panel goes to
    /// its default region, and a bad size keeps its default.
    pub fn decode(raw: &str) -> Self {
        let default = Self::default();
        let mut layout = Self {
            stacks: Default::default(),
            ..default.clone()
        };
        let mut seen = Vec::new();
        for part in raw.split(';') {
            let Some((key, value)) = part.split_once(':') else {
                continue;
            };
            if key == "size" {
                layout.read_sizes(value);
            } else if let Some(region) = Region::ALL.into_iter().find(|r| r.key() == key) {
                for item in value.split(',') {
                    let (name, share) = item.split_once('*').unwrap_or((item, "1"));
                    let Some(panel) = DockPanel::from_key(name) else {
                        continue;
                    };
                    if !seen.contains(&panel) {
                        seen.push(panel);
                        let share = share.parse().ok().filter(|s: &f32| s.is_finite());
                        layout.stacks[region as usize].push(Slot {
                            panel,
                            share: share.unwrap_or(1.0).clamp(MIN_SHARE, MAX_SHARE),
                        });
                    }
                }
            }
        }
        for region in Region::ALL {
            for slot in default.slots(region) {
                if !seen.contains(&slot.panel) {
                    layout.stacks[region as usize].push(*slot);
                }
            }
        }
        if !layout
            .slots(Region::Center)
            .iter()
            .any(|slot| slot.panel != DockPanel::Orders)
        {
            layout.stacks = default.stacks;
        }
        layout
    }

    fn read_sizes(&mut self, raw: &str) {
        let mut values = raw.split(',').map(|value| value.parse::<f32>().ok());
        for size in [&mut self.left, &mut self.right, &mut self.bottom] {
            if let Some(Some(value)) = values.next() {
                *size = read_size(value, *size);
            }
        }
    }

    /// Reads the keys of a layout saved before panels could move.
    pub fn decode_old(bottom_dock: bool, sizes: [Option<f32>; 3]) -> Self {
        let mut layout = if bottom_dock {
            Self::with_bottom_inspector()
        } else {
            Self::default()
        };
        let [left, right, bottom] = sizes;
        layout.left = left.map_or(layout.left, |v| read_size(v, layout.left));
        layout.right = right.map_or(layout.right, |v| read_size(v, layout.right));
        layout.bottom = bottom.map_or(layout.bottom, |v| read_size(v, layout.bottom));
        layout
    }
}

/// Column widths of the views with a fixed panel order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Splits {
    /// The sidebar of Load and Conformance.
    pub side: f32,
    /// The setup column of Load.
    pub setup: f32,
    /// The evidence column of Conformance.
    pub evidence: f32,
}

impl Default for Splits {
    fn default() -> Self {
        Self {
            side: 224.0,
            setup: 400.0,
            evidence: 360.0,
        }
    }
}

impl Splits {
    pub fn encode(self) -> String {
        format!("{:.1},{:.1},{:.1}", self.side, self.setup, self.evidence)
    }

    pub fn decode(raw: &str) -> Self {
        let mut splits = Self::default();
        let sizes = [&mut splits.side, &mut splits.setup, &mut splits.evidence];
        for (size, value) in sizes.into_iter().zip(raw.split(',')) {
            *size = value.parse().map_or(*size, |v| read_size(v, *size));
        }
        splits
    }
}

const MIN_SHARE: f32 = 0.001;
const MAX_SHARE: f32 = 1000.0;

/// A stored size, or `default` when it is not a usable number.
fn read_size(value: f32, default: f32) -> f32 {
    if value.is_finite() {
        value.clamp(field::XS, 4096.0)
    } else {
        default
    }
}

/// The part of `region` below the session bar.
pub fn below_bar(region: Region, area: Area, bar: f32) -> Area {
    if region != Region::Center {
        return area;
    }
    let bar = bar.min(area.h);
    Area {
        y: area.y + bar,
        h: area.h - bar,
        ..area
    }
}

/// A side column: the width that the user chose and the smallest readable one.
#[derive(Debug, Clone, Copy)]
pub struct Side {
    pub wish: f32,
    pub min: f32,
}

/// Widths of up to three columns with a gap between them. The middle one takes the rest. The
/// sides give up their extra width first; when no minimum fits, all shrink in proportion.
pub fn columns(
    total: f32,
    left: Option<Side>,
    center_min: f32,
    right: Option<Side>,
) -> (Option<f32>, f32, Option<f32>) {
    let sides = [left, right];
    let gaps = gap(total) * f32::from(u8::from(left.is_some()) + u8::from(right.is_some()));
    let room = (total - gaps).max(0.0);
    let mins = center_min + sides.iter().flatten().map(|side| side.min).sum::<f32>();
    if room <= mins {
        let scale = room / mins;
        return (
            left.map(|side| side.min * scale),
            center_min * scale,
            right.map(|side| side.min * scale),
        );
    }
    let extra = |side: Side| (side.wish - side.min).max(0.0);
    let wished: f32 = sides.iter().flatten().map(|side| extra(*side)).sum();
    let scale = if wished > 0.0 {
        ((room - mins) / wished).min(1.0)
    } else {
        0.0
    };
    let fit = |side: Side| side.min + extra(side) * scale;
    let (left, right) = (left.map(fit), right.map(fit));
    let center = room - left.unwrap_or(0.0) - right.unwrap_or(0.0);
    (left, center, right)
}

/// The sides of [`columns`] after a divider asks for `size` on side `own`. The other side keeps
/// the width that it shows, so only the middle column gives or takes the difference.
pub fn resize_columns(
    total: f32,
    mut sides: [Option<Side>; 2],
    center_min: f32,
    own: usize,
    size: f32,
) -> [Option<Side>; 2] {
    let (left, center, right) = columns(total, sides[0], center_min, sides[1]);
    let shown = [left, right];
    let (Some(side), Some(now)) = (sides[own], shown[own]) else {
        return sides;
    };
    let size = size.min(now + center - center_min).max(side.min);
    // Nothing moves when no minimum fits, or at a limit: the stored widths stay as they are.
    if center < center_min - 0.01 || (size - now).abs() < 0.01 {
        return sides;
    }
    for (at, (side, shown)) in sides.iter_mut().zip(shown).enumerate() {
        if let (Some(side), Some(shown)) = (side, shown) {
            side.wish = if at == own { size } else { shown };
        }
    }
    sides
}

/// The size of the first of two neighbors that share `total`, near `wish`.
pub fn fit_pair(wish: f32, min: f32, other_min: f32, total: f32) -> f32 {
    let total = total.max(0.0);
    if total <= min + other_min {
        return total * min / (min + other_min);
    }
    wish.clamp(min, total - other_min)
}

/// Heights of a stack in `total`, by share, with each panel at its minimum or above.
fn heights(slots: &[Slot], total: f32) -> Vec<f32> {
    if slots.is_empty() {
        return Vec::new();
    }
    #[allow(clippy::cast_precision_loss, reason = "a stack has at most 4 slots")]
    let room = (total - gap(total) * (slots.len() - 1) as f32).max(0.0);
    let mins: Vec<f32> = slots.iter().map(|slot| slot.panel.min_height()).collect();
    let min_sum: f32 = mins.iter().sum();
    if room <= min_sum {
        return mins.iter().map(|min| min * room / min_sum).collect();
    }
    // A panel below its minimum gets the minimum; the others share what is left.
    let mut fixed = vec![false; slots.len()];
    loop {
        let sum = |fixed_ones: bool, of: &dyn Fn(usize) -> f32| -> f32 {
            (0..slots.len())
                .filter(|&at| fixed[at] == fixed_ones)
                .map(of)
                .sum()
        };
        let left = room - sum(true, &|at| mins[at]);
        let shares = sum(false, &|at| slots[at].share);
        let size = |at: usize| left * slots[at].share / shares;
        let small = (0..slots.len()).find(|&at| !fixed[at] && size(at) < mins[at]);
        if let Some(at) = small {
            fixed[at] = true;
        } else {
            return (0..slots.len())
                .map(|at| if fixed[at] { mins[at] } else { size(at) })
                .collect();
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const FRAME: Frame = Frame {
        width: 1344.0,
        height: 760.0,
        bar: 140.0,
        orders: true,
    };

    fn at(layout: &DockLayout, frame: Frame, panel: DockPanel) -> Area {
        let found = layout.solve(frame).into_iter().find(|(p, _)| *p == panel);
        found.unwrap().1
    }

    #[derive(Debug, Clone)]
    enum Step {
        Move(usize, usize, usize),
        Drop(usize, f32, f32),
        Shift(usize, bool),
        Region(usize, f32),
        Stack(usize, f32),
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            (0..4_usize, 0..4_usize, 0..5_usize).prop_map(|(p, r, i)| Step::Move(p, r, i)),
            (0..4_usize, -50.0..2100_f32, -50.0..1200_f32)
                .prop_map(|(p, x, y)| Step::Drop(p, x, y)),
            (0..4_usize, any::<bool>()).prop_map(|(p, up)| Step::Shift(p, up)),
            (0..4_usize, -100.0..3000_f32).prop_map(|(r, s)| Step::Region(r, s)),
            (0..4_usize, -100.0..3000_f32).prop_map(|(p, s)| Step::Stack(p, s)),
        ]
    }

    fn frame() -> impl Strategy<Value = Frame> {
        (0.0..2560_f32, 0.0..1440_f32, 0.0..260_f32, any::<bool>()).prop_map(
            |(width, height, bar, orders)| Frame {
                width,
                height,
                bar,
                orders,
            },
        )
    }

    fn apply(layout: &mut DockLayout, frame: Frame, step: &Step) {
        match *step {
            Step::Move(p, r, index) => {
                let drop = Drop {
                    region: Region::ALL[r],
                    index,
                };
                layout.move_panel(DockPanel::ALL[p], drop);
            }
            Step::Drop(p, x, y) => {
                if let Some(drop) = layout.drop_at(DockPanel::ALL[p], frame, x, y) {
                    layout.move_panel(DockPanel::ALL[p], drop);
                }
            }
            Step::Shift(p, up) => {
                layout.shift(DockPanel::ALL[p], up, frame.orders);
            }
            Step::Region(r, size) => layout.resize_region(Region::ALL[r], size, frame),
            Step::Stack(p, size) => {
                layout.resize_stack(DockPanel::ALL[p], size, frame.height, frame.orders);
            }
        }
    }

    fn assert_sound(layout: &DockLayout, frame: Frame, moved: bool) -> Result<(), TestCaseError> {
        for panel in DockPanel::ALL {
            let count = Region::ALL
                .iter()
                .flat_map(|&r| layout.slots(r))
                .filter(|slot| slot.panel == panel)
                .count();
            prop_assert_eq!(count, 1, "{:?}", panel);
        }
        prop_assert!(
            layout
                .slots(Region::Center)
                .iter()
                .any(|slot| slot.panel != DockPanel::Orders)
        );
        // Shares stay comparable, however many panels join and leave a stack.
        for region in Region::ALL.into_iter().filter(|_| moved) {
            let sum: f32 = layout.slots(region).iter().map(|slot| slot.share).sum();
            prop_assert!(sum == 0.0 || (sum - 1.0).abs() < 0.02, "{region:?} {sum}");
        }
        let panels = layout.solve(frame);
        prop_assert_eq!(panels.len(), if frame.orders { 4 } else { 3 });
        let slack = 0.05;
        for (index, &(panel, a)) in panels.iter().enumerate() {
            prop_assert!(a.w >= 0.0 && a.h >= 0.0, "{panel:?} {a:?}");
            prop_assert!(a.x >= -slack && a.y >= -slack, "{panel:?} {a:?}");
            prop_assert!(a.x + a.w <= frame.width + slack, "{panel:?} {a:?}");
            prop_assert!(a.y + a.h <= frame.height + slack, "{panel:?} {a:?}");
            for &(other, b) in &panels[index + 1..] {
                let apart = a.x + a.w <= b.x + slack
                    || b.x + b.w <= a.x + slack
                    || a.y + a.h <= b.y + slack
                    || b.y + b.h <= a.y + slack;
                prop_assert!(apart, "{panel:?} {a:?} overlaps {other:?} {b:?}");
            }
            // 1250 x 900 fits every minimum in every arrangement.
            if frame.width >= 1250.0 && frame.height >= 900.0 {
                prop_assert!(a.w + slack >= panel.min_width(), "{panel:?} {a:?}");
                prop_assert!(a.h + slack >= panel.min_height(), "{panel:?} {a:?}");
            }
        }
        Ok(())
    }

    proptest! {
        #[test]
        fn any_moves_and_resizes_keep_every_panel_apart_and_readable(
            steps in prop::collection::vec((step(), frame()), 0..24),
            last in frame(),
        ) {
            let mut layout = DockLayout::default();
            for (step, frame) in &steps {
                apply(&mut layout, *frame, step);
                assert_sound(&layout, *frame, true)?;
            }
            assert_sound(&layout, last, true)?;
            let reopened = DockLayout::decode(&layout.encode());
            assert_sound(&reopened, last, true)?;
            for (a, b) in layout.solve(last).iter().zip(reopened.solve(last)) {
                prop_assert_eq!(a.0, b.0);
                prop_assert!((a.1.w - b.1.w).abs() < 1.0 && (a.1.h - b.1.h).abs() < 1.0);
            }
        }

        #[test]
        fn any_text_decodes_to_a_sound_layout(
            raw in "((left|center|right|bottom|size|x):((sessions|orders|timeline|inspector|z)(\\*(-?[0-9.]{1,6}|NaN|inf))?,?){0,5};?){0,6}|.{0,40}",
            frame in frame(),
        ) {
            assert_sound(&DockLayout::decode(&raw), frame, false)?;
        }

        #[test]
        fn a_drop_lands_where_the_preview_shows_it(
            steps in prop::collection::vec(step(), 0..12),
            frame in frame(),
            panel in 0..4_usize, x in 0.0..1.0_f32, y in 0.0..1.0_f32,
        ) {
            let panel = DockPanel::ALL[panel];
            let mut layout = DockLayout::default();
            for step in &steps {
                apply(&mut layout, frame, step);
            }
            let (x, y) = (x * frame.width, y * frame.height);
            let Some(drop) = layout.drop_at(panel, frame, x, y) else {
                return Ok(());
            };
            let under = layout.solve(frame).into_iter().find(|(_, area)| area.contains(x, y));
            let alone = layout.visible(drop.region, frame.orders).next().is_none();
            let preview = layout.preview(panel, drop, frame);
            layout.move_panel(panel, drop);
            let shown = layout.solve(frame).into_iter().find(|(p, _)| *p == panel);
            prop_assert_eq!(preview, shown.map(|(_, area)| area));

            let stack: Vec<_> = layout.visible(drop.region, frame.orders).map(|s| s.panel).collect();
            let place = stack.iter().position(|p| *p == panel);
            if alone {
                prop_assert_eq!(stack.len(), usize::from(place.is_some()));
            } else if let (Some(place), Some((target, area))) = (place, under)
                && target != panel
            {
                // The upper half of a panel puts the dragged one above it, the lower half below.
                let above = y < area.y + area.h / 2.0;
                let next_to = if above { stack.get(place + 1) } else { stack[..place].last() };
                prop_assert_eq!(next_to, Some(&target));
            }
        }

        #[test]
        fn a_column_divider_follows_the_pointer_at_any_width(
            total in 0.0..2000_f32, left in 0.0..1200_f32, right in 0.0..1200_f32,
            by in -400.0..400_f32, first in any::<bool>(),
        ) {
            let side = |wish, min| Some(Side { wish, min });
            let sides = [side(left, dock::SIDE), side(right, dock::TABLE)];
            let widths = |[left, right]: [Option<Side>; 2]| {
                let (left, _, right) = columns(total, left, dock::CENTER, right);
                [left.unwrap(), right.unwrap()]
            };
            let before = widths(sides);
            let (own, other) = if first { (0, 1) } else { (1, 0) };
            let after = widths(resize_columns(total, sides, dock::CENTER, own, before[own] + by));
            let min = sides[own].unwrap().min;
            let max = before[own] + total - gap(total) * 2.0 - before[0] - before[1] - dock::CENTER;
            let wanted = (before[own] + by).min(max).max(min.min(before[own]));
            prop_assert!((after[own] - wanted).abs() < 0.1, "{before:?} {after:?} {wanted}");
            prop_assert!((after[other] - before[other]).abs() < 0.1, "{before:?} {after:?}");
        }
    }

    #[test]
    fn default_layout_matches_the_three_columns() {
        let layout = DockLayout::default();
        assert_eq!(
            layout.regions(FRAME).map(|area| area.map(|a| (a.x, a.w))),
            [
                Some((0.0, 224.0)),
                Some((232.0, 764.0)),
                Some((1004.0, 340.0)),
                None
            ]
        );
        let timeline = at(&layout, FRAME, DockPanel::Timeline);
        assert!((timeline.y + timeline.h - 760.0).abs() < 0.01);
        assert!(at(&layout, FRAME, DockPanel::Orders).y >= FRAME.bar);
    }

    #[test]
    fn the_smallest_window_keeps_every_minimum_width() {
        let small = Frame {
            width: 944.0,
            height: 540.0,
            ..FRAME
        };
        let layout = DockLayout::with_widths(360.0, 560.0);
        assert!(at(&layout, small, DockPanel::Timeline).w >= dock::CENTER);
        assert!(at(&layout, small, DockPanel::Sessions).w >= dock::SIDE);
        assert!(at(&layout, small, DockPanel::Inspector).w >= dock::TABLE);
        // The small window did not change the chosen widths.
        assert_eq!(
            layout.regions(Frame {
                width: 1900.0,
                ..FRAME
            })[0]
                .unwrap()
                .w,
            360.0
        );
    }

    #[test]
    fn a_divider_moves_only_its_two_neighbors() {
        let mut layout = DockLayout::default();
        layout.resize_region(Region::Left, 300.0, FRAME);
        assert_eq!(at(&layout, FRAME, DockPanel::Sessions).w, 300.0);
        assert_eq!(at(&layout, FRAME, DockPanel::Inspector).w, 340.0);
        let before = at(&layout, FRAME, DockPanel::Timeline);
        layout.resize_stack(DockPanel::Orders, 300.0, FRAME.height - FRAME.bar, true);
        assert!((at(&layout, FRAME, DockPanel::Orders).h - 300.0).abs() < 0.01);
        let after = at(&layout, FRAME, DockPanel::Timeline);
        assert!((after.y + after.h - before.y - before.h).abs() < 0.01);
        layout.resize_region(Region::Left, 9000.0, FRAME);
        assert!((at(&layout, FRAME, DockPanel::Timeline).w - dock::CENTER).abs() < 0.01);
    }

    #[test]
    fn the_center_keeps_a_panel_that_cannot_be_hidden() {
        let mut layout = DockLayout::default();
        let left = Drop {
            region: Region::Left,
            index: 0,
        };
        assert!(!layout.can_move(DockPanel::Timeline, Region::Left));
        assert!(!layout.move_panel(DockPanel::Timeline, left));
        assert!(layout.move_panel(
            DockPanel::Inspector,
            Drop {
                region: Region::Center,
                index: 0
            }
        ));
        assert!(layout.move_panel(DockPanel::Timeline, left));
        assert_eq!(layout.place(DockPanel::Timeline), left);
    }

    #[test]
    fn an_edge_takes_a_panel_only_while_its_region_is_empty() {
        let layout = DockLayout::default();
        let bottom = layout.drop_at(DockPanel::Inspector, FRAME, 600.0, 750.0);
        assert_eq!(bottom.unwrap().region, Region::Bottom);
        let left = layout.drop_at(DockPanel::Inspector, FRAME, 10.0, 100.0);
        assert_eq!(
            left,
            Some(Drop {
                region: Region::Left,
                index: 0
            })
        );
        assert_eq!(
            layout.drop_at(DockPanel::Inspector, FRAME, -5.0, 100.0),
            None
        );
        // Center refuses to lose its last fixed panel.
        assert_eq!(
            layout.drop_at(DockPanel::Timeline, FRAME, 10.0, 100.0),
            None
        );
    }

    #[test]
    fn a_layout_from_before_docking_keeps_its_dock_and_sizes() {
        let old = DockLayout::decode_old(true, [Some(300.0), None, Some(f32::NAN)]);
        assert_eq!(old.place(DockPanel::Inspector).region, Region::Bottom);
        assert_eq!((old.left, old.right, old.bottom), (300.0, 340.0, 235.0));
    }
}
