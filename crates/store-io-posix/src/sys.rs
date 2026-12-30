//! Thin wrappers over the Linux system calls the backend uses (the POSIX
//! ones both backends share are in `posix.rs`, re-exported here).
//!
//! Every `unsafe` block outside the io_uring binding lives here or in
//! `posix.rs`, each preceded by a `SAFETY` comment citing the contract of the
//! call it makes. Wrappers return the raw `errno` as an
//! [`OsError`](store_io_core::error::OsError) and never interpret it; the
//! engine classifies.
//!
//! Structures the kernel ABI defines but `libc` does not expose (`statx` with
//! its direct-I/O and atomic-write fields, FIEMAP, `cachestat`, the NVMe
//! admin passthrough command) are declared here as `#[repr(C)]` with their
//! sizes asserted at compile time, so the layout is independent of the C
//! library in use.

use core::ffi::{CStr, c_int, c_long, c_short, c_void};
use core::mem::{MaybeUninit, size_of};
use std::os::fd::{OwnedFd, RawFd};

use store_io_platform::RawResult;

pub(crate) use crate::posix::{
    SignalsBlocked, dup_cloexec, errno, flock, fstat, fsync, ftruncate, last_errno, lstat, mkdir,
    openat, renameat, renameat_across, rmdir, unblock_fault_signals, unlinkat,
};
use crate::posix::{check, owned};

/// `syncfs(2)`: commits the whole file system holding `fd`. Writeback
/// errors are reported from Linux 5.8, the file system's own commit error
/// only from 5.17; before, it may return 0 after a failure.
pub(crate) fn syncfs(fd: RawFd) -> RawResult<()> {
    // SAFETY: syncfs(2) takes only a descriptor.
    check(unsafe { libc::syncfs(fd) })
}

// ----- opening --------------------------------------------------------------

/// Resolve flags for confined opens: stay beneath the directory and follow
/// no symlink in any component (which also forbids magic links).
pub(crate) const RESOLVE_CONFINED: u64 = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS;

/// `struct open_how` (openat2(2)), 24 bytes.
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

const _: () = assert!(size_of::<OpenHow>() == 24, "struct open_how is 24 bytes");

/// Opens `name` relative to `dirfd` with `openat2(2)`.
///
/// `ENOSYS` on kernels before 5.6; `EAGAIN` when a rename raced the
/// `RESOLVE_BENEATH` check (the caller retries and counts).
pub(crate) fn openat2(
    dirfd: RawFd,
    name: &CStr,
    flags: c_int,
    mode: u32,
    resolve: u64,
) -> RawResult<OwnedFd> {
    let how = OpenHow {
        flags: u64::from(flags as u32),
        mode: u64::from(mode),
        resolve,
    };
    // SAFETY: openat2(2): `name` is NUL-terminated and outlives the call;
    // `how` is a fully initialised `struct open_how` and its size is passed,
    // so the kernel reads exactly that many bytes. Returns a descriptor or -1.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dirfd,
            name.as_ptr(),
            &raw const how,
            size_of::<OpenHow>(),
        )
    };
    owned(fd)
}

/// Whether this kernel implements `openat2(2)`: a no-op open of the current
/// directory with `RESOLVE_BENEATH` succeeds on 5.6 and later and fails with
/// `ENOSYS` before.
pub(crate) fn openat2_supported() -> bool {
    openat2(
        libc::AT_FDCWD,
        c".",
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        0,
        libc::RESOLVE_BENEATH,
    )
    .is_ok()
}

// ----- metadata -------------------------------------------------------------

/// `fstatfs(2)`.
pub(crate) fn fstatfs(fd: RawFd) -> RawResult<libc::statfs> {
    let mut sf = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: fstatfs(2) writes a complete `struct statfs` on success and
    // nothing on failure; assumed initialised only after a 0 return.
    let r = unsafe { libc::fstatfs(fd, sf.as_mut_ptr()) };
    check(r)?;
    // SAFETY: fstatfs returned 0.
    Ok(unsafe { sf.assume_init() })
}

/// `struct statx_timestamp` (statx(2)).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StatxTimestamp {
    pub tv_sec: i64,
    pub tv_nsec: u32,
    reserved: i32,
}

/// `struct statx` (statx(2)) as of kernel 6.16: 256 bytes, including the
/// direct-I/O alignment fields (6.1) and the atomic-write fields (6.11).
/// Kernels that predate a field leave it zero and clear its mask bit.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Statx {
    pub stx_mask: u32,
    pub stx_blksize: u32,
    pub stx_attributes: u64,
    pub stx_nlink: u32,
    pub stx_uid: u32,
    pub stx_gid: u32,
    pub stx_mode: u16,
    pad1: u16,
    pub stx_ino: u64,
    pub stx_size: u64,
    pub stx_blocks: u64,
    pub stx_attributes_mask: u64,
    pub stx_atime: StatxTimestamp,
    pub stx_btime: StatxTimestamp,
    pub stx_ctime: StatxTimestamp,
    pub stx_mtime: StatxTimestamp,
    pub stx_rdev_major: u32,
    pub stx_rdev_minor: u32,
    pub stx_dev_major: u32,
    pub stx_dev_minor: u32,
    pub stx_mnt_id: u64,
    pub stx_dio_mem_align: u32,
    pub stx_dio_offset_align: u32,
    pub stx_subvol: u64,
    pub stx_atomic_write_unit_min: u32,
    pub stx_atomic_write_unit_max: u32,
    pub stx_atomic_write_segments_max: u32,
    pub stx_dio_read_offset_align: u32,
    pub stx_atomic_write_unit_max_opt: u32,
    pad2: u32,
    pad3: [u64; 8],
}

const _: () = assert!(size_of::<Statx>() == 256, "struct statx is 256 bytes");

/// Everything the probe asks `statx` for.
pub(crate) const STATX_PROBE_MASK: u32 =
    libc::STATX_BASIC_STATS | libc::STATX_MNT_ID | libc::STATX_DIOALIGN | libc::STATX_WRITE_ATOMIC;

/// `statx(2)` on an open descriptor (`AT_EMPTY_PATH`). Mask bits the kernel
/// does not know are ignored; `stx_mask` reports what was filled.
pub(crate) fn statx(fd: RawFd, mask: u32) -> RawResult<Statx> {
    let mut sx = Statx::default();
    // SAFETY: statx(2) with AT_EMPTY_PATH and an empty path acts on `fd`; the
    // buffer is a 256-byte `struct statx` (asserted above) that the kernel
    // fills on success; the path string is NUL-terminated.
    let r = unsafe {
        libc::syscall(
            libc::SYS_statx,
            fd,
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            mask,
            &raw mut sx,
        )
    };
    if r != 0 {
        return Err(last_errno());
    }
    Ok(sx)
}

/// `FS_IOC_GETFLAGS` (ioctl_iflags(2)): the inode attribute flags, or
/// `ENOTTY` on filesystems without them.
pub(crate) fn inode_flags(fd: RawFd) -> RawResult<u64> {
    let mut flags: c_long = 0;
    // SAFETY: FS_IOC_GETFLAGS writes the flags (an `int`, within the `long`
    // the glibc ABI declares) through the pointer, which is valid for the call.
    let r = unsafe { libc::ioctl(fd, libc::FS_IOC_GETFLAGS, &raw mut flags) };
    check(r)?;
    Ok(u64::from(flags as u32))
}

/// `fdatasync(2)`: data, the metadata needed to read it, and a device flush.
#[inline]
pub(crate) fn fdatasync(fd: RawFd) -> RawResult<()> {
    // SAFETY: fdatasync(2) takes only a descriptor.
    check(unsafe { libc::fdatasync(fd) })
}

/// `renameat2(2)` with `RENAME_NOREPLACE` within one directory: `EEXIST`
/// if `to` exists. Where the file system or kernel lacks the flag
/// (`EINVAL`, `ENOSYS`), `linkat(2)` (which never replaces either), the
/// directory flushed, then `unlinkat(2)` of `from`: a crash between them
/// leaves both names on the one file, never neither (a file system with
/// neither the flag nor hard links fails the rename).
pub(crate) fn renameat_noreplace(dirfd: RawFd, from: &CStr, to: &CStr) -> RawResult<()> {
    // SAFETY: renameat2(2) through syscall(2) (glibc before 2.28 has no
    // wrapper): both names are NUL-terminated and outlive the call; the
    // flags are a plain integer.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            dirfd,
            from.as_ptr(),
            dirfd,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if r == 0 {
        return Ok(());
    }
    let e = last_errno();
    if e.code != libc::EINVAL && e.code != libc::ENOSYS {
        return Err(e);
    }
    rename_by_link(dirfd, from, to)
}

/// [`renameat_noreplace`]'s fallback: `linkat(2)` (`EEXIST` if `to`
/// exists), the directory flushed, `unlinkat(2)` of `from`.
fn rename_by_link(dirfd: RawFd, from: &CStr, to: &CStr) -> RawResult<()> {
    // SAFETY: linkat(2): both names are NUL-terminated and outlive the
    // call; no flags (a symlink is linked, not followed).
    check(unsafe { libc::linkat(dirfd, from.as_ptr(), dirfd, to.as_ptr(), 0) })?;
    // The link made durable before the unlink, which nothing else
    // guarantees: a crash leaves both names, never neither.
    fsync(dirfd)?;
    unlinkat(dirfd, from)
}

/// `fallocate(2)` with the given mode.
pub(crate) fn fallocate(
    fd: RawFd,
    mode: c_int,
    offset: libc::off_t,
    len: libc::off_t,
) -> RawResult<()> {
    // SAFETY: fallocate(2) takes a descriptor, a mode and two offsets; it
    // touches no user memory.
    check(unsafe { libc::fallocate(fd, mode, offset, len) })
}

/// `ioctl(FICLONERANGE)` on `dest`: `len` bytes of `src` at `src_offset`
/// shared into `dest` at `dest_offset`. `len` is never 0 here (0 asks for
/// everything to the source's end).
pub(crate) fn clone_range(
    src: RawFd,
    src_offset: u64,
    dest: RawFd,
    dest_offset: u64,
    len: u64,
) -> RawResult<()> {
    debug_assert!(len > 0);
    let arg = libc::file_clone_range {
        src_fd: i64::from(src),
        src_offset,
        src_length: len,
        dest_offset,
    };
    // SAFETY: FICLONERANGE (ioctl_ficlonerange(2)) reads one `struct
    // file_clone_range` through the pointer and writes nothing back; `arg`
    // lives across the call.
    check(unsafe { libc::ioctl(dest, libc::FICLONERANGE, &raw const arg) })
}

/// `uname(2)` release string (for example `6.6.87.2-microsoft-standard-WSL2`).
pub(crate) fn kernel_release() -> Option<String> {
    let mut u = MaybeUninit::<libc::utsname>::zeroed();
    // SAFETY: uname(2) fills the structure with NUL-terminated strings on
    // success; assumed initialised only after a 0 return.
    let r = unsafe { libc::uname(u.as_mut_ptr()) };
    if r != 0 {
        return None;
    }
    // SAFETY: uname returned 0.
    let u = unsafe { u.assume_init() };
    let bytes: Vec<u8> = u
        .release
        .iter()
        .take_while(|&&c| c != 0)
        // `c_char` is signed on x86-64 and unsigned on arm64.
        .flat_map(|c| c.to_ne_bytes())
        .collect();
    String::from_utf8(bytes).ok()
}

// ----- locks ----------------------------------------------------------------

/// `fcntl(F_OFD_SETLK)` over the whole file: `F_WRLCK` takes, `F_UNLCK`
/// releases. Non-blocking: another holder gives `EAGAIN` (or `EACCES`).
/// `EINVAL` means the kernel predates OFD locks (3.15).
pub(crate) fn ofd_setlk(fd: RawFd, lock_type: c_int) -> RawResult<()> {
    // SAFETY: `struct flock` is plain data for which all-zero is a valid
    // value; the fields that matter are set below. (The field list differs
    // between architectures, so a literal would not be portable.)
    let mut fl: libc::flock = unsafe { core::mem::zeroed() };
    fl.l_type = lock_type as c_short;
    fl.l_whence = libc::SEEK_SET as c_short;
    fl.l_start = 0;
    fl.l_len = 0;
    fl.l_pid = 0;
    // SAFETY: fcntl(2) F_OFD_SETLK reads one `struct flock` through the
    // pointer, which is valid for the call; `l_pid` is 0 as the OFD contract
    // requires.
    check(unsafe { libc::fcntl(fd, libc::F_OFD_SETLK, &raw const fl) })
}

/// Restricts the calling thread to `cpus` (`sched_setaffinity(2)` on
/// thread 0, the caller), in a mask as large as the highest CPU needs (the
/// kernel's `cpu_set_t` of 1024 CPUs may be too small). The kernel refuses
/// (`EINVAL`) a set naming no CPU this thread may run on.
pub(crate) fn set_affinity(cpus: &[usize]) -> RawResult<()> {
    const BITS: usize = libc::c_ulong::BITS as usize;
    let words = cpus.iter().max().map_or(1, |&m| m / BITS + 1);
    let mut mask: Vec<libc::c_ulong> = vec![0; words];
    for &cpu in cpus {
        if let Some(w) = mask.get_mut(cpu / BITS) {
            *w |= 1 << (cpu % BITS);
        }
    }
    // SAFETY: sched_setaffinity(2) reads `words * size_of::<c_ulong>()`
    // bytes through the pointer, all inside `mask`, which outlives the
    // call; a `cpu_set_t` is an array of `c_ulong` bits, so the cast keeps
    // the layout and the alignment. Thread 0 is the caller.
    check(unsafe {
        libc::sched_setaffinity(
            0,
            words * size_of::<libc::c_ulong>(),
            mask.as_ptr().cast::<libc::cpu_set_t>(),
        )
    })
}

/// `clock_gettime(CLOCK_MONOTONIC)` in nanoseconds: a vDSO read where the
/// clock source has one (TSC, arch timer), a system call otherwise. 0 if the
/// call fails (it cannot for a valid clock id and pointer).
pub(crate) fn monotonic_ns() -> u64 {
    clock_ns(libc::CLOCK_MONOTONIC)
}

/// `clock_gettime(CLOCK_BOOTTIME)` in nanoseconds: [`monotonic_ns`] and the
/// time the machine was suspended (Linux 2.6.39).
pub(crate) fn boot_ns() -> u64 {
    clock_ns(libc::CLOCK_BOOTTIME)
}

/// `clock_gettime(id)` in nanoseconds, 0 if the call fails.
fn clock_ns(id: libc::clockid_t) -> u64 {
    let mut ts = MaybeUninit::<libc::timespec>::zeroed();
    // SAFETY: clock_gettime(2) writes one `struct timespec` through the
    // pointer, which is valid and exclusively borrowed for the call.
    let rc = unsafe { libc::clock_gettime(id, ts.as_mut_ptr()) };
    if rc != 0 {
        return 0;
    }
    // SAFETY: zero-initialised, and filled by the successful call above.
    let ts = unsafe { ts.assume_init() };
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

/// `clock_gettime(CLOCK_MONOTONIC_COARSE)` in milliseconds (see
/// [`monotonic_coarse_ns`]).
pub(crate) fn monotonic_coarse_ms() -> u64 {
    monotonic_coarse_ns() / 1_000_000
}

/// `clock_gettime(CLOCK_MONOTONIC_COARSE)` in nanoseconds: a vDSO read of
/// the kernel's tick, no system call; `CLOCK_MONOTONIC`'s value at the
/// timekeeper's last update, so never ahead of [`monotonic_ns`], normally
/// behind it by at most a tick. 0 if the call fails (it cannot for a valid clock id and pointer).
pub(crate) fn monotonic_coarse_ns() -> u64 {
    // Zeroed rather than a struct literal: some 32-bit targets add private
    // padding fields to `timespec`.
    let mut ts = MaybeUninit::<libc::timespec>::zeroed();
    // SAFETY: clock_gettime(2) writes one `struct timespec` through the
    // pointer, which is valid and exclusively borrowed for the call.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_COARSE, ts.as_mut_ptr()) };
    if rc != 0 {
        return 0;
    }
    // SAFETY: zero-initialised, and filled by the successful call above.
    let ts = unsafe { ts.assume_init() };
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

// ----- data -----------------------------------------------------------------

/// What the queue's executor needs to know of a file: whether it is a raw
/// block device.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FileTraits {
    pub(crate) bdev: bool,
}

/// A data write of one buffer at `offset` (the queue's executor): durable
/// at completion when `dsync` (`pwritev2(RWF_DSYNC)`), except on a raw
/// block device, where the synchronous `RWF_DSYNC` path issues both a FUA
/// write and a cache flush: there a plain write is followed by one
/// `fdatasync`. Returns the bytes written, which may be fewer than `len`.
#[inline]
pub(crate) fn write_data(
    fd: RawFd,
    ptr: *const u8,
    len: usize,
    offset: libc::off_t,
    dsync: bool,
    traits: FileTraits,
) -> RawResult<usize> {
    let bdev = traits.bdev;
    let flags: c_int = if dsync && !bdev { libc::RWF_DSYNC } else { 0 };
    let mut result = pwrite_flags(fd, ptr, len, offset, flags);
    if dsync && bdev && result == Ok(len) {
        result = fdatasync(fd).map(|()| len);
    }
    result
}

/// A data read of one buffer at `offset` (`pread`). Returns the bytes
/// read, which may be fewer than `len`.
#[inline]
pub(crate) fn read_data(
    fd: RawFd,
    ptr: *mut u8,
    len: usize,
    offset: libc::off_t,
) -> RawResult<usize> {
    pread(fd, ptr, len, offset)
}

/// A data flush (`fdatasync`): the data, the metadata needed to read it,
/// and a device cache flush.
#[inline]
pub(crate) fn flush_data(fd: RawFd, _traits: FileTraits) -> RawResult<()> {
    fdatasync(fd)
}

/// `pwritev2(2)` of one buffer at `offset` with the given `RWF_*` flags,
/// or `pwrite(2)` when there are none. Returns the bytes written, which may
/// be fewer than `len`.
#[inline]
pub(crate) fn pwrite_flags(
    fd: RawFd,
    ptr: *const u8,
    len: usize,
    offset: libc::off_t,
    flags: c_int,
) -> RawResult<usize> {
    // With no flags, the same write through pwrite(2), the kernel's
    // single-buffer path: pwritev2 first imports and walks an iovec, 120 to
    // 180 ns more a 4 KiB O_DIRECT write on CI's EPYC runners, 55 ns on its
    // Xeon 6975P-C (D-186).
    let n = if flags == 0 {
        // SAFETY: pwrite(2): `ptr` points at `len` readable bytes that the
        // caller's `IoBuf` owns for the whole call (platform contract 1);
        // the kernel reads, never writes, the buffer.
        unsafe { libc::pwrite(fd, ptr.cast::<c_void>(), len, offset) }
    } else {
        let iov = libc::iovec {
            iov_base: ptr.cast_mut().cast::<c_void>(),
            iov_len: len,
        };
        // SAFETY: pwritev2(2): `iov` describes `len` readable bytes that the
        // caller's `IoBuf` owns for the whole call (platform contract 1);
        // the kernel reads, never writes, the buffer; one iovec is passed.
        unsafe { libc::pwritev2(fd, &raw const iov, 1, offset, flags) }
    };
    usize::try_from(n).map_err(|_| last_errno())
}

/// `pread(2)` of one buffer at `offset` (no read takes `RWF_*` flags; as
/// `pwrite_flags` without them, D-186). Returns the bytes read, which may be
/// fewer than `len`.
#[inline]
pub(crate) fn pread(fd: RawFd, ptr: *mut u8, len: usize, offset: libc::off_t) -> RawResult<usize> {
    // SAFETY: pread(2): `ptr` points at `len` writable bytes that the
    // caller's `IoBuf` owns exclusively for the whole call (platform contract
    // 1).
    let n = unsafe { libc::pread(fd, ptr.cast::<c_void>(), len, offset) };
    usize::try_from(n).map_err(|_| last_errno())
}

// ----- btrfs ----------------------------------------------------------------

/// `BTRFS_IOC_FS_INFO`: `_IOR(0x94, 31, struct btrfs_ioctl_fs_info_args)`,
/// the argument 1024 bytes (asm-generic encoding: on architectures whose
/// read bit differs the call fails `ENOTTY`, and the caller reads nothing).
const BTRFS_IOC_FS_INFO: libc::Ioctl = 0x8400_941Fu32 as libc::Ioctl;

/// The fsid of the btrfs file system `fd` is on (any subvolume answers for
/// it): `struct btrfs_ioctl_fs_info_args`'s `fsid`, after `max_id` and
/// `num_devices`.
///
/// # Errors
///
/// The errno (`ENOTTY` on a file of another kind).
pub(crate) fn btrfs_fsid(fd: RawFd) -> RawResult<[u8; 16]> {
    let mut args = [0u8; 1024];
    // SAFETY: BTRFS_IOC_FS_INFO writes one `struct btrfs_ioctl_fs_info_args`
    // (1024 bytes) through the pointer, valid and exclusively borrowed for
    // the call; the buffer is zeroed, so its `flags` asks for the base fields
    // only.
    let rc = unsafe { libc::ioctl(fd, BTRFS_IOC_FS_INFO, args.as_mut_ptr()) };
    if rc != 0 {
        return Err(last_errno());
    }
    let mut fsid = [0u8; 16];
    fsid.copy_from_slice(&args[16..32]);
    Ok(fsid)
}

// ----- FIEMAP ---------------------------------------------------------------

/// `FS_IOC_FIEMAP`: `_IOWR('f', 11, struct fiemap)`, a 32-byte header.
const FS_IOC_FIEMAP: libc::Ioctl = 0xC020_660Bu32 as libc::Ioctl;

/// Write back dirty pages before mapping (`FIEMAP_FLAG_SYNC`).
pub(crate) const FIEMAP_FLAG_SYNC: u32 = 0x1;
/// The last extent of the file.
pub(crate) const FIEMAP_EXTENT_LAST: u32 = 0x1;
/// Data location unknown.
pub(crate) const FIEMAP_EXTENT_UNKNOWN: u32 = 0x2;
/// Delayed allocation: not yet on media.
pub(crate) const FIEMAP_EXTENT_DELALLOC: u32 = 0x4;
/// Allocated but unwritten (reads as zero).
pub(crate) const FIEMAP_EXTENT_UNWRITTEN: u32 = 0x800;
/// Shared with another file (reflink).
pub(crate) const FIEMAP_EXTENT_SHARED: u32 = 0x2000;
/// Extents fetched per ioctl; the buffer is fixed so a range of any size is
/// walked without allocation.
pub(crate) const FIEMAP_BATCH: usize = 32;

/// `struct fiemap_extent` (56 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct FiemapExtent {
    pub fe_logical: u64,
    pub fe_physical: u64,
    pub fe_length: u64,
    reserved64: [u64; 2],
    pub fe_flags: u32,
    reserved: [u32; 3],
}

const ZERO_EXTENT: FiemapExtent = FiemapExtent {
    fe_logical: 0,
    fe_physical: 0,
    fe_length: 0,
    reserved64: [0; 2],
    fe_flags: 0,
    reserved: [0; 3],
};

/// `struct fiemap` followed by [`FIEMAP_BATCH`] extents.
#[repr(C)]
pub(crate) struct FiemapBuf {
    pub fm_start: u64,
    pub fm_length: u64,
    pub fm_flags: u32,
    pub fm_mapped_extents: u32,
    pub fm_extent_count: u32,
    reserved: u32,
    pub extents: [FiemapExtent; FIEMAP_BATCH],
}

const _: () = assert!(size_of::<FiemapExtent>() == 56, "fiemap_extent is 56 bytes");
const _: () = assert!(
    size_of::<FiemapBuf>() == 32 + 56 * FIEMAP_BATCH,
    "fiemap header is 32 bytes"
);

impl FiemapBuf {
    /// A request for the extents of `[start, start + len)`.
    pub(crate) fn new(start: u64, len: u64) -> Self {
        Self {
            fm_start: start,
            fm_length: len,
            fm_flags: FIEMAP_FLAG_SYNC,
            fm_mapped_extents: 0,
            fm_extent_count: FIEMAP_BATCH as u32,
            reserved: 0,
            extents: [ZERO_EXTENT; FIEMAP_BATCH],
        }
    }

    /// The extents the kernel filled (never more than the buffer holds,
    /// whatever `fm_mapped_extents` claims).
    pub(crate) fn mapped(&self) -> &[FiemapExtent] {
        let n = (self.fm_mapped_extents as usize).min(FIEMAP_BATCH);
        &self.extents[..n]
    }
}

/// `FS_IOC_FIEMAP` into a fixed buffer. `ENOTTY` or `EOPNOTSUPP` where the
/// filesystem has no extent map.
pub(crate) fn fiemap(fd: RawFd, map: &mut FiemapBuf) -> RawResult<()> {
    // SAFETY: FS_IOC_FIEMAP (Documentation/filesystems/fiemap.rst): the kernel
    // reads the header and writes at most `fm_extent_count` extents directly
    // after it; `FiemapBuf` is `repr(C)` with exactly FIEMAP_BATCH extents
    // following the 32-byte header and `fm_extent_count` never exceeds that.
    check(unsafe { libc::ioctl(fd, FS_IOC_FIEMAP, &raw mut *map) })
}

// ----- cachestat ------------------------------------------------------------

/// `struct cachestat_range` (cachestat(2)).
#[repr(C)]
struct CachestatRange {
    off: u64,
    len: u64,
}

/// `struct cachestat` (cachestat(2), kernel 6.5).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Cachestat {
    pub nr_cache: u64,
    pub nr_dirty: u64,
    pub nr_writeback: u64,
    pub nr_evicted: u64,
    pub nr_recently_evicted: u64,
}

/// `cachestat(2)` over `[off, off + len)`. `ENOSYS` on kernels before 6.5 and
/// on architectures where the syscall number is not known to this crate.
pub(crate) fn cachestat(fd: RawFd, off: u64, len: u64) -> RawResult<Cachestat> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        /// The unified syscall table number of `cachestat`.
        const SYS_CACHESTAT: c_long = 451;
        let range = CachestatRange { off, len };
        let mut cs = Cachestat::default();
        // SAFETY: cachestat(2): the kernel reads the 16-byte range and writes
        // the 40-byte `struct cachestat`; both are valid for the call; flags
        // must be 0.
        let r = unsafe { libc::syscall(SYS_CACHESTAT, fd, &raw const range, &raw mut cs, 0u32) };
        if r != 0 {
            return Err(last_errno());
        }
        Ok(cs)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _unused = (fd, off, len, CachestatRange { off: 0, len: 0 });
        Err(errno(libc::ENOSYS))
    }
}

// ----- NVMe admin passthrough -----------------------------------------------

/// `NVME_IOCTL_ADMIN_CMD`: `_IOWR('N', 0x41, struct nvme_admin_cmd)` (72 bytes).
const NVME_IOCTL_ADMIN_CMD: libc::Ioctl = 0xC048_4E41u32 as libc::Ioctl;

/// `struct nvme_admin_cmd` (`include/uapi/linux/nvme_ioctl.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NvmeAdminCmd {
    pub opcode: u8,
    pub flags: u8,
    pub rsvd1: u16,
    pub nsid: u32,
    pub cdw2: u32,
    pub cdw3: u32,
    pub metadata: u64,
    pub addr: u64,
    pub metadata_len: u32,
    pub data_len: u32,
    pub cdw10: u32,
    pub cdw11: u32,
    pub cdw12: u32,
    pub cdw13: u32,
    pub cdw14: u32,
    pub cdw15: u32,
    pub timeout_ms: u32,
    pub result: u32,
}

const _: () = assert!(
    size_of::<NvmeAdminCmd>() == 72,
    "nvme_admin_cmd is 72 bytes"
);

/// Issues one admin command whose data (if any) lands in `data`.
///
/// `EACCES` / `EPERM` when the command is not in the unprivileged allowlist
/// (Identify CNS 0/1/5/6/8 are; Get Log Page and Get Features are not). A
/// command the controller rejected (a positive NVMe status) is reported as
/// `EIO`.
pub(crate) fn nvme_admin(fd: RawFd, cmd: &mut NvmeAdminCmd, data: &mut [u8]) -> RawResult<()> {
    let len = u32::try_from(data.len()).map_err(|_| errno(libc::EINVAL))?;
    cmd.addr = if data.is_empty() {
        0
    } else {
        data.as_mut_ptr() as usize as u64
    };
    cmd.data_len = len;
    // SAFETY: NVME_IOCTL_ADMIN_CMD (drivers/nvme/host/ioctl.c): the kernel
    // reads the 72-byte command, transfers at most `data_len` bytes into the
    // user buffer at `addr`, which `data` keeps valid and exclusively borrowed
    // for the whole call, and writes `result` back into `cmd`.
    let r = unsafe { libc::ioctl(fd, NVME_IOCTL_ADMIN_CMD, &raw mut *cmd) };
    match r.cmp(&0) {
        core::cmp::Ordering::Less => Err(last_errno()),
        // A positive return is the NVMe status of a failed command.
        core::cmp::Ordering::Greater => Err(errno(libc::EIO)),
        core::cmp::Ordering::Equal => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn test_the_link_fallback_never_replaces() {
        use std::os::fd::AsRawFd;
        let d = std::env::temp_dir().join(format!(".store-io-link-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a"), b"a").unwrap();
        std::fs::write(d.join("b"), b"b").unwrap();
        let path = std::ffi::CString::new(d.to_str().unwrap()).unwrap();
        // SAFETY: open(2) of a NUL-terminated path; the descriptor is
        // owned below.
        let fd = owned(c_long::from(unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        }))
        .unwrap();
        let fd = fd.as_raw_fd();
        assert_eq!(
            rename_by_link(fd, c"a", c"b").map_err(|e| e.code),
            Err(libc::EEXIST)
        );
        assert_eq!(std::fs::read(d.join("b")).unwrap(), b"b");
        assert_eq!(rename_by_link(fd, c"a", c"c"), Ok(()));
        assert_eq!(std::fs::read(d.join("c")).unwrap(), b"a");
        assert!(!d.join("a").exists());
        // The real call agrees on both.
        assert_eq!(
            renameat_noreplace(fd, c"c", c"b").map_err(|e| e.code),
            Err(libc::EEXIST)
        );
        assert_eq!(renameat_noreplace(fd, c"c", c"a"), Ok(()));
        let _cleanup = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn test_fiemap_buf_clamps_mapped_count() {
        let mut b = FiemapBuf::new(0, 10);
        b.fm_mapped_extents = u32::MAX;
        assert_eq!(b.mapped().len(), FIEMAP_BATCH);
        b.fm_mapped_extents = 3;
        assert_eq!(b.mapped().len(), 3);
    }

    #[test]
    fn test_ioctl_numbers_match_the_uapi_encoding() {
        // _IOWR(type, nr, size) = (3 << 30) | (size << 16) | (type << 8) | nr
        let fiemap = (3u32 << 30) | (32 << 16) | (u32::from(b'f') << 8) | 11;
        assert_eq!(FS_IOC_FIEMAP, fiemap as libc::Ioctl);
        let nvme = (3u32 << 30) | (72 << 16) | (u32::from(b'N') << 8) | 0x41;
        assert_eq!(NVME_IOCTL_ADMIN_CMD, nvme as libc::Ioctl);
        // _IOR(type, nr, size) = (2 << 30) | (size << 16) | (type << 8) | nr
        let btrfs = (2u32 << 30) | (1024 << 16) | (0x94 << 8) | 31;
        assert_eq!(BTRFS_IOC_FS_INFO, btrfs as libc::Ioctl);
    }

    #[test]
    fn test_btrfs_fsid_of_a_file_elsewhere_is_an_error() {
        let Ok(f) = std::fs::File::open("/proc/self/stat") else {
            panic!("/proc/self/stat");
        };
        assert!(btrfs_fsid(std::os::fd::AsRawFd::as_raw_fd(&f)).is_err());
    }

    #[test]
    fn test_errno_wrappers_report_ebadf_on_a_closed_descriptor() {
        assert_eq!(fsync(-1).map_err(|e| e.code), Err(libc::EBADF));
        assert_eq!(fdatasync(-1).map_err(|e| e.code), Err(libc::EBADF));
        assert_eq!(fstat(-1).map(|_| ()).map_err(|e| e.code), Err(libc::EBADF));
        assert_eq!(
            fstatfs(-1).map(|_| ()).map_err(|e| e.code),
            Err(libc::EBADF)
        );
        assert_eq!(
            statx(-1, STATX_PROBE_MASK).map(|_| ()).map_err(|e| e.code),
            Err(libc::EBADF)
        );
        assert_eq!(fallocate(-1, 0, 0, 1).map_err(|e| e.code), Err(libc::EBADF));
        assert_eq!(
            pwrite_flags(-1, [0u8; 1].as_ptr(), 1, 0, 0).map_err(|e| e.code),
            Err(libc::EBADF)
        );
        assert_eq!(
            pread(-1, [0u8; 1].as_mut_ptr(), 1, 0).map_err(|e| e.code),
            Err(libc::EBADF)
        );
        assert_eq!(
            inode_flags(-1).map(|_| ()).map_err(|e| e.code),
            Err(libc::EBADF)
        );
        let mut map = FiemapBuf::new(0, 1);
        assert_eq!(fiemap(-1, &mut map).map_err(|e| e.code), Err(libc::EBADF));
        assert_eq!(
            ofd_setlk(-1, libc::F_WRLCK).map_err(|e| e.code),
            Err(libc::EBADF)
        );
        assert_eq!(
            flock(-1, libc::LOCK_UN).map_err(|e| e.code),
            Err(libc::EBADF)
        );
        assert_eq!(
            dup_cloexec(-1).map(|_| ()).map_err(|e| e.code),
            Err(libc::EBADF)
        );
        assert_eq!(
            renameat(-1, c"a", c"b").map_err(|e| e.code),
            Err(libc::EBADF)
        );
        assert_eq!(unlinkat(-1, c"a").map_err(|e| e.code), Err(libc::EBADF));
        let mut cmd = NvmeAdminCmd::default();
        let mut data = [0u8; 16];
        assert_eq!(
            nvme_admin(-1, &mut cmd, &mut data).map_err(|e| e.code),
            Err(libc::EBADF)
        );
        let cs = cachestat(-1, 0, 1).map(|_| ()).map_err(|e| e.code);
        assert!(matches!(cs, Err(libc::EBADF | libc::ENOSYS)));
    }

    #[test]
    fn test_positional_writes_with_and_without_flags_read_back() {
        use std::os::fd::AsRawFd;
        let p = std::env::temp_dir().join(format!(".store-io-pos-{}", std::process::id()));
        // A file a killed run left under a recycled pid is replaced.
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&p)
            .unwrap();
        let fd = f.as_raw_fd();
        let a = [0xa5u8; 4096];
        let b = [0x5au8; 4096];
        // pwrite(2) (no flags), then pwritev2(2) (RWF_DSYNC), each at its
        // own offset, the second past the end the first left.
        assert_eq!(pwrite_flags(fd, a.as_ptr(), a.len(), 0, 0), Ok(a.len()));
        assert_eq!(
            pwrite_flags(fd, b.as_ptr(), b.len(), 8192, libc::RWF_DSYNC),
            Ok(b.len())
        );
        assert_eq!(
            write_data(fd, b.as_ptr(), 512, 4096, false, FileTraits { bdev: false }),
            Ok(512)
        );
        // Flags reach the kernel: one it does not know is refused, where a
        // plain pwrite(2) would have written.
        assert_eq!(
            pwrite_flags(fd, a.as_ptr(), a.len(), 0, 1 << 30).map_err(|e| e.code),
            Err(libc::EOPNOTSUPP)
        );
        let mut got = vec![0u8; 12288];
        assert_eq!(pread(fd, got.as_mut_ptr(), got.len(), 0), Ok(got.len()));
        assert!(got[..4096].iter().all(|&x| x == 0xa5));
        assert!(got[4096..4608].iter().all(|&x| x == 0x5a));
        assert!(got[4608..8192].iter().all(|&x| x == 0));
        assert!(got[8192..].iter().all(|&x| x == 0x5a));
        // At an offset, and short at the end of the file.
        let mut tail = [0u8; 100];
        assert_eq!(read_data(fd, tail.as_mut_ptr(), 100, 12238), Ok(50));
        assert!(tail[..50].iter().all(|&x| x == 0x5a));
        assert_eq!(pread(fd, tail.as_mut_ptr(), 100, 12288), Ok(0));
        drop(f);
        let _cleanup = std::fs::remove_file(&p);
    }

    #[test]
    fn test_open_wrappers_report_enoent_and_mkdir_eexist() {
        let e = openat(libc::AT_FDCWD, c"/definitely/not/here", libc::O_RDONLY, 0)
            .map(|_| ())
            .map_err(|e| e.code);
        assert_eq!(e, Err(libc::ENOENT));
        assert_eq!(mkdir(c"/", 0o700).map_err(|e| e.code), Err(libc::EEXIST));
        if openat2_supported() {
            // RESOLVE_BENEATH refuses an absolute path with EXDEV.
            let e = openat2(libc::AT_FDCWD, c"/", libc::O_RDONLY, 0, RESOLVE_CONFINED)
                .map(|_| ())
                .map_err(|e| e.code);
            assert_eq!(e, Err(libc::EXDEV));
        }
    }

    #[test]
    fn test_the_coarse_clock_trails_the_fine_one_by_at_most_a_tick() {
        for _ in 0..1000 {
            let coarse = monotonic_coarse_ns();
            let fine = monotonic_ns();
            assert!(coarse > 0 && coarse <= fine, "{coarse} {fine}");
            // A tick is at most 10 ms (HZ 100); a pre-empted thread may see
            // more, never seconds.
            assert!(fine - coarse < 1_000_000_000, "{coarse} {fine}");
        }
        let ms = monotonic_coarse_ms();
        let ns = monotonic_coarse_ns();
        assert!(ms <= ns / 1_000_000 && ns / 1_000_000 - ms < 1_000);
    }

    #[test]
    fn test_kernel_release_parses() {
        let r = kernel_release().unwrap_or_default();
        assert!(r.starts_with(|c: char| c.is_ascii_digit()), "{r}");
    }
}
