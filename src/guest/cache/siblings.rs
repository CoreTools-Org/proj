// the other sessions of one host on this device: what they hold already need not be downloaded again, and the
// cache cap of a session is for all of them together
use super::{hex, hex_str, lock};
use crate::guest::wipe::{SLOTS_MAX, slot_host, slot_name};
use crate::proto::Hash32;
use crate::sys::{
    self,
    fd::{AsFd, OwnedFd},
    fs::{Mode, OFlags},
};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

const LOOK_EVERY: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Seen {
    at: Option<Instant>,
    dirs: Vec<PathBuf>,
    grown: bool,
}

pub(super) struct Siblings {
    // where every other slot of the host would be; empty for a cache that is in no slot
    places: Vec<PathBuf>,
    seen: Mutex<Seen>,
}

impl Siblings {
    pub(super) fn of(dir: &Path) -> Self {
        let slot = dir.file_name().and_then(|n| n.to_str());
        let places = match (slot, slot.and_then(slot_host), dir.parent()) {
            (Some(own), Some(fpr), Some(root)) => (1..=SLOTS_MAX)
                .map(|n| slot_name(fpr, n))
                .filter(|n| n != own)
                .map(|n| root.join(n))
                .collect(),
            _ => Vec::new(),
        };
        Self {
            places,
            seen: Mutex::default(),
        }
    }

    fn look<T>(&self, f: impl FnOnce(&mut Seen) -> T) -> T {
        let mut s = lock(&self.seen);
        if s.at.is_none_or(|t| t.elapsed() >= LOOK_EVERY) {
            let dirs: Vec<PathBuf> = self.places.iter().filter(|p| p.is_dir()).cloned().collect();
            s.grown |= dirs.len() > s.dirs.len();
            s.dirs = dirs;
            s.at = Some(Instant::now());
        }
        f(&mut s)
    }

    pub(super) fn count(&self) -> u64 {
        self.look(|s| s.dirs.len() as u64)
    }

    // true once after another session joined, when this one's share of the cap got smaller
    pub(super) fn joined(&self) -> bool {
        self.look(|s| std::mem::take(&mut s.grown))
    }

    // a file of this name and size another slot has; its bytes are unchecked and may still be arriving
    pub(super) fn find(&self, h: &Hash32, size: u64) -> Option<OwnedFd> {
        let dirs = self.look(|s| s.dirs.clone());
        let name = hex(h);
        let name = hex_str(&name);
        dirs.iter().find_map(|d| {
            let at = d.join("blobs").join(name.get(..2)?).join(name);
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = sys::fs::open(at.as_path(), flags, Mode::empty()).ok()?;
            let st = sys::stat_key(fd.as_fd()).ok()?;
            (st.size == size).then_some(fd)
        })
    }
}
