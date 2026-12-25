//! NUMA placement and the memory registrar (PLANNING R5.11, R5.12, V12):
//! a store asked to place itself puts its pool on the device's node and
//! its flush thread on the node's CPUs, reports what that came to, and
//! never fails over it; a registrar hears of every arena the store maps,
//! once, and again with the same range before it is unmapped, on every
//! path. On one node placement binds to the only node, which changes
//! nothing (E7, D-205): node 0 is placed where the platform places, else
//! reported `Unsupported`.

#![allow(clippy::unwrap_used, unused_results)]

use std::path::Path;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use store_io_core::error::Error;
use store_io_engine::{
    CopyOptions, FileSink, FileSinkOptions, FileSource, FileSourceOptions, ImportOptions,
    NodePlacement, NumaPolicy, Registrar, Store, StoreOptions, StoreSink, StoreSinkOptions,
    copy_store, import, test_hook,
};
use store_io_platform::Platform;
use store_io_sim::world::EIO;
use store_io_sim::{SimConfig, SimPlatform};

/// Every call a registrar received: register or not, base, length.
#[derive(Default)]
struct Recorder(Mutex<Vec<(bool, usize, usize)>>);

impl Registrar for Recorder {
    fn register(&self, base: NonNull<u8>, len: usize) {
        self.0
            .lock()
            .unwrap()
            .push((true, base.as_ptr() as usize, len));
    }
    fn unregister(&self, base: NonNull<u8>, len: usize) {
        self.0
            .lock()
            .unwrap()
            .push((false, base.as_ptr() as usize, len));
    }
}

impl Recorder {
    fn calls(&self) -> Vec<(bool, usize, usize)> {
        self.0.lock().unwrap().clone()
    }

    /// Ranges registered and not yet unregistered; panics on an
    /// unregister of a range not registered, or a range registered twice
    /// at once.
    fn live(&self) -> Vec<(usize, usize)> {
        let mut live: Vec<(usize, usize)> = Vec::new();
        for (reg, base, len) in self.calls() {
            if reg {
                assert!(!live.contains(&(base, len)), "registered twice");
                live.push((base, len));
            } else {
                let at = live
                    .iter()
                    .position(|&r| r == (base, len))
                    .unwrap_or_else(|| panic!("unregistered {base:#x}+{len} never registered"));
                live.swap_remove(at);
            }
        }
        live
    }
}

/// What placing a pool on node 0 gives here: placed where the platform
/// places memory, else unsupported.
fn arena_on_zero() -> NodePlacement {
    if cfg!(any(target_os = "linux", windows)) {
        NodePlacement::Placed { node: 0 }
    } else {
        NodePlacement::Unsupported
    }
}

/// A simulator whose device reports NUMA node `node` (a flush-required
/// device under `volatile`, power-safe otherwise).
fn platform(seed: u64, volatile: bool, node: Option<u16>) -> SimPlatform {
    let cfg = if volatile {
        SimConfig::volatile(seed)
    } else {
        SimConfig::power_safe(seed)
    };
    let p = SimPlatform::new(cfg);
    let probe = Store::create(p.clone(), Path::new("/probe"), StoreOptions::default()).unwrap();
    let mut ev = probe.report().evidence.clone();
    drop(probe);
    ev.device.numa_node = node;
    p.with_world(|w| w.set_evidence(Some(ev)));
    p
}

/// One durable append: the store works as without placement.
fn commit(s: &Store<SimPlatform>) {
    let name = format!("r{}", s.report().owner_generation);
    let r = s.provision_append_region(&name, 1 << 20).unwrap();
    let t = r.append(&[7u8; 4096]).unwrap();
    let _receipt = r.sync_through(&t).unwrap();
}

fn placed() -> StoreOptions {
    StoreOptions::default().with_numa(NumaPolicy::DeviceNode)
}

#[test]
fn test_the_default_places_nothing_and_asks_the_platform_nothing() {
    let p = platform(1, true, Some(0));
    p.with_world(|w| w.set_thread_node_result(Some(Ok(()))));
    let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
    let n = &s.report().numa;
    assert_eq!(n.policy, NumaPolicy::Off);
    assert_eq!(n.node, Some(0), "the probe's node is reported anyway");
    assert_eq!(n.arena, NodePlacement::NotAsked);
    assert_eq!(n.flush_thread(), NodePlacement::NotAsked);
    commit(&s);
    assert!(p.with_world(|w| w.thread_node_calls()).is_empty());
    assert!(!format!("{}", s.report()).contains("numa "));
    assert_eq!(StoreOptions::default().numa, NumaPolicy::Off);
    assert!(StoreOptions::default().registrar.is_none());
}

/// Asked to place on a flush-required device of node 0: the pool placed,
/// and the flush thread, started by the create, placed itself before the
/// create returned.
#[test]
fn test_a_placed_store_places_its_pool_and_its_flush_thread_before_returning() {
    let p = platform(2, true, Some(0));
    p.with_world(|w| w.set_thread_node_result(Some(Ok(()))));
    let s = Store::create(p.clone(), Path::new("/db"), placed()).unwrap();
    let n = s.report().numa.clone();
    assert_eq!(n.policy, NumaPolicy::DeviceNode);
    assert_eq!(n.node, Some(0));
    assert_eq!(n.arena, arena_on_zero());
    assert_eq!(n.flush_thread(), NodePlacement::Placed { node: 0 });
    assert_eq!(
        p.with_world(|w| w.thread_node_calls()),
        [("store-io-flush".to_owned(), 0)],
        "placed on the flush thread, by the create"
    );
    assert!(
        format!("{}", s.report()).contains(&format!(
            "numa             pool {}, flush thread node 0",
            arena_on_zero()
        )),
        "{}",
        s.report()
    );
    // The store works as without placement.
    commit(&s);
    drop(s);
    // And an open places as a create does.
    let s = Store::open(p.clone(), Path::new("/db"), placed()).unwrap();
    assert_eq!(
        s.report().numa.flush_thread(),
        NodePlacement::Placed { node: 0 }
    );
    assert_eq!(p.with_world(|w| w.thread_node_calls()).len(), 2);
}

/// A one-node host whose device reports node 0 (row 51, D-205): the
/// store binds to the only node, as on any other (harmless: nothing else
/// to be placed on). The pool and the flush thread are reported
/// `Placed { node: 0 }`, the thread asked to move there once, and the
/// store works.
#[test]
fn test_a_one_node_host_s_device_on_node_0_is_placed_there() {
    let p = platform(10, true, Some(0));
    p.with_world(|w| w.set_thread_node_result(Some(Ok(()))));
    let s = Store::create(p.clone(), Path::new("/db"), placed()).unwrap();
    let n = s.report().numa.clone();
    assert_eq!(n.node, Some(0));
    assert_eq!(n.arena, arena_on_zero());
    if cfg!(any(target_os = "linux", windows)) {
        assert_eq!(n.arena, NodePlacement::Placed { node: 0 });
    }
    assert_eq!(n.flush_thread(), NodePlacement::Placed { node: 0 });
    assert_eq!(
        p.with_world(|w| w.thread_node_calls()),
        [("store-io-flush".to_owned(), 0)]
    );
    commit(&s);
}

/// A platform that cannot place threads, or refuses, is reported; the
/// create succeeds either way.
#[test]
fn test_an_unsupported_or_refused_thread_placement_is_reported_not_fatal() {
    let p = platform(3, true, Some(0));
    let s = Store::create(p.clone(), Path::new("/a"), placed()).unwrap();
    assert_eq!(s.report().numa.flush_thread(), NodePlacement::Unsupported);
    drop(s);
    p.with_world(|w| w.set_thread_node_result(Some(Err(EIO))));
    let s = Store::create(p.clone(), Path::new("/b"), placed()).unwrap();
    assert_eq!(
        s.report().numa.flush_thread(),
        NodePlacement::Failed {
            node: 0,
            code: EIO.code
        }
    );
    commit(&s);
}

/// A device that reports no node: nothing placed, nothing asked.
#[test]
fn test_a_device_without_a_node_places_nothing() {
    let p = platform(4, true, None);
    p.with_world(|w| w.set_thread_node_result(Some(Ok(()))));
    let s = Store::create(p.clone(), Path::new("/db"), placed()).unwrap();
    let n = &s.report().numa;
    assert_eq!(n.node, None);
    assert_eq!(n.arena, NodePlacement::NoNode);
    assert_eq!(n.flush_thread(), NodePlacement::NoNode);
    commit(&s);
    assert!(p.with_world(|w| w.thread_node_calls()).is_empty());
}

/// A node that does not exist: the pool's placement is refused and
/// reported where the platform places memory; the store opens.
#[test]
fn test_a_node_that_does_not_exist_is_reported() {
    let p = platform(5, true, Some(65_000));
    let s = Store::create(p.clone(), Path::new("/db"), placed()).unwrap();
    match s.report().numa.arena {
        NodePlacement::Failed { node, .. } => assert_eq!(node, 65_000),
        other => assert_eq!(other, NodePlacement::Unsupported),
    }
    commit(&s);
}

/// Stores that run no flush thread: a power-safe one, a read-only one,
/// and one whose thread could not start.
#[test]
fn test_a_store_without_a_flush_thread_reports_none() {
    let p = platform(6, false, Some(0));
    p.with_world(|w| w.set_thread_node_result(Some(Ok(()))));
    let s = Store::create(p.clone(), Path::new("/db"), placed()).unwrap();
    assert_eq!(s.report().numa.arena, arena_on_zero());
    assert_eq!(s.report().numa.flush_thread(), NodePlacement::NoThread);
    drop(s);
    let s = Store::open_readonly(p.clone(), Path::new("/db"), placed()).unwrap();
    assert_eq!(s.report().numa.flush_thread(), NodePlacement::NoThread);
    drop(s);
    assert!(p.with_world(|w| w.thread_node_calls()).is_empty());
    // Read-only on a store that flushes: still no thread.
    let v = platform(8, true, Some(0));
    v.with_world(|w| w.set_thread_node_result(Some(Ok(()))));
    drop(Store::create(v.clone(), Path::new("/db"), placed()).unwrap());
    let before = v.with_world(|w| w.thread_node_calls()).len();
    let s = Store::open_readonly(v.clone(), Path::new("/db"), placed()).unwrap();
    assert_eq!(s.report().numa.flush_thread(), NodePlacement::NoThread);
    drop(s);
    assert_eq!(v.with_world(|w| w.thread_node_calls()).len(), before);
    let v = platform(7, true, Some(0));
    let s = test_hook::without_flush_threads(|| {
        Store::create(v.clone(), Path::new("/db"), placed()).unwrap()
    });
    assert_eq!(s.report().numa.flush_thread(), NodePlacement::NoThread);
}

/// Every arena a store maps is registered once and unregistered once,
/// with the same range: through create, open and close, and through a
/// writable open refused after both its pools were made.
#[test]
fn test_the_registrar_hears_every_arena_once_with_matching_ranges() {
    let p = platform(8, true, Some(0));
    let rec = Arc::new(Recorder::default());
    let opts = placed().with_registrar(Arc::clone(&rec) as Arc<dyn Registrar>);
    let s = Store::create(p.clone(), Path::new("/db"), opts.clone()).unwrap();
    let live = rec.live();
    assert!(!live.is_empty(), "the store's pool");
    commit(&s);
    drop(s);
    assert!(rec.live().is_empty(), "{:?}", rec.live());
    let created = rec.calls().len();
    // An open: its metadata pool comes and goes, its pool stays.
    let s = Store::open(p.clone(), Path::new("/db"), opts.clone()).unwrap();
    assert!(!rec.live().is_empty());
    assert!(
        rec.calls().len() - created >= 3,
        "the boot pool came and went"
    );
    drop(s);
    assert!(rec.live().is_empty());
    // A read-only open.
    let s = Store::open_readonly(p.clone(), Path::new("/db"), opts.clone()).unwrap();
    drop(s);
    assert!(rec.live().is_empty());
    // A format-1 store's writable open is refused after both its pools
    // were made: both unregistered.
    let old = StoreOptions::default().with_container_format(store_io_format::slot::FORMAT_1);
    drop(Store::create(p.clone(), Path::new("/old"), old).unwrap());
    let before = rec.calls().len();
    let refused = Store::open(p.clone(), Path::new("/old"), opts);
    assert!(
        matches!(refused, Err(Error::Unsupported { .. })),
        "{refused:?}"
    );
    let calls = rec.calls().len() - before;
    assert!(
        calls >= 4,
        "both pools registered and unregistered: {calls}"
    );
    assert!(rec.live().is_empty(), "{:?}", rec.live());
}

/// Without a registrar no store maps anything a registrar would hear;
/// with one and no placement, the store registers all the same.
#[test]
fn test_a_registrar_needs_no_placement() {
    let p = platform(9, true, Some(0));
    let rec = Arc::new(Recorder::default());
    let opts = StoreOptions::default().with_registrar(Arc::clone(&rec) as Arc<dyn Registrar>);
    let s = Store::create(p.clone(), Path::new("/db"), opts).unwrap();
    assert_eq!(s.report().numa.arena, NodePlacement::NotAsked);
    assert!(!rec.live().is_empty());
    drop(s);
    assert!(rec.live().is_empty());
    let dbg = format!(
        "{:?}",
        StoreOptions::default().with_registrar(Arc::clone(&rec) as Arc<dyn Registrar>)
    );
    assert!(dbg.contains("registrar: Some"), "{dbg}");
}

/// The lengths of the ranges `rec` was told to register, in order; every
/// one unregistered since.
fn registered(rec: &Recorder) -> Vec<usize> {
    assert!(rec.live().is_empty(), "{:?}", rec.live());
    rec.calls()
        .iter()
        .filter(|(reg, _, _)| *reg)
        .map(|(_, _, len)| *len)
        .collect()
}

/// Options that place and register, and the recorder they tell.
fn told() -> (StoreOptions, Arc<Recorder>) {
    let rec = Arc::new(Recorder::default());
    let opts = placed().with_registrar(Arc::clone(&rec) as Arc<dyn Registrar>);
    (opts, rec)
}

/// A store at `/a` with one durable append; the flush threads placed so
/// far, and the arenas a create with [`told`]'s options registers.
fn a_source(p: &SimPlatform) -> (Store<SimPlatform>, Vec<usize>) {
    let (opts, rec) = told();
    let s = Store::create(p.clone(), Path::new("/one"), opts).unwrap();
    commit(&s);
    drop(s);
    let one = registered(&rec);
    assert!(!one.is_empty());
    let s = Store::create(p.clone(), Path::new("/a"), StoreOptions::default()).unwrap();
    commit(&s);
    (s, one)
}

/// A copy's target is placed and registered as its options ask, exactly as
/// a store created with them; its source is neither (its pools would more
/// than double what a caller expects registered).
#[test]
fn test_a_copy_places_and_registers_its_target_and_never_its_source() {
    let p = platform(10, true, Some(0));
    p.with_world(|w| w.set_thread_node_result(Some(Ok(()))));
    let (s, one) = a_source(&p);
    drop(s);
    let before = p.with_world(|w| w.thread_node_calls()).len();
    let mut opts = CopyOptions::default();
    let _report = copy_store(p.clone(), Path::new("/a"), Path::new("/b"), opts.clone()).unwrap();
    assert_eq!(p.with_world(|w| w.thread_node_calls()).len(), before);
    let rec;
    (opts.store, rec) = told();
    let _report = copy_store(p.clone(), Path::new("/a"), Path::new("/c"), opts.clone()).unwrap();
    assert_eq!(registered(&rec), one, "the target's arenas, and only they");
    assert_eq!(p.with_world(|w| w.thread_node_calls()).len(), before + 1);
    // Refused before a target exists: nothing told.
    let rec;
    (opts.store, rec) = told();
    let _refused = copy_store(p.clone(), Path::new("/none"), Path::new("/d"), opts).unwrap_err();
    assert!(rec.calls().is_empty());
}

/// A store an import builds, and one a `StoreSink` builds, likewise.
#[test]
fn test_an_imported_store_is_placed_and_registered_as_its_options_ask() {
    let p = platform(11, true, Some(0));
    p.with_world(|w| w.set_thread_node_result(Some(Ok(()))));
    let (s, one) = a_source(&p);
    drop(p.open_dir(Path::new("/out"), true).unwrap());
    let mut files =
        FileSink::create(p.clone(), Path::new("/out"), FileSinkOptions::default()).unwrap();
    assert!(s.export(&mut files).unwrap().complete);
    drop(files);
    let before = p.with_world(|w| w.thread_node_calls()).len();

    let mut opts = StoreSinkOptions::default();
    let rec;
    (opts.store, rec) = told();
    let mut sink = StoreSink::create(p.clone(), Path::new("/b"), opts).unwrap();
    assert!(s.export(&mut sink).unwrap().complete);
    drop(sink);
    assert_eq!(registered(&rec), one, "StoreSink");
    assert_eq!(p.with_world(|w| w.thread_node_calls()).len(), before + 1);

    let mut opts = ImportOptions::default();
    let rec;
    (opts.store, rec) = told();
    let mut src =
        FileSource::open(p.clone(), Path::new("/out"), FileSourceOptions::default()).unwrap();
    let _report = import(p.clone(), Path::new("/c"), &mut src, opts).unwrap();
    assert_eq!(registered(&rec), one, "import");
    assert_eq!(p.with_world(|w| w.thread_node_calls()).len(), before + 2);
}
