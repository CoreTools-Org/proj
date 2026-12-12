// one-shot reply handles; the winfsp thread that asked waits for the answer, and an unanswered handle answers eio when dropped
use super::types::{Errno, FileAttr, FileHandle, FileType, FopenFlags, Generation, INodeNo};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::{ffi::OsStr, io, time::Duration};

// passthrough needs a kernel fuse backing file, which winfsp has no notion of
#[derive(Debug)]
pub enum BackingId {}

fn no_passthrough() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "winfsp has no passthrough")
}

#[derive(Debug)]
pub struct DirEnt {
    pub ino: INodeNo,
    pub next: u64,
    pub kind: FileType,
    pub name: String,
    pub attr: Option<FileAttr>,
}

#[derive(Debug)]
pub enum Answer {
    Empty,
    Entry(FileAttr),
    Attr(FileAttr),
    Data(Vec<u8>),
    Open(FileHandle),
    Write(u32),
    Create(FileAttr, FileHandle),
    Dir(Vec<DirEnt>),
    Statfs {
        blocks: u64,
        bfree: u64,
        bavail: u64,
        bsize: u32,
    },
    Err(Errno),
}

#[derive(Debug)]
struct Req(Option<Sender<Answer>>);

impl Req {
    fn send(&mut self, a: Answer) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(a);
        }
    }
}

impl Drop for Req {
    fn drop(&mut self) {
        self.send(Answer::Err(Errno::EIO));
    }
}

pub fn channel() -> (Sender<Answer>, Receiver<Answer>) {
    bounded(1)
}

macro_rules! reply {
    ($name:ident) => {
        #[derive(Debug)]
        pub struct $name {
            req: Req,
        }

        impl $name {
            pub fn native(tx: Sender<Answer>) -> Self {
                Self { req: Req(Some(tx)) }
            }

            pub fn error(mut self, err: Errno) {
                self.req.send(Answer::Err(err));
            }
        }
    };
}

reply!(ReplyEmpty);
reply!(ReplyData);
reply!(ReplyEntry);
reply!(ReplyAttr);
reply!(ReplyOpen);
reply!(ReplyWrite);
reply!(ReplyStatfs);
reply!(ReplyCreate);

impl ReplyEmpty {
    pub fn ok(mut self) {
        self.req.send(Answer::Empty);
    }
}

impl ReplyData {
    pub fn data(mut self, data: &[u8]) {
        self.req.send(Answer::Data(data.to_vec()));
    }
}

impl ReplyEntry {
    // inode 0 is fuse's cacheable miss, so it answers as a missing name and takes no lookup reference
    pub fn entry(mut self, _ttl: &Duration, attr: &FileAttr, _generation: Generation) {
        if attr.ino.0 == 0 {
            self.req.send(Answer::Err(Errno::ENOENT));
        } else {
            self.req.send(Answer::Entry(*attr));
        }
    }
}

impl ReplyAttr {
    pub fn attr(mut self, _ttl: &Duration, attr: &FileAttr) {
        self.req.send(Answer::Attr(*attr));
    }
}

impl ReplyOpen {
    pub fn opened(mut self, fh: FileHandle, _flags: FopenFlags) {
        self.req.send(Answer::Open(fh));
    }

    pub fn open_backing<T>(&self, _fd: T) -> io::Result<BackingId> {
        Err(no_passthrough())
    }

    pub fn opened_passthrough(self, _fh: FileHandle, _flags: FopenFlags, backing_id: &BackingId) {
        match *backing_id {}
    }
}

impl ReplyWrite {
    pub fn written(mut self, size: u32) {
        self.req.send(Answer::Write(size));
    }
}

impl ReplyStatfs {
    #[allow(clippy::too_many_arguments)]
    pub fn statfs(
        mut self,
        blocks: u64,
        bfree: u64,
        bavail: u64,
        _files: u64,
        _ffree: u64,
        bsize: u32,
        _namelen: u32,
        frsize: u32,
    ) {
        let unit = if frsize != 0 { frsize } else { bsize };
        self.req.send(Answer::Statfs {
            blocks,
            bfree,
            bavail,
            bsize: unit,
        });
    }
}

impl ReplyCreate {
    pub fn created(
        mut self,
        _ttl: &Duration,
        attr: &FileAttr,
        _generation: Generation,
        fh: FileHandle,
        _flags: FopenFlags,
    ) {
        self.req.send(Answer::Create(*attr, fh));
    }

    pub fn open_backing<T>(&self, _fd: T) -> io::Result<BackingId> {
        Err(no_passthrough())
    }

    pub fn created_passthrough(
        self,
        _ttl: &Duration,
        _attr: &FileAttr,
        _generation: Generation,
        _fh: FileHandle,
        _flags: FopenFlags,
        backing_id: &BackingId,
    ) {
        match *backing_id {}
    }
}

// one page of a listing; add answers true once the page is full
#[derive(Debug)]
pub struct ReplyDirectory {
    req: Req,
    ents: Vec<DirEnt>,
    cap: usize,
}

impl ReplyDirectory {
    pub fn native(tx: Sender<Answer>, cap: usize) -> Self {
        Self {
            req: Req(Some(tx)),
            ents: Vec::new(),
            cap,
        }
    }

    pub fn remaining_capacity(&self) -> usize {
        self.cap.saturating_sub(self.ents.len())
    }

    #[must_use]
    pub fn add<T: AsRef<OsStr>>(
        &mut self,
        ino: INodeNo,
        offset: u64,
        kind: FileType,
        name: T,
    ) -> bool {
        if self.ents.len() >= self.cap {
            return true;
        }
        let Some(name) = name.as_ref().to_str() else {
            return false;
        };
        self.ents.push(DirEnt {
            ino,
            next: offset,
            kind,
            name: name.to_owned(),
            attr: None,
        });
        false
    }

    pub fn ok(mut self) {
        let ents = std::mem::take(&mut self.ents);
        self.req.send(Answer::Dir(ents));
    }

    pub fn error(mut self, err: Errno) {
        self.req.send(Answer::Err(err));
    }
}

#[derive(Debug)]
pub struct ReplyDirectoryPlus {
    req: Req,
    ents: Vec<DirEnt>,
    cap: usize,
}

impl ReplyDirectoryPlus {
    pub fn native(tx: Sender<Answer>, cap: usize) -> Self {
        Self {
            req: Req(Some(tx)),
            ents: Vec::new(),
            cap,
        }
    }

    pub fn remaining_capacity(&self) -> usize {
        self.cap.saturating_sub(self.ents.len())
    }

    #[must_use]
    pub fn add<T: AsRef<OsStr>>(
        &mut self,
        ino: INodeNo,
        offset: u64,
        name: T,
        _ttl: &Duration,
        attr: &FileAttr,
        _generation: Generation,
    ) -> bool {
        if self.ents.len() >= self.cap {
            return true;
        }
        let Some(name) = name.as_ref().to_str() else {
            return false;
        };
        self.ents.push(DirEnt {
            ino,
            next: offset,
            kind: attr.kind,
            name: name.to_owned(),
            attr: Some(*attr),
        });
        false
    }

    pub fn ok(mut self) {
        let ents = std::mem::take(&mut self.ents);
        self.req.send(Answer::Dir(ents));
    }

    pub fn error(mut self, err: Errno) {
        self.req.send(Answer::Err(err));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn attr(ino: u64) -> FileAttr {
        FileAttr {
            ino: INodeNo(ino),
            size: 0,
            blocks: 0,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::RegularFile,
            perm: 0,
            nlink: 0,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    #[test]
    fn a_negative_entry_answers_as_a_missing_name() {
        let (tx, rx) = crossbeam_channel::unbounded();
        ReplyEntry::native(tx.clone()).entry(&Duration::from_secs(1), &attr(0), Generation(0));
        assert!(matches!(rx.recv().unwrap(), Answer::Err(Errno::ENOENT)));
        ReplyEntry::native(tx).entry(&Duration::from_secs(1), &attr(7), Generation(0));
        assert!(matches!(rx.recv().unwrap(), Answer::Entry(a) if a.ino == INodeNo(7)));
    }
}
