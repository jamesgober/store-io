//! An export whose regions are striped over several files, its lanes
//! (`docs/FORMAT.md`, Part III, E5): the section that says so in a
//! `regions.info` of version 2, the head of a lane file, and where each
//! byte of each region is.
//!
//! A region's stream is cut into stripes from its own start, the last one
//! shorter. The stripes of the whole export are counted through, region
//! after region: stripe `k` is in lane `k mod count`, at that lane's end,
//! which moves on by the stripe's length rounded up to the alignment. So
//! the places follow from the stream lengths ([`Cursor`]) and are not
//! stored; the lanes' lengths are, and must come out equal.
//!
//! The writer and the reader place bytes by the same code: [`Placed::at`].

use crate::codec::{Reader, Writer};
use crate::crc32c::crc32c;
use crate::exportinfo::InfoError;

/// The most lanes an export has.
pub const MAX_LANES: usize = 16;
/// The stripe this crate writes, as a power of two (256 KiB).
pub const STRIPE_LOG2: u8 = 18;
/// The smallest and largest stripe read (64 KiB to 1 MiB).
const STRIPE_MIN: u8 = 16;
const STRIPE_MAX: u8 = 20;
/// The smallest and largest alignment (512 B to 64 KiB).
const ALIGN_MIN: u8 = 9;
const ALIGN_MAX: u8 = 16;
/// A lane file's head: its stripes start here, aligned for any device.
pub const LANE_HEAD: usize = 64 << 10;
/// A lane file's first bytes.
pub const LANE_MAGIC: [u8; 8] = *b"SIOXLANE";
/// The lane head's version this crate writes and reads.
pub const LANE_VERSION: u16 = 1;
/// The longest a lane file may be: what a signed file offset holds.
const LANE_MAX: u64 = i64::MAX as u64;

/// How an export is striped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    /// The export's id, in `regions.info` and in every lane's head: random,
    /// never all zero.
    pub id: [u8; 16],
    /// Its lanes: 1 to [`MAX_LANES`].
    pub count: u16,
    /// The stripe's length, as a power of two (16 to 20).
    pub stripe_log2: u8,
    /// What a stripe's room is rounded up to, as a power of two: 9 to 16,
    /// at least the source's block's.
    pub align_log2: u8,
}

impl Shape {
    /// Whether its fields are in range, for a source of blocks of
    /// `2^block_log2`.
    ///
    /// # Errors
    ///
    /// [`InfoError::Field`] naming the first that is not.
    pub fn check(&self, block_log2: u8) -> Result<(), InfoError> {
        if self.id == [0; 16] {
            return Err(InfoError::Field("export_id"));
        }
        if self.count == 0 || usize::from(self.count) > MAX_LANES {
            return Err(InfoError::Field("lane_count"));
        }
        if !(STRIPE_MIN..=STRIPE_MAX).contains(&self.stripe_log2) {
            return Err(InfoError::Field("stripe_log2"));
        }
        if !(ALIGN_MIN..=ALIGN_MAX).contains(&self.align_log2) || self.align_log2 < block_log2 {
            return Err(InfoError::Field("align_log2"));
        }
        Ok(())
    }

    fn lanes(&self) -> usize {
        usize::from(self.count).clamp(1, MAX_LANES)
    }
}

/// The lanes section of a `regions.info`: the shape (its id is in the
/// record's header) and each lane's length after its head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lanes {
    /// How the export is striped.
    pub shape: Shape,
    lens: [u64; MAX_LANES],
}

impl Lanes {
    /// Each lane's length after its head, in order.
    #[must_use]
    pub fn lens(&self) -> &[u64] {
        &self.lens[..self.shape.lanes()]
    }

    /// The section's length.
    #[must_use]
    pub fn section_len(&self) -> usize {
        8 + 8 * self.shape.lanes()
    }

    pub(crate) fn encode(&self, w: &mut Writer<'_>) -> Result<(), InfoError> {
        w.u16(self.shape.count)?;
        w.u8(self.shape.stripe_log2)?;
        w.u8(self.shape.align_log2)?;
        w.zeros(4)?;
        for &len in self.lens() {
            w.u64(len)?;
        }
        Ok(())
    }

    /// The section at `r`, each field in range (the lengths against the
    /// regions are [`Cursor::ends_as`]'s to check).
    pub(crate) fn decode(
        r: &mut Reader<'_>,
        id: [u8; 16],
        block_log2: u8,
    ) -> Result<Self, InfoError> {
        let shape = Shape {
            id,
            count: r.u16()?,
            stripe_log2: r.u8()?,
            align_log2: r.u8()?,
        };
        shape.check(block_log2)?;
        if r.u32()? != 0 {
            return Err(InfoError::Field("reserved"));
        }
        let mut lens = [0u64; MAX_LANES];
        for len in &mut lens[..shape.lanes()] {
            *len = r.u64()?;
            if *len > LANE_MAX - LANE_HEAD as u64 || *len % (1 << shape.align_log2) != 0 {
                return Err(InfoError::Field("lane_len"));
            }
        }
        Ok(Self { shape, lens })
    }
}

/// Where the next region goes: every lane's end so far, and the lane the
/// next stripe is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    shape: Shape,
    next: usize,
    ends: [u64; MAX_LANES],
}

/// Where a byte of a region is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct At {
    /// Its lane.
    pub lane: usize,
    /// Its offset in the lane's file.
    pub offset: u64,
    /// The bytes from it to the end of its stripe: how far a read or a
    /// write from it may go.
    pub left: u64,
}

/// Where a region's bytes are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    shape: Shape,
    first: usize,
    base: [u64; MAX_LANES],
    len: u64,
}

impl Cursor {
    /// Before the first region. `shape` must be in range
    /// ([`Shape::check`]).
    #[must_use]
    pub const fn new(shape: Shape) -> Self {
        Self {
            shape,
            next: 0,
            ends: [0; MAX_LANES],
        }
    }

    /// Places a region of `len` bytes after those before it.
    ///
    /// # Errors
    ///
    /// [`InfoError::Length`] if a lane would be longer than a file can be
    /// (the cursor is then as it was).
    pub fn place(&mut self, len: u64) -> Result<Placed, InfoError> {
        let n = self.shape.lanes();
        let placed = Placed {
            shape: self.shape,
            first: self.next,
            base: self.ends,
            len,
        };
        let stripe = 1u64 << self.shape.stripe_log2;
        let (whole, rest) = (len / stripe, len % stripe);
        let (each, more) = (whole / n as u64, (whole % n as u64) as usize);
        let mut ends = self.ends;
        for i in 0..n {
            // Lane `first + i` holds the region's stripes i, i + n, ...
            let end = &mut ends[(self.next + i) % n];
            let mut add = each
                .checked_add(u64::from(i < more))
                .and_then(|s| s.checked_mul(stripe))
                .ok_or(InfoError::Length)?;
            if i == more && rest > 0 {
                let align = 1u64 << self.shape.align_log2;
                add = add
                    .checked_add(rest.div_ceil(align) * align)
                    .ok_or(InfoError::Length)?;
            }
            *end = end.checked_add(add).ok_or(InfoError::Length)?;
            if *end > LANE_MAX - LANE_HEAD as u64 {
                return Err(InfoError::Length);
            }
        }
        self.ends = ends;
        self.next = (self.next + more + usize::from(rest > 0)) % n;
        Ok(placed)
    }

    /// Every lane's end so far, after its head.
    #[must_use]
    pub fn ends(&self) -> &[u64] {
        &self.ends[..self.shape.lanes()]
    }

    /// The section for the regions placed so far.
    #[must_use]
    pub const fn lanes(&self) -> Lanes {
        Lanes {
            shape: self.shape,
            lens: self.ends,
        }
    }

    /// Whether the regions placed so far fill `lanes` exactly.
    ///
    /// # Errors
    ///
    /// [`InfoError::Field`] if they do not.
    pub fn ends_as(&self, lanes: &Lanes) -> Result<(), InfoError> {
        if self.lanes() == *lanes {
            Ok(())
        } else {
            Err(InfoError::Field("lane_len"))
        }
    }
}

impl Placed {
    /// Where the region's byte `offset` is, `None` past its end.
    #[must_use]
    pub fn at(&self, offset: u64) -> Option<At> {
        if offset >= self.len {
            return None;
        }
        let n = self.shape.lanes() as u64;
        let stripe = 1u64 << self.shape.stripe_log2;
        let (i, into) = (offset / stripe, offset % stripe);
        let lane = ((self.first as u64 + i % n) % n) as usize;
        Some(At {
            lane,
            offset: LANE_HEAD as u64 + self.base[lane] + i / n * stripe + into,
            left: stripe - into,
        })
    }
}

/// The head of lane `lane` of an export of `shape`: [`LANE_HEAD`] bytes.
#[must_use]
pub fn encode_head(shape: &Shape, lane: u16) -> Vec<u8> {
    let mut out = vec![0u8; LANE_HEAD];
    out[..8].copy_from_slice(&LANE_MAGIC);
    out[8..10].copy_from_slice(&LANE_VERSION.to_le_bytes());
    out[10..12].copy_from_slice(&lane.to_le_bytes());
    out[12..14].copy_from_slice(&shape.count.to_le_bytes());
    out[16..32].copy_from_slice(&shape.id);
    let crc = crc32c(&out[..LANE_HEAD - 4]).to_le_bytes();
    out[LANE_HEAD - 4..].copy_from_slice(&crc);
    out
}

/// Checks that `bytes` are the head of lane `lane` of the export of
/// `shape`, bit for bit.
///
/// # Errors
///
/// [`InfoError::Truncated`] or [`InfoError::Length`] if they are not
/// [`LANE_HEAD`] bytes, [`InfoError::Magic`], [`InfoError::Checksum`],
/// [`InfoError::Version`] for a whole head of another version, and
/// [`InfoError::Field`] for one of another export (`export_id`), another
/// lane, another count, or with a byte set that must be zero.
pub fn check_head(bytes: &[u8], shape: &Shape, lane: u16) -> Result<(), InfoError> {
    if bytes.len() < LANE_HEAD {
        return Err(InfoError::Truncated);
    }
    if bytes.len() > LANE_HEAD {
        return Err(InfoError::Length);
    }
    if bytes[..8] != LANE_MAGIC {
        return Err(InfoError::Magic);
    }
    let (body, crc) = bytes.split_at(LANE_HEAD - 4);
    if crc32c(body).to_le_bytes() != *crc {
        return Err(InfoError::Checksum);
    }
    if bytes[8..10] != LANE_VERSION.to_le_bytes() {
        return Err(InfoError::Version);
    }
    if bytes[16..32] != shape.id {
        return Err(InfoError::Field("export_id"));
    }
    if bytes[10..12] != lane.to_le_bytes() {
        return Err(InfoError::Field("lane"));
    }
    if bytes[12..14] != shape.count.to_le_bytes() {
        return Err(InfoError::Field("lane_count"));
    }
    if body[14..16].iter().chain(&body[32..]).any(|&b| b != 0) {
        return Err(InfoError::Field("reserved"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    const S: u64 = 1 << STRIPE_LOG2;

    fn shape(count: u16) -> Shape {
        Shape {
            id: *b"an export's id..",
            count,
            stripe_log2: STRIPE_LOG2,
            align_log2: 12,
        }
    }

    /// Stream lengths around the block, the stripe and a round of stripes.
    fn lengths(n: u64) -> Vec<u64> {
        let mut v = vec![0, 1, 511, 4096, 4097, 0, S - 1, S, S + 1, 2 * S + 5];
        v.extend([n * S - 1, n * S, n * S + 1, (2 * n + 1) * S + 9, 3, 0]);
        v
    }

    /// The rule as the format states it, stripe by stripe, against the
    /// closed form: every byte's place, and the lanes' ends.
    #[test]
    fn test_places_follow_the_rule_stripe_by_stripe() {
        for count in 1..=MAX_LANES as u16 {
            let n = u64::from(count);
            let mut c = Cursor::new(shape(count));
            let (mut k, mut ends) = (0u64, vec![0u64; count as usize]);
            for len in lengths(n) {
                let placed = c.place(len).unwrap();
                let mut at = 0;
                while at < len {
                    let take = S.min(len - at);
                    let lane = (k % n) as usize;
                    for into in [0, take / 2, take - 1] {
                        let got = placed.at(at + into).unwrap();
                        assert_eq!(got.lane, lane);
                        assert_eq!(got.offset, LANE_HEAD as u64 + ends[lane] + into);
                        assert_eq!(got.left, S - into);
                    }
                    ends[lane] += take.div_ceil(4096) * 4096;
                    (k, at) = (k + 1, at + take);
                }
                assert_eq!(placed.at(len), None);
                assert_eq!(c.ends(), ends, "{count} lanes, {len} bytes");
            }
        }
    }

    #[test]
    fn test_a_lane_longer_than_a_file_is_refused_and_changes_nothing() {
        let mut c = Cursor::new(shape(1));
        let _first = c.place(5).unwrap();
        let before = c;
        for len in [u64::MAX, LANE_MAX, LANE_MAX - LANE_HEAD as u64 - 4095] {
            assert_eq!(c.place(len), Err(InfoError::Length), "{len}");
            assert_eq!(c, before);
        }
        assert!(c.place(LANE_MAX - LANE_HEAD as u64 - 8191).is_ok());
        // Sixteen lanes hold sixteen times as much, and no more.
        let mut c = Cursor::new(shape(16));
        assert!(c.place(u64::MAX / 4).is_ok());
        assert!(c.place(u64::MAX).is_ok());
    }

    #[test]
    fn test_each_shape_field_out_of_range_is_refused() {
        let bad = |f: &dyn Fn(&mut Shape)| {
            let mut s = shape(4);
            f(&mut s);
            s.check(12).err()
        };
        assert_eq!(bad(&|_| {}), None);
        assert_eq!(
            bad(&|s| s.id = [0; 16]),
            Some(InfoError::Field("export_id"))
        );
        for n in [0, 17, u16::MAX] {
            assert_eq!(bad(&|s| s.count = n), Some(InfoError::Field("lane_count")));
        }
        for n in [0, 15, 21, 64] {
            assert_eq!(
                bad(&|s| s.stripe_log2 = n),
                Some(InfoError::Field("stripe_log2"))
            );
        }
        // 11: in range, but under the source's block.
        for n in [0, 8, 11, 17, 64] {
            assert_eq!(
                bad(&|s| s.align_log2 = n),
                Some(InfoError::Field("align_log2"))
            );
        }
        for (stripe, align) in [(16, 16), (20, 12)] {
            assert_eq!(
                bad(&|s| (s.stripe_log2, s.align_log2) = (stripe, align)),
                None
            );
        }
    }

    #[test]
    fn test_a_lane_head_is_its_own_lane_s_bit_for_bit() {
        let s = shape(3);
        let head = encode_head(&s, 2);
        assert_eq!(head.len(), LANE_HEAD);
        assert_eq!(check_head(&head, &s, 2), Ok(()));
        // Every byte counts, padding too.
        for i in (0..64).chain([4096, LANE_HEAD - 5, LANE_HEAD - 4, LANE_HEAD - 1]) {
            let mut b = head.clone();
            b[i] ^= 1;
            assert!(check_head(&b, &s, 2).is_err(), "byte {i}");
        }
        assert_eq!(check_head(&head[1..], &s, 2), Err(InfoError::Truncated));
        let long = [head.as_slice(), &[0]].concat();
        assert_eq!(check_head(&long, &s, 2), Err(InfoError::Length));
        // Another lane, another export, another count: whole heads all.
        assert_eq!(check_head(&head, &s, 1), Err(InfoError::Field("lane")));
        let other = Shape { id: [1; 16], ..s };
        assert_eq!(
            check_head(&head, &other, 2),
            Err(InfoError::Field("export_id"))
        );
        assert_eq!(
            check_head(&head, &shape(4), 2),
            Err(InfoError::Field("lane_count"))
        );
    }

    /// A whole head of a newer version is told from a damaged one, and a
    /// reserved byte set is refused behind a good checksum.
    #[test]
    fn test_a_resealed_head_is_checked_field_by_field() {
        let s = shape(3);
        let edited = |i: usize| {
            let mut b = encode_head(&s, 0);
            b[i] = 2;
            let crc = crc32c(&b[..LANE_HEAD - 4]).to_le_bytes();
            b[LANE_HEAD - 4..].copy_from_slice(&crc);
            check_head(&b, &s, 0).err()
        };
        assert_eq!(edited(0), Some(InfoError::Magic));
        assert_eq!(edited(8), Some(InfoError::Version));
        for i in [14, 15, 32, 5000, LANE_HEAD - 5] {
            assert_eq!(edited(i), Some(InfoError::Field("reserved")), "byte {i}");
        }
    }
}
