//! The format-2 open of shadow regions (kind 4, `docs/FORMAT.md` section
//! 22; V10b2): crafted containers, their header pairs judged by section
//! 22, the state each served region keeps (its free pages the complement
//! of what both roots reach), the rollback reported, the regions that
//! cannot be used listed apart, and what the store refuses meanwhile.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

mod format2_util;

use std::path::{Path, PathBuf};

use format2_util::craft::{
    RootSlot, Shadow, region, shadow, shadow_header, tear_newer_copy_of, write_regions, write_root,
    write_shadow_entries, write_shadow_entries_with, write_shadow_slot, write_tree,
};
use format2_util::*;
use store_io_core::error::{Error, NotWrittenCause};
use store_io_core::evidence::SharedExtents;
use store_io_engine::test_hook::{shadow_lookup, shadow_probe};
use store_io_engine::{
    CONTAINER, Chunk, CopyOptions, ExportHeader, ExportOptions, ExportSink, RegionInfo, Repair,
    ShadowCause, ShadowLoss, SinkError, Store, Unavailable, copy_store,
};
use store_io_format::meta::{RegionKind, RegionState};
use store_io_format::meta2::VOLUME_META2_LEN;
use store_io_format::slot::{FORMAT_2, SlotFields, SlotIndex, encode};
use store_io_platform::{FileMode, FileName, Platform};
use store_io_sim::{FaultPlan, SimConfig, SimPlatform};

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

/// A root slot of `version` naming `dirs`.
fn root(
    index: SlotIndex,
    generation: u64,
    version: u64,
    twin: bool,
    dirs: &[store_io_format::shadow::Entry],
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

/// Every physical page of `s` but `taken`.
fn all_but(s: &Shadow, taken: &[u32]) -> Vec<u32> {
    (0..s.geometry.physical())
        .filter(|x| !taken.contains(x))
        .collect()
}

/// Shadow region "sh" on page 0 at `BASE`, provisioned: slot A the twin
/// at generation 1, slot B its partner at generation 2, version 1 naming
/// data pages 0 and 2 (at physical 0 and 1), its tree at 2 and 3.
fn provisioned(p: &SimPlatform) -> (Shadow, Vec<u32>, Vec<store_io_format::shadow::Entry>) {
    let s = shadow(0, "sh", BASE, PAGES4);
    write_shadow_entries(p, 0, &[s.entry]);
    let t = write_tree(p, &s, 1, &[(0, 0), (2, 1)], &[2, 3]);
    write_root(p, &s, 0, &root(SlotIndex::A, 1, 1, true, &t.dirs));
    write_root(p, &s, 0, &root(SlotIndex::B, 2, 1, false, &t.dirs));
    (s, t.reach, t.dirs)
}

#[test]
fn test_a_provisioned_twin_pair_opens_with_no_rollback() {
    let p = fresh(1101);
    let (s, reach, _) = provisioned(&p);
    assert_eq!(reach, [0, 1, 2, 3]);
    let st = open(&p);
    let r = st.report();
    assert!(r.unavailable.is_empty(), "{:?}", r.unavailable);
    assert!(
        r.unavailable_shadow.is_empty(),
        "{:?}",
        r.unavailable_shadow
    );
    assert!(r.metadata.shadow_rollbacks.is_empty());
    assert_eq!(st.shadow_regions(), ["sh"]);
    assert!(st.regions().is_empty(), "no public kind names it");
    let probe = shadow_probe(&st, "sh").unwrap();
    assert_eq!(probe.physical, 18);
    assert!(probe.used_b, "the partner, one generation up");
    assert_eq!(probe.versions, [Some(1), Some(1)]);
    assert_eq!(probe.free, all_but(&s, &reach));
    assert!(probe.retired.is_empty());
    assert!(!probe.read_only && !probe.foreign);
    shadow_lookup(&st, "sh").unwrap();
    assert!(matches!(st.page_region("sh"), Err(Error::NotFound { .. })));
    // Its name and space are taken.
    assert!(matches!(
        st.provision_page_region("sh", 4 * B),
        Err(Error::AlreadyExists { .. })
    ));
    let other = st.provision_page_region("other", 4 * B).unwrap();
    drop(other);
    drop(st);
    // A reopen finds the same.
    let st = open(&p);
    assert_eq!(st.shadow_regions(), ["sh"]);
    assert!(st.report().metadata.shadow_rollbacks.is_empty());
}

/// After a commit: both roots usable, the newer used; the pages only the
/// older reaches retired by the newer's version, neither free.
#[test]
fn test_two_roots_keep_both_reaches_and_retire_the_older_only() {
    let p = fresh(1102);
    let (s, reach1, _) = provisioned(&p);
    // Version 2 rewrites logical 0 at physical 4, its tree at 5 and 6.
    let t2 = write_tree(&p, &s, 2, &[(0, 4), (2, 1)], &[5, 6]);
    write_root(&p, &s, 0, &root(SlotIndex::A, 3, 2, false, &t2.dirs));
    let st = open(&p);
    assert!(st.report().metadata.shadow_rollbacks.is_empty());
    let probe = shadow_probe(&st, "sh").unwrap();
    assert!(!probe.used_b);
    assert_eq!(probe.versions, [Some(2), Some(1)]);
    let mut both = reach1.clone();
    both.extend_from_slice(&t2.reach);
    assert_eq!(probe.free, all_but(&s, &both));
    let only_old: Vec<u32> = reach1
        .iter()
        .copied()
        .filter(|x| !t2.reach.contains(x))
        .collect();
    assert_eq!(only_old, [0, 2, 3]);
    assert_eq!(probe.retired, [(2, only_old)]);
}

/// A newer root torn in flight: the older served, the rollback reported;
/// its cause `UncleanStop` only when the store was not closed cleanly and
/// the torn slot is the last writer's.
#[test]
fn test_a_torn_newer_root_is_a_rollback_whose_cause_weighs_the_last_writer() {
    for (clean, mine, cause) in [
        (false, true, ShadowCause::UncleanStop),
        (false, false, ShadowCause::Decayed),
        (true, true, ShadowCause::Decayed),
    ] {
        let p = fresh(1103);
        let (s, reach1, _) = provisioned(&p);
        let st = open(&p);
        let og = st.report().owner_generation;
        if clean {
            drop(st);
        } else {
            crash_open(&p, st);
        }
        let t2 = write_tree(&p, &s, 2, &[(1, 4)], &[5, 6]);
        let owner = if mine { og } else { og - 1 };
        let mut r = root(SlotIndex::A, 3, 2, false, &t2.dirs);
        r.owner = owner;
        write_root(&p, &s, 0, &r);
        tear(&p, s.entry.header_a);
        let st = open(&p);
        let rb = &st.report().metadata.shadow_rollbacks;
        assert_eq!(rb.len(), 1, "clean={clean} mine={mine}");
        assert_eq!(rb[0].name, "sh");
        assert_eq!(rb[0].id.get(), s.id(0));
        assert_eq!(rb[0].version, 1);
        assert_eq!(rb[0].loss, ShadowLoss::Lost { version: 2 });
        assert_eq!(rb[0].cause, cause, "clean={clean} mine={mine}");
        let probe = shadow_probe(&st, "sh").unwrap();
        assert!(probe.used_b);
        assert_eq!(probe.versions, [None, Some(1)]);
        assert_eq!(
            probe.free,
            all_but(&s, &reach1),
            "the torn root's pages free"
        );
        assert!(st.report().to_string().contains("rollback"));
    }
}

/// A read-only open judges the same and writes nothing.
#[test]
fn test_a_read_only_open_reports_the_rollback_and_writes_nothing() {
    let p = fresh(1104);
    let (s, _, _) = provisioned(&p);
    let t2 = write_tree(&p, &s, 2, &[(1, 4)], &[5, 6]);
    write_root(&p, &s, 0, &root(SlotIndex::A, 3, 2, false, &t2.dirs));
    tear(&p, s.entry.header_a);
    let before = media(&p);
    let st = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
    assert_eq!(st.report().metadata.shadow_rollbacks.len(), 1);
    assert_eq!(st.shadow_regions(), ["sh"]);
    drop(st);
    assert!(media(&p) == before, "a read-only open wrote");
}

/// An unknown `ro_compat_flags` bit in either slot (here the one not used)
/// serves the region read-only for good.
#[test]
fn test_an_unknown_ro_compat_bit_in_either_slot_serves_it_read_only() {
    for in_b in [false, true] {
        let p = fresh(1105);
        let s = shadow(0, "sh", BASE, PAGES4);
        write_shadow_entries(&p, 0, &[s.entry]);
        let t = write_tree(&p, &s, 1, &[(0, 0)], &[1, 2]);
        let mut a = root(SlotIndex::A, 1, 1, true, &t.dirs);
        let mut b = root(SlotIndex::B, 2, 1, false, &t.dirs);
        if in_b {
            b.ro_compat = 1;
        } else {
            a.ro_compat = 1;
        }
        write_root(&p, &s, 0, &a);
        write_root(&p, &s, 0, &b);
        let st = open(&p);
        let probe = shadow_probe(&st, "sh").unwrap();
        assert!(probe.read_only && probe.foreign, "in_b={in_b}");
    }
}

/// Every way a shadow region cannot be used lands in `unavailable_shadow`
/// with its reason, never in `unavailable`; a lookup gives `Corruption`
/// naming it; its name stays taken; a repair releases it.
#[test]
fn test_each_unavailable_reason_is_listed_apart() {
    let p = fresh(1106);
    let span = shadow(0, "x", BASE, PAGES4).entry.span_end - BASE;
    let at = |i: u64| BASE + i * span;
    let names = [
        "released",
        "mismatch",
        "extents",
        "undecodable",
        "unreadable",
        "disagree",
        "invalid",
    ];
    let mut regions: Vec<Shadow> = names
        .iter()
        .enumerate()
        .map(|(i, n)| shadow(i as u32, n, at(i as u64), PAGES4))
        .collect();
    // An entry the entry checks refuse (no data area).
    regions[6].entry.capacity = 0;
    let entries: Vec<_> = regions.iter().map(|s| s.entry).collect();
    write_shadow_entries(&p, 0, &entries);
    let mut trees = Vec::new();
    for s in &regions[..6] {
        trees.push(write_tree(&p, s, 1, &[(0, 0)], &[1, 2]));
    }
    let a = |dirs| root(SlotIndex::A, 1, 1, true, dirs);
    let b = |dirs| root(SlotIndex::B, 2, 1, false, dirs);
    // Released: slot B's state byte says so.
    let s = &regions[0];
    write_root(&p, s, 0, &a(&trees[0].dirs));
    let mut h = shadow_header(s, s.id(0), &b(&trees[0].dirs));
    h[9] = 2;
    write_shadow_slot(&p, s, s.id(0), &b(&trees[0].dirs), &h);
    // Mismatch: slot B names another region.
    let s = &regions[1];
    write_root(&p, s, 0, &a(&trees[1].dirs));
    let h = shadow_header(s, s.id(0) + 100, &b(&trees[1].dirs));
    write_shadow_slot(&p, s, s.id(0), &b(&trees[1].dirs), &h);
    // Extents: slot B's data area one block later, past the span.
    let s = &regions[2];
    write_root(&p, s, 0, &a(&trees[2].dirs));
    let later = shadow(2, "extents", at(2) + B, PAGES4);
    let h = shadow_header(&later, s.id(0), &b(&trees[2].dirs));
    write_shadow_slot(&p, s, s.id(0), &b(&trees[2].dirs), &h);
    // Undecodable: slot B's root version 0.
    let s = &regions[3];
    write_root(&p, s, 0, &a(&trees[3].dirs));
    let mut h = shadow_header(s, s.id(0), &b(&trees[3].dirs));
    h[80..88].fill(0);
    write_shadow_slot(&p, s, s.id(0), &b(&trees[3].dirs), &h);
    // Unreadable: both slots' payloads torn.
    let s = &regions[4];
    write_root(&p, s, 0, &a(&trees[4].dirs));
    write_root(&p, s, 0, &b(&trees[4].dirs));
    tear(&p, s.entry.header_a);
    tear(&p, s.entry.header_b);
    // Disagree: one version, two roots (neither a twin).
    let s = &regions[5];
    let other = write_tree(&p, s, 1, &[(1, 3)], &[4, 5]);
    write_root(&p, s, 0, &root(SlotIndex::A, 1, 1, false, &trees[5].dirs));
    write_root(&p, s, 0, &root(SlotIndex::B, 2, 1, false, &other.dirs));

    let st = open(&p);
    assert!(
        st.report().unavailable.is_empty(),
        "{:?}",
        st.report().unavailable
    );
    assert!(st.shadow_regions().is_empty());
    let want = [
        Unavailable::HeaderReleased,
        Unavailable::HeaderMismatch,
        Unavailable::ExtentsInvalid,
        Unavailable::HeaderInvalid,
        Unavailable::HeaderUnreadable,
        Unavailable::HeaderInvalid,
        Unavailable::EntryInvalid,
    ];
    let listed = st.unavailable_shadow_regions();
    assert_eq!(listed, st.report().unavailable_shadow);
    for (i, (name, reason)) in names.iter().zip(want).enumerate() {
        let u = listed
            .iter()
            .find(|u| u.name == *name)
            .unwrap_or_else(|| panic!("{name} not listed: {listed:?}"));
        assert_eq!(u.reason, reason, "{name}");
        assert_eq!(u.id.get(), regions[i].id(0), "{name}");
        match shadow_lookup(&st, name) {
            Err(Error::Corruption { kind, ctx }) => {
                assert_eq!(kind, reason.corruption_kind(), "{name}");
                assert_eq!(ctx.region, Some(u.id), "{name}");
            }
            other => panic!("{name}: {other:?}"),
        }
        assert!(
            matches!(
                st.provision_page_region(name, 4 * B),
                Err(Error::AlreadyExists { .. })
            ),
            "{name}: its name stays taken"
        );
    }
    assert!(matches!(
        shadow_lookup(&st, "none"),
        Err(Error::NotFound { .. })
    ));
    assert!(
        st.report()
            .to_string()
            .contains("unavailable      shadow region")
    );
    // A repair releases one; the record names it.
    let id = listed[0].id;
    st.repair_unavailable(id).unwrap();
    assert!(matches!(
        st.repairs().last(),
        Some(Repair::ShadowEntryReleased { region }) if region.id == id
    ));
    assert_eq!(st.unavailable_shadow_regions().len(), 6);
    st.provision_page_region(&listed[0].name, 4 * B).unwrap();
    drop(st);
    let st = open(&p);
    assert_eq!(st.unavailable_shadow_regions().len(), 6);
}

/// A shadow region whose span reaches past the file's end is unavailable
/// (`ContainerShort`, its need named), its header pair read only for what
/// it may have written; the others are served.
#[test]
fn test_a_cut_short_shadow_region_is_listed_with_its_need() {
    let p = fresh(1107);
    let (s, _, _) = provisioned(&p);
    let far = shadow(1, "far", s.entry.span_end + (1 << 22), PAGES4);
    // The page rewritten with "far" too, the file not extended for it.
    write_shadow_entries_with(&p, 0, &[s.entry, far.entry], false);
    let t = write_tree(&p, &far, 1, &[], &[]);
    write_root(&p, &far, 0, &root(SlotIndex::A, 1, 1, true, &t.dirs));
    let file_len = media(&p).len() as u64;
    assert!(file_len < far.entry.span_end);
    let st = open(&p);
    let u = st
        .unavailable_shadow_regions()
        .into_iter()
        .find(|u| u.name == "far")
        .unwrap();
    assert_eq!(
        u.reason,
        Unavailable::ContainerShort {
            needed: far.entry.span_end,
            actual: file_len,
        }
    );
    assert_eq!(st.shadow_regions(), ["sh"]);
    assert!(st.report().metadata.shadow_rollbacks.is_empty());
}

/// A read failing other than as damage, at any read the open makes,
/// fails the open with its code or leaves the store whole: it never makes
/// a shadow root damaged.
#[test]
fn test_a_non_media_read_error_never_makes_a_root_damaged() {
    let p = fresh(1109);
    let (s, _, _) = provisioned(&p);
    let t2 = write_tree(&p, &s, 2, &[(0, 4), (1, 7)], &[5, 6]);
    write_root(&p, &s, 0, &root(SlotIndex::A, 3, 2, false, &t2.dirs));
    for read_only in [true, false] {
        let open = || {
            if read_only {
                Store::open_readonly(p.clone(), Path::new(DIR), opts())
            } else {
                Store::open(p.clone(), Path::new(DIR), opts())
            }
        };
        let before = p.with_world(|w| w.reads());
        drop(open().unwrap());
        let reads = p.with_world(|w| w.reads()) - before;
        let mut failed = 0;
        for k in 1..=reads {
            let next = p.with_world(|w| w.reads()) + k;
            p.with_world(|w| {
                *w.faults_mut() = FaultPlan {
                    fail_read: Some((next, 22)),
                    ..FaultPlan::default()
                };
            });
            match open() {
                Ok(st) => {
                    assert!(
                        st.report().metadata.shadow_rollbacks.is_empty(),
                        "read_only={read_only}: read {k} made a rollback"
                    );
                    assert!(st.unavailable_shadow_regions().is_empty());
                    assert_eq!(st.shadow_regions(), ["sh"]);
                }
                Err(Error::Io { raw, .. }) => {
                    assert_eq!(raw.code, 22, "read_only={read_only}: read {k}");
                    failed += 1;
                }
                Err(e) => panic!("read_only={read_only}: read {k}: {e:?}"),
            }
            p.with_world(|w| *w.faults_mut() = FaultPlan::default());
        }
        assert!(failed > 0, "read_only={read_only}: no failure surfaced");
    }
}

/// A crafted shadow region is copied (V10d; `format2_shadow_copy` has the
/// rest): the copy serves its root used at its own version, its free
/// pages all but what that root reaches.
#[test]
fn test_copy_of_a_crafted_shadow_region() {
    let p = fresh(1110);
    let (s, reach, _) = provisioned(&p);
    copy_store(
        p.clone(),
        Path::new(DIR),
        Path::new("/copy"),
        CopyOptions {
            store: opts(),
            ..CopyOptions::default()
        },
    )
    .unwrap();
    let t = Store::open(p.clone(), Path::new("/copy"), opts()).unwrap();
    let probe = shadow_probe(&t, "sh").unwrap();
    assert!(probe.used_b && !probe.rollback);
    assert_eq!(probe.versions, [Some(1), Some(1)]);
    assert_eq!(probe.free, all_but(&s, &reach));
}

/// `Store::unshare` treats a shadow region's span as bytes it gives blocks
/// of their own: nothing changes, the region opens the same after.
#[test]
fn test_an_unshare_moves_a_shadow_regions_bytes_only() {
    let p = fresh(1111);
    p.with_world(|w| w.set_shared_blocks(true));
    let (s, reach, _) = provisioned(&p);
    {
        let dir = p.open_dir(Path::new(DIR), false).unwrap();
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
    }
    let st = open(&p);
    let before = media(&p);
    let r = st.unshare().unwrap();
    assert_eq!(r.shared_after, SharedExtents::No);
    assert!(r.unshared_bytes >= s.entry.span_end);
    assert!(media(&p) == before, "an unshare changed bytes");
    drop(st);
    let st = open(&p);
    assert_eq!(st.shadow_regions(), ["sh"]);
    assert_eq!(shadow_probe(&st, "sh").unwrap().free, all_but(&s, &reach));
}

/// A media error under the newer root, in a tree page or in its header
/// slot, makes that slot damaged or unreadable: the older root is served
/// with a rollback, never a failed open.
#[test]
fn test_a_media_error_under_the_newer_root_is_a_rollback() {
    for (in_header, loss) in [
        (false, ShadowLoss::Lost { version: 2 }),
        (true, ShadowLoss::PossiblyLost { version: 2 }),
    ] {
        let p = fresh(1112);
        let (s, reach1, _) = provisioned(&p);
        let t2 = write_tree(&p, &s, 2, &[(1, 4)], &[5, 6]);
        write_root(&p, &s, 0, &root(SlotIndex::A, 3, 2, false, &t2.dirs));
        let file = p.with_world(|w| w.file_id(&PathBuf::from(DIR), CONTAINER).unwrap());
        let bad = if in_header {
            s.entry.header_a
        } else {
            s.page_at(5)
        };
        p.with_world(|w| w.faults_mut().bad_ranges = vec![(file, bad, bad + B)]);
        let st = open(&p);
        let rb = &st.report().metadata.shadow_rollbacks;
        assert_eq!(rb.len(), 1, "in_header={in_header}");
        assert_eq!(rb[0].version, 1);
        assert_eq!(rb[0].loss, loss, "in_header={in_header}");
        assert_eq!(rb[0].cause, ShadowCause::Decayed);
        let probe = shadow_probe(&st, "sh").unwrap();
        assert!(probe.used_b);
        assert_eq!(probe.free, all_but(&s, &reach1));
        drop(st);
        p.with_world(|w| w.faults_mut().bad_ranges.clear());
    }
}

/// Export refuses a store holding a shadow region, the region named;
/// a selection without it exports.
#[test]
fn test_export_refuses_a_store_with_a_shadow_region() {
    struct Nothing;
    impl ExportSink for Nothing {
        fn begin(&mut self, _: &ExportHeader) -> Result<(), SinkError> {
            Ok(())
        }
        fn region(&mut self, _: &RegionInfo) -> Result<(), SinkError> {
            Ok(())
        }
        fn data(&mut self, _: Chunk) -> Result<(), SinkError> {
            Ok(())
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
    }
    let p = fresh(1113);
    let (s, _, _) = provisioned(&p);
    let st = open(&p);
    for r in [
        st.export(&mut Nothing),
        st.export_with(&mut Nothing, ExportOptions::default()),
    ] {
        match r {
            Err(e) => match e.error {
                Error::NotWritten {
                    cause: NotWrittenCause::NotReady,
                    ctx,
                } => assert_eq!(ctx.region.map(|id| id.get()), Some(s.id(0))),
                other => panic!("{other:?}"),
            },
            Ok(_) => panic!("exported"),
        }
    }
    // A selection without the shadow region exports as usual.
    let pr = st.provision_page_region("pg", 4096).unwrap();
    pr.write_durable(pr.pos(0).unwrap(), &[7u8; 4096]).unwrap();
    let mut only = ExportOptions::default();
    only.regions = Some(vec!["pg".to_string()]);
    assert!(st.export_with(&mut Nothing, only).is_ok());
}

/// An unavailable shadow region may have written the extent its header
/// names, even one outside its span: a usable region written there before
/// it is possibly superseded.
#[test]
fn test_an_unavailable_shadow_regions_named_extent_supersedes() {
    let p = fresh(1114);
    let s = shadow(0, "sh", BASE, PAGES4);
    let live_at = s.entry.span_end;
    // The usable region first (page 1), so its footprint is the older.
    write_regions(
        &p,
        1,
        &[region(0, RegionKind::Append, "live", live_at, 8 * B)],
    );
    write_shadow_entries(&p, 0, &[s.entry]);
    let t = write_tree(&p, &s, 1, &[(0, 0)], &[1, 2]);
    write_root(&p, &s, 0, &root(SlotIndex::A, 1, 1, true, &t.dirs));
    // Slot B names another region (Mismatch) and an extent at the live
    // region's data.
    let over = shadow(0, "sh", live_at, PAGES4);
    let b = root(SlotIndex::B, 2, 1, false, &t.dirs);
    let h = shadow_header(&over, s.id(0) + 100, &b);
    write_shadow_slot(&p, &s, s.id(0), &b, &h);
    let st = open(&p);
    assert_eq!(st.unavailable_shadow_regions().len(), 1);
    assert_eq!(
        st.unavailable_shadow_regions()[0].reason,
        Unavailable::HeaderMismatch
    );
    assert_eq!(st.report().metadata.superseded.len(), 1);
    let live = st.append_region("live").unwrap();
    assert!(
        matches!(
            live.resume_at(0),
            Err(Error::NotWritten {
                cause: NotWrittenCause::ReadOnly,
                ..
            })
        ),
        "superseded: read-only, {:?}",
        live.resume_at(0)
    );
}

/// A shadow region possibly superseded, or on a page that is not
/// confirmed, is served read-only.
#[test]
fn test_a_superseded_or_unconfirmed_shadow_region_is_read_only() {
    // Superseded: a released region written after it over its data area.
    let p = fresh(1115);
    let (s, _, _) = provisioned(&p);
    let mut gone = region(0, RegionKind::Append, "gone", s.entry.span_end, 8 * B);
    gone.entry.span_start = s.extent().0;
    gone.extents = vec![(s.extent().0, 8 * B)];
    gone.header.state = RegionState::Released;
    write_regions(&p, 1, &[gone]);
    let st = open(&p);
    assert_eq!(st.report().metadata.superseded.len(), 1);
    let probe = shadow_probe(&st, "sh").unwrap();
    assert!(probe.read_only, "superseded");
    drop(st);
    // Unconfirmed: page 0's newer copy torn.
    let p = fresh(1116);
    provisioned(&p);
    tear_newer_copy_of(&p, 0);
    let st = open(&p);
    assert_eq!(st.shadow_regions(), ["sh"]);
    let probe = shadow_probe(&st, "sh").unwrap();
    assert!(probe.read_only, "unconfirmed page");
}

/// A copy of the volume record in slot `newest`, for the slot at
/// `other`, two generations up, torn.
fn volume_copy_torn(p: &SimPlatform, newest: u64, other: u64) -> Vec<u8> {
    let m = media(p);
    let at = newest as usize;
    let payload = m[at + 128..at + 128 + VOLUME_META2_LEN].to_vec();
    let mut slot = vec![0u8; B as usize];
    encode(
        &mut slot,
        &SlotFields {
            volume_uuid: m[at + 32..at + 48].try_into().unwrap(),
            object_id: 0,
            generation: u64_at(&m, at + 56) + 2,
            owner_generation: 1,
            slot_offset: other,
            slot_index: if other == 0 {
                SlotIndex::A
            } else {
                SlotIndex::B
            },
            log2_slot_size: m[at + 78],
            prev_header_crc32c: u32_at(&m, at + 8),
            format_major: FORMAT_2,
            meta_seq: max_meta_seq(p) + 1,
            compat_flags: 0,
        },
        &payload,
    )
    .unwrap();
    slot[128] ^= 0xff;
    slot
}

/// The cause weighs the volume record's own clean-close flag (section
/// 22), not the judged one: a record flagged clean whose pair ends
/// Unconfirmed (a damaged newer copy) still gives `Decayed` for a damaged
/// slot that record's owner wrote.
#[test]
fn test_the_cause_reads_the_records_own_clean_close_flag() {
    let p = fresh(1117);
    let (s, _, _) = provisioned(&p);
    let st = open(&p);
    let og = st.report().owner_generation;
    drop(st);
    let newest = newest_volume_slot(&p);
    let other = block(&p) - newest;
    // A newer copy that is not the next generation, torn, in the other
    // slot: damage, so the pair ends Unconfirmed while its winner (the
    // clean close's record) says clean.
    put(&p, other, &volume_copy_torn(&p, newest, other));
    let t2 = write_tree(&p, &s, 2, &[(1, 4)], &[5, 6]);
    let mut r = root(SlotIndex::A, 3, 2, false, &t2.dirs);
    r.owner = og;
    write_root(&p, &s, 0, &r);
    tear(&p, s.entry.header_a);
    let st = open(&p);
    assert!(st.report().metadata.volume_stale);
    assert!(!st.report().metadata.clean_close, "judged unclean");
    let rb = &st.report().metadata.shadow_rollbacks;
    assert_eq!(rb.len(), 1);
    assert_eq!(rb[0].cause, ShadowCause::Decayed);
}
