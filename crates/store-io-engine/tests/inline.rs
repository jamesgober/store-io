//! The inline fast path (G1 P1): on a queue that runs every operation inside
//! `submit` (Linux's synchronous tier; the simulator with
//! `SimConfig::inline`), an operation made while nothing is in flight is
//! performed at once (`Queue::perform`), with no op-table row and no
//! completion. Each scenario here runs on the slow path, on the fast path,
//! and on the fast path of a backend whose queues perform only operations
//! built and whose platform performs nothing inline (no direct writes or
//! flushes, nothing from lent bytes: `World::set_lending`), and must end
//! the same: the same result, the same poisoning, the same bytes on the
//! media after a crash.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use store_io_core::error::Error;
use store_io_engine::{Store, StoreOptions};
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

const DIR: &str = "/db";
/// The smallest pool the store allows: 128 KiB buffers, so a write of
/// several pieces is cheap to make.
const CHUNK: usize = 1 << 17;
const B: usize = 4096;

fn opts() -> StoreOptions {
    StoreOptions::default()
        .with_buffers_per_class(8)
        .with_max_io(CHUNK)
}

/// `inline` set as asked (whatever `STORE_IO_SIM_INLINE` says).
fn platform(seed: u64, inline: bool) -> SimPlatform {
    SimPlatform::new(SimConfig {
        inline,
        ..SimConfig::volatile(seed)
    })
}

fn record(i: u32, len: usize) -> Vec<u8> {
    (0..len)
        .map(|j| (i as usize * 131 + j * 7 + (j >> 9)) as u8)
        .collect()
}

/// What a scenario ended with: the result's kind, the poisoning, and the
/// whole of region "p" after the store is dropped, power fails (every
/// cached write lost) and the store is opened again.
fn ending(p: &SimPlatform, s: Store<SimPlatform>, r: &Result<(), Error>) -> String {
    let kind = match r {
        Ok(()) => "ok".to_owned(),
        Err(e) => format!("{e:?}")
            .split([' ', '{', '('])
            .next()
            .unwrap()
            .to_owned(),
    };
    let poisoned = s.poisoned().is_some();
    p.with_world(|w| {
        w.set_submit_probe(None);
        w.cut_power();
    });
    drop(s);
    p.with_world(|w| {
        *w.faults_mut() = store_io_sim::FaultPlan::default();
        w.crash(&CrashMode::LoseAll);
    });
    let s = Store::open(p.clone(), Path::new(DIR), opts()).unwrap();
    let pages = s.page_region("p").unwrap();
    let mut back = vec![0u8; 2 << 20];
    pages.read(pages.pos(0).unwrap(), &mut back).unwrap();
    let sum = back
        .iter()
        .fold(0u64, |h, &b| h.wrapping_mul(31).wrapping_add(u64::from(b)));
    format!("{kind} poisoned={poisoned} bytes={sum:x}")
}

/// Runs `scenario` (given the platform and region "p", 2 MiB, its first
/// 4 KiB written durably) on the slow path and the fast path (where it
/// waits on no queue), with lent bytes and without: each ends the same,
/// and that ending is returned.
fn both(
    seed: u64,
    scenario: impl Fn(&SimPlatform, &store_io_engine::PageRegion<SimPlatform>) -> Result<(), Error>,
) -> String {
    let mut endings = Vec::new();
    for (inline, lend) in [(false, true), (true, true), (true, false)] {
        let p = platform(seed, inline);
        p.with_world(|w| w.set_lending(lend));
        let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
        let pages = s.provision_page_region("p", 2 << 20).unwrap();
        pages
            .write_durable(pages.pos(0).unwrap(), &record(0, B))
            .unwrap();
        let waits = p.with_world(|w| w.waits());
        let r = scenario(&p, &pages);
        if inline {
            assert_eq!(p.with_world(|w| w.waits()), waits, "performed at once");
        }
        // Lent bytes on the fast path; none without them (or submitted).
        let lent = p.with_world(|w| w.lent_performs());
        assert_eq!(
            lent > 0,
            inline && lend,
            "{lent} lent, inline {inline}, lending {lend}"
        );
        drop(pages);
        endings.push(ending(&p, s, &r));
    }
    assert_eq!(endings[0], endings[1], "slow path, then fast path");
    assert_eq!(endings[1], endings[2], "fast path, then without lent bytes");
    endings.pop().unwrap()
}

/// A durable write, one piece and several (nine: more pieces than the pool
/// has buffers to spare, so some spares are never taken): acknowledged, and
/// on the media after power fails.
#[test]
fn test_durable_writes_end_the_same_on_both_paths() {
    for len in [B, 3 * CHUNK, 9 * CHUNK] {
        let e = both(1500, |_, pages| {
            pages
                .write_durable(pages.pos(0).unwrap(), &record(1, len))
                .map(drop)
        });
        assert!(e.starts_with("ok poisoned=false"), "{e}");
    }
}

/// A write refused before any I/O (the platform refuses the submission):
/// `Io`, nothing poisoned, the media as it was; the store writes again. A
/// write of one piece (performed directly) and of several (refused at the
/// pump's first piece).
#[test]
fn test_a_refused_write_ends_the_same_on_both_paths() {
    for (seed, len) in [(1501, B), (1512, 3 * CHUNK)] {
        let e = both(seed, |p, pages| {
            p.with_world(|w| w.faults_mut().fail_submit = Some((w.write_submits() + 1, 5)));
            let r = pages.write_durable(pages.pos(0).unwrap(), &record(2, len));
            p.with_world(|w| w.faults_mut().fail_submit = None);
            assert!(matches!(r, Err(Error::Io { .. })), "{len}: {r:?}");
            pages
                .write_durable(pages.pos(len as u64).unwrap(), &record(3, B))
                .map(drop)?;
            r.map(drop)
        });
        assert!(e.starts_with("Io poisoned=false"), "{len}: {e}");
    }
    // Refused at its second piece, the first already written: unknown.
    let e = both(1506, |p, pages| {
        p.with_world(|w| w.faults_mut().fail_submit = Some((w.write_submits() + 2, 5)));
        pages
            .write_durable(pages.pos(0).unwrap(), &record(2, 3 * CHUNK))
            .map(drop)
    });
    assert!(e.starts_with("DurabilityUnknown poisoned=true"), "{e}");
}

/// A write failing at completion (EIO), a short transfer (of one piece,
/// performed directly, and of a write of several, in the pump), a later
/// piece of a write of several failing, and a failed flush: unknown,
/// poisoned, the bytes acknowledged before kept.
#[test]
fn test_failed_writes_and_flushes_end_the_same_on_both_paths() {
    let cases: [(u64, &str, u64, usize); 5] = [
        (1502, "eio", 1, B),
        (1503, "short", 1, B),
        (1513, "short", 1, 3 * CHUNK),
        (1504, "eio", 2, 3 * CHUNK),
        (1505, "flush", 1, B),
    ];
    for (seed, fault, nth, len) in cases {
        let e = both(seed, |p, pages| {
            p.with_world(|w| match fault {
                "eio" => w.faults_mut().fail_write = Some(w.writes() + nth),
                "short" => w.faults_mut().short_write = Some(w.writes() + nth),
                _ => w.faults_mut().fail_flush = Some(w.flushes() + nth),
            });
            pages
                .write_durable(pages.pos(0).unwrap(), &record(4, len))
                .map(drop)
        });
        assert!(
            e.starts_with("DurabilityUnknown poisoned=true"),
            "{fault} {nth}: {e}"
        );
    }
}

/// A read failing at completion (EINVAL: not a media error): `Io`, nothing
/// poisoned, on every path; the store reads again.
#[test]
fn test_a_failed_read_ends_the_same_on_every_path() {
    let e = both(1516, |p, pages| {
        p.with_world(|w| w.faults_mut().fail_read = Some((w.reads() + 1, 22)));
        let mut back = vec![0u8; B];
        let r = pages.read(pages.pos(0).unwrap(), &mut back);
        p.with_world(|w| w.faults_mut().fail_read = None);
        assert!(matches!(r, Err(Error::Io { .. })), "{r:?}");
        pages.read(pages.pos(0).unwrap(), &mut back)?;
        assert_eq!(back, record(0, B));
        r.map(drop)
    });
    assert!(e.starts_with("Io poisoned=false"), "{e}");
}

/// On the fast path a durable write waits on no queue (it is performed at
/// once, from lent bytes); on the slow path it does.
#[test]
fn test_the_fast_path_waits_on_no_queue() {
    for inline in [false, true] {
        let p = platform(1510, inline);
        let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
        let pages = s.provision_page_region("p", 1 << 20).unwrap();
        let (waits, lent) = p.with_world(|w| (w.waits(), w.lent_performs()));
        pages
            .write_durable(pages.pos(0).unwrap(), &record(5, B))
            .unwrap();
        let mut back = vec![0u8; B];
        pages.read(pages.pos(0).unwrap(), &mut back).unwrap();
        assert_eq!(back, record(5, B));
        let waited = p.with_world(|w| w.waits()) - waits;
        assert_eq!(waited == 0, inline, "{waited} waits, inline {inline}");
        // On the fast path the write from lent bytes and the barrier's
        // flush, at once (the read never: its buffer is filled).
        let lent = p.with_world(|w| w.lent_performs()) - lent;
        assert_eq!(lent, if inline { 2 } else { 0 }, "inline {inline}");
    }
}

/// An operation performed at once is outstanding while it runs (A1 C6: a
/// hung device stays visible), and nothing is once it returns.
#[test]
fn test_an_operation_performed_at_once_is_outstanding_while_it_runs() {
    let p = platform(1511, true);
    let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
    let pages = s.provision_page_region("p", 1 << 20).unwrap();
    let (seen, idle) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    {
        let (s, seen, idle) = (s.clone(), Arc::clone(&seen), Arc::clone(&idle));
        p.with_world(|w| {
            w.set_submit_probe(Some(Arc::new(move || {
                let n = if s.oldest_outstanding().is_some() {
                    &seen
                } else {
                    &idle
                };
                n.fetch_add(1, Ordering::Relaxed);
            })));
        });
    }
    let waits = p.with_world(|w| w.waits());
    pages
        .write_durable(pages.pos(0).unwrap(), &record(6, B))
        .unwrap();
    assert!(seen.load(Ordering::Relaxed) >= 2, "the write and the flush");
    // A read, and a write of several pieces (each performed through
    // `perform`, not the borrowed forms), are outstanding while they run
    // too.
    let before = seen.load(Ordering::Relaxed);
    let mut back = vec![0u8; B];
    pages.read(pages.pos(0).unwrap(), &mut back).unwrap();
    assert_eq!(back, record(6, B));
    assert!(seen.load(Ordering::Relaxed) > before, "the read");
    let before = seen.load(Ordering::Relaxed);
    pages
        .write(pages.pos(0).unwrap(), &record(7, 3 * CHUNK))
        .unwrap();
    assert!(seen.load(Ordering::Relaxed) >= before + 3, "the pieces");
    // A metadata commit's slot write and flush, through a lane's borrowed
    // forms (V6g), too.
    let before = seen.load(Ordering::Relaxed);
    s.provision_page_region("q", 1 << 20).unwrap();
    assert!(seen.load(Ordering::Relaxed) >= before + 2, "the commit");
    p.with_world(|w| w.set_submit_probe(None));
    assert_eq!(p.with_world(|w| w.waits()), waits, "performed at once");
    assert_eq!(idle.load(Ordering::Relaxed), 0);
    assert_eq!(s.oldest_outstanding(), None);
}

/// A barrier's flush refused before any I/O (power fails as it is
/// submitted, after the write completed): the durable write is not
/// acknowledged and the store is poisoned, on either path.
#[test]
fn test_a_refused_flush_ends_the_same_on_both_paths() {
    let e = both(1514, |p, pages| {
        let writes = p.with_world(|w| w.writes());
        let q = p.clone();
        p.with_world(|w| {
            w.set_step_probe(Some(Arc::new(move || {
                q.with_world(|w| w.writes()) > writes
            })));
        });
        let r = pages
            .write_durable(pages.pos(0).unwrap(), &record(8, B))
            .map(drop);
        p.with_world(|w| w.set_step_probe(None));
        r
    });
    assert!(e.starts_with("DurabilityUnknown poisoned=true"), "{e}");
}

/// On a power-safe device the store asks each write to be durable at
/// completion (`dsync`) and issues no flush, on either path.
#[test]
fn test_a_power_safe_store_writes_with_dsync_on_both_paths() {
    for inline in [false, true] {
        let p = SimPlatform::new(SimConfig {
            inline,
            ..SimConfig::power_safe(1515)
        });
        let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
        let pages = s.provision_page_region("p", 1 << 20).unwrap();
        let (dsync, flushes) = p.with_world(|w| (w.dsync_writes(), w.flushes()));
        pages
            .write_durable(pages.pos(0).unwrap(), &record(9, B))
            .unwrap();
        pages
            .write(pages.pos(B as u64).unwrap(), &record(10, B))
            .unwrap();
        assert_eq!(
            p.with_world(|w| (w.dsync_writes(), w.flushes())),
            (dsync + 2, flushes),
            "inline {inline}"
        );
    }
}

/// Lending is fixed once a queue is made (a store asked the platform
/// whether it performs inline when it was made).
#[test]
#[should_panic(expected = "set_lending before any queue is made")]
fn test_lending_is_fixed_once_a_queue_is_made() {
    let p = platform(1517, true);
    let _s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
    p.with_world(|w| w.set_lending(false));
}
