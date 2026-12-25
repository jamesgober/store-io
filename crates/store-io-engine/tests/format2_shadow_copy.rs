//! Shadow regions copied (`docs/FORMAT.md` section 22, "copy_store", and
//! section 20; V10d): the data area byte for byte, both target slots as
//! provisioning writes them carrying the source's root used at its own
//! version, the copied tree checked before the region exists; a source
//! with a rollback reported refused, with or without `accept_stale_pages`;
//! a read-only source copied from its root used; a tree decayed since the
//! source's open caught; sharing never used for a shadow region; a swap
//! after the copy; and a power cut after any write of the copy.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

mod format2_util;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use format2_util::craft::{RootSlot, Shadow, shadow, write_root, write_shadow_entries, write_tree};
use format2_util::*;
use store_io_core::error::{CorruptionKind, Error, NotWrittenCause};
use store_io_engine::test_hook::shadow_probe;
use store_io_engine::{
    CONTAINER, COPYING, CopyOptions, CopyReport, ShadowRegion, ShareBlocks, Store, StoreOptions,
    copy_store, copy_store_shared, swap_into,
};
use store_io_format::slot::SlotIndex;
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

const B: u64 = 4096;
const PS: usize = B as usize;
/// The table's end for `opts()`: the volume pair, then three pages.
const BASE: u64 = 2 * B + 2 * PAGES as u64 * TABLE;
const TO: &str = "/copy";

fn cause(e: &Error) -> Option<NotWrittenCause> {
    match e {
        Error::NotWritten { cause, .. } => Some(*cause),
        _ => None,
    }
}

fn region_of(e: &Error) -> Option<u64> {
    match e {
        Error::NotWritten { ctx, .. } | Error::Corruption { ctx, .. } => {
            ctx.region.map(|id| id.get())
        }
        _ => None,
    }
}

fn copy_with(p: &SimPlatform, accept: bool) -> Result<CopyReport, Error> {
    copy_store(
        p.clone(),
        Path::new(DIR),
        Path::new(TO),
        CopyOptions {
            store: opts(),
            accept_stale_pages: accept,
        },
    )
}

fn copy(p: &SimPlatform) -> Result<CopyReport, Error> {
    copy_with(p, false)
}

fn target(p: &SimPlatform) -> Store<SimPlatform> {
    Store::open(p.clone(), Path::new(TO), opts()).unwrap()
}

/// Whether `TO` holds a store, or a copy's leftover (durable entries).
fn in_target(p: &SimPlatform) -> (bool, bool) {
    let has = |n| p.with_world(|w| w.media_of(&PathBuf::from(TO), n).is_some());
    (has(CONTAINER), has(COPYING))
}

/// A page of `tag` and its page number.
fn page(tag: u8, x: u32) -> Vec<u8> {
    let mut v = vec![tag; PS];
    v[..4].copy_from_slice(&x.to_le_bytes());
    v
}

/// Every logical page of `r`, as its snapshot reads them.
fn pages(r: &ShadowRegion<SimPlatform>) -> Vec<Vec<u8>> {
    let snap = r.snapshot().unwrap();
    (0..r.pages())
        .map(|x| {
            let mut out = vec![0xEE; PS];
            snap.read(x, &mut out).unwrap();
            out
        })
        .collect()
}

/// Commits `writes` (page, tag) on `r`, root bytes `root` at log position
/// `at`.
fn commit(r: &ShadowRegion<SimPlatform>, writes: &[(u32, u8)], root: &[u8], at: u64) -> u64 {
    let mut t = r.begin().unwrap();
    for &(x, tag) in writes {
        t.write(x, &page(tag, x)).unwrap();
    }
    t.commit_at(root, at).unwrap().version
}

/// A closed source in `DIR`: shadow region "sh" of 600 pages (three map
/// pages) after four commits, the last rewriting pages the first wrote;
/// and a page region beside it.
fn source(p: &SimPlatform) {
    source_filled(p, false);
}

/// As [`source`], its regions filled with the keyed pattern when `keyed`.
fn source_filled(p: &SimPlatform, keyed: bool) {
    let s = Store::create(
        p.clone(),
        Path::new(DIR),
        StoreOptions {
            keyed_fill: keyed,
            ..opts()
        },
    )
    .unwrap();
    let r = s.provision_shadow_region("sh", 600).unwrap();
    commit(&r, &[(0, 1), (253, 1), (254, 1), (599, 1)], b"one", 10);
    commit(&r, &[(1, 2), (300, 2)], b"two", 20);
    commit(&r, &[(0, 3), (598, 3)], b"three", 30);
    commit(&r, &[(253, 4), (1, 4)], b"four", 40);
    let pr = s.provision_page_region("pages", 4 * B).unwrap();
    pr.write_durable(pr.pos(B).unwrap(), &[0xAB; PS]).unwrap();
}

/// What the copy must serve: the source's version, root bytes, log
/// position, generation, geometry and every page.
/// (version, root, log position, generation, pages, physical, every page)
type Served = (u64, Vec<u8>, Option<u64>, u64, u32, u32, Vec<Vec<u8>>);

fn served(s: &Store<SimPlatform>) -> Served {
    let r = s.shadow_region("sh").unwrap();
    let snap = r.snapshot().unwrap();
    let out = (
        r.version(),
        snap.root().to_vec(),
        snap.log_position(),
        r.generation().get(),
        r.pages(),
        r.physical(),
        pages(&r),
    );
    drop(snap);
    out
}

/// A copy serves exactly the source's root used: its version, root bytes,
/// log position, generation and every page; no rollback; slot A the twin
/// and slot B its partner, both at that version; its free pages all but
/// what that root reaches; its state the one a reopen builds; writable,
/// its next commit one above, reopening whole.
#[test]
fn test_a_copy_serves_the_root_used() {
    copy_serves_the_root_used(1801, false);
}

/// As [`test_a_copy_serves_the_root_used`], the source filled with the
/// keyed pattern: the copy keeps its fill and key.
#[test]
fn test_a_keyed_copy_serves_the_root_used() {
    copy_serves_the_root_used(1809, true);
}

fn copy_serves_the_root_used(seed: u64, keyed: bool) {
    let p = SimPlatform::new(SimConfig::volatile(seed));
    source_filled(&p, keyed);
    let (want, fixed) = {
        let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
        (served(&s), shadow_probe(&s, "sh").unwrap().fixed)
    };
    assert_eq!(want.0, 5);
    let report = copy(&p).unwrap();
    assert_eq!(report.regions, 2);
    assert!(report.omitted.is_empty() && report.superseded.is_empty());
    let t = target(&p);
    assert_eq!(t.shadow_regions(), ["sh"]);
    assert!(t.report().metadata.shadow_rollbacks.is_empty());
    assert_eq!(served(&t), want);
    let live = shadow_probe(&t, "sh").unwrap();
    assert!(live.used_b, "the partner, one generation up");
    assert_eq!(live.versions, [Some(5), Some(5)]);
    assert!(live.slots[0].contains("twin: true"), "{}", live.slots[0]);
    assert!(live.slots[1].contains("twin: false"), "{}", live.slots[1]);
    assert!(!live.rollback && !live.read_only && !live.foreign);
    assert!(live.retired.is_empty(), "one root: nothing retired");
    // Its generation, fill, key and geometry kept (its extent laid out anew).
    let keep = |f: ((u64, u64), u64, u8, [u8; 16], u32, usize)| (f.0.1, f.1, f.2, f.3, f.4, f.5);
    assert_eq!(keep(live.fixed), keep(fixed));
    assert_eq!(fixed.2, u8::from(keyed), "the source's fill");
    // The tree of 4 commits on 600 pages: 7 data pages, 3 map pages and
    // the directory page reached.
    assert_eq!(live.free.len() as u32, live.physical - 7 - 3 - 1);
    drop(t);
    let t = target(&p);
    assert_eq!(
        shadow_probe(&t, "sh").unwrap(),
        live,
        "as a reopen builds it"
    );
    // Writable, and the version above the copied one next.
    let r = t.shadow_region("sh").unwrap();
    assert_eq!(commit(&r, &[(5, 9)], b"six", 60), 6);
    drop(r);
    drop(t);
    let t = target(&p);
    let r = t.shadow_region("sh").unwrap();
    assert_eq!(r.version(), 6);
    let mut got = want.6.clone();
    got[5] = page(9, 5);
    assert_eq!(pages(&r), got);
    // The page region beside it, copied as ever.
    let pr = t.page_region("pages").unwrap();
    let mut b = vec![0u8; PS];
    pr.read(pr.pos(B).unwrap(), &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 0xAB));
}

/// Shadow region "sh" on page 0 at `BASE`, crafted: slot A the twin at
/// generation 1, slot B its partner at generation 2, version 1 naming
/// pages 0 and 2 (at physical 0 and 1, its tree at 2 and 3); `ro` the
/// `ro_compat_flags` of slot B; then, when `newer`, slot A at generation 3
/// holding version 2, naming pages 0 and 1 anew (at 4 and 5, its tree at
/// 6 and 7).
fn crafted(p: &SimPlatform, ro: u32, newer: bool) -> Shadow {
    drop(create(p));
    let sh = shadow(0, "sh", BASE, 4);
    write_shadow_entries(p, 0, &[sh.entry]);
    let t1 = write_tree(p, &sh, 1, &[(0, 0), (2, 1)], &[2, 3]);
    let slot = |index, generation, version, twin, dirs, ro_compat| RootSlot {
        index,
        generation,
        owner: 1,
        version,
        twin,
        dirs,
        ro_compat,
    };
    write_root(p, &sh, 0, &slot(SlotIndex::A, 1, 1, true, &t1.dirs, 0));
    write_root(p, &sh, 0, &slot(SlotIndex::B, 2, 1, false, &t1.dirs, ro));
    if newer {
        let t2 = write_tree(p, &sh, 2, &[(0, 4), (1, 5)], &[6, 7]);
        write_root(p, &sh, 0, &slot(SlotIndex::A, 3, 2, false, &t2.dirs, 0));
    }
    sh
}

/// Flips one byte of the 4 KiB block at `at`.
fn flip(p: &SimPlatform, at: u64, i: usize) {
    let m = media(p);
    let mut b = m[at as usize..at as usize + PS].to_vec();
    b[i] ^= 0xff;
    put(p, at, &b);
}

/// A source region with a rollback reported is refused, with or without
/// `accept_stale_pages`, naming it, before anything is created; accepted
/// first, it is copied at the stamp, serving the root used's pages.
#[test]
fn test_a_pending_rollback_is_refused_until_accepted() {
    let p = SimPlatform::new(SimConfig::volatile(1802));
    let sh = crafted(&p, 0, true);
    // Slot A's header decays: version 2 possibly lost.
    flip(&p, sh.entry.header_a, 100);
    let id = {
        let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
        s.shadow_region("sh").unwrap().rollback().unwrap().id.get()
    };
    assert_eq!(id, sh.id(0));
    for accept in [false, true] {
        let e = copy_with(&p, accept).unwrap_err();
        assert_eq!(cause(&e), Some(NotWrittenCause::NotReady), "{e:?}");
        assert_eq!(region_of(&e), Some(id), "accept={accept}");
        assert_eq!(in_target(&p), (false, false), "nothing created");
    }
    let want = {
        let s = open(&p);
        let r = s.shadow_region("sh").unwrap();
        assert_eq!(r.accept_rollback().unwrap(), 3);
        pages(&r)
    };
    copy(&p).unwrap();
    let t = target(&p);
    let r = t.shadow_region("sh").unwrap();
    assert_eq!(r.version(), 3, "the stamp, at its own version");
    assert!(r.rollback().is_none());
    assert_eq!(pages(&r), want);
}

/// A source region served read-only (an unknown `ro_compat_flags` bit in
/// a slot) is copied from its root used; the copy is writable.
#[test]
fn test_a_read_only_source_is_copied_from_its_root_used() {
    let p = SimPlatform::new(SimConfig::volatile(1803));
    crafted(&p, 1 << 7, false);
    let want = {
        let s = open(&p);
        let r = s.shadow_region("sh").unwrap();
        assert!(r.is_read_only());
        pages(&r)
    };
    copy(&p).unwrap();
    let t = target(&p);
    let r = t.shadow_region("sh").unwrap();
    assert!(!r.is_read_only());
    assert_eq!((r.version(), pages(&r)), (1, want.clone()));
    assert_eq!(commit(&r, &[(3, 7)], b"", 0), 2);
}

/// A source tree page that decays after the source's open (here: at the
/// copy's first write) is copied as read, and the copied tree's check
/// refuses it, `Corruption(Metadata)` naming the source region, before
/// the region exists: no store is put in place, and the source is not
/// written.
#[test]
fn test_a_tree_decayed_since_the_open_fails_the_copy() {
    let p = SimPlatform::new(SimConfig::volatile(1804));
    let sh = crafted(&p, 0, false);
    let id = sh.id(0);
    let before = p.with_world(|w| w.writes());
    let done = Arc::new(AtomicBool::new(false));
    let (q, d) = (p.clone(), Arc::clone(&done));
    let map_page = sh.page_at(2);
    p.with_world(|w| {
        w.set_step_probe(Some(Arc::new(move || {
            if !d.load(Ordering::Relaxed) && q.with_world(|w| w.writes()) > before {
                d.store(true, Ordering::Relaxed);
                flip(&q, map_page, 64);
            }
            false
        })))
    });
    let e = copy(&p).unwrap_err();
    p.with_world(|w| w.set_step_probe(None));
    assert!(done.load(Ordering::Relaxed), "never decayed");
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
    assert_eq!(region_of(&e), Some(id));
    assert!(!in_target(&p).0, "no store in place");
}

/// A writer holding the source open (a transaction live) locks the copy
/// out: the copy reads only its own read-only open, where nothing commits.
#[test]
fn test_a_writer_holding_the_source_locks_the_copy() {
    let p = SimPlatform::new(SimConfig::volatile(1805));
    source(&p);
    let s = open(&p);
    let r = s.shadow_region("sh").unwrap();
    let t = r.begin().unwrap();
    let e = copy(&p).unwrap_err();
    assert!(matches!(e, Error::Locked), "{e:?}");
    drop(t);
    drop(r);
    drop(s);
    copy(&p).unwrap();
}

/// `copy_store_shared` never shares a shadow region's blocks in 0.6.x
/// (D-203 Q17): with `Prefer` it is written (the page region beside it
/// shared); with `Require` the copy is refused, naming it, before the
/// target is created, and before the clone checks (also where the file
/// system cannot share).
#[test]
fn test_sharing_writes_a_shadow_region() {
    let p = SimPlatform::new(SimConfig::power_safe(1806));
    p.with_world(|w| w.set_shared_blocks(true));
    source(&p);
    let id = {
        let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
        shadow_probe(&s, "sh").unwrap().id
    };
    let c = || CopyOptions {
        store: opts(),
        ..CopyOptions::default()
    };
    for shares in [false, true] {
        p.with_world(|w| w.set_shared_blocks(shares));
        let e = copy_store_shared(
            p.clone(),
            Path::new(DIR),
            Path::new(TO),
            c(),
            ShareBlocks::Require,
        )
        .unwrap_err();
        assert_eq!(cause(&e), Some(NotWrittenCause::NotReady), "{e:?}");
        assert_eq!(region_of(&e), Some(id), "the shadow region named: {e:?}");
        assert_eq!(
            in_target(&p),
            (false, false),
            "refused before anything is created"
        );
    }
    let shared = copy_store_shared(
        p.clone(),
        Path::new(DIR),
        Path::new(TO),
        c(),
        ShareBlocks::Prefer,
    )
    .unwrap();
    assert_eq!(shared.shared_bytes, 4 * B, "only the page region shared");
    let want = {
        let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
        served(&s)
    };
    assert_eq!(served(&target(&p)), want);
}

/// A copy of a store holding a shadow region swaps into its place
/// cleanly: no losses, the region served there as copied.
#[test]
fn test_a_swap_after_the_copy() {
    let p = SimPlatform::new(SimConfig::volatile(1807));
    source(&p);
    let want = {
        let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
        served(&s)
    };
    let report = copy(&p).unwrap();
    let r = swap_into(
        p.clone(),
        Path::new(TO),
        Path::new(DIR),
        Some(&report),
        false,
    )
    .unwrap();
    assert_eq!(r.losses, Default::default());
    let s = open(&p);
    assert_eq!(served(&s), want);
}

/// The power cut after any write of a copy of a shadow region: the source
/// is never written, no store is put in place, and the next copy puts the
/// whole copy in place, serving the source's root used. Cut by the count
/// of writes (the copying thread's, one at a time).
#[test]
fn test_a_power_cut_after_any_write_of_a_copy() {
    let small = |p: &SimPlatform| {
        let s = create(p);
        let r = s.provision_shadow_region("sh", 8).unwrap();
        commit(&r, &[(0, 1), (7, 1)], b"one", 1);
        commit(&r, &[(0, 2)], b"two", 2);
    };
    let fresh = || {
        let p = SimPlatform::new(SimConfig::volatile(1808));
        small(&p);
        p
    };
    let p = fresh();
    let want = {
        let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
        served(&s)
    };
    let before = p.with_world(|w| w.writes());
    copy(&p).unwrap();
    let n = p.with_world(|w| w.writes()) - before;
    assert!(n > 4, "{n} writes");
    for k in 0..=n {
        let p = fresh();
        let source = p.with_world(|w| w.media_of(&PathBuf::from(DIR), CONTAINER).unwrap().to_vec());
        let cut = p.with_world(|w| w.writes()) + k;
        let q = p.clone();
        p.with_world(|w| {
            w.set_step_probe(Some(Arc::new(move || q.with_world(|w| w.writes()) >= cut)))
        });
        let r = copy(&p);
        p.with_world(|w| {
            assert!(w.powered_off(), "cut after write {k}: never cut");
            w.set_step_probe(None);
            w.crash(&CrashMode::Random);
        });
        let after = p.with_world(|w| w.media_of(&PathBuf::from(DIR), CONTAINER).unwrap().to_vec());
        assert!(after == source, "cut after write {k}: the source written");
        assert!(r.is_err(), "cut after write {k}: the copy reported done");
        assert!(!in_target(&p).0, "cut after write {k}: a store in place");
        copy(&p).unwrap_or_else(|e| panic!("cut after write {k}: the next copy: {e:?}"));
        assert_eq!(served(&target(&p)), want, "cut after write {k}");
    }
}
