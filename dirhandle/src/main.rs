//! `dirhandle fault <label> <folder 1> <folder 2> <junction|subst>`: a
//! `Directory` of store-io 0.9.0 is open on a path that is then redirected
//! from folder 1 to folder 2.
//!
//! `dirhandle calls <label> <folder> [traverse]`: which calls take a folder's
//! handle and a bare name, with which access on the handle; with `traverse`,
//! without the privilege that skips traverse checks.
//!
//! `dirhandle names <label> <folder>`: names at the edge, given to Win32, to
//! `NtCreateFile` through the folder's handle, and to store-io.
//!
//! It redirects drives and folders, so it refuses to run outside CI.

#[cfg(windows)]
mod calls;
#[cfg(windows)]
mod fault;
#[cfg(windows)]
mod names;
#[cfg(windows)]
mod nt;

fn main() {
    assert!(
        std::env::var_os("GITHUB_ACTIONS").is_some(),
        "runs on a CI machine only"
    );
    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        match a.as_slice() {
            ["fault", label, one, two, how] => {
                fault::run(label, one.as_ref(), two.as_ref(), how);
            }
            ["calls", label, dir] => calls::run(label, dir.as_ref()),
            ["calls", label, dir, "traverse"] => {
                nt::check_traverse();
                calls::run(&format!("{label}, traverse checked"), dir.as_ref());
            }
            ["names", label, dir] => names::run(label, dir.as_ref()),
            _ => panic!("see the head of main.rs"),
        }
    }
}
