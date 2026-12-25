//! `store.sio.source`: the stamp a copy leaves beside itself for a swap
//! (PLANNING R5.7; `docs/FORMAT.md`, Part IV).
//!
//! A swap replaces a store with a copy of it only if the store has not
//! changed since the copy was taken, and only with that copy as it was
//! made. The stamp records both sides:
//!
//! - the source: its container's file identity, its volume id, and its
//!   volume record as the copy read it: the winning slot's object
//!   generation, `meta_seq` and owner generation, whether its last close
//!   was clean, and the other slot's state (blank, valid with its
//!   generation, or damaged). Every writable open writes the record, so
//!   its winner's generation moves; and a writer's newer slot that later
//!   fails to read leaves the other slot in another state than the stamp
//!   says (a swap refuses a source whose other slot is damaged, now or at
//!   the copy);
//! - the copy: its volume id, and both its volume slots' object
//!   generations and its owner generation as the copy was left closed, so
//!   a copy opened for writing since is told apart;
//! - what the copy could not carry across (regions omitted, table pages
//!   lost or stale, regions copied in full, regions possibly superseded,
//!   shadow rollbacks), so a lossy copy never replaces its source unseen.
//!
//! ```text
//! offset len  field
//!      0   8  magic "SIOSTAMP"
//!      8   2  version (1)
//!     10   2  flags (bit 0: the source's last close was clean)
//!     12   1  the source's other volume slot: 0 blank, 1 valid, 2 damaged
//!     13   3  reserved, 0
//!     16  16  the copy's volume id
//!     32  16  the source's volume id
//!     48   8  the source volume record's meta_seq (0 for format 1)
//!     56   8  the source volume record's owner generation
//!     64   8  the source volume record's object generation (at least 1)
//!     72   8  the source's other slot's generation (0 unless valid)
//!     80   8  the copy volume record's object generation
//!     88   8  the copy's other volume slot's generation
//!     96   8  the copy volume record's owner generation (at least 1)
//!    104   8  the source container's file identity: volume
//!    112  16  the source container's file identity: file
//!    128   4  regions omitted
//!    132   4  table pages lost
//!    136   4  table pages stale
//!    140   4  regions copied in full
//!    144   4  regions possibly superseded
//!    148   4  shadow rollbacks carried
//!    152  36  reserved, 0
//!    188   4  CRC-32C of bytes 0 to 187
//! ```
//!
//! Integers are little-endian. The magic and the version are read first
//! (a foreign file, or another version of whatever length, is told apart),
//! then the length (exactly [`LEN`] bytes), then the CRC before any other
//! field. Then (in no promised order among them): every reserved byte and
//! unknown flag must be zero, the clean flag set only with a non-zero
//! `meta_seq` (format 2), the two volume ids different and the copy's
//! non-zero, the source's generation at least 1, a valid other slot's at
//! least 1 and below it, a blank other slot only opposite a winner of
//! generation 1, the copy's other slot's generation at least 1 and below
//! its winner's, and the copy's owner generation at least 1. So a decoded
//! stamp has one encoding.

use core::fmt;

use crate::codec::{Reader, Writer};
use crate::crc32c::crc32c;

/// The stamp file's name, in the copy's directory.
pub const FILE_NAME: &str = "store.sio.source";
/// The record's first bytes.
pub const MAGIC: [u8; 8] = *b"SIOSTAMP";
/// The record's version this crate writes and reads.
pub const VERSION: u16 = 1;
/// The record's length.
pub const LEN: usize = 192;
/// Flag: the source's last close was clean.
const FLAG_CLEAN: u16 = 1;
/// Where the CRC is (it covers every byte before it).
const CRC_AT: usize = LEN - 4;
/// Where the reserved tail starts.
const TAIL_AT: usize = 152;

/// Why a stamp was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampError {
    /// Shorter than its magic and version, or (in this version) not
    /// [`LEN`] bytes long.
    Length,
    /// Not a stamp (the magic).
    Magic,
    /// A version this crate does not read.
    Version,
    /// The CRC-32C does not match.
    Checksum,
    /// A field out of its range, an unknown flag or a reserved byte not
    /// zero (the field named).
    Field(&'static str),
}

impl fmt::Display for StampError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length => f.write_str("source stamp of the wrong length"),
            Self::Magic => f.write_str("not a source stamp"),
            Self::Version => f.write_str("unsupported source stamp version"),
            Self::Checksum => f.write_str("source stamp checksum mismatch"),
            Self::Field(name) => write!(f, "source stamp field out of range: {name}"),
        }
    }
}

impl std::error::Error for StampError {}

/// The volume record's other slot (the one that is not the winner), as
/// the copy read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtherSlot {
    /// Never written: slot B all zero opposite a winner of generation 1,
    /// the one blank slot that is not damage (`docs/FORMAT.md` section
    /// 14). Any other blank slot is [`Self::Damaged`].
    Blank,
    /// Valid, with its object generation (below the winner's).
    Valid {
        /// Its object generation.
        generation: u64,
    },
    /// Neither never written nor valid (unreadable, torn, an in-flight
    /// write, or damaged): a swap refuses the source, since a writer's
    /// slot that failed to read would look the same.
    Damaged,
}

/// What a copy could not carry across: each count is zero for a copy of
/// every region of a source with nothing uncertain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Losses {
    /// Regions left out (unavailable, or of a kind the copy cannot make).
    pub omitted: u32,
    /// Table pages lost (their regions not copied).
    pub lost_pages: u32,
    /// Table pages stale (their regions copied as found).
    pub stale_pages: u32,
    /// Regions of a stale page, copied in full.
    pub full_copies: u32,
    /// Regions that may hold another region's bytes.
    pub superseded: u32,
    /// Shadow rollbacks carried (none before shadow paging).
    pub shadow_rollbacks: u32,
}

impl Losses {
    /// Whether the copy lost nothing (every count zero).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A source stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceStamp {
    /// The copy's own volume id.
    pub copy_volume: [u8; 16],
    /// The copy volume record's winning slot's object generation as the
    /// copy was left closed.
    pub copy_generation: u64,
    /// The copy's other volume slot's object generation (valid, below
    /// [`Self::copy_generation`]: a copy left closed cleanly has both
    /// slots written).
    pub copy_other_generation: u64,
    /// The copy volume record's owner generation (the payload's field) as
    /// the copy was left closed (at least 1).
    pub copy_owner_generation: u64,
    /// The source's volume id.
    pub source_volume: [u8; 16],
    /// The source container's file identity: the volume or device it is
    /// on. Compared, never interpreted.
    pub source_file_volume: u64,
    /// The source container's file identity: the file on that volume.
    pub source_file_id: u128,
    /// Whether the source's last close was clean (false for a format-1
    /// source, which records none).
    pub source_clean: bool,
    /// The source volume record's `meta_seq`: the winning slot's header
    /// field (0 for a format-1 source).
    pub source_meta_seq: u64,
    /// The source volume record's owner generation: the payload's field
    /// (compared only: any value).
    pub source_owner_generation: u64,
    /// The source volume record's winning slot's object generation (at
    /// least 1).
    pub source_generation: u64,
    /// The source volume record's other slot.
    pub source_other: OtherSlot,
    /// What the copy could not carry across.
    pub losses: Losses,
}

impl SourceStamp {
    /// Encodes the stamp.
    ///
    /// # Errors
    ///
    /// [`StampError::Field`] for a stamp [`decode`] would refuse: one is
    /// never written.
    pub fn encode(&self) -> Result<[u8; LEN], StampError> {
        self.check()?;
        let (state, other) = match self.source_other {
            OtherSlot::Blank => (0u8, 0u64),
            OtherSlot::Valid { generation } => (1, generation),
            OtherSlot::Damaged => (2, 0),
        };
        let mut out = [0u8; LEN];
        let mut w = Writer::new(&mut out);
        // The buffer holds exactly `LEN` bytes: no write can overflow.
        let wrote = (|| {
            w.bytes(&MAGIC)?;
            w.u16(VERSION)?;
            w.u16(if self.source_clean { FLAG_CLEAN } else { 0 })?;
            w.u8(state)?;
            w.zeros(3)?;
            w.bytes(&self.copy_volume)?;
            w.bytes(&self.source_volume)?;
            for n in [
                self.source_meta_seq,
                self.source_owner_generation,
                self.source_generation,
                other,
                self.copy_generation,
                self.copy_other_generation,
                self.copy_owner_generation,
                self.source_file_volume,
            ] {
                w.u64(n)?;
            }
            w.bytes(&self.source_file_id.to_le_bytes())?;
            let l = &self.losses;
            for n in [
                l.omitted,
                l.lost_pages,
                l.stale_pages,
                l.full_copies,
                l.superseded,
                l.shadow_rollbacks,
            ] {
                w.u32(n)?;
            }
            w.zeros(CRC_AT - TAIL_AT)
        })();
        debug_assert!(wrote.is_ok());
        let crc = crc32c(&out[..CRC_AT]);
        out[CRC_AT..].copy_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    /// The field rules every stamp meets.
    fn check(&self) -> Result<(), StampError> {
        if self.copy_volume == [0; 16] {
            return Err(StampError::Field("copy_volume"));
        }
        // The source's volume id is compared only (an open does not refuse
        // a zero one), but it is never the copy's.
        if self.source_volume == self.copy_volume {
            return Err(StampError::Field("source_volume"));
        }
        // A format-1 source (`meta_seq` 0) records no clean close.
        if self.source_meta_seq == 0 && self.source_clean {
            return Err(StampError::Field("flags"));
        }
        if self.source_generation == 0 {
            return Err(StampError::Field("source_generation"));
        }
        match self.source_other {
            OtherSlot::Valid { generation } => {
                if generation == 0 || generation >= self.source_generation {
                    return Err(StampError::Field("source_other_generation"));
                }
            }
            OtherSlot::Blank => {
                if self.source_generation != 1 {
                    return Err(StampError::Field("source_other_state"));
                }
            }
            OtherSlot::Damaged => {}
        }
        if self.copy_other_generation == 0 || self.copy_other_generation >= self.copy_generation {
            return Err(StampError::Field("copy_other_generation"));
        }
        if self.copy_owner_generation == 0 {
            return Err(StampError::Field("copy_owner_generation"));
        }
        Ok(())
    }
}

/// Decodes a stamp.
///
/// # Errors
///
/// [`StampError::Length`] (shorter than its magic and version), then
/// [`StampError::Magic`], [`StampError::Version`], [`StampError::Length`]
/// (not [`LEN`] bytes), [`StampError::Checksum`] and
/// [`StampError::Field`], in that order.
pub fn decode(bytes: &[u8]) -> Result<SourceStamp, StampError> {
    if bytes.len() < 10 {
        return Err(StampError::Length);
    }
    if bytes[..8] != MAGIC {
        return Err(StampError::Magic);
    }
    if u16::from_le_bytes([bytes[8], bytes[9]]) != VERSION {
        return Err(StampError::Version);
    }
    if bytes.len() != LEN {
        return Err(StampError::Length);
    }
    let crc = u32::from_le_bytes([
        bytes[CRC_AT],
        bytes[CRC_AT + 1],
        bytes[CRC_AT + 2],
        bytes[CRC_AT + 3],
    ]);
    if crc32c(&bytes[..CRC_AT]) != crc {
        return Err(StampError::Checksum);
    }
    // The reads below take exactly bytes 10 to `CRC_AT`, whose length is
    // checked above: none can run short.
    let short = |_| StampError::Length;
    let mut r = Reader::new(&bytes[10..CRC_AT]);
    let flags = r.u16().map_err(short)?;
    if flags & !FLAG_CLEAN != 0 {
        return Err(StampError::Field("flags"));
    }
    let state = r.u8().map_err(short)?;
    if r.array::<3>().map_err(short)? != [0; 3] {
        return Err(StampError::Field("reserved"));
    }
    let copy_volume = r.array::<16>().map_err(short)?;
    let source_volume = r.array::<16>().map_err(short)?;
    let mut g = [0u64; 8];
    for v in &mut g {
        *v = r.u64().map_err(short)?;
    }
    let source_file_id = u128::from_le_bytes(r.array::<16>().map_err(short)?);
    let mut n = [0u32; 6];
    for v in &mut n {
        *v = r.u32().map_err(short)?;
    }
    let tail = r.bytes(CRC_AT - TAIL_AT).map_err(short)?;
    debug_assert_eq!(r.remaining(), 0);
    if tail.iter().any(|&b| b != 0) {
        return Err(StampError::Field("reserved"));
    }
    let source_other = match (state, g[3]) {
        (0, 0) => OtherSlot::Blank,
        (1, generation) => OtherSlot::Valid { generation },
        (2, 0) => OtherSlot::Damaged,
        (0 | 2, _) => return Err(StampError::Field("source_other_generation")),
        _ => return Err(StampError::Field("source_other_state")),
    };
    let stamp = SourceStamp {
        copy_volume,
        copy_generation: g[4],
        copy_other_generation: g[5],
        copy_owner_generation: g[6],
        source_volume,
        source_file_volume: g[7],
        source_file_id,
        source_clean: flags & FLAG_CLEAN != 0,
        source_meta_seq: g[0],
        source_owner_generation: g[1],
        source_generation: g[2],
        source_other,
        losses: Losses {
            omitted: n[0],
            lost_pages: n[1],
            stale_pages: n[2],
            full_copies: n[3],
            superseded: n[4],
            shadow_rollbacks: n[5],
        },
    };
    stamp.check()?;
    Ok(stamp)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn stamp() -> SourceStamp {
        SourceStamp {
            copy_volume: [7; 16],
            copy_generation: 3,
            copy_other_generation: 2,
            copy_owner_generation: 2,
            source_volume: [9; 16],
            source_file_volume: 0xA1A2_A3A4_A5A6_A7A8,
            source_file_id: 0xB1B2_B3B4_B5B6_B7B8_B9BA_BBBC_BDBE_BFC0,
            source_clean: true,
            source_meta_seq: 41,
            source_owner_generation: 6,
            source_generation: 12,
            source_other: OtherSlot::Valid { generation: 11 },
            losses: Losses::default(),
        }
    }

    /// `bytes` with its CRC taken again (so a field rule, not the CRC, is
    /// what refuses it).
    fn sealed(mut bytes: [u8; LEN]) -> [u8; LEN] {
        let crc = crc32c(&bytes[..CRC_AT]);
        bytes[CRC_AT..].copy_from_slice(&crc.to_le_bytes());
        bytes
    }

    #[test]
    fn test_a_stamp_round_trips_and_its_layout_is_the_documented_one() {
        let mut s = stamp();
        s.losses = Losses {
            omitted: 1,
            lost_pages: 2,
            stale_pages: 3,
            full_copies: 4,
            superseded: 5,
            shadow_rollbacks: 6,
        };
        let b = s.encode().unwrap();
        assert_eq!(decode(&b).unwrap(), s);
        assert_eq!(&b[..8], b"SIOSTAMP");
        assert_eq!(&b[8..16], &[1, 0, 1, 0, 1, 0, 0, 0]);
        assert_eq!(&b[16..32], &[7; 16]);
        assert_eq!(&b[32..48], &[9; 16]);
        let words = [
            (48, 41u64),
            (56, 6),
            (64, 12),
            (72, 11),
            (80, 3),
            (88, 2),
            (96, 2),
            (104, 0xA1A2_A3A4_A5A6_A7A8),
        ];
        for (at, v) in words {
            assert_eq!(&b[at..at + 8], &v.to_le_bytes(), "offset {at}");
        }
        assert_eq!(&b[112..128], &s.source_file_id.to_le_bytes());
        for (i, n) in (1u32..=6).enumerate() {
            assert_eq!(&b[128 + 4 * i..132 + 4 * i], &n.to_le_bytes());
        }
        assert!(b[TAIL_AT..CRC_AT].iter().all(|&x| x == 0));
        assert_eq!(&b[CRC_AT..], &crc32c(&b[..CRC_AT]).to_le_bytes());
        // Unclean, and the other slot's two other states.
        for (other, state) in [(OtherSlot::Blank, 0u8), (OtherSlot::Damaged, 2)] {
            let mut t = stamp();
            t.source_clean = false;
            t.source_generation = 1;
            t.source_other = other;
            let b = t.encode().unwrap();
            assert_eq!(&b[10..13], &[0, 0, state]);
            assert_eq!(&b[72..80], &[0; 8]);
            assert_eq!(decode(&b).unwrap(), t);
        }
    }

    #[test]
    fn test_only_a_copy_with_no_losses_has_none() {
        assert!(Losses::default().is_empty());
        let set: [fn(&mut Losses); 6] = [
            |l| l.omitted = 1,
            |l| l.lost_pages = 1,
            |l| l.stale_pages = 1,
            |l| l.full_copies = 1,
            |l| l.superseded = 1,
            |l| l.shadow_rollbacks = 1,
        ];
        for (i, f) in set.into_iter().enumerate() {
            let mut l = Losses::default();
            f(&mut l);
            assert!(!l.is_empty(), "count {i}");
        }
    }

    #[test]
    fn test_every_flipped_bit_and_every_wrong_length_is_refused() {
        let b = stamp().encode().unwrap();
        for i in 0..LEN * 8 {
            let mut x = b;
            x[i / 8] ^= 1 << (i % 8);
            assert!(decode(&x).is_err(), "bit {i}");
        }
        for len in [0, 1, 9, 10, LEN - 1, LEN + 1, 2 * LEN] {
            let mut v = b.to_vec();
            v.resize(len, 0);
            assert_eq!(decode(&v), Err(StampError::Length), "{len}");
        }
    }

    #[test]
    fn test_the_magic_version_length_and_crc_are_checked_in_order() {
        let b = stamp().encode().unwrap();
        let mut x = b;
        x[0] = b'X';
        x[8] = 2;
        assert_eq!(decode(&x), Err(StampError::Magic));
        assert_eq!(decode(&x[..10]), Err(StampError::Magic));
        let mut x = b;
        x[8] = 2;
        assert_eq!(decode(&x), Err(StampError::Version));
        assert_eq!(decode(&sealed(x)), Err(StampError::Version));
        // Another version is told apart whatever its length.
        assert_eq!(decode(&x[..10]), Err(StampError::Version));
        let mut v = x.to_vec();
        v.resize(LEN + 64, 0);
        assert_eq!(decode(&v), Err(StampError::Version));
        // The CRC before any field: a field that is out of range, unsealed.
        let mut x = b;
        x[13] = 1;
        assert_eq!(decode(&x), Err(StampError::Checksum));
        let mut x = b;
        x[50] ^= 1;
        assert_eq!(decode(&x), Err(StampError::Checksum));
    }

    #[test]
    fn test_a_field_out_of_range_is_refused_after_the_crc() {
        let b = stamp().encode().unwrap();
        let cases: [(usize, u8, &str); 7] = [
            (10, 2, "flags"),
            (11, 0x80, "flags"),
            (12, 3, "source_other_state"),
            (13, 1, "reserved"),
            (15, 1, "reserved"),
            (TAIL_AT, 1, "reserved"),
            (CRC_AT - 1, 1, "reserved"),
        ];
        for (at, v, name) in cases {
            let mut x = b;
            x[at] |= v;
            assert_eq!(
                decode(&sealed(x)),
                Err(StampError::Field(name)),
                "byte {at}"
            );
        }
        let mut x = b;
        x[12] = 0xFF;
        let got = decode(&sealed(x));
        assert_eq!(got, Err(StampError::Field("source_other_state")));
        let fill: [(usize, usize, u8, &str); 11] = [
            (16, 32, 0, "copy_volume"),
            (32, 48, 7, "source_volume"),
            // A clean close recorded for a format-1 source (meta_seq 0).
            (48, 56, 0, "flags"),
            (64, 72, 0, "source_generation"),
            (96, 104, 0, "copy_owner_generation"),
            // A valid other slot at 0, at the winner's generation, above it.
            (72, 80, 0, "source_other_generation"),
            (72, 73, 12, "source_other_generation"),
            (72, 73, 13, "source_other_generation"),
            // The copy's other slot the same.
            (88, 96, 0, "copy_other_generation"),
            (88, 89, 3, "copy_other_generation"),
            (88, 89, 4, "copy_other_generation"),
        ];
        for (from, to, v, name) in fill {
            let mut x = b;
            x[from..to].fill(v);
            assert_eq!(
                decode(&sealed(x)),
                Err(StampError::Field(name)),
                "{name} {v}"
            );
        }
        // A blank or damaged other slot with a generation.
        for state in [0u8, 2] {
            let mut x = b;
            x[12] = state;
            let got = decode(&sealed(x));
            assert_eq!(
                got,
                Err(StampError::Field("source_other_generation")),
                "{state}"
            );
        }
        // A blank other slot opposite a winner above generation 1 is damage,
        // not a slot never written.
        let mut x = b;
        x[12] = 0;
        x[72..80].fill(0);
        let got = decode(&sealed(x));
        assert_eq!(got, Err(StampError::Field("source_other_state")));
        // The source's owner generation and volume id are compared only: 0
        // decodes.
        let mut x = b;
        x[56..64].fill(0);
        x[32..48].fill(0);
        let got = decode(&sealed(x)).unwrap();
        assert_eq!(
            (got.source_owner_generation, got.source_volume),
            (0, [0; 16])
        );
    }

    #[test]
    fn test_a_stamp_decode_would_refuse_is_never_encoded() {
        let bad: [fn(&mut SourceStamp); 11] = [
            |s| s.copy_volume = [0; 16],
            |s| s.source_volume = s.copy_volume,
            |s| s.source_meta_seq = 0,
            |s| s.source_other = OtherSlot::Blank,
            |s| {
                s.source_generation = 0;
                s.source_other = OtherSlot::Blank;
            },
            |s| s.source_other = OtherSlot::Valid { generation: 0 },
            |s| s.source_other = OtherSlot::Valid { generation: 12 },
            |s| s.copy_other_generation = 0,
            |s| s.copy_other_generation = s.copy_generation,
            |s| s.copy_owner_generation = 0,
            |s| s.copy_generation = 0,
        ];
        for (i, f) in bad.into_iter().enumerate() {
            let mut s = stamp();
            f(&mut s);
            assert!(matches!(s.encode(), Err(StampError::Field(_))), "case {i}");
        }
        // A format-1 source (meta_seq 0, never clean), a blank other slot at
        // generation 1, a zero owner generation and file identity: stamps.
        let mut s = stamp();
        s.source_meta_seq = 0;
        s.source_clean = false;
        s.source_generation = 1;
        s.source_other = OtherSlot::Blank;
        s.source_owner_generation = 0;
        s.source_file_volume = 0;
        s.source_file_id = 0;
        assert_eq!(decode(&s.encode().unwrap()).unwrap(), s);
    }

    /// The fuzz seeds (written by `fuzz/seeds.py` from FORMAT.md's layout,
    /// independently of this encoder) decode and encode back exactly. In
    /// the repository they must be there; a packaged crate has no fuzz
    /// directory.
    #[test]
    fn test_the_fuzz_seeds_are_valid_stamps() {
        let fuzz = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fuzz");
        if !std::path::Path::new(fuzz).join("seeds.py").exists() {
            return;
        }
        for seed in ["whole", "lossy", "format1", "damaged"] {
            let path = format!("{fuzz}/corpus/source_stamp/{seed}");
            let b = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
            let s = decode(&b).unwrap_or_else(|e| panic!("{seed}: {e}"));
            assert_eq!(&s.encode().unwrap()[..], &b[..], "{seed}");
        }
        let whole = std::fs::read(format!("{fuzz}/corpus/source_stamp/whole")).unwrap();
        assert_eq!(decode(&whole).unwrap(), stamp());
    }
}
