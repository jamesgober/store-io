//! Integration tests on the real filesystem under `%TEMP%` (NTFS on the
//! development and CI boxes).

#![cfg(windows)]
// Test setup unwraps (a failure is the test failing) and drops drained
// completion lists whose contents a given test does not inspect.
#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use store_io_buf::{BufPool, PoolConfig};
use store_io_core::evidence::{FsKind, PlatformKind, Tri};
use store_io_platform::{
    CompletionBuf, FileMode, FileName, IoOp, Platform, Queue, QueueConfig, RawResult, ReleaseHow,
};
use store_io_win::{FlushMode, WinDir, WinFile, WinPlatform, WinQueue};

const BLOCK: usize = 4096;
mod volume;
use volume::{skipped, test_fs};

const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_LOCK_VIOLATION: i32 = 33;
const ERROR_FILE_EXISTS: i32 = 80;
const ERROR_FILE_LEVEL_TRIM_NOT_SUPPORTED: i32 = 326;
const ERROR_CANT_ACCESS_FILE: i32 = 1920;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    p: WinPlatform,
    dir: WinDir,
    path: PathBuf,
    pool: BufPool,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.path);
    }
}

fn fixture(name: &str) -> Fixture {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("store-io-win-{}-{}-{name}", std::process::id(), n));
    let p = WinPlatform::new();
    let dir = p.open_dir(&path, true).unwrap();
    let pool = BufPool::new(&PoolConfig::uniform(BLOCK, BLOCK, 1 << 16, 32)).unwrap();
    Fixture { p, dir, path, pool }
}

fn name(s: &str) -> FileName {
    FileName::new(s).unwrap()
}

fn one(q: &mut WinQueue) -> store_io_platform::Completion {
    let mut out = CompletionBuf::with_capacity(1);
    assert_eq!(q.wait(1, &mut out).unwrap(), 1);
    out.drain().next().unwrap()
}

fn write_block(
    q: &mut WinQueue,
    f: &WinFile,
    pool: &BufPool,
    off: u64,
    byte: u8,
    dsync: bool,
) -> RawResult<usize> {
    let mut buf = pool.take(BLOCK).unwrap();
    buf.as_mut_slice().fill(byte);
    q.submit(
        IoOp::Write {
            file: f,
            offset: off,
            buf,
            dsync,
        },
        off,
    )
    .unwrap();
    let c = one(q);
    assert_eq!(c.tag, off);
    assert!(c.buf.is_some());
    c.result
}

fn read_block(q: &mut WinQueue, f: &WinFile, pool: &BufPool, off: u64) -> RawResult<Vec<u8>> {
    let buf = pool.take(BLOCK).unwrap();
    q.submit(
        IoOp::Read {
            file: f,
            offset: off,
            buf,
        },
        off,
    )
    .unwrap();
    let c = one(q);
    let buf = c.buf.unwrap();
    c.result.map(|n| buf.as_slice()[..n].to_vec())
}

#[test]
fn test_create_exclusive_allocate_write_read_flush_rename_sync() {
    let fx = fixture("roundtrip");
    let f = fx.p.create_file(&fx.dir, &name("a.sio")).unwrap();
    assert_eq!(
        fx.p.create_file(&fx.dir, &name("a.sio"))
            .map(|_| ())
            .unwrap_err()
            .code,
        ERROR_FILE_EXISTS
    );
    let mode = [FlushMode::Full, FlushMode::DataSyncOnly][usize::from(test_fs().is_empty())];
    assert_eq!(f.flush_mode(), mode);
    fx.p.allocate(&f, 1 << 20).unwrap();
    assert_eq!(fx.p.size(&f).unwrap(), 1 << 20);

    let ev = fx.p.probe(&fx.dir, &f).unwrap();
    // Some drives ask for more than a block of 4096.
    for align in [ev.fs.dio_offset_align, ev.fs.dio_mem_align] {
        assert!(align.is_power_of_two() && align <= 1 << 16, "{align}");
    }

    let mut q = fx.p.queue(QueueConfig::default().with_depth(16)).unwrap();
    for i in 0..8u64 {
        assert_eq!(
            write_block(&mut q, &f, &fx.pool, i * BLOCK as u64, i as u8 + 1, false),
            Ok(BLOCK)
        );
    }
    q.submit(IoOp::FlushData { file: &f }, 99).unwrap();
    let c = one(&mut q);
    assert_eq!((c.tag, c.buf.is_none(), c.result), (99, true, Ok(0)));
    for i in 0..8u64 {
        let got = read_block(&mut q, &f, &fx.pool, i * BLOCK as u64).unwrap();
        assert!(got.iter().all(|&b| b == i as u8 + 1), "block {i}");
    }
    fx.p.flush_all(&f).unwrap();
    assert_eq!(q.in_flight(), 0);

    let b = fx.p.create_file(&fx.dir, &name("b.sio")).unwrap();
    fx.p.allocate(&b, BLOCK as u64).unwrap();
    assert_eq!(write_block(&mut q, &b, &fx.pool, 0, 0xBB, true), Ok(BLOCK));
    drop(b);
    fx.p.rename_replace(&fx.dir, &name("a.sio"), &name("b.sio"), &f)
        .unwrap();
    // ReFS of Server 2022 and exFAT have no rename with POSIX semantics.
    let legacy = ["refs-2022", "exfat"].contains(&test_fs().as_str());
    assert_eq!(fx.dir.used_legacy_rename(), legacy);
    fx.p.sync_dir(&fx.dir).unwrap();
    assert_eq!(
        fx.p.open_file(&fx.dir, &name("a.sio"), FileMode::ReadOnly)
            .map(|_| ())
            .unwrap_err()
            .code,
        ERROR_FILE_NOT_FOUND
    );
    let renamed =
        fx.p.open_file(&fx.dir, &name("b.sio"), FileMode::ReadOnly)
            .unwrap();
    assert_eq!(fx.p.size(&renamed).unwrap(), 1 << 20);
    assert!(
        read_block(&mut q, &renamed, &fx.pool, 0)
            .unwrap()
            .iter()
            .all(|&x| x == 1)
    );
}

#[test]
fn test_many_in_flight_complete_in_any_order_and_dsync_is_durable_at_completion() {
    let fx = fixture("inflight");
    let f = fx.p.create_file(&fx.dir, &name("c.sio")).unwrap();
    fx.p.allocate(&f, 64 * BLOCK as u64).unwrap();
    let mut q = fx.p.queue(QueueConfig::default().with_depth(32)).unwrap();
    for i in 0..32u64 {
        let mut buf = fx.pool.take(BLOCK).unwrap();
        buf.as_mut_slice().fill(i as u8);
        q.submit(
            IoOp::Write {
                file: &f,
                offset: i * BLOCK as u64,
                buf,
                dsync: i % 4 == 0,
            },
            i,
        )
        .unwrap();
    }
    assert_eq!(q.in_flight(), 32);
    let mut out = CompletionBuf::with_capacity(32);
    let mut got = 0;
    while got < 32 {
        got += q.wait(1, &mut out).unwrap();
    }
    assert_eq!(q.in_flight(), 0);
    let mut tags: Vec<u64> = out
        .drain()
        .map(|c| {
            assert_eq!(c.result, Ok(BLOCK), "tag {}", c.tag);
            c.tag
        })
        .collect();
    tags.sort_unstable();
    assert_eq!(tags, (0..32).collect::<Vec<_>>());
    for i in [0u64, 5, 31] {
        assert!(
            read_block(&mut q, &f, &fx.pool, i * BLOCK as u64)
                .unwrap()
                .iter()
                .all(|&b| b == i as u8)
        );
    }
    // reap never blocks and reports nothing when nothing is outstanding.
    assert_eq!(q.reap(&mut out), 0);
    assert_eq!(q.wait(1, &mut out).unwrap(), 0);
}

#[test]
fn test_queue_full_rejects_with_buffer_and_no_raw_error() {
    let fx = fixture("full");
    let f = fx.p.create_file(&fx.dir, &name("d.sio")).unwrap();
    fx.p.allocate(&f, 4 * BLOCK as u64).unwrap();
    let mut q = fx.p.queue(QueueConfig::default().with_depth(1)).unwrap();
    q.submit(
        IoOp::Write {
            file: &f,
            offset: 0,
            buf: fx.pool.take(BLOCK).unwrap(),
            dsync: false,
        },
        1,
    )
    .unwrap();
    let r = q.submit(
        IoOp::Write {
            file: &f,
            offset: BLOCK as u64,
            buf: fx.pool.take(BLOCK).unwrap(),
            dsync: false,
        },
        2,
    );
    let rej = r.unwrap_err();
    assert!(rej.buf.is_some());
    assert!(rej.raw.is_none());
    assert_eq!(one(&mut q).result, Ok(BLOCK));
}

#[test]
fn test_lock_contention_returns_error_and_sentinel_does_not_block_io() {
    let fx = fixture("lock");
    let f = fx.p.create_file(&fx.dir, &name("e.sio")).unwrap();
    fx.p.allocate(&f, 4 * BLOCK as u64).unwrap();
    let lock = fx.p.lock_exclusive(&f).unwrap();
    let second =
        fx.p.open_file(&fx.dir, &name("e.sio"), FileMode::ReadWrite)
            .unwrap();
    assert_eq!(
        fx.p.lock_exclusive(&second).map(|_| ()).unwrap_err().code,
        ERROR_LOCK_VIOLATION
    );
    assert_eq!(
        fx.p.lock_exclusive(&f).map(|_| ()).unwrap_err().code,
        ERROR_LOCK_VIOLATION
    );

    // I/O through the locked file and through a second handle both proceed.
    let mut q = fx.p.queue(QueueConfig::default()).unwrap();
    assert_eq!(write_block(&mut q, &f, &fx.pool, 0, 7, true), Ok(BLOCK));
    assert_eq!(
        write_block(&mut q, &second, &fx.pool, BLOCK as u64, 8, false),
        Ok(BLOCK)
    );
    assert!(
        read_block(&mut q, &second, &fx.pool, 0)
            .unwrap()
            .iter()
            .all(|&b| b == 7)
    );

    drop(lock);
    let relock = fx.p.lock_exclusive(&second).unwrap();
    drop(f);
    drop(relock);
    assert!(fx.p.lock_exclusive(&second).is_ok());
}

#[test]
fn test_read_only_handle_cannot_write_or_flush_but_reads() {
    let fx = fixture("readonly");
    let f = fx.p.create_file(&fx.dir, &name("f.sio")).unwrap();
    fx.p.allocate(&f, 2 * BLOCK as u64).unwrap();
    let mut q = fx.p.queue(QueueConfig::default()).unwrap();
    assert_eq!(write_block(&mut q, &f, &fx.pool, 0, 3, false), Ok(BLOCK));
    let ro =
        fx.p.open_file(&fx.dir, &name("f.sio"), FileMode::ReadOnly)
            .unwrap();
    assert!(!ro.is_writable());
    let rej = q
        .submit(
            IoOp::Write {
                file: &ro,
                offset: 0,
                buf: fx.pool.take(BLOCK).unwrap(),
                dsync: false,
            },
            1,
        )
        .unwrap_err();
    assert_eq!(rej.raw.map(|e| e.code), Some(ERROR_ACCESS_DENIED));
    assert!(rej.buf.is_some());
    let rej = q.submit(IoOp::FlushData { file: &ro }, 2).unwrap_err();
    assert_eq!(rej.raw.map(|e| e.code), Some(ERROR_ACCESS_DENIED));
    assert_eq!(
        fx.p.allocate(&ro, 4 * BLOCK as u64).unwrap_err().code,
        ERROR_ACCESS_DENIED
    );
    assert!(
        read_block(&mut q, &ro, &fx.pool, 0)
            .unwrap()
            .iter()
            .all(|&b| b == 3)
    );
    assert_eq!(q.in_flight(), 0);
}

/// PLANNING R5.2: two files in one directory are never on distinct
/// devices; the identity call agrees with the probe; file identities tell
/// two files apart and match a file's path.
#[test]
fn test_two_files_in_one_directory_share_a_device_and_differ_as_files() {
    let fx = fixture("identity");
    let a = fx.p.create_file(&fx.dir, &name("a.sio")).unwrap();
    let b = fx.p.create_file(&fx.dir, &name("b.sio")).unwrap();
    let ia = fx.p.device_identity(&fx.dir, &a);
    let ib = fx.p.device_identity(&fx.dir, &b);
    assert!(!ia.distinct(&ib), "{ia:?} {ib:?}");
    // The disk is listed even where the identity is incomplete (a virtual
    // machine's disk): an empty list would mean the volume was not found.
    assert!(!ia.devices.is_empty(), "{ia:?}");
    assert_eq!(ia, fx.p.probe(&fx.dir, &a).unwrap().device.identity);
    if ia.complete {
        assert!(!ia.devices.is_empty());
    }
    let fa = fx.p.file_identity(&a).unwrap();
    assert_eq!(fa, fx.p.path_identity(&fx.dir, &name("a.sio")).unwrap());
    // The device pacing keys by: the file's volume, one encoding.
    assert_eq!(fx.p.probe(&fx.dir, &a).unwrap().fs.device, Some(fa.volume));
    assert_ne!(fa, fx.p.file_identity(&b).unwrap());
    assert!(fx.p.path_identity(&fx.dir, &name("none.sio")).is_err());
}

/// `STORE_IO_TEST_FS` names the file system the tests are on: a wrong name
/// would skip what can be tested.
#[test]
fn test_the_file_system_named_is_the_one_here() {
    let fx = fixture("named");
    let f = fx.p.create_file(&fx.dir, &name("g.sio")).unwrap();
    let kind = fx.p.probe(&fx.dir, &f).unwrap().fs.kind;
    match test_fs().as_str() {
        "" => {}
        "refs-2022" | "refs-2025" => assert_eq!(kind, FsKind::Refs),
        "exfat" => assert_eq!(kind, FsKind::Fat),
        other => panic!("no such name: {other}"),
    }
}

#[test]
fn test_probe_reports_windows_evidence() {
    if skipped(&["exfat"], "the evidence is that of NTFS and ReFS") {
        return;
    }
    let fx = fixture("probe");
    let f = fx.p.create_file(&fx.dir, &name("g.sio")).unwrap();
    let ev = fx.p.probe(&fx.dir, &f).unwrap();
    assert_eq!(ev.platform, PlatformKind::Windows);
    assert!(
        matches!(ev.fs.kind, FsKind::Ntfs | FsKind::Refs),
        "{:?}",
        ev.fs.kind
    );
    assert_eq!(ev.fs.full_flush, Tri::Yes);
    assert_eq!(ev.fs.dir_flush, Tri::Yes);
    assert!(ev.fs.os_atomic_unit > 0);
    assert!(ev.fs.dio_offset_align > 0);
    assert!(ev.device.logical_block > 0, "{ev:?}");
    assert!(ev.device.capacity > Some(0), "{ev:?}");
    assert_ne!(ev.device.os_flush_supported, Tri::Unknown, "{ev:?}");
    assert_ne!(ev.device.user_power_protection, Tri::Unknown);
    assert!(
        ev.kernel
            .is_some_and(|(major, _, build)| major >= 10 && build > 0)
    );
    assert!(ev.missing.contains(store_io_core::class::Missing::Stack));
    if ev.fs.kind == FsKind::Ntfs {
        assert_eq!(ev.fs.direct_io, Tri::Yes);
        assert_eq!(f.flush_mode(), FlushMode::DataSyncOnly);
    }
    // The decision is the engine's; the evidence must at least be decidable.
    let d = store_io_core::decide::decide(&ev, &store_io_core::decide::Trust::default());
    assert!(!d.reasons.is_empty() || d.class != store_io_core::class::DurabilityClass::Unsafe);
}

#[test]
fn test_release_range_zero_data_and_range_state() {
    let fx = fixture("release");
    let f = fx.p.create_file(&fx.dir, &name("h.sio")).unwrap();
    fx.p.allocate(&f, 1 << 20).unwrap();
    let mut q = fx.p.queue(QueueConfig::default()).unwrap();
    for i in 0..16u64 {
        assert_eq!(
            write_block(&mut q, &f, &fx.pool, i * BLOCK as u64, 0xAA, false),
            Ok(BLOCK)
        );
    }
    fx.p.flush_all(&f).unwrap();
    let written = fx.p.range_state(&f, 0, 16 * BLOCK as u64).unwrap();
    assert_eq!(written.cached_pages, Some(0));
    let never = fx.p.range_state(&f, 1 << 19, 16 * BLOCK as u64).unwrap();
    // ReFS of Server 2025 says yes of a range never written.
    let valid = match test_fs().as_str() {
        "refs-2022" | "exfat" => (Tri::Unknown, Tri::Unknown),
        "refs-2025" => (Tri::Yes, Tri::Yes),
        _ => (Tri::Yes, Tri::No),
    };
    let said = (written.valid_data, never.valid_data);
    assert_eq!(said, valid, "{written:?} {never:?}");
    if skipped(&["exfat"], "a range cannot be released") {
        return;
    }

    fx.p.release_range(&f, 0, 8 * BLOCK as u64, ReleaseHow::Deallocate)
        .unwrap();
    assert!(
        read_block(&mut q, &f, &fx.pool, 0)
            .unwrap()
            .iter()
            .all(|&b| b == 0)
    );
    assert!(
        read_block(&mut q, &f, &fx.pool, 7 * BLOCK as u64)
            .unwrap()
            .iter()
            .all(|&b| b == 0)
    );
    assert!(
        read_block(&mut q, &f, &fx.pool, 8 * BLOCK as u64)
            .unwrap()
            .iter()
            .all(|&b| b == 0xAA)
    );
    assert_eq!(fx.p.size(&f).unwrap(), 1 << 20);
    // A file made sparse by Deallocate no longer accepts a file-level trim
    // (ERROR_FILE_LEVEL_TRIM_NOT_SUPPORTED); the error is reported, never
    // turned into success.
    let trim = fx.p.release_range(
        &f,
        8 * BLOCK as u64,
        8 * BLOCK as u64,
        ReleaseHow::TrimInPlace,
    );
    assert!(
        trim.is_ok()
            || trim
                == Err(store_io_platform::OsError {
                    code: ERROR_FILE_LEVEL_TRIM_NOT_SUPPORTED,
                    source: store_io_core::error::OsErrorSource::Win32
                }),
        "{trim:?}"
    );
    assert_eq!(fx.p.size(&f).unwrap(), 1 << 20);
}

#[test]
fn test_trim_in_place_keeps_allocation_on_a_plain_file() {
    if skipped(&["exfat"], "no such call") {
        return;
    }
    let fx = fixture("trim");
    let f = fx.p.create_file(&fx.dir, &name("n.sio")).unwrap();
    fx.p.allocate(&f, 1 << 20).unwrap();
    let mut q = fx.p.queue(QueueConfig::default()).unwrap();
    for i in 0..16u64 {
        assert_eq!(
            write_block(&mut q, &f, &fx.pool, i * BLOCK as u64, 0x5A, false),
            Ok(BLOCK)
        );
    }
    fx.p.flush_all(&f).unwrap();
    // FSCTL_FILE_LEVEL_TRIM is a hint the volume may refuse: the dev box's
    // NTFS system volume answers ERROR_FILE_LEVEL_TRIM_NOT_SUPPORTED (326)
    // [measured]; the raw code is reported for the engine to classify.
    let trim =
        fx.p.release_range(&f, 0, 8 * BLOCK as u64, ReleaseHow::TrimInPlace);
    assert!(
        trim.is_ok() || trim.map_err(|e| e.code) == Err(ERROR_FILE_LEVEL_TRIM_NOT_SUPPORTED),
        "{trim:?}"
    );
    assert_eq!(fx.p.size(&f).unwrap(), 1 << 20);
    // Contents of the trimmed range are undefined; the rest is intact.
    assert!(
        read_block(&mut q, &f, &fx.pool, 8 * BLOCK as u64)
            .unwrap()
            .iter()
            .all(|&b| b == 0x5A)
    );
    let state = fx.p.range_state(&f, 0, 16 * BLOCK as u64).unwrap();
    let valid = [Tri::Yes, Tri::Unknown][usize::from(test_fs() == "refs-2022")];
    assert_eq!(state.valid_data, valid);
}

#[test]
fn test_unlink_is_posix_and_open_handles_survive() {
    if skipped(
        &["refs-2022", "exfat"],
        "a deleted name stays until its last handle closes",
    ) {
        return;
    }
    let fx = fixture("unlink");
    let f = fx.p.create_file(&fx.dir, &name("i.sio")).unwrap();
    fx.p.allocate(&f, BLOCK as u64).unwrap();
    fx.p.unlink(&fx.dir, &name("i.sio")).unwrap();
    assert!(!fx.dir.used_legacy_delete());
    assert_eq!(
        fx.p.open_file(&fx.dir, &name("i.sio"), FileMode::ReadOnly)
            .map(|_| ())
            .unwrap_err()
            .code,
        ERROR_FILE_NOT_FOUND
    );
    assert_eq!(fx.p.size(&f).unwrap(), BLOCK as u64);
    assert!(fx.p.create_file(&fx.dir, &name("i.sio")).is_ok());
    assert_eq!(
        fx.p.unlink(&fx.dir, &name("missing.sio")).unwrap_err().code,
        ERROR_FILE_NOT_FOUND
    );
}

#[test]
fn test_reparse_points_are_refused() {
    if skipped(&["exfat"], "no junctions") {
        return;
    }
    let fx = fixture("reparse");
    let target = fx.path.join("real");
    std::fs::create_dir(&target).unwrap();
    let link = fx.path.join("junction");
    let status = std::process::Command::new("cmd")
        .args([
            "/c",
            "mklink",
            "/J",
            &link.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "mklink /J failed: {}",
        String::from_utf16_lossy(
            &status
                .stdout
                .iter()
                .map(|&b| u16::from(b))
                .collect::<Vec<_>>()
        )
    );
    assert_eq!(
        fx.p.open_dir(&link, false).map(|_| ()).unwrap_err().code,
        ERROR_CANT_ACCESS_FILE
    );
    assert!(fx.p.open_dir(&target, false).is_ok());
    // A directory where a file is expected is refused too (CreateFileW
    // itself denies a directory opened without backup semantics).
    let d = fx.p.open_dir(&fx.path, false).unwrap();
    let code =
        fx.p.open_file(&d, &name("real"), FileMode::ReadOnly)
            .map(|_| ())
            .unwrap_err()
            .code;
    assert!(
        code == ERROR_ACCESS_DENIED || code == ERROR_CANT_ACCESS_FILE,
        "{code}"
    );
    // File symlinks need a privilege; when one can be made, it is refused.
    let file = fx.path.join("plain.sio");
    std::fs::write(&file, b"x").unwrap();
    if std::os::windows::fs::symlink_file(&file, fx.path.join("sym.sio")).is_ok() {
        assert_eq!(
            fx.p.open_file(&d, &name("sym.sio"), FileMode::ReadOnly)
                .map(|_| ())
                .unwrap_err()
                .code,
            ERROR_CANT_ACCESS_FILE
        );
    }
}

#[test]
fn test_dropping_a_queue_with_operations_in_flight_returns_every_buffer() {
    let fx = fixture("drop");
    let f = fx.p.create_file(&fx.dir, &name("j.sio")).unwrap();
    fx.p.allocate(&f, 64 * BLOCK as u64).unwrap();
    let total: usize = fx.pool.occupancy().iter().map(|c| c.1).sum();
    {
        let mut q = fx.p.queue(QueueConfig::default().with_depth(16)).unwrap();
        for i in 0..16u64 {
            let buf = fx.pool.take(BLOCK).unwrap();
            q.submit(
                IoOp::Write {
                    file: &f,
                    offset: i * BLOCK as u64,
                    buf,
                    dsync: false,
                },
                i,
            )
            .unwrap();
        }
        assert_eq!(q.in_flight(), 16);
    }
    let after: usize = fx.pool.occupancy().iter().map(|c| c.1).sum();
    assert_eq!(after, total);
    // The file is still usable afterwards.
    let mut q = fx.p.queue(QueueConfig::default()).unwrap();
    assert_eq!(write_block(&mut q, &f, &fx.pool, 0, 1, true), Ok(BLOCK));
}

#[test]
fn test_two_queues_share_one_file() {
    let fx = fixture("twoqueues");
    let f = fx.p.create_file(&fx.dir, &name("k.sio")).unwrap();
    fx.p.allocate(&f, 4 * BLOCK as u64).unwrap();
    let mut a = fx.p.queue(QueueConfig::default()).unwrap();
    let mut b = fx.p.queue(QueueConfig::default()).unwrap();
    assert_eq!(write_block(&mut a, &f, &fx.pool, 0, 0x11, false), Ok(BLOCK));
    assert_eq!(
        write_block(&mut b, &f, &fx.pool, BLOCK as u64, 0x22, true),
        Ok(BLOCK)
    );
    assert!(
        read_block(&mut b, &f, &fx.pool, 0)
            .unwrap()
            .iter()
            .all(|&x| x == 0x11)
    );
    assert!(
        read_block(&mut a, &f, &fx.pool, BLOCK as u64)
            .unwrap()
            .iter()
            .all(|&x| x == 0x22)
    );
    assert_eq!((a.open_files(), b.open_files()), (1, 1));
    let g = fx.p.create_file(&fx.dir, &name("l.sio")).unwrap();
    fx.p.allocate(&g, BLOCK as u64).unwrap();
    assert_eq!(write_block(&mut a, &g, &fx.pool, 0, 0x33, false), Ok(BLOCK));
    assert_eq!(a.open_files(), 2);
}

/// A queue keeps no file open that its opener let go: other programs may
/// open it without sharing writes, a removed one's name and blocks go, and
/// the queue's place serves the next file. A write still in the kernel, or
/// with its flush to come, finishes first.
#[test]
fn test_a_queue_lets_a_closed_file_go() {
    use std::os::windows::fs::OpenOptionsExt;
    let fx = fixture("letgo");
    let mut q = fx.p.queue(QueueConfig::default()).unwrap();
    let mut other = fx.p.queue(QueueConfig::default()).unwrap();
    let alone = |n: &str| {
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(fx.path.join(n))
    };
    // More files than a queue knows at once.
    for i in 0..70 {
        let n = format!("f{i}.sio");
        let f = fx.p.create_file(&fx.dir, &name(&n)).unwrap();
        fx.p.allocate(&f, BLOCK as u64).unwrap();
        for q in [&mut q, &mut other] {
            assert_eq!(write_block(q, &f, &fx.pool, 0, 1, i % 2 == 0), Ok(BLOCK));
            assert_eq!(q.open_files(), 1, "{n}");
        }
        assert!(alone(&n).is_err(), "{n}: open here for writing");
        drop(f);
        assert_eq!((q.open_files(), other.open_files()), (0, 0), "{n}");
        drop(alone(&n).unwrap());
    }
    // Closed with writes in the kernel: overwrites, which NTFS leaves
    // pending (a write past the valid data length may finish inside its
    // submit).
    let mut pending = 0;
    for i in 0..200u64 {
        // A name of its own: a scanner may hold the last round's file.
        let w = format!("w{i}.sio");
        let f = fx.p.create_file(&fx.dir, &name(&w)).unwrap();
        fx.p.allocate(&f, 4 * BLOCK as u64).unwrap();
        for at in 0..4 {
            let at = at * BLOCK as u64;
            assert_eq!(
                write_block(&mut other, &f, &fx.pool, at, 0xEE, false),
                Ok(BLOCK)
            );
        }
        for at in 0..4 {
            let mut buf = fx.pool.take(BLOCK).unwrap();
            buf.as_mut_slice().fill(i as u8);
            let op = IoOp::Write {
                file: &f,
                offset: at * BLOCK as u64,
                buf,
                dsync: at % 2 == 1,
            };
            q.submit(op, at).unwrap();
        }
        drop(f);
        pending += usize::from(q.kernel_pending() > 0);
        let mut out = CompletionBuf::with_capacity(4);
        while q.in_flight() > 0 {
            q.wait(1, &mut out).unwrap();
            for c in out.drain() {
                assert_eq!(c.result, Ok(BLOCK));
            }
        }
        assert_eq!(q.open_files(), 0);
        let seen = std::fs::read(fx.path.join(&w)).unwrap();
        assert!(seen[..4 * BLOCK].iter().all(|b| *b == i as u8));
        let _cleanup = fx.p.unlink(&fx.dir, &name(&w));
    }
    assert!(pending > 0, "no file was closed with a write in the kernel");
    // The queue gone first: the file keeps none of its handles.
    let f = fx.p.create_file(&fx.dir, &name("q.sio")).unwrap();
    fx.p.allocate(&f, BLOCK as u64).unwrap();
    assert_eq!(write_block(&mut q, &f, &fx.pool, 0, 1, false), Ok(BLOCK));
    drop(q);
    assert_eq!(write_block(&mut other, &f, &fx.pool, 0, 2, true), Ok(BLOCK));
    assert_eq!(other.open_files(), 1);
}

#[test]
fn test_misaligned_write_fails_as_a_completion_not_a_rejection() {
    let fx = fixture("misaligned");
    let f = fx.p.create_file(&fx.dir, &name("m.sio")).unwrap();
    fx.p.allocate(&f, 4 * BLOCK as u64).unwrap();
    let mut q = fx.p.queue(QueueConfig::default()).unwrap();
    let mut buf = fx.pool.take(BLOCK).unwrap();
    assert!(buf.set_len(100));
    q.submit(
        IoOp::Write {
            file: &f,
            offset: 0,
            buf,
            dsync: false,
        },
        7,
    )
    .unwrap();
    let c = one(&mut q);
    assert_eq!(c.tag, 7);
    assert!(c.buf.is_some());
    assert!(c.result.is_err(), "{:?}", c.result);
    assert_eq!(q.in_flight(), 0);
}

#[test]
fn test_set_len_truncates_and_extends_with_zeros() {
    let fx = fixture("set-len");
    let f = fx.p.create_file(&fx.dir, &name("s.sio")).unwrap();
    fx.p.allocate(&f, 2 * BLOCK as u64).unwrap();
    let mut q = fx.p.queue(QueueConfig::default().with_depth(4)).unwrap();
    assert_eq!(write_block(&mut q, &f, &fx.pool, 0, 0x5A, false), Ok(BLOCK));
    // Shrink to a length that is not a block multiple: direct reads still
    // transfer whole blocks and stop at the end of file.
    fx.p.set_len(&f, 100).unwrap();
    assert_eq!(fx.p.size(&f).unwrap(), 100);
    let got = read_block(&mut q, &f, &fx.pool, 0).unwrap();
    assert_eq!(got.len(), 100);
    assert!(got.iter().all(|&b| b == 0x5A));
    // Extend: the new bytes read as zero.
    fx.p.set_len(&f, 10_000).unwrap();
    assert_eq!(fx.p.size(&f).unwrap(), 10_000);
    let got = read_block(&mut q, &f, &fx.pool, 0).unwrap();
    assert!(got[..100].iter().all(|&b| b == 0x5A));
    assert!(got[100..].iter().all(|&b| b == 0));
    fx.p.flush_all(&f).unwrap();
    let ro =
        fx.p.open_file(&fx.dir, &name("s.sio"), FileMode::ReadOnly)
            .unwrap();
    assert!(
        fx.p.set_len(&ro, 0).is_err(),
        "read-only handles cannot resize"
    );
}

/// Wakes sent to an idle queue collapse into one packet, which one wait
/// spends: afterwards a wait for every write in flight returns once, with
/// all of them; a wake while writes are in flight never counts as a
/// completion, and every write still completes exactly once.
#[test]
fn test_idle_wakes_do_not_pile_up_and_never_count_as_completions() {
    use store_io_platform::Wake;
    let fx = fixture("wake");
    let f = fx.p.create_file(&fx.dir, &name("w.sio")).unwrap();
    fx.p.allocate(&f, 1 << 20).unwrap();
    let mut q = fx.p.queue(QueueConfig::default().with_depth(16)).unwrap();
    let w = q.waker();
    std::thread::spawn(move || {
        for _ in 0..1000 {
            w.wake();
        }
    })
    .join()
    .unwrap();
    let mut out = CompletionBuf::with_capacity(16);
    assert_eq!(q.wait(1, &mut out).unwrap(), 0);
    let submit = |q: &mut WinQueue, round: u64| {
        for i in 0..8u64 {
            let mut b = fx.pool.take(BLOCK).unwrap();
            b.as_mut_slice().fill((round * 8 + i) as u8);
            q.submit(
                IoOp::Write {
                    file: &f,
                    offset: i * BLOCK as u64,
                    buf: b,
                    dsync: false,
                },
                i,
            )
            .unwrap();
        }
    };
    // No stale wake left: one wait gathers all eight.
    submit(&mut q, 0);
    assert_eq!(
        q.wait(8, &mut out).unwrap(),
        8,
        "a stale wake cut the wait short"
    );
    let mut tags: Vec<u64> = out.drain().map(|c| c.tag).collect();
    tags.sort_unstable();
    assert_eq!(tags, (0..8).collect::<Vec<_>>());
    // A wake with writes in flight: never a completion, each write once.
    submit(&mut q, 1);
    q.waker().wake();
    let mut got = Vec::new();
    let mut waits = 0;
    while got.len() < 8 {
        waits += 1;
        assert!(waits <= 9, "completions never arrived after a wake");
        let _added = q.wait(8 - got.len(), &mut out).unwrap();
        got.extend(out.drain().map(|c| c.tag));
    }
    got.sort_unstable();
    assert_eq!(got, (0..8).collect::<Vec<_>>());
    assert_eq!(q.in_flight(), 0);
    assert_eq!(q.reap(&mut out), 0);
}

/// `allocate_range` inside a plain (not sparse) file succeeds and changes
/// nothing; past the end it is refused; a file a deallocation made sparse
/// may hold holes NTFS allocates only by writing: refused as unsupported.
#[test]
fn test_allocate_range_inside_a_plain_file_and_not_a_sparse_one() {
    if skipped(&["exfat"], "no such call") {
        return;
    }
    const ERROR_NOT_SUPPORTED: i32 = 50;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    let fx = fixture("arange");
    let f = fx.p.create_file(&fx.dir, &name("a.sio")).unwrap();
    fx.p.allocate(&f, 1 << 20).unwrap();
    let mut q = fx.p.queue(QueueConfig::default()).unwrap();
    for i in 0..16u64 {
        assert_eq!(
            write_block(&mut q, &f, &fx.pool, i * BLOCK as u64, 0xAA, false),
            Ok(BLOCK)
        );
    }
    fx.p.flush_all(&f).unwrap();
    fx.p.allocate_range(&f, 0, 1 << 20).unwrap();
    assert_eq!(fx.p.size(&f).unwrap(), 1 << 20);
    assert!(
        read_block(&mut q, &f, &fx.pool, 0)
            .unwrap()
            .iter()
            .all(|&b| b == 0xAA)
    );
    assert_eq!(
        fx.p.allocate_range(&f, (1 << 20) - BLOCK as u64, 2 * BLOCK as u64)
            .unwrap_err()
            .code,
        ERROR_INVALID_PARAMETER
    );
    let ro =
        fx.p.open_file(&fx.dir, &name("a.sio"), FileMode::ReadOnly)
            .unwrap();
    assert_eq!(
        fx.p.allocate_range(&ro, 0, BLOCK as u64).unwrap_err().code,
        ERROR_ACCESS_DENIED
    );
    fx.p.release_range(&f, 0, 8 * BLOCK as u64, ReleaseHow::Deallocate)
        .unwrap();
    assert_eq!(
        fx.p.allocate_range(&f, 0, 8 * BLOCK as u64)
            .unwrap_err()
            .code,
        ERROR_NOT_SUPPORTED
    );
    assert_eq!(fx.p.size(&f).unwrap(), 1 << 20);
}
