//! The IOCP queue: overlapped `WriteFile` / `ReadFile` reaped from a
//! per-queue completion port.
//!
//! ## Port association
//!
//! A file object can be associated with one completion port only. Rather
//! than sharing one port between queues (whose threads would then reap each
//! other's packets) or restricting a file to one queue, every queue opens
//! its own handle to each file it touches with `ReOpenFile` (same file, no
//! path re-resolution, `NO_BUFFERING | OVERLAPPED`) and associates that
//! handle with its own port. Any number of queues may therefore submit to
//! the same file, and each reaps exactly its own completions. The per-file
//! handle is created on a file's first use by a queue (a setup event, not a
//! per-operation cost) and belongs to the file (`crate::file::QueueFile`):
//! it closes with the file, at the latest when the completion of the queue's
//! last operation on it is reaped, or when the queue drops or needs the entry for another
//! file. A handle kept longer would hold a replaced or removed file's blocks
//! and refuse openers that do not share writes.
//!
//! ## Synchronous completion
//!
//! Every per-queue handle has `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS` set, so
//! a `WriteFile` that returns `TRUE` has completed and will queue no packet:
//! the queue completes it inline. `ERROR_IO_PENDING` means a packet will
//! arrive. Any other synchronous failure is reported as a completion with
//! that error (not as a `submit` rejection), because the backend cannot
//! prove such a request never reached the device.
//!
//! ## `dsync` and `FlushData`
//!
//! Windows has no certified per-write durability flag (`WRITE_THROUGH`'s
//! FUA may be dropped below the API). A `dsync` write therefore performs
//! the write and then the file's data flush (`FlushMode`) before it is
//! reported complete; the flush runs inline where the completion is
//! observed (`submit` for a synchronous completion, `reap` / `wait`
//! otherwise). `FlushData` is synchronous and runs inside `submit`; its
//! completion is queued on an internal ready list.
//!
//! ## Pooled
//!
//! A queue of [`Owner::Pool`] uses no port: its operations run on worker
//! threads of its own, on synchronous handles, those on one file one at a
//! time in submit order (`crate::worker`, D-181, D-217), and complete into
//! an inbox the queue reaps. A write beyond a file's valid data length,
//! which NTFS performs inside `WriteFile` whatever the handle, then blocks a
//! worker, not the caller, and such writes to several files overlap.
//!
//! ## Lifetime
//!
//! Buffers are never touched or released while the kernel owns them.
//! Dropping a queue with operations in flight cancels them and then waits
//! for every completion packet before any buffer or handle is released (a
//! pooled queue: its workers finish the operations they are performing, the
//! others complete aborted, and the workers are joined).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use store_io_platform::{
    Completion, CompletionBuf, Digest, IoBuf, IoOp, Owner, Queue, QueueConfig, RawResult, Rejected,
    Wake,
};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_TOO_MANY_OPEN_FILES, GENERIC_READ,
    GENERIC_WRITE,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED};

use crate::file::{self, FileInner, FlushMode, QueueFile, WinFile};
use crate::sys::{self, Entries, Handle, Issued, Overlapped, Packet};
use crate::worker::{self, Job, Shared, Workers};

/// Files a queue knows at once.
const FILES_PER_QUEUE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Write { dsync: bool },
    Read,
    Flush,
}

#[derive(Debug)]
enum State {
    Free,
    InKernel,
    Ready(RawResult<usize>),
}

#[derive(Debug)]
struct Slot {
    ov: Overlapped,
    state: State,
    tag: u64,
    kind: Kind,
    buf: Option<IoBuf>,
    entry: usize,
}

#[derive(Debug)]
struct FileEntry {
    id: u64,
    file: Weak<FileInner>,
    /// This queue's handles to the file, alive while the file is open...
    own: Weak<QueueFile>,
    /// ...and held here while operations are in the kernel.
    held: Option<Arc<QueueFile>>,
    flush_mode: FlushMode,
    /// The flush's reusable status block (no allocation per flush).
    flush_status: sys::FlushStatus,
    in_flight: u32,
}

impl FileEntry {
    /// The handles, if the file is open or an operation holds them.
    fn own(&self) -> RawResult<Arc<QueueFile>> {
        self.held
            .clone()
            .or_else(|| self.own.upgrade())
            .ok_or(sys::win32(ERROR_INVALID_PARAMETER))
    }

    /// Whether its handles are closed, so that the entry serves nothing.
    fn is_closed(&self) -> bool {
        self.held.is_none() && self.own.strong_count() == 0
    }

    /// The file's data flush.
    fn flush(&mut self) -> RawResult<()> {
        let own = self.own()?;
        file::flush_data(
            own.flush.as_deref(),
            self.flush_mode,
            &mut self.flush_status,
        )
    }
}

impl Drop for FileEntry {
    fn drop(&mut self) {
        if let Some(file) = self.file.upgrade() {
            file.forget(&self.own);
        }
    }
}

/// The queue's completion port, shared with its wakers so that a wake can
/// never post to a closed (and possibly reused) handle.
#[derive(Debug)]
struct Port {
    handle: Handle,
    /// A wake packet is posted and not yet collected. At most one is ever
    /// outstanding, so wakes sent while the queue is idle do not pile up in
    /// the port (kernel memory) or cut later waits short.
    wake_posted: AtomicBool,
}

/// A pooled queue's synchronous handle to a file, which the file owns: it
/// is closed with the file once no job holds it, and with this queue.
#[derive(Debug)]
struct Kept {
    id: u64,
    file: Weak<FileInner>,
    own: Weak<QueueFile>,
}

impl Drop for Kept {
    fn drop(&mut self) {
        if let Some(file) = self.file.upgrade() {
            file.forget(&self.own);
        }
    }
}

/// A pooled queue's state (`Owner::Pool`, D-181).
#[derive(Debug)]
struct Pooled {
    workers: Workers,
    depth: usize,
    /// Submitted and not yet reaped (some may be posted in the inbox).
    in_flight: usize,
    /// This queue's synchronous handle to each file it has used.
    files: Vec<Kept>,
}

impl Pooled {
    /// This queue's synchronous handle to `file`, opened on first use. A
    /// full table loses its closed files, then its oldest handle (queued
    /// jobs hold their own).
    fn handle_for(&mut self, file: &WinFile) -> RawResult<Arc<QueueFile>> {
        let known = self.files.iter().find(|k| k.id == file.id());
        if let Some(h) = known.and_then(|k| k.own.upgrade()) {
            return Ok(h);
        }
        let access = if file.is_writable() {
            GENERIC_READ | GENERIC_WRITE
        } else {
            GENERIC_READ
        };
        let handle = sys::reopen(
            file.handle(),
            access,
            sys::SHARE_ALL,
            FILE_FLAG_NO_BUFFERING,
        )?;
        if self.files.len() >= FILES_PER_QUEUE {
            self.files.retain(|k| k.own.strong_count() > 0);
        }
        if self.files.len() >= FILES_PER_QUEUE {
            drop(self.files.remove(0));
        }
        let own = file.keep(handle);
        let h = own.upgrade().ok_or(sys::win32(ERROR_INVALID_PARAMETER))?;
        self.files.push(Kept {
            id: file.id(),
            file: Arc::downgrade(&file.inner),
            own,
        });
        Ok(h)
    }

    fn submit(
        &mut self,
        op: IoOp<'_, WinFile>,
        tag: u64,
        digest: Option<Digest>,
    ) -> Result<(), Rejected> {
        if self.in_flight >= self.depth {
            let buf = match op {
                IoOp::Write { buf, .. } | IoOp::Read { buf, .. } => Some(buf),
                IoOp::FlushData { .. } => None,
            };
            return Err(Rejected { buf, raw: None });
        }
        let job = match op {
            IoOp::Write {
                file,
                offset,
                buf,
                dsync,
            } => {
                if !file.is_writable() {
                    return Err(WinQueue::reject(Some(buf), ERROR_ACCESS_DENIED));
                }
                if u32::try_from(buf.len()).is_err() {
                    return Err(WinQueue::reject(Some(buf), ERROR_INVALID_PARAMETER));
                }
                let handle = match self.handle_for(file) {
                    Ok(h) => h,
                    Err(raw) => {
                        return Err(Rejected {
                            buf: Some(buf),
                            raw: Some(raw),
                        });
                    }
                };
                Job {
                    op: worker::Op::Write { dsync },
                    file: file.id(),
                    handle: Some(handle),
                    flush: file.flush_handle().cloned(),
                    flush_mode: file.flush_mode(),
                    offset,
                    buf: Some(buf),
                    tag,
                    digest,
                }
            }
            IoOp::Read { file, offset, buf } => {
                if u32::try_from(buf.len()).is_err() {
                    return Err(WinQueue::reject(Some(buf), ERROR_INVALID_PARAMETER));
                }
                let handle = match self.handle_for(file) {
                    Ok(h) => h,
                    Err(raw) => {
                        return Err(Rejected {
                            buf: Some(buf),
                            raw: Some(raw),
                        });
                    }
                };
                Job {
                    op: worker::Op::Read,
                    file: file.id(),
                    handle: Some(handle),
                    flush: None,
                    flush_mode: file.flush_mode(),
                    offset,
                    buf: Some(buf),
                    tag,
                    digest,
                }
            }
            IoOp::FlushData { file } => {
                if !file.is_writable() {
                    return Err(WinQueue::reject(None, ERROR_ACCESS_DENIED));
                }
                Job {
                    op: worker::Op::Flush,
                    file: file.id(),
                    handle: None,
                    flush: file.flush_handle().cloned(),
                    flush_mode: file.flush_mode(),
                    offset: 0,
                    buf: None,
                    tag,
                    digest: None,
                }
            }
        };
        self.in_flight += 1;
        self.workers.push(job);
        Ok(())
    }
}

/// A per-thread IOCP submission queue, or a pooled one (see the module
/// docs).
#[derive(Debug)]
pub struct WinQueue {
    port: Arc<Port>,
    /// A wake packet arrived: the current or next `wait` returns.
    woken: bool,
    slots: Box<[Slot]>,
    free: Vec<u32>,
    ready: VecDeque<u32>,
    entries: Entries,
    files: Vec<Option<FileEntry>>,
    kernel_pending: usize,
    draining: bool,
    /// `Owner::Pool`: the workers that perform every operation.
    pooled: Option<Pooled>,
}

impl WinQueue {
    pub(crate) fn new(cfg: QueueConfig) -> RawResult<Self> {
        let depth = cfg.depth.max(1) as usize;
        let pooled = match cfg.owner {
            Owner::Pool => Some(Pooled {
                workers: Workers::start(depth)?,
                depth,
                in_flight: 0,
                files: Vec::with_capacity(FILES_PER_QUEUE),
            }),
            _ => None,
        };
        // A pooled queue's operations never use the port's slots.
        let slots_n = if pooled.is_some() { 0 } else { depth };
        let port = Arc::new(Port {
            handle: sys::create_port()?,
            wake_posted: AtomicBool::new(false),
        });
        let slots: Vec<Slot> = (0..slots_n)
            .map(|_| Slot {
                ov: Overlapped::new(),
                state: State::Free,
                tag: 0,
                kind: Kind::Flush,
                buf: None,
                entry: 0,
            })
            .collect();
        Ok(Self {
            port,
            woken: false,
            slots: slots.into_boxed_slice(),
            free: (0..slots_n as u32).rev().collect(),
            ready: VecDeque::with_capacity(slots_n),
            // One more than the depth: a poll then always reaches a wake
            // packet queued behind a full queue's completions.
            entries: Entries::new(slots_n + 1),
            files: Vec::with_capacity(if pooled.is_some() { 0 } else { FILES_PER_QUEUE }),
            kernel_pending: 0,
            draining: false,
            pooled,
        })
    }

    /// Operations whose packets the kernel still owes.
    #[must_use]
    pub fn kernel_pending(&self) -> usize {
        self.kernel_pending
    }

    /// Files this queue currently holds its own handle to.
    #[must_use]
    pub fn open_files(&self) -> usize {
        let open = |e: &&FileEntry| !e.is_closed();
        match &self.pooled {
            Some(p) => p.files.iter().filter(|k| k.own.strong_count() > 0).count(),
            None => self.files.iter().flatten().filter(open).count(),
        }
    }

    /// Index of this queue's handle for `file`, opening it on first use.
    fn entry_for(&mut self, file: &WinFile) -> RawResult<usize> {
        if let Some(i) = self
            .files
            .iter()
            .position(|e| e.as_ref().is_some_and(|e| e.id == file.id()))
        {
            return Ok(i);
        }
        let unused = |e: &Option<FileEntry>| e.as_ref().is_none_or(FileEntry::is_closed);
        let slot = match self.files.iter().position(unused) {
            Some(i) => i,
            None if self.files.len() < FILES_PER_QUEUE => {
                self.files.push(None);
                self.files.len() - 1
            }
            None => {
                let idle = self
                    .files
                    .iter()
                    .position(|e| e.as_ref().is_some_and(|e| e.in_flight == 0))
                    .ok_or(sys::win32(ERROR_TOO_MANY_OPEN_FILES))?;
                self.files[idle] = None;
                idle
            }
        };
        let access = if file.is_writable() {
            GENERIC_READ | GENERIC_WRITE
        } else {
            GENERIC_READ
        };
        let handle = sys::reopen(
            file.handle(),
            access,
            sys::SHARE_ALL,
            FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED,
        )?;
        sys::associate(&handle, &self.port.handle, 0)?;
        self.files[slot] = Some(FileEntry {
            id: file.id(),
            file: Arc::downgrade(&file.inner),
            own: file.keep(handle),
            held: None,
            flush_mode: file.flush_mode(),
            flush_status: sys::FlushStatus::new(),
            in_flight: 0,
        });
        Ok(slot)
    }

    fn entry(&self, i: usize) -> Option<&FileEntry> {
        self.files.get(i).and_then(Option::as_ref)
    }

    fn entry_mut(&mut self, i: usize) -> Option<&mut FileEntry> {
        self.files.get_mut(i).and_then(Option::as_mut)
    }

    /// Fills a free slot, or hands the buffer back when the queue is full.
    fn take_slot(
        &mut self,
        tag: u64,
        kind: Kind,
        buf: Option<IoBuf>,
        entry: usize,
        offset: u64,
    ) -> Result<usize, Rejected> {
        let Some(idx) = self.free.pop() else {
            return Err(Rejected { buf, raw: None });
        };
        let s = &mut self.slots[idx as usize];
        s.ov.reset(offset);
        s.state = State::InKernel;
        s.tag = tag;
        s.kind = kind;
        s.buf = buf;
        s.entry = entry;
        Ok(idx as usize)
    }

    /// Records the outcome of an issue call through `own`.
    fn settle(&mut self, idx: usize, own: Arc<QueueFile>, outcome: Issued) {
        match outcome {
            Issued::Pending => {
                self.kernel_pending += 1;
                if let Some(Some(e)) = self.files.get_mut(self.slots[idx].entry) {
                    e.in_flight += 1;
                    e.held = Some(own);
                }
            }
            Issued::Done(n) => self.finish(idx, Ok(n)),
            Issued::Failed(e) => self.finish(idx, Err(e)),
        }
    }

    /// Completes a slot: the trailing flush of a `dsync` write, then the
    /// ready list.
    fn finish(&mut self, idx: usize, result: RawResult<usize>) {
        let result = match (self.slots[idx].kind, result) {
            (Kind::Write { dsync: true }, Ok(n)) if !self.draining => {
                match self.entry_mut(self.slots[idx].entry) {
                    Some(e) => e.flush().map(|()| n),
                    None => Err(sys::win32(ERROR_INVALID_PARAMETER)),
                }
            }
            (_, r) => r,
        };
        self.slots[idx].state = State::Ready(result);
        self.ready.push_back(idx as u32);
    }

    /// Resolves reaped packets to their slots.
    fn process(&mut self, n: usize) {
        let base = self.slots.as_ptr() as usize;
        let stride = size_of::<Slot>();
        for i in 0..n {
            let Some(Packet {
                overlapped,
                status,
                bytes,
            }) = self.entries.get(i)
            else {
                break;
            };
            // A wake packet (no OVERLAPPED): never an I/O completion.
            if overlapped == 0 {
                self.woken = true;
                self.port.wake_posted.store(false, Ordering::Release);
                continue;
            }
            let idx = overlapped.wrapping_sub(base) / stride;
            let Some(slot) = self.slots.get(idx) else {
                continue;
            };
            if slot.ov.as_ptr() as usize != overlapped || !matches!(slot.state, State::InKernel) {
                continue;
            }
            let entry = slot.entry;
            let result = if status >= 0 {
                Ok(bytes as usize)
            } else {
                match self.entry(entry).and_then(|e| e.held.as_ref()) {
                    Some(own) => sys::completed_result(&own.handle, &slot.ov),
                    None => Err(sys::nt(status)),
                }
            };
            self.kernel_pending = self.kernel_pending.saturating_sub(1);
            // A durable write's flush still needs the handles.
            self.finish(idx, result);
            if let Some(Some(e)) = self.files.get_mut(entry) {
                e.in_flight = e.in_flight.saturating_sub(1);
                if e.in_flight == 0 {
                    e.held = None;
                }
            }
        }
    }

    /// Moves ready completions into `out` while it has room.
    fn drain_ready(&mut self, out: &mut CompletionBuf) -> usize {
        let mut added = 0;
        while out.room() > 0 {
            let Some(idx) = self.ready.pop_front() else {
                break;
            };
            let s = &mut self.slots[idx as usize];
            let result = match core::mem::replace(&mut s.state, State::Free) {
                State::Ready(r) => r,
                State::Free | State::InKernel => Err(sys::win32(ERROR_INVALID_PARAMETER)),
            };
            let c = Completion {
                tag: s.tag,
                buf: s.buf.take(),
                result,
            };
            self.free.push(idx);
            // `room() > 0` was checked, so the push is accepted.
            if let Err(c) = out.push(c) {
                drop(c);
                break;
            }
            added += 1;
        }
        added
    }

    fn reject(buf: Option<IoBuf>, code: u32) -> Rejected {
        Rejected {
            buf,
            raw: Some(sys::win32(code)),
        }
    }
}

/// Ends a [`WinQueue`]'s wait from another thread (D-083): a packet with no
/// `OVERLAPPED` posted to the queue's port, at most one at a time. If the
/// kernel refuses the post (out of non-paged memory), the next wake tries
/// again; until then the waiter returns at its next completion.
#[derive(Clone)]
pub struct WinWaker(Wakes);

#[derive(Clone)]
enum Wakes {
    Port(Arc<Port>),
    /// A pooled queue's inbox (D-181).
    Pooled(Arc<Shared>),
}

impl core::fmt::Debug for WinWaker {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("WinWaker")
    }
}

impl Wake for WinWaker {
    fn wake(&self) {
        match &self.0 {
            Wakes::Port(port) => {
                if !port.wake_posted.swap(true, Ordering::AcqRel) && !sys::post_wake(&port.handle) {
                    port.wake_posted.store(false, Ordering::Release);
                }
            }
            Wakes::Pooled(shared) => shared.wake(),
        }
    }
}

impl Queue for WinQueue {
    type File = WinFile;
    type Waker = WinWaker;

    fn submit(&mut self, op: IoOp<'_, WinFile>, tag: u64) -> Result<(), Rejected> {
        if let Some(p) = &mut self.pooled {
            return p.submit(op, tag, None);
        }
        match op {
            IoOp::Write {
                file,
                offset,
                buf,
                dsync,
            } => {
                if !file.is_writable() {
                    return Err(Self::reject(Some(buf), ERROR_ACCESS_DENIED));
                }
                let Ok(len) = u32::try_from(buf.len()) else {
                    return Err(Self::reject(Some(buf), ERROR_INVALID_PARAMETER));
                };
                let entry = match self.entry_for(file) {
                    Ok(e) => e,
                    Err(raw) => {
                        return Err(Rejected {
                            buf: Some(buf),
                            raw: Some(raw),
                        });
                    }
                };
                let idx = self.take_slot(tag, Kind::Write { dsync }, Some(buf), entry, offset)?;
                let slot = &self.slots[idx];
                let own = self.entry(entry).and_then(|e| e.own().ok());
                let (Some(own), Some(b)) = (own, slot.buf.as_ref()) else {
                    self.free.push(idx as u32);
                    return Err(Self::reject(
                        self.slots[idx].buf.take(),
                        ERROR_INVALID_PARAMETER,
                    ));
                };
                // SAFETY: the buffer lives in the slot and the record in the
                // boxed slot table; neither moves or is released until the
                // operation completes (`settle` / `process`); `len == buf.len()`.
                let outcome = unsafe { sys::write_file(&own.handle, b.as_ptr(), len, &slot.ov) };
                self.settle(idx, own, outcome);
                Ok(())
            }
            IoOp::Read { file, offset, buf } => {
                let Ok(len) = u32::try_from(buf.len()) else {
                    return Err(Self::reject(Some(buf), ERROR_INVALID_PARAMETER));
                };
                let entry = match self.entry_for(file) {
                    Ok(e) => e,
                    Err(raw) => {
                        return Err(Rejected {
                            buf: Some(buf),
                            raw: Some(raw),
                        });
                    }
                };
                let idx = self.take_slot(tag, Kind::Read, Some(buf), entry, offset)?;
                let own = self.entry(entry).and_then(|e| e.own().ok());
                let slot = &mut self.slots[idx];
                let (Some(own), Some(b)) = (own, slot.buf.as_mut()) else {
                    let buf = slot.buf.take();
                    self.free.push(idx as u32);
                    return Err(Self::reject(buf, ERROR_INVALID_PARAMETER));
                };
                // SAFETY: as for the write; only the kernel touches the buffer
                // until the completion is observed.
                let outcome = unsafe { sys::read_file(&own.handle, b.as_mut_ptr(), len, &slot.ov) };
                self.settle(idx, own, outcome);
                Ok(())
            }
            IoOp::FlushData { file } => {
                if !file.is_writable() {
                    return Err(Self::reject(None, ERROR_ACCESS_DENIED));
                }
                let entry = match self.entry_for(file) {
                    Ok(e) => e,
                    Err(raw) => {
                        return Err(Rejected {
                            buf: None,
                            raw: Some(raw),
                        });
                    }
                };
                let idx = self.take_slot(tag, Kind::Flush, None, entry, 0)?;
                let result = match self.entry_mut(entry) {
                    Some(e) => e.flush().map(|()| 0),
                    None => Err(sys::win32(ERROR_INVALID_PARAMETER)),
                };
                self.finish(idx, result);
                Ok(())
            }
        }
    }

    /// A pooled queue applies `digest` on the operation's worker, right after the
    /// transfer (D-180, D-181); the port queue reports none (the caller
    /// digests the returned buffer itself).
    fn submit_digested(
        &mut self,
        op: IoOp<'_, WinFile>,
        tag: u64,
        digest: Digest,
    ) -> Result<(), Rejected> {
        match &mut self.pooled {
            Some(p) => p.submit(op, tag, Some(digest)),
            None => self.submit(op, tag),
        }
    }

    fn reap(&mut self, out: &mut CompletionBuf) -> usize {
        if let Some(p) = &mut self.pooled {
            let n = p.workers.shared().reap(out);
            p.in_flight -= n;
            return n;
        }
        let mut added = self.drain_ready(out);
        if self.kernel_pending > 0 && out.room() > 0 {
            // A failed poll is not lost: `wait` reports the port error.
            if let Ok(n) = sys::get_queued(&self.port.handle, &mut self.entries, false) {
                self.process(n);
            }
            added += self.drain_ready(out);
        }
        added
    }

    fn wait(&mut self, min: usize, out: &mut CompletionBuf) -> RawResult<usize> {
        if let Some(p) = &mut self.pooled {
            // Never wait for more than is in flight or fits in `out`, so a
            // wait always ends.
            let target = min.min(p.in_flight).min(out.room());
            let n = if target == 0 {
                // Returns at once: a pending wake is spent here.
                p.workers.shared().reap_spending_wake(out)
            } else {
                p.workers.shared().wait(target, out)
            };
            p.in_flight -= n;
            return Ok(n);
        }
        let mut added = self.drain_ready(out);
        // A wake that arrived during a reap or an earlier wait's collection
        // ends this wait.
        while !std::mem::take(&mut self.woken)
            && added < min
            && out.room() > 0
            && self.kernel_pending > 0
        {
            let n = sys::get_queued(&self.port.handle, &mut self.entries, true)?;
            self.process(n);
            added += self.drain_ready(out);
        }
        // A wake packet still in the port (posted while nothing was pending,
        // or after the last packet this wait took) is spent here, on this
        // wait, so it cannot cut a later one short.
        if self.port.wake_posted.load(Ordering::Acquire) {
            if let Ok(n) = sys::get_queued(&self.port.handle, &mut self.entries, false) {
                self.process(n);
                added += self.drain_ready(out);
            }
            self.woken = false;
        }
        Ok(added)
    }

    fn in_flight(&self) -> usize {
        match &self.pooled {
            Some(p) => p.in_flight,
            None => self.slots.len() - self.free.len(),
        }
    }

    fn waker(&self) -> WinWaker {
        WinWaker(match &self.pooled {
            Some(p) => Wakes::Pooled(Arc::clone(p.workers.shared())),
            None => Wakes::Port(Arc::clone(&self.port)),
        })
    }

    /// The most operations a pooled queue performs at once (each file's one
    /// at a time); `None` for the port queue.
    fn workers(&self) -> Option<usize> {
        self.pooled.as_ref().map(|p| p.workers.max())
    }
}

impl Drop for WinQueue {
    fn drop(&mut self) {
        if self.kernel_pending == 0 {
            return;
        }
        self.draining = true;
        for e in self.files.iter().flatten() {
            if let Some(own) = &e.held {
                sys::cancel_io(&own.handle);
            }
        }
        while self.kernel_pending > 0 {
            match sys::get_queued(&self.port.handle, &mut self.entries, true) {
                Ok(n) => self.process(n),
                Err(_) => {
                    // The port cannot be waited on: buffers and handles the
                    // kernel may still write to are leaked rather than freed.
                    let slots = core::mem::replace(&mut self.slots, Vec::new().into_boxed_slice());
                    core::mem::forget(slots);
                    let files = core::mem::take(&mut self.files);
                    core::mem::forget(files);
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A wake from another thread ends a wait that is blocked in the port
    /// (an operation counted in the kernel, none completing): the wait
    /// returns, having added nothing. Without a working waker it would block
    /// forever.
    #[test]
    fn test_a_wake_ends_a_blocked_wait() {
        let mut q = WinQueue::new(QueueConfig::default()).unwrap();
        // Pretend one operation is in the kernel, so `wait` blocks on the
        // port; nothing will ever complete it.
        q.kernel_pending = 1;
        let w = q.waker();
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            w.wake();
        });
        let mut out = CompletionBuf::with_capacity(4);
        assert_eq!(q.wait(1, &mut out).unwrap(), 0);
        t.join().unwrap();
        q.kernel_pending = 0;
    }

    /// A file loses a queue's handle when the queue drops, or needs the
    /// place for another file; other queues' stay.
    #[test]
    fn test_a_file_loses_the_handles_of_a_queue_done_with_it() {
        let base = std::env::temp_dir().join(format!("sio-win-queues-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let open = |n: usize| {
            let path = base.join(format!("f{n}"));
            WinFile::open(&path, store_io_platform::FileMode::ReadWrite, true).unwrap()
        };
        let mut a = WinQueue::new(QueueConfig::default()).unwrap();
        let mut b = WinQueue::new(QueueConfig::default()).unwrap();
        let files: Vec<WinFile> = (0..=FILES_PER_QUEUE).map(open).collect();
        for f in &files {
            let _at = a.entry_for(f).unwrap();
        }
        let _at = b.entry_for(&files[1]).unwrap();
        let held = |i: usize| files[i].inner.queues();
        assert_eq!((held(0), held(1), held(FILES_PER_QUEUE)), (0, 2, 1));
        assert_eq!(a.open_files(), FILES_PER_QUEUE);
        drop(a);
        assert_eq!((held(0), held(1), held(FILES_PER_QUEUE)), (0, 1, 0));
        drop((b, files));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A pooled queue likewise: a file closed with nothing of it under way
    /// is held by no worker and no table, and a queue dropped takes its
    /// handles from the files still open.
    #[test]
    fn test_a_pooled_queue_keeps_no_closed_file_open() {
        let base = std::env::temp_dir().join(format!("sio-win-kept-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let open = |n: usize| {
            let path = base.join(format!("f{n}"));
            WinFile::open(&path, store_io_platform::FileMode::ReadWrite, true).unwrap()
        };
        let mut q = Pooled {
            workers: Workers::start(1).unwrap(),
            depth: 1,
            in_flight: 0,
            files: Vec::new(),
        };
        let files: Vec<WinFile> = (0..=FILES_PER_QUEUE).map(open).collect();
        for f in &files {
            let h = q.handle_for(f).unwrap();
            assert!(Arc::ptr_eq(&h, &q.handle_for(f).unwrap()));
        }
        let held: Vec<usize> = files.iter().map(|f| f.inner.queues()).collect();
        assert_eq!((held[0], held[1], held[FILES_PER_QUEUE]), (0, 1, 1));
        let open_now = |q: &Pooled| q.files.iter().filter(|k| k.own.strong_count() > 0).count();
        assert_eq!(open_now(&q), FILES_PER_QUEUE);
        let last = files.into_iter().next_back().unwrap();
        // Every other file closed: only the last one's handle is left.
        assert_eq!(open_now(&q), 1);
        // A full table gives up its closed files' places first: the oldest
        // one's handle stays while its file is open.
        let mut more: Vec<WinFile> = (100..99 + FILES_PER_QUEUE).map(open).collect();
        for f in &more {
            let _h = q.handle_for(f).unwrap();
        }
        assert_eq!((open_now(&q), last.inner.queues()), (FILES_PER_QUEUE, 1));
        drop(more.pop());
        let newest = open(99);
        let _h = q.handle_for(&newest).unwrap();
        assert_eq!((last.inner.queues(), newest.inner.queues()), (1, 1));
        drop((more, newest));
        drop(q);
        assert_eq!(last.inner.queues(), 0);
        drop(last);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
