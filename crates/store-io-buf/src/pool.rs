//! The buffer pool: fixed size classes carved out of one arena, each with a
//! lock-free free list. Taking a buffer never allocates and never blocks.

use core::fmt;
use core::ptr::NonNull;
use std::sync::Arc;

use crate::Registrar;
use crate::arena::{Arena, ArenaError, NodeBinding, Protection};
use crate::slots::Slots;
use crate::stack::IndexStack;
use crate::sync::{AtomicU32, Ordering};
use crate::wipe::wipe;

/// One size class: `count` buffers of `size` bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassSpec {
    /// Buffer size in bytes (a power of two, at least the pool alignment).
    pub size: usize,
    /// Number of buffers (1 to [`IndexStack::MAX_CAPACITY`], 16,777,215).
    pub count: u32,
}

/// The smallest buffer class put on huge pages where they are taken
/// ([`Arena::advise_huge`], D-193): bulk transfers.
pub(crate) const BULK: usize = 64 << 10;

/// Pool configuration. Every field is an explicit choice reported by the
/// owning store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolConfig {
    /// Alignment of every buffer (a power of two; the direct-I/O memory
    /// alignment, at least the page size in practice).
    pub align: usize,
    /// Size classes, any order.
    pub classes: Vec<ClassSpec>,
    /// Wipe buffers when they return to the pool, and lock the arena in RAM
    /// and out of core dumps where the OS allows it.
    pub sensitive: bool,
}

impl PoolConfig {
    /// Power-of-two classes from `min` to `max` bytes inclusive, `count`
    /// buffers each.
    #[must_use]
    pub fn uniform(align: usize, min: usize, max: usize, count: u32) -> Self {
        let mut classes = Vec::new();
        let mut size = min.max(align).next_power_of_two();
        while size <= max {
            classes.push(ClassSpec { size, count });
            size = match size.checked_mul(2) {
                Some(s) => s,
                None => break,
            };
        }
        Self {
            align,
            classes,
            sensitive: false,
        }
    }
}

/// Where a pool's memory goes, and who is told of it (PLANNING R5.11,
/// R5.12). The default places nothing and tells no one, as
/// [`BufPool::new`] does.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct Placement {
    /// The NUMA node the arena is placed on before anything touches it
    /// (`None`: none asked).
    pub node: Option<u16>,
    /// Told of every arena the pool maps (its own and its [`Slots`]'),
    /// once each, and again before each is unmapped.
    pub registrar: Option<Arc<dyn Registrar>>,
}

impl Placement {
    /// Places the arena on NUMA node `node`.
    #[must_use]
    pub fn on_node(mut self, node: u16) -> Self {
        self.node = Some(node);
        self
    }

    /// Tells `registrar` of every arena the pool maps.
    #[must_use]
    pub fn with_registrar(mut self, registrar: Arc<dyn Registrar>) -> Self {
        self.registrar = Some(registrar);
        self
    }
}

impl fmt::Debug for Placement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Placement")
            .field("node", &self.node)
            .field("registrar", &self.registrar.is_some())
            .finish()
    }
}

/// Why a pool could not be created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolError {
    /// The configuration is invalid (alignment or a class size is not a
    /// power of two, a class is smaller than the alignment, a count is zero
    /// or above [`IndexStack::MAX_CAPACITY`], or the total size overflows).
    Config(&'static str),
    /// Mapping the arena failed.
    Arena(ArenaError),
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(why) => write!(f, "invalid buffer pool configuration: {why}"),
            Self::Arena(e) => write!(f, "mapping the buffer arena failed (OS error {})", e.code),
        }
    }
}

impl std::error::Error for PoolError {}

/// No buffer of the requested size (or larger) is free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exhausted;

struct Class {
    size: usize,
    base: usize,
    count: u32,
    /// Free buffers, most recently returned first (warm in the caches).
    free: IndexStack,
    /// Buffers of this class background work holds ([`BufPool::take_capped`]).
    background: Holdings,
}

/// A count of held units that never passes a cap (background buffers of
/// one class): a unit is reserved by compare-and-swap before anything is
/// taken, so concurrent takers never overshoot and a taker below the cap is
/// never refused spuriously.
pub(crate) struct Holdings {
    held: AtomicU32,
}

impl Holdings {
    pub(crate) fn new() -> Self {
        Self {
            held: AtomicU32::new(0),
        }
    }

    /// Reserves one unit if fewer than `cap` are held.
    pub(crate) fn try_hold(&self, cap: u32) -> bool {
        let mut held = self.held.load(Ordering::Relaxed);
        loop {
            if held >= cap {
                return false;
            }
            // Acquire on success: pairs with a release's Release, so a taker
            // that takes a unit a drop gave back also sees the buffer the drop
            // pushed before it.
            match self.held.compare_exchange_weak(
                held,
                held + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(now) => {
                    held = now;
                    crate::sync::spin();
                }
            }
        }
    }

    /// Returns one unit reserved by [`Self::try_hold`].
    pub(crate) fn release(&self) {
        let _was = self.held.fetch_sub(1, Ordering::Release);
    }

    /// The units held now.
    pub(crate) fn held(&self) -> u32 {
        self.held.load(Ordering::Relaxed)
    }
}

struct Inner {
    arena: Arena,
    offset: usize,
    align: usize,
    classes: Box<[Class]>,
    sensitive: bool,
    protection: Protection,
    /// Where the pool's arenas go, and who is told of them: its slots'
    /// too.
    placement: Placement,
}

// Unwind safety for the pool and everything holding it (`BufPool`,
// `IoBuf`, `Slots`), as in 0.6.2: the placement's registrar is the only
// field without it, and holding it changes no pool state (see `Arena`'s
// impls for why a panicking registrar leaves nothing half-changed).
impl std::panic::UnwindSafe for Inner {}
impl std::panic::RefUnwindSafe for Inner {}
impl std::panic::UnwindSafe for Placement {}
impl std::panic::RefUnwindSafe for Placement {}

/// A pool of aligned I/O buffers. Cheap to clone (shared).
#[derive(Clone)]
pub struct BufPool {
    inner: Arc<Inner>,
}

impl fmt::Debug for BufPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufPool")
            .field(
                "classes",
                &self
                    .inner
                    .classes
                    .iter()
                    .map(|c| (c.size, c.count))
                    .collect::<Vec<_>>(),
            )
            .field("sensitive", &self.inner.sensitive)
            .finish()
    }
}

impl BufPool {
    /// Creates a pool, mapping one arena for every buffer up front.
    ///
    /// # Errors
    ///
    /// [`PoolError`] for an invalid configuration or a failed mapping.
    pub fn new(cfg: &PoolConfig) -> Result<Self, PoolError> {
        Self::with_placement(cfg, &Placement::default())
    }

    /// As [`Self::new`], the arena placed on `placement`'s NUMA node
    /// before anything touches it, and `placement`'s registrar told of it
    /// once it is placed and protected, before any buffer is handed out
    /// (and again before it is unmapped, when the pool's last handle
    /// drops). A placement that fails is reported by [`Self::binding`],
    /// never an error.
    ///
    /// # Errors
    ///
    /// [`PoolError`] for an invalid configuration or a failed mapping
    /// (checked before anything is mapped, so the registrar is never told
    /// of a pool that fails).
    pub fn with_placement(cfg: &PoolConfig, placement: &Placement) -> Result<Self, PoolError> {
        if cfg.align == 0 || !cfg.align.is_power_of_two() {
            return Err(PoolError::Config("alignment must be a power of two"));
        }
        // A buffer records its class in 16 bits: a class past that would be
        // recorded as another, and its buffer returned to the wrong free
        // list, handing a held slot out twice. Checked first, so a refused
        // configuration costs nothing.
        if cfg.classes.len() > usize::from(u16::MAX) + 1 {
            return Err(PoolError::Config("at most 65,536 size classes"));
        }
        let mut specs = cfg.classes.clone();
        specs.sort_by_key(|c| c.size);
        let mut total: usize = 0;
        for c in &specs {
            if !c.size.is_power_of_two() || c.size < cfg.align {
                return Err(PoolError::Config(
                    "class size must be a power of two ≥ the alignment",
                ));
            }
            if c.count == 0 {
                return Err(PoolError::Config("class count must be at least 1"));
            }
            if c.count > IndexStack::MAX_CAPACITY {
                return Err(PoolError::Config("class count must be at most 16,777,215"));
            }
            let bytes = c
                .size
                .checked_mul(c.count as usize)
                .ok_or(PoolError::Config("pool size overflows"))?;
            total = total
                .checked_add(bytes)
                .ok_or(PoolError::Config("pool size overflows"))?;
        }
        if specs.is_empty() {
            return Err(PoolError::Config("at least one size class is required"));
        }
        let mapped = total
            .checked_add(cfg.align)
            .ok_or(PoolError::Config("pool size overflows"))?;
        let mut arena = Arena::placed(mapped, placement.node).map_err(PoolError::Arena)?;
        let addr = arena.base().as_ptr() as usize;
        let offset = addr.next_multiple_of(cfg.align) - addr;
        let mut base = 0usize;
        let mut classes = Vec::with_capacity(specs.len());
        for c in &specs {
            let free = IndexStack::with_capacity(c.count);
            for i in 0..c.count {
                // Every index is below the capacity, so every push succeeds.
                let _initial_push = free.push(i);
            }
            classes.push(Class {
                size: c.size,
                base,
                count: c.count,
                free,
                background: Holdings::new(),
            });
            base += c.size * c.count as usize;
        }
        let protection = if cfg.sensitive {
            arena.protect_sensitive()
        } else {
            // The buffers of bulk transfers on huge pages where they are
            // taken (D-193): from the first class of `BULK` or more.
            // Smaller classes (a commit's pages) keep small pages: their
            // first use faults in 4 KiB, never a 2 MiB page, and stays
            // resident as little. Never a sensitive pool's (locked, wiped).
            if let Some(from) = classes
                .iter()
                .find(|c| c.size >= BULK)
                .map(|c| offset + c.base)
            {
                let _advised = arena.advise_huge(from);
            }
            Protection::default()
        };
        // Placed and protected: the registrar may pin it now.
        if let Some(r) = &placement.registrar {
            arena.register(r);
        }
        Ok(Self {
            inner: Arc::new(Inner {
                arena,
                offset,
                align: cfg.align,
                classes: classes.into_boxed_slice(),
                sensitive: cfg.sensitive,
                protection,
                placement: placement.clone(),
            }),
        })
    }

    /// Where the pool's arena was placed ([`Self::with_placement`]).
    #[must_use]
    pub fn binding(&self) -> NodeBinding {
        self.inner.arena.binding()
    }

    /// Takes a buffer of at least `len` bytes, from the smallest class that
    /// fits and has a free buffer. Never allocates, never blocks.
    ///
    /// The buffer's length is set to `len`; its contents are whatever the
    /// previous user left (zeros for a sensitive pool, which wipes on return).
    ///
    /// # Errors
    ///
    /// [`Exhausted`] when no class of at least `len` bytes has a free buffer,
    /// or `len` exceeds the largest class.
    pub fn take(&self, len: usize) -> Result<IoBuf, Exhausted> {
        self.take_within(len, usize::MAX)
    }

    /// As [`Self::take_within`], for background work (PLANNING R5.4): never
    /// a buffer of a class whose background holdings are already half of
    /// its buffers (rounded down), so background work can never leave
    /// commits without buffers. The buffer counts as a background holding
    /// until it is dropped. Never allocates, never blocks. A class of one
    /// buffer has a cap of 0: background work never uses it (a store's pool
    /// has at least four buffers of every class).
    ///
    /// A capped take may be refused while another capped take holds a unit
    /// for an instant before finding its class empty: background callers
    /// treat a refusal as back-pressure (reap, then take again), never as a
    /// failure.
    ///
    /// # Errors
    ///
    /// [`Exhausted`] when no class of `len` to `max` bytes has both a free
    /// buffer and room under its cap.
    pub fn take_capped(&self, len: usize, max: usize) -> Result<IoBuf, Exhausted> {
        self.take_from(len, max, true)
    }

    /// Background buffers held per class, as `(size, held, cap)`.
    #[must_use]
    pub fn background_holdings(&self) -> Vec<(usize, u32, u32)> {
        self.inner
            .classes
            .iter()
            .map(|c| (c.size, c.background.held(), c.count / 2))
            .collect()
    }

    /// The size of the smallest class that holds `len` bytes (`None` when
    /// none does): with [`Self::take_within`], a buffer of exactly that
    /// class.
    #[must_use]
    pub fn class_len(&self, len: usize) -> Option<usize> {
        self.inner
            .classes
            .iter()
            .map(|c| c.size)
            .filter(|&s| s >= len)
            .min()
    }

    /// As [`Self::take`], but never from a class larger than `max` bytes:
    /// a caller that never needs the largest buffers does not use them up
    /// when the classes it needs run out.
    ///
    /// # Errors
    ///
    /// [`Exhausted`] when no class of `len` to `max` bytes has a free buffer.
    pub fn take_within(&self, len: usize, max: usize) -> Result<IoBuf, Exhausted> {
        self.take_from(len, max, false)
    }

    fn take_from(&self, len: usize, max: usize, background: bool) -> Result<IoBuf, Exhausted> {
        let inner = &self.inner;
        for (ci, class) in inner.classes.iter().enumerate() {
            if class.size < len {
                continue;
            }
            if class.size > max {
                break;
            }
            if background && !class.background.try_hold(class.count / 2) {
                continue;
            }
            let Some(index) = class.free.pop() else {
                if background {
                    class.background.release();
                }
                continue;
            };
            let at = inner.offset + class.base + index as usize * class.size;
            // SAFETY: `at + class.size ≤ offset + total ≤ arena.len()` by
            // construction in `new`, so the pointer stays inside the arena.
            let ptr = unsafe { NonNull::new_unchecked(inner.arena.base().as_ptr().add(at)) };
            return Ok(IoBuf {
                pool: Arc::clone(&self.inner),
                ptr,
                cap: class.size,
                len,
                class: ci as u16,
                index,
                background,
            });
        }
        Err(Exhausted)
    }

    /// Whether `buf` came from this pool (or a clone of it): then it has the
    /// pool's alignment and a capacity of whole pool classes.
    #[must_use]
    pub fn owns(&self, buf: &IoBuf) -> bool {
        Arc::ptr_eq(&self.inner, &buf.pool)
    }

    /// The smallest buffer the pool can hand out.
    #[must_use]
    pub fn min_len(&self) -> usize {
        self.inner.classes.first().map_or(0, |c| c.size)
    }

    /// The largest buffer the pool can hand out.
    #[must_use]
    pub fn max_len(&self) -> usize {
        self.inner.classes.last().map_or(0, |c| c.size)
    }

    /// Buffers currently free in each class, as `(size, free, total)`.
    /// A diagnostic: it takes each class's free buffers off its list to
    /// count them, so a concurrent `take` can find the class empty, and the
    /// count is approximate under concurrency.
    #[must_use]
    pub fn occupancy(&self) -> Vec<(usize, usize, u32)> {
        self.inner
            .classes
            .iter()
            .map(|c| {
                let mut n = 0;
                let mut held = Vec::new();
                while let Some(i) = c.free.pop() {
                    held.push(i);
                    n += 1;
                }
                // Back in the order they came off, so the most recently
                // returned buffer is on top again.
                for &i in held.iter().rev() {
                    let _return_push = c.free.push(i);
                }
                (c.size, n, c.count)
            })
            .collect()
    }

    /// `count` claimable buffers of `size` bytes (a power of two at least
    /// the pool's alignment) with this pool's alignment and sensitivity, in
    /// an arena of their own: none of the pool's buffers ([`Slots`]).
    ///
    /// # Errors
    ///
    /// [`PoolError`] for no slot, a bad size, or a failed mapping.
    pub fn slots(&self, count: usize, size: usize) -> Result<Slots, PoolError> {
        Slots::new(
            count,
            size,
            self.inner.align,
            self.inner.sensitive,
            &self.inner.placement,
        )
    }

    /// Protections applied to a sensitive pool.
    #[must_use]
    pub fn protection(&self) -> Protection {
        self.inner.protection
    }
}

/// An owned, aligned I/O buffer from a [`BufPool`].
///
/// It moves into an I/O operation and comes back in the operation's
/// completion; while the device owns it, nobody else can touch it. Dropping it
/// returns it to its pool (wiped first if the pool is sensitive).
pub struct IoBuf {
    pool: Arc<Inner>,
    ptr: NonNull<u8>,
    cap: usize,
    len: usize,
    class: u16,
    index: u32,
    /// Taken by [`BufPool::take_capped`]: released from its class's
    /// background holdings on drop.
    background: bool,
}

// SAFETY: an IoBuf exclusively owns its slot of the arena (the free list hands
// each index to one IoBuf at a time), so moving it to another thread moves
// that exclusive ownership.
unsafe impl Send for IoBuf {}
// SAFETY: `&IoBuf` only gives read access to the owned slot.
unsafe impl Sync for IoBuf {}

impl IoBuf {
    /// The buffer's bytes (`len` of them).
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `ptr` points to `cap ≥ len` bytes of the arena owned
        // exclusively by this buffer; the arena outlives `self` via the Arc.
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// The buffer's bytes, mutable.
    #[inline]
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: as in `as_slice`, and `&mut self` makes the access unique.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    /// Raw pointer for the device (FFI). Valid while `self` is alive.
    #[inline]
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    /// Raw mutable pointer for the device (reads into the buffer). Valid
    /// while `self` is alive.
    #[inline]
    #[must_use]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// Current length.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the length is zero.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Capacity (the size class).
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Sets the length. Returns `false` (and changes nothing) if `len`
    /// exceeds the capacity.
    #[inline]
    #[must_use]
    pub fn set_len(&mut self, len: usize) -> bool {
        if len > self.cap {
            return false;
        }
        self.len = len;
        true
    }

    /// The whole capacity as a mutable slice (for filling padding).
    #[inline]
    #[must_use]
    pub fn as_mut_capacity(&mut self) -> &mut [u8] {
        // SAFETY: the slot is `cap` bytes, owned exclusively, `&mut self`.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.cap) }
    }
}

impl fmt::Debug for IoBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print contents: buffers may hold caller payload.
        f.debug_struct("IoBuf")
            .field("len", &self.len)
            .field("capacity", &self.cap)
            .finish()
    }
}

impl Drop for IoBuf {
    fn drop(&mut self) {
        if self.pool.sensitive {
            wipe(self.as_mut_capacity());
        }
        if let Some(class) = self.pool.classes.get(usize::from(self.class)) {
            // The stack has room for every index of the class.
            let _returned = class.free.push(self.index);
            // After the buffer is back: a capped take that sees the unit
            // free finds the buffer too.
            if self.background {
                class.background.release();
            }
        }
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use loom::sync::Arc;

    use super::Holdings;

    /// Two takers race for the last unit under a cap of 2 with one held:
    /// exactly one wins, and the count never passes the cap; a release
    /// makes the unit available again.
    #[test]
    fn loom_background_holdings_never_pass_their_cap() {
        loom::model(|| {
            let h = Arc::new(Holdings::new());
            assert!(h.try_hold(2));
            let t: Vec<_> = (0..2)
                .map(|_| {
                    let h = Arc::clone(&h);
                    loom::thread::spawn(move || h.try_hold(2))
                })
                .collect();
            let won = t
                .into_iter()
                .map(|t| t.join().unwrap())
                .filter(|w| *w)
                .count();
            assert_eq!(won, 1);
            assert_eq!(h.held(), 2);
            h.release();
            assert!(h.try_hold(2));
            assert!(!h.try_hold(2));
        });
    }

    /// A buffer's drop (push, then release) racing a capped take (hold, then
    /// pop) at a cap of 1 with the class's one buffer held: a taker that
    /// wins the unit always finds the buffer (no spurious empty pop).
    #[test]
    fn loom_a_capped_take_after_a_drop_finds_the_buffer() {
        use crate::stack::IndexStack;
        loom::model(|| {
            let free = Arc::new(IndexStack::with_capacity(1));
            let h = Arc::new(Holdings::new());
            assert!(h.try_hold(1));
            let dropper = {
                let (free, h) = (Arc::clone(&free), Arc::clone(&h));
                loom::thread::spawn(move || {
                    free.push(0).unwrap();
                    h.release();
                })
            };
            if h.try_hold(1) {
                assert_eq!(
                    free.pop(),
                    Some(0),
                    "the unit was free but the buffer was not"
                );
            }
            dropper.join().unwrap();
        });
    }

    /// A release racing a taker at the cap: the taker either sees the
    /// release and wins, or does not and loses; the count stays within the
    /// cap and is never lost.
    #[test]
    fn loom_background_release_racing_a_take() {
        loom::model(|| {
            let h = Arc::new(Holdings::new());
            assert!(h.try_hold(1));
            let r = {
                let h = Arc::clone(&h);
                loom::thread::spawn(move || h.release())
            };
            let got = h.try_hold(1);
            r.join().unwrap();
            assert_eq!(h.held(), u32::from(got));
        });
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    /// A pool's bulk classes are advised huge where huge pages are taken,
    /// from the first whole 2 MiB page of its first class of `BULK` or
    /// more; its smaller classes, and a sensitive pool, never.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn test_only_a_pool_s_bulk_classes_are_advised_huge() {
        use crate::arena::huge_tests::advised;
        const HUGE: usize = 2 << 20;
        let mut cfg = PoolConfig::uniform(4096, 4096, 256 << 10, 1);
        cfg.classes = vec![
            ClassSpec {
                size: 4096,
                count: 64,
            },
            ClassSpec {
                size: 32 << 10,
                count: 64,
            },
            ClassSpec {
                size: 256 << 10,
                count: 32,
            },
        ];
        let p = BufPool::new(&cfg).unwrap_or_else(|e| panic!("{e}"));
        let base = p.inner.arena.base().as_ptr() as usize + p.inner.offset;
        let bulk = base + p.inner.classes[2].base;
        let small_end = bulk;
        let first_whole = bulk.next_multiple_of(HUGE);
        let end = base + p.inner.classes[2].base + 32 * (256 << 10);
        let taken = crate::arena::huge_tests::huge_taken();
        for at in [base, base + 4096 * 64, small_end - 1] {
            assert!(!advised(at), "small class byte {:#x}", at - base);
        }
        assert!(
            first_whole + HUGE <= end,
            "the test's bulk class spans a whole page"
        );
        assert_eq!(advised(first_whole), taken);
        assert_eq!(advised(end - (end % HUGE) - 1), taken);
        cfg.sensitive = true;
        let s = BufPool::new(&cfg).unwrap_or_else(|e| panic!("{e}"));
        let sb = s.inner.arena.base().as_ptr() as usize + s.inner.offset + s.inner.classes[2].base;
        assert!(!advised(sb.next_multiple_of(HUGE)));
    }

    #[test]
    fn test_take_capped_stops_at_half_a_class_and_frees_on_drop() {
        let p = pool(4);
        let a = p
            .take_capped(4096, 4096)
            .unwrap_or_else(|_| panic!("first"));
        let b = p
            .take_capped(4096, 4096)
            .unwrap_or_else(|_| panic!("second"));
        assert!(
            p.take_capped(4096, 4096).is_err(),
            "a third passes the cap of 2"
        );
        // Commit-class takes still get the rest.
        let c = p
            .take_within(4096, 4096)
            .unwrap_or_else(|_| panic!("commit 1"));
        let d = p
            .take_within(4096, 4096)
            .unwrap_or_else(|_| panic!("commit 2"));
        assert_eq!(p.background_holdings().first().copied(), Some((4096, 2, 2)));
        drop(a);
        assert_eq!(p.background_holdings()[0].1, 1);
        let e = p
            .take_capped(4096, 4096)
            .unwrap_or_else(|_| panic!("after a drop"));
        drop((b, c, d, e));
        assert_eq!(p.background_holdings()[0].1, 0);
    }

    #[test]
    fn test_take_capped_with_no_free_buffer_gives_its_unit_back() {
        let p = pool(4);
        let held: Vec<_> = (0..4)
            .map(|_| p.take_within(4096, 4096).unwrap_or_else(|_| panic!("take")))
            .collect();
        assert!(p.take_capped(4096, 4096).is_err());
        assert_eq!(p.background_holdings()[0].1, 0, "the unit was given back");
        drop(held);
        let x = p
            .take_capped(4096, 4096)
            .unwrap_or_else(|_| panic!("free again"));
        assert_eq!(p.background_holdings()[0].1, 1);
        drop(x);
    }

    #[test]
    fn test_take_capped_moves_to_a_larger_class_under_the_cap() {
        let p = pool(2);
        let a = p
            .take_capped(4096, 8192)
            .unwrap_or_else(|_| panic!("4 KiB"));
        assert_eq!(a.capacity(), 4096);
        let b = p
            .take_capped(4096, 8192)
            .unwrap_or_else(|_| panic!("8 KiB"));
        assert_eq!(b.capacity(), 8192, "the 4 KiB class's cap of 1 is used");
        assert!(p.take_capped(4096, 8192).is_err());
        drop((a, b));
    }

    fn pool(count: u32) -> BufPool {
        let cfg = PoolConfig::uniform(4096, 4096, 65536, count);
        match BufPool::new(&cfg) {
            Ok(p) => p,
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn test_take_is_aligned_sized_and_returns_on_drop() {
        let p = pool(2);
        let b = p.take(5000).unwrap_or_else(|_| panic!("exhausted"));
        assert_eq!(b.capacity(), 8192);
        assert_eq!(b.len(), 5000);
        assert_eq!(b.as_ptr() as usize % 4096, 0);
        drop(b);
        let free: usize = p.occupancy().iter().map(|c| c.1).sum();
        assert_eq!(free, 2 * 5);
    }

    #[test]
    fn test_class_len_is_the_smallest_class_that_holds_the_length() {
        let p = pool(1);
        assert_eq!(p.class_len(1), Some(4096));
        assert_eq!(p.class_len(4096), Some(4096));
        assert_eq!(p.class_len(4097), Some(8192));
        assert_eq!(p.class_len(65536), Some(65536));
        assert_eq!(p.class_len(65537), None);
    }

    #[test]
    fn test_take_within_never_falls_back_past_its_cap() {
        let p = pool(1);
        let small: Vec<_> = (0..5)
            .filter_map(|_| p.take_within(4096, 32768).ok())
            .collect();
        // The 4, 8, 16 and 32 KiB buffers, then nothing: never the 64 KiB one.
        assert_eq!(small.len(), 4);
        assert!(p.take_within(4096, 32768).is_err());
        assert_eq!(p.take(4096).map(|b| b.capacity()).ok(), Some(65536));
    }

    #[test]
    fn test_owns_only_its_own_buffers() {
        let p = pool(1);
        let q = pool(1);
        let b = p.take(1).unwrap_or_else(|_| panic!("exhausted"));
        assert!(p.owns(&b));
        assert!(p.clone().owns(&b));
        assert!(!q.owns(&b));
    }

    #[test]
    fn test_take_falls_back_to_larger_class_then_exhausts() {
        let p = pool(1);
        let a = p.take(4096);
        let b = p.take(4096); // 4 KiB class empty → 8 KiB
        assert_eq!(b.as_ref().map(IoBuf::capacity).ok(), Some(8192));
        let _rest: Vec<_> = (0..3).filter_map(|_| p.take(1).ok()).collect();
        assert!(p.take(1).is_err());
        assert!(p.take(65537).is_err());
        drop(a);
        assert!(p.take(1).is_ok());
    }

    #[test]
    fn test_buffers_do_not_overlap() {
        let p = pool(4);
        let mut bufs: Vec<IoBuf> = (0..20).filter_map(|_| p.take(1).ok()).collect();
        assert_eq!(bufs.len(), 20);
        for (i, b) in bufs.iter_mut().enumerate() {
            let len = b.capacity();
            assert!(b.set_len(len));
            b.as_mut_slice().fill(i as u8);
        }
        for (i, b) in bufs.iter().enumerate() {
            assert!(b.as_slice().iter().all(|&x| x == i as u8));
        }
    }

    #[test]
    fn test_set_len_rejects_beyond_capacity() {
        let p = pool(1);
        let mut b = p.take(10).unwrap_or_else(|_| panic!("exhausted"));
        assert!(!b.set_len(4097));
        assert_eq!(b.len(), 10);
        assert!(b.set_len(4096));
    }

    #[test]
    fn test_sensitive_pool_wipes_on_return() {
        let cfg = PoolConfig {
            sensitive: true,
            ..PoolConfig::uniform(4096, 4096, 4096, 1)
        };
        let p = BufPool::new(&cfg).unwrap_or_else(|e| panic!("{e}"));
        let mut b = p.take(4096).unwrap_or_else(|_| panic!("exhausted"));
        b.as_mut_slice().fill(0xA5);
        drop(b);
        let b = p.take(4096).unwrap_or_else(|_| panic!("exhausted"));
        assert!(b.as_slice().iter().all(|&x| x == 0));
    }

    /// More classes than a buffer can record (16 bits) are refused: the
    /// last one would be recorded as class 0, and its buffer's return would
    /// hand a held class-0 slot out twice.
    #[test]
    fn test_more_classes_than_a_buffer_can_record_are_refused() {
        let mut classes = vec![ClassSpec { size: 1, count: 1 }; 65_536];
        // Building 65,536 classes takes minutes under Miri; the refusal
        // below is what matters, and costs nothing.
        if !cfg!(miri) {
            let ok = PoolConfig {
                align: 1,
                classes: classes.clone(),
                sensitive: false,
            };
            assert!(BufPool::new(&ok).is_ok(), "65,536 classes fit");
        }
        classes.push(ClassSpec { size: 2, count: 1 });
        let over = PoolConfig {
            align: 1,
            classes,
            sensitive: false,
        };
        assert!(
            matches!(
                BufPool::new(&over),
                Err(PoolError::Config("at most 65,536 size classes"))
            ),
            "a class past 16 bits was accepted"
        );
    }

    #[test]
    fn test_invalid_configs_are_rejected() {
        assert!(
            BufPool::new(&PoolConfig {
                align: 3,
                classes: vec![],
                sensitive: false
            })
            .is_err()
        );
        assert!(
            BufPool::new(&PoolConfig {
                align: 4096,
                classes: vec![],
                sensitive: false
            })
            .is_err()
        );
        let small = PoolConfig {
            align: 4096,
            classes: vec![ClassSpec {
                size: 512,
                count: 1,
            }],
            sensitive: false,
        };
        assert!(BufPool::new(&small).is_err());
        let zero = PoolConfig {
            align: 4096,
            classes: vec![ClassSpec {
                size: 4096,
                count: 0,
            }],
            sensitive: false,
        };
        assert!(BufPool::new(&zero).is_err());
        let huge = PoolConfig {
            align: 4096,
            classes: vec![ClassSpec {
                size: 4096,
                count: IndexStack::MAX_CAPACITY + 1,
            }],
            sensitive: false,
        };
        assert!(BufPool::new(&huge).is_err());
    }

    /// The most recently returned buffer is the next one handed out, and
    /// still is after `occupancy` has counted the free list.
    #[test]
    fn test_take_reuses_the_most_recently_returned_buffer() {
        let p = pool(4);
        let a = p.take(4096).unwrap_or_else(|_| panic!("exhausted"));
        let b = p.take(4096).unwrap_or_else(|_| panic!("exhausted"));
        let (pa, pb) = (a.as_ptr(), b.as_ptr());
        drop(a);
        drop(b);
        let again = p.take(4096).unwrap_or_else(|_| panic!("exhausted"));
        assert_eq!(
            again.as_ptr(),
            pb,
            "the last buffer returned comes back first"
        );
        drop(again);
        let _counted = p.occupancy();
        let first = p.take(4096).unwrap_or_else(|_| panic!("exhausted"));
        let second = p.take(4096).unwrap_or_else(|_| panic!("exhausted"));
        assert_eq!(first.as_ptr(), pb, "occupancy keeps the order");
        assert_eq!(second.as_ptr(), pa);
    }

    #[test]
    fn test_concurrent_take_and_drop_never_share_a_slot() {
        let p = pool(8);
        let handles: Vec<_> = (0..8u8)
            .map(|t| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for _ in 0..if cfg!(miri) { 50 } else { 5_000 } {
                        if let Ok(mut b) = p.take(4096) {
                            // Under Miri a small window is enough: its race
                            // detector flags any byte two threads touch.
                            let n = if cfg!(miri) { 64 } else { 4096 };
                            b.as_mut_slice()[..n].fill(t);
                            std::hint::spin_loop();
                            assert!(b.as_slice()[..n].iter().all(|&x| x == t), "slot shared");
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            assert!(h.join().is_ok());
        }
    }
}

#[cfg(all(test, not(loom)))]
mod placement_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::arena::trace::{self, Event};
    use std::sync::Mutex;

    /// Every call a registrar received: register or not, base, length.
    #[derive(Default)]
    struct Recorder(Mutex<Vec<(bool, usize, usize)>>);

    impl Registrar for Recorder {
        fn register(&self, base: NonNull<u8>, len: usize) {
            self.0
                .lock()
                .unwrap()
                .push((true, base.as_ptr() as usize, len));
        }
        fn unregister(&self, base: NonNull<u8>, len: usize) {
            self.0
                .lock()
                .unwrap()
                .push((false, base.as_ptr() as usize, len));
        }
    }

    impl Recorder {
        fn calls(&self) -> Vec<(bool, usize, usize)> {
            self.0.lock().unwrap().clone()
        }
    }

    fn cfg(sensitive: bool) -> PoolConfig {
        let mut c = PoolConfig::uniform(4096, 4096, 256 << 10, 2);
        c.sensitive = sensitive;
        c
    }

    /// The binding node 0 gets where placement exists: the node every
    /// machine has.
    fn on_node_zero() -> NodeBinding {
        if cfg!(all(any(target_os = "linux", windows), not(miri))) {
            NodeBinding::Placed(0)
        } else {
            NodeBinding::Unsupported
        }
    }

    /// Linux where `mbind` is refused outright: a container's seccomp
    /// filter (`EPERM`) or a kernel built without NUMA (`ENOSYS`). The
    /// refusal is reported, and the placement checks have nothing to see.
    fn mbind_refused(b: NodeBinding) -> bool {
        cfg!(target_os = "linux")
            && matches!(b, NodeBinding::Failed { node: 0, code } if code == 1 || code == 38)
    }

    /// The arena is placed before anything can touch it (protection's
    /// `mlock`, the registrar, a buffer), and registered once it is placed
    /// and protected; its registration pairs with the unmap, with the same
    /// range, after the last buffer is gone.
    #[test]
    fn test_placement_precedes_every_touch_and_registration_pairs_with_the_unmap() {
        let _ = trace::take();
        let rec = Arc::new(Recorder::default());
        let placement = Placement::default()
            .on_node(0)
            .with_registrar(Arc::clone(&rec) as Arc<dyn Registrar>);
        let pool = BufPool::with_placement(&cfg(false), &placement).unwrap();
        assert_eq!(
            trace::take(),
            [Event::Map, Event::Place, Event::Advise, Event::Register]
        );
        if !mbind_refused(pool.binding()) {
            assert_eq!(pool.binding(), on_node_zero());
        }
        let (base, len) = (
            pool.inner.arena.base().as_ptr() as usize,
            pool.inner.arena.len(),
        );
        assert_eq!(rec.calls(), [(true, base, len)]);
        // A sensitive pool: placed before `mlock` faults its pages in.
        let sensitive = BufPool::with_placement(&cfg(true), &placement).unwrap();
        assert_eq!(
            trace::take(),
            [Event::Map, Event::Place, Event::Protect, Event::Register]
        );
        drop(sensitive);
        assert_eq!(trace::take(), [Event::Unregister, Event::Unmap]);
        // Slots of the pool: placed and registered as the pool is.
        let slots = pool.slots(2, 4096).unwrap();
        assert_eq!(trace::take(), [Event::Map, Event::Place, Event::Register]);
        drop(slots);
        assert_eq!(trace::take(), [Event::Unregister, Event::Unmap]);
        // A buffer keeps the arena, and its registration, alive.
        let mut buf = pool.take(4096).unwrap();
        buf.as_mut_slice()[0] = 7;
        drop(pool);
        assert!(trace::take().is_empty(), "unregistered under a live buffer");
        drop(buf);
        assert_eq!(trace::take(), [Event::Unregister, Event::Unmap]);
        // Every register paired with one unregister of the same range.
        let calls = rec.calls();
        assert_eq!(calls.len(), 6);
        assert_eq!(calls.last(), Some(&(false, base, len)));
        for c in calls.iter().filter(|c| c.0) {
            let n = calls
                .iter()
                .filter(|u| !u.0 && (u.1, u.2) == (c.1, c.2))
                .count();
            assert_eq!(n, 1, "{c:?}");
        }
    }

    /// Holding a registrar keeps every public buffer type unwind safe, as
    /// it was in 0.6.2 (losing it is a breaking change).
    #[test]
    fn test_buffer_types_stay_unwind_safe() {
        fn unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        unwind_safe::<crate::arena::Arena>();
        unwind_safe::<BufPool>();
        unwind_safe::<IoBuf>();
        unwind_safe::<crate::Slots>();
        unwind_safe::<crate::Slot<'static>>();
        unwind_safe::<Placement>();
    }

    /// No placement asked: nothing placed, nothing registered.
    #[test]
    fn test_a_pool_without_placement_places_and_registers_nothing() {
        let _ = trace::take();
        let pool = BufPool::new(&cfg(false)).unwrap();
        assert_eq!(pool.binding(), NodeBinding::NotAsked);
        let slots = pool.slots(1, 4096).unwrap();
        drop((slots, pool));
        assert_eq!(
            trace::take(),
            [
                Event::Map,
                Event::Advise,
                Event::Map,
                Event::Unmap,
                Event::Unmap
            ]
        );
    }

    /// A refused configuration maps nothing, so its registrar hears
    /// nothing.
    #[test]
    fn test_a_refused_pool_tells_its_registrar_nothing() {
        let _ = trace::take();
        let rec = Arc::new(Recorder::default());
        let placement = Placement::default().with_registrar(Arc::clone(&rec) as Arc<dyn Registrar>);
        let mut bad = cfg(false);
        bad.classes[0].count = 0;
        assert!(BufPool::with_placement(&bad, &placement).is_err());
        assert!(rec.calls().is_empty());
        assert!(trace::take().is_empty());
    }

    /// A node that does not exist is reported where placement exists, and
    /// the pool works as one without placement.
    #[test]
    fn test_a_node_that_does_not_exist_is_reported_and_the_pool_works() {
        let pool =
            BufPool::with_placement(&cfg(false), &Placement::default().on_node(65_000)).unwrap();
        match pool.binding() {
            NodeBinding::Failed { node, code } => {
                assert_eq!(node, 65_000);
                assert_ne!(code, 0);
            }
            other => assert_eq!(other, NodeBinding::Unsupported, "{other:?}"),
        }
        assert!(
            cfg!(not(all(any(target_os = "linux", windows), not(miri))))
                || matches!(pool.binding(), NodeBinding::Failed { .. })
        );
        let mut b = pool.take(8192).unwrap();
        b.as_mut_slice().fill(0x5A);
        assert!(b.as_slice().iter().all(|&x| x == 0x5A));
    }

    /// On Windows `VirtualAllocExNuma` places the arena on node 0 in the
    /// call that maps it; a node that does not exist falls back to a plain
    /// mapping, reported.
    #[cfg(all(windows, not(miri)))]
    #[test]
    fn test_windows_places_the_arena_on_node_zero() {
        let pool = BufPool::with_placement(&cfg(false), &Placement::default().on_node(0)).unwrap();
        assert_eq!(pool.binding(), NodeBinding::Placed(0));
        let pool =
            BufPool::with_placement(&cfg(false), &Placement::default().on_node(65_000)).unwrap();
        assert!(matches!(
            pool.binding(),
            NodeBinding::Failed { node: 65_000, code } if code != 0
        ));
        let mut b = pool.take(4096).unwrap();
        b.as_mut_slice().fill(1);
    }

    /// On Linux the placement is set on pages nothing has touched: none is
    /// resident after the pool is made, and the policy of its first byte
    /// prefers node 0.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn test_linux_places_untouched_pages_on_the_node() {
        let pool = BufPool::with_placement(&cfg(false), &Placement::default().on_node(0)).unwrap();
        if mbind_refused(pool.binding()) {
            return;
        }
        assert_eq!(pool.binding(), NodeBinding::Placed(0));
        let base = pool.inner.arena.base().as_ptr();
        let len = pool.inner.arena.len();
        let pages = len.div_ceil(4096);
        let mut resident = vec![0u8; pages];
        // SAFETY: `[base, base + len)` is the pool's live mapping and
        // `resident` has a byte per page; mincore only reads residency.
        let r = unsafe { libc::mincore(base.cast(), len, resident.as_mut_ptr()) };
        assert_eq!(r, 0);
        assert!(resident.iter().all(|&p| p & 1 == 0), "a page was touched");
        let mut mode: libc::c_int = -1;
        let mut mask: [libc::c_ulong; 16] = [0; 16];
        const MPOL_F_ADDR: libc::c_ulong = 2;
        // SAFETY: `mode` and `mask` (1024 bits) are writable and outlive
        // the call; `base` is inside a live mapping; get_mempolicy only
        // reads the range's policy.
        let r = unsafe {
            libc::syscall(
                libc::SYS_get_mempolicy,
                &raw mut mode,
                mask.as_mut_ptr(),
                (16 * 64 + 1) as libc::c_ulong,
                base as libc::c_ulong,
                MPOL_F_ADDR,
            )
        };
        assert_eq!(r, 0);
        // MPOL_PREFERRED: the node first, another when it has no free page.
        assert_eq!(mode, 1);
        assert_eq!(mask[0] & 1, 1, "node 0 in the policy's mask");
    }
}
