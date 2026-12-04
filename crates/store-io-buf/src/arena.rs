//! Page-aligned memory for I/O buffers, mapped once and never reallocated.
//!
//! - **Linux and macOS**: an anonymous private `mmap`. On Linux the mapping is
//!   marked `MADV_DONTFORK`: if the process forks while a direct I/O is in
//!   flight, a shared copy-on-write page can receive the device's data in the
//!   wrong process (open(2), "O_DIRECT" notes). Where huge pages are taken
//!   ([`Arena::advise_huge`]: Linux 6.1 or later, 4 KiB base pages and
//!   2 MiB transparent huge pages), an arena of 2 MiB or more is mapped
//!   2 MiB-aligned, so the part its owner advises is whole huge pages
//!   (D-193).
//! - **Windows**: `VirtualAlloc(MEM_RESERVE | MEM_COMMIT)`.
//! - **Miri**: the global allocator with the same alignment, so the pool's
//!   pointer logic is checked under Miri.
//!
//! The arena hands out raw pointers into itself; the pool guarantees that each
//! slot is owned by at most one [`crate::IoBuf`] at a time.

use core::ptr::NonNull;

/// An owned, page-aligned, zero-initialised memory mapping.
pub struct Arena {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: the arena is plain memory with no thread affinity. Access to its
// bytes is partitioned into slots by the pool (or a `Slots` set), and each
// slot is reachable only through the single `IoBuf` (or claimed `Slot`) that
// owns it, which keeps the arena alive while it does (an `IoBuf` holds the
// pool; a `Slot` borrows its set).
unsafe impl Send for Arena {}
// SAFETY: as above; shared references to the arena only read its base pointer
// and length.
unsafe impl Sync for Arena {}

/// Protections applied to a sensitive arena.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Protection {
    /// Pages are locked in RAM (`mlock` / `VirtualLock`): never written to swap.
    pub locked: bool,
    /// Pages are excluded from kernel core dumps (`MADV_DONTDUMP`).
    pub excluded_from_dumps: bool,
}

/// Mapping the arena failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArenaError {
    /// Raw OS error code (errno or Win32), 0 if the size was invalid.
    pub code: i32,
}

impl Arena {
    /// Maps `len` bytes (rounded up to the page size by the OS), zero-filled
    /// and aligned to at least 4096 bytes.
    ///
    /// # Errors
    ///
    /// [`ArenaError`] if `len` is zero or the mapping fails.
    pub fn new(len: usize) -> Result<Self, ArenaError> {
        if len == 0 {
            return Err(ArenaError { code: 0 });
        }
        let ptr = sys::map(len)?;
        Ok(Self { ptr, len })
    }

    /// Base pointer of the mapping.
    #[inline]
    #[must_use]
    pub fn base(&self) -> NonNull<u8> {
        self.ptr
    }

    /// Length in bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Locks the arena in RAM and excludes it from core dumps where the OS
    /// allows it (sensitive buffers: keys, plaintext). Best-effort: returns
    /// which protections were applied.
    #[must_use]
    pub fn protect_sensitive(&self) -> Protection {
        sys::protect(self.ptr, self.len)
    }

    /// Advises the whole 2 MiB pages of the arena at or past byte `from`
    /// `MADV_HUGEPAGE` (D-193), so the kernel may back them with transparent
    /// huge pages (its THP mode `madvise` or `always`): a direct transfer
    /// through a buffer there is handled as one large folio rather than
    /// many small pages, and copies into and out of it miss the TLB less.
    /// The bytes are the same either way. For buffers of bulk transfers:
    /// a first use there may fault in, and with THP defrag `madvise` first
    /// compact memory for, a whole zeroed 2 MiB page, and a 2 MiB page
    /// touched anywhere is resident whole.
    ///
    /// Only on Linux 6.1 or later (earlier kernels could collapse a huge
    /// page under a direct I/O pinned by GUP-fast, fixed in 6.1) with
    /// 4 KiB base pages and 2 MiB transparent huge pages; elsewhere
    /// nothing is advised. Returns whether any range was advised.
    pub fn advise_huge(&self, from: usize) -> bool {
        sys::advise_huge(self.ptr, self.len, from)
    }

    /// Whether the arena is empty (never true for a constructed arena).
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        // SAFETY: `ptr`/`len` come from the matching `sys::map` call, the
        // arena owns the mapping, and every `IoBuf` holds an `Arc` to the pool
        // that owns this arena, so no slot is still in use.
        unsafe { sys::unmap(self.ptr, self.len) };
    }
}

#[cfg(miri)]
mod sys {
    use super::{ArenaError, NonNull};
    use std::alloc::{Layout, alloc_zeroed, dealloc};

    fn layout(len: usize) -> Result<Layout, ArenaError> {
        Layout::from_size_align(len, 4096).map_err(|_| ArenaError { code: 0 })
    }

    pub(super) fn map(len: usize) -> Result<NonNull<u8>, ArenaError> {
        let l = layout(len)?;
        // SAFETY: `l` has a non-zero size.
        NonNull::new(unsafe { alloc_zeroed(l) }).ok_or(ArenaError { code: 12 })
    }

    pub(super) fn protect(_ptr: NonNull<u8>, _len: usize) -> super::Protection {
        super::Protection::default()
    }

    pub(super) fn advise_huge(_ptr: NonNull<u8>, _len: usize, _from: usize) -> bool {
        false
    }

    /// # Safety
    ///
    /// `ptr` and `len` must come from `map`.
    pub(super) unsafe fn unmap(ptr: NonNull<u8>, len: usize) {
        if let Ok(l) = layout(len) {
            // SAFETY: allocated by `map` with the same layout (caller contract).
            unsafe { dealloc(ptr.as_ptr(), l) };
        }
    }
}

#[cfg(all(unix, not(miri)))]
mod sys {
    use super::{ArenaError, NonNull};

    /// The transparent huge page taken (D-193): the kernel's must be this
    /// size ([`thp_pages_huge`]), as on x86-64, AArch64 and RISC-V with
    /// 4 KiB base pages.
    #[cfg(target_os = "linux")]
    pub(crate) const HUGE: usize = 2 << 20;

    pub(super) fn map(len: usize) -> Result<NonNull<u8>, ArenaError> {
        #[cfg(target_os = "linux")]
        if len >= HUGE && huge_ok() {
            if let Some(p) = map_aligned(len) {
                return Ok(p);
            }
        }
        // SAFETY: a fresh anonymous private mapping; no existing memory is
        // touched. Arguments follow mmap(2).
        let p = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(ArenaError { code: errno() });
        }
        dont_fork(p, len);
        NonNull::new(p.cast::<u8>()).ok_or(ArenaError { code: 0 })
    }

    /// Whether huge pages are taken here: 4 KiB base pages (the arena
    /// rounds to them), Linux 6.1 or later and 2 MiB transparent huge
    /// pages. Asked once.
    #[cfg(target_os = "linux")]
    pub(crate) fn huge_ok() -> bool {
        use core::sync::atomic::{AtomicU8, Ordering};
        static OK: AtomicU8 = AtomicU8::new(0);
        match OK.load(Ordering::Relaxed) {
            1 => true,
            2 => false,
            _ => {
                let ok = page_size() == 4096 && kernel_at_least(6, 1) && thp_pages_huge();
                OK.store(if ok { 1 } else { 2 }, Ordering::Relaxed);
                ok
            }
        }
    }

    /// Whether the kernel has transparent huge pages and they are `HUGE`
    /// bytes (`hpage_pmd_size`: absent where it is built without them;
    /// 4 MiB on i686 without PAE, 1 MiB on s390x).
    #[cfg(target_os = "linux")]
    pub(crate) fn thp_pages_huge() -> bool {
        std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/hpage_pmd_size")
            .is_ok_and(|s| s.trim().parse::<usize>() == Ok(HUGE))
    }

    /// The base page size.
    #[cfg(target_os = "linux")]
    fn page_size() -> usize {
        // SAFETY: sysconf reads a constant of the system.
        usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(0)
    }

    /// Whether the running kernel's release is `major.minor` or later
    /// (`uname`); a release it cannot read is not.
    #[cfg(target_os = "linux")]
    fn kernel_at_least(major: u32, minor: u32) -> bool {
        // SAFETY: an all-zero `utsname` is a valid value of a plain C struct.
        let mut u: libc::utsname = unsafe { core::mem::zeroed() };
        // SAFETY: `u` is a valid, writable `utsname`.
        if unsafe { libc::uname(&raw mut u) } != 0 {
            return false;
        }
        let release: Vec<u8> = u
            .release
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| u8::from_ne_bytes(c.to_ne_bytes()))
            .collect();
        release_at_least(&release, major, minor)
    }

    /// Whether a kernel release string ("6.8.0-1017-azure") is
    /// `major.minor` or later.
    #[cfg(target_os = "linux")]
    pub(crate) fn release_at_least(release: &[u8], major: u32, minor: u32) -> bool {
        let num = |s: &[u8]| -> Option<u32> {
            let digits: &[u8] = &s[..s.iter().take_while(|c| c.is_ascii_digit()).count()];
            core::str::from_utf8(digits).ok()?.parse().ok()
        };
        let mut parts = release.split(|&c| c == b'.');
        let (Some(a), Some(b)) = (parts.next().and_then(num), parts.next().and_then(num)) else {
            return false;
        };
        (a, b) >= (major, minor)
    }

    /// `len` bytes at a [`HUGE`]-aligned address (with `MADV_DONTFORK`):
    /// `HUGE` more than `len` is mapped and the unaligned head and the tail
    /// past `len` unmapped, so the arena owns exactly `[base, base + len)`
    /// (page-rounded), as [`unmap`] releases. `None` when the larger
    /// mapping fails (the caller maps plainly).
    #[cfg(target_os = "linux")]
    fn map_aligned(len: usize) -> Option<NonNull<u8>> {
        let len = len.checked_next_multiple_of(4096)?;
        let total = len.checked_add(HUGE)?;
        // SAFETY: a fresh anonymous private mapping; no existing memory is
        // touched. Arguments follow mmap(2).
        let p = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                total,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return None;
        }
        let head = (p as usize).next_multiple_of(HUGE) - p as usize;
        let tail = total - head - len;
        let base = p.cast::<u8>().wrapping_add(head);
        // SAFETY: both ranges lie inside the mapping just made and outside
        // `[base, base + len)`, which nothing else refers to; munmap only
        // releases them. A failure leaves them mapped and unused (a leak of
        // address space, never of a page in use).
        unsafe {
            if head > 0 {
                let _head_status = libc::munmap(p, head);
            }
            if tail > 0 {
                let _tail_status = libc::munmap(base.wrapping_add(len).cast(), tail);
            }
        }
        dont_fork(base.cast(), len);
        NonNull::new(base)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn advise_huge(ptr: NonNull<u8>, len: usize, from: usize) -> bool {
        if !huge_ok() || from >= len {
            return false;
        }
        let at = ptr.as_ptr() as usize;
        // Whole huge pages only: from the first boundary at or past `from`
        // to the last at or before the arena's end.
        let (Some(start), Some(end)) = (
            at.checked_add(from)
                .and_then(|a| a.checked_next_multiple_of(HUGE)),
            at.checked_add(len).map(|e| e / HUGE * HUGE),
        ) else {
            return false;
        };
        if start >= end {
            return false;
        }
        let first = ptr.as_ptr().wrapping_add(start - at);
        // SAFETY: `[start, end)` lies inside the arena's live mapping.
        // MADV_HUGEPAGE only lets the kernel back it with huge pages (the
        // bytes are the same); a kernel without them refuses, harmlessly.
        unsafe { libc::madvise(first.cast(), end - start, libc::MADV_HUGEPAGE) == 0 }
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn advise_huge(_ptr: NonNull<u8>, _len: usize, _from: usize) -> bool {
        false
    }

    pub(super) fn protect(ptr: NonNull<u8>, len: usize) -> super::Protection {
        // SAFETY: `ptr`/`len` is a live mapping owned by the arena; mlock only
        // pins its pages in RAM.
        let locked = unsafe { libc::mlock(ptr.as_ptr().cast(), len) } == 0;
        let excluded_from_dumps = exclude_from_dumps(ptr, len);
        super::Protection {
            locked,
            excluded_from_dumps,
        }
    }

    #[cfg(target_os = "linux")]
    fn exclude_from_dumps(ptr: NonNull<u8>, len: usize) -> bool {
        // SAFETY: `ptr`/`len` is a live mapping owned by the arena; madvise
        // only changes core-dump behaviour.
        unsafe { libc::madvise(ptr.as_ptr().cast(), len, libc::MADV_DONTDUMP) == 0 }
    }

    #[cfg(not(target_os = "linux"))]
    fn exclude_from_dumps(_ptr: NonNull<u8>, _len: usize) -> bool {
        false
    }

    /// # Safety
    ///
    /// `ptr` and `len` must come from `map`.
    pub(super) unsafe fn unmap(ptr: NonNull<u8>, len: usize) {
        // SAFETY: caller contract; the whole mapping is released once. A
        // failure leaks the mapping and cannot be reported from Drop.
        let _unmap_status = unsafe { libc::munmap(ptr.as_ptr().cast(), len) };
    }

    #[cfg(target_os = "linux")]
    fn dont_fork(p: *mut libc::c_void, len: usize) {
        // SAFETY: `p`/`len` is the mapping just created. MADV_DONTFORK only
        // changes fork behaviour; a failure is harmless (it never affects this
        // process's view of the memory), so its status is not needed.
        let _advice_status = unsafe { libc::madvise(p, len, libc::MADV_DONTFORK) };
    }

    #[cfg(not(target_os = "linux"))]
    fn dont_fork(_p: *mut libc::c_void, _len: usize) {}

    fn errno() -> i32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }
}

#[cfg(all(windows, not(miri)))]
mod sys {
    use super::{ArenaError, NonNull};
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        VirtualLock,
    };

    pub(super) fn protect(ptr: NonNull<u8>, len: usize) -> super::Protection {
        // SAFETY: `ptr`/`len` is a live committed region owned by the arena;
        // VirtualLock only pins it in the working set. Windows has no
        // per-region dump exclusion outside WER; that gap is documented.
        let locked = unsafe { VirtualLock(ptr.as_ptr().cast(), len) } != 0;
        super::Protection {
            locked,
            excluded_from_dumps: false,
        }
    }

    /// Windows' large pages need a privilege (`SeLockMemoryPrivilege`) and
    /// are never paged: not taken (D-193).
    pub(super) fn advise_huge(_ptr: NonNull<u8>, _len: usize, _from: usize) -> bool {
        false
    }

    pub(super) fn map(len: usize) -> Result<NonNull<u8>, ArenaError> {
        // SAFETY: reserves and commits a fresh region; no existing memory is
        // touched. Committed pages are zero-filled by the OS.
        let p = unsafe {
            VirtualAlloc(
                core::ptr::null(),
                len,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        NonNull::new(p.cast::<u8>()).ok_or_else(|| ArenaError {
            code: std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
        })
    }

    /// # Safety
    ///
    /// `ptr` must come from `map`.
    pub(super) unsafe fn unmap(ptr: NonNull<u8>, _len: usize) {
        // SAFETY: caller contract; MEM_RELEASE with size 0 releases the whole
        // reservation made by `map`. A failure leaks the region and cannot be
        // reported from Drop.
        let _free_status = unsafe { VirtualFree(ptr.as_ptr().cast(), 0, MEM_RELEASE) };
    }
}

#[cfg(all(test, target_os = "linux", not(miri), not(loom)))]
pub(crate) mod huge_tests {
    use super::{
        Arena,
        sys::{HUGE, huge_ok, release_at_least, thp_pages_huge},
    };

    /// The `VmFlags` of the mapping holding `addr` (`/proc/self/smaps`).
    pub(crate) fn vm_flags(addr: usize) -> Vec<String> {
        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap_or_default();
        let mut inside = false;
        for line in smaps.lines() {
            let first = line.split_whitespace().next().unwrap_or("");
            if let Some((a, b)) = first.split_once('-') {
                if let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16))
                {
                    inside = a <= addr && addr < b;
                    continue;
                }
            }
            if inside {
                if let Some(v) = line.strip_prefix("VmFlags:") {
                    return v.split_whitespace().map(str::to_owned).collect();
                }
            }
        }
        panic!("no mapping holds {addr:#x}");
    }

    /// Whether huge pages are taken on this system ([`Arena::advise_huge`]).
    pub(crate) fn huge_taken() -> bool {
        huge_ok()
    }

    /// Whether the mapping holding `addr` is advised huge (`hg`).
    pub(crate) fn advised(addr: usize) -> bool {
        vm_flags(addr).iter().any(|f| f == "hg")
    }

    /// Every byte of an arena reads zero, takes a write and reads it back.
    fn check_bytes(a: &Arena) {
        let base = a.base().as_ptr();
        for i in (0..a.len()).step_by(4093).chain([a.len() - 1]) {
            // SAFETY: `i` is inside the arena, which this test owns alone.
            unsafe {
                assert_eq!(*base.add(i), 0, "byte {i} not zero");
                *base.add(i) = 0xA5;
                assert_eq!(*base.add(i), 0xA5);
            }
        }
    }

    #[test]
    fn test_kernel_releases_compare_by_major_and_minor() {
        assert!(release_at_least(b"6.1.0", 6, 1));
        assert!(release_at_least(b"6.8.0-1017-azure", 6, 1));
        assert!(release_at_least(b"6.6.87.2-microsoft-standard-WSL2", 6, 1));
        assert!(release_at_least(b"7.0", 6, 1));
        assert!(release_at_least(b"6.10-rc1", 6, 9));
        assert!(!release_at_least(b"6.0.19", 6, 1));
        assert!(!release_at_least(b"5.15.0-91-generic", 6, 1));
        assert!(!release_at_least(b"", 6, 1));
        assert!(!release_at_least(b"6", 6, 1));
        assert!(!release_at_least(b"x.y", 6, 1));
    }

    /// Huge pages are taken exactly where the kernel is 6.1 or later
    /// (read here from `/proc`, not `uname`), the base page is 4 KiB and
    /// the kernel's transparent huge pages are 2 MiB.
    #[test]
    fn test_huge_pages_are_taken_on_linux_6_1_with_4_kib_pages() {
        let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
        // SAFETY: sysconf reads a constant of the system.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let pmd = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/hpage_pmd_size")
            .unwrap_or_default();
        assert_eq!(thp_pages_huge(), pmd.trim() == "2097152", "{pmd:?}");
        let want = page == 4096
            && release_at_least(release.trim().as_bytes(), 6, 1)
            && pmd.trim() == "2097152";
        assert_eq!(
            huge_ok(),
            want,
            "release {release:?}, page {page}, pmd {pmd:?}"
        );
    }

    /// For `dev/tools/mutate.py` (its D-193 entries' host gate): whether
    /// huge pages are taken here, and whether the kernel places large
    /// anonymous mappings on 2 MiB boundaries itself (6.7 to 6.11 without
    /// the later limit to whole-page lengths), where an arena's alignment
    /// and head trim cannot be told from the kernel's.
    #[test]
    #[ignore = "asked by dev/tools/mutate.py"]
    #[allow(clippy::print_stdout)]
    fn report_huge() {
        let len = 3 * HUGE + 4096;
        let mut maps = Vec::new();
        for _ in 0..8 {
            // SAFETY: a fresh anonymous mapping, unmapped below.
            let p = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(p, libc::MAP_FAILED);
            maps.push(p);
        }
        // Held together, plain mappings land at different offsets.
        let places = maps.iter().all(|&p| (p as usize) % HUGE == 0);
        for p in maps {
            // SAFETY: a mapping made above, unmapped once.
            let _unmapped = unsafe { libc::munmap(p, len) };
        }
        let yes = |b: bool| if b { "yes" } else { "no" };
        println!("huge taken: {}", yes(huge_ok()));
        println!("kernel places: {}", yes(places));
    }

    /// Where huge pages are taken, an arena of 2 MiB or more starts on a
    /// 2 MiB boundary; every arena is zeroed, writable to its last byte,
    /// kept out of a child (`dc`) and, until its owner asks, not advised.
    #[test]
    fn test_an_arena_is_aligned_and_not_advised_until_asked() {
        for len in [
            4096,
            HUGE - 4096,
            HUGE,
            3 * HUGE + 4096 + 5,
            17 * (256 << 10),
        ] {
            let a = Arena::new(len).unwrap_or_else(|e| panic!("len {len}: {e:?}"));
            let base = a.base().as_ptr() as usize;
            if len >= HUGE && huge_ok() {
                assert_eq!(base % HUGE, 0, "len {len}");
            }
            assert_eq!(base % 4096, 0, "len {len}");
            check_bytes(&a);
            for at in [base, base + len - 1] {
                let flags = vm_flags(at);
                assert!(flags.iter().any(|f| f == "dc"), "len {len}: {flags:?}");
                assert!(!flags.iter().any(|f| f == "hg"), "len {len}: {flags:?}");
            }
        }
    }

    /// `advise_huge` advises exactly the whole 2 MiB pages at or past where
    /// it is asked: none before, none in a partial page at the end.
    #[test]
    fn test_advice_covers_the_whole_huge_pages_asked_for() {
        let len = 4 * HUGE + 8192;
        let a = Arena::new(len).unwrap_or_else(|e| panic!("{e:?}"));
        let base = a.base().as_ptr() as usize;
        let advised_any = a.advise_huge(HUGE / 2);
        assert_eq!(advised_any, huge_ok());
        for (at, want) in [
            (0, false),
            (HUGE - 1, false),
            (HUGE, true),
            (2 * HUGE + 77, true),
            (4 * HUGE - 1, true),
            (4 * HUGE, false),
            (len - 1, false),
        ] {
            assert_eq!(advised(base + at), want && huge_ok(), "byte {at:#x}");
            assert!(
                vm_flags(base + at).iter().any(|f| f == "dc"),
                "byte {at:#x}"
            );
        }
        check_bytes(&a);
        // Nothing to advise: past the end, or no whole page left.
        let b = Arena::new(HUGE + 4096).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!b.advise_huge(HUGE + 4096));
        assert!(!b.advise_huge(4096));
        assert!(!advised(b.base().as_ptr() as usize));
    }

    /// Set in the process `test_large_arenas_release_every_mapping` runs
    /// its measurement in.
    const CHILD: &str = "STORE_IO_ARENA_RELEASE_CHILD";

    /// Many large arenas made and dropped leave no address space behind:
    /// the trimmed head and tail and the arena itself are all released.
    /// Measured in a process of its own running this test alone (other
    /// tests map and unmap meanwhile in this one).
    #[test]
    fn test_large_arenas_release_every_mapping() {
        let exe = std::env::current_exe().unwrap_or_else(|e| panic!("{e}"));
        let out = std::process::Command::new(exe)
            .args([
                "--exact",
                "arena::huge_tests::release_measured",
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap_or_else(|e| panic!("{e}"));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(text.contains("release_measured: ok"), "{text}");
    }

    #[test]
    #[ignore = "run alone by test_large_arenas_release_every_mapping"]
    #[allow(clippy::print_stdout)]
    fn release_measured() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        // The process's mapped size in bytes (`/proc/self/statm`, pages).
        let mapped = || {
            std::fs::read_to_string("/proc/self/statm")
                .ok()
                .and_then(|s| s.split_whitespace().next()?.parse::<usize>().ok())
                .unwrap_or(0)
                // SAFETY: sysconf reads a constant of the system.
                * usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(0)
        };
        drop(Arena::new(HUGE).unwrap_or_else(|e| panic!("{e:?}")));
        let before = mapped();
        for i in 0..64 {
            let a = Arena::new(HUGE + i * 4096).unwrap_or_else(|e| panic!("{e:?}"));
            assert_eq!(a.advise_huge(0), huge_ok());
            check_bytes(&a);
        }
        // Each aligned arena maps 2 MiB more than it keeps: a trim left
        // behind would add up to 128 MiB over 64 arenas.
        let grown = mapped().saturating_sub(before);
        assert!(grown < (4 << 20), "{grown} bytes more mapped");
        println!("release_measured: ok");
    }
}
