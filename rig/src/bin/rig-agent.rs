//! The agent: runs on the machine whose drive loses its power, started at
//! every boot.
//!
//! ```text
//! rig-agent --root DIR --to HOST:PORT [--counters PROGRAM]
//! ```
//!
//! `PROGRAM` prints the drive's power cycles and unsafe shutdowns, two
//! numbers. It ends with 0 once the campaign is over, and otherwise when
//! its writing stopped or the controller went away: start it again.

use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Duration;

use store_io_engine::StoreOptions;
use store_io_rig::agent::Site;
use store_io_rig::rule::Counters;
use store_io_rig::session::{End, run};

#[cfg(unix)]
type Plat = store_io_posix::PosixPlatform;
#[cfg(windows)]
type Plat = store_io_win::WinPlatform;

struct Args {
    root: PathBuf,
    to: String,
    counters: Option<String>,
}

fn args() -> Result<Args, String> {
    let (mut root, mut to, mut counters) = (None, None, None);
    let mut given = std::env::args().skip(1);
    while let Some(key) = given.next() {
        let value = given.next().ok_or_else(|| format!("{key}: no value"))?;
        match key.as_str() {
            "--root" => root = Some(PathBuf::from(value)),
            "--to" => to = Some(value),
            "--counters" => counters = Some(value),
            _ => return Err(format!("{key}: not known")),
        }
    }
    Ok(Args {
        root: root.ok_or("--root DIR is needed")?,
        to: to.ok_or("--to HOST:PORT is needed")?,
        counters,
    })
}

fn counters(program: &str) -> Result<Counters, String> {
    let out = Command::new(program)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let numbers: Vec<u64> = said.split_whitespace().flat_map(str::parse).collect();
    match numbers[..] {
        [cycles, unsafe_shutdowns] if out.status.success() => Ok(Counters {
            cycles,
            unsafe_shutdowns,
        }),
        _ => Err(format!("{program}: {}, {said:?}", out.status)),
    }
}

fn work() -> Result<(), String> {
    let a = args()?;
    let site = Site {
        platform: Plat::new(),
        root: a.root,
        // The caller's word is not taken for the drive: what the campaign
        // proves is store-io as anyone would open it.
        opts: StoreOptions::default(),
    };
    std::fs::create_dir_all(&site.root).map_err(|e| format!("{}: {e}", site.root.display()))?;
    loop {
        let counters = a.counters.as_deref().map(counters).transpose()?;
        let Ok(stream) = TcpStream::connect(&a.to) else {
            // The network comes up after the agent does.
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        match run(&site, stream, counters) {
            Ok(End::Again) => {}
            Ok(End::Over) => return Ok(()),
            Ok(End::Stopped(why)) => return Err(format!("stopped: {why:?}")),
            Err(e) => return Err(format!("the connection: {e}")),
        }
    }
}

fn main() -> ExitCode {
    match work() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rig-agent: {e}");
            ExitCode::FAILURE
        }
    }
}
