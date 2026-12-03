//! Probe (not committed): does the memory a 4 KiB O_DIRECT durable write
//! comes from change its cost? The raw primitive (copy, pwrite, fdatasync)
//! from buffers in differently made memory, alternated in rounds, each
//! step cycle-stamped.
//! H: the heap (alloc_zeroed, 4 KiB aligned: G1's raw side);
//! A: an anonymous 4 MiB mapping with MADV_DONTFORK (store-io's arena);
//! P: the same, no advice;
//! N: as A, with MADV_NOHUGEPAGE;
//! S: as A, 64 KiB (below a huge page).
//! Usage: g3_mem DIR ROUNDS BURST_MS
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

use store_io_buf::g3_stamp as st;

const K4: usize = 4096;
const SPAN: u64 = 256 << 20;
const O_DIRECT: i32 = 0o40000;
const NAMES: [&str; 5] = ["H", "A", "P", "N", "S"];

fn heap(n: usize) -> &'static mut [u8] {
    let l = Layout::from_size_align(n, 4096).unwrap();
    // SAFETY: non-zero size; leaked for the process's life.
    unsafe { std::slice::from_raw_parts_mut(alloc_zeroed(l), n) }
}

fn mapped(len: usize, advice: &[i32]) -> &'static mut [u8] {
    // SAFETY: a fresh anonymous mapping, leaked.
    unsafe {
        let p = libc::mmap(
            core::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        assert!(p != libc::MAP_FAILED);
        for &a in advice {
            libc::madvise(p, len, a);
        }
        // A slot in the middle, as a pool's buffer would be.
        let at = (len / 2) & !(K4 - 1);
        std::slice::from_raw_parts_mut(p.cast::<u8>().add(at), K4)
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dir = Path::new(&a[1]);
    let rounds: usize = a[2].parse().unwrap();
    let burst = Duration::from_millis(a[3].parse().unwrap());
    for f in ["enabled", "defrag"] {
        let p = format!("/sys/kernel/mm/transparent_hugepage/{f}");
        println!(
            "THP {f}: {}",
            std::fs::read_to_string(p).unwrap_or_default().trim()
        );
    }
    let rpath = dir.join("g3m-raw.dat");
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
    let zero = heap(1 << 20);
    let mut at = 0;
    while at < SPAN {
        rf.write_at(zero, at).unwrap();
        at += 1 << 20;
    }
    rf.sync_all().unwrap();
    let bufs: Vec<&'static mut [u8]> = vec![
        heap(K4),
        mapped(4 << 20, &[libc::MADV_DONTFORK]),
        mapped(4 << 20, &[]),
        mapped(4 << 20, &[libc::MADV_DONTFORK, libc::MADV_NOHUGEPAGE]),
        mapped(64 << 10, &[libc::MADV_DONTFORK]),
    ];
    let mut bufs = bufs;
    let n = bufs.len();
    let slots = SPAN / K4 as u64;
    let mut src = vec![0u8; K4];
    let mut k = 0u64;
    let mut run = |which: usize, bufs: &mut Vec<&'static mut [u8]>, until: Instant| {
        while Instant::now() < until {
            src[..8].copy_from_slice(&k.to_le_bytes());
            let b = &mut *bufs[which];
            st::begin();
            b.copy_from_slice(&src);
            st::stamp(3 * which);
            rf.write_at(b, (k % slots) * K4 as u64).unwrap();
            st::stamp(3 * which + 1);
            rf.sync_data().unwrap();
            st::stamp(3 * which + 2);
            k += 1;
        }
        st::off();
    };
    for w in 0..n {
        run(w, &mut bufs, Instant::now() + Duration::from_millis(200));
    }
    let _ = st::take();
    let (c0, t0) = (st::now(), Instant::now());
    for r in 0..rounds {
        for j in 0..n {
            run((j + r) % n, &mut bufs, Instant::now() + burst);
        }
    }
    let ghz = (st::now() - c0) as f64 / t0.elapsed().as_nanos() as f64;
    let got = st::take();
    let smaps = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
    let huge: Vec<&str> = smaps.lines().filter(|l| l.contains("AnonHuge")).collect();
    println!("TSC {ghz:.3} GHz; {}", huge.join(" "));
    let ns = |i: usize| {
        let (c, n) = got[i];
        if n == 0 {
            0.0
        } else {
            c as f64 / n as f64 / ghz
        }
    };
    for (w, name) in NAMES.iter().enumerate() {
        let (c, p, f) = (ns(3 * w), ns(3 * w + 1), ns(3 * w + 2));
        println!(
            "  {name}: copy {c:7.1}  pwrite {p:8.1}  fdatasync {f:8.1}  total {:8.1} ns (n {})",
            c + p + f,
            got[3 * w].1
        );
    }
    let _ = std::fs::remove_file(&rpath);
}
