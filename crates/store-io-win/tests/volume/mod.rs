//! Which tests a file system other than NTFS cannot run, said as it is.

#![allow(dead_code)]

/// The file system `STORE_IO_TEST_FS` says the tests run on (`refs-2022`,
/// `refs-2025`, `exfat`); nothing on NTFS, where every test runs.
pub fn test_fs() -> String {
    std::env::var("STORE_IO_TEST_FS").unwrap_or_default()
}

/// Whether the file system named is one of `on`, which cannot do what comes
/// next: says so, and why.
#[allow(clippy::print_stderr)]
pub fn skipped(on: &[&str], why: &str) -> bool {
    let fs = test_fs();
    let skip = on.contains(&fs.as_str());
    if skip {
        eprintln!("SKIPPED on {fs}: {why}");
    }
    skip
}
