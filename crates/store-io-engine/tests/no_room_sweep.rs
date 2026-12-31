//! A device that runs out at any byte of a copy, a swap or a restore:
//! `NoSpace` or done, the source as it was, and the same call works once there is room;
//! and with a power cut right after the refusal too.
#![allow(clippy::unwrap_used, unused_must_use, unused_results)]
use std::path::Path;

use store_io_core::error::{Error, OsError, OsErrorSource};
use store_io_engine::{
    CopyOptions, FileSinkOptions, FileSourceOptions, ImportOptions, Store, StoreOptions,
    StoreSinkOptions, SwapOptions, copy_store, file_sink, file_source, import, store_sink,
    swap_into,
};
use store_io_platform::Platform;
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

const B: u64 = 4096;

fn opts() -> StoreOptions {
    StoreOptions::default()
        .with_queues(1)
        .with_buffers_per_class(8)
        .with_max_io(1 << 17)
}

fn made(p: &SimPlatform, dir: &str, byte: u8) {
    let s = Store::create(p.clone(), Path::new(dir), opts()).unwrap();
    let r = s.provision_page_region("pages", 8 * B).unwrap();
    r.write_durable(r.pos(0).unwrap(), &[byte; B as usize])
        .unwrap();
}

fn holds(p: &SimPlatform, dir: &str, byte: u8) {
    let s = Store::open_readonly(p.clone(), Path::new(dir), opts()).unwrap();
    let r = s.page_region("pages").unwrap();
    let mut buf = [0; B as usize];
    r.read(r.pos(0).unwrap(), &mut buf).unwrap();
    assert_eq!(buf, [byte; B as usize]);
}

fn copy(p: &SimPlatform) -> Result<(), Error> {
    let o = CopyOptions::default().with_store(opts());
    copy_store(p.clone(), Path::new("/db"), Path::new("/new"), o).map(drop)
}

fn restore(p: &SimPlatform) -> Result<(), Error> {
    let mut source = file_source(
        p.clone(),
        Path::new("/export"),
        FileSourceOptions::default(),
    )
    .unwrap();
    let o = ImportOptions::default().with_store(opts());
    import(p.clone(), Path::new("/new"), &mut source, o)
        .map(drop)
        .map_err(|e| e.error)
}

fn export_into(p: &SimPlatform) -> Result<(), Error> {
    let s = Store::open(p.clone(), Path::new("/db"), opts()).unwrap();
    let o = StoreSinkOptions::default().with_store(opts());
    let mut sink = store_sink(p.clone(), Path::new("/new"), o)?;
    let end = s.export(&mut sink).map(drop).map_err(|e| e.error);
    // Its room is back before the sink goes.
    if end.is_err() {
        nothing_left(p);
    }
    end
}

/// `/db` exported to the files in `/export`.
fn exported(p: &SimPlatform) {
    let to = Path::new("/export");
    drop(p.open_dir(to, true).unwrap());
    let s = Store::open(p.clone(), Path::new("/db"), opts()).unwrap();
    let mut sink = file_sink(p.clone(), to, FileSinkOptions::default()).unwrap();
    s.export(&mut sink).unwrap();
}

/// Nothing of a store that was not finished stays in `/new`.
fn nothing_left(p: &SimPlatform) {
    for name in ["store.sio.copying", "store.sio.source"] {
        let left = p.with_world(|w| w.file_id(&Path::new("/new").to_path_buf(), name));
        assert!(left.is_none(), "{name}");
    }
}

fn swap(p: &SimPlatform) -> Result<(), Error> {
    swap_into(
        p.clone(),
        Path::new("/new"),
        Path::new("/db"),
        SwapOptions::default(),
    )
    .map(drop)
}

/// What is there before the call.
#[derive(PartialEq, Clone, Copy)]
enum Before {
    Store,
    Copy,
    Export,
}

fn sweep(call: fn(&SimPlatform) -> Result<(), Error>, before: Before) {
    let copied = before == Before::Copy;
    for journaled_names in [false, true] {
        for cut in [None, Some(CrashMode::LoseAll), Some(CrashMode::KeepAll)] {
            // A copy takes megabytes: two of the six ways are enough.
            if !copied && journaled_names != matches!(cut, Some(CrashMode::LoseAll)) {
                continue;
            }
            let (mut refused, mut done) = (0, false);
            for n in 0..2_000u64 {
                // Every block at first, then in steps.
                let more = if n < 8 {
                    n
                } else {
                    (8 + 4 * (n % 2)) << (n / 2 - 4)
                };
                let p = SimPlatform::new(SimConfig {
                    journaled_names,
                    ..SimConfig::volatile(77)
                });
                made(&p, "/db", 7);
                match before {
                    Before::Store => {}
                    Before::Copy => copy(&p).unwrap(),
                    Before::Export => exported(&p),
                }
                p.with_world(|w| w.faults_mut().capacity = Some(w.allocated_bytes() + more * B));
                match call(&p) {
                    Ok(()) => done = true,
                    Err(Error::NoSpace { .. }) => {
                        refused += 1;
                        if !copied {
                            nothing_left(&p);
                        }
                    }
                    Err(e) => panic!("{more}: {e:?}"),
                }
                if let Some(mode) = &cut {
                    p.with_world(|w| {
                        w.cut_power();
                        w.crash(mode);
                    });
                }
                p.with_world(|w| w.faults_mut().capacity = None);
                holds(&p, "/db", 7);
                if done {
                    break;
                }
                call(&p).unwrap();
                holds(&p, "/db", 7);
                if !copied {
                    holds(&p, "/new", 7);
                }
            }
            assert!(done);
            assert!(refused > 0 || (copied && !journaled_names), "never refused");
        }
    }
}

#[test]
fn test_a_copy_that_runs_out_anywhere_changes_nothing() {
    sweep(copy, Before::Store);
}

#[test]
fn test_a_swap_that_runs_out_anywhere_changes_nothing() {
    sweep(swap, Before::Copy);
}

#[test]
fn test_an_import_that_runs_out_anywhere_leaves_nothing() {
    sweep(restore, Before::Export);
}

#[test]
fn test_an_export_into_a_store_that_runs_out_anywhere_leaves_nothing() {
    sweep(export_into, Before::Store);
}

/// The mark made last refused, the whole store written: it is removed.
#[test]
fn test_a_restore_without_room_for_its_mark_leaves_nothing() {
    for call in [restore, export_into] {
        let p = SimPlatform::new(SimConfig::volatile(80));
        made(&p, "/db", 7);
        exported(&p);
        let raw = OsError {
            code: 28,
            source: OsErrorSource::Sim,
        };
        p.with_world(|w| w.set_fail_create(Some(("store.sio.unproved", raw))));
        let e = call(&p).unwrap_err();
        assert!(matches!(e, Error::NoSpace { .. }), "{e:?}");
        nothing_left(&p);
        p.with_world(|w| w.set_fail_create(None));
        call(&p).unwrap();
        holds(&p, "/new", 7);
    }
}

/// The stamp's own file refused, the whole store written: it is removed.
#[test]
fn test_a_copy_without_room_for_its_stamp_is_no_space() {
    let p = SimPlatform::new(SimConfig::volatile(78));
    made(&p, "/db", 7);
    let raw = OsError {
        code: 28,
        source: OsErrorSource::Sim,
    };
    p.with_world(|w| w.set_fail_create(Some(("store.sio.source", raw))));
    let e = copy(&p).unwrap_err();
    assert!(matches!(e, Error::NoSpace { .. }), "{e:?}");
    // Nor is the room taken until the next copy.
    nothing_left(&p);
    p.with_world(|w| w.set_fail_create(None));
    copy(&p).unwrap();
    holds(&p, "/new", 7);
}

/// The power cut at each of the last steps of a copy that removes what it
/// made: a stamp never lies there without the temporary store it is of,
/// which would read as a swap not finished, and the next copy goes through.
#[test]
fn test_a_cut_while_a_refused_copy_is_removed_leaves_no_stamp_alone() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    // A copy without room for its mark, made after the stamp; the power cut
    // before its step `at`. Its error, and the steps it took.
    let refused = |at: usize| {
        let p = SimPlatform::new(SimConfig::volatile(79));
        made(&p, "/db", 7);
        let raw = OsError {
            code: 28,
            source: OsErrorSource::Sim,
        };
        let steps = Arc::new(AtomicUsize::new(0));
        let n = Arc::clone(&steps);
        p.with_world(|w| {
            w.set_fail_create(Some(("store.sio.unproved", raw)));
            w.set_step_probe(Some(Arc::new(move || {
                n.fetch_add(1, Ordering::Relaxed) + 1 == at
            })));
        });
        let e = copy(&p).unwrap_err();
        p.with_world(|w| {
            w.set_step_probe(None);
            w.set_fail_create(None);
        });
        (p, e, steps.load(Ordering::Relaxed))
    };
    let there = |p: &SimPlatform, name| {
        p.with_world(|w| w.file_id(&Path::new("/new").to_path_buf(), name).is_some())
    };
    let (p, e, steps) = refused(usize::MAX);
    assert!(matches!(e, Error::NoSpace { .. }), "{e:?}");
    assert!(!there(&p, "store.sio.copying") && !there(&p, "store.sio.source"));
    // The clean-up's own: the stamp's name, the directory, the store's name.
    let (mut both, mut half) = (0, 0);
    for mode in [CrashMode::KeepAll, CrashMode::LoseAll] {
        for at in steps - 3..=steps {
            let (p, _, _) = refused(at);
            p.with_world(|w| {
                w.cut_power();
                w.crash(&mode);
            });
            let (temp, stamp) = (
                there(&p, "store.sio.copying"),
                there(&p, "store.sio.source"),
            );
            assert!(temp || !stamp, "step {at} of {steps}: a stamp alone");
            both += usize::from(temp && stamp);
            half += usize::from(temp && !stamp);
            copy(&p).unwrap();
            holds(&p, "/new", 7);
        }
    }
    assert!(both > 0 && half > 0, "{both} {half}");
}
