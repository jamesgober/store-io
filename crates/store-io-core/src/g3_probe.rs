//! Probe only (exp/g3-probe3, never merged): this thread's prototype
//! switches for the durable commit's cost.

use std::cell::Cell;

thread_local! {
    static MODE: Cell<u8> = const { Cell::new(0) };
}

/// No auto-tuning and no commit mark: no clock read at all.
pub const NOTUNE: u8 = 2;
/// The barrier replaced by a direct flush under slot 0's direct mark.
pub const NOBAR: u8 = 16;
/// The one-piece write from a buffer this thread keeps, not the pool.
pub const NOPOOL: u8 = 32;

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
