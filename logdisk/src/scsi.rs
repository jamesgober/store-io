//! The disk's answers to SCSI commands (SPC-4, SBC-3).

use crate::disk::{Disk, SECTOR};

/// What a command comes to.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// Done, with these bytes for the initiator.
    Data(Vec<u8>),
    /// Refused or failed: sense key, additional code and its qualifier.
    Sense(u8, u8, u8),
}

const DONE: Reply = Reply::Data(Vec::new());
const BAD_COMMAND: Reply = Reply::Sense(5, 0x20, 0);
const BAD_FIELD: Reply = Reply::Sense(5, 0x24, 0);
const BAD_RANGE: Reply = Reply::Sense(5, 0x21, 0);
/// The log could not be written: nothing after it may count.
const FAILED: Reply = Reply::Sense(4, 0x44, 0);

fn be(b: &[u8]) -> u64 {
    b.iter().fold(0, |n, b| (n << 8) | u64::from(*b))
}

/// First sector and sectors of a command that names a range.
fn range(cdb: &[u8; 16]) -> (u64, u64) {
    match cdb[0] >> 5 {
        // 21 bits of address; a length of 0 means 256.
        0 => (
            be(&cdb[1..4]) & 0x1F_FFFF,
            if cdb[4] == 0 { 256 } else { u64::from(cdb[4]) },
        ),
        1 | 2 => (be(&cdb[2..6]), be(&cdb[7..9])),
        5 => (be(&cdb[2..6]), be(&cdb[6..10])),
        _ => (be(&cdb[2..10]), be(&cdb[10..14])),
    }
}

/// The bytes the command brings: only writes bring any. `None`: it is no
/// write.
#[must_use]
pub fn brings(cdb: &[u8; 16]) -> Option<u64> {
    matches!(cdb[0], 0x0A | 0x2A | 0xAA | 0x8A).then(|| range(cdb).1 * SECTOR as u64)
}

fn inquiry(cdb: &[u8; 16], serial: &str) -> Reply {
    if cdb[1] & 1 == 0 {
        if cdb[2] != 0 {
            return BAD_FIELD;
        }
        // A disk, SPC-4, with command queueing.
        let mut d = vec![0, 0, 6, 0x12, 0, 0, 0, 2];
        d.extend_from_slice(b"STOREIO LOGDISK         0001");
        d[4] = (d.len() - 5) as u8;
        return Reply::Data(d);
    }
    let page: Vec<u8> = match cdb[2] {
        0x00 => vec![0x00, 0x80, 0x83, 0xB0, 0xB1, 0xB2],
        0x80 => serial.as_bytes().to_vec(),
        0x83 => {
            // One designator: the vendor's name and the serial number.
            let id = format!("STOREIO {serial}");
            let mut d = vec![2, 1, 0, id.len() as u8];
            d.extend_from_slice(id.as_bytes());
            d
        }
        // Block limits: a transfer of at most 8 MiB, best 1 MiB.
        0xB0 => {
            let mut d = vec![0; 60];
            d[4..8].copy_from_slice(&((8 << 20) / SECTOR as u32).to_be_bytes());
            d[8..12].copy_from_slice(&((1 << 20) / SECTOR as u32).to_be_bytes());
            d
        }
        // Not a rotating medium.
        0xB1 => {
            let mut d = vec![0; 60];
            d[1] = 1;
            d
        }
        // Fully provisioned: nothing to unmap.
        0xB2 => vec![0; 4],
        _ => return BAD_FIELD,
    };
    let mut d = vec![0, cdb[2], 0, page.len() as u8];
    d.extend(page);
    Reply::Data(d)
}

/// The mode pages: only caching has something to say.
fn modes(cdb: &[u8; 16], disk: &Disk) -> Reply {
    let long = cdb[0] == 0x5A;
    let (control, page) = (cdb[2] >> 6, cdb[2] & 0x3F);
    if !matches!(page, 0x08 | 0x3F) {
        return BAD_FIELD;
    }
    // The write cache is on. As what can be changed: nothing can.
    let mut caching = vec![0; 20];
    caching[0] = 0x08;
    caching[1] = 18;
    caching[2] = if control == 1 { 0 } else { 0x04 };
    let blocks = if cdb[1] & 0x08 == 0 {
        let mut d = (disk.sectors().min(u64::from(u32::MAX)) as u32)
            .to_be_bytes()
            .to_vec();
        d.extend((SECTOR as u32).to_be_bytes());
        d
    } else {
        Vec::new()
    };
    // The device takes writes that ask to be durable (DPOFUA).
    let fua = 0x10;
    let mut d = if long {
        let len = 6 + blocks.len() + caching.len();
        vec![0, len as u8, 0, fua, 0, 0, 0, blocks.len() as u8]
    } else {
        let len = 3 + blocks.len() + caching.len();
        vec![len as u8, 0, fua, blocks.len() as u8]
    };
    d.extend(blocks);
    d.extend(caching);
    Reply::Data(d)
}

fn capacity(disk: &Disk) -> Vec<u8> {
    let mut d = (disk.sectors() - 1).to_be_bytes().to_vec();
    d.extend((SECTOR as u32).to_be_bytes());
    d.resize(32, 0);
    // Eight sectors to a physical block.
    d[13] = 3;
    d
}

/// Performs a command of the disk at LUN 0. `data`: what it brought.
/// `answered`: how many writes the initiator knew to be over when it sent
/// the command, all that a flush covers.
pub fn perform(disk: &mut Disk, serial: &str, cdb: &[u8; 16], data: &[u8], answered: u64) -> Reply {
    if disk.settle(answered).is_err() {
        return FAILED;
    }
    match cdb[0] {
        // Is it ready, start or stop it, reserve or release it.
        0x00 | 0x1B | 0x16 | 0x17 | 0x56 | 0x57 => DONE,
        0x03 => {
            let mut d = vec![0; 18];
            d[0] = 0x70;
            d[7] = 10;
            Reply::Data(d)
        }
        0x12 => inquiry(cdb, serial),
        0x1A | 0x5A => modes(cdb, disk),
        0x25 => {
            let last = (disk.sectors() - 1).min(u64::from(u32::MAX)) as u32;
            let mut d = last.to_be_bytes().to_vec();
            d.extend((SECTOR as u32).to_be_bytes());
            Reply::Data(d)
        }
        0x9E if cdb[1] & 0x1F == 0x10 => Reply::Data(capacity(disk)),
        0xA0 => {
            let mut d = vec![0; 16];
            d[3] = 8;
            Reply::Data(d)
        }
        0x08 | 0x28 | 0xA8 | 0x88 => {
            let (at, count) = range(cdb);
            if !disk.holds(at, count) {
                return BAD_RANGE;
            }
            Reply::Data(disk.read(at, count).to_vec())
        }
        0x0A | 0x2A | 0xAA | 0x8A => {
            let (at, count) = range(cdb);
            if !disk.holds(at, count) {
                return BAD_RANGE;
            }
            if data.len() as u64 != count * SECTOR as u64 {
                return BAD_FIELD;
            }
            let fua = cdb[0] != 0x0A && cdb[1] & 0x08 != 0;
            disk.write(at, data, fua).map_or(FAILED, |()| DONE)
        }
        // Its range is a hint: all is flushed.
        0x35 | 0x91 => disk.flush(answered).map_or(FAILED, |()| DONE),
        // Verify, without data to compare.
        0x2F | 0x8F if cdb[1] & 0x06 == 0 => {
            let (at, count) = range(cdb);
            if disk.holds(at, count) {
                DONE
            } else {
                BAD_RANGE
            }
        }
        _ => BAD_COMMAND,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cdb(b: &[u8]) -> [u8; 16] {
        let mut c = [0; 16];
        c[..b.len()].copy_from_slice(b);
        c
    }

    fn ask(d: &mut Disk, cdb: &[u8; 16], data: &[u8]) -> Reply {
        perform(d, "1", cdb, data, u64::MAX)
    }

    fn disk() -> Disk {
        Disk::new(vec![0; 1000 * SECTOR])
    }

    fn data(r: Reply) -> Vec<u8> {
        match r {
            Reply::Data(d) => d,
            Reply::Sense(..) => panic!("{r:?}"),
        }
    }

    #[test]
    fn test_every_size_of_command_names_its_range() {
        let mut d = disk();
        let sector = |n| vec![n; SECTOR];
        for (n, write, read) in [
            (1, &[0x0A, 0, 0, 7, 1][..], &[0x08, 0, 0, 7, 1][..]),
            (
                2,
                &[0x2A, 0, 0, 0, 1, 7, 0, 0, 1],
                &[0x28, 0, 0, 0, 1, 7, 0, 0, 1],
            ),
            (
                3,
                &[0xAA, 0, 0, 0, 2, 7, 0, 0, 0, 1],
                &[0xA8, 0, 0, 0, 2, 7, 0, 0, 0, 1],
            ),
            (
                4,
                &[0x8A, 8, 0, 0, 0, 0, 0, 0, 3, 7, 0, 0, 0, 1],
                &[0x88, 0, 0, 0, 0, 0, 0, 0, 3, 7, 0, 0, 0, 1],
            ),
        ] {
            assert_eq!(brings(&cdb(write)), Some(512));
            assert_eq!(brings(&cdb(read)), None);
            assert_eq!(ask(&mut d, &cdb(write), &sector(n)), DONE);
            assert_eq!(data(ask(&mut d, &cdb(read), &[])), sector(n));
        }
        assert_eq!((d.counts.writes, d.counts.fua), (4, 1));
        assert_eq!(d.read(0x107, 1), sector(2));
        // Six bytes: a length of 0 is 256.
        assert_eq!(brings(&cdb(&[0x0A, 0, 0, 0, 0])), Some(256 * 512));
    }

    #[test]
    fn test_what_the_disk_cannot_do_is_refused_and_changes_nothing() {
        let mut d = disk();
        // One sector past the end, and less data than said.
        let past = cdb(&[0x2A, 0, 0, 0, 3, 0xE7, 0, 0, 2]);
        assert_eq!(ask(&mut d, &past, &[1; 1024]), BAD_RANGE);
        let end = cdb(&[0x2A, 0, 0, 0, 3, 0xE7, 0, 0, 1]);
        assert_eq!(ask(&mut d, &end, &[1; 511]), BAD_FIELD);
        assert_eq!(d.counts.writes, 0);
        assert_eq!(ask(&mut d, &end, &[1; 512]), DONE);
        // Unmap, write same, persistent reservations.
        for op in [0x42, 0x41, 0x93, 0x5E, 0x5F] {
            assert_eq!(ask(&mut d, &cdb(&[op]), &[]), BAD_COMMAND);
        }
    }

    #[test]
    fn test_the_disk_says_it_has_a_cache_and_takes_durable_writes() {
        let mut d = disk();
        let short = data(ask(&mut d, &cdb(&[0x1A, 0, 0x08, 0, 255]), &[]));
        assert_eq!(short[0] as usize, short.len() - 1);
        assert_eq!((short[2], short[3], short[12], short[14]), (0x10, 8, 8, 4));
        let long = data(ask(&mut d, &cdb(&[0x5A, 8, 0x3F]), &[]));
        assert_eq!(long[1] as usize, long.len() - 2);
        assert_eq!((long[3], long[7], long[8], long[10]), (0x10, 0, 8, 4));
        // It cannot be turned off.
        let change = data(ask(&mut d, &cdb(&[0x5A, 8, 0x48]), &[]));
        assert_eq!(change[10], 0);
        let big = data(ask(&mut d, &cdb(&[0x9E, 0x10]), &[]));
        assert_eq!((be(&big[..8]), be(&big[8..12]), big.len()), (999, 512, 32));
        for page in [0, 0x80, 0x83, 0xB0, 0xB1, 0xB2] {
            let p = data(ask(&mut d, &cdb(&[0x12, 1, page]), &[]));
            assert_eq!((p[1], p[3] as usize), (page, p.len() - 4));
        }
        let id = data(ask(&mut d, &cdb(&[0x12]), &[]));
        assert_eq!((id.len(), id[4]), (36, 31));
    }
}
