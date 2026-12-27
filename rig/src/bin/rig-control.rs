//! The controller: runs on the machine that keeps its power.
//!
//! ```text
//! rig-control run --dir DIR --listen ADDR:PORT --switch PROGRAM [options]
//! rig-control judge DIR
//! ```
//!
//! `PROGRAM cut` cuts the power and prints two numbers: the microseconds
//! until every rail was dead, and the millivolts then left on the higher
//! one. Anything else it prints makes the cut void. `PROGRAM on` turns the
//! power back on, and the machine must start anew by it. Options, with what they are if not given:
//!
//! - `--cuts 3000 --each 300`: cuts that must count, in all and per scene.
//! - `--during 100`: cuts that must count for each kind of change, one of
//!   them being under way.
//! - `--seed 1 --sizes drive --flaw -` (`no-flush`, `no-write`, `old-copy`,
//!   `old-open`).
//! - `--fall-us 50000 --receipt-us 100000`: the limits for a cut to count.
//! - `--within-ms 10000`: the longest from the first change to the cut.
//! - `--idle-ms 30000 --patience-s 600 --quiet-ms 2000`.
//!
//! `judge` judges a campaign again from its files alone. Both end with 0
//! only if nothing was lost and, for `run`, enough cuts count.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use store_io_rig::agent::{Flaw, Scene, Sizes};
use store_io_rig::control::{Campaign, Outcome, Power, judge_again};
use store_io_rig::log::Op;
use store_io_rig::rule::{Limits, Rails, bound};

/// A switch that is a program.
struct Switch(String);

impl Switch {
    fn run(&self, what: &str) -> std::io::Result<String> {
        let out = Command::new(&self.0).arg(what).output()?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            return Err(std::io::Error::other(format!(
                "{what}: {}: {said}",
                out.status
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl Power for Switch {
    fn cut(&mut self) -> std::io::Result<Option<Rails>> {
        let said = self.run("cut")?;
        let words: Vec<_> = said.split_whitespace().map(str::parse).collect();
        Ok(match words[..] {
            [Ok(fell_in_us), Ok(left_mv)] => Some(Rails {
                fell_in_us,
                left_mv,
            }),
            _ => None,
        })
    }

    fn restore(&mut self) -> std::io::Result<()> {
        self.run("on").map(|_| ())
    }
}

fn number(key: &str, value: &str) -> Result<u64, String> {
    value.parse().map_err(|e| format!("{key} {value}: {e}"))
}

fn run(given: &[String]) -> Result<Outcome, String> {
    let (mut dir, mut listen, mut switch) = (None, None, None);
    let mut c = Campaign {
        dir: PathBuf::new(),
        seed: 1,
        cuts: 3000,
        each: 300,
        during: 100,
        sizes: Sizes::DRIVE,
        flaw: None,
        limits: Limits {
            fall_us: 50_000,
            receipt_us: 100_000,
        },
        within: Duration::from_secs(10),
        idle: Duration::from_secs(30),
        patience: Duration::from_secs(600),
        quiet: Duration::from_secs(2),
    };
    for pair in given.chunks(2) {
        let [key, value] = pair else {
            return Err(format!("{}: no value", pair[0]));
        };
        let n = || number(key, value);
        match key.as_str() {
            "--dir" => dir = Some(PathBuf::from(value)),
            "--listen" => listen = Some(value),
            "--switch" => switch = Some(value.clone()),
            "--seed" => c.seed = n()?,
            "--cuts" => c.cuts = n()?,
            "--each" => c.each = n()?,
            "--during" => c.during = n()?,
            "--sizes" => {
                c.sizes = Sizes::named(value).ok_or_else(|| format!("no sizes {value}"))?;
            }
            "--flaw" if value == "-" => c.flaw = None,
            "--flaw" => {
                c.flaw = Some(Flaw::named(value).ok_or_else(|| format!("no flaw {value}"))?);
            }
            "--fall-us" => c.limits.fall_us = n()?,
            "--receipt-us" => c.limits.receipt_us = n()?,
            "--within-ms" => c.within = Duration::from_millis(n()?),
            "--idle-ms" => c.idle = Duration::from_millis(n()?),
            "--patience-s" => c.patience = Duration::from_secs(n()?),
            "--quiet-ms" => c.quiet = Duration::from_millis(n()?),
            _ => return Err(format!("{key}: not known")),
        }
    }
    c.dir = dir.ok_or("--dir DIR is needed")?;
    let listen = listen.ok_or("--listen ADDR:PORT is needed")?;
    let mut switch = Switch(switch.ok_or("--switch PROGRAM is needed")?);
    let listener = TcpListener::bind(listen).map_err(|e| format!("{listen}: {e}"))?;
    c.run(&listener, &mut switch)
}

fn say(o: &Outcome) {
    let line = |what: &str, cuts: u64| {
        println!(
            "{what:<16} {cuts:>6} cuts count: at most {:.3} % of cuts lose data (95 %)",
            bound(cuts) * 100.0
        );
    };
    match &o.loss {
        Some((cut, said)) => {
            println!("LOST after cut {cut}:");
            for s in said {
                println!("  {s}");
            }
        }
        None => {
            for s in Scene::ALL {
                line(s.name(), o.counted.get(&s).copied().unwrap_or(0));
            }
            line("all", o.total());
            for k in Op::KINDS {
                line(
                    &format!("during a {k}"),
                    o.during.get(k).copied().unwrap_or(0),
                );
            }
        }
    }
    println!("{} cuts count, {} are void", o.total(), o.void);
}

fn main() -> ExitCode {
    let given: Vec<String> = std::env::args().skip(1).collect();
    let outcome = match given.split_first() {
        Some((what, rest)) if what == "run" => run(rest),
        Some((what, [dir])) if what == "judge" => judge_again(Path::new(dir)),
        _ => Err(
            "rig-control run --dir DIR --listen ADDR:PORT --switch PROGRAM [options]\n\
                  rig-control judge DIR"
                .to_owned(),
        ),
    };
    match outcome {
        Ok(o) => {
            say(&o);
            if o.loss.is_none() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("rig-control: {e}");
            ExitCode::from(2)
        }
    }
}
