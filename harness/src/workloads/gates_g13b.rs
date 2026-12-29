//! G13b's measurement: `N x AppendRegion::append` and one `sync_through`
//! against the raw primitive of the same shape (N writes of one zero-padded
//! block each, one data flush), alternated in short rounds, with fsys's
//! `N x append` and one `sync_through` in the same rounds.
//!
//! Why alternated: a consumer drive's speed moves several-fold within
//! minutes, so points timed one after another judge the drive and not
//! store-io. Each round runs a burst of store-io, the raw primitive, the raw
//! primitive again and fsys; every other round runs them in the opposite
//! order, so store-io comes before raw in half of the rounds and always
//! right beside it. A point is judged on the median of its rounds' ratios.
//!
//! The target is G13's: at least 20% better than fsys, or at the device
//! floor (within 10% of the raw primitive). A point that is neither fails,
//! and so does one that is missing, that failed, or whose data did not read
//! back. The raw primitive against itself is published beside each result:
//! it shows what the drive's noise alone does to such a median, and takes no
//! part in the verdict.

use std::time::{Duration, Instant};

use super::caller_batch::{COUNTS, SIZES, verify_raw_commit};
use super::gates::{Row, Verdict, f};
use super::gates_g1::{BOUND, ROUNDS};
use super::paired::{self, median};
use super::{Ctx, Rec, fserr, ioerr, remove, sample, sioerr, verify_appends, with_store};
use crate::aligned::AlignedBuf;
use crate::fsys_cmp::{self, Journal};
use crate::json::Json;
use crate::raw::RawFile;
use crate::report::{Point, Section, System, Table, Verify};

/// store-io's rate over fsys's from which a point is better than it.
const BETTER: f64 = 1.2;
/// store-io's rate over the raw primitive's from which a point is at the
/// device floor.
const FLOOR: f64 = 0.9;
/// The append region (recycled when full) and the raw file.
const SPAN: u64 = 256 << 20;
/// A journal is checked, removed and begun anew at this many bytes of
/// records.
const JOURNAL_CAP: u64 = 1 << 30;
/// Read-back checks of each generation of the region.
const CHECKS: usize = 1024;
/// Raw commits read back, of those the file still holds.
const RAW_CHECKS: usize = 16;
/// The raw primitive's block.
const BLOCK: usize = 4096;

/// The gate, as the table prints it.
const GATE: &str = "Windows: N x append + one sync_through at least 20% better than fsys, or at the device floor (within 10% of the raw primitive); medians of 20 alternated rounds";

/// The sides of a round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Store,
    Raw,
    /// The raw primitive once more: the control.
    Control,
    Fsys,
}

/// The order of round `i`'s sides: store-io and the raw primitive side by
/// side, as the raw primitive and its control are, each first in half of
/// the rounds.
fn order(i: usize) -> [Side; 4] {
    let mut o = [Side::Store, Side::Raw, Side::Control, Side::Fsys];
    if i % 2 == 1 {
        o.reverse();
    }
    o
}

/// Runs `commit` until its timed parts add up to `time`, at least once: the
/// commits per second of that time.
fn burst(
    time: Duration,
    commit: &mut dyn FnMut() -> Result<Duration, String>,
) -> Result<f64, String> {
    let (mut spent, mut n) = (Duration::ZERO, 0u64);
    while n == 0 || spent < time {
        spent += commit()?;
        n += 1;
    }
    Ok(n as f64 / spent.as_secs_f64())
}

fn stream_of(n: usize, size: usize) -> u64 {
    13_000_000 + n as u64 * 10_000 + size as u64
}

/// The gate's method, for the report.
pub(super) fn method() -> String {
    format!(
        "G13b is measured in {ROUNDS} alternated rounds a point (`gates_g13b`), N in {COUNTS:?} and records of {SIZES:?} bytes: each round a burst of store-io's N appends and one `sync_through`, of the raw primitive of the same shape (N writes of one zero-padded block, one flush), of the same raw primitive again, and of fsys's N appends and one `sync_through` (window off), the order reversed every round, so store-io comes first in half of them. A point passes when the median of its per-round ratios is at least {BETTER} against fsys or at least {FLOOR} against raw; there is no NOT RESOLVABLE. The raw primitive against itself, the pooled ratio and the median's interval (6th smallest to 6th largest ratio, ~96%) are published and judge nothing."
    )
}

/// Measures every point, where the gate applies (Windows).
pub(super) fn measure(ctx: &Ctx) -> (Vec<Point>, Row) {
    if !cfg!(windows) {
        return (
            Vec::new(),
            Row {
                id: "G13b",
                gate: GATE,
                measured: "measured on the other operating system".to_owned(),
                verdict: Verdict::Elsewhere,
            },
        );
    }
    let mut points = Vec::new();
    for n in COUNTS {
        for size in SIZES {
            eprintln!("[g13b] {n} x append({size} B), {ROUNDS} rounds ...");
            points.push(point(ctx, n, size));
        }
    }
    let row = row(&points);
    (points, row)
}

/// The gate alone (`g13b`).
pub fn run(ctx: &Ctx) -> Section {
    let mut sec = Section::new(
        "g13b",
        "G13b: N appends and one barrier against the raw primitive and fsys, alternated",
    );
    sec.method = vec![method()];
    let (points, row) = measure(ctx);
    let mut t = Table::new("Gates:", &["gate", "requirement", "measured", "verdict"]);
    t.row(vec![
        row.id.to_owned(),
        row.gate.to_owned(),
        row.measured.clone(),
        row.verdict.name().to_owned(),
    ]);
    sec.tables.push(t);
    sec.tables.push(table(&points));
    if row.verdict == Verdict::Fail {
        sec.findings
            .push(format!("{} FAIL: {} ({})", row.id, row.gate, row.measured));
    }
    sec.points = points;
    sec.collect_point_anomalies();
    sec
}

/// The points' medians.
pub(super) fn table(points: &[Point]) -> Table {
    let mut t = Table::new(
        "G13b's points (rates over raw's and fsys's; records/s are medians of the rounds):",
        &[
            "N",
            "record B",
            "store-io / raw",
            "its interval",
            "pooled",
            "raw / raw",
            "store-io / fsys",
            "store-io records/s",
            "raw records/s",
            "fsys records/s",
        ],
    );
    for p in points {
        t.row(vec![
            p.cell("n", 0),
            p.cell("record_bytes", 0),
            p.cell("ratio", 3),
            format!("{} to {}", p.cell("ratio_lo", 3), p.cell("ratio_hi", 3)),
            p.cell("pooled_ratio", 3),
            p.cell("control_ratio", 3),
            p.cell("fsys_ratio", 3),
            p.cell("records_per_s", 0),
            p.cell("raw_records_per_s", 0),
            p.cell("fsys_records_per_s", 0),
        ]);
    }
    t
}

/// The gate's row over `points`.
fn row(points: &[Point]) -> Row {
    let (mut better, mut floor, mut worse) = (0, 0, Vec::new());
    let (mut raw, mut control) = (Vec::new(), Vec::new());
    for n in COUNTS {
        for size in SIZES {
            let case = format!("{n} x append({size} B) + one sync_through");
            let p = points.iter().find(|p| {
                p.get("n") == Some(n as f64) && p.get("record_bytes") == Some(size as f64)
            });
            let Some(p) = p.filter(|p| p.usable()) else {
                worse.push(format!(
                    "{case}: not measured, or its data did not check out"
                ));
                continue;
            };
            let (r, fs) = (p.get("ratio"), p.get("fsys_ratio"));
            raw.extend(r);
            control.extend(p.get("control_ratio"));
            match (r, fs) {
                (Some(_), Some(x)) if x >= BETTER => better += 1,
                (Some(x), Some(_)) if x >= FLOOR => floor += 1,
                _ => worse.push(format!("{case} ({}x raw, {}x fsys)", f(r, 2), f(fs, 2))),
            }
        }
    }
    let span = |v: &[f64]| {
        let lo = v.iter().copied().reduce(f64::min);
        let hi = v.iter().copied().reduce(f64::max);
        format!("{} to {}", f(lo, 2), f(hi, 2))
    };
    Row {
        id: "G13b",
        gate: GATE,
        measured: format!(
            "{better} at least 20% better, {floor} at the floor, {} neither{}; store-io / raw {}, raw / raw {}",
            worse.len(),
            if worse.is_empty() {
                String::new()
            } else {
                format!(": {}", worse.join("; "))
            },
            span(&raw),
            span(&control),
        ),
        verdict: if worse.is_empty() && better + floor == COUNTS.len() * SIZES.len() {
            Verdict::Pass
        } else {
            Verdict::Fail
        },
    }
}

/// Records the rounds' rates: store-io over raw as [`paired::record`] names
/// them, and the medians against fsys and of the raw primitive against
/// itself. A side with a round missing records nothing.
fn record(p: &mut Point, n: usize, rates: &[Vec<f64>; 4]) {
    let [store, raw, control, fsys] = rates;
    if let Some(r) = paired::ratios(store, raw, ROUNDS, BOUND) {
        p.metric("ratio", Some(r.median));
        p.metric("ratio_lo", Some(r.lo));
        p.metric("ratio_hi", Some(r.hi));
        p.metric("pooled_ratio", Some(r.pooled));
    }
    let mid = |a: &[f64], b: &[f64]| paired::ratios(a, b, ROUNDS, BOUND).map(|r| r.median);
    p.metric("fsys_ratio", mid(store, fsys));
    p.metric("control_ratio", mid(control, raw));
    let per_s = |v: &[f64]| Some(median(v) * n as f64);
    p.metric("records_per_s", per_s(store));
    p.metric("raw_records_per_s", per_s(raw));
    p.metric("fsys_records_per_s", per_s(fsys));
    p.notes.push(format!(
        "per round, store-io / raw and raw / raw: {}",
        store
            .iter()
            .zip(raw)
            .zip(control)
            .map(|((s, r), c)| format!("{:.2} {:.2}", s / r, c / r))
            .collect::<Vec<_>>()
            .join(", ")
    ));
}

/// One point. Integrity: every record carries its index's payload; each
/// generation of the region, the raw commits its file still holds and every
/// journal are read back, a sample of the first two.
fn point(ctx: &Ctx, n: usize, size: usize) -> Point {
    let p = Point::new(
        System::StoreIo,
        "G13b alternated: N x append + sync_through vs raw and fsys",
    )
    .param("n", Json::Num(n as f64))
    .param("record_bytes", Json::Num(size as f64));
    let (raw_path, log_path) = (ctx.path("g13b-raw.dat"), ctx.path("g13b-fsys.wal"));
    let mut out = with_store(ctx, &format!("g13b-{n}-{size}"), p, |store, p| {
        let stream = stream_of(n, size);
        let mut bufs: Vec<Vec<u8>> = (0..n).map(|_| vec![0u8; size]).collect();
        let mut bufs_raw = bufs.clone();
        let mut bufs_fsys = bufs.clone();

        // store-io.
        let mut wal = store
            .provision_append_region("g13b", SPAN)
            .map_err(|e| sioerr("provision_append_region", &e))?;
        let need = n as u64 * (size as u64).next_multiple_of(wal.block_size());
        let mut recs: Vec<Rec> = Vec::new();
        let mut offs = vec![0u64; n];
        let (mut c_s, mut generations) = (0u64, 0u64);
        let mut store_commit = || -> Result<Duration, String> {
            if wal.tail().ok_or("no append position")? + need > wal.size() {
                match verify_appends(&wal, &ctx.pool, &recs, CHECKS) {
                    Verify::Passed(_) => {}
                    Verify::Failed(e) | Verify::NotChecked(e) => return Err(e),
                }
                wal = wal.recycle().map_err(|e| sioerr("recycle", &e))?;
                recs.clear();
                generations += 1;
            }
            for (k, b) in bufs.iter_mut().enumerate() {
                ctx.pool.fill(stream, c_s * n as u64 + k as u64, b);
            }
            let t = Instant::now();
            let mut last = None;
            for (k, b) in bufs.iter().enumerate() {
                let tk = wal.append(b).map_err(|e| sioerr("append", &e))?;
                offs[k] = tk.pos().offset();
                last = Some(tk);
            }
            if let Some(tk) = last {
                let _rc = wal
                    .sync_through(&tk)
                    .map_err(|e| sioerr("sync_through", &e))?;
            }
            let d = t.elapsed();
            recs.extend(offs.iter().enumerate().map(|(k, off)| Rec {
                off: *off,
                stream,
                index: c_s * n as u64 + k as u64,
                len: size,
                aligned: true,
            }));
            c_s += 1;
            Ok(d)
        };

        // The raw primitive, and again as its own control: one file, one
        // run of offsets.
        let (file, _) =
            RawFile::create_ready(&raw_path, SPAN).map_err(|e| ioerr("raw create", &e))?;
        let per_rec = size.next_multiple_of(BLOCK);
        let commit_len = n * per_rec;
        let held = SPAN / commit_len as u64;
        let mut abuf = AlignedBuf::zeroed(commit_len);
        let mut c_r = 0u64;
        let mut raw_commit = || -> Result<Duration, String> {
            for (k, b) in bufs_raw.iter_mut().enumerate() {
                ctx.pool.fill(stream + 1, c_r * n as u64 + k as u64, b);
            }
            let base = (c_r % held) * commit_len as u64;
            let t = Instant::now();
            for (k, b) in bufs_raw.iter().enumerate() {
                let dst = &mut abuf.as_mut_slice()[k * per_rec..(k + 1) * per_rec];
                dst[..size].copy_from_slice(b);
                dst[size..].fill(0);
                file.write_at(dst, base + (k * per_rec) as u64)
                    .map_err(|e| ioerr("raw write", &e))?;
            }
            file.flush_data().map_err(|e| ioerr("raw flush", &e))?;
            let d = t.elapsed();
            c_r += 1;
            Ok(d)
        };

        // fsys.
        let open = || {
            ctx.fsys
                .journal_with(&log_path, Journal::WindowOff.options())
                .map_err(|e| fserr("journal_with", &e))
        };
        let close = |j: fsys::JournalHandle, records: u64| -> Result<(), String> {
            j.close().map_err(|e| fserr("close", &e))?;
            match fsys_cmp::verify_journal(&ctx.pool, &log_path, records) {
                Verify::Passed(_) => remove(&log_path).map_or(Ok(()), Err),
                Verify::Failed(e) | Verify::NotChecked(e) => Err(format!("fsys: {e}")),
            }
        };
        let mut journal = Some(open()?);
        let (mut c_f, mut in_journal) = (0u64, 0u64);
        let mut fsys_commit = || -> Result<Duration, String> {
            if (in_journal + n as u64) * size as u64 > JOURNAL_CAP {
                if let Some(j) = journal.take() {
                    close(j, in_journal)?;
                }
                journal = Some(open()?);
                in_journal = 0;
            }
            let j = journal.as_ref().ok_or("no journal")?;
            for (k, b) in bufs_fsys.iter_mut().enumerate() {
                ctx.pool.fill(stream + 2, c_f * n as u64 + k as u64, b);
            }
            let t = Instant::now();
            let mut lsn = None;
            for b in &bufs_fsys {
                lsn = Some(j.append(b).map_err(|e| fserr("append", &e))?);
            }
            j.sync_through(lsn.ok_or("empty commit")?)
                .map_err(|e| fserr("sync_through", &e))?;
            let d = t.elapsed();
            c_f += 1;
            in_journal += n as u64;
            Ok(d)
        };

        let warm = Duration::from_secs_f64(ctx.warmup.max(0.1));
        let _ = burst(warm, &mut store_commit)?;
        let _ = burst(warm, &mut raw_commit)?;
        let _ = burst(warm, &mut fsys_commit)?;
        let time = Duration::from_secs_f64((ctx.secs * 2.0 / ROUNDS as f64).max(0.2));
        let mut rates: [Vec<f64>; 4] = Default::default();
        for i in 0..ROUNDS {
            for side in order(i) {
                let rate = match side {
                    Side::Store => burst(time, &mut store_commit)?,
                    Side::Raw | Side::Control => burst(time, &mut raw_commit)?,
                    Side::Fsys => burst(time, &mut fsys_commit)?,
                };
                rates[side as usize].push(rate);
            }
        }
        record(p, n, &rates);

        if let Some(j) = journal.take() {
            close(j, in_journal)?;
        }
        let first = c_r.saturating_sub(held);
        let raw_checks = sample((c_r - first) as usize, RAW_CHECKS);
        for k in &raw_checks {
            let c = first + *k as u64;
            match verify_raw_commit(ctx, &file, c, n, size, false, commit_len, held, stream + 1) {
                Verify::Passed(_) => {}
                Verify::Failed(e) | Verify::NotChecked(e) => {
                    return Err(format!("raw commit {c}: {e}"));
                }
            }
        }
        p.verify = match verify_appends(&wal, &ctx.pool, &recs, CHECKS) {
            Verify::Passed(m) => Verify::Passed(format!(
                "store-io: {m}, and as many of each of {generations} generations before; raw: {} commits read back; fsys: every record of every journal",
                raw_checks.len()
            )),
            other => other,
        };
        Ok(())
    });
    for path in [&raw_path, &log_path] {
        if let Some(e) = remove(path) {
            out.notes.push(e);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A point whose sides ran at these rates in every round.
    fn at(n: usize, size: usize, rates: [f64; 4]) -> Point {
        let mut p = Point::new(System::StoreIo, "t")
            .param("n", Json::Num(n as f64))
            .param("record_bytes", Json::Num(size as f64));
        record(&mut p, n, &rates.map(|r| vec![r; ROUNDS]));
        p.verify = Verify::Passed("t".to_owned());
        p
    }

    fn all(rates: [f64; 4]) -> Vec<Point> {
        COUNTS
            .iter()
            .flat_map(|n| SIZES.map(|s| at(*n, s, rates)))
            .collect()
    }

    /// At the floor, or 20% better than fsys though far from raw.
    #[test]
    fn test_the_floor_or_a_fifth_better_than_fsys_passes() {
        let floor = row(&all([90.0, 100.0, 100.0, 1000.0]));
        assert_eq!(floor.verdict, Verdict::Pass, "{}", floor.measured);
        assert!(floor.measured.contains("12 at the floor"));
        let better = row(&all([60.0, 100.0, 100.0, 50.0]));
        assert_eq!(better.verdict, Verdict::Pass, "{}", better.measured);
        assert!(better.measured.contains("12 at least 20% better"));
    }

    /// 15% slower than raw and not better than fsys: a failure, for one
    /// point among twelve, whatever the control says.
    #[test]
    fn test_a_point_fifteen_percent_below_raw_fails() {
        for control in [100.0, 80.0, 120.0] {
            let mut points = all([100.0, 100.0, 100.0, 100.0]);
            points[7] = at(100, 512, [85.0, 100.0, control, 80.0]);
            let r = row(&points);
            assert_eq!(r.verdict, Verdict::Fail, "{}", r.measured);
            assert!(r.measured.contains("100 x append(512 B)"), "{}", r.measured);
            assert!(r.measured.contains("1 neither"), "{}", r.measured);
        }
        assert_eq!(row(&all([89.0, 100.0, 100.0, 75.0])).verdict, Verdict::Fail);
    }

    /// The median round decides: a few slow rounds of a moving drive change
    /// nothing, more than half of them do.
    #[test]
    fn test_the_median_round_decides() {
        let judged = |slow: usize| {
            let store: Vec<f64> = (0..ROUNDS)
                .map(|i| if i < slow { 30.0 } else { 100.0 })
                .collect();
            let mut points = all([100.0, 100.0, 100.0, 1000.0]);
            let mut p = Point::new(System::StoreIo, "t")
                .param("n", Json::Num(1.0))
                .param("record_bytes", Json::Num(64.0));
            let flat = vec![100.0; ROUNDS];
            record(
                &mut p,
                1,
                &[store, flat.clone(), flat, vec![1000.0; ROUNDS]],
            );
            p.verify = Verify::Passed("t".to_owned());
            points[0] = p;
            row(&points).verdict
        };
        assert_eq!(judged(ROUNDS / 2 - 1), Verdict::Pass);
        assert_eq!(judged(ROUNDS / 2 + 1), Verdict::Fail);
    }

    /// A point that is missing, failed, did not read back or lacks a round,
    /// of one side or of all, is a failure, and so is no point at all.
    #[test]
    fn test_a_point_missing_or_not_checked_fails() {
        let good = || all([100.0, 100.0, 100.0, 10.0]);
        assert_eq!(row(&good()).verdict, Verdict::Pass);
        let mut missing = good();
        let _gone = missing.remove(3);
        assert_eq!(row(&missing).verdict, Verdict::Fail);
        assert_eq!(row(&[]).verdict, Verdict::Fail);
        let mut failed = good();
        failed[3].error = Some("append: no".to_owned());
        assert_eq!(row(&failed).verdict, Verdict::Fail);
        let mut odd = good();
        odd[3].verify = Verify::Failed("different bytes".to_owned());
        assert_eq!(row(&odd).verdict, Verdict::Fail);
        for sides in [&[0][..], &[1], &[3], &[0, 1, 2, 3]] {
            let mut rates = [100.0, 100.0, 100.0, 10.0].map(|r| vec![r; ROUNDS]);
            for side in sides {
                let _round = rates[*side].pop();
            }
            let mut p = Point::new(System::StoreIo, "t")
                .param("n", Json::Num(1.0))
                .param("record_bytes", Json::Num(64.0));
            record(&mut p, 1, &rates);
            p.verify = Verify::Passed("t".to_owned());
            let mut short = good();
            short[0] = p;
            assert_eq!(row(&short).verdict, Verdict::Fail, "sides {sides:?}");
        }
    }

    /// store-io and raw are neighbours in every round and each comes first
    /// in half of them; so are raw and its control.
    #[test]
    fn test_the_order_turns_round_every_round() {
        let at = |i: usize, s: Side| order(i).iter().position(|x| *x == s).unwrap();
        for (a, b) in [(Side::Store, Side::Raw), (Side::Raw, Side::Control)] {
            assert!((0..ROUNDS).all(|i| at(i, a).abs_diff(at(i, b)) == 1));
            let first = (0..ROUNDS).filter(|i| at(*i, a) < at(*i, b)).count();
            assert_eq!(first * 2, ROUNDS);
        }
    }

    /// A burst ends when its timed parts add up, and never without a commit.
    #[test]
    fn test_a_burst_counts_the_timed_parts() {
        let mut n = 0;
        let rate = burst(Duration::from_millis(100), &mut || {
            n += 1;
            Ok(Duration::from_millis(30))
        })
        .unwrap();
        assert_eq!(n, 4);
        assert!((rate - 1000.0 / 30.0).abs() < 1e-6);
        assert!(burst(Duration::ZERO, &mut || Ok(Duration::from_secs(1))).is_ok());
        assert!(burst(Duration::ZERO, &mut || Err("no".to_owned())).is_err());
    }
}
