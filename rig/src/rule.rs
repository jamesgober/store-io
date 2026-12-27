//! Which cuts count, and what a campaign's count proves.

/// What is known of one cut, beside the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    /// What the switch measured. `None`: it did not say.
    pub rails: Option<Rails>,
    /// The drive's own counters before and after, if it gave them.
    pub before: Option<Counters>,
    pub after: Option<Counters>,
    /// Whether the machine started anew after it: one that kept running
    /// may show what its own memory holds.
    pub restarted: Option<bool>,
    /// From the last receipt heard before the rails began to fall until the
    /// switch said it was done, in microseconds: at least the receipt's age
    /// when the power went. `None`: there was no receipt.
    pub since_receipt_us: Option<u64>,
    /// Changes attempted before the rails began to fall and never
    /// acknowledged.
    pub under_way: u64,
}

/// The drive's supply after the cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rails {
    /// From the order until every rail was below [`DEAD_MV`].
    pub fell_in_us: u64,
    /// The higher rail once down, in millivolts.
    pub left_mv: u64,
}

/// The drive's count of its power cycles, and of those it was not told of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    pub cycles: u64,
    pub unsafe_shutdowns: u64,
}

/// Below this a rail is dead.
pub const DEAD_MV: u64 = 300;

/// The limits fixed for a drive before its first cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The rails must be dead this soon.
    pub fall_us: u64,
    /// A receipt must be no older than this: the time in which the drive
    /// still loses what its cache holds.
    pub receipt_us: u64,
}

/// Why a cut does not count: nothing, if it does.
#[must_use]
pub fn void(f: &Facts, l: Limits) -> Vec<String> {
    let mut why = Vec::new();
    match f.rails {
        None => why.push("the switch did not say what the rails did".to_owned()),
        Some(r) => {
            if r.left_mv >= DEAD_MV {
                why.push(format!("a rail stayed at {} mV", r.left_mv));
            }
            if r.fell_in_us > l.fall_us {
                why.push(format!("the rails took {} us to fall", r.fell_in_us));
            }
        }
    }
    match (f.before, f.after) {
        (Some(b), Some(a)) => {
            for (what, before, after) in [
                ("power cycles", b.cycles, a.cycles),
                ("unsafe shutdowns", b.unsafe_shutdowns, a.unsafe_shutdowns),
            ] {
                if before.checked_add(1) != Some(after) {
                    why.push(format!("{what} went from {before} to {after}"));
                }
            }
        }
        _ => why.push("the drive's counters are not known".to_owned()),
    }
    match f.restarted {
        Some(true) => {}
        Some(false) => why.push("the machine kept running".to_owned()),
        None => why.push("not known whether the machine restarted".to_owned()),
    }
    match f.since_receipt_us {
        None => why.push("no receipt before the cut".to_owned()),
        Some(us) if us > l.receipt_us => {
            why.push(format!("the last receipt was {us} us before the cut"));
        }
        Some(_) => {}
    }
    if f.under_way == 0 {
        why.push("nothing was under way".to_owned());
    }
    why
}

/// With no loss in `cuts` cuts: the share of cuts that may lose data and
/// still give that result one time in twenty (95 % confidence).
#[must_use]
pub fn bound(cuts: u64) -> f64 {
    if cuts == 0 {
        return 1.0;
    }
    1.0 - 0.05f64.powf(1.0 / cuts as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits {
        fall_us: 50_000,
        receipt_us: 10_000,
    };

    fn good() -> Facts {
        let counters = |n: u64| {
            Some(Counters {
                cycles: 10 + n,
                unsafe_shutdowns: 4 + n,
            })
        };
        Facts {
            rails: Some(Rails {
                fell_in_us: 50_000,
                left_mv: 299,
            }),
            before: counters(0),
            after: counters(1),
            restarted: Some(true),
            since_receipt_us: Some(10_000),
            under_way: 1,
        }
    }

    #[test]
    fn test_a_cut_counts_only_if_every_condition_holds() {
        assert_eq!(void(&good(), LIMITS), [""; 0]);
        type Spoil = (&'static str, fn(&mut Facts));
        let spoil: [Spoil; 12] = [
            ("did not say", |f| f.rails = None),
            ("stayed at 300 mV", |f| {
                f.rails.as_mut().unwrap().left_mv = 300;
            }),
            ("took 50001 us", |f| {
                f.rails.as_mut().unwrap().fell_in_us = 50_001;
            }),
            ("counters are not known", |f| f.before = None),
            ("counters are not known", |f| f.after = None),
            ("power cycles went from 10 to 10", |f| {
                f.after.as_mut().unwrap().cycles = 10;
            }),
            ("unsafe shutdowns went from 4 to 6", |f| {
                f.after.as_mut().unwrap().unsafe_shutdowns = 6;
            }),
            ("kept running", |f| f.restarted = Some(false)),
            ("not known whether", |f| f.restarted = None),
            ("no receipt", |f| f.since_receipt_us = None),
            ("10001 us before", |f| f.since_receipt_us = Some(10_001)),
            ("nothing was under way", |f| f.under_way = 0),
        ];
        for (why, spoil) in spoil {
            let mut f = good();
            spoil(&mut f);
            let said = void(&f, LIMITS);
            assert_eq!(said.len(), 1, "{why}: {said:?}");
            assert!(said[0].contains(why), "{why}: {said:?}");
        }
    }

    #[test]
    fn test_what_a_clean_count_proves() {
        assert!((bound(0) - 1.0).abs() < 1e-12);
        // The rule of three: about 3 / n.
        assert!((bound(3000) - 0.000_998).abs() < 1e-6, "{}", bound(3000));
        assert!((bound(300) - 0.009_936).abs() < 1e-6, "{}", bound(300));
    }
}
