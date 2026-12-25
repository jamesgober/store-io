//! A shadow commit's tree patching (`docs/FORMAT.md` section 22,
//! "Commit"): which map and directory pages a transaction's writes touch,
//! and each touched page's entries rewritten. Pure: the transaction reads
//! the old pages and writes the new ones.
//!
//! Only the pages on the changed paths are rewritten, each into a new
//! physical page: a map page for every map page holding a written logical
//! page, a directory page for every directory page holding such a map
//! page, and the root's entries for those directory pages. Every other
//! entry keeps its version, physical page and CRC.

use std::collections::BTreeMap;

use store_io_format::shadow::{Entry, Geometry};

/// A transaction's writes (logical page, its new entry) grouped by the
/// map page naming them: map page `m`, then `(j, entry)` for each entry
/// `j` of it written, in order. A page past the region is left out (the
/// transaction never records one).
pub(crate) fn by_map(
    writes: &BTreeMap<u32, Entry>,
    g: &Geometry,
) -> BTreeMap<u32, Vec<(u32, Entry)>> {
    let e = g.per_page();
    let mut out: BTreeMap<u32, Vec<(u32, Entry)>> = BTreeMap::new();
    for (&x, &entry) in writes {
        if let Some((d, k, j)) = g.locate(x) {
            out.entry(d * e + k).or_default().push((j, entry));
        }
    }
    out
}

/// Entries `base` with each `(index, entry)` of `changes` put in place:
/// the new entries, and the physical pages the replaced entries named
/// (only those written, and only those the new entry does not name
/// again). `None` when a change's index is past `base`.
pub(crate) fn patch(base: &[Entry], changes: &[(u32, Entry)]) -> Option<(Vec<Entry>, Vec<u32>)> {
    let mut out = base.to_vec();
    let mut replaced = Vec::new();
    for &(i, entry) in changes {
        let slot = out.get_mut(i as usize)?;
        if slot.written() && slot.physical != entry.physical {
            replaced.push(slot.physical);
        }
        *slot = entry;
    }
    Some((out, replaced))
}

/// The entries of a tree page never written: `count` unwritten entries.
pub(crate) fn unwritten(count: u32) -> Vec<Entry> {
    vec![Entry::UNWRITTEN; count as usize]
}

#[cfg(all(test, not(loom)))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn named(version: u64, physical: u32) -> Entry {
        Entry {
            version,
            physical,
            crc32c: physical.wrapping_mul(7),
        }
    }

    #[test]
    fn test_by_map_groups_by_map_page_in_order() {
        // 4 KiB pages: 254 entries a page; 600 pages, three map pages.
        let g = Geometry::new(600, 2000, 12, 12).unwrap();
        assert_eq!(g.per_page(), 254);
        let writes: BTreeMap<u32, Entry> = [
            (599, named(2, 9)),
            (0, named(2, 5)),
            (253, named(2, 6)),
            (254, named(2, 7)),
        ]
        .into_iter()
        .collect();
        let got = by_map(&writes, &g);
        let want: BTreeMap<u32, Vec<(u32, Entry)>> = [
            (0, vec![(0, named(2, 5)), (253, named(2, 6))]),
            (1, vec![(0, named(2, 7))]),
            (2, vec![(599 - 508, named(2, 9))]),
        ]
        .into_iter()
        .collect();
        assert_eq!(got, want);
        // A page past the region is left out.
        let past: BTreeMap<u32, Entry> = [(600, named(2, 1))].into_iter().collect();
        assert!(by_map(&past, &g).is_empty());
    }

    #[test]
    fn test_by_map_maps_past_one_directory_page() {
        // 254 * 254 = 64,516 pages a directory page: page 64,516 is map
        // page 254, directory page 1's entry 0.
        let g = Geometry::new(64_517, 200_000, 12, 12).unwrap();
        let writes: BTreeMap<u32, Entry> = [(64_516, named(3, 4))].into_iter().collect();
        let got = by_map(&writes, &g);
        assert_eq!(got.keys().copied().collect::<Vec<_>>(), [254]);
        assert_eq!(got[&254], [(0, named(3, 4))]);
    }

    #[test]
    fn test_patch_puts_each_change_and_names_what_it_replaced() {
        let base = vec![named(1, 3), Entry::UNWRITTEN, named(1, 4), named(1, 8)];
        let (out, replaced) = patch(&base, &[(0, named(2, 10)), (1, named(2, 11))]).unwrap();
        assert_eq!(
            out,
            [named(2, 10), named(2, 11), named(1, 4), named(1, 8)],
            "untouched entries keep their version, page and CRC"
        );
        assert_eq!(replaced, [3], "an unwritten entry replaces nothing");
        // The same page named again replaces nothing.
        let (_, again) = patch(&base, &[(2, named(2, 4))]).unwrap();
        assert!(again.is_empty());
        // An index past the page.
        assert!(patch(&base, &[(4, named(2, 1))]).is_none());
        assert!(patch(&[], &[]).unwrap().0.is_empty());
    }

    #[test]
    fn test_unwritten() {
        assert_eq!(unwritten(3), [Entry::UNWRITTEN; 3]);
        assert!(unwritten(0).is_empty());
    }
}
