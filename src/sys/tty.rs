// a resize notice queued for this process's own terminal input, which wakes a blocked event read

#[cfg(unix)]
pub fn wake_input() {
    use rustix::process::{Signal, getpid, kill_process};
    let _ = kill_process(getpid(), Signal::WINCH);
}

#[cfg(windows)]
pub fn wake_input() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::HANDLE,
        System::Console::{
            COORD, INPUT_RECORD, INPUT_RECORD_0, WINDOW_BUFFER_SIZE_EVENT,
            WINDOW_BUFFER_SIZE_RECORD, WriteConsoleInputW,
        },
    };
    let Ok(conin) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("CONIN$")
    else {
        return;
    };
    let (w, h) = ratatui::crossterm::terminal::size().unwrap_or((0, 0));
    let rec = INPUT_RECORD {
        EventType: WINDOW_BUFFER_SIZE_EVENT as u16,
        Event: INPUT_RECORD_0 {
            WindowBufferSizeEvent: WINDOW_BUFFER_SIZE_RECORD {
                dwSize: COORD {
                    X: i16::try_from(w).unwrap_or(i16::MAX),
                    Y: i16::try_from(h).unwrap_or(i16::MAX),
                },
            },
        },
    };
    let mut n = 0u32;
    // safety: conin is the console input buffer and rec is one valid record.
    unsafe { WriteConsoleInputW(conin.as_raw_handle() as HANDLE, &rec, 1, &mut n) };
}
