//! Names kept as NTFS keeps them (`SimConfig::journaled_names`): every change
//! of a name in one journal, and a rename over a file in two changes, the old
//! name gone and then the file under it. A power cut at every step of a
//! replace, a batch, a remove and what follows them, with every number of the
//! changes kept: a file is its old or its new version, whole, and a file
//! removed stays removed.

#![allow(clippy::unwrap_used, unused_results)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use store_io_core::error::{Error, NotWrittenCause, OsError, OsErrorSource};
use store_io_engine::{Directory, DirectoryOptions};
use store_io_platform::{FileMode, FileName, Platform};
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

const DIR: &str = "/conf";
/// The name a new `x` has before its rename over the old one. On disk after
/// a crash: it must stay what it is.
const READY_X: &str = "x.sio9194";

fn ready(name: &str) -> String {
    let code = match name {
        "x" => "9194",
        "a" => "42z5",
        "b" => "6fqa",
        "c" => "r62j",
        n => panic!("no code known for {n}"),
    };
    format!("{name}.sio{code}")
}

fn open(p: &SimPlatform) -> Directory<SimPlatform> {
    let o = DirectoryOptions::default().with_create(true);
    Directory::open(p.clone(), Path::new(DIR), &o).unwrap()
}

fn bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i * 7 + (i >> 8)) as u8))
        .collect()
}

fn there(p: &SimPlatform, name: &str) -> bool {
    p.with_world(|w| w.file_id(&PathBuf::from(DIR), name).is_some())
}

/// What a file is found as.
type Held = Option<Vec<u8>>;

fn held(d: &Directory<SimPlatform>, name: &str) -> Held {
    match d.read(name) {
        Ok(b) => Some(b),
        Err(Error::NotFound { .. }) => None,
        Err(e) => panic!("{name}: {e:?}"),
    }
}

/// A world where names are journaled, with `files` in the directory, durable.
fn world(seed: u64, files: &[(&str, &[u8])]) -> SimPlatform {
    let p = SimPlatform::new(SimConfig {
        journaled_names: true,
        ..SimConfig::volatile(seed)
    });
    let d = open(&p);
    for (n, b) in files {
        d.replace(n, b).unwrap();
    }
    drop(d);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    p
}

/// A `Directory` opened while another process holds the change lock, so that
/// it finished nothing: what a crash left is there for the next call.
fn open_late(p: &SimPlatform) -> Directory<SimPlatform> {
    let dir = p.open_dir(Path::new(DIR), false).unwrap();
    let name = FileName::new(".sio-lock").unwrap();
    let file = p.open_file(&dir, &name, FileMode::ReadWrite).unwrap();
    let _held = p.lock_exclusive(&file).unwrap();
    open(p)
}

/// Runs `op`, a call of an open `Directory` that finished nothing itself, on
/// forks of `base`, cut as [`every_cut_of`] says.
fn every_cut(
    base: &SimPlatform,
    op: impl Fn(&Directory<SimPlatform>) -> Result<(), Error>,
    check: impl FnMut(&SimPlatform, bool, &str),
) {
    every_cut_of(base, open_late, op, check);
}

/// Runs `op` on forks of `base`, `prepare`d, the power cut at each of its
/// steps in turn and at last not at all, and for each cut loses it with every
/// number of the unsynced changes of names kept. `check` gets each state
/// before anything opened it, and whether `op` had returned `Ok`.
fn every_cut_of<T>(
    base: &SimPlatform,
    prepare: impl Fn(&SimPlatform) -> T,
    op: impl Fn(&T) -> Result<(), Error>,
    mut check: impl FnMut(&SimPlatform, bool, &str),
) {
    let (mut k, mut cut) = (1, true);
    while cut {
        let mut kept = 0;
        loop {
            let p = base.fork();
            let d = prepare(&p);
            let steps = Arc::new(AtomicUsize::new(0));
            let at = steps.clone();
            p.with_world(|w| {
                w.set_step_probe(Some(Arc::new(move || {
                    at.fetch_add(1, Ordering::Relaxed) + 1 == k
                })));
            });
            let done = op(&d).is_ok();
            // Not whether it returned `Ok`: an open passes over a cut.
            cut = steps.load(Ordering::Relaxed) >= k;
            drop(d);
            let all = p.with_world(|w| {
                w.set_step_probe(None);
                let all = w.unsynced_names();
                w.keep_names(kept);
                w.crash(&CrashMode::LoseAll);
                all
            });
            check(&p, done, &format!("cut at step {k}, {kept} of {all} kept"));
            if kept == all {
                break;
            }
            kept += 1;
        }
        k += 1;
        assert!(k < 500, "it never ends");
    }
}

#[test]
fn test_every_cut_of_a_replace_leaves_the_old_or_the_new() {
    let (old, new) = (bytes(1, 6000), bytes(2, 9000));
    let base = world(9601, &[("x", &old)]);
    let mut between = 0;
    every_cut(
        &base,
        |d| d.replace("x", &new).map(drop),
        |p, done, at| {
            between += u32::from(!there(p, "x"));
            let d = open(p);
            let x = held(&d, "x");
            assert!(x.as_ref() == Some(&new) || x.as_ref() == Some(&old), "{at}");
            assert!(!done || x.as_ref() == Some(&new), "{at}: acknowledged");
        },
    );
    assert!(between > 0, "no cut between the two changes of the rename");
}

/// Whether a file of the library's own is left in the directory.
fn leftover(p: &SimPlatform, names: &[&str]) -> bool {
    names
        .iter()
        .any(|n| there(p, &ready(n)) || there(p, &format!("{n}.sio-tmp")))
}

/// The next change after any such crash works, and cut again it leaves the
/// file whole too: what the first cut left is the old version then.
#[test]
fn test_a_replace_after_a_cut_one_cut_again() {
    let (old, mid, new) = (bytes(1, 6000), bytes(2, 9000), bytes(3, 50));
    let base = world(9602, &[("x", &old)]);
    let mut starts = Vec::new();
    every_cut(
        &base,
        |d| d.replace("x", &mid).map(drop),
        |p, _, at| starts.push((p.fork(), !there(p, "x"), at.to_owned())),
    );
    // Each kind of start once: in the gap, and not.
    let gap = starts.iter().find(|s| s.1).unwrap();
    let beside = starts
        .iter()
        .find(|s| !s.1 && there(&s.0, READY_X))
        .unwrap();
    for (start, in_gap, first) in [gap, beside] {
        let was = if *in_gap { &mid } else { &old };
        every_cut(
            start,
            |d| d.replace("x", &new).map(drop),
            |p, done, at| {
                let d = open(p);
                let x = held(&d, "x");
                assert!(
                    x.as_ref() == Some(&new) || x.as_ref() == Some(was),
                    "{first}, then {at}"
                );
                assert!(!done || x.as_ref() == Some(&new), "{first}, then {at}");
                d.replace("x", &new).unwrap();
                assert_eq!(held(&d, "x").as_ref(), Some(&new));
                assert!(!leftover(p, &["x"]), "{first}, then {at}");
            },
        );
    }
}

#[test]
fn test_every_cut_of_a_batch_leaves_each_file_old_or_new() {
    let old = [("a", bytes(1, 5000)), ("b", bytes(2, 10))];
    let new = [
        ("a", bytes(11, 100)),
        ("b", bytes(12, 9000)),
        ("c", bytes(13, 7)),
    ];
    let base = world(9603, &[("a", &old[0].1), ("b", &old[1].1)]);
    let items: Vec<(&str, &[u8])> = new.iter().map(|(n, b)| (*n, b.as_slice())).collect();
    let mut between = 0;
    every_cut(
        &base,
        |d| d.replace_batch(&items).map(drop).map_err(|e| e.error),
        |p, done, at| {
            between += u32::from(!there(p, "a") || !there(p, "b"));
            let d = open(p);
            for (n, b) in &new {
                let x = held(&d, n);
                let was = old.iter().find(|(o, _)| o == n).map(|(_, b)| b.clone());
                assert!(x.as_ref() == Some(b) || (!done && x == was), "{n}: {at}");
            }
            d.replace_batch(&items).unwrap();
            assert!(!leftover(p, &["a", "b", "c"]), "{at}");
        },
    );
    assert!(between > 0, "no cut between the two changes of a rename");
}

/// A world cut in a replace of `x`, with `x.sio9194` there: `gap`, and `x`
/// gone; else beside it.
fn cut_replace(seed: u64, gap: bool, old: &[u8], new: &[u8]) -> SimPlatform {
    let base = world(seed, &[("x", old)]);
    let mut found = None;
    every_cut(
        &base,
        |d| d.replace("x", new).map(drop),
        |p, _, _| {
            if there(p, READY_X) && there(p, "x") != gap && found.is_none() {
                found = Some(p.fork());
            }
        },
    );
    found.unwrap()
}

#[test]
fn test_a_removed_file_does_not_come_back() {
    let (old, new) = (bytes(1, 6000), bytes(2, 9000));
    for gap in [true, false] {
        let base = cut_replace(9604, gap, &old, &new);
        let was = if gap { &new } else { &old };
        // Twice, for the second finds what the first left.
        every_cut(
            &base,
            |d| d.remove("x").map(drop),
            |p, done, at| {
                let d = open(p);
                let x = held(&d, "x");
                assert!(x.is_none() || (!done && x.as_ref() == Some(was)), "{at}");
                if x.is_some() {
                    d.remove("x").unwrap();
                }
                drop(d);
                p.with_world(|w| w.crash(&CrashMode::LoseAll));
                assert_eq!(held(&open(p), "x"), None, "{at}");
                assert!(!there(p, READY_X), "{at}");
            },
        );
    }
}

/// Whoever lists the directory finds the file under its name once a
/// `Directory` was opened there; one beside its file is left alone. The
/// open cut at any step loses nothing either.
#[test]
fn test_an_open_finishes_the_rename() {
    let (old, new) = (bytes(1, 6000), bytes(2, 9000));
    for (gap, want) in [(true, &new), (false, &old)] {
        let base = cut_replace(9605, gap, &old, &new);
        every_cut_of(
            &base,
            SimPlatform::clone,
            |p| Directory::open(p.clone(), Path::new(DIR), &DirectoryOptions::default()).map(drop),
            |p, _, at| {
                let d = open(p);
                assert!(there(p, "x"), "gap {gap}: {at}");
                assert_eq!(there(p, READY_X), !gap, "gap {gap}: {at}");
                assert_eq!(held(&d, "x").as_ref(), Some(want), "gap {gap}: {at}");
            },
        );
    }
}

/// Where a rename over a file is one step, such a name says nothing: the
/// file is somebody's, and no call touches it or takes it for another, nor
/// waits for whoever is changing the directory.
#[test]
fn test_a_file_of_that_name_is_let_alone_where_a_rename_is_one_step() {
    let p = SimPlatform::new(SimConfig::volatile(9609));
    let d = open(&p);
    let dir = p.open_dir(Path::new(DIR), false).unwrap();
    let theirs = FileName::new(READY_X).unwrap();
    drop(p.create_file(&dir, &theirs).unwrap());
    drop(open(&p));
    assert_eq!(held(&d, "x"), None);
    let lock = FileName::new(".sio-lock").unwrap();
    d.replace("y", b"").unwrap();
    let file = p.open_file(&dir, &lock, FileMode::ReadWrite).unwrap();
    let other = p.lock_exclusive(&file).unwrap();
    assert!(matches!(d.remove("x"), Err(Error::NotFound { .. })));
    drop(other);
    d.replace("x", b"1").unwrap();
    d.replace_batch(&[("x", b"2".as_slice())]).unwrap();
    d.remove("x").unwrap();
    assert!(there(&p, READY_X));
}

/// While another process is changing the directory: a read finds the file
/// under the other name, a change of it is `Locked`, and later both work.
#[test]
fn test_a_directory_in_use_is_read_all_the_same() {
    let (old, new) = (bytes(1, 6000), bytes(2, 9000));
    let p = cut_replace(9606, true, &old, &new);
    let dir = p.open_dir(Path::new(DIR), false).unwrap();
    let name = FileName::new(".sio-lock").unwrap();
    let file = p.open_file(&dir, &name, FileMode::ReadWrite).unwrap();
    let other = p.lock_exclusive(&file).unwrap();
    let d = open(&p);
    assert!(!there(&p, "x"), "nothing renamed under another's lock");
    assert_eq!(held(&d, "x").as_ref(), Some(&new));
    assert!(matches!(d.replace("x", b"y"), Err(Error::Locked)));
    assert!(matches!(d.remove("x"), Err(Error::Locked)));
    assert_eq!(held(&d, "x").as_ref(), Some(&new));
    drop(other);
    d.remove("x").unwrap();
    assert_eq!(held(&d, "x"), None);
}

/// A rename refused because another program holds the name: nothing changed,
/// nothing left, and nothing comes back once the name is gone.
#[test]
fn test_a_refused_rename_leaves_nothing_that_comes_back() {
    let (old, new) = (bytes(1, 6000), bytes(2, 9000));
    let p = world(9607, &[("x", &old)]);
    let busy = OsError {
        code: 303,
        source: OsErrorSource::Win32,
    };
    p.with_world(|w| w.set_refusals_known(true));
    let d = open(&p);
    let refused = |e: &Error| {
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::NameBusy,
                ..
            }
        )
    };
    p.with_world(|w| w.set_fail_rename(Some((w.replace_renames() + 1, busy))));
    assert!(refused(&d.replace("x", &new).unwrap_err()));
    assert!(!leftover(&p, &["x"]));
    p.with_world(|w| w.set_fail_rename(Some((w.replace_renames() + 1, busy))));
    let e = d.replace_batch(&[("x", new.as_slice())]).unwrap_err();
    assert!(refused(&e.error) && e.renamed == 0);
    // Durably: whatever the crash keeps of what came before the answer.
    assert_eq!(p.with_world(|w| w.unsynced_names()), 0);
    d.remove("x").unwrap();
    drop(d);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(held(&open(&p), "x"), None);
}

/// The names are the library's own, as the temporary ones are; a name that
/// only looks like one is anybody's: written, read and listed as any other,
/// and neither renamed nor removed by a change of the name it starts with.
#[test]
fn test_only_the_name_itself_is_taken() {
    let p = world(9608, &[("x", b"old")]);
    let d = open(&p);
    for n in [READY_X, "X.SIO9194", "CURRENT.sio9pvx", "current.sio9pvx"] {
        let e = d.replace(n, b"1").unwrap_err();
        assert!(
            matches!(
                e,
                Error::NotWritten {
                    cause: NotWrittenCause::InvalidName,
                    ..
                }
            ),
            "{n}: {e:?}"
        );
    }
    let theirs = [
        "x.new",
        "x.new9194",
        "x.sio",
        "x.sio9190",
        "y.sio9194",
        "z.sioest",
        "x.sio9194.txt",
    ];
    for n in theirs {
        d.replace(n, n.as_bytes()).unwrap();
    }
    d.replace("x", b"new").unwrap();
    d.remove("x").unwrap();
    drop(d);
    let d = open(&p);
    assert_eq!(held(&d, "x"), None);
    for n in ["y", "z"] {
        assert!(!there(&p, n), "{n} made out of nothing");
    }
    for n in theirs {
        assert_eq!(held(&d, n).as_deref(), Some(n.as_bytes()), "{n}");
        d.replace(n, b"again").unwrap();
        assert_eq!(held(&d, n).as_deref(), Some(&b"again"[..]), "{n}");
        d.remove(n).unwrap();
        assert!(!there(&p, n), "{n} removed");
    }
}

/// The first rename refused: the old file stays, and the new one is not
/// renamed over it in one go, which could lose both.
#[test]
fn test_a_replace_whose_first_rename_is_refused_changes_nothing() {
    let p = world(9609, &[("x", b"old")]);
    let d = open(&p);
    let raw = OsError {
        code: 32,
        source: OsErrorSource::Win32,
    };
    p.with_world(|w| {
        w.set_refusals_known(true);
        w.set_refuse_name(Some((READY_X, raw)));
    });
    let e = d.replace("x", b"new").unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::NameBusy,
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(held(&d, "x").as_deref(), Some(&b"old"[..]));
    assert!(!there(&p, "x.sio-tmp") && !there(&p, READY_X));
    p.with_world(|w| w.set_refuse_name(None));
    d.replace("x", b"new").unwrap();
    assert_eq!(held(&d, "x").as_deref(), Some(&b"new"[..]));
}
