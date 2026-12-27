//! Blocks that say which write they are of.
//!
//! Every sector of a block carries the write's stamp and its own place in
//! the block, and its other bytes follow from both. So a block made of two
//! writes, a sector of another place and a changed byte are all seen.

/// Bytes in a block.
pub const BLOCK: usize = 4096;
/// Bytes in a sector: the least a drive writes whole.
pub const SECTOR: usize = 512;
/// Sectors in a block.
pub const PARTS: usize = BLOCK / SECTOR;

const MAGIC: u64 = 0x7374_6F72_6569_6F21;

/// What one sector holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Part {
    /// Zeros: provisioned and never written.
    Fill,
    /// This sector of the write with this stamp, every byte right.
    Stamp(u64),
    /// Anything else.
    Other,
}

/// What a block holds.
pub type Found = [Part; PARTS];

/// A block of zeros.
pub const FILL: Found = [Part::Fill; PARTS];

/// The whole block of write `stamp`.
#[must_use]
pub const fn whole(stamp: u64) -> Found {
    [Part::Stamp(stamp); PARTS]
}

fn sector(stamp: u64, part: usize) -> [u8; SECTOR] {
    let mut out = [0u8; SECTOR];
    let mut x = stamp ^ MAGIC.rotate_left(part as u32 + 1);
    for w in out.chunks_exact_mut(8) {
        // SplitMix64.
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        w.copy_from_slice(&(z ^ (z >> 31)).to_le_bytes());
    }
    out[..8].copy_from_slice(&(MAGIC ^ part as u64).to_le_bytes());
    out[8..16].copy_from_slice(&stamp.to_le_bytes());
    out
}

/// The bytes of the block of write `stamp`.
#[must_use]
pub fn bytes(stamp: u64) -> Vec<u8> {
    (0..PARTS).flat_map(|p| sector(stamp, p)).collect()
}

/// The blocks of `count` writes from `first`, one after another.
#[must_use]
pub fn run(first: u64, count: u64) -> Vec<u8> {
    (first..first + count).flat_map(bytes).collect()
}

fn read_part(got: &[u8], part: usize) -> Part {
    if got.iter().all(|b| *b == 0) {
        return Part::Fill;
    }
    let stamp = u64::from_le_bytes(got[8..16].try_into().expect("eight bytes"));
    if got == sector(stamp, part) {
        Part::Stamp(stamp)
    } else {
        Part::Other
    }
}

/// What `got`, a whole block, holds.
///
/// # Panics
///
/// If `got` is not one block long.
#[must_use]
pub fn read(got: &[u8]) -> Found {
    assert_eq!(got.len(), BLOCK, "one block");
    std::array::from_fn(|p| read_part(&got[p * SECTOR..(p + 1) * SECTOR], p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_block_names_its_write() {
        assert_eq!(read(&bytes(7)), whole(7));
        assert_eq!(read(&vec![0; BLOCK]), FILL);
        assert_eq!(run(7, 2), [bytes(7), bytes(8)].concat());
    }

    #[test]
    fn test_a_mixture_a_moved_sector_and_a_changed_byte_show() {
        let mut b = bytes(7);
        b[SECTOR..2 * SECTOR].copy_from_slice(&bytes(8)[SECTOR..2 * SECTOR]);
        let mut want = whole(7);
        want[1] = Part::Stamp(8);
        assert_eq!(read(&b), want);
        let mut b = bytes(7);
        b.copy_within(0..SECTOR, SECTOR);
        assert_eq!(read(&b)[1], Part::Other);
        for at in [0, 9, 100, BLOCK - 1] {
            let mut b = bytes(7);
            b[at] ^= 1;
            assert_eq!(read(&b)[at / SECTOR], Part::Other, "byte {at}");
        }
    }
}
