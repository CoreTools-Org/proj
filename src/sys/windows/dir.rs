use super::fs::{fold_id, fstat_raw, mode_of, nt_to_unix_ns, statat_raw};
use super::nt;
use crate::{
    index::tree::StatKey,
    proto::Name,
    sys::{
        DirEntryPlus, S_IFDIR, S_IFMT,
        fd::{AsFd, BorrowedFd},
        key_size, kind_of_mode,
    },
};
use std::io;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_ID_EXTD_DIR_INFORMATION, FileIdExtdDirectoryInformation,
};

const DENTS_BUF: usize = 64 << 10;

// one raw entry as the directory index records it
pub(crate) struct Raw {
    pub name: String,
    pub stat: StatKey,
    pub ea: bool,
}

fn entries(dir: BorrowedFd<'_>, restart: bool, f: &mut dyn FnMut(Raw)) -> io::Result<()> {
    let dev = fstat_raw(dir)?.dev;
    let mut buf = vec![0u64; DENTS_BUF / 8];
    let mut first = restart;
    loop {
        // safety: a u64 buffer viewed as bytes, so every entry offset the kernel returns is 8-aligned.
        let bytes =
            unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), DENTS_BUF) };
        if !nt::query_dir(dir, bytes, FileIdExtdDirectoryInformation, first)? {
            return Ok(());
        }
        first = false;
        let mut at = 0usize;
        loop {
            // safety: at is an entry offset inside the filled buffer and entries are 8-aligned.
            let e = unsafe {
                &*bytes
                    .as_ptr()
                    .add(at)
                    .cast::<FILE_ID_EXTD_DIR_INFORMATION>()
            };
            let name_at = at + std::mem::offset_of!(FILE_ID_EXTD_DIR_INFORMATION, FileName);
            let len = e.FileNameLength as usize / 2;
            // safety: the kernel wrote FileNameLength bytes of name after the fixed header.
            let wname = unsafe {
                std::slice::from_raw_parts(bytes.as_ptr().add(name_at).cast::<u16>(), len)
            };
            if let Ok(name) = String::from_utf16(wname)
                && name != "."
                && name != ".."
            {
                let mode = mode_of(e.FileAttributes, e.ReparsePointTag, None);
                f(Raw {
                    name,
                    stat: StatKey {
                        dev,
                        ino: fold_id(&e.FileId.Identifier),
                        size: key_size(mode, e.EndOfFile.max(0) as u64),
                        mtime_ns: nt_to_unix_ns(e.LastWriteTime),
                        ctime_ns: nt_to_unix_ns(e.ChangeTime),
                        mode,
                    },
                    ea: e.EaSize != 0,
                });
            }
            if e.NextEntryOffset == 0 {
                break;
            }
            at += e.NextEntryOffset as usize;
        }
    }
}

// every name, internal ones included
pub(crate) fn names(dir: BorrowedFd<'_>, out: &mut Vec<String>) -> io::Result<()> {
    entries(dir, true, &mut |r| out.push(r.name))
}

fn plus(dir: BorrowedFd<'_>, restart: bool, out: &mut Vec<DirEntryPlus>) -> io::Result<()> {
    let mut pending = Vec::new();
    entries(dir, restart, &mut |r| {
        if let Ok(name) = Name::new(&r.name) {
            pending.push((name, r.stat, r.ea));
        }
    })?;
    for (name, mut stat, ea) in pending {
        // an ea may be $LXMOD, which only a stat of the file reads; a directory's times in its parent's index lag its own
        if ea || stat.mode & S_IFMT == S_IFDIR {
            match statat_raw(dir.as_fd(), name.as_str()) {
                Ok(s) => {
                    stat = StatKey {
                        dev: s.dev,
                        ino: s.ino,
                        size: key_size(s.mode, s.size),
                        mtime_ns: s.mtime,
                        ctime_ns: s.ctime,
                        mode: s.mode,
                    }
                }
                Err(e) if e == super::errno::Errno::NOENT => continue,
                Err(e) => return Err(e.into()),
            }
        }
        out.push(DirEntryPlus {
            name,
            kind: kind_of_mode(stat.mode),
            stat,
        });
    }
    Ok(())
}

pub fn read_dir_plus(dir: BorrowedFd<'_>, out: &mut Vec<DirEntryPlus>) -> io::Result<()> {
    plus(dir, true, out)
}

pub(crate) fn read_dir_plus_current(
    dir: BorrowedFd<'_>,
    out: &mut Vec<DirEntryPlus>,
) -> io::Result<()> {
    plus(dir, false, out)
}
