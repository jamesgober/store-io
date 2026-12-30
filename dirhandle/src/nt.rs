//! The calls under test.

use std::ffi::c_void;
use std::fmt;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_RENAME_INFORMATION, FileFsFullSizeInformation, NtCreateFile, NtQueryVolumeInformationFile,
    NtSetInformationFile,
};
use windows_sys::Wdk::System::SystemServices::FILE_FS_FULL_SIZE_INFORMATION;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_NO_MORE_FILES, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LUID,
    OBJ_CASE_INSENSITIVE, UNICODE_STRING,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_REMOVED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FULL_DIR_INFO, FileFullDirectoryInfo,
    FileFullDirectoryRestartInfo, FlushFileBuffers, GetFileInformationByHandleEx, OPEN_EXISTING,
    SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// A call's failure as the call gave it.
pub enum Failed {
    Win32(u32),
    Status(i32),
}

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Win32(e) => write!(f, "error {e}"),
            Self::Status(s) => write!(f, "status {s:#010x}"),
        }
    }
}

pub type Answer<T> = Result<T, Failed>;

pub struct Handle(pub HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: an open handle this value owns, closed once.
        let _closed = unsafe { CloseHandle(self.0) };
    }
}

fn last() -> Failed {
    // SAFETY: no preconditions.
    Failed::Win32(unsafe { GetLastError() })
}

fn status(s: i32) -> Answer<()> {
    if s < 0 {
        Err(Failed::Status(s))
    } else {
        Ok(())
    }
}

pub fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// `CreateFileW` on `path`, everything shared.
pub fn win32(path: &Path, access: u32, disposition: u32, flags: u32) -> Answer<Handle> {
    let w = wide(path);
    // SAFETY: `w` is NUL-terminated and outlives the call; null attributes
    // and template are allowed.
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            access,
            7,
            ptr::null(),
            disposition,
            flags,
            ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err(last())
    } else {
        Ok(Handle(h))
    }
}

/// A folder's handle with `access` (Win32 adds read-attributes and
/// synchronize).
pub fn folder(path: &Path, access: u32) -> Answer<Handle> {
    win32(path, access, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS)
}

/// `NtCreateFile` of the bare `name` in the folder `root`, everything shared.
pub fn relative(
    root: &Handle,
    name: &[u16],
    access: u32,
    disposition: u32,
    options: u32,
) -> Answer<Handle> {
    let us = UNICODE_STRING {
        Length: (name.len() * 2) as u16,
        MaximumLength: (name.len() * 2) as u16,
        Buffer: name.as_ptr().cast_mut(),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: root.0,
        ObjectName: &us,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut h: HANDLE = ptr::null_mut();
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: every pointer is to a live local; `name` is not written to;
    // no allocation size and no extended attributes are given.
    let s = unsafe {
        NtCreateFile(
            &mut h,
            access,
            &oa,
            &mut io,
            ptr::null(),
            0x80,
            7,
            disposition,
            options,
            ptr::null(),
            0,
        )
    };
    status(s).map(|()| Handle(h))
}

/// A rename record: `flags`, the target folder's handle or none, the name.
fn record(flags: u32, root: Option<&Handle>, name: &[u16]) -> Vec<u64> {
    let at = offset_of!(FILE_RENAME_INFORMATION, FileName);
    let bytes = (at + name.len() * 2 + 2).max(size_of::<FILE_RENAME_INFORMATION>());
    let mut buf = vec![0u64; bytes.div_ceil(8)];
    let p = buf.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    // SAFETY: `buf` is zeroed, aligned to 8 and large enough for the
    // structure and the name after it.
    unsafe {
        (*p).Anonymous.Flags = flags;
        (*p).RootDirectory = root.map_or(ptr::null_mut(), |h| h.0);
        (*p).FileNameLength = (name.len() * 2) as u32;
        ptr::copy_nonoverlapping(
            name.as_ptr(),
            buf.as_mut_ptr().cast::<u8>().add(at).cast::<u16>(),
            name.len(),
        );
    }
    buf
}

/// `SetFileInformationByHandle` with rename `class` (22 `Ex`, 3 legacy).
pub fn rename_win32(
    file: &Handle,
    class: i32,
    flags: u32,
    root: Option<&Handle>,
    name: &[u16],
) -> Answer<()> {
    let r = record(flags, root, name);
    // SAFETY: `r` is a record of the class, alive for the call.
    let ok = unsafe {
        SetFileInformationByHandle(file.0, class, r.as_ptr().cast(), (r.len() * 8) as u32)
    };
    if ok == 0 { Err(last()) } else { Ok(()) }
}

/// `NtSetInformationFile` with rename `class` (65 `Ex`, 10 legacy).
pub fn rename_nt(
    file: &Handle,
    class: i32,
    flags: u32,
    root: Option<&Handle>,
    name: &[u16],
) -> Answer<()> {
    let r = record(flags, root, name);
    let mut io = IO_STATUS_BLOCK::default();
    // SAFETY: as `rename_win32`; `io` is writable.
    status(unsafe {
        NtSetInformationFile(
            file.0,
            &mut io,
            r.as_ptr().cast(),
            (r.len() * 8) as u32,
            class,
        )
    })
}

pub fn flush(h: &Handle) -> Answer<()> {
    // SAFETY: an open handle.
    if unsafe { FlushFileBuffers(h.0) } == 0 {
        Err(last())
    } else {
        Ok(())
    }
}

/// The names in the folder `h`, from the start.
pub fn list(h: &Handle) -> Answer<Vec<String>> {
    let mut names = Vec::new();
    let mut buf = vec![0u64; 8192];
    let mut class = FileFullDirectoryRestartInfo;
    loop {
        // SAFETY: `buf` is writable and aligned to 8, its length is given.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                h.0,
                class,
                buf.as_mut_ptr().cast::<c_void>(),
                (buf.len() * 8) as u32,
            )
        };
        if ok == 0 {
            // SAFETY: no preconditions.
            let e = unsafe { GetLastError() };
            return if e == ERROR_NO_MORE_FILES {
                Ok(names)
            } else {
                Err(Failed::Win32(e))
            };
        }
        class = FileFullDirectoryInfo;
        let base = buf.as_ptr().cast::<u8>();
        let mut at = 0usize;
        loop {
            // SAFETY: the call filled `buf` with a chain of entries, each
            // aligned to 8, its name inside `buf`.
            let (next, name) = unsafe {
                let e = base.add(at).cast::<FILE_FULL_DIR_INFO>();
                let n = ptr::addr_of!((*e).FileName).cast::<u16>();
                let len = (*e).FileNameLength as usize / 2;
                ((*e).NextEntryOffset, std::slice::from_raw_parts(n, len))
            };
            let name = String::from_utf16_lossy(name);
            if name != "." && name != ".." {
                names.push(name);
            }
            if next == 0 {
                break;
            }
            at += next as usize;
        }
    }
}

/// Bytes the caller may still use, asked through the folder's handle.
pub fn free(h: &Handle) -> Answer<u64> {
    let mut io = IO_STATUS_BLOCK::default();
    let mut v = FILE_FS_FULL_SIZE_INFORMATION::default();
    // SAFETY: `v` is a writable record of the class.
    status(unsafe {
        NtQueryVolumeInformationFile(
            h.0,
            &mut io,
            ptr::addr_of_mut!(v).cast(),
            size_of::<FILE_FS_FULL_SIZE_INFORMATION>() as u32,
            FileFsFullSizeInformation,
        )
    })?;
    Ok(v.CallerAvailableAllocationUnits as u64
        * u64::from(v.SectorsPerAllocationUnit)
        * u64::from(v.BytesPerSector))
}

/// Takes `SeChangeNotifyPrivilege` from this process: Windows then checks
/// the traverse right on every folder a path goes through.
pub fn check_traverse() {
    let name: Vec<u16> = "SeChangeNotifyPrivilege\0".encode_utf16().collect();
    let mut token: HANDLE = ptr::null_mut();
    let mut luid = LUID::default();
    // SAFETY: the pointers are to live locals; the token is closed below.
    unsafe {
        assert_ne!(
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token
            ),
            0
        );
        assert_ne!(
            LookupPrivilegeValueW(ptr::null(), name.as_ptr(), &mut luid),
            0
        );
        let t = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_REMOVED,
            }],
        };
        assert_ne!(
            AdjustTokenPrivileges(token, 0, &t, 0, ptr::null_mut(), ptr::null_mut()),
            0
        );
        assert_eq!(GetLastError(), 0, "the privilege was not there");
        CloseHandle(token);
    }
}
