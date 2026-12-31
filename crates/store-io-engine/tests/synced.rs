//! A folder that a cloud program syncs (PLAT-07): who may make or open a
//! store there, and what the report says.
#![allow(clippy::unwrap_used)]

use std::path::Path;

use store_io_core::class::{DurabilityClass, Reason};
use store_io_core::decide::{SyncedFolders, Trust};
use store_io_core::error::{Error, Named, NotWrittenCause};
use store_io_core::evidence::SyncProgram;
use store_io_engine::{CopyOptions, Directory, DirectoryOptions, Store, StoreOptions, copy_store};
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
