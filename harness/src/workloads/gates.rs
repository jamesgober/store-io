//! `gates`: the ROADMAP's performance gate table for a flush-required device
//! (D-066: Linux gates are relative, against the raw primitive and fio on
//! the same box, kernel, file system and flags, and labelled Unverified).
//!
//! It runs the workloads the gates need (W1 to W5), fio controls,
//! and the measurements no workload makes (`gates_extra`, and the
//! alternated rounds of `gates_g1` and `gates_g2`), then judges each row:
//!
//! - PASS: within the gate.
//! - NOT RESOLVABLE: outside the gate by less than the baseline's own spread
//!   on this machine (for alternated rounds, by less than the median's
//!   interval); neither a pass nor a failure can be claimed.
//! - FAIL: outside the gate by more than that.
//! - REPORTED: a row the table asks to report, not to gate.
//! - ELSEWHERE: measured by another check (cited).

use super::{
    Ctx, caller_batch, concurrent, gates_extra, gates_g1, gates_g2, gates_g15, gates_g17,
    gates_g18, gates_g19, gates_g20, gates_g21, gates_scan, gates_seq, lone, page_batch, paired,
    remove, sequential,
};
use crate::fio;
use crate::json::Json;
use crate::report::{Better, Comparison, Point, Section, System, Table};

/// The fio controls' file size.
const SPAN: u64 = 256 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    Pass,
    NotResolvable,
    Fail,
    Reported,
    Elsewhere,
    /// The measurement needs what this run was not given (several
    /// devices): neither a pass nor a failure.
    NotRun,
}

impl Verdict {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::NotResolvable => "NOT RESOLVABLE",
            Self::Fail => "FAIL",
            Self::Reported => "REPORTED",
            Self::Elsewhere => "ELSEWHERE",
            Self::NotRun => "NOT RUN",
        }
    }
}

pub(super) struct Row {
    pub(super) id: &'static str,
    pub(super) gate: &'static str,
    pub(super) measured: String,
    pub(super) verdict: Verdict,
}

/// A latency gate's margin over `base`: on Linux `us` microseconds, on
/// Windows and macOS 3% (dev/ROADMAP.md, flush-required devices).
fn margin(us: f64, base: Option<f64>) -> f64 {
    if cfg!(target_os = "linux") {
        us
    } else {
        base.map_or(0.0, |b| 0.03 * b)
    }
}

/// `store` against `min x base` (higher is better); `spread` is the
/// baseline's relative run-to-run spread.
pub(super) fn at_least(store: Option<f64>, base: Option<f64>, min: f64, spread: f64) -> Verdict {
    // A baseline that swings by more than half is no baseline: the band
    // stops there, so a result below half the gate always fails.
    let spread = if spread.is_finite() {
        spread.min(0.5)
    } else {
        0.0
    };
    // A baseline that is not a positive, finite number judges nothing.
    let base = base.filter(|b| b.is_finite() && *b > 0.0);
    match (store, base) {
        (Some(s), Some(b)) if s >= min * b => Verdict::Pass,
        (Some(s), Some(b)) if s >= min * b * (1.0 - spread) => Verdict::NotResolvable,
        _ => Verdict::Fail,
    }
}

fn find<'a>(
    sec: &'a Section,
    sys: System,
    variant: &str,
    param: Option<(&str, f64)>,
) -> Option<&'a Point> {
    sec.points
        .iter()
        .find(|p| {
            p.system == sys
                && p.variant.contains(variant)
                && param.is_none_or(|(k, v)| {
                    p.params.iter().any(|(pk, pv)| {
                        *pk == k && matches!(pv, Json::Num(x) if (*x - v).abs() < 1e-9)
                    })
                })
        })
        // The first match only: never a later point that happens to match.
        .filter(|p| p.usable())
}

fn get(p: Option<&Point>, k: &str) -> Option<f64> {
    p.and_then(|p| val(p, k))
}

/// A gate-only point's metric, only if the point completed and its data
/// checked out (a failed integrity check never feeds a verdict).
fn val(p: &Point, k: &str) -> Option<f64> {
    if p.usable() { p.get(k) } else { None }
}

/// A paired point's ratio, its interval and the pooled ratio
/// ([`paired::record`]), none from a point that is not usable.
fn ratios(p: &Point) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    (
        val(p, "ratio"),
        val(p, "ratio_lo"),
        val(p, "ratio_hi"),
        val(p, "pooled_ratio"),
    )
}

/// The worse of two PASS / NOT RESOLVABLE / FAIL verdicts.
pub(super) fn worse(a: Verdict, b: Verdict) -> Verdict {
    let rank = |v: Verdict| match v {
        Verdict::Pass => 0,
        Verdict::NotResolvable => 1,
        _ => 2,
    };
    if rank(b) > rank(a) { b } else { a }
}

/// The range of `v` relative to `m` (0 when `m` is not positive).
pub(super) fn range(v: &[f64], m: Option<f64>) -> f64 {
    let (lo, hi) = v
        .iter()
        .fold((f64::MAX, f64::MIN), |(l, h), x| (l.min(*x), h.max(*x)));
    m.filter(|m| *m > 0.0).map_or(0.0, |m| (hi - lo) / m)
}

/// Counts comparisons at least 20% better than fsys, at the device floor
/// (within 10% of the raw primitive), and neither (described).
fn against_fsys<'a>(cs: impl Iterator<Item = &'a Comparison>) -> (usize, usize, Vec<String>) {
    let (mut better, mut floor, mut worse) = (0, 0, Vec::new());
    for c in cs {
        let Some(st) = c.store_io else {
            worse.push(format!("{} {}: no store-io value", c.case, c.metric));
            continue;
        };
        let Some(fs) = c.fsys else {
            worse.push(format!("{} {}: no fsys value", c.case, c.metric));
            continue;
        };
        let higher = matches!(c.better, Better::Higher);
        let gain = if higher { st / fs } else { fs / st };
        let at_floor = c
            .raw
            .is_some_and(|r| if higher { st >= 0.9 * r } else { st <= r * 1.1 });
        if gain >= 1.2 {
            better += 1;
        } else if at_floor {
            floor += 1;
        } else {
            worse.push(format!("{} {} ({gain:.2}x)", c.case, c.metric));
        }
    }
    (better, floor, worse)
}

/// The median of a set, `None` when empty.
pub(super) fn med(v: &[f64]) -> Option<f64> {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => Some(v[n / 2]),
        _ => Some((v[n / 2 - 1] + v[n / 2]) / 2.0),
    }
}

/// The comparisons of several runs of one workload, each value the median
/// over the runs (`None` unless every run has it).
fn median_comparisons(runs: &[&Section]) -> Vec<Comparison> {
    let Some(first) = runs.first() else {
        return Vec::new();
    };
    first
        .comparisons
        .iter()
        .map(|c| {
            let of = |pick: fn(&Comparison) -> Option<f64>| {
                let v: Vec<f64> = runs
                    .iter()
                    .filter_map(|s| {
                        s.comparisons
                            .iter()
                            .find(|d| d.case == c.case && d.metric == c.metric)
                            .and_then(pick)
                    })
                    .collect();
                if v.len() == runs.len() { med(&v) } else { None }
            };
            Comparison {
                store_io: of(|d| d.store_io),
                raw: of(|d| d.raw),
                fsys: of(|d| d.fsys),
                ..c.clone()
            }
        })
        .collect()
}

/// Runs again the workload a G13 row judges, after the settle every
/// workload gets.
fn rerun(ctx: &Ctx, id: &str) -> Section {
    ctx.settle(&format!("gates: {id} rerun"));
    match id {
        "G13a" => page_batch::run(ctx),
        "G13b" => caller_batch::run(ctx),
        _ => concurrent::run(ctx),
    }
}

pub(super) fn f(v: Option<f64>, d: usize) -> String {
    v.map_or_else(|| "n/a".to_owned(), |v| format!("{v:.d$}"))
}

/// Runs the gates.
pub fn run(ctx: &Ctx) -> Section {
    let mut sec = Section::new(
        "gates",
        "Performance gates (a device whose flushes reach it; relative, under an override per D-066)",
    );
    sec.method = vec![
        "Workloads: W1 (lone), W2 (concurrent), W3 (caller batch), W4 (page batch), W5 (sequential); fio controls on one 256 MiB file written in full first; the gate-only measurements in `gates_extra` (submitter loops, allocations, QoS), and `gates_g1` and `gates_g2` (G1, G2 and G3 against raw, alternated rounds).".to_owned(),
        "Verdicts: PASS within the gate; NOT RESOLVABLE when outside it by less than the baseline's own run-to-run spread on this machine (each fio control a gate judged this way runs three times), or for alternated rounds by less than the median's interval (below); FAIL beyond that, when a baseline did not run, or when the measurement failed or its data check did not pass; REPORTED where the table asks for a report; ELSEWHERE where another check measures it.".to_owned(),
        "G1 and G2 are measured in 20 alternated rounds (`gates_g1`, `gates_g2`, G2 at p50 and p99): PASS when the worse of the median per-round difference and the pooled difference is within the gate; NOT RESOLVABLE when it is not but the median's interval (6th smallest to 6th largest difference, ~96%) reaches the gate; FAIL when the interval is over the gate. G3 against raw is judged the same way on G1's rounds, on the ratio of the two sides' mean latencies.".to_owned(),
        "G7 and G20 are measured in 10 alternated rounds (`paired`), store-io first in half of them, against fio's best sequential read in the same round: PASS when the worse of the median per-round ratio and the pooled ratio (the two sides' medians) reaches the gate; NOT RESOLVABLE when it does not but the median's interval (2nd smallest to 2nd largest ratio, ~98%) does; FAIL when the interval is below the gate.".to_owned(),
        "The latency gates (+2 µs, +5 µs) are far below the spread of a virtual disk's flush (milliseconds): on such a disk they are expected to be NOT RESOLVABLE; certified results need bare metal (dev/TODO.md).".to_owned(),
    ];
    // Probe (exp/g20 only): G20 alone in a fresh harness process.
    if std::env::var_os("G20_ONLY").is_some() {
        let file = ctx.path("gates-fio");
        fio::lay_out(&file, SPAN).unwrap();
        let aio = format!("--ioengine={}", fio::engine());
        let sync = format!("--ioengine={}", fio::sync_engine());
        let mut best = || {
            let q8 = fio::job(&file, SPAN, &[aio.as_str(), "--rw=read", "--bs=1m", "--iodepth=8"], "read", ctx.secs, ctx.warmup)?;
            let q1 = fio::job(&file, SPAN, &[sync.as_str(), "--rw=read", "--bs=1m"], "read", ctx.secs, ctx.warmup)?;
            Ok((q8.bytes_per_s / 1e6, q1.bytes_per_s / 1e6))
        };
        let g20 = gates_g20::stream(ctx, &mut best);
        for n in &g20.notes {
            eprintln!("G20_ONLY {n}");
        }
        std::process::exit(0);
    }
    // Each inner workload idles first, as the top-level ones do.
    let l1 = lone::run(ctx);
    ctx.settle("gates: concurrent");
    let w2 = concurrent::run(ctx);
    ctx.settle("gates: caller-batch");
    let w3 = caller_batch::run(ctx);
    ctx.settle("gates: page-batch");
    let w4 = page_batch::run(ctx);
    ctx.settle("gates: sequential");
    let w5 = sequential::run(ctx);
    ctx.settle("gates: fio controls");
    // fio controls.
    let file = ctx.path("gates-fio");
    let laid = fio::lay_out(&file, SPAN);
    let job = |args: &[&str], side: &str| match &laid {
        Ok(()) => fio::job(&file, SPAN, args, side, ctx.secs, ctx.warmup),
        Err(e) => Err(e.clone()),
    };
    // fio's asynchronous engine here (`fio::engine`).
    let aio = format!("--ioengine={}", fio::engine());
    let aio = aio.as_str();
    // fio's synchronous engine here (`fio::sync_engine`).
    let sync = format!("--ioengine={}", fio::sync_engine());
    let sync = sync.as_str();
    // G3: store-io's QD1 durable page write (W1's point) alternates with
    // fio's synchronous write + fdatasync, three times each.
    let durable = [sync, "--rw=write", "--bs=4k", "--fdatasync=1"];
    let (mut g3s, mut f3) = (Vec::new(), Vec::new());
    for _ in 0..3 {
        f3.push(job(&durable, "write"));
        g3s.push(lone::store_page(ctx));
    }
    let fio_sr1 = job(&[sync, "--rw=read", "--bs=1m"], "read");
    let cpu_args = [
        aio,
        "--rw=randread",
        "--bs=4k",
        "--iodepth=128",
        "--norandommap",
    ];
    let fio_dq: Vec<_> = [1u32, 4, 16]
        .iter()
        .map(|qd| {
            let d = format!("--iodepth={qd}");
            job(
                &[
                    aio,
                    "--rw=randwrite",
                    "--bs=4k",
                    "--fdatasync=1",
                    "--norandommap",
                    &d,
                ],
                "write",
            )
        })
        .collect();
    // G7: the scan alternates with fio's best sequential read on this
    // file, each round: its QD8 and QD1 reads, the better of the two (D-171:
    // a QD1 read measured once, not alternated, swung above the alternated
    // QD8 median on two runs and failed G20 alone).
    let mut best = || {
        let q8 = job(&[aio, "--rw=read", "--bs=1m", "--iodepth=8"], "read")?;
        let q1 = job(&[sync, "--rw=read", "--bs=1m"], "read")?;
        Ok((q8.bytes_per_s / 1e6, q1.bytes_per_s / 1e6))
    };
    let g7 = gates_scan::scan(ctx, &mut best);
    // G20: a `Read`-class read stream, alternated with the same fio reads.
    let g20 = gates_g20::stream(ctx, &mut best);
    // G21: an export to `FileSink`, alternated with fio reading this file
    // while it writes another on the same device, at once (QD8, 1 MiB).
    let fio_out = ctx.path("g21-fio-out");
    let fio_fresh = ctx.path("g21-fio-fresh");
    let mut together = || match &laid {
        Ok(()) => fio::read_write_together(
            &file,
            &fio_out,
            SPAN,
            &[aio, "--bs=1m", "--iodepth=8"],
            ctx.secs,
            ctx.warmup,
        )
        .map(|(r, w)| (r.bytes_per_s / 1e6, w.bytes_per_s / 1e6)),
        Err(e) => Err(e.clone()),
    };
    // fio writing a fresh file alone (as an export writes its files),
    // published beside the gated baseline (D-171), after G21's rounds.
    let mut fresh = || {
        fio::write_fresh(&fio_fresh, 4 * SPAN, &[aio, "--bs=1m", "--iodepth=8"]).map(|b| b / 1e6)
    };
    let g21 = gates_g21::export(ctx, &mut together, &mut fresh);
    if let Some(e) = remove(&fio_out) {
        sec.anomalies.push(format!("fio's G21 file: {e}"));
    }
    // G5: the submitter's QD128 reads alternate with fio's, three times each
    // (CPU accounting on a virtual machine swings between runs). Both sides
    // count their whole process's CPU time (`fio::cpu_job`).
    let (mut g5, mut f5) = (Vec::new(), Vec::new());
    for _ in 0..3 {
        f5.push(match &laid {
            Ok(()) => fio::cpu_job(&file, SPAN, &cpu_args, "read", ctx.secs),
            Err(e) => Err(e.clone()),
        });
        g5.push(gates_extra::read_qd128(ctx));
    }
    // G6: the Submitter's sequential writer, 8 deep and 1 deep, alternates
    // with fio's QD8 and synchronous sequential writes on this file, three
    // times each.
    let seq_write = [sync, "--rw=write", "--bs=1m", "--end_fsync=1"];
    let (mut g6, mut g6q1, mut f6, mut f6s) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for _ in 0..3 {
        f6.push(job(
            &[aio, "--rw=write", "--bs=1m", "--iodepth=8", "--end_fsync=1"],
            "write",
        ));
        f6s.push(job(&seq_write, "write"));
        g6.push(gates_seq::seq_write(ctx, 8));
        g6q1.push(gates_seq::seq_write(ctx, 1));
    }
    for (i, r) in f3.iter().enumerate() {
        if let Err(e) = r {
            sec.anomalies.push(format!("fio durable ({}): {e}", i + 1));
        }
    }
    let fio_runs = [
        ("fio sequential read QD1", &fio_sr1),
        ("fio durable QD1", &fio_dq[0]),
        ("fio durable QD4", &fio_dq[1]),
        ("fio durable QD16", &fio_dq[2]),
    ];
    for (i, r) in f5.iter().enumerate() {
        if let Err(e) = r {
            sec.anomalies
                .push(format!("fio CPU efficiency ({}): {e}", i + 1));
        }
    }
    for (i, r) in f6.iter().enumerate() {
        if let Err(e) = r {
            sec.anomalies
                .push(format!("fio sequential write QD8 ({}): {e}", i + 1));
        }
    }
    for (i, r) in f6s.iter().enumerate() {
        if let Err(e) = r {
            sec.anomalies
                .push(format!("fio sequential write ({}): {e}", i + 1));
        }
    }
    for (what, r) in fio_runs {
        if let Err(e) = r {
            sec.anomalies.push(format!("{what}: {e}"));
        }
    }
    let ok = |r: &Result<fio::Stats, String>| r.as_ref().ok().copied();
    // Gate-only measurements.
    let g4: Vec<Point> = [1u32, 4, 16]
        .iter()
        .map(|qd| gates_extra::durable_qd(ctx, *qd))
        .collect();
    let g8w = gates_extra::write_qd32(ctx);
    let g8b = gates_extra::blocking_allocs(ctx);
    let g10 = gates_extra::qos(ctx);
    let (g1, g1_rounds) = gates_g1::alternated(ctx);
    // The clock read each commit barrier adds (V3), published in G1's and
    // G3's rows: part of what they measure, labelled where it is a system
    // call.
    let (clock, clock_point) = gates_g1::clock_read(ctx);
    let clock_note = format!("; the commit barrier's clock read: {clock}");
    let g2 = gates_g2::alternated(ctx);
    // Registration is io_uring's (Linux).
    let g3d = if cfg!(target_os = "linux") {
        gates_extra::registration(ctx)
    } else {
        Vec::new()
    };

    let mut rows = Vec::new();
    // G1: QD1 4 KiB durable write p50, against the raw primitive + 2 us:
    // alternated rounds (`gates_g1`); the worse of the median per-round
    // difference and the pooled one against the gate, the median's interval
    // deciding between NOT RESOLVABLE and FAIL.
    fn page(s: &Section) -> Option<&Point> {
        find(s, System::StoreIo, "PageRegion::write_durable", None)
    }
    fn raw(s: &Section) -> Option<&Point> {
        find(s, System::Raw, "write + data flush", None)
    }
    let g1r = val(&g1, "raw_p50_us");
    // Finite or nothing: a NaN never stands in for a measurement.
    let fin = |k| val(&g1, k).filter(|v: &f64| v.is_finite());
    let (g1m, g1lo, g1hi, g1p) = (
        fin("diff_p50_us"),
        fin("diff_lo_us"),
        fin("diff_hi_us"),
        fin("pooled_diff_us"),
    );
    let g1margin = margin(2.0, g1r);
    // The worse of the median per-round difference and the pooled one.
    let g1d = g1m.zip(g1p).map(|(m, p)| m.max(p));
    let over = g1_rounds.iter().filter(|d| **d > g1margin).count();
    rows.push(Row {
        id: "G1",
        gate: if cfg!(target_os = "linux") {
            "QD1 4 KiB durable write p50 within the raw primitive (pwritev2 + fdatasync) + 2 µs (20 alternated rounds; PASS: the worse of the median per-round difference and the pooled difference within the gate; NOT RESOLVABLE: not, but the median's ~96% interval reaches the gate; FAIL: the interval is over it)"
        } else {
            "QD1 4 KiB durable write p50 within the raw primitive (write + data flush) + 3% (20 alternated rounds; PASS: the worse of the median per-round difference and the pooled difference within the gate; NOT RESOLVABLE: not, but the median's ~96% interval reaches the gate; FAIL: the interval is over it)"
        },
        measured: format!(
            "store-io - raw: median {} µs (interval {} to {}), pooled {} µs; gate {} µs; raw p50 {} µs; {over} of {} rounds over the gate",
            f(g1m, 2),
            f(g1lo, 2),
            f(g1hi, 2),
            f(g1p, 2),
            f(Some(g1margin), 2),
            f(g1r, 1),
            g1_rounds.len()
        ) + &clock_note,
        verdict: match (g1d, g1lo, g1r) {
            (Some(d), Some(_), Some(r)) if r > 0.0 && d <= g1margin => Verdict::Pass,
            (Some(_), Some(lo), Some(r)) if r > 0.0 && lo <= g1margin => Verdict::NotResolvable,
            _ => Verdict::Fail,
        },
    });
    // G2: barrier alone, against the raw flush alone, at p50 and p99:
    // alternated rounds (`gates_g2`), judged as G1 is.
    for (q, us) in [("p50", 2.0), ("p99", 5.0)] {
        let fin = |k: String| val(&g2, &k).filter(|v: &f64| v.is_finite());
        let raw_q = fin(format!("raw_{q}_us"));
        let (m, lo, hi, pooled) = (
            fin(format!("diff_{q}_us")),
            fin(format!("diff_{q}_lo_us")),
            fin(format!("diff_{q}_hi_us")),
            fin(format!("pooled_{q}_us")),
        );
        let gate_margin = margin(us, raw_q);
        let d = m.zip(pooled).map(|(m, p)| m.max(p));
        rows.push(Row {
            id: "G2",
            gate: match (q, cfg!(target_os = "linux")) {
                ("p50", true) => "Barrier, one writer: p50 within the raw flush + 2 µs (20 alternated rounds, judged as G1)",
                (_, true) => "Barrier, one writer: p99 within the raw flush + 5 µs (20 alternated rounds, judged as G1)",
                ("p50", false) => "Barrier, one writer: p50 within the raw flush + 3% (20 alternated rounds, judged as G1)",
                (_, false) => "Barrier, one writer: p99 within the raw flush + 3% (20 alternated rounds, judged as G1)",
            },
            measured: format!(
                "store-io - raw: median {} µs (interval {} to {}), pooled {} µs; gate {} µs; raw {q} {} µs",
                f(m, 2),
                f(lo, 2),
                f(hi, 2),
                f(pooled, 2),
                f(Some(gate_margin), 2),
                f(raw_q, 1)
            ),
            verdict: match (d, lo, raw_q) {
                (Some(d), Some(_), Some(r)) if r > 0.0 && d <= gate_margin => Verdict::Pass,
                (Some(_), Some(lo), Some(r)) if r > 0.0 && lo <= gate_margin => {
                    Verdict::NotResolvable
                }
                _ => Verdict::Fail,
            },
        });
    }
    // G3: QD1 durable writes/s, at least 90% of fio's synchronous write +
    // fdatasync (three alternated runs each, medians, within fio's range),
    // and at least 90% of the raw primitive in G1's alternated rounds (the
    // ratio of the two sides' mean latencies, store-io's rate over raw's),
    // judged as G1 is: the worse of the median per-round ratio and the
    // pooled one, the interval deciding between NOT RESOLVABLE and FAIL.
    // W1's rates are reported only: two windows measured one after the
    // other judge the drift between them as well as store-io (one noisy
    // runner failed G3 at 0.878x of raw that way while G1 on it read 0.34
    // us over a 4.4 us raw p50). The worse verdict stands (on Windows fio's
    // fdatasync is a full FlushFileBuffers and its engine hands every I/O
    // to a completion thread: a weaker baseline than store-io's own call).
    let ours3: Vec<f64> = g3s.iter().filter_map(|p| val(p, "ops_per_s")).collect();
    let fio3: Vec<f64> = f3.iter().filter_map(|r| ok(r).map(|s| s.iops)).collect();
    let (s3m, f3m) = (med(&ours3), med(&fio3));
    let against_fio = at_least(s3m, f3m, 0.9, range(&fio3, f3m));
    let (w1_store, w1_raw) = (get(page(&l1), "ops_per_s"), get(raw(&l1), "ops_per_s"));
    let (q, qlo, qhi, qp) = (
        fin("rate_ratio"),
        fin("rate_ratio_lo"),
        fin("rate_ratio_hi"),
        fin("pooled_rate_ratio"),
    );
    let against_raw = match (q.zip(qp).map(|(m, p)| m.min(p)), qlo, qhi) {
        (Some(w), Some(_), Some(_)) if w >= 0.9 => Verdict::Pass,
        (Some(_), Some(_), Some(hi)) if hi >= 0.9 => Verdict::NotResolvable,
        _ => Verdict::Fail,
    };
    rows.push(Row {
        id: "G3",
        gate: "QD1 durable writes/s at least 90% of fio (synchronous write + fdatasync) and at least 90% of the raw primitive (against raw: the rate ratio in G1's 20 alternated rounds, judged as G1)",
        measured: format!(
            "store-io {ours3:.0?} /s, fio ({}) {fio3:.0?} /s (medians of 3 alternated runs, fio's spread {:.0}%); store-io / raw in G1's rounds {} (interval {} to {}), pooled {}; W1 (reported): store-io {} /s, raw {} /s",
            fio::sync_engine(),
            range(&fio3, f3m) * 100.0,
            f(q, 3),
            f(qlo, 3),
            f(qhi, 3),
            f(qp, 3),
            f(w1_store, 0),
            f(w1_raw, 0)
        ) + &clock_note,
        verdict: if ours3.len() == 3 && fio3.len() == 3 {
            worse(against_fio, against_raw)
        } else {
            Verdict::Fail
        },
    });
    // G4: durable random writes at QD 1, 4, 16: reported.
    let parts: Vec<String> = [1u32, 4, 16]
        .iter()
        .zip(&g4)
        .zip(&fio_dq)
        .map(|((qd, p), fq)| {
            format!(
                "QD{qd} {} vs fio {} /s",
                f(val(p, "ops_per_s"), 0),
                f(ok(fq).map(|s| s.iops), 0)
            )
        })
        .collect();
    rows.push(Row {
        id: "G4",
        gate: "4 KiB durable random writes per second at QD 1, 4, 16 against fio (reported; fio --fdatasync=1 syncs after every write, store-io shares flushes between the writes in flight)",
        measured: parts.join("; "),
        verdict: Verdict::Reported,
    });
    // G5: operations per CPU-second, at least 90% of fio's: alternated,
    // medians, the spread fio's own across its three runs.
    let theirs: Vec<f64> = f5
        .iter()
        .filter_map(|r| ok(r).map(|s| s.ios / s.cpu_s))
        .filter(|e| e.is_finite() && *e > 0.0)
        .collect();
    let ours: Vec<f64> = g5.iter().filter_map(|p| val(p, "ops_per_cpu_s")).collect();
    let (fio_eff, store_eff) = (med(&theirs), med(&ours));
    let espread = {
        let (lo, hi) = theirs
            .iter()
            .fold((f64::MAX, f64::MIN), |(l, h), x| (l.min(*x), h.max(*x)));
        fio_eff.filter(|m| *m > 0.0).map_or(0.0, |m| (hi - lo) / m)
    };
    rows.push(Row {
        id: "G5",
        gate: "Per-core submit efficiency at least 90% of fio's asynchronous engine (4 KiB random read, QD128; ops per CPU-second of the whole process, every thread counted, fio lean (gtod_reduce) with its start-up and exit taken out; medians of 3 alternated runs; a memory-backed device in CI)",
        measured: format!(
            "store-io {ours:.0?} ops/CPU-s, fio {theirs:.0?} ops/CPU-s (fio's spread {:.0}%)",
            espread * 100.0
        ),
        verdict: if !cfg!(any(target_os = "linux", windows)) {
            // CPU time is measured on Linux and Windows only.
            Verdict::Elsewhere
        } else if ours.len() == 3 && theirs.len() == 3 {
            at_least(store_eff, fio_eff, 0.9, espread)
        } else {
            Verdict::Fail
        },
    });
    // G6: sequential write, at least 90% of fio's best: the Submitter's
    // zero-copy writer (8 deep and 1 deep, its better median) and fio's QD8
    // and synchronous writes, all alternated (medians): each side's best
    // configuration. The simple API's `append(&[u8])` copies the caller's
    // bytes first (W5, reported).
    let ours: Vec<f64> = g6.iter().filter_map(|p| val(p, "mb_per_s")).collect();
    let ours1: Vec<f64> = g6q1.iter().filter_map(|p| val(p, "mb_per_s")).collect();
    let q8w: Vec<f64> = f6
        .iter()
        .filter_map(|r| ok(r).map(|s| s.bytes_per_s / 1e6))
        .collect();
    let syncw: Vec<f64> = f6s
        .iter()
        .filter_map(|r| ok(r).map(|s| s.bytes_per_s / 1e6))
        .collect();
    let whole = ours.len() == 3 && ours1.len() == 3 && q8w.len() == 3 && syncw.len() == 3;
    let sw = med(&ours).zip(med(&ours1)).map(|(a, b)| a.max(b));
    let (q8m, psm) = (med(&q8w), med(&syncw));
    let best = q8m.zip(psm).map(|(a, b)| a.max(b));
    let wspread = if q8m >= psm {
        range(&q8w, q8m)
    } else {
        range(&syncw, psm)
    };
    let simple = get(
        find(&w5, System::StoreIo, "append(1 MiB)", None),
        "mb_per_s",
    );
    rows.push(Row {
        id: "G6",
        gate: "Sequential write (1 MiB) at least 90% of fio's best (store-io: Submitter appends from pool buffers, no copy, 8 deep and 1 deep, its better), and 8 deep at least 90% of fio's QD8 (medians of 3 alternated runs)",
        measured: format!(
            "store-io QD8 {ours:.0?}, QD1 {ours1:.0?} MB/s, fio QD8 {q8w:.0?} MB/s, fio {} {syncw:.0?} MB/s (baseline spread {:.0}%); simple append(1 MiB), which copies, {} MB/s",
            fio::sync_engine(),
            wspread * 100.0,
            f(simple, 0)
        ),
        verdict: if whole {
            // Each side's best, and the pipeline itself: a QD8 that fell to
            // QD1's rate must not pass on QD1's strength.
            worse(
                at_least(sw, best, 0.9, wspread),
                at_least(med(&ours), q8m, 0.9, range(&q8w, q8m)),
            )
        } else {
            Verdict::Fail
        },
    });
    // G7: a `Read`-class scan, at least 85% of fio's best sequential read:
    // the scan and fio's best (its QD8 and QD1 reads, the better, each
    // round) in alternated rounds judged on their ratios; a default
    // (`Background`) scan's figure published beside it; fio's QD1 read
    // measured alone for reference.
    let scan_mb = val(&g7, "mb_per_s");
    let best_fio = val(&g7, "fio_mb_per_s");
    let q1 = ok(&fio_sr1).map(|s| s.bytes_per_s / 1e6);
    let r1m = get(find(&w5, System::StoreIo, "read, 1 MiB", None), "mb_per_s");
    let r8m = get(find(&w5, System::StoreIo, "read, 8 MiB", None), "mb_per_s");
    let rspread = val(&g7, "spread").unwrap_or(0.0);
    let (g7r, g7lo, g7hi, g7p) = ratios(&g7);
    rows.push(Row {
        id: "G7",
        gate: "Scan (sequential read, Read class) at least 85% of fio's best sequential read (10 alternated rounds, G1's rule on the rounds' ratios)",
        measured: format!(
            "store-io / fio's best sequential read each round (QD8 or QD1): median {} (interval {} to {}), pooled {}; store-io Read scan {} MB/s, fio {} MB/s (medians of {} rounds, spread {:.0}%); fio QD1 alone {} MB/s; Background scan {} MB/s, {} of fio's median (published); read calls 1 MiB {} / 8 MiB {} MB/s",
            f(g7r, 3),
            f(g7lo, 3),
            f(g7hi, 3),
            f(g7p, 3),
            f(scan_mb, 0),
            f(best_fio, 0),
            paired::ROUNDS,
            rspread * 100.0,
            f(q1, 0),
            f(val(&g7, "background_mb_per_s"), 0),
            f(val(&g7, "background_ratio"), 3),
            f(r1m, 0),
            f(r8m, 0)
        ),
        verdict: paired::judge(g7r, g7lo, g7hi, g7p, 0.85),
    });
    // G20: a `Read`-class read stream, at least 90% of fio's best
    // sequential read (G7's rule: the stream and fio's best, its QD8 and
    // QD1 reads the better each round, in alternated rounds judged on
    // their ratios); the `Background` stream's figure published beside it.
    let stream_mb = val(&g20, "mb_per_s");
    let best_fio20 = val(&g20, "fio_mb_per_s");
    let sspread = val(&g20, "spread").unwrap_or(0.0);
    let (g20r, g20lo, g20hi, g20p) = ratios(&g20);
    rows.push(Row {
        id: "G20",
        gate: "Read stream (Read class) at least 90% of fio's best sequential read (10 alternated rounds, G1's rule on the rounds' ratios)",
        measured: format!(
            "store-io / fio's best sequential read each round (QD8 or QD1): median {} (interval {} to {}), pooled {}; store-io Read stream {} MB/s, fio {} MB/s (medians of {} rounds, spread {:.0}%); fio QD1 alone {} MB/s; Background stream {} MB/s, {} of fio's median (published)",
            f(g20r, 3),
            f(g20lo, 3),
            f(g20hi, 3),
            f(g20p, 3),
            f(stream_mb, 0),
            f(best_fio20, 0),
            paired::ROUNDS,
            sspread * 100.0,
            f(q1, 0),
            f(val(&g20, "background_mb_per_s"), 0),
            f(val(&g20, "background_ratio"), 3)
        ),
        verdict: paired::judge(g20r, g20lo, g20hi, g20p, 0.9),
    });
    // G21: an export to `FileSink`, reported, gated at 80% from V6f
    // (D-172): against each round's min(fio read, fio write), fio's write
    // rate counting its end fsync (D-174), with fio writing a fresh file
    // alone beside it.
    rows.push(gates_g21::row(&g21));
    // G8: allocations on the hot paths after init.
    // The read loop's count: the largest of its three runs.
    let read_allocs = g5
        .iter()
        .map(|p| val(p, "allocs").unwrap_or(f64::NAN))
        .fold(0.0_f64, |m, a| {
            if a.is_nan() || m.is_nan() {
                f64::NAN
            } else {
                m.max(a)
            }
        });
    let allocs = [&g8b, &g8w]
        .iter()
        .map(|p| val(p, "allocs").unwrap_or(f64::NAN))
        .chain(std::iter::once(read_allocs))
        .collect::<Vec<_>>();
    rows.push(Row {
        id: "G8a",
        gate: "Hot path: 0 allocations after init (blocking durable write; submitter write QD32; submitter read QD128)",
        measured: format!("{:.0} / {:.0} / {:.0} allocations in the measured windows", allocs[0], allocs[1], allocs[2]),
        verdict: if allocs.iter().all(|a| *a == 0.0) { Verdict::Pass } else { Verdict::Fail },
    });
    rows.push(Row {
        id: "G8b",
        gate: "Hot path: no futex and no timed wait in a submitter's steady-state submit / wait loop (plain writes, io_uring)",
        measured: "CI: strace of tests/hotpath.rs (dev/tools/hotpath-check.py)".to_owned(),
        verdict: Verdict::Elsewhere,
    });
    rows.push(Row {
        id: "G9",
        gate: "Idle 60 s: 0 syscalls, 0 I/Os, 0 timer wakeups",
        measured: "tests/idle.rs in CI, both tiers".to_owned(),
        verdict: Verdict::Elsewhere,
    });
    // G10: QoS is a v0.6 exit criterion (I/O classes and pacing are v0.6
    // scope, dev/ROADMAP.md): measured and reported here, not gated.
    let ratio = val(&g10, "p99_ratio");
    rows.push(Row {
        id: "G10",
        gate: "QoS: commit p99 at most 2x idle p99 under a background writer (a v0.6 exit criterion; reported in v0.4)",
        measured: format!(
            "idle {} µs, loaded {} µs, ratio {}",
            f(val(&g10, "p99_idle_us"), 0),
            f(val(&g10, "p99_loaded_us"), 0),
            f(ratio, 2)
        ),
        verdict: if ratio.is_some() {
            Verdict::Reported
        } else {
            Verdict::Fail
        },
    });
    // 3d (D-078, D-107): the direct descriptor on against off, alternated;
    // reported (it decides `StoreOptions::register_file`'s default).
    {
        let side = |write: bool, on: bool| -> Vec<f64> {
            g3d.iter()
                .filter(|p| {
                    p.variant.contains(if write { "write" } else { "read" })
                        && p.variant.contains("(registered)") == on
                })
                .filter_map(|p| val(p, "ops_per_s"))
                .collect()
        };
        let whole = [true, false]
            .iter()
            .all(|w| side(*w, false).len() == 3 && side(*w, true).len() == 3);
        let gain = |w: bool| {
            med(&side(w, true))
                .zip(med(&side(w, false)))
                .map(|(a, b)| a / b)
        };
        // What the registered points' rings got, from their live path:
        // "... a direct descriptor on F".
        let got = g3d
            .iter()
            .flat_map(|p| p.notes.iter())
            .find(|n| n.contains("registration (D-078)"))
            .cloned()
            .unwrap_or_else(|| "no registration reported".to_owned());
        let count = |key: &str| {
            got.split(key)
                .nth(1)
                .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|d| d.parse::<u64>().ok())
                .unwrap_or(0)
        };
        let registered = count("a direct descriptor on ") > 0;
        rows.push(Row {
            id: "G3d",
            gate: "Direct descriptor (D-078; buffers never registered, D-107): submitter QD32 4 KiB ops/s, registered against not, medians of 3 alternated runs (reported; decides the default)",
            measured: format!(
                "write {:?} vs {:?} /s ({}x), read {:?} vs {:?} /s ({}x); {got}",
                side(true, true).iter().map(|x| x.round()).collect::<Vec<_>>(),
                side(true, false).iter().map(|x| x.round()).collect::<Vec<_>>(),
                f(gain(true), 2),
                side(false, true).iter().map(|x| x.round()).collect::<Vec<_>>(),
                side(false, false).iter().map(|x| x.round()).collect::<Vec<_>>(),
                f(gain(false), 2),
            ),
            // Fails closed unless the registered runs really registered.
            verdict: if !cfg!(target_os = "linux") {
                Verdict::Elsewhere
            } else if whole && registered {
                Verdict::Reported
            } else {
                Verdict::Fail
            },
        });
    }
    rows.push(Row {
        id: "G11",
        gate: "Observer: compiled out when off; at most 20 ns/op when on",
        measured: "D-100 (observe-cost)".to_owned(),
        verdict: Verdict::Elsewhere,
    });
    // G13: the v0.3 gates moved to v0.4 (dev/ROADMAP.md), each against fsys
    // on its own comparisons. A gate for the other operating system is
    // ELSEWHERE; one with no comparison fails closed.
    let os = if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(windows) {
        "windows"
    } else {
        "other"
    };
    let mut anomalies = Vec::new();
    for (id, gate, sec, on_os, pick) in [
        (
            "G13a",
            "Linux page batches at least 20% better than fsys, or at the device floor (within 10% of the raw primitive)",
            &w4,
            "linux",
            (|_: &Comparison| true) as fn(&Comparison) -> bool,
        ),
        (
            "G13b",
            "Windows: N x append + one sync_through at least 20% better than fsys, or at the device floor",
            &w3,
            "windows",
            |c: &Comparison| c.case.contains(" x append("),
        ),
        (
            "G13c",
            "Windows: concurrent writers at 1, 2 and 4 at least 20% better than fsys, or at the device floor",
            &w2,
            "windows",
            |c: &Comparison| {
                ["1 ", "2 ", "4 "].iter().any(|n| c.case.starts_with(n))
                    && c.case.contains("concurrent")
            },
        ),
    ] {
        if on_os != os {
            rows.push(Row {
                id,
                gate,
                measured: "measured on the other operating system".to_owned(),
                verdict: Verdict::Elsewhere,
            });
            continue;
        }
        // Two more runs of the workload: each comparison is the median of
        // three (a single run on a virtual disk is noise-bound).
        let again: Vec<Section> = (0..2).map(|_| rerun(ctx, id)).collect();
        let all: Vec<&Section> = std::iter::once(sec).chain(again.iter()).collect();
        for s in &again {
            anomalies.extend(s.anomalies.iter().cloned());
        }
        let medians = median_comparisons(&all);
        let (better, floor, worse) = against_fsys(medians.iter().filter(|c| pick(c)));
        rows.push(Row {
            id,
            gate,
            measured: format!(
                "medians of 3 runs: {better} at least 20% better, {floor} at the floor, {} neither{}",
                worse.len(),
                if worse.is_empty() {
                    String::new()
                } else {
                    format!(": {}", worse.join("; "))
                }
            ),
            verdict: if worse.is_empty() && better + floor > 0 {
                Verdict::Pass
            } else {
                Verdict::Fail
            },
        });
    }
    // G14: lone writer, one primitive per durable write.
    let fl = get(page(&l1), "flushes_per_op");
    rows.push(Row {
        id: "G14",
        gate: "Lone writer: one durable write costs one flush and never waits for company",
        measured: format!("{} flushes per durable write", f(fl, 2)),
        verdict: if fl.is_some_and(|x| (x - 1.0).abs() < 0.05) {
            Verdict::Pass
        } else {
            Verdict::Fail
        },
    });
    // G15: concurrent writers share flushes: one and eight writers
    // alternated three times (medians), then fio's eight-writer controls on
    // the laid-out file (`gates_g15`), W2's own points for reference. Last,
    // as before, so its fio load precedes no other gate.
    let g15 = gates_g15::measure(ctx, &mut |a: &[&str]| job(a, "write"), val);
    sec.anomalies.extend(g15.fio_errors.iter().cloned());
    if let Some(e) = remove(&file) {
        sec.anomalies.push(e);
    }
    rows.push(g15.row());
    // G16: caller batch: N writes + one flush per commit.
    let batch_fl: Vec<f64> = w3
        .points
        .iter()
        .filter(|p| p.system == System::StoreIo && p.variant.contains("AppendBatch"))
        .map(|p| val(p, "flushes_per_op").unwrap_or(f64::NAN))
        .collect();
    rows.push(Row {
        id: "G16",
        gate: "Caller batch: N writes + one barrier cost one flush",
        measured: format!(
            "flushes per commit across {} batch points: {:?}",
            batch_fl.len(),
            batch_fl
                .iter()
                .map(|x| (x * 100.0).round() / 100.0)
                .collect::<Vec<_>>()
        ),
        verdict: if !batch_fl.is_empty() && batch_fl.iter().all(|x| (x - 1.0).abs() < 0.05) {
            Verdict::Pass
        } else {
            Verdict::Fail
        },
    });
    rows.push(Row {
        id: "G12",
        gate: "Multi-device",
        measured: "G17 and G18 (with --devices) and the multi-device CI job".to_owned(),
        verdict: Verdict::Elsewhere,
    });
    // G17 and G18: several devices (`--devices`), else NOT RUN.
    let g17 = gates_g17::measure(ctx, &ctx.devices);
    rows.push(g17.row);
    let g18 = gates_g18::measure(ctx, &ctx.devices);
    rows.push(g18.row);
    // G19: its device (`--g19-dir`), else NOT RUN.
    // Its variants (minutes each) only in `g19`.
    let g19 = gates_g19::measure(ctx);
    rows.extend(g19.rows);

    let mut t = Table::new("Gates:", &["gate", "requirement", "measured", "verdict"]);
    for r in &rows {
        t.row(vec![
            r.id.to_owned(),
            r.gate.to_owned(),
            r.measured.clone(),
            r.verdict.name().to_owned(),
        ]);
    }
    sec.tables.push(t);
    for r in rows.iter().filter(|r| r.verdict == Verdict::Fail) {
        sec.findings
            .push(format!("{} FAIL: {} ({})", r.id, r.gate, r.measured));
    }
    let mut pts = vec![g1, clock_point, g2, g7, g20, g21, g8w, g8b, g10];
    pts.extend(g3d);
    pts.extend(g3s);
    pts.extend(g5);
    pts.extend(g6);
    pts.extend(g6q1);
    pts.extend(g4);
    pts.extend(g15.points);
    pts.extend(g17.points);
    pts.push(g18.point);
    pts.extend(g19.points);
    sec.points = pts;
    for s in [&l1, &w2, &w3, &w4, &w5] {
        sec.anomalies.extend(s.anomalies.iter().cloned());
    }
    sec.anomalies.extend(anomalies);
    sec.collect_point_anomalies();
    sec
}
