//! The `store-io` command-line tool end to end on the real file system:
//! `store-io copy` (v0.5 E5 C2) copies a store, refuses a target holding
//! one, and `store-io info` reads the copy; `store-io swap` (V8c2) puts
//! a copy in its source's place.

#![cfg(all(
    feature = "cli",
    any(windows, target_os = "linux", target_os = "macos")
))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use store_io::{Store, StoreOptions, Trust};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        // As tests/native.rs: $STORE_IO_TEST_DIR, else $HOME on Linux, else
        // %TEMP%.
        let base = std::env::var_os("STORE_IO_TEST_DIR")
            .or_else(|| std::env::var_os("HOME").filter(|_| cfg!(target_os = "linux")))
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let d = base.join(format!(
            ".store-io-cli-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

fn cli(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_store-io"))
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A copy is made of a store whose slot's newest version is damaged, and
/// says so: the slot named, exit status 3.
#[test]
fn test_copy_names_a_slot_that_may_be_older() {
    let t = TempDir::new("copy-older");
    let probe = store_io::probe(t.path()).unwrap();
    let refused = !matches!(probe.decision.durable_open, store_io::DurableOpen::Allowed);
    let opts = StoreOptions::default().with_trust(Trust::default().with_override_refusal(refused));
    let (old, new) = (t.path().join("old"), t.path().join("new"));
    {
        let s = Store::create(&old, opts).unwrap();
        let slot = s.provision_slot("manifest").unwrap();
        for v in ["version one", "version two"] {
            let _r = slot.commit(v.as_bytes()).unwrap();
        }
    }
    let file = old.join("store.sio");
    let mut b = std::fs::read(&file).unwrap();
    let at = b.windows(11).position(|w| w == b"version two").unwrap() / 4096 * 4096;
    b[at + 100] ^= 0x5a;
    std::fs::write(&file, b).unwrap();
    let mut args = vec!["copy"];
    if refused {
        args.push("--override-refusal");
    }
    args.extend([old.to_str().unwrap(), new.to_str().unwrap()]);
    let out = Command::new(env!("CARGO_BIN_EXE_store-io"))
        .args(&args)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(stdout.contains("possibly older: manifest"), "{stdout}");
    let s = Store::open_readonly(&new).unwrap();
    let read = s.slot("manifest").unwrap().read().unwrap();
    assert_eq!(read.as_deref(), Some(&b"version one"[..]));
}

/// A log that may be an older generation: no copy without
/// `--accept-older`; with it the log is named, exit status 3, and the
/// copy's is in doubt too.
#[test]
fn test_copy_takes_a_log_in_doubt_only_when_asked() {
    let t = TempDir::new("copy-older-log");
    let probe = store_io::probe(t.path()).unwrap();
    let refused = !matches!(probe.decision.durable_open, store_io::DurableOpen::Allowed);
    let opts = StoreOptions::default().with_trust(Trust::default().with_override_refusal(refused));
    let (old, new) = (t.path().join("old"), t.path().join("new"));
    let file = old.join("store.sio");
    let read = || std::fs::read(&file).unwrap();
    let mut before = Vec::new();
    {
        let s = Store::create(&old, opts.clone()).unwrap();
        let wal = s.provision_append_region("wal", 1 << 20).unwrap();
        drop((wal, s));
        before.extend(read());
        let s = Store::open_with(&old, opts).unwrap();
        drop(s.append_region("wal").unwrap().recycle().unwrap());
    }
    let mut b = read();
    // The region's header blocks are the last that changed.
    let at = (0..b.len())
        .step_by(4096)
        .rfind(|&i| before.get(i..i + 4096) != b.get(i..i + 4096))
        .unwrap();
    b[at + 100] ^= 0x5a;
    std::fs::write(&file, b).unwrap();
    let copy = |older: bool| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_store-io"));
        c.arg("copy");
        if refused {
            c.arg("--override-refusal");
        }
        if older {
            c.arg("--accept-older");
        }
        let out = c.arg(&old).arg(&new).output().unwrap();
        let said = [out.stdout.clone(), out.stderr.clone()].concat();
        (
            out.status.code(),
            String::from_utf8_lossy(&said).into_owned(),
        )
    };
    let (code, said) = copy(false);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("accept_older"), "{said}");
    assert!(!new.join("store.sio").exists());
    let (code, said) = copy(true);
    assert_eq!(code, Some(3), "{said}");
    assert!(said.contains("possibly older: wal"), "{said}");
    let s = Store::open_readonly(&new).unwrap();
    assert!(s.append_region("wal").unwrap().may_be_older());
}

#[test]
fn test_copy_copies_a_store_and_refuses_a_second_time() {
    let t = TempDir::new("copy");
    let probe = store_io::probe(t.path()).unwrap();
    let refused = !matches!(probe.decision.durable_open, store_io::DurableOpen::Allowed);
    let opts = StoreOptions::default().with_trust(Trust::default().with_override_refusal(refused));
    let (old, new) = (t.path().join("old"), t.path().join("new"));
    {
        let s = Store::create(&old, opts.clone()).unwrap();
        let wal = s.provision_append_region("wal", 1 << 20).unwrap();
        wal.append_durable(b"order 1001").unwrap();
        let pages = s.provision_page_region("pages", 1 << 20).unwrap();
        let block = pages.block_size();
        pages
            .write_durable(pages.pos(block).unwrap(), &vec![7u8; block as usize])
            .unwrap();
        s.provision_slot("manifest")
            .unwrap()
            .commit(b"the manifest")
            .unwrap();
    }
    let (old_s, new_s) = (old.to_str().unwrap(), new.to_str().unwrap());
    if refused {
        // Without the override: refused, no store made, the flag named.
        let out = Command::new(env!("CARGO_BIN_EXE_store-io"))
            .args(["copy", old_s, new_s])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("--override-refusal"));
        assert!(!new.join("store.sio").exists());
    }
    let mut args = vec!["copy"];
    if refused {
        args.push("--override-refusal");
    }
    args.extend([old_s, new_s]);
    let (ok, stdout, stderr) = cli(&args);
    assert!(ok, "{stdout}{stderr}");
    assert!(stdout.starts_with("copied 3 regions"), "{stdout}");

    let s = Store::open_readonly(&new).unwrap();
    assert_eq!(s.report().format, 2);
    let mut regions = s.regions();
    regions.sort_by(|a, b| a.name.cmp(&b.name));
    let names: Vec<_> = regions.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["manifest", "pages", "wal"]);
    let pages = s.page_region("pages").unwrap();
    let block = pages.block_size();
    let mut b = vec![0u8; block as usize];
    pages.read(pages.pos(block).unwrap(), &mut b).unwrap();
    assert!(b.iter().all(|&x| x == 7));
    let mut w = vec![0u8; 4096];
    s.append_region("wal").unwrap().read(0, &mut w).unwrap();
    assert_eq!(&w[..10], b"order 1001");
    assert_eq!(
        s.slot("manifest").unwrap().read().unwrap().unwrap(),
        b"the manifest"
    );
    drop((pages, s));

    // `info` reads the copy; a second copy into it is refused.
    let (ok, stdout, _) = cli(&["info", new_s]);
    assert!(ok && stdout.contains("manifest"), "{stdout}");
    let out = Command::new(env!("CARGO_BIN_EXE_store-io"))
        .args(&args)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("already exists"), "{stderr}");
    // `--accept-stale-pages` (before or after the override) on a healthy
    // store: an ordinary copy, nothing listed.
    let third = t.path().join("third");
    let third_s = third.to_str().unwrap();
    let mut args = vec!["copy", "--accept-stale-pages"];
    if refused {
        args.insert(1, "--override-refusal");
    }
    args.extend([old_s, third_s]);
    let (ok, stdout, stderr) = cli(&args);
    assert!(ok, "{stdout}{stderr}");
    assert!(stdout.starts_with("copied 3 regions"), "{stdout}");
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    // Wrong arguments, an option taken for a path among them, an unknown
    // or repeated option: the usage, exit status 2.
    for bad in [
        vec!["copy", old_s],
        vec!["copy", "--override-refusal", new_s],
        vec!["copy", old_s, new_s, "--override-refusal"],
        vec!["copy", "--bogus", old_s, new_s],
        vec![
            "copy",
            "--accept-stale-pages",
            "--accept-stale-pages",
            old_s,
            new_s,
        ],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_store-io"))
            .args(&bad)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
    }
}

/// `swap` puts a copy in its source's place; run again, there is no stamp;
/// a source written since its copy is refused; wrong arguments are the
/// usage.
#[test]
fn test_swap_puts_a_copy_in_place_and_refuses_a_changed_source() {
    let t = TempDir::new("swap");
    let probe = store_io::probe(t.path()).unwrap();
    let refused = !matches!(probe.decision.durable_open, store_io::DurableOpen::Allowed);
    let opts = StoreOptions::default().with_trust(Trust::default().with_override_refusal(refused));
    let (old, new) = (t.path().join("old"), t.path().join("new"));
    {
        let s = Store::create(&old, opts.clone()).unwrap();
        s.provision_slot("manifest")
            .unwrap()
            .commit(b"the manifest")
            .unwrap();
    }
    let (old_s, new_s) = (old.to_str().unwrap(), new.to_str().unwrap());
    let mut copy_args = vec!["copy"];
    if refused {
        copy_args.push("--override-refusal");
    }
    copy_args.extend([old_s, new_s]);
    let copy = || {
        let (ok, stdout, stderr) = cli(&copy_args);
        assert!(ok, "{stdout}{stderr}");
    };
    copy();
    let (ok, stdout, stderr) = cli(&["swap", new_s, old_s]);
    assert!(ok, "{stdout}{stderr}");
    assert!(stdout.starts_with("swapped: "), "{stdout}");
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert!(!new.join("store.sio").exists());
    let s = Store::open_readonly(&old).unwrap();
    assert_eq!(
        s.slot("manifest").unwrap().read().unwrap().unwrap(),
        b"the manifest"
    );
    drop(s);
    let out = Command::new(env!("CARGO_BIN_EXE_store-io"))
        .args(["swap", new_s, old_s])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("no source stamp"), "{stderr}");
    // A source written since its copy.
    copy();
    drop(Store::open_with(&old, opts).unwrap());
    let out = Command::new(env!("CARGO_BIN_EXE_store-io"))
        .args(["swap", "--accept-losses", new_s, old_s])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("copy again"), "{stderr}");
    assert!(new.join("store.sio").exists());
    for bad in [
        vec!["swap", new_s],
        vec!["swap", "--accept-losses", new_s],
        vec!["swap", new_s, old_s, "--accept-losses"],
        vec!["swap", "--bogus", new_s, old_s],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_store-io"))
            .args(&bad)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
    }
}

/// `check` says yes for a copy (exit status 0), no with the reason for one
/// that differs (3) and with what it could not show either way, that it
/// could not finish (1) with a writer in the source or no store, and its
/// usage for wrong arguments (2).
#[test]
fn test_verify_compares_a_copy_with_its_source() {
    let t = TempDir::new("verify");
    let probe = store_io::probe(t.path()).unwrap();
    let refused = !matches!(probe.decision.durable_open, store_io::DurableOpen::Allowed);
    let opts = StoreOptions::default().with_trust(Trust::default().with_override_refusal(refused));
    let (old, new) = (t.path().join("old"), t.path().join("new"));
    {
        let s = Store::create(&old, opts.clone()).unwrap();
        s.provision_slot("manifest")
            .unwrap()
            .commit(b"the manifest")
            .unwrap();
        s.provision_page_region("pages", 64 << 10).unwrap();
    }
    let o = store_io::CopyOptions::default().with_store(opts.clone());
    store_io::copy_store(&old, &new, o).unwrap();
    let (old_s, new_s) = (old.to_str().unwrap(), new.to_str().unwrap());
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_store-io"))
            .args(args)
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.code(), text(&out.stdout), text(&out.stderr))
    };
    let (code, stdout, stderr) = run(&["verify", old_s, new_s]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(
        stdout.starts_with("complete: 2 regions, 65536 bytes compared"),
        "{stdout}"
    );
    assert!(!stdout.contains("source stamp"), "{stdout}");
    // Its stamp gone: still complete, and said.
    std::fs::remove_file(new.join("store.sio.source")).unwrap();
    let (code, stdout, stderr) = run(&["verify", old_s, new_s]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains("  not shown: no source stamp"), "{stdout}");
    // Changed.
    {
        let s = Store::open_with(&new, opts.clone()).unwrap();
        s.slot("manifest").unwrap().commit(b"another").unwrap();
    }
    let (code, stdout, stderr) = run(&["verify", old_s, new_s]);
    assert_eq!(code, Some(3), "{stdout}{stderr}");
    assert!(stdout.starts_with("NOT complete: 2 regions"), "{stdout}");
    assert!(
        stdout.contains("\n  manifest: another object\n"),
        "{stdout}"
    );
    // Its output gone (`| head`): the exit status is still the answer.
    let mut child = Command::new(env!("CARGO_BIN_EXE_store-io"))
        .args(["verify", old_s, new_s])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    assert_eq!(child.wait().unwrap().code(), Some(3), "a closed pipe");
    // Its output on a full disk: the reasons and limits were not told.
    #[cfg(target_os = "linux")]
    {
        let full = || std::fs::File::options().write(true).open("/dev/full");
        let ended = Command::new(env!("CARGO_BIN_EXE_store-io"))
            .args(["verify", old_s, new_s])
            .stdout(full().unwrap())
            .stderr(full().unwrap())
            .status()
            .unwrap();
        assert_eq!(ended.code(), Some(1), "a full disk");
    }
    // The wrong way round, told by the stamp of a copy.
    let third = t.path().join("third");
    let o = store_io::CopyOptions::default().with_store(opts.clone());
    store_io::copy_store(&old, &third, o).unwrap();
    let (code, _, stderr) = run(&["verify", third.to_str().unwrap(), old_s]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("the wrong way round"), "{stderr}");
    // The name and the order it had in 0.8: the same answer, and a hint.
    let (code, stdout, stderr) = run(&["check", third.to_str().unwrap(), old_s]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.starts_with("complete: "), "{stdout}");
    assert!(stderr.contains("store-io verify"), "{stderr}");
    assert_eq!(run(&["check", new_s, old_s]).0, Some(3));
    let (code, _, stderr) = run(&["check", old_s, third.to_str().unwrap()]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("`check` takes the copy first"), "{stderr}");
    assert_eq!(run(&["check", new_s]).0, Some(2));
    // Not finished.
    let writer = Store::open_with(&old, opts).unwrap();
    let (code, _, stderr) = run(&["verify", old_s, new_s]);
    assert_eq!(code, Some(1), "{stderr}");
    drop(writer);
    let none = t.path().join("none");
    let (code, _, stderr) = run(&["verify", old_s, none.to_str().unwrap()]);
    assert_eq!(code, Some(1), "{stderr}");
    for bad in [
        vec!["verify", old_s],
        vec!["verify", old_s, new_s, new_s],
        vec!["verify", "--bogus", old_s],
    ] {
        assert_eq!(run(&bad).0, Some(2), "{bad:?}");
    }
}

/// `--json`: the report as the library writes it, the names only when they
/// are asked for, and nothing else on standard output.
#[test]
fn test_probe_and_info_print_json() {
    let t = TempDir::new("json");
    let dir = t.path().join("db");
    let p = store_io::probe(t.path()).unwrap();
    let refused = !matches!(p.decision.durable_open, store_io::DurableOpen::Allowed);
    let opts = StoreOptions::default().with_trust(Trust::default().with_override_refusal(refused));
    drop(Store::create(&dir, opts).unwrap());
    let (at, db) = (t.path().to_str().unwrap(), dir.to_str().unwrap());
    for (args, kind) in [(["probe", at], "probe"), (["info", db], "store")] {
        let [what, path] = args;
        let (ok, text, err) = cli(&[what, "--json", path]);
        assert!(ok, "{err}");
        let head = format!("{{\n  \"report\": 1,\n  \"kind\": \"{kind}\",\n");
        assert!(text.starts_with(&head), "{text}");
        assert!(text.ends_with("}\n"), "{text}");
        let (ok, named, err) = cli(&[what, "--json", "--names", path]);
        assert!(ok, "{err}");
        assert!(named.contains("\"withheld\": [],"), "{named}");
        // The file system's device number is known on every platform.
        assert!(text.contains("\"filesystem.device\""), "{text}");
        assert_ne!(text, named);
    }
    for bad in [
        vec!["probe", "--names", at],
        vec!["probe", "--names", "--json", at],
        vec!["info", "--json", "--bogus", db],
        vec!["info", "--json"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_store-io"))
            .args(&bad)
            .output()
            .unwrap();
        // `probe --names`: two arguments are a folder of that name.
        assert!(!out.status.success(), "{bad:?}");
    }
}
