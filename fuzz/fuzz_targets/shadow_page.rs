//! The shared harness of `shadow_map` and `shadow_dir`: one tree page of
//! either level, decoded, checked and encoded back.

use store_io_format::crc32c::crc32c;
use store_io_format::shadow::{Entry, Geometry, Level, decode_tree_page, encode_tree_page};

const LOG2: u8 = 12;
const PAGE: usize = 1 << LOG2;

fn u32_at(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4)
        .map_or(0, |f| u32::from_le_bytes([f[0], f[1], f[2], f[3]]))
}

/// Runs one input against a page of `level`.
pub fn check(data: &[u8], level: Level) {
    let (pages, physical, index) = (u32_at(data, 0), u32_at(data, 4), u32_at(data, 8));
    let Ok(g) = Geometry::new(pages, physical, LOG2, LOG2) else {
        return;
    };
    let Some(&mode) = data.get(12) else {
        return;
    };
    let mut rest = data.get(13..).unwrap_or(&[]);
    let mut named = None;
    if mode & 1 == 0 {
        let Some((head, tail)) = rest.split_first_chunk::<12>() else {
            return;
        };
        let version = u64::from_le_bytes([
            head[0], head[1], head[2], head[3], head[4], head[5], head[6], head[7],
        ]);
        named = Some(Entry {
            version,
            physical: 0,
            crc32c: u32_at(head, 8),
        });
        rest = tail;
    }
    let mut page = vec![0u8; PAGE];
    let n = rest.len().min(PAGE);
    page[..n].copy_from_slice(&rest[..n]);
    let named = named.unwrap_or_else(|| Entry {
        version: u64::from_le_bytes([
            page[8], page[9], page[10], page[11], page[12], page[13], page[14], page[15],
        ]),
        physical: 0,
        crc32c: crc32c(&page),
    });
    let Ok(t) = decode_tree_page(&page, level, index, named, &g) else {
        return;
    };
    assert_eq!(t.version(), named.version, "page version not its entry's");
    assert_eq!(
        Some(t.count()),
        g.count(level, index),
        "count not the geometry's"
    );
    let entries: Vec<Entry> = (0..t.count())
        .map(|j| t.entry(j).expect("each entry is there"))
        .collect();
    for e in &entries {
        assert!(e.version <= t.version(), "an entry newer than its page");
        assert!(!e.written() || e.physical < g.physical(), "an entry past N");
    }
    let mut out = vec![0u8; PAGE];
    let crc = encode_tree_page(level, t.version(), index, &entries, &g, &mut out)
        .expect("an accepted page encodes");
    assert_eq!(out, page, "page not canonical");
    assert_eq!(crc, named.crc32c, "encoded CRC not the entry's");
}
