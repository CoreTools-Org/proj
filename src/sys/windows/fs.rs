// the directory-relative file calls the engine is written against, built on nt handles instead of descriptors
use super::nt::{self, Create, SHARE_ALL};
use crate::sys::fd::{AsFd, BorrowedFd, OwnedFd};
use std::{
    ffi::CString,
    mem::offset_of,
    ops::{BitOr, BitOrAssign},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
};
use windows_sys::{
    Wdk::Storage::FileSystem::{
        FILE_BASIC_INFORMATION, FILE_CREATE, FILE_DIRECTORY_FILE, FILE_DISPOSITION_DELETE,
        FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_INFORMATION,
        FILE_DISPOSITION_INFORMATION_EX, FILE_DISPOSITION_POSIX_SEMANTICS,
        FILE_LINK_IGNORE_READONLY_ATTRIBUTE, FILE_LINK_POSIX_SEMANTICS, FILE_NON_DIRECTORY_FILE,
        FILE_OPEN, FILE_OPEN_IF, FILE_OPEN_REPARSE_POINT, FILE_OVERWRITE, FILE_OVERWRITE_IF,
        FILE_RENAME_IGNORE_READONLY_ATTRIBUTE, FILE_RENAME_INFORMATION,
        FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS, FILE_STAT_INFORMATION,
        FILE_STAT_LX_INFORMATION, FileAttributeTagInformation, FileBasicInformation,
        FileDispositionInformation, FileDispositionInformationEx, FileEndOfFileInformation,
        FileIdInformation, FileLinkInformationEx, FileRenameInformation, FileRenameInformationEx,
        FileStatInformation, FileStatLxInformation, IO_REPARSE_TAG_LX_BLK, IO_REPARSE_TAG_LX_CHR,
        IO_REPARSE_TAG_LX_FIFO, IO_REPARSE_TAG_LX_SYMLINK, LX_FILE_METADATA_HAS_MODE,
        SYMLINK_FLAG_RELATIVE,
    },
    Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_END_OF_FILE_INFO,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
            FILE_GENERIC_WRITE, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
            FILE_READ_EA, FILE_TRAVERSE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA,
            GetFinalPathNameByHandleW, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
            LockFileEx, MAXIMUM_REPARSE_DATA_BUFFER_SIZE, SYNCHRONIZE, UnlockFileEx,
        },
        System::{
            IO::OVERLAPPED,
            Ioctl::{FSCTL_GET_REPARSE_POINT, FSCTL_SET_REPARSE_POINT},
            SystemServices::{
                FLUSH_FLAGS_FILE_DATA_SYNC_ONLY, IO_REPARSE_TAG_AF_UNIX,
                IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK,
            },
        },
    },
};

pub use super::errno::Errno;

macro_rules! flags {
    ($name:ident { $($c:ident = $v:expr),* $(,)? }) => {
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
        pub struct $name(u32);
        impl $name {
            $(pub const $c: Self = Self($v);)*
            pub const fn empty() -> Self { Self(0) }
            pub const fn bits(self) -> u32 { self.0 }
            pub const fn contains(self, o: Self) -> bool { self.0 & o.0 == o.0 }
            pub const fn intersects(self, o: Self) -> bool { self.0 & o.0 != 0 }
            pub const fn union(self, o: Self) -> Self { Self(self.0 | o.0) }
        }
        impl BitOr for $name {
            type Output = Self;
            fn bitor(self, o: Self) -> Self { self.union(o) }
        }
        impl BitOrAssign for $name {
            fn bitor_assign(&mut self, o: Self) { self.0 |= o.0 }
        }
    };
}

// cloexec, nonblock and noctty hold by construction: nt handles are not inherited, and opening a file never blocks or claims a terminal
flags!(OFlags {
    RDONLY = 0,
    WRONLY = 1,
    RDWR = 2,
    CREATE = 1 << 2,
    EXCL = 1 << 3,
    TRUNC = 1 << 4,
    APPEND = 1 << 5,
    DIRECTORY = 1 << 6,
    NOFOLLOW = 1 << 7,
    CLOEXEC = 1 << 8,
    NONBLOCK = 1 << 9,
    NOCTTY = 1 << 10,
});

flags!(AtFlags {
    REMOVEDIR = 1,
    SYMLINK_NOFOLLOW = 2,
});

flags!(RenameFlags { NOREPLACE = 1 });

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Mode(u32);

impl Mode {
    pub const RWXU: Self = Self(0o700);

    pub const fn empty() -> Self {
        Self(0)
    }
    pub const fn from_bits_truncate(b: u32) -> Self {
        Self(b & 0o7777)
    }
    pub const fn bits(self) -> u32 {
        self.0
    }
}

impl BitOr for Mode {
    type Output = Self;
    fn bitor(self, o: Self) -> Self {
        Self(self.0 | o.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlockOperation {
    LockExclusive,
    NonBlockingLockExclusive,
    Unlock,
}

pub const UTIME_OMIT: i64 = -2;
pub const UTIME_NOW: i64 = -1;

#[derive(Clone, Copy, Debug)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

#[derive(Clone, Copy, Debug)]
pub struct Timestamps {
    pub last_access: Timespec,
    pub last_modification: Timespec,
}

pub(crate) const S_IFIFO: u32 = 0o010_000;
pub(crate) const S_IFCHR: u32 = 0o020_000;
pub(crate) const S_IFBLK: u32 = 0o060_000;
pub(crate) const S_IFSOCK: u32 = 0o140_000;
const NAME_SURROGATE: u32 = 0x2000_0000;
const EPOCH_DIFF: i64 = 116_444_736_000_000_000;
const LXMOD: &[u8] = b"$LXMOD";

const fn is_reparse(attrs: u32) -> bool {
    attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub(crate) fn is_link(attrs: u32, tag: u32) -> bool {
    is_reparse(attrs) && tag & NAME_SURROGATE != 0
}

pub(crate) fn nt_to_unix_ns(t: i64) -> i64 {
    t.saturating_sub(EPOCH_DIFF).saturating_mul(100)
}

fn unix_ns_to_nt(ns: i64) -> i64 {
    ns.div_euclid(100).saturating_add(EPOCH_DIFF)
}

// characters ntfs refuses or reads as syntax: ':' names an alternate stream
fn bad_char(c: char) -> bool {
    matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 0x20
}

pub(crate) fn valid_name(c: &str) -> bool {
    !c.is_empty() && c != "." && c != ".." && !c.chars().any(bad_char)
}

// win32 cannot open a name with a trailing dot or space, or one spelled like a device
pub(crate) fn creatable(c: &str) -> bool {
    const DEVICES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
    if !valid_name(c) || c.ends_with('.') || c.ends_with(' ') {
        return false;
    }
    let stem = c.split('.').next().unwrap_or(c).trim_end_matches(' ');
    let up = stem.to_ascii_uppercase();
    let numbered = |p: &str| {
        up.strip_prefix(p).is_some_and(|d| {
            matches!(
                d,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    };
    !DEVICES.contains(&up.as_str())
        && !numbered("COM")
        && !numbered("LPT")
        && up != "CONIN$"
        && up != "CONOUT$"
}

fn rel_name(name: &str) -> Result<Vec<u16>, Errno> {
    if name.is_empty() || name == "." {
        return Ok(Vec::new());
    }
    if !name.split('/').all(valid_name) {
        return Err(Errno::INVAL);
    }
    Ok(nt::wide(name))
}

fn new_name(name: &str) -> Result<Vec<u16>, Errno> {
    if !creatable(name) {
        return Err(Errno::INVAL);
    }
    Ok(nt::wide(name))
}

// ntfs also resolves 8.3 aliases such as GIT~1, so a name with '~' is trusted only when the entry found carries that very name
fn aliased(fd: BorrowedFd<'_>, name: &str) -> Result<bool, Errno> {
    let path = final_path(fd)?.to_string_lossy().into_owned();
    let mut real = path.rsplit('\\');
    for want in name.rsplit('/') {
        match real.next() {
            Some(have) if have.to_lowercase() == want.to_lowercase() => {}
            _ => return Ok(true),
        }
    }
    Ok(false)
}

// an opened entry reached through an alias is refused as if it did not exist
fn confirm_name(fd: BorrowedFd<'_>, name: &str) -> Result<(), Errno> {
    if name.contains('~') && aliased(fd, name)? {
        return Err(Errno::NOENT);
    }
    Ok(())
}

// probes `name` without touching it: a name that resolves to an entry under another name fails with `refused`
pub(crate) fn guard_name(dir: BorrowedFd<'_>, name: &str, refused: Errno) -> Result<(), Errno> {
    if !name.contains('~') {
        return Ok(());
    }
    let probe = match nt::create(
        dir,
        &rel_name(name)?,
        &Create {
            access: FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            attrs: 0,
            share: SHARE_ALL,
            disposition: FILE_OPEN,
            options: FILE_OPEN_REPARSE_POINT,
        },
    ) {
        Ok(p) => p,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(e),
    };
    if aliased(probe.as_fd(), name)? {
        return Err(refused);
    }
    Ok(())
}

// every handle may read the eas: the stat proj takes reads $LXMOD through them
fn access_of(flags: OFlags) -> u32 {
    let base = FILE_READ_ATTRIBUTES | FILE_READ_EA | SYNCHRONIZE;
    if flags.contains(OFlags::DIRECTORY) {
        return base | FILE_LIST_DIRECTORY | FILE_TRAVERSE;
    }
    let write = if flags.contains(OFlags::APPEND) {
        FILE_GENERIC_WRITE & !FILE_WRITE_DATA
    } else {
        FILE_GENERIC_WRITE
    };
    base | match flags.0 & 3 {
        1 => write,
        2 => FILE_GENERIC_READ | write,
        _ => FILE_GENERIC_READ,
    }
}

fn disposition_of(flags: OFlags) -> u32 {
    match (
        flags.contains(OFlags::CREATE),
        flags.contains(OFlags::EXCL),
        flags.contains(OFlags::TRUNC),
    ) {
        (true, true, _) => FILE_CREATE,
        (true, false, true) => FILE_OVERWRITE_IF,
        (true, false, false) => FILE_OPEN_IF,
        (false, _, true) => FILE_OVERWRITE,
        (false, _, false) => FILE_OPEN,
    }
}

fn options_of(flags: OFlags) -> u32 {
    let mut o = 0;
    if flags.contains(OFlags::DIRECTORY) {
        o |= FILE_DIRECTORY_FILE;
    } else if flags.0 & 3 != 0 || flags.contains(OFlags::CREATE) {
        o |= FILE_NON_DIRECTORY_FILE;
    }
    if flags.contains(OFlags::NOFOLLOW) {
        o |= FILE_OPEN_REPARSE_POINT;
    }
    o
}

fn attrs_of(mode: Mode) -> u32 {
    if mode.0 != 0 && mode.0 & 0o200 == 0 {
        FILE_ATTRIBUTE_READONLY
    } else {
        FILE_ATTRIBUTE_NORMAL
    }
}

pub(crate) fn attr_tag(fd: BorrowedFd<'_>) -> Result<(u32, u32), Errno> {
    let t: FILE_ATTRIBUTE_TAG_INFO = nt::query(fd, FileAttributeTagInformation)?;
    Ok((t.FileAttributes, t.ReparseTag))
}

// the same file through a new handle with other rights, whatever name it has now
pub(crate) fn reopen(fd: BorrowedFd<'_>, access: u32, options: u32) -> Result<OwnedFd, Errno> {
    nt::create(
        fd,
        &[],
        &Create {
            access,
            attrs: 0,
            share: SHARE_ALL,
            disposition: FILE_OPEN,
            options,
        },
    )
}

// nofollow opened the reparse point itself: a link is refused, any other kind is reopened through its filter
fn settle(fd: OwnedFd, flags: OFlags) -> Result<OwnedFd, Errno> {
    if !flags.contains(OFlags::NOFOLLOW) {
        return Ok(fd);
    }
    let (attrs, tag) = attr_tag(fd.as_fd())?;
    if !is_reparse(attrs) {
        if flags.contains(OFlags::DIRECTORY) && attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(Errno::NOTDIR);
        }
        return Ok(fd);
    }
    if tag & NAME_SURROGATE != 0 {
        return Err(Errno::LOOP);
    }
    let opts = options_of(flags) & !FILE_OPEN_REPARSE_POINT;
    reopen(fd.as_fd(), access_of(flags), opts)
}

pub fn open<P: AsRef<Path>>(path: P, flags: OFlags, mode: Mode) -> Result<OwnedFd, Errno> {
    let mut o = std::fs::OpenOptions::new();
    let creating = flags.intersects(OFlags::CREATE | OFlags::TRUNC);
    o.access_mode(access_of(flags))
        .share_mode(SHARE_ALL)
        .attributes(attrs_of(mode))
        .write(creating);
    let mut custom = FILE_FLAG_BACKUP_SEMANTICS;
    if flags.contains(OFlags::NOFOLLOW) {
        custom |= FILE_FLAG_OPEN_REPARSE_POINT;
    }
    o.custom_flags(custom);
    match disposition_of(flags) {
        FILE_CREATE => o.create_new(true),
        FILE_OVERWRITE_IF => o.create(true).truncate(true),
        FILE_OPEN_IF => o.create(true),
        FILE_OVERWRITE => o.truncate(true),
        _ => &mut o,
    };
    let f = o
        .open(path)
        .map_err(|e| Errno::from_io_error(&e).unwrap_or(Errno::IO))?;
    let fd = OwnedFd::from(f);
    if flags.contains(OFlags::DIRECTORY) && !flags.contains(OFlags::NOFOLLOW) {
        let (attrs, _) = attr_tag(fd.as_fd())?;
        if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(Errno::NOTDIR);
        }
    }
    settle(fd, flags)
}

pub fn openat<Fd: AsFd>(dir: Fd, name: &str, flags: OFlags, mode: Mode) -> Result<OwnedFd, Errno> {
    let creating = flags.contains(OFlags::CREATE);
    let wname = if creating && !name.contains('/') {
        new_name(name)?
    } else {
        rel_name(name)?
    };
    guard_name(
        dir.as_fd(),
        name,
        if creating { Errno::EXIST } else { Errno::NOENT },
    )?;
    let fd = nt::create(
        dir.as_fd(),
        &wname,
        &Create {
            access: access_of(flags),
            attrs: if creating { attrs_of(mode) } else { 0 },
            share: SHARE_ALL,
            disposition: disposition_of(flags),
            options: options_of(flags),
        },
    )?;
    settle(fd, flags)
}

fn open_for(dir: BorrowedFd<'_>, name: &str, access: u32, options: u32) -> Result<OwnedFd, Errno> {
    let fd = nt::create(
        dir,
        &rel_name(name)?,
        &Create {
            access,
            attrs: 0,
            share: SHARE_ALL,
            disposition: FILE_OPEN,
            options: options | FILE_OPEN_REPARSE_POINT,
        },
    )?;
    confirm_name(fd.as_fd(), name)?;
    Ok(fd)
}

pub(crate) fn delete_by_handle(fd: BorrowedFd<'_>) -> Result<(), Errno> {
    let ex = FILE_DISPOSITION_INFORMATION_EX {
        Flags: FILE_DISPOSITION_DELETE
            | FILE_DISPOSITION_POSIX_SEMANTICS
            | FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE,
    };
    match nt::set(fd, FileDispositionInformationEx, &ex) {
        Err(Errno::INVAL | Errno::NOTSUP) => {
            let (attrs, _) = attr_tag(fd)?;
            if attrs & FILE_ATTRIBUTE_READONLY != 0 {
                set_attributes(fd, attrs & !FILE_ATTRIBUTE_READONLY)?;
            }
            nt::set(
                fd,
                FileDispositionInformation,
                &FILE_DISPOSITION_INFORMATION { DeleteFile: true },
            )
        }
        r => r,
    }
}

pub fn unlinkat<Fd: AsFd>(dir: Fd, name: &str, flags: AtFlags) -> Result<(), Errno> {
    let rmdir = flags.contains(AtFlags::REMOVEDIR);
    let fd = open_for(
        dir.as_fd(),
        name,
        DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | SYNCHRONIZE,
        if rmdir { FILE_DIRECTORY_FILE } else { 0 },
    )?;
    let (attrs, tag) = attr_tag(fd.as_fd())?;
    let link = is_link(attrs, tag);
    if rmdir && link {
        return Err(Errno::NOTDIR);
    }
    if !rmdir && !link && attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(Errno::ISDIR);
    }
    delete_by_handle(fd.as_fd())
}

pub fn mkdirat<Fd: AsFd>(dir: Fd, name: &str, _mode: Mode) -> Result<(), Errno> {
    let wname = new_name(name)?;
    guard_name(dir.as_fd(), name, Errno::EXIST)?;
    nt::create(
        dir.as_fd(),
        &wname,
        &Create {
            access: FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            attrs: FILE_ATTRIBUTE_NORMAL,
            share: SHARE_ALL,
            disposition: FILE_CREATE,
            options: FILE_DIRECTORY_FILE,
        },
    )
    .map(drop)
}

// renames the file behind `fd` to `to` beneath `to_dir`; posix semantics let an open target be replaced
// a FILE_RENAME_INFORMATION, or the identically laid out FILE_LINK_INFORMATION, naming `to` beneath `to_dir`
fn name_info(flags: u32, to_dir: BorrowedFd<'_>, to: &str) -> Result<(Vec<u64>, usize), Errno> {
    let name = new_name(to)?;
    guard_name(to_dir, to, Errno::EXIST)?;
    let head = offset_of!(FILE_RENAME_INFORMATION, FileName);
    let bytes = name.len() * 2;
    let mut buf = vec![0u64; (head + bytes).div_ceil(8) + 1];
    let info = FILE_RENAME_INFORMATION {
        Anonymous: windows_sys::Wdk::Storage::FileSystem::FILE_RENAME_INFORMATION_0 {
            Flags: flags,
        },
        RootDirectory: to_dir.as_raw_handle() as HANDLE,
        FileNameLength: bytes as u32,
        FileName: [0],
    };
    let raw = buf.as_mut_ptr().cast::<u8>();
    // safety: buf is 8-aligned and large enough for the header plus the name written after it.
    unsafe {
        raw.cast::<FILE_RENAME_INFORMATION>().write(info);
        std::ptr::copy_nonoverlapping(name.as_ptr().cast::<u8>(), raw.add(head), bytes);
    }
    // the kernel wants at least the struct's own size, even when a short name ends inside its padding
    let len = (head + bytes).max(std::mem::size_of::<FILE_RENAME_INFORMATION>());
    Ok((buf, len))
}

fn as_bytes(buf: &mut [u64], len: usize) -> &mut [u8] {
    // safety: buf holds at least len bytes, all initialised.
    unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), len) }
}

pub(crate) fn rename_handle(
    fd: BorrowedFd<'_>,
    to_dir: BorrowedFd<'_>,
    to: &str,
    replace: bool,
) -> Result<(), Errno> {
    let flags = FILE_RENAME_POSIX_SEMANTICS
        | FILE_RENAME_IGNORE_READONLY_ATTRIBUTE
        | if replace {
            FILE_RENAME_REPLACE_IF_EXISTS
        } else {
            0
        };
    let (mut buf, len) = name_info(flags, to_dir, to)?;
    let data = as_bytes(&mut buf, len);
    match nt::set_bytes(fd, FileRenameInformationEx, data) {
        Err(Errno::INVAL | Errno::NOTSUP) => {
            // the legacy layout keeps only a replace byte where the flags were
            data[..4].copy_from_slice(&u32::from(replace).to_le_bytes());
            nt::set_bytes(fd, FileRenameInformation, data)
        }
        r => r,
    }
}

// a new name for the open file behind `fd`, as linkat does for a descriptor
pub fn link_handle(fd: BorrowedFd<'_>, to_dir: BorrowedFd<'_>, to: &str) -> Result<(), Errno> {
    let (mut buf, len) = name_info(
        FILE_LINK_POSIX_SEMANTICS | FILE_LINK_IGNORE_READONLY_ATTRIBUTE,
        to_dir,
        to,
    )?;
    nt::set_bytes(fd, FileLinkInformationEx, as_bytes(&mut buf, len))
}

fn rename(
    from_dir: BorrowedFd<'_>,
    from: &str,
    to_dir: BorrowedFd<'_>,
    to: &str,
    replace: bool,
) -> Result<(), Errno> {
    let fd = open_for(
        from_dir,
        from,
        DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        0,
    )?;
    match rename_handle(fd.as_fd(), to_dir, to, replace) {
        // ntfs never renames over a directory; posix replaces one only while it is empty
        Err(Errno::ACCESS) if replace => {
            let target = open_for(to_dir, to, DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE, 0)?;
            let is_plain_dir = |h: BorrowedFd<'_>| {
                attr_tag(h).map(|(a, t)| a & FILE_ATTRIBUTE_DIRECTORY != 0 && !is_link(a, t))
            };
            match (is_plain_dir(fd.as_fd())?, is_plain_dir(target.as_fd())?) {
                (true, true) => {}
                (false, true) => return Err(Errno::ISDIR),
                (true, false) => return Err(Errno::NOTDIR),
                (false, false) => return Err(Errno::ACCESS),
            }
            delete_by_handle(target.as_fd())?;
            drop(target);
            let r = rename_handle(fd.as_fd(), to_dir, to, false);
            if r.is_err() {
                let _ = mkdirat(to_dir, to, Mode::empty());
            }
            r
        }
        r => r,
    }
}

pub fn renameat<A: AsFd, B: AsFd>(
    from_dir: A,
    from: &str,
    to_dir: B,
    to: &str,
) -> Result<(), Errno> {
    rename(from_dir.as_fd(), from, to_dir.as_fd(), to, true)
}

pub fn renameat_with<A: AsFd, B: AsFd>(
    from_dir: A,
    from: &str,
    to_dir: B,
    to: &str,
    flags: RenameFlags,
) -> Result<(), Errno> {
    let replace = !flags.contains(RenameFlags::NOREPLACE);
    rename(from_dir.as_fd(), from, to_dir.as_fd(), to, replace)
}

pub(crate) fn reparse_data(fd: BorrowedFd<'_>) -> Result<Vec<u8>, Errno> {
    let mut buf = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize];
    let n = nt::fsctl(fd, FSCTL_GET_REPARSE_POINT, &[], &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn utf16_at(b: &[u8], at: usize, len: usize) -> Option<String> {
    let raw = b.get(at..at + len)?;
    let w: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16(&w).ok()
}

// a link's target in posix spelling: forward slashes, a drive path for an absolute one
pub(crate) fn link_target(data: &[u8]) -> Option<String> {
    let tag = u32_at(data, 0)?;
    const BODY: usize = 8;
    if tag == IO_REPARSE_TAG_LX_SYMLINK as u32 {
        let t = data.get(BODY + 4..)?;
        return String::from_utf8(t.to_vec()).ok();
    }
    let (path_at, relative) = match tag {
        IO_REPARSE_TAG_SYMLINK => (
            BODY + 12,
            u32_at(data, BODY + 8)? & SYMLINK_FLAG_RELATIVE != 0,
        ),
        IO_REPARSE_TAG_MOUNT_POINT => (BODY + 8, false),
        _ => return None,
    };
    let (sub_off, sub_len) = (
        u16_at(data, BODY)? as usize,
        u16_at(data, BODY + 2)? as usize,
    );
    let (pr_off, pr_len) = (
        u16_at(data, BODY + 4)? as usize,
        u16_at(data, BODY + 6)? as usize,
    );
    let t = if relative {
        utf16_at(data, path_at + sub_off, sub_len)?
    } else {
        let p = utf16_at(data, path_at + pr_off, pr_len)?;
        let p = if p.is_empty() {
            utf16_at(data, path_at + sub_off, sub_len)?
        } else {
            p
        };
        win32_spelling(&p)
    };
    Some(t.replace('\\', "/"))
}

// the object-manager prefix a substitute name carries is not part of the path a user wrote
fn win32_spelling(p: &str) -> String {
    if let Some(unc) = p.strip_prefix(r"\??\UNC\") {
        return format!(r"\\{unc}");
    }
    p.strip_prefix(r"\??\").unwrap_or(p).to_owned()
}

pub fn readlinkat<Fd: AsFd>(dir: Fd, name: &str, _reuse: Vec<u8>) -> Result<CString, Errno> {
    let fd = open_for(dir.as_fd(), name, FILE_READ_ATTRIBUTES | SYNCHRONIZE, 0)?;
    let (attrs, tag) = attr_tag(fd.as_fd())?;
    if !is_link(attrs, tag) {
        return Err(Errno::INVAL);
    }
    let t = link_target(&reparse_data(fd.as_fd())?).ok_or(Errno::INVAL)?;
    CString::new(t).map_err(|_| Errno::INVAL)
}

pub(crate) fn final_path(fd: BorrowedFd<'_>) -> Result<PathBuf, Errno> {
    let mut buf = vec![0u16; 1024];
    loop {
        // safety: buf is writable for its length.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                fd.as_raw_handle() as HANDLE,
                buf.as_mut_ptr(),
                buf.len() as u32,
                0,
            )
        } as usize;
        if n == 0 {
            return Err(Errno::from_io_error(&std::io::Error::last_os_error()).unwrap_or(Errno::IO));
        }
        if n < buf.len() {
            buf.truncate(n);
            return Ok(PathBuf::from(String::from_utf16_lossy(&buf)));
        }
        buf.resize(n + 1, 0);
    }
}

// whether a link target is a directory, decided without leaving the link's local drive or following any link:
// the target is resolved lexically against the link's directory (or that drive's root), then walked with nofollow opens
fn target_is_dir(dir: BorrowedFd<'_>, target: &str) -> bool {
    let tb = target.as_bytes();
    let drive_abs = tb.len() > 2
        && tb[0].is_ascii_alphabetic()
        && tb[1] == b':'
        && matches!(tb[2], b'/' | b'\\');
    if !drive_abs && (target.starts_with(['/', '\\']) || target.contains(':')) {
        return false;
    }
    let Ok(real) = final_path(dir) else {
        return false;
    };
    let real = real.to_string_lossy().into_owned();
    let Some(rest) = real.strip_prefix(r"\\?\") else {
        return false;
    };
    let rb = rest.as_bytes();
    if rb.len() < 2 || !rb[0].is_ascii_alphabetic() || rb[1] != b':' {
        return false;
    }
    let mut comps: Vec<&str> = rest[2..].split('\\').filter(|c| !c.is_empty()).collect();
    let base_len = comps.len();
    // comps[..shared] is the part of the real path of `dir` that the target still sits on
    let mut shared = base_len;
    let mut tail = target;
    if drive_abs {
        if !tb[0].eq_ignore_ascii_case(&rb[0]) {
            return false;
        }
        comps.clear();
        shared = 0;
        tail = &target[3..];
    }
    for c in tail.split(['/', '\\']) {
        match c {
            "" | "." => {}
            ".." => {
                if comps.pop().is_none() {
                    return false;
                }
                shared = shared.min(comps.len());
            }
            c => comps.push(c),
        }
    }
    let mut cur: Option<OwnedFd> = if shared == base_len {
        None
    } else {
        let anchor = format!(r"\\?\{}\{}", &rest[..2], comps[..shared].join("\\"));
        match open(
            anchor,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        ) {
            Ok(fd) => Some(fd),
            Err(_) => return false,
        }
    };
    for c in &comps[shared..] {
        let base = cur.as_ref().map_or(dir, |f| f.as_fd());
        let Ok(fd) = open_for(base, c, FILE_READ_ATTRIBUTES | SYNCHRONIZE, 0) else {
            return false;
        };
        match attr_tag(fd.as_fd()) {
            Ok((attrs, tag)) if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 && !is_link(attrs, tag) => {
                cur = Some(fd);
            }
            _ => return false,
        }
    }
    true
}

// a directory link where the target is a directory now, so windows tools traverse it as one
pub fn symlinkat<Fd: AsFd>(target: &str, dir: Fd, name: &str) -> Result<(), Errno> {
    let dir = dir.as_fd();
    let wname = new_name(name)?;
    guard_name(dir, name, Errno::EXIST)?;
    let tb = target.as_bytes();
    let absolute = target.starts_with(['/', '\\']) || tb.get(1) == Some(&b':');
    let drive_path = tb.len() > 2
        && tb[0].is_ascii_alphabetic()
        && tb[1] == b':'
        && matches!(tb[2], b'/' | b'\\');
    let is_dir = target_is_dir(dir, target);
    // a drive path needs its object-manager spelling in the substitute name to resolve at all
    let print: Vec<u16> = nt::wide(target);
    let sub: Vec<u16> = if drive_path {
        r"\??\"
            .encode_utf16()
            .chain(print.iter().copied())
            .collect()
    } else {
        print.clone()
    };
    let (sb, pb) = (sub.len() * 2, print.len() * 2);
    if 12 + sb + pb > usize::from(u16::MAX) {
        return Err(Errno::NAMETOOLONG);
    }
    let fd = nt::create(
        dir,
        &wname,
        &Create {
            access: FILE_WRITE_DATA
                | FILE_WRITE_ATTRIBUTES
                | FILE_READ_ATTRIBUTES
                | DELETE
                | SYNCHRONIZE,
            attrs: FILE_ATTRIBUTE_NORMAL,
            share: SHARE_ALL,
            disposition: FILE_CREATE,
            options: FILE_OPEN_REPARSE_POINT
                | if is_dir {
                    FILE_DIRECTORY_FILE
                } else {
                    FILE_NON_DIRECTORY_FILE
                },
        },
    )?;
    let mut data = Vec::with_capacity(20 + sb + pb);
    data.extend_from_slice(&IO_REPARSE_TAG_SYMLINK.to_le_bytes());
    data.extend_from_slice(&((12 + sb + pb) as u16).to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    for v in [0, sb, sb, pb] {
        data.extend_from_slice(&(v as u16).to_le_bytes());
    }
    data.extend_from_slice(&(if absolute { 0 } else { SYMLINK_FLAG_RELATIVE }).to_le_bytes());
    data.extend(sub.iter().chain(&print).flat_map(|c| c.to_le_bytes()));
    if let Err(e) = nt::fsctl(fd.as_fd(), FSCTL_SET_REPARSE_POINT, &data, &mut []) {
        let _ = delete_by_handle(fd.as_fd());
        return Err(e);
    }
    Ok(())
}

pub(crate) fn set_attributes(fd: BorrowedFd<'_>, attrs: u32) -> Result<(), Errno> {
    let info = FILE_BASIC_INFORMATION {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: 0,
        ChangeTime: 0,
        FileAttributes: if attrs == 0 {
            FILE_ATTRIBUTE_NORMAL
        } else {
            attrs
        },
    };
    nt::set(fd, FileBasicInformation, &info)
}

// $LXMOD is the ea ntfs and wsl keep a posix mode in; absent means the default for the entry's kind
fn lxmod_ea(mode: Option<u32>) -> Vec<u8> {
    let vlen: u16 = if mode.is_some() { 4 } else { 0 };
    let mut ea = Vec::with_capacity(8 + LXMOD.len() + 1 + 4);
    ea.extend_from_slice(&0u32.to_le_bytes());
    ea.push(0);
    ea.push(LXMOD.len() as u8);
    ea.extend_from_slice(&vlen.to_le_bytes());
    ea.extend_from_slice(LXMOD);
    ea.push(0);
    if let Some(m) = mode {
        ea.extend_from_slice(&m.to_le_bytes());
    }
    ea
}

pub(crate) fn default_perm(attrs: u32, tag: u32) -> u32 {
    if is_link(attrs, tag) {
        0o777
    } else if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
        0o755
    } else if attrs & FILE_ATTRIBUTE_READONLY != 0 {
        0o444
    } else {
        0o644
    }
}

pub fn fchmod<Fd: AsFd>(fd: Fd, mode: Mode) -> Result<(), Errno> {
    let w = reopen(
        fd.as_fd(),
        FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | FILE_READ_EA | FILE_WRITE_EA | SYNCHRONIZE,
        FILE_OPEN_REPARSE_POINT,
    )?;
    let (attrs, tag) = attr_tag(w.as_fd())?;
    let perm = mode.0 & 0o7777;
    let mut want = attrs;
    if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
        if perm & 0o200 == 0 {
            want |= FILE_ATTRIBUTE_READONLY;
        } else {
            want &= !FILE_ATTRIBUTE_READONLY;
        }
    }
    if want != attrs {
        set_attributes(w.as_fd(), want & !FILE_ATTRIBUTE_NORMAL)?;
    }
    let ty = mode_of(attrs, tag, None) & crate::sys::S_IFMT;
    let stored = (perm != default_perm(want, tag)).then_some(ty | perm);
    match nt::set_ea(w.as_fd(), &lxmod_ea(stored)) {
        Err(Errno::NOTSUP | Errno::INVAL) if stored.is_none() => Ok(()),
        r => r,
    }
}

fn set_times(fd: BorrowedFd<'_>, ts: &Timestamps) -> Result<(), Errno> {
    let t = |s: &Timespec| {
        if s.tv_nsec == UTIME_OMIT {
            0
        } else if s.tv_nsec == UTIME_NOW {
            unix_ns_to_nt(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos() as i64),
            )
        } else {
            unix_ns_to_nt(
                s.tv_sec
                    .saturating_mul(1_000_000_000)
                    .saturating_add(s.tv_nsec),
            )
        }
    };
    let info = FILE_BASIC_INFORMATION {
        CreationTime: 0,
        LastAccessTime: t(&ts.last_access),
        LastWriteTime: t(&ts.last_modification),
        ChangeTime: 0,
        FileAttributes: 0,
    };
    nt::set(fd, FileBasicInformation, &info)
}

pub fn futimens<Fd: AsFd>(fd: Fd, ts: &Timestamps) -> Result<(), Errno> {
    let w = reopen(
        fd.as_fd(),
        FILE_WRITE_ATTRIBUTES | SYNCHRONIZE,
        FILE_OPEN_REPARSE_POINT,
    )?;
    set_times(w.as_fd(), ts)
}

pub fn utimensat<Fd: AsFd>(
    dir: Fd,
    name: &str,
    ts: &Timestamps,
    flags: AtFlags,
) -> Result<(), Errno> {
    let access = FILE_WRITE_ATTRIBUTES | SYNCHRONIZE;
    let w = if flags.contains(AtFlags::SYMLINK_NOFOLLOW) {
        open_for(dir.as_fd(), name, access, 0)?
    } else {
        guard_name(dir.as_fd(), name, Errno::NOENT)?;
        nt::create(
            dir.as_fd(),
            &rel_name(name)?,
            &Create {
                access,
                attrs: 0,
                share: SHARE_ALL,
                disposition: FILE_OPEN,
                options: 0,
            },
        )?
    };
    set_times(w.as_fd(), ts)
}

pub fn flock<Fd: AsFd>(fd: Fd, op: FlockOperation) -> Result<(), Errno> {
    let h = fd.as_fd().as_raw_handle() as HANDLE;
    // safety: the zeroed overlapped names offset 0, and the handle is synchronous so the call completes in place.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = match op {
        FlockOperation::Unlock => {
            // safety: h is open and ov is valid for the call.
            unsafe { UnlockFileEx(h, 0, u32::MAX, u32::MAX, &mut ov) }
        }
        _ => {
            let mut f = LOCKFILE_EXCLUSIVE_LOCK;
            if op == FlockOperation::NonBlockingLockExclusive {
                f |= LOCKFILE_FAIL_IMMEDIATELY;
            }
            // safety: h is open and ov is valid for the call.
            unsafe { LockFileEx(h, f, 0, u32::MAX, u32::MAX, &mut ov) }
        }
    };
    if ok == 0 {
        return Err(Errno::from_io_error(&std::io::Error::last_os_error()).unwrap_or(Errno::IO));
    }
    Ok(())
}

// a flush needs write access, which a read-only handle gets by reopening; a directory without support has nothing to flush
fn flush(fd: BorrowedFd<'_>, flags: u32) -> Result<(), Errno> {
    match nt::flush(fd, flags) {
        Err(Errno::ACCESS | Errno::BADF) => {
            let w = reopen(fd, FILE_WRITE_DATA | SYNCHRONIZE, 0)?;
            match nt::flush(w.as_fd(), flags) {
                Err(Errno::NOTSUP) => Ok(()),
                r => r,
            }
        }
        Err(Errno::NOTSUP) => Ok(()),
        r => r,
    }
}

pub fn fsync<Fd: AsFd>(fd: Fd) -> Result<(), Errno> {
    flush(fd.as_fd(), 0)
}

pub fn fdatasync<Fd: AsFd>(fd: Fd) -> Result<(), Errno> {
    match flush(fd.as_fd(), FLUSH_FLAGS_FILE_DATA_SYNC_ONLY) {
        Err(Errno::INVAL) => flush(fd.as_fd(), 0),
        r => r,
    }
}

pub fn ftruncate<Fd: AsFd>(fd: Fd, len: u64) -> Result<(), Errno> {
    let info = FILE_END_OF_FILE_INFO {
        EndOfFile: i64::try_from(len).map_err(|_| Errno::FBIG)?,
    };
    nt::set(fd.as_fd(), FileEndOfFileInformation, &info)
}

pub fn pread<Fd: AsFd>(fd: Fd, buf: &mut [u8], off: u64) -> Result<usize, Errno> {
    nt::read_at(fd.as_fd(), buf, off)
}

pub fn pwrite<Fd: AsFd>(fd: Fd, buf: &[u8], off: u64) -> Result<usize, Errno> {
    nt::write_at(fd.as_fd(), buf, off)
}

pub fn dup<Fd: AsFd>(fd: Fd) -> Result<OwnedFd, Errno> {
    fd.as_fd()
        .try_clone_to_owned()
        .map_err(|e| Errno::from_io_error(&e).unwrap_or(Errno::IO))
}

pub fn fcntl_dupfd_cloexec<Fd: AsFd>(fd: Fd, _min: i32) -> Result<OwnedFd, Errno> {
    dup(fd)
}

// the posix file type an entry presents: name surrogates are links, wsl's special files keep their kind
pub(crate) fn mode_of(attrs: u32, tag: u32, lx: Option<u32>) -> u32 {
    use crate::sys::{S_IFDIR, S_IFLNK, S_IFREG};
    let ty = if is_link(attrs, tag) {
        S_IFLNK
    } else if is_reparse(attrs) && tag == IO_REPARSE_TAG_AF_UNIX {
        S_IFSOCK
    } else if is_reparse(attrs) && tag == IO_REPARSE_TAG_LX_FIFO as u32 {
        S_IFIFO
    } else if is_reparse(attrs) && tag == IO_REPARSE_TAG_LX_CHR as u32 {
        S_IFCHR
    } else if is_reparse(attrs) && tag == IO_REPARSE_TAG_LX_BLK as u32 {
        S_IFBLK
    } else if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
        S_IFDIR
    } else {
        S_IFREG
    };
    let mut perm = lx.map_or_else(|| default_perm(attrs, tag), |m| m & 0o7777);
    if lx.is_some() && attrs & FILE_ATTRIBUTE_READONLY != 0 && ty == S_IFREG {
        perm &= !0o222;
    }
    ty | perm
}

pub(crate) struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub alloc: u64,
    pub atime: i64,
    pub mtime: i64,
    pub ctime: i64,
    pub mode: u32,
    pub nlink: u32,
}

pub(crate) fn fold_id(id: &[u8; 16]) -> u64 {
    let lo = u64::from_le_bytes(id[..8].try_into().unwrap_or_default());
    let hi = u64::from_le_bytes(id[8..].try_into().unwrap_or_default());
    lo ^ hi
}

pub(crate) fn fstat_raw(fd: BorrowedFd<'_>) -> Result<Stat, Errno> {
    let id: FILE_ID_INFO = nt::query(fd, FileIdInformation)?;
    let lx = match nt::query::<FILE_STAT_LX_INFORMATION>(fd, FileStatLxInformation) {
        // a handle opened elsewhere without ea access stats through a reopen of the same file
        Err(Errno::ACCESS) => reopen(
            fd,
            FILE_READ_ATTRIBUTES | FILE_READ_EA | SYNCHRONIZE,
            FILE_OPEN_REPARSE_POINT,
        )
        .and_then(|r| nt::query::<FILE_STAT_LX_INFORMATION>(r.as_fd(), FileStatLxInformation)),
        r => r,
    };
    let (s, lx) = match lx {
        Ok(s) => {
            let lx = (s.LxFlags & LX_FILE_METADATA_HAS_MODE != 0).then_some(s.LxMode);
            (
                FILE_STAT_INFORMATION {
                    FileId: s.FileId,
                    CreationTime: s.CreationTime,
                    LastAccessTime: s.LastAccessTime,
                    LastWriteTime: s.LastWriteTime,
                    ChangeTime: s.ChangeTime,
                    AllocationSize: s.AllocationSize,
                    EndOfFile: s.EndOfFile,
                    FileAttributes: s.FileAttributes,
                    ReparseTag: s.ReparseTag,
                    NumberOfLinks: s.NumberOfLinks,
                    EffectiveAccess: s.EffectiveAccess,
                },
                lx,
            )
        }
        Err(Errno::INVAL | Errno::NOTSUP) => (
            nt::query::<FILE_STAT_INFORMATION>(fd, FileStatInformation)?,
            None,
        ),
        Err(e) => return Err(e),
    };
    Ok(Stat {
        dev: id.VolumeSerialNumber,
        ino: fold_id(&id.FileId.Identifier),
        size: s.EndOfFile.max(0) as u64,
        alloc: s.AllocationSize.max(0) as u64,
        atime: nt_to_unix_ns(s.LastAccessTime),
        mtime: nt_to_unix_ns(s.LastWriteTime),
        ctime: nt_to_unix_ns(s.ChangeTime),
        mode: mode_of(s.FileAttributes, s.ReparseTag, lx),
        nlink: s.NumberOfLinks,
    })
}

pub(crate) fn statat_raw(dir: BorrowedFd<'_>, name: &str) -> Result<Stat, Errno> {
    let fd = open_for(
        dir,
        name,
        FILE_READ_ATTRIBUTES | FILE_READ_EA | SYNCHRONIZE,
        0,
    )?;
    fstat_raw(fd.as_fd())
}
