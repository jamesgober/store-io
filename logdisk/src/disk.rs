//! The disk and its log.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};

/// Bytes of a sector, of the disk and of the log.
pub const SECTOR: usize = 512;

/// `dm-log-writes`: the log's first eight bytes.
pub const MAGIC: u64 = 0x006a_7366_7773_6872;
/// An entry's flag: what was written before it is durable.
pub const FLUSH: u64 = 1 << 0;
/// An entry's flag: this write is durable by itself.
pub const FUA: u64 = 1 << 1;
/// An entry's flag: a mark, whose name is in the entry.
pub const MARK: u64 = 1 << 3;

/// A log in the format of `dm-log-writes`: a super block, then for each
/// entry a sector that describes it and the data written.
#[derive(Debug)]
struct Log {
    file: BufWriter<File>,
    entries: u64,
}

impl Log {
    fn entry(&mut self, sector: u64, data: &[u8], flags: u64, name: &str) -> std::io::Result<()> {
        let mut head = [0; SECTOR];
        head[..8].copy_from_slice(&sector.to_le_bytes());
        head[8..16].copy_from_slice(&((data.len() / SECTOR) as u64).to_le_bytes());
        head[16..24].copy_from_slice(&flags.to_le_bytes());
        head[24..32].copy_from_slice(&(name.len() as u64).to_le_bytes());
        head[32..32 + name.len()].copy_from_slice(name.as_bytes());
        self.file.write_all(&head)?;
        self.file.write_all(data)?;
        self.entries += 1;
        Ok(())
    }

    /// Writes the super block, with the entries there are.
    fn close(&mut self) -> std::io::Result<()> {
        let mut sup = [0; SECTOR];
        sup[..8].copy_from_slice(&MAGIC.to_le_bytes());
        sup[8..16].copy_from_slice(&1u64.to_le_bytes());
        sup[16..24].copy_from_slice(&self.entries.to_le_bytes());
        sup[24..28].copy_from_slice(&(SECTOR as u32).to_le_bytes());
        let _at = self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&sup)?;
        let _end = self.file.seek(SeekFrom::End(0))?;
        self.file.flush()
    }
}

/// How often the disk was asked what.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Reads.
    pub reads: u64,
    /// Writes.
    pub writes: u64,
    /// Of these, the ones that asked to be durable by themselves.
    pub fua: u64,
    /// Bytes written.
    pub written: u64,
    /// Flushes.
    pub flushes: u64,
}

/// A disk in memory, and the log of what was done to it.
#[derive(Debug)]
pub struct Disk {
    data: Vec<u8>,
    log: Option<Log>,
    /// What it was asked.
    pub counts: Counts,
}

impl Disk {
    /// A disk that holds `data`, whole sectors of it.
    ///
    /// # Panics
    ///
    /// If `data` ends within a sector.
    #[must_use]
    pub fn new(data: Vec<u8>) -> Self {
        assert_eq!(data.len() % SECTOR, 0);
        Self {
            data,
            log: None,
            counts: Counts::default(),
        }
    }

    /// Logs into `file`, an empty one, from now on.
    ///
    /// # Errors
    ///
    /// The file's.
    pub fn log_to(&mut self, file: File) -> std::io::Result<()> {
        let mut log = Log {
            file: BufWriter::with_capacity(1 << 20, file),
            entries: 0,
        };
        log.close()?;
        self.log = Some(log);
        Ok(())
    }

    /// Sectors of the disk.
    #[must_use]
    pub fn sectors(&self) -> u64 {
        (self.data.len() / SECTOR) as u64
    }

    /// Whether `count` sectors from `sector` are all on the disk.
    #[must_use]
    pub fn holds(&self, sector: u64, count: u64) -> bool {
        sector
            .checked_add(count)
            .is_some_and(|end| end <= self.sectors())
    }

    /// `count` sectors from `sector`, which [`Self::holds`].
    pub fn read(&mut self, sector: u64, count: u64) -> &[u8] {
        self.counts.reads += 1;
        let at = sector as usize * SECTOR;
        &self.data[at..at + count as usize * SECTOR]
    }

    /// Writes `data`, whole sectors the disk [`Self::holds`]. `fua`: it is
    /// durable once this returns.
    ///
    /// # Errors
    ///
    /// The log's.
    pub fn write(&mut self, sector: u64, data: &[u8], fua: bool) -> std::io::Result<()> {
        self.counts.writes += 1;
        self.counts.fua += u64::from(fua);
        self.counts.written += data.len() as u64;
        let at = sector as usize * SECTOR;
        self.data[at..at + data.len()].copy_from_slice(data);
        self.note(sector, data, if fua { FUA } else { 0 }, "")
    }

    /// Everything written is durable once this returns.
    ///
    /// # Errors
    ///
    /// The log's.
    pub fn flush(&mut self) -> std::io::Result<()> {
        self.counts.flushes += 1;
        self.note(0, &[], FLUSH, "")
    }

    /// Marks this place in the log. Of a long name the start is kept.
    ///
    /// # Errors
    ///
    /// The log's.
    pub fn mark(&mut self, name: &str) -> std::io::Result<()> {
        let mut end = name.len().min(SECTOR - 33);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        self.note(0, &[], MARK, &name[..end])
    }

    /// Makes the log so far readable.
    ///
    /// # Errors
    ///
    /// The log's.
    pub fn close_log(&mut self) -> std::io::Result<()> {
        self.log.as_mut().map_or(Ok(()), Log::close)
    }

    fn note(&mut self, sector: u64, data: &[u8], flags: u64, name: &str) -> std::io::Result<()> {
        match &mut self.log {
            Some(log) => log.entry(sector, data, flags, name),
            None => Ok(()),
        }
    }
}
