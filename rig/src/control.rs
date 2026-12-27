//! The controller: orders the agent, cuts the power, keeps the log, judges.
//!
//! All of a campaign is in one directory of plain files. Session 0 makes
//! the site and is not cut; every later one ends in a cut.
//!
//! - `campaign.txt`: what was fixed before the first cut; `drive.txt`: the
//!   drive, system and agent the first cut was made with.
//! - `00012.order`: what the agent was told, and what is known before.
//! - `00012.log`: what the agent said it did ([`crate::log`]), each attempt
//!   in the file before it was made.
//! - `00012.cut`: what was measured. There only once the log is whole.
//! - `00012.found`: what a reader found after it ([`crate::wire`]), before
//!   anything wrote to a store.
//! - `00012.seen`: what a writer found next.
//! - `00012.again`: what was found when it was looked at once more, the
//!   controller having been started again.
//! - `cuts.txt`: a line for each cut: its orders, what was measured,
//!   whether it counts, and the verdict.
//!
//! [`judge_again`] judges it all from these files alone.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use crate::agent::{Draw, Flaw, Scene, Sizes};
use crate::log::{Event, Op, parse, parse_line};
use crate::model::{Model, Seen};
use crate::rule::{Counters, Facts, Limits, Rails, void};
use crate::session::Hello;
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
    /// Cuts that must count for each of [`Op::KINDS`], the change under way
    /// when the power went.
    pub during: u64,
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
    /// Cuts that count, by each kind of change they interrupted.
    pub during: BTreeMap<String, u64>,
    /// Cuts that do not count.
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
    /// The machine's start before it.
    boot: Option<String>,
    facts: Facts,
    /// The kinds of change it interrupted.
    during: BTreeSet<String>,
    /// Its log is whole: without that nothing found can be called lost.
    whole: bool,
}

/// Numbers left out after a log that may have lost its end.
const SKIP: u64 = 1 << 20;
/// The longest line heard.
const LINE: u64 = 1 << 20;

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn path(dir: &Path, n: u64, what: &str) -> PathBuf {
    dir.join(format!("{n:05}.{what}"))
}

/// A line of the agent's, or that none came in time.
enum Heard {
    /// The line, and when it came.
    Line(String, Instant),
    Nothing,
    Closed,
}

/// The agent's connection. A thread reads it and only reads: a read that
/// times out may lose what came at that moment (Windows says so).
struct Agent {
    to: TcpStream,
    lines: Receiver<std::io::Result<(String, Instant)>>,
}

/// Every whole line until the other end is gone. Half a line is an attempt
/// never confirmed, so never made, or a receipt nobody heard.
fn read_lines(from: TcpStream, lines: &SyncSender<std::io::Result<(String, Instant)>>) {
    let mut from = BufReader::new(from);
    loop {
        let mut line = Vec::new();
        let read = from.by_ref().take(LINE).read_until(b'\n', &mut line);
        let at = Instant::now();
        let odd = |e| std::io::Error::new(ErrorKind::InvalidData, e);
        let said = match read {
            Ok(_) if line.pop() == Some(b'\n') => String::from_utf8(line)
                .map(|l| (l, at))
                .map_err(|e| odd(e.to_string())),
            Ok(n) if n as u64 >= LINE => Err(odd("an endless line".to_owned())),
            Ok(_) => return,
            // The other end's power went.
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ) =>
            {
                return;
            }
            Err(e) => Err(e),
        };
        let over = said.is_err();
        if lines.send(said).is_err() || over {
            return;
        }
    }
}

impl Agent {
    fn new(to: TcpStream) -> std::io::Result<Self> {
        // Accepted from a listener that does not wait: this one does.
        to.set_nonblocking(false)?;
        to.set_nodelay(true)?;
        let from = to.try_clone()?;
        let (tx, lines) = sync_channel(1024);
        let _reader = std::thread::Builder::new().spawn(move || read_lines(from, &tx))?;
        Ok(Self { to, lines })
    }

    fn hear(&mut self, wait: Duration) -> std::io::Result<Heard> {
        match self.lines.recv_timeout(wait) {
            Ok(said) => said.map(|(line, at)| Heard::Line(line, at)),
            Err(RecvTimeoutError::Timeout) => Ok(Heard::Nothing),
            Err(RecvTimeoutError::Disconnected) => Ok(Heard::Closed),
        }
    }

    fn say(&mut self, line: &str) -> Result<(), String> {
        let sent = self.to.write_all(format!("{line}\n").as_bytes());
        sent.map_err(|e| format!("the agent went away: {e}"))
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        // Ends the reader too.
        let _gone = self.to.shutdown(Shutdown::Both);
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
            let hello = Hello::parse(&hello).ok_or_else(|| format!("odd hello: {hello}"))?;
            if state.next == 0 {
                self.make(&mut agent, &mut state)?;
                continue;
            }
            if let Some(cut) = &mut state.pending {
                cut.facts.after = hello.counters;
                cut.facts.restarted = match (&cut.boot, &hello.boot) {
                    (Some(was), Some(is)) => Some(was != is),
                    _ => None,
                };
                if cut.whole && cut.facts.restarted == Some(false) {
                    return Err("the machine did not restart after the cut: what it shows \
                                may be its own memory. Restart it, then run this again"
                        .to_owned());
                }
            }
            if !self.look(&mut agent, &mut state, &hello)? {
                break;
            }
            self.cut(agent, &mut state, &hello, power)?;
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
            Heard::Line(l, _) => match l.strip_prefix("stopped ") {
                Some(why) => Err(format!("the agent stopped with the power on: {why}")),
                None => Ok(l),
            },
            Heard::Nothing => Err("the agent says nothing".to_owned()),
            Heard::Closed => Err("the agent went away".to_owned()),
        }
    }

    fn seen(&self, agent: &mut Agent) -> Result<Seen, String> {
        self.rest(agent, SeenReader::default())
    }

    fn rest(&self, agent: &mut Agent, mut reader: SeenReader) -> Result<Seen, String> {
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
    fn look(&self, agent: &mut Agent, state: &mut State, hello: &Hello) -> Result<bool, String> {
        let last = state.next - 1;
        let mut draw = Draw::new(self.seed ^ state.next.rotate_left(32));
        // Kept before it is judged, and never over what was found first.
        let note = |what: &str, seen: &Seen| {
            let first = path(&self.dir, last, what);
            let to = if first.exists() {
                path(&self.dir, last, "again")
            } else {
                first
            };
            keep(&to, &seen_text(seen))
        };
        agent.say(&format!("look {}", self.sizes.name()))?;
        // What `flaw` puts in place of a look: the one kept a cut ago.
        let old = |flaw: Flaw, now: Seen| {
            if self.flaw != Some(flaw) || last == 0 {
                return Ok(now);
            }
            let kept = read(&path(&self.dir, last - 1, "found"))?;
            kept.map_or(Ok(now), |old| parse_seen(&old))
        };
        let found = old(Flaw::OldCopy, self.seen(agent)?)?;
        note("found", &found)?;
        let mut said = state.model.judge(&found);
        let mut drive = None;
        if said.is_empty() {
            state.model.settle(&found);
            agent.say(["open", "finish"][draw.below(2) as usize])?;
            let l = self.line(agent)?;
            let mut reader = SeenReader::default();
            if let Some(d) = l.strip_prefix("drive ") {
                drive = Some(format!("agent {}\n{d}\n", hello.build));
            } else if reader.line(&l)?.is_some() {
                return Err("the agent found nothing at all".to_owned());
            }
            let seen = old(Flaw::OldOpen, self.rest(agent, reader)?)?;
            note("seen", &seen)?;
            said = state.model.judge(&seen);
        }
        if let Some(cut) = state.pending.take() {
            if !cut.whole {
                if !said.is_empty() {
                    return Err(cannot_say(last, &said));
                }
                state.model.skip(SKIP);
            }
            self.count(last, &cut, &said, &mut state.outcome)?;
        } else if !said.is_empty() {
            state.outcome.loss = Some((last, said));
        }
        if state.outcome.loss.is_some() || self.next_scenes(&state.outcome).is_empty() {
            agent.say("stop")?;
            return Ok(false);
        }
        let is = drive.ok_or("the agent did not say what drive it has")?;
        let first = self.dir.join("drive.txt");
        match read(&first)? {
            None => keep(&first, &is)?,
            Some(was) if was == is => {}
            Some(was) => {
                return Err(format!(
                    "not what the campaign began with, and no count carries over.\n\
                     It began with:\n{was}Now it is:\n{is}"
                ));
            }
        }
        Ok(true)
    }

    /// The scenes one of which the next cut is for. None: enough cuts count.
    fn next_scenes(&self, o: &Outcome) -> Vec<Scene> {
        let count = |s: &Scene| o.counted.get(s).copied().unwrap_or(0);
        // The one furthest behind: each gets its share however many cuts
        // are void.
        let least = Scene::ALL.iter().map(count).min().unwrap_or(0);
        if o.total() < self.cuts || least < self.each {
            let behind = Scene::ALL.into_iter().filter(|s| count(s) == least);
            return behind.collect();
        }
        let kinds = Op::KINDS.into_iter();
        let short = kinds.filter(|k| o.during.get(*k).copied().unwrap_or(0) < self.during);
        short.map(Scene::of).collect()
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
        put("restarted", f.restarted.map(u64::from));
        put("since-receipt-us", f.since_receipt_us);
        put("under-way", Some(f.under_way));
        let during: Vec<&str> = cut.during.iter().map(String::as_str).collect();
        let _ok = write!(l, " during={}", during.join(","));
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
        enter(outcome, n, cut, why.is_empty(), said);
        Ok(())
    }

    /// One session of writing, ended by a cut.
    fn cut(
        &self,
        mut agent: Agent,
        state: &mut State,
        hello: &Hello,
        power: &mut impl Power,
    ) -> Result<(), String> {
        let n = state.next;
        let mut draw = Draw::new(self.seed ^ n);
        let behind = self.next_scenes(&state.outcome);
        let scene = behind[draw.below(behind.len() as u64) as usize];
        let seed = draw.below(u64::MAX);
        let after = Duration::from_micros(draw.below(self.within.as_micros() as u64 + 1));

        let mut order = format!(
            "work {} {seed} {} {} {}",
            state.model.next_id(),
            scene.name(),
            // An old copy is this side's doing.
            self.flaw
                .filter(|f| !matches!(f, Flaw::OldCopy | Flaw::OldOpen))
                .map_or("-", Flaw::name),
            self.idle.as_millis()
        );
        for (name, end) in state.model.tails() {
            let _ok = write!(order, " {name} {end}");
        }
        keep(&path(&self.dir, n, "order"), &format!("{hello}\n{order}\n"))?;
        let mut log = Log::new(&self.dir, n)?;
        agent.say(&order)?;
        state.next = n + 1;

        let model = &mut state.model;
        let began = Instant::now();
        // When to cut: fixed by the first change.
        let mut at: Option<Instant> = None;
        let mut receipts = Vec::new();
        let mut attempts = BTreeMap::new();
        let (rails, when) = std::thread::scope(|s| {
            let mut power = Some(power);
            let mut cutting = None;
            let mut heard = Instant::now();
            // The switch and what it said, and when it was done.
            let mut done = None;
            loop {
                let now = Instant::now();
                if at.is_some_and(|at| now >= at) {
                    if let Some(p) = power.take() {
                        // On a thread of its own: the agent is answered
                        // until the power is gone, or its writes would end
                        // before it.
                        cutting = Some(s.spawn(move || {
                            let rails = p.cut();
                            (p, rails, Instant::now())
                        }));
                    }
                }
                if cutting.as_ref().is_some_and(|c| c.is_finished()) {
                    if let Some(c) = cutting.take() {
                        let (p, rails, when) = c.join().map_err(|_| "the switch panicked")?;
                        let rails = rails.map_err(|e| format!("the switch: {e}"))?;
                        done = Some((p, rails, when));
                    }
                }
                let ordered = power.is_none();
                if let Some((_, _, when)) = &done {
                    if when.elapsed() > self.quiet && heard.elapsed() > self.quiet {
                        break;
                    }
                    if when.elapsed() > self.quiet * 10 {
                        return Err("the agent goes on though the power was cut".to_owned());
                    }
                }
                let wait = match at {
                    Some(at) if !ordered => at.saturating_duration_since(now),
                    _ => Duration::from_millis(20),
                };
                match agent.hear(wait).map_err(text)? {
                    Heard::Line(l, _) if l.starts_with("stopped ") => {
                        if !ordered {
                            return Err(format!("with the power on, the agent {l}"));
                        }
                        break;
                    }
                    Heard::Line(l, came) => {
                        heard = came;
                        let _first = at.get_or_insert_with(|| heard + after);
                        if log.take(&l, model)? {
                            for id in model.under_way().keys() {
                                let _when = attempts.entry(*id).or_insert(came);
                            }
                            // The power may be gone.
                            let _unheard = agent.say("k");
                        } else {
                            receipts.push(came);
                        }
                    }
                    Heard::Closed if !ordered => {
                        return Err("the agent went away with the power on".to_owned());
                    }
                    Heard::Closed => break,
                    Heard::Nothing => {
                        if at.is_none() && began.elapsed() > self.patience + self.idle {
                            return Err("the agent does not start".to_owned());
                        }
                    }
                }
            }
            drop(agent);
            let (power, rails, when) = match (done, cutting) {
                (Some(d), _) => d,
                (None, Some(c)) => {
                    let (p, rails, when) = c.join().map_err(|_| "the switch panicked")?;
                    (p, rails.map_err(|e| format!("the switch: {e}"))?, when)
                }
                (None, None) => return Err("no cut was made".to_owned()),
            };
            log.close()?;
            let on = power.restore();
            on.map_err(|e| format!("the switch: {e}"))?;
            Ok::<_, String>((rails, when))
        })?;
        let fell_in = Duration::from_micros(rails.map_or(0, |r| r.fell_in_us));
        let (since_receipt_us, open) = at_the_cut(when, fell_in, &receipts, &attempts);
        let left = state.model.under_way();
        let cut_into: Vec<&Op> = open.iter().filter_map(|id| left.get(id)).collect();
        let cut = Cut {
            scene,
            seed,
            boot: hello.boot.clone(),
            facts: Facts {
                rails,
                before: hello.counters,
                after: None,
                restarted: None,
                since_receipt_us,
                under_way: cut_into.len() as u64,
            },
            during: cut_into.iter().map(|op| op.name().to_owned()).collect(),
            whole: true,
        };
        keep(&path(&self.dir, n, "cut"), &cut_text(&cut))?;
        state.pending = Some(cut);
        Ok(())
    }
}

/// Of what was heard before the rails began to fall, `fell_in` before
/// `when`: the age of the last receipt at `when`, in microseconds, and the
/// changes attempted. What came later is no proof of anything: it may never
/// have reached the drive.
fn at_the_cut(
    when: Instant,
    fell_in: Duration,
    receipts: &[Instant],
    attempts: &BTreeMap<u64, Instant>,
) -> (Option<u64>, Vec<u64>) {
    let up = |t: &Instant| *t + fell_in <= when;
    let receipt = receipts.iter().rfind(|r| up(r));
    let since = receipt.map(|r| (when - *r).as_micros() as u64);
    let tried = attempts.iter().filter(|(_, t)| up(t));
    (since, tried.map(|(id, _)| *id).collect())
}

fn cannot_say(n: u64, said: &[String]) -> String {
    format!(
        "session {n}: the controller stopped before its log was whole, so what does not \
         fit it cannot be called lost, nor kept. Look at it by hand: {said:#?}"
    )
}

/// What was measured of a cut, as kept until it is entered.
fn cut_text(cut: &Cut) -> String {
    let say = |v: Option<u64>| v.map_or_else(|| "-".to_owned(), |v| v.to_string());
    let f = &cut.facts;
    let during: Vec<&str> = cut.during.iter().map(String::as_str).collect();
    format!(
        "{} {} {} {} {}\n",
        say(f.rails.map(|r| r.fell_in_us)),
        say(f.rails.map(|r| r.left_mv)),
        say(f.since_receipt_us),
        f.under_way,
        during.join(","),
    )
}

fn number(s: &str) -> Option<Option<u64>> {
    if s == "-" {
        return Some(None);
    }
    s.parse().ok().map(Some)
}

fn kinds(s: &str) -> BTreeSet<String> {
    let given = s.split(',').filter(|k| !k.is_empty());
    given.map(str::to_owned).collect()
}

/// The cut of session `n`, not entered yet, from its files.
fn pending(dir: &Path, n: u64) -> Result<Cut, String> {
    let order = read(&path(dir, n, "order"))?;
    let known = order.as_deref().and_then(|o| {
        let (hello, order) = o.split_once('\n')?;
        let words: Vec<&str> = order.trim_end().split(' ').collect();
        let ["work", _, seed, scene, ..] = words[..] else {
            return None;
        };
        Some((
            Hello::parse(hello)?,
            seed.parse().ok()?,
            Scene::named(scene)?,
        ))
    });
    let (hello, seed, scene) = known.ok_or_else(|| format!("session {n}: its order is odd"))?;
    let mut cut = Cut {
        scene,
        seed,
        boot: hello.boot,
        facts: Facts {
            rails: None,
            before: hello.counters,
            after: None,
            restarted: None,
            since_receipt_us: None,
            under_way: 0,
        },
        during: BTreeSet::new(),
        whole: false,
    };
    if let Some(t) = read(&path(dir, n, "cut"))? {
        let words: Vec<&str> = t.trim_end_matches('\n').split(' ').collect();
        let facts = || {
            let [fell, left, since, under_way, during] = words[..] else {
                return None;
            };
            Some((
                number(fell)?,
                number(left)?,
                number(since)?,
                number(under_way)??,
                during,
            ))
        };
        let (fell, left, since, under_way, during) =
            facts().ok_or_else(|| format!("session {n}: its cut is odd: {t:?}"))?;
        cut.facts.rails = rails(fell, left);
        cut.facts.since_receipt_us = since;
        cut.facts.under_way = under_way;
        cut.during = kinds(during);
        cut.whole = true;
    }
    Ok(cut)
}

fn rails(fell_in_us: Option<u64>, left_mv: Option<u64>) -> Option<Rails> {
    Some(Rails {
        fell_in_us: fell_in_us?,
        left_mv: left_mv?,
    })
}

fn enter(outcome: &mut Outcome, n: u64, cut: &Cut, counts: bool, said: &[String]) {
    // A loss counts whatever else is said of its cut.
    if !said.is_empty() {
        outcome.loss = Some((n, said.to_vec()));
    }
    if counts {
        *outcome.counted.entry(cut.scene).or_default() += 1;
        for kind in &cut.during {
            *outcome.during.entry(kind.clone()).or_default() += 1;
        }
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

    /// On this machine's own disk, whatever happens to it.
    fn close(self) -> Result<(), String> {
        self.file.sync_all().map_err(text)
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
        if n == 0 && !path(dir, 0, "seen").exists() {
            return Err(
                "the making of the site did not end: empty the site and this \
                        directory, and start again"
                    .to_owned(),
            );
        }
        // A last line cut short was never answered.
        let whole = log.rfind('\n').map_or(0, |i| i + 1);
        for e in parse(&log[..whole]).map_err(at)? {
            state.model.follow(&e).map_err(at)?;
        }
        state.next += 1;
        let open = state.model.under_way();
        let possible = open.len() as u64;
        let names: BTreeSet<String> = open.values().map(|op| op.name().to_owned()).collect();

        let mut look = |what: &str| -> Result<Option<Vec<String>>, String> {
            let Some(t) = read(&path(dir, n, what))? else {
                return Ok(None);
            };
            let seen = parse_seen(&t).map_err(at)?;
            let said = state.model.judge(&seen);
            if said.is_empty() {
                state.model.settle(&seen);
            }
            Ok(Some(said))
        };
        let found = look("found")?;
        let bad = |l: &Option<Vec<String>>| l.as_ref().is_some_and(|s| !s.is_empty());
        let seen = if bad(&found) { None } else { look("seen")? };
        let looked = found.is_some() && (bad(&found) || seen.is_some());
        let mut said = [found, seen]
            .into_iter()
            .flatten()
            .flatten()
            .collect::<Vec<_>>();
        // Looked at once more, after it was entered or before.
        let again = if said.is_empty() {
            look("again")?.unwrap_or_default()
        } else {
            Vec::new()
        };

        if n == 0 {
            if !looked || !said.is_empty() {
                return Err(format!("the site was not made: {said:?}"));
            }
            if !again.is_empty() {
                state.outcome.loss = Some((n, again));
            }
            continue;
        }
        let kept = pending(dir, n)?;
        let Some(entry) = entries.next() else {
            // The controller stopped before this cut was entered: it is the
            // last one.
            if path(dir, n + 1, "log").exists() {
                return Err(format!("cuts.txt lacks session {n}, and more came after"));
            }
            said.extend(again);
            if !said.is_empty() {
                if !kept.whole {
                    return Err(cannot_say(n, &said));
                }
                state.outcome.loss = Some((n, said));
            }
            state.pending = Some(kept);
            break;
        };
        let e = read_entry(entry).ok_or_else(|| format!("cuts.txt: {entry:?}"))?;
        // Asked again, not believed: what was missing, and whether it counts.
        let counts = void(&e.cut.facts, limits).is_empty();
        let lost = !said.is_empty() || (e.lost && !again.is_empty());
        if e.number != n
            || e.cut.facts.under_way > possible
            || !e.cut.during.is_subset(&names)
            || !same_cut(&e.cut, &kept)
            || e.counts != counts
            || e.lost != lost
            || !looked && !lost
        {
            return Err(format!(
                "session {n}: the judge says {said:?}, cuts.txt says {entry:?}"
            ));
        }
        said.extend(again);
        enter(&mut state.outcome, n, &e.cut, counts, &said);
        if !kept.whole {
            state.model.skip(SKIP);
        }
    }
    match entries.next() {
        Some(entry) => Err(format!("cuts.txt has a cut with no log: {entry:?}")),
        None => Ok(state),
    }
}

/// Whether an entry says what was kept of the cut when it was made.
fn same_cut(entry: &Cut, kept: &Cut) -> bool {
    let (e, k) = (&entry.facts, &kept.facts);
    entry.scene == kept.scene
        && entry.seed == kept.seed
        && entry.during == kept.during
        && e.rails == k.rails
        && e.before == k.before
        && e.since_receipt_us == k.since_receipt_us
        && e.under_way == k.under_way
}

/// A line of `cuts.txt`.
struct Entry {
    number: u64,
    cut: Cut,
    counts: bool,
    lost: bool,
}

fn read_entry(entry: &str) -> Option<Entry> {
    let (facts, _why) = entry.split_once(" | ")?;
    let words: Vec<&str> = facts.split(' ').collect();
    let [n, scene, seed, facts @ .., during, counts, verdict] = &words[..] else {
        return None;
    };
    const KEYS: [&str; 9] = [
        "fell-in-us",
        "left-mv",
        "cycles-before",
        "cycles-after",
        "unsafe-before",
        "unsafe-after",
        "restarted",
        "since-receipt-us",
        "under-way",
    ];
    if facts.len() != KEYS.len() {
        return None;
    }
    let mut v = [None; KEYS.len()];
    for ((v, key), word) in v.iter_mut().zip(KEYS).zip(facts) {
        *v = number(word.strip_prefix(key)?.strip_prefix('=')?)?;
    }
    let counters = |cycles: Option<u64>, unsafe_shutdowns: Option<u64>| {
        Some(Counters {
            cycles: cycles?,
            unsafe_shutdowns: unsafe_shutdowns?,
        })
    };
    Some(Entry {
        number: n.parse().ok()?,
        cut: Cut {
            scene: Scene::named(scene.strip_prefix("scene=")?)?,
            seed: seed.strip_prefix("seed=")?.parse().ok()?,
            boot: None,
            facts: Facts {
                rails: rails(v[0], v[1]),
                before: counters(v[2], v[4]),
                after: counters(v[3], v[5]),
                restarted: v[6].map(|r| r == 1),
                since_receipt_us: v[7],
                under_way: v[8]?,
            },
            during: kinds(during.strip_prefix("during=")?),
            whole: true,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_what_is_heard_while_the_rails_fall_proves_nothing() {
        let t = Instant::now();
        let at = |us| t + Duration::from_micros(us);
        let attempts = [(4, at(10)), (5, at(500)), (6, at(501)), (7, at(990))].into();
        let cut = |receipts: &[Instant]| {
            at_the_cut(at(1000), Duration::from_micros(500), receipts, &attempts)
        };
        assert_eq!(cut(&[at(5), at(400), at(600)]), (Some(600), vec![4, 5]));
        assert_eq!(cut(&[at(501)]), (None, vec![4, 5]));
    }
}
