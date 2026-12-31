//! Region handles: [`AppendRegion`], [`PageRegion`] and [`Slot`].
//!
//! Every handle is cheap to clone and safe to share between threads. Calls
//! block until their I/O is done.

use std::ops::ControlFlow;
use std::sync::Arc;

use store_io_core::error::{Error, FirstCause, Named, NotWrittenCause};
use store_io_core::id::{Generation, RegionId};
use store_io_format::meta::RegionKind;
use store_io_platform::Platform;

use crate::batch::{AppendBatch, PageBatch};
use crate::gate::Pass;
use crate::health::Backed;
use crate::io::{ctx, ctx_range, not_written};
use crate::lifecycle::retired_error;
use crate::mapped::Mapped;
use crate::options::RegionOptions;
use crate::receipt::{DurableReceipt, RegionPos, WriteTicket};
use crate::scan::{ScanItem, ScanSummary};
use crate::settle::{Wrote, settle_pumped};
use crate::store::{LiveRegion, Policy, Store};

pub use crate::slot_handle::Slot;

/// Region lookups and provisioning.
impl<P: Platform> Store<P>
where
    P::Queue: Send,
{
    /// Looks up an existing append region.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if no ready append region has that name.
    pub fn append_region(&self, name: &str) -> Result<AppendRegion<P>, Error> {
        let state = self.find(name, RegionKind::Append, Named::Region)?;
        Ok(AppendRegion {
            store: self.clone(),
            state,
        })
    }

    /// Provisions a new append region of at least `size` bytes.
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyExists`], [`Error::NoSpace`], or a platform error.
    pub fn provision_append_region(&self, name: &str, size: u64) -> Result<AppendRegion<P>, Error> {
        self.provision_append_region_with(name, RegionOptions::default().with_size(size))
    }

    /// Provisions a new append region as `opts` say (its size, and in
    /// container format 2 its cap).
    ///
    /// # Errors
    ///
    /// As [`Self::provision_append_region`]; `NotWritten(InvalidOptions)`
    /// for options [`RegionOptions::validate`] refuses; `Unsupported` for a
    /// cap in container format 1.
    pub fn provision_append_region_with(
        &self,
        name: &str,
        opts: RegionOptions,
    ) -> Result<AppendRegion<P>, Error> {
        let state = self.provision(name, RegionKind::Append, opts, None)?;
        Ok(AppendRegion {
            store: self.clone(),
            state,
        })
    }

    /// Provisions a new append region with the store's
    /// [`StoreOptions::region_defaults`](crate::StoreOptions::region_defaults).
    ///
    /// ```
    /// # use std::path::Path;
    /// # use store_io_engine::{RegionOptions, Store, StoreOptions};
    /// # use store_io_sim::{SimConfig, SimPlatform};
    /// let opts = StoreOptions::default()
    ///     .with_region_defaults(RegionOptions::default().with_size(1 << 20));
    /// let store = Store::create(SimPlatform::new(SimConfig::volatile(1)), Path::new("/db"), opts)?;
    /// let log = store.provision_append_region_default("log")?;
    /// assert_eq!(log.size(), 1 << 20);
    /// # Ok::<(), store_io_core::error::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// As [`Self::provision_append_region_with`];
    /// `NotWritten(InvalidOptions)` when the store has no defaults (before
    /// any other refusal).
    pub fn provision_append_region_default(&self, name: &str) -> Result<AppendRegion<P>, Error> {
        self.provision_append_region_with(name, self.region_defaults()?)
    }

    /// Provisions a new page region with the store's
    /// [`StoreOptions::region_defaults`](crate::StoreOptions::region_defaults).
    ///
    /// # Errors
    ///
    /// As [`Self::provision_append_region_default`].
    pub fn provision_page_region_default(&self, name: &str) -> Result<PageRegion<P>, Error> {
        self.provision_page_region_with(name, self.region_defaults()?)
    }

    /// The store's region defaults; refused when it has none (before any
    /// I/O, and before the store's own refusals: read-only, poisoned).
    pub(crate) fn region_defaults(&self) -> Result<RegionOptions, Error> {
        self.inner
            .opts
            .region_defaults
            .clone()
            .ok_or(Error::NotWritten {
                cause: NotWrittenCause::InvalidOptions,
                ctx: store_io_core::error::ErrorContext::default(),
            })
    }

    /// Looks up an existing page region.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if no ready page region has that name.
    pub fn page_region(&self, name: &str) -> Result<PageRegion<P>, Error> {
        let state = self.find(name, RegionKind::Page, Named::Region)?;
        Ok(PageRegion {
            store: self.clone(),
            state,
        })
    }

    /// Provisions a new page region of at least `size` bytes.
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyExists`], [`Error::NoSpace`], or a platform error.
    pub fn provision_page_region(&self, name: &str, size: u64) -> Result<PageRegion<P>, Error> {
        self.provision_page_region_with(name, RegionOptions::default().with_size(size))
    }

    /// Provisions a new page region as `opts` say (its size, and in
    /// container format 2 its cap).
    ///
    /// # Errors
    ///
    /// As [`Self::provision_append_region_with`].
    pub fn provision_page_region_with(
        &self,
        name: &str,
        opts: RegionOptions,
    ) -> Result<PageRegion<P>, Error> {
        let state = self.provision(name, RegionKind::Page, opts, None)?;
        Ok(PageRegion {
            store: self.clone(),
            state,
        })
    }

    /// Looks up an existing small-object slot.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if no slot has that name.
    pub fn slot(&self, name: &str) -> Result<Slot<P>, Error> {
        let state = self.find(name, RegionKind::Slot, Named::Slot)?;
        Ok(Slot::from_parts(self.clone(), state))
    }

    /// Provisions a new small-object slot. Its capacity is the block size
    /// minus 192 bytes of headers (176 in container format 1), and at most
    /// about 64 KiB whatever the block size ([`Slot::capacity`] says).
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyExists`], [`Error::NoSpace`], or a platform error.
    pub fn provision_slot(&self, name: &str) -> Result<Slot<P>, Error> {
        let state = self.provision(name, RegionKind::Slot, RegionOptions::default(), None)?;
        Ok(Slot::from_parts(self.clone(), state))
    }
}

// ---------------------------------------------------------------------------
// Append regions
// ---------------------------------------------------------------------------

/// A region store-io appends to. Positions are chosen by store-io from an
/// atomic tail, so appends from many threads never overlap and a written
/// block is never rewritten.
///
/// Each append occupies whole blocks: the bytes from the end of the data to
/// the next block boundary are zero and are not caller data. Pack small
/// records into one append (or use a batch) to avoid the padding.
pub struct AppendRegion<P: Platform> {
    store: Store<P>,
    state: Arc<LiveRegion>,
}

impl<P: Platform> AppendRegion<P> {
    pub(crate) fn from_parts(store: Store<P>, state: Arc<LiveRegion>) -> Self {
        Self { store, state }
    }
}

impl<P: Platform> Clone for AppendRegion<P> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            state: Arc::clone(&self.state),
        }
    }
}

/// The tail of every prefix sync (`sync_through`, a set barrier's append
/// tickets, `settle::durable_receipt`): publishes `snapshot`, the completed
/// prefix read **before** the flush's ticket `need` was taken (a prefix read
/// after it may hold bytes the flush does not cover), as synced when a data
/// flush backs it, else durable, and builds its prefix receipt.
pub(crate) fn sync_tail<P: Platform>(
    store: &Store<P>,
    state: &LiveRegion,
    snapshot: u64,
    by: Backed,
) -> DurableReceipt
where
    P::Queue: Send,
{
    if let Some(f) = state.frontier.as_ref() {
        if by.synced {
            f.publish_synced(snapshot);
        } else {
            f.publish_durable(snapshot);
        }
    }
    store.receipt(state, 0, snapshot, true, by)
}

/// The receipt for an append region already durable through `end` under
/// `policy`, without a flush; `None` where it is not. Where a power-safe
/// store flushes all the same (a region that forces it, D-102, or a drive
/// whose health is not known) only what a data flush made durable counts.
pub(crate) fn already_durable<P: Platform>(
    store: &Store<P>,
    state: &LiveRegion,
    end: u64,
    policy: Policy,
) -> Option<DurableReceipt>
where
    P::Queue: Send,
{
    let f = state.frontier.as_ref()?;
    let synced = policy.flush || state.forced();
    let durable = if synced && !store.inner.policy.flush {
        f.synced()
    } else {
        f.durable()
    };
    let by = Backed {
        need: 0,
        synced,
        policy,
    };
    (durable >= end).then(|| store.receipt(state, 0, durable, true, by))
}

/// Why a log whose append position is not known is refused: it may be an
/// older one, which `resume_at` would refuse too, or it was reopened.
pub(crate) fn unpositioned(state: &LiveRegion) -> Error {
    let cause = if state.footing.in_doubt() {
        NotWrittenCause::MayBeOlder
    } else {
        NotWrittenCause::NotPositioned
    };
    not_written(cause, ctx(state))
}

impl<P: Platform> AppendRegion<P>
where
    P::Queue: Send,
{
    /// The region's name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.state.name.as_str()
    }

    /// The region's id, as positions, receipts and errors name it.
    #[must_use]
    pub fn id(&self) -> RegionId {
        self.state.id
    }

    /// Threads waiting on the region's completed prefix (an append waiting
    /// for room in the window, a sync waiting for its appends). For tests.
    #[doc(hidden)]
    #[must_use]
    pub fn waiting_on_appends(&self) -> u64 {
        self.state.frontier.as_ref().map_or(0, |f| f.waiting())
    }

    fn frontier(&self) -> Result<&crate::frontier::AppendFrontier, Error> {
        self.state
            .frontier
            .as_ref()
            .ok_or_else(|| not_written(NotWrittenCause::NotReady, ctx(&self.state)))
    }

    /// The checks every append makes before touching the device, and the
    /// pass that keeps a recycle or release out until the append is done.
    pub(crate) fn writable(&self) -> Result<(&crate::frontier::AppendFrontier, Pass<'_>), Error> {
        let pass = self.pass()?;
        self.store.ready_for(&self.state)?;
        let f = self.frontier()?;
        if !self.state.footing.positioned() {
            return Err(unpositioned(&self.state));
        }
        Ok((f, pass))
    }

    fn pass(&self) -> Result<Pass<'_>, Error> {
        self.state
            .gate
            .enter()
            .map_err(|why| retired_error(why, &self.state))
    }

    /// The generation this handle writes and reads. Recycling starts the
    /// next one; embed it in your records to tell generations apart after a
    /// crash.
    #[must_use]
    pub fn generation(&self) -> Generation {
        self.state.generation
    }

    /// Starts a new generation: waits for every operation in flight on this
    /// region, rewrites the region header with the next generation, makes it
    /// durable, and returns a handle to the new generation with its append
    /// position at 0. No other I/O: the old bytes stay on disk, so records
    /// must carry their generation. Every handle, ticket and position of the
    /// old generation is refused from then on (`StaleGeneration`). **If this
    /// region [may be older](Self::may_be_older), ask the new handle the
    /// same:** `Ok` with a handle that still says so is a recycle half made.
    /// It refuses appends; call this again on it.
    ///
    /// Where a newer generation may have been lost ([`Self::may_be_older`]),
    /// and once after [`Self::accept_older`], its number is left out: the
    /// new one is two on, and both copies of the header are written, one
    /// after the other. Half made is one whose second write the system
    /// refused before the device had it: nothing of the new generation was
    /// written yet, so recycling once more loses nothing, and if the system
    /// still refuses, that call returns the reason.
    ///
    /// Must not be called from inside this region's own scan visitor, nor by
    /// a thread whose own [`crate::Submitter`] has operations on this region
    /// it has not reaped: recycle waits for them, and only that thread's
    /// `reap` or `wait` finishes them (the same holds for `release`).
    ///
    /// # Errors
    ///
    /// `NotWritten(StaleGeneration | NotReady)` if the region was already
    /// recycled or released; `NotWritten(ReadOnly)` if the store or the
    /// region is read-only; `NotWritten(InvalidOptions)` while the region is claimed for write
    /// combining ([`Self::combining`]);
    /// `Io` if the store's queue could not be prepared (nothing was written;
    /// the region stays usable); `Poisoned`; `DurabilityUnknown`.
    pub fn recycle(&self) -> Result<Self, Error> {
        let state = self.store.recycle_region(&self.state)?;
        Ok(Self {
            store: self.store.clone(),
            state,
        })
    }

    /// Releases the region: waits for every operation in flight, records
    /// the release in the region table (durable: from then on the release
    /// stands), marks its header released (durable), and gives its space
    /// back to the file system. Its contents are undefined from then on;
    /// every handle to it is refused (`NotReady`), and its space is reused
    /// by later provisioning. A header write that fails before it reaches
    /// the device (refused, a queue that could not be prepared, a header
    /// pair that would not encode or plan) still returns success: the space
    /// is free for provisioning, but not given back to the file system. Not
    /// from a thread with unreaped [`crate::Submitter`] operations on it
    /// (see [`Self::recycle`]).
    ///
    /// # Errors
    ///
    /// `NotWritten(StaleGeneration | NotReady)` if the region was already
    /// recycled or released; `NotWritten(ReadOnly)` if the store or the
    /// region is read-only; on format 2, `NotWritten(Frozen)` while a table
    /// page is stale or lost, and `NotWritten(Overlap)` when removing the
    /// entry would change another region's verdict at the next open;
    /// `NotWritten(InvalidOptions)` while the region is claimed for write
    /// combining ([`Self::combining`]);
    /// `Poisoned` (nothing released); `DurabilityUnknown`; or `Io` if the
    /// space could not be deallocated (the region is released either way).
    /// Once the table records the release, a release fails only with
    /// `DurabilityUnknown`, on a store poisoned meanwhile, or with that
    /// `Io`.
    pub fn release(self) -> Result<(), Error> {
        self.store.release_region(&self.state)
    }

    pub(crate) fn store(&self) -> &Store<P> {
        &self.store
    }

    pub(crate) fn state(&self) -> &Arc<LiveRegion> {
        &self.state
    }

    /// Appends `data` (any length of at least one byte) and returns a ticket
    /// once the write has completed. The data is not yet durable: pass the
    /// ticket to [`Self::sync_through`], or use [`Self::append_durable`].
    ///
    /// The append starts at a block boundary chosen by store-io and is
    /// zero-padded to the next one. Data larger than the largest pooled
    /// buffer is written in several pieces, kept in flight together.
    ///
    /// # Errors
    ///
    /// `NotWritten` (empty data, region full, pool exhausted, read-only, not
    /// positioned; `InvalidOptions` while the region is claimed for write
    /// combining), `Io` if the store's queue could not be prepared (nothing
    /// was reserved or written), `Poisoned`, or `DurabilityUnknown` (the
    /// domain is now poisoned).
    pub fn append(&self, data: &[u8]) -> Result<WriteTicket, Error> {
        self.append_with(
            data,
            || {
                crate::test_hook::step(crate::test_hook::Step::AppendReserve);
                Ok(())
            },
            |()| {},
        )
    }

    /// [`Self::append`], running `before_reserve` once its lane is held and
    /// before its reservation (again on each retry for room), and handing
    /// what it returned to `on_reserved` once the space is reserved, before
    /// the write is submitted (a dependent write's gate passes, `after.rs`).
    pub(crate) fn append_with<T>(
        &self,
        data: &[u8],
        before_reserve: impl FnMut() -> Result<T, Error>,
        on_reserved: impl FnOnce(T),
    ) -> Result<WriteTicket, Error> {
        let s = &self.store;
        let (f, _pass) = self.writable()?;
        let c = ctx(&self.state);
        if data.is_empty() {
            return Err(not_written(NotWrittenCause::Empty, c));
        }
        // Everything that can fail without touching the device happens first:
        // the first piece is staged before any space is reserved.
        let mut stream = s.stage(data, c.clone())?;
        let (mut lane, reserved, before) =
            s.lane_and_reservation_with(&self.state, f, data.len() as u64, c, before_reserve)?;
        on_reserved(before);
        let r = reserved.range();
        stream.at(r.start);
        // Until the pump returns the guard poisons on any exit (a panic
        // included); then the settle step completes the reservation, or
        // poisons: past it every failure leaves a hole.
        let outcome = s.pump(
            &self.state,
            &mut lane,
            &mut Mapped::new(&self.state.map, &mut stream),
        );
        let r = reserved.disarm();
        settle_pumped(s, &self.state, Wrote::Append(r), outcome)
    }

    /// Makes everything appended up to and including `ticket` durable.
    ///
    /// # Errors
    ///
    /// `NotWritten(ForeignPosition | StaleGeneration)` for a ticket of another
    /// region or generation; `Poisoned`; `DurabilityUnknown` if the flush
    /// failed.
    pub fn sync_through(&self, ticket: &WriteTicket) -> Result<DurableReceipt, Error> {
        self.sync_through_from(ticket, None)
    }

    /// [`Self::sync_through`] for a commit that entered at `entry`
    /// (`Store::write_entry`, read before its write).
    pub(crate) fn sync_through_from(
        &self,
        ticket: &WriteTicket,
        entry: Option<u64>,
    ) -> Result<DurableReceipt, Error> {
        self.state
            .gate
            .check()
            .map_err(|why| retired_error(why, &self.state))?;
        self.barrier(ticket, entry)
    }

    /// [`Self::sync_through_from`] past its gate check, for a combining
    /// handle: its claim keeps the region from being recycled or released
    /// (R5.8), though a recycle that lost the race to the claim may close
    /// the gate for a moment.
    pub(crate) fn barrier(
        &self,
        ticket: &WriteTicket,
        entry: Option<u64>,
    ) -> Result<DurableReceipt, Error> {
        let s = &self.store;
        let f = self.frontier()?;
        let c = ctx(&self.state);
        if ticket.epoch != s.inner.epoch
            || ticket.volume != s.inner.volume
            || ticket.region != self.state.id
        {
            return Err(not_written(NotWrittenCause::ForeignPosition, c));
        }
        if ticket.generation != self.state.generation {
            return Err(not_written(NotWrittenCause::StaleGeneration, c));
        }
        // Already durable: no barrier. The health is asked for only then: a
        // write still to complete rests on what is known after it.
        if f.durable() >= ticket.end {
            let policy = s.backing()?;
            if let Some(r) = already_durable(s, &self.state, ticket.end, policy) {
                s.inner.domain.count_already_durable();
                return Ok(r);
            }
        }
        let domain = &s.inner.domain;
        if !f.wait_completed(ticket.end, || domain.poisoned().is_some()) {
            return Err(Error::Poisoned {
                first: domain.poisoned().unwrap_or(FirstCause::new(None, None)),
            });
        }
        // Snapshot the completed prefix BEFORE the barrier takes its ticket.
        let through = f.completed();
        let by = s.barrier_for(&self.state, entry)?;
        Ok(sync_tail(s, &self.state, through, by))
    }

    /// Appends `data` and makes it durable before returning.
    ///
    /// # Errors
    ///
    /// As [`Self::append`] and [`Self::sync_through`].
    pub fn append_durable(&self, data: &[u8]) -> Result<(RegionPos, DurableReceipt), Error> {
        // Timed for auto-tuning from before the write (D-160).
        let entry = self.store.write_entry(&self.state);
        let t = self.append(data)?;
        let pos = t.pos();
        let r = self.sync_through_from(&t, entry)?;
        Ok((pos, r))
    }

    /// A batch: many records packed back to back, written together and made
    /// durable with one barrier. See [`AppendBatch`].
    #[must_use]
    pub fn batch(&self) -> AppendBatch<P> {
        AppendBatch::new(self.clone())
    }

    /// Reads raw bytes at a block-aligned offset into `out` (any length).
    /// Returns the bytes read, fewer than `out.len()` only at the end of the
    /// region's data area.
    ///
    /// The bytes are read into store-io's own aligned buffers and copied
    /// into `out`: direct I/O needs aligned memory, and a read whose wait
    /// fails stays in flight, so it must never target the caller's memory.
    /// To read with no copy, use [`Self::scan`] (it lends store-io's
    /// buffers) or a [`crate::Submitter`]'s `read_append` (it reads into a
    /// buffer taken from the store).
    ///
    /// # Errors
    ///
    /// `NotWritten` for a misaligned or out-of-range read;
    /// `Corruption(MediaError)` if the device reports an unreadable range,
    /// with the exact range in the error's context; `Io` with the raw code
    /// for any other failure.
    pub fn read(&self, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        let _pass = self.pass()?;
        self.store.read_at(&self.state, offset, out)
    }

    /// Reads the region in order from the block-aligned offset `from` to the
    /// end of its data area, handing every piece to `visit`; return
    /// [`ControlFlow::Break`] to stop (typically where your valid data ends).
    ///
    /// The scan reads with direct I/O and several large reads in flight. It
    /// never stops at bad data: a range the device cannot read is narrowed
    /// to whole sectors (the device's logical blocks where the probe
    /// reported the direct-I/O alignment, else store blocks), reported as
    /// [`ScanItem::Unreadable`], and skipped.
    /// Scans work on read-only and poisoned stores.
    ///
    /// `visit` may call the store (read, write, provision): it never runs
    /// while the scan holds a queue another call waits for (on a shared
    /// queue the scan puts it back before delivering). This region's
    /// `recycle` and `release` wait for the scan itself to end, so they
    /// must not be called from `visit`; nor may an append wait there for
    /// room that only the same thread's [`crate::Submitter`] can free.
    ///
    /// A `Background` scan ([`crate::ScanOptions`]'s default: R5.4); see
    /// [`Self::scan_with`] for a `Read`-class one.
    ///
    /// # Errors
    ///
    /// `NotWritten(Misaligned | OutOfBounds | PoolExhausted)` before any I/O;
    /// `Io` if a read fails for a reason other than the media.
    pub fn scan(
        &self,
        from: u64,
        visit: impl FnMut(ScanItem<'_>) -> ControlFlow<()>,
    ) -> Result<ScanSummary, Error> {
        self.scan_with(from, crate::ScanOptions::default(), visit)
    }

    /// As [`Self::scan`], its reads of `opts`'s class: `Background` (as
    /// `scan`) or `Read` (whole chunks, unpaced, a foreground read its
    /// caller waits on).
    ///
    /// # Errors
    ///
    /// As [`Self::scan`]; `NotWritten(InvalidOptions)` for another class.
    pub fn scan_with(
        &self,
        from: u64,
        opts: crate::ScanOptions,
        visit: impl FnMut(ScanItem<'_>) -> ControlFlow<()>,
    ) -> Result<ScanSummary, Error> {
        let _pass = self.pass()?;
        self.store
            .scan_reported(&self.state, from, self.state.map.len(), opts, visit)
    }

    /// Moves the append position forward to `offset` (rounded up to a block),
    /// typically after recovery found where valid data ends
    /// ([`Self::recover`] does both). Never moves backwards, and only while
    /// no append is in flight.
    ///
    /// The skipped range counts as durable: a writable open flushed the
    /// device before reading anything, so whatever recovery found is on
    /// media. Bytes appended in this open and not yet made durable never do:
    /// then the durable point stays where it is, and the next sync that
    /// flushes covers both (`durable_through` reads lower until then).
    /// A read-only open flushes nothing, so there `resume_at` is refused
    /// (D-072); appends are refused there anyway, and so is a poisoned
    /// store.
    ///
    /// # Errors
    ///
    /// `NotWritten(ReadOnly | TooManyInFlight | OutOfBounds)`,
    /// `NotWritten(MayBeOlder)` while a newer generation may have been lost
    /// ([`Self::may_be_older`]), `NotWritten(InvalidOptions)` while the
    /// region is claimed for write combining ([`Self::combining`]),
    /// `Poisoned`.
    pub fn resume_at(&self, offset: u64) -> Result<u64, Error> {
        self.may_resume()?;
        let _pass = self.pass()?;
        let at = self
            .frontier()?
            .resume_at(offset)
            .map_err(|cause| Error::NotWritten {
                cause,
                ctx: ctx(&self.state),
            })?;
        // Before the region reads as positioned: a dependent write that sees
        // it positioned sees this (`after.rs`).
        let inner = &self.store.inner;
        crate::frontier::record_resume(
            (inner.volume, self.state.id, self.state.generation),
            inner.epoch,
            at,
        );
        self.state.footing.set_positioned();
        Ok(at)
    }

    /// Whether a newer generation of this region than the one in use, with
    /// records you were told are durable, may have been lost to sight: the
    /// other copy of its header is damaged, cannot be read or is blank, and
    /// nothing shows that it was the older one. The region's bytes are not
    /// in doubt, only which of them count. While it says so, every append,
    /// [`Self::recover`], [`Self::resume_at`] and [`Self::grow`] are refused
    /// `NotWritten(MayBeOlder)`, and so is a copy or an export of the store
    /// unless its options accept it
    /// ([`CopyOptions::accept_older`](crate::CopyOptions::accept_older): the
    /// copy's region is then in doubt too); [`Self::recover`] says what to
    /// do.
    ///
    /// An ordinary power cut in a recycle or a growth does not look so: the
    /// header of a region of up to 20 extents (its first, and one for each
    /// growth into new space) lies in one 512-byte sector. Past that it can,
    /// where the drive wrote the block in part. False again once a
    /// [`Self::recycle`] or [`Self::accept_older`] wrote that copy.
    ///
    /// Three losses it cannot see: a header write that never reached the
    /// medium though the drive said so, the copies before it still whole;
    /// a region's very first recycle whose block reads back as zeros, the
    /// same as a region never recycled; and, after a crash, damage to the
    /// newest copy of a page of the region table: a log that grew is then
    /// short again, and its records past the old size out of reach, or a
    /// region made since is missing. Only the open's report shows that one:
    /// `damaged_slots`, as `InFlight`, and `healed`, of that one open. Look
    /// at it before you write.
    #[must_use]
    pub fn may_be_older(&self) -> bool {
        self.state.footing.in_doubt()
    }

    /// Goes on with this generation though a newer one may have been lost
    /// ([`Self::may_be_older`]): writes the header in use over the copy in
    /// doubt and then once more over the other, durably. What that copy could
    /// have shown is gone then, so look for the newer generation's records
    /// first ([`Self::recover`] says how). Nothing is written where nothing
    /// is in doubt. After an error the region is in doubt as before.
    ///
    /// # Errors
    ///
    /// `NotWritten(ReadOnly)`; `NotWritten(StaleGeneration | NotReady)` for
    /// a region recycled or released; `Poisoned`; `Io` if the store's queue
    /// could not be prepared (nothing was written); `DurabilityUnknown`.
    pub fn accept_older(&self) -> Result<(), Error> {
        let _pass = self.pass()?;
        self.store.accept_older(&self.state)
    }

    /// Whether the append position may be set at all: refused read-only, on
    /// a poisoned store and for an older generation, as [`Self::resume_at`]
    /// says.
    pub(crate) fn may_resume(&self) -> Result<(), Error> {
        if self.store.inner.read_only || self.state.is_read_only() {
            return Err(Error::NotWritten {
                cause: NotWrittenCause::ReadOnly,
                ctx: ctx(&self.state),
            });
        }
        // A poison landing after this check is harmless: a failed append
        // leaves the prefix below the tail (refused below), a failed flush
        // leaves the durable point below it (not raised).
        if let Some(first) = self.store.inner.domain.poisoned() {
            return Err(Error::Poisoned { first });
        }
        // The next append would go over what a newer generation holds.
        if self.may_be_older() {
            return Err(Error::NotWritten {
                cause: NotWrittenCause::MayBeOlder,
                ctx: ctx(&self.state),
            });
        }
        Ok(())
    }

    /// The append frontier, once the append position is known and while this
    /// handle's region is the one on disk.
    fn known_frontier(&self) -> Option<&crate::frontier::AppendFrontier> {
        let known = self.state.footing.positioned() && self.state.gate.check().is_ok();
        self.state.frontier.as_ref().filter(|_| known)
    }

    /// Where the next append will start. `None`: not known. A reopened
    /// region does not know where its data ends until [`Self::resume_at`]
    /// says so, and on a read-only open it never does: scan it to find the
    /// end. An empty region whose position is known says `Some(0)`. Nor is
    /// it known through a handle from before a recycle or a release (take a
    /// new one), nor while either is under way, one then refused included.
    #[must_use]
    pub fn tail(&self) -> Option<u64> {
        self.known_frontier()
            .map(crate::frontier::AppendFrontier::tail)
    }

    /// The bytes of `range` (region offsets, any start and end) as a
    /// [`ReadStream`](crate::ReadStream) of owned chunks in order, with the
    /// default [`StreamOptions`](crate::StreamOptions): a background
    /// stream. Only the durable prefix as of the call is read (`range` is
    /// clamped to [`Self::durable_through`]; empty: an empty stream).
    ///
    /// # Errors
    ///
    /// `NotWritten`: `OutOfBounds` (`range` reversed or past [`Self::size`]),
    /// `NotPositioned` (after a reopen, before `resume_at`: so never on a
    /// read-only open, which refuses `resume_at`; scan it instead),
    /// `StaleGeneration` or `NotReady` (recycled or released),
    /// `PoolExhausted` (too few buffers free under the pool's background
    /// cap), `InvalidOptions`; `Io` if its queue could not be made.
    pub fn read_stream(&self, range: std::ops::Range<u64>) -> Result<crate::ReadStream<P>, Error> {
        self.read_stream_with(range, crate::StreamOptions::default())
    }

    /// [`Self::read_stream`] with `opts`.
    ///
    /// # Errors
    ///
    /// As [`Self::read_stream`].
    pub fn read_stream_with(
        &self,
        range: std::ops::Range<u64>,
        opts: crate::StreamOptions,
    ) -> Result<crate::ReadStream<P>, Error> {
        let sr = self.stream_range(range)?;
        self.store.prefetch(&[sr], opts)
    }

    /// `range` as one range for [`Store::prefetch`](crate::Store::prefetch),
    /// checked now as [`Self::read_stream`] checks it (and clamped to the
    /// durable prefix as of this call).
    ///
    /// # Errors
    ///
    /// As [`Self::read_stream`]: `OutOfBounds`, `NotPositioned`,
    /// `StaleGeneration`, `NotReady`.
    pub fn stream_range(
        &self,
        range: std::ops::Range<u64>,
    ) -> Result<crate::StreamRange<'_, P>, Error> {
        self.state
            .gate
            .live()
            .map_err(|why| retired_error(why, &self.state))?;
        if !self.state.footing.positioned() {
            return Err(unpositioned(&self.state));
        }
        if range.start > range.end || range.end > self.state.map.len() {
            return Err(not_written(
                NotWrittenCause::OutOfBounds,
                crate::io::ctx_range(&self.state, range.start, range.end),
            ));
        }
        crate::test_hook::step(crate::test_hook::Step::StreamRange);
        // The durable prefix as of the call (R5.5).
        let durable = self
            .state
            .frontier
            .as_ref()
            .map_or(0, crate::frontier::AppendFrontier::durable);
        let end = range.end.min(durable);
        let start = range.start.min(end);
        Ok(crate::StreamRange::new(
            &self.store,
            &self.state,
            start..end,
        ))
    }

    /// Every byte before this offset is durable. `None`: not known, as for
    /// [`Self::tail`].
    #[must_use]
    pub fn durable_through(&self) -> Option<u64> {
        self.known_frontier()
            .map(crate::frontier::AppendFrontier::durable)
    }

    /// The size of the data area in bytes, as provisioned or grown: not how
    /// much was written.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.state.map.len()
    }

    /// How far the data area can grow without new space: the region's
    /// capacity in bytes (the sum of its extents).
    #[must_use]
    pub fn capacity(&self) -> u64 {
        self.state.map.capacity()
    }

    /// Grows the data area to at least `new_size` bytes (rounded up to the
    /// block size): the new range is filled, flushed and verified before
    /// one table page write commits the new size (spec §12). Within the
    /// capacity nothing else moves; past it the region gains one extent of
    /// at least 1 MiB and an eighth of its capacity (after its last one
    /// when that space is free), listed in its header before the commit.
    /// Returns the new size; on a writable store a size at most the current
    /// one writes nothing and returns it. Positions and tickets taken
    /// before stay valid.
    ///
    /// # Errors
    ///
    /// `Unsupported` in container format 1; `NotWritten` (`TooLarge` past
    /// 2^32 blocks; `ReadOnly`; `Frozen` while a table page is stale or
    /// lost; `NotReady` if the filled range does not verify;
    /// `StaleGeneration` for a recycled region; `MayBeOlder` while
    /// [`Self::may_be_older`] says so; `QueueFull`); `NoSpace`
    /// (`RegionLimit` for a capped region, `Extents` when its header lists
    /// as many extents as it can hold, `Caller` past the tag's cap,
    /// `Growth` when the device runs out); `Io` if the range could not be
    /// probed or allocated; `Corruption` for metadata that does not decode;
    /// `Poisoned`; `DurabilityUnknown` (a fill, a flush, the header or the
    /// page write failed after submission: poisoned).
    pub fn grow(&self, new_size: u64) -> Result<u64, Error> {
        let _pass = self.pass()?;
        self.store.grow_region2(&self.state, new_size)
    }

    /// Block size: appends are padded to it and reads must be aligned to it.
    #[must_use]
    pub fn block_size(&self) -> u64 {
        self.store.inner.layout.block()
    }
}

// ---------------------------------------------------------------------------
// Page regions
// ---------------------------------------------------------------------------

/// A region of caller-addressed blocks, overwritten in place.
pub struct PageRegion<P: Platform> {
    store: Store<P>,
    state: Arc<LiveRegion>,
}

impl<P: Platform> PageRegion<P> {
    pub(crate) fn from_parts(store: Store<P>, state: Arc<LiveRegion>) -> Self {
        Self { store, state }
    }
}

impl<P: Platform> Clone for PageRegion<P> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            state: Arc::clone(&self.state),
        }
    }
}

impl<P: Platform> PageRegion<P>
where
    P::Queue: Send,
{
    /// The region's name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.state.name.as_str()
    }

    /// The region's id, as positions, receipts and errors name it.
    #[must_use]
    pub fn id(&self) -> RegionId {
        self.state.id
    }

    /// A checked position: `offset` must be block-aligned and inside the
    /// region.
    ///
    /// # Errors
    ///
    /// `NotWritten(Misaligned | OutOfBounds)`.
    pub fn pos(&self, offset: u64) -> Result<RegionPos, Error> {
        let c = ctx(&self.state);
        if offset % self.store.block() != 0 {
            return Err(not_written(NotWrittenCause::Misaligned, c));
        }
        if offset >= self.state.map.len() {
            return Err(not_written(NotWrittenCause::OutOfBounds, c));
        }
        Ok(RegionPos {
            volume: self.store.inner.volume,
            region: self.state.id,
            generation: self.state.generation,
            offset,
        })
    }

    /// Checks a write of `len` bytes at `pos`; returns its end.
    pub(crate) fn check(&self, pos: &RegionPos, len: usize) -> Result<u64, Error> {
        let c = ctx(&self.state);
        if pos.volume != self.store.inner.volume || pos.region != self.state.id {
            return Err(not_written(NotWrittenCause::ForeignPosition, c));
        }
        if pos.generation != self.state.generation {
            return Err(not_written(NotWrittenCause::StaleGeneration, c));
        }
        // A page marked with a newer generation looks empty to a caller
        // that has this one.
        if self.may_be_older() {
            return Err(not_written(NotWrittenCause::MayBeOlder, c));
        }
        if len == 0 {
            return Err(not_written(NotWrittenCause::Empty, c));
        }
        if (len as u64) % self.store.block() != 0 {
            return Err(not_written(NotWrittenCause::Misaligned, c));
        }
        match pos.offset.checked_add(len as u64) {
            Some(end) if end <= self.state.map.len() => Ok(end),
            _ => Err(not_written(NotWrittenCause::OutOfBounds, c)),
        }
    }

    pub(crate) fn store(&self) -> &Store<P> {
        &self.store
    }

    pub(crate) fn state(&self) -> &Arc<LiveRegion> {
        &self.state
    }

    pub(crate) fn pass(&self) -> Result<Pass<'_>, Error> {
        self.state
            .gate
            .enter()
            .map_err(|why| retired_error(why, &self.state))
    }

    /// The generation this handle writes and reads.
    #[must_use]
    pub fn generation(&self) -> Generation {
        self.state.generation
    }

    /// Whether a newer generation of this region than the one in use may
    /// have been lost to sight, as [`AppendRegion::may_be_older`] says of a
    /// log. Reads go on. Every write, and [`Self::grow`], is refused
    /// `NotWritten(MayBeOlder)`: a page marked with the newer generation
    /// looks empty to a caller that has this one, and would be written
    /// over. Look for pages marked one on; then [`Self::recycle`], once
    /// what you need of them is durable elsewhere, or, where there are none,
    /// [`Self::accept_older`].
    #[must_use]
    pub fn may_be_older(&self) -> bool {
        self.state.footing.in_doubt()
    }

    /// Goes on with this generation (see [`AppendRegion::accept_older`]).
    ///
    /// # Errors
    ///
    /// As [`AppendRegion::accept_older`].
    pub fn accept_older(&self) -> Result<(), Error> {
        let _pass = self.pass()?;
        self.store.accept_older(&self.state)
    }

    /// Starts a new generation (see [`AppendRegion::recycle`]); positions and
    /// tickets of the old generation are refused from then on.
    ///
    /// # Errors
    ///
    /// As [`AppendRegion::recycle`].
    pub fn recycle(&self) -> Result<Self, Error> {
        let state = self.store.recycle_region(&self.state)?;
        Ok(Self {
            store: self.store.clone(),
            state,
        })
    }

    /// Releases the region (see [`AppendRegion::release`]).
    ///
    /// # Errors
    ///
    /// As [`AppendRegion::release`].
    pub fn release(self) -> Result<(), Error> {
        self.store.release_region(&self.state)
    }

    /// Writes whole blocks at `pos` and returns a ticket once the write has
    /// completed. `data.len()` must be a multiple of [`Self::block_size`];
    /// any size is accepted (large writes go out in several pieces).
    ///
    /// # Errors
    ///
    /// `NotWritten` (foreign, stale, misaligned, out of range, pool
    /// exhausted), `Io` (refused by the platform before reaching the device;
    /// nothing is poisoned), `Poisoned`, or `DurabilityUnknown`.
    pub fn write(&self, pos: RegionPos, data: &[u8]) -> Result<WriteTicket, Error> {
        self.write_with(pos, data, || Ok(()))
    }

    /// [`Self::write`], running `before_issue` once its lane (or direct
    /// mark, D-184) is held and
    /// dropping what it returned before the write is issued (a dependent
    /// write's gate passes, `after.rs`).
    pub(crate) fn write_with<T>(
        &self,
        pos: RegionPos,
        data: &[u8],
        before_issue: impl FnMut() -> Result<T, Error>,
    ) -> Result<WriteTicket, Error> {
        let s = &self.store;
        let _pass = self.pass()?;
        s.ready_for(&self.state)?;
        let end = self.check(&pos, data.len())?;
        let c = ctx_range(&self.state, pos.offset, end);
        let outcome = s.write_staged_with(&self.state, pos.offset, data, c, before_issue)?;
        let wrote = Wrote::Page {
            start: pos.offset,
            end,
        };
        settle_pumped(s, &self.state, wrote, outcome)
    }

    /// Makes the ticket's write durable, together with every other write to
    /// this store that completed before the call.
    ///
    /// # Errors
    ///
    /// `NotWritten(ForeignPosition | StaleGeneration)`, `Poisoned`, or
    /// `DurabilityUnknown`.
    pub fn sync_through(&self, ticket: &WriteTicket) -> Result<DurableReceipt, Error> {
        self.sync_through_from(ticket, None)
    }

    /// [`Self::sync_through`] for a commit that entered at `entry`
    /// (`Store::write_entry`, read before its write).
    fn sync_through_from(
        &self,
        ticket: &WriteTicket,
        entry: Option<u64>,
    ) -> Result<DurableReceipt, Error> {
        let s = &self.store;
        let c = ctx(&self.state);
        if ticket.epoch != s.inner.epoch
            || ticket.volume != s.inner.volume
            || ticket.region != self.state.id
        {
            return Err(not_written(NotWrittenCause::ForeignPosition, c));
        }
        if ticket.generation != self.state.generation {
            return Err(not_written(NotWrittenCause::StaleGeneration, c));
        }
        self.state
            .gate
            .check()
            .map_err(|why| retired_error(why, &self.state))?;
        let by = s.barrier_for(&self.state, entry)?;
        Ok(s.receipt(&self.state, ticket.start, ticket.end, false, by))
    }

    /// Writes whole blocks at `pos` and makes them durable before returning.
    ///
    /// # Errors
    ///
    /// As [`Self::write`] and [`Self::sync_through`].
    pub fn write_durable(&self, pos: RegionPos, data: &[u8]) -> Result<DurableReceipt, Error> {
        // Timed for auto-tuning from before the write (D-160).
        let entry = self.store.write_entry(&self.state);
        let t = self.write(pos, data)?;
        self.sync_through_from(&t, entry)
    }

    /// A batch: many page writes submitted together and made durable with
    /// one barrier. See [`PageBatch`].
    #[must_use]
    pub fn batch(&self) -> PageBatch<P> {
        PageBatch::new(self.clone())
    }

    /// Reads at `pos` into `out` (any length; reads whole blocks internally).
    /// Returns the bytes read, fewer than `out.len()` only at the end of the
    /// region.
    ///
    /// The bytes are read into store-io's own aligned buffers and copied
    /// into `out`: direct I/O needs aligned memory, and a read whose wait
    /// fails stays in flight, so it must never target the caller's memory.
    /// To read with no copy, use [`Self::scan`] (it lends store-io's
    /// buffers) or a [`crate::Submitter`]'s `read_page` (it reads into a
    /// buffer taken from the store).
    ///
    /// # Errors
    ///
    /// `NotWritten` for a foreign, stale or out-of-range position;
    /// `Corruption(MediaError)` for an unreadable range, with the exact range
    /// in the error's context; `Io` with the raw code for any other failure.
    pub fn read(&self, pos: RegionPos, out: &mut [u8]) -> Result<usize, Error> {
        let c = ctx(&self.state);
        if pos.volume != self.store.inner.volume || pos.region != self.state.id {
            return Err(not_written(NotWrittenCause::ForeignPosition, c));
        }
        if pos.generation != self.state.generation {
            return Err(not_written(NotWrittenCause::StaleGeneration, c));
        }
        let _pass = self.pass()?;
        self.store.read_at(&self.state, pos.offset, out)
    }

    /// Reads the region in order from the block-aligned offset `from` to the
    /// end of its data area, handing every piece to `visit`; return
    /// [`ControlFlow::Break`] to stop (typically where your valid data ends).
    ///
    /// The scan reads with direct I/O and several large reads in flight. It
    /// never stops at bad data: a range the device cannot read is narrowed
    /// to whole sectors (the device's logical blocks where the probe
    /// reported the direct-I/O alignment, else store blocks), reported as
    /// [`ScanItem::Unreadable`], and skipped.
    /// Scans work on read-only and poisoned stores.
    ///
    /// `visit` may call the store (read, write, provision): it never runs
    /// while the scan holds a queue another call waits for (on a shared
    /// queue the scan puts it back before delivering). This region's
    /// `recycle` and `release` wait for the scan itself to end, so they
    /// must not be called from `visit`; nor may an append wait there for
    /// room that only the same thread's [`crate::Submitter`] can free.
    ///
    /// A `Background` scan ([`crate::ScanOptions`]'s default: R5.4); see
    /// [`Self::scan_with`] for a `Read`-class one.
    ///
    /// # Errors
    ///
    /// `NotWritten(Misaligned | OutOfBounds | PoolExhausted)` before any I/O;
    /// `Io` if a read fails for a reason other than the media.
    pub fn scan(
        &self,
        from: u64,
        visit: impl FnMut(ScanItem<'_>) -> ControlFlow<()>,
    ) -> Result<ScanSummary, Error> {
        self.scan_with(from, crate::ScanOptions::default(), visit)
    }

    /// As [`Self::scan`], its reads of `opts`'s class: `Background` (as
    /// `scan`) or `Read` (whole chunks, unpaced, a foreground read its
    /// caller waits on).
    ///
    /// # Errors
    ///
    /// As [`Self::scan`]; `NotWritten(InvalidOptions)` for another class.
    pub fn scan_with(
        &self,
        from: u64,
        opts: crate::ScanOptions,
        visit: impl FnMut(ScanItem<'_>) -> ControlFlow<()>,
    ) -> Result<ScanSummary, Error> {
        let _pass = self.pass()?;
        self.store
            .scan_reported(&self.state, from, self.state.map.len(), opts, visit)
    }

    /// The bytes of `range` (region offsets, any start and end) as a
    /// [`ReadStream`](crate::ReadStream) of owned chunks in order, with the
    /// default [`StreamOptions`](crate::StreamOptions): a background stream.
    /// Not a snapshot: a write made while streaming may show in it.
    ///
    /// # Errors
    ///
    /// `NotWritten`: `OutOfBounds` (`range` reversed or past [`Self::size`]),
    /// `StaleGeneration` or `NotReady` (recycled or released),
    /// `PoolExhausted` (too few buffers free under the pool's background
    /// cap), `InvalidOptions`; `Io` if its queue could not be made.
    pub fn read_stream(&self, range: std::ops::Range<u64>) -> Result<crate::ReadStream<P>, Error> {
        self.read_stream_with(range, crate::StreamOptions::default())
    }

    /// [`Self::read_stream`] with `opts`.
    ///
    /// # Errors
    ///
    /// As [`Self::read_stream`].
    pub fn read_stream_with(
        &self,
        range: std::ops::Range<u64>,
        opts: crate::StreamOptions,
    ) -> Result<crate::ReadStream<P>, Error> {
        let sr = self.stream_range(range)?;
        self.store.prefetch(&[sr], opts)
    }

    /// `range` as one range for [`Store::prefetch`](crate::Store::prefetch),
    /// checked now as [`Self::read_stream`] checks it.
    ///
    /// # Errors
    ///
    /// As [`Self::read_stream`]: `OutOfBounds`, `StaleGeneration`,
    /// `NotReady`.
    pub fn stream_range(
        &self,
        range: std::ops::Range<u64>,
    ) -> Result<crate::StreamRange<'_, P>, Error> {
        self.state
            .gate
            .live()
            .map_err(|why| retired_error(why, &self.state))?;
        if range.start > range.end || range.end > self.state.map.len() {
            return Err(not_written(
                NotWrittenCause::OutOfBounds,
                crate::io::ctx_range(&self.state, range.start, range.end),
            ));
        }
        Ok(crate::StreamRange::new(&self.store, &self.state, range))
    }

    /// Block size: writes must be whole blocks.
    #[must_use]
    pub fn block_size(&self) -> u64 {
        self.store.inner.layout.block()
    }

    /// The size of the data area in bytes, as provisioned or grown: not how
    /// much was written.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.state.map.len()
    }

    /// How far the data area can grow without new space: the region's
    /// capacity in bytes (the sum of its extents).
    #[must_use]
    pub fn capacity(&self) -> u64 {
        self.state.map.capacity()
    }

    /// Grows the data area to at least `new_size` bytes (rounded up to the
    /// block size): the new range is filled, flushed and verified before
    /// one table page write commits the new size (spec §12). Within the
    /// capacity nothing else moves; past it the region gains one extent of
    /// at least 1 MiB and an eighth of its capacity (after its last one
    /// when that space is free), listed in its header before the commit.
    /// Returns the new size; on a writable store a size at most the current
    /// one writes nothing and returns it. Positions and tickets taken
    /// before stay valid.
    ///
    /// # Errors
    ///
    /// `Unsupported` in container format 1; `NotWritten` (`TooLarge` past
    /// 2^32 blocks; `ReadOnly`; `Frozen` while a table page is stale or
    /// lost; `NotReady` if the filled range does not verify;
    /// `StaleGeneration` for a recycled region; `MayBeOlder` while
    /// [`Self::may_be_older`] says so; `QueueFull`); `NoSpace`
    /// (`RegionLimit` for a capped region, `Extents` when its header lists
    /// as many extents as it can hold, `Caller` past the tag's cap,
    /// `Growth` when the device runs out); `Io` if the range could not be
    /// probed or allocated; `Corruption` for metadata that does not decode;
    /// `Poisoned`; `DurabilityUnknown` (a fill, a flush, the header or the
    /// page write failed after submission: poisoned).
    pub fn grow(&self, new_size: u64) -> Result<u64, Error> {
        let _pass = self.pass()?;
        self.store.grow_region2(&self.state, new_size)
    }
}

impl core::fmt::Debug for LiveRegion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Region")
            .field("name", &self.name.as_str())
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("generation", &self.generation)
            .field("size", &self.map.len())
            .finish()
    }
}

impl<P: Platform> core::fmt::Debug for AppendRegion<P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("AppendRegion").field(&*self.state).finish()
    }
}

impl<P: Platform> core::fmt::Debug for PageRegion<P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("PageRegion").field(&*self.state).finish()
    }
}
