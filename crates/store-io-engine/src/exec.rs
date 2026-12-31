//! Running operations on platform queues from the blocking layers.
//!
//! The simple and batch layers block their caller until the I/O is done. Each
//! call borrows one queue from a small per-store set with a non-blocking
//! `try_lock` (one atomic compare-and-swap when uncontended; a queue is held
//! only for the duration of one call's I/O, never while waiting for someone
//! else's flush). Only when every queue is busy does a caller wait, and then
//! for whichever queue is returned first: the guard's drop wakes one waiter.
//!
//! The wake-up is lost-wake-free without sequentially consistent loads: a
//! returning thread unlocks its queue (a read-modify-write of the mutex) and
//! then reads the waiter count with a read-modify-write; a waiter increments
//! the count and then retries every queue with `try_lock` (read-modify-writes)
//! while holding the wake mutex. Either the waiter's retry finds the returned
//! queue, or the returner sees the waiter and signals under the same mutex.

use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use store_io_buf::{Slot, Slots};
use store_io_core::observe::{Counter, Observer};

use store_io_core::error::OsError;
use store_io_platform::{
    Completion, CompletionBuf, Digest, HeldWrite, IoBuf, IoOp, Performed, Queue, RawResult,
    Rejected,
};

use crate::optable::Kind;
use crate::queue_core::Core;
use crate::sync::{AtomicBool, AtomicU64, Ordering};

/// A fixed set of queues shared by the blocking layers, plus an optional
/// flush lane and, created on first use, as many parallel lanes.
///
/// The flush lane (D-070) is used only by the thread holding a flush
/// domain's leadership. Leadership is exclusive, so the lane is never
/// contended, and a leader never waits for one of the shared queues, which
/// followers may be holding while they wait for that very leader.
///
/// Parallel lanes (D-096) hold queues asked to run their operations
/// concurrently (`QueueConfig::parallel`): a call that submits several
/// independent operations before it waits (a page batch of several writes,
/// a read or scan spanning more than one buffer) takes one. Everything else
/// keeps the shared lanes, so a single write or a read of one buffer never
/// leaves the caller's thread. They are created by the
/// first such call (on the Linux synchronous tier that starts the platform's
/// worker pool); if they cannot be, that call and every later one use the
/// shared lanes.
pub(crate) struct QueueSet<Q> {
    queues: Box<[Mutex<Lane<Q>>]>,
    /// The flush lanes, one per flush slot (D-070, D-124); empty when the
    /// set has none.
    flush: Box<[Mutex<Lane<Q>>]>,
    parallel: OnceLock<Box<[Mutex<Lane<Q>>]>>,
    /// Serialises creating the parallel lanes.
    parallel_init: Mutex<()>,
    /// The parallel queues' worker threads (`Queue::workers`), once created.
    parallel_workers: OnceLock<Option<usize>>,
    /// Creating the parallel queues failed: every later call uses a shared
    /// lane at once, without retrying (no lock convoy, no failed spawn per
    /// call).
    parallel_off: AtomicBool,
    depth: usize,
    /// One busy mark per shared lane, then one per parallel lane, then one
    /// per flush lane (at least one, D-095), each alone on its cache line and published
    /// by its lane's op table: odd while an operation is in flight on the
    /// lane (`2 * oldest + 1`, so it changes when the oldest completes),
    /// even otherwise. Only the holder writes it; a watchdog reads it
    /// without the lock. A lane not created yet keeps its mark even.
    ///
    /// Then the direct flush marks (D-184): one per flush mark (one per
    /// flush slot), each odd while a flush the platform performs inline,
    /// without a lane, is in flight under it (claimed with one
    /// compare-and-swap, [`Self::claim_flush`]; a new value per flush).
    marks: Box<[Arc<LaneMark>]>,
    /// The direct write slots (D-185): one per shared lane, each a
    /// buffer behind a busy mark, odd while a write the platform performs
    /// inline is in flight from it ([`Self::claim_write`]). Lent once the
    /// store's pool exists ([`Self::lend_slots`]); none on a platform that
    /// performs nothing inline, or a read-only store.
    slots: Option<Slots>,
    /// How many flush marks there are, and as many direct flush marks: the
    /// flush lanes as built, at least one (`keep_flush_lanes` keeps them
    /// all: the domain never hands out a slot past the lanes kept).
    flush_marks: usize,
    /// Whether the direct marks are claimed: the platform performs writes
    /// and flushes inline (`Platform::performs_inline`, D-184).
    direct: bool,
    waiters: AtomicU64,
    wake: Mutex<()>,
    returned: Condvar,
}

/// A [`Core`] (a queue and its op table, A1, PLANNING R3.3), as the
/// `Submitter` is one: one row per operation in flight. Every operation is
/// submitted under its row's tag (index and generation), so a completion is
/// matched to exactly the operation that made it, and the next holder of the
/// lane clears an earlier holder's abandoned operations row by row.
pub(crate) struct Lane<Q> {
    core: Core<Q>,
    /// This holder's completed operations, under the holder's own tags.
    pub(crate) done: CompletionBuf,
    /// [`pump_groups`]' list between its calls: empty, kept for its memory.
    group: VecDeque<HeldWrite>,
}

impl<Q: Queue> Lane<Q> {
    /// Operations it can take now.
    fn room(&self) -> usize {
        self.core.table.depth() - self.core.table.live
    }

    /// Submits `op` in a free row; the completion comes back in `done` with
    /// `tag`. A lane with no free row refuses it as a full queue (`raw:
    /// None`, the buffer returned).
    pub(crate) fn submit(&mut self, op: IoOp<'_, Q::File>, tag: u64) -> Result<(), Rejected> {
        self.submit_with(op, tag, None)
    }

    /// [`Self::submit`], asking the queue for `digest` of the bytes
    /// (`Queue::submit_digested`, D-180): it comes back in `done` beside
    /// the completion, if the queue computed one. Only for a lane its
    /// holder drains with `drain_digested` (an owned lane: `run`, `pump`
    /// and `clear_stale` drain shared lanes without digests).
    pub(crate) fn submit_digested(
        &mut self,
        op: IoOp<'_, Q::File>,
        tag: u64,
        digest: Digest,
    ) -> Result<(), Rejected> {
        self.submit_with(op, tag, Some(digest))
    }

    fn submit_with(
        &mut self,
        op: IoOp<'_, Q::File>,
        tag: u64,
        digest: Option<Digest>,
    ) -> Result<(), Rejected> {
        let Some((index, qtag)) = self.core.table.claim() else {
            let buf = match op {
                IoOp::Write { buf, .. } | IoOp::Read { buf, .. } => Some(buf),
                IoOp::FlushData { .. } => None,
            };
            return Err(Rejected { buf, raw: None });
        };
        self.core.table.start(index, tag, Kind::Raw, None, false);
        let submitted = match digest {
            Some(d) => self.core.queue.submit_digested(op, qtag, d),
            None => self.core.queue.submit(op, qtag),
        };
        submitted.inspect_err(|_| self.core.table.abort(index))
    }

    /// Whether the queue takes writes in groups ([`Self::submit_writes`]).
    fn gathers(&self) -> bool {
        self.core.queue.gathers()
    }

    /// Submits the first `n` of `held` (at least one) together, each in a row
    /// of its own; their completions come back in `done` with `tag`. Returns
    /// how many were submitted, which are gone from `held`, and why the next
    /// was not (`Queue::submit_writes`; a lane out of rows is a full queue).
    fn submit_writes(
        &mut self,
        file: &Q::File,
        dsync: bool,
        held: &mut VecDeque<HeldWrite>,
        n: usize,
        tag: u64,
    ) -> (usize, Result<(), Option<OsError>>) {
        let before = held.len();
        let mut rows = 0;
        for w in held.iter_mut().take(n) {
            let Some((index, qtag)) = self.core.table.claim() else {
                break;
            };
            self.core.table.start(index, tag, Kind::Raw, None, false);
            w.tag = qtag;
            rows += 1;
        }
        if rows == 0 {
            return (0, Err(None));
        }
        let end = self.core.queue.submit_writes(file, dsync, held, rows);
        let submitted = before - held.len();
        // The rows of those left: they hold the tags just given.
        for w in held.iter().take(rows - submitted) {
            self.core.table.abort((w.tag & 0xFFFF_FFFF) as u32);
        }
        (submitted, end)
    }

    /// Performs `op` at once when the lane holds nothing and its queue
    /// performs operations inside `submit` (`Queue::performs`: the inline
    /// synchronous queue): no row, no completion. Its busy mark is
    /// published for the duration, so a hung device stays visible to
    /// `Store::oldest_outstanding` (A1 C6). Otherwise the operation comes
    /// back for [`Self::submit`].
    #[allow(clippy::type_complexity)]
    pub(crate) fn perform<'a>(
        &mut self,
        op: IoOp<'a, Q::File>,
    ) -> Result<Result<(Option<IoBuf>, RawResult<usize>), IoOp<'a, Q::File>>, Rejected> {
        if !self.performs() {
            return Ok(Err(op));
        }
        self.core.table.busy();
        let _idle = Idle(&self.core.table);
        self.core.queue.perform(op)
    }

    /// Whether the lane holds nothing and its queue performs operations
    /// inside `submit`: [`Self::perform`] and its borrowed-memory forms
    /// would run an operation now.
    fn performs(&self) -> bool {
        self.core.table.live == 0 && self.done.is_empty() && self.core.queue.performs()
    }

    /// [`Self::perform`] of a write from memory lent for the call only
    /// (`Queue::perform_write`): the same conditions, the same busy mark.
    /// `None`: not performed (use `perform` or `submit`).
    pub(crate) fn perform_write(
        &mut self,
        file: &Q::File,
        offset: u64,
        data: &[u8],
        dsync: bool,
    ) -> Option<Performed> {
        if !self.performs() {
            return None;
        }
        self.core.table.busy();
        let _idle = Idle(&self.core.table);
        self.core.queue.perform_write(file, offset, data, dsync)
    }

    /// As [`Self::perform_write`], for a data flush (`Queue::perform_flush`).
    pub(crate) fn perform_flush(&mut self, file: &Q::File) -> Option<Performed> {
        if !self.performs() {
            return None;
        }
        self.core.table.busy();
        let _idle = Idle(&self.core.table);
        self.core.queue.perform_flush(file)
    }

    /// Waits until at least `min` of the queue's operations complete, then
    /// moves every completion that arrived into `done` under its caller's
    /// tag (also when the wait then failed). Returns how many arrived.
    ///
    /// # Errors
    ///
    /// The raw error if waiting failed: the operations still in flight keep
    /// their rows and their buffers stay with the queue.
    pub(crate) fn wait(&mut self, min: usize) -> Result<usize, OsError> {
        let waited = self.core.queue.wait(min, &mut self.core.raw);
        let n = self.collect();
        waited.map(|_| n)
    }

    /// Operations of this lane in flight.
    pub(crate) fn in_flight(&self) -> usize {
        self.core.table.live
    }

    /// Moves every completion that has arrived into `done`, without
    /// waiting. Returns how many arrived.
    pub(crate) fn reap(&mut self) -> usize {
        let _added = self.core.queue.reap(&mut self.core.raw);
        self.collect()
    }

    fn collect(&mut self) -> usize {
        let mut n = 0;
        for (c, digest) in self.core.raw.drain_digested() {
            // A completion names a row in use: the queue is this lane's alone
            // and every tag names one use of one row.
            let Some(tag) = self.core.table.take(c.tag) else {
                debug_assert!(false, "a lane completion matched no row");
                continue;
            };
            n += 1;
            // `done` holds at most one completion per row (depth) and every
            // holder drains it before waiting again: a completion that did
            // not fit would be a result lost, so this stops instead.
            assert!(
                self.done
                    .push_digested(Completion { tag, ..c }, digest)
                    .is_ok(),
                "a lane's completions overflowed"
            );
        }
        n
    }
}

/// Publishes a lane's mark again when dropped, after an operation the lane
/// performed: also if the call panics, so no performed operation is left
/// looking outstanding.
struct Idle<'t>(&'t crate::optable::Table);

impl Drop for Idle<'_> {
    fn drop(&mut self) {
        self.0.publish();
    }
}

/// A lane's busy mark, alone on its cache line so that lanes used by
/// different threads never share one. A `Submitter` keeps one too (D-098).
#[repr(align(128))]
pub(crate) struct LaneMark(AtomicU64);

impl LaneMark {
    pub(crate) fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// Sets the mark (its only writer: the owner).
    #[inline]
    pub(crate) fn set(&self, v: u64) {
        self.0.store(v, Ordering::Relaxed);
    }

    pub(crate) fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A direct flush's claim on its busy mark (D-184): the mark is odd from
/// the claim until this drops, then even with a value it never had.
pub(crate) struct Claim<'a> {
    mark: &'a LaneMark,
    busy: u64,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.mark.set(self.busy.wrapping_add(1));
    }
}

impl LaneMark {
    /// Claims an even (idle) mark: one compare-and-swap, `None` if it is
    /// odd or another thread claimed it first.
    fn claim(&self) -> Option<Claim<'_>> {
        let idle = self.0.load(Ordering::Relaxed);
        if idle % 2 == 1 {
            return None;
        }
        let busy = idle.wrapping_add(1);
        self.0
            .compare_exchange(idle, busy, Ordering::Relaxed, Ordering::Relaxed)
            .ok()
            .map(|_| Claim { mark: self, busy })
    }
}

/// Numbers threads as they first ask: where a thread's search for an idle
/// direct write mark starts, so concurrent writers start apart.
static THREADS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

thread_local! {
    static THREAD_HINT: usize = THREADS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// This thread's number, for [`QueueSet::claim_write`].
pub(crate) fn thread_hint() -> usize {
    THREAD_HINT.with(|h| *h)
}

/// A borrowed queue; returning a shared one wakes one caller waiting for a
/// shared queue (nothing waits for a parallel lane: a call that finds them
/// all busy takes a shared one).
///
/// Fields drop in declaration order: the queue's lock is released first,
/// then [`Notify`] wakes a waiter, which therefore always finds it free.
/// An operation abandoned on the lane (a failed wait) stays in its row, and
/// outstanding, until the next holder clears it.
pub(crate) struct LaneGuard<'a, Q: Queue> {
    guard: MutexGuard<'a, Lane<Q>>,
    _notify: Option<Notify<'a, Q>>,
}

/// The flush lane, borrowed by the flush leader.
pub(crate) struct FlushGuard<'a, Q: Queue> {
    guard: MutexGuard<'a, Lane<Q>>,
}

impl<Q: Queue> Deref for FlushGuard<'_, Q> {
    type Target = Lane<Q>;

    fn deref(&self) -> &Lane<Q> {
        &self.guard
    }
}

impl<Q: Queue> DerefMut for FlushGuard<'_, Q> {
    fn deref_mut(&mut self) -> &mut Lane<Q> {
        &mut self.guard
    }
}

/// Wakes one waiting caller, if any, when dropped.
struct Notify<'a, Q> {
    set: &'a QueueSet<Q>,
}

impl<Q> Drop for Notify<'_, Q> {
    fn drop(&mut self) {
        if self.set.waiters.fetch_add(0, Ordering::AcqRel) > 0 {
            let _wake = self.set.wake.lock().unwrap_or_else(PoisonError::into_inner);
            self.set.returned.notify_one();
        }
    }
}

impl<Q: Queue> LaneGuard<'_, Q> {
    /// A shared lane, which other callers wait for (a parallel lane is
    /// waited for by no one).
    pub(crate) fn is_shared(&self) -> bool {
        self._notify.is_some()
    }
}

impl<Q: Queue> Deref for LaneGuard<'_, Q> {
    type Target = Lane<Q>;

    fn deref(&self) -> &Lane<Q> {
        &self.guard
    }
}

impl<Q: Queue> DerefMut for LaneGuard<'_, Q> {
    fn deref_mut(&mut self) -> &mut Lane<Q> {
        &mut self.guard
    }
}

impl<Q: Queue> QueueSet<Q> {
    /// Wraps already-created queues; no flush lane.
    pub(crate) fn new(queues: Vec<Q>, depth: usize) -> Self {
        Self::build(queues, Vec::new(), depth)
    }

    /// Wraps already-created queues and dedicated flush lanes, one per
    /// flush slot.
    pub(crate) fn with_flush_lanes(queues: Vec<Q>, flush: Vec<Q>, depth: usize) -> Self {
        Self::build(queues, flush, depth)
    }

    fn build(queues: Vec<Q>, flush: Vec<Q>, depth: usize) -> Self {
        // One mark per shared lane, one per parallel lane, then one per
        // flush lane (one at least, which stays even when there is none);
        // then the direct flush marks, as many as the flush marks.
        let n = queues.len();
        let flush_marks = flush.len().max(1);
        let marks: Box<[Arc<LaneMark>]> = (0..2 * (n + flush_marks))
            .map(|_| Arc::new(LaneMark(AtomicU64::new(0))))
            .collect();
        Self {
            queues: queues
                .into_iter()
                .zip(marks.iter())
                .map(|(q, m)| lane(q, m, depth))
                .collect(),
            flush: flush
                .into_iter()
                .zip(&marks[2 * n..])
                .map(|(q, m)| lane(q, m, depth))
                .collect(),
            parallel: OnceLock::new(),
            parallel_init: Mutex::new(()),
            parallel_workers: OnceLock::new(),
            parallel_off: AtomicBool::new(false),
            depth,
            marks,
            slots: None,
            flush_marks,
            direct: false,
            waiters: AtomicU64::new(0),
            wake: Mutex::new(()),
            returned: Condvar::new(),
        }
    }

    /// Claims the direct marks from now on: the platform performs writes and
    /// flushes inline (`Platform::performs_inline`, D-184).
    pub(crate) fn direct(mut self, on: bool) -> Self {
        self.direct = on;
        self
    }

    /// Whether the platform performs writes and flushes inline: the
    /// direct marks are claimed.
    pub(crate) fn is_direct(&self) -> bool {
        self.direct
    }

    /// How many direct write slots [`Self::lend_slots`] wants: one per
    /// shared lane.
    pub(crate) fn write_slots(&self) -> usize {
        self.queues.len()
    }

    /// Gives the set its direct write slots ([`Self::write_slots`] of
    /// them), made from the store's pool. Without them every write takes a
    /// lane.
    pub(crate) fn lend_slots(&mut self, slots: Slots) {
        debug_assert!(self.direct, "slots lent to a set that is not direct");
        debug_assert_eq!(slots.len(), self.write_slots());
        self.slots = Some(slots);
    }

    /// An idle direct write slot, claimed (D-185): its mark is odd and its
    /// buffer the caller's until it drops. The search starts at `hint`.
    /// `None` when the set has no slots (lent only where the platform
    /// performs inline) or every one is busy: the write takes a lane.
    pub(crate) fn claim_write(&self, hint: usize) -> Option<Slot<'_>> {
        self.slots.as_ref()?.claim_from(hint)
    }

    /// The bytes a direct write slot's buffer holds: 0 when the set has
    /// no slots.
    pub(crate) fn slot_size(&self) -> usize {
        self.slots.as_ref().map_or(0, Slots::size)
    }

    /// Flush slot `slot`'s direct mark, claimed (D-184), for the thread
    /// leading a flush on that slot: `None` when the platform performs
    /// nothing inline, the slot has none, or it is claimed (never, while
    /// the domain gives each slot one leader), and the flush takes the
    /// slot's lane.
    pub(crate) fn claim_flush(&self, slot: usize) -> Option<Claim<'_>> {
        if !self.direct || slot >= self.flush_marks {
            return None;
        }
        self.marks[2 * self.queues.len() + self.flush_marks + slot].claim()
    }

    /// Whether mark `i` of [`Self::marks`] is a flush's: a flush lane's or
    /// a direct flush mark.
    pub(crate) fn is_flush_mark(&self, i: usize) -> bool {
        let (n, f) = (self.queues.len(), self.flush_marks);
        (2 * n..2 * n + f).contains(&i) || i >= 3 * n + f
    }

    /// Flush slot `slot`'s lane, for the thread leading a flush on that
    /// slot only; `None` when the set has none.
    pub(crate) fn flush_lane(&self, slot: usize) -> Option<FlushGuard<'_, Q>> {
        self.flush.get(slot).map(|m| {
            let guard = m.lock().unwrap_or_else(PoisonError::into_inner);
            FlushGuard { guard }
        })
    }

    /// A parallel lane (see [`QueueSet`]), starting the search at `hint`.
    /// When every parallel lane is busy, the call takes a shared lane
    /// instead (waiting, as any shared call does, for whichever is returned
    /// first): never worse than a set without parallel lanes, and a thread
    /// that already holds a parallel lane (a scan's visitor reading) can
    /// never wait for itself. The first call creates them with
    /// `make(count)`; if that fails, or returns another count, this and every
    /// later call uses the shared lanes.
    pub(crate) fn get_parallel(
        &self,
        hint: usize,
        make: impl FnOnce(usize) -> Option<Vec<Q>>,
    ) -> LaneGuard<'_, Q> {
        let n = self.queues.len();
        if self.parallel_off.load(Ordering::Relaxed) {
            return self.get(hint);
        }
        let parallel = self.parallel.get().map(|b| &**b);
        let Some(lanes) = parallel.or_else(|| self.create_parallel(make)) else {
            return self.get(hint);
        };
        let found = (0..n).find_map(|i| {
            let at = (hint % n + i) % n;
            match lanes[at].try_lock() {
                Ok(g) => Some((at, g)),
                Err(TryLockError::Poisoned(p)) => Some((at, p.into_inner())),
                Err(TryLockError::WouldBlock) => None,
            }
        });
        let Some((_, guard)) = found else {
            return self.get(hint);
        };
        LaneGuard {
            guard,
            _notify: None,
        }
    }

    fn create_parallel(
        &self,
        make: impl FnOnce(usize) -> Option<Vec<Q>>,
    ) -> Option<&[Mutex<Lane<Q>>]> {
        let _one = self
            .parallel_init
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(lanes) = self.parallel.get() {
            return Some(&**lanes);
        }
        // A caller that queued here behind a failed start does not try again.
        if self.parallel_off.load(Ordering::Relaxed) {
            return None;
        }
        let n = self.queues.len();
        let Some(queues) = make(n).filter(|qs| qs.len() == n && n > 0) else {
            self.parallel_off.store(true, Ordering::Relaxed);
            return None;
        };
        let _workers = self
            .parallel_workers
            .set(queues.first().and_then(Queue::workers));
        let lanes: Box<[Mutex<Lane<Q>>]> = queues
            .into_iter()
            .zip(&self.marks[n..2 * n])
            .map(|(q, m)| lane(q, m, self.depth))
            .collect();
        let _set = self.parallel.set(lanes);
        self.parallel.get().map(|b| &**b)
    }

    /// Whether the parallel lanes exist.
    #[cfg(test)]
    pub(crate) fn has_parallel(&self) -> bool {
        self.parallel.get().is_some()
    }

    /// Worker threads running the parallel lanes' operations, once they
    /// exist and the backend runs them on a pool (`Queue::workers`).
    pub(crate) fn parallel_workers(&self) -> Option<usize> {
        self.parallel_workers.get().copied().flatten()
    }

    /// The flush lanes, one per flush slot (0 when the set has none).
    pub(crate) fn flush_lanes(&self) -> usize {
        self.flush.len()
    }

    /// Keeps only the first `n` flush lanes (at least one when there are
    /// any), closing the rest: those of a store found read-only after its
    /// queues were made, and those left without a handle. Their busy marks
    /// stay, always even.
    pub(crate) fn keep_flush_lanes(&mut self, n: usize) {
        let mut lanes = core::mem::take(&mut self.flush).into_vec();
        lanes.truncate(n.max(1));
        self.flush = lanes.into_boxed_slice();
    }

    /// The shared lanes (as many parallel lanes follow them).
    #[cfg(test)]
    pub(crate) fn shared_len(&self) -> usize {
        self.queues.len()
    }

    /// Every lane's busy mark: the shared lanes in order, the parallel lanes,
    /// then the flush lanes (odd while an operation is in flight on it;
    /// always even for a lane that does not exist), then the direct marks
    /// (the write slots', then the flushes': odd while one is in flight
    /// under it; a write slot the set has not got stays even).
    pub(crate) fn marks(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        let n = self.queues.len();
        let lanes = 2 * n + self.flush_marks;
        (0..self.marks.len() + n).map(move |i| match i.checked_sub(lanes) {
            None => self.marks[i].get(),
            Some(k) if k < n => self.slots.as_ref().and_then(|s| s.mark(k)).unwrap_or(0),
            Some(_) => self.marks[i - n].get(),
        })
    }

    fn try_any(&self, hint: usize) -> Option<(usize, MutexGuard<'_, Lane<Q>>)> {
        let n = self.queues.len();
        (0..n).find_map(|i| {
            let at = (hint % n + i) % n;
            match self.queues[at].try_lock() {
                Ok(g) => Some((at, g)),
                Err(TryLockError::Poisoned(p)) => Some((at, p.into_inner())),
                Err(TryLockError::WouldBlock) => None,
            }
        })
    }

    /// Borrows a free queue, starting the search at `hint`; when all are
    /// busy, waits for the first one returned.
    pub(crate) fn get(&self, hint: usize) -> LaneGuard<'_, Q> {
        if let Some((_, guard)) = self.try_any(hint) {
            return LaneGuard {
                guard,
                _notify: Some(Notify { set: self }),
            };
        }
        let _registered = self.waiters.fetch_add(1, Ordering::AcqRel);
        let mut wake = self.wake.lock().unwrap_or_else(PoisonError::into_inner);
        let (_, guard) = loop {
            if let Some(found) = self.try_any(hint) {
                break found;
            }
            wake = self
                .returned
                .wait(wake)
                .unwrap_or_else(PoisonError::into_inner);
        };
        drop(wake);
        let _unregistered = self.waiters.fetch_sub(1, Ordering::AcqRel);
        LaneGuard {
            guard,
            _notify: Some(Notify { set: self }),
        }
    }
}

/// A lane over `queue` for one caller alone, outside any set (its busy
/// mark read by no one): the format-2 open's region header reads.
pub(crate) fn solo_lane<Q>(queue: Q, depth: usize) -> Lane<Q> {
    owned_lane(queue, &Arc::new(LaneMark::new()), depth)
}

/// A lane over a queue one owner alone uses, outside any set, its busy
/// mark `mark` (a read stream's: registered by the owner, so
/// `Store::oldest_outstanding` sees a read held on it).
pub(crate) fn owned_lane<Q>(queue: Q, mark: &Arc<LaneMark>, depth: usize) -> Lane<Q> {
    lane(queue, mark, depth)
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
}

/// A lane over `queue` with its completion buffer and busy mark.
fn lane<Q>(queue: Q, mark: &Arc<LaneMark>, depth: usize) -> Mutex<Lane<Q>> {
    let depth = depth.max(1);
    Mutex::new(Lane {
        // The table publishes the lane's busy mark (D-095).
        core: Core::new(queue, depth, Arc::clone(mark)),
        done: CompletionBuf::with_capacity(depth),
        group: VecDeque::new(),
    })
}

/// What became of an operation that reached the queue.
pub(crate) enum Ran {
    /// It completed: its buffer (if any) and the raw result.
    Done {
        buf: Option<IoBuf>,
        result: RawResult<usize>,
    },
    /// Waiting failed with it in flight (or the queue could not even be
    /// cleared for it), so there is no result. Its buffer stays with the
    /// queue until it completes, and the next holder of the lane discards
    /// that completion ([`clear_stale`]). For a write, durability is unknown;
    /// for a read, it is a failure of the queue, never a verdict on the
    /// media.
    Abandoned(OsError),
}

/// Collects and discards what an earlier holder of this lane left in flight
/// when its wait failed, row by row, so that every holder starts with no
/// operation in flight and no completion can ever be taken for another
/// operation's. A completion means the device is done with its buffer, so
/// dropping one is safe. Nothing to clear (every time, unless a wait has
/// failed): three counts read, no call into the queue past `in_flight`.
///
/// # Errors
///
/// The raw error if waiting for them fails; nothing of the caller's has been
/// submitted.
pub(crate) fn clear_stale<Q: Queue>(lane: &mut Lane<Q>) -> Result<(), OsError> {
    if lane.done.is_empty() && lane.in_flight() == 0 && lane.core.queue.in_flight() == 0 {
        return Ok(());
    }
    lane.done.drain().for_each(drop);
    while lane.core.queue.in_flight() > 0 {
        let n = lane.core.queue.in_flight();
        let _added = lane.wait(n)?;
        lane.done.drain().for_each(drop);
    }
    // Rows whose queue holds nothing can never complete (a backend that lost
    // their completions): freed, so the lane is usable.
    debug_assert_eq!(lane.in_flight(), 0, "lane rows outlived their operations");
    if lane.in_flight() > 0 {
        lane.core.table.forget();
    }
    Ok(())
}

/// Submits one operation and waits for its completion.
///
/// # Errors
///
/// `Err((buf, raw))` when the operation was refused before reaching the
/// device (media untouched); the buffer is returned. If clearing an earlier
/// holder's abandoned operations fails first, the result is
/// [`Ran::Abandoned`].
pub(crate) fn run<Q: Queue>(
    slot: &mut Lane<Q>,
    op: IoOp<'_, Q::File>,
) -> Result<Ran, (Option<IoBuf>, Option<OsError>)> {
    const TAG: u64 = 0x5110;
    let is_read = matches!(op, IoOp::Read { .. });
    if let Err(raw) = clear_stale(slot) {
        // The queue cannot be waited on: nothing of this operation was
        // submitted, but the queue is broken, so it is abandoned, which
        // every caller treats as fail-stop (never as a refusal whose code
        // could read as "out of space").
        drop(op);
        return Ok(Ran::Abandoned(raw));
    }
    // Nothing in flight: a queue that runs operations inside `submit`
    // performs it here, without a row or a completion.
    let op = match slot.perform(op) {
        Ok(Ok((buf, result))) => {
            debug_assert!(
                !is_read || buf.is_some() || result.is_err(),
                "a read succeeded without its buffer (platform contract 1)"
            );
            return Ok(Ran::Done { buf, result });
        }
        Ok(Err(op)) => op,
        Err(r) => return Err((r.buf, r.raw)),
    };
    slot.submit(op, TAG).map_err(|r| (r.buf, r.raw))?;
    loop {
        for c in slot.done.drain() {
            if c.tag == TAG {
                debug_assert!(
                    !is_read || c.buf.is_some() || c.result.is_err(),
                    "a read succeeded without its buffer (platform contract 1)"
                );
                return Ok(Ran::Done {
                    buf: c.buf,
                    result: c.result,
                });
            }
        }
        if let Err(raw) = slot.wait(1) {
            // Waiting failed but the operation is in flight: its buffer is
            // still owned by the kernel and must not be released (its row
            // stays, for the next holder to clear).
            return Ok(Ran::Abandoned(raw));
        }
    }
}

/// A producer of writes for [`pump`].
pub(crate) trait Source {
    /// The next write as `(container offset, buffer)`, [`Next::Wait`] when a
    /// buffer must come back first, or [`Next::Done`].
    fn next(&mut self) -> Next;
    /// A buffer whose write completed in full; the source may reuse it.
    fn recycle(&mut self, buf: IoBuf);
    /// Whether this is one write larger than a buffer, submitted as several
    /// device writes (observability only; a batch of several is not).
    fn is_split(&self) -> bool {
        false
    }
}

/// What a [`Source`] has to offer.
pub(crate) enum Next {
    /// Write this buffer at this container offset.
    Write(u64, IoBuf),
    /// Nothing until a buffer is recycled.
    Wait,
    /// Every write has been produced.
    Done,
}

/// Outcome of [`pump`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pumped {
    /// Every write transferred its full length.
    All,
    /// The first write was refused before reaching the device and nothing
    /// was submitted: the media is untouched.
    Refused(Option<OsError>),
    /// A write failed, transferred short, or was refused after others had
    /// been submitted; or waiting failed. Durability is unknown.
    Failed(Option<OsError>),
    /// The store was poisoned (by any operation): once the pump observed it
    /// (it checks before each piece), no piece was submitted (fail-stop,
    /// FAIL-01); those in flight were waited for. Conservative: a poison
    /// seen after the last piece but before the source said it was done also
    /// ends here, the write then fully on the media but reported `Poisoned`.
    Poisoned,
}

/// Submits every write `src` produces on one queue, keeping as many in
/// flight as the queue accepts, and waits for all of them; stops before any
/// piece once `poisoned()` says the store is poisoned ([`Pumped::Poisoned`]). On a queue that
/// performs operations at once (`Lane::perform`: the inline synchronous
/// queue) each write is performed in turn, nothing in flight between them,
/// and the first failure stops the call.
///
/// After the first failure nothing new is submitted, but every write already
/// in flight is still waited for: its buffer belongs to the kernel until its
/// completion arrives. Only a failed wait returns early, leaving those
/// buffers with the queue, which never releases a buffer the kernel owns.
pub(crate) fn pump<Q: Queue>(
    lane: &mut Lane<Q>,
    file: &Q::File,
    dsync: bool,
    src: &mut impl Source,
    obs: &Observer,
    poisoned: &dyn Fn() -> bool,
) -> Pumped {
    if lane.gathers() {
        return pump_groups(lane, file, dsync, src, obs, poisoned);
    }
    // The caller's lane is already cleared (`Store::lane`).
    let mut in_flight = 0usize;
    let mut submitted = 0usize;
    let mut failure: Option<Option<OsError>> = None;
    let mut held: Option<(u64, IoBuf)> = None;
    let mut producing = true;
    let mut stopped = false;
    loop {
        while failure.is_none() && producing {
            // No write piece goes to a poisoned store (fail-stop, FAIL-01): a
            // long pump stops at a poison set by any other operation; what is
            // in flight is waited for below.
            crate::test_hook::step(crate::test_hook::Step::PumpPiece);
            if poisoned() {
                stopped = true;
                producing = false;
                break;
            }
            let (offset, buf) = match held.take() {
                Some(w) => w,
                None => match src.next() {
                    Next::Write(offset, buf) => (offset, buf),
                    Next::Wait => break,
                    Next::Done => {
                        producing = false;
                        break;
                    }
                },
            };
            let bytes = buf.len() as u64;
            let op = IoOp::Write {
                file,
                offset,
                buf,
                dsync,
            };
            // Nothing in flight: a queue that runs operations inside
            // `submit` performs it here, settled as its completion would be.
            let op = if in_flight == 0 {
                match lane.perform(op) {
                    Ok(Ok((buf, result))) => {
                        submitted += 1;
                        obs.add(Counter::Writes, 1);
                        obs.add(Counter::WriteBytes, bytes);
                        match (result, buf) {
                            (Ok(n), Some(buf)) if n == buf.len() => src.recycle(buf),
                            (result, _) => failure = Some(result.err()),
                        }
                        continue;
                    }
                    Ok(Err(op)) => op,
                    Err(r) => {
                        if submitted == 0 {
                            return Pumped::Refused(r.raw);
                        }
                        failure = Some(r.raw);
                        break;
                    }
                }
            } else {
                op
            };
            match lane.submit(op, PIECE) {
                Ok(()) => {
                    in_flight += 1;
                    submitted += 1;
                    obs.add(Counter::Writes, 1);
                    obs.add(Counter::WriteBytes, bytes);
                }
                // Full: keep the write and retry once a completion frees room.
                Err(r) if r.raw.is_none() && in_flight > 0 => {
                    match r.buf {
                        Some(buf) => held = Some((offset, buf)),
                        // A refusal that did not return the buffer (a backend
                        // breaking platform contract 1): the write is lost,
                        // so the call fails rather than being acknowledged
                        // short.
                        None => failure = Some(None),
                    }
                    break;
                }
                Err(r) => {
                    if submitted == 0 {
                        return Pumped::Refused(r.raw);
                    }
                    failure = Some(r.raw);
                }
            }
        }
        if in_flight == 0 {
            if producing && failure.is_none() {
                // The source waits for a buffer while none is in flight: it
                // can never be satisfied. Fail rather than report success.
                if submitted == 0 {
                    return Pumped::Refused(None);
                }
                failure = Some(None);
            }
            break;
        }
        if let Err(raw) = lane.wait(1) {
            return Pumped::Failed(Some(raw));
        }
        settle_pieces(lane, src, &mut in_flight, &mut failure);
    }
    pumped(failure, stopped)
}

/// The tag of [`pump`]'s writes.
const PIECE: u64 = 0x5111;

/// [`pump`]'s accounting of the completions just waited for: whole ones go
/// back to the source, the first other is the call's failure.
fn settle_pieces<Q: Queue>(
    lane: &mut Lane<Q>,
    src: &mut impl Source,
    in_flight: &mut usize,
    failure: &mut Option<Option<OsError>>,
) {
    for c in lane.done.drain() {
        *in_flight = in_flight.saturating_sub(1);
        match (c.result, c.buf) {
            (Ok(n), Some(buf)) if n == buf.len() => src.recycle(buf),
            (result, _) => {
                if failure.is_none() {
                    *failure = Some(result.err());
                }
            }
        }
    }
}

/// What a [`pump`] that has nothing in flight any more came to.
fn pumped(failure: Option<Option<OsError>>, stopped: bool) -> Pumped {
    match failure {
        None if stopped => Pumped::Poisoned,
        None => Pumped::All,
        Some(raw) => Pumped::Failed(raw),
    }
}

/// The most bytes of writes that [`pump`] holds back to submit together: 32
/// of the smallest block. A larger write goes alone.
const GROUP_BYTES: usize = 128 << 10;

/// [`pump`] on a queue that takes writes in groups (`Queue::gathers`): what
/// the source has ready is held here, up to a group, and submitted together.
///
/// Held writes are in this call's own list, never in the queue: whatever ends
/// the call, a poison, a failure, a refusal or a panic, drops them with their
/// buffers, and they are never written. They are submitted before every wait,
/// and nothing but the source (which copies the caller's bytes) runs between
/// holding a write and submitting it.
fn pump_groups<Q: Queue>(
    lane: &mut Lane<Q>,
    file: &Q::File,
    dsync: bool,
    src: &mut impl Source,
    obs: &Observer,
    poisoned: &dyn Fn() -> bool,
) -> Pumped {
    let mut held = std::mem::take(&mut lane.group);
    let ended = groups(lane, file, dsync, src, obs, poisoned, &mut held);
    held.clear();
    lane.group = held;
    ended
}

/// Trial only: how many writes the first group may have.
const START: usize = match option_env!("GROUP_START") {
    Some(v) if v.len() == 1 => (v.as_bytes()[0] - b'0') as usize,
    _ => 1 << 20,
};

fn groups<Q: Queue>(
    lane: &mut Lane<Q>,
    file: &Q::File,
    dsync: bool,
    src: &mut impl Source,
    obs: &Observer,
    poisoned: &dyn Fn() -> bool,
    held: &mut VecDeque<HeldWrite>,
) -> Pumped {
    let mut in_flight = 0usize;
    let mut submitted = 0usize;
    let mut failure: Option<Option<OsError>> = None;
    let mut producing = true;
    let mut stopped = false;
    let mut most = START;
    loop {
        while failure.is_none() && !stopped {
            let room = lane.room().min(most);
            // The group: the writes at the front that go together.
            let (mut n, mut bytes) = (0, 0);
            while n < room && bytes < GROUP_BYTES {
                if n == held.len() {
                    if !producing {
                        break;
                    }
                    crate::test_hook::step(crate::test_hook::Step::PumpPiece);
                    if poisoned() {
                        stopped = true;
                        break;
                    }
                    match src.next() {
                        Next::Write(offset, buf) => held.push_back(HeldWrite {
                            offset,
                            buf,
                            tag: 0,
                        }),
                        Next::Wait => break,
                        Next::Done => {
                            producing = false;
                            break;
                        }
                    }
                }
                let len = held.get(n).map_or(0, |w| w.buf.len());
                if n > 0 && bytes + len > GROUP_BYTES {
                    break;
                }
                bytes += len;
                n += 1;
            }
            if stopped || n == 0 {
                break;
            }
            // Fail-stop (FAIL-01): the last look before the group goes. A
            // poison set later is one set while the writes were in flight.
            crate::test_hook::step(crate::test_hook::Step::PumpGroup);
            if poisoned() {
                stopped = true;
                break;
            }
            most = (most * 2).min(1 << 20);
            let of_group: usize = held.iter().take(n).map(|w| w.buf.len()).sum();
            let (went, end) = lane.submit_writes(file, dsync, held, n, PIECE);
            let stayed: usize = held.iter().take(n - went).map(|w| w.buf.len()).sum();
            in_flight += went;
            submitted += went;
            obs.add(Counter::Writes, went as u64);
            obs.add(Counter::WriteBytes, (of_group - stayed) as u64);
            match end {
                Ok(()) => {}
                // Room comes with a completion.
                Err(None) if in_flight > 0 => break,
                // No completion to wait for: the system is short of memory
                // for the moment. One write alone, as an ungrouped queue
                // submits it: that one stays with the queue until the system
                // takes it.
                Err(None) => {
                    let Some(HeldWrite { offset, buf, .. }) = held.pop_front() else {
                        break;
                    };
                    let bytes = buf.len() as u64;
                    let op = IoOp::Write {
                        file,
                        offset,
                        buf,
                        dsync,
                    };
                    match lane.submit(op, PIECE) {
                        Ok(()) => {
                            in_flight += 1;
                            submitted += 1;
                            obs.add(Counter::Writes, 1);
                            obs.add(Counter::WriteBytes, bytes);
                        }
                        Err(r) if submitted == 0 => return Pumped::Refused(r.raw),
                        Err(r) => failure = Some(r.raw),
                    }
                }
                Err(raw) => {
                    if submitted == 0 {
                        return Pumped::Refused(raw);
                    }
                    failure = Some(raw);
                }
            }
        }
        if in_flight == 0 {
            if failure.is_none() && !stopped && (producing || !held.is_empty()) {
                // The source waits for a buffer while none is in flight: it
                // can never be satisfied. Fail rather than report success.
                if submitted == 0 {
                    return Pumped::Refused(None);
                }
                failure = Some(None);
            }
            break;
        }
        if let Err(raw) = lane.wait(1) {
            return Pumped::Failed(Some(raw));
        }
        settle_pieces(lane, src, &mut in_flight, &mut failure);
    }
    pumped(failure, stopped)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::path::Path;

    use store_io_core::error::ErrorContext;
    use store_io_platform::IoOp;
    use store_io_sim::{SimConfig, SimPlatform};

    use crate::{Store, StoreOptions};

    /// A completion left in the lane's buffer (a wait that collected it,
    /// then failed) is discarded by the next holder even with nothing in
    /// flight: never taken for another operation's.
    #[test]
    fn test_a_stale_completion_is_discarded_with_nothing_in_flight() {
        let p = SimPlatform::new(SimConfig::volatile(41));
        let s = Store::create(p, Path::new("/db"), StoreOptions::default()).unwrap();
        let mut lane = s.inner.queues.get(0);
        let stale = store_io_platform::Completion {
            tag: 0x5110,
            buf: None,
            result: Ok(4096),
        };
        assert!(lane.done.push(stale).is_ok());
        assert_eq!(lane.in_flight(), 0);
        super::clear_stale(&mut lane).unwrap();
        assert!(lane.done.is_empty(), "the stale completion was kept");
    }

    /// A refused submission gives its row back at once, within the same
    /// hold of the lane (A1 C5): nothing is left in flight for a later
    /// holder to clear.
    #[test]
    fn test_a_refused_lane_submission_leaves_nothing_in_flight() {
        let p = SimPlatform::new(SimConfig::volatile(40));
        let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
        let mut lane = s.inner.queues.get(0);
        for _ in 0..3 {
            p.with_world(|w| {
                let next = w.write_submits() + 1;
                w.faults_mut().fail_submit = Some((next, 5));
            });
            let buf = s.take(4096, ErrorContext::default()).unwrap();
            let op = IoOp::Write {
                file: &s.inner.file,
                offset: 0,
                buf,
                dsync: false,
            };
            let refused = lane.submit(op, 7).unwrap_err();
            assert!(refused.buf.is_some() && refused.raw.is_some());
            assert_eq!(lane.in_flight(), 0, "the refused row was not given back");
        }
    }
}
