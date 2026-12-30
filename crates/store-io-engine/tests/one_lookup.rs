//! A call that builds a store looks its target's path up once: a path that
//! leads elsewhere by the time the store is made does not part the store
//! from its lock, its stamp or its last rename.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use store_io_engine::{
    CopyOptions, FileSinkOptions, FileSourceOptions, ImportOptions, Store, StoreOptions,
    StoreSinkOptions, copy_store, file_sink, file_source, import, store_sink,
};
use store_io_platform::Platform as _;
use store_io_sim::{SimConfig, SimPlatform};

fn opts() -> StoreOptions {
    StoreOptions::default()
        .with_queues(1)
        .with_buffers_per_class(8)
        .with_max_io(1 << 17)
}

#[test]
fn test_a_new_stores_folder_is_looked_up_once() {
    let p = SimPlatform::new(SimConfig::power_safe(9306));
    let looked = |n: u64, what: &str, call: &dyn Fn()| {
        let before = p.with_world(|w| w.dir_lookups());
        call();
        assert_eq!(p.with_world(|w| w.dir_lookups()) - before, n, "{what}");
    };
    looked(1, "create", &|| {
        let s = Store::create(p.clone(), Path::new("/from"), opts()).unwrap();
        let _region = s.provision_page_region("pages", 1 << 16).unwrap();
    });
    // The source's folder and the target's.
    looked(2, "copy", &|| {
        let _report = copy_store(
            p.clone(),
            Path::new("/from"),
            Path::new("/copied"),
            CopyOptions::default().with_store(opts()),
        )
        .unwrap();
    });
    let from = Store::open(p.clone(), Path::new("/from"), opts()).unwrap();
    looked(1, "export into a store", &|| {
        let how = StoreSinkOptions::default().with_store(opts());
        let mut sink = store_sink(p.clone(), Path::new("/restored"), how).unwrap();
        assert!(from.export(&mut sink).unwrap().complete);
    });
    drop(p.open_dir(Path::new("/files"), true).unwrap());
    let mut files = file_sink(
        p.clone(),
        Path::new("/files"),
        FileSinkOptions::default().with_store(opts()),
    )
    .unwrap();
    assert!(from.export(&mut files).unwrap().complete);
    drop(files);
    // The files' folder and the target's.
    looked(2, "import", &|| {
        let mut src = file_source(
            p.clone(),
            Path::new("/files"),
            FileSourceOptions::default().with_store(opts()),
        )
        .unwrap();
        let how = ImportOptions::default().with_store(opts());
        let _report = import(p.clone(), Path::new("/imported"), &mut src, how).unwrap();
    });
}
