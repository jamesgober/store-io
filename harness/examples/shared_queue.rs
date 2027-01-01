//! Many threads on few queues: 4 KiB reads and durable 4 KiB page writes from
//! 1, 4 and 16 threads, on a store with one queue and on one with the default
//! number. Run two builds in turn to compare them: a line is
//! `<queues> <what> <threads> <operations a second> <p50 us> <p99 us>`.
//!
//! Usage: `shared_queue <dir> [milliseconds a point]` (default 500). `dir`
//! must not exist; it is made and removed, and holds one store of 64 MiB.

// `clone_on_copy`: the Windows platform is `Copy`, the Linux one is not.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::clone_on_copy
)]

#[cfg(any(windows, target_os = "linux"))]
fn main() {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use store_io_engine::{Store, StoreOptions};

    const BLOCKS: u64 = 16 << 10;
    #[cfg(windows)]
    let platform = store_io_win::WinPlatform::new();
    #[cfg(target_os = "linux")]
    let platform =
        store_io_posix::PosixPlatform::with_tier(store_io_platform::LinuxTier::Auto).unwrap();

    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("a folder"));
    let ms = args.next().map_or(500, |a| a.parse().unwrap());
    std::fs::create_dir(&dir).expect("the folder must not exist yet");
    for queues in [1, 0] {
        let at = dir.join(format!("q{queues}"));
        let opts = StoreOptions::default().with_queues(queues);
        let store = Store::create(platform.clone(), &at, opts).unwrap();
        let block = store.report().block_size;
        let pages = store.provision_page_region("p", BLOCKS * block).unwrap();
        for what in ["read", "write"] {
            for threads in [1u64, 4, 16] {
                let end = Instant::now() + Duration::from_millis(ms);
                let run = |t: u64| {
                    let mut seen: Vec<u64> = Vec::with_capacity(1 << 16);
                    let mut buf = vec![t as u8; block as usize];
                    let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(t + 1);
                    while Instant::now() < end {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        // A share of the region each: no two write one block.
                        let share = BLOCKS / threads;
                        let pos = pages.pos((t * share + x % share) * block).unwrap();
                        let from = Instant::now();
                        if what == "read" {
                            pages.read(pos, &mut buf).unwrap();
                        } else {
                            let _ = pages.write_durable(pos, &buf).unwrap();
                        }
                        seen.push(from.elapsed().as_nanos() as u64);
                    }
                    seen
                };
                let from = Instant::now();
                let mut all: Vec<u64> = std::thread::scope(|s| {
                    let run = &run;
                    let each: Vec<_> = (0..threads).map(|t| s.spawn(move || run(t))).collect();
                    each.into_iter().flat_map(|t| t.join().unwrap()).collect()
                });
                let rate = all.len() as f64 / from.elapsed().as_secs_f64();
                all.sort_unstable();
                let us = |p: usize| all[(all.len() - 1) * p / 100] as f64 / 1000.0;
                let q = if queues == 0 { "default" } else { "one" };
                println!("{q} {what} {threads} {rate:.0} {:.1} {:.1}", us(50), us(99));
            }
        }
        drop((pages, store));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {}
