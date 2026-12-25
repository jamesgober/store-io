//! Shadow regions' transactions (`docs/FORMAT.md` section 22, "Commit";
//! V10c2): writes copy-on-write, read your own writes, the commit's tree
//! patching and its order (pages, one flush, the root to the other slot),
//! page reuse under the reuse rule, snapshot isolation, abort, a full
//! region, the refusals, and every crash of a commit reopening to exactly
//! the old version or the new.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use,
    clippy::print_stderr
)]

mod format2_util;

use std::path::Path;

use format2_util::audit::{audit_closed, audit_space};
use format2_util::craft::{RootSlot, shadow, write_root, write_shadow_entries, write_tree};
use format2_util::enumerate::{Outcomes, enumerate_settled};
use format2_util::*;
use store_io_core::error::{CorruptionKind, Error, NotWrittenCause};
use store_io_engine::test_hook::shadow_probe;
use store_io_engine::{ShadowCause, ShadowLoss, ShadowOptions, ShadowRegion, Store};
use store_io_format::slot::SlotIndex;
use store_io_sim::{SimConfig, SimPlatform};

const B: u64 = 4096;
const PS: usize = B as usize;
/// The table's end for `opts()`: the volume pair, then three pages.
const BASE: u64 = 2 * B + 2 * PAGES as u64 * TABLE;

fn created(seed: u64) -> (SimPlatform, Store<SimPlatform>) {
    let p = SimPlatform::new(SimConfig::volatile(seed));
    let s = create(&p);
    (p, s)
}

fn cause(e: &Error) -> Option<NotWrittenCause> {
    match e {
        Error::NotWritten { cause, .. } => Some(*cause),
        _ => None,
    }
}

/// A page of `tag` and its page number.
fn page(tag: u8, x: u32) -> Vec<u8> {
    let mut v = vec![tag; PS];
    v[..4].copy_from_slice(&x.to_le_bytes());
    v
}

fn read(r: &ShadowRegion<SimPlatform>, x: u32) -> Vec<u8> {
    let mut out = vec![0xEE; PS];
    r.snapshot().unwrap().read(x, &mut out).unwrap();
    out
}

fn zeros() -> Vec<u8> {
    vec![0; PS]
}

/// Commits `writes` (page, tag) on `r`, root bytes `root`.
fn commit(r: &ShadowRegion<SimPlatform>, writes: &[(u32, u8)], root: &[u8]) -> u64 {
    let mut t = r.begin().unwrap();
    for &(x, tag) in writes {
        t.write(x, &page(tag, x)).unwrap();
    }
    t.commit(root).unwrap().version
}

/// A commit writes its pages, patches only the tree pages on their paths,
/// and switches the root used; its writes read back in the transaction
/// first; a snapshot taken before keeps reading the old version; a reopen
/// finds exactly the state the commit left live, with no rollback.
#[test]
fn test_commit_then_read_then_reopen() {
    let (p, s) = created(1401);
    // 600 pages: three map pages under one directory page.
    let r = s.provision_shadow_region("sh", 600).unwrap();
    let n = r.physical();
    let before = r.snapshot().unwrap();
    let mut t = r.begin().unwrap();
    assert_eq!(t.base_version(), 1);
    for x in [0u32, 253, 254, 599] {
        t.write(x, &page(1, x)).unwrap();
    }
    // Rewritten in place: no more pages taken.
    let free = r.free_pages();
    t.write(253, &page(2, 253)).unwrap();
    assert_eq!(r.free_pages(), free, "a page written twice reuses its page");
    let mut out = vec![0; PS];
    t.read(253, &mut out).unwrap();
    assert_eq!(out, page(2, 253), "the transaction reads its own write");
    t.read(1, &mut out).unwrap();
    assert_eq!(out, zeros(), "and the base elsewhere");
    // 4 data pages, 2 map pages (0 and 2 hold the writes; 1 holds 254),
    // so 3 map pages, and 1 directory page.
    assert_eq!(free, n - 4 - 3 - 1);
    assert_eq!(read(&r, 0), zeros(), "nothing seen before the commit");
    let c = t.commit_at(b"root two", 77).unwrap();
    assert_eq!(c.version, 2);
    assert_eq!(r.version(), 2);
    for (x, tag) in [(0u32, 1u8), (253, 2), (254, 1), (599, 1)] {
        assert_eq!(read(&r, x), page(tag, x), "page {x}");
    }
    assert_eq!(read(&r, 1), zeros());
    let snap = r.snapshot().unwrap();
    assert_eq!(
        (snap.version(), snap.root(), snap.log_position()),
        (2, &b"root two"[..], Some(77))
    );
    drop(snap);
    // The snapshot taken before still reads version 1.
    let mut out = vec![1; PS];
    before.read(0, &mut out).unwrap();
    assert_eq!(out, zeros());
    assert_eq!(r.oldest_snapshot(), Some(1));
    drop(before);
    assert_eq!(r.oldest_snapshot(), None);
    // Version 1 reached nothing: nothing retired, the rest free.
    assert_eq!(r.free_pages(), n - 8);
    let live = shadow_probe(&s, "sh").unwrap();
    assert!(!live.used_b, "the commit went to slot A");
    assert_eq!(live.versions, [Some(2), Some(1)]);
    drop(r);
    drop(s);
    let s = open(&p);
    assert!(s.report().metadata.shadow_rollbacks.is_empty());
    assert_eq!(shadow_probe(&s, "sh").unwrap(), live, "the reopen's state");
    let r = s.shadow_region("sh").unwrap();
    assert_eq!(r.version(), 2);
    for (x, tag) in [(0u32, 1u8), (253, 2), (254, 1), (599, 1)] {
        assert_eq!(read(&r, x), page(tag, x), "page {x} after a reopen");
    }
    let snap = r.snapshot().unwrap();
    assert_eq!(
        (snap.root(), snap.log_position()),
        (&b"root two"[..], Some(77))
    );
    drop(snap);
    audit_space(&p, &s);
    drop(r);
    drop(s);
    audit_closed(&p);
}

/// Hundreds of commits, each rewriting one page: the pages the older root
/// reaches return once no reader needs them, so the free count settles at
/// N less what two consecutive roots reach (three pages each, none
/// shared), and a reopen agrees.
#[test]
fn test_many_commits_reuse_pages() {
    let (p, s) = created(1402);
    let r = s.provision_shadow_region("sh", 8).unwrap();
    let n = r.physical();
    commit(&r, &[(5, 0)], b"");
    assert_eq!(r.free_pages(), n - 3, "version 1 reached nothing");
    for i in 1..300u32 {
        let v = commit(&r, &[(5, i as u8)], &i.to_le_bytes());
        assert_eq!(v, u64::from(i) + 2);
        assert_eq!(r.free_pages(), n - 6, "commit {i}");
    }
    assert_eq!(read(&r, 5), page(43, 5));
    let live = shadow_probe(&s, "sh").unwrap();
    assert_eq!(live.free.len() as u32, n - 6);
    drop(r);
    crash_open(&p, s);
    let s = open(&p);
    assert!(s.report().metadata.shadow_rollbacks.is_empty());
    let probe = shadow_probe(&s, "sh").unwrap();
    assert_eq!(probe.free, live.free, "a reopen frees the same pages");
    assert_eq!(probe.retired, live.retired);
    let r = s.shadow_region("sh").unwrap();
    assert_eq!((r.version(), read(&r, 5)), (301, page(43, 5)));
    // And it commits on.
    commit(&r, &[(0, 9)], b"");
    assert_eq!(read(&r, 0), page(9, 0));
    assert_eq!(read(&r, 5), page(43, 5));
}

/// A snapshot keeps reading its version while later commits run: the
/// pages it reaches are not reused until it drops.
#[test]
fn test_snapshot_isolation_across_commits() {
    let (_p, s) = created(1403);
    let r = s.provision_shadow_region("sh", 8).unwrap();
    let n = r.physical();
    commit(&r, &[(0, 1), (1, 1)], b"");
    let old = r.snapshot().unwrap();
    assert_eq!(old.version(), 2);
    // Version 2 reaches four pages; each commit since takes three more,
    // none returned while the snapshot holds version 2: N = 30 holds six.
    for i in 0..6u8 {
        commit(&r, &[(0, 10 + i)], b"");
        let mut out = vec![0; PS];
        old.read(0, &mut out).unwrap();
        assert_eq!(out, page(1, 0), "commit {i}");
        old.read(1, &mut out).unwrap();
        assert_eq!(out, page(1, 1));
    }
    assert_eq!(r.oldest_snapshot(), Some(2));
    let held = r.free_pages();
    assert_eq!(held, n - 4 - 6 * 3);
    // The next two fit; the one after does not, while it holds.
    commit(&r, &[(0, 20)], b"");
    commit(&r, &[(0, 21)], b"");
    let mut t = r.begin().unwrap();
    let e = t.write(0, &page(22, 0)).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::RegionFull), "{e:?}");
    drop(t);
    let held = r.free_pages();
    drop(old);
    assert_eq!(r.oldest_snapshot(), None);
    // Its pages return (version 2's data page 0, its map and directory
    // pages, and every version's since that the slots no longer hold).
    assert!(r.free_pages() > held);
    // Two roots, versions 10 and 9: page 1 shared, page 0's data, map and
    // directory pages each per root.
    assert_eq!(r.free_pages(), n - 7);
    assert_eq!(read(&r, 0), page(21, 0));
}

/// A transaction dropped uncommitted gives its pages back, and the region
/// takes another; one transaction is open at a time.
#[test]
fn test_abort_returns_pages_and_one_transaction_at_a_time() {
    let (_p, s) = created(1404);
    let r = s.provision_shadow_region("sh", 8).unwrap();
    let n = r.free_pages();
    let mut t = r.begin().unwrap();
    for x in 0..3 {
        t.write(x, &page(1, x)).unwrap();
    }
    assert_eq!(r.free_pages(), n - 5);
    let e = r.begin().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::Overlap), "{e:?}");
    drop(t);
    assert_eq!(r.free_pages(), n, "every page back");
    assert_eq!(read(&r, 0), zeros());
    assert_eq!(r.version(), 1);
    // Another begins, and commits.
    commit(&r, &[(2, 3)], b"");
    assert_eq!(read(&r, 2), page(3, 2));
}

/// A region with too few free pages refuses the write (`RegionFull`),
/// taking nothing: the transaction holds what it wrote and still commits.
#[test]
fn test_a_full_region_refuses_the_write_and_keeps_the_transaction() {
    let (_p, s) = created(1405);
    // Four pages, no reserve: the least N, 2 (4 + 1 + 1) + 3 = 15.
    let r = s
        .provision_shadow_region_with("sh", ShadowOptions::new(4).reserve(0))
        .unwrap();
    assert_eq!(r.physical(), 15);
    commit(&r, &[(0, 1), (1, 1), (2, 1), (3, 1)], b"");
    commit(&r, &[(0, 2), (1, 2), (2, 2), (3, 2)], b"");
    // Two roots of six pages each.
    assert_eq!(r.free_pages(), 3);
    let mut t = r.begin().unwrap();
    t.write(0, &page(3, 0)).unwrap();
    assert_eq!(r.free_pages(), 0);
    let e = t.write(1, &page(3, 1)).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::RegionFull), "{e:?}");
    let mut out = vec![0; PS];
    t.read(0, &mut out).unwrap();
    assert_eq!(out, page(3, 0));
    t.read(1, &mut out).unwrap();
    assert_eq!(out, page(2, 1), "the refused write left the base");
    assert_eq!(t.commit(b"").unwrap().version, 4);
    assert_eq!(read(&r, 0), page(3, 0));
    assert_eq!(read(&r, 1), page(2, 1));
    // The pages only version 2 reached are free again: 6 + 3 shared...
    // versions 4 and 3 reach 6 + 3 pages (pages 1-3 shared).
    assert_eq!(r.free_pages(), 15 - 9);
}

/// The arguments and the root's size are refused before anything is
/// taken or written.
#[test]
fn test_bad_arguments_are_refused() {
    let (p, s) = created(1406);
    let r = s.provision_shadow_region("sh", 8).unwrap();
    let n = r.free_pages();
    let mut t = r.begin().unwrap();
    let e = t.write(8, &page(1, 8)).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::OutOfBounds));
    let e = t.write(0, &[0u8; 100]).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::InvalidOptions));
    let mut short = vec![0u8; 100];
    let e = t.read(0, &mut short).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::InvalidOptions));
    assert_eq!(r.free_pages(), n);
    t.write(0, &page(1, 0)).unwrap();
    let before = media(&p);
    let e = t.commit(&vec![7u8; PS]).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::TooLarge), "{e:?}");
    assert_eq!(r.free_pages(), n, "a refused commit gives its pages back");
    assert!(media(&p) == before, "a refused commit wrote");
    assert_eq!(r.version(), 1);
    // The largest root fits: 4096 - 128 - 80 - 64 - 16 bytes.
    let big = vec![9u8; PS - 128 - 80 - 64 - 16];
    let mut t = r.begin().unwrap();
    t.write(0, &page(4, 0)).unwrap();
    t.commit(&big).unwrap();
    assert_eq!(r.snapshot().unwrap().root(), &big[..]);
}

/// A read-only store refuses transactions.
#[test]
fn test_a_read_only_store_refuses_transactions() {
    let (p, s) = created(1407);
    let r = s.provision_shadow_region("sh", 8).unwrap();
    commit(&r, &[(0, 1)], b"");
    drop(r);
    drop(s);
    let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
    let r = s.shadow_region("sh").unwrap();
    let e = r.begin().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::ReadOnly), "{e:?}");
    assert_eq!(read(&r, 0), page(1, 0));
}

/// While a rollback is reported a region refuses transactions
/// (`RollbackPending`), and still reads the root used.
#[test]
fn test_a_pending_rollback_refuses_transactions() {
    let p = SimPlatform::new(SimConfig::volatile(1408));
    drop(create(&p));
    let sh = shadow(0, "sh", BASE, 4);
    write_shadow_entries(&p, 0, &[sh.entry]);
    let t1 = write_tree(&p, &sh, 1, &[(0, 0)], &[1, 2]);
    let root = |index, generation, version, twin, dirs| RootSlot {
        index,
        generation,
        owner: 1,
        version,
        twin,
        dirs,
        ro_compat: 0,
    };
    write_root(&p, &sh, 0, &root(SlotIndex::A, 1, 1, true, &t1.dirs));
    write_root(&p, &sh, 0, &root(SlotIndex::B, 2, 1, false, &t1.dirs));
    let t2 = write_tree(&p, &sh, 2, &[(1, 4)], &[5, 6]);
    write_root(&p, &sh, 0, &root(SlotIndex::A, 3, 2, false, &t2.dirs));
    tear(&p, sh.entry.header_a);
    let s = open(&p);
    assert_eq!(s.report().metadata.shadow_rollbacks.len(), 1);
    let r = s.shadow_region("sh").unwrap();
    assert!(r.rollback().is_some());
    let e = r.begin().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::RollbackPending), "{e:?}");
    assert!(r.snapshot().is_ok(), "reads serve the root used");
    assert_eq!(r.version(), 1);
}

/// A tree page that fails its checks fails the commit (`Corruption`),
/// which gives its pages back and changes nothing. (Damaged under the
/// open store: an open would have judged it and served the older root.)
#[test]
fn test_a_damaged_tree_page_fails_the_commit_and_changes_nothing() {
    for level in ["map", "directory"] {
        let (p, s) = created(1409);
        let r = s.provision_shadow_region("sh", 8).unwrap();
        commit(&r, &[(0, 1)], b"");
        // Version 2's pages, in the order taken: data, map, directory.
        let probe = shadow_probe(&s, "sh").unwrap();
        let taken: Vec<u32> = (0..r.physical())
            .filter(|x| !probe.free.contains(x))
            .collect();
        assert_eq!(taken, [0, 1, 2]);
        let x: u32 = if level == "map" { 1 } else { 2 };
        let at = (probe.fixed.0.0 + u64::from(x) * B) as usize;
        let mut bad = media(&p)[at..at + PS].to_vec();
        bad[100] ^= 0xFF;
        put(&p, at as u64, &bad);
        let n = r.free_pages();
        let mut t = r.begin().unwrap();
        t.write(3, &page(2, 3)).unwrap();
        let e = t.commit(b"").unwrap_err();
        assert!(
            matches!(
                e,
                Error::Corruption {
                    kind: CorruptionKind::Metadata,
                    ..
                }
            ),
            "{level}: {e:?}"
        );
        assert_eq!(r.free_pages(), n, "{level}: the pages back");
        assert_eq!(r.version(), 2);
        assert!(r.begin().is_ok(), "{level}: the region takes another");
    }
}

/// Each of a commit's writes failing in turn (EIO at its completion):
/// the store is poisoned (`DurabilityUnknown`, the crate's rule for a
/// write of unknown fate) and memory never runs ahead of the media. A tree
/// page's failure comes before anything names its pages: they go back. The
/// root's keeps them (the root may be on the media). A reopen finds the old
/// version or the new, whole: the old one unless the root was written.
#[test]
fn test_a_failed_write_of_a_commit() {
    let setup = || {
        let (p, s) = created(1412);
        let r = s.provision_shadow_region("sh", 8).unwrap();
        commit(&r, &[(0, 1)], b"two");
        let mut t = r.begin().unwrap();
        t.write(3, &page(2, 3)).unwrap();
        (p, s, r, t)
    };
    // The commit's writes: two tree pages, then the root.
    let (p, _s, _r, t) = setup();
    let first = p.with_world(|w| w.writes());
    t.commit(b"three").unwrap();
    let writes = p.with_world(|w| w.writes()) - first;
    assert_eq!(writes, 3);
    for nth in 1..=writes {
        let (p, s, r, t) = setup();
        let free = r.free_pages();
        let first = p.with_world(|w| w.writes());
        p.with_world(|w| w.faults_mut().fail_write = Some(first + nth));
        let e = t.commit(b"three").unwrap_err();
        assert!(
            matches!(e, Error::DurabilityUnknown { .. }),
            "write {nth}: {e:?}"
        );
        assert!(s.poisoned().is_some(), "write {nth}: poisoned");
        assert_eq!(r.version(), 2, "write {nth}: memory as before");
        let root = nth == writes;
        let kept = if root { free } else { free + 3 };
        assert_eq!(r.free_pages(), kept, "write {nth}: the pages");
        drop(r);
        crash_open(&p, s);
        let s = open(&p);
        assert!(s.report().metadata.shadow_rollbacks.is_empty());
        let r = s.shadow_region("sh").unwrap();
        let v = r.version();
        assert!(v == 2 || (root && v == 3), "write {nth}: version {v}");
        let want = if v == 3 { page(2, 3) } else { zeros() };
        assert_eq!(read(&r, 3), want, "write {nth}: version {v}'s page");
        assert_eq!(read(&r, 0), page(1, 0));
        // The region commits on.
        assert_eq!(commit(&r, &[(3, 4)], b"again"), v + 1, "write {nth}");
        assert_eq!(read(&r, 3), page(4, 3));
    }
}

/// A transaction's own page read back is checked against its CRC as any
/// other: damaged on the media, the read fails and leaves `out` zeroed.
#[test]
fn test_a_damaged_page_of_its_own_fails_its_read() {
    let (p, s) = created(1411);
    let r = s.provision_shadow_region("sh", 8).unwrap();
    let mut t = r.begin().unwrap();
    t.write(3, &page(1, 3)).unwrap();
    // Its pages, in the order taken: data, map, directory.
    let probe = shadow_probe(&s, "sh").unwrap();
    let taken: Vec<u32> = (0..r.physical())
        .filter(|x| !probe.free.contains(x))
        .collect();
    assert_eq!(taken, [0, 1, 2]);
    let mut out = vec![0u8; PS];
    t.read(3, &mut out).unwrap();
    assert_eq!(out, page(1, 3));
    let at = probe.fixed.0.0 as usize;
    let mut bad = media(&p)[at..at + PS].to_vec();
    bad[7] ^= 0x01;
    put(&p, at as u64, &bad);
    let mut out = vec![1u8; PS];
    let e = t.read(3, &mut out).unwrap_err();
    assert!(
        matches!(
            e,
            Error::Corruption {
                kind: CorruptionKind::Metadata,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(out.iter().all(|&b| b == 0), "out zeroed");
}

/// A store poisoned by another call while a commit waits on its root's
/// flush (the root written, the flush done but never counted): the commit
/// reports `DurabilityUnknown`, never a refusal, and keeps its pages (the
/// root may name them); the reopen finds the new version.
#[test]
fn test_a_store_poisoned_during_the_roots_flush() {
    let setup = || {
        let p = SimPlatform::new(SimConfig::volatile(1420));
        let s = create(&p);
        let r = s.provision_shadow_region("sh", 4).unwrap();
        commit(&r, &[(0, 1)], b"two");
        (p, s, r)
    };
    let op = |r: &ShadowRegion<SimPlatform>| {
        let mut t = r.begin().unwrap();
        t.write(1, &page(3, 1)).unwrap();
        t.commit(b"three")
    };
    // The commit's last step is the root's flush.
    let n = {
        let (p, _s, r) = setup();
        let (done, n) = count_steps(&p, || op(&r));
        assert_eq!(done.unwrap().version, 3);
        n
    };
    let (p, s, r) = setup();
    let free = r.free_pages();
    let e = poison_before_step(&p, &s, n, || op(&r)).unwrap_err();
    assert!(matches!(e, Error::DurabilityUnknown { .. }), "{e:?}");
    assert!(r.free_pages() < free, "its pages kept");
    drop(r);
    crash_open(&p, s);
    let s = open(&p);
    let r = s.shadow_region("sh").unwrap();
    assert_eq!(r.version(), 3);
    assert_eq!(read(&r, 1), page(3, 1));
    assert!(r.rollback().is_none());
    audit_space(&p, &s);
}

/// `oldest_snapshot` names the caller's snapshots only: an open
/// transaction's read of its base is not one.
#[test]
fn test_oldest_snapshot_leaves_out_the_transactions_base() {
    let p = SimPlatform::new(SimConfig::volatile(1425));
    let s = create(&p);
    let r = s.provision_shadow_region("sh", 4).unwrap();
    commit(&r, &[(0, 1)], b"two");
    let t = r.begin().unwrap();
    assert_eq!(r.oldest_snapshot(), None);
    let snap = r.snapshot().unwrap();
    assert_eq!(r.oldest_snapshot(), Some(2));
    drop(t);
    assert_eq!(r.oldest_snapshot(), Some(2));
    let mut t = r.begin().unwrap();
    t.write(0, &page(3, 0)).unwrap();
    assert_eq!(t.commit(b"three").unwrap().version, 3);
    assert_eq!(r.oldest_snapshot(), Some(2), "the snapshot of 2 lives");
    let t = r.begin().unwrap();
    assert_eq!(r.oldest_snapshot(), Some(2));
    drop(snap);
    assert_eq!(r.oldest_snapshot(), None, "3 is the transaction's base");
    drop(t);
    assert_eq!(r.oldest_snapshot(), None);
}

/// Every crash of a commit through two map pages (300 logical pages: a
/// map page holds 254 entries), made on a region reopened since its last
/// commit (its free pages and next slot rebuilt by the open): old or new,
/// whole, then committed on.
#[test]
fn test_every_crash_of_a_commit_over_two_maps_after_a_reopen() {
    let seen = Outcomes::default();
    let covered = enumerate_settled(
        1428,
        || {
            let p = SimPlatform::new(SimConfig::volatile(1428));
            let s = create(&p);
            let r = s.provision_shadow_region("sh", 300).unwrap();
            commit(&r, &[(0, 2), (299, 2)], b"two");
            drop(r);
            drop(s);
            let s = open(&p);
            (p, s)
        },
        |s| {
            let r = s.shadow_region("sh").unwrap();
            commit_any(&r, &[(5, 3), (299, 3)], b"three");
        },
        |p, case| {
            let s = open(p);
            assert!(s.unavailable_shadow_regions().is_empty(), "{case:?}");
            let r = s.shadow_region("sh").unwrap();
            assert!(r.rollback().is_none(), "{case:?}");
            assert_eq!(read(&r, 0), page(2, 0), "{case:?}");
            match r.version() {
                2 => {
                    assert_eq!(read(&r, 5), zeros(), "{case:?}");
                    assert_eq!(read(&r, 299), page(2, 299), "{case:?}");
                    seen.saw(case, "old");
                }
                3 => {
                    assert_eq!(read(&r, 5), page(3, 5), "{case:?}");
                    assert_eq!(read(&r, 299), page(3, 299), "{case:?}");
                    seen.saw(case, "new");
                }
                v => panic!("{case:?}: version {v}"),
            }
            let v = r.version();
            assert_eq!(commit(&r, &[(6, 9), (298, 9)], b"on"), v + 1, "{case:?}");
            assert_eq!(read(&r, 298), page(9, 298), "{case:?}");
            audit_space(p, &s);
            drop(r);
            drop(s);
            audit_closed(p);
        },
    );
    eprintln!("shadow commit, two maps, after a reopen: {covered:?}");
    assert!(covered.points > 1 && covered.cases > covered.points);
    seen.expect(&["new", "old"], "new");
}

/// Commits `writes` on `r` as [`commit`] does, every error ignored (a crash
/// enumeration's operation).
fn commit_any(r: &ShadowRegion<SimPlatform>, writes: &[(u32, u8)], root: &[u8]) {
    if let Ok(mut t) = r.begin() {
        for &(x, tag) in writes {
            if t.write(x, &page(tag, x)).is_err() {
                return;
            }
        }
        let _ = t.commit(root);
    }
}

/// A data write the device refuses before it is issued (its submission
/// failing): the error, nothing poisoned, its page and the tree room it
/// took given back; the transaction writes on and commits.
#[test]
fn test_a_refused_data_write_gives_its_pages_back() {
    let p = SimPlatform::new(SimConfig::volatile(1422));
    let s = create(&p);
    let r = s.provision_shadow_region("sh", 4).unwrap();
    let free = r.free_pages();
    let mut t = r.begin().unwrap();
    p.with_world(|w| w.faults_mut().fail_submit = Some((w.write_submits() + 1, 5)));
    let e = t.write(2, &page(1, 2)).unwrap_err();
    p.with_world(|w| w.faults_mut().fail_submit = None);
    assert!(!matches!(e, Error::DurabilityUnknown { .. }), "{e:?}");
    assert!(s.poisoned().is_none());
    assert_eq!(r.free_pages(), free, "the page, its map and directory back");
    t.write(2, &page(2, 2)).unwrap();
    t.write(3, &page(2, 3)).unwrap();
    assert_eq!(
        r.free_pages(),
        free - 4,
        "two pages, one map, one directory"
    );
    assert_eq!(t.commit(b"two").unwrap().version, 2);
    assert_eq!(read(&r, 2), page(2, 2));
    assert_eq!(read(&r, 3), page(2, 3));
    drop(r);
    drop(s);
    let s = open(&p);
    let r = s.shadow_region("sh").unwrap();
    assert_eq!(
        (r.version(), read(&r, 2), read(&r, 3)),
        (2, page(2, 2), page(2, 3))
    );
    audit_space(&p, &s);
}

/// A commit whose flush fails: before the root (the tree's flush), the
/// pages go back and the region holds the base version; after it (the
/// root's flush), `DurabilityUnknown` with the pages kept, the region
/// holding either version, whole. The store is poisoned both ways.
#[test]
fn test_a_commit_whose_flush_fails() {
    for (k, root) in [(1, false), (2, true)] {
        let p = SimPlatform::new(SimConfig::volatile(1423));
        let s = create(&p);
        let r = s.provision_shadow_region("sh", 4).unwrap();
        commit(&r, &[(0, 1)], b"two");
        let free = r.free_pages();
        let mut t = r.begin().unwrap();
        t.write(0, &page(2, 0)).unwrap();
        p.with_world(|w| w.faults_mut().fail_flush = Some(w.flushes() + k));
        let e = t.commit(b"three").unwrap_err();
        p.with_world(|w| w.faults_mut().fail_flush = None);
        assert!(
            matches!(e, Error::DurabilityUnknown { .. }),
            "flush {k}: {e:?}"
        );
        assert!(s.poisoned().is_some());
        if root {
            assert!(r.free_pages() < free, "the root's flush: pages kept");
        } else {
            assert_eq!(r.free_pages(), free, "the tree's flush: pages back");
        }
        drop(r);
        crash_open(&p, s);
        let s = open(&p);
        let r = s.shadow_region("sh").unwrap();
        assert!(r.rollback().is_none(), "flush {k}");
        match r.version() {
            2 => assert_eq!(read(&r, 0), page(1, 0), "flush {k}"),
            3 if root => assert_eq!(read(&r, 0), page(2, 0)),
            v => panic!("flush {k}: version {v}"),
        }
        audit_space(&p, &s);
    }
}

/// A root write the device refuses before it is issued: the error, nothing
/// poisoned, the pages back, the region on its base version; the next
/// commit takes the version and the slot this one would have.
#[test]
fn test_a_refused_root_write() {
    let setup = || {
        let p = SimPlatform::new(SimConfig::volatile(1424));
        let s = create(&p);
        let r = s.provision_shadow_region("sh", 4).unwrap();
        commit(&r, &[(0, 1)], b"two");
        (p, s, r)
    };
    let op = |r: &ShadowRegion<SimPlatform>| {
        let mut t = r.begin().unwrap();
        t.write(0, &page(2, 0)).unwrap();
        t.commit(b"three")
    };
    // The commit's last write submission is the root's.
    let last = {
        let (p, _s, r) = setup();
        let before = p.with_world(|w| w.write_submits());
        op(&r).unwrap();
        p.with_world(|w| w.write_submits()) - before
    };
    let (p, s, r) = setup();
    let free = r.free_pages();
    let probe = shadow_probe(&s, "sh").unwrap();
    p.with_world(|w| w.faults_mut().fail_submit = Some((w.write_submits() + last, 5)));
    let e = op(&r).unwrap_err();
    p.with_world(|w| w.faults_mut().fail_submit = None);
    assert!(!matches!(e, Error::DurabilityUnknown { .. }), "{e:?}");
    assert!(s.poisoned().is_none());
    assert_eq!(r.free_pages(), free, "pages back");
    assert_eq!(r.version(), 2);
    assert_eq!(read(&r, 0), page(1, 0));
    assert_eq!(shadow_probe(&s, "sh").unwrap().versions, probe.versions);
    assert_eq!(commit(&r, &[(0, 3)], b"three"), 3);
    assert_eq!(read(&r, 0), page(3, 0));
    drop(r);
    drop(s);
    let s = open(&p);
    let r = s.shadow_region("sh").unwrap();
    assert_eq!((r.version(), read(&r, 0)), (3, page(3, 0)));
    assert!(r.rollback().is_none());
    audit_space(&p, &s);
}

/// Every crash of a commit, with every fate of the writes then cached,
/// reopens to the old version (its pages as they were) or the new (its
/// pages as written): never anything else, never an unavailable region;
/// once the commit has returned, only the new. The reopened region then
/// commits again, its free pages whole.
#[test]
fn test_every_crash_of_a_commit() {
    every_crash_of_a_commit(Device::Volatile);
}

/// [`test_every_crash_of_a_commit`] on a power-safe device: each write
/// durable at completion (`dsync`), no flush.
#[test]
fn test_every_crash_of_a_commit_power_safe() {
    every_crash_of_a_commit(Device::PowerSafe);
}

/// [`test_every_crash_of_a_commit`] on a device that tears a write at its
/// 512-byte sectors, the roots long enough to span several: a torn root
/// slot reopens to the old version with a rollback (the torn slot the
/// stopped open's, so `UncleanStop`), accepted, then committed on.
#[test]
fn test_every_crash_of_a_commit_torn() {
    every_crash_of_a_commit(Device::Sectors);
}

/// The device a crash enumeration runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Device {
    Volatile,
    PowerSafe,
    /// Volatile, writes torn at 512-byte sectors.
    Sectors,
}

impl Device {
    fn config(self, seed: u64) -> SimConfig {
        match self {
            Self::Volatile => SimConfig::volatile(seed),
            Self::PowerSafe => SimConfig::power_safe(seed),
            Self::Sectors => SimConfig {
                logical_block: 512,
                ..SimConfig::volatile(seed)
            },
        }
    }

    /// Root bytes for `tag`: long enough to span sectors on `Sectors`.
    fn root(self, tag: &[u8]) -> Vec<u8> {
        if self == Self::Sectors {
            tag.iter().copied().cycle().take(2000).collect()
        } else {
            tag.to_vec()
        }
    }
}

fn every_crash_of_a_commit(device: Device) {
    let seen = Outcomes::default();
    let two = device.root(b"two");
    let three = device.root(b"three");
    let setup = || {
        let p = SimPlatform::new(device.config(1410));
        let s = create(&p);
        let r = s.provision_shadow_region("sh", 4).unwrap();
        commit(&r, &[(0, 1)], &two);
        drop(r);
        (p, s)
    };
    let covered = enumerate_settled(
        1410,
        setup,
        |s| {
            let r = s.shadow_region("sh").unwrap();
            if let Ok(mut t) = r.begin() {
                if t.write(0, &page(2, 0)).is_ok() && t.write(3, &page(2, 3)).is_ok() {
                    let _ = t.commit(&three);
                }
            }
        },
        |p, case| {
            let s = open(p);
            assert!(s.unavailable_shadow_regions().is_empty(), "{case:?}");
            let r = s.shadow_region("sh").unwrap();
            let rb = s.report().metadata.shadow_rollbacks.clone();
            match r.version() {
                2 => {
                    assert_eq!(read(&r, 0), page(1, 0), "{case:?}");
                    assert_eq!(read(&r, 3), zeros(), "{case:?}");
                    assert_eq!(r.snapshot().unwrap().root(), &two[..]);
                    if let Some(rb) = rb.first() {
                        // A torn root: the stopped open's own write. The
                        // simulator tears a new prefix over the old suffix,
                        // so its header (generation 4, above the root
                        // used's) reads: `Lost(3)`, nothing else.
                        assert_eq!(rb.loss, ShadowLoss::Lost { version: 3 }, "{case:?}");
                        assert_eq!(rb.cause, ShadowCause::UncleanStop, "{case:?}");
                        assert_eq!(r.accept_rollback().unwrap(), 4, "{case:?}");
                        assert_eq!(commit(&r, &[(1, 6)], b"on"), 5, "{case:?}");
                        assert_eq!(read(&r, 1), page(6, 1), "{case:?}");
                        assert_eq!(read(&r, 0), page(1, 0), "{case:?}");
                    }
                    seen.saw(
                        case,
                        if rb.is_empty() {
                            "old"
                        } else {
                            "old, rollback"
                        },
                    );
                }
                3 => {
                    assert!(rb.is_empty(), "{case:?}: {rb:?}");
                    assert_eq!(read(&r, 0), page(2, 0), "{case:?}");
                    assert_eq!(read(&r, 3), page(2, 3), "{case:?}");
                    assert_eq!(r.snapshot().unwrap().root(), &three[..]);
                    seen.saw(case, "new");
                }
                v => panic!("{case:?}: version {v}"),
            }
            if rb.is_empty() {
                // It commits on, over pages the open freed.
                let v = r.version();
                let mut t = r.begin().unwrap();
                t.write(1, &page(5, 1)).unwrap();
                t.write(2, &page(5, 2)).unwrap();
                assert_eq!(t.commit(b"").unwrap().version, v + 1);
                assert_eq!(read(&r, 1), page(5, 1), "{case:?}");
                assert_eq!(read(&r, 0), page(if v == 2 { 1 } else { 2 }, 0));
            }
            audit_space(p, &s);
            drop(r);
            drop(s);
            audit_closed(p);
        },
    );
    eprintln!("shadow commit ({device:?}): {covered:?}");
    assert!(covered.points > 1 && covered.cases > covered.points);
    if device == Device::Sectors {
        seen.expect(&["new", "old", "old, rollback"], "new");
    } else {
        seen.expect(&["new", "old"], "new");
    }
}
