//! `StoreReport::to_json`: one stored text for each platform, compared byte
//! by byte. A program that reads such a text goes on reading it, so a
//! difference here is either a mistake or an addition (`docs/API.md`, "The
//! report as JSON").

#![allow(clippy::unwrap_used, unused_results)]

use std::path::{Path, PathBuf};

use store_io_core::class::Missing;
use store_io_core::decide::{SyncedFolders, Trust};
use store_io_core::evidence::{
    Bus, Evidence, FsKind, Hypervisor, OsCacheMode, PlatformKind, Privilege, StackLayer,
    SyncProgram, Tri,
};
use store_io_core::identity::{DeviceId, DeviceIdentity, DeviceNode};
use store_io_engine::{NumaPolicy, Store, StoreOptions};
use store_io_sim::{SimConfig, SimPlatform};

/// The evidence of a disk at `node` that calls itself `name`.
fn on(platform: PlatformKind, node: DeviceNode, name: &str) -> Evidence {
    let mut ev = Evidence::unknown(platform);
    let mut disk = DeviceId::node(node);
    disk.add_name(name);
    ev.device.identity = DeviceIdentity::new(vec![disk], true);
    ev.device.cache_present = Tri::Yes;
    ev.device.cache_enabled = Tri::Yes;
    ev.device.logical_block = 4096;
    ev.device.physical_block = 4096;
    ev.fs.direct_io = Tri::Yes;
    ev.fs.cow = Tri::No;
    ev.fs.device = Some(0xbeef);
    ev
}

fn linux() -> Evidence {
    let node = DeviceNode::Linux {
        major: 259,
        minor: 1,
    };
    let mut ev = on(PlatformKind::Linux, node, "nvme-serial-0001");
    ev.device.model = Some("A drive of \"some\" make".to_owned());
    ev.device.firmware = Some("1.0".to_owned());
    ev.device.capacity = Some(2_000_398_934_016);
    ev.device.bus = Bus::Nvme;
    ev.device.os_cache_mode = OsCacheMode::WriteBack;
    ev.device.fua_supported = Tri::Yes;
    ev.device.max_transfer = 1 << 20;
    ev.device.atomic.awupf = Some(7);
    ev.device.numa_node = Some(0);
    ev.fs.kind = FsKind::Ext4;
    ev.fs.dio_mem_align = 4;
    ev.fs.dio_offset_align = 4096;
    ev.stack = vec![StackLayer::Linear, StackLayer::Crypt];
    ev.privilege = Privilege::Full;
    ev.kernel = Some((6, 12, 3));
    ev
}

fn windows() -> Evidence {
    let mut ev = on(
        PlatformKind::Windows,
        DeviceNode::Windows { disk: 1 },
        "disk-serial-0002",
    );
    ev.device.model = Some("Virtual Disk".to_owned());
    ev.device.bus = Bus::Virtual;
    ev.device.os_flush_supported = Tri::Yes;
    ev.device.user_power_protection = Tri::No;
    ev.fs.kind = FsKind::Ntfs;
    ev.fs.dir_flush = Tri::Yes;
    ev.fs.os_atomic_unit = 4096;
    ev.fs.sync = SyncProgram::Found(Some("Drive of Someone".to_owned()));
    ev.hypervisor = Some(Hypervisor::HyperV);
    ev.kernel = Some((10, 0, 26100));
    for m in [Missing::Stack, Missing::AtomicFields, Missing::Smart] {
        ev.missing.insert(m);
    }
    ev
}

fn macos() -> Evidence {
    let node = DeviceNode::Mac {
        device_path: "IOService:/a/path/to/the/disk".to_owned(),
    };
    let mut ev = on(PlatformKind::MacOs, node, "apple-serial-0003");
    ev.device.bus = Bus::Nvme;
    ev.device.internal = Tri::Yes;
    ev.fs.kind = FsKind::Apfs;
    ev.fs.full_flush = Tri::Yes;
    ev.fs.sync = SyncProgram::NotKnown;
    ev.kernel = Some((24, 5, 0));
    for m in [Missing::Stack, Missing::Identify, Missing::AtomicFields] {
        ev.missing.insert(m);
    }
    ev
}

/// `text` with what differs from run to run and release to release named
/// instead: the store's id and the library's version.
fn fixed(text: &str, s: &Store<SimPlatform>) -> String {
    let id = s.report().volume.to_string();
    assert_eq!(text.matches(&id).count(), 1, "{text}");
    let version = format!("\"store_io\": \"{}\"", env!("CARGO_PKG_VERSION"));
    assert_eq!(text.matches(&version).count(), 1, "{text}");
    text.replace(&id, "ID")
        .replace(&version, "\"store_io\": \"VERSION\"")
}

fn stored(name: &str) -> (PathBuf, String) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/report_json")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    (path, text.replace("\r\n", "\n"))
}

fn check(name: &str, text: &str) {
    let (path, want) = stored(name);
    assert!(
        text == want,
        "{} holds another text than the report:\n===== {name}\n{text}===== end",
        path.display()
    );
}

/// A store on a drive of which the platform read `ev`, opened again.
fn reports(ev: Evidence, name: &str) {
    let p = SimPlatform::new(SimConfig::volatile(1));
    p.with_world(|w| w.set_evidence(Some(ev)));
    let trust = Trust::default()
        .with_override_refusal(true)
        .with_synced_folders(SyncedFolders::Allow);
    let mut opts = StoreOptions::default().with_trust(trust);
    opts.numa = NumaPolicy::DeviceNode;
    // Outside its range, so that the report has something to say of it.
    opts.max_io = 1;
    let dir = Path::new("/db");
    {
        let s = Store::create(p.clone(), dir, opts.clone()).unwrap();
        s.provision_append_region("wal", 1 << 20).unwrap();
    }
    let s = Store::open(p.clone(), dir, opts.clone()).unwrap();
    check(&format!("{name}.json"), &fixed(&s.report().to_json(), &s));
    let named = fixed(&s.report().to_json_with_names(), &s);
    check(&format!("{name}-names.json"), &named);
    // A read-only open is no owner: `null`, not generation 0.
    let line = "\"owner_generation\": null,";
    assert!(!s.report().to_json().contains(line));
    drop(s);
    let s = Store::open_readonly(p, dir, opts).unwrap();
    assert!(s.report().to_json().contains(line));
}

#[test]
fn test_the_stored_text_of_linux() {
    reports(linux(), "linux");
}

#[test]
fn test_the_stored_text_of_windows() {
    reports(windows(), "windows");
}

#[test]
fn test_the_stored_text_of_macos() {
    reports(macos(), "macos");
}

/// The stored texts are JSON to somebody else's eyes too: brackets and
/// quotes match, no comma is left over, each object has a key once.
#[test]
fn test_the_stored_texts_are_json() {
    for name in ["linux", "windows", "macos"] {
        for end in [".json", "-names.json"] {
            let (path, text) = stored(&format!("{name}{end}"));
            let mut r = Reader(text.as_bytes(), 0);
            r.value();
            r.space();
            assert_eq!(r.1, text.len(), "{}", path.display());
            assert!(text.starts_with("{\n  \"report\": 1,\n"), "{text}");
        }
    }
}

/// Reads JSON and panics where it is none.
struct Reader<'a>(&'a [u8], usize);

impl Reader<'_> {
    fn space(&mut self) {
        while self.0.get(self.1).is_some_and(u8::is_ascii_whitespace) {
            self.1 += 1;
        }
    }

    fn next(&mut self) -> u8 {
        self.space();
        self.0[self.1]
    }

    fn take(&mut self, what: u8) {
        assert_eq!(self.next(), what, "at byte {}", self.1);
        self.1 += 1;
    }

    fn string(&mut self) -> String {
        self.take(b'"');
        let from = self.1;
        while self.0[self.1] != b'"' {
            assert!(self.0[self.1] >= b' ', "at byte {}", self.1);
            self.1 += if self.0[self.1] == b'\\' { 2 } else { 1 };
        }
        self.1 += 1;
        String::from_utf8(self.0[from..self.1 - 1].to_vec()).unwrap()
    }

    fn items(&mut self, open: u8, close: u8, mut item: impl FnMut(&mut Self)) {
        self.take(open);
        if self.next() == close {
            self.1 += 1;
            return;
        }
        loop {
            item(self);
            match self.next() {
                b',' => self.1 += 1,
                _ => break self.take(close),
            }
        }
    }

    fn value(&mut self) {
        match self.next() {
            b'{' => {
                let mut keys = Vec::new();
                self.items(b'{', b'}', |r| {
                    let k = r.string();
                    assert!(!keys.contains(&k), "{k} twice");
                    keys.push(k);
                    r.take(b':');
                    r.value();
                });
            }
            b'[' => self.items(b'[', b']', Self::value),
            b'"' => drop(self.string()),
            _ => {
                let from = self.1;
                while self.0[self.1].is_ascii_alphanumeric() || self.0[self.1] == b'-' {
                    self.1 += 1;
                }
                let word = std::str::from_utf8(&self.0[from..self.1]).unwrap();
                let number = word.parse::<i128>().is_ok();
                assert!(
                    number || ["null", "true", "false"].contains(&word),
                    "{word:?} at byte {from}"
                );
            }
        }
    }
}
