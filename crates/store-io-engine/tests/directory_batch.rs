//! Directory mode's batches and handle cache on the deterministic
//! simulator (R5.10): `replace_batch` at every crash point, its report,
//! and reads that never serve a file the handle has since replaced or
//! removed.

// Test setup unwraps (a failure is the test failing) and ignores values a
// given test does not inspect.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use store_io_core::error::{Error, NotWrittenCause, Op, OsError, OsErrorSource};
use store_io_engine::{Directory, DirectoryOptions};
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

const DIR: &str = "/conf";

fn open(p: &SimPlatform) -> Directory<SimPlatform> {
    Directory::open(
        p.clone(),
        Path::new(DIR),
        &DirectoryOptions::default().with_create(true),
    )
    .unwrap()
}

fn open_max(p: &SimPlatform, max: u64) -> Directory<SimPlatform> {
    let opts = DirectoryOptions::default()
        .with_create(true)
        .with_max_object(max);
    Directory::open(p.clone(), Path::new(DIR), &opts).unwrap()
}

fn open_budget(p: &SimPlatform, n: usize) -> Directory<SimPlatform> {
    let opts = DirectoryOptions::default()
        .with_create(true)
        .with_open_budget(n);
    Directory::open(p.clone(), Path::new(DIR), &opts).unwrap()
}

fn bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i * 7 + (i >> 8)) as u8))
        .collect()
}

fn not_written(e: &Error) -> Option<NotWrittenCause> {
    match e {
        Error::NotWritten { cause, .. } => Some(*cause),
        _ => None,
    }
}

/// The bytes the world shows for `name` now (before any crash), if it
/// names a file.
fn visible(p: &SimPlatform, name: &str) -> Option<Vec<u8>> {
    p.with_world(|w| {
        let id = w.file_id(&PathBuf::from(DIR), name)?;
        w.visible(id).map(<[u8]>::to_vec)
    })
}

fn batch<'a>(items: &'a [(&'a str, Vec<u8>)]) -> Vec<(&'a str, &'a [u8])> {
    items.iter().map(|(n, b)| (*n, b.as_slice())).collect()
}

#[test]
fn test_a_batch_replaces_every_file() {
    let p = SimPlatform::new(SimConfig::volatile(1101));
    let d = open(&p);
    d.replace("b", b"old b").unwrap();
    let items = [
        ("a", bytes(1, 5000)),
        ("b", bytes(2, 0)),
        ("c", bytes(3, (1 << 20) + 9)),
    ];
    let syncs = p.with_world(|w| w.dir_syncs());
    d.replace_batch(&batch(&items)).unwrap();
    assert_eq!(p.with_world(|w| w.dir_syncs()), syncs + 1, "one flush");
    for (n, b) in &items {
        assert_eq!(&d.read(n).unwrap(), b, "{n}");
    }
    drop(d);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let d = open(&p);
    for (n, b) in &items {
        assert_eq!(&d.read(n).unwrap(), b, "{n} after a crash");
    }
    // An empty batch does nothing.
    let syncs = p.with_world(|w| w.dir_syncs());
    d.replace_batch(&[]).unwrap();
    assert_eq!(p.with_world(|w| w.dir_syncs()), syncs);
}

#[test]
fn test_a_bad_batch_is_refused_before_anything_is_written() {
    let p = SimPlatform::new(SimConfig::volatile(1102));
    let d = open_max(&p, 100);
    d.replace("a", b"keep").unwrap();
    let writes = p.with_world(|w| w.writes());
    let refused = |items: &[(&str, &[u8])]| d.replace_batch(items).unwrap_err();
    let e = refused(&[("a", b"1"), ("b", b"2"), ("a", b"3")]);
    assert_eq!(not_written(&e.error), Some(NotWrittenCause::InvalidOptions));
    assert_eq!(e.renamed, 0);
    // Twice as a case-insensitive file system sees it.
    let e = refused(&[("Manifest", b"1"), ("MANIFEST", b"2")]);
    assert_eq!(not_written(&e.error), Some(NotWrittenCause::InvalidOptions));
    let e = refused(&[("a", b"1"), ("x.sio-tmp", b"2")]);
    assert_eq!(not_written(&e.error), Some(NotWrittenCause::InvalidName));
    let e = refused(&[("a", b"1"), ("big", &[0u8; 101])]);
    assert_eq!(not_written(&e.error), Some(NotWrittenCause::TooLarge));
    assert_eq!(p.with_world(|w| w.writes()), writes, "nothing written");
    assert_eq!(d.read("a").unwrap(), b"keep");
    assert!(matches!(d.read("b"), Err(Error::NotFound { .. })));
    // `?` into the crate's error.
    let as_error = || -> Result<(), Error> {
        d.replace_batch(&[("a", b"1"), ("a", b"2")])?;
        Ok(())
    };
    assert!(as_error().is_err());
}

#[test]
fn test_a_zero_open_budget_is_refused() {
    let p = SimPlatform::new(SimConfig::volatile(1103));
    let opts = DirectoryOptions::default()
        .with_create(true)
        .with_open_budget(0);
    let e = Directory::open(p.clone(), Path::new(DIR), &opts).unwrap_err();
    assert_eq!(not_written(&e), Some(NotWrittenCause::InvalidOptions));
    assert_eq!(DirectoryOptions::default().open_budget, 64);
}

/// The steps a batch takes from a settled directory.
fn steps_of(base: &SimPlatform, items: &[(&str, Vec<u8>)]) -> usize {
    let p = base.fork();
    let d = open(&p);
    let n = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&n);
    p.with_world(|w| {
        w.set_step_probe(Some(Arc::new(move || {
            c.fetch_add(1, Ordering::Relaxed);
            false
        })));
    });
    d.replace_batch(&batch(items)).unwrap();
    p.with_world(|w| w.set_step_probe(None));
    n.load(Ordering::Relaxed)
}

/// A crash at every step of a batch, on `cfg`'s device: each file ends
/// whole, old or new, never a mix, a short file or a temporary file's
/// bytes, and the report matches what the directory named before the
/// crash.
fn every_crash_of_a_batch(cfg: impl Fn() -> SimConfig, by_name: bool) {
    let old: Vec<(&str, Vec<u8>)> = vec![
        ("a", bytes(1, 6000)),
        ("b", bytes(2, 100)),
        ("c", bytes(3, 9000)),
    ];
    let new: Vec<(&str, Vec<u8>)> = vec![
        ("a", bytes(11, 4100)),
        ("b", bytes(12, 70_000)),
        ("c", bytes(13, 1)),
        ("d", bytes(14, 3000)),
    ];
    let base = SimPlatform::new(cfg());
    base.with_world(|w| w.set_renames_by_name(by_name));
    {
        let d = open(&base);
        d.replace_batch(&batch(&old)).unwrap();
    }
    base.with_world(|w| w.crash(&CrashMode::LoseAll));
    let steps = steps_of(&base, &new);
    assert!(steps > 10, "{steps} steps");
    let old_of = |n: &str| old.iter().find(|(o, _)| *o == n).map(|(_, b)| b.clone());
    let mut seen_partial = false;
    for k in 1..=steps {
        for mode in [CrashMode::LoseAll, CrashMode::KeepAll] {
            let p = base.fork();
            let d = open(&p);
            let at = Arc::new(AtomicUsize::new(0));
            let c = Arc::clone(&at);
            p.with_world(|w| {
                w.set_step_probe(Some(Arc::new(move || {
                    c.fetch_add(1, Ordering::Relaxed) + 1 == k
                })));
            });
            let r = d.replace_batch(&batch(&new));
            p.with_world(|w| w.set_step_probe(None));
            let e = r.expect_err("the power was cut");
            // Before the crash: the first `renamed` are new, the rest old
            // (a cut at a rename comes before it changes anything).
            for (i, (n, b)) in new.iter().enumerate() {
                let now = visible(&p, n);
                if i < e.renamed {
                    assert_eq!(now.as_ref(), Some(b), "step {k}: {n} renamed");
                } else {
                    assert_eq!(now, old_of(n), "step {k}: {n} not renamed");
                }
            }
            if e.renamed > 0 && e.renamed < new.len() {
                seen_partial = true;
            }
            if matches!(e.error, Error::DurabilityUnknown { .. }) {
                assert!(matches!(d.replace("a", b"x"), Err(Error::Poisoned { .. })));
            } else {
                assert_eq!(e.renamed, 0, "step {k}: {:?}", e.error);
            }
            drop(d);
            p.with_world(|w| w.crash(&mode));
            let d = open(&p);
            for (n, b) in &new {
                let got = match d.read(n) {
                    Ok(got) => Some(got),
                    Err(Error::NotFound { .. }) => None,
                    Err(e) => panic!("step {k} {mode:?}: {n}: {e:?}"),
                };
                assert!(
                    got.as_ref() == Some(b) || got == old_of(n),
                    "step {k} {mode:?}: {n} holds {:?} bytes",
                    got.map(|g| g.len())
                );
            }
            // A crash never blocks the next change.
            d.replace_batch(&batch(&new)).unwrap();
            for (n, b) in &new {
                assert_eq!(&d.read(n).unwrap(), b);
            }
        }
    }
    assert!(seen_partial, "no cut between two renames");
}

#[test]
fn test_every_crash_of_a_batch_volatile() {
    every_crash_of_a_batch(|| SimConfig::volatile(1104), false);
}

#[test]
fn test_every_crash_of_a_batch_power_safe() {
    every_crash_of_a_batch(|| SimConfig::power_safe(1105), false);
}

#[test]
fn test_every_crash_of_a_batch_on_512_byte_sectors() {
    every_crash_of_a_batch(
        || SimConfig {
            logical_block: 512,
            ..SimConfig::volatile(1106)
        },
        false,
    );
}

/// The same where the platform renames by name (each new file closed once
/// flushed, as on Linux and macOS).
#[test]
fn test_every_crash_of_a_batch_renaming_by_name() {
    every_crash_of_a_batch(|| SimConfig::volatile(1121), true);
    every_crash_of_a_batch(|| SimConfig::power_safe(1122), true);
}

/// Renaming by name, a batch holds at most one new file open at a time;
/// renaming by handle, every one until its rename.
#[test]
fn test_a_batch_renaming_by_name_holds_one_new_file_open() {
    for by_name in [true, false] {
        let p = SimPlatform::new(SimConfig::volatile(1123));
        p.with_world(|w| w.set_renames_by_name(by_name));
        let d = open(&p);
        // The lock file opened, the device probed.
        d.replace("warm", b"w").unwrap();
        let base = p.with_world(|w| w.live_handles());
        let most = Arc::new(AtomicUsize::new(0));
        let (m2, p2) = (Arc::clone(&most), p.clone());
        p.with_world(|w| {
            w.set_step_probe(Some(Arc::new(move || {
                let now = p2.with_world(|w| w.live_handles()) as usize;
                m2.fetch_max(now, Ordering::Relaxed);
                false
            })));
        });
        let items: Vec<(String, Vec<u8>)> =
            (0..8).map(|i| (format!("f{i}"), bytes(i, 5000))).collect();
        let refs: Vec<(&str, &[u8])> = items
            .iter()
            .map(|(n, b)| (n.as_str(), b.as_slice()))
            .collect();
        d.replace_batch(&refs).unwrap();
        p.with_world(|w| w.set_step_probe(None));
        let extra = most.load(Ordering::Relaxed) as u64 - base;
        if by_name {
            // The change lock and the one new file being written.
            assert!(extra <= 2, "{extra} more handles renaming by name");
        } else {
            assert!(extra >= 8, "{extra} more handles renaming by handle");
        }
        for (n, b) in &items {
            assert_eq!(&d.read(n).unwrap(), b);
        }
    }
}

#[test]
fn test_a_failed_final_flush_names_every_rename_and_poisons() {
    let p = SimPlatform::new(SimConfig::volatile(1107));
    let d = open(&p);
    d.replace("a", b"old").unwrap();
    p.with_world(|w| {
        let next = w.dir_syncs() + 1;
        w.faults_mut().fail_dir_sync = Some(next);
    });
    let e = d
        .replace_batch(&[("a", b"new a"), ("b", b"new b")])
        .unwrap_err();
    assert!(
        matches!(
            e.error,
            Error::DurabilityUnknown {
                op: Op::SyncDir,
                ..
            }
        ),
        "{:?}",
        e.error
    );
    assert_eq!(e.renamed, 2);
    assert!(e.to_string().contains("2 renamed"), "{e}");
    assert!(matches!(
        d.replace_batch(&[("a", b"x")]),
        Err(e) if matches!(e.error, Error::Poisoned { .. })
    ));
    // Reads still work and show the renames.
    assert_eq!(d.read("a").unwrap(), b"new a");
    assert_eq!(d.read("b").unwrap(), b"new b");
}

#[test]
fn test_a_failed_new_file_touches_no_target_and_leaves_no_temp() {
    let p = SimPlatform::new(SimConfig::volatile(1108));
    let d = open(&p);
    d.replace("a", b"keep a").unwrap();
    d.replace("b", b"keep b").unwrap();
    // The second new file's flush fails.
    p.with_world(|w| {
        let next = w.flushes() + 2;
        w.faults_mut().fail_flush = Some(next);
    });
    let e = d
        .replace_batch(&[("a", b"new a"), ("b", b"new b")])
        .unwrap_err();
    assert!(
        matches!(
            e.error,
            Error::DurabilityUnknown {
                op: Op::FlushAll,
                ..
            }
        ),
        "{:?}",
        e.error
    );
    assert_eq!(e.renamed, 0);
    assert_eq!(d.read("a").unwrap(), b"keep a");
    assert_eq!(d.read("b").unwrap(), b"keep b");
    for t in ["a.sio-tmp", "b.sio-tmp"] {
        assert!(visible(&p, t).is_none(), "{t} left behind");
    }
}

#[test]
fn test_reads_never_serve_a_replaced_or_removed_file() {
    let p = SimPlatform::new(SimConfig::volatile(1109));
    let d = open(&p);
    d.replace("m", b"one").unwrap();
    assert_eq!(d.read("m").unwrap(), b"one");
    // Cached now: the second read opens nothing.
    let handles = p.with_world(|w| w.live_handles());
    assert_eq!(d.read("m").unwrap(), b"one");
    assert_eq!(p.with_world(|w| w.live_handles()), handles, "cached");
    d.replace("m", b"two").unwrap();
    assert_eq!(d.read("m").unwrap(), b"two");
    d.replace_batch(&[("m", b"three"), ("n", b"n")]).unwrap();
    assert_eq!(d.read("m").unwrap(), b"three");
    d.remove("m").unwrap();
    assert!(matches!(d.read("m"), Err(Error::NotFound { .. })));
    assert_eq!(d.read("n").unwrap(), b"n");
}

#[test]
fn test_a_budget_of_one_keeps_one_handle() {
    let p = SimPlatform::new(SimConfig::volatile(1110));
    let d = open_budget(&p, 1);
    let names = ["a", "b", "c", "d"];
    for n in names {
        d.replace(n, n.as_bytes()).unwrap();
    }
    let base = p.with_world(|w| w.live_handles());
    for _ in 0..3 {
        for n in names {
            assert_eq!(d.read(n).unwrap(), n.as_bytes());
            assert_eq!(p.with_world(|w| w.live_handles()), base + 1, "{n}");
        }
    }
    // The default keeps them all.
    let d = open(&p);
    let base = p.with_world(|w| w.live_handles());
    for n in names {
        d.read(n).unwrap();
    }
    assert_eq!(p.with_world(|w| w.live_handles()), base + 4);
}

#[test]
fn test_forget_sees_a_change_made_through_another_handle() {
    let p = SimPlatform::new(SimConfig::volatile(1111));
    let d = open(&p);
    let other = open(&p);
    d.replace("m", b"one").unwrap();
    assert_eq!(d.read("m").unwrap(), b"one");
    other.replace("m", b"two").unwrap();
    // Outside the cache's model: the handle still reads the file it opened.
    assert_eq!(d.read("m").unwrap(), b"one");
    d.forget("m");
    assert_eq!(d.read("m").unwrap(), b"two");
    // Forgetting a name with nothing kept does nothing.
    d.forget("never");
}

/// A remove landing while a read is in flight: the read returns the file it
/// opened, whole, and its handle is not kept, so the next read sees the
/// remove.
#[test]
fn test_a_remove_during_a_read_keeps_the_read_s_handle_out() {
    let p = SimPlatform::new(SimConfig::volatile(1112));
    let d = Arc::new(open(&p));
    let data = bytes(5, 3 * (1 << 20) + 17);
    d.replace("m", &data).unwrap();
    let weak = Arc::downgrade(&d);
    let fired = Arc::new(AtomicBool::new(false));
    let f2 = Arc::clone(&fired);
    let removed = Arc::new(Mutex::new(None));
    let r2 = Arc::clone(&removed);
    p.with_world(|w| {
        w.set_submit_probe(Some(Arc::new(move || {
            if !f2.swap(true, Ordering::SeqCst) {
                if let Some(d) = weak.upgrade() {
                    *r2.lock().unwrap() = Some(d.remove("m").is_ok());
                }
            }
        })));
    });
    let got = d.read("m");
    p.with_world(|w| w.set_submit_probe(None));
    assert_eq!(*removed.lock().unwrap(), Some(true), "the remove ran");
    assert_eq!(got.unwrap(), data, "the opened file, whole");
    assert!(
        matches!(d.read("m"), Err(Error::NotFound { .. })),
        "the removed file's handle was kept"
    );
}

/// The same with the name's handle already cached: the remove drops it,
/// and the read in flight keeps its own.
#[test]
fn test_a_remove_during_a_cached_read_drops_the_handle() {
    let p = SimPlatform::new(SimConfig::volatile(1113));
    let d = Arc::new(open(&p));
    let data = bytes(6, 2 * (1 << 20) + 5);
    d.replace("m", &data).unwrap();
    assert_eq!(d.read("m").unwrap(), data);
    let weak = Arc::downgrade(&d);
    let fired = Arc::new(AtomicBool::new(false));
    let f2 = Arc::clone(&fired);
    p.with_world(|w| {
        w.set_submit_probe(Some(Arc::new(move || {
            if !f2.swap(true, Ordering::SeqCst) {
                if let Some(d) = weak.upgrade() {
                    d.remove("m").unwrap();
                }
            }
        })));
    });
    let got = d.read("m");
    p.with_world(|w| w.set_submit_probe(None));
    assert!(fired.load(Ordering::SeqCst));
    assert_eq!(got.unwrap(), data);
    assert!(matches!(d.read("m"), Err(Error::NotFound { .. })));
}

const LONG: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a test watches for an event that must not happen.
const BOUND: std::time::Duration = std::time::Duration::from_secs(1);

/// Holds thread "A" at its first I/O submission until the returned sender
/// is sent to (or dropped), reporting through the receiver once it is held.
fn hold_a_at_its_first_write(
    p: &SimPlatform,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (inside, on_inside) = std::sync::mpsc::channel::<()>();
    let (go, wait_go) = std::sync::mpsc::channel::<()>();
    let (inside, wait_go) = (Mutex::new(inside), Mutex::new(wait_go));
    let held = AtomicBool::new(false);
    p.with_world(|w| {
        w.set_submit_probe(Some(Arc::new(move || {
            if std::thread::current().name() == Some("A") && !held.swap(true, Ordering::SeqCst) {
                let _sent = inside.lock().unwrap().send(());
                let _released = wait_go.lock().unwrap().recv_timeout(LONG);
            }
        })));
    });
    (on_inside, go)
}

/// The batch holds the directory's lock throughout: another handle's
/// change meanwhile fails `Locked` and the batch lands whole.
#[test]
fn test_another_handle_cannot_change_the_directory_during_a_batch() {
    let p = SimPlatform::new(SimConfig::volatile(1114));
    let (a, b) = (Arc::new(open(&p)), open(&p));
    let (on_inside, go) = hold_a_at_its_first_write(&p);
    let items = vec![("m", bytes(1, 5000)), ("n", bytes(2, 5000))];
    let ta = {
        let (a, items) = (Arc::clone(&a), items.clone());
        std::thread::Builder::new()
            .name("A".into())
            .spawn(move || a.replace_batch(&batch(&items)).map_err(|e| e.error))
            .unwrap()
    };
    assert_eq!(on_inside.recv_timeout(LONG), Ok(()));
    let rb = b.replace("m", b"from b");
    let rb2 = b.replace_batch(&[("n", b"from b")]).map_err(|e| e.error);
    let _sent = go.send(());
    let ra = ta.join().unwrap();
    p.with_world(|w| w.set_submit_probe(None));
    assert!(matches!(rb, Err(Error::Locked)), "{rb:?}");
    assert!(matches!(rb2, Err(Error::Locked)), "{rb2:?}");
    assert!(ra.is_ok(), "{ra:?}");
    for (n, v) in &items {
        assert_eq!(&a.read(n).unwrap(), v);
    }
}

/// The batch holds this handle's change mutex throughout: a replace
/// through the same handle waits for it, then lands after it.
#[test]
fn test_a_replace_through_the_same_handle_waits_for_a_batch() {
    let p = SimPlatform::new(SimConfig::volatile(1115));
    let a = Arc::new(open(&p));
    let (on_inside, go) = hold_a_at_its_first_write(&p);
    let ta = {
        let a = Arc::clone(&a);
        std::thread::Builder::new()
            .name("A".into())
            .spawn(move || {
                a.replace_batch(&[("m", b"batch m"), ("n", b"batch n")])
                    .map_err(|e| e.error)
            })
            .unwrap()
    };
    assert_eq!(on_inside.recv_timeout(LONG), Ok(()));
    // B reaching the directory's lock while A is held means B is not
    // waiting for A's mutex.
    let (locking, on_locking) = std::sync::mpsc::channel::<()>();
    let locking = Mutex::new(locking);
    p.with_world(|w| {
        w.set_lock_probe(Some(Arc::new(move || {
            if std::thread::current().name() == Some("B") {
                let _sent = locking.lock().unwrap().send(());
            }
        })));
    });
    let tb = {
        let a = Arc::clone(&a);
        std::thread::Builder::new()
            .name("B".into())
            .spawn(move || a.replace("m", b"replace m"))
            .unwrap()
    };
    // A bound on an event that must not come, not a wait for one.
    assert_eq!(
        on_locking.recv_timeout(BOUND),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "B took the directory's lock while A held the handle"
    );
    let _sent = go.send(());
    let ra = ta.join().unwrap();
    assert_eq!(on_locking.recv_timeout(LONG), Ok(()), "B never ran");
    let rb = tb.join().unwrap();
    p.with_world(|w| {
        w.set_submit_probe(None);
        w.set_lock_probe(None);
    });
    assert!(ra.is_ok(), "{ra:?}");
    assert!(rb.is_ok(), "{rb:?}");
    assert_eq!(a.read("m").unwrap(), b"replace m");
    assert_eq!(a.read("n").unwrap(), b"batch n");
}

/// A handle poisoned while a batch writes (a failed `sync` from another
/// caller) never commits it: no file is renamed.
#[test]
fn test_a_batch_never_commits_on_a_handle_poisoned_meanwhile() {
    let p = SimPlatform::new(SimConfig::volatile(1116));
    let d = Arc::new(open(&p));
    d.replace("m", b"v1").unwrap();
    let weak = Arc::downgrade(&d);
    let fired = AtomicBool::new(false);
    let pw = p.clone();
    p.with_world(|w| {
        w.set_submit_probe(Some(Arc::new(move || {
            if !fired.swap(true, Ordering::SeqCst) {
                if let Some(d) = weak.upgrade() {
                    pw.with_world(|w| {
                        let next = w.dir_syncs() + 1;
                        w.faults_mut().fail_dir_sync = Some(next);
                    });
                    assert!(d.sync().is_err());
                }
            }
        })));
    });
    let r = d.replace_batch(&[("m", b"v2"), ("n", b"n")]);
    p.with_world(|w| w.set_submit_probe(None));
    let e = r.unwrap_err();
    assert!(matches!(e.error, Error::Poisoned { .. }), "{:?}", e.error);
    assert_eq!(e.renamed, 0);
    assert_eq!(d.read("m").unwrap(), b"v1");
    assert!(matches!(d.read("n"), Err(Error::NotFound { .. })));
    assert!(visible(&p, "m.sio-tmp").is_none());
    assert!(visible(&p, "n.sio-tmp").is_none());
}

/// Reads `name` through `d` at the step just before the last that
/// `change` takes (its last rename or unlink: the last step is the
/// directory flush), outside the world lock as another thread would between
/// two steps, then returns what a read finds after the change: a reader that
/// opened the old file just before the rename or unlink never leaves it
/// cached. (Only there: a read at an I/O step of the change would wait for
/// the handle's queue the change holds.)
fn read_before_the_last_step(
    seed: u64,
    change: impl Fn(&Directory<SimPlatform>),
) -> Result<Vec<u8>, Error> {
    let name = "m";
    let p = &SimPlatform::new(SimConfig::volatile(seed));
    open(p).replace(name, b"old").unwrap();
    let total = {
        let f = p.fork();
        let fd = open(&f);
        let n = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&n);
        f.with_world(|w| {
            w.set_step_probe(Some(Arc::new(move || {
                c.fetch_add(1, Ordering::Relaxed);
                false
            })));
        });
        change(&fd);
        f.with_world(|w| w.set_step_probe(None));
        n.load(Ordering::Relaxed)
    };
    let d = &Arc::new(open(p));
    let weak = Arc::downgrade(d);
    let step = Arc::new(AtomicUsize::new(0));
    let read = Arc::new(Mutex::new(None));
    let (s2, r2) = (Arc::clone(&step), Arc::clone(&read));
    p.with_world(|w| {
        w.set_step_probe(Some(Arc::new(move || {
            if s2.fetch_add(1, Ordering::SeqCst) + 2 == total {
                if let Some(d) = weak.upgrade() {
                    *r2.lock().unwrap() = Some(d.read(name));
                }
            }
            false
        })));
    });
    change(d);
    p.with_world(|w| w.set_step_probe(None));
    let before = read.lock().unwrap().take();
    assert!(
        matches!(&before, Some(Ok(b)) if b == b"old"),
        "the racing read: {before:?}"
    );
    d.read(name)
}

#[test]
fn test_a_read_racing_a_replace_never_stays_cached() {
    let got = read_before_the_last_step(1117, |d| {
        let _receipt = d.replace("m", b"new").unwrap();
    });
    assert_eq!(got.unwrap(), b"new");
}

#[test]
fn test_a_read_racing_a_batch_never_stays_cached() {
    // `m` renamed last.
    let got = read_before_the_last_step(1118, |d| {
        d.replace_batch(&[("z", &b"z"[..]), ("m", &b"new"[..])])
            .unwrap();
    });
    assert_eq!(got.unwrap(), b"new");
}

#[test]
fn test_a_read_racing_a_remove_never_stays_cached() {
    let got = read_before_the_last_step(1119, |d| {
        let _receipt = d.remove("m").unwrap();
    });
    assert!(matches!(got, Err(Error::NotFound { .. })), "{got:?}");
}

/// A read in flight from the cache's handle while the cache lets the handle
/// go and the file is renamed over by another handle: the read returns the
/// file it opened, whole, never another file's bytes; after `forget`, the
/// next read the new. (An eviction needs another read of this handle,
/// which waits for the handle's one queue; the unit tests drive it.)
#[test]
fn test_a_read_in_flight_survives_the_cache_letting_go() {
    let p = SimPlatform::new(SimConfig::volatile(1120));
    let d = Arc::new(open_budget(&p, 1));
    let other = open(&p);
    let old = bytes(7, 2 * (1 << 20) + 11);
    let new = bytes(9, 2 * (1 << 20) + 11);
    d.replace("m", &old).unwrap();
    // Cached, so the read below starts from the cache's handle.
    assert_eq!(d.read("m").unwrap(), old);
    let weak = Arc::downgrade(&d);
    let fired = Arc::new(AtomicBool::new(false));
    let f2 = Arc::clone(&fired);
    let new2 = new.clone();
    p.with_world(|w| {
        w.set_submit_probe(Some(Arc::new(move || {
            if !f2.swap(true, Ordering::SeqCst) {
                if let Some(d) = weak.upgrade() {
                    d.forget("m");
                    other.replace("m", &new2).unwrap();
                }
            }
        })));
    });
    let got = d.read("m");
    p.with_world(|w| w.set_submit_probe(None));
    assert!(fired.load(Ordering::SeqCst));
    assert_eq!(got.unwrap(), old, "the opened file, whole");
    assert_eq!(d.read("m").unwrap(), new);
}

/// A batch naming one file twice in two non-ASCII cases is refused before
/// anything is written; reserved names spelled with a character a file
/// system takes for ASCII are refused.
#[test]
fn test_non_ascii_duplicates_and_reserved_spellings_are_refused() {
    let p = SimPlatform::new(SimConfig::volatile(1124));
    let d = open(&p);
    let writes = p.with_world(|w| w.writes());
    for pair in [
        ["\u{e4}", "\u{c4}"],
        ["\u{3c3}x", "\u{3a3}x"],
        ["\u{434}", "\u{414}"],
        ["stra\u{df}e", "STRASSE"],
        // Final sigma and sigma, micro sign and mu: one name once each
        // character's uppercase is lowercased.
        ["\u{3c2}x", "\u{3c3}x"],
        ["\u{b5}", "\u{3bc}"],
    ] {
        let e = d
            .replace_batch(&[(pair[0], &b"1"[..]), (pair[1], &b"2"[..])])
            .unwrap_err();
        assert_eq!(
            not_written(&e.error),
            Some(NotWrittenCause::InvalidOptions),
            "{pair:?}"
        );
    }
    for reserved in [
        "x.s\u{131}o-tmp",
        "X.SIO-TMP",
        ".s\u{131}o-lock",
        "\u{17F}.sio-tmp.sio-tmp",
        // Fullwidth forms, the one dot leader, the small full stop and the
        // small hyphen-minus, as ZFS with
        // `normalization=formKC` takes them.
        "x\u{FF0E}sio-tmp",
        ".sio\u{FF0D}lock",
        "x\u{FE52}\u{FF33}IO-TMP",
        "x\u{2024}sio-tmp",
        ".sio\u{FE63}lock",
    ] {
        let r = d.replace(reserved, b"x");
        assert!(
            matches!(
                r,
                Err(Error::NotWritten {
                    cause: NotWrittenCause::InvalidName,
                    ..
                })
            ),
            "{reserved:?}: {r:?}"
        );
    }
    assert_eq!(p.with_world(|w| w.writes()), writes, "nothing written");
}

/// A change of a non-ASCII name drops every cached name (`ä` and `Ä` may
/// be one file, fullwidth `ｐ` and `p` too), and a change of an ASCII name
/// every cached non-ASCII name, leaving other ASCII names cached.
#[test]
fn test_a_non_ascii_change_drops_every_cached_non_ascii_name() {
    let p = SimPlatform::new(SimConfig::volatile(1125));
    let d = open(&p);
    for n in ["\u{e4}", "e\u{301}", "plain"] {
        d.replace(n, n.as_bytes()).unwrap();
    }
    for n in ["\u{e4}", "e\u{301}", "plain"] {
        d.read(n).unwrap();
    }
    let cached = p.with_world(|w| w.live_handles());
    d.replace("\u{c4}", b"upper").unwrap();
    assert_eq!(
        p.with_world(|w| w.live_handles()),
        cached - 3,
        "every handle dropped, the ASCII one too"
    );
    for n in ["\u{e4}", "e\u{301}", "plain"] {
        assert_eq!(d.read(n).unwrap(), n.as_bytes());
    }
    // An ASCII change: the non-ASCII handles go, `plain` stays.
    let cached = p.with_world(|w| w.live_handles());
    d.replace("other", b"o").unwrap();
    assert_eq!(
        p.with_world(|w| w.live_handles()),
        cached - 2,
        "both non-ASCII handles dropped, the ASCII one kept"
    );
}

/// Windows's `ERROR_DELETE_PENDING`: a rename over a name another handle
/// is removing.
const BUSY: OsError = OsError {
    code: 303,
    source: OsErrorSource::Win32,
};

/// A replace whose rename meets a name being removed changed nothing: it
/// is refused (`NotWritten(NameBusy)`), as is one known to be refused access
/// (`AccessDenied`): its temporary file is gone, the old file stays, and the handle is not poisoned. Any other rename failure
/// still poisons it.
#[test]
fn test_a_replace_meeting_a_busy_name_is_refused_and_cleaned_up() {
    let p = SimPlatform::new(SimConfig::volatile(1771));
    let d = open(&p);
    p.with_world(|w| w.set_refusals_known(true));
    d.replace("m", b"old").unwrap();
    let fail_next = |raw| {
        p.with_world(|w| {
            let next = w.replace_renames() + 1;
            w.set_fail_rename(Some((next, raw)));
        });
    };
    // Being removed; open elsewhere without sharing deletes; refused
    // access; then a file system without renames.
    for (code, cause) in [
        (BUSY.code, NotWrittenCause::NameBusy),
        (32, NotWrittenCause::NameBusy),
        (5, NotWrittenCause::AccessDenied),
        // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED.
        (1, NotWrittenCause::NotOffered),
        (50, NotWrittenCause::NotOffered),
    ] {
        fail_next(OsError { code, ..BUSY });
        let e = d.replace("m", b"new").unwrap_err();
        assert_eq!(not_written(&e), Some(cause), "{e:?}");
        assert_eq!(visible(&p, "m").unwrap(), b"old");
        assert_eq!(visible(&p, "m.sio-tmp"), None);
    }
    d.replace("m", b"new").unwrap();
    assert_eq!(d.read("m").unwrap(), b"new");
    // ERROR_IO_DEVICE.
    fail_next(OsError {
        code: 1117,
        source: OsErrorSource::Win32,
    });
    let e = d.replace("m", b"newer").unwrap_err();
    assert!(
        matches!(e, Error::DurabilityUnknown { op: Op::Rename, .. }),
        "{e:?}"
    );
    assert!(matches!(d.remove("m"), Err(Error::Poisoned { .. })));
}

/// A name said to be held on a file system that may change something first
/// (a network one may have removed the target): unknown, the handle
/// poisoned and the new bytes left in the temporary file; the same in a
/// batch.
#[test]
fn test_a_busy_name_not_known_to_come_first_is_unknown_and_keeps_the_new_bytes() {
    for code in [BUSY.code, 32, 50] {
        for batched in [false, true] {
            let p = SimPlatform::new(SimConfig::volatile(1774));
            let d = open(&p);
            d.replace("m", b"old").unwrap();
            p.with_world(|w| {
                let next = w.replace_renames() + 1;
                w.set_fail_rename(Some((next, OsError { code, ..BUSY })));
            });
            let e = if batched {
                d.replace_batch(&[("m", b"new")]).unwrap_err().error
            } else {
                d.replace("m", b"new").unwrap_err()
            };
            assert!(
                matches!(e, Error::DurabilityUnknown { op: Op::Rename, .. }),
                "{e:?}"
            );
            assert_eq!(visible(&p, "m.sio-tmp").unwrap()[..3], *b"new");
            assert!(matches!(d.remove("m"), Err(Error::Poisoned { .. })));
        }
    }
}

/// A remove of a held name: busy, the file kept and the handle usable, only
/// where the refusal is known to come first; elsewhere unknown, the handle
/// poisoned.
#[test]
fn test_a_remove_of_a_held_name_is_busy_only_where_that_is_known() {
    let held = OsError { code: 32, ..BUSY };
    for known in [true, false] {
        let p = SimPlatform::new(SimConfig::volatile(1775));
        let d = open(&p);
        d.replace("m", b"old").unwrap();
        p.with_world(|w| {
            w.set_refusals_known(known);
            w.set_refuse_name(Some(("m", held)));
        });
        let e = d.remove("m").unwrap_err();
        p.with_world(|w| w.set_refuse_name(None));
        assert_eq!(visible(&p, "m").unwrap(), b"old");
        if known {
            assert_eq!(not_written(&e), Some(NotWrittenCause::NameBusy), "{e:?}");
            d.remove("m").unwrap();
        } else {
            assert!(
                matches!(e, Error::DurabilityUnknown { op: Op::Unlink, .. }),
                "{e:?}"
            );
            assert!(matches!(d.remove("m"), Err(Error::Poisoned { .. })));
        }
    }
}

/// An access refused where the platform cannot say that it came first (a
/// network file system may have removed the target already): unknown, the
/// handle poisoned, and the new bytes left in the temporary file. So is
/// `EACCES` whatever the platform says.
#[test]
fn test_a_refusal_not_known_to_come_first_is_unknown_and_keeps_the_new_bytes() {
    let eacces = OsError {
        code: 13,
        source: OsErrorSource::Errno,
    };
    for (known, raw) in [(false, OsError { code: 5, ..BUSY }), (true, eacces)] {
        let p = SimPlatform::new(SimConfig::volatile(1774));
        let d = open(&p);
        d.replace("m", b"old").unwrap();
        p.with_world(|w| {
            w.set_refusals_known(known);
            let next = w.replace_renames() + 1;
            w.set_fail_rename(Some((next, raw)));
        });
        let e = d.replace("m", b"new").unwrap_err();
        assert!(
            matches!(e, Error::DurabilityUnknown { op: Op::Rename, .. }),
            "{e:?}"
        );
        assert_eq!(visible(&p, "m.sio-tmp").unwrap()[..3], *b"new");
        assert!(matches!(d.remove("m"), Err(Error::Poisoned { .. })));
    }
}

/// A batch whose second rename meets a busy name and whose flush of the
/// first rename then fails: `DurabilityUnknown(SyncDir)`, not
/// `PartlyApplied` (the rename made is not known durable), `renamed` 1,
/// and the handle poisoned.
#[test]
fn test_a_failed_flush_after_a_busy_name_is_unknown_and_poisons() {
    let p = SimPlatform::new(SimConfig::volatile(1773));
    p.with_world(|w| w.set_renames_by_name(false));
    p.with_world(|w| w.set_refusals_known(true));
    let d = open(&p);
    d.replace_batch(&[("a", b"old a"), ("b", b"old b")])
        .unwrap();
    p.with_world(|w| {
        let second = w.replace_renames() + 2;
        w.set_fail_rename(Some((second, BUSY)));
        let next = w.dir_syncs() + 1;
        w.faults_mut().fail_dir_sync = Some(next);
    });
    let e = d
        .replace_batch(&[("a", b"new a"), ("b", b"new b")])
        .unwrap_err();
    assert!(
        matches!(
            e.error,
            Error::DurabilityUnknown {
                op: Op::SyncDir,
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(e.renamed, 1, "{e:?}");
    assert!(
        matches!(d.replace("a", b"x"), Err(Error::Poisoned { .. })),
        "poisoned"
    );
    assert_eq!(
        visible(&p, "b.sio-tmp"),
        None,
        "the busy item's temp removed"
    );
}

/// A batch whose second rename meets a busy name: the first item renamed
/// and flushed (durable through a crash), the second and third untouched
/// and their temporary files gone, `renamed` 1, the handle not poisoned,
/// and the error `PartlyApplied { done: 1 }`, never `NotWritten` (a target
/// changed), also through `?` into `Error`. Busy at the first rename:
/// nothing renamed, nothing flushed, `NotWritten(NameBusy)`.
#[test]
fn test_a_batch_meeting_a_busy_name_stops_there_unpoisoned() {
    let p = SimPlatform::new(SimConfig::volatile(1772));
    p.with_world(|w| w.set_renames_by_name(false));
    p.with_world(|w| w.set_refusals_known(true));
    let d = open(&p);
    let old = [
        ("a", bytes(1, 100)),
        ("b", bytes(2, 100)),
        ("c", bytes(3, 100)),
    ];
    d.replace_batch(&batch(&old)).unwrap();
    let new = [
        ("a", bytes(4, 200)),
        ("b", bytes(5, 200)),
        ("c", bytes(6, 200)),
    ];
    let syncs = p.with_world(|w| {
        let second = w.replace_renames() + 2;
        w.set_fail_rename(Some((second, BUSY)));
        w.dir_syncs()
    });
    let e = d.replace_batch(&batch(&new)).unwrap_err();
    assert_eq!(e.renamed, 1, "{e:?}");
    let partly = Error::partly_applied(1, NotWrittenCause::NameBusy);
    assert_eq!(e.error, partly, "{e:?}");
    assert_eq!(Error::from(e), partly);
    // Exactly two renames: the third item was never tried.
    assert_eq!(p.with_world(|w| w.replace_renames()), 3 + 2);
    assert!(
        p.with_world(|w| w.dir_syncs()) > syncs,
        "the first rename flushed"
    );
    assert_eq!(visible(&p, "a").unwrap(), new[0].1);
    for (i, name) in ["b", "c"].into_iter().enumerate() {
        assert_eq!(visible(&p, name).unwrap(), old[i + 1].1, "{name}");
    }
    for temp in ["a.sio-tmp", "b.sio-tmp", "c.sio-tmp"] {
        assert_eq!(visible(&p, temp), None, "{temp}");
    }
    let crashed = SimPlatform::new(SimConfig::volatile(1772));
    let image = p.with_world(|w| w.clone());
    crashed.with_world(|w| {
        *w = image;
        w.crash(&CrashMode::LoseAll);
    });
    assert_eq!(visible(&crashed, "a").unwrap(), new[0].1, "durable");
    // Not poisoned; busy at the first rename, nothing renamed or flushed.
    let syncs = p.with_world(|w| {
        let first = w.replace_renames() + 1;
        w.set_fail_rename(Some((first, BUSY)));
        w.dir_syncs()
    });
    let e = d.replace_batch(&batch(&new)).unwrap_err();
    assert_eq!(e.renamed, 0, "{e:?}");
    assert_eq!(
        not_written(&e.error),
        Some(NotWrittenCause::NameBusy),
        "{e:?}"
    );
    assert_eq!(p.with_world(|w| w.dir_syncs()), syncs);
    // The cause a batch stopped for is the one it reports.
    p.with_world(|w| {
        let third = w.replace_renames() + 3;
        w.set_fail_rename(Some((third, OsError { code: 5, ..BUSY })));
        w.set_refusals_known(true);
    });
    let e = d.replace_batch(&batch(&new)).unwrap_err();
    assert_eq!(
        e.error,
        Error::partly_applied(2, NotWrittenCause::AccessDenied)
    );
    d.replace_batch(&batch(&new)).unwrap();
    for (name, b) in &new {
        assert_eq!(d.read(name).unwrap(), *b, "{name}");
    }
}
