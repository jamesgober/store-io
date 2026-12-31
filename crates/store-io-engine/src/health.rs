//! Looks at a drive's health while a store or directory is open (DUR-04).
//!
//! `PowerSafe` rests on the drive's word that the backup of its cache works,
//! so the word is asked for again: a durable write that finds the last good
//! look older than [`DUE_NS`] starts a new one, and goes on under the last.
//! The look runs on a thread of its own that lives for it alone (a look costs
//! about as much as thirty small writes, and a drive may never answer), so an
//! idle store does nothing and no other write waits.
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
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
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
    /// What the drive last said.
    pub state: HealthState,
    /// How long ago the last look began that found the backup working, the
    /// machine's sleep counted; the first is the open's own. `None` where
    /// none is needed.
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

struct State {
    beside: Beside,
    /// The reader, while no look is out.
    reader: Option<Box<dyn HealthReader>>,
    /// A look is out: the reader is with its thread.
    out: bool,
    /// Looks that have ended.
    ended: u64,
    /// When the last look ended, whatever it said: nobody waits for one that
    /// follows it within [`STALE_NS`].
    heard: u64,
    /// The backup has failed: what the drive said of its cache then.
    failed: Option<Tri>,
    /// How far each append region was durable when the last good look began,
    /// and when the one that is out did.
    durable: Vec<DurableEnd>,
    durable_out: Vec<DurableEnd>,
    unread: Option<HealthUnread>,
}

/// The health of the drives under one store or directory.
pub(crate) struct Watch {
    clock: Clock,
    /// When the last good look began: what it says may have changed since.
    good: AtomicU64,
    /// No look starts before this; `u64::MAX` while one is out or when
    /// nobody can ask, 0 once the backup has failed.
    due: AtomicU64,
    state: Mutex<State>,
    done: Condvar,
}

/// Ends a look whose reader panicked: nobody waits for it any more, and
/// nobody asks that reader again.
struct Out<'a>(&'a Watch);

impl Drop for Out<'_> {
    fn drop(&mut self) {
        let now = (self.0.clock)();
        let mut st = self.0.lock();
        st.unread = Some(HealthUnread::CannotAsk(None));
        self.0.due.store(u64::MAX, Ordering::Release);
        st.out = false;
        st.heard = now;
        st.ended += 1;
        drop(st);
        self.0.done.notify_all();
    }
}

// A reader's panic is met by `Out` and a poisoned lock is taken as it is: a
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
    /// `clock`. `reader`: what asks them, or why there is none.
    pub(crate) fn new(
        clock: Clock,
        good: u64,
        reader: Result<Box<dyn HealthReader>, Option<OsError>>,
    ) -> Arc<Self> {
        let (reader, unread, due) = match reader {
            Ok(r) => (Some(r), None, good.saturating_add(DUE_NS)),
            Err(e) => (None, Some(HealthUnread::CannotAsk(e)), u64::MAX),
        };
        Arc::new(Self {
            clock,
            good: AtomicU64::new(good),
            due: AtomicU64::new(due),
            state: Mutex::new(State {
                beside: on_a_thread,
                reader,
                out: false,
                ended: 0,
                heard: good,
                failed: None,
                durable: Vec::new(),
                durable_out: Vec::new(),
                unread,
            }),
            done: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What a receipt made now may rest on; starts a look if one is due.
    /// Called after the write has completed. While no look is due it reads
    /// the clock and two words. `durable`, `waits`: as for [`Health::now`].
    pub(crate) fn now(
        self: &Arc<Self>,
        durable: impl FnOnce() -> Vec<DurableEnd>,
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

    #[cold]
    fn now_slow(
        self: &Arc<Self>,
        now: u64,
        durable: impl FnOnce() -> Vec<DurableEnd>,
        waits: bool,
    ) -> Standing {
        let mut st = self.lock();
        let mut mine = None;
        if now >= self.due.load(Ordering::Acquire) && st.failed.is_none() && !st.out {
            mine = self.start(&mut st, now, durable());
        }
        // The first after a pause waits for the look it started. The others
        // do not: they flush. Nor does anyone while the drive goes on saying
        // nothing.
        if waits && now.saturating_sub(st.heard) >= STALE_NS && self.stale(now) {
            if let Some(look) = mine {
                while st.ended < look {
                    st = self.done.wait(st).unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
        match st.failed {
            Some(cache) => Standing::Failed(cache),
            None if self.stale((self.clock)()) => Standing::Stale,
            None => Standing::Good,
        }
    }

    /// Starts a look on a thread of its own; returns the count of ended
    /// looks that says it has ended.
    fn start(self: &Arc<Self>, st: &mut State, now: u64, durable: Vec<DurableEnd>) -> Option<u64> {
        let reader = st.reader.take()?;
        st.out = true;
        st.durable_out = durable;
        self.due.store(u64::MAX, Ordering::Release);
        let look = st.ended + 1;
        // Kept here until the thread runs: if it cannot be started, the
        // reader is not lost with it.
        let slot = Arc::new(Mutex::new(Some(reader)));
        let (watch, hers) = (Arc::clone(self), Arc::clone(&slot));
        let started = (st.beside)(Box::new(move || {
            let reader = hers.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(mut r) = reader {
                let out = Out(&watch);
                let began = (watch.clock)();
                let found = r.look();
                core::mem::forget(out);
                watch.end(r, began, found);
            }
        }));
        if started.is_ok() {
            return Some(look);
        }
        st.reader = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        st.out = false;
        st.heard = now;
        st.unread = Some(HealthUnread::NoThread);
        self.due
            .store(now.saturating_add(RETRY_NS), Ordering::Release);
        None
    }

    /// A look that began at `began` ended.
    fn end(&self, reader: Box<dyn HealthReader>, began: u64, found: Result<HealthLook, OsError>) {
        let now = (self.clock)();
        let mut st = self.lock();
        st.heard = now;
        let due = match found {
            Ok(l) if l.backup_failed == Tri::Yes => {
                st.failed = Some(l.cache_present);
                st.unread = None;
                // Never `now < 0`: every caller takes the slow path from
                // here on and finds it.
                0
            }
            Ok(l) if l.backup_failed == Tri::No => {
                st.unread = None;
                st.durable = std::mem::take(&mut st.durable_out);
                self.good.store(began, Ordering::Release);
                began.saturating_add(DUE_NS)
            }
            Ok(_) => {
                st.unread = Some(HealthUnread::NotSaid);
                now.saturating_add(RETRY_NS)
            }
            Err(e) => {
                st.unread = Some(HealthUnread::Failed(e));
                now.saturating_add(RETRY_NS)
            }
        };
        self.due.store(due, Ordering::Release);
        st.reader = Some(reader);
        st.out = false;
        st.ended += 1;
        drop(st);
        self.done.notify_all();
    }

    /// As [`Self::now`], but starts no look and waits for none.
    pub(crate) fn peek(&self) -> Standing {
        match self.lock().failed {
            Some(cache) => Standing::Failed(cache),
            None if self.stale((self.clock)()) => Standing::Stale,
            None => Standing::Good,
        }
    }

    /// Looks now, whatever is due, and waits for the answer (of the look
    /// that is out, if one is).
    pub(crate) fn look(self: &Arc<Self>, durable: impl FnOnce() -> Vec<DurableEnd>) -> Standing {
        let now = (self.clock)();
        let mut st = self.lock();
        let look = if st.out {
            Some(st.ended + 1)
        } else if st.failed.is_some() {
            None
        } else {
            self.start(&mut st, now, durable())
        };
        if let Some(look) = look {
            while st.ended < look {
                st = self.done.wait(st).unwrap_or_else(PoisonError::into_inner);
            }
        }
        drop(st);
        self.peek()
    }

    /// [`Self::look`], by a look that began after this call did: one that is
    /// out already may have had its answer before.
    fn look_anew(self: &Arc<Self>, durable: impl Fn() -> Vec<DurableEnd>) -> Standing {
        if self.lock().out {
            let _older = self.look(&durable);
        }
        self.look(&durable)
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
            unread: st.unread,
            durable: st.durable.clone(),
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
        let watch = match platform.sleep_clock() {
            Some(clock) => {
                let reader = match platform.health_reader(dir, file) {
                    Ok(Some(r)) => Ok(r),
                    Ok(None) => Err(None),
                    Err(e) => Err(Some(e)),
                };
                Watch::new(clock, looked, reader)
            }
            // No clock that counts sleep: how old a look is, nobody knows.
            None => Watch::new(Arc::new(|| u64::MAX - 1), 0, Err(None)),
        };
        let (stale, failed) = without_a_good_look(ev, trust, good);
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
    pub(crate) fn now(
        &self,
        durable: impl FnOnce() -> Vec<DurableEnd>,
        waits: bool,
    ) -> Option<Policy> {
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
    pub(crate) fn report(&self, durable: impl FnOnce() -> Vec<DurableEnd>) -> HealthReport {
        let standing = self.watch.look(durable);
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
            let _known = health.watch.look_anew(|| self.durable_ends());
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
    struct Drive {
        time: Arc<AtomicU64>,
        asked: Receiver<()>,
        answer: Sender<Result<HealthLook, OsError>>,
        watch: Arc<Watch>,
    }

    struct Reader {
        asked: Sender<()>,
        answer: Receiver<Result<HealthLook, OsError>>,
    }

    impl HealthReader for Reader {
        fn look(&mut self) -> Result<HealthLook, OsError> {
            self.asked.send(()).unwrap();
            self.answer.recv().unwrap()
        }
    }

    fn drive() -> Drive {
        let time = Arc::new(AtomicU64::new(100 * S));
        let (ask, asked) = channel();
        let (answer, answers) = channel();
        let reader = Reader {
            asked: ask,
            answer: answers,
        };
        let t = Arc::clone(&time);
        let clock: Clock = Arc::new(move || t.load(Ordering::SeqCst));
        let watch = Watch::new(clock, 100 * S, Ok(Box::new(reader)));
        Drive {
            time,
            asked,
            answer,
            watch,
        }
    }

    impl Drive {
        fn after(&self, ns: u64) {
            let _before = self.time.fetch_add(ns, Ordering::SeqCst);
        }

        /// Waits until the look that is out has ended.
        fn settled(&self) {
            let mut st = self.watch.lock();
            while st.out {
                st = self.watch.done.wait(st).unwrap();
            }
        }

        fn now(&self) -> Standing {
            self.watch.now(Vec::new, true)
        }

        fn look(&self) -> Standing {
            self.watch.look(Vec::new)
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
        assert!(d.asked.try_recv().is_err() && !d.watch.lock().out);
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
        assert!(!d.watch.lock().out);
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
        let anew = std::thread::spawn(move || watch.look_anew(Vec::new));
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
        let found = s.inner.health.as_ref().unwrap().watch.look(Vec::new);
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
            assert!(!d.watch.lock().out, "tried again too soon");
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
        let w = Watch::new(clock, 0, Err(Some(refused())));
        assert_eq!(w.now(Vec::new, true), Standing::Good);
        time.store(STALE_NS, Ordering::SeqCst);
        assert_eq!(w.now(Vec::new, true), Standing::Stale);
        assert_eq!(w.look(Vec::new), Standing::Stale);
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
        let w = Watch::new(clock, 0, Ok(Box::new(Broken)));
        time.store(STALE_NS, Ordering::SeqCst);
        assert_eq!(w.now(Vec::new, true), Standing::Stale);
        assert_eq!(
            w.report(Standing::Stale).unread,
            Some(HealthUnread::CannotAsk(None))
        );
        assert_eq!(w.now(Vec::new, true), Standing::Stale);
    }
}
