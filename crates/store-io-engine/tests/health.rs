//! A power-safe drive whose backup fails while a store is open on it
//! (DUR-04): what receipts say, what stops, and what a power cut leaves.
#![allow(missing_docs, clippy::unwrap_used)]

#[allow(unused_results)]
mod format2_util;

use std::path::Path;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use store_io_core::class::{CertId, DurabilityClass, Reason, ReasonSet, ReceiptLabel};
use store_io_core::decide::Trust;
use store_io_core::error::{Error, NotWrittenCause, OsError, OsErrorSource};
use store_io_core::evidence::OsCacheMode;
use store_io_engine::completion::Done;
use store_io_engine::{
    AppendRegion, Chunk, Directory, DirectoryOptions, DurableReceipt, ExportHeader, ExportSink,
    FileSinkOptions, FileSourceOptions, HealthState, HealthUnread, ImportOptions, ImportSource,
    RegionInfo, SinkError, Store, StoreOptions, StoreSet, StoreSinkOptions, SubmitterConfig,
    WriteMode, file_sink, file_source, import, store_sink,
};
use store_io_platform::Platform;
use store_io_sim::{CrashMode, DeviceKind, SimConfig, SimPlatform};

const B: usize = 4096;
/// Past the time a look is due, and past the time the last one counts.
const DUE: u64 = 10_000;
const STALE: u64 = 60_000;

type S = Store<SimPlatform>;

fn sim() -> SimPlatform {
    SimPlatform::new(SimConfig::power_safe(41))
}

fn create(p: &SimPlatform, trust: Trust) -> S {
    let mut opts = StoreOptions::default();
    opts.trust = trust;
    Store::create(p.clone(), Path::new("/s"), opts).unwrap()
}

fn log(s: &S) -> AppendRegion<SimPlatform> {
    s.provision_append_region("log", 1 << 20).unwrap()
}

/// The backup fails with the next write.
fn fail_backup(p: &SimPlatform) {
    p.with_world(|w| {
        let now = w.writes();
        w.drive_health(0).backup_fails = Some(now);
    });
}

fn unreadable(p: &SimPlatform, code: Option<i32>) {
    p.with_world(|w| w.drive_health(0).unreadable = code);
}

fn pass(p: &SimPlatform, ms: u64) {
    p.with_world(|w| w.advance_clock(ms));
}

fn flushes(p: &SimPlatform) -> u64 {
    p.with_world(|w| w.flushes())
}

#[track_caller]
fn power_safe(r: &DurableReceipt) {
    assert_eq!(r.class(), DurabilityClass::PowerSafe, "{r:?}");
}

#[track_caller]
fn flushed(r: &DurableReceipt) {
    assert_eq!(r.class(), DurabilityClass::FlushRequired, "{r:?}");
}

#[track_caller]
fn stopped<T: std::fmt::Debug>(r: Result<T, Error>) {
    match r {
        Err(Error::Poisoned { first }) => {
            assert_eq!(first.reason, Some(Reason::BackupFailed), "{first:?}");
        }
        other => panic!("not stopped for the backup: {other:?}"),
    }
}

#[track_caller]
fn in_doubt_for_the_backup(e: &Error) {
    match e {
        Error::DurabilityUnknown { ctx, .. } => {
            assert_eq!(ctx.reason(), Some(Reason::BackupFailed), "{e:?}");
        }
        other => panic!("not in doubt: {other:?}"),
    }
    assert!(e.to_string().contains("backup has failed"), "{e}");
}

type Said = Result<(DurabilityClass, ReceiptLabel), Error>;

/// The ways to make a write durable.
const WAYS: usize = 8;

/// The `i`-th way, with its name: what its receipt says, or its error.
fn way(s: &S, i: usize, round: u8) -> (&'static str, Said) {
    let said = |r: Result<DurableReceipt, Error>| {
        r.map(|r| {
            if r.class() == DurabilityClass::FlushRequired {
                assert!(r.data_synced(), "{r:?}");
            }
            (r.class(), r.label())
        })
    };
    let block = [round; B];
    let wal = s.append_region("log").unwrap();
    let pages = s.page_region("pages").unwrap();
    match i {
        0 => (
            "append, sync_through",
            said(wal.append(&block).and_then(|t| wal.sync_through(&t))),
        ),
        1 => (
            "append_durable",
            said(wal.append_durable(&block).map(|(_, r)| r)),
        ),
        2 => (
            "write_durable",
            said(pages.write_durable(pages.pos(0).unwrap(), &block)),
        ),
        3 => {
            let mut b = pages.batch();
            b.write(pages.pos(4096).unwrap(), &block).unwrap();
            b.write(pages.pos(8192).unwrap(), &block).unwrap();
            ("page batch", said(b.commit()))
        }
        4 => ("slot", said(s.slot("slot").unwrap().commit(&[round; 100]))),
        5 => {
            let tree = s.shadow_region("tree").unwrap();
            let mut txn = tree.begin().unwrap();
            txn.write(0, &block).unwrap();
            ("shadow", said(txn.commit(b"root").map(|c| c.receipt)))
        }
        6 => {
            let set = StoreSet::new([s.clone()]).unwrap();
            let t = wal.append(&block).unwrap();
            let mut each = set.barrier_each(&[&t]).unwrap().into_vec();
            ("set", said(each.remove(0)))
        }
        _ => {
            let mut sub = s.submitter(SubmitterConfig::default()).unwrap();
            let mut buf = sub.take_buf(B).unwrap();
            buf.as_mut_slice().copy_from_slice(&block);
            let _pos = sub.append(&wal, buf, WriteMode::Durable, 1).unwrap();
            let c = sub.wait(1).unwrap().next().unwrap();
            let r = match c.outcome {
                Err(e) => Err(e),
                Ok(Done::Written(w)) => said(Ok(w.receipt.unwrap())),
                Ok(other) => panic!("{other:?}"),
            };
            ("submitter", r)
        }
    }
}

fn every_way(s: &S, round: u8) -> Vec<(&'static str, Said)> {
    (0..WAYS).map(|i| way(s, i, round)).collect()
}

/// A store with a region of every kind.
fn full(p: &SimPlatform, trust: Trust) -> S {
    let s = create(p, trust);
    let _wal = log(&s);
    let _pages = s.provision_page_region("pages", 1 << 20).unwrap();
    let _slot = s.provision_slot("slot").unwrap();
    let _tree = s.provision_shadow_region("tree", 64).unwrap();
    s
}

/// While the health is good nothing changes: `PowerSafe`, and no flush.
#[test]
fn test_a_good_drive_costs_no_flush() {
    let p = sim();
    let s = full(&p, Trust::default());
    let before = flushes(&p);
    for (name, r) in every_way(&s, 1) {
        assert_eq!(r.unwrap().0, DurabilityClass::PowerSafe, "{name}");
    }
    assert_eq!(flushes(&p), before);
    assert_eq!(p.with_world(|w| w.looks()), 0, "asked before one was due");
    let h = s.health();
    assert_eq!((h.state, h.unread), (HealthState::Good, None));
    assert_eq!(p.with_world(|w| w.looks()), 1);
}

/// Health unknown for a minute: every way flushes, and says so; the next
/// good look brings `PowerSafe` back.
#[test]
fn test_an_unread_health_flushes_every_way() {
    let p = sim();
    let s = full(&p, Trust::default());
    unreadable(&p, Some(13));
    pass(&p, STALE);
    for (round, back) in [(1, false), (2, true)] {
        if back {
            unreadable(&p, None);
            assert_eq!(s.health().state, HealthState::Good);
        }
        for i in 0..WAYS {
            let before = flushes(&p);
            let (name, r) = way(&s, i, round);
            let (class, label) = r.unwrap();
            assert_eq!(label, ReceiptLabel::Evidence, "{name}");
            if back {
                assert_eq!(class, DurabilityClass::PowerSafe, "{name}");
                assert_eq!(flushes(&p), before, "{name}");
            } else {
                assert_eq!(class, DurabilityClass::FlushRequired, "{name}");
                assert!(flushes(&p) > before, "{name}: not flushed");
            }
        }
        if !back {
            let h = s.health();
            assert_eq!(h.state, HealthState::Unknown);
            assert!(matches!(h.unread, Some(HealthUnread::Failed(e)) if e.code == 13));
            assert!(h.last_good.unwrap() >= Duration::from_millis(STALE));
            assert!(s.poisoned().is_none(), "a look that failed stopped a store");
        }
    }
}

/// A barrier that comes once the health is unknown, for a write made before:
/// each kind flushes, its receipt says so, and a power cut on a drive whose
/// backup had failed takes nothing.
#[test]
fn test_barriers_flush_once_the_health_is_unknown() {
    for way in 0..3 {
        let p = passing_flushes();
        let s = full(&p, Trust::default());
        let pages = s.page_region("pages").unwrap();
        p.with_world(|w| w.drive_health(0).reports_cache = true);
        fail_backup(&p);
        unreadable(&p, Some(5));
        let t = pages.write(pages.pos(0).unwrap(), &[7; B]).unwrap();
        pass(&p, STALE);
        let before = flushes(&p);
        let mut sub = s.submitter(SubmitterConfig::default()).unwrap();
        let done = |sub: &mut store_io_engine::Submitter<SimPlatform>| {
            sub.wait(1).unwrap().next().unwrap().outcome.unwrap()
        };
        match way {
            0 => {
                let set = StoreSet::new([s.clone()]).unwrap();
                let mut each = set.barrier_each(&[&t]).unwrap().into_vec();
                let r = each.remove(0).unwrap();
                flushed(&r);
                assert!(r.data_synced(), "{r:?}");
            }
            1 => {
                sub.barrier(&t, 1).unwrap();
                match done(&mut sub) {
                    Done::Synced(r) => flushed(&r),
                    other => panic!("{other:?}"),
                }
            }
            _ => {
                sub.barrier_all(1).unwrap();
                assert!(matches!(done(&mut sub), Done::Flushed));
            }
        }
        assert_eq!(flushes(&p), before + 1, "way {way}");
        drop((sub, pages, s));
        p.with_world(|w| w.crash(&CrashMode::LoseAll));
        let s = Store::open_readonly(p, Path::new("/s"), StoreOptions::default()).unwrap();
        let pages = s.page_region("pages").unwrap();
        let mut buf = vec![0; B];
        let _n = pages.read(pages.pos(0).unwrap(), &mut buf).unwrap();
        assert_eq!(buf, [7; B], "way {way}: lost");
    }
}

/// The store's own writes, while the health is not known: with a flush, so
/// a region made then outlives a power cut on a drive whose backup had
/// failed.
#[test]
fn test_a_region_made_while_the_health_is_unknown_is_flushed() {
    let p = passing_flushes();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    p.with_world(|w| w.drive_health(0).reports_cache = true);
    fail_backup(&p);
    unreadable(&p, Some(5));
    pass(&p, STALE);
    let _new = s.provision_append_region("new", B as u64).unwrap();
    drop((wal, s));
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let s = Store::open_readonly(p, Path::new("/s"), StoreOptions::default()).unwrap();
    assert!(s.append_region("new").is_ok(), "made, and lost");
}

/// What the simulator's drive does with a flush once its backup has failed:
/// nothing where it reports no cache, its work where it does.
#[test]
fn test_a_flush_helps_only_where_the_drive_reports_its_cache() {
    for reports in [false, true] {
        let p = passing_flushes();
        let s = create(&p, Trust::default().with_override_refusal(true));
        let wal = log(&s);
        p.with_world(|w| w.drive_health(0).reports_cache = reports);
        fail_backup(&p);
        pass(&p, STALE);
        let before = flushes(&p);
        let _r = wal.append_durable(&[1; B]).unwrap();
        assert!(flushes(&p) > before);
        drop((wal, s));
        p.with_world(|w| w.crash(&CrashMode::LoseAll));
        let s = Store::open_readonly(p, Path::new("/s"), StoreOptions::default()).unwrap();
        let mut buf = vec![0; B];
        let read = s.append_region("log").unwrap().read(0, &mut buf);
        assert_eq!(read.is_ok() && buf == [1; B], reports);
    }
}

/// An append acknowledged as `PowerSafe` (no flush) is not taken for flushed
/// once the health is unknown.
#[test]
fn test_what_was_durable_by_the_drive_alone_is_flushed_again() {
    let p = sim();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    let t = wal.append(&[1; B]).unwrap();
    power_safe(&wal.sync_through(&t).unwrap());
    unreadable(&p, Some(5));
    pass(&p, STALE);
    let before = flushes(&p);
    flushed(&wal.sync_through(&t).unwrap());
    assert_eq!(flushes(&p), before + 1);
    flushed(&wal.sync_through(&t).unwrap());
    assert_eq!(flushes(&p), before + 1, "flushed twice for one write");
}

/// The backup fails: with default trust each way to write is refused from
/// the first look on, with the reason; everything already there can be read
/// and exported; close writes no clean end.
#[test]
fn test_a_failed_backup_stops_every_way() {
    for i in 0..WAYS {
        let p = sim();
        let s = full(&p, Trust::default());
        for (name, r) in every_way(&s, 1) {
            assert_eq!(r.unwrap().0, DurabilityClass::PowerSafe, "{name}");
        }
        fail_backup(&p);
        pass(&p, STALE);
        // The way that meets it first: its write is made, and not durable.
        let (name, first) = way(&s, i, 9);
        match first {
            // A submitter does not block: it flushes, and the look it
            // started finds the failure.
            Ok((class, _)) => {
                assert_eq!((name, class), ("submitter", DurabilityClass::FlushRequired));
                assert_eq!(s.health().state, HealthState::BackupFailed);
            }
            // (A shadow commit's pages meet it first: its root is not
            // written.)
            Err(Error::Poisoned { first }) => {
                assert_eq!(first.reason, Some(Reason::BackupFailed), "{name}");
            }
            Err(e @ Error::DurabilityUnknown { .. }) => {
                assert!(matches!(name, "slot" | "shadow"), "{name}");
                in_doubt_for_the_backup(&e);
            }
            other => panic!("{name}: {other:?}"),
        }
        let written = p.with_world(|w| w.writes());
        let wal = s.append_region("log").unwrap();
        let pages = s.page_region("pages").unwrap();
        stopped(wal.append(&[2; B]));
        stopped(s.slot("slot").unwrap().commit(b"no"));
        stopped(pages.write_durable(pages.pos(0).unwrap(), &[2; B]));
        stopped(s.provision_append_region("more", 1 << 20));
        assert_eq!(
            p.with_world(|w| w.writes()),
            written,
            "{name}: written after"
        );
        // Reads go on.
        let mut buf = vec![0; B];
        let _n = wal.read(0, &mut buf).unwrap();
        assert_eq!(buf, [1; B]);
        assert_eq!(s.slot("slot").unwrap().read().unwrap().unwrap(), [1; 100]);
        let h = s.health();
        assert_eq!(h.state, HealthState::BackupFailed);
        let text = s.append_region("log").unwrap().append(&[3; B]).unwrap_err();
        assert!(text.to_string().contains("backup has failed"), "{text}");
    }
}

/// A slot's new version or a root that is written when the failure is met
/// may be what the next open finds: told as unknown, never as refused.
#[test]
fn test_a_commit_written_when_the_failure_is_met_is_in_doubt() {
    for root in [false, true] {
        let p = sim();
        let s = full(&p, Trust::default());
        fail_backup(&p);
        // A minute goes by while the block is on its way.
        let world = p.clone();
        p.with_world(|w| {
            w.set_submit_probe(Some(Arc::new(move || pass(&world, STALE))));
        });
        let r = if root {
            // No page to write: the root's write is the first.
            let txn = s.shadow_region("tree").unwrap().begin().unwrap();
            txn.commit(b"root").map(|c| c.receipt)
        } else {
            s.slot("slot").unwrap().commit(b"new")
        };
        p.with_world(|w| w.set_submit_probe(None));
        in_doubt_for_the_backup(&r.unwrap_err());
        stopped(s.append_region("log").unwrap().append(&[2; B]));
    }
}

/// Asking stops the store too, before any write meets the failure.
#[test]
fn test_asking_finds_the_failure_and_stops_the_store() {
    let p = sim();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    fail_backup(&p);
    let _t = wal.append(&[1; B]).unwrap();
    assert!(s.poisoned().is_none());
    assert_eq!(s.health().state, HealthState::BackupFailed);
    let first = s.poisoned().unwrap();
    assert_eq!(first.reason, Some(Reason::BackupFailed));
    stopped(wal.append(&[2; B]));
}

/// A look that no write waited for finds the failure, and the next to write
/// is the store itself, for a new region: refused, and the region is not
/// there, now or in the file; or in doubt, and not there now.
#[test]
fn test_a_failed_backup_stops_the_stores_own_writes() {
    let p = sim();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    fail_backup(&p);
    pass(&p, DUE);
    // Starts the look, and goes on under the last one.
    match wal.append_durable(&[1; B]) {
        Ok((_, r)) => power_safe(&r),
        Err(e) => return stopped(Err::<(), _>(e)),
    }
    for n in 0..100 {
        let name = format!("r{n}");
        let made = s.provision_append_region(&name, B as u64);
        if let Err(e) = made {
            // The answer may come while one of the region's blocks is on
            // its way: then the region may be in the file after all.
            let refused = matches!(e, Error::Poisoned { .. });
            if refused {
                stopped(Err::<(), _>(e));
            } else {
                in_doubt_for_the_backup(&e);
            }
            stopped(wal.append(&[2; B]));
            assert!(s.append_region(&name).is_err());
            drop((wal, s));
            let s = Store::open_readonly(p, Path::new("/s"), StoreOptions::default()).unwrap();
            assert!(s.append_region("log").is_ok());
            assert!(!refused || s.append_region(&name).is_err());
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the look's answer stopped nothing");
}

/// A power-safe drive under a system that passes flushes on to it (Windows
/// does; Linux sends none to a drive that reports no volatile cache, as the
/// simulator's own evidence says).
fn passing_flushes() -> SimPlatform {
    let p = sim();
    let mut ev = {
        let s = create(&p, Trust::default());
        s.report().evidence.clone()
    };
    ev.device.os_cache_mode = OsCacheMode::WriteBack;
    let p = sim();
    p.with_world(|w| w.set_evidence(Some(ev)));
    p
}

/// The caller had allowed such a drive: the store goes on, with flushes, and
/// every receipt says so.
#[test]
fn test_an_allowed_drive_goes_on_and_says_so() {
    let id = CertId(7);
    let over = ReceiptLabel::Overridden(ReasonSet::new().with(Reason::BackupFailed));
    let overrides = Trust::default().with_override_refusal(true);
    for (p, trust, class, label) in [
        (sim(), overrides.clone(), DurabilityClass::Unsafe, over),
        (
            passing_flushes(),
            overrides,
            DurabilityClass::Unverified,
            over,
        ),
        (
            passing_flushes(),
            Trust::default().with_attestation(id),
            DurabilityClass::FlushRequired,
            ReceiptLabel::Attested(id),
        ),
    ] {
        let s = full(&p, trust);
        let pages = s.page_region("pages").unwrap();
        let old = pages.write_durable(pages.pos(0).unwrap(), &[1; B]).unwrap();
        power_safe(&old);
        fail_backup(&p);
        pass(&p, STALE);
        let before = flushes(&p);
        for (name, r) in every_way(&s, 3) {
            assert_eq!(r.unwrap(), (class, label), "{name}");
        }
        assert!(flushes(&p) >= before + WAYS as u64);
        assert_eq!(s.health().state, HealthState::BackupFailed);
        assert!(s.poisoned().is_none());
        // Nor does an older receipt speak for what the drive takes now.
        let t = pages.write(pages.pos(0).unwrap(), &[4; B]).unwrap();
        assert!(!old.covers(&t));
        assert!(pages.sync_through(&t).unwrap().covers(&t));
    }
    // Nobody's word makes a flush reach a drive the system sends none.
    let p = sim();
    let s = create(&p, Trust::default().with_attestation(id));
    let wal = log(&s);
    fail_backup(&p);
    pass(&p, STALE);
    stopped(wal.append_durable(&[1; B]));
}

/// The drive now reports a volatile cache: where the system passes flushes
/// on they count again, and the store goes on without anybody's word for it.
#[test]
fn test_a_drive_that_owns_up_to_its_cache_is_flushed() {
    for (p, goes_on) in [(passing_flushes(), true), (sim(), false)] {
        p.with_world(|w| w.drive_health(0).reports_cache = true);
        let s = create(&p, Trust::default());
        let wal = log(&s);
        fail_backup(&p);
        pass(&p, STALE);
        let r = wal.append_durable(&[1; B]);
        if goes_on {
            let r = r.unwrap().1;
            flushed(&r);
            assert_eq!(r.label(), ReceiptLabel::Evidence);
            drop((wal, s));
            p.with_world(|w| w.crash(&CrashMode::LoseAll));
            let s = Store::open_readonly(p, Path::new("/s"), StoreOptions::default()).unwrap();
            let mut buf = vec![0; B];
            let _n = s.append_region("log").unwrap().read(0, &mut buf).unwrap();
            assert_eq!(buf, [1; B], "acknowledged after the failure, and lost");
        } else {
            stopped(r);
        }
    }
}

/// A new open of a drive with a failed backup is refused too, and reading it
/// is not.
#[test]
fn test_an_open_after_the_failure() {
    let p = sim();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    let (_t, r) = wal.append_durable(&[1; B]).unwrap();
    power_safe(&r);
    fail_backup(&p);
    drop((wal, s));
    let open = |o: StoreOptions| Store::open(p.clone(), Path::new("/s"), o);
    let e = open(StoreOptions::default()).unwrap_err();
    assert!(e.to_string().contains("backup"), "{e}");
    let s = Store::open_readonly(p.clone(), Path::new("/s"), StoreOptions::default()).unwrap();
    assert_eq!(s.health().state, HealthState::NotNeeded);
    let mut buf = vec![0; B];
    let _n = s.append_region("log").unwrap().read(0, &mut buf).unwrap();
    assert_eq!(buf, [1; B]);
}

/// A drive that never answers holds up nobody: receipts go on under the last
/// good look, then with flushes, and close does not wait.
#[test]
fn test_a_look_that_hangs_holds_up_nobody() {
    let p = sim();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    let (hold, held) = channel::<()>();
    let held = Mutex::new(held);
    let (at, there) = channel();
    let at = Mutex::new(at);
    p.with_world(|w| {
        w.set_look_probe(Some(Arc::new(move || {
            at.lock().unwrap().send(()).unwrap();
            let _dropped = held.lock().unwrap().recv();
        })));
    });
    pass(&p, DUE);
    power_safe(&wal.append_durable(&[1; B]).unwrap().1);
    there.recv().unwrap();
    pass(&p, STALE - DUE - 1);
    power_safe(&wal.append_durable(&[2; B]).unwrap().1);
    pass(&p, 1);
    flushed(&wal.append_durable(&[3; B]).unwrap().1);
    // Closing writes its last record, flushed, and waits for no look.
    drop((wal, s));
    assert!(there.try_recv().is_err(), "a second look beside the first");
    drop(hold);
}

/// Stores opened one after the other on a drive that never answers: one look
/// stays out, not one for each of them.
#[test]
fn test_a_silent_drive_gathers_no_threads() {
    let p = sim();
    let (hold, held) = channel::<()>();
    let held = Mutex::new(held);
    let s = create(&p, Trust::default());
    drop((log(&s), s));
    p.with_world(|w| {
        w.set_look_probe(Some(Arc::new(move || {
            let _dropped = held.lock().unwrap().recv();
        })));
    });
    let before = p.with_world(|w| w.looks());
    for i in 0..5 {
        let s = Store::open(p.clone(), Path::new("/s"), StoreOptions::default()).unwrap();
        let wal = s.append_region("log").unwrap();
        let _at = wal.resume_at(0).unwrap();
        pass(&p, DUE);
        power_safe(&wal.append_durable(&[i; B]).unwrap().1);
        pass(&p, STALE - DUE);
        flushed(&wal.append_durable(&[i; B]).unwrap().1);
    }
    while p.with_world(|w| w.looks()) == before {
        std::thread::yield_now();
    }
    assert_eq!(p.with_world(|w| w.looks()) - before, 1);
    drop(hold);
}

/// The program ends while a drive has not answered: in a process of its own,
/// which ends with a look still out.
#[test]
fn test_a_look_that_hangs_holds_up_no_end_of_the_program() {
    let me = std::env::current_exe().unwrap();
    let out = std::process::Command::new(me)
        .args(["--exact", "ends_with_a_look_out", "--ignored"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
}

#[test]
#[ignore = "run by the test above, in a process of its own"]
fn ends_with_a_look_out() {
    let p = sim();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    let (at, there) = channel();
    let at = Mutex::new(at);
    p.with_world(|w| {
        w.set_look_probe(Some(Arc::new(move || {
            at.lock().unwrap().send(()).unwrap();
            loop {
                std::thread::park();
            }
        })));
    });
    pass(&p, DUE);
    power_safe(&wal.append_durable(&[1; B]).unwrap().1);
    there.recv().unwrap();
}

/// The machine slept through the night: the first receipt after it rests on
/// a new look.
#[test]
fn test_sleep_counts() {
    let p = sim();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    p.with_world(|w| w.sleep(8 * 3_600_000));
    power_safe(&wal.append_durable(&[1; B]).unwrap().1);
    assert_eq!(p.with_world(|w| w.looks()), 1);
    p.with_world(|w| w.sleep(8 * 3_600_000));
    fail_backup(&p);
    stopped(wal.append_durable(&[2; B]));
}

/// The report names how far each append region had been made durable when
/// the last good look began, and no byte that is only written.
#[test]
fn test_the_report_names_what_was_durable_at_the_last_good_look() {
    let p = sim();
    let s = create(&p, Trust::default());
    let (wal, other) = (log(&s), s.provision_append_region("other", 1 << 20));
    let other = other.unwrap();
    let ends = || -> Vec<u64> { s.health().durable.iter().map(|d| d.end).collect() };
    assert_eq!(ends(), [0, 0]);
    let _pos = wal.append_durable(&[1; B]).unwrap();
    let _pos = other.append_durable(&[1; 2 * B]).unwrap();
    let ticket = wal.append(&[2; B]).unwrap();
    assert_eq!(ends(), [B as u64, 2 * B as u64]);
    let _receipt = wal.sync_through(&ticket).unwrap();
    unreadable(&p, Some(5));
    assert_eq!(ends(), [B as u64, 2 * B as u64], "no good look since");
    unreadable(&p, None);
    assert_eq!(ends(), [2 * B as u64, 2 * B as u64]);
    fail_backup(&p);
    let _lost = wal.append(&[3; B]).unwrap();
    assert_eq!(ends(), [2 * B as u64, 2 * B as u64]);
}

/// What the report promises: whatever step the backup fails at and the power
/// is cut after, each region holds all that was durable when the last good
/// look began. And without the failure nothing acknowledged is lost.
#[test]
fn test_a_power_cut_keeps_what_the_report_names() {
    for at in 0..12u64 {
        let p = sim();
        let s = create(&p, Trust::default());
        let wal = log(&s);
        p.with_world(|w| {
            let now = w.writes();
            w.drive_health(0).backup_fails = Some(now + at);
        });
        let mut acked = 0u64;
        for n in 0..12u8 {
            pass(&p, DUE / 2);
            match wal.append_durable(&[n + 1; B]) {
                Ok((_, r)) => acked = r.durable_through(),
                Err(e) => {
                    stopped::<()>(Err(e));
                    break;
                }
            }
            // The look this write may have started, ended.
            let _state = s.health();
        }
        let h = s.health();
        assert_eq!(h.state, HealthState::BackupFailed, "at {at}");
        let safe = h.durable.iter().map(|d| d.end).max().unwrap_or(0);
        assert!(safe <= acked);
        drop((wal, s));
        p.with_world(|w| w.crash(&CrashMode::LoseAll));
        let s = Store::open_readonly(p.clone(), Path::new("/s"), StoreOptions::default()).unwrap();
        let wal = s.append_region("log").unwrap();
        for n in 0..safe / B as u64 {
            let mut buf = vec![0; B];
            let _n = wal.read(n * B as u64, &mut buf).unwrap();
            assert_eq!(buf, vec![n as u8 + 1; B], "at {at}, block {n} of {safe}");
        }
    }
}

/// One of two drives fails: only its store stops, and the other's receipt
/// stands.
#[test]
fn test_only_the_failed_drives_store_stops() {
    let p = SimPlatform::new(SimConfig::power_safe(5).with_device(DeviceKind::PowerSafe));
    p.with_world(|w| w.place("/b", 1));
    let make =
        |dir: &str| Store::create(p.clone(), Path::new(dir), StoreOptions::default()).unwrap();
    let (a, b) = (make("/a"), make("/b"));
    let (ra, rb) = (log(&a), log(&b));
    p.with_world(|w| w.drive_health(1).backup_fails = Some(0));
    pass(&p, STALE);
    let set = StoreSet::new([a.clone(), b.clone()]).unwrap();
    let (ta, tb) = (ra.append(&[1; B]).unwrap(), rb.append(&[2; B]).unwrap());
    let mut out = set.barrier_each(&[&ta, &tb]).unwrap().into_vec();
    stopped(out.remove(1));
    power_safe(&out.remove(0).unwrap());
    power_safe(&ra.append_durable(&[3; B]).unwrap().1);
    assert_eq!(a.health().state, HealthState::Good);
    assert_eq!(b.health().state, HealthState::BackupFailed);
}

/// A region that forces its flushes has them whatever the health, and stops
/// with its store.
#[test]
fn test_a_forced_region_goes_the_same_way() {
    let p = sim();
    let s = create(&p, Trust::default());
    let wal = s.provision_append_region("log", 1 << 20).unwrap();
    wal.set_force_data_sync(true);
    let before = flushes(&p);
    power_safe(&wal.append_durable(&[1; B]).unwrap().1);
    assert_eq!(flushes(&p), before + 1);
    unreadable(&p, Some(5));
    pass(&p, STALE);
    flushed(&wal.append_durable(&[2; B]).unwrap().1);
    assert_eq!(flushes(&p), before + 2, "one flush, not two");
    unreadable(&p, None);
    fail_backup(&p);
    assert_eq!(s.health().state, HealthState::BackupFailed);
    stopped(wal.append_durable(&[3; B]));
}

/// A store whose class does not rest on the drive's health asks nothing.
#[test]
fn test_other_stores_ask_nothing() {
    let p = SimPlatform::new(SimConfig::volatile(3));
    let s = create(&p, Trust::default());
    let wal = log(&s);
    pass(&p, STALE);
    flushed(&wal.append_durable(&[1; B]).unwrap().1);
    let h = s.health();
    assert_eq!((h.state, h.last_good), (HealthState::NotNeeded, None));
    assert_eq!(p.with_world(|w| w.looks()), 0);
}

/// A directory goes the same way: `FlushRequired` while the health is not
/// known, and no more changes once the backup has failed.
#[test]
fn test_a_directory_goes_the_same_way() {
    let p = sim();
    let mut opts = DirectoryOptions::default();
    opts.create = true;
    let d = Directory::open(p.clone(), Path::new("/d"), &opts).unwrap();
    assert_eq!(d.health().state, HealthState::NotNeeded);
    let class = |r: Result<store_io_engine::DirectoryReceipt, Error>| r.unwrap().class;
    assert_eq!(
        class(d.replace("a", b"1")),
        Some(DurabilityClass::PowerSafe)
    );
    unreadable(&p, Some(5));
    pass(&p, STALE);
    assert_eq!(
        class(d.replace("a", b"2")),
        Some(DurabilityClass::FlushRequired)
    );
    assert_eq!(class(d.sync()), Some(DurabilityClass::FlushRequired));
    unreadable(&p, None);
    fail_backup(&p);
    // A minute goes by while the file is written: in place, and not known to
    // be durable.
    let world = p.clone();
    p.with_world(|w| {
        w.set_submit_probe(Some(Arc::new(move || pass(&world, STALE))));
    });
    let e = d.replace("a", b"3").unwrap_err();
    p.with_world(|w| w.set_submit_probe(None));
    in_doubt_for_the_backup(&e);
    stopped(d.replace("a", b"4"));
    stopped(d.remove("a"));
    stopped(d.sync());
    assert_eq!(d.read("a").unwrap(), b"3");
    assert_eq!(d.health().state, HealthState::BackupFailed);
}

/// A failure found before a change begins refuses it: nothing is changed.
#[test]
fn test_a_change_is_refused_where_the_failure_is_found_first() {
    type Change = fn(&Directory<SimPlatform>) -> Result<(), Error>;
    let changes: [Change; 3] = [
        |d| d.replace("a", b"2").map(drop),
        |d| {
            d.replace_batch(&[("a", b"2")])
                .map(drop)
                .map_err(Error::from)
        },
        |d| d.remove("a").map(drop),
    ];
    for change in changes {
        let p = sim();
        let mut opts = DirectoryOptions::default();
        opts.create = true;
        let d = Directory::open(p.clone(), Path::new("/d"), &opts).unwrap();
        let _r = d.replace("a", b"1").unwrap();
        fail_backup(&p);
        pass(&p, STALE);
        stopped(change(&d));
        assert_eq!(d.read("a").unwrap(), b"1");
    }
    for root in [false, true] {
        let p = sim();
        let s = full(&p, Trust::default());
        // A page of its own, so that the commit has more than its root to
        // write.
        let tree = s.shadow_region("tree").unwrap();
        let mut txn = tree.begin().unwrap();
        txn.write(0, &vec![7; tree.page_size()]).unwrap();
        fail_backup(&p);
        pass(&p, STALE);
        let writes = p.with_world(|w| w.writes());
        stopped(if root {
            txn.commit(b"root").map(drop)
        } else {
            s.slot("slot").unwrap().commit(b"new").map(drop)
        });
        assert_eq!(p.with_world(|w| w.writes()), writes, "root {root}");
    }
}

/// A failure that another call on the handle finds while a change writes
/// its file stops that change before its rename: the old file stays.
#[test]
fn test_a_failure_another_call_finds_stops_a_change_before_its_rename() {
    type Change = fn(&Directory<SimPlatform>) -> Result<(), Error>;
    let changes: [Change; 2] = [
        |d| d.replace("a", b"2").map(drop),
        |d| {
            d.replace_batch(&[("a", b"2")])
                .map(drop)
                .map_err(Error::from)
        },
    ];
    for change in changes {
        let p = sim();
        let mut opts = DirectoryOptions::default();
        opts.create = true;
        let d = Arc::new(Directory::open(p.clone(), Path::new("/d"), &opts).unwrap());
        let _r = d.replace("a", b"1").unwrap();
        fail_backup(&p);
        let (world, other) = (p.clone(), Arc::clone(&d));
        p.with_world(|w| {
            w.set_submit_probe(Some(Arc::new(move || {
                pass(&world, STALE);
                stopped(other.sync());
            })));
        });
        let changed = change(&d);
        p.with_world(|w| w.set_submit_probe(None));
        stopped(changed);
        assert_eq!(d.read("a").unwrap(), b"1");
    }
}

/// A batch that stops at a busy name says that what it renamed before is
/// durable: not on a drive whose backup is known to have failed.
#[test]
fn test_a_batch_that_stops_partway_asks_the_drive_too() {
    for failed in [false, true] {
        let p = sim();
        p.with_world(|w| {
            w.set_renames_by_name(false);
            w.set_refusals_known(true);
        });
        let mut opts = DirectoryOptions::default();
        opts.create = true;
        let d = Directory::open(p.clone(), Path::new("/d"), &opts).unwrap();
        let _r = d.replace_batch(&[("a", b"1"), ("b", b"1")]).unwrap();
        if failed {
            // Found while the batch is written.
            fail_backup(&p);
            let world = p.clone();
            p.with_world(|w| {
                w.set_submit_probe(Some(Arc::new(move || pass(&world, STALE))));
            });
        }
        p.with_world(|w| {
            let busy = OsError {
                code: 303,
                source: OsErrorSource::Win32,
            };
            let second = w.replace_renames() + 2;
            w.set_fail_rename(Some((second, busy)));
        });
        let e = d.replace_batch(&[("a", b"2"), ("b", b"2")]).unwrap_err();
        p.with_world(|w| w.set_submit_probe(None));
        assert_eq!(e.renamed, 1, "{e:?}");
        if failed {
            in_doubt_for_the_backup(&e.error);
            stopped(d.replace("a", b"3"));
        } else {
            assert_eq!(e.error, Error::partly_applied(1, NotWrittenCause::NameBusy),);
        }
        assert_eq!(d.read("a").unwrap(), b"2");
        assert_eq!(d.read("b").unwrap(), b"1");
    }
}

/// What a store writes of its own accord, each on a store made for it: its
/// name, what is done before the health is lost, the write, and whether an
/// open finds it.
type Own = (&'static str, fn(&S) -> bool, fn(&S));

const LOG: u64 = 1 << 20;

const OWN: [Own; 5] = [
    (
        "recycle",
        |s| s.append_region("log").unwrap().generation().get() == 2,
        |s| drop(s.append_region("log").unwrap().recycle().unwrap()),
    ),
    (
        "release",
        |s| s.append_region("log").is_err(),
        |s| s.append_region("log").unwrap().release().unwrap(),
    ),
    (
        "growth",
        |s| s.append_region("log").unwrap().capacity() == 2 * LOG,
        |s| {
            let _size = s.append_region("log").unwrap().grow(2 * LOG).unwrap();
        },
    ),
    (
        "accept_older",
        |s| !s.page_region("pages").unwrap().may_be_older(),
        |s| s.page_region("pages").unwrap().accept_older().unwrap(),
    ),
    (
        "accept_rollback",
        |s| s.shadow_region("tree").unwrap().rollback().is_none(),
        |s| {
            let _version = s.shadow_region("tree").unwrap().accept_rollback().unwrap();
        },
    ),
];

/// A store with a page region and a shadow region that both rest on an
/// older header, on a drive that keeps its cache by flushes alone from the
/// next write on.
fn older() -> (SimPlatform, S) {
    let p = passing_flushes();
    let s = full(&p, Trust::default());
    let tree = |s: &S, root: &[u8]| {
        let txn = s.shadow_region("tree").unwrap().begin().unwrap();
        let _commit = txn.commit(root).unwrap();
    };
    format2_util::tear_what_changes(&p, "/s", &s, |s| {
        drop(s.page_region("pages").unwrap().recycle().unwrap());
    });
    tree(&s, b"one");
    format2_util::tear_what_changes(&p, "/s", &s, |s| tree(s, b"two"));
    drop(s);
    let s = Store::open(p.clone(), Path::new("/s"), StoreOptions::default()).unwrap();
    p.with_world(|w| w.drive_health(0).reports_cache = true);
    fail_backup(&p);
    unreadable(&p, Some(5));
    (p, s)
}

/// Headers and table pages go the way of the data: once the health is not
/// known they are flushed, whichever call writes them.
#[test]
fn test_the_stores_own_writes_are_flushed_once_the_health_is_unknown() {
    // Before the call, or while its first write is on its way.
    for late in [false, true] {
        for (name, there, write) in OWN {
            let (p, s) = older();
            assert!(!there(&s), "{name}: there before");
            if late {
                let world = p.clone();
                p.with_world(|w| {
                    w.set_submit_probe(Some(Arc::new(move || pass(&world, STALE))));
                });
            } else {
                pass(&p, STALE);
            }
            write(&s);
            p.with_world(|w| {
                w.set_submit_probe(None);
                w.cut_power();
            });
            drop(s);
            p.with_world(|w| w.crash(&CrashMode::LoseAll));
            let s = Store::open_readonly(p, Path::new("/s"), StoreOptions::default()).unwrap();
            assert!(there(&s), "{name}, late {late}: done, and lost");
        }
    }
}

/// The store stopped before each step of its own writes: a refusal
/// (`Poisoned`) changed nothing in the file, and the region still reads;
/// a change begun is in doubt (`DurabilityUnknown`), never refused.
#[test]
fn test_a_store_stopped_during_its_own_writes_says_what_may_have_changed() {
    let setup = || {
        let (p, s) = older();
        // The drive itself stays well: what is written is on the media.
        unreadable(&p, None);
        p.with_world(|w| *w.drive_health(0) = store_io_sim::DriveHealth::default());
        let wal = s.append_region("log").unwrap();
        assert_eq!(wal.resume_at(0).unwrap(), 0);
        let _kept = wal.append_durable(&[7; B]).unwrap();
        (p, s, wal)
    };
    // Not the growth: it fills space that no table names before it changes
    // anything.
    for name in [
        "recycle",
        "recycle_older",
        "release",
        "accept_older",
        "accept_rollback",
    ] {
        let steps = {
            let (p, s, _wal) = setup();
            format2_util::count_steps(&p, || tried(&s, name).unwrap()).1
        };
        let (mut refused, mut doubtful) = (0, 0);
        for at in 1..=steps {
            let (p, s, wal) = setup();
            let media = || format2_util::media_in(&p, "/s");
            let before = media();
            let r = format2_util::poison_before_step(&p, &s, at, || tried(&s, name));
            match r {
                Ok(()) => {}
                Err(Error::Poisoned { .. }) => {
                    refused += 1;
                    assert!(before == media(), "{name}, step {at}: refused, and changed");
                    let mut out = [0; B];
                    assert_eq!(wal.read(0, &mut out).unwrap(), B, "{name}, step {at}");
                    assert_eq!(out, [7; B], "{name}, step {at}");
                    let pages = s.page_region("pages").unwrap();
                    let _n = pages.read(pages.pos(0).unwrap(), &mut out).unwrap();
                }
                Err(Error::DurabilityUnknown { .. }) => doubtful += 1,
                Err(e) => panic!("{name}, step {at}: {e:?}"),
            }
        }
        // Two header writes: the second refused is in doubt.
        if name.starts_with("accept") || name == "recycle_older" {
            assert!(doubtful > 0, "{name}: {refused} refused of {steps}");
        }
    }
}

/// The write of `OWN` called `name`, or the recycle of the region that rests
/// on an older header, its error kept.
fn tried(s: &S, name: &str) -> Result<(), Error> {
    match name {
        "recycle" => s.append_region("log")?.recycle().map(drop),
        "recycle_older" => s.page_region("pages")?.recycle().map(drop),
        "release" => s.append_region("log")?.release(),
        "accept_older" => s.page_region("pages")?.accept_older(),
        "accept_rollback" => s.shadow_region("tree")?.accept_rollback().map(drop),
        other => panic!("{other}"),
    }
}

/// Refused with its gate closed (the store stopped after the call began):
/// the region opens again to reads, in both formats.
#[test]
fn test_a_recycle_or_release_refused_on_a_stopped_store_leaves_the_region_readable() {
    for format in [1, 2] {
        for release in [false, true] {
            let p = sim();
            let opts = StoreOptions::default().with_container_format(format);
            let s = Store::create(p.clone(), Path::new("/s"), opts).unwrap();
            let wal = s.provision_append_region("log", 1 << 20).unwrap();
            let _kept = wal.append_durable(&[7; B]).unwrap();
            fail_backup(&p);
            // As a look that a write started comes back: no call has met its
            // answer yet.
            s.look_alone();
            let r = if release {
                wal.clone().release()
            } else {
                wal.recycle().map(drop)
            };
            stopped(r);
            let mut out = [0; B];
            assert_eq!(wal.read(0, &mut out).unwrap(), B);
            assert_eq!(out, [7; B], "format {format}, release {release}");
        }
    }
}

/// A recycle or a release that may have been made (its flush failed): the
/// region stays closed, to reads too, for nobody knows whether its data is
/// still the region's.
#[test]
fn test_a_recycle_or_release_in_doubt_leaves_the_region_closed() {
    for format in [1, 2] {
        for release in [false, true] {
            let mut doubtful = 0;
            for k in 1.. {
                let p = SimPlatform::new(SimConfig::volatile(47));
                let opts = StoreOptions::default().with_container_format(format);
                let s = Store::create(p.clone(), Path::new("/s"), opts).unwrap();
                let wal = s.provision_append_region("log", 1 << 20).unwrap();
                let _kept = wal.append_durable(&[7; B]).unwrap();
                p.with_world(|w| w.faults_mut().fail_flush = Some(w.flushes() + k));
                let r = if release {
                    wal.clone().release()
                } else {
                    wal.recycle().map(drop)
                };
                match r {
                    Ok(()) => break,
                    Err(Error::DurabilityUnknown { .. }) => doubtful += 1,
                    Err(e) => panic!("format {format}, release {release}, flush {k}: {e:?}"),
                }
                let mut out = [0; B];
                assert!(
                    wal.read(0, &mut out).is_err(),
                    "format {format}, release {release}, flush {k}: still read"
                );
            }
            assert!(doubtful > 0, "format {format}, release {release}");
        }
    }
}

/// Passes every call on, the drive's backup failing before the `at`-th.
struct FailsAt<T> {
    to: T,
    p: SimPlatform,
    at: usize,
    calls: usize,
}

impl<T> FailsAt<T> {
    fn new(to: T, p: &SimPlatform, at: usize) -> Self {
        let p = p.clone();
        Self {
            to,
            p,
            at,
            calls: 0,
        }
    }

    fn next(&mut self) -> &mut T {
        self.calls += 1;
        if self.calls == self.at {
            fail_backup(&self.p);
            pass(&self.p, STALE);
        }
        &mut self.to
    }
}

impl<T: ImportSource> ImportSource for FailsAt<T> {
    fn header(&mut self) -> Result<ExportHeader, SinkError> {
        self.next().header()
    }
    fn next_region(&mut self) -> Result<Option<RegionInfo>, SinkError> {
        self.next().next_region()
    }
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, SinkError> {
        self.next().read(buf)
    }
}

impl<T: ExportSink> ExportSink for FailsAt<T> {
    fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
        self.next().begin(header)
    }
    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
        self.next().region(info)
    }
    fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
        self.next().data(chunk)
    }
    fn settle(&mut self) -> Result<(), SinkError> {
        self.next().settle()
    }
    fn end_region(&mut self) -> Result<(), SinkError> {
        self.next().end_region()
    }
    fn finish(&mut self) -> Result<(), SinkError> {
        self.next().finish()
    }
}

/// A backup restored onto a drive whose own backup fails, at whichever step
/// of the restore: the call says so, and no store is there under the name.
/// With no slot in it (whose commit alone would have the drive asked) and
/// with one.
#[test]
fn test_a_restore_ends_with_the_failure_it_met() {
    // One restore, the failure at `at`: its result, and the steps it took.
    let restore = |into: bool, slot: bool, at: usize| {
        let p = sim();
        let s = create(&p, Trust::default());
        let _kept = log(&s).append_durable(&[7; B]).unwrap();
        if slot {
            let _kept = s.provision_slot("m").unwrap().commit(b"kept").unwrap();
        }
        let (r, steps) = if into {
            let to = store_sink(p.clone(), Path::new("/to"), StoreSinkOptions::default());
            let mut to = FailsAt::new(to.unwrap(), &p, at);
            let r = s.export(&mut to).map(drop).map_err(|e| e.error);
            (r, to.calls)
        } else {
            let out = Path::new("/out");
            drop(p.open_dir(out, true).unwrap());
            let mut files = file_sink(p.clone(), out, FileSinkOptions::default()).unwrap();
            assert!(s.export(&mut files).unwrap().complete);
            let from = file_source(p.clone(), out, FileSourceOptions::default()).unwrap();
            let mut from = FailsAt::new(from, &p, at);
            let to = Path::new("/to");
            let r = import(p.clone(), to, &mut from, ImportOptions::default());
            (r.map(drop).map_err(|e| e.error), from.calls)
        };
        let there = Store::open_readonly(p, Path::new("/to"), StoreOptions::default());
        (r, steps, there)
    };
    for into in [false, true] {
        for slot in [false, true] {
            let (r, steps, there) = restore(into, slot, 0);
            r.unwrap();
            drop(there.unwrap());
            assert!(steps > 3, "{steps}");
            for at in 1..=steps {
                let case = format!("into a store {into}, slot {slot}, step {at} of {steps}");
                let (r, _, there) = restore(into, slot, at);
                let e = match r {
                    Err(e) => e,
                    Ok(()) => panic!("{case}: restored"),
                };
                let reason = match &e {
                    // Before the new store is made: refused as an open is.
                    Error::UnsafeDevice { reasons, .. } | Error::Unverified { reasons, .. } => {
                        reasons
                            .contains(Reason::BackupFailed)
                            .then_some(Reason::BackupFailed)
                    }
                    Error::Poisoned { first } => first.reason,
                    Error::DurabilityUnknown { ctx, .. } => ctx.reason(),
                    _ => None,
                };
                assert_eq!(reason, Some(Reason::BackupFailed), "{case}: {e:?}");
                assert!(matches!(there, Err(Error::NotFound { .. })), "{case}");
            }
        }
    }
}

/// Format 1 writes its headers another way.
#[test]
fn test_a_recycle_in_format_1_is_flushed_too() {
    let p = passing_flushes();
    let opts = StoreOptions::default().with_container_format(1);
    let s = Store::create(p.clone(), Path::new("/s"), opts).unwrap();
    let wal = s.provision_append_region("log", B as u64).unwrap();
    p.with_world(|w| w.drive_health(0).reports_cache = true);
    fail_backup(&p);
    unreadable(&p, Some(5));
    pass(&p, STALE);
    let generation = wal.recycle().unwrap().generation();
    p.with_world(|w| w.cut_power());
    drop((wal, s));
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let s = Store::open_readonly(p, Path::new("/s"), StoreOptions::default()).unwrap();
    assert_eq!(s.append_region("log").unwrap().generation(), generation);
}

/// The failure is found while a header is on its way: the call says that
/// the change is in doubt, and why.
#[test]
fn test_a_header_written_when_the_failure_is_met_is_in_doubt() {
    let p = sim();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    fail_backup(&p);
    let (other, asked) = (s.clone(), std::sync::Once::new());
    p.with_world(|w| {
        w.set_submit_probe(Some(Arc::new(move || {
            asked.call_once(|| {
                assert_eq!(other.health().state, HealthState::BackupFailed);
            });
        })));
    });
    let r = wal.recycle();
    p.with_world(|w| w.set_submit_probe(None));
    in_doubt_for_the_backup(&r.unwrap_err());
}

/// A receipt given without a flush speaks for the writes that the drive kept
/// by itself, never for one made once that was no longer known.
#[test]
fn test_an_old_receipt_covers_no_write_made_while_the_health_is_unknown() {
    let p = sim();
    let s = full(&p, Trust::default());
    let pages = s.page_region("pages").unwrap();
    let at = |n: u64| pages.pos(n * B as u64).unwrap();
    let plain = |n| pages.write(at(n), &[n as u8; B]).unwrap();
    let old = pages.write_durable(at(0), &[1; B]).unwrap();
    power_safe(&old);
    let kept = plain(1);
    assert!(old.covers(&kept));
    unreadable(&p, Some(5));
    pass(&p, STALE);
    let mut sub = s.submitter(SubmitterConfig::default()).unwrap();
    let buf = sub.take_buf(B).unwrap();
    sub.write(&pages, at(2), buf, WriteMode::Plain, 1).unwrap();
    let submitted = match sub.wait(1).unwrap().next().unwrap().outcome.unwrap() {
        Done::Written(w) => w.ticket,
        other => panic!("{other:?}"),
    };
    let doubtful = plain(3);
    assert!(old.covers(&kept));
    for t in [&submitted, &doubtful] {
        assert!(!old.covers(t), "{t:?}");
    }
    let flush = pages.sync_through(&doubtful).unwrap();
    flushed(&flush);
    for t in [&kept, &submitted, &doubtful] {
        assert!(flush.covers(t), "{t:?}");
    }
    let last = plain(4);
    assert!(!old.covers(&last) && !flush.covers(&last));
    // The drive says again that it keeps all it has.
    unreadable(&p, None);
    assert_eq!(s.health().state, HealthState::Good);
    let new = pages.write_durable(at(5), &[5; B]).unwrap();
    power_safe(&new);
    for t in [&kept, &submitted, &doubtful, &last] {
        assert!(new.covers(t), "{t:?}");
    }
    assert!(!old.covers(&last));
    assert!(old.covers(&plain(6)));
}

/// Nor for one made once the failure is known, with the last good look still
/// fresh, where the store may go on.
#[test]
fn test_an_old_receipt_covers_no_write_made_after_the_failure() {
    let p = passing_flushes();
    let s = full(&p, Trust::default());
    let pages = s.page_region("pages").unwrap();
    let plain = || pages.write(pages.pos(0).unwrap(), &[4; B]).unwrap();
    let old = pages.write_durable(pages.pos(0).unwrap(), &[1; B]).unwrap();
    power_safe(&old);
    p.with_world(|w| w.drive_health(0).reports_cache = true);
    fail_backup(&p);
    let _breaks_it = plain();
    assert_eq!(s.health().state, HealthState::BackupFailed);
    assert!(s.poisoned().is_none());
    let t = plain();
    assert!(!old.covers(&t));
    let new = pages.sync_through(&t).unwrap();
    flushed(&new);
    assert!(new.covers(&t));
}

/// Looks that hang from here on, until what is returned is dropped.
fn hang(p: &SimPlatform) -> std::sync::mpsc::Sender<()> {
    let (hold, held) = channel::<()>();
    let held = Mutex::new(held);
    p.with_world(|w| {
        w.set_look_probe(Some(Arc::new(move || {
            let _dropped = held.lock().unwrap().recv();
        })));
    });
    hold
}

/// A drive that has just said nothing and then hangs holds up no write.
#[test]
fn test_no_write_waits_for_a_drive_that_said_nothing() {
    let p = sim();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    unreadable(&p, Some(5));
    pass(&p, STALE);
    flushed(&wal.append_durable(&[1; B]).unwrap().1);
    pass(&p, 1_000);
    let hold = hang(&p);
    flushed(&wal.append_durable(&[2; B]).unwrap().1);
    drop(hold);
}

/// A submitter's calls do not block, whatever the drive does.
#[test]
fn test_a_submitter_waits_for_no_look() {
    let p = sim();
    let s = full(&p, Trust::default());
    let hold = hang(&p);
    pass(&p, STALE);
    assert_eq!(
        way(&s, WAYS - 1, 1).1.unwrap().0,
        DurabilityClass::FlushRequired
    );
    let pages = s.page_region("pages").unwrap();
    let t = pages.write(pages.pos(0).unwrap(), &[7; B]).unwrap();
    let mut sub = s.submitter(SubmitterConfig::default()).unwrap();
    sub.barrier(&t, 1).unwrap();
    sub.barrier_all(2).unwrap();
    for _ in 0..2 {
        match sub.wait(1).unwrap().next().unwrap().outcome.unwrap() {
            Done::Synced(r) => flushed(&r),
            Done::Flushed => {}
            other => panic!("{other:?}"),
        }
    }
    drop(hold);
}

/// Runs `f` on a thread; whether it ended within five seconds.
fn ends<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> std::sync::mpsc::Receiver<T> {
    let (tell, told) = channel();
    let _detached = std::thread::spawn(move || {
        let _late = tell.send(f());
    });
    told
}

const SOON: Duration = Duration::from_secs(5);

/// A look that no call has met has found the failure; the first to meet it
/// is `write`. A call that waits for an append of a `Submitter` nobody reaps
/// must end then.
fn wakes_the_waiter(write: impl FnOnce(&S) -> Result<(), Error>) {
    let (p, s) = older();
    p.with_world(|w| {
        w.drive_health(0).reports_cache = false;
        w.drive_health(0).backup_fails = Some(u64::MAX);
    });
    unreadable(&p, None);
    let _more = s.provision_page_region("more", 1 << 20).unwrap();
    let wal = s.append_region("log").unwrap();
    let _at = wal.resume_at(0).unwrap();
    let mut sub = s.submitter(SubmitterConfig::default()).unwrap();
    let buf = sub.take_buf(B).unwrap();
    let _pos = sub.append(&wal, buf, WriteMode::Plain, 1).unwrap();
    let (w2, t) = (wal.clone(), wal.append(&[2; B]).unwrap());
    let waiter = ends(move || w2.sync_through(&t).map(drop));
    std::thread::sleep(Duration::from_millis(300));
    assert!(waiter.try_recv().is_err(), "it does not wait");
    fail_backup(&p);
    s.look_alone();
    assert!(s.poisoned().is_none(), "met already");
    assert!(write(&s).is_err());
    assert!(s.poisoned().is_some());
    let ended = waiter.recv_timeout(SOON);
    // Let the waiter go before judging.
    let _reaped = sub.wait(1).map(|c| c.count());
    assert!(ended.is_ok(), "still waiting on a poisoned store");
    stopped(ended.unwrap());
}

#[test]
fn test_an_accepted_rollback_that_meets_the_failure_wakes_waiters() {
    wakes_the_waiter(|s| s.shadow_region("tree").unwrap().accept_rollback().map(drop));
}

/// Reads go on whatever the drive does: a slot's object is in memory.
#[test]
fn test_a_slot_is_read_while_its_commit_waits_for_a_look() {
    let p = sim();
    let s = full(&p, Trust::default());
    let slot = s.slot("slot").unwrap();
    let _r = slot.commit(b"one").unwrap();
    let hold = hang(&p);
    pass(&p, STALE);
    let looks = p.with_world(|w| w.looks());
    let c = slot.clone();
    let commit = ends(move || c.commit(b"two").map(drop));
    while p.with_world(|w| w.looks()) == looks {
        std::thread::yield_now();
    }
    let read = ends(move || slot.read());
    let got = read.recv_timeout(SOON);
    drop(hold);
    commit.recv().unwrap().unwrap();
    assert!(got.is_ok(), "a read waits for the drive's health");
}

/// Only the change that waits for a drive that hangs waits for it: another
/// through the same handle does not, and the directory is locked for nobody.
#[test]
fn test_another_change_does_not_wait_for_a_look() {
    let p = sim();
    let open = || Directory::open(p.clone(), Path::new("/s"), &DirectoryOptions::default());
    drop(create(&p, Trust::default()));
    let d = Arc::new(open().unwrap());
    let _r = d.replace("a", b"1").unwrap();
    type Change = fn(&Directory<SimPlatform>) -> Result<(), Error>;
    let changes: [Change; 3] = [
        |d| d.replace("a", b"2").map(drop),
        |d| {
            d.replace_batch(&[("a", b"3")])
                .map(drop)
                .map_err(Error::from)
        },
        |d| d.remove("a").map(drop),
    ];
    for change in changes {
        let hold = hang(&p);
        pass(&p, STALE);
        let looks = p.with_world(|w| w.looks());
        let first = Arc::clone(&d);
        let waits = ends(move || change(&first));
        while p.with_world(|w| w.looks()) == looks {
            std::thread::yield_now();
        }
        let second = Arc::clone(&d);
        let next = ends(move || second.replace("c", b"2").map(drop)).recv_timeout(SOON);
        // It has asked nothing yet, so it waits for no look.
        let other = open().unwrap().replace("b", b"2").map(drop);
        assert!(waits.try_recv().is_err(), "it does not wait");
        drop(hold);
        waits.recv().unwrap().unwrap();
        assert!(
            next.is_ok(),
            "a second change waits for the first one's look"
        );
        next.unwrap().unwrap();
        other.unwrap();
        p.with_world(|w| w.set_look_probe(None));
    }
}

/// Random calls while the drive's health comes and goes, and at last for
/// good with the backup gone, then a power cut: whatever any receipt covers
/// is there.
#[test]
fn test_no_receipt_claims_more_than_is_there() {
    use store_io_engine::WriteTicket;
    let (mut covered, mut open_tickets) = (0u64, 0u64);
    for seed in 0..60u64 {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x5DEE_CE66;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let p = passing_flushes();
        let s = full(&p, Trust::default());
        let (wal, pages) = (
            s.append_region("log").unwrap(),
            s.page_region("pages").unwrap(),
        );
        let (slot, set) = (s.slot("slot").unwrap(), StoreSet::new([s.clone()]).unwrap());
        let mut sub = s.submitter(SubmitterConfig::default()).unwrap();
        // Ticket, its byte, and whether a page's (else the log's).
        let mut tickets: Vec<(WriteTicket, u8, bool)> = Vec::new();
        let mut receipts: Vec<DurableReceipt> = Vec::new();
        let (mut page, mut slots) = (0u64, 0u8);
        let mut in_flight: std::collections::HashMap<u64, (u8, bool)> = Default::default();
        let mut tag = 0u64;
        let broken_from = 30 + rnd(40);
        let mut known = true;
        for step in 0..110u64 {
            let byte = 1 + (step % 250) as u8;
            let block = [byte; B];
            if step == broken_from {
                p.with_world(|w| w.drive_health(0).reports_cache = true);
                fail_backup(&p);
                unreadable(&p, Some(5));
                pass(&p, STALE);
            } else if step < broken_from && rnd(8) == 0 {
                known = !known;
                unreadable(&p, if known { None } else { Some(5) });
                pass(&p, [1, DUE, STALE][rnd(3) as usize]);
                if rnd(2) == 0 {
                    let _state = s.health();
                }
            }
            match rnd(15) {
                0 | 1 => tickets.push((wal.append(&block).unwrap(), byte, false)),
                2 | 3 => {
                    tickets.push((
                        pages.write(pages.pos(page).unwrap(), &block).unwrap(),
                        byte,
                        true,
                    ));
                    page += B as u64;
                }
                4 if in_flight.is_empty() => receipts.push(wal.append_durable(&block).unwrap().1),
                5 if in_flight.is_empty() => {
                    receipts.push(
                        pages
                            .write_durable(pages.pos(page).unwrap(), &block)
                            .unwrap(),
                    );
                    page += B as u64;
                }
                6 | 7 if !tickets.is_empty() => {
                    let (t, _, of_pages) = &tickets[rnd(tickets.len() as u64) as usize];
                    if in_flight.is_empty() {
                        receipts.push(
                            if *of_pages {
                                pages.sync_through(t)
                            } else {
                                wal.sync_through(t)
                            }
                            .unwrap(),
                        );
                    }
                }
                8 if !tickets.is_empty() && in_flight.is_empty() => {
                    let some: Vec<&WriteTicket> = (0..3)
                        .map(|_| &tickets[rnd(tickets.len() as u64) as usize].0)
                        .collect();
                    receipts.extend(set.barrier(&some).unwrap());
                }
                9 | 10 => {
                    let mut buf = sub.take_buf(B).unwrap();
                    buf.as_mut_slice().copy_from_slice(&block);
                    let mode = if rnd(2) == 0 {
                        WriteMode::Durable
                    } else {
                        WriteMode::Plain
                    };
                    tag += 1;
                    let of_pages = rnd(2) == 0;
                    if of_pages {
                        sub.write(&pages, pages.pos(page).unwrap(), buf, mode, tag)
                            .unwrap();
                        page += B as u64;
                    } else {
                        let _at = sub.append(&wal, buf, mode, tag).unwrap();
                    }
                    let _new = in_flight.insert(tag, (byte, of_pages));
                }
                11 if !tickets.is_empty() => {
                    let t = &tickets[rnd(tickets.len() as u64) as usize].0;
                    tag += 1;
                    sub.barrier(t, tag).unwrap();
                    let _new = in_flight.insert(tag, (0, false));
                }
                12 => {
                    let _r = slot.commit(&[byte; 64]).unwrap();
                    slots = byte;
                }
                13 => {
                    wal.set_force_data_sync(rnd(2) == 0);
                    pages.set_force_data_sync(rnd(2) == 0);
                }
                _ => {
                    while !in_flight.is_empty() {
                        for c in sub.wait(1).unwrap() {
                            let (byte, of_pages) = in_flight.remove(&c.tag).unwrap();
                            match c.outcome.unwrap() {
                                Done::Written(w) => {
                                    receipts.extend(w.receipt);
                                    tickets.push((w.ticket, byte, of_pages));
                                }
                                Done::Synced(r) => receipts.push(r),
                                other => panic!("{other:?}"),
                            }
                        }
                    }
                }
            }
        }
        p.with_world(|w| w.cut_power());
        drop((sub, set, slot, wal, pages, s));
        p.with_world(|w| w.crash(&CrashMode::LoseAll));
        let s = Store::open_readonly(p.clone(), Path::new("/s"), StoreOptions::default()).unwrap();
        let (wal, pages) = (
            s.append_region("log").unwrap(),
            s.page_region("pages").unwrap(),
        );
        for (t, byte, of_pages) in &tickets {
            let Some(r) = receipts.iter().find(|r| r.covers(t)) else {
                open_tickets += 1;
                continue;
            };
            covered += 1;
            let mut buf = vec![0; B];
            let at = t.pos().offset();
            let _n = if *of_pages {
                pages.read(pages.pos(at).unwrap(), &mut buf)
            } else {
                wal.read(at, &mut buf)
            }
            .unwrap();
            assert_eq!(buf, vec![*byte; B], "seed {seed}: {t:?} covered by {r:?}");
        }
        if slots != 0 {
            assert_eq!(
                s.slot("slot").unwrap().read().unwrap(),
                Some(vec![slots; 64]),
                "seed {seed}"
            );
        }
    }
    assert!(covered > 0 && open_tickets > 0, "{covered} {open_tickets}");
}

/// The answer to one write's question says nothing of a write that ended
/// after it was asked.
#[test]
fn test_a_receipt_covers_no_write_that_ended_during_its_look() {
    let p = sim();
    let s = full(&p, Trust::default());
    let pages = s.page_region("pages").unwrap();
    let hold = hang(&p);
    pass(&p, STALE);
    let looks = p.with_world(|w| w.looks());
    let q = pages.clone();
    let first = ends(move || q.write_durable(q.pos(0).unwrap(), &[1; B]).unwrap());
    while p.with_world(|w| w.looks()) == looks {
        std::thread::yield_now();
    }
    let later = pages.write(pages.pos(B as u64).unwrap(), &[2; B]).unwrap();
    drop(hold);
    let r = first.recv().unwrap();
    power_safe(&r);
    assert!(!r.covers(&later));
}

/// Where the last looks said nothing, the report names what was durable
/// when the last good one was asked for, and nothing later.
#[test]
fn test_the_report_names_no_end_from_a_look_that_said_nothing() {
    let p = sim();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    power_safe(&wal.append_durable(&[1; B]).unwrap().1);
    let ends = |s: &S| s.health().durable.iter().map(|d| d.end).max();
    assert_eq!(ends(&s), Some(B as u64));
    power_safe(&wal.append_durable(&[2; B]).unwrap().1);
    for code in [None, Some(5)] {
        // `silent`: it answers, without a word on its backup.
        p.with_world(|w| w.drive_health(0).silent = code.is_none());
        unreadable(&p, code);
        assert_eq!(ends(&s), Some(B as u64), "{code:?}");
    }
}

/// The failure met by an ordinary durable write wakes the waiters too.
#[test]
fn test_a_page_write_that_meets_the_failure_wakes_waiters() {
    wakes_the_waiter(|s| {
        let pages = s.page_region("more").unwrap();
        pages
            .write_durable(pages.pos(0).unwrap(), &[3; B])
            .map(drop)
    });
}

/// Moving a log's end on does not make what the drive alone kept flushed.
#[test]
fn test_a_resume_ahead_flushes_nothing() {
    let p = passing_flushes();
    let s = create(&p, Trust::default());
    let wal = log(&s);
    let t = wal.append(&[1; B]).unwrap();
    power_safe(&wal.sync_through(&t).unwrap());
    let _end = wal.resume_at(4 * B as u64).unwrap();
    unreadable(&p, Some(5));
    pass(&p, STALE);
    let before = p.with_world(|w| w.flushes());
    flushed(&wal.sync_through(&t).unwrap());
    assert!(p.with_world(|w| w.flushes()) > before, "said, not done");
}
