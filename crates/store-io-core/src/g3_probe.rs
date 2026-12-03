//! Probe only (branch exp/g3-probe): time marks along one call, per thread.

use std::cell::Cell;
use std::time::Instant;

/// Marks per call.
pub const N: usize = 16;

thread_local! {
    static MARKS: [Cell<Option<Instant>>; N] = const { [const { Cell::new(None) }; N] };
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
