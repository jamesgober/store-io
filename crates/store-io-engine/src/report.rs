//! How a [`StoreReport`] prints, and the unavailable-region report (D-090).

use store_io_core::RegionId;
use store_io_core::class::Reason;
use store_io_core::error::CorruptionKind;
use store_io_format::meta::RegionKind;

use crate::store::{LARGEST_IO, LEAST_BUFFERS, StoreOptions, StoreReport};

impl core::fmt::Display for StoreReport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let d = &self.decision;
        writeln!(f, "volume           {}", self.volume)?;
        writeln!(
            f,
            "io               {} ({})",
            self.io.interface, self.io.reason
        )?;
        writeln!(f, "class            {}", d.class)?;
        writeln!(f, "label            {}", d.label)?;
        writeln!(f, "durable open     {:?}", d.durable_open)?;
        if d.power_safe_candidate {
            writeln!(
                f,
                "note             device reports no volatile cache, or has a power-safe certificate; health unreadable (power-safe candidate)"
            )?;
        }
        for r in d.reasons.iter() {
            let what = match r {
                Reason::SyncedFolder => "WARNING",
                _ => "reason ",
            };
            writeln!(f, "{what}          {r}")?;
        }
        for m in d.missing.iter() {
            writeln!(f, "missing          {m}")?;
        }
        writeln!(f, "flush execution  inline (leader)")?;
        writeln!(f, "block size       {}", self.block_size)?;
        writeln!(f, "table capacity   {} regions", self.table_capacity)?;
        writeln!(f, "filesystem       {:?}", self.evidence.fs.kind)?;
        writeln!(f, "sync program     {}", self.evidence.fs.sync)?;
        if self.shared() != store_io_core::evidence::SharedExtents::NotAsked {
            match self.shared_bytes {
                Some(n) => writeln!(f, "shared blocks    {:?} ({n} bytes)", self.shared())?,
                None => writeln!(f, "shared blocks    {:?}", self.shared())?,
            }
        }
        if self.numa.policy != crate::NumaPolicy::Off {
            writeln!(
                f,
                "numa             pool {}, flush thread {}",
                self.numa.arena,
                self.numa.flush_thread()
            )?;
        }
        writeln!(f, "bus              {:?}", self.evidence.device.bus)?;
        writeln!(f, "internal         {:?}", self.evidence.device.internal)?;
        if let Some(m) = &self.evidence.device.model {
            writeln!(f, "model            {m}")?;
        }
        if let Some(fw) = &self.evidence.device.firmware {
            writeln!(f, "firmware         {fw}")?;
        }
        if let Some(capacity) = self.evidence.device.capacity {
            writeln!(
                f,
                "capacity         {capacity} bytes, blocks of {}",
                self.evidence.device.logical_block
            )?;
        }
        #[allow(deprecated)] // `adjusted`, until 1.0
        for a in &self.adjusted {
            writeln!(f, "option           {a}")?;
        }
        for u in &self.unavailable {
            writeln!(f, "unavailable      {u}")?;
        }
        writeln!(f, "format           {}", self.format)?;
        if self.format == store_io_format::slot::FORMAT_2 {
            write!(f, "{}", self.metadata)?;
        } else if self.metadata.retried_reads > 0 {
            writeln!(f, "retried reads    {}", self.metadata.retried_reads)?;
        }
        write!(
            f,
            "mode             {}",
            if self.read_only {
                "read-only"
            } else {
                "read-write"
            }
        )
    }
}

/// A [`StoreOptions`] value outside its range, for which the store uses the
/// nearest one inside ([`StoreReport::adjusted`]).
///
/// From 1.0 on such a value is refused instead.
#[deprecated(
    since = "0.9.5",
    note = "the printed report names these options; 1.0 refuses them, and this goes"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AdjustedOption {
    /// The field of [`StoreOptions`].
    pub option: &'static str,
    /// The value given.
    pub given: u64,
    /// The value used.
    pub used: u64,
    /// The smallest and the largest value allowed.
    pub allowed: (u64, u64),
}

#[allow(deprecated)] // `adjusted`, until 1.0
impl core::fmt::Display for AdjustedOption {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (least, most) = self.allowed;
        write!(
            f,
            "{} is {}, outside {least} to {most}: {} used (refused from 1.0 on)",
            self.option, self.given, self.used
        )
    }
}

/// The values of `opts` outside their ranges. `made`: by a create, which
/// alone uses the table slot's size.
#[allow(deprecated)] // `adjusted`, until 1.0
pub(crate) fn adjusted(opts: &StoreOptions, made: bool) -> Vec<AdjustedOption> {
    use crate::layout::{MAX_LOG2_BLOCK, MIN_LOG2_BLOCK};
    let table = (u64::from(MIN_LOG2_BLOCK), u64::from(MAX_LOG2_BLOCK));
    let slots = crate::domain::MAX_FLUSH_SLOTS as u64;
    let (io, most_io) = (crate::store::LEAST_MAX_IO as u64, LARGEST_IO as u64);
    let of = |option, given, least, most| {
        let used = u64::clamp(given, least, most);
        (used != given).then_some(AdjustedOption {
            option,
            given,
            used,
            allowed: (least, most),
        })
    };
    let slot = u64::from(opts.log2_table_slot);
    [
        of("log2_table_slot", slot, table.0, table.1).filter(|_| made),
        of("max_io", opts.max_io as u64, io, most_io),
        of("max_write", opts.max_write as u64, 0, most_io),
        of(
            "buffers_per_class",
            u64::from(opts.buffers_per_class),
            u64::from(LEAST_BUFFERS),
            // More fails the create or open.
            16_777_215,
        ),
        of(
            "queue_depth",
            u64::from(opts.queue_depth),
            1,
            u64::from(u32::MAX),
        ),
        of(
            "flushes_in_flight",
            u64::from(opts.flushes_in_flight),
            1,
            slots,
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Why a region the region table names could not be opened (D-090).
///
/// Such a region is never used as ready and its name stays reserved; a lookup
/// returns [`Error::Corruption`](store_io_core::error::Error::Corruption) naming the region, never `NotFound`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unavailable {
    /// The container is shorter than the region's extent.
    ContainerShort {
        /// Bytes the container must hold for this region.
        needed: u64,
        /// Bytes it holds.
        actual: u64,
    },
    /// Neither copy of the region's header is valid.
    HeaderUnreadable,
    /// The header passes its checksum but holds impossible values.
    HeaderInvalid,
    /// The header belongs to another region or another kind of region.
    HeaderMismatch,
    /// The header says the region was released while the table says ready.
    HeaderReleased,
    /// Format 2: the table entry itself holds impossible values (its span
    /// stays reserved).
    EntryInvalid,
    /// Format 2: the header's extents do not match the entry (their sum,
    /// the span, the table area, or an overlap within the region).
    ExtentsInvalid,
    /// Format 2: a region with a newer (or equal) footprint overlaps it.
    Overlaps,
    /// Format 2: a region with a newer (or equal) footprint has its name.
    NameTaken,
}

impl Unavailable {
    /// The corruption kind a lookup of such a region reports.
    #[must_use]
    pub fn corruption_kind(&self) -> CorruptionKind {
        match self {
            Self::ContainerShort { .. } => CorruptionKind::Truncated,
            Self::HeaderUnreadable => CorruptionKind::HeaderCrc,
            Self::HeaderInvalid
            | Self::HeaderMismatch
            | Self::HeaderReleased
            | Self::EntryInvalid
            | Self::ExtentsInvalid
            | Self::Overlaps
            | Self::NameTaken => CorruptionKind::Metadata,
        }
    }
}

impl core::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ContainerShort { needed, actual } => write!(
                f,
                "the container holds {actual} bytes but the region needs {needed}"
            ),
            Self::HeaderUnreadable => f.write_str("neither copy of its header is valid"),
            Self::HeaderInvalid => f.write_str("its header holds impossible values"),
            Self::HeaderMismatch => f.write_str("its header belongs to another region or kind"),
            Self::HeaderReleased => {
                f.write_str("its header says released while the table says ready")
            }
            Self::EntryInvalid => f.write_str("its table entry holds impossible values"),
            Self::ExtentsInvalid => f.write_str("its extents do not match its table entry"),
            Self::Overlaps => f.write_str("a newer region overlaps it"),
            Self::NameTaken => f.write_str("a newer region has its name"),
        }
    }
}

/// What one repair of a store did (v0.5 E6), as [`Store::repairs`](crate::Store::repairs)
/// returns it: for the caller's own log (the library prints nothing).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Repair {
    /// `release_unavailable`: an unavailable region's table entry released
    /// (its bytes untouched; its space free again where no other region's
    /// footprint lies).
    #[non_exhaustive]
    EntryReleased {
        /// The region, as `unavailable_regions` listed it.
        region: UnavailableRegion,
    },
    /// `release_unavailable`: a table entry of a kind this version does not
    /// know (`metadata.invalid_entries`) released.
    #[non_exhaustive]
    InvalidEntryReleased {
        /// Its table page.
        page: u32,
        /// Its sequence on the page.
        seq: u32,
    },
    /// `accept_page_rollback`: a stale page's winner made the page's
    /// content (whatever its lost commits held is given up).
    #[non_exhaustive]
    PageAccepted {
        /// The page.
        page: u32,
    },
    /// `ShadowRegion::accept_rollback`: a shadow region's rollback
    /// accepted (what its lost root held is given up; the root used
    /// stamped above every number that root may have held).
    #[non_exhaustive]
    ShadowRollbackAccepted {
        /// The rollback as the open reported it.
        rollback: ShadowRollback,
    },
}

/// What a shadow region's rollback gave up (`docs/FORMAT.md` section 22).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ShadowLoss {
    /// A later root is lost. `version` is its version when its root
    /// decoded, else one above the root used's (a lower bound).
    Lost {
        /// The lost root's version, or a lower bound on it.
        version: u64,
    },
    /// The other slot's age is unknown: a root of this version may be
    /// lost.
    PossiblyLost {
        /// The version that may be lost.
        version: u64,
    },
    /// No commit is lost, but a copy of the root is damaged.
    NoneLost,
}

impl core::fmt::Display for ShadowLoss {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Lost { version } => write!(f, "version {version} lost"),
            Self::PossiblyLost { version } => write!(f, "version {version} possibly lost"),
            Self::NoneLost => f.write_str("nothing lost, a copy damaged"),
        }
    }
}

/// The likely cause of a shadow region's rollback, not a proof
/// (`docs/FORMAT.md` section 22).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ShadowCause {
    /// The store was not closed cleanly and the damaged slot is the last
    /// write of the open that stopped: most often a commit torn in flight,
    /// never acknowledged.
    UncleanStop,
    /// Anything else: treat the lost root as acknowledged.
    Decayed,
}

impl core::fmt::Display for ShadowCause {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::UncleanStop => "an unclean stop",
            Self::Decayed => "decay",
        })
    }
}

/// A rollback a shadow region's open reported: its newest root could not
/// be used, and the root served is older (`docs/FORMAT.md` section 22).
/// The region refuses commits until the rollback is accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShadowRollback {
    /// The region's name.
    pub name: String,
    /// The region's id.
    pub id: RegionId,
    /// The version of the root served.
    pub version: u64,
    /// What it gave up.
    pub loss: ShadowLoss,
    /// Why, most likely.
    pub cause: ShadowCause,
}

impl core::fmt::Display for ShadowRollback {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "shadow region {:?} (id {}): version {} served, {}, likely {}",
            self.name,
            self.id.get(),
            self.version,
            self.loss,
            self.cause
        )
    }
}

/// A region copied or exported in full because its table page is stale,
/// and how much of it is known to be its data.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct VerifiedUpTo {
    /// The region's name.
    pub name: String,
    /// The data size its page recorded: only the bytes before it are known
    /// to be the region's acknowledged data.
    pub len: u64,
}

/// A region of a store, as `Store::regions` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RegionEntry {
    /// Its name, unique in the store.
    pub name: String,
    /// What it is for, and so which lookup opens it.
    pub kind: RegionKind,
}

/// Where an entry of the region table is.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EntryAt {
    /// The table page.
    pub page: u32,
    /// The entry's number on it, from 0.
    pub seq: u32,
}

impl EntryAt {
    pub(crate) const fn new(page: u32, seq: u32) -> Self {
        Self { page, seq }
    }
}

/// An extent a region's header lists that is not part of the region.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExtraExtent {
    /// The region.
    pub region: RegionId,
    /// Its first byte in the container.
    pub offset: u64,
    /// Its bytes.
    pub len: u64,
}

/// A table page whose newest copy is damaged.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StalePage {
    /// The page.
    pub page: u32,
    /// Every region header on it agrees with its entry.
    pub headers_agree: bool,
}

/// Why a store opened for writing takes no writes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ReadOnlyReason {
    /// The volume record is damaged and a table page holds a damaged copy.
    DamagedMetadata,
    /// The metadata carries a feature this version may read but not write.
    NewerFeature,
    /// An append region uses 512-byte blocks, which this version reads but
    /// does not write.
    SmallBlocks,
}

impl core::fmt::Display for ReadOnlyReason {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::DamagedMetadata => {
                "the volume record is damaged and a table page holds a damaged copy"
            }
            Self::NewerFeature => {
                "the metadata carries a feature this version may read but not write"
            }
            Self::SmallBlocks => {
                "an append region uses 512-byte blocks, which this version reads but does not write"
            }
        })
    }
}

/// A region the region table names that could not be opened (D-090).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnavailableRegion {
    /// The region's name.
    pub name: String,
    /// The region's id.
    pub id: RegionId,
    /// The region's kind.
    pub kind: RegionKind,
    /// Why it could not be opened.
    pub reason: Unavailable,
}

impl core::fmt::Display for UnavailableRegion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "region {:?} (id {}, {:?}): {}",
            self.name,
            self.id.get(),
            self.kind,
            self.reason
        )
    }
}
