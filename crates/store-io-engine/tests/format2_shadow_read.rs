//! Shadow regions' read side (`docs/FORMAT.md` section 22; V10b3):
//! `Store::shadow_region`, its accessors, and `ShadowSnapshot` reads on crafted
//! containers: written pages, pages never written (zeros), every check on
//! the way (tree pages and the data page), media errors, the version a
//! snapshot holds, reads while a rollback is reported, and lookups that
//! find nothing.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

mod format2_util;

use std::path::{Path, PathBuf};

use format2_util::craft::{RootSlot, Shadow, shadow, write_root, write_shadow_entries, write_tree};
use format2_util::*;
use store_io_core::error::{ByteRange, CorruptionKind, Error, NotWrittenCause};
use store_io_engine::test_hook::shadow_probe;
use store_io_engine::{CONTAINER, ShadowLoss, Store};
use store_io_format::shadow::Entry;
use store_io_format::slot::SlotIndex;
use store_io_sim::{SimConfig, SimPlatform};

const B: u64 = 4096;
/// The table's end for `opts()`: the volume pair, then three pages.
const BASE: u64 = 2 * B + 2 * PAGES as u64 * TABLE;
/// Four logical pages: one map page, one directory page, N = 18.
const PAGES4: u32 = 4;

fn fresh(seed: u64) -> SimPlatform {
    let p = SimPlatform::new(SimConfig::volatile(seed));
    drop(create(&p));
    p
}

fn root(
    index: SlotIndex,
    generation: u64,
    version: u64,
    twin: bool,
    dirs: &[Entry],
) -> RootSlot<'_> {
    RootSlot {
        index,
        generation,
        owner: 1,
        version,
        twin,
        dirs,
        ro_compat: 0,
    }
}

/// The bytes `write_tree` gives logical page `logical` at `version`.
fn data(logical: u32, version: u64) -> Vec<u8> {
    vec![(logical as u8) ^ (version as u8) ^ 0x5A; B as usize]
}

/// Shadow region "sh" provisioned with `pages` logical pages: slot A the
/// twin at generation 1, slot B its partner, version 1 writing `written`
/// (logical, physical), its tree at `tree`.
fn provisioned_with(p: &SimPlatform, pages: u32, written: &[(u32, u32)], tree: &[u32]) -> Shadow {
    let s = shadow(0, "sh", BASE, pages);
    write_shadow_entries(p, 0, &[s.entry]);
    let t = write_tree(p, &s, 1, written, tree);
    write_root(p, &s, 0, &root(SlotIndex::A, 1, 1, true, &t.dirs));
    write_root(p, &s, 0, &root(SlotIndex::B, 2, 1, false, &t.dirs));
    s
}

/// Four pages, logical 0 at physical 0 and 2 at 1; the map page at 2, the
/// directory page at 3.
fn provisioned(p: &SimPlatform) -> Shadow {
    provisioned_with(p, PAGES4, &[(0, 0), (2, 1)], &[2, 3])
}

fn read(snap: &store_io_engine::ShadowSnapshot<SimPlatform>, page: u32) -> Result<Vec<u8>, Error> {
    let mut out = vec![0xEEu8; B as usize];
    match snap.read(page, &mut out) {
        Ok(()) => Ok(out),
        Err(e) => {
            assert!(out.iter().all(|&b| b == 0), "a failed read left bytes");
            Err(e)
        }
    }
}

/// `Corruption(kind)` over logical pages `[first, end)`.
fn corrupt_over(e: &Error, kind: CorruptionKind, first: u64, end: u64) {
    match e {
        Error::Corruption { kind: k, ctx } => {
            assert_eq!(*k, kind, "{e:?}");
            assert!(ctx.region.is_some(), "{e:?}");
            assert_eq!(
                ctx.range,
                Some(ByteRange {
                    start: first * B,
                    end: end * B,
                }),
                "{e:?}"
            );
        }
        other => panic!("not corruption: {other:?}"),
    }
}

#[test]
fn test_written_pages_read_back_and_unwritten_ones_read_zeros() {
    let p = fresh(1201);
    provisioned(&p);
    let st = open(&p);
    let r = st.shadow_region("sh").unwrap();
    assert_eq!(r.name(), "sh");
    assert_eq!((r.pages(), r.page_size(), r.physical()), (4, 4096, 18));
    assert_eq!(r.version(), 1);
    assert!(r.rollback().is_none());
    assert!(!r.is_read_only());
    assert_eq!(r.free_pages(), 14);
    assert_eq!(r.oldest_snapshot(), None);
    let snap = r.snapshot().unwrap();
    assert_eq!(snap.version(), 1);
    assert!(snap.root().is_empty());
    assert_eq!(snap.log_position(), None);
    assert_eq!(read(&snap, 0).unwrap(), data(0, 1));
    assert_eq!(read(&snap, 2).unwrap(), data(2, 1));
    assert_eq!(read(&snap, 1).unwrap(), vec![0u8; B as usize]);
    assert_eq!(read(&snap, 3).unwrap(), vec![0u8; B as usize]);
    // Past the last page, or a buffer that is not one page.
    let mut out = vec![0xEEu8; B as usize];
    assert!(matches!(
        snap.read(4, &mut out),
        Err(Error::NotWritten {
            cause: NotWrittenCause::OutOfBounds,
            ..
        })
    ));
    let mut short = vec![0u8; B as usize - 1];
    assert!(matches!(
        snap.read(0, &mut short),
        Err(Error::NotWritten {
            cause: NotWrittenCause::InvalidOptions,
            ..
        })
    ));
    let mut long = vec![0u8; B as usize + 1];
    assert!(matches!(
        snap.read(0, &mut long),
        Err(Error::NotWritten {
            cause: NotWrittenCause::InvalidOptions,
            ..
        })
    ));
    // A clone reads the same region.
    let again = r.clone().snapshot().unwrap();
    assert_eq!(read(&again, 0).unwrap(), data(0, 1));
}

/// Several map pages: a map page never written reads as zeros through
/// its directory entry; pages past the first map page are found.
#[test]
fn test_pages_under_several_map_pages() {
    let p = fresh(1202);
    // E = 254 at 4 KiB: 600 pages are three map pages, one directory page.
    // Map page 1 (pages 254 to 507) never written.
    provisioned_with(&p, 600, &[(0, 0), (253, 1), (508, 2), (599, 3)], &[4, 5, 6]);
    let st = open(&p);
    let r = st.shadow_region("sh").unwrap();
    let snap = r.snapshot().unwrap();
    for x in [0u32, 253, 508, 599] {
        assert_eq!(read(&snap, x).unwrap(), data(x, 1), "page {x}");
    }
    for x in [1u32, 252, 254, 300, 507, 509, 598] {
        assert_eq!(read(&snap, x).unwrap(), vec![0u8; B as usize], "page {x}");
    }
}

/// As provisioned: every directory entry unwritten, every page zeros.
#[test]
fn test_a_region_never_written_reads_zeros() {
    let p = fresh(1212);
    provisioned_with(&p, 600, &[], &[]);
    let st = open(&p);
    let r = st.shadow_region("sh").unwrap();
    assert_eq!(r.free_pages(), r.physical(), "nothing reached");
    let snap = r.snapshot().unwrap();
    for x in [0u32, 299, 599] {
        assert_eq!(read(&snap, x).unwrap(), vec![0u8; B as usize], "page {x}");
    }
}

/// A damaged map page past the first names its own pages only.
#[test]
fn test_a_damaged_second_map_page_names_its_own_pages() {
    let p = fresh(1213);
    let s = provisioned_with(&p, 600, &[(0, 0), (300, 1)], &[2, 3, 4]);
    let st = open(&p);
    let r = st.shadow_region("sh").unwrap();
    let snap = r.snapshot().unwrap();
    // Map pages 0 and 1 at physical 2 and 3, the directory page at 4.
    put(&p, s.page_at(3), &vec![0u8; B as usize]);
    let e = read(&snap, 300).unwrap_err();
    corrupt_over(&e, CorruptionKind::Metadata, 254, 508);
    assert_eq!(read(&snap, 0).unwrap(), data(0, 1));
}

/// A read the device returns short is never taken for the page.
#[test]
fn test_a_short_read_is_never_the_page() {
    let p = fresh(1214);
    provisioned(&p);
    let st = open(&p);
    let r = st.shadow_region("sh").unwrap();
    let snap = r.snapshot().unwrap();
    // The directory page, the map page, then the data page.
    let next = p.with_world(|w| w.reads()) + 3;
    p.with_world(|w| w.faults_mut().short_read = Some(next));
    let got = read(&snap, 0);
    p.with_world(|w| w.faults_mut().short_read = None);
    // The fault fires on that read: never the page, always MediaError.
    match got {
        Err(Error::Corruption { kind, ctx }) => {
            assert_eq!(kind, CorruptionKind::MediaError);
            assert_eq!(ctx.range, Some(ByteRange { start: 0, end: B }));
        }
        other => panic!("{other:?}"),
    }
}

/// A read failing other than as damage (a bad handle) is `Io`, named over
/// the logical page it leaves unread, never the physical bytes.
#[test]
fn test_an_io_error_names_the_logical_page() {
    let p = fresh(1215);
    provisioned(&p);
    let st = open(&p);
    let r = st.shadow_region("sh").unwrap();
    let snap = r.snapshot().unwrap();
    // The directory page, the map page, then the data page of logical 2.
    let next = p.with_world(|w| w.reads()) + 3;
    p.with_world(|w| w.faults_mut().fail_read = Some((next, 9)));
    let got = read(&snap, 2);
    p.with_world(|w| w.faults_mut().fail_read = None);
    match got {
        Err(Error::Io { ctx, .. }) => {
            assert_eq!(
                ctx.range,
                Some(ByteRange {
                    start: 2 * B,
                    end: 3 * B
                })
            );
            assert!(ctx.region.is_some());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(read(&snap, 2).unwrap(), data(2, 1));
}

#[test]
fn test_a_data_page_failing_its_crc_is_corruption_never_the_bytes() {
    let p = fresh(1203);
    let s = provisioned(&p);
    let st = open(&p);
    put(&p, s.page_at(0), &vec![0x11u8; B as usize]);
    let r = st.shadow_region("sh").unwrap();
    let snap = r.snapshot().unwrap();
    let e = read(&snap, 0).unwrap_err();
    corrupt_over(&e, CorruptionKind::Metadata, 0, 1);
    assert_eq!(read(&snap, 2).unwrap(), data(2, 1), "the other page reads");
}

/// A page of the region's own, whole and right in itself but of an older
/// version or of another place, where a newer one belongs (what a file system
/// that loses its journal, or a device that loses a write, can leave): never
/// the bytes, before or after a new open. The newest version then either
/// refuses the page, or is given up with the loss reported.
#[test]
fn test_an_older_or_misplaced_page_of_ours_is_never_served_as_current() {
    // (from, to): what version 2 wrote at `to` is `from`'s page.
    let cases = [
        ("data of version 1", 0, 4),
        ("data of another logical page", 5, 4),
        ("the map page of version 1", 2, 6),
        ("the directory page of version 1", 3, 7),
        ("a map page as data", 6, 4),
        ("data as the map page", 4, 6),
    ];
    for (n, (what, from, to)) in cases.into_iter().enumerate() {
        let p = fresh(1220 + n as u64);
        let s = provisioned(&p);
        let t = write_tree(&p, &s, 2, &[(0, 4), (2, 5)], &[6, 7]);
        write_root(&p, &s, 0, &root(SlotIndex::A, 3, 2, false, &t.dirs));
        let swap = |p: &SimPlatform| {
            let page = media(p)[s.page_at(from) as usize..][..B as usize].to_vec();
            put(p, s.page_at(to), &page);
        };
        // Under an open store.
        let st = open(&p);
        let r = st.shadow_region("sh").unwrap();
        let snap = r.snapshot().unwrap();
        assert_eq!(snap.version(), 2, "{what}");
        swap(&p);
        let e = read(&snap, 0).unwrap_err();
        assert!(matches!(e, Error::Corruption { .. }), "{what}: {e:?}");
        drop((snap, r, st));
        // Before the open.
        let st = open(&p);
        let r = match st.shadow_region("sh") {
            Err(e) => {
                assert!(matches!(e, Error::Corruption { .. }), "{what}: {e:?}");
                continue;
            }
            Ok(r) => r,
        };
        let snap = r.snapshot().unwrap();
        match read(&snap, 0) {
            Err(e) => assert!(matches!(e, Error::Corruption { .. }), "{what}: {e:?}"),
            Ok(b) => {
                assert_eq!((snap.version(), b), (1, data(0, 1)), "{what}");
                assert!(r.rollback().is_some(), "{what}: the loss is not said");
            }
        }
    }
}

/// A map page or directory page failing its checks fails every page it
/// names, with the range of those pages; read before, its checked bytes
/// serve from the cache.
#[test]
fn test_a_tree_page_failing_its_checks_is_corruption() {
    // The map page, then the directory page.
    for at in [2u32, 3] {
        let p = fresh(1204);
        let s = provisioned(&p);
        let st = open(&p);
        let r = st.shadow_region("sh").unwrap();
        let snap = r.snapshot().unwrap();
        // Damaged after the open (which checks every tree page).
        let mut page = media(&p)[s.page_at(at) as usize..][..B as usize].to_vec();
        page[100] ^= 1;
        put(&p, s.page_at(at), &page);
        let e = read(&snap, 0).unwrap_err();
        corrupt_over(&e, CorruptionKind::Metadata, 0, 4);
        let e = read(&snap, 1).unwrap_err();
        corrupt_over(&e, CorruptionKind::Metadata, 0, 4);
        drop(snap);
        drop(r);
        drop(st);
    }
    // Read once, a tree page is kept checked: later damage to the media
    // copy does not reach a read of the same version.
    let p = fresh(1205);
    let s = provisioned(&p);
    let st = open(&p);
    let r = st.shadow_region("sh").unwrap();
    let snap = r.snapshot().unwrap();
    assert_eq!(read(&snap, 0).unwrap(), data(0, 1));
    let before = p.with_world(|w| w.reads());
    assert_eq!(read(&snap, 2).unwrap(), data(2, 1));
    assert_eq!(
        p.with_world(|w| w.reads()) - before,
        1,
        "the tree pages from the cache, the data page read"
    );
    put(&p, s.page_at(2), &vec![0u8; B as usize]);
    assert_eq!(read(&snap, 0).unwrap(), data(0, 1));
}

#[test]
fn test_a_media_error_names_the_logical_pages_left_unread() {
    let p = fresh(1206);
    let s = provisioned(&p);
    let st = open(&p);
    let file = p.with_world(|w| w.file_id(&PathBuf::from(DIR), CONTAINER).unwrap());
    let r = st.shadow_region("sh").unwrap();
    let snap = r.snapshot().unwrap();
    // The data page of logical 2.
    let bad = s.page_at(1);
    p.with_world(|w| w.faults_mut().bad_ranges = vec![(file, bad, bad + B)]);
    let e = read(&snap, 2).unwrap_err();
    corrupt_over(&e, CorruptionKind::MediaError, 2, 3);
    assert_eq!(read(&snap, 0).unwrap(), data(0, 1));
    // The map page, not yet cached: every page it names.
    let p = fresh(1207);
    let s = provisioned(&p);
    let st = open(&p);
    let file = p.with_world(|w| w.file_id(&PathBuf::from(DIR), CONTAINER).unwrap());
    let r = st.shadow_region("sh").unwrap();
    let snap = r.snapshot().unwrap();
    let bad = s.page_at(2);
    p.with_world(|w| w.faults_mut().bad_ranges = vec![(file, bad, bad + B)]);
    let e = read(&snap, 0).unwrap_err();
    corrupt_over(&e, CorruptionKind::MediaError, 0, 4);
    p.with_world(|w| w.faults_mut().bad_ranges.clear());
    assert_eq!(
        read(&snap, 0).unwrap(),
        data(0, 1),
        "read again once readable"
    );
}

/// A snapshot holds its version (`oldest_snapshot`) until it drops; the
/// pages only the older root reaches stay retired meanwhile.
#[test]
fn test_a_snapshot_holds_its_version_until_it_drops() {
    let p = fresh(1208);
    let s = provisioned(&p);
    // Version 2 rewrites logical 0 at physical 4, its tree at 5 and 6.
    let t2 = write_tree(&p, &s, 2, &[(0, 4), (2, 1)], &[5, 6]);
    write_root(&p, &s, 0, &root(SlotIndex::A, 3, 2, false, &t2.dirs));
    let st = open(&p);
    let r = st.shadow_region("sh").unwrap();
    assert_eq!(r.version(), 2);
    let retired = shadow_probe(&st, "sh").unwrap().retired;
    let free = r.free_pages();
    let a = r.snapshot().unwrap();
    let b = r.snapshot().unwrap();
    assert_eq!((a.version(), b.version()), (2, 2));
    assert_eq!(r.oldest_snapshot(), Some(2));
    assert_eq!(read(&a, 0).unwrap(), data(0, 2));
    // `write_tree` writes every page it names at its version.
    assert_eq!(read(&a, 2).unwrap(), data(2, 2));
    drop(a);
    assert_eq!(r.oldest_snapshot(), Some(2), "one still lives");
    drop(b);
    assert_eq!(r.oldest_snapshot(), None);
    // Slot B still holds version 1: its pages stay retired, none freed.
    assert_eq!(shadow_probe(&st, "sh").unwrap().retired, retired);
    assert_eq!(r.free_pages(), free);
}

/// While a rollback is reported, reads serve the root used.
#[test]
fn test_reads_while_a_rollback_is_reported_serve_the_root_used() {
    let p = fresh(1209);
    let s = provisioned(&p);
    let t2 = write_tree(&p, &s, 2, &[(1, 4)], &[5, 6]);
    write_root(&p, &s, 0, &root(SlotIndex::A, 3, 2, false, &t2.dirs));
    tear(&p, s.entry.header_a);
    let st = open(&p);
    let r = st.shadow_region("sh").unwrap();
    let rb = r.rollback().unwrap();
    assert_eq!((rb.name.as_str(), rb.version), ("sh", 1));
    assert_eq!(rb.loss, ShadowLoss::Lost { version: 2 });
    assert_eq!(rb.id.get(), s.id(0));
    assert_eq!(r.version(), 1);
    let snap = r.snapshot().unwrap();
    assert_eq!(snap.version(), 1);
    assert_eq!(read(&snap, 0).unwrap(), data(0, 1));
    assert_eq!(
        read(&snap, 1).unwrap(),
        vec![0u8; B as usize],
        "not the lost write"
    );
    // A read-only store reads the same.
    drop(snap);
    drop(r);
    drop(st);
    let st = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
    let r = st.shadow_region("sh").unwrap();
    assert!(r.rollback().is_some());
    let snap = r.snapshot().unwrap();
    assert_eq!(read(&snap, 2).unwrap(), data(2, 1));
}

/// An unknown `ro_compat_flags` bit in a slot: read-only, still read.
#[test]
fn test_a_read_only_region_still_reads() {
    let p = fresh(1210);
    let s = shadow(0, "sh", BASE, PAGES4);
    write_shadow_entries(&p, 0, &[s.entry]);
    let t = write_tree(&p, &s, 1, &[(3, 0)], &[1, 2]);
    let a = root(SlotIndex::A, 1, 1, true, &t.dirs);
    let mut b = root(SlotIndex::B, 2, 1, false, &t.dirs);
    b.ro_compat = 1;
    write_root(&p, &s, 0, &a);
    write_root(&p, &s, 0, &b);
    let st = open(&p);
    let r = st.shadow_region("sh").unwrap();
    assert!(r.is_read_only());
    let snap = r.snapshot().unwrap();
    assert_eq!(read(&snap, 3).unwrap(), data(3, 1));
}

#[test]
fn test_lookups_that_find_no_shadow_region() {
    let p = fresh(1211);
    let s = provisioned(&p);
    let st = open(&p);
    drop(st.provision_page_region("pg", 4 * B).unwrap());
    assert!(matches!(
        st.shadow_region("missing"),
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        st.shadow_region("pg"),
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        st.shadow_region(""),
        Err(Error::NotWritten {
            cause: NotWrittenCause::InvalidName,
            ..
        })
    ));
    assert!(st.shadow_region("sh").is_ok());
    drop(st);
    // Both slots unreadable: unavailable, so `Corruption` naming it.
    tear(&p, s.entry.header_a);
    tear(&p, s.entry.header_b);
    let st = open(&p);
    assert_eq!(shadows_gone(&st).len(), 1);
    match st.shadow_region("sh") {
        Err(Error::Corruption { ctx, .. }) => assert_eq!(ctx.region.unwrap().get(), s.id(0)),
        other => panic!("{other:?}"),
    }
}
