//! Probe only (exp/g3-probe5, never merged): this thread's prototype
//! switches for the durable commit's cost.

use std::cell::Cell;

thread_local! {
    static MODE: Cell<u8> = const { Cell::new(0) };
}

/// A commit's mark judged without the coarse clock (as V6j, before V6l).
pub const NOCOARSE: u8 = 32;
/// The one-piece direct write from a pool buffer, not the slot's (V6h).
pub const NOSLOT: u8 = 64;
/// The inline write through pwritev2 with no flags, not pwrite (as built).
pub const PWV2: u8 = 128;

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
