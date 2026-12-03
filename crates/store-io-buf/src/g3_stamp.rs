//! Probe only (exp/g3-probe5, never merged): per-step cycle stamps of a
//! durable commit on this thread.

use std::cell::Cell;

/// Steps recorded.
pub const STEPS: usize = 20;

thread_local! {
    static LAST: Cell<u64> = const { Cell::new(0) };
    static ON: Cell<bool> = const { Cell::new(false) };
    static SUM: [Cell<u64>; STEPS] = const { [const { Cell::new(0) }; STEPS] };
    static CNT: [Cell<u64>; STEPS] = const { [const { Cell::new(0) }; STEPS] };
}

/// The cycle counter.
#[inline(always)]
#[must_use]
pub fn now() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: rdtsc has no preconditions on x86-64.
        unsafe {
            core::arch::x86_64::_mm_lfence();
            let t = core::arch::x86_64::_rdtsc();
            core::arch::x86_64::_mm_lfence();
            t
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

/// Starts a commit's stamps (and turns stamping on for this thread).
#[inline]
pub fn begin() {
    ON.with(|o| o.set(true));
    LAST.with(|l| l.set(now()));
}

/// Stops stamping on this thread.
pub fn off() {
    ON.with(|o| o.set(false));
}

/// Adds the cycles since the last stamp to step `i`.
#[inline]
pub fn stamp(i: usize) {
    if !ON.with(Cell::get) {
        return;
    }
    let t = now();
    let d = t.wrapping_sub(LAST.with(Cell::get));
    SUM.with(|s| s[i].set(s[i].get() + d));
    CNT.with(|c| c[i].set(c[i].get() + 1));
    LAST.with(|l| l.set(now()));
}

/// Each step's (cycles, count), reset.
pub fn take() -> Vec<(u64, u64)> {
    (0..STEPS)
        .map(|i| (SUM.with(|s| s[i].replace(0)), CNT.with(|c| c[i].replace(0))))
        .collect()
}
