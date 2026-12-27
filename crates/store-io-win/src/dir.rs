//! Directory handles: creation, exclusive file creation, rename by handle,
//! POSIX delete and directory flush.

use core::mem::offset_of;
use core::ops::ControlFlow;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use store_io_core::errno::{is_delete_pending, is_unsupported};
use store_io_core::error::OsError;
use store_io_platform::{FileMode, FileName, RawResult};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_CANT_ACCESS_FILE, ERROR_DIRECTORY,
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, ERROR_WRITE_PROTECT, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO,
    FileDispositionInfo, FileDispositionInfoEx, FileRenameInfo, FileRenameInfoEx, FindClose,
    FindFirstFileW, FindNextFileW, GetDiskFreeSpaceExW, OPEN_EXISTING, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::WindowsProgramming::{
    FILE_RENAME_FLAG_POSIX_SEMANTICS, FILE_RENAME_FLAG_REPLACE_IF_EXISTS,
};

use crate::file::WinFile;
use crate::sys::{self, Handle};

/// An open directory (`FILE_FLAG_BACKUP_SEMANTICS`, add-file access so
/// `FlushFileBuffers` is accepted).
#[derive(Debug)]
pub struct WinDir {
    handle: Handle,
    path: PathBuf,
    legacy_rename: AtomicBool,
    legacy_delete: AtomicBool,
}

impl WinDir {
    /// Opens `path`; with `create`, creates it if missing, then flushes its
    /// parent so the entry is durable. Also when the directory exists: an
    /// earlier attempt that died, or one racing this, may have made it
    /// without the flush. The parent of an existing directory is left as it
    /// is where it cannot be opened for the flush (`ERROR_ACCESS_DENIED`:
    /// Windows has no volume-wide flush an unprivileged caller may make, so
    /// a directory made under such a parent by an attempt that died, or
    /// raced this one, keeps an entry that may not be durable), where it is
    /// write-protected (`ERROR_WRITE_PROTECT`), or where it cannot be
    /// flushed (unsupported: SMB and WSL shares; `sync_dir` and the probe
    /// class such a volume). A directory made here whose flush fails is
    /// removed again (if it is still the one made), so a retry never meets
    /// it as existing.
    pub(crate) fn open(path: &Path, create: bool) -> RawResult<Self> {
        let path = std::path::absolute(path)
            .map_err(|e| sys::win32(e.raw_os_error().unwrap_or(0) as u32))?;
        let created = create && sys::create_directory(&path)?;
        let handle = open_dir_handle(&path)?;
        if create {
            if let Some(parent) = path.parent() {
                match flush_parent(parent) {
                    Ok(()) => {}
                    Err(e)
                        if !created
                            && (e.code == ERROR_ACCESS_DENIED as i32
                                || e.code == ERROR_WRITE_PROTECT as i32
                                || is_unsupported(e)) => {}
                    Err(e) => {
                        if created {
                            let _removed = remove_made(&path, &handle);
                        }
                        return Err(e);
                    }
                }
            }
        }
        Ok(Self {
            handle,
            path,
            legacy_rename: AtomicBool::new(false),
            legacy_delete: AtomicBool::new(false),
        })
    }

    /// The absolute directory path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether a rename on this directory had to fall back from
    /// `FileRenameInfoEx(POSIX_SEMANTICS)` to legacy `FileRenameInfo`
    /// (which fails when the target has open handles). Reported, never silent.
    #[must_use]
    pub fn used_legacy_rename(&self) -> bool {
        self.legacy_rename.load(Ordering::Relaxed)
    }

    /// Whether an unlink had to fall back from POSIX delete to `DeleteFileW`.
    #[must_use]
    pub fn used_legacy_delete(&self) -> bool {
        self.legacy_delete.load(Ordering::Relaxed)
    }

    pub(crate) fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Bytes the caller may still write to the volume holding the directory
    /// (`GetDiskFreeSpaceExW`'s `lpFreeBytesAvailableToCaller`: its quota
    /// counted).
    pub(crate) fn free_space(&self) -> RawResult<u64> {
        // With a trailing separator (a UNC share's root needs one).
        let mut dir = self.path.clone();
        dir.push("");
        let path = sys::wide(&dir);
        let mut avail = 0u64;
        // SAFETY: GetDiskFreeSpaceExW: `path` is NUL-terminated UTF-16 that
        // outlives the call; `avail` is writable; the other outputs are
        // optional and passed null.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                path.as_ptr(),
                &raw mut avail,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(sys::last_error());
        }
        Ok(avail)
    }

    /// Whether the directory holds no entry (`.` and `..` aside).
    pub(crate) fn is_empty(&self) -> RawResult<bool> {
        let mut empty = true;
        self.each_name(OsStr::new("*"), |_| {
            empty = false;
            ControlFlow::Break(())
        })?;
        Ok(empty)
    }

    /// The names that end in `suffix` (plain ASCII, no wildcard).
    pub(crate) fn names_ending_in(&self, suffix: &str) -> RawResult<Vec<FileName>> {
        let mut found = Vec::new();
        self.each_name(OsStr::new(&format!("*{suffix}")), |name| {
            // The pattern matches short names (`X~1.SIO`) too.
            if let Ok(name) = String::from_utf16(name) {
                if name.ends_with(suffix) {
                    found.extend(FileName::new(&name).ok());
                }
            }
            ControlFlow::Continue(())
        })?;
        Ok(found)
    }

    /// Hands `each` the names that match `pattern`, `.` and `..` aside,
    /// listed by the directory's path (`FindFirstFileW`).
    fn each_name(
        &self,
        pattern: &OsStr,
        mut each: impl FnMut(&[u16]) -> ControlFlow<()>,
    ) -> RawResult<()> {
        let pattern = sys::wide(&self.path.join(pattern));
        let mut data = core::mem::MaybeUninit::<WIN32_FIND_DATAW>::zeroed();
        // SAFETY: FindFirstFileW: `pattern` is NUL-terminated UTF-16 that
        // outlives the call; `data` is writable memory of the structure.
        let find = unsafe { FindFirstFileW(pattern.as_ptr(), data.as_mut_ptr()) };
        if find == INVALID_HANDLE_VALUE {
            let e = sys::last_error();
            // No match at all: not even `.` (a volume's root has none).
            return if e.code == ERROR_FILE_NOT_FOUND as i32 {
                Ok(())
            } else {
                Err(e)
            };
        }
        let result = loop {
            // SAFETY: the find call above, or FindNextFileW below, succeeded
            // and filled `data`.
            let d = unsafe { data.assume_init_ref() };
            let len = d
                .cFileName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(d.cFileName.len());
            let name = &d.cFileName[..len];
            let own = name == [u16::from(b'.')] || name == [u16::from(b'.'), u16::from(b'.')];
            if !own && each(name).is_break() {
                break Ok(());
            }
            // SAFETY: FindNextFileW on the open search handle `find`, with
            // `data` writable.
            if unsafe { FindNextFileW(find, data.as_mut_ptr()) } == 0 {
                let e = sys::last_error();
                break if e.code == ERROR_NO_MORE_FILES as i32 {
                    Ok(())
                } else {
                    Err(e)
                };
            }
        };
        // SAFETY: FindClose on the search handle opened above, once.
        let _closed = unsafe { FindClose(find) };
        result
    }

    pub(crate) fn child(&self, name: &FileName) -> PathBuf {
        self.path.join(name.as_str())
    }

    /// The volume serial and file id of the file `name` names now, read
    /// through a handle with attribute access only, every share mode, and
    /// no reparse point followed (the container is a plain file).
    pub(crate) fn child_id(&self, name: &FileName) -> RawResult<(u64, [u8; 16])> {
        let h = sys::create_file(
            &self.child(name),
            FILE_READ_ATTRIBUTES,
            sys::SHARE_ALL,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )?;
        sys::file_id(&h)
    }

    pub(crate) fn create_file(&self, name: &FileName) -> RawResult<WinFile> {
        WinFile::open(&self.child(name), FileMode::ReadWrite, true)
    }

    pub(crate) fn open_file(&self, name: &FileName, mode: FileMode) -> RawResult<WinFile> {
        WinFile::open(&self.child(name), mode, false)
    }

    /// Renames the open `file` over `to` in this directory.
    pub(crate) fn rename_replace(&self, to: &FileName, file: &WinFile) -> RawResult<()> {
        let target = self.child(to);
        let ex = rename_record(
            &target,
            FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS,
        );
        match sys::set_file_info(file.handle(), FileRenameInfoEx, &ex) {
            Ok(()) => Ok(()),
            Err(e) if sys::is_unsupported(e) => {
                self.legacy_rename.store(true, Ordering::Relaxed);
                let legacy = rename_record(&target, 1);
                sys::set_file_info(file.handle(), FileRenameInfo, &legacy)
            }
            Err(e) => Err(e),
        }
    }

    /// Renames the open `file` to `to` in this directory, refusing if `to`
    /// exists (`ERROR_ALREADY_EXISTS`), a file being deleted included: it
    /// holds its name until its last handle closes. Windows versions differ
    /// there (Server 2025 says the name exists, a newer Windows 11 that it
    /// is being deleted), so the second is reported as the first
    /// ([`name_taken`]).
    pub(crate) fn rename_noreplace(&self, to: &FileName, file: &WinFile) -> RawResult<()> {
        self.rename_to_free(to, file).map_err(name_taken)
    }

    /// [`Self::rename_noreplace`]'s rename, its refusal as Windows gives it.
    fn rename_to_free(&self, to: &FileName, file: &WinFile) -> RawResult<()> {
        let target = self.child(to);
        let ex = rename_record(&target, FILE_RENAME_FLAG_POSIX_SEMANTICS);
        match sys::set_file_info(file.handle(), FileRenameInfoEx, &ex) {
            Ok(()) => Ok(()),
            Err(e) if sys::is_unsupported(e) => {
                self.legacy_rename.store(true, Ordering::Relaxed);
                // ReplaceIfExists FALSE.
                let legacy = rename_record(&target, 0);
                sys::set_file_info(file.handle(), FileRenameInfo, &legacy)
            }
            Err(e) => Err(e),
        }
    }

    /// Renames the open `file` over `to` in this directory, from wherever
    /// it is on this volume, with POSIX semantics only (open handles of the
    /// replaced file keep working): `None` where the volume has none (the
    /// legacy rename fails while the replaced file is open).
    pub(crate) fn rename_into(&self, to: &FileName, file: &WinFile) -> Option<RawResult<()>> {
        let ex = rename_record(
            &self.child(to),
            FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS,
        );
        match sys::set_file_info(file.handle(), FileRenameInfoEx, &ex) {
            Err(e) if sys::is_unsupported(e) => None,
            r => Some(r),
        }
    }

    /// Removes `name` with POSIX semantics (open handles keep working).
    pub(crate) fn unlink(&self, name: &FileName) -> RawResult<()> {
        let path = self.child(name);
        let h = sys::create_file(
            &path,
            DELETE | FILE_READ_ATTRIBUTES,
            sys::SHARE_ALL,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )?;
        let (attrs, _tag) = match sys::attribute_tag(&h) {
            // Deleted through another handle since the open (NTFS answers
            // for a deleted file; a file system that refuses): as below.
            Err(e) if deleted_meanwhile(e) => return Ok(()),
            r => r?,
        };
        if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(sys::win32(ERROR_CANT_ACCESS_FILE));
        }
        self.delete_through(h, &path)
    }

    /// Deletes the file `h` (opened with delete access at `path`) with
    /// POSIX semantics, else the legacy disposition, else `DeleteFileW`.
    /// A file deleted through another handle since `h` was opened is `Ok`.
    fn delete_through(&self, h: Handle, path: &Path) -> RawResult<()> {
        let flags: u32 = FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS;
        let deleted = match sys::set_file_info(&h, FileDispositionInfoEx, &flags.to_le_bytes()) {
            Err(e) if sys::is_unsupported(e) => {
                self.legacy_delete.store(true, Ordering::Relaxed);
                match sys::set_file_info(&h, FileDispositionInfo, &[1u8]) {
                    Err(e) if !deleted_meanwhile(e) => {
                        drop(h);
                        return sys::delete_file(path);
                    }
                    r => r,
                }
            }
            r => r,
        };
        match deleted {
            // The file opened was deleted through another handle since (a
            // remove, or a replace renaming over the name, that finished):
            // this remove takes effect before that change.
            Err(e) if deleted_meanwhile(e) => Ok(()),
            r => r,
        }
    }

    /// `FlushFileBuffers` on the directory handle.
    pub(crate) fn sync(&self) -> RawResult<()> {
        sys::flush_file_buffers(&self.handle)
    }
}

/// The error a no-replace rename reports: a target name whose file is being
/// deleted is taken (`ERROR_ALREADY_EXISTS`); every other failure as it is.
/// The renamed file being deleted itself is another error,
/// `ERROR_ACCESS_DENIED` (measured on Windows 11, 10.0.26300).
fn name_taken(e: OsError) -> OsError {
    if is_delete_pending(e) {
        sys::win32(ERROR_ALREADY_EXISTS)
    } else {
        e
    }
}

/// Removes the directory `path` names if it is the one `h` is open on (the
/// same volume and file id): a second handle to it, with delete access,
/// marked for deletion with POSIX semantics (its name goes at once, so a
/// retry can make it again while another opener holds it; else the legacy
/// disposition, when its last handle closes); one that is not empty stays.
/// (`ReOpenFile` refuses a directory handle.) The handle is opened by path
/// after the create, so a directory swapped in between the two would be
/// the one checked against: an empty directory at worst.
fn remove_made(path: &Path, h: &Handle) -> RawResult<()> {
    let d = sys::create_file(
        path,
        DELETE | FILE_READ_ATTRIBUTES,
        sys::SHARE_ALL,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    if sys::file_id(&d)? != sys::file_id(h)? {
        return Err(sys::win32(ERROR_CANT_ACCESS_FILE));
    }
    let flags: u32 = FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS;
    match sys::set_file_info(&d, FileDispositionInfoEx, &flags.to_le_bytes()) {
        Err(e) if sys::is_unsupported(e) => sys::set_file_info(&d, FileDispositionInfo, &[1u8]),
        r => r,
    }
}

/// Flushes the directory `parent`, opened with only the right a directory
/// needs to have been made in it (`FILE_ADD_SUBDIRECTORY`, which is
/// `FILE_APPEND_DATA`, enough for `FlushFileBuffers`), following reparse
/// points: the directory `path` names, which holds the entry.
fn flush_parent(parent: &Path) -> RawResult<()> {
    let h = sys::create_file(
        parent,
        FILE_ADD_SUBDIRECTORY,
        sys::SHARE_ALL,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS,
    )?;
    sys::flush_file_buffers(&h)
}

/// Whether a call on an open handle failed because its file was deleted
/// through another handle since it was opened: `STATUS_FILE_DELETED`, which
/// the handle mapping reports as `ERROR_FILE_NOT_FOUND` (a call on a handle
/// meets no other missing name).
fn deleted_meanwhile(e: store_io_core::error::OsError) -> bool {
    e == sys::win32(ERROR_FILE_NOT_FOUND)
}

/// Opens a directory handle with add-file access, refusing reparse points.
fn open_dir_handle(path: &Path) -> RawResult<Handle> {
    let h = sys::create_file(
        path,
        FILE_LIST_DIRECTORY | FILE_ADD_FILE | FILE_READ_ATTRIBUTES,
        sys::SHARE_ALL,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    let (attrs, _tag) = sys::attribute_tag(&h)?;
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(sys::win32(ERROR_CANT_ACCESS_FILE));
    }
    if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(sys::win32(ERROR_DIRECTORY));
    }
    Ok(h)
}

/// A `FILE_RENAME_INFO` record with a full target path, laid out by hand
/// because the structure ends in a flexible array.
fn rename_record(target: &Path, flags_or_replace: u32) -> Vec<u8> {
    let name = sys::wide(target);
    let name_bytes = (name.len() - 1) * 2;
    let name_off = offset_of!(FILE_RENAME_INFO, FileName);
    let mut rec = vec![0u8; name_off + name_bytes + 2];
    // The first field is a union of ReplaceIfExists (BOOLEAN) and Flags
    // (u32); writing the u32 covers both readings.
    rec[..4].copy_from_slice(&flags_or_replace.to_le_bytes());
    let len_off = offset_of!(FILE_RENAME_INFO, FileNameLength);
    rec[len_off..len_off + 4].copy_from_slice(&(name_bytes as u32).to_le_bytes());
    for (i, ch) in name.iter().enumerate() {
        let at = name_off + i * 2;
        rec[at..at + 2].copy_from_slice(&ch.to_le_bytes());
    }
    rec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rename_record_layout_matches_the_c_structure() {
        let rec = rename_record(Path::new("C:\\x\\y"), 3);
        let name_off = offset_of!(FILE_RENAME_INFO, FileName);
        assert_eq!(&rec[..4], &3u32.to_le_bytes());
        let root_off = offset_of!(FILE_RENAME_INFO, RootDirectory);
        assert!(
            rec[root_off..root_off + size_of::<usize>()]
                .iter()
                .all(|&b| b == 0)
        );
        let len_off = offset_of!(FILE_RENAME_INFO, FileNameLength);
        assert_eq!(&rec[len_off..len_off + 4], &(6u32 * 2).to_le_bytes());
        assert_eq!(rec.len(), name_off + 12 + 2);
        assert_eq!(&rec[name_off..name_off + 2], &(b'C' as u16).to_le_bytes());
        assert_eq!(&rec[rec.len() - 2..], &[0, 0]);
    }

    /// A file of `dir` held delete-pending (a legacy delete, the name kept
    /// until the returned handle closes), and what each by-name operation
    /// of the directory makes of the name meanwhile.
    #[allow(clippy::unwrap_used)]
    fn held_delete_pending(dir: &WinDir, n: &FileName) -> Handle {
        drop(dir.create_file(n).unwrap());
        let h = sys::create_file(
            &dir.child(n),
            DELETE | FILE_READ_ATTRIBUTES,
            sys::SHARE_ALL,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .unwrap();
        sys::set_file_info(&h, FileDispositionInfo, &[1u8]).unwrap();
        h
    }

    /// A delete-pending name (row 43: a read racing a remove meets it while
    /// the remove's handle is open) is gone to every open of an existing
    /// file, for reading or writing, to the identity read and to an unlink
    /// (POSIX or legacy); a create there or a rename over it fails
    /// `ERROR_DELETE_PENDING`, never `ERROR_ACCESS_DENIED`, and a rename
    /// that may not replace finds the name taken (`ERROR_ALREADY_EXISTS`),
    /// whichever of the two this Windows says. Once the last handle closes
    /// the name is free.
    /// A real refusal stays `ERROR_ACCESS_DENIED`: a read-only file opened
    /// for writing, a directory opened as a file.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_a_delete_pending_name_is_gone_and_a_refusal_stays_one() {
        use windows_sys::Win32::Foundation::ERROR_DELETE_PENDING;
        let base = std::env::temp_dir().join(format!("sio-win-pending-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        let dir = WinDir::open(&base, true).unwrap();
        let n = FileName::new("m").unwrap();
        let held = held_delete_pending(&dir, &n);
        let gone = sys::win32(ERROR_FILE_NOT_FOUND);
        for mode in [FileMode::ReadOnly, FileMode::ReadWrite] {
            assert_eq!(dir.open_file(&n, mode).err(), Some(gone), "{mode:?}");
        }
        assert_eq!(dir.child_id(&n).err(), Some(gone));
        assert_eq!(dir.unlink(&n).err(), Some(gone));
        assert_eq!(sys::delete_file(&dir.child(&n)).err(), Some(gone));
        let pending = sys::win32(ERROR_DELETE_PENDING);
        assert_eq!(dir.create_file(&n).err(), Some(pending));
        // A rename over the name cannot take it until the last handle
        // closes, and says why.
        let t = dir.create_file(&FileName::new("t").unwrap()).unwrap();
        assert_eq!(dir.rename_replace(&n, &t).err(), Some(pending));
        let taken = sys::win32(ERROR_ALREADY_EXISTS);
        assert_eq!(dir.rename_noreplace(&n, &t).err(), Some(taken));
        if let Some(r) = dir.rename_into(&n, &t) {
            assert_eq!(r.err(), Some(pending));
        }
        drop((held, t));
        drop(dir.create_file(&n).unwrap());
        // Real refusals.
        let ro = FileName::new("ro").unwrap();
        drop(dir.create_file(&ro).unwrap());
        let mut perm = std::fs::metadata(dir.child(&ro)).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(dir.child(&ro), perm.clone()).unwrap();
        let denied = sys::win32(ERROR_ACCESS_DENIED);
        assert_eq!(dir.open_file(&ro, FileMode::ReadWrite).err(), Some(denied));
        assert!(dir.open_file(&ro, FileMode::ReadOnly).is_ok());
        std::fs::create_dir(base.join("sub")).unwrap();
        let sub = FileName::new("sub").unwrap();
        assert_eq!(dir.open_file(&sub, FileMode::ReadOnly).err(), Some(denied));
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(dir.child(&ro), perm).unwrap();
        drop(dir);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The no-replace rename's error, whichever of the two this Windows
    /// gives for a name being deleted: taken; a refusal stays one.
    #[test]
    fn test_a_name_being_deleted_is_taken_to_a_no_replace_rename() {
        use windows_sys::Win32::Foundation::ERROR_DELETE_PENDING;
        let taken = sys::win32(ERROR_ALREADY_EXISTS);
        assert_eq!(name_taken(sys::win32(ERROR_DELETE_PENDING)), taken);
        assert_eq!(name_taken(taken), taken);
        let refused = sys::win32(ERROR_ACCESS_DENIED);
        assert_eq!(name_taken(refused), refused);
    }

    /// A reopen of a file held delete-pending goes through the handle, not
    /// the name, and succeeds (its failures take the open mapping all the
    /// same); a directory made at a name being deleted fails
    /// `ERROR_DELETE_PENDING`, never `ERROR_ACCESS_DENIED`.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_a_reopen_or_a_directory_at_a_delete_pending_name_is_told_apart() {
        use windows_sys::Win32::Foundation::{ERROR_DELETE_PENDING, GENERIC_READ};
        let base = std::env::temp_dir().join(format!("sio-win-pending2-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        let dir = WinDir::open(&base, true).unwrap();
        let n = FileName::new("m").unwrap();
        drop(dir.create_file(&n).unwrap());
        let reader = sys::create_file(
            &dir.child(&n),
            GENERIC_READ,
            sys::SHARE_ALL,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .unwrap();
        let held = sys::create_file(
            &dir.child(&n),
            DELETE | FILE_READ_ATTRIBUTES,
            sys::SHARE_ALL,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .unwrap();
        sys::set_file_info(&held, FileDispositionInfo, &[1u8]).unwrap();
        assert!(sys::reopen(&reader, GENERIC_READ, sys::SHARE_ALL, 0).is_ok());
        drop((reader, held));
        let sub = base.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let held = sys::create_file(
            &sub,
            DELETE | FILE_READ_ATTRIBUTES,
            sys::SHARE_ALL,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .unwrap();
        sys::set_file_info(&held, FileDispositionInfo, &[1u8]).unwrap();
        let pending = Some(sys::win32(ERROR_DELETE_PENDING));
        assert_eq!(sys::create_directory(&sub).err(), pending);
        assert_eq!(WinDir::open(&sub, true).err(), pending);
        drop((held, dir));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A rename over a name whose remove (POSIX disposition, as `unlink`
    /// sets it) still holds its handle fails `ERROR_DELETE_PENDING`, the
    /// mapping the engine's `NameBusy` reads, and renames nothing: the
    /// temporary file is still there. Once the remover closes, it works.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_a_rename_over_a_name_a_posix_delete_holds_is_delete_pending() {
        use windows_sys::Win32::Foundation::ERROR_DELETE_PENDING;
        let base = std::env::temp_dir().join(format!("sio-win-posixpend-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        let dir = WinDir::open(&base, true).unwrap();
        let (n, t) = (FileName::new("m").unwrap(), FileName::new("m.tmp").unwrap());
        drop(dir.create_file(&n).unwrap());
        let remover = sys::create_file(
            &dir.child(&n),
            DELETE | FILE_READ_ATTRIBUTES,
            sys::SHARE_ALL,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .unwrap();
        let flags =
            (FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS).to_le_bytes();
        sys::set_file_info(&remover, FileDispositionInfoEx, &flags).unwrap();
        let file = dir.create_file(&t).unwrap();
        let temp = sys::file_id(file.handle()).unwrap();
        assert_eq!(
            dir.rename_replace(&n, &file).err(),
            Some(sys::win32(ERROR_DELETE_PENDING))
        );
        assert_eq!(
            dir.child_id(&t).unwrap().1,
            temp.1,
            "the temporary file stays"
        );
        drop(remover);
        dir.rename_replace(&n, &file).unwrap();
        assert_eq!(dir.child_id(&n).unwrap().1, temp.1);
        drop((file, dir));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Two removes of one name whose opens both landed before either
    /// deleted: both deletes succeed while both handles are open (the file
    /// goes once); once the first closes, the second's finds the file
    /// deleted (`ERROR_FILE_NOT_FOUND` from the handle mapping, never
    /// `ERROR_ACCESS_DENIED`), and the remove counts it done, as it does a
    /// file a replace renamed over meanwhile.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_a_delete_through_a_handle_whose_file_is_deleted_finds_it_gone() {
        let base = std::env::temp_dir().join(format!("sio-win-deleted-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        let dir = WinDir::open(&base, true).unwrap();
        let n = FileName::new("m").unwrap();
        let open = || {
            sys::create_file(
                &dir.child(&n),
                DELETE | FILE_READ_ATTRIBUTES,
                sys::SHARE_ALL,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
            )
            .unwrap()
        };
        let flags =
            (FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS).to_le_bytes();
        let delete = |h: &Handle| match sys::set_file_info(h, FileDispositionInfoEx, &flags) {
            Err(e) if sys::is_unsupported(e) => sys::set_file_info(h, FileDispositionInfo, &[1u8]),
            r => r,
        };
        drop(dir.create_file(&n).unwrap());
        let (first, second) = (open(), open());
        delete(&first).unwrap();
        delete(&second).unwrap();
        drop((first, second));
        drop(dir.create_file(&n).unwrap());
        let (first, second) = (open(), open());
        delete(&first).unwrap();
        drop(first);
        assert_eq!(delete(&second), Err(sys::win32(ERROR_FILE_NOT_FOUND)));
        // A remove through such a handle is done: the other went first.
        dir.delete_through(second, &dir.child(&n)).unwrap();
        // So is one whose file a rename replaced meanwhile; the name keeps
        // the file renamed over it.
        drop(dir.create_file(&n).unwrap());
        let held = open();
        let t = dir.create_file(&FileName::new("t").unwrap()).unwrap();
        dir.rename_replace(&n, &t).unwrap();
        let replaced = sys::file_id(t.handle()).unwrap();
        drop(t);
        dir.delete_through(held, &dir.child(&n)).unwrap();
        assert_eq!(dir.child_id(&n).unwrap().1, replaced.1);
        drop(dir);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A made directory is removed through a handle checked to be on it; a
    /// different directory at the path is never removed.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_a_made_directory_is_removed_only_through_its_own_handle() {
        let base = std::env::temp_dir().join(format!("sio-win-remove-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let ha = open_dir_handle(&a).unwrap();
        assert!(remove_made(&b, &ha).is_err());
        assert!(b.is_dir());
        remove_made(&a, &ha).unwrap();
        // POSIX semantics: the name is gone while the handle is still open,
        // so a retry can make the directory again at once.
        std::fs::create_dir(&a).unwrap();
        drop(ha);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
