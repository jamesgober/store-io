//! "Is this a complete copy of that?" ([`verify_copy`]): two stores opened
//! read-only and compared, region by region and byte for byte, without
//! changing a byte of either, so that the copy checked can still be swapped
//! into its source's place ([`swap_into`](crate::swap_into)).
//!
//! What each store reports of itself comes first (closed cleanly, nothing
//! lost, stale or given up), then the region lists, then the bytes: one
//! read stream over each store, both over the same regions in the same
//! order, compared as they arrive. A shadow region is copied byte for byte,
//! so its data area is compared raw as well, and every page its root reaches
//! is held to its checksum on the way ([`PageSums`]: the same damaged page
//! in both stores is no complete copy). Only where its root or a raw byte
//! differs, or a checksum does, are its pages walked through a snapshot (a
//! free page may hold anything).
//!
//! The copy's name is made durable last, by a sync of its directory. A
//! failed sync may be followed by one that succeeds with nothing left to
//! write, so a name whose sync failed is never proved by a later one: a
//! mark ([`COPY_UNPROVED`], `target.rs`) lies there from before the copy's
//! rename until the sync after it has succeeded, and from before the check's
//! own sync until that has.

use std::path::Path;
use std::sync::Arc;

use store_io_core::error::{Capability, CorruptionKind, Error, ErrorContext, NotWrittenCause, Op};
use store_io_core::evidence::Tri;
use store_io_format::crc32c::crc32c_append;
use store_io_format::meta::RegionKind;
use store_io_format::shadow::{Entry, Geometry};
use store_io_format::slot::FORMAT_1;
use store_io_format::stamp::{self, Losses};
use store_io_platform::{FileName, Platform};

use crate::copy::{COPY_LOCK, COPY_UNPROVED, HeaderFacts};
use crate::open::may_share_blocks;
use crate::qos::Qos;
use crate::shadow_region::{ShadowRegion, ShadowSnapshot};
use crate::store::{CONTAINER, LiveRegion, Store, StoreOptions, corrupt, io, lock_meta};
use crate::stream::{Chunk, ReadStream, StreamOptions};
use crate::swap::{closed_view, identity_at, read_stamp, read_volume};
use crate::target::{lock_file, mark_unproved, unmark_proved};

/// The problems a [`CopyCheck`] lists; the rest are counted.
const MAX_PROBLEMS: usize = 256;

/// How [`verify_copy`] opens the two stores.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct VerifyOptions {
    /// The options of the two read-only opens (buffers, queues, pacing;
    /// memory is never placed or told to a registrar). Their `trust` counts
    /// only where the power-loss backup of the copy's drive has failed.
    pub store: StoreOptions,
}

impl VerifyOptions {
    /// Sets [`Self::store`].
    #[must_use]
    pub fn with_store(mut self, store: StoreOptions) -> Self {
        self.store = store;
        self
    }
}

/// One of the two stores a check compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CopySide {
    /// The copy.
    Copy,
    /// The store it was made from.
    Source,
}

impl core::fmt::Display for CopySide {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Copy => "copy",
            Self::Source => "source",
        })
    }
}

/// Why a store cannot be taken as whole, from what its open found
/// ([`MetadataReport`](crate::MetadataReport) has the detail).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CopyDoubt {
    /// Its last writer did not close it (killed, or the power cut): a lost
    /// write then looks like one the crash cut short. Open it for writing,
    /// close it, and check again (a copy opened for writing can no longer
    /// be swapped in). Never reported for format 1, which does not record
    /// it.
    NotClosed,
    /// A table page is stale or lost.
    Frozen,
    /// It has regions that cannot be used.
    UnavailableRegions,
    /// It has table entries of a kind or name this version cannot read.
    UnreadableEntries,
    /// A header may have held a newer version, now unreadable.
    LostHeaderWrites,
    /// A region may hold another region's bytes.
    Superseded,
    /// A shadow region serves an older root than its newest.
    ShadowRollbacks,
}

impl core::fmt::Display for CopyDoubt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::NotClosed => "it was not closed cleanly",
            Self::Frozen => "a page of its region table is stale or lost",
            Self::UnavailableRegions => "it has regions that cannot be used",
            Self::UnreadableEntries => "it has table entries this version cannot read",
            Self::LostHeaderWrites => "a header's newer version may be lost",
            Self::Superseded => "a region may hold another region's bytes",
            Self::ShadowRollbacks => "a shadow region serves an older root than its newest",
        })
    }
}

/// What a region of the copy has otherwise than the source's.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CopyAttribute {
    /// Its kind.
    Kind,
    /// Its generation.
    Generation,
    /// Its data size, or a shadow region's pages.
    Size,
    /// Its tag.
    Tag,
    /// The size it is capped at.
    Cap,
    /// Its fill pattern or key.
    Fill,
}

impl core::fmt::Display for CopyAttribute {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Kind => "kind",
            Self::Generation => "generation",
            Self::Size => "size",
            Self::Tag => "tag",
            Self::Cap => "cap",
            Self::Fill => "fill pattern or key",
        })
    }
}

/// A reason the copy is not complete ([`CopyCheck::problems`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CopyProblem {
    /// The call that made the copy (or an earlier check) never saw its name
    /// made durable: it failed there, or was stopped before the end. Copy
    /// again into another, empty directory: after a failed sync a later one
    /// can succeed with nothing left to write, so nothing proves this one.
    /// Told by a mark only 0.8 and later leave: a copy made by an older
    /// release whose call returned `DurabilityUnknown` has none, and is to
    /// be made again whatever the check says.
    Unproved,
    /// Both stores have the same volume id, which a copy made by
    /// [`copy_store`](crate::copy_store) or an import never has: one store
    /// reached by two paths (two mounts of one file system), which is no
    /// copy at all, or a plain copy of its file, which this check cannot
    /// tell from it.
    SameVolume,
    /// The copy left something out when it was made, by its stamp.
    #[non_exhaustive]
    Lossy {
        /// What it left out.
        losses: Losses,
    },
    /// A store that is not whole by its own report.
    #[non_exhaustive]
    NotWhole {
        /// Which store.
        side: CopySide,
        /// Why.
        why: CopyDoubt,
    },
    /// A region one store has and the other has not.
    #[non_exhaustive]
    Missing {
        /// The store without it.
        side: CopySide,
        /// The region's name.
        name: String,
    },
    /// The same region with another attribute. One of another kind or size
    /// has its bytes not compared.
    #[non_exhaustive]
    Attributes {
        /// The region's name.
        name: String,
        /// What differs.
        what: CopyAttribute,
    },
    /// An append or page region's bytes differ.
    #[non_exhaustive]
    Bytes {
        /// The region's name.
        name: String,
        /// The region offset of the first byte that differs.
        at: u64,
    },
    /// A slot's object differs.
    #[non_exhaustive]
    Object {
        /// The slot's name.
        name: String,
    },
    /// A shadow region differs, or a page of it fails its checksum (in
    /// either store: the source's own damage, copied, is told too).
    #[non_exhaustive]
    Shadow {
        /// The region's name.
        name: String,
        /// The first logical page that does, `None` for the root's bytes or
        /// log position.
        page: Option<u32>,
    },
    /// A region of a kind this version cannot compare.
    #[non_exhaustive]
    NotCompared {
        /// The region's name.
        name: String,
    },
}

impl core::fmt::Display for CopyProblem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Unproved => write!(
                f,
                "the copy's name was never proved durable: copy again into another, empty directory"
            ),
            Self::SameVolume => write!(
                f,
                "both stores have one volume id: one store reached by two paths, or a plain copy of its file"
            ),
            Self::Lossy { losses: l } => write!(
                f,
                "the copy left something out when it was made: {} table entries, {} lost and {} stale table pages, {} regions copied in full, {} possibly superseded, {} shadow rollbacks",
                l.omitted,
                l.lost_pages,
                l.stale_pages,
                l.full_copies,
                l.superseded,
                l.shadow_rollbacks
            ),
            Self::NotWhole { side, why } => write!(f, "the {side} is not whole: {why}"),
            Self::Missing { side, name } => write!(f, "{name}: missing in the {side}"),
            Self::Attributes { name, what } => write!(f, "{name}: another {what}"),
            Self::Bytes { name, at } => write!(f, "{name}: differs from byte {at}"),
            Self::Object { name } => write!(f, "{name}: another object"),
            Self::Shadow {
                name,
                page: Some(p),
            } => write!(f, "{name}: page {p} differs, or fails its checksum"),
            Self::Shadow { name, page: None } => {
                write!(f, "{name}: another root or log position")
            }
            Self::NotCompared { name } => {
                write!(f, "{name}: of a kind this version cannot compare")
            }
        }
    }
}

/// Something the check could not show ([`CopyCheck::limits`]), whatever its
/// answer: no difference found, but nothing proved either.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CheckLimit {
    /// The store is of format 1, which records no clean close, and whose
    /// report does not name an older version of its table or of a region's
    /// header served for a damaged newer one (a slot's handle does:
    /// [`Slot::may_be_older`](crate::Slot::may_be_older)): check what
    /// matters in it against your own records.
    #[non_exhaustive]
    Format1 {
        /// Which store.
        side: CopySide,
    },
    /// The copy shares blocks with another file, its source or a third:
    /// bytes compared may have been read from one place twice, and a device
    /// that loses them loses them for both.
    SharedBlocks,
    /// Whether the copy shares blocks could not be read here.
    SharingUnknown,
    /// No source stamp of this store lies beside it: an import, a copy made
    /// before 0.6.3, or not a copy. What a copy left out is then not known,
    /// and it cannot be swapped in.
    NoStamp,
    /// The source stamp beside the copy does not decode (as
    /// [`Self::NoStamp`] otherwise).
    StampDamaged,
    /// The copy was opened for writing since it was made: somebody used it.
    /// It cannot be swapped in. Without a stamp, also a plain file copy of a
    /// store that was itself opened again after it was created.
    OpenedSince,
    /// The source carries the mark of a store whose name was never proved
    /// durable ([`COPY_UNPROVED`]): it is itself such a copy, or the two
    /// were given the wrong way round.
    SourceUnproved,
}

impl core::fmt::Display for CheckLimit {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Format1 { side } => write!(
                f,
                "the {side} is of format 1, whose report does not say when it serves an older version for a damaged newer one"
            ),
            Self::SharedBlocks => write!(
                f,
                "the copy shares blocks with another file: a device that loses them loses them for both"
            ),
            Self::SharingUnknown => {
                write!(f, "whether the copy shares blocks could not be read")
            }
            Self::NoStamp => write!(
                f,
                "no source stamp beside the copy (an import, or an older copy): what it left out is not known, and it cannot be swapped in"
            ),
            Self::StampDamaged => write!(
                f,
                "the copy's source stamp does not read: what it left out is not known, and it cannot be swapped in"
            ),
            Self::OpenedSince => write!(
                f,
                "the copy was opened for writing since it was made: it cannot be swapped in"
            ),
            Self::SourceUnproved => write!(
                f,
                "the source's own name was never proved durable: are the two given the wrong way round?"
            ),
        }
    }
}

/// What [`verify_copy`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "only `is_complete()` says that the copy is one"]
#[non_exhaustive]
pub struct CopyCheck {
    /// Why the copy is not complete, the first 256; empty for a complete
    /// one.
    pub problems: Vec<CopyProblem>,
    /// Problems found past those listed.
    pub more_problems: u64,
    /// What the check could not show, whatever its answer.
    pub limits: Vec<CheckLimit>,
    /// Regions both stores have (slots included).
    pub regions: usize,
    /// Data bytes compared, each read from both stores. (Of a shadow region
    /// compared by its pages alone, the pages'.)
    pub bytes: u64,
}

impl CopyCheck {
    /// Whether the copy holds everything its source holds, both whole by
    /// their own reports, and its name is durable. [`Self::limits`] says
    /// what that does not cover.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.problems.is_empty() && self.more_problems == 0
    }

    /// Lists `p`, or counts it once the list is full.
    fn found(&mut self, p: CopyProblem) {
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(p);
        } else {
            self.more_problems += 1;
        }
    }
}

/// Says whether the store in `to` is a complete copy of the store in
/// `from`, and if not, why: the two paths as [`copy_store`](crate::copy_store)
/// took them. Both are opened read-only and compared, every
/// region's attributes and every byte. No byte of either store is changed,
/// so a copy with its stamp can still be swapped in afterwards
/// ([`swap_into`](crate::swap_into)). If nothing differs, the copy's
/// directory is synced last, so that a power cut cannot take its name back.
///
/// Holds both stores against writers while it runs, and the copy's
/// directory against another copy, import or swap (its lock file,
/// `store.sio.copy-lock`, is created there if missing), which must be
/// writable. Every data byte is read once from each store, in the background
/// class: commits on the same devices go first. Beside that a shadow
/// region's tree pages are read once more, and one whose bytes or checksums
/// differ is read again page by page, neither of them paced.
///
/// # What a yes means
///
/// Both stores read the same, both are whole by their own reports, every
/// shadow page in use passes its checksum, and the copy's name is durable
/// in its directory. It does not say that the source is right (append and
/// page regions carry no checksum of store-io's: check your own), that the
/// copy lies outside the source's directory, that a directory moved by hand
/// since the copy has a durable name itself, nor anything about what happens
/// after the call: its locks end with it, so keep every writer of the source
/// stopped until the source is gone. [`CopyCheck::limits`] lists what could
/// not be shown for these two: read it before acting on a yes.
///
/// # Errors
///
/// An error is never "not a copy": the check did not finish. Keep the
/// source.
///
/// `NotFound` if either directory holds no store; `Locked` while a writer
/// holds either, or another copy, import, swap or check runs in the copy's
/// directory; `NotWritten(InvalidOptions)` if the two are one container;
/// `NotWritten(WrongWayRound)` if the stamp in `from` says that it is the
/// copy, made from the store in `to`; `NotWritten(PoolExhausted)` without
/// memory for a shadow region's page map;
/// `Corruption` for a store that does not open, or bytes its device cannot
/// read (`MediaError`); `NotWritten(SourceChanged)` if either container was
/// renamed away meanwhile; `NoSpace` without room for the copy's lock file;
/// `UnsafeDevice` or `Unverified`, with the reason `BackupFailed`, where
/// nothing differs but the copy's drive reports that its power-loss backup
/// has failed and its flushes may do nothing (the options' `trust` allows
/// it, as an open's does); `Io`, also where the copy's directory cannot be
/// written (a read-only mount); `Unsupported { what: DirectoryFlush }` where
/// a directory cannot be synced; `DurabilityUnknown` if the copy's directory
/// could not be: that copy is never proved after it (the next check says
/// [`CopyProblem::Unproved`]), so copy again into another directory. A check
/// whose process is killed during that last sync leaves the copy `Unproved`
/// too, and so may a power cut there.
pub fn verify_copy<P: Platform + Clone>(
    platform: P,
    from: &Path,
    to: &Path,
    opts: VerifyOptions,
) -> Result<CopyCheck, Error>
where
    P::Queue: Send,
{
    let trust = opts.store.trust.clone();
    let src = Store::open_readonly(platform.clone(), from, opts.store.unplaced())?;
    let dst = Store::open_readonly(platform.clone(), to, opts.store.unplaced())?;
    let p = &platform;
    let file_id = |s: &Store<P>| {
        p.file_identity(&s.inner.file)
            .map_err(|raw| io(Op::Open, raw))
    };
    let (src_id, dst_id) = (file_id(&src)?, file_id(&dst)?);
    if src_id == dst_id {
        return Err(refused(NotWrittenCause::InvalidOptions));
    }
    // The wrong way round: the copy's own trouble would be looked for beside
    // its source.
    if read_stamp(p, &src.inner.dir, &name(stamp::FILE_NAME)?).is_ok_and(|s| {
        s.copy_volume == *src.volume().as_bytes() && s.source_volume == *dst.volume().as_bytes()
    }) {
        return Err(refused(NotWrittenCause::WrongWayRound));
    }
    // After the container's own lock: a copy that renamed it into place
    // holds this one until its name is proved, so it is `Locked`, never
    // taken for one that failed there.
    let dir = &dst.inner.dir;
    let _copy_lock = lock_file(p, dir, &name(COPY_LOCK)?)?;

    let mut check = CopyCheck {
        problems: Vec::new(),
        more_problems: 0,
        limits: Vec::new(),
        regions: 0,
        bytes: 0,
    };
    if identity_at(p, dir, &name(COPY_UNPROVED)?)?.is_some() {
        check.found(CopyProblem::Unproved);
    }
    if src.volume() == dst.volume() {
        check.found(CopyProblem::SameVolume);
    }
    if identity_at(p, &src.inner.dir, &name(COPY_UNPROVED)?)?.is_some() {
        check.limits.push(CheckLimit::SourceUnproved);
    }
    check.stamp(p, &dst)?;
    check.whole(CopySide::Copy, &dst);
    check.whole(CopySide::Source, &src);
    check.sharing(p, &dst);
    check.contents(&dst, &src)?;

    // Neither name moved to another file meanwhile (a swap into the source
    // leaves its readers alone).
    let container = name(CONTAINER)?;
    for (s, id) in [(&src, src_id), (&dst, dst_id)] {
        if identity_at(p, &s.inner.dir, &container)? != Some(id) {
            return Err(refused(NotWrittenCause::SourceChanged));
        }
    }
    if check.is_complete() {
        // The mark before the sync, not after it failed: a check killed in
        // between, or one that could not make it then, would leave a name
        // the next check's sync seems to prove. And the sync has something
        // to write, so it is one the device sees.
        // Before both, the drive: the yes is of a name made durable here.
        let ev = p
            .probe(dir, &dst.inner.file)
            .map_err(|raw| io(Op::Probe, raw))?;
        crate::store::refuse_failed_backup(&ev, &trust)?;
        mark_unproved(p, dir)?;
        if let Err(raw) = p.sync_dir(dir) {
            if store_io_core::errno::is_unsupported(raw) {
                unmark_proved(p, dir)?;
                return Err(Error::unsupported(Capability::DirectoryFlush));
            }
            return Err(Error::DurabilityUnknown {
                op: Op::SyncDir,
                raw: Some(raw),
                ctx: ErrorContext::default(),
            });
        }
        unmark_proved(p, dir)?;
    }
    Ok(check)
}

/// One store's region as the check compares it.
struct Seen {
    r: Arc<LiveRegion>,
    generation: u64,
    tag: u32,
    /// `None`: a shadow region with a rollback reported (its store is then
    /// not whole), compared through its snapshot alone.
    header: Option<HeaderFacts>,
}

/// A region both stores have, `[copy, source]`.
type Pair = [Seen; 2];

impl CopyCheck {
    /// What the copy's stamp says, and whether the copy was opened for
    /// writing since it was made: by its stamp, or without one by its owner
    /// generation (1 in a new store, one more at each such open).
    fn stamp<P: Platform>(&mut self, p: &P, copy: &Store<P>) -> Result<(), Error> {
        let inner = &copy.inner;
        let now = read_volume(p, &inner.dir, &inner.file)?;
        let opened = match read_stamp(p, &inner.dir, &name(stamp::FILE_NAME)?) {
            Ok(s) if s.copy_volume == now.volume => {
                if !s.losses.is_empty() {
                    self.found(CopyProblem::Lossy {
                        losses: s.losses.clone(),
                    });
                }
                now != closed_view(&s, &now)
            }
            // None, or another store's, or one that does not decode.
            Ok(_)
            | Err(Error::NotWritten {
                cause: NotWrittenCause::NoStamp,
                ..
            }) => {
                self.limits.push(CheckLimit::NoStamp);
                now.owner_generation > 1
            }
            Err(Error::Corruption { .. }) => {
                self.limits.push(CheckLimit::StampDamaged);
                now.owner_generation > 1
            }
            Err(e) => return Err(e),
        };
        if opened {
            self.limits.push(CheckLimit::OpenedSince);
        }
        Ok(())
    }

    /// What `s` reports of itself.
    fn whole<P: Platform>(&mut self, side: CopySide, s: &Store<P>)
    where
        P::Queue: Send,
    {
        let report = s.report();
        let m = &report.metadata;
        let format_1 = report.format == FORMAT_1;
        if format_1 {
            self.limits.push(CheckLimit::Format1 { side });
        }
        let regions = s.regions_snapshot();
        let superseded = !m.superseded.is_empty() || {
            let meta = lock_meta(&s.inner.meta);
            regions
                .iter()
                .any(|r| r.superseded || Store::<P>::at_risk(&meta, r))
        };
        for (why, so) in [
            (CopyDoubt::NotClosed, !m.clean_close && !format_1),
            (CopyDoubt::Frozen, s.frozen()),
            (
                CopyDoubt::UnavailableRegions,
                !s.unavailable_regions().is_empty(),
            ),
            (CopyDoubt::UnreadableEntries, !m.invalid_entries.is_empty()),
            (
                CopyDoubt::LostHeaderWrites,
                !m.lost_header_writes.is_empty(),
            ),
            (CopyDoubt::Superseded, superseded),
            (CopyDoubt::ShadowRollbacks, !m.shadow_rollbacks.is_empty()),
        ] {
            if so {
                self.found(CopyProblem::NotWhole { side, why });
            }
        }
    }

    /// Whether the copy's container shares blocks with another file, asked
    /// of its extent map wherever the file system can share them (a store's
    /// own open asks only for writing, and never one that copies on write).
    fn sharing<P: Platform>(&mut self, p: &P, copy: &Store<P>) {
        let inner = &copy.inner;
        if !may_share_blocks(inner.report.evidence.fs.kind) {
            return;
        }
        let len = lock_meta(&inner.meta).container_len;
        match p.range_state(&inner.file, 0, len).map(|s| s.shared) {
            Ok(Tri::No) => {}
            Ok(Tri::Yes) => self.limits.push(CheckLimit::SharedBlocks),
            Ok(Tri::Unknown) | Err(_) => self.limits.push(CheckLimit::SharingUnknown),
        }
    }

    /// The regions of both stores, by name, and the bytes of those both
    /// have in the same kind and size.
    fn contents<P: Platform>(&mut self, copy: &Store<P>, source: &Store<P>) -> Result<(), Error>
    where
        P::Queue: Send,
    {
        let mut a = seen(copy)?.into_iter().peekable();
        let mut b = seen(source)?.into_iter().peekable();
        // To be streamed, and shadow regions to be walked at once.
        let (mut stream, mut walk): (Vec<Pair>, Vec<Pair>) = (Vec::new(), Vec::new());
        loop {
            let order = match (a.peek(), b.peek()) {
                (Some(x), Some(y)) => x.name().cmp(y.name()),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => break,
            };
            let (x, y) = match order {
                std::cmp::Ordering::Less => (a.next(), None),
                std::cmp::Ordering::Greater => (None, b.next()),
                std::cmp::Ordering::Equal => (a.next(), b.next()),
            };
            match (x, y) {
                (Some(x), Some(y)) => {
                    self.regions += 1;
                    match self.attributes(&x, &y) {
                        Then::Stream => stream.push([x, y]),
                        Then::Walk => walk.push([x, y]),
                        Then::Nothing => {}
                    }
                }
                (Some(x), None) => self.missing(CopySide::Source, &x),
                (None, Some(y)) => self.missing(CopySide::Copy, &y),
                (None, None) => {}
            }
        }
        for pair in &walk {
            self.bytes += self.shadow(copy, source, pair)?;
        }
        self.streams(copy, source, &stream)
    }

    fn missing(&mut self, side: CopySide, s: &Seen) {
        self.found(CopyProblem::Missing {
            side,
            name: s.name().to_owned(),
        });
    }

    /// Compares what the two regions' records say, a slot's object
    /// included, and says how their bytes are to be compared.
    fn attributes(&mut self, x: &Seen, y: &Seen) -> Then {
        let name = || x.name().to_owned();
        if x.r.kind != y.r.kind {
            self.found(CopyProblem::Attributes {
                name: name(),
                what: CopyAttribute::Kind,
            });
            return Then::Nothing;
        }
        let (h, k) = (x.header.as_ref(), y.header.as_ref());
        let differ = |of: fn(&HeaderFacts) -> (u8, [u8; 16])| match (h, k) {
            (Some(h), Some(k)) => of(h) != of(k),
            _ => false,
        };
        let cap = |s: &Seen| {
            s.header
                .as_ref()
                .filter(|h| h.capped)
                .map(|_| s.r.map.capacity())
        };
        let geometry = |s: &Seen| crate::shadow_state::of(&s.r).map(|st| st.geometry);
        let same_size = x.r.map.len() == y.r.map.len() && geometry(x) == geometry(y);
        for (what, so) in [
            (CopyAttribute::Generation, x.generation != y.generation),
            (CopyAttribute::Size, !same_size),
            (CopyAttribute::Tag, x.tag != y.tag),
            (CopyAttribute::Cap, cap(x) != cap(y)),
            (CopyAttribute::Fill, differ(|h| (h.fill as u8, h.fill_key))),
        ] {
            if so {
                self.found(CopyProblem::Attributes { name: name(), what });
            }
        }
        let root = |h: Option<&HeaderFacts>| h.and_then(|h| Some(h.shadow.as_ref()?.root.clone()));
        match x.r.kind {
            _ if !same_size => Then::Nothing,
            RegionKind::Append | RegionKind::Page => Then::Stream,
            RegionKind::Slot => {
                if h.map(|h| &h.object) != k.map(|k| &k.object) {
                    self.found(CopyProblem::Object { name: name() });
                }
                Then::Nothing
            }
            // The same root: the same tree, if the raw bytes are.
            RegionKind::Shadow if h.is_some() && k.is_some() && root(h) == root(k) => Then::Stream,
            RegionKind::Shadow => Then::Walk,
            // A kind added since.
            _ => {
                self.found(CopyProblem::NotCompared { name: name() });
                Then::Nothing
            }
        }
    }

    /// The bytes of every pair, one stream over each store. A region whose
    /// first difference is found is read to its end like the others.
    fn streams<P: Platform>(
        &mut self,
        copy: &Store<P>,
        source: &Store<P>,
        pairs: &[Pair],
    ) -> Result<(), Error>
    where
        P::Queue: Send,
    {
        let parts = |side: usize| {
            pairs
                .iter()
                .enumerate()
                .map(|(i, pair)| {
                    let r = &pair[side].r;
                    (Arc::clone(r), 0..r.map.len(), i)
                })
                .collect::<Vec<_>>()
        };
        // Both streams are this thread's, so on one device group they are
        // one call (R5.4): neither waits for a piece the other holds.
        let first = copy.inner.domain.new_pace();
        let second = if Qos::same_group(&copy.inner.qos, &source.inner.qos) {
            first.as_ref().map(crate::pace::Pace::second)
        } else {
            source.inner.domain.new_pace()
        };
        // Before the streams, whose buffers these reads would wait for.
        let (mut sums, mut again) = (Vec::new(), Vec::new());
        for pair in pairs {
            sums.push(match pair[0].r.kind {
                RegionKind::Shadow => Some(page_sums(copy, &pair[0])?),
                _ => None,
            });
        }
        let opts = StreamOptions::default;
        let mut a = Reader::new(copy.stream_of(parts(0), opts(), first, false)?);
        let mut b = Reader::new(source.stream_of(parts(1), opts(), second, false)?);
        let mut differs = None;
        loop {
            let (x, y) = match (a.rest()?, b.rest()?) {
                (Some(x), Some(y)) => (x, y),
                (None, None) => break,
                // The two streams are over regions of the same sizes.
                _ => return Err(corrupt()),
            };
            if (x.region, x.at) != (y.region, y.at) {
                return Err(corrupt());
            }
            let n = x.bytes.len().min(y.bytes.len());
            let sum = sums.get_mut(x.region).ok_or_else(corrupt)?;
            if differs != Some(x.region) && x.bytes[..n] != y.bytes[..n] {
                differs = Some(x.region);
                let pair = pairs.get(x.region).ok_or_else(corrupt)?;
                if pair[0].r.kind == RegionKind::Shadow {
                    // Maybe only a page no root names.
                    if sum.take().is_some() {
                        again.push(x.region);
                    }
                } else {
                    let same = x.bytes.iter().zip(y.bytes).take_while(|(p, q)| p == q);
                    self.found(CopyProblem::Bytes {
                        name: pair[0].name().to_owned(),
                        at: x.at + same.count() as u64,
                    });
                }
            }
            // The bytes are the same: either store's do.
            if let Some(sum) = sum {
                sum.feed(x.at, &x.bytes[..n]);
            }
            self.bytes += n as u64;
            a.take(n);
            b.take(n);
        }
        drop((a, b));
        for (i, sum) in sums.iter().enumerate() {
            if sum.as_ref().is_some_and(|s| s.named != s.read) {
                again.push(i);
            }
        }
        again.sort_unstable();
        for i in again {
            // Its bytes were counted as they were streamed.
            let _pages = self.shadow(copy, source, pairs.get(i).ok_or_else(corrupt)?)?;
        }
        Ok(())
    }

    /// A shadow region's root and pages, through a snapshot of each store's:
    /// the first difference, a page that fails its checksum included.
    /// Returns the bytes of the pages compared.
    fn shadow<P: Platform>(
        &mut self,
        copy: &Store<P>,
        source: &Store<P>,
        pair: &Pair,
    ) -> Result<u64, Error>
    where
        P::Queue: Send,
    {
        let (x, y) = (snapshot(copy, &pair[0])?, snapshot(source, &pair[1])?);
        let differs = |page| CopyProblem::Shadow {
            name: pair[0].name().to_owned(),
            page,
        };
        if x.root() != y.root() || x.log_position() != y.log_position() {
            self.found(differs(None));
            return Ok(0);
        }
        let g = geometry_of(&pair[0])?;
        let (mut p, mut q) = (vec![0; g.page_size()], vec![0; g.page_size()]);
        let mut compared = 0;
        for page in 0..g.pages() {
            compared += g.page_size() as u64;
            let checked = |r: Result<(), Error>| match r {
                Ok(()) => Ok(true),
                Err(Error::Corruption {
                    kind: CorruptionKind::Metadata,
                    ..
                }) => Ok(false),
                Err(e) => Err(e),
            };
            if !checked(x.read(page, &mut p))? || !checked(y.read(page, &mut q))? || p != q {
                self.found(differs(Some(page)));
                break;
            }
        }
        drop((x, y));
        for seen in pair {
            forget_tree(seen);
        }
        Ok(compared)
    }
}

fn geometry_of(seen: &Seen) -> Result<Geometry, Error> {
    Ok(crate::shadow_state::of(&seen.r)
        .ok_or_else(corrupt)?
        .geometry)
}

/// Lets go of the tree pages the region keeps, up to 4 MiB: the store stays
/// open to the check's end, with any number of regions.
fn forget_tree(seen: &Seen) {
    if let Some(s) = crate::shadow_state::of(&seen.r) {
        s.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

/// The root used of `s`'s shadow region `seen`, held for reading.
fn snapshot<P: Platform>(s: &Store<P>, seen: &Seen) -> Result<ShadowSnapshot<P>, Error>
where
    P::Queue: Send,
{
    ShadowRegion {
        store: s.clone(),
        state: Arc::clone(&seen.r),
        geometry: geometry_of(seen)?,
    }
    .snapshot()
}

/// The checksums a shadow region's pages are named by, against those of the
/// bytes that lie there, for a region read in physical order: the tree names
/// its pages in logical order, so both sides are summed, page by page, as
/// numbers that depend on the place and the checksum. Equal sums: every data
/// page the root reaches passes (a chance of about 2^-64 otherwise). They take a
/// bit of memory a page.
struct PageSums {
    page: u64,
    /// The physical pages that hold the root's data pages.
    reached: Vec<u64>,
    named: u64,
    read: u64,
    /// Of the page being read, up to where it was read.
    crc: u32,
}

impl PageSums {
    /// One page's part of a sum (splitmix64's last steps).
    fn part(physical: u32, crc: u32) -> u64 {
        let mut z =
            ((u64::from(physical) << 32) | u64::from(crc)).wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn name(&mut self, e: Entry) {
        if let Some(word) = self.reached.get_mut(e.physical as usize / 64) {
            *word |= 1 << (e.physical % 64);
        }
        self.named = self.named.wrapping_add(Self::part(e.physical, e.crc32c));
    }

    /// The region's next bytes, at `at`.
    fn feed(&mut self, mut at: u64, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let left = self.page - at % self.page;
            let n = usize::try_from(left).map_or(bytes.len(), |l| l.min(bytes.len()));
            let (now, rest) = bytes.split_at(n);
            let physical = at / self.page;
            let reached = self
                .reached
                .get((physical / 64) as usize)
                .is_some_and(|w| (w >> (physical % 64)) & 1 == 1);
            if reached {
                let before = if at % self.page == 0 { 0 } else { self.crc };
                self.crc = crc32c_append(before, now);
                if n as u64 == left {
                    self.read = self
                        .read
                        .wrapping_add(Self::part(physical as u32, self.crc));
                }
            }
            (at, bytes) = (at + n as u64, rest);
        }
    }
}

/// The data pages the tree of `s`'s shadow region `seen` names, every tree
/// page checked on the way. The open has checked them already: one that
/// fails now is an error, as any read the device does not serve.
fn page_sums<P: Platform>(s: &Store<P>, seen: &Seen) -> Result<PageSums, Error>
where
    P::Queue: Send,
{
    let g = geometry_of(seen)?;
    let words = g.physical().div_ceil(64) as usize;
    let mut reached = Vec::new();
    reached
        .try_reserve_exact(words)
        .map_err(|_| Error::NotWritten {
            cause: NotWrittenCause::PoolExhausted,
            ctx: ErrorContext::default(),
        })?;
    reached.resize(words, 0);
    let mut sums = PageSums {
        page: g.page_size() as u64,
        reached,
        named: 0,
        read: 0,
        crc: 0,
    };
    let walked = snapshot(s, seen)?.each_data_page(|e| sums.name(e));
    forget_tree(seen);
    walked.map(|()| sums)
}

/// How two regions' bytes are compared.
enum Then {
    Stream,
    Walk,
    Nothing,
}

impl Seen {
    fn name(&self) -> &str {
        self.r.name.as_str()
    }
}

/// The regions of `s`, by name.
fn seen<P: Platform>(s: &Store<P>) -> Result<Vec<Seen>, Error>
where
    P::Queue: Send,
{
    let mut out = Vec::new();
    for r in s.regions_snapshot() {
        let rolled_back = r.kind == RegionKind::Shadow
            && crate::shadow_state::of(&r).is_some_and(|st| {
                let now = st.inner.lock();
                now.unwrap_or_else(std::sync::PoisonError::into_inner)
                    .rollback
                    .is_some()
            });
        // The header's lock is never taken under the metadata's (D-113).
        let header = if rolled_back {
            None
        } else {
            Some(s.header_facts(&r)?)
        };
        out.push(Seen {
            generation: s.copied_generation(&r),
            tag: 0,
            header,
            r,
        });
    }
    let meta = lock_meta(&s.inner.meta);
    for seen in &mut out {
        seen.tag = Store::<P>::tag_of(&meta, &seen.r)?;
    }
    drop(meta);
    out.sort_by(|x, y| x.name().cmp(y.name()));
    Ok(out)
}

/// The unread rest of a stream's chunk.
struct Rest<'a> {
    region: usize,
    /// The region offset of `bytes[0]`.
    at: u64,
    bytes: &'a [u8],
}

/// A stream read in pieces its peer's chunks need not match.
struct Reader<P: Platform>
where
    P::Queue: Send,
{
    stream: ReadStream<P>,
    chunk: Option<Chunk>,
    used: usize,
}

impl<P: Platform> Reader<P>
where
    P::Queue: Send,
{
    fn new(stream: ReadStream<P>) -> Self {
        Self {
            stream,
            chunk: None,
            used: 0,
        }
    }

    /// The bytes not taken yet, never empty; `None` at the stream's end.
    fn rest(&mut self) -> Result<Option<Rest<'_>>, Error> {
        while self
            .chunk
            .as_ref()
            .is_none_or(|c| self.used >= c.bytes().len())
        {
            // Its buffer goes back before the stream looks for one.
            self.chunk = None;
            self.used = 0;
            self.chunk = match self.stream.next() {
                Some(c) => Some(c?),
                None => return Ok(None),
            };
        }
        Ok(self.chunk.as_ref().map(|c| Rest {
            region: c.range_index(),
            at: c.offset() + self.used as u64,
            bytes: &c.bytes()[self.used..],
        }))
    }

    fn take(&mut self, n: usize) {
        self.used += n;
    }
}

fn name(s: &str) -> Result<FileName, Error> {
    FileName::new(s).map_err(|_| refused(NotWrittenCause::InvalidName))
}

fn refused(cause: NotWrittenCause) -> Error {
    Error::NotWritten {
        cause,
        ctx: ErrorContext::default(),
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests {
    use store_io_format::crc32c::crc32c;

    use super::*;

    /// The sums agree however the bytes are cut, and not for one bit
    /// changed in a page named, nor for one page named elsewhere; a page no
    /// root names counts for nothing.
    #[test]
    fn test_page_sums_hold_whatever_the_pieces() {
        const PAGE: usize = 16;
        let mut bytes: Vec<u8> = (0..PAGE * 70).map(|i| (i * 7 % 251) as u8).collect();
        let entry = |bytes: &[u8], of: usize, at: u32| Entry {
            version: 1,
            physical: at,
            crc32c: crc32c(&bytes[of * PAGE..][..PAGE]),
        };
        let sums = |entries: &[Entry]| {
            let mut s = PageSums {
                page: PAGE as u64,
                reached: vec![0; 2],
                named: 0,
                read: 0,
                crc: 0,
            };
            entries.iter().for_each(|e| s.name(*e));
            s
        };
        let agrees = |mut s: PageSums, bytes: &[u8], piece: usize| {
            for (i, b) in bytes.chunks(piece).enumerate() {
                s.feed((i * piece) as u64, b);
            }
            s.named == s.read
        };
        let named = [69, 0, 3, 63, 64].map(|x| entry(&bytes, x, x as u32));
        for piece in [1, 5, 16, 24, 48, 1000, PAGE * 70] {
            assert!(agrees(sums(&named), &bytes, piece), "pieces of {piece}");
        }
        let moved = [entry(&bytes, 0, 3), entry(&bytes, 3, 0)];
        assert!(!agrees(sums(&moved), &bytes, 24), "two pages swapped");
        bytes[5 * PAGE] ^= 1;
        assert!(agrees(sums(&named), &bytes, 24), "a page not named");
        bytes[4 * PAGE - 1] ^= 1;
        assert!(
            !agrees(sums(&named), &bytes, 24),
            "a named page's last byte"
        );
    }
}
