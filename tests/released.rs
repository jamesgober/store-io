//! Files written by released versions, kept as they were written: every
//! later version must open them. `tests/data/released/<version>/` was made
//! by that version's own code (`tests/data/released/README.md`), so unlike
//! `tests/portable.rs`, which holds this version to one container, nothing
//! here can move with a change to the writer.
//!
//! In each version's folder, where that version could write it: `closed` (a
//! store closed cleanly, opened once more and closed again), `cut` (a store
//! whose process ended with it open, filled with the keyed pattern, with a
//! shadow region), `copy` (`copy_store` of `closed`, with its source stamp),
//! `export` (`closed`, exported to files), `damaged` and `older` (page
//! regions whose newest header was damaged: `settled` accepted as it was,
//! `doubt` not; `older` is the copy).

#![cfg(any(windows, target_os = "linux", target_os = "macos"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    unused_results,
    unused_must_use
)]

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use store_io::{
    CONTAINER, Capability, CopyOptions, Error, FileSourceOptions, ImportOptions, NotWrittenCause,
    ScanItem, Store, StoreOptions, SwapOptions, Trust,
};

const B: usize = 4096;

include!("include/block.rs");

/// The versions kept, with what each could write. Named one by one, so that
/// a folder that goes missing is a failure and not a test less.
struct Release {
    version: &'static str,
    format: u16,
    /// A shadow region in `cut`, and `copy`.
    shadow: bool,
    /// `export`.
    export: bool,
    /// `damaged` and `older`.
    older: bool,
}

const RELEASES: [Release; 5] = [
    // The last that wrote container format 1.
    Release {
        version: "0.4.1",
        format: 1,
        shadow: false,
        export: false,
        older: false,
    },
    // The first that wrote container format 2.
    Release {
        version: "0.5.0",
        format: 2,
        shadow: false,
        export: false,
        older: false,
    },
    // Shadow regions and the source stamp.
    Release {
        version: "0.6.8",
        format: 2,
        shadow: true,
        export: false,
        older: false,
    },
    // The export record.
    Release {
        version: "0.7.1",
        format: 2,
        shadow: true,
        export: true,
        older: false,
    },
    // The marks of a region that may be older than its last generation.
    Release {
        version: "0.9.1",
        format: 2,
        shadow: true,
        export: true,
        older: true,
    },
];

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::var_os("STORE_IO_TEST_DIR")
            .or_else(|| std::env::var_os("HOME").filter(|_| cfg!(target_os = "linux")))
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let d = base.join(format!(
            ".store-io-released-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _gone = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// A copy of the kept folder `name`: the kept file itself is never
    /// opened.
    fn take(&self, r: &Release, name: &str) -> PathBuf {
        let to = self.at(name);
        std::fs::create_dir_all(&to).unwrap();
        let from = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data/released")
            .join(r.version)
            .join(name);
        let mut files = 0;
        for f in std::fs::read_dir(&from).unwrap_or_else(|e| panic!("{}: {e}", from.display())) {
            let f = f.unwrap();
            std::fs::write(to.join(f.file_name()), std::fs::read(f.path()).unwrap()).unwrap();
            files += 1;
        }
        assert!(files > 0, "{} is empty", from.display());
        to
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

fn options() -> StoreOptions {
    StoreOptions::default().with_trust(Trust::default().with_override_refusal(true))
}

/// Block `i` of the region with number `salt`, as `make.rs` wrote it.
fn block(salt: u8, i: u64) -> Vec<u8> {
    (0..B as u64)
        .map(|j| salt ^ (i.wrapping_mul(31) ^ j.wrapping_mul(7)) as u8)
        .collect()
}

/// Whether this drive needs a block larger than the kept stores have: no
/// store of theirs can be opened on it.
fn larger_block_here() -> bool {
    let larger = block_here() > B;
    if larger {
        eprintln!("SKIPPED: a store here has blocks of {}", block_here());
    }
    larger
}

fn page(s: &Store, region: &str, i: u64) -> Vec<u8> {
    let r = s.page_region(region).unwrap();
    let mut b = vec![0; B];
    r.read(r.pos(i * B as u64).unwrap(), &mut b).unwrap();
    b
}

/// What `make.rs` wrote into `closed` and `cut`, `written` blocks of it in
/// the region `pages`.
fn check(s: &Store, r: &Release, what: &str, written: u64) {
    let at = |thing: &str| format!("{} {what}: {thing}", r.version);
    assert!(
        s.unavailable_regions().is_empty(),
        "{}",
        at("a region is unavailable")
    );
    for i in 0..written {
        assert!(
            page(s, "pages", i) == block(1, i),
            "{}",
            at(&format!("page {i}"))
        );
    }
    let mut seen = Vec::new();
    let log = s.append_region("log").unwrap();
    assert_eq!(log.generation().get(), 2, "{}", at("the log's generation"));
    log.scan(0, |item| {
        if let ScanItem::Data { bytes, .. } = item {
            seen.extend_from_slice(bytes);
        }
        ControlFlow::Continue(())
    })
    .unwrap();
    // One record a block: each was made durable by itself.
    for i in 0..10usize {
        let want = format!("log record {i:04}").into_bytes();
        let got = seen.get(i * B..i * B + want.len());
        assert_eq!(got, Some(&want[..]), "{}", at(&format!("record {i}")));
    }
    assert_eq!(
        s.slot("manifest").unwrap().read().unwrap().as_deref(),
        Some(&b"manifest v2"[..]),
        "{}",
        at("the slot")
    );
    assert_eq!(
        s.slot("unused").unwrap().read().unwrap(),
        None,
        "{}",
        at("the unused slot")
    );
    assert!(
        s.page_region("gone").is_err(),
        "{}",
        at("the released region is back")
    );
    if r.format == 2 {
        assert_eq!(s.page_region("capped").unwrap().size(), 6 * B as u64);
        assert!(
            page(s, "capped", 5) == block(3, 5),
            "{}",
            at("the capped region")
        );
        assert_eq!(s.page_region("grown").unwrap().size(), 12 * B as u64);
        assert!(
            page(s, "grown", 11) == block(4, 11),
            "{}",
            at("the grown region")
        );
    }
}

/// The shadow region of `cut`: its fourth version, each page as written.
fn check_tree(s: &Store, r: &Release) {
    let t = s.shadow_region("tree").unwrap();
    assert!(t.rollback().is_none(), "{}: the shadow region", r.version);
    let snap = t.snapshot().unwrap();
    assert_eq!(
        (snap.version(), snap.log_position()),
        (4, Some(102)),
        "{}",
        r.version
    );
    assert_eq!(snap.root(), [b'r', 2], "{}", r.version);
    let mut b = vec![0; B];
    for p in 0..8u32 {
        snap.read(p, &mut b).unwrap();
        let want = match p {
            0..=2 => block(5, u64::from(p)),
            7 => block(6, 2),
            _ => vec![0; B],
        };
        assert!(b == want, "{}: shadow page {p}", r.version);
    }
}

/// How many blocks of `pages` each store holds.
const STORES: [(&str, u64); 2] = [("closed", 7), ("cut", 6)];

/// Read as it lies, without a byte of it changed.
#[test]
fn test_every_release_s_stores_read_whole() {
    if larger_block_here() {
        return;
    }
    for r in &RELEASES {
        let t = TempDir::new();
        for (name, written) in STORES {
            let path = t.take(r, name);
            let before = std::fs::read(path.join(CONTAINER)).unwrap();
            let s = Store::open_readonly(&path).unwrap();
            assert_eq!(s.report().format, r.format, "{}", r.version);
            check(&s, r, name, written);
            if r.shadow && name == "cut" {
                check_tree(&s, r);
            }
            drop(s);
            let after = std::fs::read(path.join(CONTAINER)).unwrap();
            assert!(
                before == after,
                "{} {name}: a read-only open wrote",
                r.version
            );
        }
    }
}

/// Opened for writing, written to, closed, and read again: nothing the
/// release wrote is lost. Format 1 is refused with nothing written.
#[test]
fn test_every_release_s_stores_take_writes() {
    if larger_block_here() {
        return;
    }
    for r in &RELEASES {
        let t = TempDir::new();
        for (name, written) in STORES {
            let path = t.take(r, name);
            let before = std::fs::read(path.join(CONTAINER)).unwrap();
            let opened = Store::open_with(&path, options());
            if r.format == 1 {
                assert!(
                    matches!(
                        opened,
                        Err(Error::Unsupported {
                            what: Capability::FormatVersion,
                            ..
                        })
                    ),
                    "{} {name}",
                    r.version
                );
                let after = std::fs::read(path.join(CONTAINER)).unwrap();
                assert!(
                    before == after,
                    "{} {name}: a refused open wrote",
                    r.version
                );
                continue;
            }
            let s = opened.unwrap();
            check(&s, r, name, written);
            let pages = s.page_region("pages").unwrap();
            pages
                .write_durable(pages.pos(7 * B as u64).unwrap(), &block(1, 7))
                .unwrap();
            let new = s.provision_page_region("new", 2 * B as u64).unwrap();
            new.write_durable(new.pos(0).unwrap(), &block(9, 0))
                .unwrap();
            if r.shadow && name == "cut" {
                let tree = s.shadow_region("tree").unwrap();
                let mut x = tree.begin().unwrap();
                x.write(4, &block(8, 4)).unwrap();
                x.commit(b"next").unwrap();
            }
            drop((pages, new, s));
            let s = Store::open_readonly(&path).unwrap();
            check(&s, r, name, written);
            assert!(page(&s, "pages", 7) == block(1, 7), "{} {name}", r.version);
            assert!(page(&s, "new", 0) == block(9, 0), "{} {name}", r.version);
            if r.shadow && name == "cut" {
                let snap = s.shadow_region("tree").unwrap().snapshot().unwrap();
                assert_eq!((snap.version(), snap.root()), (5, &b"next"[..]));
                let mut b = vec![0; B];
                for (p, want) in [(0, block(5, 0)), (4, block(8, 4)), (7, block(6, 2))] {
                    snap.read(p, &mut b).unwrap();
                    assert!(b == want, "{}: shadow page {p} after a commit", r.version);
                }
            }
        }
    }
}

/// `copy_store` brings each of them into a store of this version.
#[test]
fn test_every_release_s_stores_copy() {
    if larger_block_here() {
        return;
    }
    for r in &RELEASES {
        let t = TempDir::new();
        for (name, written) in STORES {
            let from = t.take(r, name);
            let to = t.at(&format!("{name}-copy"));
            copy(&from, &to, CopyOptions::default());
            let s = Store::open_with(&to, options()).unwrap();
            assert_eq!(s.report().format, 2, "{}", r.version);
            check(&s, r, name, written);
            if r.shadow && name == "cut" {
                check_tree(&s, r);
            }
        }
    }
}

fn copy(from: &Path, to: &Path, opts: CopyOptions) {
    store_io::copy_store(from, to, opts.with_store(options())).unwrap();
}

/// A release's own copy opens, and its stamp is read: a swap sees that the
/// store beside it is not the file the copy was made from. A stamp it could
/// not read would be another error.
#[test]
fn test_a_release_s_copy_and_its_stamp() {
    if larger_block_here() {
        return;
    }
    for r in RELEASES.iter().filter(|r| r.shadow) {
        let t = TempDir::new();
        let (copy, store) = (t.take(r, "copy"), t.take(r, "closed"));
        let s = Store::open_readonly(&copy).unwrap();
        check(&s, r, "copy", 7);
        drop(s);
        let swapped = store_io::swap_into(&copy, &store, SwapOptions::default());
        assert!(
            matches!(
                swapped,
                Err(Error::NotWritten {
                    cause: NotWrittenCause::SourceChanged,
                    ..
                })
            ),
            "{}: {swapped:?}",
            r.version
        );
    }
}

/// An export a release wrote is imported whole.
#[test]
fn test_every_release_s_export_imports() {
    if larger_block_here() {
        return;
    }
    for r in RELEASES.iter().filter(|r| r.export) {
        let t = TempDir::new();
        let from = t.take(r, "export");
        let to = t.at("store");
        let mut source = store_io::file_source(&from, FileSourceOptions::default()).unwrap();
        let report = store_io::import(
            &mut source,
            &to,
            ImportOptions::default().with_store(options()),
        )
        .unwrap();
        assert!(report.complete, "{}", r.version);
        check(&Store::open_readonly(&to).unwrap(), r, "export", 7);
    }
}

/// The marks of a region whose newest header was lost are read as they were
/// meant: what was accepted is no longer in doubt, what was not still is,
/// and the lost generation's number is given to nobody.
#[test]
fn test_a_release_s_marks_of_an_older_region() {
    if larger_block_here() {
        return;
    }
    for r in RELEASES.iter().filter(|r| r.older) {
        for name in ["damaged", "older"] {
            let t = TempDir::new();
            let s = Store::open_with(t.take(r, name), options()).unwrap();
            for (region, doubt) in [("settled", false), ("doubt", true)] {
                let p = s.page_region(region).unwrap();
                assert_eq!(p.may_be_older(), doubt, "{} {name} {region}", r.version);
                assert_eq!(p.generation().get(), 2, "{} {name} {region}", r.version);
                assert!(
                    page(&s, region, 0) == block(7, 0),
                    "{} {name} {region}",
                    r.version
                );
                // Generation 3 was the lost one.
                let p = p.recycle().unwrap();
                assert_eq!(p.generation().get(), 4, "{} {name} {region}", r.version);
                assert!(!p.may_be_older(), "{} {name} {region}", r.version);
            }
        }
    }
}
