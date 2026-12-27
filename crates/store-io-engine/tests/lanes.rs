//! An export striped over several files (`FileSinkOptions::lanes`, D-217):
//! every byte where `regions.info` version 2 puts it, no two regions in one
//! block, restored whole; nothing restorable after a failure or a power cut
//! that is not whole; every damage to a lane refused.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use store_io_buf::{BufPool, PoolConfig};
use store_io_core::error::{Capability, CorruptionKind, Error, Named, NotWrittenCause, Op};
use store_io_core::evidence::FsKind;
use store_io_engine::{
    CONTAINER, Chunk, ExportHeader, ExportSink, FileSink, FileSinkOptions, FileSourceOptions,
    ImportError, ImportOptions, ImportReport, ImportSource, REGIONS_INFO, RegionInfo,
    RegionOptions, SinkError, Store, StoreOptions, import,
};
use store_io_format::crc32c::crc32c;
use store_io_format::exportinfo::{self, SPAN};
use store_io_format::exportlanes::{Cursor, LANE_HEAD};
use store_io_platform::{
    CompletionBuf, FileMode, FileName, IoOp, Owner, Platform, Queue, QueueConfig,
};
use store_io_sim::world::TraceEvent;
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

const DIR: &str = "/db";
const OUT: &str = "/backup";
const TO: &str = "/restored";
const CHUNK: usize = 1 << 17;
const B: u64 = 4096;
const STRIPE: u64 = 256 << 10;

fn opts() -> StoreOptions {
    StoreOptions::default()
        .with_queues(2)
        .with_buffers_per_class(64)
        .with_max_io(CHUNK)
}

fn stamped(salt: u64, len: usize) -> Vec<u8> {
    (0..len.div_ceil(8) as u64)
        .flat_map(|w| (w * 8 + salt).to_le_bytes())
        .take(len)
        .collect()
}

/// Pages of `pages` bytes, a small capped region, a log durable to an odd
/// byte, a slot of an odd length and an empty one.
fn store_of(p: &SimPlatform, o: StoreOptions, pages: u64) -> Store<SimPlatform> {
    let s = Store::create(p.clone(), Path::new(DIR), o).unwrap();
    let r = s.provision_page_region("pages", pages).unwrap();
    let _d = r
        .write_durable(r.pos(0).unwrap(), &stamped(1, pages as usize))
        .unwrap();
    let c = s
        .provision_page_region_with(
            "capped",
            RegionOptions::default()
                .with_size(4 * B)
                .with_max_size(16 * B),
        )
        .unwrap();
    let _d = c
        .write_durable(c.pos(0).unwrap(), &stamped(2, 4 * B as usize))
        .unwrap();
    let log = s.provision_append_region("log", 4 * CHUNK as u64).unwrap();
    let t = log.append(&stamped(3, 2 * CHUNK + 1001)).unwrap();
    let _d = log.sync_through(&t).unwrap();
    let _d = s
        .provision_slot("slot")
        .unwrap()
        .commit(b"the object!")
        .unwrap();
    let _e = s.provision_slot("empty").unwrap();
    s
}

fn every_kind(seed: u64) -> (SimPlatform, Store<SimPlatform>) {
    let p = SimPlatform::new(SimConfig::volatile(seed));
    let s = store_of(&p, opts(), 2 * SPAN + 3 * B);
    out_dir(&p);
    (p, s)
}

fn out_dir(p: &SimPlatform) {
    drop(p.open_dir(Path::new(OUT), true).unwrap());
}

fn sink(p: &SimPlatform, lanes: usize, batch: usize) -> FileSink<SimPlatform> {
    let o = FileSinkOptions::default()
        .with_lanes(lanes)
        .with_sync_batch(batch);
    store_io_engine::file_sink(p.clone(), Path::new(OUT), o).unwrap()
}

/// A file's durable bytes in the export's directory.
fn media(p: &SimPlatform, name: &str) -> Option<Vec<u8>> {
    p.with_world(|w| w.media_of(&PathBuf::from(OUT), name).map(<[u8]>::to_vec))
}

fn lane(i: usize) -> String {
    format!("lane-{i:02}.data")
}

#[derive(Default)]
struct Keep {
    regions: Vec<(RegionInfo, Vec<u8>)>,
}

impl ExportSink for Keep {
    fn begin(&mut self, _: &ExportHeader) -> Result<(), SinkError> {
        Ok(())
    }
    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
        self.regions.push((info.clone(), Vec::new()));
        Ok(())
    }
    fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
        let last = self.regions.last_mut().ok_or(SinkError::Refused)?;
        last.1.extend_from_slice(chunk.bytes());
        Ok(())
    }
    fn end_region(&mut self) -> Result<(), SinkError> {
        Ok(())
    }
    fn finish(&mut self) -> Result<(), SinkError> {
        Ok(())
    }
}

fn kept(s: &Store<SimPlatform>) -> Vec<Vec<u8>> {
    let mut k = Keep::default();
    let _r = s.export(&mut k).unwrap();
    k.regions.into_iter().map(|(_, b)| b).collect()
}

fn import_files(p: &SimPlatform) -> Result<ImportReport, Box<ImportError>> {
    let o = FileSourceOptions::default();
    let mut src = store_io_engine::file_source(p.clone(), Path::new(OUT), o).unwrap();
    let mut io = ImportOptions::default();
    io.store = opts();
    import(p.clone(), Path::new(TO), &mut src, io)
}

fn none_restored(p: &SimPlatform) {
    let e = Store::open(p.clone(), Path::new(TO), opts()).unwrap_err();
    let gone = matches!(
        e,
        Error::NotFound {
            what: Named::Store,
            ..
        }
    );
    assert!(gone, "{e:?}");
}

/// The restored store's bytes against the source's (`want`): an append
/// region's durable prefix, every other region whole.
fn restored(p: &SimPlatform, want: &[Vec<u8>]) {
    let s = Store::open(p.clone(), Path::new(TO), opts()).unwrap();
    let got = kept(&s);
    assert_eq!(got.len(), want.len());
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        assert!(g.len() >= w.len() && g[..w.len()] == w[..], "region {i}");
    }
}

/// The directory as the format describes it, read by hand (every stripe at
/// the next place in its lane, blocks shared by no two of them, padding
/// zero), against the source's bytes `want`.
fn layout_holds(p: &SimPlatform, lanes: usize, want: &[Vec<u8>]) {
    let raw = media(p, REGIONS_INFO).unwrap();
    assert_eq!(raw[8], 2, "version 2");
    let x = exportinfo::decode(&raw).unwrap();
    let said = x.lanes.unwrap();
    assert_eq!(said.lens().len(), lanes);
    let align = 1u64 << said.shape.align_log2;
    let files: Vec<Vec<u8>> = (0..lanes).map(|i| media(p, &lane(i)).unwrap()).collect();
    for (i, f) in files.iter().enumerate() {
        assert_eq!(f.len() as u64, LANE_HEAD as u64 + said.lens()[i]);
        assert_eq!(&f[..8], b"SIOXLANE");
        assert_eq!(f[16..32], raw[48..64], "the export's id");
        assert_eq!(usize::from(f[10]), i);
    }
    let (mut k, mut ends) = (0usize, vec![LANE_HEAD as u64; lanes]);
    let regions: Vec<_> = x.regions().collect();
    assert_eq!(regions.len(), want.len());
    for ((rec, spans), bytes) in regions.iter().zip(want) {
        assert_eq!(rec.stream_len, bytes.len() as u64);
        for stripe in bytes.chunks(STRIPE as usize) {
            let at = ends[k % lanes] as usize;
            let room = (stripe.len() as u64).div_ceil(align) * align;
            let f = &files[k % lanes][at..at + room as usize];
            assert!(f[..stripe.len()] == *stripe, "{:?}", rec.name);
            assert!(f[stripe.len()..].iter().all(|&b| b == 0), "padding");
            ends[k % lanes] += room;
            k += 1;
        }
        let crcs: Vec<u32> = bytes.chunks(SPAN as usize).map(crc32c).collect();
        let got: Vec<u32> = (0..spans.len()).map(|i| spans.get(i).unwrap()).collect();
        assert_eq!(got, crcs, "{:?}", rec.name);
    }
    for (f, end) in files.iter().zip(&ends) {
        assert_eq!(f.len() as u64, *end);
    }
    assert!(media(p, "region-00000.data").is_none());
}

/// Every kind of region over 1 to 16 files: laid out as the format says,
/// and restored whole. Without lanes the record stays version 1.
#[test]
fn test_every_kind_round_trips_over_lanes() {
    for lanes in [1, 2, 3, 8, 16] {
        let (p, s) = every_kind(7000 + lanes as u64);
        let want = kept(&s);
        let r = s.export(&mut sink(&p, lanes, 0)).unwrap();
        assert!(r.complete && r.regions == 5);
        layout_holds(&p, lanes, &want);
        assert!(import_files(&p).unwrap().complete);
        restored(&p, &want);
    }
    let (p, s) = every_kind(7020);
    let _r = s.export(&mut sink(&p, 0, 0)).unwrap();
    assert_eq!(media(&p, REGIONS_INFO).unwrap()[8], 1);
    assert!(media(&p, &lane(0)).is_none());
}

/// Region lengths around the stripe and the span, blocks of 512 bytes to
/// 16 KiB, chunks and pieces of several sizes, completions in any order
/// and held back.
#[test]
fn test_shapes_around_the_stripe_round_trip() {
    let mut x: u64 = 0x5EED_0217;
    let mut next = move |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    let edges = [
        STRIPE - 16384,
        STRIPE,
        STRIPE + 16384,
        SPAN,
        SPAN + 16384,
        3 * STRIPE,
    ];
    for seed in 0..24u64 {
        let mut cfg = SimConfig::volatile(7100 + seed);
        cfg.reorder = next(2) == 0;
        let p = SimPlatform::new(cfg);
        let mut o = opts();
        o.max_io = [1usize << 14, 1 << 17, 1 << 18][next(3) as usize];
        o.background_io = [16384u32, 48 << 10, 192 << 10, 256 << 10][next(4) as usize];
        o.block_size = [None, Some(8192), Some(16384)][next(3) as usize];
        let s = store_of(&p, o, edges[next(6) as usize]);
        out_dir(&p);
        let want = kept(&s);
        p.with_world(|w| {
            w.set_digests(next(4) != 0);
            w.hold_reaps(next(64));
        });
        let lanes = 1 + next(16) as usize;
        let mut so = FileSinkOptions::default()
            .with_lanes(lanes)
            .with_sync_batch(next(4) as usize);
        so.store.max_io = 8 << 20;
        so.store.background_io = [4096u32, 64 << 10, 1 << 20][next(3) as usize];
        let mut fs = store_io_engine::file_sink(p.clone(), Path::new(OUT), so).unwrap();
        assert!(s.export(&mut fs).unwrap().complete, "seed {seed}");
        drop(fs);
        p.with_world(|w| w.hold_reaps(0));
        layout_holds(&p, lanes, &want);
        assert!(import_files(&p).unwrap().complete, "seed {seed}");
        restored(&p, &want);
    }
}

/// An export of a store with no region has its lanes, all empty, and
/// restores; and more than 16 lanes are refused before anything is made.
#[test]
fn test_no_region_and_too_many_lanes() {
    let p = SimPlatform::new(SimConfig::volatile(7200));
    let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
    out_dir(&p);
    for lanes in [17, usize::MAX] {
        let o = FileSinkOptions::default().with_lanes(lanes);
        let e = store_io_engine::file_sink(p.clone(), Path::new(OUT), o).unwrap_err();
        let refused = matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::InvalidOptions,
                ..
            }
        );
        assert!(refused, "{e:?}");
    }
    assert!(s.export(&mut sink(&p, 4, 0)).unwrap().complete);
    layout_holds(&p, 4, &[]);
    assert!(import_files(&p).unwrap().complete);
}

/// On NTFS a striped export's writes go to the platform's worker threads,
/// each its own piece (never gathered); without lanes nothing changed there.
#[test]
fn test_ntfs_lanes_write_on_worker_threads() {
    for (lanes, want) in [(0, Owner::Thread), (8, Owner::Pool)] {
        let (p, s) = every_kind(7300 + lanes as u64);
        let bytes = kept(&s);
        let dir = p.open_dir(Path::new(DIR), false).unwrap();
        let name = FileName::new(CONTAINER).unwrap();
        let f = p.open_file(&dir, &name, FileMode::ReadOnly).unwrap();
        let mut ev = p.probe(&dir, &f).unwrap();
        ev.fs.kind = FsKind::Ntfs;
        p.with_world(|w| w.set_evidence(Some(ev)));
        // Commits quiet for longer than the export's pace looks back: what
        // an export of one file per region gathers its writes for.
        p.with_world(|w| w.advance_clock_ns(6_000_000_000));
        let mut fs = sink(&p, lanes, 0);
        assert!(s.export(&mut fs).unwrap().complete);
        drop(fs);
        let made = p.with_world(|w| w.queue_owners().to_vec());
        assert_eq!(made.last(), Some(&want), "{lanes} lanes");
        let first = if lanes > 0 {
            layout_holds(&p, lanes, &bytes);
            lane(0)
        } else {
            "region-00000.data".to_owned()
        };
        let longest = p.with_world(|w| {
            let f = w.file_id(&PathBuf::from(OUT), &first).unwrap();
            let lens = w.trace().iter().filter_map(|e| match e {
                TraceEvent::Write { file, len, .. } if *file == f => Some(*len),
                _ => None,
            });
            lens.max().unwrap()
        });
        let whole = if lanes > 0 { CHUNK as u64 } else { SPAN };
        assert_eq!(longest, whole, "{lanes} lanes");
    }
}

/// Each of an export's platform steps refused in turn (a create, an
/// allocation, a write, a flush, a sync), then a crash that keeps, drops or
/// tears what was not flushed: what the export counted is in its lanes,
/// whole, and a directory the import takes holds everything.
#[test]
fn test_a_power_cut_at_any_step_leaves_no_false_backup() {
    let (base, want, durable) = {
        let (p, s) = every_kind(7400);
        let want = kept(&s);
        let durable = s.append_region("log").unwrap().durable_through();
        drop(s);
        (p, want, durable)
    };
    let fixture = || {
        let p = base.fork();
        let s = Store::open(p.clone(), Path::new(DIR), opts()).unwrap();
        let _at = s.append_region("log").unwrap().resume_at(durable).unwrap();
        (p, s)
    };
    let probe = |p: &SimPlatform, cut: u64| {
        let steps = Arc::new(AtomicU64::new(0));
        let n = Arc::clone(&steps);
        p.with_world(|w| {
            w.set_step_probe(Some(Arc::new(move || {
                n.fetch_add(1, Ordering::Relaxed) >= cut
            })));
        });
        steps
    };
    for (lanes, batch) in [(3, 0), (3, 1), (2, 2)] {
        let all = {
            let (p, s) = fixture();
            let steps = probe(&p, u64::MAX);
            let _r = s.export(&mut sink(&p, lanes, batch)).unwrap();
            steps.load(Ordering::Relaxed)
        };
        assert!(all > 20, "{all} steps");
        let (mut refused, mut taken) = (0, 0);
        for cut in 0..=all {
            let (p, s) = fixture();
            let _steps = probe(&p, cut);
            let done = s.export(&mut sink(&p, lanes, batch));
            let (ok, ended) = match done {
                Ok(r) => (true, r.regions),
                Err(e) => (false, e.report.regions),
            };
            drop(s);
            p.with_world(|w| {
                w.set_step_probe(None);
                w.crash(&if cut % 2 == 0 {
                    CrashMode::Random
                } else {
                    CrashMode::LoseAll
                });
            });
            // The regions counted, found by the format's rule alone.
            let shape = exportlanes_shape(lanes);
            let mut c = Cursor::new(shape);
            for (i, bytes) in want.iter().enumerate().take(ended) {
                let placed = c.place(bytes.len() as u64).unwrap();
                let mut at = 0;
                while let Some(a) = placed.at(at) {
                    let n = a.left.min(bytes.len() as u64 - at) as usize;
                    let f = media(&p, &lane(a.lane)).unwrap_or_default();
                    let from = a.offset as usize;
                    let got = f.get(from..from + n);
                    let want = &bytes[at as usize..at as usize + n];
                    assert!(
                        got == Some(want),
                        "cut {cut}: region {i} counted, not there"
                    );
                    at += n as u64;
                }
            }
            let info = media(&p, REGIONS_INFO);
            let o = FileSourceOptions::default();
            let src = store_io_engine::file_source(p.clone(), Path::new(OUT), o);
            let whole = src.is_ok() && import_files(&p).is_ok_and(|r| r.complete);
            if whole {
                restored(&p, &want);
                taken += 1;
            } else {
                assert!(!ok, "cut {cut}: Ok, and not restorable");
                let decodes = info.is_some_and(|b| exportinfo::decode(&b).is_ok());
                assert!(!decodes, "cut {cut}: a record without its lanes");
                refused += 1;
            }
        }
        assert!(refused > 10 && taken > 0, "{refused} {taken}");
    }
}

/// The shape these exports have (4 KiB blocks; the id does not place).
fn exportlanes_shape(lanes: usize) -> store_io_format::exportlanes::Shape {
    store_io_format::exportlanes::Shape {
        id: [1; 16],
        count: lanes as u16,
        stripe_log2: 18,
        align_log2: 12,
    }
}

/// Each write of an export failing in turn (later ones in flight, held
/// back): never `Ok`, the report at the write that failed or before, no
/// region counted that is not durable, and nothing an import takes.
#[test]
fn test_a_failing_write_fails_the_export_where_it_began() {
    let (p, s) = every_kind(7500);
    let first = p.with_world(|w| w.writes());
    let _r = s.export(&mut sink(&p, 4, 1)).unwrap();
    let writes = p.with_world(|w| w.writes()) - first;
    assert!(writes > 15, "{writes}");
    let (mut in_pages, mut late) = (0, 0);
    for k in 1..=writes {
        for short in [false, true] {
            let (p, s) = every_kind(7501);
            p.with_world(|w| {
                let n = w.writes();
                if short {
                    w.faults_mut().short_write = Some(n + k);
                } else {
                    w.faults_mut().fail_write = Some(n + k);
                }
                w.hold_reaps(1 << 40);
            });
            let e = s
                .export(&mut sink(&p, 4, 1))
                .expect_err(&format!("write {k} of {writes}, short {short}"));
            p.with_world(|w| w.hold_reaps(0));
            if !short {
                assert!(matches!(e.error, Error::Io { op: Op::Write, .. }), "{k}");
            }
            let r = &e.report;
            assert!(!r.complete);
            assert_eq!(r.offset % B, 0, "write {k}: {}", r.offset);
            if r.region.as_deref() == Some("pages") && r.offset > 0 {
                in_pages += 1;
            }
            late += usize::from(r.regions >= 3);
            let whole = media(&p, REGIONS_INFO).is_some_and(|b| exportinfo::decode(&b).is_ok());
            assert!(!whole, "write {k}");
        }
    }
    assert!(in_pages > 4 && late >= 4, "{in_pages} {late}");
}

/// Replaces `name` in the export by `bytes`, durable.
fn put_file(p: &SimPlatform, name: &str, bytes: &[u8]) {
    let d = p.open_dir(Path::new(OUT), false).unwrap();
    let n = FileName::new(name).unwrap();
    let _gone = p.unlink(&d, &n);
    let f = p.create_file(&d, &n).unwrap();
    let piece = 64usize << 10;
    let pool = BufPool::new(&PoolConfig::uniform(4096, piece, piece, 2)).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    let mut out = CompletionBuf::with_capacity(2);
    for (i, c) in bytes.chunks(piece).enumerate() {
        let mut buf = pool.take(piece).unwrap();
        buf.as_mut_capacity().fill(0);
        buf.as_mut_capacity()[..c.len()].copy_from_slice(c);
        assert!(buf.set_len(piece));
        let op = IoOp::Write {
            file: &f,
            offset: (i * piece) as u64,
            buf,
            dsync: false,
        };
        q.submit(op, 1).unwrap();
        let _n = q.wait(1, &mut out).unwrap();
        let _done = out.drain().count();
    }
    p.set_len(&f, bytes.len() as u64).unwrap();
    p.flush_all(&f).unwrap();
    p.sync_dir(&d).unwrap();
}

fn corrupt(e: &Error) -> bool {
    matches!(
        e,
        Error::Corruption {
            kind: CorruptionKind::Metadata,
            ..
        }
    )
}

/// `b` with its last four bytes made the CRC-32C of the rest.
fn sealed(mut b: Vec<u8>) -> Vec<u8> {
    let n = b.len() - 4;
    let crc = crc32c(&b[..n]).to_le_bytes();
    b[n..].copy_from_slice(&crc);
    b
}

/// A lane missing, cut, longer, swapped, of another export of the same
/// store, or with a byte changed anywhere but in padding: refused, nothing
/// restored. One of a newer version is told apart.
#[test]
fn test_every_damage_to_a_lane_is_refused() {
    let (p, s) = every_kind(7600);
    let want = kept(&s);
    let _r = s.export(&mut sink(&p, 3, 0)).unwrap();
    let mine: Vec<Vec<u8>> = (0..3).map(|i| media(&p, &lane(i)).unwrap()).collect();
    let (q, t) = every_kind(7600);
    let _r = t.export(&mut sink(&q, 3, 0)).unwrap();
    let other = media(&q, &lane(1)).unwrap();
    assert_eq!(other.len(), mine[1].len());
    assert!(other != mine[1], "another export's id");
    let flipped = |i: usize, at: usize| {
        let mut b = mine[i].clone();
        b[at] ^= 1;
        b
    };
    let mut cut = mine[1].clone();
    cut.truncate(cut.len() - 4096);
    let mut long = mine[1].clone();
    long.extend_from_slice(&[0; 4096]);
    let cases = [
        ("cut", 1, cut),
        ("longer", 1, long),
        ("empty", 1, Vec::new()),
        ("swapped", 1, mine[2].clone()),
        ("another export's", 1, other),
        ("its head's reserved bytes", 0, flipped(0, 5000)),
        ("its first stripe", 0, flipped(0, LANE_HEAD)),
        (
            "its third lane's second stripe",
            2,
            flipped(2, LANE_HEAD + 300_000),
        ),
    ];
    for (what, i, bytes) in cases {
        put_file(&p, &lane(i), &bytes);
        let e = import_files(&p).unwrap_err();
        assert!(corrupt(&e.error), "{what}: {:?}", e.error);
        none_restored(&p);
        put_file(&p, &lane(i), &mine[i]);
    }
    let d = p.open_dir(Path::new(OUT), false).unwrap();
    p.unlink(&d, &FileName::new(&lane(2)).unwrap()).unwrap();
    let e = import_files(&p).unwrap_err();
    assert!(corrupt(&e.error), "missing: {:?}", e.error);
    put_file(&p, &lane(2), &mine[2]);
    // A lane's head of version 2, whole.
    let mut newer = mine[0].clone();
    newer[8] = 2;
    let head = sealed(newer[..LANE_HEAD].to_vec());
    newer[..LANE_HEAD].copy_from_slice(&head);
    put_file(&p, &lane(0), &newer);
    let e = import_files(&p).unwrap_err();
    let unsupported = matches!(
        e.error,
        Error::Unsupported {
            what: Capability::FormatVersion,
            ..
        }
    );
    assert!(unsupported, "{:?}", e.error);
    none_restored(&p);
    put_file(&p, &lane(0), &mine[0]);
    // As it was: restored.
    assert!(import_files(&p).unwrap().complete);
    restored(&p, &want);
}

/// `regions.info` with a good checksum and a field of its lanes section
/// changed: refused, whatever the field; a version 3 is told apart.
#[test]
fn test_a_record_whose_lanes_disagree_is_refused() {
    let (p, s) = every_kind(7700);
    let _r = s.export(&mut sink(&p, 3, 0)).unwrap();
    let raw = media(&p, REGIONS_INFO).unwrap();
    let edits: [(&str, usize, &[u8]); 8] = [
        ("the id", 50, &[0xFF]),
        ("no id", 48, &[0; 16]),
        ("two lanes", 64, &[2, 0]),
        ("no lane", 64, &[0, 0]),
        ("another stripe", 66, &[17]),
        ("another alignment", 67, &[13]),
        ("a reserved byte", 68, &[1]),
        ("a lane's length", 73, &[0x55]),
    ];
    for (what, at, v) in edits {
        let mut b = raw.clone();
        b[at..at + v.len()].copy_from_slice(v);
        put_file(&p, REGIONS_INFO, &sealed(b));
        let e = import_files(&p).unwrap_err();
        assert!(corrupt(&e.error), "{what}: {:?}", e.error);
        none_restored(&p);
    }
    let mut b = raw;
    b[8] = 3;
    put_file(&p, REGIONS_INFO, &sealed(b));
    let e = import_files(&p).unwrap_err();
    assert!(
        matches!(e.error, Error::Unsupported { .. }),
        "{:?}",
        e.error
    );
}

/// An export made on blocks of 4 KiB and copied to a device of 16 KiB
/// ones: stripes then start inside the reader's blocks.
#[test]
fn test_a_reader_of_larger_blocks_than_the_lanes_alignment() {
    let (p, s) = every_kind(7800);
    let want = kept(&s);
    let _r = s.export(&mut sink(&p, 3, 0)).unwrap();
    let raw = media(&p, REGIONS_INFO).unwrap();
    let said = exportinfo::decode(&raw).unwrap().lanes.unwrap();
    assert_eq!(said.shape.align_log2, 12);
    assert!(said.lens().iter().any(|l| l % (16 << 10) != 0));
    let to = SimPlatform::new(SimConfig {
        logical_block: 16 << 10,
        ..SimConfig::volatile(7801)
    });
    out_dir(&to);
    for name in [lane(0), lane(1), lane(2), REGIONS_INFO.to_string()] {
        put_file(&to, &name, &media(&p, &name).unwrap());
    }
    // A store of 4 KiB blocks cannot live there: read by hand.
    let o = FileSourceOptions::default();
    let mut src = store_io_engine::file_source(to.clone(), Path::new(OUT), o).unwrap();
    let _h = src.header().unwrap();
    for (i, bytes) in want.iter().enumerate() {
        assert!(src.next_region().unwrap().is_some());
        let mut got = vec![0u8; bytes.len()];
        let mut at = 0;
        while at < got.len() {
            let n = src.read(&mut got[at..]).unwrap();
            assert!(n > 0, "region {i} short at {at}");
            at += n;
        }
        assert!(got == *bytes, "region {i}");
    }
    assert!(src.next_region().unwrap().is_none());
}

/// Written in turn, no lane's write starts past the bytes before it: a file
/// system that zeroes such a gap (NTFS's valid data length) zeroes none.
#[test]
fn test_lanes_leave_no_gap_to_zero() {
    let p = SimPlatform::new(SimConfig {
        valid_data_model: true,
        ..SimConfig::volatile(7900)
    });
    let s = store_of(&p, opts(), 2 * SPAN + 3 * B);
    out_dir(&p);
    let before = p.with_world(|w| w.gap_fill_bytes());
    let _r = s.export(&mut sink(&p, 3, 0)).unwrap();
    assert_eq!(p.with_world(|w| w.gap_fill_bytes()), before);
}

/// Each flush of an export failing in turn, alone (the lanes', then
/// `regions.info`'s): never `Ok`, the error the flush's, every region the
/// report counts flushed before it, and nothing an import takes that is not
/// whole.
#[test]
fn test_a_failing_flush_counts_none_of_its_batch() {
    let flushes = {
        let (p, s) = every_kind(8000);
        let before = p.with_world(|w| w.flushes());
        let _r = s.export(&mut sink(&p, 3, 2)).unwrap();
        p.with_world(|w| w.flushes()) - before
    };
    // Regions 0 and 1, 2 and 3 (the empty slot in no lane), the cut lanes,
    // the record.
    assert!(flushes >= 8, "{flushes}");
    let mut counted = Vec::new();
    for k in 1..=flushes {
        let (p, s) = every_kind(8000);
        let want = kept(&s);
        p.with_world(|w| {
            let n = w.flushes();
            w.faults_mut().fail_flush = Some(n + k);
        });
        let e = s.export(&mut sink(&p, 3, 2)).unwrap_err();
        let flush = matches!(
            e.error,
            Error::Io {
                op: Op::FlushAll,
                ..
            }
        );
        assert!(flush, "flush {k}: {:?}", e.error);
        assert!(!e.report.complete);
        counted.push(e.report.regions);
        let o = FileSourceOptions::default();
        let src = store_io_engine::file_source(p.clone(), Path::new(OUT), o);
        let taken = src.is_ok() && import_files(&p).is_ok();
        // The record's own flush: written, every lane durable before it, so
        // an import may take it, whole.
        assert!(!taken || k == flushes, "flush {k}");
        if taken {
            restored(&p, &want);
        }
    }
    assert_eq!(counted[..3], [0, 0, 0], "the first batch's");
    assert!(
        counted.is_sorted() && counted.last() == Some(&5),
        "{counted:?}"
    );
}

/// Forwards to a striped sink, taking a commit hold at the second region's
/// first chunk.
struct HoldAtSecond {
    inner: FileSink<SimPlatform>,
    on: Store<SimPlatform>,
    regions: usize,
    hold: Option<store_io_engine::CommitHold>,
}

impl ExportSink for HoldAtSecond {
    fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
        self.inner.begin(header)
    }
    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
        self.regions += 1;
        self.inner.region(info)
    }
    fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
        if self.regions == 2 && self.hold.is_none() {
            self.hold = Some(self.on.commit_hold());
        }
        self.inner.data(chunk)
    }
    fn end_region(&mut self) -> Result<(), SinkError> {
        self.inner.end_region()
    }
    fn finish(&mut self) -> Result<(), SinkError> {
        self.inner.finish()
    }
}

/// Commits resuming on the source while a striped export has its writes in
/// flight, on one device (its reads and writes one call's), with the
/// device's unpaced cap at 1 and at 4: the export completes, laid out and
/// restored whole.
#[test]
fn test_commits_resuming_mid_export_do_not_stall_it() {
    for unpaced in [1u32, 4] {
        for paced in [false, true] {
            let p = SimPlatform::new(SimConfig::volatile(8100));
            let mut o = opts();
            o.background_unpaced = unpaced;
            let s = store_of(&p, o, 2 * SPAN + 3 * B);
            out_dir(&p);
            let want = kept(&s);
            if !paced {
                p.with_world(|w| w.advance_clock_ns(10_000_000_000));
            }
            let mut w = HoldAtSecond {
                inner: sink(&p, 8, 1),
                on: s.clone(),
                regions: 0,
                hold: None,
            };
            p.with_world(|w| w.hold_reaps(1 << 40));
            let r = s.export(&mut w);
            p.with_world(|w| w.hold_reaps(0));
            assert!(r.unwrap().complete, "{unpaced} {paced}");
            assert!(w.hold.is_some());
            drop(w);
            layout_holds(&p, 8, &want);
            assert!(import_files(&p).unwrap().complete);
        }
    }
}
