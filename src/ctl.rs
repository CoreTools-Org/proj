use crate::crypto::trust::check_private_dir;
use crate::sys::ipc::{self, CtlListener, CtlStream, same_user};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub const REQ_MAX: usize = 1_024;
pub const RESP_MAX: u64 = 1 << 20;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtlReq {
    Status,
    Forget(String),
}

fn selector_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= REQ_MAX - 16 && !s.chars().any(char::is_control)
}

impl CtlReq {
    fn encode(&self) -> io::Result<String> {
        match self {
            Self::Status => Ok("status\n".into()),
            Self::Forget(s) if selector_ok(s) => Ok(format!("forget {s}\n")),
            Self::Forget(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid forget selector",
            )),
        }
    }

    fn parse(line: &str) -> Option<Self> {
        let line = line.strip_suffix('\n')?;
        if line == "status" {
            return Some(Self::Status);
        }
        let sel = line.strip_prefix("forget ")?;
        selector_ok(sel).then(|| Self::Forget(sel.to_string()))
    }
}

pub type Handler = Box<dyn Fn(CtlReq) -> String + Send>;

pub struct CtlServer {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

// the first candidate that takes a socket wins; vm shared folders (virtiofs, 9p) refuse unix sockets
pub fn serve_first(paths: &[PathBuf], handler: Handler) -> io::Result<CtlServer> {
    let mut last = io::Error::new(io::ErrorKind::InvalidInput, "no control socket path");
    for path in paths {
        match listen(path) {
            Ok(l) => return spawn(path, l, handler),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AddrInUse | io::ErrorKind::AlreadyExists
                ) =>
            {
                return Err(e);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

pub fn serve(path: &Path, handler: Handler) -> io::Result<CtlServer> {
    let l = listen(path)?;
    spawn(path, l, handler)
}

fn listen(path: &Path) -> io::Result<CtlListener> {
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "control socket path has no parent",
        )
    })?;
    check_private_dir(dir)?;
    match ipc::is_socket(path) {
        Ok(true) => {
            if ipc::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another proj host is already running",
                ));
            }
            fs::remove_file(path)?;
        }
        Ok(false) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "control socket path exists and is not a socket",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    ipc::bind(path)
}

fn spawn(path: &Path, l: CtlListener, handler: Handler) -> io::Result<CtlServer> {
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let thread = thread::Builder::new()
        .name("proj-ctl".into())
        .spawn(move || serve_loop(l, handler, s))?;
    Ok(CtlServer {
        path: path.to_path_buf(),
        stop,
        thread: Some(thread),
    })
}

fn serve_loop(l: CtlListener, handler: Handler, stop: Arc<AtomicBool>) {
    for conn in l.incoming() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match conn {
            Ok(c) => {
                let _ = handle(c, &handler);
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn handle(c: CtlStream, handler: &Handler) -> io::Result<()> {
    same_user(&c)?;
    c.set_read_timeout(Some(IO_TIMEOUT))?;
    c.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut line = String::new();
    BufReader::new((&c).take(REQ_MAX as u64)).read_line(&mut line)?;
    let resp = match CtlReq::parse(&line) {
        Some(r) => handler(r),
        None => "error: unknown request\n".into(),
    };
    (&c).write_all(resp.as_bytes())?;
    c.shutdown(Shutdown::Write)
}

impl Drop for CtlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = ipc::connect(&self.path);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

pub fn request(path: &Path, req: &CtlReq) -> io::Result<String> {
    let line = req.encode()?;
    let c = ipc::connect(path)?;
    same_user(&c)?;
    c.set_read_timeout(Some(IO_TIMEOUT))?;
    c.set_write_timeout(Some(IO_TIMEOUT))?;
    (&c).write_all(line.as_bytes())?;
    c.shutdown(Shutdown::Write)?;
    let mut out = String::new();
    (&c).take(RESP_MAX).read_to_string(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_first_skips_a_dir_that_cannot_hold_the_socket() {
        let base = std::env::temp_dir().join(format!("proj-ctl-{}", std::process::id()));
        let good = base.join("run");
        crate::sys::private::create_dir(&good).unwrap();
        let bad = base.join("missing").join("t.sock");
        let ok = good.join("t.sock");
        let srv = serve_first(&[bad.clone(), ok.clone()], Box::new(|_| "pong\n".into())).unwrap();
        assert_eq!(request(&ok, &CtlReq::Status).unwrap(), "pong\n");
        assert!(!bad.exists());
        assert!(matches!(
            serve_first(std::slice::from_ref(&ok), Box::new(|_| String::new())).map(|_| ()),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse
        ));
        drop(srv);
        assert!(!ok.exists());
        let _ = fs::remove_dir_all(&base);
    }
}
