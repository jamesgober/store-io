//! [`AppendRegion::recover`]: where a log's records end after a reopen, and
//! the append position put there, in one call.
//!
//! The walk ([`Walk`]) follows how records lie in an append region: back to
//! back within one append, batch or combined tail, and a new one always at a
//! block boundary. So where no record starts within a block, one may still
//! start at the next boundary: a crash can leave a half-written record in
//! the middle of a block, and whatever is appended after recovery starts
//! past that block. A walk that ended at such a record would, at the next
//! recovery, find the end there again and put new records over acknowledged
//! ones. It ends where no record starts at a block boundary.
//!
//! What the device cannot read is never taken for the end: a record may lie
//! there. That is an error, and the region stays unpositioned.

use core::ops::ControlFlow;

use store_io_core::error::{ByteRange, CorruptionKind, Error, ErrorContext, NotWrittenCause};
use store_io_platform::Platform;

use crate::io::{ctx, not_written};
use crate::region::AppendRegion;
use crate::scan::ScanItem;

/// The bytes a caller's function is given at least, where the region has
/// them: no less than the largest block.
const LOOK: usize = 64 << 10;

/// A walk over a region's records, fed the region's bytes in order.
struct Walk<F> {
    record_at: F,
    block: u64,
    /// The region's data size.
    limit: u64,
    /// Where the next record would start.
    at: u64,
    /// The region's bytes from `base` on, `base <= at`.
    buf: Vec<u8>,
    base: u64,
    /// Bytes from `at` on that the next call must have, unless the region
    /// ends before.
    need: usize,
    region: ErrorContext,
}

impl<F> Walk<F>
where
    F: FnMut(u64, &[u8]) -> Option<usize>,
{
    /// The next bytes of the region. `Ok(true)`: the end is found.
    fn bytes(&mut self, bytes: &[u8]) -> Result<bool, Error> {
        let used = (self.at - self.base) as usize;
        // Nothing is behind the walk while a long record comes in.
        if used > 0 {
            self.buf.copy_within(used.., 0);
            self.buf.truncate(self.buf.len() - used);
        }
        self.base = self.at;
        self.buf
            .try_reserve(bytes.len())
            .map_err(|_| not_written(NotWrittenCause::PoolExhausted, self.region.clone()))?;
        self.buf.extend_from_slice(bytes);
        self.walk(None)
    }

    /// Takes every record the bytes there are hold, up to the end if they
    /// hold it (`Ok(true)`). `unread`: no byte follows them, for the device
    /// cannot read this range after them.
    fn walk(&mut self, unread: Option<ByteRange>) -> Result<bool, Error> {
        loop {
            let left = self.limit - self.at;
            if left == 0 {
                return Ok(true);
            }
            let have = &self.buf[(self.at - self.base) as usize..];
            let short = have.len() < self.need && (have.len() as u64) < left;
            let media = |range| {
                let mut c = self.region.clone();
                c.range = Some(range);
                Err(Error::Corruption {
                    kind: CorruptionKind::MediaError,
                    ctx: c,
                })
            };
            match unread {
                None if short => return Ok(false),
                // A record known to go on there, or nothing to look at.
                Some(range) if self.need > LOOK || have.is_empty() => return media(range),
                _ => {}
            }
            match (self.record_at)(self.at, have) {
                Some(n) if (1..=have.len()).contains(&n) => {
                    self.at += n as u64;
                    self.need = LOOK;
                }
                Some(n) if n > have.len() && n as u64 <= left => {
                    if let Some(range) = unread {
                        return media(range);
                    }
                    self.need = n;
                }
                // No record starts here (one of no bytes, or past the
                // region's end, is none).
                _ => {
                    let next = self.at.next_multiple_of(self.block);
                    if let Some(range) = unread.filter(|_| short) {
                        // A record may start here whose header is cut off.
                        // At the next block it is looked for again, unless
                        // that is this one or was not read.
                        if next == self.at || next > self.at + have.len() as u64 {
                            return media(range);
                        }
                    }
                    if next == self.at {
                        return Ok(true);
                    }
                    self.at = next;
                    self.need = LOOK;
                }
            }
        }
    }
}

impl<P: Platform> AppendRegion<P>
where
    P::Queue: Send,
{
    /// After a reopen: walks your records from `from`, finds where they end
    /// and puts the append position there ([`Self::scan`] and
    /// [`Self::resume_at`] in one). Returns where the next append starts.
    ///
    /// `from` is 0, or the start of an append (or of a batch) whose records
    /// and all after it you want: **not any block**. The first record there
    /// must prove itself: with a checksum chained as below, `record_at`
    /// starts from the checksum of the record *before* `from`, so keep that
    /// with the offset. If the first record is not recognised, `from` itself
    /// is the end, and the next append goes over what is there.
    ///
    /// `record_at` says whether a record starts at a region offset, given
    /// the bytes from there on: `Some(length)`, all of it, or `None`.
    ///
    /// - It gets at least 64 KiB, so a record's header is there whole, but
    ///   fewer bytes (one at least) before the region's end and before bytes
    ///   the device cannot read. For a header cut off there it returns
    ///   `None`.
    /// - For a record longer than the bytes it got, it returns the length
    ///   its header says, and is asked again with at least that many. So it
    ///   proves a record (its checksum) once the record is all there, and
    ///   only then uses it. For a length above the longest record you write
    ///   it returns `None`: past the end the bytes can be anything, and each
    ///   length that fits the region is read and held in memory.
    /// - It is called once for each record it proves, in order, so it can
    ///   apply them on the way.
    ///
    /// # What the records must carry
    ///
    /// A length, and a checksum that no block of zeros passes. The checksum
    /// must cover the checksum of the record before it (for the record at
    /// offset 0: the region's generation) beside the record's own bytes, its length included:
    /// after a crash, records can lie past the end that were on their way,
    /// whole, and one after a gap must not be taken for the next.
    ///
    /// Two rules for what you write:
    ///
    /// - **Acknowledge a record only when everything before it is durable.**
    ///   The walk ends at the first record that is missing, so one behind it
    ///   is lost. [`Self::append_durable`], [`Self::sync_through`] and a
    ///   batch's commit see to it. A [`crate::Submitter`] can give one
    ///   append's receipt while an earlier append is still on its way: the
    ///   record is safe once a receipt with
    ///   [`crate::DurableReceipt::is_prefix`] has a
    ///   [`crate::DurableReceipt::durable_through`] at or past the record's
    ///   end. If none comes (its barrier gives none), collect the
    ///   completions and call [`Self::sync_through`].
    /// - **Begin what you write after a reopen with a record that holds
    ///   something new** (a random number, the time). Else, if you write the
    ///   same bytes again that were lost, a record behind them that you were
    ///   never told of fits the chain again and comes back.
    ///
    /// A record that was acknowledged and has been damaged since looks like
    /// the end. Nothing is overwritten before the next append, so where you
    /// keep a position you know to be durable elsewhere (a checkpoint in a
    /// slot), compare it with what this returns before you append.
    ///
    /// # When the log may be an older one
    ///
    /// Where [`Self::may_be_older`] says so, this call is refused,
    /// `NotWritten(MayBeOlder)`, before it asks `record_at` anything: the
    /// newest copy of the region's header is damaged, and the generation in
    /// use may be the one before the last, in which the log looks empty or
    /// holds what was there before the recycle. The next append would go
    /// over acknowledged records that are whole. So, in this order:
    ///
    /// 1. Look for the newer generation's records: walk the region with
    ///    [`Self::scan`] from 0, the first checksum taken from
    ///    [`Self::generation`] **plus one**.
    /// 2. Any found: they are the log. Take from them what you need, make it
    ///    durable elsewhere, then [`Self::recycle`]: the new generation is
    ///    two on, so nothing there passes for its own.
    /// 3. None found: nothing was written since, or what the damaged copy
    ///    held was a growth that did not finish (the header of one that did,
    ///    lost, makes the region unavailable: there is no handle).
    ///    [`Self::accept_older`], then call this again.
    ///
    /// The number one on is the only one to look for: a recycle never leaves
    /// a copy of the header more than one generation behind.
    ///
    /// ```no_run
    /// # use store_io_core::error::Error;
    /// # use store_io_engine::AppendRegion;
    /// # use store_io_sim::SimPlatform;
    /// # const LONGEST: usize = 1 << 20;
    /// # fn proved(_: u64, _: &[u8]) -> bool { true }
    /// # fn f(wal: &AppendRegion<SimPlatform>) -> Result<(), Error> {
    /// let _next = wal.recover(0, |at, bytes| {
    ///     let length = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    ///     match bytes.get(..length) {
    ///         None if length > LONGEST => None,          // no record of mine
    ///         None => Some(length),                      // asked again with all of it
    ///         Some(record) => proved(at, record).then_some(length),
    ///     }
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// The region is not positioned after any of them.
    /// `NotWritten(MayBeOlder)` while a newer generation may have been lost
    /// (above).
    /// `Corruption(MediaError)`, with the range, if the device cannot read
    /// bytes that a record may lie in, just past the last record included:
    /// what they held cannot be known, so decide with [`Self::scan`] and
    /// [`Self::resume_at`]. `NotWritten(Misaligned | OutOfBounds)` for
    /// `from`; `NotWritten(PoolExhausted)` without memory for a record of
    /// the length `record_at` gave; else as [`Self::scan`] and
    /// [`Self::resume_at`].
    pub fn recover(
        &self,
        from: u64,
        record_at: impl FnMut(u64, &[u8]) -> Option<usize>,
    ) -> Result<u64, Error> {
        self.may_resume()?;
        let mut walk = Walk {
            record_at,
            block: self.block_size(),
            limit: self.size(),
            at: from,
            buf: Vec::new(),
            base: from,
            need: LOOK,
            region: ctx(self.state()),
        };
        let mut found = Ok(false);
        let _summary = self.scan(from, |item| {
            found = match item {
                ScanItem::Data { bytes, .. } => walk.bytes(bytes),
                ScanItem::Unreadable { start, end, .. } => {
                    walk.walk(Some(ByteRange { start, end }))
                }
            };
            match found {
                Ok(false) => ControlFlow::Continue(()),
                _ => ControlFlow::Break(()),
            }
        })?;
        // Of a region scanned to its end, and of one of which nothing was
        // left to scan, the walk has every byte.
        if !found? && !walk.walk(None)? {
            return Err(not_written(NotWrittenCause::Interrupted, walk.region));
        }
        self.resume_at(walk.at)
    }
}
