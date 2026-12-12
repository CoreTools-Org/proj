// the part of winfsp's native user-mode api the guest uses, loaded from the installed winfsp dll at run time
use std::{ffi::c_void, io, os::windows::ffi::OsStrExt, path::PathBuf, sync::OnceLock};
use windows_sys::{
    Win32::{
        Foundation::{HMODULE, NTSTATUS},
        Security::PSECURITY_DESCRIPTOR,
        System::{
            IO::IO_STATUS_BLOCK,
            LibraryLoader::{GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW},
        },
    },
    core::PWSTR,
};

pub type Fs = c_void;
pub type Ctx = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VolumeParams {
    pub version: u16,
    pub sector_size: u16,
    pub sectors_per_allocation_unit: u16,
    pub max_component_length: u16,
    pub volume_creation_time: u64,
    pub volume_serial_number: u32,
    pub transact_timeout: u32,
    pub irp_timeout: u32,
    pub irp_capacity: u32,
    pub file_info_timeout: u32,
    pub flags: u32,
    pub prefix: [u16; 192],
    pub file_system_name: [u16; 16],
    pub flags2: u32,
    pub volume_info_timeout: u32,
    pub dir_info_timeout: u32,
    pub security_timeout: u32,
    pub stream_info_timeout: u32,
    pub ea_timeout: u32,
    pub fsext_control_code: u32,
    pub reserved32: [u32; 1],
    pub reserved64: [u64; 2],
}

const _: () = assert!(std::mem::size_of::<VolumeParams>() == 504);

// bit positions of FSP_FSCTL_VOLUME_PARAMS's first flag word
pub mod vp {
    pub const CASE_SENSITIVE_SEARCH: u32 = 1 << 0;
    pub const CASE_PRESERVED_NAMES: u32 = 1 << 1;
    pub const UNICODE_ON_DISK: u32 = 1 << 2;
    pub const REPARSE_POINTS: u32 = 1 << 4;
    pub const UM_FILE_CONTEXT_IS_USER_CONTEXT2: u32 = 1 << 16;
    pub const DIRECTORY_MARKER_AS_NEXT_OFFSET: u32 = 1 << 27;
    pub const SUPPORTS_POSIX_UNLINK_RENAME: u32 = 1 << 29;
    pub const POST_DISPOSITION_WHEN_NECESSARY_ONLY: u32 = 1 << 30;
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct FileInfo {
    pub file_attributes: u32,
    pub reparse_tag: u32,
    pub allocation_size: u64,
    pub file_size: u64,
    pub creation_time: u64,
    pub last_access_time: u64,
    pub last_write_time: u64,
    pub change_time: u64,
    pub index_number: u64,
    pub hard_links: u32,
    pub ea_size: u32,
}

const _: () = assert!(std::mem::size_of::<FileInfo>() == 72);

#[repr(C)]
pub struct DirInfoHead {
    pub size: u16,
    pub file_info: FileInfo,
    pub next_offset: u64,
    pub padding: [u8; 16],
}

const _: () = assert!(std::mem::size_of::<DirInfoHead>() == 104);

#[repr(C)]
pub struct VolumeInfo {
    pub total_size: u64,
    pub free_size: u64,
    pub volume_label_length: u16,
    pub volume_label: [u16; 32],
}

const _: () = assert!(std::mem::size_of::<VolumeInfo>() == 88);

#[repr(C)]
pub struct NotifyHead {
    pub size: u16,
    pub filter: u32,
    pub action: u32,
}

pub const CLEANUP_DELETE: u32 = 0x01;

type Op = Option<unsafe extern "system" fn()>;

// FSP_FILE_SYSTEM_INTERFACE: 33 named operations followed by reserved slots, 64 pointers in all
#[repr(C)]
pub struct Interface {
    pub get_volume_info: Option<unsafe extern "system" fn(*mut Fs, *mut VolumeInfo) -> NTSTATUS>,
    pub set_volume_label: Op,
    pub get_security_by_name: Option<
        unsafe extern "system" fn(
            *mut Fs,
            PWSTR,
            *mut u32,
            PSECURITY_DESCRIPTOR,
            *mut usize,
        ) -> NTSTATUS,
    >,
    pub create: Option<
        unsafe extern "system" fn(
            *mut Fs,
            PWSTR,
            u32,
            u32,
            u32,
            PSECURITY_DESCRIPTOR,
            u64,
            *mut Ctx,
            *mut FileInfo,
        ) -> NTSTATUS,
    >,
    pub open: Option<
        unsafe extern "system" fn(*mut Fs, PWSTR, u32, u32, *mut Ctx, *mut FileInfo) -> NTSTATUS,
    >,
    pub overwrite:
        Option<unsafe extern "system" fn(*mut Fs, Ctx, u32, u8, u64, *mut FileInfo) -> NTSTATUS>,
    pub cleanup: Option<unsafe extern "system" fn(*mut Fs, Ctx, PWSTR, u32)>,
    pub close: Option<unsafe extern "system" fn(*mut Fs, Ctx)>,
    pub read: Option<
        unsafe extern "system" fn(*mut Fs, Ctx, *mut c_void, u64, u32, *mut u32) -> NTSTATUS,
    >,
    pub write: Option<
        unsafe extern "system" fn(
            *mut Fs,
            Ctx,
            *mut c_void,
            u64,
            u32,
            u8,
            u8,
            *mut u32,
            *mut FileInfo,
        ) -> NTSTATUS,
    >,
    pub flush: Option<unsafe extern "system" fn(*mut Fs, Ctx, *mut FileInfo) -> NTSTATUS>,
    pub get_file_info: Option<unsafe extern "system" fn(*mut Fs, Ctx, *mut FileInfo) -> NTSTATUS>,
    pub set_basic_info: Option<
        unsafe extern "system" fn(*mut Fs, Ctx, u32, u64, u64, u64, u64, *mut FileInfo) -> NTSTATUS,
    >,
    pub set_file_size:
        Option<unsafe extern "system" fn(*mut Fs, Ctx, u64, u8, *mut FileInfo) -> NTSTATUS>,
    pub can_delete: Op,
    pub rename: Option<unsafe extern "system" fn(*mut Fs, Ctx, PWSTR, PWSTR, u8) -> NTSTATUS>,
    pub get_security: Option<
        unsafe extern "system" fn(*mut Fs, Ctx, PSECURITY_DESCRIPTOR, *mut usize) -> NTSTATUS,
    >,
    pub set_security:
        Option<unsafe extern "system" fn(*mut Fs, Ctx, u32, PSECURITY_DESCRIPTOR) -> NTSTATUS>,
    pub read_directory: Option<
        unsafe extern "system" fn(
            *mut Fs,
            Ctx,
            PWSTR,
            PWSTR,
            *mut c_void,
            u32,
            *mut u32,
        ) -> NTSTATUS,
    >,
    pub resolve_reparse_points: Option<
        unsafe extern "system" fn(
            *mut Fs,
            PWSTR,
            u32,
            u8,
            *mut IO_STATUS_BLOCK,
            *mut c_void,
            *mut usize,
        ) -> NTSTATUS,
    >,
    pub get_reparse_point:
        Option<unsafe extern "system" fn(*mut Fs, Ctx, PWSTR, *mut c_void, *mut usize) -> NTSTATUS>,
    pub set_reparse_point:
        Option<unsafe extern "system" fn(*mut Fs, Ctx, PWSTR, *mut c_void, usize) -> NTSTATUS>,
    pub delete_reparse_point:
        Option<unsafe extern "system" fn(*mut Fs, Ctx, PWSTR, *mut c_void, usize) -> NTSTATUS>,
    pub get_stream_info: Op,
    pub get_dir_info_by_name: Op,
    pub control: Op,
    pub set_delete: Option<unsafe extern "system" fn(*mut Fs, Ctx, PWSTR, u8) -> NTSTATUS>,
    pub create_ex: Op,
    pub overwrite_ex: Op,
    pub get_ea: Op,
    pub set_ea: Op,
    pub obsolete0: Op,
    pub dispatcher_stopped: Option<unsafe extern "system" fn(*mut Fs, u8)>,
    pub reserved: [Op; 31],
}

const _: () = assert!(std::mem::size_of::<Interface>() == 64 * std::mem::size_of::<usize>());

pub type GetReparseByName =
    unsafe extern "system" fn(*mut Fs, *mut c_void, PWSTR, u8, *mut c_void, *mut usize) -> NTSTATUS;

pub struct Api {
    pub create: unsafe extern "system" fn(
        PWSTR,
        *const VolumeParams,
        *const Interface,
        *mut *mut Fs,
    ) -> NTSTATUS,
    pub delete: unsafe extern "system" fn(*mut Fs),
    pub set_mount_point_ex:
        unsafe extern "system" fn(*mut Fs, PWSTR, PSECURITY_DESCRIPTOR) -> NTSTATUS,
    pub start_dispatcher: unsafe extern "system" fn(*mut Fs, u32) -> NTSTATUS,
    pub stop_dispatcher: unsafe extern "system" fn(*mut Fs),
    pub add_dir_info: unsafe extern "system" fn(*mut DirInfoHead, *mut c_void, u32, *mut u32) -> u8,
    pub find_reparse_point:
        unsafe extern "system" fn(*mut Fs, GetReparseByName, *mut c_void, PWSTR, *mut u32) -> u8,
    pub resolve_reparse_points: unsafe extern "system" fn(
        *mut Fs,
        GetReparseByName,
        *mut c_void,
        PWSTR,
        u32,
        u8,
        *mut IO_STATUS_BLOCK,
        *mut c_void,
        *mut usize,
    ) -> NTSTATUS,
    pub notify_begin: unsafe extern "system" fn(*mut Fs, u32) -> NTSTATUS,
    pub notify: unsafe extern "system" fn(*mut Fs, *mut NotifyHead, usize) -> NTSTATUS,
    pub notify_end: unsafe extern "system" fn(*mut Fs) -> NTSTATUS,
    pub version: unsafe extern "system" fn(*mut u32) -> NTSTATUS,
}

// the user context pointer sits after the leading u16 version, at pointer alignment
pub unsafe fn user_context(fs: *mut Fs) -> *mut c_void {
    // safety: fs is a live FSP_FILE_SYSTEM whose second field is the user context.
    unsafe {
        *fs.cast::<u8>()
            .add(std::mem::size_of::<usize>())
            .cast::<*mut c_void>()
    }
}

pub unsafe fn set_user_context(fs: *mut Fs, v: *mut c_void) {
    // safety: as above; the field is written once before the dispatcher starts.
    unsafe {
        *fs.cast::<u8>()
            .add(std::mem::size_of::<usize>())
            .cast::<*mut c_void>() = v
    };
}

fn install_dir() -> Option<PathBuf> {
    use crate::sys::windows::registry;
    registry::local_machine_string(r"SOFTWARE\WOW6432Node\WinFsp", "InstallDir")
        .or_else(|| registry::local_machine_string(r"SOFTWARE\WinFsp", "InstallDir"))
        .map(PathBuf::from)
}

fn dll_name() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "winfsp-a64.dll"
    } else {
        "winfsp-x64.dll"
    }
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

fn sym(lib: HMODULE, name: &str) -> Result<unsafe extern "system" fn() -> isize, String> {
    let c = std::ffi::CString::new(name).map_err(|_| name.to_owned())?;
    // safety: lib is a loaded module and c a nul-terminated symbol name.
    unsafe { GetProcAddress(lib, c.as_ptr().cast()) }.ok_or_else(|| format!("winfsp has no {name}"))
}

// safety: T must be the function pointer type winfsp.h declares for the symbol p was resolved from
unsafe fn fn_cast<T: Copy>(p: unsafe extern "system" fn() -> isize) -> T {
    const { assert!(std::mem::size_of::<T>() == std::mem::size_of::<usize>()) };
    // safety: both are function pointers of one size; the caller vouches for the signature.
    unsafe { std::mem::transmute_copy(&p) }
}

fn load_api() -> Result<Api, String> {
    let dir = install_dir().ok_or("WinFsp is not installed; install it from https://winfsp.dev")?;
    let path = dir.join("bin").join(dll_name());
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // safety: wide is a nul-terminated path; the module stays loaded for the life of the process.
    let lib = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            LOAD_WITH_ALTERED_SEARCH_PATH,
        )
    };
    if lib.is_null() {
        return Err(format!(
            "cannot load {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    macro_rules! f {
        ($n:literal) => {
            // safety: the exported symbol has exactly the signature winfsp.h declares for it.
            unsafe { fn_cast(sym(lib, $n)?) }
        };
    }
    Ok(Api {
        create: f!("FspFileSystemCreate"),
        delete: f!("FspFileSystemDelete"),
        set_mount_point_ex: f!("FspFileSystemSetMountPointEx"),
        start_dispatcher: f!("FspFileSystemStartDispatcher"),
        stop_dispatcher: f!("FspFileSystemStopDispatcher"),
        add_dir_info: f!("FspFileSystemAddDirInfo"),
        find_reparse_point: f!("FspFileSystemFindReparsePoint"),
        resolve_reparse_points: f!("FspFileSystemResolveReparsePoints"),
        notify_begin: f!("FspFileSystemNotifyBegin"),
        notify: f!("FspFileSystemNotify"),
        notify_end: f!("FspFileSystemNotifyEnd"),
        version: f!("FspVersion"),
    })
}

pub fn api() -> io::Result<&'static Api> {
    API.get_or_init(load_api)
        .as_ref()
        .map_err(|e| io::Error::new(io::ErrorKind::NotFound, e.clone()))
}

// (major, minor) of the installed winfsp
pub fn version() -> io::Result<(u32, u32)> {
    let a = api()?;
    let mut v = 0u32;
    // safety: v is valid for writes.
    let s = unsafe { (a.version)(&mut v) };
    if s < 0 {
        return Err(io::Error::other(format!("FspVersion failed: {s:#x}")));
    }
    Ok((v >> 16, v & 0xffff))
}
