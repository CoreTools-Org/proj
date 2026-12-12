// console control events delivered as the signal numbers the rest of proj already handles
use crate::sys::{lock, sig};
use crossbeam_channel::{Receiver, Sender, unbounded};
use std::{
    io,
    sync::{Mutex, OnceLock},
    time::Duration,
};
use windows_sys::{
    Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
        SetConsoleCtrlHandler,
    },
    core::BOOL,
};

static TX: OnceLock<Sender<i32>> = OnceLock::new();
static RX: Mutex<Option<Receiver<i32>>> = Mutex::new(None);

// windows ends the process once a close, logoff or shutdown handler returns, so it waits for the shutdown it asked for
const CLOSE_GRACE: Duration = Duration::from_secs(4);

extern "system" fn on_ctrl(ev: u32) -> BOOL {
    let s = match ev {
        CTRL_C_EVENT => sig::INT,
        CTRL_BREAK_EVENT => sig::TERM,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => sig::HUP,
        _ => return 0,
    };
    let Some(tx) = TX.get() else { return 0 };
    if tx.send(s).is_err() {
        return 0;
    }
    if s == sig::HUP {
        std::thread::sleep(CLOSE_GRACE);
    }
    1
}

pub fn signals() -> io::Result<Receiver<i32>> {
    let mut slot = lock(&RX);
    if let Some(rx) = slot.as_ref() {
        return Ok(rx.clone());
    }
    let (tx, rx) = unbounded();
    let _ = TX.set(tx);
    // safety: the handler is a plain function that lives for the whole process.
    if unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    *slot = Some(rx.clone());
    Ok(rx)
}
