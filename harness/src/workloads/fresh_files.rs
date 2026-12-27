//! What NTFS gives a program that writes new files (0.8's question before
//! any code: G21's Windows figure is 8% of its baseline, and an export
//! writes only new files). Not a gate: it says how much of G21's 80% is
//! there to be had, and by what.
//!
//! Every shape moves [`Size::total`] bytes in pieces of [`Size::piece`], direct, and is
//! timed from its first file's creation to its last file's full flush, in
//! rounds: each round runs every shape once, starting one shape further on
//! than the round before, every second round backwards, so that a drive
//! whose speed drifts moves all of a round together. Judged on the rounds'
//! ratios to G21's baseline in the same round (fio reading one file and
//! writing another, the lower side).
//!
//! `SetFileValidData` is not called: it needs `SE_MANAGE_VOLUME_NAME`
//! (administrators, by default) and lets a reader see whatever the disk
//! held before. The `overwrite` shape writes a file whose every byte was
//! written before, so whose valid data length is already at its end: about
//! what a fresh file could gain from that call at most.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

use store_io_engine::{ExportOptions, FileSinkOptions};

use super::paired::median;
use super::{Ctx, remove, sioerr};
use crate::aligned::AlignedBuf;
use crate::fio;
use crate::json::Json;
use crate::raw::RawFile;
use crate::report::{Point, Section, System, Table, Verify};
use crate::sio::{self, SioStore};

/// How much a run moves.
#[derive(Debug, Clone, Copy)]
struct Size {
    /// Bytes each shape moves.
    total: u64,
    /// Bytes per write: what the sink gathers to on NTFS, and fio's.
    piece: u64,
    /// Rounds.
    rounds: usize,
}

/// The measurement.
const FULL: Size = Size {
    total: 256 << 20,
    piece: 1 << 20,
    rounds: 10,
};
/// `--dry`: every shape, its files and its check once, about 20 MiB written
/// in all, and no figures.
const DRY: Size = Size {
    total: 1 << 20,
    piece: 64 << 10,
    rounds: 1,
};
/// Buffers between a copy's reader and its writer, per file.
const AHEAD: usize = 8;
/// No round starts that would, at the longest round's length, end after
/// this: a run stays under ten minutes.
const BUDGET: Duration = Duration::from_secs(540);

/// How a new file is made ready before its writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ready {
    /// Not at all: every write extends it.
    Plain,
    /// Its length set.
    Sized,
    /// Its clusters allocated, then its length set (what the sink does).
    Allocated,
}

/// One shape of the round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// G21's baseline: fio reading one file and writing another at once.
    FioTogether,
    /// fio writing one new file.
    FioFresh,
    /// `Store::export` of one region to a `FileSink`: one data file (0), or
    /// striped over this many lanes.
    Sink(usize),
    /// This many new files at once, a thread each, one write in flight each.
    Fresh(usize, Ready),
    /// The same, their bytes read from another file at the same time.
    Copy(usize),
    /// One file whose bytes were all written before, eight writes in flight.
    Overwrite,
}

const SHAPES: [Shape; 18] = [
    Shape::FioTogether,
    Shape::FioFresh,
    Shape::Sink(0),
    Shape::Sink(2),
    Shape::Sink(4),
    Shape::Sink(8),
    Shape::Sink(16),
    Shape::Fresh(1, Ready::Plain),
    Shape::Fresh(1, Ready::Sized),
    Shape::Fresh(1, Ready::Allocated),
    Shape::Fresh(2, Ready::Allocated),
    Shape::Fresh(4, Ready::Allocated),
    Shape::Fresh(8, Ready::Allocated),
    Shape::Copy(1),
    Shape::Copy(2),
    Shape::Copy(4),
    Shape::Copy(8),
    Shape::Overwrite,
];

impl Shape {
    fn system(self) -> System {
        if matches!(self, Self::Sink(_)) {
            System::StoreIo
        } else {
            System::Raw
        }
    }

    fn name(self) -> String {
        match self {
            Self::FioTogether => {
                "fio reading one file, writing another (lower side: G21's baseline)".to_owned()
            }
            Self::FioFresh => "fio writing 1 new file, QD8".to_owned(),
            Self::Sink(0) => "Store::export of 1 region to FileSink (1 new file)".to_owned(),
            Self::Sink(n) => format!("Store::export of 1 region to FileSink, {n} lanes"),
            Self::Fresh(n, r) => format!(
                "{n} new file(s) at once, {}",
                match r {
                    Ready::Plain => "nothing prepared",
                    Ready::Sized => "length set",
                    Ready::Allocated => "allocated and length set",
                }
            ),
            Self::Copy(n) => format!("copy of 1 file into {n} new file(s) at once"),
            Self::Overwrite => "1 file written before, overwritten, QD8".to_owned(),
        }
    }
}

/// The shapes of round `i`, in order: every shape once.
fn order(i: usize) -> Vec<Shape> {
    let n = SHAPES.len();
    let mut v: Vec<Shape> = (0..n).map(|k| SHAPES[(i + k) % n]).collect();
    if i % 2 == 1 {
        v.reverse();
    }
    v
}

/// The first 16 bytes of piece `at` of file `file` in a run marked `run`.
fn mark(buf: &mut [u8], run: u64, file: usize, at: u64) {
    buf[..8].copy_from_slice(&((run << 8) | file as u64).to_le_bytes());
    buf[8..16].copy_from_slice(&at.to_le_bytes());
}

fn text(what: &str, e: &std::io::Error) -> String {
    format!("{what}: {e}")
}

/// A new file, ready as `r` says, for `len` bytes.
fn new_file(path: &Path, len: u64, r: Ready) -> Result<RawFile, String> {
    std::fs::File::create_new(path).map_err(|e| text("create", &e))?;
    let f = RawFile::open(path).map_err(|e| text("open", &e))?;
    match r {
        Ready::Plain => Ok(()),
        Ready::Sized => f.set_len(len),
        Ready::Allocated => f.allocate(len).and_then(|()| f.set_len(len)),
    }
    .map_err(|e| text("prepare", &e))?;
    Ok(f)
}

/// Runs `one(file index)` on a thread each, `n` of them; the first error.
fn at_once(n: usize, one: impl Fn(usize) -> Result<(), String> + Sync) -> Result<(), String> {
    std::thread::scope(|s| {
        let all: Vec<_> = (0..n)
            .map(|k| {
                s.spawn({
                    let one = &one;
                    move || one(k)
                })
            })
            .collect();
        let mut first = Ok(());
        for h in all {
            let r = h
                .join()
                .unwrap_or_else(|_| Err("a writer panicked".to_owned()));
            if first.is_ok() {
                first = r;
            }
        }
        first
    })
}

/// Writes `n` new files in `dir` at once, [`Size::total`] bytes together, each
/// flushed at its end; from `source` when given (a reader thread per file,
/// [`AHEAD`] pieces ahead), else marked buffers.
fn write_new(
    z: Size,
    dir: &Path,
    n: usize,
    r: Ready,
    run: u64,
    source: Option<&Path>,
) -> Result<(), String> {
    let len = z.total / n as u64;
    at_once(n, |k| {
        let f = new_file(&dir.join(k.to_string()), len, r)?;
        let base = k as u64 * len;
        let Some(from) = source else {
            let mut b = AlignedBuf::zeroed(z.piece as usize);
            b.as_mut_slice().fill(0xA5);
            for at in (0..len).step_by(z.piece as usize) {
                mark(b.as_mut_slice(), run, k, at);
                f.write_at(b.as_slice(), at)
                    .map_err(|e| text("write", &e))?;
            }
            return f.flush_all().map_err(|e| text("flush", &e));
        };
        let (full, filled) = sync_channel::<(u64, AlignedBuf)>(AHEAD);
        let (back, empty) = sync_channel::<AlignedBuf>(AHEAD);
        for _ in 0..AHEAD {
            back.send(AlignedBuf::zeroed(z.piece as usize))
                .map_err(|e| e.to_string())?;
        }
        std::thread::scope(|s| {
            let reader = s.spawn(move || -> Result<(), String> {
                let src = RawFile::open(from).map_err(|e| text("open source", &e))?;
                for at in (0..len).step_by(z.piece as usize) {
                    // The writer gone (it failed): its error is the one told.
                    let Ok(mut b) = empty.recv() else {
                        return Ok(());
                    };
                    let got = src
                        .read_at(b.as_mut_slice(), base + at)
                        .map_err(|e| text("read", &e))?;
                    if got != z.piece as usize {
                        return Err(format!("a read of {got} bytes"));
                    }
                    if full.send((at, b)).is_err() {
                        return Ok(());
                    }
                }
                Ok(())
            });
            let mut wrote = 0;
            let w = (|| {
                for (at, b) in filled {
                    f.write_at(b.as_slice(), at)
                        .map_err(|e| text("write", &e))?;
                    wrote += z.piece;
                    let _reader_done = back.send(b);
                }
                f.flush_all().map_err(|e| text("flush", &e))
            })();
            drop(back);
            reader
                .join()
                .map_err(|_| "a reader panicked".to_owned())??;
            w?;
            if wrote == len {
                Ok(())
            } else {
                Err(format!("{wrote} of {len} bytes copied"))
            }
        })
    })
}

/// Overwrites `file` ([`Size::total`] bytes, written before) with eight writes in
/// flight: eight threads, a handle each, taking the next piece.
fn overwrite(z: Size, file: &Path, run: u64) -> Result<(), String> {
    let next = AtomicU64::new(0);
    at_once(8, |_| {
        let f = RawFile::open(file).map_err(|e| text("open", &e))?;
        let mut b = AlignedBuf::zeroed(z.piece as usize);
        b.as_mut_slice().fill(0x5A);
        loop {
            let at = next.fetch_add(z.piece, Ordering::Relaxed);
            if at >= z.total {
                return Ok(());
            }
            mark(b.as_mut_slice(), run, 0, at);
            f.write_at(b.as_slice(), at)
                .map_err(|e| text("write", &e))?;
        }
    })?;
    RawFile::open(file)
        .and_then(|f| f.flush_all())
        .map_err(|e| text("flush", &e))
}

/// Reads every piece's mark back: `mark_of(k)` is the run and file a piece
/// of file `k` was marked with, and where in that file.
fn check(z: Size, paths: &[PathBuf], want: impl Fn(usize, u64) -> [u8; 16]) -> Result<(), String> {
    let len = z.total / paths.len() as u64;
    let mut b = AlignedBuf::zeroed(4096);
    for (k, p) in paths.iter().enumerate() {
        let size = std::fs::metadata(p).map_err(|e| text("size", &e))?.len();
        if size != len {
            return Err(format!("{}: {size} bytes, not {len}", p.display()));
        }
        let f = RawFile::open(p).map_err(|e| text("open", &e))?;
        for at in (0..len).step_by(z.piece as usize) {
            let _n = f
                .read_at(b.as_mut_slice(), at)
                .map_err(|e| text("read", &e))?;
            if b.as_slice()[..16] != want(k, at) {
                return Err(format!("{} holds other bytes at {at}", p.display()));
            }
        }
    }
    Ok(())
}

fn marked(run: u64, file: usize, at: u64) -> [u8; 16] {
    let mut m = [0; 16];
    mark(&mut m, run, file, at);
    m
}

/// What the rounds share.
struct Files {
    /// Read by fio and by the copies: marked as run 0, file 0.
    source: PathBuf,
    /// Written by fio beside its reader.
    fio_out: PathBuf,
    /// Overwritten.
    old: PathBuf,
}

/// One shape once: MB/s (10^6 bytes), its files checked and removed after.
fn once(
    z: Size,
    ctx: &Ctx,
    store: &SioStore,
    files: &Files,
    shape: Shape,
    run: u64,
) -> Result<f64, String> {
    let (ioengine, bs) = (
        format!("--ioengine={}", fio::engine()),
        format!("--bs={}", z.piece),
    );
    let mut args = vec![ioengine.as_str(), bs.as_str(), "--iodepth=8"];
    if ctx.dry && shape == Shape::FioTogether {
        // Each side its file once, not for a time.
        args.extend(["--time_based=0", "--runtime=0", "--ramp_time=0"]);
    }
    let rate = |secs: f64| z.total as f64 / secs.max(1e-9) / 1e6;
    let dir = ctx.path("fresh");
    match shape {
        Shape::FioTogether => {
            return fio::read_write_together(
                &files.source,
                &files.fio_out,
                z.total,
                &args,
                ctx.secs,
                ctx.warmup,
            )
            .map(|(r, w)| r.bytes_per_s.min(w.bytes_per_s) / 1e6);
        }
        Shape::FioFresh => return fio::write_fresh(&dir, z.total, &args).map(|b| b / 1e6),
        Shape::Overwrite => {
            let t = Instant::now();
            overwrite(z, &files.old, run)?;
            let r = rate(t.elapsed().as_secs_f64());
            check(z, std::slice::from_ref(&files.old), |_, at| {
                marked(run, 0, at)
            })?;
            return Ok(r);
        }
        Shape::Sink(_) | Shape::Fresh(..) | Shape::Copy(_) => {}
    }
    std::fs::create_dir(&dir).map_err(|e| text("make a directory", &e))?;
    let t = Instant::now();
    let done = match shape {
        Shape::Fresh(n, r) => write_new(z, &dir, n, r, run, None),
        Shape::Copy(n) => write_new(z, &dir, n, Ready::Allocated, run, Some(&files.source)),
        Shape::Sink(lanes) => export(z, ctx, store, &dir, lanes),
        _ => Err("not a shape that makes a directory".to_owned()),
    };
    let r = rate(t.elapsed().as_secs_f64());
    let checked = done.and_then(|()| match shape {
        Shape::Fresh(n, _) => check(z, &paths(&dir, n), |k, at| marked(run, k, at)),
        Shape::Copy(n) => check(z, &paths(&dir, n), |k, at| {
            marked(0, 0, k as u64 * (z.total / n as u64) + at)
        }),
        Shape::Sink(n) if n > 0 => check_lanes(z, &dir, n),
        _ => check(z, &[dir.join("region-00000.data")], |_, at| {
            marked(0, 0, at)
        }),
    });
    let gone = remove(&dir);
    checked?;
    gone.map_or(Ok(r), Err)
}

fn paths(dir: &Path, n: usize) -> Vec<PathBuf> {
    (0..n).map(|k| dir.join(k.to_string())).collect()
}

/// The one region's pieces where a striped export puts them (docs/FORMAT.md,
/// E5: stripes of 256 KiB in turn, after a head of 64 KiB in each lane).
fn check_lanes(z: Size, dir: &Path, n: usize) -> Result<(), String> {
    const STRIPE: u64 = 256 << 10;
    let mut lanes = Vec::with_capacity(n);
    for k in 0..n {
        let p = dir.join(format!("lane-{k:02}.data"));
        lanes.push(RawFile::open(&p).map_err(|e| text("open a lane", &e))?);
    }
    let mut b = AlignedBuf::zeroed(4096);
    for at in (0..z.total).step_by(z.piece as usize) {
        let stripe = at / STRIPE;
        let place = (64 << 10) + stripe / n as u64 * STRIPE + at % STRIPE;
        let _n = lanes[(stripe % n as u64) as usize]
            .read_at(b.as_mut_slice(), place)
            .map_err(|e| text("read a lane", &e))?;
        if b.as_slice()[..16] != marked(0, 0, at) {
            return Err(format!("the lanes hold other bytes for {at}"));
        }
    }
    Ok(())
}

/// One export of `store`'s one region into a `FileSink` in `dir`, striped
/// over `lanes` unless 0.
fn export(z: Size, ctx: &Ctx, store: &SioStore, dir: &Path, lanes: usize) -> Result<(), String> {
    let mut o = FileSinkOptions::default().with_lanes(lanes);
    o.store = ctx.opts.clone();
    let mut sink = store_io_engine::file_sink(sio::platform(&ctx.opts)?, dir, o)
        .map_err(|e| sioerr("FileSink", &e))?;
    let r = store
        .export_with(&mut sink, ExportOptions::default())
        .map_err(|e| sioerr("export", &e.error))?;
    if r.complete && r.bytes == z.total {
        Ok(())
    } else {
        Err(format!(
            "the export carried {} of {} bytes",
            r.bytes, z.total
        ))
    }
}

/// The files and the store's one region, every piece marked as run 0's.
fn lay_out(z: Size, ctx: &Ctx, store: &SioStore) -> Result<Files, String> {
    let files = Files {
        source: ctx.path("fresh-source"),
        fio_out: ctx.path("fresh-fio-out"),
        old: ctx.path("fresh-old"),
    };
    let (src, _) = RawFile::create_ready(&files.source, z.total).map_err(|e| text("source", &e))?;
    RawFile::create_ready(&files.old, z.total).map_err(|e| text("old file", &e))?;
    fio::lay_out(&files.fio_out, z.total)?;
    let pages = store
        .provision_page_region("fresh", z.total)
        .map_err(|e| sioerr("provision", &e))?;
    let mut b = AlignedBuf::zeroed(z.piece as usize);
    b.as_mut_slice().fill(0xA5);
    for at in (0..z.total).step_by(z.piece as usize) {
        mark(b.as_mut_slice(), 0, 0, at);
        src.write_at(b.as_slice(), at)
            .map_err(|e| text("source", &e))?;
        let pos = pages.pos(at).map_err(|e| sioerr("pos", &e))?;
        let _t = pages
            .write(pos, b.as_slice())
            .map_err(|e| sioerr("write", &e))?;
    }
    src.flush_all().map_err(|e| text("source", &e))?;
    Ok(files)
}

/// The rounds: each shape's rates, one per whole round.
fn rounds(
    z: Size,
    ctx: &Ctx,
    store: &SioStore,
    notes: &mut Vec<String>,
) -> Result<Vec<Vec<f64>>, String> {
    let files = lay_out(z, ctx, store)?;
    let mut rates = vec![Vec::new(); SHAPES.len()];
    let (start, mut longest) = (Instant::now(), Duration::ZERO);
    for i in 0..z.rounds {
        if start.elapsed() + longest > BUDGET {
            notes.push(format!(
                "stopped after {i} of {} rounds: the time ran out",
                z.rounds
            ));
            break;
        }
        let t = Instant::now();
        for shape in order(i) {
            let r = once(z, ctx, store, &files, shape, i as u64 + 1)
                .map_err(|e| format!("{}, round {}: {e}", shape.name(), i + 1))?;
            if let Some(k) = SHAPES.iter().position(|s| *s == shape) {
                rates[k].push(r);
            }
        }
        longest = longest.max(t.elapsed());
        eprintln!(
            "[fresh-files] round {} of {}: {:.0} s",
            i + 1,
            z.rounds,
            t.elapsed().as_secs_f64()
        );
    }
    for f in [&files.source, &files.fio_out, &files.old] {
        notes.extend(remove(f));
    }
    Ok(rates)
}

/// Runs the measurement.
pub fn run(ctx: &Ctx) -> Section {
    let z = if ctx.dry { DRY } else { FULL };
    let mut sec = Section::new(
        "fresh-files",
        "What NTFS gives a program that writes new files",
    );
    sec.method = vec![
        format!("Each shape moves {} KiB in {} KiB direct writes; timed from the first file's creation to the last file's full flush (fio: by its own clock, its end fsync counted; its pair for `--secs` of overwriting). Up to {} rounds of every shape, the starting shape moving on and every second round backwards.", z.total >> 10, z.piece >> 10, z.rounds),
        "Ratios are to the lower side of fio reading one file and writing another in the same round, which is what G21 compares an export with: 0.80 is its gate. G21 itself exports 34 regions; the export here has one, so it pays for one file, not 34.".to_owned(),
        "`new file(s)`: a thread per file, one write in flight each (NTFS performs a write past a file's valid data length one at a time anyway), bytes from memory. `copy`: the same, each file's bytes read from one source file at the same time, up to eight pieces ahead: the shape of an export.".to_owned(),
        "`written before, overwritten` stands for a new file with its valid data length set by `SetFileValidData`, which is not called: it needs SE_MANAGE_VOLUME_NAME (administrators by default) and shows a reader what the disk held before.".to_owned(),
        "Every piece's first 16 bytes are read back after its shape, outside its time.".to_owned(),
    ];
    let mut notes = Vec::new();
    let got = match ctx.store("fresh-store") {
        Ok((store, dir)) => {
            let r = rounds(z, ctx, &store, &mut notes);
            drop(store);
            notes.extend(remove(&dir));
            r
        }
        Err(e) => Err(e),
    };
    let rates = match got {
        Ok(_) if ctx.dry => {
            sec.anomalies.extend(notes);
            sec.anomalies.push(
                "--dry: every shape ran once and its files were checked; no figures".to_owned(),
            );
            return sec;
        }
        Ok(r) if r[0].len() >= 3 => r,
        Ok(r) => {
            sec.anomalies
                .push(format!("only {} rounds: nothing to compare", r[0].len()));
            return sec;
        }
        Err(e) => {
            sec.anomalies.push(e);
            return sec;
        }
    };
    let n = rates[0].len();
    let mut t = Table::new(
        format!("Medians of {n} rounds (lowest to highest):"),
        &["shape", "MB/s", "of G21's baseline", "of 1 new file, fio"],
    );
    let spread = |v: &[f64], d: usize| {
        let (lo, hi) = v
            .iter()
            .fold((f64::MAX, f64::MIN), |(l, h), x| (l.min(*x), h.max(*x)));
        format!("{:.d$} ({lo:.d$} to {hi:.d$})", median(v))
    };
    for (k, shape) in SHAPES.into_iter().enumerate() {
        let over =
            |base: &[f64]| -> Vec<f64> { rates[k].iter().zip(base).map(|(x, b)| x / b).collect() };
        let (g21, fresh) = (over(&rates[0]), over(&rates[1]));
        t.row(vec![
            shape.name(),
            spread(&rates[k], 0),
            spread(&g21, 2),
            spread(&fresh, 2),
        ]);
        let mut p = Point::new(shape.system(), shape.name()).param("rounds", Json::Num(n as f64));
        p.metric("mb_per_s", Some(median(&rates[k])));
        p.metric("of_g21_baseline", Some(median(&g21)));
        p.metric("of_fio_fresh", Some(median(&fresh)));
        p.notes.push(format!("by round, MB/s: {:.0?}", rates[k]));
        p.verify = match shape {
            Shape::FioTogether | Shape::FioFresh => {
                Verify::NotChecked("fio's own files".to_owned())
            }
            _ => Verify::Passed("every piece's mark, every round".to_owned()),
        };
        sec.points.push(p);
    }
    sec.tables.push(t);
    sec.anomalies.extend(notes);
    sec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_every_round_runs_every_shape_once() {
        for i in 0..FULL.rounds {
            let o = order(i);
            assert_eq!(o.len(), SHAPES.len());
            assert!(SHAPES.iter().all(|s| o.contains(s)));
        }
        assert_ne!(order(0)[0], order(2)[0]);
    }

    #[test]
    fn test_the_files_written_hold_what_the_check_wants() {
        let z = DRY;
        let d = std::env::temp_dir().join(format!("sio-fresh-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap_or_else(|e| panic!("{e}"));
        let src = d.join("src");
        std::fs::create_dir(&src).unwrap_or_else(|e| panic!("{e}"));
        let ok = |r: Result<(), String>| r.unwrap_or_else(|e| panic!("{e}"));
        ok(write_new(z, &src, 1, Ready::Plain, 0, None));
        for (n, r) in [(1, Ready::Sized), (8, Ready::Allocated)] {
            let out = d.join(format!("new-{n}"));
            std::fs::create_dir(&out).unwrap_or_else(|e| panic!("{e}"));
            ok(write_new(z, &out, n, r, 7, None));
            ok(check(z, &paths(&out, n), |k, at| marked(7, k, at)));
            assert!(check(z, &paths(&out, n), |k, at| marked(6, k, at)).is_err());
        }
        let out = d.join("copy");
        std::fs::create_dir(&out).unwrap_or_else(|e| panic!("{e}"));
        ok(write_new(
            z,
            &out,
            4,
            Ready::Allocated,
            7,
            Some(&src.join("0")),
        ));
        ok(check(z, &paths(&out, 4), |k, at| {
            marked(0, 0, k as u64 * (z.total / 4) + at)
        }));
        ok(overwrite(z, &src.join("0"), 9));
        ok(check(z, &[src.join("0")], |_, at| marked(9, 0, at)));
        let _ = std::fs::remove_dir_all(&d);
    }
}
