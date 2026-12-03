//! Probe (not committed): a QD1 4 KiB durable write's cost over the raw
//! primitive, and what each candidate cut saves. Alternates, in rounds:
//! R: copy into an aligned buffer + pwrite + fdatasync on a raw O_DIRECT
//!    file (G1's raw side);
//! RV: R through pwritev2 (one iovec, no flags);
//! S: `PageRegion::write_durable` as built (V6l: the coarse clock judges
//!    whether a commit's activity mark is due);
//! N: S without the coarse clock (V6j: a fine clock read every commit).
//! Per side: mean latency per op (median over rounds); paired per-round
//! differences against R and rate ratios R/side.
//! Usage: g3_cost DIR ROUNDS BURST_MS
#![allow(
    unused_results,
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation
)]

use std::alloc::{Layout, alloc_zeroed};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

use store_io::{Store, StoreOptions};
use store_io_core::g3_probe::{self, NOCOARSE};

const K4: usize = 4096;
const SPAN: u64 = 256 << 20;
const O_DIRECT: i32 = 0o40000;

fn aligned(n: usize) -> &'static mut [u8] {
    let l = Layout::from_size_align(n, 4096).unwrap();
    // SAFETY: non-zero size; leaked for the process's life.
    unsafe { std::slice::from_raw_parts_mut(alloc_zeroed(l), n) }
}

const N: usize = 4;
const NAMES: [&str; N] = ["R", "RV", "S", "N"];
const MODES: [u8; N] = [0, 0, 0, NOCOARSE];

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dir = Path::new(&a[1]);
    let rounds: usize = a[2].parse().unwrap();
    let burst = Duration::from_millis(a[3].parse().unwrap());
    let mut o = StoreOptions::default();
    o.trust.override_refusal = true;
    let sdir = dir.join("g3c-store");
    let store = Store::create(&sdir, o).unwrap();
    println!("{}", store.report().decision.label);
    let pages = store.provision_page_region("g1", SPAN).unwrap();
    let slots = SPAN / K4 as u64;
    let rpath = dir.join("g3c-raw.dat");
    {
        let f = File::create(&rpath).unwrap();
        f.set_len(SPAN).unwrap();
    }
    let rf = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_DIRECT)
        .open(&rpath)
        .unwrap();
    let zero = aligned(1 << 20);
    let mut at = 0;
    while at < SPAN {
        rf.write_at(zero, at).unwrap();
        at += 1 << 20;
    }
    rf.sync_all().unwrap();
    let mut src = vec![0u8; K4];
    let rbuf = aligned(K4);
    let mut i = [0u64; N];
    let mut means: Vec<Vec<f64>> = vec![Vec::new(); N];
    let mut run = |which: usize, until: Instant| -> (u64, Duration) {
        let mut n = 0u64;
        let t0 = Instant::now();
        while Instant::now() < until {
            let k = i[which];
            src[..8].copy_from_slice(&k.to_le_bytes());
            if which == 0 {
                rbuf.copy_from_slice(&src);
                rf.write_at(rbuf, (k % slots) * K4 as u64).unwrap();
                rf.sync_data().unwrap();
            } else if which == 1 {
                rbuf.copy_from_slice(&src);
                let iov = libc::iovec {
                    iov_base: rbuf.as_mut_ptr().cast(),
                    iov_len: K4,
                };
                // SAFETY: one iovec over `rbuf`, alive for the call.
                let n = unsafe {
                    libc::pwritev2(
                        std::os::fd::AsRawFd::as_raw_fd(&rf),
                        &raw const iov,
                        1,
                        ((k % slots) * K4 as u64) as libc::off_t,
                        0,
                    )
                };
                assert_eq!(n, K4 as isize);
                rf.sync_data().unwrap();
            } else {
                g3_probe::set(MODES[which]);
                let _ = pages
                    .write_durable(pages.pos((k % slots) * K4 as u64).unwrap(), &src)
                    .unwrap();
                g3_probe::set(0);
            }
            i[which] += 1;
            n += 1;
        }
        (n, t0.elapsed())
    };
    for w in 0..N {
        let _ = run(w, Instant::now() + Duration::from_millis(300));
    }
    for r in 0..rounds {
        for k in 0..N {
            let which = (k + r) % N;
            let (n, d) = run(which, Instant::now() + burst);
            means[which].push(d.as_secs_f64() * 1e6 / n as f64);
        }
    }
    let med = |v: &[f64]| {
        let mut v = v.to_vec();
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    let ms: Vec<f64> = means.iter().map(|m| med(m)).collect();
    let mut line = format!("R {:.3} us;", ms[0]);
    for k in 1..N {
        let d: Vec<f64> = means[k].iter().zip(&means[0]).map(|(x, y)| x - y).collect();
        let rr: Vec<f64> = means[k].iter().zip(&means[0]).map(|(x, y)| y / x).collect();
        line.push_str(&format!(
            " {}-R {:.3} us (R/{} {:.3});",
            NAMES[k],
            med(&d),
            NAMES[k],
            med(&rr)
        ));
    }
    println!("{line}");
    drop(pages);
    drop(store);
    let _ = std::fs::remove_dir_all(&sdir);
    let _ = std::fs::remove_file(&rpath);
}
