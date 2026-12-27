//! `verify_copy` (0.8) on the simulator: a copy compared with its source,
//! neither changed; every problem and every limit it can list; the mark a
//! copy leaves until its name is proved durable; what the check locks out;
//! and a power cut at every step, after which the same copy still swaps in.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

mod format2_util;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use format2_util::craft::{RootSlot, region, shadow, write_regions, write_root};
use format2_util::craft::{write_shadow_entries, write_tree};
use format2_util::*;
use store_io_core::error::{Capability, CorruptionKind, Error, NotWrittenCause, Op};
use store_io_engine::{
    CONTAINER, COPY_LOCK, COPY_UNPROVED, CheckLimit, CopyAttribute, CopyCheck, CopyDoubt,
    CopyOptions, CopyProblem, CopySide, RegionOptions, ShareBlocks, Store, StoreOptions,
    SwapOptions, VerifyOptions, copy_store, swap_into, verify_copy,
};
use store_io_format::meta::{RegionKind, RegionState};
use store_io_format::slot::{FORMAT_1, SlotIndex};
use store_io_format::stamp;
use store_io_platform::{FileMode, FileName, Platform};
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

const B: u64 = 4096;
/// The source's directory. (The copy is in `DIR`, whose bytes the helpers
/// can damage.)
const FROM: &str = "/from";
/// The table's end for `opts()`: the volume pair, then three pages.
const BASE: u64 = 2 * B + 2 * PAGES as u64 * TABLE;

fn sim(seed: u64) -> SimPlatform {
    SimPlatform::new(SimConfig::volatile(seed))
}

fn store(p: &SimPlatform, dir: &str) -> Store<SimPlatform> {
    Store::create(p.clone(), Path::new(dir), opts()).unwrap()
}

/// A store in `FROM` with a region of each kind, one capped, in `format`.
fn source_of(p: &SimPlatform, format: u16) -> Store<SimPlatform> {
    let o = opts().with_container_format(format).with_keyed_fill(true);
    let s = Store::create(p.clone(), Path::new(FROM), o).unwrap();
    let log = s.provision_append_region("log", 300 * B).unwrap();
    log.append_durable(&vec![7; 290 * B as usize]).unwrap();
    let pages = s.provision_page_region("pages", 70 * B).unwrap();
    pages
        .write_durable(pages.pos(3 * B).unwrap(), &[0xAB; B as usize])
        .unwrap();
    s.provision_page_region("empty", 0).unwrap();
    s.provision_slot("manifest").unwrap().commit(b"m").unwrap();
    s.provision_slot("never").unwrap();
    if format != FORMAT_1 {
        let sized = RegionOptions::default()
            .with_size(2 * B)
            .with_max_size(8 * B);
        s.provision_page_region_with("capped", sized).unwrap();
        let tree = s.provision_shadow_region("tree", 600).unwrap();
        for i in 0..3u8 {
            let mut t = tree.begin().unwrap();
            t.write(300, &[i; B as usize]).unwrap();
            t.commit_at(b"root", 5).unwrap();
        }
    }
    s
}

fn copy_with(p: &SimPlatform, opts: CopyOptions) -> Result<(), Error> {
    copy_store(p.clone(), Path::new(FROM), Path::new(DIR), opts).map(drop)
}

fn copy(p: &SimPlatform) -> Result<(), Error> {
    copy_with(p, CopyOptions::default().with_store(opts()))
}

fn check(p: &SimPlatform) -> Result<CopyCheck, Error> {
    verify_copy(
        p.clone(),
        Path::new(FROM),
        Path::new(DIR),
        VerifyOptions::default().with_store(opts()),
    )
}

/// A copied source, both closed.
fn copied(seed: u64) -> SimPlatform {
    let p = sim(seed);
    drop(source_of(&p, 2));
    copy(&p).unwrap();
    p
}

fn problems(p: &SimPlatform) -> Vec<CopyProblem> {
    let c = check(p).unwrap();
    assert_eq!(c.is_complete(), c.problems.is_empty());
    c.problems
}

/// The problems as they print.
fn said(p: &SimPlatform) -> Vec<String> {
    problems(p).iter().map(ToString::to_string).collect()
}

fn file(p: &SimPlatform, dir: &str, name: &str) -> Option<Vec<u8>> {
    p.with_world(|w| w.media_of(&PathBuf::from(dir), name).map(<[u8]>::to_vec))
}

fn has(p: &SimPlatform, dir: &str, name: &str) -> bool {
    let d = p.open_dir(Path::new(dir), false).unwrap();
    p.open_file(&d, &FileName::new(name).unwrap(), FileMode::ReadOnly)
        .is_ok()
}

fn unlink(p: &SimPlatform, dir: &str, name: &str) {
    let d = p.open_dir(Path::new(dir), false).unwrap();
    p.unlink(&d, &FileName::new(name).unwrap()).unwrap();
    p.sync_dir(&d).unwrap();
}

/// The first block on the copy's media, from `from` on, that starts with
/// `needle` (a keyed fill before it may end in the same byte).
fn find(p: &SimPlatform, needle: &[u8], from: usize) -> usize {
    find_in(p, DIR, needle, from)
}

/// [`find`] in the store in `dir`.
fn find_in(p: &SimPlatform, dir: &str, needle: &[u8], from: usize) -> usize {
    let m = file(p, dir, CONTAINER).unwrap();
    (from..m.len())
        .step_by(B as usize)
        .find(|&at| m[at..].starts_with(needle))
        .expect("on the media")
}

/// Flips a bit of the copy's byte at `at`.
fn flip(p: &SimPlatform, at: usize) {
    flip_in(p, DIR, at);
}

/// [`flip`] in the store in `dir`.
fn flip_in(p: &SimPlatform, dir: &str, at: usize) {
    let block = at / CHUNK * CHUNK;
    let mut b = file(p, dir, CONTAINER).unwrap()[block..block + CHUNK].to_vec();
    b[at - block] ^= 1;
    put_in(p, dir, block as u64, &b);
}

/// A copy of each format's source is complete, every region and byte
/// counted, and neither store nor the stamp has a byte changed: the same
/// copy is then swapped in.
#[test]
fn test_a_whole_copy_is_complete_and_nothing_is_written() {
    for format in [1, 2] {
        let p = sim(9000 + u64::from(format));
        let s = source_of(&p, format);
        let empty = s.page_region("empty").unwrap().size();
        drop(s);
        copy(&p).unwrap();
        let bytes = || {
            [
                file(&p, FROM, CONTAINER),
                file(&p, DIR, CONTAINER),
                file(&p, DIR, stamp::FILE_NAME),
            ]
            .map(Option::unwrap)
        };
        let (before, writes) = (bytes(), p.with_world(|w| w.writes()));
        let c = check(&p).unwrap();
        assert!(bytes() == before, "a byte changed");
        assert_eq!(p.with_world(|w| w.writes()), writes, "nothing written");
        assert!(c.is_complete(), "{:?}", c.problems);
        let (regions, more, limits) = if format == 2 {
            // 600 pages, 3 map pages and a directory page, three times over
            // by default.
            (7, 2 + 3 * 604, vec![])
        } else {
            (5, 0, vec!["the source is of format 1"])
        };
        assert_eq!(
            (c.regions, c.bytes),
            (regions, (300 + 70 + more) * B + empty)
        );
        assert_eq!(c.limits.len(), limits.len());
        for (l, want) in c.limits.iter().zip(&limits) {
            assert!(l.to_string().starts_with(want), "{l}");
        }
        // Checked again, and swapped in.
        assert!(check(&p).unwrap().is_complete());
        swap_into(
            p.clone(),
            Path::new(DIR),
            Path::new(FROM),
            SwapOptions::default(),
        )
        .unwrap();
    }
}

/// One bit of the copy's data changed, at a region's first byte, inside it
/// and at its last: the region and the byte named, whatever the pieces the
/// stream reads in; two regions, both.
#[test]
fn test_the_first_byte_that_differs_is_named() {
    let p = copied(9010);
    let log = find(&p, &[7; 64], BASE as usize);
    for at in [0, 1, 4096, 131_072, 290 * 4096 - 1] {
        flip(&p, log + at);
        // A later difference changes nothing.
        flip(&p, log + 290 * 4096 - 1);
        let first = if at == 290 * 4096 - 1 { None } else { Some(at) };
        let want: Vec<String> = first
            .map(|at| format!("log: differs from byte {at}"))
            .into_iter()
            .collect();
        assert_eq!(said(&p), want, "byte {at}");
        flip(&p, log + at);
        flip(&p, log + 290 * 4096 - 1);
    }
    flip(&p, log + 9);
    flip(&p, find(&p, &[0xAB; 64], BASE as usize));
    assert_eq!(
        said(&p),
        ["log: differs from byte 9", "pages: differs from byte 12288"]
    );
}

/// A shadow region: a page no root names may differ, a page in use fails
/// its checksum, another root, log position or page content is told by a
/// store that committed otherwise.
#[test]
fn test_a_shadow_region_is_compared_by_what_it_serves() {
    let p = copied(9020);
    // The first commit's page 300, freed since: the copy carries it raw.
    let old = find(&p, &[1; 4096], BASE as usize);
    flip(&p, old + 5);
    assert!(problems(&p).is_empty(), "a free page");
    let used = find(&p, &[2; 4096], BASE as usize);
    flip(&p, used + 5);
    assert_eq!(said(&p), ["tree: page 300 differs, or fails its checksum"]);
    flip(&p, used + 5);
    assert!(problems(&p).is_empty());

    for (page, root, log, want) in [
        (
            7u32,
            &b"root"[..],
            5u64,
            "tree: page 7 differs, or fails its checksum",
        ),
        (300, b"toor", 5, "tree: another root or log position"),
        (300, b"root", 6, "tree: another root or log position"),
    ] {
        let p = copied(9021);
        let s = open(&p);
        let tree = s.shadow_region("tree").unwrap();
        let mut t = tree.begin().unwrap();
        t.write(page, &[2; B as usize]).unwrap();
        t.commit_at(root, log).unwrap();
        drop((tree, s));
        let c = check(&p).unwrap();
        let said: Vec<String> = c.problems.iter().map(ToString::to_string).collect();
        assert_eq!(said, [want]);
        // The same content under a newer version is no difference.
        assert_eq!(c.limits, [CheckLimit::OpenedSince]);
    }
    // Another root alone, no page written: the data area is the same.
    let p = copied(9023);
    let s = open(&p);
    let tree = s.shadow_region("tree").unwrap();
    tree.begin().unwrap().commit_at(b"toor", 5).unwrap();
    drop((tree, s));
    assert_eq!(said(&p), ["tree: another root or log position"]);
    // The same page committed again: another version, another place, the
    // same content.
    let p = copied(9022);
    let s = open(&p);
    let tree = s.shadow_region("tree").unwrap();
    let mut t = tree.begin().unwrap();
    t.write(300, &[2; B as usize]).unwrap();
    t.commit_at(b"root", 5).unwrap();
    drop((tree, s));
    assert!(problems(&p).is_empty());
}

/// A page the source's device spoilt before the copy: the same bytes in
/// both, and no complete copy, whichever of its pages in use it is.
#[test]
fn test_a_shadow_page_damaged_in_both_stores_is_a_problem() {
    let p = sim(9025);
    let s = source_of(&p, 2);
    let tree = s.shadow_region("tree").unwrap();
    let mut t = tree.begin().unwrap();
    for (page, b) in [(0, 0x51), (1, 0x52), (599, 0x53)] {
        t.write(page, &[b; B as usize]).unwrap();
    }
    t.commit_at(b"root", 5).unwrap();
    drop((tree, s));
    copy(&p).unwrap();
    assert!(problems(&p).is_empty());
    for (byte, page) in [(0x51u8, 0), (0x52, 1), (0x53, 599), (2, 300)] {
        // Its last byte, in both.
        let at = |dir| find_in(&p, dir, &[byte; B as usize], BASE as usize) + B as usize - 1;
        let (a, b) = (at(DIR), at(FROM));
        let both = |p: &SimPlatform| {
            flip(p, a);
            flip_in(p, FROM, b);
        };
        both(&p);
        assert_eq!(
            said(&p),
            [format!("tree: page {page} differs, or fails its checksum")]
        );
        both(&p);
        assert!(problems(&p).is_empty());
    }
}

/// A source region grown past its capacity lies in several runs, the copy's
/// in one, so the two streams' chunks end in different places: whole it is
/// complete, and a byte past the first run is named where it is.
#[test]
fn test_a_region_in_several_runs_is_compared_with_one_run() {
    let p = sim(9026);
    let s = store(&p, FROM);
    let grown = s.provision_page_region("grown", 3 * B).unwrap();
    s.provision_page_region("between", B).unwrap();
    grown.grow(9 * B).unwrap();
    s.provision_page_region("more", B).unwrap();
    grown.grow(200 * B).unwrap();
    for i in 0..200u64 {
        let page = [i as u8 | 0x80; B as usize];
        grown
            .write_durable(grown.pos(i * B).unwrap(), &page)
            .unwrap();
    }
    drop((grown, s));
    copy(&p).unwrap();
    let c = check(&p).unwrap();
    assert!(c.is_complete(), "{:?}", c.problems);
    assert!(c.bytes >= 202 * B, "{}", c.bytes);
    // The last bytes of the first and second runs and of the region too.
    let start = find(&p, &[0x80; B as usize], BASE as usize);
    for (page, byte) in [
        (2u64, B - 1),
        (3, 0),
        (8, B - 1),
        (9, 77),
        (127, 5),
        (199, B - 1),
    ] {
        let at = page * B + byte;
        flip(&p, start + at as usize);
        assert_eq!(said(&p), [format!("grown: differs from byte {at}")]);
        flip(&p, start + at as usize);
    }
}

/// A file copied by other means has its original's volume id: never a yes,
/// since one store reached by two paths looks the same.
#[test]
fn test_one_volume_id_in_both_is_a_problem() {
    let p = copied(9027);
    let from = file(&p, FROM, CONTAINER).unwrap();
    for (i, b) in from.chunks(CHUNK).enumerate() {
        put(&p, (i * CHUNK) as u64, b);
    }
    assert_eq!(problems(&p), [CopyProblem::SameVolume]);
}

/// The two given the wrong way round: refused by the copy's stamp, and
/// without one (an import) the copy's mark is told, though it lies beside
/// what is called the source.
#[test]
fn test_the_two_given_the_wrong_way_round() {
    let p = sim(9028);
    drop(source_of(&p, 2));
    p.with_world(|w| w.faults_mut().fail_dir_sync = Some(w.dir_syncs() + 4));
    copy(&p).unwrap_err();
    p.with_world(|w| w.faults_mut().fail_dir_sync = None);
    let swapped = || {
        let o = VerifyOptions::default().with_store(opts());
        verify_copy(p.clone(), Path::new(DIR), Path::new(FROM), o)
    };
    let e = swapped().unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::WrongWayRound,
                ..
            }
        ),
        "{e:?}"
    );
    unlink(&p, DIR, stamp::FILE_NAME);
    let c = swapped().unwrap();
    assert!(
        c.limits.contains(&CheckLimit::SourceUnproved),
        "{:?}",
        c.limits
    );
}

/// Pages larger than a stream's pieces: their checksums carried from piece
/// to piece, and a whole region proved by the one read of its bytes, never
/// by a second one page by page.
#[test]
fn test_large_shadow_pages_are_checked_in_one_read() {
    let p = sim(9029);
    let big = 4usize << 20;
    let o = opts().with_max_io(big);
    let s = Store::create(p.clone(), Path::new(FROM), o).unwrap();
    let o = store_io_engine::ShadowOptions::new(2).with_page_size(big as u32);
    let tree = s.provision_shadow_region_with("big", o).unwrap();
    let mut t = tree.begin().unwrap();
    let page: Vec<u8> = (0..big).map(|i| (i % 251) as u8).collect();
    t.write(1, &page).unwrap();
    t.commit(b"r").unwrap();
    let small = s.provision_shadow_region("small", 2000).unwrap();
    let mut t = small.begin().unwrap();
    for i in 0..2000u32 {
        t.write(i, &[i as u8; B as usize]).unwrap();
    }
    t.commit(b"r").unwrap();
    drop((tree, small, s));
    copy(&p).unwrap();
    let before = p.with_world(|w| w.reads());
    let c = check(&p).unwrap();
    let reads = p.with_world(|w| w.reads()) - before;
    assert!(c.is_complete(), "{:?}", c.problems);
    assert!(reads < 2000, "{reads} reads: page by page");
    // In both, in the page's last piece.
    let at = |dir| find_in(&p, dir, &page[..B as usize], BASE as usize) + big - 9;
    let (a, b) = (at(DIR), at(FROM));
    flip(&p, a);
    flip_in(&p, FROM, b);
    assert_eq!(said(&p), ["big: page 1 differs, or fails its checksum"]);
}

/// Regions that differ by what their records say, two stores made by hand:
/// each attribute, a slot's object, and a region in one store only.
#[test]
fn test_every_attribute_and_object_is_compared() {
    let p = sim(9030);
    let sized = |n: u64| RegionOptions::default().with_size(n * B);
    for (dir, copy) in [(FROM, false), (DIR, true)] {
        // The copy's fill is keyed: every region's fill differs.
        let s = Store::create(p.clone(), Path::new(dir), opts().with_keyed_fill(copy)).unwrap();
        s.provision_page_region("a-size", if copy { 4 * B } else { 5 * B })
            .unwrap();
        let cap = if copy {
            sized(2)
        } else {
            sized(2).with_max_size(2 * B)
        };
        s.provision_page_region_with("b-cap", cap).unwrap();
        if copy {
            s.provision_append_region("c-kind", B).unwrap();
        } else {
            s.provision_page_region("c-kind", B).unwrap();
        }
        let r = s.provision_append_region("d-generation", B).unwrap();
        if copy {
            r.recycle().unwrap();
        }
        let slot = s.provision_slot("e-slot").unwrap();
        slot.commit(if copy { b"new" } else { b"old" }).unwrap();
        let slot = s.provision_slot("f-slot").unwrap();
        if copy {
            // An empty object is not a slot never committed.
            slot.commit(b"").unwrap();
        }
        let mut held = s.reserve_for(u32::from(copy) + 1, 8 * B).unwrap();
        held.provision_page_region("g-tag", B).unwrap();
        s.provision_shadow_region("h-pages", if copy { 9 } else { 8 })
            .unwrap();
        s.provision_page_region(if copy { "i-more" } else { "j-less" }, B)
            .unwrap();
    }
    let c = check(&p).unwrap();
    assert_eq!(c.limits, [CheckLimit::NoStamp]);
    assert_eq!(c.regions, 8);
    let mut fills = 0;
    let said: Vec<String> = c
        .problems
        .iter()
        .filter(|p| {
            let fill = matches!(
                p,
                CopyProblem::Attributes {
                    what: CopyAttribute::Fill,
                    ..
                } | CopyProblem::Bytes { .. }
            );
            fills += usize::from(fill);
            !fill
        })
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        said,
        [
            "a-size: another size",
            "b-cap: another cap",
            "c-kind: another kind",
            "d-generation: another generation",
            "e-slot: another object",
            "f-slot: another object",
            "g-tag: another tag",
            "h-pages: another size",
            "i-more: missing in the source",
            "j-less: missing in the copy",
        ]
    );
    assert!(fills >= 6, "{:?}", c.problems);
}

/// More regions that differ than the list holds: the first 256 listed, the
/// rest counted, never a yes.
#[test]
fn test_the_problems_listed_are_bounded() {
    let p = sim(9040);
    drop(store(&p, DIR));
    let s = store(&p, FROM);
    for i in 0..300 {
        s.provision_slot(&format!("s{i:03}")).unwrap();
    }
    drop(s);
    let c = check(&p).unwrap();
    assert_eq!((c.problems.len(), c.more_problems, c.regions), (256, 44, 0));
    assert!(!c.is_complete());
}

fn not_whole(side: CopySide, why: CopyDoubt) -> String {
    format!("the {side} is not whole: {why}")
}

/// Each doubt a store's own report raises, on either side.
#[test]
fn test_a_store_that_is_not_whole_is_told() {
    // Not closed cleanly: the source, then the copy.
    let p = sim(9050);
    crash_open(&p, source_of(&p, 2));
    copy(&p).unwrap();
    assert_eq!(
        said(&p),
        [not_whole(CopySide::Source, CopyDoubt::NotClosed)]
    );
    let p = copied(9051);
    crash_open(&p, open(&p));
    let c = check(&p).unwrap();
    let said_of =
        |c: &CopyCheck| -> Vec<String> { c.problems.iter().map(ToString::to_string).collect() };
    assert_eq!(
        said_of(&c),
        [not_whole(CopySide::Copy, CopyDoubt::NotClosed)]
    );
    assert_eq!(c.limits, [CheckLimit::OpenedSince]);

    // A lost header write.
    let p = copied(9052);
    let s = open(&p);
    let slot = s.slot("manifest").unwrap();
    slot.commit(b"a second manifest").unwrap();
    slot.commit(b"m").unwrap();
    slot.commit(b"a last manifest").unwrap();
    drop((slot, s));
    let text = b"a last manifest";
    let at = media(&p).windows(text.len()).position(|w| w == text);
    let at = at.unwrap();
    flip(&p, at / CHUNK * CHUNK + 100);
    let got = said(&p);
    assert!(
        got.contains(&not_whole(CopySide::Copy, CopyDoubt::LostHeaderWrites)),
        "{got:?}"
    );

    // An entry that does not decode, in a table without another region.
    let p = sim(9053);
    drop(store(&p, FROM));
    drop(store(&p, DIR));
    let mut payload = vec![0u8; store_io_format::meta2::PAGE_HEADER_LEN + 96];
    payload[4] = 1;
    payload[8] = 1;
    let slot = page_copy_b_of(&p, 0, &payload, false);
    put(&p, page_at(&p, 0, 1), &slot);
    let got = said(&p);
    assert!(
        got.contains(&not_whole(CopySide::Copy, CopyDoubt::UnreadableEntries)),
        "{got:?}"
    );

    // A stale table page.
    let p = sim(9054);
    drop(store(&p, FROM));
    drop(store(&p, DIR));
    let slot = page_copy_b(&p, 0, true);
    put(&p, page_at(&p, 0, 1), &slot);
    let got = said(&p);
    assert!(
        got.contains(&not_whole(CopySide::Copy, CopyDoubt::Frozen)),
        "{got:?}"
    );

    // A region that cannot be used, over another's bytes.
    let p = sim(9055);
    drop(store(&p, FROM));
    drop(store(&p, DIR));
    let cap = 16 * B;
    let mut old = region(0, RegionKind::Append, "old", BASE, cap);
    old.entry.footprint_seq = 1;
    let mut gone = region(1, RegionKind::Append, "gone", BASE + 2 * B + cap, cap);
    gone.entry.span_start = BASE + 2 * B;
    gone.extents = vec![(BASE + 2 * B, cap)];
    gone.header.state = RegionState::Released;
    write_regions(&p, 0, &[old, gone]);
    let got = said(&p);
    for why in [CopyDoubt::UnavailableRegions, CopyDoubt::Superseded] {
        assert!(got.contains(&not_whole(CopySide::Copy, why)), "{got:?}");
    }
}

/// A shadow region serving an older root than its newest: told, and the
/// check goes on (the region's header facts, which refuse it to a copy, are
/// not asked for).
#[test]
fn test_a_shadow_rollback_is_told() {
    let p = sim(9060);
    drop(store(&p, FROM));
    drop(create(&p));
    let sh = shadow(0, "tree", BASE, 4);
    write_shadow_entries(&p, 0, &[sh.entry]);
    let slot = |index, generation, version, twin, dirs| RootSlot {
        index,
        generation,
        owner: 1,
        version,
        twin,
        dirs,
        ro_compat: 0,
    };
    let t1 = write_tree(&p, &sh, 1, &[(0, 0), (2, 1)], &[2, 3]);
    write_root(&p, &sh, 0, &slot(SlotIndex::A, 1, 1, true, &t1.dirs));
    write_root(&p, &sh, 0, &slot(SlotIndex::B, 2, 1, false, &t1.dirs));
    let t2 = write_tree(&p, &sh, 2, &[(0, 4), (1, 5)], &[6, 7]);
    write_root(&p, &sh, 0, &slot(SlotIndex::A, 3, 2, false, &t2.dirs));
    // The newest root's directory page no longer checks.
    flip(&p, sh.page_at(7) as usize + 40);
    let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
    assert_eq!(s.report().metadata.shadow_rollbacks.len(), 1);
    drop(s);
    let got = said(&p);
    assert!(
        got.contains(&not_whole(CopySide::Copy, CopyDoubt::ShadowRollbacks)),
        "{got:?}"
    );
}

/// A copy that left something out, by its stamp.
#[test]
fn test_a_lossy_copy_is_told() {
    let p = sim(9070);
    drop(store(&p, FROM));
    // The source damaged in `DIR`, then moved to where a source lies.
    drop(create(&p));
    let slot = page_copy_b(&p, 0, true);
    put(&p, page_at(&p, 0, 1), &slot);
    let o = CopyOptions::default()
        .with_store(opts())
        .with_accept_stale_pages(true);
    copy_store(p.clone(), Path::new(DIR), Path::new("/lossy"), o).unwrap();
    let c = verify_copy(
        p.clone(),
        Path::new(DIR),
        Path::new("/lossy"),
        VerifyOptions::default().with_store(opts()),
    )
    .unwrap();
    assert!(
        c.problems
            .iter()
            .any(|p| matches!(p, CopyProblem::Lossy { losses, .. } if losses.stale_pages == 1)),
        "{:?}",
        c.problems
    );
    assert!(!c.is_complete());
}

/// What the stamp shows, or cannot: none, one that does not decode, one of
/// another copy, and a copy opened for writing since, with its stamp and
/// without.
#[test]
fn test_the_stamp_s_limits() {
    let limits = |p: &SimPlatform| {
        let c = check(p).unwrap();
        assert!(c.is_complete(), "{:?}", c.problems);
        c.limits
    };
    let p = copied(9080);
    assert_eq!(limits(&p), []);
    drop(open(&p));
    assert_eq!(limits(&p), [CheckLimit::OpenedSince]);
    unlink(&p, DIR, stamp::FILE_NAME);
    assert_eq!(limits(&p), [CheckLimit::NoStamp, CheckLimit::OpenedSince]);

    let p = copied(9081);
    unlink(&p, DIR, stamp::FILE_NAME);
    assert_eq!(limits(&p), [CheckLimit::NoStamp]);
    // An empty stamp.
    let d = p.open_dir(Path::new(DIR), false).unwrap();
    p.create_file(&d, &FileName::new(stamp::FILE_NAME).unwrap())
        .unwrap();
    assert_eq!(limits(&p), [CheckLimit::StampDamaged]);
    unlink(&p, DIR, stamp::FILE_NAME);
    // Another copy's.
    copy_store(
        p.clone(),
        Path::new(FROM),
        Path::new("/second"),
        CopyOptions::default().with_store(opts()),
    )
    .unwrap();
    let from = p.open_dir(Path::new("/second"), false).unwrap();
    let n = FileName::new(stamp::FILE_NAME).unwrap();
    let f = p.open_file(&from, &n, FileMode::ReadWrite).unwrap();
    p.rename_across(&from, &n, &d, &n, &f).unwrap().unwrap();
    assert_eq!(limits(&p), [CheckLimit::NoStamp]);
}

/// Whether the copy shares blocks, as its extent map says or cannot.
#[test]
fn test_shared_blocks_are_a_limit() {
    let p = sim(9090);
    p.with_world(|w| w.set_shared_blocks(true));
    drop(source_of(&p, 2));
    copy(&p).unwrap();
    assert_eq!(check(&p).unwrap().limits, []);
    unlink(&p, DIR, CONTAINER);
    unlink(&p, DIR, stamp::FILE_NAME);
    let o = CopyOptions::default()
        .with_store(opts())
        .with_share(ShareBlocks::Prefer);
    copy_with(&p, o).unwrap();
    let c = check(&p).unwrap();
    assert!(c.is_complete(), "{:?}", c.problems);
    assert_eq!(c.limits, [CheckLimit::SharedBlocks]);
    p.with_world(|w| w.set_shared_map_unreadable(true));
    assert_eq!(check(&p).unwrap().limits, [CheckLimit::SharingUnknown]);
}

/// The copy's directory sync after its rename fails: the call says so, the
/// mark stays, and no check calls that copy complete, though its own sync
/// would now succeed. After a power cut that kept the name, the name was
/// read from the media.
#[test]
fn test_a_copy_whose_name_was_never_proved_is_a_problem() {
    let p = sim(9100);
    drop(source_of(&p, 2));
    p.with_world(|w| w.faults_mut().fail_dir_sync = Some(w.dir_syncs() + 4));
    let e = copy(&p).unwrap_err();
    p.with_world(|w| w.faults_mut().fail_dir_sync = None);
    assert!(matches!(e, Error::DurabilityUnknown { .. }), "{e:?}");
    assert!(has(&p, DIR, COPY_UNPROVED));
    let syncs = p.with_world(|w| w.dir_syncs());
    for _ in 0..2 {
        assert_eq!(problems(&p), [CopyProblem::Unproved]);
    }
    assert_eq!(p.with_world(|w| w.dir_syncs()), syncs, "never synced");
    // A new copy elsewhere has no mark.
    let (from, to) = (Path::new(FROM), Path::new("/second"));
    let o = CopyOptions::default().with_store(opts());
    copy_store(p.clone(), from, to, o).unwrap();
    assert!(!has(&p, "/second", COPY_UNPROVED));
    // A swap takes the copy's name away, and the mark that doubts it, and
    // writes the source's name anew, whose mark goes too.
    let d = p.open_dir(from, false).unwrap();
    p.create_file(&d, &FileName::new(COPY_UNPROVED).unwrap())
        .unwrap();
    swap_into(p.clone(), Path::new(DIR), from, SwapOptions::default()).unwrap();
    assert!(!has(&p, DIR, COPY_UNPROVED));
    assert!(!has(&p, FROM, COPY_UNPROVED));
    // The next copy takes a mark left over.
    let d = p.open_dir(Path::new(DIR), false).unwrap();
    p.create_file(&d, &FileName::new(COPY_UNPROVED).unwrap())
        .unwrap();
    copy(&p).unwrap();
    assert!(!has(&p, DIR, COPY_UNPROVED));
    assert!(check(&p).unwrap().is_complete());
}

/// The check's own sync of the copy's directory fails: an error, never a
/// yes, and neither is the next check, whose sync would succeed. One that
/// a file system cannot do is `Unsupported`, and leaves nothing.
#[test]
fn test_a_failed_sync_is_never_followed_by_a_yes() {
    let p = copied(9110);
    p.with_world(|w| w.faults_mut().dir_sync_unsupported = true);
    let e = check(&p).unwrap_err();
    p.with_world(|w| w.faults_mut().dir_sync_unsupported = false);
    assert!(
        matches!(
            e,
            Error::Unsupported {
                what: Capability::DirectoryFlush,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(check(&p).unwrap().is_complete());
    p.with_world(|w| w.faults_mut().fail_dir_sync = Some(w.dir_syncs() + 1));
    let e = check(&p).unwrap_err();
    p.with_world(|w| w.faults_mut().fail_dir_sync = None);
    assert!(
        matches!(
            e,
            Error::DurabilityUnknown {
                op: Op::SyncDir,
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(problems(&p), [CopyProblem::Unproved]);
}

/// A name a power cut could take back is durable after a yes.
#[test]
fn test_a_yes_makes_the_name_durable() {
    let p = copied(9120);
    let n = FileName::new(CONTAINER).unwrap();
    let (from, to) = (
        p.open_dir(Path::new(DIR), false).unwrap(),
        p.open_dir(Path::new("/moved"), true).unwrap(),
    );
    let f = p.open_file(&from, &n, FileMode::ReadWrite).unwrap();
    p.rename_across(&from, &n, &to, &n, &f).unwrap().unwrap();
    drop(f);
    let o = VerifyOptions::default().with_store(opts());
    let c = verify_copy(p.clone(), Path::new(FROM), Path::new("/moved"), o).unwrap();
    assert!(c.is_complete());
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert!(file(&p, "/moved", CONTAINER).is_some());
}

/// A read the device refuses, on either side, is an error: the check did
/// not finish.
#[test]
fn test_an_unreadable_byte_is_an_error() {
    let p = copied(9130);
    let at = find(&p, &[7; 64], BASE as usize) as u64 + 100 * B;
    for dir in [DIR, FROM] {
        let id = p.with_world(|w| w.file_id(&PathBuf::from(dir), CONTAINER).unwrap());
        p.with_world(|w| w.faults_mut().bad_ranges = vec![(id, at, at + B)]);
        let e = check(&p).unwrap_err();
        assert!(
            matches!(
                e,
                Error::Corruption {
                    kind: CorruptionKind::MediaError,
                    ..
                }
            ),
            "{dir}: {e:?}"
        );
    }
    p.with_world(|w| w.faults_mut().bad_ranges = Vec::new());
    assert!(check(&p).unwrap().is_complete());
}

/// Who locks a check out, and what it refuses: a writer of either store, a
/// copy into the copy's directory, one store under both names, no store.
#[test]
fn test_what_a_check_refuses() {
    let p = copied(9140);
    let writer = |dir: &str| Store::open(p.clone(), Path::new(dir), opts()).unwrap();
    for dir in [DIR, FROM] {
        let s = writer(dir);
        assert!(matches!(check(&p), Err(Error::Locked)), "{dir}");
        drop(s);
    }
    let d = p.open_dir(Path::new(DIR), false).unwrap();
    let f = p
        .open_file(&d, &FileName::new(COPY_LOCK).unwrap(), FileMode::ReadWrite)
        .unwrap();
    let held = p.lock_exclusive(&f).unwrap();
    assert!(matches!(check(&p), Err(Error::Locked)));
    drop((held, f));
    let o = || VerifyOptions::default().with_store(opts());
    let e = verify_copy(p.clone(), Path::new(FROM), Path::new(FROM), o()).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::InvalidOptions,
                ..
            }
        ),
        "{e:?}"
    );
    for (a, b) in [("/none", FROM), (DIR, "/none")] {
        let e = verify_copy(p.clone(), Path::new(b), Path::new(a), o()).unwrap_err();
        assert!(matches!(e, Error::NotFound { .. }), "{e:?}");
    }
}

/// Neither store can be written while the check runs, and another file put
/// under the source's name meanwhile (a swap leaves its readers alone) is
/// no yes for the store that was read.
#[test]
fn test_the_stores_are_held_and_the_source_s_name_kept() {
    let p = copied(9150);
    let o = CopyOptions::default().with_store(opts());
    copy_store(p.clone(), Path::new(FROM), Path::new("/second"), o).unwrap();
    let (tried, swapped) = (
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let reads = p.with_world(|w| w.reads());
    p.with_world(|w| {
        let (p, tried, swapped) = (p.clone(), Arc::clone(&tried), Arc::clone(&swapped));
        let within = AtomicBool::new(false);
        w.set_submit_probe(Some(Arc::new(move || {
            // Once, at a read well inside the check.
            if within.swap(true, Ordering::SeqCst) {
                return;
            }
            if p.with_world(|w| w.reads()) < reads + 60 {
                within.store(false, Ordering::SeqCst);
                return;
            }
            for dir in [DIR, FROM] {
                let e = Store::open(p.clone(), Path::new(dir), opts()).map(drop);
                assert!(matches!(e, Err(Error::Locked)), "{dir}: {e:?}");
                tried.fetch_add(1, Ordering::SeqCst);
            }
            let (c, s) = (Path::new("/second"), Path::new(FROM));
            swap_into(p.clone(), c, s, SwapOptions::default()).unwrap();
            swapped.store(true, Ordering::SeqCst);
        })));
    });
    let e = check(&p).unwrap_err();
    p.with_world(|w| w.set_submit_probe(None));
    assert_eq!(tried.load(Ordering::SeqCst), 2);
    assert!(swapped.load(Ordering::SeqCst));
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::SourceChanged,
                ..
            }
        ),
        "{e:?}"
    );
}

/// The power cut at every step of a check: both stores are as they were,
/// byte for byte, the next check says yes (or, cut during the last sync,
/// that the name was never proved), and the same copy is swapped in.
#[test]
fn test_a_power_cut_at_any_step_leaves_both_stores_and_the_swap() {
    let mut unproved = 0;
    let mut k = 1u64;
    loop {
        let p = copied(9200 + k);
        let bytes = || [FROM, DIR].map(|d| file(&p, d, CONTAINER).unwrap());
        let before = bytes();
        let steps = Arc::new(AtomicU64::new(0));
        let s2 = steps.clone();
        p.with_world(|w| {
            w.set_step_probe(Some(Arc::new(move || {
                s2.fetch_add(1, Ordering::SeqCst) + 1 == k
            })));
        });
        let r = check(&p);
        p.with_world(|w| {
            w.set_step_probe(None);
            w.crash(&CrashMode::LoseAll);
        });
        assert!(bytes() == before, "step {k}: a byte changed");
        if let Ok(c) = &r {
            assert!(c.is_complete(), "step {k}: {:?}", c.problems);
        }
        // Cut during the last sync: the mark, never a yes for a name whose
        // sync nobody saw succeed.
        let c = check(&p).unwrap();
        if !c.is_complete() {
            assert_eq!(c.problems, [CopyProblem::Unproved], "step {k}");
            unproved += 1;
        }
        assert_eq!(c.limits, [], "step {k}");
        let (c, s) = (Path::new(DIR), Path::new(FROM));
        swap_into(p.clone(), c, s, SwapOptions::default()).unwrap();
        if r.is_ok() && steps.load(Ordering::SeqCst) < k {
            break;
        }
        k += 1;
        assert!(k < 2000, "a check never finished");
    }
    assert!(k > 30, "{k} steps");
    assert_eq!(unproved, 2, "cut before the mark's removal, and its sync");
}

/// The power cut at every step of a copy. While the store's new name is not
/// durable the mark is, so whichever of the two a crash keeps, no name
/// passes for proved: afterwards there is no copy, one the check calls
/// complete whose name is durable, or one with the mark. Looked at twice:
/// with every name not synced lost, and with every one kept.
#[test]
fn test_a_power_cut_at_any_step_of_a_copy_leaves_no_unproved_name_unmarked() {
    let base = sim(9300);
    drop(source_of(&base, 2));
    let dir = PathBuf::from(DIR);
    let (mut none, mut marked, mut proved) = (0, 0, 0);
    let mut k = 1u64;
    loop {
        let p = base.fork();
        let steps = Arc::new(AtomicU64::new(0));
        let s2 = steps.clone();
        p.with_world(|w| {
            w.set_step_probe(Some(Arc::new(move || {
                s2.fetch_add(1, Ordering::SeqCst) + 1 == k
            })));
        });
        let r = copy(&p);
        let (seen, durable) = p.with_world(|w| {
            w.set_step_probe(None);
            (
                [CONTAINER, COPY_UNPROVED].map(|n| w.file_id(&dir, n).is_some()),
                [CONTAINER, COPY_UNPROVED].map(|n| w.media_of(&dir, n).is_some()),
            )
        });
        if seen[0] && !durable[0] {
            assert!(seen[1] && durable[1], "step {k}: {seen:?} {durable:?}");
        }
        for kept in [false, true] {
            let q = p.fork();
            q.with_world(|w| {
                if kept {
                    w.settle_metadata();
                }
                w.crash(&CrashMode::LoseAll);
            });
            let there = if kept { seen } else { durable };
            if !there[0] {
                none += 1;
                assert!(r.is_err(), "step {k}: a copy that returned Ok is not there");
                copy(&q).unwrap();
                assert!(check(&q).unwrap().is_complete(), "step {k}: copied again");
            } else if there[1] {
                marked += 1;
                assert_eq!(problems(&q), [CopyProblem::Unproved], "step {k}");
            } else {
                proved += 1;
                assert!(durable[0], "step {k}: a yes for a name not durable");
                assert_eq!(problems(&q), [], "step {k}");
            }
        }
        if r.is_ok() && steps.load(Ordering::SeqCst) < k {
            break;
        }
        k += 1;
        assert!(k < 5000, "a copy never finished");
    }
    assert!(
        none > 30 && marked > 1 && proved > 1,
        "{none} {marked} {proved}"
    );
}

/// The mark cannot be made durable: the copy stops there with an error, and
/// nothing is renamed.
#[test]
fn test_a_mark_that_cannot_be_synced_stops_the_copy() {
    let p = sim(9310);
    drop(source_of(&p, 2));
    p.with_world(|w| w.faults_mut().fail_dir_sync = Some(w.dir_syncs() + 3));
    let e = copy(&p).unwrap_err();
    p.with_world(|w| w.faults_mut().fail_dir_sync = None);
    assert!(
        matches!(
            e,
            Error::Io {
                op: Op::SyncDir,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(!has(&p, DIR, CONTAINER));
    copy(&p).unwrap();
    assert!(check(&p).unwrap().is_complete());
}

/// The default options serve too.
#[test]
fn test_default_options() {
    let p = sim(9210);
    drop(source_of(&p, 2));
    copy(&p).unwrap();
    let c = verify_copy(
        p.clone(),
        Path::new(FROM),
        Path::new(DIR),
        VerifyOptions::default().with_store(StoreOptions::default()),
    )
    .unwrap();
    assert!(c.is_complete(), "{:?}", c.problems);
}
