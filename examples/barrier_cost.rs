//! Probe (not committed): a lone commit's domain barrier, CPU only (the
//! flush a no-op), against its parts.
#![allow(
    unused_results,
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::cast_precision_loss
)]

use std::hint::black_box;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use store_io_engine::domain::Domain;

const N: u64 = 20_000_000;

fn per(f: impl FnMut()) -> f64 {
    let mut f = f;
    for _ in 0..N / 10 {
        f();
    }
    let t = Instant::now();
    for _ in 0..N {
        f();
    }
    t.elapsed().as_nanos() as f64 / N as f64
}

fn main() {
    for slots in [1usize, 4] {
        let d = Domain::with_slots(slots);
        let b = per(|| {
            let need = d.ticket();
            d.barrier(need, |_, _| Ok(())).unwrap();
        });
        println!("barrier ({slots} slots): {b:.1} ns");
    }
    let d = Domain::with_slots(4);
    println!(
        "ticket: {:.1} ns",
        per(|| {
            black_box(d.ticket());
        })
    );
    let m = Mutex::new(0u64);
    println!(
        "mutex pair: {:.1} ns",
        per(|| {
            *m.lock().unwrap() += 1;
        })
    );
    let a = AtomicU64::new(0);
    println!(
        "SeqCst fetch_add: {:.1} ns",
        per(|| {
            black_box(a.fetch_add(1, Ordering::SeqCst));
        })
    );
    println!(
        "SeqCst store: {:.1} ns",
        per(|| {
            a.store(black_box(5), Ordering::SeqCst);
        })
    );
    println!(
        "SeqCst swap: {:.1} ns",
        per(|| {
            black_box(a.swap(7, Ordering::SeqCst));
        })
    );
}
