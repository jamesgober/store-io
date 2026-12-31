//! Directory mode: whole files replaced atomically.
//!
//! A [`Directory`] holds small objects as ordinary files (a manifest, a
//! `CURRENT` pointer, a configuration). [`Directory::replace`] swaps a file's
//! contents so that after any crash it holds exactly the old bytes or exactly
//! the new ones:
//!
//! 1. write the new bytes to a temporary file in the same directory (direct
//!    I/O), set its exact length, and flush it, data and metadata;
//! 2. rename it over the target (replace-if-exists, POSIX semantics);
//! 3. flush the directory, so the rename itself is durable.
//!
//! Success is reported only after all three. A failure before the rename
//! leaves the target untouched. A failure from the rename on is "durability
//! unknown": the handle is poisoned and refuses every later change, because
//! the directory may now name either version. The one exception is a rename
//! known to have changed nothing: on Windows, over a name another handle
//! holds (removing it, or open without sharing deletes) or one it refuses
//! access to (a read-only file), on a local NTFS or ReFS volume, which is
//! `NotWritten` (`NameBusy`, `AccessDenied`; the temporary file removed,
//! the handle usable) for a replace, and for a batch that already renamed
//! some, `PartlyApplied` (those flushed and durable). A directory flush the
//! platform cannot do is an error, never a success.
//!
//! The device is probed once, with the first file the handle opens, and the
//! durability class decides as it does for a store: unsafe or unverified
//! devices are refused unless the caller's [`Trust`] says otherwise.
//!
//! [`Directory::replace_batch`] replaces many files with one directory
//! flush: every new file written and flushed, then every rename, then the
//! flush. It is **not atomic across files**: a crash may leave some renamed
//! and some not, each file whole, old or new.
//!
//! Reads keep open handles, at most [`DirectoryOptions::open_budget`], the
//! least recently used closed first. A handle is dropped by every
//! `replace`, `replace_batch` and `remove` through this handle of a name
//! that may be the same file (equal folded, or either name non-ASCII: see
//! `dirmode`); a file changed any other way (another handle, another
//! process) is not seen until [`Directory::forget`] drops it. A cached read
//! makes no lookup by name.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use store_io_buf::{BufPool, PoolConfig};
use store_io_core::align::align_up;
use store_io_core::class::{DurabilityClass, ReceiptLabel};
use store_io_core::decide::{ClassDecision, Trust, decide};
use store_io_core::error::{
    CorruptionKind, Error, ErrorContext, FirstCause, Named, NotWrittenCause, Op, OsError,
};
use store_io_platform::{FileMode, FileName, IoOp, Platform, QueueConfig, RawResult};

use crate::dirmode::{HandleCache, Lookup, folded, key_of};
use crate::exec::{QueueSet, Ran, run};
use crate::health::{Health, HealthReport, backup_failed, sleep_now};
use crate::io::{not_written, zero_tail};
use crate::store::{in_doubt, policy_of, space_err};

/// Block granularity of directory-mode transfers.
const BLOCK: u64 = 4096;
/// Largest single transfer.
const CHUNK: usize = 1 << 20;
/// Suffix of the temporary file a replace writes first.
const TEMP_SUFFIX: &str = ".sio-tmp";

/// What stands in every name a file has between its last write and the
/// rename over the name it is to have, where the file system makes that
/// rename in steps ([`Platform::replaces_in_steps`]): the name, this, and
/// [`code`] of the name (`CURRENT.sio9pvx`). It says: whole, and to become
/// that name. Where the name is gone, a crash fell between the steps, and
/// this file is the one it names; beside the name it means nothing. No
/// longer than [`TEMP_SUFFIX`] with the code ([`NAME_MAX`]).
///
/// So that a file of somebody's own is not taken for one, the mark is one
/// that people do not end their names with, and the code has to fit it: one
/// chance in a million. The temporary name ([`TEMP_SUFFIX`]) never reads as
/// one, for no code has a `-` in it.
const READY_MARK: &str = ".sio";
/// Characters of [`code`].
const CODE_LEN: usize = 4;

/// The code of the object name `name` in its ready name: 20 bits of the
/// CRC-32C of `store-io ` and the ASCII characters of the name folded, 5 a
/// character. It is on disk after a crash: never change it.
///
/// Two spellings that Windows takes for one file must give one code, or a
/// leftover of the one is missed by a remove of the other and comes back:
/// so the case is folded, and the other characters (`Ä` and `ä`, whose
/// folding is a table that grows) are left out. The whole name stands before
/// the code and keeps different files apart.
fn code(name: &str) -> String {
    const DIGITS: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    // Begun with something, so that a name without ASCII has no plain code.
    let mut ascii = format!("store-io {}", fold(name));
    ascii.retain(|c| c.is_ascii());
    let sum = store_io_format::crc32c::crc32c(ascii.as_bytes());
    [27, 22, 17, 12]
        .iter()
        .map(|&shift| char::from(DIGITS[(sum >> shift) as usize & 31]))
        .collect()
}

/// The name that `ready` says its file is to have, if `ready` is a ready
/// name.
fn ready_for(ready: &str) -> Option<&str> {
    let (rest, found) = ready.split_at_checked(ready.len().checked_sub(CODE_LEN)?)?;
    let name = rest.strip_suffix(READY_MARK)?;
    (!name.is_empty() && code(name) == found).then_some(name)
}

/// How often, a millisecond apart, a remove looks again for a ready file
/// while another holder has the change lock.
const READY_TRIES: u32 = 50;

/// The file whose exclusive lock a change holds, so one change at a time
/// runs in the directory across handles and processes (the temporary name
/// is then the changer's alone).
const LOCK_NAME: &str = ".sio-lock";
/// Longest object name: room for [`TEMP_SUFFIX`] within a file name.
const NAME_MAX: usize = 255 - TEMP_SUFFIX.len();

fn io(op: Op, raw: OsError) -> Error {
    Error::Io {
        op,
        raw,
        ctx: ErrorContext::default(),
    }
}

/// The cause a rename or a remove in `dir` was refused for before it changed
/// anything, else `None`: whether it changed something is unknown.
pub(crate) fn unchanged<P: Platform>(p: &P, dir: &P::Dir, raw: OsError) -> Option<NotWrittenCause> {
    let not_offered =
        || store_io_core::errno::is_unsupported(raw).then_some(NotWrittenCause::NotOffered);
    let cause = refusal(raw).or_else(not_offered)?;
    p.refused_unchanged(dir, raw).then_some(cause)
}

/// The cause of a refusal by the system that a caller can wait out or lift.
fn refusal(raw: OsError) -> Option<NotWrittenCause> {
    if store_io_core::errno::is_name_busy(raw) {
        Some(NotWrittenCause::NameBusy)
    } else if store_io_core::errno::is_access_denied(raw) {
        Some(NotWrittenCause::AccessDenied)
    } else {
        None
    }
}

/// What a crash left of a replace, `ready`, could not be finished: the error
/// names it, for the caller asked for another file.
fn leftover(ready: &FileName, op: Op, raw: OsError, cause: Option<NotWrittenCause>) -> Error {
    let ctx = ErrorContext::default().with_file(ready.as_str());
    match cause {
        Some(cause) => not_written(cause, ctx),
        None => Error::Io { op, raw, ctx },
    }
}

/// The names a change of one file uses.
struct Names {
    target: FileName,
    /// `target` and [`TEMP_SUFFIX`].
    temp: FileName,
    /// `target`, [`READY_MARK`] and its [`code`].
    ready: FileName,
}

impl Names {
    fn of(name: &str) -> Result<Self, Error> {
        Ok(Self {
            target: object_name(name)?,
            temp: name_of(&format!("{name}{TEMP_SUFFIX}"))?,
            ready: name_of(&format!("{name}{READY_MARK}{}", code(name)))?,
        })
    }
}

/// Why [`Directory::put_in_place`] did not.
enum PutError {
    /// Nothing changed.
    Refused(NotWrittenCause),
    /// What changed is not known; the handle is poisoned.
    Unknown(Error),
}

impl PutError {
    fn into_error(self) -> Error {
        match self {
            Self::Refused(cause) => not_written(cause, ErrorContext::default()),
            Self::Unknown(e) => e,
        }
    }
}

fn name_of(name: &str) -> Result<FileName, Error> {
    FileName::new(name)
        .map_err(|_| not_written(NotWrittenCause::InvalidName, ErrorContext::default()))
}

/// An object's name: a file name that leaves room for the temporary suffix
/// and never resolves to one of the directory's own files (a temporary
/// file or the lock, which a change would otherwise remove or overwrite),
/// to the directory itself, or to another file through a platform's
/// aliases (short names, devices, trimmed trailing characters). Names that
/// differ only in case, or in ignorable code points, may still be one file
/// on a case-insensitive file system, as `A` and `a` always were. Refused,
/// on every platform alike so names stay portable:
///
/// - longer than [`NAME_MAX`];
/// - empty or ending in `.` or a space once ignorable code points are
///   dropped (Windows drops trailing dots and spaces: `x.` is `x`, `...` is
///   the directory itself; and `.\u{200C}` is `.`, `\u{200C}` nothing, on
///   file systems that drop ignorables);
/// - shaped like a Windows short name (`SIO-LO~1`, `X~1.SIO`), which can
///   alias any long name;
/// - a Windows device name (`NUL`, `COM1`, `CON.txt`, ...);
/// - the lock file or a temporary file's name, compared as a
///   case-insensitive file system compares names: case folded (every
///   character a file system may take for ASCII included: `ſ` is `s`, `K`
///   (Kelvin) is `k` and `ı` is `i` there, and fullwidth forms, the one
///   dot leader, the small full stop and the small hyphen-minus are their
///   ASCII to ZFS with `normalization=formKC`,
///   so `x.sıo-tmp` and `x．sio-tmp` are refused as `x.sio-tmp` is; other
///   compatibility forms that only NFKC maps to ASCII are not) and
///   ignorable code points dropped (HFS+, and Linux case-folding directories, skip them:
///   `.sio\u{200C}-lock` is `.sio-lock` there). Elsewhere in a name they
///   are kept: a word with a zero-width non-joiner is a name like any
///   other.
fn object_name(name: &str) -> Result<FileName, Error> {
    // Ignorable code points dropped, as case-insensitive file systems drop
    // them when comparing names.
    let folded = fold(name);
    // Empty or ending in `.` or a space once folded (`x.`, `...`,
    // `.\u{200C}`): the directory itself, its parent, or a name Windows
    // trims.
    let trimmed = folded.is_empty() || folded.ends_with(['.', ' ']);
    let own = folded.ends_with(TEMP_SUFFIX) || ready_for(&folded).is_some() || folded == LOCK_NAME;
    let too_long = name.len() > NAME_MAX;
    let alias = short_name_shaped(name) || device_name(name);
    if too_long || alias || trimmed || own {
        return Err(not_written(
            NotWrittenCause::InvalidName,
            ErrorContext::default(),
        ));
    }
    name_of(name)
}

/// `name` as a case-insensitive file system compares it (case folded,
/// ignorable code points dropped).
fn fold(name: &str) -> String {
    folded(name, ignorable)
}

/// Whether `name` has the shape of a Windows 8.3 short name: a base of at
/// most 8 characters ending in `~` and digits (what comes before may hold
/// `~` itself: `A~BCDE~1`, `~$DOCU~1`), then optionally `.` and at most 3
/// characters.
fn short_name_shaped(name: &str) -> bool {
    let (base, ext) = name.split_once('.').unwrap_or((name, ""));
    let Some((_, digits)) = base.rsplit_once('~') else {
        return false;
    };
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && base.chars().count() <= 8
        && ext.chars().count() <= 3
        && !ext.contains('.')
}

/// Whether case-insensitive file systems ignore `c` when comparing names:
/// Unicode's Default_Ignorable_Code_Point (Linux case-folding directories
/// drop all of them; HFS+ a subset).
fn ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{AD}'
            | '\u{34F}'
            | '\u{61C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFF8}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}'
    )
}

/// Whether `name` is a Windows device name, with or without an extension
/// (older Windows treats `NUL.txt` as the device too), in any case.
fn device_name(name: &str) -> bool {
    FileName::new(name).is_ok_and(|n| n.is_device_name())
}

/// How a [`Directory`] is opened.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DirectoryOptions {
    /// Create the directory, and sync its parent, if it does not exist
    /// (default: an absent one is `NotFound`).
    pub create: bool,
    /// Applied when the device is probed.
    pub trust: Trust,
    /// Files `read` keeps open, at most (default 64, at least 1): the least
    /// recently used is closed first.
    pub open_budget: usize,
    /// The largest object the handle writes or reads (default
    /// [`Self::DEFAULT_MAX_OBJECT`]): a larger `replace` is refused before
    /// anything is written, and a file found larger is refused by `read`
    /// before anything is allocated (a damaged, replaced or sparse file of
    /// any length costs its reader nothing then).
    pub max_object: u64,
}

impl Default for DirectoryOptions {
    fn default() -> Self {
        Self {
            create: false,
            trust: Trust::default(),
            open_budget: 64,
            max_object: Self::DEFAULT_MAX_OBJECT,
        }
    }
}

impl DirectoryOptions {
    /// The default of [`Self::max_object`]: 16 MiB.
    pub const DEFAULT_MAX_OBJECT: u64 = 16 << 20;

    /// Sets [`Self::create`].
    #[must_use]
    pub fn with_create(mut self, create: bool) -> Self {
        self.create = create;
        self
    }

    /// Sets [`Self::trust`].
    #[must_use]
    pub fn with_trust(mut self, trust: Trust) -> Self {
        self.trust = trust;
        self
    }

    /// Sets [`Self::open_budget`] (0: the open fails
    /// `NotWritten(InvalidOptions)`).
    #[must_use]
    pub fn with_open_budget(mut self, n: usize) -> Self {
        self.open_budget = n;
        self
    }

    /// Sets [`Self::max_object`].
    #[must_use]
    pub fn with_max_object(mut self, max: u64) -> Self {
        self.max_object = max;
        self
    }
}

/// A [`Directory::replace_batch`] that failed: the error, and how many of
/// the batch's renames were done.
///
/// Renames run in batch order, so the files renamed are the first
/// [`renamed`](Self::renamed) of the batch. Unless the error is the final
/// directory flush's, the rest were not renamed, except that the item at
/// index `renamed` may or may not have been when the error is its own
/// rename's (`DurabilityUnknown`). None of them is known durable when the
/// error is `DurabilityUnknown`, which poisons the handle. A rename meeting
/// a name another handle holds, or one it refuses access to (`AccessDenied`
/// in place of `NameBusy` here), on Windows and a local NTFS or ReFS
/// volume, changed nothing: with
/// `renamed` 0 the error is `NotWritten(NameBusy)` (no target changed); with
/// `renamed` n > 0 it is `PartlyApplied { done: n, cause: NameBusy }`, the
/// first n new and durable, the rest old, every temporary file removed, the
/// handle usable. Converted into [`Error`] (`?`), the error keeps that
/// count.
#[derive(Debug)]
#[non_exhaustive]
pub struct BatchError {
    /// What failed.
    pub error: Error,
    /// The batch's renames done before it failed.
    pub renamed: usize,
}

impl BatchError {
    fn before(error: Error) -> Self {
        Self { error, renamed: 0 }
    }
}

impl core::fmt::Display for BatchError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} ({} renamed)", self.error, self.renamed)
    }
}

impl std::error::Error for BatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// [`BatchError::error`] alone, as `?` gives it. [`BatchError::renamed`] is
/// lost where the error does not say it itself (`PartlyApplied` does,
/// `DurabilityUnknown` does not): look at the `BatchError` where the number
/// of changes made matters.
impl From<BatchError> for Error {
    fn from(e: BatchError) -> Self {
        e.error
    }
}

/// A change to a [`Directory`] that is durable, and at which class.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DirectoryReceipt {
    /// The durability class of the directory's device. `None` until a
    /// `replace` or a `replace_batch` with an object has probed the device:
    /// a `remove`, a `sync` or an empty batch before that.
    pub class: Option<DurabilityClass>,
    /// Why the class is trusted; `None` as for `class`.
    pub label: Option<ReceiptLabel>,
}

/// A directory of small objects, each replaced atomically.
pub struct Directory<P: Platform> {
    platform: P,
    dir: P::Dir,
    trust: Trust,
    decision: OnceLock<ClassDecision>,
    /// The drive's health, once probed as `PowerSafe`; set before
    /// `decision`.
    health: OnceLock<Health>,
    poisoned: OnceLock<FirstCause>,
    pool: BufPool,
    queue: QueueSet<P::Queue>,
    /// Serialises this handle's replaces and removes; across handles and
    /// processes, the lock on [`LOCK_NAME`] serialises replaces.
    change: Mutex<()>,
    /// This handle's own open of [`LOCK_NAME`] (opened on first change):
    /// each replace locks it, so the lock is this handle's open file
    /// description, and a lock taken there excludes every other handle.
    /// Kept for the handle's life: the lock file must not be deleted while
    /// a handle is open.
    lock_file: OnceLock<P::File>,
    /// The directory flush probed at open failed: every change is refused
    /// before any write, since its rename could never be made durable.
    dir_flush: Option<OsError>,
    /// The largest object written or read ([`DirectoryOptions::max_object`]).
    max_object: u64,
    /// Files `read` keeps open, by name.
    cache: HandleCache<P::File>,
}

impl<P: Platform> core::fmt::Debug for Directory<P> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Directory")
            .field("class", &self.class())
            .field("poisoned", &self.poisoned.get().is_some())
            .finish()
    }
}

impl<P: Platform> Directory<P> {
    /// Opens the directory at `path` as `opts` say, creating it (and
    /// syncing its parent) with [`DirectoryOptions::create`]. It also tries
    /// a directory flush: if that fails, the handle still reads, but every
    /// `replace`, `remove` and `sync` is refused before any write, since no
    /// change could be made durable. On Windows it also finishes a replace
    /// that a crash cut short ([`Self::replace`]), where it can.
    ///
    /// # Errors
    ///
    /// `NotFound` if it does not exist and is not to be created; `Io`;
    /// `NotWritten(InvalidOptions)` for an open budget of 0 (before
    /// anything is opened).
    pub fn open(platform: P, path: &Path, opts: &DirectoryOptions) -> Result<Self, Error> {
        if opts.open_budget == 0 {
            return Err(not_written(
                NotWrittenCause::InvalidOptions,
                ErrorContext::default(),
            ));
        }
        let dir = platform.open_dir(path, opts.create).map_err(|raw| {
            if store_io_core::errno::is_not_found(raw) {
                Error::not_found(Named::Store)
            } else {
                io(Op::Open, raw)
            }
        })?;
        let queue = platform
            .queue(QueueConfig::default().with_depth(8))
            .map_err(|raw| io(Op::Queue, raw))?;
        let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, CHUNK, 4))
            .map_err(|_| not_written(NotWrittenCause::PoolExhausted, ErrorContext::default()))?;
        // Every change depends on a directory flush; learn now, before any
        // write, whether this directory can do one.
        let dir_flush = platform.sync_dir(&dir).err();
        let opened = Self {
            platform,
            dir,
            trust: opts.trust.clone(),
            decision: OnceLock::new(),
            health: OnceLock::new(),
            poisoned: OnceLock::new(),
            pool,
            queue: QueueSet::new(vec![queue], 8),
            change: Mutex::new(()),
            lock_file: OnceLock::new(),
            dir_flush,
            max_object: opts.max_object,
            cache: HandleCache::new(opts.open_budget),
        };
        opened.finish_replaces();
        Ok(opened)
    }

    /// Gives every file a crash left between the steps of a rename the name
    /// it was to have, so that whoever lists the directory finds it. As far
    /// as it can: where it cannot (another handle is changing the directory,
    /// a read-only file system), a `read` finds the file all the same, and
    /// the next change of the name finishes it or fails. One beside its file
    /// stays, for the next change of the name to remove: nothing is lost by
    /// it, and an open deletes nothing.
    fn finish_replaces(&self) {
        if self.dir_flush.is_some() || !self.platform.replaces_in_steps() {
            return;
        }
        let Ok(left) = self.platform.names_containing(&self.dir, READY_MARK) else {
            return;
        };
        if !left.iter().any(|n| ready_for(n.as_str()).is_some()) {
            return;
        }
        let _one_at_a_time = self.change.lock().unwrap_or_else(PoisonError::into_inner);
        let Ok(_owner) = self.change_lock() else {
            return;
        };
        for ready in left {
            let Some(Ok(target)) = ready_for(ready.as_str()).map(object_name) else {
                continue;
            };
            if let Ok(file) = self
                .platform
                .open_file(&self.dir, &ready, FileMode::ReadWrite)
            {
                let _there_or_later = self
                    .platform
                    .rename_noreplace(&self.dir, &ready, &target, &file);
            }
        }
    }

    /// Before a change of `target`, under the change lock: `ready`, if a
    /// crash left it, becomes `target` where nothing has that name, and is
    /// removed where something has. Durable with the directory's next flush,
    /// and as good before it: a crash leaves `ready` again.
    fn finish_replace(&self, target: &FileName, ready: &FileName) -> Result<(), Error> {
        let p = &self.platform;
        if !p.replaces_in_steps() {
            return Ok(());
        }
        let file = match p.open_file(&self.dir, ready, FileMode::ReadWrite) {
            Ok(f) => f,
            Err(raw) if store_io_core::errno::is_not_found(raw) => return Ok(()),
            // Nothing changed yet, on any file system.
            Err(raw) => return Err(leftover(ready, Op::Open, raw, refusal(raw))),
        };
        let kept = |op, raw| leftover(ready, op, raw, unchanged(p, &self.dir, raw));
        match p.rename_noreplace(&self.dir, ready, target, &file) {
            Ok(()) => Ok(()),
            Err(raw) if store_io_core::errno::is_already_exists(raw) => {
                drop(file);
                p.unlink(&self.dir, ready)
                    .map_err(|raw| kept(Op::Unlink, raw))
            }
            Err(raw) => Err(kept(Op::Rename, raw)),
        }
    }

    /// Before a remove of `target`: a `ready` a crash left would come back as
    /// the file, so it is finished first, under the change lock. One that a
    /// replace going on elsewhere made is gone in a moment (the two orders
    /// are both right), so with the lock taken it is looked for again.
    fn settle_ready(&self, target: &FileName, ready: &FileName) -> Result<(), Error> {
        if !self.platform.replaces_in_steps() {
            return Ok(());
        }
        let mut tries = 0;
        loop {
            match self.platform.path_identity(&self.dir, ready) {
                Err(raw) if store_io_core::errno::is_not_found(raw) => return Ok(()),
                _ => {}
            }
            match self.change_lock() {
                Ok(_owner) => return self.finish_replace(target, ready),
                Err(Error::Locked) if tries < READY_TRIES => tries += 1,
                Err(e) => return Err(e),
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// The new file `file`, written and flushed as `names.temp`, renamed over
    /// `names.target`; `None` for a file closed before, where the platform
    /// renames by name. In steps, it is named `names.ready` before.
    ///
    /// # Errors
    ///
    /// The refusal, known to have changed nothing (the new file removed as
    /// far as it can be), else `DurabilityUnknown`, the handle poisoned.
    fn put_in_place(&self, names: &Names, file: Option<P::File>) -> Result<(), PutError> {
        let p = &self.platform;
        let unknown = |op, raw| PutError::Unknown(self.poison(op, raw));
        // Only over a file: a rename to a free name is one step.
        let steps = p.replaces_in_steps()
            && !matches!(p.path_identity(&self.dir, &names.target),
                Err(raw) if store_io_core::errno::is_not_found(raw));
        let mut from = &names.temp;
        let renamed = match &file {
            Some(f) if steps => {
                let first = p.rename_noreplace(&self.dir, &names.temp, &names.ready, f);
                if first.is_ok() {
                    from = &names.ready;
                }
                first.and_then(|()| p.rename_replace(&self.dir, from, &names.target, f))
            }
            Some(f) => p.rename_replace(&self.dir, from, &names.target, f),
            None => match p.rename_replace_closed(&self.dir, from, &names.target) {
                Some(r) => r,
                // A platform that said it renames by name and then cannot:
                // nothing was renamed, but treat it as unknown.
                None => {
                    debug_assert!(false, "renames_by_name() without rename_replace_closed");
                    return Err(unknown(Op::Rename, None));
                }
            },
        };
        drop(file);
        let Err(raw) = renamed else { return Ok(()) };
        let Some(cause) = unchanged(p, &self.dir, raw) else {
            return Err(unknown(Op::Rename, Some(raw)));
        };
        let removed = p.unlink(&self.dir, from);
        if from == &names.ready {
            // Left behind, or back after a crash, it would become the file
            // once the name it was refused is gone: not after this call said
            // that nothing changed.
            if let Err(raw) = removed {
                if !store_io_core::errno::is_not_found(raw) {
                    return Err(unknown(Op::Unlink, Some(raw)));
                }
            }
            p.sync_dir(&self.dir)
                .map_err(|raw| unknown(Op::SyncDir, Some(raw)))?;
        }
        Err(PutError::Refused(cause))
    }

    /// The largest object this handle writes or reads.
    #[must_use]
    pub fn max_object(&self) -> u64 {
        self.max_object
    }

    /// The durability class of the directory's device, once a file has been
    /// opened through this handle.
    #[must_use]
    pub fn class(&self) -> Option<DurabilityClass> {
        self.decision.get().map(|d| d.class)
    }

    /// The class decision (evidence, reasons, label), once probed.
    #[must_use]
    pub fn decision(&self) -> Option<&ClassDecision> {
        self.decision.get()
    }

    /// What a change that just became durable is durable at. `Poisoned`
    /// once the drive has reported its backup failed and the trust does not
    /// carry such a drive: the handle changes nothing more. A change asks
    /// before it takes the change locks too, so that nobody else waits for
    /// the drive with it.
    fn receipt(&self) -> Result<DirectoryReceipt, Error> {
        let known = self.decision.get().map(|d| (d.class, d.label));
        let known = match self.health.get() {
            None => known,
            // Every change ends with flushes, whatever its class.
            Some(h) => match h.now(Vec::new, true) {
                Some(p) => Some((p.class, p.label)),
                None => return Err(self.stop_for_backup()),
            },
        };
        Ok(DirectoryReceipt {
            class: known.map(|(c, _)| c),
            label: known.map(|(_, l)| l),
        })
    }

    /// [`Self::receipt`] for a change just made, which is in place whatever
    /// the drive says of itself.
    fn receipt_of_change(&self) -> Result<DirectoryReceipt, Error> {
        self.receipt().map_err(|e| in_doubt(e, None))
    }

    #[cold]
    fn stop_for_backup(&self) -> Error {
        Error::Poisoned {
            first: self.poisoned.get_or_init(backup_failed).clone(),
        }
    }

    /// As a look that a change started comes back: see `Store::look_alone`.
    #[cfg(feature = "sim-hooks")]
    #[doc(hidden)]
    pub fn look_alone(&self) {
        if let Some(health) = self.health.get() {
            let _report = health.report(Vec::new);
        }
    }

    /// Asks the drive for its health now, and says what is known, as
    /// [`Store::health`](crate::Store::health) does for a store. A change
    /// asks for it too, at most every ten seconds. Before the first
    /// `replace` has probed the device nothing is asked
    /// ([`HealthState::NotNeeded`](crate::HealthState::NotNeeded)).
    #[must_use]
    pub fn health(&self) -> HealthReport {
        let Some(health) = self.health.get() else {
            return HealthReport::not_needed();
        };
        let report = health.report(Vec::new);
        if health.peek().is_none() {
            let _said_by_the_report = self.stop_for_backup();
        }
        report
    }

    /// Probes the device with `file` the first time, and refuses unsafe or
    /// unverified devices as the trust settings require.
    fn admit(&self, file: &P::File) -> Result<(), Error> {
        if self.decision.get().is_none() {
            let looked = sleep_now(&self.platform);
            let ev = self
                .platform
                .probe(&self.dir, file)
                .map_err(|raw| io(Op::Probe, raw))?;
            crate::store::refuse_synced(&ev, &self.trust, false)?;
            let decision = decide(&ev, &self.trust);
            if decision.class == DurabilityClass::PowerSafe {
                let _first = self.health.set(Health::new(
                    &self.platform,
                    (&self.dir, file),
                    &ev,
                    &self.trust,
                    policy_of(&decision),
                    looked,
                ));
            }
            let _first = self.decision.set(decision);
        }
        match self.decision.get() {
            Some(d) => crate::store::refuse(d),
            None => Err(not_written(
                NotWrittenCause::NotReady,
                ErrorContext::default(),
            )),
        }
    }

    fn poison(&self, op: Op, raw: Option<OsError>) -> Error {
        let _first_kept = self.poisoned.set(FirstCause::new(Some(op), raw));
        Error::DurabilityUnknown {
            op,
            raw,
            ctx: ErrorContext::default(),
        }
    }

    fn writable(&self) -> Result<(), Error> {
        if let Some(first) = self.poisoned.get() {
            return Err(Error::Poisoned {
                first: first.clone(),
            });
        }
        match self.dir_flush {
            None => Ok(()),
            Some(raw) if store_io_core::errno::is_unsupported(raw) => Err(Error::unsupported(
                store_io_core::error::Capability::DirectoryFlush,
            )),
            Some(raw) => Err(io(Op::SyncDir, raw)),
        }
    }

    /// Replaces the file `name` with `data`, atomically and durably: after
    /// any crash the file holds exactly the old or exactly the new bytes, and
    /// once this returns, exactly the new ones. (NTFS renames over a file in
    /// two steps, and a crash between them leaves the new file under the name
    /// `<name>.sio????` alone: [`Self::open`] gives it its name, and
    /// [`Self::read`] finds it before that.) One replace runs at a time in
    /// the directory: while another handle or process is replacing, this
    /// fails `Locked` with nothing written (the caller retries). Every
    /// writer must take the lock for that to hold: a process of a version
    /// before 0.5 does not. The lock is the file `.sio-lock` in the
    /// directory, created on first use and kept; delete it only while no
    /// `Directory` is open on the directory (an open handle keeps locking
    /// the file it opened, so a new one beside it splits the writers).
    ///
    /// On Windows file systems without POSIX rename semantics (FAT, some
    /// network shares), a rename over a file still open fails: this handle
    /// closes its own cached handle on the name first, but a read of the
    /// name in flight on another thread, or another handle's cache, makes
    /// the rename fail and poisons the handle. NTFS is not affected,
    /// nor is ReFS on Windows Server 2025; ReFS on Windows Server 2022 is.
    ///
    /// # Errors
    ///
    /// `Locked` while another handle or process replaces in the directory;
    /// `Io(Lock)` if the file system cannot lock at all.
    /// `NotWritten(InvalidName)` for a name that could resolve to another
    /// file: longer than 247 bytes; shaped like a Windows short name (`~`
    /// and digits) or a Windows device name; and, compared as a
    /// case-insensitive file system compares names (case folded, ignorable
    /// code points dropped), empty, ending in `.` or a space, or the
    /// directory's own `.sio-lock` or a name ending in `.sio-tmp` or
    /// the name such a new file has.
    /// `Unsupported(DirectoryFlush)` or `Io(SyncDir)` when the directory
    /// cannot be flushed (found at open; nothing is written).
    /// `NotWritten(TooLarge)` for `data` longer than [`Self::max_object`].
    /// `NotWritten`, `UnsafeDevice`, `Unverified`, `NoSpace` or `Io` before
    /// anything reached the device (the target is untouched).
    /// `NotWritten(NameBusy)` (Windows, a local NTFS or ReFS volume) when
    /// another handle or process holds the name: the rename over it failed
    /// and changed nothing, the new file is removed, and the handle is not
    /// poisoned; replace again. (Where the new file cannot be removed, held
    /// open too, it is `DurabilityUnknown`: it would become the file once
    /// the old one is gone.) The one that holds the name has the file open without
    /// sharing deletes, or it is removing it: a removed name stays until
    /// the remover's handle closes. On any other file system that failure
    /// is `DurabilityUnknown`: one that replaces in steps may have changed
    /// something first. `NotWritten(AccessDenied)`, on the same volumes and
    /// as harmless, when the system refuses the rename, as over a read-only
    /// file. Both can be about the `<name>.sio????` a crash left, which a
    /// replace finishes first: the error then names it.
    /// `DurabilityUnknown` if a write, the length update or the flush of the
    /// new bytes failed (the target is untouched) or anything else from the
    /// rename on failed (the directory may name either version); the handle
    /// is then poisoned and later changes fail with `Poisoned`.
    pub fn replace(&self, name: &str, data: &[u8]) -> Result<DirectoryReceipt, Error> {
        self.writable()?;
        if data.len() as u64 > self.max_object {
            return Err(not_written(
                NotWrittenCause::TooLarge,
                ErrorContext::default(),
            ));
        }
        let names = Names::of(name)?;
        let Names {
            target,
            temp,
            ready,
        } = &names;
        let _asked = self.receipt()?;
        let _one_at_a_time = self.change.lock().unwrap_or_else(PoisonError::into_inner);
        // Poisoned while this call waited for the handle's lock.
        self.writable()?;
        // One changer in the directory, across handles and processes: the
        // temporary name below is ours alone.
        let _owner = self.change_lock()?;
        // One a crash left between a rename's steps is the live version.
        self.finish_replace(target, ready)?;
        // A leftover under the temporary name never is.
        let _absent_or_removed = self.platform.unlink(&self.dir, temp);
        let file = self
            .platform
            .create_file(&self.dir, temp)
            .map_err(|raw| space_err(Op::Create, raw, 0))?;
        if let Err(e) = self.admit(&file).and_then(|()| self.fill(&file, data)) {
            drop(file);
            let _cleanup = self.platform.unlink(&self.dir, temp);
            return Err(e);
        }
        // The commit point: not after a poison seen here (a failed `sync`
        // on this handle poisons without the change lock, so one landing
        // after this check still commits; then the two calls overlapped,
        // and this replace's own directory flush decides its result).
        if let Some(first) = self.poisoned.get() {
            drop(file);
            let _cleanup = self.platform.unlink(&self.dir, temp);
            return Err(Error::Poisoned {
                first: first.clone(),
            });
        }
        // No handle of ours on the target while it is renamed over (a
        // legacy rename fails on an open target), and none kept after.
        self.forget(name);
        // From here on the directory may name either version.
        let put = self.put_in_place(&names, Some(file));
        self.forget(name);
        put.map_err(PutError::into_error)?;
        self.platform
            .sync_dir(&self.dir)
            .map_err(|raw| self.poison(Op::SyncDir, Some(raw)))?;
        self.receipt_of_change()
    }

    /// Replaces many files with one directory flush: every new file written
    /// and flushed, then every rename in the batch's order, then one flush
    /// of the directory. Each file ends whole, old or new, as with
    /// [`Self::replace`], but the batch is **not atomic across files**: a
    /// crash may leave some renamed and some not. Once this returns `Ok`,
    /// every file holds its new bytes durably. An empty batch writes
    /// nothing (on a poisoned handle it returns `Poisoned`).
    ///
    /// The batch holds the directory's change lock throughout, as
    /// [`Self::replace`] does. Where the platform renames by name (Linux,
    /// macOS) each new file is closed once flushed; where it renames by
    /// handle (Windows) each stays open until its rename, so a batch holds
    /// one open file per item there. The legacy-rename limit of
    /// [`Self::replace`] applies to each rename.
    ///
    /// A name given twice is refused, compared folded and then with each
    /// character's Unicode uppercase lowercased (`Ä` and `ä`, `ς` and `σ`,
    /// `µ` and `μ` are one name; `ß` and `ss` are too, even on a
    /// case-sensitive file system). Two spellings of one
    /// name under Unicode normalization (`é` as one code point and as `e`
    /// and a combining accent) are not detected: on a file system that
    /// treats them as one file, the batch leaves that file whole, holding
    /// one of the two items' bytes, and may fail its later rename and
    /// poison the handle.
    ///
    /// # Errors
    ///
    /// A [`BatchError`]: the error and the renames done. Every error before
    /// the first rename has `renamed` 0 and leaves every target untouched.
    /// Refused before anything is written: a name refused as
    /// [`Self::replace`] refuses it (`NotWritten(InvalidName)`); a name
    /// given twice (`NotWritten(InvalidOptions)`); an item longer than
    /// [`Self::max_object`] (`NotWritten(TooLarge)`); `Poisoned`,
    /// `Unsupported(DirectoryFlush)` and `Io(SyncDir)` as for
    /// [`Self::replace`] (an empty batch too). Then, with nothing renamed:
    /// `Locked` or `Io(Lock)`; `Io(Open)` opening an existing `.sio-lock`;
    /// `NoSpace` or `Io(Create)` creating a new file; `UnsafeDevice`, `Unverified` or
    /// `Io(Probe)` from the device check; `NoSpace` or `Io(Allocate)`
    /// allocating; `Io(Open | Rename | Unlink)` for a leftover of a crash
    /// that cannot be finished first (Windows);
    /// `NotWritten(PoolExhausted)` or `NotWritten(QueueFull)`;
    /// `Io(Write)` when a write's submission is refused (nothing was
    /// written; the handle is not poisoned); `Poisoned` if the handle was
    /// poisoned meanwhile. A rename meeting a name held by another
    /// handle or process (Windows, as for [`Self::replace`]), or one it
    /// refuses access to (`AccessDenied` in place of `NameBusy` below),
    /// changed nothing; no later item is renamed, their new files are cleaned up,
    /// and the handle is not poisoned: `NotWritten(NameBusy)` with
    /// `renamed` 0 (no target changed), else `PartlyApplied { done:
    /// renamed, cause: NameBusy }`, the `renamed` items before it flushed
    /// first, so new and durable (a failed flush of those is
    /// `DurabilityUnknown`). `DurabilityUnknown`,
    /// poisoning the handle: a failed or short write completion, a failed
    /// length update or flush of a new file (`renamed` 0), or any other
    /// failure from the first rename on (`renamed` saying how far the
    /// renames got).
    pub fn replace_batch(&self, items: &[(&str, &[u8])]) -> Result<DirectoryReceipt, BatchError> {
        self.writable().map_err(BatchError::before)?;
        let mut names = Vec::with_capacity(items.len());
        let mut keys = Vec::with_capacity(items.len());
        let mut seen = std::collections::HashSet::with_capacity(items.len());
        for &(name, data) in items {
            let too_large = data.len() as u64 > self.max_object;
            if too_large {
                return Err(BatchError::before(not_written(
                    NotWrittenCause::TooLarge,
                    ErrorContext::default(),
                )));
            }
            let own = Names::of(name).map_err(BatchError::before)?;
            let key = key_of(name, fold);
            // Non-ASCII case too (`Ä` and `ä`, `ς` and `σ`: each
            // character's uppercase lowercased); normalization is not.
            let lower: String = key
                .0
                .chars()
                .flat_map(|c| c.to_uppercase().flat_map(char::to_lowercase))
                .collect();
            if !seen.insert(lower) {
                return Err(BatchError::before(not_written(
                    NotWrittenCause::InvalidOptions,
                    ErrorContext::default(),
                )));
            }
            names.push(own);
            keys.push(key);
        }
        if items.is_empty() {
            return self.receipt().map_err(BatchError::before);
        }
        let _asked = self.receipt().map_err(BatchError::before)?;
        let _one_at_a_time = self.change.lock().unwrap_or_else(PoisonError::into_inner);
        self.writable().map_err(BatchError::before)?;
        let _owner = self.change_lock().map_err(BatchError::before)?;
        // Every new file written and flushed before any rename. Closed once
        // flushed where renames go by name (`None`), else kept to rename by.
        let by_name = self.platform.renames_by_name() && !self.platform.replaces_in_steps();
        let mut files: Vec<Option<P::File>> = Vec::with_capacity(items.len());
        let cleanup = |files: Vec<Option<P::File>>| {
            let made = files.len();
            drop(files);
            for n in names.iter().take(made) {
                let _absent_or_removed = self.platform.unlink(&self.dir, &n.temp);
            }
        };
        // What a crash left between a rename's steps is the live version.
        for n in &names {
            self.finish_replace(&n.target, &n.ready)
                .map_err(BatchError::before)?;
        }
        for (&(_, data), Names { temp, .. }) in items.iter().zip(&names) {
            // A leftover under the temporary name never is.
            let _absent_or_removed = self.platform.unlink(&self.dir, temp);
            let file = match self.platform.create_file(&self.dir, temp) {
                Ok(f) => f,
                Err(raw) => {
                    cleanup(files);
                    return Err(BatchError::before(space_err(Op::Create, raw, 0)));
                }
            };
            if let Err(e) = self.admit(&file).and_then(|()| self.fill(&file, data)) {
                files.push(Some(file));
                cleanup(files);
                return Err(BatchError::before(e));
            }
            files.push(if by_name { None } else { Some(file) });
        }
        // The commit point, as for `replace`.
        if let Some(first) = self.poisoned.get() {
            cleanup(files);
            return Err(BatchError::before(Error::Poisoned {
                first: first.clone(),
            }));
        }
        // From here on the directory may name either version of each file.
        let mut renamed = 0;
        let mut stopped = None;
        let mut result = Ok(());
        for ((file, names), key) in files.into_iter().zip(&names).zip(&keys) {
            if result.is_err() {
                // Never renamed: a leftover the next change removes anyway.
                drop(file);
                let _absent_or_removed = self.platform.unlink(&self.dir, &names.temp);
                continue;
            }
            // No handle of ours on the target while it is renamed over.
            self.cache.invalidate(std::slice::from_ref(key), fold);
            match self.put_in_place(names, file) {
                Ok(()) => renamed += 1,
                Err(e) => {
                    // Refused before it changed anything; no later one is
                    // tried.
                    if let PutError::Refused(cause) = &e {
                        stopped = Some(*cause);
                    }
                    result = Err(e.into_error());
                }
            }
        }
        // None kept after, whatever a read did meanwhile.
        self.cache.invalidate(&keys, fold);
        let sync = || {
            self.platform
                .sync_dir(&self.dir)
                .map_err(|raw| self.poison(Op::SyncDir, Some(raw)))
        };
        let flushed = match (result, stopped) {
            (Ok(()), _) => sync(),
            // Targets changed before the refused name: flushed, so durable,
            // and reported as partly applied, never as `NotWritten` (which
            // promises no target changed). Durable only if the drive still
            // keeps what it takes, as for a whole batch.
            (Err(_), Some(cause)) if renamed > 0 => sync()
                .and_then(|()| self.receipt_of_change())
                .and(Err(Error::partly_applied(renamed, cause))),
            (Err(e), _) => Err(e),
        };
        flushed
            .and_then(|()| self.receipt_of_change())
            .map_err(|error| BatchError { error, renamed })
    }

    /// Drops the handle `read` keeps for `name`, if any, and for every name
    /// that may be the same file: equal with case folded and ignorable code
    /// points dropped; every non-ASCII name; and, when `name` has a
    /// non-ASCII character, every name (non-ASCII case, normalization and
    /// compatibility forms differ by file system, so this drops more than it
    /// must). Use it after `name` was changed other
    /// than through this handle (another handle, another process), which
    /// the cache cannot see. A read in flight keeps its own handle.
    pub fn forget(&self, name: &str) {
        self.cache.invalidate(&[key_of(name, fold)], fold);
    }

    /// Takes the directory's change lock: an exclusive lock, through this
    /// handle's own open of [`LOCK_NAME`] (created on first use and kept,
    /// an empty file), held until the returned guard drops. `Locked` only
    /// when another holder has it.
    fn change_lock(&self) -> Result<P::Lock, Error> {
        let file = match self.lock_file.get() {
            Some(f) => f,
            None => {
                let name = name_of(LOCK_NAME)?;
                let open = || {
                    self.platform
                        .open_file(&self.dir, &name, FileMode::ReadWrite)
                };
                let f = match open() {
                    Ok(f) => f,
                    Err(raw) if store_io_core::errno::is_not_found(raw) => {
                        match self.platform.create_file(&self.dir, &name) {
                            Ok(f) => f,
                            // Created by another handle meanwhile.
                            Err(raw) if store_io_core::errno::is_already_exists(raw) => {
                                open().map_err(|raw| io(Op::Open, raw))?
                            }
                            Err(raw) => return Err(space_err(Op::Create, raw, 0)),
                        }
                    }
                    Err(raw) => return Err(io(Op::Open, raw)),
                };
                // Only this handle's change mutex holder gets here.
                let _first = self.lock_file.set(f);
                self.lock_file.get().ok_or_else(|| {
                    not_written(NotWrittenCause::NotReady, ErrorContext::default())
                })?
            }
        };
        self.platform.lock_exclusive(file).map_err(|raw| {
            if store_io_core::errno::is_lock_held(raw) {
                Error::Locked
            } else {
                io(Op::Lock, raw)
            }
        })
    }

    /// Writes `data` to a fresh file, sets its exact length and flushes it.
    fn fill(&self, file: &P::File, data: &[u8]) -> Result<(), Error> {
        let c = ErrorContext::default();
        let len = data.len() as u64;
        let padded = align_up(len, BLOCK)
            .ok_or_else(|| not_written(NotWrittenCause::TooLarge, c.clone()))?;
        self.platform
            .allocate(file, padded)
            .map_err(|raw| space_err(Op::Allocate, raw, 0))?;
        let mut lane = self.queue.get(0);
        for (i, piece) in data.chunks(CHUNK).enumerate() {
            let piece_len = align_up(piece.len() as u64, BLOCK).unwrap_or(BLOCK) as usize;
            let mut buf = self
                .pool
                .take(piece_len)
                .map_err(|_| not_written(NotWrittenCause::PoolExhausted, c.clone()))?;
            let dst = buf.as_mut_slice();
            dst[..piece.len()].copy_from_slice(piece);
            zero_tail(&mut dst[piece.len()..]);
            let ran = run(
                &mut lane,
                IoOp::Write {
                    file,
                    offset: (i * CHUNK) as u64,
                    buf,
                    dsync: false,
                },
            )
            .map_err(|(_b, raw)| {
                raw.map_or_else(
                    || not_written(NotWrittenCause::QueueFull, c.clone()),
                    |r| io(Op::Write, r),
                )
            })?;
            let result = match ran {
                Ran::Done { result, .. } => result,
                Ran::Abandoned(raw) => Err(raw),
            };
            // A failed or short write, or a failed flush, poisons the handle
            // (fail-stop), even though the target itself is untouched.
            match result {
                Ok(n) if n == piece_len => {}
                Ok(_) => return Err(self.poison(Op::Write, None)),
                Err(raw) => return Err(self.poison(Op::Write, Some(raw))),
            }
        }
        drop(lane);
        // Fail-stop: a metadata update the device refused after the writes
        // poisons the handle, as a failed write does.
        self.platform
            .set_len(file, len)
            .map_err(|raw| self.poison(Op::Allocate, Some(raw)))?;
        self.platform
            .flush_all(file)
            .map_err(|raw| self.poison(Op::FlushAll, Some(raw)))
    }

    /// Reads the whole file `name` (direct I/O: never the OS page cache).
    ///
    /// The file is kept open for the next read, at most
    /// [`DirectoryOptions::open_budget`] files, the least recently used
    /// closed first, until a `replace`, `replace_batch` or `remove` of the
    /// name through this handle, or [`Self::forget`]. A change made any
    /// other way is not seen until then: a cached read makes no lookup by
    /// name.
    ///
    /// On Windows, after a crash between the two steps of a replace, it
    /// reads the new file under its other name ([`Self::replace`]) and
    /// changes nothing. While another handle removes the name and a third
    /// replaces it, that can be a file whose replace is then refused.
    ///
    /// # Errors
    ///
    /// `NotFound`; `Corruption(MediaError)` for an unreadable range;
    /// `NotWritten(InvalidName)` as for [`Self::replace`];
    /// `NotWritten(TooLarge)` for a file longer than [`Self::max_object`]
    /// (nothing allocated); `Io`.
    pub fn read(&self, name: &str) -> Result<Vec<u8>, Error> {
        let names = Names::of(name)?;
        // The ticket is taken before the open: a replace or remove of the
        // name meanwhile keeps this reader's handle out of the cache.
        let (file, ticket) = match self.cache.lookup(name) {
            Lookup::Hit(f) => (f, None),
            Lookup::Miss(t) => {
                let (f, own_name) = self.open_live(&names).map_err(|raw| {
                    if store_io_core::errno::is_not_found(raw) {
                        Error::not_found(Named::File)
                    } else {
                        io(Op::Open, raw)
                    }
                })?;
                (Arc::new(f), own_name.then_some(t))
            }
        };
        let out = self.read_file(&file)?;
        // Kept only if no replace or remove of the name came since the
        // ticket; one after the insert drops the kept handle itself.
        if let Some(t) = ticket {
            t.insert(file);
        }
        Ok(out)
    }

    /// The file a read of `names.target` is of, and whether it has that
    /// name. If not, a crash cut a rename short between its steps, and it is
    /// the new file, whole, under the other name; it is only read, never
    /// renamed here. (Not to be kept open: a replace under way in another
    /// process may have made it, and be refused.)
    fn open_live(&self, names: &Names) -> RawResult<(P::File, bool)> {
        let missing = |r: &RawResult<P::File>| matches!(r, Err(raw) if store_io_core::errno::is_not_found(*raw));
        let open = |n| self.platform.open_file(&self.dir, n, FileMode::ReadOnly);
        let target = open(&names.target);
        if !missing(&target) || !self.platform.replaces_in_steps() {
            return target.map(|f| (f, true));
        }
        let ready = open(&names.ready);
        if !missing(&ready) {
            return ready.map(|f| (f, false));
        }
        // Another handle may have finished that rename between the two.
        open(&names.target).map(|f| (f, true))
    }

    /// The whole of `file`.
    fn read_file(&self, file: &P::File) -> Result<Vec<u8>, Error> {
        let c = ErrorContext::default();
        let len = self.platform.size(file).map_err(|raw| io(Op::Open, raw))?;
        // Before anything is allocated: the file's length is untrusted.
        if len > self.max_object {
            return Err(not_written(NotWrittenCause::TooLarge, c));
        }
        let len =
            usize::try_from(len).map_err(|_| not_written(NotWrittenCause::TooLarge, c.clone()))?;
        let mut out = vec![0u8; len];
        let mut lane = self.queue.get(0);
        let mut at = 0usize;
        while at < len {
            let want = (len - at).min(CHUNK);
            let padded = align_up(want as u64, BLOCK).unwrap_or(BLOCK) as usize;
            let buf = self
                .pool
                .take(padded)
                .map_err(|_| not_written(NotWrittenCause::PoolExhausted, c.clone()))?;
            let ran = run(
                &mut lane,
                IoOp::Read {
                    file,
                    offset: at as u64,
                    buf,
                },
            )
            .map_err(|(_b, raw)| {
                raw.map_or_else(
                    || not_written(NotWrittenCause::QueueFull, c.clone()),
                    |r| io(Op::Read, r),
                )
            })?;
            let (got, result) = match ran {
                Ran::Done { buf, result } => (buf, result),
                // A failed wait: a failure of the queue, not of the media.
                Ran::Abandoned(raw) => return Err(io(Op::Read, raw)),
            };
            let n = result.map_err(|raw| {
                if store_io_core::errno::is_media_error(raw) {
                    Error::Corruption {
                        kind: CorruptionKind::MediaError,
                        ctx: c.clone(),
                    }
                } else {
                    io(Op::Read, raw)
                }
            })?;
            let Some(buf) = got else {
                return Err(not_written(NotWrittenCause::QueueFull, c));
            };
            let got = n.min(want);
            out[at..at + got].copy_from_slice(&buf.as_slice()[..got]);
            if got < want {
                // The file shrank under us: report what is there.
                out.truncate(at + got);
                break;
            }
            at += got;
        }
        Ok(out)
    }

    /// Removes the file `name` durably (unlink, then flush the directory).
    ///
    /// # Errors
    ///
    /// `Unsupported(DirectoryFlush)` or `Io(SyncDir)` when the directory
    /// cannot be flushed (nothing changed); `NotFound` (nothing changed);
    /// `NotWritten(NameBusy)` when another program has the file open without
    /// sharing deletes (Windows, a local NTFS or ReFS volume; nothing
    /// changed, the handle not poisoned; remove again);
    /// `NotWritten(AccessDenied)`, in the same way, for a file it refuses to
    /// remove, as a read-only one; `DurabilityUnknown` if the unlink or the
    /// directory flush failed (the handle is poisoned); `Poisoned`;
    /// `NotWritten(InvalidName)` as for [`Self::replace`]. A remove takes no
    /// lock, but for one case: with a `<name>.sio????` there, left by a
    /// replace that a crash cut short (Windows), it finishes that first
    /// (`Locked` while another handle or process is changing the directory;
    /// `NotWritten(NameBusy | AccessDenied)` or `Io` if it cannot be
    /// finished, the error naming it; nothing removed). A replace and a remove of one name racing each other end in
    /// either order on Linux and macOS (a rename over a name just removed
    /// makes it again). On Windows the name of a removed file stays until
    /// the remover's handle closes, so the replace may instead fail
    /// `NotWritten(NameBusy)`, changing nothing (the remove won); and a
    /// remove whose file a replace renamed over meanwhile is `Ok`, the
    /// remove first, the name holding the new file. Two removes of one name
    /// racing through two handles end with the name gone, each `Ok` or
    /// `NotFound`; on Windows both can be `Ok` (each opened the file before
    /// the other deleted it), and on macOS too (seen on APFS). So an `Ok`
    /// says the name is gone, not that this call alone removed it: do not
    /// use a remove to choose one of several callers.
    pub fn remove(&self, name: &str) -> Result<DirectoryReceipt, Error> {
        self.writable()?;
        let Names { target, ready, .. } = Names::of(name)?;
        let _asked = self.receipt()?;
        let _one_at_a_time = self.change.lock().unwrap_or_else(PoisonError::into_inner);
        self.writable()?;
        self.forget(name);
        self.settle_ready(&target, &ready)?;
        let unlinked = self.platform.unlink(&self.dir, &target);
        self.forget(name);
        match unlinked {
            Ok(()) => {}
            Err(raw) if store_io_core::errno::is_not_found(raw) => {
                return Err(Error::not_found(Named::File));
            }
            // Refused before it changed anything (the open for the delete,
            // or the delete itself): not unknown.
            Err(raw) => {
                return Err(match unchanged(&self.platform, &self.dir, raw) {
                    Some(cause) => not_written(cause, ErrorContext::default()),
                    None => self.poison(Op::Unlink, Some(raw)),
                });
            }
        }
        self.platform
            .sync_dir(&self.dir)
            .map_err(|raw| self.poison(Op::SyncDir, Some(raw)))?;
        self.receipt_of_change()
    }

    /// Flushes the directory: every create, rename and unlink in it so far
    /// becomes durable.
    ///
    /// # Errors
    ///
    /// `Unsupported(DirectoryFlush)` or `Io(SyncDir)` when the directory
    /// cannot be flushed; `DurabilityUnknown` (the handle is poisoned);
    /// `Poisoned` (also when the drive reports that its power-loss backup
    /// has failed: [`Self::health`]).
    pub fn sync(&self) -> Result<DirectoryReceipt, Error> {
        self.writable()?;
        self.platform
            .sync_dir(&self.dir)
            .map_err(|raw| self.poison(Op::SyncDir, Some(raw)))?;
        self.receipt()
    }
}
