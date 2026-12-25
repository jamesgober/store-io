//! `Store::unshare` (D-198, V7d) against other operations on the store: a
//! poison set by another operation stops it before its next piece
//! (fail-stop, FAIL-01), and what it unshared before is not flushed to a
//! poisoned store, also after its last piece; a piece a release punched
//! after its first map read is read again under the metadata lock and
//! left alone, its holes not allocated again; a power cut part way loses
//! nothing a reader sees, and the unshare runs again to the end.
//!
//! One test in its own binary: the test hook it installs is process-wide,
//! so its cases run one after another.

#![allow(clippy::unwrap_used, unused_results)]

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use store_io_core::error::Error;
use store_io_core::evidence::SharedExtents;
use store_io_engine::test_hook::{self, Step};
use store_io_engine::{CONTAINER, Store, StoreOptions};
use store_io_platform::{FileMode, FileName, Platform, ReleaseHow};
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

/// The store the hook acts on and its platform.
static STORE: Mutex<Option<(Store<SimPlatform>, SimPlatform)>> = Mutex::new(None);
static ACT: AtomicU8 = AtomicU8::new(0);
static SEEN: AtomicUsize = AtomicUsize::new(0);

const POISON: u8 = 1;
const PUNCH: u8 = 2;
const POISON_AT_FLUSH: u8 = 3;
/// Cuts the power at the piece `CUT_AT` (counted from 0).
const CUT: u8 = 4;
static CUT_AT: AtomicUsize = AtomicUsize::new(0);
/// The page region's data.
const DATA: usize = 256 << 10;

/// At the second piece, poisons the store; at the first, punches the
/// whole container (a release's deallocation, run between the piece's two
/// map reads); after the last, before the flush, poisons it; at the piece
/// `CUT_AT`, cuts the power.
fn act(s: Step) {
    let guard = STORE.lock().unwrap();
    let Some((store, p)) = guard.as_ref() else {
        return;
    };
    if s == Step::UnshareFlush {
        if ACT.load(Ordering::SeqCst) == POISON_AT_FLUSH {
            store.poison();
        }
        return;
    }
    if s != Step::UnsharePiece {
        return;
    }
    let n = SEEN.fetch_add(1, Ordering::SeqCst);
    match ACT.load(Ordering::SeqCst) {
        POISON if n == 1 => store.poison(),
        CUT if n == CUT_AT.load(Ordering::SeqCst) => p.with_world(|w| w.crash(&CrashMode::Random)),
        PUNCH if n == 0 => {
            let dir = p.open_dir(Path::new("/db"), false).unwrap();
            let f = p
                .open_file(
                    &dir,
                    &FileName::new(CONTAINER).unwrap(),
                    FileMode::ReadWrite,
                )
                .unwrap();
            let len = p.size(&f).unwrap();
            p.release_range(&f, 0, len, ReleaseHow::Deallocate).unwrap();
        }
        _ => {}
    }
}

fn opts() -> StoreOptions {
    StoreOptions::default().with_background_io(65536)
}

/// The page region's bytes: each 4 KiB page its index.
fn pattern() -> Vec<u8> {
    (0..DATA).map(|i| (i >> 12) as u8).collect()
}

/// The page region's data in the store at `/db`.
fn data(p: &SimPlatform) -> Vec<u8> {
    let s = Store::open_readonly(p.clone(), Path::new("/db"), opts()).unwrap();
    let r = s.page_region("pages").unwrap();
    let mut b = vec![0u8; DATA];
    r.read(r.pos(0).unwrap(), &mut b).unwrap();
    b
}

/// A power-safe store whose file system shares blocks, a page region of
/// written data, its container cloned whole, reopened with 64 KiB
/// background pieces.
fn cloned_store(seed: u64) -> (SimPlatform, Store<SimPlatform>) {
    let p = SimPlatform::new(SimConfig::power_safe(seed));
    p.with_world(|w| w.set_shared_blocks(true));
    let s = Store::create(p.clone(), Path::new("/db"), opts()).unwrap();
    let r = s.provision_page_region("pages", DATA as u64).unwrap();
    let _receipt = r.write_durable(r.pos(0).unwrap(), &pattern()).unwrap();
    drop((r, s));
    let dir = p.open_dir(Path::new("/db"), false).unwrap();
    let from = p
        .open_file(&dir, &FileName::new(CONTAINER).unwrap(), FileMode::ReadOnly)
        .unwrap();
    let len = p.size(&from).unwrap();
    let to = p
        .create_file(&dir, &FileName::new("copy.sio").unwrap())
        .unwrap();
    p.allocate(&to, len).unwrap();
    p.clone_range(&from, 0, &to, 0, len).unwrap().unwrap();
    p.flush_all(&to).unwrap();
    p.sync_dir(&dir).unwrap();
    let s = Store::open(p.clone(), Path::new("/db"), opts()).unwrap();
    assert_eq!(s.report().shared(), SharedExtents::Yes);
    (p, s)
}

/// Runs the store's unshare with the hook acting as `what`.
fn under_hook(p: &SimPlatform, s: &Store<SimPlatform>, what: u8) -> Result<u64, Error> {
    *STORE.lock().unwrap() = Some((s.clone(), p.clone()));
    SEEN.store(0, Ordering::SeqCst);
    ACT.store(what, Ordering::SeqCst);
    test_hook::install(Some(act as fn(_)));
    let r = s.unshare().map(|r| r.unshared_bytes);
    test_hook::install(None);
    ACT.store(0, Ordering::SeqCst);
    *STORE.lock().unwrap() = None;
    r
}

#[test]
fn test_an_unshare_stops_at_a_poison_and_a_punched_piece_is_left_alone() {
    // A poison after the first piece: no piece follows, and the first
    // piece is not flushed to the poisoned store.
    let (p, s) = cloned_store(1);
    let flushes = p.with_world(|w| w.flushes());
    let got = under_hook(&p, &s, POISON);
    assert!(matches!(got, Err(Error::Poisoned { .. })), "{got:?}");
    assert!(SEEN.load(Ordering::SeqCst) >= 2, "one piece at least first");
    assert_eq!(p.with_world(|w| w.unshares()), 1);
    assert_eq!(p.with_world(|w| w.flushes()), flushes);
    drop(s);

    // A piece punched between its two map reads: read again under the
    // metadata lock, it is left alone; every piece after it reads nothing
    // shared at its first read, and is neither admitted nor locked.
    let (p, s) = cloned_store(2);
    let flushes = p.with_world(|w| w.flushes());
    let got = under_hook(&p, &s, PUNCH);
    assert_eq!(got.unwrap(), 0);
    assert_eq!(p.with_world(|w| w.unshares()), 0);
    // Nothing tried, nothing flushed.
    assert_eq!(p.with_world(|w| w.flushes()), flushes);
    assert_eq!(SEEN.load(Ordering::SeqCst), 1);
    drop(s);

    // A poison after the last piece: no flush, and the call fails.
    let (p, s) = cloned_store(3);
    let flushes = p.with_world(|w| w.flushes());
    let got = under_hook(&p, &s, POISON_AT_FLUSH);
    assert!(matches!(got, Err(Error::Poisoned { .. })), "{got:?}");
    assert!(p.with_world(|w| w.unshares()) > 0);
    assert_eq!(p.with_world(|w| w.flushes()), flushes);
    drop(s);

    // A power cut at a piece (the first, one part way, one later): no
    // piece follows; the pieces unshared before it were not yet durable,
    // so the next open finds the whole sharing again; the data reads as
    // written, and an unshare run again ends the sharing (the next open
    // runs at the device's class).
    for (i, cut) in [0usize, 1, 3].into_iter().enumerate() {
        let (p, s) = cloned_store(10 + i as u64);
        let shared = s.report().shared_bytes.unwrap();
        CUT_AT.store(cut, Ordering::SeqCst);
        let got = under_hook(&p, &s, CUT);
        assert!(
            matches!(got, Err(Error::DurabilityUnknown { .. })),
            "cut at piece {cut}: {got:?}"
        );
        assert_eq!(SEEN.load(Ordering::SeqCst), cut + 1, "cut at piece {cut}");
        drop(s);
        assert!(data(&p) == pattern(), "cut at piece {cut}: the data");
        let s = Store::open(p.clone(), Path::new("/db"), opts()).unwrap();
        assert_eq!(
            s.report().shared(),
            SharedExtents::Yes,
            "cut at piece {cut}"
        );
        assert_eq!(s.report().shared_bytes, Some(shared), "cut at piece {cut}");
        let r = s.unshare().unwrap();
        assert_eq!(r.shared_after, SharedExtents::No, "cut at piece {cut}");
        assert!(r.unshared_bytes >= shared, "cut at piece {cut}: {r:?}");
        drop(s);
        let s = Store::open(p.clone(), Path::new("/db"), opts()).unwrap();
        assert_eq!(s.report().shared(), SharedExtents::No, "cut at piece {cut}");
        assert_eq!(
            s.report().decision.class,
            store_io_core::class::DurabilityClass::PowerSafe,
            "cut at piece {cut}"
        );
        drop(s);
        assert!(data(&p) == pattern(), "cut at piece {cut}: the data after");
    }
}
