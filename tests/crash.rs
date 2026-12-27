//! Crash states on a real kernel (D-079): every receipt holds at every point
//! a crash could leave the device in.
//!
//! Driven by the CI job "Crash replay (dm-log-writes)". The file system sits
//! on a `log-writes` device-mapper target, which records on a log device,
//! in order: a FUA write when it completes, any other write at the next
//! flush (until then a power cut could lose it), every flush, and the
//! test's marks at once. A state at a mark therefore holds only what a
//! power cut at that moment would keep.
//!
//! 1. `crash_phase_write` runs a store workload (durable appends, a batch,
//!    durable page writes, slot commits, the format-2 changes: a capped
//!    region provisioned, grown within its capacity and released, another
//!    provisioned, grown beyond its capacity and recycled; then a submitter
//!    with durable and plain writes and a store-wide barrier; last, the
//!    container cut short into the recycled region's grown extent, the
//!    store opened writable, and that region, now unavailable, repaired
//!    away). After each
//!    acknowledgement it logs what was acknowledged to
//!    `$STORE_IO_CRASH_ACKS` and inserts a mark naming it into the log
//!    (`dmsetup message ... mark`); before each slot commit and each
//!    format-2 change it marks the attempt.
//! 2. `crash_phase_replay` reads the log (store-io's own reader of the
//!    `dm-log-writes` format) and, from the mark that follows the store's
//!    creation, rebuilds the device as it stood after every entry: every
//!    write, flush, FUA and mark. At each of those states it mounts a copy
//!    (the file system recovers its journal, as after a power cut), opens
//!    the store read-only, and checks every acknowledgement whose mark
//!    precedes the state: appended records and pages byte for byte, and
//!    each slot holding its last acknowledged value or the value of a
//!    commit already attempted after it, and each region of a format-2
//!    change as it was last acknowledged or as the change attempted after
//!    it makes it (absent, unavailable, or its length and generation),
//!    never anything else; no other region unavailable, nothing frozen.
//!
//! 3. `crash_phase_subsets` (SIM-05): a crash before a flush can keep any
//!    subset of the writes the device still cached, in any order (a cache
//!    writes back the newest data of a block, so overlapping writes keep log
//!    order). For every run of such writes it checks the states keeping
//!    some of them: exhaustively for runs of up to six, else each alone,
//!    all but each one, and seeded random subsets, capped per run.
//!
//! 4. `crash_phase_files_write` runs a second workload on a log of its own,
//!    replayed by phases 2 and 3 unchanged: files of a [`Directory`]
//!    replaced, replaced in a batch and removed, and a store copied,
//!    exported, imported, exported straight into a store, copied and
//!    swapped in, then written again. In every state each file and store is
//!    as last acknowledged or as the change attempted after it makes it,
//!    whole either way, and an export is whole or refused. It also writes
//!    pairs of records over two stores of one [`StoreSet`]: an index record
//!    written after its value is never there without it (the program writes
//!    them in that order; what the log shows is that the value was flushed
//!    before the index record went out). The two stores are on one device,
//!    because each device has a log of its own and two logs have no common
//!    order between marks; so a flush of one store that never came may be
//!    covered by the other's, and stores on two devices are the simulator's
//!    (`crates/store-io-engine/tests/multi_crash.rs`).
//!
//! 5. `flush_probe_write` and `flush_probe_replay` (R5.14, exit criterion
//!    3), on a log of their own: whether a barrier through one file makes
//!    another file's unsynced writes durable on this kernel and file
//!    system. The outcomes are printed as a table, never asserted.
//!
//! On Windows the same phases run on NTFS, by the workflow "NTFS on a logged
//! disk": Windows mounts a disk of ours over iSCSI (`logdisk/`), which keeps
//! such a log, and in it also when its cache took a write, and then becomes
//! each state, so that NTFS recovers its own
//! journal. What marks the log and mounts a state is in the module `stack`.
//!
//! The phases are `#[ignore]`d: they make sense only inside that job. The
//! log reader, the subset generator and the probe's outcomes are
//! unit-tested here.

#![cfg(any(target_os = "linux", windows))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    unused_results,
    unused_must_use
)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use store_io::submit::{Done, SubmitterConfig, WriteMode};
use store_io::{
    CopyOptions, Directory, DirectoryOptions, Error, FileSinkOptions, FileSourceOptions,
    ImportOptions, ImportSource as _, RegionOptions, SinkError, Store, StoreOptions, StoreSet,
    StoreSinkOptions, SwapOptions, Trust, copy_store, file_sink, file_source, import, store_sink,
    swap_into,
};

// ----- the dm-log-writes log ---------------------------------------------------

const MAGIC: u64 = 0x006a_7366_7773_6872;
const FLUSH: u64 = 1 << 0;
const FUA: u64 = 1 << 1;
const DISCARD: u64 = 1 << 2;
const MARK: u64 = 1 << 3;
/// Only in the log of `logdisk/`: a write the cache took here, durable where
/// it is logged again.
const HELD: u64 = 1 << 16;
/// Only there: a flush that left writes in the cache, which had no answer
/// yet when it was sent.
const LEFT: u64 = 1 << 17;

/// One logged event, in the order the device completed it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    flags: u64,
    /// First byte on the device, and the length in bytes (writes and
    /// discards).
    at: u64,
    len: u64,
    /// Where a write's data sits in the log.
    data: u64,
    mark: Option<String>,
}

/// The log: its entries in order (`Documentation/admin-guide/device-mapper/
/// log-writes.rst`): a super block in sector 0, then each entry as one
/// header sector followed, for a write, by its data.
fn read_log(log: &std::fs::File) -> Vec<Entry> {
    let mut sup = [0u8; 28];
    stack::read_at(log, &mut sup, 0);
    let u64_at = |b: &[u8], i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    assert_eq!(u64_at(&sup, 0), MAGIC, "not a dm-log-writes log");
    assert_eq!(u64_at(&sup, 8), 1, "log version");
    let n = u64_at(&sup, 16);
    let ss = u64::from(u32::from_le_bytes(sup[24..28].try_into().unwrap()));
    assert!(ss >= 512 && ss.is_power_of_two(), "sector size {ss}");
    let mut out = Vec::with_capacity(n as usize);
    let mut pos = ss;
    let mut head = vec![0u8; ss as usize];
    for _ in 0..n {
        stack::read_at(log, &mut head, pos);
        let sector = u64_at(&head, 0);
        let sectors = u64_at(&head, 8);
        let flags = u64_at(&head, 16);
        let data_len = u64_at(&head, 24) as usize;
        pos += ss;
        let mark = (flags & MARK != 0).then(|| {
            String::from_utf8_lossy(&head[32..32 + data_len.min(ss as usize - 32)])
                .trim_end_matches('\0')
                .to_owned()
        });
        let len = sectors * ss;
        let data = pos;
        if flags & DISCARD == 0 {
            pos += len;
        }
        out.push(Entry {
            flags,
            at: sector * ss,
            len,
            data,
            mark,
        });
    }
    out
}

/// Applies one entry to the device image: a write's data, a discard as
/// zeroes (what a discarding device may return), nothing for the rest (a
/// write only held in a cache among it).
fn apply(log: &std::fs::File, image: &std::fs::File, e: &Entry) {
    if e.len == 0 || e.flags & HELD != 0 {
        return;
    }
    let mut buf = vec![0u8; e.len as usize];
    if e.flags & DISCARD == 0 {
        stack::read_at(log, &mut buf, e.data);
    }
    stack::write_at(image, &buf, e.at);
}

// ----- the system: the log's marks, and a state of the device mounted -------------

/// A state of the device to mount.
#[derive(Clone, Copy)]
struct State<'a> {
    log: &'a std::fs::File,
    log_path: &'a Path,
    /// The device rebuilt so far, never mounted itself.
    base: &'a Path,
    /// Writes of the log that this state holds besides.
    extra: &'a [&'a Entry],
    fs: &'a str,
    mnt: &'a Path,
    work: &'a Path,
    /// Its file's name, where it has one.
    name: &'a str,
}

#[cfg(target_os = "linux")]
mod stack {
    use super::{Entry, State, apply};
    use std::os::unix::fs::FileExt as _;
    use std::path::Path;
    use std::process::Command;

    pub fn read_at(f: &std::fs::File, to: &mut [u8], at: u64) {
        f.read_exact_at(to, at).unwrap();
    }

    pub fn write_at(f: &std::fs::File, data: &[u8], at: u64) {
        f.write_all_at(data, at).unwrap();
    }

    /// Marks the log of the `log-writes` target `dm`.
    pub fn mark(dm: &str, mark: &str) {
        let ok = Command::new("sudo")
            .args(["dmsetup", "message", dm, "0", "mark", mark])
            .status()
            .unwrap()
            .success();
        assert!(ok, "could not mark the log");
    }

    pub fn sync_dir(dir: &Path) {
        std::fs::File::open(dir).unwrap().sync_all().unwrap();
    }

    pub fn system() -> String {
        std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .map_or_else(|_| "Linux".to_owned(), |k| format!("Linux {}", k.trim()))
    }

    /// Unmounts, retrying while the kernel is still letting go of the file
    /// system (io_uring releases registered files from a work queue).
    fn umount(mnt: &Path) {
        for _ in 0..100 {
            if Command::new("sudo")
                .arg("umount")
                .arg(mnt)
                .status()
                .unwrap()
                .success()
            {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("could not unmount {}", mnt.display());
    }

    /// Mounts a copy of the state, as after a crash (a fresh file each
    /// time, so no loop device can hold a stale one), and runs `check` on
    /// it. The copy of a state that fails is kept for the job to upload.
    pub fn with_state(
        s: &State<'_>,
        check: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<(), String> {
        let path = s.work.join(format!("{}.img", s.name));
        // Written out first: `cp` asks where the holes are.
        std::fs::File::open(s.base).unwrap().sync_data().unwrap();
        let copied = Command::new("cp")
            .arg("--sparse=always")
            .args([s.base, &path])
            .output()
            .unwrap();
        assert!(
            copied.status.success(),
            "cp: {}",
            String::from_utf8_lossy(&copied.stderr)
        );
        let copy = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        s.extra.iter().for_each(|e: &&Entry| apply(s.log, &copy, e));
        drop(copy);
        let _unread = s.log_path;
        let mounted = Command::new("sudo")
            .args(["mount", "-o"])
            .arg(if s.fs == "xfs" { "loop,nouuid" } else { "loop" })
            .args([&path, s.mnt])
            .output()
            .unwrap();
        let checked = if mounted.status.success() {
            let c = check(s.mnt);
            umount(s.mnt);
            c
        } else {
            Err(format!(
                "the file system does not mount: {}",
                String::from_utf8_lossy(&mounted.stderr).trim()
            ))
        };
        if checked.is_ok() {
            std::fs::remove_file(&path).unwrap();
        } else {
            eprintln!("kept the failing state as {}", path.display());
        }
        checked
    }
}

#[cfg(windows)]
mod stack {
    use super::State;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpStream;
    use std::os::windows::fs::{FileExt as _, OpenOptionsExt as _};
    use std::path::Path;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::sync::{Mutex, PoisonError};
    use std::time::{Duration, Instant};

    pub fn read_at(f: &std::fs::File, to: &mut [u8], at: u64) {
        let mut done = 0;
        while done < to.len() {
            let n = f.seek_read(&mut to[done..], at + done as u64).unwrap();
            assert!(n > 0, "the file ends at {}", at + done as u64);
            done += n;
        }
    }

    pub fn write_at(f: &std::fs::File, data: &[u8], at: u64) {
        let mut done = 0;
        while done < data.len() {
            done += f.seek_write(&data[done..], at + done as u64).unwrap();
        }
    }

    /// Gives the disk's program, at `control`, an order; its answer.
    fn order(control: &str, line: &str) -> String {
        let mut to = TcpStream::connect(control).unwrap();
        writeln!(to, "{line}").unwrap();
        let mut said = String::new();
        BufReader::new(to).read_line(&mut said).unwrap();
        said.trim_end().to_owned()
    }

    pub fn mark(control: &str, mark: &str) {
        assert_eq!(order(control, &format!("mark {mark}")), "marked");
    }

    pub fn sync_dir(dir: &Path) {
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
            .unwrap()
            .sync_all()
            .unwrap();
    }

    pub fn system() -> String {
        "Windows".to_owned()
    }

    /// One PowerShell for every order: starting one takes longer than a
    /// state does.
    struct Shell {
        _child: Child,
        to: ChildStdin,
        from: BufReader<ChildStdout>,
    }

    static SHELL: Mutex<Option<Shell>> = Mutex::new(None);

    fn run(command: &str) -> Result<(), String> {
        let mut shell = SHELL.lock().unwrap_or_else(PoisonError::into_inner);
        let shell = shell.get_or_insert_with(|| {
            let mut child = Command::new("powershell")
                .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            Shell {
                to: child.stdin.take().unwrap(),
                from: BufReader::new(child.stdout.take().unwrap()),
                _child: child,
            }
        });
        writeln!(
            shell.to,
            "try {{ {command} -ErrorAction Stop | Out-Null; 'did it' }} catch {{ \"failed: $_\" }}"
        )
        .unwrap();
        shell.to.flush().unwrap();
        loop {
            let mut said = String::new();
            assert!(
                shell.from.read_line(&mut said).unwrap() > 0,
                "PowerShell ended"
            );
            let said = said.trim();
            if said.ends_with("did it") {
                return Ok(());
            }
            if let Some(at) = said.find("failed: ") {
                return Err(said[at..].to_owned());
            }
        }
    }

    /// Sets the disk on or off line, tried again while Windows has it busy.
    fn offline(off: bool) {
        let disk: u32 = std::env::var("STORE_IO_CRASH_DISK")
            .unwrap()
            .parse()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        while let Err(why) = run(&format!("Set-Disk -Number {disk} -IsOffline ${off}")) {
            assert!(Instant::now() < end, "disk {disk}, offline {off}: {why}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The disk becomes the state while it is offline, so that Windows
    /// keeps nothing of the last one; back online, NTFS finds a disk whose
    /// power was cut.
    pub fn with_state(
        s: &State<'_>,
        check: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<(), String> {
        let _unread = (s.log, s.fs, s.work, s.name);
        let control = std::env::var("STORE_IO_CRASH_DM").unwrap();
        offline(true);
        let base = s.base.display();
        assert_eq!(order(&control, &format!("show {base}")), "shown");
        for e in s.extra {
            let log = s.log_path.display();
            let put = format!("put {} {} {} {log}", e.at, e.len, e.data);
            assert_eq!(order(&control, &put), "put");
        }
        offline(false);
        let end = Instant::now() + Duration::from_secs(20);
        while let Err(e) = std::fs::read_dir(s.mnt) {
            if Instant::now() > end {
                return Err(format!("the file system does not mount: {e}"));
            }
            let disk = std::env::var("STORE_IO_CRASH_DISK").unwrap();
            let _ = run(&format!(
                "Get-Partition -DiskNumber {disk} | Where-Object Type -eq Basic | Set-Partition -NewDriveLetter S"
            ));
            std::thread::sleep(Duration::from_millis(10));
        }
        let checked = check(s.mnt);
        // Asked nothing: what was checked came from somewhere else.
        let counts = order(&control, "counts");
        assert!(
            !counts.contains("reads: 0,"),
            "the disk was not read: {counts}"
        );
        checked
    }
}

// ----- the workload ------------------------------------------------------------

const RECORD: usize = 4096;

fn record(i: u64) -> Vec<u8> {
    let mut r = vec![0u8; RECORD];
    for (j, b) in r.iter_mut().enumerate() {
        *b = (i as usize * 131 + j * 7) as u8;
    }
    r[..8].copy_from_slice(&i.to_le_bytes());
    r
}

fn env_path(var: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(var).unwrap_or_else(|| panic!("{var} is not set")))
}

/// The CI device is a loop device on a virtual machine: refused, so the
/// labelled override is used (the test is about crash states, not class).
fn opts() -> StoreOptions {
    StoreOptions::default()
        .with_trust(Trust::default().with_override_refusal(true))
        .with_queues(2)
}

/// Logs acknowledgements, each followed by a mark naming it.
struct Acks {
    file: std::fs::File,
    /// What keeps the log to mark; `None` for a dry run off the CI job.
    dm: Option<String>,
    n: u64,
    began: std::time::Instant,
}

impl Acks {
    /// Records `what` (an acknowledgement or an attempt) and marks the log
    /// after it. The mark is logged at once; writes not yet flushed are
    /// logged only at their flush, so a state at the mark holds exactly
    /// what was durable when it was acknowledged.
    fn note(&mut self, what: &str) {
        let mark = format!("a{}", self.n);
        self.n += 1;
        let ms = self.began.elapsed().as_millis();
        writeln!(self.file, "{mark} {what} @{ms}").unwrap();
        self.file.sync_all().unwrap();
        if let Some(dm) = &self.dm {
            stack::mark(dm, &mark);
        }
    }
}

#[test]
#[ignore = "run by the crash-replay CI job"]
fn crash_phase_write() {
    workload(
        &env_path("STORE_IO_CRASH_DIR").join("store"),
        &env_path("STORE_IO_CRASH_ACKS"),
        std::env::var("STORE_IO_CRASH_DM").ok(),
    );
}

/// The workload of [`crash_phase_write`], marking the log `dm` (if any).
fn workload(dir: &Path, acks_path: &Path, dm: Option<String>) {
    let mut acks = Acks {
        file: std::fs::File::create(acks_path).unwrap(),
        dm,
        n: 0,
        began: std::time::Instant::now(),
    };
    let store = Store::create(dir, opts()).unwrap();
    let wal = store.provision_append_region("wal", 8 << 20).unwrap();
    let pages = store.provision_page_region("pages", 4 << 20).unwrap();
    let slot = store.provision_slot("manifest").unwrap();
    acks.note("created");
    let mut i = 0u64;
    for round in 0..4u64 {
        // Durable appends, one at a time.
        for _ in 0..6 {
            let (pos, _r) = wal.append_durable(&record(i)).unwrap();
            acks.note(&format!("append {i} {}", pos.offset()));
            i += 1;
        }
        // A batch: many appends, one barrier.
        let mut batch = wal.batch();
        let first = i;
        let mut at = Vec::new();
        for _ in 0..8 {
            at.push(batch.append(&record(i)).unwrap());
            i += 1;
        }
        // Offsets within the batch, from where the batch landed.
        let (start, _r) = batch.commit().unwrap();
        for (k, within) in at.iter().enumerate() {
            let off = start.record(*within);
            acks.note(&format!("append {} {off}", first + k as u64));
        }
        // Durable page writes, each page written once.
        for p in 0..4u64 {
            let page = round * 4 + p;
            let seed = 10_000 + page;
            let pos = pages.pos(page * RECORD as u64).unwrap();
            pages.write_durable(pos, &record(seed)).unwrap();
            acks.note(&format!("page {} {seed}", page * RECORD as u64));
        }
        // A slot commit, marked when attempted and when acknowledged.
        acks.note(&format!("slot-try {round}"));
        slot.commit(&round.to_le_bytes()).unwrap();
        acks.note(&format!("slot {round}"));
    }
    // The format-2 changes (v0.5 E7 C6), each marked when attempted and
    // when acknowledged with the region's state after it: its length and
    // generation, or gone.
    let state = |name: &str, len: u64, generation: u64| format!("{name} {len} {generation}");
    let small = 256u64 << 10;
    acks.note(&format!("region-try {}", state("capped", small, 1)));
    let capped = store
        .provision_page_region_with(
            "capped",
            RegionOptions::default()
                .with_size(small)
                .with_max_size(1 << 20),
        )
        .unwrap();
    acks.note(&format!("region {}", state("capped", small, 1)));
    assert_eq!(capped.capacity(), 1 << 20, "capped: room to grow within");
    // Growth within its capacity: one table write.
    acks.note(&format!("region-try {}", state("capped", 1 << 20, 1)));
    capped.grow(1 << 20).unwrap();
    acks.note(&format!("region {}", state("capped", 1 << 20, 1)));
    acks.note(&format!("region-try {}", state("loose", small, 1)));
    let loose = store.provision_page_region("loose", small).unwrap();
    acks.note(&format!("region {}", state("loose", small, 1)));
    assert_eq!(loose.capacity(), small, "loose: no room to grow within");
    // Growth beyond its capacity: a new extent filled, the header, the
    // table.
    let grown = small + (2 << 20);
    acks.note(&format!("region-try {}", state("loose", grown, 1)));
    loose.grow(grown).unwrap();
    assert!(loose.capacity() > small, "loose grew by a new extent");
    acks.note(&format!("region {}", state("loose", grown, 1)));
    acks.note(&format!("region-try {}", state("loose", grown, 2)));
    loose.recycle().unwrap();
    acks.note(&format!("region {}", state("loose", grown, 2)));
    acks.note("region-try capped gone");
    capped.release().unwrap();
    acks.note("region capped gone");
    // A submitter: durable appends acknowledged one by one, then plain
    // appends made durable by a store-wide barrier.
    let mut sub = store.submitter(SubmitterConfig::default()).unwrap();
    let mut live = BTreeMap::new();
    for k in 0..12u64 {
        let mut b = sub.take_buf(RECORD).unwrap();
        b.as_mut_slice().copy_from_slice(&record(i));
        let mode = if k < 6 {
            WriteMode::Durable
        } else {
            WriteMode::Plain
        };
        let pos = sub.append(&wal, b, mode, i).map_err(|r| r.error).unwrap();
        live.insert(i, (pos.offset(), mode));
        i += 1;
    }
    let mut plain = Vec::new();
    while !live.is_empty() {
        for c in sub.wait(1).unwrap() {
            let (off, mode) = live.remove(&c.tag).unwrap();
            assert!(matches!(c.outcome, Ok(Done::Written(_))), "{:?}", c.outcome);
            if mode == WriteMode::Durable {
                acks.note(&format!("append {} {off}", c.tag));
            } else {
                plain.push((c.tag, off));
            }
        }
    }
    sub.barrier_all(u64::MAX).map_err(|r| r.error).unwrap();
    let mut flushed = false;
    while !flushed {
        for c in sub.wait(1).unwrap() {
            assert!(matches!(c.outcome, Ok(Done::Flushed)), "{:?}", c.outcome);
            flushed = true;
        }
    }
    for (tag, off) in plain {
        acks.note(&format!("append {tag} {off}"));
    }
    drop(sub);
    // A repair (v0.5 E7 C6): the container cut short into `loose`'s grown
    // extent (the last space allocated: its tail), the store reopened
    // writable, `loose` unavailable (its extent past the file's end), and
    // repaired away: the entry released.
    drop((wal, pages, slot, loose, store));
    let container = dir.join(store_io::CONTAINER);
    acks.note("region-try loose unavailable");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&container)
        .unwrap();
    let len = file.metadata().unwrap().len();
    file.set_len(len - (1 << 20)).unwrap();
    file.sync_all().unwrap();
    drop(file);
    acks.note("region loose unavailable");
    let store = Store::open_with(dir, opts()).unwrap();
    let unavailable = store.unavailable_regions();
    assert!(
        unavailable.len() == 1 && unavailable[0].name == "loose",
        "the cut made loose unavailable: {unavailable:?}"
    );
    acks.note("region-try loose gone");
    store.release_unavailable(unavailable[0].id).unwrap();
    acks.note("region loose gone");
    drop(store);
    eprintln!("{} acknowledgements and attempts marked", acks.n);
}

#[test]
#[ignore = "run by the NTFS workflow"]
fn crash_phase_full_write() {
    full_workload(
        &env_path("STORE_IO_CRASH_DIR"),
        &env_path("STORE_IO_CRASH_ACKS"),
        std::env::var("STORE_IO_CRASH_DM").ok(),
    );
}

/// A store that has its full length, written and flushed, before the first
/// record: nothing of it grows after that, while files are made and renamed
/// beside it. What a file system's journal can lose of such a store.
fn full_workload(root: &Path, acks_path: &Path, dm: Option<String>) {
    let mut acks = Acks {
        file: std::fs::File::create(acks_path).unwrap(),
        dm,
        n: 0,
        began: std::time::Instant::now(),
    };
    let beside = root.join("beside");
    std::fs::create_dir(&beside).unwrap();
    let store = Store::create(root.join("store"), opts()).unwrap();
    let wal = store.provision_append_region("wal", 8 << 20).unwrap();
    let pages = store.provision_page_region("pages", 4 << 20).unwrap();
    let slot = store.provision_slot("manifest").unwrap();
    let container = root.join("store").join(store_io::CONTAINER);
    let len = || std::fs::metadata(&container).unwrap().len();
    let full = len();
    acks.note("created");
    let mut made = 0;
    let mut busy = || {
        let new = beside.join("new");
        let mut f = std::fs::File::create(&new).unwrap();
        std::io::Write::write_all(&mut f, &[1; 5000]).unwrap();
        f.sync_all().unwrap();
        drop(f);
        std::fs::rename(&new, beside.join(format!("file-{made}"))).unwrap();
        made += 1;
    };
    let mut i = 0;
    // Longer than NTFS leaves between two checkpoints.
    for round in 0..12u64 {
        for _ in 0..4 {
            busy();
            let (pos, _r) = wal.append_durable(&record(i)).unwrap();
            acks.note(&format!("append {i} {}", pos.offset()));
            i += 1;
        }
        busy();
        let (offset, seed) = (round * RECORD as u64, 10_000 + round);
        pages
            .write_durable(pages.pos(offset).unwrap(), &record(seed))
            .unwrap();
        acks.note(&format!("page {offset} {seed}"));
        busy();
        acks.note(&format!("slot-try {round}"));
        slot.commit(&round.to_le_bytes()).unwrap();
        acks.note(&format!("slot {round}"));
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    assert_eq!(len(), full, "the container kept its length");
    eprintln!("{} acknowledgements and attempts marked", acks.n);
}

/// A store swapped in, once as `swap_into` does it and once with the old
/// store kept under a second name: what is left of the two when NTFS gives
/// up its journal.
#[test]
#[ignore = "run by the NTFS workflow"]
fn crash_phase_swaps_write() {
    swaps_workload(
        &env_path("STORE_IO_CRASH_DIR"),
        &env_path("STORE_IO_CRASH_ACKS"),
        std::env::var("STORE_IO_CRASH_DM").ok(),
    );
}

/// The name [`swaps_workload`] keeps the old store under.
const BEFORE: &str = "store.sio.before";

fn swaps_workload(root: &Path, acks_path: &Path, dm: Option<String>) {
    let volume = root.to_string_lossy()[..2].to_owned();
    let on_ci = dm.is_some();
    let mut acks = Acks {
        file: std::fs::File::create(acks_path).unwrap(),
        dm,
        n: 0,
        began: std::time::Instant::now(),
    };
    acks.note("swaps");
    for k in 0..8 {
        let mut said = format!("swapped {k}");
        for way in ["plain", "kept"] {
            let (to, from) = (
                root.join(format!("{way}-{k}")),
                root.join(format!("{way}-{k}-next")),
            );
            drop(make_log(&to));
            copy_store(&to, &from, CopyOptions::default().with_store(small_opts())).unwrap();
            if way == "kept" {
                let old = to.join(store_io::CONTAINER);
                std::fs::hard_link(old, to.join(BEFORE)).unwrap();
            }
            said += &format!(" {} {}", volume_of(&to), volume_of(&from));
            swap_into(&from, &to, SwapOptions::default()).unwrap();
        }
        acks.note(&said);
        if on_ci {
            // NTFS writes its tables in place, as it does now and then.
            let all = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(format!(r"\\.\{volume}"))
                .unwrap();
            all.sync_all().unwrap();
        }
    }
    eprintln!("{} acknowledgements and attempts marked", acks.n);
}

/// What was left of the stores swapped, by way and kind.
static LEFT_OF: std::sync::Mutex<BTreeMap<(&str, String), u64>> =
    std::sync::Mutex::new(BTreeMap::new());

/// The volume of the store in `dir`, or why there is none.
fn volume_in(dir: &Path) -> Result<String, &'static str> {
    match Store::open_readonly_with(dir, small_opts()) {
        Ok(s) if s.frozen() || !s.unavailable_regions().is_empty() => Err("damaged"),
        Ok(s) => Ok(s.volume().to_string()),
        Err(Error::NotFound { .. }) => Err("gone"),
        Err(Error::NotWritten {
            cause: store_io::NotWrittenCause::SwapUnfinished,
            ..
        }) => Err("unfinished"),
        Err(_) => Err("damaged"),
    }
}

/// Every swap acknowledged is there; and if not, what is.
fn check_swaps(root: &Path, passed: &[&Ack]) -> Result<(), String> {
    let mut why = Vec::new();
    for a in passed {
        let Ack::Swapped(k, volumes) = a else {
            continue;
        };
        for (way, [old, new]) in ["plain", "kept"].into_iter().zip(volumes) {
            let to = root.join(format!("{way}-{k}"));
            let copy = root.join(format!("{way}-{k}-next"));
            let found = volume_in(&to);
            if found.as_ref() == Ok(new) {
                continue;
            }
            let mut left = match &found {
                Ok(v) if v == old => "the old store in place".to_owned(),
                Ok(_) => "another store in place".to_owned(),
                Err(e) => format!("the place {e}"),
            };
            if volume_in(&copy).as_ref() == Ok(new) {
                left += ", the copy whole";
            }
            if way == "kept" {
                let aside = std::env::temp_dir().join("sio-before");
                std::fs::create_dir_all(&aside).unwrap();
                let kept = std::fs::copy(to.join(BEFORE), aside.join(store_io::CONTAINER))
                    .is_ok_and(|_| volume_in(&aside).as_ref() == Ok(old));
                std::fs::remove_dir_all(&aside).unwrap();
                left += if kept {
                    ", the old one kept whole"
                } else {
                    ", the old one not kept"
                };
            }
            *LEFT_OF
                .lock()
                .unwrap()
                .entry((way, left.clone()))
                .or_default() += 1;
            why.push(format!("{way}: {left}"));
        }
    }
    if why.is_empty() {
        Ok(())
    } else {
        Err(format!("{LOST}{}", why.join("; ")))
    }
}

// ----- the second workload: files made, replaced and renamed ----------------------

/// The marks of the second workload: what must hold of a file or a store
/// once its mark has been passed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Made {
    /// The directory, the source store and the two stores of the pairs are
    /// there: the first state checked.
    Ready,
    /// A change of `dir/<name>` attempted, or acknowledged: the version its
    /// bytes are of, `None` for no such file.
    File {
        name: String,
        version: Option<u64>,
        acked: bool,
    },
    /// The store in `<name>`, attempted or acknowledged.
    Store {
        name: String,
        is: Place,
        acked: bool,
    },
    /// The export in `<name>`, attempted or acknowledged.
    Export { name: String, acked: bool },
    /// Record `i` of the `values` store and record `i` of the `index`
    /// store.
    Pair { i: u64, got: Got },
}

/// How far a pair was acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Got {
    /// Attempted only.
    Nothing,
    /// Its value.
    Value,
    /// Both records.
    Both,
}

/// What a directory holds of a store.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Place {
    Gone,
    /// A whole store of the workload's contents, of this volume (`None`: a
    /// copy's, not known before its call returned), its slot holding this
    /// value.
    Whole(Option<String>, u64),
}

impl Place {
    /// Whether `found` is what this says.
    fn allows(&self, found: &Place) -> bool {
        match (self, found) {
            (Place::Whole(None, a), Place::Whole(Some(_), b)) => a == b,
            _ => self == found,
        }
    }
}

fn parse_made(w: &[&str]) -> Option<Made> {
    let (what, acked) = match w[1].strip_suffix("-try") {
        Some(what) => (what, false),
        None => (w[1], true),
    };
    Some(match what {
        "ready" => Made::Ready,
        "file" => Made::File {
            name: w[2].to_owned(),
            version: (w[3] != "gone").then(|| w[3].parse().unwrap()),
            acked,
        },
        "store" => Made::Store {
            name: w[2].to_owned(),
            is: match w[3] {
                "gone" => Place::Gone,
                "any" => Place::Whole(None, w[4].parse().unwrap()),
                v => Place::Whole(Some(v.to_owned()), w[4].parse().unwrap()),
            },
            acked,
        },
        "export" => Made::Export {
            name: w[2].to_owned(),
            acked,
        },
        "pair" => Made::Pair {
            i: w[2].parse().unwrap(),
            got: if acked { Got::Both } else { Got::Nothing },
        },
        "pair-value" => Made::Pair {
            i: w[2].parse().unwrap(),
            got: Got::Value,
        },
        _ => return None,
    })
}

/// A file's bytes at `version`: a length and contents of its own, never a
/// whole number of blocks.
fn file_bytes(name: &str, version: u64) -> Vec<u8> {
    let seed = version * 100 + name.bytes().map(u64::from).sum::<u64>();
    let blocks = 1 + seed % 5;
    let mut out: Vec<u8> = (0..blocks).flat_map(|b| record(seed * 8 + b)).collect();
    out.truncate(out.len() - 1 - (seed % 700) as usize);
    out
}

/// The file a copy carries of its source (`docs/FORMAT.md`, Part IV).
const STAMP: &str = "store.sio.source";

const STORE_PAGES: u64 = 16;
const STORE_RECORDS: u64 = 5;
const WAL_LEN: u64 = 1 << 20;

/// The contents every store of the second workload has, its slot aside.
fn store_bytes(region: &str) -> Vec<u8> {
    match region {
        "pages" => (0..STORE_PAGES).flat_map(|p| record(500 + p)).collect(),
        "wal" => (0..STORE_RECORDS).flat_map(|r| record(900 + r)).collect(),
        other => panic!("no region {other}"),
    }
}

/// Few regions: a small table, so that most crash states are of the data.
fn small_opts() -> StoreOptions {
    opts().with_region_capacity(64)
}

fn make_source(dir: &Path) -> String {
    let s = Store::create(dir, small_opts()).unwrap();
    let pages = s
        .provision_page_region("pages", STORE_PAGES * RECORD as u64)
        .unwrap();
    pages
        .write_durable(pages.pos(0).unwrap(), &store_bytes("pages"))
        .unwrap();
    let wal = s.provision_append_region("wal", WAL_LEN).unwrap();
    for r in store_bytes("wal").chunks(RECORD) {
        wal.append_durable(r).unwrap();
    }
    s.provision_slot("value")
        .unwrap()
        .commit(&0u64.to_le_bytes())
        .unwrap();
    s.volume().to_string()
}

const PAIRS: u64 = 12;

/// Whether pair `i`'s index record is written after its value, once that is
/// durable; else both are written and one barrier covers them.
const fn dependent(i: u64) -> bool {
    i % 2 == 0
}

fn value_record(i: u64) -> Vec<u8> {
    record(2000 + i)
}

fn index_record(i: u64) -> Vec<u8> {
    record(3000 + i)
}

/// An empty store with one log, for the pairs.
fn make_log(dir: &Path) -> Store {
    let s = Store::create(dir, small_opts()).unwrap();
    s.provision_append_region("log", PAIRS * RECORD as u64)
        .unwrap();
    s
}

/// The pairs over two stores: every second index record depends on its
/// value, the others share a barrier with it.
fn write_pairs(set: &StoreSet, acks: &mut Acks) {
    let mut logs = set.iter().map(|s| s.append_region("log").unwrap());
    let (values, index) = (logs.next().unwrap(), logs.next().unwrap());
    for i in 0..PAIRS {
        acks.note(&format!("pair-try {i}"));
        if dependent(i) {
            let (_, value) = values.append_durable(&value_record(i)).unwrap();
            // Noted before the index store flushes: that flush would bring
            // a value never flushed into the log with it.
            acks.note(&format!("pair-value {i}"));
            let t = set
                .append_after(&index, &[value], &index_record(i))
                .unwrap();
            set.barrier(&[&t]).unwrap();
        } else {
            let v = values.append(&value_record(i)).unwrap();
            let t = index.append(&index_record(i)).unwrap();
            let flushes = || set.iter().map(|s| s.domain_stats().flushes);
            let before: Vec<u64> = flushes().collect();
            set.barrier(&[&v, &t]).unwrap();
            // One device: the log cannot tell a store's flush from the
            // other's, so that both came is asked of the stores.
            assert!(flushes().zip(before).all(|(now, was)| now > was));
        }
        acks.note(&format!("pair {i}"));
    }
}

fn volume_of(dir: &Path) -> String {
    Store::open_readonly(dir).unwrap().volume().to_string()
}

#[test]
#[ignore = "run by the crash-replay CI job"]
fn crash_phase_files_write() {
    files_workload(
        &env_path("STORE_IO_CRASH_DIR"),
        &env_path("STORE_IO_CRASH_ACKS"),
        std::env::var("STORE_IO_CRASH_DM").ok(),
    );
}

/// The workload of [`crash_phase_files_write`], in `root`: a directory's
/// files replaced, replaced in a batch and removed; pairs of records
/// written over two stores; a store copied,
/// exported, imported, exported straight into a store, copied and swapped,
/// then written again.
fn files_workload(root: &Path, acks_path: &Path, dm: Option<String>) {
    let mut acks = Acks {
        file: std::fs::File::create(acks_path).unwrap(),
        dm,
        n: 0,
        began: std::time::Instant::now(),
    };
    let at = |name: &str| root.join(name);
    let source = make_source(&at("a"));
    let dir = Directory::open_with(
        at("dir"),
        DirectoryOptions::default()
            .with_create(true)
            .with_trust(Trust::default().with_override_refusal(true)),
    )
    .unwrap();
    let set = StoreSet::new([make_log(&at("values")), make_log(&at("index"))]).unwrap();
    acks.note("ready");
    acks.note(&format!("store a {source} 0"));
    for version in 1..4u64 {
        acks.note(&format!("file-try one {version}"));
        dir.replace("one", &file_bytes("one", version)).unwrap();
        acks.note(&format!("file one {version}"));
        // A batch: no file is promised before all are.
        let names = ["two", "three", "four"];
        let bytes = names.map(|n| file_bytes(n, version));
        for n in names {
            acks.note(&format!("file-try {n} {version}"));
        }
        let items: Vec<(&str, &[u8])> = names
            .iter()
            .zip(&bytes)
            .map(|(n, b)| (*n, b.as_slice()))
            .collect();
        dir.replace_batch(&items).unwrap();
        for n in names {
            acks.note(&format!("file {n} {version}"));
        }
        acks.note("file-try four gone");
        dir.remove("four").unwrap();
        acks.note("file four gone");
    }
    drop(dir);

    write_pairs(&set, &mut acks);
    drop(set);

    let copy = || CopyOptions::default().with_store(small_opts());
    acks.note("store-try copied any 0");
    copy_store(at("a"), at("copied"), copy()).unwrap();
    acks.note("store copied any 0");
    let copied = volume_of(&at("copied"));
    acks.note(&format!("store copied {copied} 0"));

    // The sink syncs its directory, not the name that directory has.
    std::fs::create_dir(at("exported")).unwrap();
    stack::sync_dir(root);
    acks.note("export-try exported");
    {
        let store = Store::open_readonly_with(at("a"), small_opts()).unwrap();
        let mut sink = file_sink(
            at("exported"),
            FileSinkOptions::default().with_store(small_opts()),
        )
        .unwrap();
        assert!(store.export(&mut sink).unwrap().complete);
    }
    acks.note("export exported");

    acks.note("store-try imported any 0");
    let mut from = file_source(
        at("exported"),
        FileSourceOptions::default().with_store(small_opts()),
    )
    .unwrap();
    import(
        &mut from,
        at("imported"),
        ImportOptions::default().with_store(small_opts()),
    )
    .unwrap();
    drop(from);
    acks.note("store imported any 0");
    let imported = volume_of(&at("imported"));
    acks.note(&format!("store imported {imported} 0"));

    acks.note("store-try straight any 0");
    {
        let store = Store::open_readonly_with(at("a"), small_opts()).unwrap();
        let mut sink = store_sink(
            at("straight"),
            StoreSinkOptions::default().with_store(small_opts()),
        )
        .unwrap();
        assert!(store.export(&mut sink).unwrap().complete);
        assert!(sink.is_complete());
    }
    acks.note("store straight any 0");
    let straight = volume_of(&at("straight"));
    acks.note(&format!("store straight {straight} 0"));

    // Copy and swap: the source's name always holds one of the two.
    acks.note("store-try next any 0");
    copy_store(at("a"), at("next"), copy()).unwrap();
    acks.note("store next any 0");
    let next = volume_of(&at("next"));
    acks.note(&format!("store next {next} 0"));
    // A store made from another is a new one.
    let volumes = std::collections::BTreeSet::from([&source, &copied, &imported, &straight, &next]);
    assert_eq!(volumes.len(), 5, "{volumes:?}");
    acks.note("store-try next gone 0");
    acks.note(&format!("store-try a {next} 0"));
    swap_into(at("next"), at("a"), SwapOptions::default()).unwrap();
    acks.note(&format!("store a {next} 0"));
    acks.note("store next gone 0");

    let store = Store::open_with(at("a"), small_opts()).unwrap();
    acks.note(&format!("store-try a {next} 1"));
    store
        .slot("value")
        .unwrap()
        .commit(&1u64.to_le_bytes())
        .unwrap();
    acks.note(&format!("store a {next} 1"));
    drop(store);
    eprintln!("{} acknowledgements and attempts marked", acks.n);
}

/// The files of the second workload.
const FILES: [&str; 4] = ["one", "two", "three", "four"];

/// States found between the two steps of a rename over a file, as NTFS makes
/// it, and finished by the library: of files, and of a swap.
static FINISHED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// The bytes of each of [`FILES`]; none for no such file.
type Found = BTreeMap<&'static str, Option<Vec<u8>>>;

/// The files of the [`Directory`] in `dir` as a user finds them after the
/// restart. The open gives a file cut between the steps of its rename its
/// name back; a reader for whom it cannot finds the same.
fn read_files(dir: &Path) -> Result<Found, String> {
    let names: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| format!("its directory: {e}"))?
        .flatten()
        .map(|n| n.file_name().to_string_lossy().into_owned())
        .collect();
    let has = |n: &str| names.iter().any(|x| x == n);
    // The new version under its other name, and nothing under its own.
    let cut: Vec<(&str, &String)> = FILES
        .into_iter()
        .filter(|n| !has(n))
        .filter_map(|n| {
            let ready = names.iter().find(|x| x.starts_with(&format!("{n}.new")));
            Some((n, ready?))
        })
        .collect();
    let read = || {
        let trust = Trust::default().with_override_refusal(true);
        let opened = Directory::open_with(dir, DirectoryOptions::default().with_trust(trust))
            .map_err(|e| format!("its directory: {e}"))?;
        let one = |name| match opened.read(name) {
            Ok(b) => Ok((name, Some(b))),
            Err(Error::NotFound { .. }) => Ok((name, None)),
            Err(e) => Err(format!("file {name}: {e}")),
        };
        FILES
            .into_iter()
            .map(one)
            .collect::<Result<Found, String>>()
    };
    let named = |name: &str| dir.join(name).exists();
    let mut before = None;
    if !cut.is_empty() {
        let held: Vec<std::fs::File> = cut.iter().map(|(_, r)| hold(&dir.join(r))).collect();
        before = Some(read()?);
        if let Some((name, _)) = cut.iter().find(|(n, _)| named(n)) {
            return Err(format!("file {name} was held, and got its name"));
        }
        drop(held);
    }
    let after = read()?;
    if before.is_some_and(|b| b != after) {
        return Err("a file reads otherwise once it has its name back".to_owned());
    }
    let whole = cut.iter().filter(|(n, _)| after[n].is_some());
    if let Some((name, _)) = whole.clone().find(|(n, _)| !named(n)) {
        return Err(format!(
            "file {name} is read, and has not got its name back"
        ));
    }
    FINISHED[0].fetch_add(u64::from(whole.count() > 0), Ordering::Relaxed);
    Ok(after)
}

/// `path` open so that nobody can rename it meanwhile.
fn hold(path: &Path) -> std::fs::File {
    let mut o = std::fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_SHARE_READ and FILE_SHARE_WRITE, not FILE_SHARE_DELETE.
        o.share_mode(3);
    }
    o.read(true).open(path).unwrap()
}

fn finished() -> String {
    for ((way, left), n) in LEFT_OF.lock().unwrap().iter() {
        eprintln!("a swap acknowledged and lost, {way}: {n} times {left}");
    }
    let [files, swaps] = FINISHED.each_ref().map(|n| n.load(Ordering::Relaxed));
    format!(
        "{files} states had a file between the two steps of its rename, and {swaps} a swap: each \
         read or named so, then finished"
    )
}

/// Runs a swap that a crash cut between the steps of its rename again, as
/// `open` asks for.
fn finish_swap(root: &Path) -> Result<(), String> {
    let (from, to) = (root.join("next"), root.join("a"));
    let cut = matches!(
        Store::open_readonly_with(&to, small_opts()),
        Err(Error::NotWritten {
            cause: store_io::NotWrittenCause::SwapUnfinished,
            ..
        })
    );
    if !cut {
        return Ok(());
    }
    FINISHED[1].fetch_add(1, Ordering::Relaxed);
    let gone = !from.join(store_io::CONTAINER).exists();
    match swap_into(&from, &to, SwapOptions::default()) {
        Ok(r) if r.resumed => Ok(()),
        Ok(_) => Err("the swap began anew".to_owned()),
        Err(e) => Err(format!("{}the swap run again: {e}", if_lost(gone))),
    }
}

/// What `dir` holds: no store, or a whole one (every byte checked). A store
/// that does not open or whose bytes are wrong is an error, whatever was
/// attempted.
fn place_of(dir: &Path) -> Result<Place, String> {
    match std::fs::symlink_metadata(dir.join(store_io::CONTAINER)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Place::Gone),
        Err(e) => return Err(format!("its file: {e}")),
        Ok(_) => {}
    }
    let store = Store::open_readonly_with(dir, small_opts())
        .map_err(|e| format!("{}open: {e}", store_lost(dir, &e)))?;
    if store.frozen() {
        return Err(format!("frozen: {:?}", store.report().metadata));
    }
    if !store.unavailable_regions().is_empty() {
        return Err(format!("{LOST}a region unavailable"));
    }
    let mut names: Vec<String> = store.regions().into_iter().map(|r| r.name).collect();
    names.sort();
    if names != ["pages", "value", "wal"] {
        return Err(format!("its regions are {names:?}"));
    }
    let want = store_bytes("pages");
    let mut back = vec![0u8; want.len()];
    let pages = store.page_region("pages").map_err(|e| e.to_string())?;
    if pages.size() != STORE_PAGES * RECORD as u64 {
        return Err(format!("pages is {} bytes long", pages.size()));
    }
    pages
        .read(pages.pos(0).map_err(|e| e.to_string())?, &mut back)
        .map_err(|e| format!("pages: {e}"))?;
    if back != want {
        let how = how(&back, &want);
        return Err(format!("{}pages {how}", if_lost(how == "lost")));
    }
    let want = store_bytes("wal");
    let mut back = vec![0u8; want.len()];
    let wal = store
        .append_region("wal")
        .map_err(|e| format!("wal: {e}"))?;
    if wal.size() != WAL_LEN {
        return Err(format!("wal is {} bytes long", wal.size()));
    }
    wal.read(0, &mut back).map_err(|e| format!("wal: {e}"))?;
    if back != want {
        let how = how(&back, &want);
        return Err(format!("{}wal {how}", if_lost(how == "lost")));
    }
    let slot = store.slot("value").map_err(|e| format!("slot: {e}"))?;
    let value = slot
        .read()
        .map_err(|e| format!("slot: {e}"))?
        .and_then(|b| b.as_slice().try_into().ok().map(u64::from_le_bytes))
        .ok_or("the slot is empty, or not of its length")?;
    Ok(Place::Whole(Some(store.volume().to_string()), value))
}

/// Reads the export in `dir` whole, as an import would: an error if it does
/// not read, `Err` inside if it reads and holds other bytes.
fn read_export(dir: &Path) -> Result<Result<(), String>, SinkError> {
    let Ok(mut from) = file_source(dir, FileSourceOptions::default()) else {
        return Err(SinkError::Refused);
    };
    from.header()?;
    let mut names = Vec::new();
    while let Some(info) = from.next_region()? {
        let mut got = Vec::new();
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let n = from.read(&mut buf)?;
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        // A read-only store's append region is exported whole (its end is
        // not known): its records, then what follows them.
        let ok = match info.name.as_str() {
            "value" => got == 0u64.to_le_bytes(),
            "wal" => got.starts_with(&store_bytes("wal")),
            "pages" => got == store_bytes("pages"),
            _ => false,
        };
        if !ok {
            return Ok(Err(format!("region {} altered", info.name)));
        }
        names.push(info.name);
    }
    names.sort();
    Ok(if names == ["pages", "value", "wal"] {
        Ok(())
    } else {
        Err(format!("its regions are {names:?}"))
    })
}

/// How each pair's record is found in the store in `dir`: "whole", or how it
/// went wrong.
fn records_in(dir: &Path, want: fn(u64) -> Vec<u8>) -> Result<Vec<&'static str>, String> {
    let store = Store::open_readonly_with(dir, small_opts())
        .map_err(|e| format!("{}open: {e}", store_lost(dir, &e)))?;
    if store.frozen() {
        return Err(format!("frozen: {:?}", store.report().metadata));
    }
    if !store.unavailable_regions().is_empty() {
        return Err(format!("{LOST}a region unavailable"));
    }
    let log = store
        .append_region("log")
        .map_err(|e| format!("log: {e}"))?;
    let mut back = vec![0u8; PAIRS as usize * RECORD];
    log.read(0, &mut back).map_err(|e| format!("log: {e}"))?;
    Ok((0..PAIRS)
        .zip(back.chunks(RECORD))
        .map(|(i, got)| {
            let want = want(i);
            if got == want {
                "whole"
            } else {
                how(got, &want)
            }
        })
        .collect())
}

/// Checks the pairs over two stores, of which `pairs` were attempted: what
/// was acknowledged is there, and an index record written after its value is
/// never there without it.
fn check_pairs(root: &Path, pairs: &BTreeMap<u64, Got>) -> Result<(), String> {
    let values =
        records_in(&root.join("values"), value_record).map_err(|e| format!("values: {e}"))?;
    let index = records_in(&root.join("index"), index_record).map_err(|e| format!("index: {e}"))?;
    for (&i, &got) in pairs {
        let found = (values[i as usize], index[i as usize]);
        let (value, entry) = (found.0 == "whole", found.1 == "whole");
        let lost = match got {
            Got::Nothing => false,
            Got::Value => !value,
            Got::Both => !(value && entry),
        };
        if lost {
            return Err(format!(
                "{}pair {i} acknowledged ({got:?}): value {}, index {}",
                if_lost(found.0 != "altered" && (got != Got::Both || found.1 != "altered")),
                if got == Got::Nothing { "-" } else { found.0 },
                if got == Got::Both { found.1 } else { "-" }
            ));
        }
        if dependent(i) && entry && !value {
            return Err(format!(
                "{}pair {i}: its index record names a value that is {}",
                if_lost(found.0 == "lost"),
                found.0
            ));
        }
    }
    Ok(())
}

/// Checks one crash state of the second workload: each file and store is as
/// last acknowledged or as the change attempted after it makes it, whole
/// either way; an export acknowledged reads back whole, and one that was
/// not is refused or whole, never wrong; the pairs as [`check_pairs`] says.
fn check_files(root: &Path, passed: &[&Made]) -> Result<(), String> {
    type Versions = (Option<u64>, Option<Option<u64>>);
    let mut files: BTreeMap<&str, Versions> = BTreeMap::new();
    let mut stores: BTreeMap<&str, (Place, Option<Place>)> = BTreeMap::new();
    let mut exports: BTreeMap<&str, bool> = BTreeMap::new();
    let mut pairs: BTreeMap<u64, Got> = BTreeMap::new();
    for m in passed {
        match m {
            Made::Ready => {}
            Made::File {
                name,
                version,
                acked,
            } => {
                let f = files.entry(name).or_insert((None, None));
                *f = if *acked {
                    (*version, None)
                } else {
                    (f.0, Some(*version))
                };
            }
            Made::Store { name, is, acked } => {
                let s = stores.entry(name).or_insert((Place::Gone, None));
                if *acked {
                    *s = (is.clone(), None);
                } else {
                    s.1 = Some(is.clone());
                }
            }
            Made::Export { name, acked } => {
                exports.insert(name, *acked);
            }
            Made::Pair { i, got } => {
                pairs.insert(*i, *got);
            }
        }
    }
    if !pairs.is_empty() || passed.contains(&&Made::Ready) {
        check_pairs(root, &pairs)?;
    }
    let mut found = read_files(&root.join("dir"))?;
    for (name, (was, tried)) in files {
        let found = found.remove(name).flatten();
        let is = |v: Option<u64>| found == v.map(|v| file_bytes(name, v));
        if !is(was) && !tried.is_some_and(is) {
            // An older version, or one whose length went back, is lost.
            let lost = found
                .as_ref()
                .is_none_or(|b| (0..VERSIONS).any(|v| how(b, &file_bytes(name, v)) == "lost"));
            return Err(format!(
                "{}file {name} ({:?} bytes) {}: neither acknowledged {was:?} nor attempted {tried:?}",
                if_lost(lost),
                found.map(|b| b.len()),
                if lost { "lost" } else { "altered" }
            ));
        }
    }
    if stores.contains_key("next") {
        finish_swap(root)?;
    }
    for (name, (was, tried)) in stores {
        let found = place_of(&root.join(name)).map_err(|e| format!("store {name}: {e}"))?;
        // A copy comes into place with its source stamp, which a swap needs
        // and removes only once the copy has left.
        if matches!(name, "copied" | "next")
            && found != Place::Gone
            && !root.join(name).join(STAMP).exists()
        {
            return Err(format!("{LOST}store {name} has no source stamp"));
        }
        if !was.allows(&found) && !tried.as_ref().is_some_and(|t| t.allows(&found)) {
            // Another store under the name, or none, is a rename lost; an
            // older state of the same one is not.
            let volume = |p: &Place| match p {
                Place::Whole(v, _) => v.clone(),
                Place::Gone => None,
            };
            return Err(format!(
                "{}store {name} is {found:?}: acknowledged {was:?}, attempted {tried:?}",
                if_lost(volume(&found).is_none() || volume(&found) != volume(&was))
            ));
        }
    }
    for (name, acked) in exports {
        let dir = root.join(name);
        match read_export(&dir) {
            Ok(Ok(())) => {}
            Ok(Err(why)) => return Err(format!("{}export {name}: {why}", export_lost(&dir))),
            Err(_) if !acked => {}
            Err(e) => {
                return Err(format!(
                    "{}export {name} acknowledged, not readable: {e}",
                    export_lost(&dir)
                ));
            }
        }
    }
    Ok(())
}

// ----- replay and check ---------------------------------------------------------

/// What must hold once a mark has been passed.
#[derive(Debug, Clone)]
enum Ack {
    Created,
    Append {
        i: u64,
        offset: u64,
    },
    Page {
        offset: u64,
        seed: u64,
    },
    SlotTry(u64),
    Slot(u64),
    /// A format-2 change attempted: the region's state it makes.
    RegionTry(String, Held),
    /// Acknowledged: the region's state.
    Region(String, Held),
    /// A mark of the second workload.
    Made(Made),
    /// The workload of the swaps begins.
    Swaps,
    /// Round `.0` of them acknowledged: of each way the volumes of the old
    /// store and of the new.
    Swapped(u64, [[String; 2]; 2]),
}

/// Whether the states from this mark on are checked: the workload's
/// store, or the second workload's files, are there.
fn starts_checking(a: &Ack) -> bool {
    matches!(a, Ack::Created | Ack::Swaps | Ack::Made(Made::Ready))
}

/// What a store holds of a changed region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Gone,
    Unavailable,
    /// Served: its length and generation.
    Served(u64, u64),
}

/// When each mark was made, in milliseconds of the workload.
fn parse_times(text: &str) -> BTreeMap<&str, u64> {
    let one = |line: &'_ str| {
        let ms = line.rsplit_once(" @")?.1.parse().ok()?;
        Some((line.split(' ').next()?.len(), ms))
    };
    text.lines()
        .filter_map(|l| one(l).map(|(mark, ms)| (&l[..mark], ms)))
        .collect()
}

fn parse_acks(text: &str) -> BTreeMap<String, Ack> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.rsplit_once(" @").map_or(line, |l| l.0);
        let w: Vec<&str> = line.split(' ').collect();
        let num = |k: usize| w[k].parse::<u64>().unwrap();
        let ack = match w[1] {
            "created" => Ack::Created,
            "swaps" => Ack::Swaps,
            "swapped" => {
                let v = |k: usize| w[k].to_owned();
                Ack::Swapped(num(2), [[v(3), v(4)], [v(5), v(6)]])
            }
            "append" => Ack::Append {
                i: num(2),
                offset: num(3),
            },
            "page" => Ack::Page {
                offset: num(2),
                seed: num(3),
            },
            "slot-try" => Ack::SlotTry(num(2)),
            "slot" => Ack::Slot(num(2)),
            "region-try" | "region" => {
                let state = match w[3] {
                    "gone" => Held::Gone,
                    "unavailable" => Held::Unavailable,
                    _ => Held::Served(num(3), num(4)),
                };
                if w[1] == "region" {
                    Ack::Region(w[2].to_owned(), state)
                } else {
                    Ack::RegionTry(w[2].to_owned(), state)
                }
            }
            other => Ack::Made(
                parse_made(&w).unwrap_or_else(|| panic!("unknown acknowledgement {other}")),
            ),
        };
        out.insert(w[0].to_owned(), ack);
    }
    out
}

/// Checks one crash state: the store opens read-only and every
/// acknowledgement passed so far holds.
fn check_state(mnt: &Path, passed: &[&Ack]) -> Result<(), String> {
    let made: Vec<&Made> = passed
        .iter()
        .filter_map(|a| match a {
            Ack::Made(m) => Some(m),
            _ => None,
        })
        .collect();
    if !made.is_empty() {
        assert_eq!(made.len(), passed.len(), "a log is of one workload");
        return check_files(mnt, &made);
    }
    if let Some(Ack::Swaps) = passed.first() {
        return check_swaps(mnt, passed);
    }
    let dir = mnt.join("store");
    let lost = |e: &Error| store_lost(&dir, e);
    let store = Store::open_readonly(&dir).map_err(|e| format!("{}open: {e}", lost(&e)))?;
    let wal = store
        .append_region("wal")
        .map_err(|e| format!("{}wal: {e}", lost(&e)))?;
    let pages = store
        .page_region("pages")
        .map_err(|e| format!("{}pages: {e}", lost(&e)))?;
    let mut last_slot = None;
    let mut tried = None;
    // Each changed region's acknowledged state, and the state a change
    // attempted after it makes (before any acknowledgement: absent).
    let mut acked: BTreeMap<&str, Held> = BTreeMap::new();
    let mut pending: BTreeMap<&str, Held> = BTreeMap::new();
    for a in passed {
        match a {
            Ack::Created => {}
            Ack::Append { i, offset } => {
                let mut back = vec![0u8; RECORD];
                wal.read(*offset, &mut back)
                    .map_err(|e| format!("{}record {i}: {e}", lost(&e)))?;
                if back != record(*i) {
                    let how = how(&back, &record(*i));
                    let lost = if_lost(how == "lost");
                    return Err(format!("{lost}record {i} at {offset} {how}"));
                }
            }
            Ack::Page { offset, seed } => {
                let mut back = vec![0u8; RECORD];
                pages
                    .read(pages.pos(*offset).map_err(|e| e.to_string())?, &mut back)
                    .map_err(|e| format!("{}page {offset}: {e}", lost(&e)))?;
                if back != record(*seed) {
                    let how = how(&back, &record(*seed));
                    let lost = if_lost(how == "lost");
                    return Err(format!("{lost}page at {offset} {how}"));
                }
            }
            Ack::SlotTry(v) => tried = Some(*v),
            Ack::Slot(v) => last_slot = Some(*v),
            Ack::RegionTry(name, state) => {
                acked.entry(name.as_str()).or_insert(Held::Gone);
                pending.insert(name.as_str(), *state);
            }
            Ack::Region(name, state) => {
                acked.insert(name.as_str(), *state);
                pending.remove(name.as_str());
            }
            Ack::Made(_) | Ack::Swaps | Ack::Swapped(..) => {
                return Err(format!("{a:?} in the first workload's log"));
            }
        }
    }
    if store.frozen() {
        return Err(format!("frozen: {:?}", store.report().metadata));
    }
    let unavailable = store.unavailable_regions();
    for (name, was) in &acked {
        let found = if unavailable.iter().any(|u| u.name == *name) {
            Held::Unavailable
        } else {
            match store.page_region(name) {
                Ok(r) => Held::Served(r.size(), r.generation().get()),
                Err(Error::NotFound { .. }) => Held::Gone,
                Err(e) => return Err(format!("region {name}: {e}")),
            }
        };
        if found != *was && pending.get(name) != Some(&found) {
            return Err(format!(
                "{}region {name} is {found:?}: acknowledged {was:?}, attempted {:?}",
                if_lost(found == Held::Unavailable),
                pending.get(name)
            ));
        }
    }
    if let Some(u) = unavailable
        .iter()
        .find(|u| !acked.contains_key(u.name.as_str()))
    {
        return Err(format!("{LOST}region unavailable: {u:?}"));
    }
    let slot = store.slot("manifest").map_err(|e| format!("slot: {e}"))?;
    let value = slot
        .read()
        .map_err(|e| format!("slot: {e}"))?
        .map(|b| u64::from_le_bytes(b.as_slice().try_into().unwrap_or([0xFF; 8])));
    // The last acknowledged value, or the one of a commit attempted after
    // it; before any acknowledgement, empty is allowed too.
    let allowed =
        |v: Option<u64>| v == last_slot || (v.is_some() && v == tried && tried > last_slot);
    if !allowed(value) {
        return Err(format!(
            "slot holds {value:?}: last acknowledged {last_slot:?}, last attempted {tried:?}"
        ));
    }
    Ok(())
}

#[test]
#[ignore = "run by the crash-replay CI job"]
fn crash_phase_replay() {
    let log_path = env_path("STORE_IO_CRASH_LOG");
    let log = std::fs::File::open(&log_path).unwrap();
    let size: u64 = std::env::var("STORE_IO_CRASH_SIZE")
        .unwrap()
        .parse()
        .unwrap();
    let acks = parse_acks(&std::fs::read_to_string(env_path("STORE_IO_CRASH_ACKS")).unwrap());
    let mnt = env_path("STORE_IO_CRASH_MNT");
    let work = env_path("STORE_IO_CRASH_WORK");
    let fs = std::env::var("STORE_IO_CRASH_FS").unwrap_or_default();
    let entries = read_log(&log);
    let base_path = work.join("base.img");
    let base = std::fs::File::create(&base_path).unwrap();
    base.set_len(size).unwrap();
    let created = entries
        .iter()
        .position(|e| {
            e.mark
                .as_deref()
                .is_some_and(|m| acks.get(m).is_some_and(starts_checking))
        })
        .expect("the log has no mark for the store's creation");
    let mut passed: Vec<&Ack> = Vec::new();
    // On NTFS a page of its journal may be durable by itself while an earlier
    // one is still in the cache, here all lost.
    let mut cache = Cache::default();
    let mut gaps = (0u64, 0u64);
    let own = entries.iter().any(|e| e.flags & HELD != 0);
    let (mut states, mut flushes, mut marks) = (0u64, 0u64, 0u64);
    for (n, e) in entries.iter().enumerate() {
        apply(&log, &base, e);
        if let Some(m) = &e.mark {
            if let Some(a) = acks.get(m) {
                passed.push(a);
            }
            marks += 1;
        }
        if e.flags & (FLUSH | FUA) != 0 && e.flags & HELD == 0 {
            flushes += 1;
        }
        if own {
            cache.pass(n, e);
        }
        // A write only held changes nothing yet.
        if n < created || e.flags & HELD != 0 {
            continue;
        }
        // The device as it stood after entry `n`, mounted as after a crash.
        let state = State {
            log: &log,
            log_path: &log_path,
            base: &base_path,
            extra: &[],
            fs: &fs,
            mnt: &mnt,
            work: &work,
            name: &format!("state-{n}"),
        };
        let gap = own && journal_gap(&log, &cache.held, &[], &cache.beside);
        gaps.0 += u64::from(gap);
        if let Err(why) = stack::with_state(&state, |mnt| check_state(mnt, &passed)) {
            let why = format!(
                "crash state after entry {n} of {} (flags {:#x}, mark {:?}, {} flushes before \
                 it left a write in the cache): {why}",
                entries.len(),
                e.flags,
                e.mark,
                cache.left
            );
            assert!(gap && given_up(&why), "{why}");
            eprintln!("{why}\n    NTFS's journal, a later page of it kept and an earlier one lost");
            gaps.1 += 1;
        }
        states += 1;
        if states % 100 == 0 {
            eprintln!(
                "{states} crash states checked (entry {n} of {})",
                entries.len()
            );
        }
    }
    // Every acknowledgement was found in the log, in the order noted: a
    // missing mark cannot shrink what was checked.
    assert_eq!(
        passed.len(),
        acks.len(),
        "acknowledgements missing from the log"
    );
    let order: Vec<u64> = entries
        .iter()
        .filter_map(|e| e.mark.as_deref()?.strip_prefix('a')?.parse().ok())
        .collect();
    assert!(
        order.iter().enumerate().all(|(k, n)| *n == k as u64),
        "marks out of order: {order:?}"
    );
    eprintln!(
        "{states} crash states checked ({} entries, {flushes} flushes or FUA, {marks} marks, {} acknowledgements)",
        entries.len(),
        acks.len()
    );
    eprintln!("{}", finished());
    if own {
        eprintln!(
            "{} of these states keep a page of NTFS's journal and lose an earlier one: {} lost \
             something; {} flushes left a write in the cache",
            gaps.0, gaps.1, cache.left
        );
    }
    assert!(states > 0);
}

// ----- subsets between flushes (SIM-05) -------------------------------------------

/// A write the device may still hold in its volatile cache when it is logged:
/// not FUA, not a flush, discard or mark. dm-log-writes logs such writes at
/// the flush that makes them durable, as one run just before it.
fn is_cached_write(e: &Entry) -> bool {
    e.len > 0 && e.flags & (FLUSH | FUA | DISCARD | MARK | HELD) == 0
}

/// splitmix64: well mixed from any seed (an entry index is small).
fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Which members of a run of `k` cached writes a crash before their flush
/// could have kept, besides none and all (the prefix states), at most `cap`
/// distinct subsets, each sorted: every proper subset when they fit;
/// otherwise each write alone and all but each one (as many as fit), then
/// seeded random subsets.
fn subsets(k: usize, cap: usize, seed: u64) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::new();
    if k < 2 || cap == 0 {
        return out;
    }
    if k < 63 && (1u64 << k) - 2 <= cap as u64 {
        for mask in 1..(1u64 << k) - 1 {
            out.push((0..k).filter(|i| mask & (1 << i) != 0).collect());
        }
        return out;
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut add = |s: Vec<usize>, out: &mut Vec<Vec<usize>>| {
        if out.len() < cap && !s.is_empty() && s.len() < k && seen.insert(s.clone()) {
            out.push(s);
        }
    };
    for i in 0..k {
        add(vec![i], &mut out);
        add((0..k).filter(|j| *j != i).collect(), &mut out);
    }
    let mut state = seed;
    let mut next = || splitmix(&mut state);
    // Bounded: duplicates are skipped, never retried for ever.
    for _ in 0..cap.saturating_mul(8) {
        if out.len() == cap {
            break;
        }
        let s: Vec<usize> = (0..k).filter(|_| next() >> 63 == 1).collect();
        add(s, &mut out);
    }
    out
}

/// What a write held: its place, and how each 4 KiB of it begins (a file
/// system's own blocks say there what they are).
fn describe(log: &std::fs::File, e: &Entry) -> String {
    let mut buf = vec![0u8; e.len as usize];
    stack::read_at(log, &mut buf, e.data);
    let kinds: Vec<String> = buf
        .chunks(4096)
        .take(8)
        .map(|b| b[..b.len().min(16)].escape_ascii().to_string())
        .collect();
    format!("{} bytes at {}: {}", e.len, e.at, kinds.join(" | "))
}

/// A write durable by itself, logged where the initiator had its answer.
fn is_durable_write(e: &Entry) -> bool {
    e.len > 0 && e.flags & FUA != 0 && e.flags & HELD == 0
}

/// Bytes of a page: NTFS's journal is made of them.
const PAGE: u64 = 4096;

/// What a volatile cache held, read from a log that says so (`HELD`). Each
/// write with its place in the log, in order.
#[derive(Debug, Default)]
struct Cache {
    held: Vec<(usize, Entry)>,
    /// Durable by themselves (FUA) since the oldest write held was taken.
    beside: Vec<(usize, Entry)>,
    /// Flushes so far that left writes in the cache.
    left: u64,
    /// Something changed, or was acknowledged, since the states were last
    /// checked.
    fresh: bool,
}

impl Cache {
    /// Goes past entry `n` of the log.
    fn pass(&mut self, n: usize, e: &Entry) {
        self.left += u64::from(e.flags & LEFT != 0);
        if e.flags & HELD != 0 {
            self.held.push((n, e.clone()));
        } else if is_durable_write(e) {
            // Answered now, and taken before: what it goes over and is older
            // can never come back, as `logdisk/` has it.
            let own =
                |h: &(usize, Entry)| h.1.flags & FUA != 0 && (h.1.at, h.1.len) == (e.at, e.len);
            let place = self.held.iter().position(own);
            let place = place.unwrap_or_else(|| panic!("entry {n} was not held"));
            let newer = self.held.split_off(place + 1);
            let (taken, _) = self.held.remove(place);
            let (from, to) = (e.at, e.at + e.len);
            let mut kept = Vec::new();
            for (n, h) in self.held.drain(..) {
                let end = h.at + h.len;
                if end <= from || to <= h.at {
                    kept.push((n, h));
                    continue;
                }
                if h.at < from {
                    kept.push((n, piece(&h, 0, from - h.at)));
                }
                if to < end {
                    kept.push((n, piece(&h, to - h.at, end - to)));
                }
            }
            kept.extend(newer);
            self.held = kept;
            self.beside.push((taken, e.clone()));
        } else if is_cached_write(e) {
            // A flush covers the oldest: durable in the order they came.
            let (_, h) = self.held.remove(0);
            assert_eq!((h.at, h.len), (e.at, e.len), "entry {n} was not held");
            return;
        }
        let oldest = self.held.first().map_or(usize::MAX, |h| h.0);
        self.beside.retain(|b| b.0 > oldest);
        self.fresh = true;
    }
}

/// `len` bytes of a write, from its byte `from` on.
fn piece(e: &Entry, from: u64, len: u64) -> Entry {
    Entry {
        at: e.at + from,
        len,
        data: e.data + from,
        ..e.clone()
    }
}

/// States that tear a write of `run`: a write of several pages of which only
/// the first or only the last ones arrived, what came before it whole, and
/// of what came after it some. At most `cap`, seeded.
fn torn(run: &[(usize, Entry)], cap: usize, seed: u64) -> Vec<Vec<(usize, Entry)>> {
    let long: Vec<usize> = (0..run.len()).filter(|i| run[*i].1.len > PAGE).collect();
    let mut state = seed;
    let mut next = || splitmix(&mut state);
    let mut out = Vec::new();
    for _ in 0..if long.is_empty() { 0 } else { cap } {
        let w = long[next() as usize % long.len()];
        let e = &run[w].1;
        let pages = e.len.div_ceil(PAGE);
        let cut = (1 + next() % (pages - 1)) * PAGE;
        let part = if next() >> 63 == 0 {
            piece(e, 0, cut)
        } else {
            piece(e, cut, e.len - cut)
        };
        let mut kept = run[..w].to_vec();
        kept.push((w, part));
        kept.extend(
            (w + 1..run.len())
                .filter(|_| next() >> 63 == 1)
                .map(|i| (i, run[i].1.clone())),
        );
        for (i, k) in kept[..w].iter_mut().enumerate() {
            k.0 = i;
        }
        out.push(kept);
    }
    out
}

/// The states that cut one write of `run` short after each of its pages, what
/// came before it whole and nothing after it: for each write of the journal
/// not in `done`, which it then is. A rename in two steps shows between them
/// where a page of the journal ends there.
fn cuts_short(
    log: &std::fs::File,
    run: &[(usize, Entry)],
    done: &mut std::collections::BTreeSet<usize>,
) -> Vec<Vec<(usize, Entry)>> {
    let whole = |i: usize| (i, run[i].1.clone());
    let mut out = Vec::new();
    for (i, (n, e)) in run.iter().enumerate() {
        let mut first = [0; 4];
        stack::read_at(log, &mut first, e.data);
        if first != *b"RCRD" || !done.insert(*n) {
            continue;
        }
        for len in (PAGE..e.len).step_by(PAGE as usize) {
            out.push((0..i).map(whole).chain([(i, piece(e, 0, len))]).collect());
        }
    }
    out
}

/// Whether a state holds a page of NTFS's journal and lost another one
/// written before it: `run`, of which it keeps `kept` (each with its place
/// in `run`), and the writes durable `beside` it.
///
/// NTFS writes the pages of its journal, then the last of them, and flushes
/// only after both. A drive with a volatile write cache may keep the second
/// write and lose the first, and NTFS then gives up what the journal held:
/// changes that were durable long before the cut. No call of a program
/// changes that, so what NTFS gives up in such a state ([`given_up`]) is
/// counted, not asserted. A page written again later is not missing: the
/// later one has what it had.
fn journal_gap(
    log: &std::fs::File,
    run: &[(usize, Entry)],
    kept: &[(usize, Entry)],
    beside: &[(usize, Entry)],
) -> bool {
    let mut pages: Vec<(usize, u64, bool)> = Vec::new();
    let mut add = |n: usize, e: &Entry, has: &dyn Fn(u64) -> bool| {
        for from in (0..e.len).step_by(PAGE as usize) {
            let mut first = [0; 4];
            stack::read_at(log, &mut first, e.data + from);
            if first == *b"RCRD" {
                pages.push((n, e.at + from, has(e.at + from)));
            }
        }
    };
    for (i, (n, e)) in run.iter().enumerate() {
        add(*n, e, &|at| {
            kept.iter()
                .any(|(k, p)| *k == i && p.at <= at && at < p.at + p.len)
        });
    }
    for (n, e) in beside {
        add(*n, e, &|_| true);
    }
    pages.sort_by_key(|p| p.0);
    (0..pages.len()).any(|l| {
        let after = || pages[l + 1..].iter().filter(|p| p.2);
        !pages[l].2 && after().all(|p| p.1 != pages[l].1) && after().next().is_some()
    })
}

/// Begins what a check says of a name or a length that went back, with what
/// that alone explains: all that NTFS loses when it gives up its journal.
const LOST: &str = "a name or a length lost: ";

/// More than any file of the second workload has.
const VERSIONS: u64 = 16;

/// Whether what a check found is that and nothing else. Whatever does not
/// say so is not: a store that finds itself damaged, bytes nobody wrote, a
/// volume that does not mount.
fn given_up(why: &str) -> bool {
    why.contains(LOST)
}

/// What a check found without the numbers in it, to count the same ones.
fn kind(why: &str) -> String {
    let line = why.lines().next().unwrap_or_default();
    line.split_inclusive(|c: char| !c.is_ascii_alphanumeric())
        .map(|w| {
            let end = w.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
            if end.contains(|c: char| c.is_ascii_digit()) {
                format!("#{}", &w[end.len()..])
            } else {
                w.to_owned()
            }
        })
        .collect()
}

/// [`LOST`] if `lost`.
fn if_lost(lost: bool) -> &'static str {
    if lost { LOST } else { "" }
}

/// [`LOST`] if this error of the store in `dir` is that its container is
/// gone, is too short, or begins with zeros, its valid length gone back.
fn store_lost(dir: &Path, e: &Error) -> &'static str {
    if_lost(
        matches!(e, Error::NotFound { .. })
            || e.to_string().contains("Truncated")
            || std::fs::read(dir.join(store_io::CONTAINER))
                .is_ok_and(|b| b.iter().take(4096).all(|b| *b == 0)),
    )
}

/// [`LOST`] if a file of the export in `dir` is gone or ends early, or in
/// zeros it was not given.
fn export_lost(dir: &Path) -> &'static str {
    let mut wal = store_bytes("wal");
    wal.resize(1 << 20, 0);
    let went_back = |name: &str, want: &[u8]| {
        std::fs::read(dir.join(name)).map_or(true, |b| b != want && how(&b, want) == "lost")
    };
    let info = std::fs::read(dir.join("regions.info")).unwrap_or_default();
    if_lost(
        info.is_empty()
            || info.ends_with(&[0; 16])
            || went_back("region-00000.data", &store_bytes("pages"))
            || went_back("region-00001.data", &wal)
            || went_back("region-00002.data", &0u64.to_le_bytes()),
    )
}

/// How `found`, which should be `want`, went wrong: "lost" if it is `want`
/// up to a place and nothing but zeros after it, as a file is whose valid
/// length went back; else "altered".
fn how(found: &[u8], want: &[u8]) -> &'static str {
    let same = found.iter().zip(want).take_while(|(a, b)| a == b).count();
    if found[same..].iter().all(|b| *b == 0) {
        "lost"
    } else {
        "altered"
    }
}

/// A run of a file's clusters: the first page of the file it holds, how many,
/// and where they lie on the device.
type Run = (u64, u64, u64);

/// Where the file at `path` lies on the device, whose NTFS begins at `part`.
fn runs_of(path: &Path, part: u64) -> Vec<Run> {
    let out = std::process::Command::new("fsutil")
        .args(["file", "queryextents"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut n = l
                .split_whitespace()
                .filter_map(|w| u64::from_str_radix(w.strip_prefix("0x")?, 16).ok());
            Some((n.next()?, n.next()?, part + n.next()?.checked_mul(PAGE)?))
        })
        .collect()
}

/// Where the NTFS of the device in `image` begins; its clusters are pages.
fn ntfs_at(image: &Path) -> u64 {
    let f = std::fs::File::open(image).unwrap();
    let mut b = [0; 16];
    let at = (1..64)
        .map(|m| m << 20)
        .find(|at| {
            stack::read_at(&f, &mut b, *at);
            b[3..11] == *b"NTFS    "
        })
        .expect("an NTFS volume");
    let cluster = u64::from(u16::from_le_bytes([b[11], b[12]])) * u64::from(b[13]);
    assert_eq!(cluster, PAGE, "bytes a cluster");
    at
}

/// What a state holds: each container's bytes, and where every file lies.
struct Contents {
    containers: BTreeMap<PathBuf, Vec<u8>>,
    runs: BTreeMap<PathBuf, Vec<Run>>,
    /// The clusters of each container, read past the file system once the
    /// file was read: at each place of the device, its page.
    raw: BTreeMap<u64, Vec<u8>>,
}

/// The page at `place` of the device a state is, before anything mounts it.
fn before_mount(state: &State<'_>, place: u64) -> Vec<u8> {
    let mut page = vec![0; PAGE as usize];
    stack::read_at(&std::fs::File::open(state.base).unwrap(), &mut page, place);
    for e in state.extra {
        for from in (0..e.len).step_by(PAGE as usize) {
            if e.at + from == place {
                stack::read_at(state.log, &mut page, e.data + from);
            }
        }
    }
    page
}

impl Contents {
    fn of(state: &State<'_>, part: u64) -> Self {
        let mut c = Self {
            containers: BTreeMap::new(),
            runs: BTreeMap::new(),
            raw: BTreeMap::new(),
        };
        let read = stack::with_state(state, |mnt| {
            let mut dirs = vec![mnt.to_owned()];
            while let Some(d) = dirs.pop() {
                let Ok(names) = std::fs::read_dir(&d) else {
                    continue;
                };
                for path in names.flatten().map(|n| n.path()) {
                    let short = path.strip_prefix(mnt).unwrap().to_owned();
                    if path.is_dir() {
                        dirs.push(path);
                        continue;
                    }
                    c.runs.insert(short.clone(), runs_of(&path, part));
                    if path.ends_with(store_io::CONTAINER) {
                        if let Ok(b) = std::fs::read(&path) {
                            let disk = std::env::var("STORE_IO_CRASH_DISK").unwrap();
                            let disk = std::fs::File::open(format!(r"\\.\PhysicalDrive{disk}")).unwrap();
                            for (_, len, at) in &c.runs[&short] {
                                for place in (0..*len).map(|p| at + p * PAGE) {
                                    let mut page = vec![0; PAGE as usize];
                                    stack::read_at(&disk, &mut page, place);
                                    c.raw.insert(place, page);
                                }
                            }
                            c.containers.insert(short, b);
                        }
                    }
                }
            }
            Ok(())
        });
        read.unwrap();
        c
    }

    /// The file whose clusters hold `place` of the device, and which page of
    /// it that is.
    fn owners(&self, place: u64) -> Vec<String> {
        let mut all = Vec::new();
        for (path, runs) in &self.runs {
            for (first, len, at) in runs {
                if (*at..at + len * PAGE).contains(&place) {
                    let within = first * PAGE + (place - at);
                    all.push(format!("{} at {within}", path.display()));
                }
            }
        }
        all
    }

    /// Clusters that two files of the state have: writing to one would change
    /// the other.
    fn shared(&self) -> Vec<String> {
        let mut all: Vec<(u64, u64, &PathBuf)> = Vec::new();
        for (path, runs) in &self.runs {
            all.extend(runs.iter().map(|(_, len, at)| (*at, at + len * PAGE, path)));
        }
        all.sort();
        all.windows(2)
            .filter(|w| w[1].0 < w[0].1)
            .map(|w| format!("{} and {}", w[0].2.display(), w[1].2.display()))
            .collect()
    }

    fn place(&self, name: &Path, at: u64) -> Option<u64> {
        let page = at / PAGE;
        let runs = self.runs.get(name)?;
        let r = runs.iter().find(|r| (r.0..r.0 + r.1).contains(&page))?;
        Some(r.2 + (page - r.0) * PAGE)
    }
}

/// Every write of the page `page` anywhere on the device before entry `n`,
/// and every write of the place `place`, with whether it wrote that page.
fn history(log: &std::fs::File, before: &[Entry], page: &[u8], place: Option<u64>) -> String {
    let (mut same, mut there) = (Vec::new(), Vec::new());
    let mut got = vec![0; PAGE as usize];
    for (n, e) in before.iter().enumerate() {
        if !(is_cached_write(e) || is_durable_write(e)) {
            continue;
        }
        for from in (0..e.len / PAGE).map(|p| p * PAGE) {
            stack::read_at(log, &mut got, e.data + from);
            let is = got == page;
            if is {
                same.push((n, e.at + from));
            }
            if Some(e.at + from) == place {
                there.push((n, is));
            }
        }
    }
    let ends = |v: &[(usize, u64)]| format!("{:?} of {}", &v[..v.len().min(4)], v.len());
    format!(
        "written (entry, place) {}; its place {place:?} written (entry, the same page) {there:?}",
        ends(&same)
    )
}

/// Whether a damaged store is one whose valid length went back: each page of
/// each container in `state` is as in the state that keeps all of the cache,
/// `whole`, or none of it, `none`, or zeros. What was compared, and of any
/// other page where in the log, of which `before` is the part passed, it was
/// ever written.
fn zeroed(
    state: &State<'_>,
    whole: &State<'_>,
    none: &State<'_>,
    before: &[Entry],
) -> (bool, String) {
    let part = ntfs_at(state.base);
    let found = Contents::of(state, part);
    let refs = [Contents::of(whole, part), Contents::of(none, part)];
    let (mut only, mut said) = (true, Vec::new());
    let shared = found.shared();
    if !shared.is_empty() {
        only = false;
        said.push(format!("TWO FILES ON THE SAME CLUSTERS: {shared:?}"));
    }
    for (name, bytes) in &found.containers {
        let (mut zeros, mut odd) = (Vec::new(), Vec::new());
        for (i, page) in bytes.chunks(PAGE as usize).enumerate() {
            let at = i * PAGE as usize;
            let same = |r: &Contents| {
                r.containers
                    .get(name)
                    .and_then(|b| b.get(at..at + page.len()))
                    == Some(page)
            };
            if !refs.iter().any(same) {
                let zero = page.iter().all(|b| *b == 0);
                if zero { &mut zeros } else { &mut odd }.push(at);
            }
        }
        only &= odd.is_empty();
        said.push(format!(
            "{}: {} bytes at {:?}, whole {:?}, {} pages zeros in place of data (from {:?}), \
             {} other pages",
            name.display(),
            bytes.len(),
            found.runs.get(name),
            refs[0].runs.get(name),
            zeros.len(),
            zeros.first(),
            odd.len(),
        ));
        let (mut kept, mut changed) = (0, Vec::new());
        for (_, len, at) in &found.runs[name] {
            for place in (0..*len).map(|p| at + p * PAGE) {
                if before_mount(state, place) == found.raw[&place] {
                    kept += 1;
                } else {
                    changed.push(place - at);
                }
            }
        }
        said.push(format!(
            "RAW: of its clusters {kept} hold after the mount what they held before it, others: {changed:?}"
        ));
        for at in odd {
            if let Some(place) = found.place(name, at as u64) {
                let was = before_mount(state, place);
                let want = refs[0].containers.get(name).and_then(|b| b.get(at..at + PAGE as usize));
                said.push(format!(
                    "RAW page at {at}: before the mount {} (as in the whole state: {}); after it {} (as the file reads: {})",
                    was[..24].escape_ascii(),
                    want == Some(&was[..]),
                    found.raw[&place][..24].escape_ascii(),
                    found.raw[&place] == bytes[at..at + PAGE as usize],
                ));
            }
            let page = &bytes[at..bytes.len().min(at + PAGE as usize)];
            let place = found.place(name, at as u64);
            said.push(format!(
                "odd page at {at}: {} ..., {} zeros; {}; in the whole state that place is of {:?}",
                page[..24.min(page.len())].escape_ascii(),
                page.iter().filter(|b| **b == 0).count(),
                history(state.log, before, page, place),
                place.map(|p| refs[0].owners(p))
            ));
        }
    }
    (only, said.join("\n      "))
}

trait Odd {
    fn is_err_and_odd(&self) -> bool;
}
impl Odd for Result<(), String> {
    fn is_err_and_odd(&self) -> bool {
        self.as_ref().is_err_and(|w| w.contains("HeaderCrc"))
    }
}

fn said(program: &str, args: &[&str]) -> (Option<i32>, String) {
    let out = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).replace('\r', "\n");
    (out.status.code(), text)
}

/// Who Windows says has the clusters of the store, and what chkdsk says.
fn ask(mnt: &Path, _work: &Path, odd: bool, passed: &[&Ack]) -> String {
    let store = mnt.join("store").join(store_io::CONTAINER);
    let owners = |all: bool| {
        let mut found: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
        let mut raw = Vec::new();
        for (_, len, at) in runs_of(&store, 0) {
            let first = at / PAGE;
            let every: Vec<String> = (first..first + len).map(|c| c.to_string()).collect();
            for some in every.chunks(4000) {
                let mut args = vec!["volume", "querycluster", "S:"];
                args.extend(some.iter().map(String::as_str));
                let (code, text) = said("fsutil", &args);
                if code != Some(0) {
                    raw.push(format!("querycluster {code:?}: {}", text.trim()));
                }
                for l in text.lines().filter(|l| l.starts_with("Cluster")) {
                    let mut w = l.split_whitespace();
                    let c = w.nth(1).and_then(|c| u64::from_str_radix(c.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
                    let who = w.collect::<Vec<_>>().join(" ");
                    let e = found.entry(who).or_insert((0, c, c));
                    e.0 += 1;
                    e.1 = e.1.min(c);
                    e.2 = e.2.max(c);
                    if all && raw.len() < 12 && !l.contains("store.sio") {
                        raw.push(l.to_owned());
                    }
                }
            }
        }
        format!("owners (clusters, first, last) {found:?} {raw:?}")
    };
    let mut s = owners(odd);
    let (_, dirty) = said("fsutil", &["dirty", "query", "S:"]);
    let (code, text) = said("chkdsk", &["S:"]);
    let lines = |t: &str| {
        t.lines()
            .map(str::trim)
            .filter(|l| {
                let l = l.to_lowercase();
                !l.contains("percent") && !l.contains("progress:")
                    && ["error", "corrupt", "cross", "bitmap", "allocat", "problem", "incorrect", "free space", "log file", "attribute", "orphan"]
                        .iter()
                        .any(|w| l.contains(w))
            })
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    s.push_str(&format!("; dirty: {}; chkdsk {code:?} {:?}", dirty.trim(), lines(&text)));
    if odd {
        let (code, fixed) = said("chkdsk", &["S:", "/f", "/x"]);
        s.push_str(&format!("\n  CHKDSK WHOLE BEFORE /f:\n{text}\n  /f {code:?}:\n{fixed}"));
        s.push_str(&format!(
            "\n  after /f: {:?}; {}; there {}",
            check_state(mnt, passed),
            owners(true),
            listing(mnt, 2)
        ));
    }
    s
}

/// What is under `dir`, two levels of it.
fn listing(dir: &Path, deep: usize) -> String {
    let names = match std::fs::read_dir(dir) {
        Err(e) => return format!("[{e}]"),
        Ok(names) => names,
    };
    let each = names.map(|n| match n {
        Err(e) => format!("[{e}]"),
        Ok(n) => {
            let is_dir = n.file_type().is_ok_and(|t| t.is_dir());
            let len = n.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
            let name = n.file_name().to_string_lossy().into_owned();
            if is_dir && deep > 0 {
                format!("{name}/ {{ {} }}", listing(&n.path(), deep - 1))
            } else {
                format!("{name} ({len})")
            }
        }
    });
    each.collect::<Vec<_>>().join(", ")
}

/// Subset states (SIM-05): for every run of cached writes from the store's
/// creation on, the device as a crash before their flush could leave it,
/// keeping only some of them: the store opens and every acknowledgement
/// passed before the run holds. `STORE_IO_CRASH_SUBSETS` caps the subsets
/// per run (default 16).
///
/// A log of `dm-log-writes` has the runs as they became durable. One of
/// `logdisk/` has what the cache held: there the states are those just
/// before each write or flush that made something durable, those that lose a
/// write durable by itself and keep a cached one from before it among them,
/// and some that tear a write.
#[test]
#[ignore = "run by the crash-replay CI job"]
fn crash_phase_subsets() {
    let log_path = env_path("STORE_IO_CRASH_LOG");
    let log = std::fs::File::open(&log_path).unwrap();
    let size: u64 = std::env::var("STORE_IO_CRASH_SIZE")
        .unwrap()
        .parse()
        .unwrap();
    let cap: usize = std::env::var("STORE_IO_CRASH_SUBSETS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16);
    let acks = std::fs::read_to_string(env_path("STORE_IO_CRASH_ACKS")).unwrap();
    let (times, acks) = (parse_times(&acks), parse_acks(&acks));
    // Of the last mark passed, and of the first state checked.
    let (mut now, mut from) = (0, 0);
    let mnt = env_path("STORE_IO_CRASH_MNT");
    let work = env_path("STORE_IO_CRASH_WORK");
    let fs = std::env::var("STORE_IO_CRASH_FS").unwrap_or_default();
    // Of the states chosen: another number, others.
    let seed = std::env::var("STORE_IO_CRASH_SEED").map_or(0, |v| v.parse::<u64>().unwrap());
    let seed = |n: usize| n as u64 ^ (seed << 32);
    let entries = read_log(&log);
    let only: usize = std::env::var("STORE_IO_CRASH_ONLY").unwrap().parse().unwrap();
    let base_path = work.join("subset-base.img");
    let base = std::fs::File::create(&base_path).unwrap();
    base.set_len(size).unwrap();
    let mut passed: Vec<&Ack> = Vec::new();
    let mut created = false;
    let (mut runs, mut states, mut tears, mut largest) = (0u64, 0u64, 0u64, 0usize);
    // Each kind of loss, and whether NTFS's journal explains it: where in the
    // log, and how long after the first state checked. And when a page of the
    // journal was missing, lost or not.
    let mut kinds: BTreeMap<(bool, String), Vec<(usize, u64)>> = BTreeMap::new();
    let mut gaps_at: BTreeMap<u64, u64> = BTreeMap::new();
    let mut done = std::collections::BTreeSet::new();
    // Out of order in NTFS's journal: such states, and those that lost
    // something.
    let mut gaps = (0u64, 0u64);
    let own = entries.iter().any(|e| e.flags & HELD != 0);
    assert_eq!(own, cfg!(windows), "a log of the other kind");
    let mut cache = Cache::default();
    let mut n = 0;
    // One past the last entry: what the cache held at the end.
    while n <= entries.len() {
        let e = entries.get(n);
        let durable = e.is_none_or(|e| is_cached_write(e) || is_durable_write(e));
        let run: Vec<(usize, Entry)> = if own {
            if created && durable && std::mem::take(&mut cache.fresh) {
                cache.held.clone()
            } else {
                Vec::new()
            }
        } else {
            let run = entries[n..].iter().take_while(|e| is_cached_write(e));
            run.enumerate().map(|(i, e)| (n + i, e.clone())).collect()
        };
        if created && !run.is_empty() && n == only {
            let mut sets: Vec<Vec<(usize, Entry)>> = subsets(run.len(), cap, seed(n))
                .into_iter()
                .map(|s| s.into_iter().map(|i| (i, run[i].1.clone())).collect())
                .collect();
            if own {
                // Whole too, for what comes next may be durable by itself.
                sets.push(
                    run.iter()
                        .cloned()
                        .enumerate()
                        .map(|(i, r)| (i, r.1))
                        .collect(),
                );
                let mut torn = torn(&run, cap / 8, seed(n));
                torn.extend(cuts_short(&log, &run, &mut done));
                tears += torn.len() as u64;
                sets.extend(torn);
            }
            // When each write was taken, and what flushes were answered since
            // the first: a write a flush covers is no longer among them.
            for (i, (m, w)) in run.iter().enumerate() {
                let since = entries[run[0].0..*m].iter();
                let flushes = since.filter(|e| e.flags & HELD == 0 && e.len == 0 && e.flags & FLUSH != 0);
                eprintln!("WRITE {i}: entry {m}, {} bytes at {}, flushes after write 0 and before it: {}", w.len, w.at, flushes.count());
                // The file records in it, by number and the names they hold.
                for from in (0..w.len).step_by(1024) {
                    let mut r = vec![0; 1024];
                    stack::read_at(&log, &mut r, w.data + from);
                    if r[..4] != *b"FILE" {
                        continue;
                    }
                    let number = u32::from_le_bytes([r[44], r[45], r[46], r[47]]);
                    let mut names = vec![String::new()];
                    for c in r[56..].chunks(2) {
                        if c.len() == 2 && c[1] == 0 && c[0].is_ascii_graphic() {
                            names.last_mut().unwrap().push(c[0] as char);
                        } else if !names.last().unwrap().is_empty() {
                            names.push(String::new());
                        }
                    }
                    names.retain(|n| n.len() > 3);
                    eprintln!("  at +{from}: file record {number}, lsn {}, in use {}, {names:?}", u64::from_le_bytes(r[8..16].try_into().unwrap()), r[22] & 1);
                }
            }
            let mut sound_filled = 0;
            for (k, kept) in sets.iter().enumerate() {
                let extra: Vec<&Entry> = kept.iter().map(|k| &k.1).collect();
                let state = State {
                    log: &log,
                    log_path: &log_path,
                    base: &base_path,
                    extra: &extra,
                    fs: &fs,
                    mnt: &mnt,
                    work: &work,
                    name: &format!("subset-{n}-{k}"),
                };
                let gap = own && journal_gap(&log, &run, kept, &cache.beside);
                let mut asked = String::new();
                let checked = stack::with_state(&state, |mnt| {
                    let c = check_state(mnt, &passed)
                        .map_err(|why| format!("{why}\n    there: {}", listing(mnt, 2)));
                    asked = ask(mnt, &work, c.is_err_and_odd(), &passed);
                    // The rest of the volume written to, as anybody may.
                    let sound = asked.contains("chkdsk Some(0)");
                    if gap && c.is_ok() && (!sound || sound_filled < 20) {
                        sound_filled += usize::from(sound);
                        let mut f = std::fs::File::create(mnt.join("fill")).unwrap();
                        let (piece, mut wrote) = (vec![0xEE_u8; 1 << 20], 0_u64);
                        while std::io::Write::write_all(&mut f, &piece).is_ok() {
                            wrote += 1;
                        }
                        let synced = f.sync_all().is_ok();
                        drop(f);
                        let again = check_state(mnt, &passed);
                        let again = again.map_or_else(|w| w.lines().next().unwrap().to_owned(), |()| "holds".to_owned());
                        asked.push_str(&format!("; FILLED {wrote} MiB, synced {synced}: {again}"));
                    }
                    c
                });
                // Of the writes this state lost, whole or in part: how many
                // asked to be durable by themselves, and of those how many
                // had been answered. A flush answered covers none of them:
                // it would have taken them out of the cache.
                let gone = |i: usize| !kept.iter().any(|(k, e)| *k == i && e.len == run[i].1.len);
                let lost = (0..run.len()).filter(|i| gone(*i)).count();
                let fua = (0..run.len()).filter(|i| gone(*i) && run[*i].1.flags & FUA != 0).count();
                let answered = run
                    .iter()
                    .enumerate()
                    .filter(|(i, (_, w))| {
                        gone(*i) && w.flags & FUA != 0
                            && cache.beside.iter().any(|b| (b.1.at, b.1.len, b.1.data) == (w.at, w.len, w.data))
                    })
                    .count();
                eprintln!(
                    "KEPT {:?} LOST {lost} writes, {fua} write-through, {answered} of them answered; ASKED {n}-{k} gap {}: {}: {asked}",
                    kept.iter().map(|(i, e)| if e.len == run[*i].1.len { i.to_string() } else { format!("{i}:{}+{}", e.at - run[*i].1.at, e.len) }).collect::<Vec<_>>().join(" "),
                    own && journal_gap(&log, &run, kept, &cache.beside),
                    checked.as_ref().map_or_else(|w| w.lines().next().unwrap().to_owned(), |()| "holds".to_owned())
                );
                let gap = own && journal_gap(&log, &run, kept, &cache.beside);
                gaps.0 += u64::from(gap);
                if gap {
                    *gaps_at.entry(now - from).or_default() += 1;
                }
                states += 1;
                let Err(mut why) = checked else {
                    continue;
                };
                let mut excused = gap && given_up(&why);
                if gap && !excused && why.contains("corruption") {
                    let all: Vec<&Entry> = run.iter().map(|r| &r.1).collect();
                    let whole = State {
                        extra: &all,
                        ..state
                    };
                    let none = State {
                        extra: &[],
                        ..state
                    };
                    let (only, said) = zeroed(&state, &whole, &none, &entries[..n]);
                    excused = only;
                    why = format!("{why}\n    compared: {said}");
                }
                gaps.1 += u64::from(excused);
                let same = kinds.entry((excused, kind(&why))).or_default();
                same.push((n, now - from));
                // The first of a kind in full, the others counted.
                if same.len() > 1 {
                    continue;
                }
                let which: Vec<String> = kept
                    .iter()
                    .map(|(i, e)| {
                        let of = &run[*i].1;
                        if e.len == of.len {
                            i.to_string()
                        } else {
                            format!("{i} (bytes {}+{})", e.at - of.at, e.len)
                        }
                    })
                    .collect();
                let held: Vec<String> = run.iter().map(|e| describe(&log, &e.1)).collect();
                eprintln!(
                    "crash before entry {n} keeping writes {which:?} of the {} cached: {why}\n    \
                     writes: {}\n    the last acknowledged: {:?}\n    \
                     flushes before it that left a write in the cache: {}\n    {}",
                    run.len(),
                    held.join("\n            "),
                    passed.last(),
                    cache.left,
                    match (gap, excused) {
                        (_, true) =>
                            "NTFS's journal, a later page of it kept and an earlier one lost",
                        (true, _) => "NTFS'S JOURNAL HAS A GAP, BUT THAT DOES NOT EXPLAIN IT",
                        _ => "NOT THE JOURNAL",
                    }
                );
            }
            runs += 1;
            largest = largest.max(run.len());
        }
        if !own && !run.is_empty() {
            run.iter().for_each(|w| apply(&log, &base, &w.1));
            n += run.len();
            continue;
        }
        if let Some(e) = e {
            apply(&log, &base, e);
            cache.pass(n, e);
            if let Some((m, a)) = e.mark.as_deref().and_then(|m| acks.get_key_value(m)) {
                now = times[m.as_str()];
                if !created && starts_checking(a) {
                    (created, from) = (true, now);
                }
                passed.push(a);
            }
        }
        n += 1;
    }
    std::fs::remove_file(&base_path).unwrap();
    if gaps.0 > 0 {
        eprintln!(
            "{} of these states keep a page of NTFS's journal and lose an earlier one: {} lost something",
            gaps.0, gaps.1
        );
        eprintln!("such states by when (ms after the first state): {gaps_at:?}");
    }
    eprintln!("{}", finished());
    eprintln!(
        "{states} subset states checked over {runs} runs of cached writes (largest {largest}, at most {cap} subsets each), {tears} of them with a torn write"
    );
    for ((excused, kind), at) in &kinds {
        let why = if *excused { "" } else { "NOT EXPLAINED, " };
        eprintln!(
            "  {why}{} states, before entries (ms after the first state) {at:?}: {kind}",
            at.len()
        );
    }
    assert!(
        kinds.keys().all(|(excused, _)| *excused),
        "states that lost something"
    );
    assert!(created, "the log has no mark for the store's creation");
    assert_eq!(
        passed.len(),
        acks.len(),
        "acknowledgements missing from the log"
    );
    assert!(states > 0, "no run of cached writes was enumerated");
}

/// The cache read back from a log, what a flush leaves in it and what a
/// durable write goes over; a write torn; and when NTFS's journal has a gap.
#[test]
fn test_the_cache_the_tears_and_the_journals_gap() {
    let path = std::env::temp_dir().join(format!("sio-crash-cache-{}", std::process::id()));
    // Pages of data: two of the journal, one other, one of the journal.
    let mut data = Vec::new();
    for first in [*b"RCRD", *b"RCRD", *b"FILE", *b"RCRD"] {
        data.extend(first);
        data.resize(data.len().next_multiple_of(PAGE as usize), 0);
    }
    std::fs::write(&path, &data).unwrap();
    let log = std::fs::File::open(&path).unwrap();
    let e = |flags, at: u64, pages: u64, from: u64| Entry {
        flags,
        at: at * PAGE,
        len: pages * PAGE,
        data: from * PAGE,
        mark: None,
    };
    let mut c = Cache::default();
    c.pass(0, &e(HELD, 10, 3, 0));
    c.pass(1, &e(HELD, 20, 1, 3));
    // Over the middle page of the first; and one more, older than its answer.
    c.pass(2, &e(HELD | FUA, 11, 1, 1));
    c.pass(3, &e(HELD, 11, 1, 2));
    c.pass(4, &e(FUA, 11, 1, 1));
    let held = |c: &Cache| -> Vec<(usize, u64, u64, u64)> {
        let of = |(n, e): &(usize, Entry)| (*n, e.at / PAGE, e.len / PAGE, e.data / PAGE);
        c.held.iter().map(of).collect()
    };
    let of_all = [(0, 10, 1, 0), (0, 12, 1, 2), (1, 20, 1, 3), (3, 11, 1, 2)];
    assert_eq!(held(&c), of_all);
    assert_eq!((c.beside.len(), c.beside[0].0), (1, 2));
    // The durable page came after page 10, which is missing in "none".
    assert!(journal_gap(&log, &c.held, &[], &c.beside));
    let all: Vec<_> = c
        .held
        .iter()
        .enumerate()
        .map(|(i, h)| (i, h.1.clone()))
        .collect();
    assert!(!journal_gap(&log, &c.held, &all, &c.beside));
    // Page 20 kept, page 10 not; and the other way round, the end missing.
    assert!(journal_gap(&log, &c.held, &all[2..3], &[]));
    assert!(!journal_gap(&log, &c.held, &all[..2], &[]));
    // Written again later: nothing is missing.
    let again = [(0, e(HELD, 10, 1, 0)), (1, e(HELD, 10, 1, 3))];
    assert!(!journal_gap(&log, &again, &[(1, again[1].1.clone())], &[]));
    // A flush that covers the first two.
    c.pass(5, &e(0, 10, 1, 0));
    c.pass(6, &e(0, 12, 1, 2));
    assert!(std::mem::take(&mut c.fresh), "since the last check");
    c.pass(7, &e(FLUSH | LEFT, 0, 0, 0));
    assert!(c.fresh && c.beside.len() == 1 && c.left == 1);
    assert_eq!(held(&c), of_all[2..]);

    let run = [
        (7, e(HELD, 10, 1, 0)),
        (8, e(HELD, 30, 3, 0)),
        (9, e(HELD, 40, 1, 3)),
    ];
    let torn = torn(&run, 32, 5);
    assert_eq!(torn.len(), 32);
    let mut cuts = std::collections::BTreeSet::new();
    for t in &torn {
        assert_eq!((t[0].0, &t[0].1), (0, &run[0].1), "whole before it");
        let (i, part) = &t[1];
        assert!(*i == 1 && part.len < run[1].1.len && part.at - part.data == 30 * PAGE);
        assert!(t.len() == 2 || t[2] == (2, run[2].1.clone()));
        cuts.insert((part.at / PAGE, part.len / PAGE, t.len()));
    }
    assert_eq!(
        cuts.len(),
        8,
        "first or last pages, with and without the rest"
    );
    // The journal's write of three pages, cut after its first and its second,
    // once: no page of it is kept past one that is lost.
    let mut done = std::collections::BTreeSet::new();
    let short = cuts_short(&log, &run, &mut done);
    let lens: Vec<u64> = short.iter().map(|c| c[1].1.len / PAGE).collect();
    assert_eq!(lens, [1, 2]);
    for c in &short {
        assert!(c.len() == 2 && c[0].1 == run[0].1 && !journal_gap(&log, &run, c, &[]));
    }
    assert!(cuts_short(&log, &run, &mut done).is_empty());
    // A piece from the middle of the journal's pages: page 31 is missing.
    let last = [
        (0, run[0].1.clone()),
        (1, piece(&run[1].1, 2 * PAGE, PAGE)),
        (2, run[2].1.clone()),
    ];
    assert!(journal_gap(&log, &run, &last, &[]));

    assert_eq!(
        (how(b"ab\0\0", b"abcd"), how(b"abx\0", b"abcd")),
        ("lost", "altered")
    );
    assert_eq!(
        (how(b"", b"abcd"), how(b"abcd", b"ab")),
        ("lost", "altered")
    );
    drop(log);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn test_subsets_are_proper_distinct_and_bounded() {
    assert!(subsets(1, 16, 1).is_empty());
    // Exhaustive when they fit: 2^3 - 2, neither none nor all.
    assert_eq!(subsets(3, 16, 1).len(), 6);
    assert_eq!(subsets(7, 126, 1).len(), 126);
    for (k, cap) in [(5usize, 16usize), (7, 16), (40, 64), (200, 64)] {
        for seed in [0u64, 1, 99] {
            let s = subsets(k, cap, seed);
            assert_eq!(s.len(), cap, "k {k} cap {cap}");
            let distinct: std::collections::BTreeSet<_> = s.iter().collect();
            assert_eq!(distinct.len(), s.len(), "k {k}: duplicates");
            assert!(s.iter().all(|x| !x.is_empty() && x.len() < k));
            assert!(s.iter().all(|x| x.windows(2).all(|w| w[0] < w[1])));
        }
    }
    // Each write alone and all but each one come first.
    let s = subsets(10, 64, 3);
    assert_eq!((&s[0], s[1].len()), (&vec![0], 9));
}

// ----- without a crash: the workload passes its own checks ------------------------

/// The final state, with no crash, satisfies every acknowledgement: the
/// workload and the checker agree (the CI job then applies the checker to
/// every crash state).
#[test]
fn test_the_workload_passes_its_own_checks_without_a_crash() {
    let base = std::env::var_os("HOME")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(format!(".store-io-crash-dry-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let acks_path = base.join("acks");
    workload(&base.join("store"), &acks_path, None);
    let acks = parse_acks(&std::fs::read_to_string(&acks_path).unwrap());
    // In the order they were noted (mark names are `a0`, `a1`, ...).
    let mut ordered: Vec<(u64, &Ack)> = acks
        .iter()
        .map(|(m, a)| (m[1..].parse().unwrap(), a))
        .collect();
    ordered.sort_by_key(|(n, _)| *n);
    let passed: Vec<&Ack> = ordered.into_iter().map(|(_, a)| a).collect();
    let checked = check_state(&base, &passed);
    let _cleanup = std::fs::remove_dir_all(&base);
    checked.unwrap();
}

/// The second workload's final state satisfies its acknowledgements, and
/// its checker sees each kind of loss it is there to see.
#[test]
fn test_the_files_workload_passes_and_its_checker_sees_losses() {
    let base = std::env::var_os("HOME")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(format!(".store-io-crash-files-{}", std::process::id()));
    let root = base.join("root");
    std::fs::create_dir_all(&root).unwrap();
    let acks_path = base.join("acks");
    files_workload(&root, &acks_path, None);
    let acks = parse_acks(&std::fs::read_to_string(&acks_path).unwrap());
    let mut ordered: Vec<(u64, &Ack)> = acks
        .iter()
        .map(|(m, a)| (m[1..].parse().unwrap(), a))
        .collect();
    ordered.sort_by_key(|(n, _)| *n);
    let passed: Vec<&Ack> = ordered.into_iter().map(|(_, a)| a).collect();
    assert!(starts_checking(passed[0]));
    check_state(&root, &passed).unwrap();

    // Only names and lengths that went back are told as such.
    let found = |what: &str, wants: &str, lost: bool| {
        let why = check_state(&root, &passed).expect_err(what);
        assert!(why.contains(wants), "{what}: {why}");
        assert_eq!(given_up(&why), lost, "{what}: {why}");
    };
    let fails = |what: &str, wants: &str| found(what, wants, true);
    let container = |d: &str| root.join(d).join(store_io::CONTAINER);
    // An acknowledged replace undone, a removed file back, one missing.
    let one = root.join("dir/one");
    std::fs::write(&one, file_bytes("one", 2)).unwrap();
    fails("an older version", "file one");
    std::fs::remove_file(&one).unwrap();
    fails("a file gone", "file one");
    std::fs::write(&one, file_bytes("one", 3)).unwrap();
    let mut bytes = file_bytes("one", 3);
    let half = bytes.len() / 2;
    bytes[half..].fill(0);
    std::fs::write(&one, &bytes).unwrap();
    fails("a file that ends in zeros", "file one");
    std::fs::write(&one, &bytes[..half]).unwrap();
    fails("a file cut short", "file one");
    bytes[half - 1] ^= 1;
    std::fs::write(&one, &bytes).unwrap();
    found("a file altered", "file one", false);
    std::fs::write(&one, file_bytes("one", 3)).unwrap();
    std::fs::write(root.join("dir/four"), file_bytes("four", 3)).unwrap();
    fails("a removed file back", "file four");
    std::fs::remove_file(root.join("dir/four")).unwrap();
    check_state(&root, &passed).unwrap();
    // A copy's name lost, its stamp lost, another store in its place whose
    // contents are the same.
    let aside = base.join("aside");
    let stamp = root.join("copied").join(STAMP);
    std::fs::rename(&stamp, &aside).unwrap();
    fails("a stamp gone", "store copied has no");
    std::fs::rename(&aside, &stamp).unwrap();
    std::fs::rename(container("copied"), &aside).unwrap();
    fails("a copy gone", "store copied");
    std::fs::copy(container("imported"), container("copied")).unwrap();
    fails("another store", "store copied is");
    std::fs::remove_file(container("copied")).unwrap();
    std::fs::rename(&aside, container("copied")).unwrap();
    std::fs::rename(container("a"), &aside).unwrap();
    std::fs::copy(container("imported"), container("a")).unwrap();
    fails("a swap undone", "store a");
    std::fs::remove_file(container("a")).unwrap();
    std::fs::rename(&aside, container("a")).unwrap();
    check_state(&root, &passed).unwrap();
    // Cut between the steps of a rename, as NTFS makes it: nothing is lost.
    #[cfg(windows)]
    {
        let other = |name: &str| root.join("dir").join(name);
        std::fs::rename(&one, other("one.newa03d")).unwrap();
        fails("somebody's file with a like name", "file one");
        std::fs::rename(other("one.newa03d"), other("one.newa03c")).unwrap();
        let before = FINISHED[0].load(Ordering::Relaxed);
        check_state(&root, &passed).unwrap();
        assert!(one.exists() && FINISHED[0].load(Ordering::Relaxed) > before);
    }
    // A container cut short, its beginning zeros, its pages' first byte
    // changed and then gone.
    let whole = std::fs::read(container("a")).unwrap();
    let page = store_bytes("pages");
    let page = whole.windows(64).position(|w| w == &page[..64]).unwrap();
    std::fs::write(container("a"), &whole[..page]).unwrap();
    fails("a container cut short", "store a");
    std::fs::write(container("a"), vec![0; whole.len()]).unwrap();
    fails("a container of zeros", "store a");
    let mut bytes = whole.clone();
    bytes[page] ^= 1;
    std::fs::write(container("a"), &bytes).unwrap();
    found("a container altered", "store a", false);
    std::fs::write(container("a"), &whole).unwrap();
    check_state(&root, &passed).unwrap();
    // An export's record gone, its data cut short, then changed.
    let info = root.join("exported").join(store_io::REGIONS_INFO);
    std::fs::rename(&info, &aside).unwrap();
    fails("an export's record gone", "export exported");
    std::fs::rename(&aside, &info).unwrap();
    let data = root.join("exported/region-00000.data");
    let mut bytes = std::fs::read(&data).unwrap();
    std::fs::write(&data, &bytes[..5000]).unwrap();
    fails("an export cut short", "export exported");
    bytes[100] ^= 1;
    std::fs::write(&data, bytes).unwrap();
    found("an export altered", "export exported", false);
    std::fs::remove_dir_all(&base).unwrap();
}

/// While a change is under way, what was there and what it makes are both
/// right, and nothing else is.
#[test]
fn test_the_swaps_pass_and_what_is_left_is_told_apart() {
    let root = std::env::temp_dir().join(format!("sio-crash-swaps-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let marks = root.join("acks");
    swaps_workload(&root, &marks, None);
    let acks = parse_acks(&std::fs::read_to_string(&marks).unwrap());
    let passed: Vec<&Ack> = (0..acks.len()).map(|n| &acks[&format!("a{n}")]).collect();
    assert_eq!(passed.len(), 9);
    check_state(&root, &passed).unwrap();
    let store = |dir: &str| root.join(dir).join(store_io::CONTAINER);
    let says = |what: &str| {
        let why = check_state(&root, &passed).unwrap_err();
        assert_eq!(why, format!("{LOST}{what}"));
    };
    std::fs::rename(store("plain-3"), store("plain-3-next")).unwrap();
    says("plain: the place gone, the copy whole");
    std::fs::rename(store("plain-3-next"), store("plain-3")).unwrap();
    std::fs::remove_file(store("kept-5")).unwrap();
    says("kept: the place gone, the old one kept whole");
    std::fs::rename(root.join("kept-5").join(BEFORE), store("kept-5")).unwrap();
    says("kept: the old store in place, the old one not kept");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn test_a_change_under_way_leaves_the_old_or_the_new() {
    let root = std::env::temp_dir().join(format!("store-io-crash-try-{}", std::process::id()));
    std::fs::create_dir_all(root.join("dir")).unwrap();
    let file = |version, acked| Made::File {
        name: "one".to_owned(),
        version,
        acked,
    };
    let one = root.join("dir/one");
    let holds = |marks: &[Made], version: Option<u64>| {
        match version {
            Some(v) => std::fs::write(&one, file_bytes("one", v)).unwrap(),
            None => std::fs::remove_file(&one).unwrap(),
        }
        check_files(&root, &marks.iter().collect::<Vec<_>>()).is_ok()
    };
    // The first replace: absent, or version 1.
    let first = [file(Some(1), false)];
    assert!(holds(&first, Some(1)) && holds(&first, None));
    assert!(!holds(&first, Some(2)));
    // The second: 1 or 2. Acknowledged: 2 alone.
    let mut marks = vec![
        file(Some(1), false),
        file(Some(1), true),
        file(Some(2), false),
    ];
    assert!(holds(&marks, Some(1)) && holds(&marks, Some(2)));
    assert!(!holds(&marks, Some(3)) && !holds(&marks, None));
    marks.push(file(Some(2), true));
    assert!(!holds(&marks, Some(1)) && holds(&marks, Some(2)));
    // A remove: 2 or absent, then absent.
    marks.push(file(None, false));
    assert!(holds(&marks, Some(2)) && holds(&marks, None));
    assert!(!holds(&marks, Some(1)));
    marks.push(file(None, true));
    assert!(!holds(&marks, Some(2)) && holds(&marks, None));

    // A swap: either store, whole, and no third.
    let volumes = ["old", "new", "third"].map(|n| make_source(&root.join(n)));
    let store = |volume: &str, acked| Made::Store {
        name: "a".to_owned(),
        is: Place::Whole(Some(volume.to_owned()), 0),
        acked,
    };
    std::fs::create_dir(root.join("a")).unwrap();
    let at_a = root.join("a").join(store_io::CONTAINER);
    let holds = |marks: &[Made], from: &str| {
        std::fs::copy(root.join(from).join(store_io::CONTAINER), &at_a).unwrap();
        let ok = check_files(&root, &marks.iter().collect::<Vec<_>>()).is_ok();
        std::fs::remove_file(&at_a).unwrap();
        ok
    };
    let mut marks = vec![store(&volumes[0], true), store(&volumes[1], false)];
    assert!(holds(&marks, "old") && holds(&marks, "new") && !holds(&marks, "third"));
    assert!(check_files(&root, &marks.iter().collect::<Vec<_>>()).is_err());
    marks.push(store(&volumes[1], true));
    assert!(!holds(&marks, "old") && holds(&marks, "new"));

    // A pair over two stores: its index record never without its value.
    // What the check says of stores holding the first records only.
    let holding = |values: u64, index: u64, marks: &[(u64, Got)]| {
        for (name, n, of) in [
            ("values", values, value_record as fn(u64) -> Vec<u8>),
            ("index", index, index_record),
        ] {
            let store = make_log(&root.join(name));
            let log = store.append_region("log").unwrap();
            for i in 0..n {
                log.append_durable(&of(i)).unwrap();
            }
        }
        let marks: Vec<Made> = marks
            .iter()
            .map(|&(i, got)| Made::Pair { i, got })
            .collect();
        let said = check_files(&root, &marks.iter().collect::<Vec<_>>());
        for name in ["values", "index"] {
            std::fs::remove_dir_all(root.join(name)).unwrap();
        }
        said
    };
    assert!(dependent(0) && !dependent(1));
    let under_way = [(0, Got::Nothing)];
    for (values, index) in [(0, 0), (1, 0), (1, 1)] {
        holding(values, index, &under_way).unwrap();
    }
    let why = holding(0, 1, &under_way).unwrap_err();
    assert!(why.contains("names a value that is lost"), "{why}");
    holding(1, 0, &[(0, Got::Value)]).unwrap();
    let why = holding(0, 0, &[(0, Got::Value)]).unwrap_err();
    assert!(why.contains("pair 0 acknowledged (Value)"), "{why}");
    holding(1, 1, &[(0, Got::Both)]).unwrap();
    let why = holding(1, 0, &[(0, Got::Both)]).unwrap_err();
    assert!(why.contains("pair 0 acknowledged"), "{why}");
    // The second pair's records depend on nothing until acknowledged.
    holding(1, 2, &[(0, Got::Both), (1, Got::Nothing)]).unwrap();
    let why = holding(1, 2, &[(0, Got::Both), (1, Got::Both)]).unwrap_err();
    assert!(why.contains("pair 1 acknowledged"), "{why}");

    // An export under way: absent, empty or unfinished.
    let export = |acked| Made::Export {
        name: "e".to_owned(),
        acked,
    };
    assert!(check_files(&root, &[&export(false)]).is_ok());
    std::fs::create_dir(root.join("e")).unwrap();
    std::fs::write(root.join("e").join(store_io::REGIONS_INFO), b"").unwrap();
    assert!(check_files(&root, &[&export(false)]).is_ok());
    assert!(check_files(&root, &[&export(true)]).is_err());
    std::fs::remove_dir_all(&root).unwrap();
}

// ----- flush sharing per stack (R5.14, exit criterion 3) -------------------------

// Whether a barrier through one file F also makes another file G's unsynced
// writes durable, on this kernel and file system. store-io never relies on
// it (it shares no flush across files); the outcomes are the stack's, so they
// are recorded, never asserted. `flush_probe_write` runs the probe on the
// job's log-writes device, marking the log after each barrier;
// `flush_probe_replay` rebuilds the device at each mark and prints what G
// held there. Both fail only when the probe cannot run: a mark missing, a
// state that does not mount, or a write synced on its own file (G's
// starting data, F's barrier write, every file at the end) not found at the
// mark after its sync (the controls). G's writes are buffered: the probe
// asks whether the file system writes another file's dirty pages back with
// F's barrier.

/// Each probe file's data: sixteen 4 KiB blocks.
const PROBE_LEN: usize = 64 * 1024;
const PROBE_BLOCK: usize = 4096;
/// What a probe file held before the probe, synced; what the probe writes.
const OLD: u8 = 0xA1;
const NEW: u8 = 0xB2;

/// The barriers made through F, one round each: the form a store's own
/// barrier takes (F's allocated blocks overwritten, then `fdatasync`), and
/// one that extends F (its size changes, so the file system also commits
/// its journal).
const ROUNDS: [(&str, &str, bool); 2] = [
    ("overwrite", "F overwritten in place, `fdatasync`", false),
    ("extend", "F extended, `fdatasync`", true),
];

/// A probe file, by what the probe does to it without a sync of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// (1) G's synced blocks overwritten in place.
    InPlace,
    /// (1) G extended past its synced length.
    Extended,
    /// (2) G newly created, with its data.
    Created,
}

impl Probe {
    const ALL: [Probe; 3] = [Probe::InPlace, Probe::Extended, Probe::Created];

    fn file(self, round: &str) -> String {
        let what = match self {
            Probe::InPlace => "g-in-place",
            Probe::Extended => "g-extended",
            Probe::Created => "g-created",
        };
        format!("{round}-{what}")
    }

    fn label(self) -> &'static str {
        match self {
            Probe::InPlace => "(1) G overwritten in place",
            Probe::Extended => "(1) G extended",
            Probe::Created => "(2) G created",
        }
    }

    /// The mark after whose barrier this probe file is read.
    fn stage(self) -> &'static str {
        match self {
            Probe::InPlace | Probe::Extended => "1",
            Probe::Created => "2",
        }
    }
}

fn mark_log(dm: Option<&str>, mark: &str) {
    if let Some(dm) = dm {
        stack::mark(dm, mark);
    }
}

/// Syncs a file through a handle of its own.
fn sync_file(path: &Path) {
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.sync_all().unwrap();
}

/// Writes `len` bytes of `byte` at `at`, with no sync.
fn write_unsynced(path: &Path, byte: u8, at: u64, len: usize, create: bool) {
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(create)
        .open(path)
        .unwrap();
    stack::write_at(&f, &vec![byte; len], at);
}

/// A barrier through F, as one of [`ROUNDS`] makes it.
fn barrier(f: &std::fs::File, extend: bool, end: &mut u64, n: u8) {
    if extend {
        stack::write_at(f, &[n; PROBE_BLOCK], *end);
        *end += PROBE_BLOCK as u64;
    } else {
        stack::write_at(f, &[n; PROBE_BLOCK], 0);
    }
    f.sync_data().unwrap();
}

/// The probe, in `dir`, marking the log `dm` (if any). Per round: G's
/// starting data synced (mark `pf-<round>-setup`); probe (1)'s writes, a
/// barrier through F (mark `pf-<round>-1`); probe (2)'s file created and
/// written, a barrier through F (mark `pf-<round>-2`). Last, every file
/// synced on its own (mark `pf-end`).
fn probe_write(dir: &Path, dm: Option<&str>) {
    let f_path = dir.join("f");
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&f_path)
        .unwrap();
    stack::write_at(&f, &vec![OLD; PROBE_LEN], 0);
    f.sync_all().unwrap();
    let mut end = PROBE_LEN as u64;
    let mut n = 0u8;
    for (round, _, extend) in ROUNDS {
        for p in [Probe::InPlace, Probe::Extended] {
            let path = dir.join(p.file(round));
            write_unsynced(&path, OLD, 0, PROBE_LEN, true);
            sync_file(&path);
        }
        stack::sync_dir(dir);
        mark_log(dm, &format!("pf-{round}-setup"));
        write_unsynced(
            &dir.join(Probe::InPlace.file(round)),
            NEW,
            0,
            PROBE_LEN,
            false,
        );
        write_unsynced(
            &dir.join(Probe::Extended.file(round)),
            NEW,
            PROBE_LEN as u64,
            PROBE_LEN,
            false,
        );
        n += 1;
        barrier(&f, extend, &mut end, n);
        mark_log(dm, &format!("pf-{round}-1"));
        write_unsynced(
            &dir.join(Probe::Created.file(round)),
            NEW,
            0,
            PROBE_LEN,
            true,
        );
        n += 1;
        barrier(&f, extend, &mut end, n);
        mark_log(dm, &format!("pf-{round}-2"));
    }
    for (round, _, _) in ROUNDS {
        for p in Probe::ALL {
            sync_file(&dir.join(p.file(round)));
        }
    }
    stack::sync_dir(dir);
    mark_log(dm, "pf-end");
}

/// What `data` (the new part of a probe file) holds, against the probe's
/// `PROBE_LEN` bytes of [`NEW`]: all of it, zeroes (`zero` names that), or
/// some of its blocks.
fn new_part(data: &[u8], zero: &str) -> String {
    if data.len() == PROBE_LEN && data.iter().all(|&b| b == NEW) {
        return "present".to_owned();
    }
    if data.len() == PROBE_LEN && data.iter().all(|&b| b == 0) {
        return zero.to_owned();
    }
    let new = data
        .chunks(PROBE_BLOCK)
        .filter(|c| c.len() == PROBE_BLOCK && c.iter().all(|&b| b == NEW))
        .count();
    format!(
        "partial: {} bytes, {new} of {} blocks",
        data.len(),
        PROBE_LEN / PROBE_BLOCK
    )
}

/// What probe file `p` held at a crash state (`None`: no such name), in
/// the words of the published table.
fn probe_outcome(p: Probe, data: Option<&[u8]>) -> String {
    let Some(d) = data else {
        return match p {
            Probe::Created => "absent: no name".to_owned(),
            Probe::InPlace | Probe::Extended => "unexpected: no file".to_owned(),
        };
    };
    match p {
        Probe::InPlace => {
            if d.len() != PROBE_LEN {
                return format!("unexpected: {} bytes", d.len());
            }
            if d.iter().all(|&b| b == OLD) {
                return "absent".to_owned();
            }
            new_part(d, "unexpected: zeroes")
        }
        Probe::Extended => {
            if d.len() < PROBE_LEN || d[..PROBE_LEN].iter().any(|&b| b != OLD) {
                return format!("unexpected: {} bytes, synced part changed", d.len());
            }
            if d.len() == PROBE_LEN {
                return "absent".to_owned();
            }
            new_part(&d[PROBE_LEN..], "length only, data zero")
        }
        Probe::Created => {
            if d.is_empty() {
                return "name only, empty".to_owned();
            }
            new_part(d, "name and length, data zero")
        }
    }
}

/// The barrier made before mark `pf-<round>-<stage>` (round `r` of
/// [`ROUNDS`], stage 1 or 2): the byte it wrote into F and where, as
/// [`probe_write`] makes it.
fn barrier_made(r: usize, stage: u8) -> (u8, u64) {
    let n = (r as u8) * 2 + stage;
    let mut at = PROBE_LEN as u64;
    for (k, (_, _, extend)) in ROUNDS.iter().enumerate() {
        for s in 1..=2u8 {
            if (k, s) == (r, stage) {
                return (n, if *extend { at } else { 0 });
            }
            if *extend {
                at += PROBE_BLOCK as u64;
            }
        }
    }
    panic!("no barrier {stage} in round {r}")
}

/// Reads a probe file at a mounted state: `None` if the name is absent.
fn read_probe(path: &Path) -> Option<Vec<u8>> {
    match std::fs::read(path) {
        Ok(d) => Some(d),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => panic!("{}: {e}", path.display()),
    }
}

#[test]
#[ignore = "run by the crash-replay CI job"]
fn flush_probe_write() {
    let dir = env_path("STORE_IO_FLUSH_DIR");
    let dm = std::env::var("STORE_IO_FLUSH_DM").ok();
    probe_write(&dir, dm.as_deref());
}

#[test]
#[ignore = "run by the crash-replay CI job"]
fn flush_probe_replay() {
    let log_path = env_path("STORE_IO_FLUSH_LOG");
    let log = std::fs::File::open(&log_path).unwrap();
    let size: u64 = std::env::var("STORE_IO_FLUSH_SIZE")
        .unwrap()
        .parse()
        .unwrap();
    let mnt = env_path("STORE_IO_FLUSH_MNT");
    let work = env_path("STORE_IO_FLUSH_WORK");
    let fs = std::env::var("STORE_IO_FLUSH_FS").unwrap_or_default();
    let system = stack::system();
    let entries = read_log(&log);
    let base_path = work.join("probe-base.img");
    let base = std::fs::File::create(&base_path).unwrap();
    base.set_len(size).unwrap();
    let mut seen: Vec<String> = Vec::new();
    let mut rows: BTreeMap<(usize, usize), String> = BTreeMap::new();
    for e in &entries {
        apply(&log, &base, e);
        let Some(mark) = e.mark.as_deref().filter(|m| m.starts_with("pf-")) else {
            continue;
        };
        // The device as it stood at the mark, mounted as after a crash.
        let mut held: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
        let state = State {
            log: &log,
            log_path: &log_path,
            base: &base_path,
            extra: &[],
            fs: &fs,
            mnt: &mnt,
            work: &work,
            name: "probe-state",
        };
        stack::with_state(&state, |mnt| {
            held.insert("f".to_owned(), read_probe(&mnt.join("f")));
            for (round, _, _) in ROUNDS {
                for p in Probe::ALL {
                    let name = p.file(round);
                    let data = read_probe(&mnt.join(&name));
                    held.insert(name, data);
                }
            }
            Ok(())
        })
        .unwrap();
        for (r, (round, _, _)) in ROUNDS.iter().enumerate() {
            for stage in [1u8, 2] {
                if mark == format!("pf-{round}-{stage}") {
                    // Control: the barrier through F itself is durable at
                    // its mark, so an absent G is the stack's answer, not
                    // a barrier the log never saw.
                    let (n, at) = barrier_made(r, stage);
                    let f = held["f"].as_deref().unwrap_or_default();
                    let at = at as usize;
                    assert!(
                        f.get(at..at + PROBE_BLOCK)
                            .is_some_and(|b| b.iter().all(|&x| x == n)),
                        "F's barrier write {n} at {at} not found at {mark}"
                    );
                }
            }
            for (k, p) in Probe::ALL.iter().enumerate() {
                let data = held[&p.file(round)].as_deref();
                let outcome = probe_outcome(*p, data);
                if mark == format!("pf-{round}-setup") && *p != Probe::Created {
                    // Control: G's starting data was synced on its own.
                    assert_eq!(
                        outcome, "absent",
                        "{round} {p:?}: synced starting data not found at {mark}"
                    );
                }
                if mark == format!("pf-{round}-{}", p.stage()) {
                    rows.insert((r, k), outcome.clone());
                }
                if mark == "pf-end" {
                    // Control: every probe write, synced on its own file, is
                    // found once its sync returned.
                    assert_eq!(
                        outcome, "present",
                        "{round} {p:?}: a write synced on its own file not found at {mark}"
                    );
                }
            }
        }
        seen.push(mark.to_owned());
    }
    std::fs::remove_file(&base_path).unwrap();
    let mut expected: Vec<String> = Vec::new();
    for (round, _, _) in ROUNDS {
        for stage in ["setup", "1", "2"] {
            expected.push(format!("pf-{round}-{stage}"));
        }
    }
    expected.push("pf-end".to_owned());
    assert_eq!(seen, expected, "the probe's marks, in order");
    // The table (stable: one row per barrier and probe, in this order).
    eprintln!("### Flush sharing on {fs}, {system}");
    eprintln!("| F's barrier | Probe (G without a sync of its own) | G at the barrier's mark |");
    eprintln!("|---|---|---|");
    for (r, (_, barrier, _)) in ROUNDS.iter().enumerate() {
        for (k, p) in Probe::ALL.iter().enumerate() {
            eprintln!("| {barrier} | {} | {} |", p.label(), rows[&(r, k)]);
        }
    }
    eprintln!("(recorded, not asserted: the outcomes are this stack's)");
}

/// Without a crash, the probe's own final state passes its controls (F
/// holds the last barrier's write where [`barrier_made`] says), and every
/// outcome the table can print reads as intended.
#[test]
fn test_the_flush_probe_passes_its_controls_without_a_crash() {
    let dir = std::env::var_os("HOME")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(format!(".store-io-flush-dry-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    probe_write(&dir, None);
    let mut outcomes = Vec::new();
    for (round, _, _) in ROUNDS {
        for p in Probe::ALL {
            let data = read_probe(&dir.join(p.file(round)));
            outcomes.push(probe_outcome(p, data.as_deref()));
        }
    }
    let f = std::fs::read(dir.join("f")).unwrap();
    let _cleanup = std::fs::remove_dir_all(&dir);
    assert!(outcomes.iter().all(|o| o == "present"), "{outcomes:?}");
    let (n, at) = barrier_made(ROUNDS.len() - 1, 2);
    let at = at as usize;
    assert_eq!(
        f.len(),
        at + PROBE_BLOCK,
        "F extended by each extending barrier"
    );
    assert!(f[at..].iter().all(|&b| b == n));
    // The in-place round's barriers wrote block 0: its last one, 2.
    assert_eq!(barrier_made(0, 2), (2, 0));
    assert!(f[..PROBE_BLOCK].iter().all(|&b| b == 2));
}

#[test]
fn test_the_flush_probe_names_each_outcome() {
    let old = vec![OLD; PROBE_LEN];
    let new = vec![NEW; PROBE_LEN];
    let zero = vec![0u8; PROBE_LEN];
    let cat = |a: &[u8], b: &[u8]| [a, b].concat();
    let mut half = old.clone();
    half[..PROBE_LEN / 2].fill(NEW);
    let cases: [(Probe, Option<Vec<u8>>, &str); 13] = [
        (Probe::InPlace, Some(new.clone()), "present"),
        (Probe::InPlace, Some(old.clone()), "absent"),
        (
            Probe::InPlace,
            Some(half),
            "partial: 65536 bytes, 8 of 16 blocks",
        ),
        (Probe::InPlace, None, "unexpected: no file"),
        (Probe::Extended, Some(cat(&old, &new)), "present"),
        (Probe::Extended, Some(old.clone()), "absent"),
        (
            Probe::Extended,
            Some(cat(&old, &zero)),
            "length only, data zero",
        ),
        (
            Probe::Extended,
            Some(cat(&old, &new[..PROBE_BLOCK])),
            "partial: 4096 bytes, 1 of 16 blocks",
        ),
        (Probe::Created, Some(new.clone()), "present"),
        (Probe::Created, None, "absent: no name"),
        (Probe::Created, Some(Vec::new()), "name only, empty"),
        (Probe::Created, Some(zero), "name and length, data zero"),
        (
            Probe::Extended,
            Some(cat(&new, &new)),
            "unexpected: 131072 bytes, synced part changed",
        ),
    ];
    for (p, data, want) in cases {
        assert_eq!(probe_outcome(p, data.as_deref()), want, "{p:?}");
    }
}

// ----- the reader, on a log built in memory ---------------------------------------

#[test]
fn test_the_log_reader_reads_writes_discards_and_marks() {
    let ss = 512u64;
    let dir = std::env::temp_dir().join(format!("store-io-crash-unit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("log");
    let mut log = Vec::new();
    let mut sup = vec![0u8; ss as usize];
    sup[0..8].copy_from_slice(&MAGIC.to_le_bytes());
    sup[8..16].copy_from_slice(&1u64.to_le_bytes());
    sup[16..24].copy_from_slice(&4u64.to_le_bytes());
    sup[24..28].copy_from_slice(&(ss as u32).to_le_bytes());
    log.extend_from_slice(&sup);
    let header = |sector: u64, sectors: u64, flags: u64, label: &str| {
        let mut h = vec![0u8; ss as usize];
        h[0..8].copy_from_slice(&sector.to_le_bytes());
        h[8..16].copy_from_slice(&sectors.to_le_bytes());
        h[16..24].copy_from_slice(&flags.to_le_bytes());
        h[24..32].copy_from_slice(&(label.len() as u64).to_le_bytes());
        h[32..32 + label.len()].copy_from_slice(label.as_bytes());
        h
    };
    // A two-sector write at sector 3, a flush, a discard of sector 3, a mark.
    log.extend(header(3, 2, 0, ""));
    log.extend(vec![0xAB; 2 * ss as usize]);
    log.extend(header(0, 0, FLUSH, ""));
    log.extend(header(3, 1, DISCARD, ""));
    log.extend(header(0, 0, MARK, "a7"));
    std::fs::write(&path, &log).unwrap();
    let f = std::fs::File::open(&path).unwrap();
    let entries = read_log(&f);
    assert_eq!(entries.len(), 4);
    assert_eq!((entries[0].at, entries[0].len), (3 * ss, 2 * ss));
    assert_eq!(entries[1].flags, FLUSH);
    assert_eq!(
        (entries[2].at, entries[2].len, entries[2].flags),
        (3 * ss, ss, DISCARD)
    );
    assert_eq!(entries[3].mark.as_deref(), Some("a7"));
    let image_path = dir.join("image");
    let image = std::fs::File::create(&image_path).unwrap();
    image.set_len(8 * ss).unwrap();
    apply(&f, &image, &entries[0]);
    let after_write = std::fs::read(&image_path).unwrap();
    assert!(
        after_write[3 * ss as usize..5 * ss as usize]
            .iter()
            .all(|&b| b == 0xAB)
    );
    assert!(after_write[..3 * ss as usize].iter().all(|&b| b == 0));
    apply(&f, &image, &entries[2]);
    let after_discard = std::fs::read(&image_path).unwrap();
    assert!(
        after_discard[3 * ss as usize..4 * ss as usize]
            .iter()
            .all(|&b| b == 0)
    );
    assert!(
        after_discard[4 * ss as usize..5 * ss as usize]
            .iter()
            .all(|&b| b == 0xAB)
    );
    let _cleanup = std::fs::remove_dir_all(&dir);
}

// ----- what a rename over a file leaves on NTFS ----------------------------

/// Whether a file renamed over is always its old or its new version after a
/// power cut: several ways to rename, while another thread has NTFS write its
/// journal all the time, so that the cut can fall between any two steps the
/// journal holds. Recorded, not asserted.
#[cfg(windows)]
mod renames {
    use super::{Cache, Entry, HELD, State, apply, env_path, journal_gap, read_log, stack};
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    const WRITE_THROUGH: u32 = 0x8000_0000;
    const DELETE: u32 = 0x0001_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const LEN: usize = 9000;

    #[allow(non_snake_case)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileInformationByHandle(
            h: *mut core::ffi::c_void,
            class: i32,
            info: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
        fn ReplaceFileW(
            to: *const u16,
            from: *const u16,
            backup: *const u16,
            flags: u32,
            a: *const core::ffi::c_void,
            b: *const core::ffi::c_void,
        ) -> i32;
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Way {
        /// By handle: the class, its flags, write-through or not.
        Handle(i32, u32, bool),
        Move,
        Replace,
        /// Through a write-through handle to `f.new`, a free name, and
        /// then over `f`: what `Directory::replace` does, with the journal
        /// written after each step.
        TwoNames,
        /// `Directory::replace` itself.
        StoreIo,
    }

    const WAYS: [(&str, Way, bool, usize); 9] = [
        (
            "posix, nothing else running",
            Way::Handle(22, 3, false),
            false,
            12,
        ),
        ("posix (as store-io)", Way::Handle(22, 3, false), true, 40),
        ("posix, write-through", Way::Handle(22, 3, true), false, 12),
        ("legacy", Way::Handle(3, 1, false), true, 40),
        ("legacy, write-through", Way::Handle(3, 1, true), false, 12),
        ("MoveFileEx, write-through", Way::Move, false, 12),
        ("ReplaceFile", Way::Replace, true, 40),
        ("two names, write-through", Way::TwoNames, false, 12),
        ("Directory::replace", Way::StoreIo, true, 40),
    ];

    fn by_handle(f: &std::fs::File, class: i32, flags: u32, to: &Path) -> i32 {
        let name = wide(to);
        let bytes = (name.len() - 1) * 2;
        let mut rec = vec![0u8; 20 + bytes + 2];
        rec[..4].copy_from_slice(&flags.to_le_bytes());
        rec[16..20].copy_from_slice(&(bytes as u32).to_le_bytes());
        for (i, c) in name.iter().enumerate() {
            rec[20 + i * 2..22 + i * 2].copy_from_slice(&c.to_le_bytes());
        }
        // SAFETY: a live handle; the record is laid out as FILE_RENAME_INFO
        // and its length is given.
        unsafe {
            SetFileInformationByHandle(
                f.as_raw_handle(),
                class,
                rec.as_ptr().cast(),
                rec.len() as u32,
            )
        }
    }

    fn open_dir(p: &Path) -> store_io::Directory {
        let trust = store_io::Trust::default().with_override_refusal(true);
        store_io::Directory::open_with(p, store_io::DirectoryOptions::default().with_trust(trust))
            .unwrap()
    }

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain([0]).collect()
    }

    fn write(path: &Path, byte: u8, flags: u32) -> std::fs::File {
        let mut f = std::fs::OpenOptions::new()
            .access_mode(GENERIC_WRITE | DELETE)
            .share_mode(7)
            .custom_flags(flags)
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)
            .unwrap();
        f.write_all(&[byte; LEN]).unwrap();
        f.sync_all().unwrap();
        f
    }

    fn rename(way: Way, temp: &Path, to: &Path, byte: u8) {
        let done = match way {
            Way::Handle(class, flags, through) => {
                let f = write(temp, byte, if through { WRITE_THROUGH } else { 0 });
                by_handle(&f, class, flags, to)
            }
            Way::TwoNames => {
                let f = write(temp, byte, WRITE_THROUGH);
                let ready = to.with_extension("new");
                assert!(by_handle(&f, 22, 2, &ready) != 0, "the free name");
                by_handle(&f, 22, 3, to)
            }
            Way::StoreIo => {
                let d = open_dir(to.parent().unwrap());
                d.replace("f", &[byte; LEN]).unwrap();
                1
            }
            Way::Move => {
                drop(write(temp, byte, 0));
                // SAFETY: both paths end in a zero.
                unsafe { MoveFileExW(wide(temp).as_ptr(), wide(to).as_ptr(), 1 | 8) }
            }
            Way::Replace => {
                drop(write(temp, byte, 0));
                // SAFETY: both paths end in a zero; the rest may be null.
                unsafe {
                    ReplaceFileW(
                        wide(to).as_ptr(),
                        wide(temp).as_ptr(),
                        core::ptr::null(),
                        0,
                        core::ptr::null(),
                        core::ptr::null(),
                    )
                }
            }
        };
        assert!(done != 0, "{way:?}: {}", std::io::Error::last_os_error());
    }

    #[test]
    #[ignore = "run by the NTFS replay job"]
    fn rename_probe_write() {
        let dir = env_path("STORE_IO_FLUSH_DIR");
        let dm = std::env::var("STORE_IO_FLUSH_DM").unwrap();
        for (w, (_, way, busy, rounds)) in WAYS.into_iter().enumerate() {
            let sub = dir.join(format!("w{w}"));
            let noise = dir.join(format!("n{w}"));
            std::fs::create_dir(&sub).unwrap();
            std::fs::create_dir(&noise).unwrap();
            drop(write(&sub.join("f"), 1, 0));
            stack::sync_dir(&sub);
            stack::sync_dir(&dir);
            let over = AtomicBool::new(false);
            std::thread::scope(|s| {
                if busy {
                    s.spawn(|| {
                        // A name made through a write-through handle: the
                        // journal is written at once.
                        for i in 0.. {
                            if over.load(Ordering::Relaxed) {
                                break;
                            }
                            let _made = std::fs::OpenOptions::new()
                                .write(true)
                                .create(true)
                                .custom_flags(WRITE_THROUGH)
                                .open(noise.join(format!("{}", i % 50)));
                            let _gone =
                                std::fs::remove_file(noise.join(format!("{}", (i + 25) % 50)));
                        }
                    });
                }
                for i in 1..=rounds {
                    stack::mark(&dm, &format!("rn-{w}-{i}-try"));
                    rename(way, &sub.join("f.tmp"), &sub.join("f"), i as u8 + 1);
                    stack::sync_dir(&sub);
                    stack::mark(&dm, &format!("rn-{w}-{i}-ok"));
                }
                over.store(true, Ordering::Relaxed);
            });
        }
        stack::mark(&dm, "rn-end");
    }

    /// A file as it is found: `None` for no such name.
    fn version(p: &Path) -> Option<String> {
        let d = match std::fs::read(p) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => return Some(format!("error {e}")),
        };
        whole(&d)
    }

    fn whole(d: &[u8]) -> Option<String> {
        Some(if d.len() == LEN && d.iter().all(|b| *b == d[0]) {
            d[0].to_string()
        } else {
            format!("torn, {} bytes", d.len())
        })
    }

    #[test]
    #[ignore = "run by the NTFS replay job"]
    fn rename_probe_replay() {
        let log_path = env_path("STORE_IO_FLUSH_LOG");
        let log = std::fs::File::open(&log_path).unwrap();
        let size: u64 = std::env::var("STORE_IO_FLUSH_SIZE")
            .unwrap()
            .parse()
            .unwrap();
        let (mnt, work) = (
            env_path("STORE_IO_FLUSH_MNT"),
            env_path("STORE_IO_FLUSH_WORK"),
        );
        let entries = read_log(&log);
        let base_path = work.join("rename-base.img");
        let base = std::fs::File::create(&base_path).unwrap();
        base.set_len(size).unwrap();
        // The way, the round, and whether it is under way.
        let mut now: Option<(usize, u8, bool)> = None;
        let mut cache = Cache::default();
        let mut rows: BTreeMap<(usize, String), u32> = BTreeMap::new();
        let mut marks: Vec<String> = Vec::new();
        for (n, e) in entries.iter().enumerate() {
            apply(&log, &base, e);
            cache.pass(n, e);
            if let Some(m) = e.mark.as_deref() {
                marks.push(m.to_owned());
                if m == "rn-end" {
                    break;
                }
                let p: Vec<&str> = m.split('-').collect();
                if p[0] == "rn" {
                    now = Some((p[1].parse().unwrap(), p[2].parse().unwrap(), p[3] == "try"));
                }
                continue;
            }
            let Some((w, round, true)) = now else {
                continue;
            };
            if e.flags & HELD != 0 || !journal(&log, e) {
                continue;
            }
            let state = State {
                log: &log,
                log_path: &log_path,
                base: &base_path,
                extra: &[],
                fs: "ntfs",
                mnt: &mnt,
                work: &work,
                name: "rename-state",
            };
            let mut found = (None, None);
            stack::with_state(&state, |mnt| {
                let sub = mnt.join(format!("w{w}"));
                found = match WAYS[w].1 {
                    Way::TwoNames => (version(&sub.join("f")), version(&sub.join("f.new"))),
                    Way::StoreIo => {
                        let there = version(&sub.join("f")).map(|_| "there".to_owned());
                        let read = open_dir(&sub).read("f");
                        // The open gave it its name, if it had another.
                        let read = read.ok().filter(|_| sub.join("f").exists());
                        (read.and_then(|b| whole(&b)), there)
                    }
                    _ => (version(&sub.join("f")), version(&sub.join("f.tmp"))),
                };
                Ok(())
            })
            .unwrap();
            let (old, new) = (round.to_string(), (round + 1).to_string());
            let name = |v: &Option<String>| match v {
                None => "gone".to_owned(),
                Some(v) if *v == old => "old".to_owned(),
                Some(v) if *v == new => "new".to_owned(),
                Some(v) => v.clone(),
            };
            // The journal's own order lost by the cache: nothing a way of
            // renaming can help.
            let gap = journal_gap(&log, &cache.held, &[], &cache.beside);
            let row = format!(
                "file {}, temporary {}{}",
                name(&found.0),
                name(&found.1),
                if gap { ", a gap in the journal" } else { "" }
            );
            // The ways that keep the file, whichever name it has.
            let held = |v: &Option<String>| ["old", "new"].contains(&name(v).as_str());
            match WAYS[w].1 {
                Way::TwoNames => assert!(
                    gap || held(&found.0) || (found.0.is_none() && name(&found.1) == "new"),
                    "entry {n}, round {round}: {row}"
                ),
                Way::StoreIo => assert!(gap || held(&found.0), "entry {n}, round {round}: {row}"),
                _ => {}
            }
            if found.0.is_none() {
                eprintln!("entry {n}, {}, round {round}: {row}", WAYS[w].0);
            }
            *rows.entry((w, row)).or_default() += 1;
        }
        // What was not looked at is not proved.
        let mut expected: Vec<String> = Vec::new();
        for (w, (_, _, _, rounds)) in WAYS.iter().enumerate() {
            for i in 1..=*rounds {
                expected.extend([format!("rn-{w}-{i}-try"), format!("rn-{w}-{i}-ok")]);
            }
            assert!(
                rows.keys().any(|(of, _)| *of == w),
                "no state of: {}",
                WAYS[w].0
            );
        }
        expected.push("rn-end".to_owned());
        assert_eq!(marks, expected, "the probe's marks, in order");
        eprintln!("### A file renamed over on NTFS, after each write of the journal");
        for ((w, row), n) in &rows {
            eprintln!("| {} | {row} | {n} |", WAYS[*w].0);
        }
    }

    fn journal(log: &std::fs::File, e: &Entry) -> bool {
        let mut first = [0; 4];
        e.len > 0 && {
            stack::read_at(log, &mut first, e.data);
            first == *b"RCRD"
        }
    }
}
