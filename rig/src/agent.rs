//! Makes changes to a store, drawn from a seed, and logs each before it is
//! made and once it is acknowledged; and reads back all a store holds.

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use store_io_core::Error;
use store_io_core::error::NotWrittenCause;
use store_io_engine::{
    AppendRegion, CopyOptions, Directory, DirectoryOptions, RegionKind, Store, StoreOptions,
    SwapOptions, copy_store, swap_into,
};
use store_io_platform::{FileName, Platform};

use crate::block::{BLOCK, Part, SECTOR, bytes, read, run};
use crate::log::{Event, FILE_BLOCKS, Kind, Op};
use crate::model::{Model, Region, Seen};

/// Where the log goes: another machine's keeping, on the rig.
pub trait Witness: Sync {
    /// Keeps `e`. Returns once it can no longer be lost with this machine's
    /// drive.
    ///
    /// # Errors
    ///
    /// If it could not be kept: the change is then not made.
    fn note(&self, e: &Event) -> std::io::Result<()>;
}

/// A receipt given too early, on purpose: the rig must catch it before a
/// campaign counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flaw {
    /// Once the write completed, with no flush. A drive with a volatile
    /// cache loses some.
    NoFlush,
    /// Before the change is made, whatever it is. Any drive loses it.
    NoWrite,
    /// None in the writing: the controller judges an old look at the store
    /// in place of the one just taken.
    OldCopy,
    /// As [`Self::OldCopy`], of the look after the store was opened for
    /// writing: an open that loses what the cut had left.
    OldOpen,
}

/// Where the next append of `log` starts: known, since the agent provisioned
/// or resumed it.
fn tail_of<P: Platform>(log: &AppendRegion<P>) -> Result<u64, Stop>
where
    P::Queue: Send,
{
    log.tail()
        .ok_or_else(|| Stop::Log("a log without an append position".to_owned()))
}

/// Why the agent stopped.
#[derive(Debug)]
pub enum Stop {
    /// The store refused or failed: on the rig, the cut.
    Store(Error),
    /// The log could not be kept, or does not follow itself.
    Log(String),
    /// The system refused something that is not store-io's.
    Site(String),
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        Self::Store(e)
    }
}

/// What most of the changes before a cut are. Each is counted on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scene {
    /// Many writes, one receipt.
    Burst,
    /// Several threads, each asking for its own receipt.
    FlushStorm,
    /// Regions made and released.
    NewRegions,
    /// Regions grown and written past their old end.
    Growth,
    /// Logs started again, regions released and made again.
    ReleaseRecycle,
    /// A slot's object committed over and over.
    SlotCommits,
    /// Files replaced and removed.
    Files,
    /// A small store written, copied, and the copy put in its place. A copy
    /// gives no receipt before its end, so it must be soon.
    CopySwap,
    /// Nothing for a while, then all of the above.
    Idle,
}

impl Scene {
    /// Every scene.
    pub const ALL: [Self; 9] = [
        Self::Burst,
        Self::FlushStorm,
        Self::NewRegions,
        Self::Growth,
        Self::ReleaseRecycle,
        Self::SlotCommits,
        Self::Files,
        Self::CopySwap,
        Self::Idle,
    ];

    /// Its name in logs.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Burst => "burst",
            Self::FlushStorm => "flush-storm",
            Self::NewRegions => "new-regions",
            Self::Growth => "growth",
            Self::ReleaseRecycle => "release-recycle",
            Self::SlotCommits => "slot-commits",
            Self::Files => "files",
            Self::CopySwap => "copy-swap",
            Self::Idle => "idle",
        }
    }

    /// The scene with the most changes of `kind`, one of [`Op::KINDS`].
    #[must_use]
    pub fn of(kind: &str) -> Self {
        match kind {
            "commit" => Self::SlotCommits,
            "make" | "release" => Self::NewRegions,
            "grow" => Self::Growth,
            "recycle" => Self::ReleaseRecycle,
            "put" | "remove" => Self::Files,
            "swap" => Self::CopySwap,
            _ => Self::Burst,
        }
    }

    /// The scene of this name.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }
}

impl Flaw {
    /// Its name in orders.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NoFlush => "no-flush",
            Self::NoWrite => "no-write",
            Self::OldCopy => "old-copy",
            Self::OldOpen => "old-open",
        }
    }

    /// The flaw of this name.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        [Self::NoFlush, Self::NoWrite, Self::OldCopy, Self::OldOpen]
            .into_iter()
            .find(|f| f.name() == name)
    }
}

/// How much a store holds, in blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sizes {
    /// Each log.
    pub log: u64,
    /// The region of pages.
    pub pages: u64,
    /// A region made during the campaign, and what it grows by.
    pub extra: u64,
    /// The largest one append writes.
    pub append: u64,
}

impl Sizes {
    /// For the simulator: every end is reached soon.
    pub const SMALL: Self = Self {
        log: 48,
        pages: 32,
        extra: 8,
        append: 3,
    };
    /// For a drive: large enough that what a cache lost was not written
    /// over since.
    pub const DRIVE: Self = Self {
        log: 8192,
        pages: 8192,
        extra: 256,
        append: 16,
    };

    /// Their name in orders.
    #[must_use]
    pub fn name(self) -> &'static str {
        if self == Self::DRIVE {
            "drive"
        } else {
            "small"
        }
    }

    /// The sizes of this name.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        [Self::SMALL, Self::DRIVE]
            .into_iter()
            .find(|s| s.name() == name)
    }
}

/// The regions written by several threads at once.
const LOGS: [&str; 3] = ["log0", "log1", "log2"];
const PAGES: &str = "pages";
const SLOT: &str = "value";
/// Regions made, grown and released again.
const EXTRAS: [&str; 2] = ["extra0", "extra1"];
/// How often an extra region grows before it is released.
const GROWTHS: u64 = 3;
const FILES: [&str; 3] = ["file0", "file1", "file2"];
/// What the small store holds: every name in it starts with [`SMALL`].
const SMALL_LOG: &str = "small.log";
const SMALL_SLOT: &str = "small.value";
const SMALL: &str = "small.";
const SMALL_BLOCKS: u64 = 48;

/// Where the stores, the small one's copy and the directory of files are.
#[derive(Debug, Clone)]
pub struct Site<P> {
    pub platform: P,
    pub root: PathBuf,
    pub opts: StoreOptions,
}

/// A site opened for writing.
pub struct Opened<P: Platform> {
    store: Store<P>,
    /// `None` only while a copy is put in its place.
    small: Option<Store<P>>,
    files: Directory<P>,
}

impl<P: Platform> std::fmt::Debug for Opened<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opened").finish_non_exhaustive()
    }
}

impl<P: Platform + Clone> Site<P>
where
    P::Queue: Send,
{
    fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// Whether there is a site. Not there after a cut: more likely the
    /// drive is not mounted than its directory lost, so nobody judges it.
    #[must_use]
    pub fn is_there(&self) -> bool {
        self.platform.open_dir(&self.dir("store"), false).is_ok()
    }

    /// Makes the empty stores and an empty directory.
    ///
    /// # Errors
    ///
    /// store-io's.
    pub fn create(&self) -> Result<Opened<P>, Error> {
        let new = |name| Store::create(self.platform.clone(), &self.dir(name), self.opts.clone());
        let (store, small) = (new("store")?, new("small")?);
        self.with_files(store, small, true)
    }

    fn with_files(
        &self,
        store: Store<P>,
        small: Store<P>,
        create: bool,
    ) -> Result<Opened<P>, Error> {
        let opts = DirectoryOptions::default()
            .with_create(create)
            .with_trust(self.opts.trust.clone());
        let files = Directory::open(self.platform.clone(), &self.dir("files"), &opts)?;
        Ok(Opened {
            store,
            small: Some(small),
            files,
        })
    }

    /// Opens the site after a cut. With `finish`, a swap the cut stopped is
    /// run again first, as its documentation says; without it the store is
    /// opened as it is.
    ///
    /// # Errors
    ///
    /// store-io's: a store is not as it promised.
    pub fn open(&self, finish: bool) -> Result<Opened<P>, Error> {
        if finish {
            match self.swap() {
                // No whole copy, or the store was written since.
                Ok(())
                | Err(
                    Error::NotFound { .. }
                    | Error::NotWritten {
                        cause: NotWrittenCause::NoStamp | NotWrittenCause::SourceChanged,
                        ..
                    },
                ) => {}
                Err(e) => return Err(e),
            }
        }
        let open = |name| Store::open(self.platform.clone(), &self.dir(name), self.opts.clone());
        let (store, small) = (open("store")?, open("small")?);
        self.with_files(store, small, false)
    }

    /// Everything the site holds after a cut, before any writable open of a
    /// store: what a loss leaves is still there to be looked at.
    #[must_use]
    pub fn peek(&self) -> Seen {
        let open =
            |name| Store::open_readonly(self.platform.clone(), &self.dir(name), self.opts.clone());
        let trouble = |e| Seen {
            trouble: vec![format!("the site does not open for reading: {e}")],
            ..Seen::default()
        };
        // A swap cut between the steps of its rename (Windows): nothing is
        // lost, and nothing opens there until it is run again.
        let small = || match open("small") {
            Err(Error::NotWritten {
                cause: NotWrittenCause::SwapUnfinished,
                ..
            }) => self.swap().and_then(|()| open("small")),
            opened => opened,
        };
        open("store")
            .and_then(|store| self.with_files(store, small()?, false))
            .map_or_else(trouble, |opened| opened.look())
    }

    fn swap(&self) -> Result<(), Error> {
        let (copy, store) = (self.dir("small-copy"), self.dir("small"));
        swap_into(self.platform.clone(), &copy, &store, SwapOptions::default()).map(|_| ())
    }

    /// Copies the closed small store and puts the copy in its place.
    fn replace_small(&self) -> Result<Store<P>, Stop> {
        let (copy, store) = (self.dir("small-copy"), self.dir("small"));
        let opts = CopyOptions::default().with_store(self.opts.clone());
        let _report = copy_store(self.platform.clone(), &store, &copy, opts)?;
        self.swap()?;
        Ok(Store::open(
            self.platform.clone(),
            &store,
            self.opts.clone(),
        )?)
    }

    /// Removes a copy a cut left behind.
    fn clear_copy(&self) -> Result<(), Stop> {
        let copy = &self.dir("small-copy");
        let raw = |what: &str, e| Stop::Site(format!("{what} {}: {e}", copy.display()));
        let dir = (self.platform.open_dir(copy, true)).map_err(|e| raw("open", e))?;
        for name in [
            "store.sio.source",
            "store.sio",
            "store.sio.copying",
            "store.sio.unproved",
        ] {
            let name = FileName::new(name).expect("a plain name");
            match self.platform.unlink(&dir, &name) {
                Err(e) if !store_io_core::errno::is_not_found(e) => return Err(raw("clear", e)),
                _ => {}
            }
        }
        self.platform.sync_dir(&dir).map_err(|e| raw("sync", e))
    }
}

impl<P: Platform> Opened<P>
where
    P::Queue: Send,
{
    /// The store that holds the region or slot `name`.
    ///
    /// # Panics
    ///
    /// For the small one, if a swap failed: what is left is for the next
    /// [`Site::open`].
    fn store(&self, name: &str) -> &Store<P> {
        if name.starts_with(SMALL) {
            self.small.as_ref().expect("no swap has failed")
        } else {
            &self.store
        }
    }

    /// What drive, system and class of receipt this is, on one line: it
    /// must not change during a campaign.
    #[must_use]
    pub fn drive(&self) -> String {
        let r = self.store.report();
        let (e, d) = (&r.evidence, &r.evidence.device);
        let kernel = e
            .kernel
            .map_or_else(|| "-".to_owned(), |(a, b, c)| format!("{a}.{b}.{c}"));
        let names: Vec<&String> = d.identity.devices.iter().flat_map(|d| &d.names).collect();
        format!(
            "{:?} {kernel}, {:?}, model {:?}, firmware {:?}, {} bytes, blocks of {}, {names:?}, \
             class {:?}, label {:?}, {:?}, store block {}",
            e.platform,
            e.fs.kind,
            d.model.as_deref().unwrap_or("-"),
            d.firmware.as_deref().unwrap_or("-"),
            d.capacity.unwrap_or(0),
            d.logical_block,
            r.decision.class,
            r.decision.label,
            r.io,
            r.block_size
        )
        .replace(['\n', '\r'], " ")
    }

    /// Everything the site holds.
    #[must_use]
    pub fn look(&self) -> Seen {
        let mut seen = Seen::default();
        look(&self.store, &mut seen);
        look(self.store(SMALL), &mut seen);
        for name in FILES {
            match self.files.read(name) {
                Ok(data) => {
                    let _new = seen.files.insert(name.to_owned(), file(&data));
                }
                Err(Error::NotFound { .. }) => {}
                Err(e) => seen.trouble.push(format!("file {name}: {e}")),
            }
        }
        seen
    }
}

/// What the agent is to do until the power goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Orders {
    pub seed: u64,
    pub scene: Scene,
    pub flaw: Option<Flaw>,
    pub sizes: Sizes,
    /// The longest an [`Scene::Idle`] waits before it starts.
    pub idle: Duration,
}

/// A site being written, and its log.
pub struct Agent<'a, P: Platform, W> {
    site: &'a Site<P>,
    opened: Opened<P>,
    witness: &'a W,
    model: Mutex<&'a mut Model>,
    draw: Draw,
    orders: Orders,
}

impl<P: Platform, W> std::fmt::Debug for Agent<'_, P, W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("orders", &self.orders)
            .finish_non_exhaustive()
    }
}

/// Numbers from a seed (SplitMix64).
#[derive(Debug, Clone)]
pub struct Draw(u64);

impl Draw {
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// One of `0..n`.
    pub fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

impl<'a, P, W> Agent<'a, P, W>
where
    P: Platform + Clone + Sync,
    P::Queue: Send,
    Store<P>: Sync,
    Directory<P>: Sync,
    W: Witness,
{
    /// Goes on writing `opened`, which holds what `model` says.
    pub fn new(
        site: &'a Site<P>,
        opened: Opened<P>,
        model: &'a mut Model,
        witness: &'a W,
        orders: Orders,
    ) -> Self {
        Self {
            site,
            opened,
            witness,
            model: Mutex::new(model),
            draw: Draw::new(orders.seed),
            orders,
        }
    }

    /// The site, for one more look.
    pub fn into_opened(self) -> Opened<P> {
        self.opened
    }

    fn append_region(&self, name: &str) -> Result<AppendRegion<P>, Stop> {
        Ok(self.opened.store(name).append_region(name)?)
    }

    fn note(&self, model: &mut Model, e: &Event) -> Result<(), Stop> {
        self.witness.note(e).map_err(|e| Stop::Log(e.to_string()))?;
        model.follow(e).map_err(Stop::Log)
    }

    /// Logs the attempt `of` gives for its number.
    fn attempt(&self, of: impl FnOnce(u64) -> Op) -> Result<u64, Stop> {
        let mut m = self.model.lock().unwrap_or_else(PoisonError::into_inner);
        let id = m.next_id();
        self.note(&mut m, &Event::Try { id, op: of(id) })?;
        Ok(id)
    }

    fn done(&self, id: u64, generation: Option<u64>) -> Result<(), Stop> {
        let mut m = self.model.lock().unwrap_or_else(PoisonError::into_inner);
        self.note(&mut m, &Event::Done { id, generation })
    }

    fn known(&self, region: &str) -> Option<Region> {
        let m = self.model.lock().unwrap_or_else(PoisonError::into_inner);
        m.region(region).cloned()
    }

    /// Makes the regions and the slot a new store lacks.
    ///
    /// # Errors
    ///
    /// [`Stop`].
    pub fn found(&self) -> Result<(), Stop> {
        for region in LOGS {
            self.make(region, Kind::Log, self.orders.sizes.log)?;
        }
        self.make(PAGES, Kind::Pages, self.orders.sizes.pages)?;
        self.make(SMALL_LOG, Kind::Log, SMALL_BLOCKS)?;
        for slot in [SLOT, SMALL_SLOT] {
            let op = Op::MakeSlot {
                slot: slot.to_owned(),
            };
            self.change(
                |_| op,
                |_| {
                    let _slot = self.opened.store(slot).provision_slot(slot)?;
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    /// Makes the change `of` gives for its number, by `act`: logged before,
    /// and once `act` returned store-io's receipt.
    fn change<T>(
        &self,
        of: impl FnOnce(u64) -> Op,
        act: impl FnOnce(u64) -> Result<T, Stop>,
    ) -> Result<T, Stop> {
        let id = self.attempt(of)?;
        if self.flawed(Flaw::NoWrite) {
            self.done(id, None)?;
            return act(id);
        }
        let done = act(id)?;
        self.done(id, None)?;
        Ok(done)
    }

    fn make(&self, region: &str, kind: Kind, blocks: u64) -> Result<(), Stop> {
        let id = self.attempt(|_| Op::Make {
            region: region.to_owned(),
            kind,
            blocks,
        })?;
        let size = blocks * BLOCK as u64;
        let generation = match kind {
            Kind::Log => self
                .opened
                .store(region)
                .provision_append_region(region, size)?
                .generation(),
            Kind::Pages => self
                .opened
                .store(region)
                .provision_page_region(region, size)?
                .generation(),
        };
        self.done(id, Some(generation.get()))
    }

    /// Makes every log end where the model says, for a store just opened.
    ///
    /// # Errors
    ///
    /// [`Stop`].
    pub fn resume(&self) -> Result<(), Stop> {
        for region in LOGS.iter().chain(&EXTRAS).chain(&[SMALL_LOG]) {
            if let Some(r) = self.known(region) {
                let log = self.append_region(region)?;
                let _at = log.resume_at(r.tail * BLOCK as u64)?;
            }
        }
        Ok(())
    }

    /// Writes until something stops it: on the rig, the cut.
    pub fn work(&mut self) -> Stop {
        if let Err(stop) = self.resume() {
            return stop;
        }
        if self.orders.scene == Scene::Idle {
            let most = self.orders.idle.as_millis() as u64;
            std::thread::sleep(Duration::from_millis(self.draw.below(most + 1)));
        }
        loop {
            if let Err(stop) = self.step() {
                return stop;
            }
        }
    }

    /// Makes one change, or a few at once, drawn from the seed: three of
    /// four times the scene's.
    ///
    /// # Errors
    ///
    /// [`Stop`].
    pub fn step(&mut self) -> Result<(), Stop> {
        let mut scene = self.orders.scene;
        if scene == Scene::Idle || self.draw.below(4) == 0 {
            // Any but the last, idling, which makes no change.
            scene = Scene::ALL[self.draw.below(Scene::ALL.len() as u64 - 1) as usize];
        }
        match scene {
            Scene::Burst if self.draw.below(3) == 0 => self.overwrite(),
            Scene::Burst | Scene::Idle => {
                let writes = 1 + self.draw.below(8);
                self.append(writes)
            }
            Scene::FlushStorm => self.storm(),
            Scene::NewRegions => self.new_or_gone(),
            Scene::Growth => self.grow(),
            Scene::ReleaseRecycle => match self.draw.below(3) {
                0 => self.new_or_gone(),
                1 => self.append(1),
                _ => {
                    let log = LOGS[self.draw.below(LOGS.len() as u64) as usize];
                    self.recycle(log).map(|_| ())
                }
            },
            Scene::SlotCommits => self.commit(SLOT),
            Scene::Files => self.change_file(),
            Scene::CopySwap => match self.draw.below(4) {
                0 => self.commit(SMALL_SLOT),
                1 => self.append_to(SMALL_LOG, &[1, 2]),
                _ => self.swap(),
            },
        }
    }

    /// Whether receipts are to be store-io's.
    fn honest(&self) -> bool {
        !self.flawed(Flaw::NoFlush) && !self.flawed(Flaw::NoWrite)
    }

    /// Whether `flaw` was asked for, on this occasion.
    fn flawed(&self, flaw: Flaw) -> bool {
        self.orders.flaw == Some(flaw)
    }

    /// `writes` appends to one log, then one receipt for all.
    fn append(&mut self, writes: u64) -> Result<(), Stop> {
        let log = LOGS[self.draw.below(LOGS.len() as u64) as usize];
        let counts: Vec<u64> = (0..writes)
            .map(|_| 1 + self.draw.below(self.orders.sizes.append))
            .collect();
        self.append_to(log, &counts)
    }

    fn append_to(&self, name: &str, counts: &[u64]) -> Result<(), Stop> {
        let mut log = self.append_region(name)?;
        let need: u64 = counts.iter().sum();
        if (tail_of(&log)? + need * BLOCK as u64) > log.size() {
            log = self.recycle(name)?;
        }
        let mut last = None;
        let mut ids = Vec::new();
        for &count in counts {
            let at = tail_of(&log)? / BLOCK as u64;
            let id = self.attempt(|id| Op::Write {
                region: name.to_owned(),
                at,
                first: stamp_of(id),
                count,
            })?;
            if self.flawed(Flaw::NoWrite) {
                self.done(id, None)?;
            } else {
                ids.push(id);
            }
            last = Some(log.append(&run(stamp_of(id), count))?);
            if self.flawed(Flaw::NoFlush) {
                self.done(id, None)?;
                ids.clear();
            }
        }
        if let Some(t) = last.filter(|_| self.honest()) {
            let _receipt = log.sync_through(&t)?;
        }
        for id in ids {
            self.done(id, None)?;
        }
        Ok(())
    }

    fn recycle(&self, name: &str) -> Result<AppendRegion<P>, Stop> {
        let log = self.append_region(name)?;
        self.change(
            |_| Op::Recycle {
                region: name.to_owned(),
            },
            |_| Ok(log.recycle()?),
        )
    }

    /// Up to three page writes, some over the same blocks, then a receipt
    /// for each.
    fn overwrite(&mut self) -> Result<(), Stop> {
        let pages = self.opened.store(PAGES).page_region(PAGES)?;
        let mut tickets = Vec::new();
        for _ in 0..=self.draw.below(3) {
            let count = 1 + self.draw.below(4);
            let at = self.draw.below(self.orders.sizes.pages - count + 1);
            let id = self.attempt(|id| Op::Write {
                region: PAGES.to_owned(),
                at,
                first: stamp_of(id),
                count,
            })?;
            if self.flawed(Flaw::NoWrite) {
                self.done(id, None)?;
            }
            let pos = pages.pos(at * BLOCK as u64)?;
            let t = pages.write(pos, &run(stamp_of(id), count))?;
            if self.flawed(Flaw::NoFlush) {
                self.done(id, None)?;
            }
            tickets.push((id, t));
        }
        for (id, t) in tickets {
            if self.honest() {
                let _receipt = pages.sync_through(&t)?;
                self.done(id, None)?;
            }
        }
        Ok(())
    }

    fn commit(&self, name: &str) -> Result<(), Stop> {
        let slot = self.opened.store(name).slot(name)?;
        self.change(
            |id| Op::Commit {
                slot: name.to_owned(),
                stamp: stamp_of(id),
            },
            |id| {
                let _receipt = slot.commit(&bytes(stamp_of(id))[..SECTOR])?;
                Ok(())
            },
        )
    }

    /// Makes one of the extra regions, or releases it.
    fn new_or_gone(&mut self) -> Result<(), Stop> {
        let name = EXTRAS[self.draw.below(EXTRAS.len() as u64) as usize];
        if self.known(name).is_none() {
            return self.make(name, Kind::Log, self.orders.sizes.extra);
        }
        self.release(name)
    }

    fn release(&self, name: &str) -> Result<(), Stop> {
        let log = self.append_region(name)?;
        self.change(
            |_| Op::Release {
                region: name.to_owned(),
            },
            |_| Ok(log.release()?),
        )
    }

    /// Makes one of the extra regions, or grows it and writes on until past
    /// its old end; releases it once it is as long as it gets.
    fn grow(&mut self) -> Result<(), Stop> {
        let name = EXTRAS[self.draw.below(EXTRAS.len() as u64) as usize];
        let by = self.orders.sizes.extra;
        let Some(r) = self.known(name) else {
            return self.make(name, Kind::Log, by);
        };
        let old = r.blocks.len() as u64;
        if old >= by * (GROWTHS + 1) {
            return self.release(name);
        }
        let log = self.append_region(name)?;
        self.change(
            |_| Op::Grow {
                region: name.to_owned(),
                blocks: old + by,
            },
            |_| {
                let _len = log.grow((old + by) * BLOCK as u64)?;
                Ok(())
            },
        )?;
        let most = self.orders.sizes.append;
        let writes = (old - r.tail) / most + 1;
        self.append_to(name, &vec![most; writes as usize])
    }

    /// Replaces a file, or one time in four removes it.
    fn change_file(&mut self) -> Result<(), Stop> {
        let name = FILES[self.draw.below(FILES.len() as u64) as usize];
        let there = {
            let m = self.model.lock().unwrap_or_else(PoisonError::into_inner);
            m.has_file(name)
        };
        let files = &self.opened.files;
        let file = name.to_owned();
        if there && self.draw.below(4) == 0 {
            return self.change(
                |_| Op::Remove { file },
                |_| Ok(files.remove(name).map(drop)?),
            );
        }
        self.change(
            |id| Op::Put {
                file,
                stamp: stamp_of(id),
            },
            |id| {
                Ok(files
                    .replace(name, &run(stamp_of(id), FILE_BLOCKS))
                    .map(drop)?)
            },
        )
    }

    /// Closes the small store, copies it, and goes on with the copy.
    fn swap(&mut self) -> Result<(), Stop> {
        self.site.clear_copy()?;
        drop(self.opened.small.take());
        let site = self.site;
        let small = self.change(|_| Op::Swap, |_| site.replace_small())?;
        self.opened.small = Some(small);
        self.resume()
    }

    /// Every log appended to at once, each by a thread of its own: receipts
    /// that share flushes.
    fn storm(&mut self) -> Result<(), Stop> {
        let rounds = 1 + self.draw.below(3);
        let this = &*self;
        std::thread::scope(|s| {
            let threads = LOGS.map(|log| {
                s.spawn(move || {
                    for _ in 0..rounds {
                        this.append_to(log, &[1])?;
                    }
                    Ok(())
                })
            });
            // Every thread has ended before the first failure is told.
            let ended = threads.map(|t| t.join().expect("no panic in a storm"));
            ended.into_iter().collect()
        })
    }
}

/// The stamp of change `id`'s first block: its others follow, and none is
/// used twice.
const fn stamp_of(id: u64) -> u64 {
    (id + 1) * 16
}

/// Adds everything `store` holds.
fn look<P: Platform>(store: &Store<P>, seen: &mut Seen)
where
    P::Queue: Send,
{
    if store.frozen() {
        seen.trouble.push("the store is frozen".to_owned());
    }
    for u in store.unavailable_regions() {
        seen.trouble.push(format!("unavailable: {u}"));
    }
    for entry in store.regions() {
        let name = entry.name;
        let found = match entry.kind {
            RegionKind::Append => store
                .append_region(&name)
                .and_then(|r| all(r.size(), |at, out| r.read(at, out)))
                .and_then(|b| Ok((Kind::Log, store.append_region(&name)?.generation(), b))),
            RegionKind::Page => store
                .page_region(&name)
                .and_then(|r| all(r.size(), |at, out| r.read(r.pos(at)?, out)))
                .and_then(|b| Ok((Kind::Pages, store.page_region(&name)?.generation(), b))),
            RegionKind::Slot => {
                match store.slot(&name).and_then(|s| s.read()) {
                    Ok(v) => {
                        let v = v.map(|v| object(&v));
                        let _new = seen.slots.insert(name, v);
                    }
                    Err(e) => seen.trouble.push(format!("slot {name}: {e}")),
                }
                continue;
            }
            other => {
                seen.trouble.push(format!("region {name}: a {other:?}"));
                continue;
            }
        };
        match found {
            Ok((kind, generation, data)) => {
                let region = Region {
                    kind,
                    generation: Some(generation.get()),
                    blocks: data.chunks_exact(BLOCK).map(read).collect(),
                    tail: 0,
                };
                let _new = seen.regions.insert(name, region);
            }
            Err(e) => seen.trouble.push(format!("region {name}: {e}")),
        }
    }
}

/// Read at once when looking at a region.
const PIECE: usize = 1 << 20;

fn all(
    len: u64,
    mut read: impl FnMut(u64, &mut [u8]) -> Result<usize, Error>,
) -> Result<Vec<u8>, Error> {
    let mut out = vec![0u8; len as usize];
    for (i, piece) in out.chunks_mut(PIECE).enumerate() {
        let n = read((i * PIECE) as u64, piece)?;
        // Short: what is missing is not taken for zeros.
        piece[n..].fill(0xFF);
    }
    Ok(out)
}

/// What a slot's object is.
fn object(v: &[u8]) -> Part {
    if v.len() != SECTOR {
        return Part::Other;
    }
    let mut block = vec![0u8; BLOCK];
    block[..SECTOR].copy_from_slice(v);
    match read(&block)[0] {
        // An object of zeros was never committed.
        Part::Fill => Part::Other,
        p => p,
    }
}

/// What a file holds.
fn file(data: &[u8]) -> Part {
    let mut blocks = data.chunks(BLOCK);
    let Some(Part::Stamp(stamp)) = blocks
        .next()
        .filter(|b| b.len() == BLOCK)
        .map(|b| read(b)[0])
    else {
        return Part::Other;
    };
    if data == run(stamp, FILE_BLOCKS) {
        Part::Stamp(stamp)
    } else {
        Part::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_file_is_one_write_s_or_something_else() {
        let whole = run(7, FILE_BLOCKS);
        assert_eq!(file(&whole), Part::Stamp(7));
        // As long, but its last block another write's, or never written.
        let last = whole.len() - BLOCK;
        for other in [run(20, 1), vec![0; BLOCK]] {
            assert_eq!(file(&[&whole[..last], &other].concat()), Part::Other);
        }
        assert_eq!(file(&whole[..last]), Part::Other);
        assert_eq!(file(&[whole.as_slice(), &[0]].concat()), Part::Other);
        assert_eq!(file(&[]), Part::Other);
        assert_eq!(file(&vec![0; whole.len()]), Part::Other);
    }

    #[test]
    fn test_an_object_of_zeros_was_never_committed() {
        assert_eq!(object(&bytes(9)[..SECTOR]), Part::Stamp(9));
        assert_eq!(object(&[0; SECTOR]), Part::Other);
        assert_eq!(object(&bytes(9)[..SECTOR - 1]), Part::Other);
    }
}
