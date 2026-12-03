//! Probe (not committed): where a QD1 4 KiB durable write's cost over the
//! raw primitive goes. Alternates, in rounds, three sides:
//! S: `PageRegion::write_durable` (pages in the region's first half);
//! R: memcpy + pwrite + fdatasync on a raw O_DIRECT file of its own;
//! C: the same raw loop on the store's container file (a second O_DIRECT
//!    descriptor), at the region's second-half pages (found by a marker);
//! B: R's loop, its buffer taken from the store's pool for each write and
//!    returned after it (as the store does);
//! K: R's loop from one pool buffer held throughout;
//! D: one `pwritev2(RWF_DSYNC)` on the raw file, no `fdatasync`.
//! Per side: mean latency per op (median over rounds) and the thread's user
//! and system CPU per op (from /proc/thread-self/stat over all rounds).
//! Usage: commit_cost DIR ROUNDS BURST_MS
#![allow(
    unused_results,
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation
)]

use std::alloc::{Layout, alloc_zeroed};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

use store_io::{Store, StoreOptions};

const K4: usize = 4096;
const SPAN: u64 = 256 << 20;
const O_DIRECT: i32 = 0o40000;

unsafe extern "C" {
    fn pwritev2(fd: i32, iov: *const [usize; 2], n: i32, off: i64, flags: i32) -> isize;
}

struct Aligned(&'static mut [u8]);
fn aligned(n: usize) -> Aligned {
    let l = Layout::from_size_align(n, 4096).unwrap();
    // SAFETY: non-zero size; leaked for the process's life.
    Aligned(unsafe { std::slice::from_raw_parts_mut(alloc_zeroed(l), n) })
}

/// (utime, stime) of this thread, in clock ticks.
fn ticks() -> (u64, u64) {
    let mut s = String::new();
    File::open("/proc/thread-self/stat")
        .unwrap()
        .read_to_string(&mut s)
        .unwrap();
    let after = &s[s.rfind(')').unwrap() + 2..];
    let f: Vec<&str> = after.split(' ').collect();
    // Fields 14 and 15 (1-based) are the 12th and 13th after the comm.
    (f[11].parse().unwrap(), f[12].parse().unwrap())
}

#[derive(Default)]
struct Side {
    means: Vec<f64>,
    ops: u64,
    user: u64,
    sys: u64,
    /// Before the write, the write, between, the flush, after (ns sums).
    ph: [f64; 5],
}

fn ns(a: Instant, b: Instant) -> f64 {
    b.saturating_duration_since(a).as_nanos() as f64
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dir = Path::new(&a[1]);
    let rounds: usize = a[2].parse().unwrap();
    let burst = Duration::from_millis(a[3].parse().unwrap());
    let mut o = StoreOptions::default();
    o.trust.override_refusal = true;
    let sdir = dir.join("cc-store");
    let store = Store::create(&sdir, o).unwrap();
    println!("{}", store.report().decision.label);
    let pages = store.provision_page_region("g1", SPAN).unwrap();
    let slots = SPAN / K4 as u64;
    let half = slots / 2;
    // Find the region's offset in the container: a marker at page `half`.
    let marker: Vec<u8> = (0..K4)
        .map(|i| (i as u8) ^ 0xA5 ^ ((i >> 8) as u8))
        .collect();
    let _ = pages
        .write_durable(pages.pos(half * K4 as u64).unwrap(), &marker)
        .unwrap();
    let cpath = sdir.join(store_io::CONTAINER);
    let cf = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_DIRECT)
        .open(&cpath)
        .unwrap();
    let clen = cf.metadata().unwrap().len();
    let scan = aligned(1 << 20);
    let mut base = None;
    let mut at = 0u64;
    'find: while at < clen {
        let n = cf.read_at(scan.0, at).unwrap();
        for k in (0..n).step_by(K4) {
            if scan.0[k..k + K4] == marker[..] {
                base = Some(at + k as u64 - half * K4 as u64);
                break 'find;
            }
        }
        at += 1 << 20;
    }
    let base = base.expect("marker found");
    println!("region data at container offset {base}");
    // The raw file, made as the harness makes it.
    let rpath = dir.join("cc-raw.dat");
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
        rf.write_at(zero.0, at).unwrap();
        at += 1 << 20;
    }
    rf.sync_all().unwrap();

    let mut src = vec![0u8; K4];
    const N: usize = 6;
    let sub = store
        .submitter(store_io::submit::SubmitterConfig::default())
        .unwrap();
    let held: &'static mut store_io::submit::IoBuf = Box::leak(Box::new(sub.take_buf(K4).unwrap()));
    assert_eq!(held.as_mut_slice().len(), K4);
    let mut bufs: [&'static mut [u8]; N] = [
        aligned(K4).0,
        aligned(K4).0,
        aligned(K4).0,
        aligned(K4).0,
        held.as_mut_slice(),
        aligned(K4).0,
    ];
    let mut i_s = 0u64;
    let mut i_x = [0u64; N];
    let mut sides: [Side; N] = Default::default();
    let names = [
        "S store",
        "R raw file",
        "C raw on container",
        "F store, RWF_DSYNC proto",
        "K raw, held pool buf",
        "D raw RWF_DSYNC",
    ];
    use store_io_core::g3_probe;
    const NM: usize = g3_probe::N;
    // The store's call, mark to mark: entry to mark 0, each mark to the
    // next, the last to the return.
    let mut seg = [0f64; NM + 1];
    let mut seg_n = 0u64;
    let mut addrs = std::collections::BTreeSet::new();
    let mut run = |which: usize, until: Instant| -> (u64, Duration, [f64; 5]) {
        let mut n = 0u64;
        let mut ph = [0f64; 5];
        let t0 = Instant::now();
        while Instant::now() < until {
            let a = Instant::now();
            let m = match which {
                3 => {
                    // F: the prototype fast path (one RWF_DSYNC write, no barrier).
                    let slot = i_x[3] % half;
                    src[..8].copy_from_slice(&i_x[3].to_le_bytes());
                    g3_probe::clear();
                    g3_probe::set_fast(true);
                    let _ = pages
                        .write_durable(pages.pos(slot * K4 as u64).unwrap(), &src)
                        .unwrap();
                    g3_probe::set_fast(false);
                    i_x[3] += 1;
                    let m = g3_probe::marks();
                    [m[8].unwrap(), m[9].unwrap(), m[9].unwrap(), m[9].unwrap()]
                }
                0 => {
                    let slot = i_s % half;
                    src[..8].copy_from_slice(&i_s.to_le_bytes());
                    g3_probe::clear();
                    let _ = pages
                        .write_durable(pages.pos(slot * K4 as u64).unwrap(), &src)
                        .unwrap();
                    let b = Instant::now();
                    i_s += 1;
                    let m = g3_probe::marks();
                    let m: [Instant; NM] = core::array::from_fn(|k| m[k].expect("every mark"));
                    seg[0] += ns(a, m[0]);
                    for k in 1..NM {
                        seg[k] += ns(m[k - 1], m[k]);
                    }
                    seg[NM] += ns(m[NM - 1], b);
                    seg_n += 1;
                    let _ = addrs.insert(g3_probe::noted());
                    [m[8], m[9], m[13], m[14]]
                }
                _ => {
                    let i = i_x[which];
                    let (f, off) = if which == 2 {
                        (&cf, base + (half + 1 + i % (half - 1)) * K4 as u64)
                    } else {
                        (&rf, (i % slots) * K4 as u64)
                    };
                    src[..8].copy_from_slice(&i.to_le_bytes());
                    let mut tb = (which == 99).then(|| sub.take_buf(K4).unwrap());
                    let buf: &mut [u8] = match tb.as_mut() {
                        Some(b) => b.as_mut_slice(),
                        None => &mut *bufs[which],
                    };
                    buf.copy_from_slice(&src);
                    let m0 = Instant::now();
                    if which == 5 {
                        use std::os::fd::AsRawFd;
                        let iov = [buf.as_ptr() as usize, K4];
                        // SAFETY: one live iovec over `buf`; RWF_DSYNC is 2.
                        let n = unsafe { pwritev2(f.as_raw_fd(), &iov, 1, off as i64, 2) };
                        assert_eq!(n, K4 as isize, "pwritev2");
                    } else {
                        f.write_at(buf, off).unwrap();
                    }
                    let m1 = Instant::now();
                    drop(tb);
                    let m2 = Instant::now();
                    if which != 5 {
                        f.sync_data().unwrap();
                    }
                    let m3 = Instant::now();
                    i_x[which] += 1;
                    [m0, m1, m2, m3]
                }
            };
            let b = Instant::now();
            ph[0] += ns(a, m[0]);
            ph[1] += ns(m[0], m[1]);
            ph[2] += ns(m[1], m[2]);
            ph[3] += ns(m[2], m[3]);
            ph[4] += ns(m[3], b);
            n += 1;
        }
        (n, t0.elapsed(), ph)
    };
    // Warm-up.
    for w in 0..N {
        let _ = run(w, Instant::now() + Duration::from_millis(300));
    }
    for r in 0..rounds {
        for k in 0..N {
            let which = (k + r) % N;
            let (u0, s0) = ticks();
            let (n, d, ph) = run(which, Instant::now() + burst);
            let (u1, s1) = ticks();
            let side = &mut sides[which];
            for k in 0..5 {
                side.ph[k] += ph[k];
            }
            side.means.push(d.as_secs_f64() * 1e6 / n as f64);
            side.ops += n;
            side.user += u1 - u0;
            side.sys += s1 - s0;
        }
    }
    // A mark's own cost: two marks back to back.
    let cal = {
        let n = 200_000;
        let mut t = 0f64;
        for _ in 0..n {
            g3_probe::mark(0);
            g3_probe::mark(1);
            let m = g3_probe::marks();
            t += ns(m[0].unwrap(), m[1].unwrap());
        }
        t / f64::from(n)
    };
    let segs: Vec<String> = seg
        .iter()
        .enumerate()
        .map(|(k, x)| format!("{k}:{:.0}", x / seg_n as f64))
        .collect();
    println!(
        "store segments ns/op (to mark k; {NM} is the return), one mark costs {cal:.0} ns: {}",
        segs.join(" ")
    );
    println!(
        "store buffers used: {} distinct (first {:x?})",
        addrs.len(),
        addrs.iter().take(4).collect::<Vec<_>>()
    );
    let med = |v: &[f64]| {
        let mut v = v.to_vec();
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    let ms: Vec<f64> = sides.iter().map(|s| med(&s.means)).collect();
    for (k, s) in sides.iter().enumerate() {
        let tick_us = 1e6 / 100.0;
        println!(
            "{:<20} mean {:.3} us/op (median of {} rounds); cpu user {:.3} sys {:.3} us/op over {} ops",
            names[k],
            ms[k],
            s.means.len(),
            s.user as f64 * tick_us / s.ops as f64,
            s.sys as f64 * tick_us / s.ops as f64,
            s.ops
        );
        let p: Vec<String> =
            s.ph.iter()
                .map(|x| format!("{:.3}", x / 1e3 / s.ops as f64))
                .collect();
        println!(
            "    phases us/op: before {} | write {} | between {} | flush {} | after {}",
            p[0], p[1], p[2], p[3], p[4]
        );
    }
    // Per-round paired differences.
    let d_sr: Vec<f64> = sides[0]
        .means
        .iter()
        .zip(&sides[1].means)
        .map(|(a, b)| a - b)
        .collect();
    let d_sc: Vec<f64> = sides[0]
        .means
        .iter()
        .zip(&sides[2].means)
        .map(|(a, b)| a - b)
        .collect();
    let d_cr: Vec<f64> = sides[2]
        .means
        .iter()
        .zip(&sides[1].means)
        .map(|(a, b)| a - b)
        .collect();
    let d_mr: Vec<f64> = sides[3]
        .means
        .iter()
        .zip(&sides[1].means)
        .map(|(a, b)| a - b)
        .collect();
    let d_pr: Vec<f64> = sides[4]
        .means
        .iter()
        .zip(&sides[1].means)
        .map(|(a, b)| a - b)
        .collect();
    let d_dr: Vec<f64> = sides[5]
        .means
        .iter()
        .zip(&sides[1].means)
        .map(|(a, b)| a - b)
        .collect();
    let d_fd: Vec<f64> = sides[3]
        .means
        .iter()
        .zip(&sides[5].means)
        .map(|(a, b)| a - b)
        .collect();
    let d_sd: Vec<f64> = sides[0]
        .means
        .iter()
        .zip(&sides[5].means)
        .map(|(a, b)| a - b)
        .collect();
    println!(
        "paired medians: D-R {:.3} us, S-D {:.3} us, F-D {:.3} us; rate D/R {:.3}, F/D {:.3}",
        med(&d_dr),
        med(&d_sd),
        med(&d_fd),
        ms[1] / ms[5],
        ms[5] / ms[3]
    );
    let d_sm: Vec<f64> = sides[0]
        .means
        .iter()
        .zip(&sides[3].means)
        .map(|(a, b)| a - b)
        .collect();
    println!(
        "paired medians: S-R {:.3} us, S-C {:.3} us, C-R {:.3} us, B-R {:.3} us, K-R {:.3} us, S-B {:.3} us; rate S/R {:.3}",
        med(&d_sr),
        med(&d_sc),
        med(&d_cr),
        med(&d_mr),
        med(&d_pr),
        med(&d_sm),
        ms[1] / ms[0]
    );
    drop(pages);
    drop(store);
    let _ = std::fs::remove_dir_all(&sdir);
    let _ = std::fs::remove_file(&rpath);
}
