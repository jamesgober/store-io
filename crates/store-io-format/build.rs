//! Sets the cfg `store_io_vpclmul` when the compiler is Rust 1.89 or later,
//! whose AVX-512 and VPCLMULQDQ intrinsics give CRC-32C its 512-bit folding
//! path (D-192). An older compiler (the MSRV is 1.85) builds without it: the
//! CRC is the same, computed by the `crc32` instruction alone. A 1.89
//! nightly may predate the intrinsics' stabilization, so a nightly or
//! development compiler needs 1.90.

#![allow(
    clippy::print_stdout,
    reason = "a build script talks to Cargo on stdout"
)]

use std::process::Command;

/// The first Rust release with the AVX-512 and VPCLMULQDQ intrinsics.
const WIDE_SINCE: u32 = 89;

/// The first nightly certain to have them (a 1.89 nightly may not).
const WIDE_SINCE_NIGHTLY: u32 = 90;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(store_io_vpclmul)");
    println!("cargo::rerun-if-changed=build.rs");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let version = Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok());
    // "rustc 1.MINOR.PATCH[-nightly] ...": a version it cannot read builds
    // without the path, never with it, and says so.
    let parsed = version.as_deref().and_then(|v| {
        let release = v.split_whitespace().nth(1)?;
        let unstable = release.contains("-nightly") || release.contains("-dev");
        let mut parts = release.split('.');
        (parts.next()? == "1").then_some(())?;
        Some((parts.next()?.parse::<u32>().ok()?, unstable))
    });
    match parsed {
        Some((minor, unstable)) => {
            let since = if unstable {
                WIDE_SINCE_NIGHTLY
            } else {
                WIDE_SINCE
            };
            if minor >= since {
                println!("cargo::rustc-cfg=store_io_vpclmul");
            }
        }
        None => {
            println!("cargo::warning=rustc version unread: CRC-32C built without its 512-bit path")
        }
    }
}
