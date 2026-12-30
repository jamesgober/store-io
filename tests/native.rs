//! The simple API end to end on the real file system of the machine running
//! the tests (NTFS on Windows, ext4/XFS on Linux).
//!
//! Where the device is refused (a virtual disk with unverifiable durability,
//! or a file system mounted `nobarrier` as on CI runners), the store is opened
//! with the documented labelled override, and the test asserts that every
//! receipt says so. Nothing here weakens the class decision.

#![cfg(any(windows, target_os = "linux", target_os = "macos"))]
// Test setup unwraps (a failure is the test failing) and ignores values a
// given test does not inspect.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use store_io::{
    CopyOptions, Directory, DirectoryOptions, DirectoryReceipt, DurabilityClass, Error,
    ReceiptLabel, RegionKind, ScanItem, ShadowRegion, ShadowSnapshot, Store, StoreOptions, Trust,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        // $STORE_IO_TEST_DIR when set (CI: loop-mounted ext4 and XFS);
        // else $HOME on Linux (/tmp may be tmpfs) and %TEMP% on Windows.
        let base = std::env::var_os("STORE_IO_TEST_DIR")
            .or_else(|| std::env::var_os("HOME").filter(|_| cfg!(target_os = "linux")))
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let d = base.join(format!(
            ".store-io-native-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

/// Options for this machine: default trust where the device is accepted,
/// the labelled override where it is refused. Returns whether the override
/// was needed.
fn options_for(dir: &Path) -> (StoreOptions, bool) {
    let probe = store_io::probe(dir).unwrap();
    let refused = !matches!(probe.decision.durable_open, store_io::DurableOpen::Allowed);
    let opts = StoreOptions::default().with_trust(Trust::default().with_override_refusal(refused));
    (opts, refused)
}

/// A directory's options with the trust the store's have.
fn dir_opts(opts: &StoreOptions) -> DirectoryOptions {
    DirectoryOptions::default().with_trust(opts.trust.clone())
}

/// The plain open makes nothing; the options' `create` does.
#[test]
fn test_directory_open_makes_no_directory() {
    let t = TempDir::new("diropen");
    let (opts, _) = options_for(t.path());
    let at = t.path().join("absent");
    assert!(matches!(Directory::open(&at), Err(Error::NotFound { .. })));
    assert!(!at.exists());
    drop(Directory::open_with(&at, dir_opts(&opts).with_create(true)).unwrap());
    assert!(at.is_dir());
    let d = Directory::open_with(&at, dir_opts(&opts)).unwrap();
    d.replace("A", b"1").unwrap();
    d.sync().unwrap();
    assert_eq!(d.decision().map(|x| x.class), d.class());
    assert!(d.class().is_some());
}

/// What `docs/API.md`, section 20, promises of the traits a caller
/// implements: used as trait objects, by one that is not `Send` and borrows.
#[test]
fn test_a_sink_and_a_source_may_borrow_and_stay_on_their_thread() {
    use store_io::{Chunk, ExportHeader, ExportSink, ImportSource, RegionInfo, SinkError};
    struct Borrows<'a>(&'a std::cell::Cell<u32>);
    impl ExportSink for Borrows<'_> {
        fn begin(&mut self, _: &ExportHeader) -> Result<(), SinkError> {
            self.0.set(self.0.get() + 1);
            Ok(())
        }
        fn region(&mut self, _: &RegionInfo) -> Result<(), SinkError> {
            Ok(())
        }
        fn data(&mut self, _: Chunk) -> Result<(), SinkError> {
            Ok(())
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
    }
    impl ImportSource for Borrows<'_> {
        fn header(&mut self) -> Result<ExportHeader, SinkError> {
            self.0.set(self.0.get() + 1);
            Err(SinkError::Other(7))
        }
        fn next_region(&mut self) -> Result<Option<RegionInfo>, SinkError> {
            Ok(None)
        }
        fn read(&mut self, _: &mut [u8]) -> Result<usize, SinkError> {
            Ok(0)
        }
    }
    let t = TempDir::new("traits");
    let (opts, _) = options_for(t.path());
    let s = Store::create(t.path().join("s"), opts.clone()).unwrap();
    let calls = std::cell::Cell::new(0);
    let mut own = Borrows(&calls);
    let sink: &mut dyn ExportSink = &mut own;
    assert!(s.export(sink).unwrap().complete);
    let to = t.path().join("restored");
    std::fs::create_dir(&to).unwrap();
    let source: &mut dyn ImportSource = &mut own;
    let e = store_io::import(
        source,
        &to,
        store_io::ImportOptions::default().with_store(opts),
    )
    .unwrap_err();
    assert_eq!(e.source, Some(SinkError::Other(7)));
    assert_eq!(calls.get(), 2);
}

/// The calls of `Store` that no other test here makes: each does what its
/// name says, not what a neighbour's does.
#[test]
fn test_the_stores_own_calls() {
    use store_io::{ExportOptions, FileSinkOptions, RegionOptions, ShadowOptions};
    let t = TempDir::new("calls");
    let (opts, _) = options_for(t.path());
    let sized = |n: u64| RegionOptions::default().with_size(n);
    let path = t.path().join("s");
    let s = Store::create(&path, opts.clone().with_region_defaults(sized(1 << 20))).unwrap();
    assert_eq!(s.volume(), s.report().volume);
    let log = s.provision_append_region_default("log").unwrap();
    let log2 = s
        .provision_append_region_with("log2", sized(2 << 20))
        .unwrap();
    let pages = s.provision_page_region_default("pages").unwrap();
    assert_eq!(
        [log.size(), log2.size(), pages.size()],
        [1 << 20, 2 << 20, 1 << 20]
    );
    let shadow = ShadowOptions::new(16);
    drop(s.provision_shadow_region_with("shadow", shadow).unwrap());
    let kind = |n: &str| {
        s.regions()
            .into_iter()
            .find(|r| r.name == n)
            .map(|r| r.kind)
    };
    assert_eq!(kind("log2"), Some(RegionKind::Append));
    assert_eq!(kind("pages"), Some(RegionKind::Page));
    assert_eq!(kind("shadow"), Some(RegionKind::Shadow));
    // A region takes its data area and what the format puts around it.
    let extent = s.extent_of(1 << 20).unwrap();
    assert!(extent > 1 << 20 && extent < 2 << 20, "{extent}");
    s.set_cap(9, Some(1));
    let capped = s.reserve_for(9, 1 << 20);
    assert!(matches!(capped, Err(Error::NoSpace { .. })), "{capped:?}");
    s.set_cap(9, None);
    drop(s.reserve_for(9, 1 << 20).unwrap());
    let bs = pages.block_size();
    let block = vec![7u8; bs as usize];
    let _receipt = pages.write_durable(pages.pos(bs).unwrap(), &block).unwrap();
    let range = pages.stream_range(bs..2 * bs).unwrap();
    let read: Vec<u8> = s
        .prefetch(&[range], store_io::StreamOptions::default())
        .unwrap()
        .flat_map(|c| c.unwrap().bytes().to_vec())
        .collect();
    assert_eq!(read, block);
    let to = t.path().join("export");
    std::fs::create_dir(&to).unwrap();
    let file_opts = FileSinkOptions::default();
    let mut sink = store_io::file_sink(&to, file_opts).unwrap();
    let only = ExportOptions::default().with_regions(vec!["pages".to_owned()]);
    let r = s.export_with(&mut sink, only).unwrap();
    assert!(r.complete);
    assert_eq!(r.regions, 1);
    // No page is stale: nothing to accept.
    s.accept_page_rollback(&[0]).unwrap();
    assert!(s.repairs().is_empty());
    let _counts = s.observe();
    assert!(s.poisoned().is_none());
    s.poison();
    assert!(s.poisoned().is_some());
    assert!(matches!(
        log.append_durable(b"x"),
        Err(Error::Poisoned { .. })
    ));
}

/// A set's calls that take a region, a position and dependencies.
#[test]
fn test_the_sets_own_calls() {
    use store_io::submit::{Done, SubmitterConfig, WriteMode};
    let t = TempDir::new("setcalls");
    let (opts, _) = options_for(t.path());
    let make = |n: &str| Store::create(t.path().join(n), opts.clone()).unwrap();
    let (a, b) = (make("a"), make("b"));
    let data = a.provision_append_region("data", 1 << 20).unwrap();
    let more = a.provision_page_region("more", 1 << 20).unwrap();
    let log = b.provision_append_region("log", 1 << 20).unwrap();
    let pages = b.provision_page_region("pages", 1 << 20).unwrap();
    let set = store_io::StoreSet::new([a.clone(), b.clone()]).unwrap();
    let bs = pages.block_size() as usize;
    let page = |v: u8| vec![v; bs];
    let (_at, dep) = data.append_durable(&page(1)).unwrap();
    let at = |n: u64| pages.pos(n * bs as u64).unwrap();
    let ticket = set.write_after(&pages, &[dep], at(1), &page(3)).unwrap();
    let _receipts = set.barrier(&[&ticket]).unwrap();
    let each = set.barrier_each(&[&ticket]).unwrap();
    assert_eq!(
        (each.total(), each.succeeded()),
        (1, 1),
        "one result per ticket"
    );
    let _receipts = each.all().unwrap();
    let mut sub = b.submitter(SubmitterConfig::default()).unwrap();
    let filled = |sub: &store_io::Submitter, v: u8| {
        let mut buf = sub.take_buf(bs).unwrap();
        buf.as_mut_slice().fill(v);
        buf
    };
    let buf = filled(&sub, 4);
    let durable = WriteMode::Durable;
    set.submit_write_after(&mut sub, &pages, &[dep], at(2), buf, durable, 41)
        .unwrap();
    let buf = filled(&sub, 5);
    let _pos = set
        .submit_append_after(&mut sub, &log, &[dep], buf, durable, 42)
        .unwrap();
    let mut tags = Vec::new();
    while tags.len() < 2 {
        for c in sub.wait(1).unwrap() {
            assert!(matches!(c.outcome, Ok(Done::Written(_))), "{:?}", c.outcome);
            tags.push(c.tag);
        }
    }
    tags.sort_unstable();
    assert_eq!(tags, [41, 42]);
    let mut got = vec![0u8; 3 * bs];
    pages.read(at(0), &mut got).unwrap();
    assert!(got[bs..2 * bs].iter().all(|&x| x == 3));
    assert!(got[2 * bs..].iter().all(|&x| x == 4));
    // Recycled since: only the set, which knows both stores, can tell.
    let data = data.recycle().unwrap();
    let stale = |r: Result<store_io::WriteTicket, Error>| match r.unwrap_err() {
        Error::NotWritten { cause, .. } => cause == store_io::NotWrittenCause::StaleGeneration,
        _ => false,
    };
    assert!(stale(set.write_after(&pages, &[dep], at(0), &page(7))));
    assert!(stale(set.append_after(&log, &[dep], &page(7))));
    drop(data);
    // One device under both: no second copy to rely on.
    let both = [(&pages, at(3)), (&more, more.pos(0).unwrap())];
    assert!(matches!(
        set.ditto_pages(&both, &page(6)),
        Err(Error::NotWritten {
            cause: store_io::NotWrittenCause::SameDevice,
            ..
        })
    ));
}

/// A set gives back the stores it was made of, as the facade's own type.
#[test]
fn test_a_store_set_holds_stores() {
    let t = TempDir::new("setstores");
    let (opts, _) = options_for(t.path());
    let make = |n: &str| Store::create(t.path().join(n), opts.clone()).unwrap();
    let (a, b) = (make("a"), make("b"));
    let want = [a.report().volume, b.report().volume];
    let set = store_io::StoreSet::new([a, b]).unwrap();
    let volume = |s: &Store| s.report().volume;
    assert_eq!(set.iter().map(volume).collect::<Vec<_>>(), want);
    assert_eq!([volume(&set[0]), volume(&set[1])], want);
    assert_eq!(set.len(), 2);
    for (s, v) in (&set).into_iter().zip(want) {
        assert_eq!(volume(s), v);
    }
}

#[test]
fn test_store_round_trip_on_the_real_file_system() {
    let t = TempDir::new("store");
    let (opts, overridden) = options_for(t.path());
    let path = t.path().join("orders");
    let store = Store::create(&path, opts.clone()).unwrap();
    let class = store.report().decision.class;
    // An unsafe store exists only through the explicit, labelled override.
    if class == DurabilityClass::Unsafe {
        assert!(overridden, "an unsafe store opened without the override");
    }

    let wal = store.provision_append_region("wal", 8 << 20).unwrap();
    let (pos, receipt) = wal.append_durable(b"order 1001").unwrap();
    assert_eq!(receipt.class(), class);
    assert_eq!(
        matches!(receipt.label(), ReceiptLabel::Overridden(_)),
        overridden
    );
    let mut batch = wal.batch();
    for i in 0..100u32 {
        batch
            .append(format!("order {}", 2000 + i).as_bytes())
            .unwrap();
    }
    let (bpos, _) = batch.commit().unwrap();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let (big_pos, _) = wal.append_durable(&big).unwrap();

    let pages = store.provision_page_region("pages", 1 << 20).unwrap();
    let bs = pages.block_size() as usize;
    pages
        .write_durable(pages.pos(0).unwrap(), &vec![7u8; bs])
        .unwrap();
    let manifest = store.provision_slot("manifest").unwrap();
    manifest.commit(b"wal@0").unwrap();
    let mut reservation = store.reserve_for(9, 2 << 20).unwrap();
    reservation
        .provision_page_region("tenant9", 1 << 20)
        .unwrap();
    drop((reservation, batch, wal, pages, manifest, store));

    // Read-only recovery: scan finds every record; nothing changes.
    let ro = Store::open_readonly(&path).unwrap();
    let wal = ro.append_region("wal").unwrap();
    let mut first = vec![0u8; 10];
    wal.read(pos.offset(), &mut first).unwrap();
    assert_eq!(&first, b"order 1001");
    let mut seen = Vec::new();
    let summary = wal
        .scan(0, |item| {
            if let ScanItem::Data { offset, bytes } = item {
                seen.push((offset, bytes.len()));
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(summary.unreadable, 0);
    assert_eq!(summary.end, wal.size());
    let mut back = vec![0u8; big.len()];
    wal.read(big_pos.offset(), &mut back).unwrap();
    assert!(back == big, "large append round trip");
    let mut rec = vec![0u8; 10];
    wal.read(bpos.offset(), &mut rec).unwrap();
    assert_eq!(&rec, b"order 2000");
    assert!(matches!(wal.append(b"x"), Err(Error::NotWritten { .. })));
    drop((wal, ro));

    // Writable reopen: positions resume where the caller says.
    let store = Store::open_with(&path, opts).unwrap();
    assert_eq!(
        store.slot("manifest").unwrap().read().unwrap().unwrap(),
        b"wal@0"
    );
    let wal = store.append_region("wal").unwrap();
    assert!(matches!(wal.append(b"x"), Err(Error::NotWritten { .. })));
    let end = big_pos.offset() + big.len() as u64;
    wal.resume_at(end).unwrap();
    let (next, _) = wal.append_durable(b"after reopen").unwrap();
    assert!(next.offset() >= end);
    assert!(
        store
            .space()
            .tags
            .iter()
            .any(|t| t.tag == 9 && t.physical > 0)
    );
    // A second writable open of the same store is refused.
    assert!(matches!(Store::open(&path), Err(Error::Locked)));
}

#[test]
fn test_directory_replace_on_the_real_file_system() {
    let t = TempDir::new("dir");
    let (opts, _) = options_for(t.path());
    let dir =
        Directory::open_with(t.path().join("meta"), dir_opts(&opts).with_create(true)).unwrap();
    for (i, len) in [0usize, 15, 4096, 10_000].into_iter().enumerate() {
        let data: Vec<u8> = (0..len).map(|j| (i + j) as u8).collect();
        dir.replace("CURRENT", &data).unwrap();
        assert_eq!(dir.read("CURRENT").unwrap(), data);
        // Ordinary tools see the exact bytes too.
        assert_eq!(
            std::fs::read(t.path().join("meta").join("CURRENT")).unwrap(),
            data
        );
    }
    dir.remove("CURRENT").unwrap();
    assert!(matches!(dir.read("CURRENT"), Err(Error::NotFound { .. })));
    assert!(dir.class().is_some());
}

/// Releasing a region on the real file system gives its space back without
/// touching anything else: the regions on either side, the slots and the
/// table read back exactly, before and after a reopen, and a region
/// provisioned into the freed space works. On Windows the release trims in
/// place, so the container keeps its length and never becomes sparse (a
/// sparse file may allocate on overwrite, which would cost the store its
/// class).
#[test]
fn test_releasing_a_region_leaves_its_neighbours_and_the_metadata_intact() {
    let t = TempDir::new("release");
    let (opts, _overridden) = options_for(t.path());
    let path = t.path().join("columns");
    let store = Store::create(&path, opts.clone()).unwrap();
    let fill =
        |tag: u8, len: usize| -> Vec<u8> { (0..len).map(|i| tag ^ (i % 253) as u8).collect() };
    let size = 1u64 << 20;
    let names = ["left", "middle", "right"];
    for (i, name) in names.iter().enumerate() {
        let r = store.provision_page_region(name, size).unwrap();
        r.write_durable(r.pos(0).unwrap(), &fill(i as u8 + 1, size as usize))
            .unwrap();
    }
    let manifest = store.provision_slot("manifest").unwrap();
    manifest.commit(b"left,middle,right").unwrap();
    let container = path.join(store_io::CONTAINER);
    let len_before = std::fs::metadata(&container).unwrap().len();

    store.page_region("middle").unwrap().release().unwrap();

    let check = |s: &Store| {
        for (i, name) in names.iter().enumerate().filter(|(_, n)| **n != "middle") {
            let r = s.page_region(name).unwrap();
            let mut back = vec![0u8; size as usize];
            r.read(r.pos(0).unwrap(), &mut back).unwrap();
            assert!(back == fill(i as u8 + 1, size as usize), "{name} changed");
        }
        assert!(matches!(
            s.page_region("middle"),
            Err(Error::NotFound { .. })
        ));
        assert_eq!(
            s.slot("manifest").unwrap().read().unwrap().unwrap(),
            b"left,middle,right"
        );
        assert!(s.unavailable_regions().is_empty());
    };
    check(&store);
    assert_eq!(std::fs::metadata(&container).unwrap().len(), len_before);
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
        let attrs = std::fs::metadata(&container).unwrap().file_attributes();
        assert_eq!(
            attrs & FILE_ATTRIBUTE_SPARSE_FILE,
            0,
            "the container became sparse"
        );
    }
    drop((manifest, store));

    let store = Store::open_with(&path, opts).unwrap();
    check(&store);
    // The freed space is reused and reads back what was written.
    let again = store.provision_page_region("again", size).unwrap();
    let data = fill(9, size as usize);
    again.write_durable(again.pos(0).unwrap(), &data).unwrap();
    let mut back = vec![0u8; size as usize];
    again.read(again.pos(0).unwrap(), &mut back).unwrap();
    assert!(back == data, "the reused space did not read back");
    check(&store);
}

/// D-092: a read-only open works on a container the process may not write
/// (a read-only file, as on a read-only mount or a backup copy), and two
/// readers open it at once.
#[test]
fn test_a_write_protected_store_opens_read_only_for_two_readers() {
    let t = TempDir::new("ro");
    let (opts, _overridden) = options_for(t.path());
    let path = t.path().join("backup");
    let store = Store::create(&path, opts).unwrap();
    let wal = store.provision_append_region("wal", 1 << 20).unwrap();
    let (pos, _) = wal.append_durable(b"kept in the backup").unwrap();
    drop((wal, store));

    let container = path.join(store_io::CONTAINER);
    let set_read_only = |on: bool| {
        let mut perms = std::fs::metadata(&container).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(on);
        std::fs::set_permissions(&container, perms).unwrap();
    };
    set_read_only(true);
    let first = Store::open_readonly(&path);
    let second = Store::open_readonly(&path);
    // Writable opens need write rights (unless the tests run as root).
    let writable = Store::open(&path);
    set_read_only(false);
    let (first, second) = (first.unwrap(), second.unwrap());
    for s in [&first, &second] {
        let mut out = vec![0u8; 18];
        s.append_region("wal")
            .unwrap()
            .read(pos.offset(), &mut out)
            .unwrap();
        assert_eq!(out, b"kept in the backup");
    }
    if cfg!(windows) {
        assert!(writable.is_err(), "a writable open of a read-only file");
    }
}

/// The platform's coarse clock (`GetTickCount64`, `CLOCK_MONOTONIC_COARSE`)
/// advances with real time: `oldest_outstanding` ages depend on it.
#[cfg(feature = "engine")]
#[test]
fn test_the_coarse_clock_advances_with_real_time() {
    use store_io_platform::Platform;
    let p = store_io::NativePlatform::new();
    let t0 = p.monotonic_ms();
    std::thread::sleep(std::time::Duration::from_millis(250));
    let t1 = p.monotonic_ms();
    // Coarse resolution is at most 16 ms; allow a generous margin.
    let moved = t1.wrapping_sub(t0);
    assert!(
        t1 >= t0 + 200,
        "the clock advanced only {moved} ms in 250 ms"
    );
    assert!(moved < 10_000, "the clock jumped {moved} ms in 250 ms");
}

/// Page batches of several writes and reads larger than one buffer run on
/// the parallel lanes (D-096): on the Linux synchronous tier through the
/// submit pool, on io_uring and on Windows (IOCP) in the kernel. Every byte
/// comes back as written, one-page batches stay on the caller's thread, and
/// the pool is reported where there is one.
#[test]
fn test_parallel_page_batches_and_large_reads_round_trip() {
    let t = TempDir::new("parallel");
    let (opts, _) = options_for(t.path());
    // A store opened through the simple API has a platform, and so a pool,
    // of its own: its size is this store's choice.
    let opts = opts.with_submit_pool_threads(3);
    let store = Store::create(t.path().join("pages"), opts).unwrap();
    let pages = store.provision_page_region("pages", 16 << 20).unwrap();
    let bs = pages.block_size() as usize;
    let page = |round: u8, i: usize| -> Vec<u8> {
        (0..bs)
            .map(|k| (k as u8) ^ (i as u8).wrapping_mul(31) ^ round)
            .collect()
    };
    // 48 blocks spread over the first 8 MiB (a batch stages each write in a
    // pool buffer: 64 per size class by default).
    let stride = (8 << 20) / 48 / bs * bs;
    let mut one = pages.batch();
    one.write(pages.pos(0).unwrap(), &page(0, 0)).unwrap();
    one.commit().unwrap();
    assert_eq!(
        store.submit_pool_threads(),
        None,
        "a one-write batch started the pool"
    );
    for round in 1..=3u8 {
        let mut batch = pages.batch();
        // Staged in reverse order: the batch sorts them.
        for i in (0..48).rev() {
            batch
                .write(pages.pos((i * stride) as u64).unwrap(), &page(round, i))
                .unwrap();
        }
        batch.commit().unwrap();
        let mut back = vec![0u8; 8 << 20];
        assert_eq!(
            pages.read(pages.pos(0).unwrap(), &mut back).unwrap(),
            back.len()
        );
        for i in 0..48 {
            let at = i * stride;
            assert!(
                back[at..at + bs] == page(round, i),
                "round {round}: block {i} differs"
            );
        }
    }
    // Only the Linux synchronous tier runs operations on a pool; io_uring
    // runs them in the kernel.
    if store.report().io.interface == store_io::IoInterface::Synchronous {
        assert_eq!(store.submit_pool_threads(), Some(3));
    } else {
        assert_eq!(store.submit_pool_threads(), None);
    }
    assert_eq!(store.oldest_outstanding(), None);
}

/// The engine-layer submitter end to end on the real file system (D-098):
/// its operations run on the submit pool on Linux and on IOCP on Windows.
/// Appends and page writes complete in any order, land exactly where
/// submission said, every ticket syncs, and reads through the submitter
/// return every byte.
#[test]
fn test_submitter_round_trips_on_the_real_file_system() {
    use store_io::submit::{Done, SubmitterConfig};
    let full = |e: &Error| {
        matches!(
            e,
            Error::NotWritten {
                cause: store_io::NotWrittenCause::QueueFull,
                ..
            }
        )
    };
    let t = TempDir::new("submitter");
    let (opts, _) = options_for(t.path());
    let store = Store::create(t.path().join("sub"), opts).unwrap();
    let wal = store.provision_append_region("wal", 16 << 20).unwrap();
    let pages = store.provision_page_region("pages", 16 << 20).unwrap();
    let bs = pages.block_size() as usize;
    let record = |i: u64, len: usize| -> Vec<u8> {
        (0..len)
            .map(|k| (k as u8).wrapping_mul(13) ^ (i as u8).wrapping_mul(29) ^ 0xA5)
            .collect()
    };
    let mut sub = store
        .submitter(SubmitterConfig::default().with_depth(32))
        .unwrap();
    let mut placed = Vec::new();
    let mut done = Vec::new();
    for i in 0..64u64 {
        let len = 1 + (i as usize * 1531) % (3 * bs);
        let mut buf = sub.take_buf(len).unwrap();
        buf.as_mut_slice().copy_from_slice(&record(i, len));
        let at = loop {
            match sub.append(&wal, buf, store_io::submit::WriteMode::Plain, i) {
                Ok(pos) => break pos.offset(),
                Err(r) => {
                    assert!(full(&r.error), "{:?}", r.error);
                    buf = r.buf.unwrap();
                    done.extend(sub.wait(1).unwrap());
                }
            }
        };
        placed.push((at, len));
        let mut page = sub.take_buf(bs).unwrap();
        page.as_mut_slice().copy_from_slice(&record(1000 + i, bs));
        let pos = pages.pos(i * 3 * bs as u64).unwrap();
        while let Err(r) = sub.write(
            &pages,
            pos,
            page,
            store_io::submit::WriteMode::Plain,
            1000 + i,
        ) {
            assert!(full(&r.error), "{:?}", r.error);
            page = r.buf.unwrap();
            done.extend(sub.wait(1).unwrap());
        }
    }
    while sub.in_flight() > 0 {
        done.extend(sub.wait(sub.in_flight()).unwrap());
    }
    done.extend(sub.reap());
    assert_eq!(done.len(), 128);
    let mut last = None;
    for c in done {
        let Ok(Done::Written(w)) = c.outcome else {
            panic!("operation {} failed: {:?}", c.tag, c.outcome);
        };
        if c.tag >= 1000 {
            assert_eq!(w.ticket.pos().offset(), (c.tag - 1000) * 3 * bs as u64);
            pages.sync_through(&w.ticket).unwrap();
        } else {
            assert_eq!(w.ticket.pos().offset(), placed[c.tag as usize].0);
            if c.tag == 63 {
                last = Some(w.ticket);
            }
        }
    }
    wal.sync_through(&last.unwrap()).unwrap();
    for (i, &(at, len)) in placed.iter().enumerate() {
        let buf = sub.take_buf(len.div_ceil(bs) * bs).unwrap();
        sub.read_append(&wal, at, buf, i as u64).unwrap();
        let buf = sub.take_buf(bs).unwrap();
        let pos = pages.pos(i as u64 * 3 * bs as u64).unwrap();
        sub.read_page(&pages, pos, buf, 1000 + i as u64).unwrap();
        for c in sub.wait(2).unwrap() {
            let Ok(Done::Read { len: n }) = c.outcome else {
                panic!("read {} failed: {:?}", c.tag, c.outcome);
            };
            let got = c.buf.unwrap();
            if c.tag >= 1000 {
                assert_eq!(n, bs);
                assert!(got.as_slice() == record(c.tag, bs), "page {i} differs");
            } else {
                assert!(
                    got.as_slice()[..len] == record(i as u64, len),
                    "append {i} differs"
                );
                assert!(got.as_slice()[len..].iter().all(|&b| b == 0));
            }
        }
    }
    assert_eq!(sub.in_flight(), 0);
    drop(sub);
    assert_eq!(store.oldest_outstanding(), None);
}

/// Durable submitter writes and barriers on the real file system: the flush
/// thread's wake reaches a submitter blocked in its queue (IOCP on Windows,
/// the submit pool on Linux), and every receipt covers its write.
#[test]
fn test_durable_submitter_writes_on_the_real_file_system() {
    use store_io::submit::{Done, SubmitterConfig, WriteMode};
    let t = TempDir::new("durable");
    let (opts, _) = options_for(t.path());
    let store = Store::create(t.path().join("d"), opts).unwrap();
    let wal = store.provision_append_region("wal", 8 << 20).unwrap();
    let pages = store.provision_page_region("pages", 8 << 20).unwrap();
    let bs = pages.block_size() as usize;
    let mut sub = store
        .submitter(SubmitterConfig::default().with_depth(128))
        .unwrap();
    let mut done = Vec::new();
    for i in 0..32u64 {
        let mut buf = sub.take_buf(300 + i as usize).unwrap();
        buf.as_mut_slice().fill(i as u8);
        sub.append(&wal, buf, WriteMode::Durable, i).unwrap();
        // Reads in flight alongside, so waits block in the queue.
        let buf = sub.take_buf(bs).unwrap();
        sub.read_page(&pages, pages.pos(0).unwrap(), buf, 1000 + i)
            .unwrap();
    }
    sub.barrier_all(5000).unwrap();
    while sub.in_flight() > 0 {
        done.extend(sub.wait(1).unwrap());
    }
    done.extend(sub.reap());
    assert_eq!(done.len(), 65);
    for c in done {
        match (c.tag, c.outcome) {
            (5000, Ok(Done::Flushed)) => {}
            (t, Ok(Done::Read { .. })) if t >= 1000 => {}
            (t, Ok(Done::Written(w))) if t < 32 => {
                assert!(w.receipt.unwrap().covers(&w.ticket), "write {t}");
            }
            (t, other) => panic!("operation {t}: {other:?}"),
        }
    }
    drop(sub);
    assert_eq!(store.oldest_outstanding(), None);
}

/// A 4 MiB durable append from one buffer on the real file system: one OS
/// write (D-101), read back byte for byte.
#[test]
fn test_a_4_mib_submitter_append_on_the_real_file_system() {
    use store_io::submit::{Done, SubmitterConfig, WriteMode};
    let t = TempDir::new("large");
    let (opts, _) = options_for(t.path());
    let store = Store::create(t.path().join("l"), opts).unwrap();
    let wal = store.provision_append_region("wal", 16 << 20).unwrap();
    let mut sub = store.submitter(SubmitterConfig::default()).unwrap();
    let len = sub.max_buf();
    assert_eq!(len, 4 << 20);
    let bytes: Vec<u8> = (0..len).map(|k| (k as u8) ^ (k >> 13) as u8).collect();
    let mut buf = sub.take_buf(len).unwrap();
    buf.as_mut_slice().copy_from_slice(&bytes);
    let at = sub
        .append(&wal, buf, WriteMode::Durable, 1)
        .unwrap()
        .offset();
    let c = sub.wait(1).unwrap().next().unwrap();
    let Ok(Done::Written(w)) = c.outcome else {
        panic!("{:?}", c.outcome)
    };
    assert!(w.receipt.unwrap().covers(&w.ticket));
    let buf = sub.take_buf(len).unwrap();
    sub.read_append(&wal, at, buf, 2).unwrap();
    let c = sub.wait(1).unwrap().next().unwrap();
    assert!(
        c.buf.unwrap().as_slice() == bytes,
        "4 MiB read back differs"
    );
}

/// The store reports the kernel interface its I/O uses and why (D-082).
/// On Linux, `Auto` takes io_uring exactly when an explicit `Uring` choice
/// is accepted, `Sync` is always honoured, and a store written on one tier
/// reads back on the other.
#[test]
fn test_the_io_tier_is_chosen_and_reported() {
    use store_io::{IoInterface, LinuxTier, Op};
    let t = TempDir::new("tier");
    let (opts, _) = options_for(t.path());
    // Two lanes: on io_uring each ring holds two descriptors (a store's
    // parallel lanes and submitters; its lone-operation lanes are inline,
    // D-104), and tests running beside this one could otherwise exhaust the
    // process's limit and make `Auto` fall back (correctly, but not what is
    // checked here).
    let at = |tier| opts.clone().with_linux_tier(tier).with_queues(2);
    let path = t.path().join("tiers");
    let store = Store::create(&path, at(LinuxTier::Sync)).unwrap();
    let io = store.report().io.clone();
    let line = format!("io               {} ({})", io.interface, io.reason);
    assert!(store.report().to_string().contains(&line));
    let wal = store.provision_append_region("wal", 1 << 20).unwrap();
    let ticket = wal.append(b"written on one tier").unwrap();
    wal.sync_through(&ticket).unwrap();
    drop((wal, store));
    if cfg!(windows) {
        assert_eq!(io.interface, IoInterface::Iocp);
        return;
    }
    // macOS has one path, whatever the tier asks.
    if cfg!(target_os = "macos") {
        assert_eq!(io.interface, IoInterface::Synchronous);
        return;
    }
    assert_eq!(
        (io.interface, io.reason.as_str()),
        (IoInterface::Synchronous, "chosen")
    );
    let auto = Store::open_with(&path, at(LinuxTier::Auto)).unwrap();
    // A submitter's queue is a ring on the io_uring tier: the live path then
    // counts it (the report is as of the open, before any ring exists).
    let sub = auto
        .submitter(store_io::submit::SubmitterConfig::default())
        .unwrap();
    let auto_io = auto.io_path();
    drop(sub);
    let wal = auto.append_region("wal").unwrap();
    let mut back = vec![0u8; 19];
    wal.read(ticket.pos().offset(), &mut back).unwrap();
    assert_eq!(back, b"written on one tier");
    drop((wal, auto));
    let ro = Store::open_readonly_with(&path, at(LinuxTier::Sync)).unwrap();
    assert_eq!(ro.report().io.interface, IoInterface::Synchronous);
    drop(ro);
    match Store::open_with(&path, at(LinuxTier::Uring)) {
        Ok(s) => {
            assert!(
                std::env::var_os("STORE_IO_EXPECT_NO_URING").is_none(),
                "io_uring works where STORE_IO_EXPECT_NO_URING says it is refused"
            );
            assert_eq!(s.report().io.interface, IoInterface::IoUring);
            assert_eq!(auto_io.interface, IoInterface::IoUring);
            assert!(auto_io.reason.starts_with("auto"), "{auto_io:?}");
            assert!(!auto_io.reason.contains("synchronous"), "{auto_io:?}");
        }
        Err(Error::Io { op: Op::Queue, .. }) => {
            assert!(
                std::env::var_os("STORE_IO_EXPECT_URING").is_none(),
                "io_uring refused where STORE_IO_EXPECT_URING says it works"
            );
            assert_eq!(auto_io.interface, IoInterface::Synchronous);
            assert!(auto_io.reason.contains("io_uring refused"), "{auto_io:?}");
        }
        Err(e) => panic!("{e}"),
    }
}

/// A store with `register_file` (D-078, Linux io_uring): a submitter's
/// writes and reads round-trip, and the live path says what its ring
/// registered; with it off, the same round trip registers nothing.
#[cfg(target_os = "linux")]
#[test]
fn test_a_registered_file_round_trips_and_is_reported() {
    use store_io::LinuxTier;
    use store_io::submit::{Done, SubmitterConfig, WriteMode};
    let t = TempDir::new("registered");
    let (opts, _) = options_for(t.path());
    for on in [true, false] {
        let opts = opts
            .clone()
            .with_linux_tier(LinuxTier::Uring)
            .with_register_file(on);
        let store = match Store::create(t.path().join(format!("s-{on}")), opts) {
            Ok(s) => s,
            Err(e) => {
                assert!(
                    std::env::var_os("STORE_IO_EXPECT_URING").is_none(),
                    "io_uring refused ({e}) where STORE_IO_EXPECT_URING says it works"
                );
                return;
            }
        };
        let pages = store.provision_page_region("p", 1 << 20).unwrap();
        let mut sub = store
            .submitter(SubmitterConfig::default().with_depth(4))
            .unwrap();
        let path = store.io_path();
        if on {
            assert!(
                path.reason.contains("asked on 1 ring(s)")
                    && path.reason.contains("a direct descriptor on 1"),
                "{path:?}"
            );
        } else {
            assert!(!path.reason.contains("registration"), "{path:?}");
        }
        let bs = pages.block_size();
        let mut buf = sub.take_buf(bs as usize).unwrap();
        buf.as_mut_slice().fill(0x6B);
        sub.write(&pages, pages.pos(2 * bs).unwrap(), buf, WriteMode::Plain, 1)
            .map_err(|r| r.error)
            .unwrap();
        for c in sub.wait(1).unwrap() {
            assert!(matches!(c.outcome, Ok(Done::Written(_))));
        }
        let buf = sub.take_buf(bs as usize).unwrap();
        sub.read_page(&pages, pages.pos(2 * bs).unwrap(), buf, 2)
            .map_err(|r| r.error)
            .unwrap();
        let c = sub.wait(1).unwrap().next().unwrap();
        assert!(matches!(c.outcome, Ok(Done::Read { len }) if len == bs as usize));
        assert!(c.buf.unwrap().as_slice().iter().all(|&b| b == 0x6B));
        let mut out = vec![0u8; bs as usize];
        pages.read(pages.pos(2 * bs).unwrap(), &mut out).unwrap();
        assert!(
            out.iter().all(|&b| b == 0x6B),
            "the blocking read disagrees ({on})"
        );
    }
}

/// Flushes in flight on the real file system (D-124): eight writers append
/// durably with four flushes allowed; every receipt covers its append and
/// every append reads back after a reopen. Linux (4.16 and later) runs the
/// four when the store needs flushes; Windows, which cannot yet be shown to
/// keep flush failures per handle, runs one.
#[test]
fn test_flushes_in_flight_on_the_real_file_system() {
    let t = TempDir::new("flushes");
    let (mut opts, _) = options_for(t.path());
    opts.flushes_in_flight = 4;
    let store = Store::create(t.path().join("f"), opts.clone()).unwrap();
    let ran = store.report().flushes_in_flight;
    if cfg!(windows) {
        assert_eq!(ran, 1);
    } else {
        assert!(ran == 1 || ran == 4, "{ran}");
    }
    let wal = store.provision_append_region("wal", 8 << 20).unwrap();
    let acked = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for w in 0..8u8 {
            let (wal, acked) = (&wal, &acked);
            scope.spawn(move || {
                for i in 0..50u8 {
                    let data = vec![w.wrapping_mul(31).wrapping_add(i); 700];
                    let (pos, receipt) = wal.append_durable(&data).unwrap();
                    assert!(receipt.durable_through() >= pos.offset() + data.len() as u64);
                    acked.lock().unwrap().push((pos.offset(), data));
                }
            });
        }
    });
    // Linux 4.16 and later keep flush failures per handle.
    let per_handle = std::fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|r| {
        let mut v = r
            .trim()
            .split(|c: char| !c.is_ascii_digit())
            .map(|x| x.parse::<u32>().unwrap_or(0));
        (v.next().unwrap_or(0), v.next().unwrap_or(0)) >= (4, 16)
    });
    if store.domain_stats().flushes > 0 && per_handle {
        assert_eq!(
            ran, 4,
            "flushes were needed and the kernel keeps errors per handle"
        );
    }
    drop((wal, store));
    let store = Store::open_with(t.path().join("f"), opts).unwrap();
    let wal = store.append_region("wal").unwrap();
    for (at, data) in acked.into_inner().unwrap() {
        let mut out = vec![0u8; data.len()];
        assert_eq!(wal.read(at, &mut out).unwrap(), data.len());
        assert!(out == data, "append at {at}");
    }
}

/// Concurrent probes of one directory each use a file of their own: none
/// removes or reuses another's.
#[test]
fn test_concurrent_probes_of_one_directory() {
    let t = TempDir::new("probes");
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let dir = t.path();
            scope.spawn(move || {
                for _ in 0..8 {
                    store_io::probe(dir).unwrap();
                }
            });
        }
    });
}

/// A directory's replace takes the real lock on the real file system: held
/// by another handle (another process would hold it the same way), the
/// replace fails `Locked` and leaves the object as it was.
#[cfg(feature = "engine")]
#[test]
fn test_a_directory_replace_takes_the_lock_on_the_real_file_system() {
    use store_io_platform::{FileMode, FileName, Platform};
    let t = TempDir::new("dirlock");
    let (opts, _) = options_for(t.path());
    let d = Directory::open_with(t.path(), dir_opts(&opts).with_create(true)).unwrap();
    d.replace("m", b"old").unwrap();
    let p = store_io::NativePlatform::new();
    let dir = p.open_dir(t.path(), false).unwrap();
    let lock_file = p
        .open_file(
            &dir,
            &FileName::new(".sio-lock").unwrap(),
            FileMode::ReadWrite,
        )
        .unwrap();
    let held = p.lock_exclusive(&lock_file).unwrap();
    let r = d.replace("m", b"new");
    assert!(matches!(r, Err(Error::Locked)), "{r:?}");
    assert_eq!(d.read("m").unwrap(), b"old");
    drop(held);
    d.replace("m", b"new").unwrap();
    assert_eq!(d.read("m").unwrap(), b"new");
}

/// A directory's largest object is set through the facade's handle too
/// (independent review F-5): its default, and a smaller limit refusing a
/// larger replace and leaving the object as it was.
#[test]
fn test_a_directory_s_largest_object_is_set_through_the_facade() {
    let t = TempDir::new("dirmax");
    let (opts, _) = options_for(t.path());
    assert_eq!(DirectoryOptions::DEFAULT_MAX_OBJECT, 16 << 20);
    let dopts = dir_opts(&opts).with_create(true).with_max_object(4096);
    let d = Directory::open_with(t.path(), dopts).unwrap();
    assert_eq!(d.max_object(), 4096);
    d.replace("m", &[1u8; 4096]).unwrap();
    let r = d.replace("m", &[2u8; 4097]);
    assert!(
        matches!(
            r,
            Err(Error::NotWritten {
                cause: store_io_core::error::NotWrittenCause::TooLarge,
                ..
            })
        ),
        "{r:?}"
    );
    assert_eq!(d.read("m").unwrap(), vec![1u8; 4096]);
}

/// A directory batch and the read cache on the real file system (R5.10):
/// every file replaced, reads after a replace, batch and remove never the
/// old bytes, a budget of one, and a duplicate refused before any write.
#[test]
fn test_a_directory_batch_and_cached_reads_on_the_real_file_system() {
    let t = TempDir::new("dirbatch");
    let (opts, _) = options_for(t.path());
    let dopts = dir_opts(&opts).with_create(true).with_open_budget(1);
    let d = Directory::open_with(t.path(), dopts).unwrap();
    d.replace("a", b"old a").unwrap();
    assert_eq!(d.read("a").unwrap(), b"old a");
    let big = vec![7u8; (1 << 20) + 3];
    d.replace_batch(&[("a", b"new a"), ("b", &big), ("c", b"")])
        .unwrap();
    assert_eq!(d.read("a").unwrap(), b"new a");
    assert_eq!(d.read("b").unwrap(), big);
    assert_eq!(d.read("c").unwrap(), b"");
    // Read again across names with one handle kept, then changed.
    assert_eq!(d.read("a").unwrap(), b"new a");
    d.replace("a", b"third").unwrap();
    assert_eq!(d.read("a").unwrap(), b"third");
    d.remove("b").unwrap();
    assert!(matches!(d.read("b"), Err(Error::NotFound { .. })));
    let e = d.replace_batch(&[("x", b"1"), ("x", b"2")]).unwrap_err();
    assert!(
        matches!(
            e.error,
            Error::NotWritten {
                cause: store_io_core::error::NotWrittenCause::InvalidOptions,
                ..
            }
        ),
        "{e}"
    );
    assert!(matches!(d.read("x"), Err(Error::NotFound { .. })));
    // A handle of another reopen: the file changed under it is seen after
    // `forget`.
    let other = Directory::open_with(t.path(), dir_opts(&opts)).unwrap();
    other.replace("c", b"from another handle").unwrap();
    d.forget("c");
    assert_eq!(d.read("c").unwrap(), b"from another handle");
    for leftover in ["a.sio-tmp", "b.sio-tmp", "c.sio-tmp"] {
        assert!(!t.path().join(leftover).exists(), "{leftover}");
    }
}

/// A large cached read racing another thread's change of its name
/// (R5.10, row 43): the read returns one file whole (the old bytes, or
/// the new when the replace landed first, or `NotFound` when the remove
/// did), never a mix of two files and never another error; the next read
/// sees the change.
fn cached_read_racing(tag: &str, remove: bool) {
    let t = TempDir::new(tag);
    let (opts, _) = options_for(t.path());
    let d = std::sync::Arc::new(
        Directory::open_with(t.path(), dir_opts(&opts).with_create(true)).unwrap(),
    );
    // Known on ReFS and exFAT, dev/TODO.md: `Io` where the file is gone.
    let gone =
        |e: &Error| !test_fs().is_empty() && matches!(e, Error::Io { raw, .. } if raw.code == 2);
    let len = 12 << 20;
    for round in 0..8u8 {
        let (old, new) = (vec![2 * round + 1; len], vec![2 * round + 2; len]);
        d.replace("m", &old).unwrap();
        // Cached: the racing read starts from the cache's handle.
        assert!(d.read("m").unwrap() == old);
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let changer = {
            let (d, start, new) = (d.clone(), start.clone(), new.clone());
            std::thread::spawn(move || {
                start.wait();
                if remove {
                    d.remove("m")
                } else {
                    d.replace("m", &new)
                }
            })
        };
        start.wait();
        let got = d.read("m");
        changer.join().unwrap().unwrap();
        match got {
            Ok(b) => assert!(
                b == old || (!remove && b == new),
                "round {round}: {} bytes of no one file",
                b.len()
            ),
            Err(Error::NotFound { .. }) => assert!(remove, "round {round}"),
            Err(e) if gone(&e) => {}
            Err(e) => panic!("round {round}: {e:?}"),
        }
        match d.read("m") {
            Ok(b) => assert!(!remove && b == new, "round {round}: the old file again"),
            Err(Error::NotFound { .. }) => assert!(remove, "round {round}"),
            Err(e) => panic!("round {round}, the read after: {e:?}"),
        }
    }
}

#[test]
fn test_a_cached_read_racing_a_replace_returns_one_file_whole() {
    if skipped(
        &["refs-2022", "exfat"],
        "no rename over an open file (POSIX semantics)",
    ) {
        return;
    }
    cached_read_racing("dirrace-replace", false);
}

/// The same racing a remove: on Windows the read's open may meet the
/// name delete-pending (the remove's handle not yet closed), which the
/// backend reports as gone, never as a refusal.
#[test]
fn test_a_cached_read_racing_a_remove_returns_the_file_whole_or_not_found() {
    cached_read_racing("dirrace-remove", true);
}

/// Two removes of one name racing, through two handles of one directory (a
/// handle runs its own changes one at a time; a remove takes no lock): the
/// name goes, each remove returns `Ok` or `NotFound`, and neither handle is
/// poisoned, as a refusal there would leave it. On Windows a remove can
/// meet the name delete-pending or its file deleted by the other, both
/// gone; and two whose opens both land before either deletes both succeed.
/// On macOS both can succeed too (seen on CI's APFS, 2026-12-26): its
/// `unlink(2)` does not promise one winner.
#[test]
fn test_two_removes_racing_both_find_the_name_gone() {
    let t = TempDir::new("dirrace-remove2");
    let (opts, _) = options_for(t.path());
    let d = Directory::open_with(t.path(), dir_opts(&opts).with_create(true)).unwrap();
    let e = std::sync::Arc::new(Directory::open_with(t.path(), dir_opts(&opts)).unwrap());
    for round in 0..64u32 {
        d.replace("m", &round.to_le_bytes()).unwrap();
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let other = {
            let (e, start) = (e.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                e.remove("m")
            })
        };
        start.wait();
        let mine = d.remove("m");
        let theirs = other.join().unwrap();
        let removed = [&mine, &theirs].iter().filter(|r| r.is_ok()).count();
        for r in [&mine, &theirs] {
            assert!(
                matches!(r, Ok(_) | Err(Error::NotFound { .. })),
                "round {round}: {r:?}"
            );
        }
        assert!(
            removed == 1 || (cfg!(any(windows, target_os = "macos")) && removed == 2),
            "round {round}: {mine:?} {theirs:?}"
        );
        assert!(matches!(d.read("m"), Err(Error::NotFound { .. })));
        assert!(matches!(e.read("m"), Err(Error::NotFound { .. })));
    }
}

/// A replace and a remove of one name racing, through two handles (a
/// handle runs its own changes one at a time). Linux and macOS: either
/// order, the replace always `Ok` (a rename over a name just removed makes
/// it again). Windows: the replace may meet the name delete-pending and
/// fail `NotWritten(NameBusy)`, changing nothing (the remove won, the name
/// gone); a remove whose file the replace renamed over is `Ok`, the remove
/// first. Either way neither handle is poisoned and no temporary file is
/// left. The remove starts at a point swept across one replace's time, so
/// some rounds land it on the replace's rename (no step probe reaches a
/// native replace); the outcomes checked hold at any timing. The outcomes
/// are counted and printed: busy names (Windows), replaces that went first
/// (the remove then took the new file), and replaces that went after.
#[test]
#[allow(clippy::print_stderr)]
fn test_a_replace_racing_a_remove_ends_in_one_order_or_is_refused() {
    if skipped(
        &["exfat"],
        "what a refusal left is known on NTFS and ReFS only",
    ) {
        return;
    }
    use store_io_core::error::NotWrittenCause;
    let t = TempDir::new("dirrace-replace-remove");
    let (opts, _) = options_for(t.path());
    let d = std::sync::Arc::new(
        Directory::open_with(t.path(), dir_opts(&opts).with_create(true)).unwrap(),
    );
    let e = std::sync::Arc::new(Directory::open_with(t.path(), dir_opts(&opts)).unwrap());
    let old = vec![1u8; 4096];
    let timed = std::time::Instant::now();
    d.replace("m", &old).unwrap();
    let span = timed.elapsed() * 3 / 2;
    let rounds = 256u32;
    let (mut busy, mut first, mut after_remove) = (0u32, 0u32, 0u32);
    for round in 0..rounds {
        let new = round.to_le_bytes().repeat(1024);
        d.replace("m", &old).unwrap();
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let remover = {
            let (e, start) = (e.clone(), start.clone());
            let delay = span * round / rounds;
            std::thread::spawn(move || {
                start.wait();
                let at = std::time::Instant::now();
                while at.elapsed() < delay {
                    std::hint::spin_loop();
                }
                e.remove("m")
            })
        };
        start.wait();
        let replaced = d.replace("m", &new);
        let removed = remover.join().unwrap();
        // A scanner may have the file open without sharing deletes.
        let held = |r: &Result<DirectoryReceipt, Error>| {
            let busy = NotWrittenCause::NameBusy;
            cfg!(windows) && matches!(r, Err(Error::NotWritten { cause, .. }) if *cause == busy)
        };
        assert!(
            matches!(removed, Ok(_) | Err(Error::NotFound { .. })) || held(&removed),
            "round {round}: the remove {removed:?}"
        );
        let after = d.read("m");
        match (&replaced, &after) {
            (Ok(_), Ok(b)) if *b == new => after_remove += 1,
            // Neither took effect: the old file.
            (Err(_), Ok(b)) if held(&replaced) && held(&removed) && *b == old => busy += 1,
            (Ok(_), Err(Error::NotFound { .. })) => first += 1,
            (Ok(_), _) => panic!("round {round}: after a replace, {after:?}"),
            (Err(Error::NotWritten { cause, .. }), _)
                if cfg!(windows)
                    && (*cause == NotWrittenCause::NameBusy
                    // A rename over a name being deleted is denied there like
                    // any other.
                    || *cause == NotWrittenCause::AccessDenied && test_fs() == "refs-2022") =>
            {
                assert!(
                    matches!(after, Err(Error::NotFound { .. })),
                    "round {round}: after a busy name, {after:?}"
                );
                busy += 1;
            }
            (Err(other), _) => panic!("round {round}: the replace {other:?}"),
        }
        let left: Vec<_> = std::fs::read_dir(t.path())
            .unwrap()
            .map(|f| f.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|f| f.contains(".sio") && f != ".sio-lock")
            .collect();
        assert!(left.is_empty(), "round {round}: {left:?}");
    }
    eprintln!(
        "replace racing a remove, {rounds} rounds: {busy} busy names, {first} replaces first, {after_remove} after the remove"
    );
    // Neither handle poisoned.
    d.replace("m", b"d").unwrap();
    e.replace("m", b"e").unwrap();
    e.remove("m").unwrap();
}

/// What a power cut between NTFS's two steps of a rename leaves, laid out by
/// hand: a file only under its other name is read under its own, and an
/// open gives it that name; one beside its file is not it, and stays until
/// the next change of the name.
#[cfg(windows)]
#[test]
fn test_a_replace_cut_between_its_steps_is_finished() {
    let t = TempDir::new("dirsteps");
    let (opts, _) = options_for(t.path());
    let open = || Directory::open_with(t.path(), dir_opts(&opts).with_create(true)).unwrap();
    drop(open());
    let put = |n: &str, b: &[u8]| std::fs::write(t.path().join(n), b).unwrap();
    let there = |n: &str| t.path().join(n).exists();
    put("a.sio42z5", b"new a");
    put("b", b"old b");
    put("b.sio6fqa", b"new b");
    // Listed first, and last; and files of somebody's own, or half written.
    put("0.sioer", b"no name of ours");
    put("c.sioer", b"no name of ours");
    put("a.new42z5", b"theirs");
    put("c.newr62j", b"theirs");
    put("f.sio-tmp", b"half");
    let d = open();
    assert_eq!(d.read("a").unwrap(), b"new a");
    assert_eq!(d.read("b").unwrap(), b"old b");
    assert!(there("a") && !there("a.sio42z5") && there("b.sio6fqa"));
    assert!(there("0.sioer") && there("c.sioer"));
    assert!(!there("c") && !there("f"), "a file made out of another's");
    d.remove("a").unwrap();
    assert!(!there("a") && !there("a.sio42z5"));
    assert!(matches!(d.read("a"), Err(Error::NotFound { .. })));
    d.replace("b", b"newer b").unwrap();
    assert_eq!(d.read("b").unwrap(), b"newer b");
    assert!(!there("b.sio6fqa"));
    assert_eq!(d.read("a.new42z5").unwrap(), b"theirs");
    d.replace("a.new42z5", b"changed").unwrap();
    d.remove("a.new42z5").unwrap();
    assert!(!there("a.new42z5") && there("c.newr62j"));
}

/// What a cut replace left, held by another program or read-only: a replace
/// and a remove say which, name that file, change nothing, and work once it
/// is let go.
#[cfg(windows)]
#[test]
fn test_a_leftover_that_cannot_be_finished_is_named() {
    use std::os::windows::fs::OpenOptionsExt;
    use store_io_core::error::NotWrittenCause::{AccessDenied, NameBusy};
    let t = TempDir::new("dirleft");
    let (opts, _) = options_for(t.path());
    let d = Directory::open_with(t.path(), dir_opts(&opts).with_create(true)).unwrap();
    d.replace("a", b"old").unwrap();
    let left = t.path().join("a.sio42z5");
    std::fs::write(&left, b"new").unwrap();
    let told = |want| {
        for r in [d.replace("a", b"newer"), d.remove("a")] {
            let Err(Error::NotWritten { cause, ctx, .. }) = r else {
                panic!("{r:?}")
            };
            assert_eq!((cause, ctx.file()), (want, Some("a.sio42z5")));
        }
        assert_eq!(d.read("a").unwrap(), b"old");
    };
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&left)
        .unwrap();
    told(NameBusy);
    drop(holder);
    let read_only = |on: bool| {
        let mut p = std::fs::metadata(&left).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        p.set_readonly(on);
        std::fs::set_permissions(&left, p).unwrap();
    };
    read_only(true);
    told(AccessDenied);
    read_only(false);
    d.replace("a", b"newer").unwrap();
    assert_eq!(d.read("a").unwrap(), b"newer");
    assert!(!left.exists());
}

/// Names differ in case only by what a caller types: every spelling that
/// Windows takes for the file finds what a cut replace left of it, and a
/// remove by another spelling leaves nothing that comes back.
#[cfg(windows)]
#[test]
fn test_a_cut_replace_is_found_by_every_spelling_of_the_name() {
    let t = TempDir::new("dirstepscase");
    let (opts, _) = options_for(t.path());
    let open = || Directory::open_with(t.path(), dir_opts(&opts).with_create(true)).unwrap();
    drop(open());
    for (made, asked, other) in [
        ("CURRENT", "current", "CURRENT.sio9pvx"),
        ("Äx", "äx", "Äx.sio9194"),
        ("дом", "ДОМ", "дом.sioanmm"),
    ] {
        let d = open();
        d.replace(made, b"old").unwrap();
        let left = t.path().join(other);
        std::fs::write(&left, b"new").unwrap();
        // Beside the file it is not it, and goes with it.
        assert_eq!(d.read(asked).unwrap(), b"old");
        d.remove(asked).unwrap();
        assert!(!left.exists(), "{made}: the leftover stays");
        assert!(matches!(open().read(made), Err(Error::NotFound { .. })));
        // Alone it is the file.
        std::fs::write(&left, b"new").unwrap();
        for n in [made, asked] {
            assert_eq!(d.read(n).unwrap(), b"new", "{made} as {n}");
        }
        d.remove(asked).unwrap();
        assert!(!left.exists());
        assert!(matches!(open().read(made), Err(Error::NotFound { .. })));
    }
}

/// Several handles that find one leftover at once, each finishing it: every
/// one reads the file, whole, under its name, whoever renames it and when.
#[cfg(windows)]
#[test]
fn test_a_cut_replace_finished_by_several_at_once_is_always_there() {
    let t = TempDir::new("dirstepsrace");
    let (opts, _) = options_for(t.path());
    let open = || Directory::open_with(t.path(), dir_opts(&opts).with_create(true)).unwrap();
    drop(open());
    let (file, left) = (t.path().join("a"), t.path().join("a.sio42z5"));
    for round in 0..100u32 {
        let _none = std::fs::remove_file(&file);
        std::fs::write(&left, round.to_le_bytes()).unwrap();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    start.wait();
                    let read = open().read("a");
                    assert!(
                        matches!(&read, Ok(b) if *b == round.to_le_bytes()),
                        "round {round}: {read:?}"
                    );
                });
            }
        });
        assert!(file.exists() && !left.exists(), "round {round}");
    }
}

/// A swap cut short there: no store, the mark beside its place. Told by an
/// open and a create, finished by the swap.
#[test]
fn test_a_swap_cut_between_its_steps_is_told_and_finished() {
    if skipped(
        &["refs-2022", "exfat"],
        "no swap: no rename over an open file (POSIX semantics)",
    ) {
        return;
    }
    use store_io_core::error::NotWrittenCause::SwapUnfinished;
    let t = TempDir::new("swapsteps");
    let (opts, _) = options_for(t.path());
    let (old, copy) = (t.path().join("old"), t.path().join("copy"));
    drop(Store::create(&old, opts.clone()).unwrap());
    let o = store_io::CopyOptions::default().with_store(opts.clone());
    store_io::copy_store(&old, &copy, o).unwrap();
    std::fs::copy(copy.join("store.sio.source"), old.join(store_io::SWAPPING)).unwrap();
    // Beside a store the mark means nothing.
    drop(Store::open_readonly_with(&old, opts.clone()).unwrap());
    std::fs::remove_file(old.join("store.sio")).unwrap();
    let told = |r: Result<Store, Error>| matches!(r, Err(Error::NotWritten { cause, .. }) if cause == SwapUnfinished);
    assert!(told(Store::open_with(&old, opts.clone())));
    assert!(told(Store::open_readonly_with(&old, opts.clone())));
    assert!(told(Store::create(&old, opts.clone())));
    assert!(!old.join("store.sio").exists());
    let r = store_io::swap_into(&copy, &old, store_io::SwapOptions::default()).unwrap();
    assert!(r.resumed);
    drop(Store::open_with(&old, opts).unwrap());
    // The mark goes where a platform makes it.
    assert_eq!(old.join(store_io::SWAPPING).exists(), !cfg!(windows));
}

/// A file another program has open without sharing deletes (a backup or a
/// scanner): a replace, a batch and a remove are refused, changing nothing,
/// and the handle works on, once it is closed too.
#[cfg(windows)]
#[test]
fn test_a_file_held_without_delete_sharing_is_busy_not_unknown() {
    use std::os::windows::fs::OpenOptionsExt;
    use store_io_core::error::NotWrittenCause::{AccessDenied, NameBusy};
    if skipped(
        &["exfat"],
        "what a refusal left is known on NTFS and ReFS only",
    ) {
        return;
    }
    // ReFS of Server 2022 denies a rename over an open file, whoever has it.
    let why = [NameBusy, AccessDenied][usize::from(test_fs() == "refs-2022")];
    let t = TempDir::new("dirheld");
    let (opts, _) = options_for(t.path());
    let d = Directory::open_with(t.path(), dir_opts(&opts).with_create(true)).unwrap();
    d.replace("m", b"old").unwrap();
    // FILE_SHARE_READ, then with FILE_SHARE_WRITE.
    for share in [1, 3] {
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(share)
            .open(t.path().join("m"))
            .unwrap();
        for (r, why) in [(d.replace("m", b"new"), why), (d.remove("m"), NameBusy)] {
            assert!(
                matches!(&r, Err(Error::NotWritten { cause, .. }) if *cause == why),
                "{r:?}"
            );
        }
        let e = d
            .replace_batch(&[("a", b"1"), ("m", b"2"), ("z", b"3")])
            .unwrap_err();
        assert_eq!(e.error, Error::partly_applied(1, why));
        assert_eq!(std::fs::read(t.path().join("m")).unwrap(), b"old");
        assert!(!t.path().join("m.sio-tmp").exists() && !t.path().join("z").exists());
        drop(holder);
    }
    d.replace("m", b"new").unwrap();
    assert_eq!(d.read("m").unwrap(), b"new");
    d.remove("m").unwrap();
}

/// A read-only file, which Windows refuses to rename over and to delete:
/// refused with nothing changed, the handle usable once it is allowed.
#[cfg(windows)]
#[test]
fn test_a_read_only_file_is_access_denied_not_unknown() {
    if skipped(
        &["exfat"],
        "what a refusal left is known on NTFS and ReFS only",
    ) {
        return;
    }
    use store_io_core::error::NotWrittenCause::AccessDenied;
    let t = TempDir::new("dirdenied");
    let (opts, _) = options_for(t.path());
    let d = Directory::open_with(t.path(), dir_opts(&opts).with_create(true)).unwrap();
    d.replace("m", b"old").unwrap();
    let at = t.path().join("m");
    let set = |on| {
        let mut p = std::fs::metadata(&at).unwrap().permissions();
        p.set_readonly(on);
        std::fs::set_permissions(&at, p).unwrap();
    };
    set(true);
    let got = [d.remove("m"), d.replace("m", b"new")];
    let batch = d.replace_batch(&[("a", b"1"), ("m", b"2")]).unwrap_err();
    let (bytes, temp) = (std::fs::read(&at), t.path().join("m.sio-tmp").exists());
    set(false);
    for r in got {
        assert!(
            matches!(
                r,
                Err(Error::NotWritten {
                    cause: AccessDenied,
                    ..
                })
            ),
            "{r:?}"
        );
    }
    assert_eq!(batch.error, Error::partly_applied(1, AccessDenied));
    assert_eq!(bytes.unwrap(), b"old");
    assert!(!temp);
    d.replace("m", b"new").unwrap();
    d.remove("m").unwrap();
}

include!("include/volume.rs");

// Two stores compared through the public reads (`same_contents`).
include!("include/same_contents.rs");

/// This comparison is written with the public reads alone, apart from
/// `verify_copy`, so each is a check of the other; the engine's tests of
/// damaged sources have the same one. (A packaged crate has neither file.)
#[test]
fn test_both_comparisons_are_one() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    if !root.join("crates").exists() {
        return;
    }
    let text = |p: &str| {
        std::fs::read_to_string(root.join(p))
            .unwrap()
            .replace('\r', "")
    };
    let code = text("tests/include/same_contents.rs");
    assert!(text("crates/store-io-engine/tests/include/same_contents.rs") == code);
}

/// Commits page 63 of a shadow region, all `byte`, with a root and a log
/// position.
fn commit_page(tree: &ShadowRegion, byte: u8, root: &[u8], log: u64) {
    let mut t = tree.begin().unwrap();
    t.write(63, &vec![byte; tree.page_size()]).unwrap();
    t.commit_at(root, log).unwrap();
}

/// A store in `dir` with a region of each kind.
fn every_kind(dir: &Path, opts: &StoreOptions) -> Store {
    let s = Store::create(dir, opts.clone()).unwrap();
    let log = s.provision_append_region("log", 3 << 19).unwrap();
    log.append_durable(&vec![7; log.block_size() as usize])
        .unwrap();
    let pages = s.provision_page_region("pages", 256 << 10).unwrap();
    let block = vec![9; pages.block_size() as usize];
    pages
        .write_durable(pages.pos(64 << 10).unwrap(), &block)
        .unwrap();
    s.provision_slot("manifest").unwrap().commit(b"v1").unwrap();
    let tree = s.provision_shadow_region("tree", 64).unwrap();
    commit_page(&tree, 3, b"root", 5);
    s
}

/// The comparison through the public reads: a copy that differs in one slot, one page (the
/// region's last), a shadow region's page, root or log position, or by a
/// region more is told.
#[test]
fn test_a_copy_is_compared_with_its_source_before_the_source_goes() {
    let t = TempDir::new("copy-check");
    let (from, to) = (t.path().join("from"), t.path().join("to"));
    std::fs::create_dir(&from).unwrap();
    let (opts, _) = options_for(&from);
    drop(every_kind(&from, &opts));
    let copy_opts = CopyOptions::default().with_store(opts.clone());
    store_io::copy_store(&from, &to, copy_opts).unwrap();
    let source = Store::open_readonly(&from).unwrap();
    let copy = Store::open_with(&to, opts).unwrap();
    assert!(same_contents(&source, &copy).unwrap());
    let slot = copy.slot("manifest").unwrap();
    slot.commit(b"v2").unwrap();
    assert!(!same_contents(&source, &copy).unwrap(), "a slot");
    slot.commit(b"v1").unwrap();
    assert!(same_contents(&source, &copy).unwrap());
    let pages = copy.page_region("pages").unwrap();
    let mut kept = vec![0; pages.block_size() as usize];
    let last = pages.pos(pages.size() - kept.len() as u64).unwrap();
    pages.read(last, &mut kept).unwrap();
    pages.write_durable(last, &vec![1; kept.len()]).unwrap();
    assert!(!same_contents(&source, &copy).unwrap(), "a page");
    pages.write_durable(last, &kept).unwrap();
    assert!(same_contents(&source, &copy).unwrap());
    let tree = copy.shadow_region("tree").unwrap();
    for (byte, root, log, what) in [
        (4, &b"root"[..], 5, "a shadow page"),
        (3, b"toor", 5, "a shadow root"),
        (3, b"root", 6, "a shadow log position"),
    ] {
        commit_page(&tree, byte, root, log);
        assert!(!same_contents(&source, &copy).unwrap(), "{what}");
        commit_page(&tree, 3, b"root", 5);
        assert!(same_contents(&source, &copy).unwrap(), "{what} put back");
    }
    copy.provision_page_region("more", 64 << 10).unwrap();
    assert!(!same_contents(&source, &copy).unwrap(), "a region");
}

/// A target holding a file of another's named `store.sio`, on Windows one
/// still being deleted too, never makes a copy look finished: the copy is
/// refused, the file as it was, what the target then opens as is no copy of
/// the source, and the source is whole. Once the name is free a copy runs.
#[test]
fn test_a_foreign_container_never_looks_like_a_finished_copy() {
    let t = TempDir::new("copy-foreign");
    let (from, to) = (t.path().join("from"), t.path().join("to"));
    std::fs::create_dir(&from).unwrap();
    std::fs::create_dir(&to).unwrap();
    let (opts, _) = options_for(&from);
    drop(every_kind(&from, &opts));
    let run = || store_io::copy_store(&from, &to, CopyOptions::default().with_store(opts.clone()));
    let target = to.join(store_io::CONTAINER);
    let source_whole = || {
        let s = Store::open_readonly(&from).unwrap();
        assert!(same_contents(&s, &s).unwrap());
        assert_eq!(s.regions().len(), 4);
    };
    for bytes in [Vec::new(), vec![0u8; 1 << 16], b"not a store".repeat(9000)] {
        std::fs::write(&target, &bytes).unwrap();
        let e = run().unwrap_err();
        assert!(matches!(e, Error::AlreadyExists { .. }), "{e:?}");
        assert!(std::fs::read(&target).unwrap() == bytes, "the file kept");
        assert!(Store::open_with(&to, opts.clone()).is_err(), "no store");
        std::fs::remove_file(&target).unwrap();
        source_whole();
    }
    // Another store: it opens, and the comparison tells it apart.
    drop(Store::create(&to, opts.clone()).unwrap());
    let e = run().unwrap_err();
    assert!(matches!(e, Error::AlreadyExists { .. }), "{e:?}");
    let other = Store::open_with(&to, opts.clone()).unwrap();
    assert!(!same_contents(&Store::open_readonly(&from).unwrap(), &other).unwrap());
    drop(other);
    #[cfg(windows)]
    {
        // Marked for deletion the legacy way: the name stays, refused to
        // every open, until the handle closes.
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_DISPOSITION_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            FileDispositionInfo, SetFileInformationByHandle,
        };
        let held = std::fs::OpenOptions::new()
            .access_mode(DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&target)
            .unwrap();
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: the handle is open for the call, and `info` is the record
        // of the class passed, with its size.
        let marked = unsafe {
            SetFileInformationByHandle(
                held.as_raw_handle(),
                FileDispositionInfo,
                (&raw const info).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        assert_ne!(marked, 0, "{}", std::io::Error::last_os_error());
        let e = run().unwrap_err();
        assert!(matches!(e, Error::AlreadyExists { .. }), "{e:?}");
        let e = Store::open_with(&to, opts.clone()).unwrap_err();
        assert!(matches!(e, Error::NotFound { .. }), "{e:?}");
        source_whole();
        drop(held);
        // Gone with its last handle, which may be a virus scanner's.
        let since = std::time::Instant::now();
        while std::fs::symlink_metadata(&target).is_ok() || std::fs::write(&target, b"").is_err() {
            assert!(since.elapsed().as_secs() < 30, "still being deleted");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::fs::remove_file(&target).unwrap();
    }
    #[cfg(not(windows))]
    std::fs::remove_file(&target).unwrap();
    assert!(!to.join("store.sio.source").exists(), "no stamp left");
    run().unwrap();
    let check = || {
        let o = store_io::VerifyOptions::default().with_store(opts.clone());
        store_io::verify_copy(&from, &to, o).unwrap()
    };
    let c = check();
    assert!(c.is_complete(), "{:?}", c.problems);
    assert_eq!(c.regions, 4);
    let copy = Store::open_with(&to, opts.clone()).unwrap();
    assert!(same_contents(&Store::open_readonly(&from).unwrap(), &copy).unwrap());
    // One page of the copy changed: told, with the byte, and the check says
    // that somebody used the copy.
    let pages = copy.page_region("pages").unwrap();
    let block = vec![1; pages.block_size() as usize];
    pages
        .write_durable(pages.pos(128 << 10).unwrap(), &block)
        .unwrap();
    drop((pages, copy));
    let c = check();
    assert_eq!(
        c.problems
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        [format!("pages: differs from byte {}", 128 << 10)]
    );
    assert!(c.limits.contains(&store_io::CheckLimit::OpenedSince));
}
