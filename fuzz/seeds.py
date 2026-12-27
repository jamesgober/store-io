"""Writes the seed corpus for the fuzz targets: valid slots as store-io
encodes them, so the fuzzer starts from inputs that pass every check and
mutates from there (random bytes almost never get past the header CRC).

Run from this directory: python seeds.py
Layout: docs/FORMAT.md section 3 (slot header) and section 7 (table).

The `engine-*` seeds of shadow_root, shadow_dir and shadow_map are the
engine's own bytes, written by a test (from the repository root):
STORE_IO_WRITE_SEEDS=1 cargo test -p store-io-engine --test shadow_seeds
which otherwise checks that the corpus holds exactly what the engine writes.
"""

import os
import struct

POLY = 0x82F63B78
TABLE = []
for i in range(256):
    c = i
    for _ in range(8):
        c = (c >> 1) ^ POLY if c & 1 else c >> 1
    TABLE.append(c)


def crc32c(data):
    c = 0xFFFFFFFF
    for b in data:
        c = TABLE[(c ^ b) & 0xFF] ^ (c >> 8)
    return c ^ 0xFFFFFFFF


def slot(log2, uuid, object_id, generation, offset, index, payload, prev=0, owner=1):
    size = 1 << log2
    s = bytearray(size)
    s[128:128 + len(payload)] = payload
    header = bytearray(128)
    header[0:8] = b"SIOSLOT\0"
    struct.pack_into("<HHIII", header, 12, 128, 1, 0, 0, 0)
    struct.pack_into("<I", header, 28, crc32c(payload))
    header[32:48] = uuid
    struct.pack_into("<QQQI", header, 48, object_id, generation, offset, len(payload))
    struct.pack_into("<BBB", header, 76, index, 2, log2)
    struct.pack_into("<I", header, 80, prev)
    struct.pack_into("<Q", header, 88, owner)
    struct.pack_into("<I", header, 8, crc32c(bytes(header)))
    s[0:128] = header
    return bytes(s)


def write(target, name, data):
    d = os.path.join("corpus", target)
    os.makedirs(d, exist_ok=True)
    with open(os.path.join(d, name), "wb") as f:
        f.write(data)


# slot_validate: mode bit 1 = recompute CRCs, bit 2 = expect the slot's own
# identity, bit 4 = expect the size the second byte selects; size byte
# selects log2 = 9 + size % 4.
uuid = bytes(range(16))
for log2 in (9, 10, 11, 12):
    for mode in (0b110, 0b111):
        for n, payload in enumerate((b"", b"x", b"manifest:wal@4096", bytes(range(200)))):
            if len(payload) > (1 << log2) - 128:
                continue
            s = slot(log2, uuid, 42, 3, 8192, 1, payload, prev=0xDEADBEEF, owner=5)
            write("slot_validate", f"l{log2}-m{mode}-p{n}", bytes([mode, log2 - 9]) + s)

# meta_decode: a volume record and a region header record (48 bytes each),
# as the encoders write them.
vol = struct.pack("<BBHIQQQQ", 12, 14, 0, 0, 7, 3 * 4096, 1_700_000_000, 0) + bytes(8)
write("meta_decode", "volume", vol[:48])
region = struct.pack("<IBBBBQQ", 5, 2, 1, 0, 0, 3 * 4096, 1 << 20) + bytes(16) + bytes(8)
write("meta_decode", "region", region[:48])

# table_decode: first byte selects the block (4 KiB); two ready entries.
def entry(rid, kind, name, offset, size, tag=0):
    n = name.encode().ljust(24, b"\0")
    return struct.pack("<IBBBB", rid, kind, 1, 0, 0) + n + struct.pack("<QQI", offset, size, tag) + bytes(12)

tbl = struct.pack("<II", 3, 2) + bytes(8)
tbl += entry(1, 1, "wal", 8 * 4096, 1 << 20)
tbl += entry(2, 2, "pages", 8 * 4096 + 2 * 4096 + (1 << 20), 1 << 20, tag=9)
write("table_decode", "two-entries", bytes([0]) + tbl)

# probe_parsers: first byte selects the parser (see the backends' fuzzing.rs).
mi = b"36 35 98:0 /mnt1 /mnt/parent\\040dir rw,noatime master:1 - ext4 /dev/root rw,errors=continue"
write("probe_linux", "mountinfo", bytes([0]) + mi)
table = mi + b"\n37 36 8:1 / /data rw - xfs /dev/sda1 rw,attr2\n"
write("probe_linux", "find-mount", bytes([1]) + b"37\n/data/store\n" + table)
write("probe_linux", "uevent", bytes([2]) + b"MAJOR=259\nMINOR=0\nDEVNAME=nvme0n1\nDEVTYPE=disk\n")
write("probe_linux", "sysfs-values", bytes([5]) + b"1024\n")
write("probe_linux", "dm", bytes([6]) + b"luks-root\nCRYPT-LUKS2-0123-root")
write("probe_linux", "md", bytes([7]) + b"raid5\nresync\n0")
# Selector 49: parser 49 % 13 = 10, both device-presence flags (49 // 13 = 3).
write("probe_linux", "virt", bytes([49]) + b"QEMU\nStandard PC\n\n6.6.87.2-microsoft-standard-WSL2\nflags : fpu hypervisor")
# Device identity (selector 11): a `dev` file, a USB disk's sysfs path, a
# device name with jbd2's entries, XFS super options, a serial.
write("probe_linux", "identity", bytes([11]) + b"8:16\n/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/sdb\nsda1\nsda1-8,nvme0n1p2-8\nrw,attr2,logdev=/dev/sdc1\neui.0025385a11b2c3d4")
# A Linux NVMe Identify Namespace page (selector 12, unpadded): 2 formats,
# format 1 in use with 4 KiB blocks.
ns = bytearray(4096)
ns[25] = 1      # nlbaf (0-based count)
ns[26] = 1      # flbas: format 1
ns[128 + 4 * 0 + 2] = 9
ns[128 + 4 * 1 + 2] = 12
write("probe_linux", "nvme-id-ns", bytes([12]) + bytes(ns))
ctrl = bytearray(4096)
ctrl[24:24 + 12] = b"Example SSD "
ctrl[64:72] = b"FW1.0   "
ctrl[525] = 1
write("probe_linux", "nvme-id-ctrl", bytes([12]) + bytes(ctrl))
# probe_windows: first byte selects the parser; bit 7 pads to a 4 KiB page.
wns = bytearray(4096)
wns[24] = 0x18   # nsfeat: NSABP and NPWG fields valid
wns[25] = 1      # nlbaf
wns[26] = 1      # flbas: format 1
wns[128 + 4 * 0 + 2] = 9
wns[128 + 4 * 1 + 2] = 12
write("probe_windows", "nvme-id-ns", bytes([1]) + bytes(wns))
# An SMBIOS table (selector 4, unpadded): the 8-byte header, a type-1
# structure naming its maker and product, then the end structure.
write("probe_windows", "smbios", bytes([4]) + bytes(8) + bytes([1, 8, 0, 0, 1, 2, 0, 0]) + b"Micro-Star International Co., Ltd.\0MS-7E12\0\0" + bytes([127, 4, 0, 0, 0, 0]))
write("probe_windows", "nvme-id-ctrl", bytes([0]) + bytes(ctrl))
# STORAGE_DEVICE_DESCRIPTOR: vendor/product/revision offsets at 12/16/20,
# bus type at 28, strings after the fixed part.
desc = bytearray(64)
struct.pack_into("<IIII", desc, 12, 40, 48, 60, 0)
struct.pack_into("<I", desc, 28, 0x11)
desc[40:47] = b"VENDOR\x00"
desc[48:59] = b"MODEL 1234\x00"
desc[60:63] = b"1.0"
write("probe_windows", "device-descriptor", bytes([3]) + bytes(desc))
# STORAGE_PROTOCOL_DATA_DESCRIPTOR: version, size, then the 40-byte
# protocol-specific data with the data offset and length.
pd = bytearray(8 + 40 + 16)
struct.pack_into("<II", pd, 8 + 16, 40, 16)
write("probe_windows", "protocol-data", bytes([2]) + bytes(pd))
write("probe_windows", "disk-extents", bytes([5]) + struct.pack("<IIIqq", 1, 0, 2, 0, 1 << 30))

# export_info: the export record (docs/FORMAT.md, "Export record"): a
# header, every list, and an append, a page and a slot region with their
# span CRCs, then the CRC of it all.
SPAN = 1 << 20


def info_header(writable, log2, regions, lend, total, counts):
    h = bytearray(64)
    h[0:8] = b"SIOXINFO"
    struct.pack_into("<HHB", h, 8, 1, 1 if writable else 0, log2)
    struct.pack_into("<IIQ", h, 16, regions, lend, total)
    struct.pack_into("<IIII", h, 32, *counts)
    return bytes(h)


def info_record(name, kind, fill, flags, tag, gen, cap, data_size, durable, object_len, stream_len):
    r = bytearray(128)
    r[0:len(name)] = name
    struct.pack_into("<BBHIQQ", r, 24, kind, fill, flags, tag, gen, cap)
    r[48:64] = bytes([7] * 16)
    struct.pack_into("<QQI", r, 64, data_size, durable, object_len)
    struct.pack_into("<Q", r, 88, stream_len)
    return bytes(r)


def spans(n):
    return b"".join(struct.pack("<I", 0x1000 + i) for i in range((n + SPAN - 1) // SPAN))


def info(writable, items, omitted=(), lost=(), stale=(), verified=()):
    body = info_header(writable, 12, len(items), 5, 1 << 30,
                       (len(omitted), len(lost), len(stale), len(verified)))
    body += b"".join(struct.pack("<Q", x) for x in omitted)
    body += b"".join(struct.pack("<I", x) for x in lost)
    body += b"".join(struct.pack("<I", x) for x in stale)
    body += b"".join(n.ljust(24, b"\0") + struct.pack("<Q", v) for n, v in verified)
    for rec, n in items:
        body += rec + spans(n)
    return body + struct.pack("<I", crc32c(body))


log_len = 3 * SPAN + 5
items = [
    (info_record(b"log", 1, 1, 0b11, 42, 3, 1 << 30, 4 * SPAN, log_len, 0, log_len), log_len),
    (info_record(b"pages", 2, 0, 0b1100, 0, 1, 0, 2 * SPAN, 0, 0, 2 * SPAN), 2 * SPAN),
    (info_record(b"obj", 3, 1, 0b10000, 0, 1, 0, 0, 0, 6, 6), 6),
]
write("export_info", "three-regions", info(True, items, (9,), (3,), (1, 2), ((b"pages", 77),)))
write("export_info", "empty", info(False, []))
# A slot committed empty (its object flag set, length 0) beside one never
# committed (no flag).
write("export_info", "slots", info(False, [
    (info_record(b"blank", 3, 1, 0b10000, 0, 2, 0, 0, 0, 0, 0), 0),
    (info_record(b"none", 3, 1, 0, 0, 1, 0, 0, 0, 0, 0), 0),
]))

# The same regions striped over three lanes (version 2, docs/FORMAT.md, E5):
# the lanes' lengths counted stripe by stripe, as the document states it.
def striped(plain, items, lanes, export_id, stripe_log2=18, align_log2=12):
    ends, k = [0] * lanes, 0
    for _, n in items:
        for at in range(0, n, 1 << stripe_log2):
            here = min(n - at, 1 << stripe_log2)
            ends[k % lanes] += -(-here >> align_log2) << align_log2
            k += 1
    head = bytearray(plain[:64])
    struct.pack_into("<H", head, 8, 2)
    head[48:64] = export_id
    section = struct.pack("<HBBI", lanes, stripe_log2, align_log2, 0)
    section += b"".join(struct.pack("<Q", e) for e in ends)
    body = bytes(head) + section + plain[64:-4]
    return body + struct.pack("<I", crc32c(body))


write("export_info", "striped", striped(
    info(True, items, (9,), (3,), (1, 2), ((b"pages", 77),)), items, 3, b"an export's id.."))
write("export_info", "striped-empty", striped(info(False, []), [], 16, bytes(range(1, 17))))

# source_stamp: the source stamp (docs/FORMAT.md, Part IV): a whole copy of
# a clean source, a lossy one, a format-1 source (meta_seq 0, never clean)
# whose other volume slot is blank, and one whose other slot is damaged.
def stamp(clean, other_state, meta_seq, owner, gen, other, losses):
    b = bytearray(192)
    b[0:8] = b"SIOSTAMP"
    struct.pack_into("<HHB", b, 8, 1, 1 if clean else 0, other_state)
    b[16:32] = bytes([7] * 16)
    b[32:48] = bytes([9] * 16)
    struct.pack_into("<QQQQQQQQ", b, 48, meta_seq, owner, gen, other, 3, 2, 2,
                     0xA1A2A3A4A5A6A7A8)
    b[112:128] = (0xB1B2B3B4B5B6B7B8B9BABBBCBDBEBFC0).to_bytes(16, "little")
    struct.pack_into("<IIIIII", b, 128, *losses)
    struct.pack_into("<I", b, 188, crc32c(bytes(b[:188])))
    return bytes(b)


write("source_stamp", "whole", stamp(True, 1, 41, 6, 12, 11, (0,) * 6))
write("source_stamp", "lossy", stamp(True, 1, 41, 6, 12, 11, (1, 2, 3, 4, 5, 0)))
write("source_stamp", "format1", stamp(False, 0, 0, 1, 1, 0, (0,) * 6))
write("source_stamp", "damaged", stamp(False, 2, 9, 3, 5, 0, (0,) * 6))

# shadow_root, shadow_map, shadow_dir: shadow regions (docs/FORMAT.md
# section 22), 4 KiB pages, 300 logical pages over 900 physical ones: two
# map pages (254 and 46 entries) under one directory page.
def sh_entry(version, physical, crc):
    return struct.pack("<QII", version, physical, crc)


def sh_page(magic, version, index, entries):
    b = bytearray(4096)
    b[0:8] = magic
    struct.pack_into("<QII", b, 8, version, index, len(entries))
    for j, e in enumerate(entries):
        b[32 + 16 * j:48 + 16 * j] = e
    return bytes(b)


def sh_root(version, pages, physical, dirs, caller=b"", log_position=None):
    flags = 1 if log_position is not None else 0
    b = struct.pack("<QQIIBBHHH", version, log_position or 0, pages, physical, 12,
                    flags, len(dirs), len(caller), 0)
    return b + b"".join(dirs) + caller


blank = sh_entry(0, 0, 0)
m0 = [blank] * 254
m0[0] = sh_entry(2, 10, 0x1234)
m1 = [blank] * 46
m1[6] = sh_entry(3, 11, 0x5678)
map0 = sh_page(b"SIOSHMAP", 2, 0, m0)
map1 = sh_page(b"SIOSHMAP", 3, 1, m1)
dir0 = sh_page(b"SIOSHDIR", 3, 0, [sh_entry(2, 20, crc32c(map0)), sh_entry(3, 21, crc32c(map1))])
root3 = sh_root(3, 300, 900, [sh_entry(3, 30, crc32c(dir0))], b"caller", 77)
root1 = sh_root(1, 300, 900, [blank])
for name, r in (("first", root1), ("third", root3)):
    write("shadow_root", name + "-own", bytes([0x82]) + r)
    write("shadow_root", name + "-given", bytes([0]) + struct.pack("<Q", 900 * 4096) + r)
# A kind-4 region header payload (byte 0x40: header mode, 4 KiB blocks):
# the fixed part, one extent, the first root.
def sh_header(root, extent, released=False):
    fixed = struct.pack("<QBBBBBBHQ", (3 << 32) | 7, 4, 2 if released else 1, 1, 0, 0, 12, 1, 1)
    fixed += bytes([9] * 16) + struct.pack("<I", len(root)) + bytes(20)
    return fixed + struct.pack("<QQ", *extent) + root


write("shadow_root", "header", bytes([0x40]) + sh_header(root1, (1 << 20, 900 * 4096)))
write("shadow_root", "header-released", bytes([0x40]) + sh_header(root3, (1 << 20, 900 * 4096), True))
geo = struct.pack("<III", 300, 900, 0)
write("shadow_map", "first", geo + bytes([1]) + map0)
write("shadow_map", "last", struct.pack("<III", 300, 900, 1) + bytes([1]) + map1)
write("shadow_dir", "page", bytes([0]) + geo + bytes([1]) + dir0)
# Regions for the walk (sparse: N, pages, the root's version, a u32 per
# directory entry, then (physical, length, bytes) per page given). First 128
# physical pages, 46 logical (one map page): the map page at physical 3
# under the directory page at physical 5.
def sh_region(n, pages, version, picks, given):
    b = struct.pack("<BIIQ", 1, n - 3, pages - 1, version)
    b += b"".join(struct.pack("<I", p) for p in picks)
    for p, page in given:
        b += struct.pack("<IH", p, len(page)) + page
    return b


small_map = sh_page(b"SIOSHMAP", 2, 0, [sh_entry(2, 1, 0)] + [blank] * 45)
small_dir = sh_page(b"SIOSHDIR", 2, 0, [sh_entry(2, 3, crc32c(small_map))])
write("shadow_dir", "region", sh_region(128, 46, 2, [5], [(3, small_map), (5, small_dir)]))
# The same region judged against each slot B (the version's top two bytes
# pick it, the twin flag, the owner and the last writer).
for pick, w in [(1, 1), (2, 0x12), (3, 2), (4, 0), (5, 1), (9, 0x11), (10, 2)]:
    write("shadow_dir", f"region-b{pick}", sh_region(
        128, 46, 2 | pick << 48 | w << 56, [5], [(3, small_map), (5, small_dir)]))
# Then two directory pages: 64,816 logical pages (256 map pages), the
# second directory page at physical 101 naming map page 255 at 100.
big_pages = 254 * 254 + 300
big_map = sh_page(b"SIOSHMAP", 4, 255, [blank] * 5 + [sh_entry(4, 7, 0)] + [blank] * 40)
big_dir = sh_page(b"SIOSHDIR", 4, 1, [blank, sh_entry(4, 100, crc32c(big_map))])
write("shadow_dir", "two-directories", sh_region(
    2 * (big_pages + 256 + 2) + 3, big_pages, 4, [0xFFFFFFFF, 101], [(100, big_map), (101, big_dir)]))

# shadow_open: edits of a whole store's shadow region (its base: slot A
# holds version 4, the root used, slot B version 3). Raw edits are a
# 24-bit offset from slot A, a value and an operation (bit 0: XOR); slot
# edits a 16-bit offset in the slot, a value and an operation, the slot
# resealed after. The slot's payload starts at 128, the root at 80 in it
# (136 bytes: the 80-byte fixed part, the root's 32-byte fixed part, one
# 16-byte directory entry, the 8-byte caller root); directory entry 0's
# physical field is at slot offset 128 + 80 + 32 + 8 = 248.
def so_raw(off, value, xor=True):
    return struct.pack("<I", off)[:3] + bytes([value, 1 if xor else 0])


def so_slot(off, value, xor=True):
    return struct.pack("<HBB", off, value, 1 if xor else 0)


write("shadow_open", "clean", bytes([0]))
write("shadow_open", "torn-a", bytes([0]) + so_raw(128, 0xFF))
write("shadow_open", "torn-b", bytes([0]) + so_raw(4096 + 128, 0xFF))
write("shadow_open", "data-page", bytes([0]) + so_raw(2 * 4096 + 7, 0x01))
write("shadow_open", "root-version", bytes([1]) + so_slot(128 + 80, 0x10, False))
write("shadow_open", "root-twin", bytes([1]) + so_slot(128 + 80 + 25, 0x02))
write("shadow_open", "extent", bytes([2]) + so_slot(128 + 64, 0x10))
write("shadow_open", "dir-entry", bytes([1]) + so_slot(128 + 80 + 32 + 8, 0x01))
write("shadow_open", "both", bytes([3, 0]) + so_slot(128 + 80, 0x01) + so_raw(4096 + 128, 0xFF))
print("seeds written")
