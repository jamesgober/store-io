//! What a region's handle says of itself, and the option values a store
//! does not take as given.

#![allow(clippy::unwrap_used)]
#![allow(deprecated)] // `StoreReport::adjusted`, until 1.0

use std::path::Path;

use store_io_engine::{Store, StoreOptions, SubmitterConfig};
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
