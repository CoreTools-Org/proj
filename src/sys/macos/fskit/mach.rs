// raw mach ipc for the native fskit handshake: check a service in, accept one hello from the module, hand it one end of a socketpair

use std::{
    ffi::{CString, c_char, c_int},
    io,
    mem::offset_of,
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

type Port = u32;
type Kern = i32;

const PORT_NULL: Port = 0;
const KERN_SUCCESS: Kern = 0;
const MACH_SEND_MSG: i32 = 0x1;
const MACH_RCV_MSG: i32 = 0x2;
const MACH_SEND_TIMEOUT: i32 = 0x10;
const MACH_RCV_TIMEOUT: i32 = 0x100;
// MACH_RCV_TRAILER_TYPE(FORMAT_0) | MACH_RCV_TRAILER_ELEMENTS(AUDIT)
const RCV_AUDIT_TRAILER: i32 = 3 << 24;
const MACH_RCV_TIMED_OUT: Kern = 0x1000_4003;
const MACH_RCV_TOO_LARGE: Kern = 0x1000_4004;

const MOVE_SEND: u32 = 17;
const MOVE_SEND_ONCE: u32 = 18;
const MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const PORT_DESCRIPTOR: u32 = 0;

pub const HELLO_ID: i32 = 0x7072_6f6a;
pub const HELLO_REPLY_ID: i32 = 0x7072_6f6b;

const AUDIT_TRAILER_LEN: usize = 52;
const AUDIT_EUID_AT: usize = 24;
const RECV_LEN: usize = 256;
const POLL: Duration = Duration::from_millis(200);
const SEND_TIMEOUT_MS: u32 = 5_000;
const SOCKET_BUFFER: usize = 1 << 20;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MsgHeader {
    bits: u32,
    size: u32,
    remote: Port,
    local: Port,
    voucher: Port,
    id: i32,
}

// pad2:16, disposition:8, type:8 packed in one word
#[repr(C)]
struct PortDescriptor {
    name: Port,
    pad1: u32,
    flags: u32,
}

#[repr(C)]
struct HelloReply {
    header: MsgHeader,
    descriptor_count: u32,
    descriptor: PortDescriptor,
}

const _: () = assert!(size_of::<MsgHeader>() == 24);
const _: () = assert!(offset_of!(MsgHeader, remote) == 8);
const _: () = assert!(offset_of!(MsgHeader, id) == 20);
const _: () = assert!(size_of::<PortDescriptor>() == 12);
const _: () = assert!(size_of::<HelloReply>() == 40);
const _: () = assert!(size_of::<HelloReply>() <= RECV_LEN);

#[repr(C, align(8))]
struct RecvBuf {
    bytes: [u8; RECV_LEN],
}

impl RecvBuf {
    fn new() -> Self {
        RecvBuf {
            bytes: [0; RECV_LEN],
        }
    }

    fn header(&mut self) -> *mut MsgHeader {
        self.bytes.as_mut_ptr().cast()
    }
}

unsafe extern "C" {
    #[link_name = "mach_task_self_"]
    static TASK_SELF: Port;
    #[link_name = "bootstrap_port"]
    static BOOTSTRAP_PORT: Port;
    fn bootstrap_check_in(bp: Port, name: *const c_char, port: *mut Port) -> Kern;
    fn mach_msg(
        msg: *mut MsgHeader,
        option: i32,
        send_size: u32,
        rcv_size: u32,
        rcv_name: Port,
        timeout: u32,
        notify: Port,
    ) -> Kern;
    fn mach_msg_destroy(msg: *mut MsgHeader);
    fn mach_port_destruct(task: Port, name: Port, srdelta: i32, guard: u64) -> Kern;
    fn mach_port_deallocate(task: Port, name: Port) -> Kern;
    fn fileport_makeport(fd: c_int, port: *mut Port) -> c_int;
}

fn task_self() -> Port {
    // safety: the task port is initialised by libSystem before main and never changes.
    unsafe { TASK_SELF }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hello {
    pub reply: Port,
    pub disposition: u32,
    pub euid: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    Short,
    NotHello,
    NoReplyPort,
    NoAudit,
}

fn word(buf: &[u8], at: usize) -> Option<u32> {
    let b = buf.get(at..at.checked_add(4)?)?;
    <[u8; 4]>::try_from(b).ok().map(u32::from_ne_bytes)
}

// a hello is a bare header carrying a reply right, followed by the audit trailer the kernel appends
pub fn parse_hello(buf: &[u8]) -> Result<Hello, Reject> {
    let w = |at: usize| word(buf, at).ok_or(Reject::Short);
    let bits = w(0)?;
    let size = w(4)?;
    let reply = w(offset_of!(MsgHeader, remote))?;
    let id = w(offset_of!(MsgHeader, id))? as i32;
    if bits & MSGH_BITS_COMPLEX != 0 || size as usize != size_of::<MsgHeader>() || id != HELLO_ID {
        return Err(Reject::NotHello);
    }
    let disposition = bits & 0x1f;
    if reply == PORT_NULL || !matches!(disposition, MOVE_SEND | MOVE_SEND_ONCE) {
        return Err(Reject::NoReplyPort);
    }
    let trailer = (size as usize + 3) & !3;
    if w(trailer)? != 0 || (w(trailer + 4)? as usize) < AUDIT_TRAILER_LEN {
        return Err(Reject::NoAudit);
    }
    Ok(Hello {
        reply,
        disposition,
        euid: w(trailer + AUDIT_EUID_AT)?,
    })
}

// the receive right of a dynamically named service; dropped, it stops the service
pub struct Listener {
    port: Port,
}

impl Listener {
    pub fn check_in(service: &str) -> io::Result<Listener> {
        let name = CString::new(service)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "service name has a nul"))?;
        let mut port = PORT_NULL;
        // safety: the bootstrap port is initialised by libSystem before main, name is nul-terminated and port is a valid out pointer.
        let kr = unsafe { bootstrap_check_in(BOOTSTRAP_PORT, name.as_ptr(), &mut port) };
        if kr != KERN_SUCCESS {
            return Err(io::Error::other(format!(
                "bootstrap_check_in refused {service} (kern_return {kr})"
            )));
        }
        Ok(Listener { port })
    }

    fn destroy(&mut self) {
        if self.port != PORT_NULL {
            // safety: port is the receive right this value owns and it is destroyed once.
            unsafe { mach_port_destruct(task_self(), self.port, 0, 0) };
            self.port = PORT_NULL;
        }
    }

    // waits for one hello from this user, answers it with one end of a fresh socketpair and stops serving the port
    pub fn accept(
        mut self,
        deadline: Instant,
        cancel: &AtomicBool,
        euid: u32,
    ) -> io::Result<UnixStream> {
        let mut buf = RecvBuf::new();
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "the mount ended before the module connected",
                ));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the proj file system module never connected",
                ));
            }
            let wait = (deadline - now).min(POLL);
            let ms = u32::try_from(wait.as_millis()).unwrap_or(1).max(1);
            buf.bytes.fill(0);
            // safety: buf is writable, aligned and RECV_LEN bytes long, and port is the receive right this value owns.
            let kr = unsafe {
                mach_msg(
                    buf.header(),
                    MACH_RCV_MSG | MACH_RCV_TIMEOUT | RCV_AUDIT_TRAILER,
                    0,
                    RECV_LEN as u32,
                    self.port,
                    ms,
                    PORT_NULL,
                )
            };
            match kr {
                KERN_SUCCESS => match parse_hello(&buf.bytes) {
                    Ok(h) if h.euid == euid => return self.answer(h),
                    // safety: the buffer holds the message just received, whose rights are released here.
                    _ => unsafe { mach_msg_destroy(buf.header()) },
                },
                MACH_RCV_TIMED_OUT | MACH_RCV_TOO_LARGE => {}
                other => {
                    return Err(io::Error::other(format!(
                        "waiting for the module failed (mach_msg {other:#x})"
                    )));
                }
            }
        }
    }

    fn answer(&mut self, hello: Hello) -> io::Result<UnixStream> {
        let (ours, peer) = UnixStream::pair()?;
        for s in [&ours, &peer] {
            let sock = socket2::SockRef::from(s);
            let _ = sock.set_send_buffer_size(SOCKET_BUFFER);
            let _ = sock.set_recv_buffer_size(SOCKET_BUFFER);
        }
        let mut fp = PORT_NULL;
        // safety: peer is an open descriptor and fp a valid out pointer; the port keeps its own reference to the socket.
        if unsafe { fileport_makeport(peer.as_raw_fd(), &mut fp) } != 0 {
            let err = io::Error::last_os_error();
            // safety: the hello's reply right is ours until a send consumes it; releasing a name the kernel already took only errors.
            unsafe { mach_port_deallocate(task_self(), hello.reply) };
            return Err(err);
        }
        let mut msg = HelloReply {
            header: MsgHeader {
                bits: MSGH_BITS_COMPLEX | hello.disposition,
                size: size_of::<HelloReply>() as u32,
                remote: hello.reply,
                local: PORT_NULL,
                voucher: PORT_NULL,
                id: HELLO_REPLY_ID,
            },
            descriptor_count: 1,
            descriptor: PortDescriptor {
                name: fp,
                pad1: 0,
                flags: (MOVE_SEND << 16) | (PORT_DESCRIPTOR << 24),
            },
        };
        // safety: msg is a complete complex message of size_of::<HelloReply>() bytes whose descriptor moves the fileport send right and whose header consumes the reply right.
        let kr = unsafe {
            mach_msg(
                (&raw mut msg).cast(),
                MACH_SEND_MSG | MACH_SEND_TIMEOUT,
                size_of::<HelloReply>() as u32,
                0,
                PORT_NULL,
                SEND_TIMEOUT_MS,
                PORT_NULL,
            )
        };
        if kr != KERN_SUCCESS {
            // safety: a send that failed leaves the fileport right with us; releasing a name the kernel already took only errors.
            unsafe {
                mach_port_deallocate(task_self(), fp);
                mach_port_deallocate(task_self(), hello.reply);
            }
            return Err(io::Error::other(format!(
                "answering the module failed (mach_msg {kr:#x})"
            )));
        }
        drop(peer);
        self.destroy();
        Ok(ours)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::fd::FromRawFd,
    };

    unsafe extern "C" {
        fn bootstrap_look_up(bp: Port, name: *const c_char, port: *mut Port) -> Kern;
        fn mach_port_allocate(task: Port, right: u32, name: *mut Port) -> Kern;
        fn fileport_makefd(port: Port) -> c_int;
    }

    const MAKE_SEND_ONCE: u32 = 21;
    const COPY_SEND: u32 = 19;

    fn put(buf: &mut [u8], at: usize, v: u32) {
        buf[at..at + 4].copy_from_slice(&v.to_ne_bytes());
    }

    fn hello_bytes(bits: u32, size: u32, reply: Port, id: i32, euid: u32) -> [u8; RECV_LEN] {
        let mut b = [0u8; RECV_LEN];
        put(&mut b, 0, bits);
        put(&mut b, 4, size);
        put(&mut b, 8, reply);
        put(&mut b, 20, id as u32);
        put(&mut b, 24 + 4, AUDIT_TRAILER_LEN as u32);
        put(&mut b, 24 + AUDIT_EUID_AT, euid);
        b
    }

    #[test]
    fn a_well_formed_hello_yields_its_reply_port_and_sender() {
        let b = hello_bytes(MOVE_SEND_ONCE, 24, 77, HELLO_ID, 501);
        assert_eq!(
            parse_hello(&b),
            Ok(Hello {
                reply: 77,
                disposition: MOVE_SEND_ONCE,
                euid: 501
            })
        );
    }

    #[test]
    fn anything_but_a_bare_hello_with_a_reply_port_is_rejected() {
        let ok = |bits, size, reply, id| hello_bytes(bits, size, reply, id, 1);
        assert_eq!(
            parse_hello(&ok(MOVE_SEND_ONCE | MSGH_BITS_COMPLEX, 24, 7, HELLO_ID)),
            Err(Reject::NotHello)
        );
        assert_eq!(
            parse_hello(&ok(MOVE_SEND_ONCE, 28, 7, HELLO_ID)),
            Err(Reject::NotHello)
        );
        assert_eq!(
            parse_hello(&ok(MOVE_SEND_ONCE, 24, 7, HELLO_ID + 1)),
            Err(Reject::NotHello)
        );
        assert_eq!(
            parse_hello(&ok(MOVE_SEND_ONCE, 24, PORT_NULL, HELLO_ID)),
            Err(Reject::NoReplyPort)
        );
        assert_eq!(
            parse_hello(&ok(MAKE_SEND_ONCE, 24, 7, HELLO_ID)),
            Err(Reject::NoReplyPort)
        );
        let mut no_trailer = ok(MOVE_SEND_ONCE, 24, 7, HELLO_ID);
        put(&mut no_trailer, 28, 8);
        assert_eq!(parse_hello(&no_trailer), Err(Reject::NoAudit));
        assert_eq!(parse_hello(&[0; 10]), Err(Reject::Short));
        assert_eq!(parse_hello(&[]), Err(Reject::Short));
    }

    #[test]
    fn the_wait_ends_at_its_deadline_or_when_cancelled() {
        let timeout = format!("H2X57PJPJ6.app.coretools.proj.mtest{}", std::process::id());
        let Ok(l) = Listener::check_in(&timeout) else {
            return;
        };
        let cancel = AtomicBool::new(false);
        let err = l
            .accept(
                Instant::now() + Duration::from_millis(300),
                &cancel,
                u32::MAX,
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let cancelled = format!(
            "H2X57PJPJ6.app.coretools.proj.mcancel{}",
            std::process::id()
        );
        let l = Listener::check_in(&cancelled).unwrap();
        cancel.store(true, Ordering::Release);
        let err = l
            .accept(Instant::now() + Duration::from_secs(30), &cancel, 0)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    }

    // a sandboxed runner may refuse dynamic service names, in which case there is nothing to exercise
    #[test]
    fn a_hello_over_the_bootstrap_namespace_is_answered_with_a_connected_socket() {
        let service = format!("H2X57PJPJ6.app.coretools.proj.mhello{}", std::process::id());
        let Ok(listener) = Listener::check_in(&service) else {
            return;
        };
        let euid = rustix::process::geteuid().as_raw();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let server = {
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                listener.accept(Instant::now() + Duration::from_secs(20), &cancel, euid)
            })
        };

        let name = CString::new(service).unwrap();
        let mut send_port = PORT_NULL;
        // safety: the bootstrap port is initialised before main, name is nul-terminated and send_port a valid out pointer.
        assert_eq!(
            unsafe { bootstrap_look_up(BOOTSTRAP_PORT, name.as_ptr(), &mut send_port) },
            KERN_SUCCESS
        );
        let mut reply_port = PORT_NULL;
        // safety: right 1 is MACH_PORT_RIGHT_RECEIVE and reply_port a valid out pointer.
        assert_eq!(
            unsafe { mach_port_allocate(task_self(), 1, &mut reply_port) },
            KERN_SUCCESS
        );
        let mut buf = RecvBuf::new();
        let hello = MsgHeader {
            bits: COPY_SEND | (MAKE_SEND_ONCE << 8),
            size: size_of::<MsgHeader>() as u32,
            remote: send_port,
            local: reply_port,
            voucher: PORT_NULL,
            id: HELLO_ID,
        };
        // safety: buf is aligned and larger than a header.
        unsafe { buf.header().write(hello) };
        // safety: buf holds a complete hello and has room for the reply; both ports are valid in this task.
        let kr = unsafe {
            mach_msg(
                buf.header(),
                MACH_SEND_MSG | MACH_RCV_MSG | MACH_RCV_TIMEOUT,
                size_of::<MsgHeader>() as u32,
                RECV_LEN as u32,
                reply_port,
                10_000,
                PORT_NULL,
            )
        };
        assert_eq!(kr, KERN_SUCCESS);
        let word = |at| word(&buf.bytes, at).unwrap();
        assert_ne!(word(0) & MSGH_BITS_COMPLEX, 0);
        assert_eq!(word(20) as i32, HELLO_REPLY_ID);
        assert_eq!(word(24), 1);
        let fileport = word(28);
        // safety: the descriptor carried a send right to a fileport.
        let fd = unsafe { fileport_makefd(fileport) };
        assert!(fd >= 0);
        // safety: fileport_makefd returned a descriptor this test owns.
        let mut theirs = unsafe { UnixStream::from_raw_fd(fd) };
        // safety: the fileport right came with the message and is released once.
        unsafe { mach_port_deallocate(task_self(), fileport) };

        let mut ours = server.join().unwrap().unwrap();
        theirs.write_all(b"ping").unwrap();
        let mut got = [0u8; 4];
        ours.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ping");
        ours.write_all(b"pong").unwrap();
        theirs.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"pong");
    }
}
