//! Looks at the health of the drives under a store while it is open
//! (DUR-04).

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;

use store_io_core::error::{OsError, OsErrorSource};
use store_io_core::evidence::Tri;
use store_io_platform::{HealthLook, HealthReader, RawResult};

use super::block;
use crate::dir::PosixDir;
use crate::file::PosixFile;

/// The device node of an NVMe drive under a file.
struct Drive {
    node: File,
    id: Option<u128>,
}

/// The number the kernel gave the disk at the sysfs node `leaf` when it came
/// (`diskseq`, from 5.15 on): no other disk gets it until the next start,
/// while a device number and a name are used again.
fn id_of(leaf: &Path) -> Option<u128> {
    block::read_sysfs(&leaf.join("diskseq"))?.parse().ok()
}

/// Asks the drive for its health log and whether it reports a volatile
/// write cache.
impl HealthReader for Drive {
    fn look(&mut self) -> RawResult<HealthLook> {
        look_at(&self.node)
    }

    fn drive(&self) -> Option<u128> {
        self.id
    }
}

fn look_at(node: &File) -> RawResult<HealthLook> {
    let fd = node.as_raw_fd();
    let failed = block::nvme_backup_failed(fd)?;
    // Asked only where it matters: what a flush is worth now.
    let cache = match failed {
        Tri::Yes => block::nvme_controller(fd).map_or(Tri::Unknown, |c| {
            if c.vwc & 1 != 0 { Tri::Yes } else { Tri::No }
        }),
        _ => Tri::Unknown,
    };
    Ok(HealthLook::new(failed, cache))
}

/// What asks the drives under `file`, one each; empty where one of them is
/// not known, or is no local NVMe drive.
pub(crate) fn readers(dir: &PosixDir, file: &PosixFile) -> RawResult<Vec<Box<dyn HealthReader>>> {
    let mut readers: Vec<Box<dyn HealthReader>> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for w in super::walks_under(dir, file)? {
        let Some(w) = w.filter(|w| !w.unseen) else {
            return Ok(Vec::new());
        };
        for l in &w.leaves {
            let leaf = block::leaf_facts(&l.node);
            if !block::local_nvme(&leaf) {
                return Ok(Vec::new());
            }
            // Two partitions of one drive are asked once.
            if names.contains(&leaf.name) {
                continue;
            }
            let node = block::nvme_node(&leaf).map_err(|e| OsError {
                code: e.raw_os_error().unwrap_or(0),
                source: OsErrorSource::Errno,
            })?;
            let id = id_of(&l.node);
            readers.push(Box::new(Drive { node, id }));
            names.push(leaf.name);
        }
    }
    Ok(readers)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use store_io_platform::{FileMode, FileName, Platform};

    use super::*;

    #[test]
    fn test_a_drive_is_named_by_its_sequence_number() {
        let root = std::env::temp_dir().join(format!("sio-diskseq-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(id_of(&root), None);
        std::fs::write(root.join("diskseq"), "17\n").unwrap();
        assert_eq!(id_of(&root), Some(17));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// On this machine's own disk: no reader where the probe names no local
    /// NVMe drive, and else a look that says what the probe said, or that it
    /// may not ask.
    #[test]
    fn test_a_look_agrees_with_the_probe() {
        let p = crate::PosixPlatform::default();
        let base = std::env::temp_dir().join(format!("sio-look-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("f"), [0; 4096]).unwrap();
        let dir = p.open_dir(&base, false).unwrap();
        let name = FileName::new("f").unwrap();
        let file = p.open_file(&dir, &name, FileMode::ReadOnly).unwrap();
        let probed = p.probe(&dir, &file).unwrap().device.backup_failed;
        match p.health_readers(&dir, &file) {
            Ok(mut readers) if !readers.is_empty() => {
                for _ in 0..3 {
                    let looks = readers
                        .iter_mut()
                        .map(|r| r.look().map_or(Tri::Unknown, |l| l.backup_failed));
                    let looks: Vec<Tri> = looks.collect();
                    let all = [Tri::Yes, Tri::Unknown, Tri::No];
                    let worst = all.into_iter().find(|t| looks.contains(t));
                    assert_eq!(worst, Some(probed), "{looks:?}");
                }
            }
            Ok(_) | Err(_) => assert_eq!(probed, Tri::Unknown),
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The clock that counts sleep is never behind the one that does not.
    #[test]
    fn test_the_sleep_clock_is_the_boot_time() {
        let p = crate::PosixPlatform::default();
        let (awake, all) = (p.clock(), p.sleep_clock().unwrap());
        let before = awake();
        let now = all();
        assert!(now >= before, "{now} {before}");
    }
}
