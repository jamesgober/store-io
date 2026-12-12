//! The simulator's own semantics: what is durable when, and what a crash keeps.

// Test setup unwraps (a failure is the test failing) and drops drained
// completion lists whose contents a given test does not inspect.
#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use store_io_buf::{BufPool, PoolConfig};
use store_io_core::error::OsError;
use store_io_platform::{
    CompletionBuf, FileMode, FileName, IoOp, Performed, Platform, Queue, QueueConfig, RawResult,
};
use store_io_sim::{
    CrashMode, FaultPlan, FlushFailure, SimConfig, SimDir, SimFile, SimPlatform, SimQueue,
};

fn setup(cfg: SimConfig) -> (SimPlatform, SimDir, SimFile, BufPool) {
    let p = SimPlatform::new(cfg);
    let dir = p.open_dir(Path::new("/s"), true).unwrap();
    let file = p.create_file(&dir, &FileName::new("f").unwrap()).unwrap();
    p.allocate(&file, 1 << 20).unwrap();
    p.flush_all(&file).unwrap();
    p.sync_dir(&dir).unwrap();
    let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 65536, 16)).unwrap();
    (p, dir, file, pool)
}

fn write(q: &mut SimQueue, f: &SimFile, pool: &BufPool, off: u64, byte: u8, dsync: bool) {
    let mut b = pool.take(4096).unwrap();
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
}

fn drain(q: &mut SimQueue) -> Vec<(u64, Result<usize, OsError>)> {
    let mut out = CompletionBuf::with_capacity(64);
    let n = q.in_flight();
    q.wait(n, &mut out).unwrap();
    out.drain().map(|c| (c.tag, c.result)).collect()
}

fn dir() -> PathBuf {
    PathBuf::from("/s")
}

fn media(p: &SimPlatform) -> Vec<u8> {
    p.with_world(|w| w.media_of(&dir(), "f").map(<[u8]>::to_vec))
        .unwrap()
}

#[test]
fn test_volatile_write_is_lost_without_flush_and_kept_after() {
    let (p, _d, f, pool) = setup(SimConfig::volatile(1));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &f, &pool, 0, 0xAA, false);
    drain(&mut q);
    let mut lost = p.with_world(|w| w.clone());
    lost.crash(&CrashMode::LoseAll);
    assert_eq!(lost.media_of(&dir(), "f").unwrap()[0], 0);

    q.submit(IoOp::FlushData { file: &f }, 99).unwrap();
    drain(&mut q);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(media(&p)[0], 0xAA);
}

#[test]
fn test_flush_covers_only_writes_completed_before_its_submission() {
    let (p, _d, f, pool) = setup(SimConfig::volatile(2));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    // The flush is submitted while the write is still in flight: no coverage.
    write(&mut q, &f, &pool, 0, 0x11, false);
    q.submit(IoOp::FlushData { file: &f }, 1).unwrap();
    drain(&mut q);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(
        media(&p)[0],
        0,
        "a flush submitted before the write completed covered it"
    );
}

#[test]
fn test_dsync_and_power_safe_writes_are_durable_at_completion() {
    let (p, _d, f, pool) = setup(SimConfig::volatile(3));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &f, &pool, 0, 0x22, true);
    drain(&mut q);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(media(&p)[0], 0x22);

    let (p, _d, f, pool) = setup(SimConfig::power_safe(3));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &f, &pool, 4096, 0x33, false);
    drain(&mut q);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(media(&p)[4096], 0x33);
}

#[test]
fn test_directory_entries_need_a_directory_sync() {
    let p = SimPlatform::new(SimConfig::volatile(4));
    let d = p.open_dir(Path::new("/d"), true).unwrap();
    let f = p.create_file(&d, &FileName::new("x").unwrap()).unwrap();
    p.flush_all(&f).unwrap();
    p.with_world(|w| w.crash(&CrashMode::KeepAll));
    assert!(
        p.open_file(&d, &FileName::new("x").unwrap(), FileMode::ReadOnly)
            .is_err()
    );
}

#[test]
fn test_crash_invalidates_handles_and_locks() {
    let (p, _d, f, pool) = setup(SimConfig::volatile(5));
    let lock = p.lock_exclusive(&f).unwrap();
    assert!(p.lock_exclusive(&f).is_err());
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    let b = pool.take(4096).unwrap();
    assert!(
        q.submit(
            IoOp::Write {
                file: &f,
                offset: 0,
                buf: b,
                dsync: false
            },
            0
        )
        .is_err()
    );
    drop(lock);
}

#[test]
fn test_failed_flush_with_drop_loses_writes_and_the_next_flush_succeeds_falsely() {
    let mut cfg = SimConfig::volatile(6);
    // Flush 1 is setup's flush_all; flush 2 fails and drops the cache.
    cfg.faults = FaultPlan {
        fail_flush: Some(2),
        flush_failure: FlushFailure::Drop,
        ..FaultPlan::default()
    };
    let (p, _d, f, pool) = setup(cfg);
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &f, &pool, 0, 0x44, false);
    drain(&mut q);
    q.submit(IoOp::FlushData { file: &f }, 1).unwrap();
    assert!(drain(&mut q)[0].1.is_err());
    q.submit(IoOp::FlushData { file: &f }, 2).unwrap();
    assert!(
        drain(&mut q)[0].1.is_ok(),
        "the fsyncgate trap: a later flush succeeds"
    );
    p.with_world(|w| w.crash(&CrashMode::KeepAll));
    assert_eq!(media(&p)[0], 0, "the dropped write must not reappear");
}

#[test]
fn test_lying_flush_persists_nothing() {
    let mut cfg = SimConfig::volatile(9);
    cfg.faults = FaultPlan {
        lying_flush: true,
        ..FaultPlan::default()
    };
    let p = SimPlatform::new(cfg);
    let d = p.open_dir(Path::new("/s"), true).unwrap();
    let f = p.create_file(&d, &FileName::new("f").unwrap()).unwrap();
    p.allocate(&f, 65536).unwrap();
    p.sync_dir(&d).unwrap();
    let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 4096, 4)).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &f, &pool, 0, 0x55, false);
    q.submit(IoOp::FlushData { file: &f }, 1).unwrap();
    drain(&mut q);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert!(
        p.with_world(|w| w.media_of(&dir(), "f").map(<[u8]>::is_empty))
            .unwrap_or(true)
    );
}

#[test]
fn test_subset_crash_enumerates_every_combination() {
    let (p, _d, f, pool) = setup(SimConfig::volatile(7));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    for i in 0..3u8 {
        write(&mut q, &f, &pool, u64::from(i) * 4096, i + 1, false);
    }
    drain(&mut q);
    let base = p.with_world(|w| w.clone());
    let mut seen = BTreeSet::new();
    for mask in 0..8u64 {
        let mut w = base.clone();
        w.crash(&CrashMode::Subset(mask));
        let m = w.media_of(&dir(), "f").unwrap();
        let _added = seen.insert((m[0], m[4096], m[8192]));
    }
    assert_eq!(seen.len(), 8);
}

#[test]
fn test_same_seed_same_trace_with_reordering_and_random_crash() {
    let run = |seed: u64| {
        let mut cfg = SimConfig::volatile(seed);
        cfg.reorder = true;
        let (p, _d, f, pool) = setup(cfg);
        let mut q = p.queue(QueueConfig::default()).unwrap();
        for i in 0..10u8 {
            write(&mut q, &f, &pool, u64::from(i) * 4096, i, false);
        }
        drain(&mut q);
        p.with_world(|w| {
            w.crash(&CrashMode::Random);
            (w.trace_hash(), w.media_of(&dir(), "f").map(<[u8]>::to_vec))
        })
    };
    assert_eq!(run(11), run(11));
    assert_ne!(run(11).0, run(12).0);
}

#[test]
fn test_reordered_completion_returns_every_operation_once() {
    let mut cfg = SimConfig::volatile(13);
    cfg.reorder = true;
    let (p, _d, f, pool) = setup(cfg);
    let mut q = p.queue(QueueConfig::default()).unwrap();
    for i in 0..12u64 {
        write(&mut q, &f, &pool, i * 4096, 1, false);
    }
    let mut tags: Vec<u64> = drain(&mut q).into_iter().map(|(t, _)| t).collect();
    let in_order = tags.windows(2).all(|w| w[0] < w[1]);
    tags.sort_unstable();
    assert_eq!(tags, (0..12).map(|i| i * 4096).collect::<Vec<_>>());
    assert!(!in_order, "seed 13 should reorder at least one completion");
}

#[test]
fn test_targeted_write_faults() {
    let mut cfg = SimConfig::volatile(8);
    cfg.faults = FaultPlan {
        fail_write: Some(1),
        short_write: Some(2),
        lose_write: Some(3),
        ..FaultPlan::default()
    };
    let (p, _d, f, pool) = setup(cfg);
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &f, &pool, 0, 1, true);
    let mut b = pool.take(8192).unwrap();
    b.as_mut_slice().fill(9);
    q.submit(
        IoOp::Write {
            file: &f,
            offset: 8192,
            buf: b,
            dsync: true,
        },
        2,
    )
    .unwrap();
    write(&mut q, &f, &pool, 20480, 3, true);
    let r = drain(&mut q);
    assert!(r[0].1.is_err(), "write 1 fails");
    assert_eq!(r[1].1, Ok(4096), "write 2 is short (half of 8 KiB)");
    assert_eq!(r[2].1, Ok(4096), "write 3 reports success");
    p.with_world(|w| w.crash(&CrashMode::KeepAll));
    assert_eq!(media(&p)[20480], 0, "write 3 was lost");
}

#[test]
fn test_out_of_space_on_allocate() {
    let mut cfg = SimConfig::volatile(10);
    cfg.faults = FaultPlan {
        capacity: Some(1 << 16),
        ..FaultPlan::default()
    };
    let p = SimPlatform::new(cfg);
    let d = p.open_dir(Path::new("/s"), true).unwrap();
    let f = p.create_file(&d, &FileName::new("f").unwrap()).unwrap();
    assert!(p.allocate(&f, 1 << 16).is_ok());
    assert_eq!(p.allocate(&f, 1 << 17).map_err(|e| e.code), Err(28));
}

#[test]
fn test_misaligned_direct_io_completes_with_einval_and_touches_nothing() {
    let (p, _dir, file, pool) = setup(SimConfig::volatile(40));
    let mut q = p
        .queue(QueueConfig {
            depth: 8,
            ..QueueConfig::default()
        })
        .unwrap();
    let before = media(&p);
    let writes_before = p.with_world(|w| w.writes());
    // Misaligned offset, then misaligned length.
    for (tag, offset, len) in [(1u64, 512u64, 4096usize), (2, 0, 1000)] {
        let mut b = pool.take(4096).unwrap();
        assert!(b.set_len(len));
        b.as_mut_slice().fill(0xEE);
        q.submit(
            IoOp::Write {
                file: &file,
                offset,
                buf: b,
                dsync: true,
            },
            tag,
        )
        .unwrap();
    }
    let mut b = pool.take(4096).unwrap();
    assert!(b.set_len(100));
    q.submit(
        IoOp::Read {
            file: &file,
            offset: 0,
            buf: b,
        },
        3,
    )
    .unwrap();
    let done = drain(&mut q);
    assert_eq!(done.len(), 3);
    assert!(done.iter().all(|(_, r)| r.map_err(|e| e.code) == Err(22)));
    assert_eq!(p.with_world(|w| w.writes()), writes_before);
    assert_eq!(media(&p), before);
}

#[test]
fn test_a_read_past_the_end_of_the_file_transfers_nothing() {
    let (p, _dir, file, pool) = setup(SimConfig::volatile(41));
    let mut q = p
        .queue(QueueConfig {
            depth: 2,
            ..QueueConfig::default()
        })
        .unwrap();
    let end = p.size(&file).unwrap();
    q.submit(
        IoOp::Read {
            file: &file,
            offset: end + 8192,
            buf: pool.take(4096).unwrap(),
        },
        9,
    )
    .unwrap();
    let done = drain(&mut q);
    assert_eq!(done, vec![(9, Ok(0))]);
}

/// A deallocated range reads as unwritten (a hole) until written; a trim in
/// place keeps it written; `allocate_range` changes no byte and no size,
/// refuses a range past the end, and fails when the plan says.
#[test]
fn test_holes_read_unwritten_until_written_and_allocate_range_keeps_bytes() {
    use store_io_core::evidence::Tri;
    use store_io_platform::ReleaseHow;
    let (p, _d, f, pool) = setup(SimConfig::volatile(91));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    for i in 0..4u64 {
        write(&mut q, &f, &pool, i * 4096, 1, false);
    }
    drain(&mut q);
    let state = |off: u64, len: u64| p.range_state(&f, off, len).unwrap().unwritten;
    assert_eq!(state(0, 16384), Tri::No);
    p.release_range(&f, 0, 8192, ReleaseHow::Deallocate)
        .unwrap();
    assert_eq!(state(0, 8192), Tri::Yes);
    assert_eq!(state(4096, 4096), Tri::Yes);
    assert_eq!(state(8192, 8192), Tri::No);
    p.release_range(&f, 8192, 4096, ReleaseHow::TrimInPlace)
        .unwrap();
    assert_eq!(state(8192, 4096), Tri::No, "a trim punches no hole");
    p.allocate_range(&f, 0, 16384).unwrap();
    assert_eq!(
        state(0, 8192),
        Tri::Yes,
        "an allocated hole stays unwritten"
    );
    assert_eq!(p.size(&f).unwrap(), 1 << 20);
    write(&mut q, &f, &pool, 0, 2, false);
    drain(&mut q);
    assert_eq!(state(0, 4096), Tri::No, "a write fills the hole");
    assert_eq!(state(4096, 4096), Tri::Yes);
    assert_eq!(
        p.allocate_range(&f, (1 << 20) - 4096, 8192)
            .unwrap_err()
            .code,
        22
    );
    let next = p.with_world(|w| w.range_allocations()) + 1;
    p.with_world(|w| w.faults_mut().fail_allocate_range = Some((next, 28)));
    assert_eq!(p.allocate_range(&f, 0, 4096).unwrap_err().code, 28);
    // Past the end is not written data (the last block written, the rest of
    // the range past the end), nor is a file's growth until it is written;
    // a zero-length query is never unwritten.
    write(&mut q, &f, &pool, (1 << 20) - 4096, 5, false);
    drain(&mut q);
    assert_eq!(state((1 << 20) - 4096, 4096), Tri::No);
    assert_eq!(state((1 << 20) - 4096, 8192), Tri::Yes);
    assert_eq!(state(0, 0), Tri::No);
    p.set_len(&f, 4096).unwrap();
    p.set_len(&f, 8192).unwrap();
    assert_eq!(state(4096, 4096), Tri::Yes, "grown, never written");
    // A write past the end: the gap before it is a hole, the write is not.
    write(&mut q, &f, &pool, 16384, 3, false);
    drain(&mut q);
    assert_eq!(state(8192, 8192), Tri::Yes);
    assert_eq!(state(16384, 4096), Tri::No);
    // A write the device lost is still written to the file system.
    let lost = p.with_world(|w| w.writes()) + 1;
    p.with_world(|w| w.faults_mut().lose_write = Some(lost));
    write(&mut q, &f, &pool, 8192, 4, false);
    drain(&mut q);
    assert_eq!(state(8192, 4096), Tri::No);
}

/// The valid-data model (NTFS): valid data ends where the furthest write
/// ended; a write past it costs the zeroing of the gap; a range reaching
/// past it is reported not valid. Without the model the gap is still
/// counted and every range is valid.
#[test]
fn test_the_valid_data_model() {
    use store_io_core::evidence::Tri;
    for model in [true, false] {
        let (p, _d, f, pool) = setup(SimConfig {
            valid_data_model: model,
            ..SimConfig::volatile(93)
        });
        let mut q = p.queue(QueueConfig::default()).unwrap();
        let valid = |off: u64, len: u64| p.range_state(&f, off, len).unwrap().valid_data;
        let gap = || p.with_world(|w| w.gap_fill_bytes());
        let past = if model { Tri::No } else { Tri::Yes };
        let before = gap();
        write(&mut q, &f, &pool, 0, 1, false);
        drain(&mut q);
        assert_eq!(gap(), before, "a write from the start: no gap");
        assert_eq!(valid(0, 4096), Tri::Yes);
        assert_eq!(valid(4096, 4096), past);
        // Allocation moves nothing.
        p.allocate_range(&f, 0, 16384).unwrap();
        assert_eq!(valid(8192, 4096), past);
        write(&mut q, &f, &pool, 12288, 2, false);
        drain(&mut q);
        assert_eq!(gap(), before + 8192, "the gap zeroed first");
        assert_eq!(valid(0, 16384), Tri::Yes);
        // A write below the valid data costs nothing.
        write(&mut q, &f, &pool, 4096, 3, false);
        drain(&mut q);
        assert_eq!(gap(), before + 8192);
        // A shrink cuts the valid data.
        p.set_len(&f, 8192).unwrap();
        p.set_len(&f, 16384).unwrap();
        assert_eq!(valid(8192, 4096), past);
    }
}

/// A crash takes a file back to its durable length: growth, holes and
/// writes past it are gone, and a later growth over those bytes is new
/// (unwritten until written).
#[test]
fn test_a_crash_drops_holes_past_the_durable_length() {
    use store_io_core::evidence::Tri;
    use store_io_platform::ReleaseHow;
    let (p, _d, f, pool) = setup(SimConfig::volatile(92));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    for i in 0..256u64 {
        write(&mut q, &f, &pool, i * 4096, 1, false);
        drain(&mut q);
    }
    p.flush_all(&f).unwrap();
    // Grown and punched, never flushed: gone at the crash.
    p.allocate(&f, 2 << 20).unwrap();
    for i in 256..512u64 {
        write(&mut q, &f, &pool, i * 4096, 2, false);
        drain(&mut q);
    }
    p.release_range(&f, 1 << 20, 4096, ReleaseHow::Deallocate)
        .unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let d = p.open_dir(&dir(), false).unwrap();
    let f = p
        .open_file(&d, &FileName::new("f").unwrap(), FileMode::ReadWrite)
        .unwrap();
    assert_eq!(p.size(&f).unwrap(), 1 << 20);
    assert_eq!(p.range_state(&f, 0, 1 << 20).unwrap().unwritten, Tri::No);
    // Grown again and written: no hole left from before the crash.
    p.allocate(&f, 2 << 20).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    for i in 256..512u64 {
        write(&mut q, &f, &pool, i * 4096, 3, false);
        drain(&mut q);
    }
    assert_eq!(
        p.range_state(&f, 1 << 20, 1 << 20).unwrap().unwritten,
        Tri::No
    );
}

#[test]
fn test_an_exact_crash_gives_each_cached_write_its_fate() {
    use store_io_sim::Fate;
    let (p, _d, f, pool) = setup(SimConfig::volatile(8));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    // Writes of 3, 1, 1 and 2 blocks, each its own byte, back to back.
    let mut at = 0u64;
    for (byte, blocks) in [(1u8, 3usize), (2, 1), (3, 1), (4, 2)] {
        let mut b = pool.take(blocks * 4096).unwrap();
        b.as_mut_slice().fill(byte);
        q.submit(
            IoOp::Write {
                file: &f,
                offset: at,
                buf: b,
                dsync: false,
            },
            at,
        )
        .unwrap();
        at += blocks as u64 * 4096;
    }
    drain(&mut q);
    let base = p.with_world(|w| w.clone());
    let extents: Vec<(u64, usize)> = base
        .cached_extents()
        .iter()
        .map(|&(_, at, blocks)| (at, blocks))
        .collect();
    assert_eq!(
        extents,
        [(0, 3), (3 * 4096, 1), (4 * 4096, 1), (5 * 4096, 2)]
    );
    let after = |fates: Vec<Fate>| {
        let mut w = base.clone();
        w.crash(&CrashMode::Exact(fates));
        let m = w.media_of(&dir(), "f").unwrap().to_vec();
        (0..7).map(|i| m[i * 4096]).collect::<Vec<u8>>()
    };
    // The first torn after two blocks, the second kept, the third lost,
    // the fourth past the list (lost).
    assert_eq!(
        after(vec![Fate::Torn(2), Fate::Kept, Fate::Lost]),
        [1, 1, 0, 2, 0, 0, 0]
    );
    // A tear longer than the write keeps it whole; a tear of none loses it.
    assert_eq!(
        after(vec![Fate::Torn(0), Fate::Lost, Fate::Kept, Fate::Torn(5)]),
        [0, 0, 0, 0, 3, 4, 4]
    );
}

#[test]
fn test_the_step_probe_runs_before_each_step_that_can_change_a_crash() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use store_io_platform::ReleaseHow;
    let (p, d, f, pool) = setup(SimConfig::volatile(9));
    let steps = Arc::new(AtomicUsize::new(0));
    let s = Arc::clone(&steps);
    p.with_world(|w| {
        w.set_step_probe(Some(Arc::new(move || {
            s.fetch_add(1, Ordering::Relaxed);
            false
        })))
    });
    let mut last = 0;
    let mut stepped = |what: &str, n: usize| {
        let now = steps.load(Ordering::Relaxed);
        assert_eq!(now - last, n, "{what}");
        last = now;
    };
    let name = |s: &str| FileName::new(s).unwrap();
    let _made = p.open_dir(Path::new("/t"), true).unwrap();
    stepped("open_dir creating", 1);
    let g = p.create_file(&d, &name("g")).unwrap();
    stepped("create_file", 1);
    p.rename_noreplace(&d, &name("g"), &name("h"), &g).unwrap();
    stepped("rename_noreplace", 1);
    p.rename_replace(&d, &name("h"), &name("g"), &g).unwrap();
    stepped("rename_replace", 1);
    p.rename_across(&d, &name("g"), &_made, &name("g"), &g)
        .unwrap()
        .unwrap();
    stepped("rename_across", 1);
    p.rename_across(&_made, &name("g"), &d, &name("g"), &g)
        .unwrap()
        .unwrap();
    stepped("rename_across back", 1);
    p.unlink(&d, &name("g")).unwrap();
    stepped("unlink", 1);
    p.sync_dir(&d).unwrap();
    stepped("sync_dir", 1);
    p.allocate(&f, 2 << 20).unwrap();
    stepped("allocate", 1);
    p.set_len(&f, 2 << 20).unwrap();
    stepped("set_len", 1);
    p.release_range(&f, 0, 4096, ReleaseHow::Deallocate)
        .unwrap();
    stepped("release_range", 1);
    p.allocate_range(&f, 0, 4096).unwrap();
    stepped("allocate_range", 1);
    p.flush_all(&f).unwrap();
    stepped("flush_all", 1);
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &f, &pool, 0, 1, false);
    q.submit(IoOp::FlushData { file: &f }, 1).unwrap();
    drain(&mut q);
    stepped("a write and a flush submitted", 2);
    // Nothing else is a step.
    let _f = p.open_file(&d, &name("f"), FileMode::ReadWrite).unwrap();
    let _len = p.size(&f).unwrap();
    let _dir = p.open_dir(&dir(), false).unwrap();
    stepped("opens and a size", 0);
}

#[test]
fn test_settled_metadata_keeps_names_and_lengths_not_data() {
    let (p, d, _f, pool) = setup(SimConfig::volatile(10));
    let name = FileName::new("g").unwrap();
    let g = p.create_file(&d, &name).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &g, &pool, 4096, 7, false);
    drain(&mut q);
    let base = p.with_world(|w| w.clone());
    // Unsettled: the name was never synced, so the file is gone.
    let mut w = base.clone();
    w.crash(&CrashMode::LoseAll);
    assert!(w.media_of(&dir(), "g").is_none());
    // Settled: the name and the length survive, the unflushed bytes read
    // as zeros, or as written when the write is kept.
    let mut w = base.clone();
    w.settle_metadata();
    w.crash(&CrashMode::LoseAll);
    assert_eq!(w.media_of(&dir(), "g").unwrap(), &[0u8; 8192][..]);
    let mut w = base;
    w.settle_metadata();
    w.crash(&CrashMode::KeepAll);
    let m = w.media_of(&dir(), "g").unwrap();
    assert_eq!((m.len(), m[0], m[4096]), (8192, 0, 7));
}

#[test]
fn test_a_durable_length_past_the_media_is_unwritten_after_a_crash() {
    use store_io_core::evidence::Tri;
    let (p, d, _f, pool) = setup(SimConfig::volatile(12));
    let name = FileName::new("g").unwrap();
    let g = p.create_file(&d, &name).unwrap();
    p.sync_dir(&d).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &g, &pool, 0, 1, false);
    write(&mut q, &g, &pool, 4096, 2, false);
    drain(&mut q);
    p.with_world(|w| {
        w.settle_metadata();
        // The first write kept, the second lost: past the first, the file's
        // durable length holds nothing.
        w.crash(&CrashMode::Exact(vec![store_io_sim::Fate::Kept]));
    });
    let d = p.open_dir(&dir(), false).unwrap();
    let g = p.open_file(&d, &name, FileMode::ReadWrite).unwrap();
    assert_eq!(p.size(&g).unwrap(), 8192);
    assert_eq!(p.range_state(&g, 0, 4096).unwrap().unwritten, Tri::No);
    assert_eq!(p.range_state(&g, 4096, 4096).unwrap().unwritten, Tri::Yes);
}

#[test]
fn test_a_step_probe_cuts_the_power() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (p, d, f, pool) = setup(SimConfig::volatile(11));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &f, &pool, 0, 1, false);
    drain(&mut q);
    let steps = Arc::new(AtomicUsize::new(0));
    let s = Arc::clone(&steps);
    // The second step from here cuts the power.
    p.with_world(|w| {
        w.set_step_probe(Some(Arc::new(move || {
            s.fetch_add(1, Ordering::Relaxed) + 1 == 2
        })))
    });
    write(&mut q, &f, &pool, 4096, 2, false);
    assert!(!p.with_world(|w| w.powered_off()));
    // The cut: this step fails, so does every later one, and the write in
    // flight completes with EIO, unapplied.
    let eio = p.flush_all(&f).unwrap_err().code;
    assert!(p.with_world(|w| w.powered_off()));
    assert_eq!(p.sync_dir(&d).unwrap_err().code, eio);
    let mut b = pool.take(4096).unwrap();
    b.as_mut_slice().fill(3);
    let refused = q
        .submit(
            IoOp::Write {
                file: &f,
                offset: 8192,
                buf: b,
                dsync: false,
            },
            8192,
        )
        .unwrap_err();
    assert_eq!(refused.raw.map(|e| e.code), Some(eio));
    // A read and a flush submitted before the cut (as steps 0 and 1 of a
    // second probe would be: the probe counts from here) complete with EIO
    // too, the flush persisting nothing.
    let done = drain(&mut q);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].1.as_ref().err().map(|e| e.code), Some(eio));
    assert_eq!(
        p.with_world(|w| w.cached_extents().len()),
        1,
        "only the first write"
    );
    // The crash keeps what was cached before the cut and turns the power on.
    p.with_world(|w| {
        w.set_step_probe(None);
        w.crash(&CrashMode::KeepAll);
    });
    assert!(!p.with_world(|w| w.powered_off()));
    let m = media(&p);
    assert_eq!((m[0], m[4096], m[8192]), (1, 0, 0));
    let d = p.open_dir(&dir(), false).unwrap();
    let f = p
        .open_file(&d, &FileName::new("f").unwrap(), FileMode::ReadWrite)
        .unwrap();
    p.flush_all(&f).unwrap();
}

#[test]
fn test_a_flush_and_a_read_in_flight_at_the_cut_complete_unapplied() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (p, _d, f, pool) = setup(SimConfig::volatile(13));
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &f, &pool, 0, 1, false);
    drain(&mut q);
    let steps = Arc::new(AtomicUsize::new(0));
    let s = Arc::clone(&steps);
    // The third step from here cuts the power: a flush and a read go in
    // first and are still in flight.
    p.with_world(|w| {
        w.set_step_probe(Some(Arc::new(move || {
            s.fetch_add(1, Ordering::Relaxed) + 1 == 3
        })))
    });
    q.submit(IoOp::FlushData { file: &f }, 1).unwrap();
    let mut b = pool.take(4096).unwrap();
    b.as_mut_slice().fill(9);
    q.submit(
        IoOp::Read {
            file: &f,
            offset: 0,
            buf: b,
        },
        2,
    )
    .unwrap();
    assert!(p.allocate(&f, 2 << 20).is_err(), "the cut");
    let done = drain(&mut q);
    assert_eq!(done.len(), 2);
    assert!(done.iter().all(|(_, r)| r.is_err()), "{done:?}");
    // The flush persisted nothing: the cached write is still cached, and a
    // crash losing it leaves the media as before it.
    assert_eq!(p.with_world(|w| w.cached_extents().len()), 1);
    p.with_world(|w| {
        w.set_step_probe(None);
        w.crash(&CrashMode::LoseAll);
    });
    assert_eq!(media(&p)[0], 0);
}

#[test]
fn test_a_lost_write_below_a_kept_one_is_unwritten_after_a_settled_crash() {
    use store_io_core::evidence::Tri;
    use store_io_sim::Fate::{Kept, Lost, Torn};
    let (p, d, _f, pool) = setup(SimConfig::volatile(14));
    let name = FileName::new("g").unwrap();
    let g = p.create_file(&d, &name).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    // A two-block write at 0, one at 3 blocks.
    let mut b = pool.take(8192).unwrap();
    b.as_mut_slice().fill(1);
    q.submit(
        IoOp::Write {
            file: &g,
            offset: 0,
            buf: b,
            dsync: false,
        },
        0,
    )
    .unwrap();
    write(&mut q, &g, &pool, 3 * 4096, 2, false);
    drain(&mut q);
    let base = p.with_world(|w| w.clone());
    let unwritten = |fates: Vec<store_io_sim::Fate>| {
        p.with_world(|w| {
            *w = base.clone();
            w.settle_metadata();
            w.crash(&CrashMode::Exact(fates));
        });
        let d = p.open_dir(&dir(), false).unwrap();
        let g = p.open_file(&d, &name, FileMode::ReadWrite).unwrap();
        (0..4u64)
            .map(|i| p.range_state(&g, i * 4096, 4096).unwrap().unwritten == Tri::Yes)
            .collect::<Vec<bool>>()
    };
    // The first lost, the second kept: below the kept one, nothing written.
    assert_eq!(unwritten(vec![Lost, Kept]), [true, true, true, false]);
    // The first torn after a block: its lost block, and the gap, unwritten.
    assert_eq!(unwritten(vec![Torn(1), Kept]), [false, true, true, false]);
    assert_eq!(unwritten(vec![Kept, Kept]), [false, false, true, false]);
}

#[test]
fn test_a_killed_process_leaves_its_cache_for_the_next_flush() {
    let (p, d, f, pool) = setup(SimConfig::volatile(15));
    let lock = p.lock_exclusive(&f).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &f, &pool, 0, 4, false);
    drain(&mut q);
    // Frozen by a power cut (its flush refused), then killed, the power
    // back without a crash.
    p.with_world(store_io_sim::World::cut_power);
    assert!(p.flush_all(&f).is_err());
    p.with_world(|w| {
        w.kill();
        w.restore_power();
    });
    assert!(!p.with_world(|w| w.powered_off()));
    // Its handle is dead, its lock released, its write still cached.
    assert!(p.flush_all(&f).is_err());
    drop(lock);
    let f = p
        .open_file(&d, &FileName::new("f").unwrap(), FileMode::ReadWrite)
        .unwrap();
    let _lock = p.lock_exclusive(&f).unwrap();
    assert_eq!(p.with_world(|w| w.cached_extents().len()), 1);
    // Anyone's flush makes it durable.
    p.flush_all(&f).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(media(&p)[0], 4);
}

/// A file `name` in the directory `d` of `p`, allocated and durable.
fn file_in(p: &SimPlatform, d: &str, name: &str) -> SimFile {
    let dir = p.open_dir(Path::new(d), true).unwrap();
    let f = p.create_file(&dir, &FileName::new(name).unwrap()).unwrap();
    p.allocate(&f, 1 << 20).unwrap();
    p.flush_all(&f).unwrap();
    p.sync_dir(&dir).unwrap();
    f
}

fn media_at(p: &SimPlatform, d: &str, name: &str) -> Vec<u8> {
    p.with_world(|w| w.media_of(&PathBuf::from(d), name).map(<[u8]>::to_vec))
        .unwrap()
}

/// A flush makes only its own file's cached writes durable: another file's
/// survive a crash only through its own flush, or with `share_flushes`.
#[test]
fn test_a_flush_makes_only_its_own_files_writes_durable() {
    for share in [false, true] {
        let cfg = SimConfig {
            share_flushes: share,
            ..SimConfig::volatile(16)
        };
        let (p, _d, f, pool) = setup(cfg);
        let g = file_in(&p, "/s", "g");
        let mut q = p.queue(QueueConfig::default()).unwrap();
        write(&mut q, &f, &pool, 0, 1, false);
        write(&mut q, &g, &pool, 0, 2, false);
        drain(&mut q);
        q.submit(IoOp::FlushData { file: &f }, 9).unwrap();
        drain(&mut q);
        let mut crashed = p.with_world(|w| w.clone());
        crashed.crash(&CrashMode::LoseAll);
        assert_eq!(crashed.media_of(&dir(), "f").unwrap()[0], 1);
        let g_kept = crashed.media_of(&dir(), "g").unwrap()[0];
        assert_eq!(g_kept, if share { 2 } else { 0 }, "share {share}");
        // A full flush of the other file is its own, too.
        p.flush_all(&g).unwrap();
        p.with_world(|w| w.crash(&CrashMode::LoseAll));
        assert_eq!(media_at(&p, "/s", "g")[0], 2);
    }
}

/// A placed directory's files live on its device, below it too, each
/// device of its own kind and evidence; a volume number per device and
/// world.
#[test]
fn test_files_live_on_their_directorys_device() {
    let cfg = SimConfig::volatile(17).with_device(store_io_sim::DeviceKind::PowerSafe);
    assert_eq!(cfg.devices(), 2);
    let p = SimPlatform::new(cfg);
    p.with_world(|w| w.place("/b", 1));
    let a = file_in(&p, "/a", "f");
    let b = file_in(&p, "/b/sub", "f");
    p.with_world(|w| {
        assert_eq!(w.device_of(a.id()), 0);
        assert_eq!(w.device_of(b.id()), 1);
    });
    let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 65536, 16)).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &a, &pool, 0, 1, false);
    write(&mut q, &b, &pool, 0, 2, false);
    drain(&mut q);
    // Device 1 is power-safe: its write is durable at completion.
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(media_at(&p, "/a", "f")[0], 0);
    assert_eq!(media_at(&p, "/b/sub", "f")[0], 2);
    let (da, db) = (
        p.open_dir(Path::new("/a"), false).unwrap(),
        p.open_dir(Path::new("/b/sub"), false).unwrap(),
    );
    let name = FileName::new("f").unwrap();
    let (a, b) = (
        p.open_file(&da, &name, FileMode::ReadWrite).unwrap(),
        p.open_file(&db, &name, FileMode::ReadWrite).unwrap(),
    );
    let (ea, eb) = (p.probe(&da, &a).unwrap(), p.probe(&db, &b).unwrap());
    assert_ne!(ea.device.cache_present, eb.device.cache_present);
    let (ia, ib) = (p.file_identity(&a).unwrap(), p.file_identity(&b).unwrap());
    assert_ne!(ia.volume, ib.volume);
    // Another world's device 0 is another volume.
    let q = SimPlatform::new(SimConfig::volatile(17));
    let other = file_in(&q, "/a", "f");
    assert_ne!(q.file_identity(&other).unwrap().volume, ia.volume);
    // Identities are incomplete until a test sets them, per device.
    assert!(!p.device_identity(&db, &b).complete);
    let mut ev = eb.clone();
    ev.device.identity = store_io_core::identity::DeviceIdentity {
        complete: true,
        ..ev.device.identity
    };
    p.with_world(|w| w.set_device_evidence(1, Some(ev)));
    assert!(p.device_identity(&db, &b).complete);
    assert!(!p.device_identity(&da, &a).complete);
}

/// A rename across directories: each directory's entry durable at its own
/// sync (a crash between leaves the file under both names, a crash before
/// either leaves it where it was), the replaced file gone with the name;
/// refused `EXDEV` into a directory on another device, nothing renamed.
#[test]
fn test_a_rename_across_directories_is_durable_per_directory() {
    let name = |s: &str| FileName::new(s).unwrap();
    // A world of /a/f and /b/g, /other on another device: the platform,
    // f's handle, and a rename of f over g.
    let world = || {
        let cfg = SimConfig::volatile(18).with_device(store_io_sim::DeviceKind::PowerSafe);
        let p = SimPlatform::new(cfg);
        p.with_world(|w| w.place("/other", 1));
        let f = file_in(&p, "/a", "f");
        let _g = file_in(&p, "/b", "g");
        let _h = file_in(&p, "/other", "h");
        (p, f)
    };
    let dir = |p: &SimPlatform, d: &str| p.open_dir(Path::new(d), false).unwrap();
    let rename = |p: &SimPlatform, f: &SimFile| {
        p.rename_across(&dir(p, "/a"), &name("f"), &dir(p, "/b"), &name("g"), f)
            .unwrap()
    };
    let names = |p: &SimPlatform| {
        p.with_world(|w| {
            let at = |d: &str, n: &str| w.file_id(&PathBuf::from(d), n);
            (at("/a", "f"), at("/b", "g"))
        })
    };

    // Into another device: refused, nothing moved.
    let (p, f) = world();
    let (fa, gb) = names(&p);
    let e = p
        .rename_across(
            &dir(&p, "/a"),
            &name("f"),
            &dir(&p, "/other"),
            &name("h"),
            &f,
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(e, store_io_sim::world::EXDEV);
    assert_eq!(names(&p), (fa, gb));
    // Neither directory synced: where it was after a crash.
    rename(&p, &f).unwrap();
    assert_eq!(names(&p), (None, fa));
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(names(&p), (fa, gb));

    // The target directory synced alone: under both names; a rename of one
    // name of a file over another of it does nothing.
    let (p, f) = world();
    let (fa, _) = names(&p);
    rename(&p, &f).unwrap();
    p.sync_dir(&dir(&p, "/b")).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(names(&p), (fa, fa));
    // f's handle died with the power: refused, as a read-only one is.
    assert_eq!(rename(&p, &f).unwrap_err(), store_io_sim::world::EBADF);
    let read_only = p
        .open_file(&dir(&p, "/a"), &name("f"), FileMode::ReadOnly)
        .unwrap();
    assert_eq!(
        rename(&p, &read_only).unwrap_err(),
        store_io_sim::world::EBADF
    );
    let f = p
        .open_file(&dir(&p, "/a"), &name("f"), FileMode::ReadWrite)
        .unwrap();
    rename(&p, &f).unwrap();
    assert_eq!(names(&p), (fa, fa));

    // The source directory synced alone: under neither name, the target
    // name back on the replaced file.
    let (p, f) = world();
    let (_, gb) = names(&p);
    rename(&p, &f).unwrap();
    p.sync_dir(&dir(&p, "/a")).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(names(&p), (None, gb));

    // Both synced: renamed, the replaced file gone with its name.
    let (p, f) = world();
    let (fa, gb) = names(&p);
    let id = p.file_identity(&f).unwrap();
    rename(&p, &f).unwrap();
    p.sync_dir(&dir(&p, "/b")).unwrap();
    p.sync_dir(&dir(&p, "/a")).unwrap();
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(names(&p), (None, fa));
    assert_ne!(fa, gb);
    assert_eq!(p.path_identity(&dir(&p, "/b"), &name("g")).unwrap(), id);
}

/// Losing one device loses its cached writes alone, and its live handles
/// fail every later operation with EIO, a submitted one's completion
/// included; a new open works, and the other device is untouched.
#[test]
fn test_a_lost_device_takes_only_its_own_writes_and_handles() {
    let p = SimPlatform::new(
        SimConfig::volatile(18).with_device(store_io_sim::DeviceKind::VolatileCache),
    );
    p.with_world(|w| w.place("/b", 1));
    let a = file_in(&p, "/a", "f");
    let b = file_in(&p, "/b", "f");
    let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 65536, 16)).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &a, &pool, 0, 1, false);
    write(&mut q, &b, &pool, 0, 2, false);
    drain(&mut q);
    write(&mut q, &b, &pool, 4096, 3, false);
    q.submit(
        IoOp::Read {
            file: &b,
            offset: 0,
            buf: pool.take(4096).unwrap(),
        },
        11,
    )
    .unwrap();
    q.submit(IoOp::FlushData { file: &b }, 12).unwrap();
    p.with_world(|w| w.crash_device(1, &CrashMode::LoseAll));
    let done = drain(&mut q);
    assert_eq!(done.len(), 3);
    for (tag, r) in &done {
        assert_eq!(*r, Err(store_io_sim::world::EIO), "submitted op {tag}");
    }
    assert_eq!(p.flush_all(&b).err(), Some(store_io_sim::world::EIO));
    // Device 0's handle and cache are untouched.
    assert_eq!(p.with_world(|w| w.cached_writes()), 1);
    p.flush_all(&a).unwrap();
    assert_eq!(media_at(&p, "/a", "f")[0], 1);
    // The lost device's write is gone; a new open sees its media.
    let db = p.open_dir(Path::new("/b"), false).unwrap();
    let b2 = p
        .open_file(&db, &FileName::new("f").unwrap(), FileMode::ReadWrite)
        .unwrap();
    let mut out = pool.take(4096).unwrap();
    out.as_mut_slice().fill(9);
    q.submit(
        IoOp::Read {
            file: &b2,
            offset: 0,
            buf: out,
        },
        7,
    )
    .unwrap();
    let mut got = CompletionBuf::with_capacity(4);
    q.wait(1, &mut got).unwrap();
    let c = got.drain().next().unwrap();
    assert_eq!(c.result, Ok(4096));
    assert_eq!(c.buf.unwrap().as_slice()[0], 0);
    p.flush_all(&b2).unwrap();
}

/// Shared flushes are one device's: a flush persists every file's cached
/// writes on its own device, never another device's.
#[test]
fn test_shared_flushes_stay_on_their_device() {
    let cfg = SimConfig {
        share_flushes: true,
        ..SimConfig::volatile(19).with_device(store_io_sim::DeviceKind::VolatileCache)
    };
    let p = SimPlatform::new(cfg);
    p.with_world(|w| w.place("/b", 1));
    let a = file_in(&p, "/a", "f");
    let a2 = file_in(&p, "/a", "g");
    let b = file_in(&p, "/b", "f");
    let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 65536, 16)).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &a, &pool, 0, 1, false);
    write(&mut q, &a2, &pool, 0, 2, false);
    write(&mut q, &b, &pool, 0, 3, false);
    drain(&mut q);
    q.submit(IoOp::FlushData { file: &a }, 9).unwrap();
    drain(&mut q);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(media_at(&p, "/a", "f")[0], 1);
    assert_eq!(media_at(&p, "/a", "g")[0], 2, "same device: shared");
    assert_eq!(media_at(&p, "/b", "f")[0], 0, "another device's write");
}

/// A lost device's cached writes meet the crash mode's fates (its own,
/// oldest first), and its directories' handles fail as its files' do; a
/// directory keeps the device it was created on.
#[test]
fn test_a_lost_device_takes_a_crash_mode_and_its_directory_handles() {
    let p = SimPlatform::new(
        SimConfig::volatile(20).with_device(store_io_sim::DeviceKind::VolatileCache),
    );
    let a = file_in(&p, "/a", "f");
    p.with_world(|w| w.place("/b", 1));
    let b = file_in(&p, "/b", "f");
    // Placed after it was made: /a stays on device 0.
    p.with_world(|w| w.place("/a", 1));
    p.with_world(|w| assert_eq!(w.device_of(a.id()), 0));
    let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 65536, 16)).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    write(&mut q, &a, &pool, 0, 1, false);
    write(&mut q, &b, &pool, 0, 2, false);
    write(&mut q, &b, &pool, 4096, 3, false);
    drain(&mut q);
    assert_eq!(p.with_world(|w| w.cached_extents_of(1).len()), 2);
    let db = p.open_dir(Path::new("/b"), false).unwrap();
    let da = p.open_dir(Path::new("/a"), false).unwrap();
    // Names not yet synced: device 1's are lost with it, device 0's stay.
    p.create_file(&db, &FileName::new("x").unwrap()).unwrap();
    p.create_file(&da, &FileName::new("y").unwrap()).unwrap();
    p.with_world(|w| {
        w.crash_device(
            1,
            &CrashMode::Exact(vec![store_io_sim::Fate::Lost, store_io_sim::Fate::Kept]),
        );
    });
    let name = FileName::new("h").unwrap();
    assert_eq!(p.sync_dir(&db).err(), Some(store_io_sim::world::EIO));
    assert_eq!(
        p.create_file(&db, &name).err(),
        Some(store_io_sim::world::EIO)
    );
    p.sync_dir(&da).unwrap();
    let db = p.open_dir(Path::new("/b"), false).unwrap();
    p.sync_dir(&db).unwrap();
    assert!(
        p.open_file(&db, &FileName::new("x").unwrap(), FileMode::ReadWrite)
            .is_err()
    );
    p.open_file(&da, &FileName::new("y").unwrap(), FileMode::ReadWrite)
        .unwrap();
    // Only device 1's second write was kept; device 0's is still cached.
    let media = media_at(&p, "/b", "f");
    assert_eq!((media[0], media[4096]), (0, 3));
    assert_eq!(p.with_world(|w| w.cached_writes()), 1);
}

#[test]
fn test_fine_clock_is_the_world_clock_and_moves_only_when_advanced() {
    let (p, _dir, _file, _pool) = setup(SimConfig::volatile(4));
    assert_eq!(p.monotonic_ns(), 0);
    p.with_world(|w| w.advance_clock_ns(1_500));
    assert_eq!(p.monotonic_ns(), 1_500);
    assert_eq!(p.monotonic_ms(), 0);
    p.with_world(|w| w.advance_clock(2));
    assert_eq!(p.monotonic_ns(), 2_001_500);
    assert_eq!(p.monotonic_ms(), 2);
}

#[test]
fn test_each_world_is_its_own_identity_scope_and_the_probe_names_its_volume() {
    let (a, adir, afile, _pool) = setup(SimConfig::volatile(4));
    let (b, _bdir, _bfile, _pool2) = setup(SimConfig::volatile(4));
    assert_ne!(a.identity_scope(), b.identity_scope());
    assert_eq!(a.identity_scope(), a.with_world(|w| w.id()));
    let ev = a.probe(&adir, &afile).unwrap();
    assert_eq!(ev.fs.device, Some(a.file_identity(&afile).unwrap().volume));
    assert_eq!(ev.fs.device.map(|v| v >> 16), Some(a.identity_scope()));
}

/// Free space is the capacity less the files a directory entry still
/// names: it falls as a file grows, and comes back once an unlink is
/// durable (until the directory is synced, a crash could bring the file
/// back, so its space still counts).
#[test]
fn test_free_space_is_capacity_less_the_files_still_named() {
    let p = SimPlatform::new(SimConfig::volatile(91));
    let cap = 1u64 << 20;
    p.with_world(|w| w.faults_mut().capacity = Some(cap));
    let dir = p.open_dir(Path::new("/free"), true).unwrap();
    assert_eq!(p.free_space(&dir).unwrap(), cap);
    assert!(p.dir_is_empty(&dir).unwrap());
    let a = FileName::new("a").unwrap();
    let f = p.create_file(&dir, &a).unwrap();
    p.allocate(&f, 4096).unwrap();
    assert_eq!(p.free_space(&dir).unwrap(), cap - 4096);
    p.sync_dir(&dir).unwrap();
    p.unlink(&dir, &a).unwrap();
    assert_eq!(
        p.free_space(&dir).unwrap(),
        cap - 4096,
        "named by the durable entry"
    );
    p.sync_dir(&dir).unwrap();
    assert_eq!(p.free_space(&dir).unwrap(), cap);
    assert!(p.dir_is_empty(&dir).unwrap());
    // Without a capacity: unbounded.
    p.with_world(|w| w.faults_mut().capacity = None);
    assert_eq!(p.free_space(&dir).unwrap(), u64::MAX);
}

/// How a step of the equivalence test below is made.
#[derive(Clone, Copy, Debug)]
enum Borrow {
    /// `Queue::perform` of an operation.
    No,
    /// The queue's borrowed-memory forms (V6g).
    Queue,
    /// The platform's (D-184).
    Platform,
}

/// The borrowed-memory forms (`Queue::perform_write`, `perform_flush`, V6g,
/// and the platform's, D-184) do what `perform` does with the same
/// operations: the same results under every write and flush fault, and the
/// same media after a crash.
#[test]
fn test_borrowed_writes_and_flushes_match_perform_under_faults() {
    let plans = [
        FaultPlan::default(),
        FaultPlan {
            fail_write: Some(1),
            ..FaultPlan::default()
        },
        FaultPlan {
            fail_write: Some(3),
            ..FaultPlan::default()
        },
        FaultPlan {
            short_write: Some(2),
            ..FaultPlan::default()
        },
        FaultPlan {
            misdirect_write: Some((2, 4096)),
            ..FaultPlan::default()
        },
        FaultPlan {
            lose_write: Some(3),
            ..FaultPlan::default()
        },
        // The setup's flush is the first: the step's flush is the second.
        FaultPlan {
            fail_flush: Some(2),
            ..FaultPlan::default()
        },
        FaultPlan {
            fail_flush: Some(2),
            flush_failure: FlushFailure::Drop,
            ..FaultPlan::default()
        },
        FaultPlan {
            lying_flush: true,
            ..FaultPlan::default()
        },
        // The second write submission (the step's second write) refused
        // with EIO.
        FaultPlan {
            fail_submit: Some((2, 5)),
            ..FaultPlan::default()
        },
    ];
    for (k, faults) in plans.iter().enumerate() {
        let run = |how: Borrow| {
            let mut cfg = SimConfig::volatile(40 + k as u64);
            cfg.inline = true;
            cfg.faults = faults.clone();
            let (p, _d, f, pool) = setup(cfg);
            let mut q = p.queue(QueueConfig::default()).unwrap();
            let mut results = Vec::new();
            let steps = [
                (1u8, false, false),
                (2, false, true),
                (3, true, false),
                (4, false, false),
            ];
            for (i, (byte, dsync, flush_after)) in steps.into_iter().enumerate() {
                let mut b = pool.take(4096).unwrap();
                b.as_mut_slice().fill(byte);
                let offset = i as u64 * 4096;
                let lent = match how {
                    Borrow::No => None,
                    Borrow::Queue => Some(q.perform_write(&f, offset, b.as_slice(), dsync)),
                    Borrow::Platform => Some(p.perform_write(&f, offset, b.as_slice(), dsync)),
                };
                results.push(if let Some(lent) = lent {
                    outcome(k, lent)
                } else {
                    let op = IoOp::Write {
                        file: &f,
                        offset,
                        buf: b,
                        dsync,
                    };
                    match q.perform(op) {
                        Ok(Ok((_, r))) => Ok(r),
                        Err(rejected) => Err(rejected.raw.map(|e| e.code)),
                        Ok(Err(_)) => panic!("plan {k}: not performed"),
                    }
                });
                if flush_after {
                    let lent = match how {
                        Borrow::No => None,
                        Borrow::Queue => Some(q.perform_flush(&f)),
                        Borrow::Platform => Some(p.perform_flush(&f)),
                    };
                    results.push(if let Some(lent) = lent {
                        outcome(k, lent)
                    } else {
                        match q.perform(IoOp::FlushData { file: &f }) {
                            Ok(Ok((_, r))) => Ok(r),
                            Err(rejected) => Err(rejected.raw.map(|e| e.code)),
                            Ok(Err(_)) => panic!("plan {k}: not performed"),
                        }
                    });
                }
            }
            p.with_world(|w| w.crash(&CrashMode::LoseAll));
            (results, media(&p))
        };
        let borrowed = run(Borrow::Queue);
        if faults.fail_flush.is_some() {
            assert!(
                matches!(borrowed.0[2], Ok(Err(_))),
                "plan {k}: the step's flush failed"
            );
        }
        if faults.fail_submit.is_some() {
            assert!(
                matches!(borrowed.0[1], Err(Some(5))),
                "plan {k}: the second write was refused"
            );
        }
        assert_eq!(borrowed, run(Borrow::No), "plan {k}");
        assert_eq!(run(Borrow::Platform), run(Borrow::No), "plan {k}");
    }
}

/// A borrowed form's outcome as the equivalence test records it: a
/// performed operation's result, or a refusal's OS error code.
fn outcome(k: usize, lent: Option<Performed>) -> Result<RawResult<usize>, Option<i32>> {
    match lent {
        Some(Performed::Done(r)) => Ok(r),
        Some(Performed::Refused(raw)) => Err(raw.map(|e| e.code)),
        None => panic!("plan {k}: not performed"),
    }
}

/// The borrowed forms: memory off the direct-I/O alignment fails as a
/// completion's would (EINVAL); a queue that does not perform inline, or
/// holds an operation, performs nothing.
#[test]
fn test_borrowed_forms_check_alignment_and_perform_only_when_inline_and_idle() {
    let mut cfg = SimConfig::volatile(60);
    cfg.inline = true;
    let (p, _d, f, pool) = setup(cfg);
    let mut q = p.queue(QueueConfig::default()).unwrap();
    let b = pool.take(8192).unwrap();
    assert!(matches!(
        q.perform_write(&f, 0, &b.as_slice()[8..4104], false),
        Some(Performed::Done(Err(e))) if e.code == 22
    ));
    write(&mut q, &f, &pool, 0, 0x44, false);
    assert_eq!(
        q.perform_write(&f, 4096, &b.as_slice()[..4096], false),
        None
    );
    assert_eq!(q.perform_flush(&f), None);
    drain(&mut q);
    assert_eq!(q.perform_flush(&f), Some(Performed::Done(Ok(0))));

    let mut cfg = SimConfig::volatile(61);
    cfg.inline = false;
    let (p, _d, f, _pool) = setup(cfg);
    let mut q = p.queue(QueueConfig::default()).unwrap();
    assert_eq!(q.perform_write(&f, 0, &b.as_slice()[..4096], false), None);
    assert_eq!(q.perform_flush(&f), None);
}

/// The platform's borrowed forms (D-184): only when inline
/// (`performs_inline`), whatever a queue holds (there is no room to run out
/// of), each passing the submit probe and the step first (a power cut there
/// refuses it, as it refuses the queue's forms); memory off the alignment
/// fails as a completion's would.
#[test]
fn test_the_platforms_borrowed_forms_perform_only_when_inline() {
    let mut cfg = SimConfig::volatile(62);
    cfg.inline = true;
    let (p, _d, f, pool) = setup(cfg);
    assert!(p.performs_inline());
    let b = pool.take(8192).unwrap();
    assert!(matches!(
        p.perform_write(&f, 0, &b.as_slice()[8..4104], false),
        Some(Performed::Done(Err(e))) if e.code == 22
    ));
    let mut q = p
        .queue(QueueConfig {
            depth: 1,
            ..QueueConfig::default()
        })
        .unwrap();
    write(&mut q, &f, &pool, 0, 0x44, false);
    let probes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = std::sync::Arc::clone(&probes);
    p.with_world(|w| {
        w.set_submit_probe(Some(std::sync::Arc::new(move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        })));
    });
    assert_eq!(
        p.perform_write(&f, 4096, &b.as_slice()[..4096], false),
        Some(Performed::Done(Ok(4096)))
    );
    assert_eq!(p.perform_flush(&f), Some(Performed::Done(Ok(0))));
    assert_eq!(probes.load(std::sync::atomic::Ordering::Relaxed), 2);
    drain(&mut q);
    p.with_world(|w| w.set_step_probe(Some(std::sync::Arc::new(|| true))));
    let eio = |d: Option<Performed>| matches!(d, Some(Performed::Refused(Some(e))) if e.code == 5);
    assert!(eio(p.perform_write(&f, 0, &b.as_slice()[..4096], false)));
    assert!(eio(p.perform_flush(&f)));
    // The queue's forms too (an idle queue: its room is never short).
    assert!(eio(q.perform_write(&f, 0, &b.as_slice()[..4096], false)));
    assert!(eio(q.perform_flush(&f)));

    let mut cfg = SimConfig::volatile(63);
    cfg.inline = false;
    let (p, _d, f, _pool) = setup(cfg);
    assert!(!p.performs_inline());
    assert_eq!(p.perform_write(&f, 0, &b.as_slice()[..4096], false), None);
    assert_eq!(p.perform_flush(&f), None);
}
