//! Provisioning a region in container format 2 (spec §10, §12), in three
//! phases (v0.5 E4 C13): under the metadata lock, its name and a table slot
//! claimed, its space placed by first fit over the free space (else past
//! everything allocated) and marked allocated, its tag charged (or the
//! bytes taken from its reservation, which keeps counting them reserved
//! until the commit); without the lock, filled, flushed and verified as in
//! format 1 and its header written in slot A; under the lock again,
//! committed by one table-page write carrying its entry (the page as it is
//! then), whose `footprint_seq` is that write's own `meta_seq`, and the
//! region made live in the same hold of the lock. Other provisionings,
//! growths, releases, reservations and space reports run during the fill.
//! A failure (or a panic) before the commit gives every hold back
//! ([`Holds`]).
//!
//! A capped region (`RegionOptions::max_size`, v0.5 E4 C10) is one extent
//! of its cap, flagged `FLAG_CAPPED`, charged whole: its data filled and
//! verified as any region's; the rest (the slack) allocated without being
//! written, or written too where the system cannot allocate it unwritten or
//! pays for it later (Windows, macOS: [`Store::writes_slack`]).

use std::sync::{Arc, Mutex, PoisonError};

use store_io_buf::IoBuf;
use store_io_core::error::{Error, ErrorContext, Named, NotWrittenCause, ReserveTag};
use store_io_core::id::{Generation, RegionId};
use store_io_format::judge::Standing;
use store_io_format::meta::{FillPattern, RegionKind, RegionName, RegionState};
use store_io_format::meta2::{
    Entry2, FLAG_CAPPED, PAGE_HEADER_LEN, PageHeader, RegionHeader2, encode_page,
    encode_region_header, entries_per_page,
};
use store_io_format::shadow::{
    Entry, Geometry, RootParts, ShadowEntry, ShadowHeader, encode_root, encode_shadow_header,
};
use store_io_format::slot::{FORMAT_2, SlotIndex, SlotStatus};
use store_io_platform::Platform;

use crate::frontier::AppendFrontier;
use crate::gate::Gate;
use crate::io::not_written;
use crate::layout::DATA_ALIGN;
use crate::shadow_state::{ShadowState, all_free};
use crate::slots::{NextSlot, PairAt, PairRead, plan_next};
use crate::space::{Reservation, lock_acct, no_space};
use crate::store::*;

impl<P: Platform> Store<P>
where
    P::Queue: Send,
{
    /// Provisions a format-2 region (the caller checked read-only and
    /// poison). See [`Store::provision`].
    pub(crate) fn provision2(
        &self,
        name: &str,
        kind: RegionKind,
        opts: crate::RegionOptions,
        from: Option<&mut Reservation<P>>,
        copied: Option<&crate::copy::CopyAttrs>,
        data: Option<&mut crate::provision::Content<'_>>,
    ) -> Result<Arc<LiveRegion>, Error> {
        let (placed, mut holds) = self.place2(name, kind.into(), opts, from, copied, None)?;
        // Any return before the commit drops `holds` armed: every hold
        // given back.
        self.fill_and_commit2(&placed, &mut holds, data)
    }

    /// Provisions a shadow region of geometry `g` (`docs/FORMAT.md`
    /// sections 19 and 22; the caller checked read-only, poison and the
    /// format): one extent of `N * page_size` bytes, filled whole with the
    /// store's pattern, made durable and verified; then both header slots
    /// with the first root and one flush; then the page commit.
    pub(crate) fn provision2_shadow(
        &self,
        name: &str,
        g: Geometry,
    ) -> Result<Arc<LiveRegion>, Error> {
        let opts = crate::RegionOptions::default().size(g.data_len());
        let (placed, mut holds) = self.place2(name, Kind::Shadow, opts, None, None, Some(g))?;
        self.fill_and_commit2(&placed, &mut holds, None)
    }

    /// A shadow region `copy_store` recreates (`docs/FORMAT.md` section
    /// 22, "copy_store"): placed as [`Self::provision2_shadow`] places it,
    /// keeping its source's generation, fill and tag (`copied`); its data
    /// area the source's bytes from `data`, byte for byte, made durable and
    /// verified; then both header slots as provisioning writes them
    /// (generation 1 the twin, 2 its partner) carrying `sh`'s root, the
    /// source's root used, at its own version; then the copied region
    /// checked as an open checks it (both slots read back, the tree the
    /// root reaches walked and every tree page's CRC and structure
    /// checked), before the page
    /// commit: a region whose tree does not check never exists. Its state
    /// is the check's, so the region is live as a reopen would serve it.
    ///
    /// # Errors
    ///
    /// As [`Self::provision2_shadow`] and the content's; `Corruption
    /// (Metadata)` naming `source` when the copied region does not check as
    /// a region serving that root with nothing to report (a tree page
    /// decayed since the source's open).
    pub(crate) fn provision2_shadow_copy(
        &self,
        name: &str,
        copied: &crate::copy::CopyAttrs,
        sh: &crate::copy::ShadowFacts,
        source: RegionId,
        data: &mut crate::provision::Content<'_>,
    ) -> Result<Arc<LiveRegion>, Error> {
        let g = sh.geometry;
        let opts = crate::RegionOptions::default().size(g.data_len());
        let (mut placed, mut holds) =
            self.place2(name, Kind::Shadow, opts, None, Some(copied), Some(g))?;
        placed.root = Some(CopiedRoot {
            root: sh.root.clone(),
            version: sh.version,
            source,
        });
        self.fill_and_commit2(&placed, &mut holds, Some(data))
    }

    /// Phase 1 of a format-2 provisioning (see the module docs): the name
    /// and a table slot claimed, the space placed and marked, the tag
    /// charged or the reservation's bytes held; what it holds is given back
    /// when the returned [`Holds`] drops armed.
    /// `shadow`: a shadow region's geometry (its `opts` then its data
    /// area's length exactly, uncapped).
    fn place2<'a>(
        &self,
        name: &str,
        kind: Kind,
        opts: crate::RegionOptions,
        from: Option<&'a mut Reservation<P>>,
        copied: Option<&crate::copy::CopyAttrs>,
        shadow: Option<Geometry>,
    ) -> Result<(Placed, Holds<'a, P>), Error> {
        let inner = &self.inner;
        let data_size = opts.size_bytes();
        // A region `copy_store` recreates keeps its tag, generation, fill
        // pattern and key.
        let tag = copied.map_or_else(|| from.as_ref().map_or(0, |r| r.tag()), |c| c.tag);
        let (fill, fill_key) = match copied {
            Some(c) => (c.fill, c.fill_key),
            None if inner.opts.keyed_fill => (FillPattern::KeyedV1, random_uuid()),
            None => (FillPattern::Zeros, [0; 16]),
        };
        let generation =
            Generation::from_raw(copied.map_or(1, |c| c.generation)).ok_or_else(corrupt)?;
        // Refusals before any I/O (spec §9 step 2, §10).
        if inner.frozen.load(std::sync::atomic::Ordering::Acquire) {
            return Err(not_written(
                NotWrittenCause::Frozen,
                ErrorContext::default(),
            ));
        }
        let too_large = || not_written(NotWrittenCause::TooLarge, ErrorContext::default());
        let rname = RegionName::new(name)
            .map_err(|_| not_written(NotWrittenCause::InvalidName, ErrorContext::default()))?;
        let block = inner.layout.block();
        let slot = kind == Kind::Slot;
        let data_size = if slot || (data_size == 0 && copied.is_some()) {
            0
        } else {
            store_io_core::align::align_up(data_size.max(1), block).ok_or_else(too_large)?
        };
        // A capped region: one extent of its cap (at least its size).
        let capped = opts.max_size_bytes().filter(|_| !slot);
        let capacity = match capped {
            Some(cap) => store_io_core::align::align_up(cap, block)
                .ok_or_else(too_large)?
                .max(data_size),
            None if slot => 0,
            None => data_size.max(block),
        };
        if capacity / block >= u64::from(u32::MAX) {
            return Err(too_large());
        }
        let extent = capacity.checked_add(2 * block).ok_or_else(too_large)?;
        let flags = if capped.is_some() { FLAG_CAPPED } else { 0 };
        let mut from = from;
        // Phase 1, under the metadata lock (spec §12, "choose and mark"):
        // the name and a table slot claimed, the space placed and marked,
        // the tag charged or the reservation's bytes held.
        let mut meta = lock_meta(&inner.meta);
        self.name_taken2(&meta, &rname)?;
        let (p, seq) = {
            let v2 = meta.v2.as_deref().ok_or_else(corrupt)?;
            let per_page = entries_per_page(inner.layout.log2_table);
            v2.pages
                .iter()
                .enumerate()
                .find_map(|(p, page)| {
                    let h = page.header?;
                    // Slots other provisionings hold count as taken; a seq
                    // past every one claimed (a seq never committed may be
                    // handed out again, as before: the next fill zeroes any
                    // header a failed one left).
                    let held = v2.claims.iter().filter(|c| c.page == p);
                    let claimed = held.clone().count();
                    let seq = held.map(|c| c.seq + 1).fold(h.next_seq, u32::max);
                    // Not a page holding an entry past its own write (see
                    // `Page2::ahead`): it is written only to remove it.
                    (page.standing == Standing::Confirmed
                        && usize::from(h.count) + claimed < usize::from(per_page)
                        && seq < u32::MAX
                        && page.ahead().next().is_none())
                    .then_some((p, seq))
                })
                .ok_or(Error::NoSpace {
                    tag: ReserveTag::Table,
                    ctx: ErrorContext::default(),
                })?
        };
        {
            let mut acct = lock_acct(&inner.acct);
            match &from {
                Some(r) if extent > r.remaining() => return Err(no_space(tag)),
                None if !acct.fits(tag, extent) => return Err(no_space(tag)),
                _ => {}
            }
        }
        // Placement (spec §10): first fit over the free space, else past
        // everything allocated. A large region's data area is aligned as in
        // format 1; a reservation's growth that finds no room for the
        // alignment places the region unaligned instead (format 1's rule).
        let reserved_after = {
            let acct = lock_acct(&inner.acct);
            match &from {
                Some(_) => acct.reserved().saturating_sub(extent),
                None => acct.reserved(),
            }
        };
        let mut align = if capacity >= DATA_ALIGN {
            DATA_ALIGN
        } else {
            block
        };
        let offset = loop {
            let v2 = meta.v2.as_deref().ok_or_else(corrupt)?;
            let offset = match v2.free.first_fit(extent, align, 2 * block) {
                Some(at) => at,
                None => v2.free.tail(align, 2 * block).ok_or_else(too_large)?,
            };
            let end = offset.checked_add(extent).ok_or_else(too_large)?;
            let target = self
                .tail(&meta)
                .max(end)
                .checked_add(reserved_after)
                .ok_or_else(too_large)?;
            match self.grow_to(&mut meta, target, tag) {
                Ok(()) => break offset,
                Err(Error::NoSpace { .. }) if align > block && from.is_some() => align = block,
                Err(e) => return Err(e),
            }
        };
        let extents: Vec<(u64, u64)> = if slot {
            Vec::new()
        } else {
            vec![(offset + 2 * block, capacity)]
        };
        // As the open records a footprint: the header blocks, then the data
        // extent (release removes exactly these).
        let mut footprint = vec![(offset, block), (offset + block, block)];
        footprint.extend(extents.iter().copied());
        // The holds, all at once (nothing below fails until phase 2). A
        // reservation's bytes stay counted reserved until the commit, so
        // every placement meanwhile still sizes the container past them.
        if let Some(r) = from.as_deref_mut() {
            r.hold(extent)?;
        }
        let container = meta.container_len;
        if let Some(v2) = meta.v2.as_deref_mut() {
            v2.claims.push(crate::v2::Claim {
                page: p,
                seq,
                name: rname,
            });
            v2.mark(&footprint, container);
        }
        let charged = if from.is_none() {
            lock_acct(&inner.acct).add_usage(tag, 0, extent);
            extent
        } else {
            0
        };
        drop(meta);
        let holds = Holds {
            store: self.clone(),
            ranges: footprint,
            claim: Some((p, seq)),
            tag,
            charged,
            from: from.map(|r| (r, extent)),
            armed: true,
        };
        let placed = Placed {
            kind,
            name: rname,
            tag,
            flags,
            id: ((p as u64) << 32) | u64::from(seq),
            page: p,
            seq,
            offset,
            data_size,
            capacity,
            extent,
            extents,
            fill_whole: capped.is_none() || self.writes_slack(),
            fill,
            fill_key,
            generation,
            shadow,
            root: None,
        };
        Ok((placed, holds))
    }

    /// Phases 2 and 3 of a format-2 provisioning placed and marked by
    /// phase 1: filled, made durable and verified, its header written, all
    /// without the metadata lock (other provisionings, growths, releases,
    /// reservations and space reports run meanwhile); then, under it, the
    /// commit: its page as it is now with the entry added, at the next
    /// `meta_seq` (the entry's `footprint_seq`), and in the same hold of the
    /// lock memory follows (the claim ends, the mark becomes the footprint,
    /// the usage counted, `holds` disarmed) and the region becomes live, so
    /// no other provisioning can take its name between the two.
    fn fill_and_commit2(
        &self,
        pl: &Placed,
        holds: &mut Holds<'_, P>,
        data: Option<&mut crate::provision::Content<'_>>,
    ) -> Result<Arc<LiveRegion>, Error> {
        let block = self.inner.layout.block();
        let written = match data {
            None => 0,
            // A region `copy_store` recreates (D-137): its data area is the
            // source's bytes instead of the pattern; the header blocks zero
            // and any slack the pattern, as a fill writes them.
            Some(data) => {
                let head = 2 * block + pl.data_size;
                self.write_range(pl.offset, head, 2 * block, 0, data)?;
                head
            }
        };
        self.commit2(pl, holds, written, false)
    }

    /// Phases 2 and 3 of a format-2 provisioning whose first `written`
    /// bytes from its header blocks on are written: the rest filled as a
    /// fill writes it (the header blocks zero, the data area and any slack
    /// the region's pattern at its offset), made durable and verified, its
    /// header written, and committed (see [`Self::fill_and_commit2`]).
    /// `cloned`: the data area shares another file's blocks
    /// ([`Self::provision2_cloned`]), verified but for its sharing.
    fn commit2(
        &self,
        pl: &Placed,
        holds: &mut Holds<'_, P>,
        written: u64,
        cloned: bool,
    ) -> Result<Arc<LiveRegion>, Error> {
        let inner = &self.inner;
        let block = inner.layout.block();
        let (fill, fill_key) = (pl.fill, pl.fill_key);
        // A shadow region's free bitmap, before anything is written: no
        // memory, no region (D-203 Q6). A copied one's comes from the check
        // of its copied tree, which allocates its own.
        let free = match (pl.shadow, &pl.root) {
            (Some(g), None) => Some(all_free(g.physical()).ok_or(Error::NotWritten {
                cause: NotWrittenCause::PoolExhausted,
                ctx: ErrorContext::default(),
            })?),
            _ => None,
        };
        // 1-3. Fill, make durable, verify (as format 1); a capped region's
        // slack allocated, not written (but where the slack is written),
        // never verified.
        let filled = if pl.fill_whole {
            pl.extent
        } else {
            2 * block + pl.data_size
        };
        if written < filled {
            self.fill_range(
                pl.offset + written,
                filled - written,
                (2 * block).saturating_sub(written),
                fill,
                &fill_key,
                written.saturating_sub(2 * block),
            )?;
        }
        if filled < pl.extent {
            inner
                .platform
                .allocate_range(&inner.file, pl.offset + filled, pl.extent - filled)
                .map_err(|raw| {
                    crate::store::space_err(store_io_core::error::Op::Allocate, raw, pl.tag)
                })?;
        }
        self.flush_all_accounted()?;
        // A cloned data area shares its source's blocks (D-198): verified
        // but for its sharing. (The header blocks and any slack were written
        // after the clone, and a written block is the file's own.)
        self.verify_range(pl.offset, filled, cloned)?;
        // 4. The header in slot A, generation 1, Ready; a shadow region's
        // in both slots (`shadow_slots`).
        let at = PairAt {
            volume: *inner.volume.as_bytes(),
            object: inner.layout.region_object(pl.id),
            a: pl.offset,
            b: pl.offset + block,
            log2: inner.layout.log2_block,
            format: FORMAT_2,
            numbered: false,
        };
        let (header, shadow) = match (pl.shadow, free, &pl.root) {
            (Some(g), free, root) => {
                let (header, state) = self
                    .shadow_slots(pl, g, &at, free, root.as_ref())
                    .inspect_err(|_| self.wake_frontiers())?;
                (header, Some(state))
            }
            (None, None, None) => (self.first_header(pl, &at)?, None),
            (None, _, _) => return Err(corrupt()),
        };
        let is_shadow = shadow.is_some();
        // A shadow region as the open makes it live: its one extent, its
        // state in `ext`. Built before the commit, so nothing fallible
        // follows it.
        let ext = std::sync::OnceLock::new();
        let map = match (pl.kind, shadow) {
            (Kind::Shadow, Some(state)) => {
                let state: Arc<dyn std::any::Any + Send + Sync> = Arc::new(state);
                if ext.set(state).is_err() {
                    return Err(corrupt());
                }
                crate::regionmap::RegionMap::from_extents(&pl.extents, pl.capacity)
            }
            (Kind::Shadow, None) | (_, Some(_)) => return Err(corrupt()),
            (Kind::Slot, None) => crate::regionmap::RegionMap::single(pl.offset + 2 * block, 0)
                .with_room(store_io_format::meta2::max_extents(inner.layout.log2_block) - 1),
            (_, None) => crate::regionmap::RegionMap::from_extents(&pl.extents, pl.data_size)
                .with_room(store_io_format::meta2::max_extents(inner.layout.log2_block) - 1),
        };
        // 5. The commit: the page as it is now (other operations may have
        // written it meanwhile) with the entry added, at the next
        // `meta_seq`.
        let mut meta = lock_meta(&inner.meta);
        let meta_seq = crate::v2::next_meta_seq_of(&meta)?;
        let raw = match pl.kind.public() {
            Some(kind) if !is_shadow => Entry2 {
                seq: pl.seq,
                kind,
                flags: pl.flags,
                compat_flags: 0,
                name: pl.name,
                tag: pl.tag,
                extent_count: pl.extents.len() as u16,
                header_a: pl.offset,
                header_b: pl.offset + block,
                data_size: pl.data_size,
                capacity: pl.capacity,
                span_start: pl.offset,
                span_end: pl.offset + pl.extent,
                footprint_seq: meta_seq,
            }
            .to_raw(),
            Some(_) => return Err(corrupt()),
            None => ShadowEntry {
                seq: pl.seq,
                compat_flags: 0,
                name: pl.name,
                tag: pl.tag,
                header_a: pl.offset,
                header_b: pl.offset + block,
                capacity: pl.capacity,
                span_start: pl.offset,
                span_end: pl.offset + pl.extent,
                footprint_seq: meta_seq,
            }
            .to_raw(),
        };
        let payload = {
            let v2 = meta.v2.as_deref().ok_or_else(corrupt)?;
            let page = v2.pages.get(pl.page).ok_or_else(corrupt)?;
            let ph = page.header.ok_or_else(corrupt)?;
            if page.standing != Standing::Confirmed {
                return Err(not_written(
                    NotWrittenCause::Frozen,
                    ErrorContext::default(),
                ));
            }
            let mut raws = page.entries.clone();
            raws.push(raw);
            let next = PageHeader {
                page_index: pl.page as u32,
                // Past this seq and every one committed meanwhile.
                next_seq: ph.next_seq.max(pl.seq + 1),
                count: raws.len() as u16,
            };
            let mut buf = vec![0u8; PAGE_HEADER_LEN + 96 * raws.len()];
            let n = encode_page(&mut buf, &next, &raws).map_err(|_| meta_err())?;
            buf.truncate(n);
            buf
        };
        {
            let mut q = inner.queues.get(0);
            crate::v2::write_page::<P>(
                &mut q,
                &inner.file,
                &inner.pool,
                &inner.layout,
                inner.volume,
                &inner.policy,
                &inner.domain,
                &mut meta,
                pl.page,
                &payload,
                meta_seq,
                inner.owner_generation,
            )
            .inspect_err(|_| self.wake_frontiers())?;
        }
        // Durable: memory follows, in the same hold of the lock.
        holds.armed = false;
        if let Some(v2) = meta.v2.as_deref_mut() {
            v2.settle(pl.extent);
            v2.usage.push((pl.tag, pl.data_size, pl.extent));
        }
        {
            let mut acct = lock_acct(&inner.acct);
            if holds.from.is_some() {
                // The reservation's bytes, counted reserved until now.
                acct.unreserve(pl.tag, pl.extent);
                acct.add_usage(pl.tag, pl.data_size, pl.extent);
            } else {
                acct.add_usage(pl.tag, pl.data_size, 0);
            }
        }
        let state = Arc::new(LiveRegion {
            id: RegionId::from_raw(pl.id),
            name: pl.name,
            kind: pl.kind,
            generation: pl.generation,
            map,
            header_at: [pl.offset, pl.offset + block],
            header: Mutex::new(header),
            frontier: (pl.kind == Kind::Append).then(|| {
                AppendFrontier::new(
                    0,
                    pl.data_size,
                    u32::from(inner.layout.log2_block),
                    crate::frontier::ring_for(
                        inner.opts.append_window,
                        crate::frontier::ring_reach(pl.capacity, pl.flags),
                        u32::from(inner.layout.log2_block),
                    ),
                )
            }),
            // An append region's position is known from the start (a
            // shadow region has none: as the open makes it).
            positioned: std::sync::atomic::AtomicBool::new(pl.kind != Kind::Shadow),
            force_sync: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            read_only: std::sync::atomic::AtomicBool::new(false),
            superseded: false,
            foreign: false,
            ext,
            gate: Gate::new(),
        });
        // Live before its claim ends and the metadata lock is released:
        // `name_taken2` (under that lock) finds the name one way or the
        // other throughout.
        inner
            .regions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&state));
        if let Some(v2) = meta.v2.as_deref_mut() {
            v2.claims
                .retain(|c| !(c.page == pl.page && c.seq == pl.seq));
        }
        drop(meta);
        Ok(state)
    }

    /// Step 4 of a provisioning (spec §12): the header in slot A,
    /// generation 1, Ready, durable. Returns the pair as written.
    fn first_header(&self, pl: &Placed, at: &PairAt) -> Result<PairRead, Error> {
        let inner = &self.inner;
        let h = RegionHeader2 {
            region_id: pl.id,
            kind: pl.kind.public().ok_or_else(corrupt)?,
            state: RegionState::Ready,
            fill: pl.fill,
            flags: pl.flags,
            compat_flags: 0,
            log2_block: inner.layout.log2_block,
            extent_count: pl.extents.len() as u16,
            region_generation: pl.generation.get(),
            fill_key: pl.fill_key,
            object_len: 0,
        };
        let mut hbuf = vec![0u8; inner.layout.block() as usize];
        let hlen = encode_region_header(&mut hbuf, &h, &pl.extents, &[]).map_err(|_| meta_err())?;
        let blank = PairRead::blank();
        let next = plan_next(&blank, &hbuf[..hlen], inner.owner_generation)?;
        let mut q = inner.queues.get(pl.id as usize);
        durable_slot::<P>(
            &mut q,
            &inner.file,
            &inner.pool,
            at,
            &blank,
            &next,
            &inner.policy,
            &inner.domain,
        )
        .inspect_err(|_| self.wake_frontiers())
    }

    /// Step 4 of a shadow region's provisioning (`docs/FORMAT.md` sections
    /// 19 and 22): its first root (version 1, every directory entry
    /// unwritten, no log position, no caller bytes) in both slots, slot A
    /// at generation 1 flagged a twin, slot B at generation 2 unflagged
    /// (chained to A's header CRC); A written, then B with its barrier,
    /// which makes both durable (D-203 Q16: the page commit comes after,
    /// so their order does not matter). Returns the pair as written and
    /// the region's state as an open would build it (`free`: every page).
    /// A region `copy_store` recreates (`copied`: its source's root used
    /// and the source region) carries that root at its own version in both
    /// slots instead, and its state is the open's own check of it, read
    /// back ([`Self::check_copied`]); `free` is then `None`.
    fn shadow_slots(
        &self,
        pl: &Placed,
        g: Geometry,
        at: &PairAt,
        free: Option<Vec<u64>>,
        copied: Option<&CopiedRoot>,
    ) -> Result<(PairRead, ShadowState), Error> {
        let inner = &self.inner;
        let log2 = inner.layout.log2_block;
        let block = inner.layout.block() as usize;
        let extent = *pl.extents.first().ok_or_else(corrupt)?;
        let fill = match pl.fill {
            FillPattern::Zeros => 0,
            FillPattern::KeyedV1 => 1,
        };
        let dirs = vec![Entry::UNWRITTEN; g.dir_pages() as usize];
        // The root and the header payload carrying it.
        let encoded = |twin: bool| -> Result<(Vec<u8>, Vec<u8>), Error> {
            let root = match copied {
                Some(c) => crate::shadow_accept::reencoded(&c.root, log2, extent.1, None, twin)
                    .ok_or_else(meta_err)?,
                None => {
                    let mut root = vec![0u8; block];
                    let parts = RootParts {
                        version: 1,
                        log_position: None,
                        twin,
                        geometry: g,
                        dirs: &dirs,
                        caller: &[],
                    };
                    let n = encode_root(&parts, log2, &mut root).map_err(|_| meta_err())?;
                    root.truncate(n);
                    root
                }
            };
            let mut payload = vec![0u8; block];
            let h = ShadowHeader {
                region_id: pl.id,
                released: false,
                fill,
                compat_flags: 0,
                region_generation: pl.generation.get(),
                fill_key: pl.fill_key,
                extent,
                root: &root,
            };
            let n = encode_shadow_header(&h, log2, &mut payload).map_err(|_| meta_err())?;
            payload.truncate(n);
            Ok((root, payload))
        };
        let (root_a, payload_a) = encoded(true)?;
        let (root_b, payload_b) = encoded(false)?;
        let crc_of = |w: &crate::slots::Written| match w.status {
            SlotStatus::Valid(info) => Ok(info.header_crc32c),
            _ => Err(meta_err()),
        };
        if let Some(first) = inner.domain.poisoned() {
            return Err(Error::Poisoned { first });
        }
        let mut q = inner.queues.get(pl.id as usize);
        let next = |index, generation, prev_header_crc, payload| NextSlot {
            index,
            generation,
            owner_generation: inner.owner_generation,
            prev_header_crc,
            payload,
            meta_seq: 0,
            compat_flags: 0,
        };
        let wa = slot_write::<P>(
            &mut q,
            &inner.file,
            &inner.pool,
            at,
            &next(SlotIndex::A, 1, 0, &payload_a),
            &inner.policy,
            &inner.domain,
        )?;
        let crc_a = crc_of(&wa)?;
        let (wb, _need) = durable_write::<P>(
            &mut q,
            &inner.file,
            &inner.pool,
            at,
            &next(SlotIndex::B, 2, crc_a, &payload_b),
            &inner.policy,
            &inner.domain,
        )?;
        let crc_b = crc_of(&wb)?;
        let header = PairRead::blank().after(wa).after(wb);
        let state = match (copied, free) {
            (None, Some(free)) => ShadowState::provisioned(
                g,
                extent,
                (pl.offset, pl.offset + pl.extent),
                pl.generation.get(),
                fill,
                pl.fill_key,
                [(crc_a, root_a), (crc_b, root_b)],
                free,
            )
            .ok_or_else(corrupt)?,
            (Some(c), None) => self.check_copied(pl, at, c.version, c.source)?,
            _ => return Err(corrupt()),
        };
        Ok((header, state))
    }

    /// A copied shadow region checked as an open checks it (section 22):
    /// both header slots read back (each failed read retried once), then
    /// the tree the root reaches walked, every tree page's CRC and
    /// structure checked (its data pages are not read: their CRCs travel
    /// in the map pages, checked at each read, D-203 Q12). It must serve
    /// slot B's root at `version` with nothing to report. Returns its state.
    ///
    /// # Errors
    ///
    /// `Corruption(Metadata)` naming `source` when it does not; `Io` for a
    /// read failing other than as damage; `NotWritten(PoolExhausted)` for
    /// the check's bitmaps or buffers. The source region is named, not the
    /// target's: the target is the copy's own temporary store, removed when
    /// the copy fails, so its ids mean nothing to the caller; and the check
    /// cannot tell a tree page that decayed in the source since its open
    /// (the bytes the copy read) from one the target's device spoiled.
    fn check_copied(
        &self,
        pl: &Placed,
        at: &PairAt,
        version: u64,
        source: RegionId,
    ) -> Result<ShadowState, Error> {
        let inner = &self.inner;
        let block = inner.layout.block();
        let (table_end, container_len) = {
            let meta = lock_meta(&inner.meta);
            let v2 = meta.v2.as_deref().ok_or_else(corrupt)?;
            (v2.volume.table_end(), meta.container_len)
        };
        let place = crate::shadow_open::Place {
            view: store_io_format::shadow::EntryView {
                region_id: pl.id,
                headers: [pl.offset, pl.offset + block],
                span: (pl.offset, pl.offset + pl.extent),
                capacity: pl.capacity,
                table_end,
            },
            log2_block: inner.layout.log2_block,
            container_len: container_len.max(pl.offset + pl.extent),
            short: false,
        };
        let mut q = inner.queues.get(pl.id as usize);
        let mut retried = 0;
        let pairs = crate::v2::read_all_both_retried(
            &mut q,
            &inner.file,
            &inner.pool,
            &[*at],
            &mut retried,
        )?;
        let slots = pairs.into_iter().next().ok_or_else(corrupt)?;
        let mut rd = crate::shadow_open::Reader {
            lane: &mut q,
            file: &inner.file,
            pool: &inner.pool,
        };
        let found = crate::shadow_open::check_shadow(&mut rd, &slots, &place, None)?;
        match found {
            crate::shadow_open::ShadowChecked {
                state: Some(state),
                version: Some(v),
                rollback: None,
                foreign: false,
                ..
            } if v == version
                && state
                    .inner
                    .lock()
                    .is_ok_and(|now| now.used == store_io_format::shadow::Side::B) =>
            {
                Ok(state)
            }
            _ => Err(Error::Corruption {
                kind: store_io_core::error::CorruptionKind::Metadata,
                ctx: ErrorContext {
                    region: Some(source),
                    ..ErrorContext::default()
                },
            }),
        }
    }

    /// A region `copy_store_shared` recreates by sharing its source's
    /// blocks (D-198, V7e): placed as [`Self::provision2`] places it, its
    /// data area cloned from `from`'s container ranges `runs` (its source's
    /// data, in order; whole blocks of the file system, as the caller
    /// checked), then committed as a fill's: the header blocks written zero,
    /// any slack its pattern or allocated, all made durable, verified (the
    /// data area but for its sharing), its header written. Each clone call
    /// is at most [`CLONE_PIECE`] (it holds the files' locks while it runs)
    /// and one piece of this store's background call, admitted by its
    /// device group (a clone moves no data, only extent records: it counts
    /// as one piece whatever the call's piece size). `Ok(None)` when
    /// `first` (no clone of the copy has succeeded yet) and the first clone
    /// is refused (no clone, no block sharing, or these two files cannot
    /// share: `is_clone_refused`): nothing was written, every hold given
    /// back, so the caller can fill the region instead.
    ///
    /// # Errors
    ///
    /// As [`Self::provision2`]; `Unsupported { what: Clone }` when a clone
    /// after the first finds no block sharing; `NoSpace` or `Io { op:
    /// Clone }` for a clone that failed (its mapping unknown: the region
    /// is never committed, and the copy fails whole).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn provision2_cloned(
        &self,
        name: &str,
        kind: RegionKind,
        opts: crate::RegionOptions,
        copied: &crate::copy::CopyAttrs,
        from: &P::File,
        runs: &[(u64, u64)],
        first: bool,
    ) -> Result<Option<Arc<LiveRegion>>, Error> {
        let inner = &self.inner;
        let (pl, mut holds) = self.place2(name, kind.into(), opts, None, Some(copied), None)?;
        // The runs are the data area, byte for byte (a backstop: the caller
        // bounds them to the data size).
        if runs.iter().map(|r| r.1).sum::<u64>() != pl.data_size {
            return Err(corrupt());
        }
        let block = inner.layout.block();
        let pace = inner.domain.pace();
        let mut to = pl.offset + 2 * block;
        let mut at_first = first;
        for &(at, len) in runs {
            let mut done = 0u64;
            while done < len {
                let n = (len - done).min(CLONE_PIECE);
                let charge = pace.map(crate::pace::Pace::admit).transpose()?;
                crate::test_hook::step(crate::test_hook::Step::ClonePiece);
                let cloned = inner
                    .platform
                    .clone_range(from, at + done, &inner.file, to, n);
                drop(charge);
                let refused = match cloned {
                    Some(Ok(())) => false,
                    None => true,
                    Some(Err(raw)) if at_first && store_io_core::errno::is_clone_refused(raw) => {
                        true
                    }
                    Some(Err(raw)) if store_io_core::errno::is_clone_unsupported(raw) => true,
                    Some(Err(raw)) => {
                        return Err(space_err(store_io_core::error::Op::Clone, raw, pl.tag));
                    }
                };
                match (refused, at_first) {
                    (false, _) => at_first = false,
                    (true, true) => return Ok(None),
                    (true, false) => {
                        return Err(Error::Unsupported {
                            what: store_io_core::error::Capability::Clone,
                        });
                    }
                }
                done += n;
                to += n;
            }
        }
        self.fill_range(pl.offset, 2 * block, 2 * block, pl.fill, &pl.fill_key, 0)?;
        self.commit2(&pl, &mut holds, 2 * block + pl.data_size, true)
            .map(Some)
    }

    /// A name is taken by a live region, by an unavailable one, by an
    /// entry of a kind this version does not know (spec §9 step 5), or by a
    /// provisioning in flight.
    fn name_taken2(&self, meta: &Meta, name: &RegionName) -> Result<(), Error> {
        let taken = || Error::AlreadyExists {
            what: Named::Region,
        };
        let live = self
            .inner
            .regions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|r| r.name == *name);
        if live
            || meta.unavailable.iter().any(|u| u.name == name.as_str())
            || meta
                .unavailable_shadow
                .iter()
                .any(|u| u.name == name.as_str())
            || meta.v2.as_deref().is_some_and(|v| {
                v.reserved_names.contains(name) || v.claims.iter().any(|c| c.name == *name)
            })
        {
            return Err(taken());
        }
        Ok(())
    }
}

/// The most a clone call of [`Store::provision2_cloned`] shares: 16 MiB
/// (whole blocks of any file system's block up to that).
const CLONE_PIECE: u64 = 16 << 20;

/// What phase 1 of a format-2 provisioning or growth beyond capacity holds
/// until its commit: its marked space, its claim on a name and a table slot,
/// its tag's charge or its reservation's bytes. Dropped armed by a failure
/// before the commit, it gives them all back; the commit disarms it. Once a
/// write was submitted and failed (the store poisoned), or on a panic
/// (which poisons the store), nothing is given back: that commit may have
/// landed, so the space stays held until the store is reopened (a
/// reservation's held bytes then stay counted reserved too). While a
/// reservation-backed provisioning fills, `space()` counts its extent both
/// in `regions` (marked) and in `reserved` (held): `released` is low by
/// that much until the commit. Built after phase 1 releases the metadata
/// lock (its drop takes that lock).
pub(crate) struct Holds<'a, P: Platform>
where
    P::Queue: Send,
{
    pub(crate) store: Store<P>,
    /// The ranges marked allocated.
    pub(crate) ranges: Vec<(u64, u64)>,
    /// A provisioning's claimed table slot `(page, seq)` (its name with it).
    pub(crate) claim: Option<(usize, u32)>,
    pub(crate) tag: u32,
    /// Physical bytes charged to the tag at the mark.
    pub(crate) charged: u64,
    /// The reservation the bytes were held from, and how many.
    pub(crate) from: Option<(&'a mut Reservation<P>, u64)>,
    pub(crate) armed: bool,
}

impl<P: Platform> Drop for Holds<'_, P>
where
    P::Queue: Send,
{
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // A panic may come after a write was submitted (the commit may have
        // landed): fail-stop, keeping every hold, as a failure after
        // submission does.
        if std::thread::panicking() {
            self.store
                .inner
                .domain
                .poison(store_io_core::error::FirstCause {
                    op: None,
                    raw: None,
                });
            return;
        }
        if self.store.inner.domain.poisoned().is_some() {
            return;
        }
        let inner = &self.store.inner;
        let mut meta = lock_meta(&inner.meta);
        let container = meta.container_len;
        if let Some(v2) = meta.v2.as_deref_mut() {
            if let Some((page, seq)) = self.claim {
                v2.claims.retain(|c| !(c.page == page && c.seq == seq));
            }
            v2.unmark(&self.ranges, container);
        }
        drop(meta);
        if self.charged > 0 {
            lock_acct(&inner.acct).remove_usage(self.tag, 0, self.charged);
        }
        if let Some((r, bytes)) = self.from.take() {
            r.unhold(bytes);
        }
    }
}

/// A format-2 provisioning placed, marked and claimed (phase 1), for
/// [`Store::fill_and_commit2`].
struct Placed {
    kind: Kind,
    name: RegionName,
    tag: u32,
    flags: u8,
    id: u64,
    /// Its claimed table slot.
    page: usize,
    seq: u32,
    /// Its header blocks' offset; its data's size and capacity; its whole
    /// footprint's length.
    offset: u64,
    data_size: u64,
    capacity: u64,
    extent: u64,
    extents: Vec<(u64, u64)>,
    /// The whole footprint written (else the slack allocated).
    fill_whole: bool,
    /// Its fill pattern and key, and its region generation (1, or the
    /// source's for a region `copy_store` recreates).
    fill: FillPattern,
    fill_key: [u8; 16],
    generation: Generation,
    /// A shadow region's geometry (`kind` is then `Kind::Shadow`).
    shadow: Option<Geometry>,
    /// A shadow region `copy_store` recreates: its source's root used.
    root: Option<CopiedRoot>,
}

/// A shadow region's root used, as `copy_store` recreates the region.
struct CopiedRoot {
    /// Its encoding.
    root: Vec<u8>,
    /// Its version, which the copied region must serve.
    version: u64,
    /// The source region, named if the copied tree does not check.
    source: RegionId,
}

/// A format-2 region placed (phase 1) whose data area is given to it in
/// order, from its first byte (D-170). An import's region: each piece
/// filled in place in its buffer (one copy), written once full, admitted
/// and completed before the call that filled it returns (the progress
/// rule, R5.4: nothing is in flight between calls). A [`StoreSink`]'s
/// region: written by the sink's own writes, every one completed before
/// [`Self::finish_written`]. At the finish the rest of the data area and
/// any slack its pattern, then made durable, verified, its header written
/// and committed, as any provisioning. Dropped before that, every hold is
/// given back (`Holds`).
///
/// [`StoreSink`]: crate::StoreSink
pub(crate) struct Pushed<P: Platform>
where
    P::Queue: Send,
{
    pl: Placed,
    holds: Holds<'static, P>,
    /// The bytes from its header blocks on written.
    at: u64,
    /// The piece being filled: its buffer, its length, the bytes in it.
    piece: Option<(IoBuf, u64, usize)>,
}

impl<P: Platform> Store<P>
where
    P::Queue: Send,
{
    /// A format-2 region recreated with `copied`'s attributes, its data
    /// area to be given in order ([`Pushed`]). Refusals as
    /// [`Self::provision2`]'s, before any I/O.
    pub(crate) fn push_region(
        &self,
        name: &str,
        kind: RegionKind,
        opts: crate::RegionOptions,
        copied: &crate::copy::CopyAttrs,
    ) -> Result<Pushed<P>, Error> {
        let (pl, holds) = self.place2(name, kind.into(), opts, None, Some(copied), None)?;
        Ok(Pushed {
            pl,
            holds,
            at: 0,
            piece: None,
        })
    }
}

impl<P: Platform> Pushed<P>
where
    P::Queue: Send,
{
    /// Room for the data area's next bytes: the rest of the piece being
    /// filled, a new one taken when there is none (its share of the header
    /// blocks zeroed first, a piece of them alone written at once). Empty
    /// once the data area is whole.
    pub(crate) fn room(&mut self) -> Result<&mut [u8], Error> {
        let block = self.holds.store.inner.layout.block();
        let head = 2 * block + self.pl.data_size;
        loop {
            if self.piece.is_none() {
                if self.at >= head {
                    return Ok(&mut []);
                }
                let (mut buf, len) = self.holds.store.fill_piece(head - self.at)?;
                let z = (2 * block).saturating_sub(self.at).min(len) as usize;
                buf.as_mut_slice()[..z].fill(0);
                self.piece = Some((buf, len, z));
            }
            match &self.piece {
                Some((_, len, n)) if (*n as u64) < *len => break,
                _ => self.write_piece()?,
            }
        }
        match self.piece.as_mut() {
            Some((buf, _, n)) => Ok(&mut buf.as_mut_slice()[*n..]),
            None => Ok(&mut []),
        }
    }

    /// `n` bytes of the [`Self::room`] last given were filled: the piece is
    /// written once full.
    pub(crate) fn filled(&mut self, n: usize) -> Result<(), Error> {
        let Some((_, len, at)) = self.piece.as_mut() else {
            return Err(corrupt());
        };
        let to = at.checked_add(n).filter(|&t| t as u64 <= *len);
        let Some(to) = to else {
            return Err(corrupt());
        };
        *at = to;
        if to as u64 == *len {
            self.write_piece()?;
        }
        Ok(())
    }

    /// Writes the piece being filled, its unfilled rest the region's
    /// pattern (the data area past the bytes given), each write admitted
    /// first: an admission that ends without one is
    /// `NotWritten(Interrupted)` (R5.4: another part's failure, or pieces of
    /// the call this thread holds that no collector can collect). Sized when
    /// it was taken, a piece larger than the fill's piece now (commits began
    /// while it filled: D-156) goes out as pieces of that size, each whole
    /// blocks and admitted on its own, never holding two of the pool's
    /// buffers; the written length moves past each write done.
    fn write_piece(&mut self) -> Result<(), Error> {
        let store = &self.holds.store;
        let block = store.inner.layout.block();
        let Some((mut buf, len, n)) = self.piece.take() else {
            return Ok(());
        };
        if (n as u64) < len {
            let index = (self.at + n as u64).saturating_sub(2 * block);
            let rest = &mut buf.as_mut_slice()[n..];
            crate::provision::pattern_at(self.pl.fill, &self.pl.fill_key, index, rest);
        }
        let now = store.fill_piece_len();
        if len <= now {
            store.write_fill_piece(self.pl.offset + self.at, buf, len)?;
            self.at += len;
            return Ok(());
        }
        // Never two of the pool's buffers at once: the rest copied out,
        // the buffer written shortened to the first part, each later part
        // in a buffer taken once the one before it was given back.
        let rest = buf.as_slice()[now as usize..len as usize].to_vec();
        if !buf.set_len(now as usize) {
            return Err(crate::store::corrupt());
        }
        store.write_fill_piece(self.pl.offset + self.at, buf, now)?;
        self.at += now;
        let mut done = 0usize;
        while done < rest.len() {
            let part = (now as usize).min(rest.len() - done);
            let mut b = store.fill_buf(part as u64)?;
            b.as_mut_slice().copy_from_slice(&rest[done..done + part]);
            store.write_fill_piece(self.pl.offset + self.at, b, part as u64)?;
            self.at += part as u64;
            done += part;
        }
        Ok(())
    }

    /// Its data size as placed (a slot's: 0).
    pub(crate) fn data_size(&self) -> u64 {
        self.pl.data_size
    }

    /// Its header blocks' offset in the container (its data area starts
    /// two blocks past it), for writes made by someone else
    /// ([`Self::finish_written`]).
    pub(crate) fn base(&self) -> u64 {
        self.pl.offset
    }

    /// Its fill pattern and key.
    pub(crate) fn pattern(&self) -> (FillPattern, [u8; 16]) {
        (self.pl.fill, self.pl.fill_key)
    }

    /// As [`Self::finish`], its first `written` bytes from its header
    /// blocks on written by someone else (a [`StoreSink`]'s writes, every
    /// one of them done): whole blocks, within its header blocks and data
    /// area, and nothing given here.
    ///
    /// [`StoreSink`]: crate::StoreSink
    pub(crate) fn finish_written(&mut self, written: u64) -> Result<Arc<LiveRegion>, Error> {
        let block = self.holds.store.inner.layout.block();
        if self.piece.is_some()
            || self.at != 0
            || written % block != 0
            || written > 2 * block + self.pl.data_size
        {
            return Err(corrupt());
        }
        self.at = written;
        self.finish()
    }

    /// The data area's rest (past the bytes given) and any slack its
    /// pattern, then made durable, verified, its header written and
    /// committed: the region live.
    pub(crate) fn finish(&mut self) -> Result<Arc<LiveRegion>, Error> {
        self.write_piece()?;
        let store = self.holds.store.clone();
        store.commit2(&self.pl, &mut self.holds, self.at, false)
    }
}
