//! Durability classes, receipt labels, and the reason and missing-evidence
//! vocabularies that explain them.

use core::fmt;

use crate::set::{BitSet, flag_enum};

/// The class of an I/O (PLANNING R5.4): what a device's pacing does with
/// it. Pacing changes when background work reaches the device, never what
/// is written or when it is durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum IoClass {
    /// Work a caller waits on: every blocking write, batch and slot commit,
    /// and a `Submitter`'s writes unless configured otherwise. Never paced;
    /// its flushes mark its device's commits active.
    #[default]
    Commit,
    /// A blocking read. Never paced, never counted as activity.
    Read,
    /// Background work: scans, read streams, export, import, `copy_store`,
    /// unshare, and `Submitter`s configured so. Always split into pieces;
    /// paced while the device's commits are active.
    Background,
}

impl IoClass {
    /// Whether this class is paced (only [`Self::Background`]).
    #[inline]
    #[must_use]
    pub const fn is_background(self) -> bool {
        matches!(self, Self::Background)
    }

    /// Whether this class's flushes and writes mark commits active (only
    /// [`Self::Commit`]).
    #[inline]
    #[must_use]
    pub const fn is_commit(self) -> bool {
        matches!(self, Self::Commit)
    }
}

impl fmt::Display for IoClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Commit => "commit",
            Self::Read => "read",
            Self::Background => "background",
        })
    }
}

/// What a completed durable operation means on this device.
///
/// Decided per device from evidence the device and operating system report
/// (never from operating-system cache toggles, vendor tables or timing).
///
/// A later release may add a class. Ask [`Self::at_least`] rather than match:
/// it places every class, a new one too. In a `match`, let the wildcard arm
/// do what [`Self::Unsafe`]'s does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DurabilityClass {
    /// The device reports no volatile write cache (or store-io's own list
    /// holds a power-cut certificate for that exact drive) and its health is
    /// known to be good: a completed
    /// direct write into a ready region is durable; barriers need no flush.
    PowerSafe,
    /// The device has a volatile cache and the stack passes flushes: data is
    /// durable once a flush issued after the write completed has completed.
    FlushRequired,
    /// The evidence could hide suppressed flushes. Durable opens are refused
    /// unless attested or overridden.
    Unverified,
    /// The stack is known to drop or fake durability. Durable opens are
    /// refused unless overridden.
    Unsafe,
}

impl DurabilityClass {
    /// Whether this class promises at least what `floor` does. From the
    /// strongest: `PowerSafe`, `FlushRequired`, `Unverified`, `Unsafe`.
    ///
    /// ```
    /// use store_io_core::class::DurabilityClass::{FlushRequired, PowerSafe, Unverified};
    ///
    /// assert!(PowerSafe.at_least(FlushRequired));
    /// assert!(!Unverified.at_least(FlushRequired));
    /// ```
    #[inline]
    #[must_use]
    pub const fn at_least(self, floor: Self) -> bool {
        self.rank() >= floor.rank()
    }

    /// Its place among the classes, the strongest highest. A new class goes
    /// where what it promises puts it.
    const fn rank(self) -> u8 {
        match self {
            Self::Unsafe => 0,
            Self::Unverified => 1,
            Self::FlushRequired => 2,
            Self::PowerSafe => 3,
        }
    }

    /// Whether a durable open is allowed without attestation or override.
    #[inline]
    #[must_use]
    pub const fn allows_durable(self) -> bool {
        matches!(self, Self::PowerSafe | Self::FlushRequired)
    }

    /// Whether barriers must issue a device flush.
    #[inline]
    #[must_use]
    pub const fn needs_flush(self) -> bool {
        !matches!(self, Self::PowerSafe)
    }
}

impl fmt::Display for DurabilityClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::PowerSafe => "power-safe",
            Self::FlushRequired => "flush-required",
            Self::Unverified => "unverified",
            Self::Unsafe => "unsafe",
        })
    }
}

flag_enum! {
    /// Why a device was classed below power-safe or refused, or why no
    /// certificate counts for it.
    #[non_exhaustive]
    pub enum Reason {
        /// filesystem cannot provide durable direct I/O (tmpfs, FUSE, network, 9p, FAT, RAM disk)
        FsUnsafe = 0,
        /// filesystem not yet qualified for durable writes
        FsUnqualified = 1,
        /// mounted with data journaling
        DataJournal = 2,
        /// mounted without write barriers
        NoBarrier = 3,
        /// filesystem syncs disabled (for example ZFS sync=disabled)
        SyncDisabled = 4,
        /// file has data journaling, compression or software encryption enabled
        InodeFlags = 5,
        /// errors=continue or no journal: metadata errors may be ignored
        WeakErrorMode = 6,
        /// operating system reports write-through over a device with a volatile cache
        FlushSuppressed = 7,
        /// operating system reports that cache flushes are not supported
        FlushUnsupported = 8,
        /// "turn off write-cache buffer flushing" is set: flushes never reach the device
        UserPowerProtection = 9,
        /// parity RAID without a write journal or partial parity log
        ParityWriteHole = 10,
        /// mirror member acknowledges before writing (write-behind)
        WriteBehind = 11,
        /// a write-back cache layer sits in the stack
        CacheLayer = 12,
        /// a thin, copy-on-write or virtual-disk layer may allocate on overwrite
        AllocatingLayer = 13,
        /// running under a hypervisor, which may drop or delay flushes
        Hypervisor = 14,
        /// a filter driver or software encryption layer sits in the stack
        FilterDriver = 15,
        /// device bus (USB) commonly drops or reorders flushes
        UntrustedBus = 16,
        /// SMART reports the volatile-memory backup has failed
        BackupFailed = 17,
        /// volatile write cache state could not be read
        CacheStateUnknown = 18,
        /// the full-flush primitive (macOS F_FULLFSYNC) is not supported, or was not checked
        FullFlushUnsupported = 19,
        /// known kernel or driver bug affecting this configuration
        #[deprecated(since = "0.9.4", note = "nothing returns it; it goes in 1.0")]
        KnownBug = 20,
        /// device not known to be internal (an external drive, a disk image, or not identified)
        DeviceNotInternal = 21,
        /// device kept by another system: over a network or fabric (NVMe over fabrics, iSCSI, Fibre Channel, NBD, RBD) or a user-space server
        RemoteTarget = 22,
        /// a storage pool (Windows Storage Spaces) with its own resiliency and caching sits under the volume
        StoragePool = 23,
        /// mount options or file flags could not be read (one of them may make writes unsafe)
        MountUnread = 24,
        /// this drive model has a power-cut certificate, but none covers this firmware, capacity, block format, file system and stack, or one of them could not be read
        CertificateDiffers = 25,
        /// a cloud program syncs this folder and may remove, replace or copy the file while it is in use: keep the store elsewhere (copy_store takes it to another folder)
        SyncedFolder = 26,
    }
}

flag_enum! {
    /// Evidence the probe could not obtain.
    #[non_exhaustive]
    pub enum Missing {
        /// device identify data (needs a readable device node)
        Identify = 0,
        /// SMART / health log (needs privilege on Linux)
        Smart = 1,
        /// volatile write cache presence
        CachePresence = 2,
        /// volatile write cache enabled state
        CacheEnabled = 3,
        /// operating-system cache mode
        OsCacheMode = 4,
        /// device atomic-write fields
        AtomicFields = 5,
        /// direct-I/O alignment
        DioAlignment = 6,
        /// storage stack layers below the filesystem
        Stack = 7,
        /// filesystem mount options
        MountOptions = 8,
        /// file attribute flags
        InodeFlags = 9,
        /// page-cache residency of a range (Linux `cachestat`)
        PageCache = 10,
    }
}

/// Set of [`Reason`]s.
pub type ReasonSet = BitSet<Reason>;
/// Set of [`Missing`] evidence items.
pub type MissingSet = BitSet<Missing>;

/// The number of a certificate on store-io's own list
/// ([`Certificate`](crate::certificate::Certificate)), or one the operator
/// chose for an attestation. A number, and never more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CertId(pub u64);

/// Why the holder of a receipt may trust it.
///
/// A later release may add a label. Ask [`Self::is_backed`] rather than
/// match; in a `match`, let the wildcard arm do what [`Self::Overridden`]'s
/// does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReceiptLabel {
    /// The class comes from the device's own evidence.
    Evidence,
    /// store-io's own list holds a power-cut certificate for this exact
    /// drive ([`CERTIFICATES`](crate::certificate::CERTIFICATES)). No caller
    /// can set it.
    Certified(CertId),
    /// The class was lifted from unverified by an operator attestation.
    Attested(CertId),
    /// The device is unverified or unsafe and the caller overrode the refusal;
    /// the receipt proves only that store-io issued the most conservative
    /// primitive available.
    Overridden(ReasonSet),
}

impl ReceiptLabel {
    /// Whether something checked stands behind the receipt: the device's
    /// own evidence or a certificate. False for an operator's word
    /// (`Attested`) and for an overridden refusal.
    #[inline]
    #[must_use]
    pub const fn is_backed(self) -> bool {
        matches!(self, Self::Evidence | Self::Certified(_))
    }
}

impl fmt::Display for ReceiptLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Evidence => f.write_str("evidence"),
            Self::Certified(id) => write!(f, "certified({:#x})", id.0),
            Self::Attested(id) => write!(f, "attested({:#x})", id.0),
            Self::Overridden(r) => {
                f.write_str("overridden(")?;
                for (i, reason) in r.iter().enumerate() {
                    if i > 0 {
                        f.write_str("; ")?;
                    }
                    write!(f, "{reason}")?;
                }
                f.write_str(")")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every class against every floor, and what backs a label.
    #[test]
    fn test_the_questions_on_classes_and_labels() {
        use DurabilityClass::{FlushRequired, PowerSafe, Unsafe, Unverified};
        let all = [Unsafe, Unverified, FlushRequired, PowerSafe];
        for (i, a) in all.into_iter().enumerate() {
            for (j, b) in all.into_iter().enumerate() {
                assert_eq!(a.at_least(b), i >= j, "{a} at least {b}");
            }
            assert_eq!(a.allows_durable(), a.at_least(FlushRequired), "{a}");
        }
        assert!(ReceiptLabel::Evidence.is_backed());
        assert!(ReceiptLabel::Certified(CertId(1)).is_backed());
        assert!(!ReceiptLabel::Attested(CertId(1)).is_backed());
        assert!(!ReceiptLabel::Overridden(ReasonSet::new()).is_backed());
    }

    #[test]
    fn test_io_class_defaults_to_commit_and_names_itself() {
        assert_eq!(IoClass::default(), IoClass::Commit);
        assert!(IoClass::Commit.is_commit() && !IoClass::Commit.is_background());
        assert!(!IoClass::Read.is_commit() && !IoClass::Read.is_background());
        assert!(IoClass::Background.is_background() && !IoClass::Background.is_commit());
        assert_eq!(IoClass::Background.to_string(), "background");
        assert_eq!(IoClass::Read.to_string(), "read");
        assert_eq!(IoClass::Commit.to_string(), "commit");
    }

    #[test]
    fn test_class_rules() {
        assert!(DurabilityClass::PowerSafe.allows_durable());
        assert!(!DurabilityClass::PowerSafe.needs_flush());
        assert!(DurabilityClass::FlushRequired.needs_flush());
        assert!(!DurabilityClass::Unverified.allows_durable());
        assert!(!DurabilityClass::Unsafe.allows_durable());
    }

    #[test]
    fn test_label_display_lists_reasons() {
        let l = ReceiptLabel::Overridden(ReasonSet::new().with(Reason::NoBarrier));
        assert_eq!(l.to_string(), "overridden(mounted without write barriers)");
    }
}
