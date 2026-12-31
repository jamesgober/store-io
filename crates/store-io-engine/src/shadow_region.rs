//! Shadow regions' handles, read side (`docs/FORMAT.md` section 22; D-202,
//! D-203; V10b3): [`ShadowRegion`], looked up by
//! [`Store::shadow_region`], and [`ShadowSnapshot`], one version's pages held
//! and read.
//!
//! A layer-2 module: it reads the region's [`ShadowState`] (layer 1) and
//! the store's raw reads.
//!
//! Reading a page walks the snapshot's root: its directory entry, then
//! that directory page's entry, then that map page's entry, then the data
//! page. Each tree page is read whole and checked (`decode_tree_page`: its
//! CRC-32C against the entry naming it first), and the data page's CRC-32C
//! against its map entry: a mismatch is `Corruption(Metadata)`, never the
//! bytes. An entry of version 0 on the way reads as zeros. Checked tree
//! pages are kept in the region's small cache ([`TreeCache`]), keyed by
//! physical page, version and CRC, so a physical page a later commit
//! reuses never serves its old bytes.
//!
//! Every error's range is in logical bytes, `page * page_size`: the
//! logical pages the failure leaves unread (all those a damaged tree page
//! names).

use std::sync::{Arc, PoisonError};

use store_io_core::error::{
    ByteRange, CorruptionKind, Error, ErrorContext, Named, NotWrittenCause,
};
use store_io_core::id::{Generation, RegionId};
use store_io_format::crc32c::crc32c;
use store_io_format::meta::RegionKind;
use store_io_format::shadow::{Entry, Geometry, Level, TreePage, decode_root, decode_tree_page};
use store_io_platform::Platform;

use crate::ShadowOptions;
use crate::io::{ctx, not_written};
use crate::lifecycle::retired_error;
use crate::open2::rollback_of;
use crate::report::ShadowRollback;
use crate::shadow_state::{self, CacheKey, ShadowState};
use crate::store::{LiveRegion, Store};

impl<P: Platform> Store<P>
where
    P::Queue: Send,
{
    /// Looks up a shadow region (`docs/FORMAT.md` section 22).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if no ready shadow region has that name;
    /// `Corruption` naming the region if the table names it but the open
    /// could not use it ([`Store::unavailable_regions`]); a page,
    /// append or slot region of that name is not found here.
    pub fn shadow_region(&self, name: &str) -> Result<ShadowRegion<P>, Error> {
        let state = self.find(name, RegionKind::Shadow, Named::Region)?;
        let Some(geometry) = shadow_state::of(&state).map(|s| s.geometry) else {
            return Err(corrupt(&state, None));
        };
        Ok(ShadowRegion {
            store: self.clone(),
            state,
            geometry,
        })
    }

    /// Provisions a shadow region of `pages` logical pages of the store's
    /// block size, with the default reserve ([`ShadowOptions`]).
    ///
    /// # Errors
    ///
    /// As [`Self::provision_shadow_region_with`].
    pub fn provision_shadow_region(
        &self,
        name: &str,
        pages: u32,
    ) -> Result<ShadowRegion<P>, Error> {
        self.provision_shadow_region_with(name, ShadowOptions::new(pages))
    }

    /// Provisions a shadow region as `opts` say (`docs/FORMAT.md` section
    /// 22): one extent of N physical pages, written whole with the store's
    /// fill pattern, made durable and verified; then both header slots
    /// with its first root (version 1, every page unwritten, reading as
    /// zeros); then the table entry, its commit. A crash before the commit
    /// leaves no region; after it, the whole region.
    ///
    /// # Errors
    ///
    /// `NotWritten(ReadOnly)` on a read-only store; `Poisoned`;
    /// `Unsupported(FormatVersion)` in container format 1;
    /// `NotWritten(InvalidOptions)` or `NotWritten(TooLarge)` for options
    /// the format refuses ([`ShadowOptions`]); `NotWritten(InvalidName)`;
    /// [`Error::AlreadyExists`] for a name any region (or an unavailable
    /// one) holds; `NoSpace`; `NotWritten(Frozen)` when the table page
    /// that would hold its entry is not confirmed;
    /// `NotWritten(PoolExhausted)` when the free page bitmap cannot be had;
    /// or a platform error.
    pub fn provision_shadow_region_with(
        &self,
        name: &str,
        opts: ShadowOptions,
    ) -> Result<ShadowRegion<P>, Error> {
        let _timed = self
            .inner
            .observer
            .span(store_io_core::observe::Stage::Provision);
        if self.inner.read_only {
            return Err(not_written(
                NotWrittenCause::ReadOnly,
                ErrorContext::default(),
            ));
        }
        if let Some(first) = self.inner.domain.poisoned() {
            return Err(Error::Poisoned { first });
        }
        if self.inner.layout.format != store_io_format::slot::FORMAT_2 {
            return Err(Error::unsupported(
                store_io_core::error::Capability::FormatVersion,
            ));
        }
        // A page is one device write of the blocking layers (their largest,
        // `chunk`: `max_io`), never pieced (D-203 Q8).
        let geometry = opts.geometry(self.inner.layout.log2_block, self.chunk())?;
        let state = self.provision2_shadow(name, geometry)?;
        Ok(ShadowRegion {
            store: self.clone(),
            state,
            geometry,
        })
    }
}

/// A region of logical pages changed only by transactions, each commit a
/// new root (`docs/FORMAT.md` section 22). Readers take a [`ShadowSnapshot`].
pub struct ShadowRegion<P: Platform> {
    pub(crate) store: Store<P>,
    pub(crate) state: Arc<LiveRegion>,
    pub(crate) geometry: Geometry,
}

impl<P: Platform> Clone for ShadowRegion<P> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            state: Arc::clone(&self.state),
            geometry: self.geometry,
        }
    }
}

impl<P: Platform> std::fmt::Debug for ShadowRegion<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShadowRegion")
            .field("name", &self.state.name.as_str())
            .field("id", &self.state.id)
            .finish_non_exhaustive()
    }
}

impl<P: Platform> ShadowRegion<P>
where
    P::Queue: Send,
{
    pub(crate) fn shadow(&self) -> Result<&ShadowState, Error> {
        shadow_state::of(&self.state).ok_or_else(|| corrupt(&self.state, None))
    }

    /// The region's name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.state.name.as_str()
    }

    /// The region's id, as positions, receipts and errors name it.
    #[must_use]
    pub fn id(&self) -> RegionId {
        self.state.id
    }

    /// The region's generation.
    #[must_use]
    pub fn generation(&self) -> Generation {
        self.state.generation
    }

    /// Its logical pages.
    #[must_use]
    pub fn pages(&self) -> u32 {
        self.geometry.pages()
    }

    /// The bytes of each page.
    #[must_use]
    pub fn page_size(&self) -> usize {
        self.geometry.page_size()
    }

    /// Its physical pages (N): data, map and directory pages of the
    /// versions kept, and free ones.
    #[must_use]
    pub fn physical(&self) -> u32 {
        self.geometry.physical()
    }

    /// The version of the root used: the last commit, or the root a
    /// rollback serves.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.with_inner(|i| i.version_used()).unwrap_or(0)
    }

    /// The rollback the open reported and no accept has cleared yet:
    /// while there is one the region refuses commits, and reads serve the
    /// root used.
    #[must_use]
    pub fn rollback(&self) -> Option<ShadowRollback> {
        self.with_inner(|i| {
            let r = i.rollback?;
            Some(rollback_of(
                self.state.name.as_str(),
                self.state.id.get(),
                i.version_used(),
                r,
            ))
        })
        .flatten()
    }

    /// Whether the region refuses writes for a reason of its own: its
    /// table page is not confirmed, it is possibly superseded, or a header
    /// slot shows a `ro_compat_flags` bit this version does not know. (A
    /// store opened read-only, or poisoned, refuses them too.)
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        // A slot with an unknown bit sets the flag for good (`foreign`).
        self.state.is_read_only()
    }

    /// The oldest version a live snapshot holds, if any: the pages it
    /// reaches are not reused while it lives. An open transaction's own
    /// read of its base is not counted.
    #[must_use]
    pub fn oldest_snapshot(&self) -> Option<u64> {
        self.with_inner(|i| i.oldest_snapshot()).flatten()
    }

    /// Physical pages free now.
    #[must_use]
    pub fn free_pages(&self) -> u32 {
        self.with_inner(|i| i.free_count()).unwrap_or(0)
    }

    fn with_inner<T>(&self, f: impl FnOnce(&shadow_state::Inner) -> T) -> Option<T> {
        let s = shadow_state::of(&self.state)?;
        let inner = s.inner.lock().unwrap_or_else(PoisonError::into_inner);
        Some(f(&inner))
    }

    /// Holds the root used's version and returns it for reading: its pages
    /// are not reused until the snapshot drops. Allowed while a rollback
    /// is reported (the reads serve the root used, D-203 Q9) and on a
    /// read-only region or store.
    ///
    /// # Errors
    ///
    /// `NotWritten(NotReady)` once the region is released;
    /// `Corruption(Metadata)` if the root held in memory no longer decodes
    /// or names fewer directory entries than its geometry (never, for
    /// state the open or a write built).
    pub fn snapshot(&self) -> Result<ShadowSnapshot<P>, Error> {
        self.snapshot_with(|_| Ok(())).map(|(snap, ())| snap)
    }

    /// [`Self::snapshot`], running `check` under the state's lock once the
    /// root used is decoded and before its version is held: its error ends
    /// the call with nothing held (a transaction's `begin` claims the
    /// region in it, so its base is the root used when it was claimed).
    pub(crate) fn snapshot_with<T>(
        &self,
        check: impl FnOnce(&mut shadow_state::Inner) -> Result<T, Error>,
    ) -> Result<(ShadowSnapshot<P>, T), Error> {
        let _pass = self
            .state
            .gate
            .enter()
            .map_err(|why| retired_error(why, &self.state))?;
        let shadow = self.shadow()?;
        let log2_block = log2(self.store.block());
        let mut inner = shadow.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes = inner.root_used().to_vec();
        let root = decode_root(&bytes, log2_block, shadow.extent.1)
            .map_err(|_| corrupt(&self.state, None))?;
        let geometry = root.geometry();
        let dirs = (0..geometry.dir_pages())
            .map(|d| root.dir(d).ok_or_else(|| corrupt(&self.state, None)))
            .collect::<Result<Vec<Entry>, Error>>()?;
        let checked = check(&mut inner)?;
        // The hold first: a snapshot that exists always holds its version,
        // so its drop never lets go of a hold it did not take.
        inner.hold(root.version());
        drop(inner);
        let snap = ShadowSnapshot {
            store: self.store.clone(),
            state: Arc::clone(&self.state),
            version: root.version(),
            log_position: root.log_position(),
            caller: root.caller().to_vec(),
            dirs,
            geometry,
        };
        Ok((snap, checked))
    }
}

/// One version of a shadow region, held for reading: the pages it reaches
/// are not reused while it lives ([`ShadowRegion::oldest_snapshot`]).
/// Dropping it lets them go.
pub struct ShadowSnapshot<P: Platform> {
    pub(crate) store: Store<P>,
    pub(crate) state: Arc<LiveRegion>,
    version: u64,
    log_position: Option<u64>,
    caller: Vec<u8>,
    /// The root's directory entries, D of them.
    pub(crate) dirs: Vec<Entry>,
    geometry: Geometry,
}

impl<P: Platform> std::fmt::Debug for ShadowSnapshot<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShadowSnapshot")
            .field("region", &self.state.name.as_str())
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl<P: Platform> Drop for ShadowSnapshot<P> {
    fn drop(&mut self) {
        if let Some(s) = shadow_state::of(&self.state) {
            let mut inner = s.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.unhold(self.version);
            let _freed = inner.release_retired();
        }
    }
}

impl<P: Platform> ShadowSnapshot<P>
where
    P::Queue: Send,
{
    /// The version held.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version
    }

    /// The caller's root bytes of this version's commit.
    #[must_use]
    pub fn root(&self) -> &[u8] {
        &self.caller
    }

    /// The caller's log position of this version's commit, if it gave one.
    #[must_use]
    pub fn log_position(&self) -> Option<u64> {
        self.log_position
    }

    /// Reads logical page `page` into `out`, exactly one page long. A page
    /// never written reads as zeros.
    ///
    /// # Errors
    ///
    /// - `NotWritten(OutOfBounds)` past the last page,
    ///   `NotWritten(InvalidOptions)` when `out` is not one page,
    ///   `NotWritten(NotReady)` once the region is released;
    /// - `Corruption(Metadata)` when a tree page or the data page fails its
    ///   checks (or the snapshot's root names fewer directory entries than
    ///   its geometry: never), `Corruption(MediaError)` when the device
    ///   cannot read one or reads it short;
    /// - `NotWritten(PoolExhausted)` when no buffer can be had for a tree
    ///   page, `NotWritten(QueueFull)` or `NotWritten(Interrupted)` from
    ///   the read itself;
    /// - `Io` for any other read failure.
    ///
    /// Each error from the walk carries the logical range it leaves unread
    /// (`page * page_size` bytes on; all the pages a tree page names when
    /// that page is the one that failed); the refusal of a released region,
    /// and the snapshot's root naming too few directory entries, name only
    /// the region. On any error
    /// after the checks of the arguments, `out` is zeroed: bytes that
    /// failed their check are never returned.
    pub fn read(&self, page: u32, out: &mut [u8]) -> Result<(), Error> {
        let g = self.geometry;
        let ps = g.page_size();
        let Some((d, k, j)) = g.locate(page) else {
            return Err(not_written(NotWrittenCause::OutOfBounds, ctx(&self.state)));
        };
        if out.len() != ps {
            return Err(not_written(
                NotWrittenCause::InvalidOptions,
                ctx(&self.state),
            ));
        }
        let _pass = match self.state.gate.enter() {
            Ok(pass) => pass,
            Err(why) => {
                out.fill(0);
                return Err(retired_error(why, &self.state));
            }
        };
        let got = self.walk(d, k, j, page, out);
        if got.is_err() {
            out.fill(0);
        }
        got
    }

    fn walk(&self, d: u32, k: u32, j: u32, page: u32, out: &mut [u8]) -> Result<(), Error> {
        let g = self.geometry;
        let e = g.per_page();
        // `locate` gives `d < D`, and the snapshot holds D entries.
        let dir = self
            .dirs
            .get(d as usize)
            .copied()
            .ok_or_else(|| corrupt(&self.state, None))?;
        if !dir.written() {
            out.fill(0);
            return Ok(());
        }
        let dir_span = self.span(
            u64::from(d) * u64::from(e) * u64::from(e),
            u64::from(e) * u64::from(e),
        );
        let map = self.tree_entry(Level::Directory, d, dir, k, dir_span)?;
        if !map.written() {
            out.fill(0);
            return Ok(());
        }
        let m = d * e + k;
        let map_span = self.span(u64::from(m) * u64::from(e), u64::from(e));
        let data = self.tree_entry(Level::Map, m, map, j, map_span)?;
        if !data.written() {
            out.fill(0);
            return Ok(());
        }
        let page_span = self.span(u64::from(page), 1);
        self.read_physical(data.physical, out, page_span.clone())?;
        if crc32c(out) != data.crc32c {
            return Err(Error::Corruption {
                kind: CorruptionKind::Metadata,
                ctx: page_span,
            });
        }
        Ok(())
    }

    /// Calls `f` with the entry naming each data page this version holds,
    /// every tree page read and checked on the way. The data pages are not
    /// read.
    ///
    /// # Errors
    ///
    /// Those of [`Self::read`] for a tree page.
    pub(crate) fn each_data_page(&self, mut f: impl FnMut(Entry)) -> Result<(), Error> {
        let _pass = self
            .state
            .gate
            .enter()
            .map_err(|why| retired_error(why, &self.state))?;
        let e = self.geometry.per_page();
        for (d, dir) in (0u32..).zip(&self.dirs) {
            if !dir.written() {
                continue;
            }
            let maps_at = u64::from(d) * u64::from(e);
            let span = self.span(maps_at * u64::from(e), u64::from(e) * u64::from(e));
            for (k, map) in (0u32..).zip(self.tree_entries(Level::Directory, d, *dir, span)?) {
                if !map.written() {
                    continue;
                }
                let m = d * e + k;
                let span = self.span(u64::from(m) * u64::from(e), u64::from(e));
                self.tree_entries(Level::Map, m, map, span)?
                    .into_iter()
                    .filter(Entry::written)
                    .for_each(&mut f);
            }
        }
        Ok(())
    }

    /// The context naming logical pages `[first, first + count)` (cut at
    /// the last page), in bytes.
    pub(crate) fn span(&self, first: u64, count: u64) -> ErrorContext {
        let ps = self.geometry.page_size() as u64;
        let end = first
            .saturating_add(count)
            .min(u64::from(self.geometry.pages()));
        ErrorContext::new(
            Some(self.state.id),
            Some(ByteRange {
                start: first.saturating_mul(ps),
                end: end.saturating_mul(ps),
            }),
        )
    }

    /// Entry `at` of tree page `index` of `level`, named by `named`.
    fn tree_entry(
        &self,
        level: Level,
        index: u32,
        named: Entry,
        at: u32,
        span: ErrorContext,
    ) -> Result<Entry, Error> {
        self.with_tree_page(level, index, named, span, |page| page.entry(at))
    }

    /// Every entry of tree page `index` of `level`, named by `named` (a
    /// commit patches them), checked whole.
    pub(crate) fn tree_entries(
        &self,
        level: Level,
        index: u32,
        named: Entry,
        span: ErrorContext,
    ) -> Result<Vec<Entry>, Error> {
        self.with_tree_page(level, index, named, span, |page| {
            (0..page.count()).map(|j| page.entry(j)).collect()
        })
    }

    /// `f` on tree page `index` of `level`, named by `named`: the page
    /// from the cache, or read and checked and then kept. `f`'s `None` is
    /// `Corruption(Metadata)` over `span`, as a page failing its checks.
    fn with_tree_page<T>(
        &self,
        level: Level,
        index: u32,
        named: Entry,
        span: ErrorContext,
        f: impl FnOnce(&TreePage<'_>) -> Option<T>,
    ) -> Result<T, Error> {
        let shadow = shadow_state::of(&self.state).ok_or_else(|| corrupt(&self.state, None))?;
        let key = CacheKey {
            physical: named.physical,
            version: named.version,
            crc32c: named.crc32c,
        };
        let bad = Error::Corruption {
            kind: CorruptionKind::Metadata,
            ctx: span.clone(),
        };
        let cached = shadow
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key);
        if let Some(bytes) = cached {
            // Checked again on every hit: the cache saves only the read.
            let page = decode_tree_page(&bytes, level, index, named, &self.geometry)
                .map_err(|_| bad.clone())?;
            return f(&page).ok_or(bad);
        }
        // A page may be 16 MiB: its buffer is reserved, never assumed.
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(self.geometry.page_size())
            .map_err(|_| not_written(NotWrittenCause::PoolExhausted, span.clone()))?;
        buf.resize(self.geometry.page_size(), 0);
        self.read_physical(named.physical, &mut buf, span)?;
        let got = {
            let page = decode_tree_page(&buf, level, index, named, &self.geometry)
                .map_err(|_| bad.clone())?;
            f(&page).ok_or(bad)?
        };
        // Kept only once checked, and only by a cache that keeps pages
        // this size; the copy made before its lock is taken.
        let keeps = shadow
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keeps();
        if keeps {
            let bytes = Arc::<[u8]>::from(buf);
            shadow
                .cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .put(key, bytes);
        }
        Ok(got)
    }

    /// Reads physical page `x` whole into `out`; a media error or a short
    /// read is reported over `span`.
    pub(crate) fn read_physical(
        &self,
        x: u32,
        out: &mut [u8],
        span: ErrorContext,
    ) -> Result<(), Error> {
        // `x` is below N: every entry on the way was checked against N
        // (`decode_root`, `decode_tree_page`).
        let ps = out.len() as u64;
        match self.store.read_at(&self.state, u64::from(x) * ps, out) {
            Ok(n) if n == out.len() => Ok(()),
            Ok(_) => Err(Error::Corruption {
                kind: CorruptionKind::MediaError,
                ctx: span,
            }),
            Err(e) => Err(spanned(e, span)),
        }
    }
}

/// `e` with its context replaced by `span` (the logical pages a failed
/// physical read leaves unread), for every error that carries one.
fn spanned(e: Error, span: ErrorContext) -> Error {
    match e {
        Error::NotWritten { cause, .. } => Error::NotWritten { cause, ctx: span },
        Error::DurabilityUnknown { op, raw, ctx } => Error::DurabilityUnknown {
            op,
            raw,
            ctx: span.with_reason(ctx.reason()),
        },
        Error::NoSpace { tag, .. } => Error::NoSpace { tag, ctx: span },
        Error::Corruption { kind, .. } => Error::Corruption { kind, ctx: span },
        Error::Io { op, raw, .. } => Error::Io { op, raw, ctx: span },
        other => other,
    }
}

/// `Corruption(Metadata)` naming the region (and a range, if any).
fn corrupt(r: &LiveRegion, range: Option<ByteRange>) -> Error {
    Error::Corruption {
        kind: CorruptionKind::Metadata,
        ctx: ErrorContext::new(Some(r.id), range),
    }
}

/// `log2` of a block size (a power of two).
fn log2(block: u64) -> u8 {
    block.trailing_zeros() as u8
}
