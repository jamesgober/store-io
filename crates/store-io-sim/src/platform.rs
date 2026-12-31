//! [`SimPlatform`]: the simulator behind the `store-io-platform` traits.
//!
//! Operations take effect when they **complete**, not when they are
//! submitted, so a write that is still in a queue at a crash never reached the
//! device. With `reorder` enabled, [`Queue::reap`] completes a seeded random
//! subset of in-flight operations in a seeded random order.
//!
//! Data files behave as direct I/O: a read or write whose offset or length is
//! not a multiple of the logical block, or whose buffer is not 4096-aligned,
//! completes with `EINVAL` and never reaches the device, as `O_DIRECT` and
//! `FILE_FLAG_NO_BUFFERING` do.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use store_io_core::error::{OsError, OsErrorSource};
use store_io_core::evidence::{Bus, Evidence, FsKind, OsCacheMode, PlatformKind, Privilege, Tri};
use store_io_platform::{
    Completion, CompletionBuf, DeviceIdentity, Digest, FileIdentity, FileMode, FileName, HeldWrite,
    IoBuf, IoOp, Performed, Platform, Queue, QueueConfig, RangeState, RawResult, Rejected,
    ReleaseHow, Wake,
};

use crate::world::{DeviceKind, EBADF, EINVAL, EIO, FileId, SimConfig, World};

/// Shared handle to a simulated world.
#[derive(Clone, Debug)]
pub struct SimPlatform {
    world: Arc<Mutex<World>>,
}

pub(crate) fn lock(w: &Mutex<World>) -> MutexGuard<'_, World> {
    // A panic while holding the lock is a test failure already; keep going so
    // the failure is reported by the test, not hidden behind a poison error.
    w.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl SimPlatform {
    /// Creates a platform over a fresh world.
    #[must_use]
    pub fn new(cfg: SimConfig) -> Self {
        Self {
            world: Arc::new(Mutex::new(World::new(cfg))),
        }
    }

    /// Runs `f` with exclusive access to the world (inspect, arm faults, crash).
    pub fn with_world<R>(&self, f: impl FnOnce(&mut World) -> R) -> R {
        f(&mut lock(&self.world))
    }

    /// A platform over a deep copy of this world, for tests that build a
    /// fixture once and run each case on a copy of it: independent from
    /// here on in both directions; its files, faults, clock, trace and
    /// random state as this world's now (it goes on exactly as this world
    /// would); a fresh world id (so its volumes, and the device groups and
    /// file identities built on them, are its own); no probe set. Evidence
    /// set explicitly in the world's [`SimConfig`] is copied as it is: a
    /// device identity a test built from this world's `identity_scope()`
    /// still names this world's volume, not the fork's, so a fork shares a
    /// device group only through such evidence (a fixture that needs its
    /// own group sets none).
    ///
    /// # Panics
    ///
    /// If any handle of this world is open (a file, directory, lock or
    /// queue, which holds any I/O in flight): a handle would belong to one
    /// world only. Drop every store, sink, source and queue first.
    #[must_use]
    pub fn fork(&self) -> Self {
        let w = lock(&self.world);
        let open = w.live_handles();
        assert!(
            open == 0,
            "SimPlatform::fork: {open} handles of this world are open (files, \
             directories, locks or queues): drop every store, sink, source and \
             queue before forking"
        );
        Self {
            world: Arc::new(Mutex::new(w.forked())),
        }
    }
}

/// An open simulated file. Invalid after a crash.
#[derive(Debug)]
pub struct SimFile {
    _live: crate::world::Live,
    id: FileId,
    epoch: u64,
    /// This handle's serial (`World::next_open`): a handle open when its
    /// device was lost fails every operation (`World::crash_device`).
    opened: u64,
    writable: bool,
}

impl SimFile {
    /// The file's id in the world.
    #[must_use]
    pub fn id(&self) -> FileId {
        self.id
    }

    fn check(&self, w: &World, write: bool) -> RawResult<()> {
        if w.epoch() != self.epoch || (write && !self.writable) {
            Err(EBADF)
        } else if w.handle_lost(self.id, self.opened) {
            Err(EIO)
        } else {
            Ok(())
        }
    }
}

/// An open simulated directory.
#[derive(Debug, Clone)]
pub struct SimDir {
    _live: crate::world::Live,
    path: PathBuf,
    /// This handle's serial: a handle open when its directory's device was
    /// lost fails every operation (`World::crash_device`).
    opened: u64,
}

impl SimDir {
    fn check(&self, w: &World) -> RawResult<()> {
        if w.dir_lost(&self.path, self.opened) {
            Err(EIO)
        } else {
            Ok(())
        }
    }
}

/// A held simulated ownership lock.
#[derive(Debug)]
pub struct SimLock {
    _live: crate::world::Live,
    world: Arc<Mutex<World>>,
    file: FileId,
    epoch: u64,
}

impl Drop for SimLock {
    fn drop(&mut self) {
        let mut w = lock(&self.world);
        if w.epoch() == self.epoch {
            w.unlock(self.file);
        }
    }
}

enum Pending {
    Write {
        file: FileId,
        epoch: u64,
        opened: u64,
        offset: u64,
        buf: IoBuf,
        dsync: bool,
    },
    Read {
        file: FileId,
        epoch: u64,
        opened: u64,
        offset: u64,
        buf: IoBuf,
    },
    Flush {
        file: FileId,
        epoch: u64,
        opened: u64,
        cover: u64,
    },
}

/// A simulated per-thread queue.
pub struct SimQueue {
    _live: crate::world::Live,
    world: Arc<Mutex<World>>,
    /// Each operation in flight: its tag, its effect, and the digest asked
    /// of its bytes (D-180).
    in_flight: Vec<(u64, Pending, Option<Digest>)>,
    depth: usize,
    woken: Arc<AtomicBool>,
}

/// Ends a [`SimQueue`]'s wait from another thread (D-083): the next wait sees
/// the flag and does only what `reap` does, then returns. (A simulated wait
/// never blocks, so a wake always ends the next wait, not one in progress.)
#[derive(Debug, Clone)]
pub struct SimWaker(Arc<AtomicBool>);

impl Wake for SimWaker {
    fn wake(&self) {
        self.0.store(true, Ordering::Release);
    }
}

impl SimQueue {
    /// Every completion ready now ([`Queue::reap`] when not held back,
    /// and `wait`'s).
    fn reap_now(&mut self, out: &mut CompletionBuf) -> usize {
        let mut w = lock(&self.world);
        let reorder = w.config().reorder;
        let mut added = 0;
        let mut i = 0;
        while i < self.in_flight.len() && out.room() > 0 {
            let pick = if reorder {
                if !w.rng().chance(500_000) {
                    i += 1;
                    continue;
                }
                i
            } else {
                0
            };
            let (tag, p, d) = self.in_flight.remove(pick);
            let c = complete(&mut w, tag, p);
            let digested = w.digest(d, &c);
            // The loop checked room() > 0 before completing, so the push
            // cannot be refused.
            if out.push_digested(c, digested).is_err() {
                break;
            }
            added += 1;
            if !reorder {
                i = 0;
            }
        }
        added
    }

    /// The first of the checks `submit` makes: the submit probe, the step
    /// (its power cut), then room. `Err(None)`: no room.
    fn admit(&mut self) -> Result<(), Option<OsError>> {
        enter(&self.world).map_err(Some)?;
        if self.in_flight.len() >= self.depth {
            return Err(None);
        }
        Ok(())
    }

    /// The checks `submit` makes (the submit probe first, then room, the
    /// injected submission fault, the file): the operation as it will
    /// complete, or its refusal.
    fn accept(&mut self, op: IoOp<'_, SimFile>) -> Result<Pending, Rejected> {
        if let Err(raw) = self.admit() {
            let buf = match op {
                IoOp::Write { buf, .. } | IoOp::Read { buf, .. } => Some(buf),
                IoOp::FlushData { .. } => None,
            };
            return Err(Rejected { buf, raw });
        }
        let mut w = lock(&self.world);
        let pending = match op {
            IoOp::Write {
                file,
                offset,
                buf,
                dsync,
            } => {
                if let Some(e) = w.submit_fails() {
                    return Err(Rejected {
                        buf: Some(buf),
                        raw: Some(e),
                    });
                }
                if let Err(e) = file.check(&w, true) {
                    return Err(Rejected {
                        buf: Some(buf),
                        raw: Some(e),
                    });
                }
                Pending::Write {
                    file: file.id,
                    epoch: file.epoch,
                    opened: file.opened,
                    offset,
                    buf,
                    dsync,
                }
            }
            IoOp::Read { file, offset, buf } => {
                if let Err(e) = file.check(&w, false) {
                    return Err(Rejected {
                        buf: Some(buf),
                        raw: Some(e),
                    });
                }
                Pending::Read {
                    file: file.id,
                    epoch: file.epoch,
                    opened: file.opened,
                    offset,
                    buf,
                }
            }
            IoOp::FlushData { file } => {
                if let Err(e) = file.check(&w, true) {
                    return Err(Rejected {
                        buf: None,
                        raw: Some(e),
                    });
                }
                // The flush covers exactly what completed before this instant.
                Pending::Flush {
                    file: file.id,
                    epoch: file.epoch,
                    opened: file.opened,
                    cover: w.flush_cover(),
                }
            }
        };
        Ok(pending)
    }
}

impl Queue for SimQueue {
    type File = SimFile;
    type Waker = SimWaker;

    fn submit(&mut self, op: IoOp<'_, SimFile>, tag: u64) -> Result<(), Rejected> {
        let pending = self.accept(op)?;
        self.in_flight.push((tag, pending, None));
        Ok(())
    }

    /// The digest is applied at completion, as a backend's worker applies
    /// it right after the transfer ([`crate::World::set_digests`]).
    fn submit_digested(
        &mut self,
        op: IoOp<'_, SimFile>,
        tag: u64,
        digest: Digest,
    ) -> Result<(), Rejected> {
        let pending = self.accept(op)?;
        self.in_flight.push((tag, pending, Some(digest)));
        Ok(())
    }

    /// With [`crate::SimConfig::inline`] and nothing in flight: the checks
    /// `submit` makes, then the completion at once (its faults as any
    /// completion's), as an inline queue performs inside `submit`.
    fn performs(&self) -> bool {
        self.in_flight.is_empty() && lock(&self.world).config().inline
    }

    fn perform<'a>(
        &mut self,
        op: IoOp<'a, SimFile>,
    ) -> Result<Result<(Option<IoBuf>, RawResult<usize>), IoOp<'a, SimFile>>, Rejected> {
        if !self.performs() {
            return Ok(Err(op));
        }
        let pending = self.accept(op)?;
        let c = complete(&mut lock(&self.world), 0, pending);
        Ok(Ok((c.buf, c.result)))
    }

    /// As [`Self::perform`] of the same write: `accept`'s checks, then
    /// `complete`'s, from the borrowed `data`; `None` with lending off
    /// ([`World::set_lending`]).
    fn perform_write(
        &mut self,
        file: &SimFile,
        offset: u64,
        data: &[u8],
        dsync: bool,
    ) -> Option<Performed> {
        if !self.performs() || !lock(&self.world).lends() {
            return None;
        }
        if let Err(raw) = self.admit() {
            return Some(Performed::Refused(raw));
        }
        Some(write_lent(&self.world, file, offset, data, dsync))
    }

    /// As [`Self::perform`] of a data flush: `accept`'s checks, then
    /// `complete`'s; `None` with lending off.
    fn perform_flush(&mut self, file: &SimFile) -> Option<Performed> {
        if !self.performs() || !lock(&self.world).lends() {
            return None;
        }
        if let Err(raw) = self.admit() {
            return Some(Performed::Refused(raw));
        }
        Some(flush_lent(&self.world, file))
    }

    fn gathers(&self) -> bool {
        let w = lock(&self.world);
        w.gathers && !w.config().inline
    }

    fn submit_writes(
        &mut self,
        file: &SimFile,
        dsync: bool,
        writes: &mut VecDeque<HeldWrite>,
        n: usize,
    ) -> Result<(), Option<OsError>> {
        let left = lock(&self.world).group_leaves.pop_front();
        let (leaves, why) = left.unwrap_or((0, None));
        let mut taken = 0;
        let mut end = Ok(());
        while taken + leaves < n {
            let Some(HeldWrite { offset, buf, tag }) = writes.pop_front() else {
                break;
            };
            let op = IoOp::Write {
                file,
                offset,
                buf,
                dsync,
            };
            if let Err(Rejected { buf, raw }) = self.submit(op, tag) {
                if let Some(buf) = buf {
                    writes.push_front(HeldWrite { offset, buf, tag });
                }
                end = Err(raw);
                break;
            }
            taken += 1;
        }
        lock(&self.world).groups.push(taken);
        if left.is_some() && end.is_ok() {
            end = Err(why);
        }
        end
    }

    fn reap(&mut self, out: &mut CompletionBuf) -> usize {
        if lock(&self.world).reap_held() {
            return 0;
        }
        self.reap_now(out)
    }

    fn wait(&mut self, min: usize, out: &mut CompletionBuf) -> RawResult<usize> {
        if let Some(raw) = lock(&self.world).wait_fails() {
            return Err(raw);
        }
        if self.woken.swap(false, Ordering::AcqRel) {
            return Ok(self.reap_now(out));
        }
        let mut added = self.reap_now(out);
        let mut w = lock(&self.world);
        while added < min && !self.in_flight.is_empty() && out.room() > 0 {
            let pick = if w.config().reorder {
                w.rng().below(self.in_flight.len() as u64) as usize
            } else {
                0
            };
            let (tag, p, d) = self.in_flight.remove(pick);
            let c = complete(&mut w, tag, p);
            let digested = w.digest(d, &c);
            if out.push_digested(c, digested).is_err() {
                break;
            }
            added += 1;
        }
        Ok(added)
    }

    fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    fn waker(&self) -> SimWaker {
        SimWaker(Arc::clone(&self.woken))
    }
}

/// Buffer address alignment the simulated device requires
/// (`dio_mem_align` in the evidence).
const MEM_ALIGN: usize = 4096;

/// Whether a data transfer meets the direct-I/O alignment rules.
/// The submit probe, then the step (its power cut): what every
/// submission passes first.
fn enter(world: &Mutex<World>) -> Result<(), OsError> {
    let probe = lock(world).submit_probe.0.clone();
    if let Some(probe) = probe {
        probe();
    }
    step(world)
}

/// An inline write of the borrowed `data`, past `enter` (and, on a queue,
/// room): `accept`'s checks under one lock, then `complete`'s under
/// another. The queue's `perform_write` and the platform's (D-184).
fn write_lent(
    world: &Mutex<World>,
    file: &SimFile,
    offset: u64,
    data: &[u8],
    dsync: bool,
) -> Performed {
    {
        let mut w = lock(world);
        w.lent_performs += 1;
        if let Some(e) = w.submit_fails() {
            return Performed::Refused(Some(e));
        }
        if let Err(e) = file.check(&w, true) {
            return Performed::Refused(Some(e));
        }
    }
    // The world unlocked between the checks and the completion, as
    // `perform`'s `accept` and `complete`: another thread may lose the
    // device or the handle in between, and the write then fails.
    let mut w = lock(world);
    Performed::Done(if file.epoch != w.epoch() {
        Err(EBADF)
    } else if w.powered_off() || w.handle_lost(file.id, file.opened) {
        Err(EIO)
    } else if !aligned(&w, offset, data) {
        Err(EINVAL)
    } else {
        w.complete_write(file.id, offset, data, dsync)
    })
}

/// An inline data flush, as [`write_lent`].
fn flush_lent(world: &Mutex<World>, file: &SimFile) -> Performed {
    let cover = {
        let mut w = lock(world);
        w.lent_performs += 1;
        if let Err(e) = file.check(&w, true) {
            return Performed::Refused(Some(e));
        }
        // The flush covers exactly what completed before this instant.
        w.flush_cover()
    };
    // Unlocked in between, as for a write.
    let mut w = lock(world);
    Performed::Done(if file.epoch != w.epoch() {
        Err(EBADF)
    } else if w.powered_off() || w.handle_lost(file.id, file.opened) {
        Err(EIO)
    } else {
        w.complete_flush(file.id, cover)
    })
}

fn aligned(w: &World, offset: u64, buf: &[u8]) -> bool {
    let lb = u64::from(w.config().logical_block.max(1));
    offset % lb == 0 && buf.len() as u64 % lb == 0 && buf.as_ptr() as usize % MEM_ALIGN == 0
}

/// Applies an operation's effect at completion time.
fn complete(w: &mut World, tag: u64, p: Pending) -> Completion {
    match p {
        Pending::Write {
            file,
            epoch,
            opened,
            offset,
            buf,
            dsync,
        } => {
            let result = if epoch != w.epoch() {
                Err(EBADF)
            } else if w.powered_off() || w.handle_lost(file, opened) {
                Err(EIO)
            } else if !aligned(w, offset, buf.as_slice()) {
                Err(EINVAL)
            } else {
                w.complete_write(file, offset, buf.as_slice(), dsync)
            };
            Completion {
                tag,
                buf: Some(buf),
                result,
            }
        }
        Pending::Read {
            file,
            epoch,
            opened,
            offset,
            mut buf,
        } => {
            let result = if epoch != w.epoch() {
                Err(EBADF)
            } else if w.powered_off() || w.handle_lost(file, opened) {
                Err(EIO)
            } else if !aligned(w, offset, buf.as_slice()) {
                w.count_misaligned_read();
                Err(EINVAL)
            } else {
                w.complete_read(file, offset, buf.as_mut_slice())
            };
            Completion {
                tag,
                buf: Some(buf),
                result,
            }
        }
        Pending::Flush {
            file,
            epoch,
            opened,
            cover,
        } => {
            let result = if epoch != w.epoch() {
                Err(EBADF)
            } else if w.powered_off() || w.handle_lost(file, opened) {
                Err(EIO)
            } else {
                w.complete_flush(file, cover)
            };
            Completion {
                tag,
                buf: None,
                result,
            }
        }
    }
}

/// Runs the step probe ([`World::set_step_probe`]) outside the world lock;
/// EIO once the power is off.
fn step(world: &Mutex<World>) -> RawResult<()> {
    let probe = lock(world).step_probe.0.clone();
    let cut = probe.is_some_and(|p| p());
    let mut w = lock(world);
    if cut {
        w.cut_power();
    }
    if w.powered_off() {
        return Err(EIO);
    }
    Ok(())
}

impl SimPlatform {
    /// Runs the world's lock probe, if any, outside the world lock.
    fn lock_probe(&self) {
        let probe = lock(&self.world).lock_probe.0.clone();
        if let Some(probe) = probe {
            probe();
        }
    }
}

impl Platform for SimPlatform {
    type File = SimFile;
    type Dir = SimDir;
    type Lock = SimLock;
    type Queue = SimQueue;

    fn open_dir(&self, path: &Path, create: bool) -> RawResult<SimDir> {
        if create {
            step(&self.world)?;
        }
        let mut w = lock(&self.world);
        w.open_dir(path.to_path_buf(), create)?;
        Ok(SimDir {
            _live: w.live(),
            path: path.to_path_buf(),
            opened: w.next_open(),
        })
    }

    fn create_file(&self, dir: &SimDir, name: &FileName) -> RawResult<SimFile> {
        step(&self.world)?;
        let mut w = lock(&self.world);
        dir.check(&w)?;
        let id = w.create_file(&dir.path, name.as_str())?;
        Ok(SimFile {
            _live: w.live(),
            id,
            epoch: w.epoch(),
            opened: w.next_open(),
            writable: true,
        })
    }

    fn open_file(&self, dir: &SimDir, name: &FileName, mode: FileMode) -> RawResult<SimFile> {
        let mut w = lock(&self.world);
        if let Some((d, n, code)) = &w.faults().fail_open {
            if *d == dir.path && n == name.as_str() {
                return Err(OsError {
                    code: *code,
                    source: OsErrorSource::Sim,
                });
            }
        }
        dir.check(&w)?;
        let id = w.lookup(&dir.path, name.as_str())?;
        if mode == FileMode::ReadWrite && w.faults().read_only_media {
            return Err(crate::world::EROFS);
        }
        Ok(SimFile {
            _live: w.live(),
            id,
            epoch: w.epoch(),
            opened: w.next_open(),
            writable: mode == FileMode::ReadWrite,
        })
    }

    fn rename_replace(
        &self,
        dir: &SimDir,
        from: &FileName,
        to: &FileName,
        _file: &SimFile,
    ) -> RawResult<()> {
        step(&self.world)?;
        let mut w = lock(&self.world);
        dir.check(&w)?;
        w.replace_rename(&dir.path, from.as_str(), to.as_str())
    }

    fn renames_by_name(&self) -> bool {
        lock(&self.world).renames_by_name
    }

    fn replaces_in_steps(&self) -> bool {
        lock(&self.world).config().journaled_names
    }

    // A query: no step of a power-cut schedule.
    fn names_containing(&self, dir: &SimDir, part: &str) -> RawResult<Vec<FileName>> {
        let w = lock(&self.world);
        dir.check(&w)?;
        Ok(w.names_in(&dir.path)?
            .into_iter()
            .filter(|n| n.contains(part))
            .filter_map(|n| FileName::new(&n).ok())
            .collect())
    }

    fn rename_replace_closed(
        &self,
        dir: &SimDir,
        from: &FileName,
        to: &FileName,
    ) -> Option<RawResult<()>> {
        if !lock(&self.world).renames_by_name {
            return None;
        }
        Some(step(&self.world).and_then(|()| {
            let mut w = lock(&self.world);
            dir.check(&w)?;
            w.replace_rename(&dir.path, from.as_str(), to.as_str())
        }))
    }

    fn rename_noreplace(
        &self,
        dir: &SimDir,
        from: &FileName,
        to: &FileName,
        _file: &SimFile,
    ) -> RawResult<()> {
        step(&self.world)?;
        let mut w = lock(&self.world);
        dir.check(&w)?;
        w.rename_noreplace(&dir.path, from.as_str(), to.as_str())
    }

    fn rename_across(
        &self,
        from_dir: &SimDir,
        from: &FileName,
        to_dir: &SimDir,
        to: &FileName,
        file: &SimFile,
    ) -> Option<RawResult<()>> {
        Some((|| {
            step(&self.world)?;
            let mut w = lock(&self.world);
            from_dir.check(&w)?;
            to_dir.check(&w)?;
            // As Windows: a handle that can rename (writable, live).
            file.check(&w, true)?;
            w.rename_across(&from_dir.path, from.as_str(), &to_dir.path, to.as_str())
        })())
    }

    fn unlink(&self, dir: &SimDir, name: &FileName) -> RawResult<()> {
        step(&self.world)?;
        let mut w = lock(&self.world);
        dir.check(&w)?;
        w.unlink(&dir.path, name.as_str())
    }

    fn refused_unchanged(&self, dir: &SimDir, raw: OsError) -> bool {
        let w = lock(&self.world);
        w.refusals_known
            && w.refusals_known_in.as_ref().is_none_or(|d| *d == dir.path)
            && (store_io_core::errno::is_name_busy(raw)
                || store_io_core::errno::is_access_denied(raw)
                || store_io_core::errno::is_unsupported(raw))
    }

    fn sync_dir(&self, dir: &SimDir) -> RawResult<()> {
        step(&self.world)?;
        let mut w = lock(&self.world);
        dir.check(&w)?;
        w.sync_dir(&dir.path)
    }

    // Queries, as `open_dir` without `create`: no step of a power-cut
    // schedule.
    fn free_space(&self, dir: &SimDir) -> RawResult<u64> {
        let w = lock(&self.world);
        dir.check(&w)?;
        Ok(w.free_space())
    }

    fn dir_is_empty(&self, dir: &SimDir) -> RawResult<bool> {
        let w = lock(&self.world);
        dir.check(&w)?;
        w.dir_is_empty(&dir.path)
    }

    fn lock_exclusive(&self, file: &SimFile) -> RawResult<SimLock> {
        self.lock_probe();
        // As on Linux, a write lock needs a handle open for writing.
        let mut w = lock(&self.world);
        file.check(&w, true)?;
        w.lock(file.id, false)?;
        Ok(SimLock {
            _live: w.live(),
            world: Arc::clone(&self.world),
            file: file.id,
            epoch: w.epoch(),
        })
    }

    fn monotonic_ms(&self) -> u64 {
        lock(&self.world).clock_ms()
    }

    fn monotonic_ns(&self) -> u64 {
        lock(&self.world).clock_ns()
    }

    fn set_thread_node(&self, node: u16) -> Option<RawResult<()>> {
        let name = std::thread::current().name().unwrap_or("").to_owned();
        let mut w = lock(&self.world);
        w.thread_node_calls.push((name, node));
        w.thread_node
    }

    fn clock(&self) -> store_io_platform::Clock {
        let world = Arc::clone(&self.world);
        Arc::new(move || lock(&world).clock_ns())
    }

    fn sleep_clock(&self) -> Option<store_io_platform::Clock> {
        Some(crate::health::sleep_clock(&self.world))
    }

    fn health_readers(
        &self,
        _dir: &SimDir,
        file: &SimFile,
    ) -> RawResult<Vec<Box<dyn store_io_platform::HealthReader>>> {
        let device = lock(&self.world).device_of(file.id);
        Ok(vec![Box::new(crate::health::Reader {
            world: Arc::clone(&self.world),
            device,
        })])
    }

    fn identity_scope(&self) -> u64 {
        lock(&self.world).id()
    }

    fn flush_errors_per_handle(&self) -> bool {
        // A flush persists the file whatever the handle, and reports its
        // own outcome.
        true
    }

    fn reopen(&self, file: &SimFile) -> Option<SimFile> {
        // Another handle of the same open: lost with it.
        let mut w = lock(&self.world);
        (file.writable && w.reopen()).then(|| SimFile {
            _live: w.live(),
            id: file.id,
            epoch: file.epoch,
            opened: file.opened,
            writable: true,
        })
    }

    fn io_path(&self) -> store_io_platform::IoPath {
        store_io_platform::IoPath::new(
            store_io_platform::IoInterface::Simulator,
            "the deterministic simulator",
        )
    }

    fn lock_shared(&self, file: &SimFile) -> RawResult<SimLock> {
        self.lock_probe();
        let mut w = lock(&self.world);
        file.check(&w, false)?;
        w.lock(file.id, true)?;
        Ok(SimLock {
            _live: w.live(),
            world: Arc::clone(&self.world),
            file: file.id,
            epoch: w.epoch(),
        })
    }

    fn allocate(&self, file: &SimFile, len: u64) -> RawResult<()> {
        step(&self.world)?;
        let mut w = lock(&self.world);
        file.check(&w, true)?;
        w.allocate(file.id, len)
    }

    fn set_len(&self, file: &SimFile, len: u64) -> RawResult<()> {
        step(&self.world)?;
        let mut w = lock(&self.world);
        file.check(&w, true)?;
        w.set_len(file.id, len)
    }

    fn size(&self, file: &SimFile) -> RawResult<u64> {
        let w = lock(&self.world);
        file.check(&w, false)?;
        w.size(file.id)
    }

    fn release_range(
        &self,
        file: &SimFile,
        offset: u64,
        len: u64,
        how: ReleaseHow,
    ) -> RawResult<()> {
        let probe = lock(&self.world).release_probe.0.clone();
        if let Some(probe) = probe {
            probe();
        }
        step(&self.world)?;
        let mut w = lock(&self.world);
        file.check(&w, true)?;
        // A deallocation punches a hole; a trim in place leaves the space
        // allocated.
        w.release(file.id, offset, len, how == ReleaseHow::Deallocate)
    }

    fn allocate_range(&self, file: &SimFile, offset: u64, len: u64) -> RawResult<()> {
        step(&self.world)?;
        let mut w = lock(&self.world);
        file.check(&w, true)?;
        w.allocate_range(file.id, offset, len)
    }

    fn range_state(&self, file: &SimFile, offset: u64, len: u64) -> RawResult<RangeState> {
        let mut w = lock(&self.world);
        file.check(&w, false)?;
        w.count_range_state();
        let unwritten = w.unwritten(file.id, offset, len)?;
        let shared = if w.shared_map_unreadable() {
            Tri::Unknown
        } else if w.shared_bytes_of(file.id, offset, len) > 0 {
            Tri::Yes
        } else {
            Tri::No
        };
        let mut state = RangeState::default();
        state.unwritten = if unwritten { Tri::Yes } else { Tri::No };
        state.shared = shared;
        state.shared_bytes = (w.shares_blocks() && !w.shared_map_unreadable())
            .then(|| w.shared_bytes_of(file.id, offset, len));
        state.cached_pages = Some(if w.cached_pages() {
            len.div_ceil(4096)
        } else {
            0
        });
        state.valid_data = if w.past_valid_data(file.id, offset, len) {
            Tri::No
        } else {
            Tri::Yes
        };
        Ok(state)
    }

    fn clone_range(
        &self,
        from: &SimFile,
        from_offset: u64,
        to: &SimFile,
        to_offset: u64,
        len: u64,
    ) -> Option<RawResult<()>> {
        if !lock(&self.world).shares_blocks() {
            return None;
        }
        Some((|| {
            step(&self.world)?;
            let mut w = lock(&self.world);
            from.check(&w, false)?;
            to.check(&w, true)?;
            w.clone_range(from.id, from_offset, to.id, to_offset, len)
        })())
    }

    fn clone_block(&self, file: &SimFile) -> RawResult<Option<u64>> {
        let w = lock(&self.world);
        file.check(&w, false)?;
        Ok(w.clone_block())
    }

    fn unshare_range(&self, file: &SimFile, offset: u64, len: u64) -> Option<RawResult<()>> {
        if !lock(&self.world).shares_blocks() {
            return None;
        }
        Some((|| {
            step(&self.world)?;
            let mut w = lock(&self.world);
            file.check(&w, true)?;
            w.unshare_range(file.id, offset, len)
        })())
    }

    fn flush_all(&self, file: &SimFile) -> RawResult<()> {
        step(&self.world)?;
        let mut w = lock(&self.world);
        file.check(&w, true)?;
        w.flush_all(file.id)
    }

    /// As the queues: when [`SimConfig::inline`] (fixed at the world's
    /// creation), and lending (a backend whose queues perform only
    /// operations built performs nothing itself: [`World::set_lending`]).
    fn performs_inline(&self) -> bool {
        let w = lock(&self.world);
        w.config().inline && w.lends()
    }

    /// As a queue's `perform_write`, without the queue's room.
    fn perform_write(
        &self,
        file: &SimFile,
        offset: u64,
        data: &[u8],
        dsync: bool,
    ) -> Option<Performed> {
        if !self.performs_inline() {
            return None;
        }
        if let Err(e) = enter(&self.world) {
            return Some(Performed::Refused(Some(e)));
        }
        Some(write_lent(&self.world, file, offset, data, dsync))
    }

    /// As a queue's `perform_flush`, without the queue's room.
    fn perform_flush(&self, file: &SimFile) -> Option<Performed> {
        if !self.performs_inline() {
            return None;
        }
        if let Err(e) = enter(&self.world) {
            return Some(Performed::Refused(Some(e)));
        }
        Some(flush_lent(&self.world, file))
    }

    fn device_identity(&self, _dir: &SimDir, file: &SimFile) -> DeviceIdentity {
        let w = lock(&self.world);
        w.device_config(file.id)
            .evidence
            .map_or_else(DeviceIdentity::unknown, |ev| ev.device.identity)
    }

    fn file_identity(&self, file: &SimFile) -> RawResult<FileIdentity> {
        let w = lock(&self.world);
        file.check(&w, false)?;
        Ok(FileIdentity {
            volume: w.volume_of(file.id),
            file: u128::from(file.id),
        })
    }

    fn path_identity(&self, dir: &SimDir, name: &FileName) -> RawResult<FileIdentity> {
        let w = lock(&self.world);
        dir.check(&w)?;
        let id = w.lookup(&dir.path, name.as_str())?;
        Ok(FileIdentity {
            volume: w.volume_of(id),
            file: u128::from(id),
        })
    }

    fn probe(&self, _dir: &SimDir, file: &SimFile) -> RawResult<Evidence> {
        let w = lock(&self.world);
        file.check(&w, false)?;
        if let Some(code) = w.faults().fail_probe {
            return Err(OsError {
                code,
                source: OsErrorSource::Sim,
            });
        }
        let device = w.device_config(file.id);
        if let Some(ev) = device.evidence {
            return Ok(ev);
        }
        let power_safe = device.kind == DeviceKind::PowerSafe;
        let mut ev = Evidence::unknown(PlatformKind::Sim);
        ev.device.model = Some("store-io simulated device".to_owned());
        ev.device.bus = Bus::Nvme;
        ev.device.cache_present = if power_safe { Tri::No } else { Tri::Yes };
        ev.device.cache_enabled = if power_safe { Tri::No } else { Tri::Yes };
        ev.device.os_cache_mode = if power_safe {
            OsCacheMode::WriteThrough
        } else {
            OsCacheMode::WriteBack
        };
        w.tell_health(w.device_of(file.id), &mut ev);
        ev.device.logical_block = w.config().logical_block;
        ev.device.physical_block = w.config().logical_block;
        ev.device.max_transfer = 1 << 20;
        ev.fs.kind = FsKind::Sim;
        ev.fs.direct_io = Tri::Yes;
        ev.fs.cow = Tri::No;
        ev.fs.dio_mem_align = 4096;
        ev.fs.dio_offset_align = w.config().logical_block;
        ev.fs.device = Some(w.volume_of(file.id()));
        ev.privilege = Privilege::Full;
        Ok(ev)
    }

    fn queue(&self, cfg: QueueConfig) -> RawResult<SimQueue> {
        let mut w = lock(&self.world);
        w.queue_made(cfg.owner);
        Ok(SimQueue {
            _live: w.live(),
            world: Arc::clone(&self.world),
            in_flight: Vec::new(),
            depth: cfg.depth.max(1) as usize,
            woken: Arc::new(AtomicBool::new(false)),
        })
    }
}
