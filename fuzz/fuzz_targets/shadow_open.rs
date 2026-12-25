//! A whole store holding a shadow region, its region's bytes hostile, then
//! opened by the engine and every page read (`docs/FORMAT.md` section 22;
//! V10c4).
//!
//! The base, built once on the simulator: a format-2 store with one
//! shadow region of 8 logical pages, provisioned (version 1) and three
//! commits on it (versions 2 to 4), closed cleanly. Each input then edits
//! the region's bytes (its two header slots and its data area) and the
//! store is opened read-only on the edited media. Byte 0 picks the mode
//! (`% 4`):
//! - 0: raw edits, 5 bytes each: a 24-bit offset from the first header
//!   slot (modulo the region's span), a value, and an operation (bit 0:
//!   XOR, else set);
//! - 1 and 2: edits of slot A (1) or B (2), 4 bytes each: a 16-bit offset
//!   in the slot, a value, an operation; then the slot's payload CRC and
//!   header CRC are recomputed, so the edits reach the root's decoding and
//!   the walk (hostile geometry, extents, directory entries, flags);
//! - 3: the first half as mode 1 or 2 (byte 1's bit 0 picks the slot), the
//!   second as mode 0.
//!
//! Properties, beyond never panicking or allocating without bound: the
//! open either refuses the store, lists the region unavailable, or serves
//! it; a served region's every page either reads back as one whole
//! physical page of the base's data area (a page some commit wrote, at any
//! version, a tree page, or the fill: a forged tree whose pages all check
//! may legally point page x at any of them) or zeros, or fails; never bytes
//! the base never held. A known false positive is left: an input that
//! writes a page of its own and re-seals the whole chain above it (the map
//! entry's CRC, the map page's, the directory entry's, the root, the slot)
//! would be served rightly and flagged; the edit encoding scatters those
//! CRCs over separate records, so the fuzzer does not reach it.

#![no_main]

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use store_io_buf::{BufPool, PoolConfig};
use store_io_engine::{CONTAINER, Store, StoreOptions};
use store_io_format::crc32c::crc32c;
use store_io_format::slot::FORMAT_2;
use store_io_platform::{CompletionBuf, FileMode, FileName, IoOp, Platform, Queue, QueueConfig};
use store_io_sim::{SimConfig, SimPlatform, World};

const DIR: &str = "/db";
const B: usize = 4096;
const PAGES: u32 = 8;

fn opts() -> StoreOptions {
    StoreOptions {
        queues: 2,
        buffers_per_class: 8,
        append_window: 256 << 12,
        region_capacity: 400,
        container_format: FORMAT_2,
        ..StoreOptions::default()
    }
}

/// The page `x` as the commit of version `v` writes it.
fn content(v: u64, x: u32) -> Vec<u8> {
    let mut page = vec![(v as u8).wrapping_mul(37) ^ x as u8; B];
    page[..4].copy_from_slice(&x.to_le_bytes());
    page[4..12].copy_from_slice(&v.to_le_bytes());
    page
}

struct Base {
    world: World,
    media: Vec<u8>,
    /// The first header slot's offset, and the region's span from it (both
    /// header blocks, then the data area).
    start: usize,
    len: usize,
    /// Every page-sized chunk of the base's data area, every content any
    /// commit wrote, and zeros.
    known: std::collections::HashSet<Vec<u8>>,
}

fn base() -> &'static Base {
    static BASE: OnceLock<Base> = OnceLock::new();
    BASE.get_or_init(|| {
        let p = SimPlatform::new(SimConfig::volatile(1));
        let s = Store::create(p.clone(), Path::new(DIR), opts()).expect("create");
        let r = s.provision_shadow_region("sh", PAGES).expect("provision");
        let physical = r.physical() as usize;
        let mut known = std::collections::HashSet::from([vec![0u8; B]]);
        for (v, pages) in [(2u64, &[0u32, 3][..]), (3, &[3, 7]), (4, &[0, 1, 5])] {
            let mut t = r.begin().expect("begin");
            for &x in pages {
                t.write(x, &content(v, x)).expect("write");
                let _ = known.insert(content(v, x));
            }
            t.commit(&v.to_le_bytes()).expect("commit");
        }
        drop(r);
        drop(s);
        let world = p.with_world(|w| w.clone());
        let media = world
            .media_of(&PathBuf::from(DIR), CONTAINER)
            .expect("media")
            .to_vec();
        // The shadow region's header slots: the blocks whose object id has
        // bit 62 set (a region header's), past the volume pair.
        let start = (2..media.len() / B)
            .map(|i| i * B)
            .find(|&at| {
                media[at..at + 8] == *b"SIOSLOT\0"
                    && u64::from_le_bytes(media[at + 48..at + 56].try_into().expect("8"))
                        & (1 << 62)
                        != 0
            })
            .expect("a shadow header");
        let data = start + 2 * B;
        for page in media[data..data + physical * B].chunks(B) {
            let _ = known.insert(page.to_vec());
        }
        Base {
            world,
            media,
            start,
            len: (2 + physical) * B,
            known,
        }
    })
}

/// Recomputes the payload CRC (when the payload length fits) and the
/// header CRC of the slot at `at`.
fn reseal(m: &mut [u8], at: usize) {
    let slot = &mut m[at..at + B];
    let len = u32::from_le_bytes(slot[72..76].try_into().expect("4")) as usize;
    if len <= B - 128 {
        let crc = crc32c(&slot[128..128 + len]);
        slot[28..32].copy_from_slice(&crc.to_le_bytes());
    }
    slot[8..12].fill(0);
    let crc = crc32c(&slot[..128]);
    slot[8..12].copy_from_slice(&crc.to_le_bytes());
}

fn raw_edits(b: &Base, m: &mut [u8], data: &[u8]) {
    for e in data.chunks_exact(5).take(256) {
        let off = u32::from_le_bytes([e[0], e[1], e[2], 0]) as usize % b.len;
        let at = b.start + off;
        if e[4] & 1 == 1 {
            m[at] ^= e[3];
        } else {
            m[at] = e[3];
        }
    }
}

fn slot_edits(b: &Base, m: &mut [u8], slot: usize, data: &[u8]) {
    let at = b.start + slot * B;
    for e in data.chunks_exact(4).take(256) {
        let off = usize::from(u16::from_le_bytes([e[0], e[1]])) % B;
        if e[3] & 1 == 1 {
            m[at + off] ^= e[2];
        } else {
            m[at + off] = e[2];
        }
    }
    reseal(m, at);
}

/// Writes the blocks of `m` that differ from the base's, durably.
fn put_changes(p: &SimPlatform, b: &Base, m: &[u8]) {
    let dir = p.open_dir(Path::new(DIR), false).expect("dir");
    let file = p
        .open_file(
            &dir,
            &FileName::new(CONTAINER).expect("name"),
            FileMode::ReadWrite,
        )
        .expect("file");
    let pool = BufPool::new(&PoolConfig::uniform(B, B, B, 2)).expect("pool");
    let mut q = p.queue(QueueConfig::default()).expect("queue");
    let first = b.start / B;
    for i in first..first + b.len / B {
        let blk = &m[i * B..(i + 1) * B];
        if blk == &b.media[i * B..(i + 1) * B] {
            continue;
        }
        let mut buf = pool.take(B).expect("buffer");
        buf.as_mut_slice().copy_from_slice(blk);
        q.submit(
            IoOp::Write {
                file: &file,
                offset: (i * B) as u64,
                buf,
                dsync: false,
            },
            1,
        )
        .expect("submit");
        let mut out = CompletionBuf::with_capacity(2);
        q.wait(1, &mut out).expect("wait");
        let done = out.drain().next().expect("a completion");
        assert_eq!(done.result, Ok(B));
    }
    p.flush_all(&file).expect("flush");
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let b = base();
    let mut m = b.media.clone();
    match mode % 4 {
        0 => raw_edits(b, &mut m, rest),
        1 => slot_edits(b, &mut m, 0, rest),
        2 => slot_edits(b, &mut m, 1, rest),
        _ => {
            let Some((&pick, rest)) = rest.split_first() else {
                return;
            };
            let (forge, raw) = rest.split_at(rest.len() / 2);
            slot_edits(b, &mut m, usize::from(pick & 1), forge);
            raw_edits(b, &mut m, raw);
        }
    }
    let p = SimPlatform::new(SimConfig::volatile(1));
    p.with_world(|w| *w = b.world.clone());
    put_changes(&p, b, &m);
    let Ok(s) = Store::open_readonly(p.clone(), Path::new(DIR), opts()) else {
        return;
    };
    let _ = s.unavailable_shadow_regions();
    let _ = s.report();
    let Ok(r) = s.shadow_region("sh") else {
        return;
    };
    let _ = (r.version(), r.rollback(), r.free_pages());
    let Ok(snap) = r.snapshot() else {
        return;
    };
    let mut out = vec![0u8; B];
    for x in 0..PAGES {
        if snap.read(x, &mut out).is_ok() {
            assert!(
                b.known.contains(&out),
                "page {x} read bytes no commit wrote"
            );
        }
    }
});
