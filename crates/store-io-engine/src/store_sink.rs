//! `StoreSink` (PLANNING R5.6, D-170): an [`ExportSink`] restoring an
//! export straight into a new store, with no files between.
//!
//! **As [`import`](crate::import) builds its store**, and through the same
//! code (`restore.rs`): at [`store_sink`] the target directory
//! made, its copy lock taken, a store already there refused
//! (`AlreadyExists`) and a crashed copy's or import's temporary removed;
//! at `begin` the header checked, the free space against its total
//! (`NoSpace`, nothing written), and the store created under the temporary
//! name, its writes the export's call's; each region admitted as an
//! import admits it ([`RegionInfo::validate`], its name once, the sizes
//! within the header's total, no more than the header counts) and
//! recreated with its attributes, its bytes written once as its
//! provisioning's fill (durable and verified before its header), an append
//! region's pattern past its durable length, a slot by one commit of its
//! object (an empty one included, none for a slot never committed); at
//! `finish`, every region there, the store flushed, closed and renamed into
//! place by a rename that never replaces. **No store is under the target
//! name unless `finish` returned `Ok`** (but see `DurabilityUnknown` from
//! the directory sync after the rename, as an import's).
//!
//! **What it is pushed is checked**, as `FileSink` checks it: the calls in
//! order, each chunk at its region's next byte and within its stream
//! length, each region's length whole at `end_region`, exactly the regions
//! the header counts. Any refusal or failure is sticky: every later call
//! is refused, the new store closed at once (its temporary removed, at once
//! after a `NoSpace`, else by the next copy, import or `StoreSink` into the
//! directory).
//!
//! **Writes** (V6f3), as `FileSink`'s: a region's header blocks (zeros) and
//! its bytes go to the new store's container on a queue of the sink's own,
//! kept in flight together, up to [`DEPTH`](crate::file_sink::DEPTH). A
//! chunk is written from its own buffer, with no copy, under `FileSink`'s
//! conditions (nothing staged before it, or the stage ending on a block;
//! its bytes from its buffer's start, whole blocks of the store, at most
//! the sink's piece, aligned for the store's direct I/O, and the stream
//! able to spare it); anything else is copied into a staging buffer of the
//! sink's own pool. The last block of a region's bytes is padded with its
//! pattern. Each write is admitted by the call's record on the store's
//! device group before it is submitted, its charge held until it
//! completes; the writes in flight are a collector of the call on this
//! thread (R5.4). At `end_region` every write is completed, and they must
//! reach exactly the region's header blocks and its bytes in whole blocks,
//! without a gap; the rest of the data area is then filled with the
//! pattern, made durable and verified before the region's header, as any
//! provisioning (`Pushed::finish_written`). What the sink reports written is
//! how far its writes done reach without a gap.
//!
//! **Failures.** A write that failed after submission poisons the new store
//! (fail-stop, D-071), as a fill write does: only a lone failure for want of
//! space is `NoSpace`, unpoisoned. Before anything drops (the region's
//! holds, the store, its lock), on a failure, a refusal or the sink's drop,
//! every write in flight is collected; one that cannot be (a failed wait,
//! a panic) leaves the store poisoned, so its holds are kept and it never
//! writes its clean-close record. A failure is reported to the export's
//! call with the offset in the region's stream where the failed write
//! began, so the export's report never counts bytes the sink did not
//! write; an admission that ended without one for another part of the
//! call (`NotWritten(Interrupted)`, R5.4) is that part's to report, never
//! the sink's.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::path::Path;
use std::rc::{Rc, Weak};

use store_io_buf::{BufPool, IoBuf, PoolConfig};
use store_io_core::error::{Error, ErrorContext, NotWrittenCause, Op};
use store_io_format::meta::{FillPattern, RegionKind};
use store_io_platform::{Platform, QueueConfig};

use crate::call::{self, CallState};
use crate::export::{ExportHeader, ExportSink, RegionInfo, SinkError};
use crate::file_sink::{DEPTH, Sum, Writes};
use crate::io::not_written;
use crate::pace::{Held, Pace, Registered};
use crate::provision2::Pushed;
use crate::qos::Collect;
use crate::restore::{Restore, check_header, invalid};
use crate::store::{Store, StoreOptions};
use crate::stream::Chunk;
use crate::target::TargetDir;

/// The largest staging write when the store is not paced (`FileSink`'s).
const UNPACED_PIECE: usize = 256 << 10;

/// How a [`StoreSink`] builds its store.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct StoreSinkOptions {
    /// The new store's options (its trust and pacing among them); its
    /// block size and region capacity are the export's.
    pub store: StoreOptions,
}

impl StoreSinkOptions {
    /// Sets [`Self::store`].
    #[must_use]
    pub fn with_store(mut self, store: StoreOptions) -> Self {
        self.store = store;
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

/// The region being restored.
enum Cur<P: Platform>
where
    P::Queue: Send,
{
    /// An append or page region: placed, its bytes written by the sink.
    Area(Box<Pushed<P>>),
    /// A slot: its object, committed at `end_region`.
    Slot(Vec<u8>),
}

/// The sink error a failure shows its caller: the operating system's
/// error when it carries one.
fn shown(e: &Error) -> SinkError {
    match e {
        Error::Io { raw, .. } | Error::DurabilityUnknown { raw: Some(raw), .. } => {
            SinkError::Io(*raw)
        }
        _ => SinkError::Refused,
    }
}

/// A write's submission refused, as a fill write's is: for want of space
/// `NoSpace`, unpoisoned (nothing was written).
fn submit_err(e: Error) -> Error {
    match e {
        Error::Io { raw, .. } => crate::store::space_err(Op::Write, raw, 0),
        e => e,
    }
}

fn io(op: Op, raw: store_io_core::error::OsError) -> Error {
    Error::Io {
        op,
        raw,
        ctx: ErrorContext::default(),
    }
}

/// An export restored into a new store: see the module docs. Not `Send`:
/// it is bound to the export's call on the thread that made it.
pub struct StoreSink<P: Platform + Clone>
where
    P::Queue: Send,
{
    platform: P,
    opts: StoreSinkOptions,
    state: State,
    /// The export's call, found at `begin` (one of the sink's own when
    /// driven by hand), and the sink's id on it.
    call: Option<Rc<CallState>>,
    id: usize,
    /// This thread's ended admissions when the current call into the sink
    /// began (`pace::admissions_ended`), moved past the sink's own
    /// admissions that ended on its own writes' failure.
    mark: u64,
    /// The export's header, as `begin` was given it.
    header: Option<ExportHeader>,
    /// The call's record on the store's device group (none when unpaced).
    pace: Option<Pace>,
    /// Its writes in flight into the store's container, registered as a
    /// collector of the call while the sink lives. Declared before the
    /// region, the store and the lock, and collected (`quiesce`) before
    /// any of them drops.
    writes: Option<Rc<RefCell<Writes<P::Queue>>>>,
    registered: Option<Registered>,
    pool: Option<BufPool>,
    /// The store's block, each write's most bytes (whole blocks: the
    /// pace's piece; each buffer the power of two that holds it), the
    /// store's direct-I/O memory alignment and the chunks the stream lends
    /// at once (the header's `lend`).
    block: u64,
    piece: usize,
    align: usize,
    lend: usize,
    /// Writes made from chunks' own buffers (no copy).
    direct_writes: u64,
    stage: Option<IoBuf>,
    /// Bytes in the staging buffer; where it starts, from the region's
    /// header blocks on (every byte before it submitted); the region's
    /// header blocks' offset in the container; its pattern.
    fill: usize,
    at: u64,
    base: u64,
    pattern: (FillPattern, [u8; 16]),
    /// Dropped in this order: the region's fill (its holds), the store
    /// (its close), then the directory's lock.
    cur: Option<(RegionInfo, Cur<P>)>,
    restore: Option<Restore<P>>,
    target: Option<TargetDir<P>>,
    /// Every region restored, as the export described it (an append
    /// region's `durable_len` is where its restored writer resumes).
    done: Vec<RegionInfo>,
    _thread: PhantomData<*const ()>,
}

impl<P: Platform + Clone> core::fmt::Debug for StoreSink<P>
where
    P::Queue: Send,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StoreSink")
            .field("state", &self.state)
            .field("regions", &self.done.len())
            .finish_non_exhaustive()
    }
}

/// A sink restoring into a new store in `dir` (made if missing), which
/// must hold no store: its copy lock is held from here until the sink
/// drops.
///
/// # Errors
///
/// As `copy_store` for its target directory: `AlreadyExists` if a
/// store is there, `Locked` while another copy, import or sink into it
/// runs, `Io` if it cannot be made or opened.
pub fn store_sink<P: Platform + Clone>(
    platform: P,
    dir: &Path,
    opts: StoreSinkOptions,
) -> Result<StoreSink<P>, Error>
where
    P::Queue: Send,
{
    StoreSink::create(platform, dir, opts)
}

impl<P: Platform + Clone> StoreSink<P>
where
    P::Queue: Send,
{
    /// See [`store_sink`].
    fn create(platform: P, dir: &Path, opts: StoreSinkOptions) -> Result<Self, Error> {
        crate::store::check_options(&opts.store, true)?;
        let target = TargetDir::open(&platform, dir)?;
        Ok(Self {
            platform,
            opts,
            state: State::Fresh,
            call: None,
            id: 0,
            mark: 0,
            header: None,
            pace: None,
            writes: None,
            registered: None,
            pool: None,
            block: 0,
            piece: 0,
            align: 4096,
            lend: 0,
            direct_writes: 0,
            stage: None,
            fill: 0,
            at: 0,
            base: 0,
            pattern: (FillPattern::Zeros, [0; 16]),
            cur: None,
            restore: None,
            target: Some(target),
            done: Vec::new(),
            _thread: PhantomData,
        })
    }

    /// Every region restored so far, as the export described it: an
    /// append region restored opens unpositioned, as any reopened store's,
    /// and its `durable_len` here is the caller's `resume_at`.
    #[must_use]
    pub fn restored(&self) -> &[RegionInfo] {
        &self.done
    }

    /// The export's header as `begin` was given it, once checked (`None`
    /// before, or for a header the sink refused): its
    /// volume facts say what the export left out (omitted entries, lost or
    /// stale table pages, possibly superseded regions), so a restore never
    /// hides a loss.
    #[must_use]
    pub fn header(&self) -> Option<&ExportHeader> {
        self.header.as_ref()
    }

    /// Whether the store was renamed into place (`finish` returned `Ok`).
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.state == State::Finished
    }

    /// Writes made from chunks' own buffers so far.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn direct_writes(&self) -> u64 {
        self.direct_writes
    }

    /// The new store, while it is being built.
    fn store(&self) -> Option<&Store<P>> {
        self.restore.as_ref().map(|r| &r.store)
    }

    /// Collects every write in flight, so nothing it wrote can still land
    /// once the region's holds, the store or its lock are gone, then
    /// returns what they left, mapped as a fill write's result
    /// (`Store::fill_written`): `Ok` when every one was done; else the
    /// store poisoned (`DurabilityUnknown`), unless the only failure was a
    /// write refused for want of space (`NoSpace`). A wait that failed, a
    /// borrow it cannot take (a panic inside the writes) or a panic leaves
    /// the writes' fate unknown: the store poisoned.
    fn quiesce(&mut self) -> Result<(), Error> {
        let Some(w) = self.writes.clone() else {
            return Ok(());
        };
        // (result, abandoned): a write that did not join (a short one, or
        // a gap) has no length that is the one asked.
        let outcome = match w.try_borrow_mut() {
            Ok(mut ws) if !std::thread::panicking() => {
                let waited = ws.wait_all();
                match (&ws.failed, waited) {
                    (None, Ok(())) => None,
                    (_, Err(raw)) => Some((Err(raw), true)),
                    (Some((Error::Io { raw, .. }, _)), Ok(())) => {
                        Some((Err(*raw), ws.failed_again))
                    }
                    (Some(_), Ok(())) => Some((Ok(0), true)),
                }
            }
            _ => Some((Ok(0), true)),
        };
        let Some((result, abandoned)) = outcome else {
            return Ok(());
        };
        match self.store() {
            Some(s) => s.fill_written(result, u64::MAX, abandoned),
            None => Err(invalid()),
        }
    }

    /// Fails the sink (sticky) with `e`, reporting it to the call at
    /// `offset` of the region being exported (a failed write's start, or
    /// the bytes accepted when a call is refused): its writes collected
    /// first (`quiesce`; theirs is then the failure), then the new store
    /// closed unless it is already in place. Returns what its caller is
    /// shown. A failure that came with an ended admission (of any of the
    /// target's admitted writes, since this call into the sink began,
    /// other than the sink's own that ended on its own writes' failure) is
    /// another part's, reported by it, never the sink's.
    fn fail(&mut self, e: Error, offset: u64) -> SinkError {
        // A store already renamed into place stays complete: a later call
        // is refused, and the call told.
        if self.state != State::Finished {
            self.state = State::Failed;
        }
        let e = match self.quiesce() {
            Ok(()) => e,
            Err(q) => q,
        };
        let shown = shown(&e);
        let short = matches!(e, Error::NoSpace { .. });
        // (Ended, a failure `quiesce` found is still collected and mapped
        // as always, the store poisoned unless it was a lone `NoSpace`;
        // the call reports the other part's, its first.)
        let ended = crate::pace::admissions_ended() != self.mark;
        if let Some(c) = &self.call {
            if !ended {
                c.part_failed(e, offset);
            }
        }
        // The queue first (nothing in flight, or the store poisoned), then
        // the region's holds and the store.
        self.registered = None;
        self.writes = None;
        self.cur = None;
        self.restore = None;
        // Its room back, once it is closed (one in place is complete).
        if let (true, State::Failed, Some(target)) = (short, self.state, &self.target) {
            target.abandon(&self.platform);
        }
        shown
    }

    /// Refuses the call (sticky), at `offset` of the region being exported.
    fn refuse(&mut self, offset: u64) -> SinkError {
        self.fail(invalid(), offset)
    }

    fn begin_run(&mut self, header: &ExportHeader) -> Result<(), Error> {
        // The export's call when bound to one (its failures are then the
        // export's from here on), else one of the sink's own.
        let call = match call::current() {
            Some(c) => {
                self.id = c.sink_bound();
                c
            }
            None => CallState::detached(),
        };
        self.call = Some(Rc::clone(&call));
        check_header(header)?;
        self.header = Some(header.clone());
        let Some(target) = self.target.as_ref() else {
            return Err(invalid());
        };
        let restore = Restore::create(&self.platform, target, header, &self.opts.store, &call)?;
        let store = &restore.store;
        let ev = &store.inner.report.evidence;
        let block = header.block_size;
        // The call's record on the store's group (its own when the source
        // is on another): every write admitted by it.
        self.pace = store.inner.domain.pace().cloned();
        let piece = self.pace.as_ref().map_or(UNPACED_PIECE, Pace::piece);
        // Each write at most the pace's piece (never rounded up past it:
        // R5.4's bound), the store's chunk and 1 MiB (its fill's largest
        // piece), in whole blocks; each buffer the power of two that holds
        // it (the pool's classes).
        let most = (store.chunk() as u64).min(1 << 20);
        self.piece = ((piece as u64).min(most) / block * block).max(block) as usize;
        let buf = self.piece.next_power_of_two();
        self.align = [
            4096,
            ev.fs.dio_mem_align as usize,
            ev.device.logical_block as usize,
        ]
        .into_iter()
        .max()
        .unwrap_or(4096)
        .next_power_of_two();
        self.block = block;
        self.lend = header.lend;
        let pool = BufPool::new(&PoolConfig::uniform(
            self.align.min(buf),
            buf,
            buf,
            DEPTH as u32,
        ))
        .map_err(|_| not_written(NotWrittenCause::PoolExhausted, ErrorContext::default()))?;
        // One buffer to fill and the others for the writes in flight.
        let mut free = Vec::with_capacity(DEPTH);
        for _ in 0..DEPTH {
            free.push(pool.take(buf).map_err(|_| {
                not_written(NotWrittenCause::PoolExhausted, ErrorContext::default())
            })?);
        }
        self.stage = free.pop();
        self.pool = Some(pool);
        let queue = self
            .platform
            .queue(
                // Several writes in flight before a wait; on a RAM-backed
                // device on the platform's worker threads (D-178), as
                // `FileSink`'s.
                QueueConfig::default()
                    .with_depth(DEPTH as u32)
                    .with_parallel(true)
                    .with_pool_threads(self.opts.store.submit_pool_threads)
                    .with_owner(crate::submitter::bulk_owner(ev)),
            )
            .map_err(|raw| io(Op::Queue, raw))?;
        let writes = Rc::new(RefCell::new(Writes::new(queue, free)));
        if let Some(p) = &self.pace {
            let part: Rc<dyn Collect> = writes.clone();
            let weak: Weak<dyn Collect> = Rc::downgrade(&part);
            self.registered = Some(p.register(weak));
        }
        self.writes = Some(writes);
        self.restore = Some(restore);
        Ok(())
    }

    fn region_run(&mut self, info: &RegionInfo) -> Result<(), Error> {
        let Some(restore) = self.restore.as_mut() else {
            return Err(invalid());
        };
        restore.admit(info)?;
        let cur = match info.kind {
            RegionKind::Slot => Cur::Slot(Vec::new()),
            _ => {
                let pushed = restore.region(info)?;
                self.base = pushed.base();
                self.pattern = pushed.pattern();
                Cur::Area(Box::new(pushed))
            }
        };
        let area = matches!(cur, Cur::Area(_));
        self.cur = Some((info.clone(), cur));
        if area {
            // Its writes counted from its header blocks, which come first:
            // zeros, so no old header survives.
            debug_assert_eq!(self.fill, 0, "a region started with bytes staged");
            self.fill = 0;
            self.at = 0;
            let Some(w) = &self.writes else {
                return Err(invalid());
            };
            w.borrow_mut().done_to = self.base;
            let zeros = vec![0u8; 2 * self.block as usize];
            self.stage_bytes(&zeros)?;
        }
        Ok(())
    }

    /// Submits the staging buffer's first `len` bytes (whole blocks) at
    /// the region's next offset, admitted by the call's record first; the
    /// write stays in flight (with up to [`DEPTH`] - 1 others) until a
    /// collection completes it, and the next staging buffer is a completed
    /// write's.
    fn write_stage(&mut self, len: usize) -> Result<(), Error> {
        let Some(w) = self.writes.clone() else {
            return Err(invalid());
        };
        self.before_write(&w)?;
        // Admitted first (a refusal keeps the staging buffer).
        let charge = self.admit_write(&w)?;
        let Some(mut buf) = self.stage.take() else {
            return Err(invalid());
        };
        if !buf.set_len(len) {
            self.stage = Some(buf);
            return Err(invalid());
        }
        let Some(store) = self.store() else {
            self.stage = Some(buf);
            return Err(invalid());
        };
        w.borrow_mut()
            .submit(
                &store.inner.file,
                self.base + self.at,
                buf,
                charge,
                None,
                Sum::None,
            )
            .map_err(submit_err)?;
        self.at += len as u64;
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

    /// Before each write: none to a poisoned store (FAIL-01), as a fill
    /// piece is not, and a row of the lane free (collecting the sink's own
    /// writes).
    fn before_write(&self, w: &Rc<RefCell<Writes<P::Queue>>>) -> Result<(), Error> {
        crate::test_hook::step(crate::test_hook::Step::FillPiece);
        if let Some(first) = self.store().and_then(|s| s.inner.domain.poisoned()) {
            return Err(Error::Poisoned { first });
        }
        self.failure_of(w)?;
        loop {
            let mut ws = w.borrow_mut();
            ws.reap();
            if ws.pending.len() < DEPTH {
                break;
            }
            if !ws.wait_one().map_err(|raw| io(Op::Write, raw))? {
                break;
            }
        }
        self.failure_of(w)
    }

    /// Admits one write by the call's record (none when unpaced), with no
    /// borrow of the writes held: its wait collects the call's pieces on
    /// this thread, the sink's own writes among them (R5.4). An admission
    /// that ended because collecting the sink's own writes failed is the
    /// sink's failure (its count of ended admissions moved past it).
    fn admit_write(&mut self, w: &Rc<RefCell<Writes<P::Queue>>>) -> Result<Option<Held>, Error> {
        let charge = match &self.pace {
            Some(p) => match p.admit() {
                Ok(h) => Some(h),
                Err(e) => {
                    if let Err(own) = self.failure_of(w) {
                        self.mark = crate::pace::admissions_ended();
                        return Err(own);
                    }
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

    /// Whether `c` may be written from its own buffer (see the module's
    /// "Writes"). Whether the stream can spare it is [`Self::accept`]'s to
    /// check, after collecting what has completed.
    fn direct_ok(&self, c: &Chunk) -> bool {
        let bytes = c.bytes();
        let (n, block) = (bytes.len(), self.block as usize);
        block > 0
            && self.fill % block == 0
            && c.starts_its_buffer()
            && n > 0
            && n % block == 0
            && n <= self.piece
            && (bytes.as_ptr() as usize) % self.align == 0
    }

    /// Writes `chunk` (a region's next bytes) from its own buffer, or
    /// stages its bytes: staged too when the stream cannot spare it.
    fn accept(&mut self, mut chunk: Chunk) -> Result<(), Error> {
        if !self.direct_ok(&chunk) {
            return self.stage_bytes(chunk.bytes());
        }
        let Some(w) = self.writes.clone() else {
            return Err(invalid());
        };
        // The chunks of writes completed back to the stream first.
        w.borrow_mut().reap();
        if chunk.stream_lent() >= self.lend {
            return self.stage_bytes(chunk.bytes());
        }
        // What is staged first (whole blocks: no padding written).
        self.drain_stage()?;
        self.before_write(&w)?;
        let charge = self.admit_write(&w)?;
        let len = chunk.bytes().len();
        let Some(buf) = chunk.take_buf() else {
            drop(charge);
            return self.stage_bytes(chunk.bytes());
        };
        let Some(store) = self.store() else {
            chunk.restore(buf);
            return Err(invalid());
        };
        w.borrow_mut()
            .submit(
                &store.inner.file,
                self.base + self.at,
                buf,
                charge,
                Some(chunk),
                Sum::None,
            )
            .map_err(submit_err)?;
        self.at += len as u64;
        self.direct_writes += 1;
        self.failure_of(&w)
    }

    /// The writes' recorded failure, if any (sticky).
    fn failure_of(&self, w: &Rc<RefCell<Writes<P::Queue>>>) -> Result<(), Error> {
        match &w.borrow().failed {
            Some((e, _)) => Err(e.clone()),
            None => Ok(()),
        }
    }

    /// Copies `bytes` into the staging buffer, writing it whenever full.
    fn stage_bytes(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        while !bytes.is_empty() {
            let Some(b) = self.stage.as_mut() else {
                return Err(not_written(
                    NotWrittenCause::PoolExhausted,
                    ErrorContext::default(),
                ));
            };
            let n = bytes.len().min(self.piece - self.fill);
            b.as_mut_capacity()[self.fill..self.fill + n].copy_from_slice(&bytes[..n]);
            self.fill += n;
            bytes = &bytes[n..];
            if self.fill == self.piece {
                self.write_stage(self.piece)?;
                self.fill = 0;
            }
        }
        Ok(())
    }

    /// Writes what the staging buffer holds, its last block padded with
    /// the region's pattern (the data area's bytes past the stream's are
    /// the pattern).
    fn drain_stage(&mut self) -> Result<(), Error> {
        if self.fill == 0 {
            return Ok(());
        }
        let block = self.block as usize;
        let len = self.fill.div_ceil(block) * block;
        let index = (self.at + self.fill as u64).saturating_sub(2 * self.block);
        let (fill, key) = self.pattern;
        if let Some(b) = self.stage.as_mut() {
            store_io_format::fill::fill_at(
                fill,
                &key,
                index,
                &mut b.as_mut_capacity()[self.fill..len],
            );
        }
        self.write_stage(len)?;
        self.fill = 0;
        Ok(())
    }

    /// Collects every write in flight, then the writes' failure if any.
    fn settle_writes(&self) -> Result<(), Error> {
        let Some(w) = &self.writes else {
            return Err(invalid());
        };
        let waited = w.borrow_mut().wait_all();
        self.failure_of(w)?;
        waited.map_err(|raw| io(Op::Write, raw))
    }

    /// The offset in the region's stream its writes done reach without a
    /// gap (after collecting what has completed).
    fn written(&self) -> u64 {
        let start = self.base + 2 * self.block;
        match (&self.cur, &self.writes) {
            (Some((_, Cur::Area(_))), Some(w)) => {
                let mut ws = w.borrow_mut();
                ws.reap();
                ws.done_to.saturating_sub(start)
            }
            _ => 0,
        }
    }

    /// Whether a write (or a wait for one) failed.
    fn writes_failed(&self) -> bool {
        self.writes
            .as_ref()
            .is_some_and(|w| w.borrow().failed.is_some())
    }

    /// Where a failure leaves the region being written: every write in
    /// flight collected (best effort), how far the writes done reach.
    fn failed_at(&self) -> u64 {
        if let Some(w) = &self.writes {
            let _waited = w.borrow_mut().wait_all();
        }
        self.written()
    }

    fn end_run(&mut self, declared: u64) -> Result<(), Error> {
        let area = match &self.cur {
            Some((_, Cur::Area(_))) => true,
            Some((_, Cur::Slot(_))) => false,
            None => return Err(invalid()),
        };
        match area {
            true => {
                self.drain_stage()?;
                self.settle_writes()?;
                // Every write done, without a gap: its header blocks and
                // its bytes in whole blocks, exactly.
                let want = 2 * self.block + declared.div_ceil(self.block) * self.block;
                let reached = match &self.writes {
                    Some(w) => {
                        let ws = w.borrow();
                        let clean = ws.pending.is_empty() && ws.wait_failed.is_none();
                        (clean && ws.failed.is_none()).then_some(ws.done_to)
                    }
                    None => None,
                };
                if reached != Some(self.base + want) || self.at != want {
                    return Err(not_written(
                        NotWrittenCause::Interrupted,
                        ErrorContext::default(),
                    ));
                }
                let Some((_, Cur::Area(p))) = self.cur.as_mut() else {
                    return Err(invalid());
                };
                let _live = p.finish_written(want)?;
            }
            false => match (&self.cur, self.restore.as_ref()) {
                (Some((info, Cur::Slot(object))), Some(r)) => r.slot(info, object)?,
                _ => return Err(invalid()),
            },
        }
        if let Some((info, _)) = self.cur.take() {
            self.done.push(info);
        }
        Ok(())
    }

    fn finish_run(&mut self) -> Result<(), Error> {
        // Nothing in flight (every region ended), and the sink's queue
        // gone before the store closes and is renamed: on Windows it holds
        // a handle of its own to the container.
        self.quiesce()?;
        self.registered = None;
        self.writes = None;
        let (Some(restore), Some(target)) = (self.restore.take(), self.target.as_ref()) else {
            return Err(invalid());
        };
        // Closed here, with its clean-close record.
        restore.close()?;
        // Into place: the rename is the restore's commit.
        target.commit(&self.platform)
    }
}

impl<P: Platform + Clone> Drop for StoreSink<P>
where
    P::Queue: Send,
{
    /// Collects every write still in flight before the region's holds,
    /// the store and its lock go: one that failed, or cannot be
    /// collected, leaves the store poisoned (`quiesce`), so the store's
    /// drop writes no clean-close record and keeps the region's holds.
    fn drop(&mut self) {
        let _quiet = self.quiesce();
        self.registered = None;
        self.writes = None;
    }
}

impl<P: Platform + Clone> ExportSink for StoreSink<P>
where
    P::Queue: Send,
{
    fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
        self.mark = crate::pace::admissions_ended();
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
        self.mark = crate::pace::admissions_ended();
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
        self.mark = crate::pace::admissions_ended();
        let State::InRegion { declared, written } = self.state else {
            return Err(self.refuse(0));
        };
        let n = chunk.bytes().len() as u64;
        // At the region's next byte, within its declared length.
        if chunk.offset() != written || n > declared - written {
            return Err(self.refuse(written));
        }
        let slot = match self.cur.as_mut() {
            Some((_, Cur::Slot(object))) => {
                object.extend_from_slice(chunk.bytes());
                true
            }
            _ => false,
        };
        let given = match &self.cur {
            _ if slot => Ok(()),
            Some((_, Cur::Area(_))) => self.accept(chunk),
            _ => Err(invalid()),
        };
        match given {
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
                let at = self.failed_at().min(declared);
                if let Some(c) = &self.call {
                    c.wrote(self.id, at);
                }
                Err(self.fail(e, at))
            }
        }
    }

    /// Waits until a write from a chunk's own buffer completes (one of the
    /// stream's buffers back to it): the export calls this when its stream
    /// needs a buffer and every one is lent.
    fn settle(&mut self) -> Result<(), SinkError> {
        self.mark = crate::pace::admissions_ended();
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
                let at = self.failed_at().min(declared);
                if let Some(c) = &self.call {
                    c.wrote(self.id, at);
                }
                Err(self.fail(e, at))
            }
        }
    }

    fn end_region(&mut self) -> Result<(), SinkError> {
        self.mark = crate::pace::admissions_ended();
        let State::InRegion { declared, written } = self.state else {
            return Err(self.refuse(0));
        };
        if written != declared {
            return Err(self.refuse(written));
        }
        // Where its writes done reach now: a failure from here that is not
        // a write's (the last piece's admission, the rest of the fill, its
        // flush, verification or header) is reported there, never past it.
        let before = self.written().min(declared);
        match self.end_run(declared) {
            Ok(()) => {
                self.state = State::Ended;
                if let Some(c) = &self.call {
                    c.region_ended(self.id);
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
        self.mark = crate::pace::admissions_ended();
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
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::Arc;

    use store_io_sim::{SimConfig, SimPlatform};

    use super::*;
    use crate::Store;
    use crate::export::VolumeFacts;

    /// An admission that ends without one (here: every piece of the call
    /// held on this thread, which no collector can collect) fails the sink
    /// but is not recorded as the sink's failure: the part whose pieces
    /// they are reports its own. A failure of the sink's own, with no
    /// admission ended since the call into the sink began, is recorded.
    #[test]
    fn test_an_admission_ended_by_another_part_is_not_the_sink_s_failure() {
        let p = SimPlatform::new(SimConfig::volatile(5500));
        let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
        let pace = s.inner.domain.new_pace();
        let call = CallState::new(Arc::clone(&s.inner.qos), pace.clone());
        let _bound = call::bind(&call);
        let mut sink =
            StoreSink::create(p.clone(), Path::new("/to"), StoreSinkOptions::default()).unwrap();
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
            data_size: 4 << 20,
            durable_len: None,
            object_len: None,
            full_copy: false,
            superseded: false,
            maybe_older: false,
            next_used: false,
        };
        sink.region(&info).unwrap();
        // Every piece the call may hold, held here (another part's).
        let pace = pace.unwrap();
        let mut held = Vec::new();
        while let Some(h) = pace.try_charge() {
            held.push(h);
            assert!(held.len() < 1024, "an admission that never refuses");
        }
        sink.mark = crate::pace::admissions_ended();
        let e = sink.stage_bytes(&vec![7u8; 2 << 20]).unwrap_err();
        assert_ne!(crate::pace::admissions_ended(), sink.mark);
        let _shown = sink.fail(e, 0);
        assert_eq!(sink.state, State::Failed);
        assert!(call.failure().is_none(), "recorded as the sink's");
        sink.mark = crate::pace::admissions_ended();
        let _shown = sink.fail(invalid(), 0);
        assert!(call.failure().is_some());
        drop(held);
    }

    /// A store of page regions of `lens` patterned bytes each, on the
    /// simulator's chunk of 128 KiB.
    fn pages_store(seed: u64, lens: &[u64]) -> (SimPlatform, Store<SimPlatform>) {
        let p = SimPlatform::new(SimConfig::volatile(seed));
        let o = StoreOptions::default()
            .with_queues(2)
            .with_buffers_per_class(64)
            .with_max_io(1 << 17);
        let s = Store::create(p.clone(), Path::new("/db"), o).unwrap();
        for (i, &len) in lens.iter().enumerate() {
            let data: Vec<u8> = (0..len).map(|j| (j as u8) ^ (j >> 9) as u8).collect();
            let r = s.provision_page_region(&format!("p{i}"), len).unwrap();
            let _d = r.write_durable(r.pos(0).unwrap(), &data).unwrap();
        }
        (p, s)
    }

    /// Exports `s` into a new `StoreSink` with the stream `depth`: the
    /// report, and the writes made from chunks' own buffers.
    fn exported(
        p: &SimPlatform,
        s: &Store<SimPlatform>,
        depth: Option<usize>,
    ) -> (crate::export::ExportReport, u64) {
        let mut sink =
            StoreSink::create(p.clone(), Path::new("/to"), StoreSinkOptions::default()).unwrap();
        let o = crate::export::ExportOptions {
            depth,
            ..crate::export::ExportOptions::default()
        };
        let report = s.export_with(&mut sink, o).unwrap();
        assert!(sink.is_complete());
        (report, sink.direct_writes())
    }

    /// The stream's whole chunks are written into the store from their own
    /// buffers (no staging copy) once each region's header blocks are
    /// written: 8 and 3 chunks of 128 KiB.
    #[test]
    fn test_whole_chunks_are_written_into_the_store_from_their_own_buffers() {
        let (p, s) = pages_store(5600, &[1 << 20, 3 << 17]);
        let (report, direct) = exported(&p, &s, None);
        assert!(report.complete);
        assert_eq!(direct, 11);
    }

    /// A caller's wrapper keeping one chunk back (each forwarded once the
    /// next arrives, the last at its region's end), optionally taking a
    /// commit hold on `hold_on` at its first chunk: the most chunks the
    /// inner sink kept lent after any chunk forwarded.
    struct KeepOne {
        inner: StoreSink<SimPlatform>,
        kept: Option<Chunk>,
        hold_on: Option<Store<SimPlatform>>,
        hold: Option<crate::CommitHold>,
        lend: usize,
        most: usize,
        settles: usize,
    }

    impl KeepOne {
        fn forward(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            self.inner.data(chunk)?;
            let lent = self
                .inner
                .writes
                .as_ref()
                .map_or(0, |w| w.borrow().chunks_lent());
            self.most = self.most.max(lent);
            Ok(())
        }
    }

    impl ExportSink for KeepOne {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            self.lend = header.lend;
            self.inner.begin(header)
        }

        fn region(&mut self, info: &crate::export::RegionInfo) -> Result<(), SinkError> {
            self.inner.region(info)
        }

        fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            if self.hold.is_none() {
                self.hold = self.hold_on.as_ref().map(Store::commit_hold);
            }
            match self.kept.replace(chunk) {
                Some(prev) => self.forward(prev),
                None => Ok(()),
            }
        }

        fn settle(&mut self) -> Result<(), SinkError> {
            self.settles += 1;
            self.inner.settle()
        }

        fn end_region(&mut self) -> Result<(), SinkError> {
            if let Some(last) = self.kept.take() {
                self.forward(last)?;
            }
            self.inner.end_region()
        }

        fn finish(&mut self) -> Result<(), SinkError> {
            self.inner.finish()
        }
    }

    /// A wrapper keeping one chunk back (row 40), the stream's reads and
    /// the sink's writes never completed inline (reaps held back),
    /// unpaced or with a commit hold taken at its first chunk: the export
    /// completes, never asking the wrapper to settle (the stream is never
    /// out of chunks to lend), and the inner sink keeps at most
    /// `lend - 1` less the one kept lent to its writes in flight.
    #[test]
    fn test_a_wrapper_keeping_one_chunk_back_leaves_the_sink_lend_less_two() {
        for hold in [false, true] {
            let (p, s) = pages_store(5603, &[2 << 20, 1 << 20]);
            p.with_world(|w| w.advance_clock_ns(10_000_000_000));
            assert!(!s.qos().active);
            let mut w = KeepOne {
                inner: StoreSink::create(p.clone(), Path::new("/to"), StoreSinkOptions::default())
                    .unwrap(),
                kept: None,
                hold_on: hold.then(|| s.clone()),
                hold: None,
                lend: 0,
                most: 0,
                settles: 0,
            };
            let o = crate::export::ExportOptions {
                depth: Some(8),
                ..crate::export::ExportOptions::default()
            };
            p.with_world(|w| w.hold_reaps(1 << 40));
            let r = s.export_with(&mut w, o);
            p.with_world(|w| w.hold_reaps(0));
            assert!(r.unwrap().complete, "hold {hold}");
            assert!(w.inner.is_complete());
            assert_eq!(w.hold.is_some(), hold);
            assert_eq!(w.settles, 0, "hold {hold}");
            assert!(w.inner.direct_writes() > 0, "hold {hold}");
            assert!(w.most >= 1, "hold {hold}: no chunk kept lent");
            assert!(
                w.most <= w.lend - 2,
                "hold {hold}: {} lent, lend {}",
                w.most,
                w.lend
            );
        }
    }

    /// A stream lending one chunk at a time is staged whole (the chunk it
    /// lends is the only one it has); one lending two writes every chunk
    /// from its own buffer (the one before it back by then).
    #[test]
    fn test_lend_one_stages_everything_and_lend_two_writes_from_chunks() {
        let (p, s) = pages_store(5601, &[1 << 20]);
        let (report, direct) = exported(&p, &s, Some(1));
        assert!(report.complete);
        assert_eq!(direct, 0);
        let (p, s) = pages_store(5602, &[1 << 20]);
        let (report, direct) = exported(&p, &s, Some(2));
        assert!(report.complete);
        assert_eq!(direct, 8);
    }

    /// The pattern from any byte is the format's own there: from a byte
    /// inside an 8-byte word too, never shifted to that word's start.
    #[test]
    fn test_the_pattern_from_any_byte_is_the_format_s_own() {
        let key = [3u8; 16];
        let mut whole = vec![0u8; 256];
        store_io_format::fill::fill_keyed_v1(&key, 0, &mut whole);
        for from in 0..64u64 {
            for len in [0usize, 1, 5, 7, 8, 9, 63, 100] {
                let mut out = vec![0u8; len];
                store_io_format::fill::fill_at(FillPattern::KeyedV1, &key, from, &mut out);
                assert_eq!(
                    out[..],
                    whole[from as usize..from as usize + len],
                    "{from}+{len}"
                );
            }
        }
        let mut z = vec![1u8; 9];
        store_io_format::fill::fill_at(FillPattern::Zeros, &key, 3, &mut z);
        assert!(z.iter().all(|&b| b == 0));
    }

    /// A sink begun on its own call, in a region of 4 MiB, the simulator
    /// holding every completion back until a wait (so writes stay in
    /// flight).
    struct InFlight {
        p: SimPlatform,
        _s: Store<SimPlatform>,
        call: Rc<CallState>,
        pace: Pace,
        sink: StoreSink<SimPlatform>,
        _bound: call::Bound,
    }

    fn begun_in_flight(seed: u64) -> InFlight {
        begun_in_flight_on(seed, StoreOptions::default())
    }

    /// As [`begun_in_flight`], the source store (whose group the sink's
    /// store joins) made with `o`.
    fn begun_in_flight_on(seed: u64, o: StoreOptions) -> InFlight {
        let p = SimPlatform::new(SimConfig::volatile(seed));
        let s = Store::create(p.clone(), Path::new("/db"), o).unwrap();
        let pace = s.inner.domain.new_pace();
        let call = CallState::new(Arc::clone(&s.inner.qos), pace.clone());
        let bound = call::bind(&call);
        let mut sink =
            StoreSink::create(p.clone(), Path::new("/to"), StoreSinkOptions::default()).unwrap();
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
            data_size: 4 << 20,
            durable_len: None,
            object_len: None,
            full_copy: false,
            superseded: false,
            maybe_older: false,
            next_used: false,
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

    fn pending(sink: &StoreSink<SimPlatform>) -> usize {
        sink.writes.as_ref().map_or(0, |w| w.borrow().pending.len())
    }

    /// A wait for the sink's own writes failing inside its admission's
    /// collection is the sink's failure, recorded with its offset, never
    /// taken for another part's; the writes' fate unknown, the new store
    /// is poisoned.
    #[test]
    fn test_a_failed_wait_inside_an_admission_is_the_sink_s_failure() {
        let mut t = begun_in_flight(5700);
        let piece = t.sink.piece;
        t.sink.stage_bytes(&vec![7u8; 2 * piece]).unwrap();
        assert_eq!(pending(&t.sink), 2);
        let store = t.sink.store().unwrap().clone();
        let held = hold_the_rest(&t.pace);
        t.p.with_world(|w| {
            let n = w.waits();
            w.faults_mut().fail_wait = Some((n + 1, 5));
        });
        let e = t.sink.stage_bytes(&vec![7u8; piece]).unwrap_err();
        drop(held);
        assert!(matches!(e, Error::Io { op: Op::Write, .. }), "{e:?}");
        let at = t.sink.failed_at();
        let _shown = t.sink.fail(e, at);
        let f = t.call.failure().expect("recorded as the sink's");
        assert!(
            matches!(f.error, Error::DurabilityUnknown { op: Op::Write, .. }),
            "{:?}",
            f.error
        );
        assert_eq!(f.offset, 0);
        assert!(store.inner.domain.poisoned().is_some());
    }

    /// A write that failed while in flight, the sink then dropped without
    /// being told (the export stopped for its own reasons): the drop
    /// collects it and poisons the new store, so its close writes nothing
    /// (no clean-close record after a failed write); a sink dropped with
    /// its writes good closes its store.
    #[test]
    fn test_a_failed_write_seen_only_at_the_drop_poisons_the_store() {
        let mut dropped = Vec::new();
        for fail in [false, true] {
            let mut t = begun_in_flight(5702);
            if fail {
                t.p.with_world(|w| {
                    let n = w.writes();
                    w.faults_mut().fail_write = Some(n + 1);
                });
            }
            let piece = t.sink.piece;
            t.sink.stage_bytes(&vec![7u8; 2 * piece]).unwrap();
            assert_eq!(pending(&t.sink), 2);
            let store = t.sink.store().unwrap().clone();
            let before = t.p.with_world(|w| w.writes());
            let InFlight { p, sink, _s, .. } = t;
            drop(sink);
            assert_eq!(store.inner.domain.poisoned().is_some(), fail);
            drop(store);
            dropped.push(p.with_world(|w| w.writes()) - before);
        }
        // Its two writes in flight, then (only unpoisoned) the close's.
        assert!(dropped[0] > 2, "{dropped:?}");
        assert_eq!(dropped[1], 2, "{dropped:?}");
    }

    /// A write that came back short poisons the new store, as a fill
    /// write's does.
    #[test]
    fn test_a_short_write_poisons_the_store() {
        let mut t = begun_in_flight(5704);
        t.p.with_world(|w| {
            let n = w.writes();
            w.faults_mut().short_write = Some(n + 1);
        });
        let piece = t.sink.piece;
        t.sink.stage_bytes(&vec![7u8; 2 * piece]).unwrap();
        let store = t.sink.store().unwrap().clone();
        let e = t.sink.settle_writes().unwrap_err();
        let _shown = t.sink.fail(e, 0);
        let f = t.call.failure().expect("the sink's");
        assert!(
            matches!(f.error, Error::DurabilityUnknown { .. }),
            "{:?}",
            f.error
        );
        assert!(store.inner.domain.poisoned().is_some());
    }

    /// A submission refused for want of space is `NoSpace`, the store
    /// not poisoned (nothing was written), as a fill write's is.
    #[test]
    fn test_a_submission_refused_for_space_is_no_space() {
        let mut t = begun_in_flight(5706);
        t.p.with_world(|w| {
            let n = w.write_submits();
            w.faults_mut().fail_submit = Some((n + 1, 28));
        });
        let piece = t.sink.piece;
        let store = t.sink.store().unwrap().clone();
        let e = t.sink.stage_bytes(&vec![7u8; piece]).unwrap_err();
        assert!(matches!(e, Error::NoSpace { .. }), "{e:?}");
        let _shown = t.sink.fail(e, 0);
        assert!(store.inner.domain.poisoned().is_none());
    }

    /// A failed sink collects its writes in flight at once (both done on
    /// the device before its queue drops): it holds no piece of the
    /// store's group, and its queue is gone.
    #[test]
    fn test_a_failed_sink_holds_no_piece() {
        let mut t = begun_in_flight(5708);
        let piece = t.sink.piece;
        t.sink.stage_bytes(&vec![7u8; 2 * piece]).unwrap();
        assert_eq!(t.pace.held_here(), 2);
        let store = t.sink.store().unwrap().clone();
        let w = t.sink.writes.clone().unwrap();
        let before = t.p.with_world(|w| w.writes());
        let _shown = t.sink.refuse(0);
        // Collected by the sink, not dropped with its queue: nothing left
        // pending, both writes done (the header blocks went out in the
        // first piece, the last 8 KiB still staged).
        assert!(w.borrow().pending.is_empty());
        assert_eq!(w.borrow().done_to, t.sink.base + 2 * piece as u64);
        assert_eq!(t.p.with_world(|w| w.writes()) - before, 2);
        drop(w);
        assert_eq!(t.pace.held_here(), 0);
        assert!(t.sink.writes.is_none());
        assert!(store.inner.domain.poisoned().is_none());
    }

    /// A pace whose piece is no power of two (192 KiB): each staged write
    /// is that piece, never the buffer's 256 KiB, and each is charged.
    #[test]
    fn test_an_odd_paced_piece_cuts_every_write_and_charges_each() {
        let o = StoreOptions::default()
            .with_background_io(192 << 10)
            .with_max_io(1 << 20);
        let mut t = begun_in_flight_on(5714, o);
        assert_eq!(t.sink.piece, 192 << 10);
        let from = t.p.with_world(|w| w.trace().len());
        t.sink.stage_bytes(&vec![7u8; 1 << 20]).unwrap();
        // Five whole pieces out, the rest (72 KiB: the header blocks'
        // 8 KiB and 64 KiB of the bytes) staged.
        assert_eq!(pending(&t.sink), 5);
        assert_eq!(t.pace.held_here(), 5);
        t.sink.settle_writes().unwrap();
        let lens: Vec<u64> = t.p.with_world(|w| {
            w.trace()[from..]
                .iter()
                .filter_map(|e| match e {
                    store_io_sim::world::TraceEvent::Write { len, err: 0, .. } => Some(*len),
                    _ => None,
                })
                .collect()
        });
        assert_eq!(lens, vec![192 << 10; 5]);
    }

    /// A write that failed for want of space, no other failing: the
    /// sink's failure is `NoSpace`, the store not poisoned (as a fill
    /// write's). Another write failing after it: the store is poisoned.
    #[test]
    fn test_a_write_failed_for_space_alone_is_no_space() {
        for again in [false, true] {
            let mut t = begun_in_flight(5716);
            let store = t.sink.store().unwrap().clone();
            let raw = store_io_core::error::OsError {
                code: 28,
                source: store_io_core::error::OsErrorSource::Errno,
            };
            {
                let w = t.sink.writes.clone().unwrap();
                let mut ws = w.borrow_mut();
                ws.failed = Some((io(Op::Write, raw), 0));
                ws.failed_again = again;
            }
            let e = t.sink.quiesce().unwrap_err();
            if again {
                assert!(matches!(e, Error::DurabilityUnknown { .. }), "{e:?}");
                assert!(store.inner.domain.poisoned().is_some());
            } else {
                assert!(matches!(e, Error::NoSpace { .. }), "{e:?}");
                assert!(store.inner.domain.poisoned().is_none());
            }
        }
    }

    /// A sink dropped while its thread panics, its writes in flight: their
    /// fate is not waited on, and the store is poisoned.
    #[test]
    fn test_a_sink_dropped_in_a_panic_poisons_the_store() {
        let mut t = begun_in_flight(5710);
        let piece = t.sink.piece;
        t.sink.stage_bytes(&vec![7u8; 2 * piece]).unwrap();
        let store = t.sink.store().unwrap().clone();
        let sink = t.sink;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _sink = sink;
            panic!("mid-region");
        }));
        assert!(r.is_err());
        assert!(store.inner.domain.poisoned().is_some());
    }

    /// A caller's wrapper that, at the first region's `end_region`, holds
    /// every piece the call may hold on this thread (so its sink's
    /// admission ends without one: another part's, never recorded), then
    /// swallows what the sink returns.
    struct HoldAtEnd {
        inner: Box<dyn ExportSink>,
        qos: Arc<crate::qos::Qos>,
        clock: store_io_platform::Clock,
        ends: usize,
        swallowed: Vec<SinkError>,
        /// `finish` forwarded (else never: no later refusal recorded).
        finishes: bool,
    }

    impl ExportSink for HoldAtEnd {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            self.inner.begin(header)
        }
        fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
            if let Err(e) = self.inner.region(info) {
                self.swallowed.push(e);
            }
            Ok(())
        }
        fn data(&mut self, chunk: crate::stream::Chunk) -> Result<(), SinkError> {
            if let Err(e) = self.inner.data(chunk) {
                self.swallowed.push(e);
            }
            Ok(())
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            self.ends += 1;
            let mut held = Vec::new();
            if self.ends == 1 {
                let c = call::current().expect("the export's call");
                let pace = c.pace_for(&self.qos, &self.clock).expect("paced");
                while let Some(h) = pace.try_charge() {
                    held.push(h);
                    assert!(held.len() < 1024, "an admission that never refuses");
                }
            }
            let r = self.inner.end_region();
            drop(held);
            if let Err(e) = r {
                self.swallowed.push(e);
            }
            Ok(())
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            if !self.finishes {
                return Ok(());
            }
            if let Err(e) = self.inner.finish() {
                self.swallowed.push(e);
            }
            Ok(())
        }
    }

    /// A store of two page regions, the first a piece and a half of the
    /// sinks' pieces (so its `end_region` writes).
    fn two_regions(p: &SimPlatform) -> Store<SimPlatform> {
        let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
        for (name, len) in [("a", 384u64 << 10), ("b", 8 << 10)] {
            let r = s.provision_page_region(name, len).unwrap();
            let _d = r
                .write_durable(r.pos(0).unwrap(), &vec![7u8; len as usize])
                .unwrap();
        }
        s
    }

    /// An admission ended at a region's `end_region` (no part recorded a
    /// failure) through a wrapper that swallows it: the region is never
    /// counted (its sink never ended it), for either reference sink, and
    /// the export is not complete.
    #[test]
    fn test_a_region_a_sink_never_ended_is_not_counted() {
        for (seed, file) in [(5510u64, false), (5511, true)] {
            let p = SimPlatform::new(SimConfig::volatile(seed));
            let s = two_regions(&p);
            let inner: Box<dyn ExportSink> = if file {
                drop(p.open_dir(Path::new("/out"), true).unwrap());
                Box::new(
                    crate::file_sink(
                        p.clone(),
                        Path::new("/out"),
                        crate::FileSinkOptions::default(),
                    )
                    .unwrap(),
                )
            } else {
                Box::new(
                    StoreSink::create(p.clone(), Path::new("/to"), StoreSinkOptions::default())
                        .unwrap(),
                )
            };
            let mut w = HoldAtEnd {
                inner,
                qos: Arc::clone(&s.inner.qos),
                clock: p.clock(),
                ends: 0,
                swallowed: Vec::new(),
                finishes: true,
            };
            // A `FileSink` writes whole chunks from their own buffers as
            // they come (D-175): with a stream lending one chunk it stages
            // everything, so its `end_region` still has a write to admit.
            let o = crate::export::ExportOptions {
                depth: file.then_some(1),
                ..crate::export::ExportOptions::default()
            };
            let e = s.export_with(&mut w, o).unwrap_err();
            assert!(!w.swallowed.is_empty(), "file {file}: nothing refused");
            assert!(!e.report.complete);
            assert_eq!(
                e.report.regions, 0,
                "file {file}: a region never ended counted"
            );
        }
    }

    /// The same at a store's only region, its `finish` never forwarded: no
    /// part recorded any failure, the sink never finished, and the region
    /// it never ended is not counted.
    #[test]
    fn test_an_unfinished_export_counts_no_region_its_sink_never_ended() {
        let p = SimPlatform::new(SimConfig::volatile(5512));
        let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
        let r = s.provision_page_region("a", 384 << 10).unwrap();
        let _d = r
            .write_durable(r.pos(0).unwrap(), &vec![7u8; 384 << 10])
            .unwrap();
        let mut w = HoldAtEnd {
            inner: Box::new(
                StoreSink::create(p.clone(), Path::new("/to"), StoreSinkOptions::default())
                    .unwrap(),
            ),
            qos: Arc::clone(&s.inner.qos),
            clock: p.clock(),
            ends: 0,
            swallowed: Vec::new(),
            finishes: false,
        };
        let e = s.export(&mut w).unwrap_err();
        assert!(!w.swallowed.is_empty());
        assert!(e.sink.is_none(), "{:?}", e.sink);
        assert!(!e.report.complete);
        assert_eq!(e.report.regions, 0);
    }
}
