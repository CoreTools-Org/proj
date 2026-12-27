// in-process stream pairs and the per-user control socket
use std::{
    fs::{File, OpenOptions, TryLockError},
    io,
    path::Path,
};

// held for as long as a session serves a control socket, so two launches cannot both take a stale one over
pub struct Claim {
    #[cfg(unix)]
    at: std::path::PathBuf,
    file: File,
}

impl Claim {
    // None while someone else holds the socket
    pub fn take(sock: &Path) -> io::Result<Option<Self>> {
        let at = sock.with_extension("lock");
        loop {
            let mut o = OpenOptions::new();
            o.read(true).write(true).create(true).truncate(false);
            let file = crate::sys::private_mode(&mut o).open(&at)?;
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e),
            }
            // a holder removes the file as it lets go, and a lock on a removed file holds nothing
            if still_at(&file, &at) {
                return Ok(Some(Self {
                    #[cfg(unix)]
                    at,
                    file,
                }));
            }
        }
    }
}

// whether a running process serves the socket, without a connection that a suspended one would leave waiting
pub fn is_held(sock: &Path) -> bool {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .open(sock.with_extension("lock"))
    else {
        return false;
    };
    matches!(file.try_lock(), Err(TryLockError::WouldBlock))
}

impl Drop for Claim {
    fn drop(&mut self) {
        // windows refuses nothing by leaving it, and cannot tell a replaced file apart
        #[cfg(unix)]
        if still_at(&self.file, &self.at) {
            let _ = std::fs::remove_file(&self.at);
        }
        let _ = self.file.unlock();
    }
}

#[cfg(unix)]
fn still_at(file: &File, at: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::symlink_metadata(at)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

#[cfg(windows)]
fn still_at(_: &File, _: &Path) -> bool {
    true
}

// tells a socket file from another put at the same path; windows has no such number
pub fn identity(p: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(p)
            .ok()
            .map(|m| (m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        let _ = p;
        None
    }
}

#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub use win::*;

#[cfg(unix)]
mod unix {
    use super::{Path, io};
    use std::os::unix::{fs::FileTypeExt, net::UnixStream};

    pub type PairStream = UnixStream;
    pub type AsyncPair = tokio::net::UnixStream;
    pub type AsyncPairRead = tokio::net::unix::OwnedReadHalf;
    pub type AsyncPairWrite = tokio::net::unix::OwnedWriteHalf;
    pub type CtlStream = UnixStream;
    pub type CtlListener = std::os::unix::net::UnixListener;

    pub fn pair() -> io::Result<(PairStream, PairStream)> {
        UnixStream::pair()
    }

    pub fn same_user(c: &CtlStream) -> io::Result<()> {
        use std::os::fd::AsFd;
        if crate::sys::peer_uid(c.as_fd())? != rustix::process::getuid().as_raw() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "control socket peer is a different user",
            ));
        }
        Ok(())
    }

    pub fn is_socket(p: &Path) -> io::Result<bool> {
        Ok(std::fs::symlink_metadata(p)?.file_type().is_socket())
    }

    pub fn bind(p: &Path) -> io::Result<CtlListener> {
        use std::os::unix::fs::PermissionsExt;
        let l = CtlListener::bind(p)?;
        if let Err(e) = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)) {
            let _ = std::fs::remove_file(p);
            return Err(e);
        }
        Ok(l)
    }

    pub fn connect(p: &Path) -> io::Result<CtlStream> {
        UnixStream::connect(p)
    }

    // the same, refused instead of waiting when too many already wait at a process that takes none
    pub fn connect_now(p: &Path) -> io::Result<CtlStream> {
        let s = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        s.set_nonblocking(true)?;
        s.connect(&socket2::SockAddr::unix(p)?)?;
        s.set_nonblocking(false)?;
        Ok(std::os::fd::OwnedFd::from(s).into())
    }

    // wakes a thread blocked reading it
    pub fn stop_reading(c: &CtlStream) {
        let _ = c.shutdown(std::net::Shutdown::Read);
    }

    // ends the connection both ways and wakes any thread blocked reading or writing it
    pub fn hang_up(c: &CtlStream) {
        // macos does not end the writing when the reading has ended before
        if c.shutdown(std::net::Shutdown::Both).is_err() {
            let _ = c.shutdown(std::net::Shutdown::Write);
        }
    }

    // ends a connection whose last line is written and that nobody reads any more
    pub fn finish(c: &CtlStream, _grace: std::time::Duration) {
        hang_up(c);
    }
}

#[cfg(windows)]
mod win {
    use super::{Path, io};
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
        os::windows::io::{AsRawSocket, FromRawHandle, OwnedHandle},
        ptr::null_mut,
        time::Duration,
    };
    use windows_sys::Win32::{
        Foundation::HANDLE,
        Networking::WinSock::{SIO_AF_UNIX_GETPEERPID, SOCKET, SOCKET_ERROR, WSAIoctl},
        Security::{EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser},
        System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };

    // windows has no socketpair: a loopback connection whose accepted peer is checked to be our own connect
    pub type PairStream = TcpStream;
    pub type AsyncPair = tokio::net::TcpStream;
    pub type AsyncPairRead = tokio::net::tcp::OwnedReadHalf;
    pub type AsyncPairWrite = tokio::net::tcp::OwnedWriteHalf;

    pub fn pair() -> io::Result<(PairStream, PairStream)> {
        let s = Socket::new(Domain::IPV4, Type::STREAM, None)?;
        exclusive(&s)?;
        s.bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))))?;
        s.listen(1)?;
        let l: TcpListener = s.into();
        let a = TcpStream::connect(l.local_addr()?)?;
        let mine = a.local_addr()?;
        loop {
            let (b, peer) = l.accept()?;
            if peer == mine {
                a.set_nodelay(true)?;
                b.set_nodelay(true)?;
                return Ok((a, b));
            }
        }
    }

    // no other socket may bind the port while it is listening, so the connect cannot reach anyone else
    fn exclusive(s: &Socket) -> io::Result<()> {
        use windows_sys::Win32::Networking::WinSock::{
            SO_EXCLUSIVEADDRUSE, SOL_SOCKET, setsockopt,
        };
        let on: i32 = 1;
        // safety: the option value is a valid i32 for the call.
        let r = unsafe {
            setsockopt(
                s.as_raw_socket() as SOCKET,
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                (&raw const on).cast(),
                4,
            )
        };
        if r == SOCKET_ERROR {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub struct CtlStream(Socket);
    pub struct CtlListener(Socket);

    impl CtlStream {
        pub fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
            self.0.set_read_timeout(d)
        }
        pub fn set_write_timeout(&self, d: Option<Duration>) -> io::Result<()> {
            self.0.set_write_timeout(d)
        }
        pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
            self.0.shutdown(how)
        }
    }

    impl Read for &CtlStream {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            (&self.0).read(b)
        }
    }

    impl Write for &CtlStream {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            (&self.0).write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl CtlListener {
        pub fn incoming(&self) -> impl Iterator<Item = io::Result<CtlStream>> + '_ {
            std::iter::repeat_with(|| self.0.accept().map(|(s, _)| CtlStream(s)))
        }
    }

    pub fn bind(p: &Path) -> io::Result<CtlListener> {
        let s = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        s.bind(&SockAddr::unix(p)?)?;
        s.listen(16)?;
        Ok(CtlListener(s))
    }

    pub fn connect(p: &Path) -> io::Result<CtlStream> {
        let s = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        s.connect(&SockAddr::unix(p)?)?;
        Ok(CtlStream(s))
    }

    pub fn connect_now(p: &Path) -> io::Result<CtlStream> {
        connect(p)
    }

    // a shutdown does not wake a recv or send already blocked on another thread here, so those are
    // cancelled too; any call started after the shutdown fails at once. the other side can miss the end of a
    // connection that is being read here, so who needs it told stops the reading first
    pub fn hang_up(c: &CtlStream) {
        let _ = c.0.shutdown(Shutdown::Both);
        stop_reading(c);
    }

    // ends a connection whose last line is written and that nobody reads any more. closed over lines it was sent
    // and did not read, it would take the answer from a client that has yet to read it, so those are read out
    pub fn finish(c: &CtlStream, grace: Duration) {
        let _ = c.0.shutdown(Shutdown::Write);
        let until = std::time::Instant::now() + grace;
        let mut rest = [0; 4096];
        loop {
            let left = until.saturating_duration_since(std::time::Instant::now());
            // less than a millisecond would be taken for no limit at all
            if left < Duration::from_millis(1)
                || c.set_read_timeout(Some(left)).is_err()
                || !matches!((&*c).read(&mut rest), Ok(1..))
            {
                break;
            }
        }
        hang_up(c);
    }

    // cancels what is blocked right now. a call that comes after it blocks again
    pub fn stop_reading(c: &CtlStream) {
        // safety: the socket is open for as long as `c` is borrowed and no overlapped struct is named.
        unsafe {
            windows_sys::Win32::System::IO::CancelIoEx(
                c.0.as_raw_socket() as HANDLE,
                std::ptr::null(),
            );
        }
    }

    pub fn is_socket(p: &Path) -> io::Result<bool> {
        use crate::sys::windows::fs as wfs;
        let f = std::fs::OpenOptions::new()
            .access_mode(windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES)
            .custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT
                    | windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
            )
            .open(p)?;
        use std::os::windows::fs::OpenOptionsExt as _;
        let (attrs, tag) = wfs::attr_tag(crate::sys::fd::AsFd::as_fd(&f))?;
        Ok(wfs::mode_of(attrs, tag, None) & crate::sys::S_IFMT == wfs::S_IFSOCK)
    }

    fn token_user(process: HANDLE) -> io::Result<Vec<u64>> {
        let mut tok: HANDLE = null_mut();
        // safety: process is a live process handle and tok is valid for writes.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut tok) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // safety: tok is a fresh handle owned here.
        let _tok = unsafe { OwnedHandle::from_raw_handle(tok as _) };
        let mut buf = vec![0u64; 64];
        let mut n = 0u32;
        // safety: buf is writable for its length.
        if unsafe {
            GetTokenInformation(
                tok,
                TokenUser,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut n,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(buf)
    }

    // the peer's process id from the socket, then its token's user compared with ours
    pub fn same_user(c: &CtlStream) -> io::Result<()> {
        let mut pid: u32 = 0;
        let mut n = 0u32;
        // safety: pid is valid for a four-byte write and no overlapped io is used.
        let r = unsafe {
            WSAIoctl(
                c.0.as_raw_socket() as SOCKET,
                SIO_AF_UNIX_GETPEERPID,
                std::ptr::null(),
                0,
                (&raw mut pid).cast(),
                4,
                &mut n,
                null_mut(),
                None,
            )
        };
        if r == SOCKET_ERROR {
            return Err(io::Error::last_os_error());
        }
        // safety: the handle is opened for this check and closed by its owner.
        let ph = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if ph.is_null() {
            return Err(io::Error::last_os_error());
        }
        // safety: ph is a fresh handle owned here.
        let _ph = unsafe { OwnedHandle::from_raw_handle(ph as _) };
        // safety: the pseudo handle names this process.
        let mine = token_user(unsafe { GetCurrentProcess() })?;
        let theirs = token_user(ph)?;
        // safety: both buffers hold a TOKEN_USER whose sid points into the same buffer.
        let same = unsafe {
            EqualSid(
                (*mine.as_ptr().cast::<TOKEN_USER>()).User.Sid,
                (*theirs.as_ptr().cast::<TOKEN_USER>()).User.Sid,
            ) != 0
        };
        if !same {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "control socket peer is a different user",
            ));
        }
        Ok(())
    }
}
