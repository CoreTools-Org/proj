use super::cache::lock;
use super::pipe::moved;
use crate::proto::RelPath;
use std::sync::{Condvar, Mutex, MutexGuard};

// moves this guest sent and has not yet made in its tree; pushes after a reply wait for a directory's.
// whoever needs the tree too takes this list first
#[derive(Default)]
pub struct Moves {
    list: Mutex<List>,
    ended: Condvar,
}

#[derive(Default)]
pub struct List {
    under_way: Vec<UnderWay>,
    // how many ever began
    pub begun: u64,
}

struct UnderWay {
    no: u64,
    paths: (RelPath, RelPath),
    // needs no other answer to finish once it has its own
    alone: bool,
}

impl UnderWay {
    fn touches(&self, path: &RelPath) -> bool {
        path.starts_with(&self.paths.0) || path.starts_with(&self.paths.1)
    }

    fn carries(&self, path: &RelPath) -> bool {
        *path != self.paths.0 && path.starts_with(&self.paths.0)
    }
}

impl List {
    pub fn touches(&self, path: &RelPath) -> bool {
        self.under_way.iter().any(|m| m.touches(path))
    }

    // the names a move goes by, which change with the directory they are in
    pub fn paths(&self, no: u64) -> Option<(RelPath, RelPath)> {
        let m = self.under_way.iter().find(|m| m.no == no)?;
        Some(m.paths.clone())
    }

    // a directory went to another name in the tree, by the move `by` if that was one from here
    pub fn rebase(&mut self, from: &RelPath, to: &RelPath, by: Option<u64>) {
        for m in &mut self.under_way {
            if Some(m.no) == by {
                continue;
            }
            for p in [&mut m.paths.0, &mut m.paths.1] {
                if let Some(now) = moved(p, from, to) {
                    *p = now;
                }
            }
        }
    }
}

impl Moves {
    pub fn list(&self) -> MutexGuard<'_, List> {
        lock(&self.list)
    }

    pub fn begin(&self, from: &RelPath, to: &RelPath, alone: bool) -> u64 {
        let mut m = self.list();
        m.begun += 1;
        let no = m.begun;
        m.under_way.push(UnderWay {
            no,
            paths: (from.clone(), to.clone()),
            alone,
        });
        no
    }

    pub fn end(&self, no: u64) {
        self.list().under_way.retain(|m| m.no != no);
        self.ended.notify_all();
    }

    // the names of some changed while the list was held
    pub fn renamed(&self) {
        self.ended.notify_all();
    }

    fn wait_while(&self, busy: impl Fn(&List) -> bool) -> MutexGuard<'_, List> {
        let mut m = self.list();
        while busy(&m) {
            m = self.ended.wait(m).unwrap_or_else(|e| e.into_inner());
        }
        m
    }

    // waits until no move of the path is under way; how many moves had begun by then
    pub fn settled(&self, path: &RelPath) -> u64 {
        self.wait_while(|m| m.touches(path)).begun
    }

    // where something is once no directory it is in is on its way to another name
    pub fn place(&self, at: impl Fn() -> RelPath) -> RelPath {
        let _m = self.wait_while(|m| {
            let path = at();
            m.under_way.iter().any(|m| m.carries(&path))
        });
        at()
    }

    // the moves an answer that is about to be handed out can be for
    pub fn answered(&self, paths: &(RelPath, RelPath)) -> Vec<u64> {
        let m = self.list();
        let of = m.under_way.iter().filter(|m| m.alone && m.paths == *paths);
        of.map(|m| m.no).collect()
    }

    // the worker holding one of them has its answer by now and needs nothing from the caller to finish
    pub fn await_any(&self, any: &[u64]) {
        let left = |m: &List, no: &u64| m.under_way.iter().any(|m| m.no == *no);
        drop(self.wait_while(|m| !any.is_empty() && any.iter().all(|no| left(m, no))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folders_move_takes_the_moves_in_it_along_but_not_itself() {
        let m = Moves::default();
        let p = |s: &str| RelPath::new(s).unwrap();
        let inside = m.begin(&p("d/a"), &p("d/b"), true);
        let folder = m.begin(&p("d"), &p("e"), true);
        m.list().rebase(&p("d"), &p("e"), Some(folder));
        assert_eq!(m.list().paths(inside), Some((p("e/a"), p("e/b"))));
        assert_eq!(m.list().paths(folder), Some((p("d"), p("e"))));
        m.end(inside);
        assert_eq!(m.list().paths(inside), None);
    }
}
