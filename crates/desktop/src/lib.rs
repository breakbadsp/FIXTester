pub const VERSION: &str = concat!("FIXTester ", env!("CARGO_PKG_VERSION"));

pub(crate) fn log_event(message: std::fmt::Arguments<'_>) {
    use std::io::{IsTerminal, Write};
    let stderr = std::io::stderr();
    if !stderr.is_terminal() {
        let _ = writeln!(stderr.lock(), "{message}");
    }
}

pub mod counterparty;
pub mod design;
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
