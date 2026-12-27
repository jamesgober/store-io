//! A pooled queue's workers ([`Owner::Pool`](store_io_platform::Owner::Pool),
//! D-181, D-217): threads of the queue's own that perform its operations on
//! synchronous handles, those on one file one at a time in submit order,
//! those on different files at once.
//!
//! NTFS performs a non-cached write beyond a file's valid data length inside
//! `WriteFile`, whatever the handle's `OVERLAPPED` flag, one at a time per
//! file, and every write of a fresh file is beyond it (`SetFileValidData` is
//! never used). On the port queue such a write blocks the submitting thread
//! for the device's time. A pooled queue hands it to a worker instead, so
//! the caller goes on, and writes to several fresh files overlap.
//!
//! - **Order.** A worker takes the first job submitted whose file no other
//!   worker is on, and finishes it before the next. So a sequential
//!   writer's writes reach the file system in file order: the valid data
//!   length grows by the write that extends it, never past a gap NTFS would
//!   zero-fill. Nothing is lost by it on one file: NTFS performs such
//!   writes in turn anyway.
//! - **Workers.** The queue starts with one and starts another when a job
//!   could run now and no worker is free for it, up to its depth and
//!   [`MAX_WORKERS`]: a queue used on one file keeps one. A worker that
//!   cannot be started is done without (the first one's failure is the
//!   queue's).
//! - **Synchronous handles.** Each job runs on the queue's own synchronous
//!   handle to its file (`ReOpenFile` without `FILE_FLAG_OVERLAPPED`,
//!   associated with no port): a call returns only once its operation is
//!   done, on every file system, so a worker never holds two operations
//!   and no completion packet exists to lose or misread.
//! - **Completions** go to the queue's inbox (a mutex and a condvar, no
//!   allocation: room for the queue's depth is reserved), with the digest
//!   asked of the bytes (contract 6) applied on the worker right after the
//!   transfer.
//! - **Fail-stop.** A panic on a worker (a digest's function, or a bug)
//!   would leave a job's completion unposted and the queue's `wait` and drop
//!   blocked forever, so it aborts the process.
//! - **Drop.** The queue's drop stops the workers: the jobs being performed
//!   complete, the jobs still queued complete `ERROR_OPERATION_ABORTED`
//!   without being performed, and the drop joins every thread before any
//!   buffer is released.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use store_io_platform::{Completion, CompletionBuf, Digest, Digested, IoBuf, RawResult};
use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, ERROR_OPERATION_ABORTED};

use crate::file::{self, FlushMode, QueueFile};
use crate::sys::{self, Handle};

/// What a job performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    /// A write, then the file's data flush if `dsync`.
    Write {
        dsync: bool,
    },
    Read,
    /// The file's data flush.
    Flush,
}

/// The most workers a queue has.
pub(crate) const MAX_WORKERS: usize = 16;

/// One queued operation. It holds clones of its file's handles, so they
/// stay open until it has been performed whatever the queue's table does.
pub(crate) struct Job {
    pub(crate) op: Op,
    /// Its file's id: jobs of one file are performed one at a time.
    pub(crate) file: u64,
    /// The queue's synchronous handle to the file (`None` for a flush).
    pub(crate) handle: Option<Arc<QueueFile>>,
    /// The file's synchronous flush handle (writable files).
    pub(crate) flush: Option<Arc<Handle>>,
    pub(crate) flush_mode: FlushMode,
    pub(crate) offset: u64,
    pub(crate) buf: Option<IoBuf>,
    pub(crate) tag: u64,
    pub(crate) digest: Option<Digest>,
}

struct State {
    /// Submitted, not yet taken by a worker. Capacity: the queue's depth.
    jobs: VecDeque<Job>,
    /// Performed, not yet reaped, each with its digest if one was asked for.
    /// Capacity: the queue's depth (never more are in flight).
    done: Vec<(Completion, Option<Digested>)>,
    /// Completions the queue's waiting thread needs; 0 when none waits.
    want: usize,
    /// The queue's waker fired (D-083): the current or next wait returns,
    /// possibly short, and clears it.
    woken: bool,
    /// The files being performed on, one per worker at work.
    busy: Vec<u64>,
    /// The files with a job queued and no worker on them: the jobs that
    /// could be taken now.
    runnable: usize,
    /// Workers parked on `work`.
    parked: usize,
    /// The queue is dropping: queued jobs complete aborted, then the workers
    /// exit.
    stop: bool,
}

impl State {
    /// Takes the first job whose file no worker is on, marking the file
    /// busy.
    fn take(&mut self) -> Option<Job> {
        if self.runnable == 0 {
            return None;
        }
        let busy = &self.busy;
        let i = self.jobs.iter().position(|j| !busy.contains(&j.file))?;
        let job = self.jobs.remove(i)?;
        self.busy.push(job.file);
        self.runnable -= 1;
        Some(job)
    }

    /// The job on `file` is done: its next one, if queued, can be taken.
    fn release(&mut self, file: u64) {
        if let Some(i) = self.busy.iter().position(|&f| f == file) {
            let _file = self.busy.swap_remove(i);
        }
        self.runnable += usize::from(self.jobs.iter().any(|j| j.file == file));
    }
}

/// The state a queue shares with its workers and its wakers.
pub(crate) struct Shared {
    state: Mutex<State>,
    /// The workers park here.
    work: Condvar,
    /// The queue's waiting thread parks here.
    ready: Condvar,
}

impl core::fmt::Debug for Shared {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Shared")
    }
}

/// Locks `m`. Every critical section here is a push, a pop or a flag, so a
/// poisoned lock (which only an abort-on-panic thread could leave) is used
/// as it is.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits on `cv`, untimed.
fn wait<'a, T>(cv: &Condvar, g: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    cv.wait(g).unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn new(depth: usize) -> Self {
        Self {
            state: Mutex::new(State {
                jobs: VecDeque::with_capacity(depth),
                done: Vec::with_capacity(depth),
                want: 0,
                woken: false,
                busy: Vec::with_capacity(MAX_WORKERS),
                runnable: 0,
                parked: 0,
                stop: false,
            }),
            work: Condvar::new(),
            ready: Condvar::new(),
        }
    }

    /// Queues a job, waking a parked worker if it could run now. Returns
    /// whether more jobs could run now than the `workers` started have
    /// hands for: another worker would overlap them.
    fn push(&self, job: Job, workers: usize) -> bool {
        let mut st = lock(&self.state);
        let file = job.file;
        let runs = !st.busy.contains(&file) && !st.jobs.iter().any(|j| j.file == file);
        st.jobs.push_back(job);
        st.runnable += usize::from(runs);
        let wake = runs && st.parked > 0;
        // A worker not on a job is parked, or about to look for one.
        let short = st.runnable > workers - st.busy.len();
        drop(st);
        // After the unlock, so the woken worker does not block on the lock.
        if wake {
            self.work.notify_one();
        }
        short
    }

    /// Moves performed operations into `out`, as many as fit; never blocks.
    pub(crate) fn reap(&self, out: &mut CompletionBuf) -> usize {
        move_into(&mut lock(&self.state).done, out)
    }

    /// Blocks, untimed, until `target` operations have been performed or
    /// the waker fires, then moves as many as fit into `out`. The caller
    /// keeps `target` at most what it has in flight and at most `out`'s
    /// room, so the wait always ends.
    pub(crate) fn wait(&self, target: usize, out: &mut CompletionBuf) -> usize {
        let mut st = lock(&self.state);
        while st.done.len() < target && !st.woken {
            st.want = target;
            st = wait(&self.ready, st);
        }
        st.want = 0;
        st.woken = false;
        move_into(&mut st.done, out)
    }

    /// [`Self::reap`] for a wait that returns at once (nothing to wait
    /// for): a pending wake is spent on it, so it cannot cut a later wait
    /// short.
    pub(crate) fn reap_spending_wake(&self, out: &mut CompletionBuf) -> usize {
        let mut st = lock(&self.state);
        st.woken = false;
        move_into(&mut st.done, out)
    }

    /// Ends the current or next [`Self::wait`] (the queue's waker). Never
    /// blocks beyond the lock; the notify follows the unlock.
    pub(crate) fn wake(&self) {
        let parked = {
            let mut st = lock(&self.state);
            let first = !st.woken;
            st.woken = true;
            // `want` is set exactly while the waiter is parked (or about to
            // park, under this lock); otherwise the next wait sees `woken`.
            first && st.want != 0
        };
        if parked {
            self.ready.notify_one();
        }
    }

    /// Posts an operation on `file`, performed (`None`: aborted, its file
    /// never taken), waking the waiter once its target is reached. The
    /// worker then looks for its next job, so the one this may free is
    /// taken.
    fn post(&self, file: Option<u64>, c: Completion, digest: Option<Digested>) {
        let mut st = lock(&self.state);
        if let Some(f) = file {
            st.release(f);
        }
        st.done.push((c, digest));
        let reached = st.want != 0 && st.done.len() >= st.want;
        if reached {
            st.want = 0;
        }
        drop(st);
        if reached {
            self.ready.notify_one();
        }
    }

    /// The next job and whether the queue is stopping (the job is then to
    /// be aborted, and its file is not marked); `None` once it is stopping
    /// and every queued job has been taken. Parks, untimed, while no job
    /// can be taken.
    fn next(&self) -> Option<(Job, bool)> {
        let mut st = lock(&self.state);
        loop {
            if st.stop {
                return st.jobs.pop_front().map(|j| (j, true));
            }
            if let Some(job) = st.take() {
                return Some((job, false));
            }
            st.parked += 1;
            st = wait(&self.work, st);
            st.parked -= 1;
        }
    }

    /// Drops every posted completion not reaped (the queue dropped, its
    /// workers joined), so their buffers go back now, not when the last
    /// waker goes.
    fn clear(&self) {
        let done = std::mem::take(&mut lock(&self.state).done);
        drop(done);
    }

    fn stop(&self) {
        let mut st = lock(&self.state);
        st.stop = true;
        drop(st);
        self.work.notify_all();
    }
}

fn move_into(done: &mut Vec<(Completion, Option<Digested>)>, out: &mut CompletionBuf) -> usize {
    let n = out.room().min(done.len());
    let mut added = 0;
    for (c, digest) in done.drain(..n) {
        // `n` is at most the room, so no push is refused.
        if out.push_digested(c, digest).is_ok() {
            added += 1;
        }
    }
    added
}

/// Performs `job` on the calling thread: its completion and digest.
fn perform(job: Job, status: &mut sys::FlushStatus) -> (Completion, Option<Digested>) {
    let Job {
        op,
        file: _,
        handle,
        flush,
        flush_mode,
        offset,
        mut buf,
        tag,
        digest,
    } = job;
    let result = match (op, handle.as_deref(), buf.as_mut()) {
        (Op::Flush, ..) => file::flush_data(flush.as_deref(), flush_mode, status).map(|()| 0),
        (Op::Write { dsync }, Some(h), Some(b)) => {
            match sys::write_at_sync(&h.handle, b.as_slice(), offset) {
                Ok(n) if dsync => {
                    file::flush_data(flush.as_deref(), flush_mode, status).map(|()| n)
                }
                r => r,
            }
        }
        (Op::Read, Some(h), Some(b)) => sys::read_at_sync(&h.handle, b.as_mut_slice(), offset),
        (Op::Write { .. } | Op::Read, ..) => Err(sys::win32(ERROR_INVALID_PARAMETER)),
    };
    // The handles go before the completion is visible: once it is, the job
    // holds nothing of the file (closed here if its opener let go).
    drop((handle, flush));
    let digested = digested(op, digest, buf.as_ref(), &result);
    (Completion { tag, buf, result }, digested)
}

/// `digest` over the bytes an operation transferred (contract 6): none for
/// a failure, a flush, or a count beyond the buffer.
fn digested(
    op: Op,
    digest: Option<Digest>,
    buf: Option<&IoBuf>,
    result: &RawResult<usize>,
) -> Option<Digested> {
    let (Some(d), Some(b), Ok(n)) = (digest, buf, result) else {
        return None;
    };
    if op == Op::Flush {
        return None;
    }
    b.as_slice().get(..*n).map(|bytes| d.apply(bytes))
}

/// A queued job completed without being performed (the queue dropped).
fn aborted(job: Job) -> Completion {
    Completion {
        tag: job.tag,
        buf: job.buf,
        result: Err(sys::win32(ERROR_OPERATION_ABORTED)),
    }
}

/// Aborts the process if dropped while its thread unwinds: a worker that
/// died holding a job would leave its queue waiting forever.
struct AbortOnPanic;

impl Drop for AbortOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            std::process::abort();
        }
    }
}

/// A worker's stack: it makes one system call (two for a durable write),
/// applies a digest and posts; the margin is for the panic path (hook and
/// backtrace) before the abort.
const WORKER_STACK: usize = 256 * 1024;

/// A pooled queue's worker threads and the state they share.
pub(crate) struct Workers {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
    /// The most it starts; lowered to what it has once one cannot be.
    max: usize,
}

impl core::fmt::Debug for Workers {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Workers")
            .field("threads", &self.threads.len())
            .finish_non_exhaustive()
    }
}

impl Workers {
    /// Starts a queue's first worker, with room for `depth` operations.
    ///
    /// # Errors
    ///
    /// The raw error when the thread cannot be started.
    pub(crate) fn start(depth: usize) -> RawResult<Self> {
        let max = depth.clamp(1, MAX_WORKERS);
        let mut w = Self {
            shared: Arc::new(Shared::new(depth)),
            threads: Vec::with_capacity(max),
            max,
        };
        w.add()?;
        Ok(w)
    }

    /// Starts one more worker.
    fn add(&mut self) -> RawResult<()> {
        let mine = Arc::clone(&self.shared);
        let thread = std::thread::Builder::new()
            .name("sio-win-pool".into())
            .stack_size(WORKER_STACK)
            .spawn(move || {
                let _fail_stop = AbortOnPanic;
                let mut status = sys::FlushStatus::new();
                while let Some((job, stopping)) = mine.next() {
                    if stopping {
                        mine.post(None, aborted(job), None);
                    } else {
                        let file = job.file;
                        let (c, d) = perform(job, &mut status);
                        mine.post(Some(file), c, d);
                    }
                }
            })
            .map_err(|e| {
                sys::win32(
                    e.raw_os_error()
                        .and_then(|c| u32::try_from(c).ok())
                        .unwrap_or(windows_sys::Win32::Foundation::ERROR_NOT_ENOUGH_MEMORY),
                )
            })?;
        self.threads.push(thread);
        Ok(())
    }

    /// Queues a job (never more than the depth, which the queue keeps),
    /// starting another worker when it could run now and none is free.
    pub(crate) fn push(&mut self, job: Job) {
        let short = self.shared.push(job, self.threads.len());
        if short && self.threads.len() < self.max && self.add().is_err() {
            // The ones there are perform every job, later.
            self.max = self.threads.len();
        }
    }

    /// The most operations it performs at once.
    pub(crate) fn max(&self) -> usize {
        self.max
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }
}

impl Drop for Workers {
    /// Stops the workers and joins them: when this returns every job has
    /// been performed or aborted and posted, and no handle or buffer is in
    /// use on a worker; the posts not reaped are dropped with the shared
    /// state.
    fn drop(&mut self) {
        self.shared.stop();
        for t in self.threads.drain(..) {
            // A panicking worker aborts the process, so the join returns
            // only after a clean exit.
            let _joined = t.join();
        }
        self.shared.clear();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn flush_job(tag: u64, file: u64) -> Job {
        Job {
            op: Op::Flush,
            file,
            handle: None,
            flush: None,
            flush_mode: FlushMode::Full,
            offset: 0,
            buf: None,
            tag,
            digest: None,
        }
    }

    /// Jobs on one file complete in submit order, one at a time, each once,
    /// on the one worker the queue started with.
    #[test]
    fn test_jobs_on_one_file_complete_in_submit_order() {
        let mut w = Workers::start(8).unwrap();
        for t in 0..8 {
            w.push(flush_job(t, 1));
        }
        let mut out = CompletionBuf::with_capacity(8);
        let mut got = 0;
        while got < 8 {
            got += w.shared().wait(8 - got, &mut out);
        }
        let tags: Vec<u64> = out.drain().map(|c| c.tag).collect();
        assert_eq!(tags, (0..8).collect::<Vec<_>>());
        assert_eq!(w.threads.len(), 1);
        assert_eq!(w.shared().reap(&mut CompletionBuf::with_capacity(1)), 0);
    }

    /// A wake ends a wait whose target is not reached, and is spent once.
    #[test]
    fn test_a_wake_ends_a_short_wait() {
        let w = Workers::start(2).unwrap();
        let s = Arc::clone(w.shared());
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            s.wake();
        });
        let mut out = CompletionBuf::with_capacity(2);
        assert_eq!(w.shared().wait(1, &mut out), 0);
        t.join().unwrap();
    }

    /// Dropped workers take every job queued, performed or aborted, and
    /// are joined: their threads hold nothing afterwards, and the completions
    /// not reaped are released with the drop, not when a waker goes.
    #[test]
    fn test_drop_completes_every_queued_job() {
        let mut w = Workers::start(4).unwrap();
        let s = Arc::clone(w.shared());
        for t in 0..4 {
            w.push(flush_job(t, t / 2));
        }
        drop(w);
        assert!(lock(&s.state).jobs.is_empty());
        assert_eq!(Arc::strong_count(&s), 1);
        assert_eq!(s.reap(&mut CompletionBuf::with_capacity(4)), 0);
    }

    /// The rule by itself, no thread: a file's jobs one at a time and in
    /// order, other files' meanwhile, and another worker asked for only when
    /// a job could run now and none is free for it.
    #[test]
    fn test_a_job_is_taken_only_when_its_file_is_free() {
        let s = Shared::new(8);
        // Files 1, 1, 2, 1, 3, with one worker started (not on a job yet).
        let short: Vec<bool> = [1, 1, 2, 1, 3]
            .iter()
            .zip(0..)
            .map(|(&file, tag)| s.push(flush_job(tag, file), 1))
            .collect();
        assert_eq!(short, [false, false, true, true, true]);
        let take = || lock(&s.state).take().map(|j| (j.tag, j.file));
        let done = |file| lock(&s.state).release(file);
        assert_eq!(take(), Some((0, 1)));
        // File 1's second and third wait for its first; 2 and 3 do not.
        assert_eq!(take(), Some((2, 2)));
        assert_eq!(take(), Some((4, 3)));
        assert_eq!(take(), None);
        // Three workers, all on jobs: one more for file 1 cannot run now,
        // one for file 4 could.
        assert!(!s.push(flush_job(5, 1), 3));
        done(2);
        assert_eq!(take(), None);
        done(1);
        assert_eq!(take(), Some((1, 1)));
        assert!(s.push(flush_job(6, 4), 2));
        done(1);
        assert_eq!(take(), Some((3, 1)));
        assert_eq!(take(), Some((6, 4)));
        done(1);
        assert_eq!(take(), Some((5, 1)));
        for f in [1, 3, 4] {
            done(f);
        }
        assert_eq!(take(), None);
        let st = lock(&s.state);
        assert_eq!((st.runnable, st.busy.len(), st.jobs.len()), (0, 0, 0));
    }
}
