//! The class decision: evidence in, durability class out.
//!
//! A pure, total function with no I/O, so every rule is tested by a table and
//! the same decision is reproducible from a printed report. The rules, in the
//! order they apply:
//!
//! 1. **Unsafe** when anything in the stack is known to drop or fake
//!    durability: an unsafe filesystem (tmpfs, FUSE, network, overlay, FAT,
//!    pass-through, bcachefs), data journaling, no barriers, disabled syncs,
//!    compressed or software-encrypted files, buffered I/O behind a direct
//!    open, flushes unsupported or suppressed, Windows "turn off write-cache
//!    buffer flushing", parity RAID with a write hole, a RAM disk, or a
//!    missing full-flush primitive on macOS.
//! 2. **Unverified** when the evidence could hide suppressed flushes: an
//!    unqualified filesystem, weak error modes, write-through reported over an
//!    unreadable cache state, USB bridges, write-behind mirrors, filter
//!    drivers, loop devices, a hypervisor, or mount
//!    options or file flags that could not be read; or a failed power-loss
//!    backup on a drive that does not report a volatile cache, whose flushes
//!    may do nothing. An attestation lifts this to flush-required.
//! 3. Otherwise **power-safe** only when the device itself reports no volatile
//!    cache, its health shows the backup capacitors working, and no layer can
//!    allocate on overwrite, cache writes, or (Linux) is unknown; or, on the
//!    same conditions but for the cache report, when store-io's own list
//!    holds a power-safe certificate for the exact drive. A device reporting
//!    no cache with unreadable health is flush-required, flagged as a
//!    power-safe candidate. macOS is never power-safe.
//! 4. Otherwise **flush-required** when the OS passes flushes to a device with
//!    a volatile cache.
//!
//! Operating-system cache toggles, vendor tables, timings and a caller's word
//! never promote to power-safe.

use crate::certificate::{CERTIFICATES, Certificate, Match, find};
use crate::class::{CertId, DurabilityClass, Missing, MissingSet, Reason, ReasonSet, ReceiptLabel};
use crate::evidence::{
    Bus, Evidence, FsKind, OsCacheMode, PlatformKind, StackLayer, SyncProgram, Tri,
};

/// Caller-supplied trust inputs. Every field is an explicit, reported choice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Trust {
    /// An operator attestation for this stack: lifts unverified to flush-required.
    pub attestation: Option<CertId>,
    /// Allow durable opens on unverified or unsafe devices; every receipt is
    /// labelled overridden and the most conservative primitive is used.
    pub override_refusal: bool,
    /// What to do in a folder that a cloud program syncs.
    pub synced_folders: SyncedFolders,
}

/// What a writable open does in a folder that a cloud program syncs
/// ([`SyncProgram::Found`]). Such a program may remove, replace or copy the
/// store's file while it is in use, which no flush prevents. A read-only
/// open always goes ahead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyncedFolders {
    /// No new store is made there; one that is there already opens, and its
    /// report warns ([`Reason::SyncedFolder`]).
    #[default]
    NoNewStore,
    /// Nothing is made there, and nothing there is opened for writing or
    /// replaced by a swap.
    Refuse,
    /// New stores too, with the warning.
    Allow,
}

impl Trust {
    /// Sets [`Self::attestation`].
    #[must_use]
    pub const fn with_attestation(mut self, attestation: CertId) -> Self {
        self.attestation = Some(attestation);
        self
    }

    /// Sets [`Self::override_refusal`].
    #[must_use]
    pub const fn with_override_refusal(mut self, override_refusal: bool) -> Self {
        self.override_refusal = override_refusal;
        self
    }

    /// Sets [`Self::synced_folders`].
    #[must_use]
    pub const fn with_synced_folders(mut self, synced_folders: SyncedFolders) -> Self {
        self.synced_folders = synced_folders;
        self
    }

    /// Whether these settings let a store be made (`new`) or opened for
    /// writing in the folder `ev` was read of.
    #[doc(hidden)]
    #[must_use]
    pub const fn admits_folder(&self, ev: &Evidence, new: bool) -> bool {
        !matches!(ev.fs.sync, SyncProgram::Found(_))
            || match self.synced_folders {
                SyncedFolders::Allow => true,
                SyncedFolders::NoNewStore => !new,
                SyncedFolders::Refuse => false,
            }
    }
}

/// Whether a durable open may proceed.
///
/// A later release may add an answer. Ask [`Self::proceeds`] rather than
/// match; in a `match`, let the wildcard arm refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DurableOpen {
    /// Allowed on the evidence, a certificate or an attestation.
    Allowed,
    /// Allowed only because the caller overrode a refusal.
    Overridden,
    /// Refused: the stack is unsafe.
    RefusedUnsafe,
    /// Refused: the evidence is incomplete.
    RefusedUnverified,
}

impl DurableOpen {
    /// Whether a durable open goes ahead, on the class's own standing or by
    /// the caller's override.
    #[inline]
    #[must_use]
    pub const fn proceeds(self) -> bool {
        matches!(self, Self::Allowed | Self::Overridden)
    }
}

/// The outcome of [`decide`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClassDecision {
    /// The class.
    pub class: DurabilityClass,
    /// The label every receipt minted under this decision carries.
    pub label: ReceiptLabel,
    /// Why the class is not power-safe, why it was refused, or why no
    /// certificate counts ([`Reason::CertificateDiffers`]). That one a
    /// power-safe store can carry too, and [`Reason::SyncedFolder`], which
    /// is about the folder and says nothing of the drive.
    pub reasons: ReasonSet,
    /// Evidence that could not be obtained.
    pub missing: MissingSet,
    /// The device reports no volatile cache, or has a power-safe
    /// certificate, but its health could not be read.
    pub power_safe_candidate: bool,
    /// Whether a durable open may proceed.
    pub durable_open: DurableOpen,
}

impl ClassDecision {
    /// Whether durable writes must use the flush path (true for every class
    /// except power-safe, including overridden opens).
    #[must_use]
    pub fn needs_flush(&self) -> bool {
        self.class.needs_flush()
    }
}

/// Decides the durability class of a path from its evidence.
///
/// A file that may share blocks ([`FsFacts::shared`], as a writable open
/// found it, PLANNING R5.7) is an allocating layer: the class is at most
/// `FlushRequired`, and where the store is allowed on its evidence
/// `AllocatingLayer` is among the reasons (a refusal or an attestation
/// reports its own), since a write into a shared block allocates (its
/// new mapping is made durable by the flush). When sharing alone keeps
/// the class from `PowerSafe`, the class is `FlushRequired` under the
/// same label (a certificate's, or the evidence's), not the check of
/// whether flushes reach the device, which could refuse the store and so
/// leave it never unshared.
///
/// A folder that a cloud program syncs leaves the class as it is, for that
/// is what the drive does; [`Reason::SyncedFolder`] is among the reasons,
/// and [`Trust::admits_folder`] says whether a store may be there.
///
/// [`FsFacts::shared`]: crate::evidence::FsFacts::shared
#[must_use]
pub fn decide(ev: &Evidence, trust: &Trust) -> ClassDecision {
    let mut d = decide_by(ev, trust, CERTIFICATES);
    if matches!(ev.fs.sync, SyncProgram::Found(_)) {
        d.reasons.insert(Reason::SyncedFolder);
    }
    d
}

/// [`decide`] with `list` for the certificates.
fn decide_by(ev: &Evidence, trust: &Trust, list: &[Certificate]) -> ClassDecision {
    let unsafe_r = unsafe_reasons(ev);
    let unverified_r = unverified_reasons(ev);
    let missing = ev.missing;

    if !unsafe_r.is_empty() {
        return refused(
            DurabilityClass::Unsafe,
            unsafe_r.union(unverified_r),
            missing,
            trust,
        );
    }
    if !unverified_r.is_empty() {
        return unverified(unverified_r, missing, trust);
    }

    let d = &ev.device;
    let mut reasons = ReasonSet::new();
    let allocating = ev.stack.iter().any(|l| {
        matches!(
            l,
            StackLayer::Thin | StackLayer::Dedupe | StackLayer::VirtualDisk
        )
    }) || ev.fs.cow == Tri::Yes;
    let cache_layer = ev.stack.contains(&StackLayer::WriteBackCache);
    let sharing = ev.fs.shared.may_share();
    if allocating || sharing {
        reasons.insert(Reason::AllocatingLayer);
    }
    if cache_layer {
        reasons.insert(Reason::CacheLayer);
    }
    // A layer the walk could not name, or a disk it could not reach, may
    // hold writes the others do not (Windows never lists its layers: its
    // class driver's answers cover the volume).
    let unknown_layer = ev.platform == PlatformKind::Linux && missing.contains(Missing::Stack);
    let ps_blocked_other =
        allocating || cache_layer || unknown_layer || ev.platform == PlatformKind::MacOs;
    let ps_blocked = ps_blocked_other || sharing;
    // Sharing alone keeps the class from PowerSafe: FlushRequired.
    let only_sharing = sharing && !ps_blocked_other;

    let certificate = match find(ev, list) {
        Match::Holds(c) => Some(c),
        Match::Differs => {
            reasons.insert(Reason::CertificateDiffers);
            None
        }
        Match::Unlisted => None,
    };
    let power_certificate = certificate.filter(|c| c.class == DurabilityClass::PowerSafe);
    if let Some(c) = power_certificate.filter(|_| d.backup_failed == Tri::No) {
        if !ps_blocked {
            return allowed(
                DurabilityClass::PowerSafe,
                ReceiptLabel::Certified(c.id),
                reasons,
                missing,
                false,
            );
        }
        // Where the certificate alone would have made it PowerSafe.
        if only_sharing {
            return allowed(
                DurabilityClass::FlushRequired,
                ReceiptLabel::Certified(c.id),
                reasons,
                missing,
                false,
            );
        }
    }
    // What it acknowledged may be lost, and a flush helps only where the
    // drive says it has a volatile cache: one that says it has none may do
    // nothing on a flush (NVMe base specification, Flush), whatever the OS
    // passes on.
    if d.cache_present != Tri::Yes && d.backup_failed == Tri::Yes {
        reasons.insert(Reason::BackupFailed);
        return unverified(reasons, missing, trust);
    }
    if d.cache_present == Tri::No && only_sharing {
        // Still a power-safe candidate where its health could not be read.
        return allowed(
            DurabilityClass::FlushRequired,
            ReceiptLabel::Evidence,
            reasons,
            missing,
            d.backup_failed == Tri::Unknown,
        );
    }
    if d.cache_present == Tri::No && !ps_blocked {
        return match d.backup_failed {
            Tri::No => allowed(
                DurabilityClass::PowerSafe,
                ReceiptLabel::Evidence,
                reasons,
                missing,
                false,
            ),
            _ => allowed(
                DurabilityClass::FlushRequired,
                ReceiptLabel::Evidence,
                reasons,
                missing,
                true,
            ),
        };
    }
    if flushes_reach_device(ev) {
        // A certificate for the drive's flushes: they were shown honest.
        let label = match certificate {
            Some(c)
                if c.class == DurabilityClass::FlushRequired
                    && !ps_blocked_other
                    && d.backup_failed != Tri::Yes =>
            {
                ReceiptLabel::Certified(c.id)
            }
            _ => ReceiptLabel::Evidence,
        };
        let health_unread =
            power_certificate.is_some() && !ps_blocked_other && d.backup_failed == Tri::Unknown;
        return allowed(
            DurabilityClass::FlushRequired,
            label,
            reasons,
            missing,
            health_unread,
        );
    }
    reasons.insert(Reason::CacheStateUnknown);
    unverified(reasons, missing, trust)
}

/// `Unverified` for `reasons`: refused, or `FlushRequired` where the caller
/// attests that flushes reach the device.
fn unverified(reasons: ReasonSet, missing: MissingSet, trust: &Trust) -> ClassDecision {
    let Some(id) = trust.attestation else {
        return refused(DurabilityClass::Unverified, reasons, missing, trust);
    };
    allowed(
        DurabilityClass::FlushRequired,
        ReceiptLabel::Attested(id),
        reasons,
        missing,
        false,
    )
}

/// Whether the OS is known to pass flushes to the device.
fn flushes_reach_device(ev: &Evidence) -> bool {
    match ev.platform {
        PlatformKind::Windows => ev.device.os_flush_supported == Tri::Yes,
        PlatformKind::MacOs => ev.fs.full_flush == Tri::Yes,
        PlatformKind::Linux | PlatformKind::Sim => {
            ev.device.os_cache_mode == OsCacheMode::WriteBack
        }
    }
}

fn unsafe_reasons(ev: &Evidence) -> ReasonSet {
    let mut r = ReasonSet::new();
    let fs = &ev.fs;
    let d = &ev.device;
    if matches!(
        fs.kind,
        FsKind::Tmpfs
            | FsKind::Fuse
            | FsKind::Network
            | FsKind::Overlay
            | FsKind::Fat
            | FsKind::Passthrough
            | FsKind::Bcachefs
    ) || d.bus == Bus::Ram
        || fs.direct_io == Tri::No
    {
        r.insert(Reason::FsUnsafe);
    }
    if fs.data_journal {
        r.insert(Reason::DataJournal);
    }
    if fs.no_barrier {
        r.insert(Reason::NoBarrier);
    }
    if fs.sync_disabled {
        r.insert(Reason::SyncDisabled);
    }
    if fs.transformed {
        r.insert(Reason::InodeFlags);
    }
    if ev.platform == PlatformKind::MacOs && fs.full_flush == Tri::No {
        r.insert(Reason::FullFlushUnsupported);
    }
    if ev.platform == PlatformKind::Windows {
        if d.os_flush_supported == Tri::No {
            r.insert(Reason::FlushUnsupported);
        }
        if d.user_power_protection == Tri::Yes {
            r.insert(Reason::UserPowerProtection);
        }
    }
    if d.os_cache_mode == OsCacheMode::WriteThrough
        && d.cache_present == Tri::Yes
        && d.cache_enabled != Tri::No
    {
        r.insert(Reason::FlushSuppressed);
    }
    // What it acknowledged may be lost, and no flush is sent to it (Windows
    // answers for its flushes above).
    if matches!(ev.platform, PlatformKind::Linux | PlatformKind::Sim)
        && d.os_cache_mode == OsCacheMode::WriteThrough
        && d.cache_present == Tri::No
        && d.backup_failed == Tri::Yes
    {
        r.insert(Reason::BackupFailed);
    }
    if ev.stack.contains(&StackLayer::ParityUnprotected) {
        r.insert(Reason::ParityWriteHole);
    }
    r
}

fn unverified_reasons(ev: &Evidence) -> ReasonSet {
    let mut r = ReasonSet::new();
    let fs = &ev.fs;
    let d = &ev.device;
    if matches!(
        fs.kind,
        FsKind::Refs
            | FsKind::Hfs
            | FsKind::Btrfs
            | FsKind::Zfs
            | FsKind::F2fs
            | FsKind::Ntfs3
            | FsKind::Other
    ) {
        r.insert(Reason::FsUnqualified);
    }
    // An option or flag that was not read may be the one that drops
    // flushes.
    if ev.missing.contains(Missing::MountOptions) || ev.missing.contains(Missing::InodeFlags) {
        r.insert(Reason::MountUnread);
    }
    if fs.weak_error_mode {
        r.insert(Reason::WeakErrorMode);
    }
    if ev.platform == PlatformKind::MacOs && fs.full_flush == Tri::Unknown {
        r.insert(Reason::FullFlushUnsupported);
    }
    // macOS qualifies only a built-in device: an external drive's bridge
    // may complete `F_FULLFSYNC` early, and a disk image's backing file is
    // another file system's data.
    if ev.platform == PlatformKind::MacOs && d.internal != Tri::Yes {
        r.insert(Reason::DeviceNotInternal);
    }
    if d.os_cache_mode == OsCacheMode::WriteThrough && d.cache_present == Tri::Unknown {
        r.insert(Reason::CacheStateUnknown);
    }
    if d.bus == Bus::Usb {
        r.insert(Reason::UntrustedBus);
    }
    if ev.stack.contains(&StackLayer::WriteBehind) {
        r.insert(Reason::WriteBehind);
    }
    if ev.stack.contains(&StackLayer::Filter) {
        r.insert(Reason::FilterDriver);
    }
    if ev.stack.contains(&StackLayer::Loop) {
        r.insert(Reason::AllocatingLayer);
    }
    if ev.hypervisor.is_some() || d.bus == Bus::Virtual {
        r.insert(Reason::Hypervisor);
    }
    if d.bus == Bus::Remote {
        r.insert(Reason::RemoteTarget);
    }
    if ev.stack.contains(&StackLayer::Pool) {
        r.insert(Reason::StoragePool);
    }
    r
}

fn allowed(
    class: DurabilityClass,
    label: ReceiptLabel,
    reasons: ReasonSet,
    missing: MissingSet,
    power_safe_candidate: bool,
) -> ClassDecision {
    ClassDecision {
        class,
        label,
        reasons,
        missing,
        power_safe_candidate,
        durable_open: DurableOpen::Allowed,
    }
}

fn refused(
    class: DurabilityClass,
    reasons: ReasonSet,
    missing: MissingSet,
    trust: &Trust,
) -> ClassDecision {
    let (durable_open, label) = if trust.override_refusal {
        (DurableOpen::Overridden, ReceiptLabel::Overridden(reasons))
    } else if class == DurabilityClass::Unsafe {
        (DurableOpen::RefusedUnsafe, ReceiptLabel::Evidence)
    } else {
        (DurableOpen::RefusedUnverified, ReceiptLabel::Evidence)
    };
    ClassDecision {
        class,
        label,
        reasons,
        missing,
        power_safe_candidate: false,
        durable_open,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::certificate::tests::{become_listed, listed};
    use crate::class::Missing;
    use crate::evidence::{Hypervisor, SharedExtents};

    #[test]
    fn test_only_an_allowed_or_overridden_open_proceeds() {
        assert!(DurableOpen::Allowed.proceeds() && DurableOpen::Overridden.proceeds());
        assert!(!DurableOpen::RefusedUnsafe.proceeds());
        assert!(!DurableOpen::RefusedUnverified.proceeds());
    }

    #[test]
    fn test_trust_builders_set_their_fields() {
        let t = Trust::default()
            .with_attestation(CertId(2))
            .with_override_refusal(true);
        assert_eq!((t.attestation, t.override_refusal), (Some(CertId(2)), true));
    }

    /// A healthy consumer NVMe on Linux ext4: volatile cache, OS write-back.
    fn consumer_linux() -> Evidence {
        let mut ev = Evidence::unknown(PlatformKind::Linux);
        ev.fs.kind = FsKind::Ext4;
        ev.fs.direct_io = Tri::Yes;
        ev.device.bus = Bus::Nvme;
        ev.device.cache_present = Tri::Yes;
        ev.device.cache_enabled = Tri::Yes;
        ev.device.os_cache_mode = OsCacheMode::WriteBack;
        ev.device.backup_failed = Tri::No;
        ev
    }

    /// A PLP NVMe: no volatile cache, healthy, OS write-through.
    fn plp_linux() -> Evidence {
        let mut ev = consumer_linux();
        ev.device.cache_present = Tri::No;
        ev.device.cache_enabled = Tri::No;
        ev.device.os_cache_mode = OsCacheMode::WriteThrough;
        ev
    }

    /// The decision for the same stack on a drive certified as `as_class`.
    fn certified(ev: &Evidence, trust: &Trust, as_class: DurabilityClass) -> ClassDecision {
        let mut ev = ev.clone();
        become_listed(&mut ev);
        decide_by(&ev, trust, &[listed(3, as_class)])
    }

    /// [`certified`] as power-safe, on evidence alone.
    fn power_certified(ev: &Evidence) -> ClassDecision {
        certified(ev, &Trust::default(), DurabilityClass::PowerSafe)
    }

    const CERTIFIED: ReceiptLabel = ReceiptLabel::Certified(CertId(3));

    fn class(ev: &Evidence) -> (DurabilityClass, DurableOpen) {
        let d = decide(ev, &Trust::default());
        (d.class, d.durable_open)
    }

    #[test]
    fn test_consumer_nvme_is_flush_required() {
        assert_eq!(
            class(&consumer_linux()),
            (DurabilityClass::FlushRequired, DurableOpen::Allowed)
        );
    }

    #[test]
    fn test_plp_with_readable_health_is_power_safe() {
        assert_eq!(
            class(&plp_linux()),
            (DurabilityClass::PowerSafe, DurableOpen::Allowed)
        );
    }

    #[test]
    fn test_plp_without_smart_is_flush_required_candidate() {
        let mut ev = plp_linux();
        ev.device.backup_failed = Tri::Unknown;
        ev.missing.insert(Missing::Smart);
        let d = decide(&ev, &Trust::default());
        assert_eq!(d.class, DurabilityClass::FlushRequired);
        assert!(d.power_safe_candidate);
        assert!(d.missing.contains(Missing::Smart));
    }

    #[test]
    fn test_a_failed_backup_is_refused_whatever_the_os_flushes() {
        let mut ev = plp_linux();
        ev.device.backup_failed = Tri::Yes;
        let d = decide(&ev, &Trust::default());
        assert_eq!(d.class, DurabilityClass::Unsafe, "no flush is sent");
        assert!(d.reasons.contains(Reason::BackupFailed));
        let t = Trust {
            attestation: Some(CertId(3)),
            ..Trust::default()
        };
        assert_eq!(decide(&ev, &t).class, DurabilityClass::Unsafe);
        ev.device.os_cache_mode = OsCacheMode::Unknown;
        let d = decide(&ev, &Trust::default());
        assert_eq!(d.class, DurabilityClass::Unverified, "not known to be");
        assert!(d.reasons.contains(Reason::BackupFailed));
        ev.device.os_cache_mode = OsCacheMode::WriteBack;
        for cache in [Tri::No, Tri::Unknown] {
            ev.device.cache_present = cache;
            let d = decide(&ev, &Trust::default());
            assert_eq!(d.class, DurabilityClass::Unverified, "{cache:?}");
            assert_eq!(d.durable_open, DurableOpen::RefusedUnverified);
            assert!(d.reasons.contains(Reason::BackupFailed));
            let d = decide(&ev, &t);
            assert_eq!(d.class, DurabilityClass::FlushRequired);
            assert_eq!(d.label, ReceiptLabel::Attested(CertId(3)));
        }
        // A volatile cache reported: a flush empties it.
        ev.device.cache_present = Tri::Yes;
        let d = decide(&ev, &Trust::default());
        assert_eq!(d.class, DurabilityClass::FlushRequired);
        assert!(!d.reasons.contains(Reason::BackupFailed));
    }

    /// As above on Windows, whose class driver answers for its flushes.
    #[test]
    fn test_a_failed_backup_is_refused_on_windows() {
        let mut ev = plp_linux();
        ev.platform = PlatformKind::Windows;
        ev.device.os_cache_mode = OsCacheMode::Unknown;
        ev.device.os_flush_supported = Tri::Yes;
        assert_eq!(class(&ev).0, DurabilityClass::PowerSafe);
        ev.device.backup_failed = Tri::Yes;
        assert_eq!(class(&ev).0, DurabilityClass::Unverified);
        ev.device.cache_present = Tri::Yes;
        assert_eq!(class(&ev).0, DurabilityClass::FlushRequired);
    }

    #[test]
    fn test_os_write_through_over_volatile_cache_is_unsafe() {
        let mut ev = consumer_linux();
        ev.device.os_cache_mode = OsCacheMode::WriteThrough;
        let d = decide(&ev, &Trust::default());
        assert_eq!(d.class, DurabilityClass::Unsafe);
        assert!(d.reasons.contains(Reason::FlushSuppressed));
    }

    #[test]
    fn test_os_write_through_over_unknown_cache_is_unverified() {
        let mut ev = consumer_linux();
        ev.device.os_cache_mode = OsCacheMode::WriteThrough;
        ev.device.cache_present = Tri::Unknown;
        assert_eq!(class(&ev).0, DurabilityClass::Unverified);
    }

    #[test]
    fn test_each_unsafe_filesystem_and_mount_rule() {
        for kind in [
            FsKind::Tmpfs,
            FsKind::Fuse,
            FsKind::Network,
            FsKind::Overlay,
            FsKind::Fat,
            FsKind::Passthrough,
            FsKind::Bcachefs,
        ] {
            let mut ev = consumer_linux();
            ev.fs.kind = kind;
            assert_eq!(
                class(&ev),
                (DurabilityClass::Unsafe, DurableOpen::RefusedUnsafe),
                "{kind:?}"
            );
        }
        let edits: [fn(&mut Evidence); 5] = [
            |e| e.fs.data_journal = true,
            |e| e.fs.no_barrier = true,
            |e| e.fs.sync_disabled = true,
            |e| e.fs.transformed = true,
            |e| e.fs.direct_io = Tri::No,
        ];
        for edit in edits {
            let mut ev = consumer_linux();
            edit(&mut ev);
            assert_eq!(class(&ev).0, DurabilityClass::Unsafe);
        }
    }

    #[test]
    fn test_each_unverified_rule_and_attestation_lifts_it() {
        let edits: [fn(&mut Evidence); 8] = [
            |e| e.fs.kind = FsKind::Btrfs,
            |e| e.fs.weak_error_mode = true,
            |e| e.device.bus = Bus::Usb,
            |e| e.stack.push(StackLayer::WriteBehind),
            |e| e.stack.push(StackLayer::Loop),
            |e| e.hypervisor = Some(Hypervisor::HyperV),
            |e| e.device.bus = Bus::Remote,
            |e| e.stack.push(StackLayer::Pool),
        ];
        for edit in edits {
            let mut ev = consumer_linux();
            edit(&mut ev);
            assert_eq!(
                class(&ev),
                (DurabilityClass::Unverified, DurableOpen::RefusedUnverified)
            );
            let t = Trust::default().with_attestation(CertId(7));
            let d = decide(&ev, &t);
            assert_eq!(d.class, DurabilityClass::FlushRequired);
            assert_eq!(d.label, ReceiptLabel::Attested(CertId(7)));
        }
    }

    /// A remote target and a storage pool each have their own reason (not
    /// `Hypervisor`), even over a device that reports power-loss protection.
    #[test]
    fn test_a_remote_target_and_a_storage_pool_are_unverified_for_what_they_are() {
        let mut remote = plp_linux();
        remote.device.bus = Bus::Remote;
        let mut pooled = plp_linux();
        pooled.stack.push(StackLayer::Pool);
        for (ev, reason) in [
            (remote, Reason::RemoteTarget),
            (pooled, Reason::StoragePool),
        ] {
            let d = decide(&ev, &Trust::default());
            assert_eq!(d.class, DurabilityClass::Unverified, "{reason:?}");
            assert!(d.reasons.contains(reason), "{reason:?}");
            assert!(!d.reasons.contains(Reason::Hypervisor), "{reason:?}");
        }
    }

    /// A folder that a cloud program syncs changes nothing in what the drive
    /// gives, on the best of drives and on one that is refused; the reason
    /// says it, and the caller's settings decide who may be there.
    #[test]
    fn test_a_synced_folder_is_named_and_admitted_by_the_settings() {
        let settings = [
            (SyncedFolders::default(), false, true),
            (SyncedFolders::NoNewStore, false, true),
            (SyncedFolders::Refuse, false, false),
            (SyncedFolders::Allow, true, true),
        ];
        let mut bad = plp_linux();
        bad.fs.no_barrier = true;
        for (ev, class) in [
            (plp_linux(), DurabilityClass::PowerSafe),
            (bad, DurabilityClass::Unsafe),
        ] {
            let alone = decide(&ev, &Trust::default());
            assert_eq!(alone.class, class);
            for sync in [SyncProgram::NotKnown, SyncProgram::NoneFound] {
                let mut ev = ev.clone();
                ev.fs.sync = sync;
                assert_eq!(decide(&ev, &Trust::default()), alone);
                for (s, _, _) in settings {
                    let t = Trust::default().with_synced_folders(s);
                    assert!(t.admits_folder(&ev, true) && t.admits_folder(&ev, false));
                }
            }
            for name in [None, Some("Some Drive".to_owned())] {
                let mut ev = ev.clone();
                ev.fs.sync = SyncProgram::Found(name);
                let mut d = decide(&ev, &Trust::default());
                assert!(d.reasons.contains(Reason::SyncedFolder));
                assert_eq!(d.label, alone.label);
                d.reasons = alone.reasons;
                assert_eq!(d, alone);
                for (s, new, there) in settings {
                    let t = Trust::default().with_synced_folders(s);
                    assert_eq!(t.admits_folder(&ev, true), new, "{s:?}");
                    assert_eq!(t.admits_folder(&ev, false), there, "{s:?}");
                    // A word on the drive says nothing of the folder.
                    let t = t.with_attestation(CertId(1)).with_override_refusal(true);
                    assert_eq!(t.admits_folder(&ev, true), new, "{s:?}");
                }
            }
        }
    }

    #[test]
    fn test_override_allows_but_labels_every_receipt() {
        let mut ev = consumer_linux();
        ev.fs.kind = FsKind::Tmpfs;
        let d = decide(&ev, &Trust::default().with_override_refusal(true));
        assert_eq!(d.class, DurabilityClass::Unsafe);
        assert_eq!(d.durable_open, DurableOpen::Overridden);
        assert!(matches!(d.label, ReceiptLabel::Overridden(r) if r.contains(Reason::FsUnsafe)));
        assert!(d.needs_flush());
    }

    #[test]
    fn test_windows_flush_rules() {
        let mut ev = consumer_linux();
        ev.platform = PlatformKind::Windows;
        ev.fs.kind = FsKind::Ntfs;
        ev.device.os_cache_mode = OsCacheMode::Unknown;
        ev.device.os_flush_supported = Tri::Yes;
        ev.device.user_power_protection = Tri::No;
        assert_eq!(class(&ev).0, DurabilityClass::FlushRequired);
        ev.device.user_power_protection = Tri::Yes;
        assert_eq!(class(&ev).0, DurabilityClass::Unsafe);
        ev.device.user_power_protection = Tri::No;
        ev.device.os_flush_supported = Tri::No;
        assert_eq!(class(&ev).0, DurabilityClass::Unsafe);
        ev.device.os_flush_supported = Tri::Unknown;
        assert_eq!(class(&ev).0, DurabilityClass::Unverified);
    }

    #[test]
    fn test_layers_and_macos_block_power_safe_but_certificate_cannot_override_layers() {
        for edit in [
            (|e: &mut Evidence| e.stack.push(StackLayer::Thin)) as fn(&mut Evidence),
            |e| e.stack.push(StackLayer::WriteBackCache),
            |e| e.fs.cow = Tri::Yes,
        ] {
            let mut ev = plp_linux();
            ev.device.os_cache_mode = OsCacheMode::WriteBack;
            edit(&mut ev);
            for as_class in [DurabilityClass::PowerSafe, DurabilityClass::FlushRequired] {
                let d = certified(&ev, &Trust::default(), as_class);
                assert_eq!(d.class, DurabilityClass::FlushRequired);
                assert_eq!(d.label, ReceiptLabel::Evidence);
            }
        }
        let mut ev = plp_linux();
        ev.platform = PlatformKind::MacOs;
        ev.fs.kind = FsKind::Apfs;
        ev.fs.full_flush = Tri::Yes;
        ev.device.internal = Tri::Yes;
        assert_eq!(class(&ev).0, DurabilityClass::FlushRequired);
        for as_class in [DurabilityClass::PowerSafe, DurabilityClass::FlushRequired] {
            let d = certified(&ev, &Trust::default(), as_class);
            assert_eq!(d.class, DurabilityClass::FlushRequired);
            assert_eq!(d.label, ReceiptLabel::Evidence, "never on macOS");
        }
        for not_internal in [Tri::No, Tri::Unknown] {
            ev.device.internal = not_internal;
            let d = decide(&ev, &Trust::default());
            assert_eq!(d.class, DurabilityClass::Unverified);
            assert!(d.reasons.contains(Reason::DeviceNotInternal));
        }
        ev.device.internal = Tri::Yes;
        ev.fs.full_flush = Tri::No;
        assert_eq!(class(&ev).0, DurabilityClass::Unsafe);
    }

    #[test]
    fn test_certificate_promotes_a_clean_stack() {
        let mut ev = consumer_linux();
        ev.device.cache_present = Tri::Unknown;
        for cache in [Tri::Unknown, Tri::Yes, Tri::No] {
            ev.device.cache_present = cache;
            let d = power_certified(&ev);
            assert_eq!(d.class, DurabilityClass::PowerSafe, "{cache:?}");
            assert_eq!(d.label, CERTIFIED);
        }
    }

    /// Whatever a caller passes, only the list gives the label.
    #[test]
    fn test_no_trust_input_makes_a_receipt_certified() {
        for base in [consumer_linux(), plp_linux()] {
            let mut ev = base;
            become_listed(&mut ev);
            for attestation in [None, Some(CertId(3))] {
                for override_refusal in [false, true] {
                    let t = Trust {
                        attestation,
                        override_refusal,
                        ..Trust::default()
                    };
                    let d = decide(&ev, &t);
                    assert_eq!(d, decide(&ev, &Trust::default()));
                    assert_eq!(d.label, ReceiptLabel::Evidence);
                }
            }
        }
    }

    /// A power-safe certificate counts only while the drive's health log
    /// says its backup works.
    #[test]
    fn test_a_power_certificate_needs_good_health() {
        let mut ev = consumer_linux();
        ev.device.backup_failed = Tri::Unknown;
        let d = power_certified(&ev);
        assert_eq!(d.class, DurabilityClass::FlushRequired);
        assert_eq!(d.label, ReceiptLabel::Evidence);
        assert!(d.power_safe_candidate, "readable health would make it");
        ev.device.backup_failed = Tri::Yes;
        let d = power_certified(&ev);
        assert_eq!(d.class, DurabilityClass::FlushRequired);
        assert_eq!(d.label, ReceiptLabel::Evidence);
        assert!(!d.power_safe_candidate);
        assert!(!decide(&consumer_linux(), &Trust::default()).power_safe_candidate);
    }

    /// A certificate for a drive's flushes changes the label, never the
    /// class, and only where flushes are sent.
    #[test]
    fn test_a_flush_certificate_promotes_nothing() {
        let flush = DurabilityClass::FlushRequired;
        let t = Trust::default();
        let mut ev = consumer_linux();
        for backup in [Tri::No, Tri::Unknown] {
            ev.device.backup_failed = backup;
            let d = certified(&ev, &t, flush);
            assert_eq!((d.class, d.label), (flush, CERTIFIED));
            assert!(!d.power_safe_candidate);
        }
        ev.device.backup_failed = Tri::Yes;
        assert_eq!(certified(&ev, &t, flush).label, ReceiptLabel::Evidence);
        ev.device.backup_failed = Tri::No;
        ev.device.cache_present = Tri::Unknown;
        ev.device.os_cache_mode = OsCacheMode::Unknown;
        let d = certified(&ev, &t, flush);
        assert_eq!(d.class, DurabilityClass::Unverified, "no flush is known");
        let d = certified(&plp_linux(), &t, flush);
        assert_eq!(d.class, DurabilityClass::PowerSafe, "by its evidence");
        assert_eq!(d.label, ReceiptLabel::Evidence);
    }

    /// A certified model with new firmware keeps the class its evidence
    /// gives, and the report says why it is not certified.
    #[test]
    fn test_new_firmware_falls_back_to_the_evidence_with_a_reason() {
        let list = [listed(3, DurabilityClass::PowerSafe)];
        for base in [consumer_linux(), plp_linux()] {
            let mut ev = base;
            become_listed(&mut ev);
            ev.device.firmware = Some("1.1".to_owned());
            let plain = decide(&ev, &Trust::default());
            let d = decide_by(&ev, &Trust::default(), &list);
            assert_eq!((d.class, d.label), (plain.class, ReceiptLabel::Evidence));
            assert_eq!(d.durable_open, DurableOpen::Allowed);
            assert!(d.reasons.contains(Reason::CertificateDiffers));
            assert!(!plain.reasons.contains(Reason::CertificateDiffers));
            assert!(
                !power_certified(&ev)
                    .reasons
                    .contains(Reason::CertificateDiffers)
            );
        }
    }

    /// A file system whose options or flags were not read is not shown to
    /// keep its barriers: refused, unless attested or overridden.
    #[test]
    fn test_unread_options_or_flags_are_unverified() {
        for m in [Missing::MountOptions, Missing::InodeFlags] {
            for base in [plp_linux(), consumer_linux()] {
                let mut ev = base;
                ev.missing.insert(m);
                let d = decide(&ev, &Trust::default());
                assert_eq!(d.class, DurabilityClass::Unverified, "{m:?}");
                assert_eq!(d.durable_open, DurableOpen::RefusedUnverified);
                assert!(d.reasons.contains(Reason::MountUnread));
                assert!(!d.reasons.contains(Reason::FsUnqualified));
                assert!(d.missing.contains(m), "the error names it");
                assert_eq!(power_certified(&ev).class, DurabilityClass::Unverified);
                let t = Trust::default().with_attestation(CertId(2));
                let d = decide(&ev, &t);
                assert_eq!(d.class, DurabilityClass::FlushRequired);
                assert_eq!(d.label, ReceiptLabel::Attested(CertId(2)));
            }
        }
    }

    /// Linux: a stack the walk could not follow whole is never power-safe,
    /// whatever its disks report and with a certificate too; flushed where
    /// the kernel flushes it.
    #[test]
    fn test_an_unknown_layer_blocks_power_safe_on_linux() {
        let mut ev = plp_linux();
        ev.missing.insert(Missing::Stack);
        assert_eq!(class(&ev).0, DurabilityClass::Unverified);
        assert_eq!(power_certified(&ev).class, DurabilityClass::Unverified);
        ev.device.os_cache_mode = OsCacheMode::WriteBack;
        assert_eq!(class(&ev).0, DurabilityClass::FlushRequired);
        assert_eq!(power_certified(&ev).class, DurabilityClass::FlushRequired);
        // Windows never lists its layers.
        ev.platform = PlatformKind::Windows;
        assert_eq!(class(&ev).0, DurabilityClass::PowerSafe);
    }

    /// An attestation lifts every `Unverified`, a cache whose state no rule
    /// could show included.
    #[test]
    fn test_attestation_lifts_an_unreadable_cache_state() {
        let mut ev = consumer_linux();
        ev.device.cache_present = Tri::Unknown;
        ev.device.os_cache_mode = OsCacheMode::Unknown;
        assert_eq!(class(&ev).0, DurabilityClass::Unverified);
        let t = Trust {
            attestation: Some(CertId(9)),
            ..Trust::default()
        };
        let d = decide(&ev, &t);
        assert_eq!(d.class, DurabilityClass::FlushRequired);
        assert_eq!(d.label, ReceiptLabel::Attested(CertId(9)));
        assert_eq!(d.durable_open, DurableOpen::Allowed);
        assert!(d.reasons.contains(Reason::CacheStateUnknown));
    }

    #[test]
    fn test_missing_evidence_never_raises_the_class() {
        // Removing knowledge (turning facts to Unknown) must never move the
        // class towards power-safe.
        let rank = |c: DurabilityClass| match c {
            DurabilityClass::PowerSafe => 3,
            DurabilityClass::FlushRequired => 2,
            DurabilityClass::Unverified => 1,
            DurabilityClass::Unsafe => 0,
        };
        let base = plp_linux();
        let before = rank(class(&base).0);
        let forget: [fn(&mut Evidence); 4] = [
            |e| e.device.cache_present = Tri::Unknown,
            |e| e.device.backup_failed = Tri::Unknown,
            |e| e.device.os_cache_mode = OsCacheMode::Unknown,
            |e| e.fs.direct_io = Tri::Unknown,
        ];
        for f in forget {
            let mut ev = base.clone();
            f(&mut ev);
            assert!(rank(class(&ev).0) <= before);
        }
    }

    /// Lower is weaker: Unsafe, Unverified, FlushRequired, PowerSafe.
    fn rank_of(c: DurabilityClass) -> u8 {
        match c {
            DurabilityClass::Unsafe => 0,
            DurabilityClass::Unverified => 1,
            DurabilityClass::FlushRequired => 2,
            DurabilityClass::PowerSafe => 3,
        }
    }

    /// The decision with the evidence's sharing set to `shared`.
    fn decide_shared(ev: &Evidence, trust: &Trust, shared: SharedExtents) -> ClassDecision {
        let mut ev = ev.clone();
        ev.fs.shared = shared;
        decide(&ev, trust)
    }

    /// [`decide_shared`] on a drive certified as power-safe.
    fn certified_shared(ev: &Evidence, shared: SharedExtents) -> ClassDecision {
        let mut ev = ev.clone();
        ev.fs.shared = shared;
        power_certified(&ev)
    }

    const SHARING: [SharedExtents; 3] = [
        SharedExtents::Yes,
        SharedExtents::Unknown,
        SharedExtents::Undetectable,
    ];

    #[test]
    fn test_sharing_not_asked_or_none_changes_nothing() {
        for ev in [consumer_linux(), plp_linux()] {
            let t = Trust::default();
            let (d, c) = (decide(&ev, &t), power_certified(&ev));
            for s in [SharedExtents::NotAsked, SharedExtents::No] {
                assert_eq!(decide_shared(&ev, &t, s), d);
                assert_eq!(certified_shared(&ev, s), c);
            }
            assert!(!d.reasons.contains(Reason::AllocatingLayer));
            assert!(!c.reasons.contains(Reason::AllocatingLayer));
        }
    }

    #[test]
    fn test_shared_extents_cap_a_power_safe_device_at_flush_required() {
        // A PLP drive the OS writes through: PowerSafe, and not a device
        // whose flushes the evidence shows reaching it, so without the
        // sharing path the store would be refused and never unshared.
        let ev = plp_linux();
        assert_eq!(class(&ev).0, DurabilityClass::PowerSafe);
        assert!(!flushes_reach_device(&ev));
        for s in SHARING {
            assert!(s.may_share());
            let d = decide_shared(&ev, &Trust::default(), s);
            assert_eq!(d.class, DurabilityClass::FlushRequired, "{s:?}");
            assert_eq!(d.label, ReceiptLabel::Evidence);
            assert_eq!(d.durable_open, DurableOpen::Allowed);
            assert!(d.reasons.contains(Reason::AllocatingLayer));
            assert!(!d.reasons.contains(Reason::BackupFailed));
            assert!(!d.power_safe_candidate);
        }
        let mut unread = plp_linux();
        unread.device.backup_failed = Tri::Unknown;
        assert!(decide(&unread, &Trust::default()).power_safe_candidate);
        let d = decide_shared(&unread, &Trust::default(), SharedExtents::Yes);
        assert_eq!(d.class, DurabilityClass::FlushRequired);
        assert!(d.power_safe_candidate, "still a candidate, health unread");
        let mut failed = plp_linux();
        failed.device.backup_failed = Tri::Yes;
        let d = decide_shared(&failed, &Trust::default(), SharedExtents::Yes);
        assert_eq!(d.class, DurabilityClass::Unsafe, "no flush is sent");
        failed.device.os_cache_mode = OsCacheMode::WriteBack;
        let d = decide_shared(&failed, &Trust::default(), SharedExtents::Yes);
        assert_eq!(d.class, DurabilityClass::Unverified);
        assert!(d.reasons.contains(Reason::AllocatingLayer));
        assert!(d.reasons.contains(Reason::BackupFailed));
    }

    #[test]
    fn test_shared_extents_under_a_certificate_keep_its_label() {
        let mut ev = consumer_linux();
        ev.device.cache_present = Tri::Unknown;
        for s in SHARING {
            let d = certified_shared(&ev, s);
            assert_eq!(d.class, DurabilityClass::FlushRequired);
            assert_eq!(d.label, CERTIFIED);
            assert!(d.reasons.contains(Reason::AllocatingLayer));
        }
        // A failed backup: the certificate would not have made it
        // PowerSafe, so sharing changes nothing but its reason.
        ev.device.backup_failed = Tri::Yes;
        ev.device.os_cache_mode = OsCacheMode::WriteThrough;
        let d = power_certified(&ev);
        let s = certified_shared(&ev, SharedExtents::Yes);
        assert_eq!(d.class, DurabilityClass::Unverified);
        assert_eq!((s.class, s.label), (d.class, d.label));
    }

    #[test]
    fn test_shared_extents_beside_another_layer_keep_todays_path() {
        for edit in [
            (|e: &mut Evidence| e.stack.push(StackLayer::Thin)) as fn(&mut Evidence),
            |e| e.stack.push(StackLayer::WriteBackCache),
            |e| e.fs.cow = Tri::Yes,
        ] {
            let mut ev = plp_linux();
            edit(&mut ev);
            let t = Trust::default();
            for (d, s) in [
                (decide(&ev, &t), decide_shared(&ev, &t, SharedExtents::Yes)),
                (
                    power_certified(&ev),
                    certified_shared(&ev, SharedExtents::Yes),
                ),
            ] {
                assert_eq!((s.class, s.label), (d.class, d.label));
                assert!(s.reasons.contains(Reason::AllocatingLayer));
            }
        }
    }

    #[test]
    fn test_sharing_never_raises_the_class() {
        for base in [consumer_linux(), plp_linux()] {
            for cache in [Tri::Yes, Tri::No, Tri::Unknown] {
                for backup in [Tri::Yes, Tri::No, Tri::Unknown] {
                    for mode in [OsCacheMode::WriteBack, OsCacheMode::WriteThrough] {
                        let mut ev = base.clone();
                        ev.device.cache_present = cache;
                        ev.device.backup_failed = backup;
                        ev.device.os_cache_mode = mode;
                        let t = Trust::default();
                        for certified in [false, true] {
                            let of = |ev: &Evidence, s| match certified {
                                true => certified_shared(ev, s),
                                false => decide_shared(ev, &t, s),
                            };
                            let d = of(&ev, SharedExtents::No);
                            for s in SHARING {
                                let x = of(&ev, s);
                                assert!(
                                    rank_of(x.class) <= rank_of(d.class),
                                    "{cache:?} {backup:?} {mode:?} {s:?}: {:?} over {:?}",
                                    x.class,
                                    d.class
                                );
                                assert_ne!(x.class, DurabilityClass::PowerSafe);
                            }
                        }
                    }
                }
            }
        }
    }
}
