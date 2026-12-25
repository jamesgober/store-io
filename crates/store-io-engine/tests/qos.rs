//! Device pacing wired into the store (PLANNING R5.4; V3c1): every store
//! joins its device's group when it opens; a commit-class barrier's entry,
//! and on a power-safe store a `dsync` write, marks the group's commits
//! active; a hold keeps them active; the pacing options are checked.

#![allow(clippy::unwrap_used, unused_results)]

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use store_io_core::IoClass;
use store_io_core::error::{Error, NotWrittenCause};
use store_io_core::identity::{DeviceId, DeviceIdentity, DeviceNode};
use store_io_engine::completion::{Completion, Rejected};
use store_io_engine::{
    AppendRegion, CONTAINER, CopyOptions, ScanItem, ScanOptions, Store, StoreOptions,
    SubmitterConfig, WriteMode, copy_store,
};
use store_io_platform::Platform;
use store_io_sim::world::TraceEvent;
use store_io_sim::{DeviceKind, SimConfig, SimPlatform};

const SECOND: u64 = 1_000_000_000;

/// A world of two devices (the second `second`, with `/b` on it), each
/// given a complete identity of its own and its own file-system device.
fn two_devices(seed: u64, second: DeviceKind) -> SimPlatform {
    let cfg = match second {
        DeviceKind::PowerSafe => SimConfig::power_safe(seed),
        DeviceKind::VolatileCache => SimConfig::volatile(seed),
    };
    let p = SimPlatform::new(cfg.with_device(second));
    p.with_world(|w| w.place("/b", 1));
    // Any store's evidence, as the simulator's probe reports it.
    let ev = Store::create(p.clone(), Path::new("/probe"), StoreOptions::default())
        .unwrap()
        .report()
        .evidence
        .clone();
    for d in 0..2 {
        let mut e = ev.clone();
        e.device.identity = DeviceIdentity {
            devices: vec![DeviceId::node(DeviceNode::Sim { device: d as u32 })],
            complete: true,
        };
        e.fs.device = Some((p.identity_scope() << 16) | d as u64);
        p.with_world(|w| w.set_device_evidence(d, Some(e)));
    }
    p
}

fn create(p: &SimPlatform, dir: &str) -> Store<SimPlatform> {
    Store::create(p.clone(), Path::new(dir), StoreOptions::default()).unwrap()
}

/// A durable append and its barrier, in a region of its own (never one a
/// test's background writes go to: its `sync_through` would wait for them,
/// and they are reaped only by the test's own thread).
fn commit(s: &Store<SimPlatform>) {
    let r = match s.append_region("commits") {
        Ok(r) => r,
        Err(_) => s.provision_append_region("commits", 1 << 20).unwrap(),
    };
    let t = r.append(&[7u8; 4096]).unwrap();
    let _receipt = r.sync_through(&t).unwrap();
}

/// The byte at `i` of an operation seeded `seed`: every 4 KiB block of a
/// 1 MiB operation differs, so a piece landing at another offset (or two
/// swapped) never reads back right.
fn byte_at(i: usize, seed: u8) -> u8 {
    ((i / 4096) as u8).wrapping_mul(37) ^ (i as u8) ^ seed
}

fn pattern(buf: &mut [u8], seed: u8) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b = byte_at(i, seed);
    }
}

fn is_pattern(back: &[u8], seed: u8) -> bool {
    back.iter().enumerate().all(|(i, &b)| b == byte_at(i, seed))
}

fn advance(p: &SimPlatform, ns: u64) {
    p.with_world(|w| w.advance_clock_ns(ns));
}

#[test]
fn test_a_commit_paces_its_device_and_not_another() {
    let p = two_devices(1, DeviceKind::VolatileCache);
    let (a, a2, b) = (create(&p, "/a"), create(&p, "/a2"), create(&p, "/b"));
    // Give every store's seed time to pass (none is unknown: no seed).
    advance(&p, 6 * SECOND);
    assert!(!a.qos().active && !b.qos().active);
    commit(&a);
    assert!(a.qos().active && a2.qos().active, "the device's stores");
    assert!(!b.qos().active, "another device is quiet");
    assert_eq!(a.qos().members, 2);
    assert!(!a.qos().unknown);
    advance(&p, 6 * SECOND);
    assert!(!a2.qos().active, "past commit_quiet");
}

#[test]
fn test_a_read_only_open_joins_its_device_s_group() {
    let p = two_devices(2, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    commit(&a);
    drop(a);
    let ro = Store::open_readonly(p.clone(), Path::new("/a"), StoreOptions::default()).unwrap();
    let w = create(&p, "/a3");
    advance(&p, 6 * SECOND);
    commit(&w);
    assert!(
        ro.qos().active,
        "a read-only store is paced by its device too"
    );
}

#[test]
fn test_a_power_safe_store_s_dsync_writes_mark_activity() {
    let p = two_devices(3, DeviceKind::PowerSafe);
    let a = create(&p, "/a");
    advance(&p, 6 * SECOND);
    assert!(!a.qos().active);
    // No barrier flushes on a power-safe store: the write itself counts.
    let r = a.provision_append_region("log", 1 << 20).unwrap();
    advance(&p, 6 * SECOND);
    let _t = r.append(&[1u8; 4096]).unwrap();
    assert!(
        a.qos().active,
        "a dsync write is a commit on a power-safe store"
    );
}

#[test]
fn test_a_power_safe_store_s_page_writes_mark_activity() {
    // A one-block page write: one write, performed at once on an inline
    // queue (`STORE_IO_SIM_INLINE`), else through the pump.
    let p = two_devices(11, DeviceKind::PowerSafe);
    let a = create(&p, "/a");
    let pages = a.provision_page_region("pages", 1 << 20).unwrap();
    advance(&p, 6 * SECOND);
    assert!(!a.qos().active);
    let _t = pages.write(pages.pos(0).unwrap(), &[3u8; 4096]).unwrap();
    assert!(a.qos().active, "a dsync page write is a commit");
}

#[test]
fn test_a_power_safe_store_s_submitter_writes_mark_activity() {
    let p = two_devices(9, DeviceKind::PowerSafe);
    let a = create(&p, "/a");
    let r = a.provision_append_region("log", 1 << 20).unwrap();
    let mut sub = a.submitter(SubmitterConfig::default()).unwrap();
    advance(&p, 6 * SECOND);
    assert!(!a.qos().active);
    let buf = sub.take_buf(4096).unwrap();
    sub.append(&r, buf, WriteMode::Durable, 1).unwrap();
    assert!(a.qos().active, "a Submitter's dsync write is a commit");
    let _done = sub.wait(1).unwrap().count();
}

#[test]
fn test_a_store_on_a_memory_file_system_is_never_paced() {
    let p = two_devices(10, DeviceKind::VolatileCache);
    // Made outside the world's lock (a store's I/O takes it).
    let mut ev = Store::create(p.clone(), Path::new("/m0"), StoreOptions::default())
        .unwrap()
        .report()
        .evidence
        .clone();
    ev.fs.kind = store_io_core::evidence::FsKind::Tmpfs;
    p.with_world(|w| w.set_device_evidence(1, Some(ev)));
    // tmpfs is no durable device: created under the labelled override.
    let mut o = StoreOptions::default();
    o.trust.override_refusal = true;
    let m = Store::create(p.clone(), Path::new("/b/m"), o).unwrap();
    let a = create(&p, "/a");
    advance(&p, 6 * SECOND);
    commit(&m);
    let q = m.qos();
    assert!(!q.paced && !q.active && q.members == 1, "{q:?}");
    assert!(!a.qos().active, "a memory store's commits pace nobody");
}

#[test]
fn test_a_hold_keeps_the_device_active_until_dropped() {
    let p = two_devices(4, DeviceKind::VolatileCache);
    let (a, a2) = (create(&p, "/a"), create(&p, "/a2"));
    advance(&p, 6 * SECOND);
    let h = a.commit_hold();
    assert!(a2.qos().active);
    advance(&p, 600 * SECOND);
    assert!(a2.qos().active, "a hold needs no commit and never expires");
    drop(h);
    assert!(!a2.qos().active);
}

#[test]
fn test_stores_of_two_worlds_never_share_a_group() {
    let p = two_devices(5, DeviceKind::VolatileCache);
    let q = two_devices(6, DeviceKind::VolatileCache);
    let (a, x) = (create(&p, "/a"), create(&q, "/a"));
    advance(&p, 6 * SECOND);
    advance(&q, 6 * SECOND);
    commit(&a);
    assert!(
        a.qos().active && !x.qos().active,
        "identical identities, other world"
    );
    assert_eq!(x.qos().members, 1);
}

#[test]
fn test_stores_with_unknown_identities_are_paced_by_their_world() {
    // The simulator's default: no identity, no file-system device read.
    let p = SimPlatform::new(SimConfig::volatile(7));
    let a = create(&p, "/a");
    assert!(a.qos().unknown, "{:?}", a.report().evidence.device.identity);
}

#[test]
fn test_pacing_options_out_of_range_are_refused() {
    let p = SimPlatform::new(SimConfig::volatile(8));
    let bad = [
        StoreOptions {
            background_io: 4095,
            ..StoreOptions::default()
        },
        StoreOptions {
            background_io: 6000,
            ..StoreOptions::default()
        },
        StoreOptions {
            background_io: 512 << 10,
            ..StoreOptions::default()
        },
        StoreOptions {
            background_io: 0,
            ..StoreOptions::default()
        },
        StoreOptions {
            background_unpaced: 0,
            ..StoreOptions::default()
        },
        StoreOptions {
            background_unpaced: 65,
            ..StoreOptions::default()
        },
        StoreOptions {
            commit_quiet: Duration::from_micros(999),
            ..StoreOptions::default()
        },
        StoreOptions {
            background_depth_max: 0,
            ..StoreOptions::default()
        },
        StoreOptions {
            background_depth_max: 9,
            ..StoreOptions::default()
        },
    ];
    for opts in bad {
        let e = Store::create(p.clone(), Path::new("/x"), opts.clone()).map(|_| ());
        assert!(
            matches!(
                e,
                Err(Error::NotWritten {
                    cause: NotWrittenCause::InvalidOptions,
                    ..
                })
            ),
            "{opts:?}: {e:?}"
        );
    }
    let ok = StoreOptions {
        background_io: 64 << 10,
        background_unpaced: 64,
        commit_quiet: Duration::from_millis(1),
        background_pacing: false,
        background_depth_max: 1,
        ..StoreOptions::default()
    };
    let s = Store::create(p.clone(), Path::new("/y"), ok.clone()).unwrap();
    assert!(!s.qos().paced);
    assert_eq!(s.qos().depth_max, 1);
    // Auto-tuning asked for reaches the store's group (its own device).
    let q = SimPlatform::new(SimConfig::volatile(8));
    let tuned = StoreOptions {
        background_autotune: true,
        background_depth_max: 3,
        ..StoreOptions::default()
    };
    let t = Store::create(q.clone(), Path::new("/t"), tuned).unwrap();
    assert!(t.qos().autotune && t.qos().depth_max == 3, "{:?}", t.qos());
    let d = Store::create(q, Path::new("/d"), StoreOptions::default()).unwrap();
    assert!(!d.qos().autotune, "the default is off");
    // One device, one group: a member not asking for it turns it off for
    // every member, the smallest ceiling the group's.
    assert!(!t.qos().autotune && t.qos().depth_max == 3, "{:?}", t.qos());
    // A store whose largest I/O is under the default piece is not refused:
    // it splits at its largest I/O.
    let small = StoreOptions {
        max_io: 128 << 10,
        ..StoreOptions::default()
    };
    let z = Store::create(p.clone(), Path::new("/z"), small).unwrap();
    assert_eq!(z.qos().background_io, 128 << 10, "split at its largest I/O");
    // A piece is whole blocks, at least one: 4 KiB on 16 KiB blocks is one
    // block, never a partial-block I/O.
    let big_blocks = StoreOptions {
        block_size: Some(16384),
        background_io: 4096,
        ..StoreOptions::default()
    };
    let b = Store::create(p.clone(), Path::new("/bb"), big_blocks).unwrap();
    assert_eq!(b.report().block_size, 16384);
    assert_eq!(b.qos().background_io, 16384);
    let d = Store::create(p.clone(), Path::new("/d"), StoreOptions::default()).unwrap();
    assert_eq!(d.qos().background_io, 256 << 10);
    drop(s);
    assert!(Store::open(p.clone(), Path::new("/y"), ok).is_ok());
    let bad_open = StoreOptions {
        background_unpaced: 0,
        ..StoreOptions::default()
    };
    assert!(Store::open(p.clone(), Path::new("/y"), bad_open.clone()).is_err());
    assert!(Store::open_readonly(p, Path::new("/y"), bad_open).is_err());
}

// ------------------------------------------------- the background Submitter

fn background(s: &Store<SimPlatform>) -> store_io_engine::Submitter<SimPlatform> {
    s.submitter(SubmitterConfig::default().with_class(IoClass::Background))
        .unwrap()
}

/// Every completion of `sub`, waited for until none is in flight.
fn drain(sub: &mut store_io_engine::Submitter<SimPlatform>) -> Vec<Completion> {
    let mut out = Vec::new();
    while sub.in_flight() > 0 {
        out.extend(sub.wait(1).unwrap());
    }
    out.extend(sub.reap());
    out
}

fn is_paced(r: &Result<store_io_engine::RegionPos, Rejected>) -> bool {
    matches!(
        r,
        Err(Rejected {
            error: Error::NotWritten {
                cause: NotWrittenCause::Paced,
                ..
            },
            buf: Some(_),
        })
    )
}

#[test]
fn test_a_background_submitter_is_paced_while_commits_are_active() {
    let p = two_devices(20, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut sub = background(&a);
    commit(&a);
    assert!(a.qos().active);
    let first = sub
        .append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, 1)
        .unwrap();
    // One piece in flight while commits are active: the next is refused
    // before anything is reserved, its buffer given back.
    let second = sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, 2);
    assert!(is_paced(&second), "{second:?}");
    assert_eq!(a.qos().in_flight, 1);
    let _done = drain(&mut sub);
    assert_eq!(
        a.qos().in_flight,
        0,
        "a completed piece's charge is released"
    );
    let next = sub
        .append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, 3)
        .unwrap();
    assert_eq!(
        next.offset(),
        first.offset() + 4096,
        "the refusal reserved nothing"
    );
    let _done = drain(&mut sub);
}

#[test]
fn test_a_background_submitter_runs_unpaced_while_commits_are_quiet() {
    let p = two_devices(21, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut sub = background(&a);
    advance(&p, 6 * SECOND);
    // `background_unpaced`'s default, 16 (D-194).
    for t in 0..16 {
        sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, t)
            .unwrap();
    }
    let next = sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, 16);
    assert!(is_paced(&next), "background_unpaced bounds it: {next:?}");
    let _done = drain(&mut sub);
}

/// Commits once in a while, no hold (row 27, D-194): while commits are
/// quiet a background submitter issuing 16 writes of 1 MiB has one 256 KiB
/// piece of each out, 16 pieces (4 MiB), and a 17th write is refused
/// `Paced` (`background_unpaced`). When the first commit arrives nothing
/// more went out; once it has, the group paces, and a 17th write is
/// refused `Paced` again; every write lands whole.
#[test]
fn test_a_quiet_background_submitter_has_at_most_sixteen_pieces_out_at_a_commit() {
    let p = two_devices(26, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 20 << 20).unwrap();
    let mut sub = background(&a);
    advance(&p, 6 * SECOND);
    assert!(!a.qos().active);
    assert_eq!(a.qos().background_io, 256 << 10);
    let before = p.with_world(|w| w.write_submits());
    let mut at = Vec::new();
    for t in 0..16u8 {
        let mut buf = sub.take_buf(1 << 20).unwrap();
        pattern(buf.as_mut_slice(), t);
        at.push((
            sub.append(&log, buf, WriteMode::Plain, u64::from(t))
                .unwrap(),
            t,
        ));
    }
    let next = sub.append(&log, sub.take_buf(1 << 20).unwrap(), WriteMode::Plain, 16);
    assert!(is_paced(&next), "background_unpaced bounds it: {next:?}");
    assert_eq!(a.qos().in_flight, 16);
    // When the first commit arrives: 16 pieces of 256 KiB submitted, 4 MiB.
    assert_eq!(
        p.with_world(|w| w.write_submits()) - before,
        16,
        "one piece of each write"
    );
    commit(&a);
    assert!(a.qos().active);
    // The commit's own writes went out; no background piece did (the
    // submitter moves only in its own calls).
    assert_eq!(a.qos().in_flight, 16);
    assert_eq!(sub.in_flight(), 16);
    let next = sub.append(&log, sub.take_buf(1 << 20).unwrap(), WriteMode::Plain, 17);
    assert!(is_paced(&next), "paced once the commit arrived: {next:?}");
    let done = drain(&mut sub);
    assert_eq!(done.len(), 16);
    assert!(done.iter().all(|c| c.outcome.is_ok()), "{done:?}");
    assert_eq!(a.qos().in_flight, 0);
    for (pos, fill) in at {
        let mut back = vec![0u8; 1 << 20];
        log.read(pos.offset(), &mut back).unwrap();
        assert!(is_pattern(&back, fill), "write {fill} out of place");
    }
}

/// Commits every second (row 25): ten of them, a background piece in
/// flight throughout. Half a second before the next would be due (9.5 s
/// after the first) the group is still active and a second piece is
/// refused `Paced`; `commit_quiet` (5 s) past the last commit it is quiet
/// and pieces up to `background_unpaced` (16) are admitted.
#[test]
fn test_commits_every_second_keep_the_background_at_one_piece() {
    let p = two_devices(27, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut sub = background(&a);
    advance(&p, 6 * SECOND);
    commit(&a);
    sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, 0)
        .unwrap();
    for i in 1..10u64 {
        advance(&p, SECOND);
        commit(&a);
        assert!(a.qos().active, "commit {i}");
        let r = sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, i);
        assert!(is_paced(&r), "commit {i}: {r:?}");
    }
    // 9.5 s after the first commit, 0.5 s after the last.
    advance(&p, SECOND / 2);
    assert!(a.qos().active);
    let r = sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, 10);
    assert!(is_paced(&r), "{r:?}");
    assert_eq!((a.qos().in_flight, sub.in_flight()), (1, 1));
    // `commit_quiet` past the last commit.
    advance(&p, 5 * SECOND - SECOND / 2);
    assert!(!a.qos().active, "quiet 5 s after the last commit");
    for t in 1..16u64 {
        sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, 10 + t)
            .unwrap();
    }
    assert_eq!(a.qos().in_flight, 16);
    let r = sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, 26);
    assert!(is_paced(&r), "background_unpaced bounds it: {r:?}");
    let done = drain(&mut sub);
    assert_eq!(done.len(), 16);
    assert!(done.iter().all(|c| c.outcome.is_ok()), "{done:?}");
}

#[test]
fn test_a_background_write_goes_out_in_pieces() {
    let p = two_devices(22, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut sub = background(&a);
    commit(&a);
    let mut buf = sub.take_buf(1 << 20).unwrap();
    pattern(buf.as_mut_slice(), 0x5a);
    let before = p.with_world(|w| w.write_submits());
    let pos = sub.append(&log, buf, WriteMode::Plain, 1).unwrap();
    assert_eq!(
        p.with_world(|w| w.write_submits()) - before,
        1,
        "one piece at once"
    );
    let done = drain(&mut sub);
    assert_eq!(done.len(), 1);
    assert!(done[0].outcome.is_ok(), "{:?}", done[0].outcome);
    // 1 MiB in 256 KiB pieces, each after the last.
    assert_eq!(p.with_world(|w| w.write_submits()) - before, 4);
    assert_eq!(a.qos().in_flight, 0);
    let mut back = vec![0u8; 1 << 20];
    log.read(pos.offset(), &mut back).unwrap();
    assert!(is_pattern(&back, 0x5a), "the pieces in order");
}

#[test]
fn test_a_background_submitter_s_barriers_and_writes_mark_no_activity() {
    let p = two_devices(23, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut sub = background(&a);
    advance(&p, 6 * SECOND);
    sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Durable, 1)
        .unwrap();
    let done = drain(&mut sub);
    assert!(done.iter().all(|c| c.outcome.is_ok()), "{done:?}");
    assert!(
        !a.qos().active,
        "a background durable write's flush is no commit"
    );
    // A commit-class submitter's flush is.
    let mut commit_sub = a.submitter(SubmitterConfig::default()).unwrap();
    commit_sub
        .append(
            &log,
            commit_sub.take_buf(4096).unwrap(),
            WriteMode::Durable,
            2,
        )
        .unwrap();
    let _done = drain(&mut commit_sub);
    assert!(a.qos().active);
}

#[test]
fn test_a_dropped_background_submitter_finishes_its_write() {
    let p = two_devices(24, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut sub = background(&a);
    commit(&a);
    let mut buf = sub.take_buf(1 << 20).unwrap();
    pattern(buf.as_mut_slice(), 0x6b);
    let before = p.with_world(|w| w.write_submits());
    let pos = sub.append(&log, buf, WriteMode::Plain, 1).unwrap();
    // Dropped at once, its later pieces never submitted yet: the drop
    // submits them under pacing and drains (a write never left unfinished).
    drop(sub);
    assert_eq!(p.with_world(|w| w.write_submits()) - before, 4);
    assert!(a.poisoned().is_none(), "no hole was left");
    let mut back = vec![0u8; 1 << 20];
    log.read(pos.offset(), &mut back).unwrap();
    assert!(is_pattern(&back, 0x6b));
}

#[test]
fn test_a_poison_stops_a_background_write_s_pieces() {
    let p = two_devices(25, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut sub = background(&a);
    commit(&a);
    let before = p.with_world(|w| w.write_submits());
    let buf = sub.take_buf(1 << 20).unwrap();
    sub.append(&log, buf, WriteMode::Plain, 1).unwrap();
    a.poison();
    let done = drain(&mut sub);
    assert_eq!(done.len(), 1);
    assert!(
        matches!(done[0].outcome, Err(Error::Poisoned { .. })),
        "{:?}",
        done[0].outcome
    );
    assert_eq!(
        p.with_world(|w| w.write_submits()) - before,
        1,
        "no piece after the poison"
    );
}

#[test]
fn test_a_background_submitter_holds_at_most_half_a_buffer_class() {
    let p = two_devices(26, DeviceKind::VolatileCache);
    let opts = StoreOptions {
        buffers_per_class: 8,
        ..StoreOptions::default()
    };
    let a = Store::create(p.clone(), Path::new("/a"), opts).unwrap();
    let sub = background(&a);
    // Background takes move up the classes as each class's half is held,
    // until every class's half is.
    let mut held = Vec::new();
    while let Ok(b) = sub.take_buf(4096) {
        held.push(b);
        assert!(held.len() < 10_000, "the background takes never stop");
    }
    // Exactly half of every class (8 each): 4 of each size, never more.
    let mut per = std::collections::BTreeMap::<usize, usize>::new();
    for b in &held {
        *per.entry(b.capacity()).or_default() += 1;
    }
    assert!(!per.is_empty());
    assert!(per.values().all(|&n| n == 4), "{per:?}");
    // The other half is the commits': a commit-class submitter takes the
    // other four of every class (largest first, so each take is of exactly
    // its class).
    let commit_sub = a.submitter(SubmitterConfig::default()).unwrap();
    let mut commits = Vec::new();
    for &size in per.keys().rev() {
        for _ in 0..4 {
            let b = commit_sub.take_buf(size).unwrap();
            assert_eq!(b.capacity(), size);
            commits.push(b);
        }
    }
    drop(held);
}

#[test]
fn test_a_read_class_submitter_s_writes_are_commits() {
    let p = two_devices(27, DeviceKind::PowerSafe);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut sub = a
        .submitter(SubmitterConfig::default().with_class(IoClass::Read))
        .unwrap();
    advance(&p, 6 * SECOND);
    sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, 1)
        .unwrap();
    assert!(a.qos().active, "its writes are commit-class");
    let _done = drain(&mut sub);
    // A background one's are not.
    let mut bg = background(&a);
    advance(&p, 6 * SECOND);
    bg.append(&log, bg.take_buf(4096).unwrap(), WriteMode::Plain, 2)
        .unwrap();
    assert!(
        !a.qos().active,
        "a background power-safe write is no commit"
    );
    let _done = drain(&mut bg);
}

/// Two large background writes in flight when commits become active: their
/// later pieces wait their turn (parked), and every byte lands; a wait or a
/// drop never ends with a piece left behind.
#[test]
fn test_background_pieces_wait_their_turn_once_commits_are_active() {
    for drop_it in [false, true] {
        let p = two_devices(28 + u64::from(drop_it), DeviceKind::VolatileCache);
        let a = create(&p, "/a");
        let log = a.provision_append_region("log", 8 << 20).unwrap();
        let mut sub = background(&a);
        advance(&p, 6 * SECOND);
        let mut at = Vec::new();
        for (i, fill) in [0x11u8, 0x22].into_iter().enumerate() {
            let mut buf = sub.take_buf(1 << 20).unwrap();
            pattern(buf.as_mut_slice(), fill);
            at.push((
                sub.append(&log, buf, WriteMode::Plain, i as u64).unwrap(),
                fill,
            ));
        }
        commit(&a);
        let before = p.with_world(|w| w.write_submits());
        if drop_it {
            drop(sub);
            assert!(a.poisoned().is_none(), "a parked piece was dropped");
        } else {
            let done = drain(&mut sub);
            assert_eq!(done.len(), 2, "a wait ended with a piece left behind");
            assert!(done.iter().all(|c| c.outcome.is_ok()), "{done:?}");
        }
        assert_eq!(
            p.with_world(|w| w.write_submits()) - before,
            6,
            "the six pieces left"
        );
        for (pos, fill) in at {
            let mut back = vec![0u8; 1 << 20];
            log.read(pos.offset(), &mut back).unwrap();
            assert!(is_pattern(&back, fill), "a write's pieces out of place");
        }
    }
}

/// Two background appends of 1 MiB issued while commits are quiet; then
/// commits. One write submitter step per reap (the simulator completes
/// whatever is submitted).
/// What [`two_appends_then_commits`] leaves: the world, the store, the
/// region, the submitter and each write's position and fill.
struct TwoAppends {
    p: SimPlatform,
    a: Store<SimPlatform>,
    log: store_io_engine::AppendRegion<SimPlatform>,
    sub: store_io_engine::Submitter<SimPlatform>,
    at: Vec<(store_io_engine::RegionPos, u8)>,
}

fn two_appends_then_commits(seed: u64) -> TwoAppends {
    let p = two_devices(seed, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 8 << 20).unwrap();
    let mut sub = background(&a);
    advance(&p, 6 * SECOND);
    let mut at = Vec::new();
    for (t, fill) in [(1u64, 0x31u8), (2, 0x32)] {
        let mut buf = sub.take_buf(1 << 20).unwrap();
        pattern(buf.as_mut_slice(), fill);
        at.push((sub.append(&log, buf, WriteMode::Plain, t).unwrap(), fill));
    }
    commit(&a);
    TwoAppends { p, a, log, sub, at }
}

/// Their later pieces take turns, oldest first, never two in flight while
/// commits are active; an operation whose next piece waits is still in
/// flight; every byte lands.
#[test]
fn test_background_pieces_take_turns_one_in_flight_at_a_time() {
    let TwoAppends {
        p,
        a,
        log,
        mut sub,
        at,
    } = two_appends_then_commits(30);
    let mut order = Vec::new();
    let mut steps = 0;
    while sub.in_flight() > 0 {
        steps += 1;
        assert!(steps < 64, "the pieces never finished");
        let before = p.with_world(|w| w.write_submits());
        for c in sub.reap() {
            assert!(c.outcome.is_ok(), "{:?}", c.outcome);
            order.push(c.tag);
        }
        let sent = p.with_world(|w| w.write_submits()) - before;
        assert!(
            sent <= 1,
            "two pieces at once while commits are active (step {steps})"
        );
        assert!(a.qos().in_flight <= 1);
        if steps == 1 {
            assert_eq!(
                sub.in_flight(),
                2,
                "a waiting piece's operation is in flight"
            );
        }
    }
    assert_eq!(
        order,
        [1, 2],
        "the older write first: its pieces never passed"
    );
    for (pos, fill) in at {
        let mut back = vec![0u8; 1 << 20];
        log.read(pos.offset(), &mut back).unwrap();
        assert!(is_pattern(&back, fill), "a write's pieces out of place");
    }
}

/// A poison stops a piece that pacing parked, as it stops a continuation.
#[test]
fn test_a_poison_stops_a_parked_piece() {
    let TwoAppends { p, a, mut sub, .. } = two_appends_then_commits(31);
    let _first = sub.reap().count();
    assert_eq!(sub.in_flight(), 2, "one piece in flight, one parked");
    a.poison();
    let before = p.with_world(|w| w.write_submits());
    let done = drain(&mut sub);
    assert_eq!(done.len(), 2);
    assert!(
        done.iter()
            .all(|c| matches!(c.outcome, Err(Error::Poisoned { .. }))),
        "{done:?}"
    );
    assert_eq!(
        p.with_world(|w| w.write_submits()) - before,
        0,
        "no piece after the poison"
    );
}

/// A drop whose wait fails submits no parked piece (fail-stop): the store
/// is poisoned instead, a write being left unwritten.
#[test]
fn test_a_drop_whose_wait_fails_submits_no_parked_piece() {
    let TwoAppends { p, a, mut sub, .. } = two_appends_then_commits(32);
    let _first = sub.reap().count();
    assert_eq!(sub.in_flight(), 2, "one piece in flight, one parked");
    p.with_world(|w| {
        let next = w.waits() + 1;
        w.faults_mut().fail_wait = Some((next, 5));
    });
    let before = p.with_world(|w| w.write_submits());
    drop(sub);
    assert_eq!(
        p.with_world(|w| w.write_submits()) - before,
        0,
        "a piece submitted after the drain failed"
    );
    assert!(
        a.poisoned().is_some(),
        "a write left unwritten poisons the store"
    );
}

/// A background submitter's reads are paced and split as its writes are
/// (R5.4: the class is the submitter's).
#[test]
fn test_a_background_submitter_s_reads_are_paced_and_split() {
    let p = two_devices(33, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut sub = background(&a);
    advance(&p, 6 * SECOND);
    let mut buf = sub.take_buf(1 << 20).unwrap();
    pattern(buf.as_mut_slice(), 0x7c);
    let pos = sub.append(&log, buf, WriteMode::Plain, 1).unwrap();
    let _done = drain(&mut sub);
    commit(&a);
    // A piece in flight while commits are active: a read is refused, its
    // buffer given back.
    sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, 2)
        .unwrap();
    let refused = sub.read_append(&log, pos.offset(), sub.take_buf(1 << 20).unwrap(), 3);
    assert!(
        matches!(
            refused,
            Err(Rejected {
                error: Error::NotWritten {
                    cause: NotWrittenCause::Paced,
                    ..
                },
                buf: Some(_),
            })
        ),
        "{refused:?}"
    );
    drop(refused);
    let _done = drain(&mut sub);
    let before = p.with_world(|w| w.reads());
    sub.read_append(&log, pos.offset(), sub.take_buf(1 << 20).unwrap(), 4)
        .unwrap();
    let done = drain(&mut sub);
    assert_eq!(
        p.with_world(|w| w.reads()) - before,
        4,
        "1 MiB in 256 KiB pieces"
    );
    let read = done.iter().find(|c| c.tag == 4).unwrap();
    assert!(read.outcome.is_ok(), "{:?}", read.outcome);
    let bytes = read.buf.as_ref().unwrap().as_slice();
    assert_eq!(bytes.len(), 1 << 20);
    assert!(is_pattern(bytes, 0x7c), "a read's pieces out of place");
}

/// A drop whose wait fails submits no next piece of an operation in flight
/// either (fail-stop): one write, its first piece in flight.
#[test]
fn test_a_drop_whose_wait_fails_submits_no_next_piece() {
    let p = two_devices(34, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut sub = background(&a);
    sub.append(&log, sub.take_buf(1 << 20).unwrap(), WriteMode::Plain, 1)
        .unwrap();
    assert_eq!(sub.in_flight(), 1, "its first piece in flight");
    p.with_world(|w| {
        let next = w.waits() + 1;
        w.faults_mut().fail_wait = Some((next, 5));
    });
    let before = p.with_world(|w| w.write_submits());
    drop(sub);
    assert_eq!(
        p.with_world(|w| w.write_submits()) - before,
        0,
        "a piece submitted after the drain failed"
    );
    assert!(
        a.poisoned().is_some(),
        "a write left unwritten poisons the store"
    );
}

// ------------------------------------------------- a copy's target (V3d1)

/// A source store in `/a` (device 0) whose 4 MiB append region holds
/// `pattern(.., 0x40)`, closed so a copy can open it.
fn copy_source(p: &SimPlatform) {
    let a = create(p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut data = vec![0u8; 4 << 20];
    pattern(&mut data, 0x40);
    let mut last = None;
    for c in data.chunks(1 << 20) {
        last = Some(log.append(c).unwrap());
    }
    let _receipt = log.sync_through(&last.unwrap()).unwrap();
}

fn copy_to_c(p: &SimPlatform) {
    copy_store(
        p.clone(),
        Path::new("/a"),
        Path::new("/c"),
        CopyOptions::default(),
    )
    .unwrap();
}

/// The lengths of the writes to `dir`'s container in the trace.
fn write_lens(p: &SimPlatform, dir: &str) -> Vec<u64> {
    p.with_world(|w| {
        let f = w.file_id(&PathBuf::from(dir), CONTAINER).unwrap();
        w.trace()
            .iter()
            .filter_map(|e| match e {
                TraceEvent::Write { file, len, .. } if *file == f => Some(*len),
                _ => None,
            })
            .collect()
    })
}

/// Samples `s`'s group's pieces in flight at every submission until the
/// returned guard's samples are taken.
fn sample_in_flight(p: &SimPlatform, s: &Store<SimPlatform>) -> Arc<Mutex<Vec<u64>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (out, s) = (Arc::clone(&seen), s.clone());
    p.with_world(|w| {
        w.set_submit_probe(Some(Arc::new(move || {
            out.lock().unwrap().push(s.qos().in_flight);
        })))
    });
    seen
}

/// A copy's target is the call's own (R5.4): created, filled and closed
/// in background pieces of at most `background_io`, each admitted
/// (charged to the device group) before it is submitted, here while
/// commits are active; the copy is whole.
#[test]
fn test_a_copy_writes_its_target_in_admitted_background_pieces() {
    let p = two_devices(40, DeviceKind::VolatileCache);
    copy_source(&p);
    let w = create(&p, "/w");
    let _hold = w.commit_hold();
    let before = p.with_world(|w| w.write_submits());
    let seen = sample_in_flight(&p, &w);
    copy_to_c(&p);
    p.with_world(|w| w.set_submit_probe(None));
    let writes = p.with_world(|w| w.write_submits()) - before;
    let seen = seen.lock().unwrap().clone();
    // Every write of the copy is charged when it is submitted, and so is
    // every read of its reader (the call's other thread, on the same
    // record: the two hold one piece between them). A sample may count one
    // more: the other thread's admission, charged tentatively while it is
    // checked and undone when refused.
    let charged = seen.iter().filter(|&&n| n >= 1).count() as u64;
    assert!(charged >= writes, "{charged} of {writes} writes admitted");
    assert!(
        seen.iter().all(|&n| n <= 2),
        "one piece at a time: {seen:?}"
    );
    let lens = write_lens(&p, "/c");
    assert!(
        lens.iter().all(|&n| n <= 256 << 10),
        "a piece over background_io: {lens:?}"
    );
    assert!(
        lens.iter().filter(|&&n| n == 256 << 10).count() >= 16,
        "the region's 4 MiB in 256 KiB pieces: {lens:?}"
    );
    let c = Store::open(p.clone(), Path::new("/c"), StoreOptions::default()).unwrap();
    let log = c.append_region("log").unwrap();
    let mut back = vec![0u8; 4 << 20];
    log.read(0, &mut back).unwrap();
    assert!(is_pattern(&back, 0x40), "the copy is whole");
}

/// Real commits on a sibling store between a copy's pieces, no hold (row
/// 46): at each of the copy's submissions a commit-class durable append
/// on `/w`, same device (a hook on the submission, outside it). Commits
/// stay active, each commit charged nothing, and the copy goes on one
/// piece at a time: the group never holds more than the call's one piece
/// and, at most, the other thread's tentative charge; every target write
/// at most `background_io`; the copy whole.
#[test]
fn test_a_copy_between_real_commits_keeps_one_piece() {
    let p = two_devices(45, DeviceKind::VolatileCache);
    copy_source(&p);
    let w = create(&p, "/w");
    let commits = w.provision_append_region("commits", 8 << 20).unwrap();
    advance(&p, 6 * SECOND);
    assert!(!w.qos().active);
    std::thread_local! {
        static INSIDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (out, ws, log) = (Arc::clone(&seen), w.clone(), commits.clone());
    p.with_world(|world| {
        world.set_submit_probe(Some(Arc::new(move || {
            if INSIDE.with(|i| i.replace(true)) {
                return;
            }
            let before = ws.qos();
            let t = log.append(&[7u8; 4096]).unwrap();
            let _receipt = log.sync_through(&t).unwrap();
            let after = ws.qos();
            out.lock()
                .unwrap()
                .push((before.in_flight, after.in_flight, before.active));
            INSIDE.with(|i| i.set(false));
        })))
    });
    copy_to_c(&p);
    p.with_world(|w| w.set_submit_probe(None));
    let seen = seen.lock().unwrap().clone();
    assert!(seen.len() >= 16, "{} submissions", seen.len());
    // Active already when each later submission came: the commits between
    // the pieces kept the device's commits active the whole copy.
    assert!(
        seen[1..].iter().all(|s| s.2),
        "commits went quiet between pieces: {seen:?}"
    );
    assert!(
        seen.iter().all(|s| s.0 <= 2 && s.1 <= 2),
        "more than one piece: {seen:?}"
    );
    // Each commit charged nothing: a commit that took a background charge
    // would raise the group's count across it in every sample. The copy's
    // other thread may take its tentative charge between the two reads, so
    // a rare sample rises by one (1 in about 1100 seen), never most.
    let rose = seen.iter().filter(|s| s.1 > s.0).count();
    assert!(
        rose * 8 <= seen.len() && seen.iter().all(|s| s.1 <= s.0 + 1),
        "commits left charges ({rose} of {} rose): {seen:?}",
        seen.len()
    );
    let lens = write_lens(&p, "/c");
    assert!(
        lens.iter().all(|&n| n <= 256 << 10),
        "a piece over background_io: {lens:?}"
    );
    let c = Store::open(p.clone(), Path::new("/c"), StoreOptions::default()).unwrap();
    let log = c.append_region("log").unwrap();
    let mut back = vec![0u8; 4 << 20];
    log.read(0, &mut back).unwrap();
    assert!(is_pattern(&back, 0x40), "the copy is whole");
}

/// A copy while commits are quiet writes its target's data in larger
/// pieces, still one at a time (D-156): as many of its pieces as the call
/// may then keep in flight (`background_unpaced`), at most 1 MiB; commits
/// active, in pieces of `background_io` (the test above). The copy is
/// whole.
#[test]
fn test_a_quiet_copy_writes_larger_pieces_one_at_a_time() {
    for (seed, unpaced, most) in [(43, 8u32, 1u64 << 20), (44, 2, 512 << 10)] {
        let p = two_devices(seed, DeviceKind::VolatileCache);
        copy_source(&p);
        let w = create(&p, "/w");
        // The source's appends were commits: quiet once `commit_quiet`
        // has passed.
        advance(&p, 6 * SECOND);
        assert!(!w.qos().active, "commits still active");
        let store = StoreOptions {
            background_unpaced: unpaced,
            ..StoreOptions::default()
        };
        let opts = CopyOptions {
            store,
            ..CopyOptions::default()
        };
        copy_store(p.clone(), Path::new("/a"), Path::new("/c"), opts).unwrap();
        let lens = write_lens(&p, "/c");
        assert!(
            lens.iter().all(|&n| n <= most),
            "unpaced {unpaced}: a piece over {most}: {lens:?}"
        );
        assert!(
            lens.iter().filter(|&&n| n == most).count() >= 3,
            "unpaced {unpaced}: the region's 4 MiB not in {most}-byte pieces: {lens:?}"
        );
        let c = Store::open(p.clone(), Path::new("/c"), StoreOptions::default()).unwrap();
        let log = c.append_region("log").unwrap();
        let mut back = vec![0u8; 4 << 20];
        log.read(0, &mut back).unwrap();
        assert!(is_pattern(&back, 0x40), "the copy is whole");
    }
}

/// A copy's own metadata and flushes (its target's creation, provisioning,
/// table and clean close) mark no activity, on a flushing device and on a
/// power-safe one (whose `dsync` slot writes are its flushes).
#[test]
fn test_a_copy_marks_no_activity() {
    for (seed, kind) in [(41, DeviceKind::VolatileCache), (42, DeviceKind::PowerSafe)] {
        let p = two_devices(seed, kind);
        copy_source(&p);
        let w = create(&p, "/w");
        advance(&p, 6 * SECOND);
        assert!(!w.qos().active);
        copy_to_c(&p);
        assert!(
            !w.qos().active,
            "a copy marked its device active ({kind:?})"
        );
    }
}

/// On a power-safe store a slot commit's `dsync` write is its flush: it
/// marks the device's commits active.
#[test]
fn test_a_power_safe_store_s_slot_commits_mark_activity() {
    let p = two_devices(43, DeviceKind::PowerSafe);
    let a = create(&p, "/a");
    let slot = a.provision_slot("obj").unwrap();
    advance(&p, 6 * SECOND);
    assert!(!a.qos().active);
    let _receipt = slot.commit(b"object").unwrap();
    assert!(a.qos().active, "a slot commit is a commit");
}

/// A caller's own provisioning is commit-class, as before: its fill in
/// 1 MiB pieces, none charged.
#[test]
fn test_a_caller_s_own_provisioning_is_unpaced() {
    let p = two_devices(44, DeviceKind::VolatileCache);
    let a = create(&p, "/a");
    let _hold = a.commit_hold();
    let seen = sample_in_flight(&p, &a);
    let _log = a.provision_append_region("log", 4 << 20).unwrap();
    p.with_world(|w| w.set_submit_probe(None));
    assert!(
        seen.lock().unwrap().iter().all(|&n| n == 0),
        "a commit-class fill was charged"
    );
    assert!(
        write_lens(&p, "/a").contains(&(1 << 20)),
        "its fill in 1 MiB pieces"
    );
}

// ------------------------------------------------------------------- scans

/// `/a` with a region "log" of 4 MiB (pattern `0x50`), durable.
fn scan_source(p: &SimPlatform) -> (Store<SimPlatform>, AppendRegion<SimPlatform>) {
    let a = create(p, "/a");
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut data = vec![0u8; 4 << 20];
    pattern(&mut data, 0x50);
    let mut last = None;
    for c in data.chunks(1 << 20) {
        last = Some(log.append(c).unwrap());
    }
    let _receipt = log.sync_through(&last.unwrap()).unwrap();
    (a, log)
}

/// The reads of `dir`'s container in the trace from `from` on: (offset,
/// length).
fn reads_since(p: &SimPlatform, dir: &str, from: usize) -> Vec<(u64, u64)> {
    p.with_world(|w| {
        let f = w.file_id(&PathBuf::from(dir), CONTAINER).unwrap();
        w.trace()[from..]
            .iter()
            .filter_map(|e| match e {
                TraceEvent::Read {
                    file, offset, len, ..
                } if *file == f => Some((*offset, *len)),
                _ => None,
            })
            .collect()
    })
}

/// Scans `log` whole with the group's pieces in flight sampled at every
/// submission: the samples, the scan's reads (offset, length) and the
/// unreadable bytes. Its data reads back as the pattern.
fn scan_sampled(
    p: &SimPlatform,
    s: &Store<SimPlatform>,
    log: &AppendRegion<SimPlatform>,
) -> (Vec<u64>, Vec<(u64, u64)>, u64) {
    let from = p.with_world(|w| w.trace().len());
    let seen = sample_in_flight(p, s);
    let mut back = vec![0u8; 4 << 20];
    let sum = log
        .scan(0, |item| {
            if let ScanItem::Data { offset, bytes } = item {
                back[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    p.with_world(|w| w.set_submit_probe(None));
    let mut want = vec![0u8; 4 << 20];
    pattern(&mut want, 0x50);
    for (i, (b, w)) in back.iter().zip(&want).enumerate() {
        assert!(
            b == w || (sum.unreadable > 0 && *b == 0),
            "byte {i} of the scan"
        );
    }
    let seen = seen.lock().unwrap().clone();
    (seen, reads_since(p, "/a", from), sum.unreadable)
}

/// A background piece that is no pool class's size (any multiple of 4 KiB
/// up to 256 KiB is valid, the classes are powers of two): a caller's
/// scan takes its buffers from the class that holds the piece, never
/// refusing them all.
#[test]
fn test_a_scan_with_a_piece_of_no_class_s_size_still_reads() {
    let p = two_devices(80, DeviceKind::VolatileCache);
    let opts = StoreOptions {
        background_io: 12 << 10,
        ..StoreOptions::default()
    };
    let a = Store::create(p.clone(), Path::new("/a"), opts).unwrap();
    let log = a.provision_append_region("log", 4 << 20).unwrap();
    let mut data = vec![0u8; 1 << 20];
    pattern(&mut data, 0x51);
    let t = log.append(&data).unwrap();
    let _receipt = log.sync_through(&t).unwrap();
    let mut back = vec![0u8; 4 << 20];
    let sum = log
        .scan(0, |item| {
            if let ScanItem::Data { offset, bytes } = item {
                back[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(sum.unreadable, 0);
    assert!(back[..1 << 20] == data[..], "the scan's bytes");
}

/// A copy to a store whose `background_io` is no class's size: the copy's
/// reader, paced at the target's piece on the source's device, takes its
/// buffers from the class that holds it.
#[test]
fn test_a_copy_with_a_piece_of_no_class_s_size_still_copies() {
    let p = two_devices(81, DeviceKind::VolatileCache);
    copy_source(&p);
    let opts = CopyOptions {
        store: StoreOptions {
            background_io: 12 << 10,
            ..StoreOptions::default()
        },
        ..CopyOptions::default()
    };
    copy_store(p.clone(), Path::new("/a"), Path::new("/c"), opts).unwrap();
    let c = Store::open(p.clone(), Path::new("/c"), StoreOptions::default()).unwrap();
    let log = c.append_region("log").unwrap();
    let mut back = vec![0u8; 4 << 20];
    log.read(0, &mut back).unwrap();
    assert!(is_pattern(&back, 0x40), "the copy is whole");
}

/// [`scan_sampled`] for a read stream over the same 4 MiB: the samples,
/// the stream's reads (offset, length); its bytes read back as the pattern.
fn stream_sampled(
    p: &SimPlatform,
    s: &Store<SimPlatform>,
    log: &AppendRegion<SimPlatform>,
) -> (Vec<u64>, Vec<(u64, u64)>) {
    let from = p.with_world(|w| w.trace().len());
    let seen = sample_in_flight(p, s);
    let mut back = Vec::new();
    for chunk in log.read_stream(0..4 << 20).unwrap() {
        back.extend_from_slice(chunk.unwrap().bytes());
    }
    p.with_world(|w| w.set_submit_probe(None));
    assert!(is_pattern(&back, 0x50), "the stream's bytes");
    let seen = seen.lock().unwrap().clone();
    (seen, reads_since(p, "/a", from))
}

/// A read stream is a background call of its own (R5.4): while commits
/// are active it reads one admitted `background_io` piece at a time.
#[test]
fn test_a_stream_reads_one_admitted_piece_at_a_time_while_commits_are_active() {
    let p = two_devices(82, DeviceKind::VolatileCache);
    let (s, log) = scan_source(&p);
    let _hold = s.commit_hold();
    let (seen, reads) = stream_sampled(&p, &s, &log);
    assert_eq!(seen.len(), reads.len(), "only the stream's reads: {seen:?}");
    assert!(seen.iter().all(|&n| n == 1), "{seen:?}");
    assert_eq!(
        reads.iter().map(|r| r.1).collect::<Vec<_>>(),
        vec![256 << 10; 16]
    );
}

/// Under a hold, a background submitter keeps one piece out while a read
/// stream on the same thread iterates (row 44): each issuer has its one
/// piece, so the group has 2 in flight at every stream read; the stream
/// completes with its bytes, and the submitter's second piece is refused
/// `Paced` at once.
#[test]
fn test_a_submitter_s_piece_and_a_stream_s_read_on_one_thread_each_take_one() {
    let p = two_devices(84, DeviceKind::VolatileCache);
    let (s, log) = scan_source(&p);
    let other = s.provision_append_region("other", 1 << 20).unwrap();
    let _hold = s.commit_hold();
    let mut sub = background(&s);
    sub.append(&other, sub.take_buf(4096).unwrap(), WriteMode::Plain, 0)
        .unwrap();
    assert_eq!((s.qos().in_flight, sub.in_flight()), (1, 1));
    let (seen, reads) = stream_sampled(&p, &s, &log);
    assert_eq!(seen.len(), reads.len(), "only the stream's reads: {seen:?}");
    assert!(seen.iter().all(|&n| n == 2), "{seen:?}");
    assert_eq!(reads.len(), 16);
    let r = sub.append(&other, sub.take_buf(4096).unwrap(), WriteMode::Plain, 1);
    assert!(is_paced(&r), "{r:?}");
    let done = drain(&mut sub);
    assert_eq!(done.len(), 1);
    assert!(done[0].outcome.is_ok(), "{done:?}");
    assert_eq!(s.qos().in_flight, 0);
}

/// While commits are quiet a stream runs at its depth, still in
/// `background_io` pieces, each admitted.
#[test]
fn test_a_stream_runs_at_its_depth_while_commits_are_quiet() {
    let p = two_devices(83, DeviceKind::VolatileCache);
    let (s, log) = scan_source(&p);
    advance(&p, 10 * SECOND);
    assert!(!s.qos().active);
    let (seen, reads) = stream_sampled(&p, &s, &log);
    assert_eq!(seen.len(), reads.len());
    assert!(seen.iter().all(|&n| (1..=8).contains(&n)), "{seen:?}");
    assert!(seen.iter().any(|&n| n > 1), "several in flight: {seen:?}");
    assert_eq!(
        reads.iter().map(|r| r.1).collect::<Vec<_>>(),
        vec![256 << 10; 16]
    );
}

/// A caller's scan is a background call (R5.4): while commits are active
/// it reads one `background_io` piece at a time, each admitted (charged to
/// the device group) before it is submitted.
#[test]
fn test_a_scan_reads_one_admitted_piece_at_a_time_while_commits_are_active() {
    let p = two_devices(48, DeviceKind::VolatileCache);
    let (s, log) = scan_source(&p);
    let _hold = s.commit_hold();
    let (seen, reads, _) = scan_sampled(&p, &s, &log);
    assert_eq!(seen.len(), reads.len(), "only the scan's reads: {seen:?}");
    assert!(seen.iter().all(|&n| n == 1), "{seen:?}");
    assert_eq!(
        reads.iter().map(|r| r.1).collect::<Vec<_>>(),
        vec![256 << 10; 16]
    );
}

/// While commits are quiet a scan runs at its own depth, still in
/// `background_io` pieces, each admitted.
#[test]
fn test_a_scan_runs_unpaced_in_background_pieces_while_commits_are_quiet() {
    let p = two_devices(49, DeviceKind::VolatileCache);
    let (s, log) = scan_source(&p);
    advance(&p, 10 * SECOND);
    assert!(!s.qos().active);
    let (seen, reads, _) = scan_sampled(&p, &s, &log);
    assert_eq!(seen.len(), reads.len());
    assert!(seen.iter().all(|&n| (1..=8).contains(&n)), "{seen:?}");
    assert!(seen.iter().any(|&n| n > 1), "several in flight: {seen:?}");
    assert_eq!(
        reads.iter().map(|r| r.1).collect::<Vec<_>>(),
        vec![256 << 10; 16]
    );
}

/// A `Read`-class scan (`scan_with`) is a foreground read, as a `Read`
/// stream is: while commits are active it reads unpaced (none of its reads
/// admitted to the device group), in pieces larger than `background_io`,
/// and its bytes are the region's.
#[test]
fn test_a_read_class_scan_reads_unpaced_while_commits_are_active() {
    let p = two_devices(85, DeviceKind::VolatileCache);
    let (s, log) = scan_source(&p);
    let _hold = s.commit_hold();
    assert!(s.qos().active);
    let from = p.with_world(|w| w.trace().len());
    let seen = sample_in_flight(&p, &s);
    let (mut back, mut most) = (vec![0u8; 4 << 20], 0usize);
    let read = ScanOptions::default().class(IoClass::Read);
    let sum = log
        .scan_with(0, read, |item| {
            if let ScanItem::Data { offset, bytes } = item {
                back[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
                most = most.max(bytes.len());
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    p.with_world(|w| w.set_submit_probe(None));
    assert_eq!((sum.end, sum.unreadable), (4 << 20, 0));
    assert!(is_pattern(&back, 0x50), "the scan's bytes");
    let seen = seen.lock().unwrap().clone();
    assert!(!seen.is_empty() && seen.iter().all(|&n| n == 0), "{seen:?}");
    let reads = reads_since(&p, "/a", from);
    assert_eq!(seen.len(), reads.len(), "only the scan's reads: {seen:?}");
    assert_eq!(reads.iter().map(|r| r.1).sum::<u64>(), 4 << 20);
    assert!(reads.iter().all(|r| r.1 > 256 << 10), "{reads:?}");
    assert!(most > 256 << 10, "chunks larger than a background piece");
}

/// A page region's `scan_with` reads as its options say, as an append
/// region's does: of class `Read`, in pieces larger than `background_io`
/// while commits are active; by default, one admitted `background_io`
/// piece at a time.
#[test]
fn test_a_page_region_s_scan_reads_as_its_class_says() {
    let p = two_devices(87, DeviceKind::VolatileCache);
    let s = create(&p, "/a");
    let pages = s.provision_page_region("pages", 4 << 20).unwrap();
    let mut data = vec![0u8; 4 << 20];
    pattern(&mut data, 0x51);
    for (i, c) in data.chunks(1 << 20).enumerate() {
        let pos = pages.pos(i as u64 * (1 << 20)).unwrap();
        let _t = pages.write(pos, c).unwrap();
    }
    let _hold = s.commit_hold();
    for (class, big) in [(IoClass::Read, true), (IoClass::Background, false)] {
        let from = p.with_world(|w| w.trace().len());
        let mut back = vec![0u8; 4 << 20];
        let sum = pages
            .scan_with(0, ScanOptions::default().class(class), |item| {
                if let ScanItem::Data { offset, bytes } = item {
                    back[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
                }
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!((sum.end, sum.unreadable), (4 << 20, 0));
        assert!(back == data, "{class:?}: the scan's bytes");
        let reads = reads_since(&p, "/a", from);
        assert_eq!(reads.iter().map(|r| r.1).sum::<u64>(), 4 << 20);
        if big {
            assert!(reads.iter().all(|r| r.1 > 256 << 10), "{reads:?}");
        } else {
            assert!(reads.iter().all(|r| r.1 == 256 << 10), "{reads:?}");
        }
    }
}

/// A scan of another class than `Background` or `Read` is refused
/// `InvalidOptions` before any I/O, the region named.
#[test]
fn test_a_commit_class_scan_is_refused_before_any_io() {
    let p = two_devices(86, DeviceKind::VolatileCache);
    let (_s, log) = scan_source(&p);
    let from = p.with_world(|w| w.trace().len());
    let commit = ScanOptions::default().class(IoClass::Commit);
    let mut visited = 0;
    let err = log
        .scan_with(0, commit, |_| {
            visited += 1;
            ControlFlow::Continue(())
        })
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::NotWritten {
                cause: NotWrittenCause::InvalidOptions,
                ref ctx,
            } if ctx.region.is_some()
        ),
        "{err:?}"
    );
    assert_eq!(visited, 0);
    assert!(reads_since(&p, "/a", from).is_empty());
}

/// A scan keeps every buffer a refusal hands back: one that starts while
/// commits are active (one piece at a time) runs at its depth again once
/// they go quiet, here after 12 of its 16 pieces.
#[test]
fn test_a_paced_scan_keeps_its_depth_for_when_commits_go_quiet() {
    let p = two_devices(58, DeviceKind::VolatileCache);
    let (s, log) = scan_source(&p);
    let mut hold = Some(s.commit_hold());
    let seen = sample_in_flight(&p, &s);
    let (mut items, mut quiet_from) = (0, None);
    let sum = log
        .scan(0, |item| {
            if let ScanItem::Data { .. } = item {
                items += 1;
                if items == 12 {
                    drop(hold.take());
                    advance(&p, 10 * SECOND);
                    quiet_from = Some(seen.lock().unwrap().len());
                }
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    p.with_world(|w| w.set_submit_probe(None));
    assert_eq!(sum.unreadable, 0);
    assert!(!s.qos().active);
    let seen = seen.lock().unwrap().clone();
    let Some(quiet_from) = quiet_from else {
        panic!("12 pieces delivered")
    };
    assert!(
        seen[..quiet_from].iter().all(|&n| n == 1),
        "paced while active: {seen:?}"
    );
    assert!(
        seen[quiet_from..].iter().any(|&n| n > 1),
        "several in flight once quiet: {seen:?}"
    );
}

/// A scan beside another background call holding the group's cap is never
/// refused for good (R5.4: an issuer with nothing in flight is always
/// admitted): it reads one piece at a time beside the other call's.
#[test]
fn test_a_scan_beside_a_submitter_holding_the_cap_reads_one_piece_at_a_time() {
    let p = two_devices(50, DeviceKind::VolatileCache);
    let (s, log) = scan_source(&p);
    let bg = s.provision_append_region("bg", 1 << 20).unwrap();
    let _hold = s.commit_hold();
    let mut sub = background(&s);
    let _pos = sub
        .append(&bg, sub.take_buf(4096).unwrap(), WriteMode::Plain, 1)
        .unwrap();
    assert_eq!(s.qos().in_flight, 1, "the submitter's piece");
    let (seen, reads, _) = scan_sampled(&p, &s, &log);
    assert_eq!(seen.len(), reads.len());
    assert!(seen.iter().all(|&n| n == 2), "{seen:?}");
    assert_eq!(reads.len(), 16);
    let _done = drain(&mut sub);
    assert_eq!(s.qos().in_flight, 0);
}

/// A stream's bisection is paced too: every read of it is admitted, one at
/// a time while commits are active.
#[test]
fn test_a_stream_s_bisection_reads_are_admitted_pieces() {
    let p = two_devices(84, DeviceKind::VolatileCache);
    let (s, log) = scan_source(&p);
    let from = p.with_world(|w| w.trace().len());
    let _sum = log.scan(0, |_| ControlFlow::Continue(())).unwrap();
    let first = reads_since(&p, "/a", from)[0].0;
    let file = p.with_world(|w| w.file_id(&PathBuf::from("/a"), CONTAINER).unwrap());
    let bad = first + 3 * 4096;
    p.with_world(|w| w.faults_mut().bad_ranges = vec![(file, bad, bad + 4096)]);
    let _hold = s.commit_hold();
    let from = p.with_world(|w| w.trace().len());
    let seen = sample_in_flight(&p, &s);
    let mut unreadable = 0;
    for item in log.read_stream(0..4 << 20).unwrap() {
        match item {
            Ok(_) => {}
            Err(Error::Corruption { ctx, .. }) => {
                let r = ctx.range.unwrap();
                unreadable += r.end - r.start;
            }
            Err(e) => panic!("{e:?}"),
        }
    }
    p.with_world(|w| w.set_submit_probe(None));
    p.with_world(|w| w.faults_mut().bad_ranges.clear());
    let reads = reads_since(&p, "/a", from);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(unreadable, 4096, "the one block");
    assert!(reads.len() > 16, "the failed piece bisected: {reads:?}");
    assert_eq!(seen.len(), reads.len());
    assert!(seen.iter().all(|&n| n == 1), "{seen:?}");
}

/// A scan's bisection of a read the device cannot complete is paced too:
/// every read of it is admitted, one at a time while commits are active.
#[test]
fn test_a_scan_s_bisection_reads_are_admitted_pieces() {
    let p = two_devices(51, DeviceKind::VolatileCache);
    let (s, log) = scan_source(&p);
    // The region's first data block in the container: the first read of
    // an unpaced scan.
    let from = p.with_world(|w| w.trace().len());
    let _sum = log.scan(0, |_| ControlFlow::Continue(())).unwrap();
    let first = reads_since(&p, "/a", from)[0].0;
    let file = p.with_world(|w| w.file_id(&PathBuf::from("/a"), CONTAINER).unwrap());
    let bad = first + 3 * 4096;
    p.with_world(|w| w.faults_mut().bad_ranges = vec![(file, bad, bad + 4096)]);
    let _hold = s.commit_hold();
    let (seen, reads, unreadable) = scan_sampled(&p, &s, &log);
    p.with_world(|w| w.faults_mut().bad_ranges.clear());
    assert_eq!(unreadable, 4096, "the one block");
    assert!(reads.len() > 16, "the failed piece bisected: {reads:?}");
    assert_eq!(seen.len(), reads.len());
    assert!(seen.iter().all(|&n| n == 1), "{seen:?}");
}

/// A copy across two device groups holds one record on each (R5.4): its
/// reader's reads are pieces of the call on the source's group, each
/// admitted there, one at a time while that group's commits are active
/// (the fill, on the target's group, never shares its cap).
#[test]
fn test_a_copy_s_reads_are_paced_on_the_source_s_group() {
    let p = two_devices(56, DeviceKind::VolatileCache);
    copy_source(&p);
    let w = create(&p, "/w");
    let _hold = w.commit_hold();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (out, w2) = (Arc::clone(&seen), w.clone());
    p.with_world(|x| {
        x.set_submit_probe(Some(Arc::new(move || {
            if std::thread::current().name() == Some("store-io-copy") {
                out.lock().unwrap().push(w2.qos().in_flight);
            }
        })))
    });
    copy_store(
        p.clone(),
        Path::new("/a"),
        Path::new("/b"),
        CopyOptions::default(),
    )
    .unwrap();
    p.with_world(|x| x.set_submit_probe(None));
    let seen = seen.lock().unwrap().clone();
    assert!(seen.len() >= 16, "{seen:?}");
    assert!(seen.iter().all(|&n| n == 1), "{seen:?}");
}

// ------------------------------------------------- auto-tuning (V3f3)

/// Runs `f` on a thread of its own, failing the test (never hanging it) if
/// it takes over 60 s (generous for a debug build under a mutation run).
fn within(name: &str, f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || {
        f();
        let _sent = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(()) => t.join().unwrap(),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            // The scenario panicked: its own message.
            if let Err(e) = t.join() {
                std::panic::resume_unwind(e);
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("{name}: no result within 60 s (a hang)")
        }
    }
}

fn tuned() -> StoreOptions {
    StoreOptions {
        background_autotune: true,
        ..StoreOptions::default()
    }
}

/// `rounds` rounds on `s`: a background append (its admission closes a
/// due window; refused while paced, it is dropped), a commit (a durable
/// page write: its barrier's leader is auto-tuning's sample), then the
/// background's completions. `each` runs before every commit. Returns the
/// largest tuned budget the store reported and how many times it fell
/// (probes, at the floor for a window, are not falls).
fn tune_rounds(s: &Store<SimPlatform>, rounds: usize, mut each: impl FnMut()) -> (u64, u32) {
    let log = s.provision_append_region("tune-log", 16 << 20).unwrap();
    let pages = s.provision_page_region("tune-commits", 64 << 10).unwrap();
    let mut sub = background(s);
    let (mut most, mut fell, mut was) = (0, 0, 1);
    for i in 0..rounds {
        let _maybe = sub.append(
            &log,
            sub.take_buf(4096).unwrap(),
            WriteMode::Plain,
            i as u64,
        );
        each();
        let pos = pages.pos((i as u64 % 16) * 4096).unwrap();
        let _rc = pages.write_durable(pos, &[i as u8; 4096]).unwrap();
        let _done = drain(&mut sub);
        let b = s.qos().tuned_budget;
        most = most.max(b);
        fell += u32::from(b < was);
        was = b;
    }
    (most, fell)
}

#[test]
fn test_auto_tuning_raises_the_budget_while_commits_stay_as_fast() {
    within("rise", || {
        let p = two_devices(60, DeviceKind::VolatileCache);
        let a = Store::create(p.clone(), Path::new("/a"), tuned()).unwrap();
        // Commits at time 0 never count as recent: move the clock first.
        advance(&p, SECOND);
        assert!(a.qos().autotune);
        // The clock moves only here, so every sample is the same: each
        // window at the budget is as fast as the floor's.
        let (most, fell) = tune_rounds(&a, 2400, || {});
        let q = a.qos();
        assert!(most >= 3, "the budget rose: {q:?} (at most {most})");
        assert_eq!(fell, 0, "nothing slowed: never halved");
        assert!(q.floor_p99_ns > 0, "floor windows closed: {q:?}");
        assert!(q.tuned_budget <= 8 && q.budget <= q.tuned_budget);
    });
}

#[test]
fn test_auto_tuning_halves_a_budget_that_slows_commits() {
    within("halving", || {
        let p = two_devices(61, DeviceKind::VolatileCache);
        let a = Store::create(p.clone(), Path::new("/a"), tuned()).unwrap();
        advance(&p, SECOND);
        // A device whose every step costs 100 us times the square of the
        // budget: a window at budget 2 is 4x the floor's, over 1.4x.
        let budget = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let seen = Arc::clone(&budget);
        let clock = p.clone();
        p.with_world(|w| {
            w.set_step_probe(Some(Arc::new(move || {
                let b = seen.load(std::sync::atomic::Ordering::SeqCst);
                clock.with_world(|w| w.advance_clock_ns(100_000 * b * b));
                false
            })))
        });
        let b = Arc::clone(&budget);
        let a2 = &a;
        let (most, fell) = tune_rounds(&a, 3000, || {
            b.store(a2.qos().budget, std::sync::atomic::Ordering::SeqCst);
        });
        p.with_world(|w| w.set_step_probe(None));
        let q = a.qos();
        assert!(q.floor_p99_ns > 0 && q.loaded_p99_ns > 0, "{q:?}");
        // It tries 2 (three windows at 1 as fast as the floor), finds it
        // 4x the floor, and halves at once: never past 2.
        assert_eq!(most, 2, "{q:?}");
        assert!(fell >= 1, "halved: {q:?}");
    });
}

#[test]
fn test_without_auto_tuning_the_budget_stays_the_floor() {
    within("off", || {
        let p = two_devices(62, DeviceKind::VolatileCache);
        let a = create(&p, "/a");
        advance(&p, SECOND);
        let (most, fell) = tune_rounds(&a, 1200, || {});
        let q = a.qos();
        assert_eq!((most, fell), (1, 0));
        assert!(
            !q.autotune && q.floor_p99_ns == 0 && q.loaded_p99_ns == 0,
            "{q:?}"
        );
    });
}

#[test]
fn test_auto_tuning_samples_a_power_safe_store_s_dsync_commits() {
    within("power-safe", || {
        let p = two_devices(63, DeviceKind::PowerSafe);
        let a = Store::create(p.clone(), Path::new("/a"), tuned()).unwrap();
        advance(&p, SECOND);
        // No barrier flushes there: the dsync page writes are the commits,
        // and auto-tuning's samples.
        let (most, fell) = tune_rounds(&a, 1200, || {});
        let q = a.qos();
        assert!(q.floor_p99_ns > 0, "windows closed on dsync commits: {q:?}");
        assert!(most >= 2 && fell == 0, "{most} {fell} {q:?}");
    });
}

#[test]
fn test_auto_tuning_samples_a_power_safe_store_s_large_commits() {
    within("power-safe, large", || {
        let p = two_devices(64, DeviceKind::PowerSafe);
        // Commits of two 128 KiB pieces: past the store's largest I/O, so
        // each goes out through the pump, not as one buffer.
        let opts = StoreOptions {
            max_io: 128 << 10,
            ..tuned()
        };
        let a = Store::create(p.clone(), Path::new("/a"), opts).unwrap();
        advance(&p, SECOND);
        let log = a.provision_append_region("tune-log", 8 << 20).unwrap();
        let pages = a.provision_page_region("big", 1 << 20).unwrap();
        let mut sub = background(&a);
        let big = vec![5u8; 256 << 10];
        for i in 0..900u64 {
            let _maybe = sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, i);
            let pos = pages.pos((i % 4) * (256 << 10)).unwrap();
            let _rc = pages.write_durable(pos, &big).unwrap();
            let _done = drain(&mut sub);
        }
        let q = a.qos();
        assert!(
            q.floor_p99_ns > 0,
            "windows closed on pumped dsync commits: {q:?}"
        );
    });
}

/// The floor p99 auto-tuning finds for commits made by `commit` (its
/// argument the round) on a store whose every submission costs 1 ms and
/// nothing else moves the clock (the background's append is submitted
/// before the commit's entry: never in its sample).
fn floor_with_write_time(
    seed: u64,
    make: impl FnOnce(&Store<SimPlatform>) -> Box<dyn FnMut(u64)>,
) -> u64 {
    floor_with_write_time_on(seed, |a, _| make(a))
}

/// [`floor_with_write_time`], `make` also given the platform (to move its
/// clock).
fn floor_with_write_time_on(
    seed: u64,
    make: impl FnOnce(&Store<SimPlatform>, &SimPlatform) -> Box<dyn FnMut(u64)>,
) -> u64 {
    let p = two_devices(seed, DeviceKind::VolatileCache);
    let a = Store::create(p.clone(), Path::new("/a"), tuned()).unwrap();
    advance(&p, SECOND);
    let log = a.provision_append_region("tune-log", 16 << 20).unwrap();
    let mut commit = make(&a, &p);
    let mut sub = background(&a);
    let clock = p.clone();
    p.with_world(|w| {
        w.set_submit_probe(Some(Arc::new(move || {
            clock.with_world(|w| w.advance_clock_ns(1_000_000));
        })))
    });
    for i in 0..1200u64 {
        // Its submission comes before the commit's entry: not the
        // commit's.
        let _maybe = sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, i);
        commit(i);
        let _done = drain(&mut sub);
    }
    p.with_world(|w| w.set_submit_probe(None));
    let q = a.qos();
    assert!(q.floor_p99_ns > 0, "floor windows closed: {q:?}");
    q.floor_p99_ns
}

/// A commit's write is part of its sample (D-160): the `writes`
/// submissions' 1 ms each and its flush's, and nothing more
/// ([`floor_with_write_time`]).
fn holds_the_write(floor: u64, writes: u64) {
    let ms = (writes + 1) * 1_000_000;
    assert!(
        (ms..ms + 1_000_000).contains(&floor),
        "the commit's {writes} writes and flush are its sample: floor p99 {floor} ns"
    );
}

#[test]
fn test_auto_tuning_times_a_durable_page_write_from_its_write() {
    within("write_durable", || {
        holds_the_write(
            floor_with_write_time(65, |a| {
                let pages = a.provision_page_region("commits", 64 << 10).unwrap();
                Box::new(move |i| {
                    let pos = pages.pos((i % 16) * 4096).unwrap();
                    let _rc = pages.write_durable(pos, &[i as u8; 4096]).unwrap();
                })
            }),
            1,
        );
    });
}

#[test]
fn test_auto_tuning_times_a_durable_append_from_its_write() {
    within("append_durable", || {
        holds_the_write(
            floor_with_write_time(66, |a| {
                let r = a.provision_append_region("commits", 16 << 20).unwrap();
                Box::new(move |i| {
                    let _rc = r.append_durable(&[i as u8; 512]).unwrap();
                })
            }),
            1,
        );
    });
}

#[test]
fn test_auto_tuning_times_a_page_batch_from_its_writes() {
    within("page batch", || {
        holds_the_write(
            floor_with_write_time(67, |a| {
                let pages = a.provision_page_region("commits", 64 << 10).unwrap();
                Box::new(move |i| {
                    let mut b = pages.batch();
                    b.write(pages.pos((i % 8) * 8192).unwrap(), &[i as u8; 4096])
                        .unwrap();
                    b.write(pages.pos((i % 8) * 8192 + 4096).unwrap(), &[1; 4096])
                        .unwrap();
                    let _rc = b.commit().unwrap();
                })
            }),
            2,
        );
    });
}

#[test]
fn test_auto_tuning_times_an_append_batch_from_its_write() {
    within("append batch", || {
        holds_the_write(
            floor_with_write_time(68, |a| {
                let r = a.provision_append_region("commits", 16 << 20).unwrap();
                Box::new(move |i| {
                    let mut b = r.batch();
                    b.append(&[i as u8; 100]).unwrap();
                    b.append(&[2; 100]).unwrap();
                    let _rc = b.commit().unwrap();
                })
            }),
            1,
        );
    });
}

#[test]
fn test_auto_tuning_times_a_separate_sync_from_its_barrier() {
    within("sync_through", || {
        // A sync after an append made earlier has no entry before the
        // write: timed from its barrier, only the flush's 1 ms is in it.
        let floor = floor_with_write_time(69, |a| {
            let r = a.provision_append_region("commits", 16 << 20).unwrap();
            Box::new(move |i| {
                let t = r.append(&[i as u8; 512]).unwrap();
                let _rc = r.sync_through(&t).unwrap();
            })
        });
        assert!(
            (1_000_000..2_000_000).contains(&floor),
            "floor p99 {floor} ns"
        );
    });
}

/// Every completion of a commit-class `sub` (one operation), each a
/// success.
fn settle(sub: &mut store_io_engine::Submitter<SimPlatform>) {
    let done = drain(sub);
    assert!(
        !done.is_empty() && done.iter().all(|c| c.outcome.is_ok()),
        "{done:?}"
    );
}

#[test]
fn test_auto_tuning_times_a_submitter_s_durable_append_from_its_write() {
    within("Submitter durable append", || {
        holds_the_write(
            floor_with_write_time(72, |a| {
                let r = a.provision_append_region("commits", 16 << 20).unwrap();
                let mut sub = a.submitter(SubmitterConfig::default()).unwrap();
                Box::new(move |i| {
                    let buf = sub.take_buf(512).unwrap();
                    let _pos = sub.append(&r, buf, WriteMode::Durable, i).unwrap();
                    settle(&mut sub);
                })
            }),
            1,
        );
    });
}

#[test]
fn test_auto_tuning_times_a_submitter_s_durable_page_write_from_its_write() {
    within("Submitter durable write", || {
        holds_the_write(
            floor_with_write_time(73, |a| {
                let pages = a.provision_page_region("commits", 64 << 10).unwrap();
                let mut sub = a.submitter(SubmitterConfig::default()).unwrap();
                Box::new(move |i| {
                    let pos = pages.pos((i % 16) * 4096).unwrap();
                    let buf = sub.take_buf(4096).unwrap();
                    sub.write(&pages, pos, buf, WriteMode::Durable, i).unwrap();
                    settle(&mut sub);
                })
            }),
            1,
        );
    });
}

#[test]
fn test_auto_tuning_leaves_a_submitter_s_caller_s_time_away_out() {
    within("Submitter caller away", || {
        // The caller works 5 ms after submitting its durable write, submits
        // a plain one, and works 5 ms more before collecting both: its work
        // is no commit's latency, so the sample is the two writes' and the
        // flush's 3 ms (D-161), never 13.
        holds_the_write(
            floor_with_write_time_on(75, |a, p| {
                let r = a.provision_append_region("commits", 16 << 20).unwrap();
                let mut sub = a.submitter(SubmitterConfig::default()).unwrap();
                let p = p.clone();
                Box::new(move |i| {
                    let away = || p.with_world(|w| w.advance_clock_ns(5_000_000));
                    let buf = sub.take_buf(512).unwrap();
                    let _pos = sub.append(&r, buf, WriteMode::Durable, i).unwrap();
                    away();
                    let buf = sub.take_buf(512).unwrap();
                    let _pos = sub.append(&r, buf, WriteMode::Plain, i).unwrap();
                    away();
                    settle(&mut sub);
                })
            }),
            2,
        );
    });
}

#[test]
fn test_auto_tuning_leaves_a_polling_caller_s_time_away_out() {
    within("Submitter caller away, reaping", || {
        // As above, the caller collecting by `reap` alone.
        holds_the_write(
            floor_with_write_time_on(76, |a, p| {
                let r = a.provision_append_region("commits", 16 << 20).unwrap();
                let mut sub = a.submitter(SubmitterConfig::default()).unwrap();
                let p = p.clone();
                Box::new(move |i| {
                    let buf = sub.take_buf(512).unwrap();
                    let _pos = sub.append(&r, buf, WriteMode::Durable, i).unwrap();
                    p.with_world(|w| w.advance_clock_ns(5_000_000));
                    let start = std::time::Instant::now();
                    let mut done = Vec::new();
                    while done.is_empty() {
                        assert!(
                            start.elapsed() < std::time::Duration::from_secs(10),
                            "never completed"
                        );
                        done.extend(sub.reap());
                        std::thread::yield_now();
                    }
                    assert!(done.iter().all(|c| c.outcome.is_ok()), "{done:?}");
                })
            }),
            1,
        );
    });
}

/// A caller that looks once while its durable write is still in flight
/// (`look`, the write's completion held back from it), then works 5 ms
/// before collecting it: the 5 ms are no commit's latency (D-161), so the
/// sample is the write's and the flush's 2 ms, never 7.
fn away_after_a_look(
    seed: u64,
    look: fn(&mut store_io_engine::Submitter<SimPlatform>, &SimPlatform),
) {
    holds_the_write(
        floor_with_write_time_on(seed, move |a, p| {
            let r = a.provision_append_region("commits", 16 << 20).unwrap();
            let mut sub = a.submitter(SubmitterConfig::default()).unwrap();
            let p = p.clone();
            Box::new(move |i| {
                let buf = sub.take_buf(512).unwrap();
                let _pos = sub.append(&r, buf, WriteMode::Durable, i).unwrap();
                look(&mut sub, &p);
                p.with_world(|w| w.advance_clock_ns(5_000_000));
                settle(&mut sub);
            })
        }),
        1,
    );
}

#[test]
fn test_auto_tuning_leaves_the_time_away_after_a_reap_out() {
    within("away after a reap", || {
        away_after_a_look(77, |sub, p| {
            p.with_world(|w| w.hold_reaps(1));
            let _none = sub.reap().count();
        });
    });
}

#[test]
fn test_auto_tuning_leaves_the_time_away_after_a_wait_out() {
    within("away after a wait", || {
        away_after_a_look(78, |sub, p| {
            p.with_world(|w| w.hold_reaps(1));
            let _none = sub.wait(0).unwrap().count();
        });
    });
}

#[test]
fn test_auto_tuning_leaves_the_time_away_after_a_failed_wait_out() {
    within("away after a failed wait", || {
        away_after_a_look(79, |sub, p| {
            p.with_world(|w| {
                let next = w.waits() + 1;
                w.faults_mut().fail_wait = Some((next, 5));
            });
            assert!(sub.wait(1).is_err(), "the wait was to fail");
        });
    });
}

#[test]
fn test_auto_tuning_times_a_submitter_s_barrier_from_its_call() {
    within("Submitter barrier", || {
        // A barrier for a write made earlier: no entry before the write,
        // so only the flush's 1 ms is in its sample.
        let floor = floor_with_write_time(74, |a| {
            let r = a.provision_append_region("commits", 16 << 20).unwrap();
            let mut sub = a.submitter(SubmitterConfig::default()).unwrap();
            Box::new(move |i| {
                let t = r.append(&[i as u8; 512]).unwrap();
                sub.barrier(&t, i).unwrap();
                settle(&mut sub);
            })
        });
        assert!(
            (1_000_000..2_000_000).contains(&floor),
            "floor p99 {floor} ns"
        );
    });
}

/// A power-safe store's forced region (D-102), its commits `len` bytes
/// written in `writes` submissions of 1 ms each and then flushed (1 ms):
/// each commit is one sample, from before its write (D-160).
fn forced_commits(seed: u64, opts: StoreOptions, len: usize, writes: u64) {
    let p = two_devices(seed, DeviceKind::PowerSafe);
    let a = Store::create(p.clone(), Path::new("/a"), opts).unwrap();
    advance(&p, SECOND);
    let log = a.provision_append_region("tune-log", 16 << 20).unwrap();
    let pages = a.provision_page_region("commits", 1 << 20).unwrap();
    pages.set_force_data_sync(true);
    let mut sub = background(&a);
    let clock = p.clone();
    p.with_world(|w| {
        w.set_submit_probe(Some(Arc::new(move || {
            clock.with_world(|w| w.advance_clock_ns(1_000_000));
        })))
    });
    let data = vec![3u8; len];
    let mut round = |i: u64| {
        let _maybe = sub.append(&log, sub.take_buf(4096).unwrap(), WriteMode::Plain, i);
        let pos = pages.pos((i % 4) * (256 << 10)).unwrap();
        let _rc = pages.write_durable(pos, &data).unwrap();
        let _done = drain(&mut sub);
    };
    // One sample per commit: 150 commits (well inside 2 s) close no
    // window of 200 samples; two each (the write's own as well) would.
    (0..150).for_each(&mut round);
    let early = a.qos().floor_p99_ns;
    assert_eq!(early, 0, "a window closed after 150 commits: {early} ns");
    (150..1200).for_each(&mut round);
    p.with_world(|w| w.set_submit_probe(None));
    let ms = (writes + 1) * 1_000_000;
    let floor = a.qos().floor_p99_ns;
    assert!(
        (ms..ms + 1_000_000).contains(&floor),
        "floor p99 {floor} ns"
    );
}

#[test]
fn test_auto_tuning_times_a_dsync_store_s_forced_flush_from_its_write() {
    within("dsync, forced", || forced_commits(70, tuned(), 4096, 1));
}

#[test]
fn test_auto_tuning_times_a_dsync_store_s_forced_large_commit_once() {
    within("dsync, forced, large", || {
        // Two 128 KiB pieces, past the store's largest I/O: the pump.
        let opts = StoreOptions {
            max_io: 128 << 10,
            ..tuned()
        };
        forced_commits(71, opts, 256 << 10, 2);
    });
}
