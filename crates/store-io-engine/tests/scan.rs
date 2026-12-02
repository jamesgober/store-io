//! Raw ordered scans on the deterministic simulator: order, completeness,
//! unreadable ranges, early stops, and opens that change nothing.

// Test setup unwraps (a failure is the test failing) and ignores values a
// given test does not inspect.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use store_io_core::IoClass;
use store_io_core::error::{Error, NotWrittenCause};
use store_io_engine::{CONTAINER, ScanItem, ScanOptions, ScanSummary, Store, StoreOptions};
use store_io_sim::{FaultPlan, SimConfig, SimPlatform};

const DIR: &str = "/db";
const CHUNK: usize = 1 << 17;

fn opts() -> StoreOptions {
    StoreOptions {
        queues: 2,
        buffers_per_class: 16,
        max_io: CHUNK,
        ..StoreOptions::default()
    }
}

fn record(i: u32, len: usize) -> Vec<u8> {
    (0..len)
        .map(|j| (i as usize * 131 + j * 7 + (j >> 9)) as u8)
        .collect()
}

/// Everything a scan delivered: the concatenated data, and the unreadable
/// ranges, checking that items arrive in order with no gap or overlap.
fn collect(
    scan: impl FnOnce(&mut dyn FnMut(ScanItem<'_>) -> ControlFlow<()>) -> ScanSummary,
    from: u64,
) -> (Vec<u8>, Vec<(u64, u64)>, ScanSummary) {
    let mut data = Vec::new();
    let mut bad = Vec::new();
    let mut at = from;
    let sum = scan(&mut |item| {
        match item {
            ScanItem::Data { offset, bytes } => {
                assert_eq!(offset, at, "data out of order");
                data.extend_from_slice(bytes);
                at += bytes.len() as u64;
            }
            ScanItem::Unreadable { start, end } => {
                assert_eq!(start, at, "unreadable range out of order");
                assert!(end > start);
                assert!(
                    bad.last().is_none_or(|&(_, e)| e != start),
                    "adjacent unreadable ranges are merged"
                );
                bad.push((start, end));
                data.resize(data.len() + (end - start) as usize, 0xEE);
                at = end;
            }
        }
        ControlFlow::Continue(())
    });
    (data, bad, sum)
}

/// The container offset of the first occurrence of `needle` on media.
fn media_offset(p: &SimPlatform, needle: &[u8]) -> u64 {
    p.with_world(|w| {
        let media = w.media_of(&PathBuf::from(DIR), CONTAINER).unwrap();
        media
            .windows(needle.len())
            .position(|win| win == needle)
            .unwrap() as u64
    })
}

#[test]
fn test_scan_delivers_every_byte_in_order() {
    for reorder in [false, true] {
        let mut cfg = SimConfig::volatile(31);
        cfg.reorder = reorder;
        let p = SimPlatform::new(cfg);
        let s = Store::create(p, Path::new(DIR), opts()).unwrap();
        let wal = s
            .provision_append_region("wal", 3 * CHUNK as u64 + 8192)
            .unwrap();
        let mut expect = vec![0u8; wal.len() as usize];
        let mut i = 0;
        while wal.tail() + 70_000 < wal.len() {
            let rec = record(i, 70_000);
            let t = wal.append(&rec).unwrap();
            let at = t.pos().offset() as usize;
            expect[at..at + rec.len()].copy_from_slice(&rec);
            i += 1;
        }
        let (data, bad, sum) = collect(|v| wal.scan(0, v).unwrap(), 0);
        assert!(bad.is_empty());
        assert_eq!(sum.end, wal.len());
        assert!(!sum.stopped);
        assert!(data == expect, "scan bytes differ (reorder {reorder})");
        // From the middle, block-aligned.
        let from = 3 * wal.block_size();
        let (tail, _, _) = collect(|v| wal.scan(from, v).unwrap(), from);
        assert!(tail == expect[from as usize..]);
    }
}

#[test]
fn test_scan_reports_unreadable_blocks_exactly_and_continues() {
    let p = SimPlatform::new(SimConfig::volatile(32));
    let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
    let wal = s.provision_append_region("wal", 5 * CHUNK as u64).unwrap();
    let bs = wal.block_size();
    let data = record(7, 4 * CHUNK);
    wal.append_durable(&data).unwrap();
    // Two bad ranges inside the region: one block, and three blocks that
    // straddle a read boundary.
    let base = media_offset(&p, &data[..64]);
    let bad1 = (5 * bs, 6 * bs);
    let bad2 = (CHUNK as u64 - bs, CHUNK as u64 + 2 * bs);
    p.with_world(|w| {
        let file = w.file_id(&PathBuf::from(DIR), CONTAINER).unwrap();
        *w.faults_mut() = FaultPlan {
            bad_ranges: vec![
                (file, base + bad1.0, base + bad1.1),
                (file, base + bad2.0, base + bad2.1),
            ],
            ..FaultPlan::default()
        };
    });
    let reads0 = p.with_world(|w| w.reads());
    let (got, bad, sum) = collect(|v| wal.scan(0, v).unwrap(), 0);
    let reads = p.with_world(|w| w.reads()) - reads0;
    assert_eq!(bad, vec![bad1, bad2]);
    // Bisection is logarithmic: 5 chunk reads, plus at most two reads per
    // halving level for each of the three failing chunks.
    let levels = (CHUNK as u64 / bs).ilog2() as u64 + 1;
    assert!(reads <= 5 + 3 * 2 * levels, "{reads} reads");
    assert_eq!(sum.unreadable, (bad1.1 - bad1.0) + (bad2.1 - bad2.0));
    assert_eq!(sum.end, wal.len());
    for (i, (&g, &d)) in got.iter().zip(&data).enumerate() {
        let i = i as u64;
        let in_bad = (bad1.0..bad1.1).contains(&i) || (bad2.0..bad2.1).contains(&i);
        assert_eq!(g, if in_bad { 0xEE } else { d }, "byte {i}");
    }
    // A read error never poisons: writes go on.
    wal.append_durable(b"still writable").unwrap();
}

#[test]
fn test_scan_stops_where_the_visitor_says() {
    let p = SimPlatform::new(SimConfig::volatile(33));
    let s = Store::create(p, Path::new(DIR), opts()).unwrap();
    let wal = s.provision_append_region("wal", 8 * CHUNK as u64).unwrap();
    wal.append_durable(&record(1, 8 * CHUNK)).unwrap();
    let mut seen = 0u64;
    let sum = wal
        .scan(0, |item| {
            if let ScanItem::Data { bytes, .. } = item {
                seen += bytes.len() as u64;
            }
            if seen >= 2 * CHUNK as u64 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();
    assert!(sum.stopped);
    assert_eq!(sum.end, 2 * CHUNK as u64);
    assert_eq!(seen, 2 * CHUNK as u64);
}

#[test]
fn test_scan_refuses_bad_starts_and_handles_the_end() {
    let p = SimPlatform::new(SimConfig::volatile(34));
    let s = Store::create(p, Path::new(DIR), opts()).unwrap();
    let pages = s.provision_page_region("pages", 1 << 20).unwrap();
    assert!(matches!(
        pages.scan(100, |_| ControlFlow::Continue(())),
        Err(Error::NotWritten {
            cause: NotWrittenCause::Misaligned,
            ..
        })
    ));
    assert!(matches!(
        pages.scan(pages.len() + 4096, |_| ControlFlow::Continue(())),
        Err(Error::NotWritten {
            cause: NotWrittenCause::OutOfBounds,
            ..
        })
    ));
    let sum = pages
        .scan(pages.len(), |_| panic!("nothing to deliver"))
        .unwrap();
    assert_eq!(sum.end, pages.len());
}

#[test]
fn test_read_only_scan_sees_media_and_changes_nothing() {
    let p = SimPlatform::new(SimConfig::volatile(35));
    let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
    let wal = s.provision_append_region("wal", 1 << 20).unwrap();
    let rec = record(3, 300_000);
    let (pos, _) = wal.append_durable(&rec).unwrap();
    drop((wal, s));
    let before = p.with_world(|w| {
        w.media_of(&PathBuf::from(DIR), CONTAINER)
            .map(<[u8]>::to_vec)
    });
    let writes = p.with_world(|w| w.writes());
    let ro = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
    let wal = ro.append_region("wal").unwrap();
    let (data, bad, _) = collect(|v| wal.scan(0, v).unwrap(), 0);
    assert!(bad.is_empty());
    let at = pos.offset() as usize;
    assert!(data[at..at + rec.len()] == rec);
    drop((wal, ro));
    assert_eq!(
        p.with_world(|w| w.writes()),
        writes,
        "a read-only scan wrote"
    );
    let after = p.with_world(|w| {
        w.media_of(&PathBuf::from(DIR), CONTAINER)
            .map(<[u8]>::to_vec)
    });
    assert!(before == after);
}

#[test]
fn test_a_short_read_reports_the_missing_bytes_as_unreadable() {
    let p = SimPlatform::new(SimConfig::volatile(36));
    let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
    let wal = s.provision_append_region("wal", 2 * CHUNK as u64).unwrap();
    let data = record(9, 2 * CHUNK);
    wal.append_durable(&data).unwrap();
    p.with_world(|w| {
        let next = w.reads() + 1;
        w.faults_mut().short_read = Some(next);
    });
    let (got, bad, sum) = collect(|v| wal.scan(0, v).unwrap(), 0);
    let half = (CHUNK / 2) as u64;
    assert_eq!(bad, vec![(half, CHUNK as u64)]);
    assert_eq!(sum.unreadable, half);
    assert!(got[..half as usize] == data[..half as usize]);
    assert!(got[CHUNK..] == data[CHUNK..]);
}

#[test]
fn test_a_large_read_across_a_bad_range_is_a_media_error() {
    let p = SimPlatform::new(SimConfig::volatile(37));
    let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
    let wal = s.provision_append_region("wal", 4 * CHUNK as u64).unwrap();
    let data = record(5, 3 * CHUNK);
    wal.append_durable(&data).unwrap();
    // A large read is pipelined and returns every byte.
    let mut out = vec![0u8; data.len()];
    assert_eq!(wal.read(0, &mut out).unwrap(), data.len());
    assert!(out == data);
    // One bad block in the middle turns it into a media error.
    let base = media_offset(&p, &data[..64]);
    p.with_world(|w| {
        let file = w.file_id(&PathBuf::from(DIR), CONTAINER).unwrap();
        w.faults_mut().bad_ranges = vec![(
            file,
            base + 2 * CHUNK as u64,
            base + 2 * CHUNK as u64 + 4096,
        )];
    });
    assert!(matches!(
        wal.read(0, &mut out),
        Err(Error::Corruption {
            kind: store_io_core::error::CorruptionKind::MediaError,
            ..
        })
    ));
}

/// Runs `f` on a thread of its own: a deadlock fails the test (after 20 s)
/// instead of hanging it.
fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    let t = std::thread::spawn(move || {
        let _sent = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(v) => v,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("the scan's visitor deadlocked calling the store")
        }
        // The scenario panicked: its own message.
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(t.join().unwrap_err())
        }
    }
}

/// One shared lane: the fewest a store has, so a scan holding it while its
/// visitor runs would leave the visitor's own calls nothing to wait for.
/// (Buffers enough for two scans in flight and the visitor's calls.)
fn one_lane() -> StoreOptions {
    StoreOptions {
        queues: 1,
        buffers_per_class: 32,
        ..opts()
    }
}

/// A caller's scan holds its buffers under the pool's background cap in
/// either class, as a read stream does: with four buffers a class, its
/// visitor can still append a whole chunk durably at every item (half of
/// each class stays for commits), and every byte arrives in order.
#[test]
fn test_a_caller_s_scan_leaves_buffers_for_commits_in_either_class() {
    for (seed, so) in [
        (42, ScanOptions::default()),
        (43, ScanOptions::default().class(IoClass::Read)),
    ] {
        within(move || {
            let p = SimPlatform::new(SimConfig::volatile(seed));
            let few = StoreOptions {
                buffers_per_class: 4,
                ..opts()
            };
            let s = Store::create(p, Path::new(DIR), few).unwrap();
            let wal = s.provision_append_region("wal", 8 * CHUNK as u64).unwrap();
            let data = record(14, 8 * CHUNK);
            for c in data.chunks(CHUNK) {
                wal.append_durable(c).unwrap();
            }
            let log = s.provision_append_region("log", 32 * CHUNK as u64).unwrap();
            let one = record(15, CHUNK);
            let mut appended = 0u32;
            let (got, bad, sum) = collect(
                |v| {
                    wal.scan_with(0, so, |item| {
                        log.append_durable(&one).unwrap();
                        appended += 1;
                        v(item)
                    })
                    .unwrap()
                },
                0,
            );
            assert!(bad.is_empty());
            assert_eq!(sum.end, wal.len());
            assert!(got == data, "the scan's bytes ({so:?})");
            assert!(appended >= 1);
        });
    }
}

/// A visitor may call the store, even with one shared lane: on a scan of
/// one read (the caller's shared lane, put back before delivering) and on
/// a scan nested in another's visitor (the parallel lane taken, so the
/// inner scan runs on the shared lane in batches). Each item reads another
/// region and provisions one; every byte still arrives once, in order,
/// the inner scan's batches each taking a lane again.
#[test]
fn test_a_visitor_may_call_the_store_on_one_lane() {
    visitor_on_one_lane(ScanOptions::default());
}

/// As above, every scan of class `Read` (unpaced, on the same lanes).
#[test]
fn test_a_visitor_may_call_the_store_on_one_lane_read_class() {
    visitor_on_one_lane(ScanOptions::default().class(IoClass::Read));
}

fn visitor_on_one_lane(so: ScanOptions) {
    within(move || {
        let p = SimPlatform::new(SimConfig::volatile(40));
        let s = Store::create(p, Path::new(DIR), one_lane()).unwrap();
        // Twelve chunks: more than one batch of the pipeline (8 reads).
        let wal = s.provision_append_region("wal", 12 * CHUNK as u64).unwrap();
        let data = record(11, 12 * CHUNK);
        wal.append_durable(&data).unwrap();
        let small = s.provision_append_region("small", CHUNK as u64).unwrap();
        let one = record(12, CHUNK);
        small.append_durable(&one).unwrap();
        let mut made = 0u32;
        let mut call_the_store = || {
            let mut back = [0u8; 4096];
            assert_eq!(wal.read(0, &mut back).unwrap(), back.len());
            assert!(back[..] == data[..back.len()]);
            s.provision_page_region(&format!("p{made}"), 64 << 10)
                .unwrap();
            made += 1;
        };
        // One read.
        let (got, bad, _) = collect(
            |v| {
                small
                    .scan_with(0, so, |item| {
                        call_the_store();
                        v(item)
                    })
                    .unwrap()
            },
            0,
        );
        assert!(bad.is_empty());
        assert!(got == one);
        // Nested: the outer scan holds the only parallel lane.
        let mut inner = None;
        wal.scan_with(0, so, |_| {
            if inner.is_none() {
                inner = Some(collect(
                    |v| {
                        wal.scan_with(0, so, |item| {
                            call_the_store();
                            v(item)
                        })
                        .unwrap()
                    },
                    0,
                ));
            }
            ControlFlow::Continue(())
        })
        .unwrap();
        let (got, bad, sum) = inner.unwrap();
        assert!(bad.is_empty());
        assert_eq!(sum.end, wal.len());
        assert!(got == data, "the inner scan's bytes differ");
        assert!(made >= 13, "{made} items");
    });
}

/// A bisection on a shared lane holds its items back until the lane is put
/// back: the visitor, calling the store, still gets the exact unreadable
/// block, in order, with the bytes around it.
#[test]
fn test_a_bisection_on_one_lane_delivers_after_putting_the_lane_back() {
    bisection_on_one_lane(ScanOptions::default());
}

/// As above, the scan of class `Read`.
#[test]
fn test_a_bisection_on_one_lane_delivers_after_putting_the_lane_back_read_class() {
    bisection_on_one_lane(ScanOptions::default().class(IoClass::Read));
}

fn bisection_on_one_lane(so: ScanOptions) {
    within(move || {
        let p = SimPlatform::new(SimConfig::volatile(41));
        let s = Store::create(p.clone(), Path::new(DIR), one_lane()).unwrap();
        let small = s.provision_append_region("small", CHUNK as u64).unwrap();
        let data = record(13, CHUNK);
        small.append_durable(&data).unwrap();
        let bs = small.block_size();
        let base = media_offset(&p, &data[..64]);
        let bad1 = (3 * bs, 4 * bs);
        p.with_world(|w| {
            let file = w.file_id(&PathBuf::from(DIR), CONTAINER).unwrap();
            *w.faults_mut() = FaultPlan {
                bad_ranges: vec![(file, base + bad1.0, base + bad1.1)],
                ..FaultPlan::default()
            };
        });
        let (got, bad, sum) = collect(
            |v| {
                small
                    .scan_with(0, so, |item| {
                        let mut back = [0u8; 4096];
                        assert_eq!(small.read(bad1.1, &mut back).unwrap(), back.len());
                        v(item)
                    })
                    .unwrap()
            },
            0,
        );
        assert_eq!(bad, vec![bad1]);
        assert_eq!(sum.unreadable, bad1.1 - bad1.0);
        assert!(got[..bad1.0 as usize] == data[..bad1.0 as usize]);
        assert!(got[bad1.1 as usize..] == data[bad1.1 as usize..]);
    });
}

/// A store with 32 chunks of patterned data in an append region, made
/// durable, and a submit probe counting every submit from here.
fn window_setup(seed: u64) -> (SimPlatform, Store<SimPlatform>, Vec<u8>, Arc<AtomicU64>) {
    let p = SimPlatform::new(SimConfig::volatile(seed));
    let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
    let wal = s.provision_append_region("wal", 32 * CHUNK as u64).unwrap();
    let data = record(16, 32 * CHUNK);
    for c in data.chunks(CHUNK) {
        wal.append_durable(c).unwrap();
    }
    let submits = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&submits);
    p.with_world(|w| {
        w.set_submit_probe(Some(Arc::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        })));
    });
    (p, s, data, submits)
}

/// A `Read` scan of the region, every byte checked in order; at each data
/// item, the reads it had submitted and not yet delivered (its reads ahead).
/// `at` runs in the visitor before each item, with how many came before.
fn reads_ahead(
    s: &Store<SimPlatform>,
    data: &[u8],
    submits: &AtomicU64,
    mut at: impl FnMut(u64),
) -> Vec<u64> {
    let wal = s.append_region("wal").unwrap();
    let base = submits.load(Ordering::Relaxed);
    let mut ahead = Vec::new();
    let (got, bad, sum) = collect(
        |v| {
            wal.scan_with(0, ScanOptions::default().class(IoClass::Read), |item| {
                at(ahead.len() as u64);
                let n = submits.load(Ordering::Relaxed) - base;
                ahead.push(n - ahead.len() as u64 - 1);
                v(item)
            })
            .unwrap()
        },
        0,
    );
    assert!(bad.is_empty());
    assert_eq!(sum.end, data.len() as u64);
    assert!(got == data, "the scan's bytes");
    ahead
}

/// Reads that complete by the first reap after their submit (the
/// simulator's, as a memory-backed device's): the scan starts at its depth,
/// and once its depth of reads did so it reads one at a time, every byte
/// still in order (D-179).
#[test]
fn test_a_scan_whose_reads_complete_inline_reads_one_at_a_time() {
    let (_p, s, data, submits) = window_setup(81);
    let ahead = reads_ahead(&s, &data, &submits, |_| {});
    assert_eq!(ahead.len(), 32);
    let depth = ahead[0] + 1;
    assert!(depth > 1, "{ahead:?}");
    assert!(
        ahead[2 * depth as usize..].iter().all(|&n| n == 0),
        "one at a time once it learned: {ahead:?}"
    );
}

/// Reads that do not complete by the reap after their submit (every reap
/// held back, the waits collecting them, as a real device's): the scan
/// keeps its whole depth in flight to the end.
#[test]
fn test_a_scan_whose_reads_do_not_complete_inline_keeps_its_depth() {
    let (p, s, data, submits) = window_setup(82);
    p.with_world(|w| w.hold_reaps(1 << 40));
    let ahead = reads_ahead(&s, &data, &submits, |_| {});
    p.with_world(|w| w.hold_reaps(0));
    let depth = ahead[0] + 1;
    assert!(depth > 1, "{ahead:?}");
    let late = &ahead[2 * depth as usize..ahead.len() - depth as usize];
    assert!(late.iter().any(|&n| n > 1), "kept its depth: {ahead:?}");
}

/// One read that does not complete inline, after many that did: the scan
/// has its whole depth again from its next round.
#[test]
fn test_a_scan_read_that_does_not_complete_inline_restores_the_depth() {
    let (p, s, data, submits) = window_setup(83);
    // The reap after the next round's submit held back, once the scan
    // reads one at a time.
    let ahead = reads_ahead(&s, &data, &submits, |before| {
        if before == 20 {
            p.with_world(|w| w.hold_reaps(1));
        }
    });
    p.with_world(|w| w.hold_reaps(0));
    let depth = ahead[0] + 1;
    assert!(ahead[16..=20].iter().all(|&n| n == 0), "{ahead:?}");
    assert!(
        ahead[21..].iter().any(|&n| n == depth - 1),
        "its whole depth again: {ahead:?}"
    );
}
