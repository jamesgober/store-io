//! The health of the simulated drives: a power-safe drive whose backup
//! fails while stores are open on it, and looks that say nothing.

use std::sync::{Arc, Mutex};

use store_io_core::error::{OsError, OsErrorSource};
use store_io_core::evidence::{Evidence, OsCacheMode, Tri};
use store_io_platform::{Clock, HealthLook, HealthReader, RawResult};

use crate::platform::lock;
use crate::world::{DeviceKind, World};

/// How a simulated drive's health goes ([`World::drive_health`]).
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct DriveHealth {
    /// The backup of a power-safe drive's cache has failed once the world
    /// has completed this many writes ([`World::writes`]; 0: from the
    /// start). From the next write on, what the drive acknowledges stays in
    /// its cache, `dsync` or not, and a power cut loses it; a flush does
    /// nothing, unless `reports_cache`.
    pub backup_fails: Option<u64>,
    /// With its backup gone the drive reports a volatile cache, and flushes
    /// count.
    pub reports_cache: bool,
    /// A look fails with this code.
    pub unreadable: Option<i32>,
    /// A look does not say whether the backup works.
    pub silent: bool,
}

/// What asks a simulated drive ([`store_io_platform::Platform::health_readers`]).
pub(crate) struct Reader {
    pub(crate) world: Arc<Mutex<World>>,
    pub(crate) device: usize,
}

impl HealthReader for Reader {
    fn look(&mut self) -> RawResult<HealthLook> {
        let probe = {
            let mut w = lock(&self.world);
            w.looks += 1;
            w.look_probe.0.clone()
        };
        if let Some(p) = probe {
            p();
        }
        let w = lock(&self.world);
        let h = w.health_of(self.device);
        if let Some(code) = h.unreadable {
            return Err(OsError {
                code,
                source: OsErrorSource::Sim,
            });
        }
        let gone = w.backup_gone(self.device);
        Ok(HealthLook::new(
            match (h.silent, gone) {
                (true, _) => Tri::Unknown,
                (false, true) => Tri::Yes,
                (false, false) => Tri::No,
            },
            if gone && h.reports_cache {
                Tri::Yes
            } else {
                Tri::No
            },
        ))
    }

    /// The world, by its address: a look that is out keeps it alive, so no
    /// other one has it.
    fn drive(&self) -> Option<u128> {
        let world = Arc::as_ptr(&self.world).addr() as u128;
        Some((world << 64) | self.device as u128)
    }
}

/// [`store_io_platform::Platform::sleep_clock`]: the world's clock and what
/// it slept.
pub(crate) fn sleep_clock(world: &Arc<Mutex<World>>) -> Clock {
    let world = Arc::clone(world);
    Arc::new(move || {
        let w = lock(&world);
        w.clock_ns().saturating_add(w.asleep_ns)
    })
}

impl World {
    /// Device `d`'s health, to change.
    ///
    /// # Panics
    ///
    /// If there is no device `d`.
    pub fn drive_health(&mut self, d: usize) -> &mut DriveHealth {
        &mut self.health[d]
    }

    pub(crate) fn health_of(&self, d: usize) -> &DriveHealth {
        &self.health[d]
    }

    /// Looks at a drive's health so far.
    #[must_use]
    pub fn looks(&self) -> u64 {
        self.looks
    }

    /// Sets (or clears) the hook every look runs first, on its own thread
    /// and outside the world lock. One that does not return is a drive that
    /// does not answer.
    pub fn set_look_probe(&mut self, probe: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.look_probe = crate::world::SubmitProbe(probe);
    }

    /// The machine sleeps for `ms` milliseconds: the clock that counts
    /// sleep moves, the monotonic one does not.
    pub fn sleep(&mut self, ms: u64) {
        self.asleep_ns = self.asleep_ns.saturating_add(ms.saturating_mul(1_000_000));
    }

    /// Whether device `d` keeps what it acknowledges only until a power cut
    /// although it is power-safe by its make.
    pub(crate) fn backup_gone(&self, d: usize) -> bool {
        self.config().device(d).kind == DeviceKind::PowerSafe
            && self.health[d]
                .backup_fails
                .is_some_and(|n| self.writes() >= n)
    }

    /// Whether a flush of device `d` does nothing.
    pub(crate) fn flush_is_empty(&self, d: usize) -> bool {
        self.backup_gone(d) && !self.health[d].reports_cache
    }

    /// What a probe reads of device `d`'s health.
    pub(crate) fn tell_health(&self, d: usize, ev: &mut Evidence) {
        let h = &self.health[d];
        ev.device.backup_failed = if h.silent || h.unreadable.is_some() {
            Tri::Unknown
        } else if self.backup_gone(d) {
            Tri::Yes
        } else {
            Tri::No
        };
        if self.backup_gone(d) && h.reports_cache {
            ev.device.cache_present = Tri::Yes;
            ev.device.cache_enabled = Tri::Yes;
            ev.device.os_cache_mode = OsCacheMode::WriteBack;
        }
    }
}
