//! Records the git commit of the build for `VERSION`.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    output.status.success().then(|| text.trim().to_owned())
}

/// `None` with no git, and when this source is a copy inside some other repository.
fn commit() -> Option<String> {
    if git(&["rev-parse", "--show-prefix"])? != "crates/desktop/"
        || git(&["ls-files", "build.rs"])?.is_empty()
    {
        return None;
    }
    git(&["describe", "--always", "--dirty", "--exclude=*"])
}

fn main() {
    // A container build has no git, so its caller passes the commit.
    let passed = std::env::var("FIXTESTER_COMMIT").ok();
    let commit = passed
        .filter(|commit| !commit.is_empty())
        .or_else(commit)
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=FIXTESTER_COMMIT={commit}");
    println!("cargo:rerun-if-env-changed=FIXTESTER_COMMIT");
    // The reflog changes with each commit and checkout. The sources can make the tree dirty.
    // Cargo runs this script on every build when a path is missing.
    if let Some(log) = git(&["rev-parse", "--git-path", "logs/HEAD"]) {
        println!("cargo:rerun-if-changed={log}");
    }
    for path in [
        "Cargo.toml",
        "src",
        "../fix-codec",
        "../fix-dict",
        "../fix-session",
        "../../Cargo.toml",
        "../../Cargo.lock",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
}
