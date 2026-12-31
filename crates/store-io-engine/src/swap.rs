//! Copy-and-swap's swap (PLANNING R5.7, V8): [`swap_into`] puts a copy
//! made by [`copy_store`](crate::copy_store) in its source's place, in one
//! rename, only if neither store has changed since the copy was made.
//!
//! The copy's source stamp (`store.sio.source`, `docs/FORMAT.md` Part IV)
//! says what the source was when the copy read it and what the copy was
//! when it was closed. Under the swap lock in the source's directory and
//! the copy lock in the copy's, the stamp is read; the copy is locked
//! exclusively (no writer, no reader) and its volume record read without
//! a writable open (which would rewrite it not clean); the source is
//! locked shared (a writer refused, readers left alone) and its volume
//! record read again. Any difference from the stamp refuses the swap
//! before anything moves. Then the copy is renamed over the source, the
//! source's directory synced, then the copy's, then the stamp removed.
//!
//! A crash leaves the old store or the new one under the source's name,
//! and the same call run again finishes: it recognises a rename already
//! made (the copy's directory holding the stamp and no store, the source's
//! name on a store of the stamp's copy volume id) and a rename whose
//! source directory alone became durable (one file under both names).

use std::path::Path;

use crate::directory::unchanged;
use store_io_core::decide::Trust;
use store_io_core::errno::{is_cross_device, is_name_busy, is_not_found};
use store_io_core::error::{Capability, Error, ErrorContext, Named, NotWrittenCause, Op};
use store_io_core::evidence::Evidence;
use store_io_format::stamp::{self, Losses, OtherSlot, SourceStamp};
use store_io_platform::{FileIdentity, FileMode, FileName, IoOp, Platform, QueueConfig};

use crate::StoreOptions;
use crate::copy::{COPY_LOCK, COPY_UNPROVED, CopyReport, other_slot};
use crate::exec::{LaneMark, Ran, owned_lane, run};
use crate::layout::Layout;
use crate::open::{Found, find_volume, locked_container, not_found_or};
use crate::store::{CONTAINER, corrupt, io, make_pool, refuse_failed_backup, refuse_synced};
use crate::target::{lock_file, write_small};

/// The file in a source's directory whose exclusive lock serializes swaps
/// into it.
pub const SWAP_LOCK: &str = "store.sio.swap-lock";

/// The file in a source's directory that says, where no store is beside it,
/// that a crash cut a swap into that place short: its rename made in steps
/// ([`Platform::replaces_in_steps`]), the old store's name gone and the
/// copy, whole, still under its own. It holds that copy's stamp, so that no
/// other copy takes the place. Beside a store it means nothing.
pub const SWAPPING: &str = "store.sio.swapping";

/// What [`swap_into`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SwapReport {
    /// What the copy could not carry across, as its stamp records (all
    /// zero for a whole copy).
    pub losses: Losses,
    /// The call finished a swap an earlier one began (its rename made).
    pub resumed: bool,
}

/// What [`swap_into`] asks of the copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SwapOptions {
    /// The report of the copy meant: any other copy found in its directory
    /// is `NotWritten(SourceChanged)`. `None`: whichever copy is there.
    pub expect: Option<CopyReport>,
    /// Swap in a copy that left something out (else
    /// `NotWritten(LossyCopy)`).
    pub accept_losses: bool,
    /// The caller's word on the drive, as an open takes it
    /// ([`StoreOptions::trust`]): it counts only where the drive's
    /// power-loss backup has failed, and, with `SyncedFolders::Refuse`, in a
    /// folder that a cloud program syncs.
    pub trust: Trust,
}

impl SwapOptions {
    /// Sets [`Self::expect`].
    #[must_use]
    pub fn with_expect(mut self, report: CopyReport) -> Self {
        self.expect = Some(report);
        self
    }

    /// Sets [`Self::accept_losses`].
    #[must_use]
    pub fn with_accept_losses(mut self, accept: bool) -> Self {
        self.accept_losses = accept;
        self
    }

    /// Sets [`Self::trust`].
    #[must_use]
    pub fn with_trust(mut self, trust: Trust) -> Self {
        self.trust = trust;
        self
    }
}

/// Puts the copy in `copy` (made by [`copy_store`](crate::copy_store)
/// from the store in `store`) in the source's place: the copy's
/// container renamed over the source's, both directories synced (the
/// source's first), the copy's stamp removed. The store under the source's
/// name then has the copy's volume id: receipts and tickets of the old
/// store cover nothing in it. Readers of the old store keep reading it
/// until they close; a writer that opened the old path before the rename
/// finds, at its open's identity check, the new file.
///
/// Refused before anything moves if either store changed since the copy
/// was made: the source written (a writable open rewrites its volume
/// record), another file under its name, the copy opened for writing (but
/// not once a crash cut the rename: below); and
/// a source whose other volume slot is damaged, which could hide a writer
/// (`docs/FORMAT.md` Part IV: open it for writing once, remove the copy
/// and its stamp, and copy again).
/// [`SwapOptions::expect`], the copy's report where the caller has it, must
/// be that of the copy in `copy`: its stamp is compared whole, so
/// another copy's report, of the same source too, is refused. A copy with
/// losses is swapped in only with [`SwapOptions::accept_losses`]; they are
/// returned either way.
///
/// Run again after a crash or a failure, it finishes or refuses: a rename
/// already made is recognised and completed (`SwapReport::resumed`). On
/// Windows NTFS renames over a file in two steps, and a crash between them
/// leaves no store in `store` and the copy, whole, in `copy`: until the
/// swap is run again, opening or creating a store there is refused as
/// `NotWritten(SwapUnfinished)`. The copy is the only store then: do not
/// remove it. The swap run again puts it in place, also if it was written to
/// since, and refuses every other copy with the same error.
///
/// # Errors
///
/// `NotWritten(InvalidOptions)` if the two are one directory (under any
/// two spellings); `NotFound { Store }` if either directory is missing,
/// or neither names a store; `Locked` while another swap into `store` or a copy into
/// `copy` runs, a writer or reader holds the copy, or a writer holds
/// the source; `NotWritten(NoStamp)` if `copy` holds no source stamp
/// (a finished swap removed it); `Corruption(Metadata)` for a stamp that
/// does not decode, or a [`SWAPPING`] that does not where no store is beside
/// it (put the copy in place by hand, then delete that file);
/// `NotWritten(SourceChanged)` for a store that differs
/// from the stamp, or an `expect` of another copy;
/// `NotWritten(LossyCopy)` for losses not accepted; `Unsupported {
/// Platform }` if the two directories are on different file systems or
/// the platform cannot rename across them (nothing moved);
/// `NotWritten(NameBusy)` while another program has the source or the copy
/// open without sharing deletes (Windows; nothing moved: run it again; on
/// a volume that is not local NTFS or ReFS it can be `DurabilityUnknown`);
/// `NotWritten(AccessDenied)` if Windows refuses the rename, as over a
/// read-only file (a local NTFS or ReFS volume; nothing moved: allow the
/// access, then run it again); `NoSpace` without room for the lock or
/// [`SWAPPING`] (nothing moved); `Io` for a
/// failure before the rename (nothing moved), or while removing the
/// copy's name or the stamp after it (the swap is made: run it again to
/// finish); `DurabilityUnknown` if the rename or a directory sync after
/// it failed, or [`SWAPPING`] was written short before it (run the swap
/// again); `UnsafeDevice` or `Unverified`, with the reason
/// `BackupFailed`, for a drive that reports that its power-loss backup has
/// failed and whose flushes may do nothing (nothing moved;
/// [`SwapOptions::trust`] allows it, as an open's does);
/// `NotWritten(SyncedFolder)` where a cloud program syncs `store` and
/// [`SwapOptions::trust`] says `SyncedFolders::Refuse` (nothing moved). Both
/// are asked once, before the first change, and not where a swap that was
/// cut short is finished. The swap lock's file is created in
/// `store` (and kept) before any check, a refused call included.
pub fn swap_into<P: Platform>(
    platform: P,
    copy: &Path,
    store: &Path,
    opts: SwapOptions,
) -> Result<SwapReport, Error> {
    let SwapOptions {
        expect,
        accept_losses,
        trust,
    } = opts;
    let p = &platform;
    let cdir = p
        .open_dir(copy, false)
        .map_err(|raw| not_found_or(Op::Open, raw, Named::Store))?;
    let sdir = p
        .open_dir(store, false)
        .map_err(|raw| not_found_or(Op::Open, raw, Named::Store))?;
    let container = name(CONTAINER)?;
    let stamp_name = name(stamp::FILE_NAME)?;
    // Both locks first, in every path: one swap into the source at a time,
    // and no copy into the copy's directory (which would remove the stamp
    // as a crashed copy's) until the stamp is gone.
    let _swap_lock = lock_file(p, &sdir, &name(SWAP_LOCK)?)?;
    let _copy_lock = lock_file(p, &cdir, &name(COPY_LOCK)?)?;
    let stamp = read_stamp(p, &cdir, &stamp_name)?;
    // One directory under two spellings: its own container would pass as
    // the one file under both names below, and be unlinked.
    if identity_at(p, &sdir, &stamp_name)? == identity_at(p, &cdir, &stamp_name)? {
        return Err(refused(NotWrittenCause::InvalidOptions));
    }
    // Between the steps of a rename: the copy it was of, by its stamp. Any
    // other is refused, and with the one error that asks for no removal,
    // for that copy is the only store there is.
    let cut = match identity_at(p, &sdir, &container)? {
        None => match read_stamp(p, &sdir, &name(SWAPPING)?) {
            Err(Error::NotWritten {
                cause: NotWrittenCause::NoStamp,
                ..
            }) => None,
            mark => Some(mark?),
        },
        Some(_) => None,
    };
    let other = expect.is_some_and(|r| r.stamp != stamp);
    if cut.as_ref().is_some_and(|mark| other || *mark != stamp) {
        return Err(refused(NotWrittenCause::SwapUnfinished));
    }
    if other {
        return Err(refused(NotWrittenCause::SourceChanged));
    }
    if !stamp.losses.is_empty() && !accept_losses {
        return Err(refused(NotWrittenCause::LossyCopy));
    }
    let report = |resumed| SwapReport {
        losses: stamp.losses.clone(),
        resumed,
    };

    // A rename already made (re-run states), before the stamp's comparison
    // (which the swapped store would fail).
    let copy_now = identity_at(p, &cdir, &container)?;
    let source_now = identity_at(p, &sdir, &container)?;
    match (copy_now, source_now) {
        (None, Some(_)) => {
            let file = p
                .open_file(&sdir, &container, FileMode::ReadOnly)
                .map_err(|raw| not_found_or(Op::Open, raw, Named::Store))?;
            if read_volume(p, &sdir, &file)?.volume != stamp.copy_volume {
                return Err(refused(NotWrittenCause::SourceChanged));
            }
            drop(file);
            finish(p, &sdir, &cdir, &stamp_name)?;
            return Ok(report(true));
        }
        (Some(c), Some(s)) if c == s => {
            // Only the source's directory became durable: the one file
            // under both names. The copy's name goes.
            p.unlink(&cdir, &container)
                .map_err(|raw| io(Op::Unlink, raw))?;
            finish(p, &sdir, &cdir, &stamp_name)?;
            return Ok(report(true));
        }
        (Some(_), None) if cut.is_some() => {
            // Between the steps of the rename: the copy goes to the free
            // name. One written to since too, for it is the only
            // store there is: `SourceChanged` would ask for its removal.
            let (copy, _copy_held) =
                locked_container(p, &cdir, &container, FileMode::ReadWrite, false).map_err(held)?;
            if read_volume(p, &cdir, &copy)?.volume != stamp.copy_volume {
                return Err(refused(NotWrittenCause::SwapUnfinished));
            }
            rename_in(p, &cdir, &sdir, &container, &copy)?;
            finish(p, &sdir, &cdir, &stamp_name)?;
            return Ok(report(true));
        }
        // Either name holding nothing: the locked opens below say
        // `NotFound`.
        _ => {}
    }

    let (copy, _copy_held) = closed_copy(p, &cdir, &container, &stamp)?;

    // The source, locked shared: the file its name holds now, the stamp's.
    let (source, _source_held) =
        locked_container(p, &sdir, &container, FileMode::ReadOnly, true).map_err(held)?;
    let sid = p.file_identity(&source).map_err(|raw| io(Op::Open, raw))?;
    // The file it locked is the one its name holds (nothing renamed over it
    // before the lock), and the stamp's.
    let stamped = FileIdentity {
        volume: stamp.source_file_volume,
        file: stamp.source_file_id,
    };
    if identity_at(p, &sdir, &container)? != Some(sid) || sid != stamped {
        // Another store made there after a swap of this copy was cut short
        // (by a version that does not know the mark): the copy is what
        // holds the data, not that one.
        let cut_before = read_stamp(p, &sdir, &name(SWAPPING)?).is_ok_and(|mark| mark == stamp);
        return Err(refused(if cut_before {
            NotWrittenCause::SwapUnfinished
        } else {
            NotWrittenCause::SourceChanged
        }));
    }
    let as_read = View {
        volume: stamp.source_volume,
        generation: stamp.source_generation,
        meta_seq: stamp.source_meta_seq,
        owner_generation: stamp.source_owner_generation,
        clean: stamp.source_clean,
        other: stamp.source_other,
    };
    // A writer's newer slot that later fails to read would leave the record
    // as the stamp has it, its other slot damaged (FORMAT Part IV): a
    // damaged slot hides a writer, now or when the copy read it.
    if read_volume(p, &sdir, &source)? != as_read || as_read.other == OtherSlot::Damaged {
        return Err(refused(NotWrittenCause::SourceChanged));
    }

    // Asked while nothing has changed: from here on it goes through.
    let ev = p.probe(&sdir, &source).map_err(|raw| io(Op::Probe, raw))?;
    refuse_failed_backup(&ev, &trust)?;
    // The store there is one already: only the strict setting refuses.
    refuse_synced(&ev, &trust, false)?;
    let marked = if p.replaces_in_steps() {
        write_mark(p, &sdir, &ev, &stamp)
    } else {
        Ok(())
    };
    let renamed = marked.and_then(|()| rename_in(p, &cdir, &sdir, &container, &copy));
    if let Err(e) = renamed {
        if !matches!(e, Error::DurabilityUnknown { .. }) {
            let _beside_a_store = p.unlink(&sdir, &name(SWAPPING)?);
        }
        return Err(e);
    }
    finish(p, &sdir, &cdir, &stamp_name)?;
    Ok(report(false))
}

/// The copy, locked exclusively, as it was closed.
fn closed_copy<P: Platform>(
    p: &P,
    cdir: &P::Dir,
    container: &FileName,
    stamp: &SourceStamp,
) -> Result<(P::File, P::Lock), Error> {
    let (copy, copy_held) =
        locked_container(p, cdir, container, FileMode::ReadWrite, false).map_err(held)?;
    let c = read_volume(p, cdir, &copy)?;
    if c != closed_view(stamp, &c) {
        return Err(refused(NotWrittenCause::SourceChanged));
    }
    Ok((copy, copy_held))
}

/// Leaves [`SWAPPING`] beside `source`, durably, before the rename.
fn write_mark<P: Platform>(
    p: &P,
    sdir: &P::Dir,
    ev: &Evidence,
    stamp: &SourceStamp,
) -> Result<(), Error> {
    let pool = make_pool(ev, &Layout::v1(12, 12), &StoreOptions::default(), false)?;
    let bytes = stamp.encode().map_err(|_| corrupt())?;
    let mark = name(SWAPPING)?;
    // One of an earlier swap is of another copy.
    match p.unlink(sdir, &mark) {
        Err(raw) if !is_not_found(raw) => return Err(io(Op::Unlink, raw)),
        _ => {}
    }
    write_small(p, sdir, &mark, &pool, 4096, &bytes)
}

/// The copy's container `copy` renamed from `cdir` into `sdir`.
fn rename_in<P: Platform>(
    p: &P,
    cdir: &P::Dir,
    sdir: &P::Dir,
    container: &FileName,
    copy: &P::File,
) -> Result<(), Error> {
    // Two file systems: the rename refuses, nothing moved.
    match p.rename_across(cdir, container, sdir, container, copy) {
        Some(Ok(())) => Ok(()),
        None => Err(Error::unsupported(Capability::Platform)),
        Some(Err(raw)) if is_cross_device(raw) => Err(Error::unsupported(Capability::Platform)),
        // Refused before it moved anything (a program holds the source open
        // without sharing deletes; the source is read-only), else unknown.
        Some(Err(raw)) => {
            Err(unchanged(p, sdir, raw).map_or_else(|| unknown(Op::Rename, raw), refused))
        }
    }
}

/// What no store in `dir` means: a swap cut short between the steps of its
/// rename, or none there.
pub(crate) fn no_store_in<P: Platform>(p: &P, dir: &P::Dir) -> Error {
    match name(SWAPPING).and_then(|n| identity_at(p, dir, &n)) {
        Ok(Some(_)) => refused(NotWrittenCause::SwapUnfinished),
        Ok(None) => Error::not_found(Named::Store),
        Err(e) => e,
    }
}

/// Removes the mark of a swap from beside the store in `dir`, which a
/// writable open holds: a swap cut before its rename left it, and it would
/// speak once that store is moved away. The open's directory flush makes it
/// durable; a mark that stays is looked at again by the next open. Kept where
/// the store, in `file`, is neither of the swap's two: one made there after
/// the cut, and the mark all that says where the data is.
pub(crate) fn forget_swap<P: Platform>(p: &P, dir: &P::Dir, file: &P::File) {
    if p.replaces_in_steps() {
        if let Ok(mark) = name(SWAPPING) {
            let elsewhere = read_stamp(p, dir, &mark).is_ok_and(|s| {
                !read_volume(p, dir, file)
                    .is_ok_and(|v| [s.source_volume, s.copy_volume].contains(&v.volume))
            });
            if !elsewhere {
                let _none = p.unlink(dir, &mark);
            }
        }
    }
}

/// An open refused because another program holds the file (Windows), before
/// anything moved: busy, as the rename's own refusal is.
fn held(e: Error) -> Error {
    match e {
        Error::Io {
            op: Op::Open, raw, ..
        } if is_name_busy(raw) => refused(NotWrittenCause::NameBusy),
        e => e,
    }
}

/// After the rename: the source's directory synced (the new store's name
/// durable before the copy's is let go), then the copy's, then the stamp
/// removed (a stamp left behind is a swap this call finishes when run
/// again).
fn finish<P: Platform>(
    p: &P,
    sdir: &P::Dir,
    cdir: &P::Dir,
    stamp_name: &FileName,
) -> Result<(), Error> {
    if p.replaces_in_steps() {
        let _none = p.unlink(sdir, &name(SWAPPING)?);
    }
    p.sync_dir(sdir).map_err(|raw| unknown(Op::SyncDir, raw))?;
    p.sync_dir(cdir).map_err(|raw| unknown(Op::SyncDir, raw))?;
    // Why a marked copy is swapped in, not refused: the mark doubts one
    // thing, that the copy's name in its own directory is durable, and the
    // rename has just given that name up. The store's bytes were flushed
    // before it ever had the name, and its new name is durable by the sync
    // above. One beside the old store doubted a name now written anew. Left
    // behind, either is taken over by the next copy there.
    let mark = name(COPY_UNPROVED)?;
    let _none = p.unlink(cdir, &mark);
    let _none = p.unlink(sdir, &mark);
    p.unlink(cdir, stamp_name)
        .map_err(|raw| io(Op::Unlink, raw))?;
    p.sync_dir(cdir).map_err(|raw| io(Op::SyncDir, raw))
}

/// The copy's source stamp.
pub(crate) fn read_stamp<P: Platform>(
    p: &P,
    dir: &P::Dir,
    stamp_name: &FileName,
) -> Result<SourceStamp, Error> {
    let file = match p.open_file(dir, stamp_name, FileMode::ReadOnly) {
        Ok(f) => f,
        Err(raw) if is_not_found(raw) => return Err(refused(NotWrittenCause::NoStamp)),
        Err(raw) => return Err(io(Op::Open, raw)),
    };
    let ev = p.probe(dir, &file).map_err(|raw| io(Op::Probe, raw))?;
    let pool = make_pool(&ev, &Layout::v1(12, 12), &StoreOptions::default(), false)?;
    let buf = pool
        .take(4096)
        .map_err(|_| refused(NotWrittenCause::PoolExhausted))?;
    let queue = p
        .queue(QueueConfig::default().with_depth(1))
        .map_err(|raw| io(Op::Queue, raw))?;
    let mut lane = owned_lane(queue, &std::sync::Arc::new(LaneMark::new()), 1);
    // The decoder refuses anything but exactly the stamp's length (a file
    // of a block or more included).
    match run(
        &mut lane,
        IoOp::Read {
            file: &file,
            offset: 0,
            buf,
        },
    ) {
        Ok(Ran::Done {
            buf: Some(b),
            result: Ok(n),
        }) => stamp::decode(&b.as_slice()[..n.min(4096)]).map_err(|_| corrupt()),
        Ok(Ran::Done {
            result: Err(raw), ..
        })
        | Ok(Ran::Abandoned(raw))
        | Err((_, Some(raw))) => Err(io(Op::Read, raw)),
        Err((_, None)) => Err(refused(NotWrittenCause::QueueFull)),
        Ok(Ran::Done { .. }) => Err(corrupt()),
    }
}

/// A container's volume record as the swap compares it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct View {
    pub(crate) volume: [u8; 16],
    generation: u64,
    meta_seq: u64,
    pub(crate) owner_generation: u64,
    clean: bool,
    other: OtherSlot,
}

/// The copy's volume record as its stamp says it was closed; `now` is what
/// it reads as now, for the one field the stamp leaves out (its `meta_seq`:
/// the generations move with every write).
pub(crate) fn closed_view(stamp: &SourceStamp, now: &View) -> View {
    View {
        volume: stamp.copy_volume,
        generation: stamp.copy_generation,
        owner_generation: stamp.copy_owner_generation,
        clean: true,
        other: OtherSlot::Valid {
            generation: stamp.copy_other_generation,
        },
        meta_seq: now.meta_seq,
    }
}

/// The volume record of the container `file` (in `dir`), read as an open
/// reads it, without writing.
pub(crate) fn read_volume<P: Platform>(p: &P, dir: &P::Dir, file: &P::File) -> Result<View, Error> {
    let ev = p.probe(dir, file).map_err(|raw| io(Op::Probe, raw))?;
    let pool = make_pool(&ev, &Layout::v1(16, 16), &StoreOptions::default(), false)?;
    let queue = p
        .queue(QueueConfig::default().with_depth(1))
        .map_err(|raw| io(Op::Queue, raw))?;
    let mut lane = owned_lane(queue, &std::sync::Arc::new(LaneMark::new()), 1);
    let (volume, _layout, found, pair) = find_volume(&mut lane, file, &pool)?;
    let (info, other) = other_slot(&pair.report)?;
    let (owner_generation, clean) = match &found {
        Found::V1(vm) => (vm.owner_generation, false),
        Found::V2(vm) => (vm.base.owner_generation, vm.clean_close),
    };
    Ok(View {
        volume: *volume.as_bytes(),
        generation: info.generation,
        meta_seq: info.meta_seq,
        owner_generation,
        clean,
        other,
    })
}

/// The identity of the file `n` names in `dir`, `None` if nothing.
pub(crate) fn identity_at<P: Platform>(
    p: &P,
    dir: &P::Dir,
    n: &FileName,
) -> Result<Option<FileIdentity>, Error> {
    match p.path_identity(dir, n) {
        Ok(id) => Ok(Some(id)),
        Err(raw) if is_not_found(raw) => Ok(None),
        Err(raw) => Err(io(Op::Open, raw)),
    }
}

fn name(s: &str) -> Result<FileName, Error> {
    FileName::new(s).map_err(|_| refused(NotWrittenCause::InvalidName))
}

fn refused(cause: NotWrittenCause) -> Error {
    Error::NotWritten {
        cause,
        ctx: ErrorContext::default(),
    }
}

fn unknown(op: Op, raw: store_io_core::error::OsError) -> Error {
    Error::DurabilityUnknown {
        op,
        raw: Some(raw),
        ctx: ErrorContext::default(),
    }
}
