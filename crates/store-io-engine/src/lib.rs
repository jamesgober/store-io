//! # store-io-engine
//!
//! The engine of store-io, generic over any `store-io-platform` backend.
//!
//! - [`domain`]: flush domains and the join rule: barriers share device
//!   flushes with no timer, and a failed flush poisons the device forever.
//! - [`frontier`]: lock-free append frontiers: atomic space reservation,
//!   out-of-order completion, contiguous completed and durable prefixes.
//! - [`Store`]: one container: create, open, read-only open, provisioning,
//!   the device report, poisoning.
//! - [`AppendRegion`], [`PageRegion`], [`Slot`]: the data surfaces.
//! - [`AppendBatch`], [`PageBatch`]: many writes, one barrier.
//! - [`Submitter`]: many reads and writes in flight from one thread,
//!   without blocking; tickets from completions ([`completion`]).
//! - [`AppendRegion::scan`], [`PageRegion::scan`]: the raw ordered recovery
//!   read, which never stops at bad data.
//! - [`receipt`]: positions, write tickets and durability receipts, which
//!   only this crate can create.

#![deny(warnings)]
#![forbid(unsafe_code)]

mod after;
mod batch;
mod call;
mod check;
mod combine;
pub mod completion;
mod copy;
mod create;
mod directory;
mod dirmode;
pub mod domain;
mod exec;
mod export;
mod file_sink;
mod file_source;
#[cfg(all(test, not(loom)))]
mod flush_slot_tests;
// The format-2 test helpers, shared with the in-crate tests, name the crate
// from outside.
#[cfg(all(test, not(loom)))]
extern crate self as store_io_engine;
mod flusher;
mod footing;
mod footprint;
mod force;
pub mod frontier;
mod gate;
mod grow2;
mod health;
mod import;
mod io;
mod json;
mod layout;
mod lifecycle;
mod lifecycle2;
mod mapped;
mod multi;
mod numa;
mod open;
mod open2;
mod optable;
mod options;
mod pace;
mod provision;
mod provision2;
// Device pacing: stores join and commits mark activity (V3c1); background
// admission's users (the Submitter, scans, copies) land in later steps, so
// some of it is used only by its own tests until then.
#[allow(dead_code)]
mod qos;
pub(crate) mod queue_core;
pub mod receipt;
mod recover;
mod region;
mod regionmap;
mod repair;
mod report;
mod restore;
mod scan;
mod settle;
mod shadow_accept;
mod shadow_map;
mod shadow_open;
mod shadow_region;
mod shadow_state;
mod shadow_txn;
mod slot_handle;
mod slots;
mod space;
mod stats;
mod store;
mod store_sink;
mod stream;
mod submitter;
mod swap;
mod sync;
mod target;
#[cfg(feature = "sim-hooks")]
#[doc(hidden)]
pub mod test_hook;
#[cfg(not(feature = "sim-hooks"))]
mod test_hook;
// The auto-tuning rule (V3f1): used by the group's tuning state from
// V3f3, by its own tests until then (the expectation then fails, and goes).
#[cfg_attr(not(test), expect(dead_code))]
mod tune;
mod unshare;
mod v2;

pub use batch::{AppendBatch, PageBatch};
pub use check::{
    CheckLimit, CopyAttribute, CopyCheck, CopyDoubt, CopyProblem, CopySide, VerifyOptions,
    verify_copy,
};
pub use combine::{CombiningRegion, Packed};
pub use completion::{SubmitterConfig, WriteMode};
pub use copy::{
    COPY_LOCK, COPY_UNPROVED, COPYING, CopyOptions, CopyReport, ShareBlocks, copy_store,
};
pub use directory::{BatchError, Directory, DirectoryOptions, DirectoryReceipt};
pub use domain::DomainStats;
pub use export::{
    ExportError, ExportHeader, ExportOptions, ExportReport, ExportSink, ImportSource, RegionInfo,
    SinkError, VolumeFacts,
};
pub use file_sink::{FileSink, FileSinkOptions, REGIONS_INFO, file_sink};
pub use file_source::{FileSource, FileSourceOptions, file_source};
pub use flusher::SubmitterWaker;
pub use health::{DurableEnd, HealthReport, HealthState, HealthUnread};
pub use import::{ImportError, ImportOptions, ImportReport, import};
pub use multi::{Each, EachIntoIter, EachIter, MAX_SET_STORES, SetStats, StoreSet};
pub use numa::{NodePlacement, NumaPolicy, NumaReport};
pub use options::{RegionOptions, ShadowOptions};
pub use qos::{CommitHold, QosReport};
pub use receipt::{BatchOffset, DurableReceipt, RegionPos, WriteTicket};
pub use region::{AppendRegion, PageRegion, Slot};
#[allow(deprecated)] // `adjusted`, until 1.0
pub use report::AdjustedOption;
pub use report::{EntryAt, ExtraExtent, ReadOnlyReason, RegionEntry, StalePage, VerifiedUpTo};
pub use scan::{ScanItem, ScanOptions, ScanSummary};
pub use shadow_region::{ShadowRegion, ShadowSnapshot};
pub use shadow_txn::{ShadowCommit, ShadowTransaction};
pub use space::{Reservation, SpaceReport, TagSpace};
pub use stats::Outstanding;
pub use store::{
    CONTAINER, DamagedSlot, Healed, MetadataReport, Repair, ShadowCause, ShadowLoss,
    ShadowRollback, SlotDamage, Store, StoreOptions, StoreReport, Unavailable, UnavailableRegion,
};
pub use store_io_buf::Registrar;
pub use store_io_format::meta::{FillPattern, RegionKind};
pub use store_io_format::stamp::Losses as CopyLosses;
pub use store_sink::{StoreSink, StoreSinkOptions, store_sink};
pub use stream::{Chunk, ReadStream, StreamOptions, StreamRange};
pub use submitter::{MAX_DEPTH, Submitter};
pub use swap::{SWAP_LOCK, SWAPPING, SwapOptions, SwapReport, swap_into};
pub use unshare::UnshareReport;
