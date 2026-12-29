//! Write-combining append regions (R5.8) on the deterministic simulator:
//! C2's count, the tail written when full, at `flush_through` and at the
//! last drop, reads from the tail, crashes before and after a tail write,
//! the claim's refusals, and two packers sharing one tail.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

use std::path::Path;

use store_io_core::error::{Error, NotWrittenCause};
use store_io_engine::test_hook::{self, Step};
use store_io_engine::{AppendRegion, Store, StoreOptions, SubmitterConfig, WriteMode};
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

const DIR: &str = "/db";
/// The tail: the smallest pool buffer the store allows.
const CHUNK: usize = 1 << 17;
const BLOCK: u64 = 4096;

fn opts() -> StoreOptions {
    StoreOptions::default()
        .with_queues(2)
        .with_buffers_per_class(8)
        .with_append_window(256 << 12)
        .with_max_io(CHUNK)
}

fn create(seed: u64) -> (SimPlatform, Store<SimPlatform>) {
    let p = SimPlatform::new(SimConfig::volatile(seed));
    let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
    (p, s)
}

fn reopen(p: &SimPlatform) -> Store<SimPlatform> {
    Store::open(p.clone(), Path::new(DIR), opts()).unwrap()
}

fn counts(p: &SimPlatform) -> (u64, u64) {
    p.with_world(|w| (w.writes(), w.flushes()))
}

fn record(i: u32, len: usize) -> Vec<u8> {
    (0..len)
        .map(|j| (i as usize * 131 + j * 7 + 1) as u8)
        .collect()
}

fn read(wal: &AppendRegion<SimPlatform>, at: u64, len: usize) -> Vec<u8> {
    let start = at / BLOCK * BLOCK;
    let mut out = vec![0u8; (at - start) as usize + len];
    let n = wal.read(start, &mut out).unwrap();
    assert_eq!(n, out.len());
    out.split_off((at - start) as usize)
}

fn cause(e: &Error) -> Option<NotWrittenCause> {
    match e {
        Error::NotWritten { cause, .. } => Some(*cause),
        _ => None,
    }
}

/// C2: a thousand 64-byte records and one `sync_through` cost one write of
/// sixteen blocks and one flush, and every record is where its `Packed`
/// says after a power cut.
#[test]
fn test_a_thousand_small_records_cost_one_write_and_one_flush() {
    let (p, s) = create(1);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    let c = wal.combining().unwrap();
    let (w0, f0) = counts(&p);
    let packed: Vec<_> = (0..1000)
        .map(|i| c.append(&record(i, 64)).unwrap())
        .collect();
    assert_eq!(counts(&p), (w0, f0), "nothing written before the sync");
    let receipt = c.sync_through(&packed[999]).unwrap();
    let (w1, f1) = counts(&p);
    assert_eq!((w1 - w0, f1 - f0), (1, 1), "one write, one flush");
    assert_eq!(wal.tail().unwrap(), 16 * BLOCK, "sixteen blocks");
    assert!(receipt.durable_through() >= packed[999].end());
    for (i, pk) in packed.iter().enumerate() {
        assert_eq!(pk.offset(), i as u64 * 64);
        assert_eq!(pk.end(), pk.offset() + 64);
    }
    drop((c, wal, s));
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let s = reopen(&p);
    let wal = s.append_region("wal").unwrap();
    for (i, pk) in packed.iter().enumerate() {
        assert_eq!(read(&wal, pk.offset(), 64), record(i as u32, 64), "{i}");
    }
    // The last block's padding is zero.
    assert_eq!(read(&wal, 64_000, 16 * 4096 - 64_000), vec![0; 1536]);
}

/// A record that does not fit writes the tail first and starts the next
/// tail at the next block boundary (a written block is never rewritten);
/// bytes still in the tail are read from it, the padding as zeros.
#[test]
fn test_a_full_tail_is_written_and_the_next_starts_a_block_later() {
    let (p, s) = create(2);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    let c = wal.combining().unwrap();
    let a = c.append(&record(1, CHUNK - 100)).unwrap();
    let (w0, _) = counts(&p);
    // Read from the tail: the record, then zeros to the block's end.
    let mut out = vec![0xEEu8; CHUNK];
    assert_eq!(c.read(0, &mut out).unwrap(), CHUNK);
    assert_eq!(&out[..CHUNK - 100], &record(1, CHUNK - 100)[..]);
    assert!(out[CHUNK - 100..].iter().all(|&b| b == 0));
    let b = c.append(&record(2, 200)).unwrap();
    assert_eq!(counts(&p).0 - w0, 1, "the full tail written first");
    assert_eq!(b.offset(), CHUNK as u64, "the next block boundary");
    assert_eq!(wal.tail().unwrap(), CHUNK as u64);
    // The first tail from the device, the second still in memory.
    let mut out = vec![0u8; CHUNK + 4096];
    assert_eq!(c.read(0, &mut out).unwrap(), CHUNK + 4096);
    assert_eq!(&out[..CHUNK - 100], &record(1, CHUNK - 100)[..]);
    assert_eq!(&out[CHUNK..CHUNK + 200], &record(2, 200)[..]);
    assert!(out[CHUNK + 200..].iter().all(|&x| x == 0));
    // `a`'s tail is written: its ticket needs no write.
    let (w1, _) = counts(&p);
    let t = c.flush_through(&a).unwrap();
    assert_eq!(counts(&p).0, w1);
    assert_eq!(t.pos().offset(), 0);
    wal.sync_through(&t).unwrap();
    assert!(wal.durable_through().unwrap() >= CHUNK as u64);
    assert!(
        wal.durable_through().unwrap() < b.end(),
        "only the first tail"
    );
    // The second tail, in the first's buffer (given back by its write): its
    // padding on the device is zeros, not the first tail's bytes.
    c.sync_through(&b).unwrap();
    assert_eq!(read(&wal, b.end(), 4096 - 200), vec![0; 4096 - 200]);
}

/// The last handle's drop writes a partial tail and gives the claim back:
/// ordinary appends work again, after it. A crash before any tail write
/// loses the records (a process crash too); after `sync_through` they
/// survive.
#[test]
fn test_the_last_drop_writes_the_tail_and_a_crash_before_loses_it() {
    let (p, s) = create(3);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    let c = wal.combining().unwrap();
    let a = c.append(b"kept by the drop").unwrap();
    let (w0, _) = counts(&p);
    drop(c);
    assert_eq!(counts(&p).0 - w0, 1, "the drop wrote the tail");
    assert_eq!(wal.tail().unwrap(), BLOCK);
    assert_eq!(read(&wal, a.offset(), 16), b"kept by the drop");
    let t = wal.append(b"ordinary").unwrap();
    assert_eq!(t.pos().offset(), BLOCK);
    wal.sync_through(&t).unwrap();
    // Claimed again: positions continue from the tail.
    let c = wal.combining().unwrap();
    let d = c.append(b"durable").unwrap();
    assert_eq!(d.offset(), 2 * BLOCK);
    c.sync_through(&d).unwrap();
    let lost = c.append(b"never written").unwrap();
    assert_eq!(lost.offset(), 3 * BLOCK);
    // A process crash with the record in the tail.
    p.with_world(|w| w.cut_power());
    drop((c, wal, s));
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let s = reopen(&p);
    let wal = s.append_region("wal").unwrap();
    assert_eq!(read(&wal, 0, 16), b"kept by the drop");
    assert_eq!(read(&wal, BLOCK, 8), b"ordinary");
    assert_eq!(read(&wal, 2 * BLOCK, 7), b"durable");
    assert_ne!(read(&wal, 3 * BLOCK, 13), b"never written");
}

/// The same process crash with the device keeping everything it took
/// (`CrashMode::KeepAll`, row 16): a record still in the tail was never
/// written, so it is absent; every record before it, written by the drop,
/// an ordinary append or a sync, remains.
#[test]
fn test_a_process_crash_keeping_every_write_still_loses_the_tail() {
    let (p, s) = create(30);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    let c = wal.combining().unwrap();
    c.append(b"kept by the drop").unwrap();
    drop(c);
    let t = wal.append(b"ordinary").unwrap();
    let _receipt = wal.sync_through(&t).unwrap();
    let c = wal.combining().unwrap();
    let d = c.append(b"durable").unwrap();
    c.sync_through(&d).unwrap();
    let lost = c.append(b"never written").unwrap();
    assert_eq!(lost.offset(), 3 * BLOCK);
    let (w0, _) = counts(&p);
    std::mem::forget((c, wal, s));
    assert_eq!(counts(&p).0, w0, "the forgotten handle wrote");
    p.with_world(|w| w.crash(&CrashMode::KeepAll));
    let s = reopen(&p);
    let wal = s.append_region("wal").unwrap();
    assert_eq!(read(&wal, 0, 16), b"kept by the drop");
    assert_eq!(read(&wal, BLOCK, 8), b"ordinary");
    assert_eq!(read(&wal, 2 * BLOCK, 7), b"durable");
    assert_ne!(read(&wal, 3 * BLOCK, 13), b"never written");
    assert_eq!(wal.tail(), None, "not known before a resume");
}

/// While claimed every other way to move the tail is refused, and a claim
/// needs a positioned region with nothing in flight.
#[test]
fn test_the_claim_refuses_every_other_append_and_tail_move() {
    let (_p, s) = create(4);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    // An append in flight (a submitter's, not reaped): no claim.
    let mut sub = s.submitter(SubmitterConfig::default()).unwrap();
    let buf = sub.take_buf(4096).unwrap();
    sub.append(&wal, buf, WriteMode::Plain, 1).unwrap();
    let e = wal.combining().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::TooManyInFlight), "{e:?}");
    sub.wait(1).unwrap();
    let c = wal.combining().unwrap();
    let c2 = wal.combining().unwrap();
    let refused = |r: Result<(), Error>| {
        let e = r.unwrap_err();
        assert_eq!(cause(&e), Some(NotWrittenCause::InvalidOptions), "{e:?}");
    };
    refused(wal.append(b"x").map(drop));
    let mut batch = wal.batch();
    batch.append(b"x").unwrap();
    refused(batch.write().map(drop));
    let buf = sub.take_buf(4096).unwrap();
    refused(
        sub.append(&wal, buf, WriteMode::Plain, 2)
            .map(drop)
            .map_err(|r| r.error),
    );
    refused(wal.resume_at(1 << 20).map(drop));
    refused(wal.recycle().map(drop));
    refused(wal.clone().release());
    // The gate was never closed: the tail still writes.
    let a = c.append(b"after the refusals").unwrap();
    c2.sync_through(&a).unwrap();
    drop((c, c2));
    // Released: every refusal lifts.
    wal.append(b"x").unwrap();
    let next = wal.recycle().unwrap();
    assert_eq!(next.tail().unwrap(), 0);
    drop((sub, next, wal, s));
}

/// A reopened region is claimed only once positioned.
#[test]
fn test_a_claim_needs_a_positioned_region() {
    let (p, s) = create(5);
    drop(s.provision_append_region("wal", 1 << 20).unwrap());
    drop(s);
    let s = reopen(&p);
    let wal = s.append_region("wal").unwrap();
    let e = wal.combining().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::NotPositioned), "{e:?}");
    wal.resume_at(0).unwrap();
    let c = wal.combining().unwrap();
    assert_eq!(c.append(b"x").unwrap().offset(), 0);
}

/// Two packers share one tail: the second writes it, and the first's
/// `flush_through` writes nothing and still gets its own ticket.
#[test]
fn test_two_packers_share_one_tail() {
    let (p, s) = create(6);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    let one = wal.combining().unwrap();
    let two = one.clone();
    let a = one.append(b"first").unwrap();
    let b = two.append(b"second").unwrap();
    assert_eq!((a.offset(), b.offset()), (0, 5));
    let (w0, _) = counts(&p);
    let tb = two.flush_through(&b).unwrap();
    assert_eq!(counts(&p).0 - w0, 1);
    let ta = one.flush_through(&a).unwrap();
    assert_eq!(counts(&p).0 - w0, 1, "no second write");
    assert_eq!((ta.pos().offset(), tb.pos().offset()), (0, 0));
    one.region().sync_through(&ta).unwrap();
    drop(two);
    // One handle left: the claim holds.
    let e = wal.append(b"x").unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::InvalidOptions));
    drop(one);
    wal.append(b"x").unwrap();
}

/// Refused before anything changes: empty, too large, past the region's
/// data size; a record of another region or generation.
#[test]
fn test_refusals_leave_the_tail_as_it_was() {
    let (p, s) = create(7);
    let wal = s.provision_append_region("wal", 8 * BLOCK).unwrap();
    let other = s.provision_append_region("other", 1 << 20).unwrap();
    let c = wal.combining().unwrap();
    let e = c.append(b"").unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::Empty));
    let e = c.append(&vec![1; c.max_record() + 1]).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::TooLarge));
    let a = c.append(&record(1, 7 * BLOCK as usize)).unwrap();
    let (w0, _) = counts(&p);
    let e = c.append(&record(2, BLOCK as usize + 1)).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::RegionFull));
    assert_eq!(counts(&p).0, w0, "nothing written");
    let b = c.append(&record(3, BLOCK as usize)).unwrap();
    assert_eq!(b.offset(), 7 * BLOCK);
    let e = c.append(b"x").unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::RegionFull));
    c.sync_through(&b).unwrap();
    assert_eq!(
        read(&wal, a.offset(), 7 * BLOCK as usize),
        record(1, 7 * 4096)
    );
    assert_eq!(read(&wal, b.offset(), BLOCK as usize), record(3, 4096));
    // Another region's record.
    let oc = other.combining().unwrap();
    let o = oc.append(b"other").unwrap();
    let e = c.flush_through(&o).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::ForeignPosition));
    // Another generation's.
    drop((c, oc));
    let next = other.recycle().unwrap();
    let nc = next.combining().unwrap();
    let e = nc.flush_through(&o).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::StaleGeneration));
}

/// A record's ticket from `flush_through` is a whole append ticket: an
/// ordinary `sync_through` on the region makes it durable, and the ticket
/// comes only after the tail's write completed.
#[test]
fn test_a_records_ticket_is_durable_through_the_region() {
    let (p, s) = create(8);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    let c = wal.combining().unwrap();
    let a = c.append(&record(9, 5000)).unwrap();
    let t = c.flush_through(&a).unwrap();
    assert_eq!(t.pos().offset(), 0);
    assert!(wal.durable_through().unwrap() < a.end());
    let r = wal.sync_through(&t).unwrap();
    assert!(r.durable_through() >= a.end());
    drop((c, wal, s));
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let s = reopen(&p);
    assert_eq!(
        read(&s.append_region("wal").unwrap(), 0, 5000),
        record(9, 5000)
    );
}

/// A record that fills the tail exactly stays in it; the next record
/// writes it and starts right after, with no padding between.
#[test]
fn test_a_record_that_fills_the_tail_exactly_stays_in_it() {
    let (p, s) = create(9);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    let c = wal.combining().unwrap();
    c.append(&record(1, CHUNK - 64)).unwrap();
    let (w0, _) = counts(&p);
    let b = c.append(&record(2, 64)).unwrap();
    assert_eq!((b.offset(), b.end()), (CHUNK as u64 - 64, CHUNK as u64));
    assert_eq!(counts(&p).0, w0, "it fit");
    let n = c.append(b"next").unwrap();
    assert_eq!(counts(&p).0 - w0, 1);
    assert_eq!(n.offset(), CHUNK as u64, "no padding after a full tail");
    c.sync_through(&n).unwrap();
    assert_eq!(read(&wal, b.offset(), 64), record(2, 64));
}

/// A tail whose write fails on one packer's call is a hole: the other
/// packer's record in it gets no ticket.
#[test]
fn test_a_failed_tail_write_gives_no_packer_a_ticket() {
    let (p, s) = create(10);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    let one = wal.combining().unwrap();
    let two = one.clone();
    let a = one.append(b"first").unwrap();
    let b = two.append(b"second").unwrap();
    p.with_world(|w| w.faults_mut().fail_write = Some(w.writes() + 1));
    let e = two.flush_through(&b).unwrap_err();
    assert!(matches!(e, Error::DurabilityUnknown { .. }), "{e:?}");
    let e = one.flush_through(&a).unwrap_err();
    assert!(matches!(e, Error::Poisoned { .. }), "{e:?}");
    let e = one.append(b"x").unwrap_err();
    assert!(matches!(e, Error::Poisoned { .. }), "{e:?}");
}

/// Reads of the tail hide what an older generation left on the device:
/// the tail's bytes, then zeros to its end.
#[test]
fn test_a_read_of_the_tail_hides_an_older_generations_bytes() {
    let (_p, s) = create(11);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    wal.append_durable(&record(5, 8192)).unwrap();
    let next = wal.recycle().unwrap();
    let c = next.combining().unwrap();
    c.append(b"new").unwrap();
    let mut out = vec![0xEE; 8192];
    assert_eq!(c.read(0, &mut out).unwrap(), 8192);
    assert_eq!(&out[..3], b"new");
    assert!(out[3..4096].iter().all(|&x| x == 0), "the tail's padding");
    assert_eq!(&out[4096..], &record(5, 8192)[4096..], "past the tail");
}

std::thread_local! {
    static DRAINS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn count_drains(step: Step) {
    if matches!(step, Step::RecycleDraining | Step::RetireClosing) {
        DRAINS.with(|d| d.set(d.get() + 1));
    }
}

/// A recycle or release of a claimed region is refused before its gate
/// closes (the tail's next write would otherwise wait on its draining, and
/// other calls would see the region as gone); once the claim is given
/// back, a recycle closes and drains it as ever.
#[test]
fn test_a_claimed_regions_gate_is_never_closed() {
    test_hook::install(Some(count_drains));
    let (_p, s) = create(12);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    let c = wal.combining().unwrap();
    let e = wal.recycle().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::InvalidOptions), "{e:?}");
    let e = wal.clone().release().unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::InvalidOptions), "{e:?}");
    assert_eq!(DRAINS.with(std::cell::Cell::get), 0, "a gate closed");
    drop(c);
    wal.recycle().unwrap();
    assert_eq!(DRAINS.with(std::cell::Cell::get), 2, "closed and drained");
}

/// Reads that start inside the tail or end before its end take the right
/// part of it: the staged bytes at their own offsets, zeros after them to
/// the tail's last block.
#[test]
fn test_reads_inside_the_tail_take_their_own_part_of_it() {
    let (_p, s) = create(13);
    let wal = s.provision_append_region("wal", 4 << 20).unwrap();
    let c = wal.combining().unwrap();
    let data = record(7, 10_000);
    c.append(&data).unwrap();
    // From the second block to past the tail's end.
    let mut out = vec![0xEE; 12_288];
    assert_eq!(c.read(4096, &mut out).unwrap(), 12_288);
    assert_eq!(&out[..10_000 - 4096], &data[4096..]);
    assert!(out[10_000 - 4096..8192].iter().all(|&x| x == 0), "padding");
    // Ending inside the staged bytes.
    let mut out = vec![0xEE; 4096];
    assert_eq!(c.read(0, &mut out).unwrap(), 4096);
    assert_eq!(&out[..], &data[..4096]);
    // Inside the third block, which is partly staged.
    let mut out = vec![0xEE; 4096];
    assert_eq!(c.read(8192, &mut out).unwrap(), 4096);
    assert_eq!(&out[..10_000 - 8192], &data[8192..]);
    assert!(out[10_000 - 8192..].iter().all(|&x| x == 0));
}

/// A record of an earlier open of the same store is refused: the new
/// open's tail counts its sequences from 0 again.
#[test]
fn test_a_record_of_an_earlier_open_is_refused() {
    let (p, s) = create(14);
    let wal = s.provision_append_region("wal", 1 << 20).unwrap();
    let c = wal.combining().unwrap();
    let old = c.append(b"in the first open").unwrap();
    drop((c, wal, s));
    let s = reopen(&p);
    let wal = s.append_region("wal").unwrap();
    wal.resume_at(0).unwrap();
    let c = wal.combining().unwrap();
    let e = c.flush_through(&old).unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::ForeignPosition), "{e:?}");
}

/// An unaligned read is refused, also where the tail has no staged bytes.
#[test]
fn test_an_unaligned_read_is_refused() {
    let (_p, s) = create(15);
    let wal = s.provision_append_region("wal", 1 << 20).unwrap();
    let c = wal.combining().unwrap();
    c.append(&record(1, 100)).unwrap();
    for at in [50, 512] {
        let e = c.read(at, &mut [0u8; 512]).unwrap_err();
        assert_eq!(cause(&e), Some(NotWrittenCause::Misaligned), "{at}: {e:?}");
    }
}
