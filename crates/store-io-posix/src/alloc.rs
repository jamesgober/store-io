//! Space: `fallocate` provisioning, hole punching, FIEMAP extent state and
//! `cachestat` page-cache residency.

use store_io_core::error::OsError;
use store_io_core::evidence::Tri;
use store_io_platform::{RangeState, RawResult, ReleaseHow};

use crate::file::PosixFile;
use crate::sys;

/// Upper bound on FIEMAP calls for one range: a hostile filesystem returning
/// one tiny extent per call cannot keep the walk going forever.
const FIEMAP_MAX_CALLS: u32 = 1 << 20;

/// Current size from `fstat`.
pub(crate) fn size(file: &PosixFile) -> RawResult<u64> {
    let st = sys::fstat(file.raw())?;
    u64::try_from(st.st_size).map_err(|_| sys::errno(libc::EINVAL))
}

/// Sets the file size to exactly `len` (`ftruncate`).
pub(crate) fn set_len(file: &PosixFile, len: u64) -> RawResult<()> {
    if !file.is_writable() {
        return Err(sys::errno(libc::EBADF));
    }
    let len = libc::off_t::try_from(len).map_err(|_| sys::errno(libc::EFBIG))?;
    sys::ftruncate(file.raw(), len)
}

/// Grows the file to `len` bytes with `fallocate` mode 0: real blocks are
/// allocated as unwritten extents (reading as zero, never another file's
/// data) and the size becomes `len`. The engine converts them to written
/// extents with direct writes. A file already at least `len` long is left as
/// it is; this never truncates. `KEEP_SIZE` is never used.
pub(crate) fn allocate(file: &PosixFile, len: u64) -> RawResult<()> {
    if !file.is_writable() {
        return Err(sys::errno(libc::EBADF));
    }
    let cur = size(file)?;
    if len <= cur {
        return Ok(());
    }
    let offset = libc::off_t::try_from(cur).map_err(|_| sys::errno(libc::EFBIG))?;
    let grow = libc::off_t::try_from(len - cur).map_err(|_| sys::errno(libc::EFBIG))?;
    sys::fallocate(file.raw(), 0, offset, grow)
}

/// Allocates `[offset, offset + len)` inside the file: `fallocate` with
/// `KEEP_SIZE`, which allocates the holes as unwritten extents (reading as
/// zero) and leaves written blocks and the size as they are (inside the
/// file it allocates as mode 0 does; and a file shrunk meanwhile is never
/// grown back). A range past the end is refused (`EINVAL`) before the call.
pub(crate) fn allocate_range(file: &PosixFile, offset: u64, len: u64) -> RawResult<()> {
    if !file.is_writable() {
        return Err(sys::errno(libc::EBADF));
    }
    let end = offset
        .checked_add(len)
        .ok_or_else(|| sys::errno(libc::EINVAL))?;
    if end > size(file)? {
        return Err(sys::errno(libc::EINVAL));
    }
    if len == 0 {
        return Ok(());
    }
    let off = libc::off_t::try_from(offset).map_err(|_| sys::errno(libc::EFBIG))?;
    let l = libc::off_t::try_from(len).map_err(|_| sys::errno(libc::EFBIG))?;
    sys::fallocate(file.raw(), libc::FALLOC_FL_KEEP_SIZE, off, l)
}

/// Releases a range. `Deallocate` punches a hole (`PUNCH_HOLE|KEEP_SIZE`);
/// `TrimInPlace` is not available for Linux files and reports `EOPNOTSUPP`.
pub(crate) fn release(file: &PosixFile, offset: u64, len: u64, how: ReleaseHow) -> RawResult<()> {
    if !file.is_writable() {
        return Err(sys::errno(libc::EBADF));
    }
    match how {
        ReleaseHow::Deallocate => {
            let off = libc::off_t::try_from(offset).map_err(|_| sys::errno(libc::EFBIG))?;
            let l = libc::off_t::try_from(len).map_err(|_| sys::errno(libc::EFBIG))?;
            sys::fallocate(
                file.raw(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                off,
                l,
            )
        }
        ReleaseHow::TrimInPlace => Err(sys::errno(libc::EOPNOTSUPP)),
    }
}

/// Extent and page-cache state of `[offset, offset + len)`.
///
/// `unwritten` is `Yes` when any extent in the range is unwritten, delayed
/// or of unknown location, or when part of the range has no extent at all (a
/// hole, or past the end of the file): none of those bytes is written data
/// on media. `shared` is `Yes` when any extent is shared (reflink). Both are
/// `Unknown` where the filesystem has no extent map (`ENOTTY` /
/// `EOPNOTSUPP`) or the walk hits its bound; `shared` is `Unknown` too,
/// when no extent is marked, on a file system not known to mark every
/// shared extent. `cached_pages` is `None` where `cachestat(2)` is
/// unavailable or refused. `valid_data` is a Windows notion and stays
/// `Unknown`.
pub(crate) fn range_state(file: &PosixFile, offset: u64, len: u64) -> RawResult<RangeState> {
    let (unwritten, shared) = match extents(file, offset, len) {
        Ok(w) => (w.unwritten, w.shared),
        Err(e) if no_extent_map(e) => (Tri::Unknown, Tri::Unknown),
        Err(e) => return Err(e),
    };
    let cached_pages = sys::cachestat(file.raw(), offset, len)
        .ok()
        .map(|c| c.nr_cache);
    let mut state = RangeState::default();
    state.unwritten = unwritten;
    state.shared = shared;
    state.cached_pages = cached_pages;
    Ok(state)
}

/// Whether FIEMAP's error means the file system has no extent map.
fn no_extent_map(e: OsError) -> bool {
    e.code == libc::ENOTTY || e.code == libc::EOPNOTSUPP
}

/// The bytes of `[offset, offset + len)` in extents FIEMAP marks shared;
/// `None` where the file system has no extent map, the walk hit its
/// bound, or the file system is not one known to mark shared extents
/// (never read as "none shared").
pub(crate) fn shared_bytes(file: &PosixFile, offset: u64, len: u64) -> RawResult<Option<u64>> {
    match extents(file, offset, len) {
        Ok(w) => Ok(w.shared_bytes),
        Err(e) if no_extent_map(e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Shares `len` bytes of `from` at `from_offset` into `to` at `to_offset`
/// (`FICLONERANGE`); `to` must be writable, and both ranges lie inside
/// their files (`FICLONERANGE` would grow the target), else `EINVAL`. A
/// length of 0 inside both does nothing (`FICLONERANGE` reads it as "to
/// the end"). The size check and the call are two steps: a `to` truncated
/// between them grows back (the caller keeps the sizes still; a store
/// holds its lock).
pub(crate) fn clone_range(
    from: &PosixFile,
    from_offset: u64,
    to: &PosixFile,
    to_offset: u64,
    len: u64,
) -> RawResult<()> {
    if !to.is_writable() {
        return Err(sys::errno(libc::EBADF));
    }
    let inside = |f: &PosixFile, off: u64| -> RawResult<bool> {
        let s = size(f)?;
        Ok(off.checked_add(len).is_some_and(|e| e <= s))
    };
    if !inside(from, from_offset)? || !inside(to, to_offset)? {
        return Err(sys::errno(libc::EINVAL));
    }
    if len == 0 {
        return Ok(());
    }
    sys::clone_range(from.raw(), from_offset, to.raw(), to_offset, len)
}

/// The file system's block, which `FICLONERANGE` aligns to (`fstatfs`'s
/// `f_bsize`); `None` for a value that is not a power of two (never a
/// block a clone could be aligned to).
pub(crate) fn clone_block(file: &PosixFile) -> RawResult<Option<u64>> {
    Ok(block_of(sys::fstatfs(file.raw())?.f_bsize))
}

/// A file system's block from `fstatfs`'s `f_bsize`: `None` for one that
/// is not a positive power of two.
fn block_of(bsize: impl TryInto<u64>) -> Option<u64> {
    bsize.try_into().ok().filter(|b: &u64| b.is_power_of_two())
}

/// Gives `[offset, offset + len)` blocks of its own where they are shared
/// (`fallocate` with `UNSHARE_RANGE | KEEP_SIZE`; it allocates the range's
/// holes too). The range lies inside the file, else `EINVAL`. A length of
/// 0 inside it does nothing (`fallocate` would refuse it).
pub(crate) fn unshare_range(file: &PosixFile, offset: u64, len: u64) -> RawResult<()> {
    if !file.is_writable() {
        return Err(sys::errno(libc::EBADF));
    }
    let s = size(file)?;
    if offset.checked_add(len).is_none_or(|e| e > s) {
        return Err(sys::errno(libc::EINVAL));
    }
    if len == 0 {
        return Ok(());
    }
    let off = libc::off_t::try_from(offset).map_err(|_| sys::errno(libc::EFBIG))?;
    let l = libc::off_t::try_from(len).map_err(|_| sys::errno(libc::EFBIG))?;
    sys::fallocate(
        file.raw(),
        libc::FALLOC_FL_UNSHARE_RANGE | libc::FALLOC_FL_KEEP_SIZE,
        off,
        l,
    )
}

/// What a walk of a range's extents found.
struct Walk {
    unwritten: Tri,
    shared: Tri,
    /// The bytes of the range in shared extents; `None` past the bound.
    shared_bytes: Option<u64>,
}

/// Walks the extents of a range with a fixed buffer.
fn extents(file: &PosixFile, offset: u64, len: u64) -> RawResult<Walk> {
    let end = offset.checked_add(len).ok_or(sys::errno(libc::EINVAL))?;
    if len == 0 {
        return Ok(Walk {
            unwritten: Tri::No,
            shared: Tri::No,
            shared_bytes: Some(0),
        });
    }
    let mut unwritten = false;
    let mut shared = false;
    let mut shared_bytes = 0u64;
    // Where the shared bytes are counted to: extents never overlap, but a
    // file system that reported one twice must not count it twice.
    let mut shared_to = offset;
    let mut covered_to = offset;
    let mut start = offset;
    let mut calls = 0u32;
    loop {
        calls += 1;
        if calls > FIEMAP_MAX_CALLS {
            return Ok(Walk {
                unwritten: Tri::Unknown,
                shared: Tri::Unknown,
                shared_bytes: None,
            });
        }
        let mut map = sys::FiemapBuf::new(start, end - start);
        sys::fiemap(file.raw(), &mut map)?;
        let mapped = map.mapped();
        if mapped.is_empty() {
            break;
        }
        let mut last = false;
        let mut next = start;
        for e in mapped {
            if e.fe_logical >= end {
                last = true;
                break;
            }
            let e_end = e.fe_logical.saturating_add(e.fe_length);
            if e.fe_logical > covered_to {
                // A gap before this extent: a hole inside the range.
                unwritten = true;
            }
            covered_to = covered_to.max(e_end);
            if e.fe_flags
                & (sys::FIEMAP_EXTENT_UNWRITTEN
                    | sys::FIEMAP_EXTENT_DELALLOC
                    | sys::FIEMAP_EXTENT_UNKNOWN)
                != 0
            {
                unwritten = true;
            }
            if e.fe_flags & sys::FIEMAP_EXTENT_SHARED != 0 {
                shared = true;
                let s = e.fe_logical.max(offset).max(shared_to);
                let t = e_end.min(end);
                if t > s {
                    shared_bytes += t - s;
                    shared_to = t;
                }
            }
            if e.fe_flags & sys::FIEMAP_EXTENT_LAST != 0 {
                last = true;
            }
            next = next.max(e_end);
        }
        if last || next <= start || next >= end {
            break;
        }
        start = next;
    }
    if covered_to < end {
        unwritten = true;
    }
    let marks = sys::fstatfs(file.raw())
        .is_ok_and(|st| crate::probe::fs::marks_shared_extents((st.f_type as u64) & 0xFFFF_FFFF));
    let (shared, shared_bytes) = shared_verdict(shared, marks, shared_bytes);
    Ok(Walk {
        unwritten: tri(unwritten),
        shared,
        shared_bytes,
    })
}

/// What a whole walk's shared flags say. `marked`: some extent carried
/// `FIEMAP_EXTENT_SHARED`; `marks`: the file system marks every shared
/// extent. No marked extent means none shared only where it does (a
/// network or FUSE file system that clones may not); elsewhere the count
/// is only a floor, so none is given.
fn shared_verdict(marked: bool, marks: bool, bytes: u64) -> (Tri, Option<u64>) {
    let shared = if marked {
        Tri::Yes
    } else if marks {
        Tri::No
    } else {
        Tri::Unknown
    };
    (shared, marks.then_some(bytes))
}

fn tri(b: bool) -> Tri {
    if b { Tri::Yes } else { Tri::No }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_clone_block_is_a_positive_power_of_two() {
        assert_eq!(block_of(4096i64), Some(4096));
        assert_eq!(block_of(65536i64), Some(65536));
        assert_eq!(block_of(0i64), None);
        assert_eq!(block_of(-4096i64), None);
        assert_eq!(block_of(3000i64), None);
    }

    #[test]
    fn test_no_marked_extent_is_none_shared_only_where_the_file_system_marks_them() {
        assert_eq!(shared_verdict(true, true, 8192), (Tri::Yes, Some(8192)));
        assert_eq!(shared_verdict(false, true, 0), (Tri::No, Some(0)));
        // A file system not known to mark every shared extent: a marked
        // one still means shared, an unmarked walk means nothing, and the
        // count is no answer.
        assert_eq!(shared_verdict(true, false, 8192), (Tri::Yes, None));
        assert_eq!(shared_verdict(false, false, 0), (Tri::Unknown, None));
    }
}
