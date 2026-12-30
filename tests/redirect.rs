//! The path of an open `Directory`, or of an export's folder, pointed
//! elsewhere (a junction): what is done next stays in the folder opened,
//! which is the one flushed and the one whose device was checked. The same
//! for each call of the backend, with `subst` drives and a second volume:
//! `crates/store-io-win/tests/redirect.rs`.

#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use store_io::{
    CopyOptions, Directory, DirectoryOptions, Error, FileSinkOptions, Store, StoreOptions,
    SwapOptions, Trust, copy_store, file_sink, swap_into,
};

include!("include/volume.rs");

struct Folders(PathBuf);

impl Folders {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            ".store-io-redirect-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        for d in ["one", "two"] {
            std::fs::create_dir_all(base.join(d).join("d")).unwrap();
        }
        let f = Self(base);
        f.point("one");
        f
    }

    fn point(&self, at: &str) {
        let out = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([self.0.join("link"), self.0.join(at)])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    fn turn(&self) {
        // The junction itself, not what it points at.
        std::fs::remove_dir(self.0.join("link")).unwrap();
        self.point("two");
    }

    /// Runs `call` and turns the path the moment `mark` is there: whether
    /// that was done before the call returned (after `mark` was made, at a
    /// step of the call that differs from run to run), and what it gave.
    fn turned_at<R>(&self, mark: &Path, call: impl FnOnce() -> R) -> (bool, R) {
        // By two renames, for a call lasts milliseconds and `mklink` longer.
        let (link, spare) = (self.0.join("link"), self.0.join("spare"));
        let out = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([&spare, &self.0.join("two")])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let (ready, turned, over) = (
            AtomicBool::new(false),
            AtomicBool::new(false),
            AtomicBool::new(false),
        );
        /// Tells the other thread that the call is over, a panic included.
        struct Over<'a>(&'a AtomicBool);
        impl Drop for Over<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        // A scanner may hold a new junction for a moment.
        let rename = |from: &Path, to: &Path| {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while let Err(e) = std::fs::rename(from, to) {
                assert!(std::time::Instant::now() < until, "{e}");
                std::thread::yield_now();
            }
        };
        let r = std::thread::scope(|s| {
            let _over = Over(&over);
            s.spawn(|| {
                ready.store(true, Ordering::SeqCst);
                while !mark.exists() && !over.load(Ordering::SeqCst) {}
                rename(&link, &self.0.join("gone"));
                rename(&spare, &link);
                turned.store(true, Ordering::SeqCst);
            });
            while !ready.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let r = call();
            (turned.load(Ordering::SeqCst), r)
        });
        std::fs::remove_dir(self.0.join("gone")).unwrap();
        r
    }

    fn path(&self) -> PathBuf {
        self.0.join("link").join("d")
    }

    fn names(&self, which: &str) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.0.join(which).join("d"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| !n.starts_with('.'))
            .collect();
        v.sort();
        v
    }

    /// Whether nothing at all is there, a lock file included.
    fn untouched(&self, which: &str) -> bool {
        std::fs::read_dir(self.0.join(which).join("d"))
            .unwrap()
            .next()
            .is_none()
    }
}

impl Drop for Folders {
    fn drop(&mut self) {
        for l in ["link", "spare", "gone"] {
            let _gone = std::fs::remove_dir(self.0.join(l));
        }
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

fn trust(dir: &Path) -> Trust {
    let probe = store_io::probe(dir).unwrap();
    Trust::default().with_override_refusal(!probe.decision.durable_open.proceeds())
}

#[test]
fn test_a_directory_goes_on_where_it_was_opened() {
    if skipped(&["exfat"], "no junctions") {
        return;
    }
    // Turned after a first change (its lock file open by then) and before
    // any.
    for first in [true, false] {
        let f = Folders::new();
        let opts = DirectoryOptions::default().with_trust(trust(&f.path()));
        let dir = Directory::open_with(f.path(), opts).unwrap();
        if first {
            dir.replace("before", b"1").unwrap();
        }
        f.turn();
        dir.replace("after", b"2").unwrap();
        dir.replace_batch(&[("a", &b"3"[..]), ("b", &b"4"[..])])
            .unwrap();
        dir.forget("after");
        assert_eq!(dir.read("after").unwrap(), b"2");
        dir.remove("a").unwrap();
        if first {
            dir.forget("before");
            assert_eq!(dir.read("before").unwrap(), b"1");
            assert_eq!(f.names("one"), ["after", "b", "before"]);
        } else {
            assert_eq!(f.names("one"), ["after", "b"]);
        }
        assert!(f.untouched("two"));
        // Opened again, the path is the other folder.
        let again = Directory::open_with(f.path(), DirectoryOptions::default()).unwrap();
        assert!(matches!(again.read("after"), Err(Error::NotFound { .. })));
    }
}

#[test]
fn test_an_export_ends_in_the_folder_it_was_begun_in() {
    if skipped(&["exfat"], "no junctions") {
        return;
    }
    let f = Folders::new();
    let from = f.0.join("store");
    let opts = StoreOptions::default().with_trust(trust(&f.0));
    let store = Store::create(&from, opts.clone()).unwrap();
    store.provision_page_region("pages", 1 << 16).unwrap();
    store.provision_page_region("more", 1 << 16).unwrap();
    let mut sink = file_sink(f.path(), FileSinkOptions::default().with_store(opts)).unwrap();
    f.turn();
    assert!(store.export(&mut sink).unwrap().complete);
    assert!(f.names("one").contains(&"regions.info".to_owned()));
    assert!(f.untouched("two"));
}

/// A store copied into a folder whose path is turned while the copy runs:
/// the copy ends in the folder it was begun in, or is refused with no store
/// made.
#[test]
fn test_a_copy_ends_in_the_folder_it_was_begun_in() {
    if skipped(&["exfat"], "no junctions") {
        return;
    }
    // Once the copy's lock is there the path may be looked up once more, for
    // the new store; once that store's file is there, never.
    for (mark, must) in [("store.sio.copying", true), ("store.sio.copy-lock", false)] {
        let mut during = 0;
        for round in 0..64 {
            if round >= 8 && during > 0 {
                break;
            }
            let f = Folders::new();
            let from = f.0.join("store");
            let opts = StoreOptions::default().with_trust(trust(&f.0));
            let store = Store::create(&from, opts.clone()).unwrap();
            store.provision_page_region("pages", 1 << 22).unwrap();
            drop(store);
            let at = f.0.join("one").join("d").join(mark);
            let how = CopyOptions::default().with_store(opts);
            let (turned, r) = f.turned_at(&at, || copy_store(&from, f.path(), how));
            during += u32::from(turned);
            let there = f.names("two");
            assert!(!there.contains(&"store.sio".to_owned()), "{there:?}");
            let made = f.names("one").contains(&"store.sio".to_owned());
            assert_eq!(r.is_ok(), made, "{r:?}");
            if must {
                assert!(made && there.is_empty(), "{r:?} {there:?}");
            }
        }
        assert!(during > 0, "never turned while a copy ran ({mark})");
    }
}

/// A swap whose two folders' path is turned while it runs, to a folder where
/// another such pair waits: the pair it was begun with is swapped, the
/// other left as it was.
#[test]
fn test_a_swap_ends_in_the_folders_it_was_begun_in() {
    if skipped(
        &["refs-2022", "exfat"],
        "no swap: no rename over an open file (POSIX semantics)",
    ) {
        return;
    }
    let has = |dir: &Path, region: &str| {
        let store = Store::open_readonly(dir).unwrap();
        store.page_region(region).is_ok()
    };
    let mut during = 0;
    for round in 0..64 {
        if round >= 8 && during > 0 {
            break;
        }
        let f = Folders::new();
        let opts = StoreOptions::default().with_trust(trust(&f.0));
        for which in ["one", "two"] {
            let (store, copy) = (f.0.join(which).join("d"), f.0.join(which).join("copy"));
            let made = Store::create(&store, opts.clone()).unwrap();
            made.provision_page_region(which, 1 << 16).unwrap();
            drop(made);
            let how = CopyOptions::default().with_store(opts.clone());
            copy_store(&store, &copy, how).unwrap();
        }
        let mark = f.0.join("one").join("d").join("store.sio.swap-lock");
        let copy = f.0.join("link").join("copy");
        let (turned, r) = f.turned_at(&mark, || swap_into(&copy, f.path(), SwapOptions::default()));
        during += u32::from(turned);
        r.unwrap();
        let (one, two) = (f.0.join("one"), f.0.join("two"));
        assert!(has(&one.join("d"), "one") && has(&two.join("d"), "two"));
        assert!(!one.join("copy").join("store.sio").exists(), "swapped");
        assert!(has(&two.join("copy"), "two"), "left as it was");
        assert!(!two.join("d").join("store.sio.swap-lock").exists());
    }
    assert!(during > 0, "never turned while a swap ran");
}
