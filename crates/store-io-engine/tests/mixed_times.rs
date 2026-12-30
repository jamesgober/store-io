//! A container copied by another program while it was written: its first
//! blocks from one moment, the rest from a later one. What an open makes of
//! every such mixture.
#![allow(missing_docs, clippy::unwrap_used, unused_results)]

use std::path::Path;

use store_io_engine::Store;
use store_io_sim::{SimConfig, SimPlatform};

mod format2_util;
use format2_util::{DIR, media, opts, put};

const B: usize = 4096;

fn step(s: &Store<SimPlatform>, round: u8) {
    let wal = s.append_region("log").unwrap();
    for _ in 0..3 {
        let _r = wal.append_durable(&[round; B]).unwrap();
    }
    let pages = s.page_region("pages").unwrap();
    for i in 0..4 {
        let _r = pages
            .write_durable(pages.pos(i * B as u64).unwrap(), &[round; B])
            .unwrap();
    }
    for _ in 0..2 {
        let _r = s.slot("slot").unwrap().commit(&[round; 64]).unwrap();
    }
    let mut t = s.shadow_region("tree").unwrap().begin().unwrap();
    for p in 0..3 {
        t.write(p, &[round; B]).unwrap();
    }
    let _c = t.commit(&[round]).unwrap();
}

/// Each region by name, with its bytes or the error of reading them.
type Read = Vec<(String, Result<Vec<u8>, String>)>;

/// What a store reads as: every region's bytes, by name.
fn read(s: &Store<SimPlatform>) -> Read {
    let all = |f: &dyn Fn() -> Result<Vec<u8>, store_io_core::error::Error>| {
        f().map_err(|e| e.to_string())
    };
    let mut out = Vec::new();
    for name in ["log", "later"] {
        out.push((
            name.to_owned(),
            all(&|| {
                let r = s.append_region(name)?;
                let mut got = Vec::new();
                for i in 0..6u64 {
                    let mut b = vec![0; B];
                    let n = r.read(i * B as u64, &mut b).unwrap_or(0);
                    got.extend_from_slice(&b[..n]);
                }
                Ok(got)
            }),
        ));
    }
    out.push((
        "pages".to_owned(),
        all(&|| {
            let r = s.page_region("pages")?;
            let mut b = vec![0; 4 * B];
            let _n = r.read(r.pos(0)?, &mut b)?;
            Ok(b)
        }),
    ));
    out.push((
        "slot".to_owned(),
        all(&|| Ok(s.slot("slot")?.read()?.unwrap_or_default())),
    ));
    out.push((
        "tree".to_owned(),
        all(&|| {
            let r = s.shadow_region("tree")?;
            let snap = r.snapshot()?;
            let mut got = snap.root().to_vec();
            for p in 0..3 {
                let mut b = vec![0; B];
                snap.read(p, &mut b)?;
                got.extend_from_slice(&b);
            }
            Ok(got)
        }),
    ));
    out
}

/// The bytes of the region `name`, if it reads.
fn of<'a>(all: &'a Read, name: &str) -> Option<&'a [u8]> {
    let (_, r) = all.iter().find(|(n, _)| n == name).unwrap();
    r.as_deref().ok()
}

/// A slot and a shadow region read as one whole version from one of the two
/// moments, or not at all. The rest is not noticed (`docs/GUIDE.md`, section
/// 8, warns of it): every mixture opens, an append or a page region gives
/// bytes of both moments, and a region made between the two is not there.
#[test]
fn test_a_container_mixed_from_two_moments() {
    let p = SimPlatform::new(SimConfig::power_safe(77));
    let s = format2_util::create(&p);
    s.provision_append_region("log", 1 << 18).unwrap();
    s.provision_page_region("pages", 1 << 16).unwrap();
    s.provision_slot("slot").unwrap();
    s.provision_shadow_region("tree", 16).unwrap();
    step(&s, 1);
    let mut old = media(&p);
    step(&s, 2);
    let later = s.provision_append_region("later", 1 << 16).unwrap();
    let _receipt = later.append_durable(&[2; B]).unwrap();
    drop(later);
    let new = media(&p);
    drop(s);
    old.resize(new.len(), 0);
    let at = |bytes: &[u8]| {
        put(&p, 0, bytes);
        let s = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
        read(&s)
    };
    let whole = [at(&old), at(&new)];
    for name in ["slot", "tree"] {
        assert_ne!(of(&whole[0], name).unwrap(), of(&whole[1], name).unwrap());
    }
    let (mut mixed_pages, mut lost) = (0, 0);
    for (first, rest) in [(&old, &new), (&new, &old)] {
        for cut in 0..=old.len() / B {
            let mut both = first[..cut * B].to_vec();
            both.extend_from_slice(&rest[cut * B..]);
            let got = at(&both);
            for name in ["slot", "tree"] {
                if let Some(bytes) = of(&got, name) {
                    let versions = whole.each_ref().map(|w| of(w, name).unwrap());
                    assert!(versions.contains(&bytes), "{name}, cut at {cut}");
                }
            }
            let pages = of(&got, "pages").unwrap();
            mixed_pages += usize::from(pages.contains(&1) && pages.contains(&2));
            lost += usize::from(
                of(&got, "slot") == of(&whole[1], "slot") && of(&got, "later").is_none(),
            );
        }
    }
    assert!(
        mixed_pages > 0,
        "a page region noticed it: say so in the guide"
    );
    assert!(lost > 0, "a lost region was noticed: say so in the guide");
}
