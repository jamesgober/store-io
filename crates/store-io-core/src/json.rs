//! A report as JSON text, for a program to store and read (`to_json` of
//! `StoreReport` and `Probe`): a few lines of our own, no dependency.
//!
//! The form is a promise (`docs/API.md`, "The report as JSON"): keys and
//! names are only ever added while the first key, `report`, says 1. So every
//! name is written out here and none is made from a Rust name, and every
//! struct is taken apart field by field: a field or a variant that is added
//! does not compile until somebody has decided what it is called.

use std::fmt::Write as _;

use crate::class::{DurabilityClass, Missing, Reason, ReceiptLabel};
use crate::decide::{ClassDecision, DurableOpen};
use crate::evidence::{
    AtomicFields, Bus, DeviceFacts, Evidence, FsFacts, FsKind, Hypervisor, OsCacheMode,
    PlatformKind, Privilege, SharedExtents, StackLayer, SyncProgram, Tri,
};
use crate::identity::{DeviceId, DeviceIdentity, DeviceNode};

/// The form's number: the value of the key `report`.
pub const FORM: u64 = 1;

/// A JSON value. An object keeps the order its keys are given in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Json {
    /// `null`: not known, or withheld ([`Private`]).
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A whole number.
    Num(u64),
    /// A whole number that may be negative (an OS error code).
    Code(i32),
    /// Text.
    Str(String),
    /// A list.
    List(Vec<Json>),
    /// An object.
    Obj(Vec<(&'static str, Json)>),
}

impl Json {
    /// Text.
    pub fn str(s: impl Into<String>) -> Self {
        Self::Str(s.into())
    }

    /// A number.
    pub fn num(n: impl Into<u64>) -> Self {
        Self::Num(n.into())
    }

    /// `null` for `None`.
    pub fn opt<T>(v: Option<T>, f: impl FnOnce(T) -> Self) -> Self {
        v.map_or(Self::Null, f)
    }

    /// A list.
    pub fn list<T>(all: impl IntoIterator<Item = T>, f: impl FnMut(T) -> Self) -> Self {
        Self::List(all.into_iter().map(f).collect())
    }

    /// A fact that is `false` too where nobody could look for it.
    fn seen(yes: bool, looked: bool) -> Self {
        if yes || looked {
            Self::Bool(yes)
        } else {
            Self::Null
        }
    }

    /// A number of which 0 means that it is not known.
    fn known(n: u32) -> Self {
        if n == 0 { Self::Null } else { Self::num(n) }
    }

    /// The value as text, one item a line.
    #[must_use]
    pub fn written(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, 0);
        out
    }

    fn write(&self, out: &mut String, depth: usize) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Num(n) => push(out, format_args!("{n}")),
            Self::Code(n) => push(out, format_args!("{n}")),
            Self::Str(s) => quoted(out, s),
            Self::List(all) => lines(out, depth, ['[', ']'], all, |out, v| {
                v.write(out, depth + 1);
            }),
            Self::Obj(all) => lines(out, depth, ['{', '}'], all, |out, (k, v)| {
                quoted(out, k);
                out.push_str(": ");
                v.write(out, depth + 1);
            }),
        }
    }
}

/// Writing to a `String` does not fail.
fn push(out: &mut String, what: std::fmt::Arguments<'_>) {
    let _written = out.write_fmt(what);
}

/// The items of a list or an object, one a line.
fn lines<T>(
    out: &mut String,
    depth: usize,
    [open, close]: [char; 2],
    all: &[T],
    mut item: impl FnMut(&mut String, &T),
) {
    out.push(open);
    for (i, v) in all.iter().enumerate() {
        out.push_str(if i == 0 { "\n" } else { ",\n" });
        out.push_str(&"  ".repeat(depth + 1));
        item(out, v);
    }
    if !all.is_empty() {
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    }
    out.push(close);
}

fn quoted(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c < ' ' => push(out, format_args!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// What names a machine, a drive, a person's folder or a region: told only
/// when it was asked for, else `null`, and its key listed.
#[derive(Debug)]
pub struct Private {
    told: bool,
    withheld: Vec<&'static str>,
}

impl Private {
    /// `told`: the caller asked for the names.
    #[must_use]
    pub const fn new(told: bool) -> Self {
        Self {
            told,
            withheld: Vec::new(),
        }
    }

    /// `value`, or `null` and `key` among the withheld ones.
    pub fn of(&mut self, key: &'static str, value: Json) -> Json {
        if self.told || value == Json::Null {
            return value;
        }
        if !self.withheld.contains(&key) {
            self.withheld.push(key);
        }
        Json::Null
    }
}

/// The whole text: the head, then `parts`. `kind`: what is reported on.
#[must_use]
pub fn text(kind: &'static str, private: Private, parts: Vec<(&'static str, Json)>) -> String {
    let mut all = vec![
        ("report", Json::Num(FORM)),
        ("kind", Json::str(kind)),
        ("store_io", Json::str(env!("CARGO_PKG_VERSION"))),
        ("withheld", Json::list(private.withheld, Json::str)),
    ];
    all.extend(parts);
    let mut out = Json::Obj(all).written();
    out.push('\n');
    out
}

/// The parts every report has: the decision, and the evidence it rests on.
pub fn learned(
    evidence: &Evidence,
    decision: &ClassDecision,
    private: &mut Private,
) -> Vec<(&'static str, Json)> {
    let Evidence {
        platform,
        device: facts,
        fs,
        stack,
        hypervisor,
        privilege,
        kernel,
        // Nothing fills it yet, and a key once in the report stays: it comes
        // with the first value.
        timings: _,
        missing,
    } = evidence;
    let looked = |m| !missing.contains(m);
    let kernel = kernel.map(|(a, b, c)| format!("{a}.{b}.{c}"));
    vec![
        ("class", class(decision)),
        (
            "system",
            Json::Obj(vec![
                ("platform", Json::str(platform_name(*platform))),
                ("kernel", Json::opt(kernel, Json::str)),
                (
                    "hypervisor",
                    Json::opt(hypervisor.map(hypervisor_name), Json::str),
                ),
                ("privilege", Json::str(privilege_name(*privilege))),
            ]),
        ),
        ("device", device(facts, looked, private)),
        ("filesystem", filesystem(fs, looked, private)),
        (
            "stack",
            if stack.is_empty() && !looked(Missing::Stack) {
                Json::Null
            } else {
                Json::list(stack, |l| Json::str(layer_name(*l)))
            },
        ),
    ]
}

fn class(d: &ClassDecision) -> Json {
    let ClassDecision {
        class,
        label,
        reasons,
        missing,
        power_safe_candidate,
        durable_open,
    } = d;
    let (says, certificate, overridden) = match label {
        ReceiptLabel::Evidence => ("evidence", None, None),
        ReceiptLabel::Certified(id) => ("certified", Some(id), None),
        ReceiptLabel::Attested(id) => ("attested", Some(id), None),
        ReceiptLabel::Overridden(r) => ("overridden", None, Some(r)),
    };
    Json::Obj(vec![
        ("class", Json::str(class_name(*class))),
        ("durable_open", Json::str(open_name(*durable_open))),
        ("label", Json::str(says)),
        // Text: larger than the numbers every reader of JSON keeps exactly.
        (
            "certificate",
            Json::opt(certificate, |id| Json::Str(format!("{:#x}", id.0))),
        ),
        (
            "overridden",
            Json::opt(overridden, |r| Json::list(r.iter(), reason)),
        ),
        ("reasons", Json::list(reasons.iter(), reason)),
        (
            "missing",
            Json::list(missing.iter(), |m| Json::str(missing_name(m))),
        ),
        ("power_safe_candidate", Json::Bool(*power_safe_candidate)),
    ])
}

fn reason(r: Reason) -> Json {
    Json::str(reason_name(r))
}

fn device(d: &DeviceFacts, looked: impl Fn(Missing) -> bool, private: &mut Private) -> Json {
    let DeviceFacts {
        model,
        firmware,
        capacity,
        bus,
        internal,
        cache_present,
        cache_enabled,
        os_cache_mode,
        os_flush_supported,
        user_power_protection,
        backup_failed,
        fua_supported,
        logical_block,
        physical_block,
        optimal_write,
        max_transfer,
        atomic,
        numa_node,
        multi_controller,
        identity,
        members,
    } = d;
    let DeviceIdentity { devices, complete } = identity;
    let AtomicFields {
        awupf,
        nsabp,
        nawupf,
        nabspf,
        nabo,
    } = atomic;
    // A bridge or a virtual disk may put the serial number in there.
    let mut says = |key, text: &Option<String>| {
        let value = Json::opt(text.as_ref(), Json::str);
        let all = devices.iter().chain(members);
        if text
            .as_ref()
            .is_some_and(|t| all.clone().any(|d| names_it(t, d)))
        {
            private.of(key, value)
        } else {
            value
        }
    };
    Json::Obj(vec![
        ("model", says("device.model", model)),
        ("firmware", says("device.firmware", firmware)),
        ("capacity", Json::opt(*capacity, Json::Num)),
        ("bus", Json::opt(bus_name(*bus), Json::str)),
        ("internal", tri(*internal)),
        ("cache_present", tri(*cache_present)),
        ("cache_enabled", tri(*cache_enabled)),
        (
            "os_cache_mode",
            Json::opt(cache_mode_name(*os_cache_mode), Json::str),
        ),
        ("os_flush_supported", tri(*os_flush_supported)),
        ("user_power_protection", tri(*user_power_protection)),
        ("backup_failed", tri(*backup_failed)),
        ("fua_supported", tri(*fua_supported)),
        ("logical_block", Json::known(*logical_block)),
        ("physical_block", Json::known(*physical_block)),
        ("optimal_write", Json::known(*optimal_write)),
        ("max_transfer", Json::known(*max_transfer)),
        (
            "atomic",
            if awupf.is_none() && !looked(Missing::AtomicFields) {
                Json::Null
            } else {
                Json::Obj(vec![
                    ("awupf", Json::opt(*awupf, Json::num)),
                    ("nsabp", Json::Bool(*nsabp)),
                    ("nawupf", Json::num(*nawupf)),
                    ("nabspf", Json::num(*nabspf)),
                    ("nabo", Json::num(*nabo)),
                ])
            },
        ),
        ("numa_node", Json::opt(*numa_node, Json::num)),
        (
            "multi_controller",
            Json::seen(*multi_controller, looked(Missing::Identify)),
        ),
        (
            "disks",
            Json::list(devices, |d| {
                disk(["device.disks.node", "device.disks.names"], d, private)
            }),
        ),
        ("disks_complete", Json::Bool(*complete)),
        (
            "members",
            // None is also what is there when they could not be read.
            if members.is_empty() {
                Json::Null
            } else {
                Json::list(members, |d| {
                    disk(["device.members.node", "device.members.names"], d, private)
                })
            },
        ),
    ])
}

/// Whether `text` holds one of the disk's names, however it is spaced and
/// punctuated, with or without the scheme before it (`eui.`). A name of
/// fewer than four letters and digits names no disk.
fn names_it(text: &str, d: &DeviceId) -> bool {
    let bare = |s: &str| -> String {
        let kept = s.chars().filter(char::is_ascii_alphanumeric);
        kept.map(|c| c.to_ascii_lowercase()).collect()
    };
    let text = bare(text);
    d.names.iter().any(|n| {
        let after = n.split_once('.').map_or("", |(_, rest)| rest);
        [n.as_str(), after]
            .map(bare)
            .iter()
            .any(|n| n.len() >= 4 && text.contains(n.as_str()))
    })
}

/// One disk: where the system has it, and the names it gives itself (its
/// serial number and others).
fn disk([at, key]: [&'static str; 2], d: &DeviceId, private: &mut Private) -> Json {
    let DeviceId { node, names } = d;
    let node = match node {
        DeviceNode::Linux { major, minor } => Json::Str(format!("{major}:{minor}")),
        DeviceNode::Windows { disk } => Json::Str(format!("disk {disk}")),
        // The path through the machine to the disk.
        DeviceNode::Mac { device_path } => private.of(at, Json::str(device_path)),
        DeviceNode::Sim { device } => Json::Str(format!("sim {device}")),
    };
    let names = if names.is_empty() {
        Json::List(Vec::new())
    } else {
        private.of(key, Json::list(names, Json::str))
    };
    Json::Obj(vec![("node", node), ("names", names)])
}

fn filesystem(fs: &FsFacts, looked: impl Fn(Missing) -> bool, private: &mut Private) -> Json {
    let FsFacts {
        kind,
        data_journal,
        no_barrier,
        sync_disabled,
        weak_error_mode,
        transformed,
        cow,
        shared,
        direct_io,
        full_flush,
        dir_flush,
        os_atomic_unit,
        dio_mem_align,
        dio_offset_align,
        device,
        sync,
    } = fs;
    let (synced, program) = match sync {
        SyncProgram::NotKnown => (Json::Null, None),
        SyncProgram::NoneFound => (Json::Bool(false), None),
        SyncProgram::Found(name) => (Json::Bool(true), name.as_ref()),
    };
    let mount = looked(Missing::MountOptions);
    let flags = looked(Missing::InodeFlags);
    // Text for the same reason as a certificate.
    let device = Json::opt(*device, |d| Json::Str(format!("{d:#x}")));
    // It can hold the name of an account.
    let program = private.of("filesystem.sync_program", Json::opt(program, Json::str));
    Json::Obj(vec![
        ("kind", Json::str(fs_name(*kind))),
        ("data_journal", Json::seen(*data_journal, mount && flags)),
        ("no_barrier", Json::seen(*no_barrier, mount)),
        ("sync_disabled", Json::seen(*sync_disabled, mount)),
        ("weak_error_mode", Json::seen(*weak_error_mode, mount)),
        ("transformed", Json::seen(*transformed, flags)),
        ("cow", tri(*cow)),
        ("shared", Json::opt(shared_name(*shared), Json::str)),
        ("direct_io", tri(*direct_io)),
        ("full_flush", tri(*full_flush)),
        ("dir_flush", tri(*dir_flush)),
        ("os_atomic_unit", Json::num(*os_atomic_unit)),
        ("dio_mem_align", Json::known(*dio_mem_align)),
        ("dio_offset_align", Json::known(*dio_offset_align)),
        // The volume's serial number on Windows.
        ("device", private.of("filesystem.device", device)),
        ("synced", synced),
        ("sync_program", program),
    ])
}

fn tri(t: Tri) -> Json {
    match t {
        Tri::Yes => Json::Bool(true),
        Tri::No => Json::Bool(false),
        Tri::Unknown => Json::Null,
    }
}

// The names. Changing one breaks who reads it: `test_the_names` holds them.

fn class_name(c: DurabilityClass) -> &'static str {
    match c {
        DurabilityClass::PowerSafe => "power-safe",
        DurabilityClass::FlushRequired => "flush-required",
        DurabilityClass::Unverified => "unverified",
        DurabilityClass::Unsafe => "unsafe",
    }
}

fn open_name(o: DurableOpen) -> &'static str {
    match o {
        DurableOpen::Allowed => "allowed",
        DurableOpen::Overridden => "overridden",
        DurableOpen::RefusedUnsafe => "refused-unsafe",
        DurableOpen::RefusedUnverified => "refused-unverified",
    }
}

#[allow(deprecated)] // a name on its way out is one until then
fn reason_name(r: Reason) -> &'static str {
    match r {
        Reason::FsUnsafe => "fs-unsafe",
        Reason::FsUnqualified => "fs-unqualified",
        Reason::DataJournal => "data-journal",
        Reason::NoBarrier => "no-barrier",
        Reason::SyncDisabled => "sync-disabled",
        Reason::InodeFlags => "inode-flags",
        Reason::WeakErrorMode => "weak-error-mode",
        Reason::FlushSuppressed => "flush-suppressed",
        Reason::FlushUnsupported => "flush-unsupported",
        Reason::UserPowerProtection => "user-power-protection",
        Reason::ParityWriteHole => "parity-write-hole",
        Reason::WriteBehind => "write-behind",
        Reason::CacheLayer => "cache-layer",
        Reason::AllocatingLayer => "allocating-layer",
        Reason::Hypervisor => "hypervisor",
        Reason::FilterDriver => "filter-driver",
        Reason::UntrustedBus => "untrusted-bus",
        Reason::BackupFailed => "backup-failed",
        Reason::CacheStateUnknown => "cache-state-unknown",
        Reason::FullFlushUnsupported => "full-flush-unsupported",
        Reason::KnownBug => "known-bug",
        Reason::DeviceNotInternal => "device-not-internal",
        Reason::RemoteTarget => "remote-target",
        Reason::StoragePool => "storage-pool",
        Reason::MountUnread => "mount-unread",
        Reason::CertificateDiffers => "certificate-differs",
        Reason::SyncedFolder => "synced-folder",
    }
}

fn missing_name(m: Missing) -> &'static str {
    match m {
        Missing::Identify => "identify",
        Missing::Smart => "smart",
        Missing::CachePresence => "cache-presence",
        Missing::CacheEnabled => "cache-enabled",
        Missing::OsCacheMode => "os-cache-mode",
        Missing::AtomicFields => "atomic-fields",
        Missing::DioAlignment => "dio-alignment",
        Missing::Stack => "stack",
        Missing::MountOptions => "mount-options",
        Missing::InodeFlags => "inode-flags",
        Missing::PageCache => "page-cache",
    }
}

fn platform_name(p: PlatformKind) -> &'static str {
    match p {
        PlatformKind::Linux => "linux",
        PlatformKind::Windows => "windows",
        PlatformKind::MacOs => "macos",
        PlatformKind::Sim => "sim",
    }
}

fn privilege_name(p: Privilege) -> &'static str {
    match p {
        Privilege::Full => "full",
        Privilege::Unprivileged => "unprivileged",
    }
}

fn hypervisor_name(h: Hypervisor) -> &'static str {
    match h {
        Hypervisor::Kvm => "kvm",
        Hypervisor::HyperV => "hyper-v",
        Hypervisor::Vmware => "vmware",
        Hypervisor::Xen => "xen",
        Hypervisor::Nitro => "nitro",
        Hypervisor::Other => "other",
    }
}

fn bus_name(b: Bus) -> Option<&'static str> {
    Some(match b {
        Bus::Nvme => "nvme",
        Bus::Sata => "sata",
        Bus::Scsi => "scsi",
        Bus::Usb => "usb",
        Bus::Virtual => "virtual",
        Bus::Remote => "remote",
        Bus::Ram => "ram",
        Bus::Unknown => return None,
    })
}

fn cache_mode_name(m: OsCacheMode) -> Option<&'static str> {
    match m {
        OsCacheMode::WriteBack => Some("write-back"),
        OsCacheMode::WriteThrough => Some("write-through"),
        OsCacheMode::Unknown => None,
    }
}

fn fs_name(k: FsKind) -> &'static str {
    match k {
        FsKind::Raw => "raw",
        FsKind::Ext4 => "ext4",
        FsKind::Xfs => "xfs",
        FsKind::Ntfs => "ntfs",
        FsKind::Refs => "refs",
        FsKind::Apfs => "apfs",
        FsKind::Hfs => "hfs",
        FsKind::Btrfs => "btrfs",
        FsKind::Zfs => "zfs",
        FsKind::Bcachefs => "bcachefs",
        FsKind::F2fs => "f2fs",
        FsKind::Ntfs3 => "ntfs3",
        FsKind::Tmpfs => "tmpfs",
        FsKind::Fuse => "fuse",
        FsKind::Network => "network",
        FsKind::Overlay => "overlay",
        FsKind::Fat => "fat",
        FsKind::Passthrough => "passthrough",
        FsKind::Sim => "sim",
        FsKind::Other => "other",
    }
}

fn shared_name(s: SharedExtents) -> Option<&'static str> {
    match s {
        SharedExtents::NotAsked => Some("not-asked"),
        SharedExtents::No => Some("no"),
        SharedExtents::Yes => Some("yes"),
        SharedExtents::Unknown => None,
        SharedExtents::Undetectable => Some("undetectable"),
    }
}

fn layer_name(l: StackLayer) -> &'static str {
    match l {
        StackLayer::Linear => "linear",
        StackLayer::Crypt => "crypt",
        StackLayer::Thin => "thin",
        StackLayer::WriteBackCache => "write-back-cache",
        StackLayer::Mirror => "mirror",
        StackLayer::ParityProtected => "parity-protected",
        StackLayer::ParityUnprotected => "parity-unprotected",
        StackLayer::WriteBehind => "write-behind",
        StackLayer::Loop => "loop",
        StackLayer::Dedupe => "dedupe",
        StackLayer::VirtualDisk => "virtual-disk",
        StackLayer::Filter => "filter",
        StackLayer::Pool => "pool",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::class::{CertId, ReasonSet};
    use crate::decide::{Trust, decide};
    use crate::set::Flag;

    fn whole(ev: &Evidence, names: bool) -> String {
        let mut p = Private::new(names);
        let parts = learned(ev, &decide(ev, &Trust::default()), &mut p);
        text("probe", p, parts)
    }

    /// A line of the text, without its indentation and comma.
    fn has(text: &str, line: &str) -> bool {
        text.lines()
            .any(|l| l.trim_start().trim_end_matches(',') == line)
    }

    #[test]
    fn test_values_are_written_as_json() {
        let all = Json::Obj(vec![
            ("a", Json::List(vec![Json::Null, Json::Bool(true)])),
            ("b", Json::List(Vec::new())),
            ("c", Json::Obj(Vec::new())),
            ("d", Json::Num(u64::MAX)),
            ("e", Json::Code(-5)),
        ]);
        let want = "{\n  \"a\": [\n    null,\n    true\n  ],\n  \"b\": [],\n  \"c\": {},\n  \
                    \"d\": 18446744073709551615,\n  \"e\": -5\n}";
        assert_eq!(all.written(), want);
    }

    /// What a drive says of itself is any text: quotes, control characters,
    /// letters beyond ASCII.
    #[test]
    fn test_text_is_escaped() {
        let text = "a\"b\\c\n\0\u{1f} \u{7f}é\u{1f600}";
        let want = "\"a\\\"b\\\\c\\u000a\\u0000\\u001f \u{7f}é\u{1f600}\"";
        assert_eq!(Json::str(text).written(), want);
    }

    /// Changing one of these breaks the programs that read a report. Add
    /// to the list, and to `docs/API.md`; change nothing in it.
    #[test]
    fn test_the_names() {
        let reasons: Vec<_> = Reason::ALL.iter().map(|r| reason_name(*r)).collect();
        assert_eq!(
            reasons.join(" "),
            "fs-unsafe fs-unqualified data-journal no-barrier sync-disabled inode-flags \
             weak-error-mode flush-suppressed flush-unsupported user-power-protection \
             parity-write-hole write-behind cache-layer allocating-layer hypervisor \
             filter-driver untrusted-bus backup-failed cache-state-unknown \
             full-flush-unsupported known-bug device-not-internal remote-target storage-pool \
             mount-unread certificate-differs synced-folder"
        );
        let missing: Vec<_> = Missing::ALL.iter().map(|m| missing_name(*m)).collect();
        assert_eq!(
            missing.join(" "),
            "identify smart cache-presence cache-enabled os-cache-mode atomic-fields \
             dio-alignment stack mount-options inode-flags page-cache"
        );
        use DurabilityClass::{FlushRequired, PowerSafe, Unsafe, Unverified};
        assert_eq!(
            [PowerSafe, FlushRequired, Unverified, Unsafe].map(class_name),
            ["power-safe", "flush-required", "unverified", "unsafe"]
        );
        use DurableOpen::{Allowed, Overridden, RefusedUnsafe, RefusedUnverified};
        assert_eq!(
            [Allowed, Overridden, RefusedUnsafe, RefusedUnverified].map(open_name),
            [
                "allowed",
                "overridden",
                "refused-unsafe",
                "refused-unverified"
            ]
        );
        use PlatformKind::{Linux, MacOs, Sim, Windows};
        assert_eq!(
            [Linux, Windows, MacOs, Sim].map(platform_name),
            ["linux", "windows", "macos", "sim"]
        );
        assert_eq!(
            [Privilege::Full, Privilege::Unprivileged].map(privilege_name),
            ["full", "unprivileged"]
        );
        use Hypervisor::{HyperV, Kvm, Nitro, Vmware, Xen};
        assert_eq!(
            [Kvm, HyperV, Vmware, Xen, Nitro, Hypervisor::Other].map(hypervisor_name),
            ["kvm", "hyper-v", "vmware", "xen", "nitro", "other"]
        );
        let buses = [
            Bus::Nvme,
            Bus::Sata,
            Bus::Scsi,
            Bus::Usb,
            Bus::Virtual,
            Bus::Remote,
            Bus::Ram,
        ];
        assert_eq!(
            buses.map(|b| bus_name(b).unwrap_or("-")),
            ["nvme", "sata", "scsi", "usb", "virtual", "remote", "ram"]
        );
        assert_eq!(bus_name(Bus::Unknown), None);
        use OsCacheMode::{WriteBack, WriteThrough};
        assert_eq!(
            [WriteBack, WriteThrough, OsCacheMode::Unknown].map(cache_mode_name),
            [Some("write-back"), Some("write-through"), None]
        );
        let kinds = [
            FsKind::Raw,
            FsKind::Ext4,
            FsKind::Xfs,
            FsKind::Ntfs,
            FsKind::Refs,
            FsKind::Apfs,
            FsKind::Hfs,
            FsKind::Btrfs,
            FsKind::Zfs,
            FsKind::Bcachefs,
            FsKind::F2fs,
            FsKind::Ntfs3,
            FsKind::Tmpfs,
            FsKind::Fuse,
            FsKind::Network,
            FsKind::Overlay,
            FsKind::Fat,
            FsKind::Passthrough,
            FsKind::Sim,
            FsKind::Other,
        ];
        assert_eq!(
            kinds.map(fs_name).join(" "),
            "raw ext4 xfs ntfs refs apfs hfs btrfs zfs bcachefs f2fs ntfs3 tmpfs fuse network \
             overlay fat passthrough sim other"
        );
        use SharedExtents::{No, NotAsked, Undetectable, Unknown, Yes};
        assert_eq!(
            [NotAsked, No, Yes, Unknown, Undetectable].map(shared_name),
            [
                Some("not-asked"),
                Some("no"),
                Some("yes"),
                None,
                Some("undetectable")
            ]
        );
        let layers = [
            StackLayer::Linear,
            StackLayer::Crypt,
            StackLayer::Thin,
            StackLayer::WriteBackCache,
            StackLayer::Mirror,
            StackLayer::ParityProtected,
            StackLayer::ParityUnprotected,
            StackLayer::WriteBehind,
            StackLayer::Loop,
            StackLayer::Dedupe,
            StackLayer::VirtualDisk,
            StackLayer::Filter,
            StackLayer::Pool,
        ];
        assert_eq!(
            layers.map(layer_name).join(" "),
            "linear crypt thin write-back-cache mirror parity-protected parity-unprotected \
             write-behind loop dedupe virtual-disk filter pool"
        );
    }

    /// Every label, and what it rests on.
    #[test]
    fn test_labels() {
        let mut d = decide(&Evidence::unknown(PlatformKind::Sim), &Trust::default());
        let mut of = |l| {
            d.label = l;
            class(&d).written()
        };
        let t = of(ReceiptLabel::Evidence);
        assert!(has(&t, "\"label\": \"evidence\"") && has(&t, "\"certificate\": null"));
        assert!(has(&t, "\"overridden\": null"), "{t}");
        let t = of(ReceiptLabel::Certified(CertId(0xab)));
        assert!(has(&t, "\"label\": \"certified\"") && has(&t, "\"certificate\": \"0xab\""));
        let t = of(ReceiptLabel::Attested(CertId(1)));
        assert!(has(&t, "\"label\": \"attested\"") && has(&t, "\"certificate\": \"0x1\""));
        let t = of(ReceiptLabel::Overridden(
            ReasonSet::new().with(Reason::NoBarrier),
        ));
        assert!(has(&t, "\"label\": \"overridden\""), "{t}");
        assert!(
            t.contains("\"overridden\": [\n    \"no-barrier\"\n  ]"),
            "{t}"
        );
    }

    /// The names are told only when asked for, and each one withheld is
    /// said once.
    #[test]
    fn test_names_are_withheld_unless_asked_for() {
        let mut ev = Evidence::unknown(PlatformKind::MacOs);
        let mac = |path: &str, serial: &str| {
            let mut d = DeviceId::node(DeviceNode::Mac {
                device_path: path.to_owned(),
            });
            d.add_name(serial);
            d
        };
        ev.device.identity = DeviceIdentity::new(
            vec![mac("path-one", "serial-one"), mac("path-two", "serial-two")],
            true,
        );
        ev.device.members = vec![mac("path-three", "serial-three")];
        ev.fs.device = Some(0xfeed);
        ev.fs.sync = SyncProgram::Found(Some("sync-of-someone".to_owned()));
        let secret = [
            "path-one",
            "path-two",
            "path-three",
            "serial-one",
            "serial-two",
            "serial-three",
            "0xfeed",
            "sync-of-someone",
        ];
        let without = whole(&ev, false);
        for s in secret {
            assert!(!without.contains(s), "{s} in {without}");
        }
        let keys = [
            "device.disks.node",
            "device.disks.names",
            "device.members.node",
            "device.members.names",
            "filesystem.sync_program",
            "filesystem.device",
        ];
        for k in keys {
            assert_eq!(without.matches(&format!("\"{k}\"")).count(), 1, "{k}");
        }
        assert!(has(&without, "\"synced\": true"), "{without}");
        let with = whole(&ev, true);
        for s in secret {
            assert!(with.contains(s), "{s} not in {with}");
        }
        assert!(has(&with, "\"withheld\": []"), "{with}");
        // Nothing to withhold: nothing said.
        let none = whole(&Evidence::unknown(PlatformKind::Linux), false);
        assert!(has(&none, "\"withheld\": []"), "{none}");
    }

    /// A disk's serial number inside its model or firmware text is withheld
    /// like the number itself; a text without it is told.
    #[test]
    fn test_a_serial_number_inside_the_model_is_withheld() {
        let on = |name: &str, model: &str, member: bool| {
            let mut ev = Evidence::unknown(PlatformKind::Windows);
            let mut disk = DeviceId::node(DeviceNode::Windows { disk: 1 });
            disk.add_name(name);
            if member {
                ev.device.members = vec![disk];
            } else {
                ev.device.identity = DeviceIdentity::new(vec![disk], true);
            }
            ev.device.model = Some(model.to_owned());
            ev.device.firmware = Some(format!("1.0 {model}"));
            ev
        };
        for (name, model) in [
            ("S5GXNX0R123456", "ACME USB Bridge S5GXNX0R123456"),
            ("s5gx nx0r-1234", "ACME S5GXNX0R1234"),
            ("6479_A7A5_0A50_05F4.", "ACME 6479A7A50A5005F4"),
            ("eui.0025385b71b0c1d2", "ACME 0025385B71B0C1D2"),
            ("ab12", "ACME AB12"),
        ] {
            for member in [false, true] {
                let ev = on(name, model, member);
                let t = whole(&ev, false);
                assert!(!t.contains("ACME"), "{name}: {t}");
                for k in ["device.model", "device.firmware"] {
                    assert_eq!(t.matches(&format!("\"{k}\"")).count(), 1, "{t}");
                }
                let t = whole(&ev, true);
                assert!(has(&t, &format!("\"model\": \"{model}\"")), "{t}");
            }
        }
        // Another number, and one too short to name a disk.
        for (name, model) in [("S5GXNX0R123456", "ACME S5GX"), ("1tb", "ACME 1TB")] {
            let t = whole(&on(name, model, false), false);
            assert!(has(&t, &format!("\"model\": \"{model}\"")), "{t}");
            assert!(!t.contains("device.model"), "{t}");
        }
    }

    type Set = fn(&mut Evidence);

    /// Each fact of the drive and the folder moves its own key and no other:
    /// two taken for each other are found.
    #[test]
    fn test_each_fact_has_its_own_key() {
        let facts: &[(&str, Set)] = &[
            ("capacity", |e| e.device.capacity = Some(77)),
            ("awupf", |e| e.device.atomic.awupf = Some(77)),
            ("nsabp", |e| e.device.atomic.nsabp = true),
            ("nawupf", |e| e.device.atomic.nawupf = 77),
            ("nabspf", |e| e.device.atomic.nabspf = 77),
            ("nabo", |e| e.device.atomic.nabo = 77),
            ("numa_node", |e| e.device.numa_node = Some(77)),
            ("multi_controller", |e| e.device.multi_controller = true),
            ("internal", |e| e.device.internal = Tri::Yes),
            ("cache_present", |e| e.device.cache_present = Tri::Yes),
            ("cache_enabled", |e| e.device.cache_enabled = Tri::Yes),
            ("os_flush_supported", |e| {
                e.device.os_flush_supported = Tri::Yes;
            }),
            ("user_power_protection", |e| {
                e.device.user_power_protection = Tri::Yes;
            }),
            ("backup_failed", |e| e.device.backup_failed = Tri::Yes),
            ("fua_supported", |e| e.device.fua_supported = Tri::Yes),
            ("logical_block", |e| e.device.logical_block = 77),
            ("physical_block", |e| e.device.physical_block = 77),
            ("optimal_write", |e| e.device.optimal_write = 77),
            ("max_transfer", |e| e.device.max_transfer = 77),
            ("data_journal", |e| e.fs.data_journal = true),
            ("no_barrier", |e| e.fs.no_barrier = true),
            ("sync_disabled", |e| e.fs.sync_disabled = true),
            ("weak_error_mode", |e| e.fs.weak_error_mode = true),
            ("transformed", |e| e.fs.transformed = true),
            ("cow", |e| e.fs.cow = Tri::Yes),
            ("direct_io", |e| e.fs.direct_io = Tri::Yes),
            ("full_flush", |e| e.fs.full_flush = Tri::Yes),
            ("dir_flush", |e| e.fs.dir_flush = Tri::Yes),
            ("os_atomic_unit", |e| e.fs.os_atomic_unit = 77),
            ("dio_mem_align", |e| e.fs.dio_mem_align = 77),
            ("dio_offset_align", |e| e.fs.dio_offset_align = 77),
        ];
        let facts_of = |ev: &Evidence| -> Vec<String> {
            let t = whole(ev, true);
            let from = t.find("\n  \"device\"").unwrap_or_else(|| panic!("{t}"));
            t[from..].lines().map(str::to_owned).collect()
        };
        let none = Evidence::unknown(PlatformKind::Sim);
        let before = facts_of(&none);
        for (key, set) in facts {
            let mut ev = none.clone();
            set(&mut ev);
            let after = facts_of(&ev);
            assert_eq!(before.len(), after.len(), "{key}");
            let moved: Vec<_> = before
                .iter()
                .zip(&after)
                .filter(|(a, b)| a != b)
                .map(|(_, b)| b.trim().trim_end_matches(','))
                .collect();
            let want = [format!("\"{key}\": 77"), format!("\"{key}\": true")];
            assert_eq!(moved.len(), 1, "{key}: {moved:?}");
            assert!(want.iter().any(|w| w == moved[0]), "{key}: {moved:?}");
        }
    }

    /// What nobody could look for is `null`, not "no".
    #[test]
    fn test_not_known_is_null() {
        let mut ev = Evidence::unknown(PlatformKind::Linux);
        let t = whole(&ev, false);
        for k in ["data_journal", "no_barrier", "sync_disabled"] {
            assert!(has(&t, &format!("\"{k}\": false")), "{k} in {t}");
        }
        assert!(has(&t, "\"stack\": []") && has(&t, "\"atomic\": {"), "{t}");
        assert!(has(&t, "\"logical_block\": null"), "{t}");
        assert!(has(&t, "\"synced\": null"), "{t}");
        for m in Missing::ALL {
            ev.missing.insert(*m);
        }
        let t = whole(&ev, false);
        for k in [
            "data_journal",
            "no_barrier",
            "sync_disabled",
            "weak_error_mode",
            "transformed",
            "multi_controller",
            "atomic",
            "stack",
            "members",
        ] {
            assert!(has(&t, &format!("\"{k}\": null")), "{k} in {t}");
        }
        // What was seen all the same is said.
        ev.fs.no_barrier = true;
        ev.stack.push(StackLayer::Loop);
        let t = whole(&ev, false);
        assert!(has(&t, "\"no_barrier\": true"), "{t}");
        assert!(has(&t, "\"loop\""), "{t}");
        assert!(has(&t, "\"sync_disabled\": null"), "{t}");
    }
}
