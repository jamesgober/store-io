//! The simulator's shared blocks (PLANNING R5.7): a range clone, a write
//! into a shared range, unshare, and what a crash keeps of each.

// Test setup unwraps (a failure is the test failing) and drops drained
// completion lists whose contents a given test does not inspect.
#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::path::Path;

use store_io_buf::{BufPool, PoolConfig};
use store_io_core::evidence::Tri;
use store_io_platform::{CompletionBuf, FileMode, FileName, IoOp, Platform, Queue, QueueConfig};
use store_io_sim::{
    CrashMode, DeviceKind, FlushFailure, SimConfig, SimFile, SimPlatform, SimQueue,
};

const MIB: u64 = 1 << 20;

fn file_in(p: &SimPlatform, dir: &str, name: &str) -> SimFile {
    let d = p.open_dir(Path::new(dir), true).unwrap();
    let f = p.create_file(&d, &FileName::new(name).unwrap()).unwrap();
    p.allocate(&f, MIB).unwrap();
    p.flush_all(&f).unwrap();
    p.sync_dir(&d).unwrap();
    f
}

fn pool() -> BufPool {
    BufPool::new(&PoolConfig::uniform(4096, 4096, 65536, 16)).unwrap()
}

/// Writes 4 KiB of `byte` at `off` and waits for it.
fn write(q: &mut SimQueue, f: &SimFile, pool: &BufPool, off: u64, byte: u8) -> Result<usize, i32> {
    write_n(q, f, pool, off, 4096, byte, false)
}

/// Writes `len` bytes of `byte` at `off` and waits for it.
fn write_n(
    q: &mut SimQueue,
    f: &SimFile,
    pool: &BufPool,
    off: u64,
    len: usize,
    byte: u8,
    dsync: bool,
) -> Result<usize, i32> {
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
    .unwrap();
    let mut out = CompletionBuf::with_capacity(4);
    q.wait(1, &mut out).unwrap();
    out.drain().next().unwrap().result.map_err(|e| e.code)
}

fn shares(p: &SimPlatform, f: &SimFile) -> u64 {
    p.with_world(|w| w.shared_bytes_of(f.id(), 0, MIB))
}

fn bytes(p: &SimPlatform, f: &SimFile, off: u64, len: u64) -> Vec<u8> {
    p.with_world(|w| w.visible(f.id()).unwrap()[off as usize..(off + len) as usize].to_vec())
}

/// Two files of 1 MiB on one device, `a` holding 16 KiB of 7s at 0, with
/// shared blocks on.
fn two() -> (SimPlatform, SimFile, SimFile, SimQueue, BufPool) {
    let p = SimPlatform::new(SimConfig::volatile(41));
    p.with_world(|w| w.set_shared_blocks(true));
    let a = file_in(&p, "/s", "a");
    let b = file_in(&p, "/s", "b");
    let pool = pool();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    for i in 0..4 {
        write(&mut q, &a, &pool, i * 4096, 7).unwrap();
    }
    p.flush_all(&a).unwrap();
    (p, a, b, q, pool)
}

#[test]
fn test_without_shared_blocks_neither_call_exists() {
    let p = SimPlatform::new(SimConfig::volatile(40));
    let a = file_in(&p, "/s", "a");
    let b = file_in(&p, "/s", "b");
    assert!(p.clone_range(&a, 0, &b, 0, 4096).is_none());
    assert!(p.unshare_range(&a, 0, 4096).is_none());
    assert_eq!(p.range_state(&a, 0, MIB).unwrap().shared_bytes, None);
    assert_eq!(p.range_state(&a, 0, MIB).unwrap().shared, Tri::No);
}

#[test]
fn test_a_clone_shares_the_bytes_and_both_files_report_them() {
    let (p, a, b, _q, _pool) = two();
    p.clone_range(&a, 0, &b, 8192, 16384).unwrap().unwrap();
    assert_eq!(bytes(&p, &b, 8192, 16384), vec![7; 16384]);
    assert_eq!(bytes(&p, &b, 0, 8192), vec![0; 8192]);
    assert_eq!(p.range_state(&a, 0, MIB).unwrap().shared_bytes, Some(16384));
    assert_eq!(p.range_state(&b, 0, MIB).unwrap().shared_bytes, Some(16384));
    assert_eq!(
        p.range_state(&b, 0, 12288).unwrap().shared_bytes,
        Some(4096)
    );
    assert_eq!(p.range_state(&b, 8192, 4096).unwrap().shared, Tri::Yes);
    assert_eq!(p.range_state(&b, 0, 8192).unwrap().shared, Tri::No);
    assert_eq!(p.with_world(|w| w.clones()), 1);
    // The map unreadable: unknown, never "none".
    p.with_world(|w| w.set_shared_map_unreadable(true));
    assert_eq!(p.range_state(&b, 0, 8192).unwrap().shared, Tri::Unknown);
    assert_eq!(p.range_state(&b, 0, MIB).unwrap().shared_bytes, None);
}

#[test]
fn test_a_clone_is_refused_misaligned_outside_a_file_inside_one_file_or_across_devices() {
    let (p, a, b, _q, _pool) = two();
    let code = |r: Option<Result<(), store_io_core::error::OsError>>| r.unwrap().unwrap_err().code;
    assert_eq!(code(p.clone_range(&a, 512, &b, 0, 4096)), 22);
    assert_eq!(code(p.clone_range(&a, 0, &b, 512, 4096)), 22);
    assert_eq!(code(p.clone_range(&a, 0, &b, 0, 4000)), 22);
    assert_eq!(code(p.clone_range(&a, MIB - 4096, &b, 0, 8192)), 22);
    assert_eq!(code(p.clone_range(&a, 0, &b, MIB - 4096, 8192)), 22);
    assert_eq!(code(p.clone_range(&a, 0, &a, 65536, 4096)), 22);
    assert_eq!(shares(&p, &b), 0);

    let p = SimPlatform::new(SimConfig::volatile(42).with_device(DeviceKind::VolatileCache));
    p.with_world(|w| {
        w.set_shared_blocks(true);
        w.place("/other", 1);
    });
    let a = file_in(&p, "/s", "a");
    let c = file_in(&p, "/other", "c");
    assert_eq!(code(p.clone_range(&a, 0, &c, 0, 4096)), 18);
}

#[test]
fn test_a_write_into_a_shared_range_takes_only_that_range_out() {
    let (p, a, b, mut q, pool) = two();
    p.clone_range(&a, 0, &b, 8192, 16384).unwrap().unwrap();
    write(&mut q, &b, &pool, 12288, 9).unwrap();
    assert_eq!(bytes(&p, &b, 12288, 4096), vec![9; 4096]);
    assert_eq!(
        bytes(&p, &a, 4096, 4096),
        vec![7; 4096],
        "the source keeps its bytes"
    );
    assert_eq!(shares(&p, &a), 12288);
    assert_eq!(shares(&p, &b), 12288);
    // The source writing its own side takes the pair out for both.
    write(&mut q, &a, &pool, 0, 3).unwrap();
    assert_eq!(shares(&p, &b), 8192);
    assert_eq!(bytes(&p, &b, 8192, 4096), vec![7; 4096]);
}

#[test]
fn test_a_clone_of_a_shared_range_stays_shared_when_its_source_writes() {
    let (p, a, b, mut q, pool) = two();
    let c = file_in(&p, "/s", "c");
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.clone_range(&b, 0, &c, 0, 16384).unwrap().unwrap();
    for i in 0..4 {
        write(&mut q, &b, &pool, i * 4096, 1).unwrap();
    }
    assert_eq!(shares(&p, &b), 0);
    assert_eq!(shares(&p, &a), 16384, "a and c still name the blocks");
    assert_eq!(shares(&p, &c), 16384);
}

#[test]
fn test_a_crash_before_the_targets_flush_undoes_the_clone() {
    let (p, a, b, _q, _pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.flush_all(&a).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(bytes(&p, &b, 0, 16384), vec![0; 16384]);
    assert_eq!(shares(&p, &a), 0);
    assert_eq!(shares(&p, &b), 0);

    let (p, a, b, _q, _pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.flush_all(&b).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(bytes(&p, &b, 0, 16384), vec![7; 16384]);
    assert_eq!(shares(&p, &b), 16384);
    assert_eq!(shares(&p, &a), 16384);
}

/// `f`'s shared bytes in a copy of the world after a crash.
fn after_crash(p: &SimPlatform, f: &SimFile) -> u64 {
    p.with_world(|w| {
        let mut c = w.clone();
        c.crash(&CrashMode::LoseAll);
        c.shared_bytes_of(f.id(), 0, MIB)
    })
}

#[test]
fn test_unshare_keeps_the_bytes_and_a_crash_before_its_flush_shares_them_again() {
    let (p, a, b, _q, _pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.flush_all(&b).unwrap();
    p.unshare_range(&b, 0, 16384).unwrap().unwrap();
    assert_eq!(shares(&p, &b), 0);
    assert_eq!(shares(&p, &a), 0);
    assert_eq!(bytes(&p, &b, 0, 16384), vec![7; 16384]);
    assert_eq!(p.with_world(|w| w.unshares()), 1);
    assert_eq!(after_crash(&p, &b), 16384);
    // A flush of the other file settles nothing of this one's.
    p.flush_all(&a).unwrap();
    assert_eq!(after_crash(&p, &b), 16384);
    p.flush_all(&b).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(shares(&p, &b), 0);
    assert_eq!(shares(&p, &a), 0);
    assert_eq!(bytes(&p, &b, 0, 16384), vec![7; 16384]);
}

#[test]
fn test_a_full_device_fails_a_write_into_a_shared_range_and_an_unshare() {
    let (p, a, b, mut q, pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    let used = p.with_world(|w| w.allocated_bytes());
    p.with_world(|w| w.faults_mut().capacity = Some(used + 4096));
    assert_eq!(
        write(&mut q, &b, &pool, 65536, 2),
        Ok(4096),
        "not shared: an overwrite"
    );
    write(&mut q, &b, &pool, 0, 2).unwrap();
    assert_eq!(write(&mut q, &b, &pool, 4096, 2), Err(28));
    assert_eq!(bytes(&p, &b, 4096, 4096), vec![7; 4096], "nothing written");
    assert_eq!(shares(&p, &b), 12288);
    assert_eq!(p.unshare_range(&b, 0, 16384).unwrap().unwrap_err().code, 28);
    assert_eq!(shares(&p, &b), 12288);
    p.with_world(|w| w.faults_mut().capacity = None);
    p.unshare_range(&b, 0, 16384).unwrap().unwrap();
    assert_eq!(shares(&p, &b), 0);
}

#[test]
fn test_punching_or_truncating_a_shared_range_takes_it_out() {
    use store_io_platform::ReleaseHow;
    let (p, a, b, _q, _pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.release_range(&b, 0, 4096, ReleaseHow::Deallocate)
        .unwrap();
    assert_eq!(shares(&p, &b), 12288);
    p.release_range(&b, 4096, 4096, ReleaseHow::TrimInPlace)
        .unwrap();
    assert_eq!(shares(&p, &b), 12288, "a trim keeps the blocks");
    p.set_len(&b, 8192).unwrap();
    assert_eq!(shares(&p, &b), 4096);
    assert_eq!(shares(&p, &a), 4096);
}

#[test]
fn test_a_clone_writes_back_the_targets_cached_writes_first() {
    let (p, a, b, mut q, pool) = two();
    write(&mut q, &b, &pool, 0, 5).unwrap();
    write(&mut q, &b, &pool, 32768, 5).unwrap();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.flush_all(&b).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(
        bytes(&p, &b, 0, 16384),
        vec![7; 16384],
        "the clone, not the older write"
    );
    assert_eq!(bytes(&p, &b, 32768, 4096), vec![5; 4096]);
}

#[test]
fn test_a_write_after_a_clone_survives_the_clones_settling() {
    for dsync in [false, true] {
        let (p, a, b, mut q, pool) = two();
        p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
        write_n(&mut q, &b, &pool, 0, 4096, 9, dsync).unwrap();
        p.flush_all(&b).unwrap();
        p.with_world(|w| w.crash(&CrashMode::LoseAll));
        assert_eq!(bytes(&p, &b, 0, 4096), vec![9; 4096], "dsync {dsync}");
        assert_eq!(bytes(&p, &b, 4096, 4096), vec![7; 4096]);
        assert_eq!(shares(&p, &b), 12288);
    }
}

#[test]
fn test_on_a_power_safe_device_a_write_into_a_shared_range_needs_a_flush() {
    let p = SimPlatform::new(SimConfig::power_safe(43));
    p.with_world(|w| w.set_shared_blocks(true));
    let a = file_in(&p, "/s", "a");
    let b = file_in(&p, "/s", "b");
    let pool = pool();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    for i in 0..4 {
        write(&mut q, &a, &pool, i * 4096, 7).unwrap();
    }
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.flush_all(&b).unwrap();
    write(&mut q, &b, &pool, 0, 9).unwrap();
    write(&mut q, &b, &pool, 65536, 9).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(
        bytes(&p, &b, 0, 4096),
        vec![7; 4096],
        "the shared write was not flushed"
    );
    assert_eq!(
        bytes(&p, &b, 65536, 4096),
        vec![9; 4096],
        "an overwrite is durable at once"
    );
    assert_eq!(shares(&p, &b), 16384);
}

#[test]
fn test_a_clone_of_a_range_already_shared_with_its_target_is_refused() {
    let (p, a, b, _q, _pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    let r = p.clone_range(&a, 4096, &b, 65536, 4096).unwrap();
    assert_eq!(r.unwrap_err().code, 22);
    assert_eq!(shares(&p, &b), 16384);
    // Another range of the source is not shared with it yet.
    let c = file_in(&p, "/s", "c");
    p.clone_range(&a, 0, &c, 0, 16384).unwrap().unwrap();
}

#[test]
fn test_a_clone_leaves_both_files_cached_writes_unflushed() {
    let (p, a, b, mut q, pool) = two();
    write(&mut q, &a, &pool, 0, 5).unwrap();
    write(&mut q, &b, &pool, 0, 6).unwrap();
    write_n(&mut q, &b, &pool, 12288, 8192, 6, false).unwrap();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    assert_eq!(
        bytes(&p, &b, 0, 4096),
        vec![5; 4096],
        "the source as it reads"
    );
    assert_eq!(bytes(&p, &b, 16384, 4096), vec![6; 4096]);
    p.with_world(|w| w.crash(&CrashMode::KeepAll));
    assert_eq!(
        bytes(&p, &a, 0, 4096),
        vec![5; 4096],
        "a's write was only cached"
    );
    assert_eq!(
        bytes(&p, &b, 0, 4096),
        vec![0; 4096],
        "superseded by the clone, then undone"
    );
    assert_eq!(bytes(&p, &b, 12288, 4096), vec![0; 4096]);
    assert_eq!(
        bytes(&p, &b, 16384, 4096),
        vec![6; 4096],
        "outside the clone: kept"
    );
    let (p, a, _b, mut q, pool) = two();
    write(&mut q, &a, &pool, 0, 5).unwrap();
    let c = file_in(&p, "/s", "c");
    p.clone_range(&a, 0, &c, 0, 4096).unwrap().unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(
        bytes(&p, &a, 0, 4096),
        vec![7; 4096],
        "a clone flushed nothing"
    );
}

#[test]
fn test_changes_outside_any_shared_range_record_nothing() {
    use store_io_platform::ReleaseHow;
    let (p, a, b, mut q, pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    let before = p.with_world(|w| w.pending_share_changes());
    for _ in 0..100 {
        p.release_range(&b, 65536, 4096, ReleaseHow::Deallocate)
            .unwrap();
        write(&mut q, &b, &pool, 131072, 1).unwrap();
    }
    p.set_len(&b, 512 * 1024).unwrap();
    assert_eq!(p.with_world(|w| w.pending_share_changes()), before);
}

#[test]
fn test_a_settled_write_is_not_undone_by_a_clone_settled_later() {
    let (p, a, b, mut q, pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    for i in 0..4 {
        write(&mut q, &a, &pool, i * 4096, 3).unwrap();
    }
    p.flush_all(&a).unwrap();
    p.flush_all(&b).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(shares(&p, &a), 0);
    assert_eq!(shares(&p, &b), 0);
    assert_eq!(bytes(&p, &a, 0, 4096), vec![3; 4096]);
    assert_eq!(bytes(&p, &b, 0, 4096), vec![7; 4096]);
}

#[test]
fn test_a_short_write_leaves_its_untransferred_rest_shared() {
    let (p, a, b, mut q, pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    let next = p.with_world(|w| w.writes()) + 1;
    p.with_world(|w| w.faults_mut().short_write = Some(next));
    assert_eq!(write_n(&mut q, &b, &pool, 0, 16384, 2, false), Ok(8192));
    assert_eq!(shares(&p, &b), 8192);
    assert_eq!(bytes(&p, &b, 8192, 4096), vec![7; 4096]);
}

/// Clone `a` into `b`, settle it, write 9s into `b`'s first block (cached),
/// clone that block into a new `c` and settle `c`, then settle `b`.
fn written_then_cloned(
    p: &SimPlatform,
    a: &SimFile,
    b: &SimFile,
    q: &mut SimQueue,
    pool: &BufPool,
) -> SimFile {
    p.clone_range(a, 0, b, 0, 16384).unwrap().unwrap();
    p.flush_all(b).unwrap();
    write(q, b, pool, 0, 9).unwrap();
    let c = file_in(p, "/s", "c");
    p.clone_range(b, 0, &c, 0, 4096).unwrap().unwrap();
    p.flush_all(&c).unwrap();
    p.flush_all(b).unwrap();
    c
}

#[test]
fn test_a_settled_write_keeps_a_clone_made_after_it() {
    let (p, a, b, mut q, pool) = two();
    let c = written_then_cloned(&p, &a, &b, &mut q, &pool);
    assert_eq!(shares(&p, &c), 4096);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(shares(&p, &c), 4096, "b and c still name the 9s");
    assert_eq!(bytes(&p, &c, 0, 4096), vec![9; 4096]);
    // Over-reported: c cloned while b's write was not settled, so `a`
    // and c share that block for the model, b's write settled or not.
    assert!(shares(&p, &a) >= 12288);
    // a leaving it, c still shares it with b.
    let (a, c) = (reopen(&p, "a"), reopen(&p, "c"));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write_n(&mut q, &a, &pool, 0, 4096, 3, true).unwrap();
    p.flush_all(&a).unwrap();
    assert_eq!(shares(&p, &c), 4096);
}

#[test]
fn test_a_crash_of_another_device_leaves_the_sharing_alone() {
    let p = SimPlatform::new(SimConfig::volatile(44).with_device(DeviceKind::VolatileCache));
    p.with_world(|w| {
        w.set_shared_blocks(true);
        w.place("/other", 1);
    });
    let a = file_in(&p, "/s", "a");
    let b = file_in(&p, "/s", "b");
    let pool = pool();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    for i in 0..4 {
        write(&mut q, &a, &pool, i * 4096, 7).unwrap();
    }
    p.flush_all(&a).unwrap();
    let c = written_then_cloned(&p, &a, &b, &mut q, &pool);
    let d = file_in(&p, "/s", "d");
    p.clone_range(&a, 4096, &d, 0, 4096).unwrap().unwrap();
    let before = [
        shares(&p, &a),
        shares(&p, &b),
        shares(&p, &c),
        shares(&p, &d),
    ];
    p.with_world(|w| w.crash_device(1, &CrashMode::LoseAll));
    let after = [
        shares(&p, &a),
        shares(&p, &b),
        shares(&p, &c),
        shares(&p, &d),
    ];
    assert_eq!(after, before);
    assert_eq!(shares(&p, &d), 4096, "a clone not yet settled stays");
}

#[test]
fn test_on_a_power_safe_device_a_write_after_an_unsettled_change_needs_a_flush() {
    let p = SimPlatform::new(SimConfig::power_safe(45));
    p.with_world(|w| w.set_shared_blocks(true));
    let a = file_in(&p, "/s", "a");
    let b = file_in(&p, "/s", "b");
    let c = file_in(&p, "/s", "c");
    let pool = pool();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    for i in 0..4 {
        write(&mut q, &a, &pool, i * 4096, 7).unwrap();
    }
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.flush_all(&b).unwrap();
    p.unshare_range(&b, 0, 16384).unwrap().unwrap();
    assert_eq!(shares(&p, &b), 0);
    write(&mut q, &b, &pool, 0, 9).unwrap();
    write(&mut q, &b, &pool, 65536, 9).unwrap();
    // A clone not settled: a write into it waits for the flush too.
    p.clone_range(&a, 0, &c, 0, 4096).unwrap().unwrap();
    write(&mut q, &c, &pool, 0, 9).unwrap();
    let e = file_in(&p, "/s", "e");
    p.clone_range(&a, 0, &e, 0, 16384).unwrap().unwrap();
    p.flush_all(&e).unwrap();
    p.unshare_range(&e, 0, 16384).unwrap().unwrap();
    p.flush_all(&e).unwrap();
    write(&mut q, &e, &pool, 0, 9).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(
        bytes(&p, &b, 0, 4096),
        vec![7; 4096],
        "the unshare was not settled"
    );
    assert_eq!(shares(&p, &b), 16384);
    assert_eq!(
        bytes(&p, &b, 65536, 4096),
        vec![9; 4096],
        "outside it: durable at once"
    );
    assert_eq!(
        bytes(&p, &c, 0, 4096),
        vec![0; 4096],
        "the clone was not settled"
    );
    assert_eq!(shares(&p, &c), 0);
    // Settled, the unshare left a write durable at once.
    assert_eq!(bytes(&p, &e, 0, 4096), vec![9; 4096]);
    assert_eq!(shares(&p, &e), 0);
}

#[test]
fn test_a_durable_write_takes_its_range_out_of_a_clone_not_yet_settled() {
    let (p, a, b, mut q, pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    write_n(&mut q, &a, &pool, 0, 4096, 9, true).unwrap();
    p.flush_all(&b).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(shares(&p, &b), 12288);
    assert_eq!(bytes(&p, &a, 0, 4096), vec![9; 4096]);
    assert_eq!(bytes(&p, &b, 0, 4096), vec![7; 4096]);
}

#[test]
fn test_a_truncation_inside_a_clone_keeps_the_rest_of_it() {
    let (p, a, b, _q, _pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.set_len(&b, 8192).unwrap();
    p.flush_all(&b).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(bytes(&p, &b, 0, 8192), vec![7; 8192]);
    assert_eq!(shares(&p, &b), 8192);
}

#[test]
fn test_a_write_lost_by_a_failed_flush_reverts_to_the_clones_bytes() {
    let (p, a, b, mut q, pool) = two();
    p.with_world(|w| w.faults_mut().flush_failure = FlushFailure::Drop);
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    // Durable at once: it stays under the lost write.
    write_n(&mut q, &b, &pool, 4096, 4096, 9, true).unwrap();
    write(&mut q, &b, &pool, 0, 5).unwrap();
    write(&mut q, &b, &pool, 4096, 5).unwrap();
    p.with_world(|w| {
        let next = w.flushes() + 1;
        w.faults_mut().fail_flush = Some(next);
    });
    assert!(p.flush_all(&b).is_err());
    assert_eq!(
        bytes(&p, &b, 0, 4096),
        vec![7; 4096],
        "the clone's, not media's"
    );
    assert_eq!(
        bytes(&p, &b, 4096, 4096),
        vec![9; 4096],
        "the durable write's"
    );
    p.flush_all(&b).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(bytes(&p, &b, 0, 4096), vec![7; 4096]);
    assert_eq!(bytes(&p, &b, 4096, 4096), vec![9; 4096]);
    assert!(shares(&p, &b) >= 8192);
}

/// `name` in `/s` opened again, after a crash.
fn reopen(p: &SimPlatform, name: &str) -> SimFile {
    let d = p.open_dir(Path::new("/s"), false).unwrap();
    p.open_file(&d, &FileName::new(name).unwrap(), FileMode::ReadWrite)
        .unwrap()
}

#[test]
fn test_a_clone_while_a_break_is_unsettled_shares_with_what_a_crash_restores() {
    // b's write not settled; settled after c's clone; settled before it.
    for order in 0..3 {
        let settle_b = order > 0;
        let (p, a, b, mut q, pool) = two();
        p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
        p.flush_all(&b).unwrap();
        write(&mut q, &b, &pool, 0, 9).unwrap();
        let c = file_in(&p, "/s", "c");
        p.clone_range(&a, 0, &c, 0, 4096).unwrap().unwrap();
        if order == 2 {
            p.flush_all(&b).unwrap();
        }
        p.flush_all(&c).unwrap();
        if order == 1 {
            p.flush_all(&b).unwrap();
        }
        p.with_world(|w| w.crash(&CrashMode::LoseAll));
        // b's write undone, a, b and c name one block: a leaving it leaves
        // b and c sharing it. Settled, b's write took b out.
        let (a, b, c) = (reopen(&p, "a"), reopen(&p, "b"), reopen(&p, "c"));
        let mut q = p.queue(QueueConfig::default()).unwrap();
        write_n(&mut q, &a, &pool, 0, 4096, 3, true).unwrap();
        p.flush_all(&a).unwrap();
        let shared = |f: &SimFile| p.with_world(|w| w.shared_bytes_of(f.id(), 0, 4096));
        let n = if settle_b { 0 } else { 4096 };
        assert_eq!((shared(&b), shared(&c)), (n, n), "order {order}");
        let by = if settle_b { 9 } else { 7 };
        assert_eq!(bytes(&p, &b, 0, 4096), vec![by; 4096]);
        assert_eq!(bytes(&p, &c, 0, 4096), vec![7; 4096]);
    }
}

#[test]
fn test_a_write_where_the_other_file_broke_the_sharing_unsettled_still_breaks_it() {
    for dsync in [false, true] {
        let p = SimPlatform::new(SimConfig::power_safe(46));
        p.with_world(|w| w.set_shared_blocks(true));
        let a = file_in(&p, "/s", "a");
        let b = file_in(&p, "/s", "b");
        let pool = pool();
        let mut q = p.queue(QueueConfig::default()).unwrap();
        for i in 0..4 {
            write(&mut q, &a, &pool, i * 4096, 7).unwrap();
        }
        p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
        p.flush_all(&b).unwrap();
        write(&mut q, &b, &pool, 0, 9).unwrap();
        write_n(&mut q, &a, &pool, 0, 4096, 5, dsync).unwrap();
        p.with_world(|w| w.crash(&CrashMode::LoseAll));
        if dsync {
            assert_eq!(bytes(&p, &a, 0, 4096), vec![5; 4096]);
            assert_eq!(
                shares(&p, &a),
                12288,
                "a dsync write leaves the sharing for good"
            );
        } else {
            assert_eq!(bytes(&p, &a, 0, 4096), vec![7; 4096], "not durable at once");
            assert_eq!(shares(&p, &a), 16384);
        }
        assert_eq!(bytes(&p, &b, 0, 4096), vec![7; 4096]);
    }
}

#[test]
fn test_a_data_flush_into_a_clone_not_settled_is_what_a_lost_write_reverts_to() {
    let (p, a, b, mut q, pool) = two();
    p.with_world(|w| w.faults_mut().flush_failure = FlushFailure::Drop);
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    write(&mut q, &b, &pool, 0, 2).unwrap();
    let mut out = CompletionBuf::with_capacity(4);
    q.submit(IoOp::FlushData { file: &b }, 1).unwrap();
    q.wait(1, &mut out).unwrap();
    assert!(out.drain().next().unwrap().result.is_ok());
    write(&mut q, &b, &pool, 0, 3).unwrap();
    p.with_world(|w| {
        let next = w.flushes() + 1;
        w.faults_mut().fail_flush = Some(next);
    });
    q.submit(IoOp::FlushData { file: &b }, 2).unwrap();
    q.wait(1, &mut out).unwrap();
    assert!(out.drain().next().unwrap().result.is_err());
    assert_eq!(
        bytes(&p, &b, 0, 4096),
        vec![2; 4096],
        "the flushed write, not the clone's"
    );
    p.flush_all(&b).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(bytes(&p, &b, 0, 4096), vec![2; 4096]);
}

#[test]
fn test_a_rewrite_before_the_flush_charges_and_records_once() {
    for settle_clone in [false, true] {
        let (p, a, b, mut q, pool) = two();
        p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
        if settle_clone {
            p.flush_all(&b).unwrap();
        }
        let used = p.with_world(|w| w.allocated_bytes());
        p.with_world(|w| w.faults_mut().capacity = Some(used + 4096));
        write(&mut q, &b, &pool, 0, 2).unwrap();
        let pending = p.with_world(|w| w.pending_share_changes());
        for byte in 3..20 {
            assert_eq!(
                write(&mut q, &b, &pool, 0, byte),
                Ok(4096),
                "settled {settle_clone}"
            );
        }
        assert_eq!(p.with_world(|w| w.allocated_bytes()), used + 4096);
        assert_eq!(p.with_world(|w| w.pending_share_changes()), pending);
        // The other side, its pair only on media now: in place, no charge.
        assert_eq!(write(&mut q, &a, &pool, 0, 4), Ok(4096));
        assert_eq!(
            write(&mut q, &b, &pool, 4096, 4),
            Err(28),
            "a shared block: space first"
        );
    }
}

#[test]
fn test_a_target_keeps_a_third_files_sharing_its_own_earlier_break_does_not_cut() {
    let (p, a, b, mut q, pool) = two();
    let c = file_in(&p, "/s", "c");
    let d = file_in(&p, "/s", "d");
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.flush_all(&b).unwrap();
    p.clone_range(&d, 0, &c, 0, 16384).unwrap().unwrap();
    p.flush_all(&c).unwrap();
    write_n(&mut q, &b, &pool, 0, 16384, 9, false).unwrap();
    // c's own break (the clone's) comes before its side of (b, c).
    p.clone_range(&a, 0, &c, 0, 16384).unwrap().unwrap();
    p.flush_all(&c).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let a = reopen(&p, "a");
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write_n(&mut q, &a, &pool, 0, 16384, 3, true).unwrap();
    p.flush_all(&a).unwrap();
    assert_eq!(shares(&p, &b), 16384, "b's write undone: b and c share");
    assert_eq!(shares(&p, &c), 16384);
}

#[test]
fn test_a_rewrite_after_a_clone_settled_since_its_break_breaks_again() {
    let (p, a, b, mut q, pool) = two();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.flush_all(&b).unwrap();
    write_n(&mut q, &a, &pool, 0, 16384, 2, false).unwrap();
    let c = file_in(&p, "/s", "c");
    p.clone_range(&a, 0, &c, 0, 16384).unwrap().unwrap();
    p.flush_all(&c).unwrap();
    write_n(&mut q, &a, &pool, 0, 16384, 3, false).unwrap();
    p.flush_all(&a).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(shares(&p, &a), 0);
    assert_eq!(bytes(&p, &a, 0, 4096), vec![3; 4096]);
    assert_eq!(bytes(&p, &c, 0, 4096), vec![2; 4096]);
}

#[test]
fn test_a_crash_of_the_sharing_files_device_restores_the_durable_pairs() {
    let p = SimPlatform::new(SimConfig::volatile(47).with_device(DeviceKind::VolatileCache));
    p.with_world(|w| {
        w.set_shared_blocks(true);
        w.place("/other", 1);
    });
    let a = file_in(&p, "/s", "a");
    let b = file_in(&p, "/s", "b");
    let pool = pool();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    for i in 0..4 {
        write(&mut q, &a, &pool, i * 4096, 7).unwrap();
    }
    p.flush_all(&a).unwrap();
    p.clone_range(&a, 0, &b, 0, 16384).unwrap().unwrap();
    p.flush_all(&b).unwrap();
    p.unshare_range(&b, 0, 16384).unwrap().unwrap();
    assert_eq!(shares(&p, &b), 0);
    p.with_world(|w| w.crash_device(0, &CrashMode::LoseAll));
    assert_eq!(shares(&p, &b), 16384, "the unshare was not settled");
    assert_eq!(p.with_world(|w| w.pending_share_changes()), 0);
}
