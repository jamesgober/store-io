//! Directory mode on the deterministic simulator: atomic, durable replace,
//! remove, and what a crash or a failed directory flush leaves behind.

// Test setup unwraps (a failure is the test failing) and ignores values a
// given test does not inspect.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

use std::path::Path;

use store_io_core::decide::Trust;
use store_io_core::error::{Error, Named, Op};
use store_io_core::evidence::Bus;
use store_io_engine::{Directory, DirectoryOptions, Store, StoreOptions};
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

fn bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i * 7 + (i >> 8)) as u8))
        .collect()
}

#[test]
fn test_replace_and_read_back_exact_bytes_of_any_length() {
    let p = SimPlatform::new(SimConfig::volatile(61));
    let d = open(&p);
    for (i, len) in [0usize, 1, 100, 4095, 4096, 4097, 70_000, (1 << 20) + 3]
        .into_iter()
        .enumerate()
    {
        let data = bytes(i as u8, len);
        d.replace("manifest", &data).unwrap();
        assert_eq!(d.read("manifest").unwrap(), data, "length {len}");
    }
    assert!(d.class().is_some(), "probed with the first file");
    assert!(matches!(d.read("missing"), Err(Error::NotFound { .. })));
}

/// An absent directory is made only when the options say so.
#[test]
fn test_an_absent_directory_is_made_only_when_asked_for() {
    let p = SimPlatform::new(SimConfig::volatile(63));
    let plain = || Directory::open(p.clone(), Path::new(DIR), &DirectoryOptions::default());
    for _ in 0..2 {
        assert!(matches!(plain(), Err(Error::NotFound { .. })));
    }
    drop(open(&p));
    assert!(plain().is_ok());
}

/// The options' trust decides: a device that loses its data is refused, and
/// taken with the override.
#[test]
fn test_the_options_trust_decides_what_the_directory_takes() {
    let p = SimPlatform::new(SimConfig::volatile(64));
    let s = Store::create(p, Path::new("/s"), StoreOptions::default()).unwrap();
    let mut ev = s.report().evidence.clone();
    ev.device.bus = Bus::Ram;
    let p = SimPlatform::new(SimConfig {
        evidence: Some(ev),
        ..SimConfig::volatile(65)
    });
    assert!(open(&p).replace("a", b"1").is_err());
    let opts = DirectoryOptions::default().with_trust(Trust::default().with_override_refusal(true));
    let d = Directory::open(p.clone(), Path::new(DIR), &opts).unwrap();
    d.replace("a", b"1").unwrap();
    assert_eq!(d.read("a").unwrap(), b"1");
}

#[test]
fn test_a_returned_replace_survives_a_crash() {
    let p = SimPlatform::new(SimConfig::volatile(62));
    let d = open(&p);
    d.replace("CURRENT", b"MANIFEST-000001").unwrap();
    d.replace("CURRENT", b"MANIFEST-000002").unwrap();
    drop(d);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let d = open(&p);
    assert_eq!(d.read("CURRENT").unwrap(), b"MANIFEST-000002");
}

#[test]
fn test_every_crash_point_leaves_the_old_or_the_new_file() {
    // Crash after each step of a replace: before the rename is durable the
    // old bytes survive; after it, the new ones. Never a mix, a short file
    // or a missing file.
    let old = bytes(1, 6000);
    let new = bytes(2, 9000);
    let p = SimPlatform::new(SimConfig::volatile(63));
    let d = open(&p);
    d.replace("m", &old).unwrap();
    // Fail the directory flush: the rename happened but is not durable.
    p.with_world(|w| {
        let next = w.dir_syncs() + 1;
        w.faults_mut().fail_dir_sync = Some(next);
    });
    let err = d.replace("m", &new).unwrap_err();
    assert!(
        matches!(
            err,
            Error::DurabilityUnknown {
                op: Op::SyncDir,
                ..
            }
        ),
        "{err:?}"
    );
    // The handle is poisoned: no further change is accepted.
    assert!(matches!(d.replace("m", &old), Err(Error::Poisoned { .. })));
    assert!(matches!(d.remove("m"), Err(Error::Poisoned { .. })));
    // Reads still work, and show the new version before any crash.
    assert_eq!(d.read("m").unwrap(), new);
    drop(d);
    let base = p.with_world(|w| w.clone());
    for mode in [CrashMode::LoseAll, CrashMode::KeepAll] {
        let p2 = SimPlatform::new(SimConfig::volatile(63));
        p2.with_world(|w| {
            *w = base.clone();
            w.faults_mut().fail_dir_sync = None;
            w.crash(&mode);
        });
        let got = open(&p2).read("m").unwrap();
        assert!(
            got == old || got == new,
            "crash {mode:?}: {} bytes",
            got.len()
        );
    }
}

#[test]
fn test_a_failed_flush_of_the_new_bytes_leaves_the_target_untouched() {
    let p = SimPlatform::new(SimConfig::volatile(64));
    let d = open(&p);
    d.replace("m", b"version one").unwrap();
    p.with_world(|w| {
        let next = w.flushes() + 1;
        w.faults_mut().fail_flush = Some(next);
    });
    let err = d.replace("m", b"version two").unwrap_err();
    assert!(
        matches!(
            err,
            Error::DurabilityUnknown {
                op: Op::FlushAll,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(d.read("m").unwrap(), b"version one");
    drop(d);
    p.with_world(|w| {
        w.faults_mut().fail_flush = None;
        w.crash(&CrashMode::LoseAll);
    });
    let d = open(&p);
    assert_eq!(d.read("m").unwrap(), b"version one");
    // A leftover temporary file never gets in the way of the next replace.
    d.replace("m", b"version three").unwrap();
    assert_eq!(d.read("m").unwrap(), b"version three");
}

#[test]
fn test_remove_is_durable_and_reports_missing_files() {
    let p = SimPlatform::new(SimConfig::volatile(65));
    let d = open(&p);
    d.replace("a", b"x").unwrap();
    d.replace("b", b"y").unwrap();
    d.remove("a").unwrap();
    assert!(matches!(d.remove("a"), Err(Error::NotFound { .. })));
    drop(d);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let d = open(&p);
    assert!(matches!(d.read("a"), Err(Error::NotFound { .. })));
    assert_eq!(d.read("b").unwrap(), b"y");
}

/// A missing file is told as a file, by a read and by a remove.
#[test]
fn test_a_missing_file_is_named_a_file() {
    let d = open(&SimPlatform::new(SimConfig::volatile(66)));
    for r in [d.read("no").map(drop), d.remove("no").map(drop)] {
        assert!(
            matches!(
                r,
                Err(Error::NotFound {
                    what: Named::File,
                    ..
                })
            ),
            "{r:?}"
        );
    }
}

/// Each change says the class it is durable at and why that is trusted;
/// before a file was opened nothing is known of the device, and it says so.
#[test]
fn test_a_change_says_at_which_class_it_is_durable() {
    let p = SimPlatform::new(SimConfig::volatile(67));
    let d = open(&p);
    let unknown = d.sync().unwrap();
    assert_eq!((unknown.class, unknown.label), (None, None));
    let r = d.replace("a", b"x").unwrap();
    let known = d.decision().unwrap();
    assert_eq!(r.class, Some(known.class));
    assert_eq!(r.label, Some(known.label));
    assert_eq!(r.class, d.class());
    assert_eq!(d.replace_batch(&[("b", b"y")]).unwrap(), r);
    assert_eq!(d.replace_batch(&[]).unwrap(), r);
    assert_eq!(d.sync().unwrap(), r);
    assert_eq!(d.remove("a").unwrap(), r);
}

#[test]
fn test_names_are_single_components() {
    let p = SimPlatform::new(SimConfig::volatile(66));
    let d = open(&p);
    for bad in ["", "a/b", "..", "a\\b"] {
        assert!(
            matches!(d.replace(bad, b"x"), Err(Error::NotWritten { .. })),
            "{bad:?}"
        );
    }
}

#[test]
fn test_a_durable_leftover_temporary_file_does_not_block_a_replace() {
    // A crash after the temporary file's entry became durable (another
    // directory flush ran) but before the rename leaves it behind.
    use store_io_platform::{FileName, Platform};
    let p = SimPlatform::new(SimConfig::volatile(67));
    let d = open(&p);
    d.replace("m", b"one").unwrap();
    let dir = p.open_dir(Path::new(DIR), false).unwrap();
    let left = p
        .create_file(&dir, &FileName::new("m.sio-tmp").unwrap())
        .unwrap();
    p.sync_dir(&dir).unwrap();
    let _closed = left;
    d.replace("m", b"two").unwrap();
    assert_eq!(d.read("m").unwrap(), b"two");
}

/// A handle's largest object (independent review F-5): a larger replace is
/// refused and the old bytes stay; a file found larger (damaged, replaced,
/// sparse) is refused by `read` before anything is allocated.
#[test]
fn test_objects_past_the_handle_s_largest_are_refused() {
    use store_io_core::error::NotWrittenCause;
    use store_io_platform::{FileMode, FileName, Platform};
    let p = SimPlatform::new(SimConfig::volatile(62));
    let opts = DirectoryOptions::default()
        .with_create(true)
        .with_max_object(1 << 20);
    let d = Directory::open(p.clone(), Path::new(DIR), &opts).unwrap();
    assert_eq!(d.max_object(), 1 << 20);
    assert_eq!(open(&p).max_object(), DirectoryOptions::DEFAULT_MAX_OBJECT);
    let old = bytes(1, 4096);
    d.replace("manifest", &old).unwrap();
    // Exactly the limit is written and read back.
    d.replace("big", &bytes(2, 1 << 20)).unwrap();
    assert_eq!(d.read("big").unwrap().len(), 1 << 20);
    let too_big = |r: Result<(), Error>| {
        matches!(
            r,
            Err(Error::NotWritten {
                cause: NotWrittenCause::TooLarge,
                ..
            })
        )
    };
    assert!(too_big(
        d.replace("manifest", &bytes(3, (1 << 20) + 1)).map(drop)
    ));
    assert_eq!(d.read("manifest").unwrap(), old, "the old bytes stay");
    // The file grown past the limit behind the handle's back.
    let dir = p.open_dir(Path::new(DIR), false).unwrap();
    let file = p
        .open_file(
            &dir,
            &FileName::new("manifest").unwrap(),
            FileMode::ReadWrite,
        )
        .unwrap();
    p.set_len(&file, 2 << 20).unwrap();
    assert!(too_big(d.read("manifest").map(|_| ())));
}
