//! Streaming export (PLANNING R5.6, D-148): a store's regions, their
//! attributes and their bytes, pushed in order to a caller's [`ExportSink`],
//! for backup, restore and replication shipping. How the stream travels is
//! the caller's: store-io does not frame it.
//!
//! **One plan, then each region at its turn.** Export shares `copy_store`'s
//! plan (`copy.rs`): every refusal and every volume fact is decided once,
//! before the sink is called, so the two cannot drift. Each region is then
//! looked up again at its turn: it must still be the planned (id,
//! generation), else the export fails (`StaleGeneration` if recycled,
//! `NotReady` if released), the region named. Sizes are fixed at the plan:
//! a page region grown since is exported at its planned size, a positioned
//! append region's durable prefix is clamped to its planned data size, and
//! a slot's object is read at its turn and refused `TooLarge` as the plan
//! refuses one.
//!
//! **What each kind exports.** A positioned append region its durable
//! prefix; an unpositioned one (any reopened store) its whole data area, as
//! read, with no durable length; a page region its data area, as read (a
//! writable store's pages may hold bytes not yet durable: the header says
//! the store was writable); a slot its committed object, as one chunk; a
//! region of a stale page (read-only opens only) its whole capacity and the
//! extra extent its header lists, by container offset.
//!
//! **Bytes.** One background read stream for the whole call, paced by the
//! call's record on the store's device group, its buffers taken before the
//! sink's `begin` (so the header carries its `lend`), each region added to
//! it at its turn. Chunks are owned: a sink may hold up to `lend - 1` of
//! them and drop them later. When the stream needs a buffer and every one
//! is lent, the sink's `settle` is called once; if it still holds them all,
//! the export fails `TooManyInFlight`. A media error fails the export at
//! once (a backup never has a silent hole).
//!
//! **What the report says.** The offset reached in the region being
//! exported counts only bytes the sink's `data` accepted, and with a
//! reference sink (`FileSink`, `StoreSink`) only bytes it wrote (a chunk it
//! holds in a piece not yet written counts none); a region counts as
//! exported only once `end_region` returned `Ok` (and, with a reference
//! sink, the sink made it durable: `FileSink` syncs its region files in
//! batches, D-190); the export is `complete` only once `finish` returned
//! `Ok`.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use store_io_core::error::{Error, ErrorContext, NotWrittenCause, Op, OsError};
use store_io_core::id::RegionId;
use store_io_format::exportinfo::{self, InfoHeader, RegionRecord};
use store_io_format::meta::{FillPattern, RegionKind, RegionName};
use store_io_format::meta2::{COMPAT_NEXT_USED, COMPAT_OLDER, max_object};
use store_io_platform::Platform;

use crate::call::{self, CallState};
use crate::copy::{CopyPlan, Facts};
use crate::io::{ctx_range, not_written};
use crate::lifecycle::retired_error;
use crate::slot_handle::committed_object;
use crate::store::{LiveRegion, Store, StoreOptions};
use crate::stream::{Chunk, Locator, ReadStream};

/// How [`Store::export_with`] exports.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ExportOptions {
    /// The regions to export, by name, each once (`None`: every region, in
    /// the store's order). A subset is exported in the store's order; the
    /// volume-wide refusals (a frozen store, lost or stale pages,
    /// unavailable entries) stand whatever it names.
    pub regions: Option<Vec<String>>,
    /// The export stream's reads in flight, 1 to
    /// [`MAX_DEPTH`](crate::MAX_DEPTH) (`None`: the stream's default, as
    /// [`StreamOptions`](crate::StreamOptions)).
    pub depth: Option<usize>,
    /// Export a store with stale or lost table pages or unavailable
    /// entries as far as it can be, as
    /// [`CopyOptions::accept_stale_pages`](crate::CopyOptions::accept_stale_pages):
    /// what is left out is in the header's [`VolumeFacts`]. A region of a
    /// stale page is exported in full, and only from a read-only open.
    pub accept_stale_pages: bool,
    /// Export a log or page region that may be an older generation than its
    /// last as it is, as
    /// [`CopyOptions::accept_older`](crate::CopyOptions::accept_older): the
    /// export says so ([`RegionInfo::maybe_older`]), and an import's region
    /// is in doubt as the source's is.
    pub accept_older: bool,
}

impl ExportOptions {
    /// Sets [`Self::regions`].
    #[must_use]
    pub fn with_regions(mut self, regions: Vec<String>) -> Self {
        self.regions = Some(regions);
        self
    }

    /// Sets [`Self::depth`].
    #[must_use]
    pub fn with_depth(mut self, depth: usize) -> Self {
        self.depth = Some(depth);
        self
    }

    /// Sets [`Self::accept_older`].
    #[must_use]
    pub fn with_accept_older(mut self, accept_older: bool) -> Self {
        self.accept_older = accept_older;
        self
    }

    /// Sets [`Self::accept_stale_pages`].
    #[must_use]
    pub fn with_accept_stale_pages(mut self, accept_stale_pages: bool) -> Self {
        self.accept_stale_pages = accept_stale_pages;
        self
    }
}

/// What the plan found about the volume as a whole (the facts
/// [`CopyReport`](crate::CopyReport) carries), so a restore never hides a
/// loss.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct VolumeFacts {
    /// Entries left out (unavailable, or of a kind this version does not
    /// know), in id order.
    pub omitted: Vec<RegionId>,
    /// Table pages lost: their regions are unknown.
    pub lost_pages: Vec<u32>,
    /// Table pages stale: their regions exported in full.
    pub stale_pages: Vec<u32>,
    /// Each region exported in full, with the data size its entry records
    /// (the bytes past it are its capacity's, as read).
    pub verified_up_to: Vec<crate::report::VerifiedUpTo>,
    /// Regions possibly superseded (another region's newer footprint may
    /// cover their bytes).
    pub superseded: Vec<String>,
}

/// What a sink's [`ExportSink::begin`] is told before the first region.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExportHeader {
    /// Regions that follow, exactly.
    pub region_count: u32,
    /// The store's block size: every region's data size is a multiple.
    pub block_size: u64,
    /// The volume's facts.
    pub facts: VolumeFacts,
    /// Whether the store was open for writing: a page region's bytes are
    /// then as read, possibly not yet durable.
    pub writable: bool,
    /// Chunks the export's stream lends at once: a sink holding `lend - 1`
    /// at most never meets `TooManyInFlight` by its own counting.
    pub lend: usize,
    /// An upper bound on the bytes a restore into a new store of the
    /// default geometry takes: its metadata, two header blocks per region,
    /// each region's data size (a capped region's cap when larger), each
    /// slot at the largest object a format-2 slot holds.
    pub total: u64,
}

/// One region, as a sink's [`ExportSink::region`] is told before its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RegionInfo {
    /// Its name.
    pub name: String,
    /// Its kind.
    pub kind: RegionKind,
    /// Its generation (a format-1 slot's: 1).
    pub generation: u64,
    /// Its space tag.
    pub tag: u32,
    /// Its growth cap, if capped.
    pub cap: Option<u64>,
    /// How its blocks were filled at provisioning.
    pub fill: FillPattern,
    /// The keyed fill's key.
    pub fill_key: [u8; 16],
    /// The store's block size.
    pub block_size: u64,
    /// Its data size as planned (a region exported in full: the length of
    /// what it exports).
    pub data_size: u64,
    /// A positioned append region's durable length as exported, at most
    /// `data_size` (`None`: an unpositioned append region's whole data
    /// area, as read, or another kind).
    pub durable_len: Option<u64>,
    /// A slot's committed object's length, `Some(0)` for an empty one
    /// (`None`: none committed, or another kind).
    pub object_len: Option<u64>,
    /// Exported in full (a region of a stale page).
    pub full_copy: bool,
    /// Possibly superseded.
    pub superseded: bool,
    /// A log or page region that may be an older generation than its last
    /// ([`AppendRegion::may_be_older`](crate::AppendRegion::may_be_older);
    /// exported only with [`ExportOptions::accept_older`]). An import's
    /// region says so too.
    pub maybe_older: bool,
    /// A log or page region whose next generation's number may have been a
    /// lost one's, records of which may still lie in its data: its next
    /// recycle leaves that number out. An import keeps it.
    pub next_used: bool,
}

impl RegionInfo {
    /// The bytes its region's data in the stream holds: a slot's object's
    /// length, an append region's durable length when it has one, else its
    /// data size.
    #[must_use]
    pub fn stream_len(&self) -> u64 {
        match self.kind {
            RegionKind::Slot => self.object_len.unwrap_or(0),
            _ => self.durable_len.unwrap_or(self.data_size),
        }
    }

    /// Whether a restore into a store of blocks of `block_size` can take
    /// it as it says, checked as untrusted input: a valid name, a kind an
    /// export holds (no shadow region), a non-zero generation, the block size the target's (a power of two from 512 to
    /// 65,536), a data size and cap in whole blocks with the cap at least
    /// the data size, a durable length only on an append region not
    /// exported in full and at most its data size, an object length only
    /// on a slot and at most what a slot holds, no slot exported in full,
    /// and its restored footprint (two header blocks and its data) within
    /// `u64`.
    ///
    /// # Errors
    ///
    /// `NotWritten(InvalidOptions)` at the first check that fails.
    pub fn validate(&self, block_size: u64) -> Result<(), Error> {
        let bad = || not_written(NotWrittenCause::InvalidOptions, ErrorContext::default());
        if RegionName::new(&self.name).is_err() || self.generation == 0 {
            return Err(bad());
        }
        // Only these are exported: a shadow region is refused at the plan.
        if !matches!(
            self.kind,
            RegionKind::Append | RegionKind::Page | RegionKind::Slot
        ) {
            return Err(bad());
        }
        let block = self.block_size;
        if block != block_size || !block.is_power_of_two() || !(512..=1 << 16).contains(&block) {
            return Err(bad());
        }
        if self.data_size % block != 0 {
            return Err(bad());
        }
        if let Some(cap) = self.cap {
            if cap < self.data_size || cap % block != 0 {
                return Err(bad());
            }
        }
        let slot = self.kind == RegionKind::Slot;
        if let Some(d) = self.durable_len {
            if self.kind != RegionKind::Append || self.full_copy || d > self.data_size {
                return Err(bad());
            }
        }
        if let Some(n) = self.object_len {
            let most = max_object(block.trailing_zeros() as u8) as u64;
            if !slot || n > most {
                return Err(bad());
            }
        }
        if self.full_copy && slot {
            return Err(bad());
        }
        let footprint = block
            .checked_mul(2)
            .and_then(|h| h.checked_add(self.cap.unwrap_or(0).max(self.data_size)));
        if footprint.is_none() {
            return Err(bad());
        }
        Ok(())
    }

    /// The format's record of it (`None` if its name is not a region name
    /// or its object length does not fit the record).
    pub(crate) fn to_record(&self) -> Option<RegionRecord> {
        Some(RegionRecord {
            name: RegionName::new(&self.name).ok()?,
            kind: self.kind,
            fill: self.fill,
            fill_key: self.fill_key,
            tag: self.tag,
            generation: self.generation,
            cap: self.cap,
            data_size: self.data_size,
            durable_len: self.durable_len,
            object_len: match self.object_len {
                Some(n) => Some(u32::try_from(n).ok()?),
                None => None,
            },
            stream_len: self.stream_len(),
            full_copy: self.full_copy,
            superseded: self.superseded,
            maybe_older: self.maybe_older,
            next_used: self.next_used,
        })
    }

    /// The region a record describes, in a stream of blocks of
    /// `block_size`.
    pub(crate) fn from_record(rec: &RegionRecord, block_size: u64) -> Self {
        Self {
            name: rec.name.as_str().to_owned(),
            kind: rec.kind,
            generation: rec.generation,
            tag: rec.tag,
            cap: rec.cap,
            fill: rec.fill,
            fill_key: rec.fill_key,
            block_size,
            data_size: rec.data_size,
            durable_len: rec.durable_len,
            object_len: rec.object_len.map(u64::from),
            full_copy: rec.full_copy,
            superseded: rec.superseded,
            maybe_older: rec.maybe_older,
            next_used: rec.next_used,
        }
    }

    /// Its bytes in format `exportinfo`'s region record (of a length that
    /// follows the record's version: store it with them), for a caller's own
    /// framing; the block size travels in the header ([`ExportHeader::to_bytes`]).
    ///
    /// # Errors
    ///
    /// `NotWritten(InvalidOptions)` if its fields cannot be a record (a
    /// name not a region name, an object length past `u32`, fields that
    /// disagree with its kind).
    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        let bad = || not_written(NotWrittenCause::InvalidOptions, ErrorContext::default());
        let rec = self.to_record().ok_or_else(bad)?;
        rec.check().map_err(|_| bad())?;
        Ok(rec.encode().to_vec())
    }

    /// A region from bytes [`Self::to_bytes`] wrote, in a stream of blocks
    /// of `block_size`, decoded and then [`Self::validate`]d (the bytes are
    /// untrusted).
    ///
    /// # Errors
    ///
    /// `NotWritten(InvalidOptions)` if the bytes are not a record or the
    /// region fails [`Self::validate`].
    pub fn from_bytes(bytes: &[u8], block_size: u64) -> Result<Self, Error> {
        let rec = RegionRecord::decode(bytes)
            .map_err(|_| not_written(NotWrittenCause::InvalidOptions, ErrorContext::default()))?;
        let info = Self::from_record(&rec, block_size);
        info.validate(block_size)?;
        Ok(info)
    }
}

impl ExportHeader {
    /// Its bytes: format `exportinfo`'s header and lists, sealed by a
    /// CRC-32C, for a caller's own framing (the regions follow as
    /// [`RegionInfo::to_bytes`] records).
    ///
    /// # Errors
    ///
    /// `NotWritten(InvalidOptions)` if it cannot be encoded: a block size
    /// out of range, a verified name not a region name, a list holding an
    /// item twice, or a count past `u32`.
    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        let bad = || not_written(NotWrittenCause::InvalidOptions, ErrorContext::default());
        // A power of two (its range the codec's to check).
        let block = self.block_size;
        if !block.is_power_of_two() {
            return Err(bad());
        }
        let mut omitted: Vec<u64> = self.facts.omitted.iter().map(|id| id.get()).collect();
        omitted.sort_unstable();
        let mut lost = self.facts.lost_pages.clone();
        lost.sort_unstable();
        let mut stale = self.facts.stale_pages.clone();
        stale.sort_unstable();
        let mut verified = Vec::with_capacity(self.facts.verified_up_to.len());
        for v in &self.facts.verified_up_to {
            verified.push((RegionName::new(&v.name).map_err(|_| bad())?, v.len));
        }
        verified.sort_by_key(|(n, _)| n.as_padded());
        let h = InfoHeader {
            writable: self.writable,
            block_log2: block.trailing_zeros() as u8,
            region_count: self.region_count,
            lend: u32::try_from(self.lend).unwrap_or(u32::MAX),
            total: self.total,
            omitted_count: 0,
            lost_count: 0,
            stale_count: 0,
            verified_count: 0,
        };
        let counted = InfoHeader {
            omitted_count: u32::try_from(omitted.len()).map_err(|_| bad())?,
            lost_count: u32::try_from(lost.len()).map_err(|_| bad())?,
            stale_count: u32::try_from(stale.len()).map_err(|_| bad())?,
            verified_count: u32::try_from(verified.len()).map_err(|_| bad())?,
            ..h
        };
        let len = exportinfo::head_len(&counted)
            .and_then(|n| n.checked_add(4))
            .ok_or_else(bad)?;
        let mut out = vec![0u8; len];
        let n = exportinfo::encode_head(&h, &omitted, &lost, &stale, &verified, &mut out)
            .map_err(|_| bad())?;
        out.truncate(n);
        Ok(out)
    }

    /// A header from bytes [`Self::to_bytes`] wrote (or a `regions.info`'s
    /// header and lists, sealed), decoded and checked: the CRC-32C, the
    /// block size in range, each list in its order. Its `superseded` facts
    /// are not carried (each region's record says it).
    ///
    /// # Errors
    ///
    /// `NotWritten(InvalidOptions)` if the bytes are not a sealed header.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let info = exportinfo::decode_head(bytes)
            .map_err(|_| not_written(NotWrittenCause::InvalidOptions, ErrorContext::default()))?;
        Ok(Self::from_view(&info))
    }

    /// The header a decoded view holds (its lists the volume's facts).
    pub(crate) fn from_view(info: &exportinfo::ExportInfo<'_>) -> Self {
        let h = info.header;
        Self {
            region_count: h.region_count,
            block_size: 1u64 << h.block_log2,
            facts: VolumeFacts {
                omitted: info.omitted().map(RegionId::from_raw).collect(),
                lost_pages: info.lost_pages().collect(),
                stale_pages: info.stale_pages().collect(),
                verified_up_to: info
                    .verified()
                    .map(|(n, len)| crate::report::VerifiedUpTo {
                        name: n.as_str().to_owned(),
                        len,
                    })
                    .collect(),
                superseded: Vec::new(),
            },
            writable: h.writable,
            lend: h.lend as usize,
            total: h.total,
        }
    }
}

/// Where an import pulls a store from: the header an export's sink was
/// given, then each region's info and its bytes, in order. A caller's own
/// source (its framing carried by [`ExportHeader::to_bytes`] and
/// [`RegionInfo::to_bytes`]) or a [`FileSource`](crate::FileSource).
/// Everything it yields is untrusted: the import checks it.
///
/// An import makes every call from the thread that called it, one at a
/// time, so a source need be neither `Send` nor `Sync`, and may borrow. A
/// method added later has a default.
pub trait ImportSource {
    /// The export's header (first, once).
    ///
    /// # Errors
    ///
    /// The source's: the import stops, nothing renamed.
    fn header(&mut self) -> Result<ExportHeader, SinkError>;

    /// The next region's info, or `None` after the last.
    ///
    /// # Errors
    ///
    /// The source's: the import stops, nothing renamed.
    fn next_region(&mut self) -> Result<Option<RegionInfo>, SinkError>;

    /// The current region's next bytes into `buf` (at most `buf.len()`):
    /// how many, 0 at the region's end.
    ///
    /// # Errors
    ///
    /// The source's: the import stops, nothing renamed.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, SinkError>;
}

/// How far an export got.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExportReport {
    /// Regions exported: each counted once its `end_region` returned `Ok`,
    /// and, through a reference sink, once the sink made it durable
    /// (`FileSink` syncs its region files in batches, D-190).
    pub regions: usize,
    /// Bytes the sink's `data` accepted.
    pub bytes: u64,
    /// The region being exported when the export stopped (`None` once
    /// every region ended, or before the first).
    pub region: Option<String>,
    /// The offset in that region's stream the sink accepted bytes up to.
    /// After a failure, through a reference sink, it can be the region's
    /// whole length while the region is not counted: its writes all done
    /// but its file not yet durable (`FileSink` syncs its region files in
    /// batches, D-190); `bytes` then counts it, `regions` does not.
    pub offset: u64,
    /// The regions exported, by name, that may be older than the last
    /// version of them: a slot's object
    /// ([`Slot::may_be_older`](crate::Slot::may_be_older)), a log's or a
    /// page region's generation
    /// ([`AppendRegion::may_be_older`](crate::AppendRegion::may_be_older)).
    /// An import's do not say so again.
    pub maybe_older: Vec<String>,
    /// Whether the store was open for writing.
    pub writable: bool,
    /// Every region ended and the sink's `finish` returned `Ok`.
    pub complete: bool,
    /// The volume's facts (empty if the plan refused).
    pub facts: VolumeFacts,
}

/// A sink's refusal, without payload: an I/O error, a refusal, or the
/// caller's own code.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SinkError {
    /// An I/O error, as the operating system reported it.
    Io(OsError),
    /// The sink refused the call (out of order, or past what it was told).
    Refused,
    /// The caller's own code.
    Other(u32),
}

impl core::fmt::Display for SinkError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Io(raw) => write!(f, "sink I/O error {}", raw.code),
            Self::Refused => f.write_str("sink refused the call"),
            Self::Other(code) => write!(f, "sink error {code}"),
        }
    }
}

impl std::error::Error for SinkError {}

/// An export that stopped: why, the sink's own error if it was the sink's
/// (`error` is then `Io` for [`SinkError::Io`], `NotWritten(Interrupted)`
/// otherwise), and how far it got (`complete` false).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExportError {
    /// Why it stopped (the region in its context when one was being
    /// exported).
    pub error: Error,
    /// The sink's error, if the sink stopped it.
    pub sink: Option<SinkError>,
    /// How far it got.
    pub report: ExportReport,
}

impl core::fmt::Display for ExportError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "export stopped: {}", self.error)
    }
}

impl std::error::Error for ExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Where an export pushes a store: its header, then each region's info,
/// its bytes in order and its end, then the finish. Pacing is invisible to
/// it: the export's reads are paced by its own call.
///
/// An export makes every call from the thread that called it, one at a
/// time, so a sink need be neither `Send` nor `Sync`, and may borrow. A
/// method added later has a default.
pub trait ExportSink {
    /// Before the first region.
    ///
    /// # Errors
    ///
    /// The sink's: the export stops.
    fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError>;

    /// Before a region's bytes.
    ///
    /// # Errors
    ///
    /// The sink's: the export stops.
    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError>;

    /// The region's next bytes, contiguous from offset 0 of its stream
    /// ([`Chunk::offset`]). The sink owns the chunk: it may keep up to the
    /// header's `lend - 1` and drop them later.
    ///
    /// # Errors
    ///
    /// The sink's: the export stops; the report's offset is where this
    /// chunk began.
    fn data(&mut self, chunk: Chunk) -> Result<(), SinkError>;

    /// Called when the export needs a buffer and the sink holds every one
    /// lent: drop the chunks no longer needed. If it still holds them all
    /// the export fails `TooManyInFlight`. By default, nothing.
    ///
    /// # Errors
    ///
    /// The sink's: the export stops.
    fn settle(&mut self) -> Result<(), SinkError> {
        Ok(())
    }

    /// After a region's last bytes: the region counts as exported once
    /// this returns `Ok` (a reference sink's, once it made the region
    /// durable: `FileSink` syncs its region files in batches, D-190).
    ///
    /// # Errors
    ///
    /// The sink's: the export stops.
    fn end_region(&mut self) -> Result<(), SinkError>;

    /// After the last region (right after `begin` with none): the export is
    /// complete once this returns `Ok`.
    ///
    /// # Errors
    ///
    /// The sink's: the export stops, incomplete.
    fn finish(&mut self) -> Result<(), SinkError>;
}

/// Why an export stopped, before the report is attached.
struct Stop {
    error: Error,
    sink: Option<SinkError>,
}

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Self { error, sink: None }
    }
}

/// A refusal naming `region`.
fn refused(cause: NotWrittenCause, region: Option<RegionId>) -> Error {
    Error::NotWritten {
        cause,
        ctx: ErrorContext::new(region, None),
    }
}

/// The sink's error as the export's, naming `region`.
fn sunk(region: Option<RegionId>) -> impl Fn(SinkError) -> Stop {
    move |e| {
        let ctx = ErrorContext::new(region, None);
        let error = match e {
            SinkError::Io(raw) => Error::Io {
                op: Op::Write,
                raw,
                ctx,
            },
            SinkError::Refused | SinkError::Other(_) => Error::NotWritten {
                cause: NotWrittenCause::Interrupted,
                ctx,
            },
        };
        Stop {
            error,
            sink: Some(e),
        }
    }
}

fn too_many(e: &Error) -> bool {
    matches!(
        e,
        Error::NotWritten {
            cause: NotWrittenCause::TooManyInFlight,
            ..
        }
    )
}

impl<P: Platform> Store<P>
where
    P::Queue: Send,
{
    /// Exports every region to `sink`, in the store's order: see the
    /// module docs and [`Self::export_with`].
    ///
    /// # Errors
    ///
    /// As [`Self::export_with`].
    pub fn export(&self, sink: &mut dyn ExportSink) -> Result<ExportReport, Box<ExportError>> {
        self.export_with(sink, ExportOptions::default())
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
    /// `NotWritten(MayBeOlder)` for a log or page region that may be an older
    /// generation, without [`ExportOptions::accept_older`],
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
        let mut report = ExportReport {
            writable: !self.inner.read_only,
            ..ExportReport::default()
        };
        match self.export_run(sink, &opts, &mut report) {
            Ok(()) => {
                report.region = None;
                report.offset = 0;
                report.complete = true;
                Ok(report)
            }
            Err(Stop { error, sink }) => Err(Box::new(ExportError {
                error,
                sink,
                report,
            })),
        }
    }

    /// The export's plan: the options checked, `copy_store`'s plan of the
    /// regions named, and on a writable open the regions only a read-only
    /// open exports refused.
    fn export_plan(&self, opts: &ExportOptions) -> Result<CopyPlan, Error> {
        // A name no region has is refused by the plan; the depth by the
        // stream, before the sink's `begin`.
        if let Some(names) = &opts.regions {
            if (1..names.len()).any(|i| names[..i].contains(&names[i])) {
                return Err(not_written(
                    NotWrittenCause::InvalidOptions,
                    ErrorContext::default(),
                ));
            }
        }
        let plan = self.plan_of(
            opts.accept_stale_pages,
            opts.accept_older,
            opts.regions.as_deref(),
            false,
        )?;
        // A region of a stale page is read by container offset: on a
        // writable open an accepted rollback may free its extra extent
        // under it. A superseded or at-risk region may be made writable
        // and stream newer bytes. Only a read-only open exports them.
        if !self.inner.read_only {
            if let Some(f) = plan.facts.iter().find(|f| f.full.is_some() || f.superseded) {
                return Err(refused(NotWrittenCause::InvalidOptions, Some(f.source.id)));
            }
        }
        Ok(plan)
    }

    /// An upper bound on what a restore of `facts` takes in a new store of
    /// the default geometry with blocks of `block` (saturating).
    fn export_total(facts: &[Facts], block: u64) -> u64 {
        let defaults = StoreOptions::default();
        let log2_block = block.trailing_zeros() as u8;
        let log2_table = defaults.log2_table_slot.clamp(log2_block, 16);
        let count = u32::try_from(facts.len()).unwrap_or(u32::MAX);
        let table =
            crate::v2::layout_for(log2_block, log2_table, defaults.region_capacity.max(count))
                .data_start();
        facts.iter().fold(table, |total, f| {
            let data = match f.kind {
                RegionKind::Slot => max_object(log2_block) as u64,
                _ => f.cap.unwrap_or(0).max(f.data_size),
            };
            total.saturating_add(2 * block).saturating_add(data)
        })
    }

    fn export_run(
        &self,
        sink: &mut dyn ExportSink,
        opts: &ExportOptions,
        report: &mut ExportReport,
    ) -> Result<(), Stop> {
        let plan = self.export_plan(opts)?;
        // The call's record on this store's device group: the stream's
        // reads are its pieces; a reference sink joins it at `begin`.
        let pace = self.inner.domain.new_pace();
        let call = CallState::new(Arc::clone(&self.inner.qos), pace.clone());
        let _bound = call::bind(&call);
        let ran = self.export_body(sink, opts, report, &plan, pace, &call);
        // A part's failure (a reference sink's write, even one a caller's
        // wrapper swallowed) is the export's: its error, and the report
        // clamped to where the failed write began.
        let failure = call.failure();
        // To where the failure was in the export's own order of regions:
        // the regions ended before it, the region and offset when inside
        // one, and the bytes up to there.
        let clamp = |report: &mut ExportReport| {
            if let Some(f) = &failure {
                // The regions ended before it (a backstop beside the count
                // of regions every bound sink ended, below: a part that
                // records a failure without binding as a sink).
                report.regions = report.regions.min(f.region as usize);
                let base = call.base(f.region);
                match plan.facts.get(f.region as usize).filter(|_| f.inside) {
                    Some(r) => {
                        // Never past the bytes `data` accepted when the
                        // export stopped in the failure's region (a write
                        // that failed inside a later chunk's call began
                        // past that chunk's start); a region the export
                        // went past was accepted whole.
                        let same = report.region.as_deref() == Some(r.name.as_str());
                        report.region = Some(r.name.clone());
                        report.offset = if same {
                            report.offset.min(f.offset)
                        } else {
                            f.offset
                        };
                    }
                    None => {
                        report.region = None;
                        report.offset = 0;
                        if let Some(b) = base {
                            report.bytes = report.bytes.min(b);
                        }
                    }
                }
            }
            // Stopped inside a region, whatever stopped it: no further than
            // every bound reference sink's writes done (a sink holding
            // accepted bytes not yet written counts none of them), and the
            // bytes no further than that offset.
            let inside = match &failure {
                Some(f) => f.inside.then_some(f.region),
                None => call.inside_region(),
            };
            if let (Some(i), Some(_)) = (inside, report.region.as_ref()) {
                if let Some(w) = call.written_up_to(i, Some(report.offset)) {
                    report.offset = report.offset.min(w);
                }
                if let Some(b) = call.base(i) {
                    report.bytes = report.bytes.min(b.saturating_add(report.offset));
                }
            }
            // A region counts only once every bound reference sink ended
            // it (a wrapper may have swallowed a sink's failure no part
            // recorded).
            if let Some(n) = call.regions_ended() {
                // Short of where the report stands (the region it names,
                // else past the regions it counts): it stands at region
                // `n` instead, the first a sink never ended, with that
                // region's writes done, and nothing past it.
                let i = n as usize;
                let named = report
                    .region
                    .as_ref()
                    .and_then(|name| plan.facts.iter().position(|f| &f.name == name));
                if i < named.unwrap_or(report.regions) {
                    report.regions = i;
                    report.region = plan.facts.get(i).map(|f| f.name.clone());
                    // Its length, if a sink went past it: the bytes the
                    // export accepted from its start to the next region's
                    // (or to where the export stands).
                    let whole = call
                        .base(n)
                        .map(|a| call.base(n + 1).unwrap_or(report.bytes).saturating_sub(a));
                    report.offset = call.written_up_to(n, whole).unwrap_or(0);
                    if let Some(b) = call.base(n) {
                        report.bytes = report.bytes.min(b.saturating_add(report.offset));
                    }
                }
            }
            // Only slots of the regions counted.
            let ended = plan.facts.get(..report.regions).unwrap_or(&plan.facts);
            report
                .maybe_older
                .retain(|n| ended.iter().any(|f| f.name == *n));
        };
        match ran {
            Err(mut stop) => {
                if let Some(f) = &failure {
                    stop.error = f.error.clone();
                }
                clamp(report);
                Err(stop)
            }
            Ok(()) => {
                if let Some(f) = &failure {
                    clamp(report);
                    return Err(Stop {
                        error: f.error.clone(),
                        sink: None,
                    });
                }
                // A bound reference sink that never finished (a wrapper
                // that dropped it, or fell back to another).
                if !call.all_finished() {
                    clamp(report);
                    return Err(Stop::from(not_written(
                        NotWrittenCause::Interrupted,
                        ErrorContext::default(),
                    )));
                }
                Ok(())
            }
        }
    }

    /// The export's sink calls, bound to its call.
    fn export_body(
        &self,
        sink: &mut dyn ExportSink,
        opts: &ExportOptions,
        report: &mut ExportReport,
        plan: &CopyPlan,
        pace: Option<crate::pace::Pace>,
        call: &CallState,
    ) -> Result<(), Stop> {
        report.facts = VolumeFacts {
            omitted: plan.omitted.clone(),
            lost_pages: plan.lost_pages.clone(),
            stale_pages: plan.stale_pages.clone(),
            verified_up_to: plan.verified_up_to.clone(),
            superseded: plan.superseded.clone(),
        };
        let stream = self.export_stream(opts.depth, pace)?;
        let header = ExportHeader {
            region_count: u32::try_from(plan.facts.len()).unwrap_or(u32::MAX),
            block_size: plan.block,
            facts: report.facts.clone(),
            writable: report.writable,
            lend: stream.lend(),
            total: Self::export_total(&plan.facts, plan.block),
        };
        sink.begin(&header).map_err(sunk(None))?;
        // A sink that joined the source's record shares its pieces.
        if call.shares_source() {
            stream.make_second();
        }
        for (i, f) in plan.facts.iter().enumerate() {
            report.region = Some(f.name.clone());
            report.offset = 0;
            let index = u32::try_from(i).unwrap_or(u32::MAX);
            call.enter(index, report.bytes);
            self.export_region(f, plan.block, &stream, sink, report)
                .map_err(|stop| Self::part_error(&stream, stop))?;
            report.regions += 1;
            call.leave(index.saturating_add(1));
        }
        report.region = None;
        report.offset = 0;
        // Every part asked before the export reports anything: a read the
        // stream lost while a sink's wait collected it is its failure.
        if let Some(e) = stream.failure() {
            return Err(Stop::from(e));
        }
        // Nothing is in flight: every part was read to its end.
        stream.cancel()?;
        sink.finish().map_err(sunk(None))
    }

    /// The stream's own failure, if a collection for another part of the
    /// call lost its reads (the sink then only saw its wait end), else
    /// `stop` as it was.
    fn part_error(stream: &ReadStream<P>, stop: Stop) -> Stop {
        match stream.failure() {
            Some(error) => Stop {
                error,
                sink: stop.sink,
            },
            None => stop,
        }
    }

    /// Slot `r`'s committed object at its turn, read under its header lock
    /// (a slot is never recycled or released: its gate stays live), refused
    /// as the plan refuses one a format-2 slot cannot hold.
    /// With it, whether it may be older than the last one committed.
    fn object_at_turn(&self, r: &LiveRegion, block: u64) -> Result<(Option<Vec<u8>>, bool), Error> {
        let header = r
            .header
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let maybe_older = r.maybe_older.load(Ordering::Acquire);
        let header = header.clone();
        let object = committed_object(&header, &self.inner.layout, crate::io::ctx(r))?;
        if object
            .as_ref()
            .is_some_and(|o| o.len() > max_object(block.trailing_zeros() as u8))
        {
            return Err(refused(NotWrittenCause::TooLarge, Some(r.id)));
        }
        Ok((object, maybe_older))
    }

    /// Exports region `f` (of the plan) at its turn.
    fn export_region(
        &self,
        f: &Facts,
        block: u64,
        stream: &ReadStream<P>,
        sink: &mut dyn ExportSink,
        report: &mut ExportReport,
    ) -> Result<(), Stop> {
        // Still the planned (id, generation): a recycle or release closes
        // the planned region's gate for good (a recycle's new generation is
        // a region of its own), so a gate still live is the plan's region.
        let r = &f.source;
        r.gate.live().map_err(|why| retired_error(why, r))?;
        let id = Some(r.id);
        let mut maybe_older = r.maybe_older.load(Ordering::Acquire);
        let (durable_len, object, part) = match (f.kind, &f.full) {
            (RegionKind::Slot, _) => {
                let object;
                (object, maybe_older) = self.object_at_turn(r, block)?;
                (None, object, None)
            }
            // By container offset: its capacity's runs, then its extra
            // extent.
            (_, Some((ranges, _))) => (
                None,
                None,
                Some((f.data_size, Locator::Ranges(ranges.clone()))),
            ),
            (kind, None) => {
                // A positioned append region's durable prefix, clamped to
                // its planned data size (still a valid prefix).
                let durable = (kind == RegionKind::Append && r.positioned.load(Ordering::Acquire))
                    .then(|| {
                        r.frontier
                            .as_ref()
                            .map_or(0, crate::frontier::AppendFrontier::durable)
                            .min(f.data_size)
                    });
                (
                    durable,
                    None,
                    Some((durable.unwrap_or(f.data_size), Locator::Map)),
                )
            }
        };
        let info = RegionInfo {
            name: f.name.clone(),
            kind: f.kind,
            generation: f.attrs.generation,
            tag: f.attrs.tag,
            cap: f.cap,
            fill: f.attrs.fill,
            fill_key: f.attrs.fill_key,
            block_size: block,
            data_size: f.data_size,
            durable_len,
            object_len: object.as_ref().map(|o| o.len() as u64),
            full_copy: f.full.is_some(),
            superseded: f.superseded,
            maybe_older: f.attrs.compat & COMPAT_OLDER != 0,
            next_used: f.attrs.compat & COMPAT_NEXT_USED != 0,
        };
        sink.region(&info).map_err(sunk(id))?;
        if let Some(o) = object.filter(|o| !o.is_empty()) {
            let mut settled = false;
            let chunk = loop {
                match stream.lend_bytes(r, 0, &o) {
                    Ok(c) => break c,
                    Err(e) if too_many(&e) && !settled => {
                        sink.settle().map_err(sunk(id))?;
                        settled = true;
                    }
                    Err(e) => return Err(e.into()),
                }
            };
            sink.data(chunk).map_err(sunk(id))?;
            report.offset = o.len() as u64;
            report.bytes += o.len() as u64;
        }
        if let Some((len, loc)) = part {
            self.export_bytes(r, len, loc, stream, sink, report)?;
        }
        sink.end_region().map_err(sunk(id))?;
        if maybe_older {
            report.maybe_older.push(f.name.clone());
        }
        Ok(())
    }

    /// Streams `[0, len)` of `r` (read as `loc` places it) to the sink.
    fn export_bytes(
        &self,
        r: &Arc<LiveRegion>,
        len: u64,
        loc: Locator,
        stream: &ReadStream<P>,
        sink: &mut dyn ExportSink,
        report: &mut ExportReport,
    ) -> Result<(), Stop> {
        let id = Some(r.id);
        stream.add_part(r, 0..len, loc)?;
        let mut got = 0u64;
        let mut settled = false;
        while got < len {
            match stream.pull() {
                Some(Ok(c)) => {
                    let n = c.bytes().len() as u64;
                    // In order from the region's start, with no gap and
                    // nothing past its end.
                    if n == 0 || c.offset() != got || n > len - got {
                        let mut e = crate::store::corrupt();
                        if let Error::Corruption { ctx, .. } = &mut e {
                            *ctx = ctx_range(r, got, len);
                        }
                        return Err(e.into());
                    }
                    settled = false;
                    sink.data(c).map_err(sunk(id))?;
                    got += n;
                    report.offset = got;
                    report.bytes += n;
                }
                Some(Err(e)) if too_many(&e) && !settled => {
                    sink.settle().map_err(sunk(id))?;
                    settled = true;
                }
                Some(Err(e)) => return Err(e.into()),
                // Ended before the region's bytes did.
                None => {
                    return Err(
                        not_written(NotWrittenCause::Interrupted, ctx_range(r, got, len)).into(),
                    );
                }
            }
        }
        Ok(())
    }
}
