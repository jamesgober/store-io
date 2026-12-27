//! What the writer says of each change: that it is about to make it, and
//! that store-io gave a receipt for it.
//!
//! One event a line, numbered from 0, so a log with a line missing or
//! damaged is refused and not judged.

use std::fmt;

/// What a region is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Written at its end.
    Log,
    /// Overwritten in place.
    Pages,
}

/// Blocks in a file.
pub const FILE_BLOCKS: u64 = 3;

/// A change to a store. Blocks are counted from the region's start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// `count` blocks from block `at`, stamped `first`, `first + 1`, ...
    Write {
        region: String,
        at: u64,
        first: u64,
        count: u64,
    },
    /// The slot's object: the first sector of the block of write `stamp`.
    Commit { slot: String, stamp: u64 },
    /// A new region.
    Make {
        region: String,
        kind: Kind,
        blocks: u64,
    },
    /// A new slot, empty.
    MakeSlot { slot: String },
    /// The region made `blocks` long.
    Grow { region: String, blocks: u64 },
    /// The region's next generation; its bytes stay.
    Recycle { region: String },
    /// The region gone.
    Release { region: String },
    /// The file, whole, made or put in place of what it was: the
    /// [`FILE_BLOCKS`] blocks of writes `stamp`, `stamp + 1`, ...
    Put { file: String, stamp: u64 },
    /// The file gone.
    Remove { file: String },
    /// The store replaced with a copy of itself, which changes nothing.
    Swap,
}

impl Op {
    /// The kinds of change a cut must have interrupted. Slots are made with
    /// the site, before any cut.
    pub const KINDS: [&'static str; 9] = [
        "write", "commit", "make", "grow", "recycle", "release", "put", "remove", "swap",
    ];

    /// What kind of change it is, in words for a report.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Write { .. } => "write",
            Self::Commit { .. } => "commit",
            Self::Make { .. } => "make",
            Self::MakeSlot { .. } => "make-slot",
            Self::Grow { .. } => "grow",
            Self::Recycle { .. } => "recycle",
            Self::Release { .. } => "release",
            Self::Put { .. } => "put",
            Self::Remove { .. } => "remove",
            Self::Swap => "swap",
        }
    }
}

/// One line of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The change is about to be made.
    Try { id: u64, op: Op },
    /// store-io gave its receipt. For a new region, the generation it has.
    Done { id: u64, generation: Option<u64> },
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Done {
                id,
                generation: None,
            } => write!(f, "done {id}"),
            Self::Done {
                id,
                generation: Some(g),
            } => write!(f, "done {id} {g}"),
            Self::Try { id, op } => {
                write!(f, "try {id} ")?;
                match op {
                    Op::Write {
                        region,
                        at,
                        first,
                        count,
                    } => write!(f, "write {region} {at} {first} {count}"),
                    Op::Commit { slot, stamp } => write!(f, "commit {slot} {stamp}"),
                    Op::Make {
                        region,
                        kind: Kind::Log,
                        blocks,
                    } => write!(f, "make-log {region} {blocks}"),
                    Op::Make {
                        region,
                        kind: Kind::Pages,
                        blocks,
                    } => write!(f, "make-pages {region} {blocks}"),
                    Op::MakeSlot { slot } => write!(f, "make-slot {slot}"),
                    Op::Grow { region, blocks } => write!(f, "grow {region} {blocks}"),
                    Op::Recycle { region } => write!(f, "recycle {region}"),
                    Op::Release { region } => write!(f, "release {region}"),
                    Op::Put { file, stamp } => write!(f, "put {file} {stamp}"),
                    Op::Remove { file } => write!(f, "remove {file}"),
                    Op::Swap => write!(f, "swap"),
                }
            }
        }
    }
}

fn parse_event(w: &[&str]) -> Option<Event> {
    let n = |s: &str| s.parse::<u64>().ok();
    let name = |s: &str| s.to_owned();
    if let ["done", id, rest @ ..] = w {
        let generation = match rest {
            [] => None,
            [g] => Some(n(g)?),
            _ => return None,
        };
        return Some(Event::Done {
            id: n(id)?,
            generation,
        });
    }
    let ["try", id, op @ ..] = w else {
        return None;
    };
    let make = |region: &str, blocks: &str, kind| {
        Some(Op::Make {
            region: name(region),
            kind,
            blocks: n(blocks)?,
        })
    };
    let op = match op {
        ["write", region, at, first, count] => Op::Write {
            region: name(region),
            at: n(at)?,
            first: n(first)?,
            count: n(count)?,
        },
        ["commit", slot, stamp] => Op::Commit {
            slot: name(slot),
            stamp: n(stamp)?,
        },
        ["make-log", region, blocks] => make(region, blocks, Kind::Log)?,
        ["make-pages", region, blocks] => make(region, blocks, Kind::Pages)?,
        ["make-slot", slot] => Op::MakeSlot { slot: name(slot) },
        ["grow", region, blocks] => Op::Grow {
            region: name(region),
            blocks: n(blocks)?,
        },
        ["recycle", region] => Op::Recycle {
            region: name(region),
        },
        ["release", region] => Op::Release {
            region: name(region),
        },
        ["put", file, stamp] => Op::Put {
            file: name(file),
            stamp: n(stamp)?,
        },
        ["remove", file] => Op::Remove { file: name(file) },
        ["swap"] => Op::Swap,
        _ => return None,
    };
    Some(Event::Try { id: n(id)?, op })
}

/// Line `n` of a log.
#[must_use]
pub fn line(n: u64, e: &Event) -> String {
    let text = format!("{n} {e}");
    format!("{text} #{:08x}\n", sum(&text))
}

/// FNV-1a: a line cut short or changed by accident is seen.
fn sum(text: &str) -> u32 {
    text.bytes().fold(0x811C_9DC5, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

/// The event of line `n`, its end included.
///
/// # Errors
///
/// A line that is damaged, not the next or not known.
pub fn parse_line(line: &str, n: u64) -> Result<Event, String> {
    let bad = |why: &str| format!("log line {n}: {why}: {line:?}");
    let body = line.strip_suffix('\n').ok_or_else(|| bad("cut short"))?;
    let (said, check) = body.rsplit_once(" #").ok_or_else(|| bad("no checksum"))?;
    if u32::from_str_radix(check, 16) != Ok(sum(said)) {
        return Err(bad("damaged"));
    }
    let (number, event) = said.split_once(' ').ok_or_else(|| bad("empty"))?;
    if number.parse() != Ok(n) {
        return Err(bad("out of order"));
    }
    let words: Vec<&str> = event.split(' ').collect();
    parse_event(&words).ok_or_else(|| bad("unknown"))
}

/// The events of a whole log.
///
/// # Errors
///
/// The first line that is missing, damaged or not known.
pub fn parse(text: &str) -> Result<Vec<Event>, String> {
    let lines = text.split_inclusive('\n').zip(0..);
    lines.map(|(line, n)| parse_line(line, n)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every() -> Vec<Event> {
        let r = || "a".to_owned();
        let ops = [
            Op::Write {
                region: r(),
                at: 1,
                first: 2,
                count: 3,
            },
            Op::Commit {
                slot: r(),
                stamp: 4,
            },
            Op::Make {
                region: r(),
                kind: Kind::Log,
                blocks: 5,
            },
            Op::Make {
                region: r(),
                kind: Kind::Pages,
                blocks: 6,
            },
            Op::MakeSlot { slot: r() },
            Op::Grow {
                region: r(),
                blocks: 7,
            },
            Op::Recycle { region: r() },
            Op::Release { region: r() },
            Op::Put {
                file: r(),
                stamp: 8,
            },
            Op::Remove { file: r() },
            Op::Swap,
        ];
        let mut out: Vec<Event> = ops
            .into_iter()
            .zip(0..)
            .map(|(op, id)| Event::Try { id, op })
            .collect();
        for generation in [None, Some(9)] {
            out.push(Event::Done { id: 0, generation });
        }
        out
    }

    fn text(events: &[Event]) -> String {
        events.iter().zip(0..).map(|(e, n)| line(n, e)).collect()
    }

    #[test]
    fn test_a_log_reads_back_as_written() {
        assert_eq!(parse(&text(&every())).unwrap(), every());
        assert_eq!(parse("").unwrap(), []);
    }

    #[test]
    fn test_a_log_not_whole_is_refused() {
        let t = text(&every());
        let lines: Vec<&str> = t.split_inclusive('\n').collect();
        let without = |i: usize| {
            let mut l = lines.clone();
            let _gone = l.remove(i);
            l.concat()
        };
        assert!(parse(&without(0)).unwrap_err().contains("out of order"));
        assert!(parse(&without(3)).unwrap_err().contains("out of order"));
        assert!(parse(&t[..t.len() - 1]).unwrap_err().contains("cut short"));
        let changed = t.replacen("write a 1", "write a 7", 1);
        assert!(parse(&changed).unwrap_err().contains("damaged"));
        assert!(parse("0 done 1\n").unwrap_err().contains("no checksum"));
        let odd = format!("0 leap #{:08x}\n", sum("0 leap"));
        assert!(parse(&odd).unwrap_err().contains("unknown"));
    }
}
