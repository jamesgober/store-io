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
    HostOptions, NodePlacement, NumaPolicy, Registrar, Store, StoreOptions, test_hook,
};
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

fn placed() -> HostOptions {
    HostOptions::default().numa(NumaPolicy::DeviceNode)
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
    assert_eq!(HostOptions::default().numa, NumaPolicy::Off);
    assert!(HostOptions::default().registrar.is_none());
}

/// Asked to place on a flush-required device of node 0: the pool placed,
/// and the flush thread, started by the create, placed itself before the
/// create returned.
#[test]
fn test_a_placed_store_places_its_pool_and_its_flush_thread_before_returning() {
    let p = platform(2, true, Some(0));
    p.with_world(|w| w.set_thread_node_result(Some(Ok(()))));
    let s = Store::create_with_host(
        p.clone(),
        Path::new("/db"),
        StoreOptions::default(),
        placed(),
    )
    .unwrap();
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
    let s = Store::open_with_host(
        p.clone(),
        Path::new("/db"),
        StoreOptions::default(),
        placed(),
    )
    .unwrap();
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
    let s = Store::create_with_host(
        p.clone(),
        Path::new("/db"),
        StoreOptions::default(),
        placed(),
    )
    .unwrap();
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
    let s = Store::create_with_host(
        p.clone(),
        Path::new("/a"),
        StoreOptions::default(),
        placed(),
    )
    .unwrap();
    assert_eq!(s.report().numa.flush_thread(), NodePlacement::Unsupported);
    drop(s);
    p.with_world(|w| w.set_thread_node_result(Some(Err(EIO))));
    let s = Store::create_with_host(
        p.clone(),
        Path::new("/b"),
        StoreOptions::default(),
        placed(),
    )
    .unwrap();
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
    let s = Store::create_with_host(
        p.clone(),
        Path::new("/db"),
        StoreOptions::default(),
        placed(),
    )
    .unwrap();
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
    let s = Store::create_with_host(
        p.clone(),
        Path::new("/db"),
        StoreOptions::default(),
        placed(),
    )
    .unwrap();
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
    let s = Store::create_with_host(
        p.clone(),
        Path::new("/db"),
        StoreOptions::default(),
        placed(),
    )
    .unwrap();
    assert_eq!(s.report().numa.arena, arena_on_zero());
    assert_eq!(s.report().numa.flush_thread(), NodePlacement::NoThread);
    drop(s);
    let s = Store::open_readonly_with_host(
        p.clone(),
        Path::new("/db"),
        StoreOptions::default(),
        placed(),
    )
    .unwrap();
    assert_eq!(s.report().numa.flush_thread(), NodePlacement::NoThread);
    drop(s);
    assert!(p.with_world(|w| w.thread_node_calls()).is_empty());
    // Read-only on a store that flushes: still no thread.
    let v = platform(8, true, Some(0));
    v.with_world(|w| w.set_thread_node_result(Some(Ok(()))));
    drop(
        Store::create_with_host(
            v.clone(),
            Path::new("/db"),
            StoreOptions::default(),
            placed(),
        )
        .unwrap(),
    );
    let before = v.with_world(|w| w.thread_node_calls()).len();
    let s = Store::open_readonly_with_host(
        v.clone(),
        Path::new("/db"),
        StoreOptions::default(),
        placed(),
    )
    .unwrap();
    assert_eq!(s.report().numa.flush_thread(), NodePlacement::NoThread);
    drop(s);
    assert_eq!(v.with_world(|w| w.thread_node_calls()).len(), before);
    let v = platform(7, true, Some(0));
    let s = test_hook::without_flush_threads(|| {
        Store::create_with_host(
            v.clone(),
            Path::new("/db"),
            StoreOptions::default(),
            placed(),
        )
        .unwrap()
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
    let host = placed().registrar(Arc::clone(&rec) as Arc<dyn Registrar>);
    let s = Store::create_with_host(
        p.clone(),
        Path::new("/db"),
        StoreOptions::default(),
        host.clone(),
    )
    .unwrap();
    let live = rec.live();
    assert!(!live.is_empty(), "the store's pool");
    commit(&s);
    drop(s);
    assert!(rec.live().is_empty(), "{:?}", rec.live());
    let created = rec.calls().len();
    // An open: its metadata pool comes and goes, its pool stays.
    let s = Store::open_with_host(
        p.clone(),
        Path::new("/db"),
        StoreOptions::default(),
        host.clone(),
    )
    .unwrap();
    assert!(!rec.live().is_empty());
    assert!(
        rec.calls().len() - created >= 3,
        "the boot pool came and went"
    );
    drop(s);
    assert!(rec.live().is_empty());
    // A read-only open.
    let s = Store::open_readonly_with_host(
        p.clone(),
        Path::new("/db"),
        StoreOptions::default(),
        host.clone(),
    )
    .unwrap();
    drop(s);
    assert!(rec.live().is_empty());
    // A format-1 store's writable open is refused after both its pools
    // were made: both unregistered.
    let opts = StoreOptions {
        container_format: store_io_format::slot::FORMAT_1,
        ..StoreOptions::default()
    };
    drop(Store::create(p.clone(), Path::new("/old"), opts).unwrap());
    let before = rec.calls().len();
    let refused =
        Store::open_with_host(p.clone(), Path::new("/old"), StoreOptions::default(), host);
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
    let host = HostOptions::default().registrar(Arc::clone(&rec) as Arc<dyn Registrar>);
    let s = Store::create_with_host(p.clone(), Path::new("/db"), StoreOptions::default(), host)
        .unwrap();
    assert_eq!(s.report().numa.arena, NodePlacement::NotAsked);
    assert!(!rec.live().is_empty());
    drop(s);
    assert!(rec.live().is_empty());
    let dbg = format!(
        "{:?}",
        HostOptions::default().registrar(Arc::clone(&rec) as Arc<dyn Registrar>)
    );
    assert!(dbg.contains("registrar: true"), "{dbg}");
}
