//! Probe only (exp/g3-probe2, never merged): this thread's prototype
//! switches for the durable commit's cost.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

thread_local! {
    static MODE: Cell<u8> = const { Cell::new(0) };
}

/// The barrier's commit mark reuses the commit's entry time.
pub const CLK: u8 = 1;
/// No auto-tuning and no commit mark: no clock read at all.
pub const NOTUNE: u8 = 2;
/// The write and the flush made directly, without lanes.
pub const NOLANE: u8 = 4;

/// Sets this thread's switches.
pub fn set(m: u8) {
    MODE.with(|c| c.set(m));
}

/// Whether `bit` is set on this thread.
#[inline]
#[must_use]
pub fn has(bit: u8) -> bool {
    MODE.with(|c| c.get() & bit != 0)
}

/// With NOLANE: each direct write and flush claims a busy mark (one
/// compare-and-swap) and releases it after (one store), as V6h would.
pub const MARK: u8 = 8;

#[repr(align(128))]
struct Mark(AtomicU64);

#[allow(clippy::declare_interior_mutable_const)]
const M0: Mark = Mark(AtomicU64::new(0));
static MARKS: [Mark; 16] = [M0; 16];
static NEXT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static HINT: usize = NEXT.fetch_add(1, Ordering::Relaxed);
}

/// Claims a mark for this thread (`base`: 0 writes, 8 flushes): its index.
#[must_use]
pub fn claim(base: usize) -> Option<usize> {
    let h = HINT.with(|h| *h);
    for i in 0..8 {
        let at = base + (h + i) % 8;
        let m = &MARKS[at].0;
        let v = m.load(Ordering::Relaxed);
        if v % 2 == 0
            && m.compare_exchange(v, v + 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            return Some(at);
        }
    }
    None
}

/// Releases a claimed mark.
pub fn release(at: usize) {
    let m = &MARKS[at].0;
    m.store(m.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
}
