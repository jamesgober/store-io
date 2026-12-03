//! Probe only (exp/g3-probe2, never merged): this thread's prototype
//! switches for the durable commit's cost.

use std::cell::Cell;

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
