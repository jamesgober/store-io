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

thread_local! {
    static SCRATCH: Cell<usize> = const { Cell::new(0) };
}
static NOTED: [std::sync::atomic::AtomicBool; 2] = [const { std::sync::atomic::AtomicBool::new(false) }; 2];

/// Prints the copy's addresses once (probe 12).
pub fn note(what: &str, dst: usize, src: usize) {
    if NOTED[usize::from(what == "store")].swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    println!(
        "{what}: dst {dst:#x} src {src:#x} dst%4096 {} src%4096 {} (dst-src)%4096 {}",
        dst % 4096,
        src % 4096,
        dst.wrapping_sub(src) % 4096
    );
}

/// Copies `data` into a heap buffer of this thread's (probe 12).
#[inline(never)]
pub fn copy_to_scratch(data: &[u8]) {
    let p = SCRATCH.with(|s| {
        if s.get() == 0 {
            let l = std::alloc::Layout::from_size_align(16384, 4096).unwrap();
            // SAFETY: non-zero size; leaked for the thread's life.
            s.set(unsafe { std::alloc::alloc_zeroed(l) } as usize);
        }
        s.get()
    });
    // SAFETY: `p` is a live 16 KiB allocation; `data` is at most 16 KiB here.
    let dst = unsafe { core::slice::from_raw_parts_mut(p as *mut u8, data.len()) };
    dst.copy_from_slice(core::hint::black_box(data));
}

/// Copies `data` into `dst` out of line (probe 13).
#[inline(never)]
pub fn copy_into(dst: &mut [u8], data: &[u8]) {
    dst[..data.len()].copy_from_slice(core::hint::black_box(data));
}
