//! The [`Slot`] handle: a small object committed atomically (one block
//! write plus one barrier per commit; the slot pair protocol is in
//! `slots.rs`).

use std::sync::{Arc, PoisonError};

use store_io_core::error::{CorruptionKind, Error, ErrorContext, NotWrittenCause, Op};
use store_io_core::id::RegionId;
use store_io_format::meta::{REGION_META_LEN, RegionMeta, RegionState as Lifecycle};
use store_io_format::slot::HEADER_LEN;
use store_io_platform::Platform;

use crate::health::Backed;
use crate::health::Rests;
use crate::io::ctx;
use crate::receipt::DurableReceipt;
use crate::slots::{PairAt, PairRead, plan_next};
use crate::store::{LiveRegion, Store, durable_slot, in_doubt};

/// A small object (a manifest, a superblock) committed atomically: after any
/// crash it reads back as exactly the old or exactly the new version.
///
/// One commit is one block write plus one barrier. Commits to one slot are
/// serialised (at most one slot write in flight).
pub struct Slot<P: Platform> {
    store: Store<P>,
    state: Arc<LiveRegion>,
}

impl<P: Platform> Slot<P> {
    pub(crate) fn from_parts(store: Store<P>, state: Arc<LiveRegion>) -> Self {
        Self { store, state }
    }
}

impl<P: Platform> Clone for Slot<P> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            state: Arc::clone(&self.state),
        }
    }
}

impl<P: Platform> Slot<P>
where
    P::Queue: Send,
{
    pub(crate) fn state(&self) -> &Arc<LiveRegion> {
        &self.state
    }

    /// The slot's name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.state.name.as_str()
    }

    /// The slot's id, as positions, receipts and errors name it.
    #[must_use]
    pub fn id(&self) -> RegionId {
        self.state.id
    }

    /// Largest payload a commit accepts.
    #[must_use]
    pub fn capacity(&self) -> usize {
        let l = &self.store.inner.layout;
        if l.format == store_io_format::slot::FORMAT_2 {
            // After the format-2 header's 64-byte fixed part.
            store_io_format::meta2::max_object(l.log2_block)
        } else {
            l.block() as usize - HEADER_LEN - REGION_META_LEN
        }
    }

    fn at(&self) -> PairAt {
        let l = &self.store.inner.layout;
        let [a, b] = self.state.header_at;
        PairAt {
            volume: *self.store.inner.volume.as_bytes(),
            object: l.region_object(self.state.id.get()),
            a,
            b,
            log2: l.log2_block,
            format: l.format,
            numbered: false,
        }
    }

    /// The current committed object, or `None` if none was ever committed.
    ///
    /// **After a crash or damage it may be an older one, or `None` where the
    /// first commit was lost, and this call does not say so:
    /// [`Self::may_be_older`] does.** Ask it before you read, where another
    /// handle may commit meanwhile.
    ///
    /// # Errors
    ///
    /// `Corruption(Metadata)` if the slot's header does not decode.
    pub fn read(&self) -> Result<Option<Vec<u8>>, Error> {
        // Generation 1 of the slot pair is the provisioning header; commits
        // start at generation 2.
        let h = self
            .state
            .header
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        committed_object(&h, &self.store.inner.layout, ctx(&self.state))
    }

    /// Whether a newer object than [`Self::read`] gives may have been
    /// committed and lost: the slot's other copy is damaged or blank, and
    /// nothing shows that it was the older one; or a commit through this
    /// open ended `DurabilityUnknown`. A crash during a commit that gave no
    /// receipt looks the same as damage to an object that had one, so this
    /// does not say that anything was lost. To find out, keep a version
    /// number of your own in the object and compare it with your records (a
    /// receipt's generation is used again after a lost commit).
    ///
    /// False again once a commit replaced the copy, whichever handle made
    /// it: ask before you read. Two losses it cannot see: a commit whose
    /// block never reached the medium, the two versions before it still
    /// whole; and a slot's very first commit whose block reads back as
    /// zeros, the same as a slot never committed.
    #[must_use]
    pub fn may_be_older(&self) -> bool {
        self.state.footing.in_doubt()
    }

    /// Commits a new version of the object.
    ///
    /// The receipt's generation counts commits (the slot pair's
    /// generation: 2 for the first). In format 2 a slot region also has a
    /// region generation, in its header, which a commit leaves as it is
    /// (only a recycle moves a region generation on, and slots are never
    /// recycled).
    ///
    /// # Errors
    ///
    /// `NotWritten(TooLarge)` beyond [`Self::capacity`], `Io` if the store's
    /// queue could not be prepared (nothing was written), `Poisoned`, or
    /// `DurabilityUnknown` (the domain is now poisoned).
    pub fn commit(&self, data: &[u8]) -> Result<DurableReceipt, Error> {
        let s = &self.store;
        s.ready_for(&self.state)?;
        let _timed = s
            .inner
            .observer
            .span(store_io_core::observe::Stage::SlotCommit);
        let c = ctx(&self.state);
        if data.len() > self.capacity() {
            return Err(Error::NotWritten {
                cause: NotWrittenCause::TooLarge,
                ctx: c,
            });
        }
        // Asked before the header is held, so that a read does not wait for
        // the drive with this commit; and again once the slot is written.
        let _policy = s.backing()?;
        let mut header = self
            .state
            .header
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let payload = if s.inner.layout.format == store_io_format::slot::FORMAT_2 {
            format2_payload(&header, s.inner.layout.log2_block, data, c)?
        } else {
            format1_payload(&header, data, c)?
        };
        let next = plan_next(&header, &payload, s.inner.owner_generation)?;
        let generation = next.generation;
        let at = self.at();
        let mut lane = s.lane(&self.state, Op::Write)?;
        // A forced slot flushes on a power-safe store too (D-102).
        let flushed = s.inner.policy.flush || self.state.forced();
        let policy = crate::store::Policy {
            flush: flushed,
            ..s.inner.policy
        };
        let written = durable_slot::<P>(
            &mut lane,
            &s.inner.file,
            &s.inner.pool,
            &at,
            &header,
            &next,
            &Rests::on(policy),
            &s.inner.domain,
        );
        // Given back before a look at the drive's health may be waited for.
        drop(lane);
        let written = written
            .and_then(|written| {
                // What it rests on is asked once it is written; the object may
                // be on the media, whatever fails from here.
                let by = s
                    .slot_backing(flushed.then_some(0))
                    .map_err(|e| in_doubt(e, None))?;
                Ok((written, by))
            })
            .inspect_err(|e| {
                if matches!(e, Error::DurabilityUnknown { .. }) {
                    // The new object may be the one the next open finds.
                    self.state.footing.set_doubt(true);
                }
                s.wake_frontiers();
            })?;
        let (written, by) = written;
        *header = written;
        // The commit took the place of the copy in doubt.
        self.state.footing.set_doubt(false);
        // A slot has no tickets: its receipt covers the commit alone.
        let mut receipt = s.receipt(
            &self.state,
            0,
            data.len() as u64,
            false,
            Backed { need: 0, ..by },
        );
        if let Some(g) = store_io_core::id::Generation::from_raw(generation) {
            receipt.generation = g;
        }
        Ok(receipt)
    }
}

impl<P: Platform> core::fmt::Debug for Slot<P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("Slot").field(&*self.state).finish()
    }
}

fn metadata(c: ErrorContext) -> Error {
    Error::Corruption {
        kind: CorruptionKind::Metadata,
        ctx: c,
    }
}

/// A format-1 slot payload: the region record as it is, then the object.
fn format1_payload(header: &PairRead, data: &[u8], c: ErrorContext) -> Result<Vec<u8>, Error> {
    let meta_bytes = header
        .payload
        .as_ref()
        .and_then(|p| p.get(..REGION_META_LEN))
        .ok_or_else(|| metadata(c.clone()))?;
    let rm = RegionMeta::decode(meta_bytes).map_err(|_| metadata(c.clone()))?;
    if rm.state != Lifecycle::Ready {
        return Err(Error::NotWritten {
            cause: NotWrittenCause::NotReady,
            ctx: c,
        });
    }
    let mut payload = Vec::with_capacity(REGION_META_LEN + data.len());
    payload.extend_from_slice(meta_bytes);
    payload.extend_from_slice(data);
    Ok(payload)
}

/// A format-2 slot payload (spec §8): the header's fixed part as it is
/// (region generation, fill, flags kept), `object_len` the new object's
/// length, then the object.
fn format2_payload(
    header: &PairRead,
    log2_block: u8,
    data: &[u8],
    c: ErrorContext,
) -> Result<Vec<u8>, Error> {
    let bytes = header
        .payload
        .as_deref()
        .ok_or_else(|| metadata(c.clone()))?;
    let view = store_io_format::meta2::decode_region_header(bytes, log2_block, u64::MAX)
        .map_err(|_| metadata(c.clone()))?;
    if view.header.state != Lifecycle::Ready {
        return Err(Error::NotWritten {
            cause: NotWrittenCause::NotReady,
            ctx: c,
        });
    }
    let mut h = view.header;
    h.object_len = u32::try_from(data.len()).map_err(|_| metadata(c.clone()))?;
    let mut out = vec![0u8; store_io_format::meta2::REGION_HEADER2_LEN + data.len()];
    let n = store_io_format::meta2::encode_region_header(&mut out, &h, &[], data)
        .map_err(|_| metadata(c))?;
    out.truncate(n);
    Ok(out)
}

/// A slot's committed object from its header pair as read, or `None` if
/// never committed (generation 1 is the provisioning header). Read under
/// the header's lock, or from a clone of the header (a copy's plan), never
/// with the metadata lock taken under the header's: release takes them the
/// other way round.
///
/// # Errors
///
/// `Corruption(Metadata)`, with context `c`, for a header that does not
/// decode: never taken for a slot without an object.
pub(crate) fn committed_object(
    h: &PairRead,
    l: &crate::layout::Layout,
    c: ErrorContext,
) -> Result<Option<Vec<u8>>, Error> {
    let (_, info) = h.report.winner_info().ok_or_else(|| metadata(c.clone()))?;
    if info.generation <= 1 {
        return Ok(None);
    }
    let payload = h.payload.as_deref().ok_or_else(|| metadata(c.clone()))?;
    if l.format == store_io_format::slot::FORMAT_2 {
        // The object follows the header's fixed part, `object_len` long.
        // A slot region lists no extents, so the file length bounds
        // nothing here.
        let view = store_io_format::meta2::decode_region_header(payload, l.log2_block, u64::MAX)
            .map_err(|_| metadata(c))?;
        return Ok(Some(view.object().to_vec()));
    }
    let object = payload.get(REGION_META_LEN..).ok_or_else(|| metadata(c))?;
    Ok(Some(object.to_vec()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::StoreOptions;
    use std::path::Path;
    use store_io_format::slot::{FORMAT_1, FORMAT_2};
    use store_io_sim::{SimConfig, SimPlatform};

    /// A header that does not decode is an error in either format, never a
    /// slot without an object; a slot never committed is no error.
    #[test]
    fn test_a_header_that_does_not_decode_is_an_error() {
        for format in [FORMAT_1, FORMAT_2] {
            let p = SimPlatform::new(SimConfig::volatile(9100 + u64::from(format)));
            let o = StoreOptions::default().with_container_format(format);
            let s = Store::create(p, Path::new("/s"), o).unwrap();
            let slot = s.provision_slot("m").unwrap();
            let l = &s.inner.layout;
            let read = |h: &PairRead| committed_object(h, l, ctx(&slot.state));
            let header = || slot.state.header.lock().unwrap().clone();
            assert_eq!(read(&header()), Ok(None));
            let _r = slot.commit(b"one").unwrap();
            assert_eq!(read(&header()), Ok(Some(b"one".to_vec())));
            let bad = |r| matches!(r, Err(Error::Corruption { ctx, .. }) if ctx.region.is_some());
            let mut h = header();
            h.payload = None;
            assert!(bad(read(&h)), "format {format}: no payload");
            h.payload = Some(vec![0; 3]);
            assert!(bad(read(&h)), "format {format}: a payload cut short");
        }
    }

    /// The store poisoned by another call while a commit's block is on its
    /// way: the block may be there, so the commit's fate is unknown and the
    /// slot may be older. A commit refused after that wrote nothing.
    #[test]
    fn test_a_commit_overtaken_by_a_failure_is_in_doubt() {
        use store_io_core::error::{FirstCause, Op};
        let p = SimPlatform::new(SimConfig::volatile(9110));
        let s = Store::create(p.clone(), Path::new("/s"), StoreOptions::default()).unwrap();
        let (slot, other) = (
            s.provision_slot("m").unwrap(),
            s.provision_slot("o").unwrap(),
        );
        let _r = slot.commit(b"one").unwrap();
        let _r = other.commit(b"one").unwrap();
        let inner = std::sync::Arc::downgrade(&s.inner);
        let code = store_io_core::error::OsError {
            code: 5,
            source: store_io_core::error::OsErrorSource::Errno,
        };
        p.with_world(|w| {
            w.set_submit_probe(Some(std::sync::Arc::new(move || {
                if let Some(s) = inner.upgrade() {
                    s.domain
                        .poison(FirstCause::new(Some(Op::Write), Some(code)));
                }
            })));
        });
        // The failure's own operation and code.
        let e = slot.commit(b"two").unwrap_err();
        assert!(
            matches!(e, Error::DurabilityUnknown { op: Op::Write, raw, .. } if raw == Some(code)),
            "{e:?}"
        );
        p.with_world(|w| w.set_submit_probe(None));
        assert_eq!(slot.read(), Ok(Some(b"one".to_vec())));
        assert!(slot.may_be_older());
        let e = other.commit(b"two").unwrap_err();
        assert!(matches!(e, Error::Poisoned { .. }), "{e:?}");
        assert!(!other.may_be_older());
    }
}
