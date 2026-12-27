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

/// Runs `op` on forks of `base`, the power cut at each of its steps in turn
/// and at last not at all, and for each cut loses it with every number of the
/// unsynced changes of names kept. `check` gets each state before anything
/// opened it, and whether `op` had returned `Ok`.
fn every_cut(
    base: &SimPlatform,
    op: impl Fn(&Directory<SimPlatform>) -> Result<(), Error>,
    mut check: impl FnMut(&SimPlatform, bool, &str),
) {
    let (mut k, mut done) = (1, false);
    while !done {
        let mut kept = 0;
        loop {
            let p = base.fork();
            let d = open(&p);
            let at = Arc::new(AtomicUsize::new(0));
            p.with_world(|w| {
                w.set_step_probe(Some(Arc::new(move || {
                    at.fetch_add(1, Ordering::Relaxed) + 1 == k
                })));
            });
            done = op(&d).is_ok();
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
        .any(|n| there(p, &format!("{n}.sio-new")) || there(p, &format!("{n}.sio-tmp")))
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
        .find(|s| !s.1 && there(&s.0, "x.sio-new"))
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

/// A world cut in a replace of `x`, with `x.sio-new` there: `gap`, and `x`
/// gone; else beside it.
fn cut_replace(seed: u64, gap: bool, old: &[u8], new: &[u8]) -> SimPlatform {
    let base = world(seed, &[("x", old)]);
    let mut found = None;
    every_cut(
        &base,
        |d| d.replace("x", new).map(drop),
        |p, _, _| {
            if there(p, "x.sio-new") && there(p, "x") != gap && found.is_none() {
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
                assert!(!there(p, "x.sio-new"), "{at}");
            },
        );
    }
}

/// Whoever lists the directory finds the file under its name once a
/// `Directory` was opened there.
#[test]
fn test_an_open_finishes_the_rename() {
    let (old, new) = (bytes(1, 6000), bytes(2, 9000));
    for (gap, want) in [(true, &new), (false, &old)] {
        let p = cut_replace(9605, gap, &old, &new);
        let d = open(&p);
        assert!(there(&p, "x") && !there(&p, "x.sio-new"), "gap {gap}");
        assert_eq!(held(&d, "x").as_ref(), Some(want));
    }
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

/// The names are the library's own, as the temporary ones are.
#[test]
fn test_the_name_is_refused_to_a_caller() {
    let p = world(9608, &[]);
    let d = open(&p);
    for n in ["x.sio-new", "x.SIO-NEW"] {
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
}
