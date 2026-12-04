//! A writable open asks whether the container shares blocks with another
//! file (D-198, V7c): a range clone of the container (a reflink copy) makes
//! an overwrite allocate, so sharing that may exist caps a power-safe
//! store at flush-required; an extent map that cannot be read is
//! "unknown", never "none shared". A create and a read-only open do not
//! ask, nor does a file system that never shares blocks or copies on write
//! anyway.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

use std::path::Path;

use store_io_core::class::{DurabilityClass, Reason};
use store_io_core::evidence::{FsKind, SharedExtents, Tri};
use store_io_engine::{CONTAINER, Store, StoreOptions};
use store_io_platform::{FileMode, FileName, Platform};
use store_io_sim::{SimConfig, SimPlatform};

/// A power-safe simulator whose file system shares blocks, with a closed
/// store at `/db`.
fn closed_store(seed: u64) -> SimPlatform {
    let p = SimPlatform::new(SimConfig::power_safe(seed));
    p.with_world(|w| w.set_shared_blocks(true));
    let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
    assert_eq!(s.report().shared, SharedExtents::NotAsked);
    assert_eq!(s.report().decision.class, DurabilityClass::PowerSafe);
    drop(s);
    p
}

/// Clones the whole container into a new file beside it, as a reflink
/// copy would, and makes the clone durable. Returns the bytes shared.
fn clone_container(p: &SimPlatform) -> u64 {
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
    len
}

fn open(p: &SimPlatform) -> Store<SimPlatform> {
    Store::open(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap()
}

#[test]
fn test_an_open_finds_nothing_shared_and_keeps_the_class() {
    let p = closed_store(1);
    let s = open(&p);
    let r = s.report();
    assert_eq!(r.shared, SharedExtents::No);
    assert_eq!(r.shared_bytes, Some(0));
    assert_eq!(r.decision.class, DurabilityClass::PowerSafe);
    assert!(!r.decision.reasons.contains(Reason::AllocatingLayer));
    assert!(
        format!("{r}").contains("shared blocks    No (0 bytes)"),
        "{r}"
    );
    drop(s);
    // A reader does not ask.
    let s = Store::open_readonly(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
    assert_eq!(s.report().shared, SharedExtents::NotAsked);
    assert_eq!(s.report().shared_bytes, None);
    assert!(!format!("{}", s.report()).contains("shared blocks"));
}

#[test]
fn test_a_cloned_container_opens_flush_required() {
    let p = closed_store(2);
    let len = clone_container(&p);
    let s = open(&p);
    let r = s.report();
    assert_eq!(r.shared, SharedExtents::Yes);
    assert_eq!(r.shared_bytes, Some(len));
    assert_eq!(r.decision.class, DurabilityClass::FlushRequired);
    assert!(r.decision.reasons.contains(Reason::AllocatingLayer));
    assert!(
        format!("{r}").contains(&format!("shared blocks    Yes ({len} bytes)")),
        "{r}"
    );
    drop(s);
}

#[test]
fn test_an_unreadable_extent_map_is_unknown_never_none() {
    let p = closed_store(3);
    p.with_world(|w| w.set_shared_map_unreadable(true));
    let s = open(&p);
    let r = s.report();
    assert_eq!(r.shared, SharedExtents::Unknown);
    assert_eq!(r.shared_bytes, None);
    assert_eq!(r.decision.class, DurabilityClass::FlushRequired);
    assert!(r.decision.reasons.contains(Reason::AllocatingLayer));
    drop(s);
}

/// A file system that never shares blocks has nothing to find: it is not
/// asked, so a clone the simulator made there changes nothing the open
/// reports. (One that copies on write is capped already: the open's own
/// unit tests, as such evidence refuses the simulator's open.)
#[test]
fn test_a_file_system_that_never_shares_blocks_is_not_asked() {
    let p = closed_store(4);
    clone_container(&p);
    let ev = {
        let s = open(&p);
        let ev = s.report().evidence.clone();
        drop(s);
        ev
    };
    for kind in [FsKind::Ext4, FsKind::Ntfs] {
        let mut never = ev.clone();
        never.fs.kind = kind;
        never.fs.cow = Tri::No;
        p.with_world(|w| w.set_evidence(Some(never)));
        let s = open(&p);
        assert_eq!(s.report().shared, SharedExtents::NotAsked, "{kind:?}");
        assert_eq!(s.report().shared_bytes, None);
        assert_eq!(s.report().decision.class, DurabilityClass::PowerSafe);
        drop(s);
    }
    // The same clone on a file system that may share blocks: found.
    let mut other = ev;
    other.fs.kind = FsKind::Xfs;
    other.fs.cow = Tri::No;
    p.with_world(|w| w.set_evidence(Some(other)));
    let s = open(&p);
    assert_eq!(s.report().shared, SharedExtents::Yes);
    assert_eq!(s.report().decision.class, DurabilityClass::FlushRequired);
    drop(s);
}
