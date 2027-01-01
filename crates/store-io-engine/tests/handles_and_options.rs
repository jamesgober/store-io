//! What a region's handle says of itself, and the option values a store
//! does not take as given.

#![allow(clippy::unwrap_used)]
#![allow(deprecated)] // `StoreReport::adjusted`, until 1.0

use std::path::Path;

use store_io_core::IoClass;
use store_io_core::error::{Error, NotWrittenCause};
use store_io_engine::{
    Chunk, CopyOptions, Directory, DirectoryOptions, ExportHeader, ExportOptions, ExportSink,
    RegionInfo, RegionOptions, ScanOptions, ShadowOptions, SinkError, Store, StoreOptions,
    StreamOptions, SubmitterConfig, copy_store,
};
use store_io_sim::{SimConfig, SimPlatform};

/// The buffers a stream may hold in a store with [`small`]'s options: half
/// of `buffers_per_class`.
const CAP: u64 = 32;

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
        (o.name, o.given, o.allowed, o.note)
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
            small().with_background_io(0),
            ("background_io", 0, (4096, 256 << 10), pieces),
        ),
        (
            small().with_background_io(512 << 10),
            ("background_io", 512 << 10, (4096, 256 << 10), pieces),
        ),
        (
            small().with_background_unpaced(65),
            ("background_unpaced", 65, (1, 64), None),
        ),
        (
            small().with_background_unpaced(0),
            ("background_unpaced", 0, (1, 64), None),
        ),
        (
            small().with_commit_quiet(us(999)),
            ("commit_quiet", 999_000, (1_000_000, u64::MAX), ns),
        ),
        (
            small().with_background_depth_max(9),
            ("background_depth_max", 9, (1, 8), None),
        ),
        (
            small().with_background_depth_max(0),
            ("background_depth_max", 0, (1, 8), None),
        ),
    ];
    let at = Path::new("s");
    let s = Store::create(p.clone(), at, small()).unwrap();
    for (opts, want) in paced {
        let other = Path::new("other");
        let made = Store::create(p.clone(), other, opts.clone()).map(|_| ());
        assert_eq!(named(made.unwrap_err()), want);
        let opened = Store::open_readonly(p.clone(), at, opts.clone()).map(|_| ());
        assert_eq!(named(opened.unwrap_err()), want);
        let opened = Store::open(p.clone(), at, opts.clone()).map(|_| ());
        assert_eq!(named(opened.unwrap_err()), want);
        let copied = copy_store(
            p.clone(),
            at,
            other,
            CopyOptions::default().with_store(opts),
        );
        assert_eq!(named(copied.unwrap_err()), want);
    }
    let cap = RegionOptions::default().with_size(2).with_max_size(1);
    assert_eq!(
        named(cap.validate().unwrap_err()),
        ("max_size", 1, (2, u64::MAX), None)
    );
    for made in [
        s.provision_append_region_with("r", cap.clone()).map(|_| ()),
        s.provision_page_region_with("r", cap.clone()).map(|_| ()),
    ] {
        assert_eq!(
            named(made.unwrap_err()),
            ("max_size", 1, (2, u64::MAX), None)
        );
    }
    let shadow = |o| named(s.provision_shadow_region_with("sh", o).unwrap_err());
    assert_eq!(
        shadow(ShadowOptions::new(0)),
        ("pages", 0, (1, u64::MAX), None)
    );
    let block = s.report().block_size;
    assert_eq!(
        shadow(ShadowOptions::new(1).with_page_size(5000)),
        ("page_size", 5000, (block, 1 << 20), Some("a power of two"))
    );
    let r = s.provision_append_region("log", 1 << 20).unwrap();
    let stream = |o| named(r.read_stream_with(0..0, o).map(|_| ()).unwrap_err());
    // `small`'s pool lends a stream CAP buffers: one given alone counts
    // twice, and one buffer is the stream's own.
    let (one, both) = ((1, (CAP - 1) / 2), (1, CAP - 2));
    let o = StreamOptions::default;
    for n in [0, one.1 + 1, 5000] {
        let given = n as usize;
        assert_eq!(stream(o().with_depth(given)), ("depth", n, one, None));
        assert_eq!(stream(o().with_lend(given)), ("lend", n, one, None));
    }
    for n in [0, both.1 + 1] {
        let given = n as usize;
        let (depth, lend) = (("depth", n, both, None), ("lend", n, both, None));
        assert_eq!(stream(o().with_depth(given).with_lend(1)), depth);
        assert_eq!(stream(o().with_depth(1).with_lend(given)), lend);
        // Both wrong: the depth is looked at first.
        assert_eq!(stream(o().with_depth(given).with_lend(given)), depth);
    }
    // What is named as allowed is taken.
    let most = one.1 as usize;
    drop(r.read_stream_with(0..0, o().with_depth(most)).unwrap());
    drop(r.read_stream_with(0..0, o().with_lend(most)).unwrap());
    let most = both.1 as usize;
    drop(
        r.read_stream_with(0..0, o().with_depth(most).with_lend(1))
            .unwrap(),
    );
    let mut sink = NoSink;
    let exported = s.export_with(&mut sink, ExportOptions::default().with_depth(0));
    assert_eq!(named(exported.unwrap_err().error), ("depth", 0, one, None));
    let d = DirectoryOptions::default().with_open_budget(0);
    let opened = Directory::open(p, Path::new("d"), &d).map(|_| ());
    assert_eq!(
        named(opened.unwrap_err()),
        ("open_budget", 0, (1, u64::MAX), None)
    );
}

/// A sink no refused export reaches.
struct NoSink;

impl ExportSink for NoSink {
    fn begin(&mut self, _: &ExportHeader) -> Result<(), SinkError> {
        Err(SinkError::Refused)
    }
    fn region(&mut self, _: &RegionInfo) -> Result<(), SinkError> {
        Err(SinkError::Refused)
    }
    fn data(&mut self, _: Chunk) -> Result<(), SinkError> {
        Err(SinkError::Refused)
    }
    fn end_region(&mut self) -> Result<(), SinkError> {
        Err(SinkError::Refused)
    }
    fn finish(&mut self) -> Result<(), SinkError> {
        Err(SinkError::Refused)
    }
}

/// Where no number alone is at fault, no option is named, and the text says
/// what is wrong.
#[test]
fn test_a_refusal_over_no_one_number_says_so_in_words() {
    let p = SimPlatform::new(SimConfig::volatile(9406));
    let s = Store::create(p, Path::new("s"), small()).unwrap();
    let r = s.provision_append_region("log", 1 << 20).unwrap();
    let words = |e: Error| -> String {
        let Error::NotWritten { cause, ctx } = &e else {
            panic!("{e:?}")
        };
        assert_eq!(*cause, NotWrittenCause::InvalidOptions);
        assert_eq!(ctx.option(), None, "{e}");
        e.to_string()
    };
    let o = StreamOptions::default;
    let stream = |o| words(r.read_stream_with(0..0, o).map(|_| ()).unwrap_err());
    // Each fits, together they do not.
    let most = CAP as usize - 2;
    let over = stream(o().with_depth(most).with_lend(2));
    assert!(over.contains("depth and lend together"), "{over}");
    let class = stream(o().with_class(IoClass::Commit));
    assert!(class.contains("class is Background or Read"), "{class}");
    let opts = ScanOptions::default().with_class(IoClass::Commit);
    let scanned = r.scan_with(0, opts, |_| std::ops::ControlFlow::Continue(()));
    let class = words(scanned.unwrap_err());
    assert!(class.contains("class is Background or Read"), "{class}");
    let none = words(s.provision_page_region_default("d").unwrap_err());
    assert!(none.contains("no region_defaults"), "{none}");
    for (regions, says) in [
        (Vec::new(), "list of regions is empty"),
        (vec!["log", "log"], "named twice"),
        (vec!["gone"], "no region's"),
    ] {
        let regions = regions.into_iter().map(str::to_owned).collect();
        let opts = ExportOptions::default().with_regions(regions);
        let e = words(s.export_with(&mut NoSink, opts).unwrap_err().error);
        assert!(e.contains(says), "{e}");
    }
    // A region claimed for combining takes no append of its own.
    let held = r.combining().unwrap();
    let _ = words(r.append_durable(b"x").unwrap_err());
    drop(held);
}
