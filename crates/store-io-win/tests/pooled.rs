//! A pooled queue (`Owner::Pool`, D-181) on the real file system under
//! `%TEMP%`: its workers perform each file's operations in submit order on
//! synchronous handles, with the port queue's results.

#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use store_io_buf::{BufPool, PoolConfig};
use store_io_core::evidence::Tri;
use store_io_platform::{
    CompletionBuf, Digest, FileMode, FileName, IoOp, Owner, Platform, Queue, QueueConfig, RawResult,
};
use store_io_win::{WinDir, WinFile, WinPlatform, WinQueue};

const BLOCK: usize = 4096;
const PIECE: usize = 64 << 10;
const ERROR_ACCESS_DENIED: i32 = 5;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    p: WinPlatform,
    dir: WinDir,
    path: PathBuf,
    pool: BufPool,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.path);
    }
}

fn fixture(name: &str) -> Fixture {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "store-io-win-pooled-{}-{}-{name}",
        std::process::id(),
        n
    ));
    let p = WinPlatform::new();
    let dir = p.open_dir(&path, true).unwrap();
    let pool = BufPool::new(&PoolConfig::uniform(BLOCK, BLOCK, PIECE, 32)).unwrap();
    Fixture { p, dir, path, pool }
}

fn queue(p: &WinPlatform, owner: Owner, depth: u32) -> WinQueue {
    p.queue(QueueConfig::default().with_depth(depth).with_owner(owner))
        .unwrap()
}

fn pattern(i: u64, len: usize) -> Vec<u8> {
    (0..len)
        .map(|j| (i as u8).wrapping_mul(31) ^ (j as u8).wrapping_add((j >> 8) as u8))
        .collect()
}

/// Waits for one completion: its tag and result.
fn one(q: &mut WinQueue) -> (u64, RawResult<usize>) {
    let mut out = CompletionBuf::with_capacity(1);
    assert_eq!(q.wait(1, &mut out).unwrap(), 1);
    let c = out.drain().next().unwrap();
    (c.tag, c.result)
}

/// A fresh file written by a pooled queue kept full: every completion in
/// submit order (one file, one at a time), every byte as written, and
/// the valid data length exactly the bytes written (NTFS never moved it
/// past a write, so it zero-filled no gap).
#[test]
fn test_a_pooled_queue_writes_a_fresh_file_in_order_and_exactly() {
    let fx = fixture("order");
    let f =
        fx.p.create_file(&fx.dir, &FileName::new("a.sio").unwrap())
            .unwrap();
    const N: u64 = 96;
    let len = N * PIECE as u64;
    fx.p.allocate(&f, len + PIECE as u64).unwrap();
    let mut q = queue(&fx.p, Owner::Pool, 8);
    assert_eq!(q.workers(), Some(8));
    let (mut next, mut seen) = (0u64, 0u64);
    while seen < N {
        while next < N && q.in_flight() < 8 {
            let mut buf = fx.pool.take(PIECE).unwrap();
            buf.as_mut_slice().copy_from_slice(&pattern(next, PIECE));
            q.submit(
                IoOp::Write {
                    file: &f,
                    offset: next * PIECE as u64,
                    buf,
                    dsync: false,
                },
                next,
            )
            .unwrap();
            next += 1;
        }
        let (tag, r) = one(&mut q);
        assert_eq!(tag, seen, "completions out of submit order");
        assert_eq!(r, Ok(PIECE));
        seen += 1;
    }
    let below = fx.p.range_state(&f, 0, len).unwrap();
    let past = fx.p.range_state(&f, len, PIECE as u64).unwrap();
    assert_eq!((below.valid_data, past.valid_data), (Tri::Yes, Tri::No));
    for i in 0..N {
        let buf = fx.pool.take(PIECE).unwrap();
        q.submit(
            IoOp::Read {
                file: &f,
                offset: i * PIECE as u64,
                buf,
            },
            i,
        )
        .unwrap();
        let mut out = CompletionBuf::with_capacity(1);
        assert_eq!(q.wait(1, &mut out).unwrap(), 1);
        let c = out.drain().next().unwrap();
        assert_eq!(c.result, Ok(PIECE));
        assert!(
            c.buf.unwrap().as_slice() == pattern(i, PIECE).as_slice(),
            "piece {i}"
        );
    }
}

/// The pooled and the port queue refuse and fail alike: a write or flush
/// to a read-only handle is refused with its buffer, a write of a length
/// the unbuffered handle cannot take fails with the same error, and a
/// durable write and a flush succeed.
#[test]
fn test_a_pooled_queue_reports_the_port_queue_s_results() {
    let fx = fixture("results");
    let f =
        fx.p.create_file(&fx.dir, &FileName::new("b.sio").unwrap())
            .unwrap();
    fx.p.allocate(&f, 4 * BLOCK as u64).unwrap();
    let ro: WinFile =
        fx.p.open_file(
            &fx.dir,
            &FileName::new("b.sio").unwrap(),
            FileMode::ReadOnly,
        )
        .unwrap();
    let mut results = Vec::new();
    for owner in [Owner::Thread, Owner::Pool] {
        let mut q = queue(&fx.p, owner, 4);
        let buf = fx.pool.take(BLOCK).unwrap();
        let r = q.submit(
            IoOp::Write {
                file: &ro,
                offset: 0,
                buf,
                dsync: false,
            },
            0,
        );
        let refused = r.unwrap_err();
        assert!(refused.buf.is_some());
        let write_ro = refused.raw.map(|e| e.code);
        let flush_ro = q
            .submit(IoOp::FlushData { file: &ro }, 1)
            .unwrap_err()
            .raw
            .map(|e| e.code);
        // 100 bytes: not a multiple of the sector, which an unbuffered
        // handle refuses.
        let mut buf = fx.pool.take(BLOCK).unwrap();
        assert!(buf.set_len(100));
        q.submit(
            IoOp::Write {
                file: &f,
                offset: 0,
                buf,
                dsync: false,
            },
            2,
        )
        .unwrap();
        let odd = one(&mut q).1.map_err(|e| e.code);
        let buf = fx.pool.take(BLOCK).unwrap();
        q.submit(
            IoOp::Write {
                file: &f,
                offset: BLOCK as u64,
                buf,
                dsync: true,
            },
            3,
        )
        .unwrap();
        let durable = one(&mut q).1.map_err(|e| e.code);
        q.submit(IoOp::FlushData { file: &f }, 4).unwrap();
        let flushed = one(&mut q).1.map_err(|e| e.code);
        results.push((write_ro, flush_ro, odd, durable, flushed));
    }
    assert_eq!(results[0], results[1]);
    let (write_ro, flush_ro, odd, durable, flushed) = results[0];
    assert_eq!(write_ro, Some(ERROR_ACCESS_DENIED));
    assert_eq!(flush_ro, Some(ERROR_ACCESS_DENIED));
    assert!(odd.is_err());
    assert_eq!((durable, flushed), (Ok(BLOCK), Ok(0)));
}

/// A pooled queue dropped with its depth queued returns every buffer, and
/// the file stays usable; a full queue refuses with the buffer and no OS
/// error.
#[test]
fn test_a_pooled_queue_dropped_full_returns_every_buffer() {
    let fx = fixture("drop");
    let f =
        fx.p.create_file(&fx.dir, &FileName::new("c.sio").unwrap())
            .unwrap();
    fx.p.allocate(&f, 64 * PIECE as u64).unwrap();
    let total: usize = fx.pool.occupancy().iter().map(|c| c.1).sum();
    {
        let mut q = queue(&fx.p, Owner::Pool, 16);
        for i in 0..16u64 {
            let buf = fx.pool.take(PIECE).unwrap();
            q.submit(
                IoOp::Write {
                    file: &f,
                    offset: i * PIECE as u64,
                    buf,
                    dsync: false,
                },
                i,
            )
            .unwrap();
        }
        assert_eq!(q.in_flight(), 16);
        let buf = fx.pool.take(PIECE).unwrap();
        let full = q
            .submit(
                IoOp::Write {
                    file: &f,
                    offset: 0,
                    buf,
                    dsync: false,
                },
                99,
            )
            .unwrap_err();
        assert!(full.buf.is_some() && full.raw.is_none());
    }
    let after: usize = fx.pool.occupancy().iter().map(|c| c.1).sum();
    assert_eq!(after, total);
    let mut q = queue(&fx.p, Owner::Pool, 1);
    let buf = fx.pool.take(BLOCK).unwrap();
    q.submit(
        IoOp::Write {
            file: &f,
            offset: 0,
            buf,
            dsync: true,
        },
        0,
    )
    .unwrap();
    assert_eq!(one(&mut q).1, Ok(BLOCK));
}

/// Whether the write [`held`] watches began, and whether it may end.
static HELD: AtomicU32 = AtomicU32::new(0);
static LET_GO: AtomicU32 = AtomicU32::new(0);

/// A digest that holds its worker, so its write is not complete, until let
/// go (a minute at most).
fn held(_: &[u8]) -> u64 {
    HELD.store(1, Ordering::SeqCst);
    let start = std::time::Instant::now();
    while LET_GO.load(Ordering::SeqCst) == 0 && start.elapsed().as_secs() < 60 {
        std::thread::yield_now();
    }
    u64::from(LET_GO.load(Ordering::SeqCst))
}

/// A wake from another thread ends a pooled queue's wait while its write is
/// still being performed, and the next wait gets that write's completion,
/// once.
#[test]
fn test_a_wake_ends_a_wait_with_a_write_under_way() {
    let fx = fixture("under-way");
    let f =
        fx.p.create_file(&fx.dir, &FileName::new("u.sio").unwrap())
            .unwrap();
    let mut q = queue(&fx.p, Owner::Pool, 2);
    let buf = fx.pool.take(BLOCK).unwrap();
    q.submit_digested(
        IoOp::Write {
            file: &f,
            offset: 0,
            buf,
            dsync: false,
        },
        11,
        Digest::new(held, BLOCK),
    )
    .unwrap();
    let w = q.waker();
    let waker = std::thread::spawn(move || {
        while HELD.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        store_io_platform::Wake::wake(&w);
    });
    let mut out = CompletionBuf::with_capacity(2);
    assert_eq!(q.wait(1, &mut out).unwrap(), 0, "the write is not done");
    assert_eq!(q.in_flight(), 1);
    waker.join().unwrap();
    LET_GO.store(1, Ordering::SeqCst);
    assert_eq!(q.wait(1, &mut out).unwrap(), 1);
    let (c, d) = out.drain_digested().next().unwrap();
    assert_eq!((c.tag, c.result), (11, Ok(BLOCK)));
    assert_eq!(d.unwrap().head(), 1);
    assert_eq!(q.in_flight(), 0);
}

/// A wake given before a pooled queue's wait ends it at once, is spent by
/// it, and does not cut the next one short.
#[test]
fn test_a_wake_ends_a_pooled_wait_and_loses_nothing() {
    let fx = fixture("wake");
    let f =
        fx.p.create_file(&fx.dir, &FileName::new("d.sio").unwrap())
            .unwrap();
    fx.p.allocate(&f, BLOCK as u64).unwrap();
    let mut q = queue(&fx.p, Owner::Pool, 2);
    let w = q.waker();
    store_io_platform::Wake::wake(&w);
    // Nothing in flight: the wait returns at once and spends the wake.
    let mut out = CompletionBuf::with_capacity(2);
    assert_eq!(q.wait(1, &mut out).unwrap(), 0);
    let buf = fx.pool.take(BLOCK).unwrap();
    q.submit(
        IoOp::Write {
            file: &f,
            offset: 0,
            buf,
            dsync: false,
        },
        7,
    )
    .unwrap();
    // The spent wake does not cut this wait short.
    assert_eq!(one(&mut q), (7, Ok(BLOCK)));
}

/// Writes to several fresh files at once, kept full: each file's complete in
/// submit order, every byte is as written, and no file's valid data length
/// passed a write (NTFS zero-filled nothing).
#[test]
fn test_a_pooled_queue_writes_several_fresh_files_at_once() {
    const FILES: usize = 5;
    const EACH: u64 = 24;
    let fx = fixture("several");
    let files: Vec<WinFile> = (0..FILES)
        .map(|k| {
            let name = FileName::new(&format!("lane-{k}")).unwrap();
            let f = fx.p.create_file(&fx.dir, &name).unwrap();
            fx.p.allocate(&f, (EACH + 1) * PIECE as u64).unwrap();
            f
        })
        .collect();
    let mut q = queue(&fx.p, Owner::Pool, 8);
    let total = EACH * FILES as u64;
    let (mut next, mut seen) = (0u64, [0u64; FILES]);
    while seen.iter().sum::<u64>() < total {
        while next < total && q.in_flight() < 8 {
            let mut buf = fx.pool.take(PIECE).unwrap();
            buf.as_mut_slice().copy_from_slice(&pattern(next, PIECE));
            q.submit(
                IoOp::Write {
                    file: &files[next as usize % FILES],
                    offset: next / FILES as u64 * PIECE as u64,
                    buf,
                    dsync: false,
                },
                next,
            )
            .unwrap();
            next += 1;
        }
        let (tag, r) = one(&mut q);
        assert_eq!(r, Ok(PIECE));
        let k = tag as usize % FILES;
        assert_eq!(tag / FILES as u64, seen[k], "file {k} out of order");
        seen[k] += 1;
    }
    drop(q);
    for (k, f) in files.iter().enumerate() {
        let len = EACH * PIECE as u64;
        let below = fx.p.range_state(f, 0, len).unwrap();
        let past = fx.p.range_state(f, len, PIECE as u64).unwrap();
        assert_eq!((below.valid_data, past.valid_data), (Tri::Yes, Tri::No));
        let bytes = std::fs::read(fx.path.join(format!("lane-{k}"))).unwrap();
        for i in 0..EACH {
            let at = i as usize * PIECE;
            let want = pattern(i * FILES as u64 + k as u64, PIECE);
            assert!(bytes[at..at + PIECE] == want, "file {k}, piece {i}");
        }
    }
}

/// Digests begun, of the writes [`meets`] watches.
static BEGUN: AtomicU32 = AtomicU32::new(0);

/// A digest that waits for a second write's to begin: 1 if one did, 0 after
/// ten seconds without.
fn meets(_: &[u8]) -> u64 {
    let _mine = BEGUN.fetch_add(1, Ordering::SeqCst);
    let start = std::time::Instant::now();
    while start.elapsed().as_secs() < 10 {
        if BEGUN.load(Ordering::SeqCst) >= 2 {
            return 1;
        }
        std::thread::yield_now();
    }
    0
}

/// Writes to two files are on two workers at the same time: each one's
/// digest, taken on its worker, sees the other's begin.
#[test]
fn test_two_files_writes_are_performed_at_the_same_time() {
    let fx = fixture("meet");
    let mut q = queue(&fx.p, Owner::Pool, 4);
    for k in 0..2u64 {
        let name = FileName::new(&format!("m-{k}")).unwrap();
        let f = fx.p.create_file(&fx.dir, &name).unwrap();
        let buf = fx.pool.take(BLOCK).unwrap();
        // Cut at its end: the head is the whole write.
        q.submit_digested(
            IoOp::Write {
                file: &f,
                offset: 0,
                buf,
                dsync: false,
            },
            k,
            Digest::new(meets, BLOCK),
        )
        .unwrap();
    }
    let mut out = CompletionBuf::with_capacity(2);
    let mut got = 0;
    while got < 2 {
        got += q.wait(2 - got, &mut out).unwrap();
    }
    for (c, d) in out.drain_digested() {
        assert_eq!(c.result, Ok(BLOCK));
        assert_eq!(d.unwrap().head(), 1, "write {} was alone", c.tag);
    }
}
