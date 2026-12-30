//! `swap_into` (copy-and-swap, R5.7) on the real file system under
//! `$STORE_IO_TEST_DIR` (else as tests/native.rs): the copy renamed over
//! its source while a reader holds the source open (the reader keeps its
//! bytes; on Windows this is the POSIX-semantics rename by handle), a
//! writer of the source locking it out, and a source written since the
//! copy refused.

#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use store_io::{
    CopyOptions, Error, NotWrittenCause, Store, StoreOptions, SwapOptions, Trust, swap_into,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::var_os("STORE_IO_TEST_DIR")
            .or_else(|| std::env::var_os("HOME").filter(|_| cfg!(target_os = "linux")))
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let d = base.join(format!(
            ".store-io-swap-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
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

/// Default trust where the device is accepted, the labelled override where
/// it is refused.
fn options_for(dir: &Path) -> StoreOptions {
    let probe = store_io::probe(dir).unwrap();
    let refused = !matches!(probe.decision.durable_open, store_io::DurableOpen::Allowed);
    StoreOptions::default().with_trust(Trust::default().with_override_refusal(refused))
}

/// A closed store in `dir` whose page and object are `tag`.
fn store(dir: &Path, opts: &StoreOptions, tag: u8) {
    let s = Store::create(dir, opts.clone()).unwrap();
    let pages = s.provision_page_region("pages", 1 << 16).unwrap();
    let _receipt = pages
        .write_durable(
            pages.pos(0).unwrap(),
            &vec![tag; pages.block_size() as usize],
        )
        .unwrap();
    let _receipt = s
        .provision_slot("manifest")
        .unwrap()
        .commit(&[tag])
        .unwrap();
    drop((pages, s));
}

fn page(s: &Store) -> u8 {
    let pages = s.page_region("pages").unwrap();
    let mut b = vec![0u8; 4096];
    pages.read(pages.pos(0).unwrap(), &mut b).unwrap();
    assert!(b.iter().all(|&x| x == b[0]));
    b[0]
}

fn copy(from: &Path, to: &Path, opts: &StoreOptions) -> store_io::CopyReport {
    store_io::copy_store(from, to, CopyOptions::default().with_store(opts.clone())).unwrap()
}

/// The copy in the source's place, with a reader of the source open
/// throughout: the reader keeps the old store's bytes, the source's path
/// opens the copy (its own volume, the source's data, writable), and the
/// copy's directory holds no store.
#[test]
fn test_the_native_backend_swaps_a_copy_under_a_reader() {
    let t = TempDir::new("reader");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    std::fs::create_dir_all(&src).unwrap();
    let opts = options_for(&src);
    store(&src, &opts, 0x11);
    let report = copy(&src, &dst, &opts);
    let reader = Store::open_readonly_with(&src, opts.clone()).unwrap();
    // Checked first: a yes that leaves the copy one the swap takes.
    let c = store_io::verify_copy(
        &src,
        &dst,
        store_io::VerifyOptions::default().with_store(opts.clone()),
    )
    .unwrap();
    assert!(c.is_complete(), "{:?}", c.problems);
    assert_eq!((c.regions, c.more_problems), (2, 0));
    assert!(!c.limits.contains(&store_io::CheckLimit::NoStamp));
    assert!(!c.limits.contains(&store_io::CheckLimit::OpenedSince));
    let r = swap_into(
        &dst,
        &src,
        SwapOptions::default().with_expect(report.clone()),
    )
    .unwrap();
    assert!(r.losses.is_empty());
    assert!(!r.resumed);
    assert_eq!(page(&reader), 0x11, "the reader's old store");
    let s = Store::open_with(&src, opts.clone()).unwrap();
    assert_eq!(page(&s), 0x11);
    assert_eq!(s.slot("manifest").unwrap().read().unwrap().unwrap(), [0x11]);
    let pages = s.page_region("pages").unwrap();
    let _receipt = pages
        .write_durable(
            pages.pos(0).unwrap(),
            &vec![0x22; pages.block_size() as usize],
        )
        .unwrap();
    drop(pages);
    assert_eq!(page(&reader), 0x11, "the reader's store is not the new one");
    drop((s, reader));
    assert!(!dst.join(store_io::CONTAINER).exists());
    assert!(!dst.join("store.sio.source").exists());
    assert!(!dst.join(store_io::COPY_UNPROVED).exists());
    let s = Store::open_readonly_with(&src, opts).unwrap();
    assert_eq!(page(&s), 0x22);
}

/// A writer of the source locks a swap out; a source written since the
/// copy is refused `SourceChanged`; the copy's directory given as both,
/// under two spellings, is refused; none moves anything.
#[test]
fn test_the_native_backend_refuses_a_held_or_changed_source() {
    let t = TempDir::new("refused");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    std::fs::create_dir_all(&src).unwrap();
    let opts = options_for(&src);
    store(&src, &opts, 0x33);
    copy(&src, &dst, &opts);
    let w = Store::open_with(&src, opts.clone()).unwrap();
    let e = swap_into(&dst, &src, SwapOptions::default()).unwrap_err();
    assert!(matches!(e, Error::Locked), "{e:?}");
    drop(w);
    let e = swap_into(&dst, &src, SwapOptions::default()).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::SourceChanged,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(dst.join(store_io::CONTAINER).exists());
    assert!(dst.join("store.sio.source").exists());
    // The copy's directory under two spellings: refused, the copy kept.
    let other_spelling = dst.join("..").join("dst");
    let e = swap_into(&dst, &other_spelling, SwapOptions::default()).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::InvalidOptions,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(dst.join(store_io::CONTAINER).exists());
    assert!(dst.join("store.sio.source").exists());
}

/// The old store or its copy open in a program that does not share deletes
/// (a backup or a scanner): the swap is refused with nothing moved, and works once it is
/// closed.
#[cfg(windows)]
#[test]
fn test_a_file_held_without_delete_sharing_stops_a_swap_unmoved() {
    use std::os::windows::fs::OpenOptionsExt;
    let t = TempDir::new("held");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    std::fs::create_dir_all(&src).unwrap();
    let opts = options_for(&src);
    store(&src, &opts, 0x44);
    copy(&src, &dst, &opts);
    // The old store with FILE_SHARE_READ | FILE_SHARE_WRITE and with no
    // sharing at all, then the copy.
    for (dir, share) in [(&src, 3), (&src, 0), (&dst, 3), (&dst, 0)] {
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(share)
            .open(dir.join(store_io::CONTAINER))
            .unwrap();
        let e = swap_into(&dst, &src, SwapOptions::default()).unwrap_err();
        assert!(
            matches!(
                e,
                Error::NotWritten {
                    cause: NotWrittenCause::NameBusy,
                    ..
                }
            ),
            "{dir:?} {share}: {e:?}"
        );
        assert!(dst.join(store_io::CONTAINER).exists());
        assert!(dst.join("store.sio.source").exists());
        drop(holder);
    }
    let r = swap_into(&dst, &src, SwapOptions::default()).unwrap();
    assert!(!r.resumed);
    assert_eq!(page(&Store::open_with(&src, opts).unwrap()), 0x44);
}

/// A read-only old store, which Windows refuses to rename over: nothing
/// moved, and the swap works once it is allowed.
#[cfg(windows)]
#[test]
fn test_a_read_only_source_stops_a_swap_unmoved() {
    let t = TempDir::new("readonly");
    let (src, dst) = (t.0.join("src"), t.0.join("dst"));
    std::fs::create_dir_all(&src).unwrap();
    let opts = options_for(&src);
    store(&src, &opts, 0x55);
    copy(&src, &dst, &opts);
    let at = src.join(store_io::CONTAINER);
    let set = |on| {
        let mut p = std::fs::metadata(&at).unwrap().permissions();
        p.set_readonly(on);
        std::fs::set_permissions(&at, p).unwrap();
    };
    set(true);
    let r = swap_into(&dst, &src, SwapOptions::default());
    set(false);
    assert!(
        matches!(
            r,
            Err(Error::NotWritten {
                cause: NotWrittenCause::AccessDenied,
                ..
            })
        ),
        "{r:?}"
    );
    assert!(dst.join(store_io::CONTAINER).exists() && dst.join("store.sio.source").exists());
    assert!(
        !swap_into(&dst, &src, SwapOptions::default())
            .unwrap()
            .resumed
    );
    assert_eq!(page(&Store::open_with(&src, opts).unwrap()), 0x55);
}
