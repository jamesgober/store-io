//! store-io 0.9.0 with a `Directory` open on a path that is redirected.

use std::path::{Path, PathBuf};
use std::process::Command;

use store_io::{CertId, Directory, DirectoryOptions, Trust};

fn cmd(line: &str) {
    let out = Command::new("cmd").args(["/c", line]).output().unwrap();
    assert!(
        out.status.success(),
        "{line}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The redirected path: a junction beside folder 1, or the drive `S:`.
struct Link(PathBuf, bool);

impl Link {
    fn to(&self, folder: &Path) {
        if self.1 {
            cmd(&format!("subst S: {}", folder.display()));
        } else {
            cmd(&format!(
                "mklink /J {} {}",
                self.0.display(),
                folder.display()
            ));
        }
    }

    fn off(&self) {
        if self.1 {
            cmd("subst S: /D");
        } else {
            // Removes the junction, not what it points at.
            std::fs::remove_dir(&self.0).unwrap();
        }
    }
}

fn names(dir: &Path) -> String {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    format!("{v:?}")
}

pub fn run(label: &str, one: &Path, two: &Path, how: &str) {
    println!("== {label}: {how}, {} to {}", one.display(), two.display());
    let link = Link(one.with_extension("link"), how == "subst");
    let sub = if link.1 {
        PathBuf::from("S:\\d")
    } else {
        link.0.join("d")
    };
    // The operator's word for the CI machine's virtual disk: it lifts
    // `Unverified`, never `Unsafe`.
    let opts =
        || DirectoryOptions::default().with_trust(Trust::default().with_attestation(CertId(1)));
    for (n, base) in [(1, one), (2, two)] {
        let d = base.join("d");
        std::fs::create_dir_all(&d).unwrap();
        let p = store_io::probe(&d).unwrap();
        println!(
            "folder {n}: {:?}, {:?}, {:?}",
            p.evidence.fs.kind, p.decision.class, p.decision.durable_open
        );
        let direct = Directory::open_with(&d, opts()).and_then(|x| x.replace("direct", b"0"));
        println!("folder {n} opened by its own name: {direct:?}");
    }

    link.to(one);
    let dir = Directory::open_with(&sub, opts()).unwrap();
    println!("before, replace: {:?}", dir.replace("before", b"1"));
    link.off();
    link.to(two);
    println!("-- redirected --");
    println!("after, replace: {:?}", dir.replace("after", b"2"));
    println!(
        "after, replace_batch: {:?}",
        dir.replace_batch(&[("batch-a", &b"3"[..]), ("batch-b", &b"4"[..])])
    );
    dir.forget("before");
    println!("after, read of `before`: {:?}", dir.read("before"));
    println!("after, remove of `before`: {:?}", dir.remove("before"));
    println!("expected: after, batch-a, batch-b in folder 1; folder 2 as it was");
    println!("folder 1: {}", names(&one.join("d")));
    println!("folder 2: {}", names(&two.join("d")));
    let went = two.join("d").join("after").exists();
    println!(
        "RESULT {label}, {how}: {}",
        if went {
            "FAULT, the change is in folder 2"
        } else {
            "right, folder 2 untouched"
        }
    );
    drop(dir);
    link.off();
}
