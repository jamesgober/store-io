//! What a store does on real devices that run out, lose a disk or cannot
//! read (Linux CI, `dev/tools/stacks.sh`): a file system without a free
//! block, an exhausted thin pool, md arrays, device-mapper targets that fail
//! reads or writes.
//!
//! Every test here is a phase of that script and `#[ignore]`d: it needs the
//! device the script builds, mounted at `$STORE_IO_STACK_DIR`.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    unused_results,
    unused_must_use
)]

use std::io::Write as _;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use store_io::{
    CONTAINER, CopyOptions, CorruptionKind, Directory, DirectoryOptions, Error, RegionOptions,
    ScanItem, Store, StoreOptions, Trust,
};

const B: usize = 4096;

fn dir() -> PathBuf {
    let d = std::env::var_os("STORE_IO_STACK_DIR").expect("STORE_IO_STACK_DIR is not set");
    PathBuf::from(d)
}

/// A machine of CI's is refused, as every guest is: the labelled override.
/// These tests are about what happens then, not about the class.
fn trust() -> Trust {
    Trust::default().with_override_refusal(true)
}

fn opts() -> StoreOptions {
    StoreOptions::default()
        .with_trust(trust())
        .with_region_capacity(1)
}

/// The bytes of block `i` in round `round`.
fn block(i: u64, round: u64) -> Vec<u8> {
    let mut b: Vec<u8> = (0..B as u64)
        .map(|j| (i.wrapping_mul(131) ^ round.wrapping_mul(17) ^ j.wrapping_mul(7)) as u8)
        .collect();
    b[..8].copy_from_slice(&i.to_le_bytes());
    b[8..16].copy_from_slice(&round.to_le_bytes());
    b
}

fn read(s: &Store, region: &str, i: u64) -> Result<Vec<u8>, Error> {
    let r = s.page_region(region)?;
    let mut b = vec![0; B];
    r.read(r.pos(i * B as u64)?, &mut b)?;
    Ok(b)
}

fn write(s: &Store, region: &str, i: u64, round: u64) -> Result<(), Error> {
    let r = s.page_region(region)?;
    r.write_durable(r.pos(i * B as u64)?, &block(i, round))?;
    Ok(())
}

/// Fills the file system until not one block is left for this user.
fn fill_up(path: &std::path::Path) {
    let mut f = std::fs::File::create(path).unwrap();
    let mut size = 1 << 20;
    let bytes = vec![0x5A; size];
    let mut full = 0;
    // A file system frees what it kept back at a sync: full is full twice.
    while full < 2 {
        match f.write(&bytes[..size]) {
            Ok(n) if n > 0 => full = 0,
            Ok(_) => panic!("a write of nothing"),
            Err(e) => {
                assert_eq!(e.raw_os_error(), Some(28), "not ENOSPC: {e}");
                if size > B {
                    size = B;
                } else {
                    let _full_too = f.sync_all();
                    full += 1;
                }
            }
        }
    }
}

/// A file system with no block left: everything on ready regions goes on,
/// what needs room says `NoSpace`, and nothing is poisoned.
#[test]
#[ignore = "run by dev/tools/stacks.sh"]
fn stack_full() {
    let at = |n: &str| dir().join(n);
    let s = Store::create(at("store"), opts()).unwrap();
    s.provision_page_region("pages", 64 * B as u64).unwrap();
    let log = s.provision_append_region("log", 512 * B as u64).unwrap();
    let slot = s.provision_slot("slot").unwrap();
    let tree = s.provision_shadow_region("tree", 8).unwrap();
    let capped = s
        .provision_page_region_with(
            "capped",
            RegionOptions::default()
                .with_size(4 * B as u64)
                .with_max_size(64 * B as u64),
        )
        .unwrap();
    let files = Directory::open_with(
        at("files"),
        DirectoryOptions::default()
            .with_create(true)
            .with_trust(trust()),
    )
    .unwrap();
    files.replace("CURRENT", b"old").unwrap();
    fill_up(&at("filler"));

    // Ready regions, from several threads.
    std::thread::scope(|t| {
        for w in 0..4u64 {
            let (s, log) = (&s, &log);
            t.spawn(move || {
                for round in 0..50 {
                    for i in (w * 16..w * 16 + 16).step_by(5) {
                        write(s, "pages", i, round).unwrap();
                    }
                    log.append_durable(&block(w, round)).unwrap();
                }
            });
        }
    });
    for i in 0..20u8 {
        slot.commit(&[i; 100]).unwrap();
        let mut x = tree.begin().unwrap();
        x.write(u32::from(i % 8), &block(u64::from(i), 1)).unwrap();
        x.commit(&[i]).unwrap();
    }
    // Growth within a cap: its room was taken at the start.
    match capped.grow(32 * B as u64) {
        Ok(_) => write(&s, "capped", 31, 3).unwrap(),
        // The file system may need a block of its own to mark it written.
        Err(Error::NoSpace { .. }) => eprintln!("growth within a cap: NoSpace"),
        Err(e) => panic!("growth within a cap: {e:?}"),
    }

    // What needs room.
    let big = 256u64 << 20;
    let no_space = |what: &str, e: Error| {
        assert!(matches!(e, Error::NoSpace { .. }), "{what}: {e:?}");
    };
    no_space(
        "a new region",
        s.provision_page_region("new", big).unwrap_err(),
    );
    no_space("a reservation", s.reserve_for(7, big).unwrap_err());
    no_space(
        "growth",
        s.page_region("pages").unwrap().grow(big).unwrap_err(),
    );
    no_space(
        "a replace",
        files.replace("CURRENT", &vec![1; 8 << 20]).unwrap_err(),
    );
    assert_eq!(files.read("CURRENT").unwrap(), b"old");
    assert!(s.poisoned().is_none(), "{:?}", s.poisoned());
    write(&s, "pages", 63, 9).unwrap();

    no_space("a probe", store_io::probe(dir()).unwrap_err());

    // Closed, copied (a copy needs the store closed) and opened again, still
    // full.
    drop((log, slot, tree, capped, s));
    let copied = store_io::copy_store(
        at("store"),
        at("copy"),
        CopyOptions::default().with_store(opts()),
    );
    no_space("a copy", copied.unwrap_err());
    assert!(!at("copy").join(CONTAINER).exists());
    let s = Store::open_with(at("store"), opts()).unwrap();
    for w in 0..4u64 {
        for i in (w * 16..w * 16 + 16).step_by(5) {
            let round = if i == 63 { 9 } else { 49 };
            assert!(
                read(&s, "pages", i).unwrap() == block(i, round),
                "block {i}"
            );
        }
    }
    assert_eq!(
        s.slot("slot").unwrap().read().unwrap().unwrap(),
        vec![19; 100]
    );
    let snap = s.shadow_region("tree").unwrap().snapshot().unwrap();
    assert_eq!(snap.root(), [19]);
    write(&s, "pages", 0, 77).unwrap();

    // Room again: everything that was refused works, on the same handle.
    std::fs::remove_file(at("filler")).unwrap();
    s.provision_page_region("new", 1 << 20).unwrap();
    write(&s, "new", 0, 5).unwrap();
    files.replace("CURRENT", b"new").unwrap();
    assert_eq!(files.read("CURRENT").unwrap(), b"new");
    assert!(s.poisoned().is_none());
}

/// What the probe says of the stack: `$STORE_IO_STACK_REASON` among the
/// reasons (`-NAME`: not among them), and the class
/// `$STORE_IO_STACK_CLASS`, if given.
#[test]
#[ignore = "run by dev/tools/stacks.sh"]
fn stack_probe() {
    let p = store_io::probe(dir()).unwrap();
    let said = format!("{:?}", p.decision.reasons);
    eprintln!("{} {said}", p.decision.class);
    for want in std::env::var("STORE_IO_STACK_REASON")
        .unwrap()
        .split_whitespace()
    {
        match want.strip_prefix('-') {
            Some(not) => assert!(!said.contains(not), "{not} in {said}"),
            None => assert!(said.contains(want), "no {want} in {said}"),
        }
    }
    if let Ok(class) = std::env::var("STORE_IO_STACK_CLASS") {
        assert_eq!(p.decision.class.to_string(), class, "{said}");
    }
}

/// Durable writes over a ready region, each acknowledged one logged, until
/// the script asks for the end (`$STORE_IO_STACK_STOP` appears) or a write
/// fails. `$STORE_IO_STACK_ENDS` says which of the two must happen.
#[test]
#[ignore = "run by dev/tools/stacks.sh"]
fn stack_write() {
    let env = |n: &str| std::env::var(n).unwrap_or_else(|_| panic!("{n} is not set"));
    let must_fail = match env("STORE_IO_STACK_ENDS").as_str() {
        "failure" => true,
        "stop" => false,
        other => panic!("STORE_IO_STACK_ENDS={other}"),
    };
    let stop = PathBuf::from(env("STORE_IO_STACK_STOP"));
    let mut acks = std::fs::File::create(env("STORE_IO_STACK_ACKS")).unwrap();
    let s = Store::create(dir().join("store"), opts()).unwrap();
    const BLOCKS: u64 = 8192;
    s.provision_page_region("pages", BLOCKS * B as u64).unwrap();
    let start = Instant::now();
    let mut n = 0u64;
    let failed = loop {
        assert!(
            start.elapsed() < Duration::from_secs(300),
            "neither a failure nor a stop"
        );
        if stop.exists() {
            break None;
        }
        // Every block once, far apart, then again.
        let (i, round) = (n * 1021 % BLOCKS, n / BLOCKS);
        match write(&s, "pages", i, round) {
            Ok(()) => {
                writeln!(acks, "{i} {round}").unwrap();
                n += 1;
            }
            Err(e) => break Some(e),
        }
    };
    eprintln!("{n} writes acknowledged, then {failed:?}");
    assert_eq!(failed.is_some(), must_fail);
    let Some(e) = failed else {
        assert!(s.poisoned().is_none());
        return;
    };
    // Never `NoSpace` (a retry would look safe), never a success after it.
    assert!(matches!(e, Error::DurabilityUnknown { .. }), "{e:?}");
    assert!(s.poisoned().is_some());
    for k in 0..50 {
        assert!(
            write(&s, "pages", k, 999).is_err(),
            "a write after the failure"
        );
    }
}

/// Every acknowledged write of [`stack_write`] is there: its round, or a
/// later one that was not acknowledged.
#[test]
#[ignore = "run by dev/tools/stacks.sh"]
fn stack_verify() {
    let acks = std::fs::read_to_string(std::env::var("STORE_IO_STACK_ACKS").unwrap()).unwrap();
    let mut last = std::collections::HashMap::new();
    for line in acks.lines() {
        let (i, round) = line.split_once(' ').unwrap();
        last.insert(i.parse::<u64>().unwrap(), round.parse::<u64>().unwrap());
    }
    assert!(!last.is_empty(), "nothing was acknowledged");
    let s = Store::open_with(dir().join("store"), opts()).unwrap();
    for (&i, &round) in &last {
        let got = read(&s, "pages", i).unwrap();
        assert!(
            got == block(i, round) || got == block(i, round + 1),
            "block {i}: round {round} is lost"
        );
    }
    write(&s, "pages", 0, 5000).unwrap();
    eprintln!("all {} blocks acknowledged are there", last.len());
}

/// What the script looks for on the raw device, to know which sectors to
/// make unreadable.
const PAGE_MARK: &[u8] = b"SIO-UNREADABLE-PAGE-HERE";
const SLOT_MARK: &[u8] = b"SIO-UNREADABLE-SLOT-HERE";

fn marked() -> Vec<u8> {
    let mut b = block(5, 0);
    b[..PAGE_MARK.len()].copy_from_slice(PAGE_MARK);
    b
}

/// Writes the store [`stack_unreadable`] reads.
#[test]
#[ignore = "run by dev/tools/stacks.sh"]
fn stack_marks() {
    let s = Store::create(dir().join("store"), opts()).unwrap();
    let r = s.provision_page_region("pages", 16 * B as u64).unwrap();
    for i in 0..16 {
        let bytes = if i == 5 { marked() } else { block(i, 0) };
        r.write_durable(r.pos(i * B as u64).unwrap(), &bytes)
            .unwrap();
    }
    let slot = s.provision_slot("slot").unwrap();
    slot.commit(b"the version before").unwrap();
    slot.commit(SLOT_MARK).unwrap();
}

/// Sectors that cannot be read: named as they are asked for, everything
/// beside them served, and writes over them taken.
#[test]
#[ignore = "run by dev/tools/stacks.sh"]
fn stack_unreadable() {
    let s = Store::open_with(dir().join("store"), opts()).unwrap();
    let bad = 5 * B as u64..6 * B as u64;
    match read(&s, "pages", 5) {
        Err(Error::Corruption {
            kind: CorruptionKind::MediaError,
            ctx,
            ..
        }) => eprintln!("the read: {ctx}"),
        other => panic!("the unreadable page: {other:?}"),
    }
    for i in (0..16).filter(|&i| i != 5) {
        assert!(read(&s, "pages", i).unwrap() == block(i, 0), "block {i}");
    }
    let (mut good, mut gone) = (0, Vec::new());
    s.page_region("pages")
        .unwrap()
        .scan(0, |item| {
            match item {
                ScanItem::Data { bytes, .. } => good += bytes.len(),
                ScanItem::Unreadable { start, end, .. } => gone.push(start..end),
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    let lost: u64 = gone.iter().map(|r| r.end - r.start).sum();
    eprintln!("the scan: {good} bytes, unreadable {gone:?}");
    assert!(
        !gone.is_empty()
            && gone
                .iter()
                .all(|r| r.start >= bad.start && r.end <= bad.end),
        "{gone:?}"
    );
    assert_eq!(good as u64 + lost, 16 * B as u64);
    // The slot's newest copy is gone: the one before it, and it says so.
    let slot = s.slot("slot").unwrap();
    assert!(slot.may_be_older());
    assert_eq!(slot.read().unwrap().unwrap(), b"the version before");
    assert!(s.poisoned().is_none(), "a read poisons nothing");
    write(&s, "pages", 5, 2).unwrap();
    slot.commit(b"the next").unwrap();
}

/// The same store once its sectors read again: what was written over them.
#[test]
#[ignore = "run by dev/tools/stacks.sh"]
fn stack_rewritten() {
    let s = Store::open_with(dir().join("store"), opts()).unwrap();
    let slot = s.slot("slot").unwrap();
    assert!(!slot.may_be_older());
    assert_eq!(slot.read().unwrap().unwrap(), b"the next");
    for i in 0..16 {
        let round = if i == 5 { 2 } else { 0 };
        assert!(
            read(&s, "pages", i).unwrap() == block(i, round),
            "block {i}"
        );
    }
}
