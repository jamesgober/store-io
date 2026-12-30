//! Shadow regions' rollbacks accepted, and their released headers
//! (`docs/FORMAT.md` section 22, "Accepting a rollback" and "Release";
//! D-202, D-203; V10c3).
//!
//! A layer-2 module, beside `shadow_txn`: it re-reads and re-judges the
//! region through the open's own check (`shadow_open`), writes header
//! slots through the store's durable write, and records what became
//! durable in the region's [`ShadowState`] (layer 1). No I/O runs under
//! the state's lock: it is taken to plan, released for the writes, and
//! taken again to record them.
//!
//! An accept, in section 22's order:
//!
//! 0. both slots read again and the region judged again, every page each
//!    decoded root reaches read again: a verdict other than the one
//!    reported refuses the accept (`SourceChanged`), with nothing written;
//! 1. both generations and the stamp checked, before any write;
//! 2. write 1: the slot not holding the root used gets the root used,
//!    stamped and flagged a twin, durably;
//! 3. write 2: the root used's slot gets the same root unflagged, one
//!    generation up, durably;
//! 4. the state follows: both slots at the stamp, the partner the root
//!    used, the rollback gone, commits allowed again.
//!
//! A crash before write 1 is durable leaves the rollback reported, to be
//! accepted again; after it, the next open serves the stamped root with
//! nothing to report (write 2 lost), or reports `NoneLost` (write 2
//! damaged: the twin flag tells the judge it held the same root), as
//! section 22 lists. (A torn write 2 differs from what its slot held only
//! in its first bytes, the same root restamped: it mostly reads whole.)

use std::sync::{Arc, PoisonError};

use store_io_core::error::{CorruptionKind, Error, FirstCause, NotWrittenCause, Op};
use store_io_format::shadow::{
    Entry, EntryView, RootParts, RootVerdict, ShadowHeader, Side, decode_root, encode_root,
    encode_shadow_header,
};
use store_io_format::slot::{SlotIndex, SlotStatus};
use store_io_platform::Platform;

use crate::io::{ctx, not_written};
use crate::lifecycle::retired_error;
use crate::open2::rollback_of;
use crate::report::Repair;
use crate::shadow_open::{Place, Reader, check_shadow};
use crate::shadow_region::ShadowRegion;
use crate::shadow_state::{self, Refusal, ShadowState};
use crate::slots::{NextSlot, PairRead, Written};
use crate::store::{LiveRegion, Store, WriteFate, durable_write_fated, lock_meta};
use crate::v2::read_all_both_retried;

impl<P: Platform> ShadowRegion<P>
where
    P::Queue: Send,
{
    /// Accepts the rollback the open reported (`docs/FORMAT.md` section
    /// 22, "Accepting a rollback"): the root used becomes the region's
    /// state for good, stamped with a version above every number the lost
    /// root may have held, and commits are allowed again. Returns that
    /// version (the next commit takes the one above it).
    ///
    /// The region is judged again first, every page each root reaches read
    /// again: if the verdict is no longer the one reported, or the root
    /// used no longer reads as the open found it (the media changed, or a
    /// read now fails), nothing is written. Reopen the store to see the
    /// verdict as it stands. A repair record
    /// ([`Repair::ShadowRollbackAccepted`]) names the rollback given up.
    ///
    /// The accept is made once its first write is durable: should the
    /// second be refused before it reaches the device, the call still
    /// succeeds, the media serving the first (section 22: the twin alone
    /// stands for the accept, and the next commit goes to the other slot).
    ///
    /// # Errors
    ///
    /// `NotWritten(InvalidOptions)` when no rollback is reported (there
    /// is nothing to accept);
    /// `NotWritten(SourceChanged)` when the region no longer judges as
    /// reported; `NotWritten(ReadOnly)` on a read-only store or region
    /// (either slot showing a `ro_compat_flags` bit this version does not
    /// know included); `NotWritten(TooLarge)` when a generation or the stamp would
    /// overflow; `NotWritten(PoolExhausted)` when the re-judge's memory
    /// cannot be had; `Io` for a read failing other than as damage;
    /// `Poisoned`; `DurabilityUnknown` (write 1's or write 2's fate
    /// unknown: the store is poisoned, and the next open finds the
    /// rollback reported again or accepted); `NotWritten(NotReady)` once
    /// the region is released.
    pub fn accept_rollback(&self) -> Result<u64, Error> {
        let r = Arc::clone(&self.state);
        let _pass = r.gate.enter().map_err(|why| retired_error(why, &r))?;
        let s = self.store.clone();
        s.ready_for(&r)?;
        let st: &ShadowState = shadow_state::of(&r).ok_or_else(|| corrupt(&r))?;
        // Header writes of the region, one at a time (D-203's lock order:
        // the header lock, then the state's, then the metadata's).
        let mut header = r.header.lock().unwrap_or_else(PoisonError::into_inner);
        let reported = {
            let inner = st.inner.lock().unwrap_or_else(PoisonError::into_inner);
            // (No transaction is open: none begins while a rollback is
            // reported.)
            if inner.rollback.is_none() {
                return Err(not_written(NotWrittenCause::InvalidOptions, ctx(&r)));
            }
            inner.reported
        };
        // 0. Judged again, as the open judged it.
        let fresh = rejudge(&s, &r, st)?;
        let rollback = {
            let mut inner = st.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let now = fresh.as_ref().map(|(verdict, _)| *verdict);
            // The root used as the open found it, too: same version,
            // generation and bytes (another root of one verdict is a
            // change; its header's flags are the plan's to check).
            let used = shadow_state::at(inner.used);
            let same_root = fresh
                .as_ref()
                .is_some_and(|(_, slots)| slots[used].names() == inner.slots[used].names());
            if now != Some(reported) || inner.reported != reported || !same_root {
                return Err(not_written(NotWrittenCause::SourceChanged, ctx(&r)));
            }
            if let Some((_, slots)) = fresh {
                inner.reread(slots);
            }
            inner.rollback
        };
        let rollback = rollback.ok_or_else(|| corrupt(&r))?;
        // 1. Both writes planned, and checked whole, before the first.
        let (plan, used_root) = {
            let inner = st.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let plan = inner.plan_accept().map_err(|why| refusal(why, &r))?;
            (plan, inner.root_used().to_vec())
        };
        let version_used = st
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .version_used();
        let log2 = s.block().trailing_zeros() as u8;
        let twin_root =
            restamped(&used_root, log2, st, plan.stamp, true).ok_or_else(|| corrupt(&r))?;
        let partner_root =
            restamped(&used_root, log2, st, plan.stamp, false).ok_or_else(|| corrupt(&r))?;
        // 2. Write 1: the slot not holding the root used, flagged a twin.
        let first = SlotWrite {
            side: plan.twin,
            generation: plan.generations.0,
            prev_crc: plan.prev_crc,
            compat: plan.compat,
            root: &twin_root,
            released: false,
        };
        let (w1, crc1) = write_slot(&s, &r, st, &first)?;
        *header = header.after(w1);
        // 3. Write 2: the root used's slot, unflagged, one generation up.
        let second = SlotWrite {
            side: plan.partner,
            generation: plan.generations.1,
            prev_crc: crc1,
            compat: plan.compat,
            root: &partner_root,
            released: false,
        };
        match write_slot(&s, &r, st, &second) {
            Ok((w2, crc2)) => {
                *header = header.after(w2);
                // 4. The state follows the media.
                st.inner
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .after_accept(&plan, (crc1, crc2), (twin_root, partner_root));
            }
            // Write 1 is durable: the media now serve its slot, the stamp,
            // with nothing to report, and that alone is the accept (section
            // 22). A write 2 that never reached the device leaves exactly
            // that: the state follows write 1. On a poisoned store (by this
            // write, its fate unknown, or before it) the next open judges.
            Err(e) if s.inner.domain.poisoned().is_some() => {
                return Err(crate::store::in_doubt(e, s.inner.domain.poisoned()));
            }
            Err(_) => st
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .after_accept_first(&plan, crc1, twin_root),
        }
        drop(header);
        lock_meta(&s.inner.meta)
            .repairs
            .push(Repair::ShadowRollbackAccepted {
                rollback: rollback_of(r.name.as_str(), r.id.get(), version_used, rollback),
            });
        Ok(plan.stamp)
    }

    /// Releases the region (`docs/FORMAT.md` sections 19 and 22): the
    /// table page committed without its entry, then its header written
    /// released (the root kept) to the slot not holding the root used,
    /// then its space given back. Allowed while a rollback is reported:
    /// the release gives up the region, the rollback with it. Its handles
    /// then refuse every call (`NotWritten(NotReady)`).
    ///
    /// # Errors
    ///
    /// `NotWritten(Overlap)` while a transaction or a snapshot of the
    /// region lives (drop them first), or when removing the entry would
    /// change another region's verdict at the next open;
    /// `NotWritten(ReadOnly)` on a read-only store or region;
    /// `NotWritten(Frozen)` while a table page is stale or lost;
    /// `NotWritten(TooLarge)` when the header's generation would
    /// overflow; `Poisoned`; `DurabilityUnknown`; or `Io` if the space
    /// could not be deallocated (the region is released either way). Once
    /// the table records the release, a release fails only on a poisoned
    /// store or with that `Io`.
    pub fn release(self) -> Result<(), Error> {
        self.store.release_region(&self.state)
    }
}

impl<P: Platform> Store<P>
where
    P::Queue: Send,
{
    /// A shadow region's release, step 2 (`docs/FORMAT.md` sections 19
    /// and 22): the root used's header, marked released with the root
    /// kept, written to the slot not holding the root used at the next
    /// generation, durably, as `w` (planned before the metadata lock: the
    /// state's lock is never taken under it). The caller holds the region
    /// lock (`header`) and has committed the table page without the entry.
    pub(crate) fn write_released(
        &self,
        r: &LiveRegion,
        header: &mut PairRead,
        w: &ReleaseWrite,
    ) -> Result<(), Error> {
        let st = shadow_state::of(r).ok_or_else(|| corrupt(r))?;
        let (plan, root) = (w.plan, &w.root);
        let slot = SlotWrite {
            side: plan.side,
            generation: plan.generation,
            prev_crc: plan.prev_crc,
            compat: plan.compat,
            root,
            released: true,
        };
        let (written, _crc) = write_slot(self, r, st, &slot)?;
        *header = header.after(written);
        Ok(())
    }

    /// Whether `r` is a shadow region a release must refuse
    /// (`NotWritten(Overlap)`): a transaction or a snapshot of it is live.
    /// Checked with its gate closed and drained, so none can begin.
    pub(crate) fn shadow_busy(r: &LiveRegion) -> bool {
        shadow_state::of(r).is_some_and(|st| {
            st.inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .busy()
        })
    }

    /// A shadow region's released header write, planned before its
    /// commit and before the metadata lock (`None` for any other region;
    /// D-203's lock order: the header lock, the state's, the metadata's).
    /// Refused when it could not be written (a slot showing an unknown
    /// `ro_compat_flags` bit, a generation that would overflow). The plan
    /// holds while the caller keeps the region lock: the region's gate is
    /// closed and drained, so nothing else writes its header.
    pub(crate) fn shadow_release_plan(r: &LiveRegion) -> Result<Option<ReleaseWrite>, Error> {
        let Some(st) = shadow_state::of(r) else {
            return Ok(None);
        };
        let inner = st.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let plan = inner.plan_release().map_err(|why| refusal(why, r))?;
        Ok(Some(ReleaseWrite {
            plan,
            root: inner.root_used().to_vec(),
        }))
    }
}

/// A shadow region's released header, as planned before the release's
/// commit ([`Store::shadow_release_plan`]).
pub(crate) struct ReleaseWrite {
    plan: shadow_state::WritePlan,
    root: Vec<u8>,
}

/// The region judged again (step 0 of an accept): both slots read, each
/// failed read retried once, then the open's own check. The verdict and
/// the slots as read when the region is usable; `None` when it is not.
fn rejudge<P: Platform>(
    s: &Store<P>,
    r: &LiveRegion,
    st: &ShadowState,
) -> Result<Option<(RootVerdict, [shadow_state::SlotNow; 2])>, Error>
where
    P::Queue: Send,
{
    let inner = &s.inner;
    let (table_end, container_len) = {
        let meta = lock_meta(&inner.meta);
        let v2 = meta.v2.as_deref().ok_or_else(|| corrupt(r))?;
        (v2.volume.table_end(), meta.container_len)
    };
    let at = s.header_at(r);
    let place = Place {
        view: EntryView {
            region_id: r.id.get(),
            headers: r.header_at,
            span: st.span,
            capacity: st.extent.1,
            table_end,
        },
        log2_block: inner.layout.log2_block,
        container_len,
        short: false,
    };
    let mut q = inner.queues.get(r.id.get() as usize);
    let mut retried = 0;
    let pairs = read_all_both_retried(&mut q, &inner.file, &inner.pool, &[at], &mut retried)?;
    let slots = pairs.into_iter().next().ok_or_else(|| corrupt(r))?;
    let mut rd = Reader {
        lane: &mut q,
        file: &inner.file,
        pool: &inner.pool,
    };
    let found = check_shadow(&mut rd, &slots, &place, st.last_writer)?;
    let Some(state) = found.state else {
        return Ok(None);
    };
    let now = state
        .inner
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    let verdict = RootVerdict::Use {
        side: now.used,
        rollback: now.rollback,
    };
    Ok(Some((verdict, now.slots)))
}

/// The root used's encoding with its version set to `version` and its
/// twin flag to `twin`, everything else kept (an accept's two roots).
fn restamped(root: &[u8], log2: u8, st: &ShadowState, version: u64, twin: bool) -> Option<Vec<u8>> {
    reencoded(root, log2, st.extent.1, Some(version), twin)
}

/// `root` (a root of a data area `capacity` bytes long) encoded again with
/// its version set to `version` (kept when `None`) and its twin flag to
/// `twin`, everything else kept: an accept's two roots, and a copy's
/// (`copy_store` writes the source's root used at its own version).
pub(crate) fn reencoded(
    root: &[u8],
    log2: u8,
    capacity: u64,
    version: Option<u64>,
    twin: bool,
) -> Option<Vec<u8>> {
    let old = decode_root(root, log2, capacity).ok()?;
    let version = version.unwrap_or(old.version());
    let geometry = old.geometry();
    let dirs = (0..geometry.dir_pages())
        .map(|d| old.dir(d))
        .collect::<Option<Vec<Entry>>>()?;
    let parts = RootParts {
        version,
        log_position: old.log_position(),
        twin,
        geometry,
        dirs: &dirs,
        caller: old.caller(),
    };
    let mut out = vec![0u8; 1usize << log2];
    let n = encode_root(&parts, log2, &mut out).ok()?;
    out.truncate(n);
    Some(out)
}

/// One header slot written by an accept or a release.
struct SlotWrite<'a> {
    side: Side,
    generation: u64,
    prev_crc: u32,
    compat: u32,
    root: &'a [u8],
    released: bool,
}

/// Writes `w` durably: the region's header (its fixed part as the state
/// keeps it) carrying `w.root`, to `w.side`. Returns the slot as written
/// and its header CRC (the next write's `prev_header_crc`).
fn write_slot<P: Platform>(
    s: &Store<P>,
    r: &LiveRegion,
    st: &ShadowState,
    w: &SlotWrite<'_>,
) -> Result<(Written, u32), Error>
where
    P::Queue: Send,
{
    let log2 = s.block().trailing_zeros() as u8;
    let mut payload = vec![0u8; s.block() as usize];
    let h = ShadowHeader {
        region_id: r.id.get(),
        released: w.released,
        fill: st.fill,
        compat_flags: st.header_compat,
        region_generation: st.region_generation,
        fill_key: st.fill_key,
        extent: st.extent,
        root: w.root,
    };
    let n = encode_shadow_header(&h, log2, &mut payload).map_err(|_| corrupt(r))?;
    payload.truncate(n);
    let at = s.header_at(r);
    let next = NextSlot {
        index: match w.side {
            Side::A => SlotIndex::A,
            Side::B => SlotIndex::B,
        },
        generation: w.generation,
        owner_generation: s.inner.owner_generation,
        prev_header_crc: w.prev_crc,
        payload: &payload,
        meta_seq: 0,
        compat_flags: w.compat,
    };
    let (written, _need) = {
        let inner = &s.inner;
        let mut q = inner.queues.get(r.id.get() as usize);
        // Once the write reaches the device, any failure leaves its fate
        // unknown (`DurabilityUnknown`, the store poisoned).
        durable_write_fated::<P>(
            &mut q,
            &inner.file,
            &inner.pool,
            &at,
            &next,
            &inner.metadata_policy(),
            &inner.domain,
        )
        .inspect_err(|_| s.wake_frontiers())
        .map_err(WriteFate::fate_error)?
    };
    let SlotStatus::Valid(info) = written.status else {
        // Durable, yet not what was meant: never. The state cannot follow,
        // so nothing may write after it.
        s.inner
            .domain
            .poison(FirstCause::new(Some(Op::Write), None));
        s.wake_frontiers();
        return Err(corrupt(r));
    };
    Ok((written, info.header_crc32c))
}

/// The error for a header write the state refuses.
fn refusal(why: Refusal, r: &LiveRegion) -> Error {
    let cause = match why {
        Refusal::RollbackPending => NotWrittenCause::RollbackPending,
        Refusal::ReadOnly => NotWrittenCause::ReadOnly,
        Refusal::Exhausted => NotWrittenCause::TooLarge,
        Refusal::Busy => NotWrittenCause::Overlap,
        Refusal::NoRollback => NotWrittenCause::InvalidOptions,
        // Never: state the open or a write built.
        Refusal::NoRoot => return corrupt(r),
    };
    not_written(cause, ctx(r))
}

/// `Corruption(Metadata)` naming the region.
fn corrupt(r: &LiveRegion) -> Error {
    Error::Corruption {
        kind: CorruptionKind::Metadata,
        ctx: ctx(r),
    }
}
