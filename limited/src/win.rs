use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::Command;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, LUID, SetHandleInformation,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, LUA_TOKEN,
    LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_REMOVED, TOKEN_ALL_ACCESS,
    TOKEN_PRIVILEGES,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW, WaitForSingleObject,
};

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain([0]).collect()
}

fn icacls(args: &[&str]) {
    let out = Command::new("icacls").args(args).output().unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

/// Runs `line` with this process's token less every administrator's right.
fn as_plain_user(line: &str, traverse: bool) -> u32 {
    let mut token: HANDLE = std::ptr::null_mut();
    let mut plain: HANDLE = std::ptr::null_mut();
    let mut line = wide(line);
    let handles = [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ];
    // SAFETY: every pointer is to a live local of the type the call takes;
    // the handles are this process's own and closed once.
    unsafe {
        assert_ne!(
            OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut token),
            0
        );
        assert_ne!(
            CreateRestrictedToken(
                token,
                LUA_TOKEN | DISABLE_MAX_PRIVILEGE,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                &mut plain,
            ),
            0,
            "{}",
            GetLastError()
        );
        if traverse {
            check_traverse(plain);
        }
        for h in handles {
            SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
        }
        let mut start: STARTUPINFOW = std::mem::zeroed();
        start.cb = size_of::<STARTUPINFOW>() as u32;
        start.dwFlags = STARTF_USESTDHANDLES;
        [start.hStdInput, start.hStdOutput, start.hStdError] = handles;
        let mut made: PROCESS_INFORMATION = std::mem::zeroed();
        assert_ne!(
            CreateProcessAsUserW(
                plain,
                std::ptr::null(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                0,
                std::ptr::null(),
                std::ptr::null(),
                &start,
                &mut made,
            ),
            0,
            "{}",
            GetLastError()
        );
        WaitForSingleObject(made.hProcess, INFINITE);
        let mut code = 0;
        GetExitCodeProcess(made.hProcess, &mut code);
        for h in [made.hThread, made.hProcess, plain, token] {
            CloseHandle(h);
        }
        code
    }
}

/// Takes `SeChangeNotifyPrivilege` from `token`: Windows then checks the
/// right to traverse each folder on a path.
fn check_traverse(token: HANDLE) {
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    let name = wide("SeChangeNotifyPrivilege");
    // SAFETY: as above; `token` is a live token handle.
    unsafe {
        let found = LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid);
        assert_ne!(found, 0, "{}", GetLastError());
        let gone = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_REMOVED,
            }],
        };
        let (old, len) = (std::ptr::null_mut(), std::ptr::null_mut());
        let done = AdjustTokenPrivileges(token, 0, &gone, 0, old, len);
        assert_ne!(done, 0, "{}", GetLastError());
        assert_eq!(GetLastError(), 0);
    }
}

macro_rules! uses {
    ($name:ident, $lib:ident) => {
        fn $name(dir: &Path) {
            use $lib::{CertId, Directory, DirectoryOptions, Trust};
            let say = |what: &str, r: String| println!("  {:6} {what}: {r}", stringify!($lib));
            let trust = Trust::default()
                .with_attestation(CertId(1))
                .with_override_refusal(true);
            let opened =
                Directory::open_with(dir, DirectoryOptions::default().with_trust(trust.clone()));
            let d = match opened {
                Ok(d) => d,
                Err(e) => return say("open", format!("{e:?}")),
            };
            let brief = |r: Result<_, $lib::Error>| r.map(|_| "done").map_err(|e| e.to_string());
            say("a new name", format!("{:?}", brief(d.replace("a", b"1"))));
            say("over it", format!("{:?}", brief(d.replace("a", b"2"))));
            let batch = d.replace_batch(&[("a", &b"3"[..]), ("b", &b"3"[..])]);
            say("a batch", format!("{:?}", batch.map(|_| "done")));
            d.forget("a");
            say("read", format!("{:?}", d.read("a")));
            say("remove", format!("{:?}", brief(d.remove("b"))));
            // Another program has the file open, sharing everything.
            d.forget("a");
            let held = std::fs::File::open(dir.join("a"));
            say(
                "open elsewhere",
                format!("{:?}", held.as_ref().map(|_| "yes")),
            );
            say(
                "over it, open",
                format!("{:?}", d.replace("a", b"4").map(|_| "done")),
            );
            drop(held);
            say(
                "over it, closed",
                format!("{:?}", d.replace("a", b"5").map(|_| "done")),
            );
            d.forget("a");
            say("read", format!("{:?}", d.read("a")));
            for what in ["make a folder", "it exists, create"] {
                let how = DirectoryOptions::default().with_trust(trust.clone());
                let made = Directory::open_with(dir.join("new"), how.with_create(true));
                say(what, format!("{:?}", made.map(|_| "done")));
            }
            let left = std::fs::read_dir(dir).map(|r| {
                let mut v: Vec<_> = r.map(|e| e.unwrap().file_name()).collect();
                v.sort();
                v
            });
            say("names", format!("{left:?}"));
        }
    };
}
uses!(with_before, before);
uses!(with_after, after);

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    if let ["as-plain-user", base, traverse] = a[..] {
        if traverse == "traverse" {
            // The folder above cannot be traversed: the way through it is
            // shut, though the file at its end is this user's.
            let through = std::fs::read(Path::new(base).join("shut").join("open").join("f"));
            println!("  a read through a folder without traverse: {through:?}");
            assert_eq!(
                through.unwrap_err().raw_os_error(),
                Some(5),
                "still skipped"
            );
        }
        let base = Path::new(base);
        // The token really is weaker: a folder for administrators only.
        let refused = std::fs::write(base.join("admins").join("x"), b"x");
        println!("  a write into the administrators' folder: {refused:?}");
        let code = refused.unwrap_err().raw_os_error();
        assert_eq!(code, Some(5), "the token is not weaker: nothing is shown");
        with_before(&base.join("before"));
        with_after(&base.join("after"));
        return;
    }
    let (label, base, rights, traverse) = match a[..] {
        [l, b, r] => (l, b, r, "-"),
        [l, b, r, "traverse"] => (l, b, r, "traverse"),
        _ => panic!("see the head of main.rs"),
    };
    println!("== {label}: folder {rights}, files (M), {traverse}");
    let user = std::env::var("USERNAME").unwrap();
    std::fs::create_dir_all(base).unwrap();
    icacls(&[base, "/grant", &format!("{user}:(OI)(CI)RX")]);
    for n in ["before", "after", "admins"] {
        let d = Path::new(base).join(n);
        std::fs::create_dir(&d).unwrap();
        let d = d.to_str().unwrap();
        if n == "admins" {
            icacls(&[d, "/inheritance:r", "/grant:r", "Administrators:(OI)(CI)F"]);
        } else {
            icacls(&[
                d,
                "/inheritance:r",
                "/grant:r",
                &format!("{user}:{rights}"),
                "/grant",
                &format!("{user}:(OI)(IO)M"),
            ]);
        }
    }
    // For the control of `traverse`.
    let shut = Path::new(base).join("shut");
    std::fs::create_dir_all(shut.join("open")).unwrap();
    std::fs::write(shut.join("open").join("f"), b"f").unwrap();
    icacls(&[
        shut.join("open").to_str().unwrap(),
        "/inheritance:r",
        "/grant:r",
        &format!("{user}:(OI)(CI)F"),
        "/T",
    ]);
    icacls(&[
        shut.to_str().unwrap(),
        "/inheritance:r",
        "/grant:r",
        &format!("{user}:(RD,RA,RC,S)"),
    ]);
    let me = std::env::current_exe().unwrap();
    let there = Path::new(base).join("limited.exe");
    std::fs::copy(me, &there).unwrap();
    icacls(&[there.to_str().unwrap(), "/grant", &format!("{user}:RX")]);
    let code = as_plain_user(
        &format!("\"{}\" as-plain-user {base} {traverse}", there.display()),
        traverse == "traverse",
    );
    println!("  ended with {code:#x}");
    assert_eq!(code, 0);
}
