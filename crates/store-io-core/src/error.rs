//! The error model.
//!
//! One enum, [`Error`], whose variants tell the caller exactly what is known
//! about the bytes involved and what to do next. The two that matter most
//! are never conflated:
//!
//! - [`Error::NotWritten`]: the operation never reached the device; the media
//!   is provably untouched; fix the cause and retry.
//! - [`Error::DurabilityUnknown`]: the operation was submitted and failed; the
//!   bytes may or may not be on media, and the device's barrier domain is
//!   poisoned: every later write and barrier on it fails with
//!   [`Error::Poisoned`]. Recover by reopening and letting your recovery logic
//!   decide what survived.
//!
//! Errors carry the raw operating-system code, the operation, and the region
//! and byte range involved (the volume is the store the call was made on). They never carry payload bytes.

use core::fmt;

use crate::class::{MissingSet, Reason, ReasonSet};
use crate::id::RegionId;

/// Raw operating-system error code, kept exactly as the OS reported it. A
/// number and its numbering, and never more: what else is known of a failure
/// is in the error that holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OsError {
    /// The code: a Linux/macOS `errno`, a Win32 error, or an NTSTATUS.
    pub code: i32,
    /// Which numbering `code` uses.
    pub source: OsErrorSource,
}

/// Numbering space of an [`OsError`] code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OsErrorSource {
    /// POSIX `errno`.
    Errno,
    /// Win32 `GetLastError()`.
    Win32,
    /// NTSTATUS from an `Nt*` call (stored as its bit pattern).
    NtStatus,
    /// Injected by the simulator.
    Sim,
}

impl fmt::Display for OsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.source {
            OsErrorSource::Errno => write!(f, "errno {}", self.code),
            OsErrorSource::Win32 => write!(f, "Win32 error {}", self.code),
            OsErrorSource::NtStatus => write!(f, "NTSTATUS {:#010x}", self.code as u32),
            OsErrorSource::Sim => write!(f, "simulated error {}", self.code),
        }
    }
}

impl std::error::Error for OsError {}

/// The operation that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Op {
    /// A data write.
    Write,
    /// A data read.
    Read,
    /// A data flush (barrier primitive).
    FlushData,
    /// A full flush (data and metadata).
    FlushAll,
    /// A directory flush.
    SyncDir,
    /// A rename.
    Rename,
    /// Creating a file or directory.
    Create,
    /// Opening a file or directory.
    Open,
    /// Allocating space.
    Allocate,
    /// Releasing space.
    Release,
    /// Taking the ownership lock.
    Lock,
    /// Probing the device.
    Probe,
    /// Removing a file.
    Unlink,
    /// Setting up an I/O queue (an io_uring ring, a completion port).
    Queue,
    /// Sharing a range's blocks with another file (a reflink clone).
    Clone,
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Write => "write",
            Self::Read => "read",
            Self::FlushData => "data flush",
            Self::FlushAll => "full flush",
            Self::SyncDir => "directory flush",
            Self::Rename => "rename",
            Self::Create => "create",
            Self::Open => "open",
            Self::Allocate => "allocate",
            Self::Release => "release",
            Self::Lock => "lock",
            Self::Probe => "probe",
            Self::Unlink => "unlink",
            Self::Queue => "queue setup",
            Self::Clone => "range clone",
        })
    }
}

/// Byte range `[start, end)` within a region or file: two ends, and never
/// more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// First byte.
    pub start: u64,
    /// One past the last byte.
    pub end: u64,
}

/// Where an error happened. The volume is the store the call was made on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ErrorContext {
    /// The region.
    pub region: Option<RegionId>,
    /// The byte range.
    pub range: Option<ByteRange>,
    /// What few errors have. Behind one pointer: an error stays small.
    rare: Option<Box<Rare>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Rare {
    /// [`ErrorContext::file`].
    file: Option<Box<str>>,
    /// [`ErrorContext::reason`].
    reason: Option<Reason>,
    /// [`ErrorContext::option`].
    option: Option<RefusedOption>,
    /// What is wrong with the options where that is no number, in words: the
    /// error's text says it.
    wrong: Option<&'static str>,
}

/// An option whose number was refused, and what may stand in its place
/// ([`ErrorContext::option`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RefusedOption {
    /// The option's name, as in its `with_*` method.
    pub name: &'static str,
    /// The number given.
    pub given: u64,
    /// The smallest and the largest number allowed (`u64::MAX`: no largest).
    pub allowed: (u64, u64),
    /// What else holds for it, in words for people: "a multiple of 4096",
    /// or the unit of a time.
    pub note: Option<&'static str>,
}

impl RefusedOption {
    /// `given` for `name` is not among the `allowed`.
    #[doc(hidden)]
    #[must_use]
    pub const fn new(name: &'static str, given: u64, allowed: (u64, u64)) -> Self {
        Self {
            name,
            given,
            allowed,
            note: None,
        }
    }

    /// This one with [`Self::note`] set.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_note(mut self, note: &'static str) -> Self {
        self.note = Some(note);
        self
    }

    /// The refusal over it.
    #[doc(hidden)]
    #[must_use]
    pub fn refused(self) -> Error {
        let rare = Rare {
            option: Some(self),
            ..Rare::default()
        };
        Error::NotWritten {
            cause: NotWrittenCause::InvalidOptions,
            ctx: ErrorContext {
                rare: Some(Box::new(rare)),
                ..ErrorContext::default()
            },
        }
    }
}

impl fmt::Display for RefusedOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (least, most) = self.allowed;
        write!(f, "{} is {}, allowed: ", self.name, self.given)?;
        if most == u64::MAX {
            write!(f, "{least} or more")?;
        } else {
            write!(f, "{least} to {most}")?;
        }
        self.note.map_or(Ok(()), |note| write!(f, ", {note}"))
    }
}

impl ErrorContext {
    /// The region and byte range, as far as each is known.
    #[must_use]
    pub const fn new(region: Option<RegionId>, range: Option<ByteRange>) -> Self {
        Self {
            region,
            range,
            rare: None,
        }
    }

    /// The file of a `Directory`, where it is another than the one the call
    /// named: what an unfinished replace left under its other name.
    #[must_use]
    pub fn file(&self) -> Option<&str> {
        self.rare.as_ref()?.file.as_deref()
    }

    /// This context with [`Self::file`] set.
    #[must_use]
    pub fn with_file(mut self, name: &str) -> Self {
        self.rare.get_or_insert_default().file = Some(name.into());
        self
    }

    /// What the drive itself reported, where that is why a change's fate is
    /// unknown and no operation failed: [`Reason::BackupFailed`], as
    /// [`FirstCause::reason`].
    #[must_use]
    pub fn reason(&self) -> Option<Reason> {
        self.rare.as_ref()?.reason
    }

    /// The one option that was refused, with the number given and what is
    /// allowed, where `NotWritten(InvalidOptions)` is about one number
    /// alone. `None` where two options do not go together, or where what is
    /// wrong is not a number: the error's text says what it is.
    ///
    /// ```
    /// # use store_io_core::error::{Error, RefusedOption};
    /// # fn open() -> Result<(), Error> {
    /// #     Err(RefusedOption::new("background_io", 6000, (4096, 262_144)).refused())
    /// # }
    /// if let Err(Error::NotWritten { ctx, .. }) = open() {
    ///     if let Some(option) = ctx.option() {
    ///         assert_eq!(option.name, "background_io");
    ///         assert_eq!((option.given, option.allowed), (6000, (4096, 262_144)));
    ///     }
    /// }
    /// ```
    #[must_use]
    pub fn option(&self) -> Option<&RefusedOption> {
        self.rare.as_ref()?.option.as_ref()
    }

    /// This context, with what is wrong with the options in words.
    #[doc(hidden)]
    #[must_use]
    pub fn with_wrong(mut self, wrong: &'static str) -> Self {
        self.rare.get_or_insert_default().wrong = Some(wrong);
        self
    }

    /// What [`Self::with_wrong`] said.
    fn wrong(&self) -> Option<&'static str> {
        self.rare.as_ref()?.wrong
    }

    /// This context with [`Self::reason`] set.
    #[doc(hidden)]
    #[must_use]
    pub fn with_reason(mut self, reason: Option<Reason>) -> Self {
        if reason.is_some() || self.rare.is_some() {
            self.rare.get_or_insert_default().reason = reason;
        }
        self
    }
}

impl fmt::Display for ErrorContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(r) = self.region {
            write!(f, " region {r}")?;
        }
        if let Some(b) = self.range {
            write!(f, " bytes {}..{}", b.start, b.end)?;
        }
        if let Some(file) = self.file() {
            write!(f, " file {file}")?;
        }
        Ok(())
    }
}

/// Why an operation was refused before any target changed: before reaching
/// the device, or after writing only the library's own scratch files (a
/// `Directory` change's temporary files), removed again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotWrittenCause {
    /// The offset or length is not aligned to the region's block size.
    Misaligned,
    /// The range extends past the end of the region.
    OutOfBounds,
    /// The position belongs to another region or volume.
    ForeignPosition,
    /// The position belongs to an older generation of the region.
    StaleGeneration,
    /// The write would overwrite bytes already covered by a receipt.
    #[deprecated(since = "0.9.4", note = "nothing returns it; it goes in 1.0")]
    OverwritesDurable,
    /// No buffer of the needed size is free in the pool.
    PoolExhausted,
    /// Too many writes are in flight on the region.
    TooManyInFlight,
    /// The region is not ready (released, shared, or failed verification).
    NotReady,
    /// The append would not fit in the region.
    RegionFull,
    /// The data is empty.
    Empty,
    /// The data exceeds the object's capacity (slots).
    TooLarge,
    /// The name is refused: empty, too long or holding NUL, or (for a
    /// directory's objects) one that could resolve to another file (see
    /// `Directory::replace`).
    InvalidName,
    /// The store is open read-only.
    ReadOnly,
    /// The device queue is full, or a `Submitter` holds as many operations
    /// (in flight or not yet taken back) as its depth allows.
    QueueFull,
    /// The operation was interrupted before any I/O was issued, or a read's
    /// bytes never came back (a backend breaking its contract). Nothing was
    /// written.
    Interrupted,
    /// The append region was reopened and its append position is not known
    /// yet: call `recover`, or `resume_at` with the end of your valid data,
    /// first.
    NotPositioned,
    /// Two writes in one batch overlap.
    Overlap,
    /// The buffer does not come from this store's pool, so it may not meet
    /// the device's alignment (use the submitter's `take_buf`).
    ForeignBuffer,
    /// Allocation is frozen: a table page of a format-2 store is stale or
    /// lost, so no region may be provisioned, grown past its capacity or
    /// released until it is repaired (spec §9 step 2).
    Frozen,
    /// The options contradict each other, or one is not allowed: where that
    /// is a number, [`ErrorContext::option`] names it.
    InvalidOptions,
    /// A dependent write named a receipt of an append region that is not a
    /// durable prefix (a receipt for one write's range): the bytes before
    /// it may not be durable, so nothing may point past them yet.
    NotPrefix,
    /// Copies meant for distinct devices would share one, or a device's
    /// identity is incomplete: nothing was written.
    SameDevice,
    /// Background work refused by its device's pacing while commits are
    /// active (PLANNING R5.4): back-pressure, never a failure. Nothing was
    /// reserved or written; reap the issuer's own completions and submit
    /// again.
    Paced,
    /// The directory holds a copy's source stamp (`store.sio.source`) and
    /// no store: a swap out of it has not finished (its copy already
    /// renamed away), or a copy was moved away without its stamp. Nothing
    /// was written. Finish the swap, or remove the stamp.
    SwapPending,
    /// The two stores of a check were given the wrong way round: the first
    /// carries the stamp of a copy, and it was made from the second. Give
    /// where the copy was made from first and the copy second, the order
    /// `copy_store` had. Nothing was compared.
    WrongWayRound,
    /// A cloud program syncs the folder, and the caller's settings allow no
    /// store there: no new one by default, none at all where they say so
    /// ([`Trust::synced_folders`](crate::decide::Trust::synced_folders)).
    /// Nothing was written. Choose another folder. A store that is there
    /// opens read-only whatever the settings say, and `copy_store` takes it
    /// to another folder.
    SyncedFolder,
    /// There is no store here because a crash cut a swap into this place
    /// short, between the two steps in which NTFS renames over a file. The
    /// new store is whole, in the copy's directory: run the swap again
    /// (`swap_into(copy, store)`), which finishes it. `swap_into` answers it
    /// for another copy, or another copy's report, than the one that swap
    /// was of, and where another store was made in this place since (a
    /// version before 0.9 does not know the state): move that one's `store.sio`
    /// away, then run the swap again. Nothing was opened, created or moved.
    /// The copy is the only one that holds the data: do not remove it.
    /// To leave it where it is and give this place up, delete the file
    /// `store.sio.swapping` here.
    SwapUnfinished,
    /// A swap's source changed since its copy was made (a writer opened
    /// it, another file is under its name; or its other volume slot is
    /// damaged, which could hide a writer), or its copy since it was
    /// closed, or the given report is not the copy's: swapping would lose
    /// what changed. Nothing was moved. Copy again, to another directory;
    /// remove this copy only once you know that the store in place is the
    /// one with your data.
    SourceChanged,
    /// A swap's copy directory holds no source stamp: not a copy
    /// `copy_store` made, or one whose swap finished. Nothing was moved.
    NoStamp,
    /// A swap's copy could not carry everything across (its stamp records
    /// losses): swapped in only when the caller accepts them. Nothing was
    /// moved.
    LossyCopy,
    /// A shadow region reports a rollback (its open found a later root
    /// lost): it refuses transactions until the rollback is accepted
    /// (`docs/FORMAT.md` section 22). Nothing was written.
    RollbackPending,
    /// Windows, on a local NTFS or ReFS volume: another handle or process
    /// holds the name a replace, a remove or a swap was to change, so the
    /// change failed and changed nothing: the
    /// target is untouched (a replace's temporary file, its own scratch,
    /// was written and is removed again), and the handle is not poisoned.
    /// Either a program has the file open without sharing deletes (some
    /// backup and scanning tools), or the file is being deleted: Windows
    /// keeps a removed file's name until the remover's handle
    /// closes. Call again once the name is free. On any other file system
    /// the same failure is `DurabilityUnknown`, for one that replaces in
    /// steps may have changed something before it. A
    /// variant of its own: nothing was refused (`InvalidName`, `NotReady`)
    /// and I/O was issued (not `Interrupted`); the name was busy.
    NameBusy,
    /// Windows, on a local NTFS or ReFS volume: the system refused access
    /// to the change of a name (a replace's rename, a remove, a swap's
    /// rename), as it does for a read-only file, so nothing changed and the
    /// handle is not poisoned. Unlike `NameBusy`, calling again does not
    /// help until the access is allowed. Elsewhere such a refusal is
    /// `DurabilityUnknown`: a network file system may give it after it
    /// changed something.
    AccessDenied,
    /// An append region whose header may be older than the last one written
    /// (`AppendRegion::may_be_older`): a newer generation, with
    /// acknowledged records, may lie where the next append or page would go.
    /// The append position was not set, the page not written, the region not
    /// grown, or the store not copied; nothing was written. Look for that generation's records, then recycle the
    /// region, or go on with this generation (`accept_older`). See
    /// `AppendRegion::recover`.
    MayBeOlder,
    /// Windows, on a local volume: its file system says that it does not
    /// offer the change of a name (a replace's rename, a remove), in either
    /// form Windows has for it. Nothing changed, and the handle is not
    /// poisoned; calling again does not help: keep the directory on another
    /// file system. On a network volume the same answer is
    /// `DurabilityUnknown`, as is every other failure of the change.
    NotOffered,
}

#[allow(deprecated)] // until 1.0 takes the names out
impl fmt::Display for NotWrittenCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Misaligned => "offset or length is not block-aligned",
            Self::OutOfBounds => "range extends past the end of the region",
            Self::ForeignPosition => "position belongs to another region or volume",
            Self::StaleGeneration => "position belongs to an older generation of the region",
            Self::OverwritesDurable => "write would overwrite durable bytes",
            Self::PoolExhausted => "no free I/O buffer of the needed size",
            Self::TooManyInFlight => "too many writes in flight on the region",
            Self::NotReady => "region is not ready",
            Self::RegionFull => "region has no room for the append",
            Self::Empty => "data is empty",
            Self::TooLarge => "data exceeds the object's capacity",
            Self::InvalidName => "name refused (empty, too long, holding NUL, or not allowed here)",
            Self::ReadOnly => "store is open read-only",
            Self::QueueFull => "device queue (or submitter) is full",
            Self::Interrupted => {
                "interrupted before any I/O was issued, or a read's bytes never came back"
            }
            Self::NotPositioned => "append position unknown after reopen; call recover or resume_at first",
            Self::Overlap => "two writes in one batch overlap",
            Self::ForeignBuffer => "the buffer is not from this store's pool",
            Self::Frozen => "allocation is frozen: a table page is stale or lost",
            Self::InvalidOptions => "the options contradict each other",
            Self::NotPrefix => "a dependency on an append region is not a durable prefix",
            Self::SameDevice => "two copies are not on devices known to be distinct",
            Self::Paced => "background work paced while commits are active: reap and retry",
            Self::WrongWayRound => {
                "the two stores are the wrong way round: the first is a copy made from the second (give the store it was made from first, then the copy)"
            }
            Self::SyncedFolder => {
                "a cloud program syncs this folder and may remove, replace or copy the file while it is in use: choose another folder (Trust::synced_folders allows it)"
            }
            Self::SwapUnfinished => {
                "a crash cut a swap into this place short: run the swap again with the same copy to finish it (that copy holds the data: keep it; a store made here since goes elsewhere first)"
            }
            Self::SourceChanged => {
                "the source or its copy changed since the copy was made: copy again, and remove this copy only once you know that the store in place is the one with your data"
            }
            Self::NoStamp => "no source stamp beside the copy: not a copy made by copy_store, or its swap finished",
            Self::LossyCopy => "the copy could not carry everything across: accept its losses to swap it in",
            Self::RollbackPending => {
                "the shadow region reports a rollback: accept it before committing"
            }
            Self::NameBusy => {
                "another handle or program holds the name (it is being deleted, or is open without sharing deletes): the target was not changed"
            }
            Self::AccessDenied => {
                "the system refused access to the name (a read-only file, or its permissions): the target was not changed"
            }
            Self::NotOffered => {
                "the file system does not offer the change of a name (a rename, a remove): nothing was changed"
            }
            Self::MayBeOlder => {
                "the region's newest header is damaged or gone, and an older one is in use: a newer generation's records may lie where the next write would go (look for them, then recycle the region, or accept_older)"
            }
            Self::SwapPending => {
                "the directory holds a copy's source stamp and no store: finish the swap out of it, or remove store.sio.source"
            }
        })
    }
}

/// What the domain was poisoned by.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FirstCause {
    /// The failed operation (or the caller's explicit poison).
    pub op: Option<Op>,
    /// The raw error, if any.
    pub raw: Option<OsError>,
    /// What the drive itself reported, if that is why:
    /// [`Reason::BackupFailed`] when its power-loss backup failed while the
    /// store was open (no operation failed then).
    pub reason: Option<Reason>,
}

impl FirstCause {
    /// The failed operation and its raw error, as far as each is known.
    #[doc(hidden)]
    #[must_use]
    pub const fn new(op: Option<Op>, raw: Option<OsError>) -> Self {
        Self {
            op,
            raw,
            reason: None,
        }
    }

    /// What the drive reported about itself (made by a store's own check).
    #[doc(hidden)]
    #[must_use]
    pub const fn reported(reason: Reason) -> Self {
        Self {
            op: None,
            raw: None,
            reason: Some(reason),
        }
    }
}

/// Corruption store-io detected in its own metadata or on media.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CorruptionKind {
    /// The device reported an unreadable range.
    MediaError,
    /// A store-io header failed its checksum in both copies.
    HeaderCrc,
    /// The container belongs to another volume than expected.
    #[deprecated(since = "0.9.4", note = "nothing returns it; it goes in 1.0")]
    IdentityMismatch,
    /// The metadata is internally inconsistent (overlaps, impossible fields).
    Metadata,
    /// Both copies of a small object hold the same generation with different bytes.
    Fork,
    /// The container is shorter than its own metadata says it is.
    Truncated,
}

/// A capability the platform, filesystem or device does not offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Capability {
    /// A newer on-disk format or incompatible feature flags, or a format-1
    /// store opened for writing (format 1 is read-only from 0.5: copy it to
    /// format 2 with `copy_store`).
    FormatVersion,
    /// Directory flushes.
    DirectoryFlush,
    /// Trimming in place.
    #[deprecated(since = "0.9.4", note = "nothing returns it; it goes in 1.0")]
    TrimInPlace,
    /// Unsharing cloned extents.
    Unshare,
    /// Atomic (untorn) writes of the requested size.
    #[deprecated(since = "0.9.4", note = "nothing returns it; it goes in 1.0")]
    AtomicWrite,
    /// The operation on this platform.
    Platform,
    // Last: the variants before it keep their 0.6.1 discriminants.
    /// Sharing a range's blocks with another file (a reflink clone).
    Clone,
}

/// What a lookup did not find, or found already existing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Named {
    /// A store at the given path.
    Store,
    /// A region with the given name.
    Region,
    /// A small-object slot with the given name.
    Slot,
    /// A file of a `Directory` with the given name.
    File,
}

/// What ran out: a space-accounting tag (tenant, class), store-io's own
/// table, or a region's own limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReserveTag {
    /// A caller-defined tag.
    Caller(u32),
    /// The region table is full.
    Table,
    /// The region is capped (its `max_size`): it cannot grow past its
    /// capacity.
    RegionLimit,
    /// The region's header lists as many extents as it can hold: it cannot
    /// grow past its capacity.
    Extents,
    /// The device or file system ran out of space during a growth.
    Growth,
}

/// Every error store-io returns.
///
/// A later release may add an error, or a fact to one whose pattern must
/// end with `..`; let a wildcard arm do what
/// [`Self::DurabilityUnknown`]'s does (what was written may or may not be
/// there).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Refused before any target changed: rejected before reaching the
    /// device, or after writing only the library's own scratch files (a
    /// `Directory` change's temporary files: a replace refused at a name
    /// that is busy or denied, or a fill out of buffers or queue room after earlier chunks),
    /// removed again. Nothing the caller named changed, so a retry once the
    /// cause is fixed is safe. From a `Directory` change, the display's
    /// "media untouched" means its targets.
    NotWritten {
        /// Why.
        cause: NotWrittenCause,
        /// Where.
        ctx: ErrorContext,
    },
    /// Submitted and failed; the bytes may or may not be durable. The barrier
    /// domain is now poisoned. Reopen and run recovery.
    DurabilityUnknown {
        /// The failed operation: another call's, where its failure overtook
        /// this one (`FlushData` where that has none, as after
        /// `Store::poison`).
        op: Op,
        /// The raw error, if the OS returned one (a short transfer has none).
        raw: Option<OsError>,
        /// Where.
        ctx: ErrorContext,
    },
    /// The barrier domain failed earlier; no write or barrier will succeed on
    /// it. What a durable append or a barrier had written before stays in
    /// doubt. Reads still work. Reopen and run recovery.
    Poisoned {
        /// The failure that poisoned the domain.
        first: FirstCause,
    },
    /// Reservation or provisioning ran out of space or quota. Nothing was
    /// written and nothing is poisoned.
    NoSpace {
        /// The accounting tag that ran out.
        tag: ReserveTag,
        /// Where.
        ctx: ErrorContext,
    },
    /// store-io's own metadata or the media is damaged.
    Corruption {
        /// What kind.
        kind: CorruptionKind,
        /// Where.
        ctx: ErrorContext,
    },
    /// The device or stack is known to drop or fake durability. Use another
    /// device, or override explicitly (every receipt is then labelled).
    #[non_exhaustive]
    UnsafeDevice {
        /// Why.
        reasons: ReasonSet,
    },
    /// The evidence is incomplete; durability cannot be confirmed. Attest the
    /// device or override explicitly.
    #[non_exhaustive]
    Unverified {
        /// What could not be read.
        missing: MissingSet,
        /// What makes it unverifiable.
        reasons: ReasonSet,
    },
    /// The platform, filesystem or device does not support the operation.
    #[non_exhaustive]
    Unsupported {
        /// The missing capability.
        what: Capability,
    },
    /// Another holder has the lock: a store held by another handle (in
    /// this or another process; a writer and a reader exclude each other),
    /// or a directory another handle or process is replacing in.
    Locked,
    /// The named store, region or slot does not exist.
    #[non_exhaustive]
    NotFound {
        /// What was looked up.
        what: Named,
    },
    /// The named store, region or slot already exists.
    #[non_exhaustive]
    AlreadyExists {
        /// What was created.
        what: Named,
    },
    /// A setup or metadata operation failed before any data I/O.
    Io {
        /// The operation.
        op: Op,
        /// The raw error.
        raw: OsError,
        /// Where.
        ctx: ErrorContext,
    },
    /// A batch of changes stopped partway, every change it made complete
    /// and durable and none of the rest made: the first `done` were made
    /// and are durable, then the next was refused for `cause` before it
    /// changed anything, and no later one was tried. This call poisoned
    /// nothing. Today only `Directory::replace_batch` returns it, when a
    /// rename meets a name another handle holds (`NameBusy`, Windows) or
    /// the system refuses access to (`AccessDenied`)
    /// after `done` renames, which it flushes first.
    ///
    /// Not `NotWritten`: `done` targets changed, so the batch is not
    /// untouched and a retry of all of it is not the same request (retry
    /// the items from `done` on). Not `DurabilityUnknown`: the state of
    /// every target is known, and the handle stays usable.
    #[non_exhaustive]
    PartlyApplied {
        /// How many of the batch's first changes were made, durably.
        done: usize,
        /// Why the next change was refused (it and every later one not
        /// made).
        cause: NotWrittenCause,
    },
}

/// Builds the variants whose fields a later release may add to.
impl Error {
    /// [`Self::UnsafeDevice`], for `reasons`.
    #[must_use]
    pub const fn unsafe_device(reasons: ReasonSet) -> Self {
        Self::UnsafeDevice { reasons }
    }

    /// [`Self::Unverified`], for what is `missing` and for `reasons`.
    #[must_use]
    pub const fn unverified(missing: MissingSet, reasons: ReasonSet) -> Self {
        Self::Unverified { missing, reasons }
    }

    /// [`Self::Unsupported`]: `what` is not there.
    #[must_use]
    pub const fn unsupported(what: Capability) -> Self {
        Self::Unsupported { what }
    }

    /// [`Self::NotFound`]: no such `what`.
    #[must_use]
    pub const fn not_found(what: Named) -> Self {
        Self::NotFound { what }
    }

    /// [`Self::AlreadyExists`]: `what` is there.
    #[must_use]
    pub const fn already_exists(what: Named) -> Self {
        Self::AlreadyExists { what }
    }

    /// [`Self::PartlyApplied`]: `done` changes made, the next refused for
    /// `cause`.
    #[must_use]
    pub const fn partly_applied(done: usize, cause: NotWrittenCause) -> Self {
        Self::PartlyApplied { done, cause }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotWritten {
                cause:
                    cause @ (NotWrittenCause::NameBusy
                    | NotWrittenCause::AccessDenied
                    | NotWrittenCause::NotOffered),
                ctx,
            } => write!(f, "not written ({cause}){ctx}; targets untouched"),
            Self::NotWritten { cause, ctx } => match (ctx.option(), ctx.wrong()) {
                (Some(option), _) => write!(f, "not written ({option}){ctx}; media untouched"),
                (_, Some(wrong)) => write!(f, "not written ({wrong}){ctx}; media untouched"),
                _ => write!(f, "not written ({cause}){ctx}; media untouched"),
            },
            Self::PartlyApplied { done, cause } => write!(
                f,
                "partly applied: the first {done} changes made and durable, then not written ({cause}); the rest untouched, this call poisoned nothing"
            ),
            Self::DurabilityUnknown { ctx, .. } if ctx.reason() == Some(Reason::BackupFailed) => {
                write!(
                    f,
                    "the drive reports that its power-loss backup has failed, found after a change was written{ctx}; durability unknown: a power cut may undo it; nothing more is written; reading still works; copy or export the store to another drive before any power cut"
                )
            }
            Self::DurabilityUnknown { op, raw, ctx } => {
                write!(f, "{op} failed after submission{ctx}")?;
                if let Some(r) = raw {
                    write!(f, " ({r})")?;
                }
                f.write_str("; durability unknown, device domain poisoned; reopen and recover")
            }
            Self::Poisoned {
                first:
                    FirstCause {
                        reason: Some(Reason::BackupFailed),
                        ..
                    },
            } => f.write_str(
                "the drive reports that its power-loss backup has failed: nothing more is written; reading still works; copy or export the store to another drive before any power cut",
            ),
            Self::Poisoned { first } => {
                f.write_str("device domain poisoned by an earlier failure")?;
                if let Some(op) = first.op {
                    write!(f, " ({op}")?;
                    if let Some(r) = first.raw {
                        write!(f, ": {r}")?;
                    }
                    f.write_str(")")?;
                }
                f.write_str("; reopen and recover")
            }
            Self::NoSpace { tag, ctx } => write!(f, "no space for {tag:?}{ctx}; nothing committed"),
            Self::Corruption { kind, ctx } => write!(f, "corruption: {kind:?}{ctx}"),
            Self::UnsafeDevice { reasons } => {
                write_reasons(f, "device is unsafe for durable writes", reasons)
            }
            Self::Unverified { missing, reasons } => {
                write_reasons(f, "device durability is unverified", reasons)?;
                if !missing.is_empty() {
                    f.write_str("; missing:")?;
                    for m in missing.iter() {
                        write!(f, " {m};")?;
                    }
                }
                Ok(())
            }
            Self::Unsupported {
                what: Capability::FormatVersion,
            } => write!(
                f,
                "unsupported: FormatVersion (a store or an export of a newer format, or a format-1 store \
                 opened for writing: format 1 is read-only; copy it to format 2 with \
                 copy_store or `store-io copy`)"
            ),
            Self::Unsupported { what } => write!(f, "unsupported: {what:?}"),
            Self::Locked => {
                f.write_str("locked by another holder (a store's owner, or a directory's writer)")
            }
            Self::NotFound { what } => write!(f, "{what:?} not found"),
            Self::AlreadyExists { what } => write!(f, "{what:?} already exists"),
            Self::Io { op, raw, ctx } => write!(f, "{op} failed{ctx} ({raw})"),
        }
    }
}

fn write_reasons(f: &mut fmt::Formatter<'_>, head: &str, reasons: &ReasonSet) -> fmt::Result {
    f.write_str(head)?;
    for (i, r) in reasons.iter().enumerate() {
        f.write_str(if i == 0 { ": " } else { "; " })?;
        write!(f, "{r}")?;
    }
    Ok(())
}

impl std::error::Error for Error {}

/// `Result` with [`Error`].
pub type Result<T> = core::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::class::Reason;

    #[test]
    fn test_a_refused_option_is_named() {
        let e = |o: RefusedOption| o.refused().to_string();
        let o = RefusedOption::new("depth", 0, (1, 8));
        assert_eq!(
            e(o),
            "not written (depth is 0, allowed: 1 to 8); media untouched"
        );
        assert_eq!(
            e(o.with_note("a multiple of 2")),
            "not written (depth is 0, allowed: 1 to 8, a multiple of 2); media untouched"
        );
        assert_eq!(
            e(RefusedOption::new("max_size", 1, (2, u64::MAX))),
            "not written (max_size is 1, allowed: 2 or more); media untouched"
        );
        let Error::NotWritten { cause, ctx } = o.refused() else {
            panic!("another error")
        };
        assert_eq!(cause, NotWrittenCause::InvalidOptions);
        assert_eq!(ctx.option(), Some(&o));
        assert_eq!((ctx.file(), ctx.reason(), ctx.region), (None, None, None));
        assert_eq!(ErrorContext::default().with_file("a").option(), None);
        let worded = Error::NotWritten {
            cause: NotWrittenCause::InvalidOptions,
            ctx: ErrorContext::default().with_wrong("no region is named"),
        };
        assert_eq!(
            worded.to_string(),
            "not written (no region is named); media untouched"
        );
    }

    #[test]
    fn test_error_is_small() {
        assert!(
            core::mem::size_of::<Error>() <= 64,
            "{}",
            core::mem::size_of::<Error>()
        );
    }

    #[test]
    fn test_display_is_actionable() {
        let e = Error::DurabilityUnknown {
            op: Op::FlushData,
            raw: Some(OsError {
                code: 5,
                source: OsErrorSource::Errno,
            }),
            ctx: ErrorContext::new(Some(RegionId::from_raw(2)), None),
        };
        assert_eq!(
            e.to_string(),
            "data flush failed after submission region r2 (errno 5); durability unknown, device domain poisoned; reopen and recover"
        );
        let e = Error::UnsafeDevice {
            reasons: ReasonSet::new().with(Reason::NoBarrier),
        };
        assert_eq!(
            e.to_string(),
            "device is unsafe for durable writes: mounted without write barriers"
        );
        let busy = NotWrittenCause::NameBusy;
        for cause in [
            busy,
            NotWrittenCause::AccessDenied,
            NotWrittenCause::NotOffered,
        ] {
            let e = Error::NotWritten {
                cause,
                ctx: ErrorContext::default(),
            };
            assert_eq!(
                e.to_string(),
                format!("not written ({cause}); targets untouched")
            );
        }
        let e = Error::NotWritten {
            cause: NotWrittenCause::QueueFull,
            ctx: ErrorContext::default(),
        };
        assert!(e.to_string().ends_with("; media untouched"), "{e}");
        let e = Error::PartlyApplied {
            done: 2,
            cause: busy,
        };
        assert_eq!(
            e.to_string(),
            format!(
                "partly applied: the first 2 changes made and durable, then not written ({busy}); the rest untouched, this call poisoned nothing"
            )
        );
    }
}
