//! What one commit of `n` random 4 KiB pages and one barrier asks of the
//! system, for store-io, fsys and plain direct writes. Prepares, prints
//! READY and waits for a line; commits `commits` times; prints DONE with its
//! times and waits for a line, so that a tracer sees only the commits.
//!
//! `ring` makes the writes store-io makes, on a ring of this program's own:
//! direct, 64 in flight unless told otherwise, one `fdatasync` once all have
//! completed. Its shapes differ in one thing each from `each`, which is how
//! store-io does it: every write its own `io_uring_enter`, `NOWAIT`, a
//! refused write made again alone.
//!
//! Usage: `batchprobe <dir> <store|fsys|raw|ring> <n> <commits> [depth]
//! [each|group|group-block|group-defer|all]`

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
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    use store_io_engine::{Store, StoreOptions};

    const PAGE: usize = 4096;
    const SPAN: u64 = 256 << 20;
    const PAGES: u64 = SPAN / PAGE as u64;

    #[repr(C, align(4096))]
    #[derive(Clone)]
    struct Page([u8; PAGE]);

    /// Writes of the `ring` system that NOWAIT refused.
    static REFUSED: AtomicU64 = AtomicU64::new(0);

    /// Refused writes so far, store-io's (its own counter) and the ring's.
    fn refused() -> u64 {
        store_io_posix::io_uring_fallbacks() + REFUSED.load(Ordering::Relaxed)
    }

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
        let mut before = 0;
        for c in 0..commits + 20 {
            if c == 20 {
                pause("READY");
                before = refused();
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
            "DONE p50_us {:.1} p99_us {:.1} refused {}",
            took[took.len() / 2],
            took[took.len() * 99 / 100],
            refused() - before
        ));
    }

    pub fn main() {
        let a: Vec<String> = std::env::args().collect();
        let dir = Path::new(&a[1]);
        let (n, count): (usize, usize) = (a[3].parse().unwrap(), a[4].parse().unwrap());
        let file = dir.join("probe.dat");
        if a[2] != "store" {
            // Direct, as the harness lays its files: a page left in the cache
            // would refuse a direct NOWAIT write.
            let f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .custom_flags(libc::O_DIRECT)
                .open(&file)
                .unwrap();
            let chunk = vec![Page([1u8; PAGE]); 256];
            for i in 0..SPAN >> 20 {
                // SAFETY: 256 pages are 1 MiB of plain bytes.
                let bytes =
                    unsafe { std::slice::from_raw_parts(chunk.as_ptr().cast::<u8>(), 1 << 20) };
                f.write_all_at(bytes, i << 20).unwrap();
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
            "ring" => {
                let f = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_DIRECT)
                    .open(&file)
                    .unwrap();
                let (depth, shape) = (a[5].parse().unwrap(), a[6].as_str());
                let mut r = ring::Ring::new(depth, matches!(shape, "group-defer" | "all"));
                commits(n, count, |at, pages| {
                    let mut order: Vec<usize> = (0..at.len()).collect();
                    order.sort_unstable_by_key(|k| at[*k]);
                    let staged: Vec<Page> = pages.to_vec();
                    r.commit(
                        &f,
                        at,
                        &staged,
                        &order,
                        shape != "each",
                        !matches!(shape, "group-block" | "all"),
                    );
                    f.sync_data().unwrap();
                });
            }
            other => panic!("{other}"),
        }
    }

    /// The least of io_uring that writes pages.
    mod ring {
        use std::fs::File;
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::FileExt as _;
        use std::sync::atomic::{AtomicU32, Ordering};

        use super::{PAGE, Page};

        const SUBMIT_ALL: u32 = 1 << 7;
        const SINGLE_ISSUER: u32 = 1 << 12;
        const DEFER_TASKRUN: u32 = 1 << 13;
        const GETEVENTS: u32 = 1;
        const OP_WRITE: u8 = 23;

        /// `struct io_uring_sqe`, as a write uses it.
        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct Sqe {
            opcode: u8,
            flags: u8,
            ioprio: u16,
            fd: i32,
            off: u64,
            addr: u64,
            len: u32,
            rw_flags: i32,
            user_data: u64,
            rest: [u64; 3],
        }

        pub struct Ring {
            fd: i32,
            sq: *mut u8,
            cq: *mut u8,
            sqes: *mut Sqe,
            p: [u32; 30],
            depth: usize,
        }

        impl Ring {
            pub fn new(depth: usize, defer: bool) -> Self {
                // struct io_uring_params: 10 words, then the offsets of the
                // submission and the completion ring, 10 words each.
                let mut p = [0u32; 30];
                p[2] = SUBMIT_ALL
                    | if defer {
                        SINGLE_ISSUER | DEFER_TASKRUN
                    } else {
                        0
                    };
                let map = |fd: i32, len: usize, off: i64| {
                    // SAFETY: a new shared mapping of the ring, checked.
                    let m = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            len,
                            libc::PROT_READ | libc::PROT_WRITE,
                            libc::MAP_SHARED | libc::MAP_POPULATE,
                            fd,
                            off,
                        )
                    };
                    assert!(m != libc::MAP_FAILED);
                    m.cast::<u8>()
                };
                // SAFETY: `p` is as large as the kernel's structure (120).
                let fd = unsafe {
                    libc::syscall(
                        libc::SYS_io_uring_setup,
                        depth as libc::c_long,
                        p.as_mut_ptr(),
                    )
                } as i32;
                assert!(fd >= 0, "{}", std::io::Error::last_os_error());
                let (sq_n, cq_n) = (p[0] as usize, p[1] as usize);
                Self {
                    fd,
                    sq: map(fd, p[16] as usize + sq_n * 4, 0),
                    cq: map(fd, p[25] as usize + cq_n * 16, 0x0800_0000),
                    sqes: map(fd, sq_n * 64, 0x1000_0000).cast(),
                    p,
                    depth,
                }
            }

            fn word(base: *mut u8, off: u32) -> &'static AtomicU32 {
                // SAFETY: an aligned word of a mapping that is never undone.
                unsafe { &*base.add(off as usize).cast::<AtomicU32>() }
            }

            fn enter(&self, submit: u32, wait: u32) {
                // SAFETY: a ring of this program; its buffers outlive it.
                let r = unsafe {
                    libc::syscall(
                        libc::SYS_io_uring_enter,
                        self.fd as libc::c_long,
                        submit as libc::c_long,
                        wait as libc::c_long,
                        (if wait > 0 { GETEVENTS } else { 0 }) as libc::c_long,
                        std::ptr::null::<u8>(),
                        0 as libc::c_long,
                    )
                };
                assert!(r == submit as libc::c_long, "{r}");
            }

            pub fn commit(
                &mut self,
                f: &File,
                at: &[u64],
                pages: &[Page],
                order: &[usize],
                group: bool,
                nowait: bool,
            ) {
                let sq_tail = Self::word(self.sq, self.p[11]);
                let sq_mask = Self::word(self.sq, self.p[12]).load(Ordering::Relaxed);
                let cq_head = Self::word(self.cq, self.p[20]);
                let cq_tail = Self::word(self.cq, self.p[21]);
                let cq_mask = Self::word(self.cq, self.p[22]).load(Ordering::Relaxed);
                let (mut next, mut flying, mut done) = (0, 0, 0);
                while done < order.len() {
                    let mut pushed = 0;
                    while next < order.len() && flying < self.depth {
                        let k = order[next];
                        let tail = sq_tail.load(Ordering::Relaxed);
                        let slot = tail & sq_mask;
                        // SAFETY: a free entry (`flying` < depth) of ours.
                        unsafe {
                            self.sqes.add(slot as usize).write(Sqe {
                                opcode: OP_WRITE,
                                fd: f.as_raw_fd(),
                                off: at[k],
                                addr: pages[k].0.as_ptr() as u64,
                                len: PAGE as u32,
                                rw_flags: if nowait { libc::RWF_NOWAIT } else { 0 },
                                user_data: k as u64,
                                ..Sqe::default()
                            });
                        }
                        Self::word(self.sq, self.p[16] + slot * 4).store(slot, Ordering::Relaxed);
                        sq_tail.store(tail.wrapping_add(1), Ordering::Release);
                        next += 1;
                        flying += 1;
                        if group {
                            pushed += 1;
                        } else {
                            self.enter(1, 0);
                        }
                    }
                    let mut head = cq_head.load(Ordering::Relaxed);
                    if pushed > 0 || cq_tail.load(Ordering::Acquire) == head {
                        self.enter(pushed, 1);
                    }
                    let end = cq_tail.load(Ordering::Acquire);
                    while head != end {
                        // SAFETY: an entry the kernel published: user data,
                        // then the result.
                        let (ud, res) = unsafe {
                            let c = self
                                .cq
                                .add(self.p[25] as usize + (head & cq_mask) as usize * 16);
                            (c.cast::<u64>().read(), c.add(8).cast::<i32>().read())
                        };
                        if res != PAGE as i32 {
                            assert!(res == -libc::EAGAIN || res == -libc::EOPNOTSUPP, "{res}");
                            let _n = super::REFUSED.fetch_add(1, Ordering::Relaxed);
                            f.write_all_at(&pages[ud as usize].0, at[ud as usize])
                                .unwrap();
                        }
                        head = head.wrapping_add(1);
                        flying -= 1;
                        done += 1;
                    }
                    cq_head.store(head, Ordering::Release);
                }
            }
        }
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    probe::main();
}
