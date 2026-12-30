//! A file system without room for a new file: XFS gives a file its inode
//! when it is created, so a full one refuses even an empty file, where ext4
//! has room for it and refuses its first block. Either way the caller is
//! told `NoSpace`, nothing is poisoned, and the same call works once there is
//! room.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

use std::path::Path;

use store_io_core::error::{Error, Op, OsError, OsErrorSource, ReserveTag};
use store_io_engine::{
    CONTAINER, COPY_LOCK, COPY_UNPROVED, COPYING, CopyOptions, Directory, DirectoryOptions,
    FileSinkOptions, SWAP_LOCK, SWAPPING, Store, StoreOptions, StoreSinkOptions, SwapOptions,
    copy_store, file_sink, store_sink, swap_into,
};
use store_io_platform::Platform as _;
use store_io_sim::{SimConfig, SimPlatform};

const B: u64 = 4096;

fn opts() -> StoreOptions {
    StoreOptions::default()
        .with_queues(1)
        .with_buffers_per_class(8)
        .with_max_io(1 << 17)
}

fn raw(code: i32) -> OsError {
    OsError {
        code,
        source: OsErrorSource::Sim,
    }
}

/// `call`, with every file named `name` refused at its creation: `NoSpace`
/// for ENOSPC, `Io` with the system's code for anything else (EIO); then
/// with nothing refused, whose result is returned.
fn refused<T>(p: &SimPlatform, name: &str, call: impl Fn() -> Result<T, Error>) -> T {
    let with = |code| {
        p.with_world(|w| w.set_fail_create(Some((name, raw(code)))));
        call().err().expect(name)
    };
    let e = with(5);
    assert!(
        matches!(e, Error::Io { op: Op::Create, raw: r, .. } if r == raw(5)),
        "{name}: {e:?}"
    );
    let e = with(28);
    assert!(
        matches!(
            e,
            Error::NoSpace {
                tag: ReserveTag::Caller(0),
                ..
            }
        ),
        "{name}: {e:?}"
    );
    p.with_world(|w| w.set_fail_create(None));
    call().expect(name)
}

fn store_in(p: &SimPlatform, dir: &str) {
    let s = Store::create(p.clone(), Path::new(dir), opts()).unwrap();
    let r = s.provision_page_region("pages", 8 * B).unwrap();
    r.write_durable(r.pos(0).unwrap(), &[7; B as usize])
        .unwrap();
}

#[test]
fn test_a_store_s_file_without_room_is_no_space() {
    let p = SimPlatform::new(SimConfig::volatile(4201));
    refused(&p, CONTAINER, || {
        Store::create(p.clone(), Path::new("/db"), opts())
    });
}

#[test]
fn test_a_directory_s_files_without_room_are_no_space() {
    let p = SimPlatform::new(SimConfig::volatile(4202));
    let o = DirectoryOptions::default().with_create(true);
    let d = Directory::open(p.clone(), Path::new("/files"), &o).unwrap();
    // The lock file, which the first change makes; then the new version's.
    refused(&p, ".sio-lock", || d.replace("a", b"1"));
    refused(&p, "a.sio-tmp", || d.replace("a", b"2"));
    assert_eq!(d.read("a").unwrap(), b"2");
    let batch = |second: &[u8]| {
        d.replace_batch(&[("a", b"3"), ("b", second)]).map_err(|e| {
            assert_eq!(e.renamed, 0);
            assert_eq!(d.read("a").unwrap(), b"2");
            e.error
        })
    };
    refused(&p, "b.sio-tmp", || batch(b"4"));
    assert_eq!(d.read("a").unwrap(), b"3");
    assert_eq!(d.read("b").unwrap(), b"4");
}

#[test]
fn test_a_copy_s_and_a_swap_s_files_without_room_are_no_space() {
    // Where a rename over a file is made in steps, a swap leaves a mark
    // first (`SWAPPING`).
    let p = SimPlatform::new(SimConfig {
        journaled_names: true,
        ..SimConfig::volatile(4203)
    });
    let copy = |from: &str, to: &str| {
        let o = CopyOptions::default().with_store(opts());
        copy_store(p.clone(), Path::new(from), Path::new(to), o)
    };
    store_in(&p, "/db");
    for (n, name) in [COPY_LOCK, COPYING, COPY_UNPROVED].into_iter().enumerate() {
        let to = format!("/copy-{n}");
        refused(&p, name, || copy("/db", &to));
    }
    for (n, name) in [SWAP_LOCK, SWAPPING].into_iter().enumerate() {
        let (store, new) = (format!("/store-{n}"), format!("/new-{n}"));
        store_in(&p, &store);
        copy(&store, &new).unwrap();
        refused(&p, name, || {
            let o = SwapOptions::default();
            swap_into(p.clone(), Path::new(&new), Path::new(&store), o)
        });
    }
    // The mark's file made, but no block for its bytes.
    store_in(&p, "/last");
    copy("/last", "/last-new").unwrap();
    let swap = || {
        let o = SwapOptions::default();
        swap_into(p.clone(), Path::new("/last-new"), Path::new("/last"), o)
    };
    p.with_world(|w| w.faults_mut().capacity = Some(w.allocated_bytes()));
    let e = swap().unwrap_err();
    assert!(matches!(e, Error::NoSpace { .. }), "{e:?}");
    p.with_world(|w| w.faults_mut().capacity = None);
    swap().unwrap();
}

/// An export into files: the file of the regions' list, a region's file,
/// and a region's bytes, whose room is taken before they are written.
#[test]
fn test_an_export_s_files_without_room_are_no_space() {
    let p = SimPlatform::new(SimConfig::volatile(4204));
    store_in(&p, "/db");
    let s = Store::open(p.clone(), Path::new("/db"), opts()).unwrap();
    let count = std::cell::Cell::new(0);
    let export = || {
        count.set(count.get() + 1);
        let to = format!("/out-{}", count.get());
        drop(p.open_dir(Path::new(&to), true).unwrap());
        let mut sink = file_sink(p.clone(), Path::new(&to), FileSinkOptions::default()).unwrap();
        s.export(&mut sink).map_err(|e| e.error)
    };
    refused(&p, "regions.info", export);
    refused(&p, "region-00000.data", export);
    // Room as the export begins, and none left when a region's bytes ask
    // for it: the simulator counts a removed file's as free, not as given
    // out again.
    let dir = p.open_dir(Path::new("/gone"), true).unwrap();
    let name = store_io_platform::FileName::new("gone").unwrap();
    let file = p.create_file(&dir, &name).unwrap();
    p.allocate(&file, 64 << 20).unwrap();
    drop(file);
    p.unlink(&dir, &name).unwrap();
    p.sync_dir(&dir).unwrap();
    p.with_world(|w| w.faults_mut().capacity = Some(w.allocated_bytes()));
    let e = export().unwrap_err();
    assert!(matches!(e, Error::NoSpace { .. }), "{e:?}");
    let last = Path::new("/out-7").to_path_buf();
    assert_eq!(count.get(), 7);
    assert!(p.with_world(|w| w.file_id(&last, "region-00000.data").is_some()));
}

/// A store restored from an export: its file under the temporary name.
#[test]
fn test_a_restored_store_s_file_without_room_is_no_space() {
    let p = SimPlatform::new(SimConfig::volatile(4205));
    store_in(&p, "/db");
    let s = Store::open(p.clone(), Path::new("/db"), opts()).unwrap();
    refused(&p, COPYING, || {
        let o = StoreSinkOptions::default().with_store(opts());
        let mut sink = store_sink(p.clone(), Path::new("/restored"), o).unwrap();
        s.export(&mut sink).map_err(|e| e.error)
    });
}
