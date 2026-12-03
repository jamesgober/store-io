//! Probe (not committed): the cost of a clock read, fine and coarse.
#![allow(unused_results, clippy::unwrap_used, clippy::print_stdout, clippy::cast_precision_loss)]

use std::time::Instant;

fn read(id: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime(2) into a local timespec.
    unsafe { libc::clock_gettime(id, &raw mut ts) };
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

fn time(name: &str, f: impl Fn() -> u64) {
    let n = 5_000_000u64;
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        let mut acc = 0u64;
        for _ in 0..n {
            acc = acc.wrapping_add(core::hint::black_box(f()));
        }
        let _ = core::hint::black_box(acc);
        best = best.min(t.elapsed().as_nanos() as f64 / n as f64);
    }
    println!("  {name:<28} {best:6.1} ns");
}

fn main() {
    let mut res = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_getres(2) into a local timespec.
    unsafe { libc::clock_getres(libc::CLOCK_MONOTONIC_COARSE, &raw mut res) };
    println!("coarse resolution {} ns", res.tv_nsec);
    println!("clocksource {}", std::fs::read_to_string("/sys/devices/system/clocksource/clocksource0/current_clocksource").unwrap_or_default().trim());
    time("CLOCK_MONOTONIC", || read(libc::CLOCK_MONOTONIC));
    time("CLOCK_MONOTONIC_COARSE", || read(libc::CLOCK_MONOTONIC_COARSE));
    let t0 = Instant::now();
    time("Instant::now", || t0.elapsed().as_nanos() as u64);
    // SAFETY: rdtsc has no preconditions on x86-64.
    time("rdtsc", || unsafe { core::arch::x86_64::_rdtsc() });
}
