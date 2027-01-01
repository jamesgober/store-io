//! Thin wrappers over the Win32 and ntdll calls this backend uses.
//!
//! This is the only module with `unsafe`. Each wrapper does one call, turns
//! `FALSE` / `INVALID_HANDLE_VALUE` / a failing `NTSTATUS` into an
//! [`OsError`], and never allocates on the data path (`write_file`,
//! `read_file`, `get_queued`, `overlapped_result`, `flush_data`).

use core::ffi::c_void;
use core::mem::offset_of;
use core::ops::ControlFlow;
use core::ptr;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use store_io_core::error::{OsError, OsErrorSource};
use store_io_platform::RawResult;
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NAMES_INFORMATION, FILE_NO_INTERMEDIATE_BUFFERING,
    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT,
    FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT, FileFsFullSizeInformation,
    FileNamesInformation, FileRenameInformation, FileRenameInformationEx, NtCreateFile,
    NtFlushBuffersFileEx, NtQueryDirectoryFile, NtQueryVolumeInformationFile, NtSetInformationFile,
};
use windows_sys::Wdk::System::SystemServices::{FILE_FS_FULL_SIZE_INFORMATION, RtlGetVersion};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT, ERROR_DELETE_PENDING,
    ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_INVALID_NAME, ERROR_INVALID_PARAMETER,
    ERROR_IO_PENDING, ERROR_REPARSE_POINT_ENCOUNTERED, FALSE, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError,
    STATUS_DELETE_PENDING, STATUS_FILE_DELETED, STATUS_FILE_IS_A_DIRECTORY,
    STATUS_INVALID_PARAMETER, STATUS_NO_MORE_FILES, STATUS_NO_SUCH_FILE,
    STATUS_OBJECT_NAME_COLLISION, STATUS_REPARSE_POINT_ENCOUNTERED, TRUE, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_NO_BUFFERING, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, FILE_ID_INFO,
    FILE_INFO_BY_HANDLE_CLASS, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo, FileDispositionInfo, FileIdInfo,
    FlushFileBuffers, GetDriveTypeW, GetFileInformationByHandle, GetFileInformationByHandleEx,
    GetFileSizeEx, GetFinalPathNameByHandleW, GetVolumeInformationByHandleW,
    GetVolumeNameForVolumeMountPointW, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    LockFileEx, OPEN_EXISTING, ReOpenFile, ReadFile, SYNCHRONIZE,
    SetFileCompletionNotificationModes, SetFileInformationByHandle, UnlockFileEx, VOLUME_NAME_DOS,
    VOLUME_NAME_GUID, WriteFile,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, CreateIoCompletionPort, DeviceIoControl, GetOverlappedResult,
    GetQueuedCompletionStatusEx, IO_STATUS_BLOCK, OVERLAPPED, OVERLAPPED_ENTRY,
    PostQueuedCompletionStatus,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemFirmwareTable, OSVERSIONINFOW};
use windows_sys::Win32::System::SystemServices::FLUSH_FLAGS_FILE_DATA_SYNC_ONLY;
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE};
use windows_sys::Win32::System::WindowsProgramming::{
    FILE_SKIP_COMPLETION_PORT_ON_SUCCESS, FILE_SKIP_SET_EVENT_ON_HANDLE,
};

/// Share mode used for every open: exclusivity is the ownership lock's job.
pub const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// Offset of the one-byte ownership-lock sentinel: 2^63 − 2, beyond any
/// possible file data, so the lock never blocks the backend's own I/O.
pub const LOCK_SENTINEL_OFFSET: u64 = (1u64 << 63) - 2;

/// An owned kernel handle, closed on drop.
#[derive(Debug)]
pub struct Handle(HANDLE);

// SAFETY: a Win32 handle is a process-wide token; the kernel serialises use
// from any thread, and the handle is closed exactly once by `Drop`.
unsafe impl Send for Handle {}
// SAFETY: as above; `&Handle` only lends the raw value to kernel calls.
unsafe impl Sync for Handle {}

impl Handle {
    /// The raw value, for kernel calls; valid while `self` lives.
    #[inline]
    #[must_use]
    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid handle owned by this value; it is
        // closed once (CloseHandle contract). A close failure cannot be
        // recovered from in Drop and the handle is dead either way.
        let _close_status = unsafe { CloseHandle(self.0) };
    }
}

/// The calling thread's last Win32 error.
#[must_use]
pub fn last_error() -> OsError {
    // SAFETY: GetLastError has no preconditions.
    let code = unsafe { GetLastError() };
    win32(code)
}

/// A Win32 error as an [`OsError`].
#[must_use]
pub fn win32(code: u32) -> OsError {
    OsError {
        code: code as i32,
        source: OsErrorSource::Win32,
    }
}

/// An NTSTATUS as an [`OsError`].
#[must_use]
pub fn nt(status: i32) -> OsError {
    OsError {
        code: status,
        source: OsErrorSource::NtStatus,
    }
}

/// NUL-terminated UTF-16 for a path.
#[must_use]
pub fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// NUL-terminated UTF-16 for a string.
#[must_use]
pub fn wide_str(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

// The NTSTATUS a failed call left in the thread's environment block, set
// with its Win32 error (`CreateFileW` and `SetFileInformationByHandle` set
// both). Exported by ntdll since Windows
// XP; windows-sys does not bind it.
mod ntdll {
    use windows_sys::Win32::Foundation::NTSTATUS;
    windows_link::link!("ntdll.dll" "system" fn RtlGetLastNtStatus() -> NTSTATUS);
}
use ntdll::RtlGetLastNtStatus;

/// The calling thread's last Win32 error and the NTSTATUS behind it, read
/// together at once after a failed call: the next call may replace both.
fn last_failure() -> (u32, NTSTATUS) {
    // SAFETY: GetLastError and RtlGetLastNtStatus have no preconditions;
    // each reads a field of the calling thread's environment block.
    unsafe { (GetLastError(), RtlGetLastNtStatus()) }
}

/// Whether a failure met a file being deleted (delete-pending: a remove's
/// handle not yet closed, or a legacy delete whose file is still open). The
/// call fails `ERROR_ACCESS_DENIED` as a refusal does; the NTSTATUS it
/// left, `STATUS_DELETE_PENDING`, tells the two apart.
fn delete_pending(code: u32, status: NTSTATUS) -> bool {
    code == ERROR_ACCESS_DENIED && status == STATUS_DELETE_PENDING
}

/// Whether a failure met a file whose delete through another handle had
/// just finished (`ERROR_ACCESS_DENIED` with `STATUS_FILE_DELETED`).
fn file_deleted(code: u32, status: NTSTATUS) -> bool {
    code == ERROR_ACCESS_DENIED && status == STATUS_FILE_DELETED
}

/// How often a call by name is made before a file deleted under it counts
/// as a refusal ([`by_name`]).
const BY_NAME_TRIES: u32 = 16;

/// Makes `call`, which opens a file by its name, again while it
/// finds the file deleted since it looked the name up ([`file_deleted`];
/// rare: seen on NTFS under load). The name may be gone by then, or, after
/// a rename over it, name another file: only another look tells. Each try
/// that ends so met another delete that had just finished, so the tries are
/// made at once, [`BY_NAME_TRIES`] at most; then the failure is told as it
/// came, `ERROR_ACCESS_DENIED`. A real refusal has another status and is
/// told at once.
fn by_name<T>(mut call: impl FnMut() -> Result<T, (u32, NTSTATUS)>) -> Result<T, (u32, NTSTATUS)> {
    let mut made = call();
    for _ in 1..BY_NAME_TRIES {
        match made {
            Err((code, status)) if file_deleted(code, status) => made = call(),
            _ => break,
        }
    }
    made
}

/// The Win32 error a failed `CreateFileW` or [`open_at`] of `disposition`
/// reports. A delete-pending name
/// ([`delete_pending`]) is gone to an open of an existing file
/// (`ERROR_FILE_NOT_FOUND`: a read racing a remove takes effect after it)
/// and `ERROR_DELETE_PENDING` to any other disposition. Every other
/// failure is kept as it is.
fn open_error(code: u32, status: NTSTATUS, disposition: u32) -> u32 {
    if !delete_pending(code, status) {
        code
    } else if disposition == OPEN_EXISTING {
        ERROR_FILE_NOT_FOUND
    } else {
        ERROR_DELETE_PENDING
    }
}

/// The Win32 error a failed call on an open handle reports: a
/// delete-pending file or rename target ([`delete_pending`]) as
/// `ERROR_DELETE_PENDING`; a file already deleted through another handle
/// (`ERROR_ACCESS_DENIED` with `STATUS_FILE_DELETED`: a remove whose open
/// raced another remove, which closed first) as gone,
/// `ERROR_FILE_NOT_FOUND`; every other failure as it is.
fn handle_error(code: u32, status: NTSTATUS) -> u32 {
    if delete_pending(code, status) {
        ERROR_DELETE_PENDING
    } else if file_deleted(code, status) {
        ERROR_FILE_NOT_FOUND
    } else {
        code
    }
}

/// The Win32 error a failed `ReOpenFile` reports: a file deleted through
/// another handle (`STATUS_FILE_DELETED`) or delete-pending is gone
/// (`ERROR_FILE_NOT_FOUND`), as for an open of an existing file; every
/// other failure as it is. (NTFS reopens such files without failing; the
/// mapping holds for a file system that refuses.)
fn reopen_error(code: u32, status: NTSTATUS) -> u32 {
    if file_deleted(code, status) {
        ERROR_FILE_NOT_FOUND
    } else {
        open_error(code, status, OPEN_EXISTING)
    }
}

/// The calling thread's last error after a failed call on an open handle,
/// through [`handle_error`].
fn handle_failure() -> OsError {
    let (code, status) = last_failure();
    win32(handle_error(code, status))
}

/// `CreateFileW` with no security attributes and no template.
///
/// # Errors
///
/// The Win32 error; a delete-pending name as gone when opening an existing
/// file, else `ERROR_DELETE_PENDING` ([`open_error`]). A file deleted while
/// the open was under way is not a failure yet: the name is looked up again
/// ([`by_name`]).
pub fn create_file(
    path: &Path,
    access: u32,
    share: u32,
    disposition: u32,
    flags: u32,
) -> RawResult<Handle> {
    let w = wide(path);
    by_name(|| {
        // SAFETY: `w` is a NUL-terminated UTF-16 string that outlives the
        // call; null security attributes and template are documented as
        // allowed.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                access,
                share,
                ptr::null(),
                disposition,
                flags,
                ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            Err(last_failure())
        } else {
            Ok(Handle(h))
        }
    })
    .map_err(|(code, status)| win32(open_error(code, status, disposition)))
}

/// `ReOpenFile`: a second handle to the same file object's file, with its
/// own flags, without re-resolving the path.
///
/// # Errors
///
/// The Win32 error.
pub fn reopen(h: &Handle, access: u32, share: u32, flags: u32) -> RawResult<Handle> {
    // SAFETY: `h` is a live handle; the flags exclude attributes as the
    // ReOpenFile contract requires (callers pass FILE_FLAG_* only).
    let n = unsafe { ReOpenFile(h.raw(), access, share, flags) };
    if n == INVALID_HANDLE_VALUE {
        // An open of the existing file: a deleted one is gone.
        let (code, status) = last_failure();
        Err(win32(reopen_error(code, status)))
    } else {
        Ok(Handle(n))
    }
}

/// The Win32 error Windows gives for `status`: what `GetLastError` says
/// after the Win32 call that fails with it.
fn dos_error(status: NTSTATUS) -> u32 {
    // SAFETY: RtlNtStatusToDosError has no preconditions.
    unsafe { RtlNtStatusToDosError(status) }
}

/// The Win32 error `CreateFileW` gives where the open below it fails with
/// `status`: as [`dos_error`], but for a name taken, which it calls
/// `ERROR_FILE_EXISTS`, and a directory opened as a file, which it refuses.
fn create_error(status: NTSTATUS) -> u32 {
    match status {
        STATUS_OBJECT_NAME_COLLISION => ERROR_FILE_EXISTS,
        STATUS_FILE_IS_A_DIRECTORY => ERROR_ACCESS_DENIED,
        s => dos_error(s),
    }
}

/// `name` as the kernel takes it: counted, not NUL-terminated.
fn unicode(name: &[u16]) -> UNICODE_STRING {
    let bytes = (name.len() * 2) as u16;
    UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: name.as_ptr().cast_mut(),
    }
}

/// `NtCreateFile` of `name` (at most 255 characters) looked up in the
/// directory `dir` is open on, wherever its path leads now; the empty name
/// is the directory itself. A directory that was made a junction or a mount
/// point since it was opened (possible while it is empty) is not followed.
/// NTFS refuses that by itself (seen on Windows Server 2022 and 2025), so no
/// test there can see `OBJ_DONT_REPARSE`: it is asked for where a file
/// system would follow. A name that is one itself is opened as itself
/// (`FILE_OPEN_REPARSE_POINT`).
fn nt_open(
    dir: &Handle,
    name: &[u16],
    access: u32,
    disposition: u32,
    options: u32,
) -> Result<Handle, NTSTATUS> {
    match nt_create(dir, name, access, disposition, options, OBJ_DONT_REPARSE) {
        // Early builds of Windows 10 do not know the attribute.
        Err(STATUS_INVALID_PARAMETER) => {
            nt_open_then_check(dir, name, access, disposition, options)
        }
        r => r,
    }
}

/// [`nt_open`] without `OBJ_DONT_REPARSE`: what was opened counts only if
/// `dir` is seen to be no reparse point afterwards (every handle here can
/// read attributes: `CreateFileW` asks for that right too). A file made
/// elsewhere is removed again, if its handle may delete it (no test sees
/// that either: NTFS makes none).
fn nt_open_then_check(
    dir: &Handle,
    name: &[u16],
    access: u32,
    disposition: u32,
    options: u32,
) -> Result<Handle, NTSTATUS> {
    let h = nt_create(dir, name, access, disposition, options, 0)?;
    if not_turned(dir).is_ok() {
        return Ok(h);
    }
    if disposition == FILE_CREATE {
        let _removed = set_file_info(&h, FileDispositionInfo, [1u8]);
    }
    Err(STATUS_REPARSE_POINT_ENCOUNTERED)
}

/// Fails if the directory `dir` is open on was made a junction or a mount
/// point since it was opened, or cannot be asked.
pub fn not_turned(dir: &Handle) -> RawResult<()> {
    let (attributes, _tag) = attribute_tag(dir)?;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        Ok(())
    } else {
        Err(win32(ERROR_REPARSE_POINT_ENCOUNTERED))
    }
}

/// Opens, or makes, `name` in `dir` by [`nt_open_then_check`].
#[cfg(test)]
pub fn opened_then_checked(dir: &Handle, name: &str, make: bool) -> RawResult<()> {
    let name: Vec<u16> = name.encode_utf16().collect();
    let options = FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT;
    let how = if make { FILE_CREATE } else { FILE_OPEN };
    let access = windows_sys::Win32::Storage::FileSystem::DELETE;
    nt_open_then_check(dir, &name, access, how, options)
        .map(drop)
        .map_err(|status| win32(dos_error(status)))
}

/// `NtCreateFile` for [`nt_open`], with `attributes` besides
/// `OBJ_CASE_INSENSITIVE`.
fn nt_create(
    dir: &Handle,
    name: &[u16],
    access: u32,
    disposition: u32,
    options: u32,
    attributes: u32,
) -> Result<Handle, NTSTATUS> {
    let object = unicode(name);
    let object_attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.raw(),
        ObjectName: &object,
        Attributes: OBJ_CASE_INSENSITIVE | attributes,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut handle: HANDLE = ptr::null_mut();
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: `object_attributes` points at `object`, which points at `name`, all
    // alive for the call and only read by it; `handle` and `io` are
    // writable; no allocation size and no extended attributes are given.
    // An open is synchronous: nothing is written after the call returned.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access | SYNCHRONIZE | FILE_READ_ATTRIBUTES,
            &object_attributes,
            &mut io,
            ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            SHARE_ALL,
            disposition,
            options,
            ptr::null(),
            0,
        )
    };
    if status < 0 {
        Err(status)
    } else {
        Ok(Handle(handle))
    }
}

/// Opens (`OPEN_EXISTING`) or creates (`CREATE_NEW`) the file `name` of the
/// directory `dir` is open on: [`create_file`] for a bare name, looked up
/// through the directory's handle and never through its path, which may
/// have been pointed elsewhere since. `flags` are `CreateFileW`'s, of which
/// those named here are known.
///
/// The kernel takes a name as it is given, where Win32 first rewrites it:
/// it drops trailing dots and spaces, and takes `\\`, `/` and `:` for more
/// than a name. Such a name is refused. A device name (`NUL`) is a plain
/// file's here: an existing one can be opened, and [`WinDir`] makes none.
///
/// [`WinDir`]: crate::WinDir
///
/// # Errors
///
/// As [`create_file`]; `ERROR_INVALID_NAME` for a name refused.
pub fn open_at(
    dir: &Handle,
    name: &str,
    access: u32,
    disposition: u32,
    flags: u32,
) -> RawResult<Handle> {
    let more_than_a_name = |b: u8| matches!(b, b'\\' | b'/' | b':' | 0);
    let name: Vec<u16> = match name {
        "" => return Err(win32(ERROR_INVALID_NAME)),
        n if n.ends_with(['.', ' ']) || n.bytes().any(more_than_a_name) => {
            return Err(win32(ERROR_INVALID_NAME));
        }
        n => n.encode_utf16().collect(),
    };
    if name.len() > 255 {
        return Err(win32(ERROR_INVALID_NAME));
    }
    let mut options = if flags & FILE_FLAG_BACKUP_SEMANTICS == 0 {
        FILE_NON_DIRECTORY_FILE
    } else {
        FILE_OPEN_FOR_BACKUP_INTENT
    };
    for (flag, option) in [
        (FILE_FLAG_OPEN_REPARSE_POINT, FILE_OPEN_REPARSE_POINT),
        (FILE_FLAG_NO_BUFFERING, FILE_NO_INTERMEDIATE_BUFFERING),
    ] {
        if flags & flag != 0 {
            options |= option;
        }
    }
    if flags & FILE_FLAG_OVERLAPPED == 0 {
        options |= FILE_SYNCHRONOUS_IO_NONALERT;
    }
    let how = if disposition == CREATE_NEW {
        FILE_CREATE
    } else {
        FILE_OPEN
    };
    by_name(|| nt_open(dir, &name, access, how, options).map_err(|s| (create_error(s), s)))
        .map_err(|(code, status)| win32(open_error(code, status, disposition)))
}

/// `name`, one component of a path, for a call through its directory's
/// handle.
///
/// # Errors
///
/// `ERROR_INVALID_NAME` for one that is empty, too long or more than a name.
fn component(name: &OsStr) -> RawResult<Vec<u16>> {
    let name: Vec<u16> = name.encode_wide().collect();
    let more_than_a_name = |c: &u16| [0, b'\\', b'/', b':'].map(u16::from).contains(c);
    if name.is_empty() || name.len() > 255 || name.iter().any(more_than_a_name) {
        Err(win32(ERROR_INVALID_NAME))
    } else {
        Ok(name)
    }
}

/// Makes the directory `name` in the directory `parent` is open on, and
/// opens it: `CreateDirectoryW` through the parent's handle. `None` where
/// the name is taken.
///
/// # Errors
///
/// The Win32 error; a name being deleted as `ERROR_DELETE_PENDING`;
/// `ERROR_INVALID_NAME` for more than a name.
pub fn make_directory_at(parent: &Handle, name: &OsStr, access: u32) -> RawResult<Option<Handle>> {
    let name = component(name)?;
    let made = by_name(|| {
        nt_open(
            parent,
            &name,
            access,
            FILE_CREATE,
            FILE_DIRECTORY_FILE
                | FILE_OPEN_REPARSE_POINT
                | FILE_OPEN_FOR_BACKUP_INTENT
                | FILE_SYNCHRONOUS_IO_NONALERT,
        )
        .map_err(|s| (create_error(s), s))
    });
    match made {
        Ok(h) => Ok(Some(h)),
        Err((ERROR_FILE_EXISTS, _)) => Ok(None),
        Err((code, status)) => Err(win32(open_error(code, status, CREATE_NEW))),
    }
}

/// Opens what `name` names in the directory `parent` is open on, a file or
/// a directory, a reparse point as itself.
///
/// # Errors
///
/// As [`create_file`] for an existing file; `ERROR_INVALID_NAME` for more
/// than a name.
pub fn open_directory_at(parent: &Handle, name: &OsStr, access: u32) -> RawResult<Handle> {
    let name = component(name)?;
    by_name(|| {
        nt_open(
            parent,
            &name,
            access,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_SYNCHRONOUS_IO_NONALERT,
        )
        .map_err(|s| (create_error(s), s))
    })
    .map_err(|(code, status)| win32(open_error(code, status, OPEN_EXISTING)))
}

/// Which rename [`rename_at`] asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameHow {
    /// `FileRenameInformationEx` with these `FILE_RENAME_FLAG_*`.
    Flags(u32),
    /// `FileRenameInformation`, replacing the target or not.
    Legacy {
        /// Whether an existing target is replaced.
        replace: bool,
    },
}

/// Renames the open `file` to the bare `name` in the directory `dir` is
/// open on, wherever its path leads now.
///
/// `SetFileInformationByHandle` will not do: it refuses a record that names
/// a directory, and looks a bare name up in the process's current one (seen
/// on Windows Server 2022 and 2025).
///
/// # Errors
///
/// The Win32 error, as [`set_file_info`] gives it.
pub fn rename_at(file: &Handle, how: RenameHow, dir: &Handle, name: &str) -> RawResult<()> {
    let (class, first) = match how {
        RenameHow::Flags(f) => (FileRenameInformationEx, f),
        RenameHow::Legacy { replace } => (FileRenameInformation, u32::from(replace)),
    };
    let record = rename_record(first, dir, name);
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: `record` is a readable FILE_RENAME_INFORMATION with its name,
    // aligned to 8, alive for the call; `io` is writable. The I/O manager
    // waits inside the call on an overlapped handle too.
    let status = unsafe {
        NtSetInformationFile(
            file.raw(),
            &mut io,
            record.as_ptr().cast::<c_void>(),
            size_of_val(record.as_slice()) as u32,
            class,
        )
    };
    if status < 0 {
        Err(win32(handle_error(dos_error(status), status)))
    } else {
        Ok(())
    }
}

/// A `FILE_RENAME_INFORMATION` record, laid out by hand because the
/// structure ends in a flexible array: a union of `ReplaceIfExists`
/// (`BOOLEAN`) and `Flags` (`u32`), of which writing the `u32` covers both
/// readings, the directory, the name's length in bytes, the name.
fn rename_record(first: u32, dir: &Handle, name: &str) -> Vec<u64> {
    let name: Vec<u16> = name.encode_utf16().collect();
    let name_off = offset_of!(FILE_RENAME_INFORMATION, FileName);
    let len = (name_off + name.len() * 2).max(size_of::<FILE_RENAME_INFORMATION>());
    let mut bytes = vec![0u8; len.next_multiple_of(8)];
    let mut put = |at: usize, b: &[u8]| bytes[at..at + b.len()].copy_from_slice(b);
    put(0, &first.to_ne_bytes());
    put(
        offset_of!(FILE_RENAME_INFORMATION, RootDirectory),
        &dir.raw().addr().to_ne_bytes(),
    );
    put(
        offset_of!(FILE_RENAME_INFORMATION, FileNameLength),
        &((name.len() * 2) as u32).to_ne_bytes(),
    );
    for (i, ch) in name.iter().enumerate() {
        put(name_off + i * 2, &ch.to_ne_bytes());
    }
    bytes
        .chunks_exact(8)
        .map(|c| u64::from_ne_bytes(core::array::from_fn(|i| c[i])))
        .collect()
}

/// Hands `each` the names of the directory `dir` is open on that match
/// `pattern` (`*` for any run of characters), `.` and `..` included, through
/// a handle of the listing's own, so that two never share a position.
///
/// # Errors
///
/// The Win32 error.
pub fn names_at(
    dir: &Handle,
    pattern: &str,
    mut each: impl FnMut(&[u16]) -> ControlFlow<()>,
) -> RawResult<()> {
    let listed = |s: NTSTATUS| win32(dos_error(s));
    let own = nt_open(
        dir,
        &[],
        FILE_LIST_DIRECTORY,
        FILE_OPEN,
        FILE_DIRECTORY_FILE | FILE_OPEN_FOR_BACKUP_INTENT | FILE_SYNCHRONOUS_IO_NONALERT,
    )
    .map_err(listed)?;
    let pattern: Vec<u16> = pattern.encode_utf16().collect();
    let pattern = unicode(&pattern);
    let mut buf = vec![0u64; 1024];
    let mut first = true;
    loop {
        let mut io = IO_STATUS_BLOCK::default();
        // SAFETY: `own` is a synchronous handle, so the call has finished
        // when it returns; `buf` is writable with its true length and
        // aligned to 8; `pattern` and `io` outlive the call.
        let status = unsafe {
            NtQueryDirectoryFile(
                own.raw(),
                ptr::null_mut(),
                None,
                ptr::null(),
                &mut io,
                buf.as_mut_ptr().cast::<c_void>(),
                size_of_val(buf.as_slice()) as u32,
                FileNamesInformation,
                false,
                &pattern,
                first,
            )
        };
        match status {
            // No (further) match; a volume's root has no `.` either.
            STATUS_NO_MORE_FILES | STATUS_NO_SUCH_FILE => return Ok(()),
            s if s < 0 => return Err(listed(s)),
            _ => {}
        }
        first = false;
        let filled: Vec<u8> = buf.iter().flat_map(|w| w.to_ne_bytes()).collect();
        let filled = &filled[..io.Information.min(filled.len())];
        if names_in(filled, &mut each).is_break() {
            return Ok(());
        }
    }
}

/// The names in a buffer of `FILE_NAMES_INFORMATION` entries; one that does
/// not lie whole inside it ends the list.
fn names_in(buf: &[u8], each: &mut impl FnMut(&[u16]) -> ControlFlow<()>) -> ControlFlow<()> {
    let u32_at = |at: usize| {
        let b = buf.get(at..at + 4)?;
        Some(u32::from_ne_bytes(core::array::from_fn(|i| b[i])) as usize)
    };
    let mut at = 0;
    loop {
        let entry = u32_at(at + offset_of!(FILE_NAMES_INFORMATION, NextEntryOffset)).zip(u32_at(
            at + offset_of!(FILE_NAMES_INFORMATION, FileNameLength),
        ));
        let Some((next, len)) = entry else {
            return ControlFlow::Continue(());
        };
        let start = at + offset_of!(FILE_NAMES_INFORMATION, FileName);
        let Some(name) = buf.get(start..start + len) else {
            return ControlFlow::Continue(());
        };
        let name: Vec<u16> = name
            .chunks_exact(2)
            .map(|c| u16::from_ne_bytes([c[0], c[1]]))
            .collect();
        each(&name)?;
        if next == 0 {
            return ControlFlow::Continue(());
        }
        at += next;
    }
}

/// Bytes the caller may still write to the volume holding `h`, its quota
/// counted (`FileFsFullSizeInformation`, as `GetDiskFreeSpaceExW` reads it).
///
/// # Errors
///
/// The Win32 error.
pub fn free_space(h: &Handle) -> RawResult<u64> {
    let mut v = FILE_FS_FULL_SIZE_INFORMATION::default();
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: `v` is a correctly sized, writable record of the class, `io`
    // is writable; a volume query is synchronous.
    let status = unsafe {
        NtQueryVolumeInformationFile(
            h.raw(),
            &mut io,
            ptr::addr_of_mut!(v).cast::<c_void>(),
            size_of::<FILE_FS_FULL_SIZE_INFORMATION>() as u32,
            FileFsFullSizeInformation,
        )
    };
    if status < 0 {
        return Err(win32(dos_error(status)));
    }
    let units = u64::try_from(v.CallerAvailableAllocationUnits).unwrap_or(0);
    Ok(units
        .saturating_mul(u64::from(v.SectorsPerAllocationUnit))
        .saturating_mul(u64::from(v.BytesPerSector)))
}

/// File attributes and reparse tag of an open handle. A failure takes the
/// handle mapping ([`handle_error`]): a file deleted through another handle
/// is `ERROR_FILE_NOT_FOUND`.
///
/// # Errors
///
/// The Win32 error.
pub fn attribute_tag(h: &Handle) -> RawResult<(u32, u32)> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO {
        FileAttributes: 0,
        ReparseTag: 0,
    };
    // SAFETY: `info` is a correctly sized, writable FILE_ATTRIBUTE_TAG_INFO
    // matching the FileAttributeTagInfo class; it holds only integers.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            h.raw(),
            FileAttributeTagInfo,
            ptr::addr_of_mut!(info).cast::<c_void>(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    let tagged = if ok != FALSE {
        Ok((info.FileAttributes, info.ReparseTag))
    } else {
        Err(handle_failure())
    };
    with_basic_fallback(tagged, || {
        let mut b = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `b` is a correctly sized, writable
        // BY_HANDLE_FILE_INFORMATION; it holds only integers.
        if unsafe { GetFileInformationByHandle(h.raw(), &mut b) } == FALSE {
            Err(handle_failure())
        } else {
            Ok(b.dwFileAttributes)
        }
    })
}

/// `FileAttributeTagInfo`'s answer, or, where the file system does not
/// answer that class (FAT and exFAT: `ERROR_INVALID_PARAMETER`), the
/// attributes `basic` reads with no reparse tag: such a file system holds
/// no reparse points. Any other error stays the error (independent review
/// F-4: the probe then classes the volume instead of failing the open).
fn with_basic_fallback(
    tagged: RawResult<(u32, u32)>,
    basic: impl FnOnce() -> RawResult<u32>,
) -> RawResult<(u32, u32)> {
    match tagged {
        Err(e) if is_unsupported(e) => basic().map(|attrs| (attrs, 0)),
        other => other,
    }
}

/// The volume serial number and 128-bit file id of an open handle
/// (`FileIdInfo`): the same pair is the same file.
///
/// # Errors
///
/// The Win32 error.
pub fn file_id(h: &Handle) -> RawResult<(u64, [u8; 16])> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: `info` is a correctly sized, writable FILE_ID_INFO matching
    // the FileIdInfo class; it holds only integers and bytes.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            h.raw(),
            FileIdInfo,
            ptr::addr_of_mut!(info).cast::<c_void>(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok != FALSE {
        if id_identifies(&info.FileId.Identifier) {
            return Ok((info.VolumeSerialNumber, info.FileId.Identifier));
        }
        // A file system without 128-bit ids answers with its 64-bit id
        // zero-extended (MS-FSCC); a zero or invalid one there: try the
        // 64-bit index below, which says the same or better.
    } else {
        let e = last_error();
        if !is_unsupported(e) {
            return Err(e);
        }
    }
    // A file system without 128-bit ids (FAT, exFAT, some network servers):
    // the 64-bit file index. On FAT it may change when the file is renamed
    // to a longer name, which open's check reads as a different file (a
    // retry, then `Locked`: the safe way). A server that reports index 0
    // for every file identifies nothing: unsupported, never equal.
    let mut b = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `b` is a correctly sized, writable BY_HANDLE_FILE_INFORMATION;
    // it holds only integers.
    if unsafe { GetFileInformationByHandle(h.raw(), &mut b) } == FALSE {
        return Err(last_error());
    }
    let index = (u64::from(b.nFileIndexHigh) << 32) | u64::from(b.nFileIndexLow);
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&index.to_le_bytes());
    if !id_identifies(&id) {
        return Err(win32(windows_sys::Win32::Foundation::ERROR_NOT_SUPPORTED));
    }
    Ok((u64::from(b.dwVolumeSerialNumber), id))
}

/// Whether a file id names one file: not zero (a server reporting 0 for
/// every file) and not `FILE_INVALID_FILE_ID` (-1, as 128 bits or as 64
/// bits zero-extended). An id that names nothing would make every file
/// equal, and open's identity check a no-op.
fn id_identifies(id: &[u8; 16]) -> bool {
    let low_invalid = id[..8] == [0xff; 8] && (id[8..] == [0; 8] || id[8..] == [0xff; 8]);
    *id != [0; 16] && !low_invalid
}

/// The `\\?\Volume{GUID}\` root of the volume an open handle is on, as
/// UTF-16, NUL-terminated (`GetFinalPathNameByHandleW` with
/// `VOLUME_NAME_GUID`): the volume of the file itself, whatever junctions
/// or links the path that opened it went through.
///
/// # Errors
///
/// The Win32 error, or `ERROR_INVALID_DATA` if the answer is not a volume
/// GUID path.
pub fn volume_guid_root(h: &Handle) -> RawResult<Vec<u16>> {
    let text = final_name(h, VOLUME_NAME_GUID)?;
    let Some(close) = text
        .find("}\\")
        .filter(|_| text.starts_with("\\\\?\\Volume{"))
    else {
        return Err(win32(windows_sys::Win32::Foundation::ERROR_INVALID_DATA));
    };
    let mut root: Vec<u16> = text[..close + 2].encode_utf16().collect();
    root.push(0);
    Ok(root)
}

/// The path `h` has now, with a drive letter or a server and share
/// (`GetFinalPathNameByHandleW` with `VOLUME_NAME_DOS`).
///
/// # Errors
///
/// The Win32 error.
pub fn final_path(h: &Handle) -> RawResult<PathBuf> {
    final_name(h, VOLUME_NAME_DOS).map(PathBuf::from)
}

/// `CfGetSyncRootInfoByHandle`: the handle, the class of the answer, where
/// it goes, how long that is, and how long the answer was.
type AskSyncRoot = unsafe extern "system" fn(HANDLE, i32, *mut c_void, u32, *mut u32) -> i32;

/// That function of `cldapi.dll`, looked up once: Windows has the library
/// since version 1709 (some editions leave it out), so nothing is linked to
/// it.
fn ask_sync_root() -> RawResult<AskSyncRoot> {
    static ASK: std::sync::OnceLock<RawResult<AskSyncRoot>> = std::sync::OnceLock::new();
    *ASK.get_or_init(|| {
        // SAFETY: a null-terminated name; the library is taken from the
        // system's own directory alone, and is never unloaded.
        let lib = unsafe {
            LoadLibraryExW(
                windows_sys::w!("cldapi.dll"),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if lib.is_null() {
            return Err(last_error());
        }
        // SAFETY: an open library and a null-terminated name.
        let found = unsafe { GetProcAddress(lib, windows_sys::s!("CfGetSyncRootInfoByHandle")) };
        let Some(f) = found else {
            return Err(last_error());
        };
        // SAFETY: the function of that name has this signature
        // (`cfapi.h`), and its library stays loaded.
        Ok(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, AskSyncRoot>(f) })
    })
}

/// The name (UTF-16, zero-filled) of the program that syncs the folder `dir`
/// is open on (by a handle that waits for its calls), or one above it;
/// `None` where Windows knows of none.
///
/// # Errors
///
/// The Win32 error: this Windows or the file system cannot say.
pub fn sync_root(dir: &Handle) -> RawResult<Option<Vec<u16>>> {
    /// `CF_SYNC_ROOT_INFO_PROVIDER`.
    const PROVIDER: i32 = 2;
    /// `CF_SYNC_ROOT_PROVIDER_INFO`: a status, then the program's name and
    /// its version, 256 UTF-16 units each.
    const NAME: std::ops::Range<usize> = 2..2 + 256;
    let ask = ask_sync_root()?;
    let mut buf = [0u32; 1 + 256];
    let mut len = 0u32;
    // SAFETY: `buf` is writable for the length passed (1028 bytes, the size
    // of the structure) and `len` for its answer.
    let hr = unsafe {
        ask(
            dir.raw(),
            PROVIDER,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &raw mut len,
        )
    };
    if !is_synced(hr)? {
        return Ok(None);
    }
    let units = buf.iter().flat_map(|w| [*w as u16, (*w >> 16) as u16]);
    Ok(Some(units.skip(NAME.start).take(NAME.len()).collect()))
}

/// Whether the answer says that a program syncs the folder.
fn is_synced(hr: i32) -> RawResult<bool> {
    match sync_root_error(hr) {
        None => Ok(true),
        Some(ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT) => Ok(false),
        Some(code) => Err(win32(code)),
    }
}

/// The Win32 error in an `HRESULT` that is a failure; one that holds none is
/// kept whole.
const fn sync_root_error(hr: i32) -> Option<u32> {
    let bits = hr as u32;
    if hr >= 0 {
        None
    } else if bits >> 16 == 0x8007 {
        Some(bits & 0xFFFF)
    } else {
        Some(bits)
    }
}

/// `GetFinalPathNameByHandleW`, the volume named as `volume` asks.
fn final_name(h: &Handle, volume: u32) -> RawResult<String> {
    let mut buf = vec![0u16; 1024];
    let mut n = 0usize;
    // Twice at most: the first answer too long for the buffer says the
    // length it needs (long paths).
    for _ in 0..2 {
        // SAFETY: `buf` is writable for its whole length, which is passed;
        // the call writes at most that many characters and returns the
        // count, or the length needed when the buffer is too small.
        n = unsafe {
            GetFinalPathNameByHandleW(h.raw(), buf.as_mut_ptr(), buf.len() as u32, volume)
        } as usize;
        if n == 0 {
            return Err(last_error());
        }
        if n < buf.len() {
            break;
        }
        if n > 1 << 16 {
            break;
        }
        buf = vec![0u16; n + 1];
    }
    if n >= buf.len() {
        return Err(win32(
            windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER,
        ));
    }
    Ok(String::from_utf16_lossy(&buf[..n]))
}

/// The raw SMBIOS table (`GetSystemFirmwareTable('RSMB', 0)`), unprivileged,
/// or `None`.
pub fn smbios_raw() -> Option<Vec<u8>> {
    const RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    // SAFETY: a null buffer of size 0 asks for the size needed.
    let need = unsafe { GetSystemFirmwareTable(RSMB, 0, ptr::null_mut(), 0) };
    if need == 0 || need > 1 << 20 {
        return None;
    }
    let mut buf = vec![0u8; need as usize];
    // SAFETY: `buf` is writable for `need` bytes, which is passed.
    let got = unsafe { GetSystemFirmwareTable(RSMB, 0, buf.as_mut_ptr(), need) };
    if got == 0 || got > need {
        return None;
    }
    buf.truncate(got as usize);
    Some(buf)
}

/// `GetFileInformationByHandleEx` into a raw byte buffer; returns the buffer
/// so the caller parses it with bounds checks.
///
/// # Errors
///
/// The Win32 error.
pub fn file_info_bytes(
    h: &Handle,
    class: FILE_INFO_BY_HANDLE_CLASS,
    len: usize,
) -> RawResult<Vec<u8>> {
    // Of `u64`s: a `Vec<u8>` promises no alignment (see `Aligned`).
    let mut buf = vec![0u64; len.div_ceil(8)];
    // SAFETY: `buf` is at least `len` writable bytes, aligned to 8, that
    // outlive the call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            h.raw(),
            class,
            buf.as_mut_ptr().cast::<c_void>(),
            len as u32,
        )
    };
    if ok != FALSE {
        let bytes = buf.iter().flat_map(|w| w.to_ne_bytes());
        Ok(bytes.take(len).collect())
    } else {
        Err(last_error())
    }
}

/// A record of `N` bytes at an address Windows takes for every class of
/// file information (the largest field is 8 bytes). It refuses a record that
/// is not aligned for its class with `ERROR_NOACCESS`, and a plain byte array
/// lies wherever the compiler puts it.
#[repr(C, align(8))]
struct Aligned<const N: usize>([u8; N]);

/// `SetFileInformationByHandle` with a raw, caller-built record, aligned
/// here ([`Aligned`]).
///
/// # Errors
///
/// The Win32 error.
pub fn set_file_info<const N: usize>(
    h: &Handle,
    class: FILE_INFO_BY_HANDLE_CLASS,
    record: [u8; N],
) -> RawResult<()> {
    let record = Aligned(record);
    // SAFETY: `record` is a readable buffer of `N` bytes laid out by the
    // caller for `class`, aligned to 8 and alive for the call; the kernel
    // only reads it.
    let ok = unsafe {
        SetFileInformationByHandle(
            h.raw(),
            class,
            ptr::from_ref(&record).cast::<c_void>(),
            N as u32,
        )
    };
    if ok != FALSE {
        Ok(())
    } else {
        Err(handle_failure())
    }
}

/// `GetFileSizeEx`.
///
/// # Errors
///
/// The Win32 error.
pub fn file_size(h: &Handle) -> RawResult<u64> {
    let mut size: i64 = 0;
    // SAFETY: `size` is a writable i64 for the duration of the call.
    if unsafe { GetFileSizeEx(h.raw(), &mut size) } != FALSE {
        Ok(size.max(0) as u64)
    } else {
        Err(last_error())
    }
}

/// `FlushFileBuffers`: data, metadata and a device cache flush.
///
/// # Errors
///
/// The Win32 error.
pub fn flush_file_buffers(h: &Handle) -> RawResult<()> {
    // SAFETY: `h` is a live handle; the call is synchronous.
    if unsafe { FlushFileBuffers(h.raw()) } != FALSE {
        Ok(())
    } else {
        Err(last_error())
    }
}

/// The status block `NtFlushBuffersFileEx` writes, on the heap and reused
/// from flush to flush, so a flush allocates nothing (G8). Replaced (the old
/// block leaked) only after a flush the kernel left pending.
pub struct FlushStatus(Box<IO_STATUS_BLOCK>);

impl core::fmt::Debug for FlushStatus {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("FlushStatus")
    }
}

// SAFETY: plain memory owned by its holder; the kernel writes it only
// during a synchronous call made by that holder (or forever after a pending
// one, when the block is leaked and never touched again).
unsafe impl Send for FlushStatus {}

impl FlushStatus {
    /// A fresh status block.
    #[must_use]
    pub fn new() -> Self {
        Self(Box::default())
    }
}

impl Default for FlushStatus {
    fn default() -> Self {
        Self::new()
    }
}

/// `NtFlushBuffersFileEx(FLUSH_FLAGS_FILE_DATA_SYNC_ONLY)`: data plus the
/// metadata needed to read it back, and a device cache flush. NTFS only.
///
/// # Errors
///
/// The NTSTATUS.
///
/// `h` must be a synchronous (non-overlapped) handle, on which the call
/// completes before it returns. If it ever reports `STATUS_PENDING` anyway,
/// the flush is not known to have finished: that is an error, and the status
/// block (which the kernel may still write) is deliberately leaked rather
/// than freed or reused; `status` gets a fresh one.
pub fn flush_data_sync_only(h: &Handle, status_block: &mut FlushStatus) -> RawResult<()> {
    /// `STATUS_PENDING`: a success code that means "not finished yet".
    const STATUS_PENDING: i32 = 0x103;
    // SAFETY: no parameters are passed (null, 0) as the ntifs contract allows;
    // the status block is a heap block writable for the call and, if the
    // call returns pending, for as long as the kernel may write it (it is
    // leaked below, never reused).
    let status = unsafe {
        NtFlushBuffersFileEx(
            h.raw(),
            FLUSH_FLAGS_FILE_DATA_SYNC_ONLY,
            ptr::null(),
            0,
            &mut *status_block.0,
        )
    };
    if status == STATUS_PENDING {
        let pending = core::mem::take(&mut status_block.0);
        let _kernel_may_still_write = Box::leak(pending);
        return Err(nt(status));
    }
    if status >= 0 { Ok(()) } else { Err(nt(status)) }
}

/// Filesystem name and flags of the volume holding `h`.
///
/// # Errors
///
/// The Win32 error.
pub fn volume_info(h: &Handle) -> RawResult<(String, u32)> {
    let mut fs_name = [0u16; 64];
    let mut flags = 0u32;
    let mut serial = 0u32;
    let mut max_comp = 0u32;
    // SAFETY: every out-pointer is writable for the call and `fs_name` is
    // passed with its true length.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            h.raw(),
            ptr::null_mut(),
            0,
            &mut serial,
            &mut max_comp,
            &mut flags,
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == FALSE {
        return Err(last_error());
    }
    let end = fs_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name.len());
    Ok((String::from_utf16_lossy(&fs_name[..end]), flags))
}

/// The `\\?\Volume{GUID}\` name of the volume mounted at `path`'s mount
/// point, as UTF-16 with the trailing backslash removed, NUL-terminated.
///
/// # Errors
///
/// The Win32 error.
pub fn volume_device_name(mount_root: &[u16]) -> RawResult<Vec<u16>> {
    let mut name = [0u16; 64];
    // SAFETY: `mount_root` is NUL-terminated; `name` is writable with its
    // true length.
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(mount_root.as_ptr(), name.as_mut_ptr(), name.len() as u32)
    };
    if ok == FALSE {
        return Err(last_error());
    }
    let mut end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    if end > 0 && name[end - 1] == u16::from(b'\\') {
        end -= 1;
    }
    let mut v = name[..end].to_vec();
    v.push(0);
    Ok(v)
}

/// The volume mount root (`C:\` or a mount-point folder) of `path`,
/// NUL-terminated UTF-16.
///
/// # Errors
///
/// The Win32 error.
pub fn volume_mount_root(path: &Path) -> RawResult<Vec<u16>> {
    let w = wide(path);
    let mut root = [0u16; 512];
    // SAFETY: `w` is NUL-terminated; `root` is writable with its true length.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW(
            w.as_ptr(),
            root.as_mut_ptr(),
            root.len() as u32,
        )
    };
    if ok == FALSE {
        return Err(last_error());
    }
    let end = root.iter().position(|&c| c == 0).unwrap_or(root.len());
    let mut v = root[..end].to_vec();
    v.push(0);
    Ok(v)
}

/// `GetDriveTypeW` of a NUL-terminated root.
#[must_use]
pub fn drive_type(root: &[u16]) -> u32 {
    // SAFETY: `root` is NUL-terminated and outlives the call.
    unsafe { GetDriveTypeW(root.as_ptr()) }
}

/// Opens a device or volume path (`\\.\PhysicalDriveN`, `\\?\Volume{..}`)
/// with the given access and full sharing.
///
/// # Errors
///
/// The Win32 error.
pub fn open_device(name: &[u16], access: u32) -> RawResult<Handle> {
    // SAFETY: `name` is NUL-terminated; null security attributes and
    // template are allowed.
    let h = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            SHARE_ALL,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err(last_error())
    } else {
        Ok(Handle(h))
    }
}

/// An auto-reset event for synchronous overlapped calls on overlapped handles.
fn event() -> RawResult<Handle> {
    // SAFETY: null attributes and name are allowed; the event is unnamed.
    let h = unsafe { CreateEventW(ptr::null(), FALSE, FALSE, ptr::null()) };
    if h.is_null() {
        Err(last_error())
    } else {
        Ok(Handle(h))
    }
}

/// Waits (untimed) for an overlapped call issued with `ov` on `h`.
fn wait_overlapped(h: &Handle, ov: &mut OVERLAPPED) -> RawResult<u32> {
    let mut n = 0u32;
    // SAFETY: `ov` is the structure the pending call was issued with and
    // stays alive and untouched until this returns; bWait = TRUE waits on
    // `ov.hEvent` with no timeout (GetOverlappedResult contract).
    if unsafe { GetOverlappedResult(h.raw(), ov, &mut n, TRUE) } != FALSE {
        Ok(n)
    } else {
        Err(last_error())
    }
}

/// `DeviceIoControl`, synchronous even on an overlapped handle (an event is
/// used, so concurrent overlapped operations on the same handle do not
/// confuse the wait). Returns the number of bytes written to `out`.
///
/// `code` uses buffered I/O (its lowest two bits are 0, `METHOD_BUFFERED`):
/// Windows copies both buffers, so neither needs an alignment. A code of
/// another method hands the driver the caller's memory, which would have to
/// be aligned as the driver wants it.
///
/// # Errors
///
/// The Win32 error.
pub fn ioctl(h: &Handle, code: u32, input: &[u8], out: &mut [u8]) -> RawResult<usize> {
    debug_assert_eq!(code & 3, 0, "not a buffered control code: {code:#x}");
    let ev = event()?;
    let mut ov = OVERLAPPED {
        hEvent: ev.raw(),
        ..OVERLAPPED::default()
    };
    let mut n = 0u32;
    // SAFETY: `input` is readable and `out` writable for the whole call,
    // including the untimed wait below; `ov` outlives the operation.
    let ok = unsafe {
        DeviceIoControl(
            h.raw(),
            code,
            input.as_ptr().cast::<c_void>(),
            input.len() as u32,
            out.as_mut_ptr().cast::<c_void>(),
            out.len() as u32,
            &mut n,
            &mut ov,
        )
    };
    if ok != FALSE {
        return Ok(n as usize);
    }
    let e = last_error();
    if e.code == ERROR_IO_PENDING as i32 {
        wait_overlapped(h, &mut ov).map(|n| n as usize)
    } else {
        Err(e)
    }
}

/// An `OVERLAPPED` addressing the lock sentinel byte.
fn sentinel_overlapped(ev: &Handle) -> OVERLAPPED {
    let mut ov = OVERLAPPED::default();
    ov.Anonymous.Anonymous.Offset = LOCK_SENTINEL_OFFSET as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (LOCK_SENTINEL_OFFSET >> 32) as u32;
    ov.hEvent = ev.raw();
    ov
}

/// Restricts the calling thread to the processors of NUMA node `node` in
/// the node's primary processor group (`GetNumaNodeProcessorMaskEx`, then
/// `SetThreadGroupAffinity` on the current thread). A node that does not
/// exist is `ERROR_INVALID_PARAMETER`; a node with no processor
/// (memory only) too.
///
/// # Errors
///
/// The Win32 error of either call.
pub fn set_thread_node(node: u16) -> RawResult<()> {
    use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetNumaNodeProcessorMaskEx, SetThreadGroupAffinity,
    };
    // SAFETY: GROUP_AFFINITY is plain integers; all-zero is a valid value.
    let mut ga: GROUP_AFFINITY = unsafe { core::mem::zeroed() };
    // SAFETY: writes one GROUP_AFFINITY through the pointer, valid and
    // exclusively borrowed for the call.
    if unsafe { GetNumaNodeProcessorMaskEx(node, &mut ga) } == 0 {
        return Err(last_error());
    }
    if ga.Mask == 0 {
        return Err(win32(ERROR_INVALID_PARAMETER));
    }
    // SAFETY: the current-thread pseudo handle needs no closing; `ga` is
    // read for the call; no previous affinity is asked for (null).
    if unsafe { SetThreadGroupAffinity(GetCurrentThread(), &ga, ptr::null_mut()) } == 0 {
        return Err(last_error());
    }
    Ok(())
}

/// `QueryPerformanceCounter` in nanoseconds: a user-space read of the
/// invariant TSC on current Windows, never decreasing. The frequency is read
/// once. 0 if the counter cannot be read (it cannot since Windows XP).
pub fn monotonic_ns() -> u64 {
    use windows_sys::Win32::System::Performance::{
        QueryPerformanceCounter, QueryPerformanceFrequency,
    };
    static FREQ: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: writes one i64 through the pointer, valid for the call.
        let ok = unsafe { QueryPerformanceFrequency(&mut f) };
        if ok == 0 { 0 } else { f as u64 }
    });
    if freq == 0 {
        return 0;
    }
    let mut c = 0i64;
    // SAFETY: writes one i64 through the pointer, valid for the call.
    if unsafe { QueryPerformanceCounter(&mut c) } == 0 {
        return 0;
    }
    // Whole seconds and the remainder apart, so the product never
    // overflows for any uptime.
    let (c, f) = (c as u64, freq);
    (c / f)
        .saturating_mul(1_000_000_000)
        .saturating_add((c % f) * 1_000_000_000 / f)
}

/// `GetTickCount64`: milliseconds since boot, from shared memory (no system
/// call), resolution 10-16 ms, never decreasing.
pub fn tick_count_ms() -> u64 {
    // SAFETY: GetTickCount64 takes no arguments and cannot fail.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
}

/// `LockFileEx(EXCLUSIVE | FAIL_IMMEDIATELY)` on the sentinel byte, or
/// `LockFileEx(FAIL_IMMEDIATELY)` (shared) when `shared`.
///
/// # Errors
///
/// The Win32 error (`ERROR_LOCK_VIOLATION` when a conflicting handle holds
/// it).
pub fn lock_sentinel(h: &Handle, shared: bool) -> RawResult<()> {
    let ev = event()?;
    let mut ov = sentinel_overlapped(&ev);
    let flags = if shared {
        LOCKFILE_FAIL_IMMEDIATELY
    } else {
        LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY
    };
    // SAFETY: `ov` carries the offset and a private event and outlives the
    // operation, including the untimed wait on a pending result.
    let ok = unsafe { LockFileEx(h.raw(), flags, 0, 1, 0, &mut ov) };
    if ok != FALSE {
        return Ok(());
    }
    let e = last_error();
    if e.code == ERROR_IO_PENDING as i32 {
        wait_overlapped(h, &mut ov).map(|_| ())
    } else {
        Err(e)
    }
}

/// `UnlockFileEx` on the sentinel byte.
///
/// # Errors
///
/// The Win32 error.
pub fn unlock_sentinel(h: &Handle) -> RawResult<()> {
    let ev = event()?;
    let mut ov = sentinel_overlapped(&ev);
    // SAFETY: as in `lock_sentinel`.
    let ok = unsafe { UnlockFileEx(h.raw(), 0, 1, 0, &mut ov) };
    if ok != FALSE {
        return Ok(());
    }
    let e = last_error();
    if e.code == ERROR_IO_PENDING as i32 {
        wait_overlapped(h, &mut ov).map(|_| ())
    } else {
        Err(e)
    }
}

/// Creates an I/O completion port with no file associated, and with no limit
/// on how many threads may run. A thread counts as running on the port it
/// last took a packet from, whatever it does since, until it blocks; at the
/// limit the port keeps its packets back from a waiting thread, so a caller
/// that only computes after its I/O would hold up the next one on the queue.
///
/// # Errors
///
/// The Win32 error.
pub fn create_port() -> RawResult<Handle> {
    // SAFETY: INVALID_HANDLE_VALUE with a null existing port creates a new
    // port (CreateIoCompletionPort contract).
    let p = unsafe {
        CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, i32::MAX as u32)
    };
    if p.is_null() {
        Err(last_error())
    } else {
        Ok(Handle(p))
    }
}

/// Associates `file` with `port` under `key`, and sets
/// `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS | FILE_SKIP_SET_EVENT_ON_HANDLE` so
/// a synchronously completed operation queues no packet.
///
/// # Errors
///
/// The Win32 error.
pub fn associate(file: &Handle, port: &Handle, key: usize) -> RawResult<()> {
    // SAFETY: both handles are live; associating an overlapped file handle
    // with an existing port returns the port on success.
    let p = unsafe { CreateIoCompletionPort(file.raw(), port.raw(), key, 0) };
    if p.is_null() {
        return Err(last_error());
    }
    let modes = (FILE_SKIP_COMPLETION_PORT_ON_SUCCESS | FILE_SKIP_SET_EVENT_ON_HANDLE) as u8;
    // SAFETY: `file` is an overlapped handle (the only kind this crate
    // associates), which the notification-mode call requires.
    if unsafe { SetFileCompletionNotificationModes(file.raw(), modes) } != FALSE {
        Ok(())
    } else {
        Err(last_error())
    }
}

/// The completion record of one in-flight operation. It lives in a queue's
/// slot table at a stable address for as long as the kernel may write to it.
pub struct Overlapped(core::cell::Cell<OVERLAPPED>);

impl core::fmt::Debug for Overlapped {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // The record is never read here: the kernel may be writing it while
        // the operation is in flight, and a read would race that write.
        f.debug_struct("Overlapped")
            .field("at", &self.as_ptr())
            .finish()
    }
}

// SAFETY: an OVERLAPPED is plain data (status, byte count, offset) plus an
// event handle this crate always leaves null; it has no thread affinity, and
// the owning queue is used by one thread at a time (`Cell` keeps it !Sync).
unsafe impl Send for Overlapped {}

impl Default for Overlapped {
    fn default() -> Self {
        Self::new()
    }
}

impl Overlapped {
    /// A zeroed record.
    #[must_use]
    pub fn new() -> Self {
        Self(core::cell::Cell::new(OVERLAPPED::default()))
    }

    /// Resets the record for a new operation at `offset`.
    pub fn reset(&self, offset: u64) {
        let mut ov = OVERLAPPED::default();
        ov.Anonymous.Anonymous.Offset = offset as u32;
        ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        self.0.set(ov);
    }

    /// The pointer handed to the kernel; stable while `self` is not moved.
    #[must_use]
    pub fn as_ptr(&self) -> *mut OVERLAPPED {
        self.0.as_ptr()
    }
}

/// A completion packet as reaped from the port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    /// Address of the operation's [`Overlapped`] (0 for a posted packet
    /// with no record).
    pub overlapped: usize,
    /// The operation's final NTSTATUS.
    pub status: i32,
    /// Bytes transferred.
    pub bytes: u32,
}

/// A preallocated array of completion entries for `get_queued`.
pub struct Entries(Box<[OVERLAPPED_ENTRY]>);

impl core::fmt::Debug for Entries {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Entries")
            .field("capacity", &self.0.len())
            .finish()
    }
}

// SAFETY: the entries hold integers and a raw pointer that is only ever
// compared against slot addresses, never dereferenced; no thread affinity.
unsafe impl Send for Entries {}

impl Entries {
    /// Room for `n` packets (at least one).
    #[must_use]
    pub fn new(n: usize) -> Self {
        Self(vec![OVERLAPPED_ENTRY::default(); n.max(1)].into_boxed_slice())
    }

    /// The `i`-th packet of the last reap.
    #[must_use]
    pub fn get(&self, i: usize) -> Option<Packet> {
        self.0.get(i).map(|e| Packet {
            overlapped: e.lpOverlapped as usize,
            status: e.Internal as u32 as i32,
            bytes: e.dwNumberOfBytesTransferred,
        })
    }
}

/// Outcome of issuing an overlapped read or write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Issued {
    /// Completed synchronously with this many bytes; no packet will follow.
    Done(usize),
    /// In flight; a completion packet will follow.
    Pending,
    /// Failed synchronously; no packet will follow.
    Failed(OsError),
}

/// Resolves a synchronous return of `WriteFile` / `ReadFile`.
fn issued(h: &Handle, ok: i32, ov: *mut OVERLAPPED) -> Issued {
    if ok != FALSE {
        return match overlapped_result(h, ov) {
            Ok(n) => Issued::Done(n),
            Err(e) => Issued::Failed(e),
        };
    }
    let e = last_error();
    if e.code == ERROR_IO_PENDING as i32 {
        Issued::Pending
    } else {
        Issued::Failed(e)
    }
}

/// Issues an overlapped `WriteFile`.
///
/// # Safety
///
/// `buf` must stay valid and untouched, and `ov` must stay at the same
/// address, until the operation completes (`Done`, `Failed`, or a reaped
/// packet). `len` must not exceed the buffer.
pub unsafe fn write_file(h: &Handle, buf: *const u8, len: u32, ov: &Overlapped) -> Issued {
    // SAFETY: caller contract (buffer and record lifetimes); a null byte
    // count is required for overlapped calls.
    let ok = unsafe { WriteFile(h.raw(), buf, len, ptr::null_mut(), ov.as_ptr()) };
    issued(h, ok, ov.as_ptr())
}

/// Issues an overlapped `ReadFile`.
///
/// # Safety
///
/// As for [`write_file`], with `buf` writable.
pub unsafe fn read_file(h: &Handle, buf: *mut u8, len: u32, ov: &Overlapped) -> Issued {
    // SAFETY: caller contract; null byte count for overlapped calls.
    let ok = unsafe { ReadFile(h.raw(), buf, len, ptr::null_mut(), ov.as_ptr()) };
    issued(h, ok, ov.as_ptr())
}

/// Reads at `offset` through an overlapped handle that has no completion
/// port, and waits (untimed) for the end.
///
/// # Errors
///
/// The Win32 error, `ERROR_HANDLE_EOF` at or past the end of the file.
pub fn read_waited(h: &Handle, buf: &mut [u8], offset: u64) -> RawResult<usize> {
    let len = u32::try_from(buf.len()).map_err(|_| win32(ERROR_INVALID_PARAMETER))?;
    let ev = event()?;
    let mut ov = OVERLAPPED {
        hEvent: ev.raw(),
        ..OVERLAPPED::default()
    };
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    // SAFETY: `buf` is writable for `len` bytes and exclusively borrowed;
    // it, `ov` and the event outlive the operation, whose end is waited for
    // below; a null byte count is required for overlapped calls.
    let ok = unsafe { ReadFile(h.raw(), buf.as_mut_ptr(), len, ptr::null_mut(), &mut ov) };
    if ok == FALSE {
        let e = last_error();
        if e.code != ERROR_IO_PENDING as i32 {
            return Err(e);
        }
    }
    wait_overlapped(h, &mut ov).map(|n| n as usize)
}

/// The result of a completed overlapped operation (no wait): bytes or the
/// Win32 error mapped from its NTSTATUS.
///
/// # Errors
///
/// The operation's Win32 error.
pub fn completed_result(h: &Handle, ov: &Overlapped) -> RawResult<usize> {
    overlapped_result(h, ov.as_ptr())
}

fn overlapped_result(h: &Handle, ov: *mut OVERLAPPED) -> RawResult<usize> {
    let mut n = 0u32;
    // SAFETY: `ov` is the completed operation's record (the caller keeps it
    // alive); bWait = FALSE never blocks.
    if unsafe { GetOverlappedResult(h.raw(), ov, &mut n, FALSE) } != FALSE {
        Ok(n as usize)
    } else {
        Err(last_error())
    }
}

/// Reaps completion packets. `block` waits `INFINITE`; otherwise polls with
/// a zero timeout. Returns how many entries were filled (0 on a poll that
/// found nothing).
///
/// # Errors
///
/// The Win32 error if the wait itself failed.
pub fn get_queued(port: &Handle, entries: &mut Entries, block: bool) -> RawResult<usize> {
    let mut n = 0u32;
    let timeout = if block { INFINITE } else { 0 };
    // SAFETY: `entries.0` is writable with its true length for the call; the
    // wait is INFINITE or 0, never a finite tick-quantised timeout.
    let ok = unsafe {
        GetQueuedCompletionStatusEx(
            port.raw(),
            entries.0.as_mut_ptr(),
            entries.0.len() as u32,
            &mut n,
            timeout,
            FALSE,
        )
    };
    if ok != FALSE {
        return Ok(n as usize);
    }
    let e = last_error();
    if !block && e.code == windows_sys::Win32::Foundation::WAIT_TIMEOUT as i32 {
        Ok(0)
    } else {
        Err(e)
    }
}

/// Posts a wake packet to `port`: a completion with no `OVERLAPPED`, which
/// no I/O ever produces, so the queue can never mistake it for one. Returns
/// whether the kernel accepted it.
pub fn post_wake(port: &Handle) -> bool {
    // SAFETY: PostQueuedCompletionStatus with a valid port handle (kept
    // alive by the caller), zero bytes, key 0 and a null OVERLAPPED pointer,
    // which the kernel stores without dereferencing.
    unsafe { PostQueuedCompletionStatus(port.raw(), 0, 0, ptr::null()) != FALSE }
}

/// Cancels every outstanding operation on `h` (completions still arrive).
pub fn cancel_io(h: &Handle) {
    // SAFETY: a null OVERLAPPED cancels all requests on the handle; a
    // failure (nothing to cancel) needs no handling: every packet is still
    // awaited by the caller.
    let _cancel_status = unsafe { CancelIoEx(h.raw(), ptr::null()) };
}

/// Kernel version `(major, minor, build)` from `RtlGetVersion`.
#[must_use]
pub fn kernel_version() -> Option<(u16, u16, u16)> {
    let mut v = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..OSVERSIONINFOW::default()
    };
    // SAFETY: `v` is a correctly sized, writable OSVERSIONINFOW.
    if unsafe { RtlGetVersion(&mut v) } < 0 {
        return None;
    }
    Some((
        v.dwMajorVersion.min(u16::MAX as u32) as u16,
        v.dwMinorVersion.min(u16::MAX as u32) as u16,
        v.dwBuildNumber.min(u16::MAX as u32) as u16,
    ))
}

/// Whether a Win32 error means "this information class or flag is not
/// supported here" (the only errors that justify a documented fallback).
#[must_use]
pub fn is_unsupported(e: OsError) -> bool {
    e.source == OsErrorSource::Win32
        && (e.code == ERROR_INVALID_PARAMETER as i32
            || e.code == windows_sys::Win32::Foundation::ERROR_NOT_SUPPORTED as i32
            || e.code == windows_sys::Win32::Foundation::ERROR_INVALID_FUNCTION as i32)
}

#[cfg(test)]
mod tests {
    /// Every answer, on any machine: where no program ever registered a
    /// folder Windows never says that this one is not synced.
    #[test]
    fn test_what_an_answer_about_a_synced_folder_means() {
        use super::{is_synced, win32};
        assert_eq!(is_synced(0), Ok(true));
        // `HRESULT_FROM_WIN32` of 390, "not under a cloud sync root".
        assert_eq!(is_synced(0x8007_0186_u32 as i32), Ok(false));
        // `ERROR_INVALID_FUNCTION`: this volume cannot say.
        assert_eq!(is_synced(0x8007_0001_u32 as i32), Err(win32(1)));
        // `E_NOTIMPL` holds no Win32 error.
        assert_eq!(is_synced(0x8000_4001_u32 as i32), Err(win32(0x8000_4001)));
    }

    /// A thread that took a packet from a port and then runs on without
    /// blocking does not keep the port's next packet from another thread.
    /// It runs until the other thread has it, ten seconds at most.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_a_running_thread_holds_no_packet_back() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let port = super::create_port().unwrap();
        let (ran, got) = (AtomicBool::new(false), AtomicBool::new(false));
        let take = || super::get_queued(&port, &mut super::Entries::new(1), true).unwrap();
        std::thread::scope(|s| {
            let runs = s.spawn(|| {
                assert!(super::post_wake(&port));
                assert_eq!(take(), 1);
                ran.store(true, SeqCst);
                let from = std::time::Instant::now();
                while !got.load(SeqCst) && from.elapsed().as_secs() < 10 {
                    std::hint::spin_loop();
                }
                got.load(SeqCst)
            });
            while !ran.load(SeqCst) {
                std::thread::yield_now();
            }
            assert!(super::post_wake(&port));
            assert_eq!(take(), 1);
            got.store(true, SeqCst);
            assert!(runs.join().unwrap(), "held back until the thread ended");
        });
    }

    /// Every control code named in this crate's sources uses buffered I/O,
    /// so no buffer handed to [`ioctl`] needs an alignment; one added later
    /// has to be listed here.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_every_control_code_is_buffered() {
        use windows_sys::Win32::Storage::FileSystem::IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS;
        use windows_sys::Win32::System::Ioctl::*;
        let known = [
            ("FSCTL_SET_SPARSE", FSCTL_SET_SPARSE),
            ("FSCTL_SET_ZERO_DATA", FSCTL_SET_ZERO_DATA),
            ("FSCTL_FILE_LEVEL_TRIM", FSCTL_FILE_LEVEL_TRIM),
            ("FSCTL_QUERY_FILE_REGIONS", FSCTL_QUERY_FILE_REGIONS),
            ("FSCTL_GET_NTFS_VOLUME_DATA", FSCTL_GET_NTFS_VOLUME_DATA),
            ("FSCTL_GET_REFS_VOLUME_DATA", FSCTL_GET_REFS_VOLUME_DATA),
            ("FSCTL_SET_REPARSE_POINT", FSCTL_SET_REPARSE_POINT),
            (
                "IOCTL_DISK_GET_DRIVE_GEOMETRY_EX",
                IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            ),
            (
                "IOCTL_STORAGE_GET_DEVICE_NUMBER",
                IOCTL_STORAGE_GET_DEVICE_NUMBER,
            ),
            ("IOCTL_STORAGE_QUERY_PROPERTY", IOCTL_STORAGE_QUERY_PROPERTY),
            (
                "IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS",
                IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            ),
        ];
        for (name, code) in known {
            assert_eq!(code & 3, 0, "{name} is not METHOD_BUFFERED");
        }
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut dirs = vec![src];
        let mut seen = 0;
        while let Some(dir) = dirs.pop() {
            for e in std::fs::read_dir(dir).unwrap() {
                let path = e.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                    if word.starts_with("FSCTL_") || word.starts_with("IOCTL_") {
                        seen += 1;
                        assert!(
                            word.ends_with('_') || known.iter().any(|(n, _)| *n == word),
                            "{word} in {} is not listed here",
                            path.display()
                        );
                    }
                }
            }
        }
        assert!(seen > known.len(), "read nothing");
    }

    /// Node 0 exists on every machine: a thread restricted to its
    /// processors keeps running; a node that does not exist is refused.
    #[test]
    fn test_a_thread_is_restricted_to_node_zero() {
        let r = std::thread::spawn(|| (set_thread_node(0), set_thread_node(65_000)))
            .join()
            .unwrap_or_else(|_| panic!("the thread panicked"));
        assert_eq!(r.0, Ok(()));
        assert!(r.1.is_err());
    }

    /// The record as the kernel reads it: flags, the directory's handle, the
    /// name's length in bytes and the name, aligned to 8.
    #[test]
    fn test_a_rename_record_is_laid_out_as_the_c_structure() {
        let dir = open_device(&wide_str("NUL"), 0).unwrap_or_else(|e| panic!("{e:?}"));
        for name in ["a", "name.sio"] {
            let bytes: Vec<u8> = rename_record(3, &dir, name)
                .iter()
                .flat_map(|w| w.to_ne_bytes())
                .collect();
            let at = |off: usize, len: usize| &bytes[off..off + len];
            assert!(bytes.len() >= size_of::<FILE_RENAME_INFORMATION>());
            assert_eq!(at(0, 4), 3u32.to_ne_bytes());
            assert_eq!(
                at(offset_of!(FILE_RENAME_INFORMATION, RootDirectory), 8)[..size_of::<usize>()],
                dir.raw().addr().to_ne_bytes()
            );
            assert_eq!(
                at(offset_of!(FILE_RENAME_INFORMATION, FileNameLength), 4),
                (name.len() as u32 * 2).to_ne_bytes()
            );
            let wide: Vec<u8> = name.encode_utf16().flat_map(u16::to_ne_bytes).collect();
            let start = offset_of!(FILE_RENAME_INFORMATION, FileName);
            assert_eq!(at(start, wide.len()), wide);
        }
    }

    /// Entries one after another; one that claims more than the buffer holds
    /// ends the list.
    #[test]
    fn test_listed_names_are_read_only_from_whole_entries() {
        let entry = |next: u32, len: u32, name: &str| {
            let mut e = [next, 0, len].map(u32::to_ne_bytes).concat();
            e.extend(name.encode_utf16().flat_map(u16::to_ne_bytes));
            e
        };
        let read = |buf: &[u8]| {
            let mut names = Vec::new();
            let end = names_in(buf, &mut |n: &[u16]| {
                names.push(String::from_utf16_lossy(n));
                if names.len() == 3 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });
            (names.join(" "), end.is_break())
        };
        let two = [entry(16, 4, "ab"), entry(0, 2, "c")].concat();
        assert_eq!(read(&two), ("ab c".to_owned(), false));
        assert_eq!(read(&[]), (String::new(), false));
        assert_eq!(read(&two[..17]), ("ab".to_owned(), false));
        let long = [entry(16, 4, "ab"), entry(0, 4, "c")].concat();
        assert_eq!(read(&long), ("ab".to_owned(), false));
        let four = [
            entry(16, 4, "ab"),
            entry(16, 4, "cd"),
            entry(16, 4, "ef"),
            entry(0, 4, "gh"),
        ]
        .concat();
        assert_eq!(read(&four), ("ab cd ef".to_owned(), true));
    }

    /// Windows takes a record only at an aligned address, so the wrapper
    /// gives it none from a place the compiler chose.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_a_record_reaches_windows_aligned() {
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_DISPOSITION_FLAG_DELETE, FILE_GENERIC_WRITE, FileAllocationInfo,
            FileDispositionInfoEx, FileEndOfFileInfo,
        };
        assert_eq!(align_of::<Aligned<1>>(), 8);
        assert_eq!(align_of::<Aligned<4>>(), 8);
        let path = std::env::temp_dir().join(format!("sio-win-aligned-{}", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        let access = DELETE | FILE_GENERIC_WRITE;
        let h = create_file(&path, access, SHARE_ALL, OPEN_EXISTING, 0).unwrap();
        let flags = FILE_DISPOSITION_FLAG_DELETE.to_le_bytes();
        let size = 65536i64.to_le_bytes();
        let refused = |class, record: &[u8], off: usize| {
            let mut place = Aligned([0u8; 16]);
            place.0[off..off + record.len()].copy_from_slice(record);
            // SAFETY: the record's bytes inside `place`, alive for the call.
            let ok = unsafe {
                let at = place.0[off..].as_ptr().cast::<c_void>();
                SetFileInformationByHandle(h.raw(), class, at, record.len() as u32)
            };
            let code = last_error().code;
            assert_eq!((ok, code), (FALSE, 998), "class {class} at {off}");
        };
        for off in 1..4 {
            refused(FileDispositionInfoEx, &flags, off);
            refused(FileAllocationInfo, &size, off);
            refused(FileEndOfFileInfo, &size, off);
        }
        assert_eq!(file_size(&h), Ok(1));
        set_file_info(&h, FileAllocationInfo, size).unwrap();
        set_file_info(&h, FileEndOfFileInfo, size).unwrap();
        assert_eq!(file_size(&h), Ok(65536));
        match set_file_info(&h, FileDispositionInfoEx, flags) {
            // A file system without the class.
            Err(e) if is_unsupported(e) => {
                set_file_info(&h, FileDispositionInfo, [1u8]).unwrap();
            }
            r => r.unwrap(),
        }
        drop(h);
        assert!(!path.exists());
    }

    #[test]
    fn test_a_file_id_of_zero_or_minus_one_identifies_nothing() {
        use super::id_identifies;
        assert!(!id_identifies(&[0; 16]));
        assert!(!id_identifies(&[0xff; 16]));
        let mut minus_one_64 = [0u8; 16];
        minus_one_64[..8].copy_from_slice(&[0xff; 8]);
        assert!(!id_identifies(&minus_one_64));
        let mut real = [0u8; 16];
        real[..8].copy_from_slice(&0x0001_0000_0000_0005u64.to_le_bytes());
        assert!(id_identifies(&real));
        let mut high_only = [0u8; 16];
        high_only[15] = 1;
        assert!(id_identifies(&high_only));
    }

    use super::*;

    #[test]
    fn test_lock_sentinel_offset_is_beyond_any_data_and_splits_correctly() {
        assert_eq!(LOCK_SENTINEL_OFFSET, 0x7FFF_FFFF_FFFF_FFFE);
        assert_eq!(LOCK_SENTINEL_OFFSET as u32, 0xFFFF_FFFE);
        assert_eq!((LOCK_SENTINEL_OFFSET >> 32) as u32, 0x7FFF_FFFF);
    }

    #[test]
    fn test_a_file_system_without_attribute_tags_falls_back_to_its_attributes() {
        use super::{nt, win32, with_basic_fallback};
        // exFAT's answer to FileAttributeTagInfo: the basic attributes,
        // no tag.
        assert_eq!(
            with_basic_fallback(Err(win32(87)), || Ok(0x10)),
            Ok((0x10, 0))
        );
        assert_eq!(
            with_basic_fallback(Err(win32(50)), || Ok(0x20)),
            Ok((0x20, 0))
        );
        // The fallback's own failure is the error.
        assert_eq!(
            with_basic_fallback(Err(win32(87)), || Err(win32(5))),
            Err(win32(5))
        );
        // Any other error stays, the fallback never read.
        let never = || -> store_io_platform::RawResult<u32> { panic!("read the fallback") };
        assert_eq!(with_basic_fallback(Err(win32(5)), never), Err(win32(5)));
        assert_eq!(with_basic_fallback(Err(nt(87)), never), Err(nt(87)));
        // An answer is kept, tag and all.
        assert_eq!(with_basic_fallback(Ok((0x400, 7)), never), Ok((0x400, 7)));
    }

    /// Only `ERROR_ACCESS_DENIED` left with `STATUS_DELETE_PENDING` is a
    /// delete-pending name: gone for an open of an existing file,
    /// `ERROR_DELETE_PENDING` for a create; every other failure is kept.
    #[test]
    fn test_only_a_delete_pending_refusal_is_told_apart() {
        use windows_sys::Win32::Foundation::{
            ERROR_SHARING_VIOLATION, STATUS_ACCESS_DENIED, STATUS_OBJECT_NAME_NOT_FOUND,
        };
        use windows_sys::Win32::Storage::FileSystem::{CREATE_NEW, OPEN_ALWAYS};
        let pending = STATUS_DELETE_PENDING;
        assert_eq!(
            open_error(ERROR_ACCESS_DENIED, pending, OPEN_EXISTING),
            ERROR_FILE_NOT_FOUND
        );
        for create in [CREATE_NEW, OPEN_ALWAYS] {
            assert_eq!(
                open_error(ERROR_ACCESS_DENIED, pending, create),
                ERROR_DELETE_PENDING
            );
        }
        // A real refusal, and anything else, as it came.
        assert_eq!(
            open_error(ERROR_ACCESS_DENIED, STATUS_ACCESS_DENIED, OPEN_EXISTING),
            ERROR_ACCESS_DENIED
        );
        assert_eq!(
            open_error(ERROR_SHARING_VIOLATION, pending, OPEN_EXISTING),
            ERROR_SHARING_VIOLATION
        );
        assert_eq!(
            open_error(
                ERROR_FILE_NOT_FOUND,
                STATUS_OBJECT_NAME_NOT_FOUND,
                OPEN_EXISTING
            ),
            ERROR_FILE_NOT_FOUND
        );
        // On a handle: delete-pending as such, a refusal as it came.
        assert_eq!(
            handle_error(ERROR_ACCESS_DENIED, pending),
            ERROR_DELETE_PENDING
        );
        assert_eq!(
            handle_error(ERROR_ACCESS_DENIED, STATUS_ACCESS_DENIED),
            ERROR_ACCESS_DENIED
        );
        assert_eq!(
            handle_error(ERROR_SHARING_VIOLATION, pending),
            ERROR_SHARING_VIOLATION
        );
        // A reopen: deleted or delete-pending, gone; a refusal as it came.
        assert_eq!(
            reopen_error(ERROR_ACCESS_DENIED, STATUS_FILE_DELETED),
            ERROR_FILE_NOT_FOUND
        );
        assert_eq!(
            reopen_error(ERROR_ACCESS_DENIED, pending),
            ERROR_FILE_NOT_FOUND
        );
        assert_eq!(
            reopen_error(ERROR_ACCESS_DENIED, STATUS_ACCESS_DENIED),
            ERROR_ACCESS_DENIED
        );
        assert_eq!(
            reopen_error(ERROR_SHARING_VIOLATION, STATUS_FILE_DELETED),
            ERROR_SHARING_VIOLATION
        );
        // A file deleted through another handle: gone, on a handle only (by
        // name it is looked up again: `by_name`).
        assert_eq!(
            handle_error(ERROR_ACCESS_DENIED, STATUS_FILE_DELETED),
            ERROR_FILE_NOT_FOUND
        );
        assert_eq!(
            handle_error(ERROR_SHARING_VIOLATION, STATUS_FILE_DELETED),
            ERROR_SHARING_VIOLATION
        );
        assert_eq!(
            open_error(ERROR_ACCESS_DENIED, STATUS_FILE_DELETED, OPEN_EXISTING),
            ERROR_ACCESS_DENIED
        );
    }

    /// A file deleted under a call by name: the name is looked up again,
    /// whatever it is by then, a bounded number of times, and then the
    /// failure is told as it came. Any other failure is told at once.
    #[test]
    fn test_a_name_whose_file_was_just_deleted_is_looked_up_again() {
        use windows_sys::Win32::Foundation::{STATUS_ACCESS_DENIED, STATUS_OBJECT_NAME_NOT_FOUND};
        let deleted = Err((ERROR_ACCESS_DENIED, STATUS_FILE_DELETED));
        let gone = Err((ERROR_FILE_NOT_FOUND, STATUS_OBJECT_NAME_NOT_FOUND));
        let refused = Err((ERROR_ACCESS_DENIED, STATUS_ACCESS_DENIED));
        let pending = Err((ERROR_ACCESS_DENIED, STATUS_DELETE_PENDING));
        let calls = |answers: &[Result<u32, (u32, NTSTATUS)>]| {
            let mut made = 0;
            let r = by_name(|| {
                made += 1;
                answers[(made - 1).min(answers.len() - 1)]
            });
            (r, made)
        };
        // Another file by then, or none.
        assert_eq!(calls(&[deleted, deleted, Ok(7)]), (Ok(7), 3));
        assert_eq!(calls(&[deleted, gone]), (gone, 2));
        assert_eq!(calls(&[deleted, refused]), (refused, 2));
        // A refusal is not asked again, nor a pending delete.
        for once in [Ok(7), gone, refused, pending] {
            assert_eq!(calls(&[once]), (once, 1));
        }
        // The limit the changelog states.
        assert_eq!(calls(&[deleted]), (deleted, 16));
        assert_eq!(
            open_error(ERROR_ACCESS_DENIED, STATUS_FILE_DELETED, OPEN_EXISTING),
            ERROR_ACCESS_DENIED
        );
    }

    #[test]
    fn test_is_unsupported_matches_only_the_fallback_codes() {
        assert!(is_unsupported(win32(87)));
        assert!(is_unsupported(win32(50)));
        assert!(is_unsupported(win32(1)));
        assert!(!is_unsupported(win32(5)));
        assert!(!is_unsupported(nt(87)));
    }

    #[test]
    fn test_kernel_version_is_readable() {
        let v = kernel_version();
        assert!(
            matches!(v, Some((major, _, build)) if major >= 6 && build > 0),
            "{v:?}"
        );
    }
}
