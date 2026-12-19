//! Status labels and tones come only from `src/status.rs`: no frontend keeps its own map.
#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

/// Labels and helpers of the per-frontend maps that `src/status.rs` replaced.
const LEGACY: &[&str] = &[
    "\"SHRT-EX\"",
    "\"AS-DEF\"",
    "\"OPP\"",
    "\"SHORT\"",
    "\"ShortEx\"",
    "\"AsDefined\"",
    "\"PARTIAL\"",
    "\"PND CXL\"",
    "\"PND NEW\"",
    "\"PND RPL\"",
    "\"SENT\"",
    "\"INCOMING\"",
    "side_badge_label",
    "side_title_label",
    "phase_visuals",
    "phase.label()",
    "status_badge",
];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn desktop_tui_and_model_code_have_no_second_status_map() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    for dir in ["ui", "tui", "model", "engine", "web"] {
        sources(&src.join(dir), &mut files);
    }
    files.extend(["tui.rs", "engine.rs", "transport.rs"].map(|f| src.join(f)));
    let mut found = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for legacy in LEGACY {
            if text.contains(legacy) {
                found.push(format!("{}: {legacy}", file.display()));
            }
        }
    }
    assert!(found.is_empty(), "second status map:\n{}", found.join("\n"));
}

/// The TUI shows sides, order statuses, and session states through the shared functions.
#[test]
fn tui_calls_the_shared_status_functions() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let render = std::fs::read_to_string(src.join("tui/render.rs")).unwrap();
    for call in ["status::side(", "status::order_status(", ".state.status()"] {
        assert!(render.contains(call), "the TUI does not call {call}");
    }
}
