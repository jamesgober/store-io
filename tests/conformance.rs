//! The conformance suite on this machine's real file system, through the
//! native backend.
//!
//! The scratch root is `$STORE_IO_TEST_DIR` when set (CI points it at
//! loop-mounted ext4 and XFS images with barriers on), else a fresh
//! directory under `$HOME` on Linux or `%TEMP%` on Windows. Where the device
//! is refused (a virtual disk, a `nobarrier` mount), the store scenarios use
//! the labelled override and say so.

#![cfg(any(windows, target_os = "linux", target_os = "macos"))]
#![allow(clippy::unwrap_used, clippy::print_stderr)]

use std::path::PathBuf;

use store_io::{DurableOpen, NativePlatform, Trust};
use store_io_conformance::Suite;

#[test]
fn test_the_native_backend_conforms() {
    conforms(&NativePlatform::new(), "native");
}

/// A real device's identities are unique on the machine: the scope is 0
/// (only the simulator's worlds are scopes of their own).
#[test]
fn test_the_native_backend_identity_scope_is_zero() {
    use store_io_platform::Platform;
    assert_eq!(NativePlatform::new().identity_scope(), 0);
}

/// The io_uring tier (D-103 3b): the stores as on that tier (inline
/// lone-operation lanes, ring parallel lanes and submitters, D-104); the
/// suite's own queues inline.
#[cfg(target_os = "linux")]
#[test]
fn test_the_io_uring_tier_conforms() {
    let Some(p) = uring() else { return };
    conforms(&p, "uring");
}

/// The io_uring platform, or `None` (and a note) where the kernel refuses
/// io_uring: the synchronous tier is the native backend there.
#[cfg(target_os = "linux")]
fn uring() -> Option<store_io_posix::PosixPlatform> {
    match store_io_posix::PosixPlatform::with_tier(store_io_posix::LinuxTier::Uring) {
        Ok(p) => Some(p),
        Err(e) => {
            assert!(
                std::env::var_os("STORE_IO_EXPECT_URING").is_none(),
                "io_uring refused ({e}) where STORE_IO_EXPECT_URING says it works"
            );
            eprintln!("io_uring refused here ({e}): its conformance run is skipped");
            None
        }
    }
}

/// The io_uring tier with the suite's own queues thread-owned (the queue
/// scenarios on thread-owned rings; the stores as always on that tier).
#[cfg(target_os = "linux")]
#[test]
fn test_the_io_uring_tier_conforms_on_owned_rings() {
    let Some(p) = uring() else { return };
    conforms_as(&p, "uring-owned", store_io_platform::Owner::Thread);
}

/// The io_uring tier with the suite's own queues shared and asked for
/// concurrency: the queue scenarios on shared rings, as a store's parallel
/// lanes use them (a lone-operation queue is synchronous on either tier,
/// D-104, and is covered by the default runs).
#[cfg(target_os = "linux")]
#[test]
fn test_the_io_uring_tier_conforms_on_shared_rings() {
    let Some(p) = uring() else { return };
    conforms_with(&p, "uring-shared", store_io_platform::Owner::Shared, true);
}

include!("include/volume.rs");

/// The scratch base: `$STORE_IO_TEST_DIR`, else `$HOME` on Linux (`/tmp`
/// may be tmpfs), else the temporary directory.
fn scratch_base() -> PathBuf {
    std::env::var_os("STORE_IO_TEST_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|_| cfg!(target_os = "linux"))
                .map(PathBuf::from)
        })
        .unwrap_or_else(std::env::temp_dir)
}

/// The native backends rename across directories, as a swap needs (the
/// suite's scenario passes on a platform without: here it must be there):
/// Linux and macOS `renameat`, Windows a POSIX-semantics rename (NTFS).
#[test]
fn test_the_native_backend_renames_across_directories() {
    if skipped(
        &["refs-2022", "exfat"],
        "no rename over an open file (POSIX semantics)",
    ) {
        return;
    }
    use store_io_platform::{FileName, Platform};
    let p = NativePlatform::new();
    let root = scratch_base().join(format!(".store-io-rename-across-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let name = |s: &str| FileName::new(s).unwrap();
    let (a, b) = (
        p.open_dir(&root.join("a"), true).unwrap(),
        p.open_dir(&root.join("b"), true).unwrap(),
    );
    let f = p.create_file(&a, &name("f")).unwrap();
    drop(p.create_file(&b, &name("g")).unwrap());
    let id = p.file_identity(&f).unwrap();
    let r = p.rename_across(&a, &name("f"), &b, &name("g"), &f);
    assert!(matches!(r, Some(Ok(()))), "{r:?}");
    assert_eq!(p.path_identity(&b, &name("g")).unwrap(), id);
    drop((f, a, b));
    let _cleanup = std::fs::remove_dir_all(&root);
}

/// Scenarios that rename over an open file.
const REPLACES_OPEN: [(&str, &str); 2] = [
    (
        "rename replaces, unlink removes, the directory syncs",
        "rename_replace: Win32 error 5",
    ),
    (
        "file identity follows the file, and one directory is one device",
        "rename_replace: Win32 error 5",
    ),
];

/// Those and the one that releases a range.
const REPLACES_OPEN_OR_RELEASES: [(&str, &str); 3] = [
    REPLACES_OPEN[0],
    REPLACES_OPEN[1],
    (
        "a released range keeps the file's size",
        "release: Win32 error 1",
    ),
];

/// The one that first reads a file after it was replaced.
const READS_REPLACED: [(&str, &str); 1] = [(
    "a rename across directories replaces the name and keeps the replaced file's readers",
    "read at 0 refused: Some(OsError { code: 2, source: Win32 })",
)];

fn conforms(platform: &NativePlatform, label: &str) {
    conforms_as(platform, label, store_io_platform::Owner::Shared);
}

fn conforms_as(platform: &NativePlatform, label: &str, owner: store_io_platform::Owner) {
    conforms_with(platform, label, owner, false);
}

fn conforms_with(
    platform: &NativePlatform,
    label: &str,
    owner: store_io_platform::Owner,
    parallel: bool,
) {
    let root = scratch_base().join(format!(
        ".store-io-conformance-{label}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let probe = store_io::probe(&root).unwrap();
    let refused = !matches!(probe.decision.durable_open, DurableOpen::Allowed);
    if refused {
        eprintln!(
            "conformance on a refused device ({:?}: {:?}); store scenarios use the labelled override",
            probe.decision.class, probe.decision.reasons
        );
    }
    let trust = Trust::default().with_override_refusal(refused);
    let report = Suite::new(platform, &root, trust)
        .owner(owner)
        .parallel(parallel)
        .run();
    let _cleanup = std::fs::remove_dir_all(&root);
    // What the file system named by `STORE_IO_TEST_FS` cannot do, with the
    // failure it must have, no other and none missing; the last
    // is a file whose reading begins after it was replaced (dev/TODO.md).
    let fs = test_fs();
    let known: &[(&str, &str)] = match fs.as_str() {
        "refs-2022" => &REPLACES_OPEN,
        "exfat" => &REPLACES_OPEN_OR_RELEASES,
        "refs-2025" => &READS_REPLACED,
        _ => &[],
    };
    let failed: Vec<_> = report
        .outcomes
        .iter()
        .filter(|o| o.failure.is_some())
        .collect();
    let as_known = |o: &&store_io_conformance::Outcome| {
        known.contains(&(o.name, o.failure.as_deref().unwrap_or("")))
    };
    let same = failed.len() == known.len() && failed.iter().all(as_known);
    assert!(same, "{label}:\n{report}");
    for o in &failed {
        eprintln!("SKIPPED on {fs}: conformance, {}: {:?}", o.name, o.failure);
    }
}
