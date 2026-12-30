//! The verdict on a completed operation and its integrity bookkeeping (A1,
//! PLANNING R3.3): one place where a write's ticket is minted, an append's
//! reservation is completed, and a write that did not transfer every byte
//! poisons the store. The `Submitter`'s op table settles each of its rows
//! here.

use store_io_core::errno::is_media_error;
use store_io_core::error::{
    ByteRange, CorruptionKind, Error, ErrorContext, NotWrittenCause, Op, OsError,
};
use store_io_core::observe::Counter;
use store_io_platform::{IoBuf, Platform, RawResult};

use crate::exec::Pumped;
use crate::frontier::Reservation;
use crate::health::Backed;
use crate::io::{ctx_range, not_written};
use crate::receipt::{DurableReceipt, WriteTicket};
use crate::store::{LiveRegion, Policy, Store};

/// What a write wrote, in region bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Wrote {
    /// An append and its reserved range.
    Append(Reservation),
    /// A page write of `[start, end)`.
    Page { start: u64, end: u64 },
}

/// The verdict on a write of `state`: `full` when every byte of it was
/// transferred (for a write issued as several device writes, every one of
/// them in full), else `raw` is the failure, if the OS gave one.
///
/// An append that transferred every byte completes its reservation, and
/// `prefix` is set to how far the region is then complete when that reaches
/// the append's end (read before the ticket's need is taken, so a flush that
/// far covers every byte of it). Any write that did not transfer every byte
/// poisons the store (`DurabilityUnknown`): for an append its reserved range
/// is a hole no later append may be acknowledged past.
///
/// `Wrote::Append` needs an append region's state: without a frontier the
/// write is not acknowledged (it poisons, as a failed write). `prefix` is
/// only ever set, never cleared: pass `None` for each write.
pub(crate) fn settle_write<P: Platform>(
    store: &Store<P>,
    state: &LiveRegion,
    wrote: Wrote,
    full: bool,
    raw: Option<OsError>,
    prefix: &mut Option<u64>,
) -> Result<WriteTicket, Error>
where
    P::Queue: Send,
{
    match wrote {
        Wrote::Append(r) => match state.frontier.as_ref() {
            Some(f) if full => {
                f.complete(r);
                let through = f.completed();
                if through >= r.end {
                    *prefix = Some(through);
                }
                Ok(store.ticket(state, r.start, r.end))
            }
            _ => Err(store.unknown(Op::Write, raw, ctx_range(state, r.start, r.data_end))),
        },
        Wrote::Page { start, end } => {
            if full {
                Ok(store.ticket(state, start, end))
            } else {
                Err(store.unknown(Op::Write, raw, ctx_range(state, start, end)))
            }
        }
    }
}

/// The verdict on a blocking logical write pumped through a lane (one
/// write issued as however many device writes it needed): [`settle_write`]
/// over the whole write, with `full` only when every device write
/// transferred in full. A page write the platform refused before anything
/// was submitted touched nothing: `Io` (or `QueueFull`), not poisoned. An
/// append refused at that point still leaves its reserved range as a hole,
/// so it settles as a write that did not transfer. A pump a poison stopped
/// is `Poisoned`: some of its pieces may be on the media (none is reported
/// durable), an append's range settled as a hole first.
pub(crate) fn settle_pumped<P: Platform>(
    store: &Store<P>,
    state: &LiveRegion,
    wrote: Wrote,
    outcome: Pumped,
) -> Result<WriteTicket, Error>
where
    P::Queue: Send,
{
    let mut no_prefix = None;
    match (outcome, wrote) {
        (Pumped::All, _) => settle_write(store, state, wrote, true, None, &mut no_prefix),
        // Stopped by a poison: nothing more was written, and the store
        // refuses everything from here. An append's reserved range is settled
        // as a write that did not transfer (a hole, never a range a barrier
        // waits on), and the caller is told the store is poisoned.
        (Pumped::Poisoned, wrote) => {
            let c = match &wrote {
                Wrote::Page { start, end } => ctx_range(state, *start, *end),
                Wrote::Append(r) => ctx_range(state, r.start, r.data_end),
            };
            if matches!(wrote, Wrote::Append(_)) {
                let _hole = settle_write(store, state, wrote, false, None, &mut no_prefix);
            }
            match store.inner.domain.poisoned() {
                Some(first) => Err(Error::Poisoned { first }),
                // A poison is never cleared: unreachable, settled as failed.
                None => Err(store.unknown(Op::Write, None, c)),
            }
        }
        (Pumped::Refused(raw), Wrote::Page { start, end }) => {
            Err(Store::<P>::refused(raw, ctx_range(state, start, end)))
        }
        (Pumped::Refused(raw) | Pumped::Failed(raw), _) => {
            settle_write(store, state, wrote, false, raw, &mut no_prefix)
        }
    }
}

/// The verdict on a read of `[start, end)` of `state`: the length read, a
/// media error (`Corruption(MediaError)`, counted), or the raw failure as
/// `Io`. A read that succeeded but whose buffer the backend kept gave no
/// bytes back: `Interrupted`.
pub(crate) fn settle_read<P: Platform>(
    store: &Store<P>,
    state: &LiveRegion,
    start: u64,
    end: u64,
    buf: Option<&IoBuf>,
    result: RawResult<usize>,
) -> Result<usize, Error>
where
    P::Queue: Send,
{
    let c = ctx_range(state, start, end);
    let obs = &store.inner.observer;
    match result {
        Ok(_) if buf.is_none() => Err(not_written(NotWrittenCause::Interrupted, c)),
        Ok(n) => {
            obs.add(Counter::Reads, 1);
            obs.add(Counter::ReadBytes, n as u64);
            Ok(n)
        }
        Err(raw) if is_media_error(raw) => {
            obs.add(Counter::MediaErrors, 1);
            Err(Error::Corruption {
                kind: CorruptionKind::MediaError,
                ctx: c,
            })
        }
        Err(raw) => Err(Error::Io {
            op: Op::Read,
            raw,
            ctx: c,
        }),
    }
}

/// A durable write's receipt under `policy`, backed by flush `need`
/// (`u64::MAX` where none is needed): a prefix receipt through `prefix` for an append whose
/// region was complete that far (published as the region's durable
/// frontier), else one for the write's own range.
pub(crate) fn durable_receipt<P: Platform>(
    store: &Store<P>,
    state: Option<&LiveRegion>,
    t: &WriteTicket,
    prefix: Option<u64>,
    need: u64,
    policy: Policy,
) -> DurableReceipt
where
    P::Queue: Send,
{
    match (prefix, state) {
        (Some(through), Some(state)) => {
            let by = Backed {
                need,
                synced: need != u64::MAX,
                policy,
            };
            crate::region::sync_tail(store, state, through, by)
        }
        _ => store.receipt_for(t, need, &policy),
    }
}

/// A failed flush's error, located at the write it was for.
pub(crate) fn in_range(e: Error, t: &WriteTicket) -> Error {
    match e {
        Error::DurabilityUnknown { op, raw, ctx } => Error::DurabilityUnknown {
            op,
            raw,
            ctx: ErrorContext::new(
                Some(t.region),
                Some(ByteRange {
                    start: t.start,
                    end: t.end,
                }),
            )
            .with_reason(ctx.reason()),
        },
        other => other,
    }
}
