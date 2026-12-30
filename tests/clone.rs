//! A copy that shares blocks and `Store::unshare` (D-198) on the real file
//! system under `$STORE_IO_TEST_DIR` (CI: loop-mounted ext4, XFS with
//! reflink and btrfs images): where it shares blocks (XFS, btrfs) the copy
//! shares every region's data, the same store as a written copy, and an
//! overwrite on either side leaves the other's bytes; on XFS each store's
//! next writable open finds the sharing through the extent map, with its
//! byte count, and an unshare ends it for both (a file system that copies
//! on write anyway, btrfs, is not asked). Where no range clone is
//! available (ext4, tmpfs; NTFS and APFS have none in store-io) `Prefer`
//! writes the copy and `Require` is refused. With
//! `STORE_IO_EXPECT_REFLINK=1` (CI's XFS and btrfs jobs) the copy is made
//! with `Require`, so a copy that cannot share fails with its cause.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    unused_results
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use store_io::{
    Capability, CopyOptions, DurabilityClass, Error, Reason, RegionKind, ShareBlocks,
    SharedExtents, Store, StoreOptions, Trust,
};

/// The slot's object (written, never shared).
const OBJECT: &[u8] = b"the manifest";
/// The page region's length.
const PAGES: usize = 1 << 20;
/// The append region's records: 64 of a block each.
const RECORDS: usize = 64;

include!("include/block.rs");

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        // As tests/native.rs: $STORE_IO_TEST_DIR, else $HOME on Linux
        // (/tmp may be tmpfs), else the temporary directory.
        let base = std::env::var_os("STORE_IO_TEST_DIR")
            .or_else(|| std::env::var_os("HOME").filter(|_| cfg!(target_os = "linux")))
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let d = base.join(format!(
            ".store-io-clone-{}-{}-{tag}",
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
/// the labelled override where it is refused.
fn options_for(dir: &Path) -> StoreOptions {
    let probe = store_io::probe(dir).unwrap();
    let refused = !matches!(probe.decision.durable_open, store_io::DurableOpen::Allowed);
    StoreOptions::default().with_trust(Trust::default().with_override_refusal(refused))
}

/// The file system under `dir`, as the evidence names it (`Xfs`, `Btrfs`,
/// `Ext4`, ...), and whether it copies on write anyway (then a writable
/// open is not asked about sharing).
fn fs_of(dir: &Path) -> (String, bool) {
    let ev = store_io::probe(dir).unwrap().evidence;
    (
        format!("{:?}", ev.fs.kind),
        format!("{:?}", ev.fs.cow) == "Yes",
    )
}

/// The page region's bytes: each block its index.
fn pattern() -> Vec<u8> {
    (0..PAGES).map(|i| (i / block_here()) as u8).collect()
}

/// A closed source store in `dir`: a page region of written pages, an
/// append region of records, a slot with an object.
fn source(dir: &Path, opts: &StoreOptions) {
    let s = Store::create(dir, opts.clone()).unwrap();
    let pages = s.provision_page_region("pages", PAGES as u64).unwrap();
    let _receipt = pages
        .write_durable(pages.pos(0).unwrap(), &pattern())
        .unwrap();
    let log = s
        .provision_append_region("log", (RECORDS * block_here()) as u64)
        .unwrap();
    for i in 0..RECORDS {
        let _receipt = log
            .append_durable(&vec![i as u8 + 1; block_here()])
            .unwrap();
    }
    let _receipt = s
        .provision_slot("manifest")
        .unwrap()
        .commit(OBJECT)
        .unwrap();
    drop((pages, log, s));
}

/// A region's whole data in the store at `dir`, opened read-only.
fn data(dir: &Path, opts: &StoreOptions, name: &str, kind: RegionKind) -> Vec<u8> {
    let s = Store::open_readonly_with(dir, opts.clone()).unwrap();
    let mut b;
    match kind {
        RegionKind::Page => {
            let r = s.page_region(name).unwrap();
            b = vec![0u8; r.size() as usize];
            r.read(r.pos(0).unwrap(), &mut b).unwrap();
        }
        _ => {
            let r = s.append_region(name).unwrap();
            b = vec![0u8; r.size() as usize];
            r.read(0, &mut b).unwrap();
        }
    }
    b
}

/// The copy in `to` holds the source's regions and slot object.
fn same(from: &Path, to: &Path, opts: &StoreOptions) {
    for (name, kind) in [("pages", RegionKind::Page), ("log", RegionKind::Append)] {
        assert!(
            data(from, opts, name, kind) == data(to, opts, name, kind),
            "{name}"
        );
    }
    let s = Store::open_readonly_with(to, opts.clone()).unwrap();
    assert_eq!(
        s.slot("manifest").unwrap().read().unwrap().unwrap(),
        OBJECT.to_vec()
    );
}

fn copy(
    from: &Path,
    to: &Path,
    opts: &StoreOptions,
    share: ShareBlocks,
) -> store_io::Result<store_io::CopyReport> {
    let c = CopyOptions::default()
        .with_store(opts.clone())
        .with_share(share);
    store_io::copy_store(from, to, c)
}

fn expect_reflink() -> bool {
    std::env::var("STORE_IO_EXPECT_REFLINK").is_ok_and(|v| v == "1")
}

#[test]
fn test_a_shared_copy_on_this_file_system() {
    let root = TempDir::new("shared");
    let (from, to) = (root.path().join("from"), root.path().join("to"));
    std::fs::create_dir_all(&from).unwrap();
    let opts = options_for(&from);
    let (fs, cow) = fs_of(&from);
    source(&from, &opts);
    // Expected to share: `Require` says why it cannot.
    let share = if expect_reflink() {
        ShareBlocks::Require
    } else {
        ShareBlocks::Prefer
    };
    let r = copy(&from, &to, &opts, share)
        .unwrap_or_else(|e| panic!("{fs}: a copy that must share: {e:?}"));
    let shareable = r.bytes - OBJECT.len() as u64;
    eprintln!("{fs}: {} of {} bytes shared", r.shared_bytes, r.bytes);
    same(&from, &to, &opts);
    if r.shared_bytes == 0 {
        assert!(!expect_reflink(), "{fs}: nothing shared");
        // Not shared here: `Require` is refused (another target directory:
        // `to` holds the written copy).
        let again = root.path().join("again");
        let e = copy(&from, &again, &opts, ShareBlocks::Require).unwrap_err();
        assert!(
            matches!(
                e,
                Error::Unsupported {
                    what: Capability::Clone,
                    ..
                }
            ),
            "{fs}: {e:?}"
        );
        return;
    }
    assert_eq!(r.shared_bytes, shareable, "{fs}");

    // Each side's overwrite leaves the other's bytes.
    let b = block_here();
    let (one, two) = (b..2 * b, 2 * b..3 * b);
    let s = Store::open_with(&to, opts.clone()).unwrap();
    let report = s.report().clone();
    let pages = s.page_region("pages").unwrap();
    let _receipt = pages
        .write_durable(pages.pos(b as u64).unwrap(), &vec![0xEE; b])
        .unwrap();
    drop((pages, s));
    let s = Store::open_with(&from, opts.clone()).unwrap();
    let src_report = s.report().clone();
    let pages = s.page_region("pages").unwrap();
    let _receipt = pages
        .write_durable(pages.pos(2 * b as u64).unwrap(), &vec![0xDD; b])
        .unwrap();
    drop((pages, s));
    let (mine, theirs) = (
        data(&from, &opts, "pages", RegionKind::Page),
        data(&to, &opts, "pages", RegionKind::Page),
    );
    let want = pattern();
    assert!(mine[one.clone()] == want[one.clone()], "{fs}: the source");
    assert!(mine[two.clone()].iter().all(|&x| x == 0xDD), "{fs}");
    assert!(theirs[one.clone()].iter().all(|&x| x == 0xEE), "{fs}");
    assert!(theirs[two.clone()] == want[two.clone()], "{fs}: the copy");

    if cow {
        // A file system that copies on write anyway is not asked.
        assert_eq!(report.shared(), SharedExtents::NotAsked, "{fs}");
        assert_eq!(src_report.shared(), SharedExtents::NotAsked, "{fs}");
        return;
    }
    // XFS: each store's open found the sharing, with its count (every
    // region's data, less the block the copy's overwrite took out before
    // the source's open).
    for (who, rep) in [("copy", &report), ("source", &src_report)] {
        assert_eq!(rep.shared(), SharedExtents::Yes, "{who}: {rep}");
        // Shared blocks are an allocating layer: at most flush-required.
        assert_ne!(
            rep.decision.class,
            DurabilityClass::PowerSafe,
            "{who}: {rep}"
        );
        assert!(
            rep.decision.reasons.contains(Reason::AllocatingLayer),
            "{who}: {rep}"
        );
        let n = rep
            .shared_bytes
            .expect("the extent map counts shared bytes");
        assert!(
            n + b as u64 >= shareable && n <= shareable,
            "{who}: {n} of {shareable}"
        );
    }
    // An unshare of the copy ends the sharing for both.
    let s = Store::open_with(&to, opts.clone()).unwrap();
    let u = s.unshare().unwrap();
    assert_eq!(u.shared_after, SharedExtents::No, "{u:?}");
    assert!(u.unshared_bytes > 0, "{u:?}");
    drop(s);
    for dir in [&to, &from] {
        let s = Store::open_with(dir, opts.clone()).unwrap();
        assert_eq!(s.report().shared(), SharedExtents::No, "{}", dir.display());
        drop(s);
    }
    let theirs = data(&to, &opts, "pages", RegionKind::Page);
    assert!(theirs[one].iter().all(|&x| x == 0xEE));
    assert!(theirs[two.clone()] == want[two]);
}
