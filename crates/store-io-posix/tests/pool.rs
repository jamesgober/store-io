//! The submit pool (D-096) on a real Linux filesystem: a fresh directory
//! under `$HOME` (never `/mnt/c`, which is 9p).
//!
//! One `#[test]` runs every step in order, because one step counts the
//! process's pool worker threads and other tests' pools would disturb it.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::path::PathBuf;

use store_io_buf::{BufPool, PoolConfig};
use store_io_platform::{
    CompletionBuf, Digest, FileMode, FileName, IoOp, Owner, Platform, Queue, QueueConfig,
};
use store_io_posix::{PosixDir, PosixFile, PosixPlatform, PosixQueue};

const MIB: usize = 1 << 20;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let d = base.join(format!(".store-io-pool-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

fn name(s: &str) -> FileName {
    FileName::new(s).unwrap()
}

fn parallel(depth: u32, threads: u32) -> QueueConfig {
    QueueConfig {
        depth,
        parallel: true,
        pool_threads: threads,
        ..QueueConfig::default()
    }
}

/// A queue of `Owner::Pool` (an export's bulk queue, D-178).
fn bulk(depth: u32, threads: u32) -> QueueConfig {
    QueueConfig {
        depth,
        pool_threads: threads,
        owner: Owner::Pool,
        ..QueueConfig::default()
    }
}

/// Live threads in this process named like a pool worker.
fn pool_workers() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .filter(|comm| comm.starts_with("sio-t3-"))
        .count()
}

/// The thread ids of this process's pool workers.
fn worker_tids() -> std::collections::BTreeSet<String> {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| {
            let dir = t.ok()?.path();
            let comm = std::fs::read_to_string(dir.join("comm")).ok()?;
            if !comm.starts_with("sio-t3-") {
                return None;
            }
            Some(dir.file_name()?.to_string_lossy().into_owned())
        })
        .collect()
}

/// The blocked-signal masks (`SigBlk`, hex) of the pool's worker threads.
fn worker_sigblk() -> Vec<u64> {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| {
            let dir = t.ok()?.path();
            let comm = std::fs::read_to_string(dir.join("comm")).ok()?;
            if !comm.starts_with("sio-t3-") {
                return None;
            }
            let status = std::fs::read_to_string(dir.join("status")).ok()?;
            let line = status.lines().find(|l| l.starts_with("SigBlk:"))?;
            u64::from_str_radix(line["SigBlk:".len()..].trim(), 16).ok()
        })
        .collect()
}

/// The calling thread's blocked-signal mask.
fn own_sigblk() -> u64 {
    let status = std::fs::read_to_string("/proc/thread-self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("SigBlk:")).unwrap();
    u64::from_str_radix(line["SigBlk:".len()..].trim(), 16).unwrap()
}

fn sigset_of(sigs: &[libc::c_int]) -> libc::sigset_t {
    // SAFETY: test-only; sigemptyset and sigaddset initialise and update the
    // set through a valid, exclusively borrowed pointer.
    unsafe {
        let mut set = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut set);
        for &sig in sigs {
            libc::sigaddset(&mut set, sig);
        }
        set
    }
}

fn sigmask(how: libc::c_int, set: &libc::sigset_t) {
    // SAFETY: test-only; pthread_sigmask reads the set and writes nothing.
    let rc = unsafe { libc::pthread_sigmask(how, set, std::ptr::null_mut()) };
    assert_eq!(rc, 0);
}

/// Pool workers once the count settles at `want`: a new thread names
/// itself a moment after it starts, and a joined one may stay listed for a
/// moment after it exits. Gives up after 5 s and returns the last count.
fn workers_settle(want: usize) -> usize {
    let mut n = pool_workers();
    for _ in 0..500 {
        if n == want {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        n = pool_workers();
    }
    n
}

fn byte_of(run: usize) -> u8 {
    0x11u8
        .wrapping_mul(u8::try_from(run % 251).unwrap())
        .wrapping_add(1)
}

/// Submits `runs` writes of `len` bytes, run `i` filled with `byte_of(i)` at
/// offset `i * len`.
fn submit_runs(q: &mut PosixQueue, f: &PosixFile, pool: &BufPool, runs: usize, len: usize) {
    for i in 0..runs {
        let mut b = pool.take(len).unwrap();
        b.as_mut_slice().fill(byte_of(i));
        q.submit(
            IoOp::Write {
                file: f,
                offset: (i * len) as u64,
                buf: b,
                dsync: false,
            },
            i as u64,
        )
        .unwrap();
    }
}

/// Reads the file back with an inline queue and checks every run's bytes.
fn verify_runs(
    p: &PosixPlatform,
    dir: &PosixDir,
    file: &str,
    pool: &BufPool,
    runs: usize,
    len: usize,
) {
    let f = p.open_file(dir, &name(file), FileMode::ReadOnly).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    let mut out = CompletionBuf::with_capacity(1);
    for i in 0..runs {
        let b = pool.take(len).unwrap();
        q.submit(
            IoOp::Read {
                file: &f,
                offset: (i * len) as u64,
                buf: b,
            },
            0,
        )
        .unwrap();
        assert_eq!(q.wait(1, &mut out).unwrap(), 1);
        let c = out.drain().next().unwrap();
        assert_eq!(c.result, Ok(len), "read of run {i}");
        let want = byte_of(i);
        assert!(
            c.buf.unwrap().as_slice().iter().all(|&x| x == want),
            "run {i} holds other bytes"
        );
    }
}

#[test]
fn test_submit_pool() {
    let t = TempDir::new();
    let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, MIB, 64)).unwrap();
    assert_eq!(pool_workers(), 0, "no pool runs before a parallel queue");

    let p = PosixPlatform::new();
    let dir = p.open_dir(&t.0, false).unwrap();
    assert_eq!(p.pool_threads(), None);

    // An inline queue never starts the pool.
    let inline = p.queue(QueueConfig::default()).unwrap();
    assert_eq!(inline.workers(), None);
    assert_eq!(p.pool_threads(), None);

    // The first parallel queue starts it at its size; a later, larger
    // request does not resize it. Starting it leaves the calling thread's
    // signal mask exactly as it was: a signal it blocked stays blocked, and
    // none other becomes blocked. The caller blocks a forced signal too
    // (SIGBUS): the workers must still leave it open (checked below).
    let held = sigset_of(&[libc::SIGUSR2, libc::SIGBUS]);
    sigmask(libc::SIG_BLOCK, &held);
    let before = own_sigblk();
    assert_ne!(before & (1 << (libc::SIGUSR2 - 1)), 0);
    assert_ne!(before & (1 << (libc::SIGBUS - 1)), 0);
    let mut q = p.queue(parallel(32, 3)).unwrap();
    assert_eq!(own_sigblk(), before, "the caller's signal mask changed");
    sigmask(libc::SIG_UNBLOCK, &held);
    assert_eq!(p.pool_threads(), Some(3));
    assert_eq!(q.workers(), Some(3));
    let q2 = p.queue(parallel(8, 16)).unwrap();
    assert_eq!(q2.workers(), Some(3));
    assert_eq!(workers_settle(3), 3);
    // Workers block signals: a process's handlers never run on them
    // (job-control, termination, user and real-time signals among them).
    let bit = |s: libc::c_int| 1u64 << (s - 1);
    let wanted = [
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGTERM,
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGPIPE,
        libc::SIGALRM,
        libc::SIGCHLD,
        libc::SIGRTMIN(),
        libc::SIGRTMAX(),
    ]
    .into_iter()
    .fold(0u64, |acc, s| acc | bit(s));
    // A worker opens the forced signals as its first statement, just after
    // it has named itself: poll briefly until all three have.
    let forced = [
        libc::SIGSEGV,
        libc::SIGBUS,
        libc::SIGFPE,
        libc::SIGILL,
        libc::SIGTRAP,
        libc::SIGSYS,
    ]
    .into_iter()
    .fold(0u64, |acc, s| acc | bit(s));
    let mut masks = worker_sigblk();
    for _ in 0..500 {
        if masks.len() == 3 && masks.iter().all(|m| m & forced == 0) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        masks = worker_sigblk();
    }
    assert_eq!(masks.len(), 3);
    assert!(masks.iter().all(|m| m & wanted == wanted), "{masks:x?}");
    // ...but not the signals the kernel forces on the faulting thread:
    // blocked, a stack overflow on a worker would kill without a report.
    assert!(masks.iter().all(|m| m & forced == 0), "{masks:x?}");
    drop(q2);

    // A batch of N runs completes N completions, each once, with its
    // buffer, and the bytes land where they were sent.
    let f = p.create_file(&dir, &name("batch")).unwrap();
    p.allocate(&f, (24 * 64 * 1024) as u64).unwrap();
    submit_runs(&mut q, &f, &pool, 24, 64 * 1024);
    assert_eq!(q.in_flight(), 24);
    let mut out = CompletionBuf::with_capacity(32);
    let mut seen = [false; 24];
    while seen.iter().any(|s| !s) {
        q.wait(1, &mut out).unwrap();
        for c in out.drain() {
            let i = usize::try_from(c.tag).unwrap();
            assert!(!seen[i], "run {i} completed twice");
            seen[i] = true;
            assert_eq!(c.result, Ok(64 * 1024), "run {i}");
            assert_eq!(c.buf.map(|b| b.len()), Some(64 * 1024));
        }
    }
    assert_eq!(q.in_flight(), 0);
    // A wait asking for more than is in flight returns at once.
    assert_eq!(q.wait(5, &mut out).unwrap(), 0);
    drop(f);
    verify_runs(&p, &dir, "batch", &pool, 24, 64 * 1024);

    // A file dropped while its jobs run stays open for them: the writes
    // land in it, and a file opened right after the drop (which would get a
    // closed descriptor's number) is untouched.
    let f = p.create_file(&dir, &name("dropped")).unwrap();
    p.allocate(&f, (16 * MIB) as u64).unwrap();
    submit_runs(&mut q, &f, &pool, 16, MIB);
    drop(f);
    let other = p.create_file(&dir, &name("other")).unwrap();
    p.allocate(&other, (16 * MIB) as u64).unwrap();
    let mut out = CompletionBuf::with_capacity(16);
    while q.in_flight() > 0 {
        q.wait(q.in_flight(), &mut out).unwrap();
        for c in out.drain() {
            assert_eq!(c.result, Ok(MIB), "run {}", c.tag);
        }
    }
    verify_runs(&p, &dir, "dropped", &pool, 16, MIB);
    drop(other);
    let other = std::fs::read(t.0.join("other")).unwrap();
    assert!(
        other.iter().all(|&b| b == 0),
        "a write reached another file"
    );

    // Digests (D-180): a pooled queue applies them on the worker that
    // moved the bytes and reports every one, of exactly those bytes, for
    // writes and reads alike; an inline queue reports none (its caller
    // digests the buffer, on the same thread the queue would have).
    fn sum(b: &[u8]) -> u64 {
        b.iter().map(|&x| u64::from(x)).sum::<u64>() ^ ((b.len() as u64) << 40)
    }
    let f = p.create_file(&dir, &name("digests")).unwrap();
    p.allocate(&f, (8 * 64 * 1024) as u64).unwrap();
    let mut out = CompletionBuf::with_capacity(8);
    for i in 0..8usize {
        let mut b = pool.take(64 * 1024).unwrap();
        b.as_mut_slice().fill(byte_of(i));
        let op = IoOp::Write {
            file: &f,
            offset: (i * 64 * 1024) as u64,
            buf: b,
            dsync: false,
        };
        q.submit_digested(op, i as u64, Digest::new(sum, i * 9000))
            .unwrap();
    }
    let mut seen = 0;
    while seen < 8 {
        q.wait(1, &mut out).unwrap();
        for (c, d) in out.drain_digested() {
            let i = usize::try_from(c.tag).unwrap();
            let want = Digest::new(sum, i * 9000).apply(&vec![byte_of(i); 64 * 1024]);
            assert_eq!(d, Some(want), "write {i}'s digest");
            seen += 1;
        }
    }
    for i in 0..8usize {
        let op = IoOp::Read {
            file: &f,
            offset: (i * 64 * 1024) as u64,
            buf: pool.take(64 * 1024).unwrap(),
        };
        q.submit_digested(op, 0, Digest::new(sum, 4096)).unwrap();
        q.wait(1, &mut out).unwrap();
        let (c, d) = out.drain_digested().next().unwrap();
        assert_eq!(c.result, Ok(64 * 1024));
        let want = Digest::new(sum, 4096).apply(&vec![byte_of(i); 64 * 1024]);
        assert_eq!(d, Some(want), "read {i}'s digest");
    }
    let mut plain = p.queue(QueueConfig::default()).unwrap();
    let op = IoOp::Read {
        file: &f,
        offset: 0,
        buf: pool.take(64 * 1024).unwrap(),
    };
    plain.submit_digested(op, 0, Digest::new(sum, 0)).unwrap();
    plain.wait(1, &mut out).unwrap();
    let (c, d) = out.drain_digested().next().unwrap();
    assert_eq!(c.result, Ok(64 * 1024));
    assert_eq!(d, None, "an inline queue reports none");
    drop(plain);
    drop(f);

    // A full pooled queue refuses before any I/O, with the buffer and no
    // OS error, while its depth is in flight.
    let f = p.create_file(&dir, &name("full")).unwrap();
    p.allocate(&f, (4 * MIB) as u64).unwrap();
    let mut small = p.queue(parallel(2, 0)).unwrap();
    submit_runs(&mut small, &f, &pool, 2, MIB);
    let rej = small
        .submit(
            IoOp::Write {
                file: &f,
                offset: (2 * MIB) as u64,
                buf: pool.take(MIB).unwrap(),
                dsync: false,
            },
            2,
        )
        .unwrap_err();
    assert!(rej.raw.is_none());
    assert_eq!(rej.buf.map(|b| b.len()), Some(MIB));
    let mut out = CompletionBuf::with_capacity(2);
    assert_eq!(small.wait(2, &mut out).unwrap(), 2);
    assert_eq!(small.in_flight(), 0);
    drop(small);
    drop(f);

    // A queue dropped with jobs in flight waits for them: every buffer is
    // back in the pool when the drop returns.
    let f = p.create_file(&dir, &name("drop")).unwrap();
    p.allocate(&f, (16 * MIB) as u64).unwrap();
    let free = |pool: &BufPool| pool.occupancy().iter().map(|&(_, n, _)| n).sum::<usize>();
    let before = free(&pool);
    submit_runs(&mut q, &f, &pool, 16, MIB);
    drop(q);
    assert_eq!(free(&pool), before, "buffers kept after the queue's drop");
    drop(f);
    verify_runs(&p, &dir, "drop", &pool, 16, MIB);

    // The workers stop once the platform and every queue are gone.
    drop(inline);
    drop(dir);
    assert_eq!(pool_workers(), 3);
    drop(p);
    assert_eq!(workers_settle(0), 0, "pool workers outlived the platform");

    // The pool is bounded whatever is asked.
    let p = PosixPlatform::new();
    let q = p.queue(parallel(1, u32::MAX)).unwrap();
    // 256 unless the host's thread limit refuses some (the pool then runs
    // with those it has).
    let n = q.workers().unwrap();
    assert!((1..=256).contains(&n), "{n} workers");
    drop(q);
    drop(p);
    assert_eq!(workers_settle(0), 0);

    // Queues of `Owner::Pool` at the default size run on one pool for the
    // whole process (D-195): two platforms' run on one worker per CPU in
    // all, not each, and neither platform's own pool starts. A parallel
    // queue keeps its platform's own pool beside it, and an `Owner::Pool`
    // queue of a size given its platform's. The process's pool runs while
    // any queue holds it and stops with the last.
    let cpus = std::thread::available_parallelism().map_or(4, |n| n.get().min(32));
    let a = PosixPlatform::new();
    let b = PosixPlatform::new();
    let qa = a.queue(bulk(4, 0)).unwrap();
    let mut qb = b.queue(bulk(4, 0)).unwrap();
    assert_eq!((qa.workers(), qb.workers()), (Some(cpus), Some(cpus)));
    assert_eq!(
        workers_settle(cpus),
        cpus,
        "a pool for each platform's bulk queue"
    );
    assert_eq!((a.pool_threads(), b.pool_threads()), (None, None));
    let qp = a.queue(parallel(4, 0)).unwrap();
    assert_eq!((a.pool_threads(), qp.workers()), (Some(cpus), Some(cpus)));
    assert_eq!(workers_settle(2 * cpus), 2 * cpus);
    let own = PosixPlatform::new();
    let qo = own.queue(bulk(4, 2)).unwrap();
    assert_eq!((own.pool_threads(), qo.workers()), (Some(2), Some(2)));
    assert_eq!(workers_settle(2 * cpus + 2), 2 * cpus + 2);
    drop(qo);
    drop(own);
    drop(qp);
    drop(qa);
    drop(a);
    assert_eq!(workers_settle(cpus), cpus);
    let dir = b.open_dir(&t.0, false).unwrap();
    let f = b.create_file(&dir, &name("shared")).unwrap();
    b.allocate(&f, (4 * MIB) as u64).unwrap();
    submit_runs(&mut qb, &f, &pool, 4, MIB);
    let mut out = CompletionBuf::with_capacity(4);
    let mut got = 0;
    while got < 4 {
        got += qb.wait(4 - got, &mut out).unwrap();
    }
    assert!(out.drain().all(|c| c.result == Ok(MIB)));
    drop(qb);
    drop(f);
    verify_runs(&b, &dir, "shared", &pool, 4, MIB);
    drop(dir);
    drop(b);
    assert_eq!(workers_settle(0), 0, "the shared pool outlived its users");

    // A platform keeps the process's pool once it has it: its next bulk
    // queue, after the first is gone, runs on the same workers (a store's
    // exports do not start them each time).
    let c = PosixPlatform::new();
    let first = c.queue(bulk(4, 0)).unwrap();
    assert_eq!(workers_settle(cpus), cpus);
    let tids = worker_tids();
    drop(first);
    let second = c.queue(bulk(4, 0)).unwrap();
    assert_eq!(
        worker_tids(),
        tids,
        "the platform let the process's pool go"
    );
    drop(second);
    drop(c);
    assert_eq!(workers_settle(0), 0);

    // Platforms racing to take the process's pool end with one: a pool
    // started by a thread that lost the race is stopped, and that thread
    // takes the winner's.
    let start = std::sync::Barrier::new(8);
    let made = std::sync::Barrier::new(9);
    let done = std::sync::Barrier::new(9);
    // Every racer reaches every barrier, and the checks follow the scope,
    // so a failure fails the test rather than hanging it.
    let (seen, made_all) = std::thread::scope(|scope| {
        let racers: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    let p = PosixPlatform::new();
                    start.wait();
                    let q = p.queue(bulk(4, 0));
                    made.wait();
                    done.wait();
                    q.is_ok()
                })
            })
            .collect();
        made.wait();
        let seen = workers_settle(cpus);
        done.wait();
        let made_all = racers.into_iter().all(|r| r.join().unwrap_or(false));
        (seen, made_all)
    });
    assert!(made_all, "a racing platform's bulk queue failed");
    assert_eq!(seen, cpus, "racing platforms, several pools");
    assert_eq!(workers_settle(0), 0);

    // A bulk queue made in a child after `fork()` starts the child's own
    // pool: the parent's has no workers there, so a write through it would
    // never complete.
    let parent = PosixPlatform::new();
    let held = parent.queue(bulk(4, 0)).unwrap();
    assert_eq!(workers_settle(cpus), cpus);
    // In the child, a write through a platform of its own, then one
    // through the parent's, which kept the parent's pool.
    let child_write = || {
        // The parent's buffers are not in the child (`MADV_DONTFORK`).
        let mine = BufPool::new(&PoolConfig::uniform(4096, 4096, MIB, 1)).unwrap();
        let own = PosixPlatform::new();
        for (p, file) in [(&own, "forked"), (&parent, "forked-parent")] {
            let dir = p.open_dir(&t.0, false).unwrap();
            let f = p.create_file(&dir, &name(file)).unwrap();
            p.allocate(&f, MIB as u64).unwrap();
            let mut q = p.queue(bulk(1, 0)).unwrap();
            submit_runs(&mut q, &f, &mine, 1, MIB);
            let mut out = CompletionBuf::with_capacity(1);
            assert_eq!(q.wait(1, &mut out).unwrap(), 1);
            assert!(out.drain().all(|c| c.result == Ok(MIB)));
        }
    };
    // SAFETY: test-only; the child runs the write and leaves with `_exit`,
    // never returning into the test harness.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(child_write)).is_ok();
        // SAFETY: ends the child at once, without running the parent's
        // exit handlers or destructors.
        unsafe { libc::_exit(if ok { 0 } else { 1 }) };
    }
    let mut status = 0;
    let mut exited = false;
    for _ in 0..2000 {
        // SAFETY: waits on our own child, writing its status to a local.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r == pid {
            exited = true;
            break;
        }
        assert_eq!(r, 0, "waitpid");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !exited {
        // SAFETY: ends and reaps our own child, which is stuck.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, &mut status, 0);
        }
    }
    assert!(exited, "the child's pooled write never completed in 20 s");
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "the child's write failed: status {status:#x}"
    );
    drop(held);
    drop(parent);
    assert_eq!(workers_settle(0), 0);
    for file in ["forked", "forked-parent"] {
        let back = std::fs::read(t.0.join(file)).unwrap();
        assert!(
            back.iter().all(|&x| x == byte_of(0)),
            "the child's write to {file}"
        );
    }
}
