//! Every character of every string that the desktop UI can show has a glyph in the bundled
//! egui fonts. A missing glyph draws as an empty box.
#![cfg(feature = "gui")]
#![allow(clippy::unwrap_used, clippy::too_many_lines)]

use std::path::{Path, PathBuf};

/// Sources of UI text: the desktop UI and the model and status labels that it shows.
const ROOTS: &[&str] = &["ui", "model", "status.rs", "model.rs"];

/// Test code under `ui/`: it shows nothing.
const TESTS: &[&str] = &["ui/verification.rs"];

fn sources(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        for entry in std::fs::read_dir(path).unwrap() {
            sources(&entry.unwrap().path(), out);
        }
    } else if path.extension().is_some_and(|ext| ext == "rs") {
        out.push(path.to_owned());
    }
}

/// The string literals of Rust source `text`, and the char literals when `chars`, with
/// escapes decoded. Comments are skipped.
fn literals(text: &str, with_chars: bool) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        match chars[at] {
            '/' if chars.get(at + 1) == Some(&'/') => {
                while at < chars.len() && chars[at] != '\n' {
                    at += 1;
                }
            }
            '/' if chars.get(at + 1) == Some(&'*') => {
                at += 2;
                while at + 1 < chars.len() && !(chars[at] == '*' && chars[at + 1] == '/') {
                    at += 1;
                }
                at += 2;
            }
            'r' if matches!(chars.get(at + 1), Some('"' | '#'))
                && (at == 0 || !chars[at - 1].is_alphanumeric() && chars[at - 1] != '_') =>
            {
                let mut hashes = 0;
                at += 1;
                while chars.get(at) == Some(&'#') {
                    hashes += 1;
                    at += 1;
                }
                if chars.get(at) != Some(&'"') {
                    continue;
                }
                at += 1;
                let mut literal = String::new();
                while at < chars.len() {
                    if chars[at] == '"' && (0..hashes).all(|i| chars.get(at + 1 + i) == Some(&'#'))
                    {
                        at += 1 + hashes;
                        break;
                    }
                    literal.push(chars[at]);
                    at += 1;
                }
                out.push(literal);
            }
            '"' => {
                at += 1;
                let mut literal = String::new();
                while at < chars.len() && chars[at] != '"' {
                    if chars[at] == '\\' {
                        at += 1;
                        literal.extend(escape(&chars, &mut at));
                    } else {
                        literal.push(chars[at]);
                        at += 1;
                    }
                }
                at += 1;
                out.push(literal);
            }
            '\'' => {
                // A char literal, or a lifetime such as 'static.
                if chars.get(at + 1) == Some(&'\\') {
                    let mut next = at + 2;
                    let value = escape(&chars, &mut next);
                    if chars.get(next) == Some(&'\'') {
                        out.extend(value.filter(|_| with_chars).map(String::from));
                        at = next + 1;
                        continue;
                    }
                } else if chars.get(at + 2) == Some(&'\'') {
                    if with_chars {
                        out.push(chars[at + 1].to_string());
                    }
                    at += 3;
                    continue;
                }
                at += 1;
            }
            _ => at += 1,
        }
    }
    out
}

/// Decodes the escape after a backslash at `chars[*at]`; `None` for a line continuation.
fn escape(chars: &[char], at: &mut usize) -> Option<char> {
    let c = chars[*at];
    *at += 1;
    match c {
        'n' => Some('\n'),
        't' => Some('\t'),
        'r' => Some('\r'),
        '0' => Some('\0'),
        'x' => {
            let hex: String = chars[*at..*at + 2].iter().collect();
            *at += 2;
            char::from_u32(u32::from_str_radix(&hex, 16).unwrap())
        }
        'u' => {
            let end = chars[*at..].iter().position(|&c| c == '}').unwrap() + *at;
            let hex: String = chars[*at + 1..end].iter().collect();
            *at = end + 1;
            char::from_u32(u32::from_str_radix(&hex, 16).unwrap())
        }
        '\n' => {
            while chars.get(*at).is_some_and(|c| c.is_whitespace()) {
                *at += 1;
            }
            None
        }
        other => Some(other),
    }
}

#[test]
fn literal_scanner_reads_strings_chars_and_escapes() {
    let text = r##"let a = "x\u{26A1}y"; // "skip ▾"
        let b = 'z'; let c = '\u{2192}'; fn f<'a>() {} let d = r#"q"#; /* "→" */"##;
    assert_eq!(literals(text, true), ["x\u{26A1}y", "z", "\u{2192}", "q"]);
    assert_eq!(literals(text, false), ["x\u{26A1}y", "q"]);
}

#[test]
fn every_desktop_ui_string_has_a_glyph_in_the_egui_fonts() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    for root in ROOTS {
        sources(&src.join(root), &mut files);
    }
    // The app draws with egui's default fonts: it installs no font of its own.
    for file in &files {
        assert!(!std::fs::read_to_string(file).unwrap().contains("set_fonts"));
    }
    let context = egui::Context::default();
    let mut output = context.run_ui(egui::RawInput::default(), |_| {});
    output.textures_delta.clear();
    let families = [egui::FontFamily::Proportional, egui::FontFamily::Monospace];
    let mut missing = Vec::new();
    for file in &files {
        let name = file.strip_prefix(&src).unwrap();
        if TESTS.iter().any(|test| name == Path::new(test)) {
            continue;
        }
        // UI code shows char literals too; model code uses them to parse input.
        let text = std::fs::read_to_string(file).unwrap();
        for literal in literals(&text, name.starts_with("ui")) {
            for c in literal.chars().filter(|c| !c.is_control()) {
                let drawn = context.fonts_mut(|fonts| {
                    families
                        .iter()
                        .all(|family| fonts.has_glyph(&egui::FontId::new(12.0, family.clone()), c))
                });
                if !drawn {
                    let name = name.display();
                    missing.push(format!("{name}: U+{:04X} {c} in {literal:?}", c as u32));
                }
            }
        }
    }
    missing.sort();
    missing.dedup();
    assert!(missing.is_empty(), "no glyph:\n{}", missing.join("\n"));
}
