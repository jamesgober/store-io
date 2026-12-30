//! The simple API on the operating system's native backend.

use std::path::Path;

use store_io_core::decide::{Trust, decide};
use store_io_core::error::{Error, ErrorContext, Named, NotWrittenCause, Op, OsError, ReserveTag};
use store_io_platform::{FileName, LinuxTier, Platform};

use crate::observe::Snapshot;
use crate::submit::{IoBuf, Rejected, SubmitterConfig, WriteMode};
use crate::{
    BatchError, ClassDecision, CommitHold, CopyCheck, CopyOptions, CopyReport, DirectoryReceipt,
    DomainStats, DurabilityClass, DurableReceipt, Each, ExportError, ExportOptions, ExportReport,
    ExportSink, FileSinkOptions, FileSourceOptions, FirstCause, HealthReport, ImportError,
    ImportOptions, ImportReport, ImportSource, IoPath, NativePlatform, Outstanding, Probe,
    QosReport, RegionEntry, RegionId, RegionOptions, RegionPos, Repair, SetStats, ShadowOptions,
    SpaceReport, StoreOptions, StoreReport, StoreSinkOptions, StreamOptions, SwapOptions,
    SwapReport, UnavailableRegion, UnshareReport, VerifyOptions, VolumeId, WriteTicket,
};

/// The native platform on the kernel interface `tier` asks for (only
/// Linux has a choice).
fn platform(tier: LinuxTier) -> Result<NativePlatform, Error> {
    #[cfg(target_os = "linux")]
    {
        NativePlatform::with_tier(tier).map_err(|raw| io(Op::Queue, raw))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = tier;
        Ok(NativePlatform::new())
    }
}

/// Paths accepted by the simple API.
fn path_of<P: AsRef<Path> + ?Sized>(p: &P) -> &Path {
    p.as_ref()
}

/// A region store-io appends to (see [`store_io_engine::AppendRegion`]).
pub type AppendRegion = store_io_engine::AppendRegion<NativePlatform>;
/// A region of caller-addressed blocks (see [`store_io_engine::PageRegion`]).
pub type PageRegion = store_io_engine::PageRegion<NativePlatform>;
/// A region of logical pages changed by transactions (see
/// [`store_io_engine::ShadowRegion`]).
pub type ShadowRegion = store_io_engine::ShadowRegion<NativePlatform>;
/// One version of a shadow region, held for reading (see
/// [`store_io_engine::ShadowSnapshot`]).
pub type ShadowSnapshot = store_io_engine::ShadowSnapshot<NativePlatform>;
/// A transaction on a shadow region (see
/// [`store_io_engine::ShadowTransaction`]).
pub type ShadowTransaction = store_io_engine::ShadowTransaction<NativePlatform>;
/// A small object committed atomically (see [`store_io_engine::Slot`]).
pub type Slot = store_io_engine::Slot<NativePlatform>;
/// Many appends, one barrier (see [`store_io_engine::AppendBatch`]).
pub type AppendBatch = store_io_engine::AppendBatch<NativePlatform>;
/// An append region claimed for write combining (see
/// [`store_io_engine::CombiningRegion`]).
pub type CombiningRegion = store_io_engine::CombiningRegion<NativePlatform>;
/// Many page writes, one barrier (see [`store_io_engine::PageBatch`]).
pub type PageBatch = store_io_engine::PageBatch<NativePlatform>;
/// Space set aside for provisioning (see [`store_io_engine::Reservation`]).
pub type Reservation = store_io_engine::Reservation<NativePlatform>;
/// Many reads and writes in flight from one thread, without blocking (see
/// [`store_io_engine::Submitter`]); from [`Store::submitter`].
pub type Submitter = store_io_engine::Submitter<NativePlatform>;
/// A region's bytes in order as owned chunks (`read_stream` on a region).
pub type ReadStream = store_io_engine::ReadStream<NativePlatform>;

/// One range for `Store::prefetch` (`stream_range` on a region).
pub type StreamRange<'a> = store_io_engine::StreamRange<'a, NativePlatform>;

/// An export written to a directory ([`file_sink`]).
pub type FileSink = store_io_engine::FileSink<NativePlatform>;
/// An export read back from a directory ([`file_source`]).
pub type FileSource = store_io_engine::FileSource<NativePlatform>;
/// An export restored straight into a new store ([`store_sink`]).
pub type StoreSink = store_io_engine::StoreSink<NativePlatform>;

/// A store: one container file in a directory of its own, on one device.
///
/// ```no_run
/// use store_io::{Store, StoreOptions};
///
/// let store = Store::create("data/orders", StoreOptions::default())?;
/// println!("{}", store.report());
/// drop(store);
/// let store = Store::open("data/orders")?;
/// let wal = store.append_region("wal");
/// # let _ = wal;
/// # Ok::<(), store_io::Error>(())
/// ```
#[derive(Clone, Debug)]
pub struct Store(store_io_engine::Store<NativePlatform>);

impl Store {
    /// Creates a new store in `path` (the directory is created if needed).
    /// The device is probed first: unsafe or unverified devices are refused
    /// unless `opts.trust` attests or overrides (and then every receipt is
    /// labelled accordingly).
    ///
    /// # Errors
    ///
    /// `AlreadyExists`, `UnsafeDevice`, `Unverified`, `NoSpace`, `Io`;
    /// `NotWritten(SwapUnfinished)` where a crash cut a [`swap_into`] short.
    pub fn create(path: impl AsRef<Path>, opts: StoreOptions) -> Result<Self, Error> {
        store_io_engine::Store::create(platform(opts.linux_tier)?, path_of(&path), opts).map(Self)
    }

    /// Opens an existing store for writing, with default options. Takes the
    /// ownership lock, waits out a dead owner's writes, and verifies every
    /// region against its header. Append regions must be positioned with
    /// `resume_at` before the first append.
    ///
    /// # Errors
    ///
    /// `NotFound`, `Locked`, `NotWritten(SwapUnfinished)` where a crash cut a
    /// [`swap_into`] short (Windows: run it again), `UnsafeDevice`,
    /// `Unverified`, `Corruption`, `DurabilityUnknown` (a dead owner's writes could not be made
    /// durable), `Io`; `Unsupported(FormatVersion)` for a newer format and for a
    /// store of container format 1 (before 0.5), which opens read-only
    /// ([`Self::open_readonly`]) and moves to format 2 by [`copy_store`]
    /// (`store-io copy`).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(path, StoreOptions::default())
    }

    /// Opens an existing store for writing with explicit options.
    ///
    /// # Errors
    ///
    /// As [`Self::open`].
    pub fn open_with(path: impl AsRef<Path>, opts: StoreOptions) -> Result<Self, Error> {
        store_io_engine::Store::open(platform(opts.linux_tier)?, path_of(&path), opts).map(Self)
    }

    /// Opens an existing store for reading and recovery only: no write
    /// rights, and nothing on disk changes.
    ///
    /// # Errors
    ///
    /// `NotFound`, `Corruption`, `Io`.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_readonly_with(path, StoreOptions::default())
    }

    /// Opens an existing store for reading and recovery only, with
    /// explicit options (for example `linux_tier: LinuxTier::Sync`).
    ///
    /// # Errors
    ///
    /// As [`Self::open_readonly`].
    pub fn open_readonly_with(path: impl AsRef<Path>, opts: StoreOptions) -> Result<Self, Error> {
        store_io_engine::Store::open_readonly(platform(opts.linux_tier)?, path_of(&path), opts)
            .map(Self)
    }

    /// The engine store underneath, for code written on the
    /// [`engine`](crate::engine) crate. That crate is outside the SemVer
    /// promise (`docs/API.md`, section 20), and so is what this returns.
    #[cfg(feature = "engine")]
    #[must_use]
    pub fn engine(&self) -> &store_io_engine::Store<NativePlatform> {
        &self.0
    }
}

/// The calls on an open store.
impl Store {
    /// Exports every region to `sink`, in the store's order: as
    /// [`Self::export_with`] with the default options.
    ///
    /// # Errors
    ///
    /// As [`Self::export_with`].
    pub fn export(&self, sink: &mut dyn ExportSink) -> Result<ExportReport, Box<ExportError>> {
        self.0.export(sink)
    }

    /// Exports the regions `opts` names (all by default) to `sink`: its
    /// `begin` with the header, then for each region its `region`, its
    /// bytes through `data` and its `end_region`, then its `finish`.
    ///
    /// # Errors
    ///
    /// An [`ExportError`] (boxed: it holds the report) with how far it got. Before the sink is
    /// called: `NotWritten(InvalidOptions)` for a region named twice, a
    /// name no region has, a depth out of range, or on a writable open a
    /// region that only a read-only open exports (one of a stale page,
    /// possibly superseded, or at risk: open the store read-only to export
    /// it); `NotWritten(NotReady)` for an unavailable region or an entry
    /// that does not decode, `NotWritten(Frozen)` for a stale or lost table
    /// page (both unless [`ExportOptions::accept_stale_pages`]);
    /// `NotWritten(TooLarge)` for a slot object a format-2 slot cannot
    /// hold; `NotWritten(StaleGeneration)` for a region that changed while
    /// the plan read it; `NotWritten(PoolExhausted)` with too few buffers
    /// free for the stream; `Io` if its queue could not be made. At a
    /// region's turn: `NotWritten(StaleGeneration)` (recycled) or
    /// `NotWritten(NotReady)` (released) since the plan or while it
    /// streams, `NotWritten(TooLarge)` for a slot object committed since
    /// that a format-2 slot cannot hold; a read's errors as a
    /// [`ReadStream`]'s, a media error (`Corruption(MediaError)`, the
    /// range named) among them; `NotWritten(TooManyInFlight)` if the sink
    /// still holds every lent chunk after `settle`. Any error of the sink
    /// (in `sink`).
    pub fn export_with(
        &self,
        sink: &mut dyn ExportSink,
        opts: ExportOptions,
    ) -> Result<ExportReport, Box<ExportError>> {
        self.0.export_with(sink, opts)
    }

    /// Looks up an existing append region.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if no ready append region has that name.
    pub fn append_region(&self, name: &str) -> Result<AppendRegion, Error> {
        self.0.append_region(name)
    }

    /// Provisions a new append region of at least `size` bytes.
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyExists`], [`Error::NoSpace`], or a platform error.
    pub fn provision_append_region(&self, name: &str, size: u64) -> Result<AppendRegion, Error> {
        self.0.provision_append_region(name, size)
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
    ) -> Result<AppendRegion, Error> {
        self.0.provision_append_region_with(name, opts)
    }

    /// Provisions a new append region with the store's
    /// [`StoreOptions::region_defaults`].
    ///
    /// ```no_run
    /// use store_io::{RegionOptions, Store, StoreOptions};
    ///
    /// let opts = StoreOptions::default()
    ///     .with_region_defaults(RegionOptions::default().with_size(1 << 20));
    /// let store = Store::create("data/orders", opts)?;
    /// let log = store.provision_append_region_default("log")?;
    /// assert_eq!(log.size(), 1 << 20);
    /// # Ok::<(), store_io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// As [`Self::provision_append_region_with`];
    /// `NotWritten(InvalidOptions)` when the store has no defaults (before
    /// any other refusal).
    pub fn provision_append_region_default(&self, name: &str) -> Result<AppendRegion, Error> {
        self.0.provision_append_region_default(name)
    }

    /// Provisions a new page region with the store's
    /// [`StoreOptions::region_defaults`].
    ///
    /// # Errors
    ///
    /// As [`Self::provision_append_region_default`].
    pub fn provision_page_region_default(&self, name: &str) -> Result<PageRegion, Error> {
        self.0.provision_page_region_default(name)
    }

    /// Looks up an existing page region.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if no ready page region has that name.
    pub fn page_region(&self, name: &str) -> Result<PageRegion, Error> {
        self.0.page_region(name)
    }

    /// Provisions a new page region of at least `size` bytes.
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyExists`], [`Error::NoSpace`], or a platform error.
    pub fn provision_page_region(&self, name: &str, size: u64) -> Result<PageRegion, Error> {
        self.0.provision_page_region(name, size)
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
    ) -> Result<PageRegion, Error> {
        self.0.provision_page_region_with(name, opts)
    }

    /// Looks up an existing small-object slot.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if no slot has that name.
    pub fn slot(&self, name: &str) -> Result<Slot, Error> {
        self.0.slot(name)
    }

    /// Provisions a new small-object slot. Its capacity is the block size
    /// minus 192 bytes of headers (176 in container format 1), and at most
    /// about 64 KiB whatever the block size ([`Slot::capacity`] says).
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyExists`], [`Error::NoSpace`], or a platform error.
    pub fn provision_slot(&self, name: &str) -> Result<Slot, Error> {
        self.0.provision_slot(name)
    }

    /// Releases the table entry of an unavailable region, one that
    /// [`Self::unavailable_regions`] lists (or, named by its id
    /// `page << 32 | seq`, an entry of a kind this version does not know,
    /// `report().metadata.invalid_entries`: given up deliberately). The
    /// entry's page is written without it (durable on return); the region's
    /// bytes are not touched, and its space becomes free where no other
    /// region's footprint lies. Its name is free again; the repair is
    /// recorded ([`Self::repairs`]). Container format 2.
    ///
    /// # Errors
    ///
    /// `NotFound(Region)` if `id` names no unavailable entry (a usable
    /// region is released with `release`); `NotWritten(Overlap)`, naming a
    /// region whose open-time verdict rests on this entry (section 15 of `docs/FORMAT.md`:
    /// a live region it supersedes, which may read another's bytes, or an
    /// unavailable one it demoted by an overlap or a name): the entry stays
    /// while that region does (repair a demoted one first; a superseded
    /// one is read-only and cannot be released: the way out is a copy of
    /// the store that leaves unavailable entries out, `copy_store`'s
    /// `accept_stale_pages`); `NotWritten(Frozen)` also for a page holding an entry
    /// past its own write that would be kept (repair that one first, when
    /// it can be: one that supersedes a live region cannot, and two on one
    /// page block each other; the way out is then the copy);
    /// `NotWritten(Frozen)` while
    /// allocation is frozen (a table page is stale or lost: free space
    /// cannot be trusted); `NotWritten(ReadOnly)`; `Unsupported(FormatVersion)`
    /// for format 1; `Poisoned`; `DurabilityUnknown` if the page write
    /// failed after submission (the store is then poisoned; the entry may or
    /// may not be gone at the next open).
    pub fn release_unavailable(&self, id: RegionId) -> Result<(), Error> {
        self.0.release_unavailable(id)
    }

    /// Accepts the rollback of stale table pages (section 20 of `docs/FORMAT.md`): for each page
    /// of `pages` that is Unconfirmed (`report().metadata.stale_pages`),
    /// its winner is rewritten byte for byte into its failed slot (even an
    /// unreadable one: writing usually remaps the sector) at the next
    /// `meta_seq`, durably, and read back; once the new copy reads back as
    /// the winner the page counts as Confirmed: whatever its lost commits
    /// held is given up (space they used may be handed out again) and the
    /// extra extents counted allocated for it are free. Every page is
    /// checked before any is written (an error from a check accepts
    /// none). Each accepted page is recorded ([`Self::repairs`]); a
    /// Confirmed page is left as it is.
    ///
    /// Once no page is stale or lost, allocation is no longer frozen
    /// ([`Self::frozen`]) and the regions become writable (not one possibly
    /// superseded, or with a header feature this version may not write).
    /// Not before: a region of an accepted page may be one a lost commit
    /// released, its space then given to a region of another stale page's
    /// lost commit, whose bytes it would overwrite. The same holds across
    /// a reopen: an accepted page's two slots then hold the same payload
    /// (as after a heal), and while any page is stale or lost the open
    /// keeps such a page's regions read-only (also once its older copy is
    /// damaged: any Confirmed page with a damaged older copy counts). A store with a Lost page
    /// stays frozen, the regions of the pages accepted read-only: it is
    /// copied (`copy_store`). An accepted page's `next_seq` counts higher
    /// (raised by the open that found it stale and by each open while its
    /// trace lasts, written by its next commit): the region ids its lost
    /// commit gave out are not given out
    /// again (unless more than 4,096 provisionings failed on that page
    /// between its last two commits). Container format 2.
    ///
    /// # Errors
    ///
    /// `NotWritten(NotReady)` for a Lost page, its slots named (no winner
    /// to keep); `NotWritten(OutOfBounds)` for a page the table does not
    /// have; `NotWritten(Frozen)` for a page holding an entry whose
    /// `footprint_seq` is past the page's own write, the entry named (the
    /// rewrite would change how the next open counts it, and no repair
    /// runs while allocation is frozen: such a store is copied).
    /// `Corruption(MediaError)` if the page does not read back with both
    /// slots Valid and the same, and `Io` if it does not read: the write was
    /// durable, so the store is poisoned (what the next open finds is the
    /// page's state: Confirmed if the new copy reads, else stale, to be
    /// accepted again). `NotWritten(ReadOnly)`; `Unsupported(FormatVersion)`
    /// for format 1; `Poisoned`; `DurabilityUnknown` if the write failed
    /// after submission (the store poisoned; at the next open the page is
    /// still stale, or Confirmed if the new copy reached the media).
    pub fn accept_page_rollback(&self, pages: &[u32]) -> Result<(), Error> {
        self.0.accept_page_rollback(pages)
    }

    /// Looks up a shadow region (`docs/FORMAT.md` section 22).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if no ready shadow region has that name;
    /// `Corruption` naming the region if the table names it but the open
    /// could not use it ([`Store::unavailable_regions`]); a page,
    /// append or slot region of that name is not found here.
    pub fn shadow_region(&self, name: &str) -> Result<ShadowRegion, Error> {
        self.0.shadow_region(name)
    }

    /// Provisions a shadow region of `pages` logical pages of the store's
    /// block size, with the default reserve ([`ShadowOptions`]).
    ///
    /// # Errors
    ///
    /// As [`Self::provision_shadow_region_with`].
    pub fn provision_shadow_region(&self, name: &str, pages: u32) -> Result<ShadowRegion, Error> {
        self.0.provision_shadow_region(name, pages)
    }

    /// Provisions a shadow region as `opts` say (`docs/FORMAT.md` section
    /// 22): one extent of N physical pages, written whole with the store's
    /// fill pattern, made durable and verified; then both header slots
    /// with its first root (version 1, every page unwritten, reading as
    /// zeros); then the table entry, its commit. A crash before the commit
    /// leaves no region; after it, the whole region.
    ///
    /// # Errors
    ///
    /// `NotWritten(ReadOnly)` on a read-only store; `Poisoned`;
    /// `Unsupported(FormatVersion)` in container format 1;
    /// `NotWritten(InvalidOptions)` or `NotWritten(TooLarge)` for options
    /// the format refuses ([`ShadowOptions`]); `NotWritten(InvalidName)`;
    /// [`Error::AlreadyExists`] for a name any region (or an unavailable
    /// one) holds; `NoSpace`; `NotWritten(Frozen)` when the table page
    /// that would hold its entry is not confirmed;
    /// `NotWritten(PoolExhausted)` when the free page bitmap cannot be had;
    /// or a platform error.
    pub fn provision_shadow_region_with(
        &self,
        name: &str,
        opts: ShadowOptions,
    ) -> Result<ShadowRegion, Error> {
        self.0.provision_shadow_region_with(name, opts)
    }

    /// Bytes a region of `data_size` data bytes occupies in the container:
    /// the data size rounded up to the block, plus two header blocks.
    #[must_use]
    pub fn extent_of(&self, data_size: u64) -> Option<u64> {
        self.0.extent_of(data_size)
    }

    /// Sets (or with `None` removes) the hard cap of `tag`: the most bytes
    /// its regions and reservations may hold together. Caps live in memory;
    /// set them again after every open.
    pub fn set_cap(&self, tag: u32, cap: Option<u64>) {
        self.0.set_cap(tag, cap)
    }

    /// Reserves `bytes` for later provisioning under `tag`: checks the tag's
    /// cap and grows the container so that provisioning from the reservation
    /// cannot run out of space.
    ///
    /// # Errors
    ///
    /// `NoSpace { tag }` if the cap or the file system is exceeded (nothing
    /// changes and nothing is poisoned); `NotWritten(ReadOnly)`; `Poisoned`;
    /// `Io` for other allocation failures.
    pub fn reserve_for(&self, tag: u32, bytes: u64) -> Result<Reservation, Error> {
        self.0.reserve_for(tag, bytes)
    }

    /// Where space goes: the container, regions, released extents,
    /// reservations, and usage per tag.
    #[must_use]
    pub fn space(&self) -> SpaceReport {
        self.0.space()
    }

    /// The oldest operation still in flight on the store's queues (shared,
    /// parallel and flush), among its writes and flushes made without a
    /// queue, and on its submitters, or `None` when all are idle. O(queues + submitters), no I/O; reads the platform's coarse
    /// clock once. A submitter's operation counts until its completion is
    /// processed by `reap` or `wait`, a read stream's until `next()`
    /// collects it.
    ///
    /// The age counts from the first call that saw the operation, so a
    /// watchdog calling this every second learns of a hung device within a
    /// second of its deadline.
    #[must_use]
    pub fn oldest_outstanding(&self) -> Option<Outstanding> {
        self.0.oldest_outstanding()
    }

    /// The failure that poisoned the store, if one has: every write and
    /// barrier fails with `Poisoned` from then on. A cheap check, for a
    /// health probe or a monitor.
    #[must_use]
    pub fn poisoned(&self) -> Option<FirstCause> {
        self.0.poisoned()
    }

    /// Asks the drive for its health now, and says what is known.
    ///
    /// A store classed `PowerSafe` rests on the drive's word that the
    /// backup of its cache works. While the store is open the drive is
    /// asked again by durable writes, at least ten seconds apart; this asks
    /// at once and waits for the answer, however long the drive takes. If
    /// the backup has failed, and the store was opened without
    /// [`Trust`](crate::Trust) for such a drive, the store takes no more
    /// writes from here on; it goes on reading. Of any other store nothing
    /// is asked: [`HealthState::NotNeeded`](crate::HealthState::NotNeeded).
    #[must_use]
    pub fn health(&self) -> HealthReport {
        self.0.health()
    }

    /// Event counters and sampled per-stage latencies since this handle was
    /// opened. With feature `observe` off (the default) nothing is recorded
    /// and the snapshot is all zeros.
    #[must_use]
    pub fn observe(&self) -> Snapshot {
        self.0.observe()
    }

    /// What the store learned about its device and what it decided, as
    /// the open found it (never changed after: what repairs change since
    /// is in [`Self::unavailable_regions`], [`Self::frozen`] and
    /// [`Self::repairs`]).
    #[must_use]
    pub fn report(&self) -> &StoreReport {
        self.0.report()
    }

    /// Keeps this store's device group's commits active until the hold
    /// drops, so background work on the device (scans,
    /// copies, background `Submitter`s, of this store or another on the
    /// device) stays paced at one piece in flight per call. For a layer
    /// that commits rarely but needs every commit fast: it holds one while
    /// its transactions are open and drops it when idle. The cost: while a
    /// hold lives, background work runs at the paced rate.
    pub fn commit_hold(&self) -> CommitHold {
        self.0.commit_hold()
    }

    /// This store's device pacing now: whether pacing is on, whether the
    /// device's commits are active, the budget, the background pieces in
    /// flight in the device group.
    #[must_use]
    pub fn qos(&self) -> QosReport {
        self.0.qos()
    }

    /// The kernel interface the store's I/O uses now, and why: as
    /// [`StoreReport::io`], with every queue made since counted (a ring the
    /// kernel refused for a `Submitter` or a parallel lane, and what
    /// served instead).
    #[must_use]
    pub fn io_path(&self) -> IoPath {
        self.0.io_path()
    }

    /// The volume identity.
    #[must_use]
    pub fn volume(&self) -> VolumeId {
        self.0.volume()
    }

    /// Poisons the device domain (for a caller's watchdog that decided the
    /// device is hung). Every later write and barrier fails with
    /// [`Error::Poisoned`]; reads keep working.
    pub fn poison(&self) {
        self.0.poison()
    }

    /// Flush-sharing counters of the device domain.
    #[must_use]
    pub fn domain_stats(&self) -> DomainStats {
        self.0.domain_stats()
    }

    /// Worker threads in the submit pool that runs this store's page batches
    /// and large reads concurrently, once this store's first such call has
    /// started its parallel queues (and still `None` if they could not be
    /// started); `None` before that, or on a backend that needs no pool (IOCP, the
    /// simulator).
    #[must_use]
    pub fn submit_pool_threads(&self) -> Option<usize> {
        self.0.submit_pool_threads()
    }

    /// The ready regions.
    #[must_use]
    pub fn regions(&self) -> Vec<RegionEntry> {
        self.0.regions()
    }

    /// Regions the region table names that open could not use, with the
    /// reason, less any repaired since. Empty for a healthy store.
    /// Their names stay reserved.
    #[must_use]
    pub fn unavailable_regions(&self) -> Vec<UnavailableRegion> {
        self.0.unavailable_regions()
    }

    /// Whether allocation is frozen now (format 2: a table page is stale
    /// or lost: section 14 of `docs/FORMAT.md`): no provisioning, no growth beyond
    /// capacity, no release, no repair. `report().metadata.frozen` is what
    /// the open found.
    #[must_use]
    pub fn frozen(&self) -> bool {
        self.0.frozen()
    }

    /// What this handle's repairs and accepts did, in order
    /// ([`Self::release_unavailable`], [`Self::accept_page_rollback`]): the
    /// store's log of them, for the caller to record. The library prints
    /// nothing.
    #[must_use]
    pub fn repairs(&self) -> Vec<Repair> {
        self.0.repairs()
    }

    /// The bytes of several ranges, of this store's regions, as one
    /// [`ReadStream`] on one queue: each range in the order given, each in
    /// offset order ([`Chunk::range_index`](crate::Chunk::range_index) says which; overlapping ranges are
    /// read twice; no range, an empty stream). An append region's range was
    /// clamped to its durable prefix when it was made. Each region's gate is
    /// checked again here and as the stream reads it: a retire of a region
    /// ends the stream before any more of that region's reads are
    /// delivered. An error tied to no read (`TooManyInFlight`, a failed
    /// wait, `Interrupted`) names the range being read ahead.
    ///
    /// # Errors
    ///
    /// `NotWritten`: `ForeignPosition` (a range of another store, or of
    /// another open of this one), `StaleGeneration` or `NotReady` (a region
    /// recycled or released), `PoolExhausted`, `InvalidOptions`; `Io` if
    /// its queue could not be made.
    pub fn prefetch(
        &self,
        ranges: &[StreamRange<'_>],
        opts: StreamOptions,
    ) -> Result<ReadStream, Error> {
        self.0.prefetch(ranges, opts)
    }

    /// A [`Submitter`] for this thread, with its own queue of
    /// `cfg.depth` operations (1 to [`MAX_DEPTH`](crate::submit::MAX_DEPTH)).
    ///
    /// # Errors
    ///
    /// `Io` if the platform could not create the queue.
    pub fn submitter(&self, cfg: SubmitterConfig) -> Result<Submitter, Error> {
        self.0.submitter(cfg)
    }

    /// Gives the container blocks of its own where it shares them with
    /// another file (a reflink copy, a range clone), the bytes
    /// unchanged: later overwrites there no longer allocate. A store whose
    /// open found sharing ([`StoreReport::shared`])
    /// runs at `FlushRequired` at most; after an unshare that reports
    /// `shared_after == No`, the next open can decide its class again.
    ///
    /// Runs in pieces as a background call on the store's device group,
    /// beside the store's other work; the container's extent map is read
    /// before, per piece, and after. It allocates, so it can run out of
    /// space; a failure part way leaves the bytes as they were, and what
    /// was unshared before it is made durable all the same. Where the file
    /// system never shares blocks or copies on write anyway, it does
    /// nothing and reports `NotAsked`.
    ///
    /// # Errors
    ///
    /// `NotWritten(ReadOnly)` on a read-only store; `Poisoned` (also when
    /// another operation poisons the store meanwhile: no piece and no
    /// flush follows); `Unsupported { what: Unshare }` where the platform
    /// or file system has no unshare; `NoSpace` when the file system runs
    /// out of space; `DurabilityUnknown` if the flush fails (the store is
    /// then poisoned, as for any failed flush); `Io` for any other failure.
    pub fn unshare(&self) -> Result<UnshareReport, Error> {
        self.0.unshare()
    }
}

/// Outside the SemVer promise, as the feature `engine` is.
#[cfg(feature = "engine")]
impl From<store_io_engine::Store<NativePlatform>> for Store {
    fn from(s: store_io_engine::Store<NativePlatform>) -> Self {
        Self(s)
    }
}

/// Outside the SemVer promise, as the feature `engine` is.
#[cfg(feature = "engine")]
impl From<Store> for store_io_engine::Store<NativePlatform> {
    fn from(s: Store) -> Self {
        s.0
    }
}

/// Stores on several devices, made durable together.
///
/// ```no_run
/// use store_io::{Store, StoreSet};
///
/// let set = StoreSet::new([Store::open("data/a")?, Store::open("index/b")?])?;
/// for store in &set {
///     println!("{}", store.report());
/// }
/// # Ok::<(), store_io::Error>(())
/// ```
#[derive(Debug)]
pub struct StoreSet {
    set: store_io_engine::StoreSet<NativePlatform>,
    /// The same handles as the set's, in its order, as [`Store`]s.
    stores: Vec<Store>,
}

impl StoreSet {
    /// A set of writable stores (each a handle the caller keeps too). Stores
    /// on one device are allowed, and flushed separately.
    ///
    /// # Errors
    ///
    /// `NotWritten`: `InvalidOptions` for more than
    /// [`MAX_SET_STORES`](crate::MAX_SET_STORES) stores; `ReadOnly` for a
    /// read-only store; `Overlap` for the same open store twice, or two
    /// stores with one volume id (a container copied by another tool: a
    /// receipt could not name which).
    pub fn new(stores: impl IntoIterator<Item = Store>) -> Result<Self, Error> {
        let stores: Vec<Store> = stores.into_iter().collect();
        let set = store_io_engine::StoreSet::new(stores.iter().map(|s| s.0.clone()))?;
        Ok(Self { set, stores })
    }

    /// The stores, in set order.
    pub fn iter(&self) -> StoreSetIter<'_> {
        StoreSetIter(self.stores.iter())
    }

    /// The number of stores.
    #[must_use]
    pub fn len(&self) -> usize {
        self.set.len()
    }

    /// Whether the set has no store.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// Whether stores `i` and `j` share no physical device, read afresh
    /// (a volume moved online changes it): false
    /// when either identity is incomplete. `None`: the set has no store `i`,
    /// or none `j`.
    #[must_use]
    pub fn distinct(&self, i: usize, j: usize) -> Option<bool> {
        self.set.distinct(i, j)
    }

    /// Writes `bytes` once into each of `regions`, a copy on each device:
    /// one result per copy, in `regions`' order. The copies are
    /// written one after another, in set order, each by its store's own
    /// blocking append (one lane held at a time, so dittos naming stores in
    /// different orders cannot deadlock); a copy's failure is its store's
    /// (a write failing after submission poisons that store). Make them
    /// durable with [`Self::barrier`], which flushes the stores in
    /// parallel. The quorum is the caller's.
    ///
    /// Every pair of the regions' stores must be on distinct devices, read
    /// afresh ([`Self::distinct`]): two regions of one store, or stores
    /// whose devices' identities are incomplete, are refused. (One region
    /// has no pair: it is written as an `append` would be; none writes
    /// nothing.) A copy its own region refuses (too large, say) is that
    /// copy's result.
    ///
    /// # Errors
    ///
    /// Before any write: `NotWritten(ForeignPosition)` for a region of no
    /// store in the set, `NotWritten(SameDevice)` unless every pair is
    /// distinct.
    pub fn ditto(
        &self,
        regions: &[&AppendRegion],
        bytes: &[u8],
    ) -> Result<Each<WriteTicket>, Error> {
        self.set.ditto(regions, bytes)
    }

    /// [`Self::ditto`] for pages: `bytes` written at each position, each
    /// position's region on a distinct device.
    ///
    /// # Errors
    ///
    /// As [`Self::ditto`]; also before any write, a position its region
    /// refuses (`ForeignPosition`, `StaleGeneration`, `OutOfBounds`,
    /// `Misaligned`, `Empty`).
    pub fn ditto_pages(
        &self,
        writes: &[(&PageRegion, RegionPos)],
        bytes: &[u8],
    ) -> Result<Each<WriteTicket>, Error> {
        self.set.ditto_pages(writes, bytes)
    }

    /// What the set's barriers did so far.
    #[must_use]
    pub fn stats(&self) -> SetStats {
        self.set.stats()
    }

    /// Makes every ticket durable, each store flushed at most once and the
    /// flushes in parallel; every store is flushed even if one fails.
    /// Returns the receipts in ticket order.
    ///
    /// Like [`AppendRegion::sync_through`], a ticket behind the calling
    /// thread's own unreaped [`Submitter`] appends waits for completions only
    /// that thread can reap.
    ///
    /// # Errors
    ///
    /// The first failing ticket's error (see [`Self::barrier_each`]).
    pub fn barrier(&self, tickets: &[&WriteTicket]) -> Result<Vec<DurableReceipt>, Error> {
        self.set.barrier(tickets)
    }

    /// [`Self::barrier`] with one result per ticket, for a caller deciding a
    /// quorum: a store's failure is its own (its flush failing poisons that
    /// store only), and the others' receipts stand.
    ///
    /// # Errors
    ///
    /// The outer error only for a ticket of no store in the set
    /// (`NotWritten(ForeignPosition)`), before anything is flushed. Per
    /// ticket: `NotWritten(NotReady)` for a region since released,
    /// `NotWritten(StaleGeneration)` for one since recycled, `Poisoned`,
    /// `DurabilityUnknown` if its store's flush failed (a flush handed to
    /// its store's flush thread may instead answer `Poisoned`, the failed
    /// flush as its first cause, when the call sees the poison first).
    pub fn barrier_each(&self, tickets: &[&WriteTicket]) -> Result<Each<DurableReceipt>, Error> {
        self.set.barrier_each(tickets)
    }

    /// [`AppendRegion::append_after`] with dependencies on any store of the
    /// set checked as that region's own store's are (each matched to its
    /// store by volume, its region held from the append's lane through its
    /// reservation, the holds taken in set order).
    ///
    /// # Errors
    ///
    /// `NotWritten(ForeignPosition)` before any work if `region` is of no
    /// store in the set; else as [`AppendRegion::append_after`].
    pub fn append_after(
        &self,
        region: &AppendRegion,
        deps: &[DurableReceipt],
        bytes: &[u8],
    ) -> Result<WriteTicket, Error> {
        self.set.append_after(region, deps, bytes)
    }

    /// [`PageRegion::write_after`] with dependencies on any store of the set
    /// (as [`Self::append_after`]).
    ///
    /// # Errors
    ///
    /// `NotWritten(ForeignPosition)` before any work if `region` is of no
    /// store in the set; else as [`PageRegion::write_after`].
    pub fn write_after(
        &self,
        region: &PageRegion,
        deps: &[DurableReceipt],
        pos: RegionPos,
        bytes: &[u8],
    ) -> Result<WriteTicket, Error> {
        self.set.write_after(region, deps, pos, bytes)
    }
}

/// Dependencies across devices, through a submitter.
impl StoreSet {
    /// [`Submitter::append_after`](store_io_engine::Submitter::append_after)
    /// with dependencies on any store of the set (data through a submitter
    /// on one device, the pointer through one on another).
    ///
    /// # Errors
    ///
    /// `NotWritten(ForeignPosition)`, with the buffer and before any work,
    /// unless the submitter's store is in the set (so its own store's
    /// dependencies are always checked); else as the submitter's call.
    pub fn submit_append_after(
        &self,
        submitter: &mut Submitter,
        region: &AppendRegion,
        deps: &[DurableReceipt],
        buf: IoBuf,
        mode: WriteMode,
        tag: u64,
    ) -> Result<RegionPos, Rejected> {
        self.set
            .submit_append_after(submitter, region, deps, buf, mode, tag)
    }

    /// [`Submitter::write_after`](store_io_engine::Submitter::write_after)
    /// with dependencies on any store of the set.
    ///
    /// # Errors
    ///
    /// As [`Self::submit_append_after`].
    #[allow(clippy::too_many_arguments)]
    pub fn submit_write_after(
        &self,
        submitter: &mut Submitter,
        region: &PageRegion,
        deps: &[DurableReceipt],
        pos: RegionPos,
        buf: IoBuf,
        mode: WriteMode,
        tag: u64,
    ) -> Result<(), Rejected> {
        self.set
            .submit_write_after(submitter, region, deps, pos, buf, mode, tag)
    }
}

impl core::ops::Index<usize> for StoreSet {
    type Output = Store;

    fn index(&self, i: usize) -> &Store {
        &self.stores[i]
    }
}

impl<'a> IntoIterator for &'a StoreSet {
    type Item = &'a Store;
    type IntoIter = StoreSetIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// The stores of a [`StoreSet`], in set order ([`StoreSet::iter`]).
#[derive(Debug, Clone)]
#[must_use = "iterators do nothing unless consumed"]
pub struct StoreSetIter<'a>(core::slice::Iter<'a, Store>);

impl<'a> Iterator for StoreSetIter<'a> {
    type Item = &'a Store;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl DoubleEndedIterator for StoreSetIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back()
    }
}

impl ExactSizeIterator for StoreSetIter<'_> {}

impl core::iter::FusedIterator for StoreSetIter<'_> {}

/// A directory of small files, each replaced atomically and durably.
///
/// ```no_run
/// use store_io::{Directory, DirectoryOptions};
///
/// let opts = DirectoryOptions::default().with_create(true);
/// let dir = Directory::open_with("data/meta", opts)?;
/// dir.replace("CURRENT", b"MANIFEST-000042")?;
/// assert_eq!(dir.read("CURRENT")?, b"MANIFEST-000042");
/// # Ok::<(), store_io::Error>(())
/// ```
#[derive(Debug)]
pub struct Directory(store_io_engine::Directory<NativePlatform>);

impl Directory {
    /// Opens the existing directory `path` with the default options. On
    /// Windows it finishes a replace that a crash cut short, where it can
    /// (a file left as `<name>.sio????` gets its name).
    ///
    /// # Errors
    ///
    /// `NotFound`, `Io`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(path, crate::DirectoryOptions::default())
    }

    /// Opens `path` as `opts` say: created if absent, with other trust
    /// inputs, open budget or largest object.
    ///
    /// # Errors
    ///
    /// As [`Self::open`]; `NotWritten(InvalidOptions)` for an open budget
    /// of 0.
    pub fn open_with(path: impl AsRef<Path>, opts: crate::DirectoryOptions) -> Result<Self, Error> {
        store_io_engine::Directory::open(platform(LinuxTier::Auto)?, path_of(&path), &opts)
            .map(Self)
    }

    /// The largest object this handle writes or reads.
    #[must_use]
    pub fn max_object(&self) -> u64 {
        self.0.max_object()
    }

    /// The durability class of the directory's device, once a file has been
    /// opened through this handle.
    #[must_use]
    pub fn class(&self) -> Option<DurabilityClass> {
        self.0.class()
    }

    /// Asks the drive for its health now, and says what is known, as
    /// [`Store::health`] does for a store. A change asks for it too, at
    /// most every ten seconds. Before the first `replace` has probed the
    /// device nothing is asked
    /// ([`HealthState::NotNeeded`](crate::HealthState::NotNeeded)).
    #[must_use]
    pub fn health(&self) -> HealthReport {
        self.0.health()
    }

    /// The class decision (evidence, reasons, label), once probed.
    #[must_use]
    pub fn decision(&self) -> Option<&ClassDecision> {
        self.0.decision()
    }

    /// Replaces the file `name` with `data`, atomically and durably: after
    /// any crash the file holds exactly the old or exactly the new bytes, and
    /// once this returns, exactly the new ones. One replace runs at a time in
    /// the directory: while another handle or process is replacing, this
    /// fails `Locked` with nothing written (the caller retries). Every
    /// writer must take the lock for that to hold: a process of a version
    /// before 0.5 does not. The lock is the file `.sio-lock` in the
    /// directory, created on first use and kept; delete it only while no
    /// `Directory` is open on the directory (an open handle keeps locking
    /// the file it opened, so a new one beside it splits the writers).
    ///
    /// On Windows file systems without POSIX rename semantics (FAT, some
    /// network shares), a rename over a file still open fails: this handle
    /// closes its own cached handle on the name first, but a read of the
    /// name in flight on another thread, or another handle's cache, makes
    /// the rename fail and poisons the handle. NTFS and ReFS are not
    /// affected.
    ///
    /// # Errors
    ///
    /// `Locked` while another handle or process replaces in the directory;
    /// `Io(Lock)` if the file system cannot lock at all.
    /// `NotWritten(InvalidName)` for a name that could resolve to another
    /// file: longer than 247 bytes; shaped like a Windows short name (`~`
    /// and digits) or a Windows device name; and, compared as a
    /// case-insensitive file system compares names (case folded, ignorable
    /// code points dropped), empty, ending in `.` or a space, or the
    /// directory's own `.sio-lock`, a name ending in `.sio-tmp`, or one a
    /// replaced file has for a moment on Windows (`CURRENT.sio9pvx`: the
    /// name, `.sio` and four characters computed from the name).
    /// `Unsupported(DirectoryFlush)` or `Io(SyncDir)` when the directory
    /// cannot be flushed (found at open; nothing is written).
    /// `NotWritten(TooLarge)` for `data` longer than [`Self::max_object`].
    /// `NotWritten`, `UnsafeDevice`, `Unverified`, `NoSpace` or `Io` before
    /// anything reached the device (the target is untouched).
    /// `NotWritten(NameBusy)` (Windows, a local NTFS or ReFS volume) when
    /// another handle or process holds the name: the rename over it failed
    /// and changed nothing, the new file is removed, and the handle is not
    /// poisoned; replace again. (Where the new file cannot be removed, held
    /// open too, it is `DurabilityUnknown`: it would become the file once
    /// the old one is gone.) The one that holds the name has the file open without
    /// sharing deletes, or it is removing it: a removed name stays until
    /// the remover's handle closes. On any other file system that failure
    /// is `DurabilityUnknown`: one that replaces in steps may have changed
    /// something first. `NotWritten(AccessDenied)`, on the same volumes and
    /// as harmless, when the system refuses the rename, as over a read-only
    /// file.
    /// `DurabilityUnknown` if a write, the length update or the flush of the
    /// new bytes failed (the target is untouched) or anything else from the
    /// rename on failed (the directory may name either version); the handle
    /// is then poisoned and later changes fail with `Poisoned`.
    pub fn replace(&self, name: &str, data: &[u8]) -> Result<DirectoryReceipt, Error> {
        self.0.replace(name, data)
    }

    /// Replaces many files with one directory flush: every new file written
    /// and flushed, then every rename in the batch's order, then one flush
    /// of the directory. Each file ends whole, old or new, as with
    /// [`Self::replace`], but the batch is **not atomic across files**: a
    /// crash may leave some renamed and some not. Once this returns `Ok`,
    /// every file holds its new bytes durably. An empty batch writes
    /// nothing (on a poisoned handle it returns `Poisoned`).
    ///
    /// The batch holds the directory's change lock throughout, as
    /// [`Self::replace`] does. Where the platform renames by name (Linux,
    /// macOS) each new file is closed once flushed; where it renames by
    /// handle (Windows) each stays open until its rename, so a batch holds
    /// one open file per item there. The legacy-rename limit of
    /// [`Self::replace`] applies to each rename.
    ///
    /// A name given twice is refused, compared folded and then with each
    /// character's Unicode uppercase lowercased (`Ä` and `ä`, `ς` and `σ`,
    /// `µ` and `μ` are one name; `ß` and `ss` are too, even on a
    /// case-sensitive file system). Two spellings of one
    /// name under Unicode normalization (`é` as one code point and as `e`
    /// and a combining accent) are not detected: on a file system that
    /// treats them as one file, the batch leaves that file whole, holding
    /// one of the two items' bytes, and may fail its later rename and
    /// poison the handle.
    ///
    /// # Errors
    ///
    /// A [`BatchError`]: the error and the renames done. Every error before
    /// the first rename has `renamed` 0 and leaves every target untouched.
    /// Refused before anything is written: a name refused as
    /// [`Self::replace`] refuses it (`NotWritten(InvalidName)`); a name
    /// given twice (`NotWritten(InvalidOptions)`); an item longer than
    /// [`Self::max_object`] (`NotWritten(TooLarge)`); `Poisoned`,
    /// `Unsupported(DirectoryFlush)` and `Io(SyncDir)` as for
    /// [`Self::replace`] (an empty batch too). Then, with nothing renamed:
    /// `Locked` or `Io(Lock)`; `Io(Open)` opening an existing `.sio-lock`;
    /// `Io(Create)` creating a new file; `UnsafeDevice`, `Unverified` or
    /// `Io(Probe)` from the device check; `NoSpace` or `Io(Allocate)`
    /// allocating; `Io(Open | Rename | Unlink)` for a leftover of a crash
    /// that cannot be finished first (Windows);
    /// `NotWritten(PoolExhausted)` or `NotWritten(QueueFull)`;
    /// `Io(Write)` when a write's submission is refused (nothing was
    /// written; the handle is not poisoned); `Poisoned` if the handle was
    /// poisoned meanwhile. A rename meeting a name held by another
    /// handle or process (Windows, as for [`Self::replace`]), or one it
    /// refuses access to (`AccessDenied` in place of `NameBusy`
    /// below), changed nothing; no later item is renamed, their new files are cleaned up,
    /// and the handle is not poisoned: `NotWritten(NameBusy)` with
    /// `renamed` 0 (no target changed), else `PartlyApplied { done:
    /// renamed, cause: NameBusy }`, the `renamed` items before it flushed
    /// first, so new and durable (a failed flush of those is
    /// `DurabilityUnknown`). `DurabilityUnknown`,
    /// poisoning the handle: a failed or short write completion, a failed
    /// length update or flush of a new file (`renamed` 0), or any other
    /// failure from the first rename on (`renamed` saying how far the
    /// renames got).
    pub fn replace_batch(&self, items: &[(&str, &[u8])]) -> Result<DirectoryReceipt, BatchError> {
        self.0.replace_batch(items)
    }

    /// Drops the handle `read` keeps for `name`, if any, and for every name
    /// that may be the same file: equal with case folded and ignorable code
    /// points dropped; every non-ASCII name; and, when `name` has a
    /// non-ASCII character, every name (non-ASCII case, normalization and
    /// compatibility forms differ by file system, so this drops more than it
    /// must). Use it after `name` was changed other
    /// than through this handle (another handle, another process), which
    /// the cache cannot see. A read in flight keeps its own handle.
    pub fn forget(&self, name: &str) {
        self.0.forget(name)
    }

    /// Reads the whole file `name` (direct I/O: never the OS page cache).
    ///
    /// The file is kept open for the next read, at most
    /// [`DirectoryOptions::open_budget`](crate::DirectoryOptions::open_budget) files, the least recently used
    /// closed first, until a `replace`, `replace_batch` or `remove` of the
    /// name through this handle, or [`Self::forget`]. A change made any
    /// other way is not seen until then: a cached read makes no lookup by
    /// name.
    ///
    /// On Windows, after a crash between the two steps of a replace, it
    /// reads the new file under its other name ([`Self::replace`]) and
    /// changes nothing. While another handle removes the name and a third
    /// replaces it, that can be a file whose replace is then refused.
    ///
    /// # Errors
    ///
    /// `NotFound`; `Corruption(MediaError)` for an unreadable range;
    /// `NotWritten(InvalidName)` as for [`Self::replace`];
    /// `NotWritten(TooLarge)` for a file longer than [`Self::max_object`]
    /// (nothing allocated); `Io`.
    pub fn read(&self, name: &str) -> Result<Vec<u8>, Error> {
        self.0.read(name)
    }

    /// Removes the file `name` durably (unlink, then flush the directory).
    ///
    /// # Errors
    ///
    /// `Unsupported(DirectoryFlush)` or `Io(SyncDir)` when the directory
    /// cannot be flushed (nothing changed); `NotFound` (nothing changed);
    /// `NotWritten(NameBusy)` when another program has the file open without
    /// sharing deletes (Windows, a local NTFS or ReFS volume; nothing
    /// changed, the handle not poisoned; remove again);
    /// `NotWritten(AccessDenied)`, in the same way, for a read-only file;
    /// `DurabilityUnknown` if the unlink or the directory flush failed (the
    /// handle is poisoned); `Poisoned`; `NotWritten(InvalidName)` as for
    /// [`Self::replace`]. A remove takes no lock, but for one case: on
    /// Windows, with a `<name>.sio????` there, left by a replace that a
    /// crash cut short, it finishes that first (`Locked` while another
    /// handle or process is changing the directory, `Io` if it cannot be
    /// finished; nothing removed). A replace and a remove of one name racing each other end in
    /// either order on Linux and macOS (a rename over a name just removed
    /// makes it again). On Windows the name of a removed file stays until
    /// the remover's handle closes, so the replace may instead fail
    /// `NotWritten(NameBusy)`, changing nothing (the remove won); and a
    /// remove whose file a replace renamed over meanwhile is `Ok`, the
    /// remove first, the name holding the new file. Two removes of one name
    /// racing through two handles end with the name gone, each `Ok` or
    /// `NotFound`; on Windows both can be `Ok` (each opened the file before
    /// the other deleted it), and on macOS too (seen on APFS). So an `Ok`
    /// says the name is gone, not that this call alone removed it: do not
    /// use a remove to choose one of several callers.
    pub fn remove(&self, name: &str) -> Result<DirectoryReceipt, Error> {
        self.0.remove(name)
    }

    /// Flushes the directory: every create, rename and unlink in it so far
    /// becomes durable.
    ///
    /// # Errors
    ///
    /// `Unsupported(DirectoryFlush)` or `Io(SyncDir)` when the directory
    /// cannot be flushed; `DurabilityUnknown` (the handle is poisoned);
    /// `Poisoned`.
    pub fn sync(&self) -> Result<DirectoryReceipt, Error> {
        self.0.sync()
    }
}

fn io(op: Op, raw: OsError) -> Error {
    Error::Io {
        op,
        raw,
        ctx: ErrorContext::default(),
    }
}

/// Copies the store in `from` into a new store (container format 2) in
/// `to`, whose directory must hold no store: the way a format-1 store
/// moves to format 2, and the way to compact a format-2 one. The source is
/// opened read-only and never written; the copy is built under a temporary
/// name and renamed into place only when whole and durable, so after a
/// crash `to` holds nothing (run the copy again) or the whole copy.
///
/// ```no_run
/// use store_io::CopyOptions;
///
/// let r = store_io::copy_store("data/orders", "data/orders-2", CopyOptions::default())?;
/// println!("{} regions, {} bytes", r.regions, r.bytes);
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// With [`CopyOptions::share`] the regions' data shares the source's blocks
/// where the file system can (a reflink copy: Linux XFS with reflink,
/// btrfs). Fast and nearly free of space, but both stores then share
/// blocks: on XFS each one's next writable open runs it at `FlushRequired`
/// at most until [`Store::unshare`], and
/// the copy is no protection against losing the source's media (its shared
/// data is never read). See [`store_io_engine::copy_store`] for when blocks
/// are shared.
///
/// ```no_run
/// use store_io::{CopyOptions, ShareBlocks};
///
/// let opts = CopyOptions::default().with_share(ShareBlocks::Prefer);
/// let r = store_io::copy_store("data/orders", "data/orders-snap", opts)?;
/// println!("{} of {} bytes shared", r.shared_bytes, r.bytes);
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// # Errors
///
/// As [`store_io_engine::copy_store`], among them: `AlreadyExists` if `to`
/// holds a store; `Locked` while a writer holds `from` open or another
/// copy into `to` runs;
/// `NotWritten(NotReady | Frozen | TooLarge)` for a source it cannot copy
/// whole, before anything is created; `NotWritten(Misaligned)` if `to`'s
/// device needs larger blocks than the source's; `NotFound`, `Corruption`
/// or `Unsupported` opening the source; `UnsafeDevice`, `Unverified` (the
/// target's device refused: see `StoreOptions::trust`), `NoSpace`, `Io`;
/// `DurabilityUnknown` if the final rename or directory flush failed (the
/// copy may or may not be in place). Sharing blocks, besides: with
/// [`ShareBlocks::Require`](crate::ShareBlocks::Require),
/// `NotWritten(NotReady)` for a source whose blocks cannot be shared and
/// `Unsupported { what: Clone }` where the file system or the target's
/// place cannot share them; with either, `Unsupported { what: Clone }` for
/// a clone after the first that finds no sharing, `NoSpace` or `Io` for a
/// clone that failed.
///
/// # Before you remove the source
///
/// `AlreadyExists` never means the copy is there: any file named
/// `store.sio` in `to` gives it. Do not delete that file. After it, and
/// after `DurabilityUnknown`, keep the source and copy again into another,
/// empty directory. After an `Ok`, ask [`verify_copy`], and only then remove
/// the source: the
/// [guide](https://github.com/jamesgober/store-io/blob/main/docs/GUIDE.md#14-stores-made-before-05),
/// section 14, says what its answer covers.
pub fn copy_store(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
    opts: CopyOptions,
) -> Result<CopyReport, Error> {
    store_io_engine::copy_store(
        platform(opts.store.linux_tier)?,
        path_of(&from),
        path_of(&to),
        opts,
    )
}

/// Says whether the store in `to` is a complete copy of the store in
/// `from`, and if not, why: the two paths as [`copy_store`] took them. Both
/// are opened read-only and compared, every region's attributes and every
/// byte, then the copy's name made durable.
/// No byte of either is changed, so the copy can still be swapped in
/// afterwards ([`swap_into`]).
///
/// ```no_run
/// use store_io::VerifyOptions;
///
/// let c = store_io::verify_copy("data/orders", "data/orders-2", VerifyOptions::default())?;
/// for p in &c.problems {
///     println!("not complete: {p}");
/// }
/// for l in &c.limits {
///     println!("not shown: {l}");
/// }
/// if c.is_complete() {
///     // The copy holds what the source holds.
/// }
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// A yes does not say that the source itself is right, and holds only while
/// no one writes the source: keep its writers stopped until it is gone. See
/// [`store_io_engine::verify_copy`] and the
/// [guide](https://github.com/jamesgober/store-io/blob/main/docs/GUIDE.md#14-stores-made-before-05),
/// section 14.
///
/// # Errors
///
/// An error is never "not a copy": the check did not finish, so keep the
/// source. As [`store_io_engine::verify_copy`]: `NotFound`; `Locked` while a
/// writer holds either store, or a copy, import, swap or check runs in the
/// copy's directory; `NotWritten(InvalidOptions)` for one store given
/// twice; `NotWritten(WrongWayRound)` for a copy given first and the store
/// it was made from second; `Corruption` for a store that does not open or
/// bytes its device cannot read; `NotWritten(SourceChanged)` if either was renamed away
/// meanwhile; `Io`; `Unsupported { what: DirectoryFlush }`;
/// `DurabilityUnknown` if the copy's directory could not be synced (copy
/// again into another directory).
pub fn verify_copy(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
    opts: VerifyOptions,
) -> Result<CopyCheck, Error> {
    store_io_engine::verify_copy(
        platform(opts.store.linux_tier)?,
        path_of(&from),
        path_of(&to),
        opts,
    )
}

/// Puts the copy in `copy`, made by [`copy_store`] from the store in
/// `store`, in that store's place, in one rename, only if neither
/// store changed since the copy was made (copy-and-swap).
/// The store under the source's name then has the copy's volume id.
/// [`SwapOptions::expect`] (the copy's report, where the caller has it)
/// must be this copy's; a copy with losses is swapped in only with
/// [`SwapOptions::accept_losses`]. Run again after a crash or a failure, it
/// finishes or refuses. On Windows a crash can leave no store in `store`,
/// the copy whole in `copy` and the only one: open and create say
/// `NotWritten(SwapUnfinished)` there until the swap is run again. See the [guide](https://github.com/jamesgober/store-io/blob/main/docs/GUIDE.md).
///
/// # Errors
///
/// As [`store_io_engine::swap_into`]: `Locked` while a writer holds the
/// source or anyone holds the copy, or another swap or copy runs there;
/// `NotWritten(SourceChanged)` if either store changed (remove the copy
/// and its stamp, and copy again); `NotWritten(InvalidOptions)` for one
/// directory given twice;
/// `NotWritten(NoStamp)`, `NotWritten(LossyCopy)`; `Unsupported` for two
/// file systems; `NotWritten(NameBusy)` while another program has the
/// source or the copy open without sharing deletes (Windows; nothing
/// moved, run it again; on a volume that is not local NTFS or ReFS it can
/// be `DurabilityUnknown`); `NotWritten(AccessDenied)` over a
/// read-only source (a local NTFS or ReFS volume; nothing moved: allow the
/// access, then run it again); `DurabilityUnknown` if the rename or a directory sync
/// after it failed (run it again).
pub fn swap_into(
    copy: impl AsRef<Path>,
    store: impl AsRef<Path>,
    opts: SwapOptions,
) -> Result<SwapReport, Error> {
    store_io_engine::swap_into(
        platform(StoreOptions::default().linux_tier)?,
        path_of(&copy),
        path_of(&store),
        opts,
    )
}

/// A sink writing an export into the existing, empty directory `dir`: one
/// data file per region and a `regions.info` record, restorable only once
/// the export returned `Ok`.
///
/// ```no_run
/// let store = store_io::Store::open("data/orders")?;
/// let mut sink = store_io::file_sink("backup/orders", store_io::FileSinkOptions::default())?;
/// let report = store.export(&mut sink).map_err(|e| e.error)?;
/// assert!(report.complete);
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// # Errors
///
/// As [`store_io_engine::file_sink`]: `NotFound` if `dir` does not
/// exist, `NotWritten(InvalidOptions)` if it is not empty, `Io`.
pub fn file_sink(dir: impl AsRef<Path>, opts: FileSinkOptions) -> Result<FileSink, Error> {
    store_io_engine::file_sink(platform(opts.store.linux_tier)?, path_of(&dir), opts)
}

/// A source reading back the export a [`file_sink`] wrote into `dir`, for
/// [`import`]: every span of every data file checked against its CRC-32C
/// before its bytes are handed out.
///
/// # Errors
///
/// As [`store_io_engine::file_source`]: `NotFound` if `dir` does not
/// exist, `Corruption` if it holds no `regions.info`, `Io`.
pub fn file_source(dir: impl AsRef<Path>, opts: FileSourceOptions) -> Result<FileSource, Error> {
    store_io_engine::file_source(platform(opts.store.linux_tier)?, path_of(&dir), opts)
}

/// Imports an export into a new store in `to`, whose directory must hold
/// no store: built under a temporary name and renamed into place only when
/// whole and durable, so after a crash `to` holds nothing (import again) or
/// the whole store.
///
/// ```no_run
/// let mut source = store_io::file_source("backup/orders", Default::default())?;
/// let r = store_io::import(&mut source, "data/orders", store_io::ImportOptions::default())
///     .map_err(|e| e.error)?;
/// println!("{} regions, {} bytes", r.regions.len(), r.bytes);
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// # Errors
///
/// As [`store_io_engine::import`] (boxed, with how far it got).
/// `AlreadyExists` never means the import is there: any file named
/// `store.sio` in `to` gives it. Do not delete that file. After it, and
/// after `DurabilityUnknown`, keep what the import was made from and import
/// again into another, empty directory. [`copy_store`] says how to check a
/// store before its source is removed.
pub fn import(
    source: &mut dyn ImportSource,
    to: impl AsRef<Path>,
    opts: ImportOptions,
) -> Result<ImportReport, Box<ImportError>> {
    let p = platform(opts.store.linux_tier)
        .map_err(|error| Box::new(ImportError::from_error(error)))?;
    store_io_engine::import(p, path_of(&to), source, opts)
}

/// A sink restoring an export straight into a new store in `to`, whose
/// directory must hold no store (its copy lock held until the sink drops):
/// each region rebuilt as [`import`] rebuilds it, the store renamed into
/// place only once the export returned `Ok`, so after a crash `to` holds
/// nothing or the whole store.
///
/// ```no_run
/// let store = store_io::Store::open("data/orders")?;
/// let mut sink = store_io::store_sink("replica/orders", store_io::StoreSinkOptions::default())?;
/// let report = store.export(&mut sink).map_err(|e| e.error)?;
/// assert!(report.complete && sink.is_complete());
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// # Errors
///
/// As [`store_io_engine::store_sink`]: `AlreadyExists` if a store
/// is in `to`, `Locked` while another copy, import or sink into it runs,
/// `Io`. After an export into it that ended `AlreadyExists` or
/// `DurabilityUnknown`, as for [`copy_store`]: the store is not proved to
/// be there; export again into another, empty directory.
pub fn store_sink(to: impl AsRef<Path>, opts: StoreSinkOptions) -> Result<StoreSink, Error> {
    store_io_engine::store_sink(platform(opts.store.linux_tier)?, path_of(&to), opts)
}

/// Probes the device under the existing directory `dir`: the evidence
/// store-io reads and the durability class it would decide with default
/// trust. Creates, probes and removes a small temporary file there.
///
/// ```no_run
/// let p = store_io::probe("data")?;
/// println!("{:?}: {:?}", p.decision.class, p.decision.reasons);
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// # Errors
///
/// `NotFound`; `NoSpace` where there is no room for the temporary file;
/// `Io`.
pub fn probe(dir: impl AsRef<Path>) -> Result<Probe, Error> {
    let p = NativePlatform::new();
    let d = p.open_dir(path_of(&dir), false).map_err(|raw| {
        if store_io_core::errno::is_not_found(raw) {
            Error::not_found(Named::Store)
        } else {
            io(Op::Open, raw)
        }
    })?;
    // Unique per call (process, a counter and a random part, for processes
    // in different PID namespaces sharing a directory), so concurrent
    // probes of one directory never share, or remove, each other's file.
    static PROBES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let salt = {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(n);
        h.finish()
    };
    let unique = format!(".store-io-probe-{}-{n}-{salt:016x}", std::process::id());
    let name = FileName::new(&unique).map_err(|_| Error::NotWritten {
        cause: NotWrittenCause::InvalidName,
        ctx: ErrorContext::default(),
    })?;
    // A full file system refuses the file or its block.
    let room = |op, raw| {
        if store_io_core::errno::is_no_space(raw) {
            Error::NoSpace {
                tag: ReserveTag::Caller(0),
                ctx: ErrorContext::default(),
            }
        } else {
            io(op, raw)
        }
    };
    let file = p
        .create_file(&d, &name)
        .map_err(|raw| room(Op::Create, raw))?;
    let evidence = p
        .allocate(&file, 4096)
        .and_then(|()| p.probe(&d, &file))
        .map_err(|raw| room(Op::Probe, raw));
    drop(file);
    let _removed = p.unlink(&d, &name);
    let evidence = evidence?;
    let decision = decide(&evidence, &Trust::default());
    Ok(Probe { evidence, decision })
}
