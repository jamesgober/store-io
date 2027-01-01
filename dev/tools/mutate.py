#!/usr/bin/env python3
"""Mutation check for store-io's durability call sites (Directives section 4.7, D-086).

Each entry is (file, pattern, replacement[, packages[, env]]): a plausible bug at a
flush, barrier, poison, directory-sync, generation-bump, accounting or
buffer-ownership site. For each one the pattern is replaced (it must occur
exactly once), the tests of `packages` run (default: the engine and the
simulator) with `env` added to the environment, and the source is restored.
A mutation the tests do not kill is a
survivor, and one that does not compile is invalid; either fails the run.
Entries that can only run on one system are skipped elsewhere and reported
as skipped: the macOS backend's (`crates/store-io-posix/src/mac/`), the
Windows backend's (`crates/store-io-win/`), and the Linux backend's (its
packages Linux-only). The 512-bit CRC-32C path's (`CRC_WIDE`) run only
where the format crate builds that path and the CPU has AVX-512 and
VPCLMULQDQ, and are reported skipped elsewhere.

Usage: python3 dev/tools/mutate.py [index ...]
       python3 dev/tools/mutate.py --shard K/N   (entries whose index is K mod N)
       python3 dev/tools/mutate.py --check   (every pattern occurs exactly once; nothing built)
       python3 dev/tools/mutate.py --only-platform   (only the entries that run only on this system)
"""
import os
import re
import subprocess
import time
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
TIMEOUT = int(os.environ.get("MUTATE_TIMEOUT", "600"))
# Output read as UTF-8 on every system, whatever its bytes (Windows would
# otherwise decode it as cp1252 and lose the whole output at a stray byte).
UTF8 = {"encoding": "utf-8", "errors": "replace"}

ENGINE = ["-p", "store-io-engine", "-p", "store-io-sim"]
# The Linux backend's own tests (its submit pool included); Linux only.
POSIX = ["-p", "store-io-posix"]
# (It holds the macOS backend too: `platform_of` tags that by its files
# first.)
LINUX_ONLY = {"store-io-posix"}
# The observer's own tests (feature `observe`).
OBSERVE = ["-p", "store-io-core", "--features", "store-io-core/observe"]
SUB = "crates/store-io-engine/src/submitter/mod.rs"
# The buffer crate's loom models, bounded as the CI loom job runs them
# (loom's bounded and unbounded searches each find bugs the other misses),
# in a target directory of their own so the normal build stays cached.
LOOM_BUF = ["-p", "store-io-buf", "--lib", "--release", "loom"]
# The engine's loom models (domain, frontier, gate), bounded the same way.
LOOM_ENGINE = ["-p", "store-io-engine", "--lib", "--release", "loom"]
# The domain's wake tests: a mutant that strands a barrier fails there within
# their 10 s waits, where suites that join stuck threads would hang to the
# timeout.
DOMAIN = ["-p", "store-io-engine", "--lib", "domain::wake_tests"]
# Every domain test, for a mutant only the full-flush tests see.
DOMAIN_ALL = ["-p", "store-io-engine", "--lib", "domain::"]
# The format-2 settling and free-space tests.
FOOTPRINT = ["-p", "store-io-engine", "--lib", "footprint::"]
LOOM = {"RUSTFLAGS": "--cfg loom", "LOOM_MAX_PREEMPTIONS": "3",
        "CARGO_TARGET_DIR": os.path.join(ROOT, "target", "loom")}
STACK = "crates/store-io-buf/src/stack.rs"
# The format crate's own tests (slot, pair and payload codecs).
FORMAT = ["-p", "store-io-format"]
# The 512-bit CRC-32C path's tests (D-192): its entries run only where the
# path is built and the CPU has AVX-512 and VPCLMULQDQ (`platform_of`:
# "wide"), and are reported skipped elsewhere.
CRC_WIDE = ["-p", "store-io-format", "--lib", "crc32c::wide_tests"]
CRC_SRC = "crates/store-io-format/src/crc32c.rs"
# The I/O arenas' huge-page mapping and the pools' advice (D-193): their
# entries run only on a Linux host that takes huge pages (`platform_of`:
# "huge", `huge_host`), and the alignment's and head trim's only where the
# kernel does not place large mappings on 2 MiB itself ("huge-unplaced":
# there they are equivalent); reported skipped elsewhere.
ARENA_HUGE = ["-p", "store-io-buf", "--lib", "arena::huge_tests"]
ARENA_ALIGN = ["-p", "store-io-buf", "--lib", "arena::huge_tests::test_an_arena_is_aligned"]
ARENA_RELEASE = ["-p", "store-io-buf", "--lib", "arena::huge_tests::test_large_arenas_release"]
ARENA_SRC = "crates/store-io-buf/src/arena.rs"
POOL_HUGE = ["-p", "store-io-buf", "--lib", "pool::tests::test_only_a_pool_s_bulk_classes_are_advised_huge"]
POOL_SRC = "crates/store-io-buf/src/pool.rs"
SLOT = "crates/store-io-format/src/slot.rs"
META2 = "crates/store-io-format/src/meta2.rs"
JUDGE = "crates/store-io-format/src/judge.rs"
# Format 2 in the engine: its own tests (the format-1 suites never reach it).
F2 = ["-p", "store-io-engine", "--test", "format2", "--test", "format2_create"]
# The harness's G19 unit tests (a standalone workspace: its own manifest).
HARNESS_G19 = ["--manifest-path", "harness/Cargo.toml", "--bin", "store-io-harness", "gates_g19::"]
# And those of G13b.
HARNESS_G13B = ["--manifest-path", "harness/Cargo.toml", "--bin", "store-io-harness", "gates_g13b::"]
# The format-2 open's region checks, on crafted media.
F2R = ["-p", "store-io-engine", "--test", "format2_regions", "--test", "format2"]
# Format-2 provisioning, audited on the raw media.
F2P = ["-p", "store-io-engine", "--test", "format2_provision", "--test", "format2"]
# Format-2 release, audited on the raw media.
F2X = ["-p", "store-io-engine", "--test", "format2_release"]
# Format-2 recycle and slot commit.
F2C = ["-p", "store-io-engine", "--test", "format2_recycle"]
# The format-2 open's batched region header reads.
F2O = ["-p", "store-io-engine", "--test", "format2_open"]
# The engine's lifecycle unit tests (release, its extents).
ENGINE_LIB_LIFECYCLE = ["-p", "store-io-engine", "--lib", "lifecycle::"]
# The Submitter's tests.
SUBMITTER_TEST = ["-p", "store-io-engine", "--test", "submitter"]
SCAN_TEST = ["-p", "store-io-engine", "--test", "scan"]
SCAN_SRC = "crates/store-io-engine/src/scan.rs"
# Format-2 regions of several extents.
F2E = ["-p", "store-io-engine", "--test", "format2_extents"]
# Format-2 growth within capacity.
F2G = ["-p", "store-io-engine", "--test", "format2_grow"]
# Format-2 growth beyond capacity.
F2B = ["-p", "store-io-engine", "--test", "format2_grow_beyond"]
# Format-2 region options (capped regions).
F2OPT = ["-p", "store-io-engine", "--test", "format2_options"]
# Format-2 provisioning and growth beside each other.
F2CC = ["-p", "store-io-engine", "--test", "format2_concurrent"]
# The append frontier's unit tests.
FRONTIER = ["-p", "store-io-engine", "--lib", "frontier::"]
# The region map's unit tests; the format crate's footprint tests.
REGIONMAP = ["-p", "store-io-engine", "--lib", "regionmap::"]
V2_LIB = ["-p", "store-io-engine", "--lib", "v2::"]
DIR_T = ["-p", "store-io-engine", "--test", "directory"]
SLOT_DAMAGE_T = ["-p", "store-io-engine", "--test", "format2_slot_damage"]
FOOTPRINT_FMT = ["-p", "store-io-format", "--test", "footprint"]
V2 = "crates/store-io-engine/src/v2.rs"
# copy_store.
COPY_SRC = "crates/store-io-engine/src/copy.rs"
# The target directory of a copy or an import (factored out of copy.rs, V6c2b).
TARGET_SRC = "crates/store-io-engine/src/target.rs"
CORE_LIB7 = ["-p", "store-io-core", "--lib"]
OPTIONS_T = ["-p", "store-io-engine", "--test", "store_options"]
DIR_ENGINE_T = ["-p", "store-io-engine", "--test", "directory", "--test", "directory_integrity",
                "--test", "directory_batch"]
SWAP_SRC = "crates/store-io-engine/src/swap.rs"
COMBINE_SRC = "crates/store-io-engine/src/combine.rs"
COMBINET = ["-p", "store-io-engine", "--test", "combine"]
COMBINE_LIB = ["-p", "store-io-engine", "--lib", "combine::"]
SWAPT = ["-p", "store-io-engine", "--test", "swap"]
CHECK_SRC = "crates/store-io-engine/src/check.rs"
CHECKT = ["-p", "store-io-engine", "--test", "check"]
RECOVERT = ["-p", "store-io-engine", "--test", "recover"]
CHECK_LIB = ["-p", "store-io-engine", "--lib", "check::"]
COPYT = ["-p", "store-io-engine", "--test", "copy"]
STAMPT = ["-p", "store-io-engine", "--test", "copy_stamp"]
CLOSE_T = ["-p", "store-io-engine", "--lib", "close_clean"]
# A shadow region's live state (V10b1) and the reads that keep both slots.
SHADOW_STATE = "crates/store-io-engine/src/shadow_state.rs"
SHADOW_STATE_T = ["-p", "store-io-engine", "--lib", "shadow_state::"]
# The open of shadow regions (V10b2).
SHADOW_OPEN = "crates/store-io-engine/src/shadow_open.rs"
SHADOW_OPEN_T = ["-p", "store-io-engine", "--lib", "shadow_open::"]
OPEN2 = "crates/store-io-engine/src/open2.rs"
F2SH = ["-p", "store-io-engine", "--test", "format2_shadow_open"]
# The read side of shadow regions (V10b3).
SHADOW_REGION = "crates/store-io-engine/src/shadow_region.rs"
F2SR = ["-p", "store-io-engine", "--test", "format2_shadow_read"]
# Provisioning shadow regions (V10c1).
PROV2 = "crates/store-io-engine/src/provision2.rs"
ENGINE_OPTIONS = "crates/store-io-engine/src/options.rs"
F2SP = ["-p", "store-io-engine", "--test", "format2_shadow_provision"]
# Shadow transactions and their commit (V10c2).
SHADOW_TXN = "crates/store-io-engine/src/shadow_txn.rs"
SHADOW_MAP = "crates/store-io-engine/src/shadow_map.rs"
SHADOW_MAP_T = ["-p", "store-io-engine", "--lib", "shadow_map::"]
F2SC = ["-p", "store-io-engine", "--test", "format2_shadow_commit"]
SHADOW_ACCEPT = "crates/store-io-engine/src/shadow_accept.rs"
F2SA = ["-p", "store-io-engine", "--test", "format2_shadow_accept"]
# Shadow regions copied (V10d).
F2SCP = ["-p", "store-io-engine", "--test", "format2_shadow_copy"]
LIFECYCLE2_SRC = "crates/store-io-engine/src/lifecycle2.rs"
STORE_SRC = "crates/store-io-engine/src/store.rs"
FORMAT_SHADOW = "crates/store-io-format/src/shadow.rs"
# The writer simulated against the format's rules (the shared oracle,
# V10c4), and the engine driven against it.
FORMAT_SHADOW_SIM_T = ["-p", "store-io-format", "--lib", "shadow::tests::test_judge_against_a_simulated_writer"]
SHADOW_MODEL_T = ["-p", "store-io-engine", "--test", "shadow_model"]
# The format's shadow unit tests: exact verdicts and stamps, where the
# oracle checks only safety (a weaker loss or a higher stamp is safe).
FORMAT_SHADOW_T = ["-p", "store-io-format", "--lib", "shadow::tests"]
ENGINE_SLOTS = "crates/store-io-engine/src/slots.rs"
ENGINE_SLOTS_T = ["-p", "store-io-engine", "--lib", "slots::"]
STORE_LIB_T = ["-p", "store-io-engine", "--lib", "store::tests"]
# Format 1 read-only.
F1T = ["-p", "store-io-engine", "--test", "format1"]
# Repairs (v0.5 E6).
REPAIR_SRC = "crates/store-io-engine/src/repair.rs"
INLINE = ["-p", "store-io-engine", "--test", "inline"]
COPYS = ["-p", "store-io-engine", "--test", "copy_stale"]
EXEC_SRC = "crates/store-io-engine/src/exec.rs"
F2REP = ["-p", "store-io-engine", "--test", "format2_repair"]
CREATE = "crates/store-io-engine/src/create.rs"
# Many-file directory mode (V11): batches and the read cache.
DIR_SRC = "crates/store-io-engine/src/directory.rs"
DIRMODE = "crates/store-io-engine/src/dirmode.rs"
DIRB = ["-p", "store-io-engine", "--test", "directory_batch"]
# V12's placement tests: the buffer crate's (any system; Windows and Linux
# ones run only there, by name) and the engine's.
BUF_PLACE = ["-p", "store-io-buf", "--lib", "pool::placement_tests::"]
BUF_PLACE_WIN = ["-p", "store-io-buf", "--lib", "pool::placement_tests::test_windows"]
BUF_PLACE_LINUX = ["-p", "store-io-buf", "--lib", "pool::placement_tests::test_linux"]
NUMA_T = ["-p", "store-io-engine", "--test", "numa"]
DIRMODE_T = ["-p", "store-io-engine", "--lib", "dirmode::"]
# Crash enumeration (v0.5 E7).
SIMW = "crates/store-io-sim/src/world.rs"
SIMP = "crates/store-io-sim/src/platform.rs"
MODEL = ["-p", "store-io-sim", "--test", "model"]
DAMAGE = ["-p", "store-io-engine", "--test", "format2_damage"]
V2_SRC = "crates/store-io-engine/src/v2.rs"
CRASH_OPEN = ["-p", "store-io-engine", "--test", "format2_crash_open"]

# The macOS backend's files and its own tests (run on macOS only).
MAC_LOCK = "crates/store-io-posix/src/mac/lock.rs"
MAC_ALLOC = "crates/store-io-posix/src/mac/alloc.rs"
MAC_DIR = "crates/store-io-posix/src/mac/dir.rs"
MAC_PROBE = "crates/store-io-posix/src/mac/probe.rs"
MAC_LIB = ["-p", "store-io-posix", "--lib"]
# The Windows backend's own tests (run on Windows only).
WIN_LIB = ["-p", "store-io-win", "--lib"]
# The class rules' own tests, and the Linux probe's (Linux only).
DECIDE = ["-p", "store-io-core", "--lib", "decide::"]
SYNCED_T = ["-p", "store-io-engine", "--test", "synced"]
HEALTH_E = ["-p", "store-io-engine", "--test", "health"]
WAKES = ["-p", "store-io-engine", "--test", "submitter", "test_a_failure_anywhere"]
LINUX_PROBE = ["-p", "store-io-posix", "--lib", "probe::"]
BLOCK = "crates/store-io-posix/src/probe/block.rs"
WIN_STORAGE = "crates/store-io-win/src/probe/storage.rs"
WIN_NVME = "crates/store-io-win/src/probe/nvme.rs"

class Joint(tuple):
    """Several mutations made together: one property held by guards in
    layers, each the others' backstop, so removing one alone changes
    nothing; every layer is removed at once. `Joint(parts, tests)`, parts a
    list of (file, pattern, replacement), each pattern found once in its
    file and applied in order."""

    def __new__(cls, parts, tests):
        f, a, b = parts[0]
        return super().__new__(cls, (f, a, b, tests))

    def __init__(self, parts, tests):
        super().__init__()
        self.parts = list(parts)


def parts_of(entry):
    """An entry's mutations: (file, pattern, replacement) each."""
    return getattr(entry, "parts", None) or [tuple(entry[:3])]


# v0.5 audit entries' test sets.
M2_SRC = "crates/store-io-format/src/meta2.rs"
SLOT_SRC = "crates/store-io-format/src/slot.rs"
AUD_CODEC = ["-p", "store-io-format"]
AUD_RO = ["-p", "store-io-engine", "--test", "format2_regions", "--test", "format2_repair"]
AUD_OPEN = ["-p", "store-io-engine", "--test", "format2_regions", "--test", "format2_open",
            "--test", "format2_repair", "--test", "format2_damage", "--test", "format2_release",
            "--test", "format2_grow_beyond"]
AUD_STALE = ["-p", "store-io-engine", "--test", "format2_repair", "--test", "format2_grow",
             "--test", "format2_grow_beyond", "--test", "format2_release", "--test", "format2_recycle",
             "--test", "format2_provision", "--test", "format2_crash_open"]
AUD_SEQ = ["-p", "store-io-engine", "--test", "format2", "--test", "format2_create",
           "--test", "format2_damage", "--test", "format2_crash_open"]
# The flush before provisioning's header is accounting (a power-safe device
# needs none): the header's own durable write flushes the fill before the
# page commit, so no crash state tells it apart.
AUD_FLUSHES = ["-p", "store-io-engine", "--test", "batch", "--test", "store"]
AUD_PROV = ["-p", "store-io-engine", "--test", "format2_provision", "--test", "format2_concurrent",
            "--test", "format2_grow", "--test", "format2_grow_beyond", "--test", "format2_release",
            "--test", "format2_recycle"]

P4B = ["-p", "store-io-engine", "--test", "inline", "--test", "format2_extents",
       "--test", "store", "--test", "durable"]
INLINE_ENV = {"STORE_IO_SIM_INLINE": "1"}
# PLANNING R5.2 and R5.7 (v0.6 V1): device distinctness, open's identity check.
IDENT = ["-p", "store-io-core", "--lib", "identity::"]
STORE_T = ["-p", "store-io-engine", "--test", "store"]
LINUX_ID = ["-p", "store-io-posix", "--lib", "probe::identity::"]
WIN_DISKS_T = ["-p", "store-io-win", "--lib", "probe::disks"]
WIN_ID = ["-p", "store-io-win", "--lib", "probe::identity_tests"]
BUF_LIB = ["-p", "store-io-buf", "--lib"]
POSIX_LINUX_T = ["-p", "store-io-posix", "--test", "linux"]
WIN_NTFS_T = ["-p", "store-io-win", "--test", "ntfs"]
WIN_REDIRECT_T = ["-p", "store-io-win", "--test", "redirect"]
ROOT_CONFORMANCE = ["-p", "store-io", "--features", "engine", "--test", "conformance"]
QOS_SRC = "crates/store-io-engine/src/qos.rs"
QOS_T = ["-p", "store-io-engine", "--lib", "qos::"]
QOS_STORE_T = ["-p", "store-io-engine", "--test", "qos"]
STREAM_SRC = "crates/store-io-engine/src/stream.rs"
STREAM_T = ["-p", "store-io-engine", "--test", "stream"]
STREAM_RACE_T = ["-p", "store-io-engine", "--test", "stream_race"]
PACE_T = ["-p", "store-io-engine", "--lib", "pace::"]
# The stream's own unit tests (a stream as one part of a call, V6).
STREAM_UNIT_T = ["-p", "store-io-engine", "--lib", "stream::"]
# A copy's (and an export's) plan: its region identity and lock order (V6b).
PLAN_T = ["-p", "store-io-engine", "--lib", "copy::plan_tests"]
# The export record's codec (V6b).
EXPORTINFO = "crates/store-io-format/src/exportinfo.rs"
EXPORTINFO_T = ["-p", "store-io-format", "--lib", "exportinfo"]
STAMP = "crates/store-io-format/src/stamp.rs"
STAMP_T = ["-p", "store-io-format", "--lib", "stamp::"]
# The files released versions wrote (tests/data/released): what changes the
# reader and the writer alike, so that no round trip can see it.
NO_ROOM_T = ["-p", "store-io-engine", "--test", "no_room"]
RELEASED_T = ["-p", "store-io", "--test", "released"]
# The platform conformance suite on the simulator, and on this system (V6c0).
CONF_SIM_T = ["-p", "store-io-conformance"]
CONF_NATIVE_T = ["-p", "store-io", "--features", "engine", "--test", "conformance"]
SIM_MODEL_T = ["-p", "store-io-sim", "--test", "model"]
SIM_SHARE_T = ["-p", "store-io-sim", "--test", "share"]
ERRNO_T = ["-p", "store-io-core", "--lib", "errno::"]
# The core table of errno codes for Linux compiles only there: tagged
# Linux by naming the POSIX package (its lib holds no errno:: tests).
ERRNO_LINUX_T = ["-p", "store-io-core", "-p", "store-io-posix", "--lib", "errno::"]
# The Linux space module's own tests (Linux only: it names the POSIX
# package).
ALLOC_LINUX_T = ["-p", "store-io-posix", "--lib", "alloc::"]
# The open's own tests (its sharing check), and the store-level ones.
OPEN_LIB_T = ["-p", "store-io-engine", "--lib", "open::"]
SHARED_T = ["-p", "store-io-engine", "--test", "shared"]
UNSHARE_RACE_T = ["-p", "store-io-engine", "--test", "unshare_race"]
COPY_SHARED_T = ["-p", "store-io-engine", "--test", "copy_shared"]
COPY_SHARED_RACE_T = ["-p", "store-io-engine", "--test", "copy_shared_race"]
COPY_LIB_T = ["-p", "store-io-engine", "--lib", "copy::"]
EXPORT_SRC = "crates/store-io-engine/src/export.rs"
EXPORT_T = ["-p", "store-io-engine", "--test", "export"]
FILE_SINK_SRC = "crates/store-io-engine/src/file_sink.rs"
FILE_SINK_T = ["-p", "store-io-engine", "--test", "file_sink"]
FILE_SINK_LIB = ["-p", "store-io-engine", "--lib", "file_sink::"]
# V6c2b: FileSource, import, the target directory, the byte encodings.
FILE_SOURCE_SRC = "crates/store-io-engine/src/file_source.rs"
IMPORT_SRC = "crates/store-io-engine/src/import.rs"
PROVISION_SRC = "crates/store-io-engine/src/provision.rs"
IMPORT_T = ["-p", "store-io-engine", "--test", "import"]
CALL_SRC = "crates/store-io-engine/src/call.rs"
TUNE_SRC = "crates/store-io-engine/src/tune.rs"
TUNE_T = ["-p", "store-io-engine", "--lib", "tune::"]
COPY_FEED_T = ["-p", "store-io-engine", "--test", "copy_feed"]
COPY_UNIT_T = ["-p", "store-io-engine", "--lib", "copy::tests"]
PUMP_POISON_T = ["-p", "store-io-engine", "--test", "pump_poison"]
WIN_SMBIOS = ["-p", "store-io-win", "--lib", "probe::storage::tests::test_smbios_says_physical"]
WIN_SYS = ["-p", "store-io-win", "--lib", "sys::tests::test_a_file_id_of_zero_or_minus_one_identifies_nothing"]
MAC_ID = ["-p", "store-io-posix", "--lib", "probe::tests::test_only_one_physical_store"]
# V2's dependent writes (group AFTER): the checks, the receipt's append bit,
# the resume base; the race's order of lane, passes, reservation and issue.
AFTER_SRC = "crates/store-io-engine/src/after.rs"
IO_SRC = "crates/store-io-engine/src/io.rs"
SUB_SRC = "crates/store-io-engine/src/submitter/mod.rs"
HEALTH_T = ["-p", "store-io-engine", "--lib", "--test", "health"]
WIN_PORT_T = ["-p", "store-io-win", "--lib", "sys::tests::test_a_running_thread_holds_no_packet_back"]
WIN_QUEUE_T = ["-p", "store-io-win", "--lib", "queue::"]
WIN_HEALTH_T = ["-p", "store-io-win", "--lib", "probe::health"]
MULTI_T = ["-p", "store-io-engine", "--test", "multi"]
MULTI_CRASH = ["-p", "store-io-engine", "--test", "multi_crash"]
MULTI_SRC = "crates/store-io-engine/src/multi.rs"
DOMAIN_SRC = "crates/store-io-engine/src/domain/mod.rs"
POISON_T = ["-p", "store-io-engine", "--lib", "domain::tests::test_every_poisoning"]
AFTER_RACE = ["-p", "store-io-engine", "--test", "after_race"]
EXTENTS_T = ["-p", "store-io-engine", "--test", "format2_extents"]
DEPS_OBS = ["-p", "store-io-engine", "--features", "observe", "--test", "observe"]
# V6d: StoreSink, and what it shares with import (restore.rs, the pushed fill).
STORE_SINK_SRC = "crates/store-io-engine/src/store_sink.rs"
RESTORE_SRC = "crates/store-io-engine/src/restore.rs"
STORE_SINK_T = ["-p", "store-io-engine", "--test", "store_sink"]
STORE_SINK_LIB = ["-p", "store-io-engine", "--lib", "store_sink::"]
RESTORE_T = ["-p", "store-io-engine", "--test", "import", "--test", "store_sink"]
COPY_SINK_T = ["-p", "store-io-engine", "--test", "copy", "--test", "store_sink"]
# The simulator's fork (a fixture built once, forked per case).
FORK_T = ["-p", "store-io-sim", "--test", "fork"]

M = [
 ("crates/store-io-engine/src/batch.rs", "                carried = l % block;", "                carried = l % block * 0;"),
 ("crates/store-io-engine/src/io.rs", "                self.offset += buf.len() as u64;", "                self.offset += buf.len() as u64 + 4096;"),
 ("crates/store-io-engine/src/io.rs", "        zero_tail(&mut dst[n..padded]);", "        let _ = &dst[n..padded];"),
 ("crates/store-io-engine/src/batch.rs", "            zero_tail(&mut last.as_mut_capacity()[l..padded]);", "            let _ = l;\n            zero_tail(&mut []);"),
 ("crates/store-io-engine/src/batch.rs", "            slot.fill(0);\n            fill(slot);", "            fill(slot);"),
 ("crates/store-io-engine/src/receipt.rs", "            t.need <= self.need\n", "            t.need <= self.need.saturating_add(1)\n"),
 ("crates/store-io-engine/src/receipt.rs", "        self.epoch == t.epoch\n            &&", "        "),
 ("crates/store-io-engine/src/io.rs", "            need: self.inner.domain.ticket(),", "            need: 0,"),
 ("crates/store-io-engine/src/batch.rs", "            .any(|w| w[0].0 + w[0].1.len() as u64 > w[1].0);", "            .any(|w| w[0].0 + w[0].1.len() as u64 > w[1].0 + 4096);"),
 ("crates/store-io-engine/src/exec.rs", "                (Ok(n), Some(buf)) if n == buf.len() => src.recycle(buf),\n                (result, _) => {", "                (Ok(_), Some(buf)) => src.recycle(buf),\n                (result, _) => {"),
 ("crates/store-io-engine/src/io.rs", '        if self.r.take().is_some() {\n            self.store\n                .inner\n                .domain\n                .poison(FirstCause::new(Some(Op::Write), None));', '        if self.r.take().is_some() && false {\n            self.store\n                .inner\n                .domain\n                .poison(FirstCause::new(Some(Op::Write), None));'),
 ("crates/store-io-engine/src/batch.rs", "                    self.truncate(at);\n", "                    if false { self.truncate(at); }\n"),
 ("crates/store-io-engine/src/scan.rs", "                if len <= sector {", "                if len <= sector || true {"),
 ("crates/store-io-engine/src/scan.rs", "            Some((_, e)) if *e == start => *e = end,", "            Some((_, e)) if *e == start && false => *e = end,"),
 ("crates/store-io-engine/src/scan.rs", "                if ring[idx].as_ref().is_none_or(|p| p.done.is_none()) {", "                if ring[idx].is_none() {"),
 ("crates/store-io-engine/src/scan.rs", "                                out.unreadable(start + n as u64, start + len as u64, &mut drain);", ""),
 ("crates/store-io-engine/src/scan.rs", "        if (self.visit)(ScanItem::Data { offset, bytes }, drain).is_break() {", "        if (self.visit)(ScanItem::Data { offset, bytes }, drain).is_break() && false {"),
 ("crates/store-io-engine/src/scan.rs", "                let half = (len / unit).div_ceil(2) * unit;", "                let half = len - unit;"),
 ("crates/store-io-engine/src/gate.rs", "            LIVE => Ok(()),\n            s => {\n                self.leave();", "            s if s == LIVE || s != LIVE => Ok(()),\n            s => {\n                self.leave();"),
 ("crates/store-io-engine/src/gate.rs", "        while self.active.fetch_add(0, Ordering::AcqRel) != 0 {", "        while self.active.fetch_add(0, Ordering::AcqRel) != 0 && false {"),
 ("crates/store-io-engine/src/lifecycle.rs", "            .retain(|x| x.id != r.id);", "            .retain(|_| true);"),
 ("crates/store-io-engine/src/lifecycle.rs", "        entry.state = RegionState::Released;", ""),
 ("crates/store-io-engine/src/provision.rs", "            .checked_add(reserved_after)", "            .checked_add(0 * reserved_after)"),
 ("crates/store-io-engine/src/space.rs", "        t.cap.is_none_or(|cap| {", "        true || t.cap.is_none_or(|cap| {"),
 ("crates/store-io-engine/src/provision.rs", "            r.consume(extent)?;", "            if false { r.consume(extent)?; }"),
 ("crates/store-io-engine/src/space.rs", "            a.add(e, block);", "            let _ = (e, block, &mut a);"),
 ("crates/store-io-engine/src/space.rs", "        lock_acct(&self.store.inner.acct).unreserve(self.tag, self.bytes);", ""),
 ("crates/store-io-engine/src/space.rs", "        let mut meta = lock_meta(&inner.meta);\n        let mut acct = lock_acct(&inner.acct);\n        if !acct.fits(tag, bytes) {", "        let mut acct = lock_acct(&inner.acct);\n        let mut meta = lock_meta(&inner.meta);\n        if !acct.fits(tag, bytes) {"),
 ("crates/store-io-engine/src/directory.rs", "        self.platform\n            .sync_dir(&self.dir)\n            .map_err(|raw| self.poison(Op::SyncDir, Some(raw)))?;\n        self.receipt_of_change()\n    }\n\n    /// Replaces many files", "        let _ = self.platform.sync_dir(&self.dir);\n        self.receipt_of_change()\n    }\n\n    /// Replaces many files"),
 ("crates/store-io-engine/src/directory.rs", "            .set_len(file, len)", "            .set_len(file, len.div_ceil(4096) * 4096)"),
 ("crates/store-io-engine/src/directory.rs", "            .map_err(|raw| self.poison(Op::FlushAll, Some(raw)))", "            .or(Ok(()))"),
 ('crates/store-io-engine/src/directory.rs', '        // A leftover under the temporary name never is.\n        let _absent_or_removed = self.platform.unlink(&self.dir, temp);', ''),
 ("crates/store-io-engine/src/provision.rs", "            .any(|e| e.state == RegionState::Ready && e.name == rname)", "            .any(|e| e.state == RegionState::Ready && e.name == rname && false)"),
 ("crates/store-io-engine/src/provision.rs", "        if meta.entries.len() + usize::from(reuse.is_none()) > inner.layout.table_capacity() {", "        if false {"),
 ("crates/store-io-engine/src/provision.rs", "            let z = zeros.saturating_sub(at).min(len) as usize;", "            let z = if at < zeros { len as usize } else { 0 };"),
 ('crates/store-io-engine/src/lifecycle.rs', 'release_range(&inner.file, at, len, how)', 'release_range(&inner.file, at - 2 * inner.layout.block(), len + 2 * inner.layout.block(), how)'),
 ("crates/store-io-engine/src/create.rs", "        if holds != Some(false) ||", "        if holds != Some(false) && false ||"),
 ("crates/store-io-engine/src/provision.rs", "                Err(Error::NoSpace { .. }) if align && from.is_some() => align = false,\n", "                Err(Error::NoSpace { .. }) if align && from.is_some() && false => align = false,\n"),
 # v0.3.1 (D-068..D-072)
 ("crates/store-io-engine/src/create.rs", "        if holds != Some(false) ||", "        if holds == Some(true) ||"),
 ("crates/store-io-engine/src/slots.rs", "            Some((i, _)) if i == w.index => w.payload,", "            Some((i, _)) if i == w.index && false => w.payload,"),
 ("crates/store-io-engine/src/store.rs", "    Ok(prev.after(written))", "    let _ = written;\n    Ok(prev.clone())"),
 ("crates/store-io-engine/src/io.rs", "                Some(mut lane) => flush_data(&mut lane, file),", "                Some(_lane) => flush_data(&mut self.inner.queues.get(0), file),"),
 (PROVISION_SRC, '                inner.domain.poison(FirstCause::new(Some(Op::Write), raw));\n                self.wake_frontiers();', '                let _ = inner;\n                self.wake_frontiers();'),
 ("crates/store-io-engine/src/region.rs", "        if self.store.inner.read_only || self.state.is_read_only() {\n            return Err(Error::NotWritten {\n                cause: NotWrittenCause::ReadOnly,", "        if self.state.is_read_only() {\n            return Err(Error::NotWritten {\n                cause: NotWrittenCause::ReadOnly,"),
 # D-090: unavailable regions are reported and never NotFound
 ("crates/store-io-engine/src/store.rs", ".find(|u| u.name == name.as_str() && u.kind == kind)", ".find(|u| u.name == name.as_str() && u.kind == kind && false)"),
 ("crates/store-io-engine/src/open.rs", "            io: platform.io_path(),\n            unavailable,\n            format:", "            io: platform.io_path(),\n            unavailable: {\n                drop(unavailable);\n                Vec::new()\n            },\n            format:"),
 # Read errors are classified and media errors name the exact range
 ('crates/store-io-engine/src/settle.rs', '        Err(raw) if is_media_error(raw) => {', '        Err(raw) if true || is_media_error(raw) => {'),
 ("crates/store-io-engine/src/io.rs", "self.first_unreadable(r, start, end).unwrap_or((start, end));", "self.first_unreadable(r, start, end).map(|_| (start, end)).unwrap_or((start, end));"),
 # Directory: refuse before any write without directory flushes; fail-stop on set_len
 ("crates/store-io-engine/src/directory.rs", "        let dir_flush = platform.sync_dir(&dir).err();", "        let dir_flush = None;"),
 ("crates/store-io-engine/src/directory.rs", "            .map_err(|raw| self.poison(Op::Allocate, Some(raw)))?;", "            .map_err(|raw| io(Op::Allocate, raw))?;"),
 # TYP-02: an already-durable receipt is counted
 ("crates/store-io-engine/src/region.rs", "            s.inner.domain.count_already_durable();", "            {}"),
 # D-092: a read-only open takes the shared lock on its read-only handle
 ("crates/store-io-engine/src/open.rs", "            platform.lock_shared(&file)", "            platform.lock_exclusive(&file)"),
 # Sector-exact bisection, and the pipelined read names the exact range
 ("crates/store-io-engine/src/io.rs", "        need.next_power_of_two().min(self.block())", "        need.min(0).max(self.block())"),
 ("crates/store-io-engine/src/io.rs", "                Some((start, end)) => ctx_range(r, start, end),", "                Some(_) => c,"),
 # Review fixes: growth never resurrects a truncated region; sector gate; slot read classification; bisect backstop
 # (grow_to's format-1 guard, a listed ContainerShort region, went in v0.5 E5:
 # format 1 opens read-only, and format 2's cut_short guard fires first.)
 ("crates/store-io-engine/src/io.rs", "        if ev.missing.contains(Missing::DioAlignment) || ev.fs.dio_offset_align == 0 {", "        if (ev.missing.contains(Missing::DioAlignment) || ev.fs.dio_offset_align == 0) && false {"),
 ("crates/store-io-engine/src/slots.rs", "    is_media_error(raw) || is_end_of_file(raw)\n", "    is_media_error(raw) || is_end_of_file(raw) || true\n"),
 ("crates/store-io-engine/src/scan.rs", "            Err(_) if len < self.block() => {", "            Err(_) if false => {"),
 # Second review: block-aligned halving; volume search keeps real errors; buffer released before the rescan
 ("crates/store-io-engine/src/scan.rs", "let unit = if len > block { block } else { sector };", "let unit = if len > block && false { block } else { sector };"),
 ("crates/store-io-engine/src/open.rs", "                Err(raw) if !crate::slots::unreadable(raw) => return Err(io(raw)),", "                Err(raw) if !crate::slots::unreadable(raw) && false => return Err(io(raw)),"),
 ("crates/store-io-engine/src/io.rs", ".unwrap_or((start, end));", "?;"),
 # Final review: the slot read classification (`landed`, shared by read_one and read_pairs); volume search reports media errors
 ("crates/store-io-engine/src/slots.rs", "        Err(raw) if !unreadable(raw) => Err(Error::Io {", "        Err(raw) if !unreadable(raw) && false => Err(Error::Io {"),
 ("crates/store-io-engine/src/open.rs", "                    media_error |= store_io_core::errno::is_media_error(raw);", "                    media_error |= store_io_core::errno::is_media_error(raw) && false;"),
 ("crates/store-io-engine/src/open.rs", "            if bytes.len() > store_io_format::meta::VOLUME_META_LEN {", "            if bytes.len() > store_io_format::meta::VOLUME_META_LEN && false {"),
 ("crates/store-io-engine/src/open.rs", "store_io_format::meta::MetaError::Field(\"features\") => newer,", "store_io_format::meta::MetaError::Field(\"features\") if false => newer,"),
 ("crates/store-io-engine/src/open.rs", "            media_error |= pair.media_error;", "            media_error |= pair.media_error && false;"),
 ("crates/store-io-engine/src/open.rs", "        Winner::Lost if p.media_error => Err(Error::Corruption {", "        Winner::Lost if p.media_error && false => Err(Error::Corruption {"),
 # D-095: a new operation is first seen anew (lane marks: A1 C6, below)
 ("crates/store-io-engine/src/stats/mod.rs", "            if mark % 2 == 0 || entry.0 != mark {", "            if mark % 2 == 0 {"),
 # D-096: a pooled queue's drop waits for its jobs; its depth bounds the pool
 ("crates/store-io-posix/src/queue.rs", "                p.inbox.settle(p.in_flight);", "                if false { p.inbox.settle(p.in_flight); }", POSIX),
 ("crates/store-io-posix/src/queue.rs", "        if self.in_flight() >= self.depth {", "        if self.ready.len() >= self.depth {", POSIX),
 # Starting the pool leaves the caller's signal mask as it was, and the
 # workers open the signals the kernel forces on a faulting thread
 ("crates/store-io-posix/src/posix.rs", "        if let Some(old) = &self.old {", "        if let Some(old) = &self.old.filter(|_| false) {", POSIX),
 ("crates/store-io-posix/src/posix.rs", "    for sig in FAULT_SIGNALS {\n        // SAFETY: sigaddset", "    for sig in FAULT_SIGNALS.iter().copied().filter(|_| false) {\n        // SAFETY: sigaddset", POSIX),
 ("crates/store-io-posix/src/posix.rs", "        if unsafe { libc::sigfillset(set.as_mut_ptr()) } != 0 {", "        if unsafe { libc::sigfillset(set.as_mut_ptr()) } != 0 || true {", POSIX),
 # D-096: each parallel lane owns its own busy mark
 ("crates/store-io-engine/src/exec.rs", ".zip(&self.marks[n..2 * n])", ".zip(&self.marks[0..n])"),
 # D-097: every lane holder starts on an empty queue; an abandoned operation is never success nor a media verdict
 ("crates/store-io-engine/src/exec.rs", "    if let Err(raw) = clear_stale(slot) {", "    if let Err(raw) = Ok::<(), OsError>(()) {"),
 ("crates/store-io-engine/src/io.rs", "        clear_stale(&mut lane).map_err(|raw| Error::Io {", "        { let _never = clear_stale::<P::Queue>; let _keep = &mut lane; Ok::<(), OsError>(()) }.map_err(|raw| Error::Io {"),
 ("crates/store-io-engine/src/slots.rs", "        Ran::Abandoned(raw) => return Err(fail(raw)),", "        Ran::Abandoned(raw) => {\n            let _ = &fail;\n            (None, Err(raw))\n        }"),
 ("crates/store-io-engine/src/io.rs", "                Ran::Abandoned(raw) => {\n                    return Err(Error::Io {\n                        op: Op::Read,\n                        raw,\n                        ctx: c,\n                    });\n                }", "                Ran::Abandoned(raw) => (None, Err(raw)),"),
 ("crates/store-io-engine/src/open.rs", "                Ok(Ran::Abandoned(raw)) | Err((_, Some(raw))) => return Err(io(raw)),", "                Ok(Ran::Abandoned(raw)) => (None, Err(raw)),\n                Err((_, Some(raw))) => return Err(io(raw)),"),
 ("crates/store-io-engine/src/store.rs", "        Ok(Ran::Abandoned(raw)) => Err(Some(raw)),", "        Ok(Ran::Abandoned(_raw)) => Ok(()),"),
 ("crates/store-io-engine/src/slots.rs", "        Ran::Abandoned(raw) => Err(raw),", "        Ran::Abandoned(_raw) => Ok(at.size()),"),
 ("crates/store-io-engine/src/directory.rs", "                Ran::Abandoned(raw) => Err(raw),", "                Ran::Abandoned(_raw) => Ok(piece_len),"),
 ("crates/store-io-engine/src/directory.rs", "                Ran::Abandoned(raw) => return Err(io(Op::Read, raw)),", "                Ran::Abandoned(raw) => (None, Err(raw)),"),
 ("crates/store-io-engine/src/create.rs", "        else {\n            return None;\n        };", "        else {\n            return Some(false);\n        };"),
 (PROVISION_SRC, '            Ran::Abandoned(raw) => (Err(raw), true),', '            Ran::Abandoned(_raw) => (Ok(len as usize), false),'),
 (PROVISION_SRC, '            Err(raw) if !abandoned && store_io_core::errno::is_no_space(raw) => {', '            Err(raw) if (abandoned || !abandoned) && store_io_core::errno::is_no_space(raw) => {'),
 # D-098: the Submitter mints tickets and completes reservations only from full
 # completions, holds passes until processed, drains on drop, admits like the
 # blocking calls, and release never waits for it holding the metadata lock
 ('crates/store-io-engine/src/optable.rs', '    let full = matches!((result, buf), (Ok(n), Some(b)) if n == b.len());', '    let full = matches!((result, buf), (Ok(_), Some(_)));'),
 ('crates/store-io-engine/src/settle.rs', '            Some(f) if full => {', '            Some(f) if full || true => {'),
 ('crates/store-io-engine/src/settle.rs', '                f.complete(r);\n', '                let _ = (f, r);\n'),
 ('crates/store-io-engine/src/gate.rs', '        held.gate().admit()?;\n', '        held.gate().admit()?;\n        held.gate().leave();\n'),
 (SUB, '        while self.core.table.live > 0\n            && (self.core.queue.in_flight() > 0 || !self.core.table.parked.is_empty())\n        {', '        while self.core.table.live > 0\n            && (self.core.queue.in_flight() > 0 || !self.core.table.parked.is_empty())\n            && false\n        {'),
 (SUB, '            && (self.core.table.writes_live() || !self.core.table.consistent())\n        {', '            && (self.core.table.writes_live() || !self.core.table.consistent())\n            && false\n        {'),
 (SUB, '        if !Arc::ptr_eq(&store.inner, &self.store.inner) {', '        if !Arc::ptr_eq(&store.inner, &self.store.inner) && false {'),
 (SUB, '        if !self.store.inner.pool.owns(buf) {', '        if !self.store.inner.pool.owns(buf) && false {'),
 ('crates/store-io-engine/src/optable.rs', '        self.live + self.ready.len() >= self.rows.len()', '        self.live >= self.rows.len()'),
 (SUB, '        let pass = admit!(self.admit(region.store(), state, &buf), buf);\n        admit!(self.store.ready_for(state), buf);\n        let Some(f)', '        let pass = admit!(self.admit(region.store(), state, &buf), buf);\n        let Some(f)'),
 (SUB, '        if !state.footing.positioned() {', '        if false {'),
 (SUB, '        zero_tail(&mut buf.as_mut_capacity()[len..padded]);', '        let _ = (len, padded);\n        zero_tail(&mut []);'),
 (SUB, '        let end = admit!(region.check(&pos, buf.len()), buf);', '        let end = pos.offset + buf.len() as u64;'),
 (SUB, '        if pos.generation != state.generation {', '        if false {'),
 ('crates/store-io-engine/src/settle.rs', '        Err(raw) if is_media_error(raw) => {', '        Err(raw) if false && is_media_error(raw) => {'),
 ('crates/store-io-engine/src/settle.rs', '                Ok(store.ticket(state, r.start, r.end))', '                Ok(store.ticket(state, r.start, r.data_end))'),
 (SUB, '    _thread: PhantomData<*const ()>,', '    _thread: PhantomData<()>,'),
 ('crates/store-io-engine/src/optable.rs', '            let _shorter = b.set_len(*len);', '            let _shorter = (b, len);'),
 ('crates/store-io-engine/src/lifecycle.rs', '        self.retire(r, Retire::Release)?;\n        let mut meta = lock_meta(&inner.meta);', '        let mut meta = lock_meta(&inner.meta);\n        self.retire(r, Retire::Release)?;'),
 ('crates/store-io-engine/src/optable.rs', '            Some(&(_, seq)) if self.live > 0 => 2 * seq + 1,', '            Some(&(_, _seq)) if self.live > 0 => 2 * self.next_seq + 1,'),
 # D-099: a durable write's receipt only after a flush issued after its
 # completion succeeded; barriers check their tickets; drop waits for flushes
 ('crates/store-io-engine/src/optable.rs', '        if live.durable && flushes {', '        if live.durable && flushes && false {'),
 ('crates/store-io-engine/src/optable.rs', '                let need = w.ticket.need;', '                let need = 0 * w.ticket.need;'),
 ('crates/store-io-engine/src/flusher.rs', '            .barrier_to_classed_from(need, class, entry)\n            .map(|()| need);', '            .barrier_to_classed_from(need, class, entry)\n            .map(|()| need)\n            .or(Ok(need));'),
 ('crates/store-io-engine/src/flusher.rs', '        let need = guard.batch.iter().map(|r| r.need).max().unwrap_or(0);', '        let need = guard.batch.iter().map(|r| r.need).min().unwrap_or(0);'),
 ('crates/store-io-engine/src/submitter/durable.rs', '            Some((g, live, _)) if g != ticket.generation || !live => {', '            Some((g, live, _)) if (g != ticket.generation || !live) && false => {'),
 ('crates/store-io-engine/src/submitter/durable.rs', '        if ticket.epoch != inner.epoch || ticket.volume != inner.volume {', '        if (ticket.epoch != inner.epoch || ticket.volume != inner.volume) && false {'),
 (SUB, '        while self.core.table.asked > 0 {\n            self.inbox.wait(false);', '        while self.core.table.asked > 0 && false {\n            self.inbox.wait(false);'),
 ('crates/store-io-engine/src/domain/mod.rs', '        let done = self.done.load(Ordering::SeqCst) >= need;', '        let done = self.done.load(Ordering::SeqCst) >= need || true;'),
 ('crates/store-io-engine/src/optable.rs', '                    receipt.need = need;', '                    receipt.need = 0 * need;'),
 ('crates/store-io-engine/src/settle.rs', '                if through >= r.end {', '                if through >= r.end || true {'),
 ('crates/store-io-engine/src/submitter/durable.rs', '        if self.store.inner.read_only {\n            // Nothing to flush', '        if self.store.inner.read_only && false {\n            // Nothing to flush'),
 ('crates/store-io-engine/src/flusher.rs', '            IN_QUEUE => self.queue.wake(),', '            IN_QUEUE => {}'),
 ('crates/store-io-engine/src/flusher.rs', '        if self.count.load(Ordering::SeqCst) > 0 || self.woken.load(Ordering::SeqCst) {', '        if (self.count.load(Ordering::SeqCst) > 0 || self.woken.load(Ordering::SeqCst)) && false {'),
 (SUB, '            if self.inbox.take_woken() {\n                break;', '            if self.inbox.take_woken() && false {\n                break;'),
 # D-101: the blocking layers keep max_io pieces; a submitter's largest operation is max_write
 ('crates/store-io-engine/src/open.rs', '        let chunk = (ordinary / block * block).max(block);', '        let chunk = (pool.max_len() / block * block).max(block);'),
 (SUB, '        if len > self.max_buf() {', '        if len > self.max_buf() && false {'),
 ('crates/store-io-engine/src/io.rs', '            .take_within(len, self.ordinary())', '            .take_within(len, self.ordinary().max(usize::MAX))'),
 # D-102: a forced region's barriers flush, and only flush-backed receipts say data_synced
 ('crates/store-io-engine/src/io.rs', '        if !policy.flush && !r.forced() {', '        if !policy.flush && (!r.forced() || true) {'),
 ('crates/store-io-engine/src/optable.rs', '                (p, p.flush || forced)', '                (p, p.flush || (forced && false))'),
 ('crates/store-io-engine/src/submitter/durable.rs', '        let flush = policy.flush || forced;', '        let flush = policy.flush || (forced && false);'),
 ('crates/store-io-engine/src/region.rs', '    let synced = policy.flush || state.forced();', '    let synced = policy.flush;'),
 ('crates/store-io-engine/src/io.rs', '            synced: need != u64::MAX && need != 0,', '            synced: (need != u64::MAX && need != 0) || true,'),
 ('crates/store-io-engine/src/lifecycle.rs', '            force_sync: Arc::clone(&r.force_sync),', '            force_sync: Arc::new(std::sync::atomic::AtomicBool::new(false)),'),
 ('crates/store-io-engine/src/optable.rs', '                    receipt.synced = need != u64::MAX;', '                    receipt.synced = true;'),
 ('crates/store-io-engine/src/slot_handle.rs', '        let flushed = s.inner.policy.flush || self.state.forced();', '        let flushed = s.inner.policy.flush;'),
 ('crates/store-io-engine/src/region.rs', '        if by.synced {\n            f.publish_synced(snapshot);', '        if by.synced && false {\n            f.publish_synced(snapshot);'),
 ('crates/store-io-engine/src/submitter/durable.rs', '                .any(|r| r.forced());', '                .any(|r| r.forced() && false);'),
 ('crates/store-io-engine/src/settle.rs', '                synced: need != u64::MAX,', '                synced: need != u64::MAX || true,'),
 # D-103 3a: the io_uring ring: allowlist, full ring, deferred completions, ring sizes,
 # the owner thread, the registered descriptor only on owned rings
 ('crates/store-io-posix/src/uring/ring.rs', '        let can_release = restrict(&fd, &supported)?;', '        let can_release = true || restrict(&fd, &supported)?;', POSIX),
 ('crates/store-io-posix/src/uring/ring.rs', '        if self.space() == 0 {', '        if false {', POSIX),
 ('crates/store-io-posix/src/uring/ring.rs', '            if self.rings.sq_flags() & (SQ_TASKRUN | SQ_CQ_OVERFLOW) != 0 {', '            if self.rings.sq_flags() & (SQ_TASKRUN | SQ_CQ_OVERFLOW) != 0 && false {', POSIX),
 ('crates/store-io-posix/src/uring/sys.rs', '            return Err(einval());\n        }\n        if p.flags & setup::NO_SQARRAY == 0 {', '            let _ = pow2;\n        }\n        if p.flags & setup::NO_SQARRAY == 0 {', POSIX),
 ('crates/store-io-posix/src/uring/ring.rs', '            Some(id) if !is_this_thread(id) => Err(errno(libc::EXDEV)),', '            Some(id) if false && !is_this_thread(id) => Err(errno(libc::EXDEV)),', POSIX),
 ('crates/store-io-posix/src/uring/ring.rs', '        let registered = if flavour == Flavour::Owned && can_release {', '        let registered = if (flavour == Flavour::Owned || true) && can_release {', POSIX),
 # D-103 3b: the io_uring queue
 ('crates/store-io-posix/src/uring/queue.rs', '        if self.lost {\n            return Err(refuse(Some(buf), Some(libc::EBADR)));', '        if false {\n            return Err(refuse(Some(buf), Some(libc::EBADR)));', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '        if let Err(e) = self.ring.check_thread() {\n            return Err(Rejected {\n                buf: Some(buf),', '        if let Err(e) = self.ring.check_thread().or_else(|_| Ok::<(), OsError>(())) {\n            return Err(Rejected {\n                buf: Some(buf),', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '        if write.is_some() && !file.is_writable() {', '        if false && write.is_some() && !file.is_writable() {', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '        if self.in_flight() >= self.depth || self.ring.space() == 0 {', '        if self.ring.space() == 0 {', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '        r if r == -libc::EAGAIN || r == -libc::EOPNOTSUPP => 0,', '        r if r == -libc::EOPNOTSUPP => 0,', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '        r if r == -libc::EAGAIN || r == -libc::EOPNOTSUPP => 0,', '        r if r == -libc::EAGAIN => 0,', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '            op.buf.as_ptr().wrapping_add(done),', '            op.buf.as_ptr(),', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '    let dsync = if write == Some(true) {', '    let dsync = if write == Some(true) && false {', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '        self.dropping = true;\n        if self.armed {\n            sys::eventfd_signal(&self.wake);', '        self.dropping = true;\n        if false {\n            sys::eventfd_signal(&self.wake);', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '    if done >= len || (op.write.is_none() && res == 0) {', '    if done >= len || (op.write.is_none() && res == 0) || op.write.is_some() {', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '    let offset = op.offset + done as libc::off_t;', '    let offset = op.offset + 0 * done as libc::off_t;', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '                core::mem::forget(op.buf);\n                self.ready.push_back(', '                drop(op.buf);\n                self.ready.push_back(', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '    if slot.generation != (ud >> 32) as u32 {', '    if false && slot.generation != (ud >> 32) as u32 {', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '            Ok(_) if !unexpected => {}', '            Ok(_) if !unexpected || true => {}', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '        while !self.lost && (self.kernel > 0 || self.armed) {', '        while false && !self.lost && (self.kernel > 0 || self.armed) {', POSIX),
 # D-100: only a block's one writer may update it without an atomic add
 ('crates/store-io-core/src/observe.rs', '                None => (&self.shared[index & self.mask], false),', '                None => (&self.shared[index & self.mask], true),', OBSERVE),
 # A1 C2: the blocking writes' one verdict (settle_pumped): an append the
 # platform refused after its reservation is a hole (poisons, never a plain
 # refusal), and a pump that failed is never acknowledged
 ('crates/store-io-engine/src/settle.rs', '        (Pumped::Refused(raw) | Pumped::Failed(raw), _) => {\n', '        (Pumped::Refused(raw) | Pumped::Failed(raw), _) => {\n            if matches!(outcome, Pumped::Refused(_)) {\n                return Err(Store::<P>::refused(raw, ErrorContext::default()));\n            }\n'),
 ('crates/store-io-engine/src/settle.rs', '            settle_write(store, state, wrote, false, raw, &mut no_prefix)', '            settle_write(store, state, wrote, true, raw, &mut no_prefix)'),
 # A1 C3: a submitter operation is recorded (busy mark published) before it
 # is submitted, and a refused submission is aborted
 ('crates/store-io-engine/src/submitter/mod.rs', '        self.core.table.start(index, tag, kind, Some(pass), durable);\n        self.core.table.set_entry(index, entry);\n        if let Some(s) = split {\n            self.core.table.set_split(index, s);\n        }\n        // Held by the row: released when the piece completes, or with the\n        // row (a refused submission below aborts it).\n        self.core.table.set_charge(qtag, charge);\n        let submitted = self.core.queue.submit(op, qtag);\n', '        let submitted = self.core.queue.submit(op, qtag);\n        self.core.table.start(index, tag, kind, Some(pass), durable);\n        self.core.table.set_entry(index, entry);\n        if let Some(s) = split {\n            self.core.table.set_split(index, s);\n        }\n        self.core.table.set_charge(qtag, charge);\n'),
 ('crates/store-io-engine/src/optable.rs', '        drop(live);\n        self.free.push(index);\n        self.live -= 1;', '        drop(live);\n        self.free.push(index);'),
 ('crates/store-io-engine/src/optable.rs', '        drop(live);\n        self.free.push(index);\n', '        drop(live);\n'),
 # A1 C5: a lane's operations live in its op table; a refused submission
 # gives its row back
 ('crates/store-io-engine/src/exec.rs', '        submitted.inspect_err(|_| self.core.table.abort(index))', '        submitted.inspect_err(|_| ())'),
 # A1 C6: a lane's busy mark is its op table's: odd while an operation is in
 # flight (published when a row starts and when one is freed)
 ('crates/store-io-engine/src/optable.rs', '            Some(&(_, seq)) if self.live > 0 => 2 * seq + 1,', '            Some(&(_, seq)) if self.live > 0 => 2 * seq,'),
 ('crates/store-io-engine/src/optable.rs', '        self.free.push(index as u32);\n        self.live -= 1;\n        while let Some(&(i, s)) = self.order.front() {\n            if is_live(&self.rows, i, s) {\n                break;\n            }\n            let _stale = self.order.pop_front();\n        }\n        self.publish();\n        Some(live.tag)', '        self.free.push(index as u32);\n        self.live -= 1;\n        self.publish();\n        Some(live.tag)'),
 ('crates/store-io-engine/src/exec.rs', '        self.core.table.start(index, tag, Kind::Raw, None, false);\n        let submitted = match digest {\n            Some(d) => self.core.queue.submit_digested(op, qtag, d),\n            None => self.core.queue.submit(op, qtag),\n        };\n', '        let submitted = match digest {\n            Some(d) => self.core.queue.submit_digested(op, qtag, d),\n            None => self.core.queue.submit(op, qtag),\n        };\n        self.core.table.start(index, tag, Kind::Raw, None, false);\n'),
 # 3d (D-078, D-107): the direct descriptor only for a read of the
 # registered file itself, never a write (lock fencing); the slot is a
 # read-only twin of the file, never the store's own description (the
 # ban on registered-buffer opcodes is checked at compile time)
 ('crates/store-io-posix/src/file.rs', '    let twin = sys::openat(\n        libc::AT_FDCWD,\n        &path,\n        access | libc::O_DIRECT | libc::O_CLOEXEC,\n        0,\n    )?;', '    let _ = (&path, access);\n    let twin = sys::dup_cloexec(fd.as_raw_fd())?;', POSIX),
 ('crates/store-io-posix/src/file.rs', '    twin(fd, libc::O_RDONLY)', '    twin(fd, libc::O_RDWR)', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '            write.is_none() && self.fixed_file.as_ref().is_some_and(|f| file.same_fd(f));', '            self.fixed_file.as_ref().is_some_and(|f| file.same_fd(f));', POSIX),
 ('crates/store-io-posix/src/uring/queue.rs', '            write.is_none() && self.fixed_file.as_ref().is_some_and(|f| file.same_fd(f));', '            write.is_none() && self.fixed_file.as_ref().is_some_and(|f| file.same_fd(f) || true);', POSIX),
 # release keeps the metadata lock until its space is deallocated (no
 # provisioning can reuse the extent under its late writes)
 ('crates/store-io-engine/src/lifecycle.rs', '        // 2. The header, for tools that list regions from headers.', '        drop(meta);\n        // 2. The header, for tools that list regions from headers.'),
 # G1: a flush leader wakes a word only when a sleeper is registered on it
 ('crates/store-io-engine/src/domain/mod.rs', '        if st.shared > 0 {', '        if st.shared > 1 {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '    fn poison_unknown_flush(&self, slot: u32) {\n        let _first_cause_kept = self.poison.set(FirstCause::new(', '    fn poison_unknown_flush(&self, slot: u32) {\n        let _first_cause_kept = Some(FirstCause::new('),
 # The pool's LIFO free list: a head without its tag lets a pop install a
 # stale `next` after another thread popped and pushed back (ABA), handing
 # out a buffer that is still held; a push that publishes its value without
 # release lets a popper read its `next` before it was written
 (STACK, '    (tag << TOP_BITS) | u64::from(top_plus_one)', '    let _ = tag;\n    u64::from(top_plus_one)', LOOM_BUF, LOOM),
 (STACK, '                pack(tag.wrapping_add(1), value + 1),\n                Ordering::Release,', '                pack(tag.wrapping_add(1), value + 1),\n                Ordering::Relaxed,', LOOM_BUF, LOOM),
 # a pop that reads the head without acquiring it can read the `next` of
 # an entry from before that entry was pushed
 (STACK, '        let mut head = self.head.load(Ordering::Acquire);\n        loop {\n            let (tag, top) = unpack(head);\n            let index', '        let mut head = self.head.load(Ordering::Relaxed);\n        loop {\n            let (tag, top) = unpack(head);\n            let index', LOOM_BUF, LOOM),
 (STACK, '                pack(tag.wrapping_add(1), below),\n                Ordering::Acquire,\n                Ordering::Acquire,', '                pack(tag.wrapping_add(1), below),\n                Ordering::Acquire,\n                Ordering::Relaxed,', LOOM_BUF, LOOM),
 # The bounded queue (public): a push that publishes its slot without
 # release lets a popper read the value before it was written
 ('crates/store-io-buf/src/queue.rs', '                        cell.seq.store(pos.wrapping_add(1), Ordering::Release);', '                        cell.seq.store(pos.wrapping_add(1), Ordering::Relaxed);', LOOM_BUF, LOOM),
 # Format 2 slots (v0.5): a slot of another format than the container's
 # is refused; a numbered object needs meta_seq >= 1 and any other 0; a
 # format-2 header is exactly 128 bytes
 (SLOT, '    if major != e.format_major || !(major == FORMAT_1 || major == FORMAT_2) {', '    if !(major == FORMAT_1 || major == FORMAT_2) {', FORMAT),
 (SLOT, '        (FORMAT_2, true) => meta_seq >= 1,', '        (FORMAT_2, true) => true,', FORMAT),
 (SLOT, '        _ => meta_seq == 0,', '        _ => true,', FORMAT),
 (SLOT, '        || (major == FORMAT_2 && header_len != HEADER_LEN)', '        || false', FORMAT),
 (SLOT, '    if major != e.format_major || !(major == FORMAT_1 || major == FORMAT_2) {', '    if major != e.format_major {', FORMAT),
 # Format 2 payloads (v0.5): page checks (seqs below next_seq and unique,
 # the page index, exact lengths), entry checks (headers past the table
 # area and inside the span, two distinct header blocks, footprint_seq at
 # most its page copy's, data_size at most capacity), region header extents
 # (inside the file, non-empty, exact list length), the volume geometry
 (META2, '        if seq >= header.next_seq {', '        if seq > header.next_seq {', FORMAT),
 (META2, '        if chunks().skip(i + 1).any(|d| seq_at(d) == seq) {', '        if chunks().skip(i + 1).any(|d| seq_at(d) == seq && false) {', FORMAT),
 (META2, '    if header.page_index != page_index {', '    if header.page_index != page_index && false {', FORMAT),
 (META2, '    if bytes.len() != PAGE_HEADER_LEN + len {', '    if bytes.len() < PAGE_HEADER_LEN + len {', FORMAT),
 (META2, '            if h < lim.table_end || h < self.span_start || end > self.span_end {', '            if h < self.span_start || end > self.span_end {', FORMAT),
 (META2, '        if self.header_a == self.header_b {', '        if false {', FORMAT),
 (META2, '        if self.footprint_seq == 0 || self.footprint_seq > lim.page_meta_seq {', '        if self.footprint_seq == 0 {', FORMAT),
 (META2, '        if self.data_size > self.capacity {', '        if false {', FORMAT),
 (META2, '            Some(end) if end <= file_len => {}', '            Some(end) if end <= file_len || true => {}', FORMAT),
 (META2, '        if len == 0 || off % block != 0 || len % block != 0 {', '        if off % block != 0 || len % block != 0 {', FORMAT),
 (META2, '        if tail.len() != usize::from(extent_count) * EXTENT_LEN {', '        if tail.len() < usize::from(extent_count) * EXTENT_LEN {', FORMAT),
 (META2, '    if entries != entries_per_page(base.log2_table_slot_size) {', '    if false {', FORMAT),
 (META2, '    if table_pages == 0 || table_pages >= MAX_TABLE_PAGES {', '    if table_pages == 0 {', FORMAT),
 # region header bounds (extent count, slot object size, extent offsets
 # aligned) and an entry's agreement with its header (at most one extent
 # ahead; data_size in the header's blocks)
 (META2, '            || usize::from(extent_count) > max_extents(log2_block)', '            || false', FORMAT),
 (META2, '        if tail.len() != object_len as usize || tail.len() > max_object(log2_block) {', '        if tail.len() != object_len as usize {', FORMAT),
 (META2, '        if len == 0 || off % block != 0 || len % block != 0 {', '        if len == 0 || len % block != 0 {', FORMAT),
 (META2, '        if have < want || have > want + more {', '        if have < want || more > 1 {', FORMAT),
 (META2, '        if self.data_size % (1u64 << h.log2_block.clamp(9, 16)) != 0 {', '        if self.data_size % (1u64 << h.log2_block.clamp(9, 16)) != 0 && false {', FORMAT),
 # an entry's capacity in whole blocks; a slot entry has no capacity; a
 # slot region's header is never one extent ahead
 (META2, '        if self.capacity % block != 0 || self.data_size % unit != 0 {', '        if self.capacity % unit != 0 || self.data_size % unit != 0 {', FORMAT),
 (META2, '            if self.extent_count != 0 || self.capacity != 0 || self.data_size != 0 {', '            if self.extent_count != 0 || self.data_size != 0 {', FORMAT),
 (META2, '        let more = if self.kind == RegionKind::Slot { 0 } else { 1 };', '        let more = if self.kind == RegionKind::Slot { 1 } else { 1 };', FORMAT),
 # The format-2 tear judgement: blank opposite a later generation is
 # damage; a candidate is the next generation chained to the winner; an
 # older copy and the predecessor are only reported; a candidate's number
 # is one above every other numbered slot (damaged ones included); refused
 # and forked pairs are lost; a clean close, two candidates or a damaged
 # volume record leave nothing in flight; a damaged volume record with a
 # page candidate makes the open read-only
 (JUDGE, '                && n.prev_header_crc32c == winner.header_crc32c', '                && true', FORMAT),
 (JUDGE, '            Some(n) if n.generation < g => Opposite::OlderDamaged,', '            Some(n) if n.generation <= g + 1 => Opposite::OlderDamaged,', FORMAT),
 (JUDGE, '            Some(f) if g >= 2 && f.stored_header_crc32c == winner.prev_header_crc32c => {', '            Some(f) if f.stored_header_crc32c == winner.prev_header_crc32c => {', FORMAT),
 (JUDGE, '                            Some(m) => others_max(Some(m)).checked_add(1) == Some(m),', '                            Some(m) => others_max(Some(m)).checked_add(1) != Some(0),', FORMAT),
 (JUDGE, '        Some(v) if v == max1 && max1_count == 1 => max2,', '        Some(v) if v == max1 => max2,', FORMAT),
 (JUDGE, '        SlotStatus::BadPayloadCrc => s.facts.and_then(|f| f.numbered).map(|n| n.meta_seq),', '        SlotStatus::BadPayloadCrc => None,', FORMAT),
 (JUDGE, '        if refused(&p.a.status) || refused(&p.b.status) {', '        if refused(&p.a.status) && refused(&p.b.status) {', FORMAT),
 (JUDGE, '                if a.generation == b.generation {', '                if a.generation == b.generation && false {', FORMAT),
 (JUDGE, '                        page_had_candidate |= i > 0;', '                        page_had_candidate |= i > 99;', FORMAT),
 # (judgement, after its review) only slot B may be blank opposite a
 # first write; a header-torn copy with no facts is damage; a refused pair
 # is refused, not lost; damage anywhere blocks healing; clean needs a
 # confirmed volume record with no candidate; refused, lost and damaged
 # volume records forbid writing
 (JUDGE, '        SlotStatus::Blank if g == 1 && o_is_b => Opposite::Nothing,', '        SlotStatus::Blank if g == 1 && (o_is_b || true) => Opposite::Nothing,', FORMAT),
 (JUDGE, '        SlotStatus::Blank if g == 1 && o_is_b => Opposite::Nothing,', '        SlotStatus::Blank if o_is_b => Opposite::Nothing,', FORMAT),
 (JUDGE, '            None => Opposite::Damage,', '            None => Opposite::Candidate(None),', FORMAT),
 (JUDGE, '            *o = PairVerdict::REFUSED;', '            *o = PairVerdict { standing: Standing::Lost, ..PairVerdict::REFUSED };', FORMAT),
 (JUDGE, '    let troubled = out.iter().any(|v| v.standing != Standing::Confirmed);', '    let troubled = out.iter().any(|v| v.standing == Standing::Refused);', FORMAT),
 (JUDGE, '    let clean = out[0].standing == Standing::Confirmed && !volume_has_candidate && clean_close;', '    let clean = out[0].standing == Standing::Confirmed && (!volume_has_candidate || true) && clean_close;', FORMAT),
 (JUDGE, '    let clean = out[0].standing == Standing::Confirmed && !volume_has_candidate && clean_close;', '    let clean = !volume_has_candidate && clean_close;', FORMAT),
 (JUDGE, '    let writable = !refused\n        && !volume_lost\n', '    let writable = !volume_lost\n', FORMAT),
 (JUDGE, '        && !volume_lost\n        && (out[0].standing', '        && (!volume_lost || true)\n        && (out[0].standing', FORMAT),
 (JUDGE, '        && (out[0].standing != Standing::Unconfirmed || !page_had_candidate);', '        && (out[0].standing != Standing::Unconfirmed || !page_had_candidate || true);', FORMAT),
 # the trouble rule applies to page candidates only; a volume candidate
 # heals unless another candidate or a refused pair exists
 (JUDGE, '    let page_demote = clean || candidates != 1 || troubled;', '    let page_demote = candidates != 1 || troubled;', FORMAT),
 (JUDGE, '    let page_demote = clean || candidates != 1 || troubled;', '    let page_demote = clean || candidates > 99 || troubled;', FORMAT),
 (JUDGE, '    let page_demote = clean || candidates != 1 || troubled;', '    let page_demote = clean || candidates != 1 || troubled && false;', FORMAT),
 (JUDGE, '    let volume_demote = candidates != 1 || refused;', '    let volume_demote = candidates > 99 || refused;', FORMAT),
 (JUDGE, '    let volume_demote = candidates != 1 || refused;', '    let volume_demote = candidates != 1 || refused && false;', FORMAT),
 (JUDGE, '                let demote = if i == 0 { volume_demote } else { page_demote };', '                let demote = if i == 0 { page_demote || volume_demote } else { page_demote };', FORMAT),
 # E1: a region range outside its map is refused, in release builds too
 ('crates/store-io-engine/src/regionmap.rs', '            pos.checked_add(len).is_some_and(|end| end <= data),', '            pos.checked_add(len).is_some_and(|end| end <= data) || true,'),
 # E2a: create makes every page durable before the volume record and
 # numbers them in order; the volume record is numbered
 (V2, '    }\n    full_flush(platform, file)?;\n    let vm = VolumeMeta2 {', '    }\n    let vm = VolumeMeta2 {', F2),
 (V2, '        next.meta_seq = u64::from(p) + 1;', '        next.meta_seq = u64::from(p) + 2;', F2),
 (V2, '    next.meta_seq = u64::from(layout.pages) + 1;', '    next.meta_seq = u64::from(layout.pages);', F2),
 ('crates/store-io-engine/src/store.rs', '        numbered: l.format == store_io_format::slot::FORMAT_2,', '        numbered: false,', F2),
 # the open: a short file is corrupt; a refused pair, and a page holding
 # regions (until E3), fail it; a page that does not decode is lost; the
 # judgement sees each copy's facts; stale and lost pages freeze; an
 # unwritable judgement opens read-only; a heal keeps the torn copy's
 # meta_seq; an open records an unclean store; a read-only store never
 # writes at close
 (V2, '    if layout.data_start() > container_len {', '    if layout.data_start() > container_len && false {', F2),
 (V2, '    if j.refused {', '    if j.refused && false {', F2),
 (V2, '                    standing = Standing::Lost;', '                    standing = Standing::Unconfirmed;', F2),
 (V2, '            facts: p.facts[1],', '            facts: None,', F2),
 (V2, '    report.frozen = !report.stale_pages.is_empty() || !report.lost_pages.is_empty();', '    report.frozen = !report.stale_pages.is_empty();', F2),
 (V2, '    report.frozen = !report.stale_pages.is_empty() || !report.lost_pages.is_empty();', '    report.frozen = !report.lost_pages.is_empty();', F2),
 (V2, '    let read_only = read_only || {', '    let read_only = read_only && {', F2),
 (V2, '        Some(m) => m,', '        Some(m) => m + 1,', F2),
 (V2, '        q, file, pool, layout, volume, rests, &domain, &mut meta, og, false,', '        q, file, pool, layout, volume, rests, &domain, &mut meta, og, true,', F2),
 (V2, '        if self.read_only\n            || self.closed', '        if self.closed', F2),
 (V2, '            || std::thread::panicking()\n', '', F2),
 # a newer volume record is refused, not corrupt; format 2 regions wait
 # for E3
 (V2, 'Field("features" | "flags") => {', 'Field("features") => {', F2),
 ('crates/store-io-engine/src/provision.rs', '        if inner.layout.format == store_io_format::slot::FORMAT_2 {', '        if inner.layout.format == 99 {', F2),
 # create takes over only a crashed format-2 create: the leftover rule is
 # format 2's; generation 1 only; a valid volume record is a store; a torn
 # page is a leftover; a file past the metadata is not
 (CREATE, '            _ if v2.is_some_and(|t| crashed_create_leftover(b.as_slice(), at, t)) => {', '            _ if v2.or(Some(14)).is_some_and(|t| crashed_create_leftover(b.as_slice(), at, t)) => {', F2),
 (CREATE, '        || u64_at(56) != 1\n', '        || u64_at(56) == 0\n', F2),
 (CREATE, '        return torn && at == 0;', '        return true && at == 0;', F2),
 (CREATE, '        && (torn\n            || store_io_format::meta2::decode_page', '        && (false\n            || store_io_format::meta2::decode_page', F2),
 (CREATE, '        let largest_metadata = if v2 {', '        let largest_metadata = if v2 && false {', F2),
 # review: the format is read only from a verifying header; a failed
 # metadata read is retried once; a page failing its checks stops a page
 # heal; an unknown ro_compat bit opens read-only; clean_close is the
 # judged one; a torn copy of unknown meta_seq heals at the next number
 ('crates/store-io-engine/src/open.rs', '            if !header_verifies(b.as_slice()) {', '            if !header_verifies(b.as_slice()) && false {', F2),
 ('crates/store-io-engine/src/slots.rs', '    if !failed(first.report.a) && !failed(first.report.b) {', '    if true {', F2),
 (V2, '    if reread {', '    if reread && false {', F2),
 (V2, '        if pair > 0 && (decode_lost || pages[pair - 1].ahead().next().is_some()) {', '        if pair > 0 && (decode_lost && false || pages[pair - 1].ahead().next().is_some()) {', F2),
 (V2, '        .any(|p| p.report.winner_info().is_some_and(|(_, i)| !i.writable()));', '        .any(|p| p.report.winner_info().is_some_and(|(_, i)| !i.writable() && false));', F2),
 (V2, '        clean_close: j.clean,', '        clean_close: vm.clean_close,', F2),
 (V2, '        None => next_meta_seq(&meta.volume_pair, &v2.pages, Some((pair, slot)))?,', '        None => next_meta_seq(&meta.volume_pair, &v2.pages, Some((pair, slot)))? + 1,', F2),
 # second review: a retry reads only the failed slot and keeps the other's
 # result; a longer volume record is refused; the file grows past page 0
 # only once page 0 is durable; past format 1's bound a takeover needs a
 # format-2 leftover
 ('crates/store-io-engine/src/slots.rs', '        if failed(status[i]) {', '        if true {', F2),
 ('crates/store-io-engine/src/slots.rs', '            if failed([first.report.a, first.report.b][i]) {', '            if true {', F2),
 (V2, '    if bytes.len() > VOLUME_META2_LEN {', '    if bytes.len() > VOLUME_META2_LEN && false {', F2),
 (V2, '        layout.page_slots(0).1\n    })?;', '        layout.data_start()\n    })?;', F2),
 (V2, '        if p == 1 {\n            full_flush(platform, file)?;', '        if p == 1 {', F2),
 (CREATE, '        if holds != Some(false) || (len > v1_metadata && !leftovers) {', '        if holds != Some(false) {', F2),
 (CREATE, '                *leftovers = true;', '                *leftovers = false;', F2),
 # third review: a newer volume copy read on the retry is refused; a
 # one-page table is sized whole; the size bound before the probe covers
 # every block size
 (V2, '        vm = decode_volume(&crate::open::winner_payload(&volume_pair)?)?;', '        vm = decode_volume(volume_pair.payload.as_deref().ok_or_else(corrupt)?)?;', F2),
 (V2, '    allocate(if layout.pages == 1 {', '    allocate(if false {', F2),
 (CREATE, '            (crate::layout::MIN_LOG2_BLOCK..=crate::layout::MAX_LOG2_BLOCK)\n                .map(', '            (crate::layout::MAX_LOG2_BLOCK..=crate::layout::MAX_LOG2_BLOCK)\n                .map(', F2),
 # D-124 flushes in flight: done advances only over an unbroken run of
 # successes; a main-handle barrier leads on slot 0 only; nothing is
 # recorded once poisoned; the issue window bounds the success mask; a
 # read-only store opens no flush handles; a lane without a handle closes
 ('crates/store-io-engine/src/domain/mod.rs', '        while st.ahead & 1 == 1 {', '        while st.ahead != 0 {'),
 ('crates/store-io-engine/src/domain/mod.rs', '            let mut free = (!st.busy) & ((1u32 << usable) - 1);', '            let mut free = (!st.busy) & ((1u32 << self.slots.max(usable)) - 1);'),
 ('crates/store-io-engine/src/domain/mod.rs', '                None if self.poison.get().is_none() => self.record(&mut st, k),', '                None if true => self.record(&mut st, k),'),
 ('crates/store-io-engine/src/domain/mod.rs', '            if issued >= need || free == 0 || issued - done >= WINDOW {', '            if issued >= need || free == 0 || issued - done >= 4 * WINDOW {'),
 ('crates/store-io-engine/src/open.rs', '        let lanes = if read_only || !policy.flush {\n            1\n        } else {\n            queues.flush_lanes()', '        let lanes = if !policy.flush {\n            1\n        } else {\n            queues.flush_lanes()'),
 ('crates/store-io-engine/src/open.rs', '        queues.keep_flush_lanes(1 + flush_files.len());', '        queues.keep_flush_lanes(lanes);'),
 ('crates/store-io-engine/src/open.rs', '        queues.keep_flush_lanes(1 + flush_files.len());', '        queues.keep_flush_lanes(queues.flush_lanes());'),
 # E2b/E3 C1: a format-2 region's header object is 2^62 | id
 ('crates/store-io-engine/src/layout.rs', '            (1u64 << 62) | id', '            (1u64 << 32) | id'),
 # E2b/E3 C5 review: the entry names its own page write; that write's
 # meta_seq is the one chosen first (a torn one heals); free bytes leave
 # reservations out
 ('crates/store-io-engine/src/provision2.rs', '                footprint_seq: meta_seq,\n            }\n            .to_raw()\n        };', '                footprint_seq: 1,\n            }\n            .to_raw()\n        };', F2P),
 ('crates/store-io-engine/src/v2.rs', '    let mut next = plan_next(&page.pair, payload, owner_generation)?;\n    next.meta_seq = meta_seq;', '    let mut next = plan_next(&page.pair, payload, owner_generation)?;\n    next.meta_seq = meta_seq + 1;', F2P),
 ('crates/store-io-engine/src/space.rs', '                released: v2.free.free_bytes().saturating_sub(acct.reserved()),', '                released: v2.free.free_bytes(),', F2P),
 # E4 C8: growth within capacity: the fill flushed and verified before the
 # commit; the capacity bound; published after the commit (the map, then
 # the frontier's limit); the fill keyed by region offset; the usage and
 # accounting follow
 ('crates/store-io-engine/src/grow2.rs', '        self.flush_all_accounted()?;\n        for &(file, _, n) in pieces {', '        for &(file, _, n) in pieces {', F2G),
 ('crates/store-io-engine/src/grow2.rs', '        for &(file, _, n) in pieces {\n            self.verify_ready(file, n)?;', '        for &(file, _, n) in pieces {\n            let _ = (file, n);', F2G),
 ('crates/store-io-engine/src/grow2.rs', '        if new > r.map.capacity() {\n            return self.grow_beyond2(', '        if new >= r.map.capacity() {\n            return self.grow_beyond2(', F2G),
 ('crates/store-io-engine/src/grow2.rs', '        // 2. The commit: the page with the entry\'s new data size.', '        r.map.publish_len(new);\n        // 2. The commit: the page with the entry\'s new data size.', F2G),
 ('crates/store-io-engine/src/grow2.rs', '        if let Some(f) = &r.frontier {\n            f.raise_limit(new);\n        }\n        drop(header);', '        if let Some(f) = r.frontier.as_ref().filter(|_| false) {\n            f.raise_limit(new);\n        }\n        drop(header);', F2G),
 ('crates/store-io-engine/src/grow2.rs', 'self.fill_range(file, n, 0, fill, key, at)', 'self.fill_range(file, n, 0, fill, key, file + (at & 0))', F2G),
 ('crates/store-io-engine/src/grow2.rs', '*u = (old.tag, new, physical.saturating_add(extra));', '*u = (old.tag, old.data_size, physical.saturating_add(extra));', F2G),
 ('crates/store-io-engine/src/grow2.rs', '        acct.add_usage(old.tag, new, 0);', '        acct.add_usage(old.tag, old.data_size, 0);', F2G),
 ('crates/store-io-engine/src/grow2.rs', 'the map\'s length is the entry\'s");\n            e.data_size = new;', 'the map\'s length is the entry\'s");\n            e.data_size = len;', F2G),
 # C8 review: refused while frozen (stricter than the spec)
 ('crates/store-io-engine/src/grow2.rs', '        if inner.frozen.load(std::sync::atomic::Ordering::Acquire) {', '        if inner.frozen.load(std::sync::atomic::Ordering::Acquire) && false {', F2G),
 # E4 C13: provisioning and growth beyond capacity fill outside the
 # metadata lock: the space marked (and charged, a reservation consumed)
 # before, given back on a failure before the commit, settled after; a
 # provisioning's name and table slot claimed; the commit takes the page
 # as it is then
 ('crates/store-io-engine/src/grow2.rs', '            v2.mark(&[(at, ext_len)], container);', '            let _ = (v2, container, at, ext_len);', F2CC),
 ('crates/store-io-engine/src/grow2.rs', '        lock_acct(&inner.acct).add_usage(old.tag, 0, ext_len);', '        lock_acct(&inner.acct).add_usage(old.tag, 0, ext_len & 0);', F2B),
 ('crates/store-io-engine/src/provision2.rs', '            v2.unmark(&self.ranges, container);', '            v2.unmark(&self.ranges[..0], container);', F2B),
 ('crates/store-io-engine/src/provision2.rs', '            lock_acct(&inner.acct).remove_usage(self.tag, 0, self.charged);', '            lock_acct(&inner.acct).remove_usage(self.tag, 0, self.charged & 0);', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            v2.settle(ext_len);', '            v2.settle(ext_len & 0);', F2CC),
 ('crates/store-io-engine/src/provision2.rs', '                    let seq = held.map(|c| c.seq + 1).fold(h.next_seq, u32::max);', '                    let seq = held.map(|c| c.seq + 1).fold(h.next_seq, |a, _| a);', F2CC),
 ('crates/store-io-engine/src/provision2.rs', '                        && usize::from(h.count) + claimed < usize::from(per_page)', '                        && usize::from(h.count) + (claimed & 0) < usize::from(per_page)', F2CC),
 ('crates/store-io-engine/src/provision2.rs', '            v2.mark(&footprint, container);', '            let _ = (&footprint, container);', F2CC),
 ('crates/store-io-engine/src/provision2.rs', '                v2.claims.retain(|c| !(c.page == page && c.seq == seq));', '                v2.claims.retain(|c| c.page != usize::MAX || (page, seq) != (c.page, c.seq));', F2CC),
 ('crates/store-io-engine/src/provision2.rs', '            r.unhold(bytes);', '            r.unhold(bytes & 0);', F2CC),
 ('crates/store-io-engine/src/provision2.rs', '                next_seq: ph.next_seq.max(pl.seq + 1),', '                next_seq: ph.next_seq.min(0).max(pl.seq + 1),', F2CC),
 ('crates/store-io-engine/src/provision2.rs', '            v2.settle(pl.extent);', '            v2.settle(pl.extent & 0);', F2CC),
 ('crates/store-io-engine/src/provision2.rs', '                v.reserved_names.contains(name) || v.claims.iter().any(|c| c.name == *name)', '                v.reserved_names.contains(name) || v.claims.iter().any(|c| c.name == *name && false)', F2CC),
 ('crates/store-io-engine/src/provision2.rs', '                acct.unreserve(pl.tag, pl.extent);', '                acct.unreserve(pl.tag, pl.extent & 0);', F2CC),
 ('crates/store-io-engine/src/provision2.rs', '        holds.armed = false;\n        if let Some(v2) = meta.v2.as_deref_mut() {\n            v2.settle(pl.extent);', '        holds.armed = true;\n        if let Some(v2) = meta.v2.as_deref_mut() {\n            v2.settle(pl.extent);', F2CC),
 ('crates/store-io-engine/src/grow2.rs', '        holds.armed = false;', '        holds.armed = true;', F2B),
 # E4 C12: a format-2 region that may grow has a ring of the window's
 # size (a small region's ring held a grown one to a tenth of the rate)
 ('crates/store-io-engine/src/frontier.rs', '    if flags & store_io_format::meta2::FLAG_CAPPED != 0 {\n        capacity', '    if flags & store_io_format::meta2::FLAG_CAPPED != 0 || flags == 0 {\n        capacity', FRONTIER),
 # E4 C11: store-wide region defaults, used by the _default calls,
 # refused when unset
 ('crates/store-io-engine/src/space.rs', '        let opts = self.store.region_defaults()?;\n        self.provision_append_region_with(name, opts)', '        let opts = self.store.region_defaults().map(|_| RegionOptions::default())?;\n        self.provision_append_region_with(name, opts)', F2OPT),
 ('crates/store-io-engine/src/region.rs', '        self.provision_append_region_with(name, self.region_defaults()?)', '        self.provision_append_region_with(name, self.region_defaults().map(|_| RegionOptions::default())?)', F2OPT),
 ('crates/store-io-engine/src/region.rs', '        self.provision_page_region_with(name, self.region_defaults()?)', '        self.provision_page_region_with(name, self.region_defaults().map(|_| RegionOptions::default())?)', F2OPT),
 ('crates/store-io-engine/src/region.rs', '.region_defaults.clone().ok_or_else(', '.region_defaults.clone().or(Some(RegionOptions::default())).ok_or_else(', F2OPT),
 # E4 C10: a capped region is one extent of its cap, flagged, charged
 # whole; its slack allocated unwritten, or written where writes_slack
 # (Windows, macOS); validated before any I/O
 ('crates/store-io-engine/src/provision2.rs', '        let flags = if capped.is_some() { FLAG_CAPPED } else { 0 };', '        let flags = if capped.is_some() { FLAG_CAPPED & 0 } else { 0 };', F2OPT),
 ('crates/store-io-engine/src/provision2.rs', '            fill_whole: capped.is_none() || self.writes_slack(),', '            fill_whole: capped.is_none(),', F2OPT),
 ('crates/store-io-engine/src/provision.rs', '            store_io_core::evidence::PlatformKind::Windows\n                | store_io_core::evidence::PlatformKind::MacOs', '            store_io_core::evidence::PlatformKind::Windows', F2OPT),
 ('crates/store-io-engine/src/provision2.rs', '        if filled < pl.extent {', '        if filled < pl.extent && false {', F2OPT),
 ('crates/store-io-engine/src/provision2.rs', '        self.verify_range(pl.offset, filled, cloned)?;', '        self.verify_range(pl.offset, pl.extent.max(filled), cloned)?;', F2OPT),
 ('crates/store-io-engine/src/provision2.rs', '                .ok_or_else(too_large)?\n                .max(data_size),', '                .ok_or_else(too_large)?\n                .min(data_size),', F2OPT),
 ('crates/store-io-engine/src/provision2.rs', '                data_size: pl.data_size,\n                capacity: pl.capacity,', '                data_size: pl.data_size,\n                capacity: pl.data_size + (pl.capacity & 0),', F2OPT),
 ('crates/store-io-engine/src/provision.rs', '        opts.validate()?;', '        let _ = opts.validate();', F2OPT),
 ('crates/store-io-engine/src/provision.rs', '        if opts.max_size().is_some() {\n            return Err(Error::unsupported(', '        if opts.max_size().is_some() && false {\n            return Err(Error::unsupported(', F2OPT),
 ('crates/store-io-engine/src/options.rs', '            Some(cap) => inside("max_size", cap, (self.size, u64::MAX)),', '            Some(_) => Ok(()),', F2OPT),
 ('crates/store-io-engine/src/provision2.rs', '        lock_acct(&inner.acct).add_usage(tag, 0, extent);', '        lock_acct(&inner.acct).add_usage(tag, 0, 2 * block + data_size + (extent & 0));', F2OPT),
 ('crates/store-io-sim/src/world.rs', '        let gap = asked.0.saturating_sub(f.valid_data);\n        f.valid_data = f.valid_data.max(asked.0.saturating_add(len as u64));', '        let gap = asked.0.saturating_sub(f.valid_data);\n        f.valid_data = f.valid_data.max(asked.0);', ['-p', 'store-io-sim', '--test', 'model']),
 # E4 C9: growth beyond capacity. Refusals before any I/O (capped, a
 # full extent list, the tag's cap); at least 1 MiB; after the last
 # extent when free or the tail, else first fit; the slack allocated
 # (Windows: the whole extent filled); the header lists the extent
 # before the page commits every entry field; memory after the commit
 # (the extent allocated, the usage, the run, the length); running out
 # of space is NoSpace(Growth)
 ('crates/store-io-engine/src/grow2.rs', '        if old.flags & FLAG_CAPPED != 0 {', '        if old.flags & FLAG_CAPPED != 0 && false {', F2B),
 ('crates/store-io-engine/src/grow2.rs', '        if usize::from(old.extent_count) >= max_extents(', '        if usize::from(old.extent_count) > max_extents(', F2B),
 ('crates/store-io-engine/src/grow2.rs', '        if !lock_acct(&inner.acct).fits(old.tag, ext_len) {', '        if !lock_acct(&inner.acct).fits(old.tag, ext_len) && false {', F2B),
 ('crates/store-io-engine/src/grow2.rs', 'align_up(MIN_EXTENT.max(old_cap / 8)', 'align_up((MIN_EXTENT & 0).max(old_cap / 8)', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            let at = if v2.free.fits_at(last_end, ext_len) || last_end == v2.free.end() {', '            let at = if v2.free.fits_at(last_end, ext_len) && false {', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            let at = if v2.free.fits_at(last_end, ext_len) || last_end == v2.free.end() {', '            let at = if (v2.free.fits_at(last_end, ext_len) && false) || last_end == v2.free.end() {', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            e.data_size = g.new;\n            e.capacity = g.capacity;', '            e.data_size = g.len;\n            e.capacity = g.capacity;', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            e.capacity = g.capacity;', '            e.capacity = g.old_cap + (g.capacity & 0);', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            e.extent_count += 1;', '            e.extent_count += 0;', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            e.span_start = e.span_start.min(at);', '            e.span_start = e.span_start.min(at | u64::MAX);', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            e.span_end = e.span_end.max(at + ext_len);', '            e.span_end = e.span_end.max(at & 0);', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            e.footprint_seq = meta_seq;', '            e.footprint_seq = e.footprint_seq.max(meta_seq & 0);', F2B),
 ('crates/store-io-engine/src/grow2.rs', '        let filled = if self.writes_slack() {', '        let filled = if self.writes_slack() && false {', F2B),
 ('crates/store-io-engine/src/grow2.rs', '        if filled < ext_len {', '        if filled < ext_len && false {', F2B),
 ('crates/store-io-engine/src/grow2.rs', '        pieces.push((at, g.old_cap, filled));', '        pieces.push((at, g.old_cap, filled.min(0)));', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            append: Some((at, ext_len)),\n', '            append: Some((at, ext_len)),\n            step: 1,\n', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            append: Some((at, ext_len)),', '            append: Some((at, ext_len)).filter(|_| false),', F2B),
 ('crates/store-io-engine/src/grow2.rs', '        self.count_growth(&mut meta, &g.old, g.new, ext_len);', '        self.count_growth(&mut meta, &g.old, g.new, 0);', F2B),
 ('crates/store-io-engine/src/grow2.rs', '            tag: ReserveTag::Growth,', '            tag: ReserveTag::Caller(0),', F2B),
 ('crates/store-io-engine/src/grow2.rs', '        if listed > committed {', '        if listed > committed && false {', F2B),
 ('crates/store-io-engine/src/grow2.rs', '        r.map.extend(at, ext_len);', '        r.map.extend(at, 0);', F2B),
 ('crates/store-io-engine/src/grow2.rs', '        if let Some(f) = &r.frontier {\n            f.raise_limit(new);\n        }\n        Ok(new)', '        if let Some(f) = r.frontier.as_ref().filter(|_| false) {\n            f.raise_limit(new);\n        }\n        Ok(new)', F2B),
 ('crates/store-io-engine/src/open2.rs', '            if let Some((off, len)) = c.extra {', '            if let Some((off, len)) = c.extra.filter(|_| false) {', F2B),
 ('crates/store-io-engine/src/lifecycle2.rs', '        extents.extend(change.append);', '        extents.extend(change.append.filter(|_| false));', F2B),
 ('crates/store-io-engine/src/footprint.rs', '            .is_some_and(|end| self.free.iter().any(|&(s, e)| s <= at && end <= e))', '            .is_some_and(|end| self.free.iter().any(|&(s, e)| s <= at && end < e))', FOOTPRINT),
 ('crates/store-io-engine/src/regionmap.rs', '        if at.checked_add(cap - start) != Some(file) {', '        if at.checked_add(cap - start) != Some(file) || true {', REGIONMAP),
 ('crates/store-io-engine/src/regionmap.rs', 'get_or_init(|| slots(1 << c))', 'get_or_init(|| slots((1 << c) / 2 + 1))', REGIONMAP),
 ('crates/store-io-engine/src/regionmap.rs', '            s.start.store(cap, Ordering::Relaxed);\n            s.file.store(file, Ordering::Relaxed);\n            self.count.store(count as u64 + 1, Ordering::Release);', '            self.count.store(count as u64 + 1, Ordering::Release);\n            s.start.store(cap, Ordering::Relaxed);\n            s.file.store(file, Ordering::Relaxed);', LOOM_ENGINE, LOOM),
 # E4 C7: the completion ring allocated at the first completion, never at
 # construction (outside loom); a resume_at that moves the tail has the
 # ring through get_or_init (a plain look races a first completion)
 ('crates/store-io-engine/src/frontier.rs', '        #[cfg(loom)]\n        let _set = cell.set(slots(ring));', '        #[cfg(not(loom))]\n        let _set = cell.set(slots(ring));', FRONTIER),
 ('crates/store-io-engine/src/frontier.rs', '        let _moved = self.advance(self.ring());', '        let _moved = self.ring.get().is_some_and(|r| self.advance(r));', FRONTIER),
 # E4 C6: allocate_range inside the file only, at its own range (Linux);
 # the simulator's holes (punched by a deallocation, filled by a write) and
 # its bounds
 ('crates/store-io-posix/src/alloc.rs', '    if end > size(file)? {\n        return Err(sys::errno(libc::EINVAL));\n    }\n    if len == 0 {', '    if end > size(file)? && false {\n        return Err(sys::errno(libc::EINVAL));\n    }\n    if len == 0 {', POSIX),
 ('crates/store-io-posix/src/alloc.rs', '    sys::fallocate(file.raw(), libc::FALLOC_FL_KEEP_SIZE, off, l)\n}', '    sys::fallocate(file.raw(), libc::FALLOC_FL_KEEP_SIZE, off + 4096, l)\n}', POSIX),
 ('crates/store-io-posix/src/alloc.rs', '    if end > size(file)? {\n        return Err(sys::errno(libc::EINVAL));\n    }\n    if len == 0 {\n        return Ok(());\n    }\n    let off', '    if end > size(file)? {\n        return Err(sys::errno(libc::EINVAL));\n    }\n    if len == 0 && false {\n        return Ok(());\n    }\n    let off', POSIX),
 ('crates/store-io-sim/src/world.rs', '        unmark(&mut f.holes, asked.0, asked.0.saturating_add(len as u64));', '        let _ = asked;', ENGINE),
 ('crates/store-io-sim/src/world.rs', '        if hole {\n            mark(&mut f.holes, s as u64, e as u64);', '        if hole && false {\n            mark(&mut f.holes, s as u64, e as u64);', ENGINE),
 ('crates/store-io-sim/src/world.rs', '        if end > f.visible.len() as u64 {\n            return Err(EINVAL);\n        }\n        Ok(())', '        if end > f.visible.len() as u64 && false {\n            return Err(EINVAL);\n        }\n        Ok(())', ENGINE),
 # C6 review: a trim punches no hole; past the end is unwritten; growth,
 # and the gap a write past the end leaves, are holes; a lost write is
 # still written to the file system
 ('crates/store-io-sim/src/platform.rs', 'w.release(file.id, offset, len, how == ReleaseHow::Deallocate)', 'w.release(file.id, offset, len, how == ReleaseHow::Deallocate || true)', ENGINE),
 ('crates/store-io-sim/src/world.rs', 'Ok(end > f.visible.len() as u64 || f.holes', 'Ok(end > f.visible.len() as u64 && false || f.holes', ENGINE),
 ('crates/store-io-sim/src/world.rs', '                mark(&mut f.holes, cur, len);', '                let _ = cur;', ENGINE),
 ('crates/store-io-sim/src/world.rs', '            mark(&mut f.holes, old, end as u64);', '            let _ = old;', ENGINE),
 ('crates/store-io-sim/src/world.rs', '            if let Some(f) = self.files.get_mut(&file) {\n                unmark(&mut f.holes, asked.0, asked.1);', '            if let Some(f) = self.files.get_mut(&file).filter(|_| false) {\n                unmark(&mut f.holes, asked.0, asked.1);', ['-p', 'store-io-engine', '-p', 'store-io-sim']),
 # E4 C5: a Submitter's operation across runs: its first piece; the
 # rotation after each piece and at the end; settled once, over the whole
 # operation; a refused next piece settles over what was done; a refused
 # first piece gives the buffer back whole
 ('crates/store-io-engine/src/submitter/mod.rs', '    let piece = (state.map.run_left(start) as usize)\n        .min(total)\n        .min(piece_max);', '    let piece = total.min(piece_max);', F2E),
 ('crates/store-io-engine/src/optable.rs', 'b.as_mut_slice().rotate_left(piece);', 'b.as_mut_slice().rotate_left(0);', F2E),
 ('crates/store-io-engine/src/optable.rs', '                b.as_mut_slice().rotate_left(split.total - split.done);\n            }\n            result', '                b.as_mut_slice().rotate_left(0);\n            }\n            result', F2E),
 ('crates/store-io-engine/src/optable.rs', '(whole, left > 0, region(live), buf.as_mut())', '(whole, false, region(live), buf.as_mut())', F2E),
 ('crates/store-io-engine/src/optable.rs', 'result = result.map(|n| split.done + n);', 'result = result.map(|n| n.max(split.done));', F2E),
 ('crates/store-io-engine/src/optable.rs', 'raw.map_or(Ok(split.done), Err)', 'raw.map_or(Ok(split.total), |_| Ok(split.total))', F2E),
 ('crates/store-io-engine/src/submitter/mod.rs', '            if let Some(s) = split {\n                let fits = buf.set_len(s.total);', '            if let Some(s) = split.filter(|_| false) {\n                let fits = buf.set_len(s.total);', F2E),
 # C5 review: the split recorded at all; the restore after a refused next
 # piece; a read never taken for a write; three pieces (the bytes done
 # carried, and where the next piece starts)
 ('crates/store-io-engine/src/submitter/mod.rs', '        if let Some(s) = split {\n            self.core.table.set_split(index, s);', '        if let Some(s) = split.filter(|_| false) {\n            self.core.table.set_split(index, s);', F2E),
 ('crates/store-io-engine/src/optable.rs', '            b.as_mut_slice().rotate_left(split.total - split.done);\n        }\n        // A read refused', '            b.as_mut_slice().rotate_left(0);\n        }\n        // A read refused', F2E),
 ('crates/store-io-engine/src/optable.rs', 'let write = !matches!(live.kind, Kind::Read { .. });', 'let write = !matches!(live.kind, Kind::Read { .. }) || true;', F2E),
 ('crates/store-io-engine/src/optable.rs', '                    done: split.done + piece,', '                    done: piece,', F2E),
 ('crates/store-io-engine/src/optable.rs', 'let pos = start_of(live.kind) + (split.done + piece) as u64;', 'let pos = start_of(live.kind) + piece as u64;', F2E),
 # E4 C4: blocking writes split at runs (the piece, the rest moved to the
 # front, the split buffer kept until its last piece, the source waiting
 # for it)
 ('crates/store-io-engine/src/mapped.rs', 'let piece = self.map.run_left(pos).min(left as u64);', 'let piece = left as u64;', F2E),
 ('crates/store-io-engine/src/mapped.rs', '.copy_within(written..written + left, 0);', '.copy_within(written - 4096..written + left - 4096, 0);', F2E),
 ('crates/store-io-engine/src/mapped.rs', 'let Some(k) = self.parts.iter().position(|p| p.addr == addr) else {', 'let Some(k) = self.parts.iter().position(|p| p.addr == addr && false) else {', F2E),
 ('crates/store-io-engine/src/mapped.rs', 'Next::Done if !self.parts.is_empty() => Next::Wait,', 'Next::Done if false => Next::Wait,', F2E),
 # E4 C3: regions of several extents open; reads and scans stop at a
 # run's end
 ('crates/store-io-engine/src/io.rs', 'let piece = chunk.min(len - done as u64).min(r.map.run_left(at));', 'let piece = chunk.min(len - done as u64);', F2E),
 ('crates/store-io-engine/src/scan.rs', 'let len = (to - next).min(chunk as u64).min(r.map.run_left(next)) as usize;', 'let len = (to - next).min(chunk as u64) as usize;', F2E),
 ('crates/store-io-engine/src/regionmap.rs', 'let more: Vec<(u64, u64)> = all.map(|r| (r.start, r.file)).collect();', 'let more: Vec<(u64, u64)> = all.take(0).map(|r| (r.start, r.file)).collect();', F2E),
 # E4 C2: runs coalesce adjacent extents in data order; a range never
 # crosses a run; the run search; the runs cover the capacity
 ('crates/store-io-format/src/footprint.rs', '(Some(end), Some(total)) if end == next => len = total,', '(Some(end), Some(total)) if end <= next => len = total,', FOOTPRINT_FMT),
 ('crates/store-io-engine/src/regionmap.rs', '            pos + len <= end,', '            pos + len <= end || true,', REGIONMAP),
 ('crates/store-io-engine/src/regionmap.rs', '            if self.run(mid).0 <= pos {', '            if self.run(mid).0 < pos {', REGIONMAP),
 ('crates/store-io-engine/src/regionmap.rs', '            .chain(core::iter::once(cap))\n            .collect();', '            .chain(core::iter::once(self.len().min(cap | u64::MAX)))\n            .collect();', REGIONMAP),
 # E4 C1: a release tries every extent (a failed trim on Windows is no
 # error); a submitter's reservation is held under a poisoning guard until
 # its row holds it
 ('crates/store-io-engine/src/lifecycle.rs', '        for (at, len) in extents.into_iter().filter(|x| x.1 > 0) {', '        for (at, len) in extents.into_iter().filter(|x| x.1 > 0).take(1) {', ENGINE_LIB_LIFECYCLE),
 ('crates/store-io-engine/src/lifecycle.rs', '            Some(_) if windows => Ok(()),', '            Some(_) if windows && false => Ok(()),', ENGINE_LIB_LIFECYCLE),
 ('crates/store-io-engine/src/io.rs', '            store: self,\n            r: Some(r),\n        }\n    }\n\n    /// A lane for an append', '            store: self,\n            r: Some(r).filter(|_| false),\n        }\n    }\n\n    /// A lane for an append', SUBMITTER_TEST),
 # E2b/E3 C8: the open reads a pair whose B follows A in one read, every
 # other pair slot by slot, a short read never judged, a failed read of
 # both read again slot by slot, each header matched to its own entry
 ('crates/store-io-engine/src/slots.rs', '        if at.a.checked_add(at.size() as u64) == Some(at.b) {', '        if at.a.checked_add(at.size() as u64) == Some(at.b) || at.log2 > 0 {', F2O),
 ('crates/store-io-engine/src/slots.rs', '        if at.a.checked_add(at.size() as u64) == Some(at.b) {', '        if at.a.checked_add(at.size() as u64) == Some(at.b) && at.log2 == 0 {', F2O),
 ('crates/store-io-engine/src/slots.rs', '        Ok(n) if n == len => Ok(got.ok_or(media)),', '        Ok(n) if n <= len => Ok(got.ok_or(media)),', F2O),
 ('crates/store-io-engine/src/slots.rs', '                            Some(OneSlot::unreadable(media)),\n                            Some(OneSlot::unreadable(media)),', '                            Some(judge_slot(at, SlotIndex::A, &vec![0u8; at.size()], false)),\n                            Some(OneSlot::unreadable(media)),', F2O),
 ('crates/store-io-engine/src/open2.rs', '        for (&(id, p, entry, lim, short), header) in batch.iter().zip(headers) {', '        for (&(id, p, entry, lim, short), header) in batch.iter().zip(headers.into_iter().rev()) {', F2O),
 # E2b/E3 C8 review: completions matched by tag (out of order too); the
 # open's own queue from 16 header pairs
 ('crates/store-io-engine/src/slots.rs', '            let (i, part) = reads[c.tag as usize];', '            let (i, part) = reads[(c.tag as usize).min(arrived - 1)];', F2O),
 ('crates/store-io-engine/src/open2.rs', '    let mut own = if pending.len() >= OWN_QUEUE_FROM {', '    let mut own = if pending.len() > OWN_QUEUE_FROM {', F2O),
 ('crates/store-io-engine/src/open.rs', 'platform.queue(cfg).ok().map(|q| (q, cfg.depth as usize))', '(cfg.depth == 0).then(|| platform.queue(cfg).ok()).flatten().map(|q| (q, cfg.depth as usize))', F2O),
 # E2b/E3 C7 review: a header version newer than the winner's that does
 # not read is reported as a possibly lost recycle or slot commit
 ('crates/store-io-engine/src/open2.rs', '                let listed = doubt.newer || (doubt.damaged && told) || doubt.erased;', '                let listed = (doubt.newer && false) || (doubt.damaged && told) || doubt.erased;', SLOT_DAMAGE_T),
 # E2b/E3 C7: recycle in format 2 moves the region generation on and
 # writes the entry's extents only; a slot commit in format 2 carries
 # the object after the fixed part; neither takes format 1's path
 ('crates/store-io-engine/src/lifecycle2.rs', 'HeaderChange { step: 1, ..ready }', 'HeaderChange { step: 0, ..ready }', F2C),
 ('crates/store-io-engine/src/lifecycle2.rs', '            .map(|e| usize::from(e.extent_count))\n            .ok_or_else(corrupt)', '            .map(|e| usize::from(e.extent_count) + 1)\n            .ok_or_else(corrupt)', F2C),
 ('crates/store-io-engine/src/lifecycle.rs', '        let rewritten = if self.inner.layout.format == store_io_format::slot::FORMAT_2 {', '        let rewritten = if self.inner.layout.format == store_io_format::slot::FORMAT_2 && r.id.get() == u64::MAX {', F2C),
 ('crates/store-io-engine/src/slot_handle.rs', '        let payload = if s.inner.layout.format == store_io_format::slot::FORMAT_2 {', '        let payload = if s.inner.layout.format == store_io_format::slot::FORMAT_2 && data.is_empty() {', F2C),
 # E2b/E3 C6 review: the footprint is the header's committed extents (by
 # capacity); a release whose header write is refused after the commit
 # still stands
 ('crates/store-io-engine/src/lifecycle2.rs', '        let extents = committed_extents(&header, inner.layout.log2_block, committed);', '        let extents: Vec<(u64, u64)> = r.map.extents().chain(committed_extents(&header, inner.layout.log2_block, 0)).collect();', F2X + ['--test', 'format2_grow_beyond']),
 ('crates/store-io-engine/src/lifecycle2.rs', '                    None => Ok(()),\n                    first => Err(crate', '                    None => Err(corrupt()),\n                    first => Err(crate', F2X),
 # E2b/E3 C6: release in format 2: refused while frozen; next_seq kept;
 # the footprint and usage leave memory; free space recomputed; the
 # header says Released; format 2 never takes format 1's path
 ('crates/store-io-engine/src/lifecycle2.rs', '        if inner.frozen.load(std::sync::atomic::Ordering::Acquire) {', '        if inner.frozen.load(std::sync::atomic::Ordering::Acquire) && false {', F2X),
 ('crates/store-io-engine/src/lifecycle2.rs', '                next_seq: ph.next_seq,', '                next_seq: ph.next_seq - 1,', F2X),
 ('crates/store-io-engine/src/lifecycle2.rs', '                    let _gone = v2.allocated.swap_remove(i);', '                    let _gone = i;', F2X),
 ('crates/store-io-engine/src/lifecycle2.rs', '                let _gone = v2.usage.swap_remove(i);', '                let _gone = i;', F2X),
 ('crates/store-io-engine/src/lifecycle2.rs', '            v2.rebuild_free(len);', '            let _ = (v2, len);', F2X),
 ('crates/store-io-engine/src/lifecycle2.rs', 'HeaderChange::to(RegionState::Released)', 'HeaderChange::to(RegionState::Ready)', F2X),
 ('crates/store-io-engine/src/lifecycle.rs', '        if self.inner.layout.format == store_io_format::slot::FORMAT_2 {\n            return self.release_region2(r);', '        if self.inner.layout.format == store_io_format::slot::FORMAT_2 && r.id.get() == u64::MAX {\n            return self.release_region2(r);', F2X),
 # E2b/E3 C5: provisioning in format 2: frozen refuses provisioning
 # and reservations; a name held by an unavailable or unknown-kind entry
 # is taken; a page is used while it has room; first fit before the
 # tail; large data aligned; free space rebuilt after the commit; growth
 # refused past a truncated entry; a reservation grows past what is
 # allocated
 ('crates/store-io-engine/src/provision2.rs', '        if inner.frozen.load(std::sync::atomic::Ordering::Acquire) {', '        if inner.frozen.load(std::sync::atomic::Ordering::Acquire) && false {', F2P),
 ('crates/store-io-engine/src/space.rs', '        if inner.frozen.load(std::sync::atomic::Ordering::Acquire) {', '        if inner.frozen.load(std::sync::atomic::Ordering::Acquire) && false {', F2P),
 ('crates/store-io-engine/src/provision2.rs', '            || meta.unavailable.iter().any(|u| u.name == name.as_str())', '            || meta.unavailable.iter().any(|u| u.name == name.as_str() && false)', F2P),
 ('crates/store-io-engine/src/provision2.rs', '                v.reserved_names.contains(name) || v.claims.iter().any(|c| c.name == *name)', '                (v.reserved_names.contains(name) && false) || v.claims.iter().any(|c| c.name == *name)', F2P),
 ('crates/store-io-engine/src/provision2.rs', '                        && usize::from(h.count) + claimed < usize::from(per_page)', '                        && usize::from(h.count) + claimed <= usize::from(per_page)', F2P),
 ('crates/store-io-engine/src/provision2.rs', '            let offset = match v2.free.first_fit(extent, align, 2 * block) {', '            let offset = match v2.free.first_fit(extent, align, 2 * block).filter(|_| false) {', ['-p', 'store-io-engine', '--test', 'format2_provision', '--test', 'format2']),
 ('crates/store-io-engine/src/provision2.rs', '        let mut align = if capacity >= DATA_ALIGN {\n            DATA_ALIGN', '        let mut align = if capacity >= DATA_ALIGN && false {\n            DATA_ALIGN', ['-p', 'store-io-engine', '--test', 'format2_provision', '--test', 'format2']),
 ('crates/store-io-engine/src/space.rs', '        if meta.v2.as_deref().is_some_and(|v| v.cut_short) {', '        if meta.v2.as_deref().is_some_and(|v| v.cut_short && false) {', F2P),
 ('crates/store-io-engine/src/space.rs', '            Some(v2) => v2.free.end(),', '            Some(v2) => v2.free.end().min(self.inner.layout.tail(&meta.entries)),', F2P),
 # E2b/E3 C4: the format-2 open's regions: stale, superseded and
 # foreign-header regions are read-only; overlap and name demote; extra
 # extents are reported; several extents and 512 B blocks are refused
 # or read-only; every reserved overlap and stale page's agreement is said
 ('crates/store-io-engine/src/open2.rs', '        let read_only = unconfirmed\n            || (!settled', '        let read_only = false\n            || (!settled', F2R + ['--test', 'format2_repair']),
 ('crates/store-io-engine/src/open2.rs', '            || s.superseded\n            || !writable;', '            || !writable;', F2R),
 ('crates/store-io-engine/src/open2.rs', '            || s.superseded\n            || !writable;', '            || s.superseded\n            || (!writable && false);', F2R),
 ('crates/store-io-engine/src/open2.rs', '            (Ok(_), Some(s)) if s.overlapped => Some(Unavailable::Overlaps),', '            (Ok(_), Some(s)) if s.overlapped && false => Some(Unavailable::Overlaps),', F2R),
 ('crates/store-io-engine/src/open2.rs', '            (Ok(_), Some(s)) if s.renamed => Some(Unavailable::NameTaken),', '            (Ok(_), Some(s)) if s.renamed && false => Some(Unavailable::NameTaken),', F2R),
 ('crates/store-io-engine/src/open2.rs', '            if c.outcome.is_err() || (c.extra.is_some() && page.standing == Standing::Unconfirmed) {', '            if c.extra.is_some() && page.standing == Standing::Unconfirmed {', F2R),
 ('crates/store-io-engine/src/open2.rs', '        if shares {', '        if shares && false {', F2R),
 ('crates/store-io-engine/src/open2.rs', '                    if usize::from(view.header.extent_count) == committed + 1 {', '                    if usize::from(view.header.extent_count) == committed + 2 {', F2R),
 ('crates/store-io-engine/src/open2.rs', '                c.outcome = Err(Unavailable::HeaderInvalid);\n', '', F2R),
 # E2b/E3 C4 review: the capacity fits the span; format 1's recycle,
 # release and slot commit refuse format 2; a format-2 slot reads its
 # object after the fixed part; a stale page's extra extent disagrees;
 # only a usable 512 B region makes the store read-only; format 2's
 # space report gives the free bytes
 ('crates/store-io-format/src/meta2.rs', '        if self.capacity > self.span_end - self.span_start {', '        if self.capacity > self.span_end - self.span_start && false {', FORMAT),
 ('crates/store-io-engine/src/slot_handle.rs', '    if l.format == store_io_format::slot::FORMAT_2 {\n        // The object follows', '    if l.format == store_io_format::slot::FORMAT_2 && false {\n        // The object follows', F2R),
 ('crates/store-io-engine/src/slot_handle.rs', '        if l.format == store_io_format::slot::FORMAT_2 {\n            // After the format-2', '        if l.format == store_io_format::slot::FORMAT_2 && false {\n            // After the format-2', F2R),
 ('crates/store-io-engine/src/open2.rs', '            if c.outcome.is_err() || (c.extra.is_some() && page.standing == Standing::Unconfirmed) {', '            if c.outcome.is_err() || (c.extra.is_some() && page.standing == Standing::Unconfirmed && false) {', F2R),
 ('crates/store-io-engine/src/open2.rs', '        if c.small {', '        if c.small && false {', F2R),
 ('crates/store-io-engine/src/open2.rs', '                    c.small = view.header.log2_block == 9;', '                    c.small = view.header.log2_block == 10;', F2R),
 ('crates/store-io-engine/src/space.rs', '                released: v2.free.free_bytes().saturating_sub(acct.reserved()),', '                released: v2.free.free_bytes().min(0),', F2R),
 ('crates/store-io-engine/src/open2.rs', '    if footprint_seq == 0 || footprint_seq > page_meta_seq {', '    if footprint_seq == 0 || (footprint_seq > page_meta_seq && false) {', F2R),
 # E2b/E3 C3: settling (the lower footprint_seq of two overlapping or
 # same-named usable regions loses, both on a tie; only a newer
 # unavailable region's own extents supersede; the sweep's stab, inside
 # and self-exclusion parts) and free space as a complement
 ('crates/store-io-engine/src/footprint.rs', '        if m >= Some(iv.seq) {', '        if m > Some(iv.seq) {', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '        s.renamed = u.seq < top || at_top > 1;', '        s.renamed = u.seq < top || (at_top > 1 && u.seq > top);', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '        if m > Some(iv.seq) {', '        if m >= Some(iv.seq) {', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '        if m.is_some() {', '        if m.is_some() && false {', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '        for &(off, n) in allocated.iter().filter(|r| r.1 > 0) {', '        for &(off, n) in allocated.iter() {', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '                if gap_end > at {', '                if gap_end >= at {', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '    Some((at.checked_add(skew)?.checked_add(align - 1)? & !(align - 1)) - skew)', '    Some(at + (skew & 0))', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '        out[qi] = stab.max(inside);', '        out[qi] = inside.max(stab.filter(|_| false));', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '        out[qi] = stab.max(inside);', '        out[qi] = stab.max(inside.filter(|_| false));', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '            tree.max(lo, qi).max(tree.max(qi + 1, hi))', '            tree.max(lo, hi)', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '        while heap.peek().is_some_and(|&(_, end)| end <= q.start) {', '        while heap.peek().is_some_and(|&(_, end)| end < q.start) {', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '            at = at.max(end);', '            at = end;', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '            let at = (start.checked_add(skew)?.checked_add(align - 1)? & !(align - 1)) - skew;', '            let at = start + (skew & 0);', FOOTPRINT),
 # E2b/E3 C2: a region's committed extents sum to its capacity, lie in
 # its span past the table area, and overlap nothing of its footprint
 ('crates/store-io-format/src/footprint.rs', '    if sum != entry.capacity {', '    if sum != entry.capacity && false {', FORMAT),
 ('crates/store-io-format/src/footprint.rs', '        if off < entry.span_start || end > entry.span_end || off < lim.table_end {', '        if off < entry.span_start || end > entry.span_end {', FORMAT),
 ('crates/store-io-format/src/footprint.rs', '        if off < entry.span_start || end > entry.span_end || off < lim.table_end {', '        if end > entry.span_end || off < lim.table_end {', FORMAT),
 ('crates/store-io-format/src/footprint.rs', '        if off < entry.span_start || end > entry.span_end || off < lim.table_end {', '        if off < entry.span_start || end > entry.span_end.saturating_add(entry.capacity) || off < lim.table_end {', FORMAT),
 ('crates/store-io-format/src/footprint.rs', '        if pair[1].0 - off < len {', '        if pair[1].0 - off < len && false {', FORMAT),
 ('crates/store-io-format/src/footprint.rs', '    out.sort_unstable();\n', '', FORMAT),
 # D-125/D-126 wakes: a finished flush wakes every bucket it covered (a
 # jump in done wakes each), then the designate and the shared sleepers;
 # a barrier needing the next flush sleeps as the designate when there is
 # none, its fellows in that flush's bucket; a narrow barrier, or one whose
 # bucket holds another need, sleeps on the shared word; a waker
 # deregisters whom it wakes; a sleeper leaves only when its word moved;
 # poison and a freed slot 0 wake whom they must
 ('crates/store-io-engine/src/domain/mod.rs', '            if w.waiting > 0 && w.need > before && w.need <= after {', '            if w.waiting > 0 && w.need > before && w.need <= after && false {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '            wakes.send(self);', '            wakes.len = 0;\n            wakes.shared = false;\n            wakes.send(self);', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        for d in before + 1..=after.min(before + BUCKETS as u64) {', '        for d in after..=after {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '                // shared sleepers include those that wait for a slot.\n                self.take_designate(&mut st, &mut wakes);', '                // shared sleepers include those that wait for a slot.', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        if narrow {\n            return Bed::Shared;', '        if narrow && false {\n            return Bed::Shared;', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        if need > issued && st.designate.is_none() {', '        if need > issued && st.designate.is_none() && false {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        let covered_later = need <= issued || st.designate == Some(need);', '        let covered_later = need <= issued;', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        if covered_later && (bucket.waiting == 0 || bucket.need == need) {', '        if covered_later && (bucket.waiting == 0 || bucket.need == need || true) {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        st.buckets[b].waiting = 0;\n        self.bucket_words[b].bump();', '        st.buckets[b].waiting -= 0;\n        self.bucket_words[b].bump();', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '            if st.buckets[b].waiting > 0 {\n                self.take_bucket(st, b, wakes);', '            if st.buckets[b].waiting > 0 && false {\n                self.take_bucket(st, b, wakes);', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        while word.load() == seen {\n            word.wait(seen);', '        if word.load() == seen {\n            word.wait(seen);', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        // Slot 0 is free: whoever waits for a slot.\n        let mut wakes = Wakes::new();\n        d.take_designate(&mut st, &mut wakes);', '        // Slot 0 is free: whoever waits for a slot.\n        let mut wakes = Wakes::new();', DOMAIN_ALL),
 ('crates/store-io-buf/src/wait.rs', '            if self.word.load(Ordering::SeqCst) == seen {', '            if self.word.load(Ordering::SeqCst) == seen || true {', LOOM_BUF, LOOM),
 # D-124 review: done never jumps to the highest finished flush; every
 # flush lane is a flush to the watchdog; a full flush of the main handle
 # waits for slot 0 and gives it back
 ('crates/store-io-engine/src/domain/mod.rs', '        self.done.store(done, Ordering::SeqCst);', '        self.done.store(done.max(k), Ordering::SeqCst);'),
 ('crates/store-io-engine/src/stats/mod.rs', '            let flush = inner.queues.is_flush_mark(i);', '            let flush = !inner.queues.is_flush_mark(i);'),
 ('crates/store-io-engine/src/domain/mod.rs', '        while st.busy & 1 == 1 {', '        while st.busy & 1 == 2 {'),
 ('crates/store-io-engine/src/domain/mod.rs', '        st.busy &= !1;', '        st.busy &= !0;'),
 # D-124 second review: a metadata flush leads only on slot 0;
 # provisioning's full flush holds slot 0; data leaders take slot 0 last
 ('crates/store-io-engine/src/store.rs', '            .barrier_main(need, || flush_data(q, file))\n            .map_err(WriteFate::Unknown)?;', '            .barrier(need, |_, _| flush_data(q, file))\n            .map_err(WriteFate::Unknown)?;'),
 ('crates/store-io-engine/src/provision.rs', '        let flushed = inner.domain.exclusive_main(|| {\n            let r = inner.platform.flush_all(&inner.file);', '        let flushed = (|f: &dyn Fn() -> _| f())(&|| {\n            let r = inner.platform.flush_all(&inner.file);'),
 ('crates/store-io-engine/src/domain/mod.rs', '            let slot = 31 - free.leading_zeros();', '            let slot = free.trailing_zeros();'),
 # a full flush waiting for slot 0 has it before new leaders
 ('crates/store-io-engine/src/domain/mod.rs', '            if st.main_waiting > 0 {', '            if st.main_waiting > 0 && false {'),
 # audit: resume_at raises the durable point only from the old tail and
 # never on a poisoned store; a waiter for room waits on a prefix read
 # before its refusal; the last completion's wake is never lost; nothing
 # is reserved once told to give up
 ('crates/store-io-engine/src/frontier.rs', '        let _moved = self\n            .durable\n            .compare_exchange(tail, new, Ordering::SeqCst, Ordering::SeqCst);', '        let _moved = self.durable.fetch_max(new, Ordering::SeqCst);'),
 ('crates/store-io-engine/src/frontier.rs', '        let _moved = self\n            .synced\n            .compare_exchange(tail, new, Ordering::SeqCst, Ordering::SeqCst);', '        let _moved = self.synced.fetch_max(new, Ordering::SeqCst);'),
 ('crates/store-io-engine/src/region.rs', '        if let Some(first) = self.store.inner.domain.poisoned() {\n            return Err(Error::Poisoned { first });\n        }\n        // The next append', '        // The next append'),
 ('crates/store-io-engine/src/frontier.rs', '            if give_up() {\n                return Err(NotWrittenCause::TooManyInFlight);\n            }\n            // The prefix', '            // The prefix'),
 ('crates/store-io-engine/src/frontier.rs', '                    if !self.wait_completed(p + 1, &give_up) {', '                    if !self.wait_completed(p.max(self.prefix.load(Ordering::SeqCst)) + 1, &give_up) {', LOOM_ENGINE, LOOM),
 ('crates/store-io-engine/src/frontier.rs', '        if self.waiters.fetch_or(0, Ordering::AcqRel) > 0 {', '        if self.waiters.load(Ordering::SeqCst) > 0 {', LOOM_ENGINE, LOOM),
 # resume_at advances over an append that raced it, and wakes waiters
 ('crates/store-io-engine/src/frontier.rs', '        let _moved = self.advance(self.ring());\n        self.wake_if_waiting();\n        // A writable', '        // A writable', LOOM_ENGINE, LOOM),
 # audit: one replace at a time in a directory across handles (remove
 # takes no lock); no commit on a handle poisoned meanwhile; names that
 # could resolve to another file refused (too long, aliases, the
 # directory's own); at most 65,536 pool classes
 ('crates/store-io-engine/src/directory.rs', '        let _owner = self.change_lock()?;\n        // One a crash', '        let _owner = self.change_lock().ok();\n        // One a crash'),
 ('crates/store-io-engine/src/directory.rs', '        if let Some(first) = self.poisoned.get() {\n            drop(file);', '        if let Some(first) = self.poisoned.get().filter(|_| false) {\n            drop(file);'),
 # (A name too long is refused twice: by its own length, and since a ready
 # name exists by the temporary and the ready name every call builds.)
 Joint([('crates/store-io-engine/src/directory.rs', 'let too_long = name.len() > NAME_MAX;', 'let too_long = name.len() > NAME_MAX.max(255);'),
        ('crates/store-io-engine/src/directory.rs', 'temp: name_of(&format!("{name}{TEMP_SUFFIX}"))?,', 'temp: name_of(&format!("{name}{TEMP_SUFFIX}")).or_else(|_| name_of(name))?,'),
        ('crates/store-io-engine/src/directory.rs', 'ready: name_of(&format!("{name}{READY_MARK}{}", code(name)))?,', 'ready: name_of(&format!("{name}{READY_MARK}{}", code(name))).or_else(|_| name_of(name))?,')],
       ENGINE),
 ('crates/store-io-engine/src/directory.rs', 'let alias = short_name_shaped(name) || device_name(name);', 'let alias = (short_name_shaped(name) && false) || device_name(name);'),
 ('crates/store-io-engine/src/directory.rs', 'let alias = short_name_shaped(name) || device_name(name);', 'let alias = short_name_shaped(name) || (device_name(name) && false);'),
 ('crates/store-io-engine/src/dirmode.rs', "    let round: String = c.to_lowercase().flat_map(char::to_uppercase).collect();", "    let round: String = c.to_lowercase().collect();"),
 ('crates/store-io-engine/src/directory.rs', 'folded.ends_with(TEMP_SUFFIX) || ready_for(&folded).is_some() || folded == LOCK_NAME;', 'ready_for(&folded).is_some() || folded == LOCK_NAME;'),
 ('crates/store-io-engine/src/directory.rs', 'folded.ends_with(TEMP_SUFFIX) || ready_for(&folded).is_some() || folded == LOCK_NAME;', 'folded.ends_with(TEMP_SUFFIX) || ready_for(&folded).is_some();'),
 ('crates/store-io-buf/src/pool.rs', '        if cfg.classes.len() > usize::from(u16::MAX) + 1 {', '        if cfg.classes.len() > usize::from(u16::MAX) + 2 {', ['-p', 'store-io-buf']),
 # names a case-insensitive file system or Windows resolves to another:
 # short names split at the last `~`, each limit of the shape held;
 # ignorable code points dropped before the comparison; device stems
 # trimmed
 ('crates/store-io-engine/src/dirmode.rs', '.filter(|&c| !ignorable(c))', '.filter(|&c| !ignorable(c) || true)'),
 ('crates/store-io-engine/src/directory.rs', "    let Some((_, digits)) = base.rsplit_once('~') else {", "    let Some((_, digits)) = base.split_once('~') else {"),
 ('crates/store-io-engine/src/directory.rs', '        && base.chars().count() <= 8\n', '        && base.chars().count() <= 9\n'),
 ('crates/store-io-engine/src/directory.rs', '        && ext.chars().count() <= 3\n', '        && ext.chars().count() <= 4\n'),
 ('crates/store-io-engine/src/directory.rs', "        && !ext.contains('.')\n", "        && !ext.contains('\\u{0}')\n"),
 ('crates/store-io-platform/src/lib.rs', '        let stem = name.split(\'.\').next().unwrap_or(name).trim_end();', '        let stem = name.split(\'.\').next().unwrap_or(name);', ENGINE),
 # folded names that are empty, or end in `.` or a space (the directory,
 # its parent, a name Windows trims); every ignorable
 # range end; the Kelvin sign folds to k
 ('crates/store-io-engine/src/directory.rs', "let trimmed = folded.is_empty() || folded.ends_with(['.', ' ']);", 'let trimmed = folded.is_empty();'),
 ('crates/store-io-engine/src/directory.rs', "let trimmed = folded.is_empty() || folded.ends_with(['.', ' ']);", "let trimmed = folded.ends_with(['.', ' ']);"),
 ('crates/store-io-engine/src/directory.rs', "            | '\\u{180B}'..='\\u{180F}'", "            | '\\u{180B}'..='\\u{180E}'"),
 ('crates/store-io-engine/src/directory.rs', "            | '\\u{E0000}'..='\\u{E0FFF}'", "            | '\\u{E0001}'..='\\u{E0FFF}'"),
 ('crates/store-io-engine/src/dirmode.rs', "    round.is_ascii().then(|| round.to_ascii_lowercase())", "    (round.is_ascii() && false).then(|| round.to_ascii_lowercase())"),
 (COPY_SRC, "        } else {\n            r.generation.get()\n        }\n    }", "        } else {\n            r.generation.get() & 1\n        }\n    }", COPYT),
 (COPY_SRC, "if self.inner.layout.format != FORMAT_2 && r.kind == RegionKind::Slot {", "if self.inner.layout.format != FORMAT_2 && r.kind == RegionKind::Slot && false {", COPYT),
 (COPY_SRC, '                fill_key: h.fill_key,\n                tag,', '                fill_key: [h.fill_key[0] ^ 1; 16],\n                tag,', COPYT),
 (COPY_SRC, "(m.fill, m.fill_key, false)", "(m.fill, [0; 16], false)", COPYT),
 (COPY_SRC, "                tag,\n                compat: h.compat,", "                tag: tag & 0,\n                compat: h.compat,", COPYT),
 (COPY_SRC, 'cap: h.capped.then(|| r.map.capacity().max(data_size)),', 'cap: h.capped.then(|| r.map.capacity().max(data_size)).and(None),', COPYT),
 # The copy's one barrier makes a stale page's full copies durable (not
 # written as a fill, D-137), also when the clean close's flush fails.
 (COPY_SRC, "        dst.flush_all_accounted()?;", "", COPYT + ["--test", "copy_stale"]),
 (TARGET_SRC, "        match platform.unlink(&dir, &temp) {", "        match platform.unlink(&dir, &name(\"absent\")?) {", COPYT),
 (TARGET_SRC, "        platform\n            .sync_dir(&self.dir)\n            .map_err(|raw| Error::DurabilityUnknown {", "        Ok::<(), store_io_platform::OsError>(())\n            .map_err(|raw| Error::DurabilityUnknown {", COPYT),
 (COPY_SRC, "let src = Store::open_readonly(platform.clone(), from, opts.store.unplaced())?;", "let src = Store::open(platform.clone(), from, opts.store.unplaced())?;", COPYT),
 (COPY_SRC, 'if self.frozen() {', 'if self.frozen() && false {', COPYT),
 (COPY_SRC, 'if let Some(u) = meta.unavailable.first() {', 'if let Some(u) = meta.unavailable.first().filter(|_| false) {', COPYT),
 (COPY_SRC, "o.len() > max_object(log2)", "o.len() > max_object(log2) + 100", COPYT),
 (TARGET_SRC, "            Ok(_) => Err(Error::already_exists(Named::Store)),", "            Ok(_) => Ok(()),", COPYT),
 (COPY_SRC, '                .find(|&id| still(id))', '                .find(|&id| still(id) && false)', COPYT),
 (TARGET_SRC, "    let lock = platform.lock_exclusive(&file).map_err(|raw| {", "    let lock = platform.lock_shared(&file).map_err(|raw| {", COPYT),
 (TARGET_SRC, "        match platform.rename_noreplace(&self.dir, &self.temp, &self.final_name, &file) {", "        match platform.rename_replace(&self.dir, &self.temp, &self.final_name, &file) {", COPYT),
 (TARGET_SRC, "            Err(raw) if is_not_found(raw) => Ok(()),\n            Err(raw) => Err(io(Op::Open, raw)),", "            Err(_) => Ok(()),", COPYT),
 (COPY_SRC, "if dst.report().block_size != block {", "if dst.report().block_size != block && false {", COPYT),
 (COPY_SRC, "if f.kind != RegionKind::Slot && f.data_size % self.block() != 0 {", "if f.kind != RegionKind::Slot && f.data_size % self.block() != 0 && false {", COPYT),
 ('crates/store-io-engine/src/open.rs', '            Found::V1(_) if !read_only => {', '            Found::V1(_) if !read_only && false => {', F1T),
 ('crates/store-io-engine/src/create.rs', '    placed\n        && (torn', '    (placed || true)\n        && (torn', F2),
 ('crates/store-io-engine/src/create.rs', '        return torn && at == 0;', '        return torn;', F2),
 ('crates/store-io-engine/src/create.rs', '        || u64_at(64) != at\n', '', F2),
 ('crates/store-io-engine/src/create.rs', '        || b[76] != 0\n', '', F2),
 ('crates/store-io-engine/src/create.rs', 'let placed = (crate::layout::MIN_LOG2_BLOCK..=crate::layout::MAX_LOG2_BLOCK).any(', 'let placed = (crate::layout::MIN_LOG2_BLOCK..=crate::layout::MIN_LOG2_BLOCK).any(', F2),
 ('crates/store-io-engine/src/store.rs', '            container_format: store_io_format::slot::FORMAT_2,', '            container_format: store_io_format::slot::FORMAT_1,', F1T),
 ('crates/store-io-engine/src/provision2.rs', 'let data_size = if slot || (data_size == 0 && copied.is_some()) {', 'let data_size = if slot || (data_size == 0 && copied.is_some() && false) {', COPYT),
 ('crates/store-io-sim/src/world.rs', '        if d.entries.contains_key(to) {\n            return Err(EEXIST);', '        if d.entries.contains_key(to) && false {\n            return Err(EEXIST);', COPYT),
 (COPY_SRC, "            dst[done..done + n].copy_from_slice(&self.current[self.used..self.used + n]);", "            dst[done..done + n].fill(0);", COPYT),
 (COPY_SRC, "                            if v.try_reserve_exact(part.len()).is_err() {", "                            if v.try_reserve_exact(part.len()).is_err() || true {", COPYT),
 ('crates/store-io-engine/src/provision2.rs', '            extent_count: pl.extents.len() as u16,\n            region_generation: pl.generation.get(),', '            extent_count: pl.extents.len() as u16,\n            region_generation: 1,', COPYT),
 ('crates/store-io-engine/src/provision2.rs', '            generation: pl.generation,', '            generation: Generation::FIRST,', COPYT),
 ('crates/store-io-engine/src/provision2.rs', '            Some(c) => (c.fill, c.fill_key),', '            Some(c) => (c.fill, if c.fill_key == [0; 16] { random_uuid() } else { random_uuid() }),', COPYT),
 ('crates/store-io-engine/src/provision2.rs', 'let tag = copied.map_or_else(|| from.as_ref().map_or(0, |r| r.tag()), |c| c.tag);', 'let tag = copied.map_or_else(|| from.as_ref().map_or(0, |r| r.tag()), |c| c.tag & 0);', COPYT),
 (REPAIR_SRC, "id: RegionId) -> Result<(), Error> {\n        self.ready()?;", "id: RegionId) -> Result<(), Error> {", F2REP),
 (REPAIR_SRC, '        let ctx = ErrorContext::new(Some(id), None);\n        if inner.layout.format != store_io_format::slot::FORMAT_2 {', '        let ctx = ErrorContext::new(Some(id), None);\n        if inner.layout.format != store_io_format::slot::FORMAT_2 && false {', F2REP),
 (REPAIR_SRC, "        if inner.frozen.load(std::sync::atomic::Ordering::Acquire) {", "        if inner.frozen.load(std::sync::atomic::Ordering::Acquire) && false {", F2REP),
 (REPAIR_SRC, "        if let Some(span) = hold.span {", "        if let Some(span) = hold.span.filter(|_| false) {", F2REP),
 (REPAIR_SRC, "        if let Some(usage) = hold.usage {", "        if let Some(usage) = hold.usage.filter(|_| false) {", F2REP),
 (REPAIR_SRC, "        if let Some(name) = &hold.name {", "        if let Some(name) = hold.name.as_ref().filter(|_| false) {", F2REP),
 (REPAIR_SRC, "        v2.cut_short = v2.holds.iter().any(|h| h.short);", "        v2.cut_short = v2.cut_short || v2.holds.iter().any(|h| h.short);", F2REP),
 (REPAIR_SRC, "                region: meta.unavailable.remove(i),", "                region: meta.unavailable[i].clone(),", F2REP),
 (REPAIR_SRC, "        meta.repairs.push(record);", "        let _ = record;", F2REP),
 (REPAIR_SRC, "\n        v2.rebuild_free(len);", "\n        let _ = len;", F2REP),
 (REPAIR_SRC, "        v2.cut_short = v2.holds.iter().any(|h| h.short);", "        v2.cut_short = v2.holds.iter().any(|h| h.short && false);", F2REP),
 (REPAIR_SRC, "            if let Some(region) = crate::repair::would_lift(self, v2, id.get()) {", "            if let Some(region) = crate::repair::would_lift(self, v2, id.get()).filter(|_| false) {", F2REP),
 ('crates/store-io-engine/src/lifecycle2.rs', "            .and_then(|v2| crate::repair::would_lift(self, v2, id))", "            .and_then(|v2| crate::repair::would_lift(self, v2, id).filter(|_| false))", F2REP),
 (REPAIR_SRC, "    if !demoted && !superseded {", "    if !demoted || !superseded {", F2REP),
 (REPAIR_SRC, "            (*demoted && !(s.overlapped || s.renamed)) || (*superseded && !s.superseded)", "            (*demoted && !(s.overlapped || s.renamed)) || (*superseded && !s.superseded && false)", F2REP),
 (REPAIR_SRC, "            (*demoted && !(s.overlapped || s.renamed)) || (*superseded && !s.superseded)", "            (*demoted && !(s.overlapped || s.renamed) && false) || (*superseded && !s.superseded)", F2REP),
 (REPAIR_SRC, "            (*demoted && !(s.overlapped || s.renamed)) || (*superseded && !s.superseded)", "            (*demoted && !s.overlapped) || (*superseded && !s.superseded)", F2REP),
 (REPAIR_SRC, "        .filter(|h| h.id() != removing && h.demoted.is_none())", "        .filter(|h| h.demoted.is_none())", F2REP),
 (REPAIR_SRC, "    for r in live.iter().filter(|r| r.id.get() != removing) {", "    for r in live.iter() {", F2REP),
 ('crates/store-io-engine/src/open2.rs', "                bad_entries.push((seq, span, entry_name));", "                bad_entries.push((seq, span, entry_name.filter(|_| false)));", F2REP),
 ('crates/store-io-engine/src/open2.rs', "                    demoted: None,\n                    entry_name,\n", "                    demoted: None,\n                    entry_name: entry_name.filter(|_| false),\n", F2REP),
 ('crates/store-io-engine/src/open2.rs', "                entry_name: Some(e.name),", "                entry_name: Some(e.name).filter(|_| false),", F2REP),
 ('crates/store-io-engine/src/open2.rs', "                (Err(_), None) => vec![(e.span_start, e.span_end - e.span_start)],", "                (Err(_), None) => Vec::new(),", F2REP),
 ('crates/store-io-engine/src/footprint.rs', "            .filter_map(|x| x.name.map(|n| (n, x.seq))),", "            .filter_map(|x| x.name.map(|n| (n, x.seq)).filter(|_| false)),", F2REP),
 ('crates/store-io-engine/src/open2.rs', "                    if usize::from(view.header.extent_count) >= committed {", "                    if usize::from(view.header.extent_count) >= committed || true {", F2REP),
 (REPAIR_SRC, "        let mut f = vec![(r.header_at[0], block), (r.header_at[1], block)];", "        let mut f = vec![(r.header_at[0], 0 * block), (r.header_at[1], 0)];", F2REP),
 ('crates/store-io-engine/src/open2.rs', "                if let Ok(view) = decode_region_header(bytes, layout.log2_block, u64::MAX) {", "                if let Ok(view) = decode_region_header(bytes, layout.log2_block, container_len) {", F2REP),
 (V2, "        if pair > 0 && (decode_lost || pages[pair - 1].ahead().next().is_some()) {", "        if pair > 0 && (decode_lost || pages[pair - 1].ahead().next().is_some() && false) {", F2REP),
 (V2, "        .find(|e| ahead.contains(&(e.seq, e.footprint_seq)))", "        .find(|e| ahead.contains(&(e.seq, e.footprint_seq)) && false)", F2REP),
 ('crates/store-io-engine/src/provision2.rs', "                        && page.ahead().next().is_none()", "                        && (page.ahead().next().is_none() || true)", F2REP),
 ('crates/store-io-engine/src/open2.rs', "                    .then(|| (e.tag, e.data_size, e.capacity.saturating_add(2 * block))),", "                    .then(|| (e.tag, e.data_size, 0)),", F2REP),
 # accept_page_rollback (v0.5 E6 C3).
 (REPAIR_SRC, "pages: &[u32]) -> Result<(), Error> {\n        self.ready()?;", "pages: &[u32]) -> Result<(), Error> {", F2REP),
 (REPAIR_SRC, "        let inner = &self.inner;\n        if inner.layout.format != store_io_format::slot::FORMAT_2 {", "        let inner = &self.inner;\n        if inner.layout.format != store_io_format::slot::FORMAT_2 && false {", F2REP),
 (REPAIR_SRC, "                        NotWrittenCause::OutOfBounds,", "                        NotWrittenCause::NotReady,", F2REP),
 (REPAIR_SRC, "                    Standing::Confirmed => continue,", "                    Standing::Confirmed => {}", F2REP),
 (REPAIR_SRC, "                    Standing::Unconfirmed => {}\n                    Standing::Lost | Standing::Refused => {", "                    Standing::Unconfirmed | Standing::Lost => {}\n                    Standing::Refused => {", F2REP),
 (REPAIR_SRC, "                if let Some((seq, _)) = pg.ahead().next() {", "                if let Some((seq, _)) = pg.ahead().next().filter(|_| false) {", F2REP),
 (REPAIR_SRC, 'Some(RegionId::from_raw((u64::from(page) << 32) | u64::from(seq))),', 'Some(RegionId::from_raw(u64::from(seq))),', F2REP),
 (REPAIR_SRC, "                if let Some(i) = v2.allocated.iter().position(|a| a == range) {", "                if let Some(i) = v2.allocated.iter().position(|a| a == range).filter(|_| false) {", F2B),
 (REPAIR_SRC, "                .filter(|(at, _, _)| *at == p)", "                .filter(|(at, _, _)| *at == p || true)", F2B),
 (REPAIR_SRC, "            v2.rebuild_free(len);", "            let _ = len;", F2B),
 (REPAIR_SRC, "                .filter(|r| !r.superseded && !r.foreign)", "                .filter(|r| !r.foreign)", F2REP),
 (REPAIR_SRC, "                .filter(|r| !r.superseded && !r.foreign)", "                .filter(|r| !r.superseded)", F2REP),
 (REPAIR_SRC, "                r.read_only\n                    .store(false, std::sync::atomic::Ordering::Release);\n            }\n            inner", "                r.read_only\n                    .store(true, std::sync::atomic::Ordering::Release);\n            }\n            inner", F2REP),
 (REPAIR_SRC, "        if v2.pages.iter().all(|pg| pg.standing == Standing::Confirmed) {\n            for r in inner", "        if v2.pages.iter().all(|pg| pg.standing == Standing::Confirmed) || true {\n            for r in inner", F2REP),
 (REPAIR_SRC, "        if v2.pages.iter().all(|pg| pg.standing == Standing::Confirmed) {\n            for r in inner", "        if v2.pages.iter().all(|pg| pg.standing == Standing::Confirmed) && false {\n            for r in inner", F2REP),
 (REPAIR_SRC, "                if !todo.iter().any(|&(_, at)| at == p) {", "                if true {", F2REP),
 (REPAIR_SRC, '                                None,\n                                Some(crate::v2::page_range(&inner.layout, page)),', '                                None,\n                                None,', F2REP),
 (V2, '            domain.poison(store_io_core::error::FirstCause::new(\n                Some(store_io_core::error::Op::Read),', '            let _ = core::convert::identity(store_io_core::error::FirstCause::new(\n                Some(store_io_core::error::Op::Read),', F2REP),
 (V2, "        end: a.max(b) + (1u64 << layout.log2_table),", "        end: a.max(b),", F2REP),
 (REPAIR_SRC, "            meta.repairs.push(Repair::PageAccepted { page });", "            let _ = page;", F2REP),
 (V2, "    let mut next = plan_next(&page.pair, &payload, og)?;\n    next.meta_seq = meta_seq;", "    let mut next = plan_next(&page.pair, &payload, og)?;\n    next.meta_seq = meta_seq - 1;", F2REP),
 (V2, "            page.pair = back;\n            page.standing = Standing::Confirmed;", "            page.pair = back;", F2REP),
 ('crates/store-io-engine/src/open2.rs', "            foreign: !writable,", "            foreign: false,", F2REP),
 # The twin trace (D-130).
 (V2, "        if back.twin {", "        if true {", F2REP),
 (V2, "                    if standing == Standing::Unconfirmed || page.pair.possibly_accepted() {", "                    if page.pair.possibly_accepted() {", F2REP),
 (V2, "                    if standing == Standing::Unconfirmed || page.pair.possibly_accepted() {", "                    if standing == Standing::Unconfirmed {", F2REP),
 (V2, "            h.next_seq = h.next_seq.saturating_add(SEQ_MARGIN);", "            h.next_seq = h.next_seq.saturating_add(SEQ_MARGIN * 0);", F2REP),
 ('crates/store-io-engine/src/slots.rs', "    let twin = same(a.payload.as_deref(), b.payload.as_deref());", "    let twin = false;", F2REP),
 ('crates/store-io-engine/src/slots.rs', "    let twin = same(a.payload.as_deref(), b.payload.as_deref());", "    let twin = a.payload.is_some() && b.payload.is_some();", F2REP),
 ('crates/store-io-engine/src/slots.rs', "    let twin = both\n", "    let twin = false && both\n", F2REP),
 ('crates/store-io-engine/src/open2.rs', "            || (!settled && v2.pages[c.page].pair.possibly_accepted())", "            || (!settled && v2.pages[c.page].pair.possibly_accepted() && false)", F2REP),
 ('crates/store-io-engine/src/open2.rs', "            || (!settled && v2.pages[c.page].pair.possibly_accepted())", "            || ((!settled || true) && v2.pages[c.page].pair.possibly_accepted())", F2REP),
 ('crates/store-io-engine/src/open2.rs', "    let settled = v2.pages.iter().all(|p| p.standing == Standing::Confirmed);", "    let settled = v2.pages.iter().all(|p| p.standing != Standing::Unconfirmed);", F2REP),
 ('crates/store-io-engine/src/slots.rs', "        self.twin || !matches!(other, SlotStatus::Valid(_) | SlotStatus::Blank)", "        self.twin || (!matches!(other, SlotStatus::Valid(_) | SlotStatus::Blank) && false)", F2REP),
 ('crates/store-io-engine/src/slots.rs', "        self.twin || !matches!(other, SlotStatus::Valid(_) | SlotStatus::Blank)", "        !matches!(other, SlotStatus::Valid(_) | SlotStatus::Blank)", F2REP),
 ('crates/store-io-engine/src/open2.rs', "                    stale_extra.push((c.page, c.id, range));", "                    stale_extra.clear();\n                    let _ = range;", F2B),
 # copy_store accept_stale_pages (v0.5 E6 C4).
 (COPY_SRC, '    let plan = src.copy_plan(opts.accept_stale_pages, opts.accept_older)?;', '    let plan = src.copy_plan(false, opts.accept_older)?;', COPYS),
 (COPY_SRC, '    let plan = src.copy_plan(opts.accept_stale_pages, opts.accept_older)?;', '    let plan = src.copy_plan(true, opts.accept_older)?;', COPYT),
 (COPY_SRC, "        if v2.pages.get(page)?.standing != Standing::Unconfirmed {", "        if v2.pages.get(page)?.standing == Standing::Lost {", COPYS),
 (COPY_SRC, "            if !others.any(|o| overlaps(extra, o)) {", "            if true || !others.any(|o| overlaps(extra, o)) {", COPYS),
 (COPY_SRC, "            if !others.any(|o| overlaps(extra, o)) {", "            if false && !others.any(|o| overlaps(extra, o)) {", COPYS),
 (COPY_SRC, ".chain(o.header_at.iter().map(|&h| (h, block)))", ".chain(o.header_at.iter().map(|&h| (h, block)).filter(|_| false))", COPYS),
 (COPY_SRC, ".chain(v2.holds.iter().filter_map(|h| h.span))", ".chain(v2.holds.iter().filter_map(|h| h.span).filter(|_| false))", COPYS),
 (COPY_SRC, ".chain(v2.holds.iter().flat_map(|h| h.own.iter().copied()))", ".chain(v2.holds.iter().flat_map(|h| h.own.iter().copied()).filter(|_| false))", COPYS),
 (COPY_SRC, ".chain(core::iter::once((0, self.inner.layout.data_start())))", ".chain(core::iter::once((0, self.inner.layout.data_start())).filter(|_| false))", COPYS),
 (COPY_SRC, "        if let Some(extra) = extra.filter(|_| !lost) {", "        if let Some(extra) = extra.filter(|_| !lost || true) {", COPYS),
 (COPY_SRC, "            offset += piece.len() as u64;\n            at += piece.len() as u64;", "            offset += 0 * piece.len() as u64;\n            at += piece.len() as u64;", COPY_UNIT_T),
 (COPY_SRC, "                    src.read_raw(&f.source, at, file + done, &mut buf[..n], reading)?;", "                    src.read_raw(&f.source, at, file, &mut buf[..n], reading)?;", COPYS),
 (COPY_SRC, ".filter(|e| e.1 != r.id.get())", ".filter(|_| false)", COPYS),
 (COPY_SRC, "a < b + m && b < a + n;", "a < b + m && n > 0;", COPYS),
 (COPY_SRC, "a < b + m && b < a + n;", "b < a + n && m > 0;", COPYS),
 (COPY_SRC, "        let full = if matches!(r.kind, RegionKind::Slot | RegionKind::Shadow) {", "        let full = if false {", COPYS),
 (COPY_SRC, "                    len: *recorded,\n", "                    len: *recorded + 1,\n", COPYS),
 (COPY_SRC, "            superseded.push(f.name.clone());", "            superseded.truncate(0);", COPYS),
 (COPY_SRC, '            omitted = Self::omitted_for_copy(&meta);', '            omitted = Self::omitted_for_copy(&meta).into_iter().filter(|_| false).collect();', COPYS),
 (COPY_SRC, 'Standing::Lost | Standing::Refused => lost_pages.push(i as u32),', 'Standing::Lost | Standing::Refused => lost_pages.truncate(0),', COPYS),
 (COPY_SRC, 'Standing::Unconfirmed => stale_pages.push(i as u32),', 'Standing::Unconfirmed => stale_pages.truncate(0),', COPYS),
 (COPY_SRC, '            superseded: r.superseded || Self::at_risk(meta, r),', '            superseded: r.superseded || (Self::at_risk(meta, r) && false),', COPYS),
 (COPY_SRC, "            (pg.standing == Standing::Unconfirmed || pg.pair.possibly_accepted())", "            (pg.standing == Standing::Unconfirmed || (pg.pair.possibly_accepted() && false))", COPYS),
 (COPY_SRC, "                    i != page && (o.standing", "                    (i != page || true) && (o.standing", COPYS),
 (COPY_SRC, "(o.standing != Standing::Confirmed || o.pair.possibly_accepted())", "(o.standing != Standing::Confirmed || (o.pair.possibly_accepted() && false))", COPYS),
 (COPY_SRC, "        if let Some((ranges, _)) = &f.full {", "        if let Some((ranges, _)) = f.full.as_ref().filter(|_| false) {", COPYS),
 # The inline fast path (G1 P1).
 (EXEC_SRC, "        self.core.table.busy();\n        let _idle = Idle(&self.core.table);\n        self.core.queue.perform(op)", "        let _idle = Idle(&self.core.table);\n        self.core.queue.perform(op)", INLINE),
 (EXEC_SRC, "        self.0.publish();", "        let _ = &self.0;", INLINE),
 (EXEC_SRC, "        let _idle = Idle(&self.core.table);\n        self.core.queue.perform(op)", "        let _ = Idle(&self.core.table);\n        self.core.queue.perform(op)", INLINE),
 (EXEC_SRC, "    if lane.done.is_empty() && lane.in_flight() == 0 && lane.core.queue.in_flight() == 0 {", "    if lane.in_flight() == 0 && lane.core.queue.in_flight() == 0 {", ["-p", "store-io-engine", "--lib", "exec::"]),
 (EXEC_SRC, "        self.core.table.live == 0 && self.done.is_empty() && self.core.queue.performs()\n", "        self.core.table.live == 0 && self.done.is_empty() && false\n", INLINE),
 (EXEC_SRC, "            return Ok(Ran::Done { buf, result });", "            return Ok(Ran::Done { buf, result: result.or(Ok(0)) });", INLINE),
 (EXEC_SRC, "                            (Ok(n), Some(buf)) if n == buf.len() => src.recycle(buf),\n                            (result, _) => failure = Some(result.err()),", "                            (Ok(_), Some(buf)) => src.recycle(buf),\n                            (result, _) => failure = Some(result.err()),", INLINE),
 (EXEC_SRC, "                            (result, _) => failure = Some(result.err()),", "                            (_, _) => {}", INLINE),
 (EXEC_SRC, "            let op = if in_flight == 0 {\n                match lane.perform(op) {", "            let op = if false {\n                match lane.perform(op) {", INLINE),
 (EXEC_SRC, "                        if submitted == 0 {\n                            return Pumped::Refused(r.raw);\n                        }\n                        failure = Some(r.raw);\n                        break;", "                        if false {\n                            return Pumped::Refused(r.raw);\n                        }\n                        failure = Some(r.raw);\n                        break;", INLINE),
 (EXEC_SRC, "                        submitted += 1;\n                        obs.add(Counter::Writes, 1);\n                        obs.add(Counter::WriteBytes, bytes);\n                        match (result, buf) {", "                        obs.add(Counter::Writes, 1);\n                        obs.add(Counter::WriteBytes, bytes);\n                        match (result, buf) {", INLINE),
 ('crates/store-io-engine/src/optable.rs', "        self.mark.set(2 * seq + 1);", "        self.mark.set(2 * seq);", INLINE),
 ('crates/store-io-posix/src/queue.rs', "        self.pooled.is_none() && self.ready.is_empty()\n    }", "        self.pooled.is_none()\n    }", POSIX),
 ('crates/store-io-posix/src/queue.rs', "        self.pooled.is_none() && self.ready.is_empty()\n    }", "        false\n    }", POSIX),
 ('crates/store-io-posix/src/queue.rs', "        if self.uring.is_some() {\n            return false;\n        }\n        self.pooled", "        if false {\n            return false;\n        }\n        self.pooled", POSIX),
 ('crates/store-io-posix/src/queue.rs', "        if !self.performs() {\n            return Ok(Err(op));\n        }\n        Ok(Ok(check(op, PosixFile::raw)?.perform()))", "        if false {\n            return Ok(Err(op));\n        }\n        Ok(Ok(check(op, PosixFile::raw)?.perform()))", POSIX),
 # V6g: the borrowed-memory forms of the inline write and flush. The
 # posix `dsync` argument is not observable without tracing system calls.
 (EXEC_SRC, "        self.core.table.busy();\n        let _idle = Idle(&self.core.table);\n        self.core.queue.perform_write(", "        let _idle = Idle(&self.core.table);\n        self.core.queue.perform_write(", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "        let _idle = Idle(&self.core.table);\n        self.core.queue.perform_write(", "        let _ = Idle(&self.core.table);\n        self.core.queue.perform_write(", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "        self.core.table.busy();\n        let _idle = Idle(&self.core.table);\n        self.core.queue.perform_flush(", "        let _idle = Idle(&self.core.table);\n        self.core.queue.perform_flush(", INLINE),
 (EXEC_SRC, "        let _idle = Idle(&self.core.table);\n        self.core.queue.perform_flush(", "        let _ = Idle(&self.core.table);\n        self.core.queue.perform_flush(", INLINE),
 (IO_SRC, "                Ok(n) if n == lent => Pumped::All,", "                Ok(n) if n <= lent => Pumped::All,", INLINE),
 (IO_SRC, "            obs.add(Counter::Refused, 1);\n            Pumped::Refused(raw)", "            obs.add(Counter::Refused, 1);\n            Pumped::Failed(raw)", INLINE),
 (IO_SRC, "lane.perform_write(&self.inner.file, at, buf.as_slice(), dsync)", "lane.perform_write(&self.inner.file, at, buf.as_slice(), false)", ["-p", "store-io-engine", "--lib", "stats::"]),
 (IO_SRC, "            obs.add(Counter::Writes, 1);\n            obs.add(Counter::WriteBytes, padded as u64);", "            obs.add(Counter::WriteBytes, padded as u64);", DEPS_OBS),
 (IO_SRC, "            obs.add(Counter::WriteBytes, padded as u64);\n            match result {", "            obs.add(Counter::WriteBytes, padded as u64 / 2);\n            match result {", DEPS_OBS),
 (IO_SRC, "            obs.add(Counter::Refused, 1);\n            Pumped::Refused(raw)", "            Pumped::Refused(raw)", DEPS_OBS),
 ("crates/store-io-engine/src/store.rs", "        Performed::Done(result) => result.map(|_| ()).map_err(Some),", "        Performed::Done(_) => Ok(()),", INLINE),
 ("crates/store-io-engine/src/store.rs", "        Performed::Refused(raw) => Err(raw),", "        Performed::Refused(_) => Ok(()),", INLINE),
 (SIMP, "        dsync: bool,\n    ) -> Option<Performed> {\n        if !self.performs() || !lock(&self.world).lends() {", "        dsync: bool,\n    ) -> Option<Performed> {\n        if false {", MODEL),
 (SIMP, "    fn perform_flush(&mut self, file: &SimFile) -> Option<Performed> {\n        if !self.performs() || !lock(&self.world).lends() {", "    fn perform_flush(&mut self, file: &SimFile) -> Option<Performed> {\n        if false {", MODEL),
 (SIMP, "    } else if !aligned(&w, offset, data) {", "    } else if false {", MODEL),
 (SIMP, "        w.complete_write(file.id, offset, data, dsync)", "        w.complete_write(file.id, offset, data, dsync && false)", MODEL),
 (SIMP, "            return Some(Performed::Refused(raw));\n        }\n        Some(write_lent(", "            return Some(Performed::Refused(raw)).filter(|_| false);\n        }\n        Some(write_lent(", MODEL),
 (SIMP, "        if let Some(e) = w.submit_fails() {\n            return Performed::Refused(Some(e));", "        if let Some(e) = w.submit_fails().filter(|_| false) {\n            return Performed::Refused(Some(e));", MODEL),
 (SIMP, "            return Some(Performed::Refused(raw));\n        }\n        Some(flush_lent(", "            return Some(Performed::Refused(raw)).filter(|_| false);\n        }\n        Some(flush_lent(", MODEL),
 ("crates/store-io-sim/src/world.rs", "        self.dsync_writes += u64::from(dsync);", "        self.dsync_writes += 0;", INLINE),
 ("crates/store-io-posix/src/queue.rs", "        dsync: bool,\n    ) -> Option<Performed> {\n        if !self.performs() {", "        dsync: bool,\n    ) -> Option<Performed> {\n        if false {", ["-p", "store-io-posix", "--test", "inline"]),
 ("crates/store-io-posix/src/queue.rs", "    fn perform_flush(&mut self, file: &PosixFile) -> Option<Performed> {\n        if !self.performs() {", "    fn perform_flush(&mut self, file: &PosixFile) -> Option<Performed> {\n        if false {", ["-p", "store-io-posix", "--test", "inline"]),
 ("crates/store-io-posix/src/queue.rs", "    if !file.is_writable() {\n        return Performed::Refused(Some(sys::errno(libc::EBADF)));\n    }\n    let Ok(offset)", "    if false {\n        return Performed::Refused(Some(sys::errno(libc::EBADF)));\n    }\n    let Ok(offset)", ["-p", "store-io-posix", "--test", "inline"]),
 ("crates/store-io-posix/src/queue.rs", "    let Ok(offset) = libc::off_t::try_from(offset) else {\n        return Performed::Refused(", "    let Ok(offset) = libc::off_t::try_from(offset & (i64::MAX as u64)) else {\n        return Performed::Refused(", ["-p", "store-io-posix", "--test", "inline"]),
 ("crates/store-io-posix/src/queue.rs", "    if !file.is_writable() {\n        return Performed::Refused(Some(sys::errno(libc::EBADF)));\n    }\n    Performed::Done(sys::flush_data(", "    if false {\n        return Performed::Refused(Some(sys::errno(libc::EBADF)));\n    }\n    Performed::Done(sys::flush_data(", ["-p", "store-io-posix", "--test", "inline"]),
 # V6h (D-184): the platform's borrowed forms and the direct marks.
 # The macOS forms are the Linux ones (`queue::write_lent`); their
 # `dsync` argument is not observable, as above.
 (EXEC_SRC, "        self.mark.set(self.busy.wrapping_add(1));", "        self.mark.set(self.busy);", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "        if idle % 2 == 1 {\n            return None;\n        }", "        if false {\n            return None;\n        }", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "        let busy = idle.wrapping_add(1);", "        let busy = idle.wrapping_add(2);", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "        if !self.direct || slot >= self.flush_marks {", "        if !self.direct {", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "        if !self.direct || slot >= self.flush_marks {", "        if slot >= self.flush_marks {", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "        self.marks[2 * self.queues.len() + self.flush_marks + slot].claim()", "        self.marks[2 * self.queues.len() + self.flush_marks + slot + 1].claim()", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "        (2 * n..2 * n + f).contains(&i) || i >= 3 * n + f", "        (2 * n..2 * n + f).contains(&i)", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "        (2 * n..2 * n + f).contains(&i) || i >= 3 * n + f", "        i >= 3 * n + f", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "        self.direct = on;", "        self.direct = on && false;", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "(0..2 * (n + flush_marks))", "(0..2 * (n + flush_marks) - 1)", ["-p", "store-io-engine", "--lib", "stats::"]),
 ("crates/store-io-engine/src/store.rs", ".direct(platform.performs_inline())", ".direct(false)", ["-p", "store-io-engine", "--lib", "stats::"]),
 (IO_SRC, "            .then(|| queues.claim_write(thread_hint()))", "            .then(|| queues.claim_write(thread_hint()).filter(|_| false))", ["-p", "store-io-engine", "--lib", "stats::"]),
 (IO_SRC, "                match queues.claim_write(thread_hint()) {", "                match queues.claim_write(thread_hint()).filter(|_| false) {", ["-p", "store-io-engine", "--lib", "stats::"]),
 (IO_SRC, ".perform_write(&self.inner.file, at, bytes, self.inner.policy.dsync);", ".perform_write(&self.inner.file, at, bytes, false);", INLINE),
 (IO_SRC, "                if let Some(claim) = inner.queues.claim_flush(slot) {", "                if let Some(claim) = inner.queues.claim_flush(slot).filter(|_| false) {", ["-p", "store-io-engine", "--lib", "stats::"]),
 (IO_SRC, "                    return flushed(done.unwrap_or(Performed::Refused(None)));", "                    return flushed(done.map(|_| Performed::Done(Ok(0))).unwrap_or(Performed::Refused(None)));", INLINE),
 ("crates/store-io-engine/src/stats/mod.rs", "            let flush = inner.queues.is_flush_mark(i);", "            let flush = inner.queues.is_flush_mark(i) && i == usize::MAX;", ["-p", "store-io-engine", "--lib", "stats::"]),
 (SIMP, "    fn performs_inline(&self) -> bool {\n        let w = lock(&self.world);\n        w.config().inline && w.lends()", "    fn performs_inline(&self) -> bool {\n        let _w = lock(&self.world);\n        true", MODEL),
 (SIMP, "    ) -> Option<Performed> {\n        if !self.performs_inline() {", "    ) -> Option<Performed> {\n        if false {", MODEL),
 (SIMP, "    fn perform_flush(&self, file: &SimFile) -> Option<Performed> {\n        if !self.performs_inline() {", "    fn perform_flush(&self, file: &SimFile) -> Option<Performed> {\n        if false {", MODEL),
 (SIMP, "            return Some(Performed::Refused(Some(e)));\n        }\n        Some(write_lent(", "            return Some(Performed::Refused(Some(e))).filter(|_| false);\n        }\n        Some(write_lent(", MODEL),
 (SIMP, "            return Some(Performed::Refused(Some(e)));\n        }\n        Some(flush_lent(", "            return Some(Performed::Refused(Some(e))).filter(|_| false);\n        }\n        Some(flush_lent(", MODEL),
 (SIMP, "        probe();\n    }\n    step(world)", "        probe();\n    }\n    Ok(())", MODEL),
 ("crates/store-io-posix/src/lib.rs", "        fn performs_inline(&self) -> bool {\n            true", "        fn performs_inline(&self) -> bool {\n            false", ["-p", "store-io-posix", "--test", "inline"]),
 # V6i: the direct write slots (store-io-buf `Slots`). The claim's
 # Acquire and the release's Release are not observable on x86 or under
 # loom (the buffer bytes are plain memory), only by Miri's race detector
 # (CI's `cargo miri test -p store-io-buf`); the unused `+ align` of the
 # mapping only under Miri; a sensitive set's locking and dump exclusion
 # not at all (as the pool's).
 ("crates/store-io-buf/src/slots.rs", "        if count == 0 {", "        if false {", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/slots.rs", "        if !size.is_power_of_two() || size < align {", "        if size < align {", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/slots.rs", "        if !size.is_power_of_two() || size < align {", "        if !size.is_power_of_two() || size < align / 2 {", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/slots.rs", "    addr.next_multiple_of(align) - addr", "    addr.next_multiple_of(align.min(4096)) - addr", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/slots.rs", "        if idle % 2 == 1 {", "        if false {", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/slots.rs", "        let busy = idle.wrapping_add(1);", "        let busy = idle.wrapping_add(2);", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/slots.rs", "        let at = self.offset + i * self.size;", "        let at = self.offset;", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/slots.rs", "        (0..n).find_map(|k| self.claim((start + k) % n))", "        (0..1).find_map(|k| self.claim((start + k) % n))", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/slots.rs", "        let start = start % n;", "        let start = (start % n) & !1;", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/slots.rs", "        if len > self.slots.size {", "        if len >= self.slots.size {", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/slots.rs", "        if self.slots.sensitive {\n            wipe(", "        if false {\n            wipe(", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/slots.rs", "            mark.store(self.busy.wrapping_add(1), Ordering::Release);", "            mark.store(self.busy, Ordering::Release);", ["-p", "store-io-buf", "--lib", "slots::"]),
 ("crates/store-io-buf/src/pool.rs", "            self.inner.align,\n            self.inner.sensitive,\n", "            self.inner.align,\n            false,\n", ["-p", "store-io-buf", "--lib", "slots::"]),
 (EXEC_SRC, "        self.slots.as_ref()?.claim_from(hint)", "        self.slots.as_ref()?.claim_from(hint & 0)", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "            Some(k) if k < n => self.slots.as_ref().and_then(|s| s.mark(k)).unwrap_or(0),", "            Some(k) if k < n => 0,", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "            Some(_) => self.marks[i - n].get(),", "            Some(_) => self.marks[i - n - 1].get(),", ["-p", "store-io-engine", "--lib", "stats::"]),
 (IO_SRC, "        let via = match (padded <= queues.slot_size())", "        let via = match (padded < queues.slot_size())", ["-p", "store-io-engine", "--lib", "stats::"]),
 (IO_SRC, "                fill(slot.as_mut_capacity(), data, padded);\n", "", ["-p", "store-io-engine", "--lib", "stats::"]),
 (IO_SRC, "                let _fits = slot.set_len(padded);\n", "", ["-p", "store-io-engine", "--lib", "stats::"]),
 (IO_SRC, "                    Some(slot) => Via::Direct(slot, Some(buf)),", "                    Some(slot) => Via::Direct(slot, None),", ["-p", "store-io-engine", "--lib", "stats::"]),
 (EXEC_SRC, "        self.slots.as_ref().map_or(0, Slots::size)", "        self.slots.as_ref().map_or(0, |_| 0)", ["-p", "store-io-engine", "--lib", "stats::"]),
 (IO_SRC, ".map_or_else(|| slot.as_slice(), IoBuf::as_slice);", ".map_or_else(|| slot.as_slice(), |_| slot.as_slice());", ["-p", "store-io-engine", "--lib", "stats::"]),
 ("crates/store-io-engine/src/open.rs", "        if queues.is_direct() && !read_only {", "        if queues.is_direct() {", ["-p", "store-io-engine", "--lib", "stats::"]),
 ("crates/store-io-engine/src/open.rs", "            let size = WRITE_SLOT.max(pool.min_len());", "            let size = WRITE_SLOT.min(pool.min_len());", ["-p", "store-io-engine", "--lib", "stats::"]),
 ("crates/store-io-engine/src/open.rs", "        if queues.is_direct() && !read_only {", "        if queues.is_direct() && !read_only && false {", ["-p", "store-io-engine", "--lib", "stats::"]),
 # V6j: a write with no flags through pwrite(2), reads through pread(2)
 # (D-186). `flags == 0` to `false` is equivalent (every write through
 # pwritev2, only slower) and is not entered. Which writes carry RWF_DSYNC
 # (`dsync && !bdev` in `write_data`, `rw_flags` in the io_uring fallback)
 # is not observable without tracing system calls or cutting power (0.9's
 # power-cut certification).
 ('crates/store-io-posix/src/sys.rs', '    let n = if flags == 0 {', '    let n = if true {', POSIX),
 ('crates/store-io-posix/src/sys.rs', 'unsafe { libc::pwrite(fd, ptr.cast::<c_void>(), len, offset) }', 'unsafe { libc::pwrite(fd, ptr.cast::<c_void>(), len, 0) }', POSIX),
 ('crates/store-io-posix/src/sys.rs', 'let n = unsafe { libc::pread(fd, ptr.cast::<c_void>(), len, offset) };', 'let n = unsafe { libc::pread(fd, ptr.cast::<c_void>(), len, offset & !4095) };', POSIX),
 # V6l: a commit's activity mark judged due by a coarse clock (D-188).
 # The coarse clock's wiring (`open.rs` `with_coarse_clock`, the posix
 # platform's `coarse_clock`) is not observable but in time: without it
 # every commit reads the fine clock, as before.
 ('crates/store-io-engine/src/qos.rs', '            Kind::Unpaced => false,\n            Kind::Named | Kind::Unknown => {\n                let at', '            Kind::Unpaced => true,\n            Kind::Named | Kind::Unknown => {\n                let at', ENGINE),
 ('crates/store-io-engine/src/qos.rs', 'self.opts.commit_quiet_ns < COARSE_QUIET_NS', 'self.opts.commit_quiet_ns <= COARSE_QUIET_NS', ENGINE),
 ('crates/store-io-engine/src/qos.rs', '                    || at == 0\n', '                    || at == 1\n', ENGINE),
 ('crates/store-io-engine/src/qos.rs', '|| coarse >= at.saturating_add(COMMIT_STRIDE_NS)', '|| coarse > at.saturating_add(COMMIT_STRIDE_NS)', ENGINE),
 (DOMAIN_SRC, 'if !a.qos.commit_due(coarse()) {', 'if !a.qos.commit_due(coarse()) && false {', DOMAIN_ALL),
 ('crates/store-io-engine/src/qos.rs', '                self.opts.autotune\n                    || self.opts.commit_quiet_ns', '                false\n                    || self.opts.commit_quiet_ns', ENGINE),
 ('crates/store-io-engine/src/qos.rs', '                    || self.scope.has_unknown()\n', '                    || false\n', ENGINE),
 (DOMAIN_SRC, '            a.coarse = coarse;', '            a.coarse = coarse.filter(|_| false);', DOMAIN_ALL),
 ('crates/store-io-posix/src/sys.rs', '    monotonic_coarse_ns() / 1_000_000\n', '    monotonic_coarse_ns() / 1_000\n', POSIX),
 ('crates/store-io-posix/src/sys.rs', 'libc::CLOCK_MONOTONIC_COARSE, ts.as_mut_ptr()', 'libc::CLOCK_REALTIME_COARSE, ts.as_mut_ptr()', POSIX),
 # V6n (D-190): FileSink's region files synced in batches.
 (FILE_SINK_SRC, '        if self.unsynced.len() >= batch {', '        if self.unsynced.len() > batch {', FILE_SINK_T),
 (FILE_SINK_SRC, '            0 => SYNC_BATCH,', '            0 => SYNC_BATCH.min(1),', FILE_SINK_T),
 (FILE_SINK_SRC, '        self.sync_regions()?;\n        let facts = &header.facts;', '        let facts = &header.facts;', FILE_SINK_T),
 (FILE_SINK_SRC, '        if self.unsynced.is_empty() {\n            return Ok(());', '        if self.unsynced.is_empty() && false {\n            return Ok(());', FILE_SINK_T),
 (FILE_SINK_SRC, '                c.region_ended_at(self.id, at);', '                let _ = (c, at);', FILE_SINK_T),
 (FILE_SINK_SRC, '        let at = self.call.as_ref().map(|c| c.current_region());', '        let at = self.call.as_ref().map(|c| c.current_region() + 1);', FILE_SINK_T),
 (FILE_SINK_SRC, '            self.platform\n                .flush_all(f)\n                .map_err(|raw| io(Op::FlushAll, raw))?;', '            let _ = f;', FILE_SINK_T),
 (CALL_SRC, '                if d > index {', '                if d > index + 1 {', FILE_SINK_T),
 (FILE_SINK_SRC, '            n => n.min(MAX_SYNC_BATCH),', '            n => n.max(MAX_SYNC_BATCH.min(1)),', FILE_SINK_T),
 (FILE_SINK_SRC, '        if self.unsynced.is_empty() {\n            return Ok(());\n        }\n        for (f, _) in &self.unsynced {', '        if self.unsynced.is_empty() {\n            return Ok(());\n        }\n        for (_, at) in &self.unsynced {\n            if let (Some(c), Some(at)) = (&self.call, *at) {\n                c.region_ended_at(self.id, at);\n            }\n        }\n        for (f, _) in &self.unsynced {', FILE_SINK_T),
 (CALL_SRC, '        self.ended.borrow().iter().copied().min()', '        self.ended.borrow().iter().copied().max()', FILE_SINK_T),
 (EXPORT_SRC, '.map(|a| call.base(n + 1).unwrap_or(report.bytes).saturating_sub(a));', '.map(|a| call.base(n + 1).unwrap_or(0).saturating_sub(a));', FILE_SINK_T),
 # Inline tests without lent bytes (World::set_lending): a queue that
 # performs only operations built, and the platform performing nothing.
 (SIMP, '        dsync: bool,\n    ) -> Option<Performed> {\n        if !self.performs() || !lock(&self.world).lends() {', '        dsync: bool,\n    ) -> Option<Performed> {\n        if !self.performs() {', INLINE),
 (SIMP, '    fn perform_flush(&mut self, file: &SimFile) -> Option<Performed> {\n        if !self.performs() || !lock(&self.world).lends() {', '    fn perform_flush(&mut self, file: &SimFile) -> Option<Performed> {\n        if !self.performs() {', INLINE),
 (SIMP, '        w.config().inline && w.lends()', '        w.config().inline', INLINE),
 (SIMW, '        assert!(self.queues == 0, "set_lending before any queue is made");\n', '', INLINE),
 (SIMP, '        w.lent_performs += 1;\n        if let Some(e) = w.submit_fails() {', '        w.lent_performs += 0;\n        if let Some(e) = w.submit_fails() {', INLINE),
 (SIMP, '        w.lent_performs += 1;\n        if let Err(e) = file.check(&w, true) {', '        w.lent_performs += 0;\n        if let Err(e) = file.check(&w, true) {', INLINE),
 # E7 C1: each cached write's exact fate (kept whole, torn at whole
 # blocks and never past its end, lost, lost past the list); its length
 # in blocks; the step probe before each step that can change a crash
 (SIMW, '            Some(Fate::Kept) => w.data.len(),', '            Some(Fate::Kept) => 0,', MODEL),
 (SIMW, '            Some(Fate::Torn(n)) => n.saturating_mul(lb).min(w.data.len()),', '            Some(Fate::Torn(_)) => w.data.len(),', MODEL),
 (SIMW, '            Some(Fate::Torn(n)) => n.saturating_mul(lb).min(w.data.len()),', '            Some(Fate::Torn(n)) => (*n).min(w.data.len()),', MODEL),
 (SIMW, '            Some(Fate::Lost) | None => 0,', '            Some(Fate::Lost) | None => w.data.len(),', MODEL),
 (SIMW, '            .iter()\n            .map(|w| (w.file, w.offset, w.data.len().div_ceil(lb)))', '            .iter()\n            .map(|w| (w.file, w.offset, w.data.len().div_ceil(lb) & 1))', MODEL),
 (SIMW, '            .iter()\n            .map(|w| (w.file, w.offset, w.data.len().div_ceil(lb)))', '            .iter()\n            .map(|w| (w.file, 0, w.data.len().div_ceil(lb)))', MODEL),
 (SIMW, '        for f in self.files.values_mut() {\n            f.durable_len = f.visible.len() as u64;\n        }\n        for d in self.dirs.values_mut() {\n            d.durable = d.entries.clone();\n        }', '        for d in self.dirs.values_mut() {\n            d.durable = d.entries.clone();\n        }', MODEL),
 (SIMW, '            f.durable_len = f.visible.len() as u64;\n        }\n        for d in self.dirs.values_mut() {\n            d.durable = d.entries.clone();\n        }', '            f.durable_len = f.visible.len() as u64;\n        }', MODEL),
 (SIMP, '        enter(&self.world).map_err(Some)?;', '        let _ = enter(&self.world);', MODEL),
 (SIMP, '        step(&self.world)?;\n        let mut w = lock(&self.world);\n        dir.check(&w)?;\n        let id = w.create_file(', '        let mut w = lock(&self.world);\n        dir.check(&w)?;\n        let id = w.create_file(', MODEL),
 (SIMP, '        if create {\n            step(&self.world)?;\n        }', '        if create && false {\n            step(&self.world)?;\n        }', MODEL),
 (SIMP, '    if cut {\n        w.cut_power();\n    }', '    if cut && false {\n        w.cut_power();\n    }', MODEL),
 (SIMW, '        self.powered_off = true;', '        self.powered_off = false;', MODEL),
 (SIMP, '            } else if w.powered_off() || w.handle_lost(file, opened) {\n                Err(EIO)\n            } else if !aligned(w, offset, buf.as_slice()) {\n                w.count_misaligned_read();', '            } else if w.handle_lost(file, opened) {\n                Err(EIO)\n            } else if !aligned(w, offset, buf.as_slice()) {\n                w.count_misaligned_read();', MODEL),
 (SIMP, '            } else if w.powered_off() || w.handle_lost(file, opened) {\n                Err(EIO)\n            } else {\n                w.complete_flush(file, cover)', '            } else if w.handle_lost(file, opened) {\n                Err(EIO)\n            } else {\n                w.complete_flush(file, cover)', MODEL),
 (SIMW, '    mark(\n        &mut f.holes,\n        before.get(&id).copied().unwrap_or(0),\n        f.durable_len,\n    );', '    let _ = before.get(&id);', MODEL),
 (SIMW, '        unmark(&mut f.holes, s, e.min(f.durable_len));', '        let _ = (s, e);', MODEL),
 (SIMP, '            } else if w.powered_off() || w.handle_lost(file, opened) {\n                Err(EIO)\n            } else if !aligned(w, offset, buf.as_slice()) {\n                Err(EINVAL)', '            } else if w.handle_lost(file, opened) {\n                Err(EIO)\n            } else if !aligned(w, offset, buf.as_slice()) {\n                Err(EINVAL)', MODEL),
 (SIMW, '        self.powered_off = false;\n        self.epoch += 1;', '        self.epoch += 1;', MODEL),
 (SIMP, '        step(&self.world)?;\n        let mut w = lock(&self.world);\n        dir.check(&w)?;\n        w.replace_rename(&dir.path', '        let mut w = lock(&self.world);\n        dir.check(&w)?;\n        w.replace_rename(&dir.path', MODEL),
 (SIMP, '        step(&self.world)?;\n        let mut w = lock(&self.world);\n        dir.check(&w)?;\n        w.rename_noreplace(', '        let mut w = lock(&self.world);\n        dir.check(&w)?;\n        w.rename_noreplace(', MODEL),
 (SIMP, '        step(&self.world)?;\n        let mut w = lock(&self.world);\n        dir.check(&w)?;\n        w.unlink(', '        let mut w = lock(&self.world);\n        dir.check(&w)?;\n        w.unlink(', MODEL),
 (SIMP, '        step(&self.world)?;\n        let mut w = lock(&self.world);\n        dir.check(&w)?;\n        w.sync_dir(', '        let mut w = lock(&self.world);\n        dir.check(&w)?;\n        w.sync_dir(', MODEL),
 (SIMP, '        step(&self.world)?;\n        let mut w = lock(&self.world);\n        file.check(&w, true)?;\n        w.allocate(file.id, len)', '        let mut w = lock(&self.world);\n        file.check(&w, true)?;\n        w.allocate(file.id, len)', MODEL),
 (SIMP, '        step(&self.world)?;\n        let mut w = lock(&self.world);\n        file.check(&w, true)?;\n        w.set_len(', '        let mut w = lock(&self.world);\n        file.check(&w, true)?;\n        w.set_len(', MODEL),
 (SIMP, '        step(&self.world)?;\n        let mut w = lock(&self.world);\n        file.check(&w, true)?;\n        // A deallocation', '        let mut w = lock(&self.world);\n        file.check(&w, true)?;\n        // A deallocation', MODEL),
 (SIMP, '        step(&self.world)?;\n        let mut w = lock(&self.world);\n        file.check(&w, true)?;\n        w.allocate_range(', '        let mut w = lock(&self.world);\n        file.check(&w, true)?;\n        w.allocate_range(', MODEL),
 (SIMP, '        step(&self.world)?;\n        let mut w = lock(&self.world);\n        file.check(&w, true)?;\n        w.flush_all(', '        let mut w = lock(&self.world);\n        file.check(&w, true)?;\n        w.flush_all(', MODEL),
 # E7 C3: a killed process's locks released and handles dead, its cache kept
 (SIMW, '    pub fn kill(&mut self) {\n        self.locks.clear();\n        self.epoch += 1;', '    pub fn kill(&mut self) {\n        self.epoch += 1;', MODEL),
 (SIMW, '    pub fn kill(&mut self) {\n        self.locks.clear();\n        self.epoch += 1;', '    pub fn kill(&mut self) {\n        self.locks.clear();', MODEL),
 (SIMW, '    pub fn restore_power(&mut self) {\n        self.powered_off = false;', '    pub fn restore_power(&mut self) {\n        self.powered_off = true;', MODEL),
 # SIM devices (V2b): a flush covers its own file; a lost device fails
 # its handles; each device its kind, volume and placement.
 (SIMW, '        w.seq <= cover\n            && (w.file == file\n                || (self.cfg.share_flushes && self.device_of(w.file) == self.device_of(file)))', '        w.seq <= cover\n            && (w.file == file\n                || true)', MODEL),
 (SIMW, '        w.seq <= cover\n            && (w.file == file\n                || (self.cfg.share_flushes && self.device_of(w.file) == self.device_of(file)))', '        w.seq <= cover\n            && (w.file == file)', MODEL),
 (SIMP, '        } else if w.handle_lost(self.id, self.opened) {\n            Err(EIO)\n        } else {', '        } else if w.handle_lost(self.id, self.opened) && false {\n            Err(EIO)\n        } else {', MODEL),
 (SIMP, '            } else if w.powered_off() || w.handle_lost(file, opened) {\n                Err(EIO)\n            } else if !aligned(w, offset, buf.as_slice()) {\n                Err(EINVAL)', '            } else if w.powered_off() || w.handle_lost(file, opened) && false {\n                Err(EIO)\n            } else if !aligned(w, offset, buf.as_slice()) {\n                Err(EINVAL)', MODEL),
 (SIMW, '            || (self.device_config(file).kind == DeviceKind::PowerSafe', '            || (self.cfg.device == DeviceKind::PowerSafe', MODEL),
 (SIMW, '            .partition(|w| device(self, w.file) == d);', '            .partition(|w| device(self, w.file) == d || true);', MODEL),
 (SIMW, '        self.lost_through[d] = self.opens;', '        self.lost_through[d] = 0;', MODEL),
 (SIMW, '        (self.id << 16) | self.device_of(file) as u64', '        (self.id & 0) | self.device_of(file) as u64', MODEL),
 (SIMW, '        dir.ancestors()\n            .find_map(', '        std::iter::once(dir)\n            .find_map(', MODEL),
 (SIMP, '        w.device_config(file.id)\n            .evidence', '        w.device_config(file.id & 0)\n            .evidence', MODEL),
 # E7 C3: the open drains a dead owner's cached writes before reading a slot
 ('crates/store-io-engine/src/open.rs', '            platform\n                .flush_all(&file)\n                .map_err(|e| Error::DurabilityUnknown {', '            Ok::<(), OsError>(())\n                .map_err(|e| Error::DurabilityUnknown {', CRASH_OPEN),
 # E7 C4: every candidate and damage reported, by slot (spec §9)
 (V2_SRC, '                SlotVerdict::OlderDamaged => SlotDamage::Older,', '                SlotVerdict::OlderDamaged => SlotDamage::Damage,', DAMAGE),
 (V2_SRC, '                SlotVerdict::InFlight if to_heal.is_some_and(|(h, _)| h == i) => {', '                SlotVerdict::InFlight if true => {', DAMAGE),
 (V2_SRC, '                SlotVerdict::Winner if lost_late => SlotDamage::Damage,', '                SlotVerdict::Winner if lost_late && false => SlotDamage::Damage,', DAMAGE),
 (V2_SRC, '            report.damaged_slots.push(DamagedSlot {\n                page,', '            let _ = std::convert::identity(DamagedSlot {\n                page,', DAMAGE),
 (V2_SRC, '        let page = i.checked_sub(1).map(|p| p as u32);', '        let page = i.checked_sub(1).map(|_| 0u32);', DAMAGE),
 (V2_SRC, '        for (slot_b, verdict) in [(false, v.a), (true, v.b)] {', '        for (slot_b, verdict) in [(true, v.a), (false, v.b)] {', DAMAGE),
 # E7 C6: a region cut short has its header judged alone (spec §9 step 4):
 # its own extents, not its span, supersede; its span clamped to the file
 # (the free map's end: placement); its usage not counted; growth refused
 # until it is repaired
 ('crates/store-io-engine/src/open2.rs', '        e.span_end.min(container_len)\n    } else {', '        e.span_end.max(container_len & 0)\n    } else {', ['-p', 'store-io-engine', '--test', 'unavailable', '--test', 'format2_repair']),
 ('crates/store-io-engine/src/open2.rs', '                Err(_) if short => raw\n                    .check(&EntryLimits {', '                Err(_) if false => raw\n                    .check(&EntryLimits {', ['-p', 'store-io-engine', '--test', 'format2_repair']),
 ('crates/store-io-engine/src/open2.rs', '            if !entry_short {\n                usage.push((', '            if true {\n                usage.push((', ['-p', 'store-io-engine', '--test', 'format2_repair']),
 ('crates/store-io-engine/src/open2.rs', '            if short {\n                c.outcome = Err(Unavailable::ContainerShort {', '            if false {\n                c.outcome = Err(Unavailable::ContainerShort {', ['-p', 'store-io-engine', '--test', 'format2_repair']),
 ('crates/store-io-engine/src/open2.rs', '                usage: (!c.short)\n                    .then(', '                usage: true\n                    .then(', ['-p', 'store-io-engine', '--test', 'format2_repair']),
 ('crates/store-io-engine/src/open2.rs', '                short: c.short,', '                short: false,', ['-p', 'store-io-engine', '--test', 'format2_repair']),
 # macOS M2: only a built-in device is qualified on macOS (an unknown one
 # is not); a writable open's probe failing (the flush check) is
 # DurabilityUnknown, a reader's plain Io
 ('crates/store-io-core/src/decide.rs', '    if ev.platform == PlatformKind::MacOs && d.internal != Tri::Yes {', '    if ev.platform == PlatformKind::MacOs && d.internal == Tri::No {', ['-p', 'store-io-core', '--lib', 'decide::']),
 ('crates/store-io-engine/src/open.rs', '            if read_only {\n                io(Op::Probe, e)', '            if true {\n                io(Op::Probe, e)', ['-p', 'store-io-engine', '--test', 'refused']),
 ('crates/store-io-engine/src/open.rs', '            if read_only {\n                io(Op::Probe, e)', '            if false {\n                io(Op::Probe, e)', ['-p', 'store-io-engine', '--test', 'refused']),
 # A create under a parent this caller may not read syncs the parent's file
 # system instead (its entry is there too)
 ('crates/store-io-posix/src/dir.rs', '        Err(e) if matches!(e.code, libc::EACCES | libc::EPERM) => {\n            sys::fsync(dirfd)', '        Err(e) if e.code < 0 => {\n            sys::fsync(dirfd)', POSIX + ['--test', 'linux']),
 # macOS (M4): the ownership lock, space, the flush state, the probe's
 # rules. Run by the macOS mutation job (`--only-platform`).
 (MAC_LOCK, '                let t = if shared { libc::F_RDLCK } else { libc::F_WRLCK };', '                let t = if shared { libc::F_RDLCK } else { libc::F_RDLCK };', MAC_LIB),
 (MAC_LOCK, '            Kind::Ofd => sys::ofd_setlk(raw, libc::F_UNLCK),', '            Kind::Ofd => Ok(()),', MAC_LIB),
 (MAC_ALLOC, '    if len > held {', '    if false && len > held {', MAC_LIB),
 (MAC_ALLOC, '            sys::punch_hole(file.raw(), off, l)', '            sys::punch_hole(file.raw(), off, l & 0)', MAC_LIB),
 (MAC_ALLOC, '    if len == 0 {\n        return Ok(());', '    if len == 0 && false {\n        return Ok(());', ROOT_CONFORMANCE),
 (MAC_DIR, '            Err(was) => was == REFUSED,', '            Err(_) => true,', MAC_LIB),
 (MAC_DIR, '            ACCEPTED => Tri::Yes,', '            ACCEPTED => Tri::Unknown,', MAC_LIB),
 (MAC_DIR, '        Err(e) if matches!(e.code, libc::EACCES | libc::EPERM) => None,', '        Err(e) if e.code < 0 => None,', MAC_LIB),
 (MAC_PROBE, '    if file.is_writable() && state.full() {', '    if state.full() {', MAC_LIB),
 (MAC_PROBE, '    if removable_mount {', '    if false && removable_mount {', MAC_LIB),
 (MAC_PROBE, '        || d.tunnelled == Some(true)', '        || false', MAC_LIB),
 (MAC_PROBE, '        || d.single == Some(false)', '        || false', MAC_LIB),
 (MAC_PROBE, '        || is_disk_image(d)', '        || (is_disk_image(d) && false)', MAC_LIB),
 (MAC_PROBE, '        || is_vm_disk(d)', '        || (is_vm_disk(d) && false)', MAC_LIB),
 (MAC_PROBE, '    let fixed = d.removable == Some(false) && d.ejectable == Some(false);', '    let fixed = d.removable != Some(true) && d.ejectable != Some(true);', MAC_LIB),
 (MAC_PROBE, '        (false, Some(true)) if fixed && lineage => Tri::Yes,', '        (false, Some(true)) if fixed && (lineage || true) => Tri::Yes,', MAC_LIB),
 (MAC_PROBE, '    ok.then(|| CString::new(name).ok()).flatten()', '    (ok || true).then(|| CString::new(name).ok()).flatten()', MAC_LIB),
 # Windows (M4): a made directory is removed only through a handle checked
 # to be on it, with POSIX semantics (the name goes at once). Run by the
 # Windows mutation job.
 ('crates/store-io-win/src/dir.rs', '    if sys::file_id(&d)? != sys::file_id(h)? {', '    if sys::file_id(&d)? != sys::file_id(h)? && false {', WIN_LIB),
 ('crates/store-io-win/src/dir.rs', '    match sys::set_file_info(&d, FileDispositionInfoEx, flags.to_le_bytes()) {', '    match sys::set_file_info(&d, FileDispositionInfo, [u8::from(flags != 0)]) {', WIN_LIB),
 # v0.5 audit: guards without an entry.
 # G1: a read-only region refuses writes.
 ('crates/store-io-engine/src/io.rs', '        if r.is_read_only() {\n            return Err(not_written(NotWrittenCause::ReadOnly, ctx(r)));', '        if r.is_read_only() && false {\n            return Err(not_written(NotWrittenCause::ReadOnly, ctx(r)));', AUD_RO),
 # G2: the open's free space leaves out everything allocated.
 ('crates/store-io-engine/src/open2.rs', '                    allocated.push(range);\n                    stale_extra.push', '                    let _ = range;\n                    stale_extra.push', AUD_OPEN),
 ('crates/store-io-engine/src/open2.rs', '                allocated.push((e.span_start, e.span_end - e.span_start));\n                reserved.push', '                reserved.push', AUD_OPEN),
 ('crates/store-io-engine/src/open2.rs', '    let mut allocated: Vec<Extent> = gone.iter().filter_map(|g| g.1).collect();\n    // Every unavailable region\'s span: those above, then the demoted.\n    let mut reserved: Vec<Extent> = allocated.clone();', '    let mut allocated: Vec<Extent> = Vec::new();\n    // Every unavailable region\'s span: those above, then the demoted.\n    let mut reserved: Vec<Extent> = gone.iter().filter_map(|g| g.1).collect();', AUD_OPEN),
 ('crates/store-io-engine/src/open2.rs', '        allocated.extend_from_slice(&ranges);', '        let _ = &ranges;', AUD_OPEN),
 ('crates/store-io-engine/src/open2.rs', 'FreeMap::complement(table_end, container_len, &mut allocated.clone())', 'FreeMap::complement(table_end, container_len, &mut Vec::new())', AUD_OPEN),
 # G3: placement stays inside free space; names tie.
 ('crates/store-io-engine/src/footprint.rs', '            (at.checked_add(len)? <= end).then_some(at)', '            (at.checked_add(len)? <= end.saturating_add(4096)).then_some(at)', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '        if len > at {\n            free.push((at, len));', '        if len > at && false {\n            free.push((at, len));', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '            core::cmp::Ordering::Equal => e.1 += 1,', '            core::cmp::Ordering::Equal => {}', FOOTPRINT),
 ('crates/store-io-engine/src/footprint.rs', '        while next < set.len() && set[next].start < q.start {', '        while next < set.len() && set[next].start <= q.start {', FOOTPRINT),
 # G4: a stale page is never rewritten unasked.
 # (No entries for the per-page standing checks: write_page's (v2.rs), growth's
 # (grow2.rs), release's (lifecycle2.rs), provisioning's commit
 # (provision2.rs) and repair's (repair.rs). They cannot be reached: the
 # store-wide `frozen` flag is set while any page is stale or lost, cleared
 # only once every page is Confirmed, and every operation refuses on it
 # first (an entry for each). Kept as backstops.)
 (V2, '            .filter(move |e| e.footprint_seq > ms)', '            .filter(move |e| e.footprint_seq > ms && false)', AUD_STALE),
 ('crates/store-io-engine/src/grow2.rs', '    if page.standing != Standing::Confirmed || page.ahead().next().is_some() {\n        return Err(not_written(NotWrittenCause::Frozen, ctx(r)));', '    if page.standing != Standing::Confirmed {\n        return Err(not_written(NotWrittenCause::Frozen, ctx(r)));', AUD_STALE),
 Joint([('crates/store-io-engine/src/lifecycle2.rs', '            if page.standing != Standing::Confirmed || page.ahead().next().is_some() {\n                return Err(refused(not_written(NotWrittenCause::Frozen, c)));', '            if page.standing != Standing::Confirmed {\n                return Err(refused(not_written(NotWrittenCause::Frozen, c)));'),
        (V2, '        .find(|e| ahead.contains(&(e.seq, e.footprint_seq)))', '        .find(|e| ahead.contains(&(e.seq, e.footprint_seq)) && false)')], F2REP),
 # G6: meta_seq numbering counts a torn copy, and skips only the slot replaced.
 (V2, '        SlotStatus::BadPayloadCrc => pair.facts[i].and_then(|f| f.numbered).map(|n| n.meta_seq),', '        SlotStatus::BadPayloadCrc => pair.facts[i].and_then(|f| f.numbered).map(|n| n.meta_seq).filter(|_| false),', AUD_SEQ),
 # (No entry for next_meta_seq's skip of the slot a write replaces: without
 # it a write is numbered higher, never lower, so no number is reused;
 # an exactness rule, not an integrity guard.)
 # G8: provisioning flushes before its header; a failed or panicked
 # provisioning keeps its holds; no clean close when poisoned.
 ('crates/store-io-engine/src/provision2.rs', '        self.flush_all_accounted()?;\n        // A cloned', '        // A cloned', AUD_FLUSHES),
 ('crates/store-io-engine/src/provision2.rs', '        if std::thread::panicking() {\n            self.store\n                .inner\n                .domain\n                .poison(', '        if std::thread::panicking() && false {\n            self.store\n                .inner\n                .domain\n                .poison(', AUD_PROV),
 ('crates/store-io-engine/src/provision2.rs', '        if self.store.inner.domain.poisoned().is_some() {\n            return;\n        }\n        let inner = &self.store.inner;', '        if self.store.inner.domain.poisoned().is_some() && false {\n            return;\n        }\n        let inner = &self.store.inner;', AUD_PROV),
 # (No entry for the clean close's own poisoned check, v2.rs Drop: equivalent,
 # since durable_slot refuses every slot write on a poisoned domain;
 # format2.rs test_a_poisoned_store_records_no_clean_close holds the pair.)
 # G10: lower-risk guards.
 (V2, '        if vm.table_pages != layout.pages\n            || vm.base.log2_block_size != layout.log2_block\n            || vm.base.log2_table_slot_size != layout.log2_table\n        {', '        if false\n        {', AUD_SEQ),
 # (No entry for the heal's slot match, v2.rs: plan_next writes the slot not
 # holding the winner, and a torn copy is never the winner, so the heal
 # always lands on the torn slot; an invariant, not a reachable refusal.)
 ('crates/store-io-engine/src/lifecycle2.rs', '                if !matches!(e, Error::DurabilityUnknown { .. }) {\n                    r.gate.restore();', '                if true {\n                    r.gate.restore();', AUD_PROV),
 ('crates/store-io-engine/src/provision2.rs', '        if live\n            || meta.unavailable', '        if (live && false)\n            || meta.unavailable', AUD_PROV),
 ('crates/store-io-engine/src/grow2.rs', '        if new / block >= u64::from(u32::MAX) {\n            return Err(too_large());', '        if new / block >= u64::from(u32::MAX) && false {\n            return Err(too_large());', AUD_PROV),
 # G11: the format crate's field checks (fail safe: unavailable or corrupt).
 # (Each `A || B` check: one entry removes A, another B.)
 (M2_SRC, '        if self.span_start % block != 0 || self.span_end % block != 0 {', '        if self.span_end % block != 0 {', AUD_CODEC),
 (M2_SRC, '        if reserved0 != 0 || reserved1 != 0 {', '        if (reserved0 != 0 && false) || reserved1 != 0 {', AUD_CODEC),
 (M2_SRC, '    if header.count > max_entries || u32::from(header.count) > header.next_seq {', '    if (header.count > max_entries && false) || u32::from(header.count) > header.next_seq {', AUD_CODEC),
 (M2_SRC, '        if h.region_id != region_id {', '        if h.region_id != region_id && false {', AUD_CODEC),
 (M2_SRC, '        if h.kind != self.kind {', '        if h.kind != self.kind && false {', AUD_CODEC),
 (M2_SRC, '        if h.flags != self.flags {', '        if h.flags != self.flags && false {', AUD_CODEC),
 (M2_SRC, '        if h.state != RegionState::Ready {', '        if h.state != RegionState::Ready && false {', AUD_CODEC),
 (M2_SRC, '        if self.flags & !KNOWN_FLAGS != 0 {\n            return Err(MetaError::Field("flags"));\n        }\n        if !LOG2_RANGE', '        if self.flags & !KNOWN_FLAGS != 0 && false {\n            return Err(MetaError::Field("flags"));\n        }\n        if !LOG2_RANGE', AUD_CODEC),
 (M2_SRC, '        if !LOG2_RANGE.contains(&lim.log2_block) {', '        if !LOG2_RANGE.contains(&lim.log2_block) && false {', AUD_CODEC),
 (M2_SRC, '        if RegionState::from_u8(self.state)? != RegionState::Ready {', '        if RegionState::from_u8(self.state)? != RegionState::Ready && false {', AUD_CODEC),
 (M2_SRC, '        if self.span_start >= self.span_end || self.span_end > lim.file_len {', '        if self.span_end > lim.file_len {', AUD_CODEC),
 (M2_SRC, '        if self.span_start >= self.span_end || self.span_end > lim.file_len {', '        if self.span_start >= self.span_end {', AUD_CODEC),
 (M2_SRC, '        if self.span_start % block != 0 || self.span_end % block != 0 {', '        if self.span_start % block != 0 || self.span_end % block != 0 && false {', AUD_CODEC),
 (M2_SRC, '            if h % block != 0 {', '            if h % block != 0 && false {', AUD_CODEC),
 (M2_SRC, '        } else if self.extent_count == 0 {', '        } else if self.extent_count == 0 && false {', AUD_CODEC),
 (M2_SRC, '        } else if self.capacity == 0 {', '        } else if self.capacity == 0 && false {', AUD_CODEC),
 (M2_SRC, '        if reserved0 != 0 || reserved1 != 0 {', '        if reserved0 != 0 || reserved1 != 0 && false {', AUD_CODEC),
 (M2_SRC, '        if base.table_offset != 2u64 << base.log2_block_size {', '        if base.table_offset != 2u64 << base.log2_block_size && false {', AUD_CODEC),
 (M2_SRC, '        if clean_close > 1 {', '        if clean_close > 1 && false {', AUD_CODEC),
 (M2_SRC, '        if self.table_end() > file_len {', '        if self.table_end() > file_len && false {', AUD_CODEC),
 (M2_SRC, '    if r.bytes(14)?.iter().any(|&b| b != 0) {', '    if r.bytes(14)?.iter().any(|&b| b != 0) && false {', AUD_CODEC),
 (M2_SRC, '    if header.count > max_entries || u32::from(header.count) > header.next_seq {', '    if header.count > max_entries || u32::from(header.count) > header.next_seq && false {', AUD_CODEC),
 (M2_SRC, '    if flags & !KNOWN_FLAGS != 0 {\n        return Err(MetaError::Field("flags"));\n    }\n    let kind = RegionKind::from_u8(kind)?;', '    if flags & !KNOWN_FLAGS != 0 && false {\n        return Err(MetaError::Field("flags"));\n    }\n    let kind = RegionKind::from_u8(kind)?;', AUD_CODEC),
 (M2_SRC, '    if r.bytes(20)?.iter().any(|&b| b != 0) {', '    if r.bytes(20)?.iter().any(|&b| b != 0) && false {', AUD_CODEC),
 (M2_SRC, '    if !(log2 == log2_block || (log2 == 9 && kind == RegionKind::Append)) {', '    if !(log2 == log2_block || (log2 == 9 && kind == RegionKind::Append)) && false {', AUD_CODEC),
 (M2_SRC, '    if region_generation == 0 {', '    if region_generation == 0 && false {', AUD_CODEC),
 (M2_SRC, '    if fill == FillPattern::Zeros && fill_key != [0; 16] {', '    if fill == FillPattern::Zeros && fill_key != [0; 16] && false {', AUD_CODEC),
 (M2_SRC, '        if object_len != 0\n            || extent_count == 0', '        if false\n            || extent_count == 0', AUD_CODEC),
 (SLOT_SRC, '        || slot[..HEADER_LEN].iter().all(|&b| b == 0)\n        || slot[..8] != MAGIC[..]', '        || slot[..HEADER_LEN].iter().all(|&b| b == 0)', AUD_CODEC),
 # A slot's compat_flags carried on every rewrite (unknown bits kept).
 ('crates/store-io-engine/src/slots.rs', '            info.compat_flags,\n        ),', '            0,\n        ),', F2),
 (SLOT_SRC, '    w.u32(f.compat_flags)?;', '    w.u32(0)?;', F2),
 # G1 P4b: the direct single-chunk write takes only what it can settle as
 # the pump would (inline queues: the simulator's inline mode).
 ('crates/store-io-engine/src/io.rs', '        if data.len() > chunk || r.map.run_left(offset) < padded as u64 {', '        if r.map.run_left(offset) < padded as u64 {', P4B, INLINE_ENV),
 ('crates/store-io-engine/src/io.rs', '        if data.len() > chunk || r.map.run_left(offset) < padded as u64 {', '        if data.len() > chunk {', P4B, INLINE_ENV),
 ('crates/store-io-engine/src/io.rs', '                    (Ok(n), Some(buf)) if n == buf.len() => Pumped::All,', '                    (Ok(_), Some(_)) => Pumped::All,', P4B, INLINE_ENV),
 ('crates/store-io-engine/src/io.rs', '                obs.add(Counter::Refused, 1);\n                Ok(Pumped::Refused(rejected.raw))', '                obs.add(Counter::Refused, 1);\n                Ok(Pumped::Failed(rejected.raw))', P4B, INLINE_ENV),
 # Remote targets and storage pools are Unverified for what they are; an
 # NVMe namespace is local only over known-local transports, all of them;
 # Windows uses namespace 1's answer only when it is the disk's size.
 ('crates/store-io-core/src/decide.rs', '    if d.bus == Bus::Remote {', '    if false {', DECIDE),
 ('crates/store-io-core/src/decide.rs', '    if ev.stack.contains(&StackLayer::Pool) {', '    if false {', DECIDE),
 (BLOCK, '        return if transports.is_empty() {', '        return if false {', LINUX_PROBE),
 (BLOCK, '            .all(|t| matches!(*t, "pcie" | "apple-nvme"))', '            .all(|_| true)', LINUX_PROBE),
 (BLOCK, '        c.strip_prefix("session")\n            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))\n            || c.starts_with("rport-")', '        false\n            || c.starts_with("rport-")', LINUX_PROBE),
 (BLOCK, '        c.strip_prefix("session")\n            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))', '        c.strip_prefix("session")\n            .is_some_and(|_| true)', LINUX_PROBE),
 (BLOCK, '            || c.starts_with("rport-")', '            || false', LINUX_PROBE),
 (BLOCK, '        n.strip_prefix("nvme")\n            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))', '        n.strip_prefix("nvme")\n            .is_some_and(|_| true)', LINUX_PROBE),
 (BLOCK, '    if !name.starts_with("nvme-subsys") {', '    if false {', LINUX_PROBE),
 (BLOCK, '        .map(|c| read_sysfs(&c.join("transport")).map(|t| t.trim().to_owned()))\n        .collect::<Option<_>>()\n        .unwrap_or_default()', '        .filter_map(|c| read_sysfs(&c.join("transport")).map(|t| t.trim().to_owned()))\n        .collect()', LINUX_PROBE),
 (BLOCK, '    leaf.name.starts_with("nvme") && leaf.bus == Bus::Nvme', '    leaf.name.starts_with("nvme")', LINUX_PROBE),
 (BLOCK, '    .any(|p| name.starts_with(p))', '    .any(|_| false)', LINUX_PROBE),
 (BLOCK, '    matches!(\n        driver,\n        "ib_srp"', '    driver.is_empty() && matches!(\n        driver,\n        "ib_srp"', LINUX_PROBE),
 (WIN_STORAGE, '        BUS_ISCSI | BUS_FIBRE => Bus::Remote,', '        BUS_ISCSI | BUS_FIBRE => Bus::Scsi,', WIN_LIB),
 (WIN_STORAGE, '    (code == BUS_SPACES).then_some(StackLayer::Pool)', '    (code == BUS_SPACES && false).then_some(StackLayer::Pool)', WIN_LIB),
 (WIN_NVME, '    let nsabp = nsfeat & 0b10 != 0;', '    let nsabp = nsfeat & 0b1000 != 0;', WIN_LIB),
 (BLOCK, ' || name.starts_with("nullb")', '', LINUX_PROBE),
 (WIN_NVME, '    disk_bytes != 0 && ns.nsze.checked_mul(u64::from(ns.lba_bytes)) == Some(disk_bytes)', '    ns.nsze.checked_mul(u64::from(ns.lba_bytes)) == Some(disk_bytes)', WIN_LIB),
 (WIN_NVME, '    disk_bytes != 0 && ns.nsze.checked_mul(u64::from(ns.lba_bytes)) == Some(disk_bytes)', '    disk_bytes != 0 && ns.nsze.checked_mul(u64::from(ns.lba_bytes)).is_some()', WIN_LIB),
 # No user code and no wait for room runs with a shared lane held: a
 # scan's visitor (the lane put back first; a bisection's items held back),
 # an append waiting for room in its window.
 (SCAN_SRC, '                lane = None;\n            }\n            // Deliver everything that has arrived, in order.', '            }\n            // Deliver everything that has arrived, in order.', SCAN_TEST),
 (SCAN_SRC, '        let _held = self.held.get_or_insert_with(Vec::new);', '        let _held = self.held.as_ref();', SCAN_TEST),
 (SCAN_SRC, '                                        drop(l);\n                                        out.release();', '                                        out.release();\n                                        drop(l);', SCAN_TEST),
 ('crates/store-io-engine/src/exec.rs', '        self._notify.is_some()', '        false', SCAN_TEST),
 (SCAN_SRC, '        self.scan_region(r, from, to, true, pace.as_ref(), |item, _drain| {', '        self.scan_region(r, from, to, false, pace.as_ref(), |item, _drain| {', SCAN_TEST),
 (SCAN_SRC, '                if lane.is_none() {\n                    match take() {', '                if false {\n                    match take() {', SCAN_TEST),
 ('crates/store-io-engine/src/io.rs', '                    drop(lane);\n                    if !f.wait_completed(seen + 1', '                    if !f.wait_completed(seen + 1', SUBMITTER_TEST),
 # A release whose commit is durable succeeds unless the store is poisoned.
 ("crates/store-io-engine/src/lifecycle2.rs", '                    None => Ok(()),\n                    first => Err(crate', '                    None if matches!(e, Error::NotWritten { .. }) => Ok(()),\n                    first => Err(crate', ["-p", "store-io-engine", "--test", "abandoned"]),
 ("crates/store-io-engine/src/lifecycle.rs", '                    None => Ok(()),\n                    first => Err(crate', '                    None => Err(e),\n                    first => Err(crate', ["-p", "store-io-engine", "--test", "abandoned"]),
 # A header pair with an unknown ro_compat bit: its region served read-only.
 ('crates/store-io-engine/src/open2.rs', '                    c.decoded = Some((view.header.region_generation, info.writable()));', '                    c.decoded = Some((view.header.region_generation, info.writable() || true));', ["-p", "store-io-engine", "--test", "format2_regions"]),
 # (No entry for plan_next's unknown-ro_compat refusal, slots.rs: every
 # caller is refused first, the region served read-only, a store with
 # such a page or volume record opened read-only; a backstop.)
 # A lock failure other than a holder is `Io`, never `Locked`.
 ('crates/store-io-engine/src/open.rs', '            if store_io_core::errno::is_lock_held(raw) {', '            if store_io_core::errno::is_lock_held(raw) || true {', ["-p", "store-io-engine", "--test", "store"]),
 ('crates/store-io-engine/src/create.rs', '                    if store_io_core::errno::is_lock_held(raw) {', '                    if store_io_core::errno::is_lock_held(raw) || true {', ["-p", "store-io-engine", "--test", "store"]),
 ('crates/store-io-engine/src/create.rs', '            if store_io_core::errno::is_lock_held(raw) {\n                exists()', '            if store_io_core::errno::is_lock_held(raw) || true {\n                exists()', ["-p", "store-io-engine", "--test", "store"]),
 (TARGET_SRC, '        if is_lock_held(raw) {\n            Error::Locked\n        } else {\n            io(Op::Lock, raw)', '        if is_lock_held(raw) || true {\n            Error::Locked\n        } else {\n            io(Op::Lock, raw)', ["-p", "store-io-engine", "--test", "copy"]),
 ('crates/store-io-engine/src/open.rs', '            platform.sync_dir(&dir).map_err(|e| {', '            Ok::<(), store_io_platform::OsError>(()).map_err(|e| {', COPYT),
 ('crates/store-io-engine/src/open.rs', '            platform.sync_dir(&dir).map_err(|e| {', '            let _ = platform.sync_dir(&dir);\n            Ok::<(), store_io_platform::OsError>(()).map_err(|e| {', COPYT),
 ('crates/store-io-engine/src/open.rs', '                if store_io_core::errno::is_unsupported(e) {\n                    Error::unsupported(store_io_core::error::Capability::DirectoryFlush)', '                if store_io_core::errno::is_unsupported(e) && false {\n                    Error::unsupported(store_io_core::error::Capability::DirectoryFlush)', COPYT),
 ('crates/store-io-engine/src/directory.rs', '            if store_io_core::errno::is_lock_held(raw) {', '            if store_io_core::errno::is_lock_held(raw) || true {', ["-p", "store-io-engine", "--test", "directory_changes"]),
 # Format 1's read-only open: a header that names another region, or says
 # released, makes its region unavailable.
 ('crates/store-io-engine/src/open.rs', '            if rm.region_id != e.region_id || rm.kind != e.kind {', '            if rm.kind != e.kind {', ["-p", "store-io-engine", "--test", "format1"]),
 ('crates/store-io-engine/src/open.rs', '            if rm.state != RegionState::Ready {', '            if rm.state != RegionState::Ready && false {', ["-p", "store-io-engine", "--test", "format1"]),
 # A copied region's data is its fill (D-137): a source media error fails
 # the copy with its range; the data lands past the zeroed header blocks;
 # a capped region's slack is still the pattern (Windows writes it). Noted,
 # no entry: the backstops refusing a non-empty append or page region past
 # the fill path (every one with data takes it) and a data area the fill
 # did not cover (the pre-check makes the sizes equal); the empty request
 # starting nothing (step order only); the feed's in-order check
 # and its early-end error
 # (backstops: the scan delivers every byte in order, D-136); a reader that
 # keeps scanning after the fill stopped (wasted reads, then it ends); the
 # reader's error after the last byte was taken (the scan reads nothing
 # past the region's data size); the reader thread's start failure
 # (`Io { op: Queue }`: no test can make a thread fail to start) and a panic
 # in it (resumed on the copying thread).
 (COPY_SRC, "                    (_, Some(e)) | (Err(e), None) => Some(e),\n                    (Ok(_), None) => None,", "                    (Err(e), _) => Some(e),\n                    (Ok(_), _) => None,", COPYT),
 (COPY_SRC, "        if f.full.is_none() && f.kind != RegionKind::Slot && f.data_size > 0 {", "        if f.full.is_none() && f.kind != RegionKind::Slot && f.data_size > 0 && false {", COPYT),
 (COPY_SRC, "                            let at = offset + (i * FEED_PIECE) as u64;", "                            let at = offset + (i * 0) as u64;", COPY_UNIT_T),
 (COPY_SRC, "                        drop(reader);\n                        match handle.join() {", "                        let _kept = &reader;\n                        match handle.join() {", COPYT),
 ("crates/store-io-engine/src/provision2.rs", "                self.write_range(pl.offset, head, 2 * block, 0, data)?;", "                self.write_range(pl.offset, head, 0, 0, data)?;", COPYT),
 ('crates/store-io-engine/src/provision2.rs', '        if written < filled {', '        if written < filled && false {', COPY_SINK_T),
 ('crates/store-io-engine/src/provision2.rs', '                written.saturating_sub(2 * block),\n', '                written.saturating_sub(2 * block) & 0,\n', COPY_SINK_T),
 # D-139: a waiting barrier yields, once per goal, before it sleeps; the
 # goal of one needing the next flush is the flush before it; yields that
 # keep running out stop, and try again once after the skips
 ('crates/store-io-engine/src/domain/mod.rs', '        if missed >= MISSES {', '        if missed > MISSES {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '            self.missed.store(MISSES - 1, Relaxed);', '            self.missed.store(0, Relaxed);', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        if skip == 0 {', '        if skip == 0 || true {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        self.skip.store(skip - 1, Relaxed);\n', '        self.skip.store(skip, Relaxed);\n', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        if self.missed.load(Relaxed) != 0 {', '        if self.missed.load(Relaxed) != 0 && false {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '            self.ran_out();\n', '            if false {\n                self.ran_out();\n            }\n', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '            self.reached();\n', '            if false {\n                self.reached();\n            }\n', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        let reached = || self.done.load(Ordering::SeqCst) >= goal || self.poison.get().is_some();', '        let reached = || self.done.load(Ordering::SeqCst) >= goal;', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '                let goal = need.min(issued);', '                let goal = need;', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '                if goal > yielded_to && self.patience.try_yield() {', '                if goal > yielded_to {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '                    yielded_to = goal;\n', '                    yielded_to = 0;\n', DOMAIN),
 # D-155: a wait with a budget (a set barrier's caller) yields past its
 # count until the budget has passed, capped; no budget reads no clock; a
 # still clock ends at YIELDS_MAX
 ('crates/store-io-engine/src/domain/mod.rs', '            if n >= YIELDS {', '            if n >= YIELDS.min(1) {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '                if budget == 0 || n >= YIELDS_MAX {', '                if n >= YIELDS_MAX {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '                if budget == 0 || n >= YIELDS_MAX {', '                if budget == 0 || n >= YIELDS_MAX && false {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '                if now().saturating_sub(start) >= budget {', '                if now().saturating_sub(start) >= budget || true {', DOMAIN),
 ('crates/store-io-engine/src/domain/mod.rs', '        let budget = budget_ns.min(BUDGET_MAX_NS);', '        let budget = budget_ns.max(BUDGET_MAX_NS * 0);', DOMAIN),
 ('crates/store-io-core/src/identity.rs', '        if !self.complete || !other.complete || self.devices.is_empty() || other.devices.is_empty()', '        if (!self.complete && false) || !other.complete || self.devices.is_empty() || other.devices.is_empty()', IDENT),
 ('crates/store-io-core/src/identity.rs', '        if !self.complete || !other.complete || self.devices.is_empty() || other.devices.is_empty()', '        if !self.complete || (!other.complete && false) || self.devices.is_empty() || other.devices.is_empty()', IDENT),
 ('crates/store-io-core/src/identity.rs', '        if !self.complete || !other.complete || self.devices.is_empty() || other.devices.is_empty()', '        if !self.complete || !other.complete || (self.devices.is_empty() && false) || (other.devices.is_empty() && false)', IDENT),
 ('crates/store-io-core/src/identity.rs', '        self.node == other.node || self.names.iter().any(|n| other.names.contains(n))', '        (self.node == other.node && false) || self.names.iter().any(|n| other.names.contains(n))', IDENT),
 ('crates/store-io-core/src/identity.rs', '        self.node == other.node || self.names.iter().any(|n| other.names.contains(n))', '        self.node == other.node', IDENT),
 ('crates/store-io-core/src/identity.rs', '            if !rest.is_empty()\n                && scheme.len() <= 4', '            if scheme.len() <= 4', IDENT),
 ('crates/store-io-core/src/identity.rs', 'if out.len() + usize::from(space) >= NAME_MAX {', 'if out.len() >= NAME_MAX {', IDENT),
 ('crates/store-io-engine/src/open.rs', '            Ok(now) if now == locked => return Ok((file, lock)),', '            Ok(now) if now == locked || true => return Ok((file, lock)),', STORE_T),
 ('crates/store-io-engine/src/open.rs', '            Err(e) if store_io_core::errno::is_not_found(e) => {}', '            Err(e) if store_io_core::errno::is_not_found(e) => return Ok((file, lock)),', STORE_T),
 ('crates/store-io-engine/src/open.rs', '        if read_only {\n            return Ok((file, lock));\n        }\n        let locked', '        if true {\n            return Ok((file, lock));\n        }\n        let locked', STORE_T),
 ('crates/store-io-win/src/probe/mod.rs', '            Bus::Nvme => controller_named,', '            Bus::Nvme => controller_named || true,', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', 'controller_named |= normalize_name(n).is_some();', 'controller_named |= normalize_name(n).is_some() && false;', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', '    present && !root\n', '    present && !(root && false)\n', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', '        && c.max_leaf >= 0x4000_0004\n', '        && (c.max_leaf >= 0x4000_0004 || true)\n', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', '        && c.interface == HV_INTERFACE\n', '        && (c.interface == HV_INTERFACE || true)\n', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', '        && c.privileges_hi & (1 << 12) != 0\n', '        && (c.privileges_hi & (1 << 12) != 0 || true)\n', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', '        && c.privileges_hi & (1 << 22) == 0\n', '        && (c.privileges_hi & (1 << 22) == 0 || true)\n', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', '        && c.max_leaf >= 0x4000_0004\n', '        && c.max_leaf > 0x4000_0004\n', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', '    let present = c.leaf1_ecx & (1 << 31) != 0;', '    let present = c.leaf1_ecx & (1 << 31) != 0 || true;', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', '    let root = &c.vendor == b"Microsoft Hv"\n', '    let root = (&c.vendor == b"Microsoft Hv" || true)\n', WIN_ID),
 ('crates/store-io-win/src/sys.rs', '    *id != [0; 16] && !low_invalid', '    !low_invalid', WIN_SYS),
 ('crates/store-io-win/src/sys.rs', '    *id != [0; 16] && !low_invalid', '    *id != [0; 16] && !(low_invalid && false)', WIN_SYS),
 ('crates/store-io-win/src/probe/mod.rs', '        && c.recommendations & (1 << 12) == 0;', '        && (c.recommendations & (1 << 12) == 0 || true);', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', 'controller_named |= normalize_name(n).is_some();', 'controller_named |= normalize_name(n).is_some() || true;', WIN_ID),
 ('crates/store-io-win/src/probe/storage.rs', 'if !maker.trim().is_empty() && !product.trim().is_empty() {', 'if !maker.trim().is_empty() || !product.trim().is_empty() {', WIN_SMBIOS),
 ('crates/store-io-win/src/probe/mod.rs', '            Bus::Sata => true,\n            _ => false,', '            Bus::Sata => true,\n            _ => true,', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', '            Bus::Sata => true,\n            _ => false,', '            Bus::Sata | Bus::Usb => true,\n            _ => false,', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', '        if !seen_whole || hosted {', '        if !seen_whole || (hosted && false) {', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', 'DeviceIdentity::new(Vec::new(), all)', 'DeviceIdentity::new(Vec::new(), all || true)', WIN_ID),
 ('crates/store-io-posix/src/mac/probe.rs', '        && internal_of(device, removable_mount) == Tri::Yes\n', '        && (internal_of(device, removable_mount) == Tri::Yes || true)\n', MAC_ID),
 ('crates/store-io-win/src/probe/mod.rs', '        let hosted = guest || storage::hypervisor_from(bus, desc.product.as_deref()).is_some();', '        let hosted = (guest && false) || storage::hypervisor_from(bus, desc.product.as_deref()).is_some();', WIN_ID),
 ('crates/store-io-posix/src/probe/identity.rs', '        Bus::Nvme | Bus::Usb => !hosted && named,', '        Bus::Nvme | Bus::Usb => !hosted && (named || true),', LINUX_ID),
 ('crates/store-io-posix/src/probe/identity.rs', '        Bus::Nvme | Bus::Usb => !hosted && named,', '        Bus::Nvme | Bus::Usb => named,', LINUX_ID),
 ('crates/store-io-posix/src/probe/identity.rs', '        Bus::Sata => !hosted,', '        Bus::Sata => true,', LINUX_ID),
 ('crates/store-io-posix/src/probe/identity.rs', '        Bus::Sata => !hosted,\n        _ => false,', '        Bus::Sata => !hosted,\n        _ => true,', LINUX_ID),
 ('crates/store-io-posix/src/probe/identity.rs', '        m.contains("amazon elastic block store") || m.contains("nvme_card-pd")', '        m.contains("nvme_card-pd")', LINUX_ID),
 ('crates/store-io-posix/src/probe/identity.rs', '    let bridge = &device_path[..at];', '    let bridge = &device_path[..at.max(device_path.len())];', LINUX_ID),
 ('crates/store-io-posix/src/probe/identity.rs', '            .is_some_and(|ino| !ino.is_empty() && ino.bytes().all(|b| b.is_ascii_digit()))', '            .is_some_and(|ino| ino.bytes().all(|b| b.is_ascii_digit()))', LINUX_ID),
 ('crates/store-io-posix/src/probe/identity.rs', "            .and_then(|r| r.strip_prefix('-'))", "            .map(|r| r.strip_prefix('-').unwrap_or(r))", LINUX_ID),
 ('crates/store-io-posix/src/probe/identity.rs', '        FsKind::Ext4 => ext4_internal(),', '        FsKind::Ext4 => ext4_internal() || true,', LINUX_ID),
 ('crates/store-io-posix/src/probe/identity.rs', '        FsKind::Xfs => xfs_options().is_some_and(|o| !xfs_uses_other_devices(&o)),\n        _ => false,', '        FsKind::Xfs => xfs_options().is_some_and(|o| !xfs_uses_other_devices(&o)),\n        _ => true,', LINUX_ID),
 ("crates/store-io-posix/src/probe/identity.rs", '        o.strip_prefix("logdev=")\n            .or_else(|| o.strip_prefix("rtdev="))', '        o.strip_prefix("logdev=")', LINUX_ID),
 ("crates/store-io-posix/src/probe/identity.rs", '        o.strip_prefix("logdev=")\n            .or_else(|| o.strip_prefix("rtdev="))', '        o.strip_prefix("rtdev=")', LINUX_ID),
 ('crates/store-io-win/src/probe/storage.rs', '            0 if formatted.get(0x13).is_some_and(|b| b & 0x10 != 0) => guest = true,', '            0 if formatted.get(0x13).is_some_and(|b| b & 0x10 != 0 && false) => guest = true,', WIN_SMBIOS),
 ('crates/store-io-win/src/probe/storage.rs', '                if GUESTS.iter().any(|g| name.contains(g)) {\n                    guest = true;', '                if GUESTS.iter().any(|g| name.contains(g)) && false {\n                    guest = true;', WIN_SMBIOS),
 ('crates/store-io-win/src/probe/storage.rs', '    system && !guest\n', '    (system || true) && !guest\n', WIN_SMBIOS),
 # AFTER: a dependency on an append region must be a prefix receipt.
 (AFTER_SRC, "        if d.append && !d.prefix {", "        if d.append && !d.prefix && false {", MULTI_T),
 # AFTER: an earlier open's receipt is matched by its volume alone.
 (AFTER_SRC, "            None => match reach.iter().position(|s| s.inner.volume == d.volume) {", "            None => match reach.iter().position(|s| s.inner.volume == d.volume && false) {", MULTI_T),
 (AFTER_SRC, "                    Earlier::Other => None,", "                    Earlier::Other => Some(i),", MULTI_T),
 (AFTER_SRC, "                    Earlier::Unknown => {\n                        return Err(not_written(NotWrittenCause::StaleGeneration, c));\n                    }", "                    Earlier::Unknown => None,", MULTI_T),
 (AFTER_SRC, "            if !vouched {", "            if !vouched && false {", MULTI_T),
 # AFTER: the lineage: an open this process did not see, or a close it did
 # not finish cleanly, fences off earlier receipts.
 ("crates/store-io-engine/src/frontier.rs", "    if found.is_none() || lineage.expect != found {", "    if found.is_none() || lineage.expect != found && false {", MULTI_T),
 ("crates/store-io-engine/src/frontier.rs", "        (Some(a), Some(b)) if a != b => Earlier::Other,", "        (Some(a), Some(b)) if a != b && false => Earlier::Other,", FRONTIER),
 ("crates/store-io-engine/src/frontier.rs", "is_some_and(|l| earlier >= l.fence)", "is_some_and(|l| earlier > l.fence)", FRONTIER),
 ("crates/store-io-engine/src/frontier.rs", "    if list.iter().any(|&(e, b)| e >= epoch && b <= at) {", "    if list.iter().any(|&(e, b)| e <= epoch && b <= at) {", FRONTIER),
 ("crates/store-io-engine/src/v2.rs", "            Ok(()) => next_meta_seq_of(&meta).ok(),", "            Ok(()) => next_meta_seq_of(&meta).ok().and(None),", MULTI_T),
 ("crates/store-io-engine/src/open.rs", "                crate::frontier::note_open(volume, id, epoch, found_seq);", "                crate::frontier::note_open(volume, id, epoch, found_seq.map(|s| s + 1));", MULTI_T),
 (AFTER_SRC, "        let Some(region) = region else {\n            return Err(not_written(NotWrittenCause::NotReady, c));\n        };", "        let Some(region) = region else {\n            continue;\n        };", MULTI_T),
 (AFTER_SRC, "        if region.kind != RegionKind::Slot && region.generation != d.generation {", "        if region.kind != RegionKind::Slot && region.generation != d.generation && false {", MULTI_T),
 (AFTER_SRC, "        if region.kind != RegionKind::Slot && region.generation != d.generation {", "        if (region.kind != RegionKind::Slot || true) && region.generation != d.generation {", MULTI_T),
 (AFTER_SRC, "        if d.epoch != store.epoch && region.frontier.is_some() {", "        if d.epoch != store.epoch && region.frontier.is_some() && false {", MULTI_T),
 (AFTER_SRC, "        if d.epoch != store.epoch && region.frontier.is_some() {", "        if d.epoch != store.epoch {", MULTI_T),
 (AFTER_SRC, "            if !region.footing.positioned() {", "            if !region.footing.positioned() && false {", MULTI_T),
 (AFTER_SRC, "            if frontier::resumed_below((d.volume, d.region, d.generation), d.epoch, d.through) {", "            if frontier::resumed_below((d.volume, d.region, d.generation), d.epoch, d.through) && false {", MULTI_T),
 (AFTER_SRC, ".map_err(|why| retired_error(why, r)))", ".map_err(|_| retired_error(crate::gate::Retired::Recycled, r)))", AFTER_RACE),
 # AFTER: no pass taken: a recycle drains under a reserving write.
 (AFTER_SRC, "            .iter()\n            .map(|r| OwnedPass::enter(r)", "            .iter()\n            .filter(|_| false)\n            .map(|r| OwnedPass::enter(r)", AFTER_RACE),
 (AFTER_SRC, "        .add(Counter::Dependencies, deps.len() as u64);", "        .add(Counter::Dependencies, deps.len() as u64 * 0);", DEPS_OBS),
 # AFTER: the append bit set by the ticket and copied by `receipt_for`.
 (IO_SRC, 'map_or(0, crate::health::Health::mark),\n            epoch: self.inner.epoch,\n            append: r.kind == RegionKind::Append,', 'map_or(0, crate::health::Health::mark),\n            epoch: self.inner.epoch,\n            append: r.kind != r.kind,', MULTI_T),
 (IO_SRC, "            append: t.append,", "            append: false && t.append,", MULTI_T),
 # AFTER: every resume of the process recorded; a later open below the end counts.
 ("crates/store-io-engine/src/frontier.rs", ".is_some_and(|list| list.iter().any(|&(e, b)| e > epoch && b < through))", ".is_some_and(|list| list.iter().any(|&(e, b)| e >= epoch && b < through))", MULTI_T),
 ("crates/store-io-engine/src/frontier.rs", ".is_some_and(|list| list.iter().any(|&(e, b)| e > epoch && b < through))", ".is_some_and(|list| list.iter().any(|&(e, b)| e > epoch && b <= through))", MULTI_T),
 ("crates/store-io-engine/src/region.rs", "            inner.epoch,\n            at,\n        );", "            0,\n            at,\n        );", MULTI_T),
 # AFTER: the order. Passes before the lane; through the reservation only
 # (taken after it, a refusal leaves a reserved hole); dropped for the wait
 # for room and before the issue, in every path.
 (IO_SRC, "            let lane = self.lane(r, Op::Write)?;\n            let held = before_reserve()?;", "            let held = before_reserve()?;\n            let lane = self.lane(r, Op::Write)?;", AFTER_RACE),
 Joint([
     (IO_SRC, "            let held = before_reserve()?;\n", ""),
     (IO_SRC, "                        held,\n                    ));", "                        before_reserve()?,\n                    ));"),
     (IO_SRC, "                    drop(held);\n                    drop(lane);", "                    drop(lane);"),
 ], AFTER_RACE),
 (IO_SRC, "                    drop(held);\n                    drop(lane);", "                    drop(lane);", AFTER_RACE),
 (IO_SRC, "            drop(before_issue()?);\n            return Ok(self.pump(", "            let _keep = before_issue()?;\n            return Ok(self.pump(", AFTER_RACE),
 (IO_SRC, "        drop(before_issue()?);\n        // A power-safe commit: the", "        let _keep = before_issue()?;\n        // A power-safe commit: the", AFTER_RACE),
 ("crates/store-io-engine/src/region.rs", "        on_reserved(before);", "        let _keep = (before, &on_reserved);", AFTER_RACE),
 (SUB_SRC, "        on_reserved(passes);", "        let _keep = (passes, &on_reserved);", AFTER_RACE),
 (SUB_SRC, "        drop(passes);\n        self.issue(\n            req,", "        let _keep = passes;\n        self.issue(\n            req,", AFTER_RACE),
 # AFTER: a Submitter page write's hook before its buffer is cut to a run.
 (SUB_SRC, "        let passes = admit!(before_issue(), buf);\n        // A background write is admitted by pacing before it is issued.\n        let charge = admit!(self.admit_first(c.clone()), buf);\n        let (offset, split) = first_piece(state, pos.offset, &mut buf, self.piece_max);", "        let (offset, split) = first_piece(state, pos.offset, &mut buf, self.piece_max);\n        let passes = admit!(before_issue(), buf);\n        // A background write is admitted by pacing before it is issued.\n        let charge = admit!(self.admit_first(c.clone()), buf);", EXTENTS_T),
 # MULTI (V2b): a set barrier matches each ticket to its store and region;
 # no flush where none is needed; receipts by each ticket's kind; a failed
 # store's tickets only what is published; set-wide dependent writes.
 (MULTI_SRC, '                .position(|s| s.inner.volume == t.volume && s.inner.epoch == t.epoch);', '                .position(|s| s.inner.volume == t.volume);', MULTI_T),
 (MULTI_SRC, '            return Ticket::Done(Err(not_written(NotWrittenCause::NotReady, c)));', '            return Ticket::Done(Err(not_written(NotWrittenCause::StaleGeneration, c)));', MULTI_T),
 (MULTI_SRC, '        if region.generation != t.generation || region.gate.check().is_err() {', '        if region.gate.check().is_err() {', MULTI_T),
 (MULTI_SRC, '        if f.durable() >= t.end {\n            match', '        if f.durable() >= t.end && false {\n            match', MULTI_T),
 (MULTI_SRC, '                    appends = true;\n', '                    appends = false;\n', MULTI_T),
 (MULTI_SRC, '                Ticket::Append { synced, .. } | Ticket::Page { synced } if j == i => {\n                    *synced |= now;\n                    flush |= *synced;', '                Ticket::Append { synced, .. } | Ticket::Page { synced } if j == i => {\n                    *synced |= now;\n                    flush |= *synced && false;', MULTI_T),
 (MULTI_SRC, '        if !flush {', '        if !flush && false {', MULTI_T),
 (MULTI_SRC, '                        let need = if synced { part.need } else { u64::MAX };', '                        let need = if synced || true { part.need } else { u64::MAX };', MULTI_T),
 (MULTI_SRC, '                            synced,\n                            policy: part.policy', '                            synced: synced || true,\n                            policy: part.policy', MULTI_T),
 (MULTI_SRC, '        Some(p) if store.inner.domain.join_if_done(t.need) =>', '        Some(p) if false && store.inner.domain.join_if_done(t.need) =>', MULTI_T),
 (MULTI_SRC, '        Some(identity(a).distinct(&identity(b)))', '        Some(identity(a).distinct(&identity(if i < j { a } else { b })))', MULTI_T),
 (MULTI_SRC, '        self.member(region.store())?;\n        region.append_after_in(', '        region.append_after_in(', MULTI_T),
 (MULTI_SRC, '        self.member(region.store())?;\n        region.write_after_in(', '        region.write_after_in(', MULTI_T),
 (MULTI_SRC, '        region.append_after_in(deps, bytes, &self.stores)', '        region.append_after_in(deps, bytes, core::slice::from_ref(region.store()))', MULTI_T),
 (MULTI_SRC, '        region.write_after_in(deps, pos, bytes, &self.stores)', '        region.write_after_in(deps, pos, bytes, core::slice::from_ref(region.store()))', MULTI_T),
 (MULTI_SRC, '    ) -> Result<RegionPos, Rejected> {\n        if let Err(error) = self.member(&submitter.store) {', '    ) -> Result<RegionPos, Rejected> {\n        if let Err(error) = self.member(&submitter.store).or(Ok::<(), Error>(())) {', MULTI_T),
 (MULTI_SRC, '    ) -> Result<(), Rejected> {\n        if let Err(error) = self.member(&submitter.store) {', '    ) -> Result<(), Rejected> {\n        if let Err(error) = self.member(&submitter.store).or(Ok::<(), Error>(())) {', MULTI_T),
 (MULTI_SRC, '        submitter.append_after_with(region, deps, buf, mode, tag, &self.stores)', '        submitter.append_after_with(region, deps, buf, mode, tag, core::slice::from_ref(region.store()))', MULTI_T),
 (MULTI_SRC, '        submitter.write_after_with(region, deps, pos, buf, mode, tag, &self.stores)', '        submitter.write_after_with(region, deps, pos, buf, mode, tag, core::slice::from_ref(region.store()))', MULTI_T),
 # MULTI: answers of another call are dropped (loom); a handed-off store
 # flushed by its own thread; a poison waker registered.
 (MULTI_SRC, '        if st.seq != seq {\n            return;\n        }', '        if st.seq != seq && false {\n            return;\n        }', LOOM_ENGINE, LOOM),
 (MULTI_SRC, '        if let Some(f) = store.flusher() {\n            let waker', '        if let Some(f) = store.flusher().filter(|_| false) {\n            let waker', MULTI_T),
 (MULTI_SRC, '            let key = store.inner.domain.on_poison(waker);', '            let key = {\n                let k = store.inner.domain.on_poison(waker);\n                store.inner.domain.forget_poison_waker(k);\n                k\n            };', MULTI_T),
 # DOMAIN (V2b): every poisoning wakes the poison wakers, after the slot
 # lock is released; a forgotten one is not woken.
 (DOMAIN_SRC, '        for w in wakers {\n            w.poisoned();\n        }', '        for w in wakers.iter().take(0) {\n            w.poisoned();\n        }', POISON_T),
 (DOMAIN_SRC, '    fn wake_poisoned(&self, st: MutexGuard<\'_, Slots>, wakes: Wakes) {\n        drop(st);', '    fn wake_poisoned(&self, st: MutexGuard<\'_, Slots>, wakes: Wakes) {\n        let _held = st;', POISON_T),
 (DOMAIN_SRC, '            .retain(|(k, _)| *k != key);', '            .retain(|(k, _)| *k != key || true);', POISON_T),
 (DOMAIN_SRC, '        self.take_everyone(&mut st, &mut wakes);\n        self.wake_poisoned(st, wakes);\n    }\n\n    /// Registers', '        self.take_everyone(&mut st, &mut wakes);\n        drop(st);\n        wakes.send(self);\n    }\n\n    /// Registers', POISON_T),
 (DOMAIN_SRC, '                self.take_everyone(&mut st, &mut wakes);\n                self.wake_poisoned(st, wakes);', '                self.take_everyone(&mut st, &mut wakes);\n                drop(st);\n                wakes.send(self);', POISON_T),
 (DOMAIN_SRC, '        st.busy &= !(1 << slot);\n        let mut wakes = Wakes::new();\n        self.take_everyone(&mut st, &mut wakes);\n        self.wake_poisoned(st, wakes);', '        st.busy &= !(1 << slot);\n        let mut wakes = Wakes::new();\n        self.take_everyone(&mut st, &mut wakes);\n        drop(st);\n        wakes.send(self);', POISON_T),
 # V2b review: sharing stays on its device; a lost device's reads,
 # flushes, directories and crash fates; answers by store index; fallbacks.
 (SIMW, '        w.seq <= cover\n            && (w.file == file\n                || (self.cfg.share_flushes && self.device_of(w.file) == self.device_of(file)))', '        w.seq <= cover\n            && (w.file == file\n                || (self.cfg.share_flushes && self.device_of(w.file) == self.device_of(w.file)))', MODEL),
 (SIMP, '            } else if w.powered_off() || w.handle_lost(file, opened) {\n                Err(EIO)\n            } else if !aligned(w, offset, buf.as_slice()) {\n                w.count_misaligned_read();', '            } else if w.powered_off() || w.handle_lost(file, opened) && false {\n                Err(EIO)\n            } else if !aligned(w, offset, buf.as_slice()) {\n                w.count_misaligned_read();', MODEL),
 (SIMP, '            } else if w.powered_off() || w.handle_lost(file, opened) {\n                Err(EIO)\n            } else {\n                w.complete_flush(file, cover)', '            } else if w.powered_off() || w.handle_lost(file, opened) && false {\n                Err(EIO)\n            } else {\n                w.complete_flush(file, cover)', MODEL),
 (SIMP, '        if w.dir_lost(&self.path, self.opened) {', '        if w.dir_lost(&self.path, self.opened) && false {', MODEL),
 ('crates/store-io-sim/src/world.rs', '        let device = d.device;\n        let _new_file', '        let device = d.device * 0;\n        let _new_file', MODEL),
 (SIMW, '        let device = self.device_of_dir(&path);', '        let device = self.device_of_dir(&path) * 0;', MODEL),
 (SIMW, '            let keep = kept(&mut self.rng, i, w, mode, lb);\n            if keep > 0 {\n                self.persist(w, keep);\n                reached.push((w.file, w.offset, w.offset + keep as u64));\n            }\n        }\n        for (id, f) in self.files.iter_mut().filter(', '            let keep = kept(&mut self.rng, i + 1, w, mode, lb);\n            if keep > 0 {\n                self.persist(w, keep);\n                reached.push((w.file, w.offset, w.offset + keep as u64));\n            }\n        }\n        for (id, f) in self.files.iter_mut().filter(', MODEL),
 (SIMW, '        for dir in self.dirs.values_mut().filter(|dir| dir.device == d) {', '        for dir in self.dirs.values_mut().filter(|dir| dir.device == d && false) {', MODEL),
 (MULTI_SRC, '            let tag = (self.seq << INDEX_BITS) | i as u64;', '            let tag = (self.seq << INDEX_BITS) | (i as u64 & 0);', MULTI_T),
 (MULTI_SRC, '        if let Some(slot) = st.slots.get_mut(i) {', '        if let Some(slot) = st.slots.get_mut(i & 0) {', MULTI_T),
 (MULTI_SRC, '        self.fallbacks += 1;', '        self.fallbacks += 0;', MULTI_T),
 # D-155: the call yields for its answers as long as its own flush took
 (MULTI_SRC, '            budget = (end, end.saturating_sub(start));', '            budget = (end, end.saturating_sub(start) * 0);', MULTI_T),
 (MULTI_SRC, '        if !reached || answers.posted.load(Ordering::SeqCst) < want {', '        if !reached || answers.posted.load(Ordering::SeqCst) < want && false {', MULTI_T),
 ('crates/store-io-engine/src/flusher.rs', '        if !crate::test_hook::flush_threads() {', '        if !crate::test_hook::flush_threads() && false {', MULTI_T),
 # MULTI (V2c): a ditto is refused before any write unless every pair of
 # its stores is distinct and every store is in the set; copies in set order.
 (MULTI_SRC, '                if !x.distinct(y) {', '                if !x.distinct(y) && false {', MULTI_T),
 (MULTI_SRC, '                .ok_or_else(|| refuse(NotWrittenCause::ForeignPosition))?;', '                .unwrap_or(0);', MULTI_T),
 (MULTI_SRC, '    order.sort_by_key(|&k| at[k]);', '    order.sort_by_key(|&k| at[k] * 0);', MULTI_T),
 # MULTI (V2c review): results in the order named; every copy written;
 # page positions checked before any write; a lost store's tickets.
 (MULTI_SRC, '    for k in order {\n        out[k] = Some(write(k));\n    }', '    for (j, k) in order.into_iter().enumerate() {\n        out[j] = Some(write(k));\n    }', MULTI_T),
 (MULTI_SRC, '    for k in order {\n        out[k] = Some(write(k));\n    }', '    for k in order {\n        let r = write(k);\n        let failed = r.is_err();\n        out[k] = Some(r);\n        if failed {\n            break;\n        }\n    }', MULTI_T),
 (MULTI_SRC, '            let _end = r.check(pos, bytes.len())?;', '            let _end = r.check(pos, bytes.len());', MULTI_T),
 (MULTI_SRC, '        let at = self.ditto_checked(writes.iter().map(|(r, _)| r.store()))?;', '        let at: Vec<usize> = (0..writes.len()).collect();', MULTI_T),
 ('crates/store-io-engine/src/region.rs', '    (durable >= end).then(|| store.receipt(state, 0, durable, true, by))', '    (durable >= end || true).then(|| store.receipt(state, 0, end.max(durable), true, by))', MULTI_CRASH),
 # WIN_ID (V2c): a disk's NVMe controller asked again for a new descriptor.
 ('crates/store-io-win/src/probe/mod.rs', '.iter().find(|(n, d, _)| *n == number && d == desc)', '.iter().find(|(n, d, _)| *n == number && (d == desc || true))', WIN_ID),
 ('crates/store-io-win/src/probe/mod.rs', '.iter().find(|(n, d, _)| *n == number && d == desc)', '.iter().find(|(n, d, _)| (*n == number || true) && d == desc)', WIN_ID),

 # POOL (V3a): background buffers never pass half a class; a unit is given
 # back when no buffer was free, and on the buffer's drop.
 ("crates/store-io-buf/src/pool.rs", '            if background && !class.background.try_hold(class.count / 2) {', '            if background && !class.background.try_hold(class.count) {', BUF_LIB),
 ("crates/store-io-buf/src/pool.rs", '            if held >= cap {\n                return false;', '            if held > cap {\n                return false;', BUF_LIB),
 ("crates/store-io-buf/src/pool.rs", '                if background {\n                    class.background.release();\n                }\n                continue;', '                if background && false {\n                    class.background.release();\n                }\n                continue;', BUF_LIB),
 ("crates/store-io-buf/src/pool.rs", '            if self.background {\n                class.background.release();', '            if self.background && false {\n                class.background.release();', BUF_LIB),
 ("crates/store-io-buf/src/pool.rs", '            if held >= cap {\n                return false;', '            if held >= cap.saturating_add(1) {\n                return false;', LOOM_BUF, LOOM),
 # LINUX_ID (V3a): btrfs members gathered once each, from the fsid's
 # directory named as a UUID.
 ("crates/store-io-posix/src/probe/identity.rs", '        for d in found {\n            if !out.contains(&d) {', '        for d in found {\n            if true {', LINUX_ID),
 ("crates/store-io-posix/src/probe/identity.rs", '    for (i, b) in fsid.iter().enumerate() {\n        if matches!(i, 4 | 6 | 8 | 10) {\n            uuid.push(\'-\');\n        }\n        uuid.push_str(&format!("{b:02x}"));\n    }\n    let Ok(entries)', '    for (i, b) in fsid.iter().enumerate() {\n        if matches!(i, 4 | 6 | 8) {\n            uuid.push(\'-\');\n        }\n        uuid.push_str(&format!("{b:02x}"));\n    }\n    let Ok(entries)', LINUX_ID),
 # PROBE_DEV (V3a): every probe names the file's volume as its device.
 ("crates/store-io-posix/src/lib.rs", '                self.file_identity(file).ok().map(|i| i.volume)\n            };', '                None\n            };', POSIX_LINUX_T),
 ("crates/store-io-win/src/platform.rs", '        ev.fs.device = self.file_identity(file).ok().map(|i| i.volume);', '        ev.fs.device = None;', WIN_NTFS_T),
 (SIMP, '        ev.fs.device = Some(w.volume_of(file.id()));', '        ev.fs.device = None;', MODEL),
 (SIMP, '    fn identity_scope(&self) -> u64 {\n        lock(&self.world).id()\n    }', '    fn identity_scope(&self) -> u64 {\n        let _ = lock(&self.world).id();\n        0\n    }', MODEL),
 (SIMW, '        self.clock_ns = self.clock_ns.saturating_add(ns);', '        self.clock_ns = self.clock_ns.saturating_add(ns / 1_000);', MODEL),
 ("crates/store-io-buf/src/pool.rs", '        self.take_from(len, max, true)', '        self.take_from(len, max, false)', BUF_LIB),
 ("crates/store-io-buf/src/pool.rs", '                held + 1,\n                Ordering::Acquire,', '                held + 1,\n                Ordering::Relaxed,', LOOM_BUF, LOOM),
 ("crates/store-io-buf/src/pool.rs", '        let _was = self.held.fetch_sub(1, Ordering::Release);', '        let _was = self.held.fetch_sub(1, Ordering::Relaxed);', LOOM_BUF, LOOM),
 ("crates/store-io-posix/src/mac/platform.rs", '        ev.fs.device = self.file_identity(file).ok().map(|i| i.volume);', '        ev.fs.device = None;', ROOT_CONFORMANCE),
 # QOS (V3b): admission's two conditions and its caps; a charge released on
 # drop and its wake; a failed binding's end; poison read and woken; the
 # unknown count and its seed; the stamp's stride; the group rule; scopes
 # apart; a pruned member's commit kept.
 (QOS_SRC, '                    mine == 0 || rec.is_some_and(|r| r.in_flight() <= budget)', '                    rec.is_some_and(|r| r.in_flight() <= budget)', QOS_T),
 (QOS_SRC, '                    mine == 0 || rec.is_some_and(|r| r.in_flight() <= budget)', '                    mine == 0 || rec.is_some_and(|r| r.in_flight() <= budget + 1)', QOS_T),
 (QOS_SRC, '                } else {\n                    mine + leave < cap || mine == 0\n                };', '                } else {\n                    mine + leave <= cap || mine == 0\n                };', QOS_T),
 (QOS_SRC, '        let paced = rec.is_some_and(|r| r.opts.pacing && self.qos.active_in(r, now));', '        let paced = rec.is_some_and(|r| r.opts.pacing && self.qos.active_in(r, now) && false);', QOS_T),
 (QOS_SRC, '        let _m = i.in_flight.fetch_sub(1, Ordering::SeqCst);', '        let _m = i.in_flight.fetch_sub(0, Ordering::SeqCst);', QOS_T),
 (QOS_SRC, '        let _m = i.in_flight.fetch_sub(1, Ordering::SeqCst);\n        i.wake();', '        let _m = i.in_flight.fetch_sub(1, Ordering::SeqCst);\n        if false {\n            i.wake();\n        }', QOS_T),
 (QOS_SRC, '        if !self.done {\n            self.issuer.end();\n        }', '        if !self.done && false {\n            self.issuer.end();\n        }', QOS_T),
 (QOS_SRC, '            if self.poisoned() {\n                break Err(Ended::Poisoned);', '            if self.poisoned() && false {\n                break Err(Ended::Poisoned);', QOS_T),
 (QOS_SRC, '            if let Some(i) = me.upgrade() {\n                i.wake();\n            }', '            if let Some(i) = me.upgrade().filter(|_| false) {\n                i.wake();\n            }', QOS_T),
 (QOS_SRC, '        if self.waiters.fetch_add(0, Ordering::SeqCst) > 0 {', '        if self.waiters.fetch_add(0, Ordering::SeqCst) > 1 {', QOS_T),
 (QOS_SRC, '                let _was = activity.any_commit.fetch_max(latest, Ordering::Relaxed);', '                let _was = activity.any_commit.fetch_max(latest * 0, Ordering::Relaxed);', QOS_T),
 (QOS_SRC, '            let was = q.scope.unknown_members.fetch_sub(1, Ordering::Relaxed);', '            let was = q.scope.unknown_members.fetch_sub(0, Ordering::Relaxed);', QOS_T),
 (QOS_SRC, '    if now >= at.saturating_add(COMMIT_STRIDE_NS) || at == 0 {', '    if now >= at || at == 0 {', QOS_T),
 (QOS_SRC, '            pacing: self.pacing || other.pacing,', '            pacing: self.pacing && other.pacing,', QOS_T),
 (QOS_SRC, '            commit_quiet_ns: self.commit_quiet_ns.max(other.commit_quiet_ns),', '            commit_quiet_ns: self.commit_quiet_ns.min(other.commit_quiet_ns),', QOS_T),
 (QOS_SRC, '            background_unpaced: self.background_unpaced.min(other.background_unpaced),', '            background_unpaced: self.background_unpaced.max(other.background_unpaced),', QOS_T),
 (QOS_SRC, '                    s.has_unknown()\n                        && (', '                    false\n                        && (', QOS_T),
 (QOS_SRC, '                    s.holds.load(Ordering::Relaxed) > 0\n                        || recent(s.any_commit.load(Ordering::Relaxed), now, quiet)', '                    s.holds.load(Ordering::Relaxed) > 0', QOS_T),
 (QOS_SRC, '.filter(|(_, e)| {\n                e.scope == scope && e.keys.iter().any(|k| keys.binary_search(k).is_ok())\n            })', '.filter(|(_, e)| e.keys.iter().any(|k| keys.binary_search(k).is_ok()))', QOS_T),
 (QOS_SRC, '                    let _was = e\n                        .retired\n                        .fetch_max(c.last_commit.load(Ordering::Relaxed), Ordering::Relaxed);', '                    let _was = e\n                        .retired\n                        .fetch_max(c.last_commit.load(Ordering::Relaxed) * 0, Ordering::Relaxed);', QOS_T),
 (QOS_SRC, '        let _t = self.qos.counters.in_flight.fetch_add(1, Ordering::SeqCst);', '        let _t = self.qos.counters.in_flight.fetch_add(0, Ordering::SeqCst);', QOS_T),
 (QOS_SRC, '        if self.waiters.fetch_add(0, Ordering::SeqCst) > 0 {', '        if self.waiters.load(Ordering::Relaxed) > 0 {', LOOM_ENGINE, LOOM),
 (QOS_SRC, '        let _w = self.waiters.fetch_add(1, Ordering::SeqCst);\n        let out = loop {', '        let _w = self.waiters.fetch_add(1, Ordering::Relaxed);\n        let out = loop {', LOOM_ENGINE, LOOM),
 # QOS (V3b review): a charge leaves its member on release; a refusal undoes
 # its tentative charge; an ended call is seen; an unknown commit stamped for
 # the scope, and the scope's word only while unknown stores live; a watch's
 # own wake; a memory store's hold paces nobody; the seed's own time; the
 # last unknown close clears its commit.
 (QOS_SRC, '        let _c = i.qos.counters.in_flight.fetch_sub(1, Ordering::Relaxed);', '        let _c = i.qos.counters.in_flight.fetch_sub(0, Ordering::Relaxed);', QOS_T),
 (QOS_SRC, '                    let _u = self.qos.counters.in_flight.fetch_sub(1, Ordering::SeqCst);', '                    let _u = self.qos.counters.in_flight.fetch_sub(0, Ordering::SeqCst);', QOS_T),
 (QOS_SRC, '            if self.ended.load(Ordering::SeqCst) {', '            if self.ended.load(Ordering::SeqCst) && false {', QOS_T),
 (QOS_SRC, '                if self.kind == Kind::Unknown {\n                    stamp(&self.scope.unknown_commit, now);', '                if false {\n                    stamp(&self.scope.unknown_commit, now);', QOS_T),
 (QOS_SRC, '                if self.scope.has_unknown() {\n                    stamp(&self.scope.any_commit, now);', '                if true {\n                    stamp(&self.scope.any_commit, now);', QOS_T),
 (QOS_SRC, '        // source: wake now that it can.\n        self.wake();', '        // source: wake now that it can.\n        if false {\n            self.wake();\n        }', QOS_T),
 (QOS_SRC, '        if self.kind != Kind::Unpaced {\n            let _h = self.counters.holds.fetch_add(1, Ordering::Relaxed);', '        if true {\n            let _h = self.counters.holds.fetch_add(1, Ordering::Relaxed);', QOS_T),
 (QOS_SRC, '                let latest = g.latest_commit(scope).max(now);', '                let latest = g.latest_commit(scope).max(now * 0);', QOS_T),
 (QOS_SRC, '            if was == 1 {', '            if was == 1 && false {', QOS_T),
 (QOS_SRC, '                q.scope.any_commit.store(0, Ordering::Relaxed);', '                let _ = &q.scope.any_commit;', QOS_T),
 (QOS_SRC, '        // source: wake now that it can.\n        self.wake();', '        // source: wake now that it can.\n        if false {\n            self.wake();\n        }', LOOM_ENGINE, LOOM),
 # QOS_STORE (V3c1): a commit-class barrier's entry and a power-safe store's dsync
 # writes mark commits active; the pacing options checked; a memory file
 # system's store never paced; the join's group and clock reach the domain.
 ("crates/store-io-engine/src/domain/mod.rs", '        let entry = if class.is_commit() {\n            self.note_commit().map(', '        let entry = if class.is_commit() && false {\n            self.note_commit().map(', QOS_STORE_T),
 (IO_SRC, '        // for auto-tuning from here to its outcome.\n        let entry = if self.inner.policy.dsync {', '        // for auto-tuning from here to its outcome.\n        let entry = if self.inner.policy.dsync && false {', QOS_STORE_T, INLINE_ENV),
 (IO_SRC, '        // A power-safe commit: timed for auto-tuning to its outcome.\n        let entry = if self.inner.policy.dsync {', '        // A power-safe commit: timed for auto-tuning to its outcome.\n        let entry = if self.inner.policy.dsync && false {', QOS_STORE_T),
 (SUB_SRC, '                if inner.policy.dsync && !self.class.is_background() {\n                    let _entry = inner.domain.note_commit();', '                if inner.policy.dsync && false {\n                    let _entry = inner.domain.note_commit();', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", '    if io % 4096 != 0 || !(4096..=256 << 10).contains(&io) {', '    if (io % 4096 != 0 && false) || !(4096..=256 << 10).contains(&io) {', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", '!(4096..=256 << 10).contains(&io)', '!(4096..=512 << 10).contains(&io)', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", '        u64::from(opts.background_unpaced),\n        (1, 64),', '        u64::from(opts.background_unpaced),\n        (0, 65),', QOS_STORE_T),
 # D-194: the default unpaced depth (a background submitter's 17th piece is
 # its first refused).
 ("crates/store-io-engine/src/store.rs", '            background_unpaced: 16,', '            background_unpaced: 8,', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", '    if quiet < 1_000_000 {', '    if quiet < 1 {', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", '    if ev.fs.kind == store_io_core::evidence::FsKind::Tmpfs {', '    if ev.fs.kind == store_io_core::evidence::FsKind::Tmpfs && false {', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", '        pacing: opts.background_pacing,', '        pacing: true,', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", '        background_io: (piece / block * block).max(block),', '        background_io: piece.max(block * 0),', QOS_STORE_T),
 ("crates/store-io-engine/src/open.rs", '        crate::store::check_pacing(&opts)?;\n        Self::open_inner(platform, path, opts, false)', '        let _ = crate::store::check_pacing(&opts);\n        Self::open_inner(platform, path, opts, false)', QOS_STORE_T),
 ("crates/store-io-engine/src/create.rs", '        crate::store::check_pacing(&opts)?;\n        let dir = platform', '        let _ = crate::store::check_pacing(&opts);\n        let dir = platform', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", '        platform.identity_scope(),\n        &placement(ev),', '        0,\n        &placement(ev),', QOS_STORE_T),
 # QOS_CLASS (V3c2): only a commit-class barrier marks activity; the pump
 # never submits a piece to a poisoned store, and reports the stop.
 ("crates/store-io-engine/src/domain/mod.rs", '        let entry = if class.is_commit() {\n            self.note_commit().map(', '        let entry = if class.is_commit() || true {\n            self.note_commit().map(', DOMAIN_ALL),
 (EXEC_SRC, '            if poisoned() {\n                stopped = true;', '            if poisoned() && false {\n                stopped = true;', PUMP_POISON_T),
 (EXEC_SRC, '            if poisoned() {\n                stopped = true;', '            if poisoned() && false {\n                stopped = true;', PUMP_POISON_T, INLINE_ENV),
 (EXEC_SRC, '        None if stopped => Pumped::Poisoned,', '        None if stopped && false => Pumped::Poisoned,', PUMP_POISON_T),
 (PROVISION_SRC, '        crate::test_hook::step(crate::test_hook::Step::FillPiece);\n        if let Some(first) = self.inner.domain.poisoned() {', '        crate::test_hook::step(crate::test_hook::Step::FillPiece);\n        if let Some(first) = self.inner.domain.poisoned().filter(|_| false) {', ['-p', 'store-io-engine', '--test', 'pump_poison']),
 # QOS_SUB (V3c3): a background Submitter's first piece admitted before any
 # reservation; its pieces capped at background_io, each charged, released
 # at completion; later pieces parked, never dropped, resubmitted by reap,
 # wait and drop; none to a poisoned store; its buffers capped; its barriers
 # and power-safe writes never commits.
 (SUB_SRC, '                None => Err(not_written(NotWrittenCause::Paced, c)),', '                None => Ok::<_, Error>(None).or(Err(not_written(NotWrittenCause::Paced, c))),', QOS_STORE_T),
 (SUB_SRC, '                inner.qos.background_io() as usize\n', '                usize::MAX\n', QOS_STORE_T),
 (SUB_SRC, '    let piece = (state.map.run_left(start) as usize)\n        .min(total)\n        .min(piece_max);', '    let piece = (state.map.run_left(start) as usize).min(total).min(piece_max.max(usize::MAX));', QOS_STORE_T),
 ("crates/store-io-engine/src/optable.rs", '                    .min(left)\n                    .min(split.piece_max);', '                    .min(left)\n                    .min(split.piece_max.max(usize::MAX));', QOS_STORE_T),
 (SUB_SRC, '        if write {\n            if let Some(first) = self.store.inner.domain.poisoned() {\n                return self', '        if write {\n            if let Some(first) = self.store.inner.domain.poisoned().filter(|_| false) {\n                return self', QOS_STORE_T),
 (SUB_SRC, '        if self.class.is_background() {\n            IoClass::Background\n        } else {', '        if false {\n            IoClass::Background\n        } else {', QOS_STORE_T),
 (SUB_SRC, '                if inner.policy.dsync && !self.class.is_background() {\n', '                if inner.policy.dsync {\n', QOS_STORE_T),
 (SUB_SRC, '        if self.issuer.is_some() {\n            // Background work never holds more than half of a class (R5.4).', '        if self.issuer.is_some() && false {\n            // Background work never holds more than half of a class (R5.4).', QOS_STORE_T),
 ("crates/store-io-engine/src/flusher.rs", '        let class = if guard.batch.iter().any(|r| r.class.is_commit()) {', '        let class = if guard.batch.iter().any(|r| r.class.is_commit()) || true {', QOS_STORE_T),
 (IO_SRC, '            .barrier_classed_from(need, class, entry, |slot, _k| {', '            .barrier_classed_from(need, if class.is_commit() || true { IoClass::Commit } else { class }, entry, |slot, _k| {', QOS_STORE_T),
 ("crates/store-io-engine/src/submitter/durable.rs", '            need,\n            class,\n            arrival(),', '            need,\n            store_io_core::IoClass::Commit,\n            arrival(),', QOS_STORE_T),
 ("crates/store-io-engine/src/optable.rs", '        // admitted afresh.\n        live.charge = None;', '        // admitted afresh.\n        let _kept = &live.charge;', QOS_STORE_T),
 # QOS_SUB (V3c3, the review's): continuation pieces paced and parked
 # behind older parked ones; parked pieces poison-checked; a parked
 # piece's operation in flight; reads paced and split; nothing unparked by a
 # drop whose wait failed.
 (SUB_SRC, '            self.admit()\n        } else {\n            None\n        };\n        let Some(charge) = admitted else {', '            self.admit().or(Some(None))\n        } else {\n            None\n        };\n        let Some(charge) = admitted else {', QOS_STORE_T),
 (SUB_SRC, '        let admitted = if self.issue && self.table.parked.is_empty() {', '        let admitted = if self.issue && (self.table.parked.is_empty() || true) {', QOS_STORE_T),
 (SUB_SRC, '        let admitted = if self.issue && self.table.parked.is_empty() {', '        let admitted = if (self.issue || true) && self.table.parked.is_empty() {', QOS_STORE_T),
 (SUB_SRC, '                None if force && self.queue.in_flight() == 0 => {', '                None if force || true => {', QOS_STORE_T),
 (SUB_SRC, '                if let Some(first) = self.store.inner.domain.poisoned() {\n                    let _done = self', '                if let Some(first) = self.store.inner.domain.poisoned().filter(|_| false) {\n                    let _done = self', QOS_STORE_T),
 (SUB_SRC, '        let charge = admit!(self.admit_first(c.clone()), buf);\n        let (at, split)', '        let charge = admit!(Ok::<_, Error>(None), buf);\n        let (at, split)', QOS_STORE_T),
 (SUB_SRC, 'let (at, split) = first_piece(state, offset, &mut buf, self.piece_max);', 'let (at, split) = first_piece(state, offset, &mut buf, usize::MAX);', QOS_STORE_T),
 (SUB_SRC, '+ self.core.table.parked.len() +', '+ self.core.table.parked.len() * 0 +', QOS_STORE_T),
 (SUB_SRC, '        let issue = failed.is_none();', '        let issue = failed.is_none() || true;', QOS_STORE_T),
 # QOS_PACE (V3d1): a store created at Background (copy_store's target) is
 # its call's: joined before its metadata, every write a charged piece of at
 # most background_io under the pool's cap, from creation to clean close;
 # its barriers and dsync writes mark no activity; a power-safe slot commit
 # does; a caller's own provisioning unchanged.
 ("crates/store-io-engine/src/domain/mod.rs", '.filter(|a| a.pace.is_none())?;', '.filter(|a| a.pace.is_none() || true)?;', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", '    let entry = if rests.policy.dsync {\n        domain.note_commit()', '    let entry = if rests.policy.dsync && false {\n        domain.note_commit()', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", 'write_slot(q, file, pool, at, next, rests.policy.dsync, domain.pace())', 'write_slot(q, file, pool, at, next, rests.policy.dsync, domain.pace().filter(|_| false))', PACE_T),
 ("crates/store-io-engine/src/slots.rs", '        Some(_) => pool.take_capped(at.size(), usize::MAX),', '        Some(_) => pool.take(at.size()),', PACE_T),
 ("crates/store-io-engine/src/slots.rs", '    let charge = pace.map(crate::pace::Pace::admit).transpose()?;', '    let charge = pace.map(crate::pace::Pace::admit).transpose()?.filter(|_| false);', PACE_T),
 ("crates/store-io-engine/src/provision.rs", '((p.lone_piece(chunk as usize) as u64).min(chunk) / block * block).max(block)', '((p.lone_piece(chunk as usize) as u64).max(1 << 20) / block * block).max(block)', QOS_STORE_T),
 # D-156: a fill's piece, while commits are quiet, is as many pieces as the
 # call may keep in flight, at most the store's chunk; paced, its piece
 ("crates/store-io-engine/src/pace.rs", '        if paced {\n            return self.piece;\n        }', '        if paced && false {\n            return self.piece;\n        }', QOS_STORE_T),
 ("crates/store-io-engine/src/pace.rs", '            .saturating_mul(usize::try_from(cap).unwrap_or(usize::MAX));', '            .saturating_mul(usize::try_from(cap).unwrap_or(usize::MAX).max(4));', QOS_STORE_T),
 ("crates/store-io-engine/src/pace.rs", '        (quiet.min(max) / self.piece).max(1) * self.piece', '        (quiet.max(max) / self.piece).max(1) * self.piece', QOS_STORE_T),
 ("crates/store-io-engine/src/qos.rs", '            let paced = rec.is_some_and(|r| self.qos.active_in(r, now) && r.opts.pacing);', '            let paced = rec.is_some_and(|r| self.qos.active_in(r, now) && r.opts.pacing && false);', QOS_STORE_T),
 (PROVISION_SRC, '            Some(_) => self.take_capped(len as usize, ErrorContext::default()),', '            Some(_) => self.take(len as usize, ErrorContext::default()).or_else(|_| self.take_capped(len as usize, ErrorContext::default())),', ['-p', 'store-io-engine', '--lib', 'pace::']),
 (PROVISION_SRC, '            .map(crate::pace::Pace::admit)\n            .transpose()?;\n        let ran = run(', '            .map(crate::pace::Pace::admit)\n            .transpose()?\n            .filter(|_| false);\n        let ran = run(', ['-p', 'store-io-engine', '--lib', 'pace::']),
 ("crates/store-io-engine/src/create.rs", '            Creator::Background => Some(Pace::new(&qos, platform.clock())),', '            Creator::Background => Some(Pace::new(&qos, platform.clock())).filter(|_| false),', QOS_STORE_T),
 ("crates/store-io-engine/src/create.rs", '                    created,\n                    pace.as_ref(),', '                    created,\n                    pace.as_ref().filter(|_| false),', PACE_T),
 ("crates/store-io-engine/src/create.rs", '&vat, &next_v, false, pace.as_ref())?;', '&vat, &next_v, false, pace.as_ref().filter(|_| false))?;', PACE_T),
 ("crates/store-io-engine/src/create.rs", '&tat, &next_t, false, pace.as_ref())?;', '&tat, &next_t, false, pace.as_ref().filter(|_| false))?;', PACE_T),
 ("crates/store-io-engine/src/open.rs", '            Some(j) => (j.qos, j.pace),', '            Some(j) => (j.qos, j.pace.filter(|_| false)),', QOS_STORE_T),
 (COPY_SRC, '            store_io_core::IoClass::Background,', '            store_io_core::IoClass::Commit,', QOS_STORE_T),
 (COPY_SRC, 'let piece = pace.map_or(CHUNK, |p| p.piece().min(CHUNK));', 'let piece = pace.map_or(CHUNK, |p| p.piece().max(CHUNK));', COPYS),
 (COPY_SRC, '                    let charge = pace.map(crate::pace::Pace::admit).transpose()?;', '                    let charge = pace.map(crate::pace::Pace::admit).transpose()?.filter(|_| false);', COPYS),
 # QOS_READ (V3d2): a background scan (region.scan, a copy's reader) admits
 # each read in background_io pieces under the pool's cap, its charge
 # released when collected; a refused read reaps its own reads first; a
 # copy's reader shares the fill's record on one device group and drains
 # before blocking on its full feed; a copy's raw reads are paced.
 ('crates/store-io-engine/src/qos.rs', '            (Some(x), Some(y)) => Arc::ptr_eq(&x, &y),', '            (Some(x), Some(y)) => Arc::ptr_eq(&x, &y) && false,', QOS_T),
 ('crates/store-io-engine/src/qos.rs', '            (Some(x), Some(y)) => Arc::ptr_eq(&x, &y),\n            _ => false,', '            (Some(x), Some(y)) => Arc::ptr_eq(&x, &y),\n            _ => true,', QOS_T),
 ('crates/store-io-engine/src/domain/mod.rs', '            .map(|a| crate::pace::Pace::new(&a.qos, Arc::clone(&a.clock)))', '            .filter(|_| false)\n            .map(|a| crate::pace::Pace::new(&a.qos, Arc::clone(&a.clock)))', QOS_STORE_T),
 (SCAN_SRC, '            IoClass::Background => self.inner.domain.new_pace(),', '            IoClass::Background => self.inner.domain.new_pace().filter(|_| false),', QOS_STORE_T),
 (SCAN_SRC, '        let chunk = pace.map_or(self.chunk(), |p| p.piece().min(self.chunk()));', '        let chunk = pace.map_or(self.chunk(), |p| p.piece().max(self.chunk()));', QOS_STORE_T),
 (SCAN_SRC, '                    self.inner.pool.take_capped(chunk, class).ok()', '                    self.inner.pool.take_within(chunk, class).ok()', PACE_T),
 (SCAN_SRC, '                let charge = match pace {', '                let charge = match pace.filter(|_| false) {', QOS_STORE_T),
 (SCAN_SRC, '                    Some(p) => match p.try_charge() {', '                    Some(p) => match p.try_charge().filter(|_| false) {', QOS_STORE_T),
 (SCAN_SRC, '                        None if in_flight > 0 => {', '                        None if in_flight > 0 && false => {', QOS_STORE_T),
 (SCAN_SRC, '            p.charge = None;', '            let _kept = &p.charge;', QOS_STORE_T),
 (SCAN_SRC, '        if err.is_none() {', '        if err.is_none() && false {', COPY_FEED_T),
 (SCAN_SRC, '        let piece = pace.map(Pace::admit).transpose()?;', '        let piece = pace.map(Pace::admit).transpose()?.filter(|_| false);', QOS_STORE_T),
 (COPY_SRC, '                                        drain() && {', '                                        (true || drain()) && {', COPY_FEED_T),
 (COPY_SRC, '        let reading = dst.reader_pace(&src);', '        let reading = dst.reader_pace(&src).filter(|_| false);', COPY_FEED_T),
 (COPY_SRC, '                            reading.cloned(),', '                            reading.cloned().filter(|_| false),', COPY_FEED_T),
 (COPY_SRC, '        if Qos::same_group(&self.inner.qos, &src.inner.qos) {', '        if Qos::same_group(&self.inner.qos, &src.inner.qos) && false {', COPY_UNIT_T),
 (COPY_SRC, '            src.inner.domain.new_pace()\n', '            src.inner.domain.new_pace().filter(|_| false)\n', QOS_STORE_T),
 (COPY_SRC, '        let chunk = pace.map_or(self.chunk(), |p| p.piece().min(self.chunk()));', '        let chunk = pace.map_or(self.chunk(), |p| p.piece().max(self.chunk()));', COPY_UNIT_T),
 (COPY_SRC, '                Some(_) => self.take_capped(piece.len(), c.clone())?,', '                Some(_) => self.take(piece.len(), c.clone())?,', COPY_UNIT_T),
 (COPY_SRC, '            let admitted = pace.map(Pace::admit).transpose()?;', '            let admitted = pace.map(Pace::admit).transpose()?.filter(|_| false);', COPY_UNIT_T),
 (COPY_SRC, '                    src.read_raw(&f.source, at, file + done, &mut buf[..n], reading)?;', '                    src.read_raw(&f.source, at, file + done, &mut buf[..n], reading.filter(|_| false))?;', COPYS),
 (SCAN_SRC, '                        None if in_flight > 0 => {\n                            free.push(buf);', '                        None if in_flight > 0 => {\n                            drop(buf);', QOS_STORE_T),
 (QOS_SRC, '                    mine + leave < cap || mine == 0', '                    mine + leave * 0 < cap || mine == 0', QOS_T),
 (QOS_SRC, '                    mine + leave < cap || mine == 0', '                    mine + leave < cap', QOS_T),
 ("crates/store-io-engine/src/pace.rs", '            leave: 1,\n', '            leave: 0,\n', COPY_UNIT_T),
 ("crates/store-io-engine/src/pace.rs", '            .admit_leaving((self.clock)(), self.leave)', '            .admit_leaving((self.clock)(), self.leave * 0)', PACE_T),
 (TUNE_SRC, '        self.at_floor = reprobe || self.closed % PROBE_EVERY == 0;', '        self.at_floor = reprobe || self.closed % (PROBE_EVERY + 1) == 0;', TUNE_T),
 (TUNE_SRC, '        self.at_floor = reprobe || self.closed % PROBE_EVERY == 0;', '        self.at_floor = (reprobe && false) || self.closed % PROBE_EVERY == 0;', TUNE_T),
 (TUNE_SRC, '                reprobe = prev.is_some_and(|f| over(p99, f, RISE_PCT));', '                reprobe = prev.is_some_and(|f| over(p99, f, RISE_PCT)) && false;', TUNE_T),
 (TUNE_SRC, '                if over(p99, f, HALVE_PCT) {', '                if over(p99, f, HALVE_PCT + 1) {', TUNE_T),
 (TUNE_SRC, '                    self.budget = (self.budget / 2).max(FLOOR);', '                    self.budget = self.budget.max(FLOOR);', TUNE_T),
 (TUNE_SRC, '                } else if over(p99, f, RISE_PCT) {', '                } else if over(p99, f, RISE_PCT + 1) {', TUNE_T),
 (TUNE_SRC, '                    if self.streak >= RISE_AFTER {', '                    if self.streak > RISE_AFTER {', TUNE_T),
 (TUNE_SRC, '                        self.budget = (self.budget + 1).min(self.ceiling);', '                        self.budget = (self.budget + 1).max(self.ceiling * 0);', TUNE_T),
 (TUNE_SRC, '            ceiling: ceiling.max(FLOOR),', '            ceiling: ceiling.max(FLOOR * 0),', TUNE_T),
 (TUNE_SRC, '    u128::from(p99) * 100 > u128::from(of) * u128::from(pct)', '    u128::from(p99) * 100 >= u128::from(of) * u128::from(pct)', TUNE_T),
 (TUNE_SRC, '        if self.at_floor { FLOOR } else { self.budget }', '        if self.at_floor && false { FLOOR } else { self.budget }', TUNE_T),
 (TUNE_SRC, '                    self.streak = 0;\n                    reprobe = true;', '                    reprobe = true;', TUNE_T),
 (TUNE_SRC, '(self.budget + 1).min(self.ceiling);\n                        self.streak = 0;', '(self.budget + 1).min(self.ceiling);', TUNE_T),
 (TUNE_SRC, '                self.floor = Some(p99);', '                self.floor = Some(p99);\n                self.streak = 0;', TUNE_T),
 (TUNE_SRC, '                self.floor = Some(p99);', '                self.floor = Some(p99);\n                if reprobe {\n                    self.budget = (self.budget / 2).max(FLOOR);\n                }', TUNE_T),
 (QOS_SRC, '            autotune: self.autotune && other.autotune,', '            autotune: self.autotune || other.autotune,', QOS_T),
 (QOS_SRC, '            depth_max: self.depth_max.min(other.depth_max),', '            depth_max: self.depth_max.max(other.depth_max),', QOS_T),
 (QOS_SRC, '                .is_some_and(|r| r.opts.pacing && r.opts.autotune),', '                .is_some_and(|r| r.opts.autotune),', QOS_T),
 ("crates/store-io-engine/src/store.rs", 'inside("background_depth_max", deepest, (1, 8))', 'inside("background_depth_max", deepest, (0, 8))', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", 'inside("background_depth_max", deepest, (1, 8))', 'inside("background_depth_max", deepest, (1, 9))', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", '        autotune: opts.background_autotune,', '        autotune: opts.background_autotune && false,', QOS_STORE_T),
 ("crates/store-io-engine/src/store.rs", '        depth_max: opts.background_depth_max,', '        depth_max: opts.background_depth_max.max(8),', QOS_STORE_T),
 (QOS_SRC, '        let due = !reopen && (n >= WINDOW_SAMPLES || (n >= WINDOW_MIN && age >= WINDOW_NS));', '        let due = !reopen && (n > WINDOW_SAMPLES || (n >= WINDOW_MIN && age >= WINDOW_NS));', QOS_T),
 (QOS_SRC, '        let due = !reopen && (n >= WINDOW_SAMPLES || (n >= WINDOW_MIN && age >= WINDOW_NS));', '        let due = !reopen && (n >= WINDOW_SAMPLES || (n >= WINDOW_MIN && age >= WINDOW_NS && false));', QOS_T),
 (QOS_SRC, '        let due = !reopen && (n >= WINDOW_SAMPLES || (n >= WINDOW_MIN && age >= WINDOW_NS));', '        let due = !reopen && (n >= WINDOW_SAMPLES || (n >= WINDOW_MIN && age >= WINDOW_NS * 2));', QOS_T),
 (QOS_SRC, '        let due = !reopen && (n >= WINDOW_SAMPLES || (n >= WINDOW_MIN && age >= WINDOW_NS));', '        let due = n >= WINDOW_SAMPLES || (n >= WINDOW_MIN && age >= WINDOW_NS);', QOS_T),
 (QOS_SRC, '        let reopen = opened == 0 || gap || age >= STALE_NS;', '        let reopen = opened == 0 || gap || (age >= STALE_NS && false);', QOS_T),
 (QOS_SRC, '        let reopen = opened == 0 || gap || age >= STALE_NS;', '        let reopen = (opened == 0 && false) || gap || age >= STALE_NS;', QOS_T),
 (QOS_SRC, '        let reopen = opened == 0 || gap || age >= STALE_NS;', '        let reopen = opened == 0 || (gap && false) || age >= STALE_NS;', QOS_T),
 (QOS_SRC, '        let gap = last != 0 && now.saturating_sub(last) >= GAP_NS;', '        let gap = last != 0 && now.saturating_sub(last) >= GAP_NS * 3;', QOS_T),
 (QOS_SRC, '            let v = self.durs[(i % RING as u64) as usize].swap(0, Ordering::SeqCst);', '            let v = self.durs[(i % RING as u64) as usize].load(Ordering::SeqCst);', QOS_T),
 (QOS_SRC, '            if v != 0 {\n                scratch.push(v);', '            if v != 0 || true {\n                scratch.push(v);', QOS_T),
 (QOS_SRC, '        if due && !scratch.is_empty() {', '        if due {', QOS_T),
 (QOS_SRC, '            let p99 = scratch[(scratch.len() * 99).div_ceil(100).max(1) - 1];', '            let p99 = scratch[(scratch.len() * 98).div_ceil(100).max(1) - 1];', QOS_T),
 (QOS_SRC, '            let word = if at_floor {', '            let word = if !at_floor {', QOS_T),
 (QOS_SRC, '        self.start.store(end, Ordering::SeqCst);', '        self.start.store(end * 0, Ordering::SeqCst);', QOS_T),
 (QOS_SRC, '        self.t.seq.store(self.s + 2, Ordering::SeqCst);', '        self.t.seq.store(self.s + 1, Ordering::SeqCst);', QOS_T),
 (QOS_SRC, '        let _was = self.budget.fetch_min(g.0.current(), Ordering::SeqCst);', '        let _was = self.budget.fetch_min(g.0.current().max(u64::MAX), Ordering::SeqCst);', QOS_T),
 (QOS_SRC, '        (self.opts.pacing && self.opts.autotune).then(|| &*self.tuning)', '        self.opts.autotune.then(|| &*self.tuning)', QOS_T),
 (QOS_SRC, '        self.tuned().map_or(FLOOR, Tuning::budget)', '        self.tuning.budget()', QOS_T),
 (QOS_SRC, '                    mine == 0 || rec.is_some_and(|r| r.in_flight() <= budget)', '                    mine == 0 || rec.is_some_and(|r| r.in_flight() <= budget.min(FLOOR))', QOS_T),
 (QOS_SRC, '        self.depth_max.min(self.background_unpaced).max(1)', '        self.depth_max.max(1)', QOS_T),
 (QOS_SRC, '        tuning.lower_ceiling(merged_opts.ceiling());', '        tuning.lower_ceiling(merged_opts.ceiling().max(8));', QOS_T),
 (QOS_SRC, '        e.tuning.lower_ceiling(merged.ceiling());', '        e.tuning.lower_ceiling(merged.ceiling().max(8));', QOS_T),
 (QOS_SRC, '            if paced {\n                if let Some(t) = rec.and_then(Record::tuned) {', '            if paced && false {\n                if let Some(t) = rec.and_then(Record::tuned) {', QOS_T),
 (QOS_SRC, '            let _oldest = tuning.get_or_insert_with(|| Arc::clone(&e.tuning));', '            let _oldest = tuning.get_or_insert_with(|| Arc::new(Tuning::new(8)));', QOS_T),
 (TUNE_SRC, '        self.ceiling = self.ceiling.min(ceiling.max(FLOOR));', '        self.ceiling = self.ceiling.max(ceiling.max(FLOOR));', TUNE_T),
 (TUNE_SRC, '        self.budget = self.budget.min(self.ceiling);', '        self.budget = self.budget.min(self.ceiling.max(8));', TUNE_T),
 (DOMAIN_SRC, '            self.note_commit().map(|now| from.unwrap_or(now))', '            self.note_commit().map(|now| from.map_or(now, |_| now))', DOMAIN_ALL),
 (DOMAIN_SRC, '                    if need > issued {', '                    if need > issued || true {', DOMAIN_ALL),
 (DOMAIN_SRC, '                self.earliest.swap(u64::MAX, Ordering::SeqCst)', '                self.earliest.load(Ordering::SeqCst)', DOMAIN_ALL),
 (DOMAIN_SRC, '                    (e, w) => e.or(w),', '                    (e, w) => e.or(w.filter(|_| false)),', DOMAIN_ALL),
 (DOMAIN_SRC, '            let waited = if self.earliest.load(Ordering::SeqCst) == u64::MAX {', '            let waited = if self.earliest.load(Ordering::SeqCst) == u64::MAX || true {', DOMAIN_ALL),
 (IO_SRC, '        if matches!(outcome, Ok(Pumped::All)) && !r.forced() {\n            self.inner.domain.sample_since(entry);', '        if matches!(outcome, Ok(Pumped::All)) && !r.forced() {\n            self.inner.domain.sample_since(entry.filter(|_| false));', QOS_STORE_T, INLINE_ENV),
 (IO_SRC, '        if matches!(outcome, Pumped::All) && !r.forced() {\n            self.inner.domain.sample_since(entry);', '        if matches!(outcome, Pumped::All) && !r.forced() {\n            self.inner.domain.sample_since(entry.filter(|_| false));', QOS_STORE_T),
 ('crates/store-io-engine/src/io.rs', '        } else {\n            self.inner.domain.arrival()\n        }', '        } else {\n            self.inner.domain.arrival().filter(|_| false)\n        }', QOS_STORE_T),
 ('crates/store-io-engine/src/io.rs', '        if self.inner.policy.dsync && !r.forced() {', '        if self.inner.policy.dsync && !r.forced() || self.inner.policy.dsync {', QOS_STORE_T),
 ('crates/store-io-engine/src/io.rs', '        self.barrier_to_classed_from(need, IoClass::Commit, entry)?;', '        self.barrier_to_classed_from(need, IoClass::Commit, entry.filter(|_| false))?;', QOS_STORE_T),
 ('crates/store-io-engine/src/region.rs', '        let r = self.sync_through_from(&t, entry)?;', '        let r = self.sync_through_from(&t, entry.filter(|_| false))?;', QOS_STORE_T),
 ('crates/store-io-engine/src/region.rs', '        self.sync_through_from(&t, entry)\n', '        self.sync_through_from(&t, entry.filter(|_| false))\n', QOS_STORE_T),
 ('crates/store-io-engine/src/region.rs', '        let by = s.barrier_for(&self.state, entry)?;\n        Ok(sync_tail(', '        let by = s.barrier_for(&self.state, entry.filter(|_| false))?;\n        Ok(sync_tail(', QOS_STORE_T),
 ('crates/store-io-engine/src/region.rs', '        let by = s.barrier_for(&self.state, entry)?;\n        Ok(s.receipt(', '        let by = s.barrier_for(&self.state, entry.filter(|_| false))?;\n        Ok(s.receipt(', QOS_STORE_T),
 ('crates/store-io-engine/src/region.rs', '        let entry = self.store.write_entry(&self.state);\n        let t = self.append(data)?;', '        let t = self.append(data)?;\n        let entry = self.store.write_entry(&self.state);', QOS_STORE_T),
 ('crates/store-io-engine/src/region.rs', '        let entry = self.store.write_entry(&self.state);\n        let t = self.write(pos, data)?;', '        let t = self.write(pos, data)?;\n        let entry = self.store.write_entry(&self.state);', QOS_STORE_T),
 ('crates/store-io-engine/src/batch.rs', '        let receipt = self.region.sync_through_from(&ticket, entry)?;', '        let receipt = self.region.sync_through_from(&ticket, entry.filter(|_| false))?;', QOS_STORE_T),
 ('crates/store-io-engine/src/batch.rs', '        let entry = self.region.store().write_entry(self.region.state());\n        let (pos, ticket) = self.write()?;', '        let (pos, ticket) = self.write()?;\n        let entry = self.region.store().write_entry(self.region.state());', QOS_STORE_T),
 ('crates/store-io-engine/src/batch.rs', '        let by = s.barrier_for(state, entry)?;', '        let by = s.barrier_for(state, entry.filter(|_| false))?;', QOS_STORE_T),
 ('crates/store-io-engine/src/batch.rs', "        let entry = s.write_entry(state);\n        // Several writes run concurrently on a parallel lane; one stays on\n        // the caller's thread (D-096).\n        let mut lane = if self.writes.len() > 1 {\n            s.par_lane(state, Op::Write)?\n        } else {\n            s.lane(state, Op::Write)?\n        };\n        let mut src = Placed {\n            writes: self.writes.drain(..),\n        };\n        let outcome = s.pump(state, &mut lane, &mut Mapped::new(&state.map, &mut src));\n        drop(src);\n        // The whole span settles as one write; its receipt follows the\n        // barrier below.\n        let _span = settle_pumped(s, state, Wrote::Page { start, end }, outcome)?;\n        drop(lane);\n", "        // Several writes run concurrently on a parallel lane; one stays on\n        // the caller's thread (D-096).\n        let mut lane = if self.writes.len() > 1 {\n            s.par_lane(state, Op::Write)?\n        } else {\n            s.lane(state, Op::Write)?\n        };\n        let mut src = Placed {\n            writes: self.writes.drain(..),\n        };\n        let outcome = s.pump(state, &mut lane, &mut Mapped::new(&state.map, &mut src));\n        drop(src);\n        // The whole span settles as one write; its receipt follows the\n        // barrier below.\n        let _span = settle_pumped(s, state, Wrote::Page { start, end }, outcome)?;\n        drop(lane);\n        let entry = s.write_entry(state);\n", QOS_STORE_T),
 (IO_SRC, '        if matches!(outcome, Ok(Pumped::All)) && !r.forced() {', '        if matches!(outcome, Ok(Pumped::All)) && (!r.forced() || true) {', QOS_STORE_T),
 (IO_SRC, '        if matches!(outcome, Pumped::All) && !r.forced() {', '        if matches!(outcome, Pumped::All) && (!r.forced() || true) {', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '                .write_entry(pass.get())\n                .map(|at| (at, self.away.total))\n', '                .write_entry(pass.get())\n                .filter(|_| false)\n                .map(|at| (at, self.away.total))\n', QOS_STORE_T),
 ('crates/store-io-engine/src/optable.rs', '                let entry = live.entry.take();\n', '                let entry = live.entry.take().filter(|_| false);\n', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '            self.table.asks.push((qtag, need, entry));', '            self.table.asks.push((qtag, need, entry.filter(|_| false)));', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '                self.table, self.store, inbox, qtag, need, true, class, entry,\n', '                self.table, self.store, inbox, qtag, need, true, class, entry.filter(|_| false),\n', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/durable.rs', '            .then(|| entry.or_else(|| domain.arrival()))', '            .then(|| entry.filter(|_| false).or_else(|| domain.arrival()))', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '            if let Some(now) = domain.arrival() {\n                self.total', '            if let Some(now) = domain.arrival().filter(|_| false) {\n                self.total', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '        self.left = if entries > 0 { domain.arrival() } else { None };\n', '        self.left = if entries > 0 && false { domain.arrival() } else { None };\n', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', 'at.saturating_add(self.away.saturating_sub(away))', 'at.saturating_add(self.away.saturating_sub(away).min(0))', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '            issue,\n            away: away.total,\n', '            issue,\n            away: away.total.min(0),\n', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '        self.away.enter(&self.store.inner.domain);\n        let want = min.min(', '        if false {\n            self.away.enter(&self.store.inner.domain);\n        }\n        let want = min.min(', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '        self.away.enter(&self.store.inner.domain);\n        let _added = self.core.queue.reap(&mut self.core.raw);\n        self.process();\n        self.away\n            .leave(&self.store.inner.domain, self.core.table.entries);\n', '        if false {\n            self.away.enter(&self.store.inner.domain);\n        }\n        let _added = self.core.queue.reap(&mut self.core.raw);\n        self.process();\n        self.away\n            .leave(&self.store.inner.domain, self.core.table.entries);\n', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '        self.away.enter(&inner.domain);\n        let entry = if durable', '        if false {\n            self.away.enter(&inner.domain);\n        }\n        let entry = if durable', QOS_STORE_T),
 ('crates/store-io-engine/src/optable.rs', '            if entry.is_some() {\n                self.entries += 1;\n', '            if entry.is_some() && false {\n                self.entries += 1;\n', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '        self.process();\n        self.away\n            .leave(&self.store.inner.domain, self.core.table.entries);\n        Completions {', '        self.process();\n        if false {\n            self.away\n                .leave(&self.store.inner.domain, self.core.table.entries);\n        }\n        Completions {', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '                    self.away\n                        .leave(&self.store.inner.domain, self.core.table.entries);\n                    return Err(', '                    if false {\n                        self.away\n                            .leave(&self.store.inner.domain, self.core.table.entries);\n                    }\n                    return Err(', QOS_STORE_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '        self.away\n            .leave(&self.store.inner.domain, self.core.table.entries);\n        Ok(Completions {', '        if false {\n            self.away\n                .leave(&self.store.inner.domain, self.core.table.entries);\n        }\n        Ok(Completions {', QOS_STORE_T),
 (SCAN_SRC, '        let class = self.inner.pool.class_len(chunk).unwrap_or(chunk);', '        let class = self.inner.pool.class_len(chunk).filter(|_| false).unwrap_or(chunk);', QOS_STORE_T),
# STREAM (V5a): read streams
 (STREAM_SRC, '            self.live_of(part)?;\n            test_hook::step(Step::StreamSubmit);', '            if false {\n                self.live_of(part)?;\n            }\n            test_hook::step(Step::StreamSubmit);', STREAM_RACE_T),
 (STREAM_SRC, "            // classified (an error's too): its own part's gate.\n            if let Err(e) = self.live_of(part) {", "            // classified (an error's too): its own part's gate.\n            if let Err(e) = self.live_of(part).or(Ok(())) {", STREAM_RACE_T),
 (STREAM_SRC, '        let (reads, bytes) = std::mem::take(&mut self.bisected);\n        if let Err(e) = self.live_of(part) {', '        let (reads, bytes) = std::mem::take(&mut self.bisected);\n        if let Err(e) = self.live_of(part).or(Ok(())) {', STREAM_RACE_T),
 (STREAM_SRC, '                let place = (at - base) as usize;', '                let place = (at - base).min(0) as usize;', STREAM_T),
 (STREAM_SRC, '        while !self.copying() && self.submitted - self.delivered < window && self.more() {', '        while (!self.copying() || true) && self.submitted - self.delivered < window && self.more() {', STREAM_T),
 (STREAM_SRC, '                .min(self.parts[part].run_left(next)) as usize;', '                .min(self.parts[part].run_left(next).max(u64::MAX)) as usize;', STREAM_T),
 ('crates/store-io-engine/src/region.rs', '        let end = range.end.min(durable);', '        let end = range.end.max(durable);', STREAM_T),
 ('crates/store-io-engine/src/region.rs', '            .live()\n            .map_err(|why| retired_error(why, &self.state))?;\n        if !self.state.footing.positioned() {', '            .live()\n            .map_err(|why| retired_error(why, &self.state))?;\n        if !self.state.footing.positioned() && false {', STREAM_T),
 (STREAM_SRC, '                let bufs: Vec<IoBuf> = (0..n)\n                    .map_while(|_| pool.take_capped(req, class).ok())', '                let bufs: Vec<IoBuf> = (0..n)\n                    .map_while(|_| pool.take_within(req, class).ok())', STREAM_T),
 (STREAM_SRC, '        if self.closed {\n            Some(b)', '        if self.closed && false {\n            Some(b)', STREAM_T),
 (STREAM_SRC, '                Some(p) => match p.try_charge() {', '                Some(p) => match p.try_charge().filter(|_| false) {', QOS_STORE_T),
 ('crates/store-io-engine/src/gate.rs', '    pub(crate) fn live(&self) -> Result<(), Retired> {\n        match self.state.fetch_add(0, Ordering::AcqRel) {', '    pub(crate) fn live(&self) -> Result<(), Retired> {\n        match self.state.load(Ordering::Relaxed) {', LOOM_ENGINE, LOOM),
 (STREAM_SRC, '            Some(p) => Some(p.admit()?),', '            Some(p) => Some(p.admit()?).filter(|_| false),', QOS_STORE_T),
 (STREAM_SRC, '                let bufs: Vec<IoBuf> = (0..most)\n                    .map_while(|_| pool.take_capped(req, class).ok())', '                let bufs: Vec<IoBuf> = (0..most)\n                    .map_while(|_| pool.take_within(req, class).ok())', STREAM_T),
 (STREAM_SRC, '            if lock(&self.home).lent >= self.lend {', '            if lock(&self.home).lent >= self.lend && false {', STREAM_T),
 (STREAM_SRC, '        if self.finished {\n            return;\n        }', '        if self.finished && false {\n            return;\n        }', STREAM_T),
 (STREAM_SRC, '                if n > cap {', '                if n > cap && false {', STREAM_T),
 (STREAM_SRC, "            // classified (an error's too): its own part's gate.\n            if let Err(e) = self.live_of(part) {", "            // classified (an error's too): its own part's gate.\n            if let Err(e) = self.live_of(self.cur) {", STREAM_T),
 (STREAM_SRC, '            if !Arc::ptr_eq(&sr.store.inner, &self.inner) {', '            if !Arc::ptr_eq(&sr.store.inner, &self.inner) && false {', STREAM_T),
 (STREAM_SRC, '            sr.r.gate.live().map_err(|why| retired_error(why, &sr.r))?;', '            if false {\n                sr.r.gate.live().map_err(|why| retired_error(why, &sr.r))?;\n            }', STREAM_T),
 (STREAM_SRC, '            offset: self.parts[part].locate(at, len),', '            offset: self.parts[self.cur].locate(at, len),', STREAM_T),
 (STREAM_SRC, '                    Item::Bad {\n                        part,\n                        start: s,\n                        end: e,\n                    }', '                    Item::Bad {\n                        part: self.cur,\n                        start: s,\n                        end: e,\n                    }', STREAM_T),
# REVIEW (independent review of 0.5.0)
# No entry: `PairRead::doubt`'s predecessor test by generation (`n.generation < info.generation`):
# an older copy whose header verifies stores the CRC the winner records as its predecessor, which
# the CRC clause already accepts; the generation clause only covers a gapped or restored pair,
# where it keeps a false doubt away. Nor `newer` in `Doubt::any`, left out of it: a copy with a
# newer header that was not chosen is always `damaged` too.
 ('crates/store-io-engine/src/v2.rs', '    if vm.table_pages > max_table_pages(vm.base.log2_table_slot_size) {', '    if vm.table_pages > max_table_pages(vm.base.log2_table_slot_size) && false {', V2_LIB),
 ('crates/store-io-engine/src/directory.rs', '        if len > self.max_object {', '        if len > self.max_object && false {', DIR_T),
 ('crates/store-io-engine/src/directory.rs', '        if data.len() as u64 > self.max_object {', '        if data.len() as u64 > self.max_object && false {', DIR_T),
 ('crates/store-io-win/src/sys.rs', '        Err(e) if is_unsupported(e) => basic().map(|attrs| (attrs, 0)),', '        Err(e) if is_unsupported(e) && false => basic().map(|attrs| (attrs, 0)),', WIN_LIB),
 ('crates/store-io-engine/src/slots.rs', '        let damaged = damaged_copy(status) && !predecessor;', '        let damaged = damaged_copy(status) && !predecessor && false;', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/slots.rs', '        let damaged = damaged_copy(status) && !predecessor;', '        let damaged = damaged_copy(status) && !(predecessor && false);', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/open2.rs', '                let listed = doubt.newer || (doubt.damaged && told) || doubt.erased;', '                let listed = doubt.newer || (doubt.damaged && (told || true)) || doubt.erased;', SLOT_DAMAGE_T),
 ("crates/store-io-engine/src/pace.rs", '        let parts = parts_of(self.key());', '        let parts: Vec<Rc<dyn Collect>> = parts_of(self.key()).into_iter().filter(|_| false).collect();', PACE_T),
 ("crates/store-io-engine/src/pace.rs", '                        if self.issuer.would_admit((self.clock)(), self.leave) {', '                        if self.issuer.would_admit((self.clock)(), self.leave) && false {', PACE_T),
 ("crates/store-io-engine/src/pace.rs", '            if !self.issuer.pacing((self.clock)()).0 {', '            if false {', PACE_T),
 ("crates/store-io-engine/src/pace.rs", '            for p in &parts {\n                p.collect_all()', '            for p in parts.iter().filter(|_| false) {\n                p.collect_all()', PACE_T),
 ("crates/store-io-engine/src/pace.rs", '        if held_of(self.key()) != 0 {', '        if held_of(self.key()) != 0 && false {', PACE_T),
 ("crates/store-io-engine/src/pace.rs", '                        any |= p.collect_one().map_err(|_| ())?;', '                        any |= p.collect_one().unwrap_or(false);', PACE_T),
 ("crates/store-io-engine/src/pace.rs", '        Arc::as_ptr(&self.issuer).cast::<()>() as usize', '        Arc::as_ptr(&self.issuer).cast::<()>() as usize & 0', PACE_T),
 ("crates/store-io-engine/src/pace.rs", '                Some((_, n)) => *n += 1,', '                Some((_, n)) => *n += 0,', PACE_T),
 ("crates/store-io-engine/src/pace.rs", '                h[i].1 = h[i].1.saturating_sub(1);', '                h[i].1 = h[i].1.saturating_sub(0);', PACE_T),
 ("crates/store-io-engine/src/pace.rs", '        let _c = PARTS.try_with(|p| p.borrow_mut().retain(|(_, i, _)| *i != id));', '        let _c = PARTS.try_with(|p| p.borrow_mut().retain(|(_, i, _)| *i != id || true));', PACE_T),
 (QOS_SRC, '                mine == 0 || rec.is_some_and(|r| r.in_flight() < r.budget())', '                mine == 0 || rec.is_some_and(|r| r.in_flight() <= r.budget())', PACE_T),
 (QOS_SRC, '                mine + leave < cap || mine == 0\n            }\n        })', '                mine + leave <= cap || mine == 0\n            }\n        })', PACE_T),
 (STREAM_SRC, '        match self.try_borrow_mut() {\n            Ok(mut c) => c.collect_for_another(false),\n            Err(_) => Ok(false),\n        }', '        self.borrow_mut().collect_for_another(false)', STREAM_UNIT_T),
 (STREAM_SRC, '                self.collect_failed = Some((raw, lost));', '                self.collect_failed = Some((raw, lost)).filter(|_| false);', STREAM_UNIT_T),
 (STREAM_SRC, '                self.wait_failed = Some(raw);\n                for r in', '                self.wait_failed = Some(raw).filter(|_| false);\n                for r in', STREAM_UNIT_T),
 (STREAM_SRC, '                for r in self.ring.iter_mut().flatten() {\n                    r.charge = None;', '                for r in self.ring.iter_mut().flatten().filter(|_| false) {\n                    r.charge = None;', STREAM_UNIT_T),
 (STREAM_SRC, '        if let Some((raw, _)) = self.collect_failed {\n            self.finish();', '        if let Some((raw, _)) = self.collect_failed.filter(|_| false) {\n            self.finish();', STREAM_UNIT_T),
 (STREAM_SRC, '        let _part = pace.map(|p| {', '        let _part = pace.filter(|_| false).map(|p| {', STREAM_UNIT_T),
 (STREAM_SRC, '        match self.try_borrow_mut() {\n            Ok(mut c) => c.collect_for_another(true).map(|_| ()),', '        match Ok::<_, ()>(self.borrow_mut()) {\n            Ok(mut c) => c.collect_for_another(true).map(|_| ()),', STREAM_UNIT_T),
 (STREAM_SRC, '        if self.in_flight == 0 {\n            return Ok(false);\n        }\n        let waited', '        if self.in_flight == 0 && false {\n            return Ok(false);\n        }\n        let waited', STREAM_UNIT_T),
 (STREAM_SRC, '        if let Some((raw, _)) = self.collect_failed {\n            return Err(raw);', '        if let Some((raw, _)) = self.collect_failed.filter(|_| false) {\n            return Err(raw);', STREAM_UNIT_T),
 (STREAM_SRC, '        if self.finished {\n            return Ok(false);\n        }\n        if let Some', '        if self.finished && false {\n            return Ok(false);\n        }\n        if let Some', STREAM_UNIT_T),
 ("crates/store-io-engine/src/pace.rs", '                        if self.issuer.would_admit((self.clock)(), self.leave) {', '                        if self.issuer.would_admit((self.clock)(), self.leave * 0) {', PACE_T),
 ("crates/store-io-engine/src/copy.rs", '        let same = |a: &LiveRegion, b: &LiveRegion| a.id == b.id && a.generation == b.generation;', '        let same = |a: &LiveRegion, b: &LiveRegion| a.id == b.id;', PLAN_T),
 ("crates/store-io-engine/src/copy.rs", '        if let Some(i) = (0..regions.len().max(held.len()))', '        if let Some(i) = (0..regions.len().max(held.len())).filter(|_| false)', PLAN_T),
 ("crates/store-io-engine/src/copy.rs", '        if let Some(i) = (0..regions.len().max(held.len()))', '        if let Some(i) = (0..regions.len().min(held.len()))', PLAN_T),
 ("crates/store-io-engine/src/copy.rs", '        if r.gate.live().is_err() {\n            return Err(refused(NotWrittenCause::StaleGeneration, Some(r.id)));', '        if r.gate.live().is_err() && false {\n            return Err(refused(NotWrittenCause::StaleGeneration, Some(r.id)));', PLAN_T),
 (EXPORTINFO, '    if crc32c(body) != u32_at(crc, 0) {', '    if crc32c(body) != u32_at(crc, 0) && false {', EXPORTINFO_T),
 (EXPORTINFO, '    if r.remaining() != 0 {', '    if r.remaining() != 0 && false {', EXPORTINFO_T),
 (EXPORTINFO, '    if bytes.len() as u64 > max {', '    if bytes.len() as u64 > max && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if flags & !FLAG_WRITABLE != 0 {', '        if flags & !FLAG_WRITABLE != 0 && false {', EXPORTINFO_T),
 (EXPORTINFO, '    if (LOG2_MIN..=LOG2_MAX).contains(&log2) {', '    if (LOG2_MIN..=LOG2_MAX).contains(&log2) || true {', EXPORTINFO_T),
 (EXPORTINFO, '        if r.array::<3>()? != [0; 3] {', '        if r.array::<3>()? != [0; 3] && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if r.array::<16>()? != [0; 16] {', '        if r.array::<16>()? != [0; 16] && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if flags & !R_KNOWN != 0 {', '        if flags & !R_KNOWN != 0 && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if r.u32()? != 0 {', '        if r.u32()? != 0 && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if r.array::<32>()? != [0; 32] {', '        if r.array::<32>()? != [0; 32] && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if flags & R_CAPPED == 0 && cap != 0 {', '        if flags & R_CAPPED == 0 && cap != 0 && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if flags & R_DURABLE == 0 && durable != 0 {', '        if flags & R_DURABLE == 0 && durable != 0 && false {', EXPORTINFO_T),
 (EXPORTINFO, '        let _crcs = items(&mut r, spans, 4)?;', '        let _crcs = items(&mut r, spans.min(0), 4)?;', EXPORTINFO_T),
 (EXPORTINFO, '            RegionName::from_padded(padded(item)).map_err(|_| InfoError::Field("verified"))?;', '            RegionName::from_padded(padded(item)).ok();', EXPORTINFO_T),
 (EXPORTINFO, '        if spans.len() as u64 != rec.spans() {', '        if spans.len() as u64 != rec.spans() && false {', EXPORTINFO_T),
 (EXPORTINFO, '    let omitted = items(&mut r, header.omitted_count, 8)?;', '    let omitted = items(&mut r, header.omitted_count, 4)?;', EXPORTINFO_T),
 (EXPORTINFO, '        if self.generation == 0 {', '        if self.generation == 0 && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if self.cap.is_some_and(|c| c < self.data_size) {', '        if self.cap.is_some_and(|c| c < self.data_size && false) {', EXPORTINFO_T),
 (EXPORTINFO, '            if self.kind != RegionKind::Append || self.full_copy || d > self.data_size {', '            if self.full_copy || d > self.data_size {', EXPORTINFO_T),
 (EXPORTINFO, '            if self.kind != RegionKind::Append || self.full_copy || d > self.data_size {', '            if self.kind != RegionKind::Append || d > self.data_size {', EXPORTINFO_T),
 (EXPORTINFO, '            if self.kind != RegionKind::Append || self.full_copy || d > self.data_size {', '            if self.kind != RegionKind::Append || self.full_copy || d > self.data_size.max(d) {', EXPORTINFO_T),
 (EXPORTINFO, '        if self.object_len.is_some() && !slot {', '        if self.object_len.is_some() && !slot && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if (self.full_copy || self.maybe_older || self.next_used) && slot {', '        if (self.maybe_older || self.next_used) && slot {', EXPORTINFO_T),
 (EXPORTINFO, '        if self.stream_len != stream {', '        if self.stream_len != stream && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if bytes.len() != RECORD_LEN {', '        if bytes.len() < RECORD_LEN {', EXPORTINFO_T),
 (EXPORTINFO, '        rec.check()?;\n        Ok(rec)', '        Ok(rec)', EXPORTINFO_T),
 (EXPORTINFO, '        rec.check()?;\n        if spans.len()', '        if spans.len()', EXPORTINFO_T),
 (EXPORTINFO, '        if x <= prev {', '        if x < prev {', EXPORTINFO_T),
 (EXPORTINFO, '    if !ascending(omitted) {', '    if !ascending(omitted) && false {', EXPORTINFO_T),
 (EXPORTINFO, '    if !ascending(lost.clone()) {', '    if !ascending(lost.clone()) && false {', EXPORTINFO_T),
 (EXPORTINFO, '    if !ascending(stale.clone()) {', '    if !ascending(stale.clone()) && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if l.peek() == Some(&s) {', '        if l.peek() == Some(&s) && false {', EXPORTINFO_T),
 (EXPORTINFO, '    if !ascending(verified) {', '    if !ascending(verified) && false {', EXPORTINFO_T),
 (EXPORTINFO, '    if bytes.len() < HEADER_LEN + 4 {', '    if bytes.len() < HEADER_LEN + 4 && false {', EXPORTINFO_T),
 (EXPORTINFO, '    if bytes[..8] != MAGIC {', '    if bytes[..8] != MAGIC && false {', EXPORTINFO_T),
 (EXPORTINFO, '    if bytes[8..10] != VERSION.to_le_bytes() {', '    if bytes[8..10] != VERSION.to_le_bytes() && false {', EXPORTINFO_T),
 (EXPORTINFO, '    if len as u64 > max {', '    if len as u64 > max && false {', EXPORTINFO_T),
 (EXPORTINFO, '    check_log2(header.block_log2)?;\n    check_lists(', '    let _h = header;\n    check_lists(', EXPORTINFO_T),
 ("crates/store-io-sim/src/world.rs", '        Ok(d.entries.is_empty() && !child)', '        Ok(d.entries.is_empty() && !child.then_some(()).is_some_and(|()| false))', CONF_SIM_T),
 ("crates/store-io-sim/src/world.rs", '        cap.saturating_sub(used)', '        cap.saturating_sub(used.min(0))', SIM_MODEL_T),
 ("crates/store-io-posix/src/posix.rs", '        if name != c"." && name != c".." {', '        if name != c"." {', CONF_NATIVE_T),
 ("crates/store-io-posix/src/posix.rs", '            break if raw.code == 0 { Ok(true) } else { Err(raw) };', '            break if raw.code == 0 { Ok(false) } else { Err(raw) };', CONF_NATIVE_T),
 ("crates/store-io-posix/src/posix.rs", '    Ok(st.f_bavail.saturating_mul(st.f_frsize))', '    Ok(st.f_bavail.saturating_mul(st.f_frsize).min(0))', CONF_NATIVE_T),
 ('crates/store-io-win/src/dir.rs', '            if name == [DOT] || name == [DOT, DOT] {', '            if name == [DOT] {', CONF_NATIVE_T),
 ('crates/store-io-win/src/sys.rs', '        .saturating_mul(u64::from(v.SectorsPerAllocationUnit))', '        .saturating_mul(u64::from(v.SectorsPerAllocationUnit).min(0))', CONF_NATIVE_T),
 ("crates/store-io-sim/src/world.rs", '            .flat_map(|d| d.entries.values().chain(d.durable.values()))', '            .flat_map(|d| d.entries.values().chain(d.durable.values().filter(|_| false)))', SIM_MODEL_T),
 ("crates/store-io-sim/src/world.rs", '        let Some(cap) = self.cfg.faults.capacity else {\n            return u64::MAX;', '        let Some(cap) = self.cfg.faults.capacity else {\n            return 0;', SIM_MODEL_T),
 (EXPORT_SRC, '        if RegionName::new(&self.name).is_err() || self.generation == 0 {', '        if RegionName::new(&self.name).is_err() && false || self.generation == 0 {', EXPORT_T),
 (EXPORT_SRC, '        if RegionName::new(&self.name).is_err() || self.generation == 0 {', '        if RegionName::new(&self.name).is_err() || self.generation == u64::MAX {', EXPORT_T),
 (EXPORT_SRC, '        if block != block_size || !block.is_power_of_two() || !(512..=1 << 16).contains(&block) {', '        if block != block_size && false || !block.is_power_of_two() || !(512..=1 << 16).contains(&block) {', EXPORT_T),
 (EXPORT_SRC, '        if block != block_size || !block.is_power_of_two() || !(512..=1 << 16).contains(&block) {', '        if block != block_size || false || !(512..=1 << 16).contains(&block) {', EXPORT_T),
 (EXPORT_SRC, '        if block != block_size || !block.is_power_of_two() || !(512..=1 << 16).contains(&block) {', '        if block != block_size || !block.is_power_of_two() || !(1..=1 << 16).contains(&block) {', EXPORT_T),
 (EXPORT_SRC, '        if self.data_size % block != 0 {', '        if self.data_size % block > block {', EXPORT_T),
 (EXPORT_SRC, '            if cap < self.data_size || cap % block != 0 {', '            if cap < self.data_size {', EXPORT_T),
 (EXPORT_SRC, '            if cap < self.data_size || cap % block != 0 {', '            if cap % block != 0 {', EXPORT_T),
 (EXPORT_SRC, '            if self.kind != RegionKind::Append || self.full_copy || d > self.data_size {', '            if self.full_copy || d > self.data_size {', EXPORT_T),
 (EXPORT_SRC, '            if self.kind != RegionKind::Append || self.full_copy || d > self.data_size {', '            if self.kind != RegionKind::Append || d > self.data_size {', EXPORT_T),
 (EXPORT_SRC, '            if self.kind != RegionKind::Append || self.full_copy || d > self.data_size {', '            if self.kind != RegionKind::Append || self.full_copy || d > self.data_size.max(d) {', EXPORT_T),
 (EXPORT_SRC, '            if !slot || n > most {', '            if n > most {', EXPORT_T),
 (EXPORT_SRC, '            if !slot || n > most {', '            if !slot || n > most.max(n) {', EXPORT_T),
 (EXPORT_SRC, '        if self.full_copy && slot {', '        if self.full_copy && slot && false {', EXPORT_T),
 (EXPORT_SRC, '        if footprint.is_none() {', '        if footprint.is_none() && false {', EXPORT_T),
 (EXPORT_SRC, '            if (1..names.len()).any(|i| names[..i].contains(&names[i])) {', '            if (1..names.len()).any(|i| names[..i].contains(&names[i])) && false {', EXPORT_T),
 (EXPORT_SRC, '        if !self.inner.read_only {\n            if let Some(f)', '        if self.inner.read_only {\n            if let Some(f)', EXPORT_T),
 (EXPORT_SRC, '.find(|f| f.full.is_some() || f.superseded)', '.find(|f| f.superseded)', EXPORT_T),
 (EXPORT_SRC, '            writable: !self.inner.read_only,', '            writable: true,', EXPORT_T),
 (EXPORT_SRC, '                RegionKind::Slot => max_object(log2_block) as u64,', '                RegionKind::Slot => f.data_size,', EXPORT_T),
 (EXPORT_SRC, '                _ => f.cap.unwrap_or(0).max(f.data_size),', '                _ => f.data_size,', EXPORT_T),
 (EXPORT_SRC, '            total.saturating_add(2 * block).saturating_add(data)', '            total.saturating_add(block).saturating_add(data)', EXPORT_T),
 (EXPORT_SRC, '        r.gate.live().map_err(|why| retired_error(why, r))?;', '        let _ = r.gate.live().map_err(|why| retired_error(why, r));', EXPORT_T),
 (EXPORT_SRC, '            .is_some_and(|o| o.len() > max_object(block.trailing_zeros() as u8))', '            .is_some_and(|o| o.len() > max_object(block.trailing_zeros() as u8) + 64)', EXPORT_T),
 (EXPORT_SRC, "                        .map_or(0, crate::frontier::AppendFrontier::durable)\n                        .min(f.data_size)", "                        .map_or(0, crate::frontier::AppendFrontier::durable)", EXPORT_T),
 (EXPORT_SRC, 'kind == RegionKind::Append && r.footing.positioned()', 'kind == RegionKind::Append && (r.footing.positioned() || true)', EXPORT_T),
 (EXPORT_SRC, '                    Err(e) if too_many(&e) && !settled => {', '                    Err(e) if too_many(&e) && settled => {', EXPORT_T),
 (EXPORT_SRC, '                Some(Err(e)) if too_many(&e) && !settled => {', '                Some(Err(e)) if too_many(&e) && settled => {', EXPORT_T),
 (EXPORT_SRC, '                    settled = false;\n                    sink.data(c)', '                    sink.data(c)', EXPORT_T),
 (EXPORT_SRC, '                    report.offset = got;', '                    report.offset = 0;', EXPORT_T),
 (EXPORT_SRC, '            report.regions += 1;', '            report.regions += 0;', EXPORT_T),
 (EXPORT_SRC, '        sink.finish().map_err(sunk(None))', '        sink.finish().map_err(sunk(None)).or(Ok(()))', EXPORT_T),
 (EXPORT_SRC, '            SinkError::Io(raw) => Error::Io {\n                op: Op::Write,', '            SinkError::Io(raw) => Error::Io {\n                op: Op::Read,', EXPORT_T),
 (EXPORT_SRC, '                Some(Err(e)) => return Err(e.into()),', '                Some(Err(Error::Corruption {\n                    kind: store_io_core::error::CorruptionKind::MediaError,\n                    ..\n                })) => {}\n                Some(Err(e)) => return Err(e.into()),', EXPORT_T),
 ("crates/store-io-engine/src/copy.rs", '            |r: &LiveRegion| subset.is_none_or(|names| names.iter().any(|n| n == r.name.as_str()));', '            |r: &LiveRegion| subset.is_none_or(|names| names.iter().any(|n| n == r.name.as_str()) || true);', EXPORT_T),
 ("crates/store-io-engine/src/copy.rs", '        let held: Vec<_> = all.iter().filter(|r| picked(r)).cloned().collect();', '        let held: Vec<_> = all.iter().filter(|r| picked(r) || true).cloned().collect();', EXPORT_T),
 ("crates/store-io-engine/src/copy.rs", '                .find(|n| !held.iter().any(|r| r.name.as_str() == n.as_str()))', '                .find(|n| !held.iter().any(|r| r.name.as_str() == n.as_str()) && false)', EXPORT_T),
 ("crates/store-io-engine/src/copy.rs", '                    .is_none_or(|v2| v2.holds.iter().any(|h| h.id() == id))', '                    .is_none_or(|_v2| id == id)', EXPORT_T),
 (STREAM_SRC, '        if first {\n            c.cur = 0;', '        if first && false {\n            c.cur = 0;', EXPORT_T),
 (STREAM_SRC, '                        return file + (at - base);', '                        return file + at;', EXPORT_T),
 (STREAM_SRC, '                        return base + len - at;', '                        return u64::MAX;', EXPORT_T),
 (STREAM_SRC, '        if home.lent >= c.lend {', '        if home.lent >= c.lend + 64 {', EXPORT_T),
 (EXPORT_SRC, '            if let Some(f) = plan.facts.iter().find(|f| f.full.is_some() || f.superseded) {', '            if let Some(f) = plan.facts.iter().find(|f| f.full.is_some()) {', EXPORT_T),
 (EXPORT_SRC, '!(512..=1 << 16).contains(&block)', '!(512..=1 << 17).contains(&block)', EXPORT_T),
 (COPY_SRC, '            if names.is_empty() {\n                return Err(crate::io::wrong_options(', '            if names.is_empty() && false {\n                return Err(crate::io::wrong_options(', EXPORT_T),
 (COPY_SRC, '                if let Some(u) = meta.unavailable.iter().find(|u| u.name == **n) {', '                if let Some(u) = meta.unavailable.iter().find(|u| u.name == **n && false) {', EXPORT_T),
 (FILE_SINK_SRC, '        if !platform.dir_is_empty(&d).map_err(|raw| io(Op::Open, raw))? {', '        if !platform.dir_is_empty(&d).map_err(|raw| io(Op::Open, raw))? && false {', FILE_SINK_T),
 (FILE_SINK_SRC, '                c.part_failed(told(e), offset);', '                if false {\n                    c.part_failed(told(e), offset);\n                }', FILE_SINK_T),
 (FILE_SINK_SRC, '        if self.index >= header.region_count || info.validate(header.block_size).is_err() {', '        if false || info.validate(header.block_size).is_err() {', FILE_SINK_T),
 (FILE_SINK_SRC, '        if self.index >= header.region_count || info.validate(header.block_size).is_err() {', '        if self.index >= header.region_count || info.validate(header.block_size).is_err() && false {', FILE_SINK_T),
 (FILE_SINK_SRC, '        if self.done.iter().any(|(r, _)| r.name.as_str() == info.name) {', '        if self.done.iter().any(|(r, _)| r.name.as_str() == info.name) && false {', FILE_SINK_T),
 (FILE_SINK_SRC, '        (charged <= header.total).then_some(charged)', '        (charged <= header.total.max(charged)).then_some(charged)', FILE_SINK_T),
 (FILE_SINK_SRC, '                    Ok(n) if n == w.len => {\n                        // Its parts', '                    Ok(n) if n <= w.len => {\n                        // Its parts', FILE_SINK_LIB),
 (FILE_SINK_SRC, '        if self.len == SPAN {', '        if self.len == SPAN / 2 {', FILE_SINK_T),
 (FILE_SINK_SRC, '        if self.len > 0 {\n            self.done.push(self.crc);', '        if self.len > 0 && false {\n            self.done.push(self.crc);', FILE_SINK_T),
 (FILE_SINK_SRC, '        self.platform\n            .set_len(file, len)\n            .map_err(|raw| io(Op::Allocate, raw))?;\n', '        if false {\n            self.platform\n                .set_len(file, len)\n                .map_err(|raw| io(Op::Allocate, raw))?;\n        }\n', FILE_SINK_T),
 (FILE_SINK_SRC, '        self.platform\n            .flush_all(file)\n            .map_err(|raw| io(Op::FlushAll, raw))\n    }', '        let _ = file;\n        Ok(())\n    }', FILE_SINK_T),
 (FILE_SINK_SRC, '        self.platform\n            .sync_dir(&self.dir)\n            .map_err(|raw| io(Op::SyncDir, raw))\n    }', '        if false {\n            self.platform\n                .sync_dir(&self.dir)\n                .map_err(|raw| io(Op::SyncDir, raw))?;\n        }\n        Ok(())\n    }', FILE_SINK_T),
 (FILE_SINK_SRC, '        if !block.is_power_of_two() || !(512..=1 << 16).contains(&block) {\n            return Err(refusal());', '        if (!block.is_power_of_two() || !(512..=1 << 16).contains(&block)) && false {\n            return Err(refusal());', FILE_SINK_T),
 (FILE_SINK_SRC, '        if header.region_count > crate::v2::MAX_REGION_CAPACITY {', '        if header.region_count > crate::v2::MAX_REGION_CAPACITY && false {', FILE_SINK_T),
 (FILE_SINK_SRC, '        if free < header.total {', '        if free < header.total && false {', FILE_SINK_T),
 (FILE_SINK_SRC, '        if self.index != header.region_count || self.charged > header.total {', '        if self.index != header.region_count && false || self.charged > header.total {', FILE_SINK_T),
 (FILE_SINK_SRC, '        if self.state != State::Fresh {', '        if self.state != State::Fresh && false {', FILE_SINK_T),
 (FILE_SINK_SRC, '    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {\n        if !matches!(self.state, State::Begun | State::Ended) {', '    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {\n        if !matches!(self.state, State::Begun | State::Ended) && false {', FILE_SINK_T),
 (FILE_SINK_SRC, '        if chunk.offset() != written || n > declared - written {', '        if n > declared - written {', FILE_SINK_T),
 (FILE_SINK_SRC, '        if written != declared {', '        if written != declared && false {', FILE_SINK_T),
 (EXPORT_SRC, '                        } else {\n                            f.offset\n                        };', '                        } else {\n                            f.offset.min(0)\n                        };', FILE_SINK_T),
 (EXPORT_SRC, '                        report.region = Some(r.name.clone());', '                        report.region = Some(r.name.clone()).filter(|_| false);', FILE_SINK_T),
 (EXPORT_SRC, '                    stop.error = f.error.clone();\n                }\n                clamp(report);', '                    if false {\n                        stop.error = f.error.clone();\n                    }\n                }\n                clamp(report);', FILE_SINK_T),
 (EXPORT_SRC, '                if let Some(f) = &failure {\n                    clamp(report);', '                if let Some(f) = failure.as_ref().filter(|_| false) {\n                    clamp(report);', FILE_SINK_T),
 (EXPORT_SRC, '                if !call.all_finished() {', '                if !call.all_finished() && false {', FILE_SINK_T),
 (FILE_SINK_SRC, '            if !self.admit_failed {', '            if !self.admit_failed || true {', FILE_SINK_LIB),
 (FILE_SINK_SRC, '            self.id = c.sink_bound();', '            if false {\n                self.id = c.sink_bound();\n            }', FILE_SINK_T),
 (EXPORT_SRC, '        let _bound = call::bind(&call);', '        let _bound = Some(call::bind(&call)).filter(|_| false);', FILE_SINK_T),
 (EXPORT_SRC, '                    report.regions = i;', '                    report.regions = i.max(report.regions);', FILE_SINK_T),
 (FILE_SINK_SRC, '                self.stage_tail = crc32c_append(self.stage_tail, t);', '                self.stage_tail = crc32c_append(0, t);', FILE_SINK_LIB),
 (CALL_SRC, '        if f.is_none() {', '        if f.is_none() || true {', FILE_SINK_T),
 (FILE_SINK_SRC, '        self.platform\n            .set_len(file, len)\n            .map_err(|raw| io(Op::Allocate, raw))?;\n        self.platform\n            .flush_all(file)\n            .map_err(|raw| io(Op::FlushAll, raw))\n    }', '        self.platform\n            .flush_all(file)\n            .map_err(|raw| io(Op::FlushAll, raw))?;\n        self.platform\n            .set_len(file, len)\n            .map_err(|raw| io(Op::Allocate, raw))\n    }', FILE_SINK_T),
 (FILE_SINK_SRC, '        self.sync_dir()?;\n        for (_, at) in self.unsynced.drain(..) {', '        if false {\n            self.sync_dir()?;\n        }\n        for (_, at) in self.unsynced.drain(..) {', FILE_SINK_T),
 (EXPORT_SRC, '                if let Some(b) = call.base(i) {\n                    report.bytes = report.bytes.min(b.saturating_add(report.offset));', '                if let Some(b) = call.base(i) {\n                    report.bytes = report.bytes.min(b.saturating_add(report.offset)).max(report.bytes);', ['-p', 'store-io-engine', '--test', 'file_sink', '--test', 'store_sink']),
 (EXPORT_SRC, '                            report.bytes = report.bytes.min(b);', '                            report.bytes = report.bytes.min(b).max(report.bytes);', FILE_SINK_T),
 (EXPORT_SRC, '            call.enter(index, report.bytes);', '            if false {\n                call.enter(index, report.bytes);\n            }', FILE_SINK_T),
 (EXPORT_SRC, '            call.leave(index.saturating_add(1));', '            if false {\n                call.leave(index.saturating_add(1));\n            }', FILE_SINK_T),
 (FILE_SOURCE_SRC, '        if crc != u32::from_le_bytes(tail) {', '        if crc != u32::from_le_bytes(tail) && false {', IMPORT_T),
 (FILE_SOURCE_SRC, '            if !all {', '            if !all && false {', IMPORT_T),
 (FILE_SOURCE_SRC, '        if size != rec.stream_len {', '        if size != rec.stream_len && false {', IMPORT_T),
 (FILE_SOURCE_SRC, '            if sum != want {', '            if sum != want && false {', IMPORT_T),
 (FILE_SOURCE_SRC, '            State::InRegion => self.read_at == self.stream_len,', '            State::InRegion => self.read_at <= self.stream_len,', IMPORT_T),
 (RESTORE_SRC, '        if free < header.total {', '        if free < header.total && false {', RESTORE_T),
 (IMPORT_SRC, '            // Fewer regions than the header counts.\n            return Err(invalid());', '            // Fewer regions than the header counts.\n            break;', IMPORT_T),
 (RESTORE_SRC, '        info.validate(self.block)?;', '        let _v = info.validate(self.block);', RESTORE_T),
 (RESTORE_SRC, '        if !self.names.insert(info.name.clone()) {', '        if !self.names.insert(info.name.clone()) && false {', RESTORE_T),
 (RESTORE_SRC, '            .filter(|&c| c <= self.total)', '            .filter(|&c| c <= self.total.max(c))', RESTORE_T),
 (IMPORT_SRC, '    if source.next_region().map_err(src)?.is_some() {', '    if source.next_region().map_err(src)?.is_some() && false {', IMPORT_T),
 (IMPORT_SRC, '        if n == 0 || n > want {\n            return Err(invalid());', '        if n == 0 || n > want {\n            break;', IMPORT_T),
 (IMPORT_SRC, '        if n == 0 || n > want {', '        if n == 0 || n > want.max(n) {', IMPORT_T),
 (IMPORT_SRC, '        _ => Err(invalid()),', '        _ => Ok(()),', IMPORT_T),
 ('crates/store-io-engine/src/provision2.rs', '            let index = (self.at + n as u64).saturating_sub(2 * block);', '            let index = (self.at + n as u64).saturating_sub(2 * block).min(0);', RESTORE_T),
 (PROVISION_SRC, '((p.lone_piece(chunk as usize) as u64).min(chunk) / block * block).max(block)', '((p.lone_piece(chunk as usize) as u64).min(chunk.max(1 << 20)) / block * block).max(block)', IMPORT_T),
 (EXPORT_SRC, '        info.validate(block_size)?;', '        let _v = info.validate(block_size);', IMPORT_T),
 (EXPORT_SRC, '            object_len: rec.object_len.map(u64::from),', '            object_len: rec.object_len.filter(|&n| n > 0).map(u64::from),', IMPORT_T),
 (EXPORT_SRC, '        rec.check().map_err(|_| bad())?;', '        let _c = rec.check().map_err(|_| bad());', IMPORT_T),
 (EXPORT_SRC, '        if !block.is_power_of_two() {\n            return Err(bad());\n        }\n        let mut omitted', '        if !block.is_power_of_two() && false {\n            return Err(bad());\n        }\n        let mut omitted', IMPORT_T),
 (EXPORTINFO, '    if used != body.len() {', '    if used != body.len() && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if flags & R_OBJECT == 0 && object_len != 0 {', '        if flags & R_OBJECT == 0 && object_len != 0 && false {', EXPORTINFO_T),
 (EXPORTINFO, '        if self.object_len.is_some() {\n            flags |= R_OBJECT;', '        if self.object_len.is_some() && false {\n            flags |= R_OBJECT;', EXPORTINFO_T),
 (EXPORTINFO, '            object_len: (flags & R_OBJECT != 0).then_some(object_len),', '            object_len: Some(object_len),', EXPORTINFO_T),
 (EXPORT_SRC, '                None => None,', '                None => Some(0),', IMPORT_T),
 (RESTORE_SRC, '        if info.object_len.is_some() {', '        if info.object_len.is_some_and(|n| n > 0) {', RESTORE_T),
 (FILE_SOURCE_SRC, '            if self.crc_at != body || self.run_crc != self.want_crc {', '            if (self.crc_at != body || self.run_crc != self.want_crc) && false {', IMPORT_T),
 (FILE_SOURCE_SRC, '        info.validate(header.block_size)\n            .map_err(', '        Ok::<(), Error>(())\n            .map_err(', IMPORT_T),
 (FILE_SOURCE_SRC, '        if counts.iter().any(|&c| c > MAX_ITEMS) {', '        if counts.iter().any(|&c| c > MAX_ITEMS) && false {', IMPORT_T),
 (FILE_SOURCE_SRC, '        if head as u64 > body {', '        if head as u64 > body && false {', IMPORT_T),
 (FILE_SOURCE_SRC, '            .filter(|&n| n <= body)', '            .filter(|&n| n <= body.max(n))', IMPORT_T),
 (FILE_SOURCE_SRC, '        if len < (HEADER_LEN + 4) as u64 || len > MAX_LEN {', '        if len > MAX_LEN {', IMPORT_T),
 (FILE_SOURCE_SRC, '        if self.state != State::Fresh {', '        if self.state != State::Fresh && false {', IMPORT_T),
 (FILE_SOURCE_SRC, '        if self.state != State::InRegion {', '        if self.state != State::InRegion && false {', IMPORT_T),
 (FILE_SOURCE_SRC, '        (piece / block * block).max(block).min(SPAN) as usize', '        piece.max(block).min(SPAN) as usize', IMPORT_T),
 (RESTORE_SRC, '    if !block.is_power_of_two()\n        ||', '    if !block.is_power_of_two() && false\n        ||', RESTORE_T),
 (RESTORE_SRC, '        || !(512..=1 << 16).contains(&block)', '        || !(512..=1 << 17).contains(&block)', RESTORE_T),
 (RESTORE_SRC, '        || header.region_count > crate::v2::MAX_REGION_CAPACITY', '        || header.region_count > crate::v2::MAX_REGION_CAPACITY.max(header.region_count)', RESTORE_T),
 (RESTORE_SRC, '        if store.report().block_size != block {', '        if store.report().block_size != block && false {', RESTORE_T),
 (TARGET_SRC, '        holds_store()?;\n        let stamp = name(', '        let stamp = name(', IMPORT_T),
 (PROVISION_SRC, '((p.lone_piece(chunk as usize) as u64).min(chunk) / block * block).max(block)', '(p.lone_piece(chunk as usize) as u64).min(chunk).max(block)', IMPORT_T),
 (FILE_SOURCE_SRC, '            if view.header != h {', '            if view.header != h && false {', IMPORT_T),
 (FILE_SOURCE_SRC, '            if n < want {\n                break;', '            if n < want && false {\n                break;', IMPORT_T),
 (FILE_SOURCE_SRC, 'is_some_and(|&stream| v.len <= stream)', 'is_some_and(|&stream| v.len <= stream.max(v.len))', IMPORT_T),
 (STORE_SINK_SRC, '        if self.state != State::Fresh {', '        if self.state != State::Fresh && false {', STORE_SINK_T),
 (STORE_SINK_SRC, '    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {\n        self.mark = crate::pace::admissions_ended();\n        if !matches!(self.state, State::Begun | State::Ended) {', '    fn region(&mut self, info: &RegionInfo) -> Result<(), SinkError> {\n        self.mark = crate::pace::admissions_ended();\n        if !matches!(self.state, State::Begun | State::Ended) && false {', STORE_SINK_T),
 (STORE_SINK_SRC, '    fn finish(&mut self) -> Result<(), SinkError> {\n        self.mark = crate::pace::admissions_ended();\n        if !matches!(self.state, State::Begun | State::Ended) {', '    fn finish(&mut self) -> Result<(), SinkError> {\n        self.mark = crate::pace::admissions_ended();\n        if !matches!(self.state, State::Begun | State::Ended) && false {', STORE_SINK_T),
 (STORE_SINK_SRC, '        if chunk.offset() != written || n > declared - written {', '        if (chunk.offset() != written && false) || n > declared - written {', STORE_SINK_T),
 (STORE_SINK_SRC, '        if written != declared {', '        if written != declared && false {', STORE_SINK_T),
 (STORE_SINK_SRC, '        let ended = crate::pace::admissions_ended() != self.mark;', '        let ended = crate::pace::admissions_ended() == self.mark;', STORE_SINK_T),
 ('crates/store-io-engine/src/pace.rs', '            let _n = ENDED.try_with(|n| n.set(n.get().wrapping_add(1)));', '            let _n = ENDED.try_with(|n| n.set(n.get().wrapping_add(0)));', STORE_SINK_LIB),
 (STORE_SINK_SRC, '        if self.state != State::Finished {\n            self.state = State::Failed;', '        if self.state != State::Finished || true {\n            self.state = State::Failed;', STORE_SINK_T),
 (STORE_SINK_SRC, '                self.id = c.sink_bound();\n', '                self.id = 0;\n', STORE_SINK_T),
 (STORE_SINK_SRC, '                if let Some(c) = &self.call {\n                    c.sink_finished();\n                }\n', '', STORE_SINK_T),
 (STORE_SINK_SRC, '        check_header(header)?;', '        let _c = check_header(header);', STORE_SINK_T),
 (STORE_SINK_SRC, '            RegionKind::Slot => Cur::Slot(Vec::new()),', '            RegionKind::Slot if false => Cur::Slot(Vec::new()),', STORE_SINK_T),
 (RESTORE_SRC, '        if self.admitted >= self.count {', '        if self.admitted >= self.count && false {', STORE_SINK_T),
 (RESTORE_SRC, '        if self.admitted != self.count {', '        if self.admitted != self.count && false {', STORE_SINK_T),
 (IMPORT_SRC, '    if info.kind == RegionKind::Slot {', '    if info.kind == RegionKind::Slot && false {', IMPORT_T),
 ('crates/store-io-engine/src/provision2.rs', '        if (n as u64) < len {', '        if (n as u64) < len && false {', RESTORE_T),
 ('crates/store-io-engine/src/provision2.rs', '        self.write_piece()?;\n        let store = self.holds.store.clone();', '        let store = self.holds.store.clone();', RESTORE_T),
 ('crates/store-io-engine/src/provision2.rs', '                let z = (2 * block).saturating_sub(self.at).min(len) as usize;', '                let z = (2 * block).saturating_sub(self.at).min(len) as usize * 0;', RESTORE_T),
 ('crates/store-io-engine/src/provision2.rs', '                (2 * block).saturating_sub(written),', '                (2 * block).saturating_sub(written) & 0,', COPY_SINK_T),
 # (The fill piece's admission skipped: the same mutant is the pace
 # tests' entry above; since V6f3 the sink's own writes do not pass it.)
 (EXPORT_SRC, '                            report.offset.min(f.offset)\n', '                            f.offset\n', STORE_SINK_T),
 (EXPORT_SRC, '                if let Some(w) = call.written_up_to(i, Some(report.offset)) {', '                if let Some(w) = call.written_up_to(i, Some(report.offset)).filter(|_| false) {', STORE_SINK_T),
 (EXPORT_SRC, '                if let Some(w) = call.written_up_to(i, Some(report.offset)) {', '                if let Some(w) = call.written_up_to(i, None) {', FILE_SINK_T),
 (STORE_SINK_SRC, '            c.wrote(self.id, self.written().min(declared));', '            let _w = (&c, declared);', STORE_SINK_T),
 (FILE_SINK_SRC, '                    c.wrote(self.id, self.written().min(declared));', '                    let _w = (&c, declared, self.written());', STORE_SINK_T),
 (STORE_SINK_SRC, '        self.header = Some(header.clone());', '        let _h = header;', STORE_SINK_T),
 ('crates/store-io-engine/src/provision2.rs', '        if len <= now {', '        if len <= now.max(len) {', RESTORE_T),
 (STORE_SINK_SRC, '            Err(e) => {\n                let at = self.failed_at().min(declared);\n                if let Some(c) = &self.call {\n                    c.wrote(self.id, at);\n                }\n                Err(self.fail(e, at))\n            }\n        }\n    }\n\n    /// Waits until', '            Err(e) => {\n                let at = self.failed_at().min(0);\n                if let Some(c) = &self.call {\n                    c.wrote(self.id, at);\n                }\n                Err(self.fail(e, at))\n            }\n        }\n    }\n\n    /// Waits until', STORE_SINK_T),
 (STORE_SINK_SRC, '        let before = self.written().min(declared);', '        let before = self.written().min(0);', STORE_SINK_T),
 # V6f3: StoreSink's writes in flight.
 (STORE_SINK_SRC, '            Some(s) => s.fill_written(result, u64::MAX, abandoned),', '            Some(_) => {\n                let _ = (result, abandoned);\n                Ok(())\n            }', STORE_SINK_LIB),
 (STORE_SINK_SRC, '        let _quiet = self.quiesce();', '        let _quiet = ();', STORE_SINK_LIB),
 (STORE_SINK_SRC, '                        Some((Err(*raw), ws.failed_again))', '                        Some((Err(*raw), false))', STORE_SINK_LIB),
 (STORE_SINK_SRC, '        self.piece = ((piece as u64).min(most) / block * block).max(block) as usize;', '        self.piece = (piece as u64).max(block).next_power_of_two().min(most) as usize;', STORE_SINK_LIB),
 (STORE_SINK_SRC, '                        self.mark = crate::pace::admissions_ended();\n', '', STORE_SINK_LIB),
 (STORE_SINK_SRC, '        Error::Io { raw, .. } => crate::store::space_err(Op::Write, raw, 0),', '        Error::Io { raw, .. } => io(Op::Write, raw),', STORE_SINK_LIB),
 (STORE_SINK_SRC, '                let _live = p.finish_written(want)?;', '                let _live = p.finish_written(want - self.block)?;', STORE_SINK_T),
    ('crates/store-io-format/src/fill.rs', '            let skip = (index % 8) as usize;', '            let skip = 0usize;', STORE_SINK_LIB),
 (CALL_SRC, '        if let Some(n) = self.ended.borrow_mut().get_mut(id) {\n            if *n == region {', '        if let Some(n) = self.ended.borrow_mut().get_mut(id) {\n            if *n <= region {', ['-p', 'store-io-engine', '--test', 'file_sink', '--test', 'store_sink']),
 (CALL_SRC, '        if let Some(n) = self.whole.borrow_mut().get_mut(id) {\n            if *n == region {', '        if let Some(n) = self.whole.borrow_mut().get_mut(id) {\n            if *n <= region {', FILE_SINK_T),
 (EXPORT_SRC, '                if i < named.unwrap_or(report.regions) {', '                if i < named.unwrap_or(report.regions) && false {', ['-p', 'store-io-engine', '--lib', 'store_sink::']),
 (EXPORT_SRC, '                    clamp(report);\n                    return Err(Stop::from(not_written(', '                    return Err(Stop::from(not_written(', ['-p', 'store-io-engine', '--lib', 'store_sink::']),
 (FILE_SINK_SRC, '                if let Some(c) = &self.call {\n                    c.region_written(self.id);\n                }\n', '', FILE_SINK_T),
 (STORE_SINK_SRC, '                if let Some(c) = &self.call {\n                    c.region_ended(self.id);\n', '                if let Some(c) = self.call.as_ref().filter(|_| false) {\n                    c.region_ended(self.id);\n', STORE_SINK_T),
 ('crates/store-io-engine/src/provision2.rs', '        let rest = buf.as_slice()[now as usize..len as usize].to_vec();', '        let rest = buf.as_slice()[(now as usize).min(0)..len as usize].to_vec();', RESTORE_T),
 (STORE_SINK_SRC, '        check_header(header)?;\n        self.header = Some(header.clone());', '        self.header = Some(header.clone());\n        check_header(header)?;', STORE_SINK_T),
 (EXPORT_SRC, '                    report.regions = i;', '                    report.regions = i.max(report.regions);', STORE_SINK_T),
 (EXPORT_SRC, '                    report.region = plan.facts.get(i).map(|f| f.name.clone());', '                    report.region = report.region.take().or_else(|| plan.facts.get(i).map(|f| f.name.clone()));', ['-p', 'store-io-engine', '--test', 'file_sink', '--test', 'store_sink']),
 (EXPORT_SRC, '                    report.offset = call.written_up_to(n, whole).unwrap_or(0);', '                    report.offset = call.written_up_to(n, whole).unwrap_or(0).min(0);', ['-p', 'store-io-engine', '--test', 'file_sink', '--test', 'store_sink']),
 (EXPORT_SRC, '                    if let Some(b) = call.base(n) {\n                        report.bytes = report.bytes.min(b.saturating_add(report.offset));', '                    if let Some(b) = call.base(n) {\n                        report.bytes = report.bytes.min(b.saturating_add(report.offset)).max(report.bytes);', ['-p', 'store-io-engine', '--test', 'file_sink', '--test', 'store_sink']),
 (EXPORT_SRC, '                if i < named.unwrap_or(report.regions) {', '                if i < named.unwrap_or(report.regions) && false {', ['-p', 'store-io-engine', '--test', 'file_sink', '--test', 'store_sink']),
 (SIMP, '            open == 0,', '            open == open,', FORK_T),
 (SIMW, '        let _n = self.live.fetch_add(1, std::sync::atomic::Ordering::Relaxed);', '        let _n = self.live.fetch_add(0, std::sync::atomic::Ordering::Relaxed);', FORK_T),
 (SIMW, '        let _n = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);', '        let _n = self.0.fetch_add(0, std::sync::atomic::Ordering::Relaxed);', FORK_T),
 (SIMW, '        let _n = self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);', '        let _n = self.0.fetch_sub(0, std::sync::atomic::Ordering::Relaxed);', FORK_T),
 (SIMW, '        w.id = WORLDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);', '        let _id = WORLDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);', FORK_T),
 (SIMW, '        w.live = std::sync::Arc::default();\n', '', FORK_T),
 (SIMW, '        w.submit_probe = SubmitProbe::default();\n', '', FORK_T),
 (SIMW, '        w.release_probe = SubmitProbe::default();\n', '', FORK_T),
 (SIMW, '        w.lock_probe = SubmitProbe::default();\n', '', FORK_T),
 (SIMW, '        w.step_probe = StepProbe::default();\n', '', FORK_T),
 # V6e (D-171): FileSink's writes in flight together, each data file
 # allocated before its writes.
 (FILE_SINK_SRC, '            if self.failed.is_some() {\n                self.failed_again', '            if false {\n                self.failed_again', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                self.failed_again |= result != Ok(w.len);', '                self.failed_again |= false;', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                    Ok(n) if n == w.len && w.offset != self.done_to => {', '                    Ok(n) if n == w.len && w.offset != self.done_to && false => {', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                    Err(raw) => self.failed = Some((io(Op::Write, raw), w.offset)),', '                    Err(_) => {}', FILE_SINK_T),
 (FILE_SINK_SRC, '            ws.done_to = 0;', '            let _ = ws.done_to;', FILE_SINK_T),
 (FILE_SINK_SRC, '        if len > 0 {\n            self.platform\n                .allocate(&file, len)', '        if len > 0 && false {\n            self.platform\n                .allocate(&file, len)', FILE_SINK_T),
 (FILE_SINK_SRC, '        self.drain_stage(false)?;\n        self.settle_writes()?;\n', '        self.drain_stage(false)?;\n', FILE_SINK_T),
 (FILE_SINK_SRC, '        self.drain_stage(true)?;\n        self.settle_writes()?;\n', '        self.drain_stage(true)?;\n', FILE_SINK_T),
 # V6e review (D-171): the sink's own collection inside an admission, a
 # failed sink's writes collected, a region not made durable.
 (FILE_SINK_SRC, '                    self.failure_of(w)?;\n                    self.admit_failed = true;', '                    let _f = self.failure_of(w);\n                    self.admit_failed = true;', FILE_SINK_LIB),
 (FILE_SINK_SRC, '        // charge released).\n        self.failure_of(w)?;', '        // charge released).\n        let _f = self.failure_of(w);', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                if self.failed.is_none() {\n                    self.failed = Some((io(Op::Write, raw), lost));', '                if false {\n                    self.failed = Some((io(Op::Write, raw), lost));', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                let _waited = ws.wait_all();\n            }\n        }\n        let shown = shown(&e);', '                let _waited = ws.reap();\n            }\n        }\n        let shown = shown(&e);', FILE_SINK_LIB),
 (FILE_SINK_SRC, '    fn drop(&mut self) {\n        if let Some(w) = &self.writes {\n            if let Ok(mut ws) = w.try_borrow_mut() {\n                let _waited = ws.wait_all();', '    fn drop(&mut self) {\n        if let Some(w) = &self.writes {\n            if let Ok(mut ws) = w.try_borrow_mut() {\n                let _waited = ws.reap();', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                let at = if self.writes_failed() {', '                let at = if self.writes_failed() || true {', FILE_SINK_T),
 # After 0.6.0: a caller's scan of class Read (scan_with) reads unpaced.
 (SCAN_SRC, '            IoClass::Read => None,', '            IoClass::Read => self.inner.domain.new_pace(),', QOS_STORE_T),
 (SCAN_SRC, '        let capped = calls_store || pace.is_some();', '        let capped = pace.is_some();', SCAN_TEST),
 # V6f2a (D-175): FileSink writes whole chunks from their own buffers.
 (FILE_SINK_SRC, '        if !self.direct_ok(&chunk) {', '        if !self.direct_ok(&chunk) || true {', FILE_SINK_LIB),
 (FILE_SINK_SRC, '        if chunk.stream_lent() >= self.lend {', '        if chunk.stream_lent() > self.lend {', FILE_SINK_LIB),
 (FILE_SINK_SRC, '            && n % block == 0\n', '', FILE_SINK_LIB),
 (FILE_SINK_SRC, '            && self.fill % block == 0\n', '', FILE_SINK_LIB),
 (FILE_SINK_SRC, '            if ws.chunks() < before {', '            if true {', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                if buf.is_some() {', '                if false {', FILE_SINK_LIB),
 (STREAM_SRC, '        debug_assert!(self.lent > 0, "a buffer lost that was not lent");\n        self.lent = self.lent.saturating_sub(1);', '        debug_assert!(self.lent > 0, "a buffer lost that was not lent");', STREAM_UNIT_T),
 # D-177: a read stream reads one at a time when its reads complete inline.
 (STREAM_SRC, '        if self.inline >= depth && !self.pooled {', '        if self.inline >= depth && !self.pooled && false {', STREAM_UNIT_T),
 (STREAM_SRC, '                self.inline = 0;\n                self.window = depth;', '                self.inline = 0;', STREAM_UNIT_T),
 (STREAM_SRC, '        let window = self.window.clamp(1, self.depth()) as u64;', '        let window = self.depth() as u64;', STREAM_UNIT_T),
 # V6f2b (D-178): an export's queues on the platform's worker threads.
 ('crates/store-io-posix/src/lib.rs', '.with_fallbacks(super::io_uring_fallbacks())', '', ["-p", "store-io-posix", "--test", "uring"]),
 ('crates/store-io-posix/src/lib.rs', '            let pooled = cfg.owner == Owner::Pool;', '            let pooled = cfg.owner == Owner::Pool && false;', ["-p", "store-io-posix", "--test", "uring"]),
 (FILE_SINK_SRC, '.with_owner(crate::submitter::bulk_owner(&ev)),', '.with_owner(store_io_platform::Owner::Thread),', FILE_SINK_T),
 (STREAM_SRC, '            crate::submitter::bulk_owner(&self.inner.report.evidence)\n        } else {', '            store_io_platform::Owner::Thread\n        } else {', FILE_SINK_T),
 ('crates/store-io-engine/src/submitter/mod.rs', '    if ev.device.bus == store_io_core::evidence::Bus::Ram {', '    if ev.device.bus == store_io_core::evidence::Bus::Ram && false {', FILE_SINK_T),
 (STREAM_SRC, '        if self.inline >= depth && !self.pooled {', '        if self.inline >= depth && (!self.pooled || true) {', STREAM_UNIT_T),
 ('crates/store-io-posix/src/lib.rs', '            } else if cfg.parallel || pooled {', '            } else if cfg.parallel {', ["-p", "store-io-posix", "--test", "pool"]),
 # V6f2c (D-180): the span CRCs taken where the bytes are written.
 (FILE_SINK_SRC, '    usize::try_from(left).map_or(len, |l| l.min(len))', '    usize::try_from(left).map_or(len, |_l| len)', FILE_SINK_LIB),
 (FILE_SINK_SRC, '            crc32c_combine(self.crc, crc, len)', '            crc32c_combine(self.crc, crc, len / 2)', FILE_SINK_LIB),
 (FILE_SINK_SRC, '        let fits = offset == self.at\n', '        let fits = offset == offset\n', FILE_SINK_LIB),
 (FILE_SINK_SRC, '            && (cut == len || cut == room)\n', '', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                self.stage_head = crc32c_append(self.stage_head, h);', '                self.stage_head = crc32c_append(self.stage_head, &h[h.len().min(1)..]);', FILE_SINK_LIB),
 (FILE_SINK_SRC, '        self.stage_head = 0;\n        self.stage_tail = 0;\n', '', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                            w.sum = Sum::Ready(p);', '                            let _ = p;', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                cut: self.stage_cut.min(data),', '                cut: self.stage_cut,', FILE_SINK_LIB),
 (FILE_SINK_SRC, '.min(SPAN) as usize', ' as usize', FILE_SINK_LIB),
 (FILE_SINK_SRC, '        if joined != declared {', '        if joined != joined {', FILE_SINK_LIB),
 (FILE_SINK_SRC, '    let reported = digest.and_then(|d| {', '    let reported = digest.filter(|_| false).and_then(|d| {', ["-p", "store-io-engine", "--test", "import"]),
 (FILE_SINK_SRC, '            Some(own) if own != p => None,', '            Some(own) if own != p && false => None,', FILE_SINK_LIB),
 ('crates/store-io-engine/src/exec.rs', '            Some(d) => self.core.queue.submit_digested(op, qtag, d),', '            Some(_) => self.core.queue.submit(op, qtag),', FILE_SINK_T),
 ('crates/store-io-engine/src/exec.rs', '.push_digested(Completion { tag, ..c }, digest)', '.push_digested(Completion { tag, ..c }, digest.filter(|_| false))', ["-p", "store-io-engine", "--test", "import"]),
 ('crates/store-io-platform/src/lib.rs', '        self.digests.clear();\n        self.items.drain(..)', '        self.items.drain(..)', ["-p", "store-io-platform"]),
 ('crates/store-io-platform/src/lib.rs', 'bytes.split_at(self.cut.min(bytes.len()))', 'bytes.split_at(self.cut.min(bytes.len()) / 2)', ["-p", "store-io-platform"]),
 ('crates/store-io-format/src/crc32c.rs', '    mult_mod_p(x_pow_8n_u64(len_b), crc_a) ^ crc_b\n', '    mult_mod_p(x_pow_8n_u64(len_b), crc_a) ^ crc_b ^ 1\n', ["-p", "store-io-format", "--lib", "crc32c"]),
 ('crates/store-io-format/src/crc32c.rs', '    while k < 67 {', '    while k < 64 {', ["-p", "store-io-format", "--lib", "crc32c"]),
 # D-193: the arenas' huge-page mapping and the pools' advice. Not entered:
 # `huge_ok`'s check in `advise_huge` (a host that takes huge pages passes it
 # either way).
 (ARENA_SRC, '    pub(super) fn map(len: usize) -> Result<NonNull<u8>, ArenaError> {\n        #[cfg(target_os = "linux")]\n        if len >= HUGE && huge_ok() {', '    pub(super) fn map(len: usize) -> Result<NonNull<u8>, ArenaError> {\n        #[cfg(target_os = "linux")]\n        if len >= HUGE && !huge_ok() {', ARENA_ALIGN),
 (ARENA_SRC, '                let ok = page_size() == 4096 && kernel_at_least(6, 1) && thp_pages_huge();', '                let ok = page_size() == 4096 && kernel_at_least(99, 0) && thp_pages_huge();', ARENA_HUGE),
 (ARENA_SRC, '                let ok = page_size() == 4096 && kernel_at_least(6, 1) && thp_pages_huge();', '                let ok = page_size() != 4096 && kernel_at_least(6, 1) && thp_pages_huge();', ARENA_HUGE),
 (ARENA_SRC, '.is_ok_and(|s| s.trim().parse::<usize>() == Ok(HUGE))', '.is_ok_and(|s| s.trim().parse::<usize>() != Ok(HUGE))', ARENA_HUGE),
 (ARENA_SRC, '        (a, b) >= (major, minor)', '        (a, b) > (major, minor)', ARENA_HUGE),
 (ARENA_SRC, '        let head = (p as usize).next_multiple_of(HUGE) - p as usize;', '        let head = (p as usize).next_multiple_of(4096) - p as usize;', ARENA_ALIGN),
 (ARENA_SRC, 'libc::madvise(first.cast(), end - start, libc::MADV_HUGEPAGE)', 'libc::madvise(first.cast(), end - start, libc::MADV_NORMAL)', ARENA_HUGE),
 (ARENA_SRC, '                .and_then(|a| a.checked_next_multiple_of(HUGE)),', '                .and_then(|a| a.checked_next_multiple_of(4096)),', ARENA_HUGE),
 (ARENA_SRC, '            at.checked_add(len).map(|e| e / HUGE * HUGE),', '            at.checked_add(len),', ARENA_HUGE),
 (ARENA_SRC, '            if head > 0 {\n                let _head_status', '            if head > 0 && false {\n                let _head_status', ARENA_RELEASE),
 (ARENA_SRC, '            if tail > 0 {\n                let _tail_status', '            if tail > 0 && false {\n                let _tail_status', ARENA_HUGE),
 (POOL_SRC, '                .find(|c| c.size >= BULK)', '                .find(|c| c.size >= BULK / 16)', POOL_HUGE),
 # D-192: the 512-bit CRC-32C path. Its loop bound and the length it
 # starts at only choose how much the `crc32` streams finish, so their
 # mutants are equivalent; so is the dispatch's choice of path.
 (CRC_SRC, '    const AHEAD: (i64, i64) = k(8 * STEP);', '    const AHEAD: (i64, i64) = k(8 * STEP + 8);', CRC_WIDE),
 (CRC_SRC, '[k(8 * 192), k(8 * 128), k(8 * 64)]', '[k(8 * 128), k(8 * 128), k(8 * 64)]', CRC_WIDE),
 (CRC_SRC, '[k(8 * 192), k(8 * 128), k(8 * 64)]', '[k(8 * 192), k(8 * 192), k(8 * 64)]', CRC_WIDE),
 (CRC_SRC, '[k(8 * 192), k(8 * 128), k(8 * 64)]', '[k(8 * 192), k(8 * 128), k(8 * 128)]', CRC_WIDE),
 (CRC_SRC, '[k(8 * 48), k(8 * 32), k(8 * 16)]', '[k(8 * 32), k(8 * 32), k(8 * 16)]', CRC_WIDE),
 (CRC_SRC, '[k(8 * 48), k(8 * 32), k(8 * 16)]', '[k(8 * 48), k(8 * 48), k(8 * 16)]', CRC_WIDE),
 (CRC_SRC, '[k(8 * 48), k(8 * 32), k(8 * 16)]', '[k(8 * 48), k(8 * 32), k(8 * 32)]', CRC_WIDE),
 (CRC_SRC, '        let lo = (super::x_pow_8n((bits + 32) / 8) as u64) << 1;', '        let lo = (super::x_pow_8n((bits + 40) / 8) as u64) << 1;', CRC_WIDE),
 (CRC_SRC, '        let hi = (super::x_pow_8n((bits - 32) / 8) as u64) << 1;', '        let hi = (super::x_pow_8n((bits - 24) / 8) as u64) << 1;', CRC_WIDE),
 (CRC_SRC, '        _mm512_set_epi64(c.1, c.0, c.1, c.0, c.1, c.0, c.1, c.0)', '        _mm512_set_epi64(c.0, c.1, c.1, c.0, c.1, c.0, c.1, c.0)', CRC_WIDE),
 (CRC_SRC, '            _mm512_clmulepi64_epi128::<0x11>(x, k),', '            _mm512_clmulepi64_epi128::<0x10>(x, k),', CRC_WIDE),
 (CRC_SRC, '        let k = _mm_set_epi64x(c.1, c.0);', '        let k = _mm_set_epi64x(c.0, c.1);', CRC_WIDE),
 (CRC_SRC, '            _mm_clmulepi64_si128::<0x11>(x, k),', '            _mm_clmulepi64_si128::<0x01>(x, k),', CRC_WIDE),
 (CRC_SRC, '        if data.len() < MIN {\n            // SAFETY: SSE4.2 is enabled here and required of callers.', '        if data.len() < MIN && false {\n            // SAFETY: SSE4.2 is enabled here and required of callers.', CRC_WIDE),
 (CRC_SRC, '_mm_cvtsi32_si128(reg as i32)', '_mm_cvtsi32_si128(0)', CRC_WIDE),
 (CRC_SRC, '            b = _mm512_xor_si512(ahead(b, k), load(at + 64));', '            b = _mm512_xor_si512(ahead(b, k), load(at + 128));', CRC_WIDE),
 (CRC_SRC, '        d = _mm512_xor_si512(d, ahead(a, splat(REGS[0])));', '        d = _mm512_xor_si512(d, ahead(b, splat(REGS[0])));', CRC_WIDE),
 (CRC_SRC, '        let mut lane = _mm512_extracti32x4_epi32::<3>(d);', '        let mut lane = _mm512_extracti32x4_epi32::<2>(d);', CRC_WIDE),
 (CRC_SRC, 'ahead_one(_mm512_extracti32x4_epi32::<1>(d), LANES[1])', 'ahead_one(_mm512_extracti32x4_epi32::<0>(d), LANES[1])', CRC_WIDE),
 (CRC_SRC, '        let hi = _mm_extract_epi64::<1>(lane) as u64;', '        let hi = _mm_extract_epi64::<0>(lane) as u64;', CRC_WIDE),
 (CRC_SRC, '        let r = _mm_crc32_u64(_mm_crc32_u64(0, lo), hi) as u32;', '        let r = _mm_crc32_u64(_mm_crc32_u64(0, hi), lo) as u32;', CRC_WIDE),
 (CRC_SRC, '        unsafe { super::x86::update(r, &data[at..]) }', '        unsafe { super::x86::update(r, &data[data.len()..]) }', CRC_WIDE),
 ('crates/store-io-sim/src/world.rs', '        let d = digest.filter(|_| !self.no_digests)?;', '        let d = digest?;', FILE_SINK_T),
 ('crates/store-io-posix/src/pool.rs', '    b.as_slice().get(..*n).map(|bytes| d.apply(bytes))', '    b.as_slice().get(..b.as_slice().len().max(*n)).map(|bytes| d.apply(bytes))', ["--features", "engine", "--test", "conformance"]),
 ('crates/store-io-posix/src/pool.rs', '        let digested = digested(digest, buf.as_ref(), &result);', '        let digested = digested(digest.filter(|_| false), buf.as_ref(), &result);', ["-p", "store-io-posix", "--test", "pool"]),
    # V6s (D-195): queues of Owner::Pool at the default size on the
    # process's pool, kept with the fork generation that started it.
 ('crates/store-io-posix/src/lib.rs', '            let bulk = if pooled && cfg.pool_threads == 0 {', '            let bulk = if pooled && cfg.pool_threads == 1 {', ["-p", "store-io-posix", "--test", "pool"]),
 ('crates/store-io-posix/src/lib.rs', '            let bulk = if pooled && cfg.pool_threads == 0 {', '            let bulk = if pooled {', ["-p", "store-io-posix", "--test", "pool"]),
 ('crates/store-io-posix/src/lib.rs', '            *slot = p.as_ref().map(|p| (now, Arc::clone(p)));', '            *slot = None;', ["-p", "store-io-posix", "--test", "pool"]),
 ('crates/store-io-posix/src/lib.rs', '            if let Some((_, p)) = slot.as_ref().filter(|(g, _)| *g == now) {', '            if let Some((_, p)) = slot.as_ref() {', ["-p", "store-io-posix", "--test", "pool"]),
 ('crates/store-io-posix/src/pool.rs', '        .filter(|(g, _)| *g == FORKS.load(Ordering::Relaxed))', '        .filter(|_| true)', ["-p", "store-io-posix", "--test", "pool"]),
 ('crates/store-io-posix/src/pool.rs', '    let _ = FORKS.fetch_add(1, Ordering::Relaxed);', '    let _ = FORKS.load(Ordering::Relaxed);', ["-p", "store-io-posix", "--test", "pool"]),
 ('crates/store-io-posix/src/pool.rs', '            old = s.replace((generation, Arc::downgrade(&mine)));', '            old = s.replace((generation, Weak::new()));', ["-p", "store-io-posix", "--test", "pool"]),
 ('crates/store-io-posix/src/pool.rs', '    if !handlers_in_place() {', '    if handlers_in_place() {', ["-p", "store-io-posix", "--test", "pool"]),
 ('crates/store-io-posix/src/pool.rs', '        Err(state) => state == REGISTERED,', '        Err(state) => state != REGISTERED,', ["-p", "store-io-posix", "--test", "pool"]),
    # V6t: ring and arena memory is not inherited by a fork's child.
 ('crates/store-io-posix/src/uring/sys.rs', '        let _ignored = unsafe { libc::madvise(p, len, libc::MADV_DONTFORK) };', '        let _ignored = unsafe { libc::madvise(p, len, libc::MADV_NORMAL) };', ["-p", "store-io-posix", "--lib", "uring::sys::fork_tests"]),
 ('crates/store-io-buf/src/arena.rs', '        let _advice_status = unsafe { libc::madvise(p, len, libc::MADV_DONTFORK) };', '        let _advice_status = unsafe { libc::madvise(p, len, libc::MADV_NORMAL) };', ARENA_ALIGN),
    # V7a (D-198): sharing caps the class; the simulator's shared blocks.
 ('crates/store-io-core/src/decide.rs', '    let sharing = ev.fs.shared.may_share();', '    let sharing = ev.fs.shared.may_share() && false;', DECIDE),
 ('crates/store-io-core/src/evidence.rs', '        matches!(self, Self::Yes | Self::Unknown | Self::Undetectable)', '        matches!(self, Self::Yes)', DECIDE),
 ('crates/store-io-core/src/decide.rs', '    let only_sharing = sharing && !ps_blocked_other;', '    let only_sharing = sharing;', DECIDE),
 ('crates/store-io-core/src/decide.rs', '        if only_sharing {\n            return allowed(\n                DurabilityClass::FlushRequired,\n                ReceiptLabel::Certified(c.id),', '        if false {\n            return allowed(\n                DurabilityClass::FlushRequired,\n                ReceiptLabel::Certified(c.id),', DECIDE),
 ('crates/store-io-core/src/decide.rs', '    if d.cache_present == Tri::No && only_sharing {', '    if only_sharing {', DECIDE),
 ('crates/store-io-sim/src/world.rs', '            self.break_shares(file, offset, moved_end, dsync);', '            let _ = moved_end;', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '            if let Err(e) = self.charge(today) {', '            if let Err(e) = self.charge(today.min(0)) {', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '        self.charge(shared)?;\n        self.break_shares(file, offset, end, false);', '        self.charge(shared.min(0))?;\n        self.break_shares(file, offset, end, false);', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '        self.settle_shares(file);\n', '        self.settle_shares(FileId::MAX);\n', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '        self.replay_shares(|_| true);\n', '', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '        self.drop_cached(to, to_offset, end);', '        self.drop_cached(to, to_offset, to_offset);', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '            self.break_shares(file, s as u64, e as u64, false);\n', '', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '        self.break_shares(file, len, u64::MAX, false);\n', '', SIM_SHARE_T),
 ('crates/store-io-sim/src/share.rs', '        if other == to {\n            continue;\n        }\n        out.push', '        if other == to || true {\n            continue;\n        }\n        out.push', SIM_SHARE_T),
 ('crates/store-io-sim/src/share.rs', '        let s = s.max(reach);', '        let s = s.max(reach.min(off));', ["-p", "store-io-sim", "--lib", "share::tests"]),
 ('crates/store-io-sim/src/platform.rs', '        let shared = if w.shared_map_unreadable() {\n            Tri::Unknown', '        let shared = if w.shared_map_unreadable() {\n            Tri::No', SIM_SHARE_T),
    # V7a review: a shared write needs a flush; a short write; the target
    # already sharing the range; a settled break cuts older clones; breaks
    # only where something is shared; a candidate kept.
 ('crates/store-io-sim/src/world.rs', '        let moved_end = offset.saturating_add(len as u64);', '        let moved_end = asked.1;', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '        if share::shared_with(&self.shares, from, from_offset, from_offset + len, to) {', '        if share::shared_with(&self.shares, from, from_offset, from_offset + len, to) && false {', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '                            let _cut = share::split(pairs, by, start, end, seq);', '                            let _cut = pairs.len();', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '        if self.maybe_shared(file, start, end) == 0 {', '        if self.maybe_shared(file, start, end) == 0 && false {', SIM_SHARE_T),
 ('crates/store-io-core/src/decide.rs', '            d.backup_failed == Tri::Unknown,', '            false,', DECIDE),
    # V7a second review: a settled change cuts only pairs made before it;
    # a device crash keeps other devices' pairs; a write after a change not
    # settled needs a flush; a durable write cuts unsettled clones; a lost
    # write reverts to the clone's bytes; a truncated clone settles its rest.
 ('crates/store-io-sim/src/share.rs', '        if e <= off || s >= end || sh.seq_of(file) >= before {', '        if e <= off || s >= end || before == 0 {', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '                    let _gone = share::split(&mut self.durable_shares, by, start, end, seq);', '                    let _gone = share::split(&mut self.durable_shares, by, start, end, u64::MAX);', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '        self.shares.retain(|sh| !lost(sh.a));', '        self.shares.clear();', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '        self.pending_shares.iter().any(|p| p.touches(file, s, e))', '        self.pending_shares.iter().any(|p| p.touches(file, s, e) && false)', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '                    && !self.sharing_unsettled(file, offset, moved_end)));', '                    && !self.sharing_unsettled(file, offset, offset)));', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '        self.file() == file && a < e && b > s', '        self.file() == file && (a < e || b > s)', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '                    let _cut = share::split(pairs, file, start, end, u64::MAX);', '                    let _cut = pairs.len();', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '            self.under_clones(file, target, data);', '            self.under_clones(file, target, &data[..0]);', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '                    f.visible[i] = under.unwrap_or_else(', '                    f.visible[i] = under.filter(|_| false).unwrap_or_else(', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '                            .min(f.visible.len());', '                            .min(usize::MAX);', SIM_SHARE_T),
    # V7a third review: a clone shares with what a crash restores; a write
    # asks every pair a crash could leave; a data flush updates the bytes
    # beneath an unsettled clone; a derived pair keeps its source's number.
 ('crates/store-io-sim/src/world.rs', '            len,\n            self.share_seq,\n        ));', '            0,\n            self.share_seq,\n        ));', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '            .chain(self.unsettled_pairs())', '            .chain(self.unsettled_pairs().take(0))', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '        self.under_clones(w.file, w.offset, &w.data[..upto]);', '        self.under_clones(w.file, w.offset, &w.data[..0]);', SIM_SHARE_T),
 ('crates/store-io-sim/src/share.rs', '            a_seq: part.seq_of(other),', '            a_seq: u64::MAX,', SIM_SHARE_T),
    # V7a fourth review: a rewrite charges today's sharing only and adds no
    # second break; a settled break cuts clones queued after it too.
 ('crates/store-io-sim/src/world.rs', '            if let Err(e) = self.charge(today) {', '            if let Err(e) = self.charge(shared.max(today)) {', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '            if *by == file && *s <= start && *e >= end && *seq == self.share_seq {', '            if *by == file && *s <= start && *e >= end && *seq <= self.share_seq && false {', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '                    for other in &mut pending {', '                    for other in &mut pending[..i] {', SIM_SHARE_T),
    # V7a fifth review: each side of a pair keeps its own number; a
    # rewrite coalesces only with nothing numbered since its break.
 ('crates/store-io-sim/src/share.rs', '            a_seq: part.seq_of(other),\n            b_seq: seq,', '            a_seq: part.seq_of(other),\n            b_seq: seq.min(0),', SIM_SHARE_T),
 ('crates/store-io-sim/src/world.rs', '            if *by == file && *s <= start && *e >= end && *seq == self.share_seq {', '            if *by == file && *s <= start && *e >= end && *seq <= self.share_seq {', SIM_SHARE_T),
    # V7a sixth review: a crash of the sharing files' own device.
 ('crates/store-io-sim/src/world.rs', '        self.replay_shares(|f| on_d.contains(&f));', '        self.replay_shares(|f| on_d.contains(&f) && false);', SIM_SHARE_T),
    # V7b (D-198): which errors mean "no clone here"; Linux clone and
    # unshare refuse a read-only handle, do nothing for no bytes and
    # refuse a range past a file's end; only the file systems known to
    # mark every shared extent are trusted when none is marked (ext4, the
    # test directory's under $HOME, among them); the conformance scenario
    # catches a simulator that misreports sharing. (The FIEMAP shared count and the
    # FICLONERANGE arguments need a file system that shares blocks: V7f's
    # XFS job.)
 ('crates/store-io-core/src/errno.rs', '        OsErrorSource::Win32 => matches!(raw.code, 1 | 17 | 50),', '        OsErrorSource::Win32 => matches!(raw.code, 1 | 17),', ERRNO_T),
 ('crates/store-io-core/src/errno.rs', '        OsErrorSource::Sim => matches!(raw.code, 18 | 95),', '        OsErrorSource::Sim => matches!(raw.code, 95),', ERRNO_T),
 ('crates/store-io-core/src/errno.rs', '0xC000_0010 | 0xC000_00BB | 0xC000_00D4', '0xC000_0010 | 0xC000_00BB', ERRNO_T),
 ('crates/store-io-core/src/errno.rs', '    matches!(code, 18 | 25 | 95)', '    matches!(code, 18 | 25)', ERRNO_LINUX_T),
 ('crates/store-io-posix/src/alloc.rs', '    if !to.is_writable() {', '    if !to.is_writable() && false {', POSIX_LINUX_T),
 ('crates/store-io-posix/src/alloc.rs', '    if len == 0 {\n        return Ok(());\n    }\n    sys::clone_range(', '    if len == 0 && false {\n        return Ok(());\n    }\n    sys::clone_range(', POSIX_LINUX_T),
 ('crates/store-io-posix/src/alloc.rs', '    if !inside(from, from_offset)? || !inside(to, to_offset)? {', '    if !inside(to, to_offset)? {', POSIX_LINUX_T),
 ('crates/store-io-posix/src/alloc.rs', '    if !inside(from, from_offset)? || !inside(to, to_offset)? {', '    if !inside(from, from_offset)? {', POSIX_LINUX_T),
 ('crates/store-io-posix/src/alloc.rs', '    if !file.is_writable() {\n        return Err(sys::errno(libc::EBADF));\n    }\n    let s = size(file)?;', '    if !file.is_writable() && false {\n        return Err(sys::errno(libc::EBADF));\n    }\n    let s = size(file)?;', POSIX_LINUX_T),
 ('crates/store-io-posix/src/alloc.rs', '    if offset.checked_add(len).is_none_or(|e| e > s) {\n        return Err(sys::errno(libc::EINVAL));\n    }\n    if len == 0 {\n        return Ok(());\n    }\n', '    if offset.checked_add(len).is_none_or(|e| e > s) {\n        return Err(sys::errno(libc::EINVAL));\n    }\n    if len == 0 && false {\n        return Ok(());\n    }\n', POSIX_LINUX_T),
 ('crates/store-io-posix/src/alloc.rs', '    } else if marks {', '    } else if marks || true {', ALLOC_LINUX_T),
 ('crates/store-io-posix/src/alloc.rs', '    (shared, marks.then_some(bytes))', '    (shared, Some(bytes))', ALLOC_LINUX_T),
 ('crates/store-io-posix/src/probe/fs.rs', '    matches!(\n        magic,\n        XFS_SUPER_MAGIC', '    magic == FUSE_SUPER_MAGIC || matches!(\n        magic,\n        XFS_SUPER_MAGIC', LINUX_PROBE),
 ('crates/store-io-posix/src/probe/fs.rs', '        XFS_SUPER_MAGIC\n            | BTRFS_SUPER_MAGIC', '        BTRFS_SUPER_MAGIC', LINUX_PROBE),
 ('crates/store-io-posix/src/alloc.rs', '    if offset.checked_add(len).is_none_or(|e| e > s) {', '    if offset.checked_add(len).is_none_or(|e| e > s.max(u64::MAX)) {', POSIX_LINUX_T),
 ('crates/store-io-posix/src/probe/fs.rs', '            | EXT4_SUPER_MAGIC\n            | F2FS', '            | F2FS', LINUX_PROBE),
 ('crates/store-io-posix/src/alloc.rs', '            shared_bytes: Some(0),\n        });\n    }', '            shared_bytes: Some(1),\n        });\n    }', POSIX_LINUX_T),
 ('crates/store-io-sim/src/platform.rs', '        } else if w.shared_bytes_of(file.id, offset, len) > 0 {', '        } else if w.shared_bytes_of(file.id, offset, len) > u64::MAX - 1 {', CONF_SIM_T),
 ("crates/store-io-sim/src/platform.rs", "            .then(|| w.shared_bytes_of(file.id, offset, len));", "            .then(|| w.shared_bytes_of(file.id, offset, len) / 2);", CONF_SIM_T),
 ('crates/store-io-sim/src/platform.rs', '            to.check(&w, true)?;', '            to.check(&w, false)?;', CONF_SIM_T),
 ('crates/store-io-sim/src/platform.rs', '            w.unshare_range(file.id, offset, len)', '            w.unshare_range(file.id, offset, len.min(0))', CONF_SIM_T),
    # V7c (D-198): a writable open asks whether the container shares
    # blocks, only where they may be shared and are not copied anyway;
    # sharing found, or an answer it cannot read, caps the class.
 ('crates/store-io-engine/src/open.rs', '    if ev.fs.cow == Tri::Yes || !may_share_blocks(ev.fs.kind) {', '    if ev.fs.cow == Tri::No || !may_share_blocks(ev.fs.kind) {', OPEN_LIB_T),
 ('crates/store-io-engine/src/open.rs', '    if ev.fs.cow == Tri::Yes || !may_share_blocks(ev.fs.kind) {', '    if ev.fs.cow == Tri::Yes || !may_share_blocks(FsKind::Sim) {', OPEN_LIB_T),
 ("crates/store-io-engine/src/open.rs", "        Tri::No => (SharedExtents::No, Some(0)),", "        Tri::No => (SharedExtents::No, None),", OPEN_LIB_T),
 ("crates/store-io-engine/src/open.rs", "        Tri::Yes => (SharedExtents::Yes, state.shared_bytes),", "        Tri::Yes => (SharedExtents::No, state.shared_bytes),", OPEN_LIB_T),
 ("crates/store-io-engine/src/open.rs", "        Tri::Yes => (SharedExtents::Yes, state.shared_bytes),", "        Tri::Yes => (SharedExtents::Yes, state.shared_bytes.map(|n| n / 2)),", OPEN_LIB_T),
 ("crates/store-io-engine/src/open.rs", "        Tri::Unknown => (SharedExtents::Unknown, None),", "        Tri::Unknown => (SharedExtents::No, None),", OPEN_LIB_T),
 ("crates/store-io-engine/src/open.rs", "        return (SharedExtents::Unknown, None);", "        return (SharedExtents::No, None);", OPEN_LIB_T),
 ('crates/store-io-engine/src/open.rs', '            | FsKind::Ext4\n            | FsKind::Ntfs\n', '            | FsKind::Ntfs\n', OPEN_LIB_T),
 ("crates/store-io-engine/src/open.rs", "                container_sharing(&platform, &file, &evidence, container_len);", "                container_sharing(&platform, &file, &evidence, container_len.min(0));", SHARED_T),
 ("crates/store-io-engine/src/open.rs", "            decision = decide(&evidence, &opts.trust);", "            if false {\n                decision = decide(&evidence, &opts.trust);\n            }", SHARED_T),
 ('crates/store-io-engine/src/report.rs', '        if self.shared() != store_io_core::evidence::SharedExtents::NotAsked {', '        if self.shared() == store_io_core::evidence::SharedExtents::NotAsked {', SHARED_T),
    # V7d (D-198): Store::unshare refuses a reader and a poisoned store,
    # also one poisoned part way or after its last piece (no piece and no
    # flush follows), does nothing (not even a flush) where nothing is
    # shared or the file system is not asked, unshares only the pieces
    # that share or cannot be read, reads a piece again under the
    # metadata lock (a punched piece is left alone, a piece the first
    # read finds unshared is not locked), grows its pieces while commits
    # are quiet up to 1 MiB, maps the platform's refusals, flushes once an
    # unshare was tried (also a failed one, never when none was) and
    # reads the map again. (The lock itself is not observable in one
    # thread.)
 ('crates/store-io-engine/src/unshare.rs', '        self.ready()?;\n        let inner = &self.inner;\n        let ev', '        let _ = self.ready();\n        let inner = &self.inner;\n        let ev', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '                if let Some(first) = inner.domain.poisoned() {\n                    return Err(Error::Poisoned { first });\n                }\n                if self.shared_in', '                if let Some(first) = inner.domain.poisoned().filter(|_| false) {\n                    return Err(Error::Poisoned { first });\n                }\n                if self.shared_in', UNSHARE_RACE_T),
 ('crates/store-io-engine/src/unshare.rs', '            if let Some(first) = inner.domain.poisoned() {\n                return Err(Error::Poisoned { first });\n            }\n            self.flush_all', '            if let Some(first) = inner.domain.poisoned().filter(|_| false) {\n                return Err(Error::Poisoned { first });\n            }\n            self.flush_all', UNSHARE_RACE_T),
 ('crates/store-io-engine/src/unshare.rs', '        if matches!(before, SharedExtents::NotAsked | SharedExtents::No) {', '        if matches!(before, SharedExtents::NotAsked) {', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '        if matches!(before, SharedExtents::NotAsked | SharedExtents::No) {', '        if matches!(before, SharedExtents::No) {', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '            if self.shared_in(at, n) != Tri::No {\n                crate::test_hook', '            if self.shared_in(at, n) != Tri::No || true {\n                crate::test_hook', UNSHARE_RACE_T),
 ('crates/store-io-engine/src/unshare.rs', '            if self.shared_in(at, n) != Tri::No {\n                crate::test_hook', '            if self.shared_in(at, n) == Tri::Yes {\n                crate::test_hook', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '                if self.shared_in(at, n) != Tri::No {\n                    let _held', '                if true {\n                    let _held', UNSHARE_RACE_T),
 ('crates/store-io-engine/src/unshare.rs', '                p.lone_piece(usize::try_from(most).unwrap_or(usize::MAX)) as u64', '                p.lone_piece(usize::try_from(most).unwrap_or(usize::MAX)).min(p.piece()) as u64', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '        let most = (self.chunk() as u64).min(1 << 20).max(block);', '        let most = (self.chunk() as u64).min(1 << 30).max(block);', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '                        None => return Err(unsupported),', '                        None => return Err(Error::unsupported(Capability::Clone)),', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '                        Some(Err(raw)) if is_clone_unsupported(raw) => return Err(unsupported),', '                        Some(Err(raw)) if is_clone_unsupported(raw) && false => return Err(unsupported),', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '                            return Err(space_err(Op::Allocate, raw, 0));', '                            return Err(space_err(Op::Release, raw, 0));', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '                            *tried = true;\n                            return Err(space_err', '                            return Err(space_err', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '                            *tried = true;\n                            *unshared += n;', '                            *unshared += n;', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '                            *unshared += n;', '                            *unshared += n.min(0);', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '            self.flush_all_accounted()?;', '            if false {\n                self.flush_all_accounted()?;\n            }', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '        if tried {', '        if true {', UNSHARE_RACE_T),
 ('crates/store-io-engine/src/unshare.rs', '        ran?;', '        let _ = ran;', SHARED_T),
 ('crates/store-io-engine/src/unshare.rs', '        let (after, bytes) = container_sharing(&inner.platform, &inner.file, ev, len);\n        Ok(UnshareReport {', '        let (after, bytes) = (before, bytes);\n        Ok(UnshareReport {', SHARED_T),
    # V7e (D-198): copy_store shares a region's data only from a
    # whole plan (each condition alone refuses), only when asked, with a
    # clone block the store's block is whole ones of; Require refuses what
    # it cannot share; each region's runs are bounded to its data, cloned
    # in admitted pieces of at most 16 MiB; the first clone that finds no
    # sharing falls back (the placement given back), a later one or a
    # failure fails the copy; the cloned span is verified but for its
    # sharing; the shared bytes are reported. (A slot is never cloned: its
    # object would be lost.)
 ('crates/store-io-engine/src/copy.rs', '        self.source_format == FORMAT_2\n            && clean_close', '        self.source_format != 0\n            && clean_close', COPY_LIB_T),
 ('crates/store-io-engine/src/copy.rs', '            && clean_close\n            && self.omitted', '            && (clean_close || true)\n            && self.omitted', COPY_LIB_T),
 ('crates/store-io-engine/src/copy.rs', '            && self.omitted.is_empty()', '            && (self.omitted.is_empty() || true)', COPY_LIB_T),
 ('crates/store-io-engine/src/copy.rs', '            && self.lost_pages.is_empty()', '            && (self.lost_pages.is_empty() || true)', COPY_LIB_T),
 ('crates/store-io-engine/src/copy.rs', '            && self.stale_pages.is_empty()', '            && (self.stale_pages.is_empty() || true)', COPY_LIB_T),
 ('crates/store-io-engine/src/copy.rs', '            && self.superseded.is_empty()', '            && (self.superseded.is_empty() || true)', COPY_LIB_T),
 ('crates/store-io-engine/src/copy.rs', '    let whole = plan.whole(src.report().metadata.clean_close);', '    let whole = plan.whole(true);', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '    if require && !whole {', '    if false && !whole {', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '    let on = share != ShareBlocks::Never && whole && src.clone_aligned(block);', '    let on = whole && src.clone_aligned(block);', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '    let on = share != ShareBlocks::Never && whole && src.clone_aligned(block);', '    let on = share != ShareBlocks::Never && src.clone_aligned(block);', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '    let on = share != ShareBlocks::Never && whole && src.clone_aligned(block);', '    let on = share != ShareBlocks::Never && whole && (src.clone_aligned(block) || true);', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '    if require && !on {', '    if false && !on {', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '        Ok((sharing.bytes, stamp))', '        Ok((sharing.bytes.min(0), stamp))', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '            Ok(Some(b)) if block.checked_rem(b) == Some(0)', '            Ok(Some(b)) if block.checked_rem(b).is_some()', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '            let n = n.min(left);', '            let n = n.max(n.min(left));', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '        } else if sharing.on && f.data_size > 0 {', '        } else if sharing.on {', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '        } else if sharing.on && f.data_size > 0 {', '        } else if sharing.on && f.data_size > u64::MAX - 1 {', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '                sharing.first,\n', '                true,\n', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '                    sharing.first = false;\n', '', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '                    sharing.bytes += f.data_size;', '                    sharing.bytes += f.data_size.min(0);', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '                None if sharing.require => {', '                None if sharing.require && false => {', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '        let mut at_first = first;', '        let mut at_first = first || true;', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '                let n = (len - done).min(CLONE_PIECE);', '                let n = (len - done).min(CLONE_PIECE.saturating_mul(u64::MAX));', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', 'const CLONE_PIECE: u64 = 16 << 20;', 'const CLONE_PIECE: u64 = 32 << 20;', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '                let charge = pace.map(crate::pace::Pace::admit).transpose()?;', '                let charge = pace.filter(|_| false).map(crate::pace::Pace::admit).transpose()?;', COPY_SHARED_RACE_T),
 ('crates/store-io-engine/src/provision2.rs', '                    None => true,', '                    None => false,', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '                    Some(Err(raw)) if store_io_core::errno::is_clone_unsupported(raw) => true,', '                    Some(Err(raw)) if store_io_core::errno::is_clone_unsupported(raw) && false => true,', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '                        return Err(space_err(store_io_core::error::Op::Clone, raw, pl.tag));', '                        return Err(space_err(store_io_core::error::Op::Write, raw, pl.tag));', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '                    (false, _) => at_first = false,', '                    (false, _) => at_first &= first,', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '                    (true, true) => return Ok(None),', '                    (true, true) => return Err(corrupt()),', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '        self.fill_range(pl.offset, 2 * block, 2 * block, pl.fill, &pl.fill_key, 0)?;\n', '', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '        self.commit2(&pl, &mut holds, 2 * block + pl.data_size, true)', '        self.commit2(&pl, &mut holds, 2 * block + pl.data_size, false)', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision.rs', '            || (st.shared == Tri::Yes && !shared_ok)', '            || (st.shared == Tri::Yes && (!shared_ok || true))', COPY_SHARED_T),
 ('crates/store-io-posix/src/alloc.rs', '    bsize.try_into().ok().filter(|b: &u64| b.is_power_of_two())', '    bsize.try_into().ok().filter(|b: &u64| *b > 0)', ALLOC_LINUX_T),
 ('crates/store-io-engine/src/copy.rs', '        if sharing.on && f.data_size > 0 && !src.runs_written(&runs) {', '        if sharing.on && f.data_size > 0 && !src.runs_written(&runs) && false {', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '        if sharing.on && f.data_size > 0 && !src.runs_written(&runs) {\n            if sharing.require {', '        if sharing.on && f.data_size > 0 && !src.runs_written(&runs) {\n            if false {', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '                .is_ok_and(|st| st.unwritten == store_io_core::evidence::Tri::No)', '                .is_ok_and(|st| st.unwritten == store_io_core::evidence::Tri::No || true)', COPY_SHARED_T),
 ('crates/store-io-engine/src/copy.rs', '                None => sharing.on = false,', '                None => {}', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '                    Some(Err(raw)) if at_first && store_io_core::errno::is_clone_refused(raw) => {', '                    Some(Err(raw)) if false && store_io_core::errno::is_clone_refused(raw) => {', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '                    Some(Err(raw)) if at_first && store_io_core::errno::is_clone_refused(raw) => {', '                    Some(Err(raw)) if store_io_core::errno::is_clone_refused(raw) => {', COPY_SHARED_T),
 ('crates/store-io-engine/src/provision2.rs', '        self.verify_range(pl.offset, filled, cloned)?;', '        self.verify_range(pl.offset, filled, cloned && false)?;', COPY_SHARED_T),
 ('crates/store-io-core/src/errno.rs', '            OsErrorSource::Errno | OsErrorSource::Sim => matches!(raw.code, 1 | 22),', '            OsErrorSource::Errno | OsErrorSource::Sim => matches!(raw.code, 22),', ERRNO_T),
 ('crates/store-io-core/src/errno.rs', '            OsErrorSource::Errno | OsErrorSource::Sim => matches!(raw.code, 1 | 22),', '            OsErrorSource::Errno | OsErrorSource::Sim => matches!(raw.code, 1),', ERRNO_T),
 # V8a: the source stamp (store.sio.source): every check of its decoder
 # in its order, each field rule on encode and decode, the other slot's
 # states, the clean flag both ways, each field read into its place,
 # and whether a copy lost nothing.
 (STAMP, '    if bytes.len() < 10 {', '    if bytes.len() < 8 {', STAMP_T),
 (STAMP, '    if bytes.len() != LEN {', '    if bytes.len() > LEN {', STAMP_T),
 (STAMP, '    if bytes.len() != LEN {', '    if bytes.len() < LEN {', STAMP_T),
 (STAMP, '    if bytes[..8] != MAGIC {', '    if false && bytes[..8] != MAGIC {', STAMP_T),
 (STAMP, '    if u16::from_le_bytes([bytes[8], bytes[9]]) != VERSION {', '    if false && u16::from_le_bytes([bytes[8], bytes[9]]) != VERSION {', STAMP_T),
 (STAMP, '    if crc32c(&bytes[..CRC_AT]) != crc {', '    if false && crc32c(&bytes[..CRC_AT]) != crc {', STAMP_T),
 (STAMP, '    if flags & !FLAG_CLEAN != 0 {', '    if false && flags & !FLAG_CLEAN != 0 {', STAMP_T),
 (STAMP, '    if r.array::<3>().map_err(short)? != [0; 3] {', '    if r.array::<3>().map_err(short)? != [0; 3] && false {', STAMP_T),
 (STAMP, '    if tail.iter().any(|&b| b != 0) {', '    if false && tail.iter().any(|&b| b != 0) {', STAMP_T),
 (STAMP, '        source_clean: flags & FLAG_CLEAN != 0,', '        source_clean: flags & FLAG_CLEAN == 0,', STAMP_T),
 (STAMP, '            w.u16(if self.source_clean { FLAG_CLEAN } else { 0 })?;', '            w.u16(if self.source_clean { 0 } else { FLAG_CLEAN })?;', STAMP_T),
 (STAMP, '        (0 | 2, _) => return Err(StampError::Field("source_other_generation")),', '        (0 | 2, _) => OtherSlot::Blank,', STAMP_T),
 (STAMP, '        (2, 0) => OtherSlot::Damaged,', '        (2, 0) => OtherSlot::Blank,', STAMP_T),
 (STAMP, '            OtherSlot::Damaged => (2, 0),', '            OtherSlot::Damaged => (0, 0),', STAMP_T),
 (STAMP, '        if self.copy_volume == [0; 16] {', '        if false && self.copy_volume == [0; 16] {', STAMP_T),
 (STAMP, '        if self.source_volume == self.copy_volume {', '        if false && self.source_volume == self.copy_volume {', STAMP_T),
 (STAMP, '        if self.source_meta_seq == 0 && self.source_clean {', '        if false && self.source_meta_seq == 0 && self.source_clean {', STAMP_T),
 (STAMP, '                if self.source_generation != 1 {', '                if false && self.source_generation != 1 {', STAMP_T),
 (STAMP, '            stale_pages: n[2],\n            full_copies: n[3],', '            stale_pages: n[3],\n            full_copies: n[2],', STAMP_T),
 (STAMP, '        (1, generation) => OtherSlot::Valid { generation },', '        (1, generation) => OtherSlot::Valid { generation: generation + 1 },', STAMP_T),
 (STAMP, '        (0, 0) => OtherSlot::Blank,', '        (0, 0) => OtherSlot::Damaged,', STAMP_T),
 (STAMP, '            OtherSlot::Blank => (0u8, 0u64),', '            OtherSlot::Blank => (2u8, 0u64),', STAMP_T),
 (STAMP, '            OtherSlot::Valid { generation } => (1, generation),', '            OtherSlot::Valid { generation } => (1, generation + 1),', STAMP_T),
 (STAMP, '    if bytes.len() < 10 {', '    if bytes.len() < LEN {', STAMP_T),
 (STAMP, '                self.copy_generation,\n                self.copy_other_generation,', '                self.copy_other_generation,\n                self.copy_generation,', STAMP_T),
 (STAMP, '        if self.source_generation == 0 {', '        if false && self.source_generation == 0 {', STAMP_T),
 (STAMP, '            if generation == 0 || generation >= self.source_generation {', '            if generation >= self.source_generation {', STAMP_T),
 (STAMP, '            if generation == 0 || generation >= self.source_generation {', '            if generation == 0 || generation > self.source_generation {', STAMP_T),
 (STAMP, '        if self.copy_other_generation == 0 || self.copy_other_generation >= self.copy_generation {', '        if self.copy_other_generation >= self.copy_generation {', STAMP_T),
 (STAMP, '        if self.copy_other_generation == 0 || self.copy_other_generation >= self.copy_generation {', '        if self.copy_other_generation == 0 || self.copy_other_generation > self.copy_generation {', STAMP_T),
 (STAMP, '        if self.copy_owner_generation == 0 {', '        if false && self.copy_owner_generation == 0 {', STAMP_T),
 (STAMP, '    stamp.check()?;\n', '', STAMP_T),
 (STAMP, '        self.check()?;\n        let (state, other)', '        let (state, other)', STAMP_T),
 (STAMP, '        *self == Self::default()', '        *self == Self::default() || true', STAMP_T),
 (STAMP, '        copy_generation: g[4],\n        copy_other_generation: g[5],', '        copy_generation: g[5],\n        copy_other_generation: g[4],', STAMP_T),
 (STAMP, '        copy_owner_generation: g[6],', '        copy_owner_generation: g[1],', STAMP_T),
 (STAMP, '        source_file_volume: g[7],', '        source_file_volume: g[0],', STAMP_T),
 (STAMP, '        source_meta_seq: g[0],\n        source_owner_generation: g[1],', '        source_meta_seq: g[1],\n        source_owner_generation: g[0],', STAMP_T),
 (STAMP, '        source_generation: g[2],', '        source_generation: g[2] + 1,', STAMP_T),
 (STAMP, '    let source_file_id = u128::from_le_bytes(', '    let source_file_id = u128::from_be_bytes(', STAMP_T),
 (STAMP, '            omitted: n[0],\n            lost_pages: n[1],', '            omitted: n[1],\n            lost_pages: n[0],', STAMP_T),
 (STAMP, '            superseded: n[4],\n            shadow_rollbacks: n[5],', '            superseded: n[5],\n            shadow_rollbacks: n[4],', STAMP_T),
 # V8b: copy_store writes the source stamp: the source's side as read
 # (each field, the other slot's states), the copy's clean close made
 # fallible and its generations, the loss counts, the stamp written,
 # cut, flushed and its directory synced before the rename, and the
 # leftover rules (a stamp beside a temporary removed, alone refused).
 (COPY_SRC, '        SlotIndex::A => &report.b,\n        SlotIndex::B => &report.a,\n    };\n    let state', '        SlotIndex::A => &report.a,\n        SlotIndex::B => &report.b,\n    };\n    let state', STAMPT),
 (COPY_SRC, '        SlotStatus::Blank if index == SlotIndex::A && info.generation == 1 => OtherSlot::Blank,', '        SlotStatus::Blank if info.generation == 1 => OtherSlot::Blank,', STAMPT),
 (COPY_SRC, '        SlotStatus::Blank if index == SlotIndex::A && info.generation == 1 => OtherSlot::Blank,', '        SlotStatus::Blank if index == SlotIndex::A => OtherSlot::Blank,', STAMPT),
 (COPY_SRC, '            source_clean: meta.v2.as_ref().is_some_and(|v2| v2.volume.clean_close),', '            source_clean: meta.v2.as_ref().is_some_and(|v2| !v2.volume.clean_close),', STAMPT),
 (COPY_SRC, '            source_meta_seq: info.meta_seq,', '            source_meta_seq: info.meta_seq + 1,', STAMPT),
 (COPY_SRC, '            source_owner_generation: meta.volume.owner_generation,', '            source_owner_generation: self.inner.owner_generation,', STAMPT),
 (COPY_SRC, '            source_file_id: file.file,', '            source_file_id: file.file + 1,', STAMPT),
 (COPY_SRC, '            source_file_volume: file.volume,', '            source_file_volume: file.volume ^ 1,', STAMPT),
 (COPY_SRC, '        let closed = dst.close_clean()?;', '        let closed = dst.close_clean().unwrap_or(crate::v2::Closed {\n            generation: 2,\n            other_generation: 1,\n            owner_generation: 1,\n        });', COPYT),
 (COPY_SRC, '            copy_generation: closed.generation,\n            copy_other_generation: closed.other_generation,', '            copy_generation: closed.generation + 1,\n            copy_other_generation: closed.other_generation,', STAMPT),
 (COPY_SRC, '            copy_owner_generation: closed.owner_generation,', '            copy_owner_generation: closed.owner_generation + 1,', STAMPT),
 (COPY_SRC, '    losses.omitted = count(omitted);', '    losses.omitted = count(omitted) & 0;', ["-p", "store-io-engine", "--test", "copy_stale"]),
 (COPY_SRC, '    losses.lost_pages = count(lost_pages);', '    losses.lost_pages = count(lost_pages) & 0;', ["-p", "store-io-engine", "--test", "copy_stale"]),
 (COPY_SRC, '    losses.stale_pages = count(stale_pages);', '    losses.stale_pages = count(stale_pages) & 0;', ["-p", "store-io-engine", "--test", "copy_stale"]),
 (COPY_SRC, '    losses.full_copies = count(full_copies);', '    losses.full_copies = count(full_copies) & 0;', ["-p", "store-io-engine", "--test", "copy_stale"]),
 (COPY_SRC, '    losses.superseded = count(superseded);', '    losses.superseded = count(superseded) & 0;', ["-p", "store-io-engine", "--test", "copy_stale"]),
 (COPY_SRC, '        target.write_stamp(&platform, &pool, stamp_block, &bytes)?;', '        let _ = target.write_stamp(&platform, &pool, stamp_block, &bytes);', COPYT),
 (V2, '        if inner.read_only || std::sync::Arc::strong_count(inner) != 1 || inner.meta.is_poisoned() {', '        if std::sync::Arc::strong_count(inner) != 1 || inner.meta.is_poisoned() {', CLOSE_T),
 (V2, '        if inner.read_only || std::sync::Arc::strong_count(inner) != 1 || inner.meta.is_poisoned() {', '        if inner.read_only || inner.meta.is_poisoned() {', CLOSE_T),
 (V2, '        if inner.read_only || std::sync::Arc::strong_count(inner) != 1 || inner.meta.is_poisoned() {', '        if inner.read_only || std::sync::Arc::strong_count(inner) != 1 {', CLOSE_T),
 (V2, '        if lock_meta(&inner.meta).v2.is_none() {\n            return Err(not_ready());\n        }\n        // The call', '        if false {\n            return Err(not_ready());\n        }\n        // The call', CLOSE_T),
 (V2, '        inner.closed.store(true, Ordering::Release);', '        inner.closed.store(false, Ordering::Release);', CLOSE_T),
 (V2, '            || self.closed.load(std::sync::atomic::Ordering::Acquire)\n', '', CLOSE_T),
 (V2, '            inner.owner_generation,\n            true,\n        );\n        let left', '            inner.owner_generation,\n            false,\n        );\n        let left', CLOSE_T),
 (V2, '            SlotStatus::Valid(o) => o.generation,\n            _ => 0,', '            SlotStatus::Valid(o) => o.generation - 1,\n            _ => 0,', CLOSE_T),
 (V2, '            SlotIndex::A => &report.b,\n            SlotIndex::B => &report.a,\n        };\n        // The slot that won before', '            SlotIndex::A => &report.a,\n            SlotIndex::B => &report.b,\n        };\n        // The slot that won before', CLOSE_T),
 (TARGET_SRC, '            if !exists(&temp)? {', '            if false && !exists(&temp)? {', STAMPT),
 (TARGET_SRC, '        if exists(&stamp)? {', '        if false && exists(&stamp)? {', STAMPT),
 ('crates/store-io-engine/src/target.rs', '        Ran::Done { result: Ok(n), .. } if n == block => {}', '        Ran::Done { result: Ok(n), .. } if n <= block => {}', STAMPT),
 ('crates/store-io-engine/src/target.rs', '        .set_len(&file, bytes.len() as u64)', '        .set_len(&file, block as u64)', STAMPT),
 ('crates/store-io-engine/src/target.rs', '    platform\n        .flush_all(&file)\n        .map_err(|raw| io(Op::FlushAll, raw))?;\n    platform.sync_dir(dir)', '    platform.sync_dir(dir)', STAMPT),
 # Under the simulator the rename's directory sync saves the stamp's
 # entry too: this entry is killed by the sync count only (real file
 # systems need the sync).
 ('crates/store-io-engine/src/target.rs', '    platform.sync_dir(dir).map_err(|raw| io(Op::SyncDir, raw))\n}\n\n/// Leaves', '    Ok(())\n}\n\n/// Leaves', COPYT),
 (TARGET_SRC, '                let stamp = platform.unlink(&self.dir, &self.stamp).is_ok();\n', '                let stamp = false;\n', COPYT),
 (TARGET_SRC, '            platform\n                .sync_dir(&dir)\n                .map_err(|raw| io(Op::SyncDir, raw))?;\n        }', '        }', STAMPT),
 # V8c1: Platform::rename_across (POSIX renameat across two directories,
 # Windows a POSIX-semantics rename by handle, the simulator each
 # directory durable alone and a same-file rename a no-op) and
 # errno::is_cross_device.
 ("crates/store-io-core/src/errno.rs", '        OsErrorSource::Errno | OsErrorSource::Sim => raw.code == 18,', '        OsErrorSource::Errno | OsErrorSource::Sim => raw.code == 17,', ["-p", "store-io-core", "--lib", "errno::"]),
 ("crates/store-io-core/src/errno.rs", '        OsErrorSource::Win32 => raw.code == 17,', '        OsErrorSource::Win32 => raw.code == 18,', ["-p", "store-io-core", "--lib", "errno::"]),
 ("crates/store-io-core/src/errno.rs", '        OsErrorSource::NtStatus => raw.code as u32 == 0xC000_00D4,', '        OsErrorSource::NtStatus => raw.code as u32 == 0xC000_0010,', ["-p", "store-io-core", "--lib", "errno::"]),
 ("crates/store-io-posix/src/posix.rs", 'libc::renameat(from_dir, from.as_ptr(), to_dir, to.as_ptr())', 'libc::renameat(to_dir, from.as_ptr(), from_dir, to.as_ptr())', ROOT_CONFORMANCE),
 ("crates/store-io-posix/src/lib.rs", '            Some(from_dir.rename_across(from, to_dir, to))', '            Some(from_dir.rename_across(from, to_dir, to)).filter(|_| false)', ROOT_CONFORMANCE),
 ("crates/store-io-posix/src/mac/platform.rs", '        Some(from_dir.rename_across(from, to_dir, to))', '        Some(from_dir.rename_across(from, to_dir, to)).filter(|_| false)', ROOT_CONFORMANCE),
 ('crates/store-io-win/src/dir.rs', '            RenameHow::Flags(FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS);', '            RenameHow::Flags(FILE_RENAME_FLAG_POSIX_SEMANTICS);', CONF_NATIVE_T),
 ("crates/store-io-win/src/platform.rs", '        to_dir.rename_into(to, file)', '        to_dir.rename_into(to, file).filter(|_| false)', ROOT_CONFORMANCE),
 ("crates/store-io-sim/src/world.rs", '        if self.files.get(&id).ok_or(ENOENT)?.device != to_device {', '        if self.files.get(&id).ok_or(ENOENT)?.device != to_device && false {', SIM_MODEL_T),
 ("crates/store-io-sim/src/world.rs", '        if self.lookup(to_dir, to) == Ok(id) {', '        if false && self.lookup(to_dir, to) == Ok(id) {', SIM_MODEL_T),
 ("crates/store-io-sim/src/world.rs", '            .entries\n            .remove(from);\n        let d = self.dirs.get_mut(to_dir)', '            .entries\n            .get(from);\n        let d = self.dirs.get_mut(to_dir)', SIM_MODEL_T),
 ("crates/store-io-sim/src/platform.rs", '            // As Windows: a handle that can rename (writable, live).\n            file.check(&w, true)?;\n', '            // As Windows: a handle that can rename (writable, live).\n            let _ = file;\n', SIM_MODEL_T),
 # V8c2: swap_into: both locks, the stamp's losses against the report and
 # the caller's acceptance, the re-run states (a rename already made, the
 # one file under both names), the copy held exclusively and compared as
 # closed, the source held shared and compared as read (its file locked
 # the one its name holds, its other slot not damaged), the cross-device
 # refusal, the syncs in their order and the stamp removed last, the
 # stamp read whole; CopyReport::losses.
 (SWAP_SRC, '    let _swap_lock = lock_file(p, &sdir, &name(SWAP_LOCK)?)?;', '    let _swap_lock = name(SWAP_LOCK)?;', SWAPT),
 (SWAP_SRC, '    let _copy_lock = lock_file(p, &cdir, &name(COPY_LOCK)?)?;', '    let _copy_lock = name(COPY_LOCK)?;', SWAPT),
 ('crates/store-io-engine/src/swap.rs', 'expect.is_some_and(|r| r.stamp != stamp)', 'expect.is_some_and(|r| r.stamp.losses != stamp.losses)', SWAPT),
 (SWAP_SRC, '    if !stamp.losses.is_empty() && !accept_losses {', '    if false && !stamp.losses.is_empty() && !accept_losses {', SWAPT),
 (SWAP_SRC, '    if !stamp.losses.is_empty() && !accept_losses {', '    if !stamp.losses.is_empty() && (!accept_losses || true) {', SWAPT),
 (SWAP_SRC, '            if read_volume(p, &sdir, &file)?.volume != stamp.copy_volume {', '            if false && read_volume(p, &sdir, &file)?.volume != stamp.copy_volume {', SWAPT),
 (SWAP_SRC, '            finish(p, &sdir, &cdir, &stamp_name)?;\n            return Ok(report(true));\n        }\n        (Some(c)', '            finish(p, &sdir, &cdir, &stamp_name)?;\n            return Ok(report(false));\n        }\n        (Some(c)', SWAPT),
 (SWAP_SRC, '            p.unlink(&cdir, &container)\n                .map_err(|raw| io(Op::Unlink, raw))?;\n', '            let _ = &container;\n', SWAPT),
 (SWAP_SRC, '        (Some(c), Some(s)) if c == s => {', '        (Some(c), Some(s)) if c == s && false => {', SWAPT),
 ('crates/store-io-engine/src/swap.rs', 'locked_container(p, cdir, container, FileMode::ReadWrite, false).map_err(held)?;', 'locked_container(p, cdir, container, FileMode::ReadWrite, true).map_err(held)?;', SWAPT),
 ('crates/store-io-engine/src/swap.rs', 'locked_container(p, cdir, container, FileMode::ReadWrite, false).map_err(held)?;', 'locked_container(p, cdir, container, FileMode::ReadOnly, false).map_err(held)?;', SWAPT),
 (SWAP_SRC, '        generation: stamp.copy_generation,', '        generation: stamp.copy_generation + 1,', SWAPT),
 (SWAP_SRC, '        owner_generation: stamp.copy_owner_generation,', '        owner_generation: stamp.copy_owner_generation + 1,', SWAPT),
 (SWAP_SRC, '        clean: true,', '        clean: false,', SWAPT),
 (SWAP_SRC, '            generation: stamp.copy_other_generation,', '            generation: stamp.copy_other_generation + 1,', SWAPT),
 ('crates/store-io-engine/src/swap.rs', '    if c != closed_view(stamp, &c) {', '    if false && c != closed_view(stamp, &c) {', SWAPT),
 (SWAP_SRC, 'locked_container(p, &sdir, &container, FileMode::ReadOnly, true).map_err(held)?;', 'locked_container(p, &sdir, &container, FileMode::ReadOnly, false).map_err(held)?;', SWAPT),
 (SWAP_SRC, '    if identity_at(p, &sdir, &container)? != Some(sid) || sid != stamped {', '    if sid != stamped {', SWAPT),
 (SWAP_SRC, '    if identity_at(p, &sdir, &container)? != Some(sid) || sid != stamped {', '    if identity_at(p, &sdir, &container)? != Some(sid) || (sid != stamped && false) {', SWAPT),
 (SWAP_SRC, '        volume: stamp.source_file_volume,', '        volume: stamp.source_file_volume ^ 1,', SWAPT),
 (SWAP_SRC, '        file: stamp.source_file_id,', '        file: stamp.source_file_id + 1,', SWAPT),
 (SWAP_SRC, '        volume: stamp.source_volume,', '        volume: stamp.copy_volume,', SWAPT),
 (SWAP_SRC, '        generation: stamp.source_generation,', '        generation: stamp.source_generation + 1,', SWAPT),
 (SWAP_SRC, '        meta_seq: stamp.source_meta_seq,', '        meta_seq: stamp.source_meta_seq + 1,', SWAPT),
 (SWAP_SRC, '        owner_generation: stamp.source_owner_generation,', '        owner_generation: stamp.source_owner_generation + 1,', SWAPT),
 (SWAP_SRC, '        clean: stamp.source_clean,', '        clean: !stamp.source_clean,', SWAPT),
 (SWAP_SRC, '    if read_volume(p, &sdir, &source)? != as_read || as_read.other == OtherSlot::Damaged {', '    if read_volume(p, &sdir, &source)? != as_read {', SWAPT),
 (SWAP_SRC, '    if read_volume(p, &sdir, &source)? != as_read || as_read.other == OtherSlot::Damaged {', '    if as_read.other == OtherSlot::Damaged {', SWAPT),
 ('crates/store-io-engine/src/swap.rs', '        Some(Err(raw)) if is_cross_device(raw) => Err(', '        Some(Err(raw)) if false && is_cross_device(raw) => Err(', SWAPT),
 (SWAP_SRC, '    p.sync_dir(sdir).map_err(|raw| unknown(Op::SyncDir, raw))?;\n', '    let _ = sdir;\n', SWAPT),
 (SWAP_SRC, '    p.sync_dir(sdir).map_err(|raw| unknown(Op::SyncDir, raw))?;\n    p.sync_dir(cdir).map_err(|raw| unknown(Op::SyncDir, raw))?;\n', '    p.sync_dir(cdir).map_err(|raw| unknown(Op::SyncDir, raw))?;\n    p.sync_dir(sdir).map_err(|raw| unknown(Op::SyncDir, raw))?;\n', SWAPT),
 (SWAP_SRC, '    p.sync_dir(cdir).map_err(|raw| unknown(Op::SyncDir, raw))?;\n    // Why a marked', '    // Why a marked', SWAPT),
 (SWAP_SRC, '    p.unlink(cdir, stamp_name)\n        .map_err(|raw| io(Op::Unlink, raw))?;\n', '    let _ = stamp_name;\n', SWAPT),
 (SWAP_SRC, '    p.sync_dir(cdir).map_err(|raw| io(Op::SyncDir, raw))\n}', '    Ok(())\n}', SWAPT),
 (SWAP_SRC, '        }) => stamp::decode(&b.as_slice()[..n.min(4096)]).map_err(|_| corrupt()),', '        }) => stamp::decode(&b.as_slice()[..stamp::LEN.min(n)]).map_err(|_| corrupt()),', SWAPT),
 (SWAP_SRC, '        Err(raw) if is_not_found(raw) => return Err(refused(NotWrittenCause::NoStamp)),', '        Err(raw) if false && is_not_found(raw) => return Err(refused(NotWrittenCause::NoStamp)),', SWAPT),
 (SWAP_SRC, '    if identity_at(p, &sdir, &stamp_name)? == identity_at(p, &cdir, &stamp_name)? {', '    if false && identity_at(p, &sdir, &stamp_name)? == identity_at(p, &cdir, &stamp_name)? {', SWAPT),
 (SWAP_SRC, '    p.sync_dir(sdir).map_err(|raw| unknown(Op::SyncDir, raw))?;', '    p.sync_dir(sdir).map_err(|raw| io(Op::SyncDir, raw))?;', SWAPT),
 (SWAP_SRC, '    p.sync_dir(cdir).map_err(|raw| unknown(Op::SyncDir, raw))?;', '    p.sync_dir(cdir).map_err(|raw| io(Op::SyncDir, raw))?;', SWAPT),
 (COPY_SRC, '                lost_pages.len(),', '                omitted.len(),', ["-p", "store-io-engine", "--test", "copy_stale"]),
 (COPY_SRC, '                stale_pages.len(),\n                verified_up_to.len(),', '                verified_up_to.len(),\n                stale_pages.len(),', ["-p", "store-io-engine", "--test", "copy_stale"]),
 (COPY_SRC, '                omitted.len(),\n                lost_pages.len(),', '                lost_pages.len(),\n                omitted.len(),', ["-p", "store-io-engine", "--test", "copy_stale"]),
 (COPY_SRC, '                superseded.len(),', '            0,', ["-p", "store-io-engine", "--test", "copy_stale"]),
 ('crates/store-io-engine/src/frontier.rs', '            if start & CLAIM != 0 {', '            if start & CLAIM != 0 && false {', FRONTIER),
 ('crates/store-io-engine/src/frontier.rs', '        if tail & CLAIM != 0 {\n            return Err(NotWrittenCause::InvalidOptions);\n        }\n        if self.prefix.load(Ordering::SeqCst) != tail {\n            return Err(NotWrittenCause::TooManyInFlight);\n        }\n        self.tail', '        if tail & CLAIM != 0 && false {\n            return Err(NotWrittenCause::InvalidOptions);\n        }\n        if self.prefix.load(Ordering::SeqCst) != tail {\n            return Err(NotWrittenCause::TooManyInFlight);\n        }\n        self.tail', FRONTIER),
 ('crates/store-io-engine/src/frontier.rs', '        if self.prefix.load(Ordering::SeqCst) != tail {\n            return Err(NotWrittenCause::TooManyInFlight);\n        }\n        self.tail', '        if self.prefix.load(Ordering::SeqCst) != tail && false {\n            return Err(NotWrittenCause::TooManyInFlight);\n        }\n        self.tail', FRONTIER),
 ('crates/store-io-engine/src/frontier.rs', '            .compare_exchange(tail, tail | CLAIM, Ordering::SeqCst, Ordering::SeqCst)', '            .compare_exchange(tail, tail, Ordering::SeqCst, Ordering::SeqCst)', FRONTIER),
 ('crates/store-io-engine/src/frontier.rs', '        self.tail\n            .compare_exchange(tail, tail | CLAIM, Ordering::SeqCst, Ordering::SeqCst)\n            .map(|_| ())', '        Ok::<u64, u64>({\n            self.tail.store(tail | CLAIM, Ordering::SeqCst);\n            tail\n        })\n        .map(|_| ())', LOOM_ENGINE, LOOM),
 ('crates/store-io-engine/src/frontier.rs', '        let _released = self.tail.fetch_and(!CLAIM, Ordering::SeqCst);', '        let _released = self.tail.fetch_and(u64::MAX, Ordering::SeqCst);', COMBINET),
 ('crates/store-io-engine/src/frontier.rs', '        self.tail.load(Ordering::SeqCst) & CLAIM != 0\n', '        self.tail.load(Ordering::SeqCst) & CLAIM != 0 && false\n', COMBINET),
 ('crates/store-io-engine/src/frontier.rs', '        if word & CLAIM == 0 {', '        if word & CLAIM == 0 && false {', FRONTIER),
 ('crates/store-io-engine/src/frontier.rs', '            .compare_exchange(word, end | CLAIM, Ordering::SeqCst, Ordering::SeqCst)', '            .compare_exchange(word, end, Ordering::SeqCst, Ordering::SeqCst)', FRONTIER),
 ('crates/store-io-engine/src/frontier.rs', '        let start = word & !CLAIM;', '        let start = word;', FRONTIER),
 ('crates/store-io-engine/src/frontier.rs', '        self.tail.load(Ordering::SeqCst) & !CLAIM\n', '        self.tail.load(Ordering::SeqCst)\n', FRONTIER),
 ('crates/store-io-engine/src/frontier.rs', '        if tail & CLAIM != 0 {\n            return Err(NotWrittenCause::InvalidOptions);\n        }\n        if self.prefix.load(Ordering::SeqCst) != tail {\n            return Err(NotWrittenCause::TooManyInFlight);\n        }\n        let new', '        if tail & CLAIM != 0 && false {\n            return Err(NotWrittenCause::InvalidOptions);\n        }\n        if self.prefix.load(Ordering::SeqCst) != tail {\n            return Err(NotWrittenCause::TooManyInFlight);\n        }\n        let new', FRONTIER),
 ('crates/store-io-engine/src/frontier.rs', '        self.limit.load(Ordering::Acquire)\n    }\n\n    /// Raises', '        self.limit.load(Ordering::Acquire).max(u64::MAX)\n    }\n\n    /// Raises', COMBINET),
 ('crates/store-io-engine/src/lifecycle.rs', '        if claimed() {\n            return Err(', '        if claimed() && false {\n            return Err(', COMBINET),
 ('crates/store-io-engine/src/lifecycle.rs', '        if claimed() {\n            r.gate.restore();', '        if claimed() && false {\n            r.gate.restore();', COMBINE_LIB),
 ('crates/store-io-engine/src/lifecycle.rs', '        if claimed() {\n            r.gate.restore();\n            return Err(', '        if claimed() {\n            return Err(', COMBINE_LIB),
 (COMBINE_SRC, '        if t.handles == 0 {', '        if t.handles == 0 && false {', COMBINET),
 (COMBINE_SRC, '            t.start = f.tail();', '            t.start = 0;', COMBINET),
 (COMBINE_SRC, '            if state.gate.live().is_err() {', '            if state.gate.live().is_err() && false {', COMBINE_LIB),
 (COMBINE_SRC, '                f.release_claim();\n                return Err(not_written(NotWrittenCause::TooManyInFlight', '                return Err(not_written(NotWrittenCause::TooManyInFlight', COMBINE_LIB),
 (COMBINE_SRC, '                return Err(not_written(NotWrittenCause::TooManyInFlight, ctx(state)));', '                return Err(not_written(NotWrittenCause::StaleGeneration, ctx(state)));', COMBINE_LIB),
 (COMBINE_SRC, '                Err(_) if self.frontier().is_ok_and(AppendFrontier::claimed) => {', '                Err(_) if self.frontier().is_ok_and(AppendFrontier::claimed) && false => {', COMBINE_LIB),
 (COMBINE_SRC, '            Err(_) if t.staged() == 0 => Ok(()),', '            Err(_) if t.staged() == 0 && false => Ok(()),', COMBINE_LIB),
 (COMBINE_SRC, '        t.buf = None;\n        if let Ok(f) = self.frontier() {', '        if let Ok(f) = self.frontier() {', COMBINE_LIB),
 (COMBINE_SRC, '        t.handles += 1;\n        drop(t);', '        t.handles += 0;\n        drop(t);', COMBINET),
 (COMBINE_SRC, '        self.tail().lock().handles += 1;', '        self.tail().lock().handles += 0;', COMBINET),
 (COMBINE_SRC, '        if t.handles > 0 {', '        if t.handles > 0 && false {', COMBINET),
 (COMBINE_SRC, '            s.inner\n                .domain\n                .poison(FirstCause::new(Some(Op::Write), None));\n            s.wake_frontiers();', '            s.wake_frontiers();', COMBINE_LIB),
 (COMBINE_SRC, '            s.wake_frontiers();\n            return;\n        }', '            s.wake_frontiers();\n        }', COMBINE_LIB),
 (COMBINE_SRC, '        if let Ok(f) = self.frontier() {\n            f.release_claim();', '        if let Ok(f) = self.frontier() {\n            if f.claimed() && false {\n                f.release_claim();\n            }', COMBINET),
 (COMBINE_SRC, '        self.region.store().ready_for(self.state())?;', '        let _ = self.region.store().ready_for(self.state());', COMBINE_LIB),
 (COMBINE_SRC, '        if data.len() > chunk {', '        if data.len() > chunk * 2 {', COMBINET),
 (COMBINE_SRC, '        let fits = staged + data.len() <= chunk;', '        let fits = staged + data.len() < chunk;', COMBINET),
 (COMBINE_SRC, '            t.start + (staged as u64).div_ceil(block) * block', '            t.start + (staged as u64).max(block & 0)', COMBINET),
 (COMBINE_SRC, '        if end > self.frontier()?.limit() {', '        if end >= self.frontier()?.limit() {', COMBINET),
 (COMBINE_SRC, '        if !fits {', '        if false {', COMBINET),
 (COMBINE_SRC, '            seq: t.seq,', '            seq: t.seq + 1,', COMBINET),
 (COMBINE_SRC, '        if r.start != t.start {', '        if false && r.start != t.start {', COMBINE_LIB),
 (COMBINE_SRC, '        zero_tail(&mut buf.as_mut_capacity()[staged..padded]);', '        let _ = padded;', COMBINET),
 (COMBINE_SRC, '            let _empty = b.set_len(0);\n            b', '            let _empty = b.set_len(b.len());\n            b', COMBINET),
 (COMBINE_SRC, '        t.start = r.end;', '        t.start = r.start;', COMBINET),
 (COMBINE_SRC, '        t.seq += 1;', '        t.seq += 0;', COMBINET),
 (COMBINE_SRC, '            if p.seq == t.seq {', '            if p.seq == t.seq && false {', COMBINET),
 (COMBINE_SRC, '            .wait_completed(p.end, || domain.poisoned().is_some())', '            .wait_completed(0, || domain.poisoned().is_some())', COMBINE_LIB),
 (COMBINE_SRC, '        Ok(s.ticket(state, p.offset / block * block, p.end))', '        Ok(s.ticket(state, p.offset + (block & 0), p.end))', COMBINET),
 (COMBINE_SRC, '            t.buf.as_ref().filter(|b| !b.is_empty()).and_then(|buf| {', '            t.buf.as_ref().filter(|_| false).and_then(|buf| {', COMBINET),
 (COMBINE_SRC, '            zero_tail(&mut dst[bytes.len()..]);', '            let _ = &dst;', COMBINET),
 (COMBINE_SRC, '            dst[..bytes.len()].copy_from_slice(&bytes);', '            let _ = &bytes;', COMBINET),
 (COMBINE_SRC, '                let from = offset.max(t.start);', '                let from = t.start;', COMBINET),
 (COMBINE_SRC, '                    let (a, b) = ((from - t.start) as usize, (to - t.start) as usize);', '                    let (a, b) = ((from - t.start) as usize & 0, (to - t.start) as usize);', COMBINET),
 (COMBINE_SRC, '                    let (a, b) = (a.min(staged.len()), b.min(staged.len()));', '                    let (a, b) = (a, b.min(staged.len()).max(a));', COMBINET),
 ('crates/store-io-engine/src/io.rs', '        if let Some(first) = self.inner.domain.poisoned() {\n            return Err(Error::Poisoned { first });\n        }\n        let res = f', '        let res = f', COMBINE_LIB),
 (COMBINE_SRC, '        if p.generation != state.generation {', '        if p.generation != state.generation && false {', COMBINET),
 (COMBINE_SRC, '        if p.epoch != s.inner.epoch || p.region != state.id {', '        if (p.epoch != s.inner.epoch && false) || p.region != state.id {', COMBINET),
 (COMBINE_SRC, '        if p.epoch != s.inner.epoch || p.region != state.id {', '        if p.epoch != s.inner.epoch {', COMBINET),
 (COMBINE_SRC, '        if staged == 0 {\n            return Ok(());', '        if staged == 0 && false {\n            return Ok(());', COMBINE_LIB),
 (COMBINE_SRC, '            f.claim().map_err(|cause| not_written(cause, ctx(state)))?;', '            let _ = f.claim();', COMBINET),
 # V10b1: the live kind, both-slot reads, a shadow region's state.
 ('crates/store-io-format/src/meta.rs', '            Self::Shadow => Err(MetaError::Field("kind")),', '            Self::Shadow => Ok(crate::shadow::KIND),', FORMAT),
 (ENGINE_SLOTS, "        if slots[i].status == SlotStatus::ReadError {", "        if false && slots[i].status == SlotStatus::ReadError {", ENGINE_SLOTS_T),
 (ENGINE_SLOTS, "        writer: if writer {", "        writer: if !writer {", ENGINE_SLOTS_T),
 (ENGINE_SLOTS, "    read_slots(q, file, pool, ats, depth, true)", "    read_slots(q, file, pool, ats, depth, false)", ENGINE_SLOTS_T),
 (V2, "        let (slots, again) = reread_failed_both(q, file, pool, at, slots)?;\n        *retried += u32::from(again);", "        let (slots, again) = reread_failed_both(q, file, pool, at, slots)?;\n        *retried += 0 * u32::from(again);", ENGINE_SLOTS_T),
 (SHADOW_STATE, "        if free.len() != words || slots[at(used)].version().is_none() {", "        if free.len() > words || slots[at(used)].version().is_none() {", SHADOW_STATE_T),
 (SHADOW_STATE, "        if free.len() != words || slots[at(used)].version().is_none() {", "        if free.len() != words {", SHADOW_STATE_T),
 (SHADOW_STATE, "free.last().is_some_and(|w| w >> tail != 0)", "free.last().is_some_and(|w| w >> tail > 1)", SHADOW_STATE_T),
 (SHADOW_STATE, "            self.free_count -= 1;", "            self.free_count -= 0;", SHADOW_STATE_T),
 (SHADOW_STATE, "            self.cursor = p + 1;", "            self.cursor = 0;", SHADOW_STATE_T),
 (SHADOW_STATE, "                    self.free_count += 1;", "                    self.free_count += 0;", SHADOW_STATE_T),
 (SHADOW_STATE, "        let snaps = self.snapshots.keys().next().copied();", "        let snaps = None::<u64>;", SHADOW_STATE_T),
 (SHADOW_STATE, "        let later = match keep.checked_add(1) {", "        let later = match keep.checked_add(0) {", SHADOW_STATE_T),
 (SHADOW_STATE, "        !self.slots.iter().all(SlotNow::writable)", "        !self.slots[0].writable()", SHADOW_STATE_T),
 (SHADOW_STATE, "        if self.rollback.is_some() {", "        if false && self.rollback.is_some() {", SHADOW_STATE_T),
 (SHADOW_STATE, "        self.used = plan.side;", "        let _ = plan.side;", SHADOW_STATE_T),
 (SHADOW_STATE, "        self.retire(plan.version, retired);", "        self.retire(plan.version + 1, retired);", SHADOW_STATE_T),
 (SHADOW_STATE, "        self.used = plan.partner;\n        self.rollback = None;", "        self.used = plan.partner;\n        let _ = &self.rollback;", SHADOW_STATE_T),
 (SHADOW_STATE, "slot(plan.generations.0, true, crcs.0, roots.0);", "slot(plan.generations.0, false, crcs.0, roots.0);", SHADOW_STATE_T),
 (SHADOW_STATE, "            *n -= 1;", "            *n -= 0;", SHADOW_STATE_T),
 # V10b2: the open of shadow regions.
 (SHADOW_OPEN, "                generation: w.generation,\n                owner: w.owner_generation,", "                generation: w.owner_generation,\n                owner: w.owner_generation,", SHADOW_OPEN_T),
 (SHADOW_OPEN, "            SlotInput::Refused\n        }", "            SlotInput::Unreadable\n        }", SHADOW_OPEN_T),
 (SHADOW_OPEN, "        NoRoot::Invalid(Invalid::Released) => Unavailable::HeaderReleased,", "        NoRoot::Invalid(Invalid::Released) => Unavailable::HeaderInvalid,", SHADOW_OPEN_T),
 (SHADOW_OPEN, "        _ => s.writer.is_none_or(|w| w.ro_compat_flags == 0),", "        _ => true,", SHADOW_OPEN_T),
 (SHADOW_OPEN, "    if at.short {", "    if false && at.short {", F2SH),
 (SHADOW_OPEN, "    if let Some(err) = stashed {\n        return Err(err);\n    }", "    let _ = stashed;", F2SH),
 (SHADOW_OPEN, "        *f = !taken;", "        *f = !(taken & 0);", F2SH),
 (SHADOW_OPEN, "            *last &= (1u64 << tail) - 1;", "            *last &= u64::MAX;", F2SH),
 (SHADOW_OPEN, "        if v_other < version {", "        if v_other > version {", F2SH),
 (SHADOW_OPEN, "                let mut only = o & !n;", "                let mut only = o & !(n & 0);", F2SH),
 (SHADOW_OPEN, "        let mut f = vec![(header_a, block), (header_b, block), extent];", "        let mut f = vec![(header_a, block), (header_b, block)];", F2SH),
 (ENGINE_SLOTS, "                Some(bytes) => out[done..done + n].copy_from_slice(bytes),", "                Some(bytes) => out[done..done + n].fill(bytes.len() as u8 & 0),", F2SH),
 (V2, "    let last_writer = (!vm.clean_close).then_some(vm.base.owner_generation);", "    let last_writer = Some(vm.base.owner_generation);", F2SH),
 (V2, "    let last_writer = (!vm.clean_close).then_some(vm.base.owner_generation);", "    let last_writer = (!vm.clean_close).then_some(vm.base.owner_generation + 1);", F2SH),
 (V2, "    let last_writer = (!vm.clean_close).then_some(vm.base.owner_generation);", "    let last_writer = (!report.clean_close).then_some(vm.base.owner_generation);", F2SH),
 (SHADOW_OPEN, "    let written = (!named.is_empty()).then_some(named);", "    let written: Option<Vec<Extent>> = None.filter(|_: &Vec<Extent>| named.is_empty());", F2SH),
 (OPEN2, "            if let Some(r) = found.rollback {", "            if let Some(r) = found.rollback.filter(|_| false) {", F2SH),
 (OPEN2, '        kind: RegionKind::Shadow,\n        flags: 0,', '        kind: RegionKind::Page,\n        flags: 0,', F2SH),
 (OPEN2, "                decoded: found.region_generation.map(|g| (g, !found.foreign)),", "                decoded: found.region_generation.map(|g| (g, true || found.foreign)),", F2SH),
 (OPEN2, "            if raw.kind == shadow::KIND {", "            if raw.kind == shadow::KIND + 1 {", F2SH),
 ('crates/store-io-engine/src/store.rs', '            .find(|u| u.name == name.as_str() && u.kind == kind)', '            .find(|u| u.name == name.as_str())', F2SH),
 (OPEN2, '                                kind: RegionKind::Shadow,\n                                reason: if short {', '                                kind: RegionKind::Page,\n                                reason: if short {', F2SH),
 (EXPORTINFO, '        if self.kind == RegionKind::Shadow {', '        if self.kind == RegionKind::Shadow && false {', EXPORTINFO_T),
 ('crates/store-io-engine/src/export.rs', '            RegionKind::Append | RegionKind::Page | RegionKind::Slot\n        ) {', '            RegionKind::Append | RegionKind::Page | RegionKind::Slot | RegionKind::Shadow\n        ) {', EXPORT_T),
 ("crates/store-io-engine/src/copy.rs", "            .find(|r| !shadows && r.kind == RegionKind::Shadow)", "            .find(|r| !shadows && r.kind == RegionKind::Shadow && false)", F2SH),
 (SHADOW_STATE, "        if rollback.is_none() && slots[at(other(used))].version().is_none() {", "        if false && rollback.is_none() && slots[at(other(used))].version().is_none() {", SHADOW_STATE_T),
 (SHADOW_STATE, "        if retired.values().flatten().any(|&p| is_free(p)) {", "        if false && retired.values().flatten().any(|&p| is_free(p)) {", SHADOW_STATE_T),
 (SHADOW_STATE, "            p >= physical\n                ||", "            p >= physical && false\n                ||", SHADOW_STATE_T),
 (SHADOW_STATE, "                word &= u64::MAX << (start % 64);", "                word &= u64::MAX;", SHADOW_STATE_T),
 (SHADOW_STATE, "        let cap = CACHE_PAGES.min(CACHE_BYTES / page_size.max(1));", "        let cap = CACHE_PAGES.max(CACHE_BYTES / page_size.max(1));", SHADOW_STATE_T),
 (SHADOW_STATE, "        line.2 = tick;", "        line.2 = tick & 0;", SHADOW_STATE_T),
 (SHADOW_STATE, "        if self.cap == 0 {", "        if false && self.cap == 0 {", SHADOW_STATE_T),
 (SHADOW_STATE, "        if self.lines.len() >= self.cap {", "        if self.lines.len() > self.cap {", SHADOW_STATE_T),
 (SHADOW_STATE, "                .min_by_key(|(_, l)| l.2)", "                .max_by_key(|(_, l)| l.2)", SHADOW_STATE_T),
 (SHADOW_STATE, "        if let Some(line) = self.lines.iter_mut().find(|l| l.0 == key) {", "        if let Some(line) = self.lines.iter_mut().find(|l| l.0 == key && false) {", SHADOW_STATE_T),
 (SHADOW_STATE, "        self.snapshots\n            .iter()\n            .find(|&(&v, &n)|", "        self.snapshots\n            .iter()\n            .rev()\n            .find(|&(&v, &n)|", SHADOW_STATE_T),
 (SHADOW_REGION, "        if got.is_err() {", "        if false && got.is_err() {", F2SR),
 (SHADOW_REGION, "        if !dir.written() {\n            out.fill(0);", "        if !dir.written() {", F2SR),
 (SHADOW_REGION, "        if !map.written() {\n            out.fill(0);", "        if !map.written() {", F2SR),
 (SHADOW_REGION, "        if !data.written() {\n            out.fill(0);", "        if !data.written() {", F2SR),
 (SHADOW_REGION, "        if crc32c(out) != data.crc32c {", "        if false && crc32c(out) != data.crc32c {", F2SR),
 (SHADOW_REGION, "            .min(u64::from(self.geometry.pages()));", ";", F2SR),
 (SHADOW_REGION, "        let map_span = self.span(u64::from(m) * u64::from(e), u64::from(e));", "        let map_span = self.span(u64::from(m), u64::from(e));", F2SR),
 (SHADOW_REGION, "        if keeps {\n            let bytes", "        if false && keeps {\n            let bytes", F2SR),
 (SHADOW_REGION, "            Ok(n) if n == out.len() => Ok(()),", "            Ok(n) if n <= out.len() => Ok(()),", F2SR),
 (SHADOW_REGION, "        Error::Corruption { kind, .. } => Error::Corruption { kind, ctx: span },", "        Error::Corruption { kind, ctx } => Error::Corruption { kind, ctx },", F2SR),
 (SHADOW_REGION, "        Error::Io { op, raw, .. } => Error::Io { op, raw, ctx: span },", "        Error::Io { op, raw, ctx } => Error::Io { op, raw, ctx },", F2SR),
 (SHADOW_REGION, "        inner.hold(root.version());", "        inner.hold(0);", F2SR),
 (SHADOW_REGION, "            inner.unhold(self.version);", "            if false {\n                inner.unhold(self.version);\n            }", F2SR),
 (SHADOW_REGION, "            let r = i.rollback?;", "            let r = i.rollback.filter(|_| false)?;", F2SR),
 (SHADOW_REGION, "        if out.len() != ps {", "        if out.len() > ps {", F2SR),
 (PROV2, "        let (root_a, payload_a) = encoded(true)?;", "        let (root_a, payload_a) = encoded(false)?;", F2SP),
 (PROV2, "        let (root_b, payload_b) = encoded(false)?;", "        let (root_b, payload_b) = encoded(true)?;", F2SP),
 (PROV2, "            &next(SlotIndex::B, 2, crc_a, &payload_b),", "            &next(SlotIndex::B, 1, crc_a, &payload_b),", F2SP),
 (PROV2, "        let fill = pl.fill.to_u8();\n", "        let fill = 0;\n", F2SP),
 (SHADOW_STATE, "            *last = (1u64 << tail) - 1;\n        }\n    }\n    Some(free)", "            *last = u64::MAX;\n        }\n    }\n    Some(free)", SHADOW_STATE_T),
 (SHADOW_STATE, "        if inner.free_count() != geometry.physical() {", "        if false && inner.free_count() != geometry.physical() {", SHADOW_STATE_T),
 (ENGINE_OPTIONS, "        let reserve = self.reserve.map_or(2 * pages, u64::from);", "        let reserve = self.reserve.map_or(pages, u64::from);", F2SP),
 (ENGINE_OPTIONS, "        let n = (pages + reserve + 3 * tree).max(2 * (pages + tree) + 3);", "        let n = pages + reserve + 3 * tree;", F2SP),
 (ENGINE_OPTIONS, "        let tree = map + map.div_ceil(per);", "        let tree = map;", F2SP),
 (ENGINE_OPTIONS, 'inside("pages", u64::from(self.pages), (1, ', 'inside("pages", u64::from(self.pages), (0, ', F2SP),
 (ENGINE_OPTIONS, " || size < sizes.0 || size > sizes.1 {", " || size > sizes.1 {", F2SP),
 # V10c1 review (M2, L2).
 (PROV2, "        let (wb, _need) = durable_write::<P>(", "        let wb = slot_write::<P>(", F2SP),
 (FORMAT_SHADOW, "            data_size: self.capacity,", "            data_size: 0,", F2SP),
 (ENGINE_OPTIONS, "(max_page as u64).min(1 << MAX_LOG2_PAGE)", "(2 * max_page as u64).min(1 << MAX_LOG2_PAGE)", F2SP),
 (ENGINE_OPTIONS, "        if caller_capacity(log2_block, g.dir_pages()).is_none() {", "        if false && caller_capacity(log2_block, g.dir_pages()).is_none() {", F2SP),
 (SHADOW_REGION, "        let geometry = opts.geometry(self.inner.layout.log2_block, self.chunk())?;", "        let geometry = opts.geometry(self.inner.layout.log2_block, self.max_op())?;", F2SP),
 # Shadow transactions (V10c2): the commit's order, its slot, its room,
 # its patching, what it retires, and what an abort gives back.
 (SHADOW_TXN, "        let _flushed = s.barrier_for(&r, entry)?;", "        let _flushed = &entry;", F2SC),
 (SHADOW_TXN, "            index: slot_index(plan.side),", "            index: slot_index(match plan.side {\n                Side::A => Side::B,\n                Side::B => Side::A,\n            }),", F2SC),
 (SHADOW_TXN, "            generation: plan.generation,", "            generation: plan.generation - 1,", F2SC),
 (SHADOW_TXN, "            inner.after_commit(&plan, info.header_crc32c, root_bytes, retired);", "            inner.after_commit(&plan, info.header_crc32c, root_bytes, Vec::new());\n            let _ = retired;", F2SC),
 (SHADOW_TXN, "                let n = 1 + u32::from(new_map) + u32::from(new_dir);", "                let n = 1 + u32::from(new_map);", F2SC),
 (SHADOW_TXN, "            inner.give_back(&self.taken());", "            let _ = self.taken();", F2SC),
 (SHADOW_TXN, "                    if crc32c(out) == e.crc32c {", "                    if true || crc32c(out) == e.crc32c {", F2SC),
 (SHADOW_TXN, "            if named.written() {\n                retired.push(named.physical);", "            if named.written() && false {\n                retired.push(named.physical);", F2SC),
 (SHADOW_TXN, "            let (entries, replaced) = patch(&old, &changes).ok_or_else(|| corrupt(r))?;\n            retired.extend(replaced);\n            let x = *self.maps", "            let (entries, replaced) = patch(&old, &changes).ok_or_else(|| corrupt(r))?;\n            let _ = replaced;\n            let x = *self.maps", F2SC),
 (SHADOW_TXN, "                    crc32c: crc32c(data),", "                    crc32c: crc32c(data) ^ 1,", F2SC),
 (SHADOW_TXN, "                if fate.unknown() {", "                if !fate.unknown() {", F2SC),
 (SHADOW_TXN, "                        .end_txn();\n                }\n                return Err(fate.fate_error());", "                        .after_commit(&plan, 0, root_bytes.clone(), retired.clone());\n                }\n                return Err(fate.fate_error());", F2SC),
 (SHADOW_STATE, "        if self.txn {\n            return Err(Refusal::Busy);", "        if false && self.txn {\n            return Err(Refusal::Busy);", F2SC),
 (SHADOW_STATE, "        let snaps = self.snapshots.keys().next().copied();", "        let snaps = None::<u64>;", F2SC),
 (SHADOW_MAP, "        if slot.written() && slot.physical != entry.physical {", "        if slot.physical != entry.physical {", SHADOW_MAP_T),
 (SHADOW_MAP, "        if slot.written() && slot.physical != entry.physical {", "        if slot.written() {", SHADOW_MAP_T),
 (SHADOW_MAP, "            out.entry(d * e + k).or_default().push((j, entry));", "            out.entry(d * e.min(1) + k).or_default().push((j, entry));", SHADOW_MAP_T),
 (SHADOW_MAP, "            out.entry(d * e + k).or_default().push((j, entry));", "            out.entry(d * e + k).or_default().push((j / 2, entry));", F2SC),
 # V10c3: accepting a rollback, releasing a shadow region.
 (SHADOW_ACCEPT, "            if now != Some(reported) || inner.reported != reported || !same_root {", "            if now.is_none() && inner.reported != reported || !same_root {", F2SA),
 (SHADOW_ACCEPT, "            if inner.rollback.is_none() {\n                return Err(not_written(NotWrittenCause::InvalidOptions", "            if inner.rollback.is_none() && false {\n                return Err(not_written(NotWrittenCause::InvalidOptions", F2SA),
 (SHADOW_ACCEPT, "restamped(&used_root, log2, st, plan.stamp, true)", "restamped(&used_root, log2, st, plan.stamp + 1, true)", F2SA),
 (SHADOW_ACCEPT, "restamped(&used_root, log2, st, plan.stamp, true)", "restamped(&used_root, log2, st, plan.stamp, false)", F2SA),
 (SHADOW_ACCEPT, "restamped(&used_root, log2, st, plan.stamp, false)", "restamped(&used_root, log2, st, plan.stamp, true)", F2SA),
 (SHADOW_ACCEPT, "            side: plan.twin,\n            generation: plan.generations.0,", "            side: plan.partner,\n            generation: plan.generations.0,", F2SA),
 (SHADOW_ACCEPT, "            side: plan.partner,\n            generation: plan.generations.1,", "            side: plan.twin,\n            generation: plan.generations.1,", F2SA),
 (SHADOW_ACCEPT, "            Err(_) => st\n                .inner\n                .lock()\n                .unwrap_or_else(PoisonError::into_inner)\n                .after_accept_first(&plan, crc1, twin_root),", "            Err(_) if false => st\n                .inner\n                .lock()\n                .unwrap_or_else(PoisonError::into_inner)\n                .after_accept_first(&plan, crc1, twin_root),\n            Err(_) => {}", F2SA),
 (SHADOW_ACCEPT, "            released: true,", "            released: false,", F2SA),
 (SHADOW_ACCEPT, "        region_generation: st.region_generation,", "        region_generation: st.region_generation + 1,", F2SA),
 (SHADOW_ACCEPT, "    let found = check_shadow(&mut rd, &slots, &place, st.last_writer)?;", "    let found = check_shadow(&mut rd, &slots, &place, st.last_writer.and(None))?;", F2SA),
 (SHADOW_STATE, "        if self.read_only() {\n            return Err(Refusal::ReadOnly);\n        }\n        let Some(rollback) = self.rollback else {", "        if false && self.read_only() {\n            return Err(Refusal::ReadOnly);\n        }\n        let Some(rollback) = self.rollback else {", F2SA),
 (SHADOW_STATE, "            .find(|&(&v, &n)| n > usize::from(Some(v) == base))", "            .find(|&(&v, &n)| n > usize::from(Some(v) == base && false))", F2SC),
 (LIFECYCLE2_SRC, "        if Self::shadow_busy(r) {", "        if false && Self::shadow_busy(r) {", F2SA),
 (LIFECYCLE2_SRC, "            Some(st) => vec![st.extent],", "            Some(_) => extents,", F2SA),
 (LIFECYCLE2_SRC, "            self.write_released(r, &mut header, w)", "            if r.kind == store_io_format::meta::RegionKind::Shadow && false {\n                self.write_released(r, &mut header, w)\n            } else {\n                Ok(())\n            }", F2SA),
 ("crates/store-io-engine/src/lifecycle.rs", "        if r.kind == RegionKind::Slot || (r.kind == RegionKind::Shadow && how == Retire::Recycle) {", "        if r.kind == RegionKind::Slot || r.kind == RegionKind::Shadow {", F2SA),
 # The V10c2 review's M1: a failure after the root's write is issued.
 (STORE_SRC, "            .map_err(WriteFate::Unknown)?;", "            .map_err(WriteFate::Refused)?;", F2SC),
 (STORE_SRC, "            Self::Unknown(e) => in_doubt(e, None),", "            Self::Unknown(e) => e,", F2SC),
 # The V10c2 review's L1: a refused data write gives its pages back.
 (SHADOW_TXN, "                    st.inner\n                        .lock()\n                        .unwrap_or_else(PoisonError::into_inner)\n                        .give_back(&got);", "                    let _ = &got;", F2SC),
 (SHADOW_TXN, "                    if new_map {\n                        let _gone = self.maps.remove(&m);\n                    }", "                    let _ = new_map;", F2SC),
 # The V10c3 review: write 1 alone is the accept (M1), the release's
 # header planned before the metadata lock (M2), the root used compared
 # by the accept's re-judge (L1).
 (SHADOW_ACCEPT, "            Err(_) => st\n                .inner\n                .lock()\n                .unwrap_or_else(PoisonError::into_inner)\n                .after_accept_first(&plan, crc1, twin_root),", "            Err(e) => {\n                st.inner\n                    .lock()\n                    .unwrap_or_else(PoisonError::into_inner)\n                    .after_accept_first(&plan, crc1, twin_root);\n                return Err(e);\n            }", F2SA),
 (SHADOW_ACCEPT, "            Err(e) if s.inner.domain.poisoned().is_some() => {", "            Err(e) if s.inner.domain.poisoned().is_some() && false => {", F2SA),
 (SHADOW_ACCEPT, "inner.reported != reported || !same_root {", "inner.reported != reported || !(same_root || true) {", F2SA),
 (SHADOW_ACCEPT, "            root: inner.root_used().to_vec(),\n        }))", "            root: inner.root_used().to_vec(),\n        }).filter(|_| false))", F2SA),
 # V10c4 (plan 6.6): a damaged slot's cause, the free set's union, and the
 # format's rules against the shared oracle and the engine's model.
 (SHADOW_OPEN, "        SlotStatus::BadPayloadCrc => match s.writer {\n            Some(w) => SlotInput::Damaged {\n                generation: w.generation,\n                owner: w.owner_generation,\n            },", "        SlotStatus::BadPayloadCrc => match s.writer {\n            Some(_) => SlotInput::Unreadable,", F2SH),
 (SHADOW_STATE, "                    *word |= bit;", "                    *word &= bit;", SHADOW_MODEL_T),
 (SHADOW_STATE, "            self.free_count -= 1;", "            self.free_count -= 0;", SHADOW_MODEL_T),
 (SHADOW_STATE, "        self.retire(plan.version, retired);", "        self.retire(plan.version + 1, retired);", SHADOW_MODEL_T),
 (SHADOW_TXN, "            inner.give_back(&self.taken());", "            let _ = self.taken();", SHADOW_MODEL_T),
 (SHADOW_ACCEPT, "restamped(&used_root, log2, st, plan.stamp, true)", "restamped(&used_root, log2, st, plan.stamp + 1, true)", SHADOW_MODEL_T),
 (FORMAT_SHADOW, "            Some(above) if above > two => above,", "            Some(above) if above > two => two,", FORMAT_SHADOW_T),
 (FORMAT_SHADOW, "        } if v > version => Loss::Lost(v),", "        } if v > version => Loss::Lost(v + 1),", FORMAT_SHADOW_SIM_T),
 (FORMAT_SHADOW, "        Damaged { generation: g, .. } if twin && Some(g) == generation.checked_add(1) => {", "        Damaged { generation: g, .. } if twin && Some(g) == generation.checked_add(2) => {", FORMAT_SHADOW_SIM_T),
 (FORMAT_SHADOW, "        ) if owner == w => RollbackCause::UncleanStop,", "        ) if owner != w => RollbackCause::UncleanStop,", FORMAT_SHADOW_SIM_T),
 (FORMAT_SHADOW, "        Damaged { generation: g, .. } if g < generation => Loss::NoneLost,", "        Damaged { generation: g, .. } if g < generation => Loss::PossiblyLost(next),", FORMAT_SHADOW_T),
 (FORMAT_SHADOW, "    let Some(two) = survivor.checked_add(2) else {", "    let Some(two) = survivor.checked_add(1) else {", FORMAT_SHADOW_T),
 (FORMAT_SHADOW, "        } if v > version => Loss::Lost(v),", "        } if v > version => Loss::NoneLost,", SHADOW_MODEL_T),
 # V10d: shadow regions copied.
 (COPY_SRC, "            .find(|r| !shadows && r.kind == RegionKind::Shadow)", "            .find(|r| shadows && r.kind == RegionKind::Shadow)", F2SCP),
 (COPY_SRC, "        if now.rollback.is_some() {", "        if now.rollback.is_some() && false {", F2SCP),
 (META2, '    w.u8(h.kind.plain()?)?;', '    w.u8(h.kind.to_u8())?;', FORMAT),
 (COPY_SRC, "            shadow: h.shadow,", "            shadow: h.shadow.filter(|_| false),", F2SCP),
 # Require refused before the target is created; `recreate` checks again
 # (each alone leaves the copy refused; the early one is seen by the
 # target never created).
 (COPY_SRC, "    if let Some(f) = facts.iter().find(|f| require && f.shadow.is_some()) {", "    if let Some(f) = facts.iter().find(|f| false && require && f.shadow.is_some()) {", F2SCP),
 Joint([(COPY_SRC, "    if let Some(f) = facts.iter().find(|f| require && f.shadow.is_some()) {", "    if let Some(f) = facts.iter().find(|f| false && require && f.shadow.is_some()) {"),
        (COPY_SRC, "            if sharing.require {\n                return Err(refused(NotWrittenCause::NotReady, Some(f.source.id)));\n            }\n            return self.recreate_shadow", "            if false {\n                return Err(refused(NotWrittenCause::NotReady, Some(f.source.id)));\n            }\n            return self.recreate_shadow")], F2SCP),
 (COPY_SRC, "            0 => FillPattern::Zeros,\n            1 => FillPattern::KeyedV1,\n", "            0 => FillPattern::Zeros,\n            1 => FillPattern::Zeros,\n", F2SCP),
 (PROV2, "            } if v == version", "            } if v != version", F2SCP),
 (PROV2, "                    .is_ok_and(|now| now.used == store_io_format::shadow::Side::B) =>", "                    .is_ok_and(|now| now.used == store_io_format::shadow::Side::A) =>", F2SCP),
 (COPY_SRC, "            0 => FillPattern::Zeros,\n            1 => FillPattern::KeyedV1,\n", "            0 => FillPattern::KeyedV1,\n            1 => FillPattern::KeyedV1,\n", F2SCP),
 (SHADOW_ACCEPT, "    let version = version.unwrap_or(old.version());", "    let version = version.unwrap_or(1);", F2SCP),
 # 0.6.6: unread evidence never raises the class; every member disk judged.
 ("crates/store-io-core/src/decide.rs", "    if ev.missing.contains(Missing::MountOptions) || ev.missing.contains(Missing::InodeFlags) {", "    if ev.missing.contains(Missing::InodeFlags) {", DECIDE),
 ("crates/store-io-core/src/decide.rs", "    if ev.missing.contains(Missing::MountOptions) || ev.missing.contains(Missing::InodeFlags) {", "    if ev.missing.contains(Missing::MountOptions) {", DECIDE),
 ("crates/store-io-core/src/decide.rs", "ev.platform == PlatformKind::Linux && missing.contains(Missing::Stack);", "ev.platform == PlatformKind::Linux && missing.contains(Missing::Stack) && false;", DECIDE),
 ("crates/store-io-core/src/decide.rs", "ev.platform == PlatformKind::Linux && missing.contains(Missing::Stack);", "missing.contains(Missing::Stack);", DECIDE),
 ("crates/store-io-core/src/decide.rs", "    unverified(reasons, missing, trust)\n}", "    refused(DurabilityClass::Unverified, reasons, missing, trust)\n}", DECIDE),
 ("crates/store-io-posix/src/probe/mod.rs", "    if kind == FsKind::Ext4 {\n        effective\n", "    if kind == FsKind::Ext4 {\n        effective || mounted\n", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/mod.rs", "    } else {\n        mounted\n    }", "    } else {\n        mounted || true\n    }", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "    let (mut d, o) = if standing(&b.device) < standing(&a.device) {", "    let (mut d, o) = if standing(&b.device) > standing(&a.device) {", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "    let (mut d, o) = if standing(&b.device) < standing(&a.device) {", "    let (mut d, o) = if false && standing(&b.device) < standing(&a.device) {", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "    if bus_standing(o.bus) < bus_standing(d.bus) {", "    if false && bus_standing(o.bus) < bus_standing(d.bus) {", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "    d.backup_failed = any(d.backup_failed, o.backup_failed);", "    let _ = any(d.backup_failed, o.backup_failed);", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "if d.cache_enabled != Tri::No => 0,", "=> 0,", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "        (Tri::Unknown, OsCacheMode::WriteThrough) => 1,", "        (Tri::Unknown, OsCacheMode::WriteThrough) => 4,", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "    d.atomic = AtomicFields::default();", "", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "        (x, y) => x.min(y),", "        (x, y) => x.max(y),", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "    let missing = a.missing.union(b.missing);", "    let missing = a.missing;", LINUX_PROBE),
 (BLOCK, "        w.unseen |= composed;", "        w.unseen |= composed && false;", LINUX_PROBE),
 (BLOCK, "            _ => w.uncertain = true,", "            _ => {}", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "        OsCacheMode::WriteBack => above,", "        OsCacheMode::WriteBack if above != own => own,\n        OsCacheMode::WriteBack => above,", LINUX_PROBE),
 (BLOCK, "    let below = fewer_flushes(above, own);", "    let below = above;", LINUX_PROBE),
 (BLOCK, "    let below = fewer_flushes(above, own);", "    let below = own;", LINUX_PROBE),
 (BLOCK, "            let least = fewer_flushes(before, above);", "            let least = before;", LINUX_PROBE),
 (BLOCK, "            Some(l) => l.above = above,", "            Some(_) => {}", LINUX_PROBE),
 (BLOCK, "            Err(_) => w.unseen = true,\n        }\n    }\n}", "            Err(_) => {}\n        }\n    }\n}", LINUX_PROBE),
 (BLOCK, "        None if depth > MAX_DEPTH || seen.len() >= MAX_NODES => {\n            w.unseen = true;", "        None if depth > MAX_DEPTH || seen.len() >= MAX_NODES => {", LINUX_PROBE),
 (BLOCK, "        w.unseen = true;\n        slaves.truncate(MAX_SLAVES);", "        slaves.truncate(MAX_SLAVES);", LINUX_PROBE),
 (BLOCK, "        if c.uncertain || (backlog.is_none() && at.exists()) {", "        if c.uncertain {", LINUX_PROBE),
 (BLOCK, 'u.starts_with("crypt-integrity-") || u.starts_with("crypt-subdev-")', 'u.starts_with("crypt-integrity-")', LINUX_PROBE),
 (BLOCK, 'n.contains("_rimage_") || n.contains("_rmeta_")', 'n.contains("_rmeta_")', LINUX_PROBE),
 (BLOCK, 'u.ends_with("-vpool") || n.ends_with("_vdata")', 'u.ends_with("-vpool")', LINUX_PROBE),
 ("crates/store-io-posix/src/probe/mod.rs", "        if w.unseen {\n            all.push(members::Member::unseen());\n        }\n", "", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/mod.rs", "            all.push(members::Member::unseen());\n            continue;", "            continue;", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/mod.rs", "        all.extend(w.leaves.iter().map(|l| {", "        all.extend(w.leaves.iter().take(1).map(|l| {", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/mod.rs", "        if w.uncertain || w.level_unknown {", "        if w.level_unknown {", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/mod.rs", "FsKind::Ext4 if journaled && !internal => vec![None],", "FsKind::Ext4 if journaled && !internal => Vec::new(),", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/mod.rs", "FsKind::Ext4 if journaled && !internal => vec![None],", "FsKind::Ext4 if (journaled || true) && !internal => vec![None],", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "                && nv.backup_failed != Tri::Yes =>", "=>", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "                && nv.cache_present == Tri::No\n", "", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "    if !same_model {", "    if false {", LINUX_PROBE),
 ("crates/store-io-core/src/decide.rs", "    if d.cache_present != Tri::Yes && d.backup_failed == Tri::Yes {", "    if d.cache_present == Tri::No && d.backup_failed == Tri::Yes {", DECIDE),
 ("crates/store-io-core/src/decide.rs", "    if d.cache_present != Tri::Yes && d.backup_failed == Tri::Yes {", "    if d.backup_failed == Tri::Yes {", DECIDE),
 ("crates/store-io-core/src/decide.rs", "        reasons.insert(Reason::BackupFailed);\n        return unverified(reasons, missing, trust);", "        reasons.insert(Reason::BackupFailed);\n        if !flushes_reach_device(ev) {\n            return unverified(reasons, missing, trust);\n        }", DECIDE),
 ("crates/store-io-posix/src/probe/members.rs", "        (Tri::No | Tri::Unknown, OsCacheMode::WriteBack) if d.backup_failed == Tri::Yes => 2,\n", "", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/mod.rs", "        if w.uncertain || w.level_unknown {", "        if w.uncertain {", LINUX_PROBE),
 (BLOCK, "        self.top.filter(|_| !self.stopped)", "        self.top", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/mod.rs", "    walks.extend(others.iter().map(|o| o.and_then(|d| walk(d.0, d.1))));", "    walks.extend(others.iter().take(0).map(|o| o.and_then(|d| walk(d.0, d.1))));", LINUX_PROBE),
 (BLOCK, "    w.stopped |= holds && below != OsCacheMode::WriteBack;", "    w.stopped |= holds && own != OsCacheMode::WriteBack;", LINUX_PROBE),
 (BLOCK, "    w.stopped |= holds && below != OsCacheMode::WriteBack;", "    w.stopped |= (holds || true) && below != OsCacheMode::WriteBack;", LINUX_PROBE),
 (BLOCK, "    if !composed && !node.join(\"bcache\").is_dir() {\n        w.uncertain = true;", "    if !composed && !node.join(\"bcache\").is_dir() {", LINUX_PROBE),
 (BLOCK, "        if name_bus(&file_name(&node)) == Some(Bus::Remote)\n", "        if false\n", LINUX_PROBE),
 (BLOCK, "        None => !lvm_raid_member(name, uuid),", "        None => true,", LINUX_PROBE),
 (BLOCK, "        Some(StackLayer::Thin) => u.ends_with(\"-tpool\") || n.ends_with(\"-tpool\"),", "        Some(StackLayer::Thin) => false,", LINUX_PROBE),
 ("crates/store-io-posix/src/probe/members.rs", "if !leaf.cache_mode_read || above == OsCacheMode::Unknown {", "if !leaf.cache_mode_read {", LINUX_PROBE),
 ("crates/store-io-core/src/decide.rs", "        && d.cache_present == Tri::No\n        && d.backup_failed == Tri::Yes\n    {\n        r.insert(Reason::BackupFailed);", "        && d.cache_present == Tri::No\n        && d.backup_failed == Tri::Yes\n        && false\n    {\n        r.insert(Reason::BackupFailed);", DECIDE),
 # V11 (R5.10): a batch writes and flushes every new file before any
 # rename (here each renamed after its own flush, before the next is
 # written), flushes the directory once after the last rename, holds the
 # handle's change mutex and the directory's lock throughout, refuses a
 # name twice (compared folded), and reports the renames done
 Joint([(DIR_SRC, '        for (&(_, data), Names { temp, .. }) in items.iter().zip(&names) {', '        for (&(_, data), Names { temp, target, .. }) in items.iter().zip(&names) {'),
        (DIR_SRC, "            files.push(if by_name { None } else { Some(file) });\n        }\n        // The commit point", "            let _early = self.platform.rename_replace(&self.dir, temp, target, &file);\n            files.push(if by_name { None } else { Some(file) });\n        }\n        // The commit point"),
        (DIR_SRC, '            match self.put_in_place(names, file) {', '            let _ = (names, &file);\n            match Ok::<(), PutError>(()) {')], DIRB),
 # Renaming by name: each new file closed once flushed (here kept open)
 (DIR_SRC, "            files.push(if by_name { None } else { Some(file) });", "            files.push(if by_name && false { None } else { Some(file) });", DIRB),
 Joint([(DIR_SRC, "                Ok(()) => renamed += 1,", "                Ok(()) => {\n                    renamed += 1;\n                    if renamed + 1 == items.len() {\n                        let _ = self.platform.sync_dir(&self.dir);\n                    }\n                }"),
        (DIR_SRC, "            (Ok(()), _) => sync(),", "            (Ok(()), _) => Ok(()),")], DIRB),
 (DIR_SRC, "            (Ok(()), _) => sync(),", "            (Ok(()), _) => {\n                let _ = self.platform.sync_dir(&self.dir);\n                Ok(())\n            }", DIRB),
 (DIR_SRC, "        let _owner = self.change_lock().map_err(BatchError::before)?;", "        drop(self.change_lock().map_err(BatchError::before)?);", DIRB),
 (DIR_SRC, "        let _one_at_a_time = self.change.lock().unwrap_or_else(PoisonError::into_inner);\n        self.writable().map_err(BatchError::before)?;", "        drop(self.change.lock().unwrap_or_else(PoisonError::into_inner));\n        self.writable().map_err(BatchError::before)?;", DIRB),
 (DIR_SRC, "            if !seen.insert(lower) {", "            if !seen.insert(name.to_owned()) && !lower.is_empty() {", DIRB),
 (DIR_SRC, "            if !seen.insert(lower) {", "            if false && !seen.insert(lower) {", DIRB),
 (DIR_SRC, "                .flat_map(|c| c.to_uppercase().flat_map(char::to_lowercase))", "                .flat_map(char::to_lowercase)", DIRB),
 (DIR_SRC, "        if let Some(first) = self.poisoned.get() {\n            cleanup(files);", "        if let Some(first) = self.poisoned.get().filter(|_| false) {\n            cleanup(files);", DIRB),
 (DIR_SRC, "                Ok(()) => renamed += 1,", "                Ok(()) => renamed += 2,", DIRB),
 ('crates/store-io-engine/src/directory.rs', '            for n in names.iter().take(made) {', '            for n in names.iter().take(made.saturating_sub(1)) {', DIRB),
 (DIR_SRC, "            let too_large = data.len() as u64 > self.max_object;", "            let too_large = data.len() as u64 > self.max_object && false;", DIRB),
 (DIR_SRC, 'inside("open_budget", opts.open_budget as u64, (1, u64::MAX))?;', 'inside("open_budget", opts.open_budget as u64, (0, u64::MAX))?;', DIRB),
 # The read cache: the handle dropped after each rename or unlink of its
 # name through this handle; a reader's handle kept only if its name's
 # epoch is unchanged since before its open, and offered only after its
 # read; at most the budget kept; invalidation by the folded name
 ('crates/store-io-engine/src/directory.rs', '        let put = self.put_in_place(&names, Some(file));\n        self.forget(name);\n', '        let put = self.put_in_place(&names, Some(file));\n', DIRB),
 (DIR_SRC, "        let unlinked = self.platform.unlink(&self.dir, &target);\n        self.forget(name);\n", "        let unlinked = self.platform.unlink(&self.dir, &target);\n", DIRB),
 (DIR_SRC, "        self.cache.invalidate(&keys, fold);\n", "", DIRB),
 (DIRMODE, "                Some(e) if e.epoch != self.epoch || e.handle.is_some() => false,", "                Some(e) if (e.epoch != self.epoch && false) || e.handle.is_some() => false,", DIRB),
 (DIRMODE, "                Some(e) if e.epoch != self.epoch || e.handle.is_some() => false,", "                Some(e) if (e.epoch != self.epoch && false) || e.handle.is_some() => false,", DIRMODE_T),
 (DIRMODE, "                g.epochs += 1;\n                e.epoch = g.epochs;\n", "", DIRMODE_T),
 (DIRMODE, "        while g.open > self.cache.budget {", "        while g.open > self.cache.budget + 1 {", DIRB),
 (DIRMODE, "        while g.open > self.cache.budget {", "        while g.open > self.cache.budget + 1 {", DIRMODE_T),
 (DIRMODE, "                .min_by_key(|(_, e)| e.used)", "                .max_by_key(|(_, e)| e.used)", DIRMODE_T),
 (DIRMODE, "                e.used = tick;\n                return Lookup::Hit(Arc::clone(h));", "                return Lookup::Hit(Arc::clone(h));", DIRMODE_T),
 (DIRMODE, "                if !keys.iter().any(|k| may_alias(k, &f)) {", "                if !keys.iter().any(|k| may_alias(k, k) && k.0 == *n && !f.0.is_empty()) {", DIRMODE_T),
 (DIRMODE, "                if !keys.iter().any(|k| may_alias(k, &f)) {", "                if !keys.iter().take(1).any(|k| may_alias(k, &f)) {", DIRMODE_T),
 # Non-ASCII case, normalization and compatibility forms: a pair of
 # which either name, as given, is non-ASCII may alias
 (DIRMODE, "    key.0 == other.0 || key.1 || other.1", "    key.0 == other.0", DIRMODE_T),
 (DIRMODE, "    key.0 == other.0 || key.1 || other.1", "    key.0 == other.0 || (key.1 && other.1)", DIRB),
 (DIRMODE, "    (fold(name), !name.is_ascii())", "    (fold(name), !fold(name).is_ascii())", DIRMODE_T),
 (DIRMODE, "        '\\u{37E}' => return Some(\";\".to_owned()),", "        '\\u{37E}' => return None,", DIRMODE_T),
 (DIRMODE, "        '\\u{1FEF}' => return Some(\"`\".to_owned()),", "        '\\u{1FEF}' => return None,", DIRMODE_T),
 (DIRMODE, "                e.readers == 0 && e.handle.is_none()", "                e.handle.is_none() && false", DIRMODE_T),
 # (No entry for offering the reader's handle before its read rather than
 # after: equivalent, since an invalidation after the insert drops the
 # cached handle itself; the epoch covers only the open-to-insert window.
 # None for the Arc hold of a read in flight: dropping the reader's clone
 # does not compile (the read borrows it), so a unit test checks the held
 # handle outlives eviction and invalidation instead. None for the
 # invalidation just before each rename: it keeps this handle's own file
 # off the target for the legacy Windows rename only, which the simulator
 # does not model; the pass after the renames is what correctness needs,
 # and has its entry.)
 # V11c: either side of a pair non-ASCII aliases; fullwidth forms and the
 # dot leaders fold to ASCII (the reserved-name guard and duplicates)
 (DIRMODE, "    key.0 == other.0 || key.1 || other.1", "    key.0 == other.0 || key.1", DIRMODE_T),
 (DIRMODE, "    key.0 == other.0 || key.1 || other.1", "    key.0 == other.0 || other.1", DIRMODE_T),
 (DIRMODE, "        '\\u{FF01}'..='\\u{FF5E}' => {", "        '\\u{FF01}'..='\\u{FF5D}' => {", DIRMODE_T),
 (DIRMODE, "            let ascii = char::from_u32(c as u32 - 0xFF01 + 0x21)?;", "            let ascii = char::from_u32(c as u32 - 0xFF01 + 0x20)?;", DIRMODE_T),
 (DIRMODE, "        '\\u{2024}' | '\\u{FE52}' => return Some(\".\".to_owned()),", "        '\\u{2024}' => return Some(\".\".to_owned()),", DIRMODE_T),
 (DIRMODE, "        '\\u{2024}' | '\\u{FE52}' => return Some(\".\".to_owned()),", "        '\\u{FE52}' => return Some(\".\".to_owned()),", DIRB),
 (DIRMODE, "        '\\u{FE63}' => return Some(\"-\".to_owned()),", "        '\\u{FE62}' => return Some(\"-\".to_owned()),", DIRMODE_T),
 (DIRMODE, "        '\\u{FE63}' => return Some(\"-\".to_owned()),", "        '\\u{FE63}' => return Some(\"_\".to_owned()),", DIRB),
 (DIRMODE, "        '\\u{FF01}'..='\\u{FF5E}' => {", "        '\\u{FF02}'..='\\u{FF5E}' => {", DIRMODE_T),
 # V12: NUMA placement (R5.11) and the memory registrar (R5.12). The pool
 # placed and registered, its slots as it is, the registration paired
 # with the unmap; the report's outcomes; the flush thread placed by the
 # create or open; Windows and Linux placement calls.
 (POOL_SRC, "        let mut arena = Arena::placed(mapped, placement.node).map_err(PoolError::Arena)?;", "        let mut arena = Arena::placed(mapped, None).map_err(PoolError::Arena)?;", BUF_PLACE),
 (POOL_SRC, "        if let Some(r) = &placement.registrar {\n            arena.register(r);\n        }\n", "        if let Some(r) = placement.registrar.as_ref().filter(|_| false) {\n            arena.register(r);\n        }\n", BUF_PLACE),
 (POOL_SRC, "            self.inner.sensitive,\n            &self.inner.placement,\n", "            self.inner.sensitive,\n            &Placement { node: None, ..self.inner.placement.clone() },\n", BUF_PLACE),
 (POOL_SRC, "            self.inner.sensitive,\n            &self.inner.placement,\n", "            self.inner.sensitive,\n            &Placement { registrar: None, ..self.inner.placement.clone() },\n", BUF_PLACE),
 ("crates/store-io-buf/src/slots.rs", "        let mut arena = Arena::placed(mapped, placement.node).map_err(crate::PoolError::Arena)?;", "        let mut arena = Arena::placed(mapped, None).map_err(crate::PoolError::Arena)?;", BUF_PLACE),
 ("crates/store-io-buf/src/slots.rs", "        if let Some(r) = &placement.registrar {\n            arena.register(r);\n        }\n", "        if let Some(r) = placement.registrar.as_ref().filter(|_| false) {\n            arena.register(r);\n        }\n", BUF_PLACE),
 (ARENA_SRC, "        if let Some(r) = self.registrar.take() {\n            r.unregister(self.ptr, self.len);", "        if let Some(r) = self.registrar.take().filter(|_| false) {\n            r.unregister(self.ptr, self.len);", BUF_PLACE),
 (ARENA_SRC, "            Some(n) => sys::map_on(len, n)?,", "            Some(n) => {\n                let _ = sys::map_on;\n                (sys::map(len)?, NodeBinding::Placed(n))\n            }", BUF_PLACE),
 (ARENA_SRC, "                u32::from(node),\n", "                u32::from(node) + 1,\n", BUF_PLACE_WIN),
 (ARENA_SRC, "            return Ok((p, super::NodeBinding::Placed(node)));", "            return Ok((p, super::NodeBinding::Unsupported));", BUF_PLACE_WIN),
 (ARENA_SRC, "    const MPOL_PREFERRED: libc::c_ulong = 1;", "    const MPOL_PREFERRED: libc::c_ulong = 2;", BUF_PLACE_LINUX),
 (ARENA_SRC, "            *w |= 1 << (at % BITS);", "            *w |= 1 << ((at + 1) % BITS);", BUF_PLACE_LINUX),
 ("crates/store-io-engine/src/numa.rs", "        if let Some(node) = node {\n", "        if let Some(node) = node.filter(|_| false) {\n", NUMA_T),
 ("crates/store-io-engine/src/numa.rs", "            p = p.with_registrar(Arc::clone(r));", "            let _ = r;", NUMA_T),
 ("crates/store-io-engine/src/numa.rs", "            (NumaPolicy::DeviceNode, None) => (NodePlacement::NoNode, Some(NodePlacement::NoNode)),", "            (NumaPolicy::DeviceNode, None) => (NodePlacement::NoNode, None),", NUMA_T),
 ("crates/store-io-engine/src/numa.rs", "            (NumaPolicy::Off, _) => (NodePlacement::NotAsked, Some(NodePlacement::NotAsked)),", "            (NumaPolicy::Off, _) => (NodePlacement::NotAsked, None),", NUMA_T),
 ("crates/store-io-engine/src/numa.rs", "            None => Self::Unsupported,\n            Some(Ok(())) => Self::Placed { node },", "            None => Self::NoThread,\n            Some(Ok(())) => Self::Placed { node },", NUMA_T),
 ("crates/store-io-engine/src/numa.rs", "            Some(Err(e)) => Self::Failed { node, code: e.code },", "            Some(Err(_e)) => Self::Failed { node, code: 0 },", NUMA_T),
 ("crates/store-io-engine/src/open.rs", "            && !self.inner.read_only\n            && self.inner.policy.flush\n", "            && false\n", NUMA_T),
 ("crates/store-io-engine/src/open.rs", "            && !self.inner.read_only\n            && self.inner.policy.flush\n", "            && !self.inner.read_only\n", NUMA_T),
 ("crates/store-io-engine/src/open.rs", "            && !self.inner.read_only\n            && self.inner.policy.flush\n", "            && self.inner.policy.flush\n", NUMA_T),
 ("crates/store-io-engine/src/open.rs", "let boot_pool = make_pool(&evidence, &Layout::v1(16, 16), &opts, false)?;", "let boot_pool = make_pool(&evidence, &Layout::v1(16, 16), &StoreOptions {\n            numa: crate::NumaPolicy::Off,\n            registrar: None,\n            ..opts.clone()\n        }, false)?;", NUMA_T),
 ("crates/store-io-engine/src/open.rs", "let pool = make_pool(&evidence, &layout, &opts, true)?;", "let pool = make_pool(&evidence, &layout, &StoreOptions {\n            numa: crate::NumaPolicy::Off,\n            registrar: None,\n            ..opts.clone()\n        }, true)?;", NUMA_T),
 ("crates/store-io-engine/src/create.rs", "let pool = make_pool(&evidence, &layout, opts, true)?;", "let pool = make_pool(&evidence, &layout, &StoreOptions {\n            numa: crate::NumaPolicy::Off,\n            registrar: None,\n            ..opts.clone()\n        }, true)?;", NUMA_T),
 ("crates/store-io-engine/src/store.rs", "    BufPool::with_placement(&cfg, &opts.placement(ev)).map_err(|_| Error::NotWritten {", "    BufPool::with_placement(&cfg, &{\n        let _ = opts.placement(ev);\n        store_io_buf::Placement::default()\n    }).map_err(|_| Error::NotWritten {", NUMA_T),
 # 0.7: a copy's source never placed or registered; its target, and an
 # import's store, as their options ask.
 ("crates/store-io-engine/src/copy.rs", "from, opts.store.unplaced())?;", "from, {\n        let _ = opts.store.unplaced();\n        opts.store.clone()\n    })?;", NUMA_T),
 ("crates/store-io-engine/src/numa.rs", "        o.registrar = None;\n", "", NUMA_T),
 ("crates/store-io-engine/src/copy.rs", "let mut target_opts = opts.store.clone();", "let mut target_opts = opts.store.unplaced();", NUMA_T),
 ("crates/store-io-engine/src/restore.rs", "let mut target_opts = opts.clone();", "let mut target_opts = opts.unplaced();", NUMA_T),
 ("crates/store-io-engine/src/flusher.rs", "                        inner\n                            .report\n                            .numa\n                            .set_flush_thread(crate::NodePlacement::of_thread(node, r));", "                        inner\n                            .report\n                            .numa\n                            .set_flush_thread(crate::NodePlacement::of_thread(node, r.and(None)));", NUMA_T),
 ("crates/store-io-engine/src/report.rs", "        if self.numa.policy != crate::NumaPolicy::Off {", "        if self.numa.policy == crate::NumaPolicy::Off {", NUMA_T),
 ("crates/store-io-win/src/sys.rs", "    if ga.Mask == 0 {", "    if ga.Mask != 0 {", ["-p", "store-io-win", "--lib", "sys::tests::test_a_thread_is_restricted"]),
 ("crates/store-io-posix/src/node.rs", "        if lo > hi {", "        if false && lo > hi {", ["-p", "store-io-posix", "--lib", "node::"]),
 ("crates/store-io-posix/src/node.rs", "            s.parse::<usize>().ok().filter(|&n| n <= MAX_CPU)", "            s.parse::<usize>().ok().filter(|&n| n <= MAX_CPU + 1)", ["-p", "store-io-posix", "--lib", "node::"]),
 ("crates/store-io-posix/src/sys.rs", "            *w |= 1 << (cpu % BITS);", "            *w |= 1 << ((cpu + 1) % BITS);", ["-p", "store-io-posix", "--lib", "node::"]),
 # (No entry for `Flusher::start` waiting for the placement: without the
 # wait the report is set a moment later, which a test sees only by
 # timing. None for the arena's once-only `register` guard: every caller
 # registers once. None for the reclaim path's boot pool placement: the
 # same `make_pool` call as the open's, which has its entry.)
 # R5.15 audit: G19n, sporadic commits with no hold, published (the
 # harness, a workspace of its own): a published row fails only on
 # integrity. (No entry for the writer's depth or its count in flight:
 # they are measured only on G19's device, by CI's job.)
 ("harness/src/workloads/gates_g19.rs", "    if integrity {\n        Verdict::Reported", "    if !integrity {\n        Verdict::Reported", HARNESS_G19),
 # R5.15 audit row 19: a plain append's step before its reservation (a
 # test hook: without it the race test never parks the append) and the
 # frontier's refusal under a claim (row 19's own test).
 ("crates/store-io-engine/src/region.rs", "                crate::test_hook::step(crate::test_hook::Step::AppendReserve);\n", "", ['-p', 'store-io-engine', '--lib', 'combine::tests::test_an_append_parked']),
 (IO_SRC, "            crate::test_hook::step(crate::test_hook::Step::AppendReserve);\n", "", ['-p', 'store-io-engine', '--lib', 'combine::tests::test_an_append_parked']),
 ('crates/store-io-engine/src/frontier.rs', '            if start & CLAIM != 0 {', '            if start & CLAIM != 0 && false {', ['-p', 'store-io-engine', '--lib', 'combine::tests::test_an_append_parked']),
 # R5.15 audit row 29: a set barrier's store answered below its need gets
 # no receipt (that store poisoned, the others' receipts kept).
 (MULTI_SRC, '                if n < part.need {', '                if n < part.need && false {', ['-p', 'store-io-engine', '--lib', 'multi::tests::']),
 # R5.15 audit row 40: a StoreSink writes from a chunk only while the
 # stream has one more to lend (a wrapper keeping one back leaves it
 # lend - 2).
 ('crates/store-io-engine/src/store_sink.rs', '        if chunk.stream_lent() >= self.lend {', '        if chunk.stream_lent() > self.lend {', ['-p', 'store-io-engine', '--lib', 'store_sink::tests::test_a_wrapper_keeping']),
 # R5.15 audit row 43: a Windows call that fails on a delete-pending
 # file reports the name gone (an open of an existing file, DeleteFileW)
 # or ERROR_DELETE_PENDING (a create, a call on a handle such as a rename
 # over the name), told apart from a real refusal by the NTSTATUS the
 # call left; the test, the mapping and its use by each call.
 ('crates/store-io-win/src/sys.rs', '    code == ERROR_ACCESS_DENIED && status == STATUS_DELETE_PENDING', '    code == ERROR_ACCESS_DENIED || status == STATUS_DELETE_PENDING', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '    code == ERROR_ACCESS_DENIED && status == STATUS_DELETE_PENDING', '    code == ERROR_ACCESS_DENIED && status != 0', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '    } else if disposition == OPEN_EXISTING {', '    } else if disposition != OPEN_EXISTING {', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '    unsafe { (GetLastError(), RtlGetLastNtStatus()) }', '    unsafe { (GetLastError(), RtlGetLastNtStatus() & 0) }', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '\n    .map_err(|(code, status)| win32(open_error(code, status, disposition)))', '\n    .map_err(|(code, status)| win32(open_error(code, status, disposition + 1)))', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '        .map_err(|(code, status)| win32(open_error(code, status, disposition)))', '        .map_err(|(code, status)| win32(open_error(code, status, disposition + 1)))', WIN_LIB),
 # A directory's files through its handle, never its path (0.9.1)
 ('crates/store-io-win/src/dir.rs', '            |access, disposition, flags| self.open_at(name, access, disposition, flags),', '            |access, disposition, flags| sys::create_file(&self.child(name), access, sys::SHARE_ALL, disposition, flags),', ["-p", "store-io-win", "--test", "redirect"]),
 ('crates/store-io-win/src/dir.rs', '        let h = self.open_at(\n            name,\n            FILE_READ_ATTRIBUTES,', '        let h = sys::create_file(\n            &self.child(name),\n            FILE_READ_ATTRIBUTES,\n            sys::SHARE_ALL,', ["-p", "store-io-win", "--test", "redirect"]),
 ('crates/store-io-win/src/dir.rs', '        let h = self.open_at(\n            name,\n            DELETE | FILE_READ_ATTRIBUTES,', '        let h = sys::create_file(\n            &self.child(name),\n            DELETE | FILE_READ_ATTRIBUTES,\n            sys::SHARE_ALL,', ["-p", "store-io-win", "--test", "redirect"]),
 ('crates/store-io-win/src/dir.rs', '        self.told_turned(sys::names_at(&self.handle, pattern, |name| {', '        self.told_turned(sys::names_at(&open_dir_handle(&self.path)?, pattern, |name| {', ["-p", "store-io-win", "--test", "redirect"]),
 ('crates/store-io-win/src/dir.rs', '        match new_name(to).and_then(|to| sys::rename_at(file.handle(), how, &self.handle, to)) {', '        let turned = open_dir_handle(&self.path).ok()?;\n        match new_name(to).and_then(|to| sys::rename_at(file.handle(), how, &turned, to)) {', WIN_REDIRECT_T),
 ('crates/store-io-win/src/dir.rs', '        let rename = |how| sys::rename_at(file.handle(), how, &self.handle, to);', '        let turned = open_dir_handle(&self.path)?;\n        let rename = |how| sys::rename_at(file.handle(), how, &turned, to);', WIN_REDIRECT_T),
 ('crates/store-io-win/src/dir.rs', '        if replace {\n            flags |=', '        if replace || true {\n            flags |=', WIN_REDIRECT_T),
 ('crates/store-io-win/src/sys.rs', "        n if n.ends_with(['.', ' ']) || n.bytes()", '        n if n.bytes()', WIN_REDIRECT_T),
 ('crates/store-io-win/src/sys.rs', '        STATUS_OBJECT_NAME_COLLISION => ERROR_FILE_EXISTS,', '        STATUS_OBJECT_NAME_COLLISION => ERROR_FILE_EXISTS + 1,', WIN_NTFS_T),
 ('crates/store-io-win/src/sys.rs', '            STATUS_NO_MORE_FILES | STATUS_NO_SUCH_FILE => return Ok(()),', '            STATUS_NO_SUCH_FILE => return Err(listed(status)),\n            STATUS_NO_MORE_FILES => return Ok(()),', WIN_REDIRECT_T),
 ('crates/store-io-win/src/sys.rs', '    if delete_pending(code, status) {\n        ERROR_DELETE_PENDING', '    if delete_pending(code, status) && false {\n        ERROR_DELETE_PENDING', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '    } else if file_deleted(code, status) {', '    } else if file_deleted(code, status) && false {', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '    code == ERROR_ACCESS_DENIED && status == STATUS_FILE_DELETED', '    code != 0 && status == STATUS_FILE_DELETED', WIN_LIB),
 # The cold review of row 43 (M1, M3, L-b, L-c): every set_file_info
 # failure takes the handle mapping; a directory made at a name being
 # deleted is ERROR_DELETE_PENDING; a remove whose file another handle
 # deleted meanwhile is done; a replace (or a batch's rename) meeting a
 # busy name is NotWritten(NameBusy), cleaned up, unpoisoned, the batch
 # flushing the renames before it; and the simulator's rename fault.
 ('crates/store-io-win/src/sys.rs', '        Err(handle_failure())\n    }\n}', '        Err(last_error())\n    }\n}', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '    win32(handle_error(code, status))', '    win32(handle_error(code, status & 0))', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '        Err((code, status)) => Err(win32(open_error(code, status, CREATE_NEW))),', '        Err((code, status)) => Err(win32(open_error(code, status & 0, CREATE_NEW))),', WIN_LIB),
 ('crates/store-io-win/src/dir.rs', ' == sys::win32(ERROR_FILE_NOT_FOUND) => {\n            return Err(sys::win32(ERROR_PATH_NOT_FOUND));', ' == sys::win32(ERROR_FILE_NOT_FOUND) => {\n            return Err(e);', WIN_LIB),
 # No fault for `OBJ_DONT_REPARSE` and the removal in `nt_open_then_check`: NTFS
 # refuses an open through a turned folder by itself (Server 2022 and 2025), so
 # neither changes what a test there sees. None for `rename_into`'s look after
 # the rename either: no test turns the directory during the call. Nor for the
 # file ids of a directory that was there, which are not compared: every file
 # system the tests run on has ids.
 ('crates/store-io-win/src/sys.rs', '    if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {\n        Ok(())', '    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != u32::MAX {\n        Ok(())', WIN_LIB),
 ('crates/store-io-win/src/dir.rs', "    if n.ends_with(['.', ' ']) || name.is_device_name() {", "    if n.ends_with(['.', ' ']) {", WIN_LIB),
 ('crates/store-io-win/src/dir.rs', "    if n.ends_with(['.', ' ']) || name.is_device_name() {", "    if name.is_device_name() {", WIN_LIB),
 ('crates/store-io-win/src/dir.rs', '            let _allowed = new_name(name)?;', '            let _allowed = new_name(name);', WIN_LIB),
 ('crates/store-io-win/src/probe/volume.rs', '    own.filter(|&t| t > DRIVE_NO_ROOT_DIR)\n        .or_else(opened_by)', '    opened_by()\n        .or(own)', WIN_LIB),
 ('crates/store-io-win/src/probe/volume.rs', '    own.filter(|&t| t > DRIVE_NO_ROOT_DIR)', '    own.filter(|_| true)', WIN_LIB),
 ('crates/store-io-win/src/dir.rs', '    if let Err(e) = opens_again(path, made.then_some(&handle)) {', '    if let Some(Err(e)) = made.then(|| opens_again(path, Some(&handle))) {', WIN_LIB),
 ('crates/store-io-win/src/dir.rs', '    if let Err(e) = opens_again(path, made.then_some(&handle)) {', '    if let Some(Err(e)) = (!made).then(|| opens_again(path, None)) {', WIN_LIB),
 ('crates/store-io-win/src/dir.rs', '        Some(h) if sys::file_id(&found)? != sys::file_id(h)? => {', '        Some(h) if sys::file_id(&found).is_err() || sys::file_id(h).is_err() => {', WIN_LIB),
 ('crates/store-io-win/src/dir.rs', '            return Some(Err(e));\n        }', '            let _turned = e;\n        }', WIN_LIB),
 ('crates/store-io-win/src/dir.rs', '        return Ok((h, true));', '        return Ok((h, false));', WIN_LIB),
 ('crates/store-io-win/src/dir.rs', '    Ok((plain_directory(h)?, false))', '    Ok((h, false))', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '    if name.is_empty() || name.len() > 255 || name.iter().any(more_than_a_name) {', '    if name.is_empty() || name.len() > 255 && name.iter().any(more_than_a_name) {', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '#[repr(C, align(8))]\nstruct Aligned', '#[repr(C)]\nstruct Aligned', WIN_LIB),
 ('crates/store-io-win/src/dir.rs', '    if is_delete_pending(e) {\n        sys::win32(ERROR_ALREADY_EXISTS)', '    if is_delete_pending(e) && false {\n        sys::win32(ERROR_ALREADY_EXISTS)', WIN_LIB),
 ('crates/store-io-win/src/dir.rs', '            Err(e) if deleted_meanwhile(e) => Ok(()),', '            Err(e) if deleted_meanwhile(e) && false => Ok(()),', WIN_LIB),
 ('crates/store-io-core/src/errno.rs', '        OsErrorSource::Win32 => raw.code == 303,', '        OsErrorSource::Win32 => raw.code == 5,', ERRNO_T),
 ('crates/store-io-core/src/errno.rs', '        OsErrorSource::NtStatus => raw.code as u32 == 0xC000_0056,', '        OsErrorSource::NtStatus => raw.code as u32 == 0xC000_0022,', ERRNO_T),
 ('crates/store-io-engine/src/directory.rs', '    if store_io_core::errno::is_name_busy(raw) {\n        Some(', '    if store_io_core::errno::is_name_busy(raw) && false {\n        Some(', DIRB),
 ('crates/store-io-engine/src/directory.rs', '        let removed = p.unlink(&self.dir, from);', '        let removed = Ok(());', DIRB),
 ('crates/store-io-engine/src/directory.rs', '    } else if store_io_core::errno::is_access_denied(raw) {', '    } else if store_io_core::errno::is_access_denied(raw) && false {', DIRB),
 ('crates/store-io-engine/src/directory.rs', '            (Err(_), Some(cause)) if renamed > 0 => sync()', '            (Err(_), Some(cause)) if renamed > 0 && false => sync()', DIRB),
 ('crates/store-io-engine/src/directory.rs', 'partly_applied(renamed, cause)', 'partly_applied(renamed + 1, cause)', DIRB),
 # The second review (M2, L4): a reopen of a deleted file is gone (the
 # mapping; NTFS never fails ReOpenFile, so its call site has no entry),
 # and NotWritten(NameBusy) says targets, not media, untouched.
 # WinDir::unlink's early return when attribute_tag finds the file deleted
 # has no entry either: NTFS answers attribute_tag for a deleted file, so
 # no test reaches it (the mapping it reads is the next
 # entry's). Nor have the calls of by_name in create_file and delete_file:
 # only a race under load meets the status, seldom.
 ('crates/store-io-win/src/sys.rs', '    if file_deleted(code, status) {\n        ERROR_FILE_NOT_FOUND\n    } else {\n        open_error', '    if file_deleted(code, status) && false {\n        ERROR_FILE_NOT_FOUND\n    } else {\n        open_error', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '    for _ in 1..BY_NAME_TRIES {', '    for _ in 2..BY_NAME_TRIES {', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '            Err((code, status)) if file_deleted(code, status) => made = call(),', '            Err((code, status)) if delete_pending(code, status) => made = call(),', WIN_LIB),
 ('crates/store-io-win/src/sys.rs', '            Err((code, status)) if file_deleted(code, status) => made = call(),', '            Err((code, _)) if code == ERROR_ACCESS_DENIED => made = call(),', WIN_LIB),
 ('crates/store-io-core/src/error.rs', 'write!(f, "not written ({cause}){ctx}; targets untouched")', 'write!(f, "not written ({cause}){ctx}; media untouched")', ['-p', 'store-io-core', '--lib', 'error::']),
 # The third review (L3): a failed flush after a busy name is the flush's
 # error, not PartlyApplied.
 ('crates/store-io-engine/src/directory.rs', ' if renamed > 0 => sync()\n', ' if renamed > 0 => sync()\n                .or(Ok(()))\n', DIRB),
 ('crates/store-io-sim/src/world.rs', '            Some((at, raw)) if at == self.replace_renames => Err(raw),', '            Some((at, raw)) if at == self.replace_renames + 1 => Err(raw),', DIRB),
    # A disk not reached or not named, or an unknown layer: the identity never
    # complete; a btrfs member's list empty where a disk is not seen (0.6.8).
    ("crates/store-io-posix/src/probe/identity.rs", "    if add(&mut id) { id.devices } else { Vec::new() }", "    let _all = add(&mut id);\n    id.devices", LINUX_ID),
    ("crates/store-io-posix/src/probe/identity.rs", '    if walk.uncertain || walk.unseen || walk.hidden_members || walk.leaves.is_empty() {', '    if walk.unseen || walk.hidden_members || walk.leaves.is_empty() {', LINUX_ID),
    ("crates/store-io-posix/src/probe/identity.rs", '    if walk.uncertain || walk.unseen || walk.hidden_members || walk.leaves.is_empty() {', '    if walk.uncertain || walk.hidden_members || walk.leaves.is_empty() {', LINUX_ID),
    ("crates/store-io-posix/src/probe/identity.rs", '    if walk.uncertain || walk.unseen || walk.hidden_members || walk.leaves.is_empty() {', '    if walk.uncertain || walk.unseen || walk.leaves.is_empty() {', LINUX_ID),
    ("crates/store-io-posix/src/probe/identity.rs", '    let mut all = !(walk.unseen || walk.hidden_members);', '    let mut all = !walk.hidden_members;', LINUX_ID),
    ("crates/store-io-posix/src/probe/identity.rs", '    let mut all = !(walk.unseen || walk.hidden_members);', '    let mut all = !walk.unseen;', LINUX_ID),
    ("crates/store-io-posix/src/probe/identity.rs", '                id.complete = false;\n                all = false;', '                id.complete = false;', LINUX_ID),
    ("crates/store-io-posix/src/probe/identity.rs", '                id.complete = false;\n                all = false;', '                all = false;', LINUX_ID),
    ("crates/store-io-posix/src/probe/identity.rs", '            all &= backing_device(leaf)', '            all |= backing_device(leaf)', LINUX_ID),
 # D-211: an export's writes gathered on NTFS and ReFS while quiet.
 (FILE_SINK_SRC, '        self.gathers = matches!(ev.fs.kind, FsKind::Ntfs | FsKind::Refs);', '        self.gathers = matches!(ev.fs.kind, FsKind::Ntfs);', FILE_SINK_LIB),
 (FILE_SINK_SRC, '        self.gathers = matches!(ev.fs.kind, FsKind::Ntfs | FsKind::Refs);', '        self.gathers = matches!(ev.fs.kind, FsKind::Ntfs | FsKind::Refs | FsKind::Ext4);', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                    .max(self.base)\n                    .min(self.piece)', '                    .max(self.piece)\n                    .min(self.piece)', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                    .max(self.base)\n                    .min(self.piece)', '                    .max(self.base)', FILE_SINK_LIB),
 (FILE_SINK_SRC, '        if len > self.base {\n', '        if len > self.base && false {\n', FILE_SINK_LIB),
 (FILE_SINK_SRC, '            && self.next_len() == self.base\n', '', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                self.limit = self.next_len();', '                self.limit = self.base;', FILE_SINK_LIB),
 (FILE_SINK_SRC, '                self.stage_cut = span_cut(self.at, self.limit);', '                self.stage_cut = span_cut(self.at, self.base);', FILE_SINK_LIB),
 (FILE_SINK_SRC, '        // What is staged first (whole blocks: no padding written).\n        self.drain_stage(false)?;', '        // What is staged first (whole blocks: no padding written).', FILE_SINK_LIB),
 # An erased header copy is reported, a never written one is not.
 ('crates/store-io-engine/src/open2.rs', '                let listed = doubt.newer || (doubt.damaged && told) || doubt.erased;', '                let listed = doubt.newer || (doubt.damaged && told) || (doubt.erased && false);', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/open2.rs', '                let listed = doubt.newer || (doubt.damaged && told) || doubt.erased;', '                let listed = doubt.newer || (doubt.damaged && told) || (doubt.erased && report.clean_close);', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/slots.rs', '&& !(other == 1 && info.generation == 1);', '&& !(other == 1 && info.generation == 1 && false);', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/slots.rs', '&& !(other == 1 && info.generation == 1);', '&& other != 1;', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/slots.rs', '&& !(other == 1 && info.generation == 1);', '&& info.generation == 1;', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/slots.rs', '        let erased = status == SlotStatus::Blank', '        let erased = (status == SlotStatus::Blank || true)', SLOT_DAMAGE_T),
    # 0.7: the options that replaced arguments and handle builders.
    (DIR_SRC, "            create: false,\n", "            create: true,\n", OPTIONS_T),
    (DIR_SRC, "platform.open_dir(path, opts.create)", "platform.open_dir(path, true)", DIR_ENGINE_T),
    (DIR_SRC, "            max_object: opts.max_object,", "            max_object: DirectoryOptions::DEFAULT_MAX_OBJECT,", DIR_ENGINE_T),
    (DIR_SRC, "            trust: opts.trust.clone(),", "            trust: Trust::default(),", DIR_ENGINE_T),
    ("crates/store-io-core/src/class.rs", "            Self::Unverified => 1,", "            Self::Unverified => 2,", CORE_LIB7),
    ("crates/store-io-core/src/class.rs", "        self.rank() >= floor.rank()", "        self.rank() > floor.rank()", CORE_LIB7),
    # Certificates: store-io's own list, the exact drive, good health.
    ("crates/store-io-core/src/certificate.rs", '        && d.firmware.as_deref() == Some(c.firmware)\n', '', CORE_LIB7),
    ("crates/store-io-core/src/certificate.rs", '        && d.capacity == Some(c.capacity)\n', '', CORE_LIB7),
    ("crates/store-io-core/src/certificate.rs", '        && d.logical_block == c.logical_block\n', '', CORE_LIB7),
    ("crates/store-io-core/src/certificate.rs", '        && c.on.contains(&(ev.platform, ev.fs.kind))\n', '', CORE_LIB7),
    ("crates/store-io-core/src/certificate.rs", '!ev.missing.contains(Missing::Stack)', 'true', CORE_LIB7),
    ("crates/store-io-posix/src/probe/block.rs", '.checked_mul(512)', '.checked_mul(1)', ["-p", "store-io-posix", "--lib", "probe::block"]),
    ("crates/store-io-core/src/certificate.rs", '    d.bus == Bus::Nvme\n', '    true\n', CORE_LIB7),
    ("crates/store-io-core/src/certificate.rs", '        && one_drive\n        && plain\n', '        && (one_drive || plain)\n', CORE_LIB7),
    ("crates/store-io-core/src/certificate.rs", 'd.identity.complete && d.identity.devices.len() == 1;', 'd.identity.devices.len() == 1;', CORE_LIB7),
    ("crates/store-io-core/src/certificate.rs", 'd.identity.complete && d.identity.devices.len() == 1;', 'd.identity.complete;', CORE_LIB7),
    ("crates/store-io-core/src/certificate.rs", '        found = Match::Differs;\n', '        found = Match::Unlisted;\n', CORE_LIB7),
    ("crates/store-io-core/src/decide.rs", 'power_certificate.filter(|_| d.backup_failed == Tri::No)', 'power_certificate.filter(|_| d.backup_failed != Tri::Yes)', DECIDE),
    ("crates/store-io-core/src/decide.rs", 'certificate.filter(|c| c.class == DurabilityClass::PowerSafe);', 'certificate;', DECIDE),
    ("crates/store-io-core/src/decide.rs", '            reasons.insert(Reason::CertificateDiffers);\n', '', DECIDE),
    ("crates/store-io-core/src/decide.rs", '                if c.class == DurabilityClass::FlushRequired\n                    && !ps_blocked_other\n', '                if c.class == DurabilityClass::FlushRequired\n', DECIDE),
    ("crates/store-io-core/src/decide.rs", '                    && d.backup_failed != Tri::Yes =>\n', '                    && true =>\n', DECIDE),
    ("crates/store-io-core/src/decide.rs", '            power_certificate.is_some() && !ps_blocked_other && d.backup_failed == Tri::Unknown;', '            !ps_blocked_other && d.backup_failed == Tri::Unknown;', DECIDE),
    ("crates/store-io-core/src/class.rs", "        matches!(self, Self::Evidence | Self::Certified(_))", "        matches!(self, Self::Evidence | Self::Certified(_) | Self::Attested(_))", CORE_LIB7),
    ("crates/store-io-core/src/decide.rs", "        matches!(self, Self::Allowed | Self::Overridden)", "        !matches!(self, Self::RefusedUnsafe)", CORE_LIB7),
    ("crates/store-io-engine/src/store.rs", "        o if o.proceeds() => Ok(()),", "        o if !o.proceeds() => Ok(()),", DIR_ENGINE_T),
    ("crates/store-io-core/src/observe.rs", "        &self.buckets\n", "        &self.buckets[1..]\n", OBSERVE),
 # 0.8: verify_copy: the two stores and the names held, the mark of a name
 # never proved, each doubt, limit, attribute and byte, the bounded list,
 # the sync last; and the mark's life in a copy, an import and a swap.
 (CHECK_SRC, '    if src_id == dst_id {', '    if false && src_id == dst_id {', CHECKT),
 (CHECK_SRC, '    let _copy_lock = lock_file(p, dir, &name(COPY_LOCK)?)?;', '    let _copy_lock = (name(COPY_LOCK)?, lock_file::<P>);', CHECKT),
 (CHECK_SRC, '    if identity_at(p, dir, &name(COPY_UNPROVED)?)?.is_some() {', '    if false && identity_at(p, dir, &name(COPY_UNPROVED)?)?.is_some() {', CHECKT),
 (CHECK_SRC, '    check.whole(CopySide::Copy, &dst);\n', '    let _ = CopySide::Copy;\n', CHECKT),
 (CHECK_SRC, '    check.whole(CopySide::Source, &src);\n', '    let _ = CopySide::Source;\n', CHECKT),
 (CHECK_SRC, '        if identity_at(p, &s.inner.dir, &container)? != Some(id) {', '        if false && identity_at(p, &s.inner.dir, &container)? != Some(id) {', CHECKT),
 (CHECK_SRC, '            if store_io_core::errno::is_unsupported(raw) {', '            if false && store_io_core::errno::is_unsupported(raw) {', CHECKT),
 (CHECK_SRC, '        self.problems.is_empty() && self.more_problems == 0', '        self.problems.is_empty() || self.more_problems > 0', CHECKT),
 (CHECK_SRC, '        if self.problems.len() < MAX_PROBLEMS {', '        if self.problems.len() <= MAX_PROBLEMS {', CHECKT),
 (CHECK_SRC, '            self.more_problems += 1;', '            self.more_problems = 1;', CHECKT),
 (CHECK_SRC, '            Ok(s) if s.copy_volume == now.volume => {', '            Ok(s) if s.copy_volume == now.volume || true => {', CHECKT),
 (CHECK_SRC, '                if !s.losses.is_empty() {', '                if false && !s.losses.is_empty() {', CHECKT),
 (CHECK_SRC, '                now != closed_view(&s, &now)', '                false && now != closed_view(&s, &now)', CHECKT),
 (CHECK_SRC, '                self.limits.push(CheckLimit::NoStamp);\n                now.owner_generation > 1', '                self.limits.push(CheckLimit::NoStamp);\n                now.owner_generation > 2', CHECKT),
 (CHECK_SRC, '                self.limits.push(CheckLimit::NoStamp);\n                now.owner_generation > 1', '                self.limits.push(CheckLimit::NoStamp);\n                now.owner_generation > 0', CHECKT),
 (CHECK_SRC, '            self.limits.push(CheckLimit::Format1 { side });', '            let _ = CheckLimit::Format1 { side };', CHECKT),
 (CHECK_SRC, '            (CopyDoubt::NotClosed, !m.clean_close && !format_1),', '            (CopyDoubt::NotClosed, !m.clean_close),', CHECKT),
 (CHECK_SRC, '            (CopyDoubt::NotClosed, !m.clean_close && !format_1),', '            (CopyDoubt::NotClosed, false && !format_1),', CHECKT),
 (CHECK_SRC, '            (CopyDoubt::Frozen, s.frozen()),', '            (CopyDoubt::Frozen, false && s.frozen()),', CHECKT),
 (CHECK_SRC, '                !s.unavailable_regions().is_empty(),', '                false && !s.unavailable_regions().is_empty(),', CHECKT),
 (CHECK_SRC, '(CopyDoubt::UnreadableEntries, !m.invalid_entries.is_empty())', '(CopyDoubt::UnreadableEntries, false && !m.invalid_entries.is_empty())', CHECKT),
 (CHECK_SRC, '                !m.lost_header_writes.is_empty(),', '                false && !m.lost_header_writes.is_empty(),', CHECKT),
 (CHECK_SRC, '(CopyDoubt::Superseded, superseded)', '(CopyDoubt::Superseded, false && superseded)', CHECKT),
 (CHECK_SRC, '(CopyDoubt::ShadowRollbacks, !m.shadow_rollbacks.is_empty())', '(CopyDoubt::ShadowRollbacks, false && !m.shadow_rollbacks.is_empty())', CHECKT),
 (CHECK_SRC, '            Ok(Tri::Yes) => self.limits.push(CheckLimit::SharedBlocks),', '            Ok(Tri::Yes) => {}', CHECKT),
 (CHECK_SRC, '            Ok(Tri::Unknown) | Err(_) => self.limits.push(CheckLimit::SharingUnknown),', '            Ok(Tri::Unknown) | Err(_) => {}', CHECKT),
 (CHECK_SRC, '        if x.r.kind != y.r.kind {', '        if false && x.r.kind != y.r.kind {', CHECKT),
 (CHECK_SRC, '(CopyAttribute::Generation, x.generation != y.generation)', '(CopyAttribute::Generation, false && x.generation != y.generation)', CHECKT),
 (CHECK_SRC, '        let same_size = x.r.map.len() == y.r.map.len() && geometry(x) == geometry(y);', '        let same_size = x.r.map.len() == y.r.map.len() || geometry(x) == geometry(y);', CHECKT),
 (CHECK_SRC, '(CopyAttribute::Size, !same_size)', '(CopyAttribute::Size, false && !same_size)', CHECKT),
 (CHECK_SRC, '(CopyAttribute::Tag, x.tag != y.tag)', '(CopyAttribute::Tag, false && x.tag != y.tag)', CHECKT),
 (CHECK_SRC, '(CopyAttribute::Cap, cap(x) != cap(y))', '(CopyAttribute::Cap, false && cap(x) != cap(y))', CHECKT),
 (CHECK_SRC, '(CopyAttribute::Fill, differ(|h| (h.fill as u8, h.fill_key)))', '(CopyAttribute::Fill, false && differ(|h| (h.fill as u8, h.fill_key)))', CHECKT),
 (CHECK_SRC, '                if h.map(|h| &h.object) != k.map(|k| &k.object) {', '                if false && h.map(|h| &h.object) != k.map(|k| &k.object) {', CHECKT),
 (CHECK_SRC, 'h.is_some() && k.is_some() && root(h) == root(k) => Then::Stream,', 'h.is_some() && k.is_some() && root(h) == root(h) => Then::Stream,', CHECKT),
 (CHECK_SRC, '            RegionKind::Shadow => Then::Walk,', '            RegionKind::Shadow => {\n                let _ = Then::Walk;\n                Then::Nothing\n            }', CHECKT),
 (CHECK_SRC, 'x.bytes[..n] != y.bytes[..n] {', 'x.bytes[..n - 1] != y.bytes[..n - 1] {', CHECKT),
 (CHECK_SRC, '            if differs != Some(x.region) && x.bytes', '            if differs.is_none() && x.bytes', CHECKT),
 (CHECK_SRC, '            if differs != Some(x.region) && x.bytes', '            if (differs != Some(x.region) || true) && x.bytes', CHECKT),
 (CHECK_SRC, '                if pair[0].r.kind == RegionKind::Shadow {', '                if false && pair[0].r.kind == RegionKind::Shadow {', CHECKT),
 (CHECK_SRC, '                        at: x.at + same.count() as u64,', '                        at: x.at + (same.count() as u64 & !1),', CHECKT),
 (CHECK_SRC, '            self.bytes += n as u64;', '            self.bytes += 2 * n as u64;', CHECKT),
 (CHECK_SRC, '        if x.root() != y.root() || x.log_position() != y.log_position() {', '        if x.log_position() != y.log_position() {', CHECKT),
 (CHECK_SRC, '        if x.root() != y.root() || x.log_position() != y.log_position() {', '        if x.root() != y.root() {', CHECKT),
 (CHECK_SRC, ' || p != q {\n                self.found(differs(Some(page)));', ' {\n                self.found(differs(Some(page)));', CHECKT),
 (CHECK_SRC, '                }) => Ok(false),\n                Err(e) => Err(e),', '                }) => Ok(true),\n                Err(e) => Err(e),', CHECKT),
 (CHECK_SRC, '        let header = if rolled_back {', '        let header = if false && rolled_back {', CHECKT),
 (CHECK_SRC, '            at: c.offset() + self.used as u64,', '            at: c.offset(),', CHECKT),
 (TARGET_SRC, '                let mark = platform.unlink(&self.dir, &mark).is_ok();', '                let mark = false && platform.unlink(&self.dir, &mark).is_ok();', COPYT),
 (SWAP_SRC, '    let _none = p.unlink(cdir, &mark);\n', '', CHECKT),
 (SWAP_SRC, '    let _none = p.unlink(sdir, &mark);\n', '', CHECKT),
 (CHECK_SRC, '    if check.is_complete() {\n        // The mark', '    if false && check.is_complete() {\n        // The mark', CHECKT),
 (CHECK_SRC, '    if check.is_complete() {\n        // The mark', '    if check.is_complete() || true {\n        // The mark', CHECKT),
 (CHECK_SRC, '        mark_unproved(p, dir)?;\n        if let Err(raw)', '        let _ = mark_unproved::<P>;\n        if let Err(raw)', CHECKT),
 (CHECK_SRC, '                unmark_proved(p, dir)?;\n                return Err(Error::unsupported', '                return Err(Error::unsupported', CHECKT),
 (CHECK_SRC, '        unmark_proved(p, dir)?;\n    }\n', '    }\n', CHECKT),
 (CHECK_SRC, '    if src.volume() == dst.volume() {', '    if false && src.volume() == dst.volume() {', CHECKT),
 (CHECK_SRC, '            if sum.as_ref().is_some_and(|s| s.named != s.read) {', '            if sum.as_ref().is_some_and(|s| s.named != s.read && false) {', CHECKT),
 (CHECK_SRC, '            let _pages = self.shadow(copy, source, pairs.get(i).ok_or_else(corrupt)?)?;', '            let _pages = pairs.get(i).ok_or_else(corrupt)?;', CHECKT),
 (TARGET_SRC, '    match platform.unlink(dir, &mark) {\n        Ok(()) => {}\n        Err(raw) if is_not_found(raw) => {}\n        Err(raw) => return Err(io(Op::Unlink, raw)),\n    }\n    platform\n', '    platform\n', CHECKT),
 (TARGET_SRC, '        mark_unproved(platform, &self.dir)?;\n        platform\n            .sync_dir(&self.dir)\n            .map_err(|raw| io(Op::SyncDir, raw))?;\n', '        mark_unproved(platform, &self.dir)?;\n', CHECKT),
 (TARGET_SRC, '        mark_unproved(platform, &self.dir)?;\n        platform\n', '        platform\n', CHECKT),
 (TARGET_SRC, '    if platform.unlink(dir, &name(COPY_UNPROVED)?).is_ok() {', '    if false && platform.unlink(dir, &name(COPY_UNPROVED)?).is_ok() {', CHECKT),
 (TARGET_SRC, '        let _synced = platform.sync_dir(dir);\n    }\n    Ok(())', '    }\n    Ok(())', CHECKT),
 (SHADOW_REGION, '                    .filter(Entry::written)\n                    .for_each(&mut f);', '                    .filter(Entry::written)\n                    .skip(1)\n                    .for_each(&mut f);', CHECKT),
 (CHECK_SRC, '        s.copy_volume == *src.volume().as_bytes() && s', '        false && s.copy_volume == *src.volume().as_bytes() && s', CHECKT),
 (CHECK_SRC, '    if identity_at(p, &src.inner.dir, &name(COPY_UNPROVED)?)?.is_some() {', '    if false && identity_at(p, &src.inner.dir, &name(COPY_UNPROVED)?)?.is_some() {', CHECKT),
 (CHECK_SRC, '                let before = if at % self.page == 0 { 0 } else { self.crc };', '                let before = if at % self.page == 0 { 0 } else { 0 & self.crc };', CHECK_LIB),
 (CHECK_SRC, 'Self::part(physical as u32, self.crc)', 'Self::part(physical as u32, !self.crc)', CHECKT),
 ('crates/store-io-core/src/errno.rs', '            OsErrorSource::Win32 => raw.code == 32,', '            OsErrorSource::Win32 => raw.code == 5,', ERRNO_T),
 ('crates/store-io-core/src/errno.rs', '            OsErrorSource::NtStatus => raw.code as u32 == 0xC000_0043,', '            OsErrorSource::NtStatus => raw.code as u32 == 0xC000_0022,', ERRNO_T),
 # A queue's handles belong to the file, and a held name is busy.
 ('crates/store-io-win/src/queue.rs', '                    e.held = None;\n', '', ["-p", "store-io-win", "--test", "ntfs"]),
 ('crates/store-io-win/src/queue.rs', '                    e.held = Some(own);\n', '                    e.held = Some(own).filter(|_| false);\n', ["-p", "store-io-win", "--test", "ntfs"]),
 ('crates/store-io-win/src/queue.rs', '            file.forget(&self.own);', '            file.forget(&Weak::new());', WIN_LIB),
 ('crates/store-io-win/src/queue.rs', '            .or_else(|| self.own.upgrade())', '            .or_else(|| self.own.upgrade().filter(|_| false))', ["-p", "store-io-win", "--test", "ntfs"]),
 ('crates/store-io-win/src/queue.rs', '        self.held.is_none() && self.own.strong_count() == 0', '        self.held.is_none() && false', ["-p", "store-io-win", "--test", "ntfs"]),
 ('crates/store-io-win/src/file.rs', '                .position(|q| core::ptr::eq(Arc::as_ptr(q), queue.as_ptr()));', '                .position(|q| !core::ptr::eq(Arc::as_ptr(q), queue.as_ptr()));', WIN_LIB),
 ('crates/store-io-engine/src/directory.rs', '                return Err(match unchanged(&self.platform, &self.dir, raw) {\n                    Some(cause) => not_written(', '                return Err(match unchanged(&self.platform, &self.dir, raw).filter(|_| false) {\n                    Some(cause) => not_written(', ["-p", "store-io", "--features", "engine", "--test", "native", "test_a_file_held_without"]),
 ('crates/store-io-engine/src/swap.rs', '            Err(unchanged(p, sdir, raw).map_or_else(', '            Err(unchanged(p, sdir, raw).filter(|_| false).map_or_else(', ["-p", "store-io", "--features", "engine", "--test", "swap", "test_a_file_held_without"]),
 ('crates/store-io-engine/src/file_source.rs', '            InfoError::Version => Error::unsupported(Capability::FormatVersion),', '            InfoError::Version if false => Error::unsupported(Capability::FormatVersion),', ["-p", "store-io-engine", "--test", "import"]),
 ('crates/store-io-engine/src/swap.rs', '        } if is_name_busy(raw) => refused(NotWrittenCause::NameBusy),', '        } if is_name_busy(raw) && false => refused(NotWrittenCause::NameBusy),', ["-p", "store-io", "--features", "engine", "--test", "swap", "test_a_file_held_without"]),
 ('crates/store-io-engine/src/swap.rs', 'locked_container(p, cdir, container, FileMode::ReadWrite, false).map_err(held)?;', 'locked_container(p, cdir, container, FileMode::ReadWrite, false)?;', ["-p", "store-io", "--features", "engine", "--test", "swap", "test_a_file_held_without"]),
 (SWAP_SRC, 'locked_container(p, &sdir, &container, FileMode::ReadOnly, true).map_err(held)?;', 'locked_container(p, &sdir, &container, FileMode::ReadOnly, true)?;', ["-p", "store-io", "--features", "engine", "--test", "swap", "test_a_file_held_without"]),
 ('crates/store-io-core/src/errno.rs', '0xC000_0022 | 0xC000_0121),', '0xC000_0022),', ERRNO_T),
 ('crates/store-io-engine/src/directory.rs', '                        stopped = Some(*cause);', '                        stopped = Some(*cause).map(|_| NotWrittenCause::NameBusy);', ["-p", "store-io-engine", "--test", "directory_batch"]),
 ('crates/store-io-engine/src/swap.rs', 'Err(unchanged(p, sdir, raw).map_or_else(', 'Err(unchanged(p, sdir, raw).filter(|c| *c == NotWrittenCause::NameBusy).map_or_else(', ["-p", "store-io", "--features", "engine", "--test", "swap", "test_a_read_only"]),
 ('crates/store-io-engine/src/directory.rs', '    p.refused_unchanged(dir, raw).then_some(cause)', '    let _ = p.refused_unchanged(dir, raw);\n    Some(cause)', ["-p", "store-io-engine", "--test", "directory_batch"]),
 ('crates/store-io-engine/src/directory.rs', '    p.refused_unchanged(dir, raw).then_some(cause)', '    (p.refused_unchanged(dir, raw) || store_io_core::errno::is_access_denied(raw)).then_some(cause)', ["-p", "store-io-engine", "--test", "directory_batch"]),
 ('crates/store-io-engine/src/directory.rs', '                    None => self.poison(Op::Unlink, Some(raw)),', '                    None if store_io_core::errno::is_name_busy(raw) => not_written(NotWrittenCause::NameBusy, ErrorContext::default()),\n                    None => self.poison(Op::Unlink, Some(raw)),', ["-p", "store-io-engine", "--test", "directory_batch"]),
 ('crates/store-io-engine/src/swap.rs', '.map_or_else(|| unknown(Op::Rename, raw), refused)', '.or(is_name_busy(raw).then_some(NotWrittenCause::NameBusy)).map_or_else(|| unknown(Op::Rename, raw), refused)', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-win/src/platform.rs', '            && crate::probe::checks_names_first(dir)', '            && !crate::probe::checks_names_first(dir)', ["-p", "store-io", "--features", "engine", "--test", "native", "test_a_file_held_without"]),
 ('crates/store-io-win/src/platform.rs', '|| store_io_core::errno::is_access_denied(raw))', '|| store_io_core::errno::is_access_denied(raw) && false)', ["-p", "store-io", "--features", "engine", "--test", "native", "test_a_read_only"]),
 ('crates/store-io-win/src/probe/volume.rs', '    matches!(kind, FsKind::Ntfs | FsKind::Refs) && own', '    (matches!(kind, FsKind::Ntfs | FsKind::Refs) || true) && own', WIN_LIB),
 ('crates/store-io-win/src/probe/volume.rs', 'FsKind::Refs) && own && is_local(drive)', 'FsKind::Refs) && (own || true) && is_local(drive)', ["-p", "store-io-win", "--lib"]),
 ('crates/store-io-win/src/probe/volume.rs', ' && own && is_local(drive)', ' && own && !matches!(drive, Some(DRIVE_REMOTE))', ["-p", "store-io-win", "--lib"]),
 ('crates/store-io-win/src/probe/volume.rs', '    matches!(drive, Some(DRIVE_FIXED | DRIVE_REMOVABLE))', '    !matches!(drive, Some(DRIVE_REMOTE))', WIN_LIB),
 ('crates/store-io-engine/src/directory.rs', 'is_unsupported(raw).then_some(NotWrittenCause::NotOffered);', 'is_unsupported(raw).then_some(NotWrittenCause::NameBusy);', DIRB),
 ('crates/store-io-engine/src/directory.rs', '    let cause = refusal(raw).or_else(not_offered)?;', '    let _ = not_offered;\n    let cause = refusal(raw)?;', DIRB),
 ('crates/store-io-engine/src/report.rs', 'of("log2_table_slot", slot, table.0, table.1).filter(|_| made)', 'of("log2_table_slot", slot, table.0, table.1).filter(|_| made || true)', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/report.rs', '        (used != given).then_some(AdjustedOption {', '        (used == given).then_some(AdjustedOption {', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/report.rs', '        let used = u64::clamp(given, least, most);', '        let used = u64::max(given, least);', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/report.rs', '        let used = u64::clamp(given, least, most);', '        let used = u64::min(given, most);', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/report.rs', '        for a in &self.adjusted {', '        for a in self.adjusted.iter().take(0) {', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/open.rs', '                    adjusted: crate::report::adjusted(&opts, false),\n                    // Before `evidence`', '                    adjusted: crate::report::adjusted(&opts, true),\n                    // Before `evidence`', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/submitter/mod.rs', '        self.core.table.depth() as u32', '        self.core.table.depth() as u32 + 1', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/slot_handle.rs', '        self.state.id\n    }\n\n    /// Largest payload', '        RegionId::from_raw(self.state.id.get() + 1)\n    }\n\n    /// Largest payload', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/import.rs', '        target.abandon(platform);', '        let _ = &target;', ["-p", "store-io-engine", "--test", "no_room_sweep"]),
 ('crates/store-io-engine/src/store_sink.rs', '            target.abandon(&self.platform);', '            let _ = target;', ["-p", "store-io-engine", "--test", "no_room_sweep"]),
 ('crates/store-io-engine/src/store_sink.rs', '        let short = matches!(e, Error::NoSpace { .. });', '        let short = matches!(e, Error::Locked);', ["-p", "store-io-engine", "--test", "no_room_sweep"]),
 ('crates/store-io-core/src/json.rs', '        if self.told || value == Json::Null {', '        if !self.told || value == Json::Null {', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', '        if !self.withheld.contains(&key) {', '        if self.withheld.len() < 99 {', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', '        if yes || looked {', '        if yes || !looked {', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', '        if n == 0 { Self::Null }', '        if n == 1 { Self::Null }', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', '            \'"\' => out.push_str("\\\\\\""),', '            \'"\' => out.push(\'"\'),', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', "            c if c < ' ' =>", "            c if c < '\\n' =>", ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', '            if stack.is_empty() && !looked(Missing::Stack) {', '            if stack.is_empty() && looked(Missing::Stack) {', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', '            if awupf.is_none() && !looked(Missing::AtomicFields) {', '            if awupf.is_none() && looked(Missing::AtomicFields) {', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-engine/src/json.rs', '(*owner_generation != 0).then_some', '(*owner_generation != 1).then_some', ["-p", "store-io-engine", "--test", "report_json"]),
 ('crates/store-io-engine/src/json.rs', '                    if *format == store_io_format::slot::FORMAT_2 {', '                    if *format != 0 {', ["-p", "store-io-engine", "--test", "format1"]),
 ('crates/store-io-engine/src/json.rs', 'private.of("store.unavailable.name", Json::str(name))', 'Private::new(private.of("name", Json::Null) == Json::Null).of("", Json::str(name))', ["-p", "store-io-engine", "--lib", "json::"]),
 ('crates/store-io-engine/src/json.rs', '            private.of("store.metadata.shadow_rollbacks.name", Json::str(name)),', '            Private::new(private.of("name", Json::Null) == Json::Null).of("", Json::str(name)),', ["-p", "store-io-engine", "--lib", "json::"]),
 ('src/bin/store-io.rs', 'probe(dir, Some(false))', 'probe(dir, Some(true))', ["-p", "store-io", "--features", "cli", "--test", "cli", "json"]),
 ('src/bin/store-io.rs', 'info(store, Some(false))', 'info(store, Some(true))', ["-p", "store-io", "--features", "cli", "--test", "cli", "json"]),
 ('crates/store-io-core/src/json.rs', '("logical_block", Json::known(*logical_block)),\n        ("physical_block", Json::known(*physical_block))', '("logical_block", Json::known(*physical_block)),\n        ("physical_block", Json::known(*logical_block))', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', '("cache_present", tri(*cache_present)),\n        ("cache_enabled", tri(*cache_enabled))', '("cache_present", tri(*cache_enabled)),\n        ("cache_enabled", tri(*cache_present))', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-engine/src/json.rs', '("arena", placement(numa.arena))', '("arena", placement(numa.flush_thread()))', ["-p", "store-io-engine", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', 'says("device.model", model)', 'Json::opt(model.as_ref(), Json::str)', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', 'says("device.firmware", firmware)', 'Json::opt(firmware.as_ref(), Json::str)', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', 'devices.iter().chain(members)', 'devices.iter().chain(&members[..0])', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', 'n.len() >= 4 && text', 'n.len() >= 5 && text', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', 'n.len() >= 4 && text', 'n.len() >= 3 && text', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-core/src/json.rs', 'map_or("", |(_, rest)| rest)', 'map_or("", |_| "")', ["-p", "store-io-core", "--lib", "json::"]),
 ('crates/store-io-engine/src/v2.rs', 'Standing::Lost | Standing::Refused => report.lost_pages.push(i as u32),', 'Standing::Lost | Standing::Refused if report.lost_pages.len() == 256 => {}\n            Standing::Lost | Standing::Refused => report.lost_pages.push(i as u32),', ["-p", "store-io-engine", "--test", "format2_open"]),
 ('crates/store-io-engine/src/store.rs', 'RefusedOption::new("commit_quiet", quiet as u64, (1_000_000', 'RefusedOption::new("commit_quiet", quiet as u64, (1_000_001', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/store.rs', 'if given < allowed.0 || given > allowed.1 {', 'if given < allowed.0 {', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/store.rs', 'if given < allowed.0 || given > allowed.1 {', 'if given > allowed.1 {', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/stream.rs', 'let given = if d.is_some() { "depth" } else { "lend" };', 'let given = if d.is_none() { "depth" } else { "lend" };', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/options.rs', 'let o = RefusedOption::new("page_size", size, sizes);', 'let o = RefusedOption::new("page_size", block, sizes);', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/options.rs', 'inside("max_size", cap, (self.size, u64::MAX))', 'inside("max_size", cap, (self.size + 1, u64::MAX))', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/stream.rs', 'cap.saturating_sub(1) / 2\n                };', 'cap / 2\n                };', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/stream.rs', '                    cap.saturating_sub(2)', '                    cap.saturating_sub(1)', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-engine/src/stream.rs', 'inside("lend", lend as u64, (1, most))?;', 'inside("lend", lend as u64, (1, most.max(u64::MAX)))?;', ["-p", "store-io-engine", "--test", "handles_and_options"]),
 ('crates/store-io-core/src/error.rs', '(_, Some(wrong)) => write!(f, "not written ({wrong})', '(_, Some(_)) => write!(f, "not written ({cause})', ["-p", "store-io-core", "--lib"]),
 ('crates/store-io-core/src/error.rs', 'if most == u64::MAX {', 'if most != u64::MAX {', ["-p", "store-io-core", "--lib"]),
 ('crates/store-io-core/src/error.rs', '(Some(option), _) => write!(f, "not written ({option}){ctx}; media untouched"),', '(Some(_), _) => write!(f, "not written ({cause}){ctx}; media untouched"),', ["-p", "store-io-core", "--lib"]),
    # A port's limit on running threads: a caller that computes after its I/O holds up the next one.
    ("crates/store-io-win/src/sys.rs", "ptr::null_mut(), 0, i32::MAX as u32)", "ptr::null_mut(), 0, 1)", WIN_PORT_T),
]

# What the calls of 0.9 say (docs/API.md): a position not known is not 0, a
# slot says when it may be older, a header that does not decode is an error.
RESUME_T = ['-p', 'store-io-engine', '--test', 'resume']
SLOT_LIB_T = ['-p', 'store-io-engine', '--lib', 'slot_handle::']
STEPS_T = ['-p', 'store-io-engine', '--test', 'steps']
STORE_SRC9 = 'crates/store-io-engine/src/store.rs'
M += [
 ('crates/store-io-engine/src/region.rs', '        self.state.frontier.as_ref().filter(|_| known)', '        self.state.frontier.as_ref().filter(|_| known || true)', RESUME_T),
 ('crates/store-io-engine/src/slots.rs', '        self.damaged || self.erased', '        self.damaged', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/slots.rs', '        self.damaged || self.erased', '        self.erased', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/slots.rs', '        let predecessor = info.generation > 1\n            && self', '        let predecessor = info.generation > 0\n            && self', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/copy.rs', 'let maybe_older = r.footing.in_doubt();', 'let maybe_older = r.kind == RegionKind::Slot && r.footing.in_doubt();', ['-p', 'store-io-engine', '--test', 'format2_recycle']),
 (STORE_SRC9, '        Error::Poisoned { first } => Some(first),', '        Error::Poisoned { .. } => first,', SLOT_LIB_T),
 (STORE_SRC9, '            Self::Unknown(e) => in_doubt(e, None),', '            Self::Unknown(e) => e,', SLOT_LIB_T),
 ('crates/store-io-engine/src/lifecycle.rs', 'Err(crate::store::in_doubt(e, first)),', '{ let _ = first; Err(e) }', STEPS_T),
 ('crates/store-io-engine/src/lifecycle2.rs', '                    first => Err(crate::store::in_doubt(e, first)),\n                };\n            }\n        }\n        // 3.', '                    _ => Err(e),\n                };\n            }\n        }\n        // 3.', STEPS_T),
 ('crates/store-io-engine/src/region.rs', '        let durable = self\n            .state\n            .frontier\n            .as_ref()\n            .map_or(0, crate::frontier::AppendFrontier::durable);\n        let end', '        let durable = self.durable_through().unwrap_or(0);\n        let end', STEPS_T),
 ('crates/store-io-engine/src/export.rs', 'ended.iter().any(|f| f.name == *n)', '{ let _ = ended; !n.is_empty() }', ['-p', 'store-io-engine', '--test', 'export']),
 ('src/bin/store-io.rs', '        && r.maybe_older.is_empty()))', '        && (r.maybe_older.is_empty() || true)))', ['-p', 'store-io', '--features', 'cli', '--test', 'cli', 'test_copy_names']),
 ('crates/store-io-engine/src/open2.rs', '                c.maybe_older = doubt.any();', '                c.maybe_older = doubt.any() && report.clean_close;', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/open.rs', '            let maybe_older = header.doubt().any();', '            let maybe_older = false;', ['-p', 'store-io-engine', '--test', 'format1']),
 ('crates/store-io-engine/src/open.rs', 'read_retried(&mut q, &file, &pool, &tat, &mut retried_reads)?;', 'read_pair(&mut q, &file, &pool, &tat)?;', ['-p', 'store-io-engine', '--test', 'format1']),
 ('crates/store-io-engine/src/open.rs', 'read_retried(&mut q, &file, &pool, &at, &mut retried_reads)?;', 'read_pair(&mut q, &file, &pool, &at)?;', ['-p', 'store-io-engine', '--test', 'format1']),
 ('crates/store-io-engine/src/slot_handle.rs', 'if matches!(e, Error::DurabilityUnknown { .. }) {', 'if matches!(e, Error::DurabilityUnknown { .. }) && false {', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/copy.rs', '            if h.maybe_older {', '            if h.maybe_older && false {', SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/export.rs', '        if maybe_older {', '        if maybe_older && false {', ['-p', 'store-io-engine', '--test', 'export']),
 ('crates/store-io-engine/src/region.rs', '&& self.state.gate.check().is_ok();', '&& (self.state.gate.check().is_ok() || true);', ['-p', 'store-io-engine', '--test', 'format2_recycle']),
 ('crates/store-io-engine/src/slot_handle.rs', "        self.state.footing.set_doubt(false);", "        self.state.footing.set_doubt(true);", SLOT_DAMAGE_T),
 ('crates/store-io-engine/src/slot_handle.rs', '    let payload = h.payload.as_deref().ok_or_else(|| metadata(c.clone()))?;', '    let Some(payload) = h.payload.as_deref() else { return Ok(None) };', SLOT_LIB_T),
 ('crates/store-io-engine/src/slot_handle.rs', '    let object = payload.get(REGION_META_LEN..).ok_or_else(|| metadata(c))?;', '    let Some(object) = payload.get(REGION_META_LEN..) else { return Ok(None) };', SLOT_LIB_T),
 ('crates/store-io-engine/src/receipt.rs', '        self.offset + at.0', '        self.offset + at.0 / 2', ['-p', 'store-io-engine', '--test', 'batch']),
 ('crates/store-io-engine/src/directory.rs', '            label: known.map(|(_, l)| l),', '            label: None,', DIR_T),
 ('crates/store-io-engine/src/directory.rs', '            class: known.map(|(c, _)| c),', '            class: known.map_or(Some(DurabilityClass::PowerSafe), |(c, _)| Some(c)),', DIR_T),
 (MULTI_SRC, '        self.0.iter().filter(|r| r.is_ok()).count()', '        self.0.len()', MULTI_T),
 # 0.9: recover: a cut record passed over, the end only where a block
 # begins, a length no record has, unread bytes never the end.
 ('crates/store-io-engine/src/recover.rs', '                    let next = self.at.next_multiple_of(self.block);\n', '                    let next = self.at.next_multiple_of(self.block).min(self.at);\n', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '            if left == 0 {\n                return Ok(true);\n            }\n', '', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', 'have.len() < self.need && (have.len() as u64) < left;', 'have.len() < self.need;', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', 'have.len() < self.need && (have.len() as u64) < left;', 'false;', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '                None if short => return Ok(false),\n', '                None if short && self.need > LOOK => return Ok(false),\n', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', 'if self.need > LOOK || have.is_empty() =>', 'if self.need > LOOK =>', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '                Some(n) if (1..=have.len()).contains(&n) => {', '                Some(n) if n <= have.len() => {', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '                Some(n) if n > have.len() && n as u64 <= left => {', '                Some(n) if n > have.len() => {', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '                Some(n) if n > have.len() && n as u64 <= left => {', '                Some(n) if n > have.len() && (n as u64) < left => {', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '                    if let Some(range) = unread {\n                        return media(range);\n                    }\n                    self.need = n;', '                    if unread.is_some() {\n                        return Ok(true);\n                    }\n                    self.need = n;', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', 'unread.filter(|_| short) {', 'unread.filter(|_| false) {', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '                        if next == self.at || next > self.at + have.len() as u64 {', '                        if next == self.at {', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '                        if next == self.at || next > self.at + have.len() as u64 {', '                        if next > self.at + have.len() as u64 {', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '                        if next == self.at || next > self.at + have.len() as u64 {', '                        if true {', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '        self.may_resume()?;\n        let mut walk', '        let mut walk', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '        self.resume_at(walk.at)\n', '        Ok(walk.at)\n', RECOVERT),
 ('crates/store-io-engine/src/recover.rs', '                c.range = Some(range);\n', '                c.range = Some(range).filter(|_| false);\n', RECOVERT),
 (CHECK_SRC, '        return Err(refused(NotWrittenCause::WrongWayRound));', '        return Err(refused(NotWrittenCause::InvalidOptions));', CHECKT),
 ('src/bin/store-io.rs', '            match verify(source, copy) {', '            match verify(copy, source) {', ["-p", "store-io", "--features", "cli", "--test", "cli"]),
 # 0.9: a rename over a file in two steps: the ready name, the swap's mark.
 ('crates/store-io-engine/src/swap.rs', '    match p.unlink(sdir, &mark) {\n        Err(raw) if !is_not_found(raw) => return Err(io(Op::Unlink, raw)),\n        _ => {}\n    }\n', '', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/swap.rs', '        write_mark(p, &sdir, &ev, &stamp)\n', '        let _ = (&source, write_mark::<P>);\n        Ok(())\n', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/directory.rs', '    [27, 22, 17, 12]', '    [26, 22, 17, 12]', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', 'format!("store-io {}", fold(name))', 'format!("store-io {name}")', ["-p", "store-io", "--features", "engine", "--test", "native", "cut_"]),
 ('crates/store-io-engine/src/directory.rs', '    ascii.retain(|c| c.is_ascii());\n', '    ascii.retain(|_| true);\n', ["-p", "store-io", "--features", "engine", "--test", "native", "cut_"]),
 ('crates/store-io-engine/src/directory.rs', '    (!name.is_empty() && code(name) == found).then_some(name)', '    (!name.is_empty() && found.len() == CODE_LEN).then_some(name)', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '                Ok(_owner) => return self.finish_replace(target, ready),', '                Ok(_owner) if target != ready => return Ok(()),\n                Ok(_owner) => return self.finish_replace(target, ready),', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/swap.rs', '        (Some(_), None) if cut.is_some() => {', '        (Some(_), None) if cut.is_some() && false => {', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/swap.rs', '    if cut.as_ref().is_some_and(|mark| other || *mark != stamp) {', '    if cut.as_ref().is_some_and(|_| other) {', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/swap.rs', '    if cut.as_ref().is_some_and(|mark| other || *mark != stamp) {', '    if cut.as_ref().is_some_and(|mark| *mark != stamp) {', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/directory.rs', '        let ready = open(&names.ready);\n        if !missing(&ready) {\n            return ready.map(|f| (f, false));\n        }\n', '', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '        if !missing(&target) || !self.platform.replaces_in_steps() {', '        if !missing(&target) {', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '        if !p.replaces_in_steps() {\n            return Ok(());\n        }\n', '', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '        if !self.platform.replaces_in_steps() {\n            return Ok(());\n        }\n        let mut tries', '        let mut tries', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/open.rs', '            forget_swap(&platform, &dir, &file);\n', '            let _ = forget_swap::<P>;\n', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/directory.rs', 'folded.ends_with(TEMP_SUFFIX) || ready_for(&folded).is_some() || folded == LOCK_NAME;', 'folded.ends_with(TEMP_SUFFIX) || folded == LOCK_NAME;', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '        let steps = p.replaces_in_steps()\n', '        let steps = false && p.replaces_in_steps()\n', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '                first.and_then(|()| p.rename_replace(&self.dir, from, &names.target, f))', '                let _ = first;\n                p.rename_replace(&self.dir, from, &names.target, f)', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', "        // One a crash left between a rename's steps is the live version.\n        self.finish_replace(target, ready)?;\n", '        if false {\n            self.finish_replace(target, ready)?;\n        }\n', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '            self.finish_replace(&n.target, &n.ready)\n                .map_err(BatchError::before)?;\n', '            let _ = &n.ready;\n', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '        self.settle_ready(&target, &ready)?;\n', '        if false {\n            self.settle_ready(&target, &ready)?;\n        }\n', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '                Err(Error::Locked) if tries < READY_TRIES => tries += 1,\n                Err(e) => return Err(e),', '                Err(Error::Locked) if tries < READY_TRIES => tries += 1,\n                Err(_) => return Ok(()),', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '        opened.finish_replaces();\n', '        if false {\n            opened.finish_replaces();\n        }\n', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '        let Ok(_owner) = self.change_lock() else {\n            return;\n        };\n        for ready', '        let _owner = self.change_lock().ok();\n        for ready', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '                p.unlink(&self.dir, ready)\n                    .map_err(|raw| kept(Op::Unlink, raw))', '                Ok(())', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '            p.sync_dir(&self.dir)\n                .map_err(|raw| unknown(Op::SyncDir, Some(raw)))?;\n', '', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/directory.rs', '                if first.is_ok() {\n                    from = &names.ready;\n                }\n', '                if first.is_ok() {\n                    from = &names.ready;\n                }\n                let from = &names.temp;\n', ["-p", "store-io-engine", "--test", "journaled_names"]),
 ('crates/store-io-engine/src/swap.rs', '        let _none = p.unlink(sdir, &name(SWAPPING)?);\n    }\n    p.sync_dir', '    }\n    p.sync_dir', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/swap.rs', '            let _beside_a_store = p.unlink(&sdir, &name(SWAPPING)?);\n', '', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/swap.rs', '        Ok(Some(_)) => refused(NotWrittenCause::SwapUnfinished),', '        Ok(Some(_)) => Error::not_found(Named::Store),', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/open.rs', '                Error::NotFound { .. } => no_store_in(platform, dir),', '                Error::NotFound { .. } if !read_only => no_store_in(platform, dir),', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/create.rs', '        if identity_at(&platform, &dir, &container)?.is_none() {', '        if false && identity_at(&platform, &dir, &container)?.is_none() {', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/create.rs', '        if identity_at(&platform, &dir, &container)?.is_none() {', '        if true || identity_at(&platform, &dir, &container)?.is_none() {', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-win/src/platform.rs', '    fn replaces_in_steps(&self) -> bool {\n        true', '    fn replaces_in_steps(&self) -> bool {\n        false', ["-p", "store-io", "--features", "engine", "--test", "native", "cut_"]),
 ('crates/store-io-win/src/dir.rs', '                if name.contains(part) {', '                if !name.contains(part) {', ["-p", "store-io", "--features", "engine", "--test", "native", "cut_"]),
 ('crates/store-io-win/src/dir.rs', '            ControlFlow::Continue(())\n        })?;\n        Ok(found)', '            ControlFlow::Break(())\n        })?;\n        Ok(found)', ["-p", "store-io", "--features", "engine", "--test", "native", "cut_"]),
    # A volume on several disks: the weakest decides.
    ('crates/store-io-win/src/probe/disks.rs', '    if standing(&o) < standing(d) {', '    if standing(&o) > standing(d) {', WIN_DISKS_T),
    ('crates/store-io-win/src/probe/disks.rs', '        std::mem::swap(&mut d.cache_enabled, &mut o.cache_enabled);\n', '', WIN_DISKS_T),
    ('crates/store-io-win/src/probe/disks.rs', '    d.backup_failed = any(d.backup_failed, o.backup_failed);\n', '', WIN_DISKS_T),
    ('crates/store-io-win/src/probe/disks.rs', '    d.os_flush_supported = all(d.os_flush_supported, o.os_flush_supported);\n', '', WIN_DISKS_T),
    ('crates/store-io-win/src/probe/disks.rs', '    d.user_power_protection = any(d.user_power_protection, o.user_power_protection);\n', '', WIN_DISKS_T),
    ('crates/store-io-win/src/probe/disks.rs', '        std::mem::swap(&mut d.os_cache_mode, &mut o.os_cache_mode);\n', '', WIN_DISKS_T),
    ('crates/store-io-win/src/probe/disks.rs', '    if bus_rank(o.bus) < bus_rank(d.bus) {', '    if bus_rank(o.bus) > bus_rank(d.bus) {', WIN_DISKS_T),
    ('crates/store-io-win/src/probe/disks.rs', '    if d.model != o.model {', '    if false {', WIN_DISKS_T),
    ('crates/store-io-win/src/probe/disks.rs', '        (0, n) | (n, 0) => n,\n', '', WIN_DISKS_T),
    ('crates/store-io-win/src/probe/disks.rs', '    d.atomic = Default::default();\n', '', WIN_DISKS_T),
 ('crates/store-io-engine/src/lifecycle2.rs', '        let used = r.footing.in_doubt()', '        let used = false', ["-p", "store-io-engine", "--test", "older_log"]),
 ('crates/store-io-engine/src/lifecycle2.rs', '        r.footing.set_doubt(false);\n', '', ["-p", "store-io-engine", "--test", "older_log"]),
 ('crates/store-io-engine/src/lifecycle2.rs', '        if !r.footing.in_doubt() {\n            return Ok(());\n        }\n', '', ["-p", "store-io-engine", "--test", "older_log"]),
 ('crates/store-io-engine/src/region.rs', '        // The next append would go over what a newer generation holds.\n        if self.may_be_older() {', '        // The next append would go over what a newer generation holds.\n        if self.may_be_older() && false {', ["-p", "store-io-engine", "--test", "older_log"]),
 ('crates/store-io-engine/src/grow2.rs', '        if r.footing.in_doubt() {', '        if r.footing.in_doubt() && false {', ["-p", "store-io-engine", "--test", "older_log"]),
 ('crates/store-io-engine/src/open2.rs', 'let told = report.clean_close || entry.kind != RegionKind::Slot;', 'let told = report.clean_close;', ["-p", "store-io-engine", "--test", "older_log"]),
 ('crates/store-io-engine/src/open2.rs', 'let told = report.clean_close || entry.kind != RegionKind::Slot;', 'let told = true;', ["-p", "store-io-engine", "--test", "format2_slot_damage"]),
 ('crates/store-io-engine/src/export.rs', 'let mut maybe_older = r.footing.in_doubt();', 'let mut maybe_older = false;', ["-p", "store-io-engine", "--test", "older_log"]),
 ('crates/store-io-engine/src/swap.rs', 'is_ok_and(|mark| mark == stamp);', 'is_ok_and(|mark| mark == stamp && false);', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/swap.rs', '            if !elsewhere {', '            if !elsewhere || true {', ["-p", "store-io-engine", "--test", "swap"]),
 ('crates/store-io-engine/src/swap.rs', '            if !elsewhere {', '            if !elsewhere && false {', ["-p", "store-io-engine", "--test", "swap"]),
    # A second loss, copies of a region in doubt, and page writes to one.
    ('crates/store-io-engine/src/region.rs', '        // that has this one.\n        if self.may_be_older() {', '        // that has this one.\n        if self.may_be_older() && false {', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/lifecycle2.rs', '                & (COMPAT_OLDER | COMPAT_NEXT_USED)\n                != 0;', '                & COMPAT_OLDER\n                != 0;', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/lifecycle2.rs', '            step: 2,\n            set: COMPAT_OLDER,', '            step: 1,\n            set: COMPAT_OLDER,', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/lifecycle2.rs', '            step: 2,\n            set: COMPAT_OLDER,\n', '            step: 2,\n', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/lifecycle2.rs', '            set: COMPAT_OLDER,\n            clear: COMPAT_NEXT_USED,', '            set: COMPAT_OLDER,\n            clear: 0,', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/lifecycle2.rs', '        match self.rewrite_header2(r, &mut header, committed, second) {', '        let _ = second;\n        match Ok::<_, Error>(()) {', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/lifecycle2.rs', '            clear: COMPAT_OLDER,\n            ..ready\n        };\n        match', '            clear: 0,\n            ..ready\n        };\n        match', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/lifecycle2.rs', '                None => Ok((generation, true)),', '                None => Ok((generation, false)),', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/lifecycle2.rs', '            set: COMPAT_NEXT_USED,\n            clear: COMPAT_OLDER,', '            set: 0,\n            clear: COMPAT_OLDER,', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/lifecycle2.rs', '            set: COMPAT_NEXT_USED,\n            clear: COMPAT_OLDER,', '            set: COMPAT_NEXT_USED,\n            clear: 0,', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/lifecycle.rs', "footing: Footing::new(in_doubt, !in_doubt)", "footing: Footing::new(false, !in_doubt)", ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/lifecycle.rs', "Footing::new(in_doubt, !in_doubt),", "Footing::new(in_doubt, true),", ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/open2.rs', '                        c.maybe_older = true;\n', '', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/open2.rs', '                        if !listed {', '                        if !listed && false {', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/open2.rs', '                        if !listed {', '                        if !listed || true {', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/copy.rs', '            if h.maybe_older && r.kind != RegionKind::Slot && !older {', '            if h.maybe_older && r.kind != RegionKind::Slot && !older && false {', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/copy.rs', '            if h.maybe_older && r.kind != RegionKind::Slot && !older {', '            if h.maybe_older && !older {', ["-p", "store-io-engine", "--test", "format2_slot_damage", "--test", "copy", "--test", "export"]),
    ('crates/store-io-engine/src/copy.rs', '            kept | if maybe_older { COMPAT_OLDER } else { 0 }', '            kept', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/copy.rs', '            kept | if maybe_older { COMPAT_OLDER } else { 0 }', '            kept & COMPAT_OLDER | if maybe_older { COMPAT_OLDER } else { 0 }', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/provision2.rs', '            compat_flags: pl.compat,', '            compat_flags: 0,', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/provision2.rs', "Footing::new(pl.compat & COMPAT_OLDER != 0,", "Footing::new(pl.compat & COMPAT_OLDER != 0 && false,", ["-p", "store-io-engine", "--lib", "in_doubt_at_once"]),
    ('crates/store-io-engine/src/export.rs', '            maybe_older: f.attrs.compat & COMPAT_OLDER != 0,', '            maybe_older: f.attrs.compat & COMPAT_OLDER != 0 && false,', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/export.rs', '            next_used: f.attrs.compat & COMPAT_NEXT_USED != 0,', '            next_used: f.attrs.compat & COMPAT_NEXT_USED != 0 && false,', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/restore.rs', 'if info.maybe_older { COMPAT_OLDER } else { 0 }', 'if info.maybe_older && false { COMPAT_OLDER } else { 0 }', ["-p", "store-io-engine", "--test", "older_log"]),
    ('crates/store-io-engine/src/restore.rs', 'if info.next_used { COMPAT_NEXT_USED } else { 0 }', 'if info.next_used && false { COMPAT_NEXT_USED } else { 0 }', ["-p", "store-io-engine", "--test", "older_log"]),
    ('src/bin/store-io.rs', '    opts.accept_older = flags.accept_older;', '    opts.accept_older = true;', ["-p", "store-io", "--features", "cli", "--test", "cli", "in_doubt"]),
    ('src/bin/store-io.rs', '    opts.accept_older = flags.accept_older;', '    opts.accept_older = false;', ["-p", "store-io", "--features", "cli", "--test", "cli", "in_doubt"]),
    ('crates/store-io-format/src/exportinfo.rs', '            flags |= R_OLDER;', '            flags |= R_NEXT_USED;', ["-p", "store-io-format", "--lib", "exportinfo"]),
    ('crates/store-io-format/src/exportinfo.rs', '            flags |= R_NEXT_USED;', '            flags |= R_OLDER;', ["-p", "store-io-format", "--lib", "exportinfo"]),
    ('crates/store-io-format/src/exportinfo.rs', '            maybe_older: flags & R_OLDER != 0,', '            maybe_older: false,', ["-p", "store-io-format", "--lib", "exportinfo"]),
    ('crates/store-io-format/src/exportinfo.rs', '            next_used: flags & R_NEXT_USED != 0,', '            next_used: false,', ["-p", "store-io-format", "--lib", "exportinfo"]),
    ('crates/store-io-format/src/exportinfo.rs', '        if (self.full_copy || self.maybe_older || self.next_used) && slot {', '        if (self.full_copy || self.next_used) && slot {', ["-p", "store-io-format", "--lib", "exportinfo"]),
    ('crates/store-io-format/src/exportinfo.rs', '        if (self.full_copy || self.maybe_older || self.next_used) && slot {', '        if (self.full_copy || self.maybe_older) && slot {', ["-p", "store-io-format", "--lib", "exportinfo"]),
    # G13b judged on alternated rounds: the limits, and what is missing.
    ("harness/src/workloads/gates_g13b.rs", "const FLOOR: f64 = 0.9;", "const FLOOR: f64 = 0.8;", HARNESS_G13B),
    ("harness/src/workloads/gates_g13b.rs", "(Some(_), Some(x)) if x >= BETTER => better += 1", "(Some(x), Some(_)) if x >= BETTER => better += 1", HARNESS_G13B),
    ("harness/src/workloads/gates_g13b.rs", "let Some(p) = p.filter(|p| p.usable()) else {", "let Some(p) = p else {", HARNESS_G13B),
    ("harness/src/workloads/gates_g13b.rs", "(Some(x), Some(_)) if x >= FLOOR => floor += 1", "(Some(x), _) if x >= FLOOR => floor += 1", HARNESS_G13B),
    ("harness/src/workloads/paired.rs", "let usable = ours.len() == rounds\n        && theirs.len() == rounds", "let usable = ours.len() == theirs.len()\n        && !ours.is_empty()", HARNESS_G13B),
    # Accepting writes both copies, and a log in doubt says so to an append.
    ("crates/store-io-engine/src/lifecycle2.rs", "        let _same = self.rewrite_header2(r, &mut header, committed, first)?;\n        let second = HeaderChange {\n            set: COMPAT_NEXT_USED,", "        let _not_written = first;\n        let second = HeaderChange {\n            set: COMPAT_NEXT_USED,", ["-p", "store-io-engine", "--test", "older_log"]),
    ("crates/store-io-engine/src/lifecycle2.rs", "            set: COMPAT_OLDER,\n            ..ready\n        };\n        let _same", "            set: 0,\n            ..ready\n        };\n        let _same", ["-p", "store-io-engine", "--test", "older_log"]),
    ("crates/store-io-engine/src/lifecycle2.rs", "                first => crate::store::in_doubt(e, first),\n            })?;\n", "                first => crate::store::in_doubt(e, first),\n            });\n", ["-p", "store-io-engine", "--test", "older_log"]),
    ("crates/store-io-engine/src/region.rs", "    let cause = if state.footing.in_doubt() {", "    let cause = if false {", ["-p", "store-io-engine", "--test", "older_log"]),
    ("crates/store-io-engine/src/submitter/mod.rs", "return Err(rejected(unpositioned(state), buf));", "let _unasked = unpositioned;\n            return Err(rejected(not_written(NotWrittenCause::NotPositioned, c), buf));", ["-p", "store-io-engine", "--test", "older_log"]),
    ("crates/store-io-engine/src/after.rs", "return Err(unpositioned(&region));", "let _unasked = unpositioned;\n                return Err(not_written(NotWrittenCause::NotPositioned, c));", ["-p", "store-io-engine", "--test", "older_log"]),
    # The orders of the two flags every write of a region asks for.
    ('crates/store-io-engine/src/footing.rs', 'self.in_doubt.load(Ordering::Acquire)', 'self.in_doubt.load(Ordering::Relaxed)', LOOM_ENGINE, LOOM),
    ('crates/store-io-engine/src/footing.rs', 'self.in_doubt.store(in_doubt, Ordering::Release)', 'self.in_doubt.store(in_doubt, Ordering::Relaxed)', LOOM_ENGINE, LOOM),
    ('crates/store-io-engine/src/footing.rs', 'self.positioned.load(Ordering::Acquire)', 'self.positioned.load(Ordering::Relaxed)', LOOM_ENGINE, LOOM),
    ('crates/store-io-engine/src/footing.rs', 'self.positioned.store(true, Ordering::Release)', 'self.positioned.store(true, Ordering::Relaxed)', LOOM_ENGINE, LOOM),
    # A power-safe drive's health while the store is open.
    ('crates/store-io-engine/src/health.rs', '            if waits && old(d.heard) && old(d.good) {', '            if false && waits && old(d.heard) && old(d.good) {', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            if waits && old(d.heard) && old(d.good) {', '            if waits && old(d.good) {', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            if waits && old(d.heard) && old(d.good) {', '            if (waits || true) && old(d.heard) && old(d.good) {', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                    d.durable = Arc::clone(&d.durable_out);', '                    d.durable_out = Arc::new([]);', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            if settled || d.out || d.failed.is_some() || now < d.due {', '            if settled || d.out || now < d.due {', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            if settled || d.out || d.failed.is_some() || now < d.due {', '            if settled || d.out || d.failed.is_some() {', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                Err(e) => d.unread = Some(HealthUnread::Failed(e)),', '                Err(e) => {\n                    d.unread = Some(HealthUnread::Failed(e));\n                    d.durable = Arc::clone(&d.durable_out);\n                }', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                Ok(_) => d.unread = Some(HealthUnread::NotSaid),', '                Ok(_) => {\n                    d.unread = Some(HealthUnread::NotSaid);\n                    d.durable = Arc::clone(&d.durable_out);\n                }', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                let asks = d.failed.is_none() && d.ended < want[i];', '                let asks = d.ended < want[i];', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '(asks && (d.out || d.reader.is_some()))', '(asks && d.reader.is_some())', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', 'l.1).map(|l| l.0).collect();', 'l.1).map(|l| l.0).take(1).collect();', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        let _started = beside(Box::new(move || job.run()));', '        let _ = beside;\n        job.run();', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            self.watch\n                .ended_unsaid(&mut st, self.drive, self.reader.take());\n', '            let _ = (&mut st, self.reader.take());\n', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            self.watch\n                .ended_unsaid(&mut st, self.drive, self.reader.take());\n            drop(st);\n            self.watch.done.notify_all();\n', '            self.watch\n                .ended_unsaid(&mut st, self.drive, self.reader.take());\n            drop(st);\n', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                self.ended_unsaid(st, job.drive, job.reader.take());', '                self.ended_unsaid(st, job.drive, None);', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            (Some(HealthUnread::CannotAsk(None)), u64::MAX)', '            (Some(HealthUnread::CannotAsk(None)), 0)', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            None if self.stale((self.clock)()) => Standing::Stale,\n', '', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                    d.good = d.good.max(began);', '                    d.good = d.good.max(began).max(now);', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                    d.due = d.good.saturating_add(DUE_NS);', '                    d.due = now.saturating_add(DUE_NS);', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                Ok(l) if l.backup_failed == Tri::No => {', '                Ok(l) if l.backup_failed != Tri::Yes => {', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            d.due = now.saturating_add(RETRY_NS);\n            match found {', '            d.due = now.saturating_add(DUE_NS);\n            match found {', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                Err(e) => d.unread = Some(HealthUnread::Failed(e)),', '                Err(e) => {\n                    d.unread = Some(HealthUnread::Failed(e));\n                    d.durable = std::mem::take(&mut d.durable_out);\n                }', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                Ok(_) => d.unread = Some(HealthUnread::NotSaid),', '                Ok(_) => {\n                    d.unread = Some(HealthUnread::NotSaid);\n                    d.durable = std::mem::take(&mut d.durable_out);\n                }', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            // and finds it.\n            0\n', '            // and finds it.\n            u64::MAX\n', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            let free = st.drives.iter().filter(|d| !d.out);', '            let free = st.drives.iter().take_while(|d| !d.out);', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            free.map(|d| d.due).min().unwrap_or(u64::MAX)', '            free.map(|d| d.due).max().unwrap_or(u64::MAX)', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', 'self.drives.iter().min_by_key(|d| d.good)', 'self.drives.iter().max_by_key(|d| d.good)', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                (Tri::No, _) | (_, Tri::No) => Tri::No,\n', '                (Tri::No, _) => Tri::No,\n                (_, Tri::No) => Tri::Unknown,\n', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                (Tri::Unknown, _) | (_, Tri::Unknown) => Tri::Unknown,\n                (Tri::Yes, Tri::Yes) => Tri::Yes,', '                (Tri::Unknown, Tri::Unknown) => Tri::Unknown,\n                _ => Tri::Yes,', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        st.failed().is_some_and(|c| self.refuses[index(c)])', '        st.failed().is_some_and(|c| self.refuses[index(c)] || true)', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        st.failed().is_some_and(|c| self.refuses[index(c)])', '        let _ = (st, self.refuses);\n        false', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', 'if d.out && anew { 2 } else { 1 };', 'if d.out && anew { 1 } else { 1 };', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        while !self.settled(&st) && mine.iter()', '        while mine.iter()', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        let settled = self.settled(&st);\n', '        let settled = st.failed().is_some();\n', HEALTH_T),
    (SWAP_SRC, '    refuse_synced(&ev, &trust, false)?;\n', '    let _ = refuse_synced;\n', SWAPT),
    (SWAP_SRC, '    refuse_synced(&ev, &trust, false)?;\n', '    refuse_synced(&ev, &trust, true)?;\n', SWAPT),
    ('crates/store-io-engine/src/health.rs', '            if let Some(o) = out.iter_mut().find(|o| Some(o.drive) == d.id) {', '            if let Some(o) = out.iter_mut().find(|o| false && Some(o.drive) == d.id) {', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                    d.good = d.good.max(began);', '                    d.good = began;', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                watch.end(i, None, began, found);', '                let _ = (&watch, i);', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                watch.joined_unsaid(i);', '                if false {\n                    watch.joined_unsaid(i);\n                }', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                out.retain(|o| Some(o.drive) != job.id);\n', '', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        out.retain(|o| o.process == me);\n', '', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                o.joined.retain(|(w, _)| w.strong_count() > 0);\n', '', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                if anew && d.joined() && d.ended == first[i] {', '                if false && anew && d.joined() && d.ended == first[i] {', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                d.reader = Some(reader);\n                o.joined', '                d.durable_out = Arc::clone(&ends);\n                d.reader = Some(reader);\n                o.joined', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            let joined = self.leave();\n            self.watch.end(', '            let joined: Vec<(Arc<Watch>, usize)> = Vec::new();\n            self.watch.end(', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            d.due = now.saturating_add(RETRY_NS);\n            d.out = false;\n            d.heard = now;\n            d.ended += 1;\n        }\n        self.sum_up(&st);', '            d.due = u64::MAX;\n            d.out = false;\n            d.heard = now;\n            d.ended += 1;\n        }\n        self.sum_up(&st);', HEALTH_T),
    ('crates/store-io-sim/src/health.rs', '        Some((world << 64) | self.device as u128)', '        let _ = world;\n        None', HEALTH_T),
    ('crates/store-io-win/src/probe/health.rs', '    let _serial = desc.serial.as_ref()?;\n', '', WIN_HEALTH_T),
    ('crates/store-io-win/src/probe/health.rs', '    desc.hash(&mut h);\n', '    0_u8.hash(&mut h);\n', WIN_HEALTH_T),
    ('crates/store-io-win/src/probe/health.rs', '    Some((u128::from(number) << 64) | u128::from(h.finish()))', '    let _ = number;\n    Some(u128::from(h.finish()))', WIN_HEALTH_T),
    ('crates/store-io-posix/src/probe/health.rs', '&leaf.join("diskseq")', '&leaf.join("dev")', LINUX_PROBE),
    ('crates/store-io-engine/src/health.rs', '            unread: st.drives.iter().find_map(|d| d.unread),', '            unread: st.drives.last().and_then(|d| d.unread),', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        if now < self.due.load(Ordering::Acquire) {\n            return', '        if now < self.due.load(Ordering::Acquire) || !self.stale(now) {\n            return', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', 'self.good.load(Ordering::Acquire)) >= STALE_NS', 'self.good.load(Ordering::Acquire)) > STALE_NS', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            Ok(l) if l.backup_failed == Tri::No => {', '            Ok(l) if l.backup_failed != Tri::Yes => {', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        ev.device.cache_present = cache.unwrap_or(ev.device.cache_present);', '        let _unused = cache;', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            Some(h) => h.peek().map(|now| now.flush).ok_or_else(backup_failed),', '            Some(_) => Ok(self.policy.flush),', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        if health.is_some_and(|h| h.peek().is_none()) {\n            self.domain.poison(backup_failed());\n        }\n', '', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            .ok_or_else(|| self.stop_for_backup())', '            .map_or(Ok(inner.policy), Ok)', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        domain.poison(backup_failed());\n        self.wake_frontiers();', '        self.wake_frontiers();', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            None if policy.flush => {\n                let need', '            None if policy.flush && false => {\n                let need', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '                    end: r.frontier.as_ref()?.durable(),', '                    end: r.frontier.as_ref()?.completed(),', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        if health.peek().is_none() {', '        if false && health.peek().is_none() {', HEALTH_T),
    ('crates/store-io-engine/src/directory.rs', '                None => return Err(self.stop_for_backup()),', '                None => known,', HEALTH_T),
    ('crates/store-io-engine/src/directory.rs', '                Some(p) => Some((p.class, p.label)),', '                Some(_) => known,', HEALTH_T),
    ('crates/store-io-engine/src/directory.rs', '            first: self.poisoned.get_or_init(backup_failed).clone(),', '            first: backup_failed(),', HEALTH_T),
    ('crates/store-io-engine/src/optable.rs', '                (p, p.flush || forced)', '                (p, forced)', HEALTH_T),
    ('crates/store-io-engine/src/submitter/durable.rs', '        let flush = policy.flush || forced;', '        let flush = forced;', HEALTH_T),
    ('crates/store-io-engine/src/submitter/durable.rs', '        let flush = policy.flush\n            ||', '        let flush = (policy.flush && false)\n            ||', HEALTH_T),
    ('crates/store-io-engine/src/io.rs', '        if !policy.flush && !r.forced() {', '        if !self.inner.policy.flush && !r.forced() {', HEALTH_T),
    ('crates/store-io-engine/src/region.rs', '    let durable = if synced && !store.inner.policy.flush {', '    let durable = if false && synced {', HEALTH_T),
    ('crates/store-io-engine/src/multi.rs', '                Ticket::Append { synced, .. } | Ticket::Page { synced } if j == i => {\n                    *synced |= now;\n                    flush |= *synced;', '                Ticket::Append { synced, .. } | Ticket::Page { synced } if j == i => {\n                    let _asked = now;\n                    flush |= *synced;', HEALTH_T),
    ('crates/store-io-engine/src/multi.rs', 'if j == i => need = need.max(t.need),', 'if j == i => need = need.max(t.need - 1),', HEALTH_T),
    ('crates/store-io-engine/src/multi.rs', '        part.policy = backing.ok();', '        part.policy = Some(store.inner.policy);', HEALTH_T),
    ('crates/store-io-engine/src/slot_handle.rs', '                .map_err(|e| in_doubt(e, None))?;', '                .map_err(|e| if true { e } else { in_doubt(e, None) })?;', HEALTH_T),
    ('crates/store-io-engine/src/shadow_txn.rs', '                .map_err(WriteFate::Unknown)', '                .map_err(WriteFate::Refused)', HEALTH_T),
    ('crates/store-io-engine/src/lifecycle.rs', '&inner.metadata_policy(),', '&crate::health::Rests::on(inner.policy),', HEALTH_T),
    ('crates/store-io-engine/src/lifecycle2.rs', '            &next,\n            &inner.metadata_policy(),', '            &next,\n            &crate::health::Rests::on(inner.policy),', HEALTH_T),
    ('crates/store-io-engine/src/lifecycle2.rs', '                inner.volume,\n                &inner.metadata_policy(),', '                inner.volume,\n                &crate::health::Rests::on(inner.policy),', HEALTH_T),
    ('crates/store-io-engine/src/grow2.rs', '&inner.metadata_policy(),', '&crate::health::Rests::on(inner.policy),', HEALTH_T),
    ('crates/store-io-engine/src/shadow_accept.rs', '&inner.metadata_policy(),', '&crate::health::Rests::on(inner.policy),', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '.map(|now| now.flush).ok_or_else(backup_failed),', '.map_or(Ok(false), |now| Ok(now.flush)),', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '            .map(|p| Policy { seen, ..p })', '            .map(|p| Policy { seen: seen.min(0), ..p })', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', 'self.unbacked.fetch_add(1, Ordering::AcqRel) + 1', 'self.unbacked.fetch_add(1, Ordering::AcqRel)', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        self.due.load(Ordering::Acquire) != 0 && !self.stale((self.clock)())', '        !self.stale((self.clock)())', HEALTH_T),
    ('crates/store-io-engine/src/health.rs', '        if self.watch.good_now() {\n            return 0;', '        if self.watch.good_now() || true {\n            return 0;', HEALTH_T),
    ('crates/store-io-engine/src/receipt.rs', '            t.mark <= self.mark\n', '            t.mark < self.mark\n', HEALTH_T),
    ('crates/store-io-engine/src/store.rs', '    let flush = rests.needs_flush().map_err(', '    let flush = rests.policy.flush && rests.needs_flush().map_err(', HEALTH_T),
    ('crates/store-io-engine/src/store.rs', '.with_reason(reason),', '.with_reason(reason.filter(|_| false)),', HEALTH_T),
    ('crates/store-io-engine/src/optable.rs', 'Some(store.backing_at_once().map(|p| {', 'Some(store.backing().map(|p| {', HEALTH_T),
    ('crates/store-io-win/src/probe/health.rs', '        Some(cw) if cw & 0x10 != 0 => Tri::Yes,', '        Some(cw) if cw & 0x18 != 0 => Tri::Yes,', WIN_HEALTH_T),
    ('crates/store-io-posix/src/probe/block.rs', '        Some(cw) if cw & 0x10 != 0 => Tri::Yes,', '        Some(cw) if cw & 0x18 != 0 => Tri::Yes,', ["-p", "store-io-posix", "--lib", "probe::"]),
    ('crates/store-io-sim/src/health.rs', '                .is_some_and(|n| self.writes() >= n)', '                .is_some_and(|n| self.writes() > n)', HEALTH_T),
    ('crates/store-io-sim/src/health.rs', '        self.backup_gone(d) && !self.health[d].reports_cache\n', '        let _ = d;\n        false\n', HEALTH_T),
    ('crates/store-io-sim/src/health.rs', 'w.clock_ns().saturating_add(w.asleep_ns)', 'w.clock_ns()', HEALTH_T),
    # A read of a file gone from its directory, where the queue may not open it again.
    ('crates/store-io-win/src/queue.rs', '                    Err(raw) if store_io_core::errno::is_not_found(raw) => {\n                        return self.read_gone', '                    Err(raw) if raw.code != 0 => {\n                        return self.read_gone', WIN_QUEUE_T),
    ('crates/store-io-win/src/queue.rs', '                    Err(raw) if store_io_core::errno::is_not_found(raw) => {\n                        return self.read_gone', '                    Err(raw) if raw.code == 0 => {\n                        return self.read_gone', WIN_QUEUE_T),
    ('crates/store-io-win/src/sys.rs', '    let ok = unsafe { ReadFile(h.raw(), buf.as_mut_ptr(), len, ptr::null_mut(), &mut ov) };\n    if ok == FALSE {\n        let e = last_error();\n        if e.code != ERROR_IO_PENDING as i32 {\n            return Err(e);', '    let ok = unsafe { ReadFile(h.raw(), buf.as_mut_ptr(), len, ptr::null_mut(), &mut ov) };\n    if ok == FALSE {\n        let e = last_error();\n        if e.code != ERROR_IO_PENDING as i32 {\n            return Ok(0);', WIN_QUEUE_T),
    # One error for a folder turned while it is open; the folder is looked at.
    ('crates/store-io-win/src/dir.rs', '                Err(turned) if may_be.map(sys::win32).contains(&e) => turned,', '                Err(turned) if may_be.is_empty() => turned,', ["-p", "store-io-win", "--lib", "dir::"]),
    ('crates/store-io-win/src/dir.rs', '                Err(turned) if may_be.map(sys::win32).contains(&e) => turned,', '                Err(turned) if e.code != 0 => turned,\n                _ if may_be.map(sys::win32).contains(&e) => sys::win32(ERROR_REPARSE_POINT_ENCOUNTERED),', ["-p", "store-io-win", "--lib", "dir::"]),
    # A swap and a copy's check ask the drive before they change a name.
    ('crates/store-io-engine/src/swap.rs', '    refuse_failed_backup(&ev, &trust)?;\n', '    let _ = (&trust, refuse_failed_backup);\n', SWAPT),
    ('crates/store-io-engine/src/swap.rs', '    refuse_failed_backup(&ev, &trust)?;\n', '    let _ = &trust;\n    refuse_failed_backup(&ev, &Trust::default())?;\n', SWAPT),
    ('crates/store-io-engine/src/check.rs', '        crate::store::refuse_failed_backup(&ev, &trust)?;\n', '        let _ = (&ev, &trust);\n', SWAPT),
    ('crates/store-io-engine/src/check.rs', '        crate::store::refuse_failed_backup(&ev, &trust)?;\n', '        let _ = &trust;\n        crate::store::refuse_failed_backup(&ev, &Default::default())?;\n', SWAPT),
    ('crates/store-io-engine/src/store.rs', '    if d.reasons.contains(Reason::BackupFailed) {\n        refuse(&d)?;', '    if !d.reasons.contains(Reason::BackupFailed) {\n        refuse(&d)?;', SWAPT),
    # Whoever waits for the drive holds nothing meanwhile.
    ('crates/store-io-engine/src/slot_handle.rs', '        let _policy = s.backing()?;\n        let mut header', '        let mut header', HEALTH_E),
    ('crates/store-io-engine/src/shadow_txn.rs', '        // Before the header is held, as for a slot\'s commit.\n        let _policy = s.backing()?;\n', '', HEALTH_E),
    ('crates/store-io-engine/src/directory.rs', '        } = &names;\n        let _asked = self.receipt()?;\n', '        } = &names;\n', HEALTH_E),
    ('crates/store-io-engine/src/directory.rs', '        let _asked = self.receipt().map_err(BatchError::before)?;\n', '', HEALTH_E),
    ('crates/store-io-engine/src/directory.rs', '        let Names { target, ready, .. } = Names::of(name)?;\n        let _asked = self.receipt()?;\n', '        let Names { target, ready, .. } = Names::of(name)?;\n', HEALTH_E),
    # What a receipt, the report and a waiter get from a look.
    ('crates/store-io-engine/src/health.rs', '        let seen = self.unbacked.load(Ordering::Acquire);\n        self.of(self.watch.now(durable, waits))\n            .map(|p| Policy { seen, ..p })', '        let now = self.of(self.watch.now(durable, waits));\n        let seen = self.unbacked.load(Ordering::Acquire);\n        now.map(|p| Policy { seen, ..p })', HEALTH_E),
    ('crates/store-io-engine/src/health.rs', '        domain.poison(backup_failed());\n        self.wake_frontiers();', '        domain.poison(backup_failed());', HEALTH_E),
    ('crates/store-io-engine/src/frontier.rs', '        let _moved = self\n            .synced\n            .compare_exchange(tail, new, Ordering::SeqCst, Ordering::SeqCst);', '        let _moved = self.synced.fetch_max(new, Ordering::SeqCst);', HEALTH_E),
    # Several drives: each is asked, and the worst answer counts.
    # A copy that does not fit gives its room back.
    ('crates/store-io-engine/src/copy.rs', '        target.abandon(&platform);\n', '        if false {\n            target.abandon(&platform);\n        }\n', ["-p", "store-io-engine", "--test", "no_room_sweep"]),
    ('crates/store-io-engine/src/target.rs', '            let _left_for_the_next = platform.unlink(&self.dir, &self.temp);\n', '', ["-p", "store-io-engine", "--test", "no_room_sweep"]),
    # What a new store rests on is asked when it is written, by a look that
    # began then.
    ('crates/store-io-engine/src/health.rs', '        if let Some(health) = &self.inner.health {\n            let _known', '        if let Some(health) = self.inner.health.as_ref().filter(|_| false) {\n            let _known', ["-p", "store-io-engine", "--test", "known_failure"]),
    ('crates/store-io-engine/src/check.rs', '        let ev = p\n            .probe(dir, &dst.inner.file)\n            .map_err(|raw| io(Op::Probe, raw))?;\n        crate::store::refuse_failed_backup(&ev, &trust)?;\n        mark_unproved(p, dir)?;', '        mark_unproved(p, dir)?;\n        let ev = p\n            .probe(dir, &dst.inner.file)\n            .map_err(|raw| io(Op::Probe, raw))?;\n        crate::store::refuse_failed_backup(&ev, &trust)?;', SWAPT),
    # A recycle or a release in doubt leaves its region closed.
    ('crates/store-io-engine/src/lifecycle.rs', '                if !matches!(e, Error::DurabilityUnknown { .. }) {\n                    r.gate.restore();\n                }', '                r.gate.restore();', HEALTH_E),
    ('crates/store-io-engine/src/lifecycle.rs', '            if !matches!(e, Error::DurabilityUnknown { .. }) {\n                r.gate.restore();\n            }\n            return Err(e);', '            r.gate.restore();\n            return Err(e);', HEALTH_E),
    ('crates/store-io-engine/src/lifecycle2.rs', '                if !matches!(e, Error::DurabilityUnknown { .. }) {', '                if true {', HEALTH_E),
    # The stamp goes before the store it is of.
    ('crates/store-io-engine/src/target.rs', '    pub(crate) fn abandon(&self, platform: &P) {\n', '    pub(crate) fn abandon(&self, platform: &P) {\n        let _first = platform.unlink(&self.dir, &self.temp);\n', ["-p", "store-io-engine", "--test", "no_room_sweep", "test_a_cut"]),
    # Nobody else is asked once an answer settles it.
    # A folder that a cloud program syncs (A16).
    ('crates/store-io-core/src/decide.rs', '        d.reasons.insert(Reason::SyncedFolder);\n', '        let _ = &mut d;\n', DECIDE),
    ('crates/store-io-core/src/decide.rs', '                SyncedFolders::NoNewStore => !new,', '                SyncedFolders::NoNewStore => new,', DECIDE),
    ('crates/store-io-core/src/decide.rs', '                SyncedFolders::Refuse => false,', '                SyncedFolders::Refuse => !new,', DECIDE),
    ('crates/store-io-engine/src/create.rs', '        refuse_synced(&evidence, &opts.trust, true)?;\n', '', SYNCED_T),
    ('crates/store-io-engine/src/open.rs', '            refuse_synced(&evidence, &opts.trust, false)?;\n', '', SYNCED_T),
    ('crates/store-io-engine/src/directory.rs', '            crate::store::refuse_synced(&ev, &self.trust, false)?;\n', '', SYNCED_T),
    ('crates/store-io-engine/src/report.rs', '                Reason::SyncedFolder => "WARNING",\n', '                Reason::SyncedFolder if false => "WARNING",\n', SYNCED_T),
    # A store that stops while it writes its own headers, and what waits.
    ('crates/store-io-engine/src/restore.rs', '        let _closed = self.store.close_clean()?;', '        let _closed = self.store.close_clean();', HEALTH_E),
    ('crates/store-io-engine/src/v2.rs', '        let _policy = self.backing_now()?;\n', '        if false {\n            let _policy = self.backing_now()?;\n        }\n', HEALTH_E),
    ('crates/store-io-engine/src/lifecycle.rs', '                if !matches!(e, Error::DurabilityUnknown { .. }) {\n                    r.gate.restore();', '                if self.inner.domain.poisoned().is_none() {\n                    r.gate.restore();', HEALTH_E),
    ('crates/store-io-engine/src/lifecycle.rs', '            if !matches!(e, Error::DurabilityUnknown { .. }) {\n                r.gate.restore();', '            if inner.domain.poisoned().is_none() {\n                r.gate.restore();', HEALTH_E),
    ('crates/store-io-engine/src/lifecycle2.rs', '                if !matches!(e, Error::DurabilityUnknown { .. }) {', '                if inner.domain.poisoned().is_none() {', HEALTH_E),
    ('crates/store-io-engine/src/lifecycle2.rs', '                None => Ok((generation, true)),\n                first => Err(crate::store::in_doubt(e, first)),', '                None => Ok((generation, true)),\n                _ => Err(e),', HEALTH_E),
    ('crates/store-io-engine/src/lifecycle2.rs', '                None => e,\n                first => crate::store::in_doubt(e, first),', '                _ => e,', HEALTH_E),
    ('crates/store-io-engine/src/shadow_accept.rs', '                return Err(crate::store::in_doubt(e, s.inner.domain.poisoned()));', '                return Err(e);', HEALTH_E),
    ('crates/store-io-engine/src/directory.rs', '                .and_then(|()| self.receipt_of_change())\n                .and(Err(', '                .and(Err(', HEALTH_E),
    ('crates/store-io-engine/src/shadow_accept.rs', '        .inspect_err(|_| s.wake_frontiers())\n', '', WAKES),
    ('crates/store-io-engine/src/shadow_txn.rs', '            .inspect_err(|_| s.wake_frontiers())\n', '', WAKES),
    ('crates/store-io-engine/src/provision.rs', '        flushed.map_err(|raw| {\n            self.wake_frontiers();\n', '        flushed.map_err(|raw| {\n', WAKES),
    ('crates/store-io-win/src/probe/volume.rs', '        Ok(None) => SyncProgram::NoneFound,', '        Ok(None) => SyncProgram::NotKnown,', ["-p", "store-io-win", "--lib", "probe::volume"]),
    ('crates/store-io-win/src/probe/volume.rs', '        Err(_) => SyncProgram::NotKnown,', '        Err(_) => SyncProgram::NoneFound,', ["-p", "store-io-win", "--lib", "probe::volume"]),
    ('crates/store-io-win/src/probe/volume.rs', '                .filter(|c| !c.is_control())\n', '', ["-p", "store-io-win", "--lib", "probe::volume"]),
    ('crates/store-io-win/src/probe/volume.rs', 'char::decode_utf16(name.into_iter().take_while(|&u| u != 0))', 'char::decode_utf16(name)', ["-p", "store-io-win", "--lib", "probe::volume"]),
    ('crates/store-io-win/src/sys.rs', '        Some(ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT) => Ok(false),', '        Some(ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT) if hr > 0 => Ok(false),', ["-p", "store-io-win", "--lib", "sys::tests::test_what_an_answer"]),
    ('crates/store-io-win/src/sys.rs', '        None => Ok(true),\n        Some(ERROR_CLOUD', '        None => Ok(false),\n        Some(ERROR_CLOUD', ["-p", "store-io-win", "--lib", "sys::tests::test_what_an_answer"]),
    # The files released versions wrote.
    (META2, 'pub const COMPAT_OLDER: u8 = 1 << 0;', 'pub const COMPAT_OLDER: u8 = 1 << 3;', RELEASED_T),
    (META2, 'pub const COMPAT_NEXT_USED: u8 = 1 << 1;', 'pub const COMPAT_NEXT_USED: u8 = 1 << 2;', RELEASED_T),
    (META2, 'pub const FLAG_CAPPED: u8 = 1 << 1;', 'pub const FLAG_CAPPED: u8 = 1 << 2;', RELEASED_T),
    (FORMAT_SHADOW, 'pub const MAP_MAGIC: [u8; 8] = *b"SIOSHMAP";', 'pub const MAP_MAGIC: [u8; 8] = *b"SIOSHTAB";', RELEASED_T),
    (FORMAT_SHADOW, 'pub const FLAG_LOG_POSITION: u8 = 0x01;', 'pub const FLAG_LOG_POSITION: u8 = 0x04;', RELEASED_T),
    (EXPORTINFO, 'pub const SPAN: u64 = 1 << 20;', 'pub const SPAN: u64 = 1 << 15;', RELEASED_T),
    (EXPORTINFO, 'const R_CAPPED: u16 = 1;', 'const R_CAPPED: u16 = 1 << 7;', RELEASED_T),
    (STAMP, 'const FLAG_CLEAN: u16 = 1;', 'const FLAG_CLEAN: u16 = 2;', RELEASED_T),
    (STAMP, 'pub const MAGIC: [u8; 8] = *b"SIOSTAMP";', 'pub const MAGIC: [u8; 8] = *b"SIOSWAPS";', RELEASED_T),
    # No room for a file at its creation (`tests/no_room.rs`).
    ('crates/store-io-engine/src/create.rs', '            Err(e) => return Err(space_err(Op::Create, e, 0)),', '            Err(e) => return Err(io(Op::Create, e)),', NO_ROOM_T),
    ('crates/store-io-engine/src/directory.rs', '            .map_err(|raw| space_err(Op::Create, raw, 0))?;', '            .map_err(|raw| io(Op::Create, raw))?;', NO_ROOM_T),
    ('crates/store-io-engine/src/directory.rs', 'BatchError::before(space_err(Op::Create, raw, 0))', 'BatchError::before(io(Op::Create, raw))', NO_ROOM_T),
    ('crates/store-io-engine/src/directory.rs', 'Err(raw) => return Err(space_err(Op::Create, raw, 0)),', 'Err(raw) => return Err(io(Op::Create, raw)),', NO_ROOM_T),
    ('crates/store-io-engine/src/target.rs', 'Err(raw) => return Err(space_err(Op::Create, raw, 0)),', 'Err(raw) => return Err(io(Op::Create, raw)),', NO_ROOM_T),
    ('crates/store-io-engine/src/target.rs', '        .create_file(dir, name)\n        .map_err(|raw| space_err(Op::Create, raw, 0))?;', '        .create_file(dir, name)\n        .map_err(|raw| io(Op::Create, raw))?;', NO_ROOM_T),
    ('crates/store-io-engine/src/target.rs', '        .map(drop)\n        .map_err(|raw| space_err(Op::Create, raw, 0))', '        .map(drop)\n        .map_err(|raw| io(Op::Create, raw))', NO_ROOM_T),
    ('crates/store-io-engine/src/target.rs', '        .allocate(&file, block as u64)\n        .map_err(|raw| space_err(Op::Allocate, raw, 0))?;', '        .allocate(&file, 0)\n        .map_err(|raw| space_err(Op::Allocate, raw, 0))?;', NO_ROOM_T),
    ('crates/store-io-engine/src/target.rs', '        .allocate(&file, block as u64)\n        .map_err(|raw| space_err(Op::Allocate, raw, 0))?;', '        .allocate(&file, block as u64)\n        .map_err(|raw| io(Op::Allocate, raw))?;', NO_ROOM_T),
    ('crates/store-io-engine/src/file_sink.rs', 'op: op @ (Op::Create | Op::Allocate),', 'op: op @ Op::Create,', NO_ROOM_T),
    ('crates/store-io-engine/src/file_sink.rs', 'op: op @ (Op::Create | Op::Allocate),', 'op: op @ Op::Allocate,', NO_ROOM_T),
    ('crates/store-io-engine/src/store.rs', '        _ => io(op, raw),\n', '        _ if op == Op::Probe => io(op, raw),\n        _ => Error::NoSpace {\n            tag: ReserveTag::Caller(tag),\n            ctx: ErrorContext::default(),\n        },\n', NO_ROOM_T),
    # The target's path looked up once (`tests/one_lookup.rs`), and the folder a refused swap asks about.
    ('crates/store-io-engine/src/copy.rs', '            Arc::clone(&target.dir),', '            Arc::new(platform.open_dir(to, true).map_err(|raw| crate::store::io(store_io_core::error::Op::Create, raw))?),', ["-p", "store-io-engine", "--test", "one_lookup"]),
    ('crates/store-io-engine/src/restore.rs', '            Arc::clone(&target.dir),', '            {\n                let _again = platform.open_dir(std::path::Path::new("/from"), false);\n                Arc::clone(&target.dir)\n            },', ["-p", "store-io-engine", "--test", "one_lookup"]),
    ('crates/store-io-engine/src/swap.rs', 'Err(unchanged(p, sdir, raw).map_or_else(', 'Err(unchanged(p, cdir, raw).map_or_else(', ["-p", "store-io-engine", "--test", "swap", "test_a_refused_swap_asks"]),
]

def kill_stuck_tests():
    if os.name == "nt":
        subprocess.run(["powershell", "-NoProfile", "-Command",
                        "Get-Process | Where-Object { $_.Path -like '*store-io*target*' } | Stop-Process -Force"],
                       capture_output=True)
    else:
        subprocess.run(["pkill", "-f", os.path.join(ROOT, "target")], capture_output=True)


def check_names():
    """No name at the module's top level is assigned twice (plain `name =`
    assignments): a second assignment of a test-selection constant silently
    retargets every entry before it (C10 once made C8's open entries run
    another test file)."""
    import ast
    with open(os.path.abspath(__file__), encoding="utf-8") as fh:
        tree = ast.parse(fh.read())
    seen, twice = set(), []
    for node in tree.body:
        if isinstance(node, ast.Assign):
            for t in node.targets:
                if isinstance(t, ast.Name):
                    if t.id in seen:
                        twice.append(t.id)
                    seen.add(t.id)
    for name in twice:
        print(f"{name} is assigned twice", flush=True)
    return twice


def platform_of(f, pkgs):
    """The system an entry's mutation can only run on (a `sys.platform`
    prefix; "wide", a CPU running the 512-bit CRC path: `wide_cpu`;
    "huge" and "huge-unplaced", a Linux host taking huge pages:
    `huge_host`), or None for any."""
    if "crc32c::wide_tests" in pkgs:
        return "wide"
    if any(k.startswith(("arena::huge_tests::test_an_arena_is_aligned",
                         "arena::huge_tests::test_large_arenas_release")) for k in pkgs):
        return "huge-unplaced"
    if any(k.startswith(("arena::huge_tests", "pool::tests::test_only_a_pool")) for k in pkgs):
        return "huge"
    if any(k.startswith("pool::placement_tests::test_windows") for k in pkgs):
        return "win32"
    if any(k.startswith("pool::placement_tests::test_linux") for k in pkgs):
        return "linux"
    if f.startswith("crates/store-io-posix/src/mac/"):
        return "darwin"
    # (The native suite's `cut_` tests: a replace cut between NTFS's two steps
    # of a rename, compiled for Windows.)
    if f.startswith("crates/store-io-win/") or any(
            k in ("test_a_file_held_without", "test_a_read_only", "cut_") for k in pkgs):
        return "win32"
    # The POSIX backend's sources compile only there, whichever package's
    # tests an entry runs (a native suite of the root crate, say).
    if f.startswith("crates/store-io-posix/") or any(k in LINUX_ONLY for k in pkgs):
        return "linux"
    return None


_WIDE = []


def wide_cpu():
    """Whether this build has the 512-bit CRC-32C path and this CPU runs
    it (its report test says so): asked once, at the first such entry,
    before its mutant is written."""
    if not _WIDE:
        try:
            r = subprocess.run(["cargo", "test", "-q"] + CRC_WIDE[:3]
                               + ["crc32c::wide_tests::report_wide", "--", "--exact",
                                  "--ignored", "--nocapture"],
                               cwd=ROOT, capture_output=True, timeout=TIMEOUT, **UTF8)
        except subprocess.TimeoutExpired:
            sys.exit("wide_cpu: the report test timed out")
        if r.returncode != 0:
            # A build that failed says nothing of the CPU: never a skip.
            sys.exit(f"wide_cpu: the report test failed:\n{r.stdout}{r.stderr}")
        _WIDE.append("crc32c wide: yes" in r.stdout)
    return _WIDE[0]


_HUGE = []


def huge_host():
    """(Whether this Linux host takes huge pages, whether its kernel
    places large anonymous mappings on 2 MiB itself), from the arena's
    report test: asked once, at the first such entry, before its mutant
    is written."""
    if not _HUGE:
        try:
            r = subprocess.run(["cargo", "test", "-q"] + ARENA_HUGE[:3]
                               + ["arena::huge_tests::report_huge", "--", "--exact",
                                  "--ignored", "--nocapture"],
                               cwd=ROOT, capture_output=True, timeout=TIMEOUT, **UTF8)
        except subprocess.TimeoutExpired:
            sys.exit("huge_host: the report test timed out")
        if r.returncode != 0:
            # A build that failed says nothing of the host: never a skip.
            sys.exit(f"huge_host: the report test failed:\n{r.stdout}{r.stderr}")
        _HUGE.append(("huge taken: yes" in r.stdout, "kernel places: yes" in r.stdout))
    return _HUGE[0]


def pkgs_of(entry):
    return list(entry[3]) if len(entry) > 3 else ENGINE


def check_patterns():
    """Every entry's pattern occurs exactly once, and no name is assigned
    twice: run before each commit."""
    bad = check_names()
    for i, entry in enumerate(M):
        texts = {}
        for f, a, b in parts_of(entry):
            if f not in texts:
                with open(os.path.join(ROOT, *f.split("/")), encoding="utf-8") as fh:
                    texts[f] = fh.read()
            n = texts[f].count(a)
            if n != 1:
                print(f"[{i}] {f}: pattern found {n} times: {a[:60]!r}", flush=True)
                bad.append(i)
                break
            texts[f] = texts[f].replace(a, b)
    print(f"{len(M)} entries, {len(bad)} bad", flush=True)
    sys.exit(1 if bad else 0)


def main():
    if sys.argv[1:] == ["--check"]:
        check_patterns()
    if len(sys.argv) == 3 and sys.argv[1] == "--shard":
        # Every N-th entry from K: neighbouring entries (one file's, often
        # with the same slow tests) spread over the shards.
        try:
            k, n = (int(x) for x in sys.argv[2].split("/"))
        except ValueError:
            sys.exit(f"--shard {sys.argv[2]}: expected K/N")
        if not 0 <= k < n:
            sys.exit(f"--shard {k}/{n}: K must be below N")
        only = [i for i in range(len(M)) if i % n == k]
        if not only:
            print(f"--shard {k}/{n}: no entries", flush=True)
            sys.exit(0)
    elif sys.argv[1:] == ["--only-platform"]:
        # The entries no other system's run can do: this system's backend.
        only = [i for i, e in enumerate(M)
                if (need := platform_of(e[0], pkgs_of(e))) and sys.platform.startswith(need)]
        if not only:
            print(f"--only-platform: no entries for {sys.platform}", flush=True)
            sys.exit(0)
    else:
        only = [int(a) for a in sys.argv[1:]]
    survived, missing, invalid = [], [], []
    skipped = []
    for i, entry in enumerate(M):
        f = entry[0]
        pkgs = pkgs_of(entry)
        env = {**os.environ, **entry[4]} if len(entry) > 4 else None
        if only and i not in only:
            continue
        # Every file the entry mutates: its original text, then the mutated.
        originals, mutated, found = {}, {}, True
        for pf, a, b in parts_of(entry):
            path = os.path.join(ROOT, *pf.split("/"))
            if path not in originals:
                with open(path, encoding="utf-8") as fh:
                    originals[path] = fh.read()
                mutated[path] = originals[path]
            if mutated[path].count(a) != 1:
                print(f"[{i}] PATTERN NOT FOUND ({mutated[path].count(a)}) in {pf}: {a[:50]!r}", flush=True)
                found = False
                break
            mutated[path] = mutated[path].replace(a, b)
        if not found:
            missing.append(i)
            continue
        # After the pattern check, so a stale entry is reported everywhere.
        needs = {platform_of(pf, pkgs) for pf, _, _ in parts_of(entry)} - {None}
        need = next(iter(needs), None)
        if need == "wide":
            if not wide_cpu():
                print(f"[{i}] {f}: skipped (no 512-bit CRC path here)", flush=True)
                skipped.append(i)
                continue
        elif need in ("huge", "huge-unplaced"):
            if not sys.platform.startswith("linux"):
                print(f"[{i}] {f}: skipped (linux only)", flush=True)
                skipped.append(i)
                continue
            taken, places = huge_host()
            if not taken or (need == "huge-unplaced" and places):
                why = "no huge pages here" if not taken else "the kernel aligns itself"
                print(f"[{i}] {f}: skipped ({why})", flush=True)
                skipped.append(i)
                continue
        elif need and not sys.platform.startswith(need):
            print(f"[{i}] {f}: skipped ({need} only)", flush=True)
            skipped.append(i)
            continue
        phase = "build"
        try:
            for path, text in mutated.items():
                with open(path, "w", encoding="utf-8", newline="\n") as fh:
                    fh.write(text)
            try:
                # Build first, test second, so a build failure can never be
                # mistaken for a caught mutation. A failed build is retried
                # once after clearing stuck test binaries (on Windows a binary
                # still locked by the previous run can fail a good build); a
                # second failure means the mutation never ran: invalid.
                for attempt in range(2):
                    built = subprocess.run(["cargo", "test", "-q", "--no-run"] + pkgs, cwd=ROOT,
                                           env=env, capture_output=True, timeout=TIMEOUT, **UTF8)
                    if built.returncode == 0:
                        break
                    kill_stuck_tests()
                    time.sleep(2)
                if built.returncode != 0:
                    out = built.stdout + built.stderr
                    # Without the colour codes a terminal-forced cargo prints.
                    out = re.sub(r"\x1b\[[0-9;]*m", "", out)
                    first = next((l for l in out.splitlines() if l.startswith("error")), "")
                    why = f"compile error ({first[:120]})"
                    killed = False
                else:
                    phase = "test"
                    r = subprocess.run(["cargo", "test", "-q"] + pkgs, cwd=ROOT,
                                       env=env, capture_output=True, timeout=TIMEOUT, **UTF8)
                    killed = r.returncode != 0
                    why = "tests failed" if killed else "SURVIVED"
            except subprocess.TimeoutExpired:
                kill_stuck_tests()
                if phase == "build":
                    # A build that never finished tested nothing: invalid,
                    # never a caught mutation (a cold build can take long).
                    killed, why = False, "compile error (the build timed out)"
                else:
                    # A hang is a caught mutation; clear the stuck test binaries.
                    killed, why = True, "tests hung (caught)"
            print(f"[{i}] {f}: {why}", flush=True)
            if why.startswith("compile error"):
                # A mutation that does not compile tests nothing.
                invalid.append(i)
            elif not killed:
                survived.append(i)
        finally:
            for path, text in originals.items():
                with open(path, "w", encoding="utf-8", newline="\n") as fh:
                    fh.write(text)
    print("survived:", survived, "missing:", missing, "invalid:", invalid,
          "skipped:", skipped, flush=True)
    sys.exit(1 if survived or missing or invalid else 0)


if __name__ == "__main__":
    main()
