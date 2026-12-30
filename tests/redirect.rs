//! The path of an open `Directory`, or of an export's folder, pointed
//! elsewhere (a junction): what is done next stays in the folder opened,
//! which is the one flushed and the one whose device was checked. The same
//! for each call of the backend, with `subst` drives and a second volume:
//! `crates/store-io-win/tests/redirect.rs`.

#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use store_io::{
    Directory, DirectoryOptions, Error, FileSinkOptions, Store, StoreOptions, Trust, file_sink,
};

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
        let _gone = std::fs::remove_dir(self.0.join("link"));
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

fn trust(dir: &Path) -> Trust {
    let probe = store_io::probe(dir).unwrap();
    Trust::default().with_override_refusal(!probe.decision.durable_open.proceeds())
}

#[test]
fn test_a_directory_goes_on_where_it_was_opened() {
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
