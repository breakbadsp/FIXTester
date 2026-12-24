//! Design tokens for the desktop UI and the web page.
//!
//! This file is the only place for a spacing, size, radius, stroke, font size, or color value.
//! The desktop UI reads the Rust constants. The web page reads the CSS variables that [`css`]
//! makes from the same tables, so the two cannot drift apart.
//! `crates/desktop/tests/design_tokens.rs` rejects a literal value in UI code.
#![allow(clippy::unreadable_literal, reason = "colors are six-digit hex codes")]

/// One opaque sRGB color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    const fn hex(value: u32) -> Self {
        let [_, r, g, b] = value.to_be_bytes();
        Self(r, g, b)
    }

    fn css(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }
}

macro_rules! colors {
    ($($(#[$doc:meta])* $field:ident),+ $(,)?) => {
        /// Every color of one theme. Each theme must set each field.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct Colors {
            $($(#[$doc])* pub $field: Rgb,)+
        }

        impl Colors {
            /// Each color with its field name, in declaration order.
            pub fn entries(&self) -> Vec<(&'static str, Rgb)> {
                vec![$((stringify!($field), self.$field)),+]
            }
        }
    };
}

colors! {
    bg,
    surface,
    surface_elevated,
    surface_recessed,
    border,
    border_strong,
    text,
    muted,
    accent,
    accent_bright,
    accent_fill,
    buy,
    buy_fill,
    sell,
    sell_bright,
    sell_fill,
    warn,
    warn_fill,
    rx,
    rx_fill,
    /// Base color of drop shadows and modal backdrops. Users add the alpha.
    shadow,
    /// Lines of the DMA latency charts, one color for each order path.
    series_1,
    series_2,
    series_3,
    series_4,
    series_5,
    series_6,
}

/// Brand tile and Terraced Horizon mark colors (shared by desktop vector mark and `/favicon.svg`).
pub const BRAND_TILE: Rgb = Rgb::hex(0x34c78b);
pub const BRAND_GLOW: Rgb = Rgb::hex(0xd9fceb);
pub const BRAND_BAR: Rgb = Rgb::hex(0xffffff);

/// Geometry of the 32×32 Terraced Horizon brand mark, shared by [`BRAND_SVG`] and the desktop
/// egui renderer so the two cannot drift apart.
pub const BRAND_VIEWBOX: f32 = 32.0;
pub const BRAND_TILE_RADIUS: f32 = 8.5;
pub const BRAND_BAR_RADIUS: f32 = 2.1;
pub const BRAND_BARS: [(f32, f32, f32, f32, Rgb); 3] = [
    (7.0, 8.5, 13.5, 4.2, BRAND_GLOW),
    (11.5, 14.0, 13.5, 4.2, BRAND_BAR),
    (7.0, 19.5, 14.5, 4.2, BRAND_BAR),
];

/// Unified Terraced Horizon on Meadow Jade SVG for the browser tab favicon and brand marks.
pub const BRAND_SVG: &str = r##"<svg viewBox="0 0 32 32" fill="none" xmlns="http://www.w3.org/2000/svg">
  <rect width="32" height="32" rx="8.5" fill="#34C78B"/>
  <rect x="7" y="8.5" width="13.5" height="4.2" rx="2.1" fill="#D9FCEB"/>
  <rect x="11.5" y="14" width="13.5" height="4.2" rx="2.1" fill="#FFFFFF"/>
  <rect x="7" y="19.5" width="14.5" height="4.2" rx="2.1" fill="#FFFFFF"/>
</svg>
"##;

pub const DARK: Colors = Colors {
    bg: Rgb::hex(0x0c0e0f),
    surface: Rgb::hex(0x131618),
    surface_elevated: Rgb::hex(0x1a1f21),
    surface_recessed: Rgb::hex(0x090b0c),
    border: Rgb::hex(0x242b2d),
    border_strong: Rgb::hex(0x34403f),
    text: Rgb::hex(0xecf2ef),
    muted: Rgb::hex(0x86958e),
    accent: Rgb::hex(0x6366f1),
    accent_bright: Rgb::hex(0xa5b4fc),
    accent_fill: Rgb::hex(0x1c1f3f),
    buy: Rgb::hex(0x22c55e),
    buy_fill: Rgb::hex(0x0d2d1b),
    sell: Rgb::hex(0xef4444),
    sell_bright: Rgb::hex(0xf87171),
    sell_fill: Rgb::hex(0x301316),
    warn: Rgb::hex(0xf59e0b),
    warn_fill: Rgb::hex(0x2e210d),
    rx: Rgb::hex(0x38bdf8),
    rx_fill: Rgb::hex(0x0b2330),
    shadow: Rgb::hex(0x000000),
    series_1: Rgb::hex(0x60a5fa),
    series_2: Rgb::hex(0xc084fc),
    series_3: Rgb::hex(0xfbbf24),
    series_4: Rgb::hex(0x22d3ee),
    series_5: Rgb::hex(0xf472b6),
    series_6: Rgb::hex(0xcbd5e1),
};

pub const LIGHT: Colors = Colors {
    bg: Rgb::hex(0xf6f7f9),
    surface: Rgb::hex(0xffffff),
    surface_elevated: Rgb::hex(0xfbfcfd),
    surface_recessed: Rgb::hex(0xeef0f3),
    border: Rgb::hex(0xd9dde3),
    border_strong: Rgb::hex(0xb8c0cc),
    text: Rgb::hex(0x111827),
    muted: Rgb::hex(0x5b6472),
    accent: Rgb::hex(0x4f46e5),
    accent_bright: Rgb::hex(0x4338ca),
    accent_fill: Rgb::hex(0xeef2ff),
    buy: Rgb::hex(0x15803d),
    buy_fill: Rgb::hex(0xdcfce7),
    sell: Rgb::hex(0xb91c1c),
    sell_bright: Rgb::hex(0xb91c1c),
    sell_fill: Rgb::hex(0xfee2e2),
    warn: Rgb::hex(0x92400e),
    warn_fill: Rgb::hex(0xfef3c7),
    rx: Rgb::hex(0x0e7490),
    rx_fill: Rgb::hex(0xcffafe),
    shadow: Rgb::hex(0x0f172a),
    series_1: Rgb::hex(0x2563eb),
    series_2: Rgb::hex(0x9333ea),
    series_3: Rgb::hex(0xb45309),
    series_4: Rgb::hex(0x0891b2),
    series_5: Rgb::hex(0xdb2777),
    series_6: Rgb::hex(0x475569),
};

pub const MEADOW_JADE: Colors = Colors {
    bg: Rgb::hex(0x07100c),
    surface: Rgb::hex(0x0d1813),
    surface_elevated: Rgb::hex(0x13221b),
    surface_recessed: Rgb::hex(0x050c09),
    border: Rgb::hex(0x1e352b),
    border_strong: Rgb::hex(0x2d4e40),
    text: Rgb::hex(0xeaf7f1),
    muted: Rgb::hex(0x89a89a),
    accent: Rgb::hex(0x34c78b),
    accent_bright: Rgb::hex(0x5ce0a8),
    accent_fill: Rgb::hex(0x0d2f22),
    buy: Rgb::hex(0x9ce22e),
    buy_fill: Rgb::hex(0x1d2b09),
    sell: Rgb::hex(0xef4444),
    sell_bright: Rgb::hex(0xf87171),
    sell_fill: Rgb::hex(0x331317),
    warn: Rgb::hex(0xf59e0b),
    warn_fill: Rgb::hex(0x30210a),
    rx: Rgb::hex(0x60a5fa),
    rx_fill: Rgb::hex(0x10223b),
    shadow: Rgb::hex(0x020705),
    series_1: Rgb::hex(0x60a5fa),
    series_2: Rgb::hex(0xc084fc),
    series_3: Rgb::hex(0xfbbf24),
    series_4: Rgb::hex(0x5ce0a8),
    series_5: Rgb::hex(0xf472b6),
    series_6: Rgb::hex(0xcbd5e1),
};

macro_rules! scales {
    ($($(#[$doc:meta])* $group:ident { $($step:ident = $value:literal),+ $(,)? })+) => {
        $(
            $(#[$doc])*
            pub mod $group {
                $(pub const $step: f32 = $value;)+
            }
        )+

        /// Each scale with its steps, for [`css`].
        const SCALES: &[(&str, &[(&str, f32)])] =
            &[$((stringify!($group), &[$((stringify!($step), $value)),+])),+];
    };
}

scales! {
    /// Gaps and padding.
    space { XS = 2.0, SM = 4.0, MD = 8.0, LG = 12.0, XL = 16.0, XXL = 24.0 }
    /// Corner radius.
    radius { SM = 3.0, MD = 5.0, LG = 8.0, PILL = 999.0 }
    /// Line and border width.
    stroke { THIN = 1.0, THICK = 2.0 }
    /// Font size.
    font { CAPTION = 11.0, MONO = 12.0, BODY = 13.0, TITLE = 15.0, DISPLAY = 20.0 }
    /// Width of an input, a label column, or a side panel.
    field { XS = 48.0, SM = 72.0, MD = 120.0, LG = 180.0, XL = 260.0, XXL = 360.0 }
    /// Height of a scroll area or a chart.
    panel { XS = 88.0, SM = 136.0, MD = 240.0, LG = 360.0 }
    /// Smallest width of a docked workspace column, and of the drop band at an empty edge.
    dock { SIDE = 200.0, TABLE = 260.0, CENTER = 464.0, SETUP = 320.0, BAND = 56.0 }
    /// Width of a dialog or a window.
    dialog { MD = 560.0, LG = 780.0 }
    /// Height and padding of a button or an input.
    control { HEIGHT = 26.0, PAD_X = 8.0, PAD_Y = 4.0 }
}

/// Font families of the web page. The desktop UI uses the egui fonts.
const FAMILIES: [(&str, &str); 2] = [
    (
        "sans",
        r#"system-ui,-apple-system,"Segoe UI",Roboto,sans-serif"#,
    ),
    (
        "mono",
        r#"ui-monospace,SFMono-Regular,Menlo,Monaco,Consolas,"Liberation Mono",monospace"#,
    ),
];

fn css_name(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

/// CSS variables for the web page: the scales and Dark colors on `:root`, Light on
/// `[data-theme="light"]`, and Meadow Jade on `[data-theme="meadow_jade"]`.
pub fn css() -> String {
    use std::fmt::Write;
    let colors = |out: &mut String, colors: &Colors| {
        for (name, rgb) in colors.entries() {
            let _ = write!(out, "--{}:{};", css_name(name), rgb.css());
        }
    };
    let mut out = String::from(":root{");
    for (group, steps) in SCALES {
        for (step, value) in *steps {
            let _ = write!(out, "--{group}-{}:{value}px;", css_name(step));
        }
    }
    for (family, value) in FAMILIES {
        let _ = write!(out, "--family-{family}:{value};");
    }
    colors(&mut out, &DARK);
    out.push_str("}\n[data-theme=\"light\"]{");
    colors(&mut out, &LIGHT);
    out.push_str("}\n[data-theme=\"meadow_jade\"]{");
    colors(&mut out, &MEADOW_JADE);
    out.push_str("}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block<'a>(css: &'a str, selector: &str) -> &'a str {
        let start = css.find(&format!("{selector}{{")).expect("selector") + selector.len() + 1;
        let end = start + css[start..].find('}').expect("block end");
        &css[start..end]
    }

    #[test]
    fn css_holds_every_token_with_its_value() {
        let css = css();
        let root = block(&css, ":root");
        let light = block(&css, r#"[data-theme="light"]"#);
        let meadow = block(&css, r#"[data-theme="meadow_jade"]"#);
        for (group, steps) in SCALES {
            for (step, value) in *steps {
                let token = format!("--{group}-{}:{value}px;", css_name(step));
                assert!(root.contains(&token), "{token} missing");
            }
        }
        for (family, value) in FAMILIES {
            assert!(root.contains(&format!("--family-{family}:{value};")));
        }
        for (block, colors) in [(root, DARK), (light, LIGHT), (meadow, MEADOW_JADE)] {
            for (name, rgb) in colors.entries() {
                let token = format!("--{}:{};", css_name(name), rgb.css());
                assert!(block.contains(&token), "{token} missing");
            }
        }
        for token in ["--space-md:8px;", "--field-md:120px;", "--bg:#0c0e0f;"] {
            assert!(root.contains(token), "{token} missing");
        }
        assert!(light.contains("--bg:#f6f7f9;"));
        assert!(light.contains("--accent-bright:#4338ca;"));
        assert!(meadow.contains("--bg:#07100c;"));
        assert!(meadow.contains("--accent:#34c78b;"));
        assert!(meadow.contains("--accent-bright:#5ce0a8;"));
    }

    fn luminance(color: Rgb) -> f64 {
        let channel = |value: u8| {
            let c = f64::from(value) / 255.0;
            if c <= 0.039_28 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(color.0) + 0.7152 * channel(color.1) + 0.0722 * channel(color.2)
    }

    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn hue_degrees(color: Rgb) -> f64 {
        let (r, g, b) = (
            f64::from(color.0) / 255.0,
            f64::from(color.1) / 255.0,
            f64::from(color.2) / 255.0,
        );
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let delta = max - min;
        if delta == 0.0 {
            return 0.0;
        }
        let h = if (max - r).abs() < f64::EPSILON {
            ((g - b) / delta).rem_euclid(6.0)
        } else if (max - g).abs() < f64::EPSILON {
            (b - r) / delta + 2.0
        } else {
            (r - g) / delta + 4.0
        };
        h * 60.0
    }

    fn hue_distance(a: Rgb, b: Rgb) -> f64 {
        let diff = (hue_degrees(a) - hue_degrees(b)).abs().rem_euclid(360.0);
        diff.min(360.0 - diff)
    }

    #[test]
    fn text_and_state_colors_are_readable_in_all_themes() {
        for (theme, c) in [
            ("dark", DARK),
            ("light", LIGHT),
            ("meadow_jade", MEADOW_JADE),
        ] {
            let mut pairs = Vec::new();
            for (fg_name, fg) in [
                ("text", c.text),
                ("muted", c.muted),
                ("accent_bright", c.accent_bright),
            ] {
                for (bg_name, bg) in [
                    ("bg", c.bg),
                    ("surface", c.surface),
                    ("surface_elevated", c.surface_elevated),
                ] {
                    pairs.push((fg_name, fg, bg_name, bg));
                }
            }
            pairs.extend([
                ("buy", c.buy, "buy_fill", c.buy_fill),
                ("sell_bright", c.sell_bright, "sell_fill", c.sell_fill),
                ("warn", c.warn, "warn_fill", c.warn_fill),
                ("rx", c.rx, "rx_fill", c.rx_fill),
                (
                    "accent_bright",
                    c.accent_bright,
                    "accent_fill",
                    c.accent_fill,
                ),
                ("text", c.text, "accent_fill", c.accent_fill),
            ]);
            for (fg_name, fg, bg_name, bg) in pairs {
                let ratio = contrast(fg, bg);
                assert!(
                    ratio >= 4.5,
                    "{theme}: {fg_name} on {bg_name} is {ratio:.2}:1, below 4.5:1"
                );
            }
        }
    }

    #[test]
    fn semantic_colors_stay_distinct_from_accent_in_meadow_jade() {
        for (accent_name, accent) in [
            ("accent", MEADOW_JADE.accent),
            ("accent_bright", MEADOW_JADE.accent_bright),
        ] {
            for (role, color) in [
                ("buy", MEADOW_JADE.buy),
                ("sell", MEADOW_JADE.sell),
                ("warn", MEADOW_JADE.warn),
                ("rx", MEADOW_JADE.rx),
            ] {
                let separation = hue_distance(accent, color);
                assert!(
                    separation >= 45.0,
                    "meadow_jade: {role} is only {separation:.1}° from {accent_name}"
                );
            }
        }
        assert_ne!(MEADOW_JADE.buy_fill, MEADOW_JADE.accent_fill);
        // Proves the check catches a green buy too close to Meadow Jade.
        assert!(hue_distance(MEADOW_JADE.accent, DARK.buy) < 45.0);
    }

    #[test]
    fn brand_svg_matches_design_tokens() {
        use std::fmt::Write;
        let mut expected = format!(
            "<svg viewBox=\"0 0 {vb} {vb}\" fill=\"none\" xmlns=\"http://www.w3.org/2000/svg\">\n  <rect width=\"{vb}\" height=\"{vb}\" rx=\"{BRAND_TILE_RADIUS}\" fill=\"{tile}\"/>\n",
            vb = BRAND_VIEWBOX,
            tile = BRAND_TILE.css().to_ascii_uppercase(),
        );
        for (x, y, w, h, color) in BRAND_BARS {
            let _ = writeln!(
                expected,
                "  <rect x=\"{x}\" y=\"{y}\" width=\"{w}\" height=\"{h}\" rx=\"{BRAND_BAR_RADIUS}\" fill=\"{}\"/>",
                color.css().to_ascii_uppercase()
            );
        }
        expected.push_str("</svg>\n");
        assert_eq!(BRAND_SVG, expected);
    }

    #[test]
    fn contrast_check_rejects_a_low_ratio() {
        assert!(contrast(Rgb::hex(0x777777), Rgb::hex(0x888888)) < 4.5);
        assert!((contrast(Rgb::hex(0x000000), Rgb::hex(0xffffff)) - 21.0).abs() < 1e-9);
    }
}
