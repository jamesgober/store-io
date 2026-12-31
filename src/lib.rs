//! # store-io
//!
//! Durable storage I/O for Rust databases.
//!
//! store-io is the layer between a storage engine and the files and devices it
//! writes to. It moves caller bytes to media and proves when they are durable.
//! It does not frame, parse or validate the bytes it moves, and it never decides
//! what a caller keeps after a crash.
//!
//! The design rests on four rules:
//!
//! - **Durability is decided per device, with evidence.** Each store is probed
//!   at open and classed as power-safe, flush-required, unverified or unsafe
//!   from what the device and operating system report. Operating-system cache
//!   toggles and vendor tables never promote a device.
//! - **A durable write produces an unforgeable receipt.** The position of a page
//!   write, write tickets and receipts are types of their own that only
//!   store-io makes, so no other number stands in for one, and a barrier can
//!   never be a silent no-op. An offset to read from is a plain number of bytes
//!   from the start of the region.
//! - **Failure is fail-stop.** The first failed write or flush poisons the
//!   device's barrier domain. A flush is never retried and success is never
//!   reported after a failed one.
//! - **Nothing hides latency.** There are no timers, no group-commit windows and
//!   no background threads that wake an idle process.
//!
//! ## Quick start
//!
#![cfg_attr(
    any(windows, target_os = "linux", target_os = "macos"),
    doc = "```no_run"
)]
#![cfg_attr(
    not(any(windows, target_os = "linux", target_os = "macos")),
    doc = "```ignore"
)]
//! use store_io::{Store, StoreOptions};
//!
//! // First run: create. Every later run: `Store::open`.
//! let store = Store::create("data/orders", StoreOptions::default())?;
//!
//! // Regions are provisioned once; looking one up never creates it.
//! let wal = store.provision_append_region("wal", 256 << 20)?;
//!
//! // Append any number of bytes; durable when this returns.
//! let (pos, receipt) = wal.append_durable(b"order 1001: 3 widgets")?;
//! println!("durable through {} ({})", receipt.durable_through(), receipt.class());
//!
//! // Many records, one write and one flush.
//! let mut batch = wal.batch();
//! batch.append(b"order 1002")?;
//! batch.append(b"order 1003")?;
//! let (start, receipt) = batch.commit()?;
//!
//! // Small objects: old or new after any crash.
//! let manifest = store.provision_slot("manifest")?;
//! let _receipt = manifest.commit(b"wal@0")?;
//! # let _ = (pos, start, receipt);
//! # Ok::<(), store_io::Error>(())
//! ```
//!
//! `docs/GUIDE.md` in the repository walks through every part: append and
//! page regions, batches, many writers, small objects, recovery with
//! [`AppendRegion::recover`], the device report, errors and space.
//!
//! ## Container format
//!
//! Stores are created in container format 2. A store made before 0.5
//! (format 1) opens read-only ([`Store::open_readonly`]); a writable open
//! refuses it with `Unsupported(FormatVersion)` before writing anything.
//! [`copy_store`] (or `store-io copy <old> <new>`) copies it into a new
//! format-2 store, all or nothing, the source untouched.
//!
//! ## Layers
//!
//! - **Simple:** [`Store`], [`AppendRegion`], [`PageRegion`], [`Slot`] and
//!   [`Directory`]; every call blocks until its I/O is done and copies the
//!   caller's bytes once into aligned buffers.
//! - **Batch:** [`AppendBatch`] and [`PageBatch`]: many writes, one barrier,
//!   with in-place encoding and no copy; [`CombiningRegion`]: small appends
//!   from many callers copied into one tail and written together.
//! - **Submitter:** [`Submitter`] ([`submit`]): many reads and writes in
//!   flight from one thread without blocking, from pooled buffers with no
//!   copy; tickets come with the completions.
//! - **Engine:** the generic `store_io::engine` crate under all of it, which
//!   also runs on the deterministic simulator. Behind the feature `engine`,
//!   and outside the SemVer promise.
//!
//! ## Platforms
//!
//! Windows (unbuffered overlapped I/O on IOCP), Linux (direct I/O, io_uring
//! or `pwritev2`) and macOS (`pwrite` and `F_FULLFSYNC`, uncached where the
//! kernel can) have native backends. On other targets the
//! types compile but there is no native backend.

#![deny(warnings)]
#![forbid(unsafe_code)]
// Without a native backend the simple-API types do not exist, so the links
// above have no target there.
#![cfg_attr(
    not(any(windows, target_os = "linux", target_os = "macos")),
    allow(rustdoc::broken_intra_doc_links)
)]
#![cfg_attr(docsrs, feature(doc_cfg))]

/// The generic engine under the simple API (stores over any platform,
/// including the simulator). With the feature `engine`, and outside the
/// SemVer promise: a minor release may change it.
#[cfg(feature = "engine")]
pub use store_io_engine as engine;

pub use store_io_core::class::{
    CertId, DurabilityClass, IoClass, Missing, MissingSet, Reason, ReasonSet, ReceiptLabel,
};
pub use store_io_core::decide::{ClassDecision, DurableOpen, SyncedFolders, Trust};
pub use store_io_core::error::{
    ByteRange, Capability, CorruptionKind, Error, ErrorContext, FirstCause, Named, NotWrittenCause,
    Op, OsError, OsErrorSource, RefusedOption, ReserveTag, Result,
};
pub use store_io_core::evidence::{Evidence, SharedExtents};
pub use store_io_core::id::{Generation, RegionId, VolumeId};
/// The observer's types: `Store::observe()` returns an [`observe::Snapshot`].
pub mod observe {
    pub use store_io_core::observe::{
        Counter, Histogram, SAMPLE, Snapshot, Stage, bucket_upper_ns, enabled,
    };
}
/// What an [`Evidence`] is made of: what the platform read of the device,
/// the file system and the layers between.
pub mod evidence {
    pub use store_io_core::evidence::{
        AtomicFields, Bus, DeviceFacts, Evidence, FsFacts, FsKind, Hypervisor, OsCacheMode,
        PlatformKind, Privilege, SharedExtents, StackLayer, SyncProgram, Timings, Tri,
    };
    pub use store_io_core::identity::{DeviceId, DeviceIdentity, DeviceNode};
}
#[allow(deprecated)] // until 1.0
pub use store_io_engine::AdjustedOption;
/// Directory mode's options and a failed batch's report ([`Directory`]).
pub use store_io_engine::{BatchError, DirectoryOptions, DirectoryReceipt};
pub use store_io_engine::{
    BatchOffset, CONTAINER, COPY_LOCK, COPY_UNPROVED, COPYING, CheckLimit, CommitHold,
    CopyAttribute, CopyCheck, CopyDoubt, CopyLosses, CopyOptions, CopyProblem, CopyReport,
    CopySide, DamagedSlot, DomainStats, DurableReceipt, Each, EachIntoIter, EachIter, EntryAt,
    ExtraExtent, Healed, MAX_SET_STORES, MetadataReport, Outstanding, Packed, QosReport,
    ReadOnlyReason, RegionEntry, RegionKind, RegionOptions, RegionPos, Repair, SWAP_LOCK, SWAPPING,
    ScanItem, ScanOptions, ScanSummary, SetStats, ShadowCause, ShadowCommit, ShadowLoss,
    ShadowOptions, ShadowRollback, ShareBlocks, SlotDamage, SpaceReport, StalePage, StoreOptions,
    StoreReport, SwapOptions, SwapReport, TagSpace, Unavailable, UnavailableRegion, UnshareReport,
    VerifiedUpTo, VerifyOptions, WriteTicket,
};
/// A read stream's items and options ([`ReadStream`]).
pub use store_io_engine::{Chunk, StreamOptions};
/// The health of the drive under a store or directory ([`Store::health`],
/// [`Directory::health`]).
pub use store_io_engine::{DurableEnd, HealthReport, HealthState, HealthUnread};
/// Export through a caller's sink (`Store::export`, `Store::export_with`):
/// its options, the header and each region's info a sink is told, the
/// sink's trait and errors, and the report.
pub use store_io_engine::{
    ExportError, ExportHeader, ExportOptions, ExportReport, ExportSink, FileSinkOptions,
    FileSourceOptions, FillPattern, ImportError, ImportOptions, ImportReport, ImportSource,
    REGIONS_INFO, RegionInfo, SinkError, StoreSinkOptions, VolumeFacts,
};
/// NUMA placement and memory registration ([`StoreOptions::numa`],
/// [`StoreOptions::registrar`]): the policy, what a store did, and the
/// registrar trait.
pub use store_io_engine::{NodePlacement, NumaPolicy, NumaReport, Registrar};
pub use store_io_platform::{IoInterface, IoPath, LinuxTier};

/// The [`Submitter`]'s types: its configuration, buffers, completions and
/// refusals, and the waker that ends its `wait` from another thread.
pub mod submit {
    pub use store_io_engine::completion::{Completion, Completions, Done, Rejected, Written};
    pub use store_io_engine::{MAX_DEPTH, SubmitterConfig, WriteMode};
    pub use store_io_platform::IoBuf;

    /// The waker of a [`Submitter`](crate::Submitter) on the native backend
    /// (`Submitter::waker`).
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub type Waker = store_io_engine::SubmitterWaker<
        <<crate::NativePlatform as store_io_platform::Platform>::Queue as store_io_platform::Queue>::Waker,
    >;
}

/// The operating system's native backend, for the [`engine`] crate. With
/// the feature `engine`, and outside the SemVer promise.
#[cfg(all(feature = "engine", windows))]
pub type NativePlatform = store_io_win::WinPlatform;
#[cfg(all(not(feature = "engine"), windows))]
type NativePlatform = store_io_win::WinPlatform;

/// The operating system's native backend, for the [`engine`] crate. With
/// the feature `engine`, and outside the SemVer promise.
#[cfg(all(feature = "engine", any(target_os = "linux", target_os = "macos")))]
pub type NativePlatform = store_io_posix::PosixPlatform;
#[cfg(all(not(feature = "engine"), any(target_os = "linux", target_os = "macos")))]
type NativePlatform = store_io_posix::PosixPlatform;

/// Operations, process-wide, that the io_uring tier finished with a
/// blocking system call because the kernel would have blocked or cut them
/// short (never a failure; how often the asynchronous path was not taken).
#[cfg(target_os = "linux")]
#[deprecated(
    since = "0.9.4",
    note = "use `Store::io_path().fallbacks`, which is there on every system"
)]
#[must_use]
pub fn io_uring_fallbacks() -> u64 {
    store_io_posix::io_uring_fallbacks()
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod native;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use native::{
    AppendBatch, AppendRegion, CombiningRegion, Directory, FileSink, FileSource, PageBatch,
    PageRegion, ReadStream, Reservation, ShadowRegion, ShadowSnapshot, ShadowTransaction, Slot,
    Store, StoreSet, StoreSetIter, StoreSink, StreamRange, Submitter, copy_store, file_sink,
    file_source, import, probe, store_sink, swap_into, verify_copy,
};

/// What [`probe`] found out about a directory's device.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Probe {
    /// The raw evidence.
    pub evidence: Evidence,
    /// The durability class decided from it with default trust.
    pub decision: ClassDecision,
}

impl Probe {
    /// What the probe found as JSON text, for a program to store and read:
    /// the first parts of [`StoreReport::to_json`]'s, under the same
    /// promise, with `kind` `probe`.
    #[must_use]
    pub fn to_json(&self) -> String {
        self.json(false)
    }

    /// [`Self::to_json`] with what names the drive and the folder
    /// ([`StoreReport::to_json_with_names`]).
    #[must_use]
    pub fn to_json_with_names(&self) -> String {
        self.json(true)
    }

    fn json(&self, names: bool) -> String {
        use store_io_core::json::{Private, learned, text};
        let mut private = Private::new(names);
        let parts = learned(&self.evidence, &self.decision, &mut private);
        text("probe", private, parts)
    }
}
