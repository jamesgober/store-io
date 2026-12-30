# Files written by released versions

Each folder holds files that the version it is named after wrote, kept byte for byte. `tests/released.rs` opens, reads, writes to, copies and imports them with the present code. They are never made again: a change that no longer reads one of them breaks somebody's store.

| Folder | Why this version |
|---|---|
| `0.4.1` | The last that wrote container format 1 |
| `0.5.0` | The first that wrote container format 2 |
| `0.6.8` | Shadow regions, the source stamp of a copy |
| `0.7.1` | The export record |
| `0.9.1` | The marks of a region that may be older than its last generation |

A release that writes something new gets a folder of its own, made by that release.

## How they were made

By `make.rs`, on Linux (ext4), each built against the source of its tag:

1. `git archive v0.9.1` into a folder `src`. The archive leaves out `tests/`, so make an empty `src/tests/conformance.rs` where the manifest names one.
2. Beside it a package with `make.rs` as its `src/main.rs`, the dependency `store-io = { path = "../src" }`, and the features `f2`, `shadow`, `export` and `older` declared empty.
3. `cargo run --features <those the version can write> -- <an empty folder>`: none for 0.4.1; `f2` for 0.5.0; and `shadow` from 0.6.8, and `export` from 0.7.1, and `older` from 0.9.1.

The program ends by aborting itself: that leaves `cut` as a process that died leaves its store. The empty `store.sio.copy-lock` files were left out.
