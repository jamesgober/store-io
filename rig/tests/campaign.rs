//! Whole campaigns: the agent and the controller over a connection, a
//! simulated drive, and a switch that cuts its power while they talk.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use store_io_rig::agent::{Flaw, Scene, Sizes};
use store_io_rig::control::{Campaign, Outcome, Power, judge_again};
use store_io_rig::log::Op;
use store_io_rig::rule::{Counters, Limits, Rails};
use store_io_rig::session::{self, End, Hello};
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
    build: &'static str,
    /// What it does wrong.
    fault: Fault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// Every n-th power cycle is not seen by the drive's counters.
    Misses(u64),
    /// The switch fails once it cut the power this often.
    Switch(u64),
    /// The switch says it cut the power, and did not.
    StaysOn,
    /// The machine keeps running: only the drive lost its power.
    KeepsRunning,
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
            let missed = match self.fault {
                Fault::Misses(every) => n / every,
                _ => 0,
            };
            let start = if matches!(self.fault, Fault::KeepsRunning | Fault::StaysOn) {
                0
            } else {
                n
            };
            let hello = Hello {
                boot: Some(format!("start-{start}")),
                counters: Some(Counters {
                    cycles: n - missed,
                    unsafe_shutdowns: n,
                }),
                build: self.build.to_owned(),
            };
            let Ok(stream) = TcpStream::connect(to) else {
                return;
            };
            match session::run(&site(&self.drive), stream, &hello) {
                Ok(End::Over) => return,
                Ok(End::Again) => {}
                Ok(End::Stopped(_)) | Err(_) => {
                    if self.fault == Fault::StaysOn {
                        // Nothing happened to it: it connects again.
                        continue;
                    }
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

impl Machine {
    fn new(cfg: SimConfig, fault: Fault) -> Self {
        Self {
            drive: SimPlatform::new(cfg),
            down: Mutex::new(false),
            changed: Condvar::new(),
            cycles: AtomicU64::new(0),
            build: "test",
            fault,
        }
    }

    /// Runs `c` against it. The agent's thread ends with the campaign, or
    /// waits for the power for ever.
    fn run(self: &Arc<Self>, c: &Campaign) -> Result<Outcome, String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        let m = Arc::clone(self);
        let agent = std::thread::spawn(move || m.agent(to));
        let outcome = c.run(&listener, &mut &**self);
        if outcome.is_ok() {
            agent.join().unwrap();
        }
        outcome
    }
}

impl Power for &Machine {
    fn cut(&mut self) -> std::io::Result<Option<Rails>> {
        if self.fault != Fault::StaysOn {
            self.drive.with_world(|w| w.cut_power());
        }
        if self.fault == Fault::Switch(self.cycles.load(Ordering::SeqCst)) {
            return Err(std::io::Error::other("the relay is stuck"));
        }
        Ok(Some(Rails {
            // Cut in one step: what is attempted after it is refused.
            fell_in_us: 1,
            left_mv: 120,
        }))
    }

    fn restore(&mut self) -> std::io::Result<()> {
        if self.fault == Fault::StaysOn {
            return Ok(());
        }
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
        during: 1,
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
fn run(c: &Campaign, cfg: SimConfig, fault: Fault) -> Outcome {
    let outcome = Arc::new(Machine::new(cfg, fault)).run(c);
    outcome.unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn test_a_clean_campaign_counts_every_scene() {
    let c = campaign("clean", 1);
    let mut cfg = SimConfig::volatile(1);
    cfg.logical_block = 512;
    let o = run(&c, cfg, Fault::None);
    assert_eq!(o.loss, None);
    assert!(o.total() >= 45, "{o:?}");
    for s in Scene::ALL {
        assert!(o.counted.get(&s) >= Some(&4), "{s:?}: {o:?}");
    }
    for k in Op::KINDS {
        assert!(o.during.get(k) >= Some(&1), "{k}: {o:?}");
    }
    // Anyone with the files comes to the same.
    assert_eq!(judge_again(&c.dir).unwrap(), o);
}

/// Each scene gets its share, however few cuts are asked for in all.
#[test]
fn test_a_scene_s_share_is_asked_for_by_itself() {
    let c = Campaign {
        cuts: 1,
        each: 1,
        during: 0,
        ..campaign("each", 12)
    };
    let o = run(&c, SimConfig::volatile(12), Fault::None);
    assert_eq!(o.loss, None);
    for s in Scene::ALL {
        assert!(o.counted.get(&s) >= Some(&1), "{s:?}: {o:?}");
    }
}

/// What was fixed stays fixed, and a void cut is not made to count.
#[test]
fn test_a_campaign_s_files_cannot_be_bent() {
    let c = Campaign {
        cuts: 3,
        each: 0,
        during: 0,
        ..campaign("bent", 5)
    };
    let o = run(&c, SimConfig::volatile(5), Fault::Misses(2));
    assert!(o.void > 0, "{o:?}");
    let cuts = c.dir.join("cuts.txt");
    let text = std::fs::read_to_string(&cuts).unwrap();
    std::fs::write(&cuts, text.replace(" void ", " counts ")).unwrap();
    assert!(judge_again(&c.dir).is_err());
    std::fs::write(&cuts, &text).unwrap();
    assert_eq!(judge_again(&c.dir).unwrap(), o);
    // What the log does not have, in both places that say it: another kind of
    // change under way, or more of them.
    let entry = text.lines().find(|l| l.contains(" under-way=1 ")).unwrap();
    let n: u64 = entry.split(' ').next().unwrap().parse().unwrap();
    let cut = c.dir.join(format!("{n:05}.cut"));
    let kept = std::fs::read_to_string(&cut).unwrap();
    let (rest, during) = kept.trim_end().rsplit_once(' ').unwrap();
    let (rest, under_way) = rest.rsplit_once(' ').unwrap();
    assert_eq!(under_way, "1");
    let other = ["swap", "recycle"].into_iter().find(|k| *k != during);
    for (many, kind) in [("1", other.unwrap()), ("9", during)] {
        std::fs::write(&cut, format!("{rest} {many} {kind}\n")).unwrap();
        let bent = entry
            .replace(" under-way=1 ", &format!(" under-way={many} "))
            .replace(&format!(" during={during} "), &format!(" during={kind} "));
        assert_ne!(bent, entry);
        std::fs::write(&cuts, text.replace(entry, &bent)).unwrap();
        let said = judge_again(&c.dir).unwrap_err();
        assert!(said.contains("the judge says"), "{said}");
    }
    std::fs::write(&cut, kept).unwrap();
    // The entry is what was noted at the cut.
    let bent = entry.replace(" left-mv=120 ", " left-mv=119 ");
    assert_ne!(bent, entry);
    std::fs::write(&cuts, text.replace(entry, &bent)).unwrap();
    let said = judge_again(&c.dir).unwrap_err();
    assert!(said.contains("the judge says"), "{said}");
    std::fs::write(&cuts, &text).unwrap();
    // The start of a line, the machine gone before its end, says nothing.
    let log = c.dir.join(format!("{n:05}.log"));
    let whole = std::fs::read_to_string(&log).unwrap();
    std::fs::write(&log, format!("{whole}7 try 9")).unwrap();
    assert_eq!(judge_again(&c.dir).unwrap(), o);
    std::fs::write(&log, whole).unwrap();
    // A cut after which nobody looked proves nothing.
    let last = format!("{:05}", text.lines().count());
    let looks = ["found", "seen"].map(|what| c.dir.join(format!("{last}.{what}")));
    let were = looks.clone().map(|f| std::fs::read(f).unwrap());
    for f in &looks {
        std::fs::remove_file(f).unwrap();
    }
    let said = judge_again(&c.dir).unwrap_err();
    assert!(said.contains("the judge says"), "{said}");
    for (f, was) in looks.iter().zip(were) {
        std::fs::write(f, was).unwrap();
    }
    assert_eq!(judge_again(&c.dir).unwrap(), o);

    let mut other = c.clone();
    other.limits.receipt_us += 1;
    let machine = Machine::new(SimConfig::volatile(5), Fault::None);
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
        during: 0,
        ..campaign("void", 2)
    };
    let o = run(&c, SimConfig::volatile(2), Fault::Misses(3));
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
        ("old-copy", SimConfig::power_safe(3), Flaw::OldCopy),
        ("old-open", SimConfig::power_safe(3), Flaw::OldOpen),
    ] {
        let c = Campaign {
            cuts: 100,
            flaw: Some(flaw),
            ..campaign(name, 3)
        };
        let o = run(&c, cfg, Fault::None);
        let (cut, said) = o.loss.clone().expect("the flaw is found");
        assert!(cut <= 100 && !said.is_empty(), "{name}: {o:?}");
        assert_eq!(judge_again(&c.dir).unwrap(), o, "{name}");

        let cuts = c.dir.join("cuts.txt");
        let text = std::fs::read_to_string(&cuts).unwrap();
        let last = text.trim_end().rfind('\n').map_or(0, |i| i + 1);
        // The controller stopped before the entry: the loss stands.
        std::fs::write(&cuts, &text[..last]).unwrap();
        let again = judge_again(&c.dir).unwrap().loss;
        assert_eq!(again, o.loss, "{name}");
        // Not if it stopped before the cut was noted: what was heard is then
        // not known, and neither is whether anything was lost.
        let noted = c.dir.join(format!("{cut:05}.cut"));
        let kept = std::fs::read(&noted).unwrap();
        std::fs::remove_file(&noted).unwrap();
        let said = judge_again(&c.dir).unwrap_err();
        assert!(said.contains("cannot"), "{name}: {said}");
        std::fs::write(&noted, kept).unwrap();
        // And going on does not get past it: no agent is waited for.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let machine = Machine::new(SimConfig::volatile(3), Fault::None);
        let again = c.run(&listener, &mut &machine).unwrap();
        assert_eq!(again.loss, o.loss, "{name}");
        // A verdict changed afterwards does not stand.
        std::fs::write(&cuts, text.replace("LOST", "kept")).unwrap();
        assert!(judge_again(&c.dir).unwrap_err().contains("the judge says"));
    }
}

/// An entry taken out of the middle is missed.
#[test]
fn test_a_missing_entry_is_missed() {
    let c = Campaign {
        cuts: 4,
        each: 0,
        during: 0,
        ..campaign("missing-entry", 6)
    };
    let _outcome = run(&c, SimConfig::volatile(6), Fault::None);
    let cuts = c.dir.join("cuts.txt");
    let text = std::fs::read_to_string(&cuts).unwrap();
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    std::fs::write(&cuts, lines[..lines.len() - 2].concat()).unwrap();
    let said = judge_again(&c.dir).unwrap_err();
    assert!(said.contains("and more came after"), "{said}");
}

/// What was found when a store was looked at once more counts too.
/// So does what was lost before the first cut, once the site was made.
#[test]
fn test_a_loss_found_later_stays_found() {
    for cuts in [0, 4] {
        found_later(cuts);
    }
}

fn found_later(cuts: u64) {
    let c = Campaign {
        cuts,
        each: 0,
        during: 0,
        ..campaign(&format!("later-{cuts}"), 7)
    };
    let machine = Arc::new(Machine::new(SimConfig::volatile(7), Fault::None));
    let o = machine.run(&c).unwrap();
    assert_eq!(o.loss, None);
    // The drive forgets everything between two runs of the controller.
    let other = Arc::new(Machine::new(SimConfig::volatile(7), Fault::None));
    let new = common::site(&other.drive);
    drop(new.create().unwrap());
    let c = Campaign { cuts: 9, ..c };
    let o = other.run(&c).unwrap();
    let (at, _) = o.loss.as_ref().expect("the loss is found");
    assert!(*at >= cuts, "{o:?}");
    assert!(cuts > 0 || *at == 0, "{o:?}");
    assert_eq!(judge_again(&c.dir).unwrap().loss, o.loss);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    assert_eq!(c.run(&listener, &mut &*other).unwrap().loss, o.loss);
}

fn few(name: &str, seed: u64) -> Campaign {
    Campaign {
        cuts: 6,
        each: 0,
        during: 0,
        ..campaign(name, seed)
    }
}

/// The machine must have started anew, or its memory is what is judged.
#[test]
fn test_a_machine_that_kept_running_is_not_judged() {
    let c = few("kept-running", 8);
    let machine = Arc::new(Machine::new(SimConfig::volatile(8), Fault::KeepsRunning));
    let said = machine.run(&c).unwrap_err();
    assert!(said.contains("did not restart"), "{said}");
    assert!(!c.dir.join("00001.found").exists());
}

#[test]
fn test_a_switch_that_does_not_cut_ends_the_campaign() {
    let c = few("stays-on", 9);
    let machine = Arc::new(Machine::new(SimConfig::volatile(9), Fault::StaysOn));
    let said = machine.run(&c).unwrap_err();
    // An agent that says nothing for a moment is taken for one without
    // power, until it says hello from the same start.
    let known = ["goes on though", "did not restart"];
    assert!(known.iter().any(|k| said.contains(k)), "{said}");
}

/// The switch fails, someone turns the machine on by hand, and the
/// campaign goes on: the cut in between is judged and does not count.
#[test]
fn test_a_campaign_goes_on_after_its_switch_failed() {
    let c = few("switch", 10);
    let machine = Arc::new(Machine::new(SimConfig::volatile(10), Fault::Switch(2)));
    let said = machine.run(&c).unwrap_err();
    assert!(said.contains("the relay is stuck"), "{said}");
    assert!(!c.dir.join("00003.cut").exists());
    // The agent's thread of the first run ends for want of a listener.
    (&*machine).restore().unwrap();
    let o = machine.run(&c).unwrap();
    assert_eq!(o.loss, None);
    assert!(o.total() >= 6 && o.void >= 1, "{o:?}");
    assert_eq!(judge_again(&c.dir).unwrap(), o);
}

/// No count carries over to another drive, or to another store-io.
#[test]
fn test_a_campaign_is_for_one_drive_and_one_build() {
    let c = few("one-build", 11);
    let mut machine = Machine::new(SimConfig::volatile(11), Fault::None);
    let machine = {
        let m = Arc::new(machine);
        let _outcome = m.run(&c).unwrap();
        machine = Arc::into_inner(m).unwrap();
        machine.build = "other";
        Arc::new(machine)
    };
    let c = Campaign { cuts: 20, ..c };
    let said = machine.run(&c).unwrap_err();
    assert!(said.contains("not what the campaign began with"), "{said}");
}

/// A drive that is not mounted is not a drive that lost everything.
#[test]
fn test_an_absent_site_is_not_a_loss() {
    let c = few("absent", 12);
    let machine = Arc::new(Machine::new(SimConfig::volatile(12), Fault::None));
    let _outcome = machine.run(&c).unwrap();
    let c = Campaign { cuts: 20, ..c };
    let other = Arc::new(Machine::new(SimConfig::volatile(12), Fault::None));
    let said = other.run(&c).unwrap_err();
    assert!(said.contains("is the drive mounted"), "{said}");
    assert_eq!(judge_again(&c.dir).unwrap().loss, None);
}

/// The controller's machine is started again in the middle.
#[test]
fn test_a_campaign_goes_on_from_its_files() {
    let c = Campaign {
        cuts: 9,
        each: 1,
        during: 0,
        ..campaign("goes-on", 4)
    };
    let machine = Arc::new(Machine::new(SimConfig::volatile(4), Fault::None));
    let mut counted = 0;
    for cuts in [9, 14] {
        let c = Campaign { cuts, ..c.clone() };
        let o = machine.run(&c).unwrap();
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
