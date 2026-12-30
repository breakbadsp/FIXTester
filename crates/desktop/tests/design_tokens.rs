//! Rejects spacing, size, and color literals in UI code. Values come from `src/design.rs`.
#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

/// Calls whose numeric arguments are design values. A path such as `Stroke::new` must match
/// in full; a bare name matches any receiver.
const DIMENSION_CALLS: &[&str] = &[
    "add_space",
    "add_sized",
    "corner_radius",
    "default_height",
    "default_size",
    "default_width",
    "desired_width",
    "expand",
    "fixed_size",
    "inner_margin",
    "max_height",
    "max_size",
    "max_width",
    "min_col_width",
    "min_height",
    "min_scrolled_height",
    "min_size",
    "min_width",
    "outer_margin",
    "set_height",
    "set_max_height",
    "set_max_width",
    "set_min_height",
    "set_min_width",
    "set_width",
    "shrink",
    "shrink2",
    "size",
    "size_range",
    "spacing",
    "stroke",
    "vec2",
    "width",
    "height",
    "circle_filled",
    "circle_stroke",
    "rect_filled",
    "rect_stroke",
    "CornerRadius::same",
    "FontId::monospace",
    "FontId::new",
    "FontId::proportional",
    "Margin::same",
    "Margin::symmetric",
    "Stroke::new",
    "Vec2::new",
    "Vec2::splat",
];

/// Files under `src/ui` that may hold literal values.
const RUST_EXEMPT: &[&str] = &["theme.rs", "tests.rs", "verification.rs"];

const WEB_FILES: &[&str] = &[
    "src/web/app.html",
    "src/web/dock.js",
    "src/web/faults.js",
    "src/web/fuzz.js",
    "src/web/tests.html",
    "src/web/tests.js",
];

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Replaces comments and the contents of string literals with spaces. Lines stay in place.
fn blank_comments_and_strings(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
            }
            b'\'' if bytes.get(i + 2) == Some(&b'\'') => i += 3,
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    let step = if bytes[i] == b'\\' { 2 } else { 1 };
                    for j in i..(i + step).min(bytes.len()) {
                        if bytes[j] != b'\n' {
                            out[j] = b' ';
                        }
                    }
                    i += step;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Splits `text` at commas that are not inside brackets.
fn split_top_level(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0_i32, 0);
    for (i, c) in text.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

fn is_numeric_literal(arg: &str) -> bool {
    let arg = arg.trim().trim_start_matches('-');
    let digits_end = arg
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '_'))
        .unwrap_or(arg.len());
    let (number, suffix) = arg.split_at(digits_end);
    number.starts_with(|c: char| c.is_ascii_digit())
        && [
            "", "f32", "f64", "u8", "i8", "u16", "i16", "u32", "i32", "usize",
        ]
        .contains(&suffix)
}

/// The text inside `arg` when one bracket pair encloses all of it.
fn enclosed(arg: &str) -> Option<&str> {
    let close = match arg.chars().next()? {
        '(' => ')',
        '[' => ']',
        _ => return None,
    };
    let mut depth = 0;
    for (i, c) in arg.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return (i + c.len_utf8() == arg.len() && c == close).then(|| &arg[1..i]);
        }
    }
    None
}

/// True when an argument is a numeric literal, or a tuple, array, or range that holds one.
fn has_literal(arg: &str) -> bool {
    let arg = arg.trim();
    if let Some(inner) = enclosed(arg) {
        return split_top_level(inner).into_iter().any(has_literal);
    }
    if let Some((start, end)) = arg.split_once("..") {
        return is_numeric_literal(start) || is_numeric_literal(end.trim_start_matches('='));
    }
    is_numeric_literal(arg)
}

fn line_of(src: &str, offset: usize) -> usize {
    src[..offset].matches('\n').count() + 1
}

/// Each line of Rust UI source with a literal design value.
fn rust_hits(src: &str) -> Vec<usize> {
    let clean = blank_comments_and_strings(src);
    let bytes = clean.as_bytes();
    let mut hits = Vec::new();
    for call in DIMENSION_CALLS {
        let needle = format!("{call}(");
        for (at, _) in clean.match_indices(&needle) {
            if at > 0 && is_ident(bytes[at - 1]) {
                continue;
            }
            let open = at + needle.len();
            let mut depth = 1;
            let mut close = open;
            for (i, c) in clean[open..].char_indices() {
                match c {
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    close = open + i;
                    break;
                }
            }
            if split_top_level(&clean[open..close])
                .into_iter()
                .any(has_literal)
            {
                hits.push(line_of(&clean, at));
            }
        }
    }
    for (at, _) in clean.match_indices("Color32::") {
        let rest = &clean[at + "Color32::".len()..];
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        let named = name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if !name.is_empty() && (name.starts_with("from_") || named) {
            hits.push(line_of(&clean, at));
        }
    }
    hits.sort_unstable();
    hits.dedup();
    hits
}

fn has_px(line: &str) -> bool {
    line.match_indices("px")
        .any(|(at, _)| line[..at].ends_with(|c: char| c.is_ascii_digit()))
}

fn has_hex_color(line: &str) -> bool {
    let bytes = line.as_bytes();
    line.match_indices('#').any(|(at, _)| {
        if at > 0 && (is_ident(bytes[at - 1]) || bytes[at - 1] == b'&') {
            return false;
        }
        let len = bytes[at + 1..]
            .iter()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        let next = bytes.get(at + 1 + len).copied().unwrap_or(b' ');
        [3, 4, 6, 8].contains(&len) && !is_ident(next) && next != b'-'
    })
}

fn has_color_function(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    ["rgb(", "rgba(", "hsl(", "hsla("].iter().any(|f| {
        lower
            .match_indices(f)
            .any(|(at, _)| at == 0 || !is_ident(bytes[at - 1]))
    })
}

/// Each line of web source with a px size or a color literal. `@media` lines may use px,
/// because CSS variables do not work in media conditions.
fn web_hits(src: &str) -> Vec<usize> {
    src.lines()
        .enumerate()
        .filter(|(_, line)| !line.contains("@media"))
        .filter(|(_, line)| has_px(line) || has_hex_color(line) || has_color_function(line))
        .map(|(i, _)| i + 1)
        .collect()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn ui_sources_take_every_design_value_from_the_token_table() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ui = root.join("src/ui");
    let mut files = Vec::new();
    rust_files(&ui, &mut files);
    files.retain(|f| {
        let relative = f.strip_prefix(&ui).unwrap().to_string_lossy().into_owned();
        !RUST_EXEMPT.contains(&relative.as_str())
    });
    files.sort();
    assert!(files.len() > 10, "src/ui was not found");
    let mut report = Vec::new();
    for file in &files {
        let src = std::fs::read_to_string(file).unwrap();
        let shown = file.strip_prefix(root).unwrap().display();
        report.extend(
            rust_hits(&src)
                .into_iter()
                .map(|line| format!("{shown}:{line}")),
        );
    }
    for file in WEB_FILES {
        let src = std::fs::read_to_string(root.join(file)).unwrap();
        report.extend(
            web_hits(&src)
                .into_iter()
                .map(|line| format!("{file}:{line}")),
        );
    }
    assert!(
        report.is_empty(),
        "{} literal design values; use src/design.rs tokens:\n{}",
        report.len(),
        report.join("\n")
    );
}

#[test]
fn web_page_takes_its_css_variables_from_the_token_table() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let app = std::fs::read_to_string(root.join("src/web/app.html")).unwrap();
    assert!(
        app.contains("/*TOKENS*/"),
        "app.html has no /*TOKENS*/ marker"
    );
    assert!(
        !app.contains(":root"),
        "app.html has a hand-written :root block"
    );
    assert!(
        !app.contains("[data-theme="),
        "app.html has a hand-written theme block"
    );
}

#[test]
fn rust_matcher_rejects_each_banned_form_and_allows_tokens() {
    let banned = [
        "ui.add_space(6.0);",
        "ui.add_space(-4.0);",
        "edit.desired_width(110.0)",
        "area.max_height(320.0)",
        "egui::vec2(8.0, space::SM)",
        "Margin::same(8)",
        "egui::Margin::symmetric(space::MD as i8, 6)",
        "CornerRadius::same(6)",
        "Stroke::new(1.0, p.border)",
        "RichText::new(\"x\").size(15.0)",
        "egui::FontId::monospace(9.5)",
        "painter.circle_filled(center, 3.0, color)",
        "egui::Grid::new(\"g\").spacing([8.0, 4.0])",
        "frame.stroke((1.0, p.border))",
        "Color32::from_rgb(1, 2, 3)",
        "egui::Color32::from_black_alpha(90)",
        "Color32::WHITE",
        "Stroke::new(\n    1.5,\n    p.accent,\n)",
        "egui::ComboBox::from_id_salt(\"c\").width(170.0)",
        "panel.size_range(175.0..=width)",
        "rect.shrink2(Vec2::new(52.0, h))",
    ];
    for src in banned {
        assert_eq!(rust_hits(src), vec![1], "not reported: {src}");
    }
    let allowed = [
        "ui.add_space(space::MD);",
        "Stroke::new(stroke::THIN, p.border)",
        "egui::vec2(rect.width() * 0.5, space::SM)",
        "painter.circle_filled(center, radius + 2.0, color)",
        "let c: Color32 = p.text;",
        "ui.label(\"vec2(1.0, 2.0) Stroke::new(1.0)\")",
        "// ui.add_space(6.0);",
        "egui::TextEdit::singleline(v).desired_rows(4)",
        "ui.columns(3, |c| {})",
        "ui.set_size_hint(4.0)",
        "area.max_height((height - 280.0).clamp(200.0, 460.0))",
        "panel.size_range(field::LG..=field::XXL)",
        "let w = rect.width();",
    ];
    for src in allowed {
        assert!(rust_hits(src).is_empty(), "reported: {src}");
    }
    assert_eq!(rust_hits("ok();\nui.add_space(4.0);"), vec![2]);
}

#[test]
fn web_matcher_rejects_each_banned_form_and_allows_tokens() {
    let banned = [
        ".a{padding:4px 8px}",
        ".a{font-size:11.5px}",
        "<span style=\"margin-left:4px\">",
        ".a{color:#fff}",
        ".a{color:#0b0d0e}",
        ".a{color:#0b0d0e80}",
        "const colors = ['#34d399'];",
        ".a{background:rgba(0,0,0,.72)}",
        ".a{color:RGB(1,2,3)}",
        ".a{color:hsl(10,20%,30%)}",
    ];
    for src in banned {
        assert_eq!(web_hits(src), vec![1], "not reported: {src}");
    }
    let allowed = [
        ".a{padding:var(--space-sm) var(--space-md)}",
        "@media(max-width:1100px){.main{grid-template-columns:1fr}}",
        "el.style.width = `${pct}%`;",
        "<span>&#9679;</span>",
        "$('#lt-guide').focus()",
        "location.hash = '#abc-def'",
        ".a{background:color-mix(in srgb,var(--shadow) 72%,transparent)}",
        "const x = 36 + 440 * n;",
    ];
    for src in allowed {
        assert!(web_hits(src).is_empty(), "reported: {src}");
    }
}
