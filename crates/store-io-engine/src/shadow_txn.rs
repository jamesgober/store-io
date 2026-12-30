//! Shadow regions' transactions (`docs/FORMAT.md` section 22, "Commit";
//! D-202, D-203; V10c2): [`ShadowTransaction`], begun by
//! [`ShadowRegion::begin`], writes logical pages copy-on-write and commits
//! them as one new root.
//!
//! A layer-2 module, beside `shadow_region`: it reads and writes through
//! the store's raw paths and records what became durable in the region's
//! [`ShadowState`] (layer 1).
//!
//! One transaction is open on a region at a time. Its writes go to free
//! physical pages as they are made (a page it writes twice is rewritten in
//! place: no durable root reaches it), with room for the commit's tree
//! pages reserved at the same time, so a commit never runs out of pages.
//! Its commit, in section 22's order:
//!
//! 1. the map page of each written page, and the directory page of each
//!    such map page, patched and written to their reserved pages, version
//!    `v + 1`, every untouched entry kept;
//! 2. one flush (on a power-safe store, completion), so every page the new
//!    root names is durable before it;
//! 3. the root, naming the new directory entries, written to the slot not
//!    holding the root used, at [`next_generation`], version
//!    [`commit_version`], durably;
//! 4. only then the state switches: the new root used, the pages the old
//!    root reached and the new does not retired until no reader needs them
//!    (`ShadowState`'s reuse rule).
//!
//! A failure before the root is submitted changes nothing: its pages go
//! back and the root used stays. A root write whose fate is unknown
//! poisons the store (`DurabilityUnknown`); its pages stay taken (the root
//! may be on the media), and the state never runs ahead of the media.
//!
//! [`next_generation`]: store_io_format::shadow::next_generation
//! [`commit_version`]: store_io_format::shadow::commit_version

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use store_io_core::error::{CorruptionKind, Error, ErrorContext, FirstCause, NotWrittenCause, Op};
use store_io_format::crc32c::crc32c;
use store_io_format::shadow::{
    Entry, Level, RootParts, ShadowHeader, Side, caller_capacity, encode_root,
    encode_shadow_header, encode_tree_page,
};
use store_io_format::slot::{SlotIndex, SlotStatus};
use store_io_platform::Platform;

use crate::health::Rests;
use crate::io::{ctx, not_written};
use crate::lifecycle::retired_error;
use crate::receipt::DurableReceipt;
use crate::settle::{Wrote, settle_pumped};
use crate::shadow_map::{by_map, patch, unwritten};
use crate::shadow_region::{ShadowRegion, ShadowSnapshot};
use crate::shadow_state::{self, Refusal, ShadowState};
use crate::slots::NextSlot;
use crate::store::{LiveRegion, WriteFate, durable_write_fated};

/// What a commit made durable: the version it committed and its receipt
/// (a dependent write may name it).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ShadowCommit {
    /// The version committed: the region's root used from now on.
    pub version: u64,
    /// The receipt for the commit, backed by its flush.
    pub receipt: DurableReceipt,
}

impl<P: Platform> ShadowRegion<P>
where
    P::Queue: Send,
{
    /// Begins a transaction on the root used (`docs/FORMAT.md` section 22):
    /// its writes are its own until its commit makes them the region's next
    /// version, and dropping it uncommitted gives them up. One transaction
    /// is open on a region at a time.
    ///
    /// # Errors
    ///
    /// `NotWritten(ReadOnly)` on a read-only store or region; `Poisoned`;
    /// `NotWritten(RollbackPending)` while a rollback is reported (accept
    /// it first); `NotWritten(Overlap)` while another transaction is open
    /// on the region; `NotWritten(TooLarge)` when the next version or
    /// generation would overflow; `NotWritten(NotReady)` once the region
    /// is released.
    pub fn begin(&self) -> Result<ShadowTransaction<P>, Error> {
        self.store.ready_for(&self.state)?;
        let (base, plan) = self.snapshot_with(|inner| {
            let plan = inner.begin_txn().map_err(|why| refusal(why, &self.state))?;
            // The base is the root used as claimed: its next version.
            if Some(plan.version) != inner.version_used().checked_add(1) {
                inner.end_txn();
                return Err(corrupt(&self.state));
            }
            Ok(plan)
        })?;
        Ok(ShadowTransaction {
            region: self.clone(),
            base,
            version: plan.version,
            writes: BTreeMap::new(),
            maps: BTreeMap::new(),
            dirs: BTreeMap::new(),
            done: false,
        })
    }
}

/// One transaction on a shadow region: logical pages written copy-on-write,
/// committed together as one new version ([`Self::commit`]), or given up
/// when dropped uncommitted.
#[must_use = "dropping it gives up its writes"]
pub struct ShadowTransaction<P: Platform>
where
    P::Queue: Send,
{
    region: ShadowRegion<P>,
    /// The root used when it began, held: its pages stay while it lives.
    base: ShadowSnapshot<P>,
    /// The version its commit makes.
    version: u64,
    /// Each page written: its new entry (version `version`).
    writes: BTreeMap<u32, Entry>,
    /// Each touched map page's reserved physical page.
    maps: BTreeMap<u32, u32>,
    /// Each touched directory page's reserved physical page.
    dirs: BTreeMap<u32, u32>,
    /// Committed, or its commit's root submitted: nothing to give back.
    done: bool,
}

impl<P: Platform> std::fmt::Debug for ShadowTransaction<P>
where
    P::Queue: Send,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShadowTransaction")
            .field("region", &self.region.state.name.as_str())
            .field("base", &self.base.version())
            .field("pages", &self.writes.len())
            .finish_non_exhaustive()
    }
}

impl<P: Platform> Drop for ShadowTransaction<P>
where
    P::Queue: Send,
{
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // Aborted: every page it took goes back (no durable root reaches
        // one), and the region takes another transaction. No I/O here.
        if let Some(s) = shadow_state::of(&self.region.state) {
            let mut inner = s.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.give_back(&self.taken());
            inner.end_txn();
        }
    }
}

impl<P: Platform> ShadowTransaction<P>
where
    P::Queue: Send,
{
    /// The version it began on: the root used then.
    #[must_use]
    pub fn base_version(&self) -> u64 {
        self.base.version()
    }

    /// Every physical page it holds: its data pages and the tree pages
    /// reserved for its commit.
    fn taken(&self) -> Vec<u32> {
        let data = self.writes.values().map(|e| e.physical);
        data.chain(self.maps.values().copied())
            .chain(self.dirs.values().copied())
            .collect()
    }

    /// Writes logical page `page` (exactly one page of `data`) for this
    /// transaction. It reads back through [`Self::read`] at once, and
    /// becomes the region's at the commit.
    ///
    /// Room for the commit is taken with the write: the data page, and the
    /// page's map and directory pages when no earlier write touched them.
    /// When the region has fewer free pages, nothing is taken and the
    /// transaction stays as it was, still usable: commit what it holds, or
    /// let readers go ([`ShadowRegion::oldest_snapshot`]: pages the oldest
    /// snapshot reaches are kept) and write again.
    ///
    /// # Errors
    ///
    /// `NotWritten(OutOfBounds)` past the last page;
    /// `NotWritten(InvalidOptions)` when `data` is not one page;
    /// `NotWritten(RegionFull)` when the region has too few free pages;
    /// `NotWritten(ReadOnly)`, `Poisoned`, `NotWritten(NotReady)` once the
    /// region is released; or the write's own error (`Io`, `QueueFull`:
    /// nothing taken; `DurabilityUnknown`: the store is poisoned).
    pub fn write(&mut self, page: u32, data: &[u8]) -> Result<(), Error> {
        let g = self.region.geometry;
        let r = Arc::clone(&self.region.state);
        let Some((d, k, _)) = g.locate(page) else {
            return Err(not_written(NotWrittenCause::OutOfBounds, ctx(&r)));
        };
        if data.len() != g.page_size() {
            return Err(not_written(NotWrittenCause::InvalidOptions, ctx(&r)));
        }
        let _pass = r.gate.enter().map_err(|why| retired_error(why, &r))?;
        self.region.store.ready_for(&r)?;
        let st = shadow_state::of(&r).ok_or_else(|| corrupt(&r))?;
        let m = d * g.per_page() + k;
        // A page written before is rewritten in place; else a new page,
        // with its map and directory pages' room when first touched.
        let (physical, took) = match self.writes.get(&page) {
            Some(e) => (e.physical, None),
            None => {
                let new_map = !self.maps.contains_key(&m);
                let new_dir = !self.dirs.contains_key(&d);
                let n = 1 + u32::from(new_map) + u32::from(new_dir);
                let got = st
                    .inner
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .alloc_n(n);
                let Some(got) = got else {
                    return Err(not_written(NotWrittenCause::RegionFull, ctx(&r)));
                };
                let mut it = got.iter().copied();
                let physical = it.next();
                if new_map {
                    if let Some(x) = it.next() {
                        let _none = self.maps.insert(m, x);
                    }
                }
                if new_dir {
                    if let Some(x) = it.next() {
                        let _none = self.dirs.insert(d, x);
                    }
                }
                let Some(physical) = physical else {
                    // `alloc_n` gave `n >= 1` pages: never.
                    return Err(corrupt(&r));
                };
                (physical, Some((got, new_map, new_dir)))
            }
        };
        match self.put_page(physical, data, self.base.span(u64::from(page), 1)) {
            Ok(()) => {
                let entry = Entry {
                    version: self.version,
                    physical,
                    crc32c: crc32c(data),
                };
                let _old = self.writes.insert(page, entry);
                Ok(())
            }
            Err(e) => {
                // A new page that was not written goes back, with the room
                // this write took; a page rewritten in place keeps its
                // entry (a refused write left it whole; a write of unknown
                // fate poisoned the store).
                if let Some((got, new_map, new_dir)) = took {
                    if new_map {
                        let _gone = self.maps.remove(&m);
                    }
                    if new_dir {
                        let _gone = self.dirs.remove(&d);
                    }
                    st.inner
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .give_back(&got);
                }
                Err(e)
            }
        }
    }

    /// Writes one whole page at physical page `x` (completed when it
    /// returns; durable only after a flush).
    fn put_page(&self, x: u32, data: &[u8], c: ErrorContext) -> Result<(), Error> {
        let s = &self.region.store;
        let r = &self.region.state;
        let at = u64::from(x) * data.len() as u64;
        let outcome = s.write_staged_with(r, at, data, c, || Ok(()))?;
        let wrote = Wrote::Page {
            start: at,
            end: at + data.len() as u64,
        };
        settle_pumped(s, r, wrote, outcome).map(|_ticket| ())
    }

    /// Reads logical page `page` as this transaction sees it: its own write
    /// if it made one, else the base version's page.
    ///
    /// # Errors
    ///
    /// As [`ShadowSnapshot::read`].
    pub fn read(&self, page: u32, out: &mut [u8]) -> Result<(), Error> {
        let Some(e) = self.writes.get(&page).copied() else {
            return self.base.read(page, out);
        };
        let r = &self.region.state;
        if out.len() != self.region.geometry.page_size() {
            return Err(not_written(NotWrittenCause::InvalidOptions, ctx(r)));
        }
        let span = self.base.span(u64::from(page), 1);
        let got = match r.gate.enter() {
            Ok(_pass) => self
                .base
                .read_physical(e.physical, out, span.clone())
                .and_then(|()| {
                    if crc32c(out) == e.crc32c {
                        Ok(())
                    } else {
                        Err(Error::Corruption {
                            kind: CorruptionKind::Metadata,
                            ctx: span,
                        })
                    }
                }),
            Err(why) => Err(retired_error(why, r)),
        };
        if got.is_err() {
            out.fill(0);
        }
        got
    }

    /// Commits the transaction with `root`, the caller's root bytes, and no
    /// log position. See [`Self::commit_at`].
    ///
    /// # Errors
    ///
    /// As [`Self::commit_at`].
    pub fn commit(self, root: &[u8]) -> Result<ShadowCommit, Error> {
        self.commit_with(root, None)
    }

    /// Commits the transaction with `root`, the caller's root bytes, and
    /// `log_position`, the caller's log position (after a rollback, a
    /// snapshot of the served version gives its position: replay from
    /// there). Durable when it returns: every page written,
    /// then flushed, then the new root written durably to the header slot
    /// not holding the root used (`docs/FORMAT.md` section 22, "Commit").
    /// A crash before the root lands leaves the base version, the pages
    /// free; after, the new version.
    ///
    /// # Errors
    ///
    /// `NotWritten(TooLarge)` for more root bytes than the region's root
    /// holds, or a version or generation that would overflow;
    /// `NotWritten(RollbackPending)`, `NotWritten(ReadOnly)`, `Poisoned`,
    /// `NotWritten(NotReady)` once the region is released;
    /// `Corruption(Metadata)` when a tree page it patches fails its checks,
    /// `Corruption(MediaError)` or `Io` when one does not read; a write's
    /// or flush's own error. Any of these before the root's write reaches
    /// the device changes nothing (the pages go back). Once it has,
    /// any failure (its write's, or the barrier's after it, a store
    /// poisoned meanwhile by another call included) is `DurabilityUnknown`:
    /// the store is poisoned, the pages stay taken, and the region holds
    /// the base version or the new one.
    pub fn commit_at(self, root: &[u8], log_position: u64) -> Result<ShadowCommit, Error> {
        self.commit_with(root, Some(log_position))
    }

    fn commit_with(
        mut self,
        root: &[u8],
        log_position: Option<u64>,
    ) -> Result<ShadowCommit, Error> {
        let r = Arc::clone(&self.region.state);
        let _pass = r.gate.enter().map_err(|why| retired_error(why, &r))?;
        let s = self.region.store.clone();
        s.ready_for(&r)?;
        let g = self.region.geometry;
        let log2 = s.block().trailing_zeros() as u8;
        let room = caller_capacity(log2, g.dir_pages()).unwrap_or(0);
        if root.len() > room {
            return Err(not_written(NotWrittenCause::TooLarge, ctx(&r)));
        }
        // Before the header is held, as for a slot's commit.
        let _policy = s.backing()?;
        // Header writes of the region, one at a time (D-203's lock order:
        // the header lock, then the state's).
        let mut header = r.header.lock().unwrap_or_else(PoisonError::into_inner);
        let st: &ShadowState = shadow_state::of(&r).ok_or_else(|| corrupt(&r))?;
        let plan = {
            let inner = st.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let plan = inner.plan_commit().map_err(|why| refusal(why, &r))?;
            if plan.version != self.version || inner.version_used() != self.base.version() {
                return Err(corrupt(&r));
            }
            plan
        };
        let entry = s.write_entry(&r);
        // 1-2: the tree pages, then one flush. Nothing named yet: a failure
        // here gives the pages back (`Drop`).
        let (dirs, retired) = self.write_tree()?;
        let _flushed = s.barrier_for(&r, entry)?;
        // 3: the root, durably, to the other slot.
        let mut root_bytes = vec![0u8; s.block() as usize];
        let parts = RootParts {
            version: plan.version,
            log_position,
            twin: false,
            geometry: g,
            dirs: &dirs,
            caller: root,
        };
        let n = encode_root(&parts, log2, &mut root_bytes).map_err(|_| corrupt(&r))?;
        root_bytes.truncate(n);
        let mut payload = vec![0u8; s.block() as usize];
        let h = ShadowHeader {
            region_id: r.id.get(),
            released: false,
            fill: st.fill,
            compat_flags: st.header_compat,
            region_generation: st.region_generation,
            fill_key: st.fill_key,
            extent: st.extent,
            root: &root_bytes,
        };
        let n = encode_shadow_header(&h, log2, &mut payload).map_err(|_| corrupt(&r))?;
        payload.truncate(n);
        let at = s.header_at(&r);
        let next = NextSlot {
            index: slot_index(plan.side),
            generation: plan.generation,
            owner_generation: s.inner.owner_generation,
            prev_header_crc: plan.prev_crc,
            payload: &payload,
            meta_seq: 0,
            compat_flags: plan.compat,
        };
        let written = {
            let inner = &s.inner;
            let mut q = inner.queues.get(r.id.get() as usize);
            durable_write_fated::<P>(
                &mut q,
                &inner.file,
                &inner.pool,
                &at,
                &next,
                &Rests::on(inner.policy),
                &inner.domain,
            )
            .inspect_err(|_| s.wake_frontiers())
        };
        // What the root rests on is asked once it is written: a failure
        // then leaves its fate unknown, as the barrier's own.
        let written = written.and_then(|(w, need)| {
            s.slot_backing(s.inner.policy.flush.then_some(need))
                .map(|by| (w, by))
                .map_err(WriteFate::Unknown)
        });
        let (written, by) = match written {
            Ok(w) => w,
            Err(fate) => {
                // Issued, its fate unknown (the write itself, or the
                // barrier after it, failed: the store is poisoned): the root
                // may be on the media, so its pages stay taken. Refused
                // before the device saw it: nothing named them, and `Drop`
                // gives them back.
                if fate.unknown() {
                    self.done = true;
                    st.inner
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .end_txn();
                }
                return Err(fate.fate_error());
            }
        };
        // The slot as written: the next write's `prev_header_crc`.
        let SlotStatus::Valid(info) = written.status else {
            // Durable, yet not what was meant: never. The state cannot
            // follow, so nothing may write after it.
            self.done = true;
            s.inner
                .domain
                .poison(FirstCause::new(Some(Op::Write), None));
            s.wake_frontiers();
            return Err(corrupt(&r));
        };
        *header = header.after(written);
        // 4: the state follows the media.
        self.done = true;
        {
            let mut inner = st.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.after_commit(&plan, info.header_crc32c, root_bytes, retired);
            inner.end_txn();
        }
        drop(header);
        Ok(ShadowCommit {
            version: plan.version,
            receipt: s.receipt(&r, 0, g.data_len(), false, by),
        })
    }

    /// Step 1 of a commit: each touched map page patched and written to
    /// its reserved page, then each touched directory page. Returns the
    /// root's new directory entries and the pages the base reached that
    /// the new version does not (the data, map and directory pages it
    /// replaced).
    fn write_tree(&self) -> Result<(Vec<Entry>, Vec<u32>), Error> {
        let g = self.region.geometry;
        let r = &self.region.state;
        let e = g.per_page();
        let ps = g.page_size();
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(ps)
            .map_err(|_| not_written(NotWrittenCause::PoolExhausted, ctx(r)))?;
        buf.resize(ps, 0);
        let mut retired = Vec::new();
        // The base's directory pages, as read (each at most once).
        let mut dir_pages: BTreeMap<u32, Vec<Entry>> = BTreeMap::new();
        let mut new_maps: BTreeMap<u32, Vec<(u32, Entry)>> = BTreeMap::new();
        for (m, changes) in by_map(&self.writes, &g) {
            let (d, k) = (m / e, m % e);
            let count = g.count(Level::Map, m).ok_or_else(|| corrupt(r))?;
            let dir_entries = self.base_dir(d, &mut dir_pages)?;
            let named = dir_entries
                .get(k as usize)
                .copied()
                .ok_or_else(|| corrupt(r))?;
            let span = self.base.span(u64::from(m) * u64::from(e), u64::from(e));
            let old = if named.written() {
                self.base.tree_entries(Level::Map, m, named, span.clone())?
            } else {
                unwritten(count)
            };
            // The data pages replaced; the old map page itself is the
            // directory page's to name (its patch below replaces it).
            let (entries, replaced) = patch(&old, &changes).ok_or_else(|| corrupt(r))?;
            retired.extend(replaced);
            let x = *self.maps.get(&m).ok_or_else(|| corrupt(r))?;
            let crc = encode_tree_page(Level::Map, self.version, m, &entries, &g, &mut buf)
                .map_err(|_| corrupt(r))?;
            self.put_page(x, &buf, span)?;
            let entry = Entry {
                version: self.version,
                physical: x,
                crc32c: crc,
            };
            new_maps.entry(d).or_default().push((k, entry));
        }
        let mut root_dirs = self.base.dirs.clone();
        for (d, changes) in new_maps {
            let old = self.base_dir(d, &mut dir_pages)?;
            // The old map pages replaced, and the old directory page itself
            // (the root names it: no page's patch replaces it).
            let (entries, replaced) = patch(&old, &changes).ok_or_else(|| corrupt(r))?;
            retired.extend(replaced);
            let named = root_dirs
                .get(d as usize)
                .copied()
                .ok_or_else(|| corrupt(r))?;
            if named.written() {
                retired.push(named.physical);
            }
            let x = *self.dirs.get(&d).ok_or_else(|| corrupt(r))?;
            let span = self.base.span(
                u64::from(d) * u64::from(e) * u64::from(e),
                u64::from(e) * u64::from(e),
            );
            let crc = encode_tree_page(Level::Directory, self.version, d, &entries, &g, &mut buf)
                .map_err(|_| corrupt(r))?;
            self.put_page(x, &buf, span)?;
            let slot = root_dirs.get_mut(d as usize).ok_or_else(|| corrupt(r))?;
            *slot = Entry {
                version: self.version,
                physical: x,
                crc32c: crc,
            };
        }
        Ok((root_dirs, retired))
    }

    /// The base's directory page `d`'s entries (unwritten when its root
    /// entry is), read once and kept in `seen`.
    fn base_dir(&self, d: u32, seen: &mut BTreeMap<u32, Vec<Entry>>) -> Result<Vec<Entry>, Error> {
        if let Some(entries) = seen.get(&d) {
            return Ok(entries.clone());
        }
        let g = self.region.geometry;
        let r = &self.region.state;
        let e = u64::from(g.per_page());
        let named = self
            .base
            .dirs
            .get(d as usize)
            .copied()
            .ok_or_else(|| corrupt(r))?;
        let entries = if named.written() {
            let span = self.base.span(u64::from(d) * e * e, e * e);
            self.base.tree_entries(Level::Directory, d, named, span)?
        } else {
            unwritten(g.count(Level::Directory, d).ok_or_else(|| corrupt(r))?)
        };
        let _none = seen.insert(d, entries.clone());
        Ok(entries)
    }
}

/// The slot index of `side`.
const fn slot_index(side: Side) -> SlotIndex {
    match side {
        Side::A => SlotIndex::A,
        Side::B => SlotIndex::B,
    }
}

/// The error for a header write the state refuses.
fn refusal(why: Refusal, r: &LiveRegion) -> Error {
    let cause = match why {
        Refusal::RollbackPending => NotWrittenCause::RollbackPending,
        Refusal::ReadOnly => NotWrittenCause::ReadOnly,
        Refusal::Exhausted => NotWrittenCause::TooLarge,
        Refusal::Busy => NotWrittenCause::Overlap,
        // Never for a commit: state the open or a write built.
        Refusal::NoRollback | Refusal::NoRoot => return corrupt(r),
    };
    not_written(cause, ctx(r))
}

/// `Corruption(Metadata)` naming the region.
fn corrupt(r: &LiveRegion) -> Error {
    Error::Corruption {
        kind: CorruptionKind::Metadata,
        ctx: ctx(r),
    }
}
