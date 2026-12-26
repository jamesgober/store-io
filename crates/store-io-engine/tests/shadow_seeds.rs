//! Engine-written seeds for the `shadow_root`, `shadow_dir` and
//! `shadow_map` fuzz corpora: the header slots, roots and tree pages of
//! shadow regions the engine itself wrote, on the simulator, so they can
//! be made again after a format change (`fuzz/seeds.py` writes the others
//! from FORMAT.md's layout).
//!
//! By default the test checks that `fuzz/corpus` holds exactly these
//! seeds; with `STORE_IO_WRITE_SEEDS=1` it writes them. A packaged crate
//! has no fuzz directory: the test then only builds them.
//!
//! Each seed follows its target's input layout (see each target's docs):
//! - `shadow_root`: `0x40` then a slot's payload (header mode, 4 KiB
//!   blocks); `0x82` then its root (4 KiB blocks, `12 + 0x82 % 5`; bit 7:
//!   the extent the root's own geometry gives); `0` then the extent's
//!   length and the root (4 KiB blocks, the extent given);
//! - `shadow_dir`: `0` (the page harness), `pages`, `physical`, index 0,
//!   mode 1, then the first directory page;
//! - `shadow_map`: `pages`, `physical`, index 0, mode 1, then the first map
//!   page that directory page names.
//!
//! The page harnesses read 4 KiB pages, so tree-page seeds come from
//! regions of 4 KiB pages; a region of 64 KiB pages gives root seeds only.

#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

mod format2_util;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use format2_util::*;
use store_io_engine::{CONTAINER, ShadowOptions};
use store_io_format::shadow::{Entry, Level, decode_root, decode_shadow_header, decode_tree_page};
use store_io_sim::{SimConfig, SimPlatform};

const B: usize = 4096;

/// One shadow region "sh": `pages` logical pages of `page_size` bytes,
/// then the commits `writes` (each a list of pages, written with a byte
/// of its commit's number), closed cleanly. Returns the container's bytes.
fn store(seed: u64, pages: u32, page_size: u32, writes: &[&[u32]]) -> Vec<u8> {
    let p = SimPlatform::new(SimConfig::volatile(seed));
    let s = create(&p);
    let r = s
        .provision_shadow_region_with("sh", ShadowOptions::new(pages).with_page_size(page_size))
        .unwrap();
    for (i, w) in writes.iter().enumerate() {
        let mut t = r.begin().unwrap();
        for &x in *w {
            let mut page = vec![i as u8 + 1; page_size as usize];
            page[..4].copy_from_slice(&x.to_le_bytes());
            t.write(x, &page).unwrap();
        }
        t.commit(format!("commit {}", i + 1).as_bytes()).unwrap();
    }
    drop(r);
    drop(s);
    p.with_world(|w| w.media_of(&PathBuf::from(DIR), CONTAINER).unwrap().to_vec())
}

/// `shadow_root`'s mode byte for a root with its own extent and 4 KiB
/// blocks: bit 7 set, `12 + 0x82 % 5 == 12`.
const OWN: u8 = 0x82;

/// A `shadow_root` root seed decoded as the harness decodes it (its block
/// `2^(12 + byte 0 % 5)`, its extent from the root's geometry fields when
/// byte 0's bit 7 is set, else the next 8 bytes): `None` when the harness
/// would refuse it.
fn harness_root(seed: &[u8]) -> Option<()> {
    let (&mode, rest) = seed.split_first()?;
    let log2 = 12 + mode % 5;
    let (len, root) = if mode & 0x80 != 0 {
        let f = rest.get(16..25)?;
        let physical = u64::from(u32::from_le_bytes(f[4..8].try_into().ok()?));
        (physical.checked_shl(u32::from(f[8]) & 63)?, rest)
    } else {
        let (len, root) = rest.split_first_chunk::<8>()?;
        (u64::from_le_bytes(*len), root)
    };
    decode_root(root, log2, len).ok().map(|_| ())
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// The seeds of the container `m` whose shadow region has pages of
/// `page_size` bytes, named `engine-{tag}-...`, by target.
fn seeds(tag: &str, m: &[u8], page_size: usize, out: &mut BTreeMap<(String, String), Vec<u8>>) {
    // The region's header slots: the blocks whose object id has bit 62
    // set (a region header's), past the volume pair.
    let slots: Vec<usize> = (2..m.len() / B)
        .map(|i| i * B)
        .filter(|&at| m[at..at + 8] == *b"SIOSLOT\0" && u64_at(m, at + 48) & (1 << 62) != 0)
        .take(2)
        .collect();
    assert_eq!(slots.len(), 2, "{tag}: both header slots");
    let mut put = |target: &str, name: String, data: Vec<u8>| {
        assert!(out.insert((target.to_string(), name), data).is_none());
    };
    for (i, &at) in slots.iter().enumerate() {
        let len = u32_at(m, at + 72) as usize;
        let payload = &m[at + 128..at + 128 + len];
        let (ext0, ext1) = (u64_at(payload, 64) as usize, u64_at(payload, 72));
        let root = &payload[80..];
        // Header mode: block `2^(12 + (0x40 & 0x3F) % 5)`, 4 KiB.
        assert!(
            decode_shadow_header(payload, 12).is_ok(),
            "{tag}: the header seed"
        );
        put(
            "shadow_root",
            format!("engine-{tag}-{i}-header"),
            [&[0x40][..], payload].concat(),
        );
        let own = [&[OWN][..], root].concat();
        assert!(harness_root(&own).is_some(), "{tag}: the own seed");
        put("shadow_root", format!("engine-{tag}-{i}-own"), own);
        let given = [&[0][..], &ext1.to_le_bytes(), root].concat();
        assert!(harness_root(&given).is_some(), "{tag}: the given seed");
        put("shadow_root", format!("engine-{tag}-{i}-given"), given);
        // Every seed checks as the format reads it.
        let decoded = decode_root(root, 12, ext1).unwrap();
        let g = decoded.geometry();
        assert_eq!(g.page_size(), page_size, "{tag}");
        if page_size != B {
            continue;
        }
        let geo = [g.pages().to_le_bytes(), g.physical().to_le_bytes(), [0; 4]].concat();
        // The first directory page, and the first map page it names.
        let Some(d) = decoded.dir(0).filter(|e| e.version != 0) else {
            continue;
        };
        let page = |e: Entry| &m[ext0 + e.physical as usize * B..][..B];
        let dir = page(d);
        let tree = decode_tree_page(dir, Level::Directory, 0, d, &g).unwrap();
        put(
            "shadow_dir",
            format!("engine-{tag}-{i}-page"),
            [&[0][..], &geo, &[1], dir].concat(),
        );
        if let Some(e) = tree.entry(0).filter(|e| e.version != 0) {
            let map = page(e);
            let _ = decode_tree_page(map, Level::Map, 0, e, &g).unwrap();
            put(
                "shadow_map",
                format!("engine-{tag}-{i}"),
                [&geo[..], &[1], map].concat(),
            );
        }
    }
}

fn all() -> BTreeMap<(String, String), Vec<u8>> {
    let mut out = BTreeMap::new();
    // One map page; then three (600 pages at 254 entries a page), the
    // last commit rewriting pages the first wrote; then 64 KiB pages.
    let small = store(4001, 40, 4096, &[&[0, 7], &[7, 39], &[0, 1, 20]]);
    seeds("40", &small, B, &mut out);
    let three = store(
        4002,
        600,
        4096,
        &[&[0, 253, 254, 599], &[1, 300], &[0, 598]],
    );
    seeds("600", &three, B, &mut out);
    let big = store(4003, 20, 64 << 10, &[&[0, 5], &[5, 19]]);
    seeds("64k", &big, 64 << 10, &mut out);
    out
}

#[test]
fn test_engine_seeds() {
    let seeds = all();
    // Built twice, the same bytes: the simulator is deterministic.
    assert_eq!(seeds, all());
    let fuzz = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../fuzz"));
    if !fuzz.join("seeds.py").exists() {
        return;
    }
    let write = std::env::var_os("STORE_IO_WRITE_SEEDS").is_some_and(|v| v == "1");
    for ((target, name), data) in &seeds {
        let path = fuzz.join("corpus").join(target).join(name);
        if write {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, data).unwrap();
        } else {
            let on_disk = std::fs::read(&path).unwrap_or_else(|e| {
                panic!(
                    "{}: {e} (run with STORE_IO_WRITE_SEEDS=1 to write the seeds)",
                    path.display()
                )
            });
            assert!(
                on_disk == *data,
                "{} differs from what the engine writes now (run with \
                 STORE_IO_WRITE_SEEDS=1 to write the seeds)",
                path.display()
            );
        }
    }
    // No stale engine seed left beside them.
    for target in ["shadow_root", "shadow_dir", "shadow_map"] {
        for e in std::fs::read_dir(fuzz.join("corpus").join(target)).unwrap() {
            let name = e.unwrap().file_name().into_string().unwrap();
            if name.starts_with("engine-") {
                assert!(
                    seeds.contains_key(&(target.to_string(), name.clone())),
                    "{target}/{name}: an engine seed this test does not write"
                );
            }
        }
    }
}
