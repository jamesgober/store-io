# store-io-posix

The Linux and macOS backends of [store-io](https://github.com/jamesgober/store-io).

Linux: io_uring
through store-io's own binding (every read and write non-blocking, nothing
ever on the kernel's io-wq workers) or synchronous system calls, chosen at
run time; `O_DIRECT` files opened relative to a confined directory descriptor, OFD
ownership locks on the I/O descriptor, `fallocate` provisioning, FIEMAP and
`cachestat` range checks, `pwritev2(RWF_DSYNC)` durable writes, and an
unprivileged evidence probe over statfs, statx, `/proc/self/mountinfo`, inode
flags, the sysfs block tree, NVMe Identify and the DMI tables. It fills in
evidence; it never decides a durability class.

macOS: synchronous system calls, those of a parallel queue on a thread pool;
`F_NOCACHE` files, `F_FULLFSYNC` for every flush, OFD or `flock` ownership locks,
`F_PREALLOCATE` and `F_PUNCHHOLE`, and a probe over statfs, DiskArbitration and
IOKit. It is built and tested on CI's machines only so far.

On other operating systems the crate is empty.

Most users want the [`store-io`](https://crates.io/crates/store-io) crate instead.

Licensed under Apache-2.0 or MIT, at your option.
