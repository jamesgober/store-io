//! Every Rust example of `docs/GUIDE.md` and `README.md`, compiled.
//!
//! Written by `dev/tools/guide.py`: run it after changing an example. The
//! examples are compiled, never run; the one test here fails if a document's
//! example and its copy differ.

#![cfg(any(windows, target_os = "linux", target_os = "macos"))]
#![allow(clippy::all, clippy::pedantic, clippy::restriction)]
#![allow(unused, unused_results, missing_docs)]

use std::result::Result;

use store_io::*;

type Tried = Result<(), Error>;

/// The guide's stand-ins for a caller's own code.
struct MyLog;
enum Parsed {
    More(u64),
    End,
}
impl MyLog {
    fn parse(&mut self, _offset: u64, _bytes: &[u8]) -> Parsed {
        Parsed::End
    }
    fn record_at(&mut self, _at: u64, _bytes: &[u8]) -> Option<usize> {
        None
    }
    fn note_hole(&mut self, _start: u64, _end: u64) {}
}
struct Page {
    pos: RegionPos,
    bytes: Vec<u8>,
}
fn checksum(_before: u32, _bytes: &[u8]) -> u32 {
    0
}
fn replay(_payload: &[u8]) {}
const LONGEST: usize = 1 << 20;
fn record(_tag: u64, _receipt: Option<DurableReceipt>) {}
fn ship(_offset: u64, _bytes: &[u8]) {}
const TENANT_42: u32 = 42;

#[rustfmt::skip]
fn guide_1() -> Tried {
    // guide 1
    use store_io::{Store, StoreOptions};

    // First run: create. The device is probed, and unsafe or unverified devices
    // are refused with an error that says why.
    let store = Store::create("data/orders", StoreOptions::default())?;

    // Regions are provisioned once, with their full size up front: provisioning
    // writes and verifies every block, so later writes never allocate.
    let wal = store.provision_append_region("wal", 256 << 20)?;

    // Durable when this returns.
    let (pos, receipt) = wal.append_durable(b"order 1001: 3 widgets")?;
    assert!(receipt.durable_through() > pos.offset());
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_2() -> Tried {
    // guide 2
    let store = Store::open("data/orders")?;
    let wal = store.append_region("wal")?;
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_3(store: Store, page_bytes: Vec<u8>, mut buf: Vec<u8>) -> Tried {
    // guide 3
    let pages = store.provision_page_region("pages", 1 << 30)?;
    let bs = pages.block_size() as usize;          // 4096 on most devices
    let at = pages.pos(8 * bs as u64)?;            // checked: aligned and in bounds
    pages.write_durable(at, &page_bytes)?;         // whole blocks only
    pages.read(at, &mut buf)?;
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_4(wal: AppendRegion, record: Vec<u8>, a: Vec<u8>, b: Vec<u8>, encode_into: fn(&mut [u8])) -> Tried {
    // guide 4
    // One durable write: one write, one flush (no flush on a power-safe device,
    // unless the region forces data sync: `set_force_data_sync`).
    let (pos, receipt) = wal.append_durable(&record)?;

    // Several writes, one barrier: N writes, one flush.
    let t1 = wal.append(&a)?;
    let t2 = wal.append(&b)?;
    let receipt = wal.sync_through(&t2)?;    // append regions are a prefix: covers t1 too

    // A batch: records packed back to back, the fewest writes, one flush.
    let mut batch = wal.batch();
    let a_at = batch.append(&a)?;            // where `a` lies in the batch
    let b_at = batch.append_with(64, |buf| encode_into(buf))?;  // encode in place, no copy
    let (start, receipt) = batch.commit()?;
    let a_pos = start.record(a_at);          // where `a` landed in the region
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_5(wal: AppendRegion, record: Vec<u8>) -> Tried {
    // guide 5
    let log = wal.combining()?;              // claims the region; clone the handle freely
    let p = log.append(&record)?;            // copied into the shared tail: no I/O yet
    let receipt = log.sync_through(&p)?;     // writes the tail if needed, then one barrier
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_6(store: Store, encoded: Vec<u8>) -> Tried {
    // guide 6
    let manifest = store.provision_slot("manifest")?;   // payload up to manifest.capacity() bytes
    manifest.commit(&encoded)?;                           // one block write, one flush
    let current: Option<Vec<u8>> = manifest.read()?;
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_7() -> Tried {
    // guide 7
    use store_io::{Directory, DirectoryOptions};

    let opts = DirectoryOptions::default().with_create(true); // made if absent
    let meta = Directory::open_with("data/meta", opts)?;
    meta.replace("CURRENT", b"MANIFEST-000042")?;
    let current = meta.read("CURRENT")?;
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_8(meta: Directory, manifest: Vec<u8>, options: Vec<u8>) -> Tried {
    // guide 8
    // The files the pointer will name, together.
    meta.replace_batch(&[("MANIFEST-000043", &manifest), ("OPTIONS-000043", &options)])?;
    // Then the pointer, on its own, once the batch is durable.
    meta.replace("CURRENT", b"MANIFEST-000043")?;
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_9() -> Tried {
    // guide 9
    let store = Store::open_readonly("data/orders")?;
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_10() -> Tried {
    // guide 10
    let store = Store::open("data/orders")?;
    let wal = store.append_region("wal")?;
    let mut last = wal.generation().get() as u32; // the checksum before the first record
    let next = wal.recover(0, |_at, bytes| {
        // This log's records: [checksum: 4][length: 4][payload], the length of it all,
        // at most LONGEST, the checksum over all that follows it.
        let length = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
        if length > LONGEST {
            return None; // past the end the bytes can be anything
        }
        let Some(record) = bytes.get(..length) else {
            return Some(length); // longer than these bytes: asked again with all of it
        };
        let sum = u32::from_le_bytes(record.get(..4)?.try_into().ok()?);
        if sum != checksum(last, record.get(4..)?) {
            return None; // no record of this log starts here
        }
        last = sum;
        replay(record.get(8..)?);
        Some(length)
    })?;
    println!("the next append starts at {next}");
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_11(store: Store, mut my_log: MyLog) -> Tried {
    // guide 11
    use std::ops::ControlFlow;
    use store_io::ScanItem;

    let wal = store.append_region("wal")?;
    let mut end_of_valid = 0;
    wal.scan(0, |item| match item {
        ScanItem::Data { offset, bytes } => {
            match my_log.parse(offset, bytes) {     // your framing, your checksums
                Parsed::More(end) => { end_of_valid = end; ControlFlow::Continue(()) }
                Parsed::End => ControlFlow::Break(()),
            }
        }
        ScanItem::Unreadable { start, end, .. } => {
            my_log.note_hole(start, end);           // your policy: stop, or skip
            ControlFlow::Continue(())
        }
    })?;
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_12(end_of_valid: u64) -> Tried {
    // guide 12
    let store = Store::open("data/orders")?;
    let wal = store.append_region("wal")?;
    wal.resume_at(end_of_valid)?;      // the next append starts at the next block boundary
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_13(store: Store) -> Tried {
    // guide 13
    println!("{}", store.report());
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_14() -> Tried {
    // guide 14
    use store_io::{StoreOptions, Trust};

    let opts = StoreOptions::default()
        .with_trust(Trust::default().with_override_refusal(true));
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_15(store: Store) -> Tried {
    // guide 15
    use store_io::HealthState;

    let health = store.health();
    if health.state == HealthState::BackupFailed {
        // What each append region holds up to here was durable while the backup worked.
        for region in &health.durable {
            println!("region {:?}: safe through {}", region.region, region.end);
        }
    }
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_16(store: Store) -> Tried {
    // guide 16
    use store_io::SharedExtents;

    if store.report().shared() == SharedExtents::Yes {
        let done = store.unshare()?;
        if done.shared_after == SharedExtents::No {
            // Reopen to run at the device's own class again.
        }
    }
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_17(store: Store) -> Tried {
    // guide 17
    let mut r = store.reserve_for(TENANT_42, 1 << 30)?; // checks the tag's cap; grows the container now
    let wal = r.provision_append_region("t42-wal", 256 << 20)?;  // cannot run out of space
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_18() -> Tried {
    // guide 18
    use store_io::{NumaPolicy, Store, StoreOptions};

    let opts = StoreOptions::default().with_numa(NumaPolicy::DeviceNode);
    let store = Store::open_with("data/orders", opts)?;
    println!("{}", store.report()); // "numa  pool node 1, flush thread node 1"
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_19(store: Store, pages: PageRegion, dirty_pages: Vec<Page>) -> Tried {
    // guide 19
    use store_io::submit::{Done, SubmitterConfig, WriteMode};

    const DEPTH: usize = 32;
    let mut sub = store.submitter(SubmitterConfig::default().with_depth(DEPTH as u32))?;
    let mut todo = dirty_pages.iter().enumerate();
    let mut in_flight = 0;
    loop {
        // Keep at most DEPTH in flight: one more is refused (`QueueFull`).
        while in_flight < DEPTH {
            let Some((tag, page)) = todo.next() else { break };
            let mut buf = sub.take_buf(page.bytes.len())?; // whole blocks, from the pool
            buf.as_mut_slice().copy_from_slice(&page.bytes);
            // On refusal (`Rejected`), the error and the buffer come back.
            sub.write(&pages, page.pos, buf, WriteMode::Durable, tag as u64)
                .map_err(|r| r.error)?;
            in_flight += 1;
        }
        if in_flight == 0 {
            break;
        }
        for c in sub.wait(1)? {
            in_flight -= 1;
            match c.outcome? {
                Done::Written(w) => record(c.tag, w.receipt), // durable: a receipt
                other => unreachable!("{other:?}"),
            }
        }
    }
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_20() -> Tried {
    // guide 20
    use store_io::CopyOptions;

    let report = store_io::copy_store("data/orders", "data/orders-2", CopyOptions::default())?;
    println!("{} regions, {} bytes", report.regions, report.bytes);
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_21() -> Tried {
    // guide 21
    use store_io::{CheckLimit, VerifyOptions};

    let check = store_io::verify_copy("data/orders", "data/orders-2", VerifyOptions::default())?;
    for problem in &check.problems {
        println!("not complete: {problem}");
    }
    // What the comparison cannot show, whatever its answer: decide on each one
    // before going on.
    let mut decided = true;
    for limit in &check.limits {
        println!("not shown: {limit}");
        decided &= match limit {
            // Fine where the copy is to stay on this device anyway.
            CheckLimit::SharedBlocks => true,
            // An import, say: check what it may have left out.
            CheckLimit::NoStamp => false,
            // Look at it yourself: format 1, a copy somebody opened for
            // writing, and whatever a later release adds.
            _ => false,
        };
    }
    if check.is_complete() && decided {
        // Only here may data/orders be removed.
    }
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_22() -> Tried {
    // guide 22
    use store_io::{CopyOptions, ShareBlocks};

    let opts = CopyOptions::default().with_share(ShareBlocks::Prefer);
    let r = store_io::copy_store("data/orders", "data/orders-snap", opts)?;
    println!("{} of {} bytes shared", r.shared_bytes, r.bytes);
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_23(store: Store) -> Tried {
    // guide 23
    for u in store.unavailable_regions() {
        println!("{u}"); // its name, id, kind and why; shadow regions too
        // Only one whose data you decided is gone. `NotWritten(Overlap)` names
        // the region to release before this one.
        if u.name == "scratch" {
            store.release_unavailable(u.id)?;
        }
    }
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_24(store: Store) -> Tried {
    // guide 24
    let stale = store.report().metadata.stale_pages.clone();
    store.accept_page_rollback(&stale)?;
    // Unfrozen, unless a page is lost (then: copy the store).
    assert_eq!(store.frozen(), !store.report().metadata.lost_pages.is_empty());
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_25() -> Tried {
    // guide 25
    use store_io::CopyOptions;

    let report = store_io::copy_store(
        "data/orders",
        "data/orders-2",
        CopyOptions::default().with_accept_stale_pages(true),
    )?;
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_26(values: AppendRegion, index: AppendRegion) -> Tried {
    // guide 26
    let (_at, value) = values.append_durable(b"the value")?; // a prefix receipt
    let t = index.append_after(&[value], b"key -> value")?;
    index.sync_through(&t)?;
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_27(data_store: Store, index_store: Store, data: AppendRegion, index: AppendRegion, value: &[u8], entry: &[u8]) -> Tried {
    // guide 27
    let set = StoreSet::new([data_store.clone(), index_store.clone()])?;
    let t1 = data.append(value)?;
    let t2 = index.append(entry)?;
    let receipts = set.barrier(&[&t1, &t2])?; // one flush per store, in parallel
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_28(set: StoreSet, values: AppendRegion, index: AppendRegion) -> Tried {
    // guide 28
    let (_at, value) = values.append_durable(b"the value")?;   // store A
    let t = set.append_after(&index, &[value], b"key -> value")?; // index on store B
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_29(set: StoreSet, log_a: AppendRegion, log_b: AppendRegion, record: &[u8]) -> Tried {
    // guide 29
    let copies = set.ditto(&[&log_a, &log_b], record)?;      // one result per copy
    let written: Vec<&WriteTicket> = copies.iter().filter_map(|c| c.as_ref().ok()).collect();
    let receipts = set.barrier_each(&written)?;
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_30(store: Store, page_a: Vec<u8>, page_b: Vec<u8>, log_pos: u64) -> Tried {
    // guide 30
    let region = store.provision_shadow_region("index", 10_000)?; // 10,000 pages of the block size

    let mut t = region.begin()?;
    t.write(7, &page_a)?;                 // one whole page each
    t.write(8, &page_b)?;
    let done = t.commit_at(b"my root", log_pos)?; // durable when it returns
    assert_eq!(region.version(), done.version);

    let snap = region.snapshot()?;        // one version, held for reading
    let mut buf = vec![0u8; region.page_size()];
    snap.read(7, &mut buf)?;              // a page never written reads as zeros
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_31(store: Store) -> Tried {
    // guide 31
    let hold = store.commit_hold(); // background work on this device stays paced
    // ... transactions ...
    drop(hold);                     // idle: background work may run at full depth
    println!("{:?}", store.qos());  // pacing now: active, budget, pieces in flight
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_32(store: Store) -> Tried {
    // guide 32
    let pages = store.page_region("pages")?;
    for chunk in pages.read_stream(0..pages.size())? {
        let chunk = chunk?;                 // a range the device cannot read is one error item
        ship(chunk.offset(), chunk.bytes()); // the chunk owns its buffer; drop it when done
    }
    // end
    Ok(())
}

#[rustfmt::skip]
fn guide_33() -> Tried {
    // guide 33
    let store = store_io::Store::open("data/orders")?;
    let mut sink = store_io::file_sink("backup/orders", store_io::FileSinkOptions::default())?;
    let report = store.export(&mut sink).map_err(|e| e.error)?;
    assert!(report.complete); // the directory is a backup only once this is true

    let mut source = store_io::file_source("backup/orders", Default::default())?;
    store_io::import(&mut source, "restored/orders", store_io::ImportOptions::default())
        .map_err(|e| e.error)?; // renamed into place only when whole and durable
    // end
    Ok(())
}

#[rustfmt::skip]
fn readme_1() -> Tried {
    // readme 1
    use store_io::{Store, StoreOptions};

    // The first run creates the store (the device is probed; unsafe devices are refused).
    let store = Store::create("data/orders", StoreOptions::default())?;
    let wal = store.provision_append_region("wal", 256 << 20)?;

    // Durable when this returns: one write, one flush.
    let (pos, receipt) = wal.append_durable(b"order 1001: 3 widgets")?;
    println!("durable through {} at class {}", receipt.durable_through(), receipt.class());

    // Many records: packed into the device's own buffers, one write, one flush.
    let mut batch = wal.batch();
    batch.append(b"order 1002")?;
    batch.append(b"order 1003")?;
    let (start, receipt) = batch.commit()?;
    // end
    Ok(())
}

#[rustfmt::skip]
fn readme_2(mut my_log: MyLog) -> Tried {
    // readme 2
    use store_io::Store;

    let store = Store::open("data/orders")?;
    let wal = store.append_region("wal")?;
    wal.recover(0, |at, bytes| my_log.record_at(at, bytes))?; // before the first append
    // end
    Ok(())
}

/// A text's lines without their indentation or blank ones.
fn lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect()
}

/// A document's Rust examples.
fn examples(text: &str) -> Vec<Vec<&str>> {
    let mut parts = text.split("\n```rust");
    let _before = parts.next();
    parts
        .map(|p| lines(p.split("\n```").next().unwrap_or("")))
        .collect()
}

#[test]
fn test_the_documents_examples_are_the_ones_compiled() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let here = std::fs::read_to_string(root.join("tests/guide.rs")).unwrap();
    for (name, doc) in [("guide", "docs/GUIDE.md"), ("readme", "README.md")] {
        // The published crate carries the tests and no guide.
        if !root.join("docs").is_dir() && doc.starts_with("docs/") {
            continue;
        }
        let text = std::fs::read_to_string(root.join(doc)).unwrap();
        let of_doc = examples(&text);
        assert!(!of_doc.is_empty(), "{doc}");
        for (i, want) in of_doc.iter().enumerate() {
            let mark = format!("// {name} {}\n", i + 1);
            let copy = here
                .split(&mark)
                .nth(1)
                .and_then(|c| c.split("// end\n").next())
                .unwrap_or_else(|| panic!("{doc}: example {} is not compiled", i + 1));
            assert_eq!(&lines(copy), want, "{doc}, example {}", i + 1);
        }
        let mark = format!("// {name} {}\n", of_doc.len() + 1);
        assert_eq!(here.matches(&mark).count(), 0, "{doc}: more copies");
    }
}
