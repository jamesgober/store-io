//! Directory handles: creation, exclusive file creation, rename by handle,
//! POSIX delete and directory flush.
//!
//! A directory's path is looked up once, when it is opened. Every file is
//! found through the directory's handle from then on: a junction, a `subst`
//! drive or a mount point on the path may be pointed elsewhere meanwhile,
//! and what is done there would be neither flushed here nor on the device
//! that was probed.

use core::ops::ControlFlow;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use store_io_core::errno::{is_delete_pending, is_not_found, is_unsupported};
use store_io_core::error::OsError;
use store_io_platform::{FileMode, FileName, RawResult};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BAD_PATHNAME, ERROR_CANT_ACCESS_FILE,
    ERROR_CANT_RESOLVE_FILENAME, ERROR_DIRECTORY, ERROR_FILE_NOT_FOUND, ERROR_INVALID_NAME,
    ERROR_INVALID_REPARSE_DATA, ERROR_PATH_NOT_FOUND, ERROR_REPARSE_POINT_ENCOUNTERED,
    ERROR_WRITE_PROTECT,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FileDispositionInfo,
    FileDispositionInfoEx, OPEN_EXISTING,
};
use windows_sys::Win32::System::WindowsProgramming::{
    FILE_RENAME_FLAG_POSIX_SEMANTICS, FILE_RENAME_FLAG_REPLACE_IF_EXISTS,
};

use crate::file::WinFile;
use crate::sys::{self, Handle, RenameHow};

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
    /// class such a volume). A path that is a root (a volume's, or a `subst`
    /// drive's, whose folder has its entry elsewhere) exists and has no
    /// parent to flush. A directory made here whose flush fails is
    /// removed again (if it is still the one made), so a retry never meets
    /// it as existing.
    pub(crate) fn open(path: &Path, create: bool) -> RawResult<Self> {
        let path = std::path::absolute(path)
            .map_err(|e| sys::win32(e.raw_os_error().unwrap_or(0) as u32))?;
        let handle = match (create, path.parent(), path.file_name()) {
            (true, Some(parent), Some(name)) => open_or_make(&path, parent, name)?,
            _ => open_dir_handle(&path)?,
        };
        Ok(Self {
            handle,
            path,
            legacy_rename: AtomicBool::new(false),
            legacy_delete: AtomicBool::new(false),
        })
    }

    /// The absolute path the directory was opened by. It may lead elsewhere
    /// by now; the handle does not.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether a rename on this directory had to fall back from
    /// `FileRenameInformationEx` with POSIX semantics to the legacy class
    /// (which fails when the target has open handles). Reported, never silent.
    #[must_use]
    pub fn used_legacy_rename(&self) -> bool {
        self.legacy_rename.load(Ordering::Relaxed)
    }

    /// Whether an unlink had to fall back from POSIX delete to the legacy
    /// disposition.
    #[must_use]
    pub fn used_legacy_delete(&self) -> bool {
        self.legacy_delete.load(Ordering::Relaxed)
    }

    pub(crate) fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Bytes the caller may still write to the volume holding the directory,
    /// its quota counted.
    pub(crate) fn free_space(&self) -> RawResult<u64> {
        sys::free_space(&self.handle)
    }

    /// Whether the directory holds no entry (`.` and `..` aside).
    pub(crate) fn is_empty(&self) -> RawResult<bool> {
        let mut empty = true;
        self.each_name("*", |_| {
            empty = false;
            ControlFlow::Break(())
        })?;
        Ok(empty)
    }

    /// The names that contain `part` (plain ASCII, no wildcard).
    pub(crate) fn names_containing(&self, part: &str) -> RawResult<Vec<FileName>> {
        let mut found = Vec::new();
        self.each_name(&format!("*{part}*"), |name| {
            // The pattern may match in another case.
            if let Ok(name) = String::from_utf16(name) {
                if name.contains(part) {
                    found.extend(FileName::new(&name).ok());
                }
            }
            ControlFlow::Continue(())
        })?;
        Ok(found)
    }

    /// `r`, of a call that found something by name in this directory, with
    /// one error for a directory made a junction or a mount point since it
    /// was opened (`ERROR_REPARSE_POINT_ENCOUNTERED`): each file system has
    /// its own, and ReFS of Server 2022 one that a bad name gets too, so the
    /// directory is looked at.
    fn told_turned<T>(&self, r: RawResult<T>) -> RawResult<T> {
        r.map_err(|e| {
            let may_be = [
                ERROR_CANT_RESOLVE_FILENAME,
                ERROR_BAD_PATHNAME,
                ERROR_INVALID_REPARSE_DATA,
            ];
            match sys::not_turned(&self.handle) {
                Err(turned) if may_be.map(sys::win32).contains(&e) => turned,
                _ => e,
            }
        })
    }

    /// Hands `each` the names that match `pattern`, `.` and `..` aside.
    fn each_name(
        &self,
        pattern: &str,
        mut each: impl FnMut(&[u16]) -> ControlFlow<()>,
    ) -> RawResult<()> {
        const DOT: u16 = b'.' as u16;
        self.told_turned(sys::names_at(&self.handle, pattern, |name| {
            if name == [DOT] || name == [DOT, DOT] {
                ControlFlow::Continue(())
            } else {
                each(name)
            }
        }))
    }

    /// The path the directory was opened by, which may lead elsewhere now.
    pub(crate) fn opened_by(&self) -> &Path {
        &self.path
    }

    /// What `name`'s path was when the directory was opened: to name the
    /// file, never to open it.
    pub(crate) fn child(&self, name: &FileName) -> PathBuf {
        self.path.join(name.as_str())
    }

    /// The volume serial and file id of the file `name` names now, read
    /// through a handle with attribute access only, every share mode, and
    /// no reparse point followed (the container is a plain file).
    pub(crate) fn child_id(&self, name: &FileName) -> RawResult<(u64, [u8; 16])> {
        let h = self.open_at(
            name,
            FILE_READ_ATTRIBUTES,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )?;
        sys::file_id(&h)
    }

    pub(crate) fn create_file(&self, name: &FileName) -> RawResult<WinFile> {
        self.open_as(name, FileMode::ReadWrite, true)
    }

    pub(crate) fn open_file(&self, name: &FileName, mode: FileMode) -> RawResult<WinFile> {
        self.open_as(name, mode, false)
    }

    fn open_as(&self, name: &FileName, mode: FileMode, create: bool) -> RawResult<WinFile> {
        if create {
            let _allowed = new_name(name)?;
        }
        WinFile::open_with(
            mode,
            create,
            self.child(name),
            |access, disposition, flags| self.open_at(name, access, disposition, flags),
        )
    }

    /// `name` of this directory, opened as `CreateFileW` would.
    fn open_at(
        &self,
        name: &FileName,
        access: u32,
        disposition: u32,
        flags: u32,
    ) -> RawResult<Handle> {
        let name = name.as_str();
        self.told_turned(sys::open_at(&self.handle, name, access, disposition, flags))
    }

    /// Renames the open `file` over `to` in this directory.
    pub(crate) fn rename_replace(&self, to: &FileName, file: &WinFile) -> RawResult<()> {
        self.rename(to, file, true)
    }

    /// Renames the open `file` to `to` in this directory: with POSIX
    /// semantics, else the legacy rename. Where the file system refuses
    /// both, nothing was renamed.
    fn rename(&self, to: &FileName, file: &WinFile, replace: bool) -> RawResult<()> {
        let mut flags = FILE_RENAME_FLAG_POSIX_SEMANTICS;
        if replace {
            flags |= FILE_RENAME_FLAG_REPLACE_IF_EXISTS;
        }
        let to = new_name(to)?;
        let rename = |how| sys::rename_at(file.handle(), how, &self.handle, to);
        match rename(RenameHow::Flags(flags)) {
            Err(e) if sys::is_unsupported(e) => {
                self.legacy_rename.store(true, Ordering::Relaxed);
                rename(RenameHow::Legacy { replace })
            }
            r => r,
        }
    }

    /// Renames the open `file` to `to` in this directory, refusing if `to`
    /// exists (`ERROR_ALREADY_EXISTS`), a file being deleted included: it
    /// holds its name until its last handle closes. Windows versions differ
    /// there (Server 2025 says the name exists, a newer Windows 11 that it
    /// is being deleted), so the second is reported as the first
    /// ([`name_taken`]).
    pub(crate) fn rename_noreplace(&self, to: &FileName, file: &WinFile) -> RawResult<()> {
        self.rename(to, file, false).map_err(name_taken)
    }

    /// Renames the open `file` over `to` in this directory, from wherever
    /// it is on this volume, with POSIX semantics only (open handles of the
    /// replaced file keep working): `None` where the volume has none (the
    /// legacy rename fails while the replaced file is open).
    ///
    /// A rename cannot be told to follow no reparse point, and this
    /// directory, if it is empty, may have been made one since it was
    /// opened: refused before, and after, where the file may have gone
    /// elsewhere (`ERROR_REPARSE_POINT_ENCOUNTERED`, which says nothing
    /// about the outcome). A rename inside one directory needs no such
    /// look: the file it renames is in it, and only an empty directory can
    /// be turned.
    pub(crate) fn rename_into(&self, to: &FileName, file: &WinFile) -> Option<RawResult<()>> {
        let how =
            RenameHow::Flags(FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS);
        if let Err(e) = sys::not_turned(&self.handle) {
            return Some(Err(e));
        }
        match new_name(to).and_then(|to| sys::rename_at(file.handle(), how, &self.handle, to)) {
            Err(e) if sys::is_unsupported(e) => None,
            // Whatever the second look fails with, the file has moved: never
            // an error that is read as a refusal of the rename. (No test
            // turns the directory during the call.)
            r => Some(r.and_then(|()| {
                sys::not_turned(&self.handle)
                    .map_err(|_| sys::win32(ERROR_REPARSE_POINT_ENCOUNTERED))
            })),
        }
    }

    /// Removes `name` with POSIX semantics (open handles keep working).
    pub(crate) fn unlink(&self, name: &FileName) -> RawResult<()> {
        let h = self.open_at(
            name,
            DELETE | FILE_READ_ATTRIBUTES,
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
        self.delete_through(&h)
    }

    /// Deletes the file `h` (opened with delete access) with POSIX
    /// semantics, else the legacy disposition. A file deleted through
    /// another handle since `h` was opened is `Ok`.
    fn delete_through(&self, h: &Handle) -> RawResult<()> {
        let flags: u32 = FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS;
        let deleted = match sys::set_file_info(h, FileDispositionInfoEx, flags.to_le_bytes()) {
            Err(e) if sys::is_unsupported(e) => {
                self.legacy_delete.store(true, Ordering::Relaxed);
                sys::set_file_info(h, FileDispositionInfo, [1u8])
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

/// `name`, for a file that gets it now. Refused (`ERROR_INVALID_NAME`):
/// what the kernel would take as it is but Win32 programs could then not
/// open or delete, a trailing dot or space and the device names.
fn new_name(name: &FileName) -> RawResult<&str> {
    let n = name.as_str();
    if n.ends_with(['.', ' ']) || name.is_device_name() {
        Err(sys::win32(ERROR_INVALID_NAME))
    } else {
        Ok(n)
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

/// Opens the directory `name` in `parent`, made if missing, and flushes
/// `parent`; `path` is both. The parent's path is looked up once: the
/// directory is made, found and removed again through the handle that is
/// flushed, wherever the path leads by then.
fn open_or_make(path: &Path, parent: &Path, name: &OsStr) -> RawResult<Handle> {
    let parent = match open_parent(parent) {
        Ok(h) => h,
        // Nothing can be made there: an existing directory is as good as it
        // is, a missing one gets this refusal.
        Err(e) if stays_unflushed(e) => {
            return open_dir_handle(path).map_err(|open| if is_not_found(open) { e } else { open });
        }
        Err(e) if e == sys::win32(ERROR_FILE_NOT_FOUND) => {
            return Err(sys::win32(ERROR_PATH_NOT_FOUND));
        }
        Err(e) => return Err(e),
    };
    if let Ok((attributes, _tag)) = sys::attribute_tag(&parent) {
        if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(sys::win32(ERROR_PATH_NOT_FOUND));
        }
    }
    let (handle, made) = open_or_make_in(&parent, name)?;
    // Whoever makes a directory may use it through that handle whatever its
    // rights say, and through its parent's handle a name has no limit but
    // its own. A directory that no later open by the path gets (its rights
    // refuse, or Win32 finds the path too long) must not be handed out,
    // whoever made it; nor one just made that the path does not lead to by
    // now. (One that was there needs no file id for this: a share may have
    // none.)
    if let Err(e) = opens_again(path, made.then_some(&handle)) {
        if made {
            let _removed = remove_made(&parent, name, &handle);
        }
        return Err(e);
    }
    match sys::flush_file_buffers(&parent) {
        Err(e) if made || !stays_unflushed(e) => {
            if made {
                let _removed = remove_made(&parent, name, &handle);
            }
            Err(e)
        }
        _ => Ok(handle),
    }
}

/// Whether `path` opens as a directory, and as the one `made` is open on.
fn opens_again(path: &Path, made: Option<&Handle>) -> RawResult<()> {
    let found = open_dir_handle(path)?;
    match made {
        Some(h) if sys::file_id(&found)? != sys::file_id(h)? => {
            Err(sys::win32(ERROR_CANT_ACCESS_FILE))
        }
        _ => Ok(()),
    }
}

/// Opens the directory `parent` with only the right a directory needs to be
/// made in it (`FILE_ADD_SUBDIRECTORY`, which is `FILE_APPEND_DATA`, enough
/// for `FlushFileBuffers`), following reparse points: the directory that
/// holds the entry.
fn open_parent(parent: &Path) -> RawResult<Handle> {
    sys::create_file(
        parent,
        FILE_ADD_SUBDIRECTORY,
        sys::SHARE_ALL,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS,
    )
}

/// Whether a parent that fails so is not an error for a directory that
/// exists already (see [`WinDir::open`]).
fn stays_unflushed(e: OsError) -> bool {
    e.code == ERROR_ACCESS_DENIED as i32
        || e.code == ERROR_WRITE_PROTECT as i32
        || is_unsupported(e)
}

/// The directory `name` of the open `parent`, and whether this call made it.
fn open_or_make_in(parent: &Handle, name: &OsStr) -> RawResult<(Handle, bool)> {
    if let Some(h) = sys::make_directory_at(parent, name, DIR_ACCESS)? {
        return Ok((h, true));
    }
    let h = sys::open_directory_at(parent, name, DIR_ACCESS)?;
    Ok((plain_directory(h)?, false))
}

/// Removes the directory `name` of the open `parent` if it is the one `h`
/// is open on (the same volume and file id): a second handle to it, with
/// delete access, marked for deletion with POSIX semantics (its name goes at
/// once, so a retry can make it again while another opener holds it; else
/// the legacy disposition, when its last handle closes); one that is not
/// empty stays. (`ReOpenFile` refuses a directory handle.)
fn remove_made(parent: &Handle, name: &OsStr, h: &Handle) -> RawResult<()> {
    let d = sys::open_directory_at(parent, name, DELETE | FILE_READ_ATTRIBUTES)?;
    if sys::file_id(&d)? != sys::file_id(h)? {
        return Err(sys::win32(ERROR_CANT_ACCESS_FILE));
    }
    let flags: u32 = FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS;
    match sys::set_file_info(&d, FileDispositionInfoEx, flags.to_le_bytes()) {
        Err(e) if sys::is_unsupported(e) => sys::set_file_info(&d, FileDispositionInfo, [1u8]),
        r => r,
    }
}

/// Whether a call on an open handle failed because its file was deleted
/// through another handle since it was opened: `STATUS_FILE_DELETED`, which
/// the handle mapping reports as `ERROR_FILE_NOT_FOUND` (a call on a handle
/// meets no other missing name).
fn deleted_meanwhile(e: store_io_core::error::OsError) -> bool {
    e == sys::win32(ERROR_FILE_NOT_FOUND)
}

/// The access a directory handle has: enough to list it, to make files in it
/// and for `FlushFileBuffers`.
const DIR_ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_ADD_FILE | FILE_READ_ATTRIBUTES;

/// Opens the directory `path` names now, refusing reparse points.
fn open_dir_handle(path: &Path) -> RawResult<Handle> {
    plain_directory(sys::create_file(
        path,
        DIR_ACCESS,
        sys::SHARE_ALL,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    )?)
}

/// `h`, if it is open on a directory that is no reparse point.
fn plain_directory(h: Handle) -> RawResult<Handle> {
    let (attrs, _tag) = sys::attribute_tag(&h)?;
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(sys::win32(ERROR_CANT_ACCESS_FILE));
    }
    if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(sys::win32(ERROR_DIRECTORY));
    }
    Ok(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The file system `STORE_IO_TEST_FS` says the tests run on (`refs-2022`,
    /// `refs-2025`, `exfat`); nothing on NTFS, where every test runs.
    fn test_fs() -> String {
        std::env::var("STORE_IO_TEST_FS").unwrap_or_default()
    }

    /// Whether the file system named is one of `on`, which cannot do what comes
    /// next: says so, and why.
    #[allow(clippy::print_stderr)]
    fn skipped(on: &[&str], why: &str) -> bool {
        let fs = test_fs();
        let skip = on.contains(&fs.as_str());
        if skip {
            eprintln!("SKIPPED on {fs}: {why}");
        }
        skip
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
        sys::set_file_info(&h, FileDispositionInfo, [1u8]).unwrap();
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
        if skipped(
            &["refs-2022"],
            "a rename over a name being deleted is denied like any other",
        ) {
            return;
        }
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

    /// A directory is made, found and removed again in the parent that was
    /// opened, though its path leads to another by then. A missing parent is
    /// a missing path.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_a_directory_is_made_in_the_parent_that_was_opened() {
        if skipped(&["exfat"], "no junctions") {
            return;
        }
        let base = std::env::temp_dir().join(format!("sio-win-parent-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        let (one, two, link) = (base.join("one"), base.join("two"), base.join("link"));
        for d in [&one, &two] {
            std::fs::create_dir_all(d).unwrap();
        }
        let point = |at: &Path| {
            let out = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .args([&link, at])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        point(&one);
        let parent = open_parent(&link).unwrap();
        std::fs::remove_dir(&link).unwrap();
        point(&two);
        let name = OsStr::new("new");
        let (made, new) = open_or_make_in(&parent, name).unwrap();
        assert!(new && one.join(name).is_dir() && !two.join(name).exists());
        let (found, new) = open_or_make_in(&parent, name).unwrap();
        assert!(!new);
        assert_eq!(sys::file_id(&found).unwrap(), sys::file_id(&made).unwrap());
        // Another directory of the name, in the other parent, stays.
        std::fs::create_dir(two.join(name)).unwrap();
        let other = open_dir_handle(&two.join(name)).unwrap();
        assert!(remove_made(&parent, name, &other).is_err());
        assert!(one.join(name).is_dir());
        // The path leads to that other one now: what was made is not what a
        // later open gets.
        let elsewhere = opens_again(&link.join(name), Some(&made));
        assert_eq!(elsewhere, Err(sys::win32(ERROR_CANT_ACCESS_FILE)));
        assert_eq!(opens_again(&link.join(name), None), Ok(()));
        assert_eq!(opens_again(&one.join(name), Some(&made)), Ok(()));
        drop((found, other));
        remove_made(&parent, name, &made).unwrap();
        drop(made);
        assert!(!one.join(name).exists() && two.join(name).is_dir());
        // A file under the name, a parent that is not there, more than a name.
        std::fs::write(one.join("file"), b"").unwrap();
        let file = WinDir::open(&one.join("file"), true).err();
        assert_eq!(file, Some(sys::win32(ERROR_DIRECTORY)));
        let missing = WinDir::open(&base.join("none").join("d"), true).err();
        assert_eq!(missing, Some(sys::win32(ERROR_PATH_NOT_FOUND)));
        let below = WinDir::open(&one.join("file").join("d"), true).err();
        assert_eq!(below, Some(sys::win32(ERROR_PATH_NOT_FOUND)));
        assert_eq!(std::fs::metadata(one.join("file")).unwrap().len(), 0);
        // A junction under the name is refused, as an open without `create`
        // refuses it.
        let junction = WinDir::open(&link, true).err();
        assert_eq!(junction, Some(sys::win32(ERROR_CANT_ACCESS_FILE)));
        let above = open_parent(&base).unwrap();
        let junction = open_or_make_in(&above, OsStr::new("link")).err();
        assert_eq!(junction, Some(sys::win32(ERROR_CANT_ACCESS_FILE)));
        drop(above);
        for n in ["", "a\\b", "a:b"] {
            let refused = open_or_make_in(&parent, OsStr::new(n)).map(drop);
            assert_eq!(refused, Err(sys::win32(ERROR_INVALID_NAME)), "{n:?}");
        }
        drop(parent);
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Whatever Win32 says of a path's length: the directory is made and
    /// found again by the path, or refused and not there.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_a_directory_made_is_found_by_its_path() {
        let base = std::env::temp_dir().join(format!("sio-win-long-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let used = base.as_os_str().len() + 1;
        // A name has 255 characters at most.
        for total in [239, 240, 247, 248, 259, 260, 300.min(used + 255)] {
            let long = base.join("d".repeat(total - used));
            let made = WinDir::open(&long, true).map(drop);
            let there = std::fs::read_dir(&base).unwrap().count();
            match made {
                Ok(()) => {
                    assert_eq!(there, 1, "{total}");
                    drop(WinDir::open(&long, false).unwrap());
                    std::fs::remove_dir_all(&long).unwrap();
                }
                Err(e) => {
                    assert_eq!(there, 0, "{total}: {e:?}");
                    // Nor is one that is there already, made by other means.
                    let parent = open_parent(&base).unwrap();
                    let name = long.file_name().unwrap();
                    let (other, _made) = open_or_make_in(&parent, name).unwrap();
                    let existing = WinDir::open(&long, true).map(drop);
                    assert_eq!(existing, WinDir::open(&long, false).map(drop), "{total}");
                    assert!(existing.is_err(), "{total}");
                    assert_eq!(std::fs::read_dir(&base).unwrap().count(), 1);
                    remove_made(&parent, name, &other).unwrap();
                }
            }
            assert!(made.is_ok() || total >= 248, "{total}: {made:?}");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Makes the empty directory `at` a junction to `to`.
    #[allow(clippy::unwrap_used)]
    fn make_junction(at: &Path, to: &Path) {
        const MOUNT_POINT: u32 = 0xA000_0003;
        let h = sys::create_file(
            at,
            windows_sys::Win32::Foundation::GENERIC_WRITE,
            sys::SHARE_ALL,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS
                | FILE_FLAG_OPEN_REPARSE_POINT
                | windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED,
        )
        .unwrap();
        let target: Vec<u8> = format!("\\??\\{}", to.to_str().unwrap())
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let len = target.len() as u16;
        // The two names' offsets and lengths, then the names, each with its
        // terminator; the second (what a listing prints) is empty.
        let mut data = Vec::new();
        for n in [0, len, len + 2, 0] {
            data.extend_from_slice(&n.to_le_bytes());
        }
        data.extend_from_slice(&target);
        data.extend_from_slice(&[0; 4]);
        let mut record = MOUNT_POINT.to_le_bytes().to_vec();
        record.extend_from_slice(&(data.len() as u16).to_le_bytes());
        record.extend_from_slice(&[0; 2]);
        record.extend_from_slice(&data);
        let set = windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;
        let _none = sys::ioctl(&h, set, &record, &mut []).unwrap();
    }

    /// A directory that is itself made a junction while it is open and
    /// empty: nothing goes where the junction leads.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_an_open_directory_made_a_junction_is_not_followed() {
        if skipped(&["exfat"], "no junctions") {
            return;
        }
        let base = std::env::temp_dir().join(format!("sio-win-turned-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        let (one, two, three) = (base.join("one"), base.join("two"), base.join("three"));
        for d in [&one, &two, &three] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(two.join("theirs"), b"2").unwrap();
        let name = |s| FileName::new(s).unwrap();
        let dir = WinDir::open(&one, false).unwrap();
        let from = WinDir::open(&three, false).unwrap();
        let moved = from.create_file(&name("moved")).unwrap();
        make_junction(&one, &two);
        assert!(one.join("theirs").exists(), "the path leads there");

        let made = dir.create_file(&name("made")).map(drop);
        let found = dir.open_file(&name("theirs"), FileMode::ReadOnly).map(drop);
        let id = dir.child_id(&name("theirs")).map(drop);
        let below = open_or_make_in(dir.handle(), OsStr::new("below")).map(drop);
        let listed = dir.names_containing("theirs");
        let removed = dir.unlink(&name("theirs"));
        let renamed = dir.rename_into(&name("moved"), &moved);
        let all = format!(
            "made {made:?}, found {found:?}, id {id:?}, below {below:?}, \
             listed {listed:?}, removed {removed:?}, renamed {renamed:?}"
        );
        let there = || -> Vec<_> {
            std::fs::read_dir(&two)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect()
        };
        assert_eq!(there(), ["theirs"], "{all}");
        // What a caller is told: `Io` with one code, whatever the file
        // system said. Below the directory's own calls it is that system's:
        // the second on NTFS, the third on ReFS of Windows Server 2022.
        let looked = sys::win32(ERROR_REPARSE_POINT_ENCOUNTERED);
        for r in [&made, &found, &id, &removed] {
            assert_eq!(*r, Err(looked), "{all}");
        }
        assert_eq!(listed, Err(looked), "{all}");
        let refused = |r: &RawResult<()>| {
            [
                ERROR_REPARSE_POINT_ENCOUNTERED,
                ERROR_CANT_RESOLVE_FILENAME,
                ERROR_BAD_PATHNAME,
            ]
            .map(|code| Err(sys::win32(code)))
            .contains(r)
        };
        assert!(refused(&below), "{all}");
        // The same number where the directory is as it was: something else.
        let bad = sys::win32(ERROR_BAD_PATHNAME);
        assert_eq!(from.told_turned::<()>(Err(bad)), Err(bad));
        // Without the attribute that says so, by the check after the open.
        // What it made is not left there.
        let checked = |d: &WinDir, n, make| sys::opened_then_checked(d.handle(), n, make);
        let other = checked(&dir, "other", true);
        assert!(refused(&other), "{other:?}");
        assert_eq!(there(), ["theirs"]);
        assert_eq!(checked(&from, "moved", false), Ok(()));
        assert_eq!(renamed, Some(Err(looked)), "{all}");
        drop((dir, from, moved));
        std::fs::remove_dir(&one).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Windows is asked for real; a folder that is synced needs a machine
    /// set up for it (`tests/synced.rs` of the facade). On a volume where no
    /// program ever registered a folder Windows does not answer
    /// (`ERROR_INVALID_FUNCTION`, Server 2022 and 2025).
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_no_program_syncs_this_folder() {
        let dir = WinDir::open(&std::env::temp_dir(), false).unwrap();
        let said = sys::sync_root(dir.handle());
        if skipped(
            &["refs-2022", "refs-2025", "exfat"],
            "not known whether it says",
        ) {
            return;
        }
        let unasked = sys::win32(windows_sys::Win32::Foundation::ERROR_INVALID_FUNCTION);
        assert!(said == Ok(None) || said == Err(unasked), "{said:?}");
    }

    /// Files of a directory that is deleted while it is open are gone.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_files_of_a_deleted_directory_are_not_found() {
        let base = std::env::temp_dir().join(format!("sio-win-dir-gone-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let name = FileName::new("f").unwrap();
        let dir = WinDir::open(&base, false).unwrap();
        std::fs::remove_dir(&base).unwrap();
        let read = dir.open_file(&name, FileMode::ReadOnly).map(drop);
        let removed = dir.unlink(&name);
        let made = dir.create_file(&name).map(drop);
        let all = format!("read {read:?}, removed {removed:?}, made {made:?}");
        assert!(read.is_err_and(is_not_found), "{all}");
        assert!(removed.is_err_and(is_not_found), "{all}");
        assert!(made.is_err(), "{all}");
    }

    /// A name Win32 programs could not use is given to no file; one that is
    /// there already can be read, renamed and removed.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_no_file_gets_a_device_name() {
        let base = std::env::temp_dir().join(format!("sio-win-device-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let dir = WinDir::open(&base, false).unwrap();
        let plain = FileName::new("plain").unwrap();
        let file = dir.create_file(&plain).unwrap();
        let refused = Some(sys::win32(ERROR_INVALID_NAME));
        for n in ["NUL", "con", "nul.txt", "COM1", "lpt9.log", "x.", "x "] {
            let n = FileName::new(n).unwrap();
            assert_eq!(dir.create_file(&n).err(), refused, "{n:?}");
            assert_eq!(dir.rename_replace(&n, &file).err(), refused, "{n:?}");
            assert_eq!(dir.rename_noreplace(&n, &file).err(), refused, "{n:?}");
            assert_eq!(
                dir.rename_into(&n, &file),
                Some(Err(sys::win32(ERROR_INVALID_NAME)))
            );
        }
        let only_plain = || {
            let names = dir.names_containing("").unwrap();
            assert_eq!(names, std::slice::from_ref(&plain));
        };
        only_plain();
        drop(file);
        for n in ["NUL", "nul.txt"] {
            // By the path form that Win32 leaves as it is.
            let verbatim = format!("\\\\?\\{}\\{n}", base.display());
            std::fs::write(&verbatim, b"here").unwrap();
            let n = FileName::new(n).unwrap();
            let there = dir.open_file(&n, FileMode::ReadWrite).unwrap();
            assert_eq!(sys::file_size(there.handle()).unwrap(), 4);
            dir.rename_replace(&plain, &there).unwrap();
            drop(there);
            std::fs::write(&verbatim, b"here").unwrap();
            dir.unlink(&n).unwrap();
        }
        only_plain();
        drop(dir);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A reopen of a file held delete-pending goes through the handle, not
    /// the name, and succeeds (its failures take the open mapping all the
    /// same); a directory made at a name being deleted fails
    /// `ERROR_DELETE_PENDING`, never `ERROR_ACCESS_DENIED`.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_a_reopen_or_a_directory_at_a_delete_pending_name_is_told_apart() {
        if skipped(
            &["refs-2022", "refs-2025", "exfat"],
            "a file being deleted cannot be opened again through its handle",
        ) {
            return;
        }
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
        sys::set_file_info(&held, FileDispositionInfo, [1u8]).unwrap();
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
        sys::set_file_info(&held, FileDispositionInfo, [1u8]).unwrap();
        let pending = Some(sys::win32(ERROR_DELETE_PENDING));
        let gone = Some(sys::win32(ERROR_FILE_NOT_FOUND));
        assert_eq!(WinDir::open(&sub, false).err(), gone);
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
        if skipped(
            &["refs-2022", "exfat"],
            "a deleted name stays until its last handle closes",
        ) {
            return;
        }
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
        sys::set_file_info(&remover, FileDispositionInfoEx, flags).unwrap();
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
        if skipped(
            &["refs-2022", "refs-2025", "exfat"],
            "a second delete through another handle succeeds",
        ) {
            return;
        }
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
        let delete = |h: &Handle| match sys::set_file_info(h, FileDispositionInfoEx, flags) {
            Err(e) if sys::is_unsupported(e) => sys::set_file_info(h, FileDispositionInfo, [1u8]),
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
        dir.delete_through(&second).unwrap();
        // So is one whose file a rename replaced meanwhile; the name keeps
        // the file renamed over it.
        drop(dir.create_file(&n).unwrap());
        let held = open();
        let t = dir.create_file(&FileName::new("t").unwrap()).unwrap();
        dir.rename_replace(&n, &t).unwrap();
        let replaced = sys::file_id(t.handle()).unwrap();
        drop(t);
        dir.delete_through(&held).unwrap();
        drop(held);
        assert_eq!(dir.child_id(&n).unwrap().1, replaced.1);
        drop(dir);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A made directory is removed through a handle checked to be on it; a
    /// different directory at the path is never removed.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn test_a_made_directory_is_removed_only_through_its_own_handle() {
        if skipped(
            &["refs-2022", "exfat"],
            "a deleted name stays until its last handle closes",
        ) {
            return;
        }
        let base = std::env::temp_dir().join(format!("sio-win-remove-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let ha = open_dir_handle(&a).unwrap();
        let parent = open_parent(&base).unwrap();
        assert!(remove_made(&parent, OsStr::new("b"), &ha).is_err());
        assert!(b.is_dir());
        remove_made(&parent, OsStr::new("a"), &ha).unwrap();
        // POSIX semantics: the name is gone while the handle is still open,
        // so a retry can make the directory again at once.
        std::fs::create_dir(&a).unwrap();
        drop(ha);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
