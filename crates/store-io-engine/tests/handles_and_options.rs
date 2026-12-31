//! What a region's handle says of itself, and the option values a store
//! does not take as given.

#![allow(clippy::unwrap_used)]
#![allow(deprecated)] // `StoreReport::adjusted`, until 1.0

use std::path::Path;

use store_io_core::error::{Error, NotWrittenCause};
use store_io_engine::{
    Directory, DirectoryOptions, RegionOptions, ShadowOptions, Store, StoreOptions, StreamOptions,
    SubmitterConfig,
};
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

/// A value outside its range is used as the nearest one inside, and the
/// report says so, by name, on a create and on an open.
#[test]
fn test_the_report_names_every_option_used_otherwise_than_given() {
    let p = SimPlatform::new(SimConfig::volatile(9402));
    let at = Path::new("s");
    let mut wrong = small()
        .with_max_io(4096)
        .with_queue_depth(0)
        .with_flushes_in_flight(9)
        .with_log2_table_slot(30);
    wrong.buffers_per_class = 1;
    wrong.max_write = usize::MAX;
    let listed = |s: &Store<SimPlatform>| -> Vec<(&'static str, u64, u64)> {
        let all = &s.report().adjusted;
        all.iter().map(|a| (a.option, a.given, a.used)).collect()
    };
    let open_time = [
        ("max_io", 4096, 128 << 10),
        ("max_write", usize::MAX as u64, 1 << 30),
        ("buffers_per_class", 1, 4),
        ("queue_depth", 0, 1),
        ("flushes_in_flight", 9, 4),
    ];
    // The table slot's size is a create's alone.
    let made = [&[("log2_table_slot", 30, 16)], &open_time[..]].concat();
    // Without the gigabyte buffers `max_write` then asks for.
    wrong.large_buffers = 0;
    let s = Store::create(p.clone(), at, wrong.clone()).unwrap();
    assert_eq!(listed(&s), made);
    let text = s.report().to_string();
    assert!(
        text.contains("option           max_io is 4096, outside 131072 to 1073741824: 131072 used"),
        "{text}"
    );
    drop(s);
    let s = Store::open(p.clone(), at, wrong).unwrap();
    assert_eq!(listed(&s), open_time);
    drop(s);
    // The edges, and a value rounded up, are taken as given.
    let mut right = small()
        .with_max_io(3 << 20)
        .with_queue_depth(1)
        .with_flushes_in_flight(4)
        .with_log2_table_slot(16);
    right.buffers_per_class = 4;
    let s = Store::create(p, Path::new("t"), right).unwrap();
    assert!(s.report().adjusted.is_empty(), "{:?}", s.report().adjusted);
    assert!(!s.report().to_string().contains("option  "));
}

/// The defaults are inside every range.
#[test]
fn test_the_default_options_are_used_as_they_are() {
    let p = SimPlatform::new(SimConfig::volatile(9403));
    let s = Store::create(p, Path::new("s"), StoreOptions::default()).unwrap();
    assert!(s.report().adjusted.is_empty());
}

#[test]
fn test_a_submitter_says_how_many_operations_it_takes() {
    let p = SimPlatform::new(SimConfig::volatile(9404));
    let s = Store::create(p, Path::new("s"), small()).unwrap();
    for (given, used) in [
        (0, 1),
        (1, 1),
        (7, 7),
        (u32::MAX, store_io_engine::MAX_DEPTH),
    ] {
        let sub = s
            .submitter(SubmitterConfig::default().with_depth(given))
            .unwrap();
        assert_eq!(sub.depth(), used, "{given}");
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
    let paced = [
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
    let deepest = u64::from(store_io_engine::MAX_DEPTH);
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
