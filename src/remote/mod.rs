// remote exec, the machines of a project and shared storage, as the cli asks for them: `ops` runs inside the
// session process behind the control socket, `cmd` is the cli side, `place` picks a machine for `--on auto`;
// `fleet`, `console` and `policy` are what the console shows, asks and changes through the same ops
pub mod cloud;
pub mod cmd;
pub mod console;
pub mod fleet;
pub mod ops;
pub mod place;
pub mod policy;

use crate::output::remote::Event;
use crate::peer::PeerError;
use std::{fmt, io};

// a failure with the `code` of the json error events
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpErr {
    pub code: &'static str,
    pub message: String,
}

impl OpErr {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new("usage", message)
    }

    pub fn event(&self) -> Event {
        Event::error(self.code, self.message.clone())
    }
}

impl fmt::Display for OpErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<PeerError> for OpErr {
    fn from(e: PeerError) -> Self {
        Self::new(e.code(), e.to_string())
    }
}

pub fn io_err(e: &io::Error) -> OpErr {
    let code = match e.kind() {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "denied",
        io::ErrorKind::AlreadyExists => "exists",
        io::ErrorKind::InvalidInput => "usage",
        io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::TimedOut => "offline",
        _ => "io",
    };
    let mut message = e.to_string();
    if code == "exists" {
        message.push_str("; pass --to PATH --force to replace it");
    }
    OpErr::new(code, message)
}

pub fn job_hex(job: u64) -> String {
    format!("{job:016x}")
}
