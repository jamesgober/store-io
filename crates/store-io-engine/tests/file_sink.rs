//! `FileSink` (PLANNING R5.6, D-168): an export written to a directory, one
//! data file per region and a `regions.info` record; what it is pushed
//! checked, every refusal sticky; its failures the export's, whatever a
//! caller's wrapper returned.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use store_io_core::error::{Error, NotWrittenCause, Op, ReserveTag};
use store_io_core::evidence::FsKind;
use store_io_engine::{
    CONTAINER, Chunk, ExportError, ExportHeader, ExportOptions, ExportReport, ExportSink, FileSink,
    FileSinkOptions, REGIONS_INFO, RegionInfo, RegionOptions, SinkError, Store, StoreOptions,
};
use store_io_format::crc32c::crc32c;
use store_io_format::exportinfo::{self, SPAN};
use store_io_platform::{FileMode, FileName, Owner, Platform};
use store_io_sim::{SimConfig, SimPlatform};

const DIR: &str = "/db";
const OUT: &str = "/backup";
const CHUNK: usize = 1 << 17;
const B: u64 = 4096;

fn opts() -> StoreOptions {
    StoreOptions::default()
        .with_queues(2)
        .with_buffers_per_class(64)
        .with_max_io(CHUNK)
}

fn store(seed: u64) -> (SimPlatform, Store<SimPlatform>) {
    let p = SimPlatform::new(SimConfig::volatile(seed));
    let s = Store::create(p.clone(), Path::new(DIR), opts()).unwrap();
    (p, s)
}

/// Each 8-byte word holds its own offset plus `salt`.
fn stamped(salt: u64, len: usize) -> Vec<u8> {
    (0..len.div_ceil(8) as u64)
        .flat_map(|w| (w * 8 + salt).to_le_bytes())
        .take(len)
        .collect()
}

fn page(s: &Store<SimPlatform>, name: &str, len: u64, salt: u64) -> Vec<u8> {
    let r = s.provision_page_region(name, len).unwrap();
    let data = stamped(salt, len as usize);
    let _d = r.write_durable(r.pos(0).unwrap(), &data).unwrap();
    data
}

fn cause(e: &Error) -> Option<NotWrittenCause> {
    match e {
        Error::NotWritten { cause, .. } => Some(*cause),
        _ => None,
    }
}

/// An empty directory for the sink.
fn out_dir(p: &SimPlatform) {
    drop(p.open_dir(Path::new(OUT), true).unwrap());
}

fn sink(p: &SimPlatform) -> FileSink<SimPlatform> {
    batched(p, 0)
}

/// A sink syncing its region files `n` at a time (0: the default).
fn batched(p: &SimPlatform, n: usize) -> FileSink<SimPlatform> {
    let mut o = FileSinkOptions::default();
    o.sync_batch = n;
    store_io_engine::file_sink(p.clone(), Path::new(OUT), o).unwrap()
}

/// A sink syncing each region at its `end_region`: its progress exact.
fn each(p: &SimPlatform) -> FileSink<SimPlatform> {
    batched(p, 1)
}

/// A file's durable bytes in the sink's directory (`None`: not there).
fn media(p: &SimPlatform, name: &str) -> Option<Vec<u8>> {
    p.with_world(|w| w.media_of(&PathBuf::from(OUT), name).map(<[u8]>::to_vec))
}

/// What each region's bytes are, by a sink that keeps them.
#[derive(Default)]
struct Keep {
    header: Option<ExportHeader>,
    regions: Vec<(RegionInfo, Vec<u8>)>,
}

impl ExportSink for Keep {
    fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
        self.header = Some(header.clone());
        Ok(())
    }
    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
        self.regions.push((info.clone(), Vec::new()));
        Ok(())
    }
    fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
        let i = self.regions.len() - 1;
        self.regions[i].1.extend_from_slice(chunk.bytes());
        Ok(())
    }
    fn end_region(&mut self) -> Result<(), SinkError> {
        Ok(())
    }
    fn finish(&mut self) -> Result<(), SinkError> {
        Ok(())
    }
}

/// What a wrapper does to the calls it forwards to its `FileSink`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Misuse {
    None,
    /// `begin` forwarded twice.
    BeginTwice,
    /// Region 0's `end_region` not forwarded.
    SkipFirstEnd,
    /// The first chunk not forwarded (the next is not at the region's next
    /// byte).
    DropFirstChunk,
    /// `end_region` forwarded before the first chunk.
    EndEarly,
    /// Region 1's calls not forwarded (fewer regions than the header says).
    SkipSecondRegion,
    /// `finish` forwarded twice.
    FinishTwice,
    /// Region 0's info forwarded with generation 0.
    BadInfo,
    /// The header forwarded with a total of one block.
    SmallTotal,
    /// Region 1 forwarded under region 0's name.
    SameName,
    /// The header forwarded with a region count of 1.
    FewerCount,
    /// The header forwarded with a block size that is no power of two.
    BadBlock,
    /// The header forwarded with a region count past the format's table.
    HugeCount,
    /// `finish` not forwarded: the sink never finishes.
    NoFinish,
}

/// A caller's wrapper around a `FileSink` that misuses it as told and
/// swallows every error the sink returns (so only the call can tell the
/// export the sink failed), keeping which call each came from.
struct Wrap {
    inner: FileSink<SimPlatform>,
    misuse: Misuse,
    regions: usize,
    chunks: usize,
    first: String,
    errors: Vec<(&'static str, SinkError)>,
}

impl Wrap {
    fn new(p: &SimPlatform, misuse: Misuse, batch: usize) -> Self {
        Self {
            inner: batched(p, batch),
            misuse,
            regions: 0,
            chunks: 0,
            first: String::new(),
            errors: Vec::new(),
        }
    }

    fn eat(&mut self, call: &'static str, r: Result<(), SinkError>) -> Result<(), SinkError> {
        if let Err(e) = r {
            self.errors.push((call, e));
        }
        Ok(())
    }

    /// Whether the current region's calls are forwarded.
    fn skipping(&self) -> bool {
        self.misuse == Misuse::SkipSecondRegion && self.regions == 2
    }
}

impl ExportSink for Wrap {
    fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
        let mut h = header.clone();
        match self.misuse {
            Misuse::SmallTotal => h.total = B,
            Misuse::FewerCount => h.region_count = 1,
            Misuse::BadBlock => h.block_size = 3 * B,
            Misuse::HugeCount => h.region_count = u32::MAX,
            _ => {}
        }
        let r = self.inner.begin(&h);
        self.eat("begin", r)?;
        if self.misuse == Misuse::BeginTwice {
            let r = self.inner.begin(header);
            self.eat("begin", r)?;
        }
        Ok(())
    }

    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
        self.regions += 1;
        self.chunks = 0;
        if self.skipping() {
            return Ok(());
        }
        let mut i = info.clone();
        if self.regions == 1 {
            self.first = info.name.clone();
            if self.misuse == Misuse::BadInfo {
                i.generation = 0;
            }
        }
        if self.misuse == Misuse::SameName && self.regions == 2 {
            i.name = self.first.clone();
        }
        let r = self.inner.region(&i);
        self.eat("region", r)
    }

    fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
        self.chunks += 1;
        if self.skipping() {
            return Ok(());
        }
        if self.chunks == 1 {
            match self.misuse {
                Misuse::DropFirstChunk => return Ok(()),
                Misuse::EndEarly => {
                    let r = self.inner.end_region();
                    self.eat("end_region", r)?;
                }
                _ => {}
            }
        }
        let r = self.inner.data(chunk);
        self.eat("data", r)
    }

    fn end_region(&mut self) -> Result<(), SinkError> {
        if self.skipping() || (self.misuse == Misuse::SkipFirstEnd && self.regions == 1) {
            return Ok(());
        }
        let r = self.inner.end_region();
        self.eat("end_region", r)
    }

    fn finish(&mut self) -> Result<(), SinkError> {
        if self.misuse == Misuse::NoFinish {
            return Ok(());
        }
        let r = self.inner.finish();
        self.eat("finish", r)?;
        if self.misuse == Misuse::FinishTwice {
            let r = self.inner.finish();
            self.eat("finish", r)?;
        }
        Ok(())
    }
}

/// A store of every kind: a page region of three spans and a bit, a
/// capped page region, a positioned append region, a slot and an empty
/// slot.
fn every_kind(seed: u64) -> (SimPlatform, Store<SimPlatform>) {
    every_kind_with(seed, opts())
}

/// [`every_kind`] in a store created with `o`.
fn every_kind_with(seed: u64, o: StoreOptions) -> (SimPlatform, Store<SimPlatform>) {
    let p = SimPlatform::new(SimConfig::volatile(seed));
    let s = Store::create(p.clone(), Path::new(DIR), o).unwrap();
    let _p = page(&s, "pages", 2 * SPAN + 3 * B, 1);
    let capped = s
        .provision_page_region_with(
            "capped",
            RegionOptions::default()
                .with_size(4 * B)
                .with_max_size(16 * B),
        )
        .unwrap();
    let _d = capped
        .write_durable(capped.pos(0).unwrap(), &stamped(2, 4 * B as usize))
        .unwrap();
    let log = s.provision_append_region("log", 4 * CHUNK as u64).unwrap();
    let t = log.append(&stamped(3, CHUNK + 1000)).unwrap();
    let _d = log.sync_through(&t).unwrap();
    let _d = s
        .provision_slot("slot")
        .unwrap()
        .commit(b"the object")
        .unwrap();
    let _e = s.provision_slot("empty").unwrap();
    out_dir(&p);
    (p, s)
}

fn export(
    s: &Store<SimPlatform>,
    sink: &mut dyn ExportSink,
) -> Result<ExportReport, Box<ExportError>> {
    s.export(sink)
}

/// An export's queues copy in bulk on the platform's worker threads
/// (`Owner::Pool`, D-178) on a RAM-backed device, its stream's and its
/// `FileSink`'s; on any other device, and for an ordinary read stream, the
/// caller's own (`Owner::Thread`).
#[test]
fn test_an_export_s_queues_are_pooled_only_on_a_ram_backed_device() {
    let probe = SimPlatform::new(SimConfig::volatile(3071));
    let mut ram = Store::create(probe, Path::new(DIR), opts())
        .unwrap()
        .report()
        .evidence
        .clone();
    ram.device.bus = store_io_core::evidence::Bus::Ram;
    for (seed, evidence, want) in [(3072, None, Owner::Thread), (3073, Some(ram), Owner::Pool)] {
        let p = SimPlatform::new(SimConfig {
            evidence,
            ..SimConfig::volatile(seed)
        });
        let mut o = opts();
        o.trust.override_refusal = true;
        let s = Store::create(p.clone(), Path::new(DIR), o).unwrap();
        let data = page(&s, "pages", 8 * B, 1);
        out_dir(&p);
        let before = p.with_world(|w| w.queue_owners().len());
        let mut fs = sink(&p);
        let r = export(&s, &mut fs).unwrap();
        assert!(r.complete);
        drop(fs);
        let made: Vec<Owner> = p.with_world(|w| w.queue_owners()[before..].to_vec());
        let bulk = made.iter().filter(|o| **o == want).count();
        assert!(bulk >= 2, "{want:?}: the stream's and the sink's: {made:?}");
        if want == Owner::Pool {
            assert_eq!(bulk, 2, "only the export's two: {made:?}");
        }
        assert_eq!(media(&p, "region-00000.data").as_deref(), Some(&data[..]));
        let pages = s.provision_page_region("more", 4 * B).unwrap();
        let before = p.with_world(|w| w.queue_owners().len());
        for c in pages.read_stream(0..4 * B).unwrap() {
            drop(c.unwrap());
        }
        let made: Vec<Owner> = p.with_world(|w| w.queue_owners()[before..].to_vec());
        assert_eq!(made, vec![Owner::Thread], "a read stream's");
    }
}

/// Every region's bytes in its own file, exactly its stream length, and a
/// `regions.info` that decodes to the header, the facts, every region's
/// attributes and the CRC-32C of each 1 MiB span of each file.
#[test]
fn test_every_kind_is_written_and_described() {
    let (p, s) = every_kind(3000);
    let mut keep = Keep::default();
    let _r = export(&s, &mut keep).unwrap();
    let mut fs = sink(&p);
    let r = export(&s, &mut fs).unwrap();
    assert!(r.complete);
    assert_eq!(r.regions, 5);
    let h = keep.header.unwrap();
    for (i, (info, bytes)) in keep.regions.iter().enumerate() {
        let got = media(&p, &format!("region-{i:05}.data")).unwrap();
        assert!(got == *bytes, "region {i}'s file");
        assert_eq!(got.len() as u64, info.stream_len());
    }
    let raw = media(&p, REGIONS_INFO).unwrap();
    let x = exportinfo::decode(&raw).unwrap();
    assert_eq!(x.header.region_count, 5);
    assert_eq!(1u64 << x.header.block_log2, h.block_size);
    assert_eq!(x.header.total, h.total);
    assert_eq!(x.header.lend as usize, h.lend);
    assert_eq!(x.header.writable, h.writable);
    let recs: Vec<_> = x.regions().collect();
    assert_eq!(recs.len(), 5);
    for ((rec, spans), (info, bytes)) in recs.iter().zip(&keep.regions) {
        assert_eq!(rec.name.as_str(), info.name);
        assert_eq!(rec.kind, info.kind);
        assert_eq!(rec.generation, info.generation);
        assert_eq!(rec.tag, info.tag);
        assert_eq!(rec.cap, info.cap);
        assert_eq!(rec.fill, info.fill);
        assert_eq!(rec.fill_key, info.fill_key);
        assert_eq!(rec.data_size, info.data_size);
        assert_eq!(rec.durable_len, info.durable_len);
        assert_eq!(rec.object_len.map(u64::from), info.object_len);
        assert_eq!(rec.stream_len, info.stream_len());
        let want: Vec<u32> = bytes.chunks(SPAN as usize).map(crc32c).collect();
        assert_eq!(spans.len(), want.len(), "{}'s spans", info.name);
        for (k, c) in want.iter().enumerate() {
            assert_eq!(spans.get(k), Some(*c), "{} span {k}", info.name);
        }
    }
}

/// Reaps held back (as a device that has not completed them yet), so the
/// sink's writes stay in flight together until it waits: every region's
/// file is still whole and durable, exactly its stream length, before its
/// region counts (each region's writes all completed before its file is
/// cut and flushed), and `regions.info` too.
#[test]
fn test_writes_held_in_flight_are_whole_and_durable() {
    let (p, s) = every_kind(3050);
    let mut keep = Keep::default();
    let _r = export(&s, &mut keep).unwrap();
    p.with_world(|w| w.hold_reaps(1 << 40));
    let mut fs = sink(&p);
    let r = export(&s, &mut fs).unwrap();
    p.with_world(|w| w.hold_reaps(0));
    assert!(r.complete);
    assert_eq!(r.regions, 5);
    for (i, (info, bytes)) in keep.regions.iter().enumerate() {
        let got = media(&p, &format!("region-{i:05}.data")).unwrap();
        assert!(got == *bytes, "region {i}'s file");
        assert_eq!(got.len() as u64, info.stream_len());
    }
    let raw = media(&p, REGIONS_INFO).unwrap();
    assert_eq!(exportinfo::decode(&raw).unwrap().header.region_count, 5);
}

/// A write failing while later ones are in flight (reaps held back, so
/// they complete after it): the export fails where the failed write began,
/// none of the later writes counted; also through a wrapper that swallows
/// it.
#[test]
fn test_a_failed_write_with_later_ones_in_flight_counts_none_after_it() {
    for swallow in [false, true] {
        let (p, s) = every_kind(3052 + u64::from(swallow));
        p.with_world(|w| {
            let n = w.writes();
            w.faults_mut().fail_write = Some(n + 2);
            w.hold_reaps(1 << 40);
        });
        let e = if swallow {
            let mut w = Wrap::new(&p, Misuse::None, 1);
            export(&s, &mut w).unwrap_err()
        } else {
            let mut fs = sink(&p);
            export(&s, &mut fs).unwrap_err()
        };
        p.with_world(|w| w.hold_reaps(0));
        assert!(
            matches!(e.error, Error::Io { op: Op::Write, .. }),
            "{:?}",
            e.error
        );
        let r = &e.report;
        assert!(!r.complete);
        assert_eq!(r.region.as_deref(), Some("pages"));
        assert_eq!(r.regions, 0);
        assert_eq!(r.bytes, r.offset);
        assert!(
            r.offset > 0 && r.offset <= 256 << 10 && r.offset % B == 0,
            "{}",
            r.offset
        );
        assert!(media(&p, REGIONS_INFO).unwrap_or_default().is_empty());
    }
}

/// A later region's first write failing: the export fails at that region's
/// offset 0 (each file's writes counted from its own start), every region
/// before it counted.
#[test]
fn test_a_later_region_s_first_write_failing_fails_it_at_its_start() {
    struct Arm {
        inner: FileSink<SimPlatform>,
        p: SimPlatform,
        index: u32,
    }
    impl ExportSink for Arm {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            self.inner.begin(header)
        }
        fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
            if self.index == 1 {
                // The next write completed: this region's first.
                self.p.with_world(|w| {
                    let n = w.writes();
                    w.faults_mut().fail_write = Some(n + 1);
                });
            }
            self.index += 1;
            self.inner.region(info)
        }
        fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            self.inner.data(chunk)
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            self.inner.end_region()
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.inner.finish()
        }
    }
    let (p, s) = every_kind(3054);
    let mut arm = Arm {
        inner: each(&p),
        p: p.clone(),
        index: 0,
    };
    let e = export(&s, &mut arm).unwrap_err();
    assert!(
        matches!(e.error, Error::Io { op: Op::Write, .. }),
        "{:?}",
        e.error
    );
    let r = &e.report;
    assert_eq!(r.region.as_deref(), Some("capped"));
    assert_eq!(r.regions, 1);
    assert_eq!(r.offset, 0);
    assert_eq!(r.bytes, 2 * SPAN + 3 * B);
}

/// The export stopped (here by a wrapper refusing a chunk) while a later
/// region's first write is still in flight (reaps held back): nothing of
/// that region counts written, though the region before it ended (each
/// file's writes counted from its own start).
#[test]
fn test_a_stop_before_a_file_s_first_write_completes_counts_none_of_it() {
    struct Stop {
        inner: FileSink<SimPlatform>,
        index: u32,
        chunks: u32,
    }
    impl ExportSink for Stop {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            self.inner.begin(header)
        }
        fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
            self.index += 1;
            self.chunks = 0;
            self.inner.region(info)
        }
        fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            // The third region (`log`): its first chunk forwarded, its
            // second refused.
            self.chunks += 1;
            if self.index == 3 && self.chunks == 2 {
                return Err(SinkError::Other(7));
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
    let (p, s) = every_kind(3056);
    let mut stop = Stop {
        inner: each(&p),
        index: 0,
        chunks: 0,
    };
    p.with_world(|w| w.hold_reaps(1 << 40));
    let e = export(&s, &mut stop).unwrap_err();
    p.with_world(|w| w.hold_reaps(0));
    let r = &e.report;
    assert_eq!(r.region.as_deref(), Some("log"), "{r:?}");
    assert_eq!(r.regions, 2);
    assert_eq!(r.offset, 0, "{r:?}");
    assert_eq!(r.bytes, 2 * SPAN + 3 * B + 4 * B);
}

/// A region whose file cannot be made durable (its directory's sync
/// failing at `end_region`, each region synced there): the export fails
/// there, the region not
/// counted, the report's offset where its writes done reached when it
/// ended. Its chunks are whole blocks, each written from its own buffer as
/// it came (D-175), so that is its whole length; with a stream lending one
/// chunk everything is staged, and its last, partial piece (written at
/// `end_region`) is not counted.
#[test]
fn test_a_region_whose_file_is_not_made_durable_counts_only_its_writes_done() {
    struct Arm {
        inner: FileSink<SimPlatform>,
        p: SimPlatform,
    }
    impl ExportSink for Arm {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            self.inner.begin(header)
        }
        fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
            self.inner.region(info)
        }
        fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            self.inner.data(chunk)
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            self.p.with_world(|w| {
                let n = w.dir_syncs();
                w.faults_mut().fail_dir_sync = Some(n + 1);
            });
            self.inner.end_region()
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.inner.finish()
        }
    }
    for (seed, depth, offset) in [(3058, None, 2 * SPAN + 3 * B), (3059, Some(1), 2 * SPAN)] {
        let (p, s) = every_kind(seed);
        let mut arm = Arm {
            inner: each(&p),
            p: p.clone(),
        };
        let mut o = ExportOptions::default();
        o.depth = depth;
        let e = s.export_with(&mut arm, o).unwrap_err();
        assert!(
            matches!(
                e.error,
                Error::Io {
                    op: Op::SyncDir,
                    ..
                }
            ),
            "{:?}",
            e.error
        );
        let r = &e.report;
        assert_eq!(r.region.as_deref(), Some("pages"));
        assert_eq!(r.regions, 0);
        // Its writes done; the file's durability (and, staged, its last
        // partial piece) not counted.
        assert_eq!(r.offset, offset, "{depth:?}: {r:?}");
        assert_eq!(r.bytes, r.offset);
        assert!(media(&p, REGIONS_INFO).unwrap_or_default().is_empty());
    }
}

/// Each sync, as `FileSink` issues it: with the default batch no region's
/// file is flushed and the directory not synced until `finish`, which
/// flushes every data file, syncs the directory, then writes, flushes and
/// syncs `regions.info`; with a batch of 1, each region's at its
/// `end_region` (D-190).
#[test]
fn test_region_files_are_synced_in_batches() {
    struct Count {
        inner: FileSink<SimPlatform>,
        p: SimPlatform,
        at_ends: Vec<(u64, u64)>,
    }
    impl Count {
        fn now(&self) -> (u64, u64) {
            self.p.with_world(|w| (w.flushes(), w.dir_syncs()))
        }
    }
    impl ExportSink for Count {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            let r = self.inner.begin(header);
            let n = self.now();
            self.at_ends.push(n);
            r
        }
        fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
            self.inner.region(info)
        }
        fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            self.inner.data(chunk)
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            let r = self.inner.end_region();
            let n = self.now();
            self.at_ends.push(n);
            r
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            let r = self.inner.finish();
            let n = self.now();
            self.at_ends.push(n);
            r
        }
    }
    for (seed, batch) in [(3101, 0), (3102, 1), (3103, 2)] {
        let (p, s) = every_kind(seed);
        let mut c = Count {
            inner: batched(&p, batch),
            p: p.clone(),
            at_ends: Vec::new(),
        };
        let r = export(&s, &mut c).unwrap();
        assert!(r.complete && r.regions == 5);
        // Flushes and directory syncs after `begin`, each region's end and
        // `finish`, as counted from `begin`.
        let (f0, d0) = c.at_ends[0];
        let got: Vec<(u64, u64)> = c.at_ends[1..]
            .iter()
            .map(|&(f, d)| (f - f0, d - d0))
            .collect();
        let want: Vec<(u64, u64)> = match batch {
            // Five data files and `regions.info`; the directory after the
            // data files, then after `regions.info`.
            0 => vec![(0, 0), (0, 0), (0, 0), (0, 0), (0, 0), (6, 2)],
            1 => vec![(1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6)],
            _ => vec![(0, 0), (2, 1), (2, 1), (4, 2), (4, 2), (6, 4)],
        };
        assert_eq!(got, want, "batch {batch}");
    }
}

/// An export that fails after some regions ended counts only those whose
/// batch was synced; the report stands at the first that was not, at its
/// whole length when the sink ended it (its writes done, not durable), and
/// its bytes are those before it and its own (D-190).
#[test]
fn test_a_failure_counts_only_the_regions_synced() {
    struct Arm {
        inner: FileSink<SimPlatform>,
        p: SimPlatform,
        index: u32,
    }
    impl ExportSink for Arm {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            self.inner.begin(header)
        }
        fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
            // The third region's (`log`'s) first write fails.
            if self.index == 2 {
                self.p.with_world(|w| {
                    let n = w.writes();
                    w.faults_mut().fail_write = Some(n + 1);
                });
            }
            self.index += 1;
            self.inner.region(info)
        }
        fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            self.inner.data(chunk)
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            self.inner.end_region()
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.inner.finish()
        }
    }
    let pages = 2 * SPAN + 3 * B;
    // (batch, regions counted, the region it stands in, offset, bytes)
    for (seed, batch, regions, region, offset, bytes) in [
        // Nothing synced: it stands at `pages`, every byte of it written.
        (3104, 0, 0, "pages", pages, pages),
        // `pages` and `capped` synced together at `capped`'s end: it
        // stands at `log`'s start.
        (3105, 2, 2, "log", 0, pages + 4 * B),
        // Each synced at its end, as with a batch of 2 here.
        (3106, 1, 2, "log", 0, pages + 4 * B),
    ] {
        let (p, s) = every_kind(seed);
        let mut arm = Arm {
            inner: batched(&p, batch),
            p: p.clone(),
            index: 0,
        };
        let e = export(&s, &mut arm).unwrap_err();
        assert!(
            matches!(e.error, Error::Io { op: Op::Write, .. }),
            "{:?}",
            e.error
        );
        let r = &e.report;
        assert_eq!(r.regions, regions, "batch {batch}: {r:?}");
        assert_eq!(r.region.as_deref(), Some(region), "batch {batch}");
        assert_eq!(r.offset, offset, "batch {batch}");
        assert_eq!(r.bytes, bytes, "batch {batch}");
        drop(arm);
        p.with_world(|w| w.crash(&store_io_sim::CrashMode::Random));
        // What it counts is durable.
        let want = [stamped(1, pages as usize), stamped(2, 4 * B as usize)];
        for (i, w) in want.iter().enumerate().take(regions) {
            assert_eq!(
                media(&p, &format!("region-{i:05}.data")).as_ref(),
                Some(w),
                "batch {batch}: region {i}"
            );
        }
    }
}

/// A failure inside a later region, after its first write completed and
/// with nothing synced yet: the report stands at the first region, at its
/// whole length (the sink ended it, its writes done), not at the later
/// region's writes (D-190).
#[test]
fn test_a_failure_past_an_unsynced_region_stands_at_its_whole_length() {
    struct Arm {
        inner: FileSink<SimPlatform>,
        p: SimPlatform,
        index: u32,
    }
    impl ExportSink for Arm {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            self.inner.begin(header)
        }
        fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
            // The second region's second write fails, its first done.
            if self.index == 1 {
                self.p.with_world(|w| {
                    let n = w.writes();
                    w.faults_mut().fail_write = Some(n + 2);
                });
            }
            self.index += 1;
            self.inner.region(info)
        }
        fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            self.inner.data(chunk)
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            self.inner.end_region()
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.inner.finish()
        }
    }
    let (p, s) = store(3108);
    let a = page(&s, "a", 2 * SPAN, 4);
    let _b = page(&s, "b", 2 * SPAN, 5);
    out_dir(&p);
    let mut arm = Arm {
        inner: sink(&p),
        p: p.clone(),
        index: 0,
    };
    let e = export(&s, &mut arm).unwrap_err();
    assert!(
        matches!(e.error, Error::Io { op: Op::Write, .. }),
        "{:?}",
        e.error
    );
    let r = &e.report;
    assert_eq!(r.regions, 0, "{r:?}");
    assert_eq!(r.region.as_deref(), Some("a"));
    assert_eq!(r.offset, a.len() as u64);
    assert_eq!(r.bytes, a.len() as u64);
}

/// The last region's file not made durable at `finish` (the directory's
/// sync failing there): the export fails, that region not counted, the
/// report standing at its whole length (its writes done), and no
/// `regions.info` (D-190).
#[test]
fn test_the_last_region_not_synced_at_finish_is_not_counted() {
    let (p, s) = store(3107);
    let data = page(&s, "only", 2 * SPAN + 5 * B, 9);
    out_dir(&p);
    p.with_world(|w| {
        let n = w.dir_syncs();
        w.faults_mut().fail_dir_sync = Some(n + 1);
    });
    let mut fs = sink(&p);
    let e = export(&s, &mut fs).unwrap_err();
    assert!(
        matches!(
            e.error,
            Error::Io {
                op: Op::SyncDir,
                ..
            }
        ),
        "{:?}",
        e.error
    );
    let r = &e.report;
    assert_eq!(r.regions, 0, "{r:?}");
    assert_eq!(r.region.as_deref(), Some("only"));
    assert_eq!(r.offset, data.len() as u64);
    assert_eq!(r.bytes, data.len() as u64);
    assert!(media(&p, REGIONS_INFO).unwrap_or_default().is_empty());
}

/// A wrapper that fails after its `FileSink` ended a region (the sink's
/// `end_region` returned `Ok`, the wrapper's own step then failing): the
/// report stands in that region at its whole length (the sink wrote it
/// whole), counting it not; with the default batch, at the first region,
/// not synced, whole (D-190).
#[test]
fn test_a_wrapper_failing_after_its_sink_ended_a_region_stands_at_its_end() {
    struct After {
        inner: FileSink<SimPlatform>,
        ends: u32,
    }
    impl ExportSink for After {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            self.inner.begin(header)
        }
        fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
            self.inner.region(info)
        }
        fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            self.inner.data(chunk)
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            self.inner.end_region()?;
            self.ends += 1;
            if self.ends == 2 {
                return Err(SinkError::Other(9));
            }
            Ok(())
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.inner.finish()
        }
    }
    for (seed, batch) in [(3109, 1), (3110, 2), (3111, 0)] {
        let (p, s) = store(seed);
        let a = page(&s, "a", 2 * SPAN, 4);
        let b = page(&s, "b", SPAN + 3 * B, 5);
        out_dir(&p);
        let mut after = After {
            inner: batched(&p, batch),
            ends: 0,
        };
        let e = export(&s, &mut after).unwrap_err();
        assert_eq!(e.sink, Some(SinkError::Other(9)), "batch {batch}");
        let r = &e.report;
        let (a, b) = (a.len() as u64, b.len() as u64);
        let want = if batch == 0 {
            (0, "a", a, a)
        } else {
            (1, "b", b, a + b)
        };
        assert_eq!(
            (r.regions, r.region.as_deref().unwrap(), r.offset, r.bytes),
            want,
            "batch {batch}: {r:?}"
        );
    }
}

/// A flush failing inside a batch (the first region's file, or the
/// second's) fails the `end_region` that filled the batch: the error is
/// the flush's, and the report stands at the batch's first region at its
/// whole length, counting none of it (D-190).
#[test]
fn test_a_flush_failing_in_a_batch_fails_the_region_that_filled_it() {
    let pages = 2 * SPAN + 3 * B;
    for (seed, nth) in [(3112, 1), (3113, 2)] {
        let (p, s) = every_kind(seed);
        p.with_world(|w| {
            let n = w.flushes();
            w.faults_mut().fail_flush = Some(n + nth);
        });
        let mut fs = batched(&p, 2);
        let e = export(&s, &mut fs).unwrap_err();
        assert!(
            matches!(
                e.error,
                Error::Io {
                    op: Op::FlushAll,
                    ..
                }
            ),
            "{nth}: {:?}",
            e.error
        );
        let r = &e.report;
        assert_eq!(r.regions, 0, "{nth}: {r:?}");
        assert_eq!(r.region.as_deref(), Some("pages"), "{nth}");
        assert_eq!((r.offset, r.bytes), (pages, pages), "{nth}");
        assert!(media(&p, REGIONS_INFO).unwrap_or_default().is_empty());
    }
}

/// Two `FileSink`s bound to one export (a wrapper keeping a second to
/// fall back to, given only `begin`): a region counts once every bound
/// reference sink ended it. The first syncs each region; the wrapper fails
/// after it ended the third: none counts, the report standing at the
/// first region's start (the second sink wrote none of it).
#[test]
fn test_a_region_counts_once_every_bound_file_sink_ended_it() {
    const OUT2: &str = "/backup2";
    struct Spare {
        a: FileSink<SimPlatform>,
        b: FileSink<SimPlatform>,
        ends: u32,
    }
    impl ExportSink for Spare {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            self.a.begin(header)?;
            self.b.begin(header)
        }
        fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
            self.a.region(info)
        }
        fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            self.a.data(chunk)
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            self.a.end_region()?;
            self.ends += 1;
            if self.ends == 3 {
                return Err(SinkError::Other(4));
            }
            Ok(())
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.a.finish()
        }
    }
    let (p, s) = every_kind(3114);
    drop(p.open_dir(Path::new(OUT2), true).unwrap());
    let mut spare = Spare {
        a: each(&p),
        b: store_io_engine::file_sink(p.clone(), Path::new(OUT2), FileSinkOptions::default())
            .unwrap(),
        ends: 0,
    };
    let e = export(&s, &mut spare).unwrap_err();
    assert_eq!(e.sink, Some(SinkError::Other(4)));
    let r = &e.report;
    assert_eq!(r.regions, 0, "{r:?}");
    assert_eq!(r.region.as_deref(), Some("pages"));
    assert_eq!((r.offset, r.bytes), (0, 0));
}

/// A batch larger than 256 is taken as 256 (each file waiting holds a
/// descriptor): 258 regions with a batch of `usize::MAX` sync at the
/// 256th region's end, then at `finish` (D-190).
#[test]
fn test_a_sync_batch_past_its_bound_is_taken_as_256() {
    let (p, s) = store(3115);
    for i in 0..258 {
        let _slot = s.provision_slot(&format!("s{i:03}")).unwrap();
    }
    out_dir(&p);
    let d0 = p.with_world(|w| w.dir_syncs());
    let mut fs = batched(&p, usize::MAX);
    let r = export(&s, &mut fs).unwrap();
    assert!(r.complete && r.regions == 258);
    // At the 256th region's end; at `finish`, after the last two data
    // files, then after `regions.info`.
    assert_eq!(p.with_world(|w| w.dir_syncs()) - d0, 3);
}

/// A store with no region: `begin` then `finish`, and a `regions.info`
/// with none.
#[test]
fn test_no_region_writes_only_the_record() {
    let (p, s) = store(3001);
    out_dir(&p);
    let mut fs = sink(&p);
    let r = export(&s, &mut fs).unwrap();
    assert!(r.complete && r.regions == 0);
    let raw = media(&p, REGIONS_INFO).unwrap();
    assert_eq!(exportinfo::decode(&raw).unwrap().regions().count(), 0);
    assert!(media(&p, "region-00000.data").is_none());
}

/// The directory must exist and be empty: the sink never creates one.
#[test]
fn test_the_directory_must_exist_and_be_empty() {
    let p = SimPlatform::new(SimConfig::volatile(3002));
    let e = store_io_engine::file_sink(p.clone(), Path::new(OUT), FileSinkOptions::default())
        .unwrap_err();
    assert!(matches!(e, Error::NotFound { .. }), "{e:?}");
    out_dir(&p);
    let d = p.open_dir(Path::new(OUT), false).unwrap();
    let _f = p
        .create_file(&d, &store_io_platform::FileName::new("x").unwrap())
        .unwrap();
    let e = store_io_engine::file_sink(p.clone(), Path::new(OUT), FileSinkOptions::default())
        .unwrap_err();
    assert_eq!(cause(&e), Some(NotWrittenCause::InvalidOptions));
}

/// Each misuse is refused at the call that misuses it, the refusal
/// sticky (so `finish` never writes `regions.info`), and the export is not
/// complete although the wrapper swallowed every error: the call knows its
/// sink failed. With each region synced at its end, and with the default
/// batch (D-190: a region ended before the misuse, not yet synced, is not
/// counted, and the report stands in it, at its whole length).
#[test]
fn test_each_misuse_is_refused_and_the_export_is_not_complete() {
    for batch in [1, 0] {
        // Each misuse, the call first refused, and where the report says the
        // export stopped: the regions ended before it and the region it was in
        // (none at `begin` or at `finish`).
        for (n, (m, at, ended, inside)) in [
            (Misuse::BeginTwice, "begin", 0, None),
            // The first region's `end_region` never reached the sink: it never
            // ended it, so the report stands in it, at the sink's writes done.
            (Misuse::SkipFirstEnd, "region", 0, Some("pages")),
            (Misuse::DropFirstChunk, "data", 0, Some("pages")),
            (Misuse::EndEarly, "end_region", 0, Some("pages")),
            // The second region never reached the sink: only the first counts
            // (the sink ended no region after a gap); the report stands at the
            // second's start, nothing past it.
            (Misuse::SkipSecondRegion, "finish", 1, Some("capped")),
            (Misuse::FinishTwice, "finish", 5, None),
            (Misuse::BadInfo, "region", 0, Some("pages")),
            (Misuse::SmallTotal, "region", 0, Some("pages")),
            (Misuse::SameName, "region", 1, Some("capped")),
            (Misuse::FewerCount, "region", 1, Some("capped")),
            (Misuse::BadBlock, "begin", 0, None),
            (Misuse::HugeCount, "begin", 0, None),
        ]
        .into_iter()
        .enumerate()
        {
            let (p, s) = every_kind(3010 + n as u64);
            let mut w = Wrap::new(&p, m, batch);
            let e = export(&s, &mut w).unwrap_err();
            // The first region, ended but not synced (the default batch).
            let unsynced = batch == 0 && ended == 1;
            let (ended, inside) = if unsynced {
                (0, Some("pages"))
            } else {
                (ended, inside)
            };
            assert!(!e.report.complete, "{m:?}");
            assert_eq!(e.report.regions, ended, "{m:?} {batch}");
            assert_eq!(e.report.region.as_deref(), inside, "{m:?} {batch}");
            // Where it stands in that region: its writes done (the whole first
            // region when its end never came: its chunks are whole blocks,
            // each written from its own buffer as it came, D-175; or when it
            // ended, not synced), none otherwise.
            let offset = if m == Misuse::SkipFirstEnd || unsynced {
                2 * SPAN + 3 * B
            } else {
                0
            };
            assert_eq!(e.report.offset, offset, "{m:?} {batch}");
            if ended < 5 {
                // The bytes of the regions before it, and its own written.
                let before = if ended == 1 { 2 * SPAN + 3 * B } else { 0 };
                assert_eq!(e.report.bytes, before + offset, "{m:?} {batch}");
            }
            assert_eq!(
                cause(&e.error),
                Some(NotWrittenCause::InvalidOptions),
                "{m:?}"
            );
            assert_eq!(
                w.errors.first().map(|x| x.0),
                Some(at),
                "{m:?}: {:?}",
                w.errors
            );
            assert!(
                w.errors.iter().all(|x| x.1 == SinkError::Refused),
                "{m:?}: {:?}",
                w.errors
            );
            // Never restorable, except a second `finish` after a first that
            // wrote it (the export is still refused).
            let info = media(&p, REGIONS_INFO).unwrap_or_default();
            if m == Misuse::FinishTwice {
                assert!(exportinfo::decode(&info).is_ok());
            } else {
                assert!(info.is_empty(), "{m:?}: regions.info written");
            }
        }
    }
}

/// A sink the wrapper never finishes (it dropped it, or fell back to
/// another) leaves the export incomplete, with no error of the sink's.
#[test]
fn test_a_sink_never_finished_leaves_the_export_incomplete() {
    for batch in [1, 0] {
        let (p, s) = every_kind(3025);
        let mut w = Wrap::new(&p, Misuse::NoFinish, batch);
        let e = export(&s, &mut w).unwrap_err();
        assert!(!e.report.complete && w.errors.is_empty());
        assert_eq!(cause(&e.error), Some(NotWrittenCause::Interrupted));
        assert!(media(&p, REGIONS_INFO).unwrap_or_default().is_empty());
    }
}

/// A short write fails the export: never a file shorter than it says.
#[test]
fn test_a_short_write_fails_the_export() {
    let (p, s) = every_kind(3026);
    p.with_world(|w| {
        let n = w.writes();
        w.faults_mut().short_write = Some(n + 1);
    });
    let mut fs = sink(&p);
    let e = export(&s, &mut fs).unwrap_err();
    assert!(!e.report.complete);
    assert_eq!(e.report.region.as_deref(), Some("pages"));
    assert!(media(&p, REGIONS_INFO).unwrap_or_default().is_empty());
}

/// The export fails at a sink write's failure, the report clamped to the
/// region and offset where that write began, also through a wrapper that
/// swallowed it; `regions.info` is never written.
#[test]
fn test_a_failed_write_fails_the_export_where_it_began() {
    for swallow in [false, true] {
        let (p, s) = every_kind(3020 + u64::from(swallow));
        // The sink's second write: region 0's second piece.
        p.with_world(|w| {
            let n = w.writes();
            w.faults_mut().fail_write = Some(n + 2);
        });
        let e = if swallow {
            let mut w = Wrap::new(&p, Misuse::None, 1);
            let e = export(&s, &mut w).unwrap_err();
            assert!(matches!(w.errors.first(), Some((_, SinkError::Io(_)))));
            e
        } else {
            let mut fs = sink(&p);
            let e = export(&s, &mut fs).unwrap_err();
            assert!(matches!(e.sink, Some(SinkError::Io(_))));
            e
        };
        assert!(
            matches!(e.error, Error::Io { op: Op::Write, .. }),
            "{:?}",
            e.error
        );
        let r = &e.report;
        assert!(!r.complete);
        assert_eq!(r.region.as_deref(), Some("pages"));
        assert_eq!(r.regions, 0);
        // Nothing past the failed write's start counted: the second
        // write begins one piece in (the sink's piece, at most 256 KiB),
        // whatever writes after it completed while it was in flight.
        assert_eq!(r.bytes, r.offset);
        assert!(
            r.offset > 0 && r.offset <= 256 << 10 && r.offset % B == 0,
            "{}",
            r.offset
        );
        assert!(media(&p, REGIONS_INFO).unwrap_or_default().is_empty());
    }
}

/// Each region's data file is allocated to its padded length before any
/// of its bytes are written (D-171: a write that extends a file is
/// serialised by the file system), then cut to its stream length at its
/// end.
#[test]
fn test_each_data_file_is_allocated_before_its_writes() {
    struct Peek {
        inner: FileSink<SimPlatform>,
        p: SimPlatform,
        index: u32,
        /// Each data file's size once `region` returned, and its stream
        /// length.
        seen: Vec<(u64, u64)>,
    }
    impl ExportSink for Peek {
        fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
            self.inner.begin(header)
        }
        fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
            self.inner.region(info)?;
            let d = self.p.open_dir(Path::new(OUT), false).unwrap();
            let name = store_io_platform::FileName::new(&format!("region-{:05}.data", self.index))
                .unwrap();
            let f = self
                .p
                .open_file(&d, &name, store_io_platform::FileMode::ReadOnly)
                .unwrap();
            self.seen
                .push((self.p.size(&f).unwrap(), info.stream_len()));
            self.index += 1;
            Ok(())
        }
        fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
            self.inner.data(chunk)
        }
        fn end_region(&mut self) -> Result<(), SinkError> {
            self.inner.end_region()
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.inner.finish()
        }
    }
    let (p, s) = every_kind(3040);
    let mut peek = Peek {
        inner: sink(&p),
        p: p.clone(),
        index: 0,
        seen: Vec::new(),
    };
    let r = export(&s, &mut peek).unwrap();
    assert!(r.complete);
    assert_eq!(peek.seen.len(), r.regions);
    for (i, &(size, len)) in peek.seen.iter().enumerate() {
        assert_eq!(size, len.div_ceil(B) * B, "region {i}");
        let file = media(&p, &format!("region-{i:05}.data")).unwrap_or_default();
        assert_eq!(file.len() as u64, len, "region {i}");
    }
}

/// Too little free space for the header's total: refused at `begin`
/// (`NoSpace`), nothing written. Room for all its bytes but one: an export
/// that did not ask would take some before it ran out.
#[test]
fn test_too_little_space_is_refused_at_begin() {
    let (p, s) = every_kind(3030);
    let total = export(&s, &mut sink(&p)).unwrap().bytes;
    let (p, s) = every_kind(3030);
    let used = p.with_world(|w| w.allocated_bytes());
    p.with_world(|w| w.faults_mut().capacity = Some(used + total - 1));
    let mut fs = sink(&p);
    let e = export(&s, &mut fs).unwrap_err();
    assert!(
        matches!(
            e.error,
            Error::NoSpace {
                tag: ReserveTag::Caller(0),
                ..
            }
        ),
        "{:?}",
        e.error
    );
    assert!(!e.report.complete && e.report.regions == 0);
    assert_eq!(e.report.bytes, 0, "bytes taken before the refusal");
    assert!(media(&p, "region-00000.data").is_none());
}

/// With commits held active (the group paced), an export through a sink
/// on the store's own device completes: the sink's writes and the stream's
/// reads are one call, and each wait collects the other's pieces first.
#[test]
fn test_a_paced_export_through_the_sink_completes() {
    let (p, s) = every_kind(3040);
    let hold = s.commit_hold();
    let mut o = ExportOptions::default();
    o.depth = Some(4);
    let mut fs = sink(&p);
    let r = s.export_with(&mut fs, o).unwrap();
    assert!(r.complete && r.regions == 5);
    drop(hold);
    let raw = media(&p, REGIONS_INFO).unwrap();
    assert_eq!(exportinfo::decode(&raw).unwrap().regions().count(), 5);
}

/// The export thread and its collect-retries counted (row 39).
static RETRIES: std::sync::Mutex<(Option<std::thread::ThreadId>, u64)> =
    std::sync::Mutex::new((None, 0));

fn count_retries(step: store_io_engine::test_hook::Step) {
    if step == store_io_engine::test_hook::Step::CollectRetry {
        let mut g = RETRIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.0 == Some(std::thread::current().id()) {
            g.1 += 1;
        }
    }
}

/// A wrapper taking a commit hold on `on` at the second region's first
/// chunk, everything forwarded to its `FileSink`.
struct HoldAtSecond {
    inner: FileSink<SimPlatform>,
    on: Store<SimPlatform>,
    regions: usize,
    chunks: usize,
    hold: Option<store_io_engine::CommitHold>,
}

impl ExportSink for HoldAtSecond {
    fn begin(&mut self, header: &ExportHeader) -> Result<(), SinkError> {
        self.inner.begin(header)
    }

    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {
        self.regions += 1;
        self.chunks = 0;
        self.inner.region(info)
    }

    fn data(&mut self, chunk: Chunk) -> Result<(), SinkError> {
        self.chunks += 1;
        if self.regions == 2 && self.chunks == 1 {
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

/// The sink's writes and the stream's reads held in flight (reaps held
/// back), a commit hold taken at the second region's first chunk (row
/// 39), the call unpaced or already paced before it: the export
/// completes with every file exact. Unpaced, with the device's cap
/// `background_unpaced` 4, the stream's admission is refused while the
/// sink's writes fill it and collects them one at a time (a
/// collect-retry, which only an unpaced refusal takes).
#[test]
fn test_a_hold_taken_mid_export_with_writes_in_flight_completes() {
    for paced in [false, true] {
        let mut o = opts();
        o.background_unpaced = 4;
        let (p, s) = every_kind_with(3041, o);
        let mut keep = Keep::default();
        let _r = export(&s, &mut keep).unwrap();
        if !paced {
            p.with_world(|w| w.advance_clock_ns(10_000_000_000));
        }
        assert_eq!(s.qos().active, paced);
        let mut w = HoldAtSecond {
            inner: sink(&p),
            on: s.clone(),
            regions: 0,
            chunks: 0,
            hold: None,
        };
        let mut eo = ExportOptions::default();
        eo.depth = Some(8);
        *RETRIES.lock().unwrap() = (Some(std::thread::current().id()), 0);
        store_io_engine::test_hook::install(Some(count_retries));
        p.with_world(|w| w.hold_reaps(1 << 40));
        let r = s.export_with(&mut w, eo);
        p.with_world(|w| w.hold_reaps(0));
        store_io_engine::test_hook::install(None);
        let retries = std::mem::take(&mut *RETRIES.lock().unwrap()).1;
        let r = r.unwrap();
        assert!(r.complete && r.regions == 5, "paced {paced}");
        assert!(w.hold.is_some(), "the hold was never taken");
        if !paced {
            assert!(retries >= 1, "no admission was refused and collected");
        }
        drop(w);
        for (i, (info, bytes)) in keep.regions.iter().enumerate() {
            let got = media(&p, &format!("region-{i:05}.data")).unwrap();
            assert!(got == *bytes, "paced {paced}: region {i}'s file");
            assert_eq!(got.len() as u64, info.stream_len());
        }
        let raw = media(&p, REGIONS_INFO).unwrap();
        assert_eq!(exportinfo::decode(&raw).unwrap().regions().count(), 5);
    }
}

/// The power cut at every step of an export through the sink (each write,
/// size change, flush and directory sync), then a crash that keeps, drops
/// or tears what was not flushed: every region the export counted as ended
/// is there, whole and exact, and whenever `regions.info` decodes, every
/// region is. A backup that says it holds a region holds it. With the
/// default sync batch (every file synced at `finish`) and with batches of
/// 2 (synced between regions too, D-190).
#[test]
fn test_a_power_cut_at_any_step_leaves_no_false_backup() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use store_io_sim::CrashMode;

    // Built once (the source store, closed); each run on a fork of it,
    // the store reopened with its append region resumed at its durable
    // length, so it exports what the store that made it did.
    let (base, want, durable) = {
        let (p, s) = every_kind(3050);
        let mut keep = Keep::default();
        let _r = export(&s, &mut keep).unwrap();
        let durable = s.append_region("log").unwrap().durable_through().unwrap();
        drop(s);
        let want: Vec<Vec<u8>> = keep.regions.into_iter().map(|(_, b)| b).collect();
        (p, want, durable)
    };
    // `cut`: the cut the fixture is for (`None`: the step count's), named
    // by a failure here.
    let fixture = |cut: Option<u64>| {
        let p = base.fork();
        let s = Store::open(p.clone(), Path::new(DIR), opts())
            .unwrap_or_else(|e| panic!("cut {cut:?}: reopen the source: {e:?}"));
        let _at = s
            .append_region("log")
            .and_then(|r| r.resume_at(durable))
            .unwrap_or_else(|e| panic!("cut {cut:?}: resume the log: {e:?}"));
        (p, s)
    };
    let probe = |p: &SimPlatform, cut: u64| {
        let steps = Arc::new(AtomicU64::new(0));
        let n = Arc::clone(&steps);
        p.with_world(|w| {
            w.set_step_probe(Some(Arc::new(move || {
                n.fetch_add(1, Ordering::Relaxed) >= cut
            })))
        });
        steps
    };
    for batch in [0, 2] {
        // The steps of a whole export.
        let all = {
            let (p, s) = fixture(None);
            let steps = probe(&p, u64::MAX);
            let mut fs = batched(&p, batch);
            let _r = export(&s, &mut fs).unwrap();
            steps.load(Ordering::Relaxed)
        };
        assert!(all > 10, "{all} steps");
        each_cut(all, |cut| {
            let (p, s) = fixture(Some(cut));
            let _steps = probe(&p, cut);
            let mut fs = batched(&p, batch);
            let ended = match export(&s, &mut fs) {
                Ok(r) => r.regions,
                Err(e) => e.report.regions,
            };
            drop(fs);
            p.with_world(|w| {
                w.set_step_probe(None);
                w.crash(&CrashMode::Random);
            });
            let whole =
                |i: usize| media(&p, &format!("region-{i:05}.data")).as_ref() == Some(&want[i]);
            for i in 0..ended {
                assert!(whole(i), "cut {cut}: region {i} counted ended, not durable");
            }
            if let Some(info) = media(&p, REGIONS_INFO) {
                if exportinfo::decode(&info).is_ok() {
                    for i in 0..want.len() {
                        assert!(
                            whole(i),
                            "cut {cut}: regions.info decodes, region {i} not whole"
                        );
                    }
                }
            }
        });
    }
}

/// Runs `f` for every cut in `0..=all`, each exactly once, spread over up
/// to four threads (each cut on a world of its own: a fork). A cut's
/// failure fails the test with that cut's message.
fn each_cut(all: u64, f: impl Fn(u64) + Sync) {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4)) as u64;
    std::thread::scope(|scope| {
        for first in 0..threads {
            let f = &f;
            let _worker = scope.spawn(move || {
                let mut cut = first;
                while cut <= all {
                    f(cut);
                    cut += threads;
                }
            });
        }
    });
}

/// Each data file's span CRCs in `regions.info` against the file's own
/// bytes (each 1 MiB span's CRC-32C, taken here), and its length against
/// its record's.
fn spans_match_the_files(p: &SimPlatform) {
    let raw = media(p, REGIONS_INFO).unwrap();
    let x = exportinfo::decode(&raw).unwrap();
    for (i, (rec, spans)) in x.regions().enumerate() {
        let got = media(p, &format!("region-{i:05}.data")).unwrap();
        assert_eq!(got.len() as u64, rec.stream_len, "region {i}'s length");
        let want: Vec<u32> = got.chunks(SPAN as usize).map(crc32c).collect();
        assert_eq!(spans.len(), want.len(), "region {i}'s spans");
        for (k, c) in want.iter().enumerate() {
            assert_eq!(spans.get(k), Some(*c), "region {i} span {k}");
        }
    }
}

/// The spans are the same whoever takes each write's CRC (D-180): the
/// queue's worker (the simulator applies the digest at completion), or the
/// sink from the returned buffer when the queue reports none. The two
/// `regions.info` are byte for byte the same, and match the files.
#[test]
fn test_spans_are_the_same_whoever_takes_the_crc() {
    let mut infos = Vec::new();
    for digests in [true, false] {
        let (p, s) = every_kind(3200);
        p.with_world(|w| w.set_digests(digests));
        let mut fs = sink(&p);
        let r = export(&s, &mut fs).unwrap();
        assert!(r.complete);
        drop(fs);
        let taken = p.with_world(|w| w.digests());
        if digests {
            assert!(taken > 0, "the writes from chunks' own buffers digested");
        } else {
            assert_eq!(taken, 0);
        }
        spans_match_the_files(&p);
        infos.push(media(&p, REGIONS_INFO).unwrap());
    }
    assert!(infos[0] == infos[1], "the same record either way");
}

/// The store's file system said to be NTFS from now on.
fn on_ntfs(p: &SimPlatform) {
    let dir = p.open_dir(Path::new(DIR), false).unwrap();
    let name = FileName::new(CONTAINER).unwrap();
    let f = p.open_file(&dir, &name, FileMode::ReadOnly).unwrap();
    let mut ev = p.probe(&dir, &f).unwrap();
    ev.fs.kind = FsKind::Ntfs;
    p.with_world(|w| w.set_evidence(Some(ev)));
}

/// Random shapes (D-180): region lengths that are and are not whole blocks
/// or spans, the source's pieces and the sink's (up to 4 MiB asked, capped
/// at a span), completions in any order, reaps held so writes stay in
/// flight together, digests on or off: every span matches its file.
#[test]
fn test_spans_match_the_files_over_random_shapes() {
    random_shapes(false);
}

/// The same shapes on NTFS with commits quiet, the sink's writes gathered
/// (D-211).
#[test]
fn test_spans_match_the_files_over_random_shapes_gathered() {
    random_shapes(true);
}

fn random_shapes(gathered: bool) {
    let mut x: u64 = 0x5EED_D179;
    let mut next = move |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    for seed in 0..24u64 {
        let mut cfg = SimConfig::volatile(3300 + seed);
        cfg.reorder = next(2) == 0;
        let p = SimPlatform::new(cfg);
        let mut o = opts();
        o.max_io = [1usize << 12, 1 << 14, 1 << 17, 1 << 18][next(4) as usize];
        // Pieces that are not powers of two too (12 and 192 KiB): from
        // offset 0 their writes cross a span's end.
        o.background_io = [4096u32, 12 << 10, 64 << 10, 192 << 10, 256 << 10][next(5) as usize];
        let s = Store::create(p.clone(), Path::new(DIR), o).unwrap();
        let pages = (1 + next(3 * SPAN / B)) * B;
        let _p = page(&s, "pages", pages, seed);
        let log = s.provision_append_region("log", 4 * SPAN).unwrap();
        let n = 1 + next(3 * SPAN - 1) as usize;
        let t = log.append(&stamped(seed + 1, n)).unwrap();
        let _d = log.sync_through(&t).unwrap();
        let _d = s
            .provision_slot("slot")
            .unwrap()
            .commit(&stamped(seed + 2, 1 + next(3000) as usize))
            .unwrap();
        out_dir(&p);
        if gathered {
            on_ntfs(&p);
            p.with_world(|w| w.advance_clock_ns(6_000_000_000));
        }
        p.with_world(|w| {
            w.set_digests(next(4) != 0);
            w.hold_reaps(next(64));
        });
        let mut so = FileSinkOptions::default();
        so.store.max_io = 8 << 20;
        so.store.background_io = [4096u32, 64 << 10, 1 << 20, 4 << 20][next(4) as usize];
        let mut fs = store_io_engine::file_sink(p.clone(), Path::new(OUT), so).unwrap();
        let r = export(&s, &mut fs).unwrap();
        assert!(r.complete, "seed {seed}");
        drop(fs);
        spans_match_the_files(&p);
    }
}
