//! A directory whose path is pointed elsewhere while it is open: every call
//! goes on in the directory opened, through its handle. The path is a
//! junction; where `STORE_IO_TEST_SUBST` names a free drive letter, also a
//! `subst` drive, and where `STORE_IO_TEST_DIR2` names a folder on another
//! volume, also redirected there (CI sets both).

#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use store_io_platform::{FileMode, FileName, Platform};
use store_io_win::{WinDir, WinPlatform};

mod volume;
use volume::skipped;

const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_INVALID_NAME: i32 = 123;
const ERROR_ALREADY_EXISTS: i32 = 183;

fn name(s: &str) -> FileName {
    FileName::new(s).unwrap()
}

fn cmd(line: &[&str]) {
    let out = Command::new("cmd").arg("/c").args(line).output().unwrap();
    assert!(out.status.success(), "{line:?}: {out:?}");
}

/// Two directories, and a path to the first that can be pointed at the
/// second.
struct Redirect {
    base: PathBuf,
    other: Option<PathBuf>,
    drive: Option<String>,
    one: PathBuf,
    two: PathBuf,
    /// Tests of one run share the drive letter.
    _letter: Option<MutexGuard<'static, ()>>,
}

impl Redirect {
    fn new(drive: Option<String>, other: Option<PathBuf>) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        static LETTER: Mutex<()> = Mutex::new(());
        let _letter = drive
            .is_some()
            .then(|| LETTER.lock().unwrap_or_else(PoisonError::into_inner));
        let tag = format!(
            "sio-win-redirect-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        );
        let base = std::env::temp_dir().join(&tag);
        let other = other.map(|o| o.join(&tag));
        let one = base.join("one");
        let two = other.as_ref().unwrap_or(&base).join("two");
        for d in [&one, &two] {
            std::fs::create_dir_all(d.join("d")).unwrap();
        }
        let r = Self {
            base,
            other,
            drive,
            one,
            two,
            _letter,
        };
        r.point(&r.one);
        r
    }

    fn link(&self) -> PathBuf {
        self.drive.as_ref().map_or_else(
            || self.base.join("link"),
            |d| PathBuf::from(format!("{d}:\\")),
        )
    }

    fn point(&self, at: &Path) {
        let at = at.to_str().unwrap();
        match &self.drive {
            Some(d) => cmd(&["subst", &format!("{d}:"), at]),
            None => cmd(&["mklink", "/J", self.link().to_str().unwrap(), at]),
        }
    }

    fn unpoint(&self) {
        match &self.drive {
            Some(d) => cmd(&["subst", &format!("{d}:"), "/D"]),
            // The junction itself, not what it points at.
            None => std::fs::remove_dir(self.link()).unwrap(),
        }
    }

    /// The path to open: a directory below the one redirected (a reparse
    /// point itself is refused).
    fn path(&self) -> PathBuf {
        self.link().join("d")
    }

    fn turn(&self) {
        self.unpoint();
        self.point(&self.two);
    }

    fn names(&self, which: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(which.join("d"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }
}

impl Drop for Redirect {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.unpoint();
        } else if let Some(d) = &self.drive {
            let _gone = Command::new("subst")
                .args([&format!("{d}:"), "/D"])
                .status();
        } else {
            let _gone = std::fs::remove_dir(self.link());
        }
        let _cleanup = std::fs::remove_dir_all(&self.base);
        if let Some(o) = &self.other {
            let _cleanup = std::fs::remove_dir_all(o);
        }
    }
}

fn ways() -> Vec<Redirect> {
    let drive = std::env::var("STORE_IO_TEST_SUBST").ok();
    let other = std::env::var_os("STORE_IO_TEST_DIR2").map(PathBuf::from);
    let mut all = vec![Redirect::new(None, None)];
    if other.is_some() {
        all.push(Redirect::new(None, other.clone()));
    }
    if drive.is_some() {
        all.push(Redirect::new(drive, other));
    }
    all
}

/// Every call by name, the path turned before the first: the directory
/// opened has it all, the other nothing.
#[test]
fn test_an_open_directory_stays_where_it_was_opened() {
    if skipped(&["exfat"], "no junctions") {
        return;
    }
    for r in ways() {
        let p = WinPlatform::new();
        std::fs::write(r.two.join("d").join("theirs"), b"2").unwrap();
        let dir = p.open_dir(&r.path(), false).unwrap();
        let made = p.create_file(&dir, &name("before")).unwrap();
        let id = p.file_identity(&made).unwrap();
        drop(made);
        r.turn();

        // Found, by an open and by identity, though not in the other.
        let found = p
            .open_file(&dir, &name("before"), FileMode::ReadWrite)
            .unwrap();
        assert_eq!(p.file_identity(&found).unwrap(), id);
        assert_eq!(p.path_identity(&dir, &name("before")).unwrap(), id);
        assert_eq!(
            p.open_file(&dir, &name("theirs"), FileMode::ReadOnly)
                .unwrap_err()
                .code,
            ERROR_FILE_NOT_FOUND
        );
        assert_eq!(
            p.names_containing(&dir, "e").unwrap(),
            [name("before")],
            "listed"
        );
        assert!(p.names_containing(&dir, "none").unwrap().is_empty());
        assert!(!p.dir_is_empty(&dir).unwrap());

        // Made, renamed over a name, renamed to a free one, removed.
        let legacy = skipped(
            &["refs-2022"],
            "no rename over an open file (POSIX semantics): over a closed one",
        );
        let found = (!legacy).then_some(found);
        let made = p.create_file(&dir, &name("temp")).unwrap();
        assert_eq!(p.file_identity(&made).unwrap().volume, id.volume);
        p.rename_replace(&dir, &name("temp"), &name("before"), &made)
            .unwrap();
        p.rename_noreplace(&dir, &name("before"), &name("after"), &made)
            .unwrap();
        assert_eq!(dir.used_legacy_rename(), legacy);
        let third = p.create_file(&dir, &name("third")).unwrap();
        assert_eq!(
            p.rename_noreplace(&dir, &name("third"), &name("after"), &third)
                .unwrap_err()
                .code,
            ERROR_ALREADY_EXISTS
        );
        assert_eq!(r.names(&r.one), ["after", "third"]);
        p.unlink(&dir, &name("third")).unwrap();
        p.sync_dir(&dir).unwrap();
        p.probe(&dir, &made).unwrap();
        drop((found, made, third));
        assert_eq!(r.names(&r.one), ["after"]);
        p.unlink(&dir, &name("after")).unwrap();
        assert!(p.dir_is_empty(&dir).unwrap());
        assert_eq!(r.names(&r.two), ["theirs"]);
    }
}

/// The path turned between the write of a temporary file and its rename.
#[test]
fn test_a_path_turned_between_write_and_rename_changes_nothing() {
    if skipped(&["exfat"], "no junctions") {
        return;
    }
    for r in ways() {
        let p = WinPlatform::new();
        let dir = p.open_dir(&r.path(), false).unwrap();
        drop(p.create_file(&dir, &name("object")).unwrap());
        // What a rename by path would replace.
        std::fs::write(r.two.join("d").join("object"), b"theirs").unwrap();
        let temp = p.create_file(&dir, &name("object.tmp")).unwrap();
        p.allocate(&temp, 1 << 16).unwrap();
        p.flush_all(&temp).unwrap();
        r.turn();
        p.rename_replace(&dir, &name("object.tmp"), &name("object"), &temp)
            .unwrap();
        p.sync_dir(&dir).unwrap();
        assert_eq!(r.names(&r.one), ["object"]);
        let len = std::fs::metadata(r.one.join("d").join("object")).unwrap();
        assert_eq!(len.len(), 1 << 16);
        assert_eq!(
            std::fs::read(r.two.join("d").join("object")).unwrap(),
            b"theirs"
        );
        // From another directory into this one, as a swap does it.
        if skipped(
            &["refs-2022"],
            "no rename over an open file (POSIX semantics)",
        ) {
            continue;
        }
        let from = r.base.join("from");
        let from = WinPlatform::new().open_dir(&from, true).unwrap();
        let moved = p.create_file(&from, &name("copy")).unwrap();
        p.rename_across(&from, &name("copy"), &dir, &name("object"), &moved)
            .unwrap()
            .unwrap();
        let id = p.file_identity(&moved).unwrap();
        assert_eq!(p.path_identity(&dir, &name("object")).unwrap(), id);
        assert_eq!(
            std::fs::read(r.two.join("d").join("object")).unwrap(),
            b"theirs"
        );
    }
}

/// The free space is the opened directory's volume's.
#[test]
fn test_free_space_is_asked_of_the_directory_opened() {
    if skipped(&["exfat"], "no junctions") {
        return;
    }
    let Some(other) = std::env::var_os("STORE_IO_TEST_DIR2").map(PathBuf::from) else {
        return;
    };
    let r = Redirect::new(None, Some(other));
    let p = WinPlatform::new();
    let direct: WinDir = p.open_dir(&r.one.join("d"), false).unwrap();
    let there: WinDir = p.open_dir(&r.two.join("d"), false).unwrap();
    let dir = p.open_dir(&r.path(), false).unwrap();
    r.turn();
    let (here, own, theirs) = (
        p.free_space(&direct).unwrap(),
        p.free_space(&dir).unwrap(),
        p.free_space(&there).unwrap(),
    );
    // Other programs write meanwhile: nearer to its own by far.
    assert!(
        own.abs_diff(here) < own.abs_diff(theirs),
        "{here} {own} {theirs}"
    );
}

/// A name that Win32 would rewrite is refused, and makes no file: the kernel
/// would take it as it is.
#[test]
fn test_a_name_that_win32_would_rewrite_is_refused() {
    if skipped(&["exfat"], "no junctions") {
        return;
    }
    let r = Redirect::new(None, None);
    let p = WinPlatform::new();
    let dir = p.open_dir(&r.path(), false).unwrap();
    for n in ["dot.", "space ", "dots..."] {
        assert_eq!(
            p.create_file(&dir, &name(n)).unwrap_err().code,
            ERROR_INVALID_NAME,
            "{n:?}"
        );
        // Nor is another file meant by it, or one said to be missing.
        assert_eq!(
            p.open_file(&dir, &name(n), FileMode::ReadOnly)
                .unwrap_err()
                .code,
            ERROR_INVALID_NAME,
            "{n:?}"
        );
    }
    for n in ["a\\b", "a/b", "a:b", "..", ".", "", "a\0b"] {
        assert!(FileName::new(n).is_err(), "{n:?}");
    }
    assert!(p.dir_is_empty(&dir).unwrap());
}
