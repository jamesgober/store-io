//! Whole campaigns: the agent and the controller over a connection, a
//! simulated drive, and a switch that cuts its power while they talk.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use store_io_rig::agent::{Flaw, Scene, Sizes};
use store_io_rig::control::{Campaign, Outcome, Power, judge_again};
use store_io_rig::rule::{Counters, Limits, Rails};
use store_io_rig::session::{self, End};
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

mod common;
use common::site;

/// The machine under test: its drive, and whether its agent runs.
struct Machine {
    drive: SimPlatform,
    /// The agent stopped, and waits for the power.
    down: Mutex<bool>,
    changed: Condvar,
    cycles: AtomicU64,
    /// Every n-th power cycle is not seen by the drive's counters.
    misses: u64,
}

impl Machine {
    fn wait(&self, down: bool) {
        let mut d = self.down.lock().unwrap();
        while *d != down {
            d = self.changed.wait(d).unwrap();
        }
    }

    fn set(&self, down: bool) {
        *self.down.lock().unwrap() = down;
        self.changed.notify_all();
    }

    /// The agent's program: connects, works, and after a cut waits for the
    /// machine to come up again.
    fn agent(&self, to: SocketAddr) {
        loop {
            let n = self.cycles.load(Ordering::SeqCst);
            let counters = Counters {
                cycles: n - n.checked_div(self.misses).unwrap_or(0),
                unsafe_shutdowns: n,
            };
            let stream = TcpStream::connect(to).unwrap();
            match session::run(&site(&self.drive), stream, Some(counters)) {
                Ok(End::Over) => return,
                Ok(End::Again) => {}
                Ok(End::Stopped(_)) | Err(_) => {
                    if !self.drive.with_world(|w| w.powered_off()) {
                        // The controller gave up.
                        return;
                    }
                    self.set(true);
                    self.wait(false);
                }
            }
        }
    }
}

impl Power for &Machine {
    fn cut(&mut self) -> std::io::Result<Option<Rails>> {
        self.drive.with_world(|w| w.cut_power());
        Ok(Some(Rails {
            fell_in_us: 900,
            left_mv: 120,
        }))
    }

    fn restore(&mut self) -> std::io::Result<()> {
        self.wait(true);
        let _before = self.cycles.fetch_add(1, Ordering::SeqCst);
        self.drive.with_world(|w| w.crash(&CrashMode::Random));
        self.set(false);
        Ok(())
    }
}

fn dir(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _none = std::fs::remove_dir_all(&d);
    d
}

fn campaign(name: &str, seed: u64) -> Campaign {
    Campaign {
        dir: dir(name),
        seed,
        cuts: 45,
        each: 4,
        sizes: Sizes::SMALL,
        flaw: None,
        limits: Limits {
            fall_us: 50_000,
            // The slowest machine this runs on, not a drive's.
            receipt_us: 5_000_000,
        },
        within: Duration::from_millis(12),
        idle: Duration::from_millis(3),
        patience: Duration::from_secs(60),
        quiet: Duration::from_millis(100),
    }
}

/// Runs `c` against a machine with a drive of `cfg`.
fn run(c: &Campaign, cfg: SimConfig, misses: u64) -> Outcome {
    let machine = Arc::new(Machine {
        drive: SimPlatform::new(cfg),
        down: Mutex::new(false),
        changed: Condvar::new(),
        cycles: AtomicU64::new(0),
        misses,
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = listener.local_addr().unwrap();
    let agent = {
        let m = Arc::clone(&machine);
        std::thread::spawn(move || m.agent(to))
    };
    let outcome = c.run(&listener, &mut &*machine);
    let outcome = outcome.unwrap_or_else(|e| panic!("{e}"));
    agent.join().unwrap();
    outcome
}

#[test]
fn test_a_clean_campaign_counts_every_scene() {
    let c = campaign("clean", 1);
    let mut cfg = SimConfig::volatile(1);
    cfg.logical_block = 512;
    let o = run(&c, cfg, 0);
    assert_eq!(o.loss, None);
    assert!(o.total() >= 45, "{o:?}");
    for s in Scene::ALL {
        assert!(o.counted.get(&s) >= Some(&4), "{s:?}: {o:?}");
    }
    // Anyone with the files comes to the same.
    assert_eq!(judge_again(&c.dir).unwrap(), o);
}

/// What was fixed stays fixed, and a void cut is not made to count.
#[test]
fn test_a_campaign_s_files_cannot_be_bent() {
    let c = Campaign {
        cuts: 3,
        each: 0,
        ..campaign("bent", 5)
    };
    let o = run(&c, SimConfig::volatile(5), 2);
    assert!(o.void > 0, "{o:?}");
    let cuts = c.dir.join("cuts.txt");
    let text = std::fs::read_to_string(&cuts).unwrap();
    std::fs::write(&cuts, text.replace(" void ", " counts ")).unwrap();
    assert!(judge_again(&c.dir).is_err());
    std::fs::write(&cuts, text).unwrap();
    assert_eq!(judge_again(&c.dir).unwrap(), o);

    let mut other = c.clone();
    other.limits.receipt_us += 1;
    let machine = Machine {
        drive: SimPlatform::new(SimConfig::volatile(5)),
        down: Mutex::new(false),
        changed: Condvar::new(),
        cycles: AtomicU64::new(0),
        misses: 0,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let said = other.run(&listener, &mut &machine).unwrap_err();
    assert!(said.contains("another campaign is here"), "{said}");
}

/// A cut the drive's counters did not see is void, and one more is made.
#[test]
fn test_a_cut_the_drive_did_not_count_is_void() {
    let c = Campaign {
        cuts: 9,
        each: 1,
        ..campaign("void", 2)
    };
    let o = run(&c, SimConfig::volatile(2), 3);
    assert_eq!(o.loss, None);
    assert!(o.total() >= 9 && o.void >= 3, "{o:?}");
    let cuts = std::fs::read_to_string(c.dir.join("cuts.txt")).unwrap();
    assert!(
        cuts.contains(" void kept | power cycles went from 2 to 2"),
        "{cuts}"
    );
}

#[test]
fn test_a_campaign_with_a_planted_flaw_finds_it_and_keeps_the_proof() {
    for (name, cfg, flaw) in [
        ("no-flush", SimConfig::volatile(3), Flaw::NoFlush),
        ("no-write", SimConfig::power_safe(3), Flaw::NoWrite),
    ] {
        let c = Campaign {
            cuts: 100,
            flaw: Some(flaw),
            ..campaign(name, 3)
        };
        let o = run(&c, cfg, 0);
        let (cut, said) = o.loss.clone().expect("the flaw is found");
        assert!(cut <= 100 && !said.is_empty(), "{name}: {o:?}");
        assert_eq!(judge_again(&c.dir).unwrap(), o, "{name}");

        // A verdict changed afterwards does not stand.
        let cuts = c.dir.join("cuts.txt");
        let text = std::fs::read_to_string(&cuts).unwrap();
        std::fs::write(&cuts, text.replace("LOST", "kept")).unwrap();
        assert!(judge_again(&c.dir).unwrap_err().contains("the judge says"));
    }
}

/// The controller's machine is started again in the middle.
#[test]
fn test_a_campaign_goes_on_from_its_files() {
    let c = Campaign {
        cuts: 9,
        each: 1,
        ..campaign("goes-on", 4)
    };
    let machine = Arc::new(Machine {
        drive: SimPlatform::new(SimConfig::volatile(4)),
        down: Mutex::new(false),
        changed: Condvar::new(),
        cycles: AtomicU64::new(0),
        misses: 0,
    });
    let mut counted = 0;
    for cuts in [9, 14] {
        let c = Campaign { cuts, ..c.clone() };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        let agent = {
            let m = Arc::clone(&machine);
            std::thread::spawn(move || m.agent(to))
        };
        let o = c.run(&listener, &mut &*machine).unwrap();
        agent.join().unwrap();
        assert_eq!(o.loss, None);
        assert!(o.total() >= cuts && o.total() > counted, "{o:?}");
        counted = o.total();
        assert_eq!(judge_again(&c.dir).unwrap(), o);
        // The entry of the last cut is lost with the controller: it is void.
        let path = c.dir.join("cuts.txt");
        let text = std::fs::read_to_string(&path).unwrap();
        let keep = text.trim_end().rfind('\n').unwrap() + 1;
        std::fs::write(&path, &text[..keep]).unwrap();
    }
}
