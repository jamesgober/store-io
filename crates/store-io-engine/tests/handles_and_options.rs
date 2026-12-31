//! What a region's handle says of itself, and the option values a store
//! refuses.

#![allow(clippy::unwrap_used)]

use std::path::Path;

use store_io_core::error::{Error, NotWrittenCause};
use store_io_engine::{
    CopyOptions, Directory, DirectoryOptions, FileSinkOptions, FileSourceOptions, RegionOptions,
    ShadowOptions, Store, StoreOptions, StoreSinkOptions, StreamOptions, SubmitterConfig,
    VerifyOptions, copy_store, file_sink, file_source, store_sink, verify_copy,
};
use store_io_platform::Platform;
use store_io_sim::{SimConfig, SimPlatform};

fn small() -> StoreOptions {
    StoreOptions::default().with_queues(1)
}

/// Every handle names its region as the caller did, and by the id its
/// positions and receipts carry.
#[test]
fn test_every_handle_knows_its_name_and_id() {
    let p = SimPlatform::new(SimConfig::volatile(9401));
    let s = Store::create(p, Path::new("s"), small()).unwrap();
    let log = s.provision_append_region("log", 1 << 20).unwrap();
    let pages = s.provision_page_region("pages", 1 << 20).unwrap();
    let slot = s.provision_slot("slot").unwrap();
    assert_eq!(
        (log.name(), pages.name(), slot.name()),
        ("log", "pages", "slot")
    );
    assert_eq!(log.append_durable(b"x").unwrap().1.region(), log.id());
    assert_eq!(pages.pos(0).unwrap().region(), pages.id());
    assert_eq!(slot.commit(b"y").unwrap().region(), slot.id());
    let ids = [log.id(), pages.id(), slot.id()];
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
}

/// The edges of every range, and a size rounded up, are taken.
#[test]
fn test_the_edges_of_every_range_are_taken() {
    let p = SimPlatform::new(SimConfig::volatile(9402));
    let least = small()
        .with_max_io(128 << 10)
        .with_max_write(0)
        .with_large_buffers(0)
        .with_buffers_per_class(4)
        .with_queue_depth(1)
        .with_flushes_in_flight(1)
        .with_log2_table_slot(12);
    let most = small()
        .with_max_io(3 << 20)
        .with_max_write(1 << 30)
        // Without the gigabyte buffers that asks for.
        .with_large_buffers(0)
        .with_buffers_per_class(4)
        .with_flushes_in_flight(4)
        .with_log2_table_slot(16);
    for (dir, opts, largest) in [("least", least, 128 << 10), ("most", most, 4 << 20)] {
        let s = Store::create(p.clone(), Path::new(dir), opts.clone()).unwrap();
        let sub = s.submitter(SubmitterConfig::default()).unwrap();
        assert_eq!(sub.max_buf(), largest, "{dir}");
        drop((s, sub));
        drop(Store::open(p.clone(), Path::new(dir), opts).unwrap());
    }
}

#[test]
fn test_a_submitter_takes_the_depth_it_is_given() {
    let p = SimPlatform::new(SimConfig::volatile(9404));
    let s = Store::create(p, Path::new("s"), small()).unwrap();
    for given in [1, 7, store_io_engine::MAX_DEPTH] {
        let cfg = SubmitterConfig::default().with_depth(given);
        assert_eq!(s.submitter(cfg).unwrap().depth(), given);
    }
}

/// A refusal over one option says which, what was given and what is
/// allowed, wherever the options are taken.
#[test]
fn test_a_refusal_names_the_option() {
    let p = SimPlatform::new(SimConfig::volatile(9405));
    let named = |e: Error| -> (&'static str, u64, (u64, u64), Option<&'static str>) {
        let Error::NotWritten { cause, ctx } = &e else {
            panic!("{e:?}")
        };
        assert_eq!(*cause, NotWrittenCause::InvalidOptions);
        let o = *ctx.option().unwrap_or_else(|| panic!("{e:?}"));
        assert!(e.to_string().contains(&format!("({o})")), "{e}");
        (o.option, o.given, o.allowed, o.note)
    };
    let pieces = Some("a multiple of 4096");
    let ns = Some("in nanoseconds");
    let us = std::time::Duration::from_micros;
    let most = 1 << 30;
    let paced = [
        (
            small().with_max_io((128 << 10) - 1),
            ("max_io", (128 << 10) - 1, (128 << 10, most), None),
        ),
        (
            small().with_max_io((1 << 30) + 1),
            ("max_io", most + 1, (128 << 10, most), None),
        ),
        (
            small().with_buffers_per_class(3),
            ("buffers_per_class", 3, (4, 16_777_215), None),
        ),
        (
            small().with_buffers_per_class(1 << 24),
            ("buffers_per_class", 1 << 24, (4, 16_777_215), None),
        ),
        (
            small().with_max_write((1 << 30) + 1),
            ("max_write", most + 1, (0, most), None),
        ),
        (
            small().with_large_buffers(1 << 24),
            ("large_buffers", 1 << 24, (0, 16_777_215), None),
        ),
        (
            small().with_queue_depth(0),
            ("queue_depth", 0, (1, u64::from(u32::MAX)), None),
        ),
        (
            small().with_flushes_in_flight(0),
            ("flushes_in_flight", 0, (1, 4), None),
        ),
        (
            small().with_flushes_in_flight(5),
            ("flushes_in_flight", 5, (1, 4), None),
        ),
        (
            small().with_background_io(6000),
            ("background_io", 6000, (4096, 256 << 10), pieces),
        ),
        (
            small().with_background_unpaced(65),
            ("background_unpaced", 65, (1, 64), None),
        ),
        (
            small().with_commit_quiet(us(999)),
            ("commit_quiet", 999_000, (1_000_000, u64::MAX), ns),
        ),
        (
            small().with_background_depth_max(9),
            ("background_depth_max", 9, (1, 8), None),
        ),
    ];
    let at = Path::new("s");
    let s = Store::create(p.clone(), at, small()).unwrap();
    for (opts, want) in paced {
        let other = Path::new("other");
        let made = Store::create(p.clone(), other, opts.clone()).map(|_| ());
        assert_eq!(named(made.unwrap_err()), want);
        let opened = Store::open_readonly(p.clone(), at, opts).map(|_| ());
        assert_eq!(named(opened.unwrap_err()), want);
    }
    // Whatever takes a store's options refuses the same.
    let odd = small().with_background_unpaced(0);
    let want = ("background_unpaced", 0, (1, 64), None);
    let o = FileSinkOptions::default().with_store(odd.clone());
    let files = Path::new("files");
    let sunk = file_sink(p.clone(), files, o).map(|_| ());
    assert_eq!(named(sunk.unwrap_err()), want);
    let o = FileSourceOptions::default().with_store(odd.clone());
    let read = file_source(p.clone(), files, o).map(|_| ());
    assert_eq!(named(read.unwrap_err()), want);
    let o = VerifyOptions::default().with_store(odd);
    let verified = verify_copy(p.clone(), at, at, o).map(|_| ());
    assert_eq!(named(verified.unwrap_err()), want);
    // The table slot's size is a create's alone, a copy's and an import's.
    let closed = Path::new("closed");
    drop(Store::create(p.clone(), closed, small()).unwrap());
    for slot in [11, 17] {
        let odd = small().with_log2_table_slot(slot);
        drop(Store::open(p.clone(), closed, odd.clone()).unwrap());
        let want = ("log2_table_slot", u64::from(slot), (12, 16), None);
        let other = Path::new("other");
        let made = Store::create(p.clone(), other, odd.clone()).map(|_| ());
        assert_eq!(named(made.unwrap_err()), want);
        let o = CopyOptions::default().with_store(odd.clone());
        let copied = copy_store(p.clone(), at, other, o).map(|_| ());
        assert_eq!(named(copied.unwrap_err()), want);
        let o = StoreSinkOptions::default().with_store(odd);
        let sunk = store_sink(p.clone(), other, o).map(|_| ());
        assert_eq!(named(sunk.unwrap_err()), want);
        // Refused before anything was made.
        assert!(p.open_dir(other, false).is_err());
    }
    let deepest = u64::from(store_io_engine::MAX_DEPTH);
    for depth in [0, store_io_engine::MAX_DEPTH + 1] {
        let sub = s.submitter(SubmitterConfig::default().with_depth(depth));
        let want = ("depth", u64::from(depth), (1, deepest), None);
        assert_eq!(named(sub.map(|_| ()).unwrap_err()), want);
    }
    let cap = RegionOptions::default().with_size(2).with_max_size(1);
    assert_eq!(
        named(cap.validate().unwrap_err()),
        ("max_size", 1, (2, u64::MAX), None)
    );
    let shadow = |o| named(s.provision_shadow_region_with("sh", o).unwrap_err());
    assert_eq!(
        shadow(ShadowOptions::new(0)),
        ("pages", 0, (1, u64::from(u32::MAX)), None)
    );
    let block = s.report().block_size;
    assert_eq!(
        shadow(ShadowOptions::new(1).with_page_size(5000)),
        ("page_size", 5000, (block, 1 << 20), Some("a power of two"))
    );
    let r = s.provision_append_region("log", 1 << 20).unwrap();
    let stream = |o| named(r.read_stream_with(0..0, o).map(|_| ()).unwrap_err());
    let o = StreamOptions::default;
    assert_eq!(stream(o().with_depth(0)), ("depth", 0, (1, deepest), None));
    assert_eq!(stream(o().with_lend(0)), ("lend", 0, (1, deepest), None));
    assert_eq!(
        stream(o().with_depth(1).with_lend(0)),
        ("lend", 0, (1, u64::MAX), None)
    );
    let d = DirectoryOptions::default().with_open_budget(0);
    let opened = Directory::open(p, Path::new("d"), &d).map(|_| ());
    assert_eq!(
        named(opened.unwrap_err()),
        ("open_budget", 0, (1, u64::MAX), None)
    );
}
