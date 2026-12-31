//! The `store-io` command-line tool.
//!
//! ```text
//! store-io probe [--json [--names]] <dir>
//!                         what store-io learns about the device under <dir>
//! store-io info [--json [--names]] <store>
//!                         a store's device report, regions and space (read-only)
//! store-io copy [--override-refusal] [--accept-stale-pages] [--accept-older]
//!               <old> <new>
//!                         copy a store into a new format-2 store
//! store-io verify <old> <new>
//!                         compare a copy with the store it was made from
//! store-io swap [--accept-losses] <copy> <store>
//!                         put a copy in the place of the store it was made from
//! ```

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

const USAGE: &str = "usage:
  store-io probe [--json [--names]] <dir>
                          show the evidence and durability class of <dir>'s device;
                          --json as JSON, for a program to store and read;
                          --names with what names the drive, the folder and the
                          regions (serial numbers, paths): without it they are
                          left out and listed under \"withheld\"
  store-io info [--json [--names]] <store>
                          show a store's report, regions and space (read-only);
                          --json the report alone, as for probe
  store-io copy [--override-refusal] [--accept-stale-pages] [--accept-older]
                <old> <new>
                          copy the store in <old> into a new format-2 store in <new>
                          (<old> is never written; <new> must hold no store);
                          --override-refusal creates the copy even on a device
                          store-io refuses (its durability is not established;
                          later writable opens need the override too);
                          --accept-stale-pages copies a store whose table is
                          damaged (frozen, or with unavailable regions) as far
                          as it can, and lists what it left out or could not
                          verify;
                          --accept-older copies a store with a log or page
                          region that may be an older generation than its last
                          (refused without it) as it is: the copy's is in
                          doubt too;
                          any copy lists the slots that may hold an older
                          version than the last one committed;
                          exit status 3, the copy made, when it lists anything
  store-io verify <old> <new>
                          compare the copy in <new> with the store in <old> it
                          was made from, every byte, changing neither (the same
                          two, in the same order, as `store-io copy` had):
                          exit status 0 if it is complete, 3 if not (each
                          reason on a line), 1 if the check could not finish;
                          what it cannot show is listed either way, also with
                          exit status 0: read it before removing <old>
  store-io swap [--accept-losses] <copy> <store>
                          put the copy in <copy> (made by `store-io copy <store>
                          <copy>`) in <store>'s place, in one rename, only if
                          neither store changed since the copy (else copy
                          again); <store> then holds the copy, with its own
                          volume id; run it again to finish a swap a crash
                          stopped; --accept-losses swaps in a copy that left
                          something out";

/// `eprintln!` that ignores a standard error that cannot be written: the
/// exit status still says how the command ended, where a panic would not.
macro_rules! err {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _unwritten = writeln!(std::io::stderr().lock(), $($t)*);
    }};
}

/// `println!` that does not panic when stdout is gone: a closed pipe
/// (output piped into `head`) is ignored and the command goes on, so that
/// its exit status is still its answer (a check that says no never ends
/// with 0); any other failure is told and ends it with exit status 1.
macro_rules! out {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = writeln!(std::io::stdout().lock(), $($t)*) {
            if e.kind() != std::io::ErrorKind::BrokenPipe {
                err!("store-io: writing the output failed: {e}");
                std::process::exit(1);
            }
        }
    }};
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["probe", dir] => probe(dir, None),
        ["probe", "--json", dir] if !is_flag(dir) => probe(dir, Some(false)),
        ["probe", "--json", "--names", dir] if !is_flag(dir) => probe(dir, Some(true)),
        ["info", store] => info(store, None),
        ["info", "--json", store] if !is_flag(store) => info(store, Some(false)),
        ["info", "--json", "--names", store] if !is_flag(store) => info(store, Some(true)),
        ["copy", rest @ ..] => match copy_args(rest) {
            // A copy that left something out or unverified: exit status 3.
            Some((from, to, flags)) => match copy(from, to, flags) {
                Ok(true) => return ExitCode::from(3),
                other => other.map(drop),
            },
            None => {
                err!("{USAGE}");
                return ExitCode::from(2);
            }
        },
        ["verify", from, to] if !is_flag(from) && !is_flag(to) => {
            match verify(from, to) {
                // Not a complete copy: exit status 3.
                Ok(false) => return ExitCode::from(3),
                other => other.map(drop),
            }
        }
        // The name and the order of 0.8, for the scripts there are.
        ["check", copy, source] if !is_flag(copy) && !is_flag(source) => {
            err!(
                "store-io: `check <copy> <source>` goes in 1.0: use \
                 `store-io verify <source> <copy>`, the order `store-io copy` has"
            );
            match verify(source, copy) {
                // Not a complete copy: exit status 3.
                Ok(false) => return ExitCode::from(3),
                Err(store_io::Error::NotWritten {
                    cause: store_io::NotWrittenCause::WrongWayRound,
                    ..
                }) => {
                    // The error's own advice is for the order of `verify`.
                    err!(
                        "store-io: the two stores are the wrong way round: the second is a \
                         copy made from the first (`check` takes the copy first)"
                    );
                    return ExitCode::FAILURE;
                }
                other => other.map(drop),
            }
        }
        ["swap", rest @ ..] => match rest {
            [copy, store] if !is_flag(copy) && !is_flag(store) => swap(copy, store, false),
            ["--accept-losses", copy, store] if !is_flag(copy) && !is_flag(store) => {
                swap(copy, store, true)
            }
            _ => {
                err!("{USAGE}");
                return ExitCode::from(2);
            }
        },
        ["--version" | "-V"] => {
            out!("store-io {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            err!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            err!("store-io: {e}");
            if args.first().is_some_and(|a| a == "copy")
                && matches!(
                    e,
                    store_io::Error::UnsafeDevice { .. } | store_io::Error::Unverified { .. }
                )
            {
                err!("store-io: the target's device is refused; --override-refusal copies anyway");
            }
            if matches!(
                e,
                store_io::Error::NotWritten {
                    cause: store_io::NotWrittenCause::LossyCopy,
                    ..
                }
            ) {
                err!("store-io: --accept-losses swaps it in anyway");
            }
            ExitCode::FAILURE
        }
    }
}

/// An argument that looks like an option, never taken as a path.
fn is_flag(a: &str) -> bool {
    a.starts_with("--")
}

/// `json`: as JSON, and with the names or without.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn probe(dir: &str, json: Option<bool>) -> Result<(), store_io::Error> {
    let p = store_io::probe(dir)?;
    if let Some(names) = json {
        // It ends its last line itself.
        let text = if names {
            p.to_json_with_names()
        } else {
            p.to_json()
        };
        out!("{}", text.trim_end());
        return Ok(());
    }
    let d = &p.decision;
    out!("class:    {}", d.class);
    out!("label:    {}", d.label);
    out!("open:     {:?}", d.durable_open);
    for r in d.reasons.iter() {
        match r {
            store_io::Reason::SyncedFolder => out!("WARNING:  {r}"),
            _ => out!("reason:   {r}"),
        }
    }
    for m in d.missing.iter() {
        out!("missing:  {m}");
    }
    out!();
    out!("{:#?}", p.evidence);
    Ok(())
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn info(path: &str, json: Option<bool>) -> Result<(), store_io::Error> {
    let store = store_io::Store::open_readonly(path)?;
    if let Some(names) = json {
        let r = store.report();
        let text = if names {
            r.to_json_with_names()
        } else {
            r.to_json()
        };
        out!("{}", text.trim_end());
        return Ok(());
    }
    out!("{}", store.report());
    out!();
    out!("regions:");
    for r in store.regions() {
        out!("  {:<24} {:?}", r.name, r.kind);
    }
    let s = store.space();
    out!();
    out!(
        "space: container {} B, regions {} B, released {} B, reserved {} B",
        s.container,
        s.regions,
        s.released,
        s.reserved
    );
    for t in &s.tags {
        out!(
            "  tag {:>10}: logical {} B, physical {} B, reserved {} B, cap {:?}",
            t.tag,
            t.logical,
            t.physical,
            t.reserved,
            t.cap
        );
    }
    Ok(())
}

/// `copy`'s flags.
#[derive(Debug, Clone, Copy, Default)]
struct CopyFlags {
    override_refusal: bool,
    accept_stale_pages: bool,
    accept_older: bool,
}

/// `copy`'s arguments: each flag at most once, in any order, before the
/// two directories (neither one that looks like a flag).
fn copy_args<'a>(args: &[&'a str]) -> Option<(&'a str, &'a str, CopyFlags)> {
    let mut flags = CopyFlags::default();
    let mut i = 0;
    while let Some(&a) = args.get(i).filter(|a| is_flag(a)) {
        let set = match a {
            "--override-refusal" => &mut flags.override_refusal,
            "--accept-stale-pages" => &mut flags.accept_stale_pages,
            "--accept-older" => &mut flags.accept_older,
            _ => return None,
        };
        if *set {
            return None;
        }
        *set = true;
        i += 1;
    }
    match args[i..] {
        [from, to] if !is_flag(from) && !is_flag(to) => Some((from, to, flags)),
        _ => None,
    }
}

/// Copies; `Ok(true)` when the report lists anything left out or not
/// verified.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn copy(from: &str, to: &str, flags: CopyFlags) -> Result<bool, store_io::Error> {
    let mut opts = store_io::CopyOptions::default();
    opts.store.trust.override_refusal = flags.override_refusal;
    opts.accept_stale_pages = flags.accept_stale_pages;
    opts.accept_older = flags.accept_older;
    let r = store_io::copy_store(from, to, opts)?;
    out!(
        "copied {} regions, {} bytes, from format {} to format 2{}",
        r.regions,
        r.bytes,
        r.source_format,
        if flags.override_refusal {
            " (device refusal overridden)"
        } else {
            ""
        }
    );
    for id in &r.omitted {
        out!("  left out: table entry {id} (see `store-io info` on the source)");
    }
    for page in &r.lost_pages {
        out!(
            "  lost: table page {page} (its regions are unknown, none copied; any region copied may be superseded by one)"
        );
    }
    for page in &r.stale_pages {
        out!(
            "  stale: table page {page} (its newest commit given up: a region it created is missing, one it released is back)"
        );
    }
    for v in &r.verified_up_to {
        let (name, size) = (&v.name, v.len);
        out!(
            "  copied in full: {name} (its stale page recorded {size} bytes: only those are known to be its data)"
        );
    }
    for name in &r.superseded {
        out!("  possibly superseded: {name} (another region's newer data may cover its bytes)");
    }
    for name in &r.maybe_older {
        out!(
            "  possibly older: {name} (a newer version of it may be lost: check it against your own records)"
        );
    }
    Ok(!(r.omitted.is_empty()
        && r.lost_pages.is_empty()
        && r.stale_pages.is_empty()
        && r.verified_up_to.is_empty()
        && r.superseded.is_empty()
        && r.maybe_older.is_empty()))
}

/// Compares; `Ok(true)` for a complete copy.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn verify(from: &str, to: &str) -> Result<bool, store_io::Error> {
    let c = store_io::verify_copy(from, to, store_io::VerifyOptions::default())?;
    let complete = c.is_complete();
    out!(
        "{}: {} regions, {} bytes compared",
        if complete { "complete" } else { "NOT complete" },
        c.regions,
        c.bytes
    );
    for p in &c.problems {
        out!("  {p}");
    }
    if c.more_problems > 0 {
        out!("  and {} more", c.more_problems);
    }
    for l in &c.limits {
        out!("  not shown: {l}");
    }
    Ok(complete)
}

/// Swaps; lists the copy's losses when there are any.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn swap(copy: &str, store: &str, accept_losses: bool) -> Result<(), store_io::Error> {
    let opts = store_io::SwapOptions::default().with_accept_losses(accept_losses);
    let r = store_io::swap_into(copy, store, opts)?;
    out!(
        "swapped: {store} holds the copy now (its own volume id){}",
        if r.resumed {
            "; an earlier swap finished"
        } else {
            ""
        }
    );
    let l = r.losses;
    for (n, what) in [
        (l.omitted, "table entries left out"),
        (l.lost_pages, "table pages lost"),
        (l.stale_pages, "table pages stale"),
        (l.full_copies, "regions copied in full"),
        (l.superseded, "regions possibly superseded"),
    ] {
        if n > 0 {
            out!("  accepted: {n} {what}");
        }
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn swap(_copy: &str, _store: &str, _accept_losses: bool) -> Result<(), store_io::Error> {
    probe("", None)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn verify(_from: &str, _to: &str) -> Result<bool, store_io::Error> {
    probe("", None).map(|()| false)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn copy(_from: &str, _to: &str, _flags: CopyFlags) -> Result<bool, store_io::Error> {
    probe("", None).map(|()| false)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn probe(_dir: &str, _json: Option<bool>) -> Result<(), store_io::Error> {
    Err(store_io::Error::unsupported(store_io::Capability::Platform))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn info(_path: &str, _json: Option<bool>) -> Result<(), store_io::Error> {
    probe("", None)
}
