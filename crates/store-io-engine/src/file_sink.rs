//! `FileSink` (PLANNING R5.6, D-168): an [`ExportSink`] writing an export
//! to a directory, one data file per region and a `regions.info` record
//! (format `exportinfo`) that makes the directory restorable.
//!
//! **The layout.** `region-00000.data`, `region-00001.data`, ... named by
//! the region's index in the stream, never by its name (which may hold
//! `/` or `..`), each exactly its region's stream length; and
//! `regions.info`, holding the export's header, the volume's facts, every
//! region's attributes and a CRC-32C of each 1 MiB span of each data file.
//! **The directory is restorable only once `finish` returned `Ok`**:
//! `regions.info` is created empty at `begin` and written, flushed and its
//! directory synced only at `finish`, so a directory without a whole
//! `regions.info` is never taken for a backup.
//!
//! **Lanes** (D-217, [`FileSinkOptions::lanes`]). Asked for, the export's
//! bytes go to `lane-00.data`, `lane-01.data`, ... instead: every region's
//! stream in stripes of 256 KiB, in turn over the lanes (format
//! `exportlanes`, which places them), and `regions.info` is version 2. For
//! NTFS, whose writes past a file's valid data are one at a time per file:
//! the queue is then the platform's worker threads (`Owner::Pool`), and
//! nothing is gathered (below). What the rest says of a region's file holds
//! of its stripes: a write goes to one stripe, every write of a region is
//! done before its end, no two regions share a write block (each stripe's
//! room is rounded up to it), and a batch's sync flushes every lane written
//! since the last.
//!
//! **What it is pushed is checked**, as a public type a caller may drive
//! by hand or wrap: the calls in order (`begin`, then for each region
//! `region`, its `data`, `end_region`, then `finish`), each region's info
//! by [`RegionInfo::validate`] and its name once, each chunk at its
//! region's next byte and within its declared length, each region's
//! length whole at `end_region`, the regions' sizes within the header's
//! `total`, and exactly `region_count` regions. Any refusal or failure is
//! sticky: every later call is refused, so a later `finish` never makes the
//! directory restorable.
//!
//! **Writes.** Direct, in whole blocks of the larger of the source's block
//! and the target file system's, kept in flight together, up to [`DEPTH`]
//! (D-171: G21 measured one write at a time, D-168, far under the device's
//! rate). A chunk is written from its own buffer, with no copy (D-175),
//! when nothing is staged before it (or the stage ends on a block), its
//! bytes start at its buffer's start, its length is whole blocks and at
//! most the call's piece, its buffer is aligned for the target's direct
//! I/O, and the stream can spare it (counting every chunk it has lent, the
//! sink's and its caller's, it keeps one to deliver); anything else (a
//! slot's object, say, or a chunk the stream cannot spare) is staged in
//! pieces of the call's piece, or gathered into larger ones (below). A
//! chunk written from goes back to its stream when its write completes; one whose write's queue is lost (a
//! failed wait) stays with that queue, and the stream counts it no longer
//! lent (it has one buffer fewer) when the sink drops its record (at the
//! sink's drop). A sink the export stopped for its own reasons holds such
//! writes in flight, at most `lend - 1` of the source store's buffers,
//! until its next call or its drop. Each write is admitted
//! by the call's record on the target's device group before it is
//! submitted, and its charge held until it completes; the sink's writes in
//! flight are a collector of the call on this thread (R5.4), so a wait for
//! an admission anywhere in the call (the export stream's, or the sink's
//! own) reaps them first and never waits on itself. What the sink reports
//! written is only how far its writes done reach without a gap. A
//! region counts as written only once its file is synced (below). A failed
//! write is reported to the export's
//! call with where it began (every write before it done), so the export's
//! report never counts bytes the sink did not write. A failed or refused
//! sink collects its writes in flight at once (their charges released on
//! the target's group); one the export stopped for its own reasons (a
//! media error, say) is not told, and holds its writes in flight, at most
//! [`DEPTH`], until its next call or its drop: drop it once the export
//! returns.
//!
//! **Gathered writes** (D-211). NTFS performs a write past a file's valid
//! data length one at a time, inside its submit, and every write of a
//! fresh data file is one: eight in flight are eight in turn, each paying
//! the call and the device's latency. (ReFS is taken to do the same: not
//! measured.) There the sink gathers chunks in its stage, while the group
//! does not pace, into writes of as much as the call could then have in
//! flight, at most a span (`Pace::lone_piece`, the rule `copy_store`'s
//! fill follows), at the price of the copy. A gathered write goes out with
//! none of the sink's others in flight, whatever the file system does.
//! While the group paces, every write is the call's piece, as elsewhere.
//! The length is chosen as a stage starts, so one gathered write at most
//! may follow commits that resume.
//!
//! **Syncs, in batches** (D-190). A region's writes are all completed
//! before its last is padded and its file cut to its length; its file is
//! then flushed and the directory synced together with other regions'
//! once [`FileSinkOptions::sync_batch`] wait (32 by default; 1 syncs each
//! at its end), and at `finish`. Each flush is a device cache flush, and a
//! file system commits its journal once for the whole batch: one sync per
//! region cost a G21 export 2 to 4% on CI's memory-backed device and
//! halved it on a virtual disk. A region counts as written (to the
//! export's call, and so in its report) only once its batch is synced;
//! nothing is restorable before `finish` in any case (`regions.info` is
//! written there), and `regions.info` is written only after every data
//! file and its name are durable. A batch's sync failing fails the call
//! that synced it (the `end_region` that filled the batch, or `finish`),
//! whichever region's file failed: the report stands at the batch's first
//! region, at its whole length (its writes done), and counts none of the
//! batch.
//!
//! **The spans' CRCs** (D-180). Every byte of a data file is in exactly
//! one write, and each write's CRC-32C is taken in two parts, cut where a
//! 1 MiB span ends (a write is at most a span: the sink's piece is capped
//! at [`SPAN`]). A staged write's parts are taken from the chunks' own
//! bytes as they are copied into the stage, on the export's thread, so a
//! bad copy fails the import's check instead of matching its own CRC. A
//! write from a chunk's own buffer asks its queue for the parts
//! (`Queue::submit_digested`): a queue that runs writes on worker
//! threads takes them there, right after the write, while the bytes are
//! likely in that CPU's cache; one that does not reports none, and the
//! sink takes them from the returned buffer before it goes back to the
//! stream. Parts are joined in file order as the writes done advance
//! (`crc32c_combine`), each write checked to start where the last ended;
//! a region's spans are closed once its writes are all done, and must
//! cover exactly its length. A write done whose parts cannot be taken (a
//! backend that returned neither them nor the buffer) fails the region.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::path::Path;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use store_io_buf::{BufPool, IoBuf, PoolConfig};
use store_io_core::error::{Error, ErrorContext, Named, NotWrittenCause, Op, OsError, ReserveTag};
use store_io_core::evidence::FsKind;
use store_io_format::crc32c::{crc32c, crc32c_append, crc32c_combine};
use store_io_format::exportinfo::{self, InfoHeader, RegionRecord, SPAN};
use store_io_format::exportlanes::{self, Cursor, LANE_HEAD, MAX_LANES, Placed, Shape};
use store_io_format::meta::{RegionKind, RegionName};
use store_io_format::meta2::max_object;
use store_io_platform::{
    Digest, Digested, FileName, IoOp, Owner, Platform, Queue, QueueConfig, RawResult,
};

use crate::call::{self, CallState};
use crate::exec::{Lane, LaneMark, owned_lane};
use crate::export::{ExportHeader, ExportSink, RegionInfo, SinkError};
use crate::io::{not_written, zero_tail};
use crate::pace::{Held, Pace, Registered};
use crate::qos::Collect;
use crate::store::StoreOptions;
use crate::stream::Chunk;

/// The record that makes a [`FileSink`]'s directory restorable.
pub const REGIONS_INFO: &str = "regions.info";

/// The largest staging write when the target is not paced.
const UNPACED_PIECE: usize = 256 << 10;

/// The sink's writes in flight at most (each admitted by the call's
/// record, which bounds the call's pieces in flight: R5.4), and its
/// staging buffers: one being filled and the others in flight.
pub(crate) const DEPTH: usize = 8;

/// A write's CRC-32C in two parts (D-180): of its first `cut` data bytes
/// (up to where a span ends) and of the rest of its `len` data bytes (a
/// staged write's padding is not data).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Parts {
    cut: usize,
    len: usize,
    head: u32,
    tail: u32,
}

/// What a write contributes to its file's span CRCs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sum {
    /// Nothing: a write of `regions.info`.
    None,
    /// Its parts, known (a staged write's, taken from the source bytes).
    Ready(Parts),
    /// Its parts, due from its completion (a write from a chunk's own
    /// buffer): cut at `cut` of its `len` bytes.
    Due { cut: usize, len: usize },
}

/// The digest asked of a write from a chunk's own buffer: its CRC-32C.
fn crc_digest(bytes: &[u8]) -> u64 {
    u64::from(crc32c(bytes))
}

/// Where a write of `len` bytes at file offset `at` crosses into the next
/// span (`len` when it does not).
fn span_cut(at: u64, len: usize) -> usize {
    let left = SPAN - at % SPAN;
    usize::try_from(left).map_or(len, |l| l.min(len))
}

/// A due write's parts, from its queue's digest or, when it reported none
/// (or values no CRC-32C has), from the buffer the completion returned
/// (before it goes back): `None` when there is neither (a backend breaking
/// its contract), which fails the region.
///
/// In a debug build a digest is checked against the buffer whenever both
/// came back, and one that disagrees fails the region too: every test on
/// every backend checks the backend's digests, where a release build
/// trusts them as it trusts the write (a wrong one is then caught only by
/// the import's check of the spans).
fn due_parts(
    cut: usize,
    len: usize,
    digest: Option<Digested>,
    buf: Option<&store_io_buf::IoBuf>,
) -> Option<Parts> {
    let from_buf = || {
        let bytes = buf?.as_slice().get(..len)?;
        let (h, t) = bytes.split_at(cut.min(len));
        Some(Parts {
            cut,
            len,
            head: crc32c(h),
            tail: crc32c(t),
        })
    };
    let reported = digest.and_then(|d| {
        Some(Parts {
            cut,
            len,
            head: u32::try_from(d.head()).ok()?,
            tail: u32::try_from(d.tail()).ok()?,
        })
    });
    match reported {
        Some(p) if cfg!(debug_assertions) => match from_buf() {
            Some(own) if own != p => None,
            _ => Some(p),
        },
        Some(p) => Some(p),
        None => from_buf(),
    }
}

/// A data file's span CRCs, joined in file order as its writes are done.
#[derive(Debug, Default)]
struct Spans {
    /// The file offset joined up to.
    at: u64,
    /// The open span's CRC and length so far.
    crc: u32,
    len: u64,
    /// The spans closed.
    done: Vec<u32>,
}

impl Spans {
    /// Joins `crc`, of the next `len` bytes, to the open span (which it
    /// never passes), closing it when it is whole.
    fn join(&mut self, crc: u32, len: u64) {
        if len == 0 {
            return;
        }
        self.crc = if self.len == 0 {
            crc
        } else {
            crc32c_combine(self.crc, crc, len)
        };
        self.len += len;
        self.at += len;
        if self.len == SPAN {
            self.done.push(self.crc);
            self.crc = 0;
            self.len = 0;
        }
    }

    /// Joins a write's parts, the write at file offset `offset`: whether
    /// they fit (it starts where the last ended, its head ends at most at
    /// the open span's end and exactly there when a tail follows, and its
    /// tail fits in one span).
    fn add(&mut self, offset: u64, p: Parts) -> bool {
        let (cut, len) = (p.cut as u64, p.len as u64);
        let room = SPAN - self.len;
        let fits = offset == self.at
            && cut <= len
            && cut <= room
            && (cut == len || cut == room)
            && len - cut <= SPAN;
        if fits {
            self.join(p.head, cut);
            self.join(p.tail, len - cut);
        }
        fits
    }

    /// Closes the last span (if open) and returns the file's spans and its
    /// length joined; ready for the next file.
    fn finish(&mut self) -> (Vec<u32>, u64) {
        if self.len > 0 {
            self.done.push(self.crc);
        }
        let at = self.at;
        let done = core::mem::take(&mut self.done);
        *self = Self::default();
        (done, at)
    }
}

/// One write in flight.
pub(crate) struct Pending {
    tag: u64,
    offset: u64,
    len: usize,
    /// What it adds to the file's span CRCs.
    sum: Sum,
    /// Its result, once its completion was collected.
    result: Option<RawResult<usize>>,
    /// Its admission, released when its completion is collected.
    charge: Option<Held>,
    /// A write from a chunk's own buffer: the chunk, lent until the write's
    /// completion gives its buffer back (then the chunk drops at once).
    chunk: Option<Chunk>,
}

/// The sink's writes in flight, oldest first, and how far its writes done
/// reach: a collector of the export's call on the sink's thread (R5.4).
/// [`StoreSink`](crate::StoreSink)'s writes are kept the same way, with no
/// span CRCs ([`Sum::None`]).
pub(crate) struct Writes<Q: Queue> {
    pub(crate) lane: Lane<Q>,
    pub(crate) pending: VecDeque<Pending>,
    /// The buffers of writes completed, for staging again.
    pub(crate) free: Vec<IoBuf>,
    /// The file being written: where its writes done reach without a gap.
    pub(crate) done_to: u64,
    /// Its span CRCs, joined as far as its writes done reach (D-180).
    spans: Spans,
    /// The first failure: the error, and the start of the write it lost
    /// (every write before it done).
    pub(crate) failed: Option<(Error, u64)>,
    /// A write done that failed or came back short after the first
    /// failure (a lone failure out of space is reported as such only
    /// without one).
    pub(crate) failed_again: bool,
    /// A failed wait, as [`Collect::failed`] reports it.
    pub(crate) wait_failed: Option<(OsError, u64)>,
    next_tag: u64,
}

impl<Q: Queue> Writes<Q> {
    /// No write in flight yet, on an owned lane over `queue` of [`DEPTH`]
    /// rows, `free` the buffers to stage in.
    pub(crate) fn new(queue: Q, free: Vec<IoBuf>) -> Self {
        Self {
            lane: owned_lane(queue, &Arc::new(LaneMark::new()), DEPTH),
            pending: VecDeque::with_capacity(DEPTH),
            free,
            done_to: 0,
            spans: Spans::default(),
            failed: None,
            failed_again: false,
            wait_failed: None,
            next_tag: 0,
        }
    }

    /// Its writes in flight from a chunk's own buffer (the chunks it keeps
    /// lent), for the engine's own tests.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn chunks_lent(&self) -> usize {
        self.pending.iter().filter(|w| w.chunk.is_some()).count()
    }

    /// Submits `buf` at `at` of `file` (`(file, at)`), the bytes from
    /// `offset` of what is being written on (the same, unless a region is
    /// striped over lanes), its admission `charge` held
    /// until it completes; `chunk`: the chunk `buf` is from (a write with
    /// no copy), else `buf` is a staging buffer; `sum`: what it adds to
    /// the file's span CRCs (its parts asked of the queue when due).
    pub(crate) fn submit(
        &mut self,
        (file, at): (&Q::File, u64),
        offset: u64,
        buf: IoBuf,
        charge: Option<Held>,
        mut chunk: Option<Chunk>,
        sum: Sum,
    ) -> Result<(), Error> {
        let len = buf.len();
        let tag = self.next_tag;
        let op = IoOp::Write {
            file,
            offset: at,
            buf,
            dsync: false,
        };
        let submitted = match sum {
            Sum::Due { cut, .. } => {
                self.lane
                    .submit_digested(op, tag, Digest::new(crc_digest, cut))
            }
            Sum::None | Sum::Ready(_) => self.lane.submit(op, tag),
        };
        match submitted {
            Ok(()) => {
                self.next_tag += 1;
                self.pending.push_back(Pending {
                    tag,
                    offset,
                    len,
                    sum,
                    result: None,
                    charge,
                    chunk,
                });
                Ok(())
            }
            Err(rejected) => {
                if let Some(b) = rejected.buf {
                    match chunk.as_mut() {
                        Some(c) => c.restore(b),
                        None => self.free.push(b),
                    }
                }
                Err(rejected.raw.map_or_else(
                    || not_written(NotWrittenCause::QueueFull, ErrorContext::default()),
                    |r| io(Op::Write, r),
                ))
            }
        }
    }

    /// Files every completion the lane holds under its write (its charge
    /// released, its buffer free again), then moves `done_to` over the
    /// writes done in order: a write that failed or came back short stops
    /// it there, recorded as the failure.
    fn file(&mut self) {
        for (comp, digest) in self.lane.done.drain_digested() {
            let mut buf = comp.buf;
            if let Some(w) = self.pending.iter_mut().find(|w| w.tag == comp.tag) {
                w.result = Some(comp.result);
                w.charge = None;
                // A whole write's parts, while its buffer is still here
                // (from its queue's digest, else from the buffer).
                if let Sum::Due { cut, len } = w.sum {
                    if comp.result == Ok(w.len) {
                        if let Some(p) = due_parts(cut, len, digest, buf.as_ref()) {
                            w.sum = Sum::Ready(p);
                        }
                    }
                }
                // A chunk's buffer goes back to its stream now (a chunk
                // whose completion has none is dropped when it is popped,
                // its buffer counted lost).
                if buf.is_some() {
                    if let Some(mut c) = w.chunk.take() {
                        if let Some(b) = buf.take() {
                            c.restore(b);
                        }
                    }
                }
            }
            if let Some(b) = buf {
                debug_assert!(
                    self.pending.iter().any(|w| w.tag == comp.tag),
                    "a completion of no write in flight"
                );
                self.free.push(b);
            }
        }
        while let Some(w) = self.pending.front() {
            let Some(result) = w.result else {
                break;
            };
            if self.failed.is_some() {
                self.failed_again |= result != Ok(w.len);
            } else {
                match result {
                    // Never past a gap: it starts where the writes done
                    // reach (a write that does not is the region's
                    // failure, whatever its parts).
                    Ok(n) if n == w.len && w.offset != self.done_to => {
                        self.failed = Some((
                            not_written(NotWrittenCause::Interrupted, ErrorContext::default()),
                            w.offset,
                        ));
                    }
                    Ok(n) if n == w.len => {
                        // Its parts joined to the file's spans in file
                        // order: a write whose parts are missing or do
                        // not fit is the region's failure.
                        let joined = match w.sum {
                            Sum::None => true,
                            Sum::Ready(p) => self.spans.add(w.offset, p),
                            Sum::Due { .. } => false,
                        };
                        if joined {
                            self.done_to = w.offset + w.len as u64;
                        } else {
                            self.failed = Some((
                                not_written(NotWrittenCause::Interrupted, ErrorContext::default()),
                                w.offset,
                            ));
                        }
                    }
                    Ok(_) => {
                        self.failed = Some((
                            not_written(NotWrittenCause::Interrupted, ErrorContext::default()),
                            w.offset,
                        ));
                    }
                    Err(raw) => self.failed = Some((io(Op::Write, raw), w.offset)),
                }
            }
            let _done = self.pending.pop_front();
        }
    }

    /// Collects what has completed, without waiting.
    pub(crate) fn reap(&mut self) {
        let _arrived = self.lane.reap();
        self.file();
    }

    /// Writes in flight from chunks' own buffers (the stream's buffers the
    /// sink holds).
    pub(crate) fn chunks(&self) -> usize {
        self.pending.iter().filter(|w| w.chunk.is_some()).count()
    }

    /// Waits for at least one write in flight: whether there was one. A
    /// failed wait is the sink's failure (sticky), at the oldest write's
    /// start, and every write's charge is dropped (the writes stay with the
    /// queue, never waited on again).
    pub(crate) fn wait_one(&mut self) -> Result<bool, OsError> {
        if let Some((raw, _)) = self.wait_failed {
            return Err(raw);
        }
        if self.pending.is_empty() {
            return Ok(false);
        }
        match self.lane.wait(1) {
            Ok(_) => {
                self.file();
                Ok(true)
            }
            Err(raw) => {
                self.file();
                let lost = self.pending.front().map_or(self.done_to, |w| w.offset);
                self.wait_failed = Some((raw, lost));
                if self.failed.is_none() {
                    self.failed = Some((io(Op::Write, raw), lost));
                }
                for w in &mut self.pending {
                    w.charge = None;
                }
                Err(raw)
            }
        }
    }

    /// Waits for every write in flight.
    pub(crate) fn wait_all(&mut self) -> Result<(), OsError> {
        while self.wait_one()? {}
        Ok(())
    }
}

impl<Q: Queue> Collect for RefCell<Writes<Q>> {
    fn collect_one(&self) -> Result<bool, OsError> {
        // Borrowed: the sink is the part asking, between its own calls
        // into its writes (it never holds the borrow while admitting).
        match self.try_borrow_mut() {
            Ok(mut w) => w.wait_one(),
            Err(_) => Ok(false),
        }
    }

    fn collect_all(&self) -> Result<(), OsError> {
        match self.try_borrow_mut() {
            Ok(mut w) => w.wait_all(),
            Err(_) => Ok(()),
        }
    }

    fn failed(&self) -> Option<(OsError, u64)> {
        self.try_borrow().ok()?.wait_failed
    }
}

/// How a [`FileSink`] writes.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct FileSinkOptions {
    /// Its pacing on the target's device group: the background fields
    /// ([`StoreOptions::background_io`], pacing and the rest), as a store
    /// on that device would take them. The sink writes at most 1 MiB at
    /// once whatever `background_io` asks (D-180). On NTFS and ReFS, while
    /// the group does not pace, it gathers its pieces into single writes
    /// of up to 1 MiB (D-211).
    pub store: StoreOptions,
    /// How many regions' files are synced together (D-190): the files of
    /// the regions ended since the last sync are flushed, then the
    /// directory, once this many wait, and at `finish`. A region counts as
    /// exported (in the export's report) only once its file is synced, so
    /// 1 syncs each region at its `end_region`, its progress exact; a
    /// larger batch costs fewer device cache flushes and journal commits
    /// (on a virtual disk, half the export's time at 1). Each file waiting
    /// stays open (a descriptor each), so at most 256 wait: a larger batch
    /// is taken as 256. 0 (the default): 32.
    pub sync_batch: usize,
    /// How many files the export's bytes are striped over (0.8, D-217).
    /// 0, the default: none, one data file per region. 1 to 16: every
    /// region's bytes go in turn, 256 KiB at a time, to that many files
    /// (`lane-00.data`, ...), and `regions.info` is version 2, which
    /// store-io before 0.8 refuses to import. More is refused at the
    /// sink's creation (`NotWritten(InvalidOptions)`). For NTFS, which
    /// writes a new file one write at a time, so only several files let a
    /// device take several writes at once there (ReFS is taken to do the
    /// same: not measured).
    pub lanes: usize,
}

impl FileSinkOptions {
    /// Sets [`Self::store`].
    #[must_use]
    pub fn with_store(mut self, store: StoreOptions) -> Self {
        self.store = store;
        self
    }

    /// Sets [`Self::sync_batch`].
    #[must_use]
    pub fn with_sync_batch(mut self, sync_batch: usize) -> Self {
        self.sync_batch = sync_batch;
        self
    }

    /// Sets [`Self::lanes`].
    #[must_use]
    pub fn with_lanes(mut self, lanes: usize) -> Self {
        self.lanes = lanes;
        self
    }
}

/// Where the sink is in its calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Fresh,
    Begun,
    InRegion { declared: u64, written: u64 },
    Ended,
    Finished,
    Failed,
}

/// The regions whose files are synced together by default
/// ([`FileSinkOptions::sync_batch`], D-190).
pub(crate) const SYNC_BATCH: usize = 32;

/// The most region files waiting for their sync, each open meanwhile
/// ([`FileSinkOptions::sync_batch`]): far under a process's usual limit of
/// open files (1024 on Linux by default).
pub(crate) const MAX_SYNC_BATCH: usize = 256;

/// The data file of region `index`.
fn data_name(index: u32) -> String {
    format!("region-{index:05}.data")
}

/// The file of lane `lane` of a striped export.
pub(crate) fn lane_name(lane: usize) -> String {
    format!("lane-{lane:02}.data")
}

fn file_name(name: &str) -> Result<FileName, Error> {
    FileName::new(name).map_err(|_| refusal())
}

fn refusal() -> Error {
    not_written(NotWrittenCause::InvalidOptions, ErrorContext::default())
}

fn io(op: Op, raw: OsError) -> Error {
    Error::Io {
        op,
        raw,
        ctx: ErrorContext::default(),
    }
}

/// The sink error a failure shows its caller.
fn shown(e: &Error) -> SinkError {
    match e {
        Error::Io { raw, .. } => SinkError::Io(*raw),
        _ => SinkError::Refused,
    }
}

/// What the bytes being written belong to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dest {
    /// The region being written: its data file, or its stripes.
    Region,
    /// `regions.info`.
    Info,
    /// A lane's head.
    Head(usize),
}

/// The files an export is striped over (D-217).
struct Lanes<F> {
    files: Vec<F>,
    /// Written, or its size moved, since its last flush.
    dirty: Vec<bool>,
    /// Where the next region goes, and where the current one's bytes are.
    cursor: Cursor,
    region: Option<Placed>,
}

/// An export written to a directory: see the module docs. Not `Send`: it is
/// bound to the export's call on the thread that made it.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<store_io_engine::FileSink<store_io_sim::SimPlatform>>();
/// ```
///
/// A caller's wrapper that hands chunks to a worker thread has the worker
/// build its own sink there: bound to no export call, it is paced as a
/// call of its own on its device group.
pub struct FileSink<P: Platform> {
    platform: P,
    dir: P::Dir,
    opts: FileSinkOptions,
    state: State,
    header: Option<ExportHeader>,
    /// The export's call, found at `begin` (none when driven by hand), and
    /// the sink's id on it.
    call: Option<Rc<CallState>>,
    id: usize,
    pace: Option<Pace>,
    /// Its writes in flight, registered as a collector of the call while
    /// the sink lives.
    writes: Option<Rc<RefCell<Writes<P::Queue>>>>,
    registered: Option<Registered>,
    pool: Option<BufPool>,
    /// The write block and the staging buffer's size (a multiple of it).
    block: u64,
    piece: usize,
    /// The call's piece in whole write blocks: the write's length unless it
    /// is gathered (D-211), and whether the target's file system calls for
    /// that; and the length at which the stage being filled is written.
    base: usize,
    gathers: bool,
    limit: usize,
    /// The target's direct-I/O memory alignment, and the chunks the
    /// export's stream lends at once (its header's `lend`).
    align: usize,
    lend: usize,
    /// Writes made from chunks' own buffers (no copy).
    direct_writes: u64,
    stage: Option<IoBuf>,
    /// Bytes in the staging buffer, and the file offset it starts at.
    fill: usize,
    at: u64,
    info: Option<P::File>,
    /// The region's data file (none when striped), and the lanes.
    file: Option<P::File>,
    lanes: Option<Lanes<P::File>>,
    /// The region being written and its index.
    cur: Option<RegionRecord>,
    index: u32,
    /// The stage's parts so far (D-180): the CRC-32C of its data bytes
    /// before `stage_cut` (where the span it starts in ends) and after.
    stage_cut: usize,
    stage_head: u32,
    stage_tail: u32,
    /// Every region written, with its span CRCs.
    done: Vec<(RegionRecord, Vec<u32>)>,
    /// The files of the regions ended since the last sync, fewer than the
    /// sync batch, each with the export's region index at its end (D-190).
    /// No file of its own when striped: the lanes are flushed for it.
    unsynced: Vec<(Option<P::File>, Option<u32>)>,
    /// What the regions written so far charge against the header's total.
    charged: u64,
    /// An admission ended without one (another part's collection failed).
    admit_failed: bool,
    _thread: PhantomData<*const ()>,
}

impl<P: Platform> core::fmt::Debug for FileSink<P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FileSink")
            .field("state", &self.state)
            .field("regions", &self.done.len())
            .finish_non_exhaustive()
    }
}

/// A sink writing into the directory at `dir`, which must exist and be
/// empty (it never creates one).
///
/// # Errors
///
/// `NotFound(Store)` if the directory does not exist,
/// `NotWritten(InvalidOptions)` if it is not empty, `Io` if it cannot
/// be opened or listed.
pub fn file_sink<P: Platform>(
    platform: P,
    dir: &Path,
    opts: FileSinkOptions,
) -> Result<FileSink<P>, Error> {
    FileSink::create(platform, dir, opts)
}

impl<P: Platform> FileSink<P> {
    /// See [`file_sink`].
    fn create(platform: P, dir: &Path, opts: FileSinkOptions) -> Result<Self, Error> {
        if opts.lanes > MAX_LANES {
            return Err(refusal());
        }
        let d = platform.open_dir(dir, false).map_err(|raw| {
            if store_io_core::errno::is_not_found(raw) {
                Error::not_found(Named::Store)
            } else {
                io(Op::Open, raw)
            }
        })?;
        if !platform.dir_is_empty(&d).map_err(|raw| io(Op::Open, raw))? {
            return Err(refusal());
        }
        Ok(Self {
            platform,
            dir: d,
            opts,
            state: State::Fresh,
            header: None,
            call: None,
            id: 0,
            pace: None,
            writes: None,
            registered: None,
            pool: None,
            block: 0,
            piece: 0,
            base: 0,
            gathers: false,
            limit: 0,
            align: 4096,
            lend: 0,
            direct_writes: 0,
            stage: None,
            fill: 0,
            at: 0,
            info: None,
            file: None,
            lanes: None,
            cur: None,
            index: 0,
            stage_cut: 0,
            stage_head: 0,
            stage_tail: 0,
            done: Vec::new(),
            unsynced: Vec::new(),
            charged: 0,
            admit_failed: false,
            _thread: PhantomData,
        })
    }

    /// Fails the sink (sticky) with `e`, reporting it to the call at
    /// `offset` of the region being exported (a failed write's start, or
    /// the bytes accepted when a call is refused), and returns what its
    /// caller is shown. An admission that ended because collecting another
    /// part of the call failed is that part's failure, reported by it (the
    /// export asks it), never the sink's.
    fn fail(&mut self, e: Error, offset: u64) -> SinkError {
        self.state = State::Failed;
        // Its writes in flight collected now (best effort: a failed wait
        // drops their charges), so a failed sink holds no piece of the
        // target's group while its caller still holds it.
        if let Some(w) = &self.writes {
            if let Ok(mut ws) = w.try_borrow_mut() {
                let _waited = ws.wait_all();
            }
        }
        let shown = shown(&e);
        if let Some(c) = &self.call {
            if !self.admit_failed {
                c.part_failed(e, offset);
            }
        }
        shown
    }

    /// Refuses the call (sticky), at `offset` of the region being exported.
    fn refuse(&mut self, offset: u64) -> SinkError {
        self.fail(refusal(), offset)
    }

    /// Whether `info` may be the next region: a valid record for the
    /// header's block, a name not yet used, within the region count and
    /// the header's total.
    fn admits(&self, info: &RegionInfo, header: &ExportHeader) -> Option<u64> {
        if self.index >= header.region_count || info.validate(header.block_size).is_err() {
            return None;
        }
        if self.done.iter().any(|(r, _)| r.name.as_str() == info.name) {
            return None;
        }
        let block = header.block_size;
        let data = match info.kind {
            RegionKind::Slot => max_object(block.trailing_zeros() as u8) as u64,
            _ => info.cap.unwrap_or(0).max(info.data_size),
        };
        let charged = self
            .charged
            .checked_add(2 * block)
            .and_then(|c| c.checked_add(data))?;
        (charged <= header.total).then_some(charged)
    }

    /// Submits the staging buffer's first `len` bytes (whole blocks, the
    /// first `data` of them staged, the rest padding) at the current
    /// offset of `dest`, admitted by the call's record first; the write stays in flight (with up to
    /// [`DEPTH`] - 1 others) until a collection completes it, and the next
    /// staging buffer is a completed write's. A data file's write carries
    /// the stage's parts.
    fn write_stage(&mut self, len: usize, data: usize, dest: Dest) -> Result<(), Error> {
        let Some(w) = self.writes.clone() else {
            return Err(refusal());
        };
        self.failure_of(&w)?;
        if len > self.base {
            // A gathered write goes out alone (D-211).
            self.settle_writes()?;
        }
        // A row of the lane free (writes from chunks share them).
        self.make_room(&w)?;
        // Admitted first (a refusal keeps the staging buffer).
        let charge = self.admit_write(&w)?;
        let Some(mut buf) = self.stage.take() else {
            return Err(refusal());
        };
        if !buf.set_len(len) {
            self.stage = Some(buf);
            return Err(refusal());
        }
        let Some((file, at)) = self.place(dest) else {
            self.stage = Some(buf);
            return Err(refusal());
        };
        let sum = match dest {
            Dest::Info | Dest::Head(_) => Sum::None,
            Dest::Region => Sum::Ready(Parts {
                cut: self.stage_cut.min(data),
                len: data,
                head: self.stage_head,
                tail: self.stage_tail,
            }),
        };
        w.borrow_mut()
            .submit((file, at), self.at, buf, charge, None, sum)?;
        self.at += len as u64;
        self.stage_head = 0;
        self.stage_tail = 0;
        // The next staging buffer: a completed write's, else one waited
        // for (the pool holds one per write in flight and one to fill).
        self.stage = loop {
            let mut ws = w.borrow_mut();
            ws.reap();
            if let Some(b) = ws.free.pop() {
                break Some(b);
            }
            if !ws.wait_one().map_err(|raw| io(Op::Write, raw))? {
                break None;
            }
        };
        self.failure_of(&w)
    }

    /// The file and the offset in it for the next write of `dest`.
    fn place(&self, dest: Dest) -> Option<(&P::File, u64)> {
        match (dest, &self.lanes) {
            (Dest::Info, _) => Some((self.info.as_ref()?, self.at)),
            (Dest::Head(i), l) => Some((l.as_ref()?.files.get(i)?, self.at)),
            (Dest::Region, None) => Some((self.file.as_ref()?, self.at)),
            (Dest::Region, Some(l)) => {
                let at = l.region.as_ref()?.at(self.at)?;
                Some((l.files.get(at.lane)?, at.offset))
            }
        }
    }

    /// The bytes from the region's `offset` that are in one piece in one
    /// file: to its stripe's end when it is striped.
    fn room(&self, offset: u64) -> usize {
        let Some(l) = &self.lanes else {
            return usize::MAX;
        };
        let at = l.region.as_ref().and_then(|r| r.at(offset));
        at.map_or(0, |a| usize::try_from(a.left).unwrap_or(usize::MAX))
    }

    /// Admits one write by the call's record (none when unpaced), with no
    /// borrow of the writes held: its wait collects the call's pieces on
    /// this thread, the sink's own writes among them (R5.4).
    fn admit_write(&mut self, w: &Rc<RefCell<Writes<P::Queue>>>) -> Result<Option<Held>, Error> {
        let charge = match &self.pace {
            Some(p) => match p.admit() {
                Ok(h) => Some(h),
                Err(e) => {
                    // The admission's wait collected the sink's own writes
                    // and that collection failed (a write, or the wait
                    // itself): the sink's failure, recorded as its own.
                    self.failure_of(w)?;
                    self.admit_failed = true;
                    return Err(e);
                }
            },
            None => None,
        };
        // A write the admission's wait collected may have failed: that is
        // the failure, before anything more is submitted (the admission's
        // charge released).
        self.failure_of(w)?;
        Ok(charge)
    }

    /// Waits, collecting the sink's own writes, until a row of the lane is
    /// free.
    fn make_room(&self, w: &Rc<RefCell<Writes<P::Queue>>>) -> Result<(), Error> {
        loop {
            let mut ws = w.borrow_mut();
            ws.reap();
            let full = ws.pending.len() >= DEPTH;
            if !full {
                break;
            }
            if !ws.wait_one().map_err(|raw| io(Op::Write, raw))? {
                break;
            }
        }
        self.failure_of(w)
    }

    /// The length of the next write if its bytes allow: the call's piece, or
    /// on a target that calls for gathered writes (D-211) as many of its
    /// pieces as it may have in flight now, at most the stage.
    fn next_len(&self) -> usize {
        match &self.pace {
            Some(p) if self.gathers => {
                let block = self.block as usize;
                (p.lone_piece(self.piece) / block * block)
                    .max(self.base)
                    .min(self.piece)
            }
            _ => self.base,
        }
    }

    /// Whether `c` may be written from its own buffer (see the module's
    /// "Writes"): no gathered write due, the stage empty or ending on a
    /// block, its bytes from its buffer's start, whole blocks, at most the
    /// call's piece, all of it in one stripe, and its buffer aligned for the
    /// target. Whether the stream can spare it is [`Self::accept`]'s to check, after collecting what has completed.
    fn direct_ok(&self, c: &Chunk) -> bool {
        let bytes = c.bytes();
        let (n, block) = (bytes.len(), self.block as usize);
        block > 0
            && self.fill % block == 0
            && c.starts_its_buffer()
            && n > 0
            && n % block == 0
            && n <= self.base
            && n <= self.room(self.at + self.fill as u64)
            && (bytes.as_ptr() as usize) % self.align == 0
            && self.next_len() == self.base
    }

    /// Writes `chunk` from its own buffer, or stages its bytes: staged too
    /// when the stream cannot spare it (it lends `lend` chunks at once, this
    /// one and any its caller still holds counted), never waited for, so
    /// the sink's writes in flight are never fewer than staging allows.
    fn accept(&mut self, mut chunk: Chunk) -> Result<(), Error> {
        if !self.direct_ok(&chunk) {
            return self.stage_bytes(chunk.bytes(), Dest::Region);
        }
        let Some(w) = self.writes.clone() else {
            return Err(refusal());
        };
        // The chunks of writes completed back to the stream first.
        w.borrow_mut().reap();
        if chunk.stream_lent() >= self.lend {
            return self.stage_bytes(chunk.bytes(), Dest::Region);
        }
        // What is staged first (whole blocks: no padding written).
        self.drain_stage(Dest::Region)?;
        self.failure_of(&w)?;
        self.make_room(&w)?;
        let charge = self.admit_write(&w)?;
        let len = chunk.bytes().len();
        let Some(buf) = chunk.take_buf() else {
            drop(charge);
            return self.stage_bytes(chunk.bytes(), Dest::Region);
        };
        let Some((file, at)) = self.place(Dest::Region) else {
            chunk.restore(buf);
            return Err(refusal());
        };
        let sum = Sum::Due {
            cut: span_cut(self.at, len),
            len,
        };
        w.borrow_mut()
            .submit((file, at), self.at, buf, charge, Some(chunk), sum)?;
        self.at += len as u64;
        self.direct_writes += 1;
        self.failure_of(&w)
    }

    /// Writes made from chunks' own buffers so far.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn direct_writes(&self) -> u64 {
        self.direct_writes
    }

    /// The writes' recorded failure, if any (sticky).
    fn failure_of(&self, w: &Rc<RefCell<Writes<P::Queue>>>) -> Result<(), Error> {
        match &w.borrow().failed {
            Some((e, _)) => Err(e.clone()),
            None => Ok(()),
        }
    }

    /// Collects every write in flight, then the writes' failure if any.
    fn settle_writes(&self) -> Result<(), Error> {
        let Some(w) = &self.writes else {
            return Err(refusal());
        };
        let waited = w.borrow_mut().wait_all();
        self.failure_of(w)?;
        waited.map_err(|raw| io(Op::Write, raw))
    }

    /// How far the writes done reach in the file being written without a
    /// gap (after collecting what has completed).
    fn written(&self) -> u64 {
        self.writes.as_ref().map_or(0, |w| {
            let mut ws = w.borrow_mut();
            ws.reap();
            ws.done_to
        })
    }

    /// Whether a write (or a wait for one) failed.
    fn writes_failed(&self) -> bool {
        self.writes
            .as_ref()
            .is_some_and(|w| w.borrow().failed.is_some())
    }

    /// Where a failure leaves the file being written: every write in
    /// flight collected (best effort), how far the writes done reach.
    fn failed_at(&self) -> u64 {
        self.writes.as_ref().map_or(0, |w| {
            let mut ws = w.borrow_mut();
            let _waited = ws.wait_all();
            ws.done_to
        })
    }

    /// Starts a file: its writes done counted from 0 (none in flight).
    fn start_file(&mut self) {
        // Only after a file's last stage was written (or before the
        // first): its parts were reset with it.
        debug_assert_eq!(self.fill, 0, "a file started with bytes staged");
        if let Some(w) = &self.writes {
            let mut ws = w.borrow_mut();
            ws.done_to = 0;
            ws.spans = Spans::default();
        }
        self.fill = 0;
        self.at = 0;
    }

    /// Writes what the staging buffer holds, its last block padded with
    /// zeros.
    fn drain_stage(&mut self, dest: Dest) -> Result<(), Error> {
        if self.fill == 0 {
            return Ok(());
        }
        let block = self.block as usize;
        let len = self.fill.div_ceil(block) * block;
        if let Some(b) = self.stage.as_mut() {
            zero_tail(&mut b.as_mut_capacity()[self.fill..len]);
        }
        self.write_stage(len, self.fill, dest)?;
        self.fill = 0;
        Ok(())
    }

    /// Copies `bytes` into the staging buffer, writing it whenever full.
    /// A data file's bytes are summed into the stage's parts from `bytes`
    /// themselves, a slice at a time just before its copy (so the copy
    /// reads it from cache), never from the copy (D-180).
    fn stage_bytes(&mut self, mut bytes: &[u8], dest: Dest) -> Result<(), Error> {
        /// Summed and copied a slice at a time: small enough to stay in
        /// a core's L1 and L2 between the two.
        const SLICE: usize = 32 << 10;
        while !bytes.is_empty() {
            if self.fill == 0 {
                // A new stage: its length, within one stripe, and where the
                // span it starts in ends.
                self.limit = self.next_len();
                if dest == Dest::Region {
                    self.limit = self.limit.min(self.room(self.at));
                }
                if self.limit == 0 {
                    return Err(refusal());
                }
                self.stage_cut = span_cut(self.at, self.limit);
            }
            let Some(b) = self.stage.as_mut() else {
                return Err(not_written(
                    NotWrittenCause::PoolExhausted,
                    ErrorContext::default(),
                ));
            };
            let n = bytes.len().min(self.limit - self.fill).min(SLICE);
            let src = &bytes[..n];
            if dest == Dest::Region {
                let (h, t) = src.split_at(self.stage_cut.saturating_sub(self.fill).min(n));
                self.stage_head = crc32c_append(self.stage_head, h);
                self.stage_tail = crc32c_append(self.stage_tail, t);
            }
            b.as_mut_capacity()[self.fill..self.fill + n].copy_from_slice(src);
            self.fill += n;
            bytes = &bytes[n..];
            if self.fill == self.limit {
                self.write_stage(self.limit, self.limit, dest)?;
                self.fill = 0;
            }
        }
        Ok(())
    }

    /// Cuts `file` to `len`, then flushes it (data and size).
    fn settle_file(&self, file: &P::File, len: u64) -> Result<(), Error> {
        self.platform
            .set_len(file, len)
            .map_err(|raw| io(Op::Allocate, raw))?;
        self.platform
            .flush_all(file)
            .map_err(|raw| io(Op::FlushAll, raw))
    }

    /// Syncs the directory: the files' names durable.
    fn sync_dir(&self) -> Result<(), Error> {
        self.platform
            .sync_dir(&self.dir)
            .map_err(|raw| io(Op::SyncDir, raw))
    }

    fn begin_run(&mut self, header: &ExportHeader) -> Result<(), Error> {
        // The export's call when bound to one (its failures are then the
        // export's from here on).
        self.call = call::current();
        if let Some(c) = &self.call {
            self.id = c.sink_bound();
        }
        let block = header.block_size;
        if !block.is_power_of_two() || !(512..=1 << 16).contains(&block) {
            return Err(refusal());
        }
        if header.region_count > crate::v2::MAX_REGION_CAPACITY {
            return Err(refusal());
        }
        // `regions.info` now, empty, exclusively: the sink's device group
        // is the one this file is on.
        let name = file_name(REGIONS_INFO)?;
        let info = self
            .platform
            .create_file(&self.dir, &name)
            .map_err(|raw| io(Op::Create, raw))?;
        let free = self
            .platform
            .free_space(&self.dir)
            .map_err(|raw| io(Op::Open, raw))?;
        // Short of the device's free space: the default tag's, as a copy's
        // or a provisioning's target reports running out (`Caller(0)`).
        if free < header.total {
            return Err(Error::NoSpace {
                tag: ReserveTag::Caller(0),
                ctx: ErrorContext::default(),
            });
        }
        let ev = self
            .platform
            .probe(&self.dir, &info)
            .map_err(|raw| io(Op::Probe, raw))?;
        let fs_block = 1u64 << crate::layout::choose_log2_block(&ev, None);
        self.block = fs_block.max(block);
        let qos = crate::store::join_group(&self.platform, &ev, &self.opts.store, self.block);
        let clock = self.platform.clock();
        // The export's record for this group when bound to one, else a
        // call of its own.
        self.pace = match &self.call {
            Some(c) => c.pace_for(&qos, &clock),
            None => Some(Pace::new(&qos, clock)),
        };
        let piece = self.pace.as_ref().map_or(UNPACED_PIECE, Pace::piece);
        // At most a span (D-180), so a write crosses at most one span's
        // end (a block is at most 64 KiB, so it still fits).
        self.base = (piece as u64).max(self.block).next_power_of_two().min(SPAN) as usize;
        // Writes past the valid data length are performed one at a time
        // there, whatever is in flight (D-211).
        let in_turn = matches!(ev.fs.kind, FsKind::Ntfs | FsKind::Refs);
        // Striped, its files' writes overlap instead (D-217), and a write
        // stays in one stripe.
        self.gathers = in_turn && self.opts.lanes == 0;
        if self.opts.lanes > 0 {
            self.base = self.base.min(1 << exportlanes::STRIPE_LOG2);
        }
        self.piece = if self.gathers {
            SPAN as usize
        } else {
            self.base
        };
        let align = [
            4096,
            ev.fs.dio_mem_align as usize,
            ev.device.logical_block as usize,
        ]
        .into_iter()
        .max()
        .unwrap_or(4096)
        .next_power_of_two();
        self.align = align;
        self.lend = header.lend;
        // Gathered, one stage is written while the next fills (D-211).
        let stages = if self.gathers { 2 } else { DEPTH };
        let pool = BufPool::new(&PoolConfig::uniform(
            align.min(self.piece),
            self.piece,
            self.piece,
            stages as u32,
        ))
        .map_err(|_| not_written(NotWrittenCause::PoolExhausted, ErrorContext::default()))?;
        // One buffer to fill and the others for the writes in flight: the
        // lane never holds more than it has rows.
        let mut free = Vec::with_capacity(stages);
        for _ in 0..stages {
            free.push(pool.take(self.piece).map_err(|_| {
                not_written(NotWrittenCause::PoolExhausted, ErrorContext::default())
            })?);
        }
        self.stage = free.pop();
        self.pool = Some(pool);
        let queue = self
            .platform
            .queue(
                // Several writes in flight before a wait (the Linux
                // backend otherwise performs each inside `submit`); on a
                // RAM-backed target on the platform's worker threads
                // (D-178: a write there completes inside its submit, so
                // its copy then leaves the export's thread, which reads
                // meanwhile).
                QueueConfig::default()
                    .with_depth(DEPTH as u32)
                    .with_parallel(true)
                    .with_pool_threads(self.opts.store.submit_pool_threads)
                    // Striped where a write past a file's valid data
                    // blocks inside its submit: on the worker threads, one
                    // on each file.
                    .with_owner(if in_turn && self.opts.lanes > 0 {
                        Owner::Pool
                    } else {
                        crate::submitter::bulk_owner(&ev)
                    }),
            )
            .map_err(|raw| io(Op::Queue, raw))?;
        let writes = Rc::new(RefCell::new(Writes::new(queue, free)));
        if let Some(p) = &self.pace {
            let part: Rc<dyn Collect> = writes.clone();
            let weak: Weak<dyn Collect> = Rc::downgrade(&part);
            self.registered = Some(p.register(weak));
        }
        self.writes = Some(writes);
        self.info = Some(info);
        self.header = Some(header.clone());
        if self.opts.lanes > 0 {
            self.make_lanes()?;
        }
        Ok(())
    }

    /// Makes the lanes' files, each with its head written (flushed with the
    /// first regions, before anything counts on them).
    fn make_lanes(&mut self) -> Result<(), Error> {
        let mut id = crate::store::random_uuid();
        if id == [0; 16] {
            id[0] = 1;
        }
        let shape = Shape {
            id,
            count: u16::try_from(self.opts.lanes).map_err(|_| refusal())?,
            stripe_log2: exportlanes::STRIPE_LOG2,
            align_log2: self.block.trailing_zeros() as u8,
        };
        let log2 = self.header.as_ref().map_or(0, |h| h.block_size);
        shape
            .check(log2.trailing_zeros() as u8)
            .map_err(|_| refusal())?;
        self.lanes = Some(Lanes {
            files: Vec::with_capacity(self.opts.lanes),
            dirty: vec![true; self.opts.lanes],
            cursor: Cursor::new(shape),
            region: None,
        });
        for (i, lane) in (0..shape.count).enumerate() {
            let file = self
                .platform
                .create_file(&self.dir, &file_name(&lane_name(i))?)
                .map_err(|raw| io(Op::Create, raw))?;
            self.platform
                .allocate(&file, LANE_HEAD as u64)
                .map_err(|raw| io(Op::Allocate, raw))?;
            if let Some(l) = &mut self.lanes {
                l.files.push(file);
            }
            self.start_file();
            self.stage_bytes(&exportlanes::encode_head(&shape, lane), Dest::Head(i))?;
            self.drain_stage(Dest::Head(i))?;
            self.settle_writes()?;
        }
        Ok(())
    }

    /// Places a region of `len` bytes on the lanes, its room allocated in
    /// each that gets a stripe of it.
    fn place_region(&mut self, len: u64) -> Result<(), Error> {
        let Some(l) = &mut self.lanes else {
            return Err(refusal());
        };
        let before = l.cursor;
        l.region = Some(l.cursor.place(len).map_err(|_| refusal())?);
        let ends = l.cursor.ends().iter().zip(before.ends());
        for (i, (&end, _)) in ends.enumerate().filter(|(_, (a, b))| a != b) {
            l.dirty[i] = true;
            self.platform
                .allocate(&l.files[i], LANE_HEAD as u64 + end)
                .map_err(|raw| io(Op::Allocate, raw))?;
        }
        Ok(())
    }

    /// Cuts each lane to its length, for the flush that follows (what it
    /// allocated already ends there; one made longer by its file system is
    /// refused by the import).
    fn cut_lanes(&mut self) -> Result<(), Error> {
        let Some(l) = &mut self.lanes else {
            return Ok(());
        };
        for (i, &end) in l.cursor.ends().iter().enumerate() {
            l.dirty[i] = true;
            self.platform
                .set_len(&l.files[i], LANE_HEAD as u64 + end)
                .map_err(|raw| io(Op::Allocate, raw))?;
        }
        Ok(())
    }

    fn region_run(&mut self, info: &RegionInfo) -> Result<(), Error> {
        let Some(header) = self.header.as_ref() else {
            return Err(refusal());
        };
        let Some(charged) = self.admits(info, header) else {
            return Err(refusal());
        };
        let Some(record) = info.to_record() else {
            return Err(refusal());
        };
        if self.lanes.is_some() {
            self.place_region(info.stream_len())?;
            self.charged = charged;
            self.cur = Some(record);
            self.start_file();
            return Ok(());
        }
        let name = file_name(&data_name(self.index))?;
        let file = self
            .platform
            .create_file(&self.dir, &name)
            .map_err(|raw| io(Op::Create, raw))?;
        // Its blocks allocated before its writes (D-171), so a device
        // without the room fails here, before any byte is written: on ext4
        // a direct write that extends a file is serialised, so allocation
        // lets the writes in flight overlap (measured: 40% of G21's
        // baseline without it, about 80% with it). On NTFS it does not:
        // allocation moves the end of file but not the valid data length
        // (`SetFileValidData` is never called: it needs a privilege and
        // exposes stale clusters), and each overlapped write past it still
        // blocks inside `WriteFile` before it returns pending. The file is
        // cut to the region's length at its end.
        let len = info.stream_len().div_ceil(self.block) * self.block;
        if len > 0 {
            self.platform
                .allocate(&file, len)
                .map_err(|raw| io(Op::Allocate, raw))?;
        }
        self.charged = charged;
        self.file = Some(file);
        self.cur = Some(record);
        self.start_file();
        Ok(())
    }

    fn end_run(&mut self, declared: u64) -> Result<(), Error> {
        self.drain_stage(Dest::Region)?;
        self.settle_writes()?;
        // Every write done and joined: the spans must cover the region's
        // bytes exactly.
        let (spans, joined) = match &self.writes {
            Some(w) => w.borrow_mut().spans.finish(),
            None => return Err(refusal()),
        };
        if joined != declared {
            return Err(not_written(
                NotWrittenCause::Interrupted,
                ErrorContext::default(),
            ));
        }
        let file = self.file.take();
        let Some(record) = self.cur.take() else {
            return Err(refusal());
        };
        match (&file, &self.lanes) {
            (Some(f), None) => self
                .platform
                .set_len(f, declared)
                .map_err(|raw| io(Op::Allocate, raw))?,
            (None, Some(_)) => {}
            _ => return Err(refusal()),
        }
        self.done.push((record, spans));
        self.index += 1;
        // Its flush waits for a batch (D-190).
        let at = self.call.as_ref().map(|c| c.current_region());
        self.unsynced.push((file, at));
        let batch = match self.opts.sync_batch {
            0 => SYNC_BATCH,
            n => n.min(MAX_SYNC_BATCH),
        };
        if self.unsynced.len() >= batch {
            self.sync_regions()?;
        }
        Ok(())
    }

    /// Flushes every region file waiting for its sync (striped: every lane
    /// written since its last flush), then the directory (their names
    /// durable too), and tells the export's call every region ended so far
    /// is written: a region counts as exported only then.
    fn sync_regions(&mut self) -> Result<(), Error> {
        let lanes = self
            .lanes
            .as_ref()
            .is_some_and(|l| l.dirty.iter().any(|&d| d));
        if self.unsynced.is_empty() && !lanes {
            return Ok(());
        }
        for (f, _) in &self.unsynced {
            if let Some(f) = f {
                self.platform
                    .flush_all(f)
                    .map_err(|raw| io(Op::FlushAll, raw))?;
            }
        }
        if let Some(l) = &mut self.lanes {
            for (f, dirty) in l.files.iter().zip(&mut l.dirty) {
                if *dirty {
                    self.platform
                        .flush_all(f)
                        .map_err(|raw| io(Op::FlushAll, raw))?;
                    *dirty = false;
                }
            }
        }
        self.sync_dir()?;
        for (_, at) in self.unsynced.drain(..) {
            if let (Some(c), Some(at)) = (&self.call, at) {
                c.region_ended_at(self.id, at);
            }
        }
        Ok(())
    }

    fn finish_run(&mut self) -> Result<(), Error> {
        let Some(header) = self.header.clone() else {
            return Err(refusal());
        };
        if self.index != header.region_count || self.charged > header.total {
            return Err(refusal());
        }
        // Every data file and its name durable before `regions.info` is
        // written: a `regions.info` that decodes never names a region that
        // is not whole.
        self.cut_lanes()?;
        self.sync_regions()?;
        let facts = &header.facts;
        let omitted: Vec<u64> = facts.omitted.iter().map(|id| id.get()).collect();
        let mut verified = Vec::with_capacity(facts.verified_up_to.len());
        for v in &facts.verified_up_to {
            verified.push((RegionName::new(&v.name).map_err(|_| refusal())?, v.len));
        }
        verified.sort_by_key(|(n, _)| n.as_padded());
        let mut omitted_sorted = omitted;
        omitted_sorted.sort_unstable();
        let regions: Vec<exportinfo::RegionItem<'_>> =
            self.done.iter().map(|(r, s)| (*r, s.as_slice())).collect();
        let h = InfoHeader {
            writable: header.writable,
            block_log2: header.block_size.trailing_zeros() as u8,
            region_count: header.region_count,
            lend: u32::try_from(header.lend).unwrap_or(u32::MAX),
            total: header.total,
            omitted_count: 0,
            lost_count: 0,
            stale_count: 0,
            verified_count: 0,
        };
        let len = exportinfo::encoded_len(
            omitted_sorted.len(),
            facts.lost_pages.len(),
            facts.stale_pages.len(),
            verified.len(),
            &regions,
        )
        .ok_or_else(refusal)?;
        let lanes = self.lanes.as_ref().map(|l| l.cursor.lanes());
        let mut bytes = vec![0u8; len + lanes.as_ref().map_or(0, exportlanes::Lanes::section_len)];
        let n = match &lanes {
            Some(l) => exportinfo::encode_lanes(
                &h,
                l,
                &omitted_sorted,
                &facts.lost_pages,
                &facts.stale_pages,
                &verified,
                &regions,
                &mut bytes,
            ),
            None => exportinfo::encode(
                &h,
                &omitted_sorted,
                &facts.lost_pages,
                &facts.stale_pages,
                &verified,
                &regions,
                &mut bytes,
            ),
        }
        .map_err(|_| refusal())?;
        drop(regions);
        self.start_file();
        self.stage_bytes(&bytes[..n], Dest::Info)?;
        self.drain_stage(Dest::Info)?;
        self.settle_writes()?;
        let Some(info) = self.info.take() else {
            return Err(refusal());
        };
        self.settle_file(&info, n as u64)?;
        self.sync_dir()
    }
}

impl<P: Platform> Drop for FileSink<P> {
    /// Collects every write still in flight before the files they write
    /// and their buffers' pool go (best effort: a failed wait leaves them
    /// with the queue, which keeps their buffers).
    fn drop(&mut self) {
        if let Some(w) = &self.writes {
            if let Ok(mut ws) = w.try_borrow_mut() {
                let _waited = ws.wait_all();
            }
        }
    }
}

impl<P: Platform> ExportSink for FileSink<P> {
    fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
        if self.state != State::Fresh {
            return Err(self.refuse(0));
        }
        match self.begin_run(header) {
            Ok(()) => {
                self.state = State::Begun;
                Ok(())
            }
            Err(e) => Err(self.fail(e, 0)),
        }
    }

    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
        if !matches!(self.state, State::Begun | State::Ended) {
            return Err(self.refuse(0));
        }
        match self.region_run(info) {
            Ok(()) => {
                self.state = State::InRegion {
                    declared: info.stream_len(),
                    written: 0,
                };
                Ok(())
            }
            Err(e) => Err(self.fail(e, 0)),
        }
    }

    fn data(&mut self, chunk: crate::stream::Chunk) -> Result<(), SinkError> {
        let State::InRegion { declared, written } = self.state else {
            return Err(self.refuse(0));
        };
        let n = chunk.bytes().len() as u64;
        // At the region's next byte, within its declared length.
        if chunk.offset() != written || n > declared - written {
            return Err(self.refuse(written));
        }
        let staged = self.accept(chunk);
        match staged {
            Ok(()) => {
                // Its writes done without a gap (the bytes staged or in
                // flight count none).
                if let Some(c) = &self.call {
                    c.wrote(self.id, self.written().min(declared));
                }
                self.state = State::InRegion {
                    declared,
                    written: written + n,
                };
                Ok(())
            }
            // The failed write's start: every write before it done.
            Err(e) => {
                let at = self.failed_at();
                if let Some(c) = &self.call {
                    c.wrote(self.id, at.min(declared));
                }
                Err(self.fail(e, at))
            }
        }
    }

    /// Waits until a write from a chunk's own buffer completes (one of the
    /// stream's buffers back to it): the export calls this when its stream
    /// needs a buffer and every one is lent.
    fn settle(&mut self) -> Result<(), SinkError> {
        let State::InRegion { declared, .. } = self.state else {
            return Ok(());
        };
        let Some(w) = self.writes.clone() else {
            return Ok(());
        };
        let before = w.borrow().chunks();
        let mut waited = Ok(());
        while before > 0 && waited.is_ok() {
            let mut ws = w.borrow_mut();
            ws.reap();
            if ws.chunks() < before {
                break;
            }
            match ws.wait_one() {
                Ok(true) => {}
                Ok(false) => break,
                Err(raw) => {
                    waited = Err(io(Op::Write, raw));
                    break;
                }
            }
        }
        match waited.and_then(|()| self.failure_of(&w)) {
            Ok(()) => Ok(()),
            Err(e) => {
                let at = self.failed_at();
                if let Some(c) = &self.call {
                    c.wrote(self.id, at.min(declared));
                }
                Err(self.fail(e, at))
            }
        }
    }

    fn end_region(&mut self) -> Result<(), SinkError> {
        let State::InRegion { declared, written } = self.state else {
            return Err(self.refuse(0));
        };
        if written != declared {
            return Err(self.refuse(written));
        }
        // Where its writes done reach now: a failure from here that is not
        // a write's (the last piece's admission, the file's cut, flush or
        // its directory's sync) is reported there, never past it (StoreSink
        // reports such a failure the same way, D-170).
        let before = self.written().min(declared);
        match self.end_run(declared) {
            // Written whole; counted ended by the call once its file is
            // synced (D-190).
            Ok(()) => {
                self.state = State::Ended;
                if let Some(c) = &self.call {
                    c.region_written(self.id);
                }
                Ok(())
            }
            Err(e) => {
                // A write that failed: where it began, every write before
                // it done.
                let at = if self.writes_failed() {
                    self.failed_at().min(declared)
                } else {
                    before
                };
                if let Some(c) = &self.call {
                    c.wrote(self.id, at);
                }
                Err(self.fail(e, at))
            }
        }
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        if !matches!(self.state, State::Begun | State::Ended) {
            return Err(self.refuse(0));
        }
        match self.finish_run() {
            Ok(()) => {
                self.state = State::Finished;
                if let Some(c) = &self.call {
                    c.sink_finished();
                }
                Ok(())
            }
            Err(e) => Err(self.fail(e, 0)),
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

    use std::path::Path;
    use std::sync::Arc;

    use store_io_format::meta::FillPattern;
    use store_io_platform::FileMode;
    use store_io_sim::world::TraceEvent;
    use store_io_sim::{SimConfig, SimPlatform};

    use super::*;
    use crate::Store;
    use crate::export::VolumeFacts;

    /// What a test region is: a page region of its bytes, an append
    /// region's durable prefix of them (exported padded to whole blocks),
    /// or a slot's committed object.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Kind {
        Page,
        Append,
        Slot,
    }

    /// A store of `regions` (each of `len` patterned bytes, of its kind) on
    /// the simulator's chunk of 128 KiB.
    fn zero_copy_store(
        seed: u64,
        regions: &[(u64, Kind)],
    ) -> (SimPlatform, Store<SimPlatform>, Vec<Vec<u8>>) {
        let p = SimPlatform::new(SimConfig::volatile(seed));
        let o = StoreOptions::default()
            .with_queues(2)
            .with_buffers_per_class(64)
            .with_max_io(1 << 17);
        let s = Store::create(p.clone(), Path::new("/db"), o).unwrap();
        let mut datas = Vec::new();
        for (i, &(len, kind)) in regions.iter().enumerate() {
            let data: Vec<u8> = (0..len)
                .map(|j| (j as u8) ^ (j >> 9) as u8 ^ (i as u8).wrapping_mul(37))
                .collect();
            if kind == Kind::Slot {
                let _d = s
                    .provision_slot(&format!("s{i}"))
                    .unwrap()
                    .commit(&data)
                    .unwrap();
            } else if kind == Kind::Append {
                let r = s
                    .provision_append_region(
                        &format!("a{i}"),
                        len.next_multiple_of(4096) + (1 << 20),
                    )
                    .unwrap();
                let t = r.append(&data).unwrap();
                let _d = r.sync_through(&t).unwrap();
            } else {
                let r = s.provision_page_region(&format!("p{i}"), len).unwrap();
                let _d = r.write_durable(r.pos(0).unwrap(), &data).unwrap();
            }
            datas.push(data);
        }
        drop(p.open_dir(Path::new("/out"), true).unwrap());
        (p, s, datas)
    }

    /// Exports `s` into a new sink with the stream `depth` (`None`: the
    /// default), and checks each region's data file holds its bytes (an
    /// append region's then zeros to its last block): the report, and the
    /// writes made from chunks' own buffers.
    fn export_checked(
        p: &SimPlatform,
        s: &Store<SimPlatform>,
        datas: &[Vec<u8>],
        depth: Option<usize>,
    ) -> (crate::export::ExportReport, u64) {
        let mut sink =
            FileSink::create(p.clone(), Path::new("/out"), FileSinkOptions::default()).unwrap();
        let o = crate::export::ExportOptions {
            depth,
            ..crate::export::ExportOptions::default()
        };
        let report = s.export_with(&mut sink, o).unwrap();
        let direct = sink.direct_writes();
        drop(sink);
        for (i, data) in datas.iter().enumerate() {
            let got = p
                .with_world(|w| {
                    w.media_of(&std::path::PathBuf::from("/out"), &data_name(i as u32))
                        .map(<[u8]>::to_vec)
                })
                .unwrap();
            let whole = got.len() >= data.len()
                && got[..data.len()] == data[..]
                && got[data.len()..].iter().all(|&b| b == 0)
                && (got.len() as u64).div_ceil(4096) == (data.len() as u64).div_ceil(4096);
            assert!(
                whole,
                "region {i}'s file ({} of {} bytes)",
                got.len(),
                data.len()
            );
        }
        (report, direct)
    }

    /// The stream's whole chunks are written from their own buffers (D-175:
    /// no staging copy), every byte where it belongs.
    #[test]
    fn test_whole_chunks_are_written_from_their_own_buffers() {
        let (p, s, datas) = zero_copy_store(900, &[(1 << 20, Kind::Page), (3 << 17, Kind::Page)]);
        let (report, direct) = export_checked(&p, &s, &datas, None);
        assert!(report.complete);
        // 8 and 3 chunks of 128 KiB: every one from its own buffer.
        assert_eq!(direct, 11);
    }

    /// Bytes that are not whole blocks (a slot's object) are staged
    /// (padded, then the file cut to its length); a region after them is
    /// written from its buffers again. An append region's durable prefix
    /// is exported in whole blocks, so every one of its chunks is.
    #[test]
    fn test_a_slot_s_object_is_staged_and_the_next_region_goes_on_without_copies() {
        let regions = [
            ((1 << 20) + 1000, Kind::Append),
            (1000, Kind::Slot),
            (1 << 19, Kind::Page),
        ];
        let (p, s, datas) = zero_copy_store(901, &regions);
        let (report, direct) = export_checked(&p, &s, &datas, None);
        assert!(report.complete);
        // The append region's 8 chunks of 128 KiB and its last block, the
        // slot's object staged, the page region's 4 chunks.
        assert_eq!(direct, 13);
    }

    /// `/out`'s file system said to be `kind` from now on.
    fn on_fs(p: &SimPlatform, kind: FsKind) {
        let dir = p.open_dir(Path::new("/db"), false).unwrap();
        let name = FileName::new(crate::CONTAINER).unwrap();
        let f = p.open_file(&dir, &name, FileMode::ReadOnly).unwrap();
        let mut ev = p.probe(&dir, &f).unwrap();
        ev.fs.kind = kind;
        p.with_world(|w| w.set_evidence(Some(ev)));
    }

    /// The writes to region `i`'s data file, as (offset, length).
    fn data_writes(p: &SimPlatform, i: u32) -> Vec<(u64, u64)> {
        p.with_world(|w| {
            let f = w
                .file_id(&std::path::PathBuf::from("/out"), &data_name(i))
                .unwrap();
            w.trace()
                .iter()
                .filter_map(|e| match e {
                    TraceEvent::Write {
                        file, offset, len, ..
                    } if *file == f => Some((*offset, *len)),
                    _ => None,
                })
                .collect()
        })
    }

    /// Where a file system performs a fresh file's writes one at a time,
    /// an export beside quiet commits gathers its chunks into writes of a
    /// span, every byte where it belongs and each region's end written at
    /// once (D-211); on another it writes each chunk as it comes.
    #[test]
    fn test_a_quiet_export_gathers_its_writes_on_ntfs_and_refs() {
        let regions = [
            ((2 << 20) + (3 << 17), Kind::Page),
            (1000, Kind::Slot),
            ((1 << 20) + 5000, Kind::Append),
        ];
        const S: u64 = 1 << 20;
        for (i, kind) in [FsKind::Ntfs, FsKind::Refs, FsKind::Ext4]
            .into_iter()
            .enumerate()
        {
            let (p, s, datas) = zero_copy_store(910 + i as u64, &regions);
            on_fs(&p, kind);
            p.with_world(|w| w.advance_clock_ns(6_000_000_000));
            let (report, direct) = export_checked(&p, &s, &datas, None);
            assert!(report.complete);
            let w: Vec<_> = (0..3).map(|i| data_writes(&p, i)).collect();
            if kind == FsKind::Ext4 {
                assert_eq!(direct, 19 + 9, "every whole chunk from its buffer");
                assert!(w[0].iter().all(|&(_, n)| n == 1 << 17), "{w:?}");
            } else {
                assert_eq!(direct, 0, "{kind:?}");
                assert_eq!(w[0], [(0, S), (S, S), (2 * S, 3 << 17)], "{kind:?}");
                assert_eq!(w[1], [(0, 4096)]);
                assert_eq!(w[2], [(0, S), (S, 8192)]);
            }
        }
    }

    /// Gathered writes go out one at a time even where the file system
    /// would take several (reaps held here, so none completes by itself).
    #[test]
    fn test_a_gathered_write_goes_out_alone() {
        let (p, s, log, stream) = by_hand(916);
        on_fs(&p, FsKind::Ntfs);
        p.with_world(|w| w.advance_clock_ns(6_000_000_000));
        let data: Vec<u8> = (0..4u32 << 20).map(|j| (j >> 11) as u8).collect();
        let mut sink = begun_by_hand(&p, stream.lend(), data.len() as u64);
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (out, q) = (Arc::clone(&seen), s.clone());
        p.with_world(|w| {
            w.hold_reaps(64);
            w.set_submit_probe(Some(Arc::new(move || {
                out.lock().unwrap().push(q.qos().in_flight);
            })));
        });
        for (i, part) in data.chunks(1 << 18).enumerate() {
            let c = stream
                .lend_bytes(log.state(), (i << 18) as u64, part)
                .unwrap();
            sink.data(c).unwrap();
        }
        p.with_world(|w| w.set_submit_probe(None));
        sink.end_region().unwrap();
        sink.finish().unwrap();
        assert_eq!(*seen.lock().unwrap(), [1; 4]);
        assert!(out_file(&p) == data);
        let (got, want) = spans_and_file(&p);
        assert_eq!(got.len(), 4);
        assert_eq!(got, want);
    }

    /// Commits that end while a region is exported: its first writes are
    /// the call's pieces, the gathered ones after them start in the middle
    /// of a span and cross its end, and every span matches the file.
    #[test]
    fn test_gathering_that_starts_mid_span_keeps_every_span() {
        let (p, _s, log, stream) = by_hand(917);
        on_fs(&p, FsKind::Ntfs);
        let data: Vec<u8> = (0..(3u32 << 20) + 5000)
            .map(|j| (j % 241) as u8 ^ (j >> 13) as u8)
            .collect();
        let mut sink = begun_by_hand(&p, stream.lend(), data.len() as u64);
        for (i, part) in data.chunks(1 << 18).enumerate() {
            if i == 1 {
                p.with_world(|w| w.advance_clock_ns(6_000_000_000));
            }
            let c = stream
                .lend_bytes(log.state(), (i << 18) as u64, part)
                .unwrap();
            sink.data(c).unwrap();
        }
        sink.end_region().unwrap();
        sink.finish().unwrap();
        const P: u64 = 1 << 18;
        const S: u64 = 1 << 20;
        assert_eq!(
            data_writes(&p, 0),
            [(0, P), (P, S), (P + S, S), (P + 2 * S, S - P + 8192)]
        );
        assert!(out_file(&p) == data);
        let (got, want) = spans_and_file(&p);
        assert_eq!(got.len(), 4);
        assert_eq!(got, want);
    }

    /// Beside active commits the same export's writes are the call's
    /// pieces, none gathered.
    #[test]
    fn test_a_paced_export_gathers_nothing_on_ntfs() {
        let (p, s, datas) = zero_copy_store(913, &[(2 << 20, Kind::Page)]);
        on_fs(&p, FsKind::Ntfs);
        let (report, direct) = export_checked(&p, &s, &datas, None);
        assert!(report.complete);
        assert_eq!(direct, 16);
        assert!(data_writes(&p, 0).iter().all(|&(_, n)| n == 1 << 17));
    }

    /// A gathered write holds no more than the call could have in flight:
    /// with `background_unpaced` 3, three pieces.
    #[test]
    fn test_a_gathered_write_is_at_most_the_call_s_unpaced_pieces() {
        let p = SimPlatform::new(SimConfig::volatile(914));
        let o = StoreOptions::default().with_background_unpaced(3);
        let s = Store::create(p.clone(), Path::new("/db"), o.clone()).unwrap();
        let data = vec![0x5a_u8; 2 << 20];
        let r = s.provision_page_region("p0", 2 << 20).unwrap();
        let _d = r.write_durable(r.pos(0).unwrap(), &data).unwrap();
        drop(p.open_dir(Path::new("/out"), true).unwrap());
        on_fs(&p, FsKind::Ntfs);
        p.with_world(|w| w.advance_clock_ns(6_000_000_000));
        let mut sink = FileSink::create(
            p.clone(),
            Path::new("/out"),
            FileSinkOptions::default().with_store(o),
        )
        .unwrap();
        assert!(s.export(&mut sink).unwrap().complete);
        let three = 3 * (256_u64 << 10);
        assert_eq!(
            data_writes(&p, 0),
            [
                (0, three),
                (three, three),
                (2 * three, (2 << 20) - 2 * three)
            ]
        );
    }

    /// Commits that resume while a gathered write fills: it is written as
    /// it stands before the next chunk goes out from its own buffer, in
    /// order.
    #[test]
    fn test_commits_resuming_end_the_gathering() {
        let (p, s, log, stream) = by_hand(915);
        on_fs(&p, FsKind::Ntfs);
        p.with_world(|w| w.advance_clock_ns(6_000_000_000));
        let data: Vec<u8> = (0..3 << 18)
            .map(|j: u32| (j >> 12) as u8 ^ j as u8)
            .collect();
        let mut sink = begun_by_hand(&p, stream.lend(), data.len() as u64);
        for (i, part) in data.chunks(1 << 18).enumerate() {
            if i == 1 {
                let t = log.append(&[7; 4096]).unwrap();
                let _d = log.sync_through(&t).unwrap();
            }
            let c = stream
                .lend_bytes(log.state(), (i << 18) as u64, part)
                .unwrap();
            sink.data(c).unwrap();
        }
        assert_eq!(sink.direct_writes(), 2);
        sink.end_region().unwrap();
        sink.finish().unwrap();
        const P: u64 = 1 << 18;
        assert_eq!(data_writes(&p, 0), [(0, P), (P, P), (2 * P, P)]);
        let got = p
            .with_world(|w| {
                w.media_of(&std::path::PathBuf::from("/out"), &data_name(0))
                    .map(<[u8]>::to_vec)
            })
            .unwrap();
        assert!(got == data);
        drop((sink, s));
    }

    /// A stream lending one chunk at a time is staged whole (no write may
    /// hold the stream's only buffer); one lending two writes from chunks
    /// (one out at a time, a chunk it cannot spare staged); both complete
    /// and exact.
    #[test]
    fn test_lend_one_stages_everything_and_lend_two_writes_from_chunks() {
        let (p, s, datas) = zero_copy_store(902, &[(1 << 20, Kind::Page)]);
        let (report, direct) = export_checked(&p, &s, &datas, Some(1));
        assert!(report.complete);
        assert_eq!(direct, 0);
        let (p, s, datas) = zero_copy_store(903, &[(1 << 20, Kind::Page)]);
        let (report, direct) = export_checked(&p, &s, &datas, Some(2));
        assert!(report.complete);
        assert!((1..=8).contains(&direct), "{direct}");
    }

    /// A wait failing at any point of an export with writes held in
    /// flight: whatever the export's end, once it and its sink are gone
    /// every background buffer of the source store is back with its pool
    /// (a chunk whose write's buffer stayed with a lost queue is counted
    /// lost to its stream exactly once: a second count would trip the
    /// stream's debug assertion).
    #[test]
    fn test_a_failed_wait_anywhere_leaves_no_background_buffer_held() {
        let mut failed = 0;
        for k in 1..=24 {
            let (p, s, _datas) = zero_copy_store(
                904,
                &[
                    (1 << 20, Kind::Page),
                    (1 << 19, Kind::Append),
                    (1000, Kind::Slot),
                ],
            );
            let mut sink =
                FileSink::create(p.clone(), Path::new("/out"), FileSinkOptions::default()).unwrap();
            p.with_world(|w| {
                w.hold_reaps(1 << 40);
                let next = w.waits() + k;
                w.faults_mut().fail_wait = Some((next, 5));
            });
            failed += u32::from(s.export(&mut sink).is_err());
            drop(sink);
            p.with_world(|w| {
                w.hold_reaps(0);
                w.faults_mut().fail_wait = None;
            });
            for (size, held, _cap) in s.inner.pool.background_holdings() {
                assert_eq!(
                    held, 0,
                    "wait {k}: {held} background buffers of {size} B held"
                );
            }
        }
        assert!(failed > 0, "no wait failed");
    }

    /// A wait failing with writes from chunks in flight (commits quiet,
    /// reaps held): the sink fails; once it drops, its records of those
    /// writes go and the stream counts each chunk no longer lent, once.
    #[test]
    fn test_a_lost_write_s_chunk_is_counted_lost_once_the_sink_drops() {
        let (p, _s, log, stream) = by_hand(908);
        let data = vec![9u8; 3 * 4096];
        let mut sink = begun_by_hand(&p, stream.lend(), data.len() as u64);
        p.with_world(|w| {
            w.advance_clock_ns(10_000_000_000);
            w.hold_reaps(1 << 40);
        });
        for i in 0..3 {
            let at = i * 4096;
            let c = stream
                .lend_bytes(log.state(), at as u64, &data[at..at + 4096])
                .unwrap();
            sink.data(c).unwrap();
        }
        let out = sink.writes.as_ref().unwrap().borrow().chunks();
        assert_eq!(out, 3, "writes from chunks in flight");
        assert_eq!(stream.lent(), 3);
        p.with_world(|w| {
            let next = w.waits() + 1;
            w.faults_mut().fail_wait = Some((next, 5));
        });
        assert!(sink.settle().is_err());
        drop(sink);
        assert_eq!(stream.lent(), 0, "each chunk counted lost");
    }

    /// A store with an append region, an empty `/out`, and an export
    /// stream to lend chunks from by hand (`lend_bytes`).
    fn by_hand(
        seed: u64,
    ) -> (
        SimPlatform,
        Store<SimPlatform>,
        crate::AppendRegion<SimPlatform>,
        crate::stream::ReadStream<SimPlatform>,
    ) {
        let p = SimPlatform::new(SimConfig::volatile(seed));
        let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
        let log = s.provision_append_region("log", 1 << 20).unwrap();
        drop(p.open_dir(Path::new("/out"), true).unwrap());
        let stream = s.export_stream(None, None).unwrap();
        (p, s, log, stream)
    }

    /// A sink begun by hand for one append region whose stream length is
    /// `len` bytes.
    fn begun_by_hand(p: &SimPlatform, lend: usize, len: u64) -> FileSink<SimPlatform> {
        begun_by_hand_with(p, lend, len, FileSinkOptions::default())
    }

    /// [`begun_by_hand`] with the sink's options.
    fn begun_by_hand_with(
        p: &SimPlatform,
        lend: usize,
        len: u64,
        opts: FileSinkOptions,
    ) -> FileSink<SimPlatform> {
        let mut sink = FileSink::create(p.clone(), Path::new("/out"), opts).unwrap();
        let header = ExportHeader {
            region_count: 1,
            block_size: 4096,
            facts: VolumeFacts::default(),
            writable: true,
            lend,
            total: 1 << 30,
        };
        sink.begin(&header).unwrap();
        let info = RegionInfo {
            name: "log".to_owned(),
            kind: RegionKind::Append,
            generation: 1,
            tag: 0,
            cap: None,
            fill: FillPattern::Zeros,
            fill_key: [0; 16],
            block_size: 4096,
            data_size: len.next_multiple_of(4096),
            durable_len: Some(len),
            object_len: None,
            full_copy: false,
            superseded: false,
        };
        sink.region(&info).unwrap();
        sink
    }

    fn out_file(p: &SimPlatform) -> Vec<u8> {
        p.with_world(|w| {
            w.media_of(&std::path::PathBuf::from("/out"), &data_name(0))
                .map(<[u8]>::to_vec)
        })
        .unwrap()
    }

    /// Bytes that are not whole blocks, staged, then a chunk that could be
    /// written from its own buffer: it is staged behind them (the stage
    /// does not end on a block), so the file holds every byte in order.
    #[test]
    fn test_a_whole_chunk_after_a_partial_stage_is_staged_behind_it() {
        let (p, _s, log, stream) = by_hand(905);
        let data: Vec<u8> = (0..5096u32).map(|i| (i % 251) as u8).collect();
        let mut sink = begun_by_hand(&p, stream.lend(), data.len() as u64);
        let first = stream.lend_bytes(log.state(), 0, &data[..1000]).unwrap();
        sink.data(first).unwrap();
        let second = stream.lend_bytes(log.state(), 1000, &data[1000..]).unwrap();
        sink.data(second).unwrap();
        sink.end_region().unwrap();
        sink.finish().unwrap();
        assert_eq!(sink.direct_writes(), 0);
        assert!(out_file(&p) == data);
    }

    /// The record's spans for the one region written by hand, and the
    /// CRC-32C of each 1 MiB of its file, taken here.
    fn spans_and_file(p: &SimPlatform) -> (Vec<u32>, Vec<u32>) {
        let raw = p
            .with_world(|w| {
                w.media_of(&std::path::PathBuf::from("/out"), REGIONS_INFO)
                    .map(<[u8]>::to_vec)
            })
            .unwrap();
        let x = exportinfo::decode(&raw).unwrap();
        let (_, spans) = x.regions().next().unwrap();
        let got: Vec<u32> = (0..spans.len()).filter_map(|k| spans.get(k)).collect();
        let want = out_file(p).chunks(SPAN as usize).map(crc32c).collect();
        (got, want)
    }

    /// Parts join only where they fit (D-180): at the offset joined up to,
    /// a head ending exactly at the open span's end when a tail follows, a
    /// tail within one span. What joins is the CRC of the bytes in order.
    #[test]
    fn test_spans_join_only_parts_that_fit() {
        let data: Vec<u8> = (0..(SPAN as usize) + 3 * 4096)
            .map(|i| (i % 253) as u8)
            .collect();
        let parts = |from: usize, cut: usize, len: usize| Parts {
            cut,
            len,
            head: crc32c(&data[from..from + cut]),
            tail: crc32c(&data[from + cut..from + len]),
        };
        let mut sp = Spans::default();
        assert!(sp.add(0, parts(0, 4096, 4096)));
        // A gap, an overlap.
        assert!(!sp.add(8192, parts(8192, 4096, 4096)));
        assert!(!sp.add(0, parts(0, 4096, 4096)));
        // A head past the open span's end; a head short of it with a tail.
        let room = SPAN as usize - 4096;
        assert!(!sp.add(4096, parts(4096, room + 4096, room + 4096)));
        assert!(!sp.add(4096, parts(4096, 4096, 8192)));
        // A tail longer than a span; a cut past the write.
        let bad = Parts {
            cut: room,
            len: room + SPAN as usize + 1,
            head: 0,
            tail: 0,
        };
        assert!(!sp.add(4096, bad));
        let bad = Parts {
            cut: 8192,
            len: 4096,
            head: 0,
            tail: 0,
        };
        assert!(!sp.add(4096, bad));
        // Nothing joined by a refusal: the span's end, then a tail.
        assert!(sp.add(4096, parts(4096, room, room + 8192)));
        assert!(sp.add(SPAN + 8192, parts(SPAN as usize + 8192, 4096, 4096)));
        let (spans, joined) = sp.finish();
        assert_eq!(joined, data.len() as u64);
        let want: Vec<u32> = data.chunks(SPAN as usize).map(crc32c).collect();
        assert_eq!(spans, want);
        // Ready for the next file.
        assert_eq!(sp.finish(), (Vec::new(), 0));
    }

    /// Writes from chunks' own buffers that cross a span's end (192 KiB
    /// chunks: the 6th and 11th do), their CRCs taken by the queue or, with
    /// digests off, by the sink from the returned buffer: the spans match
    /// the file either way.
    #[test]
    fn test_writes_from_chunks_crossing_spans_are_cut_where_they_end() {
        for (seed, digests) in [(950, true), (951, false)] {
            let (p, _s, log, stream) = by_hand(seed);
            p.with_world(|w| w.set_digests(digests));
            let piece = 192 << 10;
            let data: Vec<u8> = (0..12 * piece).map(|i| (i % 249) as u8).collect();
            let mut sink = begun_by_hand(&p, stream.lend(), data.len() as u64);
            for at in (0..data.len()).step_by(piece) {
                let c = stream
                    .lend_bytes(log.state(), at as u64, &data[at..at + piece])
                    .unwrap();
                sink.data(c).unwrap();
            }
            sink.end_region().unwrap();
            sink.finish().unwrap();
            assert_eq!(sink.direct_writes(), 12);
            assert_eq!(p.with_world(|w| w.digests()) > 0, digests);
            assert!(out_file(&p) == data);
            let (got, want) = spans_and_file(&p);
            assert_eq!(got.len(), 3);
            assert_eq!(got, want);
        }
    }

    /// A stage that starts after a write from a chunk's own buffer (192
    /// KiB) and a few bytes that are not a block: every later byte is
    /// staged, in pieces that start off the pieces' grid, so one crosses
    /// the first span's end and its parts are cut there.
    #[test]
    fn test_a_stage_crossing_a_span_is_cut_where_it_ends() {
        let (p, _s, log, stream) = by_hand(952);
        let data: Vec<u8> = (0..SPAN as usize + 300_000)
            .map(|i| (i % 247) as u8)
            .collect();
        let mut sink = begun_by_hand(&p, stream.lend(), data.len() as u64);
        let mut at = 0;
        for len in [192 << 10, 1000]
            .into_iter()
            .chain(core::iter::repeat(100_000))
        {
            if at == data.len() {
                break;
            }
            let end = (at + len).min(data.len());
            let c = stream
                .lend_bytes(log.state(), at as u64, &data[at..end])
                .unwrap();
            sink.data(c).unwrap();
            at = end;
        }
        sink.end_region().unwrap();
        sink.finish().unwrap();
        assert_eq!(sink.direct_writes(), 1);
        assert!(out_file(&p) == data);
        let (got, want) = spans_and_file(&p);
        assert_eq!(got.len(), 2);
        assert_eq!(got, want);
    }

    /// A sink asked for 4 MiB pieces writes at most a span at once (D-180):
    /// its piece is capped there, so a stage of 3 MiB and more (every byte
    /// staged behind a first one that is not a block) is written in 1 MiB
    /// pieces, each crossing at most one span's end, and every span matches
    /// the file.
    #[test]
    fn test_a_sink_asked_for_larger_pieces_writes_at_most_a_span() {
        for (kind, quiet) in [
            (FsKind::Sim, false),
            (FsKind::Ntfs, false),
            (FsKind::Ntfs, true),
        ] {
            larger_pieces(kind, quiet);
        }
    }

    fn larger_pieces(kind: FsKind, quiet: bool) {
        let (p, _s, log, stream) = by_hand(954);
        on_fs(&p, kind);
        if quiet {
            p.with_world(|w| w.advance_clock_ns(6_000_000_000));
        }
        let mut o = FileSinkOptions::default();
        o.store.max_io = 8 << 20;
        o.store.background_io = 4 << 20;
        let data: Vec<u8> = (0..3 * SPAN as usize + 5000)
            .map(|i| (i % 233) as u8)
            .collect();
        let mut sink = begun_by_hand_with(&p, stream.lend(), data.len() as u64, o);
        assert_eq!(sink.piece as u64, SPAN);
        let mut at = 0;
        for len in core::iter::once(1000).chain(core::iter::repeat(100_000)) {
            if at == data.len() {
                break;
            }
            let end = (at + len).min(data.len());
            let c = stream
                .lend_bytes(log.state(), at as u64, &data[at..end])
                .unwrap();
            sink.data(c).unwrap();
            at = end;
        }
        sink.end_region().unwrap();
        sink.finish().unwrap();
        assert_eq!(sink.direct_writes(), 0);
        assert!(out_file(&p) == data);
        let (got, want) = spans_and_file(&p);
        assert_eq!(got.len(), 4);
        assert_eq!(got, want);
    }

    /// A staged write that comes back short fails its region, though its
    /// parts (taken from the source bytes) would fit: a file is never
    /// shorter than its writes say.
    #[test]
    fn test_a_short_staged_write_fails_its_region() {
        let (p, _s, log, stream) = by_hand(955);
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let mut sink = begun_by_hand(&p, stream.lend(), data.len() as u64);
        p.with_world(|w| {
            let n = w.writes();
            w.faults_mut().short_write = Some(n + 1);
        });
        let c = stream.lend_bytes(log.state(), 0, &data).unwrap();
        sink.data(c).unwrap();
        assert!(sink.end_region().is_err());
        assert!(sink.finish().is_err());
    }

    /// A due write's parts: from the digest, else from the buffer; a digest
    /// out of a CRC's range falls back to the buffer; neither fails; in a
    /// debug build a digest that disagrees with the buffer fails too.
    #[test]
    fn test_a_due_write_s_parts_come_from_its_digest_or_its_buffer() {
        fn crc(b: &[u8]) -> u64 {
            u64::from(crc32c(b))
        }
        fn wide(b: &[u8]) -> u64 {
            u64::from(crc32c(b)) | (1 << 40)
        }
        fn wrong(b: &[u8]) -> u64 {
            u64::from(crc32c(b) ^ 1)
        }
        let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 4096, 2)).unwrap();
        let mut b = pool.take(4096).unwrap();
        assert!(b.set_len(4096));
        for (i, x) in b.as_mut_slice().iter_mut().enumerate() {
            *x = (i % 199) as u8;
        }
        let want = Parts {
            cut: 1000,
            len: 4096,
            head: crc32c(&b.as_slice()[..1000]),
            tail: crc32c(&b.as_slice()[1000..]),
        };
        let d = |f| Some(Digest::new(f, 1000).apply(b.as_slice()));
        assert_eq!(due_parts(1000, 4096, d(crc), Some(&b)), Some(want));
        assert_eq!(due_parts(1000, 4096, d(crc), None), Some(want));
        assert_eq!(due_parts(1000, 4096, None, Some(&b)), Some(want));
        assert_eq!(due_parts(1000, 4096, d(wide), Some(&b)), Some(want));
        assert_eq!(due_parts(1000, 4096, d(wide), None), None);
        assert_eq!(due_parts(1000, 4096, None, None), None);
        let checked = due_parts(1000, 4096, d(wrong), Some(&b));
        assert_eq!(checked.is_none(), cfg!(debug_assertions));
    }

    /// A region whose writes, all done, do not cover its length in the
    /// spans joined (a write that added nothing) fails at its end instead
    /// of recording spans short of its file.
    #[test]
    fn test_a_region_whose_spans_fall_short_fails_at_its_end() {
        let (p, _s, log, stream) = by_hand(953);
        let data: Vec<u8> = (0..3 * 4096u32).map(|i| (i % 241) as u8).collect();
        let mut sink = begun_by_hand(&p, stream.lend(), data.len() as u64);
        let c = stream.lend_bytes(log.state(), 0, &data).unwrap();
        sink.data(c).unwrap();
        sink.settle_writes().unwrap();
        // What the writes joined, lost.
        sink.writes.as_ref().unwrap().borrow_mut().spans = Spans::default();
        assert!(sink.end_region().is_err());
        assert!(sink.finish().is_err());
    }

    /// `settle` waits until a write from a chunk's own buffer completes:
    /// one of the stream's buffers is back when it returns.
    #[test]
    fn test_settle_waits_for_a_write_from_a_chunk() {
        let (p, _s, log, stream) = by_hand(906);
        let data: Vec<u8> = (0..3 * 4096u32).map(|i| (i % 241) as u8).collect();
        let mut sink = begun_by_hand(&p, stream.lend(), data.len() as u64);
        p.with_world(|w| w.hold_reaps(1 << 40));
        for i in 0..3 {
            let at = i * 4096;
            let c = stream
                .lend_bytes(log.state(), at as u64, &data[at..at + 4096])
                .unwrap();
            sink.data(c).unwrap();
        }
        let chunks = |sink: &FileSink<SimPlatform>| sink.writes.as_ref().unwrap().borrow().chunks();
        let before = chunks(&sink);
        assert!(before >= 1, "writes from chunks in flight");
        sink.settle().unwrap();
        assert!(chunks(&sink) < before, "one back");
        p.with_world(|w| w.hold_reaps(0));
        sink.end_region().unwrap();
        sink.finish().unwrap();
        assert_eq!(sink.direct_writes(), 3);
        assert!(out_file(&p) == data);
    }

    /// With commits quiet and its writes held in flight, the sink never
    /// holds more than `lend - 1` of the stream's buffers in writes from
    /// chunks (one the stream cannot spare is staged): the stream always
    /// has one to lend (a sink holding them all would leave it none, and
    /// the next chunk would be refused), and every byte arrives.
    #[test]
    fn test_a_sink_holds_at_most_lend_minus_one_chunks() {
        let (p, _s, log, stream) = by_hand(907);
        let lend = stream.lend();
        let n = lend + 2;
        let data: Vec<u8> = (0..(n * 4096) as u32).map(|i| (i % 239) as u8).collect();
        let mut sink = begun_by_hand(&p, lend, data.len() as u64);
        // Commits quiet (the provisioning's long past), so the sink's
        // writes are not paced to one piece in flight; reaps held back.
        p.with_world(|w| {
            w.advance_clock_ns(10_000_000_000);
            w.hold_reaps(1 << 40);
        });
        let mut most = 0;
        for i in 0..n {
            let at = i * 4096;
            let c = stream
                .lend_bytes(log.state(), at as u64, &data[at..at + 4096])
                .unwrap();
            sink.data(c).unwrap();
            most = most.max(sink.writes.as_ref().unwrap().borrow().chunks());
        }
        assert_eq!(most, lend - 1, "lend {lend}");
        p.with_world(|w| w.hold_reaps(0));
        sink.end_region().unwrap();
        sink.finish().unwrap();
        // The chunks it could not spare staged, the rest from their buffers.
        assert!(sink.direct_writes() >= (lend - 1) as u64);
        assert!(out_file(&p) == data);
    }

    /// A sink bound to an export's call, begun, in a 1 MiB page region,
    /// with reaps held back so its writes stay in flight until a wait.
    struct InFlight {
        p: SimPlatform,
        _s: Store<SimPlatform>,
        call: Rc<CallState>,
        pace: Pace,
        sink: FileSink<SimPlatform>,
        _bound: call::Bound,
    }

    fn begun_in_flight(seed: u64) -> InFlight {
        let p = SimPlatform::new(SimConfig::volatile(seed));
        let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
        drop(p.open_dir(Path::new("/out"), true).unwrap());
        let pace = s.inner.domain.new_pace();
        let call = CallState::new(Arc::clone(&s.inner.qos), pace.clone());
        let bound = call::bind(&call);
        let mut sink =
            FileSink::create(p.clone(), Path::new("/out"), FileSinkOptions::default()).unwrap();
        let header = ExportHeader {
            region_count: 1,
            block_size: 4096,
            facts: VolumeFacts::default(),
            writable: true,
            lend: 4,
            total: 1 << 30,
        };
        sink.begin(&header).unwrap();
        let info = RegionInfo {
            name: "r".to_owned(),
            kind: RegionKind::Page,
            generation: 1,
            tag: 0,
            cap: None,
            fill: FillPattern::Zeros,
            fill_key: [0; 16],
            block_size: 4096,
            data_size: 1 << 20,
            durable_len: None,
            object_len: None,
            full_copy: false,
            superseded: false,
        };
        sink.region(&info).unwrap();
        p.with_world(|w| w.hold_reaps(1 << 40));
        InFlight {
            p,
            _s: s,
            call,
            pace: pace.unwrap(),
            sink,
            _bound: bound,
        }
    }

    /// Every piece the call may still hold, held here.
    fn hold_the_rest(pace: &Pace) -> Vec<Held> {
        let mut held = Vec::new();
        while let Some(h) = pace.try_charge() {
            held.push(h);
            assert!(held.len() < 1024, "an admission that never refuses");
        }
        held
    }

    /// A wait for the sink's own writes failing inside its admission's
    /// collection is the sink's failure, recorded with its offset, never
    /// taken for another part's.
    #[test]
    fn test_a_failed_wait_inside_an_admission_is_the_sink_s_failure() {
        let mut t = begun_in_flight(3120);
        let piece = t.sink.piece;
        t.sink
            .stage_bytes(&vec![7u8; 2 * piece], Dest::Region)
            .unwrap();
        assert_eq!(t.sink.writes.as_ref().unwrap().borrow().pending.len(), 2);
        let held = hold_the_rest(&t.pace);
        t.p.with_world(|w| {
            let n = w.waits();
            w.faults_mut().fail_wait = Some((n + 1, 5));
        });
        let e = t
            .sink
            .stage_bytes(&vec![7u8; piece], Dest::Region)
            .unwrap_err();
        drop(held);
        assert!(matches!(e, Error::Io { op: Op::Write, .. }), "{e:?}");
        assert!(!t.sink.admit_failed);
        let at = t.sink.failed_at();
        let _shown = t.sink.fail(e, at);
        let f = t.call.failure().expect("recorded as the sink's");
        assert!(matches!(f.error, Error::Io { op: Op::Write, .. }));
        assert_eq!(f.offset, 0);
    }

    /// A write that failed, collected by the admission of the next one:
    /// that failure is returned before anything more is submitted (here the
    /// next submission would be refused with another code).
    #[test]
    fn test_a_write_failure_collected_by_an_admission_is_returned_first() {
        let mut t = begun_in_flight(3122);
        let piece = t.sink.piece;
        t.p.with_world(|w| {
            let n = w.writes();
            w.faults_mut().fail_write = Some(n + 1);
        });
        t.sink
            .stage_bytes(&vec![7u8; 2 * piece], Dest::Region)
            .unwrap();
        let held = hold_the_rest(&t.pace);
        t.p.with_world(|w| {
            let n = w.write_submits();
            w.faults_mut().fail_submit = Some((n + 1, 28));
        });
        let e = t
            .sink
            .stage_bytes(&vec![7u8; piece], Dest::Region)
            .unwrap_err();
        drop(held);
        match e {
            Error::Io {
                op: Op::Write, raw, ..
            } => assert_eq!(raw.code, 5, "{e:?}"),
            _ => panic!("{e:?}"),
        }
        assert_eq!(t.sink.failed_at(), 0);
    }

    /// A failed sink collects its writes in flight at once: it holds no
    /// piece of the target's group afterwards.
    #[test]
    fn test_a_failed_sink_holds_no_piece() {
        let mut t = begun_in_flight(3124);
        let piece = t.sink.piece;
        t.sink
            .stage_bytes(&vec![7u8; 2 * piece], Dest::Region)
            .unwrap();
        assert_eq!(t.pace.held_here(), 2);
        let _shown = t.sink.refuse(0);
        assert_eq!(t.pace.held_here(), 0);
        assert!(t.sink.writes.as_ref().unwrap().borrow().pending.is_empty());
    }

    /// A sink dropped with writes in flight completes them first.
    #[test]
    fn test_a_dropped_sink_completes_its_writes_in_flight() {
        let mut t = begun_in_flight(3126);
        let piece = t.sink.piece;
        t.sink
            .stage_bytes(&vec![7u8; 2 * piece], Dest::Region)
            .unwrap();
        let before = t.p.with_world(|w| w.writes());
        let InFlight { p, sink, .. } = t;
        drop(sink);
        assert_eq!(p.with_world(|w| w.writes()), before + 2);
    }

    /// Three writes in flight, the second failing: the writes done reach
    /// only the first's end and the failure is the second's start, though
    /// the third completed after it (`done_to` never moves past a failure).
    #[test]
    fn test_a_failed_write_stops_the_writes_done_at_its_start() {
        let p = SimPlatform::new(SimConfig::volatile(3110));
        let d = p.open_dir(Path::new("/w"), true).unwrap();
        let f = p.create_file(&d, &FileName::new("f").unwrap()).unwrap();
        let q = p
            .queue(QueueConfig::default().with_depth(DEPTH as u32))
            .unwrap();
        let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 4096, 4)).unwrap();
        let mut w = Writes::new(q, Vec::new());
        p.with_world(|w| {
            let n = w.writes();
            w.faults_mut().fail_write = Some(n + 2);
        });
        for i in 0..3u64 {
            let mut b = pool.take(4096).unwrap();
            assert!(b.set_len(4096));
            w.submit((&f, i * 4096), i * 4096, b, None, None, Sum::None)
                .unwrap();
        }
        w.wait_all().unwrap();
        assert_eq!(w.done_to, 4096);
        assert!(matches!(
            w.failed,
            Some((Error::Io { op: Op::Write, .. }, 4096))
        ));
        // The third write completed: no failure after the first.
        assert!(!w.failed_again);
        assert!(w.pending.is_empty());
        assert_eq!(w.free.len(), 3);
    }

    /// A write that does not start where the writes done reach (a gap)
    /// stops them there, whatever its parts (none here: `Sum::None`); a
    /// write failing after it is counted as a failure after the first.
    #[test]
    fn test_a_write_past_a_gap_stops_the_writes_done() {
        let p = SimPlatform::new(SimConfig::volatile(3112));
        let d = p.open_dir(Path::new("/w"), true).unwrap();
        let f = p.create_file(&d, &FileName::new("f").unwrap()).unwrap();
        let q = p
            .queue(QueueConfig::default().with_depth(DEPTH as u32))
            .unwrap();
        let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 4096, 4)).unwrap();
        let mut w = Writes::new(q, Vec::new());
        p.with_world(|w| {
            let n = w.writes();
            w.faults_mut().fail_write = Some(n + 3);
        });
        for at in [0u64, 8192, 12288] {
            let mut b = pool.take(4096).unwrap();
            assert!(b.set_len(4096));
            w.submit((&f, at), at, b, None, None, Sum::None).unwrap();
        }
        w.wait_all().unwrap();
        assert_eq!(w.done_to, 4096);
        assert!(matches!(
            w.failed,
            Some((
                Error::NotWritten {
                    cause: NotWrittenCause::Interrupted,
                    ..
                },
                8192
            ))
        ));
        assert!(w.failed_again);
    }

    /// An admission that ends without one (here: every piece of the call
    /// held on this thread, which no collector can collect) fails the sink
    /// but is not recorded as the sink's failure: the part whose pieces
    /// they are reports its own, and the export asks it.
    #[test]
    fn test_an_admission_ended_by_another_part_is_not_the_sink_s_failure() {
        let p = SimPlatform::new(SimConfig::volatile(3100));
        let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
        drop(p.open_dir(Path::new("/out"), true).unwrap());
        let pace = s.inner.domain.new_pace();
        let call = CallState::new(Arc::clone(&s.inner.qos), pace.clone());
        let _bound = call::bind(&call);
        let mut sink =
            FileSink::create(p.clone(), Path::new("/out"), FileSinkOptions::default()).unwrap();
        let header = ExportHeader {
            region_count: 1,
            block_size: 4096,
            facts: VolumeFacts::default(),
            writable: true,
            lend: 4,
            total: 1 << 30,
        };
        sink.begin(&header).unwrap();
        let info = RegionInfo {
            name: "r".to_owned(),
            kind: RegionKind::Page,
            generation: 1,
            tag: 0,
            cap: None,
            fill: FillPattern::Zeros,
            fill_key: [0; 16],
            block_size: 4096,
            data_size: 1 << 20,
            durable_len: None,
            object_len: None,
            full_copy: false,
            superseded: false,
        };
        sink.region(&info).unwrap();
        // Every piece the call may hold, held here (another part's).
        let pace = pace.unwrap();
        let mut held = Vec::new();
        while let Some(h) = pace.try_charge() {
            held.push(h);
            assert!(held.len() < 1024, "an admission that never refuses");
        }
        let piece = sink.piece;
        let e = sink
            .stage_bytes(&vec![7u8; piece], Dest::Region)
            .unwrap_err();
        assert!(sink.admit_failed);
        let at = sink.at;
        let _shown = sink.fail(e, at);
        assert_eq!(sink.state, State::Failed);
        assert!(call.failure().is_none(), "recorded as the sink's");
        // A failure of the sink's own is recorded.
        sink.admit_failed = false;
        let _shown = sink.fail(refusal(), 0);
        assert!(call.failure().is_some());
    }

    /// What a wrapper on the export's thread hands its worker.
    enum Hand {
        Begin(ExportHeader),
        Region(RegionInfo),
        Data(crate::stream::Chunk),
        Settle,
        End,
        Finish,
    }

    /// A caller's wrapper that hands every call, each chunk with it, to a
    /// worker thread and returns the worker's answer: a `FileSink` is not
    /// `Send`, so the worker builds its own.
    struct ToWorker {
        tx: std::sync::mpsc::Sender<Hand>,
        rx: std::sync::mpsc::Receiver<Result<(), SinkError>>,
    }

    impl ToWorker {
        fn ask(&mut self, h: Hand) -> Result<(), SinkError> {
            self.tx.send(h).map_err(|_| SinkError::Other(1))?;
            self.rx.recv().map_err(|_| SinkError::Other(2))?
        }
    }

    impl ExportSink for ToWorker {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            self.ask(Hand::Begin(header.clone()))
        }
        fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
            self.ask(Hand::Region(info.clone()))
        }
        fn data(&mut self, chunk: crate::stream::Chunk) -> Result<(), SinkError> {
            self.ask(Hand::Data(chunk))
        }
        fn settle(&mut self) -> Result<(), SinkError> {
            self.ask(Hand::Settle)
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            self.ask(Hand::End)
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.ask(Hand::Finish)
        }
    }

    /// The worker's own `FileSink` beside an export under a commit hold
    /// (row 41): no export call is bound on the worker's thread, so the
    /// sink is paced as a call of its own (its record admits one piece
    /// and refuses a second while the hold keeps the group's commits
    /// active); the export completes and every data file is exact.
    #[test]
    fn test_a_worker_s_own_file_sink_is_paced_as_its_own_call() {
        let (p, s, datas) = zero_copy_store(
            3101,
            &[
                (1 << 20, Kind::Page),
                (3 << 17, Kind::Append),
                (1000, Kind::Slot),
            ],
        );
        let hold = s.commit_hold();
        assert!(s.qos().active);
        let (tx, worker_rx) = std::sync::mpsc::channel::<Hand>();
        let (worker_tx, rx) = std::sync::mpsc::channel();
        let q = p.clone();
        let worker = std::thread::spawn(move || {
            let mut sink =
                FileSink::create(q, Path::new("/out"), FileSinkOptions::default()).unwrap();
            let mut paced = None;
            for h in worker_rx {
                let r = match h {
                    Hand::Begin(header) => {
                        let r = sink.begin(&header);
                        assert!(call::current().is_none(), "a call bound on the worker");
                        assert!(sink.call.is_none(), "the sink found a call");
                        let pace = sink.pace.clone().unwrap();
                        let first = pace.try_charge();
                        let second = pace.try_charge();
                        paced = Some((first.is_some(), second.is_none()));
                        drop((first, second));
                        r
                    }
                    Hand::Region(info) => sink.region(&info),
                    Hand::Data(chunk) => sink.data(chunk),
                    Hand::Settle => sink.settle(),
                    Hand::End => sink.end_region(),
                    Hand::Finish => sink.finish(),
                };
                worker_tx.send(r).unwrap();
            }
            (paced, sink.direct_writes())
        });
        let mut w = ToWorker { tx, rx };
        let report = s.export(&mut w).unwrap();
        assert!(report.complete);
        drop(w);
        let (paced, direct) = worker.join().unwrap();
        assert_eq!(paced, Some((true, true)), "admitted once, then refused");
        assert!(direct > 0, "no write from a chunk's own buffer");
        assert!(s.qos().active);
        drop(hold);
        for (i, data) in datas.iter().enumerate() {
            let got = p
                .with_world(|w| {
                    w.media_of(&std::path::PathBuf::from("/out"), &data_name(i as u32))
                        .map(<[u8]>::to_vec)
                })
                .unwrap();
            assert!(
                got.len() >= data.len()
                    && got[..data.len()] == data[..]
                    && got[data.len()..].iter().all(|&b| b == 0),
                "region {i}'s file ({} of {} bytes)",
                got.len(),
                data.len()
            );
        }
    }
}
