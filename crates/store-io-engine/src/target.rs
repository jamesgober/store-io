//! A new store's directory while a call builds it under a temporary name
//! (`copy_store`, `import`): the copy lock held from before the directory
//! is checked for a store until after the rename, a crashed build's
//! temporary (and a copy's source stamp beside it) removed under it, the
//! source stamp written durably before the rename (R5.7, V8b), and the
//! rename into place that never replaces a store created meanwhile (D-116,
//! R5.6).

use std::path::Path;
use std::sync::Arc;

use store_io_buf::BufPool;
use store_io_core::errno::{is_already_exists, is_lock_held, is_not_found};
use store_io_core::error::{Error, ErrorContext, Named, NotWrittenCause, Op};
use store_io_platform::{FileMode, FileName, IoOp, Platform, QueueConfig};

use crate::copy::{COPY_LOCK, COPY_UNPROVED, COPYING};
use crate::exec::{LaneMark, Ran, owned_lane, run};
use crate::store::{CONTAINER, io, space_err};

/// The exclusive lock of the lock file `lock_name` in `dir`, created if
/// missing (a copy's or an import's target, a swap's source).
///
/// # Errors
///
/// `Locked` while another holder has it; `NoSpace` if there is no room for
/// the file; `Io` if it cannot be made or opened, or the file system cannot
/// lock.
pub(crate) fn lock_file<P: Platform>(
    platform: &P,
    dir: &P::Dir,
    lock_name: &FileName,
) -> Result<(P::File, P::Lock), Error> {
    let file = match platform.create_file(dir, lock_name) {
        Ok(f) => f,
        Err(raw) if is_already_exists(raw) => platform
            .open_file(dir, lock_name, FileMode::ReadWrite)
            .map_err(|raw| io(Op::Open, raw))?,
        Err(raw) => return Err(space_err(Op::Create, raw, 0)),
    };
    let lock = platform.lock_exclusive(&file).map_err(|raw| {
        if is_lock_held(raw) {
            Error::Locked
        } else {
            io(Op::Lock, raw)
        }
    })?;
    Ok((file, lock))
}

/// Writes the small new file `name` in `dir`, durably: created, written in
/// one `block` of `pool`, cut to its length and flushed with its size, and
/// the directory synced.
///
/// # Errors
///
/// `NoSpace` if there is no room for it; `Io` if it cannot be created, its
/// queue made, or it cannot be written, cut or flushed, or the directory
/// synced; `DurabilityUnknown` for a short
/// write; `NotWritten` (`PoolExhausted`, `QueueFull`, `Interrupted`) if its
/// write was not made (the file is left one block long).
pub(crate) fn write_small<P: Platform>(
    platform: &P,
    dir: &P::Dir,
    name: &FileName,
    pool: &BufPool,
    block: usize,
    bytes: &[u8],
) -> Result<(), Error> {
    let file = platform
        .create_file(dir, name)
        .map_err(|raw| space_err(Op::Create, raw, 0))?;
    // Its room before its write, so that running out is told while nothing
    // is written.
    platform
        .allocate(&file, block as u64)
        .map_err(|raw| space_err(Op::Allocate, raw, 0))?;
    let mut buf = pool.take(block).map_err(|_| Error::NotWritten {
        cause: NotWrittenCause::PoolExhausted,
        ctx: ErrorContext::default(),
    })?;
    buf.as_mut_slice().fill(0);
    buf.as_mut_slice()[..bytes.len()].copy_from_slice(bytes);
    let queue = platform
        .queue(QueueConfig::default().with_depth(1))
        .map_err(|raw| io(Op::Queue, raw))?;
    let mut lane = owned_lane(queue, &std::sync::Arc::new(LaneMark::new()), 1);
    let op = IoOp::Write {
        file: &file,
        offset: 0,
        buf,
        dsync: false,
    };
    let ran = run(&mut lane, op).map_err(|(_b, raw)| Error::NotWritten {
        cause: if raw.is_some() {
            NotWrittenCause::Interrupted
        } else {
            NotWrittenCause::QueueFull
        },
        ctx: ErrorContext::default(),
    })?;
    match ran {
        Ran::Done { result: Ok(n), .. } if n == block => {}
        // A short write: what reached the file is unknown.
        Ran::Done { result: Ok(_), .. } => {
            return Err(Error::DurabilityUnknown {
                op: Op::Write,
                raw: None,
                ctx: ErrorContext::default(),
            });
        }
        Ran::Done {
            result: Err(raw), ..
        }
        | Ran::Abandoned(raw) => {
            return Err(io(Op::Write, raw));
        }
    }
    platform
        .set_len(&file, bytes.len() as u64)
        .map_err(|raw| io(Op::Allocate, raw))?;
    platform
        .flush_all(&file)
        .map_err(|raw| io(Op::FlushAll, raw))?;
    platform.sync_dir(dir).map_err(|raw| io(Op::SyncDir, raw))
}

/// Leaves the mark of a name not proved durable in `dir`
/// ([`COPY_UNPROVED`]). One there already is made anew: it may be one whose
/// own sync failed, which a later sync need not write again. The caller
/// syncs `dir` next.
///
/// # Errors
///
/// `NoSpace` if there is no room for it; `Io` if it cannot be created, or
/// one there not removed.
pub(crate) fn mark_unproved<P: Platform>(platform: &P, dir: &P::Dir) -> Result<(), Error> {
    let mark = name(COPY_UNPROVED)?;
    match platform.unlink(dir, &mark) {
        Ok(()) => {}
        Err(raw) if is_not_found(raw) => {}
        Err(raw) => return Err(io(Op::Unlink, raw)),
    }
    platform
        .create_file(dir, &mark)
        .map(drop)
        .map_err(|raw| space_err(Op::Create, raw, 0))
}

/// Removes the mark once the name it doubts is durable, best effort: one
/// that stays (another program holds it open, on Windows), or that a power
/// cut brings back, only has a good copy made again.
///
/// # Errors
///
/// None but a name the platform does not take (never).
pub(crate) fn unmark_proved<P: Platform>(platform: &P, dir: &P::Dir) -> Result<(), Error> {
    if platform.unlink(dir, &name(COPY_UNPROVED)?).is_ok() {
        let _synced = platform.sync_dir(dir);
    }
    Ok(())
}

fn name(s: &str) -> Result<FileName, Error> {
    FileName::new(s).map_err(|_| Error::NotWritten {
        cause: NotWrittenCause::InvalidName,
        ctx: ErrorContext::default(),
    })
}

/// The target directory of a call building a new store, its copy lock
/// held until it drops.
pub(crate) struct TargetDir<P: Platform> {
    /// Given to the store built in it, so that its path is looked up once.
    pub(crate) dir: Arc<P::Dir>,
    /// The container's name, and the temporary one the store is built
    /// under.
    pub(crate) final_name: FileName,
    pub(crate) temp: FileName,
    /// The source stamp's name (`store.sio.source`).
    stamp: FileName,
    _lock_file: P::File,
    _lock: P::Lock,
}

impl<P: Platform> TargetDir<P> {
    /// Opens (creating) `to`, refuses it if it holds a container file,
    /// takes the copy lock, refuses again under it, and removes a crashed
    /// build's temporary, with a source stamp beside it. A stamp with no
    /// temporary beside it (a swap out of `to` not finished, or a copy
    /// moved away without it) is refused, never removed.
    ///
    /// # Errors
    ///
    /// `NoSpace` if there is no room for the directory or a file in it; `Io`
    /// if the directory cannot be made or opened, or whether it holds a
    /// store cannot be told; `AlreadyExists` if it holds one; `Locked`
    /// while another copy or import into it runs; `NotWritten(SwapPending)`
    /// if it holds a source stamp and no temporary (finish the swap, or
    /// remove the stamp).
    pub(crate) fn open(platform: &P, to: &Path) -> Result<Self, Error> {
        let dir = platform
            .open_dir(to, true)
            .map_err(|raw| space_err(Op::Create, raw, 0))?;
        let final_name = name(CONTAINER)?;
        let temp = name(COPYING)?;
        let holds_store = || match platform.open_file(&dir, &final_name, FileMode::ReadOnly) {
            Ok(_) => Err(Error::already_exists(Named::Store)),
            Err(raw) if is_not_found(raw) => Ok(()),
            Err(raw) => Err(io(Op::Open, raw)),
        };
        holds_store()?;
        // The copy lock, then (under it) no store there and a crashed
        // build's leftover removed: no other call can touch the temporary
        // name until this one's rename is done.
        let (lock_file, lock) = lock_file(platform, &dir, &name(COPY_LOCK)?)?;
        holds_store()?;
        let stamp = name(store_io_format::stamp::FILE_NAME)?;
        let exists = |n: &FileName| match platform.open_file(&dir, n, FileMode::ReadOnly) {
            Ok(_) => Ok(true),
            Err(raw) if is_not_found(raw) => Ok(false),
            Err(raw) => Err(io(Op::Open, raw)),
        };
        if exists(&stamp)? {
            // Written after the temporary store and before its rename: a
            // crashed copy's has its temporary beside it. Alone, a swap
            // renamed its copy away and owns it until it removes it.
            if !exists(&temp)? {
                return Err(Error::NotWritten {
                    cause: NotWrittenCause::SwapPending,
                    ctx: ErrorContext::default(),
                });
            }
            // The stamp goes first, durably: a crash after it leaves a
            // temporary alone (removed next time), never a stamp alone.
            match platform.unlink(&dir, &stamp) {
                Ok(()) => {}
                Err(raw) if is_not_found(raw) => {}
                Err(raw) => return Err(io(Op::Unlink, raw)),
            }
            platform
                .sync_dir(&dir)
                .map_err(|raw| io(Op::SyncDir, raw))?;
        }
        match platform.unlink(&dir, &temp) {
            Ok(()) => {}
            Err(raw) if is_not_found(raw) => {}
            Err(raw) => return Err(io(Op::Unlink, raw)),
        }
        Ok(Self {
            dir: Arc::new(dir),
            final_name,
            temp,
            stamp,
            _lock_file: lock_file,
            _lock: lock,
        })
    }

    /// Writes a copy's source stamp beside its closed temporary store, so
    /// it is durable before the rename (R5.7 step 1): [`write_small`], never
    /// over another (`open` removed a crashed copy's). The next copy into
    /// the directory removes what a failure leaves.
    pub(crate) fn write_stamp(
        &self,
        platform: &P,
        pool: &BufPool,
        block: usize,
        bytes: &[u8],
    ) -> Result<(), Error> {
        write_small(platform, &self.dir, &self.stamp, pool, block, bytes)
    }

    /// Gives back the room of a temporary store that did not fit, best
    /// effort: what stays, the next copy removes. In [`Self::open`]'s order,
    /// so that a crash leaves no stamp alone.
    pub(crate) fn abandon(&self, platform: &P) {
        let stamp = match platform.unlink(&self.dir, &self.stamp) {
            Ok(()) => platform.sync_dir(&self.dir).is_ok(),
            Err(raw) => is_not_found(raw),
        };
        if stamp {
            let _left_for_the_next = platform.unlink(&self.dir, &self.temp);
        }
    }

    /// Renames the closed temporary store into place (never replacing one
    /// another process created meanwhile) and syncs the directory: the
    /// commit of the call. The mark [`COPY_UNPROVED`] lies beside it from
    /// before the rename (durably) until that sync succeeded, so a store whose name
    /// may not be durable says so to whoever looks later
    /// ([`verify_copy`](crate::verify_copy)).
    ///
    /// # Errors
    ///
    /// `Io` if the temporary cannot be opened, or the mark made or its
    /// directory entry synced (nothing renamed); `AlreadyExists` if a store
    /// appeared under the target name, or an old one there is still being
    /// deleted (Windows) (the stamp and the temporary removed, best effort);
    /// `DurabilityUnknown` if the rename or the directory sync after it
    /// failed (the store may or may not be in place).
    pub(crate) fn commit(&self, platform: &P) -> Result<(), Error> {
        let file = platform
            .open_file(&self.dir, &self.temp, FileMode::ReadWrite)
            .map_err(|raw| io(Op::Open, raw))?;
        // Durable before the name it doubts can exist: after a crash that is
        // not a power cut a name may lie in the device's cache alone, and
        // the mark must not be the one of the two that is missing.
        mark_unproved(platform, &self.dir)?;
        platform
            .sync_dir(&self.dir)
            .map_err(|raw| io(Op::SyncDir, raw))?;
        let mark = name(COPY_UNPROVED)?;
        match platform.rename_noreplace(&self.dir, &self.temp, &self.final_name, &file) {
            Ok(()) => {}
            Err(raw) if is_already_exists(raw) => {
                drop(file);
                // Best effort, the mark and the stamp first (they describe
                // no store here): the next copy or import removes what is
                // left.
                let mark = platform.unlink(&self.dir, &mark).is_ok();
                let stamp = platform.unlink(&self.dir, &self.stamp).is_ok();
                let temp = platform.unlink(&self.dir, &self.temp).is_ok();
                if mark || stamp || temp {
                    let _synced = platform.sync_dir(&self.dir);
                }
                return Err(Error::already_exists(Named::Store));
            }
            Err(raw) => {
                return Err(Error::DurabilityUnknown {
                    op: Op::Rename,
                    raw: Some(raw),
                    ctx: ErrorContext::default(),
                });
            }
        }
        drop(file);
        platform
            .sync_dir(&self.dir)
            .map_err(|raw| Error::DurabilityUnknown {
                op: Op::SyncDir,
                raw: Some(raw),
                ctx: ErrorContext::default(),
            })?;
        unmark_proved(platform, &self.dir)
    }
}
