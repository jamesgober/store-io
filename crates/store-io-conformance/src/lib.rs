//! # store-io-conformance
//!
//! The checks every store-io platform backend must pass, on every file system
//! it supports. A [`Suite`] runs each scenario in a fresh directory under a
//! scratch root and returns a [`Report`] naming every scenario and what, if
//! anything, went wrong; one failure never hides the others.
//!
//! Two kinds of scenario:
//!
//! - **The platform contract** (the `Platform` and `Queue` traits): exclusive
//!   create and not-found mapping, sizes, many operations in flight completing
//!   once each with their buffers, durable writes and flushes, queue limits,
//!   read-only handles, rename and unlink, directory sync, the ownership lock,
//!   range state after a full write, release, and the probe's honesty about
//!   what it could not read.
//! - **Store behaviour on that platform**: a round trip through a reopen, a
//!   read-only open that changes nothing, ownership, and directory-mode
//!   replace.
//!
//! The suite cannot cut power: crash behaviour is tested on the simulator
//! (`store-io-sim`) and, for certification, on a power-cut rig.

#![deny(warnings)]
#![forbid(unsafe_code)]

use std::fmt;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use store_io_buf::{BufPool, IoBuf, PoolConfig};
use store_io_core::class::Missing;
use store_io_core::decide::Trust;
use store_io_core::errno::{is_already_exists, is_clone_unsupported, is_not_found};
use store_io_core::error::{Error, OsError, OsErrorSource};
use store_io_core::evidence::Tri;
use store_io_engine::{CONTAINER, Directory, DirectoryOptions, ScanItem, Store, StoreOptions};
use store_io_platform::{
    Completion, CompletionBuf, FileMode, FileName, IoOp, Owner, Platform, Queue, QueueConfig,
    RawResult, ReleaseHow,
};

/// Bytes per block in the scenarios: a multiple of every direct-I/O
/// alignment store-io supports.
const BLOCK: usize = 4096;
/// The largest block a store can have, so the largest alignment a probe may
/// report.
const LARGEST: u32 = 1 << 16;

/// One scenario's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The scenario's name.
    pub name: &'static str,
    /// `None` if it passed, else what went wrong.
    pub failure: Option<String>,
}

/// The outcome of every scenario.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Report {
    /// One entry per scenario, in run order.
    pub outcomes: Vec<Outcome>,
}

impl Report {
    /// Whether every scenario passed.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.outcomes.iter().all(|o| o.failure.is_none())
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for o in &self.outcomes {
            match &o.failure {
                None => writeln!(f, "pass  {}", o.name)?,
                Some(why) => writeln!(f, "FAIL  {}: {why}", o.name)?,
            }
        }
        let failed = self.outcomes.iter().filter(|o| o.failure.is_some()).count();
        write!(f, "{} scenarios, {failed} failed", self.outcomes.len())
    }
}

/// A conformance run over one platform and one scratch directory.
#[derive(Debug)]
pub struct Suite<'a, P> {
    platform: &'a P,
    root: PathBuf,
    trust: Trust,
    owner: Owner,
    parallel: bool,
}

/// What a scenario gets: the platform, a fresh directory, buffers, trust.
struct Ctx<'a, P> {
    p: &'a P,
    path: PathBuf,
    pool: BufPool,
    trust: Trust,
    /// Who uses the queues the scenarios make themselves.
    owner: Owner,
    /// Whether those queues are asked to run operations concurrently.
    parallel: bool,
}

type Check = Result<(), String>;
type Scenario<P> = (&'static str, fn(&Ctx<'_, P>) -> Check);

/// Fails the scenario with a message unless `$cond` holds.
macro_rules! check {
    ($cond:expr, $($msg:tt)+) => {
        if !$cond {
            return Err(format!($($msg)+));
        }
    };
}

/// Unwraps a platform result or fails the scenario naming the step.
fn ok<T>(r: RawResult<T>, step: &str) -> Result<T, String> {
    r.map_err(|e| format!("{step}: {e}"))
}

/// Unwraps a store result or fails the scenario naming the step.
fn done<T>(r: Result<T, Error>, step: &str) -> Result<T, String> {
    r.map_err(|e| format!("{step}: {e}"))
}

fn name(s: &str) -> Result<FileName, String> {
    FileName::new(s).map_err(|_| format!("invalid name {s:?}"))
}

mod parallel;
mod submitter;
mod wake;

fn pattern(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_mul(31).wrapping_add((i * 7 + (i >> 9)) as u8))
        .collect()
}

impl<'a, P> Suite<'a, P>
where
    P: Platform + Clone,
    P::Queue: Send,
{
    /// A suite over `platform`, running each scenario in a fresh directory
    /// under `root` (which must exist and should be empty). `trust` is used
    /// for the store scenarios: pass an override only for devices that are
    /// refused (virtual disks, `nobarrier` mounts), and say so in your
    /// report.
    pub fn new(platform: &'a P, root: impl AsRef<Path>, trust: Trust) -> Self {
        Self {
            platform,
            root: root.as_ref().to_path_buf(),
            trust,
            owner: Owner::Shared,
            parallel: false,
        }
    }

    /// The suite with its own queues (those the queue scenarios make, not
    /// the store's) set up for `owner` ([`QueueConfig::owner`]): with
    /// [`Owner::Thread`], a backend that sets thread-owned queues up
    /// differently (a thread-owned io_uring ring) is checked that way too.
    /// Every scenario uses its queues on the thread that made them.
    #[must_use]
    pub fn owner(mut self, owner: Owner) -> Self {
        self.owner = owner;
        self
    }

    /// The suite with its own queues asked to run their operations
    /// concurrently ([`QueueConfig::parallel`]): a backend that sets such
    /// queues up differently (the Linux backend gives them io_uring rings on
    /// its io_uring tier, and performs a lone-operation queue's operations
    /// inline) is checked that way too.
    #[must_use]
    pub fn parallel(mut self, parallel: bool) -> Self {
        self.parallel = parallel;
        self
    }

    /// The scenarios, in run order.
    fn scenarios() -> Vec<Scenario<P>> {
        vec![
            (
                "create is exclusive and a missing file is not found",
                create_is_exclusive,
            ),
            ("allocate only grows and set_len is exact", sizes),
            (
                "many operations in flight complete once each, with their buffers",
                many_in_flight,
            ),
            (
                "durable writes, data flushes and full flushes complete",
                durable_and_flushes,
            ),
            (
                "a full queue refuses with the buffer and no OS error",
                queue_full,
            ),
            (
                "a parallel queue completes every operation once, with its buffer",
                parallel::many_in_flight,
            ),
            (
                "a parallel queue makes durable writes and flushes",
                parallel::durable_and_flushes,
            ),
            (
                "a full parallel queue refuses with the buffer and no OS error",
                parallel::queue_full,
            ),
            (
                "a parallel queue dropped with operations in flight returns every buffer",
                parallel::drop_in_flight,
            ),
            (
                "a wake never creates, loses or repeats a completion",
                wake::wake_keeps_every_completion,
            ),
            (
                "a digest reported is of the bytes transferred, and none for a flush",
                parallel::digests,
            ),
            (
                "a parallel queue's digests are of the bytes transferred",
                parallel::parallel_digests,
            ),
            (
                "a read-only handle reads and never writes",
                read_only_handle,
            ),
            (
                "rename replaces, unlink removes, the directory syncs",
                rename_unlink_sync,
            ),
            (
                "a directory reports its emptiness and its file system's free space",
                dir_empty_and_free_space,
            ),
            (
                "a no-replace rename refuses an existing name and renames to a free one",
                rename_noreplace,
            ),
            (
                "the ownership lock admits one holder at a time",
                ownership_lock,
            ),
            (
                "file identity follows the file, and one directory is one device",
                file_identity,
            ),
            (
                "the monotonic clocks never go back, on one thread or two",
                monotonic_clock,
            ),
            (
                "readers share the lock on read-only handles and exclude the owner",
                shared_lock,
            ),
            (
                "a fully written range is allocated, unshared and uncached",
                written_range_state,
            ),
            ("a released range keeps the file's size", release_keeps_size),
            (
                "allocate_range allocates inside the file and keeps its size and bytes",
                allocate_range_keeps_size,
            ),
            (
                "a range clone shares bytes, a write or an unshare makes them private",
                range_clone,
            ),
            (
                "a rename across directories replaces the name and keeps the replaced file's readers",
                rename_across,
            ),
            (
                "the probe reports alignment and lists what it could not read",
                probe_is_honest,
            ),
            ("a store round-trips through a reopen", store_round_trip),
            (
                "a submitter's writes, barrier and reads complete once each and round-trip",
                submitter::submitter_round_trip,
            ),
            (
                "a read-only open changes nothing",
                read_only_open_changes_nothing,
            ),
            ("a second writable open is refused", second_open_is_locked),
            (
                "a directory replace round-trips with exact bytes",
                directory_replace,
            ),
        ]
    }

    /// The scenario names, in run order.
    #[must_use]
    pub fn names() -> Vec<&'static str> {
        Self::scenarios().into_iter().map(|(n, _)| n).collect()
    }

    /// Runs every scenario.
    #[must_use]
    pub fn run(&self) -> Report {
        static RUN: AtomicU32 = AtomicU32::new(0);
        let run = RUN.fetch_add(1, Ordering::Relaxed);
        let outcomes = Self::scenarios()
            .into_iter()
            .enumerate()
            .map(|(i, (name, scenario))| {
                let path = self
                    .root
                    .join(format!("sio-conf-{}-{run}-{i:02}", std::process::id()));
                let failure = match BufPool::new(&PoolConfig::uniform(BLOCK, BLOCK, 1 << 17, 16)) {
                    Ok(pool) => scenario(&Ctx {
                        p: self.platform,
                        path,
                        pool,
                        trust: self.trust.clone(),
                        owner: self.owner,
                        parallel: self.parallel,
                    })
                    .err(),
                    Err(e) => Some(format!("buffer pool: {e:?}")),
                };
                Outcome { name, failure }
            })
            .collect();
        Report { outcomes }
    }
}

impl<P: Platform> Ctx<'_, P> {
    fn dir(&self) -> Result<P::Dir, String> {
        ok(self.p.open_dir(&self.path, true), "open_dir")
    }

    fn queue(&self, depth: u32) -> Result<P::Queue, String> {
        ok(
            self.p.queue(
                QueueConfig::default()
                    .with_depth(depth)
                    .with_owner(self.owner)
                    .with_parallel(self.parallel),
            ),
            "queue",
        )
    }

    fn buf(&self, bytes: &[u8]) -> Result<IoBuf, String> {
        let mut b = self
            .pool
            .take(bytes.len())
            .map_err(|_| "buffer pool exhausted".to_owned())?;
        b.as_mut_slice().copy_from_slice(bytes);
        Ok(b)
    }

    /// A new file of `len` bytes, allocated.
    fn file(&self, dir: &P::Dir, file: &str, len: u64) -> Result<P::File, String> {
        let f = ok(self.p.create_file(dir, &name(file)?), "create_file")?;
        ok(self.p.allocate(&f, len), "allocate")?;
        Ok(f)
    }
}

/// Waits for `n` completions.
fn drain<Q: Queue>(q: &mut Q, n: usize) -> Result<Vec<Completion>, String> {
    let mut out = CompletionBuf::with_capacity(n.max(1));
    let mut got = Vec::new();
    while got.len() < n {
        let _added = ok(q.wait(1, &mut out), "wait")?;
        got.extend(out.drain());
    }
    Ok(got)
}

fn write_one<Q: Queue>(
    q: &mut Q,
    file: &Q::File,
    offset: u64,
    buf: IoBuf,
    dsync: bool,
) -> Result<RawResult<usize>, String> {
    q.submit(
        IoOp::Write {
            file,
            offset,
            buf,
            dsync,
        },
        offset,
    )
    .map_err(|r| format!("write at {offset} refused: {:?}", r.raw))?;
    let c = drain(q, 1)?.pop().ok_or("no completion")?;
    Ok(c.result)
}

fn read_one<Q: Queue>(
    q: &mut Q,
    file: &Q::File,
    offset: u64,
    buf: IoBuf,
) -> Result<(RawResult<usize>, Option<IoBuf>), String> {
    q.submit(IoOp::Read { file, offset, buf }, offset)
        .map_err(|r| format!("read at {offset} refused: {:?}", r.raw))?;
    let c = drain(q, 1)?.pop().ok_or("no completion")?;
    Ok((c.result, c.buf))
}

// ---------------------------------------------------------------------------
// The platform contract
// ---------------------------------------------------------------------------

fn create_is_exclusive<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let _a = c.file(&dir, "a", BLOCK as u64)?;
    match c.p.create_file(&dir, &name("a")?) {
        Ok(_) => return Err("a second create of the same name succeeded".into()),
        Err(e) => check!(
            is_already_exists(e),
            "second create: {e} is not 'already exists'"
        ),
    }
    match c.p.open_file(&dir, &name("missing")?, FileMode::ReadOnly) {
        Ok(_) => Err("opening a missing file succeeded".into()),
        Err(e) => {
            check!(is_not_found(e), "missing file: {e} is not 'not found'");
            Ok(())
        }
    }
}

fn sizes<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let f = c.file(&dir, "s", 16 * BLOCK as u64)?;
    check!(
        ok(c.p.size(&f), "size")? == 16 * BLOCK as u64,
        "allocate did not set the size"
    );
    ok(c.p.allocate(&f, BLOCK as u64), "allocate smaller")?;
    let after = ok(c.p.size(&f), "size")?;
    check!(
        after == 16 * BLOCK as u64,
        "allocate shrank the file to {after}"
    );
    ok(c.p.set_len(&f, 100), "set_len 100")?;
    check!(ok(c.p.size(&f), "size")? == 100, "set_len did not truncate");
    ok(c.p.set_len(&f, 3 * BLOCK as u64), "set_len grow")?;
    check!(
        ok(c.p.size(&f), "size")? == 3 * BLOCK as u64,
        "set_len did not extend"
    );
    Ok(())
}

fn many_in_flight<P: Platform>(c: &Ctx<'_, P>) -> Check {
    many_in_flight_on(c, c.queue(16)?)
}

/// Sixteen writes of mixed sizes in flight on `q` (depth at least 16), each
/// completing once with its buffer, then read back.
fn many_in_flight_on<P: Platform>(c: &Ctx<'_, P>, mut q: P::Queue) -> Check {
    let dir = c.dir()?;
    let f = c.file(&dir, "m", 1 << 20)?;
    let mut expect = Vec::new();
    let mut at = 0u64;
    for i in 0..16u8 {
        let len = BLOCK * (1 + usize::from(i % 4));
        let bytes = pattern(i, len);
        let buf = c.buf(&bytes)?;
        q.submit(
            IoOp::Write {
                file: &f,
                offset: at,
                buf,
                dsync: false,
            },
            u64::from(i),
        )
        .map_err(|r| format!("write {i} refused: {:?}", r.raw))?;
        expect.push((at, bytes));
        at += len as u64;
    }
    let mut seen = [false; 16];
    for comp in drain(&mut q, 16)? {
        let i = usize::try_from(comp.tag).unwrap_or(usize::MAX);
        check!(
            i < 16 && !seen[i],
            "completion tag {} unknown or repeated",
            comp.tag
        );
        seen[i] = true;
        let len = expect[i].1.len();
        check!(
            comp.result == Ok(len),
            "write {i}: {:?}, want {len}",
            comp.result
        );
        check!(
            comp.buf.as_ref().is_some_and(|b| b.len() == len),
            "write {i} did not return its buffer"
        );
    }
    for (i, (at, bytes)) in expect.iter().enumerate() {
        let buf = c.buf(&vec![0; bytes.len()])?;
        let (r, back) = read_one(&mut q, &f, *at, buf)?;
        check!(r == Ok(bytes.len()), "read {i}: {r:?}");
        check!(
            back.is_some_and(|b| b.as_slice() == bytes.as_slice()),
            "read {i} returned other bytes"
        );
    }
    Ok(())
}

fn durable_and_flushes<P: Platform>(c: &Ctx<'_, P>) -> Check {
    durable_and_flushes_on(c, c.queue(4)?)
}

fn durable_and_flushes_on<P: Platform>(c: &Ctx<'_, P>, mut q: P::Queue) -> Check {
    let dir = c.dir()?;
    let f = c.file(&dir, "d", 4 * BLOCK as u64)?;
    let r = write_one(&mut q, &f, 0, c.buf(&pattern(1, BLOCK))?, true)?;
    check!(r == Ok(BLOCK), "durable write: {r:?}");
    q.submit(IoOp::FlushData { file: &f }, 7)
        .map_err(|r| format!("data flush refused: {:?}", r.raw))?;
    let comp = drain(&mut q, 1)?.pop().ok_or("no flush completion")?;
    check!(
        comp.tag == 7 && comp.result.is_ok(),
        "data flush: {:?}",
        comp.result
    );
    check!(comp.buf.is_none(), "a flush completion carried a buffer");
    ok(c.p.flush_all(&f), "flush_all")
}

fn queue_full<P: Platform>(c: &Ctx<'_, P>) -> Check {
    queue_full_on(c, c.queue(2)?)
}

/// `q` has depth 2.
fn queue_full_on<P: Platform>(c: &Ctx<'_, P>, mut q: P::Queue) -> Check {
    let dir = c.dir()?;
    let f = c.file(&dir, "q", 4 * BLOCK as u64)?;
    for i in 0..2u64 {
        let buf = c.buf(&pattern(2, BLOCK))?;
        q.submit(
            IoOp::Write {
                file: &f,
                offset: i * BLOCK as u64,
                buf,
                dsync: false,
            },
            i,
        )
        .map_err(|r| format!("write {i} refused: {:?}", r.raw))?;
    }
    let third = q.submit(
        IoOp::Write {
            file: &f,
            offset: 2 * BLOCK as u64,
            buf: c.buf(&pattern(3, BLOCK))?,
            dsync: false,
        },
        2,
    );
    match third {
        Ok(()) => return Err("a third operation on a queue of depth 2 was accepted".into()),
        Err(r) => {
            check!(
                r.raw.is_none(),
                "a full queue reported an OS error {:?}",
                r.raw
            );
            check!(
                r.buf.is_some_and(|b| b.len() == BLOCK),
                "the refused buffer was not returned"
            );
        }
    }
    let _two = drain(&mut q, 2)?;
    check!(
        q.in_flight() == 0,
        "operations left in flight after draining"
    );
    Ok(())
}

fn read_only_handle<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let w = c.file(&dir, "r", 4 * BLOCK as u64)?;
    let mut q = c.queue(4)?;
    let _written = write_one(&mut q, &w, 0, c.buf(&pattern(4, BLOCK))?, false)?;
    ok(c.p.flush_all(&w), "flush_all")?;
    let r = ok(
        c.p.open_file(&dir, &name("r")?, FileMode::ReadOnly),
        "open read-only",
    )?;
    let (got, back) = read_one(&mut q, &r, 0, c.buf(&[0; BLOCK])?)?;
    check!(got == Ok(BLOCK), "read-only read: {got:?}");
    check!(
        back.is_some_and(|b| b.as_slice() == pattern(4, BLOCK).as_slice()),
        "read-only read returned other bytes"
    );
    let attempt = q.submit(
        IoOp::Write {
            file: &r,
            offset: 0,
            buf: c.buf(&pattern(5, BLOCK))?,
            dsync: false,
        },
        9,
    );
    if attempt.is_ok() {
        let comp = drain(&mut q, 1)?.pop().ok_or("no completion")?;
        check!(
            comp.result.is_err(),
            "a write through a read-only handle succeeded"
        );
    }
    check!(
        c.p.allocate(&r, 64 * BLOCK as u64).is_err(),
        "allocate through a read-only handle succeeded"
    );
    check!(
        c.p.set_len(&r, 0).is_err(),
        "set_len through a read-only handle succeeded"
    );
    let (again, back) = read_one(&mut q, &r, 0, c.buf(&[0; BLOCK])?)?;
    check!(
        again == Ok(BLOCK) && back.is_some_and(|b| b.as_slice() == pattern(4, BLOCK).as_slice()),
        "the file changed through a read-only handle"
    );
    Ok(())
}

fn dir_empty_and_free_space<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    check!(
        ok(c.p.dir_is_empty(&dir), "dir_is_empty, new")?,
        "a new directory is not empty"
    );
    let free = ok(c.p.free_space(&dir), "free_space")?;
    check!(
        free > 0,
        "no free space on a writable directory's file system"
    );
    let f = c.file(&dir, "a", BLOCK as u64)?;
    check!(
        !ok(c.p.dir_is_empty(&dir), "dir_is_empty, a file")?,
        "a directory holding a file is empty"
    );
    drop(f);
    ok(c.p.unlink(&dir, &name("a")?), "unlink")?;
    check!(
        ok(c.p.dir_is_empty(&dir), "dir_is_empty, file removed")?,
        "a directory whose only file was removed is not empty"
    );
    let dot = c.file(&dir, ".x", 0)?;
    check!(
        !ok(c.p.dir_is_empty(&dir), "dir_is_empty, a dot-file")?,
        "a directory holding a dot-file is empty"
    );
    drop(dot);
    ok(c.p.unlink(&dir, &name(".x")?), "unlink .x")?;
    let _sub = ok(c.p.open_dir(&c.path.join("sub"), true), "open_dir sub")?;
    check!(
        !ok(c.p.dir_is_empty(&dir), "dir_is_empty, a directory")?,
        "a directory holding a directory is empty"
    );
    Ok(())
}

fn rename_unlink_sync<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let mut q = c.queue(4)?;
    let a = c.file(&dir, "a", BLOCK as u64)?;
    let b = c.file(&dir, "b", BLOCK as u64)?;
    let _x = write_one(&mut q, &a, 0, c.buf(&pattern(6, BLOCK))?, false)?;
    let _y = write_one(&mut q, &b, 0, c.buf(&pattern(7, BLOCK))?, false)?;
    ok(c.p.flush_all(&a), "flush a")?;
    ok(c.p.flush_all(&b), "flush b")?;
    ok(
        c.p.rename_replace(&dir, &name("a")?, &name("b")?, &a),
        "rename_replace",
    )?;
    ok(c.p.sync_dir(&dir), "sync_dir")?;
    drop((a, b));
    let now_b = ok(
        c.p.open_file(&dir, &name("b")?, FileMode::ReadOnly),
        "open b",
    )?;
    let (r, back) = read_one(&mut q, &now_b, 0, c.buf(&[0; BLOCK])?)?;
    check!(
        r == Ok(BLOCK) && back.is_some_and(|x| x.as_slice() == pattern(6, BLOCK).as_slice()),
        "the target does not hold the renamed file's bytes"
    );
    match c.p.open_file(&dir, &name("a")?, FileMode::ReadOnly) {
        Ok(_) => return Err("the renamed name still exists".into()),
        Err(e) => check!(is_not_found(e), "old name: {e}"),
    }
    drop(now_b);
    ok(c.p.unlink(&dir, &name("b")?), "unlink")?;
    ok(c.p.sync_dir(&dir), "sync_dir after unlink")?;
    match c.p.open_file(&dir, &name("b")?, FileMode::ReadOnly) {
        Ok(_) => Err("an unlinked file still opens".into()),
        Err(e) => {
            check!(is_not_found(e), "unlinked: {e}");
            Ok(())
        }
    }
}

fn rename_noreplace<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let mut q = c.queue(4)?;
    let a = c.file(&dir, "a", BLOCK as u64)?;
    let b = c.file(&dir, "b", BLOCK as u64)?;
    let _x = write_one(&mut q, &a, 0, c.buf(&pattern(8, BLOCK))?, false)?;
    let _y = write_one(&mut q, &b, 0, c.buf(&pattern(9, BLOCK))?, false)?;
    ok(c.p.flush_all(&a), "flush a")?;
    ok(c.p.flush_all(&b), "flush b")?;
    // Onto an existing name: refused, both files as they were.
    match c.p.rename_noreplace(&dir, &name("a")?, &name("b")?, &a) {
        Ok(()) => return Err("a no-replace rename replaced a file".into()),
        Err(e) => check!(is_already_exists(e), "onto an existing name: {e}"),
    }
    drop(b);
    let still_b = ok(
        c.p.open_file(&dir, &name("b")?, FileMode::ReadOnly),
        "open b",
    )?;
    let (r, back) = read_one(&mut q, &still_b, 0, c.buf(&[0; BLOCK])?)?;
    check!(
        r == Ok(BLOCK) && back.is_some_and(|x| x.as_slice() == pattern(9, BLOCK).as_slice()),
        "the existing file changed"
    );
    drop(still_b);
    // Onto a free name: renamed.
    ok(
        c.p.rename_noreplace(&dir, &name("a")?, &name("c")?, &a),
        "rename_noreplace",
    )?;
    ok(c.p.sync_dir(&dir), "sync_dir")?;
    drop(a);
    let now_c = ok(
        c.p.open_file(&dir, &name("c")?, FileMode::ReadOnly),
        "open c",
    )?;
    let (r, back) = read_one(&mut q, &now_c, 0, c.buf(&[0; BLOCK])?)?;
    check!(
        r == Ok(BLOCK) && back.is_some_and(|x| x.as_slice() == pattern(8, BLOCK).as_slice()),
        "the new name does not hold the renamed file's bytes"
    );
    drop(now_c);
    match c.p.open_file(&dir, &name("a")?, FileMode::ReadOnly) {
        Ok(_) => Err("the renamed name still exists".into()),
        Err(e) => {
            check!(is_not_found(e), "old name: {e}");
            Ok(())
        }
    }
}

fn file_identity<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let a = c.file(&dir, "a", BLOCK as u64)?;
    let b = c.file(&dir, "b", BLOCK as u64)?;
    let ia = ok(c.p.file_identity(&a), "file_identity a")?;
    let ib = ok(c.p.file_identity(&b), "file_identity b")?;
    check!(
        ok(c.p.path_identity(&dir, &name("a")?), "path_identity a")? == ia,
        "an open file's identity differs from its name's"
    );
    check!(ia != ib, "two files share an identity");
    check!(
        ia.volume == ib.volume,
        "two files in one directory on different volumes"
    );
    check!(
        !c.p.device_identity(&dir, &a)
            .distinct(&c.p.device_identity(&dir, &b)),
        "two files in one directory are distinct devices"
    );
    // The probe's device is the file identity's volume (one encoding, so a
    // store's pacing key meets a sink's by its file's volume).
    let ev = ok(c.p.probe(&dir, &a), "probe a")?;
    check!(
        ev.fs.device == Some(ia.volume),
        "the probe's device {:?} is not the file's volume {}",
        ev.fs.device,
        ia.volume
    );
    // A rename over `b`: its name now names `a`'s file.
    ok(
        c.p.rename_replace(&dir, &name("a")?, &name("b")?, &a),
        "rename_replace",
    )?;
    ok(c.p.sync_dir(&dir), "sync_dir")?;
    let now_b = ok(c.p.path_identity(&dir, &name("b")?), "path_identity b")?;
    check!(
        now_b == ia && now_b != ib,
        "after a rename the name does not name the renamed file"
    );
    check!(
        ok(c.p.file_identity(&a), "file_identity a after rename")? == ia,
        "a file's identity changed with its name"
    );
    match c.p.path_identity(&dir, &name("a")?) {
        Ok(_) => Err("a renamed-away name still has an identity".into()),
        Err(e) => {
            check!(is_not_found(e), "renamed-away name: {e}");
            Ok(())
        }
    }
}

fn monotonic_clock<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let mut last = c.p.monotonic_ms();
    for _ in 0..10_000 {
        let now = c.p.monotonic_ms();
        check!(now >= last, "the clock went back: {last} then {now}");
        last = now;
    }
    let mut last = c.p.monotonic_ns();
    for _ in 0..10_000 {
        let now = c.p.monotonic_ns();
        check!(now >= last, "the fine clock went back: {last} then {now}");
        last = now;
    }
    // The handle is the same clock.
    let clock = c.p.clock();
    let (a, h, b) = (c.p.monotonic_ns(), clock(), c.p.monotonic_ns());
    check!(
        a <= h && h <= b,
        "the clock handle is not monotonic_ns's clock: {a}, {h}, {b}"
    );
    // One origin across threads: a read on another thread after this one
    // (ordered by the spawn and the join) is never earlier.
    let before = c.p.monotonic_ns();
    let theirs = std::thread::scope(|s| s.spawn(|| c.p.monotonic_ns()).join());
    let theirs = theirs.map_err(|_| "the clock's thread panicked".to_owned())?;
    let after = c.p.monotonic_ns();
    check!(
        before <= theirs && theirs <= after,
        "the fine clock is not one clock across threads: {before}, {theirs}, {after}"
    );
    Ok(())
}

fn ownership_lock<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let f = c.file(&dir, "l", BLOCK as u64)?;
    let held = ok(c.p.lock_exclusive(&f), "first lock")?;
    let other = ok(
        c.p.open_file(&dir, &name("l")?, FileMode::ReadWrite),
        "second open",
    )?;
    check!(
        c.p.lock_exclusive(&other).is_err(),
        "a second holder took the lock"
    );
    drop(held);
    drop(f);
    ok(c.p.lock_exclusive(&other), "lock after release").map(|_| ())
}

fn shared_lock<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let f = c.file(&dir, "s", BLOCK as u64)?;
    let reader = |what: &str| ok(c.p.open_file(&dir, &name("s")?, FileMode::ReadOnly), what);
    let r1 = reader("first read-only open")?;
    let r2 = reader("second read-only open")?;
    let s1 = ok(c.p.lock_shared(&r1), "shared lock on a read-only handle")?;
    let s2 = ok(c.p.lock_shared(&r2), "a second shared holder")?;
    check!(
        c.p.lock_exclusive(&f).is_err(),
        "the owner's lock was taken while readers held theirs"
    );
    // Releasing one reader leaves the other: the owner is still excluded.
    drop(s1);
    check!(
        c.p.lock_exclusive(&f).is_err(),
        "the owner's lock was taken while one reader still held its lock"
    );
    drop(s2);
    let owner = ok(
        c.p.lock_exclusive(&f),
        "the owner's lock after the readers left",
    )?;
    check!(
        c.p.lock_shared(&r1).is_err(),
        "a reader's lock was taken while the owner held its lock"
    );
    drop(owner);
    ok(c.p.lock_shared(&r1), "a shared lock after the owner left").map(|_| ())
}

fn written_range_state<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let len = 16 * BLOCK;
    let f = c.file(&dir, "w", len as u64)?;
    let mut q = c.queue(4)?;
    let r = write_one(&mut q, &f, 0, c.buf(&pattern(8, len))?, false)?;
    check!(r == Ok(len), "full write: {r:?}");
    ok(c.p.flush_all(&f), "flush_all")?;
    let s = ok(c.p.range_state(&f, 0, len as u64), "range_state")?;
    check!(
        s.unwritten != Tri::Yes,
        "a written range reports unwritten extents"
    );
    check!(s.shared != Tri::Yes, "a fresh file reports shared extents");
    check!(
        s.cached_pages.is_none_or(|n| n == 0),
        "direct writes left {:?} cached pages",
        s.cached_pages
    );
    check!(
        s.valid_data != Tri::No,
        "the valid data length does not cover a written range"
    );
    Ok(())
}

fn release_keeps_size<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let len = 32 * BLOCK as u64;
    let f = c.file(&dir, "x", len)?;
    let mut q = c.queue(4)?;
    let _w = write_one(&mut q, &f, 0, c.buf(&pattern(9, 32 * BLOCK))?, false)?;
    ok(c.p.flush_all(&f), "flush_all")?;
    ok(
        c.p.release_range(
            &f,
            8 * BLOCK as u64,
            8 * BLOCK as u64,
            ReleaseHow::Deallocate,
        ),
        "release",
    )?;
    check!(
        ok(c.p.size(&f), "size")? == len,
        "release changed the file size"
    );
    let (r, back) = read_one(&mut q, &f, 0, c.buf(&[0; BLOCK])?)?;
    check!(
        r == Ok(BLOCK) && back.is_some_and(|b| b.as_slice() == &pattern(9, 32 * BLOCK)[..BLOCK]),
        "release changed bytes outside its range"
    );
    Ok(())
}

fn allocate_range_keeps_size<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let len = 32 * BLOCK as u64;
    let f = c.file(&dir, "a", len)?;
    let mut q = c.queue(4)?;
    let _w = write_one(&mut q, &f, 0, c.buf(&pattern(5, 32 * BLOCK))?, false)?;
    ok(c.p.flush_all(&f), "flush_all")?;
    // macOS cannot allocate inside a file and says so; the rest of the
    // contract still holds there. Elsewhere the file systems the suite runs
    // on can.
    match c.p.allocate_range(&f, 8 * BLOCK as u64, 8 * BLOCK as u64) {
        Err(e) if cannot_allocate_inside(e) => {}
        r => ok(r, "allocate_range")?,
    }
    check!(
        ok(c.p.size(&f), "size")? == len,
        "allocate_range changed the file size"
    );
    let (r, back) = read_one(&mut q, &f, 8 * BLOCK as u64, c.buf(&[0; BLOCK])?)?;
    check!(
        r == Ok(BLOCK)
            && back.is_some_and(|b| b.as_slice() == &pattern(5, 32 * BLOCK)[8 * BLOCK..9 * BLOCK]),
        "allocate_range changed written bytes"
    );
    check!(
        c.p.allocate_range(&f, len - BLOCK as u64, 2 * BLOCK as u64)
            .is_err(),
        "allocate_range past the end succeeded"
    );
    check!(
        ok(c.p.size(&f), "size")? == len,
        "allocate_range past the end grew the file"
    );
    ok(
        c.p.allocate_range(&f, len, 0),
        "allocate_range of 0 at the end",
    )?;
    let r = ok(
        c.p.open_file(&dir, &name("a")?, FileMode::ReadOnly),
        "open read-only",
    )?;
    check!(
        c.p.allocate_range(&r, 0, BLOCK as u64).is_err(),
        "allocate_range on a read-only handle succeeded"
    );
    Ok(())
}

/// A file renamed from one directory over a file in another: the name
/// then holds the renamed file (its identity and bytes), the old name is
/// gone, and a reader of the replaced file keeps reading its bytes. A
/// platform with no such rename passes with nothing more to check.
fn rename_across<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let _root = c.dir()?;
    let from = ok(c.p.open_dir(&c.path.join("from"), true), "open_dir from")?;
    let to = ok(c.p.open_dir(&c.path.join("to"), true), "open_dir to")?;
    let mut q = c.queue(4)?;
    let f = c.file(&from, "f", BLOCK as u64)?;
    let g = c.file(&to, "g", BLOCK as u64)?;
    let _x = write_one(&mut q, &f, 0, c.buf(&pattern(12, BLOCK))?, false)?;
    let _y = write_one(&mut q, &g, 0, c.buf(&pattern(13, BLOCK))?, false)?;
    ok(c.p.flush_all(&f), "flush f")?;
    ok(c.p.flush_all(&g), "flush g")?;
    drop(g);
    let reader = ok(
        c.p.open_file(&to, &name("g")?, FileMode::ReadOnly),
        "open g",
    )?;
    let id = ok(c.p.file_identity(&f), "file_identity f")?;
    let Some(r) = c.p.rename_across(&from, &name("f")?, &to, &name("g")?, &f) else {
        return Ok(());
    };
    ok(r, "rename_across")?;
    ok(c.p.sync_dir(&to), "sync_dir to")?;
    ok(c.p.sync_dir(&from), "sync_dir from")?;
    check!(
        ok(c.p.path_identity(&to, &name("g")?), "path_identity g")? == id,
        "the name does not hold the renamed file"
    );
    match c.p.open_file(&from, &name("f")?, FileMode::ReadOnly) {
        Ok(_) => return Err("the renamed name still exists".into()),
        Err(e) => check!(is_not_found(e), "old name: {e}"),
    }
    let (r, back) = read_one(&mut q, &reader, 0, c.buf(&[0; BLOCK])?)?;
    check!(
        r == Ok(BLOCK) && back.is_some_and(|x| x.as_slice() == pattern(13, BLOCK).as_slice()),
        "a reader of the replaced file lost its bytes"
    );
    drop((reader, f));
    let now = ok(
        c.p.open_file(&to, &name("g")?, FileMode::ReadOnly),
        "open g again",
    )?;
    let (r, back) = read_one(&mut q, &now, 0, c.buf(&[0; BLOCK])?)?;
    check!(
        r == Ok(BLOCK) && back.is_some_and(|x| x.as_slice() == pattern(12, BLOCK).as_slice()),
        "the name does not hold the renamed file's bytes"
    );
    drop(now);
    ok(c.p.unlink(&to, &name("g")?), "unlink g")?;
    ok(c.p.sync_dir(&to), "sync_dir after unlink")
}

/// A range clone, where the platform and file system have one (PLANNING
/// R5.7): the target reads the source's bytes, both report them shared,
/// a write into the target leaves the source's bytes, and an unshare
/// keeps the target's bytes with nothing shared. A platform with no
/// clone or unshare, or a file system that cannot share blocks, passes
/// with nothing more to check; a misaligned clone, one past the
/// target's end or one into a read-only handle fails everywhere it
/// exists. Ranges are 64 KiB aligned (a file system's block may be that
/// large), and shared counts are checked as bounds a file system that
/// marks whole extents shared (btrfs) also meets.
fn range_clone<P: Platform>(c: &Ctx<'_, P>) -> Check {
    // 64 KiB: the largest block a file system may clone by.
    const U: usize = 16 * BLOCK;
    let u = U as u64;
    let dir = c.dir()?;
    let src = c.file(&dir, "ca", 4 * u)?;
    let dst = c.file(&dir, "cb", 4 * u)?;
    let mut q = c.queue(4)?;
    let data = pattern(11, 4 * U);
    let _w = write_one(&mut q, &src, 0, c.buf(&data[..2 * U])?, false)?;
    let _w = write_one(&mut q, &src, 2 * u, c.buf(&data[2 * U..])?, false)?;
    ok(c.p.flush_all(&src), "flush_all")?;
    // src[U, 3U) into dst[2U, 4U).
    let Some(r) = c.p.clone_range(&src, u, &dst, 2 * u, 2 * u) else {
        return Ok(());
    };
    match r {
        Err(e) if is_clone_unsupported(e) => return Ok(()),
        r => ok(r, "clone_range")?,
    }
    ok(c.p.flush_all(&dst), "flush_all the target")?;
    let (r, back) = read_one(&mut q, &dst, 2 * u, c.buf(&[0; 2 * U])?)?;
    check!(
        r == Ok(2 * U) && back.is_some_and(|b| b.as_slice() == &data[U..3 * U]),
        "the target does not read the source's bytes"
    );
    let st = ok(c.p.range_state(&dst, 2 * u, 2 * u), "range_state")?;
    check!(
        st.shared != Tri::No,
        "a cloned range reports no shared extent"
    );
    let n = ok(c.p.range_state(&dst, 0, 4 * u), "range_state")?.shared_bytes;
    let cloned = 2 * u;
    check!(
        n.is_none_or(|n| n >= cloned),
        "the target reports {n:?} shared bytes, fewer than the {cloned} cloned"
    );
    // A write into the target: the source keeps its bytes, and the rest
    // of the clone stays shared (at most one 64 KiB block left it).
    let r = write_one(&mut q, &dst, 2 * u, c.buf(&pattern(12, BLOCK))?, false)?;
    check!(r == Ok(BLOCK), "a write into a shared range: {r:?}");
    ok(c.p.flush_all(&dst), "flush_all the target")?;
    let (r, back) = read_one(&mut q, &src, u, c.buf(&[0; BLOCK])?)?;
    check!(
        r == Ok(BLOCK) && back.is_some_and(|b| b.as_slice() == &data[U..U + BLOCK]),
        "a write into the target changed the source"
    );
    let n = ok(c.p.range_state(&src, 0, 4 * u), "range_state")?.shared_bytes;
    check!(
        n.is_none_or(|n| n >= u),
        "after a write the source reports {n:?} shared bytes"
    );
    match c.p.unshare_range(&dst, 0, 4 * u) {
        None => {}
        Some(Err(e)) if is_clone_unsupported(e) => {}
        Some(r) => {
            ok(r, "unshare_range")?;
            ok(c.p.flush_all(&dst), "flush_all after unshare")?;
            let st = ok(c.p.range_state(&dst, 0, 4 * u), "range_state")?;
            let n = st.shared_bytes;
            check!(
                n.is_none_or(|n| n == 0),
                "unshared, {n:?} bytes still shared"
            );
            check!(st.shared != Tri::Yes, "unshared, a shared extent remains");
            const REST: usize = 2 * U - BLOCK;
            let (r, back) = read_one(&mut q, &dst, 2 * u + BLOCK as u64, c.buf(&[0; REST])?)?;
            check!(
                r == Ok(REST) && back.is_some_and(|b| b.as_slice() == &data[U + BLOCK..3 * U]),
                "unshare changed the target's bytes"
            );
        }
    }
    check!(
        c.p.clone_range(&src, 1, &dst, 0, u)
            .is_some_and(|r| r.is_err()),
        "a misaligned clone succeeded"
    );
    check!(
        c.p.clone_range(&src, 0, &dst, 4 * u, u)
            .is_some_and(|r| r.is_err()),
        "a clone past the target's end succeeded"
    );
    let ro = ok(
        c.p.open_file(&dir, &name("cb")?, FileMode::ReadOnly),
        "open read-only",
    )?;
    check!(
        c.p.clone_range(&src, 0, &ro, 0, u)
            .is_some_and(|r| r.is_err()),
        "a clone into a read-only handle succeeded"
    );
    // A refused clone never grew the target.
    let len = ok(c.p.size(&dst), "size")?;
    check!(
        len == 4 * u,
        "the target is {len} bytes after refused clones"
    );
    Ok(())
}

/// Whether `raw` is macOS's `ENOTSUP` (45) for an allocation inside a file,
/// which it never makes. Nowhere else is a refusal accepted.
fn cannot_allocate_inside(raw: OsError) -> bool {
    cfg!(target_vendor = "apple") && raw.source == OsErrorSource::Errno && raw.code == 45
}

fn probe_is_honest<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let f = c.file(&dir, "p", BLOCK as u64)?;
    let ev = ok(c.p.probe(&dir, &f), "probe")?;
    let a = ev.fs.dio_offset_align;
    let m = ev.fs.dio_mem_align;
    if ev.missing.contains(Missing::DioAlignment) || ev.fs.direct_io == Tri::No {
        // Not reported (Linux before 6.1 has no STATX_DIOALIGN), or no direct
        // I/O on this file (ext4 data=journal): unknown, never a guess; the
        // engine then works in whole blocks.
        check!(
            a == 0 && m == 0,
            "unread direct-I/O alignment given as {a} / {m}"
        );
    } else {
        check!(
            a.is_power_of_two() && a <= LARGEST,
            "direct-I/O offset alignment {a}"
        );
        check!(
            m.is_power_of_two() && m <= LARGEST,
            "direct-I/O memory alignment {m}"
        );
    }
    if ev.device.cache_present == Tri::Unknown {
        check!(
            ev.missing.contains(Missing::CachePresence),
            "an unknown write cache is not listed as missing"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Store behaviour on the platform
// ---------------------------------------------------------------------------

fn opts(trust: Trust) -> StoreOptions {
    StoreOptions::default()
        .with_trust(trust)
        .with_queues(2)
        .with_buffers_per_class(16)
        .with_max_io(1 << 17)
}

fn store_round_trip<P: Platform + Clone>(c: &Ctx<'_, P>) -> Check
where
    P::Queue: Send,
{
    let s = done(
        Store::create(c.p.clone(), &c.path, opts(c.trust.clone())),
        "create",
    )?;
    let wal = done(s.provision_append_region("wal", 4 << 20), "provision wal")?;
    let big = pattern(10, 600_000);
    let (pos, receipt) = done(wal.append_durable(&big), "append")?;
    check!(
        receipt.durable_through() >= pos.offset() + big.len() as u64,
        "receipt short"
    );
    let mut batch = wal.batch();
    for i in 0..50u8 {
        let _at = done(batch.append(&pattern(i, 100)), "batch append")?;
    }
    let (bpos, _r) = done(batch.commit(), "batch commit")?;
    let pages = done(s.provision_page_region("pages", 1 << 20), "provision pages")?;
    let block = pages.block_size();
    let _p = done(
        pages.write_durable(
            done(pages.pos(4 * block), "pos")?,
            &pattern(11, block as usize),
        ),
        "page write",
    )?;
    let slot = done(s.provision_slot("manifest"), "provision slot")?;
    let _c = done(slot.commit(b"v1"), "slot commit")?;
    drop((batch, wal, pages, slot, s));
    let s = done(
        Store::open(c.p.clone(), &c.path, opts(c.trust.clone())),
        "reopen",
    )?;
    let wal = done(s.append_region("wal"), "wal lookup")?;
    let mut back = vec![0; big.len()];
    let _n = done(wal.read(pos.offset(), &mut back), "read")?;
    check!(back == big, "append did not round-trip");
    let mut first = vec![0; 100];
    let _n = done(wal.read(bpos.offset(), &mut first), "read batch")?;
    check!(first == pattern(0, 100), "batch did not round-trip");
    check!(
        done(done(s.slot("manifest"), "slot lookup")?.read(), "slot read")?.as_deref()
            == Some(b"v1".as_slice()),
        "slot did not round-trip"
    );
    let pages = done(s.page_region("pages"), "pages lookup")?;
    let mut page = vec![0; block as usize];
    let _n = done(
        pages.read(done(pages.pos(4 * block), "pos")?, &mut page),
        "page read",
    )?;
    check!(
        page == pattern(11, block as usize),
        "page did not round-trip"
    );
    check!(
        wal.append(b"x").is_err(),
        "a reopened append region accepted an unpositioned append"
    );
    let _at = done(wal.resume_at(bpos.offset() + 50 * 100), "resume_at")?;
    let _t = done(wal.append_durable(b"after"), "append after resume")?;
    Ok(())
}

/// Every byte of the container, read through the platform.
fn container_bytes<P: Platform>(c: &Ctx<'_, P>) -> Result<Vec<u8>, String> {
    let dir = c.dir()?;
    let f = ok(
        c.p.open_file(&dir, &name(CONTAINER)?, FileMode::ReadOnly),
        "open container",
    )?;
    let len = usize::try_from(ok(c.p.size(&f), "size")?).map_err(|_| "container too large")?;
    let mut q = c.queue(2)?;
    let mut out = Vec::with_capacity(len);
    let chunk = 1 << 16;
    while out.len() < len {
        let want = (len - out.len()).min(chunk);
        let padded = want.div_ceil(BLOCK) * BLOCK;
        let (r, back) = read_one(&mut q, &f, out.len() as u64, c.buf(&vec![0; padded])?)?;
        let n = ok(r, "read container")?.min(want);
        let b = back.ok_or("no buffer")?;
        out.extend_from_slice(&b.as_slice()[..n]);
        check!(n > 0, "short read of the container at {}", out.len());
    }
    Ok(out)
}

fn read_only_open_changes_nothing<P: Platform + Clone>(c: &Ctx<'_, P>) -> Check
where
    P::Queue: Send,
{
    let s = done(
        Store::create(c.p.clone(), &c.path, opts(c.trust.clone())),
        "create",
    )?;
    let wal = done(s.provision_append_region("wal", 1 << 20), "provision")?;
    let _r = done(wal.append_durable(&pattern(12, 70_000)), "append")?;
    drop((wal, s));
    let before = container_bytes(c)?;
    let ro = done(
        Store::open_readonly(c.p.clone(), &c.path, opts(c.trust.clone())),
        "open_readonly",
    )?;
    let wal = done(ro.append_region("wal"), "lookup")?;
    let _s = done(
        wal.scan(0, |_: ScanItem<'_>| ControlFlow::Continue(())),
        "scan",
    )?;
    check!(
        wal.append(b"x").is_err(),
        "a read-only store accepted an append"
    );
    drop((wal, ro));
    let after = container_bytes(c)?;
    check!(
        before.len() == after.len(),
        "a read-only open changed the size"
    );
    check!(before == after, "a read-only open changed the bytes");
    Ok(())
}

fn second_open_is_locked<P: Platform + Clone>(c: &Ctx<'_, P>) -> Check
where
    P::Queue: Send,
{
    let s = done(
        Store::create(c.p.clone(), &c.path, opts(c.trust.clone())),
        "create",
    )?;
    match Store::open(c.p.clone(), &c.path, opts(c.trust.clone())) {
        Ok(_) => return Err("a second writable open succeeded".into()),
        Err(e) => check!(matches!(e, Error::Locked), "second open: {e}"),
    }
    drop(s);
    done(
        Store::open(c.p.clone(), &c.path, opts(c.trust.clone())),
        "open after close",
    )
    .map(|_| ())
}

fn directory_replace<P: Platform + Clone>(c: &Ctx<'_, P>) -> Check {
    let d = done(
        Directory::open(
            c.p.clone(),
            &c.path,
            &DirectoryOptions::default()
                .with_create(true)
                .with_trust(c.trust.clone()),
        ),
        "open",
    )?;
    for (i, len) in [0usize, 1, 4095, 4096, 70_000].into_iter().enumerate() {
        let bytes = pattern(i as u8, len);
        let _receipt = done(d.replace("CURRENT", &bytes), "replace")?;
        check!(
            done(d.read("CURRENT"), "read")? == bytes,
            "replace of {len} bytes did not round-trip"
        );
    }
    let _receipt = done(d.remove("CURRENT"), "remove")?;
    check!(
        matches!(d.read("CURRENT"), Err(Error::NotFound { .. })),
        "a removed file still reads"
    );
    Ok(())
}
