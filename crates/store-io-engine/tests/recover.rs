//! `AppendRegion::recover` on the simulator: a log whose records carry a
//! length and a checksum chained over the one before, reopened again and
//! again: every record found once and in order, a half-written one passed
//! over, bytes the device cannot read never taken for the end.

#![allow(clippy::unwrap_used, unused_results, unused_must_use)]

use std::path::{Path, PathBuf};

use store_io_core::error::{CorruptionKind, Error, NotWrittenCause};
use store_io_engine::{AppendRegion, CONTAINER, Store, StoreOptions};
use store_io_format::crc32c::crc32c_append;
use store_io_sim::{SimConfig, SimPlatform};

const DIR: &str = "/db";
const B: u64 = 4096;
/// The bytes a call is given at least.
const LOOK: usize = 64 << 10;

type Log = AppendRegion<SimPlatform>;

fn opts(max_io: usize) -> StoreOptions {
    StoreOptions::default()
        .with_queues(2)
        .with_buffers_per_class(16)
        .with_max_io(max_io)
        .with_keyed_fill(true)
}

fn sim(seed: u64, size: u64) -> SimPlatform {
    sim_on(SimConfig::volatile(seed), size)
}

fn sim_on(cfg: SimConfig, size: u64) -> SimPlatform {
    let p = SimPlatform::new(cfg);
    let s = Store::create(p.clone(), Path::new(DIR), opts(1 << 17)).unwrap();
    s.provision_append_region("wal", size).unwrap();
    p
}

fn open(p: &SimPlatform) -> (Store<SimPlatform>, Log) {
    let s = Store::open(p.clone(), Path::new(DIR), opts(1 << 17)).unwrap();
    let wal = s.append_region("wal").unwrap();
    (s, wal)
}

/// The log's framing: `[length][checksum][bytes]`, the length of all of it,
/// the checksum over the one before and the bytes.
#[derive(Clone, Default)]
struct Chain {
    last: u32,
    /// Where each record was, and its bytes.
    seen: Vec<(u64, Vec<u8>)>,
    /// The fewest bytes a call got before the region's last 64 KiB.
    least: Option<usize>,
}

impl Chain {
    fn sum(&self, bytes: &[u8]) -> u32 {
        crc32c_append(self.last, bytes)
    }

    /// The next record, `bytes` in it.
    fn frame(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.last = self.sum(bytes);
        let mut r = (bytes.len() as u32 + 8).to_le_bytes().to_vec();
        r.extend_from_slice(&self.last.to_le_bytes());
        r.extend_from_slice(bytes);
        r
    }

    fn at(&mut self, size: u64, at: u64, bytes: &[u8]) -> Option<usize> {
        assert!(!bytes.is_empty(), "asked about nothing at {at}");
        if at + LOOK as u64 <= size {
            self.least = Some(self.least.map_or(bytes.len(), |l| l.min(bytes.len())));
        }
        let word = |i: usize| Some(u32::from_le_bytes(bytes.get(i..i + 4)?.try_into().unwrap()));
        let length = word(0)? as usize;
        if length < 9 {
            return None;
        }
        let Some(record) = bytes.get(8..length) else {
            return Some(length);
        };
        if word(4)? != self.sum(record) {
            return None;
        }
        self.last = self.sum(record);
        self.seen.push((at, record.to_vec()));
        Some(length)
    }
}

fn recover(wal: &Log, from: u64) -> (Result<u64, Error>, Chain) {
    let mut c = Chain::default();
    let size = wal.size();
    let r = wal.recover(from, |at, bytes| c.at(size, at, bytes));
    (r, c)
}

fn bytes(i: usize, len: usize) -> Vec<u8> {
    (0..len).map(|j| (i * 31 + j * 7 + 1) as u8).collect()
}

/// Appends `r` alone; where it lies.
fn put(wal: &Log, r: &[u8]) -> u64 {
    let at = wal.tail().unwrap();
    wal.append(r).unwrap();
    at
}

fn unpositioned(wal: &Log) {
    let e = wal.append(b"x").unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::NotPositioned,
                ..
            }
        ),
        "{e:?}"
    );
}

/// A record cut short in the middle of a block, then records acknowledged
/// after a recovery: the next recovery passes over the one and finds the
/// others.
#[test]
fn test_records_behind_a_half_written_one_are_found_again() {
    let p = sim(9401, 1 << 20);
    let mut c = Chain::default();
    let mut all = Vec::new();
    for life in 0..4usize {
        let (s, wal) = open(&p);
        let (end, seen) = recover(&wal, 0);
        assert_eq!(
            seen.seen.iter().map(|r| &r.1).collect::<Vec<_>>(),
            all.iter().collect::<Vec<_>>()
        );
        assert_eq!(end.unwrap(), life as u64 * B, "the block after the last");
        let mut batch = wal.batch();
        for k in 0..3 {
            let b = bytes(life * 3 + k, 100);
            batch.append(&c.frame(&b)).unwrap();
            all.push(b);
        }
        // On its way as the power failed: its checksum is not its bytes'.
        let mut torn = c.clone().frame(&bytes(99, 60));
        torn[30] ^= 1;
        batch.append(&torn).unwrap();
        batch.commit().unwrap();
        drop((wal, s));
    }
}

/// Lives of a log, each with appends, batches and combined records of any
/// size, each ending in something half written: every record is found, once,
/// in order, where it was put.
#[test]
fn test_every_record_is_found_whatever_wrote_it() {
    for seed in 0..12u64 {
        let p = sim(9410 + seed, 16 << 20);
        let mut state = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed + 1);
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 20) as usize % n
        };
        let mut c = Chain::default();
        let mut all: Vec<(u64, Vec<u8>)> = Vec::new();
        for _life in 0..5 {
            let (s, wal) = open(&p);
            let (end, seen) = recover(&wal, 0);
            let end = end.unwrap();
            assert!(seen.seen == all, "seed {seed}");
            assert!(seen.least.is_none_or(|l| l >= LOOK), "{:?}", seen.least);
            assert_eq!(wal.tail(), Some(end));
            for _ in 0..next(8) {
                let len = |r: usize| match r {
                    0..=5 => 1 + r * 40,
                    6 => 4080,
                    7 => 70_000,
                    8 => 4088,
                    _ => 300_000,
                };
                match next(3) {
                    0 => {
                        let b = bytes(all.len(), len(next(10)));
                        let at = put(&wal, &c.frame(&b));
                        all.push((at, b));
                    }
                    1 => {
                        let mut batch = wal.batch();
                        let mut put = Vec::new();
                        for k in 0..1 + next(20) {
                            let b = bytes(all.len() + k, len(next(8)));
                            put.push((batch.append(&c.frame(&b)).unwrap(), b));
                        }
                        let (start, _r) = batch.commit().unwrap();
                        all.extend(put.into_iter().map(|(at, b)| (start.record(at), b)));
                    }
                    _ => {
                        let log = wal.combining().unwrap();
                        for _ in 0..1 + next(60) {
                            let b = bytes(all.len(), len(next(6)));
                            let at = log.append(&c.frame(&b)).unwrap().offset();
                            all.push((at, b));
                        }
                    }
                }
            }
            // Half written: cut, or whole with a gap before it.
            let mut lost = c.clone();
            let mut torn = lost.frame(&bytes(7, 1 + next(9000)));
            if next(2) == 0 {
                torn = lost.frame(&bytes(8, 50));
            } else {
                let at = torn.len() - 1;
                torn[at] ^= 0x40;
            }
            wal.append(&torn).unwrap();
            drop((wal, s));
        }
    }
}

/// An empty log, one that fills its region, and a later start.
#[test]
fn test_an_empty_log_a_full_one_and_a_later_start() {
    let p = sim(9430, 40 * B);
    let (s, wal) = open(&p);
    assert_eq!(recover(&wal, 0).0, Ok(0));
    let mut c = Chain::default();
    let mut starts = Vec::new();
    for i in 0..40 {
        // Records that end exactly at a block's end, then others.
        let len = if i % 2 == 0 { B as usize - 8 } else { 77 };
        starts.push(put(&wal, &c.frame(&bytes(i, len))));
    }
    drop((wal, s));
    let (s, wal) = open(&p);
    let (end, seen) = recover(&wal, 0);
    assert_eq!(end, Ok(40 * B), "full");
    assert_eq!(seen.seen.len(), 40);
    let e = wal.append(b"x").unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::RegionFull,
                ..
            }
        ),
        "{e:?}"
    );
    drop((wal, s));
    // From the last record but two on, its chain known.
    let (_s, wal) = open(&p);
    let mut later = Chain {
        last: 0,
        ..Chain::default()
    };
    for i in 0..37 {
        let len = if i % 2 == 0 { B as usize - 8 } else { 77 };
        later.frame(&bytes(i, len));
    }
    let size = wal.size();
    let end = wal.recover(starts[37], |at, b| later.at(size, at, b));
    assert_eq!(end, Ok(40 * B));
    assert_eq!(
        later.seen.iter().map(|r| r.0).collect::<Vec<_>>(),
        &starts[37..]
    );
}

/// Lengths no record can have: none, and one past the region's end. Each is
/// no record, not a wait for more bytes.
#[test]
fn test_a_length_no_record_can_have_is_no_record() {
    let p = sim(9440, 64 * B);
    for length in [0, 64 * B as usize + 1, usize::MAX] {
        let (_s, wal) = open(&p);
        let mut calls = 0;
        let end = wal.recover(0, |at, _| {
            calls += 1;
            assert_eq!(at, 0);
            Some(length)
        });
        assert_eq!((end, calls), (Ok(0), 1), "{length}");
    }
    // As long as the region: asked again, with all of it.
    let (_s, wal) = open(&p);
    let mut got = Vec::new();
    let end = wal.recover(0, |_, b| {
        got.push(b.len());
        Some(64 * B as usize)
    });
    assert_eq!(end, Ok(64 * B));
    assert_eq!(got.last(), Some(&(64 * B as usize)));
    assert_eq!(got.len(), 2);
}

/// What the device cannot read is an error, with the range, and the region
/// stays unpositioned: under a record, in one, and just past the last. Far
/// past the end it is not looked at.
#[test]
fn test_unreadable_bytes_are_never_the_end() {
    let p = sim(9450, 4 << 20);
    let mut c = Chain::default();
    let (s, wal) = open(&p);
    recover(&wal, 0).0.unwrap();
    let first = c.frame(&bytes(1, 5000));
    wal.append(&first).unwrap();
    let big = put(&wal, &c.frame(&bytes(2, 200_000)));
    let last = put(&wal, &c.frame(&bytes(3, 10)));
    wal.append_durable(b"no record").unwrap();
    let after = last + B;
    drop((wal, s));
    let (id, data) = p.with_world(|w| {
        let id = w.file_id(&PathBuf::from(DIR), CONTAINER).unwrap();
        let m = w.media_of(&PathBuf::from(DIR), CONTAINER).unwrap();
        (
            id,
            (0..m.len())
                .step_by(B as usize)
                .find(|&i| m[i..].starts_with(&first))
                .unwrap() as u64,
        )
    });
    let bad = |at: u64| {
        p.with_world(|w| w.faults_mut().bad_ranges = vec![(id, data + at, data + at + B)])
    };
    for (what, at, seen) in [
        ("the first record's header", 0, 0),
        ("the second's header", big, 1),
        ("the second's bytes", big + 100_000 / B * B, 1),
        ("the last record", last, 2),
        ("the block after the last", after, 3),
        ("within the look past it", after + 3 * B, 3),
    ] {
        bad(at);
        let (_s, wal) = open(&p);
        let (r, c) = recover(&wal, 0);
        let e = r.unwrap_err();
        let Error::Corruption {
            kind: CorruptionKind::MediaError,
            ctx,
            ..
        } = &e
        else {
            panic!("{what}: {e:?}");
        };
        assert_eq!(ctx.range.map(|r| r.start), Some(at), "{what}");
        assert!(ctx.region.is_some(), "{what}");
        assert_eq!(c.seen.len(), seen, "{what}");
        unpositioned(&wal);
        // The caller's own answer still goes.
        assert_eq!(wal.resume_at(after), Ok(after));
    }
    bad(after + LOOK as u64);
    let (_s, wal) = open(&p);
    let (r, c) = recover(&wal, 0);
    assert_eq!((r, c.seen.len()), (Ok(after), 3), "far past the end");
}

/// Refused before a byte is read: read-only, poisoned, a misaligned start;
/// and a region positioned already is never moved back.
#[test]
fn test_what_it_refuses() {
    let p = sim(9460, 1 << 20);
    let none = |_: u64, _: &[u8]| -> Option<usize> { panic!("asked for a record") };
    let cause = |r: Result<u64, Error>| match r {
        Err(Error::NotWritten { cause, .. }) => cause,
        r => panic!("{r:?}"),
    };
    {
        let s = Store::open_readonly(p.clone(), Path::new(DIR), opts(1 << 17)).unwrap();
        let wal = s.append_region("wal").unwrap();
        assert_eq!(cause(wal.recover(0, none)), NotWrittenCause::ReadOnly);
    }
    let (s, wal) = open(&p);
    assert_eq!(cause(wal.recover(1, none)), NotWrittenCause::Misaligned);
    assert_eq!(
        cause(wal.recover((1 << 20) + B, none)),
        NotWrittenCause::OutOfBounds
    );
    unpositioned(&wal);
    assert_eq!(
        wal.recover(1 << 20, none),
        Ok(1 << 20),
        "nothing left to walk"
    );
    drop((s, wal));
    let (s, wal) = open(&p);
    recover(&wal, 0).0.unwrap();
    let mut c = Chain::default();
    wal.append(&c.frame(b"one")).unwrap();
    assert_eq!(wal.recover(0, |_, _| None), Ok(B), "never backwards");
    assert_eq!(wal.tail(), Some(B));
    s.poison();
    assert!(matches!(wal.recover(0, none), Err(Error::Poisoned { .. })));
}

/// One sector lost anywhere: every record is found, or it is an error that
/// names the sector, with the records before it seen. A record on the sector
/// is always an error, and one that ends before its block never is missed.
#[test]
fn test_a_lost_sector_anywhere_is_an_error_or_no_loss() {
    for sector in [512, 4096] {
        lost_sectors(sector);
    }
}

/// On a drive of `sector` bytes a sector: smaller than a block, the bytes
/// before it in its block are read.
fn lost_sectors(sector: u32) {
    let p = sim_on(
        SimConfig {
            logical_block: sector,
            ..SimConfig::volatile(9470)
        },
        1 << 20,
    );
    let sector = u64::from(sector);
    let mut c = Chain::default();
    let mut all: Vec<(u64, u64)> = Vec::new();
    let mark = c.frame(&bytes(0, 700));
    {
        let (_s, wal) = open(&p);
        recover(&wal, 0).0.unwrap();
        let mut note = |at: u64, len: usize| all.push((at, at + len as u64 + 8));
        note(put(&wal, &mark), 700);
        for (i, len) in [90_000usize, 10, 3000].into_iter().enumerate() {
            note(put(&wal, &c.frame(&bytes(i, len))), len);
        }
        let mut batch = wal.batch();
        let mut at = wal.tail().unwrap();
        for i in 0..90usize {
            let len = 40 + i * 5;
            batch.append(&c.frame(&bytes(i, len))).unwrap();
            note(at, len);
            at += len as u64 + 8;
        }
        batch.commit().unwrap();
    }
    let (id, data) = p.with_world(|w| {
        let id = w.file_id(&PathBuf::from(DIR), CONTAINER).unwrap();
        let m = w.media_of(&PathBuf::from(DIR), CONTAINER).unwrap();
        let at = (0..m.len()).step_by(B as usize);
        (
            id,
            at.into_iter().find(|&i| m[i..].starts_with(&mark)).unwrap() as u64,
        )
    });
    let end = all.last().unwrap().1.next_multiple_of(B);
    let mut errors = 0;
    for bad in (0..end + LOOK as u64 + 2 * B).step_by(sector as usize) {
        let lost = (id, data + bad, data + bad + sector);
        p.with_world(|w| w.faults_mut().bad_ranges = vec![lost]);
        let (_s, wal) = open(&p);
        let (r, c) = recover(&wal, 0);
        let seen: Vec<u64> = c.seen.iter().map(|r| r.0).collect();
        let hit = all
            .iter()
            .any(|&(from, to)| from < bad + sector && bad < to);
        match r {
            Ok(at) => {
                assert_eq!((at, seen.len(), hit), (end, all.len(), false), "at {bad}");
            }
            Err(Error::Corruption {
                kind: CorruptionKind::MediaError,
                ctx,
                ..
            }) => {
                errors += 1;
                assert!(
                    ctx.range.is_some_and(|r| r.start <= bad && bad < r.end),
                    "{ctx:?}"
                );
                let whole = all.iter().filter(|r| r.1 <= bad / B * B).count();
                assert!(seen.len() >= whole, "at {bad}: {} of {whole}", seen.len());
                assert!(seen.iter().zip(&all).all(|(s, a)| *s == a.0), "at {bad}");
                unpositioned(&wal);
            }
            Err(e) => panic!("at {bad}: {e:?}"),
        }
    }
    assert!(errors > 20, "{errors}");
}
