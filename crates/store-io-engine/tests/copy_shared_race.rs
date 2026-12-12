//! `copy_store_shared` (D-198, V7e) as a background call: each clone is
//! one of the call's pieces, admitted by its device group (a store of the
//! same device sees it in flight); and a power cut at each clone leaves no
//! store under the target name, the source as it was, and a copy made
//! again whole.
//!
//! One test in its own binary: the test hook it installs is process-wide,
//! so its cases run one after another.

#![allow(clippy::unwrap_used, unused_results, unused_must_use)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use store_io_engine::test_hook::{self, Step};
use store_io_engine::{
    CONTAINER, CopyOptions, ShareBlocks, Store, StoreOptions, copy_store_shared,
};
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

const B: u64 = 4096;
const FROM: &str = "/from";
const TO: &str = "/to";

/// A store of the copy's device (its group's pieces in flight) and the
/// world (to cut its power).
static SAMPLE: Mutex<Option<(Store<SimPlatform>, SimPlatform)>> = Mutex::new(None);
/// The group's pieces in flight at each clone.
static SEEN: Mutex<Vec<u64>> = Mutex::new(Vec::new());
/// The clone the power is cut at (0: none), and the clones so far.
static CUT_AT: AtomicU64 = AtomicU64::new(0);
static CLONES: AtomicU64 = AtomicU64::new(0);

fn hook(s: Step) {
    if s != Step::ClonePiece {
        return;
    }
    let g = SAMPLE.lock().unwrap();
    let Some((store, p)) = g.as_ref() else {
        return;
    };
    SEEN.lock().unwrap().push(store.qos().in_flight);
    let n = CLONES.fetch_add(1, Ordering::SeqCst) + 1;
    if n == CUT_AT.load(Ordering::SeqCst) {
        p.with_world(|w| w.crash(&CrashMode::Random));
    }
}

fn opts() -> StoreOptions {
    StoreOptions::default()
}

/// A world whose file system shares blocks: a closed source of three
/// regions (one grown into two runs), and an open store of the same
/// device in `/sample`.
fn world(seed: u64) -> SimPlatform {
    let p = SimPlatform::new(SimConfig::power_safe(seed));
    p.with_world(|w| w.set_shared_blocks(true));
    let s = Store::create(p.clone(), Path::new(FROM), opts()).unwrap();
    let a = s.provision_page_region("a", 16 * B).unwrap();
    s.provision_page_region("b", 8 * B).unwrap();
    a.write_durable(a.pos(3 * B).unwrap(), &[7; B as usize])
        .unwrap();
    a.grow(24 * B).unwrap();
    let log = s.provision_append_region("log", 8 * B).unwrap();
    log.append_durable(&[5; B as usize]).unwrap();
    drop((a, log, s));
    let sample = Store::create(p.clone(), Path::new("/sample"), opts()).unwrap();
    *SAMPLE.lock().unwrap() = Some((sample, p.clone()));
    p
}

fn copy(p: &SimPlatform) -> Result<u64, store_io_core::error::Error> {
    let c = CopyOptions {
        store: opts(),
        ..CopyOptions::default()
    };
    copy_store_shared(
        p.clone(),
        Path::new(FROM),
        Path::new(TO),
        c,
        ShareBlocks::Require,
    )
    .map(|r| r.shared_bytes)
}

/// The page region `a`'s data in the store at `dir`.
fn a_of(p: &SimPlatform, dir: &str) -> Vec<u8> {
    let s = Store::open_readonly(p.clone(), Path::new(dir), opts()).unwrap();
    let a = s.page_region("a").unwrap();
    let mut x = vec![0u8; a.len() as usize];
    a.read(a.pos(0).unwrap(), &mut x).unwrap();
    x
}

#[test]
fn test_each_clone_is_an_admitted_piece_and_a_power_cut_at_any_leaves_no_store() {
    test_hook::install(Some(hook as fn(_)));

    // Every clone admitted: the group has one piece in flight, the copy's.
    let p = world(1);
    let shared = copy(&p).unwrap();
    assert_eq!(shared, (24 + 8 + 8) * B);
    let seen = std::mem::take(&mut *SEEN.lock().unwrap());
    assert_eq!(seen, vec![1; 4], "a's two runs, b, log");
    let want = a_of(&p, FROM);
    assert!(a_of(&p, TO) == want);
    *SAMPLE.lock().unwrap() = None;

    // A power cut at each clone: no store under the target name, the
    // source as it was; the copy made again is whole.
    for cut in 1..=4u64 {
        let p = world(10 + cut);
        CLONES.store(0, Ordering::SeqCst);
        CUT_AT.store(cut, Ordering::SeqCst);
        let r = copy(&p);
        CUT_AT.store(0, Ordering::SeqCst);
        *SAMPLE.lock().unwrap() = None;
        assert!(r.is_err(), "cut at clone {cut}: {r:?}");
        let held = p.with_world(|w| w.media_of(&PathBuf::from(TO), CONTAINER).is_some());
        assert!(!held, "cut at clone {cut}: a store under the target name");
        assert!(a_of(&p, FROM) == want, "cut at clone {cut}: the source");
        copy(&p).unwrap();
        assert!(a_of(&p, TO) == want, "cut at clone {cut}: the copy");
        SEEN.lock().unwrap().clear();
    }
    test_hook::install(None);
}
