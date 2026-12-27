//! What a store was found to hold, as text: sent to the controller, and
//! kept beside the log so that anyone can judge the same cut again.

use std::fmt::Write as _;

use crate::block::{BLOCK, Found, PARTS, Part, whole};
use crate::log::Kind;
use crate::model::{Region, Seen};

fn part(p: Part) -> String {
    match p {
        Part::Fill => "fill".to_owned(),
        Part::Other => "other".to_owned(),
        Part::Stamp(n) => n.to_string(),
    }
}

fn read_part(s: &str) -> Option<Part> {
    match s {
        "fill" => Some(Part::Fill),
        "other" => Some(Part::Other),
        n => n.parse().ok().map(Part::Stamp),
    }
}

/// Whether block `b` goes on from `a`, `n` blocks before it.
fn follows(a: &Found, n: u64, b: &Found) -> bool {
    match a[0] {
        Part::Stamp(s) if *a == whole(s) => s.checked_add(n).is_some_and(|s| *b == whole(s)),
        _ => a == b,
    }
}

/// `seen`, a line each, an `end` last.
#[must_use]
pub fn seen_text(seen: &Seen) -> String {
    let mut out = String::new();
    let mut say = |line: String| {
        out.push_str(&line);
        out.push('\n');
    };
    for t in &seen.trouble {
        say(format!("trouble {}", t.replace(['\n', '\r'], " ")));
    }
    for (name, v) in &seen.slots {
        say(format!("slot {name} {}", v.map_or("none".to_owned(), part)));
    }
    for (name, p) in &seen.files {
        say(format!("file {name} {}", part(*p)));
    }
    for (name, r) in &seen.regions {
        let kind = match r.kind {
            Kind::Log => "log",
            Kind::Pages => "pages",
        };
        let generation = r.generation.unwrap_or(0);
        say(format!("region {name} {kind} {generation}"));
        // Blocks that follow from the one before are counted, not said.
        let mut left = &r.blocks[..];
        while let Some(first) = left.first() {
            let same = |(n, b): &(u64, &Found)| follows(first, *n, b);
            let n = (0u64..).zip(left).take_while(same).count();
            let mut line = format!("blocks {n}");
            for p in first {
                let _ok = write!(line, " {}", part(*p));
            }
            say(line);
            left = &left[n..];
        }
    }
    say("end".to_owned());
    out
}

/// The most blocks a region is believed to have: a damaged count must not
/// take the memory of the machine that judges.
const MOST: usize = (1 << 32) / BLOCK;
/// The most regions.
const REGIONS: usize = 64;

/// Reads back [`seen_text`], line by line.
#[derive(Debug, Default)]
pub struct SeenReader {
    seen: Seen,
    region: Option<String>,
}

impl SeenReader {
    /// Takes one line, without its end; the whole at the `end`.
    ///
    /// # Errors
    ///
    /// A line that is none of [`seen_text`]'s.
    pub fn line(&mut self, line: &str) -> Result<Option<Seen>, String> {
        self.take(line)
            .ok_or_else(|| format!("not a line of what was seen: {line:?}"))
    }

    fn take(&mut self, line: &str) -> Option<Option<Seen>> {
        if let Some(t) = line.strip_prefix("trouble ") {
            self.seen.trouble.push(t.to_owned());
            return Some(None);
        }
        let words: Vec<&str> = line.split(' ').collect();
        match words[..] {
            ["end"] => return Some(Some(std::mem::take(&mut self.seen))),
            ["slot", name, "none"] => {
                let _new = self.seen.slots.insert(name.to_owned(), None);
            }
            ["slot", name, p] => {
                let p = read_part(p)?;
                let _new = self.seen.slots.insert(name.to_owned(), Some(p));
            }
            ["file", name, p] => {
                let _new = self.seen.files.insert(name.to_owned(), read_part(p)?);
            }
            ["region", name, kind, generation] => {
                if self.seen.regions.len() >= REGIONS {
                    return None;
                }
                let region = Region {
                    kind: match kind {
                        "log" => Kind::Log,
                        "pages" => Kind::Pages,
                        _ => return None,
                    },
                    generation: Some(generation.parse().ok()?),
                    blocks: Vec::new(),
                    tail: 0,
                };
                let _new = self.seen.regions.insert(name.to_owned(), region);
                self.region = Some(name.to_owned());
            }
            ["blocks", n, ref parts @ ..] if parts.len() == PARTS => {
                let n: usize = n.parse().ok()?;
                let mut first = [Part::Fill; PARTS];
                for (p, s) in first.iter_mut().zip(parts) {
                    *p = read_part(s)?;
                }
                let r = self.seen.regions.get_mut(self.region.as_ref()?)?;
                if n > MOST - r.blocks.len().min(MOST) {
                    return None;
                }
                for i in 0..n as u64 {
                    r.blocks.push(match first[0] {
                        Part::Stamp(s) if first == whole(s) => whole(s.checked_add(i)?),
                        _ => first,
                    });
                }
            }
            _ => return None,
        }
        Some(None)
    }
}

/// Reads a whole [`seen_text`].
///
/// # Errors
///
/// A line that is none of its, or no `end`.
pub fn parse_seen(text: &str) -> Result<Seen, String> {
    let mut reader = SeenReader::default();
    for line in text.lines() {
        if let Some(seen) = reader.line(line)? {
            return Ok(seen);
        }
    }
    Err("what was seen has no end".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::FILL;

    #[test]
    fn test_what_was_seen_reads_back() {
        let mut mixed = whole(20);
        mixed[3] = Part::Other;
        mixed[4] = Part::Fill;
        let blocks = [
            vec![FILL; 3],
            vec![whole(10), whole(11), whole(12), whole(12), whole(u64::MAX)],
            vec![mixed, mixed, FILL],
        ]
        .concat();
        let region = |kind, blocks| Region {
            kind,
            generation: Some(7),
            blocks,
            tail: 0,
        };
        let seen = Seen {
            regions: [
                ("a".to_owned(), region(Kind::Log, blocks)),
                ("b".to_owned(), region(Kind::Pages, Vec::new())),
            ]
            .into(),
            slots: [
                ("s".to_owned(), None),
                ("t".to_owned(), Some(Part::Stamp(5))),
                ("u".to_owned(), Some(Part::Other)),
            ]
            .into(),
            files: [("f".to_owned(), Part::Stamp(6))].into(),
            trouble: vec!["the store is frozen".to_owned()],
        };
        let text = seen_text(&seen);
        assert_eq!(parse_seen(&text).unwrap(), seen);
        // A run told in one line goes on for its whole length.
        let six: Vec<Found> = (30..36).map(whole).collect();
        let mut long = seen.clone();
        let _was = long.regions.insert("c".to_owned(), region(Kind::Log, six));
        let line = seen_text(&long);
        assert_eq!(line.matches("blocks ").count(), 7, "{line}");
        assert_eq!(parse_seen(&line).unwrap(), long);
        // Eleven blocks in six lines: fill, 10 to 12, 12, the last, two
        // alike, fill.
        assert_eq!(text.matches("blocks ").count(), 6, "{text}");
        assert!(parse_seen(text.strip_suffix("end\n").unwrap()).is_err());
        assert!(parse_seen("region a log 1\nblocks 99999999999 fill\nend\n").is_err());
        assert!(parse_seen("blocks 1 fill fill fill fill fill fill fill fill\nend\n").is_err());
    }
}
