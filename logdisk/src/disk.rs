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
/// An entry's flag, not one of `dm-log-writes`: a write the cache took here.
/// It is durable only where it is logged again without this flag, whole or
/// in the parts that nothing durable has since gone over.
///
/// A write that asked to be durable has both flags here: until the initiator
/// has its answer, a cut may lose it and keep a later one.
pub const HELD: u64 = 1 << 16;
/// A flag of ours beside [`FLUSH`]: the flush left writes in the cache,
/// which had no answer yet when it was sent.
pub const LEFT: u64 = 1 << 17;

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
    /// Writes a flush found in the cache and left there: the initiator had
    /// no answer to them yet when it sent the flush.
    pub left: u64,
}

/// A write, or what is left of it, that is not durable.
#[derive(Debug)]
struct Cached {
    /// The number of the write.
    write: u64,
    sector: u64,
    data: Vec<u8>,
    /// It asked to be durable.
    fua: bool,
}

/// A disk in memory, and the log of what was done to it.
///
/// The log is in the order things became durable, as `dm-log-writes` keeps
/// it: a write that asked for it once the initiator has the answer, any other
/// only with the flush after it, a mark at once. So the disk rebuilt up to an entry holds what a
/// power cut there is sure to have kept, and nothing of the cache. What the
/// cache held at any entry is told by the entries marked [`HELD`].
#[derive(Debug)]
pub struct Disk {
    data: Vec<u8>,
    log: Option<Log>,
    /// Written and not durable, in order. The cache, while there is a log.
    cached: Vec<Cached>,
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
            cached: Vec::new(),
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
    /// durable once it is answered ([`Self::settle`]).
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
        if self.log.is_none() || data.is_empty() {
            return Ok(());
        }
        self.cached.push(Cached {
            write: self.counts.writes,
            sector,
            data: data.to_vec(),
            fua,
        });
        self.note(sector, data, if fua { HELD | FUA } else { HELD }, "")
    }

    /// The initiator has the answers of the first `answered` writes: those
    /// that asked to be durable are.
    ///
    /// # Errors
    ///
    /// The log's.
    pub fn settle(&mut self, answered: u64) -> std::io::Result<()> {
        while let Some(at) = self
            .cached
            .iter()
            .position(|c| c.fua && c.write <= answered)
        {
            let now = self.cached.remove(at);
            let to = now.sector + (now.data.len() / SECTOR) as u64;
            self.supersede(at, now.sector, to);
            self.note(now.sector, &now.data, FUA, "")?;
        }
        Ok(())
    }

    /// Sectors `from..to` of the `older` first writes in the cache are gone:
    /// something newer there is durable, and what was cached before it can
    /// never come back.
    fn supersede(&mut self, older: usize, from: u64, to: u64) {
        let newer = self.cached.split_off(older);
        for c in std::mem::take(&mut self.cached) {
            let end = c.sector + (c.data.len() / SECTOR) as u64;
            if end <= from || to <= c.sector {
                self.cached.push(c);
                continue;
            }
            if c.sector < from {
                self.cached.push(Cached {
                    data: c.data[..(from - c.sector) as usize * SECTOR].to_vec(),
                    ..c
                });
            }
            if to < end {
                self.cached.push(Cached {
                    sector: to,
                    data: c.data[(to - c.sector) as usize * SECTOR..].to_vec(),
                    ..c
                });
            }
        }
        self.cached.extend(newer);
    }

    /// The first `answered` writes are durable once this returns: those the
    /// initiator knew to be over when it sent the flush. A real disk owes it
    /// no more, so what else the cache holds stays there, and may be lost.
    ///
    /// # Errors
    ///
    /// The log's.
    pub fn flush(&mut self, answered: u64) -> std::io::Result<()> {
        self.settle(answered)?;
        self.counts.flushes += 1;
        let covered = self.cached.partition_point(|c| c.write <= answered);
        let left = self.cached.split_off(covered);
        self.counts.left += left.len() as u64;
        let flags = if left.is_empty() { FLUSH } else { FLUSH | LEFT };
        for c in std::mem::replace(&mut self.cached, left) {
            self.note(c.sector, &c.data, 0, "")?;
        }
        self.note(0, &[], flags, "")
    }

    /// Marks this place in the log. Of a long name the start is kept. Who
    /// marks it has seen the end of what it waited for, so every write so far
    /// counts as answered.
    ///
    /// # Errors
    ///
    /// The log's.
    pub fn mark(&mut self, name: &str) -> std::io::Result<()> {
        self.settle(self.counts.writes)?;
        let mut end = name.len().min(SECTOR - 33);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        self.note(0, &[], MARK, &name[..end])
    }

    /// Ends the log: what is written from now on is not in it. What the
    /// cache still holds is not either.
    ///
    /// # Errors
    ///
    /// The log's.
    pub fn close_log(&mut self) -> std::io::Result<()> {
        self.settle(self.counts.writes)?;
        self.cached.clear();
        self.log.take().map_or(Ok(()), |mut log| log.close())
    }

    /// Becomes the disk that holds `data`, as large as before, asked
    /// nothing yet. False, and nothing changed, for another size or while
    /// there is a log.
    pub fn show(&mut self, data: Vec<u8>) -> bool {
        if self.log.is_some() || data.len() != self.data.len() {
            return false;
        }
        self.data = data;
        self.counts = Counts::default();
        true
    }

    /// Puts `data` at byte `at`, as if it had always been there. False, and
    /// nothing changed, past the end or while there is a log.
    pub fn put(&mut self, at: u64, data: &[u8]) -> bool {
        let Some(to) = usize::try_from(at)
            .ok()
            .filter(|_| self.log.is_none())
            .and_then(|at| self.data.get_mut(at..at.checked_add(data.len())?))
        else {
            return false;
        };
        to.copy_from_slice(data);
        true
    }

    fn note(&mut self, sector: u64, data: &[u8], flags: u64, name: &str) -> std::io::Result<()> {
        match &mut self.log {
            Some(log) => log.entry(sector, data, flags, name),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The log's entries: where, how many sectors, the flags and the first
    /// byte of the data or the mark's name.
    fn entries(path: &std::path::Path) -> Vec<(u64, u64, u64, String)> {
        let log = std::fs::read(path).unwrap();
        let n = |at: usize| u64::from_le_bytes(log[at..at + 8].try_into().unwrap());
        assert_eq!((n(0), n(8)), (MAGIC, 1));
        let mut at = SECTOR;
        let mut out = Vec::new();
        for _ in 0..n(16) {
            let (sector, count, flags, len) = (n(at), n(at + 8), n(at + 16), n(at + 24) as usize);
            let name = String::from_utf8(log[at + 32..at + 32 + len].to_vec()).unwrap();
            at += SECTOR;
            let first = log.get(at).filter(|_| count > 0);
            out.push((sector, count, flags, first.map_or(name, u8::to_string)));
            at += count as usize * SECTOR;
        }
        assert_eq!(at, log.len());
        out
    }

    fn sectors(byte: u8, count: usize) -> Vec<u8> {
        vec![byte; count * SECTOR]
    }

    #[test]
    fn test_a_cached_write_is_logged_with_its_flush_and_a_durable_one_at_once() {
        let path = std::env::temp_dir().join(format!("sio-logdisk-{}", std::process::id()));
        let mut d = Disk::new(sectors(0, 100));
        d.log_to(File::create(&path).unwrap()).unwrap();
        d.write(10, &sectors(1, 4), false).unwrap();
        d.write(50, &sectors(2, 1), true).unwrap();
        d.mark("before").unwrap();
        // Durable over the middle of a cached write: of that, only the ends
        // are still to come.
        d.write(11, &sectors(3, 2), true).unwrap();
        d.write(10, &sectors(4, 1), false).unwrap();
        d.write(20, &sectors(7, 1), false).unwrap();
        // Sent before the fifth write was answered: that one stays.
        d.flush(4).unwrap();
        d.mark("after").unwrap();
        d.flush(5).unwrap();
        assert_eq!((d.counts.flushes, d.counts.left), (2, 1));
        // Never flushed: never durable.
        d.write(70, &sectors(5, 1), false).unwrap();
        assert!(!d.show(sectors(9, 100)), "it is logged");
        assert!(!d.put(0, &[1]), "it is logged");
        d.close_log().unwrap();
        d.write(71, &sectors(6, 1), true).unwrap();
        let text = |s: &str| s.to_owned();
        assert_eq!(
            entries(&path),
            [
                (10, 4, HELD, text("1")),
                (50, 1, HELD | FUA, text("2")),
                (50, 1, FUA, text("2")),
                (0, 0, MARK, text("before")),
                (11, 2, HELD | FUA, text("3")),
                (10, 1, HELD, text("4")),
                (20, 1, HELD, text("7")),
                // Answered by now, and only over what was older.
                (11, 2, FUA, text("3")),
                (10, 1, 0, text("1")),
                (13, 1, 0, text("1")),
                (10, 1, 0, text("4")),
                (0, 0, FLUSH | LEFT, text("")),
                (0, 0, MARK, text("after")),
                (20, 1, 0, text("7")),
                (0, 0, FLUSH, text("")),
                (70, 1, HELD, text("5")),
            ]
        );
        assert_eq!(d.read(10, 1), sectors(4, 1));
        assert_eq!(d.read(13, 1), sectors(1, 1));
        assert_eq!(d.read(70, 1), sectors(5, 1));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn test_a_durable_write_without_an_answer_is_not_durable_yet() {
        let path = std::env::temp_dir().join(format!("sio-logdisk-fua-{}", std::process::id()));
        let mut d = Disk::new(sectors(0, 100));
        d.log_to(File::create(&path).unwrap()).unwrap();
        d.write(10, &sectors(1, 1), true).unwrap();
        // Newer, in the same place: it stays when the first is durable.
        d.write(10, &sectors(2, 1), false).unwrap();
        d.flush(0).unwrap();
        d.settle(1).unwrap();
        d.flush(2).unwrap();
        d.close_log().unwrap();
        let text = |s: &str| s.to_owned();
        assert_eq!(
            entries(&path),
            [
                (10, 1, HELD | FUA, text("1")),
                (10, 1, HELD, text("2")),
                (0, 0, FLUSH | LEFT, text("")),
                (10, 1, FUA, text("1")),
                (10, 1, 0, text("2")),
                (0, 0, FLUSH, text("")),
            ]
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn test_the_disk_becomes_another_of_its_size() {
        let mut d = Disk::new(sectors(0, 4));
        d.write(0, &sectors(1, 1), false).unwrap();
        assert!(!d.show(sectors(9, 3)) && !d.show(sectors(9, 5)));
        assert_eq!(d.read(0, 1), sectors(1, 1));
        assert!(d.show(sectors(9, 4)));
        assert_eq!(d.counts, Counts::default());
        assert!(d.put(3 * SECTOR as u64, &sectors(7, 1)));
        assert!(!d.put(3 * SECTOR as u64 + 1, &sectors(8, 1)));
        assert!(!d.put(u64::MAX, &[1]));
        assert_eq!(d.read(2, 2), [sectors(9, 1), sectors(7, 1)].concat());
    }
}
