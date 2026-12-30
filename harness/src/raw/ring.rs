//! A batch of direct writes on an io_uring ring of the harness's own: the
//! floor a page batch is held against. Not store-io's ring, so that a fault
//! there cannot hide in both sides of a comparison.
//!
//! The plain way to write a batch: every entry that fits is handed over with
//! one `io_uring_enter`, which also waits for the next completion. No flag
//! that asks the kernel not to block.

use std::io;
use std::mem::ManuallyDrop;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::aligned::AlignedBuf;

/// Submit the rest of a batch if one entry is refused.
const SETUP_SUBMIT_ALL: u32 = 1 << 7;
const ENTER_GETEVENTS: u32 = 1;
const OP_WRITE: u8 = 23;
const OFF_SQ: libc::off_t = 0;
const OFF_CQ: libc::off_t = 0x0800_0000;
const OFF_SQES: libc::off_t = 0x1000_0000;

/// `struct io_uring_sqe`, as far as a write uses it.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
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

/// `struct io_uring_cqe`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Cqe {
    user_data: u64,
    res: i32,
    flags: u32,
}

/// One mapping of the ring.
#[derive(Debug)]
struct Map {
    at: *mut u8,
    len: usize,
}

impl Map {
    fn new(fd: RawFd, len: usize, off: libc::off_t) -> io::Result<Self> {
        // SAFETY: a new shared mapping at an address the kernel chooses; the
        // result is checked.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                fd,
                off,
            )
        };
        if at == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { at: at.cast(), len })
    }

    fn word(&self, off: u32) -> &AtomicU32 {
        debug_assert!(off as usize + 4 <= self.len);
        // SAFETY: `off` is one the kernel gave for a 32-bit word inside this
        // mapping, which lives as long as `self`.
        unsafe { &*self.at.add(off as usize).cast::<AtomicU32>() }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: this mapping, made in `new`, used by nothing after this.
        let _ = unsafe { libc::munmap(self.at.cast(), self.len) };
    }
}

/// A ring and the staging buffer its writes are made from.
pub struct BatchRing {
    fd: RawFd,
    sq: Map,
    cq: Map,
    sqes: Map,
    /// `struct io_uring_params` as 32-bit words: ten of its own, ten of the
    /// submission ring's offsets, ten of the completion ring's.
    p: [u32; 30],
    depth: usize,
    page: usize,
    /// Freed only when the kernel holds none of it.
    staged: ManuallyDrop<AlignedBuf>,
    in_flight: usize,
}

impl BatchRing {
    /// A ring that keeps `depth` writes in flight, with room for `pages`
    /// pages of `page` bytes.
    ///
    /// # Errors
    ///
    /// The kernel refused the ring or a mapping.
    pub fn new(depth: u32, pages: usize, page: usize) -> io::Result<Self> {
        let mut p = [0u32; 30];
        p[2] = SETUP_SUBMIT_ALL;
        // SAFETY: `p` has the size (120 bytes) and alignment of the
        // structure the kernel reads and fills.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_io_uring_setup,
                libc::c_long::from(depth),
                p.as_mut_ptr(),
            )
        };
        let fd = RawFd::try_from(fd)
            .ok()
            .filter(|fd| *fd >= 0)
            .ok_or_else(io::Error::last_os_error)?;
        let maps = || -> io::Result<[Map; 3]> {
            Ok([
                Map::new(fd, p[16] as usize + p[0] as usize * 4, OFF_SQ)?,
                Map::new(
                    fd,
                    p[25] as usize + p[1] as usize * size_of::<Cqe>(),
                    OFF_CQ,
                )?,
                Map::new(fd, p[0] as usize * size_of::<Sqe>(), OFF_SQES)?,
            ])
        };
        let [sq, cq, sqes] = match maps() {
            Ok(m) => m,
            Err(e) => {
                // SAFETY: a descriptor of ours, used by nothing else.
                let _ = unsafe { libc::close(fd) };
                return Err(e);
            }
        };
        Ok(Self {
            fd,
            sq,
            cq,
            sqes,
            p,
            depth: depth as usize,
            page,
            staged: ManuallyDrop::new(AlignedBuf::zeroed(pages * page)),
            in_flight: 0,
        })
    }

    /// Where page `k` of the next batch is staged.
    pub fn page_mut(&mut self, k: usize) -> &mut [u8] {
        &mut self.staged.as_mut_slice()[k * self.page..(k + 1) * self.page]
    }

    /// Writes staged page `k` at `at[k]` of `fd` for each `k`, in the order
    /// of the offsets, and waits for all of them. No flush.
    ///
    /// # Errors
    ///
    /// The first write refused or cut short, once none is in flight; or the
    /// ring could not be entered.
    pub fn write_all(&mut self, fd: RawFd, at: &[u64]) -> io::Result<()> {
        let mut order: Vec<usize> = (0..at.len()).collect();
        order.sort_unstable_by_key(|k| at[*k]);
        let sq_mask = self.sq.word(self.p[12]).load(Ordering::Relaxed);
        let cq_mask = self.cq.word(self.p[22]).load(Ordering::Relaxed);
        let mut todo = order.into_iter();
        let mut failed = None;
        loop {
            let mut pushed = 0u32;
            while failed.is_none() && self.in_flight < self.depth {
                let Some(k) = todo.next() else { break };
                let data = &self.staged.as_slice()[k * self.page..(k + 1) * self.page];
                let tail = self.sq.word(self.p[11]);
                let t = tail.load(Ordering::Relaxed);
                let slot = t & sq_mask;
                let sqe = Sqe {
                    opcode: OP_WRITE,
                    fd,
                    off: at[k],
                    addr: data.as_ptr() as u64,
                    len: self.page as u32,
                    user_data: k as u64,
                    ..Sqe::default()
                };
                // SAFETY: the entry is free (fewer than `depth` are in
                // flight, and all pushed ones have been taken) and inside
                // the mapping (`slot` is masked).
                unsafe { self.sqes.at.cast::<Sqe>().add(slot as usize).write(sqe) };
                self.sq
                    .word(self.p[16] + slot * 4)
                    .store(slot, Ordering::Relaxed);
                tail.store(t.wrapping_add(1), Ordering::Release);
                self.in_flight += 1;
                pushed += 1;
            }
            if self.in_flight == 0 {
                return failed.map_or(Ok(()), Err);
            }
            self.enter(pushed)?;
            let head = self.cq.word(self.p[20]);
            let end = self.cq.word(self.p[21]).load(Ordering::Acquire);
            let mut h = head.load(Ordering::Relaxed);
            while h != end {
                let slot = (h & cq_mask) as usize;
                // SAFETY: an entry the kernel published (`h` before the tail
                // read with Acquire), inside the mapping.
                let c = unsafe {
                    self.cq
                        .at
                        .add(self.p[25] as usize)
                        .cast::<Cqe>()
                        .add(slot)
                        .read()
                };
                self.in_flight -= 1;
                if c.res < 0 {
                    failed = failed.or(Some(io::Error::from_raw_os_error(-c.res)));
                } else if c.res as usize != self.page {
                    failed =
                        failed.or_else(|| Some(io::Error::new(io::ErrorKind::WriteZero, "short")));
                }
                h = h.wrapping_add(1);
            }
            head.store(h, Ordering::Release);
        }
    }

    /// Hands over `pushed` entries and waits for one completion.
    fn enter(&self, pushed: u32) -> io::Result<()> {
        let mut left = pushed;
        loop {
            // SAFETY: a ring of ours; the buffers its entries name are not
            // freed while one is in flight (`Drop`).
            let n = unsafe {
                libc::syscall(
                    libc::SYS_io_uring_enter,
                    libc::c_long::from(self.fd),
                    libc::c_long::from(left),
                    1 as libc::c_long,
                    libc::c_long::from(ENTER_GETEVENTS),
                    std::ptr::null::<libc::c_void>(),
                    0 as libc::c_long,
                )
            };
            match u32::try_from(n) {
                Ok(n) if n >= left => return Ok(()),
                Ok(n) => left -= n,
                Err(_) => {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
            }
        }
    }
}

impl Drop for BatchRing {
    fn drop(&mut self) {
        if self.in_flight == 0 {
            // SAFETY: dropped once, here; the kernel holds none of it.
            unsafe { ManuallyDrop::drop(&mut self.staged) };
        }
        // Else a failed entry left writes behind: their buffer is leaked.
        // SAFETY: a descriptor of ours, used by nothing after this.
        let _ = unsafe { libc::close(self.fd) };
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::os::fd::AsRawFd as _;

    use super::*;

    /// Every page lands at its own offset, for batches under, at and over
    /// the depth, and a refused write is reported.
    #[test]
    fn test_a_batch_writes_each_page_at_its_offset() {
        let path = std::env::temp_dir().join(format!("sio-ring-{}", std::process::id()));
        let f = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        for n in [1usize, 8, 9, 100] {
            f.set_len(4096 * 200).unwrap();
            let mut r = BatchRing::new(8, n, 4096).unwrap();
            // Offsets that are neither sorted nor adjacent.
            let at: Vec<u64> = (0..n).map(|k| ((k * 37 + 5) % 200) as u64 * 4096).collect();
            for k in 0..n {
                r.page_mut(k).fill(k as u8 + 1);
            }
            r.write_all(f.as_raw_fd(), &at).unwrap();
            assert_eq!(r.in_flight, 0);
            let all = std::fs::read(&path).unwrap();
            for (k, o) in at.iter().enumerate() {
                let got = &all[*o as usize..*o as usize + 4096];
                assert!(got.iter().all(|b| *b == k as u8 + 1), "page {k} of {n}");
            }
            let read_only = std::fs::File::open(&path).unwrap();
            let e = r.write_all(read_only.as_raw_fd(), &at).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::EBADF));
            assert_eq!(r.in_flight, 0);
            // The ring still works after a failure.
            r.write_all(f.as_raw_fd(), &at).unwrap();
        }
        std::fs::remove_file(&path).unwrap();
    }
}
