//! `limited <label> <base> <folder's rights as icacls takes them> [traverse]`:
//! makes two folders in `base` with these rights for this user and nobody
//! else, then runs itself with a token that has no administrator's rights and
//! uses each folder with store-io, 0.9.0 and this tree. With `traverse`, also
//! without the privilege that skips traverse checks.

#[cfg(windows)]
mod win;

fn main() {
    assert!(
        std::env::var_os("GITHUB_ACTIONS").is_some(),
        "runs on a CI machine only"
    );
    #[cfg(windows)]
    win::main();
}
