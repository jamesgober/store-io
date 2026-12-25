//! A NUMA node's CPUs (PLANNING R5.11), read from sysfs and parsed as
//! hostile input, for `Platform::set_thread_node`.

use store_io_core::error::OsError;
use store_io_platform::RawResult;

use crate::sys::errno;

/// The highest CPU number accepted from a `cpulist` (Linux's `NR_CPUS`
/// is at most 8192 today); a larger one is malformed input.
const MAX_CPU: usize = 65_535;

/// Longest `cpulist` read.
const CPULIST_MAX: usize = 64 << 10;

/// The CPUs of node `node`: `ENOENT` for a node sysfs does not list,
/// `EINVAL` for a list that does not parse or names no CPU (a memory-only
/// node).
pub(crate) fn cpus(node: u16) -> RawResult<Vec<usize>> {
    let path = format!("/sys/devices/system/node/node{node}/cpulist");
    let text = crate::probe::block::read_bounded(std::path::Path::new(&path), CPULIST_MAX)
        .ok_or_else(|| errno(libc::ENOENT))?;
    match parse_cpulist(&text) {
        Some(cpus) if !cpus.is_empty() => Ok(cpus),
        _ => Err(invalid()),
    }
}

fn invalid() -> OsError {
    errno(libc::EINVAL)
}

/// A kernel CPU list (`0-3,8,10-11`, a newline at the end; empty for a
/// node without CPUs), ascending as written: `None` if any part is not a
/// number or an ascending range of numbers up to [`MAX_CPU`].
pub(crate) fn parse_cpulist(text: &str) -> Option<Vec<usize>> {
    let text = text.trim();
    let mut out = Vec::new();
    if text.is_empty() {
        return Some(out);
    }
    for part in text.split(',') {
        let part = part.trim();
        let num = |s: &str| -> Option<usize> {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse::<usize>().ok().filter(|&n| n <= MAX_CPU)
        };
        let (lo, hi) = match part.split_once('-') {
            Some((a, b)) => (num(a)?, num(b)?),
            None => {
                let n = num(part)?;
                (n, n)
            }
        };
        if lo > hi {
            return None;
        }
        out.extend(lo..=hi);
        if out.len() > MAX_CPU + 1 {
            return None;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn test_cpulists_parse_ranges_and_singles() {
        assert_eq!(parse_cpulist("0-3\n"), Some(vec![0, 1, 2, 3]));
        assert_eq!(parse_cpulist("0,2,4-5"), Some(vec![0, 2, 4, 5]));
        assert_eq!(parse_cpulist("7"), Some(vec![7]));
        assert_eq!(parse_cpulist("\n"), Some(vec![]));
        assert_eq!(parse_cpulist("65535"), Some(vec![65_535]));
    }

    #[test]
    fn test_malformed_cpulists_are_refused() {
        for bad in [
            "a", "1-", "-1", "3-1", "1,,2", "1 2", "65536", "0-65536", "+1", "1-2-3",
        ] {
            assert_eq!(parse_cpulist(bad), None, "{bad:?}");
        }
    }

    /// The CPUs this thread may run on (`sched_getaffinity(2)`).
    fn affinity() -> Vec<usize> {
        // SAFETY: an all-zero cpu_set_t is valid.
        let mut set: libc::cpu_set_t = unsafe { core::mem::zeroed() };
        // SAFETY: sched_getaffinity writes at most `size_of::<cpu_set_t>()`
        // bytes through the pointer, all inside `set`; thread 0 is the
        // caller.
        let r = unsafe {
            libc::sched_getaffinity(0, core::mem::size_of::<libc::cpu_set_t>(), &mut set)
        };
        assert_eq!(r, 0);
        (0..1024)
            // SAFETY: `set` is initialised; CPU_ISSET only reads it.
            .filter(|&c| unsafe { libc::CPU_ISSET(c, &set) })
            .collect()
    }

    /// Node 0 exists on every Linux machine with sysfs; its CPUs parse, and
    /// a thread restricted to one of them runs on exactly that one. The
    /// highest CPU both allowed and on node 0 is used, so on a machine of
    /// more than 64 CPUs the mask's word index is exercised too.
    #[test]
    fn test_node_zero_has_cpus_and_a_thread_is_restricted_to_them() {
        if !std::path::Path::new("/sys/devices/system/node/node0").exists() {
            return;
        }
        let zero = cpus(0).unwrap();
        assert!(!zero.is_empty());
        assert!(cpus(65_000).is_err());
        let (before, all, one) = std::thread::spawn(move || {
            let before = affinity();
            // All of node 0's CPUs this thread may use: exactly those.
            let allowed: Vec<usize> = zero
                .iter()
                .copied()
                .filter(|c| before.contains(c))
                .collect();
            crate::sys::set_affinity(&allowed).unwrap();
            let all = (allowed.clone(), affinity());
            // The highest of them alone: exactly it.
            let c = allowed.iter().copied().max().unwrap();
            crate::sys::set_affinity(&[c]).unwrap();
            (before, all, (c, affinity()))
        })
        .join()
        .unwrap();
        assert!(!before.is_empty());
        assert_eq!(all.1, all.0);
        assert_eq!(one.1, vec![one.0]);
    }
}
