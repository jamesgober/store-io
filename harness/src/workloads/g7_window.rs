//! G7 alone (an experiment, branch exp/g7-window, never merged): the gate's
//! own measurement (`gates_scan::scan` alternated with fio's best
//! sequential read in paired rounds), so a workflow can run it several
//! times on one runner with and without the scan's window (D-179).

use super::{gates_scan, Ctx};
use crate::fio;
use crate::report::{Section, Table};

/// The fio controls' file size (as `gates`).
const SPAN: u64 = 256 << 20;

/// Runs G7's measurement once.
pub fn run(ctx: &Ctx) -> Section {
    let window = std::env::var_os("SIO_EXP_SCAN_NO_WINDOW").is_none();
    let label = if window { "window" } else { "depth only" };
    let mut sec = Section::new("g7w", format!("G7 alone, scan {label} (experiment)"));
    let file = ctx.path("gates-fio");
    let laid = fio::lay_out(&file, SPAN);
    let job = |args: &[&str], side: &str| match &laid {
        Ok(()) => fio::job(&file, SPAN, args, side, ctx.secs, ctx.warmup),
        Err(e) => Err(e.clone()),
    };
    let aio = format!("--ioengine={}", fio::engine());
    let sync = format!("--ioengine={}", fio::sync_engine());
    let mut best = || {
        let q8 = job(&[&aio, "--rw=read", "--bs=1m", "--iodepth=8"], "read")?;
        let q1 = job(&[&sync, "--rw=read", "--bs=1m"], "read")?;
        Ok((q8.bytes_per_s / 1e6, q1.bytes_per_s / 1e6))
    };
    let p = gates_scan::scan(ctx, &mut best);
    let f = |k: &str, d: usize| {
        p.get(k)
            .map_or_else(|| "n/a".to_owned(), |v| format!("{v:.d$}"))
    };
    let mut t = Table::new(
        "G7 alone",
        &[
            "variant",
            "ratio",
            "lo",
            "hi",
            "pooled",
            "scan MB/s",
            "fio MB/s",
            "bg MB/s",
            "bg ratio",
            "verify",
        ],
    );
    t.rows.push(vec![
        label.to_owned(),
        f("ratio", 3),
        f("ratio_lo", 3),
        f("ratio_hi", 3),
        f("pooled_ratio", 3),
        f("mb_per_s", 0),
        f("fio_mb_per_s", 0),
        f("background_mb_per_s", 0),
        f("background_ratio", 3),
        format!("{:?}", p.usable()),
    ]);
    sec.tables.push(t);
    sec.points = vec![p];
    sec
}
