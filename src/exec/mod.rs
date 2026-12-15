pub mod audit;
pub mod env;
pub mod job;
pub mod pattern;
pub mod policy;
pub mod record;
pub mod ring;
pub mod spawn;

use std::{fmt, io};

// why the engine refused or failed a request; the peer node maps these onto its wire errors
#[derive(Debug)]
pub enum Error {
    Denied(String),
    Busy,
    NotFound,
    Limit(String),
    Unsupported(String),
    Invalid(String),
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denied(why) => write!(f, "denied: {why}"),
            Self::Busy => f.write_str("busy: the input buffer is full"),
            Self::NotFound => f.write_str("no such job"),
            Self::Limit(why) => write!(f, "limit reached: {why}"),
            Self::Unsupported(why) => write!(f, "unsupported: {why}"),
            Self::Invalid(why) => write!(f, "invalid request: {why}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::Unsupported => Self::Unsupported(e.to_string()),
            _ => Self::Io(e),
        }
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
