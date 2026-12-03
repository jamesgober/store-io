//! Probe (not committed): where a sequential read stream's throughput goes
//! against fio's QD1 1 MiB psync read. Alternates, in rounds, these sides
//! over a 256 MiB region (its bytes, for the raw sides, at the same
//! container offsets, read through an O_DIRECT descriptor of the container):
//! P1: pread 1 MiB into one buffer (fio psync QD1's shape);
//! P2: as P1, two buffers alternating;
//! P8: as P1, eight buffers rotating;
//! S: `read_stream_with`, Read class, default depth and lend (the gate's);
//! H: as S, touching each block's first word (the gate's check);
//! S1: as S, depth 1, lend 1;
//! R: `PageRegion::read` of 1 MiB into one caller buffer (a copy).
//! Per side: MB/s (median over rounds) and the thread's user and system CPU
//! per MiB.
//! Usage: g20_probe DIR ROUNDS PASSES
#![allow(
    unused_results,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation
)]

use std::alloc::{Layout, alloc_zeroed};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::time::Instant;

use store_io::{IoClass, LinuxTier, Store, StoreOptions, StreamOptions};

const MIB: usize = 1 << 20;
const K4: usize = 4096;
const SPAN: u64 = 256 << 20;
const O_DIRECT: i32 = 0o40000;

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
    (f[11].parse().unwrap(), f[12].parse().unwrap())
}

#[derive(Default)]
struct Side {
    rates: Vec<f64>,
    mib: u64,
    user: u64,
    sys: u64,
}

const NAMES: [&str; 7] = ["P1", "P2", "P8", "S", "H", "S1", "R"];

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dir = Path::new(&a[1]);
    let rounds: usize = a[2].parse().unwrap();
    let passes: usize = a[3].parse().unwrap();
    let mut o = StoreOptions {
        linux_tier: LinuxTier::Uring,
        ..StoreOptions::default()
    };
    o.trust.override_refusal = true;
    let store = Store::create(dir.join("g20-store"), o).unwrap();
    println!("{}", store.report().decision.label);
    let pages = store.provision_page_region("g20", SPAN).unwrap();
    let mut chunk = vec![0u8; MIB];
    for i in 0..SPAN / MIB as u64 {
        for (k, b) in chunk.chunks_mut(K4).enumerate() {
            b[..8].copy_from_slice(&(i * 256 + k as u64).to_le_bytes());
        }
        let _t = pages
            .write(pages.pos(i * MIB as u64).unwrap(), &chunk)
            .unwrap();
    }
    // The region's bytes in the container: find block 0's stamp.
    let cf = OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECT)
        .open(dir.join("g20-store").join(store_io::CONTAINER))
        .unwrap();
    let clen = cf.metadata().unwrap().len();
    let scan = aligned(MIB);
    let (mut base, mut at) = (None, 0u64);
    'find: while at < clen {
        let n = cf.read_at(scan.0, at).unwrap();
        for k in (0..n).step_by(K4) {
            if k + 2 * K4 <= n
                && scan.0[k..k + 8] == 0u64.to_le_bytes()
                && scan.0[k + K4..k + K4 + 8] == 1u64.to_le_bytes()
            {
                base = Some(at + k as u64);
                break 'find;
            }
        }
        at += MIB as u64;
    }
    let base = base.expect("block 0 found");
    // One extent: the last block's stamp where it should be.
    let last = aligned(K4);
    let p = last.0.as_ptr().cast_mut();
    // SAFETY: the only slice of it.
    let sl = unsafe { std::slice::from_raw_parts_mut(p, K4) };
    cf.read_at(sl, base + SPAN - K4 as u64).unwrap();
    assert_eq!(sl[..8], (SPAN / K4 as u64 - 1).to_le_bytes(), "one extent");
    println!("region data at container offset {base}");
    let bufs: Vec<Aligned> = (0..8).map(|_| aligned(MIB)).collect();
    let mut user = vec![0u8; MIB];
    let mut sides: Vec<Side> = (0..NAMES.len()).map(|_| Side::default()).collect();
    let read = StreamOptions::default().class(IoClass::Read);
    let one = read.depth(1).lend(1);
    let mut sink = 0u64;
    for r in 0..rounds {
        for j in 0..NAMES.len() {
            let s = (j + r) % NAMES.len();
            let (u0, s0) = ticks();
            let t = Instant::now();
            let mut mib = 0u64;
            for _ in 0..passes {
                match s {
                    0..=2 => {
                        let n = [1, 2, 8][s];
                        let mut off = 0u64;
                        let mut k = 0;
                        while off < SPAN {
                            let b = &bufs[k % n];
                            let p = b.0.as_ptr().cast_mut();
                            // SAFETY: one live slice at a time.
                            let sl = unsafe { std::slice::from_raw_parts_mut(p, MIB) };
                            let got = cf.read_at(sl, base + off).unwrap();
                            assert_eq!(got, MIB);
                            off += MIB as u64;
                            k += 1;
                            mib += 1;
                        }
                    }
                    3..=5 => {
                        let opts = if s == 5 { one } else { read };
                        for c in pages.read_stream_with(0..SPAN, opts).unwrap() {
                            let c = c.unwrap();
                            let bytes = c.bytes();
                            if s == 4 {
                                for blk in bytes.chunks(K4) {
                                    sink = sink.wrapping_add(u64::from(blk[0]));
                                }
                            }
                            mib += (bytes.len() / MIB) as u64;
                        }
                    }
                    _ => {
                        let mut off = 0u64;
                        while off < SPAN {
                            pages.read(pages.pos(off).unwrap(), &mut user).unwrap();
                            off += MIB as u64;
                            mib += 1;
                        }
                    }
                }
            }
            let secs = t.elapsed().as_secs_f64();
            let (u1, s1) = ticks();
            let side = &mut sides[s];
            side.rates.push(mib as f64 * MIB as f64 / secs / 1e6);
            side.mib += mib;
            side.user += u1 - u0;
            side.sys += s1 - s0;
        }
    }
    println!("sink {sink}");
    let tick_ns = 1e9 / 100.0;
    for (i, s) in sides.iter_mut().enumerate() {
        s.rates.sort_by(f64::total_cmp);
        let med = s.rates[s.rates.len() / 2];
        let (lo, hi) = (s.rates[0], s.rates[s.rates.len() - 1]);
        println!(
            "{:>3}: {med:8.0} MB/s (min {lo:.0}, max {hi:.0}); user {:.1} us/MiB, sys {:.1} us/MiB",
            NAMES[i],
            s.user as f64 * tick_ns / s.mib as f64 / 1e3,
            s.sys as f64 * tick_ns / s.mib as f64 / 1e3,
        );
    }
}
