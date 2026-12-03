//! The inline queue's borrowed-memory forms (`Queue::perform_write`,
//! `Queue::perform_flush`), and the platform's, on a real file system, on
//! Linux and macOS: a
//! fresh directory under `$HOME` (never `/mnt/c`, which is 9p, nor a tmpfs
//! `/tmp`, which refuses direct I/O), removed afterwards.

#![cfg(any(target_os = "linux", target_os = "macos"))]
// Test setup unwraps (a failure is the test failing) and ignores results it
// does not inspect.
#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::path::PathBuf;

use store_io_buf::{BufPool, PoolConfig};
use store_io_platform::{
    CompletionBuf, FileMode, FileName, IoOp, Performed, Platform, Queue, QueueConfig,
};
use store_io_posix::PosixPlatform;

struct TempDir(PathBuf);

impl TempDir {
    /// A directory of its own for each test (`tag`): tests run in parallel.
    fn new(tag: &str) -> Self {
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let d = base.join(format!(
            ".store-io-posix-inline-{tag}-{}",
            std::process::id()
        ));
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

/// The inline queue performs a write from borrowed memory and a flush at
/// once (`Queue::perform_write`, `Queue::perform_flush`, V6g): the bytes
/// land (plain and durable writes alike), the same refusals as `perform`
/// (a read-only handle: EBADF; an offset past `off_t`: EINVAL), and with a
/// completion waiting nothing is performed.
#[test]
fn test_an_inline_queue_writes_borrowed_memory_and_flushes_at_once() {
    let t = TempDir::new("queue");
    let p = PosixPlatform::new();
    let dir = p.open_dir(&t.0, false).unwrap();
    let file = p.create_file(&dir, &name("data")).unwrap();
    let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 65536, 32)).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    assert!(q.performs(), "a default queue performs inline");
    p.allocate(&file, 8192).unwrap();
    let mut b = pool.take(8192).unwrap();
    b.as_mut_slice()[..4096].fill(0x5A);
    b.as_mut_slice()[4096..].fill(0xA5);
    let data = b.as_slice();
    assert_eq!(
        q.perform_write(&file, 0, &data[..4096], false),
        Some(Performed::Done(Ok(4096)))
    );
    assert_eq!(
        q.perform_write(&file, 4096, &data[4096..], true),
        Some(Performed::Done(Ok(4096)))
    );
    assert_eq!(q.in_flight(), 0, "nothing left in flight");
    assert_eq!(q.perform_flush(&file), Some(Performed::Done(Ok(0))));
    let op = IoOp::Read {
        file: &file,
        offset: 0,
        buf: pool.take(8192).unwrap(),
    };
    let Ok(Ok((Some(back), r))) = q.perform(op) else {
        panic!("the read was not performed");
    };
    assert_eq!(r, Ok(8192));
    assert_eq!(back.as_slice(), data, "both writes landed");
    // Refused as `perform` refuses.
    let ro = p
        .open_file(&dir, &name("data"), FileMode::ReadOnly)
        .unwrap();
    let ebadf = |d: Option<Performed>| matches!(d, Some(Performed::Refused(Some(e))) if e.code == libc::EBADF);
    assert!(ebadf(q.perform_write(&ro, 0, &data[..4096], false)));
    assert!(ebadf(q.perform_flush(&ro)));
    assert!(matches!(
        q.perform_write(&file, u64::MAX - 4095, &data[..4096], false),
        Some(Performed::Refused(Some(e))) if e.code == libc::EINVAL
    ));
    // A completion waiting: nothing performed.
    q.submit(
        IoOp::Write {
            file: &file,
            offset: 4096,
            buf: pool.take(4096).unwrap(),
            dsync: false,
        },
        9,
    )
    .map_err(|_| ())
    .unwrap();
    assert_eq!(q.perform_write(&file, 0, &data[..4096], false), None);
    assert_eq!(q.perform_flush(&file), None);
    let mut out = CompletionBuf::with_capacity(4);
    assert_eq!(q.wait(1, &mut out).unwrap(), 1);
    drop(out);
    assert_eq!(q.perform_flush(&file), Some(Performed::Done(Ok(0))));
}

/// The platform performs the same forms without a queue
/// (`Platform::perform_write`, `Platform::perform_flush`, D-184), whatever a
/// queue holds: the bytes land, with the same refusals.
#[test]
fn test_the_platform_writes_borrowed_memory_and_flushes_at_once() {
    let t = TempDir::new("platform");
    let p = PosixPlatform::new();
    assert!(p.performs_inline(), "the platform performs inline");
    let dir = p.open_dir(&t.0, false).unwrap();
    let file = p.create_file(&dir, &name("data")).unwrap();
    let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 65536, 32)).unwrap();
    p.allocate(&file, 8192).unwrap();
    let mut b = pool.take(8192).unwrap();
    b.as_mut_slice()[..4096].fill(0x3C);
    b.as_mut_slice()[4096..].fill(0xC3);
    let data = b.as_slice();
    // A queue holding a completion stops nothing.
    let mut q = p.queue(QueueConfig::default()).unwrap();
    q.submit(IoOp::FlushData { file: &file }, 1)
        .map_err(|_| ())
        .unwrap();
    assert_eq!(
        p.perform_write(&file, 0, &data[..4096], false),
        Some(Performed::Done(Ok(4096)))
    );
    assert_eq!(
        p.perform_write(&file, 4096, &data[4096..], true),
        Some(Performed::Done(Ok(4096)))
    );
    assert_eq!(p.perform_flush(&file), Some(Performed::Done(Ok(0))));
    let mut out = CompletionBuf::with_capacity(4);
    assert_eq!(q.wait(1, &mut out).unwrap(), 1);
    drop(out);
    let op = IoOp::Read {
        file: &file,
        offset: 0,
        buf: pool.take(8192).unwrap(),
    };
    let Ok(Ok((Some(back), r))) = q.perform(op) else {
        panic!("the read was not performed");
    };
    assert_eq!(r, Ok(8192));
    assert_eq!(back.as_slice(), data, "both writes landed");
    let ro = p
        .open_file(&dir, &name("data"), FileMode::ReadOnly)
        .unwrap();
    let ebadf = |d: Option<Performed>| matches!(d, Some(Performed::Refused(Some(e))) if e.code == libc::EBADF);
    assert!(ebadf(p.perform_write(&ro, 0, &data[..4096], false)));
    assert!(ebadf(p.perform_flush(&ro)));
    assert!(matches!(
        p.perform_write(&file, u64::MAX - 4095, &data[..4096], false),
        Some(Performed::Refused(Some(e))) if e.code == libc::EINVAL
    ));
}
