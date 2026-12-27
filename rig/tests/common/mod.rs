//! The simulated site.

use std::path::PathBuf;

use store_io_core::decide::Trust;
use store_io_engine::StoreOptions;
use store_io_rig::agent::Site;
use store_io_sim::SimPlatform;

fn opts() -> StoreOptions {
    StoreOptions::default()
        .with_queues(2)
        .with_buffers_per_class(8)
        .with_region_capacity(64)
        .with_trust(Trust::default().with_override_refusal(true))
}

pub(crate) fn site(p: &SimPlatform) -> Site<SimPlatform> {
    Site {
        platform: p.clone(),
        root: PathBuf::from("/s"),
        opts: opts(),
    }
}
