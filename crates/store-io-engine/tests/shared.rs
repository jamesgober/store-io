//! A writable open asks whether the container shares blocks with another
//! file (D-198, V7c): a range clone of the container (a reflink copy) makes
//! an overwrite allocate, so sharing that may exist caps a power-safe
//! store at flush-required; an extent map that cannot be read is
//! "unknown", never "none shared". A create and a read-only open do not
//! ask, nor does a file system that never shares blocks or copies on write
//! anyway. `Store::unshare` (V7d) gives the container blocks of its own,
//! in pieces, only where they share; the next open decides the class
//! again.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

use std::path::Path;

use store_io_core::class::{DurabilityClass, Reason};
use store_io_core::decide::{Trust, decide};
use store_io_core::error::{Capability, Error, NotWrittenCause, Op};
use store_io_core::evidence::{FsKind, SharedExtents, Tri};
use store_io_engine::{CONTAINER, Store, StoreOptions};
use store_io_platform::{FileMode, FileName, Platform};
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

/// A power-safe simulator whose file system shares blocks, with a closed
/// store at `/db`.
fn closed_store(seed: u64) -> SimPlatform {
    let p = SimPlatform::new(SimConfig::power_safe(seed));
    p.with_world(|w| w.set_shared_blocks(true));
    let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
    assert_eq!(s.report().shared(), SharedExtents::NotAsked);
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

/// The container's length.
fn container_len(p: &SimPlatform) -> u64 {
    let dir = p.open_dir(Path::new("/db"), false).unwrap();
    let f = p
        .open_file(&dir, &FileName::new(CONTAINER).unwrap(), FileMode::ReadOnly)
        .unwrap();
    p.size(&f).unwrap()
}

fn open(p: &SimPlatform) -> Store<SimPlatform> {
    Store::open(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap()
}

#[test]
fn test_an_open_finds_nothing_shared_and_keeps_the_class() {
    let p = closed_store(1);
    let s = open(&p);
    let r = s.report();
    assert_eq!(r.shared(), SharedExtents::No);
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
    assert_eq!(s.report().shared(), SharedExtents::NotAsked);
    assert_eq!(s.report().shared_bytes, None);
    assert!(!format!("{}", s.report()).contains("shared blocks"));
}

#[test]
fn test_a_cloned_container_opens_flush_required() {
    let p = closed_store(2);
    let len = clone_container(&p);
    let s = open(&p);
    let r = s.report();
    assert_eq!(r.shared(), SharedExtents::Yes);
    assert_eq!(r.shared_bytes, Some(len));
    assert_eq!(r.decision.class, DurabilityClass::FlushRequired);
    assert!(r.decision.reasons.contains(Reason::AllocatingLayer));
    // The reported evidence alone gives the store's own decision.
    assert_eq!(decide(&r.evidence, &Trust::default()), r.decision);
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
    assert_eq!(r.shared(), SharedExtents::Unknown);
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
        assert_eq!(s.report().shared(), SharedExtents::NotAsked, "{kind:?}");
        assert_eq!(s.report().shared_bytes, None);
        assert_eq!(s.report().decision.class, DurabilityClass::PowerSafe);
        // Nor does an unshare do anything there (not even a flush).
        let (flushes, unshares) = p.with_world(|w| (w.flushes(), w.unshares()));
        let r = s.unshare().unwrap();
        assert_eq!(r.shared_after, SharedExtents::NotAsked, "{kind:?}");
        assert_eq!(r.shared_bytes_after, None);
        assert_eq!(r.unshared_bytes, 0);
        assert_eq!(
            p.with_world(|w| (w.flushes(), w.unshares())),
            (flushes, unshares)
        );
        drop(s);
    }
    // The same clone on a file system that may share blocks: found.
    let mut other = ev;
    other.fs.kind = FsKind::Xfs;
    other.fs.cow = Tri::No;
    p.with_world(|w| w.set_evidence(Some(other)));
    let s = open(&p);
    assert_eq!(s.report().shared(), SharedExtents::Yes);
    assert_eq!(s.report().decision.class, DurabilityClass::FlushRequired);
    drop(s);
}

/// Clones the container's first `n` bytes into a new file beside it.
fn clone_prefix(p: &SimPlatform, n: u64) {
    let dir = p.open_dir(Path::new("/db"), false).unwrap();
    let from = p
        .open_file(&dir, &FileName::new(CONTAINER).unwrap(), FileMode::ReadOnly)
        .unwrap();
    let to = p
        .create_file(&dir, &FileName::new("part.sio").unwrap())
        .unwrap();
    p.allocate(&to, n).unwrap();
    p.clone_range(&from, 0, &to, 0, n).unwrap().unwrap();
    p.flush_all(&to).unwrap();
    p.sync_dir(&dir).unwrap();
}

#[test]
fn test_an_unshare_gives_the_container_its_own_blocks_and_the_next_open_its_class() {
    let p = closed_store(5);
    let len = clone_container(&p);
    let s = open(&p);
    assert_eq!(s.report().decision.class, DurabilityClass::FlushRequired);
    let r = s.unshare().unwrap();
    assert_eq!(r.shared_after, SharedExtents::No);
    assert_eq!(r.shared_bytes_after, Some(0));
    assert_eq!(r.unshared_bytes, len);
    // The open's class stays until the next open.
    assert_eq!(s.report().decision.class, DurabilityClass::FlushRequired);
    // Nothing more to do.
    let again = s.unshare().unwrap();
    assert_eq!(again.shared_after, SharedExtents::No);
    assert_eq!(again.unshared_bytes, 0);
    drop(s);
    // The store reopens (every region verified) at its class.
    let s = open(&p);
    assert_eq!(s.report().shared(), SharedExtents::No);
    assert_eq!(s.report().decision.class, DurabilityClass::PowerSafe);
    drop(s);
}

/// Pieces the map reads nothing shared in are left alone (an unshare would
/// allocate their holes).
#[test]
fn test_an_unshare_runs_only_over_pieces_that_share() {
    let p = closed_store(6);
    clone_prefix(&p, 65536);
    let opts = StoreOptions::default().with_background_io(65536);
    let s = Store::open(p.clone(), Path::new("/db"), opts).unwrap();
    assert_eq!(s.report().shared(), SharedExtents::Yes);
    assert_eq!(s.report().shared_bytes, Some(65536));
    let r = s.unshare().unwrap();
    // The pieces over the clone (grown while commits are quiet), never the
    // rest of the container.
    assert!(r.unshared_bytes >= 65536, "{r:?}");
    assert_eq!(r.unshared_bytes % 65536, 0, "{r:?}");
    assert!(r.unshared_bytes < container_len(&p), "{r:?}");
    assert_eq!(r.shared_after, SharedExtents::No);
    drop(s);
}

/// A map that cannot be read is unshared whole, and still reads unknown
/// after: never "none shared".
#[test]
fn test_an_unshare_runs_over_a_map_it_cannot_read() {
    let p = closed_store(13);
    let len = clone_container(&p);
    p.with_world(|w| w.set_shared_map_unreadable(true));
    let opts = StoreOptions::default()
        .with_background_io(256 << 10)
        .with_max_io(4 << 20);
    let s = Store::open(p.clone(), Path::new("/db"), opts).unwrap();
    assert_eq!(s.report().shared(), SharedExtents::Unknown);
    let r = s.unshare().unwrap();
    assert_eq!(r.unshared_bytes, len);
    // Commits quiet, its pieces grew past the call's 256 KiB, never past
    // 1 MiB (the metadata lock is held over each), even with 4 MiB chunks.
    assert!(len > 2 << 20, "{len}");
    let pieces = p.with_world(|w| w.unshares());
    assert_eq!(pieces, len.div_ceil(1 << 20));
    assert_eq!(r.shared_after, SharedExtents::Unknown);
    assert_eq!(r.shared_bytes_after, None);
    drop(s);
    // Its map readable again: nothing is shared.
    p.with_world(|w| w.set_shared_map_unreadable(false));
    let s = open(&p);
    assert_eq!(s.report().shared(), SharedExtents::No);
    drop(s);
}

/// Out of space at the first piece, nothing is unshared (the piece it
/// tried is flushed all the same: a real unshare may have done part of
/// it); part way, what was unshared is durable before the error returns.
/// Neither poisons; with room again the rest completes.
#[test]
fn test_an_unshare_out_of_space_poisons_nothing_and_keeps_what_it_did() {
    let p = closed_store(7);
    let len = clone_container(&p);
    let opts = StoreOptions::default().with_background_io(65536);
    let s = Store::open(p.clone(), Path::new("/db"), opts).unwrap();
    let (used, flushes) = p.with_world(|w| (w.allocated_bytes(), w.flushes()));
    p.with_world(|w| w.faults_mut().capacity = Some(used));
    let e = s.unshare().unwrap_err();
    assert!(matches!(e, Error::NoSpace { .. }), "{e:?}");
    assert!(s.poisoned().is_none());
    assert_eq!(
        p.with_world(|w| (w.unshares(), w.flushes())),
        (0, flushes + 1)
    );
    // Room for half the container.
    p.with_world(|w| w.faults_mut().capacity = Some(used + len / 2));
    let e = s.unshare().unwrap_err();
    assert!(matches!(e, Error::NoSpace { .. }), "{e:?}");
    assert!(s.poisoned().is_none());
    p.with_world(|w| {
        assert!(w.unshares() > 0);
        assert_eq!(w.flushes(), flushes + 2, "what was unshared is flushed");
        assert_eq!(w.pending_share_changes(), 0);
    });
    // With room again only the rest is unshared.
    p.with_world(|w| w.faults_mut().capacity = None);
    let r = s.unshare().unwrap();
    assert_eq!(r.shared_after, SharedExtents::No);
    assert!(r.unshared_bytes > 0 && r.unshared_bytes < len, "{r:?}");
    drop(s);
}

#[test]
fn test_an_unshare_is_refused_read_only_and_unsupported_where_the_platform_has_none() {
    let p = closed_store(8);
    clone_container(&p);
    let s = Store::open_readonly(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
    assert!(matches!(
        s.unshare(),
        Err(Error::NotWritten {
            cause: NotWrittenCause::ReadOnly,
            ..
        })
    ));
    drop(s);
    // A map that cannot be read, on a platform with no unshare.
    p.with_world(|w| {
        w.set_shared_map_unreadable(true);
        w.set_shared_blocks(false);
    });
    let s = open(&p);
    assert_eq!(s.report().shared(), SharedExtents::Unknown);
    assert!(matches!(
        s.unshare(),
        Err(Error::Unsupported {
            what: Capability::Unshare,
            ..
        })
    ));
    drop(s);
}

#[test]
fn test_an_unshare_of_a_store_that_shares_nothing_does_nothing() {
    let p = closed_store(9);
    let s = open(&p);
    let (flushes, reads) = p.with_world(|w| (w.flushes(), w.range_states()));
    let r = s.unshare().unwrap();
    // One read of the map, and not even a flush.
    assert_eq!(p.with_world(|w| w.flushes()), flushes);
    assert_eq!(p.with_world(|w| w.range_states()), reads + 1);
    assert_eq!(r.shared_after, SharedExtents::No);
    assert_eq!(r.shared_bytes_after, Some(0));
    assert_eq!(r.unshared_bytes, 0);
    drop(s);
}

/// The unshare is durable when it returns: a crash right after it keeps
/// the container's own blocks.
#[test]
fn test_an_unshare_survives_a_crash() {
    let p = closed_store(10);
    clone_container(&p);
    let s = open(&p);
    let r = s.unshare().unwrap();
    assert_eq!(r.shared_after, SharedExtents::No);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    drop(s);
    let s = open(&p);
    assert_eq!(s.report().shared(), SharedExtents::No);
    assert_eq!(s.report().decision.class, DurabilityClass::PowerSafe);
    drop(s);
}

/// A failed final flush leaves the unshare's durability unknown and
/// poisons the store, as any failed flush.
#[test]
fn test_an_unshares_failed_flush_poisons() {
    let p = closed_store(11);
    clone_container(&p);
    let s = open(&p);
    p.with_world(|w| {
        let next = w.flushes() + 1;
        w.faults_mut().fail_flush = Some(next);
    });
    let e = s.unshare().unwrap_err();
    assert!(
        matches!(
            e,
            Error::DurabilityUnknown {
                op: Op::FlushAll,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(matches!(s.unshare(), Err(Error::Poisoned { .. })));
    drop(s);
}

/// A file system that clones but cannot unshare (btrfs's `EOPNOTSUPP`)
/// is `Unsupported`; any other failure is the platform's error.
#[test]
fn test_an_unshare_the_file_system_refuses_is_unsupported_and_eio_is_io() {
    let p = closed_store(12);
    clone_container(&p);
    let s = open(&p);
    p.with_world(|w| w.set_unshare_error(Some(95)));
    assert!(matches!(
        s.unshare(),
        Err(Error::Unsupported {
            what: Capability::Unshare,
            ..
        })
    ));
    p.with_world(|w| w.set_unshare_error(Some(5)));
    let e = s.unshare().unwrap_err();
    assert!(
        matches!(e, Error::Io { op: Op::Allocate, raw, .. } if raw.code == 5),
        "{e:?}"
    );
    p.with_world(|w| w.set_unshare_error(None));
    assert_eq!(s.unshare().unwrap().shared_after, SharedExtents::No);
    drop(s);
}

/// A write into a shared block allocates, so on a full device it fails
/// (`ENOSPC`) though the block was provisioned: its durability unknown,
/// the store poisoned with that cause and later writes refused. Reopened
/// with room again, the store reads what was acknowledged and writes.
#[test]
fn test_a_write_into_a_shared_block_on_a_full_device_poisons() {
    let p = SimPlatform::new(SimConfig::power_safe(40));
    p.with_world(|w| w.set_shared_blocks(true));
    let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
    let r = s.provision_page_region("pages", 16 * 4096).unwrap();
    r.write_durable(r.pos(0).unwrap(), &[1; 4096]).unwrap();
    drop((r, s));
    clone_container(&p);
    let s = open(&p);
    let r = s.page_region("pages").unwrap();
    let used = p.with_world(|w| w.allocated_bytes());
    p.with_world(|w| w.faults_mut().capacity = Some(used));
    let e = r
        .write_durable(r.pos(4096).unwrap(), &[2; 4096])
        .unwrap_err();
    let enospc = |raw: Option<store_io_core::error::OsError>| raw.is_some_and(|o| o.code == 28);
    assert!(
        matches!(e, Error::DurabilityUnknown { op: Op::Write, raw, .. } if enospc(raw)),
        "{e:?}"
    );
    let first = s.poisoned().expect("poisoned");
    assert!(
        first.op == Some(Op::Write) && enospc(first.raw),
        "{first:?}"
    );
    let e = r.write(r.pos(8192).unwrap(), &[3; 4096]).unwrap_err();
    assert!(matches!(e, Error::Poisoned { .. }), "{e:?}");
    drop((r, s));

    p.with_world(|w| w.faults_mut().capacity = None);
    let s = open(&p);
    let r = s.page_region("pages").unwrap();
    let mut b = vec![0u8; 4096];
    r.read(r.pos(0).unwrap(), &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 1));
    r.write_durable(r.pos(4096).unwrap(), &[2; 4096]).unwrap();
    drop((r, s));
}
