//! Integration tests against a real Linux filesystem: a fresh directory under
//! `$HOME` (ext4 on the development WSL2 box; never `/mnt/c`, which is 9p)
//! for every test, removed afterwards. The 9p probe test uses `/mnt/c` on
//! purpose and skips itself where that mount does not exist.

#![cfg(target_os = "linux")]
// Test setup unwraps (a failure is the test failing) and ignores results it
// does not inspect.
#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use store_io_buf::{BufPool, IoBuf, PoolConfig};
use store_io_core::class::Missing;
use store_io_core::error::OsError;
use store_io_core::evidence::{FsKind, OsCacheMode, Tri};
use store_io_platform::{
    CompletionBuf, FileMode, FileName, IoOp, Platform, Queue, QueueConfig, ReleaseHow,
};
use store_io_posix::{PosixDir, PosixFile, PosixPlatform, PosixQueue};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let d = base.join(format!(
            ".store-io-posix-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

/// The options of the mount holding `path`: per-mount and superblock
/// options from `/proc/self/mountinfo`, plus, on ext4, the full list from
/// `/proc/fs/ext4/<dev>/options` (which includes the defaults mountinfo
/// omits). The device is found by its `major:minor`, since the root mount's
/// source is often the alias `/dev/root`.
fn mount_options(path: &Path) -> Vec<String> {
    let path = std::fs::canonicalize(path).unwrap();
    let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    // mountinfo(5): id parent maj:min root mount-point options [tags] - fstype source super-options
    let line = info
        .lines()
        .filter(|l| l.split(' ').nth(4).is_some_and(|mp| path.starts_with(mp)))
        .max_by_key(|l| l.split(' ').nth(4).map_or(0, str::len))
        .unwrap();
    let fields: Vec<&str> = line.split(' ').collect();
    let sep = fields.iter().position(|f| *f == "-").unwrap();
    let mut opts: Vec<String> = fields[5]
        .split(',')
        .chain(fields[sep + 3].split(','))
        .map(str::to_owned)
        .collect();
    if fields[sep + 1] == "ext4" {
        let dev = std::fs::read_link(format!("/sys/dev/block/{}", fields[2]))
            .ok()
            .and_then(|l| l.file_name().map(|n| n.to_string_lossy().into_owned()));
        if let Some(text) =
            dev.and_then(|d| std::fs::read_to_string(format!("/proc/fs/ext4/{d}/options")).ok())
        {
            opts.extend(text.lines().map(str::to_owned));
        }
    }
    opts
}

fn name(s: &str) -> FileName {
    FileName::new(s).unwrap()
}

fn pool() -> BufPool {
    BufPool::new(&PoolConfig::uniform(4096, 4096, 65536, 32)).unwrap()
}

fn setup() -> (
    TempDir,
    PosixPlatform,
    PosixDir,
    PosixFile,
    BufPool,
    PosixQueue,
) {
    let t = TempDir::new();
    let p = PosixPlatform::new();
    let dir = p.open_dir(t.path(), false).unwrap();
    let file = p.create_file(&dir, &name("data")).unwrap();
    let q = p.queue(QueueConfig::default()).unwrap();
    (t, p, dir, file, pool(), q)
}

fn drain(q: &mut PosixQueue) -> Vec<(u64, Result<usize, OsError>, Option<IoBuf>)> {
    let mut out = CompletionBuf::with_capacity(64);
    let n = q.in_flight();
    assert_eq!(q.wait(n, &mut out).unwrap(), n);
    out.drain().map(|c| (c.tag, c.result, c.buf)).collect()
}

fn write(
    q: &mut PosixQueue,
    f: &PosixFile,
    pool: &BufPool,
    off: u64,
    len: usize,
    byte: u8,
    dsync: bool,
) -> Result<usize, OsError> {
    let mut b = pool.take(len).unwrap();
    b.as_mut_slice().fill(byte);
    q.submit(
        IoOp::Write {
            file: f,
            offset: off,
            buf: b,
            dsync,
        },
        off,
    )
    .map_err(|_| ())
    .unwrap();
    let mut done = drain(q);
    assert_eq!(done.len(), 1);
    let (tag, result, buf) = done.remove(0);
    assert_eq!(tag, off);
    assert!(buf.is_some(), "buffer comes back in the completion");
    result
}

fn read(
    q: &mut PosixQueue,
    f: &PosixFile,
    pool: &BufPool,
    off: u64,
    len: usize,
) -> (Result<usize, OsError>, IoBuf) {
    let b = pool.take(len).unwrap();
    q.submit(
        IoOp::Read {
            file: f,
            offset: off,
            buf: b,
        },
        off,
    )
    .map_err(|_| ())
    .unwrap();
    let mut done = drain(q);
    let (_, result, buf) = done.remove(0);
    (result, buf.unwrap())
}

/// A create under a parent this caller may write and search but not read:
/// its `..` cannot be opened, so the directory itself is synced instead
/// (`fsync`, committing the transaction that holds its entry, then
/// `syncfs`), and both a new directory and an existing one open. (Skipped
/// as root, which can open anything.)
#[test]
fn test_an_unreadable_parent_is_synced_through_its_file_system() {
    use std::os::unix::fs::PermissionsExt;
    let t = TempDir::new();
    let parent = t.path().join("parent");
    std::fs::create_dir(&parent).unwrap();
    let set = |mode| {
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    std::fs::create_dir(parent.join("old")).unwrap();
    // Write and search, no read: mkdir works, opening the parent fails.
    set(0o300);
    let root = std::fs::read_dir(&parent).is_ok();
    let p = PosixPlatform::new();
    let made = p.open_dir(&parent.join("new"), true).map(drop);
    let old = p.open_dir(&parent.join("old"), true).map(drop);
    set(0o700);
    if root {
        return;
    }
    assert_eq!(made, Ok(()));
    assert!(parent.join("new").is_dir());
    assert_eq!(old, Ok(()));
}

#[test]
fn test_create_allocate_write_read_roundtrip_with_probe_alignment() {
    let (_t, p, dir, file, pool, mut q) = setup();
    assert_eq!(
        p.create_file(&dir, &name("data"))
            .map(|_| ())
            .unwrap_err()
            .code,
        libc::EEXIST
    );
    p.allocate(&file, 1 << 20).unwrap();
    assert_eq!(p.size(&file).unwrap(), 1 << 20);
    // Growing to a smaller length never truncates.
    p.allocate(&file, 4096).unwrap();
    assert_eq!(p.size(&file).unwrap(), 1 << 20);

    let ev = p.probe(&dir, &file).unwrap();
    // The device pacing keys by: the file's volume, one encoding.
    assert_eq!(ev.fs.device, Some(p.file_identity(&file).unwrap().volume));
    // statx reports direct-I/O alignment from 6.1 (STATX_DIOALIGN).
    if ev.kernel.is_some_and(|k| k >= (6, 1, 0)) {
        assert!(ev.fs.dio_offset_align > 0, "{ev:?}");
        assert_eq!(4096 % ev.fs.dio_offset_align, 0);
        assert!(ev.fs.dio_mem_align <= 4096);
    }

    assert_eq!(write(&mut q, &file, &pool, 0, 4096, 0xA1, false), Ok(4096));
    assert_eq!(
        write(&mut q, &file, &pool, 65536, 65536, 0xB2, false),
        Ok(65536)
    );
    let (r, b) = read(&mut q, &file, &pool, 0, 4096);
    assert_eq!(r, Ok(4096));
    assert!(b.as_slice().iter().all(|&x| x == 0xA1));
    let (r, b) = read(&mut q, &file, &pool, 65536, 65536);
    assert_eq!(r, Ok(65536));
    assert!(b.as_slice().iter().all(|&x| x == 0xB2));
    // Allocated but never written reads as zero.
    let (r, b) = read(&mut q, &file, &pool, 4096, 4096);
    assert_eq!(r, Ok(4096));
    assert!(b.as_slice().iter().all(|&x| x == 0));
    // A read past the end is short, not an error.
    let (r, _) = read(&mut q, &file, &pool, (1 << 20) - 4096, 8192);
    assert_eq!(r, Ok(4096));
    assert_eq!(q.in_flight(), 0);
}

#[test]
fn test_dsync_write_flush_data_and_flush_all_complete_inline() {
    let (_t, p, _dir, file, pool, mut q) = setup();
    p.allocate(&file, 1 << 16).unwrap();
    assert_eq!(write(&mut q, &file, &pool, 0, 4096, 0xC3, true), Ok(4096));
    q.submit(IoOp::FlushData { file: &file }, 42).unwrap();
    assert_eq!(q.in_flight(), 1);
    let done = drain(&mut q);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].0, 42);
    assert_eq!(done[0].1, Ok(0));
    assert!(done[0].2.is_none());
    p.flush_all(&file).unwrap();
}

#[test]
fn test_misaligned_direct_write_is_judged_by_the_kernel_not_rejected() {
    let (_t, p, dir, file, pool, mut q) = setup();
    p.allocate(&file, 1 << 16).unwrap();
    let ev = p.probe(&dir, &file).unwrap();
    // A misaligned write is not refused by `submit`: the kernel decides, and
    // its answer arrives in the completion. Older kernels refuse it (EINVAL).
    // Newer ones (direct_write_fallback, 6.5+) write it through the page
    // cache, write it back and drop those pages again; then the bytes must
    // be exactly where they were aimed, as an aligned direct read shows.
    let mut b = pool.take(4096).unwrap();
    assert!(b.set_len(100));
    b.as_mut_slice().fill(0x5A);
    q.submit(
        IoOp::Write {
            file: &file,
            offset: 3,
            buf: b,
            dsync: false,
        },
        1,
    )
    .unwrap();
    let done = drain(&mut q);
    match done[0].1.map_err(|e| e.code) {
        Err(libc::EINVAL) => {}
        Ok(100) => {
            let (r, back) = read(&mut q, &file, &pool, 0, 4096);
            assert_eq!(r, Ok(4096));
            let bytes = back.as_slice();
            assert!(bytes[..3].iter().all(|&x| x == 0), "{:?}", &bytes[..8]);
            assert!(bytes[3..103].iter().all(|&x| x == 0x5A));
            assert!(bytes[103..].iter().all(|&x| x == 0));
        }
        other => panic!("{other:?} {:?} {:?}", ev.kernel, ev.fs),
    }
    assert!(done[0].2.is_some());
}

#[test]
fn test_queue_full_rejects_and_returns_the_buffer() {
    let (_t, p, _dir, file, pool, _q) = setup();
    p.allocate(&file, 1 << 16).unwrap();
    let mut q = p.queue(QueueConfig::default().with_depth(2)).unwrap();
    for i in 0..2u64 {
        let b = pool.take(4096).unwrap();
        q.submit(
            IoOp::Write {
                file: &file,
                offset: i * 4096,
                buf: b,
                dsync: false,
            },
            i,
        )
        .unwrap();
    }
    let b = pool.take(4096).unwrap();
    let rej = q
        .submit(
            IoOp::Write {
                file: &file,
                offset: 8192,
                buf: b,
                dsync: false,
            },
            9,
        )
        .unwrap_err();
    assert!(rej.raw.is_none());
    assert!(rej.buf.is_some());
    let rej = q.submit(IoOp::FlushData { file: &file }, 10).unwrap_err();
    assert!(rej.buf.is_none() && rej.raw.is_none());
    // Reap into a small buffer: order kept, remainder stays queued.
    let mut out = CompletionBuf::with_capacity(1);
    assert_eq!(q.reap(&mut out), 1);
    assert_eq!(out.drain().next().unwrap().tag, 0);
    assert_eq!(q.in_flight(), 1);
    assert_eq!(q.wait(1, &mut out), Ok(1));
    assert_eq!(out.drain().next().unwrap().tag, 1);
    assert_eq!(q.in_flight(), 0);
    // Nothing in flight: wait returns at once.
    assert_eq!(q.wait(1, &mut out), Ok(0));
}

#[test]
fn test_rename_replace_then_sync_dir_and_unlink() {
    let (_t, p, dir, file, pool, mut q) = setup();
    p.allocate(&file, 4096).unwrap();
    assert_eq!(write(&mut q, &file, &pool, 0, 4096, 0x5A, true), Ok(4096));
    let old = p.create_file(&dir, &name("target")).unwrap();
    p.rename_replace(&dir, &name("data"), &name("target"), &file)
        .unwrap();
    p.sync_dir(&dir).unwrap();
    drop(old);
    assert_eq!(
        p.open_file(&dir, &name("data"), FileMode::ReadOnly)
            .map(|_| ())
            .unwrap_err()
            .code,
        libc::ENOENT
    );
    let renamed = p
        .open_file(&dir, &name("target"), FileMode::ReadOnly)
        .unwrap();
    let (r, b) = read(&mut q, &renamed, &pool, 0, 4096);
    assert_eq!(r, Ok(4096));
    assert!(b.as_slice().iter().all(|&x| x == 0x5A));
    p.unlink(&dir, &name("target")).unwrap();
    p.sync_dir(&dir).unwrap();
    assert_eq!(
        p.unlink(&dir, &name("target")).unwrap_err().code,
        libc::ENOENT
    );
    // The open handle still works after the unlink.
    assert_eq!(p.size(&renamed).unwrap(), 4096);
}

#[test]
fn test_ofd_lock_blocks_a_second_open_file_description() {
    let (_t, p, dir, file, _pool, _q) = setup();
    let second = p
        .open_file(&dir, &name("data"), FileMode::ReadWrite)
        .unwrap();
    let lock = p.lock_exclusive(&file).unwrap();
    assert!(lock.is_ofd(), "kernel 3.15+ gives OFD locks");
    let e = p.lock_exclusive(&second).map(|_| ()).unwrap_err().code;
    assert!(
        matches!(e, libc::EAGAIN | libc::EACCES),
        "another description must be refused, got errno {e}"
    );
    // The same description may take it again (it already holds it).
    let again = p.lock_exclusive(&file).unwrap();
    drop(again);
    drop(lock);
    // Released on drop: the second description now succeeds.
    let _taken = p.lock_exclusive(&second).unwrap();
    // A read-only description cannot take a write lock.
    let ro = p
        .open_file(&dir, &name("data"), FileMode::ReadOnly)
        .unwrap();
    assert_eq!(
        p.lock_exclusive(&ro).map(|_| ()).unwrap_err().code,
        libc::EBADF
    );
}

#[test]
fn test_read_only_handle_cannot_write_allocate_or_flush_data() {
    let (_t, p, dir, file, pool, mut q) = setup();
    p.allocate(&file, 8192).unwrap();
    assert_eq!(write(&mut q, &file, &pool, 0, 4096, 0x11, false), Ok(4096));
    let ro = p
        .open_file(&dir, &name("data"), FileMode::ReadOnly)
        .unwrap();
    assert!(!ro.is_writable());
    let b = pool.take(4096).unwrap();
    let rej = q
        .submit(
            IoOp::Write {
                file: &ro,
                offset: 0,
                buf: b,
                dsync: false,
            },
            1,
        )
        .unwrap_err();
    assert_eq!(rej.raw.map(|e| e.code), Some(libc::EBADF));
    assert!(rej.buf.is_some());
    assert_eq!(q.in_flight(), 0);
    let rej = q.submit(IoOp::FlushData { file: &ro }, 2).unwrap_err();
    assert_eq!(rej.raw.map(|e| e.code), Some(libc::EBADF));
    assert_eq!(p.allocate(&ro, 1 << 20).unwrap_err().code, libc::EBADF);
    assert_eq!(
        p.release_range(&ro, 0, 4096, ReleaseHow::Deallocate)
            .unwrap_err()
            .code,
        libc::EBADF
    );
    // Reads work and see the writer's data.
    let (r, b) = read(&mut q, &ro, &pool, 0, 4096);
    assert_eq!(r, Ok(4096));
    assert!(b.as_slice().iter().all(|&x| x == 0x11));
    // The on-disk data is still readable through std too.
    let bytes = std::fs::read(_t.path().join("data")).unwrap();
    assert_eq!(bytes.len(), 8192);
}

/// Whether the file system at `path` marks every shared extent, so that
/// FIEMAP with none marked means none shared: XFS, btrfs, OCFS2, ext4,
/// F2FS, exFAT, FAT, tmpfs (kept here apart from the crate's list, so a
/// change to either is caught). Elsewhere (overlayfs over XFS in a
/// container, which passes clones and FIEMAP through) `shared` stays
/// unknown unless an extent is marked, and the count is `None`.
fn marks_shared(path: &Path) -> bool {
    let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: an all-zero statfs is a valid value of a plain C struct.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: statfs(2) with a NUL-terminated path and a live out-pointer.
    assert_eq!(unsafe { libc::statfs(c.as_ptr(), &raw mut st) }, 0);
    let magic = (st.f_type as u64) & 0xFFFF_FFFF;
    matches!(
        magic,
        0x5846_5342
            | 0x9123_683E
            | 0x7461_636F
            | 0xEF53
            | 0xF2F5_2010
            | 0x2011_BAB0
            | 0x4D44
            | 0x0102_1994
    )
}

/// A range clone where the test directory's file system has one (XFS with
/// reflink, btrfs): the target reads the source's bytes and FIEMAP counts
/// them shared until an unshare. Elsewhere (ext4) it is refused as
/// unsupported, and FIEMAP counts nothing shared (tmpfs has no FIEMAP: no
/// count).
#[test]
fn test_a_range_clone_shares_where_the_file_system_can() {
    use store_io_core::errno::is_clone_unsupported;
    let (t, p, dir, src, pool, mut q) = setup();
    let len = 1u64 << 20;
    p.allocate(&src, len).unwrap();
    for i in 0..16u64 {
        assert_eq!(
            write(&mut q, &src, &pool, i * 65536, 65536, 0x5a, false),
            Ok(65536)
        );
    }
    p.flush_all(&src).unwrap();
    let dst = p.create_file(&dir, &name("clone")).unwrap();
    p.allocate(&dst, len).unwrap();
    // A length of 0 does nothing (FICLONERANGE would read it as "to the end").
    p.clone_range(&src, 0, &dst, 0, 0).unwrap().unwrap();
    let before = p.range_state(&dst, 0, len).unwrap().shared_bytes;
    match p.clone_range(&src, 0, &dst, 0, len).unwrap() {
        Err(e) => {
            assert!(is_clone_unsupported(e), "{e:?} in {}", t.path().display());
            assert!(before.is_none_or(|n| n == 0));
            assert_eq!(p.range_state(&src, 0, len).unwrap().shared_bytes, before);
            let u = p.unshare_range(&dst, 0, len).unwrap();
            assert!(
                u.is_ok() || u.is_err_and(|e| e.code == libc::EOPNOTSUPP || e.code == libc::EINVAL),
                "{u:?}"
            );
        }
        Ok(()) => {
            p.flush_all(&dst).unwrap();
            let marks = marks_shared(t.path());
            let n = p.range_state(&dst, 0, len).unwrap().shared_bytes;
            assert_eq!(n, marks.then_some(len));
            // Where FIEMAP may be missing (ZFS block cloning, NFS 4.2),
            // never "no".
            let shared = p.range_state(&dst, 0, len).unwrap().shared;
            if marks {
                assert_eq!(shared, Tri::Yes);
            } else {
                assert_ne!(shared, Tri::No);
            }
            // btrfs clones but has no unshare.
            match p.unshare_range(&dst, 0, len).unwrap() {
                Err(e) => assert_eq!(e.code, libc::EOPNOTSUPP, "{e:?}"),
                Ok(()) => {
                    p.flush_all(&dst).unwrap();
                    assert_eq!(
                        p.range_state(&dst, 0, len).unwrap().shared_bytes,
                        marks.then_some(0)
                    );
                    assert_eq!(
                        p.range_state(&src, 0, len).unwrap().shared_bytes,
                        marks.then_some(0)
                    );
                    assert_ne!(p.range_state(&dst, 0, len).unwrap().shared, Tri::Yes);
                }
            }
        }
    }
    // A read-only target is refused before the call.
    let ro = p
        .open_file(&dir, &name("clone"), FileMode::ReadOnly)
        .unwrap();
    assert_eq!(
        p.clone_range(&src, 0, &ro, 0, 4096)
            .unwrap()
            .unwrap_err()
            .code,
        libc::EBADF
    );
    assert_eq!(
        p.unshare_range(&ro, 0, 4096).unwrap().unwrap_err().code,
        libc::EBADF
    );
    // Even with nothing to do.
    assert_eq!(
        p.clone_range(&src, 0, &ro, 0, 0).unwrap().unwrap_err().code,
        libc::EBADF
    );
    assert_eq!(
        p.unshare_range(&ro, 0, 0).unwrap().unwrap_err().code,
        libc::EBADF
    );
    // Past either file's end: refused (FICLONERANGE would grow the target).
    assert_eq!(
        p.clone_range(&src, 0, &dst, len, 65536)
            .unwrap()
            .unwrap_err()
            .code,
        libc::EINVAL
    );
    assert_eq!(
        p.clone_range(&src, len, &dst, 0, 65536)
            .unwrap()
            .unwrap_err()
            .code,
        libc::EINVAL
    );
    assert_eq!(
        p.unshare_range(&dst, len - 4096, 8192)
            .unwrap()
            .unwrap_err()
            .code,
        libc::EINVAL
    );
    // Even with nothing to do.
    assert_eq!(
        p.clone_range(&src, 0, &dst, len + 4096, 0)
            .unwrap()
            .unwrap_err()
            .code,
        libc::EINVAL
    );
    assert_eq!(
        p.clone_range(&src, len + 4096, &dst, 0, 0)
            .unwrap()
            .unwrap_err()
            .code,
        libc::EINVAL
    );
    assert_eq!(
        p.unshare_range(&dst, len + 4096, 0)
            .unwrap()
            .unwrap_err()
            .code,
        libc::EINVAL
    );
    assert_eq!(p.size(&dst).unwrap(), len);
    // A length of 0 inside the file does nothing (fallocate would refuse
    // it).
    p.unshare_range(&dst, 0, 0).unwrap().unwrap();
    assert_eq!(p.range_state(&src, 0, 0).unwrap().shared_bytes, Some(0));
}

#[test]
fn test_fiemap_reports_unwritten_until_a_direct_fill() {
    let (t, p, _dir, file, pool, mut q) = setup();
    let len = 1u64 << 20;
    // Nothing shared: "no" where the file system marks shared extents.
    let none = if marks_shared(t.path()) {
        Tri::No
    } else {
        Tri::Unknown
    };
    p.allocate(&file, len).unwrap();
    let s = p.range_state(&file, 0, len).unwrap();
    assert_eq!(s.unwritten, Tri::Yes, "{s:?}");
    assert_eq!(s.shared, none);
    for i in 0..16u64 {
        assert_eq!(
            write(&mut q, &file, &pool, i * 65536, 65536, 0x77, false),
            Ok(65536)
        );
    }
    q.submit(IoOp::FlushData { file: &file }, 0).unwrap();
    assert_eq!(drain(&mut q)[0].1, Ok(0));
    let s = p.range_state(&file, 0, len).unwrap();
    assert_eq!(s.unwritten, Tri::No, "{s:?}");
    assert_eq!(s.shared, none);
    assert_eq!(s.valid_data, Tri::Unknown);
    // A sub-range inside the written area is written too.
    let s = p.range_state(&file, 65536, 4096).unwrap();
    assert_eq!(s.unwritten, Tri::No);
    // Beyond the end of the file is not written data.
    let s = p.range_state(&file, len - 4096, 8192).unwrap();
    assert_eq!(s.unwritten, Tri::Yes);
    // Punching a hole makes the range not-written again, keeps the size.
    p.release_range(&file, 0, 65536, ReleaseHow::Deallocate)
        .unwrap();
    assert_eq!(p.size(&file).unwrap(), len);
    assert_eq!(p.range_state(&file, 0, 65536).unwrap().unwritten, Tri::Yes);
    assert_eq!(
        p.range_state(&file, 65536, len - 65536).unwrap().unwritten,
        Tri::No
    );
    assert_eq!(
        p.release_range(&file, 0, 4096, ReleaseHow::TrimInPlace)
            .unwrap_err()
            .code,
        libc::EOPNOTSUPP
    );
    assert_eq!(p.range_state(&file, 0, 0).unwrap().unwritten, Tri::No);
}

#[test]
fn test_cachestat_sees_a_buffered_read_and_direct_writes_leave_none() {
    let (t, p, dir, file, pool, mut q) = setup();
    p.allocate(&file, 1 << 16).unwrap();
    for i in 0..16u64 {
        assert_eq!(
            write(&mut q, &file, &pool, i * 4096, 4096, 0x33, false),
            Ok(4096)
        );
    }
    let ev = p.probe(&dir, &file).unwrap();
    let has_cachestat = ev.kernel.is_some_and(|k| k >= (6, 5, 0));
    let s = p.range_state(&file, 0, 1 << 16).unwrap();
    if !has_cachestat {
        assert_eq!(s.cached_pages, None);
        assert!(ev.missing.contains(Missing::PageCache));
        return;
    }
    assert_eq!(
        s.cached_pages,
        Some(0),
        "direct writes must not populate the cache"
    );
    assert!(!ev.missing.contains(Missing::PageCache));
    // A foreign buffered reader populates the page cache.
    let bytes = std::fs::read(t.path().join("data")).unwrap();
    assert_eq!(bytes.len(), 1 << 16);
    let s = p.range_state(&file, 0, 1 << 16).unwrap();
    assert!(s.cached_pages.is_some_and(|n| n > 0), "{s:?}");
}

/// PLANNING R5.2: two files in one directory are never on distinct
/// devices; the identity call agrees with the probe; file identities tell
/// two files apart and match a file's path.
#[test]
fn test_two_files_in_one_directory_share_a_device_and_differ_as_files() {
    let (_t, p, dir, file, _pool, _q) = setup();
    let other = p.create_file(&dir, &name("other.sio")).unwrap();
    let ia = p.device_identity(&dir, &file);
    let ib = p.device_identity(&dir, &other);
    assert!(!ia.distinct(&ib), "{ia:?} {ib:?}");
    assert_eq!(ia, p.probe(&dir, &file).unwrap().device.identity);
    if ia.complete {
        assert!(!ia.devices.is_empty());
    }
    let fa = p.file_identity(&other).unwrap();
    assert_eq!(fa, p.path_identity(&dir, &name("other.sio")).unwrap());
    assert_ne!(fa, p.file_identity(&file).unwrap());
    assert!(p.path_identity(&dir, &name("none.sio")).is_err());
}

/// Whether the block stack under `dev` (an `st_dev`) holds a device-mapper
/// node whose uuid has none of the prefixes the probe classifies
/// unprivileged (`CRYPT-`, `VDO-`, `mpath-`, `part`, `LVM-`), an LVM RAID
/// volume, or a bcache.
fn unclassified_dm(dev: u64) -> bool {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    fn walk(node: &Path, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        let node = if node.join("partition").is_file() {
            match node.parent() {
                Some(p) => p.to_path_buf(),
                None => return false,
            }
        } else {
            node.to_path_buf()
        };
        if let Ok(uuid) = std::fs::read_to_string(node.join("dm/uuid")) {
            let u = uuid.trim().to_ascii_lowercase();
            let name = std::fs::read_to_string(node.join("dm/name")).unwrap_or_default();
            let known = ["crypt-", "vdo-", "mpath-", "part", "lvm-"]
                .iter()
                .any(|k| u.starts_with(k))
                || name.trim().to_ascii_lowercase().starts_with("vdo");
            // An LVM RAID volume's level is not known either.
            if !known || name.contains("_rimage_") || name.contains("_rmeta_") {
                return true;
            }
        } else if node.join("bcache").is_dir() {
            return true;
        }
        let Ok(rd) = std::fs::read_dir(node.join("slaves")) else {
            return false;
        };
        rd.filter_map(Result::ok)
            .filter_map(|e| std::fs::canonicalize(e.path()).ok())
            .any(|s| walk(&s, depth + 1))
    }
    match std::fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")) {
        Ok(start) => walk(&start, 0),
        Err(_) => false,
    }
}

/// The vendor and model sysfs gives each disk under the block node `node`
/// (its slaves followed down to the disks), a disk without one as empty.
fn disk_models(node: &Path, depth: usize, out: &mut BTreeSet<String>) {
    let node = match node.parent() {
        Some(p) if node.join("partition").is_file() => p,
        _ => node,
    };
    let below: Vec<_> = std::fs::read_dir(node.join("slaves"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| std::fs::canonicalize(e.path()).ok())
        .collect();
    if below.is_empty() {
        let read = |f: &str| std::fs::read_to_string(node.join("device").join(f));
        let of = |f| read(f).unwrap_or_default().trim().to_owned();
        let name = format!("{} {}", of("vendor"), of("model"));
        out.insert(name.trim().to_owned());
    } else if depth < 16 {
        for s in below {
            disk_models(&s, depth + 1, out);
        }
    }
}

/// Two disks of one model under a volume are one model, two of different
/// ones are two, a partition is its disk, and a disk that names no model
/// counts as a kind of its own.
#[test]
fn test_disk_models_tells_disks_apart() {
    let t = TempDir::new();
    let disk = |name: &str, model: &str| {
        let d = t.path().join(name);
        std::fs::create_dir_all(d.join("device")).unwrap();
        std::fs::create_dir_all(d.join("p1")).unwrap();
        std::fs::write(d.join("p1/partition"), "1").unwrap();
        std::fs::write(d.join("device/model"), model).unwrap();
        d
    };
    let (a, b, c) = (disk("a", "one\n"), disk("b", "one"), disk("c", "two"));
    let volume = |name: &str, on: &[&Path]| {
        let v = t.path().join(name);
        std::fs::create_dir_all(v.join("slaves")).unwrap();
        for (i, s) in on.iter().enumerate() {
            std::os::unix::fs::symlink(s, v.join("slaves").join(i.to_string())).unwrap();
        }
        v
    };
    let models = |node: &Path| {
        let mut m = BTreeSet::new();
        disk_models(node, 0, &mut m);
        m.into_iter().collect::<Vec<_>>()
    };
    assert_eq!(models(&a.join("p1")), ["one"]);
    assert_eq!(models(&volume("same", &[&a.join("p1"), &b])), ["one"]);
    let mixed = volume("mixed", &[&a, &c.join("p1")]);
    assert_eq!(models(&mixed), ["one", "two"]);
    assert_eq!(models(&volume("over", &[&mixed])), ["one", "two"]);
    let bare = t.path().join("bare");
    std::fs::create_dir_all(&bare).unwrap();
    assert_eq!(models(&bare), [""]);
    assert_eq!(models(&volume("part", &[&a, &bare])), ["", "one"]);
}

#[test]
fn test_probe_on_ext4_reports_filesystem_alignment_stack_and_device() {
    let (t, p, dir, file, _pool, _q) = setup();
    p.allocate(&file, 4096).unwrap();
    let ev = p.probe(&dir, &file).unwrap();
    assert_eq!(ev.fs.kind, FsKind::Ext4, "{ev:?}");
    // statx reports direct-I/O alignment from 6.1 (STATX_DIOALIGN); before,
    // the probe says it could not read it.
    if ev.kernel.is_some_and(|k| k >= (6, 1, 0)) {
        assert!(
            ev.fs.dio_mem_align > 0 && ev.fs.dio_offset_align > 0,
            "{ev:?}"
        );
        assert!(!ev.missing.contains(Missing::DioAlignment));
    } else {
        assert!(ev.missing.contains(Missing::DioAlignment), "{ev:?}");
    }
    assert!(!ev.missing.contains(Missing::MountOptions), "{ev:?}");
    assert!(!ev.missing.contains(Missing::InodeFlags), "{ev:?}");
    // A device-mapper node of a kind the probe cannot name without root
    // (a runner's own layering, say) leaves the stack uncertain, never
    // guessed; any other stack is known.
    let unnamed = ev.fs.device.is_some_and(unclassified_dm);
    assert_eq!(ev.missing.contains(Missing::Stack), unnamed, "{ev:?}");
    assert!(!ev.missing.contains(Missing::OsCacheMode), "{ev:?}");
    assert_ne!(ev.device.os_cache_mode, OsCacheMode::Unknown);
    assert!(
        ev.device.logical_block > 0 && ev.device.physical_block > 0,
        "{ev:?}"
    );
    assert!(ev.device.max_transfer > 0);
    // The disks' model if they have one and share it. A file system on
    // disks of different ones (a runner's volume over two disks) has none:
    // neither stands for both.
    let mut models = BTreeSet::new();
    let dev = ev.fs.device.unwrap();
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    let node = std::fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")).unwrap();
    disk_models(&node, 0, &mut models);
    let shared = models
        .first()
        .filter(|m| models.len() == 1 && !m.is_empty());
    match (&ev.device.model, shared) {
        (Some(got), Some(m)) => assert!(m.contains(got.as_str()), "{models:?} {ev:?}"),
        (got, want) => assert!(got.is_none() && want.is_none(), "{models:?} {ev:?}"),
    }
    assert_ne!(ev.fs.direct_io, Tri::No);
    assert_eq!(ev.fs.cow, Tri::No);
    assert_eq!(ev.fs.full_flush, Tri::Yes);
    // The probe's mount flags must match the mount itself, whatever this
    // machine's configuration is.
    let opts = mount_options(t.path());
    assert_eq!(
        ev.fs.no_barrier,
        opts.iter()
            .any(|o| matches!(o.as_str(), "nobarrier" | "barrier=0")),
        "{opts:?} {:?}",
        ev.fs
    );
    if opts.iter().any(|o| o == "data=journal") {
        assert!(ev.fs.data_journal, "{opts:?} {:?}", ev.fs);
    }
    assert!(ev.kernel.is_some_and(|(maj, _, _)| maj >= 4), "{ev:?}");
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    if release.contains("microsoft") {
        assert_eq!(
            ev.hypervisor,
            Some(store_io_core::evidence::Hypervisor::HyperV)
        );
    }
    // Identify needs an NVMe node the user can open; whatever happened, the
    // gaps are listed rather than guessed.
    if ev.device.cache_present == Tri::Unknown {
        assert!(ev.missing.contains(Missing::CachePresence), "{ev:?}");
    }
    if ev.device.backup_failed == Tri::Unknown {
        assert!(ev.missing.contains(Missing::Smart), "{ev:?}");
    }
    // A probe of a read-only handle gives the same filesystem facts.
    let ro = p
        .open_file(&dir, &name("data"), FileMode::ReadOnly)
        .unwrap();
    let ev2 = p.probe(&dir, &ro).unwrap();
    assert_eq!(ev2.fs, ev.fs);
    assert_eq!(ev2.stack, ev.stack);
}

#[test]
fn test_probe_on_drvfs_is_passthrough() {
    let p = PosixPlatform::new();
    if !Path::new("/mnt/c").is_dir() {
        return;
    }
    let candidates = ["/mnt/c/Windows/Temp", "/mnt/c/Users/Public", "/mnt/c/Temp"];
    let fname = name(&format!("store-io-posix-{}.tmp", std::process::id()));
    for c in candidates {
        let Ok(dir) = p.open_dir(Path::new(c), false) else {
            continue;
        };
        let file = match p.create_file(&dir, &fname) {
            Ok(f) => f,
            Err(e)
                if matches!(
                    e.code,
                    libc::EACCES | libc::EPERM | libc::EROFS | libc::EINVAL
                ) =>
            {
                continue;
            }
            Err(e) => panic!("create on {c}: errno {}", e.code),
        };
        let ev = p.probe(&dir, &file);
        let _removed = p.unlink(&dir, &fname);
        let ev = ev.unwrap();
        assert_eq!(ev.fs.kind, FsKind::Passthrough, "{ev:?}");
        assert!(
            ev.missing.contains(Missing::Stack),
            "no block device behind 9p: {ev:?}"
        );
        return;
    }
    panic!("/mnt/c exists but no candidate directory accepted a direct-I/O file");
}

#[test]
fn test_open_dir_creates_and_refuses_symlinked_files() {
    let t = TempDir::new();
    let p = PosixPlatform::new();
    let nested = t.path().join("a");
    assert_eq!(
        p.open_dir(&nested, false).map(|_| ()).unwrap_err().code,
        libc::ENOENT
    );
    let dir = p.open_dir(&nested, true).unwrap();
    assert!(nested.is_dir());
    // Creating again is fine: it exists.
    let _again = p.open_dir(&nested, true).unwrap();
    let _f = p.create_file(&dir, &name("real")).unwrap();
    std::os::unix::fs::symlink("real", nested.join("link")).unwrap();
    let e = p
        .open_file(&dir, &name("link"), FileMode::ReadOnly)
        .map(|_| ())
        .unwrap_err()
        .code;
    assert_eq!(e, libc::ELOOP, "symlinks are refused");
    std::os::unix::fs::symlink("/etc/hostname", nested.join("escape")).unwrap();
    assert_eq!(
        p.open_file(&dir, &name("escape"), FileMode::ReadOnly)
            .map(|_| ())
            .unwrap_err()
            .code,
        libc::ELOOP
    );
    // A directory is not a data file.
    std::fs::create_dir(nested.join("sub")).unwrap();
    let e = p
        .open_file(&dir, &name("sub"), FileMode::ReadWrite)
        .map(|_| ())
        .unwrap_err()
        .code;
    assert!(matches!(e, libc::EISDIR | libc::EINVAL), "errno {e}");
    // A FIFO is neither a regular file nor a block device.
    let fifo = std::ffi::CString::new(nested.join("fifo").to_str().unwrap()).unwrap();
    // SAFETY: mkfifo(3) with a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let e = p
        .open_file(&dir, &name("fifo"), FileMode::ReadWrite)
        .map(|_| ())
        .unwrap_err()
        .code;
    assert_eq!(e, libc::EINVAL);
    assert_eq!(p.eintr_retries(), 0);
}

#[test]
fn test_set_len_truncates_and_extends_with_zeros() {
    let (t, p, dir, file, pool, mut q) = setup();
    p.allocate(&file, 8192).unwrap();
    assert_eq!(write(&mut q, &file, &pool, 0, 4096, 0x5A, false), Ok(4096));
    // Shrink to a length that is not a block multiple: direct reads still
    // transfer whole blocks and stop at the end of file.
    p.set_len(&file, 100).unwrap();
    assert_eq!(p.size(&file).unwrap(), 100);
    let (r, b) = read(&mut q, &file, &pool, 0, 4096);
    assert_eq!(r, Ok(100));
    assert!(b.as_slice()[..100].iter().all(|&x| x == 0x5A));
    p.set_len(&file, 10_000).unwrap();
    assert_eq!(p.size(&file).unwrap(), 10_000);
    let (r, b) = read(&mut q, &file, &pool, 0, 4096);
    assert_eq!(r, Ok(4096));
    assert!(b.as_slice()[100..].iter().all(|&x| x == 0));
    p.flush_all(&file).unwrap();
    let ro = p
        .open_file(&dir, &name("data"), FileMode::ReadOnly)
        .unwrap();
    assert!(
        p.set_len(&ro, 0).is_err(),
        "read-only handles cannot resize"
    );
    drop(t);
}

/// `allocate_range` allocates a punched range again (as unwritten extents:
/// the file's blocks are back, and they read as not written), leaves the
/// written bytes and the size as they are, and refuses a range past the end
/// and a read-only handle.
#[test]
fn test_allocate_range_allocates_holes_inside_the_file() {
    use std::os::unix::fs::MetadataExt;
    let (t, p, dir, file, pool, mut q) = setup();
    let len = 1u64 << 20;
    p.allocate(&file, len).unwrap();
    for i in 0..16u64 {
        assert_eq!(
            write(&mut q, &file, &pool, i * 65536, 65536, 0x5A, false),
            Ok(65536)
        );
    }
    q.submit(IoOp::FlushData { file: &file }, 0).unwrap();
    assert_eq!(drain(&mut q)[0].1, Ok(0));
    let blocks = || std::fs::metadata(t.path().join("data")).unwrap().blocks();
    let full = blocks();
    p.release_range(&file, 0, 256 << 10, ReleaseHow::Deallocate)
        .unwrap();
    assert!(blocks() < full, "the hole was not punched");
    p.allocate_range(&file, 0, 256 << 10).unwrap();
    assert!(blocks() >= full, "the hole was not allocated again");
    assert_eq!(p.size(&file).unwrap(), len);
    assert_eq!(
        p.range_state(&file, 0, 256 << 10).unwrap().unwritten,
        Tri::Yes,
        "allocated, not written"
    );
    assert_eq!(
        p.range_state(&file, 256 << 10, len - (256 << 10))
            .unwrap()
            .unwritten,
        Tri::No,
        "written bytes stay written"
    );
    assert_eq!(
        p.allocate_range(&file, len - 4096, 8192).unwrap_err().code,
        libc::EINVAL
    );
    assert_eq!(p.size(&file).unwrap(), len, "nothing grew the file");
    // A length of 0 inside the file or at its end does nothing (the call
    // itself would refuse it).
    p.allocate_range(&file, len, 0).unwrap();
    p.allocate_range(&file, 4096, 0).unwrap();
    assert_eq!(
        p.allocate_range(&file, len + 4096, 0).unwrap_err().code,
        libc::EINVAL
    );
    let ro = p
        .open_file(&dir, &name("data"), FileMode::ReadOnly)
        .unwrap();
    assert_eq!(
        p.allocate_range(&ro, 0, 4096).unwrap_err().code,
        libc::EBADF
    );
}

/// The inline queue performs an operation at once when it holds nothing
/// (`Queue::perform`, G1 P1): the result a submit and a wait would give,
/// the same refusals (a read-only handle: EBADF, the buffer back); with a
/// completion waiting it performs nothing and the operation comes back.
#[test]
fn test_an_inline_queue_performs_at_once_only_when_it_holds_nothing() {
    let (_t, p, dir, file, pool, mut q) = setup();
    p.allocate(&file, 8192).unwrap();
    assert!(q.performs());
    let mut b = pool.take(4096).unwrap();
    b.as_mut_slice().fill(0x22);
    let op = IoOp::Write {
        file: &file,
        offset: 0,
        buf: b,
        dsync: false,
    };
    let Ok(Ok((buf, r))) = q.perform(op) else {
        panic!("the write was not performed");
    };
    assert_eq!(r, Ok(4096));
    assert!(buf.is_some(), "the buffer comes back");
    assert_eq!(q.in_flight(), 0, "no completion left behind");
    let Ok(Ok((buf, r))) = q.perform(IoOp::FlushData { file: &file }) else {
        panic!("the flush was not performed");
    };
    assert_eq!(r, Ok(0));
    assert!(buf.is_none());
    let op = IoOp::Read {
        file: &file,
        offset: 0,
        buf: pool.take(4096).unwrap(),
    };
    let Ok(Ok((Some(back), r))) = q.perform(op) else {
        panic!("the read was not performed");
    };
    assert_eq!(r, Ok(4096));
    assert!(back.as_slice().iter().all(|&x| x == 0x22));
    // Refused as `submit` refuses.
    let ro = p
        .open_file(&dir, &name("data"), FileMode::ReadOnly)
        .unwrap();
    let op = IoOp::Write {
        file: &ro,
        offset: 0,
        buf: pool.take(4096).unwrap(),
        dsync: false,
    };
    let Err(rej) = q.perform(op) else {
        panic!("a write through a read-only handle was not refused");
    };
    assert_eq!(rej.raw.map(|e| e.code), Some(libc::EBADF));
    assert!(rej.buf.is_some());
    // A completion waiting: nothing performed.
    q.submit(
        IoOp::Write {
            file: &file,
            offset: 4096,
            buf: pool.take(4096).unwrap(),
            dsync: false,
        },
        9,
    )
    .map_err(|_| ())
    .unwrap();
    assert!(!q.performs());
    let Ok(Err(IoOp::FlushData { .. })) = q.perform(IoOp::FlushData { file: &file }) else {
        panic!("performed with a completion waiting");
    };
    assert_eq!(drain(&mut q).len(), 1);
    assert!(q.performs());
}
