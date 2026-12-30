//! Which calls take a folder's handle and a bare name.

use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_TRAVERSE, SYNCHRONIZE,
};

use crate::nt::{self, Answer, Handle};

const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
/// Not a folder, and a link itself rather than what it points at.
const PLAIN: u32 = 0x40 | 0x0020_0000;
const FOLDER: u32 = 0x1 | 0x20;

fn show<T>(r: &Answer<T>) -> String {
    match r {
        Ok(_) => "yes".into(),
        Err(e) => e.to_string(),
    }
}

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

type Rename = fn(&Handle, i32, u32, Option<&Handle>, &[u16]) -> Answer<()>;

pub fn run(label: &str, base: &Path) {
    println!("== calls on {label}");
    let (a, b, c) = (base.join("a"), base.join("b"), base.join("c"));
    for d in [&a, &b, &c] {
        std::fs::create_dir_all(d).unwrap();
    }
    // A name resolved against the current folder would end here.
    std::env::set_current_dir(&c).unwrap();

    let rights = [
        ("read attributes", FILE_READ_ATTRIBUTES),
        ("list", FILE_LIST_DIRECTORY),
        ("add file", FILE_ADD_FILE),
        ("traverse", FILE_TRAVERSE),
        (
            "as 0.9.0 (list, add file, read attributes)",
            FILE_LIST_DIRECTORY | FILE_ADD_FILE | FILE_READ_ATTRIBUTES,
        ),
        (
            "as 0.9.0 and traverse",
            FILE_LIST_DIRECTORY | FILE_ADD_FILE | FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
        ),
    ];
    let access = FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE;
    // SetFileInformationByHandle and NtSetInformationFile, Ex (replace,
    // POSIX) and legacy (replace).
    let ways: [(&str, Rename, i32, u32); 4] = [
        ("Win32 Ex", nt::rename_win32, 22, 3),
        ("Win32 legacy", nt::rename_win32, 3, 1),
        ("Nt Ex", nt::rename_nt, 65, 3),
        ("Nt legacy", nt::rename_nt, 10, 1),
    ];
    let mut n = 0;
    for (right, bits) in rights {
        let root = match nt::folder(&a, bits) {
            Ok(h) => h,
            Err(e) => {
                println!("{right}: folder not opened, {e}");
                continue;
            }
        };
        n += 1;
        let made = nt::relative(&root, &utf16(&format!("n{n}")), access, FILE_CREATE, PLAIN);
        let opened = nt::relative(
            &root,
            &utf16(&format!("n{n}")),
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_OPEN,
            PLAIN,
        );
        println!(
            "{right}: create {}, open {}, flush {}, free space {}, list {}",
            show(&made),
            show(&opened),
            show(&nt::flush(&root)),
            show(&nt::free(&root)),
            show(&nt::list(&root)),
        );
        for (way, call, class, flags) in ways {
            // The file in the same folder, then in another one.
            for from in [&a, &b] {
                n += 1;
                let source = from.join(format!("s{n}"));
                std::fs::write(&source, b"new").unwrap();
                let to = format!("t{n}");
                // The target exists and is held open, as a reader holds it.
                std::fs::write(a.join(&to), b"old!").unwrap();
                let reader = nt::win32(&a.join(&to), FILE_GENERIC_READ, 3, 0);
                let file = nt::win32(&source, access, 3, 0);
                let Ok(file) = file else {
                    println!("  {way}: source not opened");
                    continue;
                };
                let r = call(&file, class, flags, Some(&root), &utf16(&to));
                let over_open = show(&r);
                drop(reader);
                let r = if r.is_err() {
                    call(&file, class, flags, Some(&root), &utf16(&to))
                } else {
                    r
                };
                drop(file);
                let landed = std::fs::read(a.join(&to)).is_ok_and(|b| b == b"new");
                println!(
                    "  {way}, {}: over an open target {over_open}, over a closed one {}, in the folder: {landed}",
                    if from == &a {
                        "same folder"
                    } else {
                        "from another"
                    },
                    show(&r),
                );
            }
        }
    }

    println!("without a folder handle, the bare name alone:");
    for (way, call, class, flags) in ways {
        n += 1;
        std::fs::write(a.join(format!("s{n}")), b"new").unwrap();
        let file = nt::win32(&a.join(format!("s{n}")), access, 3, 0);
        let r = file.and_then(|f| call(&f, class, flags, None, &utf16(&format!("t{n}"))));
        println!(
            "  {way}: {}, in the file's folder: {}, in the current folder: {}",
            show(&r),
            a.join(format!("t{n}")).exists(),
            c.join(format!("t{n}")).exists(),
        );
    }

    // A second handle to the same folder, for a listing of its own.
    let root = nt::folder(&a, rights[4].1);
    let again = root.and_then(|r| {
        nt::relative(
            &r,
            &[],
            FILE_LIST_DIRECTORY | SYNCHRONIZE,
            FILE_OPEN,
            FOLDER,
        )
    });
    match again {
        Ok(h) => println!(
            "the folder opened again through its own handle: yes, names listed {}, in it {}",
            nt::list(&h).map_or_else(|e| e.to_string(), |v| v.len().to_string()),
            std::fs::read_dir(&a).unwrap().count(),
        ),
        Err(e) => println!("the folder opened again through its own handle: {e}"),
    }
}
