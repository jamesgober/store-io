//! The directory's handle cache (R5.10): open files kept for `read`, a
//! leaf.
//!
//! At most `budget` handles are kept, the least recently used dropped
//! first. Entries are keyed by the exact name and dropped by every replace,
//! batch and remove through the directory handle of any name a file system
//! could take for the same file ([`invalidate`]): names equal once
//! [`folded`] (ASCII case, the characters a file system may take for ASCII,
//! ignorable code points), and every pair of names of which either has a
//! non-ASCII character. Non-ASCII case (`Ä` and `ä`), Unicode normalization
//! (`é` as one code point or two) and compatibility mappings (ZFS with
//! `normalization=formKC` takes fullwidth `ａ` for `a`) are folded
//! differently by each file system, so a non-ASCII name may alias an ASCII
//! one as well as another non-ASCII one: a change of an ASCII name drops
//! every non-ASCII name's handle, and a change of a non-ASCII name drops
//! every handle. That drops more than it must, never less. Handles are
//! `Arc`-held: an eviction or an invalidation drops the cache's reference
//! only, and a read in flight holds its own, so a handle the cache let go
//! of keeps reading the file it opened, and no descriptor reused by the OS
//! ever serves another file's bytes. Handles let go are dropped (closed,
//! when the last reference goes) after the mutex is released.
//!
//! A reader that finds no handle takes a [`Ticket`] before it opens the
//! file. Each invalidation renews its name's epoch, and the ticket inserts
//! the reader's handle only if the epoch is still the one it took, so a
//! reader that opened the old file never caches it after an acknowledged
//! replace or remove. An entry with no handle and no reader is removed: the
//! map holds at most `budget` handles plus the readers in flight.
//!
//! One mutex, never held across I/O.
//!
//! [`invalidate`]: HandleCache::invalidate

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// One name's entry.
struct Entry<H> {
    handle: Option<Arc<H>>,
    /// Renewed by every invalidation of the name.
    epoch: u64,
    /// Tickets outstanding for the name.
    readers: u32,
    /// When the handle was last used (the cache's clock).
    used: u64,
}

struct Inner<H> {
    map: HashMap<String, Entry<H>>,
    /// Handles kept (entries with `handle` set).
    open: usize,
    /// The clock for `used`.
    tick: u64,
    /// The source of epochs: never repeats, so an entry removed and made
    /// again never takes an epoch a ticket still holds.
    epochs: u64,
}

/// Open handles by name (see the module docs).
pub(crate) struct HandleCache<H> {
    inner: Mutex<Inner<H>>,
    budget: usize,
}

/// What a lookup found.
pub(crate) enum Lookup<'a, H> {
    /// A cached handle, now the most recently used.
    Hit(Arc<H>),
    /// None: open the file, then offer the handle to the ticket.
    Miss(Ticket<'a, H>),
}

/// A reader's claim on its name's epoch, taken before it opens the file.
pub(crate) struct Ticket<'a, H> {
    cache: &'a HandleCache<H>,
    name: String,
    epoch: u64,
}

/// The name with ASCII case folded, each character a file system may take
/// for ASCII mapped to it, and the code points `ignorable` names dropped
/// (HFS+, and Linux case-folding directories, skip them). Mapped to ASCII:
/// a character the uppercase of whose lowercase is ASCII (`ſ` to `s`, `ı`
/// to `i`, `K` (Kelvin) to `k`, `ß` and `ẞ` to `ss`, `ﬅ` to `st`: NTFS
/// upcases, case-folding file systems fold so); the two whose canonical
/// decomposition is ASCII (`;` U+037E, `` ` `` U+1FEF: normalizing file
/// systems take them so); and the fullwidth forms U+FF01 to U+FF5E, the one
/// dot leader U+2024, the small full stop U+FE52 and the small hyphen-minus
/// U+FE63, whose compatibility
/// decomposition is ASCII (ZFS with `normalization=formKC` or `formKD`
/// takes them so). `İ` is kept: no case-insensitive file system takes it
/// for `i`. Other non-ASCII characters are kept as they are, among them
/// other compatibility forms (`ℌ`, the ideographic space U+3000) that
/// NFKC alone maps to ASCII: their case and normalization are folded
/// differently by each file system, so callers treat a name with a
/// non-ASCII character as possibly any other name where that matters.
pub(crate) fn folded(name: &str, ignorable: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars().filter(|&c| !ignorable(c)) {
        let one = match c {
            c if c.is_ascii() => c.to_ascii_lowercase(),
            c => match ascii_twin(c) {
                Some(twin) => {
                    out.push_str(&twin);
                    continue;
                }
                None => c,
            },
        };
        out.push(one);
    }
    out
}

/// The ASCII a file system may take the non-ASCII `c` for, lowercase (see
/// [`folded`]).
fn ascii_twin(c: char) -> Option<String> {
    match c {
        '\u{37E}' => return Some(";".to_owned()),
        '\u{1FEF}' => return Some("`".to_owned()),
        '\u{2024}' | '\u{FE52}' => return Some(".".to_owned()),
        '\u{FE63}' => return Some("-".to_owned()),
        '\u{FF01}'..='\u{FF5E}' => {
            let ascii = char::from_u32(c as u32 - 0xFF01 + 0x21)?;
            return Some(ascii.to_ascii_lowercase().to_string());
        }
        _ => {}
    }
    let round: String = c.to_lowercase().flat_map(char::to_uppercase).collect();
    round.is_ascii().then(|| round.to_ascii_lowercase())
}

/// A changed name as [`HandleCache::invalidate`] compares it: folded, and
/// whether the name as given has a non-ASCII character.
pub(crate) type Key = (String, bool);

/// The [`Key`] of `name`, folded by `fold`.
pub(crate) fn key_of(name: &str, fold: impl Fn(&str) -> String) -> Key {
    (fold(name), !name.is_ascii())
}

/// Whether a change of the name with `key` may change the file `other`
/// names (see the module docs): equal folded, or either name, as given,
/// holding a non-ASCII character (decided on the names given, not the
/// folded ones: `i\u{307}` and `İ` fold apart, and one is ASCII folded).
fn may_alias(key: &Key, other: &Key) -> bool {
    key.0 == other.0 || key.1 || other.1
}

impl<H> HandleCache<H> {
    /// An empty cache keeping at most `budget` handles (at least 1: the
    /// caller refuses 0).
    pub(crate) fn new(budget: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                map: HashMap::new(),
                open: 0,
                tick: 0,
                epochs: 0,
            }),
            budget: budget.max(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner<H>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The handle for `name`, or a ticket to offer one.
    pub(crate) fn lookup(&self, name: &str) -> Lookup<'_, H> {
        let mut g = self.lock();
        let g = &mut *g;
        g.tick += 1;
        let tick = g.tick;
        if let Some(e) = g.map.get_mut(name) {
            if let Some(h) = &e.handle {
                e.used = tick;
                return Lookup::Hit(Arc::clone(h));
            }
            e.readers += 1;
            return Lookup::Miss(Ticket {
                cache: self,
                name: name.to_owned(),
                epoch: e.epoch,
            });
        }
        g.epochs += 1;
        let epoch = g.epochs;
        let _new = g.map.insert(
            name.to_owned(),
            Entry {
                handle: None,
                epoch,
                readers: 1,
                used: tick,
            },
        );
        Lookup::Miss(Ticket {
            cache: self,
            name: name.to_owned(),
            epoch,
        })
    }

    /// Drops every handle kept for a name that may name the same file as
    /// one of `keys` (each made by [`key_of`] with `fold`, the directory's
    /// [`folded`]), and renews their epochs, so no ticket taken before this
    /// inserts. One pass over the entries for all of `keys`.
    pub(crate) fn invalidate(&self, keys: &[Key], fold: impl Fn(&str) -> String) {
        let mut closed: Vec<Arc<H>> = Vec::new();
        {
            let mut g = self.lock();
            let g = &mut *g;
            let mut gone = Vec::new();
            for (n, e) in &mut g.map {
                let f = key_of(n, &fold);
                if !keys.iter().any(|k| may_alias(k, &f)) {
                    continue;
                }
                g.epochs += 1;
                e.epoch = g.epochs;
                if let Some(h) = e.handle.take() {
                    g.open -= 1;
                    closed.push(h);
                }
                if e.readers == 0 {
                    gone.push(n.clone());
                }
            }
            for n in gone {
                let _removed = g.map.remove(&n);
            }
        }
        // Closed (if no read holds them) outside the mutex.
        drop(closed);
    }

    /// Handles kept now.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn open(&self) -> usize {
        self.lock().open
    }

    /// Entries now (kept handles and names with readers in flight).
    #[cfg(all(test, not(loom)))]
    pub(crate) fn entries(&self) -> usize {
        self.lock().map.len()
    }
}

impl<H> Ticket<'_, H> {
    /// Offers the reader's handle: kept if no invalidation of the name came
    /// since the ticket was taken (and none is kept already), the least
    /// recently used handle dropped past the budget. Either way the
    /// reader's own `Arc` is unaffected.
    pub(crate) fn insert(self, handle: Arc<H>) {
        let mut spare = Some(handle);
        let mut closed: Vec<Arc<H>> = Vec::new();
        {
            let mut g = self.cache.lock();
            let g = &mut *g;
            g.tick += 1;
            let tick = g.tick;
            let kept = match g.map.get_mut(&self.name) {
                Some(e) if e.epoch != self.epoch || e.handle.is_some() => false,
                Some(e) => {
                    e.handle = spare.take();
                    e.used = tick;
                    true
                }
                None => false,
            };
            if kept {
                g.open += 1;
            }
            while g.open > self.cache.budget {
                let oldest = g
                    .map
                    .iter()
                    .filter(|(_, e)| e.handle.is_some())
                    .min_by_key(|(_, e)| e.used)
                    .map(|(n, _)| n.clone());
                let Some(n) = oldest else {
                    break;
                };
                let remove = match g.map.get_mut(&n) {
                    Some(e) => {
                        closed.extend(e.handle.take());
                        e.readers == 0
                    }
                    None => false,
                };
                g.open -= 1;
                if remove {
                    let _removed = g.map.remove(&n);
                }
            }
        }
        // The evicted handles, and the reader's when not kept, closed (if
        // no read holds them) outside the mutex.
        drop(closed);
        drop(spare);
    }
}

impl<H> Drop for Ticket<'_, H> {
    fn drop(&mut self) {
        let mut g = self.cache.lock();
        let remove = match g.map.get_mut(&self.name) {
            Some(e) => {
                e.readers = e.readers.saturating_sub(1);
                e.readers == 0 && e.handle.is_none()
            }
            None => false,
        };
        if remove {
            let _removed = g.map.remove(&self.name);
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;

    fn fold(n: &str) -> String {
        folded(n, |_| false)
    }

    fn inv(c: &HandleCache<u32>, name: &str) {
        c.invalidate(&[key_of(name, fold)], fold);
    }

    fn miss<'a>(c: &'a HandleCache<u32>, name: &str) -> Ticket<'a, u32> {
        match c.lookup(name) {
            Lookup::Miss(t) => t,
            Lookup::Hit(h) => panic!("{name} cached: {h}"),
        }
    }

    fn hit(c: &HandleCache<u32>, name: &str) -> Option<u32> {
        match c.lookup(name) {
            Lookup::Hit(h) => Some(*h),
            Lookup::Miss(_) => None,
        }
    }

    #[test]
    fn test_a_miss_then_an_insert_hits() {
        let c = HandleCache::new(4);
        miss(&c, "a").insert(Arc::new(1));
        assert_eq!(hit(&c, "a"), Some(1));
        assert_eq!(c.open(), 1);
        assert_eq!(hit(&c, "b"), None, "never cached");
        assert_eq!(c.entries(), 1, "the dropped ticket left no entry");
    }

    #[test]
    fn test_the_least_recently_used_goes_past_the_budget() {
        let c = HandleCache::new(2);
        miss(&c, "a").insert(Arc::new(1));
        miss(&c, "b").insert(Arc::new(2));
        // `a` used again: `b` is now the oldest.
        assert_eq!(hit(&c, "a"), Some(1));
        miss(&c, "c").insert(Arc::new(3));
        assert_eq!(c.open(), 2);
        assert_eq!(hit(&c, "b"), None, "the oldest went");
        assert_eq!(hit(&c, "a"), Some(1));
        assert_eq!(hit(&c, "c"), Some(3));
        assert_eq!(c.entries(), 2, "bounded: the evicted entry is gone");
    }

    #[test]
    fn test_a_budget_of_one_keeps_one() {
        let c = HandleCache::new(1);
        for (i, n) in ["a", "b", "c", "a"].into_iter().enumerate() {
            miss(&c, n).insert(Arc::new(i as u32));
            assert_eq!(c.open(), 1);
            assert_eq!(c.entries(), 1);
        }
        assert_eq!(hit(&c, "a"), Some(3));
    }

    #[test]
    fn test_an_invalidation_drops_the_handle_and_refuses_an_earlier_ticket() {
        let c = HandleCache::new(4);
        miss(&c, "a").insert(Arc::new(1));
        inv(&c, "a");
        assert_eq!(c.open(), 0);
        assert_eq!(c.entries(), 0);
        // A reader takes its ticket, opens the old file; a replace lands;
        // the reader's handle is not kept.
        let t = miss(&c, "a");
        inv(&c, "a");
        t.insert(Arc::new(2));
        assert_eq!(hit(&c, "a"), None, "the old file's handle was cached");
        assert_eq!(c.entries(), 0);
        // A ticket taken after the invalidation inserts.
        miss(&c, "a").insert(Arc::new(3));
        assert_eq!(hit(&c, "a"), Some(3));
    }

    #[test]
    fn test_two_readers_one_insert_and_the_entry_survives_a_reader() {
        let c = HandleCache::new(4);
        let t1 = miss(&c, "a");
        let t2 = miss(&c, "a");
        t1.insert(Arc::new(1));
        // The second's handle is not kept over the first's.
        t2.insert(Arc::new(2));
        assert_eq!(hit(&c, "a"), Some(1));
        assert_eq!(c.open(), 1);
        // An invalidation while a reader is in flight keeps the entry (and
        // the reader's epoch out of date) until the reader is done.
        let t3 = {
            inv(&c, "a");
            miss(&c, "a")
        };
        let t4 = miss(&c, "a");
        inv(&c, "a");
        assert_eq!(c.entries(), 1, "readers in flight");
        drop(t3);
        t4.insert(Arc::new(4));
        assert_eq!(c.entries(), 0, "the last reader removed it");
    }

    #[test]
    fn test_a_handle_held_by_a_reader_outlives_eviction_and_invalidation() {
        let c = HandleCache::new(1);
        let h = Arc::new(7);
        miss(&c, "a").insert(Arc::clone(&h));
        let in_flight = match c.lookup("a") {
            Lookup::Hit(h) => h,
            Lookup::Miss(_) => panic!("not cached"),
        };
        // Evicted by another name.
        miss(&c, "b").insert(Arc::new(8));
        assert_eq!(*in_flight, 7, "the reader's handle is its own");
        assert_eq!(hit(&c, "a"), None);
        // Invalidated while held.
        let again = match c.lookup("b") {
            Lookup::Hit(h) => h,
            Lookup::Miss(_) => panic!("not cached"),
        };
        inv(&c, "b");
        assert_eq!(*again, 8);
        assert_eq!(hit(&c, "b"), None, "never returned after");
        assert_eq!(Arc::strong_count(&h), 2, "only the test and the reader");
    }

    #[test]
    fn test_invalidation_compares_names_folded() {
        let c = HandleCache::new(4);
        miss(&c, "Manifest").insert(Arc::new(1));
        miss(&c, "other").insert(Arc::new(2));
        inv(&c, "MANIFEST");
        assert_eq!(hit(&c, "Manifest"), None);
        assert_eq!(hit(&c, "other"), Some(2));
        // Lookups stay exact: `manifest` is a name of its own.
        miss(&c, "manifest").insert(Arc::new(3));
        assert_eq!(hit(&c, "Manifest"), None);
        assert_eq!(hit(&c, "manifest"), Some(3));
    }

    #[test]
    fn test_folding_drops_ignorables_and_folds_case() {
        let f = folded("A\u{200B}\u{212A}\u{17F}\u{131}\u{130}", |c| {
            c == '\u{200B}'
        });
        assert_eq!(f, "aksi\u{130}", "İ is kept");
    }

    /// Every non-ASCII character whose Unicode uppercase or lowercase is
    /// ASCII folds to ASCII: a file system that maps it so can make it
    /// alias an ASCII name. `İ`, whose lowercase only starts with `i`
    /// (`i` and a combining dot), is kept.
    #[test]
    fn test_every_character_with_an_ascii_case_twin_folds_to_ascii() {
        for c in (0x80..=0x10_FFFF).filter_map(char::from_u32) {
            let upper = c.to_uppercase().all(|u| u.is_ascii());
            let lower = c.to_lowercase().all(|l| l.is_ascii());
            if upper || lower {
                assert!(fold(&c.to_string()).is_ascii(), "U+{:04X}", c as u32);
            }
        }
        for (c, f) in [
            ('\u{DF}', "ss"),
            ('\u{1E9E}', "ss"),
            ('\u{FB05}', "st"),
            ('\u{FB03}', "ffi"),
            ('\u{37E}', ";"),
            ('\u{1FEF}', "`"),
            ('\u{131}', "i"),
            ('\u{FF21}', "a"),
            ('\u{FF41}', "a"),
            ('\u{FF0E}', "."),
            ('\u{FF01}', "!"),
            ('\u{FF5E}', "~"),
            ('\u{2024}', "."),
            ('\u{FE52}', "."),
            ('\u{FE63}', "-"),
        ] {
            assert_eq!(fold(&c.to_string()), f, "U+{:04X}", c as u32);
        }
        // Other non-ASCII stays as it is, `İ` and the fullwidth range's
        // neighbours included.
        for c in [
            '\u{C4}', '\u{130}', '\u{FF00}', '\u{FF5F}', '\u{3000}', '\u{FE62}', '\u{FE64}',
        ] {
            assert_eq!(fold(&c.to_string()), c.to_string(), "U+{:04X}", c as u32);
        }
    }

    #[test]
    fn test_a_non_ascii_change_drops_every_name() {
        let c = HandleCache::new(8);
        // Composed and decomposed `é`, two cases of `ä`, an ASCII name.
        for (i, n) in ["\u{e9}", "e\u{301}", "\u{e4}", "\u{c4}x", "plain"]
            .into_iter()
            .enumerate()
        {
            miss(&c, n).insert(Arc::new(i as u32));
        }
        inv(&c, "\u{c4}");
        for n in ["\u{e9}", "e\u{301}", "\u{e4}", "\u{c4}x"] {
            assert_eq!(hit(&c, n), None, "{n:?} kept");
        }
        assert_eq!(
            hit(&c, "plain"),
            None,
            "a non-ASCII change drops every name"
        );
        // And the reverse: `ä` then `Ä`, NFC then NFD.
        miss(&c, "\u{e4}").insert(Arc::new(5));
        inv(&c, "\u{c4}");
        assert_eq!(hit(&c, "\u{e4}"), None);
        miss(&c, "\u{e9}").insert(Arc::new(6));
        inv(&c, "e\u{301}");
        assert_eq!(hit(&c, "\u{e9}"), None);
        // A non-ASCII change drops ASCII names too: fullwidth `ａ` is `a`
        // to a compatibility-normalizing file system.
        miss(&c, "plain").insert(Arc::new(7));
        inv(&c, "\u{FF50}lain");
        assert_eq!(hit(&c, "plain"), None);
        // And an ASCII change drops every non-ASCII name, leaving other
        // ASCII names alone.
        miss(&c, "\u{e9}").insert(Arc::new(8));
        miss(&c, "other").insert(Arc::new(9));
        inv(&c, "plain");
        assert_eq!(hit(&c, "\u{e9}"), None);
        assert_eq!(hit(&c, "other"), Some(9));
        // Decided on the name as given: `ſ` folds to ASCII `s` and still
        // drops `other`.
        inv(&c, "\u{17F}");
        assert_eq!(hit(&c, "other"), None);
    }

    /// `i` and a combining dot folds to a non-ASCII key, `İ` to itself:
    /// the two still alias, decided on the names as given (H1).
    #[test]
    fn test_a_dotted_i_and_its_decomposition_alias() {
        let c = HandleCache::new(4);
        miss(&c, "i\u{307}").insert(Arc::new(1));
        inv(&c, "\u{130}");
        assert_eq!(hit(&c, "i\u{307}"), None);
        miss(&c, "\u{130}").insert(Arc::new(2));
        inv(&c, "i\u{307}");
        assert_eq!(hit(&c, "\u{130}"), None);
        // `İ` against plain `i`: aliased (non-ASCII), never kept stale.
        miss(&c, "i").insert(Arc::new(3));
        inv(&c, "\u{130}");
        assert_eq!(hit(&c, "i"), None);
    }

    #[test]
    fn test_one_pass_invalidates_every_key() {
        let c = HandleCache::new(8);
        for (i, n) in ["a", "b", "c"].into_iter().enumerate() {
            miss(&c, n).insert(Arc::new(i as u32));
        }
        c.invalidate(&[key_of("A", fold), key_of("c", fold)], fold);
        assert_eq!(hit(&c, "a"), None);
        assert_eq!(hit(&c, "b"), Some(1));
        assert_eq!(hit(&c, "c"), None);
    }
}
