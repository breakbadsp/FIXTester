pub const VERSION: &str = concat!("FIXTester ", env!("CARGO_PKG_VERSION"));

pub mod counterparty;
pub mod design;
pub mod engine;
pub mod load;
pub mod logging;
pub mod model;
pub mod status;
pub mod store;
pub mod transport;
#[cfg(feature = "tui")]
pub mod tui;
#[cfg(feature = "web")]
pub mod web;

/// The database file in the data directory.
pub const DATABASE: &str = "fixtester.sqlite3";

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("Network or file error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Database error: {0}")]
    Database(rusqlite::Error),
}

/// Each storage error passes here once, also when its caller drops it.
impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        if matches!(error, rusqlite::Error::QueryReturnedNoRows) {
            tracing::debug!(target: logging::STORAGE, "A requested row is not in the database");
        } else {
            tracing::error!(target: logging::STORAGE, "Database error: {error}");
        }
        Self::Database(error)
    }
}

pub fn invalid(text: impl Into<String>) -> Error {
    Error::Invalid(text.into())
}
