//! What one commit of `n` random 4 KiB pages and one barrier asks of the
//! system, for store-io, fsys and plain direct writes. Prepares, prints
//! READY and waits for a line; commits `commits` times; prints DONE with its
//! times and waits for a line, so that a tracer sees only the commits.
//!
//! Usage: `batchprobe <dir> <store|fsys|raw> <n> <commits> [queue depth]`

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::cast_precision_loss
)]

#[cfg(target_os = "linux")]
mod probe {
    use std::io::Write as _;
    use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
    use std::path::Path;
    use std::time::Instant;

    use store_io_engine::{Store, StoreOptions};

    const PAGE: usize = 4096;
    const SPAN: u64 = 256 << 20;
    const PAGES: u64 = SPAN / PAGE as u64;

    #[repr(C, align(4096))]
    #[derive(Clone)]
    struct Page([u8; PAGE]);

    fn pause(what: &str) {
        println!("{what}");
        std::io::stdout().flush().unwrap();
        let mut line = String::new();
        let _read = std::io::stdin().read_line(&mut line).unwrap();
    }

    fn commits(n: usize, commits: usize, mut one: impl FnMut(&[u64], &[Page])) {
        let mut x = 0x9E37_79B9_7F4A_7C15_u64 ^ n as u64;
        let mut pages = vec![Page([0u8; PAGE]); n];
        let mut mark = vec![usize::MAX; PAGES as usize];
        let mut at = Vec::with_capacity(n);
        let mut took = Vec::with_capacity(commits);
        for c in 0..commits + 20 {
            if c == 20 {
                pause("READY");
            }
            at.clear();
            while at.len() < n {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let p = x % PAGES;
                if mark[p as usize] != c {
                    mark[p as usize] = c;
                    at.push(p * PAGE as u64);
                }
            }
            for (k, p) in pages.iter_mut().enumerate() {
                p.0.fill((c + k) as u8);
            }
            let t = Instant::now();
            one(&at, &pages);
            if c >= 20 {
                took.push(t.elapsed().as_nanos() as f64 / 1000.0);
            }
        }
        took.sort_by(f64::total_cmp);
        pause(&format!(
            "DONE p50_us {:.1} p99_us {:.1}",
            took[took.len() / 2],
            took[took.len() * 99 / 100]
        ));
    }

    pub fn main() {
        let a: Vec<String> = std::env::args().collect();
        let dir = Path::new(&a[1]);
        let (n, count): (usize, usize) = (a[3].parse().unwrap(), a[4].parse().unwrap());
        let file = dir.join("probe.dat");
        if a[2] != "store" {
            let f = std::fs::File::create(&file).unwrap();
            let chunk = vec![1u8; 1 << 20];
            for i in 0..SPAN >> 20 {
                f.write_all_at(&chunk, i << 20).unwrap();
            }
            f.sync_all().unwrap();
        }
        match a[2].as_str() {
            "store" => {
                let mut o = StoreOptions::default();
                o.trust.override_refusal = true;
                if let Some(d) = a.get(5) {
                    o = o.with_queue_depth(d.parse().unwrap());
                }
                let p =
                    store_io_posix::PosixPlatform::with_tier(store_io_platform::LinuxTier::Uring)
                        .unwrap();
                let s = Store::create(p, &dir.join("probe-store"), o).unwrap();
                let r = s.provision_page_region("w4", SPAN).unwrap();
                let mut b = r.batch();
                commits(n, count, |at, pages| {
                    for (o, p) in at.iter().zip(pages) {
                        b.write(r.pos(*o).unwrap(), &p.0).unwrap();
                    }
                    let _receipt = b.commit().unwrap();
                });
            }
            "fsys" => {
                let h = fsys::builder().build().unwrap();
                commits(n, count, |at, pages| {
                    for (o, p) in at.iter().zip(pages) {
                        h.write_at(&file, *o, &p.0).unwrap();
                    }
                    h.sync(&file).unwrap();
                });
            }
            "raw" => {
                let f = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_DIRECT)
                    .open(&file)
                    .unwrap();
                commits(n, count, |at, pages| {
                    for (o, p) in at.iter().zip(pages) {
                        f.write_all_at(&p.0, *o).unwrap();
                    }
                    f.sync_data().unwrap();
                });
            }
            other => panic!("{other}"),
        }
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    probe::main();
}
