//! Probe (not committed): where a QD1 4 KiB durable write's time goes,
//! step by step (cycle stamps), beside the raw primitive's (copy, pwrite,
//! fdatasync on an O_DIRECT file), alternated in rounds.
//! Usage: g3_steps DIR ROUNDS BURST_MS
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
use store_io_buf::g3_stamp as st;

const K4: usize = 4096;
const SPAN: u64 = 256 << 20;
const O_DIRECT: i32 = 0o40000;

const STEPS: [(usize, &str); 20] = [
    (0, "write_entry (clock)"),
    (1, "write: pass, ready, check, ctx"),
    (15, "thread_hint"),
    (16, "claim slot"),
    (17, "copy into slot (fill, real)"),
    (18, "again, page 0 (out-of-line fn)"),
    (2, "slot page 1, never written out"),
    (19, "heap scratch (out-of-line fn)"),
    (3, "before_issue + note_commit"),
    (4, "pwrite (perform_write)"),
    (5, "settle performed + sample"),
    (6, "settle_pumped + ticket"),
    (7, "sync_through checks"),
    (8, "barrier entry to leading"),
    (9, "fdatasync (perform_flush)"),
    (10, "barrier release + return"),
    (11, "receipt"),
    (12, "raw: copy"),
    (13, "raw: pwrite"),
    (14, "raw: fdatasync"),
];

fn aligned(n: usize) -> &'static mut [u8] {
    let l = Layout::from_size_align(n, 4096).unwrap();
    // SAFETY: non-zero size; leaked for the process's life.
    unsafe { std::slice::from_raw_parts_mut(alloc_zeroed(l), n) }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dir = Path::new(&a[1]);
    let rounds: usize = a[2].parse().unwrap();
    let burst = Duration::from_millis(a[3].parse().unwrap());
    let mut o = StoreOptions::default();
    o.trust.override_refusal = true;
    let sdir = dir.join("g3s-store");
    let store = Store::create(&sdir, o).unwrap();
    println!("{}", store.report().decision.label);
    let pages = store.provision_page_region("g1", SPAN).unwrap();
    let slots = SPAN / K4 as u64;
    let rpath = dir.join("g3s-raw.dat");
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
    let mut i = [0u64; 2];
    let mut run = |which: usize, until: Instant| {
        while Instant::now() < until {
            let k = i[which];
            src[..8].copy_from_slice(&k.to_le_bytes());
            if which == 0 {
                st::begin();
                rbuf.copy_from_slice(&src);
                st::stamp(12);
                st::note("raw", rbuf.as_ptr() as usize, src.as_ptr() as usize);
                st::begin();
                rf.write_at(rbuf, (k % slots) * K4 as u64).unwrap();
                st::stamp(13);
                rf.sync_data().unwrap();
                st::stamp(14);
            } else {
                st::begin();
                let _ = pages
                    .write_durable(pages.pos((k % slots) * K4 as u64).unwrap(), &src)
                    .unwrap();
            }
            i[which] += 1;
        }
        st::off();
    };
    for w in 0..2 {
        run(w, Instant::now() + Duration::from_millis(300));
    }
    let _ = st::take();
    let (c0, t0) = (st::now(), Instant::now());
    for r in 0..rounds {
        for k in 0..2 {
            run((k + r) % 2, Instant::now() + burst);
        }
    }
    let ghz = (st::now() - c0) as f64 / t0.elapsed().as_nanos() as f64;
    let got = st::take();
    println!(
        "TSC {ghz:.3} GHz; raw ops {}, store ops {}",
        got[14].1, got[11].1
    );
    let (mut s_sum, mut r_sum) = (0.0, 0.0);
    for (idx, name) in STEPS {
        let (cy, n) = got[idx];
        let per = if n == 0 {
            0.0
        } else {
            cy as f64 / n as f64 / ghz
        };
        if (12..15).contains(&idx) {
            r_sum += per;
        } else {
            s_sum += per;
        }
        println!("  {idx:>2} {name:<34} {per:9.1} ns  (n {n})");
    }
    println!(
        "store {s_sum:.1} ns, raw {r_sum:.1} ns, over {:.1} ns",
        s_sum - r_sum
    );
    drop(pages);
    drop(store);
    let _ = std::fs::remove_dir_all(&sdir);
    let _ = std::fs::remove_file(&rpath);
}
