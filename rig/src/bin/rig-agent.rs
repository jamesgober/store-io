//! The agent: runs on the machine whose drive loses its power, started at
//! every boot.
//!
//! ```text
//! rig-agent --root DIR --to HOST:PORT [--counters PROGRAM] [--boot PROGRAM]
//! ```
//!
//! `DIR` is a directory on the drive, not the place it is mounted at: until
//! it is there the drive is not, and the agent waits.
//!
//! `PROGRAM` prints the drive's power cycles and unsafe shutdowns, two
//! numbers. `--boot`'s prints a word that is another one after every start
//! of the machine; without it the system is asked. The agent ends with 0 once the campaign is over, and otherwise when
//! its writing stopped or the controller went away: start it again.

use std::hash::{DefaultHasher, Hasher};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Duration;

use store_io_engine::StoreOptions;
use store_io_rig::agent::Site;
use store_io_rig::rule::Counters;
use store_io_rig::session::{End, Hello, run};

#[cfg(unix)]
type Plat = store_io_posix::PosixPlatform;
#[cfg(windows)]
type Plat = store_io_win::WinPlatform;

struct Args {
    root: PathBuf,
    to: String,
    counters: Option<String>,
    boot: Option<String>,
}

fn args() -> Result<Args, String> {
    let (mut root, mut to, mut counters, mut boot) = (None, None, None, None);
    let mut given = std::env::args().skip(1);
    while let Some(key) = given.next() {
        let value = given.next().ok_or_else(|| format!("{key}: no value"))?;
        match key.as_str() {
            "--root" => root = Some(PathBuf::from(value)),
            "--to" => to = Some(value),
            "--counters" => counters = Some(value),
            "--boot" => boot = Some(value),
            _ => return Err(format!("{key}: not known")),
        }
    }
    Ok(Args {
        root: root.ok_or("--root DIR is needed")?,
        to: to.ok_or("--to HOST:PORT is needed")?,
        counters,
        boot,
    })
}

/// The last word `program` prints. No word is an error.
fn word(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    let said = String::from_utf8_lossy(&out.stdout);
    match said.split_whitespace().last() {
        Some(w) if out.status.success() => Ok(w.to_owned()),
        _ => Err(format!("{program}: {}, {said:?}", out.status)),
    }
}

/// Another word after every start of the machine. `None`: this system does
/// not say, and no cut can count.
fn boot() -> Result<Option<String>, String> {
    let said = if cfg!(target_os = "linux") {
        word("cat", &["/proc/sys/kernel/random/boot_id"])
    } else if cfg!(target_os = "macos") {
        word("/usr/sbin/sysctl", &["-n", "kern.bootsessionuuid"])
    } else if cfg!(windows) {
        let key = r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management\PrefetchParameters";
        word("reg", &["query", key, "/v", "BootId"])
    } else {
        return Ok(None);
    };
    said.map(Some)
}

/// This program, told from any other build of it.
fn build() -> Result<String, String> {
    let exe = std::env::current_exe().and_then(std::fs::read);
    let mut h = DefaultHasher::new();
    h.write(&exe.map_err(|e| format!("this program's file: {e}"))?);
    Ok(format!("{:016x}", h.finish()))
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
    if !site.root.is_dir() {
        eprintln!("rig-agent: waiting for {}", site.root.display());
        while !site.root.is_dir() {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let boot = match &a.boot {
        Some(program) => Some(word(program, &[])?),
        None => boot()?,
    };
    let build = build()?;
    loop {
        let hello = Hello {
            boot: boot.clone(),
            counters: a.counters.as_deref().map(counters).transpose()?,
            build: build.clone(),
        };
        let Ok(stream) = TcpStream::connect(&a.to) else {
            // The network comes up after the agent does.
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        match run(&site, stream, &hello) {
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
