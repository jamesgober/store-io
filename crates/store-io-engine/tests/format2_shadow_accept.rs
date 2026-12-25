//! Shadow regions' rollbacks accepted and their releases (`docs/FORMAT.md`
//! section 22, "Accepting a rollback" and "Release"; V10c3): the stamp and
//! the versions after it, the refusals (nothing reported, read-only, a
//! verdict changed since the open), a root torn by the open that stopped
//! (written by hand: the simulator's one-block slots never tear), every
//! crash of an accept and of a release, and a release refused while the
//! region is in use.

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
use format2_util::craft::{RootSlot, Shadow, shadow, write_root, write_shadow_entries, write_tree};
use format2_util::enumerate::{Outcomes, enumerate_settled};
use format2_util::*;
use store_io_core::error::{Error, NotWrittenCause};
use store_io_engine::test_hook::shadow_probe;
use store_io_engine::{Repair, ShadowCause, ShadowLoss, ShadowRegion, Store, Unavailable};
use store_io_format::slot::SlotIndex;
use store_io_sim::{Fate, SimConfig, SimPlatform};

const B: u64 = 4096;
const PS: usize = B as usize;
/// The table's end for `opts()`: the volume pair, then three pages.
const BASE: u64 = 2 * B + 2 * PAGES as u64 * TABLE;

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

/// A crafted data page of version `v` at logical `x` (`write_tree`'s).
fn crafted(x: u32, v: u64) -> Vec<u8> {
    vec![(x as u8) ^ (v as u8) ^ 0x5A; PS]
}

/// Commits `writes` (page, tag) on `r`, root bytes `root`.
fn commit(r: &ShadowRegion<SimPlatform>, writes: &[(u32, u8)], root: &[u8]) -> u64 {
    let mut t = r.begin().unwrap();
    for &(x, tag) in writes {
        t.write(x, &page(tag, x)).unwrap();
    }
    t.commit(root).unwrap().version
}

fn slot(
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

/// Shadow region "sh" on page 0 at `BASE`: slot A the twin at generation
/// 1, slot B its partner at generation 2, version 1 naming page 0 (at
/// physical 0, its tree at 1 and 2); then slot A at generation 3 holding
/// version `newer`, naming pages 0 and 1 anew (at 3 and 4, its tree at
/// 5 and 6). The caller damages slot A.
fn two_roots(p: &SimPlatform, newer: u64) -> Shadow {
    drop(create(p));
    let sh = shadow(0, "sh", BASE, 4);
    write_shadow_entries(p, 0, &[sh.entry]);
    let t1 = write_tree(p, &sh, 1, &[(0, 0)], &[1, 2]);
    write_root(p, &sh, 0, &slot(SlotIndex::A, 1, 1, true, &t1.dirs));
    write_root(p, &sh, 0, &slot(SlotIndex::B, 2, 1, false, &t1.dirs));
    let t2 = write_tree(p, &sh, newer, &[(0, 3), (1, 4)], &[5, 6]);
    write_root(p, &sh, 0, &slot(SlotIndex::A, 3, newer, false, &t2.dirs));
    sh
}

/// Flips one byte of the 4 KiB block at `at`.
fn flip(p: &SimPlatform, at: u64, i: usize) {
    let m = media(p);
    let mut b = m[at as usize..at as usize + PS].to_vec();
    b[i] ^= 0xff;
    put(p, at, &b);
}

/// The accept of each kind of loss: the stamp is two above the root used's
/// version, or one above a decoded lost root's when that is higher; the
/// rollback is gone and commits allowed; the next commit takes the version
/// above the stamp; a reopen finds the stamped state with nothing to
/// report; the repair record names the rollback given up.
#[test]
fn test_accept_each_loss() {
    // (how slot A is damaged, the loss reported, the stamp)
    let torn = |p: &SimPlatform, sh: &Shadow| tear(p, sh.entry.header_a);
    let header = |p: &SimPlatform, sh: &Shadow| flip(p, sh.entry.header_a, 100);
    let tree = |p: &SimPlatform, sh: &Shadow| flip(p, sh.page_at(5), 64);
    type Damage = fn(&SimPlatform, &Shadow);
    let rows: [(Damage, u64, ShadowLoss, u64); 3] = [
        (torn, 2, ShadowLoss::Lost { version: 2 }, 3),
        (header, 2, ShadowLoss::PossiblyLost { version: 2 }, 3),
        (tree, 5, ShadowLoss::Lost { version: 5 }, 6),
    ];
    for (i, (damage, newer, loss, stamp)) in rows.into_iter().enumerate() {
        let p = SimPlatform::new(SimConfig::volatile(1501 + i as u64));
        let sh = two_roots(&p, newer);
        damage(&p, &sh);
        let s = open(&p);
        let r = s.shadow_region("sh").unwrap();
        let rb = r.rollback().unwrap();
        assert_eq!((rb.version, rb.loss), (1, loss), "row {i}");
        assert_eq!(rb.cause, ShadowCause::Decayed, "a clean close: row {i}");
        let snap = r.snapshot().unwrap();
        assert_eq!(r.accept_rollback().unwrap(), stamp, "row {i}");
        // A snapshot taken before keeps reading: the stamp changes no page.
        let mut out = vec![0; PS];
        snap.read(0, &mut out).unwrap();
        assert_eq!(out, crafted(0, 1));
        drop(snap);
        assert!(r.rollback().is_none());
        assert_eq!(r.version(), stamp);
        assert_eq!(read(&r, 0), crafted(0, 1), "row {i}: the root used's pages");
        assert_eq!(read(&r, 1), vec![0; PS], "row {i}: the lost root's never");
        let probe = shadow_probe(&s, "sh").unwrap();
        assert_eq!(probe.versions, [Some(stamp), Some(stamp)], "row {i}");
        assert!(
            probe.used_b,
            "row {i}: the partner, the root used's own slot"
        );
        assert!(!probe.rollback);
        assert!(
            s.repairs().iter().any(|x| matches!(
                x,
                Repair::ShadowRollbackAccepted { rollback } if *rollback == rb
            )),
            "row {i}: {:?}",
            s.repairs()
        );
        // Accepted: a second accept finds nothing to accept.
        let e = r.accept_rollback().unwrap_err();
        assert_eq!(cause(&e), Some(NotWrittenCause::InvalidOptions), "{e:?}");
        drop(r);
        drop(s);
        // Reopened: the stamp in both slots as the media hold them,
        // nothing reported; then a commit above it.
        let s = open(&p);
        assert!(s.report().metadata.shadow_rollbacks.is_empty(), "row {i}");
        let probe = shadow_probe(&s, "sh").unwrap();
        assert_eq!(
            probe.versions,
            [Some(stamp), Some(stamp)],
            "row {i}: reopened"
        );
        assert!(probe.used_b, "row {i}: reopened, the partner used");
        let r = s.shadow_region("sh").unwrap();
        assert_eq!(r.version(), stamp);
        assert_eq!(read(&r, 0), crafted(0, 1));
        assert_eq!(commit(&r, &[(1, 9)], b"after"), stamp + 1, "row {i}");
        assert_eq!(read(&r, 1), page(9, 1));
        audit_space(&p, &s);
        drop(r);
        drop(s);
        let s = open(&p);
        let r = s.shadow_region("sh").unwrap();
        assert_eq!(r.version(), stamp + 1);
        assert_eq!(read(&r, 1), page(9, 1));
        assert_eq!(read(&r, 0), crafted(0, 1));
        drop(r);
        drop(s);
        audit_closed(&p);
    }
}

/// After an accept, its partner (write 2, the root used's own slot)
/// damaged: the stamped twin is served, `NoneLost` (the twin flag says the
/// damaged slot one generation up held the same root), and an accept of
/// that stamps two above.
#[test]
fn test_an_accepts_partner_damaged_loses_nothing() {
    let p = SimPlatform::new(SimConfig::volatile(1511));
    let sh = two_roots(&p, 2);
    tear(&p, sh.entry.header_a);
    let s = open(&p);
    let r = s.shadow_region("sh").unwrap();
    // The root used is slot B's: write 1 goes to A, write 2 to B.
    assert_eq!(r.accept_rollback().unwrap(), 3);
    drop(r);
    drop(s);
    tear(&p, sh.entry.header_b);
    let s = open(&p);
    let r = s.shadow_region("sh").unwrap();
    let rb = r.rollback().unwrap();
    assert_eq!((rb.version, rb.loss), (3, ShadowLoss::NoneLost));
    assert_eq!(read(&r, 0), crafted(0, 1));
    assert_eq!(r.accept_rollback().unwrap(), 5);
    assert_eq!(commit(&r, &[(1, 4)], b"six"), 6);
    audit_space(&p, &s);
}

/// An accept whose write 2 the device refuses before it is issued: write 1
/// is the accept (the stamped twin served, nothing to report), so the call
/// succeeds, the repair recorded, commits allowed; nothing poisoned.
#[test]
fn test_an_accepts_second_write_refused() {
    let setup = || {
        let p = SimPlatform::new(SimConfig::volatile(1512));
        let sh = two_roots(&p, 2);
        tear(&p, sh.entry.header_a);
        let s = open(&p);
        let r = s.shadow_region("sh").unwrap();
        (p, s, r)
    };
    let last = {
        let (p, _s, r) = setup();
        let before = p.with_world(|w| w.write_submits());
        assert_eq!(r.accept_rollback().unwrap(), 3);
        p.with_world(|w| w.write_submits()) - before
    };
    let (p, s, r) = setup();
    p.with_world(|w| w.faults_mut().fail_submit = Some((w.write_submits() + last, 5)));
    assert_eq!(r.accept_rollback().unwrap(), 3);
    p.with_world(|w| w.faults_mut().fail_submit = None);
    assert!(s.poisoned().is_none());
    assert!(
        s.repairs()
            .iter()
            .any(|x| matches!(x, Repair::ShadowRollbackAccepted { .. })),
        "{:?}",
        s.repairs()
    );
    assert!(r.rollback().is_none(), "write 1 is the accept");
    assert_eq!(r.version(), 3);
    let probe = shadow_probe(&s, "sh").unwrap();
    assert_eq!(probe.versions, [Some(3), Some(1)]);
    assert!(!probe.used_b, "the twin, slot A");
    assert_eq!(commit(&r, &[(1, 4)], b"four"), 4);
    drop(r);
    drop(s);
    let s = open(&p);
    assert!(s.report().metadata.shadow_rollbacks.is_empty());
    let r = s.shadow_region("sh").unwrap();
    assert_eq!((r.version(), read(&r, 1)), (4, page(4, 1)));
    assert_eq!(read(&r, 0), crafted(0, 1));
    audit_space(&p, &s);
}

/// A root the stopped open tore (the store not closed cleanly, the torn
/// slot written by its owner): `Lost`, cause `UncleanStop`. Accepted, it is
/// stamped two above the root used's, and the next commit takes the one
/// above. (Torn by hand after a crash: the simulator's one-block slots
/// land whole or not at all.)
#[test]
fn test_a_root_torn_by_the_stopped_open() {
    let p = SimPlatform::new(SimConfig::volatile(1510));
    let s = create(&p);
    let r = s.provision_shadow_region("sh", 4).unwrap();
    assert_eq!(commit(&r, &[(0, 2)], b"two"), 2);
    assert_eq!(commit(&r, &[(0, 3), (1, 3)], b"three"), 3);
    drop(r);
    crash_open(&p, s);
    // Provisioning wrote A (1, the twin) and B (2); version 2 went to A at
    // generation 3, version 3 to B at generation 4.
    let header_b = BASE + B;
    assert_eq!(
        &media(&p)[header_b as usize..header_b as usize + 8],
        b"SIOSLOT\0"
    );
    tear(&p, header_b);
    let s = open(&p);
    let r = s.shadow_region("sh").unwrap();
    let rb = r.rollback().unwrap();
    assert_eq!(rb.version, 2);
    assert_eq!(rb.loss, ShadowLoss::Lost { version: 3 });
    assert_eq!(rb.cause, ShadowCause::UncleanStop);
    assert_eq!(read(&r, 0), page(2, 0));
    assert_eq!(r.accept_rollback().unwrap(), 4);
    assert_eq!(commit(&r, &[(1, 5)], b"five"), 5);
    assert_eq!(read(&r, 0), page(2, 0));
    assert_eq!(read(&r, 1), page(5, 1));
    drop(r);
    drop(s);
    let s = open(&p);
    assert!(s.report().metadata.shadow_rollbacks.is_empty());
    let r = s.shadow_region("sh").unwrap();
    assert_eq!(r.version(), 5);
    assert_eq!(r.snapshot().unwrap().root(), b"five");
    audit_space(&p, &s);
}

/// An accept is refused with nothing reported, on a read-only store, on a
/// region whose slot shows an unknown `ro_compat_flags` bit, and when the
/// region no longer judges as the open reported (the media changed under
/// it): nothing written, the rollback still reported.
#[test]
fn test_accept_refusals() {
    // Nothing reported.
    let p = SimPlatform::new(SimConfig::volatile(1520));
    let s = create(&p);
    let r = s.provision_shadow_region("sh", 4).unwrap();
    let e = r.accept_rollback().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::InvalidOptions), "{e:?}");
    drop(r);
    drop(s);

    // A read-only store.
    let p = SimPlatform::new(SimConfig::volatile(1521));
    let sh = two_roots(&p, 2);
    tear(&p, sh.entry.header_a);
    let before = media(&p);
    let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
    let r = s.shadow_region("sh").unwrap();
    assert!(r.rollback().is_some());
    let e = r.accept_rollback().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::ReadOnly), "{e:?}");
    drop(r);
    drop(s);
    assert_eq!(media(&p), before, "a read-only store writes nothing");

    // An unknown ro_compat bit in the root used's slot.
    let p = SimPlatform::new(SimConfig::volatile(1522));
    let sh = two_roots(&p, 2);
    let t1 = write_tree(&p, &sh, 1, &[(0, 0)], &[1, 2]);
    let mut ro = slot(SlotIndex::B, 2, 1, false, &t1.dirs);
    ro.ro_compat = 1;
    write_root(&p, &sh, 0, &ro);
    tear(&p, sh.entry.header_a);
    let s = open(&p);
    let r = s.shadow_region("sh").unwrap();
    assert!(r.rollback().is_some() && r.is_read_only());
    let before = media(&p);
    let e = r.accept_rollback().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::ReadOnly), "{e:?}");
    assert_eq!(media(&p), before);
    drop(r);
    drop(s);

    // An unknown ro_compat bit set in the root used's slot after the open
    // (the verdict the same, the slot as read now not writable).
    let p = SimPlatform::new(SimConfig::volatile(1524));
    let sh = two_roots(&p, 2);
    tear(&p, sh.entry.header_a);
    let s = open(&p);
    let r = s.shadow_region("sh").unwrap();
    assert!(r.rollback().is_some() && !r.is_read_only());
    let t1 = write_tree(&p, &sh, 1, &[(0, 0)], &[1, 2]);
    let mut ro = slot(SlotIndex::B, 2, 1, false, &t1.dirs);
    ro.ro_compat = 1;
    write_root(&p, &sh, 0, &ro);
    let before = media(&p);
    let e = r.accept_rollback().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::ReadOnly), "{e:?}");
    assert_eq!(media(&p), before);
    assert!(r.rollback().is_some());
    drop(r);
    drop(s);

    // The verdict changed: the torn slot written whole again (a later root
    // usable, nothing to report), or the root used's tree damaged (no root
    // at all); or the verdict the same but the root used another (its slot
    // rewritten with another valid root of the same version and
    // generation).
    for case in ["healed", "used damaged", "used rewritten"] {
        let p = SimPlatform::new(SimConfig::volatile(1523));
        let sh = two_roots(&p, 2);
        tear(&p, sh.entry.header_a);
        let s = open(&p);
        let r = s.shadow_region("sh").unwrap();
        let rb = r.rollback().unwrap();
        if case == "healed" {
            let t2 = write_tree(&p, &sh, 2, &[(0, 3), (1, 4)], &[5, 6]);
            write_root(&p, &sh, 0, &slot(SlotIndex::A, 3, 2, false, &t2.dirs));
        } else if case == "used damaged" {
            flip(&p, sh.page_at(1), 64);
        } else {
            let other = write_tree(&p, &sh, 1, &[(0, 7)], &[8, 9]);
            write_root(&p, &sh, 0, &slot(SlotIndex::B, 2, 1, false, &other.dirs));
        }
        let before = media(&p);
        let e = r.accept_rollback().unwrap_err();
        assert_eq!(
            cause(&e),
            Some(NotWrittenCause::SourceChanged),
            "{case}: {e:?}"
        );
        assert_eq!(media(&p), before, "{case}: nothing written");
        assert_eq!(r.rollback(), Some(rb), "{case}: still reported");
        assert!(r.begin().is_err(), "{case}: still no commits");
    }
}

/// Every crash of an accept (its two header writes): the reopen reports
/// the rollback still (accepted again, then committed on), or serves the
/// stamped root with nothing to report; never the lost root, never an
/// unavailable region; the data is the root used's throughout.
#[test]
fn test_every_crash_of_an_accept() {
    every_crash_of_an_accept(Device::Volatile);
}

/// [`test_every_crash_of_an_accept`] on a power-safe device.
#[test]
fn test_every_crash_of_an_accept_power_safe() {
    every_crash_of_an_accept(Device::PowerSafe);
}

/// [`test_every_crash_of_an_accept`] on a device that tears writes at its
/// 512-byte sectors, the roots long enough to span several: a torn write 1
/// brings the rollback back (`UncleanStop` now: the torn slot is this
/// open's). A torn write 2 is never seen: it rewrites the root used's own
/// slot with the same root, so only its first sector differs from what the
/// slot held, and every tear reads whole (old or new).
#[test]
fn test_every_crash_of_an_accept_torn() {
    every_crash_of_an_accept(Device::Sectors);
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

fn every_crash_of_an_accept(device: Device) {
    let seen = Outcomes::default();
    let header_b = BASE + B;
    let two = device.root(b"two");
    let setup = || {
        let p = SimPlatform::new(device.config(1530));
        let s = create(&p);
        let r = s.provision_shadow_region("sh", 4).unwrap();
        commit(&r, &[(0, 2)], &two);
        commit(&r, &[(0, 3), (1, 3)], &device.root(b"three"));
        drop(r);
        drop(s);
        // Version 3 (slot B, generation 4) damaged: version 2 (slot A,
        // generation 3) served, `Lost(3)`. The accept writes B (the twin,
        // generation 5) then A (generation 6), both stamped 4.
        tear(&p, header_b);
        let s = open(&p);
        assert!(s.shadow_region("sh").unwrap().rollback().is_some());
        (p, s)
    };
    let covered = enumerate_settled(
        1530,
        setup,
        |s| {
            let _ = s.shadow_region("sh").unwrap().accept_rollback();
        },
        |p, case| {
            let s = open(p);
            assert!(s.unavailable_shadow_regions().is_empty(), "{case:?}");
            let r = s.shadow_region("sh").unwrap();
            assert_eq!(read(&r, 0), page(2, 0), "{case:?}");
            assert_eq!(read(&r, 1), vec![0; PS], "{case:?}: never the lost root");
            assert_eq!(r.snapshot().unwrap().root(), &two[..], "{case:?}");
            // Accepted again where still reported: two above the root
            // used's version (`Lost(3)` names no more than that). The
            // cause is `Decayed`, or `UncleanStop` for a torn write 1.
            let stamp = match (r.rollback(), r.version()) {
                (Some(rb), 2) => {
                    assert_eq!(rb.loss, ShadowLoss::Lost { version: 3 }, "{case:?}");
                    // Write 1 is the only write cached before it is
                    // durable: torn, its slot shows this open's header over
                    // a payload that fails (`UncleanStop`); else the slot
                    // is the one torn by hand, an earlier open's.
                    let torn = case
                        .fates
                        .iter()
                        .any(|f| matches!(f, Fate::Torn(k) if *k > 0));
                    let want = if torn {
                        ShadowCause::UncleanStop
                    } else {
                        ShadowCause::Decayed
                    };
                    assert_eq!(rb.cause, want, "{case:?}");
                    seen.saw(case, "reported");
                    assert_eq!(r.accept_rollback().unwrap(), 4, "{case:?}");
                    4
                }
                (None, 4) => {
                    seen.saw(case, "accepted");
                    4
                }
                other => panic!("{case:?}: {other:?}"),
            };
            assert_eq!(r.version(), stamp, "{case:?}");
            assert_eq!(commit(&r, &[(1, 7)], b"on"), stamp + 1, "{case:?}");
            assert_eq!(read(&r, 1), page(7, 1), "{case:?}");
            audit_space(p, &s);
            drop(r);
            drop(s);
            audit_closed(p);
        },
    );
    eprintln!("shadow accept ({device:?}): {covered:?}");
    assert!(covered.points > 1 && covered.cases > covered.points);
    seen.expect(&["accepted", "reported"], "accepted");
}

/// A store poisoned by another call while an accept waits on a header's
/// flush (each write done, its flush done but never counted): the accept
/// reports `DurabilityUnknown`, never a refusal; the reopen finds it
/// accepted (write 1 is the accept: the stamped twin outranks the root
/// used's slot).
#[test]
fn test_a_store_poisoned_during_an_accepts_flushes() {
    let setup = || {
        let p = SimPlatform::new(SimConfig::volatile(1531));
        let s = create(&p);
        let r = s.provision_shadow_region("sh", 4).unwrap();
        commit(&r, &[(0, 2)], b"two");
        commit(&r, &[(0, 3), (1, 3)], b"three");
        drop(r);
        drop(s);
        tear(&p, BASE + B);
        let s = open(&p);
        let r = s.shadow_region("sh").unwrap();
        assert!(r.rollback().is_some());
        (p, s, r)
    };
    let n = {
        let (p, _s, r) = setup();
        let (stamp, n) = count_steps(&p, || r.accept_rollback());
        assert_eq!(stamp.unwrap(), 4);
        n
    };
    // The last step is write 2's flush; write 1's is two before it (write
    // 2's submit between).
    for at in [n, n - 2] {
        let (p, s, r) = setup();
        let e = poison_before_step(&p, &s, at, || r.accept_rollback()).unwrap_err();
        assert!(
            matches!(e, Error::DurabilityUnknown { .. }),
            "step {at}: {e:?}"
        );
        drop(r);
        crash_open(&p, s);
        // Write 1 durable alone leaves the stamped twin used, its partner
        // still version 2 (usable, lower): nothing to report either way.
        let s = open(&p);
        let r = s.shadow_region("sh").unwrap();
        assert_eq!(read(&r, 0), page(2, 0));
        assert!(r.rollback().is_none(), "step {at}");
        assert_eq!(r.version(), 4);
        assert_eq!(commit(&r, &[(1, 8)], b"on"), 5, "step {at}");
        audit_space(&p, &s);
    }
}

/// A release gives the region up: lookups find nothing, its handles refuse
/// every call, its name is free again, its space given back; a reopen finds
/// no trace. With a rollback reported too (the release gives it up).
#[test]
fn test_release() {
    for pending in [false, true] {
        let p = SimPlatform::new(SimConfig::volatile(1540));
        let s = if pending {
            let sh = two_roots(&p, 2);
            tear(&p, sh.entry.header_a);
            open(&p)
        } else {
            let s = create(&p);
            let r = s.provision_shadow_region("sh", 4).unwrap();
            commit(&r, &[(0, 1)], b"one");
            s
        };
        let r = s.shadow_region("sh").unwrap();
        assert_eq!(r.rollback().is_some(), pending);
        let other = r.clone();
        r.release().unwrap();
        assert!(matches!(s.shadow_region("sh"), Err(Error::NotFound { .. })));
        let e = other.snapshot().unwrap_err();
        assert_eq!(cause(&e), Some(NotWrittenCause::NotReady), "{e:?}");
        assert_eq!(
            cause(&other.begin().unwrap_err()),
            Some(NotWrittenCause::NotReady)
        );
        assert!(s.shadow_regions().is_empty());
        audit_space(&p, &s);
        drop(other);
        // The name is free again.
        let again = s.provision_shadow_region("sh", 2).unwrap();
        assert_eq!(again.version(), 1);
        again.release().unwrap();
        drop(s);
        let s = open(&p);
        assert!(s.shadow_regions().is_empty(), "pending={pending}");
        assert!(s.unavailable_shadow_regions().is_empty());
        assert!(s.report().metadata.shadow_rollbacks.is_empty());
        audit_space(&p, &s);
        drop(s);
        audit_closed(&p);
    }
}

/// The released header decides when the table page rolls back: its
/// entry back (the page's copies before the release, written by hand),
/// the region is not served again but reported unavailable, its header
/// released.
#[test]
fn test_a_released_header_decides() {
    let p = SimPlatform::new(SimConfig::volatile(1543));
    let s = create(&p);
    let r = s.provision_shadow_region("sh", 4).unwrap();
    commit(&r, &[(0, 1)], b"one");
    let (a, b) = (page_at(&p, 0, 0) as usize, page_at(&p, 0, 1) as usize);
    let n = TABLE as usize;
    let m = media(&p);
    let page = (m[a..a + n].to_vec(), m[b..b + n].to_vec());
    r.release().unwrap();
    drop(s);
    put(&p, a as u64, &page.0);
    put(&p, b as u64, &page.1);
    let s = open(&p);
    assert!(s.shadow_region("sh").is_err());
    let gone = s.unavailable_shadow_regions();
    assert_eq!(gone.len(), 1, "{gone:?}");
    assert_eq!(
        (gone[0].name.as_str(), gone[0].reason),
        ("sh", Unavailable::HeaderReleased)
    );
}

/// A release is refused (`Overlap`) while a snapshot or a transaction of
/// the region lives, and the region serves on; once they end it goes.
#[test]
fn test_release_refused_while_in_use() {
    let p = SimPlatform::new(SimConfig::volatile(1541));
    let s = create(&p);
    let r = s.provision_shadow_region("sh", 4).unwrap();
    commit(&r, &[(0, 1)], b"one");
    let snap = r.snapshot().unwrap();
    let e = r.clone().release().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::Overlap), "{e:?}");
    assert_eq!(read(&r, 0), page(1, 0), "it serves on");
    drop(snap);
    let t = r.begin().unwrap();
    let e = r.clone().release().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::Overlap), "{e:?}");
    drop(t);
    assert_eq!(commit(&r, &[(1, 2)], b"two"), 3, "it commits on");
    r.release().unwrap();
    assert!(s.shadow_regions().is_empty());
    audit_space(&p, &s);
}

/// Every crash of a release: the reopen finds the region whole (its last
/// commit, nothing reported) or gone (no trace, no unavailable region).
#[test]
fn test_every_crash_of_a_release() {
    every_crash_of_a_release(Device::Volatile, false);
}

/// [`test_every_crash_of_a_release`] at 512-byte sectors.
#[test]
fn test_every_crash_of_a_release_torn() {
    every_crash_of_a_release(Device::Sectors, false);
}

/// [`test_every_crash_of_a_release`] with a rollback reported: whole, it
/// reports the rollback still.
#[test]
fn test_every_crash_of_a_release_with_a_rollback() {
    every_crash_of_a_release(Device::Volatile, true);
}

/// A release whose released header the device refuses before it is
/// issued: the table already records the release, so it succeeds, nothing
/// poisoned; the region is gone, and a reopen finds no trace of it (the
/// header unread, its entry gone: section 13).
#[test]
fn test_a_release_whose_header_write_is_refused() {
    let setup = || {
        let p = SimPlatform::new(SimConfig::volatile(1544));
        let s = create(&p);
        let r = s.provision_shadow_region("sh", 4).unwrap();
        commit(&r, &[(0, 1)], b"one");
        (p, s, r)
    };
    let last = {
        let (p, _s, r) = setup();
        let before = p.with_world(|w| w.write_submits());
        r.release().unwrap();
        p.with_world(|w| w.write_submits()) - before
    };
    let (p, s, r) = setup();
    let header = media(&p)[BASE as usize..(BASE + 2 * B) as usize].to_vec();
    p.with_world(|w| w.faults_mut().fail_submit = Some((w.write_submits() + last, 5)));
    r.release().unwrap();
    p.with_world(|w| w.faults_mut().fail_submit = None);
    assert!(s.poisoned().is_none());
    assert!(matches!(s.shadow_region("sh"), Err(Error::NotFound { .. })));
    assert_eq!(
        &media(&p)[BASE as usize..(BASE + 2 * B) as usize],
        &header[..],
        "the headers as they were"
    );
    drop(s);
    let s = open(&p);
    assert!(s.shadow_regions().is_empty());
    assert!(s.unavailable_shadow_regions().is_empty());
    audit_space(&p, &s);
}

fn every_crash_of_a_release(device: Device, pending: bool) {
    let seen = Outcomes::default();
    let setup = || {
        let p = SimPlatform::new(device.config(1542));
        if pending {
            let sh = two_roots(&p, 2);
            tear(&p, sh.entry.header_a);
            let s = open(&p);
            assert!(s.shadow_region("sh").unwrap().rollback().is_some());
            return (p, s);
        }
        let s = create(&p);
        let r = s.provision_shadow_region("sh", 4).unwrap();
        commit(&r, &[(0, 1)], &device.root(b"one"));
        drop(r);
        (p, s)
    };
    let covered = enumerate_settled(
        1542,
        setup,
        |s| {
            let _ = s.shadow_region("sh").unwrap().release();
        },
        |p, case| {
            let s = open(p);
            assert!(s.unavailable_shadow_regions().is_empty(), "{case:?}");
            match s.shadow_region("sh") {
                Ok(r) if pending => {
                    let rb = r.rollback().unwrap_or_else(|| panic!("{case:?}"));
                    assert_eq!(rb.loss, ShadowLoss::Lost { version: 2 }, "{case:?}");
                    assert_eq!(r.version(), 1, "{case:?}");
                    assert_eq!(read(&r, 0), crafted(0, 1), "{case:?}");
                    seen.saw(case, "whole");
                }
                Ok(r) => {
                    assert!(s.report().metadata.shadow_rollbacks.is_empty(), "{case:?}");
                    assert_eq!(r.version(), 2, "{case:?}");
                    assert_eq!(read(&r, 0), page(1, 0), "{case:?}");
                    seen.saw(case, "whole");
                }
                Err(Error::NotFound { .. }) => seen.saw(case, "gone"),
                Err(e) => panic!("{case:?}: {e:?}"),
            }
            audit_space(p, &s);
            drop(s);
            audit_closed(p);
        },
    );
    eprintln!("shadow release ({device:?}, pending {pending}): {covered:?}");
    assert!(covered.points > 1 && covered.cases > covered.points);
    seen.expect(&["gone", "whole"], "gone");
}
