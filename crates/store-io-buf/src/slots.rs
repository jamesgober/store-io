//! Claimable buffers: a fixed set of aligned buffers, each behind a busy
//! mark a thread claims with one compare-and-swap.
//!
//! A [`crate::BufPool`] buffer costs four atomic read-modify-writes on lines
//! every thread shares: the free list's pop and push, and the pool
//! reference's increment and decrement. A caller that already claims a mark
//! of its own for the operation (store-io's direct write, whose mark the
//! watchdog reads) can have the buffer with the claim instead: the mark's
//! compare-and-swap from even to odd gives the claimer the slot's buffer,
//! and the release (odd to the next even value) gives it back. Nothing else
//! is shared, and a thread that starts its search at the same slot each
//! time finds its own buffer warm.
//!
//! A mark only ever grows: even while its slot is free, odd while it is
//! claimed, and a new value for every claim, so a reader that sees the same
//! odd value twice knows the same claim is still held.

use core::ptr::NonNull;

use crate::arena::{Arena, Protection};
use crate::pad::CachePadded;
use crate::sync::{AtomicU64, Ordering};
use crate::wipe::wipe;

/// A fixed set of aligned buffers of one size, each claimed with its busy
/// mark ([`crate::BufPool::slots`]).
pub struct Slots {
    marks: Box<[CachePadded<AtomicU64>]>,
    arena: Arena,
    /// Where slot 0 starts in the arena (its alignment).
    offset: usize,
    size: usize,
    sensitive: bool,
    protection: Protection,
}

impl core::fmt::Debug for Slots {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Slots")
            .field("count", &self.marks.len())
            .field("size", &self.size)
            .field("sensitive", &self.sensitive)
            .finish()
    }
}

impl Slots {
    /// `count` slots of `size` bytes (a power of two at least `align`, a
    /// power of two) in an arena of their own, each slot aligned to
    /// `align`, placed and registered as `placement` says (the pool's).
    pub(crate) fn new(
        count: usize,
        size: usize,
        align: usize,
        sensitive: bool,
        placement: &crate::pool::Placement,
    ) -> Result<Self, crate::PoolError> {
        use crate::PoolError::Config;
        if count == 0 {
            return Err(Config("at least one slot is required"));
        }
        if !size.is_power_of_two() || size < align {
            return Err(Config("slot size must be a power of two ≥ the alignment"));
        }
        let mapped = size
            .checked_mul(count)
            .and_then(|b| b.checked_add(align))
            .ok_or(Config("slots size overflows"))?;
        let mut arena = Arena::placed(mapped, placement.node).map_err(crate::PoolError::Arena)?;
        let addr = arena.base().as_ptr() as usize;
        let offset = first_slot(addr, align);
        let protection = if sensitive {
            arena.protect_sensitive()
        } else {
            Protection::default()
        };
        if let Some(r) = &placement.registrar {
            arena.register(r);
        }
        Ok(Self {
            marks: (0..count)
                .map(|_| CachePadded::new(AtomicU64::new(0)))
                .collect(),
            arena,
            offset,
            size,
            sensitive,
            protection,
        })
    }

    /// How many slots there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.marks.len()
    }

    /// Never: a set has at least one slot.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    /// Protections applied to a sensitive set's arena (as
    /// [`crate::BufPool::protection`]).
    #[must_use]
    pub fn protection(&self) -> Protection {
        self.protection
    }

    /// Each slot's buffer size.
    #[must_use]
    pub fn size(&self) -> usize {
        self.size
    }

    /// Slot `i`'s busy mark: even while it is free, odd while it is
    /// claimed, a new value for every claim. `None` past the last slot.
    #[must_use]
    pub fn mark(&self, i: usize) -> Option<u64> {
        self.marks.get(i).map(|m| m.load(Ordering::Relaxed))
    }

    /// Claims slot `i` if it is free: one compare-and-swap. `None` if it is
    /// claimed, another thread claimed it first, or there is no slot `i`.
    pub fn claim(&self, i: usize) -> Option<Slot<'_>> {
        let mark = self.marks.get(i)?;
        let idle = mark.load(Ordering::Relaxed);
        if idle % 2 == 1 {
            return None;
        }
        let busy = idle.wrapping_add(1);
        // Acquire on success: pairs with the last release's Release, so
        // this claimer's use of the buffer comes after the last one's.
        let _was = mark
            .compare_exchange(idle, busy, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        let at = self.offset + i * self.size;
        // SAFETY: `i < count` and `offset < align`, so
        // `at + size <= offset + count * size < count * size + align`, the
        // arena's length: the pointer stays inside the arena.
        let ptr = unsafe { NonNull::new_unchecked(self.arena.base().as_ptr().add(at)) };
        Some(Slot {
            slots: self,
            index: i,
            busy,
            ptr,
            len: 0,
        })
    }

    /// The first free slot from `start` (modulo the count) on, claimed:
    /// `None` when every slot is claimed.
    pub fn claim_from(&self, start: usize) -> Option<Slot<'_>> {
        let n = self.marks.len();
        let start = start % n;
        (0..n).find_map(|k| self.claim((start + k) % n))
    }
}

/// Where the first slot starts past a mapping at `addr`: the distance to
/// the next multiple of `align` (a power of two), below `align`.
fn first_slot(addr: usize, align: usize) -> usize {
    addr.next_multiple_of(align) - addr
}

/// A claimed slot: its buffer is the claimer's alone until this drops,
/// which wipes it (a sensitive set) and frees the slot with a new even mark.
pub struct Slot<'a> {
    slots: &'a Slots,
    index: usize,
    busy: u64,
    ptr: NonNull<u8>,
    len: usize,
}

impl Slot<'_> {
    /// Which slot this is.
    #[must_use]
    pub fn index(&self) -> usize {
        self.index
    }

    /// The buffer's bytes in use (`len` of them).
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: the claim gives this slot's `size` bytes to this value
        // alone, and `len ≤ size`.
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// The whole buffer, for filling (whatever the last claimer left, or
    /// zeros: a sensitive set wipes on release).
    pub fn as_mut_capacity(&mut self) -> &mut [u8] {
        // SAFETY: the claim gives this slot's `size` bytes to this value
        // alone, and `&mut self` to this borrow alone.
        unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.slots.size) }
    }

    /// The bytes in use.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no byte is in use.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The buffer's size.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.slots.size
    }

    /// Sets the bytes in use; `false` (and nothing changes) past the
    /// capacity.
    pub fn set_len(&mut self, len: usize) -> bool {
        if len > self.slots.size {
            return false;
        }
        self.len = len;
        true
    }
}

impl core::fmt::Debug for Slot<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Never print contents: buffers may hold caller payload.
        f.debug_struct("Slot")
            .field("index", &self.index)
            .field("len", &self.len)
            .finish()
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if self.slots.sensitive {
            wipe(self.as_mut_capacity());
        }
        // Release: the next claimer's Acquire sees this claimer's use of
        // the buffer (and the wipe) finished.
        if let Some(mark) = self.slots.marks.get(self.index) {
            mark.store(self.busy.wrapping_add(1), Ordering::Release);
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::Slots;

    fn set(count: usize) -> Slots {
        Slots::new(count, 4096, 4096, false, &crate::Placement::default()).unwrap()
    }

    #[test]
    fn test_a_claim_is_exclusive_until_dropped_and_marks_grow() {
        let s = set(2);
        assert_eq!((s.len(), s.size(), s.is_empty()), (2, 4096, false));
        assert_eq!(s.mark(0), Some(0));
        let a = s.claim(0).unwrap();
        assert_eq!(a.index(), 0);
        assert_eq!(s.mark(0), Some(1));
        assert!(s.claim(0).is_none(), "claimed once");
        drop(a);
        assert_eq!(s.mark(0), Some(2));
        let b = s.claim(0).unwrap();
        assert_eq!(s.mark(0), Some(3), "a new value per claim");
        drop(b);
        assert_eq!(s.mark(0), Some(4));
        assert_eq!(s.mark(2), None);
        assert!(s.claim(2).is_none(), "no slot 2");
    }

    #[test]
    fn test_claim_from_starts_at_the_hint_and_wraps() {
        let s = set(3);
        assert_eq!(s.claim_from(4).unwrap().index(), 1, "4 mod 3");
        let held: Vec<_> = (0..3).filter_map(|_| s.claim_from(2)).collect();
        let at: Vec<usize> = held.iter().map(super::Slot::index).collect();
        assert_eq!(at, [2, 0, 1]);
        assert!(s.claim_from(0).is_none(), "every slot claimed");
        drop(held);
        assert!(s.claim_from(0).is_some());
    }

    #[test]
    fn test_slots_are_aligned_disjoint_and_keep_their_bytes() {
        let s = Slots::new(3, 8192, 4096, false, &crate::Placement::default()).unwrap();
        let mut held: Vec<_> = (0..3).map(|i| s.claim(i).unwrap()).collect();
        for (k, slot) in held.iter_mut().enumerate() {
            let b = slot.as_mut_capacity();
            assert_eq!(b.len(), 8192);
            b.fill(k as u8 + 1);
        }
        for (k, slot) in held.iter_mut().enumerate() {
            assert!(slot.set_len(8192));
            assert!(slot.as_slice().iter().all(|&x| x == k as u8 + 1));
        }
        drop(held);
        let mut again = s.claim(1).unwrap();
        assert!(again.is_empty(), "a claim starts with no bytes in use");
        assert!(again.set_len(10));
        assert_eq!(
            again.as_slice(),
            [2; 10],
            "left as the last claimer left it"
        );
    }

    /// Each slot is aligned to the alignment asked for, past what a
    /// mapping gives by itself (a page, or 64 KiB on Windows): eight sets
    /// aligned by chance would be one in 2^48 on Windows. Plain sets apply no
    /// protection.
    #[test]
    fn test_every_slot_has_the_alignment_asked_for() {
        // Past any alignment the mappings get by themselves; smaller under
        // Miri, which zeroes each mapping slowly.
        const SIZE: usize = if cfg!(miri) { 256 << 10 } else { 4 << 20 };
        let sets: Vec<Slots> = (0..8)
            .map(|_| Slots::new(2, SIZE, SIZE, false, &crate::Placement::default()).unwrap())
            .collect();
        for s in &sets {
            assert_eq!(s.protection(), crate::arena::Protection::default());
            for i in 0..2 {
                let mut slot = s.claim(i).unwrap();
                assert_eq!(slot.as_mut_capacity().as_ptr() as usize % SIZE, 0);
            }
        }
    }

    #[test]
    fn test_set_len_refuses_past_the_capacity() {
        let s = set(1);
        let mut a = s.claim(0).unwrap();
        assert_eq!(a.capacity(), 4096);
        assert!(!a.set_len(4097));
        assert_eq!(a.len(), 0);
        assert!(a.set_len(4096));
        assert_eq!(a.len(), 4096);
    }

    #[test]
    fn test_a_sensitive_set_wipes_on_release() {
        let s = Slots::new(1, 4096, 4096, true, &crate::Placement::default()).unwrap();
        s.claim(0).unwrap().as_mut_capacity().fill(0xAB);
        let mut a = s.claim(0).unwrap();
        assert!(a.as_mut_capacity().iter().all(|&x| x == 0));
    }

    #[test]
    fn test_the_first_slot_starts_at_the_next_aligned_address() {
        use super::first_slot;
        assert_eq!(first_slot(0x1_0000, 0x1_0000), 0);
        assert_eq!(first_slot(0x1_1000, 0x1_0000), 0xF000);
        assert_eq!(first_slot(0x40_1000, 0x40_0000), 0x3F_F000);
        assert_eq!(first_slot(0x7000, 4096), 0);
    }

    /// A sensitive pool's slots are sensitive: wiped on release.
    #[test]
    fn test_a_sensitive_pools_slots_wipe_on_release() {
        let cfg = crate::PoolConfig {
            sensitive: true,
            ..crate::PoolConfig::uniform(4096, 4096, 4096, 1)
        };
        let pool = crate::BufPool::new(&cfg).unwrap();
        let s = pool.slots(1, 4096).unwrap();
        s.claim(0).unwrap().as_mut_capacity().fill(0xAB);
        let mut a = s.claim(0).unwrap();
        assert!(a.as_mut_capacity().iter().all(|&x| x == 0));
        let plain = crate::BufPool::new(&crate::PoolConfig::uniform(4096, 4096, 4096, 1)).unwrap();
        let s = plain.slots(1, 4096).unwrap();
        s.claim(0).unwrap().as_mut_capacity().fill(0xAB);
        let mut a = s.claim(0).unwrap();
        assert!(a.as_mut_capacity().iter().all(|&x| x == 0xAB), "kept");
    }

    #[test]
    fn test_bad_shapes_are_refused() {
        assert!(
            Slots::new(0, 4096, 4096, false, &crate::Placement::default()).is_err(),
            "no slot"
        );
        assert!(
            Slots::new(1, 3000, 1024, false, &crate::Placement::default()).is_err(),
            "not a power of two"
        );
        assert!(
            Slots::new(1, 2048, 4096, false, &crate::Placement::default()).is_err(),
            "below the alignment"
        );
        assert!(
            Slots::new(
                usize::MAX / 2,
                4096,
                4096,
                false,
                &crate::Placement::default()
            )
            .is_err(),
            "overflow"
        );
    }

    #[test]
    fn test_concurrent_claimers_never_share_a_slot() {
        let s = set(2);
        std::thread::scope(|t| {
            for k in 0..4u8 {
                let s = &s;
                let _worker = t.spawn(move || {
                    // Fewer under Miri, which runs each fill slowly.
                    for _ in 0..if cfg!(miri) { 20 } else { 2000 } {
                        if let Some(mut slot) = s.claim_from(usize::from(k)) {
                            let b = slot.as_mut_capacity();
                            b.fill(k);
                            std::hint::spin_loop();
                            assert!(b.iter().all(|&x| x == k), "shared");
                        }
                    }
                });
            }
        });
        assert!(s.mark(0).unwrap() % 2 == 0 && s.mark(1).unwrap() % 2 == 0);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    #![allow(clippy::unwrap_used)]

    use loom::sync::Arc;

    use super::Slots;

    /// Two threads race to claim the one slot, write it and release: never
    /// both at once, and a claimer after a release sees that release's
    /// bytes.
    #[test]
    fn loom_slot_claims_are_exclusive_and_ordered() {
        loom::model(|| {
            let s =
                Arc::new(Slots::new(1, 4096, 4096, false, &crate::Placement::default()).unwrap());
            let t: Vec<_> = (1..=2u8)
                .map(|k| {
                    let s = Arc::clone(&s);
                    loom::thread::spawn(move || {
                        if let Some(mut slot) = s.claim(0) {
                            let b = slot.as_mut_capacity();
                            b[0] = k;
                            assert_eq!(b[0], k);
                            true
                        } else {
                            false
                        }
                    })
                })
                .collect();
            let won: Vec<bool> = t.into_iter().map(|h| h.join().unwrap()).collect();
            assert!(won.contains(&true));
            let mark = s.mark(0).unwrap();
            assert_eq!(mark % 2, 0, "released");
            assert_eq!(mark, 2 * won.iter().filter(|&&w| w).count() as u64);
            let mut slot = s.claim(0).unwrap();
            assert!(slot.as_mut_capacity()[0] != 0, "a release's bytes seen");
        });
    }
}
