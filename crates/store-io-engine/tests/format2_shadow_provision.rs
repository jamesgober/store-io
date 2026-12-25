//! Provisioning a shadow region (`docs/FORMAT.md` sections 19 and 22;
//! V10c1): the data area filled whole, both header slots holding the first
//! root (slot A the twin at generation 1, slot B its partner at generation
//! 2), then the table entry; the region live with the state an open of it
//! builds; the options refused at each bound; names taken; refusals; and
//! every crash of a provisioning leaving no region or a whole one.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use,
    clippy::print_stderr
)]

mod format2_util;

use std::path::Path;

use format2_util::audit::{audit, audit_closed, audit_space};
use format2_util::craft::{shadow, write_shadow_entries};
use format2_util::enumerate::{Outcomes, enumerate_settled};
use format2_util::*;
use store_io_core::error::{Error, NotWrittenCause};
use store_io_engine::test_hook::shadow_probe;
use store_io_engine::{ShadowOptions, Store, StoreOptions};
use store_io_format::fill::fill_keyed_v1;
use store_io_format::shadow::{decode_root, decode_shadow_header};
use store_io_format::slot::{Expect, FORMAT_1, FORMAT_2, SlotIndex, SlotStatus, validate};
use store_io_sim::{SimConfig, SimPlatform};

const B: u64 = 4096;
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

/// One header slot as it lies on the media: generation, twin flag, root
/// version, the header's fill and key, and the root's bytes with the twin
/// bit cleared.
fn slot_on_media(
    p: &SimPlatform,
    id: u64,
    at: u64,
    index: SlotIndex,
) -> (u64, bool, u64, u8, [u8; 16], Vec<u8>) {
    let m = media(p);
    let volume: [u8; 16] = m[32..48].try_into().unwrap();
    let slot = &m[at as usize..(at + B) as usize];
    let e = Expect {
        volume_uuid: volume,
        object_id: (1 << 62) | id,
        slot_offset: at,
        slot_index: index,
        log2_slot_size: 12,
        format_major: FORMAT_2,
        numbered: false,
    };
    let SlotStatus::Valid(info) = validate(slot, &e) else {
        panic!("slot {index:?} not valid");
    };
    let h = decode_shadow_header(info.payload(slot), 12).unwrap();
    let root = decode_root(h.root, 12, h.extent.1).unwrap();
    let mut bytes = h.root.to_vec();
    bytes[25] &= !0x02;
    (
        info.generation,
        root.twin(),
        root.version(),
        h.fill,
        h.fill_key,
        bytes,
    )
}

/// A provisioned region reads every page as zeros, holds its first root in
/// both slots (A the twin at generation 1, B its partner at 2), has its
/// data area written with the store's pattern, and is counted in the
/// store's space.
#[test]
fn test_provision_then_read() {
    for keyed in [false, true] {
        let p = SimPlatform::new(SimConfig::volatile(1301));
        let s = Store::create(
            p.clone(),
            Path::new(DIR),
            StoreOptions {
                keyed_fill: keyed,
                ..opts()
            },
        )
        .unwrap();
        let r = s.provision_shadow_region("sh", 4).unwrap();
        assert_eq!((r.name(), r.pages(), r.page_size()), ("sh", 4, B as usize));
        // Four pages: one map page, one directory page, N = 3 (4 + 2).
        assert_eq!(r.physical(), 18);
        assert_eq!(r.version(), 1);
        assert_eq!(r.rollback(), None);
        assert!(!r.is_read_only());
        assert_eq!(r.free_pages(), 18);
        let snap = r.snapshot().unwrap();
        assert_eq!(snap.version(), 1);
        assert_eq!(snap.log_position(), None);
        assert!(snap.root().is_empty());
        for page in 0..4 {
            let mut out = vec![0xEEu8; B as usize];
            snap.read(page, &mut out).unwrap();
            assert!(out.iter().all(|&b| b == 0), "page {page} not zeros");
        }
        drop(snap);
        assert_eq!(s.shadow_regions(), ["sh"]);
        assert!(s.regions().is_empty(), "a shadow region is listed apart");
        let found = audit(&p);
        let f = found.iter().find(|f| f.name == "sh").unwrap();
        assert!(f.shadow);
        assert_eq!(f.header_at, [BASE, BASE + B]);
        assert_eq!(f.capacity, 18 * B);
        let a = slot_on_media(&p, f.id, BASE, SlotIndex::A);
        let b = slot_on_media(&p, f.id, BASE + B, SlotIndex::B);
        assert_eq!(
            (a.0, a.1, a.2),
            (1, true, 1),
            "slot A: generation 1, the twin"
        );
        assert_eq!(
            (b.0, b.1, b.2),
            (2, false, 1),
            "slot B: generation 2, its partner"
        );
        assert_eq!(a.5, b.5, "one root in both");
        assert_eq!((a.3, a.4), (b.3, b.4));
        // The data area: the store's pattern, every byte.
        let m = media(&p);
        let area = &m[f.data_offset as usize..(f.data_offset + 18 * B) as usize];
        let mut want = vec![0u8; area.len()];
        assert_eq!(a.3, u8::from(keyed), "the fill");
        if keyed {
            assert_ne!(a.4, [0; 16]);
            fill_keyed_v1(&a.4, 0, &mut want);
        } else {
            assert_eq!(a.4, [0; 16]);
        }
        assert!(
            area == want.as_slice(),
            "keyed={keyed}: the data area is not the fill"
        );
        audit_space(&p, &s);
        drop(r);
        drop(s);
        audit_closed(&p);
    }
}

/// The region as provisioning leaves it live is the region a reopen
/// builds: the same slots (versions, generations, twin flags, header
/// CRCs, roots), the same free pages, no rollback.
#[test]
fn test_provision_then_reopen() {
    let (p, s) = created(1302);
    s.provision_shadow_region_with("sh", ShadowOptions::new(300).reserve(400))
        .unwrap();
    let live = shadow_probe(&s, "sh").unwrap();
    assert!(live.used_b && !live.rollback && !live.read_only && !live.foreign);
    assert_eq!(live.versions, [Some(1), Some(1)]);
    assert_eq!(live.free.len(), live.physical as usize);
    // 300 pages: two map pages, one directory page, N = 300 + 400 + 9
    // (above the least, 2 (300 + 3) + 3 = 609).
    assert_eq!(live.physical, 709);
    drop(s);
    let s = open(&p);
    assert!(s.report().metadata.shadow_rollbacks.is_empty());
    assert!(s.unavailable_shadow_regions().is_empty());
    assert_eq!(shadow_probe(&s, "sh").unwrap(), live, "the reopen's state");
    let r = s.shadow_region("sh").unwrap();
    assert_eq!((r.version(), r.free_pages(), r.physical()), (1, 709, 709));
    drop(r);
    // After a crash too (nothing written since: the same state).
    crash_open(&p, s);
    let s = open(&p);
    assert_eq!(shadow_probe(&s, "sh").unwrap(), live, "after a crash");
}

/// The options: the geometry each gives, and each refusal, before any I/O.
#[test]
fn test_options_at_each_bound() {
    let (p, s) = created(1303);
    let before = media(&p);
    let refused = |opts: ShadowOptions| {
        let e = s.provision_shadow_region_with("sh", opts).unwrap_err();
        cause(&e).unwrap_or_else(|| panic!("{opts:?}: {e:?}"))
    };
    use NotWrittenCause::{InvalidOptions, TooLarge};
    assert_eq!(refused(ShadowOptions::new(0)), InvalidOptions, "no pages");
    for size in [3000, 2048, 4097, 1 << 25] {
        assert_eq!(
            refused(ShadowOptions::new(4).page_size(size)),
            InvalidOptions,
            "page size {size}"
        );
    }
    // N past u32.
    assert_eq!(refused(ShadowOptions::new(u32::MAX)), TooLarge);
    assert_eq!(
        refused(ShadowOptions::new(4).reserve(u32::MAX)),
        TooLarge,
        "N past u32 by the reserve"
    );
    // N fits u32, but the data area passes section 10's bound in blocks.
    assert_eq!(
        refused(ShadowOptions::new(720_000_000).page_size(8192)),
        TooLarge
    );
    // More directory pages than a 4 KiB root holds (241).
    assert_eq!(refused(ShadowOptions::new(16_000_000)), TooLarge);
    assert!(media(&p) == before, "a refusal wrote");
    assert!(s.shadow_regions().is_empty());
    // The least reserve: N is the format's least, 2 (4 + 2) + 3.
    let r = s
        .provision_shadow_region_with("least", ShadowOptions::new(4).reserve(0))
        .unwrap();
    assert_eq!(r.physical(), 15);
    // A larger page: E = (8192 - 32) / 16 = 510 entries, N = 3 (4 + 2).
    let r = s
        .provision_shadow_region_with("big", ShadowOptions::new(4).page_size(8192))
        .unwrap();
    assert_eq!((r.page_size(), r.physical()), (8192, 18));
    let mut out = vec![1u8; 8192];
    r.snapshot().unwrap().read(3, &mut out).unwrap();
    assert!(out.iter().all(|&b| b == 0));
    audit_space(&p, &s);
}

/// A page larger than the blocking layers' largest write (`chunk`: the
/// store's `max_io`, here 128 KiB) is refused though the format allows up
/// to 16 MiB: one page is one device write (D-203 Q8).
#[test]
fn test_a_page_past_the_largest_write_is_refused() {
    let p = SimPlatform::new(SimConfig::volatile(1309));
    let s = Store::create(
        p.clone(),
        Path::new(DIR),
        StoreOptions {
            max_io: 128 << 10,
            ..opts()
        },
    )
    .unwrap();
    let e = s
        .provision_shadow_region_with("sh", ShadowOptions::new(4).page_size(256 << 10))
        .unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::InvalidOptions), "{e:?}");
    let r = s
        .provision_shadow_region_with("sh", ShadowOptions::new(4).page_size(128 << 10))
        .unwrap();
    assert_eq!(r.page_size(), 128 << 10);
    let mut out = vec![1u8; 128 << 10];
    r.snapshot().unwrap().read(0, &mut out).unwrap();
    assert!(out.iter().all(|&b| b == 0));
}

/// A name any region holds, or an unavailable one, or an invalid one, is
/// refused; and a shadow region's name is taken from every kind.
#[test]
fn test_names_taken() {
    let (p, s) = created(1304);
    s.provision_append_region("a", B).unwrap();
    s.provision_page_region("pg", B).unwrap();
    s.provision_slot("sl").unwrap();
    s.provision_shadow_region("sh", 4).unwrap();
    for name in ["a", "pg", "sl", "sh"] {
        let e = s.provision_shadow_region(name, 4).unwrap_err();
        assert!(matches!(e, Error::AlreadyExists { .. }), "{name}: {e:?}");
    }
    assert!(matches!(
        s.provision_page_region("sh", B),
        Err(Error::AlreadyExists { .. })
    ));
    assert!(matches!(
        s.provision_slot("sh"),
        Err(Error::AlreadyExists { .. })
    ));
    let e = s.provision_shadow_region("", 4).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::InvalidName));
    audit_space(&p, &s);
    drop(s);

    // An unavailable shadow region keeps its name: an entry whose header
    // pair was never written.
    let p = SimPlatform::new(SimConfig::volatile(1305));
    drop(create(&p));
    let gone = shadow(0, "gone", BASE, 4);
    write_shadow_entries(&p, 0, &[gone.entry]);
    let s = open(&p);
    assert_eq!(s.unavailable_shadow_regions().len(), 1);
    let e = s.provision_shadow_region("gone", 4).unwrap_err();
    assert!(matches!(e, Error::AlreadyExists { .. }), "{e:?}");
    assert!(matches!(
        s.provision_page_region("gone", B),
        Err(Error::AlreadyExists { .. })
    ));
    audit_space(&p, &s);
}

/// A read-only store, a poisoned one, and a format-1 store refuse.
#[test]
fn test_refusals() {
    let (p, s) = created(1306);
    s.poison();
    let before = media(&p);
    assert!(matches!(
        s.provision_shadow_region("sh", 4),
        Err(Error::Poisoned { .. })
    ));
    assert!(media(&p) == before, "a poisoned store wrote");
    std::mem::forget(s);
    p.with_world(|w| w.crash(&store_io_sim::CrashMode::LoseAll));
    let ro = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
    let e = ro.provision_shadow_region("sh", 4).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::ReadOnly));
    drop(ro);

    let p1 = SimPlatform::new(SimConfig::volatile(1307));
    let s1 = Store::create(
        p1.clone(),
        Path::new(DIR),
        StoreOptions {
            container_format: FORMAT_1,
            ..opts()
        },
    )
    .unwrap();
    assert!(matches!(
        s1.provision_shadow_region("sh", 4),
        Err(Error::Unsupported { .. })
    ));
}

/// Every crash of a provisioning (spec §19: the fill durable and verified,
/// then both slots and one flush, then the page commit), each fate of the
/// writes cached: no region, or the whole region (version 1, no rollback,
/// every page free and reading zeros); never an unavailable region or a
/// rollback.
#[test]
fn test_every_crash_of_a_provisioning() {
    every_crash_of_a_provisioning(SimConfig::volatile, "volatile");
}

/// [`test_every_crash_of_a_provisioning`] on a power-safe device: slot A
/// durable at its write's completion (`dsync`), with no flush after it.
#[test]
fn test_every_crash_of_a_provisioning_power_safe() {
    every_crash_of_a_provisioning(SimConfig::power_safe, "power-safe");
}

/// [`test_every_crash_of_a_provisioning`] on a device that tears writes
/// at its 512-byte sectors (the table page among them).
#[test]
fn test_every_crash_of_a_provisioning_torn() {
    every_crash_of_a_provisioning(
        |seed| SimConfig {
            logical_block: 512,
            ..SimConfig::volatile(seed)
        },
        "torn at sectors",
    );
}

fn every_crash_of_a_provisioning(config: fn(u64) -> SimConfig, device: &str) {
    let seen = Outcomes::default();
    let covered = enumerate_settled(
        1308,
        || {
            let p = SimPlatform::new(config(1308));
            let s = create(&p);
            (p, s)
        },
        |s| {
            s.provision_shadow_region("sh", 4);
        },
        |p, case| {
            let s = open(p);
            assert!(
                s.unavailable_shadow_regions().is_empty(),
                "{case:?}: {:?}",
                s.unavailable_shadow_regions()
            );
            assert!(
                s.report().metadata.shadow_rollbacks.is_empty(),
                "{case:?}: a rollback"
            );
            match s.shadow_region("sh") {
                Ok(r) => {
                    assert_eq!((r.version(), r.physical(), r.free_pages()), (1, 18, 18));
                    let probe = shadow_probe(&s, "sh").unwrap();
                    assert!(probe.used_b && !probe.rollback, "{case:?}");
                    assert_eq!(probe.versions, [Some(1), Some(1)], "{case:?}");
                    let mut out = vec![1u8; B as usize];
                    r.snapshot().unwrap().read(0, &mut out).unwrap();
                    assert!(out.iter().all(|&b| b == 0), "{case:?}");
                    seen.saw(case, "whole");
                }
                Err(e) => {
                    assert!(matches!(e, Error::NotFound { .. }), "{case:?}: {e:?}");
                    seen.saw(case, "none");
                }
            }
            audit_space(p, &s);
            drop(s);
            audit_closed(p);
        },
    );
    eprintln!("shadow provisioning ({device}): {covered:?}");
    assert!(covered.points > 1 && covered.cases > covered.points);
    seen.expect(&["none", "whole"], "whole");
}
