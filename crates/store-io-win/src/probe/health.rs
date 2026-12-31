//! Looks at the health of the drives under a store while it is open
//! (DUR-04).

use store_io_core::evidence::Tri;
use store_io_platform::{HealthLook, HealthReader, RawResult};

use super::storage::{self, NvmeQuery};
use super::{nvme, nvme_query};
use crate::file::WinFile;
use crate::sys::{self, Handle};

/// A drive under a file, opened with no access rights, which is enough for
/// the queries below.
struct Drive(Handle);

/// Asks the drive for its NVMe health log and whether it reports a volatile
/// write cache.
impl HealthReader for Drive {
    fn look(&mut self) -> RawResult<HealthLook> {
        look_at(&self.0)
    }
}

fn look_at(drive: &Handle) -> RawResult<HealthLook> {
    let failed = backup_failed(drive)?;
    // Asked only where it matters: what a flush is worth now.
    let cache = match failed {
        Tri::Yes => super::nvme_controller(drive).map_or(Tri::Unknown, |c| {
            if c.vwc_present { Tri::Yes } else { Tri::No }
        }),
        _ => Tri::Unknown,
    };
    Ok(HealthLook::new(failed, cache))
}

/// Whether the drive's NVMe health log says that the backup of its volatile
/// memory has failed.
pub(super) fn backup_failed(drive: &Handle) -> RawResult<Tri> {
    let log = nvme_query(
        drive,
        NvmeQuery::LogPage {
            lid: storage::NVME_LOG_HEALTH,
        },
        512,
    )?;
    Ok(backup_failed_in(log.as_ref().map(|(data, _)| &data[..])))
}

/// What a health log says of that: critical warning, bit 4 alone.
fn backup_failed_in(log: Option<&[u8]>) -> Tri {
    match log.and_then(nvme::parse_health_critical_warning) {
        Some(cw) if cw & 0x10 != 0 => Tri::Yes,
        Some(_) => Tri::No,
        None => Tri::Unknown,
    }
}

/// What asks the drives under `file`, one each; empty where they cannot all
/// be named.
pub(crate) fn readers(file: &WinFile) -> RawResult<Vec<Box<dyn HealthReader>>> {
    let Some(root) = super::mount_root(file) else {
        return Ok(Vec::new());
    };
    let Some((disks, true)) = super::disks_under(&root) else {
        return Ok(Vec::new());
    };
    let mut readers: Vec<Box<dyn HealthReader>> = Vec::with_capacity(disks.len());
    for n in disks {
        let drive = sys::open_device(&storage::physical_drive_name(n), 0)?;
        readers.push(Box::new(Drive(drive)));
    }
    Ok(readers)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn test_only_bit_4_of_the_log_says_the_backup_failed() {
        for cw in 0..=u8::MAX {
            let mut log = [0xFF; 512];
            log[0] = cw;
            let want = if cw & 0x10 == 0 { Tri::No } else { Tri::Yes };
            assert_eq!(backup_failed_in(Some(&log)), want, "{cw:#x}");
        }
        assert_eq!(backup_failed_in(Some(&[])), Tri::Unknown);
        assert_eq!(backup_failed_in(None), Tri::Unknown);
    }

    /// On this machine's own disk: a look says what the probe said, as often
    /// as it is asked.
    #[test]
    fn test_a_look_agrees_with_the_probe() {
        use store_io_platform::{FileMode, FileName, Platform};
        let p = crate::WinPlatform::default();
        let base = std::env::temp_dir().join(format!("sio-win-look-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("f"), [0; 4096]).unwrap();
        let dir = p.open_dir(&base, false).unwrap();
        let name = FileName::new("f").unwrap();
        let file = p.open_file(&dir, &name, FileMode::ReadOnly).unwrap();
        let probed = p.probe(&dir, &file).unwrap().device.backup_failed;
        let mut readers = p.health_readers(&dir, &file).unwrap();
        assert_eq!(readers.len(), 1);
        for _ in 0..3 {
            let look = readers[0].look();
            if probed == Tri::Unknown {
                assert!(look.is_err() || look.unwrap().backup_failed == Tri::Unknown);
            } else {
                assert_eq!(look.unwrap().backup_failed, probed);
            }
        }
        let clock = p.sleep_clock().unwrap();
        assert!(clock() >= 1_000_000);
        drop((readers, file, dir));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
