//! The writer and the judge against simulated power cuts: an honest drive
//! passes whatever moment the power goes, and a drive or a writer that
//! lies is caught.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use store_io_rig::agent::{Agent, Draw, Flaw, Opened, Orders, Scene, Sizes, Stop, Witness};
use store_io_rig::log::{Event, Kind, Op, line, parse};
use store_io_rig::model::{Model, Seen};
use store_io_rig::wire::{parse_seen, seen_text};
use store_io_sim::{CrashMode, DeviceKind, SimConfig, SimPlatform};

mod common;
use common::site;

#[derive(Default)]
struct Kept(Mutex<Vec<Event>>);

impl Witness for Kept {
    fn note(&self, e: &Event) -> std::io::Result<()> {
        self.0.lock().unwrap().push(e.clone());
        Ok(())
    }
}

const fn orders(seed: u64, scene: Scene, flaw: Option<Flaw>) -> Orders {
    Orders {
        seed,
        scene,
        flaw,
        sizes: Sizes::SMALL,
        idle: Duration::ZERO,
    }
}

#[derive(Debug, Default)]
struct Tally {
    under_way: BTreeMap<&'static str, u64>,
    scenes: BTreeMap<Scene, u64>,
    /// Cuts during a recovery.
    twice: u64,
    /// Cuts with something in the drive's cache.
    with_cache: u64,
    /// Blocks found made of two writes.
    mixed: u64,
    /// Writes that ended in the space a region had just grown by.
    past_old_end: u64,
}

fn past_old_end(events: &[Event]) -> u64 {
    // A region's size, and its size before it grew.
    let mut sizes = BTreeMap::new();
    let mut past = 0;
    for e in events {
        let Event::Try { op, .. } = e else { continue };
        match op {
            Op::Make { region, blocks, .. } => {
                let _was = sizes.insert(region, (*blocks, None));
            }
            Op::Grow { region, blocks } => {
                let size = sizes.get_mut(region).unwrap();
                *size = (*blocks, Some(size.0));
            }
            Op::Write {
                region, at, count, ..
            } => {
                let old = sizes[region].1;
                past += u64::from(old.is_some_and(|old| at + count > old));
            }
            _ => {}
        }
    }
    past
}

/// A log is only written on from its end: over what it has, even the agent's
/// own bytes would hide a loss.
fn logs_are_written_on(events: &[Event]) {
    let mut ends: BTreeMap<&str, u64> = BTreeMap::new();
    let mut open = BTreeMap::new();
    for e in events {
        match e {
            Event::Try { id, op } => {
                match op {
                    Op::Write { region, at, .. } => {
                        let end = ends.get(region.as_str());
                        assert!(end.is_none_or(|end| at >= end), "{end:?}: {op:?}");
                    }
                    // Not known until it is done: a cut may leave either.
                    Op::Recycle { region } | Op::Release { region } => {
                        let _was = ends.remove(region.as_str());
                    }
                    _ => {}
                }
                let _none = open.insert(*id, op);
            }
            Event::Done { id, .. } => match open.remove(id) {
                Some(Op::Make {
                    region,
                    kind: Kind::Log,
                    ..
                }) => {
                    let _was = ends.insert(region, 0);
                }
                Some(Op::Recycle { region }) => {
                    let _was = ends.insert(region, 0);
                }
                Some(Op::Write {
                    region, at, count, ..
                }) => {
                    if let Some(end) = ends.get_mut(region.as_str()) {
                        *end = (*end).max(at + count);
                    }
                }
                _ => {}
            },
        }
    }
}

/// A loss: the cut it was seen after, and what the judge said.
type Caught = (u64, Vec<String>);

/// Cuts the power every 1 to `within` steps, `cuts` times. After each the
/// site is opened, judged by the log, and written on. `lying`: the drive
/// ignores flushes once the site is made.
fn campaign(
    cfg: SimConfig,
    cuts: u64,
    within: u64,
    flaw: Option<Flaw>,
    lying: bool,
) -> Result<Tally, Caught> {
    let seed = cfg.seed;
    let p = SimPlatform::new(cfg);
    let site = site(&p);
    let mut draw = Draw::new(seed);
    let mut tally = Tally::default();
    let mut model = Model::new();
    let kept = Kept::default();
    let left = Arc::new(AtomicU64::new(u64::MAX));
    let probe = {
        let left = Arc::clone(&left);
        Arc::new(move || {
            left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                Some(n.saturating_sub(1))
            }) == Ok(0)
        })
    };
    p.with_world(|w| w.set_step_probe(Some(probe)));
    let cut_after = |steps| left.store(steps, Ordering::SeqCst);

    let first = Agent::new(
        &site,
        site.create().unwrap(),
        &mut model,
        &kept,
        orders(0, Scene::Idle, None),
    );
    first.found().unwrap();
    let mut opened = first.into_opened();
    p.with_world(|w| w.faults_mut().lying_flush = lying);

    for cut in 0..cuts {
        let scene = Scene::ALL[draw.below(Scene::ALL.len() as u64) as usize];
        *tally.scenes.entry(scene).or_default() += 1;
        cut_after(1 + draw.below(within));
        let todo = orders(draw.below(u64::MAX), scene, flaw);
        let mut agent = Agent::new(&site, opened, &mut model, &kept, todo);
        match agent.work() {
            Stop::Store(_) | Stop::Site(_) => {}
            Stop::Log(e) => panic!("cut {cut}: {e}"),
        }
        assert!(p.with_world(|w| w.powered_off()), "cut {cut}: no cut");
        drop(agent);
        for op in model.under_way().values() {
            *tally.under_way.entry(op.name()).or_default() += 1;
        }
        tally.with_cache += u64::from(p.with_world(|w| w.cached_writes()) > 0);
        p.with_world(|w| w.crash(&CrashMode::Random));
        // One time in four the power goes again while the site opens.
        if draw.below(4) == 0 {
            cut_after(1 + draw.below(12));
            if site.open(draw.below(2) == 0).is_err() {
                tally.twice += 1;
            }
            p.with_world(|w| w.crash(&CrashMode::Random));
        }
        cut_after(u64::MAX);
        let peeked = site.peek();
        let said = model.judge(&peeked);
        if !said.is_empty() {
            return Err((cut, said));
        }
        model.settle(&peeked);
        opened = match site.open(draw.below(2) == 0) {
            Ok(s) => s,
            Err(e) => return Err((cut, vec![format!("the site does not open: {e}")])),
        };
        let seen = opened.look();
        let said = model.judge(&seen);
        if !said.is_empty() {
            return Err((cut, said));
        }
        assert_eq!(parse_seen(&seen_text(&seen)).unwrap(), seen, "cut {cut}");
        let blocks = seen.regions.values().flat_map(|r| &r.blocks);
        tally.mixed += blocks.filter(|b| b.iter().any(|p| *p != b[0])).count() as u64;
        model.settle(&seen);
    }

    // The log read back as text is the log.
    let events = kept.0.into_inner().unwrap();
    tally.past_old_end = past_old_end(&events);
    logs_are_written_on(&events);
    let text: String = events.iter().zip(0..).map(|(e, n)| line(n, e)).collect();
    assert_eq!(parse(&text).unwrap(), events);
    Ok(tally)
}

/// A consumer drive; every other one tears a block between its sectors.
fn volatile(seed: u64) -> SimConfig {
    let mut cfg = SimConfig::volatile(seed);
    cfg.logical_block = if seed % 4 < 2 { 512 } else { 4096 };
    cfg
}

#[test]
fn test_an_honest_drive_loses_nothing() {
    let mut all = Tally::default();
    for seed in 0..16 {
        for cfg in [volatile(seed), SimConfig::power_safe(seed)] {
            let volatile = cfg.device == DeviceKind::VolatileCache;
            // Long runs reach a full log; short ones cut into a swap.
            let within = if seed % 2 == 0 { 300 } else { 60 };
            match campaign(cfg, 90, within, None, false) {
                Ok(t) => {
                    for (k, n) in t.under_way {
                        *all.under_way.entry(k).or_default() += n;
                    }
                    for (k, n) in t.scenes {
                        *all.scenes.entry(k).or_default() += n;
                    }
                    all.twice += t.twice;
                    all.with_cache += t.with_cache;
                    all.mixed += t.mixed;
                    all.past_old_end += t.past_old_end;
                }
                Err((cut, said)) => {
                    panic!("seed {seed}, volatile {volatile}, cut {cut}: {said:#?}")
                }
            }
        }
    }
    eprintln!("{all:?}");
    // The campaign reached every change it is there to interrupt.
    for k in Op::KINDS {
        assert!(all.under_way.contains_key(k), "{k}: {all:?}");
    }
    assert_eq!(all.scenes.len(), Scene::ALL.len());
    assert!(all.twice > 100 && all.with_cache > 400, "{all:?}");
    assert!(all.mixed > 0 && all.past_old_end > 50, "{all:?}");
}

/// Ten campaigns of 100 cuts: each catches the lie.
fn caught(cfg: impl Fn(u64) -> SimConfig, flaw: Option<Flaw>, lying: bool) {
    for seed in 0..10 {
        let (cut, said) = campaign(cfg(seed), 100, 300, flaw, lying)
            .expect_err("a campaign of 100 cuts finds the lie");
        eprintln!("seed {seed}: cut {cut}: {}", said[0]);
    }
}

#[test]
fn test_a_receipt_without_its_flush_is_caught() {
    caught(volatile, Some(Flaw::NoFlush), false);
}

#[test]
fn test_a_receipt_before_its_write_is_caught_on_any_drive() {
    caught(volatile, Some(Flaw::NoWrite), false);
    caught(SimConfig::power_safe, Some(Flaw::NoWrite), false);
}

#[test]
fn test_a_drive_that_lies_about_flushes_is_caught() {
    caught(volatile, None, true);
}

/// On a drive that keeps its cache a missing flush loses nothing, which is
/// why the rig plants another flaw there.
#[test]
fn test_a_missing_flush_proves_nothing_on_a_power_safe_drive() {
    for seed in 0..4 {
        let cfg = SimConfig::power_safe(seed);
        let t = campaign(cfg, 60, 300, Some(Flaw::NoFlush), false);
        assert!(t.is_ok(), "seed {seed}: {t:?}");
    }
}

/// An older copy of the site shown as the current one.
#[test]
fn test_an_older_state_is_caught_at_once() {
    let p = SimPlatform::new(volatile(1));
    let site = site(&p);
    let kept = Kept::default();
    let mut model = Model::new();
    let steps = |opened: Opened<SimPlatform>, model: &mut Model, new, n| {
        let mut agent = Agent::new(&site, opened, model, &kept, orders(n, Scene::Idle, None));
        if new {
            agent.found().unwrap();
        }
        for _ in 0..n {
            agent.step().unwrap();
        }
        agent.into_opened()
    };
    let opened = steps(site.create().unwrap(), &mut model, true, 20);
    let older: Seen = opened.look();
    assert_eq!(model.judge(&older), [""; 0]);
    let opened = steps(opened, &mut model, false, 1);
    assert_eq!(model.judge(&opened.look()), [""; 0]);
    let opened = steps(opened, &mut model, false, 9);
    assert_eq!(model.judge(&opened.look()), [""; 0]);
    assert!(!model.judge(&older).is_empty());
}
