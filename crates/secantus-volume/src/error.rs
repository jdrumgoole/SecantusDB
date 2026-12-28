//! What can go wrong with a volume.

use std::fmt;

#[derive(Debug, Clone)]
pub enum Error {
    /// The object store could not be reached, or refused.
    Store(String),
    /// Bytes that are not what this crate wrote.
    Corrupt(String),
    /// Another writer owns the volume: it wrote the segment this one was
    /// about to. Nothing this writer acknowledged is lost, and it can
    /// acknowledge nothing more.
    Fenced { segment: u64 },
    /// No such volume, file or moment.
    NotFound(String),
    /// The local cache failed.
    Io(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Store(m) => write!(f, "object store: {m}"),
            Error::Corrupt(m) => write!(f, "corrupt volume: {m}"),
            Error::Fenced { segment } => write!(
                f,
                "fenced: another writer wrote segment {segment} of this volume"
            ),
            Error::NotFound(m) => write!(f, "not found: {m}"),
            Error::Io(m) => write!(f, "volume cache: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}
