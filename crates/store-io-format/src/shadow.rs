//! Shadow regions (kind 4): the root, the directory and map pages, the walk
//! that validates everything a root reaches, and the judge that picks a
//! region's root (`docs/FORMAT.md`, section 22).
//!
//! A shadow region's data area is `N` physical pages of `page_size` bytes.
//! A root, kept in the region's header pair after the one extent, names
//! `D` directory pages; each directory page names up to `E` map pages; each
//! map page names up to `E` data pages. Every name is an [`Entry`]: the
//! version of the commit that wrote the page, its physical page and the
//! CRC-32C of its whole `page_size` bytes, so every page is checked before
//! anything in it is used.
//!
//! ```text
//! root (at header payload offset 80)
//! offset len  field
//!      0   8  version (1 <= version < 2^63)
//!      8   8  log_position (0 unless flags bit 0)
//!     16   4  pages
//!     20   4  physical (N)
//!     24   1  log2_page
//!     25   1  flags (bit 0: log_position present; bit 1: a twin)
//!     26   2  dir_count (D)
//!     28   2  root_len
//!     30   2  reserved, 0
//!     32  16D directory entries
//!   32+16D    the caller's root, root_len bytes
//!
//! entry
//!      0   8  version (0: never written; physical and crc32c then 0)
//!      8   4  physical
//!     12   4  crc32c of the page
//!
//! directory or map page (page_size bytes)
//!      0   8  magic "SIOSHDIR" or "SIOSHMAP"
//!      8   8  version (the naming entry's)
//!     16   4  index
//!     20   4  count
//!     24   8  reserved, 0
//!     32 16*count entries, then zeros to the end of the page
//! ```
//!
//! A header pair becomes a verdict in two steps. [`prepare`] decodes each
//! slot's header ([`decode_shadow_header`]), checks it against the entry
//! ([`check_entry`] gives the entry) and decodes its root, reading nothing;
//! it says how large the buffers must be. [`Prepared::judge`] then reads
//! and checks everything each root reaches (a failed read retried once)
//! and applies [`judge_roots`], the table of section 22.
//!
//! Pure: no I/O and no allocation. The walk reads pages through a caller's
//! closure into caller buffers and marks what it reaches in a caller's
//! bitmap.

use core::fmt;

use crate::codec::{CodecError, Reader, Writer};
use crate::crc32c::crc32c;
use crate::meta::{MetaError, RegionKind, RegionName};
use crate::meta2::{Entry2, EntryLimits, RawEntry};

/// Length of an [`Entry`].
pub const ENTRY_LEN: usize = 16;
/// Length of a directory or map page's header.
pub const PAGE_HEADER_LEN: usize = 32;
/// Length of the root's fixed part, before its directory entries.
pub const ROOT_FIXED_LEN: usize = 32;
/// The largest `log2_page`: 16 MiB pages.
pub const MAX_LOG2_PAGE: u8 = 24;
/// Root versions stay below this: a commit or stamp that would reach it
/// is refused ([`commit_version`], [`stamp_version`]).
pub const VERSION_LIMIT: u64 = 1 << 63;
/// A directory page's magic.
pub const DIR_MAGIC: [u8; 8] = *b"SIOSHDIR";
/// A map page's magic.
pub const MAP_MAGIC: [u8; 8] = *b"SIOSHMAP";
/// Root flag: `log_position` is present.
pub const FLAG_LOG_POSITION: u8 = 0x01;
/// Root flag: this slot is a twin: its partner, the slot written at this
/// slot's generation + 1, holds the same root with this bit clear
/// (provisioning, copy and accept write a twin and its partner).
pub const FLAG_TWIN: u8 = 0x02;
/// The header payload's bytes before the root: the fixed part and the one
/// extent (`docs/FORMAT.md` sections 9 and 22).
pub const ROOT_AT: usize = 80;

/// Where a check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    /// The root itself.
    Root,
    /// Directory page `d`.
    Directory(u32),
    /// Map page `m`.
    Map(u32),
}

/// Which check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// A length is not the one the layout fixes.
    Length,
    /// An unknown root flag.
    Flags,
    /// A reserved byte is not zero.
    Reserved,
    /// `log_position` is set without its flag.
    LogPosition,
    /// The root's version is 0 or not below [`VERSION_LIMIT`].
    Version,
    /// The page size, page count, physical count or extent do not fit.
    Geometry,
    /// `dir_count` is not the one the geometry needs.
    DirCount,
    /// An unwritten entry (version 0) with a non-zero physical page or CRC.
    Unwritten,
    /// An entry newer than the page or root holding it.
    EntryVersion,
    /// An entry names a physical page past N.
    Physical,
    /// A page's CRC-32C is not its entry's.
    Crc,
    /// A page's magic is not its level's.
    Magic,
    /// A page's version is not its entry's.
    PageVersion,
    /// A page's index is not its place.
    Index,
    /// A page's count is not the one the geometry needs.
    Count,
    /// A non-zero byte after a page's entries.
    Tail,
    /// One root names a physical page twice.
    Duplicate,
    /// Reading a page failed.
    Read,
    /// A caller's buffer or bitmap is too small (a caller bug).
    Buffer,
}

/// A failed shadow check: where, and which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowError {
    /// Where it failed.
    pub at: At,
    /// Which check failed.
    pub fault: Fault,
}

impl ShadowError {
    const fn new(at: At, fault: Fault) -> Self {
        Self { at, fault }
    }
}

impl fmt::Display for ShadowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.at {
            At::Root => f.write_str("shadow root")?,
            At::Directory(d) => write!(f, "shadow directory page {d}")?,
            At::Map(m) => write!(f, "shadow map page {m}")?,
        }
        write!(f, ": {:?}", self.fault)
    }
}

impl std::error::Error for ShadowError {}

/// The two levels of tree pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// A directory page: its entries name map pages.
    Directory,
    /// A map page: its entries name data pages.
    Map,
}

impl Level {
    const fn magic(self) -> [u8; 8] {
        match self {
            Self::Directory => DIR_MAGIC,
            Self::Map => MAP_MAGIC,
        }
    }

    const fn at(self, index: u32) -> At {
        match self {
            Self::Directory => At::Directory(index),
            Self::Map => At::Map(index),
        }
    }
}

/// A region's fixed shape: its logical pages, physical pages and page size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pages: u32,
    physical: u32,
    log2_page: u8,
}

impl Geometry {
    /// A geometry for a container of block `2^log2_block`.
    ///
    /// # Errors
    ///
    /// [`Fault::Geometry`] unless `12 <= log2_block <= 16`,
    /// `log2_block <= log2_page <= 24`, `pages >= 1`, the data area,
    /// divided by the block, below `2^32 - 1` (section 10's capacity
    /// bound), and `physical >= 2 * (pages + M + D) + 3`: beside the
    /// pages two roots may reach, room for a commit of one page, its map
    /// page and its directory page, so a region never runs out of room
    /// for every commit.
    pub fn new(pages: u32, physical: u32, log2_page: u8, log2_block: u8) -> Result<Self, Fault> {
        if !(12..=16).contains(&log2_block) || log2_page < log2_block || log2_page > MAX_LOG2_PAGE {
            return Err(Fault::Geometry);
        }
        if pages == 0 {
            return Err(Fault::Geometry);
        }
        let blocks = u64::from(physical) << (log2_page - log2_block);
        if blocks >= u64::from(u32::MAX) {
            return Err(Fault::Geometry);
        }
        let g = Self {
            pages,
            physical,
            log2_page,
        };
        let full = u64::from(pages) + u64::from(g.map_pages()) + u64::from(g.dir_pages());
        if 2 * full + 3 > u64::from(physical) {
            return Err(Fault::Geometry);
        }
        Ok(g)
    }

    /// The logical pages.
    #[must_use]
    pub const fn pages(&self) -> u32 {
        self.pages
    }

    /// The physical pages, N.
    #[must_use]
    pub const fn physical(&self) -> u32 {
        self.physical
    }

    /// `log2(page_size)`.
    #[must_use]
    pub const fn log2_page(&self) -> u8 {
        self.log2_page
    }

    /// The page size in bytes.
    #[must_use]
    pub const fn page_size(&self) -> usize {
        1usize << self.log2_page
    }

    /// The data area's length: `N * page_size`.
    #[must_use]
    pub const fn data_len(&self) -> u64 {
        (self.physical as u64) << self.log2_page
    }

    /// E: the entries a directory or map page holds.
    #[must_use]
    pub const fn per_page(&self) -> u32 {
        ((self.page_size() - PAGE_HEADER_LEN) / ENTRY_LEN) as u32
    }

    /// M: the map pages.
    #[must_use]
    pub const fn map_pages(&self) -> u32 {
        self.pages.div_ceil(self.per_page())
    }

    /// D: the directory pages.
    #[must_use]
    pub const fn dir_pages(&self) -> u32 {
        self.map_pages().div_ceil(self.per_page())
    }

    /// The entries page `index` of `level` holds, or `None` past the level.
    #[must_use]
    pub const fn count(&self, level: Level, index: u32) -> Option<u32> {
        let (total, pages) = match level {
            Level::Directory => (self.map_pages(), self.dir_pages()),
            Level::Map => (self.pages, self.map_pages()),
        };
        if index >= pages {
            return None;
        }
        let e = self.per_page();
        let before = index as u64 * e as u64;
        let left = total as u64 - before;
        Some(if left < e as u64 { left as u32 } else { e })
    }

    /// Where logical page `x` is named: `(d, k, j)`, the root's directory
    /// entry `d`, that directory page's entry `k` and that map page's entry
    /// `j`; `None` past the logical pages.
    #[must_use]
    pub const fn locate(&self, x: u32) -> Option<(u32, u32, u32)> {
        if x >= self.pages {
            return None;
        }
        let e = self.per_page();
        let m = x / e;
        Some((m / e, m % e, x % e))
    }
}

/// A name: the version of the commit that wrote a page, the physical page
/// holding it and the CRC-32C of its `page_size` bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// The commit that wrote the page; 0: never written.
    pub version: u64,
    /// The physical page holding it.
    pub physical: u32,
    /// CRC-32C of the whole page.
    pub crc32c: u32,
}

impl Entry {
    /// The entry of a page never written.
    pub const UNWRITTEN: Self = Self {
        version: 0,
        physical: 0,
        crc32c: 0,
    };

    /// Whether this entry names a page.
    #[must_use]
    pub const fn written(&self) -> bool {
        self.version != 0
    }

    fn read(r: &mut Reader<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            version: r.u64()?,
            physical: r.u32()?,
            crc32c: r.u32()?,
        })
    }

    fn write(&self, w: &mut Writer<'_>) -> Result<(), CodecError> {
        w.u64(self.version)?;
        w.u32(self.physical)?;
        w.u32(self.crc32c)
    }

    /// Checks this entry as held by a page or root of version `holder`,
    /// in a region of `physical` pages.
    ///
    /// # Errors
    ///
    /// [`Fault::Unwritten`], [`Fault::EntryVersion`] or [`Fault::Physical`].
    pub const fn check(&self, holder: u64, physical: u32) -> Result<(), Fault> {
        if self.version == 0 {
            if self.physical != 0 || self.crc32c != 0 {
                return Err(Fault::Unwritten);
            }
            return Ok(());
        }
        if self.version > holder {
            return Err(Fault::EntryVersion);
        }
        if self.physical >= physical {
            return Err(Fault::Physical);
        }
        Ok(())
    }
}

/// Reads entry `i` of a run of encoded entries already checked to hold it.
fn entry_at(raw: &[u8], i: usize) -> Entry {
    let at = i * ENTRY_LEN;
    let mut r = Reader::new(raw.get(at..at + ENTRY_LEN).unwrap_or(&[]));
    Entry::read(&mut r).unwrap_or(Entry::UNWRITTEN)
}

/// A decoded root, borrowing its directory entries and the caller's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Root<'a> {
    version: u64,
    log_position: Option<u64>,
    twin: bool,
    geometry: Geometry,
    dirs: &'a [u8],
    caller: &'a [u8],
}

impl<'a> Root<'a> {
    /// The commit this root records.
    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// The caller's log position, if the commit gave one.
    #[must_use]
    pub const fn log_position(&self) -> Option<u64> {
        self.log_position
    }

    /// The region's shape.
    #[must_use]
    pub const fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// The root is flagged a twin ([`FLAG_TWIN`]).
    #[must_use]
    pub const fn twin(&self) -> bool {
        self.twin
    }

    /// The caller's root bytes.
    #[must_use]
    pub const fn caller(&self) -> &'a [u8] {
        self.caller
    }

    /// Directory entry `d`, or `None` past D.
    #[must_use]
    pub fn dir(&self, d: u32) -> Option<Entry> {
        let i = d as usize;
        if i >= self.dirs.len() / ENTRY_LEN {
            return None;
        }
        Some(entry_at(self.dirs, i))
    }
}

/// The length of a root with D directory entries and `root_len` caller
/// bytes.
#[must_use]
pub const fn root_len(dir_pages: u32, caller: usize) -> usize {
    (ENTRY_LEN * dir_pages as usize)
        .saturating_add(ROOT_FIXED_LEN)
        .saturating_add(caller)
}

/// The most caller root bytes a container of block `2^log2_block` holds
/// beside `dir_pages` directory entries, or `None` when the entries alone
/// do not fit.
#[must_use]
pub const fn caller_capacity(log2_block: u8, dir_pages: u32) -> Option<usize> {
    if log2_block < 12 || log2_block > 16 {
        return None;
    }
    let room = (1usize << log2_block) - 128 - ROOT_AT;
    room.checked_sub(root_len(dir_pages, 0))
}

/// Decodes and checks a root (`docs/FORMAT.md` section 22, rules 1 to 5),
/// for a container of block `2^log2_block` and a region whose one extent is
/// `extent_len` bytes. The pages it names are not read: see [`walk`].
///
/// # Errors
///
/// A [`ShadowError`] at [`At::Root`] naming the first check that failed.
pub fn decode_root(b: &[u8], log2_block: u8, extent_len: u64) -> Result<Root<'_>, ShadowError> {
    let e = |fault| ShadowError::new(At::Root, fault);
    let trunc = |_: CodecError| e(Fault::Length);
    let mut r = Reader::new(b);
    let version = r.u64().map_err(trunc)?;
    let log_position = r.u64().map_err(trunc)?;
    let pages = r.u32().map_err(trunc)?;
    let physical = r.u32().map_err(trunc)?;
    let log2_page = r.u8().map_err(trunc)?;
    let flags = r.u8().map_err(trunc)?;
    let dir_count = r.u16().map_err(trunc)?;
    let caller_len = r.u16().map_err(trunc)?;
    let reserved = r.u16().map_err(trunc)?;
    if flags & !(FLAG_LOG_POSITION | FLAG_TWIN) != 0 {
        return Err(e(Fault::Flags));
    }
    if reserved != 0 {
        return Err(e(Fault::Reserved));
    }
    if flags & FLAG_LOG_POSITION == 0 && log_position != 0 {
        return Err(e(Fault::LogPosition));
    }
    if version == 0 || version >= VERSION_LIMIT {
        return Err(e(Fault::Version));
    }
    let geometry = Geometry::new(pages, physical, log2_page, log2_block).map_err(e)?;
    if geometry.data_len() != extent_len {
        return Err(e(Fault::Geometry));
    }
    if u32::from(dir_count) != geometry.dir_pages() {
        return Err(e(Fault::DirCount));
    }
    let want = root_len(geometry.dir_pages(), usize::from(caller_len));
    let room = (1usize << log2_block) - 128 - ROOT_AT;
    if b.len() != want || want > room {
        return Err(e(Fault::Length));
    }
    let dirs = r.bytes(ENTRY_LEN * usize::from(dir_count)).map_err(trunc)?;
    let caller = r.bytes(usize::from(caller_len)).map_err(trunc)?;
    for i in 0..usize::from(dir_count) {
        entry_at(dirs, i).check(version, physical).map_err(e)?;
    }
    Ok(Root {
        version,
        log_position: if flags & FLAG_LOG_POSITION != 0 {
            Some(log_position)
        } else {
            None
        },
        twin: flags & FLAG_TWIN != 0,
        geometry,
        dirs,
        caller,
    })
}

/// What a new root records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootParts<'a> {
    /// The commit's version, `1 <= version < 2^63`.
    pub version: u64,
    /// The caller's log position, if any.
    pub log_position: Option<u64>,
    /// A twin ([`FLAG_TWIN`]): written by provisioning, copy or accept to
    /// the slot of the lower generation.
    pub twin: bool,
    /// The region's shape.
    pub geometry: Geometry,
    /// The directory entries, D of them.
    pub dirs: &'a [Entry],
    /// The caller's root bytes, at most `u16::MAX`.
    pub caller: &'a [u8],
}

/// Encodes a root into the start of `out`, returning its length.
///
/// # Errors
///
/// [`CodecError::Overflow`] when `out` is too short, and also when the
/// parts do not make a root [`decode_root`] accepts for a container of
/// block `2^log2_block`: a version out of range, a directory count other
/// than D, an entry that fails its checks, or more caller bytes than
/// [`caller_capacity`] gives.
pub fn encode_root(p: &RootParts<'_>, log2_block: u8, out: &mut [u8]) -> Result<usize, CodecError> {
    let g = p.geometry;
    if Geometry::new(g.pages, g.physical, g.log2_page, log2_block) != Ok(g) {
        return Err(CodecError::Overflow);
    }
    let d = g.dir_pages();
    let room = caller_capacity(log2_block, d).ok_or(CodecError::Overflow)?;
    if p.caller.len() > room {
        return Err(CodecError::Overflow);
    }
    let caller_len = u16::try_from(p.caller.len()).map_err(|_| CodecError::Overflow)?;
    let dir_count = u16::try_from(d).map_err(|_| CodecError::Overflow)?;
    if p.version == 0 || p.version >= VERSION_LIMIT || p.dirs.len() != d as usize {
        return Err(CodecError::Overflow);
    }
    for e in p.dirs {
        e.check(p.version, p.geometry.physical)
            .map_err(|_| CodecError::Overflow)?;
    }
    let mut w = Writer::new(out);
    w.u64(p.version)?;
    w.u64(p.log_position.unwrap_or(0))?;
    w.u32(p.geometry.pages)?;
    w.u32(p.geometry.physical)?;
    w.u8(p.geometry.log2_page)?;
    let log = if p.log_position.is_some() {
        FLAG_LOG_POSITION
    } else {
        0
    };
    w.u8(log | if p.twin { FLAG_TWIN } else { 0 })?;
    w.u16(dir_count)?;
    w.u16(caller_len)?;
    w.u16(0)?;
    for entry in p.dirs {
        entry.write(&mut w)?;
    }
    w.bytes(p.caller)?;
    Ok(w.position())
}

/// A decoded directory or map page, borrowing its entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreePage<'a> {
    level: Level,
    version: u64,
    index: u32,
    entries: &'a [u8],
}

impl TreePage<'_> {
    /// The page's level.
    #[must_use]
    pub const fn level(&self) -> Level {
        self.level
    }

    /// The commit that wrote it.
    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Its index in its level.
    #[must_use]
    pub const fn index(&self) -> u32 {
        self.index
    }

    /// The entries it holds.
    #[must_use]
    pub const fn count(&self) -> u32 {
        (self.entries.len() / ENTRY_LEN) as u32
    }

    /// Entry `j`, or `None` past the count.
    #[must_use]
    pub fn entry(&self, j: u32) -> Option<Entry> {
        if j >= self.count() {
            return None;
        }
        Some(entry_at(self.entries, j as usize))
    }
}

/// Decodes and checks page `index` of `level` (`docs/FORMAT.md` section
/// 22, rules 6 and 7), read whole from the physical page that `named`
/// names.
///
/// # Errors
///
/// A [`ShadowError`] at the page naming the first check that failed: the
/// CRC first, then the magic, the version, the index, the count, the
/// reserved bytes, the zeros after the entries, and each entry.
pub fn decode_tree_page<'a>(
    page: &'a [u8],
    level: Level,
    index: u32,
    named: Entry,
    geometry: &Geometry,
) -> Result<TreePage<'a>, ShadowError> {
    let e = |fault| ShadowError::new(level.at(index), fault);
    if page.len() != geometry.page_size() {
        return Err(e(Fault::Length));
    }
    if crc32c(page) != named.crc32c {
        return Err(e(Fault::Crc));
    }
    let trunc = |_: CodecError| e(Fault::Length);
    let mut r = Reader::new(page);
    let magic: [u8; 8] = r.array().map_err(trunc)?;
    let version = r.u64().map_err(trunc)?;
    let stored_index = r.u32().map_err(trunc)?;
    let count = r.u32().map_err(trunc)?;
    let reserved = r.u64().map_err(trunc)?;
    if magic != level.magic() {
        return Err(e(Fault::Magic));
    }
    if version != named.version || version == 0 || version >= VERSION_LIMIT {
        return Err(e(Fault::PageVersion));
    }
    if stored_index != index {
        return Err(e(Fault::Index));
    }
    if geometry.count(level, index) != Some(count) {
        return Err(e(Fault::Count));
    }
    if reserved != 0 {
        return Err(e(Fault::Reserved));
    }
    let entries = r.bytes(ENTRY_LEN * count as usize).map_err(trunc)?;
    if page[r.position()..].iter().any(|&b| b != 0) {
        return Err(e(Fault::Tail));
    }
    for i in 0..count as usize {
        entry_at(entries, i)
            .check(version, geometry.physical)
            .map_err(e)?;
    }
    Ok(TreePage {
        level,
        version,
        index,
        entries,
    })
}

/// Encodes page `index` of `level` into `out` (exactly `page_size` bytes):
/// the header, the entries, zeros to the end. Returns the page's CRC-32C,
/// for the entry that names it.
///
/// # Errors
///
/// [`CodecError::Overflow`] when `out` is not `page_size` bytes, the
/// entries are not the count the geometry gives page `index`, the version
/// is out of range, or an entry fails its checks: whatever this writes,
/// [`decode_tree_page`] accepts.
pub fn encode_tree_page(
    level: Level,
    version: u64,
    index: u32,
    entries: &[Entry],
    geometry: &Geometry,
    out: &mut [u8],
) -> Result<u32, CodecError> {
    let count = geometry.count(level, index).ok_or(CodecError::Overflow)?;
    if out.len() != geometry.page_size()
        || entries.len() != count as usize
        || version == 0
        || version >= VERSION_LIMIT
    {
        return Err(CodecError::Overflow);
    }
    for e in entries {
        e.check(version, geometry.physical)
            .map_err(|_| CodecError::Overflow)?;
    }
    let mut w = Writer::new(out);
    w.bytes(&level.magic())?;
    w.u64(version)?;
    w.u32(index)?;
    w.u32(count)?;
    w.u64(0)?;
    for entry in entries {
        entry.write(&mut w)?;
    }
    let rest = geometry.page_size() - w.position();
    w.zeros(rest)?;
    Ok(crc32c(out))
}

/// What a root reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Reach {
    /// Directory and map pages.
    pub tree_pages: u32,
    /// Data pages.
    pub data_pages: u32,
}

/// Marks physical page `p` in `seen`, failing when it is marked already.
fn mark(seen: &mut [u64], p: u32, at: At) -> Result<(), ShadowError> {
    let word = seen
        .get_mut(p as usize / 64)
        .ok_or(ShadowError::new(at, Fault::Buffer))?;
    let bit = 1u64 << (p % 64);
    if *word & bit != 0 {
        return Err(ShadowError::new(at, Fault::Duplicate));
    }
    *word |= bit;
    Ok(())
}

/// Reads and checks every directory and map page `root` reaches
/// (`docs/FORMAT.md` section 22, rules 6 to 8), marking in `seen` (N bits,
/// zero on entry) every physical page the root names, data pages included.
///
/// `read(physical, buf)` fills `buf` with physical page `physical` and
/// returns whether it read the whole page. `dir_buf` and `map_buf` are
/// `page_size` bytes each. Data pages are not read.
///
/// # Errors
///
/// The first [`ShadowError`]: a failed check, a failed read
/// ([`Fault::Read`]), a page named twice ([`Fault::Duplicate`]), or buffers
/// too small ([`Fault::Buffer`]).
pub fn walk<R>(
    root: &Root<'_>,
    dir_buf: &mut [u8],
    map_buf: &mut [u8],
    seen: &mut [u64],
    mut read: R,
) -> Result<Reach, ShadowError>
where
    R: FnMut(u32, &mut [u8]) -> bool,
{
    let g = root.geometry;
    let ps = g.page_size();
    if dir_buf.len() < ps || map_buf.len() < ps || seen.len() < (g.physical as usize).div_ceil(64) {
        return Err(ShadowError::new(At::Root, Fault::Buffer));
    }
    let dir_buf = &mut dir_buf[..ps];
    let map_buf = &mut map_buf[..ps];
    let mut reach = Reach::default();
    for d in 0..g.dir_pages() {
        let named = root.dir(d).unwrap_or(Entry::UNWRITTEN);
        if !named.written() {
            continue;
        }
        let at = At::Directory(d);
        if !read(named.physical, dir_buf) {
            return Err(ShadowError::new(at, Fault::Read));
        }
        let dir = decode_tree_page(dir_buf, Level::Directory, d, named, &g)?;
        mark(seen, named.physical, at)?;
        reach.tree_pages += 1;
        for k in 0..dir.count() {
            let m_named = dir.entry(k).unwrap_or(Entry::UNWRITTEN);
            if !m_named.written() {
                continue;
            }
            let m = d * g.per_page() + k;
            let at = At::Map(m);
            if !read(m_named.physical, map_buf) {
                return Err(ShadowError::new(at, Fault::Read));
            }
            let map = decode_tree_page(map_buf, Level::Map, m, m_named, &g)?;
            mark(seen, m_named.physical, at)?;
            reach.tree_pages += 1;
            for j in 0..map.count() {
                let data = map.entry(j).unwrap_or(Entry::UNWRITTEN);
                if data.written() {
                    mark(seen, data.physical, at)?;
                    reach.data_pages += 1;
                }
            }
        }
    }
    Ok(reach)
}

/// A shadow region's kind code in table entries and region headers.
pub const KIND: u8 = 4;

/// A decoded kind-4 region header: the fixed part's fields a shadow region
/// uses, its one extent and its root's bytes (not yet decoded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowHeader<'a> {
    /// `p << 32 | seq`.
    pub region_id: u64,
    /// The state is Released (`2`), not Ready (`1`).
    pub released: bool,
    /// `0` zeros, `1` keyed pattern version 1.
    pub fill: u8,
    /// May-ignore flags, kept on every rewrite.
    pub compat_flags: u8,
    /// The region's generation.
    pub region_generation: u64,
    /// The keyed pattern's key (zero with `fill = 0`).
    pub fill_key: [u8; 16],
    /// The one extent, `(offset, length)`.
    pub extent: (u64, u64),
    /// The root's bytes.
    pub root: &'a [u8],
}

/// Decodes a kind-4 region header payload by itself (`docs/FORMAT.md`
/// section 9's checks, in order, for kind 4) for a container of block
/// `2^log2_block`.
///
/// # Errors
///
/// [`Fault::Length`] for a payload of the wrong length or a bad
/// `extent_count` or `object_len`, [`Fault::Reserved`] for a nonzero
/// reserved byte, [`Fault::Geometry`] for a bad extent or block, and
/// [`Fault::Flags`] for any other failed check.
pub fn decode_shadow_header(b: &[u8], log2_block: u8) -> Result<ShadowHeader<'_>, Fault> {
    if !(12..=16).contains(&log2_block) {
        return Err(Fault::Geometry);
    }
    let block = 1u64 << log2_block;
    let mut r = Reader::new(b);
    let trunc = |_: CodecError| Fault::Length;
    let region_id = r.u64().map_err(trunc)?;
    let (kind, state, fill, flags) = (
        r.u8().map_err(trunc)?,
        r.u8().map_err(trunc)?,
        r.u8().map_err(trunc)?,
        r.u8().map_err(trunc)?,
    );
    let compat_flags = r.u8().map_err(trunc)?;
    let log2 = r.u8().map_err(trunc)?;
    let extent_count = r.u16().map_err(trunc)?;
    let region_generation = r.u64().map_err(trunc)?;
    let fill_key: [u8; 16] = r.array().map_err(trunc)?;
    let object_len = r.u32().map_err(trunc)?;
    let reserved = r.bytes(20).map_err(trunc)?;
    if flags != 0 || kind != KIND || !(1..=2).contains(&state) || fill > 1 {
        return Err(Fault::Flags);
    }
    if reserved.iter().any(|&x| x != 0) {
        return Err(Fault::Reserved);
    }
    if log2 != log2_block || region_generation == 0 || (fill == 0 && fill_key != [0; 16]) {
        return Err(Fault::Flags);
    }
    let max = (block as usize) - 128 - ROOT_AT;
    if extent_count != 1
        || (object_len as usize) < root_len(1, 0)
        || object_len as usize > max
        || b.len() != ROOT_AT + object_len as usize
    {
        return Err(Fault::Length);
    }
    let offset = r.u64().map_err(trunc)?;
    let length = r.u64().map_err(trunc)?;
    if length == 0
        || offset % block != 0
        || length % block != 0
        || offset.checked_add(length).is_none()
    {
        return Err(Fault::Geometry);
    }
    let root = r.bytes(object_len as usize).map_err(trunc)?;
    Ok(ShadowHeader {
        region_id,
        released: state == 2,
        fill,
        compat_flags,
        region_generation,
        fill_key,
        extent: (offset, length),
        root,
    })
}

/// Encodes a kind-4 region header payload into the start of `out`: the
/// fixed part, the extent, then `h.root`. Returns its length. On an error
/// `out`'s contents are unspecified.
///
/// # Errors
///
/// [`CodecError::Overflow`] when `out` is too short, or the header is not
/// one [`decode_shadow_header`] accepts.
pub fn encode_shadow_header(
    h: &ShadowHeader<'_>,
    log2_block: u8,
    out: &mut [u8],
) -> Result<usize, CodecError> {
    let object_len = u32::try_from(h.root.len()).map_err(|_| CodecError::Overflow)?;
    let mut w = Writer::new(out);
    w.u64(h.region_id)?;
    w.u8(KIND)?;
    w.u8(if h.released { 2 } else { 1 })?;
    w.u8(h.fill)?;
    w.u8(0)?;
    w.u8(h.compat_flags)?;
    w.u8(log2_block)?;
    w.u16(1)?;
    w.u64(h.region_generation)?;
    w.bytes(&h.fill_key)?;
    w.u32(object_len)?;
    w.zeros(20)?;
    w.u64(h.extent.0)?;
    w.u64(h.extent.1)?;
    w.bytes(h.root)?;
    let n = w.position();
    match decode_shadow_header(&out[..n], log2_block) {
        Ok(_) => Ok(n),
        Err(_) => Err(CodecError::Overflow),
    }
}

/// A kind-4 table entry that passed the entry checks (`docs/FORMAT.md`
/// section 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowEntry {
    /// Sequence number in the page.
    pub seq: u32,
    /// May-ignore flags.
    pub compat_flags: u8,
    /// The region's name.
    pub name: RegionName,
    /// Space-accounting tag.
    pub tag: u32,
    /// Header slot A's offset.
    pub header_a: u64,
    /// Header slot B's offset.
    pub header_b: u64,
    /// The data area's length (also `data_size`).
    pub capacity: u64,
    /// Lowest offset of the footprint.
    pub span_start: u64,
    /// One past the highest.
    pub span_end: u64,
    /// `meta_seq` of the page write that last changed the footprint.
    pub footprint_seq: u64,
}

/// The entry checks of `docs/FORMAT.md` section 8 for a kind-4 entry,
/// in their order. (`RawEntry::check` refuses kind 4: a shadow region
/// has its own entry type until `RegionKind` can name it.)
///
/// # Errors
///
/// [`MetaError`] naming the first rule that fails: `kind` for an entry of
/// another kind, `shadow` for check 12.
pub fn check_entry(raw: &RawEntry, lim: &EntryLimits) -> Result<ShadowEntry, MetaError> {
    raw.check_flags(lim)?;
    if raw.kind != KIND {
        return Err(MetaError::Field("kind"));
    }
    let name = raw.check_shared(lim)?;
    if raw.extent_count != 1 || raw.flags != 0 || raw.capacity == 0 || raw.data_size != raw.capacity
    {
        return Err(MetaError::Field("shadow"));
    }
    if raw.capacity % (1u64 << lim.log2_block) != 0 {
        return Err(MetaError::Unaligned);
    }
    Ok(ShadowEntry {
        seq: raw.seq,
        compat_flags: raw.compat_flags,
        name,
        tag: raw.tag,
        header_a: raw.header_a,
        header_b: raw.header_b,
        capacity: raw.capacity,
        span_start: raw.span_start,
        span_end: raw.span_end,
        footprint_seq: raw.footprint_seq,
    })
}

impl ShadowEntry {
    /// The entry as stored (for writing it into a table page): kind 4,
    /// state Ready, flags 0, one extent, `data_size == capacity`.
    #[must_use]
    pub fn to_raw(&self) -> RawEntry {
        let mut raw = Entry2 {
            seq: self.seq,
            kind: RegionKind::Page,
            flags: 0,
            compat_flags: self.compat_flags,
            name: self.name,
            tag: self.tag,
            extent_count: 1,
            header_a: self.header_a,
            header_b: self.header_b,
            data_size: self.capacity,
            capacity: self.capacity,
            span_start: self.span_start,
            span_end: self.span_end,
            footprint_seq: self.footprint_seq,
        }
        .to_raw();
        raw.kind = KIND;
        raw
    }

    /// What [`prepare`] checks each slot's header against, for the entry
    /// on table page `page` of a container whose table ends at
    /// `table_end`.
    #[must_use]
    pub const fn view(&self, page: u32, table_end: u64) -> EntryView {
        EntryView {
            region_id: ((page as u64) << 32) | self.seq as u64,
            headers: [self.header_a, self.header_b],
            span: (self.span_start, self.span_end),
            capacity: self.capacity,
            table_end,
        }
    }
}

/// The generation every header write of a shadow region takes (commit,
/// accept, release: `docs/FORMAT.md` section 22, "Commit"): one above the
/// highest generation either slot's readable header shows (`other`, the
/// slot not holding the root used, `None` when its header cannot be read),
/// and at least two above the root used's when that root is a twin, so
/// its partner's generation is never written while the twin survives.
/// `None` when that overflows: the write is refused.
#[must_use]
pub const fn next_generation(used: u64, twin: bool, other: Option<u64>) -> Option<u64> {
    let Some(floor) = used.checked_add(twin as u64) else {
        return None;
    };
    let top = match other {
        Some(g) if g > floor => g,
        _ => floor,
    };
    top.checked_add(1)
}

/// Why a slot that verified decides the verdict by itself: its bytes are
/// as written, so it is never treated as damage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalid {
    /// Its header says Released (`HeaderReleased`).
    Released,
    /// Its header names another region, kind or flags than the entry
    /// (`HeaderMismatch`).
    Mismatch,
    /// Its extent is before the table end, outside the entry's span,
    /// overlapping a header block, or not the entry's capacity long
    /// (`ExtentsInvalid`).
    Extents,
    /// Its header or root does not decode, or a page its root reaches,
    /// read with the CRC its entry gives, fails a check other than the CRC
    /// (`HeaderInvalid`): written by a newer release, or by a faulty
    /// writer.
    Undecodable,
}

/// One slot of a shadow region's header pair, as the judge needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootSlot {
    /// `UnsupportedVersion` or `Incompatible`: a newer format.
    Refused,
    /// Verified, but decides the region unavailable (see [`Invalid`]).
    Invalid(Invalid),
    /// Valid, its header agreeing with the entry, its root decoded and
    /// everything it reaches checked.
    Usable {
        /// The root's version.
        version: u64,
        /// The slot's generation.
        generation: u64,
        /// The root is flagged a twin: the slot written at `generation + 1`
        /// holds the same root.
        twin: bool,
    },
    /// Never written.
    Blank,
    /// Its header passes checks 1 to 12 of section 5, but the slot is
    /// damaged: its payload CRC fails, or a page its root reaches fails
    /// its CRC or cannot be read (after a retry).
    Damaged {
        /// The slot's generation.
        generation: u64,
        /// The owner generation of the open that wrote it.
        owner: u64,
        /// The root's version, when the slot itself was `Valid` and only a
        /// page under its root failed.
        version: Option<u64>,
    },
    /// Anything else: an unreadable header, a failed read, a misplaced or
    /// foreign slot.
    Unreadable,
}

/// One side of the pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Slot A.
    A,
    /// Slot B.
    B,
}

/// What a rollback gave up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loss {
    /// The other slot held a later root: it is lost. The number is that
    /// root's version when its root decoded, else one above the root
    /// used's (a lost accept stamp, higher, is named by the number it
    /// skipped: on the safe side).
    Lost(u64),
    /// The other slot's age is unknown: a root of this version may be
    /// lost.
    PossiblyLost(u64),
    /// The other slot held an older root, or is the partner of the root
    /// used (a twin): no
    /// commit is lost, but a copy is damaged.
    NoneLost,
}

/// Why a rollback happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackCause {
    /// The store was not closed cleanly and the damaged slot is the last
    /// write of the open that stopped: most often a commit torn in flight,
    /// never acknowledged. Not a proof: the same bytes result when that
    /// commit was acknowledged and decayed before the stop.
    UncleanStop,
    /// Anything else: treat the lost root as acknowledged.
    Decayed,
}

/// A rollback the open reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rollback {
    /// What it gave up.
    pub loss: Loss,
    /// Why.
    pub cause: RollbackCause,
}

/// Why a shadow region has no root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoRoot {
    /// A slot is of a newer format (`HeaderUnreadable`).
    Refused,
    /// A slot decides it (see [`Invalid`]).
    Invalid(Invalid),
    /// Both usable at one version and one generation (`HeaderUnreadable`).
    Fork,
    /// Two slots whose roots decode differ in their geometry, extent,
    /// region generation, fill or key, or hold one version with different
    /// bytes, or a twin faces a slot at its generation + 1 that holds
    /// another root or bears the twin flag itself (`HeaderInvalid`).
    Disagree,
    /// Neither usable, and neither `Valid` (`HeaderUnreadable`).
    Unreadable,
    /// Neither usable, and one `Valid` with a page under its root damaged
    /// (`HeaderUnreadable`).
    Damaged,
}

/// The judge's verdict on a shadow region's pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootVerdict {
    /// The root to use, and the rollback to report, if any.
    Use {
        /// The slot holding it.
        side: Side,
        /// The rollback, if one is reported.
        rollback: Option<Rollback>,
    },
    /// No root: the region is unavailable.
    Unavailable(NoRoot),
}

/// The version a commit on a root of version `used` takes: one above it.
/// `None` when that reaches `2^63`: the commit is refused.
#[must_use]
pub const fn commit_version(used: u64) -> Option<u64> {
    match used.checked_add(1) {
        Some(v) if v < VERSION_LIMIT => Some(v),
        _ => None,
    }
}

/// The two generations an accept writes (`docs/FORMAT.md` section 22,
/// "Accepting a rollback"): the twin's, from [`next_generation`], and its
/// partner's, one above. `None` when either overflows: the accept is
/// refused before its first write.
#[must_use]
pub const fn accept_generations(used: u64, twin: bool, other: Option<u64>) -> Option<(u64, u64)> {
    let Some(g) = next_generation(used, twin, other) else {
        return None;
    };
    match g.checked_add(1) {
        Some(partner) => Some((g, partner)),
        None => None,
    }
}

/// The version an accepted rollback stamps on the root used: two above
/// the survivor's, and above the number the loss names, so no number a
/// lost root may have held is ever given to another state. `None` when
/// that reaches `2^63`: the accept is refused.
#[must_use]
pub const fn stamp_version(survivor: u64, loss: Loss) -> Option<u64> {
    let Some(two) = survivor.checked_add(2) else {
        return None;
    };
    let v = match loss {
        Loss::Lost(n) | Loss::PossiblyLost(n) => match n.checked_add(1) {
            Some(above) if above > two => above,
            Some(_) => two,
            None => return None,
        },
        Loss::NoneLost => two,
    };
    if v < VERSION_LIMIT { Some(v) } else { None }
}

/// Picks a shadow region's root (`docs/FORMAT.md` section 22, "Choosing
/// the root"). `last_writer` is the volume record's owner generation when
/// the store was not closed cleanly, `None` when it was.
#[must_use]
pub fn judge_roots(a: RootSlot, b: RootSlot, last_writer: Option<u64>) -> RootVerdict {
    use RootSlot::{Damaged, Usable};
    if a == RootSlot::Refused || b == RootSlot::Refused {
        return RootVerdict::Unavailable(NoRoot::Refused);
    }
    for s in [a, b] {
        if let RootSlot::Invalid(why) = s {
            return RootVerdict::Unavailable(NoRoot::Invalid(why));
        }
    }
    let (side, version, generation, twin, other) = match (a, b) {
        (
            Usable {
                version: va,
                generation: ga,
                ..
            },
            Usable {
                version: vb,
                generation: gb,
                ..
            },
        ) => {
            let side = if va != vb {
                if va > vb { Side::A } else { Side::B }
            } else if ga != gb {
                if ga > gb { Side::A } else { Side::B }
            } else {
                return RootVerdict::Unavailable(NoRoot::Fork);
            };
            return RootVerdict::Use {
                side,
                rollback: None,
            };
        }
        (
            Usable {
                version,
                generation,
                twin,
            },
            other,
        ) => (Side::A, version, generation, twin, other),
        (
            other,
            Usable {
                version,
                generation,
                twin,
            },
        ) => (Side::B, version, generation, twin, other),
        (x, y) => {
            let valid = |s: RootSlot| {
                matches!(
                    s,
                    Damaged {
                        version: Some(_),
                        ..
                    }
                )
            };
            let why = if valid(x) || valid(y) {
                NoRoot::Damaged
            } else {
                NoRoot::Unreadable
            };
            return RootVerdict::Unavailable(why);
        }
    };
    let next = version.saturating_add(1);
    let loss = match other {
        Damaged {
            version: Some(v), ..
        } if v > version => Loss::Lost(v),
        Damaged {
            version: Some(_), ..
        } => Loss::NoneLost,
        Damaged { generation: g, .. } if twin && Some(g) == generation.checked_add(1) => {
            Loss::NoneLost
        }
        Damaged { generation: g, .. } if g > generation => Loss::Lost(next),
        Damaged { generation: g, .. } if g < generation => Loss::NoneLost,
        _ => Loss::PossiblyLost(next),
    };
    let cause = match (other, last_writer) {
        (
            Damaged {
                owner,
                version: None,
                ..
            },
            Some(w),
        ) if owner == w => RollbackCause::UncleanStop,
        _ => RollbackCause::Decayed,
    };
    RootVerdict::Use {
        side,
        rollback: Some(Rollback { loss, cause }),
    }
}

/// One slot of a shadow region's header pair, as read ([`prepare`]'s
/// input).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotInput<'a> {
    /// `UnsupportedVersion` or `Incompatible`.
    Refused,
    /// `Blank`.
    Blank,
    /// `BadPayloadCrc`: its header readable.
    Damaged {
        /// The slot's generation.
        generation: u64,
        /// Its `owner_generation`.
        owner: u64,
    },
    /// `Valid`.
    Valid {
        /// The slot's generation.
        generation: u64,
        /// Its `owner_generation`.
        owner: u64,
        /// Its payload.
        payload: &'a [u8],
    },
    /// Any other status (a failed read after its retry, a bad magic or
    /// header CRC, a foreign, misplaced or malformed slot).
    Unreadable,
}

/// What [`prepare`] checks a slot's header against: the region's entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryView {
    /// The region's id.
    pub region_id: u64,
    /// `header_a` and `header_b`: each a block.
    pub headers: [u64; 2],
    /// The entry's span, `[start, end)`.
    pub span: (u64, u64),
    /// The entry's capacity: the extent's length.
    pub capacity: u64,
    /// The end of the table area: no extent before it.
    pub table_end: u64,
}

/// A slot whose root decoded, waiting for its walk.
#[derive(Debug, Clone, Copy)]
struct Decoded<'a> {
    root: Root<'a>,
    bytes: &'a [u8],
    offset: u64,
    generation: u64,
    owner: u64,
    twin: bool,
    /// The header fields both slots carry alike: region generation, fill
    /// and fill key.
    fixed: (u64, u8, [u8; 16]),
}

#[derive(Debug, Clone, Copy)]
enum Prep<'a> {
    Done(RootSlot),
    Root(Decoded<'a>),
}

/// A header pair checked as far as it can be without reading a page:
/// each slot's header decoded and checked against the entry, its root
/// decoded, the two roots compared. [`Prepared::judge`] reads the rest.
#[derive(Debug, Clone, Copy)]
pub struct Prepared<'a> {
    slots: [Prep<'a>; 2],
    decided: Option<NoRoot>,
}

/// Where a root's flags byte lies.
const FLAGS_AT: usize = 25;

/// Whether two roots are one root, apart from the twin flag.
fn same_root(x: &[u8], y: &[u8]) -> bool {
    x.len() == y.len()
        && x.iter()
            .zip(y)
            .enumerate()
            .all(|(i, (p, q))| p == q || (i == FLAGS_AT && (p ^ q) == FLAG_TWIN))
}

/// Checks a shadow region's header pair as far as it can be without
/// reading a page (`docs/FORMAT.md` section 22, "Validating a root",
/// rules 1 to 5, and the comparison of two roots), for a container of
/// block `2^log2_block`.
#[must_use]
pub fn prepare<'a>(
    a: SlotInput<'a>,
    b: SlotInput<'a>,
    entry: &EntryView,
    log2_block: u8,
) -> Prepared<'a> {
    let one = |input: SlotInput<'a>| -> Prep<'a> {
        let done = |s| Prep::Done(s);
        let (generation, owner, payload) = match input {
            SlotInput::Refused => return done(RootSlot::Refused),
            SlotInput::Blank => return done(RootSlot::Blank),
            SlotInput::Unreadable => return done(RootSlot::Unreadable),
            SlotInput::Damaged { generation, owner } => {
                return done(RootSlot::Damaged {
                    generation,
                    owner,
                    version: None,
                });
            }
            SlotInput::Valid {
                generation,
                owner,
                payload,
            } => (generation, owner, payload),
        };
        let invalid = |why| Prep::Done(RootSlot::Invalid(why));
        if payload.get(8) != Some(&KIND) || payload.get(11) != Some(&0) {
            return invalid(Invalid::Mismatch);
        }
        let Ok(h) = decode_shadow_header(payload, log2_block) else {
            return invalid(Invalid::Undecodable);
        };
        if h.region_id != entry.region_id {
            return invalid(Invalid::Mismatch);
        }
        if h.released {
            return invalid(Invalid::Released);
        }
        let (offset, length) = h.extent;
        let end = offset.saturating_add(length);
        let block = 1u64 << log2_block;
        let clear = entry
            .headers
            .iter()
            .all(|&x| end <= x || x.saturating_add(block) <= offset);
        if offset < entry.table_end
            || offset < entry.span.0
            || end > entry.span.1
            || length != entry.capacity
            || !clear
        {
            return invalid(Invalid::Extents);
        }
        let Ok(root) = decode_root(h.root, log2_block, length) else {
            return invalid(Invalid::Undecodable);
        };
        Prep::Root(Decoded {
            root,
            bytes: h.root,
            offset,
            generation,
            owner,
            twin: root.twin(),
            fixed: (h.region_generation, h.fill, h.fill_key),
        })
    };
    let slots = [one(a), one(b)];
    let decided = match slots {
        [Prep::Root(x), Prep::Root(y)] => {
            let shape = |d: &Decoded<'_>| (d.root.geometry(), d.offset, d.fixed);
            let alike = same_root(x.bytes, y.bytes);
            let one_version = x.root.version() == y.root.version();
            // A twin's claim, checked while its partner can be read: the
            // slot one generation above holds the same root.
            let claim = |t: &Decoded<'_>, o: &Decoded<'_>| {
                t.twin && t.generation.checked_add(1) == Some(o.generation)
            };
            // A partner never bears the flag itself.
            let false_twin =
                (claim(&x, &y) && (!alike || y.twin)) || (claim(&y, &x) && (!alike || x.twin));
            (shape(&x) != shape(&y) || (one_version && !alike) || false_twin)
                .then_some(NoRoot::Disagree)
        }
        _ => None,
    };
    Prepared { slots, decided }
}

/// [`Prepared::judge`]'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Judged {
    /// The verdict.
    pub verdict: RootVerdict,
    /// What each slot's root reaches, when it is usable (its pages are
    /// marked in that side's bitmap).
    pub reach: [Option<Reach>; 2],
}

impl Prepared<'_> {
    /// The verdict, when it needs no page read: a slot that is Refused or
    /// decides, or two roots that disagree. [`Prepared::judge`] then needs
    /// no buffers (empty ones do).
    #[must_use]
    pub fn decided(&self) -> Option<NoRoot> {
        let pending = |s: &Prep<'_>| match s {
            Prep::Done(x) => *x,
            Prep::Root(_) => RootSlot::Unreadable,
        };
        let early = judge_roots(pending(&self.slots[0]), pending(&self.slots[1]), None);
        match early {
            RootVerdict::Unavailable(why @ (NoRoot::Refused | NoRoot::Invalid(_))) => Some(why),
            _ => self.decided,
        }
    }

    /// The page buffer length [`Prepared::judge`] needs: the largest page
    /// size of a decoded root (0 when none decoded).
    #[must_use]
    pub fn page_size(&self) -> usize {
        self.roots()
            .map(|d| d.root.geometry().page_size())
            .max()
            .unwrap_or(0)
    }

    /// The bitmap length, in 64-bit words, [`Prepared::judge`] needs for
    /// each side: N bits of the larger decoded root (0 when none decoded).
    /// N comes from the slot's bytes and is bounded only by the entry's
    /// capacity (`capacity / B` bits, 512 MiB near the format's bound): an
    /// engine checks it against the file and its own limits before it
    /// allocates.
    #[must_use]
    pub fn bitmap_words(&self) -> usize {
        self.roots()
            .map(|d| (d.root.geometry().physical() as usize).div_ceil(64))
            .max()
            .unwrap_or(0)
    }

    fn roots(&self) -> impl Iterator<Item = &Decoded<'_>> {
        self.slots.iter().filter_map(|s| match s {
            Prep::Root(d) => Some(d),
            Prep::Done(_) => None,
        })
    }

    /// Judges the pair (`docs/FORMAT.md` section 22): everything each
    /// decoded root reaches read and checked (a failed read retried once),
    /// then [`judge_roots`]. A slot that decides, or two roots that
    /// disagree, decide without a page read.
    ///
    /// `read(offset, buf)` fills `buf` from file offset `offset`: each
    /// slot's pages are read through its own extent. `dir_buf` and
    /// `map_buf` are [`Prepared::page_size`] bytes or more; `seen_a` and
    /// `seen_b` are [`Prepared::bitmap_words`] words or more, and are
    /// zeroed here, then receive the pages each usable root reaches (a
    /// slot that is not usable leaves its bitmap zero). The free set is
    /// what neither marks.
    ///
    /// # Errors
    ///
    /// [`Fault::Buffer`] when a buffer or bitmap is shorter than those
    /// lengths and a page must be read: a caller error, never a verdict on
    /// the region.
    #[allow(clippy::too_many_arguments)]
    pub fn judge<R>(
        &self,
        last_writer: Option<u64>,
        dir_buf: &mut [u8],
        map_buf: &mut [u8],
        seen_a: &mut [u64],
        seen_b: &mut [u64],
        mut read: R,
    ) -> Result<Judged, ShadowError>
    where
        R: FnMut(u64, &mut [u8]) -> bool,
    {
        let mut reach = [None, None];
        if let Some(why) = self.decided() {
            seen_a.fill(0);
            seen_b.fill(0);
            return Ok(Judged {
                verdict: RootVerdict::Unavailable(why),
                reach,
            });
        }
        let (ps, words) = (self.page_size(), self.bitmap_words());
        if dir_buf.len() < ps || map_buf.len() < ps || seen_a.len() < words || seen_b.len() < words
        {
            return Err(ShadowError::new(At::Root, Fault::Buffer));
        }
        seen_a.fill(0);
        seen_b.fill(0);
        let mut status = [RootSlot::Blank; 2];
        for (i, seen) in [seen_a, seen_b].into_iter().enumerate() {
            status[i] = match self.slots[i] {
                Prep::Done(x) => x,
                Prep::Root(d) => {
                    let log2_page = d.root.geometry().log2_page();
                    let walked = walk(&d.root, dir_buf, map_buf, seen, |p, buf| {
                        let at = d.offset + (u64::from(p) << log2_page);
                        read(at, buf) || read(at, buf)
                    });
                    match walked {
                        Ok(r) => {
                            reach[i] = Some(r);
                            RootSlot::Usable {
                                version: d.root.version(),
                                generation: d.generation,
                                twin: d.twin,
                            }
                        }
                        Err(e) if e.fault == Fault::Buffer => return Err(e),
                        Err(e) => {
                            seen.fill(0);
                            match e.fault {
                                Fault::Crc | Fault::Read => RootSlot::Damaged {
                                    generation: d.generation,
                                    owner: d.owner,
                                    version: Some(d.root.version()),
                                },
                                _ => RootSlot::Invalid(Invalid::Undecodable),
                            }
                        }
                    }
                }
            };
        }
        Ok(Judged {
            verdict: judge_roots(status[0], status[1], last_writer),
            reach,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const LOG2_B: u8 = 12;

    fn geo(pages: u32, physical: u32) -> Geometry {
        Geometry::new(pages, physical, LOG2_B, LOG2_B).unwrap()
    }

    #[test]
    fn test_geometry_counts() {
        let g = geo(1000, 3000);
        assert_eq!(g.per_page(), 254);
        assert_eq!(g.map_pages(), 4);
        assert_eq!(g.dir_pages(), 1);
        assert_eq!(g.count(Level::Map, 0), Some(254));
        assert_eq!(g.count(Level::Map, 3), Some(1000 - 3 * 254));
        assert_eq!(g.count(Level::Map, 4), None);
        assert_eq!(g.count(Level::Directory, 0), Some(4));
        assert_eq!(g.count(Level::Directory, 1), None);
        assert_eq!(g.locate(999), Some((0, 3, 999 - 3 * 254)));
        assert_eq!(g.locate(1000), None);
        let pages = 254 * 254 + 1;
        let big = geo(pages, 2 * (pages + 255 + 2) + 3);
        assert_eq!(big.map_pages(), 255);
        assert_eq!(big.dir_pages(), 2);
        assert_eq!(big.locate(254 * 254), Some((1, 0, 0)));
        assert_eq!(big.count(Level::Directory, 1), Some(1));
        assert_eq!(big.count(Level::Map, 254), Some(1));
    }

    #[test]
    fn test_geometry_bounds() {
        assert_eq!(Geometry::new(0, 9, 12, 12), Err(Fault::Geometry));
        assert_eq!(Geometry::new(1, 8, 12, 12), Err(Fault::Geometry));
        assert!(Geometry::new(1, 9, 12, 12).is_ok());
        let pages = 254 * 254 + 1;
        let full = pages + 255 + 2;
        assert_eq!(
            Geometry::new(pages, 2 * full + 2, 12, 12),
            Err(Fault::Geometry)
        );
        assert!(Geometry::new(pages, 2 * full + 3, 12, 12).is_ok());
        assert_eq!(Geometry::new(1, 9, 11, 12), Err(Fault::Geometry));
        assert_eq!(Geometry::new(1, 9, 25, 12), Err(Fault::Geometry));
        assert!(Geometry::new(1, 9, 24, 12).is_ok());
        assert_eq!(Geometry::new(1, u32::MAX, 12, 12), Err(Fault::Geometry));
        assert!(Geometry::new(1, u32::MAX - 1, 12, 12).is_ok());
        assert_eq!(Geometry::new(1, 1 << 31, 13, 12), Err(Fault::Geometry));
        assert!(Geometry::new(1, (1 << 31) - 1, 13, 12).is_ok());
        assert_eq!(Geometry::new(1, 9, 12, 11), Err(Fault::Geometry));
        assert_eq!(Geometry::new(1, 9, 17, 17), Err(Fault::Geometry));
        assert_eq!(caller_capacity(11, 1), None);
        assert_eq!(caller_capacity(17, 1), None);
    }

    fn parts<'a>(g: Geometry, version: u64, dirs: &'a [Entry], caller: &'a [u8]) -> RootParts<'a> {
        RootParts {
            version,
            log_position: Some(77),
            twin: false,
            geometry: g,
            dirs,
            caller,
        }
    }

    fn sample_root(out: &mut [u8], g: &Geometry, version: u64, dirs: &[Entry]) -> usize {
        encode_root(&parts(*g, version, dirs, b"caller"), LOG2_B, out).unwrap()
    }

    /// Encodes a root with `encode_root`'s checks bypassed: the fixed part
    /// and the entries as given, so the decoder's own checks are tested.
    fn raw_root(g: &Geometry, version: u64, dirs: &[Entry], caller: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&version.to_le_bytes());
        b.extend_from_slice(&77u64.to_le_bytes());
        b.extend_from_slice(&g.pages().to_le_bytes());
        b.extend_from_slice(&g.physical().to_le_bytes());
        b.push(g.log2_page());
        b.push(FLAG_LOG_POSITION);
        b.extend_from_slice(&(dirs.len() as u16).to_le_bytes());
        b.extend_from_slice(&(caller.len() as u16).to_le_bytes());
        b.extend_from_slice(&[0, 0]);
        for e in dirs {
            b.extend_from_slice(&e.version.to_le_bytes());
            b.extend_from_slice(&e.physical.to_le_bytes());
            b.extend_from_slice(&e.crc32c.to_le_bytes());
        }
        b.extend_from_slice(caller);
        b
    }

    #[test]
    fn test_root_round_trip() {
        let g = geo(1000, 3000);
        let dirs = [Entry {
            version: 3,
            physical: 9,
            crc32c: 0xABCD,
        }];
        let mut out = [0u8; 256];
        let n = sample_root(&mut out, &g, 5, &dirs);
        assert_eq!(n, root_len(1, 6));
        assert_eq!(&out[..n], &raw_root(&g, 5, &dirs, b"caller")[..]);
        let r = decode_root(&out[..n], LOG2_B, g.data_len()).unwrap();
        assert_eq!(r.version(), 5);
        assert_eq!(r.log_position(), Some(77));
        assert_eq!(r.geometry(), g);
        assert_eq!(r.caller(), b"caller");
        assert_eq!(r.dir(0), Some(dirs[0]));
        assert_eq!(r.dir(1), None);
    }

    #[test]
    fn test_root_checks() {
        let g = geo(1000, 3000);
        let dirs = [Entry::UNWRITTEN];
        let mut out = [0u8; 256];
        let n = sample_root(&mut out, &g, 5, &dirs);
        let fault = |b: &[u8], len: u64| decode_root(b, LOG2_B, len).unwrap_err().fault;
        let mut b = out;
        b[25] = 0x05;
        assert_eq!(fault(&b[..n], g.data_len()), Fault::Flags);
        b[25] = 0x03;
        let twin = decode_root(&b[..n], LOG2_B, g.data_len()).unwrap();
        assert!(twin.twin());
        assert!(!decode_root(&out[..n], LOG2_B, g.data_len()).unwrap().twin());
        let mut p = parts(g, 5, &dirs, b"caller");
        p.twin = true;
        let mut again = [0u8; 256];
        assert_eq!(encode_root(&p, LOG2_B, &mut again), Ok(n));
        assert_eq!(again[..n], b[..n], "the encoder sets the flag");
        let mut b = out;
        b[30] = 1;
        assert_eq!(fault(&b[..n], g.data_len()), Fault::Reserved);
        let mut b = out;
        b[25] = 0;
        assert_eq!(fault(&b[..n], g.data_len()), Fault::LogPosition);
        b[8..16].fill(0);
        assert!(decode_root(&b[..n], LOG2_B, g.data_len()).is_ok());
        let mut b = out;
        b[0..8].fill(0);
        assert_eq!(fault(&b[..n], g.data_len()), Fault::Version);
        b[0..8].copy_from_slice(&VERSION_LIMIT.to_le_bytes());
        assert_eq!(fault(&b[..n], g.data_len()), Fault::Version);
        b[0..8].copy_from_slice(&(VERSION_LIMIT - 1).to_le_bytes());
        assert!(decode_root(&b[..n], LOG2_B, g.data_len()).is_ok());
        assert_eq!(fault(&out[..n], g.data_len() - 4096), Fault::Geometry);
        let mut b = out;
        b[20..24].copy_from_slice(&1002u32.to_le_bytes());
        assert_eq!(fault(&b[..n], 1002 * 4096), Fault::Geometry);
        let mut b = out;
        b[26] = 2;
        assert_eq!(fault(&b[..n], g.data_len()), Fault::DirCount);
        assert_eq!(fault(&out[..n - 1], g.data_len()), Fault::Length);
        assert_eq!(fault(&out[..n + 1], g.data_len()), Fault::Length);
        assert_eq!(fault(&out[..10], g.data_len()), Fault::Length);
    }

    #[test]
    fn test_root_entries_checked_against_its_version() {
        let g = geo(1000, 3000);
        let e = |version, physical, crc32c| Entry {
            version,
            physical,
            crc32c,
        };
        let cases = [
            (e(6, 1, 1), Fault::EntryVersion),
            (e(5, 3000, 1), Fault::Physical),
            (e(0, 1, 0), Fault::Unwritten),
            (e(0, 0, 1), Fault::Unwritten),
        ];
        let mut out = [0u8; 256];
        for (entry, want) in cases {
            let raw = raw_root(&g, 5, &[entry], b"caller");
            let got = decode_root(&raw, LOG2_B, g.data_len()).unwrap_err();
            assert_eq!(got, ShadowError::new(At::Root, want));
            assert_eq!(
                encode_root(&parts(g, 5, &[entry], b"caller"), LOG2_B, &mut out),
                Err(CodecError::Overflow)
            );
        }
        let n = sample_root(&mut out, &g, 5, &[e(5, 2999, 1)]);
        assert!(decode_root(&out[..n], LOG2_B, g.data_len()).is_ok());
    }

    #[test]
    fn test_root_fills_at_most_the_slot() {
        let g = geo(1, 9);
        let room = caller_capacity(LOG2_B, 1).unwrap();
        assert_eq!(room, 4096 - 240 - 16);
        let caller = [7u8; 4096];
        let mut out = [0u8; 4096];
        let dirs = [Entry::UNWRITTEN];
        let n = encode_root(&parts(g, 1, &dirs, &caller[..room]), LOG2_B, &mut out).unwrap();
        assert!(decode_root(&out[..n], LOG2_B, g.data_len()).is_ok());
        assert_eq!(
            encode_root(&parts(g, 1, &dirs, &caller[..room + 1]), LOG2_B, &mut out),
            Err(CodecError::Overflow)
        );
        let raw = raw_root(&g, 1, &dirs, &caller[..room + 1]);
        assert_eq!(
            decode_root(&raw, LOG2_B, g.data_len()).unwrap_err().fault,
            Fault::Length
        );
        assert_eq!(caller_capacity(LOG2_B, 242), None);
        assert_eq!(caller_capacity(LOG2_B, 241), Some(0));
    }

    #[test]
    fn test_encode_root_refuses_what_decode_refuses() {
        let g = geo(1000, 3000);
        let mut out = [0u8; 256];
        let dirs = [Entry::UNWRITTEN];
        let mut p = parts(g, 0, &dirs, &[]);
        p.log_position = None;
        assert_eq!(encode_root(&p, LOG2_B, &mut out), Err(CodecError::Overflow));
        p.version = VERSION_LIMIT;
        assert_eq!(encode_root(&p, LOG2_B, &mut out), Err(CodecError::Overflow));
        p.version = 1;
        assert_eq!(encode_root(&p, 11, &mut out), Err(CodecError::Overflow));
        p.dirs = &[];
        assert_eq!(encode_root(&p, LOG2_B, &mut out), Err(CodecError::Overflow));
        p.dirs = &dirs;
        assert_eq!(
            encode_root(&p, LOG2_B, &mut out[..40]),
            Err(CodecError::Overflow)
        );
        assert_eq!(encode_root(&p, LOG2_B, &mut out), Ok(48));
    }

    fn page(
        g: &Geometry,
        level: Level,
        version: u64,
        index: u32,
        entries: &[Entry],
    ) -> (Vec<u8>, Entry) {
        let mut out = vec![0u8; g.page_size()];
        let crc = encode_tree_page(level, version, index, entries, g, &mut out).unwrap();
        (
            out,
            Entry {
                version,
                physical: 0,
                crc32c: crc,
            },
        )
    }

    /// A page's bytes with its CRC and version taken as they are.
    fn resealed(b: Vec<u8>) -> (Vec<u8>, Entry) {
        let named = Entry {
            version: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            physical: 0,
            crc32c: crc32c(&b),
        };
        (b, named)
    }

    #[test]
    fn test_tree_page_round_trip_and_checks() {
        let g = geo(300, 900);
        let mut entries = vec![Entry::UNWRITTEN; 254];
        entries[3] = Entry {
            version: 4,
            physical: 17,
            crc32c: 99,
        };
        let (p, named) = page(&g, Level::Map, 4, 0, &entries);
        let t = decode_tree_page(&p, Level::Map, 0, named, &g).unwrap();
        assert_eq!(
            (t.level(), t.version(), t.index(), t.count()),
            (Level::Map, 4, 0, 254)
        );
        assert_eq!(t.entry(3), Some(entries[3]));
        assert_eq!(t.entry(254), None);
        let fault = |p: &[u8], level, index, named| {
            decode_tree_page(p, level, index, named, &g).unwrap_err()
        };
        assert_eq!(fault(&p, Level::Directory, 0, named).fault, Fault::Magic);
        assert_eq!(
            fault(&p, Level::Map, 1, named),
            ShadowError::new(At::Map(1), Fault::Index)
        );
        let mut other = named;
        other.version = 5;
        assert_eq!(fault(&p, Level::Map, 0, other).fault, Fault::PageVersion);
        other = named;
        other.crc32c ^= 1;
        assert_eq!(fault(&p, Level::Map, 0, other).fault, Fault::Crc);
        assert_eq!(fault(&p[..100], Level::Map, 0, named).fault, Fault::Length);
        let mut b = p.clone();
        b[20] = 1;
        let (b, n) = resealed(b);
        assert_eq!(fault(&b, Level::Map, 0, n).fault, Fault::Count);
        let mut b = p.clone();
        b[24] = 1;
        let (b, n) = resealed(b);
        assert_eq!(fault(&b, Level::Map, 0, n).fault, Fault::Reserved);
        let mut b = p.clone();
        b[8..16].fill(0);
        let (b, n) = resealed(b);
        assert_eq!(fault(&b, Level::Map, 0, n).fault, Fault::PageVersion);
        let mut b = p.clone();
        b[8..16].copy_from_slice(&VERSION_LIMIT.to_le_bytes());
        let (b, n) = resealed(b);
        assert_eq!(fault(&b, Level::Map, 0, n).fault, Fault::PageVersion);
        let mut b = p.clone();
        b[32 + 3 * 16] = 5;
        let (b, n) = resealed(b);
        assert_eq!(fault(&b, Level::Map, 0, n).fault, Fault::EntryVersion);
        let mut b = p.clone();
        b[32 + 3 * 16 + 8..32 + 3 * 16 + 12].copy_from_slice(&900u32.to_le_bytes());
        let (b, n) = resealed(b);
        assert_eq!(fault(&b, Level::Map, 0, n).fault, Fault::Physical);
        let (last, n) = page(&g, Level::Map, 4, 1, &entries[..300 - 254]);
        assert_eq!(
            decode_tree_page(&last, Level::Map, 1, n, &g)
                .unwrap()
                .count(),
            46
        );
        for at in [4095, 32 + 46 * 16] {
            let mut b = last.clone();
            b[at] = 1;
            let (b, n) = resealed(b);
            assert_eq!(fault(&b, Level::Map, 1, n).fault, Fault::Tail);
        }
    }

    #[test]
    fn test_encode_tree_page_refuses_what_decode_refuses() {
        let g = geo(300, 900);
        let entries = vec![Entry::UNWRITTEN; 254];
        let mut out = vec![0u8; 4096];
        let enc = |level, version, index, entries: &[Entry], out: &mut [u8]| {
            encode_tree_page(level, version, index, entries, &g, out)
        };
        assert_eq!(
            enc(Level::Map, 4, 1, &entries, &mut out),
            Err(CodecError::Overflow)
        );
        assert_eq!(
            enc(Level::Map, 4, 2, &entries[..46], &mut out),
            Err(CodecError::Overflow)
        );
        assert_eq!(
            enc(Level::Map, 0, 0, &entries, &mut out),
            Err(CodecError::Overflow)
        );
        assert_eq!(
            enc(Level::Map, VERSION_LIMIT, 0, &entries, &mut out),
            Err(CodecError::Overflow)
        );
        assert_eq!(
            enc(Level::Map, 4, 0, &entries, &mut out[..4095]),
            Err(CodecError::Overflow)
        );
        let mut bad = entries.clone();
        bad[0] = Entry {
            version: 5,
            physical: 1,
            crc32c: 0,
        };
        assert_eq!(
            enc(Level::Map, 4, 0, &bad, &mut out),
            Err(CodecError::Overflow)
        );
        bad[0] = Entry {
            version: 4,
            physical: 900,
            crc32c: 0,
        };
        assert_eq!(
            enc(Level::Map, 4, 0, &bad, &mut out),
            Err(CodecError::Overflow)
        );
        assert!(enc(Level::Map, 4, 0, &entries, &mut out).is_ok());
    }

    /// A small region on the heap: page `i` at `i * page_size`.
    struct Disk {
        g: Geometry,
        /// The pages written; the rest read as zeros.
        pages: std::collections::BTreeMap<u32, Vec<u8>>,
        /// A page whose reads fail, and how many of its reads fail.
        fail: Option<(u32, u32)>,
        reads: std::cell::Cell<u32>,
    }

    impl Disk {
        fn new(g: Geometry) -> Self {
            Self {
                g,
                pages: std::collections::BTreeMap::new(),
                fail: None,
                reads: std::cell::Cell::new(0),
            }
        }

        fn put(
            &mut self,
            p: u32,
            level: Level,
            version: u64,
            index: u32,
            entries: &[Entry],
        ) -> Entry {
            let mut page = vec![0u8; self.g.page_size()];
            let crc = encode_tree_page(level, version, index, entries, &self.g, &mut page).unwrap();
            let _ = self.pages.insert(p, page);
            Entry {
                version,
                physical: p,
                crc32c: crc,
            }
        }

        fn read(&self, p: u32, buf: &mut [u8]) -> bool {
            if let Some((bad, times)) = self.fail {
                if bad == p && self.reads.get() < times {
                    self.reads.set(self.reads.get() + 1);
                    return false;
                }
            }
            match self.pages.get(&p) {
                Some(page) => buf.copy_from_slice(page),
                None => buf.fill(0),
            }
            true
        }

        fn flip(&mut self, p: u32, at: usize) {
            if let Some(page) = self.pages.get_mut(&p) {
                page[at] ^= 1;
            }
        }

        fn seen(&self) -> Vec<u64> {
            vec![0u64; (self.g.physical() as usize).div_ceil(64)]
        }

        fn walk(&self, root: &Root<'_>) -> Result<(Reach, Vec<u64>), ShadowError> {
            let ps = self.g.page_size();
            let mut a = vec![0u8; ps];
            let mut b = vec![0u8; ps];
            let mut seen = self.seen();
            let reach = walk(root, &mut a, &mut b, &mut seen, |p, buf| self.read(p, buf))?;
            Ok((reach, seen))
        }
    }

    fn data(version: u64, p: u32) -> Entry {
        Entry {
            version,
            physical: p,
            crc32c: 0x1234,
        }
    }

    fn root_bytes(g: &Geometry, version: u64, dirs: &[Entry]) -> Vec<u8> {
        let mut out = vec![0u8; 4096];
        let n = encode_root(
            &RootParts {
                version,
                log_position: None,
                twin: false,
                geometry: *g,
                dirs,
                caller: &[],
            },
            LOG2_B,
            &mut out,
        )
        .unwrap();
        out.truncate(n);
        out
    }

    /// 300 logical pages, 900 physical: two map pages under one directory
    /// page. Version 3: logical 0 at physical 10 (v2), logical 260 at
    /// physical 11 (v3); map 0 at 20, map 1 at 21, directory 0 at 30.
    fn tree(disk: &mut Disk) -> Vec<u8> {
        let mut m0 = vec![Entry::UNWRITTEN; 254];
        m0[0] = data(2, 10);
        let mut m1 = vec![Entry::UNWRITTEN; 46];
        m1[6] = data(3, 11);
        let e0 = disk.put(20, Level::Map, 2, 0, &m0);
        let e1 = disk.put(21, Level::Map, 3, 1, &m1);
        let d0 = disk.put(30, Level::Directory, 3, 0, &[e0, e1]);
        root_bytes(&disk.g, 3, &[d0])
    }

    /// A root's bytes with the twin flag set.
    fn root_twin(r: &[u8]) -> Vec<u8> {
        let mut v = r.to_vec();
        v[FLAGS_AT] |= FLAG_TWIN;
        v
    }

    fn marked(seen: &[u64], n: u32) -> Vec<u32> {
        (0..n)
            .filter(|&p| seen[p as usize / 64] & (1 << (p % 64)) != 0)
            .collect()
    }

    #[test]
    fn test_walk_marks_everything_reached() {
        let g = geo(300, 900);
        let mut disk = Disk::new(g);
        let raw = tree(&mut disk);
        let root = decode_root(&raw, LOG2_B, g.data_len()).unwrap();
        let (reach, seen) = disk.walk(&root).unwrap();
        assert_eq!(
            reach,
            Reach {
                tree_pages: 3,
                data_pages: 2
            }
        );
        assert_eq!(marked(&seen, 900), [10, 11, 20, 21, 30]);
        let mut fresh = Disk::new(g);
        let empty = root_bytes(&g, 1, &[Entry::UNWRITTEN]);
        assert_eq!(empty.len(), 48);
        let root = decode_root(&empty, LOG2_B, g.data_len()).unwrap();
        fresh.fail = Some((0, u32::MAX));
        assert_eq!(fresh.walk(&root).unwrap().0, Reach::default());
    }

    /// Two directory pages: the walk's second directory page, the map
    /// index `d * E + k`, and the last directory page's count.
    #[test]
    fn test_walk_crosses_directory_pages() {
        let pages = 254 * 254 + 300;
        let g = geo(pages, 2 * (pages + 256 + 2) + 3);
        assert_eq!((g.map_pages(), g.dir_pages()), (256, 2));
        let mut disk = Disk::new(g);
        let mut m = vec![Entry::UNWRITTEN; 46];
        m[5] = data(4, 7);
        let map255 = disk.put(100, Level::Map, 4, 254 + 1, &m);
        let mut dir1 = vec![Entry::UNWRITTEN; 2];
        dir1[1] = map255;
        let d1 = disk.put(101, Level::Directory, 4, 1, &dir1);
        let raw = root_bytes(&g, 4, &[Entry::UNWRITTEN, d1]);
        let root = decode_root(&raw, LOG2_B, g.data_len()).unwrap();
        let (reach, seen) = disk.walk(&root).unwrap();
        assert_eq!(reach.tree_pages, 2);
        assert_eq!(reach.data_pages, 1);
        assert_eq!(marked(&seen, g.physical()), [7, 100, 101]);
        assert_eq!(g.locate(255 * 254 + 5), Some((1, 1, 5)));
        dir1.swap(0, 1);
        let d1 = disk.put(101, Level::Directory, 4, 1, &dir1);
        let raw = root_bytes(&g, 4, &[Entry::UNWRITTEN, d1]);
        let root = decode_root(&raw, LOG2_B, g.data_len()).unwrap();
        assert_eq!(
            disk.walk(&root).unwrap_err(),
            ShadowError::new(At::Map(254), Fault::Index)
        );
    }

    #[test]
    fn test_walk_refuses_a_page_named_twice() {
        let g = geo(300, 900);
        let mut disk = Disk::new(g);
        let named_twice = |disk: &mut Disk, m0: &[Entry], m1: Option<&[Entry]>| {
            let e0 = disk.put(20, Level::Map, 2, 0, m0);
            let e1 = m1.map_or(Entry::UNWRITTEN, |m| disk.put(21, Level::Map, 2, 1, m));
            let d0 = disk.put(30, Level::Directory, 2, 0, &[e0, e1]);
            let raw = root_bytes(&disk.g, 2, &[d0]);
            let root = decode_root(&raw, LOG2_B, disk.g.data_len()).unwrap();
            disk.walk(&root).map(|_| ())
        };
        let mut m0 = vec![Entry::UNWRITTEN; 254];
        m0[0] = data(2, 10);
        m0[1] = data(2, 10);
        assert_eq!(
            named_twice(&mut disk, &m0, None),
            Err(ShadowError::new(At::Map(0), Fault::Duplicate))
        );
        m0[1] = data(2, 30);
        assert_eq!(
            named_twice(&mut disk, &m0, None),
            Err(ShadowError::new(At::Map(0), Fault::Duplicate))
        );
        m0[1] = Entry::UNWRITTEN;
        let mut m1 = vec![Entry::UNWRITTEN; 46];
        m1[0] = data(2, 10);
        assert_eq!(
            named_twice(&mut disk, &m0, Some(&m1)),
            Err(ShadowError::new(At::Map(1), Fault::Duplicate))
        );
        m1[0] = data(2, 11);
        assert_eq!(named_twice(&mut disk, &m0, Some(&m1)), Ok(()));
    }

    #[test]
    fn test_walk_fails_on_a_damaged_or_unread_page() {
        let g = geo(300, 900);
        let mut disk = Disk::new(g);
        let raw = tree(&mut disk);
        let root = decode_root(&raw, LOG2_B, g.data_len()).unwrap();
        disk.flip(21, 40);
        assert_eq!(
            disk.walk(&root).unwrap_err(),
            ShadowError::new(At::Map(1), Fault::Crc)
        );
        disk.flip(21, 40);
        disk.fail = Some((30, u32::MAX));
        assert_eq!(
            disk.walk(&root).unwrap_err(),
            ShadowError::new(At::Directory(0), Fault::Read)
        );
        disk.fail = Some((20, u32::MAX));
        assert_eq!(
            disk.walk(&root).unwrap_err(),
            ShadowError::new(At::Map(0), Fault::Read)
        );
        disk.fail = None;
        assert!(disk.walk(&root).is_ok());
    }

    #[test]
    fn test_walk_refuses_small_buffers() {
        let g = geo(300, 900);
        let mut disk = Disk::new(g);
        let raw = tree(&mut disk);
        let root = decode_root(&raw, LOG2_B, g.data_len()).unwrap();
        let mut a = vec![0u8; 4096];
        let mut b = vec![0u8; 4096];
        let mut seen = vec![0u64; 14];
        let err = walk(&root, &mut a, &mut b, &mut seen, |_, _| true).unwrap_err();
        assert_eq!(err, ShadowError::new(At::Root, Fault::Buffer));
        let mut seen = vec![0u64; 15];
        let err = walk(&root, &mut a[..4095], &mut b, &mut seen, |_, _| true).unwrap_err();
        assert_eq!(err.fault, Fault::Buffer);
        let err = walk(&root, &mut a, &mut b[..4095], &mut seen, |_, _| true).unwrap_err();
        assert_eq!(err.fault, Fault::Buffer);
    }

    // The header.

    const ID: u64 = (3 << 32) | 7;
    const AT: u64 = 1 << 20;

    fn header(root: &[u8], extent: (u64, u64)) -> ShadowHeader<'_> {
        ShadowHeader {
            region_id: ID,
            released: false,
            fill: 1,
            compat_flags: 0,
            region_generation: 1,
            fill_key: [9; 16],
            extent,
            root,
        }
    }

    fn payload(h: &ShadowHeader<'_>) -> Vec<u8> {
        let mut out = vec![0u8; 4096];
        let n = encode_shadow_header(h, LOG2_B, &mut out).unwrap();
        out.truncate(n);
        out
    }

    #[test]
    fn test_shadow_header_round_trip_and_checks() {
        let g = geo(300, 900);
        let root = root_bytes(&g, 1, &[Entry::UNWRITTEN]);
        let h = header(&root, (AT, g.data_len()));
        let p = payload(&h);
        assert_eq!(p.len(), ROOT_AT + 48);
        assert_eq!(decode_shadow_header(&p, LOG2_B), Ok(h));
        let fault = |b: &[u8]| decode_shadow_header(b, LOG2_B).unwrap_err();
        let set = |at: usize, v: u8| {
            let mut b = p.clone();
            b[at] = v;
            b
        };
        assert_eq!(fault(&set(8, 3)), Fault::Flags, "kind");
        assert_eq!(fault(&set(9, 3)), Fault::Flags, "state");
        assert_eq!(fault(&set(10, 2)), Fault::Flags, "fill");
        assert_eq!(fault(&set(11, 1)), Fault::Flags, "flags");
        assert_eq!(fault(&set(13, 13)), Fault::Flags, "log2_block");
        assert_eq!(fault(&set(14, 2)), Fault::Length, "extent_count");
        assert_eq!(fault(&set(50, 1)), Fault::Reserved);
        let mut b = p.clone();
        b[16..24].fill(0);
        assert_eq!(fault(&b), Fault::Flags, "region_generation");
        let mut z = h;
        z.fill = 0;
        let mut b = p.clone();
        b[10] = 0;
        assert_eq!(fault(&b), Fault::Flags, "a key with zeros");
        z.fill_key = [0; 16];
        assert!(decode_shadow_header(&payload(&z), LOG2_B).is_ok());
        assert_eq!(fault(&p[..p.len() - 1]), Fault::Length);
        let mut b = p.clone();
        b.push(0);
        assert_eq!(fault(&b), Fault::Length);
        let mut b = p.clone();
        b[40..44].copy_from_slice(&47u32.to_le_bytes());
        b.truncate(ROOT_AT + 47);
        assert_eq!(fault(&b), Fault::Length, "a root shorter than one entry");
        let mut b = p.clone();
        b[64..72].copy_from_slice(&(AT + 512).to_le_bytes());
        assert_eq!(fault(&b), Fault::Geometry);
        let mut b = p.clone();
        b[72..80].fill(0);
        assert_eq!(fault(&b), Fault::Geometry);
        let mut b = p.clone();
        b[64..72].copy_from_slice(&(u64::MAX - 4095).to_le_bytes());
        assert_eq!(fault(&b), Fault::Geometry);
        assert_eq!(decode_shadow_header(&p, 11), Err(Fault::Geometry));
        let mut out = vec![0u8; 4096];
        let mut bad = h;
        bad.fill = 0;
        assert_eq!(
            encode_shadow_header(&bad, LOG2_B, &mut out),
            Err(CodecError::Overflow)
        );
        assert_eq!(
            encode_shadow_header(&h, LOG2_B, &mut out[..100]),
            Err(CodecError::Overflow)
        );
    }

    // The entry.

    fn shadow_raw() -> RawEntry {
        let mut raw = crate::meta2::Entry2 {
            seq: 7,
            kind: crate::meta::RegionKind::Page,
            flags: 0,
            compat_flags: 0,
            name: RegionName::new("pages").unwrap(),
            tag: 0,
            extent_count: 1,
            header_a: AT - 8192,
            header_b: AT - 4096,
            data_size: 900 * 4096,
            capacity: 900 * 4096,
            span_start: AT - 8192,
            span_end: AT + 900 * 4096,
            footprint_seq: 3,
        }
        .to_raw();
        raw.kind = KIND;
        raw
    }

    const LIM: EntryLimits = EntryLimits {
        log2_block: LOG2_B,
        table_end: 65536,
        file_len: 1 << 40,
        page_meta_seq: 9,
    };

    #[test]
    fn test_check_entry() {
        let raw = shadow_raw();
        let e = check_entry(&raw, &LIM).unwrap();
        assert_eq!((e.seq, e.capacity, e.header_b), (7, 900 * 4096, AT - 4096));
        let v = e.view(3, LIM.table_end);
        assert_eq!(v.region_id, ID);
        assert_eq!(v.headers, [AT - 8192, AT - 4096]);
        assert_eq!(v.span, (AT - 8192, AT + 900 * 4096));
        assert!(raw.check(&LIM).is_err(), "the general check refuses kind 4");
        let field = |f: &dyn Fn(&mut RawEntry)| {
            let mut r = shadow_raw();
            f(&mut r);
            check_entry(&r, &LIM).unwrap_err()
        };
        assert_eq!(field(&|r| r.flags = 4), MetaError::Field("flags"));
        assert_eq!(field(&|r| r.kind = 2), MetaError::Field("kind"));
        assert_eq!(field(&|r| r.state = 2), MetaError::Field("state"));
        assert_eq!(field(&|r| r.flags = 1), MetaError::Field("shadow"));
        assert_eq!(field(&|r| r.extent_count = 2), MetaError::Field("shadow"));
        assert_eq!(field(&|r| r.data_size -= 4096), MetaError::Field("shadow"));
        assert_eq!(
            field(&|r| {
                r.capacity = 0;
                r.data_size = 0;
            }),
            MetaError::Field("shadow")
        );
        assert_eq!(
            field(&|r| {
                r.capacity -= 512;
                r.data_size -= 512;
            }),
            MetaError::Unaligned
        );
        assert_eq!(field(&|r| r.header_a = 4096), MetaError::Field("header"));
    }

    #[test]
    fn test_entry_to_raw() {
        let e = check_entry(&shadow_raw(), &LIM).unwrap();
        let raw = e.to_raw();
        assert_eq!(raw, shadow_raw());
        assert_eq!(
            (raw.kind, raw.state, raw.flags, raw.extent_count),
            (KIND, 1, 0, 1)
        );
        assert_eq!(raw.data_size, raw.capacity);
        assert_eq!(check_entry(&raw, &LIM), Ok(e));
    }

    #[test]
    fn test_next_generation() {
        assert_eq!(next_generation(2, false, Some(1)), Some(3));
        assert_eq!(next_generation(2, false, Some(5)), Some(6));
        assert_eq!(next_generation(2, false, None), Some(3));
        assert_eq!(
            next_generation(1, true, None),
            Some(3),
            "the partner's kept"
        );
        assert_eq!(next_generation(1, true, Some(2)), Some(3));
        assert_eq!(next_generation(1, true, Some(3)), Some(4));
        assert_eq!(next_generation(u64::MAX - 2, true, None), Some(u64::MAX));
        assert_eq!(next_generation(u64::MAX - 1, true, None), None);
        assert_eq!(next_generation(u64::MAX - 1, false, None), Some(u64::MAX));
        assert_eq!(next_generation(u64::MAX, false, None), None);
        assert_eq!(next_generation(1, false, Some(u64::MAX)), None);
        assert_eq!(stamp_version(5, Loss::NoneLost), Some(7));
        assert_eq!(stamp_version(5, Loss::Lost(6)), Some(7));
        assert_eq!(stamp_version(5, Loss::PossiblyLost(6)), Some(7));
        assert_eq!(
            stamp_version(5, Loss::Lost(9)),
            Some(10),
            "above a decoded lost root"
        );
        assert_eq!(stamp_version(5, Loss::Lost(u64::MAX)), None);
        assert_eq!(stamp_version(5, Loss::Lost(VERSION_LIMIT - 1)), None);
        assert_eq!(commit_version(5), Some(6));
        assert_eq!(commit_version(VERSION_LIMIT - 2), Some(VERSION_LIMIT - 1));
        assert_eq!(commit_version(VERSION_LIMIT - 1), None);
        assert_eq!(commit_version(u64::MAX), None);
        assert_eq!(accept_generations(1, true, Some(2)), Some((3, 4)));
        assert_eq!(accept_generations(5, false, None), Some((6, 7)));
        assert_eq!(
            accept_generations(u64::MAX - 2, false, None),
            Some((u64::MAX - 1, u64::MAX))
        );
        assert_eq!(
            accept_generations(u64::MAX - 1, false, None),
            None,
            "the partner's"
        );
        assert_eq!(accept_generations(u64::MAX - 1, true, None), None);
        assert_eq!(
            stamp_version(VERSION_LIMIT - 3, Loss::NoneLost),
            Some(VERSION_LIMIT - 1)
        );
        assert_eq!(stamp_version(VERSION_LIMIT - 2, Loss::NoneLost), None);
        assert_eq!(stamp_version(u64::MAX - 1, Loss::NoneLost), None);
    }

    // The judge.

    fn rb(loss: Loss, cause: RollbackCause) -> Option<Rollback> {
        Some(Rollback { loss, cause })
    }

    /// Every slot the judge can be given, with versions and generations
    /// from 1 to 4 and owners 1 and 2.
    fn slots() -> Vec<RootSlot> {
        let mut v = vec![
            RootSlot::Refused,
            RootSlot::Blank,
            RootSlot::Unreadable,
            RootSlot::Invalid(Invalid::Released),
            RootSlot::Invalid(Invalid::Mismatch),
            RootSlot::Invalid(Invalid::Extents),
            RootSlot::Invalid(Invalid::Undecodable),
        ];
        for g in 1..=4 {
            for owner in 1..=2 {
                for version in [None, Some(1), Some(2), Some(3), Some(4)] {
                    v.push(RootSlot::Damaged {
                        generation: g,
                        owner,
                        version,
                    });
                }
            }
            for version in 1..=4 {
                for twin in [false, true] {
                    v.push(RootSlot::Usable {
                        version,
                        generation: g,
                        twin,
                    });
                }
            }
        }
        v
    }

    /// The judge against the table of section 22, written out case by
    /// case, for every pair of slots and every last writer.
    #[test]
    fn test_judge_every_pair() {
        use RootSlot::{Damaged, Usable};
        for a in slots() {
            for b in slots() {
                for last in [None, Some(1), Some(2)] {
                    let got = judge_roots(a, b, last);
                    let want = if a == RootSlot::Refused || b == RootSlot::Refused {
                        RootVerdict::Unavailable(NoRoot::Refused)
                    } else if let RootSlot::Invalid(w) = a {
                        RootVerdict::Unavailable(NoRoot::Invalid(w))
                    } else if let RootSlot::Invalid(w) = b {
                        RootVerdict::Unavailable(NoRoot::Invalid(w))
                    } else {
                        match (a, b) {
                            (
                                Usable {
                                    version: va,
                                    generation: ga,
                                    ..
                                },
                                Usable {
                                    version: vb,
                                    generation: gb,
                                    ..
                                },
                            ) => {
                                if (va, ga) == (vb, gb) {
                                    RootVerdict::Unavailable(NoRoot::Fork)
                                } else {
                                    RootVerdict::Use {
                                        side: if (va, ga) > (vb, gb) {
                                            Side::A
                                        } else {
                                            Side::B
                                        },
                                        rollback: None,
                                    }
                                }
                            }
                            (Usable { .. }, _) | (_, Usable { .. }) => {
                                let (side, s, o) = match a {
                                    Usable { .. } => (Side::A, a, b),
                                    _ => (Side::B, b, a),
                                };
                                let Usable {
                                    version,
                                    generation,
                                    twin,
                                } = s
                                else {
                                    panic!("not usable")
                                };
                                let loss = match o {
                                    Damaged {
                                        version: Some(v), ..
                                    } => {
                                        if v > version {
                                            Loss::Lost(v)
                                        } else {
                                            Loss::NoneLost
                                        }
                                    }
                                    Damaged { generation: g, .. } => {
                                        if twin && g == generation + 1 {
                                            Loss::NoneLost
                                        } else if g > generation {
                                            Loss::Lost(version + 1)
                                        } else if g < generation {
                                            Loss::NoneLost
                                        } else {
                                            Loss::PossiblyLost(version + 1)
                                        }
                                    }
                                    _ => Loss::PossiblyLost(version + 1),
                                };
                                let cause = match o {
                                    Damaged {
                                        owner,
                                        version: None,
                                        ..
                                    } if last == Some(owner) => RollbackCause::UncleanStop,
                                    _ => RollbackCause::Decayed,
                                };
                                RootVerdict::Use {
                                    side,
                                    rollback: rb(loss, cause),
                                }
                            }
                            _ => {
                                let v = |s| {
                                    matches!(
                                        s,
                                        Damaged {
                                            version: Some(_),
                                            ..
                                        }
                                    )
                                };
                                RootVerdict::Unavailable(if v(a) || v(b) {
                                    NoRoot::Damaged
                                } else {
                                    NoRoot::Unreadable
                                })
                            }
                        }
                    };
                    assert_eq!(got, want, "{a:?} {b:?} last writer {last:?}");
                }
            }
        }
    }

    #[test]
    fn test_judge_named_rows() {
        use RollbackCause::{Decayed, UncleanStop};
        let usable = |version, generation, twin| RootSlot::Usable {
            version,
            generation,
            twin,
        };
        let damaged = |generation, owner| RootSlot::Damaged {
            generation,
            owner,
            version: None,
        };
        let uses = |side, rollback| RootVerdict::Use { side, rollback };
        assert_eq!(
            judge_roots(usable(1, 1, true), usable(1, 2, false), None),
            uses(Side::B, None),
            "provisioning writes both slots"
        );
        assert_eq!(
            judge_roots(usable(1, 1, true), damaged(2, 1), None),
            uses(Side::A, rb(Loss::NoneLost, Decayed)),
            "the provisioning partner decayed: nothing lost"
        );
        assert_eq!(
            judge_roots(usable(1, 1, false), damaged(2, 1), None),
            uses(Side::A, rb(Loss::Lost(2), Decayed)),
            "no twin flag: a later commit"
        );
        assert_eq!(
            judge_roots(usable(1, 1, true), damaged(3, 1), None),
            uses(Side::A, rb(Loss::Lost(2), Decayed)),
            "a commit skips the partner's generation"
        );
        assert_eq!(
            judge_roots(usable(1, 1, true), RootSlot::Blank, None),
            uses(Side::A, rb(Loss::PossiblyLost(2), Decayed)),
            "a blank slot is never quiet"
        );
        assert_eq!(
            judge_roots(usable(5, 5, false), damaged(6, 3), Some(3)),
            uses(Side::A, rb(Loss::Lost(6), UncleanStop)),
            "torn by the last writer"
        );
        assert_eq!(
            judge_roots(usable(5, 5, false), damaged(6, 2), Some(3)),
            uses(Side::A, rb(Loss::Lost(6), Decayed)),
            "written by an earlier open: acknowledged"
        );
        let tree = RootSlot::Damaged {
            generation: 6,
            owner: 3,
            version: Some(9),
        };
        assert_eq!(
            judge_roots(usable(5, 5, false), tree, Some(3)),
            uses(Side::A, rb(Loss::Lost(9), Decayed)),
            "a root written whole is never torn: its version named"
        );
        assert_eq!(
            judge_roots(RootSlot::Unreadable, usable(5, 5, false), Some(3)),
            uses(Side::B, rb(Loss::PossiblyLost(6), Decayed)),
            "no owner to tell"
        );
        assert_eq!(
            judge_roots(damaged(4, 3), usable(5, 5, false), Some(3)),
            uses(Side::B, rb(Loss::NoneLost, UncleanStop))
        );
        assert_eq!(
            judge_roots(tree, RootSlot::Unreadable, None),
            RootVerdict::Unavailable(NoRoot::Damaged)
        );
        assert_eq!(
            judge_roots(
                usable(4, 6, false),
                RootSlot::Invalid(Invalid::Released),
                None
            ),
            RootVerdict::Unavailable(NoRoot::Invalid(Invalid::Released))
        );
    }

    // A writer simulated against the judge.

    /// What a slot truly holds: the root last written to it.
    #[derive(Debug, Clone, Copy)]
    struct Held {
        version: u64,
        generation: u64,
        owner: u64,
        twin: bool,
        /// The state the root names (twins name one state).
        state: u64,
        /// The write completed durably (a commit acknowledged).
        acked: bool,
    }

    /// How a slot reads back.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Cond {
        Ok,
        /// Its payload CRC fails, its own header readable.
        Payload,
        /// Torn: the old header (this generation and owner) over new
        /// payload bytes.
        Stale(u64, u64),
        Unreadable,
        /// Zeroed (a trim or an unmapped sector): reads as never written.
        Zeroed,
        /// A page only its root reaches fails its CRC.
        Tree,
    }

    #[derive(Debug, Clone, Copy)]
    struct Sim {
        held: Option<Held>,
        cond: Cond,
    }

    impl Sim {
        fn shown(&self) -> RootSlot {
            let Some(h) = self.held else {
                return RootSlot::Blank;
            };
            match self.cond {
                Cond::Ok => RootSlot::Usable {
                    version: h.version,
                    generation: h.generation,
                    twin: h.twin,
                },
                Cond::Payload => RootSlot::Damaged {
                    generation: h.generation,
                    owner: h.owner,
                    version: None,
                },
                Cond::Stale(generation, owner) => RootSlot::Damaged {
                    generation,
                    owner,
                    version: None,
                },
                Cond::Unreadable => RootSlot::Unreadable,
                Cond::Zeroed => RootSlot::Blank,
                Cond::Tree => RootSlot::Damaged {
                    generation: h.generation,
                    owner: h.owner,
                    version: Some(h.version),
                },
            }
        }

        /// The generation and owner its header shows, if readable.
        fn header(&self) -> Option<(u64, u64)> {
            let h = self.held?;
            match self.cond {
                Cond::Ok | Cond::Payload | Cond::Tree => Some((h.generation, h.owner)),
                Cond::Stale(g, o) => Some((g, o)),
                Cond::Unreadable | Cond::Zeroed => None,
            }
        }
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// One header write by open `owner`: durable, or a crash leaving the
    /// slot as it was or torn three ways. Returns whether it completed.
    fn write_slot(rng: &mut Rng, slot: &mut Sim, mut h: Held, crash: bool) -> bool {
        let before = *slot;
        let outcome = if crash { 1 + rng.below(4) } else { 0 };
        if outcome == 1 {
            return false;
        }
        h.acked = outcome == 0;
        slot.held = Some(h);
        slot.cond = match outcome {
            0 => Cond::Ok,
            2 => Cond::Payload,
            3 => before
                .header()
                .map_or(Cond::Unreadable, |(g, o)| Cond::Stale(g, o)),
            _ => Cond::Unreadable,
        };
        outcome == 0
    }

    /// Checks a verdict against what the slots truly hold.
    fn check_verdict(slots: &[Sim; 2], last: Option<u64>, verdict: RootVerdict, log: &str) {
        // The writer's invariant: a twin's partner generation holds its
        // state, whatever was written since.
        for i in 0..2 {
            if let (Some(t), Some(o)) = (slots[i].held, slots[1 - i].held) {
                if t.twin && o.generation == t.generation + 1 {
                    assert_eq!(
                        (o.state, o.version),
                        (t.state, t.version),
                        "a twin's partner generation reused: {log}"
                    );
                }
                if t.version == o.version {
                    assert_eq!(t.state, o.state, "one version, two states: {log}");
                }
            }
        }
        let shown = [slots[0].shown(), slots[1].shown()];
        let usable = |s: RootSlot| matches!(s, RootSlot::Usable { .. });
        let (side, rollback) = match verdict {
            RootVerdict::Unavailable(why) => {
                assert!(
                    matches!(why, NoRoot::Unreadable | NoRoot::Damaged),
                    "{why:?} from a correct writer: {log}"
                );
                assert!(!usable(shown[0]) && !usable(shown[1]), "{log}");
                return;
            }
            RootVerdict::Use { side, rollback } => (side as usize, rollback),
        };
        let (s, o) = (side, 1 - side);
        let hs = slots[s].held.unwrap();
        assert!(usable(shown[s]), "{log}");
        let Some(r) = rollback else {
            let ho = slots[o].held.unwrap();
            assert!(usable(shown[o]), "{log}");
            assert!(
                (hs.version, hs.generation) > (ho.version, ho.generation),
                "{log}"
            );
            return;
        };
        assert!(!usable(shown[o]), "a usable pair reported: {log}");
        let Some(ho) = slots[o].held else {
            assert!(!matches!(r.loss, Loss::Lost(_)), "{log}");
            return;
        };
        if ho.acked && ho.state != hs.state && ho.version > hs.version {
            // An acknowledged commit is gone: always reported, by its
            // version.
            assert!(
                matches!(r.loss, Loss::Lost(v) | Loss::PossiblyLost(v) if v == ho.version),
                "{r:?} for a lost {ho:?}: {log}"
            );
        }
        if let Loss::Lost(v) = r.loss {
            assert!(
                ho.version > hs.version && v <= ho.version,
                "Lost({v}) for {ho:?} opposite {hs:?}: {log}"
            );
        }
        if slots[o].cond == Cond::Tree {
            assert_eq!(r.cause, RollbackCause::Decayed, "{log}");
        }
        if !ho.acked && slots[o].cond == Cond::Payload && last == Some(ho.owner) {
            assert_eq!(r.cause, RollbackCause::UncleanStop, "{log}");
        }
        if r.cause == RollbackCause::UncleanStop {
            assert_eq!(
                Some(ho.owner),
                last,
                "UncleanStop for a slot the last open did not write: {log}"
            );
            assert!(
                !(ho.acked && slots[o].cond == Cond::Tree),
                "UncleanStop for a whole root: {log}"
            );
        }
    }

    /// Random lives of a region: provisioning, opens, commits, crashes
    /// in every write, decay at any time, accepts and copies; after every
    /// open, the verdict is checked against what the slots truly hold.
    #[test]
    fn test_judge_against_a_simulated_writer() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut opens = 0u32;
        let mut reports = [0u32; 3];
        for _ in 0..3000 {
            let mut owner = 1u64;
            let mut state = 1u64;
            let twin = |version, generation, owner, state| Held {
                version,
                generation,
                owner,
                twin: true,
                state,
                acked: true,
            };
            let pair = |version, owner, state| {
                let mut b = twin(version, 2, owner, state);
                b.twin = false;
                [
                    Sim {
                        held: Some(twin(version, 1, owner, state)),
                        cond: Cond::Ok,
                    },
                    Sim {
                        held: Some(b),
                        cond: Cond::Ok,
                    },
                ]
            };
            let mut slots = pair(1, owner, state);
            let mut last: Option<u64> = None;
            let mut log = String::new();
            for _ in 0..30 {
                // Decay between opens.
                if rng.below(4) == 0 {
                    let i = rng.below(2) as usize;
                    let other = slots[1 - i].held.map(|h| h.state);
                    if slots[i].cond == Cond::Ok {
                        let exclusive = slots[i].held.map(|h| h.state) != other;
                        slots[i].cond = match rng.below(4) {
                            0 => Cond::Payload,
                            1 if exclusive => Cond::Tree,
                            2 => Cond::Zeroed,
                            _ => Cond::Unreadable,
                        };
                        log += &format!(" decay{i}:{:?}", slots[i].cond);
                    }
                }
                owner += 1;
                opens += 1;
                let verdict = judge_roots(slots[0].shown(), slots[1].shown(), last);
                log += &format!(" open{owner}:{verdict:?}");
                check_verdict(&slots, last, verdict, &log);
                let RootVerdict::Use { side, rollback } = verdict else {
                    break;
                };
                let mut u = side as usize;
                let mut other_gen = slots[1 - u].header().map(|(g, _)| g);
                let mut crashed = false;
                if let Some(r) = rollback {
                    reports[match r.loss {
                        Loss::Lost(_) => 0,
                        Loss::PossiblyLost(_) => 1,
                        Loss::NoneLost => 2,
                    }] += 1;
                    let hu = slots[u].held.unwrap();
                    match rng.below(5) {
                        0 => {
                            // Accepted, then copied: a copy carries no rollback.
                            let v = stamp_version(hu.version, r.loss).unwrap();
                            slots = pair(v, owner, hu.state);
                            last = None;
                            log += " copy";
                            continue;
                        }
                        1 => {
                            // Left pending: the open commits nothing.
                            last = (rng.below(2) == 0).then_some(owner);
                            log += " pending";
                            continue;
                        }
                        _ => {
                            let o = 1 - u;
                            let (g, partner) =
                                accept_generations(hu.generation, hu.twin, other_gen).unwrap();
                            let mut stamped = hu;
                            stamped.version = stamp_version(hu.version, r.loss).unwrap();
                            stamped.generation = g;
                            stamped.owner = owner;
                            stamped.twin = true;
                            log += " accept";
                            let crash = rng.below(6) == 0;
                            if !write_slot(&mut rng, &mut slots[o], stamped, crash) {
                                crashed = true;
                            } else {
                                let mut second = stamped;
                                second.generation = partner;
                                second.twin = false;
                                let crash = rng.below(6) == 0;
                                if write_slot(&mut rng, &mut slots[u], second, crash) {
                                    other_gen = Some(g);
                                } else {
                                    crashed = true;
                                }
                            }
                        }
                    }
                }
                let mut commits = if crashed { 0 } else { rng.below(4) };
                while commits > 0 {
                    commits -= 1;
                    if rng.below(8) == 0 {
                        let i = rng.below(2) as usize;
                        if slots[i].cond == Cond::Ok {
                            slots[i].cond = Cond::Payload;
                            log += &format!(" decay{i}:Payload");
                        }
                    }
                    let hu = slots[u].held.unwrap();
                    let o = 1 - u;
                    state += 1;
                    let next = Held {
                        version: commit_version(hu.version).unwrap(),
                        generation: next_generation(hu.generation, hu.twin, other_gen).unwrap(),
                        owner,
                        twin: false,
                        state,
                        acked: true,
                    };
                    let crash = rng.below(5) == 0;
                    log += &format!(" commit{}", next.version);
                    if write_slot(&mut rng, &mut slots[o], next, crash) {
                        other_gen = Some(hu.generation);
                        u = o;
                    } else {
                        crashed = true;
                        break;
                    }
                }
                last = (crashed || rng.below(3) == 0).then_some(owner);
            }
        }
        assert!(opens > 30_000);
        assert!(reports.iter().all(|&n| n > 100), "{reports:?}");
    }

    // Judging a region read from a disk.

    /// A disk read by file offset: the region's data area at `AT`.
    fn read_at(disk: &Disk, at: u64, buf: &mut [u8]) -> bool {
        let ps = disk.g.page_size() as u64;
        if at < AT || (at - AT) % ps != 0 || at - AT >= disk.g.data_len() {
            return false;
        }
        disk.read(((at - AT) / ps) as u32, buf)
    }

    fn entry_for(g: &Geometry) -> EntryView {
        EntryView {
            region_id: ID,
            headers: [AT - 8192, AT - 4096],
            span: (AT - 8192, AT + g.data_len()),
            capacity: g.data_len(),
            table_end: AT - 8192,
        }
    }

    fn judge_entry(
        disk: &Disk,
        entry: &EntryView,
        a: SlotInput<'_>,
        b: SlotInput<'_>,
        last: Option<u64>,
    ) -> (Judged, Vec<u64>, Vec<u64>) {
        let p = prepare(a, b, entry, LOG2_B);
        let mut x = vec![0u8; p.page_size()];
        let mut y = vec![0u8; p.page_size()];
        let mut sa = vec![u64::MAX; p.bitmap_words()];
        let mut sb = vec![u64::MAX; p.bitmap_words()];
        let j = p
            .judge(last, &mut x, &mut y, &mut sa, &mut sb, |at, buf| {
                read_at(disk, at, buf)
            })
            .unwrap();
        (j, sa, sb)
    }

    fn judge_disk(
        disk: &Disk,
        a: SlotInput<'_>,
        b: SlotInput<'_>,
        last: Option<u64>,
    ) -> (Judged, Vec<u64>, Vec<u64>) {
        judge_entry(disk, &entry_for(&disk.g), a, b, last)
    }

    fn valid(generation: u64, payload: &[u8]) -> SlotInput<'_> {
        SlotInput::Valid {
            generation,
            owner: 3,
            payload,
        }
    }

    #[test]
    fn test_judge_region() {
        use RollbackCause::{Decayed, UncleanStop};
        let g = geo(300, 900);
        let len = g.data_len();
        let mut disk = Disk::new(g);
        let rb3 = tree(&mut disk);
        let ra2 = root_bytes(&g, 2, &[Entry::UNWRITTEN]);
        let pa = payload(&header(&ra2, (AT, len)));
        let pb = payload(&header(&rb3, (AT, len)));
        let (j, sa, sb) = judge_disk(&disk, valid(2, &pa), valid(3, &pb), None);
        assert_eq!(
            j.verdict,
            RootVerdict::Use {
                side: Side::B,
                rollback: None
            }
        );
        assert_eq!(j.reach[0], Some(Reach::default()));
        assert_eq!(j.reach[1].map(|r| r.tree_pages), Some(3));
        assert_eq!(marked(&sa, 900), Vec::<u32>::new());
        assert_eq!(marked(&sb, 900), [10, 11, 20, 21, 30]);

        // Twins: one root, the earlier slot flagged.
        let tw3 = root_twin(&rb3);
        let ptw = payload(&header(&tw3, (AT, len)));
        let (j, sa, sb) = judge_disk(&disk, valid(2, &ptw), valid(3, &pb), None);
        assert_eq!(
            j.verdict,
            RootVerdict::Use {
                side: Side::B,
                rollback: None
            }
        );
        assert_eq!(marked(&sa, 900), marked(&sb, 900));
        let (j, _, _) = judge_disk(&disk, valid(2, &ptw), valid(4, &pa), None);
        assert_eq!(
            j.verdict,
            RootVerdict::Use {
                side: Side::A,
                rollback: None
            },
            "a twin facing another root two generations up"
        );
        let (j, _, _) = judge_disk(&disk, valid(2, &ptw), valid(4, &pb), None);
        assert_eq!(
            j.verdict,
            RootVerdict::Use {
                side: Side::B,
                rollback: None
            },
            "a twin whose partner was overwritten later"
        );

        // A twin claim its partner does not bear out, and header fields
        // that differ between the slots, decide.
        let fake = root_twin(&ra2);
        let pfake = payload(&header(&fake, (AT, len)));
        let mut unkeyed = header(&rb3, (AT, len));
        unkeyed.fill = 0;
        unkeyed.fill_key = [0; 16];
        let mut reborn = header(&rb3, (AT, len));
        reborn.region_generation = 2;
        let flagged_partner = payload(&header(&tw3, (AT, len)));
        for (pa_, pb_) in [
            (pfake.clone(), pb.clone()),
            (ptw.clone(), flagged_partner.clone()),
            (pa.clone(), payload(&unkeyed)),
            (pa.clone(), payload(&reborn)),
        ] {
            let (j, _, _) = judge_disk(&disk, valid(2, &pa_), valid(3, &pb_), None);
            assert_eq!(j.verdict, RootVerdict::Unavailable(NoRoot::Disagree));
        }

        // A read that fails once is retried.
        disk.fail = Some((21, 1));
        let (j, _, _) = judge_disk(&disk, valid(2, &pa), valid(3, &pb), None);
        assert_eq!(j.reach[1].map(|r| r.tree_pages), Some(3));
        assert_eq!(disk.reads.get(), 1);

        // One that keeps failing makes the slot damaged: commit 3 lost,
        // decayed (a root written whole was never torn).
        disk.fail = Some((21, u32::MAX));
        let (j, _, sb) = judge_disk(&disk, valid(2, &pa), valid(3, &pb), Some(3));
        assert_eq!(
            j.verdict,
            RootVerdict::Use {
                side: Side::A,
                rollback: rb(Loss::Lost(3), Decayed)
            }
        );
        assert_eq!(j.reach[1], None);
        assert!(sb.iter().all(|&w| w == 0), "a damaged slot's marks kept");
        disk.fail = None;

        // A decayed map page: the same.
        disk.flip(20, 100);
        let (j, _, _) = judge_disk(&disk, valid(2, &pa), valid(3, &pb), None);
        assert_eq!(
            j.verdict,
            RootVerdict::Use {
                side: Side::A,
                rollback: rb(Loss::Lost(3), Decayed)
            }
        );
        disk.flip(20, 100);

        // A page whose CRC matches but whose index is wrong decides.
        let mut m = vec![Entry::UNWRITTEN; 46];
        m[6] = data(3, 11);
        let bad = disk.put(22, Level::Map, 3, 1, &m);
        let d0 = disk.put(31, Level::Directory, 3, 0, &[bad, Entry::UNWRITTEN]);
        let rbad = root_bytes(&g, 3, &[d0]);
        let pbad = payload(&header(&rbad, (AT, len)));
        let (j, _, _) = judge_disk(&disk, valid(2, &pa), valid(3, &pbad), None);
        assert_eq!(
            j.verdict,
            RootVerdict::Unavailable(NoRoot::Invalid(Invalid::Undecodable))
        );

        // Each header a correct writer never writes decides.
        let mut released = header(&rb3, (AT, len));
        released.released = true;
        let mut other = header(&rb3, (AT, len));
        other.region_id = ID + 1;
        let outside = header(&rb3, (AT + 4096, len));
        let short = header(&rb3, (AT, len - 4096));
        let mut broken_root = rb3.clone();
        broken_root[30] = 1;
        let mut broken = pb.clone();
        broken[ROOT_AT..].copy_from_slice(&broken_root);
        let mut kind = pb.clone();
        kind[8] = 3;
        let mut flags = pb.clone();
        flags[11] = 1;
        let mut state = pb.clone();
        state[9] = 3;
        for (p, why) in [
            (payload(&released), Invalid::Released),
            (payload(&other), Invalid::Mismatch),
            (kind, Invalid::Mismatch),
            (flags, Invalid::Mismatch),
            (payload(&outside), Invalid::Extents),
            (payload(&short), Invalid::Extents),
            (broken, Invalid::Undecodable),
            (state, Invalid::Undecodable),
            (vec![0u8; 4], Invalid::Mismatch),
        ] {
            let (j, _, _) = judge_disk(&disk, valid(2, &pa), valid(3, &p), None);
            assert_eq!(j.verdict, RootVerdict::Unavailable(NoRoot::Invalid(why)));
            assert_eq!(j.reach, [None, None], "decided before a page read");
        }

        // An extent over a header block, or before the table end.
        let mut entry = entry_for(&g);
        entry.span.0 = AT - 8192;
        entry.headers = [AT - 8192, AT + 4096];
        let (j, _, _) = judge_entry(&disk, &entry, valid(2, &pa), valid(3, &pb), None);
        assert_eq!(
            j.verdict,
            RootVerdict::Unavailable(NoRoot::Invalid(Invalid::Extents))
        );
        entry.headers = [AT - 8192, AT - 4096];
        entry.table_end = AT + 4096;
        let (j, _, _) = judge_entry(&disk, &entry, valid(2, &pa), valid(3, &pb), None);
        assert_eq!(
            j.verdict,
            RootVerdict::Unavailable(NoRoot::Invalid(Invalid::Extents))
        );

        // Two roots of other geometries, or of one version with other
        // bytes, disagree before a page is read.
        let g2 = Geometry::new(299, 900, LOG2_B, LOG2_B).unwrap();
        let r299 = root_bytes(&g2, 4, &[Entry::UNWRITTEN]);
        let p299 = payload(&header(&r299, (AT, len)));
        let ra3 = root_bytes(&g, 3, &[Entry::UNWRITTEN]);
        let pa3 = payload(&header(&ra3, (AT, len)));
        for p in [&p299, &pa3] {
            let (j, _, _) = judge_disk(&disk, valid(4, p), valid(3, &pb), None);
            assert_eq!(j.verdict, RootVerdict::Unavailable(NoRoot::Disagree));
            assert_eq!(j.reach, [None, None]);
        }

        // The slot statuses that carry no root.
        let (j, _, _) = judge_disk(&disk, SlotInput::Refused, valid(3, &pb), None);
        assert_eq!(j.verdict, RootVerdict::Unavailable(NoRoot::Refused));
        let damaged = SlotInput::Damaged {
            generation: 4,
            owner: 3,
        };
        let (j, _, _) = judge_disk(&disk, damaged, valid(3, &pb), Some(3));
        assert_eq!(
            j.verdict,
            RootVerdict::Use {
                side: Side::B,
                rollback: rb(Loss::Lost(4), UncleanStop)
            }
        );
        let (j, _, _) = judge_disk(&disk, SlotInput::Blank, valid(3, &pb), None);
        assert_eq!(
            j.verdict,
            RootVerdict::Use {
                side: Side::B,
                rollback: rb(Loss::PossiblyLost(4), Decayed)
            }
        );
        let (j, _, _) = judge_disk(&disk, SlotInput::Unreadable, SlotInput::Blank, None);
        assert_eq!(j.verdict, RootVerdict::Unavailable(NoRoot::Unreadable));
    }

    #[test]
    fn test_judge_refuses_small_buffers() {
        let g = geo(300, 900);
        let mut disk = Disk::new(g);
        let rb3 = tree(&mut disk);
        let pb = payload(&header(&rb3, (AT, g.data_len())));
        let p = prepare(SlotInput::Blank, valid(3, &pb), &entry_for(&g), LOG2_B);
        assert_eq!((p.page_size(), p.bitmap_words()), (4096, 15));
        let none = prepare(SlotInput::Blank, SlotInput::Blank, &entry_for(&g), LOG2_B);
        assert_eq!((none.page_size(), none.bitmap_words()), (0, 0));
        assert_eq!(p.decided(), None);
        let refused = prepare(SlotInput::Refused, valid(3, &pb), &entry_for(&g), LOG2_B);
        assert_eq!(refused.decided(), Some(NoRoot::Refused));
        let j = refused
            .judge(None, &mut [], &mut [], &mut [], &mut [], |_, _| false)
            .unwrap();
        assert_eq!(j.verdict, RootVerdict::Unavailable(NoRoot::Refused));
        let mut x = vec![0u8; 4096];
        let mut y = vec![0u8; 4096];
        let mut sa = vec![0u64; 15];
        let mut short = vec![0u64; 14];
        let reader = |at, buf: &mut [u8]| read_at(&disk, at, buf);
        let got = p.judge(None, &mut x, &mut y, &mut sa, &mut short, reader);
        assert_eq!(got.unwrap_err().fault, Fault::Buffer);
        let mut sb = vec![0u64; 15];
        let got = p.judge(None, &mut x[..4095], &mut y, &mut sa, &mut sb, reader);
        assert_eq!(got.unwrap_err().fault, Fault::Buffer);
        let got = p.judge(None, &mut x, &mut y[..4095], &mut sa, &mut sb, reader);
        assert_eq!(got.unwrap_err().fault, Fault::Buffer);
        let got = p.judge(None, &mut x, &mut y, &mut short, &mut sb, reader);
        assert_eq!(got.unwrap_err().fault, Fault::Buffer);
        assert!(
            p.judge(None, &mut x, &mut y, &mut sa, &mut sb, reader)
                .is_ok()
        );
    }
}
