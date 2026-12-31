//! A folder that a cloud program syncs (PLAT-07): who may make or open a
//! store there, and what the report says.
#![allow(clippy::unwrap_used)]

use std::path::Path;

use store_io_core::class::{DurabilityClass, Reason};
use store_io_core::decide::{SyncedFolders, Trust};
use store_io_core::error::{Error, Named, NotWrittenCause};
use store_io_core::evidence::SyncProgram;
use store_io_engine::{
    COPY_LOCK, CopyOptions, Directory, DirectoryOptions, FileSinkOptions, FileSourceOptions,
    ImportOptions, Store, StoreOptions, StoreSinkOptions, copy_store, file_sink, file_source,
    import, store_sink,
};
use store_io_platform::Platform as _;
use store_io_sim::{SimConfig, SimPlatform};

fn with(synced: SyncedFolders) -> StoreOptions {
    let mut o = StoreOptions::default();
    o.trust = Trust::default().with_synced_folders(synced);
    o
}

#[track_caller]
fn refused<T: std::fmt::Debug>(r: Result<T, Error>) {
    match r {
        Err(Error::NotWritten { cause, .. }) => assert_eq!(cause, NotWrittenCause::SyncedFolder),
        other => panic!("not refused for the folder: {other:?}"),
    }
}

/// From here on every folder of `p` is synced.
fn put_under_sync(p: &SimPlatform, s: &Store<SimPlatform>) {
    let mut ev = s.report().evidence.clone();
    ev.fs.sync = SyncProgram::Found(Some("Some Drive".to_owned()));
    p.with_world(|w| w.set_evidence(Some(ev)));
}

#[test]
fn test_no_new_store_and_one_that_is_there_opens_with_a_warning() {
    let p = SimPlatform::new(SimConfig::power_safe(61));
    let at = Path::new("/there");
    let s = Store::create(p.clone(), at, StoreOptions::default()).unwrap();
    let wal = s.provision_append_region("log", 1 << 20).unwrap();
    let (pos, _receipt) = wal.append_durable(b"kept").unwrap();
    assert!(!s.report().to_string().contains("WARNING"));
    put_under_sync(&p, &s);
    drop((wal, s));

    // Made nowhere by default, by whichever call, and nothing is left.
    let new = Path::new("/new");
    let made = |o: StoreOptions| Store::create(p.clone(), new, o);
    let nothing = || {
        let r = Store::open(p.clone(), new, with(SyncedFolders::Allow));
        assert!(
            matches!(
                r,
                Err(Error::NotFound {
                    what: Named::Store,
                    ..
                })
            ),
            "{r:?}"
        );
    };
    refused(made(StoreOptions::default()));
    refused(made(with(SyncedFolders::Refuse)));
    // A word on the drive is none on the folder.
    let mut o = StoreOptions::default();
    o.trust = Trust::default().with_override_refusal(true);
    refused(made(o));
    nothing();
    let copy = |o: StoreOptions| {
        let o = CopyOptions::default().with_store(o);
        copy_store(p.clone(), at, new, o)
    };
    refused(copy(StoreOptions::default()));
    nothing();

    // The one that is there: written to, at the class the drive gives, and
    // the report says it loudly.
    let s = Store::open(p.clone(), at, StoreOptions::default()).unwrap();
    assert_eq!(s.report().decision.class, DurabilityClass::PowerSafe);
    assert!(s.report().decision.reasons.contains(Reason::SyncedFolder));
    let text = s.report().to_string();
    assert!(
        text.contains("\nWARNING          a cloud program syncs this folder"),
        "{text}"
    );
    assert!(text.contains("\nsync program     Some Drive\n"), "{text}");
    let slot = s.provision_slot("m").unwrap();
    let _receipt = slot.commit(b"too").unwrap();
    drop((slot, s));

    // The strict setting: read alone.
    refused(Store::open(p.clone(), at, with(SyncedFolders::Refuse)));
    let s = Store::open_readonly(p.clone(), at, with(SyncedFolders::Refuse)).unwrap();
    let mut out = [0; 4];
    let log = s.append_region("log").unwrap();
    assert_eq!(log.read(pos.offset(), &mut out).unwrap(), 4);
    assert_eq!(&out, b"kept");
    drop((log, s));

    // Allowed by name.
    let _report = copy(with(SyncedFolders::Allow)).unwrap();
    let s = Store::open(p.clone(), new, StoreOptions::default()).unwrap();
    assert!(s.report().decision.reasons.contains(Reason::SyncedFolder));
}

/// Every call that makes a store is refused there, by default and by the
/// strict setting, and leaves at most the folder and the lock's file.
#[test]
fn test_no_call_makes_a_store_there() {
    let p = SimPlatform::new(SimConfig::power_safe(63));
    let from = Path::new("/from");
    let s = Store::create(p.clone(), from, StoreOptions::default()).unwrap();
    let _receipt = s.provision_slot("m").unwrap().commit(b"kept").unwrap();
    let files = Path::new("/files");
    drop(p.open_dir(files, true).unwrap());
    let mut sink = file_sink(p.clone(), files, FileSinkOptions::default()).unwrap();
    assert!(s.export(&mut sink).unwrap().complete);
    drop(sink);
    put_under_sync(&p, &s);
    for synced in [SyncedFolders::NoNewStore, SyncedFolders::Refuse] {
        refused(Store::create(p.clone(), Path::new("/a"), with(synced)));
        let how = StoreSinkOptions::default().with_store(with(synced));
        let mut sink = store_sink(p.clone(), Path::new("/b"), how).unwrap();
        refused(s.export(&mut sink).map_err(|e| e.error));
        drop(sink);
        let mut src = file_source(p.clone(), files, FileSourceOptions::default()).unwrap();
        let how = ImportOptions::default().with_store(with(synced));
        let r = import(p.clone(), Path::new("/c"), &mut src, how);
        refused(r.map_err(|e| e.error));
    }
    drop(s);
    let how = CopyOptions::default().with_store(with(SyncedFolders::NoNewStore));
    refused(copy_store(p.clone(), from, Path::new("/d"), how));
    for new in ["/a", "/b", "/c", "/d"] {
        let d = p.open_dir(Path::new(new), false).unwrap();
        let names = p.names_containing(&d, "").unwrap();
        assert!(
            names.iter().all(|n| n.as_str() == COPY_LOCK),
            "{new}: {names:?}"
        );
    }
}

/// A `Directory` keeps the caller's own files, which are there already:
/// only the strict setting refuses its changes.
#[test]
fn test_a_directory_is_refused_by_the_strict_setting_alone() {
    let p = SimPlatform::new(SimConfig::volatile(62));
    let s = Store::create(p.clone(), Path::new("/s"), StoreOptions::default()).unwrap();
    put_under_sync(&p, &s);
    for (synced, there) in [
        (SyncedFolders::NoNewStore, true),
        (SyncedFolders::Allow, true),
        (SyncedFolders::Refuse, false),
    ] {
        let mut o = DirectoryOptions::default();
        o.create = true;
        o.trust = Trust::default().with_synced_folders(synced);
        let d = Directory::open(p.clone(), Path::new("/d"), &o).unwrap();
        let r = d.replace("a", b"1");
        if there {
            let _receipt = r.unwrap();
        } else {
            refused(r);
            assert_eq!(d.read("a").unwrap(), b"1");
        }
    }
}
