//! Looks at the health of the drives under a store while it is open
//! (DUR-04).

use std::fs::File;
use std::os::fd::AsRawFd;

use store_io_core::error::{OsError, OsErrorSource};
use store_io_core::evidence::Tri;
use store_io_platform::{HealthLook, HealthReader, RawResult};

use super::block;
use crate::dir::PosixDir;
use crate::file::PosixFile;

/// The device node of every NVMe drive under a file.
struct Drives(Vec<File>);

/// Asks each drive for its health log and whether it reports a volatile
/// write cache.
impl HealthReader for Drives {
    fn look(&mut self) -> RawResult<HealthLook> {
        let mut all: Option<HealthLook> = None;
        for node in &self.0 {
            let fd = node.as_raw_fd();
            let failed = block::nvme_backup_failed(fd)?;
            // Asked only where it matters: what a flush is worth now.
            let cache = match failed {
                Tri::Yes => block::nvme_controller(fd).map_or(Tri::Unknown, |c| {
                    if c.vwc & 1 != 0 { Tri::Yes } else { Tri::No }
                }),
                _ => Tri::Unknown,
            };
            let one = HealthLook::new(failed, cache);
            all = Some(all.map_or(one, |a| a.join(one)));
        }
        Ok(all.unwrap_or(HealthLook::new(Tri::Unknown, Tri::Unknown)))
    }
}

/// What asks the drives under `file`; `None` where one of them is not known,
/// or is no local NVMe drive.
pub(crate) fn reader(dir: &PosixDir, file: &PosixFile) -> RawResult<Option<Box<dyn HealthReader>>> {
    let mut nodes = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for w in super::walks_under(dir, file)? {
        let Some(w) = w.filter(|w| !w.unseen) else {
            return Ok(None);
        };
        for l in &w.leaves {
            let leaf = block::leaf_facts(&l.node);
            if !block::local_nvme(&leaf) {
                return Ok(None);
            }
            // Two partitions of one drive are asked once.
            if names.contains(&leaf.name) {
                continue;
            }
            nodes.push(block::nvme_node(&leaf).map_err(|e| OsError {
                code: e.raw_os_error().unwrap_or(0),
                source: OsErrorSource::Errno,
            })?);
            names.push(leaf.name);
        }
    }
    Ok((!nodes.is_empty()).then(|| Box::new(Drives(nodes)) as Box<dyn HealthReader>))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use store_io_platform::{FileMode, FileName, Platform};

    use super::*;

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
        match p.health_reader(&dir, &file) {
            Ok(Some(mut reader)) => {
                for _ in 0..3 {
                    match reader.look() {
                        Ok(look) => assert_eq!(look.backup_failed, probed),
                        Err(_) => assert_eq!(probed, Tri::Unknown),
                    }
                }
            }
            Ok(None) | Err(_) => assert_eq!(probed, Tri::Unknown),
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
