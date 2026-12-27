//! The judge: what a store may hold after a cut, by the log alone.
//!
//! What was acknowledged is there. What was attempted and not acknowledged
//! is there, is not, or is there in part, sector by sector. Nothing else is
//! there, and nothing that was replaced comes back.

use std::collections::BTreeMap;

use crate::block::{FILL, Found, PARTS, Part, whole};
use crate::log::{Event, Kind, Op};

/// A region as a store holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub kind: Kind,
    /// Its generation; `None` while its making is not acknowledged.
    pub generation: Option<u64>,
    pub blocks: Vec<Found>,
    /// A log's end: the block after the last one written.
    pub tail: u64,
}

/// A region: how it is, and what is under way.
#[derive(Debug, Clone, Default)]
struct Held {
    /// As acknowledged; `None`: not there.
    now: Option<Region>,
    /// What the change under way, of this number, makes of it.
    next: Option<(u64, Option<Region>)>,
    /// The writes under way over each block, oldest first: number, stamp.
    writes: BTreeMap<u64, Vec<(u64, u64)>>,
}

/// A slot or a file. `None`: not there; `Some(None)`: a slot with nothing
/// committed; else the write it holds, whole.
type Object = Option<Option<u64>>;

#[derive(Debug, Clone, Default)]
struct HeldObject {
    now: Object,
    /// What the changes under way make of it, oldest first.
    next: Vec<(u64, Object)>,
}

/// All a store was found to hold.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seen {
    pub regions: BTreeMap<String, Region>,
    /// Each slot's object: nothing committed, or what it is.
    pub slots: BTreeMap<String, Option<Part>>,
    /// Each file: the write it holds whole, or [`Part::Other`].
    pub files: BTreeMap<String, Part>,
    /// What the store says is wrong with itself, or what did not read.
    pub trouble: Vec<String>,
}

/// The state of a store, as the log tells it.
#[derive(Debug, Clone, Default)]
pub struct Model {
    regions: BTreeMap<String, Held>,
    slots: BTreeMap<String, HeldObject>,
    files: BTreeMap<String, HeldObject>,
    open: BTreeMap<u64, Op>,
    next_id: u64,
}

impl Model {
    /// A store with nothing in it.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The state [`Self::settle`] leaves, told to a writer that was not there:
    /// the store holds what `seen` says, its logs end at `tails`.
    #[must_use]
    pub fn resume(seen: &Seen, tails: &[(String, u64)], next_id: u64) -> Self {
        let mut m = Self::default();
        for (name, r) in &seen.regions {
            let mut now = r.clone();
            now.tail = tails.iter().find(|(n, _)| n == name).map_or(0, |t| t.1);
            let held = Held {
                now: Some(now),
                ..Held::default()
            };
            let _new = m.regions.insert(name.clone(), held);
        }
        m.settle_objects(seen);
        m.next_id = next_id;
        m
    }

    /// Where each region's data ends, as acknowledged.
    #[must_use]
    pub fn tails(&self) -> Vec<(String, u64)> {
        let now = |(n, h): (&String, &Held)| Some((n.clone(), h.now.as_ref()?.tail));
        self.regions.iter().filter_map(now).collect()
    }

    /// The number the next change has.
    #[must_use]
    pub const fn next_id(&self) -> u64 {
        self.next_id
    }

    /// The changes attempted and not acknowledged, by number.
    #[must_use]
    pub const fn under_way(&self) -> &BTreeMap<u64, Op> {
        &self.open
    }

    /// Leaves out numbers a lost end of the log may have used.
    pub fn skip(&mut self, numbers: u64) {
        self.next_id += numbers;
    }

    /// Whether the file `name` is there, as acknowledged.
    #[must_use]
    pub fn has_file(&self, name: &str) -> bool {
        self.files.get(name).is_some_and(|f| f.now.is_some())
    }

    /// The region `name` as acknowledged.
    #[must_use]
    pub fn region(&self, name: &str) -> Option<&Region> {
        self.regions.get(name)?.now.as_ref()
    }

    /// Follows one line of the log.
    ///
    /// # Errors
    ///
    /// A line that cannot follow what came before: the log is not one this
    /// writer made, and nothing can be judged by it.
    pub fn follow(&mut self, e: &Event) -> Result<(), String> {
        match e {
            Event::Try { id, op } => {
                if *id < self.next_id {
                    return Err(format!("change {id} attempted twice"));
                }
                self.attempt(*id, op)
                    .ok_or_else(|| format!("change {id} is not possible: {op:?}"))?;
                self.next_id = id + 1;
                let _none = self.open.insert(*id, op.clone());
                Ok(())
            }
            Event::Done { id, generation } => {
                let op = self
                    .open
                    .remove(id)
                    .ok_or_else(|| format!("change {id} acknowledged, not attempted"))?;
                self.acknowledge(*id, &op, *generation)
                    .ok_or_else(|| format!("change {id} is not under way: {op:?}"))
            }
        }
    }

    fn attempt(&mut self, id: u64, op: &Op) -> Option<()> {
        match op {
            Op::Write {
                region, at, count, ..
            } => {
                let h = self.regions.get_mut(region)?;
                let len = h.now.as_ref()?.blocks.len() as u64;
                if h.next.is_some() || *count == 0 || at.checked_add(*count)? > len {
                    return None;
                }
                self.write(id, op)
            }
            Op::Commit { slot, stamp } => {
                let s = self.slots.get_mut(slot)?;
                s.now?;
                s.next.push((id, Some(Some(*stamp))));
                Some(())
            }
            Op::Put { file, stamp } => {
                let f = self.files.entry(file.clone()).or_default();
                f.next.push((id, Some(Some(*stamp))));
                Some(())
            }
            Op::Remove { file } => {
                let f = self.files.get_mut(file)?;
                f.now?;
                f.next.push((id, None));
                Some(())
            }
            // The store is closed for it: nothing else is under way.
            Op::Swap => self.open.is_empty().then_some(()),
            Op::MakeSlot { slot } => {
                let s = self.slots.entry(slot.clone()).or_default();
                (s.now.is_none() && s.next.is_empty()).then(|| s.next.push((id, Some(None))))
            }
            Op::Make {
                region,
                kind,
                blocks,
            } => {
                let h = self.regions.entry(region.clone()).or_default();
                if h.now.is_some() || h.next.is_some() {
                    return None;
                }
                h.next = Some((
                    id,
                    Some(Region {
                        kind: *kind,
                        generation: None,
                        blocks: vec![FILL; usize::try_from(*blocks).ok()?],
                        tail: 0,
                    }),
                ));
                Some(())
            }
            Op::Grow { region, blocks } => self.change(id, region, |mut r| {
                let to = usize::try_from(*blocks).ok()?;
                (to > r.blocks.len()).then(|| r.blocks.resize(to, FILL))?;
                Some(Some(r))
            }),
            Op::Recycle { region } => self.change(id, region, |mut r| {
                r.generation = Some(r.generation? + 1);
                r.tail = 0;
                Some(Some(r))
            }),
            Op::Release { region } => self.change(id, region, |_| Some(None)),
        }
    }

    fn write(&mut self, id: u64, op: &Op) -> Option<()> {
        let Op::Write {
            region,
            at,
            first,
            count,
        } = op
        else {
            return None;
        };
        let h = self.regions.get_mut(region)?;
        for i in 0..*count {
            h.writes.entry(at + i).or_default().push((id, first + i));
        }
        Some(())
    }

    /// A change of a whole region, of which nothing else is under way.
    fn change(
        &mut self,
        id: u64,
        region: &str,
        of: impl FnOnce(Region) -> Option<Option<Region>>,
    ) -> Option<()> {
        let h = self.regions.get_mut(region)?;
        if h.next.is_some() || !h.writes.is_empty() {
            return None;
        }
        h.next = Some((id, of(h.now.clone()?)?));
        Some(())
    }

    fn acknowledge(&mut self, id: u64, op: &Op, generation: Option<u64>) -> Option<()> {
        match op {
            Op::Write {
                region, at, count, ..
            } => {
                let h = self.regions.get_mut(region)?;
                let r = h.now.as_mut()?;
                for b in *at..at + count {
                    // Not there: a later write over it was acknowledged first.
                    let Some(w) = h.writes.get_mut(&b) else {
                        continue;
                    };
                    if let Some(i) = w.iter().position(|(n, _)| *n == id) {
                        r.blocks[usize::try_from(b).ok()?] = whole(w[i].1);
                        let _older = w.drain(..=i);
                    }
                    if w.is_empty() {
                        let _done = h.writes.remove(&b);
                    }
                }
                if r.kind == Kind::Log {
                    r.tail = r.tail.max(at + count);
                }
                Some(())
            }
            Op::Commit { slot, .. } | Op::MakeSlot { slot } => {
                self.slots.get_mut(slot)?.acknowledge(id);
                Some(())
            }
            Op::Put { file, .. } | Op::Remove { file } => {
                self.files.get_mut(file)?.acknowledge(id);
                Some(())
            }
            Op::Swap => Some(()),
            Op::Make { region, .. }
            | Op::Grow { region, .. }
            | Op::Recycle { region }
            | Op::Release { region } => {
                let h = self.regions.get_mut(region)?;
                let (_, mut to) = h.next.take_if(|(n, _)| *n == id)?;
                if let Some(r) = &mut to {
                    if r.generation.is_none() {
                        r.generation = Some(generation?);
                    }
                }
                h.now = to;
                Some(())
            }
        }
    }

    /// What `seen` lacks or has that it should not: empty if the store kept
    /// its word.
    #[must_use]
    pub fn judge(&self, seen: &Seen) -> Vec<String> {
        let mut out = seen.trouble.clone();
        for name in seen.regions.keys() {
            if !self.regions.contains_key(name) {
                out.push(format!("region {name}: never made"));
            }
        }
        judge_objects("slot", &self.slots, &seen.slots, &mut out);
        let files = seen.files.iter().map(|(n, p)| (n.clone(), Some(*p)));
        judge_objects("file", &self.files, &files.collect(), &mut out);
        for (name, h) in &self.regions {
            match h.state_of(seen.regions.get(name)) {
                Err(why) => out.push(format!("region {name}: {why}")),
                Ok(None) => {}
                Ok(Some(want)) => {
                    let got = &seen.regions[name];
                    for (b, (was, is)) in (0u64..).zip(want.blocks.iter().zip(&got.blocks)) {
                        let under_way = h.writes.get(&b).map_or(&[][..], Vec::as_slice);
                        if let Some(why) = wrong(was, under_way, is) {
                            out.push(format!("region {name} block {b}: {why}"));
                        }
                    }
                }
            }
        }
        out
    }

    /// Goes on from what was found after a cut: nothing is under way any
    /// more, and what the cut left is what must stay. For a store
    /// [`Self::judge`] found nothing wrong with.
    pub fn settle(&mut self, seen: &Seen) {
        self.open.clear();
        for (name, h) in &mut self.regions {
            let was = h.state_of(seen.regions.get(name)).ok().flatten().cloned();
            h.now = seen.regions.get(name).cloned();
            if let (Some(was), Some(now)) = (was, &mut h.now) {
                now.tail = was.tail;
                for (b, w) in &h.writes {
                    let landed = usize::try_from(*b)
                        .ok()
                        .and_then(|i| now.blocks.get(i))
                        .is_some_and(|got| w.iter().any(|(_, s)| got.contains(&Part::Stamp(*s))));
                    if landed && now.kind == Kind::Log {
                        now.tail = now.tail.max(b + 1);
                    }
                }
            }
            h.next = None;
            h.writes.clear();
        }
        self.regions.retain(|_, h| h.now.is_some());
        self.settle_objects(seen);
    }

    fn settle_objects(&mut self, seen: &Seen) {
        let held = |p: &Part| match p {
            Part::Stamp(n) => Some(*n),
            _ => None,
        };
        let found = |now| HeldObject {
            now: Some(now),
            next: Vec::new(),
        };
        let slots = seen.slots.iter();
        self.slots = slots
            .map(|(n, v)| (n.clone(), found(v.as_ref().and_then(held))))
            .collect();
        let files = seen.files.iter();
        self.files = files.map(|(n, p)| (n.clone(), found(held(p)))).collect();
    }
}

impl HeldObject {
    /// Change `id` is made: older ones are replaced by it, and a later one
    /// acknowledged first has replaced it.
    fn acknowledge(&mut self, id: u64) {
        if let Some(i) = self.next.iter().position(|(n, _)| *n == id) {
            self.now = self.next[i].1;
            let _older = self.next.drain(..=i);
        }
    }

    fn may_be(&self, got: Option<&Option<Part>>) -> bool {
        let is = |want: &Object| match (want, got) {
            (None, None) | (Some(None), Some(None)) => true,
            (Some(Some(w)), Some(Some(p))) => *p == Part::Stamp(*w),
            _ => false,
        };
        is(&self.now) || self.next.iter().any(|(_, v)| is(v))
    }
}

/// An object is one of its writes, whole: never a mixture.
fn judge_objects(
    what: &str,
    held: &BTreeMap<String, HeldObject>,
    seen: &BTreeMap<String, Option<Part>>,
    out: &mut Vec<String>,
) {
    for name in seen.keys().filter(|n| !held.contains_key(*n)) {
        out.push(format!("{what} {name}: never made"));
    }
    for (name, h) in held {
        let got = seen.get(name);
        if !h.may_be(got) {
            out.push(format!(
                "{what} {name}: {got:?}, acknowledged {:?}, under way {:?}",
                h.now, h.next
            ));
        }
    }
}

impl Held {
    /// The state, acknowledged or under way, that `got` is in; `Ok(None)`
    /// for a region rightly not there.
    fn state_of(&self, got: Option<&Region>) -> Result<Option<&Region>, String> {
        let same = |r: &Region, g: &Region| {
            r.kind == g.kind
                && r.blocks.len() == g.blocks.len()
                && (r.generation.is_none() || r.generation == g.generation)
        };
        let may = [
            Some(self.now.as_ref()),
            self.next.as_ref().map(|n| n.1.as_ref()),
        ];
        for state in may.into_iter().flatten() {
            match (state, got) {
                (None, None) => return Ok(None),
                (Some(r), Some(g)) if same(r, g) => return Ok(Some(r)),
                _ => {}
            }
        }
        let say = |r: Option<&Region>| {
            r.map_or_else(
                || "not there".to_owned(),
                |r| {
                    format!(
                        "{:?} of {} blocks, generation {:?}",
                        r.kind,
                        r.blocks.len(),
                        r.generation
                    )
                },
            )
        };
        Err(format!(
            "{}; acknowledged: {}; under way: {}",
            say(got),
            say(self.now.as_ref()),
            self.next
                .as_ref()
                .map_or_else(|| "nothing".to_owned(), |n| say(n.1.as_ref()))
        ))
    }
}

/// What is wrong with a block that was `was`, with the writes `under_way`
/// over it, and is now `is`.
fn wrong(was: &Found, under_way: &[(u64, u64)], is: &Found) -> Option<String> {
    let bad = (0..PARTS)
        .find(|&p| is[p] != was[p] && !under_way.iter().any(|(_, s)| is[p] == Part::Stamp(*s)))?;
    let stamps: Vec<u64> = under_way.iter().map(|(_, s)| *s).collect();
    Some(format!(
        "sector {bad} holds {:?}; acknowledged {:?}, under way {stamps:?}",
        is[bad], was[bad]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(m: &mut Model, events: &[Event]) {
        for e in events {
            m.follow(e).unwrap();
        }
    }

    fn attempt(id: u64, op: Op) -> Event {
        Event::Try { id, op }
    }

    const fn done(id: u64) -> Event {
        Event::Done {
            id,
            generation: None,
        }
    }

    const fn made(id: u64, generation: u64) -> Event {
        Event::Done {
            id,
            generation: Some(generation),
        }
    }

    fn write(at: u64, first: u64, count: u64) -> Op {
        Op::Write {
            region: "r".to_owned(),
            at,
            first,
            count,
        }
    }

    fn make(kind: Kind, blocks: u64) -> Op {
        Op::Make {
            region: "r".to_owned(),
            kind,
            blocks,
        }
    }

    fn holds(generation: u64, blocks: &[Found]) -> Seen {
        let mut seen = Seen::default();
        let _new = seen.regions.insert(
            "r".to_owned(),
            Region {
                kind: Kind::Log,
                generation: Some(generation),
                blocks: blocks.to_vec(),
                tail: 0,
            },
        );
        seen
    }

    fn slot(v: Option<Part>) -> Seen {
        let mut seen = Seen::default();
        let _new = seen.slots.insert("s".to_owned(), v);
        seen
    }

    /// A log of three blocks, generation 1.
    fn three() -> Model {
        let mut m = Model::new();
        log(&mut m, &[attempt(0, make(Kind::Log, 3)), made(0, 1)]);
        m
    }

    #[test]
    fn test_an_acknowledged_write_must_be_there_whole() {
        let mut m = three();
        log(&mut m, &[attempt(1, write(0, 10, 2)), done(1)]);
        assert!(m.judge(&holds(1, &[whole(10), whole(11), FILL])).is_empty());
        for blocks in [
            [FILL, whole(11), FILL],
            [whole(11), whole(10), FILL],
            [whole(10), whole(11), whole(12)],
        ] {
            assert!(!m.judge(&holds(1, &blocks)).is_empty(), "{blocks:?}");
        }
        let mut torn = whole(11);
        torn[7] = Part::Fill;
        let said = m.judge(&holds(1, &[whole(10), torn, FILL]));
        assert_eq!(said.len(), 1);
        assert!(said[0].contains("block 1: sector 7 holds Fill"), "{said:?}");
    }

    #[test]
    fn test_a_write_under_way_is_old_new_or_mixed_and_nothing_else() {
        let mut m = three();
        log(
            &mut m,
            &[
                attempt(1, write(0, 10, 1)),
                done(1),
                attempt(2, write(0, 20, 1)),
                attempt(3, write(0, 30, 1)),
            ],
        );
        let mut mixed = whole(10);
        mixed[2] = Part::Stamp(20);
        mixed[5] = Part::Stamp(30);
        for b in [whole(10), whole(20), whole(30), mixed] {
            assert!(m.judge(&holds(1, &[b, FILL, FILL])).is_empty(), "{b:?}");
        }
        mixed[5] = Part::Other;
        for b in [FILL, whole(40), mixed] {
            assert!(!m.judge(&holds(1, &[b, FILL, FILL])).is_empty(), "{b:?}");
        }
        // The last acknowledged: neither older one may come back.
        log(&mut m, &[done(3)]);
        assert!(m.judge(&holds(1, &[whole(30), FILL, FILL])).is_empty());
        assert!(!m.judge(&holds(1, &[whole(20), FILL, FILL])).is_empty());
        // The older one's receipt changes nothing.
        log(&mut m, &[done(2)]);
        assert!(m.judge(&holds(1, &[whole(30), FILL, FILL])).is_empty());
        assert!(!m.judge(&holds(1, &[whole(20), FILL, FILL])).is_empty());
    }

    #[test]
    fn test_region_changes_are_old_or_new_then_new() {
        let r = || "r".to_owned();
        let two = [whole(10), FILL];
        let grown = [whole(10), FILL, FILL];
        let mut m = Model::new();
        log(&mut m, &[attempt(0, make(Kind::Log, 2))]);
        assert!(m.judge(&Seen::default()).is_empty());
        assert!(m.judge(&holds(4, &[FILL, FILL])).is_empty());
        assert!(!m.judge(&holds(4, &[FILL])).is_empty(), "another length");
        assert!(!m.judge(&holds(4, &two)).is_empty(), "not filled");
        log(&mut m, &[made(0, 4)]);
        assert!(!m.judge(&Seen::default()).is_empty());
        assert!(!m.judge(&holds(3, &[FILL, FILL])).is_empty());

        log(&mut m, &[attempt(1, write(0, 10, 1)), done(1)]);
        let grow = Op::Grow {
            region: r(),
            blocks: 3,
        };
        log(&mut m, &[attempt(2, grow)]);
        assert!(m.judge(&holds(4, &two)).is_empty());
        assert!(m.judge(&holds(4, &grown)).is_empty());
        log(&mut m, &[done(2)]);
        assert!(!m.judge(&holds(4, &two)).is_empty());

        log(&mut m, &[attempt(3, Op::Recycle { region: r() })]);
        assert!(m.judge(&holds(4, &grown)).is_empty());
        assert!(m.judge(&holds(5, &grown)).is_empty());
        log(&mut m, &[done(3)]);
        assert!(!m.judge(&holds(4, &grown)).is_empty(), "an older state");
        assert_eq!(m.region("r").unwrap().tail, 0);

        log(&mut m, &[attempt(4, Op::Release { region: r() })]);
        assert!(m.judge(&holds(5, &grown)).is_empty());
        assert!(m.judge(&Seen::default()).is_empty());
        log(&mut m, &[done(4)]);
        assert!(!m.judge(&holds(5, &grown)).is_empty(), "it came back");
        assert!(m.judge(&Seen::default()).is_empty());
    }

    #[test]
    fn test_a_slot_holds_the_last_commit_or_one_under_way() {
        let s = || "s".to_owned();
        let mut m = Model::new();
        log(&mut m, &[attempt(0, Op::MakeSlot { slot: s() })]);
        assert!(m.judge(&Seen::default()).is_empty() && m.judge(&slot(None)).is_empty());
        let commit = |stamp| Op::Commit { slot: s(), stamp };
        log(&mut m, &[done(0), attempt(1, commit(10)), done(1)]);
        log(&mut m, &[attempt(2, commit(20))]);
        assert!(m.judge(&slot(Some(Part::Stamp(10)))).is_empty());
        assert!(m.judge(&slot(Some(Part::Stamp(20)))).is_empty());
        log(&mut m, &[done(2)]);
        for lost in [Some(Part::Stamp(10)), Some(Part::Other), None] {
            assert!(!m.judge(&slot(lost)).is_empty(), "{lost:?}");
        }
        assert!(!m.judge(&Seen::default()).is_empty());
    }

    #[test]
    fn test_a_file_is_old_new_or_gone_and_never_a_mixture() {
        let f = || "f".to_owned();
        let holds = |p: Option<Part>| Seen {
            files: p.map(|p| (f(), p)).into_iter().collect(),
            ..Seen::default()
        };
        let put = |stamp| Op::Put { file: f(), stamp };
        let mut m = Model::new();
        log(&mut m, &[attempt(0, put(10))]);
        assert!(m.judge(&holds(None)).is_empty());
        assert!(m.judge(&holds(Some(Part::Stamp(10)))).is_empty());
        log(&mut m, &[done(0), attempt(1, put(20))]);
        for ok in [10, 20] {
            assert!(m.judge(&holds(Some(Part::Stamp(ok)))).is_empty());
        }
        for bad in [None, Some(Part::Other), Some(Part::Stamp(30))] {
            assert!(!m.judge(&holds(bad)).is_empty(), "{bad:?}");
        }
        log(&mut m, &[done(1), attempt(2, Op::Remove { file: f() })]);
        assert!(m.judge(&holds(Some(Part::Stamp(20)))).is_empty());
        assert!(m.judge(&holds(None)).is_empty());
        log(&mut m, &[done(2)]);
        assert!(!m.has_file("f"));
        assert!(!m.judge(&holds(Some(Part::Stamp(20)))).is_empty());
        // Another removal has nothing to remove.
        assert!(m.follow(&attempt(3, Op::Remove { file: f() })).is_err());
    }

    /// An older commit's receipt, come after a newer one's, does not bring
    /// the older object back.
    #[test]
    fn test_an_older_receipt_changes_no_object() {
        let put = |stamp| Op::Put {
            file: "f".to_owned(),
            stamp,
        };
        let holds = |stamp| Seen {
            files: [("f".to_owned(), Part::Stamp(stamp))].into(),
            ..Seen::default()
        };
        let mut m = Model::new();
        log(&mut m, &[attempt(0, put(10)), attempt(1, put(20)), done(1)]);
        for _ in 0..2 {
            assert!(m.judge(&holds(20)).is_empty());
            assert!(!m.judge(&holds(10)).is_empty());
            let _acknowledged = m.follow(&done(0));
        }
    }

    #[test]
    fn test_a_region_of_another_kind_is_another_region() {
        let mut seen = holds(1, &[FILL; 3]);
        assert!(three().judge(&seen).is_empty());
        seen.regions.get_mut("r").unwrap().kind = Kind::Pages;
        assert!(!three().judge(&seen).is_empty());
    }

    /// A swap changes nothing a reader can see.
    #[test]
    fn test_a_swap_leaves_what_was_there() {
        let mut m = three();
        log(&mut m, &[attempt(1, write(0, 10, 1)), done(1)]);
        log(&mut m, &[attempt(2, Op::Swap)]);
        for _ in 0..2 {
            assert!(m.judge(&holds(1, &[whole(10), FILL, FILL])).is_empty());
            assert!(!m.judge(&holds(1, &[FILL; 3])).is_empty());
            let _acknowledged = m.follow(&done(2));
        }
        log(&mut m, &[attempt(3, write(1, 20, 1))]);
        assert!(m.follow(&attempt(4, Op::Swap)).is_err());
    }

    #[test]
    fn test_what_was_never_made_and_the_stores_own_trouble_are_told() {
        let m = Model::new();
        assert!(!m.judge(&holds(1, &[FILL])).is_empty());
        assert!(!m.judge(&slot(None)).is_empty());
        let seen = Seen {
            trouble: vec!["frozen".to_owned()],
            ..Seen::default()
        };
        assert_eq!(m.judge(&seen), ["frozen"]);
    }

    /// What a cut left must stay: a write never acknowledged that landed
    /// cannot vanish later.
    #[test]
    fn test_what_was_found_is_what_must_stay() {
        let mut m = three();
        log(&mut m, &[attempt(1, write(0, 10, 3))]);
        let left = holds(1, &[whole(10), FILL, whole(12)]);
        assert!(m.judge(&left).is_empty());
        m.settle(&left);
        assert_eq!(m.under_way().len(), 0);
        assert_eq!(m.region("r").unwrap().tail, 3);
        assert!(m.judge(&left).is_empty());
        assert!(!m.judge(&holds(1, &[whole(10), FILL, FILL])).is_empty());
        // None of it landed: the log ends where it did.
        let mut m = three();
        log(&mut m, &[attempt(1, write(0, 10, 3))]);
        m.settle(&holds(1, &[FILL; 3]));
        assert_eq!(m.region("r").unwrap().tail, 0);
    }

    /// A log ends where its last acknowledged write does, whatever landed
    /// of a later one, and a writer told so goes on from there.
    #[test]
    fn test_a_log_ends_where_its_data_does() {
        let ends = |m: &Model, at: u64| assert_eq!(m.tails(), [("r".to_owned(), at)]);
        let mut m = three();
        log(&mut m, &[attempt(1, write(0, 10, 2)), done(1)]);
        ends(&m, 2);
        // An older write acknowledged later moves nothing back.
        log(&mut m, &[attempt(2, write(0, 20, 1)), done(2)]);
        ends(&m, 2);
        log(&mut m, &[attempt(3, write(2, 30, 1))]);
        let left = holds(1, &[whole(20), whole(11), FILL]);
        m.settle(&left);
        ends(&m, 2);
        let told = Model::resume(&left, &m.tails(), m.next_id());
        ends(&told, 2);
        assert_eq!(told.next_id(), 4);
        ends(&Model::resume(&left, &[], 4), 0);
    }

    #[test]
    fn test_a_log_that_cannot_be_is_refused() {
        let mut m = three();
        for e in [
            attempt(0, write(0, 10, 1)),
            attempt(1, write(3, 10, 1)),
            attempt(1, write(2, 10, 2)),
            attempt(1, write(0, 10, 0)),
            attempt(1, make(Kind::Log, 1)),
            done(0),
            done(9),
        ] {
            assert!(m.follow(&e).is_err(), "{e}");
        }
        log(&mut m, &[attempt(1, write(0, 10, 1))]);
        let recycle = Op::Recycle {
            region: "r".to_owned(),
        };
        assert!(m.follow(&attempt(2, recycle)).is_err(), "a write under way");
    }
}
