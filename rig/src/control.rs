//! The controller: orders the agent, cuts the power, keeps the log, judges.
//!
//! All of a campaign is in one directory of plain files. Session 0 makes
//! the site and is not cut; every later one ends in a cut.
//!
//! - `campaign.txt`: what was fixed before the first cut.
//! - `00012.log`: what the agent said it did ([`crate::log`]), each attempt
//!   in the file before it was made.
//! - `00012.found`: what a reader found after it ([`crate::wire`]), before
//!   anything wrote to the store.
//! - `00012.seen`: what a writer found next.
//! - `cuts.txt`: a line for each cut: its orders, what was measured,
//!   whether it counts, and the verdict.
//!
//! [`replay`] judges it all again from these files alone.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::agent::{Draw, Flaw, Scene, Sizes};
use crate::log::{Event, parse, parse_line};
use crate::model::{Model, Seen};
use crate::rule::{Counters, Facts, Limits, Rails, void};
use crate::wire::{SeenReader, parse_seen, seen_text};

/// The switch in the drive's supply.
pub trait Power: Send {
    /// Cuts the power and says what the rails did.
    ///
    /// # Errors
    ///
    /// The switch failed: the campaign stops.
    fn cut(&mut self) -> std::io::Result<Option<Rails>>;

    /// Turns the power back on. Called once nothing more is heard of the
    /// agent.
    ///
    /// # Errors
    ///
    /// The switch failed: the campaign stops.
    fn restore(&mut self) -> std::io::Result<()>;
}

/// What a campaign is, fixed before its first cut.
#[derive(Debug, Clone)]
pub struct Campaign {
    /// Where its files go.
    pub dir: PathBuf,
    /// Every order is drawn from it.
    pub seed: u64,
    /// Cuts that must count, over all scenes.
    pub cuts: u64,
    /// Cuts that must count in each scene.
    pub each: u64,
    pub sizes: Sizes,
    pub flaw: Option<Flaw>,
    pub limits: Limits,
    /// The power goes at most this long after the first change.
    pub within: Duration,
    /// The longest an idle scene waits.
    pub idle: Duration,
    /// The agent must say something this soon, a reboot included.
    pub patience: Duration,
    /// Nothing heard for this long after a cut: nothing more comes.
    pub quiet: Duration,
}

/// What a campaign came to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Cuts that count, by scene.
    pub counted: BTreeMap<Scene, u64>,
    /// Cuts that do not.
    pub void: u64,
    /// The cut after which something was missing, and what.
    pub loss: Option<(u64, Vec<String>)>,
}

impl Outcome {
    /// Cuts that count.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.counted.values().sum()
    }
}

/// A campaign as its files leave it.
#[derive(Debug, Default)]
struct State {
    model: Model,
    /// The next session.
    next: u64,
    outcome: Outcome,
    /// The session whose store was not looked at yet.
    pending: Option<Cut>,
}

#[derive(Debug, Clone)]
struct Cut {
    scene: Scene,
    seed: u64,
    facts: Facts,
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn path(dir: &Path, n: u64, what: &str) -> PathBuf {
    dir.join(format!("{n:05}.{what}"))
}

/// A line of the agent's, or that none came in time.
enum Heard {
    Line(String),
    Nothing,
    Closed,
}

/// The agent's connection, read without ever losing half a line.
struct Agent {
    from: BufReader<TcpStream>,
    half: Vec<u8>,
}

impl Agent {
    fn new(stream: TcpStream) -> std::io::Result<Self> {
        // Accepted from a listener that does not wait: this one does.
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        Ok(Self {
            from: BufReader::new(stream),
            half: Vec::new(),
        })
    }

    fn hear(&mut self, wait: Duration) -> std::io::Result<Heard> {
        // Zero would mean for ever.
        let wait = wait.max(Duration::from_millis(1));
        self.from.get_ref().set_read_timeout(Some(wait))?;
        match self.from.read_until(b'\n', &mut self.half) {
            Ok(_) if self.half.last() == Some(&b'\n') => {
                let mut line = std::mem::take(&mut self.half);
                let _end = line.pop();
                String::from_utf8(line)
                    .map(Heard::Line)
                    .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))
            }
            // Half a line is an attempt never confirmed, so never made, or
            // a receipt nobody heard.
            Ok(_) => Ok(Heard::Closed),
            Err(e) => match e.kind() {
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted => {
                    Ok(Heard::Nothing)
                }
                // The other end's power went.
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => Ok(Heard::Closed),
                _ => Err(e),
            },
        }
    }

    fn say(&mut self, line: &str) -> Result<(), String> {
        let sent = self
            .from
            .get_mut()
            .write_all(format!("{line}\n").as_bytes());
        sent.map_err(|e| format!("the agent went away: {e}"))
    }
}

impl Campaign {
    /// Runs the campaign, or goes on with the one in its directory, until
    /// enough cuts count or something is missing.
    ///
    /// # Errors
    ///
    /// The switch, the connection or a file failed, or the agent stopped
    /// though the power was on. Run it again to go on.
    pub fn run(&self, listener: &TcpListener, power: &mut impl Power) -> Result<Outcome, String> {
        std::fs::create_dir_all(&self.dir).map_err(text)?;
        let fixed = self.fixed();
        let kept = self.dir.join("campaign.txt");
        match read(&kept)? {
            None => keep(&kept, &fixed)?,
            Some(was) if was == fixed => {}
            Some(was) => {
                return Err(format!(
                    "another campaign is here:\n{was}this one:\n{fixed}"
                ));
            }
        }
        let mut state = replay(&self.dir)?;
        listener.set_nonblocking(true).map_err(text)?;
        while state.outcome.loss.is_none() {
            let mut agent = self.accept(listener)?;
            let hello = self.line(&mut agent)?;
            let counters = hello_counters(&hello).ok_or_else(|| format!("odd hello: {hello}"))?;
            if state.next == 0 {
                self.make(&mut agent, &mut state)?;
                continue;
            }
            if let Some(cut) = &mut state.pending {
                cut.facts.after = counters;
            }
            if !self.look(&mut agent, &mut state)? {
                break;
            }
            self.cut(agent, &mut state, counters, power)?;
        }
        Ok(state.outcome)
    }

    /// What must stay as it is from the first cut to the last. How many cuts
    /// are wanted may grow.
    fn fixed(&self) -> String {
        format!(
            "seed {}\nsizes {}\nflaw {}\nfall-us {}\nreceipt-us {}\nwithin-us {}\nidle-ms {}\n",
            self.seed,
            self.sizes.name(),
            self.flaw.map_or("-", Flaw::name),
            self.limits.fall_us,
            self.limits.receipt_us,
            self.within.as_micros(),
            self.idle.as_millis()
        )
    }

    fn accept(&self, listener: &TcpListener) -> Result<Agent, String> {
        let since = Instant::now();
        loop {
            match listener.accept() {
                Ok((stream, _)) => return Agent::new(stream).map_err(text),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("no connection: {e}")),
            }
            if since.elapsed() > self.patience {
                return Err("the agent did not come back".to_owned());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn line(&self, agent: &mut Agent) -> Result<String, String> {
        match agent.hear(self.patience).map_err(text)? {
            Heard::Line(l) => match l.strip_prefix("stopped ") {
                Some(why) => Err(format!("the agent stopped with the power on: {why}")),
                None => Ok(l),
            },
            Heard::Nothing => Err("the agent says nothing".to_owned()),
            Heard::Closed => Err("the agent went away".to_owned()),
        }
    }

    fn seen(&self, agent: &mut Agent) -> Result<Seen, String> {
        let mut reader = SeenReader::default();
        loop {
            if let Some(seen) = reader.line(&self.line(agent)?)? {
                return Ok(seen);
            }
        }
    }

    fn make(&self, agent: &mut Agent, state: &mut State) -> Result<(), String> {
        let mut log = Log::new(&self.dir, 0)?;
        agent.say(&format!("make {}", self.sizes.name()))?;
        let mut reader = SeenReader::default();
        let seen = loop {
            let l = self.line(agent)?;
            if l.starts_with(|c: char| c.is_ascii_digit()) {
                if log.take(&l, &mut state.model)? {
                    agent.say("k")?;
                }
            } else if let Some(seen) = reader.line(&l)? {
                break seen;
            }
        };
        let said = state.model.judge(&seen);
        if !said.is_empty() {
            return Err(format!("the site was not made: {said:?}"));
        }
        state.model.settle(&seen);
        keep(&path(&self.dir, 0, "found"), &seen_text(&seen))?;
        keep(&path(&self.dir, 0, "seen"), &seen_text(&seen))?;
        state.next = 1;
        agent.say("again")
    }

    /// Has the agent look at what the last cut left. False: the campaign is
    /// over.
    fn look(&self, agent: &mut Agent, state: &mut State) -> Result<bool, String> {
        let last = state.next - 1;
        let mut draw = Draw::new(self.seed ^ state.next.rotate_left(32));
        agent.say(&format!("look {}", self.sizes.name()))?;
        let found = self.seen(agent)?;
        // Kept before it is judged. A session looked at twice (the controller
        // was started again) keeps what was found first.
        let first = path(&self.dir, last, "found");
        if !first.exists() {
            keep(&first, &seen_text(&found))?;
        }
        let mut said = state.model.judge(&found);
        if said.is_empty() {
            state.model.settle(&found);
            agent.say(["open", "finish"][draw.below(2) as usize])?;
            let seen = self.seen(agent)?;
            said = state.model.judge(&seen);
            keep(&path(&self.dir, last, "seen"), &seen_text(&seen))?;
        }
        if let Some(cut) = state.pending.take() {
            self.count(last, &cut, &said, &mut state.outcome)?;
        } else if !said.is_empty() {
            state.outcome.loss = Some((last, said));
        }
        let o = &state.outcome;
        let enough = o.total() >= self.cuts
            && Scene::ALL
                .iter()
                .all(|s| o.counted.get(s).copied().unwrap_or(0) >= self.each);
        if o.loss.is_some() || enough {
            agent.say("stop")?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Enters a cut that was looked at.
    fn count(
        &self,
        n: u64,
        cut: &Cut,
        said: &[String],
        outcome: &mut Outcome,
    ) -> Result<(), String> {
        let f = &cut.facts;
        let why = void(f, self.limits);
        let mut l = format!("{n} scene={} seed={}", cut.scene.name(), cut.seed);
        let mut put = |k: &str, v: Option<u64>| {
            let v = v.map_or_else(|| "-".to_owned(), |v| v.to_string());
            let _ok = write!(l, " {k}={v}");
        };
        put("fell-in-us", f.rails.map(|r| r.fell_in_us));
        put("left-mv", f.rails.map(|r| r.left_mv));
        put("cycles-before", f.before.map(|c| c.cycles));
        put("cycles-after", f.after.map(|c| c.cycles));
        put("unsafe-before", f.before.map(|c| c.unsafe_shutdowns));
        put("unsafe-after", f.after.map(|c| c.unsafe_shutdowns));
        put("since-receipt-us", f.since_receipt_us);
        put("under-way", Some(f.under_way));
        let verdict = if said.is_empty() { "kept" } else { "LOST" };
        let counts = if why.is_empty() { "counts" } else { "void" };
        let _ok = writeln!(l, " {counts} {verdict} | {}", why.join("; "));
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("cuts.txt"))
            .map_err(text)?;
        file.write_all(l.as_bytes()).map_err(text)?;
        file.sync_all().map_err(text)?;
        enter(outcome, n, cut.scene, why.is_empty(), said);
        Ok(())
    }

    /// One session of writing, ended by a cut.
    fn cut(
        &self,
        mut agent: Agent,
        state: &mut State,
        before: Option<Counters>,
        power: &mut impl Power,
    ) -> Result<(), String> {
        let n = state.next;
        let mut draw = Draw::new(self.seed ^ n);
        // The scene furthest behind, by the draw among equals: each gets
        // its share however many cuts are void.
        let count = |s: &Scene| state.outcome.counted.get(s).copied().unwrap_or(0);
        let least = Scene::ALL.iter().map(count).min().unwrap_or(0);
        let behind: Vec<Scene> = Scene::ALL
            .into_iter()
            .filter(|s| count(s) == least)
            .collect();
        let scene = behind[draw.below(behind.len() as u64) as usize];
        let seed = draw.below(u64::MAX);
        let after = Duration::from_micros(draw.below(self.within.as_micros() as u64 + 1));

        let mut log = Log::new(&self.dir, n)?;
        let mut order = format!(
            "work {} {seed} {} {} {}",
            state.model.next_id(),
            scene.name(),
            self.flaw.map_or("-", Flaw::name),
            self.idle.as_millis()
        );
        for (name, end) in state.model.tails() {
            let _ok = write!(order, " {name} {end}");
        }
        agent.say(&order)?;
        state.next = n + 1;

        let model = &mut state.model;
        let began = Instant::now();
        let mut at: Option<Instant> = None;
        let mut receipt: Option<Instant> = None;
        let mut since_receipt_us = None;
        let rails = std::thread::scope(|s| {
            let mut power = Some(power);
            let mut cutting = None;
            let mut quiet = Instant::now();
            loop {
                let now = Instant::now();
                if at.is_some_and(|at| now >= at) {
                    if let Some(p) = power.take() {
                        since_receipt_us = receipt.map(|r| (now - r).as_micros() as u64);
                        // On a thread of its own: the agent is answered
                        // until the power is gone, or its writes would end
                        // before it.
                        cutting = Some(s.spawn(move || {
                            let rails = p.cut();
                            (p, rails)
                        }));
                    }
                }
                let wait = match at {
                    Some(at) if cutting.is_none() => at.saturating_duration_since(now),
                    _ => Duration::from_millis(20),
                };
                match agent.hear(wait).map_err(text)? {
                    Heard::Line(l) if l.starts_with("stopped ") => {
                        if cutting.is_none() {
                            return Err(format!("with the power on, the agent {l}"));
                        }
                        break;
                    }
                    Heard::Line(l) => {
                        let _first = at.get_or_insert_with(|| Instant::now() + after);
                        quiet = Instant::now();
                        if log.take(&l, model)? {
                            // The power may be gone.
                            let _unheard = agent.say("k");
                        } else {
                            receipt = Some(quiet);
                        }
                    }
                    Heard::Closed if cutting.is_none() => {
                        return Err("the agent went away with the power on".to_owned());
                    }
                    Heard::Closed => break,
                    Heard::Nothing => match &cutting {
                        Some(c) if c.is_finished() && quiet.elapsed() > self.quiet => break,
                        None if at.is_none() && began.elapsed() > self.patience + self.idle => {
                            return Err("the agent does not start".to_owned());
                        }
                        _ => {}
                    },
                }
            }
            drop(agent);
            let cutting = cutting.ok_or("no cut was made")?;
            let (power, rails) = cutting.join().map_err(|_| "the switch panicked")?;
            let rails = rails.map_err(|e| format!("the switch: {e}"))?;
            let on = power.restore();
            on.map_err(|e| format!("the switch: {e}"))?;
            Ok::<_, String>(rails)
        })?;
        state.pending = Some(Cut {
            scene,
            seed,
            facts: Facts {
                rails,
                before,
                after: None,
                since_receipt_us,
                under_way: state.model.under_way().count() as u64,
            },
        });
        Ok(())
    }
}

fn hello_counters(hello: &str) -> Option<Option<Counters>> {
    match hello.split(' ').collect::<Vec<_>>()[..] {
        ["hello", "-", "-"] => Some(None),
        ["hello", cycles, unsafe_shutdowns] => Some(Some(Counters {
            cycles: cycles.parse().ok()?,
            unsafe_shutdowns: unsafe_shutdowns.parse().ok()?,
        })),
        _ => None,
    }
}

fn enter(outcome: &mut Outcome, n: u64, scene: Scene, counts: bool, said: &[String]) {
    // A loss counts whatever else is said of its cut.
    if !said.is_empty() {
        outcome.loss = Some((n, said.to_vec()));
    }
    if counts {
        *outcome.counted.entry(scene).or_default() += 1;
    } else {
        outcome.void += 1;
    }
}

/// Writes a file whole: under its name there is all of it or none.
fn keep(path: &Path, text_of: &str) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    let mut file = File::create(&tmp).map_err(text)?;
    file.write_all(text_of.as_bytes()).map_err(text)?;
    file.sync_all().map_err(text)?;
    std::fs::rename(&tmp, path).map_err(text)
}

/// The log of one session, being written.
struct Log {
    file: File,
    lines: u64,
}

impl Log {
    fn new(dir: &Path, n: u64) -> Result<Self, String> {
        let file = File::create(path(dir, n, "log")).map_err(text)?;
        Ok(Self { file, lines: 0 })
    }

    /// Keeps a line and has `model` follow it. True for an attempt, which
    /// is then answered.
    fn take(&mut self, l: &str, model: &mut Model) -> Result<bool, String> {
        let l = format!("{l}\n");
        let e = parse_line(&l, self.lines)?;
        self.file.write_all(l.as_bytes()).map_err(text)?;
        self.lines += 1;
        model.follow(&e)?;
        Ok(matches!(e, Event::Try { .. }))
    }
}

/// A campaign's outcome from its files alone: every log followed, every
/// look judged again, against what `cuts.txt` says.
///
/// # Errors
///
/// A file is missing or damaged, or its verdict is not the judge's.
pub fn judge_again(dir: &Path) -> Result<Outcome, String> {
    replay(dir).map(|s| s.outcome)
}

fn read(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The limits a campaign's directory says were fixed.
fn limits(dir: &Path) -> Result<Limits, String> {
    let fixed = read(&dir.join("campaign.txt"))?.ok_or("no campaign.txt")?;
    let value = |key: &str| {
        let line = fixed.lines().find_map(|l| l.strip_prefix(key));
        line.and_then(|v| v.trim().parse().ok())
            .ok_or_else(|| format!("campaign.txt: no {key}"))
    };
    Ok(Limits {
        fall_us: value("fall-us ")?,
        receipt_us: value("receipt-us ")?,
    })
}

fn replay(dir: &Path) -> Result<State, String> {
    let limits = limits(dir)?;
    let mut state = State::default();
    let entries = read(&dir.join("cuts.txt"))?.unwrap_or_default();
    let mut entries = entries.lines();
    loop {
        let n = state.next;
        let at = |e: String| format!("session {n}: {e}");
        let Some(log) = read(&path(dir, n, "log"))? else {
            break;
        };
        // The making is done again if it did not end.
        if n == 0 && !path(dir, 0, "seen").exists() {
            break;
        }
        // A last line cut short was never answered.
        let whole = log.rfind('\n').map_or(0, |i| i + 1);
        for e in parse(&log[..whole]).map_err(at)? {
            state.model.follow(&e).map_err(at)?;
        }
        state.next += 1;
        let under_way = state.model.under_way().count() as u64;
        let mut said = Vec::new();
        let mut looked = 0;
        for what in ["found", "seen"] {
            let Some(t) = read(&path(dir, n, what))? else {
                break;
            };
            let seen = parse_seen(&t).map_err(at)?;
            said = state.model.judge(&seen);
            looked += 1;
            if !said.is_empty() {
                break;
            }
            state.model.settle(&seen);
        }
        if n == 0 {
            if looked < 2 || !said.is_empty() {
                return Err(format!("the site was not made: {said:?}"));
            }
            continue;
        }
        let Some(entry) = entries.next() else {
            // The controller stopped before this cut was entered.
            state.pending = Some(Cut {
                scene: Scene::Idle,
                seed: 0,
                facts: Facts {
                    rails: None,
                    before: None,
                    after: None,
                    since_receipt_us: None,
                    under_way,
                },
            });
            break;
        };
        let e = read_entry(entry).ok_or_else(|| format!("cuts.txt: {entry:?}"))?;
        // Asked again, not believed: what was missing, and whether it counts.
        let counts = void(&e.facts, limits).is_empty();
        if e.number != n
            || e.facts.under_way != under_way
            || e.counts != counts
            || e.lost == said.is_empty()
            || (looked < 2 && !e.lost)
        {
            return Err(format!(
                "session {n}: the judge says {said:?}, cuts.txt says {entry:?}"
            ));
        }
        enter(&mut state.outcome, n, e.scene, counts, &said);
    }
    match entries.next() {
        Some(entry) => Err(format!("cuts.txt has a cut with no log: {entry:?}")),
        None => Ok(state),
    }
}

/// A line of `cuts.txt`.
struct Entry {
    number: u64,
    scene: Scene,
    facts: Facts,
    counts: bool,
    lost: bool,
}

fn read_entry(entry: &str) -> Option<Entry> {
    let (facts, _why) = entry.split_once(" | ")?;
    let words: Vec<&str> = facts.split(' ').collect();
    let [number, scene, _seed, facts @ .., counts, verdict] = &words[..] else {
        return None;
    };
    const KEYS: [&str; 8] = [
        "fell-in-us",
        "left-mv",
        "cycles-before",
        "cycles-after",
        "unsafe-before",
        "unsafe-after",
        "since-receipt-us",
        "under-way",
    ];
    if facts.len() != KEYS.len() {
        return None;
    }
    let mut v = [None; KEYS.len()];
    for ((v, key), word) in v.iter_mut().zip(KEYS).zip(facts) {
        *v = match word.strip_prefix(key)?.strip_prefix('=')? {
            "-" => None,
            n => Some(n.parse::<u64>().ok()?),
        };
    }
    let counters = |cycles: Option<u64>, unsafe_shutdowns: Option<u64>| {
        Some(Counters {
            cycles: cycles?,
            unsafe_shutdowns: unsafe_shutdowns?,
        })
    };
    let rails = |fell_in_us: Option<u64>, left_mv: Option<u64>| {
        Some(Rails {
            fell_in_us: fell_in_us?,
            left_mv: left_mv?,
        })
    };
    Some(Entry {
        number: number.parse().ok()?,
        scene: Scene::named(scene.strip_prefix("scene=")?)?,
        facts: Facts {
            rails: rails(v[0], v[1]),
            before: counters(v[2], v[4]),
            after: counters(v[3], v[5]),
            since_receipt_us: v[6],
            under_way: v[7]?,
        },
        counts: match *counts {
            "counts" => true,
            "void" => false,
            _ => return None,
        },
        lost: match *verdict {
            "kept" => false,
            "LOST" => true,
            _ => return None,
        },
    })
}
