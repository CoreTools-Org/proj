// the only async runtime in the cli, started on first use so free p2p commands never pay for it

use std::{future::Future, io, sync::Mutex, thread};
use tokio::{
    runtime::{Builder, Handle},
    task::JoinHandle,
};

static HANDLE: Mutex<Option<Handle>> = Mutex::new(None);

fn start() -> io::Result<Handle> {
    // rustls needs a process default provider for the websocket and quic clients
    let _ = rustls::crypto::ring::default_provider().install_default();
    let rt = Builder::new_current_thread().enable_all().build()?;
    let handle = rt.handle().clone();
    thread::Builder::new()
        .name("proj-cloud".into())
        .spawn(move || rt.block_on(std::future::pending::<()>()))?;
    Ok(handle)
}

pub fn handle() -> io::Result<Handle> {
    let mut slot = HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = slot.as_ref() {
        return Ok(h.clone());
    }
    let h = start()?;
    *slot = Some(h.clone());
    Ok(h)
}

pub fn started() -> bool {
    HANDLE.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

pub fn spawn<F>(fut: F) -> io::Result<JoinHandle<F::Output>>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    Ok(handle()?.spawn(fut))
}

// blocks the calling thread; never call it from the proj-cloud thread itself
pub fn block_on<F: Future>(fut: F) -> io::Result<F::Output> {
    Ok(handle()?.block_on(fut))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn runtime_starts_lazily_and_runs_spawned_work_and_timers() {
        let jh = spawn(async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            7u32
        })
        .unwrap();
        assert!(started());
        let v = block_on(async { jh.await.unwrap() }).unwrap();
        assert_eq!(v, 7);
        let name = block_on(async {
            tokio::spawn(async { thread::current().name().map(str::to_owned) })
                .await
                .unwrap()
        })
        .unwrap();
        assert_eq!(name.as_deref(), Some("proj-cloud"));
    }
}
