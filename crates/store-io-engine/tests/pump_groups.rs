//! Writes submitted in groups, as on Linux's io_uring (`Queue::gathers`):
//! what is held is written once, in full, or never, and never reported as
//! the other.

#![allow(clippy::unwrap_used)]

use std::path::Path;

use store_io_core::error::{Error, Op, OsError, OsErrorSource};
use store_io_engine::{PageRegion, Store, StoreOptions};
use store_io_sim::{SimConfig, SimPlatform};

const B: usize = 4096;
const EIO: OsError = OsError {
    code: 5,
    source: OsErrorSource::Sim,
};

/// A store of 64 operations a queue, on queues that take groups, and a page
/// region full of zeros.
fn fixture(seed: u64) -> (SimPlatform, PageRegion<SimPlatform>) {
    let mut cfg = SimConfig::volatile(seed);
    cfg.inline = false;
    let p = SimPlatform::new(cfg);
    let opts = StoreOptions::default().with_queues(1).with_queue_depth(64);
    let s = Store::create(p.clone(), Path::new("/db"), opts).unwrap();
    let pages = s.provision_page_region("pages", 4 << 20).unwrap();
    p.with_world(|w| w.set_gathers(true));
    (p, pages)
}

/// Page `i`'s new bytes.
fn page(i: usize) -> Vec<u8> {
    vec![(i % 250) as u8 + 1; B]
}

/// Commits pages `0..n` in one batch, one block each.
fn commit(pages: &PageRegion<SimPlatform>, n: usize) -> Result<(), Error> {
    let mut b = pages.batch();
    for i in 0..n {
        b.write(pages.pos((i * B) as u64)?, &page(i))?;
    }
    b.commit().map(|_| ())
}

/// How many of the pages `0..n` hold their new bytes; every other one holds
/// its old bytes whole.
fn written(pages: &PageRegion<SimPlatform>, n: usize) -> usize {
    let mut new = 0;
    for i in 0..n {
        let mut got = vec![0u8; B];
        let _n = pages
            .read(pages.pos((i * B) as u64).unwrap(), &mut got)
            .unwrap();
        if got == page(i) {
            new += 1;
        } else {
            assert_eq!(got, vec![0u8; B], "page {i}");
        }
    }
    new
}

fn groups(p: &SimPlatform) -> Vec<usize> {
    p.with_world(|w| w.groups().to_vec())
}

/// At most 32 writes and 128 KiB go together, and a larger write alone.
#[test]
fn test_pages_go_in_groups_of_at_most_32_and_128_kib() {
    let (p, pages) = fixture(9501);
    let submits = p.with_world(|w| w.write_submits());
    commit(&pages, 100).unwrap();
    let got = groups(&p);
    assert_eq!(got[..2], [32, 32], "{got:?}");
    assert_eq!(got.iter().sum::<usize>(), 100, "{got:?}");
    assert_eq!(p.with_world(|w| w.write_submits()) - submits, 100);
    assert_eq!(written(&pages, 100), 100);

    // 48 KiB each: two are 96 KiB, a third would be more than 128.
    let before = groups(&p).len();
    let mut b = pages.batch();
    for i in 0..5 {
        let at = pages.pos((i * 48) << 10).unwrap();
        b.write(at, &vec![7u8; 48 << 10]).unwrap();
    }
    let _r = b.commit().unwrap();
    assert_eq!(groups(&p)[before..], [2, 2, 1]);

    // Each piece of a large write goes at once.
    let before = groups(&p).len();
    let _t = pages
        .write(pages.pos(0).unwrap(), &vec![8u8; 3 << 20])
        .unwrap();
    assert_eq!(groups(&p)[before..], [1, 1, 1]);
}

/// A queue that takes no groups is never asked for one.
#[test]
fn test_a_queue_without_groups_gets_one_write_at_a_time() {
    let (p, pages) = fixture(9502);
    p.with_world(|w| w.set_gathers(false));
    commit(&pages, 40).unwrap();
    assert!(groups(&p).is_empty());
    assert_eq!(written(&pages, 40), 40);
}

/// The system takes part of a group: the rest goes with a later one, every
/// page once.
#[test]
fn test_what_a_group_leaves_goes_later_and_once() {
    for left in [1, 5, 31] {
        let (p, pages) = fixture(9503);
        let submits = p.with_world(|w| w.write_submits());
        p.with_world(|w| w.leave_of_groups(left, None));
        commit(&pages, 48).unwrap();
        assert_eq!(groups(&p)[0], 32 - left);
        assert_eq!(p.with_world(|w| w.write_submits()) - submits, 48, "{left}");
        assert_eq!(written(&pages, 48), 48);
    }
}

/// The system takes none of the first group for the moment, with nothing in
/// flight whose completion could be waited for: the batch still ends.
#[test]
fn test_a_first_group_left_whole_still_ends() {
    let (p, pages) = fixture(9504);
    let submits = p.with_world(|w| w.write_submits());
    p.with_world(|w| w.leave_of_groups(32, None));
    commit(&pages, 48).unwrap();
    assert_eq!(groups(&p)[0], 0);
    assert_eq!(p.with_world(|w| w.write_submits()) - submits, 48);
    assert_eq!(written(&pages, 48), 48);
}

/// Refused before any write went: nothing written, nothing poisoned, and
/// the store works on.
#[test]
fn test_a_first_group_refused_is_nothing_written() {
    let (p, pages) = fixture(9505);
    p.with_world(|w| w.leave_of_groups(32, Some(EIO)));
    let e = commit(&pages, 48).unwrap_err();
    assert!(
        matches!(e, Error::Io { op: Op::Write, raw, .. } if raw == EIO),
        "{e:?}"
    );
    assert_eq!(written(&pages, 48), 0);
    // Nor do they go with the next batch.
    let submits = p.with_world(|w| w.write_submits());
    commit(&pages, 48).unwrap();
    assert_eq!(p.with_world(|w| w.write_submits()) - submits, 48);
    assert_eq!(written(&pages, 48), 48);
}

/// Refused with others already gone, within a group or after one: unknown,
/// never "nothing written", and no held page follows.
#[test]
fn test_a_refusal_after_others_went_is_unknown_and_nothing_follows() {
    for (whole, taken) in [(0, 20), (1, 0), (1, 11)] {
        let (p, pages) = fixture(9506);
        p.with_world(|w| {
            if whole == 1 {
                w.leave_of_groups(0, None);
            }
            w.leave_of_groups(32 - taken, Some(EIO));
        });
        let e = commit(&pages, 100).unwrap_err();
        assert!(
            matches!(e, Error::DurabilityUnknown { op: Op::Write, .. }),
            "{e:?}"
        );
        assert_eq!(written(&pages, 100), whole * 32 + taken);
        assert!(matches!(commit(&pages, 1), Err(Error::Poisoned { .. })));
    }
}

/// The same where the queue refuses one write inside a group.
#[test]
fn test_a_write_refused_inside_a_group_ends_the_batch_there() {
    let (p, pages) = fixture(9507);
    p.with_world(|w| {
        let next = w.write_submits() + 10;
        w.faults_mut().fail_submit = Some((next, 5));
    });
    let e = commit(&pages, 100).unwrap_err();
    assert!(
        matches!(e, Error::DurabilityUnknown { op: Op::Write, .. }),
        "{e:?}"
    );
    assert_eq!(written(&pages, 100), 9);
}

/// Every buffer of a refused batch is back in the pool: as many batches as
/// one likes can fail so.
#[test]
fn test_held_buffers_come_back_after_a_refusal() {
    let (p, pages) = fixture(9508);
    for _ in 0..50 {
        p.with_world(|w| w.leave_of_groups(32, Some(EIO)));
        let _e = commit(&pages, 60).unwrap_err();
    }
    commit(&pages, 60).unwrap();
    assert_eq!(written(&pages, 60), 60);
}
