//! How a region is provisioned (v0.5 E4 C10), and a shadow region
//! (V10c1).

use store_io_core::error::{Error, ErrorContext, NotWrittenCause};
use store_io_format::shadow::{
    ENTRY_LEN, Geometry, MAX_LOG2_PAGE, PAGE_HEADER_LEN, caller_capacity,
};

/// A region's size, and the most it may ever grow to.
///
/// ```
/// use store_io_engine::RegionOptions;
///
/// // 64 MiB now, never more than 1 GiB: one extent of 1 GiB, so the
/// // region grows to its cap without new space or a second extent.
/// let opts = RegionOptions::default().size(64 << 20).max_size(1 << 30);
/// assert!(opts.validate().is_ok());
/// assert!(RegionOptions::default().size(2).max_size(1).validate().is_err());
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegionOptions {
    size: u64,
    max_size: Option<u64>,
}

impl RegionOptions {
    /// The data size to provision, in bytes (rounded up to the block; a
    /// page or append region holds at least one block).
    #[must_use]
    pub const fn size(mut self, bytes: u64) -> Self {
        self.size = bytes;
        self
    }

    /// The most the region may ever grow to, in bytes (rounded up to the
    /// block). Container format 2 only: the region is placed as one extent
    /// of this capacity (its space held from the start, charged to its tag)
    /// and grows within it, one run, with no new space; growth past it is
    /// `NoSpace(RegionLimit)`. Without it a region grows by new extents
    /// while the container has room.
    ///
    /// The space past the size is allocated, not written, where the system
    /// can (Linux); on Windows and macOS it is written at provisioning (a
    /// 64 GiB cap is a 64 GiB write, during which other provisioning and
    /// space reports wait), and each growth within it writes its range
    /// again (as everywhere).
    #[must_use]
    pub const fn max_size(mut self, bytes: u64) -> Self {
        self.max_size = Some(bytes);
        self
    }

    /// The data size asked for.
    #[must_use]
    pub const fn size_bytes(&self) -> u64 {
        self.size
    }

    /// The cap asked for, if any.
    #[must_use]
    pub const fn max_size_bytes(&self) -> Option<u64> {
        self.max_size
    }

    /// Checks the options alone (no store needed).
    ///
    /// # Errors
    ///
    /// `NotWritten(InvalidOptions)` for a cap below the size.
    pub fn validate(&self) -> Result<(), Error> {
        match self.max_size {
            Some(cap) if cap < self.size => Err(Error::NotWritten {
                cause: NotWrittenCause::InvalidOptions,
                ctx: ErrorContext::default(),
            }),
            _ => Ok(()),
        }
    }
}

/// How a shadow region is provisioned (`docs/FORMAT.md` section 22): its
/// logical pages, their size, and the spare physical pages beside them.
///
/// The region's data area is N physical pages of `page_size` bytes, where
/// N is the larger of `pages + reserve + 3(M + D)` and the format's
/// least, `2(pages + M + D) + 3` (M map pages, D directory pages). Every
/// one of them is written with the store's fill pattern at provisioning:
/// with the default reserve, about three times the logical size.
///
/// ```
/// use store_io_engine::ShadowOptions;
///
/// // 1,000 logical pages of the store's block size, with the default
/// // reserve (twice the pages).
/// let opts = ShadowOptions::new(1000);
/// assert_eq!(opts.pages_count(), 1000);
/// assert_eq!(opts.reserve_pages(), None);
/// let big = ShadowOptions::new(10).page_size(64 << 10).reserve(5);
/// assert_eq!(big.page_size_bytes(), Some(64 << 10));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShadowOptions {
    pages: u32,
    page_size: Option<u32>,
    reserve: Option<u32>,
}

impl ShadowOptions {
    /// `pages` logical pages of the store's block size, with the default
    /// reserve.
    #[must_use]
    pub const fn new(pages: u32) -> Self {
        Self {
            pages,
            page_size: None,
            reserve: None,
        }
    }

    /// The logical pages (at least 1).
    #[must_use]
    pub const fn pages(mut self, pages: u32) -> Self {
        self.pages = pages;
        self
    }

    /// The page size in bytes: a power of two from the store's block size
    /// up to the store's largest single device write (`max_io`), so a page
    /// is one write. Default: the block size. A container reopened with a
    /// smaller `max_io` writes such pages in pieces: safe, since every
    /// page goes to a free physical page and its CRC is checked at each
    /// read (a torn page is never named by a durable root).
    #[must_use]
    pub const fn page_size(mut self, bytes: u32) -> Self {
        self.page_size = Some(bytes);
        self
    }

    /// Spare physical pages beyond the logical ones and the tree's,
    /// room for the pages a commit writes while the previous root still
    /// holds the old ones. Default: twice `pages`, which lets any one
    /// commit rewrite every page. Fewer is allowed down to the format's
    /// least, which always leaves room for a commit of one page.
    #[must_use]
    pub const fn reserve(mut self, pages: u32) -> Self {
        self.reserve = Some(pages);
        self
    }

    /// The logical pages asked for.
    #[must_use]
    pub const fn pages_count(&self) -> u32 {
        self.pages
    }

    /// The page size asked for, if any.
    #[must_use]
    pub const fn page_size_bytes(&self) -> Option<u32> {
        self.page_size
    }

    /// The reserve asked for, if any.
    #[must_use]
    pub const fn reserve_pages(&self) -> Option<u32> {
        self.reserve
    }

    /// The region's geometry in a store of block `2^log2_block` whose
    /// largest single write is `max_page` bytes.
    ///
    /// # Errors
    ///
    /// `NotWritten(InvalidOptions)` for no pages, or a page size that is
    /// not a power of two from the block to `max_page` (and 16 MiB);
    /// `NotWritten(TooLarge)` when the physical pages do not fit the
    /// format (N past `u32`, the data area past section 10's capacity
    /// bound, or more directory pages than the root holds).
    pub(crate) fn geometry(&self, log2_block: u8, max_page: usize) -> Result<Geometry, Error> {
        let err = |cause| Error::NotWritten {
            cause,
            ctx: ErrorContext::default(),
        };
        let block = 1u64 << log2_block;
        let size = self.page_size.map_or(block, u64::from);
        if self.pages == 0
            || !size.is_power_of_two()
            || size < block
            || size > max_page as u64
            || size > 1 << MAX_LOG2_PAGE
        {
            return Err(err(NotWrittenCause::InvalidOptions));
        }
        let per = (size - PAGE_HEADER_LEN as u64) / ENTRY_LEN as u64;
        let pages = u64::from(self.pages);
        let map = pages.div_ceil(per);
        let tree = map + map.div_ceil(per);
        let reserve = self.reserve.map_or(2 * pages, u64::from);
        let n = (pages + reserve + 3 * tree).max(2 * (pages + tree) + 3);
        let n = u32::try_from(n).map_err(|_| err(NotWrittenCause::TooLarge))?;
        let g = Geometry::new(self.pages, n, size.trailing_zeros() as u8, log2_block)
            .map_err(|_| err(NotWrittenCause::TooLarge))?;
        if caller_capacity(log2_block, g.dir_pages()).is_none() {
            return Err(err(NotWrittenCause::TooLarge));
        }
        Ok(g)
    }
}
