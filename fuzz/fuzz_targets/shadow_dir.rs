//! A shadow directory page, and the walk over a whole region, on hostile
//! bytes (`docs/FORMAT.md` section 22).
//!
//! Inputs whose byte 0 is even run the page harness of `shadow_map` on a
//! directory page (bytes from 1). Odd ones build a sparse region of 4 KiB
//! pages, every page not given reading as zeros: bytes 1 to 4 give N
//! (`3 + x % 2^20`), bytes 5 to 8 `pages` (`1 + x % N`), bytes 9 to 16 the
//! root's version, then a `u32` per directory entry (its physical page,
//! `u32::MAX` unwritten), then pages, each a `u32` physical page, a `u16`
//! length and that many bytes from the page's start. Before the walk the
//! harness rewrites the CRC in every directory page's entries, and then in
//! the root's, to the one of the page each names, and each such entry's
//! version to that page's header, so the walk gets past the CRCs and
//! reaches the other checks, across several directory pages when `pages`
//! is past `254 * 254`.
//! Bits 20 and up of the N field pick a page whose reads fail (bits 20 to
//! 21: how many times, 0 to 3) and which one (`pages`' field's top half,
//! modulo N).
//! Properties, beyond never panicking: an accepted walk marks exactly the
//! pages it counts, each inside N, and walking again gives the same; then
//! `prepare` and `judge` on that root in slot A (its header built around
//! it, flagged a twin by byte 15's bit 3) and a slot B byte 15 picks:
//! blank, the same root one generation on, damaged, the root one version
//! on, another region's header or a Released one; the last writer and the
//! owner from byte 16 (bytes 15 and 16 are the version's top two, so any
//! value below `0x80` in byte 16 leaves the tree as it was). A root it uses is one whose walk passed, and its marks are the
//! walk's; a slot it does not use has its bitmap zeroed; a header that
//! decides decides before any walk; read failures past the retry count as
//! damage, never as a verdict that decides, and a page that fails another
//! check decides; two roots of one tree never
//! disagree or fork, but a twin flag opposite another root one generation
//! above is refused before any read; and with no read failing past the
//! retry, a root whose walk passed is used.

#![no_main]

use std::collections::BTreeMap;

use libfuzzer_sys::fuzz_target;
use store_io_format::crc32c::crc32c;
use store_io_format::shadow::{
    DIR_MAGIC, Entry, EntryView, FLAG_TWIN, Fault, Geometry, Invalid, Level, NoRoot, RootParts,
    RootVerdict, ShadowHeader, Side, SlotInput, decode_root, encode_root, encode_shadow_header,
    prepare, walk,
};

#[path = "shadow_page.rs"]
mod shadow_page;

const LOG2: u8 = 12;
const PAGE: usize = 1 << LOG2;

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4)
        .map(|f| u32::from_le_bytes([f[0], f[1], f[2], f[3]]))
}

/// The entry naming `page` as found at physical `p`: its CRC, and the
/// version its header claims.
fn naming(p: u32, page: &[u8]) -> Entry {
    let mut v = [0u8; 8];
    v.copy_from_slice(&page[8..16]);
    Entry {
        version: u64::from_le_bytes(v),
        physical: p,
        crc32c: crc32c(page),
    }
}

use std::cell::Cell;

const AT: u64 = 1 << 30;

fn walk_region(data: &[u8]) {
    let (Some(nx), Some(px)) = (u32_at(data, 1), u32_at(data, 5)) else {
        return;
    };
    let n = 3 + nx % (1 << 20);
    let pages = 1 + px % n;
    let fail_times = (nx >> 20) & 3;
    let fail_page = (px >> 16) % n;
    let Ok(g) = Geometry::new(pages, n, LOG2, LOG2) else {
        return;
    };
    let Some(vb) = data.get(9..17) else {
        return;
    };
    let version = u64::from_le_bytes([vb[0], vb[1], vb[2], vb[3], vb[4], vb[5], vb[6], vb[7]]);
    let d = g.dir_pages() as usize;
    let mut picks = Vec::with_capacity(d);
    for i in 0..d {
        let Some(p) = u32_at(data, 17 + 4 * i) else {
            return;
        };
        picks.push(p);
    }
    let zero = vec![0u8; PAGE];
    let mut store: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    let mut at = 17 + 4 * d;
    while let (Some(p), Some(lb)) = (u32_at(data, at), data.get(at + 4..at + 6)) {
        let len = usize::from(u16::from_le_bytes([lb[0], lb[1]])).min(PAGE);
        let Some(bytes) = data.get(at + 6..at + 6 + len) else {
            break;
        };
        let mut page = vec![0u8; PAGE];
        page[..len].copy_from_slice(bytes);
        let _ = store.insert(p % n, page);
        at += 6 + len;
    }
    // Directory pages first: each written entry takes its map page's CRC.
    let dirs_at: Vec<u32> = store
        .iter()
        .filter(|(_, b)| b[..8] == DIR_MAGIC)
        .map(|(&p, _)| p)
        .collect();
    for p in dirs_at {
        let Some(page) = store.get(&p) else {
            continue;
        };
        let count = (u32_at(page, 20).unwrap_or(0) as usize).min((PAGE - 32) / 16);
        let mut fixed = page.clone();
        for j in 0..count {
            let e = 32 + 16 * j;
            let target = u32_at(&fixed, e + 8).unwrap_or(u32::MAX);
            if fixed[e..e + 8] == [0; 8] || target >= n {
                continue;
            }
            let named = naming(target, store.get(&target).unwrap_or(&zero));
            fixed[e..e + 8].copy_from_slice(&named.version.to_le_bytes());
            fixed[e + 12..e + 16].copy_from_slice(&named.crc32c.to_le_bytes());
        }
        let _ = store.insert(p, fixed);
    }
    let dirs: Vec<Entry> = picks
        .iter()
        .map(|&p| {
            if p == u32::MAX {
                Entry::UNWRITTEN
            } else {
                let p = p % n;
                naming(p, store.get(&p).unwrap_or(&zero))
            }
        })
        .collect();
    let mut raw = vec![0u8; 4096];
    let Ok(len) = encode_root(
        &RootParts {
            version,
            log_position: None,
            twin: false,
            geometry: g,
            dirs: &dirs,
            caller: &[],
        },
        LOG2,
        &mut raw,
    ) else {
        return;
    };
    let mut newer = vec![0u8; 4096];
    let newer_len = encode_root(
        &RootParts {
            version: version.saturating_add(1),
            log_position: None,
            twin: false,
            geometry: g,
            dirs: &dirs,
            caller: &[],
        },
        LOG2,
        &mut newer,
    )
    .ok();
    let Ok(root) = decode_root(&raw[..len], LOG2, g.data_len()) else {
        return;
    };
    let failed = Cell::new(0u32);
    let fetch = |p: u32, buf: &mut [u8]| {
        if p == fail_page && failed.get() < fail_times {
            failed.set(failed.get() + 1);
            return false;
        }
        buf.copy_from_slice(store.get(&p).unwrap_or(&zero));
        true
    };
    let run = || {
        let mut a = vec![0u8; PAGE];
        let mut b = vec![0u8; PAGE];
        let mut seen = vec![0u64; (n as usize).div_ceil(64)];
        failed.set(fail_times);
        let got = walk(&root, &mut a, &mut b, &mut seen, |p, buf| fetch(p, buf));
        (got, seen)
    };
    let (first, seen) = run();
    let (again, seen_again) = run();
    assert_eq!(first, again, "walk not deterministic");
    if let Ok(reach) = first {
        assert_eq!(seen, seen_again, "walk marked differently");
        let marked: u32 = seen.iter().map(|w| w.count_ones()).sum();
        assert_eq!(
            marked,
            reach.tree_pages + reach.data_pages,
            "marks not the count"
        );
        for p in n..(seen.len() as u32 * 64) {
            assert_eq!(seen[p as usize / 64] & (1 << (p % 64)), 0, "a mark past N");
        }
    }
    let newer = newer_len.map(|n| &newer[..n]);
    let walked = first.map(|_| seen);
    judge(
        data,
        &raw[..len],
        newer,
        g,
        &walked,
        &fetch,
        &failed,
        fail_times,
    );
}

/// `prepare` and `judge` on the walked root in slot A and a slot B the
/// input picks.
#[allow(clippy::too_many_arguments)]
fn judge(
    data: &[u8],
    root: &[u8],
    newer: Option<&[u8]>,
    g: Geometry,
    walked: &Result<Vec<u64>, store_io_format::shadow::ShadowError>,
    fetch: &dyn Fn(u32, &mut [u8]) -> bool,
    failed: &Cell<u32>,
    fail_times: u32,
) {
    let len = g.data_len();
    let pick = data.get(15).copied().unwrap_or(0);
    let mut root_a = root.to_vec();
    if pick & 8 != 0 {
        root_a[25] |= FLAG_TWIN;
    }
    let header = |root, region_id, released| {
        let h = ShadowHeader {
            region_id,
            released,
            fill: 0,
            compat_flags: 0,
            region_generation: 1,
            fill_key: [0; 16],
            extent: (AT, len),
            root,
        };
        let mut out = vec![0u8; 4096];
        let n = encode_shadow_header(&h, LOG2, &mut out).ok()?;
        out.truncate(n);
        Some(out)
    };
    let (Some(pa), Some(pb)) = (header(&root_a[..], 7, false), header(root, 7, false)) else {
        return;
    };
    let owner = u64::from(data.get(16).map_or(0, |x| x >> 4 & 1)) + 1;
    let last = match data.get(16).map_or(0, |x| x % 3) {
        0 => None,
        w => Some(u64::from(w)),
    };
    let a = SlotInput::Valid {
        generation: 2,
        owner,
        payload: &pa,
    };
    let other;
    let kind = pick % 6;
    let b = match kind {
        0 => SlotInput::Blank,
        1 => SlotInput::Valid {
            generation: 3,
            owner,
            payload: &pb,
        },
        2 => SlotInput::Damaged {
            generation: 3,
            owner,
        },
        3 => {
            let Some(p) = newer.and_then(|r| header(r, 7, false)) else {
                return;
            };
            other = p;
            SlotInput::Valid {
                generation: 3,
                owner,
                payload: &other,
            }
        }
        _ => {
            let Some(p) = header(root, if kind == 4 { 8 } else { 7 }, kind == 5) else {
                return;
            };
            other = p;
            SlotInput::Valid {
                generation: 3,
                owner,
                payload: &other,
            }
        }
    };
    let entry = EntryView {
        region_id: 7,
        headers: [AT - 2 * PAGE as u64, AT - PAGE as u64],
        span: (AT - 2 * PAGE as u64, AT + len),
        capacity: len,
        table_end: PAGE as u64,
    };
    let prepared = prepare(a, b, &entry, LOG2);
    assert_eq!(prepared.page_size(), PAGE, "the page size not the roots'");
    let words = prepared.bitmap_words();
    assert_eq!(words, (g.physical() as usize).div_ceil(64));
    let (mut sa, mut sb) = (vec![u64::MAX; words], vec![u64::MAX; words]);
    let (mut x, mut y) = (vec![0u8; PAGE], vec![0u8; PAGE]);
    // The walk above read with its failures spent; here they count from
    // zero, so a page that fails twice in a row defeats the retry.
    failed.set(0);
    let j = prepared
        .judge(last, &mut x, &mut y, &mut sa, &mut sb, |at, buf| {
            if at < AT || (at - AT) % PAGE as u64 != 0 {
                return false;
            }
            fetch(((at - AT) / PAGE as u64) as u32, buf)
        })
        .expect("buffers of the sizes asked");
    for (i, seen) in [&sa, &sb].into_iter().enumerate() {
        if j.reach[i].is_none() {
            assert!(seen.iter().all(|&w| w == 0), "an unused slot's bitmap kept");
        }
    }
    // Slot A flagged a twin opposite another root one generation above: a
    // false claim, refused before any page is read.
    let false_twin = kind == 3 && pick & 8 != 0;
    if false_twin {
        assert_eq!(
            j.verdict,
            RootVerdict::Unavailable(NoRoot::Disagree),
            "a false twin used"
        );
        assert_eq!(j.reach, [None, None], "a false twin walked");
        return;
    }
    match j.verdict {
        RootVerdict::Use { side, .. } => {
            assert!(kind < 4, "a deciding header ignored");
            let (reach, seen) = match side {
                Side::A => (j.reach[0], &sa),
                Side::B => (j.reach[1], &sb),
            };
            let reach = reach.expect("a used root has a reach");
            let marked: u32 = seen.iter().map(|w| w.count_ones()).sum();
            assert_eq!(
                marked,
                reach.tree_pages + reach.data_pages,
                "marks not the reach"
            );
            let walk_seen = walked.as_ref().expect("a root used whose walk failed");
            assert_eq!(
                seen, walk_seen,
                "the judge marked other pages than the walk"
            );
        }
        RootVerdict::Unavailable(NoRoot::Invalid(w)) if kind >= 4 => {
            let want = if kind == 4 {
                Invalid::Mismatch
            } else {
                Invalid::Released
            };
            assert_eq!(w, want, "the deciding header's reason");
            assert_eq!(j.reach, [None, None], "decided after a walk");
        }
        RootVerdict::Unavailable(NoRoot::Fork | NoRoot::Disagree | NoRoot::Refused) => {
            panic!("impossible verdict {:?}", j.verdict)
        }
        RootVerdict::Unavailable(why) => {
            assert!(kind < 4, "a deciding header not deciding");
            match walked {
                Ok(_) => {
                    assert!(fail_times >= 2, "a root whose walk passed was not used");
                    assert_eq!(why, NoRoot::Damaged, "a failed read decided");
                }
                Err(e) if matches!(e.fault, Fault::Crc | Fault::Read) => {
                    assert!(!matches!(why, NoRoot::Invalid(_)), "damage decided: {e:?}");
                }
                Err(e) => {
                    if fail_times < 2 {
                        assert_eq!(
                            why,
                            NoRoot::Invalid(Invalid::Undecodable),
                            "a faulty page not deciding: {e:?}"
                        );
                    }
                }
            }
        }
    }
}

fuzz_target!(|data: &[u8]| {
    match data.first() {
        Some(b) if b & 1 == 0 => shadow_page::check(&data[1..], Level::Directory),
        Some(_) => walk_region(data),
        None => {}
    }
});
