/// The release alone, for a place that is too narrow for [`VERSION`].
pub const RELEASE: &str = concat!("FIXTester ", env!("CARGO_PKG_VERSION"));

/// The release and the git commit of this build. `build.rs` finds the commit.
pub const VERSION: &str = concat!(
    "FIXTester ",
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("FIXTESTER_COMMIT"),
    ")"
);

/// What the app is for, in the Help of each UI.
pub const ABOUT: &str = "Tests an OMS or a counterparty over FIX 4.2, 4.3 and 4.4.";

pub(crate) fn log_event(message: std::fmt::Arguments<'_>) {
    use std::io::{IsTerminal, Write};
    let stderr = std::io::stderr();
    if !stderr.is_terminal() {
        let _ = writeln!(stderr.lock(), "{message}");
    }
}

pub mod counterparty;
pub mod design;
pub mod dialect;
pub mod engine;
pub mod load;
pub mod model;
pub mod status;
pub mod store;
pub mod transport;
#[cfg(feature = "tui")]
pub mod tui;
#[cfg(feature = "web")]
pub mod web;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("Network or file error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Database error: {0}")]
    Database(#[from] rusqlite::Error),
}

pub fn invalid(text: impl Into<String>) -> Error {
    Error::Invalid(text.into())
}
