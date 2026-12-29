//! A log (or a page region) whose newest header copy is lost, so that the
//! open serves the generation before it: it says so, and nothing goes over
//! the newer generation's records until the caller has decided. And how
//! often a power cut inside a recycle or a growth, which nobody was told
//! had finished, looks the same.

#![allow(
    clippy::unwrap_used,
    clippy::print_stderr,
    unused_results,
    unused_must_use
)]

mod format2_util;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use format2_util::*;
use store_io_core::error::{Error, NotWrittenCause};
use store_io_engine::{
    AppendRegion, CONTAINER, Chunk, CopyOptions, ExportHeader, ExportOptions, ExportSink,
    RegionInfo, SinkError, Store, StoreSet, StoreSinkOptions, SubmitterConfig, SwapOptions,
    WriteMode, copy_store, store_sink, swap_into,
};
use store_io_format::crc32c::crc32c_append;
use store_io_sim::{CrashMode, Fate, SimConfig, SimPlatform};

const B: u64 = 4096;
const CAP: u64 = 64 * 1024;

type Log = AppendRegion<SimPlatform>;

fn open(p: &SimPlatform) -> Store<SimPlatform> {
    Store::open(p.clone(), Path::new(DIR), opts()).unwrap()
}

fn refused<T: core::fmt::Debug>(r: Result<T, Error>) {
    let e = r.unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::MayBeOlder,
                ..
            }
        ),
        "{e:?}"
    );
}

/// `[length][checksum over the one before and the bytes][bytes]`, the first
/// one's over the region's generation.
fn frame(last: &mut u32, bytes: &[u8]) -> Vec<u8> {
    *last = crc32c_append(*last, bytes);
    let mut r = (bytes.len() as u32 + 8).to_le_bytes().to_vec();
    r.extend_from_slice(&last.to_le_bytes());
    r.extend_from_slice(bytes);
    r
}

/// A walk's function for a log of generation `generation`: the records it
/// proves go to `seen`.
fn chain(generation: u64, seen: &mut Vec<Vec<u8>>) -> impl FnMut(u64, &[u8]) -> Option<usize> + '_ {
    let mut last = generation as u32;
    move |_, bytes| {
        let word = |i: usize| Some(u32::from_le_bytes(bytes.get(i..i + 4)?.try_into().unwrap()));
        let length = word(0)? as usize;
        let record = bytes.get(8..length)?;
        let sum = crc32c_append(last, record);
        if record.is_empty() || word(4)? != sum {
            return None;
        }
        last = sum;
        seen.push(record.to_vec());
        Some(length)
    }
}

/// A sink that keeps nothing.
struct NoSink;

impl ExportSink for NoSink {
    fn begin(&mut self, _: &ExportHeader) -> Result<(), SinkError> {
        Ok(())
    }
    fn region(&mut self, _: &RegionInfo) -> Result<(), SinkError> {
        Ok(())
    }
    fn data(&mut self, _: Chunk) -> Result<(), SinkError> {
        Ok(())
    }
    fn end_region(&mut self) -> Result<(), SinkError> {
        Ok(())
    }
    fn finish(&mut self) -> Result<(), SinkError> {
        Ok(())
    }
}

fn recovered(wal: &Log) -> (Result<u64, Error>, Vec<Vec<u8>>) {
    let mut seen = Vec::new();
    let r = wal.recover(0, chain(wal.generation().get(), &mut seen));
    (r, seen)
}

/// What a lost header copy looks like.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Lost {
    Damaged,
    Unreadable,
    Zeros,
}

/// A log recycled `recycles` times, then three records with receipts, then
/// the store closed or the power gone, then the newest header copy lost.
fn lost(recycles: usize, how: Lost, clean: bool) -> SimPlatform {
    let p = SimPlatform::new(SimConfig::volatile(9911));
    let s = create(&p);
    let mut wal = s.provision_append_region("wal", CAP).unwrap();
    let mut header = 0;
    for i in 0..recycles {
        let mut last = wal.generation().get() as u32;
        wal.append_durable(&frame(&mut last, &[i as u8 + 100; 50]))
            .unwrap();
        let before = media(&p);
        wal = wal.recycle().unwrap();
        let after = media(&p);
        let changed = |i: &usize| before[*i..*i + B as usize] != after[*i..*i + B as usize];
        header = (0..before.len()).step_by(B as usize).find(changed).unwrap();
    }
    let mut last = wal.generation().get() as u32;
    for i in 0..3u8 {
        wal.append_durable(&frame(&mut last, &[i; 100])).unwrap();
    }
    drop(wal);
    if clean {
        drop(s);
    } else {
        crash_open(&p, s);
    }
    let mut b = media(&p)[header..header + B as usize].to_vec();
    match how {
        Lost::Damaged => {
            b[100] ^= 0x5a;
            put(&p, header as u64, &b);
        }
        Lost::Zeros => put(&p, header as u64, &vec![0; B as usize]),
        Lost::Unreadable => p.with_world(|w| {
            let id = w.file_id(&PathBuf::from(DIR), CONTAINER).unwrap();
            w.faults_mut().bad_ranges = vec![(id, header as u64, header as u64 + B)];
        }),
    }
    p
}

/// The generation before the last, a store that knows it, and records that
/// were acknowledged: refused wherever the next append would go over them,
/// said by the handle, the report and a copy's report, and found with the
/// next generation's number.
#[test]
fn test_a_log_whose_newest_header_is_lost_is_never_taken_for_an_empty_one() {
    for recycles in 1..=2 {
        for how in [Lost::Damaged, Lost::Unreadable, Lost::Zeros] {
            // Zeros where the first recycle wrote are a log never recycled:
            // the one loss of them that cannot be told.
            if how == Lost::Zeros && recycles == 1 {
                continue;
            }
            for clean in [true, false] {
                let at = format!("{recycles} recycles, {how:?}, clean {clean}");
                let p = lost(recycles, how, clean);
                let s = open(&p);
                let wal = s.append_region("wal").unwrap();
                let generation = wal.generation().get();
                assert_eq!(generation, recycles as u64, "{at}");
                assert!(wal.may_be_older(), "{at}");
                let told = s.report().metadata.lost_header_writes.len();
                assert_eq!(told, 1, "{at}: the open's report");
                let (r, seen) = recovered(&wal);
                refused(r);
                assert!(seen.is_empty(), "{at}: asked about a record");
                refused(wal.resume_at(0));
                refused(wal.grow(2 * CAP));
                assert!(wal.append(b"x").is_err(), "{at}");
                // What is there is found by the lost generation's number.
                let mut seen = Vec::new();
                let mut one = chain(generation + 1, &mut seen);
                let mut read = Vec::new();
                wal.scan(0, |item| {
                    if let store_io_engine::ScanItem::Data { bytes, .. } = item {
                        read.extend_from_slice(bytes);
                    }
                    core::ops::ControlFlow::Continue(())
                })
                .unwrap();
                for block in read.chunks(B as usize) {
                    if one(0, block).is_none() {
                        break;
                    }
                }
                drop(one);
                assert_eq!(seen, [[0u8; 100], [1; 100], [2; 100]], "{at}");
                // A recycle leaves the lost generation's number out.
                let next = wal.recycle().unwrap();
                assert_eq!(next.generation().get(), generation + 2, "{at}");
                assert!(!next.may_be_older());
                let mut last = next.generation().get() as u32;
                next.append_durable(&frame(&mut last, b"new")).unwrap();
                p.with_world(|w| w.faults_mut().bad_ranges.clear());
                drop((wal, next));
                crash_open(&p, s);
                let s = open(&p);
                let wal = s.append_region("wal").unwrap();
                assert!(!wal.may_be_older(), "{at}: after the recycle");
                assert!(s.report().metadata.lost_header_writes.is_empty(), "{at}");
                let (r, seen) = recovered(&wal);
                assert_eq!((r.unwrap(), seen), (B, vec![b"new".to_vec()]), "{at}");
            }
        }
    }
}

/// Accepted, the older generation is the log: its records, and what is
/// appended after them, are there after the next crash, and nothing is in
/// doubt.
#[test]
fn test_an_older_log_accepted_goes_on() {
    // A recycle cut short that left its block in part: the generation
    // before it still has its records.
    let p = SimPlatform::new(SimConfig::volatile(9912));
    let s = create(&p);
    let wal = s.provision_append_region("wal", CAP).unwrap();
    let mut last = wal.generation().get() as u32;
    wal.append_durable(&frame(&mut last, b"one")).unwrap();
    let before = media(&p);
    drop(wal.recycle().unwrap());
    let after = media(&p);
    let header = (0..before.len())
        .step_by(B as usize)
        .find(|&i| before[i..i + B as usize] != after[i..i + B as usize])
        .unwrap();
    drop(wal);
    crash_open(&p, s);
    let mut b = before[header..header + B as usize].to_vec();
    b[..100].copy_from_slice(&after[header..header + 100]);
    put(&p, header as u64, &b);

    let s = open(&p);
    let wal = s.append_region("wal").unwrap();
    refused(recovered(&wal).0);
    wal.accept_older().unwrap();
    assert!(!wal.may_be_older());
    // Nothing in doubt: nothing written.
    let same = media(&p);
    wal.accept_older().unwrap();
    assert!(same == media(&p), "accepted twice");
    let (r, seen) = recovered(&wal);
    assert_eq!((r.unwrap(), seen), (B, vec![b"one".to_vec()]));
    wal.append_durable(&frame(&mut last, b"two")).unwrap();
    drop(wal);
    crash_open(&p, s);
    let s = open(&p);
    let wal = s.append_region("wal").unwrap();
    assert_eq!((wal.may_be_older(), wal.generation().get()), (false, 1));
    let seen = recovered(&wal).1;
    assert_eq!(seen, [b"one".to_vec(), b"two".to_vec()]);
    // Not on a store open for reading.
    drop((wal, s));
    let p = lost(1, Lost::Damaged, true);
    let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
    let wal = s.append_region("wal").unwrap();
    assert!(wal.may_be_older());
    let e = wal.accept_older().unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::ReadOnly,
                ..
            }
        ),
        "{e:?}"
    );
}

/// A page region says it too, and settles it the same way.
#[test]
fn test_a_page_region_whose_newest_header_is_lost_says_so() {
    let p = SimPlatform::new(SimConfig::volatile(9913));
    let s = create(&p);
    let pages = s.provision_page_region("pages", CAP).unwrap();
    let before = media(&p);
    drop(pages.recycle().unwrap());
    let after = media(&p);
    let header = (0..before.len())
        .step_by(B as usize)
        .find(|&i| before[i..i + B as usize] != after[i..i + B as usize])
        .unwrap();
    drop(pages);
    crash_open(&p, s);
    let mut b = after[header..header + B as usize].to_vec();
    b[100] ^= 1;
    put(&p, header as u64, &b);
    let s = open(&p);
    let pages = s.page_region("pages").unwrap();
    assert!(pages.may_be_older());
    assert_eq!(s.report().metadata.lost_header_writes.len(), 1);
    refused(pages.grow(2 * CAP));
    // Nor written, any way: a page marked with the newer generation would
    // look empty to a caller that has this one.
    let page = [7u8; B as usize];
    let at = || pages.pos(0).unwrap();
    refused(pages.write(at(), &page));
    refused(pages.write_durable(at(), &page));
    refused(pages.batch().write(at(), &page));
    let set = StoreSet::new(vec![s.clone()]).unwrap();
    refused(set.ditto_pages(&[(&pages, at())], &page));
    let mut sub = s.submitter(SubmitterConfig::default()).unwrap();
    let buf = sub.take_buf(B as usize).unwrap();
    assert!(sub.write(&pages, at(), buf, WriteMode::Plain, 1).is_err());
    drop(sub);
    pages.accept_older().unwrap();
    pages.write_durable(at(), &page).unwrap();
    assert!(!pages.may_be_older());
    pages.grow(2 * CAP).unwrap();
    drop(pages);
    crash_open(&p, s);
    let s = open(&p);
    assert!(!s.page_region("pages").unwrap().may_be_older());
}

/// The power cut at every step of a recycle and of a growth, each write the
/// drive still held then kept, lost, or cut after each of its 512-byte
/// sectors. A header of up to 20 extents lies in its block's first sector,
/// which a drive writes whole or not at all: no such cut leaves a doubt.
/// Past that one can, and only where a write is torn.
#[test]
fn test_a_cut_recycle_or_growth_is_in_doubt_only_past_twenty_extents() {
    // [states, in doubt, with a write torn] by operation.
    let mut told: BTreeMap<&str, [u32; 3]> = BTreeMap::new();
    for (name, recycles, growths) in [
        ("recycle 1", 0, 0),
        ("recycle 2", 1, 0),
        ("growth", 1, 0),
        ("recycle, 20 extents", 0, 19),
        ("recycle, 24 extents", 0, 23),
        ("growth, 24 extents", 0, 23),
    ] {
        for k in 1..60u64 {
            let mut cut = false;
            let mut fates = vec![vec![Fate::Kept]];
            while let Some(fate) = fates.pop() {
                let p = SimPlatform::new(SimConfig {
                    logical_block: 512,
                    ..SimConfig::volatile(9914)
                });
                let s = create(&p);
                let mut wal = s.provision_append_region("wal", CAP).unwrap();
                for _ in 0..growths {
                    wal.grow(wal.capacity() + B).unwrap();
                }
                for _ in 0..recycles {
                    wal = wal.recycle().unwrap();
                }
                let steps = Arc::new(AtomicU64::new(0));
                let count = Arc::clone(&steps);
                p.with_world(|w| {
                    w.set_step_probe(Some(Arc::new(move || {
                        count.fetch_add(1, Ordering::SeqCst) + 1 == k
                    })));
                });
                let _cut_or_not = if name.starts_with("growth") {
                    wal.grow(wal.capacity() + B).map(|_| ())
                } else {
                    wal.recycle().map(|_| ())
                };
                cut = steps.load(Ordering::SeqCst) >= k;
                let held = p.with_world(|w| {
                    w.set_step_probe(None);
                    w.cached_writes()
                });
                // The first of a step finds how many writes there are.
                if fate == [Fate::Kept] && held > 0 {
                    let one = (1..8).map(Fate::Torn).chain([Fate::Lost]);
                    for f in one {
                        for i in 0..held.min(3) {
                            let mut all = vec![Fate::Kept; held];
                            all[held - 1 - i] = f;
                            fates.push(all);
                        }
                    }
                }
                let mut all = fate.clone();
                all.resize(held, Fate::Kept);
                p.with_world(|w| w.cut_power());
                drop((s, wal));
                p.with_world(|w| w.crash(&CrashMode::Exact(all.clone())));
                let s = open(&p);
                let torn = all.iter().any(|f| matches!(f, Fate::Torn(_)));
                let doubt = s.append_region("wal").unwrap().may_be_older();
                let t = told.entry(name).or_default();
                t[0] += 1;
                t[1] += u32::from(doubt);
                t[2] += u32::from(torn);
                assert!(torn || !doubt, "{name}, step {k}, {all:?}");
                assert!(!doubt || growths > 19, "{name}, step {k}, {all:?}");
            }
            if !cut {
                break;
            }
        }
    }
    eprintln!("operation: [states, in doubt, with a torn write]: {told:?}");
    assert!(told["recycle, 24 extents"][1] > 0, "{told:?}");
    assert!(told.values().all(|t| t[2] > 0), "{told:?}");
}

/// The two blocks of the log's header pair in [`lost`]'s store.
fn header_blocks(p: &SimPlatform) -> [u64; 2] {
    let q = SimPlatform::new(SimConfig::volatile(9911));
    let s = create(&q);
    let wal = s.provision_append_region("wal", CAP).unwrap();
    let before = media(&q);
    drop(wal.recycle().unwrap());
    let after = media(&q);
    let b = (0..before.len())
        .step_by(B as usize)
        .find(|&i| before[i..i + B as usize] != after[i..i + B as usize])
        .unwrap() as u64;
    assert!(media(p).len() as u64 > b);
    [b - B, b]
}

fn damage(p: &SimPlatform, at: u64) {
    let i = at as usize;
    let mut b = media(p)[i..i + B as usize].to_vec();
    b[100] ^= 0x5a;
    put(p, at, &b);
}

/// How many records of `generation` lie from the log's start on.
fn walked(wal: &Log, generation: u64) -> usize {
    let mut all = Vec::new();
    wal.scan(0, |item| {
        if let store_io_engine::ScanItem::Data { bytes, .. } = item {
            all.extend_from_slice(bytes);
        }
        core::ops::ControlFlow::Continue(())
    })
    .unwrap();
    let mut seen = Vec::new();
    let mut one = chain(generation, &mut seen);
    for block in all.chunks(B as usize) {
        if one(0, block).is_none() {
            break;
        }
    }
    drop(one);
    seen.len()
}

/// The records a caller who takes the documented steps ends up with: those
/// of the next generation where there are any, else what `recover` gives
/// once the generation in use is accepted.
fn by_the_steps(wal: &Log) -> usize {
    if wal.may_be_older() {
        refused(wal.resume_at(0));
        let newer = walked(wal, wal.generation().get() + 1);
        if newer > 0 {
            return newer;
        }
        wal.accept_older().unwrap();
    }
    let (r, seen) = recovered(wal);
    r.unwrap();
    seen.len()
}

fn records(wal: &Log, n: u8) {
    let mut last = wal.generation().get() as u32;
    for i in 0..n {
        wal.append_durable(&frame(&mut last, &[i; 100])).unwrap();
    }
}

/// The ways out of a doubt, the power cut at every step of them; then five
/// records with receipts, and either copy of the header damaged. Whoever
/// takes the documented steps has the five, and no number was given to two
/// generations.
#[test]
fn test_a_second_lost_header_costs_nothing() {
    let (mut cuts, mut half) = (0u32, 0u32);
    for way in [
        "recycle",
        "accept, then recycle",
        "accept, crash, then recycle",
        "accept and recycle, cut in either",
    ] {
        for k in 1..80u64 {
            let mut cut = false;
            for (mode, block) in [
                (CrashMode::KeepAll, 0),
                (CrashMode::KeepAll, 1),
                (CrashMode::LoseAll, 0),
                (CrashMode::LoseAll, 1),
            ] {
                let at = format!("{way}, step {k}, {mode:?}, block {block}");
                let p = lost(1, Lost::Damaged, false);
                let blocks = header_blocks(&p);
                let s = open(&p);
                let mut wal = s.append_region("wal").unwrap();
                let mut s = s;
                let either = way == "accept and recycle, cut in either";
                if way != "recycle" && !either {
                    wal.accept_older().unwrap();
                    assert_eq!(recovered(&wal).0.unwrap(), 0, "{at}");
                }
                if way == "accept, crash, then recycle" {
                    drop(wal);
                    crash_open(&p, s);
                    s = open(&p);
                    wal = s.append_region("wal").unwrap();
                    assert!(!wal.may_be_older(), "{at}: accepted");
                }
                let steps = Arc::new(AtomicU64::new(0));
                let count = Arc::clone(&steps);
                p.with_world(|w| {
                    w.set_step_probe(Some(Arc::new(move || {
                        count.fetch_add(1, Ordering::SeqCst) + 1 == k
                    })));
                });
                // Made and settled: cut between its two writes it is made,
                // and its handle says that it is still in doubt.
                let accepted = !either || wal.accept_older().is_ok();
                let done = accepted && wal.recycle().is_ok_and(|w| !w.may_be_older());
                cut |= steps.load(Ordering::SeqCst) >= k;
                p.with_world(|w| w.set_step_probe(None));
                p.with_world(|w| w.cut_power());
                drop((s, wal));
                p.with_world(|w| w.crash(&mode));

                let s = open(&p);
                let mut wal = s.append_region("wal").unwrap();
                let now = wal.generation().get();
                assert!(now == 3 || (now == 1 && !done), "{at}: {now}");
                assert!(!done || !wal.may_be_older(), "{at}");
                half += u32::from(now == 3 && wal.may_be_older());
                if now == 1 {
                    // As before: the caller recycles again.
                    wal = wal.recycle().unwrap();
                    assert_eq!(wal.generation().get(), 3, "{at}");
                } else {
                    assert_eq!(by_the_steps(&wal), 0, "{at}: old records");
                }
                records(&wal, 5);
                drop(wal);
                crash_open(&p, s);
                damage(&p, blocks[block]);

                let s = open(&p);
                let wal = s.append_region("wal").unwrap();
                let used = wal.generation().get();
                assert_eq!(by_the_steps(&wal), 5, "{at}: records lost");
                // And once more round: a number of its own, nothing in it.
                let next = wal.recycle().unwrap();
                let number = next.generation().get();
                assert!(number > used, "{at}");
                drop((wal, next));
                crash_open(&p, s);
                let s = open(&p);
                let wal = s.append_region("wal").unwrap();
                assert_eq!(recovered(&wal), (Ok(0), Vec::new()), "{at}: {number}");
                cuts += 1;
            }
            if !cut {
                break;
            }
        }
    }
    // Two header writes and their flushes, and the call left whole.
    assert!(cuts >= 40 && half >= 16, "{cuts} cuts, {half} between");
}

/// An older generation accepted, appended to, then recycled: the lost
/// one's records, of the same length, still lie behind the new ones and
/// are not taken for theirs. The number stays left out over a growth, a
/// reopen, a copy and an export.
#[test]
fn test_a_lost_number_is_never_given_out_again() {
    for copied in ["no", "crashed", "copied", "exported"] {
        let p = lost(1, Lost::Damaged, false);
        let s = open(&p);
        let wal = s.append_region("wal").unwrap();
        wal.accept_older().unwrap();
        recovered(&wal).0.unwrap();
        records(&wal, 1);
        wal.grow(2 * CAP).unwrap();
        drop(wal);
        if copied == "crashed" {
            crash_open(&p, s);
        } else {
            drop(s);
        }
        let mut dir = Path::new(DIR);
        let to = Path::new("/copy");
        if copied == "exported" {
            let s = Store::open_readonly(p.clone(), dir, opts()).unwrap();
            let so = StoreSinkOptions::default().with_store(opts());
            let mut sink = store_sink(p.clone(), to, so).unwrap();
            assert!(s.export(&mut sink).unwrap().maybe_older.is_empty());
            let i = &sink.restored()[0];
            assert_eq!((i.maybe_older, i.next_used), (false, true));
            dir = to;
        }
        if copied == "copied" {
            let o = CopyOptions::default().with_store(opts());
            let r = copy_store(p.clone(), dir, to, o).unwrap();
            assert!(r.maybe_older.is_empty(), "settled");
            dir = to;
        }
        let s = Store::open(p.clone(), dir, opts()).unwrap();
        let wal = s.append_region("wal").unwrap();
        assert!(!wal.may_be_older());
        let old = wal;
        let wal = old.recycle().unwrap();
        drop(old);
        assert_eq!(wal.generation().get(), 3, "copied {copied}");
        assert_eq!(walked(&wal, 2), 0, "the first is overwritten");
        records(&wal, 1);
        drop(wal);
        crash_open(&p, s);
        let s = Store::open(p.clone(), dir, opts()).unwrap();
        let wal = s.append_region("wal").unwrap();
        assert_eq!(by_the_steps(&wal), 1, "copied {copied}");
        // A settled one is recycled as any other: one on.
        assert_eq!(wal.recycle().unwrap().generation().get(), 4);
    }
}

/// Accepted, then either copy of the header lost in any way: the lost
/// generation's number is never given out again, and what was written since
/// is found. After a region's very first recycle the other copy is the one
/// it was made with, which by itself says nothing.
#[test]
fn test_a_header_lost_after_accepting_gives_no_number_out_again() {
    for recycles in [1, 2, 3] {
        for how in [Lost::Damaged, Lost::Zeros] {
            for block in [0, 1] {
                let at = format!("recycled {recycles}, {how:?}, block {block}");
                let p = lost(recycles, Lost::Damaged, false);
                let blocks = header_blocks(&p);
                let s = open(&p);
                let wal = s.append_region("wal").unwrap();
                let accepted = wal.generation().get();
                wal.accept_older().unwrap();
                assert!(!wal.may_be_older(), "{at}");
                wal.recover(0, |_, _| None).unwrap();
                records(&wal, 4);
                drop(wal);
                crash_open(&p, s);
                match how {
                    Lost::Zeros => put(&p, blocks[block], &vec![0; B as usize]),
                    _ => damage(&p, blocks[block]),
                }
                let s = open(&p);
                let wal = s.append_region("wal").unwrap();
                assert_eq!(wal.generation().get(), accepted, "{at}");
                assert_eq!(walked(&wal, accepted), 4, "{at}");
                let new = wal.recycle().unwrap();
                assert_eq!(new.generation().get(), accepted + 2, "{at}");
                assert_eq!(walked(&new, accepted + 2), 0, "{at}");
            }
        }
    }
}

/// A receipt kept from an earlier open, of a log now in doubt: a record that
/// depends on it is refused for the doubt, not for the append position.
#[test]
fn test_a_receipt_of_a_log_in_doubt_is_refused_for_the_doubt() {
    let p = SimPlatform::new(SimConfig::volatile(9913));
    let s = create(&p);
    let wal = s.provision_append_region("wal", CAP).unwrap();
    s.provision_append_region("index", CAP).unwrap();
    let (_, receipt) = wal.append_durable(b"one").unwrap();
    let before = media(&p);
    drop(wal.recycle().unwrap());
    let after = media(&p);
    let header = (0..before.len())
        .step_by(B as usize)
        .find(|&i| before[i..i + B as usize] != after[i..i + B as usize])
        .unwrap();
    drop(wal);
    crash_open(&p, s);
    damage(&p, header as u64);
    let s = open(&p);
    assert!(s.append_region("wal").unwrap().may_be_older());
    let index = s.append_region("index").unwrap();
    index.recover(0, |_, _| None).unwrap();
    refused(index.append_after(&[receipt], b"points at it"));
}

/// An accept whose second write the system refused: in doubt as before,
/// on the handle and after a crash, and accepted by the next call.
#[test]
fn test_an_accept_half_made_is_made_again() {
    for crashed in [false, true] {
        let p = lost(1, Lost::Damaged, false);
        let mut s = open(&p);
        let mut wal = s.append_region("wal").unwrap();
        p.with_world(|w| {
            let second = w.write_submits() + 2;
            w.faults_mut().fail_submit = Some((second, 5));
        });
        assert!(wal.accept_older().is_err());
        p.with_world(|w| w.faults_mut().fail_submit = None);
        assert!(wal.may_be_older());
        refused(wal.append(b"x"));
        if crashed {
            drop(wal);
            crash_open(&p, s);
            s = open(&p);
            wal = s.append_region("wal").unwrap();
            assert!(wal.may_be_older());
        }
        assert_eq!(walked(&wal, 2), 3, "the lost generation's records");
        wal.accept_older().unwrap();
        assert!(!wal.may_be_older());
        assert_eq!(wal.recycle().unwrap().generation().get(), 3);
    }
}

/// A copy and an export of a store in doubt are refused, unless asked for;
/// then the copy's region is in doubt as the source's is, a swap puts no
/// other in its place, and the records are still found.
#[test]
fn test_a_copy_and_an_import_keep_the_doubt() {
    let p = lost(1, Lost::Damaged, false);
    let (from, to, back) = (Path::new(DIR), Path::new("/copy"), Path::new("/import"));
    let o = CopyOptions::default().with_store(opts());
    refused(copy_store(p.clone(), from, to, o.clone()));
    let s = Store::open_readonly(p.clone(), from, opts()).unwrap();
    refused(s.export(&mut NoSink).map_err(|e| e.error));
    let e = ExportOptions::default().with_accept_older(true);
    let so = StoreSinkOptions::default().with_store(opts());
    let mut sink = store_sink(p.clone(), back, so).unwrap();
    let r = s.export_with(&mut sink, e).unwrap();
    assert_eq!(r.maybe_older, ["wal"]);
    assert!(sink.restored()[0].maybe_older);
    drop((sink, s));
    let r = copy_store(p.clone(), from, to, o.with_accept_older(true)).unwrap();
    assert_eq!(r.maybe_older, ["wal"]);
    assert!(r.losses().is_empty(), "nothing is lost");
    let r = swap_into(p.clone(), to, from, SwapOptions::default()).unwrap();
    assert!(r.losses.is_empty());
    for dir in [from, back] {
        let s = Store::open(p.clone(), dir, opts()).unwrap();
        let told = s.report().metadata.lost_header_writes.len();
        assert_eq!(told, 1, "{dir:?}: the open's report");
        let wal = s.append_region("wal").unwrap();
        assert!(wal.may_be_older(), "{dir:?}");
        refused(recovered(&wal).0);
        assert_eq!(by_the_steps(&wal), 3, "{dir:?}: the records");
        assert_eq!(wal.recycle().unwrap().generation().get(), 3);
        drop((wal, s));
        let s = Store::open(p.clone(), dir, opts()).unwrap();
        assert!(!s.append_region("wal").unwrap().may_be_older());
        assert!(s.report().metadata.lost_header_writes.is_empty());
    }
}

/// The second of the two header writes refused before it reached the
/// drive: the recycle is made, and still in doubt, so that nothing is
/// written on the word of one copy.
#[test]
fn test_a_recycle_whose_second_write_is_refused_stays_in_doubt() {
    for crashed in [false, true] {
        for again in [true, false] {
            a_recycle_half_made(crashed, again);
        }
    }
}

/// A header that says so itself beside an erased copy: one region, told once.
#[test]
fn test_a_region_in_doubt_twice_over_is_listed_once() {
    let p = lost(1, Lost::Damaged, false);
    let blocks = header_blocks(&p);
    let s = open(&p);
    let wal = s.append_region("wal").unwrap();
    p.with_world(|w| {
        let second = w.write_submits() + 2;
        w.faults_mut().fail_submit = Some((second, 5));
    });
    assert!(wal.recycle().unwrap().may_be_older());
    drop((wal, s));
    put(&p, blocks[0], &vec![0; B as usize]);
    let s = open(&p);
    let wal = s.append_region("wal").unwrap();
    assert!(wal.generation().get() == 3 && wal.may_be_older());
    assert_eq!(s.report().metadata.lost_header_writes.len(), 1);
}

/// Recycled once `again`, as the documentation says, or accepted; with or
/// without a crash first.
fn a_recycle_half_made(crashed: bool, again: bool) {
    let p = lost(1, Lost::Damaged, false);
    let s = open(&p);
    let wal = s.append_region("wal").unwrap();
    p.with_world(|w| {
        let second = w.write_submits() + 2;
        w.faults_mut().fail_submit = Some((second, 5));
    });
    let next = wal.recycle().unwrap();
    assert_eq!(next.generation().get(), 3);
    assert!(next.may_be_older());
    refused(next.append(b"x"));
    refused(next.stream_range(0..0));
    refused(next.resume_at(0));
    let mut sub = s.submitter(SubmitterConfig::default()).unwrap();
    let buf = sub.take_buf(100).unwrap();
    refused(
        sub.append(&next, buf, WriteMode::Durable, 1)
            .map_err(|r| r.error),
    );
    drop(sub);
    drop(wal);
    let (mut s, mut next) = (s, next);
    if crashed {
        drop(next);
        crash_open(&p, s);
        s = open(&p);
        next = s.append_region("wal").unwrap();
        assert!(next.generation().get() == 3 && next.may_be_older());
    }
    let next = if again {
        let new = next.recycle().unwrap();
        assert_eq!(new.generation().get(), 5);
        new
    } else {
        next.accept_older().unwrap();
        next
    };
    assert!(!next.may_be_older());
    assert_eq!(recovered(&next), (Ok(0), Vec::new()));
    records(&next, 2);
    drop(next);
    crash_open(&p, s);
    let s = open(&p);
    let wal = s.append_region("wal").unwrap();
    assert!(!wal.may_be_older());
    assert_eq!(by_the_steps(&wal), 2);
}
