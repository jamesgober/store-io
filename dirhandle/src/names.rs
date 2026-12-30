//! Names at the edge.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use store_io::{CertId, Directory, DirectoryOptions, Trust};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ADD_FILE, FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
};

use crate::nt;

const PLAIN: u32 = 0x40 | 0x0020_0000;

/// `path` in the form that Win32 does not rewrite.
fn verbatim(path: &Path) -> PathBuf {
    let mut s = OsString::from(r"\\?\");
    s.push(path);
    PathBuf::from(s)
}

/// Every file under `base`, by its path from there.
fn files(base: &Path) -> BTreeSet<String> {
    let mut all = BTreeSet::new();
    let mut open = vec![verbatim(base)];
    while let Some(d) = open.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                open.push(p);
            } else {
                let s = p.strip_prefix(verbatim(base)).unwrap();
                all.insert(format!("{s:?}"));
            }
        }
    }
    all
}

fn short(s: &str) -> String {
    if s.chars().count() > 40 {
        let head: String = s.chars().take(12).collect();
        format!("{head}... ({} characters)", s.chars().count())
    } else {
        s.to_owned()
    }
}

pub fn run(label: &str, base: &Path) {
    println!("== names on {label}");
    let base = base.join("names");
    let d = base.join("d");
    std::fs::create_dir_all(d.join("sub")).unwrap();
    let list = [
        "plain".to_owned(),
        "dot.".into(),
        "space ".into(),
        "CON".into(),
        "NUL".into(),
        "COM1".into(),
        "CON.txt".into(),
        "plain2:stream".into(),
        "plain3::$DATA".into(),
        r"sub\inside".into(),
        "sub/inside".into(),
        r"..\outside".into(),
        "../outside".into(),
        r"\rooted".into(),
        "..".into(),
        ".".into(),
        String::new(),
        "star*".into(),
        "ask?".into(),
        "less<".into(),
        "pipe|".into(),
        "quote\"".into(),
        "tab\t".into(),
        "nul\0byte".into(),
        "TILDE~1.TXT".into(),
        "n".repeat(255),
        "n".repeat(256),
    ];
    let access = FILE_LIST_DIRECTORY | FILE_ADD_FILE | FILE_READ_ATTRIBUTES;
    let root = nt::folder(&d, access).unwrap_or_else(|e| panic!("{e}"));
    let opts = DirectoryOptions::default().with_trust(Trust::default().with_attestation(CertId(1)));
    let dir = Directory::open_with(&d, opts.clone());
    let mut before = files(&base);
    let mut made = |r: String| {
        let now = files(&base);
        let new: Vec<String> = now.difference(&before).map(|s| short(s)).collect();
        for f in &now {
            if !before.contains(f) {
                // Each way starts without the file of the one before.
                let name = f.trim_matches('"').replace(r"\\", r"\");
                let _gone = std::fs::remove_file(verbatim(&base).join(name));
            }
        }
        before = files(&base);
        format!("{r} -> {new:?}")
    };
    for name in &list {
        println!("{:?}", short(name));
        let w = nt::win32(&d.join(name), FILE_GENERIC_WRITE, 1, 0);
        let r = w.map_or_else(|e| e.to_string(), |_| "made".into());
        println!("  Win32 by path: {}", made(r));
        let u: Vec<u16> = name.encode_utf16().collect();
        let w = nt::relative(&root, &u, FILE_GENERIC_WRITE, 2, PLAIN);
        let r = w.map_or_else(|e| e.to_string(), |_| "made".into());
        println!("  NtCreateFile by handle: {}", made(r));
        if let Ok(dir) = &dir {
            let r = dir.replace(name, b"x");
            let r = r.map_or_else(|e| format!("{e:?}"), |_| "made".into());
            println!("  store-io 0.9.0: {}", made(r));
        }
    }
    if let Err(e) = &dir {
        println!("store-io 0.9.0 does not open the folder: {e:?}");
    }

    // A folder whose path is longer than 260 characters.
    let mut long = d.clone();
    for _ in 0..4 {
        long.push("p".repeat(80));
    }
    std::fs::create_dir_all(verbatim(&long)).unwrap();
    for p in [long.clone(), verbatim(&long)] {
        let how = if p == long { "plain" } else { "verbatim" };
        let r = nt::folder(&p, access)
            .and_then(|h| nt::relative(&h, &[u16::from(b'x')], FILE_GENERIC_WRITE, 3, PLAIN));
        let r = r.map_or_else(|e| e.to_string(), |_| "made".into());
        println!("folder with a long path, {how}: handle and file {r}");
        let r = Directory::open_with(&p, opts.clone()).and_then(|x| x.replace("y", b"y"));
        println!("  store-io 0.9.0: {r:?}");
    }
}
