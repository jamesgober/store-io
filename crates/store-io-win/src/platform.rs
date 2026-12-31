//! [`WinPlatform`]: the `Platform` implementation.

use std::path::Path;

use store_io_core::evidence::Evidence;
use store_io_platform::{
    DeviceIdentity, FileIdentity, FileMode, FileName, Platform, QueueConfig, RangeState, RawResult,
    ReleaseHow,
};

use crate::alloc;
use crate::dir::WinDir;
use crate::file::WinFile;
use crate::lock::WinLock;
use crate::probe;
use crate::queue::WinQueue;
use crate::sys;

/// The Windows backend. Stateless: every handle it opens carries its own
/// facts (flush mode, access), and every queue owns its own completion port.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
/// use store_io_platform::{FileName, Platform, RawResult};
/// use store_io_win::WinPlatform;
///
/// fn create_store(name: &FileName) -> RawResult<()> {
///     let p = WinPlatform::new();
///     let dir = p.open_dir(Path::new(r"C:\data\store"), true)?;
///     let file = p.create_file(&dir, name)?;
///     let _lock = p.lock_exclusive(&file)?;
///     p.allocate(&file, 1 << 20)?;
///     p.flush_all(&file)?;
///     p.sync_dir(&dir)
/// }
///
/// let name = FileName::new("container.sio").ok();
/// assert!(name.is_some());
/// # let _ = create_store;
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct WinPlatform {
    _private: (),
}

impl WinPlatform {
    /// Creates the backend.
    #[must_use]
    pub fn new() -> Self {
        Self { _private: () }
    }
}

impl Platform for WinPlatform {
    type File = WinFile;
    type Dir = WinDir;
    type Lock = WinLock;
    type Queue = WinQueue;

    fn open_dir(&self, path: &Path, create: bool) -> RawResult<WinDir> {
        WinDir::open(path, create)
    }

    fn create_file(&self, dir: &WinDir, name: &FileName) -> RawResult<WinFile> {
        dir.create_file(name)
    }

    fn open_file(&self, dir: &WinDir, name: &FileName, mode: FileMode) -> RawResult<WinFile> {
        dir.open_file(name, mode)
    }

    /// Renames by handle: `from` names the file for the caller's benefit;
    /// the open `file` is what Windows renames.
    fn rename_replace(
        &self,
        dir: &WinDir,
        _from: &FileName,
        to: &FileName,
        file: &WinFile,
    ) -> RawResult<()> {
        dir.rename_replace(to, file)
    }

    /// As [`Self::rename_replace`], refusing an existing `to`.
    fn rename_noreplace(
        &self,
        dir: &WinDir,
        _from: &FileName,
        to: &FileName,
        file: &WinFile,
    ) -> RawResult<()> {
        dir.rename_noreplace(to, file)
    }

    /// Renames by the open `file` (Windows renames by handle).
    fn rename_across(
        &self,
        _from_dir: &WinDir,
        _from: &FileName,
        to_dir: &WinDir,
        to: &FileName,
        file: &WinFile,
    ) -> Option<RawResult<()>> {
        to_dir.rename_into(to, file)
    }

    fn unlink(&self, dir: &WinDir, name: &FileName) -> RawResult<()> {
        dir.unlink(name)
    }

    fn refused_unchanged(&self, dir: &WinDir, raw: store_io_core::error::OsError) -> bool {
        if store_io_core::errno::is_unsupported(raw) {
            return crate::probe::on_a_local_drive(dir);
        }
        (store_io_core::errno::is_name_busy(raw) || store_io_core::errno::is_access_denied(raw))
            && crate::probe::checks_names_first(dir)
    }

    fn sync_dir(&self, dir: &WinDir) -> RawResult<()> {
        dir.sync()
    }

    fn free_space(&self, dir: &WinDir) -> RawResult<u64> {
        dir.free_space()
    }

    fn dir_is_empty(&self, dir: &WinDir) -> RawResult<bool> {
        dir.is_empty()
    }

    /// NTFS journals a rename over a file as two changes, whichever call
    /// makes it: seen on Windows Server (the NTFS crash replay), promised
    /// otherwise nowhere. Other file systems are taken to do the same.
    fn replaces_in_steps(&self) -> bool {
        true
    }

    fn names_containing(&self, dir: &WinDir, part: &str) -> RawResult<Vec<FileName>> {
        dir.names_containing(part)
    }

    fn lock_exclusive(&self, file: &WinFile) -> RawResult<WinLock> {
        WinLock::take(file, false)
    }

    fn lock_shared(&self, file: &WinFile) -> RawResult<WinLock> {
        WinLock::take(file, true)
    }

    fn monotonic_ms(&self) -> u64 {
        sys::tick_count_ms()
    }

    fn monotonic_ns(&self) -> u64 {
        sys::monotonic_ns()
    }

    fn set_thread_node(&self, node: u16) -> Option<RawResult<()>> {
        Some(sys::set_thread_node(node))
    }

    fn clock(&self) -> store_io_platform::Clock {
        std::sync::Arc::new(sys::monotonic_ns)
    }

    /// `GetTickCount64`, which counts the time the machine sleeps or
    /// hibernates.
    fn sleep_clock(&self) -> Option<store_io_platform::Clock> {
        Some(std::sync::Arc::new(|| {
            sys::tick_count_ms().saturating_mul(1_000_000)
        }))
    }

    fn health_readers(
        &self,
        _dir: &WinDir,
        file: &WinFile,
    ) -> RawResult<Vec<Box<dyn store_io_platform::HealthReader>>> {
        probe::health::readers(file)
    }

    fn io_path(&self) -> store_io_platform::IoPath {
        store_io_platform::IoPath::new(
            store_io_platform::IoInterface::Iocp,
            "the Windows backend's only interface",
        )
    }

    fn allocate(&self, file: &WinFile, len: u64) -> RawResult<()> {
        alloc::allocate(file, len)
    }

    fn allocate_range(&self, file: &WinFile, offset: u64, len: u64) -> RawResult<()> {
        alloc::allocate_range(file, offset, len)
    }

    fn set_len(&self, file: &WinFile, len: u64) -> RawResult<()> {
        if !file.is_writable() {
            return Err(sys::win32(
                windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED,
            ));
        }
        alloc::set_len(file, len)
    }

    fn size(&self, file: &WinFile) -> RawResult<u64> {
        alloc::size(file)
    }

    fn release_range(
        &self,
        file: &WinFile,
        offset: u64,
        len: u64,
        how: ReleaseHow,
    ) -> RawResult<()> {
        alloc::release_range(file, offset, len, how)
    }

    fn range_state(&self, file: &WinFile, offset: u64, len: u64) -> RawResult<RangeState> {
        alloc::range_state(file, offset, len)
    }

    fn flush_all(&self, file: &WinFile) -> RawResult<()> {
        // Through the synchronous handle (see `crate::file`).
        match file.flush_handle() {
            Some(h) => sys::flush_file_buffers(h),
            None => Err(sys::win32(
                windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED,
            )),
        }
    }

    fn probe(&self, dir: &WinDir, file: &WinFile) -> RawResult<Evidence> {
        let mut ev = probe::probe(dir, file)?;
        ev.fs.device = self.file_identity(file).ok().map(|i| i.volume);
        Ok(ev)
    }

    fn device_identity(&self, dir: &WinDir, file: &WinFile) -> DeviceIdentity {
        probe::device_identity(dir, file)
    }

    fn file_identity(&self, file: &WinFile) -> RawResult<FileIdentity> {
        let (volume, id) = sys::file_id(file.handle())?;
        Ok(FileIdentity {
            volume,
            file: u128::from_le_bytes(id),
        })
    }

    fn path_identity(&self, dir: &WinDir, name: &FileName) -> RawResult<FileIdentity> {
        let (volume, id) = dir.child_id(name)?;
        Ok(FileIdentity {
            volume,
            file: u128::from_le_bytes(id),
        })
    }

    fn queue(&self, cfg: QueueConfig) -> RawResult<WinQueue> {
        WinQueue::new(cfg)
    }
}
