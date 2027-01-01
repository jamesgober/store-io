//! G13a's measurement: a batch of random 4 KiB pages and one barrier, for
//! store-io, its last release, fsys and the raw primitive, in alternated
//! rounds on one device.
//!
//! The target: at least 20% better than fsys, or at the floor. The floor is
//! a raw batch, the same writes handed to io_uring together on a ring of the
//! harness's own ([`crate::raw`]), so it asks of store-io what the device
//! gives a batch and not what it gives single writes.
//!
//! Every round runs each side once. The round's start moves by one side each
//! round and every other round runs backwards, so over the rounds every side
//! stands in every place equally often, and not always behind the same
//! neighbour. Before each side the device is left to finish what the one
//! before it wrote; that time is not measured.
//!
//! A point is judged on the median of its rounds' ratios. The raw batch runs
//! twice a round: where it differs from itself by more than the floor's
//! margin, a miss is TOO NOISY, which is no pass. A point that is not
//! required yet ([`required`]) must still not fall behind the last release.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use super::paired::{median, ratios};

/// Rounds a point.
pub const ROUNDS: usize = 24;
/// The order statistic bounding the published interval of the median: the
/// 7th of 24 from either end holds it about 98% of the time
/// (1 - 2 P(Binomial(24, 1/2) <= 6)).
const BOUND: usize = 7;
/// A p99 is taken over this many rounds together: every start once.
const GROUP: usize = 6;
/// Commits a group's p99 needs.
const LEAST: usize = 1000;
/// Commits a judged side makes in every round, however slow the device has
/// become since the warm-up, so that each group has its [`LEAST`].
const LEAST_A_ROUND: usize = LEAST.div_ceil(GROUP);
/// store-io's rate over fsys's from which a point is better than it.
const BETTER: f64 = 1.2;
/// store-io's rate over the raw batch's from which a point is at the floor.
const FLOOR: f64 = 0.9;
/// The raw batch's p99 over store-io's from which it is at the floor (at
/// most 1.1 times the raw batch's).
const FLOOR_P99: f64 = 1.0 / 1.1;
/// How far the raw batch may be from itself.
const STEADY: std::ops::RangeInclusive<f64> = 0.9..=1.1;
/// Against the last release, a point that is not required: its rate, and its
/// p99 (over the same code twice the medians were 0.895 to 1.027).
const KEPT: f64 = 0.95;
const KEPT_P99: f64 = 0.8;
/// A side this many times off its own median is marked in the report.
const JUMP: f64 = 1.5;

/// The sides of a round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Store,
    /// store-io's last release.
    Last,
    /// The raw batch: the floor.
    Batch,
    /// The raw batch once more.
    Control,
    Fsys,
    /// Raw writes one at a time: published, judged by nothing.
    Single,
}

const SIDES: [Side; 6] = [
    Side::Store,
    Side::Last,
    Side::Batch,
    Side::Control,
    Side::Fsys,
    Side::Single,
];

impl Side {
    fn name(self) -> &'static str {
        match self {
            Self::Store => "store-io",
            Self::Last => "last release",
            Self::Batch => "raw batch",
            Self::Control => "raw batch again",
            Self::Fsys => "fsys",
            Self::Single => "raw one at a time",
        }
    }
}

/// Round `i`'s order: twelve orders in twelve rounds, each side in each
/// place twice; any six rounds in a row hold every start.
fn order(i: usize) -> [Side; 6] {
    let mut o = SIDES;
    o.rotate_left(i % 6);
    if (i + i / 6) % 2 == 1 {
        o.reverse();
    }
    o
}

/// One side's commits, in microseconds, round by round.
type Rounds = Vec<Vec<f64>>;

/// The value at quantile `q` of a non-empty set.
fn quantile(v: &[f64], q: f64) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    let k = ((v.len() as f64 * q) as usize).min(v.len().saturating_sub(1));
    v.get(k).copied().unwrap_or(f64::NAN)
}

/// Each round's commits per second.
fn rates(r: &Rounds) -> Vec<f64> {
    r.iter()
        .map(|c| c.len() as f64 * 1e6 / c.iter().sum::<f64>())
        .collect()
}

/// Each group's p99: `None` when one holds fewer than [`LEAST`] commits.
fn p99s(r: &Rounds) -> Option<Vec<f64>> {
    r.chunks(GROUP)
        .map(|g| {
            let all = g.concat();
            (all.len() >= LEAST).then(|| quantile(&all, 0.99))
        })
        .collect()
}

/// How a judged figure came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// At least 1.2 times fsys.
    BeatsFsys,
    /// Under that, at the floor.
    FloorOnly,
    /// Neither, where that is known and not required yet; no worse than the
    /// last release.
    KnownMiss,
    /// Neither, and the raw batch differs from itself as much.
    Noisy,
    Red,
}

/// store-io's advantage over each side, the median of the ratios: above 1
/// is better for store-io. `control` is the raw batch over itself.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Figures {
    fsys: Option<f64>,
    floor: Option<f64>,
    last: Option<f64>,
    control: Option<f64>,
}

/// Judges one figure of one point.
fn judge(f: Figures, floor: f64, kept: f64, required: bool) -> Outcome {
    let (Some(fsys), Some(raw), Some(last), Some(control)) = (f.fsys, f.floor, f.last, f.control)
    else {
        return Outcome::Red;
    };
    let miss = if STEADY.contains(&control) {
        Outcome::Red
    } else {
        Outcome::Noisy
    };
    if !required && last < kept {
        miss
    } else if fsys >= BETTER {
        Outcome::BeatsFsys
    } else if raw >= floor {
        Outcome::FloorOnly
    } else if required {
        miss
    } else {
        Outcome::KnownMiss
    }
}

/// Whether the gate requires `n` pages on this device. Not required: 64 and
/// 256 pages on a loop device, a known miss (dev/TODO.md): each page enters
/// the kernel alone, about half the raw batch's speed there.
fn required(n: usize, on_loop: bool) -> bool {
    !(on_loop && n >= 64)
}

/// The figures of a point: pages/s, then p99.
fn figures(r: &[Rounds; 6]) -> [Figures; 2] {
    let rate = |a: Side, b: Side| {
        ratios(
            &rates(&r[a as usize]),
            &rates(&r[b as usize]),
            ROUNDS,
            BOUND,
        )
        .map(|x| x.median)
    };
    // The other side's over ours: a lower p99 is the better one.
    let p99 = |a: Side, b: Side| {
        let (ours, theirs) = (p99s(&r[a as usize])?, p99s(&r[b as usize])?);
        ratios(&theirs, &ours, ROUNDS / GROUP, 1).map(|x| x.median)
    };
    let of = |f: &dyn Fn(Side, Side) -> Option<f64>| Figures {
        fsys: f(Side::Store, Side::Fsys),
        floor: f(Side::Store, Side::Batch),
        last: f(Side::Store, Side::Last),
        control: f(Side::Control, Side::Batch),
    };
    [of(&rate), of(&p99)]
}

/// The verdict on several outcomes: the worst of them.
fn worst(o: &[Outcome]) -> &'static str {
    if o.is_empty() || o.contains(&Outcome::Red) {
        "FAIL"
    } else if o.contains(&Outcome::Noisy) {
        "TOO NOISY"
    } else {
        "PASS"
    }
}

/// The sides that jumped in round `i`: their rate under a [`JUMP`]th of
/// their own median.
fn jumped(r: &[Rounds; 6], i: usize) -> Vec<&'static str> {
    SIDES
        .iter()
        .filter(|s| {
            let v = rates(&r[**s as usize]);
            v.get(i).is_some_and(|x| *x * JUMP < median(&v))
        })
        .map(|s| s.name())
        .collect()
}

#[cfg(target_os = "linux")]
pub use linux::run;

#[cfg(target_os = "linux")]
mod linux {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::super::gates::f;
    use super::super::page_batch::{COUNTS, PAGES, Picker, SPAN};
    use super::super::{Ctx, KIB4, fserr, ioerr, lone, remove, sioerr, with_store};
    use super::*;
    use crate::aligned::AlignedBuf;
    use crate::json::Json;
    use crate::raw::{BatchRing, RawFile};
    use crate::report::{Point, Section, System, Table, Verify};

    /// Writes the raw batch keeps in flight: store-io's default.
    const DEPTH: u32 = 64;
    /// Read-back checks per side.
    const CHECKS: usize = 1024;

    /// The device a path is on.
    struct Device {
        name: String,
        inflight: PathBuf,
    }

    impl Device {
        fn of(path: &Path) -> Result<Self, String> {
            let dev = std::fs::metadata(path)
                .map_err(|e| ioerr("metadata", &e))?
                .dev();
            let sys = PathBuf::from(format!(
                "/sys/dev/block/{}:{}",
                libc::major(dev),
                libc::minor(dev)
            ));
            let real = std::fs::canonicalize(&sys)
                .map_err(|e| ioerr("the device of the run's directory", &e))?;
            Ok(Self {
                name: real
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                inflight: sys.join("inflight"),
            })
        }

        /// Waits until everything written is on the device and nothing is in
        /// flight there, at most five seconds.
        fn quiet(&self) -> Result<(), String> {
            // SAFETY: sync takes nothing and cannot fail.
            unsafe { libc::sync() };
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                let s = std::fs::read_to_string(&self.inflight)
                    .map_err(|e| ioerr("the device's inflight count", &e))?;
                if s.split_whitespace().all(|n| n == "0") {
                    return Ok(());
                }
                if Instant::now() > until {
                    return Err(format!("{} did not become idle: {s}", self.name));
                }
                std::thread::yield_now();
            }
        }
    }

    /// Runs `commit` until its timed parts add up to `time` and it ran at
    /// least `least` times.
    fn burst(
        time: Duration,
        least: usize,
        commit: &mut dyn FnMut() -> Result<Duration, String>,
    ) -> Result<Vec<f64>, String> {
        let (mut spent, mut all) = (Duration::ZERO, Vec::new());
        while all.len() < least || spent < time {
            let d = commit()?;
            spent += d;
            all.push(d.as_secs_f64() * 1e6);
        }
        Ok(all)
    }

    /// The commits of one side: which pages, what goes into them, and what
    /// each page held last.
    struct Plan<'a> {
        ctx: &'a Ctx,
        n: usize,
        stream: u64,
        picker: Picker,
        c: u64,
        chosen: Vec<usize>,
        bufs: Vec<Vec<u8>>,
        last: Vec<u64>,
    }

    impl<'a> Plan<'a> {
        fn new(ctx: &'a Ctx, n: usize, side: u64) -> Self {
            Self {
                ctx,
                n,
                stream: 14_000_000 + n as u64 * 10 + side,
                // One seed: every side writes the same pages in turn.
                picker: Picker::new(0x13A ^ n as u64),
                c: 0,
                chosen: Vec::with_capacity(n),
                bufs: (0..n).map(|_| vec![0u8; KIB4]).collect(),
                last: vec![u64::MAX; PAGES],
            }
        }

        /// The next commit's pages and bytes, and what they will leave.
        fn next(&mut self) {
            self.picker.pick(self.c, self.n, &mut self.chosen);
            for (k, (pg, b)) in self.chosen.iter().zip(self.bufs.iter_mut()).enumerate() {
                let index = self.c * self.n as u64 + k as u64;
                self.ctx.pool.fill(self.stream, index, b);
                self.last[*pg] = index;
            }
            self.c += 1;
        }
    }

    /// The commits of a store and their check, for either release: the two
    /// have types of their own.
    macro_rules! store_side {
        ($ctx:ident, $plan:ident, $region:ident, $commit:ident, $check:ident) => {
            let mut batch = $region.batch();
            let mut $commit = || -> Result<Duration, String> {
                $plan.next();
                let mut at = Vec::with_capacity($plan.n);
                for pg in &$plan.chosen {
                    at.push(
                        $region
                            .pos((*pg * KIB4) as u64)
                            .map_err(|e| format!("pos: {e}"))?,
                    );
                }
                let t = Instant::now();
                for (pos, b) in at.into_iter().zip(&$plan.bufs) {
                    batch.write(pos, b).map_err(|e| format!("write: {e}"))?;
                }
                let rc = batch.commit().map_err(|e| format!("commit: {e}"))?;
                let d = t.elapsed();
                let end = $plan.chosen.iter().max().map_or(0, |p| (p + 1) * KIB4) as u64;
                if rc.durable_through() < end {
                    return Err(format!(
                        "a receipt through {} of {end}",
                        rc.durable_through()
                    ));
                }
                Ok(d)
            };
            let $check = |last: &[u64], stream: u64| -> Result<(), String> {
                let written: Vec<usize> = (0..PAGES).filter(|p| last[*p] != u64::MAX).collect();
                let mut out = vec![0u8; KIB4];
                for k in super::super::sample(written.len(), CHECKS) {
                    let pg = written[k];
                    let pos = $region
                        .pos((pg * KIB4) as u64)
                        .map_err(|e| format!("pos: {e}"))?;
                    let got = $region
                        .read(pos, &mut out)
                        .map_err(|e| format!("read: {e}"))?;
                    if got != KIB4 || !$ctx.pool.matches(stream, last[pg], &out) {
                        return Err(format!("page {pg} reads back different bytes"));
                    }
                }
                Ok(())
            };
        };
    }

    /// A store of the last release beside the run's, with the same options
    /// as far as the harness sets any.
    fn last_release(
        ctx: &Ctx,
        dir: &Path,
    ) -> Result<store_io_engine_last::Store<store_io_posix_last::PosixPlatform>, String> {
        use store_io_platform::LinuxTier as Now;
        use store_io_posix_last::LinuxTier as Then;
        let tier = match ctx.opts.linux_tier {
            Now::Sync => Then::Sync,
            Now::Uring => Then::Uring,
            _ => Then::Auto,
        };
        let mut o = store_io_engine_last::StoreOptions::default().with_linux_tier(tier);
        o.trust.override_refusal = ctx.opts.trust.override_refusal;
        let p = store_io_posix_last::PosixPlatform::with_tier(tier)
            .map_err(|e| format!("the last release's tier: {e}"))?;
        store_io_engine_last::Store::create(p, dir, o)
            .map_err(|e| format!("the last release's create: {e}"))
    }

    /// One point.
    fn point(ctx: &Ctx, n: usize, dev: &Device) -> (Point, Option<[Rounds; 6]>) {
        let p = Point::new(
            System::StoreIo,
            "G13a alternated: a page batch and one barrier",
        )
        .param("n", Json::Num(n as f64))
        .param("device", Json::str(&dev.name));
        let (raw_path, fsys_path) = (ctx.path("g13a-raw.dat"), ctx.path("g13a-fsys.dat"));
        let last_dir = ctx.path(&format!("g13a-last-{n}"));
        let mut kept = None;
        let mut out = with_store(ctx, &format!("g13a-{n}"), p, |store, p| {
            let region = store
                .provision_page_region("g13a", SPAN)
                .map_err(|e| sioerr("provision_page_region", &e))?;
            let last_store = last_release(ctx, &last_dir)?;
            let last_region = last_store
                .provision_page_region("g13a", SPAN)
                .map_err(|e| format!("the last release's region: {e}"))?;
            let mut plan = Plan::new(ctx, n, 0);
            let mut plan_last = Plan::new(ctx, n, 1);
            let mut plan_batch = Plan::new(ctx, n, 2);
            let mut plan_fsys = Plan::new(ctx, n, 3);
            let mut plan_single = Plan::new(ctx, n, 4);
            store_side!(ctx, plan, region, store_commit, store_check);
            store_side!(ctx, plan_last, last_region, last_commit, last_check);

            // Files of their own: a page fsys left in the cache is no
            // business of a direct write.
            let single_path = raw_path.with_extension("single");
            let (batch_file, _) =
                RawFile::create_ready(&raw_path, SPAN).map_err(|e| ioerr("raw create", &e))?;
            let (single_file, _) =
                RawFile::create_ready(&single_path, SPAN).map_err(|e| ioerr("raw create", &e))?;
            drop(RawFile::create_ready(&fsys_path, SPAN).map_err(|e| ioerr("fsys's file", &e))?);
            let mut ring = BatchRing::new(DEPTH, n, KIB4).map_err(|e| ioerr("raw ring", &e))?;
            let mut batch_commit = || -> Result<Duration, String> {
                plan_batch.next();
                let at: Vec<u64> = plan_batch
                    .chosen
                    .iter()
                    .map(|p| (p * KIB4) as u64)
                    .collect();
                let t = Instant::now();
                for (k, b) in plan_batch.bufs.iter().enumerate() {
                    ring.page_mut(k).copy_from_slice(b);
                }
                ring.write_all(batch_file.as_raw_fd(), &at)
                    .map_err(|e| ioerr("raw batch", &e))?;
                batch_file
                    .flush_data()
                    .map_err(|e| ioerr("raw flush", &e))?;
                Ok(t.elapsed())
            };
            let mut page = AlignedBuf::zeroed(KIB4);
            let mut single_commit = || -> Result<Duration, String> {
                plan_single.next();
                let t = Instant::now();
                for (pg, b) in plan_single.chosen.iter().zip(&plan_single.bufs) {
                    page.as_mut_slice().copy_from_slice(b);
                    single_file
                        .write_at(page.as_slice(), (pg * KIB4) as u64)
                        .map_err(|e| ioerr("raw write", &e))?;
                }
                single_file
                    .flush_data()
                    .map_err(|e| ioerr("raw flush", &e))?;
                Ok(t.elapsed())
            };
            let mut fsys_commit = || -> Result<Duration, String> {
                plan_fsys.next();
                let t = Instant::now();
                for (pg, b) in plan_fsys.chosen.iter().zip(&plan_fsys.bufs) {
                    ctx.fsys
                        .write_at(&fsys_path, (pg * KIB4) as u64, b)
                        .map_err(|e| fserr("write_at", &e))?;
                }
                ctx.fsys.sync(&fsys_path).map_err(|e| fserr("sync", &e))?;
                Ok(t.elapsed())
            };

            // Warm-up, which also says how long the slowest judged side
            // needs for a group's commits.
            let warm = Duration::from_secs_f64(ctx.warmup.max(0.2));
            let mut time = 0.5f64;
            {
                let sides: [&mut dyn FnMut() -> Result<Duration, String>; 4] = [
                    &mut store_commit,
                    &mut last_commit,
                    &mut batch_commit,
                    &mut fsys_commit,
                ];
                for commit in sides {
                    dev.quiet()?;
                    let all = burst(warm, 1, commit)?;
                    let each = all.iter().sum::<f64>() / all.len() as f64 / 1e6;
                    time = time.max(each * LEAST as f64 / GROUP as f64 * 1.3);
                }
            }
            let _ = burst(warm, 1, &mut single_commit)?;
            let time = Duration::from_secs_f64(time);
            p.metric("secs_a_side", Some(time.as_secs_f64()));

            let mut r: [Rounds; 6] = Default::default();
            for i in 0..ROUNDS {
                for side in order(i) {
                    dev.quiet()?;
                    r[side as usize].push(match side {
                        Side::Store => burst(time, LEAST_A_ROUND, &mut store_commit)?,
                        Side::Last => burst(time, LEAST_A_ROUND, &mut last_commit)?,
                        Side::Batch | Side::Control => {
                            burst(time, LEAST_A_ROUND, &mut batch_commit)?
                        }
                        Side::Fsys => burst(time, LEAST_A_ROUND, &mut fsys_commit)?,
                        Side::Single => burst(time, 1, &mut single_commit)?,
                    });
                }
            }
            let (last, stream) = (plan.last.clone(), plan.stream);
            store_check(&last, stream)?;
            let (last, stream) = (plan_last.last.clone(), plan_last.stream);
            last_check(&last, stream).map_err(|e| format!("the last release: {e}"))?;
            let fsys_file = RawFile::open(&fsys_path).map_err(|e| ioerr("reopen", &e))?;
            for (what, file, plan) in [
                ("raw batch", &batch_file, &plan_batch),
                ("raw one at a time", &single_file, &plan_single),
                ("fsys", &fsys_file, &plan_fsys),
            ] {
                match lone::verify_raw_slots(ctx, file, &plan.last, plan.stream, KIB4, CHECKS) {
                    Verify::Passed(_) => {}
                    Verify::Failed(e) | Verify::NotChecked(e) => {
                        return Err(format!("{what}: {e}"));
                    }
                }
            }
            p.verify = Verify::Passed(format!(
                "{CHECKS} pages of every side read back and compared byte for byte"
            ));
            if let Some(e) = remove(&single_path) {
                p.notes.push(e);
            }
            kept = Some(r);
            Ok(())
        });
        for path in [&raw_path, &fsys_path, &last_dir] {
            if let Some(e) = remove(path) {
                out.notes.push(e);
            }
        }
        (out, kept)
    }

    /// Every round of every side, for the log and the report.
    fn lines(n: usize, dev: &str, r: &[Rounds; 6]) -> Vec<String> {
        let mut out = Vec::new();
        for i in 0..ROUNDS {
            let mut s = format!("G13a {dev} {n} pages, round {i}:");
            for side in SIDES {
                let c = &r[side as usize][i];
                let rate = c.len() as f64 * n as f64 * 1e6 / c.iter().sum::<f64>();
                s += &format!(
                    " {} {rate:.0}/s p50 {:.0} p99 {:.0} ({});",
                    side.name(),
                    quantile(c, 0.5),
                    quantile(c, 0.99),
                    c.len()
                );
            }
            let j = jumped(r, i);
            if !j.is_empty() {
                s += &format!(" JUMPED {}: {}", j.len(), j.join(", "));
            }
            out.push(s);
        }
        for side in SIDES {
            let groups: Vec<usize> = r[side as usize]
                .chunks(GROUP)
                .map(|g| g.iter().map(Vec::len).sum())
                .collect();
            out.push(format!(
                "G13a {dev} {n} pages, {}: commits in the p99 groups {groups:?}, p99 us {:?}",
                side.name(),
                p99s(&r[side as usize]).map(|v| v.iter().map(|x| x.round()).collect::<Vec<_>>())
            ));
        }
        out
    }

    /// Runs the gate alone (`g13a`).
    pub fn run(ctx: &Ctx) -> Section {
        let mut sec = Section::new(
            "g13a",
            "G13a: a batch of pages and one barrier against fsys and a raw batch, alternated",
        );
        sec.method = vec![format!(
            "N in {COUNTS:?} random 4 KiB pages of 256 MiB and one barrier; {ROUNDS} rounds, each running store-io, its last release (0.9.5 from crates.io), a raw batch (io_uring, direct, {DEPTH} in flight, handed over together, one `fdatasync`), the same raw batch again, fsys, and raw writes one at a time. The start moves by one side a round and every other round runs backwards; before each side the device is idle. A figure (pages/s; p99 over {GROUP} rounds together, at least {LEAST} commits) is the median of the rounds' (or groups') ratios, above 1 where store-io is better. It passes at {BETTER} against fsys or at the floor (pages/s at least {FLOOR} of the raw batch's, p99 at most 1.1 of it); a miss is TOO NOISY where the raw batch against itself is outside 0.9 to 1.1. 64 and 256 pages on a loop device are a known miss and not required, but must keep {KEPT} of the last release's pages/s and {KEPT_P99} at p99."
        )];
        let mut t = Table::new(
            "G13a's points (medians of the ratios, above 1 is better for store-io):",
            &[
                "N",
                "figure",
                "vs fsys",
                "vs raw batch",
                "vs last release",
                "raw batch vs itself",
                "outcome",
            ],
        );
        let mut all = Vec::new();
        let dev = match Device::of(&ctx.base) {
            Ok(d) => d,
            Err(e) => {
                sec.anomalies.push(e);
                return sec;
            }
        };
        let on_loop = dev.name.starts_with("loop");
        for n in COUNTS {
            eprintln!("[g13a] {n} pages on {}, {ROUNDS} rounds ...", dev.name);
            let (mut p, r) = point(ctx, n, &dev);
            let r = r.filter(|_| p.usable());
            let Some(r) = r else {
                all.push(Outcome::Red);
                sec.points.push(p);
                continue;
            };
            for l in lines(n, &dev.name, &r) {
                eprintln!("{l}");
                p.notes.push(l);
            }
            for (g, (name, floor, kept)) in figures(&r)
                .into_iter()
                .zip([("pages/s", FLOOR, KEPT), ("p99", FLOOR_P99, KEPT_P99)])
            {
                let o = judge(g, floor, kept, required(n, on_loop));
                all.push(o);
                t.row(vec![
                    n.to_string(),
                    name.to_owned(),
                    f(g.fsys, 3),
                    f(g.floor, 3),
                    f(g.last, 3),
                    f(g.control, 3),
                    match o {
                        Outcome::BeatsFsys => "pass: 1.2x fsys",
                        Outcome::FloorOnly => "pass: floor only, not 1.2x fsys",
                        Outcome::KnownMiss => "KNOWN MISS, not required",
                        Outcome::Noisy => "TOO NOISY",
                        Outcome::Red => "RED",
                    }
                    .to_owned(),
                ]);
            }
            sec.points.push(p);
        }
        sec.tables.push(t);
        let mut v = Table::new("Gate:", &["gate", "device", "verdict"]);
        v.row(vec!["G13a".to_owned(), dev.name, worst(&all).to_owned()]);
        sec.tables.push(v);
        sec.collect_point_anomalies();
        sec
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn fig(fsys: f64, floor: f64, last: f64, control: f64) -> Figures {
        Figures {
            fsys: Some(fsys),
            floor: Some(floor),
            last: Some(last),
            control: Some(control),
        }
    }

    /// Every side stands in every place equally often, no order comes more
    /// than twice, and every group holds every start once.
    #[test]
    fn test_the_orders_are_balanced() {
        let orders: Vec<_> = (0..ROUNDS).map(order).collect();
        for s in SIDES {
            for place in 0..6 {
                let n = orders.iter().filter(|o| o[place] == s).count();
                assert_eq!(n, ROUNDS / 6, "{s:?} in place {place}");
            }
        }
        for o in &orders {
            assert_eq!(orders.iter().filter(|x| *x == o).count(), 2);
        }
        for g in 0..ROUNDS / GROUP {
            let starts: std::collections::HashSet<usize> =
                (g * GROUP..(g + 1) * GROUP).map(|i| i % 6).collect();
            assert_eq!(starts.len(), 6);
        }
    }

    #[test]
    fn test_what_carried_the_pass_is_named() {
        assert_eq!(
            judge(fig(1.2, 0.5, 1.0, 1.0), FLOOR, KEPT, true),
            Outcome::BeatsFsys
        );
        assert_eq!(
            judge(fig(1.19, 0.9, 1.0, 1.0), FLOOR, KEPT, true),
            Outcome::FloorOnly
        );
        assert_eq!(
            judge(fig(1.19, 0.89, 1.0, 1.0), FLOOR, KEPT, true),
            Outcome::Red
        );
    }

    /// Noise excuses nothing: it is said, and only of a miss.
    #[test]
    fn test_noise_turns_only_a_miss() {
        for c in [0.89, 1.11] {
            assert_eq!(
                judge(fig(1.1, 0.8, 1.0, c), FLOOR, KEPT, true),
                Outcome::Noisy
            );
            assert_eq!(
                judge(fig(1.3, 0.8, 1.0, c), FLOOR, KEPT, true),
                Outcome::BeatsFsys
            );
        }
        for c in [0.9, 1.1] {
            assert_eq!(
                judge(fig(1.1, 0.8, 1.0, c), FLOOR, KEPT, true),
                Outcome::Red
            );
        }
    }

    /// A point that is not required may miss the target, not its own past;
    /// a required one is not held against the last release.
    #[test]
    fn test_a_known_miss_must_not_get_worse() {
        assert_eq!(
            judge(fig(0.9, 0.7, 0.95, 1.0), FLOOR, KEPT, false),
            Outcome::KnownMiss
        );
        assert_eq!(
            judge(fig(0.9, 0.7, 0.94, 1.0), FLOOR, KEPT, false),
            Outcome::Red
        );
        assert_eq!(
            judge(fig(0.9, 0.7, 0.94, 1.2), FLOOR, KEPT, false),
            Outcome::Noisy
        );
        assert_eq!(
            judge(fig(1.3, 0.9, 0.94, 1.0), FLOOR, KEPT, false),
            Outcome::Red
        );
        assert_eq!(
            judge(fig(1.3, 0.9, 0.94, 1.0), FLOOR, KEPT, true),
            Outcome::BeatsFsys
        );
        // A p99 is given more room.
        let p99 = |last| judge(fig(0.9, 0.7, last, 1.0), FLOOR_P99, KEPT_P99, false);
        assert_eq!((p99(0.8), p99(0.79)), (Outcome::KnownMiss, Outcome::Red));
        assert!(!required(64, true) && !required(256, true));
        for (n, l) in [(1, true), (16, true), (64, false), (256, false)] {
            assert!(required(n, l), "{n} {l}");
        }
    }

    #[test]
    fn test_a_missing_figure_is_red() {
        for k in 0..4 {
            let mut f = fig(2.0, 2.0, 2.0, 1.0);
            *[&mut f.fsys, &mut f.floor, &mut f.last, &mut f.control][k] = None;
            assert_eq!(judge(f, FLOOR, KEPT, true), Outcome::Red);
            assert_eq!(judge(f, FLOOR, KEPT, false), Outcome::Red);
        }
        assert_eq!(worst(&[]), "FAIL");
    }

    #[test]
    fn test_the_worst_outcome_is_the_verdict() {
        use Outcome::{BeatsFsys, FloorOnly, KnownMiss, Noisy, Red};
        assert_eq!(worst(&[BeatsFsys, FloorOnly, KnownMiss]), "PASS");
        assert_eq!(worst(&[BeatsFsys, Noisy]), "TOO NOISY");
        assert_eq!(worst(&[Noisy, Red]), "FAIL");
    }

    /// Commits of `us` each, `per` a round.
    fn flat(us: f64, per: usize) -> Rounds {
        vec![vec![us; per]; ROUNDS]
    }

    /// Rates and p99s both read above 1 where store-io is better, and a p99
    /// needs its commits.
    #[test]
    fn test_figures_point_the_same_way() {
        let r = [
            flat(100.0, 200),
            flat(100.0, 200),
            flat(90.0, 200),
            flat(99.0, 200),
            flat(150.0, 200),
            flat(400.0, 50),
        ];
        let [rate, p99] = figures(&r);
        for f in [rate, p99] {
            assert!((f.fsys.unwrap() - 1.5).abs() < 1e-9);
            assert!((f.floor.unwrap() - 0.9).abs() < 1e-9);
            assert!((f.last.unwrap() - 1.0).abs() < 1e-9);
            assert!((f.control.unwrap() - 90.0 / 99.0).abs() < 1e-9);
        }
        let mut few = r;
        few[Side::Fsys as usize] = flat(150.0, 166);
        let [rate, p99] = figures(&few);
        assert!(rate.fsys.is_some());
        assert_eq!(p99.fsys, None, "996 commits a group");
    }

    /// The least a round makes is enough for every group.
    #[test]
    fn test_every_group_reaches_its_commits() {
        assert!(p99s(&flat(1.0, LEAST_A_ROUND)).is_some());
        assert!(p99s(&flat(1.0, LEAST_A_ROUND - 1)).is_none());
    }

    #[test]
    fn test_a_jump_names_the_sides_that_took_it() {
        let mut r: [Rounds; 6] = std::array::from_fn(|_| flat(100.0, 10));
        r[Side::Store as usize][3] = vec![151.0; 10];
        r[Side::Fsys as usize][3] = vec![200.0; 10];
        r[Side::Batch as usize][4] = vec![149.0; 10];
        assert_eq!(jumped(&r, 3), ["store-io", "fsys"]);
        assert!(jumped(&r, 4).is_empty());
    }
}
