//! The format-2 open's check of one shadow region (kind 4,
//! `docs/FORMAT.md` section 22): its header pair weighed by the section
//! 22 judge, never the pair rule; on a verdict that serves it, the live
//! state ([`ShadowState`]) the region keeps.
//!
//! A layer-1 module beside `open2`, which reads the header pairs and calls
//! [`check_shadow`] for each shadow entry. Nothing here writes.

use std::collections::BTreeMap;
use std::sync::Mutex;

use store_io_core::error::{Error, ErrorContext, NotWrittenCause};
use store_io_format::shadow::{
    EntryView, Fault, Invalid, NoRoot, Rollback, RootVerdict, Side, SlotInput, decode_root,
    decode_shadow_header, prepare,
};
use store_io_format::slot::SlotStatus;
use store_io_platform::Queue;

use crate::exec::Lane;
use crate::footprint::Extent;
use crate::shadow_state::{Inner, ShadowState, SlotNow, TreeCache};
use crate::slots::{OneSlot, read_range};
use crate::store::{Unavailable, corrupt};

/// What the open found for one shadow region.
pub(crate) struct ShadowChecked {
    /// Its footprint (header blocks and data area), or why it is
    /// unavailable.
    pub(crate) outcome: Result<Vec<Extent>, Unavailable>,
    /// The data area each verified slot's header names, decoded by the
    /// header alone (`None` when neither decodes: the whole span then):
    /// what its writes may have touched (spec §9 step 4).
    pub(crate) written: Option<Vec<Extent>>,
    /// The region generation, when the region is served.
    pub(crate) region_generation: Option<u64>,
    /// A slot shows a `ro_compat_flags` bit this version does not know:
    /// the region is read-only for good (section 22).
    pub(crate) foreign: bool,
    /// The state the region keeps, when served.
    pub(crate) state: Option<ShadowState>,
    /// The root served's version, when served.
    pub(crate) version: Option<u64>,
    /// The rollback reported, when served from an older root.
    pub(crate) rollback: Option<Rollback>,
}

impl ShadowChecked {
    fn unavailable(reason: Unavailable, written: Option<Vec<Extent>>) -> Self {
        Self {
            outcome: Err(reason),
            written,
            region_generation: None,
            foreign: false,
            state: None,
            version: None,
            rollback: None,
        }
    }
}

/// One slot as read, as the judge takes it (a unit-tested table): a
/// damaged payload whose header can still be read names its writer;
/// one whose header cannot is unreadable.
pub(crate) fn slot_input(s: &OneSlot) -> SlotInput<'_> {
    match s.status {
        SlotStatus::Valid(info) => match s.payload.as_deref() {
            Some(payload) => SlotInput::Valid {
                generation: info.generation,
                owner: info.owner_generation,
                payload,
            },
            // A valid slot is always read with its payload.
            None => SlotInput::Unreadable,
        },
        SlotStatus::BadPayloadCrc => match s.writer {
            Some(w) => SlotInput::Damaged {
                generation: w.generation,
                owner: w.owner_generation,
            },
            None => SlotInput::Unreadable,
        },
        SlotStatus::Blank => SlotInput::Blank,
        SlotStatus::UnsupportedVersion { .. } | SlotStatus::Incompatible { .. } => {
            SlotInput::Refused
        }
        _ => SlotInput::Unreadable,
    }
}

/// The region's reason when it has no root.
pub(crate) fn reason_of(why: NoRoot) -> Unavailable {
    match why {
        NoRoot::Refused | NoRoot::Fork | NoRoot::Unreadable | NoRoot::Damaged => {
            Unavailable::HeaderUnreadable
        }
        NoRoot::Invalid(Invalid::Released) => Unavailable::HeaderReleased,
        NoRoot::Invalid(Invalid::Mismatch) => Unavailable::HeaderMismatch,
        NoRoot::Invalid(Invalid::Extents) => Unavailable::ExtentsInvalid,
        NoRoot::Invalid(Invalid::Undecodable) | NoRoot::Disagree => Unavailable::HeaderInvalid,
    }
}

/// Whether a slot shows no `ro_compat_flags` bit this version does not
/// know (none is defined), in a header that passes checks 1 to 12 of
/// section 5; a header that cannot be read shows none.
fn writable(s: &OneSlot) -> bool {
    match s.status {
        SlotStatus::Valid(info) => info.writable(),
        _ => s.writer.is_none_or(|w| w.ro_compat_flags == 0),
    }
}

/// The data area a verified slot's header names, decoded by the header
/// alone.
fn named_extent(s: &OneSlot, log2_block: u8) -> Option<Extent> {
    match (s.status, s.payload.as_deref()) {
        (SlotStatus::Valid(_), Some(payload)) => decode_shadow_header(payload, log2_block)
            .ok()
            .map(|h| h.extent),
        _ => None,
    }
}

/// A vector of `len` zeros, or a pool error when the memory cannot be had
/// (the open fails: a verdict never depends on memory, D-203 Q6).
fn zeroed<T: Copy + Default>(len: usize) -> Result<Vec<T>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| Error::NotWritten {
        cause: NotWrittenCause::PoolExhausted,
        ctx: ErrorContext::default(),
    })?;
    v.resize(len, T::default());
    Ok(v)
}

/// Where the open reads a shadow region's pages from.
pub(crate) struct Reader<'a, Q: Queue> {
    pub(crate) lane: &'a mut Lane<Q>,
    pub(crate) file: &'a Q::File,
    pub(crate) pool: &'a store_io_buf::BufPool,
}

/// The region's table entry, as each slot is checked against it, and the
/// container around it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Place {
    /// The entry on its table page, in a container whose table ends where
    /// it does now (`ShadowEntry::view`).
    pub(crate) view: EntryView,
    pub(crate) log2_block: u8,
    pub(crate) container_len: u64,
    /// It reaches past the file's end (its only fault).
    pub(crate) short: bool,
}

/// Checks one shadow region (section 22): its two header slots as read
/// (`slots`, each failed read retried once), then, unless a slot decides
/// it or it is cut short, every page each decoded root reaches, through
/// `rd`. `last_writer` is the volume record's owner generation as the
/// open found it, when the store was not closed cleanly.
///
/// # Errors
///
/// `Io` for a page read failing other than as damage (a transient fault
/// never makes a slot damaged), `NotWritten(PoolExhausted)` when the
/// bitmaps or page buffers cannot be had, `Corruption(Metadata)` for an
/// engine fault (a buffer the judge refuses).
pub(crate) fn check_shadow<Q: Queue>(
    rd: &mut Reader<'_, Q>,
    slots: &[OneSlot; 2],
    at: &Place,
    last_writer: Option<u64>,
) -> Result<ShadowChecked, Error> {
    let log2 = at.log2_block;
    let block = 1u64 << log2;
    let mut named: Vec<Extent> = slots.iter().filter_map(|s| named_extent(s, log2)).collect();
    named.dedup();
    let written = (!named.is_empty()).then_some(named);
    let prepared = prepare(slot_input(&slots[0]), slot_input(&slots[1]), &at.view, log2);
    if at.short {
        // Prepared for what it may have written only: no walk, no
        // allocation, no rollback.
        return Ok(ShadowChecked::unavailable(
            Unavailable::ContainerShort {
                needed: at.view.span.1,
                actual: at.container_len,
            },
            written,
        ));
    }
    if let Some(why) = prepared.decided() {
        return Ok(ShadowChecked::unavailable(reason_of(why), written));
    }
    let words = prepared.bitmap_words();
    let ps = prepared.page_size();
    // A decoded root's N pages of `page_size` fill its extent, which lies
    // inside the span, inside the file: the bitmaps are bounded by the
    // file's length.
    debug_assert!(
        (words as u64).saturating_mul(8) <= at.container_len / (8 * block) + 8,
        "bitmaps of {words} words for a file of {} bytes",
        at.container_len
    );
    let mut seen_a: Vec<u64> = zeroed(words)?;
    let mut seen_b: Vec<u64> = zeroed(words)?;
    let mut dir_buf: Vec<u8> = zeroed(ps)?;
    let mut map_buf: Vec<u8> = zeroed(ps)?;
    let mut stashed: Option<Error> = None;
    let judged = {
        let Reader { lane, file, pool } = rd;
        let read = |offset: u64, buf: &mut [u8]| -> bool {
            if stashed.is_some() {
                return false;
            }
            match read_range(lane, file, pool, offset, buf) {
                Ok(read) => read,
                Err(err) => {
                    stashed = Some(err);
                    false
                }
            }
        };
        prepared.judge(
            last_writer,
            &mut dir_buf,
            &mut map_buf,
            &mut seen_a,
            &mut seen_b,
            read,
        )
    };
    if let Some(err) = stashed {
        return Err(err);
    }
    let judged = match judged {
        Ok(j) => j,
        Err(err) => {
            debug_assert!(
                err.fault != Fault::Buffer,
                "the judge refused buffers sized as it asked: {err}"
            );
            return Err(corrupt());
        }
    };
    let (side, rollback) = match judged.verdict {
        RootVerdict::Use { side, rollback } => (side, rollback),
        RootVerdict::Unavailable(why) => {
            return Ok(ShadowChecked::unavailable(reason_of(why), written));
        }
    };
    let used = match side {
        Side::A => 0,
        Side::B => 1,
    };
    // The usable slots, decoded again (the judge keeps no borrow): each
    // usable slot's payload decoded before.
    let mut now = Vec::with_capacity(2);
    let mut fixed = None;
    for (i, s) in slots.iter().enumerate() {
        let usable = judged.reach[i].is_some();
        let slot = match (usable, s.status, s.payload.as_deref()) {
            (true, SlotStatus::Valid(info), Some(payload)) => {
                let h = decode_shadow_header(payload, log2).map_err(|_| corrupt())?;
                let root = decode_root(h.root, log2, h.extent.1).map_err(|_| corrupt())?;
                if i == used {
                    fixed = Some((
                        root.geometry(),
                        h.extent,
                        h.region_generation,
                        h.fill,
                        h.fill_key,
                        h.compat_flags,
                    ));
                }
                SlotNow::Usable {
                    version: root.version(),
                    generation: info.generation,
                    twin: root.twin(),
                    header_crc: info.header_crc32c,
                    compat: info.compat_flags,
                    writable: info.writable(),
                    root: h.root.to_vec(),
                }
            }
            (true, _, _) => return Err(corrupt()),
            (false, SlotStatus::Valid(info), _) => SlotNow::Other {
                generation: Some(info.generation),
                writable: info.writable(),
            },
            (false, _, _) => SlotNow::Other {
                generation: s.writer.map(|w| w.generation),
                writable: writable(s),
            },
        };
        now.push(slot);
    }
    let (geometry, extent, region_generation, fill, fill_key, header_compat) =
        fixed.ok_or_else(corrupt)?;
    let version = now[used].version().ok_or_else(corrupt)?;
    let foreign = !slots.iter().all(writable);
    // Free: what neither root reaches, within the N pages.
    let physical = geometry.physical();
    let n_words = (physical as usize).div_ceil(64);
    let mut free: Vec<u64> = zeroed(n_words)?;
    for (w, f) in free.iter_mut().enumerate() {
        let taken = seen_a.get(w).copied().unwrap_or(0) | seen_b.get(w).copied().unwrap_or(0);
        *f = !taken;
    }
    let tail = physical % 64;
    if tail != 0 {
        if let Some(last) = free.last_mut() {
            *last &= (1u64 << tail) - 1;
        }
    }
    // Pages the older usable root reaches and the root used does not were
    // retired by the commit at the root used's version.
    let mut retired = BTreeMap::new();
    let other = 1 - used;
    if let (Some(v_other), Some(_)) = (now[other].version(), judged.reach[other]) {
        if v_other < version {
            let (old, new) = if other == 0 {
                (&seen_a, &seen_b)
            } else {
                (&seen_b, &seen_a)
            };
            // Counted first and reserved as one, so a large list fails the
            // open (`PoolExhausted`) rather than aborting it (D-203 Q6).
            let count: usize = old
                .iter()
                .zip(new.iter())
                .take(n_words)
                .map(|(&o, &n)| (o & !n).count_ones() as usize)
                .sum();
            let mut pages: Vec<u32> = Vec::new();
            pages
                .try_reserve_exact(count)
                .map_err(|_| Error::NotWritten {
                    cause: NotWrittenCause::PoolExhausted,
                    ctx: ErrorContext::default(),
                })?;
            for (w, (&o, &n)) in old.iter().zip(new.iter()).enumerate().take(n_words) {
                let mut only = o & !n;
                while only != 0 {
                    let bit = only.trailing_zeros();
                    pages.push((w as u32) * 64 + bit);
                    only &= only - 1;
                }
            }
            if !pages.is_empty() {
                let _none = retired.insert(version, pages);
            }
        }
    }
    let slots_now: [SlotNow; 2] = match <[SlotNow; 2]>::try_from(now) {
        Ok(s) => s,
        Err(_) => return Err(corrupt()),
    };
    let inner =
        Inner::new(slots_now, side, rollback, physical, free, retired).ok_or_else(corrupt)?;
    let footprint = {
        let [header_a, header_b] = at.view.headers;
        let mut f = vec![(header_a, block), (header_b, block), extent];
        f.sort_unstable();
        f
    };
    Ok(ShadowChecked {
        outcome: Ok(footprint),
        written,
        region_generation: Some(region_generation),
        foreign,
        state: Some(ShadowState {
            inner: Mutex::new(inner),
            geometry,
            extent,
            region_generation,
            fill,
            fill_key,
            header_compat,
            cache: Mutex::new(TreeCache::new(geometry.page_size())),
            span: at.view.span,
            last_writer,
        }),
        version: Some(version),
        rollback,
    })
}

#[cfg(all(test, not(loom)))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use store_io_format::crc32c::crc32c;
    use store_io_format::slot::{
        Expect, FORMAT_2, SlotFields, SlotIndex, encode, header_facts, header_writer, validate,
    };

    /// A region header slot as read: written with `generation`, `owner`
    /// and `ro_compat_flags` `ro`, its payload damaged when `damage`.
    fn read(generation: u64, owner: u64, ro: u32, damage: bool) -> OneSlot {
        let e = Expect {
            volume_uuid: [1; 16],
            object_id: 9,
            slot_offset: 4096,
            slot_index: SlotIndex::A,
            log2_slot_size: 12,
            format_major: FORMAT_2,
            numbered: false,
        };
        let mut b = vec![0u8; 4096];
        let _crc = encode(
            &mut b,
            &SlotFields {
                volume_uuid: [1; 16],
                object_id: 9,
                generation,
                owner_generation: owner,
                slot_offset: 4096,
                slot_index: SlotIndex::A,
                log2_slot_size: 12,
                prev_header_crc32c: 0,
                format_major: FORMAT_2,
                meta_seq: 0,
                compat_flags: 0,
            },
            b"payload",
        )
        .unwrap();
        if ro != 0 {
            b[20..24].copy_from_slice(&ro.to_le_bytes());
            b[8..12].fill(0);
            let crc = crc32c(&b[..128]);
            b[8..12].copy_from_slice(&crc.to_le_bytes());
        }
        if damage {
            let at = b.windows(7).position(|w| w == b"payload").unwrap();
            b[at] ^= 1;
        }
        let status = validate(&b, &e);
        OneSlot {
            status,
            payload: match status {
                SlotStatus::Valid(i) => Some(i.payload(&b).to_vec()),
                _ => None,
            },
            media: false,
            facts: header_facts(&b, &e),
            writer: header_writer(&b, &e),
        }
    }

    /// `s` with another status (its writer kept).
    fn with(status: SlotStatus, s: &OneSlot) -> OneSlot {
        OneSlot {
            status,
            payload: None,
            ..s.clone()
        }
    }

    #[test]
    fn test_slot_input_maps_every_status() {
        let valid = read(4, 2, 0, false);
        assert_eq!(
            slot_input(&valid),
            SlotInput::Valid {
                generation: 4,
                owner: 2,
                payload: b"payload"
            }
        );
        let no_payload = OneSlot {
            payload: None,
            ..valid.clone()
        };
        assert_eq!(slot_input(&no_payload), SlotInput::Unreadable);
        let damaged = read(5, 9, 0, true);
        assert_eq!(damaged.status, SlotStatus::BadPayloadCrc);
        assert_eq!(
            slot_input(&damaged),
            SlotInput::Damaged {
                generation: 5,
                owner: 9
            }
        );
        let anonymous = OneSlot {
            writer: None,
            ..damaged.clone()
        };
        assert_eq!(slot_input(&anonymous), SlotInput::Unreadable);
        assert_eq!(
            slot_input(&with(SlotStatus::Blank, &damaged)),
            SlotInput::Blank
        );
        for refused in [
            SlotStatus::UnsupportedVersion { major: 3 },
            SlotStatus::Incompatible { flags: 1 },
        ] {
            assert_eq!(slot_input(&with(refused, &damaged)), SlotInput::Refused);
        }
        for other in [
            SlotStatus::ReadError,
            SlotStatus::BadLength,
            SlotStatus::BadMagic,
            SlotStatus::BadHeaderCrc,
            SlotStatus::Malformed,
            SlotStatus::Foreign,
            SlotStatus::WrongObject,
            SlotStatus::Misplaced,
        ] {
            assert_eq!(
                slot_input(&with(other, &damaged)),
                SlotInput::Unreadable,
                "{other:?}"
            );
        }
    }

    #[test]
    fn test_reason_of_maps_every_verdict() {
        use Unavailable as U;
        let rows = [
            (NoRoot::Refused, U::HeaderUnreadable),
            (NoRoot::Fork, U::HeaderUnreadable),
            (NoRoot::Unreadable, U::HeaderUnreadable),
            (NoRoot::Damaged, U::HeaderUnreadable),
            (NoRoot::Invalid(Invalid::Released), U::HeaderReleased),
            (NoRoot::Invalid(Invalid::Mismatch), U::HeaderMismatch),
            (NoRoot::Invalid(Invalid::Extents), U::ExtentsInvalid),
            (NoRoot::Invalid(Invalid::Undecodable), U::HeaderInvalid),
            (NoRoot::Disagree, U::HeaderInvalid),
        ];
        for (why, want) in rows {
            assert_eq!(reason_of(why), want, "{why:?}");
        }
    }

    #[test]
    fn test_writable_reads_either_header() {
        assert!(writable(&read(1, 1, 0, false)));
        assert!(!writable(&read(1, 1, 1, false)));
        assert!(writable(&read(1, 1, 0, true)));
        assert!(
            !writable(&read(1, 1, 2, true)),
            "a damaged payload's header"
        );
        let anonymous = OneSlot {
            writer: None,
            ..read(1, 1, 2, true)
        };
        assert!(writable(&anonymous), "no header to read");
        assert!(writable(&with(SlotStatus::Blank, &anonymous)));
    }
}
