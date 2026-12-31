//! A store in a folder that a cloud program syncs (Windows): it opens, its
//! report names the folder, and it is copied out. The folder is made a sync root
//! of our own with Windows' interface for such programs (`cfapi.h`), which
//! changes the machine's settings: run on a CI machine, by name.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use store_io::evidence::SyncProgram;
use store_io::{CertId, CopyOptions, Reason, Store, StoreOptions, Trust, copy_store};
use windows_sys::Win32::Storage::CloudFilters as cf;

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

/// A folder registered as a sync root until dropped, then removed.
struct SyncRoot(PathBuf);

impl SyncRoot {
    fn register(&self) {
        let (path, name, version) = (
            wide(self.0.as_os_str()),
            wide("store-io's own test".as_ref()),
            wide("1".as_ref()),
        );
        let identity = *b"store-io";
        let registration = cf::CF_SYNC_REGISTRATION {
            StructSize: size_of::<cf::CF_SYNC_REGISTRATION>() as u32,
            ProviderName: name.as_ptr(),
            ProviderVersion: version.as_ptr(),
            SyncRootIdentity: identity.as_ptr().cast(),
            SyncRootIdentityLength: identity.len() as u32,
            FileIdentity: ptr::null(),
            FileIdentityLength: 0,
            ProviderId: windows_sys::core::GUID::from_u128(
                0x5d0b_61a4_2c3e_4f0e_9a55_77ab_0192_0a16,
            ),
        };
        let policies = cf::CF_SYNC_POLICIES {
            StructSize: size_of::<cf::CF_SYNC_POLICIES>() as u32,
            Hydration: cf::CF_HYDRATION_POLICY {
                Primary: cf::CF_HYDRATION_POLICY_FULL,
                Modifier: cf::CF_HYDRATION_POLICY_MODIFIER_NONE,
            },
            Population: cf::CF_POPULATION_POLICY {
                Primary: cf::CF_POPULATION_POLICY_ALWAYS_FULL,
                Modifier: cf::CF_POPULATION_POLICY_MODIFIER_NONE,
            },
            ..Default::default()
        };
        // SAFETY: a null-terminated path and two structures whose pointers
        // and lengths are of values that live through the call.
        let hr = unsafe {
            cf::CfRegisterSyncRoot(
                path.as_ptr(),
                &raw const registration,
                &raw const policies,
                cf::CF_REGISTER_FLAG_NONE,
            )
        };
        assert_eq!(hr, 0, "CfRegisterSyncRoot: {hr:#x}");
    }
}

impl Drop for SyncRoot {
    fn drop(&mut self) {
        let path = wide(self.0.as_os_str());
        // SAFETY: a null-terminated path.
        let _hr = unsafe { cf::CfUnregisterSyncRoot(path.as_ptr()) };
        let _gone = std::fs::remove_dir_all(&self.0);
    }
}

/// The runner's disk is a virtual one: vouched for, which says nothing of
/// the folder.
fn vouched() -> StoreOptions {
    let mut o = StoreOptions::default();
    o.trust = Trust::default().with_attestation(CertId(16));
    o
}

fn sync_of(dir: &Path) -> SyncProgram {
    let s = Store::open_readonly(dir).unwrap();
    s.report().evidence.fs.sync.clone()
}

#[test]
#[ignore = "registers a sync root on the machine: CI runs it by name"]
fn test_a_store_in_a_synced_folder_says_so_and_can_be_copied_out() {
    let base = std::env::temp_dir().join(format!("store-io-synced-{}", std::process::id()));
    let _gone = std::fs::remove_dir_all(&base);
    let (root, out) = (SyncRoot(base.join("synced")), base.join("out"));
    let (at, below) = (root.0.join("s"), root.0.join("made").join("later"));
    std::fs::create_dir_all(&at).unwrap();

    let s = Store::create(&at, vouched()).unwrap();
    let slot = s.provision_slot("m").unwrap();
    let _receipt = slot.commit(b"kept").unwrap();
    drop((slot, s));
    // Not known where no program ever registered a folder on the volume.
    let before = sync_of(&at);
    assert!(!matches!(before, SyncProgram::Found(_)), "{before:?}");

    root.register();
    let named = SyncProgram::Found(Some("store-io's own test".to_owned()));
    assert_eq!(sync_of(&at), named);
    // It opens and is written to, a new one too; each says where it is.
    let class = |s: &Store| {
        let d = &s.report().decision;
        assert!(d.reasons.contains(Reason::SyncedFolder));
        let text = s.report().to_string();
        assert!(text.contains("a cloud program"), "{text}");
        d.class
    };
    let s = Store::open_with(&at, vouched()).unwrap();
    let there = class(&s);
    let _receipt = s.slot("m").unwrap().commit(b"kept too").unwrap();
    drop(s);
    std::fs::create_dir_all(&below).unwrap();
    assert_eq!(class(&Store::create(&below, vouched()).unwrap()), there);
    let p = store_io::probe(&at).unwrap();
    assert!(p.decision.reasons.contains(Reason::SyncedFolder));

    // The way out.
    let mut c = CopyOptions::default();
    c.store.trust = vouched().trust;
    let _report = copy_store(&at, &out, c).unwrap();
    assert_eq!(sync_of(&out), SyncProgram::NoneFound);
    let s = Store::open_with(&out, vouched()).unwrap();
    // The same drive, the same class.
    assert_eq!(s.report().decision.class, there);
    assert!(!s.report().decision.reasons.contains(Reason::SyncedFolder));
    assert_eq!(s.slot("m").unwrap().read().unwrap().unwrap(), b"kept too");
    drop((s, root));
    std::fs::remove_dir_all(&base).unwrap();
}
