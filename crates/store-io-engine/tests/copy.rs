//! `copy_store` (v0.5 E5 C1): a store copied into a fresh format-2 one,
//! every region with its name, kind, data, size, cap, tag, region
//! generation, fill pattern and key; the source never written; refusals
//! before anything is created; a crash leaves the target name empty or
//! holding the whole copy.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

mod format2_util;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use format2_util::audit::{audit, audit_in, header_in};
use format2_util::craft::{region, tear_newer_copy_of, write_regions};
use format2_util::*;
use store_io_core::error::{CorruptionKind, Error, NotWrittenCause, Op, ReserveTag};
use store_io_engine::{
    CONTAINER, COPY_LOCK, COPYING, CopyOptions, RegionOptions, Store, StoreOptions, copy_store,
};
use store_io_format::meta::{FillPattern, RegionKind};
use store_io_platform::{FileMode, FileName, Platform};
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

const B: u64 = 4096;
/// The comparison `docs/GUIDE.md` section 14 gives for a source's removal.
mod guide {
    use store_io_core::error::Error;
    use store_io_format::meta::RegionKind;
    use store_io_sim::SimPlatform;
    type Store = store_io_engine::Store<SimPlatform>;
    type ShadowSnapshot = store_io_engine::ShadowSnapshot<SimPlatform>;
    include!("include/same_contents.rs");

    pub(super) fn same(a: &Store, b: &Store) -> bool {
        same_contents(a, b).unwrap()
    }
}

/// The source's directory in the copying tests (the target is `DIR`, which
/// the audit reads); the target's in the refusals (whose crafted sources
/// are in `DIR`).
const OTHER: &str = "/other";

fn src_opts(format: u16) -> StoreOptions {
    opts().with_container_format(format).with_keyed_fill(true)
}

fn copy_opts() -> CopyOptions {
    CopyOptions::default().with_store(opts())
}

/// The container names in `dir` (durable entries).
fn files(p: &SimPlatform, dir: &str) -> Vec<&'static str> {
    [CONTAINER, COPYING]
        .into_iter()
        .filter(|n| p.with_world(|w| w.media_of(&PathBuf::from(dir), n).is_some()))
        .collect()
}

fn copy(p: &SimPlatform, from: &str, to: &str) -> Result<store_io_engine::CopyReport, Error> {
    copy_store(p.clone(), Path::new(from), Path::new(to), copy_opts())
}

/// A source store in `OTHER` of `format`: an append region of records, a
/// page region with a page written, a slot with an object, a region from a
/// tagged reservation, one recycled (region generation 2).
fn source(p: &SimPlatform, format: u16) -> Store<SimPlatform> {
    let s = Store::create(p.clone(), Path::new(OTHER), src_opts(format)).unwrap();
    let a = s.provision_append_region("log", 64 * B).unwrap();
    for i in 0..10u8 {
        a.append_durable(&[i + 1; B as usize]).unwrap();
    }
    let pages = s.provision_page_region("pages", 32 * B).unwrap();
    pages
        .write_durable(pages.pos(5 * B).unwrap(), &[0xAB; B as usize])
        .unwrap();
    let slot = s.provision_slot("manifest").unwrap();
    slot.commit(b"the manifest").unwrap();
    let mut r = s.reserve_for(7, 64 * B).unwrap();
    r.provision_page_region("tagged", 16 * B).unwrap();
    drop(r);
    let old = s.provision_page_region("old", 8 * B).unwrap();
    old.write_durable(old.pos(0).unwrap(), &[3; B as usize])
        .unwrap();
    let again = old.recycle().unwrap();
    again
        .write_durable(again.pos(B).unwrap(), &[4; B as usize])
        .unwrap();
    s
}

/// Every source region is in the target in `DIR` with the same kind, size,
/// data, generation and tag; the slot's object too. Returns the target.
fn same(p: &SimPlatform, src: &Store<SimPlatform>) -> Store<SimPlatform> {
    let dst = open(p);
    assert_eq!(dst.report().format, 2);
    let mut want = src.regions();
    let mut got = dst.regions();
    want.sort_by(|a, b| a.name.cmp(&b.name));
    got.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(got, want, "the same regions");
    for (name, kind) in want.iter().map(|r| (&r.name, &r.kind)) {
        match kind {
            RegionKind::Append => {
                let (a, b) = (
                    src.append_region(name).unwrap(),
                    dst.append_region(name).unwrap(),
                );
                assert_eq!(a.size(), b.size(), "{name}");
                assert_eq!(a.generation(), b.generation(), "{name}");
                let (mut x, mut y) = (vec![0u8; a.size() as usize], vec![1u8; b.size() as usize]);
                a.read(0, &mut x).unwrap();
                b.read(0, &mut y).unwrap();
                assert!(x == y, "{name}: the data");
            }
            RegionKind::Page => {
                let (a, b) = (
                    src.page_region(name).unwrap(),
                    dst.page_region(name).unwrap(),
                );
                assert_eq!(a.size(), b.size(), "{name}");
                assert_eq!(a.generation(), b.generation(), "{name}");
                if a.size() > 0 {
                    let (mut x, mut y) =
                        (vec![0u8; a.size() as usize], vec![1u8; b.size() as usize]);
                    a.read(a.pos(0).unwrap(), &mut x).unwrap();
                    b.read(b.pos(0).unwrap(), &mut y).unwrap();
                    assert!(x == y, "{name}: the data");
                }
            }
            RegionKind::Slot => {
                let (a, b) = (src.slot(name).unwrap(), dst.slot(name).unwrap());
                assert_eq!(a.read(), b.read(), "{name}");
            }
            other => panic!("{name}: {other:?}"),
        }
    }
    let tags = |s: &Store<SimPlatform>| {
        let mut t: Vec<_> = s
            .space()
            .tags
            .into_iter()
            .filter(|t| t.logical > 0)
            .map(|t| (t.tag, t.logical))
            .collect();
        t.sort_unstable();
        t
    };
    assert_eq!(tags(&dst), tags(src), "the tags' data");
    assert!(tags(src).iter().any(|t| t.0 == 7));
    dst
}

/// A format-1 store copied: format 2, everything kept (zero-size regions
/// too), keyed fills still keyed (slots too), a slot's region generation 1
/// however often it was committed, the source never written; the guide's
/// comparison, which wants a clean close format 1 does not record, passes.
#[test]
fn test_a_format_1_store_is_copied_whole() {
    let p = SimPlatform::new(SimConfig::volatile(1001));
    let s = source(&p, 1);
    s.provision_page_region("empty pages", 0).unwrap();
    s.provision_append_region("empty log", 0).unwrap();
    let slot = s.slot("manifest").unwrap();
    slot.commit(b"the manifest, again").unwrap();
    drop((slot, s));
    let media_of = || {
        p.with_world(|w| {
            w.media_of(&PathBuf::from(OTHER), CONTAINER)
                .unwrap()
                .to_vec()
        })
    };
    let before = media_of();
    let report = copy(&p, OTHER, DIR).unwrap();
    assert_eq!((report.regions, report.source_format), (7, 1));
    assert!(media_of() == before, "the source never written");
    let src = Store::open_readonly(p.clone(), Path::new(OTHER), src_opts(1)).unwrap();
    assert_eq!(src.page_region("old").unwrap().generation().get(), 2);
    assert_eq!(src.page_region("empty pages").unwrap().size(), 0);
    let dst = same(&p, &src);
    assert!(guide::same(&src, &dst), "by the guide's comparison");
    assert!(dst.report().metadata.clean_close, "closed cleanly");
    assert_eq!(dst.page_region("empty pages").unwrap().size(), 0);
    assert_eq!(dst.append_region("empty log").unwrap().size(), 0);
    drop(dst);
    assert_eq!(files(&p, DIR), [CONTAINER], "the temporary name gone");
    let mut keys = Vec::new();
    for f in audit(&p) {
        let h = header_in(&p, DIR, f.id, f.header_at).unwrap().header;
        assert_eq!(h.fill, FillPattern::KeyedV1, "{}", f.name);
        assert_ne!(h.fill_key, [0; 16], "{}", f.name);
        keys.push(h.fill_key);
        let want = if f.name == "old" { 2 } else { 1 };
        assert_eq!(h.region_generation, want, "{}", f.name);
    }
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), 7, "each region its own key");
}

/// A format-2 store copied: a capped region stays capped at its cap, a
/// grown region of several extents comes out in one, every region keeps
/// its fill key and flags.
#[test]
fn test_a_format_2_store_is_copied_whole() {
    let p = SimPlatform::new(SimConfig::volatile(1002));
    let s = source(&p, 2);
    let capped = s
        .provision_page_region_with(
            "capped",
            RegionOptions::default()
                .with_size(8 * B)
                .with_max_size(64 * B),
        )
        .unwrap();
    capped.grow(16 * B).unwrap();
    let grown = s.provision_page_region("grown", 8 * B).unwrap();
    s.provision_page_region("between", 8 * B).unwrap();
    grown.grow(12 * B).unwrap();
    grown
        .write_durable(grown.pos(10 * B).unwrap(), &[9; B as usize])
        .unwrap();
    drop((capped, grown, s));
    let want: Vec<_> = audit_in(&p, OTHER)
        .into_iter()
        .map(|f| {
            let h = header_in(&p, OTHER, f.id, f.header_at).unwrap().header;
            (f.name, f.extents.len(), h.fill, h.fill_key, h.flags)
        })
        .collect();
    assert_eq!(want.iter().find(|w| w.0 == "grown").unwrap().1, 2);
    let before = media_in(&p, OTHER);
    let report = copy(&p, OTHER, DIR).unwrap();
    assert!(media_in(&p, OTHER) == before, "the source never written");
    assert_eq!((report.regions, report.source_format), (8, 2));
    let src = Store::open_readonly(p.clone(), Path::new(OTHER), src_opts(2)).unwrap();
    let dst = same(&p, &src);
    assert!(guide::same(&src, &dst), "by the guide's comparison");
    let c = dst.page_region("capped").unwrap();
    assert_eq!((c.size(), c.capacity()), (16 * B, 64 * B), "the cap kept");
    let e = c.grow(65 * B).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NoSpace {
                tag: ReserveTag::RegionLimit,
                ..
            }
        ),
        "{e:?}"
    );
    drop((c, dst));
    for f in audit(&p) {
        let h = header_in(&p, DIR, f.id, f.header_at).unwrap().header;
        let w = want.iter().find(|w| w.0 == f.name).unwrap();
        assert_eq!(f.extents.len(), w.1.min(1), "{}: laid out anew", f.name);
        assert_eq!((h.fill, h.fill_key, h.flags), (w.2, w.3, w.4), "{}", f.name);
    }
}

/// Refused before anything is created: a source with an unavailable
/// region, one with a stale page, one with a slot object larger than a
/// format-2 slot holds, a target that holds a store.
#[test]
fn test_refusals_create_nothing() {
    // An unavailable region (a header never written).
    let p = SimPlatform::new(SimConfig::volatile(1003));
    drop(create(&p));
    let mut r = region(
        0,
        RegionKind::Page,
        "broken",
        2 * B + 2 * u64::from(PAGES) * TABLE,
        8 * B,
    );
    r.write_header = false;
    write_regions(&p, 0, &[r]);
    let e = copy(&p, DIR, OTHER).unwrap_err();
    assert!(
        matches!(e, Error::NotWritten { cause: NotWrittenCause::NotReady, ref ctx } if ctx.region.is_some()),
        "{e:?}"
    );
    assert!(files(&p, OTHER).is_empty());
    // An entry of a kind from a newer release (only in the report's
    // invalid entries).
    let p = SimPlatform::new(SimConfig::volatile(1009));
    drop(create(&p));
    let base = 2 * B + 2 * u64::from(PAGES) * TABLE;
    let fine = region(0, RegionKind::Page, "fine", base, 16 * B);
    let mut newer = region(1, RegionKind::Append, "newer", base + 18 * B, 16 * B);
    newer.kind_raw = Some(9);
    write_regions(&p, 0, &[fine, newer]);
    let e = copy(&p, DIR, OTHER).unwrap_err();
    assert!(
        matches!(e, Error::NotWritten { cause: NotWrittenCause::NotReady, ref ctx } if ctx.region.is_some()),
        "{e:?}"
    );
    assert!(files(&p, OTHER).is_empty());
    // A stale page.
    let p = SimPlatform::new(SimConfig::volatile(1004));
    let s = create(&p);
    s.provision_page_region("a", 8 * B).unwrap();
    drop(s);
    tear_newer_copy_of(&p, 0);
    let e = copy(&p, DIR, OTHER).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::Frozen,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(files(&p, OTHER).is_empty());
    // A format-1 slot object larger than format 2 holds.
    let p = SimPlatform::new(SimConfig::volatile(1005));
    let s = Store::create(p.clone(), Path::new(DIR), src_opts(1)).unwrap();
    let slot = s.provision_slot("big").unwrap();
    let max2 = store_io_format::meta2::max_object(12);
    assert!(slot.capacity() > max2, "format 1's slots are larger");
    slot.commit(&vec![1u8; max2 + 1]).unwrap();
    drop((slot, s));
    let e = copy(&p, DIR, OTHER).unwrap_err();
    assert!(
        matches!(e, Error::NotWritten { cause: NotWrittenCause::TooLarge, ref ctx } if ctx.region.is_some()),
        "{e:?}"
    );
    assert!(files(&p, OTHER).is_empty());
    // A target holding a store.
    let p = SimPlatform::new(SimConfig::volatile(1006));
    drop(source(&p, 2));
    drop(create(&p));
    let before = media(&p);
    let e = copy(&p, OTHER, DIR).unwrap_err();
    assert!(matches!(e, Error::AlreadyExists { .. }), "{e:?}");
    assert!(media(&p) == before);
    assert_eq!(files(&p, DIR), [CONTAINER]);
    let dir = p.open_dir(Path::new(DIR), false).unwrap();
    for n in [COPY_LOCK, COPYING] {
        let e = p.open_file(&dir, &FileName::new(n).unwrap(), FileMode::ReadOnly);
        assert!(e.is_err(), "{n} created");
    }
}

/// Each lock a copy takes (the source's, the copy lock, the new store's)
/// failing for another reason than a holder (ENOLCK) is `Io` for the lock,
/// not `Locked`; past its last lock the copy succeeds.
#[test]
fn test_a_copy_lock_failure_that_is_not_a_holder_is_io() {
    let mut failed = 0;
    for nth in 1..=6u64 {
        let p = SimPlatform::new(SimConfig::volatile(1011));
        drop(source(&p, 2));
        p.with_world(|w| {
            let at = w.lock_calls() + nth;
            w.faults_mut().fail_lock = Some((at, 37));
        });
        match copy(&p, OTHER, DIR) {
            Ok(_) => assert!(failed > 0, "lock {nth}: no lock failed before"),
            Err(e) => {
                assert!(
                    matches!(e, Error::Io { op: store_io_core::error::Op::Lock, raw, .. } if raw.code == 37),
                    "lock {nth}: {e:?}"
                );
                failed += 1;
            }
        }
    }
    assert_eq!(
        failed, 3,
        "the source's lock, the copy lock, the new store's"
    );
}

/// Another copy into the directory holds the copy lock: `Locked`, and the
/// other copy's temporary store untouched.
#[test]
fn test_a_copy_waits_for_no_other() {
    let p = SimPlatform::new(SimConfig::volatile(1010));
    drop(source(&p, 1));
    let dir = p.open_dir(Path::new(DIR), true).unwrap();
    let lock_file = p
        .create_file(&dir, &FileName::new(COPY_LOCK).unwrap())
        .unwrap();
    let held = p.lock_exclusive(&lock_file).unwrap();
    p.create_file(&dir, &FileName::new(COPYING).unwrap())
        .unwrap();
    p.sync_dir(&dir).unwrap();
    let e = copy(&p, OTHER, DIR).unwrap_err();
    assert!(matches!(e, Error::Locked), "{e:?}");
    assert_eq!(files(&p, DIR), [COPYING], "the other copy's file kept");
    drop(held);
    copy(&p, OTHER, DIR).unwrap();
    assert_eq!(files(&p, DIR), [CONTAINER]);
    let src = Store::open_readonly(p.clone(), Path::new(OTHER), src_opts(1)).unwrap();
    drop(same(&p, &src));
}

/// A second copy into the directory started while one runs (from inside
/// its writes) is `Locked`, before touching anything; the first finishes
/// whole.
#[test]
fn test_a_second_copy_meanwhile_is_locked() {
    let p = SimPlatform::new(SimConfig::volatile(1012));
    drop(source(&p, 1));
    let second: Arc<Mutex<Option<Result<(), Error>>>> = Arc::new(Mutex::new(None));
    let started = Arc::new(AtomicBool::new(false));
    p.with_world(|w| {
        let (p, second, started) = (p.clone(), Arc::clone(&second), Arc::clone(&started));
        let writes = w.write_submits();
        w.set_submit_probe(Some(Arc::new(move || {
            // Well into the first copy (its temporary store exists), once.
            if p.with_world(|w| w.write_submits()) > writes + 8
                && !started.swap(true, Ordering::SeqCst)
            {
                let r = copy(&p, OTHER, DIR).map(|_| ());
                *second.lock().unwrap() = Some(r);
            }
        })));
    });
    let first = copy(&p, OTHER, DIR);
    p.with_world(|w| w.set_submit_probe(None));
    let second = second.lock().unwrap().take().expect("the second copy ran");
    assert!(matches!(second, Err(Error::Locked)), "{second:?}");
    first.unwrap();
    assert_eq!(files(&p, DIR), [CONTAINER]);
    let src = Store::open_readonly(p.clone(), Path::new(OTHER), src_opts(1)).unwrap();
    drop(same(&p, &src));
}

/// Whether the target holds a store is decided only by "not found": any
/// other failure to look (here a refused open) is an error, never "no
/// store", and nothing is created.
#[test]
fn test_a_target_that_cannot_be_looked_at_is_refused() {
    let p = SimPlatform::new(SimConfig::volatile(1013));
    drop(source(&p, 1));
    p.with_world(|w| {
        w.faults_mut().fail_open = Some((PathBuf::from(DIR), CONTAINER.to_owned(), 13));
    });
    let e = copy(&p, OTHER, DIR).unwrap_err();
    p.with_world(|w| w.faults_mut().fail_open = None);
    assert!(
        matches!(e, Error::Io { raw, .. } if raw.code == 13),
        "{e:?}"
    );
    let dir = p.open_dir(Path::new(DIR), false).unwrap();
    for n in [COPY_LOCK, COPYING, CONTAINER] {
        let e = p.open_file(&dir, &FileName::new(n).unwrap(), FileMode::ReadOnly);
        assert!(e.is_err(), "{n} created");
    }
}

/// A target device that needs larger blocks than the source's is refused
/// (every size would round up), as is a source region whose data size is
/// not whole blocks (a format-2 append region may end on 512 bytes).
#[test]
fn test_sizes_that_would_change_are_refused() {
    let p = SimPlatform::new(SimConfig::volatile(1014));
    drop(source(&p, 1));
    let dir = p.open_dir(Path::new(OTHER), false).unwrap();
    let f = p
        .open_file(&dir, &FileName::new(CONTAINER).unwrap(), FileMode::ReadOnly)
        .unwrap();
    let mut ev = p.probe(&dir, &f).unwrap();
    ev.device.optimal_write = 8192;
    p.with_world(|w| w.set_evidence(Some(ev)));
    let e = copy(&p, OTHER, DIR).unwrap_err();
    assert!(
        matches!(e, Error::NotWritten { cause: NotWrittenCause::Misaligned, ref ctx } if ctx.region.is_none()),
        "{e:?}"
    );
    assert_eq!(files(&p, DIR), [COPYING], "left for the next copy");
    // An append region of 512-byte blocks holding three.
    let p = SimPlatform::new(SimConfig::volatile(1015));
    drop(create(&p));
    let base = 2 * B + 2 * u64::from(PAGES) * TABLE;
    let mut odd = region(0, RegionKind::Append, "odd", base, 8 * B);
    odd.entry.data_size = 3 * 512;
    odd.header.log2_block = 9;
    write_regions(&p, 0, &[odd]);
    let odd_id = audit_in(&p, DIR)
        .into_iter()
        .find(|f| f.name == "odd")
        .unwrap()
        .id;
    let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
    assert_eq!(
        s.append_region("odd").unwrap().size(),
        1536,
        "the crafted size"
    );
    drop(s);
    let e = copy(&p, DIR, OTHER).unwrap_err();
    assert!(
        matches!(e, Error::NotWritten { cause: NotWrittenCause::Misaligned, ref ctx } if ctx.region.map(|r| r.get()) == Some(odd_id)),
        "{e:?}"
    );
}

/// A store created in the target directory while the copy runs is never
/// replaced: the copy is refused, `AlreadyExists`, its temporary store and
/// its source stamp (which describes no store there) removed, the other
/// store whole.
#[test]
fn test_a_store_created_meanwhile_is_kept() {
    let p = SimPlatform::new(SimConfig::volatile(1011));
    drop(source(&p, 1));
    let done = Arc::new(AtomicBool::new(false));
    p.with_world(|w| {
        let (p, done) = (p.clone(), Arc::clone(&done));
        let writes = w.write_submits();
        w.set_submit_probe(Some(Arc::new(move || {
            // Well into the copy (its target exists), once.
            if p.with_world(|w| w.write_submits()) > writes + 8
                && !done.swap(true, Ordering::SeqCst)
            {
                let s = create(&p);
                let v = s.provision_page_region("victim", 8 * B).unwrap();
                v.write_durable(v.pos(0).unwrap(), &[5; B as usize])
                    .unwrap();
            }
        })));
    });
    let e = copy(&p, OTHER, DIR).unwrap_err();
    p.with_world(|w| w.set_submit_probe(None));
    assert!(done.load(Ordering::SeqCst));
    assert!(matches!(e, Error::AlreadyExists { .. }), "{e:?}");
    p.with_world(|w| w.crash(&CrashMode::Random));
    assert_eq!(
        files(&p, DIR),
        [CONTAINER],
        "the copy's temporary store removed"
    );
    let stamp = p.with_world(|w| {
        w.media_of(&PathBuf::from(DIR), store_io_format::stamp::FILE_NAME)
            .is_some()
    });
    assert!(!stamp, "the copy's stamp removed");
    let mark = p.with_world(|w| {
        w.media_of(&PathBuf::from(DIR), store_io_engine::COPY_UNPROVED)
            .is_some()
    });
    assert!(!mark, "the mark removed: it doubts no store there");
    let s = open(&p);
    assert_eq!(s.regions().len(), 1);
    let v = s.page_region("victim").unwrap();
    let mut b = vec![0u8; B as usize];
    v.read(v.pos(0).unwrap(), &mut b).unwrap();
    assert!(b == [5; B as usize], "the other store whole");
}

/// After a failed copy, what power leaves: the target name holds nothing or
/// the whole copy, the source is unchanged, and a copy run again replaces
/// any leftover under the temporary name. Returns whether the copy was
/// there.
fn after_a_failure(p: &SimPlatform, what: &str) -> bool {
    p.with_world(|w| w.crash(&CrashMode::Random));
    let src = Store::open_readonly(p.clone(), Path::new(OTHER), src_opts(1)).unwrap();
    assert_eq!(src.regions().len(), 5, "{what}: the source");
    let whole = files(p, DIR).contains(&CONTAINER);
    if !whole {
        copy(p, OTHER, DIR).unwrap();
        assert_eq!(files(p, DIR), [CONTAINER], "{what}");
    }
    drop(same(p, &src));
    audit(p);
    whole
}

/// Power fails at each write submission of a copy, and at its directory
/// flush after the rename (its third: the temporary store's creation's,
/// then its source stamp's, then the rename's).
#[test]
fn test_a_power_failure_at_any_point_of_a_copy() {
    let mut k = 1u64;
    let mut left = 0;
    loop {
        let p = SimPlatform::new(SimConfig::volatile(1007 + k));
        drop(source(&p, 1));
        p.with_world(|w| w.faults_mut().fail_submit = Some((w.write_submits() + k, 5)));
        let r = copy(&p, OTHER, DIR);
        p.with_world(|w| w.faults_mut().fail_submit = None);
        left += usize::from(files(&p, DIR).contains(&COPYING));
        after_a_failure(&p, &format!("submission {k}"));
        if r.is_ok() {
            break;
        }
        k += 1;
        assert!(k < 400, "a copy never finished");
    }
    assert!(k > 20 && left > 0, "{k} submissions, {left} leftovers");
    // The directory flush after the rename fails: the rename may be lost.
    let p = SimPlatform::new(SimConfig::volatile(1006));
    drop(source(&p, 1));
    p.with_world(|w| w.faults_mut().fail_dir_sync = Some(w.dir_syncs() + 4));
    let e = copy(&p, OTHER, DIR);
    p.with_world(|w| w.faults_mut().fail_dir_sync = None);
    assert!(matches!(e, Err(Error::DurabilityUnknown { .. })), "{e:?}");
    assert!(
        !after_a_failure(&p, "the directory flush"),
        "the rename lost"
    );
}

/// A copy stops after its rename, before its directory flush (the flush
/// fails), and a writer opens the copy and commits: its open flushes the
/// directory before its first write, so a power cut then keeps the store
/// under its name and the commit with it (a power cut before the open could
/// take the rename back, with nothing acknowledged in it).
#[test]
fn test_a_writer_after_an_unflushed_rename_keeps_what_it_commits() {
    let p = SimPlatform::new(SimConfig::volatile(1031));
    drop(source(&p, 1));
    p.with_world(|w| w.faults_mut().fail_dir_sync = Some(w.dir_syncs() + 4));
    let e = copy(&p, OTHER, DIR);
    p.with_world(|w| w.faults_mut().fail_dir_sync = None);
    assert!(matches!(e, Err(Error::DurabilityUnknown { .. })), "{e:?}");
    let s = open(&p);
    let slot = s.slot("manifest").unwrap();
    slot.commit(b"after the rename").unwrap();
    p.with_world(|w| w.cut_power());
    drop((slot, s));
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(files(&p, DIR), [CONTAINER], "the name kept");
    let s = open(&p);
    assert_eq!(
        s.slot("manifest").unwrap().read().unwrap().as_deref(),
        Some(&b"after the rename"[..]),
        "the commit kept"
    );
}

/// The writer's own directory flush fails too: the open is refused before
/// anything is written, and a power cut then takes the rename back with
/// nothing acknowledged in it; the next copy runs. A directory that cannot
/// flush at all refuses the writable open as unsupported.
#[test]
fn test_an_open_whose_directory_flush_fails_writes_nothing() {
    let p = SimPlatform::new(SimConfig::volatile(1032));
    drop(source(&p, 1));
    p.with_world(|w| w.faults_mut().fail_dir_sync = Some(w.dir_syncs() + 4));
    let e = copy(&p, OTHER, DIR);
    assert!(matches!(e, Err(Error::DurabilityUnknown { .. })), "{e:?}");
    p.with_world(|w| w.faults_mut().fail_dir_sync = Some(w.dir_syncs() + 1));
    let writes = p.with_world(|w| w.writes());
    let e = Store::open(p.clone(), Path::new(DIR), opts()).map(|_| ());
    p.with_world(|w| w.faults_mut().fail_dir_sync = None);
    assert!(
        matches!(
            e,
            Err(Error::DurabilityUnknown {
                op: Op::SyncDir,
                ..
            })
        ),
        "{e:?}"
    );
    assert_eq!(p.with_world(|w| w.writes()), writes, "nothing written");
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(files(&p, DIR), [COPYING], "the rename taken back");
    copy(&p, OTHER, DIR).unwrap();
    assert_eq!(files(&p, DIR), [CONTAINER]);
    p.with_world(|w| w.faults_mut().dir_sync_unsupported = true);
    let e = Store::open(p.clone(), Path::new(DIR), opts()).map(|_| ());
    p.with_world(|w| w.faults_mut().dir_sync_unsupported = false);
    assert!(
        matches!(
            e,
            Err(Error::Unsupported {
                what: store_io_core::error::Capability::DirectoryFlush,
                ..
            })
        ),
        "{e:?}"
    );
}

/// The copy's clean close fails (its flush), and so does its source
/// stamp's: each fails the copy (a swap takes only a copy closed cleanly,
/// stamped with what that close wrote), nothing is put in place, and the
/// next copy removes the leftovers and runs.
#[test]
fn test_a_failed_clean_close_or_stamp_fails_the_copy() {
    let flushes = |p: &SimPlatform| p.with_world(|w| w.flushes());
    let p = SimPlatform::new(SimConfig::volatile(1008));
    drop(source(&p, 1));
    let before = flushes(&p);
    copy(&p, OTHER, DIR).unwrap();
    // The last two: the clean close's volume record, then the stamp.
    let last = flushes(&p) - before;
    for (k, what, op) in [
        (last - 1, "the clean close", Op::FlushData),
        (last, "the stamp", Op::FlushAll),
    ] {
        let p = SimPlatform::new(SimConfig::volatile(1008));
        drop(source(&p, 1));
        p.with_world(|w| w.faults_mut().fail_flush = Some(w.flushes() + k));
        let e = copy(&p, OTHER, DIR).unwrap_err();
        p.with_world(|w| w.faults_mut().fail_flush = None);
        let failed = match e {
            Error::DurabilityUnknown { op, .. } | Error::Io { op, .. } => op,
            ref e => panic!("{what}: {e:?}"),
        };
        assert_eq!(failed, op, "{what}: {e:?}");
        assert_eq!(files(&p, DIR), [COPYING], "{what}: nothing in place");
        assert!(!after_a_failure(&p, what), "{what}: nothing in place");
    }
}

/// A copied region the device cannot read in part fails the copy with the
/// exact unreadable range (the source region's offsets), and nothing is
/// put in place (D-137: the source is read on the fill's reader thread).
#[test]
fn test_a_media_error_in_a_copied_region_names_its_range() {
    let p = SimPlatform::new(SimConfig::volatile(1016));
    drop(source(&p, 2));
    let log = audit_in(&p, OTHER)
        .into_iter()
        .find(|f| f.name == "log")
        .unwrap();
    let file = p.with_world(|w| w.file_id(&PathBuf::from(OTHER), CONTAINER).unwrap());
    let bad = log.data_offset + 3 * B;
    p.with_world(|w| w.faults_mut().bad_ranges = vec![(file, bad, bad + B)]);
    let e = copy(&p, OTHER, DIR).unwrap_err();
    p.with_world(|w| w.faults_mut().bad_ranges.clear());
    match e {
        Error::Corruption {
            kind: CorruptionKind::MediaError,
            ctx,
        } => {
            let r = ctx.range.unwrap();
            assert_eq!((r.start, r.end), (3 * B, 4 * B), "the exact range");
            assert_eq!(
                ctx.region.map(|r| r.get()),
                Some(log.id),
                "the source's region"
            );
        }
        e => panic!("{e:?}"),
    }
    assert!(
        !files(&p, DIR).contains(&CONTAINER),
        "a failed copy put a store in place"
    );
}

/// A source in `OTHER` holding one append region of 4 MiB, written in
/// full: more than one fill write.
fn big_source(seed: u64) -> SimPlatform {
    let p = SimPlatform::new(SimConfig::volatile(seed));
    let s = Store::create(p.clone(), Path::new(OTHER), src_opts(2)).unwrap();
    let a = s.provision_append_region("big", 4 << 20).unwrap();
    let mut last = None;
    for i in 0..4u8 {
        last = Some(a.append(&vec![0x50 + i; 1 << 20]).unwrap());
    }
    a.sync_through(&last.unwrap()).unwrap();
    drop(a);
    drop(s);
    p
}

/// The copy of [`big_source`] in `DIR` is whole: the region's every byte.
fn big_copied(p: &SimPlatform, what: &str) {
    let src = Store::open_readonly(p.clone(), Path::new(OTHER), opts()).unwrap();
    let (a, b) = (
        src.append_region("big").unwrap(),
        open(p).append_region("big").unwrap(),
    );
    assert_eq!(a.size(), b.size(), "{what}");
    let (mut x, mut y) = (vec![0u8; a.size() as usize], vec![1u8; b.size() as usize]);
    a.read(0, &mut x).unwrap();
    b.read(0, &mut y).unwrap();
    assert!(x == y, "{what}: the data");
}

fn writes(p: &SimPlatform) -> u64 {
    p.with_world(|w| w.writes())
}

/// A write failing anywhere in a copy whose region takes several fill
/// writes (D-137: its data is its fill) fails the copy with nothing put in
/// place, or (a failure past the copy's one barrier) leaves the whole copy.
/// A failed write poisons the target (`DurabilityUnknown`) in most of them:
/// the fill's, the header's and the table's.
#[test]
fn test_a_write_failing_in_a_copy_places_nothing_half_made() {
    let setup = || big_source(1017);
    let p = setup();
    let before = writes(&p);
    copy(&p, OTHER, DIR).unwrap();
    let n = writes(&p) - before;
    assert!(n > 4, "the fill takes several writes ({n} in all)");
    let mut poisoned = 0;
    for k in 1..=n {
        let p = setup();
        p.with_world(|w| w.faults_mut().fail_write = Some(w.writes() + k));
        let r = copy(&p, OTHER, DIR);
        p.with_world(|w| w.faults_mut().fail_write = None);
        match r {
            Err(e) => {
                if matches!(e, Error::DurabilityUnknown { op: Op::Write, .. }) {
                    poisoned += 1;
                }
                assert!(
                    !files(&p, DIR).contains(&CONTAINER),
                    "write {k}: {e:?}, yet a store was put in place"
                );
            }
            Ok(_) => big_copied(&p, &format!("write {k}")),
        }
    }
    assert!(
        poisoned >= 4,
        "the copied data's writes failed in {poisoned} runs"
    );
}

/// On Windows a copied capped region's slack is still written with its
/// pattern at provisioning (D-137: the data area is the source's bytes, the
/// slack the fill, as a provisioning writes it): the copy's slack holds the
/// source's keyed pattern (the same key and offsets), never unwritten
/// space.
#[test]
fn test_a_copied_capped_region_keeps_its_slack_written_on_windows() {
    let probe = SimPlatform::new(SimConfig::volatile(1018));
    let mut evidence = Store::create(probe, Path::new(DIR), opts())
        .unwrap()
        .report()
        .evidence
        .clone();
    evidence.platform = store_io_core::evidence::PlatformKind::Windows;
    let mut o = src_opts(2);
    o.trust.override_refusal = true;
    let p = SimPlatform::new(SimConfig {
        evidence: Some(evidence),
        valid_data_model: true,
        ..SimConfig::volatile(1019)
    });
    let s = Store::create(p.clone(), Path::new(OTHER), o.clone()).unwrap();
    let r = s
        .provision_page_region_with(
            "capped",
            RegionOptions::default()
                .with_size(16 * B)
                .with_max_size(256 * B),
        )
        .unwrap();
    r.write_durable(r.pos(0).unwrap(), &[9; B as usize])
        .unwrap();
    drop(r);
    drop(s);
    let copts = CopyOptions::default().with_store(o);
    copy_store(p.clone(), Path::new(OTHER), Path::new(DIR), copts).unwrap();
    let slack = |dir: &str| {
        let f = audit_in(&p, dir)
            .into_iter()
            .find(|f| f.name == "capped")
            .unwrap();
        assert_eq!(f.capacity, 256 * B, "{dir}");
        let (from, to) = (f.data_offset + 16 * B, f.data_offset + 256 * B);
        p.with_world(|w| {
            w.media_of(&PathBuf::from(dir), CONTAINER).unwrap()[from as usize..to as usize].to_vec()
        })
    };
    let (want, got) = (slack(OTHER), slack(DIR));
    assert!(want.iter().any(|&b| b != 0), "the source's slack is keyed");
    assert!(got == want, "the copy's slack is the pattern, written");
}

/// The power cut after any write of a copy whose region takes several fill
/// writes (D-137): the source is never written, no store is put in place
/// (no write follows the rename: a cut after it is `format2_crash`'s), and
/// a later copy puts the whole copy in place. Cut by the count of writes,
/// not of steps: the source's reads run on the reader thread, in no fixed
/// order with the copying thread's steps, while every write is the copying
/// thread's, one at a time.
#[test]
fn test_a_power_cut_after_any_write_of_a_copy() {
    let p = big_source(1020);
    let before = writes(&p);
    copy(&p, OTHER, DIR).unwrap();
    let n = writes(&p) - before;
    for k in 0..=n {
        let p = big_source(1020);
        let source = p.with_world(|w| {
            w.media_of(&PathBuf::from(OTHER), CONTAINER)
                .unwrap()
                .to_vec()
        });
        let cut = writes(&p) + k;
        let q = p.clone();
        p.with_world(|w| {
            w.set_step_probe(Some(Arc::new(move || q.with_world(|w| w.writes()) >= cut)))
        });
        let r = copy(&p, OTHER, DIR);
        p.with_world(|w| {
            assert!(
                w.powered_off(),
                "cut after write {k}: the power was never cut"
            );
            w.set_step_probe(None);
            w.crash(&CrashMode::Random);
        });
        let after = p.with_world(|w| {
            w.media_of(&PathBuf::from(OTHER), CONTAINER)
                .unwrap()
                .to_vec()
        });
        assert!(after == source, "cut after write {k}: the source written");
        assert!(r.is_err(), "cut after write {k}: the copy reported done");
        assert!(
            !files(&p, DIR).contains(&CONTAINER),
            "cut after write {k}: a store was put in place"
        );
        copy(&p, OTHER, DIR)
            .unwrap_or_else(|e| panic!("cut after write {k}: the next copy: {e:?}"));
        big_copied(&p, &format!("cut after write {k}, copied again"));
    }
}

/// A copy whose scan reads 4 MiB at a time and whose region holds more
/// pieces than the reader queues (D-137): every scan buffer cut into
/// pieces, every byte copied; and a write failing at each point, also while
/// the reader waits on its full queue, ends the copy (the reader stopped,
/// never a hang) with nothing half-made in place.
#[test]
fn test_a_large_region_copied_through_a_full_queue() {
    let setup = || {
        let p = SimPlatform::new(SimConfig::volatile(1021));
        let s = Store::create(p.clone(), Path::new(OTHER), src_opts(2)).unwrap();
        let a = s.provision_append_region("big", 16 << 20).unwrap();
        let mut last = None;
        for i in 0..16u8 {
            last = Some(a.append(&vec![0x30 + i; 1 << 20]).unwrap());
        }
        a.sync_through(&last.unwrap()).unwrap();
        drop(a);
        drop(s);
        p
    };
    let wide = || CopyOptions::default().with_store(opts().with_max_io(4 << 20));
    let p = setup();
    let before = writes(&p);
    copy_store(p.clone(), Path::new(OTHER), Path::new(DIR), wide()).unwrap();
    let n = writes(&p) - before;
    big_copied(&p, "a 16 MiB region");
    for k in 1..=n {
        let p = setup();
        p.with_world(|w| w.faults_mut().fail_write = Some(w.writes() + k));
        let r = copy_store(p.clone(), Path::new(OTHER), Path::new(DIR), wide());
        p.with_world(|w| w.faults_mut().fail_write = None);
        match r {
            Err(e) => assert!(
                !files(&p, DIR).contains(&CONTAINER),
                "write {k}: {e:?}, yet a store was put in place"
            ),
            Ok(_) => big_copied(&p, &format!("write {k}")),
        }
    }
}
