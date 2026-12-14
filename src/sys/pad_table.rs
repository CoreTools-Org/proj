#![cfg_attr(not(windows), allow(dead_code))]
// the bookkeeping of a padded volume: its inode numbering, the table of attached projects and the folders its root lists
use std::{
    collections::BTreeMap,
    io,
    ops::Bound,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const SHIFT: u32 = 40;
pub const INNER_LIMIT: u64 = 1 << SHIFT;
const SLOT_LIMIT: u64 = 1 << (64 - SHIFT);
pub const ROOT: u64 = 1;
// leaves room for a uniqueness suffix under winfsp's 255-unit component limit
const NAME_UNITS: usize = 240;
const SETTLE_POLL: Duration = Duration::from_millis(5);
const FORBIDDEN: &str = "<>:\"/\\|?*";
const DEVICES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];

// slot 0 is the padded root itself, so a plain volume's inodes are their own outer numbers
pub fn outer(slot: u64, inner: u64) -> u64 {
    assert!(
        inner < INNER_LIMIT,
        "inode {inner} does not fit a padded slot"
    );
    assert!(slot < SLOT_LIMIT, "slot {slot} is out of range");
    (slot << SHIFT) | inner
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Root,
    Slot(u64, u64),
    Invalid,
}

pub fn route(ino: u64) -> Route {
    match (ino >> SHIFT, ino & (INNER_LIMIT - 1)) {
        (0, ROOT) => Route::Root,
        (0, _) | (_, 0) => Route::Invalid,
        (slot, inner) => Route::Slot(slot, inner),
    }
}

// how an operation naming two inodes may proceed
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pair {
    Root,
    Same(u64, u64, u64),
    Cross,
    Invalid,
}

pub fn pair(a: u64, b: u64) -> Pair {
    match (route(a), route(b)) {
        (Route::Invalid, _) | (_, Route::Invalid) => Pair::Invalid,
        (Route::Root, _) | (_, Route::Root) => Pair::Root,
        (Route::Slot(s, x), Route::Slot(t, y)) if s == t => Pair::Same(s, x, y),
        _ => Pair::Cross,
    }
}

// a listed entry's outer inode; the parent entry of a project's root is the padded root
pub fn listed(slot: u64, dir: u64, name: &str, ino: u64) -> u64 {
    if dir == ROOT && name == ".." {
        ROOT
    } else {
        outer(slot, ino)
    }
}

fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let up = stem.to_ascii_uppercase();
    if DEVICES.contains(&up.as_str()) {
        return true;
    }
    let mut cs = up.chars();
    let head: String = cs.by_ref().take(3).collect();
    let rest: Vec<char> = cs.collect();
    (head == "COM" || head == "LPT")
        && matches!(
            rest.as_slice(),
            ['0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}']
        )
}

// a project name as a folder windows accepts: no reserved characters, no trailing dot or space, no device name
pub fn folder_name(project: &str) -> String {
    let mut units = 0;
    let mut out: String = project
        .chars()
        .map(|c| {
            if c.is_control() || FORBIDDEN.contains(c) {
                '_'
            } else {
                c
            }
        })
        .take_while(|c| {
            units += c.len_utf16();
            units <= NAME_UNITS
        })
        .collect();
    let kept = out.trim_end_matches(['.', ' ']).len();
    let tail = out.len() - kept;
    out.truncate(kept);
    out.extend(std::iter::repeat_n('_', tail));
    if out.is_empty() {
        out.push('_');
    }
    if is_device(&out) {
        out.insert(0, '_');
    }
    out
}

// whether any character of the name stays itself in a folder name; one made of nothing else names no folder
pub fn names_a_folder(project: &str) -> bool {
    project
        .chars()
        .any(|c| !(c.is_control() || FORBIDDEN.contains(c) || matches!(c, '.' | ' ')))
}

// windows compares names by upper case, one character at a time
fn fold(name: &str) -> String {
    name.chars()
        .map(|c| {
            let mut up = c.to_uppercase();
            match (up.next(), up.next()) {
                (Some(u), None) => u,
                _ => c,
            }
        })
        .collect()
}

struct Entry<T> {
    folder: String,
    key: String,
    value: T,
}

// slot ids only go up, so an inode or listing offset from a detached project never names a newer one
pub struct Table<T> {
    next: u64,
    slots: BTreeMap<u64, Entry<T>>,
}

impl<T> Default for Table<T> {
    fn default() -> Self {
        Table {
            next: 1,
            slots: BTreeMap::new(),
        }
    }
}

impl<T> Table<T> {
    pub fn attach(&mut self, project: &str, value: T) -> io::Result<(u64, String)> {
        if self.next >= SLOT_LIMIT {
            return Err(io::Error::other("this volume has used every project slot"));
        }
        let base = folder_name(project);
        let mut folder = base.clone();
        let mut n = 2u64;
        while self.find(&folder).is_some() {
            folder = format!("{base}-{n}");
            n += 1;
        }
        let slot = self.next;
        self.next += 1;
        self.slots.insert(
            slot,
            Entry {
                key: fold(&folder),
                folder: folder.clone(),
                value,
            },
        );
        Ok((slot, folder))
    }

    pub fn detach(&mut self, slot: u64) -> Option<(String, T)> {
        self.slots.remove(&slot).map(|e| (e.folder, e.value))
    }

    pub fn get(&self, slot: u64) -> Option<&T> {
        self.slots.get(&slot).map(|e| &e.value)
    }

    pub fn find(&self, name: &str) -> Option<u64> {
        let key = fold(name);
        self.slots
            .iter()
            .find(|(_, e)| e.key == key)
            .map(|(s, _)| *s)
    }

    // the root listing resumes after the slot id it last delivered
    pub fn after(&self, offset: u64) -> impl Iterator<Item = (u64, &str, &T)> {
        self.slots
            .range((Bound::Excluded(offset), Bound::Unbounded))
            .map(|(s, e)| (*s, e.folder.as_str(), &e.value))
    }

    pub fn lowest(&self) -> Option<(u64, &T)> {
        self.slots.iter().next().map(|(s, e)| (*s, &e.value))
    }

    pub fn drain(&mut self) -> Vec<(u64, String, T)> {
        std::mem::take(&mut self.slots)
            .into_iter()
            .map(|(s, e)| (s, e.folder, e.value))
            .collect()
    }
}

// waits until no call holds another reference; false when the wait runs out first
pub fn settle<T: ?Sized>(held: &mut Arc<T>, wait: Duration) -> bool {
    let end = Instant::now() + wait;
    loop {
        if Arc::get_mut(held).is_some() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        thread::sleep(SETTLE_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outer_inodes_round_trip_through_their_route() {
        assert_eq!(outer(0, ROOT), ROOT);
        assert_eq!(route(ROOT), Route::Root);
        for (slot, inner) in [(1, 1), (1, 2), (7, INNER_LIMIT - 1), (SLOT_LIMIT - 1, 42)] {
            assert_eq!(route(outer(slot, inner)), Route::Slot(slot, inner));
        }
        assert_eq!(outer(3, 5), (3 << 40) | 5);
    }

    #[test]
    fn inodes_outside_any_slot_route_nowhere() {
        assert_eq!(route(0), Route::Invalid);
        assert_eq!(route(2), Route::Invalid);
        assert_eq!(route(INNER_LIMIT - 1), Route::Invalid);
        assert_eq!(route(5 << 40), Route::Invalid);
    }

    #[test]
    #[should_panic(expected = "does not fit")]
    fn an_inner_inode_past_the_slot_width_is_refused() {
        outer(1, INNER_LIMIT);
    }

    #[test]
    fn pairs_split_by_root_slot_and_validity() {
        let (a1, a2, b) = (outer(1, 2), outer(1, 9), outer(2, 2));
        assert_eq!(pair(a1, a2), Pair::Same(1, 2, 9));
        assert_eq!(pair(a1, b), Pair::Cross);
        assert_eq!(pair(ROOT, a1), Pair::Root);
        assert_eq!(pair(b, ROOT), Pair::Root);
        assert_eq!(pair(0, a1), Pair::Invalid);
        assert_eq!(pair(ROOT, 7), Pair::Invalid);
    }

    #[test]
    fn the_parent_entry_of_a_project_root_is_the_padded_root() {
        assert_eq!(listed(4, ROOT, "..", ROOT), ROOT);
        assert_eq!(listed(4, ROOT, ".", ROOT), outer(4, ROOT));
        assert_eq!(listed(4, 9, "..", ROOT), outer(4, ROOT));
        assert_eq!(listed(4, ROOT, "src", 12), outer(4, 12));
    }

    #[test]
    fn a_name_of_nothing_but_what_is_replaced_names_no_folder() {
        for bad in ["", ".", "..", " . ", "***", r"\\", "<>|?", "\u{7}\u{1b}"] {
            assert!(!names_a_folder(bad), "{bad:?}");
        }
        for ok in ["site", "_", "-", "a.b", "..x", "C:x", "日本"] {
            assert!(names_a_folder(ok), "{ok:?}");
        }
    }

    #[test]
    fn folder_names_replace_what_windows_forbids() {
        assert_eq!(folder_name("my-app"), "my-app");
        assert_eq!(folder_name("a<b>c:d\"e/f\\g|h?i*j"), "a_b_c_d_e_f_g_h_i_j");
        assert_eq!(folder_name("tab\there\u{1}"), "tab_here_");
        assert_eq!(folder_name("app. ."), "app___");
        assert_eq!(folder_name("app "), "app_");
        assert_eq!(folder_name("."), "_");
        assert_eq!(folder_name(".."), "__");
        assert_eq!(folder_name(""), "_");
        assert_eq!(folder_name("v1.2.app"), "v1.2.app");
        assert_eq!(folder_name("  lead"), "  lead");
    }

    #[test]
    fn device_names_get_a_leading_underscore() {
        for d in [
            "CON",
            "con",
            "Prn",
            "aux",
            "NUL",
            "COM0",
            "com9",
            "LPT1",
            "lpt0",
            "COM\u{b9}",
            "LPT\u{b2}",
            "com\u{b3}",
            "CONIN$",
            "conout$",
            "nul.txt",
            "CON.tar.gz",
            "NUL .txt",
        ] {
            assert_eq!(folder_name(d), format!("_{d}"), "{d}");
        }
        for d in [
            "CONSOLE",
            "COM10",
            "comx",
            "LPT",
            "auxiliary",
            "xNUL",
            "CONIN",
            "COM\u{b4}",
        ] {
            assert_eq!(folder_name(d), d, "{d}");
        }
    }

    #[test]
    fn long_folder_names_leave_room_for_a_suffix() {
        let long = "x".repeat(300);
        assert_eq!(folder_name(&long).encode_utf16().count(), NAME_UNITS);
        let wide = "\u{1f600}".repeat(200);
        assert!(folder_name(&wide).encode_utf16().count() <= NAME_UNITS);
    }

    #[test]
    fn folders_are_unique_under_case_folding_and_freed_on_detach() {
        let mut t = Table::default();
        let (s1, f1) = t.attach("App", 'a').unwrap();
        let (s2, f2) = t.attach("app", 'b').unwrap();
        let (s3, f3) = t.attach("APP", 'c').unwrap();
        assert_eq!((s1, s2, s3), (1, 2, 3));
        assert_eq!(
            (f1.as_str(), f2.as_str(), f3.as_str()),
            ("App", "app-2", "APP-3")
        );
        assert_eq!(t.detach(s2), Some(("app-2".to_owned(), 'b')));
        let (s4, f4) = t.attach("aPP", 'd').unwrap();
        assert_eq!((s4, f4.as_str()), (4, "aPP-2"));
        assert_eq!(t.detach(s2), None);
        assert_eq!(t.get(s2), None);
        assert_eq!(t.get(s4), Some(&'d'));
    }

    #[test]
    fn a_suffix_never_collides_with_a_project_already_named_like_it() {
        let mut t = Table::default();
        t.attach("web-2", ()).unwrap();
        t.attach("web", ()).unwrap();
        let (_, f) = t.attach("WEB", ()).unwrap();
        assert_eq!(f, "WEB-3");
    }

    #[test]
    fn lookups_fold_case() {
        let mut t = Table::default();
        let (s, _) = t.attach("Straße", ()).unwrap();
        assert_eq!(t.find("STRASSE"), None);
        assert_eq!(t.find("STRAßE"), Some(s));
        assert_eq!(t.find("straße"), Some(s));
        let (e, _) = t.attach("Élan", ()).unwrap();
        assert_eq!(t.find("éLAN"), Some(e));
        assert_eq!(t.find("missing"), None);
    }

    #[test]
    fn slots_are_never_reused() {
        let mut t = Table::default();
        let (a, _) = t.attach("a", ()).unwrap();
        t.detach(a);
        let (b, f) = t.attach("a", ()).unwrap();
        assert!(b > a);
        assert_eq!(f, "a");
    }

    #[test]
    fn the_root_listing_pages_by_slot_id_while_projects_come_and_go() {
        let mut t = Table::default();
        for p in ["a", "b", "c"] {
            t.attach(p, ()).unwrap();
        }
        let first: Vec<(u64, String)> = t.after(0).map(|(s, f, _)| (s, f.to_owned())).collect();
        assert_eq!(
            first,
            vec![(1, "a".into()), (2, "b".into()), (3, "c".into())]
        );
        let resumed = 1;
        t.detach(2);
        t.attach("d", ()).unwrap();
        let rest: Vec<&str> = t.after(resumed).map(|(_, f, _)| f).collect();
        assert_eq!(rest, vec!["c", "d"]);
        assert_eq!(t.after(4).count(), 0);
        assert_eq!(t.after(u64::MAX).count(), 0);
    }

    #[test]
    fn the_lowest_live_slot_follows_detaches() {
        let mut t = Table::default();
        assert!(t.lowest().is_none());
        let (a, _) = t.attach("a", 'a').unwrap();
        let (b, _) = t.attach("b", 'b').unwrap();
        assert_eq!(t.lowest(), Some((a, &'a')));
        t.detach(a);
        assert_eq!(t.lowest(), Some((b, &'b')));
        let all = t.drain();
        assert_eq!(all, vec![(b, "b".to_owned(), 'b')]);
        assert!(t.lowest().is_none());
    }

    #[test]
    fn attach_fails_once_every_slot_id_is_spent() {
        let mut t = Table {
            next: SLOT_LIMIT - 1,
            ..Table::default()
        };
        let (s, _) = t.attach("last", ()).unwrap();
        assert_eq!(s, SLOT_LIMIT - 1);
        assert!(t.attach("more", ()).is_err());
        assert!(t.find("more").is_none());
    }

    #[test]
    fn settle_waits_for_a_call_to_let_go() {
        let mut held: Arc<str> = Arc::from("fs");
        assert!(settle(&mut held, Duration::ZERO));
        let call = held.clone();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            drop(call);
        });
        assert!(settle(&mut held, Duration::from_secs(10)));
        t.join().unwrap();
    }

    #[test]
    fn settle_gives_up_when_a_call_keeps_holding() {
        let mut held = Arc::new(1u32);
        let call = held.clone();
        let start = Instant::now();
        assert!(!settle(&mut held, Duration::from_millis(30)));
        assert!(start.elapsed() >= Duration::from_millis(30));
        drop(call);
        assert!(settle(&mut held, Duration::ZERO));
    }
}
