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
    static FAST: Cell<bool> = const { Cell::new(false) };
}

/// Sets this thread's prototype fast path on or off.
pub fn set_fast(on: bool) {
    FAST.with(|f| f.set(on));
}

/// Whether this thread's prototype fast path is on.
#[must_use]
pub fn fast() -> bool {
    FAST.with(Cell::get)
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
    MARKS.with(|m| m[k].set(Some(Instant::now())));
}
