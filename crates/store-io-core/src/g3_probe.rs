//! Probe only (branch exp/g3-probe): time marks along one call, per thread.

use std::cell::Cell;
use std::time::Instant;

/// Marks per call.
pub const N: usize = 16;

thread_local! {
    static MARKS: [Cell<Option<Instant>>; N] = const { [const { Cell::new(None) }; N] };
}

thread_local! {
    static NOTE: Cell<usize> = const { Cell::new(0) };
}

thread_local! {
    static FAST: Cell<u8> = const { Cell::new(0) };
}

/// Sets this thread's prototype path: 0 today's, 1 today's write with
/// `RWF_DSYNC` and no barrier, 2 a direct write from a pool buffer, 3 a
/// direct write from the caller's memory. Marks are taken only in 0.
pub fn set_fast(mode: u8) {
    FAST.with(|f| f.set(mode));
}

/// This thread's prototype path.
#[must_use]
pub fn mode() -> u8 {
    FAST.with(Cell::get)
}

/// Whether this thread's prototype path is 1.
#[must_use]
pub fn fast() -> bool {
    mode() == 1
}

/// Notes a value (a buffer's address).
pub fn note(v: usize) {
    NOTE.with(|n| n.set(v));
}

/// The last value noted.
#[must_use]
pub fn noted() -> usize {
    NOTE.with(Cell::get)
}

/// This thread's marks.
#[must_use]
pub fn marks() -> [Option<Instant>; N] {
    MARKS.with(|m| core::array::from_fn(|k| m[k].get()))
}

/// Forgets this thread's marks.
pub fn clear() {
    MARKS.with(|m| m.iter().for_each(|c| c.set(None)));
}

/// Marks point `k` now.
#[inline]
pub fn mark(k: usize) {
    if mode() != 0 {
        return;
    }
    MARKS.with(|m| m[k].set(Some(Instant::now())));
}
