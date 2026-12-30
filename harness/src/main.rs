//! # store-io-harness
//!
//! Time-boxed performance workloads for store-io on a real device, each
//! measured against the raw platform primitive on the same filesystem and
//! against fsys 1.1.3 where fsys has a comparable operation. Writes a
//! Markdown and a JSON report to `results/<date>-<os>-<device>.{md,json}`.
//!
//! Modules: [`cli`] (arguments), [`env`] (machine facts), [`sio`] (store-io
//! setup and the labelled override), [`raw`] (the raw primitives),
//! [`fsys_cmp`] (fsys configurations), [`data`] (self-identifying payloads),
//! [`stats`] (percentiles), [`report`] / [`json`] (output), [`diag`]
//! (one-off diagnostics), [`watchdog`] (hang guard), and one module per
//! workload under [`workloads`].

mod aligned;
mod alloc_count;
mod cli;
mod data;
mod diag;
mod env;
mod fio;
mod fsys_cmp;
mod json;
mod observe_cost;
mod raw;
mod report;
mod sio;
mod stats;
mod watchdog;
mod workloads;

use std::path::{Path, PathBuf};

/// Counts allocations for the hot-path gate (G8).
#[global_allocator]
static ALLOC: alloc_count::Counting = alloc_count::Counting;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use cli::{Args, Command};
use report::{Header, Section};
use workloads::Ctx;

/// A workload: its command, its entry point, its point count and the most
/// settles it makes inside (both for the hang limit and the time estimate).
struct Workload {
    command: Command,
    run: fn(&Ctx) -> Section,
    points: usize,
    settles: usize,
    /// Seconds of the workload that do not scale with `--secs` (G19's
    /// variants), doubled in the watchdog's limit.
    fixed_secs: f64,
}

const WORKLOADS: &[Workload] = &[
    Workload {
        command: Command::Lone,
        run: workloads::lone::run,
        points: 8,
        settles: 0,
        fixed_secs: 0.0,
    },
    Workload {
        command: Command::Concurrent,
        run: workloads::concurrent::run,
        points: 28,
        settles: 0,
        fixed_secs: 0.0,
    },
    Workload {
        command: Command::CallerBatch,
        run: workloads::caller_batch::run,
        points: 72,
        settles: 0,
        fixed_secs: 0.0,
    },
    Workload {
        command: Command::PageBatch,
        run: workloads::page_batch::run,
        points: 16,
        settles: 0,
        fixed_secs: 0.0,
    },
    Workload {
        command: Command::Sequential,
        run: workloads::sequential::run,
        points: 11,
        settles: 0,
        fixed_secs: 0.0,
    },
    Workload {
        command: Command::Submitter,
        run: workloads::submitter::run,
        points: 16,
        settles: 0,
        fixed_secs: 0.0,
    },
    Workload {
        command: Command::Gates,
        run: workloads::gates::run,
        // W1-W5, G13's reruns (Windows: W2 twice more, and G13b's 12 points
        // of 20 rounds of 4 bursts, counted as 144 points), G15's 21
        // points, the gate-only measurements and fio, G7's and G20's 10
        // rounds each (fio's QD8 and QD1 reads and store-io's: 60 points),
        // G7's published Background scans (3), and G21's 10 rounds (an
        // export and fio's two jobs at once: 20 points), its StoreSink
        // exports (3) and fio's fresh-file writes after (about 2 points):
        // 13 more than its 3 rounds took.
        points: 476,
        // Before W2-W5 and the fio controls (5), before each of G13's
        // reruns and before G13b (at most 3, on Windows).
        settles: 8,
        fixed_secs: 0.0,
    },
    #[cfg(windows)]
    Workload {
        command: Command::FreshFiles,
        run: workloads::fresh_files::run,
        // Up to ten rounds of 14 shapes, for the hang limit: the workload
        // ends itself after nine minutes.
        points: 140,
        settles: 0,
        fixed_secs: 540.0,
    },
    #[cfg(target_os = "linux")]
    Workload {
        command: Command::G13a,
        run: workloads::gates_g13a::run,
        // 4 points of 24 rounds of 6 sides, half a second each; counted in
        // seconds, whatever `--secs` says, with room for slow devices.
        points: 4,
        settles: 0,
        fixed_secs: 900.0,
    },
    Workload {
        command: Command::G13b,
        run: workloads::gates_g13b::run,
        // 12 points of 20 rounds of 4 bursts, a burst a tenth of a point's
        // time and at least 0.2 s.
        points: 144,
        settles: 0,
        fixed_secs: 0.0,
    },
    Workload {
        command: Command::MultiGates,
        run: workloads::gates_g18::run,
        // G18's rounds, each of its four sides counted as a point (G18
        // takes a few seconds whatever `--secs`), and G17's three runs per
        // N of each side (18): an upper bound for the hang watchdog.
        points: 100,
        settles: 0,
        fixed_secs: 0.0,
    },
    Workload {
        command: Command::G19,
        run: workloads::gates_g19::run,
        // G19 and its variants: about 150 phases of `--secs` (G19's three
        // configurations, the default, its control and auto-tuning's, of 12
        // rounds of three; the paced shape alone; the variants' idle runs
        // and G19b's rounds), counted as 50 points (4 x 50 = 200 phases'
        // time in the limit), and about 750 s whatever `--secs` (G19s's
        // 60 x 7 s, G19n's 20 x 7 s, G19l's 180 s), doubled: a limit at
        // least 1.3x the run at any `--secs` (the phases' share falls
        // toward 200/150 as `--secs` grows). At the job's `--secs 4` (a
        // point 4.4 s with its warm-up): 50 x 4.4 x 4 + 300 + 800 x 2 =
        // 2780 s, 46 min 20 s, within the job's 60 minutes with its build,
        // tools and calibration.
        points: 50,
        settles: 0,
        fixed_secs: 800.0,
    },
];

/// What the hang handler needs to write a partial report.
struct Partial {
    header: Option<Header>,
    sections: Vec<Section>,
    paths: Option<(PathBuf, PathBuf)>,
    started: Instant,
}

fn main() -> ExitCode {
    let args = match cli::parse(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\n\n{}", cli::USAGE);
            return ExitCode::from(2);
        }
    };
    if args.command == Command::Help {
        print!("{}", cli::USAGE);
        return ExitCode::SUCCESS;
    }
    if args.command == Command::ObserveCost {
        print!("{}", observe_cost::run());
        return ExitCode::SUCCESS;
    }
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn write_reports(p: &Partial, incomplete: Option<&str>) -> Result<(), String> {
    let (Some(h), Some((md, js))) = (&p.header, &p.paths) else {
        return Err("no header yet".to_owned());
    };
    let total = p.started.elapsed().as_secs_f64();
    std::fs::write(md, report::markdown(h, &p.sections, total, incomplete))
        .map_err(|e| format!("writing {}: {e}", md.display()))?;
    std::fs::write(js, report::json(h, &p.sections, total, incomplete))
        .map_err(|e| format!("writing {}: {e}", js.display()))
}

fn run(args: &Args) -> Result<(), String> {
    let started = Instant::now();
    let base = args
        .dir
        .join(format!("store-io-harness-{}", std::process::id()));
    std::fs::create_dir_all(&base).map_err(|e| format!("creating {}: {e}", base.display()))?;
    let result = run_in(args, &base, started);
    if let Some(e) = workloads::remove(&base) {
        eprintln!("warning: {e}");
    }
    result
}

fn run_in(args: &Args, base: &Path, started: Instant) -> Result<(), String> {
    eprintln!("probing the device under {} ...", base.display());
    let probe_dir = base.join("probe");
    let setup = sio::probe(&probe_dir, args.tier)?;
    if let Some(e) = workloads::remove(&probe_dir) {
        eprintln!("warning: {e}");
    }
    eprintln!("{}", setup.report_text);
    if let Some(r) = &setup.refusal {
        eprintln!(
            "\nOVERRIDE: default-trust create was refused ({r}); continuing with Trust::override_refusal (labelled)."
        );
    }
    if args.command == Command::Probe {
        eprintln!("\nevidence:\n{}", setup.evidence_dump);
        return Ok(());
    }
    let fsys = fsys::builder()
        .build()
        .map_err(|e| format!("fsys::builder().build(): {e}"))?;
    let env = env::collect(base, &setup.fs_kind, args.commit.as_deref());
    let device = env::short_device_name(setup.device_model.as_deref());
    let mut ctx = Ctx::new(
        base.to_path_buf(),
        args.secs,
        args.settle,
        setup.opts.clone(),
        fsys,
    );
    ctx.devices.clone_from(&args.devices);
    ctx.g19_dir.clone_from(&args.g19_dir);
    ctx.g19_ref_mbps = args.g19_ref_mbps;
    ctx.g19_part = args.g19_part;
    ctx.dry = args.dry;
    let header = Header {
        device: device.clone(),
        backend: sio::BACKEND.to_owned(),
        store_report: setup.report_text.clone(),
        evidence: setup.evidence_dump.clone(),
        options: format!("{:#?}", setup.opts),
        class: format!(
            "{} (receipt label {}, durable open {}, block size {} B)",
            setup.class, setup.label, setup.durable_open, setup.block_size
        ),
        refusal: setup.refusal.clone(),
        fsys: fsys_cmp::describe(&ctx.fsys),
        secs: ctx.secs,
        warmup: ctx.warmup,
        settle: args.settle,
        command: args.command.name().to_owned(),
        diagnostics: Vec::new(),
        raw: vec![raw::PRIMITIVE.to_owned(), raw::READ_PRIMITIVE.to_owned()],
        env: env.clone(),
    };
    std::fs::create_dir_all(&args.out)
        .map_err(|e| format!("creating {}: {e}", args.out.display()))?;
    let stem = if args.command == Command::All {
        format!("{}-{}-{}", env.date, env.os, device)
    } else {
        format!("{}-{}-{}-{}", env.date, env.os, device, args.command.name())
    };
    let paths = (
        args.out.join(format!("{stem}.md")),
        args.out.join(format!("{stem}.json")),
    );
    let partial = Arc::new(Mutex::new(Partial {
        header: Some(header),
        sections: Vec::new(),
        paths: Some(paths.clone()),
        started,
    }));
    let hang_state = Arc::clone(&partial);
    let dog = watchdog::Watchdog::start(move |label, elapsed| {
        let why = format!(
            "the `{label}` workload made no progress past its limit ({:.0} s elapsed); the process was stopped by the harness watchdog. This is a hang in the code under test or the device, recorded as an anomaly.",
            elapsed.as_secs_f64()
        );
        eprintln!("HANG: {why}");
        // A workload thread may hold no lock here; the partial state is only
        // locked between workloads, so this cannot deadlock with them.
        let p = hang_state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(e) = write_reports(&p, Some(&why)) {
            eprintln!("could not write the partial report: {e}");
        }
    });

    eprintln!("diagnostics ...");
    let diags = if args.dry {
        Vec::new()
    } else {
        diag::run(&ctx)
    };
    if let Some(h) = partial
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .header
        .as_mut()
    {
        h.diagnostics = diags;
    }

    let selected: Vec<&Workload> = WORKLOADS
        .iter()
        // `gates` reruns the workloads itself, and `multi-gates` and `g19`
        // need devices, `g13b` is part of `gates`, and `fresh-files` answers
        // one question: none is part of `all`.
        .filter(|w| {
            (args.command == Command::All
                && w.command != Command::Gates
                && w.command != Command::G13a
                && w.command != Command::G13b
                && w.command != Command::MultiGates
                && w.command != Command::FreshFiles
                && w.command != Command::G19)
                || w.command == args.command
        })
        .collect();
    let est: f64 = selected
        .iter()
        .map(|w| w.points as f64 * ctx.point_secs())
        .sum();
    let idle =
        (selected.len() + selected.iter().map(|w| w.settles).sum::<usize>()) as f64 * args.settle;
    eprintln!(
        "running {} workload(s), {} points, at most ~{:.0} s of measurement plus setup{}",
        selected.len(),
        selected.iter().map(|w| w.points).sum::<usize>(),
        est,
        if idle > 0.0 {
            format!(", plus at most {idle:.0} s idle (--settle)")
        } else {
            String::new()
        }
    );
    for w in selected {
        let name = w.command.name();
        // The settle before the workload runs outside the watch; those
        // inside it are added.
        let limit = Duration::from_secs_f64(
            w.points as f64 * ctx.point_secs() * 4.0
                + 300.0
                + w.settles as f64 * args.settle
                + w.fixed_secs * 2.0,
        );
        ctx.settle(name);
        eprintln!("[{name}] running ...");
        dog.enter(name, limit);
        let t = Instant::now();
        let mut sec = (w.run)(&ctx);
        sec.elapsed_s = t.elapsed().as_secs_f64();
        dog.leave();
        eprintln!(
            "[{name}] done in {:.1} s, {} anomalies",
            sec.elapsed_s,
            sec.anomalies.len()
        );
        let mut p = partial.lock().unwrap_or_else(PoisonError::into_inner);
        p.sections.push(sec);
        // Keep a partial report on disk after every workload.
        write_reports(&p, Some("run in progress"))?;
    }
    let p = partial.lock().unwrap_or_else(PoisonError::into_inner);
    write_reports(&p, None)?;
    eprintln!(
        "wrote {} and {} ({:.1} s total)",
        paths.0.display(),
        paths.1.display(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
