//! `StoreOptions`' builders: each sets its own field and no other.

use std::sync::Arc;
use std::time::Duration;

use store_io_core::decide::Trust;
use store_io_engine::{NumaPolicy, RegionOptions, Registrar, StoreOptions};
use store_io_platform::LinuxTier;

/// A registrar that does nothing.
struct Deaf;

impl Registrar for Deaf {}

/// Every line of the options' `Debug` output (one per field at least) that
/// differs from the default's.
fn changed(o: &StoreOptions) -> Vec<String> {
    let (a, b) = (format!("{:#?}", StoreOptions::default()), format!("{o:#?}"));
    b.lines()
        .filter(|l| !a.lines().any(|m| m == *l))
        .map(|l| l.trim().trim_end_matches(',').to_owned())
        .collect()
}

#[test]
fn test_each_builder_sets_its_own_field_only() {
    let d = StoreOptions::default;
    let cases = [
        (
            d().with_block_size(8192),
            vec!["block_size: Some(", "8192", ")"],
        ),
        (d().with_log2_table_slot(15), vec!["log2_table_slot: 15"]),
        (d().with_max_io(2 << 20), vec!["max_io: 2097152"]),
        (d().with_buffers_per_class(9), vec!["buffers_per_class: 9"]),
        (d().with_max_write(8 << 20), vec!["max_write: 8388608"]),
        (d().with_large_buffers(3), vec!["large_buffers: 3"]),
        (d().with_queues(5), vec!["queues: 5"]),
        (d().with_queue_depth(7), vec!["queue_depth: 7"]),
        (
            d().with_submit_pool_threads(2),
            vec!["submit_pool_threads: 2"],
        ),
        (
            d().with_append_window(1 << 20),
            vec!["append_window: 1048576"],
        ),
        (d().with_keyed_fill(true), vec!["keyed_fill: true"]),
        (
            d().with_linux_tier(LinuxTier::Sync),
            vec!["linux_tier: Sync"],
        ),
        (d().with_register_file(false), vec!["register_file: false"]),
        (d().with_flushes_in_flight(2), vec!["flushes_in_flight: 2"]),
        (d().with_region_capacity(400), vec!["region_capacity: 400"]),
        (d().with_container_format(1), vec!["container_format: 1"]),
        (d().with_background_io(4096), vec!["background_io: 4096"]),
        (
            d().with_background_unpaced(4),
            vec!["background_unpaced: 4"],
        ),
        (
            d().with_background_pacing(false),
            vec!["background_pacing: false"],
        ),
        (
            d().with_commit_quiet(Duration::from_secs(9)),
            vec!["commit_quiet: 9s"],
        ),
        (
            d().with_background_autotune(true),
            vec!["background_autotune: true"],
        ),
        (
            d().with_background_depth_max(6),
            vec!["background_depth_max: 6"],
        ),
        (
            d().with_trust(Trust::default().with_override_refusal(true)),
            vec!["override_refusal: true"],
        ),
        (
            d().with_numa(NumaPolicy::DeviceNode),
            vec!["numa: DeviceNode"],
        ),
        (
            d().with_registrar(Arc::new(Deaf)),
            vec!["registrar: Some(", "Registrar", ")"],
        ),
    ];
    for (o, want) in cases {
        assert_eq!(changed(&o), want);
    }
    // Its value prints on many lines: the field, and no other field's line.
    let o = d().with_region_defaults(RegionOptions::default().with_size(1 << 20));
    assert!(o.region_defaults.is_some());
    let mut back = o;
    back.region_defaults = None;
    assert!(changed(&back).is_empty());
}

/// The options, and every options type holding them, cross `catch_unwind`
/// as in 0.6, though they may hold a `dyn Registrar`.
#[test]
fn test_the_options_are_unwind_safe() {
    fn unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
    unwind_safe::<StoreOptions>();
    unwind_safe::<store_io_engine::CopyOptions>();
    unwind_safe::<store_io_engine::ImportOptions>();
    unwind_safe::<store_io_engine::StoreSinkOptions>();
    unwind_safe::<store_io_engine::FileSinkOptions>();
    unwind_safe::<store_io_engine::FileSourceOptions>();
}

/// Each `with_*` of the other options types sets its own field.
#[test]
fn test_the_other_options_builders_set_their_fields() {
    use store_io_engine::{
        CopyOptions, ExportOptions, FileSinkOptions, FileSourceOptions, ImportOptions,
        StoreSinkOptions,
    };
    let store = StoreOptions::default().with_queues(7);
    let c = CopyOptions::default()
        .with_store(store.clone())
        .with_accept_stale_pages(true);
    assert_eq!((c.store.queues, c.accept_stale_pages), (7, true));
    let e = ExportOptions::default()
        .with_regions(vec!["a".to_owned()])
        .with_depth(3)
        .with_accept_stale_pages(true);
    assert_eq!(e.regions.as_deref(), Some(&["a".to_owned()][..]));
    assert_eq!((e.depth, e.accept_stale_pages), (Some(3), true));
    let f = FileSinkOptions::default()
        .with_store(store.clone())
        .with_sync_batch(9);
    assert_eq!((f.store.queues, f.sync_batch), (7, 9));
    let i = ImportOptions::default().with_store(store.clone());
    let k = StoreSinkOptions::default().with_store(store.clone());
    let r = FileSourceOptions::default().with_store(store);
    assert_eq!((i.store.queues, k.store.queues, r.store.queues), (7, 7, 7));
}

/// Each `with_*` of the region, shadow, scan, stream, directory and swap
/// options sets its own field, which the getter of the plain name returns.
#[test]
fn test_the_region_and_stream_options_builders_set_their_fields() {
    use store_io_core::IoClass;
    use store_io_engine::{DirectoryOptions, ScanOptions, ShadowOptions, StreamOptions};

    let r = RegionOptions::default().with_size(5).with_max_size(9);
    assert_eq!((r.size(), r.max_size()), (5, Some(9)));
    let s = ShadowOptions::new(3).with_page_size(8192).with_reserve(17);
    assert_eq!(
        (s.pages(), s.page_size(), s.reserve()),
        (3, Some(8192), Some(17))
    );
    assert_eq!(s.with_pages(4).pages(), 4);
    let c = ScanOptions::default();
    assert_eq!(c.class(), IoClass::Background);
    assert_eq!(c.with_class(IoClass::Read).class(), IoClass::Read);
    let c = StreamOptions::default();
    assert_eq!(
        (c.class(), c.depth(), c.lend()),
        (IoClass::Background, None, None)
    );
    let c = c.with_class(IoClass::Read).with_depth(2).with_lend(3);
    assert_eq!(
        (c.class(), c.depth(), c.lend()),
        (IoClass::Read, Some(2), Some(3))
    );

    let d = DirectoryOptions::default();
    assert!(!d.create, "nothing is created unasked");
    assert_eq!(d.trust, Trust::default());
    assert_eq!((d.open_budget, d.max_object), (64, 16 << 20));
    let trust = Trust::default().with_override_refusal(true);
    let d = d
        .with_create(true)
        .with_trust(trust.clone())
        .with_open_budget(2)
        .with_max_object(7);
    assert_eq!((d.create, d.trust), (true, trust));
    assert_eq!((d.open_budget, d.max_object), (2, 7));
}

/// A swap asks nothing of the copy but no losses, unless told.
#[test]
fn test_the_swap_options_default_accepts_no_losses() {
    use store_io_engine::SwapOptions;
    let s = SwapOptions::default();
    assert!(s.expect.is_none() && !s.accept_losses);
    let s = s.with_accept_losses(true);
    assert!(s.expect.is_none() && s.accept_losses);
}
