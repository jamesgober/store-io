//! [`Store`]: one container on one device.
//!
//! A store owns the container file, the ownership lock, the device's flush
//! domain, the buffer pool and the queues, and the in-memory copy of the
//! volume record and region table. Region handles share it through an `Arc`.
//!
//! The metadata lock (`meta`) is taken only by lifecycle operations
//! (provision, release, lookup by name); reads and writes of region data never
//! take it.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub use crate::v2::{DamagedSlot, Healed, MetadataReport, SlotDamage};

use store_io_buf::{BufPool, PoolConfig};
use store_io_core::class::{DurabilityClass, Reason, ReceiptLabel};
use store_io_core::decide::{ClassDecision, DurableOpen, Trust, decide};
use store_io_core::errno::{Stage, classify};
use store_io_core::error::{
    Error, ErrorContext, FirstCause, Named, NotWrittenCause, Op, OsError, RefusedOption, ReserveTag,
};
use store_io_core::evidence::{Evidence, SharedExtents};
use store_io_core::id::{Generation, RegionId, VolumeId};
use store_io_core::observe::{Observer, Snapshot};
use store_io_format::meta::{RegionKind, RegionName, TableEntry, VolumeMeta};
use store_io_platform::{
    FileName, IoOp, IoPath, LinuxTier, Performed, Platform, Queue, QueueConfig,
};

use crate::domain::Domain;
use crate::exec::{Lane, QueueSet, Ran, run};
use crate::footing::Footing;
use crate::frontier::AppendFrontier;
use crate::gate::Gate;
use crate::health::Rests;
use crate::layout::{Layout, TABLE_OBJECT, VOLUME_OBJECT};
use crate::slots::{NextSlot, PairAt, PairRead, Written, write_slot};
use crate::space::Accounting;

/// The container file name inside the store directory.
pub const CONTAINER: &str = "store.sio";

/// Explicit, reported choices for a store. Every durability-affecting field
/// appears in [`Store::report`].
///
/// A value outside its range is refused before anything is touched:
/// `NotWritten(InvalidOptions)`, and [`ErrorContext::option`] names it.
///
/// `#[non_exhaustive]` since 0.7: start from [`StoreOptions::default`] and
/// set what differs, with the `with_*` methods or by assigning a field.
///
/// ```
/// use store_io_engine::StoreOptions;
///
/// let opts = StoreOptions::default().with_max_io(4 << 20).with_queues(4);
/// assert_eq!((opts.max_io, opts.queues), (4 << 20, 4));
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StoreOptions {
    /// Attestation and override inputs to the class decision.
    pub trust: Trust,
    /// Minimum block (slot) size in bytes; the device may require more.
    pub block_size: Option<u32>,
    /// Region-table slot size as a power of two, 12 to 16, and no smaller
    /// than a block (14 = 16 KiB: a format-2
    /// table page of 169 regions; format 1's single table, 253).
    pub log2_table_slot: u8,
    /// Largest single I/O of the blocking layers, and the batch buffer size
    /// (bytes, 128 KiB to 1 GiB; rounded up to a power of two).
    pub max_io: usize,
    /// Buffers per size class in the pool, up to `max_io` (4 to 16,777,215).
    pub buffers_per_class: u32,
    /// Largest single write or read a `Submitter` takes, from one buffer, as
    /// one OS write or read operation (bytes; rounded up to a power of two,
    /// at most 1 GiB): the pool holds `large_buffers` buffers of that size,
    /// used by submitters only (D-101). Ignored when not above `max_io`.
    pub max_write: usize,
    /// Buffers of `max_write` bytes in the pool (0: none, so a submitter's
    /// largest operation is `max_io`; at most 16,777,215). The defaults add
    /// 32 MiB on top of about 128 MiB of ordinary buffers per store: Windows
    /// charges the whole pool to the commit limit at creation; on both
    /// systems a buffer becomes resident when first used, and the most
    /// recently returned buffer of a size is reused first, so only about as
    /// many as are in use at once become resident. A pool too large to map
    /// fails `create` and `open` with `NotWritten(PoolExhausted)`.
    pub large_buffers: u32,
    /// Queues shared by the blocking layers (0 = number of CPUs). On Linux
    /// they perform their operations inline on either tier; the parallel
    /// lanes, as many again and created on first use, are io_uring rings on
    /// the io_uring tier, each holding two file descriptors (its ring and
    /// its eventfd), as does each `Submitter`.
    pub queues: usize,
    /// Operations in flight per queue, at least 1.
    pub queue_depth: u32,
    /// Worker threads for the platform's submit pool, which runs the
    /// independent operations of a page batch or a large read concurrently
    /// on the Linux synchronous tier (D-051, D-096), and an export's reads
    /// and `FileSink`'s writes on a RAM-backed device on either tier
    /// (D-178); 0 = one per CPU, at most 32. The pool is shared by every
    /// store on the platform and sized by the first store that uses it (at
    /// most 256). At 0, an export's reads and the writes of a `FileSink` or
    /// `StoreSink` on a RAM-backed device run on one pool for the whole
    /// process instead, so a source and its sink share its workers
    /// (D-195). Other backends ignore this.
    pub submit_pool_threads: u32,
    /// How far, in bytes, a new append may start ahead of the oldest
    /// incomplete one on the same region, in blocks: rounded down to a power
    /// of two, or, on a region that cannot grow past a size smaller than the
    /// window (format 1's regions, a capped format-2 region), that size
    /// rounded up (so a region never limits its own appends); at least 2 and
    /// at most 2^20 blocks. Each append region that has appended since the
    /// open or its last recycle holds 8 bytes of memory per block of its
    /// ring: a format-2 region that may grow (no `max_size`) holds the
    /// window's whatever its size, 32 KiB at the default 16 MiB and 4 KiB
    /// blocks (2 GiB for 65,536 such regions; a cap, or a smaller window,
    /// bounds it). Default 16 MiB.
    pub append_window: u64,
    /// Fill new regions with the keyed incompressible pattern instead of
    /// zeros (for thin, virtual, deduplicating or zero-detecting stacks).
    pub keyed_fill: bool,
    /// The kernel interface on Linux (D-082): `Auto` (io_uring where the
    /// kernel accepts it), `Sync` or `Uring`. Read by the native API when
    /// it makes the platform; the choice is in [`StoreReport::io`]. Other
    /// systems ignore it.
    pub linux_tier: LinuxTier,
    /// Register the store's container file with each `Submitter`'s queue
    /// where the backend can (D-078, D-107: on Linux's io_uring tier, a
    /// read-only twin of it as a direct descriptor on the submitter's ring),
    /// so its reads skip the per-operation file lookup in the kernel; writes
    /// stay on the store's own descriptor, so a write in flight keeps the
    /// store locked until it completes. Best effort: a
    /// registration the kernel refuses is counted in `Store::io_path`, never
    /// an error. On by default: the gates measured reads 1.03x to 1.08x of
    /// an unregistered ring (G3d, CI); writes take the unregistered path.
    /// Buffers
    /// are never registered: reads into registered buffers hang forever on
    /// some kernels (at least Linux 6.5.0 and 6.6.0), which no probe
    /// detects (D-107).
    pub register_file: bool,
    /// Flushes the store runs at once (1 to 4; default 1, one in flight as
    /// before, D-124). Several can overlap, meant for drives that execute
    /// flushes in parallel (NVMe; not yet measured on one): each runs on a
    /// handle and queue of its own, so each reports its own failures, and a
    /// receipt still needs every flush up to its own to have succeeded.
    /// Platforms that cannot keep flush failures per handle run one (Linux
    /// 4.16 and later can); the number run is in
    /// [`StoreReport::flushes_in_flight`]. Measure on the target drive
    /// before raising it: at eight writers, 2 and 4 gained nothing on a
    /// memory-backed device and lost on a virtual disk (1,314, 974 and 595
    /// durable writes a second at 1, 2 and 4).
    pub flushes_in_flight: u8,
    /// Regions a format-2 store can hold, fixed at create (default 65,536:
    /// a table of 12.1 MiB at 16 KiB table pages, written at create and
    /// read at every open; smaller stores may ask for fewer; at most
    /// 4,194,304). Ignored by format 1. Internal until the table's sizing
    /// is settled (v0.5).
    #[doc(hidden)]
    pub region_capacity: u32,
    /// The container format a create writes: 2 (the default). Format 1 is
    /// for tests and migration fixtures only: a writable open of a format-1
    /// store is refused (`Unsupported(FormatVersion)`; copy it to format 2
    /// with `copy_store`), a read-only open proceeds.
    #[doc(hidden)]
    pub container_format: u16,
    /// The options the `provision_{append,page}_region_default` calls (of
    /// [`Store`] and [`Reservation`](crate::Reservation)) use (default
    /// none: those calls are refused). An open-time choice, never stored:
    /// each open may give others, and they apply to regions provisioned
    /// from then on (an existing region keeps its size and cap). Checked
    /// when used, so options a later call would refuse never fail an open.
    pub region_defaults: Option<crate::RegionOptions>,
    /// Device pacing (PLANNING R5.4): background work (scans, copies,
    /// background `Submitter`s; paced as each lands in v0.6) is split into
    /// pieces of this many bytes, whatever the device's state, except a
    /// call that keeps one piece in flight (a copy's fill of its target, an
    /// unshare, and on NTFS and ReFS an export's writes to `FileSink`):
    /// while commits are quiet, or pacing is off, its pieces are
    /// `background_unpaced` of these, at most 1 MiB (as many bytes as a
    /// deeper call may then keep in flight; D-156, D-211). A multiple of
    /// 4096 from 4096 to 256 KiB (PERF-10's piece); default 256 KiB. The
    /// store splits at the smaller of this and its largest I/O (`max_io`
    /// rounded up to a power of two, at least 128 KiB), rounded down to
    /// whole blocks, at least one; [`crate::QosReport::background_io`] says
    /// what it uses.
    pub background_io: u32,
    /// Background pieces in flight per background call while the device's
    /// commits are not active: 1 to 64; default 16 (4 MiB of 256 KiB
    /// pieces, D-194). Stores of one device take the smallest.
    pub background_unpaced: u32,
    /// Pace background work while the device's commits are active (default
    /// `true`): one piece in flight per background call. Off for
    /// measurements such as G19's negative control; stores of one device
    /// pace together if any of them asks for it.
    pub background_pacing: bool,
    /// How long after a commit the device's commits count as active: at
    /// least 1 ms; default 5 s. Stores of one device take the largest.
    pub commit_quiet: std::time::Duration,
    /// Opt-in auto-tuning of the device's background budget (PLANNING
    /// R5.4; default `false`). While commits are active, the pieces the
    /// device group admits beyond each background call's own one follow
    /// windows of commit latency (200 commits, or 2 s with at least 50),
    /// each compared with a window run at the floor (1) in the same
    /// conditions, not with an idle figure: the budget rises by one after
    /// three windows within 1.25x of the latest floor window's p99, halves
    /// at once on one over 1.4x, and every eighth window measures the floor
    /// again, up to `background_depth_max`. Its bound, documented and not
    /// gated: commits may run at up to 1.4x the floor's own latency for as
    /// long as background work runs (the default, off, keeps the floor,
    /// which G19 gates within 2x of idle). On only if every store of the
    /// device asks for it. A device whose commits are only a power-safe
    /// store's asynchronous `Submitter` writes is never sampled, so stays
    /// at the floor. [`crate::QosReport`] says what it does.
    pub background_autotune: bool,
    /// Auto-tuning's ceiling: the background pieces the device group may
    /// admit while commits are active (1 to 8; default 8), and never more
    /// than `background_unpaced`. Stores of one device take the smallest.
    pub background_depth_max: u32,
    /// Where the store places its pool and flush thread (PLANNING R5.11;
    /// default [`NumaPolicy::Off`](crate::NumaPolicy::Off)). Placement
    /// never fails a create or open: what it came to is in
    /// [`StoreReport::numa`].
    pub numa: crate::NumaPolicy,
    /// Told of every arena the store maps for its buffers (its pool, the
    /// short-lived pool an open reads the metadata with, its direct-write
    /// slots), once each after it is mapped, placed and protected and
    /// before any buffer is used, and again, with the same range, before
    /// it is unmapped: when the last reference to it goes (the store's
    /// last handle and every buffer taken from it, so possibly on a
    /// caller's thread after the store has closed; the metadata pool
    /// before `open` returns), and on every failure path of `create` and
    /// `open`. Must not panic or call back into the store (see
    /// [`Registrar`](store_io_buf::Registrar)). Default none.
    pub registrar: Option<std::sync::Arc<dyn store_io_buf::Registrar>>,
}

// Unwind safety, as in 0.6 (`dyn Registrar` has neither trait, which would
// remove both from every options type holding this one). Sound: options are
// plain values, and a registrar is only told of ranges, never read through
// them; its own state after a panic is the registrar's (see `Arena`'s).
impl std::panic::UnwindSafe for StoreOptions {}
impl std::panic::RefUnwindSafe for StoreOptions {}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            trust: Trust::default(),
            block_size: None,
            log2_table_slot: 14,
            max_io: 1 << 20,
            buffers_per_class: 64,
            max_write: 4 << 20,
            large_buffers: 8,
            queues: 0,
            queue_depth: 64,
            submit_pool_threads: 0,
            append_window: 16 << 20,
            keyed_fill: false,
            linux_tier: LinuxTier::Auto,
            register_file: true,
            flushes_in_flight: 1,
            region_capacity: 65_536,
            container_format: store_io_format::slot::FORMAT_2,
            region_defaults: None,
            background_io: 256 << 10,
            background_unpaced: 16,
            background_autotune: false,
            background_depth_max: 8,
            background_pacing: true,
            commit_quiet: std::time::Duration::from_secs(5),
            numa: crate::NumaPolicy::Off,
            registrar: None,
        }
    }
}

impl StoreOptions {
    /// Sets [`Self::trust`].
    #[must_use]
    pub fn with_trust(mut self, trust: Trust) -> Self {
        self.trust = trust;
        self
    }

    /// Sets [`Self::block_size`].
    #[must_use]
    pub fn with_block_size(mut self, block_size: u32) -> Self {
        self.block_size = Some(block_size);
        self
    }

    /// Sets [`Self::log2_table_slot`].
    #[must_use]
    pub fn with_log2_table_slot(mut self, log2_table_slot: u8) -> Self {
        self.log2_table_slot = log2_table_slot;
        self
    }

    /// Sets [`Self::max_io`].
    #[must_use]
    pub fn with_max_io(mut self, max_io: usize) -> Self {
        self.max_io = max_io;
        self
    }

    /// Sets [`Self::buffers_per_class`].
    #[must_use]
    pub fn with_buffers_per_class(mut self, buffers_per_class: u32) -> Self {
        self.buffers_per_class = buffers_per_class;
        self
    }

    /// Sets [`Self::max_write`].
    #[must_use]
    pub fn with_max_write(mut self, max_write: usize) -> Self {
        self.max_write = max_write;
        self
    }

    /// Sets [`Self::large_buffers`].
    #[must_use]
    pub fn with_large_buffers(mut self, large_buffers: u32) -> Self {
        self.large_buffers = large_buffers;
        self
    }

    /// Sets [`Self::queues`].
    #[must_use]
    pub fn with_queues(mut self, queues: usize) -> Self {
        self.queues = queues;
        self
    }

    /// Sets [`Self::queue_depth`].
    #[must_use]
    pub fn with_queue_depth(mut self, queue_depth: u32) -> Self {
        self.queue_depth = queue_depth;
        self
    }

    /// Sets [`Self::submit_pool_threads`].
    #[must_use]
    pub fn with_submit_pool_threads(mut self, submit_pool_threads: u32) -> Self {
        self.submit_pool_threads = submit_pool_threads;
        self
    }

    /// Sets [`Self::append_window`].
    #[must_use]
    pub fn with_append_window(mut self, append_window: u64) -> Self {
        self.append_window = append_window;
        self
    }

    /// Sets [`Self::keyed_fill`].
    #[must_use]
    pub fn with_keyed_fill(mut self, keyed_fill: bool) -> Self {
        self.keyed_fill = keyed_fill;
        self
    }

    /// Sets [`Self::linux_tier`].
    #[must_use]
    pub fn with_linux_tier(mut self, linux_tier: LinuxTier) -> Self {
        self.linux_tier = linux_tier;
        self
    }

    /// Sets [`Self::register_file`].
    #[must_use]
    pub fn with_register_file(mut self, register_file: bool) -> Self {
        self.register_file = register_file;
        self
    }

    /// Sets [`Self::flushes_in_flight`].
    #[must_use]
    pub fn with_flushes_in_flight(mut self, flushes_in_flight: u8) -> Self {
        self.flushes_in_flight = flushes_in_flight;
        self
    }

    /// Sets [`Self::region_capacity`].
    #[doc(hidden)]
    #[must_use]
    pub fn with_region_capacity(mut self, region_capacity: u32) -> Self {
        self.region_capacity = region_capacity;
        self
    }

    /// Sets [`Self::container_format`].
    #[doc(hidden)]
    #[must_use]
    pub fn with_container_format(mut self, container_format: u16) -> Self {
        self.container_format = container_format;
        self
    }

    /// Sets [`Self::region_defaults`].
    #[must_use]
    pub fn with_region_defaults(mut self, region_defaults: crate::RegionOptions) -> Self {
        self.region_defaults = Some(region_defaults);
        self
    }

    /// Sets [`Self::background_io`].
    #[must_use]
    pub fn with_background_io(mut self, background_io: u32) -> Self {
        self.background_io = background_io;
        self
    }

    /// Sets [`Self::background_unpaced`].
    #[must_use]
    pub fn with_background_unpaced(mut self, background_unpaced: u32) -> Self {
        self.background_unpaced = background_unpaced;
        self
    }

    /// Sets [`Self::background_pacing`].
    #[must_use]
    pub fn with_background_pacing(mut self, background_pacing: bool) -> Self {
        self.background_pacing = background_pacing;
        self
    }

    /// Sets [`Self::commit_quiet`].
    #[must_use]
    pub fn with_commit_quiet(mut self, commit_quiet: std::time::Duration) -> Self {
        self.commit_quiet = commit_quiet;
        self
    }

    /// Sets [`Self::background_autotune`].
    #[must_use]
    pub fn with_background_autotune(mut self, background_autotune: bool) -> Self {
        self.background_autotune = background_autotune;
        self
    }

    /// Sets [`Self::background_depth_max`].
    #[must_use]
    pub fn with_background_depth_max(mut self, background_depth_max: u32) -> Self {
        self.background_depth_max = background_depth_max;
        self
    }

    /// Sets [`Self::numa`].
    #[must_use]
    pub fn with_numa(mut self, numa: crate::NumaPolicy) -> Self {
        self.numa = numa;
        self
    }

    /// Sets [`Self::registrar`].
    #[must_use]
    pub fn with_registrar(
        mut self,
        registrar: std::sync::Arc<dyn store_io_buf::Registrar>,
    ) -> Self {
        self.registrar = Some(registrar);
        self
    }
}

/// Refuses options outside their ranges, the first of them by name
/// (`NotWritten(InvalidOptions)`), before anything is touched. `made`: for a
/// create, which alone uses the table slot's size.
pub(crate) fn check_options(opts: &StoreOptions, made: bool) -> Result<(), Error> {
    use crate::layout::{MAX_LOG2_BLOCK, MIN_LOG2_BLOCK};
    if made {
        let sizes = (u64::from(MIN_LOG2_BLOCK), u64::from(MAX_LOG2_BLOCK));
        inside("log2_table_slot", u64::from(opts.log2_table_slot), sizes)?;
    }
    let most = LARGEST_IO as u64;
    inside("max_io", opts.max_io as u64, (LEAST_MAX_IO as u64, most))?;
    let buffers = (u64::from(LEAST_BUFFERS), MOST_BUFFERS);
    inside(
        "buffers_per_class",
        u64::from(opts.buffers_per_class),
        buffers,
    )?;
    inside("max_write", opts.max_write as u64, (0, most))?;
    inside(
        "large_buffers",
        u64::from(opts.large_buffers),
        (0, MOST_BUFFERS),
    )?;
    let depths = (1, u64::from(u32::MAX));
    inside("queue_depth", u64::from(opts.queue_depth), depths)?;
    let flushes = (1, crate::domain::MAX_FLUSH_SLOTS as u64);
    inside(
        "flushes_in_flight",
        u64::from(opts.flushes_in_flight),
        flushes,
    )?;
    let io = opts.background_io;
    if io % 4096 != 0 || !(4096..=256 << 10).contains(&io) {
        let o = RefusedOption::new("background_io", u64::from(io), (4096, 256 << 10));
        return Err(o.with_note("a multiple of 4096").refused());
    }
    inside(
        "background_unpaced",
        u64::from(opts.background_unpaced),
        (1, 64),
    )?;
    let quiet = opts.commit_quiet.as_nanos();
    if quiet < 1_000_000 {
        let o = RefusedOption::new("commit_quiet", quiet as u64, (1_000_000, u64::MAX));
        return Err(o.with_note("in nanoseconds").refused());
    }
    let deepest = u64::from(opts.background_depth_max);
    inside("background_depth_max", deepest, (1, 8))
}

/// Refuses `given` for `option` when it is outside `allowed`.
pub(crate) fn inside(option: &'static str, given: u64, allowed: (u64, u64)) -> Result<(), Error> {
    if given < allowed.0 || given > allowed.1 {
        return Err(RefusedOption::new(option, given, allowed).refused());
    }
    Ok(())
}

/// The pacing options a store with blocks of `block` bytes joins its device
/// group with: its piece never past its largest I/O, and whole blocks (at
/// least one), so a piece is never a misaligned or partial-block I/O.
pub(crate) fn qos_options(opts: &StoreOptions, block: u64) -> crate::qos::QosOptions {
    let block = u32::try_from(block).unwrap_or(u32::MAX).max(1);
    let piece = opts
        .background_io
        .min(u32::try_from(io_max(opts)).unwrap_or(u32::MAX));
    crate::qos::QosOptions {
        pacing: opts.background_pacing,
        commit_quiet_ns: u64::try_from(opts.commit_quiet.as_nanos()).unwrap_or(u64::MAX),
        background_io: (piece / block * block).max(block),
        background_unpaced: opts.background_unpaced,
        autotune: opts.background_autotune,
        depth_max: opts.background_depth_max,
    }
}

/// Joins the device group a store with `ev` and `opts` belongs to (R5.4):
/// never fails; what the evidence does not name is paced the safe way.
pub(crate) fn join_group<P: Platform>(
    platform: &P,
    ev: &Evidence,
    opts: &StoreOptions,
    block: u64,
) -> Arc<crate::qos::Qos> {
    crate::qos::Registry::global().join(
        platform.identity_scope(),
        &placement(ev),
        qos_options(opts, block),
        platform.monotonic_ns(),
    )
}

/// Where a store with `ev` joins pacing: a memory file system joins no
/// group; anything else by its device's keys.
pub(crate) fn placement(ev: &Evidence) -> crate::qos::Placement {
    if ev.fs.kind == store_io_core::evidence::FsKind::Tmpfs {
        return crate::qos::Placement::Memory;
    }
    crate::qos::Placement::Keyed {
        identity: ev.device.identity.clone(),
        members: ev.device.members.clone(),
        fs_device: ev.fs.device,
    }
}

/// How durable writes are made durable on this store.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Policy {
    pub(crate) class: DurabilityClass,
    pub(crate) label: ReceiptLabel,
    /// Write with `dsync` (durable at completion): power-safe stores.
    pub(crate) dsync: bool,
    /// Barriers issue a device flush: every class except power-safe (where
    /// only regions forcing data sync flush, D-102, and every region while
    /// the drive's health is not known: [`Inner::backing`]).
    pub(crate) flush: bool,
    /// The marks a receipt given without a flush covers
    /// ([`crate::health::Health::mark`]).
    pub(crate) seen: u64,
}

pub use crate::report::{
    Repair, ShadowCause, ShadowLoss, ShadowRollback, Unavailable, UnavailableRegion,
};

/// What the store learned about its device, and what it decided.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StoreReport {
    /// Raw evidence from the platform.
    pub evidence: Evidence,
    /// The class decision.
    pub decision: ClassDecision,
    /// Block (slot) size in bytes.
    pub block_size: u64,
    /// Region-table capacity.
    pub table_capacity: usize,
    /// The volume identity.
    pub volume: VolumeId,
    /// Owner generation of this open (0 for read-only).
    pub owner_generation: u64,
    /// Whether the store was opened read-only.
    pub read_only: bool,
    /// The kernel interface the store's I/O uses, and why, as of create or
    /// open. Queues made later (a `Submitter`'s, the parallel lanes, created
    /// on first use) are counted live in [`Store::io_path`].
    pub io: IoPath,
    /// Regions the region table names that could not be opened, with the
    /// reason (D-090), as the open found them (repairs since:
    /// `Store::unavailable_regions`). Empty for a healthy store.
    pub unavailable: Vec<UnavailableRegion>,
    /// The container format (1 or 2).
    pub format: u16,
    /// What the open found in the metadata (format 1: only the reads made
    /// again, `retried_reads`).
    pub metadata: MetadataReport,
    /// Flushes run at once ([`StoreOptions::flushes_in_flight`] as far as
    /// the store and platform allow): 1 for a read-only store, a device that
    /// needs no flush, or a platform that cannot keep flush failures per
    /// handle; fewer where a handle for a further slot could not be made.
    pub flushes_in_flight: u8,
    /// The container's bytes in shared extents: `Some(0)` where none is
    /// shared, the count where the platform gives one, else `None`.
    pub shared_bytes: Option<u64>,
    /// Where the store placed its pool and flush thread (PLANNING R5.11;
    /// `NumaPolicy::Off` unless [`StoreOptions::numa`] asks).
    pub numa: crate::NumaReport,
}

impl StoreReport {
    /// Whether the container's blocks may be shared with another file (a
    /// range clone, a reflink copy), as the open read the extent map
    /// (D-198): the evidence's [`FsFacts::shared`]. Asked at a writable
    /// open on a file system that can share blocks and does not copy on
    /// write anyway; `NotAsked` at a create, a read-only open, and
    /// elsewhere. Sharing that may exist caps the
    /// class at `FlushRequired`: an overwrite of a shared block allocates.
    /// A clone of the container made while the store is open (a backup
    /// tool's reflink copy) is not seen until the next open.
    ///
    /// [`FsFacts::shared`]: store_io_core::evidence::FsFacts::shared
    #[must_use]
    pub fn shared(&self) -> SharedExtents {
        self.evidence.fs.shared
    }
}

/// In-memory metadata, guarded by the metadata lock.
pub(crate) struct Meta {
    pub(crate) volume: VolumeMeta,
    pub(crate) volume_pair: PairRead,
    pub(crate) table_pair: PairRead,
    pub(crate) next_region_id: u32,
    pub(crate) entries: Vec<TableEntry>,
    pub(crate) container_len: u64,
    /// Format 2's metadata (the format-1 fields above are then unused).
    pub(crate) v2: Option<Box<crate::v2::Meta2>>,
    /// The regions the table names that cannot be used, as they stand now
    /// (the open's list, less those repaired since): lookups, the names
    /// taken and growth read this, never the open-time report.
    pub(crate) unavailable: Vec<UnavailableRegion>,
    /// What the store's repairs did, in order ([`Store::repairs`]).
    pub(crate) repairs: Vec<crate::report::Repair>,
}

/// One live region.
pub(crate) struct LiveRegion {
    pub(crate) id: RegionId,
    pub(crate) name: RegionName,
    pub(crate) kind: RegionKind,
    pub(crate) generation: Generation,
    /// Where the data lies in the container (every file offset of the
    /// region's data comes from it).
    /// Its length is the region's data size.
    pub(crate) map: crate::regionmap::RegionMap,
    /// The header pair's slot offsets.
    pub(crate) header_at: [u64; 2],
    pub(crate) header: Mutex<PairRead>,
    /// Whether the version in use may be an older one, and whether the
    /// append position is known.
    pub(crate) footing: Footing,
    pub(crate) frontier: Option<AppendFrontier>,
    /// Admission of data operations; closed by recycle and release.
    pub(crate) gate: Gate,
    /// Every barrier on the region issues a data flush, even on a
    /// power-safe store (D-102). Runtime only: never on disk. Shared by
    /// every generation of the region, so a setting made through any handle
    /// holds after a recycle.
    pub(crate) force_sync: Arc<std::sync::atomic::AtomicBool>,
    /// Writes refused, the store being writable: format 2's regions on a
    /// page that is not confirmed, possibly superseded, or with a header
    /// feature this version may not write (always false in format 1).
    /// Lifted by `accept_page_rollback` once every page is confirmed, never
    /// for a superseded or foreign one.
    pub(crate) read_only: std::sync::atomic::AtomicBool,
    /// Possibly superseded (spec §9 step 4): another region's newer
    /// footprint may cover its bytes; it stays read-only for good.
    pub(crate) superseded: bool,
    /// Its header's winner carries a read-only-compatible feature this
    /// version does not know (spec §14): read-only for good too.
    pub(crate) foreign: bool,
    /// The per-region state a higher layer keeps for this generation,
    /// filled once and shared by every handle (`combine.rs`'s tail, R5.8).
    /// A leaf type, so this module depends on no layer above it.
    pub(crate) ext: std::sync::OnceLock<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

impl LiveRegion {
    /// Whether barriers on this region always flush (D-102).
    pub(crate) fn forced(&self) -> bool {
        self.force_sync.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether writes to the region are refused (see `read_only`).
    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only.load(std::sync::atomic::Ordering::Acquire)
    }
}

pub(crate) struct Inner<P: Platform> {
    /// Declared first, so the queues drop first (fields drop in declaration
    /// order): a queue whose operations run on worker threads waits for them
    /// in its drop, and none may land after the ownership lock is released.
    pub(crate) queues: QueueSet<P::Queue>,
    /// The flush thread (D-099), started by the first submitter request
    /// that needs a flush (a flush-required store, or a region forcing data
    /// sync); `None` inside if the OS refused it. Declared
    /// early too: it is stopped and joined before the file and the ownership
    /// lock are released.
    pub(crate) flusher: std::sync::OnceLock<Option<crate::flusher::Flusher<P>>>,
    pub(crate) platform: P,
    /// The store directory, held open for directory syncs.
    /// Shared with the call that builds the store, if one does (a copy, an
    /// import): the path is looked up once.
    pub(crate) dir: Arc<P::Dir>,
    pub(crate) file: P::File,
    /// Flush slots 1.. (D-124): a handle each, opened on the container
    /// beside `file` (slot 0's). Empty with one slot.
    pub(crate) flush_files: Box<[P::File]>,
    pub(crate) _lock: P::Lock,
    pub(crate) volume: VolumeId,
    pub(crate) layout: Layout,
    /// As decided at open. What a write that has completed rests on now is
    /// [`Inner::backing`].
    pub(crate) policy: Policy,
    /// The drive's health: of a writable `PowerSafe` store.
    pub(crate) health: Option<crate::health::Health>,
    pub(crate) domain: Domain,
    /// The store's device group (PLANNING R5.4); the domain stamps its
    /// commit activity.
    pub(crate) qos: Arc<crate::qos::Qos>,
    pub(crate) pool: BufPool,
    pub(crate) meta: Mutex<Meta>,
    pub(crate) regions: Mutex<Vec<Arc<LiveRegion>>>,
    /// What the open found (never changed after: see `Meta::unavailable`
    /// and `frozen` for what stands now).
    pub(crate) report: StoreReport,
    /// Allocation is frozen (format 2: a page is Unconfirmed or Lost), as
    /// it stands now: set at open, only ever cleared afterwards (once no
    /// page is stale), so a check made without the metadata lock can only
    /// refuse what it might have allowed, never the reverse.
    pub(crate) frozen: std::sync::atomic::AtomicBool,
    pub(crate) read_only: bool,
    pub(crate) owner_generation: u64,
    pub(crate) opts: StoreOptions,
    /// The largest ordinary pool buffer (`Store::ordinary`), fixed at open.
    pub(crate) ordinary: usize,
    /// One write's largest piece (`Store::chunk`): the ordinary buffer size,
    /// in whole blocks; fixed at open.
    pub(crate) chunk: usize,
    /// Space accounting (lock order: `meta`, then `acct`).
    pub(crate) acct: Mutex<Accounting>,
    /// Unique per open store in this process: tickets and receipts of one
    /// open never vouch for another's writes.
    pub(crate) epoch: u64,
    /// Per-stage timing and counters (zero-sized without feature `observe`).
    pub(crate) observer: Observer,
    /// What `oldest_outstanding` queries have seen (D-095).
    pub(crate) seen: Mutex<crate::stats::Seen>,
    /// Live submitters' busy marks (D-098).
    pub(crate) submitters: Mutex<crate::stats::Submitters>,
    /// The clean close was written, or tried, by
    /// [`Store::close_clean`](crate::Store): the drop writes nothing more.
    pub(crate) closed: std::sync::atomic::AtomicBool,
}

/// A store: one container file on one device.
pub struct Store<P: Platform> {
    pub(crate) inner: Arc<Inner<P>>,
}

impl<P: Platform> core::fmt::Debug for Store<P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Store")
            .field("volume", &self.inner.volume)
            .field("class", &self.inner.policy.class)
            .field("read_only", &self.inner.read_only)
            .field("poisoned", &self.inner.domain.poisoned().is_some())
            .finish()
    }
}

impl<P: Platform> Clone for Store<P> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

pub(crate) fn io(op: Op, raw: OsError) -> Error {
    Error::Io {
        op,
        raw,
        ctx: ErrorContext::default(),
    }
}

pub(crate) fn lock_meta(m: &Mutex<Meta>) -> MutexGuard<'_, Meta> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A random 128-bit identity. Uniqueness matters, secrecy does not: the
/// standard library's OS-seeded hasher keys, mixed with the clock and the
/// process id through SplitMix64.
pub(crate) fn random_uuid() -> [u8; 16] {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    h.write_u32(std::process::id());
    let mut z = h.finish();
    let mut out = [0u8; 16];
    for chunk in out.chunks_exact_mut(8) {
        z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut x = z;
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        chunk.copy_from_slice(&(x ^ (x >> 31)).to_le_bytes());
    }
    out
}

impl<P: Platform> Store<P>
where
    P::Queue: Send,
{
    /// The failure that poisoned the store, if one has: every write and
    /// barrier fails with `Poisoned` from then on. A cheap check, for a
    /// health probe or a monitor.
    #[must_use]
    pub fn poisoned(&self) -> Option<FirstCause> {
        self.inner.domain.poisoned()
    }

    /// Event counters and sampled per-stage latencies since this handle was
    /// opened. With feature `observe` off (the default) nothing is recorded
    /// and the snapshot is all zeros.
    #[must_use]
    pub fn observe(&self) -> Snapshot {
        self.inner.observer.snapshot()
    }

    /// What the store learned about its device and what it decided, as
    /// the open found it (never changed after: what repairs change since
    /// is in [`Self::unavailable_regions`], [`Self::frozen`] and
    /// [`Self::repairs`]).
    #[must_use]
    pub fn report(&self) -> &StoreReport {
        &self.inner.report
    }

    /// Keeps this store's device group's commits active until the hold
    /// drops (PLANNING R5.4), so background work on the device (scans,
    /// copies, background `Submitter`s, of this store or another on the
    /// device) stays paced at one piece in flight per call. For a layer
    /// that commits rarely but needs every commit fast: it holds one while
    /// its transactions are open and drops it when idle. The cost: while a
    /// hold lives, background work runs at the paced rate.
    pub fn commit_hold(&self) -> crate::CommitHold {
        self.inner.qos.hold()
    }

    /// This store's device pacing now: whether pacing is on, whether the
    /// device's commits are active, the budget, the background pieces in
    /// flight in the device group.
    #[must_use]
    pub fn qos(&self) -> crate::QosReport {
        self.inner.qos.report(self.inner.platform.monotonic_ns())
    }

    /// The kernel interface the store's I/O uses now, and why: as
    /// [`StoreReport::io`], with every queue made since counted (a ring the
    /// kernel refused for a `Submitter` or a parallel lane, and what
    /// served instead).
    #[must_use]
    pub fn io_path(&self) -> IoPath {
        self.inner.platform.io_path()
    }

    /// The volume identity.
    #[must_use]
    pub fn volume(&self) -> VolumeId {
        self.inner.volume
    }

    /// Poisons the device domain (for a caller's watchdog that decided the
    /// device is hung). Every later write and barrier fails with
    /// [`Error::Poisoned`]; reads keep working.
    pub fn poison(&self) {
        self.inner.domain.poison(FirstCause::new(None, None));
        for r in self.regions_snapshot() {
            if let Some(f) = &r.frontier {
                f.wake_all();
            }
        }
    }

    /// Flush-sharing counters of the device domain.
    #[must_use]
    pub fn domain_stats(&self) -> crate::domain::DomainStats {
        self.inner.domain.stats()
    }

    /// Worker threads in the submit pool that runs this store's page batches
    /// and large reads concurrently, once this store's first such call has
    /// started its parallel queues (the pool may have been started earlier by
    /// another store on the same platform, and stays `None` if they could
    /// not be started);
    /// `None` before that, or on a backend that needs no pool (IOCP, the
    /// simulator).
    #[must_use]
    pub fn submit_pool_threads(&self) -> Option<usize> {
        self.inner.queues.parallel_workers()
    }

    pub(crate) fn regions_snapshot(&self) -> Vec<Arc<LiveRegion>> {
        self.inner
            .regions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The ready regions.
    #[must_use]
    pub fn regions(&self) -> Vec<crate::report::RegionEntry> {
        self.regions_snapshot()
            .iter()
            .map(|r| crate::report::RegionEntry {
                name: r.name.as_str().to_owned(),
                kind: r.kind,
            })
            .collect()
    }

    pub(crate) fn find(
        &self,
        name: &str,
        kind: RegionKind,
        what: Named,
    ) -> Result<Arc<LiveRegion>, Error> {
        let name = RegionName::new(name).map_err(|_| Error::NotWritten {
            cause: NotWrittenCause::InvalidName,
            ctx: ErrorContext::default(),
        })?;
        if let Some(r) = self
            .regions_snapshot()
            .into_iter()
            .find(|r| r.name == name && r.kind == kind)
        {
            return Ok(r);
        }
        // A region the table names but open could not use is corrupt, not
        // missing: a caller must never mistake it for a fresh start (D-090).
        let meta = lock_meta(&self.inner.meta);
        let gone = meta
            .unavailable
            .iter()
            .find(|u| u.name == name.as_str() && u.kind == kind)
            .map(|u| (u.id, u.reason.clone()));
        match gone {
            Some((id, reason)) => Err(Error::Corruption {
                kind: reason.corruption_kind(),
                ctx: ErrorContext::new(Some(id), None),
            }),
            None => Err(Error::not_found(what)),
        }
    }

    /// Regions the region table names that open could not use, with the
    /// reason (D-090), less any repaired since. Empty for a healthy store.
    /// Their names stay reserved.
    #[must_use]
    pub fn unavailable_regions(&self) -> Vec<UnavailableRegion> {
        lock_meta(&self.inner.meta).unavailable.clone()
    }

    /// Whether allocation is frozen now (format 2: a table page is stale
    /// or lost; spec §9 step 2): no provisioning, no growth beyond
    /// capacity, no release, no repair. `report().metadata.frozen` is what
    /// the open found.
    #[must_use]
    pub fn frozen(&self) -> bool {
        self.inner.frozen.load(std::sync::atomic::Ordering::Acquire)
    }

    /// What this handle's repairs and accepts did, in order
    /// ([`Self::release_unavailable`], [`Self::accept_page_rollback`]): the
    /// store's log of them, for the caller to record. The library prints
    /// nothing.
    #[must_use]
    pub fn repairs(&self) -> Vec<crate::report::Repair> {
        lock_meta(&self.inner.meta).repairs.clone()
    }
}

/// Writes one slot durably according to the store's policy: a `dsync` write
/// on power-safe devices; a plain write plus a domain barrier otherwise.
/// Returns the pair's new state, derived from `prev` and the bytes written;
/// the device is never read back (D-069), so once the write is durable no
/// later step can fail or report the old version as current.
// The pair (location, previous state), the slot to write and the store's I/O
// context are all needed and none derives from another.
#[allow(clippy::too_many_arguments)]
pub(crate) fn durable_slot<P: Platform>(
    q: &mut Lane<P::Queue>,
    file: &P::File,
    pool: &BufPool,
    at: &PairAt,
    prev: &PairRead,
    next: &NextSlot<'_>,
    rests: &Rests<'_>,
    domain: &Domain,
) -> Result<PairRead, Error> {
    let (written, _need) = durable_write::<P>(q, file, pool, at, next, rests, domain)?;
    Ok(prev.after(written))
}

/// [`durable_slot`]'s write, for a caller that keeps its own pair state (a
/// shadow region's header slots: `docs/FORMAT.md` section 22 picks the
/// slot and generation, never the pair rule). Returns what was written and
/// the domain ticket the barrier covered (`0` when the `dsync` write was
/// the flush). Durable when it returns `Ok`.
pub(crate) fn durable_write<P: Platform>(
    q: &mut Lane<P::Queue>,
    file: &P::File,
    pool: &BufPool,
    at: &PairAt,
    next: &NextSlot<'_>,
    rests: &Rests<'_>,
    domain: &Domain,
) -> Result<(Written, u64), Error> {
    durable_write_fated::<P>(q, file, pool, at, next, rests, domain).map_err(WriteFate::fate_error)
}

/// `e` as the error of a call whose bytes may be on the media, or whose
/// change is committed: `DurabilityUnknown`, with the operation and OS code
/// of the failure that poisoned the store (`first`, or `e`'s own) where `e`
/// is not one already.
pub(crate) fn in_doubt(e: Error, first: Option<FirstCause>) -> Error {
    let first = match e {
        Error::DurabilityUnknown { .. } => return e,
        Error::Poisoned { first } => Some(first),
        _ => first,
    };
    let (op, raw, reason) = first.map_or((None, None, None), |f| (f.op, f.raw, f.reason));
    Error::DurabilityUnknown {
        op: op.unwrap_or(Op::FlushData),
        raw,
        ctx: ErrorContext::default().with_reason(reason),
    }
}

/// How a [`durable_write_fated`] failed: before its slot write reached the
/// device (nothing written), or after (the slot may be on the media).
#[derive(Debug)]
pub(crate) enum WriteFate {
    /// Refused before the device saw the write: nothing written.
    Refused(Error),
    /// The write was issued and its durability is unknown: a write whose
    /// fate is unknown, or any failure of the barrier after a write that
    /// completed (a flush failing, or the store poisoned by another call
    /// while this one waited). The store is poisoned.
    Unknown(Error),
}

impl WriteFate {
    /// The error to return: an unknown fate is always `DurabilityUnknown`
    /// (a barrier that found the store poisoned meanwhile included), never
    /// the `Poisoned` of a write that was refused.
    pub(crate) fn fate_error(self) -> Error {
        match self {
            Self::Refused(e) => e,
            Self::Unknown(e) => in_doubt(e, None),
        }
    }

    /// Whether the slot may be on the media.
    pub(crate) fn unknown(&self) -> bool {
        matches!(self, Self::Unknown(_))
    }
}

/// [`durable_write`], telling a failure before the slot write reached the
/// device from one after ([`WriteFate`]): a shadow region's commit keeps
/// its pages once its root may be on the media.
pub(crate) fn durable_write_fated<P: Platform>(
    q: &mut Lane<P::Queue>,
    file: &P::File,
    pool: &BufPool,
    at: &PairAt,
    next: &NextSlot<'_>,
    rests: &Rests<'_>,
    domain: &Domain,
) -> Result<(Written, u64), WriteFate> {
    if let Some(first) = domain.poisoned() {
        return Err(WriteFate::Refused(Error::Poisoned { first }));
    }
    // On a power-safe store the `dsync` write is the slot's flush: a
    // commit's marks the device's commits active (a background call's
    // marks nothing: `Domain::note_commit`).
    let entry = if rests.policy.dsync {
        domain.note_commit()
    } else {
        None
    };
    let written = slot_write::<P>(q, file, pool, at, next, rests, domain).map_err(|e| {
        if matches!(e, Error::DurabilityUnknown { .. }) {
            WriteFate::Unknown(e)
        } else {
            WriteFate::Refused(e)
        }
    })?;
    // The power-safe slot write was the commit: auto-tuning's sample.
    domain.sample_since(entry);
    let mut need = 0;
    // Asked now, not before the write: what was known then may have ended.
    let flush = rests.needs_flush().map_err(|first| {
        domain.poison(first.clone());
        WriteFate::Unknown(Error::Poisoned { first })
    })?;
    if flush {
        need = domain.ticket();
        // Through this lane and the main handle: slot 0's. The slot is
        // written: whatever fails now leaves its fate unknown.
        domain
            .barrier_main(need, || flush_data(q, file))
            .map_err(WriteFate::Unknown)?;
    }
    Ok((written, need))
}

/// [`durable_write`]'s write alone, with no barrier after it: durable at
/// once on a power-safe store (`dsync`), else only once a later barrier
/// covers it (a shadow region's provisioning writes slot A so, and slot B
/// with [`durable_write`], whose barrier covers both: D-203 Q16). A write
/// whose fate is unknown poisons the store.
pub(crate) fn slot_write<P: Platform>(
    q: &mut Lane<P::Queue>,
    file: &P::File,
    pool: &BufPool,
    at: &PairAt,
    next: &NextSlot<'_>,
    rests: &Rests<'_>,
    domain: &Domain,
) -> Result<Written, Error> {
    write_slot(q, file, pool, at, next, rests.policy.dsync, domain.pace()).inspect_err(|e| {
        if matches!(e, Error::DurabilityUnknown { .. }) {
            domain.poison(FirstCause::new(Some(Op::Write), None));
        }
    })
}

/// One device flush through a queue. A flush refused without an OS error
/// (a full queue) carries no code: none is invented.
pub(crate) fn flush_data<Q: Queue>(q: &mut Lane<Q>, file: &Q::File) -> Result<(), Option<OsError>> {
    // A queue that performs inline flushes it at once (no operation built).
    // A lane an earlier holder left work in performs nothing: `run` clears
    // that first.
    if let Some(done) = q.perform_flush(file) {
        return flushed(done);
    }
    match run(q, IoOp::FlushData { file }) {
        Ok(Ran::Done { result, .. }) => result.map(|_| ()).map_err(Some),
        Ok(Ran::Abandoned(raw)) => Err(Some(raw)),
        Err((_b, raw)) => Err(raw),
    }
}

/// A flush performed inline, as `flush_data` reports it: refused before any
/// I/O with the OS error if any, else the flush's own result.
pub(crate) fn flushed(done: Performed) -> Result<(), Option<OsError>> {
    match done {
        Performed::Done(result) => result.map(|_| ()).map_err(Some),
        Performed::Refused(raw) => Err(raw),
    }
}

pub(crate) fn container_name() -> Result<FileName, Error> {
    FileName::new(CONTAINER).map_err(|_| Error::NotWritten {
        cause: NotWrittenCause::InvalidName,
        ctx: ErrorContext::default(),
    })
}

pub(crate) fn refuse(d: &ClassDecision) -> Result<(), Error> {
    match d.durable_open {
        o if o.proceeds() => Ok(()),
        DurableOpen::RefusedUnverified => Err(Error::unverified(d.missing, d.reasons)),
        _ => Err(Error::unsafe_device(d.reasons)),
    }
}

/// For a call that makes something durable and opens no store for writing:
/// `ev`'s drive refused as an open refuses it, if its power-loss backup is
/// why. What else an open would refuse is not asked here.
pub(crate) fn refuse_failed_backup(ev: &Evidence, trust: &Trust) -> Result<(), Error> {
    let d = decide(ev, trust);
    if d.reasons.contains(Reason::BackupFailed) {
        refuse(&d)?;
    }
    Ok(())
}

/// Refuses a folder that a cloud program syncs where the settings do, for a
/// store about to be made (`new`) or opened for writing.
pub(crate) fn refuse_synced(ev: &Evidence, trust: &Trust, new: bool) -> Result<(), Error> {
    if trust.admits_folder(ev, new) {
        return Ok(());
    }
    Err(Error::NotWritten {
        cause: NotWrittenCause::SyncedFolder,
        ctx: ErrorContext::default(),
    })
}

pub(crate) fn policy_of(d: &ClassDecision) -> Policy {
    let power_safe = d.class == DurabilityClass::PowerSafe;
    Policy {
        class: d.class,
        label: d.label,
        dsync: power_safe,
        flush: !power_safe,
        seen: 0,
    }
}

pub(crate) fn make_pool(
    ev: &Evidence,
    layout: &Layout,
    opts: &StoreOptions,
    large: bool,
) -> Result<BufPool, Error> {
    let align = [
        4096usize,
        ev.fs.dio_mem_align as usize,
        ev.device.logical_block as usize,
    ]
    .into_iter()
    .max()
    .unwrap_or(4096)
    .next_power_of_two();
    let min = (layout.block() as usize).max(align);
    let max = io_max(opts).max(min);
    let mut cfg = PoolConfig::uniform(align, min, max, opts.buffers_per_class);
    // One class of larger buffers for single large submitter operations
    // (D-101), fewer of them; a request between the two sizes takes one.
    // Never in the short-lived pools that read the metadata at open.
    let size = large_size(opts);
    if large && opts.large_buffers > 0 && size > max {
        cfg.classes.push(store_io_buf::ClassSpec {
            size,
            count: opts.large_buffers,
        });
    }
    BufPool::with_placement(&cfg, &opts.placement(ev)).map_err(|_| Error::NotWritten {
        cause: NotWrittenCause::PoolExhausted,
        ctx: ErrorContext::default(),
    })
}

/// The largest single I/O anything may ask for: 1 GiB (above 2 GiB a single
/// `pwrite` transfers short, above 4 GiB `WriteFile` refuses).
pub(crate) const LARGEST_IO: usize = 1 << 30;

/// The smallest `max_io`.
pub(crate) const LEAST_MAX_IO: usize = 128 << 10;

/// The fewest buffers of a size class.
pub(crate) const LEAST_BUFFERS: u32 = 4;

/// The most buffers of a size class (the pool counts them in 24 bits).
const MOST_BUFFERS: u64 = (1 << 24) - 1;

/// The largest ordinary pool buffer, which the blocking layers never exceed:
/// `max_io` rounded up to a power of two, between 128 KiB and 1 GiB.
pub(crate) fn io_max(opts: &StoreOptions) -> usize {
    opts.max_io.next_power_of_two()
}

/// The large class's buffer size: `max_write` rounded up to a power of two,
/// at most 1 GiB (no large class when that is not above [`io_max`]).
pub(crate) fn large_size(opts: &StoreOptions) -> usize {
    opts.max_write.next_power_of_two()
}

pub(crate) fn make_queues<P: Platform>(
    platform: &P,
    opts: &StoreOptions,
    flush_lanes: usize,
) -> Result<QueueSet<P::Queue>, Error> {
    let n = if opts.queues == 0 {
        std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get)
    } else {
        opts.queues
    };
    let cfg = QueueConfig::default().with_depth(opts.queue_depth);
    let mut qs = Vec::with_capacity(n);
    for _ in 0..n {
        qs.push(platform.queue(cfg).map_err(|e| io(Op::Queue, e))?);
    }
    // One more queue per flush slot, used only by that slot's flush leader
    // (D-070, D-124).
    let mut flush = Vec::with_capacity(flush_lanes);
    for _ in 0..flush_lanes.max(1) {
        flush.push(platform.queue(cfg).map_err(|e| io(Op::Queue, e))?);
    }
    // A platform that performs inline writes and flushes there, without
    // lanes, under the set's direct marks (D-184).
    Ok(
        QueueSet::with_flush_lanes(qs, flush, cfg.depth as usize)
            .direct(platform.performs_inline()),
    )
}

/// The flush slots a store runs (D-124): `opts.flushes_in_flight`,
/// and 1 unless the platform reports flush failures
/// per handle.
pub(crate) fn flush_slots<P: Platform>(platform: &P, opts: &StoreOptions) -> usize {
    let asked = usize::from(opts.flushes_in_flight);
    if asked > 1 && platform.flush_errors_per_handle() {
        asked
    } else {
        1
    }
}

pub(crate) fn space_err(op: Op, raw: OsError, tag: u32) -> Error {
    match classify(Stage::Space, raw) {
        store_io_core::errno::ErrorKind::NoSpace => Error::NoSpace {
            tag: ReserveTag::Caller(tag),
            ctx: ErrorContext::default(),
        },
        _ => io(op, raw),
    }
}

pub(crate) fn meta_err() -> Error {
    Error::Corruption {
        kind: store_io_core::error::CorruptionKind::Metadata,
        ctx: ErrorContext::default(),
    }
}

pub(crate) fn corrupt() -> Error {
    meta_err()
}

pub(crate) fn pair_volume(volume: VolumeId, l: &Layout) -> PairAt {
    let (a, b) = l.volume_slots();
    PairAt {
        volume: *volume.as_bytes(),
        object: VOLUME_OBJECT,
        a,
        b,
        log2: l.log2_block,
        format: l.format,
        numbered: l.format == store_io_format::slot::FORMAT_2,
    }
}

pub(crate) fn pair_table(volume: VolumeId, l: &Layout) -> PairAt {
    let (a, b) = l.table_slots();
    PairAt {
        volume: *volume.as_bytes(),
        object: TABLE_OBJECT,
        a,
        b,
        log2: l.log2_table,
        format: l.format,
        numbered: false,
    }
}

pub(crate) fn pair_region(volume: VolumeId, l: &Layout, e: &TableEntry) -> PairAt {
    PairAt {
        volume: *volume.as_bytes(),
        object: l.region_object(u64::from(e.region_id)),
        a: e.offset,
        b: e.offset + l.block(),
        log2: l.log2_block,
        format: l.format,
        numbered: false,
    }
}
