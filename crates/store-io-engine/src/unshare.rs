//! A store's unshare (D-198, V7d): gives the container blocks of its own
//! where it shares them with another file (a reflink copy), so later
//! overwrites there no longer allocate.
//!
//! The container is unshared in pieces, each a piece of a background call
//! on the store's device group (PLANNING R5.4): the call's piece while
//! the group paces, larger while commits are quiet, at most 1 MiB and the
//! store's chunk (a fill's piece, D-156). A piece whose extent map reads
//! nothing shared is skipped. The map is read again, the piece admitted
//! and unshared, under the metadata lock: a release that punched the piece
//! after the first read (it holds that lock) is seen, so its holes are not
//! allocated again. Once any unshare was tried (one that failed may have
//! done part of its piece), one full flush makes it durable before the
//! call returns, also when a piece failed; then the map is read again. The bytes never change, so a failure part way leaves
//! the store as it was, some of it unshared: nothing is poisoned but by a
//! failed flush. No piece and no flush goes to a poisoned store
//! (fail-stop, FAIL-01): the call returns `Poisoned`. The class the open
//! decided stays until the next open, which reads the map again.

use store_io_core::errno::is_clone_unsupported;
use store_io_core::error::{Capability, Error, Op};
use store_io_core::evidence::{SharedExtents, Tri};
use store_io_platform::Platform;

use crate::open::container_sharing;
use crate::store::{Store, io, lock_meta, space_err};

/// What [`Store::unshare`] did.
#[must_use = "the container may still share blocks: see `shared_after`"]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnshareReport {
    /// Whether the container shares blocks after the unshare, as its
    /// extent map reads then; `NotAsked` where the file system never
    /// shares blocks or copies on write anyway (nothing was done).
    pub shared_after: SharedExtents,
    /// The container's bytes in shared extents after it: `Some(0)` where
    /// none is shared, the count where the platform gives one, else
    /// `None`.
    pub shared_bytes_after: Option<u64>,
    /// The bytes of the container the unshare ran over (pieces whose map
    /// read nothing shared are skipped; a piece's holes are allocated
    /// with it).
    pub unshared_bytes: u64,
}

impl<P: Platform> Store<P>
where
    P::Queue: Send,
{
    /// Gives the container blocks of its own where it shares them with
    /// another file (a reflink copy, a range clone; D-198), the bytes
    /// unchanged: later overwrites there no longer allocate. A store whose
    /// open found sharing ([`StoreReport::shared`](crate::StoreReport::shared))
    /// runs at `FlushRequired` at most; after an unshare that reports
    /// `shared_after == No`, the next open can decide its class again.
    ///
    /// Runs in pieces as a background call on the store's device group,
    /// beside the store's other work; the container's extent map is read
    /// before, per piece, and after. It allocates, so it can run out of
    /// space; a failure part way leaves the bytes as they were, and what
    /// was unshared before it is made durable all the same. Where the file
    /// system never shares blocks or copies on write anyway, it does
    /// nothing and reports `NotAsked`.
    ///
    /// # Errors
    ///
    /// `NotWritten(ReadOnly)` on a read-only store; `Poisoned` (also when
    /// another operation poisons the store meanwhile: no piece and no
    /// flush follows); `Unsupported { what: Unshare }` where the platform
    /// or file system has no unshare; `NoSpace` when the file system runs
    /// out of space; `DurabilityUnknown` if the flush fails (the store is
    /// then poisoned, as for any failed flush) or the drive's backup is
    /// found failed; `Io` for any other failure.
    pub fn unshare(&self) -> Result<UnshareReport, Error> {
        self.ready()?;
        let inner = &self.inner;
        let ev = &inner.report.evidence;
        let len = inner
            .platform
            .size(&inner.file)
            .map_err(|e| io(Op::Probe, e))?;
        let (before, bytes) = container_sharing(&inner.platform, &inner.file, ev, len);
        if matches!(before, SharedExtents::NotAsked | SharedExtents::No) {
            return Ok(UnshareReport {
                shared_after: before,
                shared_bytes_after: bytes,
                unshared_bytes: 0,
            });
        }
        let mut unshared = 0u64;
        let mut tried = false;
        let ran = self.unshare_pieces(len, &mut unshared, &mut tried);
        // What was unshared is durable before the call returns, also after
        // a failure (a retry may then find nothing left to do); a poisoned
        // store is not flushed, and the call fails with that.
        if tried {
            crate::test_hook::step(crate::test_hook::Step::UnshareFlush);
            if let Some(first) = inner.domain.poisoned() {
                return Err(Error::Poisoned { first });
            }
            self.flush_all_accounted()?;
            // The blocks are new ones: on a drive whose backup has failed
            // they rest on nothing, as any write does.
            let _policy = self
                .backing()
                .map_err(|e| crate::store::in_doubt(e, None))?;
        }
        ran?;
        let (after, bytes) = container_sharing(&inner.platform, &inner.file, ev, len);
        Ok(UnshareReport {
            shared_after: after,
            shared_bytes_after: bytes,
            unshared_bytes: unshared,
        })
    }

    /// Unshares the container's first `len` bytes piece by piece, adding
    /// the bytes of each piece unshared to `unshared`; `tried` once an
    /// unshare was asked of the platform that may have changed something.
    fn unshare_pieces(&self, len: u64, unshared: &mut u64, tried: &mut bool) -> Result<(), Error> {
        let inner = &self.inner;
        let pace = inner.domain.new_pace();
        let block = inner.layout.block();
        // At most a fill's piece: the metadata lock is held over one.
        let most = (self.chunk() as u64).min(1 << 20).max(block);
        let mut at = 0u64;
        while at < len {
            let max = pace.as_ref().map_or(most, |p| {
                p.lone_piece(usize::try_from(most).unwrap_or(usize::MAX)) as u64
            });
            let n = (max.min(most) / block * block).max(block).min(len - at);
            // A piece the map reads nothing shared in is left as it is (an
            // unshare would allocate its holes); an unreadable one is
            // unshared.
            if self.shared_in(at, n) != Tri::No {
                crate::test_hook::step(crate::test_hook::Step::UnsharePiece);
                // Under the metadata lock (a release punches its extents
                // holding it): the poison check (a poison set while this
                // waited for it included), the map read again, then the
                // piece admitted (no lock is waited for with an admitted
                // piece held).
                let _meta = lock_meta(&inner.meta);
                if let Some(first) = inner.domain.poisoned() {
                    return Err(Error::Poisoned { first });
                }
                if self.shared_in(at, n) != Tri::No {
                    let _held = pace.as_ref().map(crate::pace::Pace::admit).transpose()?;
                    let unsupported = Error::unsupported(Capability::Unshare);
                    match inner.platform.unshare_range(&inner.file, at, n) {
                        None => return Err(unsupported),
                        Some(Err(raw)) if is_clone_unsupported(raw) => return Err(unsupported),
                        Some(Err(raw)) => {
                            *tried = true;
                            return Err(space_err(Op::Allocate, raw, 0));
                        }
                        Some(Ok(())) => {
                            *tried = true;
                            *unshared += n;
                        }
                    }
                }
            }
            at += n;
        }
        Ok(())
    }

    /// Whether `[at, at + n)` of the container may share blocks, as its
    /// extent map reads now (`Unknown` where it cannot be read).
    fn shared_in(&self, at: u64, n: u64) -> Tri {
        let inner = &self.inner;
        inner
            .platform
            .range_state(&inner.file, at, n)
            .map_or(Tri::Unknown, |st| st.shared)
    }
}
