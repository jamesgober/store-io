//! Filesystem facts: volume name and flags, `FILE_STORAGE_INFO`, file
//! attributes and drive type.

use store_io_core::error::OsError;
use store_io_core::evidence::{FsKind, SyncProgram, Tri};

use crate::bytes::Reader;

// Copies of the SDK constants these parsers use, so they compile on every
// platform (for fuzzing); pinned to `windows-sys` on Windows below.
const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
const FILE_ATTRIBUTE_COMPRESSED: u32 = 0x800;
const FILE_ATTRIBUTE_ENCRYPTED: u32 = 0x4000;
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x4_0000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const DRIVE_NO_ROOT_DIR: u32 = 1;
const DRIVE_REMOTE: u32 = 4;
const DRIVE_RAMDISK: u32 = 6;

#[cfg(windows)]
const _: () = {
    use windows_sys::Win32::Storage::FileSystem as fs;
    use windows_sys::Win32::System::WindowsProgramming as wp;
    assert!(FILE_ATTRIBUTE_SPARSE_FILE == fs::FILE_ATTRIBUTE_SPARSE_FILE);
    assert!(FILE_ATTRIBUTE_COMPRESSED == fs::FILE_ATTRIBUTE_COMPRESSED);
    assert!(FILE_ATTRIBUTE_ENCRYPTED == fs::FILE_ATTRIBUTE_ENCRYPTED);
    assert!(FILE_ATTRIBUTE_RECALL_ON_OPEN == fs::FILE_ATTRIBUTE_RECALL_ON_OPEN);
    assert!(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == fs::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS);
    assert!(DRIVE_REMOVABLE == wp::DRIVE_REMOVABLE);
    assert!(DRIVE_FIXED == wp::DRIVE_FIXED);
    assert!(DRIVE_NO_ROOT_DIR == wp::DRIVE_NO_ROOT_DIR);
    assert!(DRIVE_REMOTE == wp::DRIVE_REMOTE);
    assert!(DRIVE_RAMDISK == wp::DRIVE_RAMDISK);
};

/// Maps a filesystem name from `GetVolumeInformationByHandleW`.
pub(crate) fn fs_kind(name: &str) -> FsKind {
    let n = name.to_ascii_uppercase();
    match n.as_str() {
        "NTFS" => FsKind::Ntfs,
        "REFS" => FsKind::Refs,
        "FAT" | "FAT12" | "FAT16" | "FAT32" | "EXFAT" => FsKind::Fat,
        _ => FsKind::Other,
    }
}

/// What the drive type says about the volume: a network share or a RAM disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriveClass {
    Local,
    Network,
    Ram,
}

pub(crate) fn drive_class(drive_type: u32) -> DriveClass {
    match drive_type {
        DRIVE_REMOTE => DriveClass::Network,
        DRIVE_RAMDISK => DriveClass::Ram,
        _ => DriveClass::Local,
    }
}

/// The class by the volume's `own` drive type; where it has none (or Windows
/// cannot tell: `DRIVE_UNKNOWN`, `DRIVE_NO_ROOT_DIR`), by that of
/// the path the directory was opened by, which may lead elsewhere since.
/// That path can only take trust away: a local drive found there is what an
/// unknown one counts as.
pub(crate) fn drive_class_or(
    own: Option<u32>,
    opened_by: impl FnOnce() -> Option<u32>,
) -> DriveClass {
    own.filter(|&t| t > DRIVE_NO_ROOT_DIR)
        .or_else(opened_by)
        .map_or(DriveClass::Local, drive_class)
}

/// Whether a volume's file system is one known to check a rename's and a
/// delete's sharing and access before it changes a name: NTFS or ReFS by
/// name, its driver answering its own query (`own`), on a local disk
/// (`drive`: `GetDriveTypeW` of its volume GUID).
pub(crate) fn checks_names_first(kind: FsKind, own: bool, drive: Option<u32>) -> bool {
    matches!(kind, FsKind::Ntfs | FsKind::Refs) && own && is_local(drive)
}

/// Whether a volume's `GetDriveTypeW` names a drive of this machine: fixed
/// or removable. Not a share, a RAM disk, a CD, nor one that cannot be told.
pub(crate) fn is_local(drive: Option<u32>) -> bool {
    matches!(drive, Some(DRIVE_FIXED | DRIVE_REMOVABLE))
}

/// `FILE_STORAGE_INFO` fields store-io uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct StorageInfo {
    pub logical_bytes_per_sector: u32,
    pub physical_bytes_for_atomicity: u32,
    pub physical_bytes_for_performance: u32,
    pub fs_effective_atomicity: u32,
}

pub(crate) fn parse_storage_info(buf: &[u8]) -> Option<StorageInfo> {
    let r = Reader::new(buf);
    Some(StorageInfo {
        logical_bytes_per_sector: r.u32(0)?,
        physical_bytes_for_atomicity: r.u32(4)?,
        physical_bytes_for_performance: r.u32(8)?,
        fs_effective_atomicity: r.u32(12)?,
    })
}

/// What file attributes say about the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AttributeFacts {
    /// Compressed or EFS-encrypted: I/O is synchronous and transformed.
    pub transformed: bool,
    /// Sparse: overwrites may allocate.
    pub may_allocate: Tri,
    /// A cloud-files placeholder: data lives on a network service.
    pub cloud_placeholder: bool,
}

pub(crate) fn attribute_facts(attrs: u32) -> AttributeFacts {
    AttributeFacts {
        transformed: attrs & (FILE_ATTRIBUTE_COMPRESSED | FILE_ATTRIBUTE_ENCRYPTED) != 0,
        may_allocate: if attrs & FILE_ATTRIBUTE_SPARSE_FILE != 0 {
            Tri::Yes
        } else {
            Tri::No
        },
        cloud_placeholder: attrs
            & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_RECALL_ON_OPEN)
            != 0,
    }
}

/// What Windows said of the folder's sync root: the provider's name in
/// UTF-16 (up to its first zero), `None` where there is no sync root, or the
/// error of a call that said nothing.
pub(crate) fn sync_program(said: Result<Option<Vec<u16>>, OsError>) -> SyncProgram {
    match said {
        Err(_) => SyncProgram::NotKnown,
        Ok(None) => SyncProgram::NoneFound,
        Ok(Some(name)) => {
            // The program chose the name: for a line of a report, no
            // control characters.
            let name: String = char::decode_utf16(name.into_iter().take_while(|&u| u != 0))
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .filter(|c| !c.is_control())
                .collect();
            SyncProgram::Found((!name.is_empty()).then_some(name))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_what_is_said_of_a_sync_root() {
        let wide = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        let found = |s: &str| SyncProgram::Found(Some(s.to_owned()));
        let said = |s: &str| sync_program(Ok(Some(wide(s))));
        assert_eq!(said("One\0rest"), found("One"));
        assert_eq!(said("A\nB\u{1b}[2J"), found("AB[2J"));
        assert_eq!(said(""), SyncProgram::Found(None));
        assert_eq!(said("\0x"), SyncProgram::Found(None));
        assert_eq!(sync_program(Ok(Some(vec![0xD800]))), found("\u{fffd}"));
        assert_eq!(sync_program(Ok(None)), SyncProgram::NoneFound);
        let failed = OsError {
            code: 5,
            source: store_io_core::error::OsErrorSource::Win32,
        };
        assert_eq!(sync_program(Err(failed)), SyncProgram::NotKnown);
    }

    /// The path a directory was opened by is asked only where the volume has
    /// no answer of its own, and never makes the class better.
    #[test]
    fn test_the_old_path_only_makes_the_class_worse() {
        const FIXED: u32 = 3;
        let class = |own, path| drive_class_or(own, || path);
        for own in [FIXED, DRIVE_REMOTE, DRIVE_RAMDISK] {
            for path in [None, Some(FIXED), Some(DRIVE_REMOTE), Some(DRIVE_RAMDISK)] {
                assert_eq!(class(Some(own), path), drive_class(own), "{own} {path:?}");
            }
            assert_eq!(class(None, Some(own)), drive_class(own));
        }
        for unsaid in [0, DRIVE_NO_ROOT_DIR] {
            assert_eq!(class(Some(unsaid), Some(DRIVE_REMOTE)), DriveClass::Network);
        }
        assert_eq!(class(None, Some(FIXED)), class(None, None));
        assert_eq!(class(None, None), DriveClass::Local);
    }

    #[test]
    fn test_only_a_local_ntfs_or_refs_checks_names_first() {
        for kind in [FsKind::Ntfs, FsKind::Refs] {
            for drive in [DRIVE_FIXED, DRIVE_REMOVABLE] {
                assert!(checks_names_first(kind, true, Some(drive)));
                // Named so, but the driver does not answer.
                assert!(!checks_names_first(kind, false, Some(drive)));
            }
            // A share, a RAM disk, unknown, no root, a CD; no volume GUID.
            for drive in [DRIVE_REMOTE, DRIVE_RAMDISK, 0, 1, 5] {
                assert!(!checks_names_first(kind, true, Some(drive)));
            }
            assert!(!checks_names_first(kind, true, None));
        }
        for kind in [FsKind::Fat, FsKind::Network, FsKind::Other] {
            assert!(!checks_names_first(kind, true, Some(DRIVE_FIXED)));
        }
        assert!(is_local(Some(DRIVE_FIXED)) && is_local(Some(DRIVE_REMOVABLE)));
        for drive in [DRIVE_REMOTE, DRIVE_RAMDISK, 0, 1, 5] {
            assert!(!is_local(Some(drive)));
        }
        assert!(!is_local(None));
    }

    #[test]
    fn test_fs_kind_names() {
        assert_eq!(fs_kind("NTFS"), FsKind::Ntfs);
        assert_eq!(fs_kind("ntfs"), FsKind::Ntfs);
        assert_eq!(fs_kind("ReFS"), FsKind::Refs);
        assert_eq!(fs_kind("FAT32"), FsKind::Fat);
        assert_eq!(fs_kind("exFAT"), FsKind::Fat);
        assert_eq!(fs_kind("UDF"), FsKind::Other);
        assert_eq!(fs_kind(""), FsKind::Other);
    }

    #[test]
    fn test_drive_class() {
        assert_eq!(drive_class(DRIVE_REMOTE), DriveClass::Network);
        assert_eq!(drive_class(DRIVE_RAMDISK), DriveClass::Ram);
        assert_eq!(drive_class(3), DriveClass::Local);
        assert_eq!(drive_class(0), DriveClass::Local);
    }

    #[test]
    fn test_storage_info_parse_and_truncation() {
        let b: Vec<u8> = [512u32, 4096, 4096, 4096, 0xF, 0, 0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(
            parse_storage_info(&b),
            Some(StorageInfo {
                logical_bytes_per_sector: 512,
                physical_bytes_for_atomicity: 4096,
                physical_bytes_for_performance: 4096,
                fs_effective_atomicity: 4096,
            })
        );
        assert_eq!(parse_storage_info(&b[..15]), None);
        assert_eq!(parse_storage_info(&[]), None);
    }

    #[test]
    fn test_attribute_facts() {
        let plain = attribute_facts(0x20);
        assert!(!plain.transformed && !plain.cloud_placeholder);
        assert_eq!(plain.may_allocate, Tri::No);
        assert!(attribute_facts(FILE_ATTRIBUTE_COMPRESSED).transformed);
        assert!(attribute_facts(FILE_ATTRIBUTE_ENCRYPTED).transformed);
        assert_eq!(
            attribute_facts(FILE_ATTRIBUTE_SPARSE_FILE).may_allocate,
            Tri::Yes
        );
        assert!(attribute_facts(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS).cloud_placeholder);
        assert!(attribute_facts(FILE_ATTRIBUTE_RECALL_ON_OPEN).cloud_placeholder);
    }
}
