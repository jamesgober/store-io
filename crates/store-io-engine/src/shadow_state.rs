//! A shadow region's live state (`docs/FORMAT.md` section 22; D-202,
//! D-203): its two header slots as last read or written, the root used,
//! the rollback the open reported, and the free pages.
//!
//! A layer-1 leaf: it depends on std and the format's `shadow` module
//! only, so the open, copy, export and release paths (layer 1) and the
//! shadow handles (layer 2) all reach it. It lives in the region's
//! `LiveRegion::ext` and is reached through [`of`].
//!
//! Every method here is pure: the callers do the I/O and then record what
//! became durable. A constraint on every caller: no I/O while holding
//! [`ShadowState::inner`] (snapshot drops and the accessors take it, and
//! must never wait on a device). A commit plans under the lock, releases
//! it for its writes, and takes it again to record them.
//!
//! Free pages: one bitmap of the region's N physical pages (a set bit is a
//! free page) plus retired lists. A commit at version `w` retires the
//! pages version `w - 1` reached and `w` does not; they return to the
//! bitmap once every state that may still be read is at `w` or later
//! (both slots' versions and every live snapshot's: [`Inner::min_kept`]).
//! That is section 22's reuse rule: a page freed by `w` is reused only
//! once `w + 1` is durable and no snapshot older than `w` lives.
//!
//! Memory kept per region: the bitmap, N / 8 bytes, plus 4 bytes per
//! retired page, plus the tree-page cache ([`TreeCache`]). The open
//! reserves the bitmap and the retired list it builds before filling them,
//! and fails with `PoolExhausted` when it cannot (D-203 Q6).

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

use store_io_format::shadow::{
    Geometry, Rollback, RootVerdict, Side, accept_generations, commit_version, next_generation,
    stamp_version,
};

use crate::store::LiveRegion;

/// A region's shadow state, if it is a shadow region.
// Unit tests build no `LiveRegion`: `from_ext` is tested in its place.
#[cfg_attr(all(test, not(loom)), allow(dead_code))]
pub(crate) fn of(r: &LiveRegion) -> Option<&ShadowState> {
    from_ext(&r.ext)
}

/// [`of`] on the region's extension cell.
fn from_ext(ext: &OnceLock<Arc<dyn Any + Send + Sync>>) -> Option<&ShadowState> {
    ext.get()?.downcast_ref::<ShadowState>()
}

/// The other side of the pair.
pub(crate) const fn other(s: Side) -> Side {
    match s {
        Side::A => Side::B,
        Side::B => Side::A,
    }
}

pub(crate) const fn at(s: Side) -> usize {
    match s {
        Side::A => 0,
        Side::B => 1,
    }
}

/// A shadow region's state: what never changes for its generation, and
/// the rest under one lock (taken after `LiveRegion::header`, before
/// `meta`: D-203's lock order).
pub(crate) struct ShadowState {
    pub(crate) inner: Mutex<Inner>,
    pub(crate) geometry: Geometry,
    /// The data area, `(offset, length)`.
    pub(crate) extent: (u64, u64),
    pub(crate) region_generation: u64,
    /// `0` zeros, `1` keyed pattern version 1.
    pub(crate) fill: u8,
    pub(crate) fill_key: [u8; 16],
    /// The header's may-ignore `compat_flags` (its fixed part's, not the
    /// slot's), kept on every rewrite.
    pub(crate) header_compat: u8,
    /// Tree pages lately read and checked (D-203 Q11).
    pub(crate) cache: Mutex<TreeCache>,
    /// The entry's span, `[start, end)`: what an accept's re-judge checks
    /// each slot's extent against.
    pub(crate) span: (u64, u64),
    /// The volume record's owner generation as the open found it, when
    /// the store was not closed cleanly (section 22's cause rule): an
    /// accept's re-judge uses the open's, so the same media judge the
    /// same. `None` for a region provisioned in this process.
    pub(crate) last_writer: Option<u64>,
}

impl ShadowState {
    /// A region just provisioned (`docs/FORMAT.md` section 22,
    /// "Provisioning"): both slots hold its first root (version 1, naming
    /// nothing), slot A at generation 1 flagged a twin and slot B at
    /// generation 2 its partner and the root used; every page free,
    /// nothing retired, no rollback. The state an open of it builds.
    /// `slots` are A's and B's header CRCs and root encodings as written;
    /// `free` is [`all_free`]'s. `None` when these do not make that state
    /// (never, for a provisioning's own).
    // What never changes for the region's generation, both slots as
    // written, and the bitmap: none derives from another.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn provisioned(
        geometry: Geometry,
        extent: (u64, u64),
        span: (u64, u64),
        region_generation: u64,
        fill: u8,
        fill_key: [u8; 16],
        slots: [(u32, Vec<u8>); 2],
        free: Vec<u64>,
    ) -> Option<Self> {
        let [(crc_a, root_a), (crc_b, root_b)] = slots;
        let slot = |generation: u64, twin: bool, header_crc: u32, root: Vec<u8>| SlotNow::Usable {
            version: 1,
            generation,
            twin,
            header_crc,
            compat: 0,
            writable: true,
            root,
        };
        let inner = Inner::new(
            [slot(1, true, crc_a, root_a), slot(2, false, crc_b, root_b)],
            Side::B,
            None,
            geometry.physical(),
            free,
            BTreeMap::new(),
        )?;
        // Nothing reached: every page free.
        if inner.free_count() != geometry.physical() {
            return None;
        }
        Some(Self {
            inner: Mutex::new(inner),
            geometry,
            extent,
            region_generation,
            fill,
            fill_key,
            header_compat: 0,
            cache: Mutex::new(TreeCache::new(geometry.page_size())),
            span,
            last_writer: None,
        })
    }
}

/// A bitmap of `physical` pages, every one free (the bits past N clear),
/// or `None` when the memory cannot be had: the caller fails with
/// `PoolExhausted` before writing anything (D-203 Q6).
pub(crate) fn all_free(physical: u32) -> Option<Vec<u64>> {
    let words = (physical as usize).div_ceil(64);
    let mut free: Vec<u64> = Vec::new();
    free.try_reserve_exact(words).ok()?;
    free.resize(words, u64::MAX);
    let tail = physical % 64;
    if tail != 0 {
        if let Some(last) = free.last_mut() {
            *last = (1u64 << tail) - 1;
        }
    }
    Some(free)
}

/// The most bytes of tree pages a region's cache keeps (D-203 Q11).
pub(crate) const CACHE_BYTES: usize = 4 << 20;
/// The most tree pages a region's cache keeps (D-203 Q11).
pub(crate) const CACHE_PAGES: usize = 64;

/// What names a tree page's bytes: its physical page, and the version and
/// CRC-32C of the entry that named it. A physical page reused by a later
/// commit carries a later version, so a stale line never matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheKey {
    pub(crate) physical: u32,
    pub(crate) version: u64,
    pub(crate) crc32c: u32,
}

/// A small cache of tree pages, each held only once it passed its checks
/// (`decode_tree_page`), least recently used out first: at most
/// [`CACHE_PAGES`] pages or [`CACHE_BYTES`] bytes, whichever is fewer
/// (none at all for pages over [`CACHE_BYTES`]).
#[derive(Debug)]
pub(crate) struct TreeCache {
    lines: Vec<(CacheKey, Arc<[u8]>, u64)>,
    cap: usize,
    tick: u64,
}

impl TreeCache {
    /// An empty cache for pages of `page_size` bytes.
    pub(crate) fn new(page_size: usize) -> Self {
        let cap = CACHE_PAGES.min(CACHE_BYTES / page_size.max(1));
        Self {
            lines: Vec::with_capacity(cap),
            cap,
            tick: 0,
        }
    }

    /// The bytes held for `key`, if any.
    pub(crate) fn get(&mut self, key: CacheKey) -> Option<Arc<[u8]>> {
        self.tick += 1;
        let tick = self.tick;
        let line = self.lines.iter_mut().find(|l| l.0 == key)?;
        line.2 = tick;
        Some(Arc::clone(&line.1))
    }

    /// Keeps `bytes` for `key`, putting out the least recently used line
    /// when full.
    pub(crate) fn put(&mut self, key: CacheKey, bytes: Arc<[u8]>) {
        if self.cap == 0 {
            return;
        }
        self.tick += 1;
        let tick = self.tick;
        if let Some(line) = self.lines.iter_mut().find(|l| l.0 == key) {
            *line = (key, bytes, tick);
            return;
        }
        if self.lines.len() >= self.cap {
            let oldest = self
                .lines
                .iter()
                .enumerate()
                .min_by_key(|(_, l)| l.2)
                .map(|(i, _)| i);
            if let Some(i) = oldest {
                let _out = self.lines.swap_remove(i);
            }
        }
        self.lines.push((key, bytes, tick));
    }

    /// Lets go of every line.
    pub(crate) fn clear(&mut self) {
        self.lines.clear();
    }

    /// Whether it keeps any page at all (pages over [`CACHE_BYTES`] are
    /// never kept).
    pub(crate) fn keeps(&self) -> bool {
        self.cap > 0
    }

    /// Lines held now.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn len(&self) -> usize {
        self.lines.len()
    }
}

/// One header slot, as the region last read or wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlotNow {
    /// It holds a usable root.
    Usable {
        version: u64,
        generation: u64,
        twin: bool,
        /// Its header CRC: the next write's `prev_header_crc`.
        header_crc: u32,
        /// Its `compat_flags`, carried by the next write.
        compat: u32,
        /// No `ro_compat_flags` bit this version does not know.
        writable: bool,
        /// The root's bytes.
        root: Vec<u8>,
    },
    /// Anything else.
    Other {
        /// Its generation, when its header can be read
        /// (`slot::header_writer`).
        generation: Option<u64>,
        /// No `ro_compat_flags` bit this version does not know (true when
        /// the header cannot be read: there is no bit to see).
        writable: bool,
    },
}

impl SlotNow {
    /// Its generation, when known.
    pub(crate) fn generation(&self) -> Option<u64> {
        match self {
            Self::Usable { generation, .. } => Some(*generation),
            Self::Other { generation, .. } => *generation,
        }
    }

    /// Its root's version, when usable.
    pub(crate) fn version(&self) -> Option<u64> {
        match self {
            Self::Usable { version, .. } => Some(*version),
            Self::Other { .. } => None,
        }
    }

    /// Its root's bytes, when usable.
    pub(crate) fn root(&self) -> Option<&[u8]> {
        match self {
            Self::Usable { root, .. } => Some(root),
            Self::Other { .. } => None,
        }
    }

    /// What names its root: version, generation and bytes (not its
    /// header's other fields).
    pub(crate) fn names(&self) -> (Option<u64>, Option<u64>, Option<&[u8]>) {
        (self.version(), self.generation(), self.root())
    }

    fn writable(&self) -> bool {
        match self {
            Self::Usable { writable, .. } | Self::Other { writable, .. } => *writable,
        }
    }
}

/// Why a header write is refused before any I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// A rollback is reported: accept it first (`RollbackPending`).
    RollbackPending,
    /// An accept with no rollback reported.
    NoRollback,
    /// A slot shows a `ro_compat_flags` bit this version does not know:
    /// the region is read-only (section 22).
    ReadOnly,
    /// The root used's slot is not usable (never, for state built by the
    /// open or a write; refused rather than trusted).
    NoRoot,
    /// A version or generation would overflow (`TooLarge`).
    Exhausted,
    /// A transaction is open on the region already (`Overlap`).
    Busy,
}

/// A commit's or release's header write: which slot, and its header
/// fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WritePlan {
    /// The slot written: never the root used's.
    pub(crate) side: Side,
    pub(crate) generation: u64,
    /// The root used's header CRC.
    pub(crate) prev_crc: u32,
    /// The root used's `compat_flags`, carried.
    pub(crate) compat: u32,
    /// The new root's version (a release writes none: the root used's).
    pub(crate) version: u64,
}

/// An accept's two header writes (section 22, "Accepting a rollback").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AcceptPlan {
    /// Write 1: the slot not holding the root used, flagged a twin, at
    /// `generations.0`.
    pub(crate) twin: Side,
    /// Write 2: the root used's slot, unflagged, at `generations.1`.
    pub(crate) partner: Side,
    pub(crate) generations: (u64, u64),
    /// The version both carry.
    pub(crate) stamp: u64,
    /// The root used's header CRC (write 1's `prev_header_crc`; write 2
    /// chains to write 1's).
    pub(crate) prev_crc: u32,
    pub(crate) compat: u32,
}

/// The state under the lock.
#[derive(Debug)]
pub(crate) struct Inner {
    pub(crate) slots: [SlotNow; 2],
    /// The slot holding the root used.
    pub(crate) used: Side,
    /// The rollback reported, cleared by an accept.
    pub(crate) rollback: Option<Rollback>,
    /// The verdict an accept re-judges against.
    pub(crate) reported: RootVerdict,
    /// One bit per physical page, set when free; bits past N are clear.
    free: Vec<u64>,
    free_count: u32,
    /// Where the next allocation starts looking.
    cursor: u32,
    physical: u32,
    /// Pages retired by the commit at each version (last reached by the
    /// version before).
    retired: BTreeMap<u64, Vec<u32>>,
    /// Live snapshots: version, count.
    snapshots: BTreeMap<u64, usize>,
    /// A transaction is open (one at a time per region).
    txn: bool,
}

impl Inner {
    /// The state as the open judged it. `free` holds N bits, a set bit a
    /// free page; it is refused (`None`) when it is not `ceil(N / 64)`
    /// words, a bit past N is set, `used` is not a usable slot, no
    /// rollback is reported while the other slot is not usable (the judge
    /// reports one whenever a single slot is usable), or a retired page is
    /// free or past N.
    pub(crate) fn new(
        slots: [SlotNow; 2],
        used: Side,
        rollback: Option<Rollback>,
        physical: u32,
        free: Vec<u64>,
        retired: BTreeMap<u64, Vec<u32>>,
    ) -> Option<Self> {
        let words = (physical as usize).div_ceil(64);
        if free.len() != words || slots[at(used)].version().is_none() {
            return None;
        }
        let tail = physical % 64;
        if tail != 0 && free.last().is_some_and(|w| w >> tail != 0) {
            return None;
        }
        if rollback.is_none() && slots[at(other(used))].version().is_none() {
            return None;
        }
        let is_free = |p: u32| {
            p >= physical
                || free
                    .get((p / 64) as usize)
                    .is_some_and(|w| w & (1u64 << (p % 64)) != 0)
        };
        if retired.values().flatten().any(|&p| is_free(p)) {
            return None;
        }
        let free_count = free.iter().map(|w| w.count_ones()).sum();
        Some(Self {
            slots,
            used,
            rollback,
            reported: RootVerdict::Use {
                side: used,
                rollback,
            },
            free,
            free_count,
            cursor: 0,
            physical,
            retired,
            snapshots: BTreeMap::new(),
            txn: false,
        })
    }

    /// Free pages now.
    pub(crate) fn free_count(&self) -> u32 {
        self.free_count
    }

    /// The free pages, in order (for tests and the sim's probes).
    #[cfg(any(feature = "sim-hooks", all(test, not(loom))))]
    pub(crate) fn free_pages(&self) -> Vec<u32> {
        (0..self.physical)
            .filter(|&p| {
                self.free
                    .get((p / 64) as usize)
                    .is_some_and(|w| w & (1u64 << (p % 64)) != 0)
            })
            .collect()
    }

    /// The retired lists: version, pages (for tests and the sim's probes).
    #[cfg(any(feature = "sim-hooks", all(test, not(loom))))]
    pub(crate) fn retired_lists(&self) -> Vec<(u64, Vec<u32>)> {
        self.retired
            .iter()
            .map(|(v, pages)| (*v, pages.clone()))
            .collect()
    }

    /// Takes one free page, the lowest at or after the cursor (wrapping).
    pub(crate) fn alloc(&mut self) -> Option<u32> {
        if self.free_count == 0 || self.physical == 0 {
            return None;
        }
        let start = self.cursor % self.physical;
        let words = self.free.len();
        let first = (start / 64) as usize;
        // The start's word (its bits from the start on), every word after,
        // then from the first word round to the start's (its bits below the
        // start last: they were checked first only from the start on).
        for k in 0..=words {
            let w = (first + k) % words;
            let mut word = self.free[w];
            if k == 0 {
                word &= u64::MAX << (start % 64);
            }
            if word == 0 {
                continue;
            }
            let p = (w as u32) * 64 + word.trailing_zeros();
            if p >= self.physical {
                continue;
            }
            self.free[w] &= !(1u64 << (p % 64));
            self.free_count -= 1;
            self.cursor = p + 1;
            return Some(p);
        }
        None
    }

    /// Returns pages to the free set (an aborted transaction's, or a
    /// released retired list). A page out of range or free already is
    /// skipped (a caller bug, caught in debug builds).
    pub(crate) fn give_back(&mut self, pages: &[u32]) {
        for &p in pages {
            let (w, bit) = ((p / 64) as usize, 1u64 << (p % 64));
            match self.free.get_mut(w) {
                Some(word) if p < self.physical && *word & bit == 0 => {
                    *word |= bit;
                    self.free_count += 1;
                }
                _ => debug_assert!(false, "page {p} given back twice or out of range"),
            }
        }
    }

    /// Records the pages a commit at `version` retired (reached by the
    /// version before it, not by it).
    pub(crate) fn retire(&mut self, version: u64, pages: Vec<u32>) {
        if !pages.is_empty() {
            self.retired.entry(version).or_default().extend(pages);
        }
    }

    /// The oldest version a reader may still need: the lower of both
    /// slots' usable versions and every live snapshot's.
    pub(crate) fn min_kept(&self) -> u64 {
        let slots = self.slots.iter().filter_map(SlotNow::version);
        let snaps = self.snapshots.keys().next().copied();
        slots.chain(snaps).min().unwrap_or(0)
    }

    /// The oldest live snapshot's version, if any: an open transaction's
    /// hold on its base (the root used's version while it is open) left
    /// out, so a caller refused `RegionFull` sees only the snapshots it
    /// can end.
    pub(crate) fn oldest_snapshot(&self) -> Option<u64> {
        let base = if self.txn {
            self.slots[at(self.used)].version()
        } else {
            None
        };
        self.snapshots
            .iter()
            .find(|&(&v, &n)| n > usize::from(Some(v) == base))
            .map(|(&v, _)| v)
    }

    /// Frees every retired list whose version is at or below
    /// [`Self::min_kept`]. Returns how many pages it freed.
    pub(crate) fn release_retired(&mut self) -> u32 {
        let keep = self.min_kept();
        let later = match keep.checked_add(1) {
            Some(k) => self.retired.split_off(&k),
            None => BTreeMap::new(),
        };
        let due = std::mem::replace(&mut self.retired, later);
        let mut n = 0;
        for pages in due.into_values() {
            n += pages.len() as u32;
            self.give_back(&pages);
        }
        n
    }

    /// A snapshot of `version` begins.
    pub(crate) fn hold(&mut self, version: u64) {
        *self.snapshots.entry(version).or_default() += 1;
    }

    /// A snapshot of `version` ends.
    pub(crate) fn unhold(&mut self, version: u64) {
        if let Some(n) = self.snapshots.get_mut(&version) {
            *n -= 1;
            if *n == 0 {
                let _gone = self.snapshots.remove(&version);
            }
        }
    }

    /// The root used's slot fields, or `NoRoot`.
    fn used_fields(&self) -> Result<(u64, u64, bool, u32, u32), Refusal> {
        match &self.slots[at(self.used)] {
            SlotNow::Usable {
                version,
                generation,
                twin,
                header_crc,
                compat,
                ..
            } => Ok((*version, *generation, *twin, *header_crc, *compat)),
            SlotNow::Other { .. } => Err(Refusal::NoRoot),
        }
    }

    fn read_only(&self) -> bool {
        !self.slots.iter().all(SlotNow::writable)
    }

    /// The next commit's header write: the slot not holding the root used,
    /// at [`next_generation`], version [`commit_version`].
    pub(crate) fn plan_commit(&self) -> Result<WritePlan, Refusal> {
        if self.read_only() {
            return Err(Refusal::ReadOnly);
        }
        if self.rollback.is_some() {
            return Err(Refusal::RollbackPending);
        }
        let (version, generation, twin, prev_crc, compat) = self.used_fields()?;
        let side = other(self.used);
        let other_gen = self.slots[at(side)].generation();
        Ok(WritePlan {
            side,
            generation: next_generation(generation, twin, other_gen).ok_or(Refusal::Exhausted)?,
            prev_crc,
            compat,
            version: commit_version(version).ok_or(Refusal::Exhausted)?,
        })
    }

    /// A transaction begins: refused while one is open (`Busy`) and
    /// whenever [`Self::plan_commit`] refuses (its commit could never
    /// land). Returns the plan its commit will make if nothing changes.
    pub(crate) fn begin_txn(&mut self) -> Result<WritePlan, Refusal> {
        if self.txn {
            return Err(Refusal::Busy);
        }
        let plan = self.plan_commit()?;
        self.txn = true;
        Ok(plan)
    }

    /// The open transaction ends (committed or aborted).
    pub(crate) fn end_txn(&mut self) {
        self.txn = false;
    }

    /// A transaction or a snapshot is live: a release is refused
    /// (`Overlap`) until they end.
    pub(crate) fn busy(&self) -> bool {
        self.txn || !self.snapshots.is_empty()
    }

    /// An accept's re-judge found the verdict reported: the slots as it
    /// read them now stand for the media (the same roots; a header that
    /// no longer reads, say, changes the next generation).
    pub(crate) fn reread(&mut self, slots: [SlotNow; 2]) {
        self.slots = slots;
    }

    /// Takes `n` free pages, all or none: `None` (nothing taken) when
    /// fewer are free.
    pub(crate) fn alloc_n(&mut self, n: u32) -> Option<Vec<u32>> {
        if self.free_count < n {
            return None;
        }
        let mut got = Vec::with_capacity(n as usize);
        for _ in 0..n {
            match self.alloc() {
                Some(p) => got.push(p),
                None => {
                    // `free_count` was at least `n`: never.
                    self.give_back(&got);
                    return None;
                }
            }
        }
        Some(got)
    }

    /// A release's header write: as a commit's slot and generation, the
    /// root used kept (allowed while a rollback is reported).
    pub(crate) fn plan_release(&self) -> Result<WritePlan, Refusal> {
        if self.read_only() {
            return Err(Refusal::ReadOnly);
        }
        let (version, generation, twin, prev_crc, compat) = self.used_fields()?;
        let side = other(self.used);
        let other_gen = self.slots[at(side)].generation();
        Ok(WritePlan {
            side,
            generation: next_generation(generation, twin, other_gen).ok_or(Refusal::Exhausted)?,
            prev_crc,
            compat,
            version,
        })
    }

    /// An accept's two writes, checked whole before the first (section
    /// 22: both generations and the stamp).
    pub(crate) fn plan_accept(&self) -> Result<AcceptPlan, Refusal> {
        if self.read_only() {
            return Err(Refusal::ReadOnly);
        }
        let Some(rollback) = self.rollback else {
            return Err(Refusal::NoRollback);
        };
        let (version, generation, twin, prev_crc, compat) = self.used_fields()?;
        let side = other(self.used);
        let other_gen = self.slots[at(side)].generation();
        Ok(AcceptPlan {
            twin: side,
            partner: self.used,
            generations: accept_generations(generation, twin, other_gen)
                .ok_or(Refusal::Exhausted)?,
            stamp: stamp_version(version, rollback.loss).ok_or(Refusal::Exhausted)?,
            prev_crc,
            compat,
        })
    }

    /// A commit's write is durable: its slot holds the root used, and the
    /// pages it retired (reached by the old root, not the new) wait until
    /// no reader needs the old version.
    pub(crate) fn after_commit(
        &mut self,
        plan: &WritePlan,
        header_crc: u32,
        root: Vec<u8>,
        retired: Vec<u32>,
    ) {
        self.slots[at(plan.side)] = SlotNow::Usable {
            version: plan.version,
            generation: plan.generation,
            twin: false,
            header_crc,
            compat: plan.compat,
            writable: true,
            root,
        };
        self.used = plan.side;
        self.retire(plan.version, retired);
        self.reported = RootVerdict::Use {
            side: plan.side,
            rollback: None,
        };
        let _freed = self.release_retired();
    }

    /// Both of an accept's writes are durable: both slots hold the root
    /// used at the stamp, the partner (the root used's own slot) one
    /// generation up, and the rollback is gone. `crcs` and `roots` are
    /// write 1's and write 2's header CRCs and root encodings as written
    /// (the stamp and the twin flag rewrite the root's bytes).
    pub(crate) fn after_accept(
        &mut self,
        plan: &AcceptPlan,
        crcs: (u32, u32),
        roots: (Vec<u8>, Vec<u8>),
    ) {
        let slot = |generation, twin, header_crc, root| SlotNow::Usable {
            version: plan.stamp,
            generation,
            twin,
            header_crc,
            compat: plan.compat,
            writable: true,
            root,
        };
        self.slots[at(plan.twin)] = slot(plan.generations.0, true, crcs.0, roots.0);
        self.slots[at(plan.partner)] = slot(plan.generations.1, false, crcs.1, roots.1);
        self.used = plan.partner;
        self.rollback = None;
        self.reported = RootVerdict::Use {
            side: plan.partner,
            rollback: None,
        };
        let _freed = self.release_retired();
    }

    /// An accept's first write is durable and its second failed before
    /// it was submitted: the media's verdict is now write 1's slot, the
    /// stamp, with nothing to report (section 22, "Accepting a
    /// rollback"), and the state follows it. The next write's generation
    /// then skips the partner's (`next_generation`, the twin flag).
    pub(crate) fn after_accept_first(&mut self, plan: &AcceptPlan, crc: u32, root: Vec<u8>) {
        self.slots[at(plan.twin)] = SlotNow::Usable {
            version: plan.stamp,
            generation: plan.generations.0,
            twin: true,
            header_crc: crc,
            compat: plan.compat,
            writable: true,
            root,
        };
        self.used = plan.twin;
        self.rollback = None;
        self.reported = RootVerdict::Use {
            side: plan.twin,
            rollback: None,
        };
        let _freed = self.release_retired();
    }

    /// The root used's version (0 when its slot is not usable: never, for
    /// state built by the open or a write).
    pub(crate) fn version_used(&self) -> u64 {
        self.slots[at(self.used)].version().unwrap_or(0)
    }

    /// The root used's bytes.
    pub(crate) fn root_used(&self) -> &[u8] {
        match &self.slots[at(self.used)] {
            SlotNow::Usable { root, .. } => root,
            SlotNow::Other { .. } => &[],
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use store_io_format::shadow::{RollbackCause, VERSION_LIMIT};

    use super::*;
    use store_io_format::shadow::Loss;

    fn usable(version: u64, generation: u64, twin: bool) -> SlotNow {
        SlotNow::Usable {
            version,
            generation,
            twin,
            header_crc: 0xC0u32.wrapping_add(generation as u32),
            compat: 5,
            writable: true,
            // Distinct per slot, as two encodings of one state differ in
            // their twin flag.
            root: vec![version as u8, generation as u8],
        }
    }

    fn all_free(n: u32) -> Vec<u64> {
        let mut v = vec![u64::MAX; (n as usize).div_ceil(64)];
        if n % 64 != 0 {
            *v.last_mut().unwrap() = (1u64 << (n % 64)) - 1;
        }
        v
    }

    #[test]
    fn test_all_free_and_provisioned() {
        for n in [1u32, 63, 64, 65, 128, 130] {
            assert_eq!(super::all_free(n).unwrap(), all_free(n), "{n}");
        }
        let g = Geometry::new(4, 18, 12, 12).unwrap();
        let roots = || [(7, vec![1, 2]), (9, vec![3, 4])];
        let st = ShadowState::provisioned(
            g,
            (8192, 18 * 4096),
            (0, 20 * 4096),
            1,
            0,
            [0; 16],
            roots(),
            all_free(18),
        )
        .unwrap();
        let inner = st.inner.lock().unwrap();
        assert_eq!(inner.used, Side::B);
        assert_eq!(inner.rollback, None);
        assert_eq!(inner.free_count(), 18);
        assert!(inner.retired_lists().is_empty());
        assert_eq!(
            inner.slots,
            [
                SlotNow::Usable {
                    version: 1,
                    generation: 1,
                    twin: true,
                    header_crc: 7,
                    compat: 0,
                    writable: true,
                    root: vec![1, 2],
                },
                SlotNow::Usable {
                    version: 1,
                    generation: 2,
                    twin: false,
                    header_crc: 9,
                    compat: 0,
                    writable: true,
                    root: vec![3, 4],
                },
            ]
        );
        // The next commit: slot A, past the twin's partner.
        let plan = inner.plan_commit().unwrap();
        assert_eq!(
            (plan.side, plan.generation, plan.version, plan.prev_crc),
            (Side::A, 3, 2, 9)
        );
        drop(inner);
        let mut short = all_free(18);
        short[0] &= !1;
        assert!(
            ShadowState::provisioned(
                g,
                (8192, 18 * 4096),
                (0, 20 * 4096),
                1,
                0,
                [0; 16],
                roots(),
                short
            )
            .is_none(),
            "a page not free"
        );
    }

    fn decayed(loss: Loss) -> Option<Rollback> {
        Some(Rollback {
            loss,
            cause: RollbackCause::Decayed,
        })
    }

    /// The state: with a rollback (`NoneLost`) when the other slot is not
    /// usable, as the judge reports.
    fn state(slots: [SlotNow; 2], used: Side, n: u32) -> Inner {
        let rollback = match slots[at(other(used))] {
            SlotNow::Usable { .. } => None,
            SlotNow::Other { .. } => decayed(Loss::NoneLost),
        };
        Inner::new(slots, used, rollback, n, all_free(n), BTreeMap::new()).unwrap()
    }

    #[test]
    fn test_new_checks_the_bitmap_and_the_root_used() {
        let s = || [usable(3, 3, false), usable(2, 2, false)];
        assert!(Inner::new(s(), Side::A, None, 70, all_free(70), BTreeMap::new()).is_some());
        assert_eq!(
            Inner::new(s(), Side::A, None, 70, all_free(70), BTreeMap::new())
                .unwrap()
                .free_count(),
            70
        );
        assert!(Inner::new(s(), Side::A, None, 70, all_free(64), BTreeMap::new()).is_none());
        assert!(
            Inner::new(s(), Side::A, None, 70, vec![0], BTreeMap::new()).is_none(),
            "short, no tail bit set"
        );
        assert!(
            Inner::new(s(), Side::A, None, 70, vec![0, 0, 0], BTreeMap::new()).is_none(),
            "long"
        );
        let retired = |pages: Vec<u32>| BTreeMap::from([(3u64, pages)]);
        let mut held = all_free(70);
        held[0] &= !(1 << 5);
        assert!(Inner::new(s(), Side::A, None, 70, held.clone(), retired(vec![5])).is_some());
        assert!(
            Inner::new(s(), Side::A, None, 70, held.clone(), retired(vec![6])).is_none(),
            "a retired page that is free"
        );
        assert!(
            Inner::new(s(), Side::A, None, 70, held, retired(vec![70])).is_none(),
            "a retired page past N"
        );
        let lone = || {
            [
                usable(3, 3, false),
                SlotNow::Other {
                    generation: None,
                    writable: true,
                },
            ]
        };
        assert!(
            Inner::new(lone(), Side::A, None, 8, all_free(8), BTreeMap::new()).is_none(),
            "one usable slot and no rollback"
        );
        assert!(
            Inner::new(
                lone(),
                Side::A,
                decayed(Loss::NoneLost),
                8,
                all_free(8),
                BTreeMap::new()
            )
            .is_some()
        );
        let mut tail = all_free(70);
        tail[1] |= 1 << 6;
        assert!(Inner::new(s(), Side::A, None, 70, tail, BTreeMap::new()).is_none());
        assert!(Inner::new(s(), Side::A, None, 64, all_free(64), BTreeMap::new()).is_some());
        let other = [
            SlotNow::Other {
                generation: Some(4),
                writable: true,
            },
            usable(2, 2, false),
        ];
        assert!(Inner::new(other, Side::A, None, 8, all_free(8), BTreeMap::new()).is_none());
    }

    #[test]
    fn test_alloc_and_give_back() {
        let mut s = state([usable(1, 1, true), usable(1, 2, false)], Side::B, 3);
        assert_eq!(
            (s.alloc(), s.alloc(), s.alloc()),
            (Some(0), Some(1), Some(2))
        );
        assert_eq!((s.alloc(), s.free_count()), (None, 0));
        s.give_back(&[1]);
        assert_eq!(s.free_count(), 1);
        assert_eq!(s.alloc(), Some(1), "wraps to the page given back");
        s.give_back(&[0, 2]);
        assert_eq!(s.alloc(), Some(2), "from the cursor on");
        assert_eq!(s.alloc(), Some(0));
        // Some free, none at or after the cursor: the search wraps.
        let mut t = state([usable(1, 1, true), usable(1, 2, false)], Side::B, 130);
        for want in 0..130 {
            assert_eq!(t.alloc(), Some(want));
        }
        t.give_back(&[65]);
        assert_eq!(t.alloc(), Some(65));
    }

    #[test]
    fn test_retired_pages_wait_for_every_reader() {
        let mut s = state([usable(1, 1, true), usable(1, 2, false)], Side::B, 8);
        for _ in 0..8 {
            let _p = s.alloc().unwrap();
        }
        // Commit 2 retires page 3 (reached by 1, not by 2).
        let c = s.plan_commit().unwrap();
        assert_eq!((c.side, c.version), (Side::A, 2));
        s.hold(1);
        s.after_commit(&c, 0xAA, vec![2], vec![3]);
        assert_eq!(s.min_kept(), 1, "slot B still holds 1");
        assert_eq!(s.free_count(), 0);
        let c = s.plan_commit().unwrap();
        s.after_commit(&c, 0xAB, vec![3], vec![4]);
        assert_eq!(s.min_kept(), 1, "a snapshot of 1 lives");
        assert_eq!(s.free_count(), 0);
        s.hold(1);
        s.unhold(1);
        assert_eq!(s.min_kept(), 1, "one snapshot left");
        s.unhold(1);
        assert_eq!(s.min_kept(), 2);
        assert_eq!(
            s.release_retired(),
            1,
            "page 3: version 2 is the oldest kept"
        );
        assert_eq!(s.alloc(), Some(3));
        let c = s.plan_commit().unwrap();
        s.after_commit(&c, 0xAC, vec![4], vec![]);
        assert_eq!((s.min_kept(), s.free_count()), (3, 1), "page 4 freed");
        s.unhold(9);
        assert_eq!(s.min_kept(), 3);
    }

    #[test]
    fn test_commit_plans_follow_the_generation_rule() {
        // After provisioning: A twin at 1, B its partner at 2, B used.
        let s = state([usable(1, 1, true), usable(1, 2, false)], Side::B, 8);
        let c = s.plan_commit().unwrap();
        assert_eq!(
            c,
            WritePlan {
                side: Side::A,
                generation: 3,
                prev_crc: 0xC2,
                compat: 5,
                version: 2,
            }
        );
        // A twin used: its partner's generation is skipped.
        let s = state([usable(4, 7, true), usable(3, 5, false)], Side::A, 8);
        assert_eq!(s.plan_commit().unwrap().generation, 9);
        // The other slot's readable header counts, even when not usable.
        let damaged = SlotNow::Other {
            generation: Some(20),
            writable: true,
        };
        let mut s = state([usable(4, 7, false), damaged], Side::A, 8);
        s.rollback = None;
        assert_eq!(s.plan_commit().unwrap().generation, 21);
        let r = s.plan_release().unwrap();
        assert_eq!((r.side, r.generation, r.version), (Side::B, 21, 4));
        // Limits.
        let s = state(
            [usable(VERSION_LIMIT - 1, 7, false), usable(1, 2, false)],
            Side::A,
            8,
        );
        assert_eq!(s.plan_commit(), Err(Refusal::Exhausted));
        assert!(s.plan_release().is_ok());
        let s = state(
            [usable(4, u64::MAX, false), usable(1, 2, false)],
            Side::A,
            8,
        );
        assert_eq!(s.plan_commit(), Err(Refusal::Exhausted));
        assert_eq!(s.plan_release(), Err(Refusal::Exhausted));
    }

    #[test]
    fn test_refusals() {
        let ro = SlotNow::Other {
            generation: Some(1),
            writable: false,
        };
        let s = state([usable(4, 7, false), ro], Side::A, 8);
        assert_eq!(s.plan_commit(), Err(Refusal::ReadOnly));
        assert_eq!(s.plan_release(), Err(Refusal::ReadOnly));
        assert_eq!(s.plan_accept(), Err(Refusal::ReadOnly));
        let s = state([usable(4, 7, false), usable(3, 6, false)], Side::A, 8);
        assert_eq!(s.plan_accept(), Err(Refusal::NoRollback));
        let mut s = s;
        s.rollback = Some(Rollback {
            loss: Loss::NoneLost,
            cause: RollbackCause::Decayed,
        });
        assert_eq!(s.plan_commit(), Err(Refusal::RollbackPending));
        assert!(s.plan_release().is_ok(), "release gives the rollback up");
        s.used = Side::B;
        s.slots[1] = SlotNow::Other {
            generation: None,
            writable: true,
        };
        assert_eq!(s.plan_release(), Err(Refusal::NoRoot));
        assert_eq!(s.plan_accept(), Err(Refusal::NoRoot));
        assert_eq!(s.root_used(), &[] as &[u8]);
    }

    #[test]
    fn test_accept_plans_and_records_both_writes() {
        let damaged = SlotNow::Other {
            generation: Some(9),
            writable: true,
        };
        let mut s = state([usable(5, 8, false), damaged], Side::A, 8);
        s.rollback = Some(Rollback {
            loss: Loss::Lost(6),
            cause: RollbackCause::UncleanStop,
        });
        assert_eq!(s.root_used(), &[5, 8]);
        let p = s.plan_accept().unwrap();
        assert_eq!(
            p,
            AcceptPlan {
                twin: Side::B,
                partner: Side::A,
                generations: (10, 11),
                stamp: 7,
                prev_crc: 0xC8,
                compat: 5,
            }
        );
        s.after_accept(&p, (0xD1, 0xD2), (vec![7, 1], vec![7, 0]));
        assert_eq!(s.rollback, None);
        assert_eq!(s.used, Side::A);
        assert_eq!(s.root_used(), &[7, 0], "the partner's root as written");
        assert!(matches!(&s.slots[1], SlotNow::Usable { root, .. } if root == &[7, 1]));
        assert_eq!(s.slots[1].version(), Some(7));
        assert_eq!(s.slots[1].generation(), Some(10));
        assert!(matches!(s.slots[1], SlotNow::Usable { twin: true, .. }));
        assert!(matches!(
            s.slots[0],
            SlotNow::Usable {
                twin: false,
                generation: 11,
                header_crc: 0xD2,
                ..
            }
        ));
        assert_eq!(
            s.reported,
            RootVerdict::Use {
                side: Side::A,
                rollback: None
            }
        );
        // The next commit is one above the stamp, two generations up.
        let c = s.plan_commit().unwrap();
        assert_eq!((c.side, c.generation, c.version), (Side::B, 12, 8));
        // A decoded lost root above S + 1 lifts the stamp.
        let mut s = state([usable(5, 8, false), usable(9, 9, false)], Side::A, 8);
        s.rollback = Some(Rollback {
            loss: Loss::Lost(9),
            cause: RollbackCause::Decayed,
        });
        assert_eq!(s.plan_accept().unwrap().stamp, 10);
        s.rollback = Some(Rollback {
            loss: Loss::PossiblyLost(VERSION_LIMIT - 1),
            cause: RollbackCause::Decayed,
        });
        assert_eq!(s.plan_accept(), Err(Refusal::Exhausted));
        let mut s = state(
            [usable(5, u64::MAX - 1, false), usable(1, 1, false)],
            Side::A,
            8,
        );
        s.rollback = Some(Rollback {
            loss: Loss::NoneLost,
            cause: RollbackCause::Decayed,
        });
        assert_eq!(s.plan_accept(), Err(Refusal::Exhausted));
    }

    #[test]
    fn test_cache_bounds_and_never_serves_a_reused_page() {
        let key = |physical, version, crc32c| CacheKey {
            physical,
            version,
            crc32c,
        };
        let bytes = |b: u8| -> Arc<[u8]> { Arc::from(vec![b; 8]) };
        assert_eq!(TreeCache::new(4096).cap, CACHE_PAGES);
        assert_eq!(TreeCache::new(1 << 20).cap, 4);
        assert_eq!(TreeCache::new(CACHE_BYTES).cap, 1);
        let mut none = TreeCache::new(8 << 20);
        none.put(key(1, 1, 1), bytes(1));
        assert_eq!(none.len(), 0, "pages over the byte bound are not kept");
        assert!(none.get(key(1, 1, 1)).is_none());

        let mut c = TreeCache::new(1 << 20);
        c.put(key(5, 2, 0xAA), bytes(2));
        assert_eq!(c.get(key(5, 2, 0xAA)).as_deref(), Some(&[2u8; 8][..]));
        // Physical page 5 reused by version 4: the old line never matches.
        assert!(c.get(key(5, 4, 0xAA)).is_none());
        assert!(c.get(key(5, 2, 0xAB)).is_none());
        assert!(c.get(key(6, 2, 0xAA)).is_none());
        c.put(key(5, 4, 0xBB), bytes(4));
        assert_eq!(c.get(key(5, 4, 0xBB)).as_deref(), Some(&[4u8; 8][..]));
        assert_eq!(c.get(key(5, 2, 0xAA)).as_deref(), Some(&[2u8; 8][..]));
        // Full at 4: the least recently used goes.
        c.put(key(7, 1, 0), bytes(7));
        c.put(key(8, 1, 0), bytes(8));
        assert_eq!(c.len(), 4);
        assert!(c.get(key(5, 4, 0xBB)).is_some());
        c.put(key(9, 1, 0), bytes(9));
        assert_eq!(c.len(), 4);
        assert!(c.get(key(5, 2, 0xAA)).is_none(), "the least recently used");
        assert!(c.get(key(5, 4, 0xBB)).is_some());
        assert!(c.get(key(7, 1, 0)).is_some());
        // The same key again replaces its line in place.
        c.put(key(7, 1, 0), bytes(70));
        assert_eq!(c.len(), 4);
        assert_eq!(c.get(key(7, 1, 0)).as_deref(), Some(&[70u8; 8][..]));
        // A hit counts as a use: the line read last is kept.
        let mut c = TreeCache::new(1 << 20);
        for x in 1..=4 {
            c.put(key(x, 1, 0), bytes(x as u8));
        }
        assert!(c.get(key(1, 1, 0)).is_some());
        c.put(key(5, 1, 0), bytes(5));
        assert!(c.get(key(1, 1, 0)).is_some(), "read last, kept");
        assert!(c.get(key(2, 1, 0)).is_none(), "the least recently used");
    }

    #[test]
    fn test_oldest_snapshot() {
        let mut s = state([usable(3, 3, false), usable(2, 2, false)], Side::A, 8);
        assert_eq!(s.oldest_snapshot(), None);
        s.hold(3);
        s.hold(2);
        s.hold(3);
        assert_eq!(s.oldest_snapshot(), Some(2));
        s.unhold(2);
        assert_eq!(s.oldest_snapshot(), Some(3));
        s.unhold(3);
        assert_eq!(s.oldest_snapshot(), Some(3));
        s.unhold(3);
        assert_eq!(s.oldest_snapshot(), None);
    }

    #[test]
    fn test_of_finds_only_a_shadow_state() {
        let cell: OnceLock<Arc<dyn Any + Send + Sync>> = OnceLock::new();
        assert!(from_ext(&cell).is_none());
        let other: OnceLock<Arc<dyn Any + Send + Sync>> = OnceLock::new();
        assert!(other.set(Arc::new(7u32)).is_ok());
        assert!(from_ext(&other).is_none());
        let inner = state([usable(1, 1, true), usable(1, 2, false)], Side::B, 8);
        let st = ShadowState {
            inner: Mutex::new(inner),
            geometry: Geometry::new(1, 9, 12, 12).unwrap(),
            extent: (1 << 20, 8 << 12),
            region_generation: 1,
            fill: 0,
            fill_key: [0; 16],
            header_compat: 0,
            cache: Mutex::new(TreeCache::new(4096)),
            span: (1 << 20, (1 << 20) + (10 << 12)),
            last_writer: None,
        };
        assert!(cell.set(Arc::new(st)).is_ok());
        let got = from_ext(&cell).unwrap();
        assert_eq!(got.extent, (1 << 20, 8 << 12));
        assert_eq!(got.geometry.physical(), 9);
        assert_eq!(
            (got.region_generation, got.fill, got.fill_key),
            (1, 0, [0; 16])
        );
        assert_eq!(got.inner.lock().unwrap().used, Side::B);
        assert_eq!(
            (other_side(Side::A), other_side(Side::B)),
            (Side::B, Side::A)
        );
    }

    fn other_side(s: Side) -> Side {
        other(s)
    }
}
