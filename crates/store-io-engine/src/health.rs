//! Looks at a drive's health while a store or directory is open (DUR-04).
//!
//! `PowerSafe` rests on the drive's word that the backup of its cache works,
//! so the word is asked for again: a durable write that finds the last good
//! look older than [`DUE_NS`] starts a new one, and goes on under the last.
//! The look runs on a thread of its own that lives for it alone (a look costs
//! about as much as thirty small writes, and a drive may never answer), so an
//! idle store does nothing and no other write waits. Each drive under a store
//! has looks of its own: one that never answers hides nothing another says.
//! At a drive that its reader can name ([`HealthReader::drive`]) at most one
//! look is out in the whole process, whichever store asked: the others that
//! want one join it ([`OUT`]), so a drive that never answers keeps one thread,
//! however often a store on it is opened.
//!
//! - The backup has failed: [`Watch::now`] says so from then on.
//! - The look failed: it says nothing about the drive. It is tried again
//!   after [`RETRY_NS`]; the last good look goes on counting.
//! - No good look for [`STALE_NS`]: writes are durable as far as anyone
//!   knows only after a flush, until a look is good again. The write that
//!   comes first after such a pause waits for the look it starts, as long
//!   as the drive takes (no timed waits here: OBS-03); the others do not.
//!
//! The clock goes on while the machine sleeps.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use store_io_core::class::{DurabilityClass, Reason};
use store_io_core::decide::{Trust, decide};
use store_io_core::error::{Error, FirstCause, OsError};
use store_io_core::evidence::{Evidence, Tri};
use store_io_core::id::RegionId;
use store_io_platform::{Clock, HealthLook, HealthReader, Platform};

use crate::store::{Inner, Policy, Store, policy_of};

/// A good look younger than this starts no new one.
pub(crate) const DUE_NS: u64 = 10_000_000_000;
/// A good look at least this old backs no receipt.
pub(crate) const STALE_NS: u64 = 60_000_000_000;
/// The least time between two looks after one that failed.
pub(crate) const RETRY_NS: u64 = 1_000_000_000;

/// What a receipt made now may rest on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Standing {
    /// A good look less than [`STALE_NS`] old.
    Good,
    /// None: the drive's health is not known.
    Stale,
    /// The backup has failed; the last look says whether the drive reports
    /// a volatile cache now.
    Failed(Tri),
}

/// What is known of the drive under a store or directory
/// ([`Store::health`], [`Directory::health`](crate::Directory::health)).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HealthReport {
    /// What the drive last said. Of several under one volume, what all of
    /// them said: `BackupFailed` if one did.
    pub state: HealthState,
    /// How long ago the last look began that found the backup working, the
    /// machine's sleep counted; the first is the open's own. Of several
    /// drives, the one longest without. `None` where none is needed.
    pub last_good: Option<Duration>,
    /// Why the last look said nothing, if it did not.
    pub unread: Option<HealthUnread>,
    /// How far each append region was durable, at least, when the last good
    /// look began. If the backup has failed since, what was acknowledged
    /// after that may be lost in a power cut: copy it to another drive
    /// before one. Empty before the first look after the open.
    pub durable: Vec<DurableEnd>,
}

impl HealthReport {
    pub(crate) const fn not_needed() -> Self {
        Self {
            state: HealthState::NotNeeded,
            last_good: None,
            unread: None,
            durable: Vec::new(),
        }
    }
}

/// How far an append region was durable ([`HealthReport::durable`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DurableEnd {
    /// The region.
    pub region: RegionId,
    /// Every byte before this offset was durable.
    pub end: u64,
}

/// The health of the drive as it bears on durability
/// ([`HealthReport::state`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HealthState {
    /// The class does not rest on the drive's health (it is not
    /// [`DurabilityClass::PowerSafe`], the store is read-only, or the
    /// directory has not probed its device yet): nothing is asked.
    NotNeeded,
    /// The backup of the drive's cache works: receipts say `PowerSafe`.
    Good,
    /// No look has said so for a minute: durable writes are flushed, and
    /// receipts say `FlushRequired`, until one does.
    Unknown,
    /// The drive reports that the backup has failed.
    BackupFailed,
}

/// Why a look at the drive's health said nothing
/// ([`HealthReport::unread`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HealthUnread {
    /// The drive cannot be asked while the store is open: with the OS error
    /// if it was refused (no right to its device node, no such node).
    CannotAsk(Option<OsError>),
    /// The drive was asked, and that failed.
    Failed(OsError),
    /// The drive answered without saying whether the backup works.
    NotSaid,
    /// The system started no thread for the look.
    NoThread,
}

/// Runs a look beside its caller.
type Beside = fn(Box<dyn FnOnce() + Send>) -> std::io::Result<()>;

/// On a thread of its own, detached: a look that never returns holds up no
/// close.
fn on_a_thread(look: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("store-io-health".to_owned())
        .spawn(look)
        .map(drop)
}

/// A look that is out at a drive its reader can name, and who joined it.
struct Out {
    drive: u128,
    /// The process that started it: a child of a fork has this entry, but
    /// not the look's thread.
    process: u32,
    /// The watches that wait for its end beside the one that started it,
    /// and which of their drives it is. They are not kept open by it.
    joined: Vec<(Weak<Watch>, usize)>,
}

/// The looks that are out in this process, one a drive at most. Locked with
/// a watch's lock held or with none, and no watch is locked under it.
static OUT: Mutex<Vec<Out>> = Mutex::new(Vec::new());

fn looks_out() -> MutexGuard<'static, Vec<Out>> {
    OUT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One drive under the store or directory.
struct Drive {
    /// Which drive it is, if its reader can say ([`HealthReader::drive`]).
    id: Option<u128>,
    /// The reader, while no look of this watch's own is out.
    reader: Option<Box<dyn HealthReader>>,
    /// A look is out: the reader is with its thread, or still here where the
    /// look is another watch's ([`Self::joined`]).
    out: bool,
    /// Looks that have ended.
    ended: u64,
    /// When the last look ended, whatever it said: nobody waits for one that
    /// follows it within [`STALE_NS`].
    heard: u64,
    /// When the last good look began: what it says may have changed since.
    good: u64,
    /// No look starts before this; `u64::MAX` when nobody can ask.
    due: u64,
    /// The backup has failed: what the drive said of its cache then.
    failed: Option<Tri>,
    /// How far each append region was durable when the last good look began,
    /// and when the one that is out did.
    durable: Arc<[DurableEnd]>,
    durable_out: Arc<[DurableEnd]>,
    unread: Option<HealthUnread>,
}

impl Drive {
    /// The look that is out is another watch's.
    fn joined(&self) -> bool {
        self.out && self.reader.is_some()
    }
}

struct State {
    beside: Beside,
    /// At least one.
    drives: Vec<Drive>,
}

impl State {
    /// The backup of a drive has failed: what those drives say of their
    /// caches. A flush counts only where each of them reports one.
    fn failed(&self) -> Option<Tri> {
        self.drives
            .iter()
            .filter_map(|d| d.failed)
            .reduce(|a, b| match (a, b) {
                (Tri::No, _) | (_, Tri::No) => Tri::No,
                (Tri::Unknown, _) | (_, Tri::Unknown) => Tri::Unknown,
                (Tri::Yes, Tri::Yes) => Tri::Yes,
            })
    }

    /// The drive whose last good look is the oldest. How far a region was
    /// durable before that look, it was before every other drive's too.
    fn oldest(&self) -> Option<&Drive> {
        self.drives.iter().min_by_key(|d| d.good)
    }
}

/// The health of the drives under one store or directory.
pub(crate) struct Watch {
    clock: Clock,
    /// By what the drives whose backup failed say of their caches: nothing
    /// more is written then, so nobody is asked or waited for any more.
    refuses: [bool; 3],
    /// The oldest [`Drive::good`].
    good: AtomicU64,
    /// The earliest [`Drive::due`] of those with no look out (`u64::MAX`:
    /// none), 0 once a backup has failed.
    due: AtomicU64,
    state: Mutex<State>,
    done: Condvar,
}

/// A look that is out, with the thread that makes it. Dropped without an
/// answer it still ends: nobody waits for it any more.
struct Job {
    watch: Arc<Watch>,
    drive: usize,
    /// Its entry in [`OUT`], if it has one.
    id: Option<u128>,
    /// Until the drive is asked.
    reader: Option<Box<dyn HealthReader>>,
    /// It has ended.
    over: bool,
}

impl Job {
    fn run(mut self) {
        if let Some(mut r) = self.reader.take() {
            let began = (self.watch.clock)();
            let found = r.look();
            self.over = true;
            let joined = self.leave();
            self.watch.end(self.drive, Some(r), began, found);
            for (watch, i) in joined {
                watch.end(i, None, began, found);
            }
        }
    }

    /// Takes the look out of [`OUT`]: from here on nobody joins it. Those
    /// who did, as far as they are still open.
    fn leave(&self) -> Vec<(Arc<Watch>, usize)> {
        let Some(id) = self.id else {
            return Vec::new();
        };
        let mut out = looks_out();
        let me = std::process::id();
        let Some(at) = out.iter().position(|o| o.drive == id && o.process == me) else {
            return Vec::new();
        };
        let left = out.swap_remove(at);
        drop(out);
        let open = |(w, i): (Weak<Watch>, usize)| w.upgrade().map(|w| (w, i));
        left.joined.into_iter().filter_map(open).collect()
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if !self.over {
            let joined = self.leave();
            let mut st = self.watch.lock();
            self.watch
                .ended_unsaid(&mut st, self.drive, self.reader.take());
            drop(st);
            self.watch.done.notify_all();
            for (watch, i) in joined {
                watch.joined_unsaid(i);
            }
        }
    }
}

/// Makes every look of `jobs`, the first on this thread and each other on
/// one of its own. A thread that does not start drops its job.
fn look_at_all(beside: Beside, jobs: Vec<Job>) {
    let mut jobs = jobs.into_iter();
    let first = jobs.next();
    for job in jobs {
        let _started = beside(Box::new(move || job.run()));
    }
    if let Some(job) = first {
        job.run();
    }
}

// A reader's panic is met by `Job` and a poisoned lock is taken as it is: a
// caller that unwound finds a watch it can go on asking.
impl std::panic::UnwindSafe for Watch {}
impl std::panic::RefUnwindSafe for Watch {}

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watch")
            .field("standing", &self.peek())
            .finish_non_exhaustive()
    }
}

impl Watch {
    /// A watch on drives whose health was good when read at `good` on
    /// `clock`. `readers`: what asks them, one each, or why there is none;
    /// `refuses`: by what a drive whose backup failed says of its cache
    /// ([`index`]), whether nothing more is written then.
    pub(crate) fn new(
        clock: Clock,
        good: u64,
        readers: Result<Vec<Box<dyn HealthReader>>, Option<OsError>>,
        refuses: [bool; 3],
    ) -> Arc<Self> {
        let drive = |reader: Option<Box<dyn HealthReader>>, unread| Drive {
            id: reader.as_ref().and_then(|r| r.drive()),
            due: if reader.is_some() {
                good.saturating_add(DUE_NS)
            } else {
                u64::MAX
            },
            reader,
            out: false,
            ended: 0,
            heard: good,
            good,
            failed: None,
            durable: Arc::new([]),
            durable_out: Arc::new([]),
            unread,
        };
        let drives = match readers {
            Ok(all) if !all.is_empty() => all.into_iter().map(|r| drive(Some(r), None)).collect(),
            none => vec![drive(
                None,
                Some(HealthUnread::CannotAsk(none.err().flatten())),
            )],
        };
        let st = State {
            beside: on_a_thread,
            drives,
        };
        let watch = Self {
            clock,
            refuses,
            good: AtomicU64::new(good),
            due: AtomicU64::new(u64::MAX),
            state: Mutex::new(st),
            done: Condvar::new(),
        };
        watch.sum_up(&watch.lock());
        Arc::new(watch)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What a receipt made now may rest on; starts a look if one is due.
    /// Called after the write has completed. While no look is due it reads
    /// the clock and two words. `durable`, `waits`: as for [`Health::now`].
    pub(crate) fn now(
        self: &Arc<Self>,
        durable: impl Fn() -> Vec<DurableEnd>,
        waits: bool,
    ) -> Standing {
        let now = (self.clock)();
        // `due` first: once a look that failed to say anything, or a good
        // one, has set it, that look's `good` is seen too.
        if now < self.due.load(Ordering::Acquire) {
            return if self.stale(now) {
                Standing::Stale
            } else {
                Standing::Good
            };
        }
        self.now_slow(now, durable, waits)
    }

    /// Whether the last good look counts, and none since has found the
    /// backup failed: the clock and two words.
    pub(crate) fn good_now(&self) -> bool {
        self.due.load(Ordering::Acquire) != 0 && !self.stale((self.clock)())
    }

    fn stale(&self, now: u64) -> bool {
        now.saturating_sub(self.good.load(Ordering::Acquire)) >= STALE_NS
    }

    /// Sets the two words that [`Self::now`] reads, from every drive's.
    fn sum_up(&self, st: &State) {
        let due = if st.failed().is_some() {
            // Never `now < 0`: every caller takes the slow path from here on
            // and finds it.
            0
        } else {
            let free = st.drives.iter().filter(|d| !d.out);
            free.map(|d| d.due).min().unwrap_or(u64::MAX)
        };
        let good = st.oldest().map_or(0, |d| d.good);
        self.good.store(good, Ordering::Release);
        self.due.store(due, Ordering::Release);
    }

    /// Whether a drive's backup has failed so that nothing more is written:
    /// no other answer changes that.
    fn settled(&self, st: &State) -> bool {
        st.failed().is_some_and(|c| self.refuses[index(c)])
    }

    fn standing(&self, st: &State) -> Standing {
        match st.failed() {
            Some(cache) => Standing::Failed(cache),
            None if self.stale((self.clock)()) => Standing::Stale,
            None => Standing::Good,
        }
    }

    #[cold]
    fn now_slow(
        self: &Arc<Self>,
        now: u64,
        durable: impl Fn() -> Vec<DurableEnd>,
        waits: bool,
    ) -> Standing {
        let mut st = self.lock();
        let (mut due, mut mine) = (Vec::new(), Vec::new());
        let settled = self.settled(&st);
        for (i, d) in st.drives.iter().enumerate() {
            if settled || d.out || d.failed.is_some() || now < d.due {
                continue;
            }
            due.push(i);
            // The first after a pause waits for the looks it started. The
            // others do not: they flush. Nor does anyone while the drive
            // goes on saying nothing.
            let old = |then: u64| now.saturating_sub(then) >= STALE_NS;
            if waits && old(d.heard) && old(d.good) {
                mine.push((i, d.ended + 1));
            }
        }
        self.start(&mut st, &due, durable);
        while !self.settled(&st) && mine.iter().any(|&(i, look)| st.drives[i].ended < look) {
            st = self.done.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        self.standing(&st)
    }

    /// Starts a look at each drive of `which`, none of which is out: here
    /// one thread, whatever their number, which starts the others. A look
    /// that another watch has out at one of them is joined instead.
    fn start(
        self: &Arc<Self>,
        st: &mut State,
        which: &[usize],
        durable: impl Fn() -> Vec<DurableEnd>,
    ) {
        if which.is_empty() {
            return;
        }
        let ends: Arc<[DurableEnd]> = durable().into();
        let mut jobs = Vec::with_capacity(which.len());
        // Held until the first thread runs: nobody joins a look that is not
        // made after all.
        let mut out = looks_out();
        let me = std::process::id();
        out.retain(|o| o.process == me);
        for &i in which {
            let d = &mut st.drives[i];
            let Some(reader) = d.reader.take() else {
                continue;
            };
            d.out = true;
            if let Some(o) = out.iter_mut().find(|o| Some(o.drive) == d.id) {
                // `ends` was read after that look began: it says nothing of
                // how far a region was durable then.
                d.reader = Some(reader);
                o.joined.retain(|(w, _)| w.strong_count() > 0);
                o.joined.push((Arc::downgrade(self), i));
                continue;
            }
            if let Some(drive) = d.id {
                out.push(Out {
                    drive,
                    process: me,
                    joined: Vec::new(),
                });
            }
            d.durable_out = Arc::clone(&ends);
            jobs.push(Job {
                watch: Arc::clone(self),
                drive: i,
                id: d.id,
                reader: Some(reader),
                over: false,
            });
        }
        if jobs.is_empty() {
            drop(out);
            self.sum_up(st);
            return;
        }
        // Kept here until the thread runs: if it cannot be started, the
        // readers are not lost with it, and no job is dropped under the lock.
        let (beside, slot) = (st.beside, Arc::new(Mutex::new(jobs)));
        let hers = Arc::clone(&slot);
        let take = |s: &Mutex<Vec<Job>>| {
            std::mem::take(&mut *s.lock().unwrap_or_else(PoisonError::into_inner))
        };
        if beside(Box::new(move || look_at_all(beside, take(&hers)))).is_err() {
            for mut job in take(&slot) {
                job.over = true;
                out.retain(|o| Some(o.drive) != job.id);
                self.ended_unsaid(st, job.drive, job.reader.take());
            }
        }
        drop(out);
        self.sum_up(st);
    }

    /// A look at drive `i` ended without an answer: no thread was started
    /// for it (`reader` is back, and asked again later), or its reader
    /// panicked (nobody asks that drive again).
    fn ended_unsaid(&self, st: &mut State, i: usize, reader: Option<Box<dyn HealthReader>>) {
        let now = (self.clock)();
        let d = &mut st.drives[i];
        (d.unread, d.due) = if reader.is_some() {
            (Some(HealthUnread::NoThread), now.saturating_add(RETRY_NS))
        } else {
            (Some(HealthUnread::CannotAsk(None)), u64::MAX)
        };
        d.reader = reader;
        d.out = false;
        d.heard = now;
        d.ended += 1;
        self.sum_up(st);
    }

    /// The look at drive `i` that this watch joined ended without an answer:
    /// the drive is asked again later, with this watch's own reader.
    fn joined_unsaid(&self, i: usize) {
        let now = (self.clock)();
        let mut st = self.lock();
        if let Some(d) = st.drives.get_mut(i) {
            d.due = now.saturating_add(RETRY_NS);
            d.out = false;
            d.heard = now;
            d.ended += 1;
        }
        self.sum_up(&st);
        drop(st);
        self.done.notify_all();
    }

    /// A look at drive `i` that began at `began` ended; `reader` is back, or
    /// `None` where another watch had made the look.
    fn end(
        &self,
        i: usize,
        reader: Option<Box<dyn HealthReader>>,
        began: u64,
        found: Result<HealthLook, OsError>,
    ) {
        let now = (self.clock)();
        let mut st = self.lock();
        if let Some(d) = st.drives.get_mut(i) {
            d.heard = now;
            d.due = now.saturating_add(RETRY_NS);
            match found {
                Ok(l) if l.backup_failed == Tri::Yes => {
                    d.failed = Some(l.cache_present);
                    d.unread = None;
                }
                Ok(l) if l.backup_failed == Tri::No => {
                    d.unread = None;
                    // Also where the look was joined: at most one is out at a
                    // drive, so it began after this watch's own last one, for
                    // which `durable_out` was read. It may have begun before
                    // this watch's open, whose look is then the later one.
                    d.durable = Arc::clone(&d.durable_out);
                    d.good = d.good.max(began);
                    d.due = d.good.saturating_add(DUE_NS);
                }
                Ok(_) => d.unread = Some(HealthUnread::NotSaid),
                Err(e) => d.unread = Some(HealthUnread::Failed(e)),
            }
            if reader.is_some() {
                d.reader = reader;
            }
            d.out = false;
            d.ended += 1;
        }
        self.sum_up(&st);
        drop(st);
        self.done.notify_all();
    }

    /// As [`Self::now`], but starts no look and waits for none.
    pub(crate) fn peek(&self) -> Standing {
        self.standing(&self.lock())
    }

    /// Looks now, whatever is due, and waits for every drive's answer, or
    /// one that settles it. A look that is out already counts, whoever has
    /// it out, unless `anew`: it may have had its answer before this call
    /// began.
    pub(crate) fn look(
        self: &Arc<Self>,
        durable: impl Fn() -> Vec<DurableEnd>,
        anew: bool,
    ) -> Standing {
        let mut st = self.lock();
        let first: Vec<u64> = st.drives.iter().map(|d| d.ended).collect();
        let more = |d: &Drive| if d.out && anew { 2 } else { 1 };
        let mut want: Vec<u64> = st.drives.iter().map(|d| d.ended + more(d)).collect();
        while !self.settled(&st) {
            let left = |(i, d): (usize, &Drive)| {
                let asks = d.failed.is_none() && d.ended < want[i];
                (asks && (d.out || d.reader.is_some())).then_some((i, d.out))
            };
            let left: Vec<(usize, bool)> = st.drives.iter().enumerate().filter_map(left).collect();
            if left.is_empty() {
                break;
            }
            let free: Vec<usize> = left.iter().filter(|l| !l.1).map(|l| l.0).collect();
            self.start(&mut st, &free, &durable);
            // One that was joined was out before this call, if it is the
            // first; one that follows it began after its end.
            for &i in &free {
                let d = &st.drives[i];
                if anew && d.joined() && d.ended == first[i] {
                    want[i] = first[i] + 2;
                }
            }
            // One whose thread did not start has ended here.
            if left.iter().any(|&(i, _)| st.drives[i].out) {
                st = self.done.wait(st).unwrap_or_else(PoisonError::into_inner);
            }
        }
        self.standing(&st)
    }

    /// What is known, without a look, `standing` with it.
    fn report(&self, standing: Standing) -> HealthReport {
        let now = (self.clock)();
        let st = self.lock();
        HealthReport {
            state: match standing {
                Standing::Good => HealthState::Good,
                Standing::Stale => HealthState::Unknown,
                Standing::Failed(_) => HealthState::BackupFailed,
            },
            last_good: Some(Duration::from_nanos(
                now.saturating_sub(self.good.load(Ordering::Acquire)),
            )),
            unread: st.drives.iter().find_map(|d| d.unread),
            durable: st.oldest().map_or(Vec::new(), |d| d.durable.to_vec()),
        }
    }
}

/// The health of the drives under a `PowerSafe` store or directory, and what
/// its writes rest on as that stands, worked out once.
#[derive(Debug)]
pub(crate) struct Health {
    watch: Arc<Watch>,
    good: Policy,
    stale: Policy,
    /// By what the drive says of its cache now ([`Tri::Yes`], `No`,
    /// `Unknown`): `None` where the caller's trust does not carry a store on
    /// such a drive.
    failed: [Option<Policy>; 3],
    /// Tickets given out while the health was not known to be good
    /// ([`Self::mark`]).
    unbacked: AtomicU64,
}

const fn index(cache: Tri) -> usize {
    match cache {
        Tri::Yes => 0,
        Tri::No => 1,
        Tri::Unknown => 2,
    }
}

impl Health {
    /// Of the drives under `file`, classed `PowerSafe` by `good` on `ev`,
    /// which was read at `looked` ([`sleep_now`]).
    pub(crate) fn new<P: Platform>(
        platform: &P,
        (dir, file): (&P::Dir, &P::File),
        ev: &Evidence,
        trust: &Trust,
        good: Policy,
        looked: u64,
    ) -> Self {
        let (stale, failed) = without_a_good_look(ev, trust, good);
        let refuses = failed.map(|p| p.is_none());
        let watch = match platform.sleep_clock() {
            Some(clock) => {
                let readers = platform.health_readers(dir, file).map_err(Some);
                Watch::new(clock, looked, readers, refuses)
            }
            // No clock that counts sleep: how old a look is, nobody knows.
            None => Watch::new(Arc::new(|| u64::MAX - 1), 0, Err(None), refuses),
        };
        Self {
            watch,
            good,
            stale,
            failed,
            unbacked: AtomicU64::new(0),
        }
    }

    /// What a write that has completed rests on now; `None` once the drive's
    /// backup has failed and the caller's trust does not carry such a drive.
    /// Starts a look when one is due; `durable`: how far each append region
    /// is durable, read before that look. `waits`: the first call after a
    /// pause may wait for the look it starts.
    pub(crate) fn now(&self, durable: impl Fn() -> Vec<DurableEnd>, waits: bool) -> Option<Policy> {
        // Read first: every write counted here has completed before the
        // question, so the answer holds for it too.
        let seen = self.unbacked.load(Ordering::Acquire);
        self.of(self.watch.now(durable, waits))
            .map(|p| Policy { seen, ..p })
    }

    /// The mark of a ticket for a write that has just completed: 0 while the
    /// drive's health is known to be good, else the count of such tickets. A
    /// receipt given without a flush covers those counted before it, never
    /// a later one.
    pub(crate) fn mark(&self) -> u64 {
        if self.watch.good_now() {
            return 0;
        }
        self.unbacked.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// As [`Self::now`], but starts no look and waits for none.
    pub(crate) fn peek(&self) -> Option<Policy> {
        self.of(self.watch.peek())
    }

    fn of(&self, standing: Standing) -> Option<Policy> {
        match standing {
            Standing::Good => Some(self.good),
            Standing::Stale => Some(self.stale),
            Standing::Failed(cache) => self.failed[index(cache)],
        }
    }

    /// Looks, and says what is known then.
    pub(crate) fn report(&self, durable: impl Fn() -> Vec<DurableEnd>) -> HealthReport {
        let standing = self.watch.look(durable, false);
        self.watch.report(standing)
    }
}

/// What writes rest on where `ev`, classed `PowerSafe` by `good`, says
/// nothing of the backup any more, and where it says that it failed (by the
/// cache, as [`Health::failed`]).
fn without_a_good_look(
    ev: &Evidence,
    trust: &Trust,
    good: Policy,
) -> (Policy, [Option<Policy>; 3]) {
    let with = |backup, cache: Option<Tri>| {
        let mut ev = ev.clone();
        ev.device.backup_failed = backup;
        ev.device.cache_present = cache.unwrap_or(ev.device.cache_present);
        let d = decide(&ev, trust);
        d.durable_open.proceeds().then(|| Policy {
            // The writes go out as they did.
            dsync: good.dsync,
            ..policy_of(&d)
        })
    };
    // Not knowing refuses nothing (DUR-04): what an open would refuse goes
    // on with flushes, under the label it has. (No `PowerSafe` evidence is
    // refused so today; the tests go through all of it.)
    let stale = with(Tri::Unknown, None).unwrap_or(Policy {
        class: DurabilityClass::FlushRequired,
        flush: true,
        ..good
    });
    let failed = [Tri::Yes, Tri::No, Tri::Unknown].map(|c| with(Tri::Yes, Some(c)));
    (stale, failed)
}

/// The platform's `sleep_clock` now, read before a probe (0 without one).
pub(crate) fn sleep_now<P: Platform>(platform: &P) -> u64 {
    platform.sleep_clock().map_or(0, |c| c())
}

/// Why nothing more is written once the backup has failed.
pub(crate) fn backup_failed() -> FirstCause {
    FirstCause::reported(Reason::BackupFailed)
}

/// What a write that has completed rests on, read once for its flush and its
/// receipt.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Backed {
    /// The flush that covers it, `u64::MAX` where none is needed (0: already
    /// durable, or not flushed yet).
    pub(crate) need: u64,
    /// A flush backs it.
    pub(crate) synced: bool,
    pub(crate) policy: Policy,
}

/// What a header or table write rests on ([`Inner::metadata_policy`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rests<'a> {
    pub(crate) policy: Policy,
    /// Asked again once the write has completed.
    health: Option<&'a Health>,
}

impl Rests<'_> {
    /// On `policy` alone: an open's writes, and those whose caller asks for
    /// the drive's health itself ([`Store::slot_backing`]).
    pub(crate) const fn on(policy: Policy) -> Self {
        Self {
            policy,
            health: None,
        }
    }

    /// Whether a write that has just completed needs a flush.
    ///
    /// # Errors
    ///
    /// The drive's backup has failed, and the store may write no more.
    pub(crate) fn needs_flush(&self) -> Result<bool, FirstCause> {
        match self.health {
            None => Ok(self.policy.flush),
            Some(h) => h.peek().map(|now| now.flush).ok_or_else(backup_failed),
        }
    }
}

impl<P: Platform> Inner<P> {
    /// For a write of the store's own metadata: with a flush after it unless
    /// the drive's health is known to be good then. Starts no look and waits
    /// for none. Poisons a store that may write no more, so the write is
    /// refused.
    pub(crate) fn metadata_policy(&self) -> Rests<'_> {
        let health = self.health.as_ref();
        if health.is_some_and(|h| h.peek().is_none()) {
            self.domain.poison(backup_failed());
        }
        Rests {
            policy: self.policy,
            health,
        }
    }
}

impl<P: Platform> Store<P>
where
    P::Queue: Send,
{
    /// What a write that has completed rests on now (DUR-04): asked once
    /// after it, before its flush, if any, and its receipt. Starts a look at
    /// the drive's health when one is due, and may wait for it after a pause.
    ///
    /// # Errors
    ///
    /// `Poisoned` when the drive has reported its backup failed and the
    /// store's trust does not carry such a drive: the store takes no more
    /// writes.
    pub(crate) fn backing(&self) -> Result<Policy, Error> {
        self.backed(true)
    }

    /// [`Self::backing`], the drive asked now and its answer waited for,
    /// however new the last one is: for a call after which the source of
    /// what it wrote may be deleted.
    pub(crate) fn backing_now(&self) -> Result<Policy, Error> {
        if let Some(health) = &self.inner.health {
            let _known = health.watch.look(|| self.durable_ends(), true);
        }
        self.backing()
    }

    /// [`Self::backing`] for a call that does not block: waits for no look.
    pub(crate) fn backing_at_once(&self) -> Result<Policy, Error> {
        self.backed(false)
    }

    fn backed(&self, waits: bool) -> Result<Policy, Error> {
        let inner = &self.inner;
        let Some(health) = &inner.health else {
            return Ok(inner.policy);
        };
        health
            .now(|| self.durable_ends(), waits)
            .ok_or_else(|| self.stop_for_backup())
    }

    #[cold]
    fn stop_for_backup(&self) -> Error {
        let domain = &self.inner.domain;
        domain.poison(backup_failed());
        self.wake_frontiers();
        Error::Poisoned {
            first: domain.poisoned().unwrap_or_else(backup_failed),
        }
    }

    /// What a header slot written just now rests on, `flushed` if its write
    /// ended with a flush. Its flush now where the drive's health turns out
    /// not to be known.
    ///
    /// # Errors
    ///
    /// As [`Self::backing`]; `DurabilityUnknown` or `Poisoned` of the flush.
    pub(crate) fn slot_backing(&self, flushed: Option<u64>) -> Result<Backed, Error> {
        let policy = self.backing()?;
        let need = match flushed {
            Some(need) => need,
            None if policy.flush => {
                let need = self.inner.domain.ticket();
                self.barrier_to(need)?;
                need
            }
            None => u64::MAX,
        };
        Ok(Backed {
            need,
            synced: need != u64::MAX,
            policy,
        })
    }

    /// How far each append region is durable now.
    fn durable_ends(&self) -> Vec<DurableEnd> {
        self.regions_snapshot()
            .iter()
            .filter_map(|r| {
                Some(DurableEnd {
                    region: r.id,
                    end: r.frontier.as_ref()?.durable(),
                })
            })
            .collect()
    }

    /// As a look that a write started comes back: the answer is known from
    /// here on, and no call has met it yet. For tests.
    #[cfg(feature = "sim-hooks")]
    #[doc(hidden)]
    pub fn look_alone(&self) {
        if let Some(health) = &self.inner.health {
            let _report = health.report(Vec::new);
        }
    }

    /// Asks the drive for its health now, and says what is known (DUR-04).
    ///
    /// A store classed [`DurabilityClass::PowerSafe`] rests on the drive's
    /// word that the backup of its cache works. While the store is open the
    /// drive is asked again by durable writes, at least ten seconds apart;
    /// this asks at once and waits for the answer, however long the drive
    /// takes. If the backup has failed, and the store was opened without
    /// [`Trust`] for such a drive, the store takes no more writes from here
    /// on; it goes on reading. Of any other store nothing is asked:
    /// [`HealthState::NotNeeded`].
    #[must_use]
    pub fn health(&self) -> HealthReport {
        let Some(health) = &self.inner.health else {
            return HealthReport::not_needed();
        };
        let report = health.report(|| self.durable_ends());
        if health.peek().is_none() {
            let _said_by_the_report = self.stop_for_backup();
        }
        report
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::mpsc::{Receiver, Sender, channel};

    use store_io_core::error::OsErrorSource;

    use super::*;

    const S: u64 = 1_000_000_000;

    /// A clock moved by hand, and a drive that answers what it is told, one
    /// answer a look; it says when it is asked.
    struct Asked {
        time: Arc<AtomicU64>,
        asked: Receiver<()>,
        answer: Sender<Result<HealthLook, OsError>>,
        watch: Arc<Watch>,
    }

    struct Reader {
        id: Option<u128>,
        asked: Sender<()>,
        answer: Receiver<Result<HealthLook, OsError>>,
    }

    impl HealthReader for Reader {
        fn look(&mut self) -> Result<HealthLook, OsError> {
            // Both closed: the test is over.
            let _told = self.asked.send(());
            self.answer.recv().unwrap_or(Err(refused()))
        }

        fn drive(&self) -> Option<u128> {
            self.id
        }
    }

    /// Runs `test` on a thread of its own, and fails where it has not ended
    /// after a minute: a caller that waits for an answer nobody gives is a
    /// fault, and would stop the whole run.
    fn within_a_minute(test: impl FnOnce() + Send + 'static) {
        let (over, ended) = channel::<()>();
        let run = std::thread::spawn(move || {
            let _over = over;
            test();
        });
        let limit = Duration::from_secs(60);
        assert_ne!(
            ended.recv_timeout(limit),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "still waiting"
        );
        if let Err(failed) = run.join() {
            std::panic::resume_unwind(failed);
        }
    }

    /// As without a caller's trust.
    const REFUSES: [bool; 3] = [false, true, true];

    fn drive() -> Asked {
        store_on(None, &Arc::new(AtomicU64::new(100 * S)))
    }

    /// A store opened now on the drive `id`. The looks that are out are the
    /// whole process's: every test has drives of its own ([`new_id`]).
    fn store_on(id: Option<u128>, time: &Arc<AtomicU64>) -> Asked {
        let (ask, asked) = channel();
        let (answer, answers) = channel();
        let reader = Reader {
            id,
            asked: ask,
            answer: answers,
        };
        let t = Arc::clone(time);
        let clock: Clock = Arc::new(move || t.load(Ordering::SeqCst));
        let now = time.load(Ordering::SeqCst);
        let watch = Watch::new(clock, now, Ok(vec![Box::new(reader)]), REFUSES);
        Asked {
            time: Arc::clone(time),
            asked,
            answer,
            watch,
        }
    }

    impl Asked {
        fn after(&self, ns: u64) {
            let _before = self.time.fetch_add(ns, Ordering::SeqCst);
        }

        /// Waits until the look that is out has ended.
        fn settled(&self) {
            let mut st = self.watch.lock();
            while st.drives[0].out {
                st = self.watch.done.wait(st).unwrap();
            }
        }

        fn now(&self) -> Standing {
            self.watch.now(Vec::new, true)
        }

        fn look(&self) -> Standing {
            self.watch.look(Vec::new, false)
        }

        fn good_ago(&self) -> u64 {
            let ago = self.watch.report(Standing::Good).last_good.unwrap();
            u64::try_from(ago.as_nanos()).unwrap()
        }

        fn unread(&self) -> Option<HealthUnread> {
            self.watch.report(Standing::Good).unread
        }

        fn says(&self, failed: Tri) {
            self.answer
                .send(Ok(HealthLook::new(failed, Tri::No)))
                .unwrap();
        }
    }

    fn refused() -> OsError {
        OsError {
            code: 5,
            source: OsErrorSource::Sim,
        }
    }

    #[test]
    fn test_a_fresh_look_starts_none() {
        let d = drive();
        d.after(DUE_NS - 1);
        assert_eq!(d.now(), Standing::Good);
        assert!(d.asked.try_recv().is_err() && !d.watch.lock().drives[0].out);
    }

    /// Due: one write starts the look and none waits for it, however long
    /// it takes; a second look never starts beside it.
    #[test]
    fn test_a_due_look_is_started_once_and_holds_up_nobody() {
        let d = drive();
        d.after(DUE_NS);
        for _ in 0..3 {
            assert_eq!(d.now(), Standing::Good);
        }
        d.asked.recv().unwrap();
        d.after(DUE_NS);
        assert_eq!(d.now(), Standing::Good);
        assert!(
            d.asked.try_recv().is_err(),
            "a second look beside the first"
        );
        d.says(Tri::No);
        d.settled();
        assert_eq!(d.unread(), None);
    }

    /// A good look counts from when it began: what it said may have changed
    /// since.
    #[test]
    fn test_a_good_look_counts_from_its_beginning() {
        let d = drive();
        d.after(DUE_NS);
        assert_eq!(d.now(), Standing::Good);
        d.asked.recv().unwrap();
        d.after(7 * S);
        d.says(Tri::No);
        d.settled();
        assert_eq!(d.good_ago(), 7 * S);
        d.after(DUE_NS - 7 * S - 1);
        assert_eq!(d.now(), Standing::Good);
        assert!(!d.watch.lock().drives[0].out);
        d.after(1);
        assert_eq!(d.now(), Standing::Good);
        d.asked.recv().unwrap();
        d.says(Tri::No);
    }

    /// A look that never returns: receipts rest on the last good one until
    /// it is too old, then on flushes, and no write waits.
    #[test]
    fn test_a_look_that_hangs_ends_power_safe_receipts() {
        let d = drive();
        d.after(DUE_NS);
        assert_eq!(d.now(), Standing::Good);
        d.asked.recv().unwrap();
        d.after(STALE_NS - DUE_NS - 1);
        assert_eq!(d.now(), Standing::Good);
        d.after(1);
        for _ in 0..3 {
            assert_eq!(d.now(), Standing::Stale);
        }
        // It answers after all, a whole STALE_NS after it began: too old, so
        // the drive is asked again, and writes go on with flushes until it
        // has answered.
        d.after(DUE_NS);
        d.says(Tri::No);
        d.settled();
        assert_eq!(d.good_ago(), STALE_NS);
        assert_eq!(d.now(), Standing::Stale);
        d.asked.recv().unwrap();
        d.says(Tri::No);
        d.settled();
        assert_eq!(d.now(), Standing::Good);
        assert_eq!(d.good_ago(), 0);
    }

    /// After a pause (a night, the machine asleep) the first write waits for
    /// the look it starts, and rests on it.
    #[test]
    fn test_the_first_write_after_a_pause_looks_first() {
        let d = drive();
        d.after(8 * 3600 * S);
        d.says(Tri::No);
        assert_eq!(d.now(), Standing::Good);
        assert_eq!(d.good_ago(), 0);
        d.after(8 * 3600 * S);
        d.says(Tri::Yes);
        assert_eq!(d.now(), Standing::Failed(Tri::No));
    }

    /// Only the first look after a pause is waited for: once one has said
    /// nothing, the drive may hang on the next and no write with it. A good
    /// answer ends that.
    #[test]
    fn test_a_drive_that_says_nothing_holds_up_no_second_write() {
        let d = drive();
        d.after(STALE_NS);
        d.answer.send(Err(refused())).unwrap();
        assert_eq!(d.now(), Standing::Stale);
        d.asked.recv().unwrap();
        for _ in 0..2 {
            d.after(RETRY_NS);
            // Unanswered until it has returned.
            assert_eq!(d.now(), Standing::Stale);
            d.asked.recv().unwrap();
            d.answer.send(Err(refused())).unwrap();
            d.settled();
        }
        d.after(RETRY_NS);
        assert_eq!(d.now(), Standing::Stale);
        d.asked.recv().unwrap();
        d.says(Tri::No);
        d.settled();
        assert_eq!(d.now(), Standing::Good);
        d.after(STALE_NS);
        d.says(Tri::Yes);
        assert_eq!(d.now(), Standing::Failed(Tri::No));
    }

    /// The system starts no thread: the write goes on, the report says why,
    /// and the drive is asked again once one starts.
    #[test]
    fn test_a_look_without_a_thread_is_made_later() {
        let d = drive();
        d.watch.lock().beside = |_look| Err(std::io::Error::other("no thread"));
        d.after(STALE_NS);
        assert_eq!(d.now(), Standing::Stale);
        assert_eq!(d.unread(), Some(HealthUnread::NoThread));
        d.watch.lock().beside = on_a_thread;
        d.after(RETRY_NS);
        d.says(Tri::No);
        assert_eq!(d.look(), Standing::Good);
        assert_eq!((d.good_ago(), d.unread()), (0, None));
    }

    /// A look asked for anew is not one that was out already: that one may
    /// have had its answer before.
    #[test]
    fn test_a_look_anew_begins_after_the_call() {
        let d = drive();
        d.after(DUE_NS);
        assert_eq!(d.now(), Standing::Good);
        d.asked.recv().unwrap();
        let watch = Arc::clone(&d.watch);
        let anew = std::thread::spawn(move || watch.look(Vec::new, true));
        // Time for the call to find the look that is out.
        std::thread::sleep(Duration::from_millis(100));
        // Its answer is from before the failure; the next one's is not.
        d.says(Tri::No);
        d.says(Tri::Yes);
        assert_eq!(anew.join().unwrap(), Standing::Failed(Tri::No));
    }

    /// A caller that may not block waits for no look, the first included.
    #[test]
    fn test_who_may_not_wait_does_not() {
        let d = drive();
        d.after(STALE_NS);
        assert_eq!(d.watch.now(Vec::new, false), Standing::Stale);
        d.asked.recv().unwrap();
        d.says(Tri::No);
        d.settled();
        assert_eq!(d.watch.now(Vec::new, false), Standing::Good);
    }

    /// A failure that a look has found and no call has met yet: the store's
    /// own next write is refused before anything of it reaches the drive.
    #[test]
    fn test_a_failure_found_before_a_header_is_written_refuses_it() {
        use store_io_sim::{SimConfig, SimPlatform};
        let p = SimPlatform::new(SimConfig::power_safe(9120));
        let dir = std::path::Path::new("/s");
        let s = Store::create(p.clone(), dir, crate::StoreOptions::default()).unwrap();
        let wal = s.provision_append_region("log", 4096).unwrap();
        let written = p.with_world(|w| {
            let now = w.writes();
            w.drive_health(0).backup_fails = Some(now);
            now
        });
        // Only the next write breaks the backup: one that says nothing.
        let _t = wal.append(&[1; 4096]).unwrap();
        let found = s.inner.health.as_ref().unwrap().watch.look(Vec::new, false);
        assert!(matches!(found, Standing::Failed(_)), "{found:?}");
        assert!(s.poisoned().is_none());
        let e = wal.recycle().unwrap_err();
        assert!(matches!(e, Error::Poisoned { .. }), "{e:?}");
        assert_eq!(p.with_world(|w| w.writes()), written + 1);
    }

    /// What was held across a panic can be used after it.
    #[test]
    fn test_a_directory_can_be_kept_across_a_panic() {
        fn unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        unwind_safe::<Health>();
    }

    /// A look that fails, or does not say, is no verdict: it is tried again
    /// a second later, and the last good one goes on counting.
    #[test]
    fn test_a_look_that_says_nothing_stops_nothing() {
        let d = drive();
        d.after(DUE_NS);
        for (answer, unread) in [
            (Err(refused()), HealthUnread::Failed(refused())),
            (
                Ok(HealthLook::new(Tri::Unknown, Tri::Unknown)),
                HealthUnread::NotSaid,
            ),
        ] {
            assert_eq!(d.now(), Standing::Good);
            d.asked.recv().unwrap();
            d.answer.send(answer).unwrap();
            d.settled();
            assert_eq!(d.unread(), Some(unread));
            d.after(RETRY_NS - 1);
            assert_eq!(d.now(), Standing::Good);
            assert!(!d.watch.lock().drives[0].out, "tried again too soon");
            d.after(1);
        }
        d.after(STALE_NS);
        d.answer.send(Err(refused())).unwrap();
        assert_eq!(d.now(), Standing::Stale);
        d.settled();
        // The next good look brings it back.
        d.after(RETRY_NS);
        d.says(Tri::No);
        let _started = d.now();
        d.settled();
        assert_eq!(d.now(), Standing::Good);
        assert_eq!(d.unread(), None);
    }

    #[test]
    fn test_a_failed_backup_is_final_and_keeps_the_last_good_look() {
        let d = drive();
        d.after(DUE_NS);
        assert_eq!(d.now(), Standing::Good);
        d.asked.recv().unwrap();
        d.says(Tri::Yes);
        d.settled();
        d.after(S);
        for _ in 0..2 {
            assert_eq!(d.now(), Standing::Failed(Tri::No));
            assert_eq!(d.look(), Standing::Failed(Tri::No));
        }
        assert!(d.asked.try_recv().is_err(), "asked again");
        assert_eq!(d.good_ago(), DUE_NS + S);
    }

    /// Asked for by the caller: a look at once, and its answer.
    #[test]
    fn test_a_look_asked_for_is_waited_for() {
        let d = drive();
        d.after(S);
        d.says(Tri::No);
        assert_eq!(d.look(), Standing::Good);
        assert_eq!(d.good_ago(), 0);
        d.says(Tri::Yes);
        assert_eq!(d.look(), Standing::Failed(Tri::No));
    }

    /// Whatever made a store `PowerSafe`, on every system and with every
    /// trust: without a word of its health it flushes and says no more than
    /// `FlushRequired`, and with a failed backup it flushes or stops.
    #[test]
    fn test_nothing_but_a_good_look_is_power_safe() {
        use store_io_core::class::CertId;
        use store_io_core::evidence::{Bus, FsKind, OsCacheMode, PlatformKind};
        let trusts = [
            Trust::default(),
            Trust::default().with_override_refusal(true),
            Trust::default().with_attestation(CertId(7)),
        ];
        let modes = [
            OsCacheMode::WriteBack,
            OsCacheMode::WriteThrough,
            OsCacheMode::Unknown,
        ];
        let tri = [Tri::Yes, Tri::No, Tri::Unknown];
        let mut found = 0;
        for platform in [
            PlatformKind::Linux,
            PlatformKind::Windows,
            PlatformKind::Sim,
        ] {
            for kind in [FsKind::Ext4, FsKind::Xfs, FsKind::Ntfs] {
                for (mode, bus) in modes
                    .iter()
                    .flat_map(|m| [Bus::Nvme, Bus::Unknown, Bus::Sata].map(|b| (*m, b)))
                {
                    for (present, enabled, flush) in tri
                        .iter()
                        .flat_map(|p| tri.map(|e| (*p, e)))
                        .flat_map(|(p, e)| tri.map(|f| (p, e, f)))
                    {
                        for trust in &trusts {
                            let mut ev = Evidence::unknown(platform);
                            ev.fs.kind = kind;
                            ev.fs.direct_io = Tri::Yes;
                            ev.fs.cow = Tri::No;
                            ev.device.bus = bus;
                            ev.device.os_cache_mode = mode;
                            ev.device.cache_present = present;
                            ev.device.cache_enabled = enabled;
                            ev.device.os_flush_supported = flush;
                            ev.device.backup_failed = Tri::No;
                            let d = decide(&ev, trust);
                            if d.class != DurabilityClass::PowerSafe {
                                continue;
                            }
                            found += 1;
                            let (stale, failed) = without_a_good_look(&ev, trust, policy_of(&d));
                            assert!(stale.flush, "{ev:?}");
                            assert!(stale.class != DurabilityClass::PowerSafe, "{ev:?}");
                            for f in failed.into_iter().flatten() {
                                assert!(f.flush, "{ev:?}");
                                assert!(f.class != DurabilityClass::PowerSafe, "{ev:?}");
                            }
                        }
                    }
                }
            }
        }
        assert!(found > 0, "no store is power-safe");
    }

    #[test]
    fn test_nobody_to_ask_is_stale_after_the_look_at_open() {
        let time = Arc::new(AtomicU64::new(0));
        let t = Arc::clone(&time);
        let clock: Clock = Arc::new(move || t.load(Ordering::SeqCst));
        let w = Watch::new(clock, 0, Err(Some(refused())), REFUSES);
        assert_eq!(w.now(Vec::new, true), Standing::Good);
        time.store(STALE_NS, Ordering::SeqCst);
        assert_eq!(w.now(Vec::new, true), Standing::Stale);
        assert_eq!(w.look(Vec::new, false), Standing::Stale);
        assert_eq!(
            w.report(Standing::Stale).unread,
            Some(HealthUnread::CannotAsk(Some(refused())))
        );
    }

    /// A reader that panics is not asked again, and nobody waits for it.
    #[test]
    fn test_a_reader_that_panics_ends_its_look() {
        struct Broken;
        impl HealthReader for Broken {
            fn look(&mut self) -> Result<HealthLook, OsError> {
                panic!("the backend's fault");
            }
        }
        let time = Arc::new(AtomicU64::new(0));
        let t = Arc::clone(&time);
        let clock: Clock = Arc::new(move || t.load(Ordering::SeqCst));
        let w = Watch::new(clock, 0, Ok(vec![Box::new(Broken)]), REFUSES);
        time.store(STALE_NS, Ordering::SeqCst);
        assert_eq!(w.now(Vec::new, true), Standing::Stale);
        assert_eq!(
            w.report(Standing::Stale).unread,
            Some(HealthUnread::CannotAsk(None))
        );
        assert_eq!(w.now(Vec::new, true), Standing::Stale);
        // Nobody is left to ask: no later call waits for an answer.
        time.store(8 * 3600 * S, Ordering::SeqCst);
        assert_eq!(w.now(Vec::new, true), Standing::Stale);
    }

    /// The test's ends of a [`Reader`].
    type Ends = (Receiver<()>, Sender<Result<HealthLook, OsError>>);

    /// Two drives under one store.
    struct Pair {
        time: Arc<AtomicU64>,
        watch: Arc<Watch>,
        each: [Ends; 2],
    }

    fn pair() -> Pair {
        let time = Arc::new(AtomicU64::new(100 * S));
        let mut readers: Vec<Box<dyn HealthReader>> = Vec::new();
        let each = [0, 1].map(|_| {
            let ((ask, asked), (answer, answers)) = (channel(), channel());
            readers.push(Box::new(Reader {
                id: None,
                asked: ask,
                answer: answers,
            }));
            (asked, answer)
        });
        let t = Arc::clone(&time);
        let clock: Clock = Arc::new(move || t.load(Ordering::SeqCst));
        let watch = Watch::new(clock, 100 * S, Ok(readers), REFUSES);
        Pair { time, watch, each }
    }

    impl Pair {
        fn after(&self, ns: u64) {
            let _before = self.time.fetch_add(ns, Ordering::SeqCst);
        }

        fn says(&self, i: usize, failed: Tri, cache: Tri) {
            let look = HealthLook::new(failed, cache);
            self.each[i].1.send(Ok(look)).unwrap();
        }

        fn asked(&self, i: usize) {
            self.each[i].0.recv().unwrap();
        }

        /// Waits until no look at drive `i` is out.
        fn settled(&self, i: usize) {
            let mut st = self.watch.lock();
            while st.drives[i].out {
                st = self.watch.done.wait(st).unwrap();
            }
        }

        fn now(&self) -> Standing {
            self.watch.now(Vec::new, true)
        }
    }

    /// One drive never answers, the other reports its failure: whoever waits
    /// has the answer at once, the write after a pause, the report and the
    /// look anew, whichever of the two is silent.
    #[test]
    fn test_a_silent_drive_hides_no_failure_of_another() {
        within_a_minute(a_silent_drive_hides_no_failure_of_another);
    }

    fn a_silent_drive_hides_no_failure_of_another() {
        for silent in [0, 1] {
            for call in 0..3 {
                let d = pair();
                d.after(STALE_NS);
                d.says(1 - silent, Tri::Yes, Tri::No);
                let got = match call {
                    0 => d.now(),
                    1 => d.watch.look(Vec::new, false),
                    _ => d.watch.look(Vec::new, true),
                };
                assert_eq!(got, Standing::Failed(Tri::No), "{silent} {call}");
                // Nothing is written any more, so nobody is asked again.
                d.asked(1 - silent);
                d.after(STALE_NS);
                assert_eq!(d.now(), Standing::Failed(Tri::No));
                assert_eq!(d.watch.look(Vec::new, true), Standing::Failed(Tri::No));
                assert!(d.each[1 - silent].0.try_recv().is_err(), "asked again");
            }
        }
    }

    /// Nor in a look that a write started and nobody waits for.
    #[test]
    fn test_a_silent_drive_hides_no_failure_from_the_next_write() {
        let d = pair();
        d.after(DUE_NS);
        assert_eq!(d.now(), Standing::Good);
        d.asked(0);
        d.asked(1);
        d.says(1, Tri::Yes, Tri::No);
        d.settled(1);
        assert_eq!(d.now(), Standing::Failed(Tri::No));
    }

    /// Good is what every drive says: one that says nothing ends `Good` a
    /// minute after its own last word, the other's good looks going on,
    /// whichever of the two is silent.
    #[test]
    fn test_every_drive_has_to_be_good() {
        for (answers, silent) in [(0, 1), (1, 0)] {
            let d = pair();
            for _ in 0..STALE_NS / DUE_NS - 1 {
                d.after(DUE_NS);
                assert_eq!(d.now(), Standing::Good);
                d.asked(answers);
                d.says(answers, Tri::No, Tri::No);
                d.settled(answers);
            }
            // Asked once: its look is still out.
            d.asked(silent);
            assert!(d.each[silent].0.try_recv().is_err());
            d.after(DUE_NS - 1);
            assert_eq!(d.now(), Standing::Good);
            let report = d.watch.report(Standing::Good);
            assert_eq!(
                report.last_good.unwrap().as_nanos(),
                u128::from(STALE_NS - 1)
            );
            d.after(1);
            assert_eq!(d.now(), Standing::Stale);
            d.says(silent, Tri::No, Tri::No);
            d.settled(silent);
            // That look began long ago; the next good one ends it.
            assert_eq!(d.now(), Standing::Good);
        }
    }

    /// A failure that a store outlives (the drive reports a cache, so a
    /// flush counts) does not end the asking: a second drive's is found, and
    /// the worst answer holds.
    #[test]
    fn test_a_second_failure_is_found_after_one_that_flushes_carry() {
        within_a_minute(a_second_failure_is_found);
    }

    fn a_second_failure_is_found() {
        for first in [0, 1] {
            let d = pair();
            d.says(first, Tri::Yes, Tri::Yes);
            d.says(1 - first, Tri::No, Tri::No);
            let look = d.watch.look(Vec::new, false);
            assert_eq!(look, Standing::Failed(Tri::Yes));
            d.asked(0);
            d.asked(1);
            d.after(DUE_NS);
            assert_eq!(d.now(), Standing::Failed(Tri::Yes));
            d.asked(1 - first);
            assert!(d.each[first].0.try_recv().is_err(), "asked again");
            d.says(1 - first, Tri::No, Tri::No);
            d.settled(1 - first);
            // Nor by a call that looks whatever is due: it would wait here.
            d.says(1 - first, Tri::No, Tri::No);
            let look = d.watch.look(Vec::new, true);
            assert_eq!(look, Standing::Failed(Tri::Yes));
            d.asked(1 - first);
            assert!(d.each[first].0.try_recv().is_err(), "asked again");
            d.after(DUE_NS);
            assert_eq!(d.now(), Standing::Failed(Tri::Yes));
            d.says(1 - first, Tri::Yes, Tri::No);
            d.settled(1 - first);
            assert_eq!(d.now(), Standing::Failed(Tri::No));
        }
    }

    /// Each drive is asked when its own time has come: one that said nothing
    /// a second later, and not the other with it.
    #[test]
    fn test_a_drive_is_not_asked_before_its_own_time() {
        for (good, mute) in [(0, 1), (1, 0)] {
            let d = pair();
            d.after(DUE_NS);
            assert_eq!(d.now(), Standing::Good);
            d.says(good, Tri::No, Tri::No);
            d.each[mute].1.send(Err(refused())).unwrap();
            d.settled(0);
            d.settled(1);
            d.after(RETRY_NS);
            assert_eq!(d.now(), Standing::Good);
            let out = [good, mute].map(|i| d.watch.lock().drives[i].out);
            assert_eq!(out, [false, true]);
        }
    }

    /// Of two failures the cache that is not reported counts.
    #[test]
    fn test_the_worst_cache_of_failed_drives_counts() {
        let all = [Tri::Yes, Tri::Unknown, Tri::No];
        for (i, a) in all.into_iter().enumerate() {
            for (j, b) in all.into_iter().enumerate() {
                let d = pair();
                for (drive, cache) in d.watch.lock().drives.iter_mut().zip([a, b]) {
                    drive.failed = Some(cache);
                }
                assert_eq!(d.watch.peek(), Standing::Failed(all[i.max(j)]));
            }
        }
    }

    /// The report says up to where data was safe on every drive: what was
    /// durable before the oldest of their last good looks.
    #[test]
    fn test_the_report_of_two_drives_is_the_older_ones() {
        let d = pair();
        let up_to = |end| {
            move || {
                let region = RegionId::from_raw(1);
                vec![DurableEnd { region, end }]
            }
        };
        d.says(0, Tri::No, Tri::No);
        d.says(1, Tri::No, Tri::No);
        let _good = d.watch.look(up_to(10), false);
        d.after(S);
        d.says(1, Tri::No, Tri::No);
        d.each[0].1.send(Err(refused())).unwrap();
        let standing = d.watch.look(up_to(20), false);
        let report = d.watch.report(standing);
        assert_eq!(report.state, HealthState::Good);
        assert_eq!(report.durable, up_to(10)());
        assert_eq!(report.unread, Some(HealthUnread::Failed(refused())));
        d.says(0, Tri::No, Tri::No);
        d.says(1, Tri::No, Tri::No);
        let standing = d.watch.look(up_to(30), false);
        let report = d.watch.report(standing);
        assert_eq!((report.durable, report.unread), (up_to(30)(), None));
    }

    /// Many drives: the caller starts one thread, which starts the others,
    /// and however often a silent drive is asked for, one look is out.
    #[test]
    fn test_many_drives_cost_the_caller_one_thread_and_each_has_one_look() {
        use std::cell::Cell;
        use std::sync::atomic::AtomicUsize;
        const DRIVES: usize = 64;
        thread_local!(static HERE: Cell<usize> = const { Cell::new(0) });
        fn counted(look: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
            HERE.set(HERE.get() + 1);
            on_a_thread(look)
        }
        struct Silent(Arc<AtomicUsize>, Arc<Mutex<Receiver<()>>>);
        impl HealthReader for Silent {
            fn look(&mut self) -> Result<HealthLook, OsError> {
                let _before = self.0.fetch_add(1, Ordering::SeqCst);
                let _over = self.1.lock().unwrap().recv();
                Ok(HealthLook::new(Tri::No, Tri::No))
            }
        }
        let (time, asked) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicUsize::new(0)));
        let (hold, held) = channel();
        let held = Arc::new(Mutex::new(held));
        let readers = (0..DRIVES).map(|_| {
            let r = Silent(Arc::clone(&asked), Arc::clone(&held));
            Box::new(r) as Box<dyn HealthReader>
        });
        let t = Arc::clone(&time);
        let clock: Clock = Arc::new(move || t.load(Ordering::SeqCst));
        let w = Watch::new(clock, 0, Ok(readers.collect()), REFUSES);
        w.lock().beside = counted;
        for minute in 1..=20 {
            time.store(minute * STALE_NS, Ordering::SeqCst);
            assert_eq!(w.now(Vec::new, false), Standing::Stale);
        }
        assert_eq!(HERE.get(), 1);
        drop(hold);
        let mut st = w.lock();
        while st.drives.iter().any(|d| d.out) {
            st = w.done.wait(st).unwrap();
        }
        assert_eq!(asked.load(Ordering::SeqCst), DRIVES);
        assert!(st.drives.iter().all(|d| d.ended == 1 && d.reader.is_some()));
    }

    /// Answers that come an hour late: a failure counts, a good one is as old
    /// as its question, and the drive is asked again.
    #[test]
    fn test_a_late_answer_is_as_old_as_its_question() {
        within_a_minute(|| {
            for late in [Tri::Yes, Tri::No, Tri::Unknown] {
                let d = pair();
                d.after(DUE_NS);
                assert_eq!(d.now(), Standing::Good);
                d.asked(0);
                d.asked(1);
                d.says(1, Tri::No, Tri::No);
                d.settled(1);
                d.after(3600 * S);
                // The first after the pause waits for drive 1 alone.
                d.says(1, Tri::No, Tri::No);
                assert_eq!(d.now(), Standing::Stale);
                assert!(d.each[0].0.try_recv().is_err(), "two looks at one drive");
                d.says(0, late, Tri::No);
                d.settled(0);
                if late == Tri::Yes {
                    assert_eq!(d.now(), Standing::Failed(Tri::No));
                    continue;
                }
                assert_eq!(d.watch.peek(), Standing::Stale, "an hour old");
                d.after(RETRY_NS);
                d.says(0, Tri::No, Tri::No);
                let _started = d.now();
                d.asked(0);
                d.settled(0);
                assert_eq!(d.watch.peek(), Standing::Good);
            }
        });
    }

    /// The first thread starts, the others do not: their drives are asked
    /// later, and whoever waits is not left waiting.
    #[test]
    fn test_a_thread_missing_for_the_second_drive_is_no_answer() {
        use std::cell::Cell;
        thread_local!(static CALLER: Cell<bool> = const { Cell::new(false) });
        CALLER.set(true);
        let d = pair();
        d.watch.lock().beside = |look| {
            if CALLER.get() {
                on_a_thread(look)
            } else {
                Err(std::io::Error::other("no thread"))
            }
        };
        d.after(STALE_NS);
        d.says(0, Tri::No, Tri::No);
        assert_eq!(d.now(), Standing::Stale);
        d.asked(0);
        assert_eq!(
            d.watch.report(Standing::Stale).unread,
            Some(HealthUnread::NoThread)
        );
        d.watch.lock().beside = on_a_thread;
        d.after(RETRY_NS);
        d.says(1, Tri::No, Tri::No);
        let _started = d.now();
        d.settled(1);
        assert_eq!(d.now(), Standing::Good);
    }

    /// A drive no other test asks.
    fn new_id() -> u128 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        u128::from(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// Two stores opened now on one drive.
    fn two_on_one() -> (Asked, Asked) {
        let (id, time) = (Some(new_id()), Arc::new(AtomicU64::new(100 * S)));
        (store_on(id, &time), store_on(id, &time))
    }

    /// How many wait for the look that is out at drive `id`; `None`: none is.
    fn joined(id: u128) -> Option<usize> {
        let out = looks_out();
        out.iter().find(|o| o.drive == id).map(|o| o.joined.len())
    }

    /// Two stores on one drive: one look, and what it finds counts for both,
    /// a failure too.
    #[test]
    fn test_two_stores_have_one_look_at_their_drive() {
        within_a_minute(|| {
            for says in [Tri::No, Tri::Yes, Tri::Unknown] {
                let (a, b) = two_on_one();
                a.after(DUE_NS);
                assert_eq!((a.now(), b.now()), (Standing::Good, Standing::Good));
                a.asked.recv().unwrap();
                a.says(says);
                a.settled();
                b.settled();
                assert!(b.asked.try_recv().is_err(), "a second look at the drive");
                let want = match says {
                    Tri::Yes => Standing::Failed(Tri::No),
                    _ => Standing::Good,
                };
                assert_eq!((a.watch.peek(), b.watch.peek()), (want, want));
                let unread = (says == Tri::Unknown).then_some(HealthUnread::NotSaid);
                assert_eq!((a.unread(), b.unread()), (unread, unread));
                let ago = if says == Tri::No { 0 } else { DUE_NS };
                assert_eq!((a.good_ago(), b.good_ago()), (ago, ago));
                if says == Tri::Yes {
                    continue;
                }
                // The next look is anyone's.
                a.after(DUE_NS);
                b.says(Tri::Yes);
                assert_eq!(b.look(), Standing::Failed(Tri::No));
                b.asked.recv().unwrap();
            }
        });
    }

    /// Drives that differ, and those whose reader cannot name them, are
    /// asked for each store.
    #[test]
    fn test_only_looks_at_one_drive_are_joined() {
        let time = Arc::new(AtomicU64::new(100 * S));
        for (one, other) in [(None, None), (Some(new_id()), Some(new_id()))] {
            let (a, b) = (store_on(one, &time), store_on(other, &time));
            a.after(DUE_NS);
            assert_eq!((a.now(), b.now()), (Standing::Good, Standing::Good));
            a.asked.recv().unwrap();
            b.asked.recv().unwrap();
        }
    }

    /// A good look that was joined counts from when it began, never from the
    /// joining, and never takes a later good one back; what was durable when
    /// it was joined was not when it began.
    #[test]
    fn test_a_joined_look_is_as_old_as_its_beginning() {
        within_a_minute(|| {
            let id = Some(new_id());
            let time = Arc::new(AtomicU64::new(100 * S));
            let a = store_on(id, &time);
            let b = store_on(id, &time);
            let ends = |end| {
                move || {
                    vec![DurableEnd {
                        region: RegionId::from_raw(1),
                        end,
                    }]
                }
            };
            a.after(DUE_NS);
            assert_eq!(a.watch.now(ends(5), true), Standing::Good);
            a.asked.recv().unwrap();
            a.after(2 * S);
            let late = store_on(id, &time);
            a.after(7 * S);
            assert_eq!(b.watch.now(ends(9), true), Standing::Good);
            a.after(3 * S);
            assert_eq!(late.watch.now(ends(9), true), Standing::Good);
            a.says(Tri::No);
            for d in [&a, &b, &late] {
                d.settled();
            }
            assert_eq!((a.good_ago(), b.good_ago()), (12 * S, 12 * S));
            assert_eq!(late.good_ago(), DUE_NS, "its own open's look is later");
            let durable = |d: &Asked| d.watch.report(Standing::Good).durable;
            assert_eq!(durable(&a), ends(5)());
            assert_eq!((durable(&b), durable(&late)), (vec![], vec![]));
            // Too old to hold off the next one.
            assert_eq!(late.now(), Standing::Good);
            late.asked.recv().unwrap();
        });
    }

    /// Who needs an answer from after the call takes none from a look that
    /// another store had out before it.
    #[test]
    fn test_a_look_anew_takes_none_that_another_store_had_out() {
        within_a_minute(|| {
            let (a, b) = two_on_one();
            a.after(DUE_NS);
            assert_eq!(a.now(), Standing::Good);
            a.asked.recv().unwrap();
            b.says(Tri::Yes);
            let w = Arc::clone(&b.watch);
            let anew = std::thread::spawn(move || w.look(Vec::new, true));
            while !b.watch.lock().drives[0].out {
                std::thread::yield_now();
            }
            assert!(b.asked.try_recv().is_err(), "a second look at the drive");
            a.says(Tri::No);
            assert_eq!(anew.join().unwrap(), Standing::Failed(Tri::No));
            b.asked.recv().unwrap();
        });
    }

    /// A drive that never answers keeps one thread, however often a store on
    /// it is opened, and nothing of the closed ones.
    #[test]
    fn test_a_silent_drive_keeps_one_look_whoever_opens() {
        let id = new_id();
        let time = Arc::new(AtomicU64::new(100 * S));
        let first = store_on(Some(id), &time);
        first.after(DUE_NS);
        assert_eq!(first.now(), Standing::Good);
        first.asked.recv().unwrap();
        for _ in 0..5 {
            let next = store_on(Some(id), &time);
            next.after(DUE_NS);
            assert_eq!(next.now(), Standing::Good);
            assert!(next.watch.lock().drives[0].joined());
            assert!(next.asked.try_recv().is_err(), "a second look");
            assert_eq!(joined(id), Some(1));
            next.after(STALE_NS - DUE_NS);
            assert_eq!(next.now(), Standing::Stale);
        }
    }

    /// A look that ends without an answer ends for those who joined it, and
    /// they ask the drive themselves.
    #[test]
    fn test_a_joined_look_that_panics_ends_for_everybody() {
        within_a_minute(|| {
            struct Broken(u128, Receiver<()>);
            impl HealthReader for Broken {
                fn look(&mut self) -> Result<HealthLook, OsError> {
                    let _go = self.1.recv();
                    panic!("the backend's fault");
                }
                fn drive(&self) -> Option<u128> {
                    Some(self.0)
                }
            }
            let id = new_id();
            let b = store_on(Some(id), &Arc::new(AtomicU64::new(100 * S)));
            let (go, wait) = channel();
            let clock = Arc::clone(&b.watch.clock);
            let broken: Vec<Box<dyn HealthReader>> = vec![Box::new(Broken(id, wait))];
            let a = Watch::new(clock, 100 * S, Ok(broken), REFUSES);
            b.after(DUE_NS);
            assert_eq!(a.now(Vec::new, true), Standing::Good);
            assert_eq!(b.now(), Standing::Good);
            assert_eq!(joined(id), Some(1));
            drop(go);
            b.settled();
            assert_eq!(joined(id), None);
            // The next write asks, without being told to.
            b.after(RETRY_NS);
            b.says(Tri::Yes);
            let _started = b.now();
            b.asked.recv().unwrap();
            b.settled();
            assert_eq!(b.watch.peek(), Standing::Failed(Tri::No));
        });
    }

    /// A look whose thread did not start is out for nobody.
    #[test]
    fn test_a_look_without_a_thread_is_not_joined() {
        within_a_minute(|| {
            let id = new_id();
            let time = Arc::new(AtomicU64::new(100 * S));
            let (a, b) = (store_on(Some(id), &time), store_on(Some(id), &time));
            a.watch.lock().beside = |_| Err(std::io::Error::other("no thread"));
            a.after(DUE_NS);
            assert_eq!(a.now(), Standing::Good);
            assert_eq!(a.unread(), Some(HealthUnread::NoThread));
            assert_eq!(joined(id), None);
            b.says(Tri::Yes);
            assert_eq!(b.look(), Standing::Failed(Tri::No));
        });
    }

    /// A child of a fork has the parent's looks in its memory and none of
    /// their threads: it asks for itself.
    #[test]
    fn test_a_look_of_another_process_is_not_joined() {
        let id = new_id();
        looks_out().push(Out {
            drive: id,
            process: std::process::id() ^ 1,
            joined: Vec::new(),
        });
        within_a_minute(move || {
            let d = store_on(Some(id), &Arc::new(AtomicU64::new(100 * S)));
            d.after(DUE_NS);
            assert_eq!(d.now(), Standing::Good);
            assert!(!d.watch.lock().drives[0].joined());
            d.asked.recv().unwrap();
            assert_eq!(joined(id), Some(0));
        });
    }

    /// Joining against the end of the look, again and again: nobody is left
    /// waiting, and a look anew has asked the drive after its call.
    #[test]
    fn test_no_end_is_lost_while_others_join() {
        struct Counts(u128, Arc<AtomicU64>);
        impl HealthReader for Counts {
            fn look(&mut self) -> Result<HealthLook, OsError> {
                let _before = self.1.fetch_add(1, Ordering::SeqCst);
                Ok(HealthLook::new(Tri::No, Tri::No))
            }
            fn drive(&self) -> Option<u128> {
                Some(self.0)
            }
        }
        within_a_minute(|| {
            let (id, begun) = (new_id(), Arc::new(AtomicU64::new(0)));
            let clock: Clock = Arc::new(|| 100 * S);
            let stores: Vec<_> = (0..4)
                .map(|i| {
                    let r: Box<dyn HealthReader> = Box::new(Counts(id, Arc::clone(&begun)));
                    let w = Watch::new(Arc::clone(&clock), 100 * S, Ok(vec![r]), REFUSES);
                    let begun = Arc::clone(&begun);
                    std::thread::spawn(move || {
                        for _ in 0..500 {
                            let before = begun.load(Ordering::SeqCst);
                            assert_eq!(w.look(Vec::new, i % 2 == 0), Standing::Good);
                            let after = begun.load(Ordering::SeqCst);
                            assert!(i % 2 != 0 || after > before, "no look after the call");
                        }
                    })
                })
                .collect();
            for s in stores {
                s.join().unwrap();
            }
            assert_eq!(joined(id), None);
        });
    }
}
