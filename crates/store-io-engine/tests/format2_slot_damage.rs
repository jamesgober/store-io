//! Damage to one copy of a slot's header pair (independent review F-2,
//! D-162): after a clean close no write was in flight, so a written copy
//! that no longer verifies is damage, and if it is not provably the served
//! version's predecessor the open reports the pair in
//! `MetadataReport::lost_header_writes` (the older value is served, as
//! after a lost write). After a crash it may be a torn, unacknowledged
//! commit: served as before, unreported.

// Test setup unwraps (a failure is the test failing).
#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

mod format2_util;

use format2_util::*;
use store_io_sim::{SimConfig, SimPlatform};

const B: usize = 4096;

/// A slot committed `v1` then `v2`, the store closed cleanly or not.
fn two_commits(seed: u64, clean: bool) -> SimPlatform {
    let p = SimPlatform::new(SimConfig::volatile(seed));
    let s = create(&p);
    let slot = s.provision_slot("manifest").unwrap();
    let _r1 = slot.commit(V1).unwrap();
    let _r2 = slot.commit(V2).unwrap();
    drop(slot);
    if clean {
        drop(s);
    } else {
        crash_open(&p, s);
    }
    p
}

const V1: &[u8] = b"manifest version one: wal at 4096, checkpoint 1";
const V2: &[u8] = b"manifest version two: wal at 8192, checkpoint 2";

/// The block (one header copy) holding `value`.
fn copy_holding(p: &SimPlatform, value: &[u8]) -> usize {
    let m = media(p);
    let at = m
        .windows(value.len())
        .position(|w| w == value)
        .expect("the value on the media");
    at / B * B
}

/// Flips a byte of a copy's header (not its stored CRC, bytes 8 to 12).
fn damage_header(p: &SimPlatform, copy: usize) {
    let m = media(p);
    let mut b = m[copy..copy + B].to_vec();
    b[100] ^= 0x5a;
    put(p, copy as u64, &b);
}

/// What the slot reads, the regions reported and whether the close was
/// clean; `older`: what the slot's handle must say.
fn reported(p: &SimPlatform, older: bool) -> (Option<Vec<u8>>, Vec<u64>, bool) {
    let s = open(p);
    let slot = s.slot("manifest").unwrap();
    let read = slot.read().unwrap();
    assert_eq!(slot.may_be_older(), older, "may_be_older");
    let m = &s.report().metadata;
    let lost = m.lost_header_writes.iter().map(|r| r.get()).collect();
    (read, lost, m.clean_close)
}

/// The newest copy's header damaged after a clean close: the older value
/// is served and the pair reported, so a caller keeping a manifest knows
/// its last commit may be lost.
#[test]
fn test_a_damaged_newest_slot_copy_after_a_clean_close_is_reported() {
    let p = two_commits(901, true);
    damage_header(&p, copy_holding(&p, V2));
    let (read, lost, clean) = reported(&p, true);
    assert!(clean);
    assert_eq!(read.as_deref(), Some(V1));
    assert_eq!(lost, vec![0], "the slot's region reported");
}

/// The older copy's header damaged after a clean close, its stored CRC
/// intact: provably the served version's predecessor, so nothing is lost
/// and nothing is reported.
#[test]
fn test_a_damaged_older_slot_copy_after_a_clean_close_loses_nothing() {
    let p = two_commits(902, true);
    damage_header(&p, copy_holding(&p, V1));
    let (read, lost, clean) = reported(&p, false);
    assert!(clean);
    assert_eq!(read.as_deref(), Some(V2));
    assert!(lost.is_empty(), "{lost:?}");
}

/// The same damage after a crash: a torn, unacknowledged commit explains
/// it, so the older value is served and the open's report names nothing.
/// It may as well be damage to a commit that had its receipt: the slot
/// itself says that its value may be older.
#[test]
fn test_a_damaged_newest_slot_copy_after_a_crash_is_a_torn_write() {
    let p = two_commits(903, false);
    damage_header(&p, copy_holding(&p, V2));
    let (read, lost, clean) = reported(&p, true);
    assert!(!clean);
    assert_eq!(read.as_deref(), Some(V1));
    assert!(lost.is_empty(), "{lost:?}");
}

/// After a crash, the newest copy's header verifying with the newer
/// generation and its payload torn: a commit possibly lost, reported as
/// before (spec §8), the older value served.
#[test]
fn test_a_torn_newest_slot_payload_after_a_crash_is_reported() {
    let p = two_commits(904, false);
    // A byte of the value itself: inside the payload its CRC covers.
    let m = media(&p);
    let at = m.windows(V2.len()).position(|w| w == V2).unwrap();
    let copy = at / B * B;
    let mut b = m[copy..copy + B].to_vec();
    b[at - copy] ^= 0x5a;
    put(&p, copy as u64, &b);
    let (read, lost, clean) = reported(&p, true);
    assert!(!clean);
    assert_eq!(read.as_deref(), Some(V1));
    assert_eq!(lost, vec![0]);
}

/// The newest copy read back as zeros: a pair that got past its first
/// version has no blank slot, so the erased copy is reported, after a crash
/// too. A pair never written again has one, and nothing is reported.
#[test]
fn test_an_erased_newest_slot_copy_is_reported() {
    for clean in [true, false] {
        let p = two_commits(u64::from(clean) + 905, clean);
        put(&p, copy_holding(&p, V2) as u64, &[0; B]);
        let (read, lost, was_clean) = reported(&p, true);
        assert_eq!(was_clean, clean);
        assert_eq!(read.as_deref(), Some(V1));
        assert_eq!(lost, vec![0], "clean: {clean}");
    }
    // The other slot of the pair: the newest version one commit later.
    let p = two_commits(908, true);
    let s = open(&p);
    let v3 = b"manifest version three: wal at 16384";
    let _r3 = s.slot("manifest").unwrap().commit(v3).unwrap();
    drop(s);
    put(&p, copy_holding(&p, v3) as u64, &[0; B]);
    let (read, lost, _) = reported(&p, true);
    assert_eq!(read.as_deref(), Some(V2));
    assert_eq!(lost, vec![0]);
    let p = SimPlatform::new(SimConfig::volatile(907));
    let s = create(&p);
    drop(s.provision_slot("manifest").unwrap());
    drop(s);
    let (read, lost, _) = reported(&p, false);
    assert_eq!(read, None);
    assert!(lost.is_empty(), "{lost:?}");
}

/// The first commit lost to damage reads as a slot never committed, and
/// says that it may be older; the next commit settles it, in this open and
/// after the next.
#[test]
fn test_a_commit_settles_whether_a_slot_may_be_older() {
    let p = SimPlatform::new(SimConfig::volatile(909));
    let s = create(&p);
    let slot = s.provision_slot("manifest").unwrap();
    assert!(!slot.may_be_older(), "just provisioned");
    let _r = slot.commit(V1).unwrap();
    assert!(!slot.may_be_older(), "just committed");
    drop(slot);
    crash_open(&p, s);
    damage_header(&p, copy_holding(&p, V1));
    let s = open(&p);
    let slot = s.slot("manifest").unwrap();
    assert_eq!(slot.read().unwrap(), None);
    assert!(slot.may_be_older());
    let _r = slot.commit(V2).unwrap();
    assert!(!slot.may_be_older(), "the commit took the copy's place");
    drop((slot, s));
    let (read, lost, _) = reported(&p, false);
    assert_eq!(read.as_deref(), Some(V2));
    assert!(lost.is_empty(), "{lost:?}");
}

/// The first commit lost, its header damaged so that it seems to store the
/// checksum 0 that a first version names as its predecessor's: a first
/// version has no predecessor.
#[test]
fn test_a_first_version_has_no_predecessor() {
    let p = SimPlatform::new(SimConfig::volatile(910));
    let s = create(&p);
    let _r = s.provision_slot("manifest").unwrap().commit(V1).unwrap();
    drop(s);
    let copy = copy_holding(&p, V1);
    let mut b = media(&p)[copy..copy + B].to_vec();
    b[8..12].fill(0);
    put(&p, copy as u64, &b);
    let (read, lost, _) = reported(&p, true);
    assert_eq!(read, None);
    assert_eq!(lost, vec![0]);
}

/// The one loss no byte shows (docs/API.md): a slot's first commit whose
/// block reads back as zeros is a slot never committed.
#[test]
fn test_a_first_commit_erased_is_a_slot_never_committed() {
    let p = SimPlatform::new(SimConfig::volatile(911));
    let s = create(&p);
    let _r = s.provision_slot("manifest").unwrap().commit(V1).unwrap();
    drop(s);
    put(&p, copy_holding(&p, V1) as u64, &[0; B]);
    let (read, lost, _) = reported(&p, false);
    assert_eq!(read, None);
    assert!(lost.is_empty(), "{lost:?}");
}

/// The older copy damaged after a crash: the served version names it as its
/// predecessor, so nothing newer can have been there.
#[test]
fn test_a_damaged_older_slot_copy_after_a_crash_loses_nothing() {
    let p = two_commits(912, false);
    damage_header(&p, copy_holding(&p, V1));
    let (read, lost, clean) = reported(&p, false);
    assert!(!clean);
    assert_eq!(read.as_deref(), Some(V2));
    assert!(lost.is_empty(), "{lost:?}");
}

/// A commit whose flush fails may be durable or not: every handle of the
/// slot still reads the object before it, and says that it may be older.
#[test]
fn test_a_commit_in_doubt_leaves_the_slot_in_doubt() {
    let p = SimPlatform::new(SimConfig::volatile(913));
    let s = create(&p);
    let (one, two) = (s.provision_slot("manifest").unwrap(), s.slot("manifest"));
    let two = two.unwrap();
    let _r = one.commit(V1).unwrap();
    assert!(!two.may_be_older());
    p.with_world(|w| {
        let next = w.flushes() + 1;
        w.faults_mut().fail_flush = Some(next);
    });
    let e = one.commit(V2).unwrap_err();
    let doubt = matches!(e, store_io_core::error::Error::DurabilityUnknown { .. });
    assert!(doubt, "{e:?}");
    for slot in [&one, &two] {
        assert_eq!(slot.read().unwrap().as_deref(), Some(V1));
        assert!(slot.may_be_older());
    }
}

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

/// A source serving a slot's older value because the newer copy is damaged
/// copies to a store with the same older value: the guide's comparison
/// says they differ, so the source, which still holds the damaged newer
/// copy, is kept. Undamaged, the same copy compares the same.
#[test]
fn test_the_guide_s_comparison_refuses_a_source_serving_an_older_slot() {
    use std::path::Path;
    use store_io_engine::{CopyOptions, Store, copy_store};
    for damaged in [false, true] {
        let p = two_commits(u64::from(damaged) + 1621, true);
        if damaged {
            damage_header(&p, copy_holding(&p, V2));
        }
        let to = Path::new("/copy");
        let o = CopyOptions::default().with_store(opts());
        let r = copy_store(p.clone(), Path::new(DIR), to, o).unwrap();
        // The copy's slot holds a new commit: only the report says it.
        let older: &[String] = if damaged { &["manifest".into()] } else { &[] };
        assert_eq!(r.maybe_older, older);
        let src = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
        let dst = Store::open(p.clone(), to, opts()).unwrap();
        let value = src.slot("manifest").unwrap().read().unwrap();
        assert_eq!(value.as_deref(), Some(if damaged { V1 } else { V2 }));
        assert_eq!(dst.slot("manifest").unwrap().read().unwrap(), value);
        assert_eq!(guide::same(&src, &dst), !damaged);
    }
}

/// The same damage after a crash looks like a commit cut short, so no open
/// reports it: the guide's comparison refuses any store that was not closed
/// cleanly. An open for writing and a clean close later the damage is told,
/// and the comparison refuses the source for good; without damage that
/// open and close are all it takes.
#[test]
fn test_the_guide_s_comparison_refuses_a_source_that_crashed() {
    use std::path::Path;
    use store_io_engine::{CopyOptions, Store, copy_store};
    for damaged in [false, true] {
        let p = two_commits(u64::from(damaged) + 1631, false);
        if damaged {
            damage_header(&p, copy_holding(&p, V2));
        }
        let to = Path::new("/copy");
        let o = CopyOptions::default().with_store(opts());
        let r = copy_store(p.clone(), Path::new(DIR), to, o).unwrap();
        // The copy's slot holds a new commit: only the report says it.
        let older: &[String] = if damaged { &["manifest".into()] } else { &[] };
        assert_eq!(r.maybe_older, older);
        let same = || {
            let src = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
            let dst = Store::open(p.clone(), to, opts()).unwrap();
            let value = src.slot("manifest").unwrap().read().unwrap();
            assert_eq!(value.as_deref(), Some(if damaged { V1 } else { V2 }));
            assert_eq!(dst.slot("manifest").unwrap().read().unwrap(), value);
            guide::same(&src, &dst)
        };
        assert!(!same(), "damaged: {damaged}");
        drop(open(&p));
        assert_eq!(same(), !damaged);
        assert_eq!(reported(&p, damaged).1.is_empty(), !damaged);
    }
}
