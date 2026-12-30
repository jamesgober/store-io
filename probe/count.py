#!/usr/bin/env python3
"""Counts what one commit of n pages costs, per system; run as root.
usage: count.py <batchprobe> <mount> <block device name>"""
import collections, os, re, shutil, subprocess, sys
BIN, MNT, DEV = sys.argv[1:4]
TR = next((p for p in ("/sys/kernel/tracing", "/sys/kernel/debug/tracing") if os.path.isdir(p + "/events/block")), None)
def rd(p): return open(p).read()
def stat(): return [int(x) for x in rd(f"/sys/block/{DEV}/stat").split()]
def cpu():
    f = [int(x) for x in rd("/proc/stat").split("\n")[0].split()[1:9]]
    return sum(f) - f[3] - f[4]
def ctxt(): return int(re.search(r"^ctxt (\d+)", rd("/proc/stat"), re.M)[1])
def own(pid):
    n = 0
    for t in os.listdir(f"/proc/{pid}/task"):
        n += sum(int(x) for x in re.findall(r"ctxt_switches:\s+(\d+)", rd(f"/proc/{pid}/task/{t}/status")))
    return n
maj, mnr = map(int, rd(f"/sys/block/{DEV}/dev").split(":")); DEVT = (maj << 20) | mnr
HIST = {"block/block_unplug": "hist:keys=nr_rq", "block/block_rq_issue": f"hist:keys=bytes if dev=={DEVT}",
        "block/block_bio_queue": f"hist:keys=nr_sector if dev=={DEVT}"}
def trig(ev, on):
    p = f"{TR}/events/{ev}/trigger"
    try: open(p, "w").write(("" if on else "!") + HIST[ev])
    except OSError as e: print("COUNT note: trigger", ev, on, e)
def hist(ev):
    return [(int(k), int(c)) for k, c in re.findall(r"\{ \w+:\s+(\d+)\s*\} hitcount:\s+(\d+)", rd(f"{TR}/events/{ev}/hist"))]
def clean():
    shutil.rmtree(MNT + "/probe-store", ignore_errors=True)
    for f in os.listdir(MNT):
        if f.startswith("probe"):
            p = MNT + "/" + f; shutil.rmtree(p) if os.path.isdir(p) else os.remove(p)
def run(args, commits, trace):
    clean(); log = "/tmp/probe.strace"
    cmd = [BIN, MNT, args[0], args[1], str(commits), *args[2:]]
    if trace: cmd = ["strace", "-f", "-o", log, *cmd]
    p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    assert p.stdout.readline().strip() == "READY"
    if not trace:
        if TR: [trig(e, True) for e in HIST]
        a, c, x, o = stat(), cpu(), ctxt(), own(p.pid)
    p.stdin.write("\n"); p.stdin.flush(); done = p.stdout.readline().strip()
    out = None
    if not trace:
        b = stat(); d = [y - z for y, z in zip(b, a)]
        out = dict(done=done, writes=d[4] / commits, merged=d[5] / commits, kib=d[6] / 2 / commits,
                   depth=d[10] / max(d[9], 1), flushes=(d[15] / commits if len(d) > 15 else -1),
                   cpu_us=(cpu() - c) * 10000 / commits, switches=(ctxt() - x) / commits, own=(own(p.pid) - o) / commits)
        if TR: out["hist"] = {e.split("/")[1]: [(k, round(v / commits, 2)) for k, v in hist(e)] for e in HIST}; [trig(e, False) for e in HIST]
    p.stdin.write("\n"); p.stdin.close(); assert p.wait() == 0
    if trace:
        t = open(log, errors="replace").read(); t = t[t.index('"READY'):]; t = t[:t.index('"DONE')]
        calls = collections.Counter(re.findall(r"^\d+ +(\w+)\(", t, re.M))
        ent = collections.Counter(re.findall(r"io_uring_enter\(\d+, (\d+), (\d+)", t))
        out = dict(calls={k: round(v / commits, 2) for k, v in calls.most_common() if v >= commits / 10},
                   enter={f"submit {a} wait {b}": round(v / commits, 2) for (a, b), v in ent.most_common(12)})
    return out
for n in ("16", "64", "256"):
    for s in (["store"], ["store", "16"], ["store", "256"], ["fsys"], ["raw"]):
        name = s[0] + (f"-qd{s[1]}" if len(s) > 1 else ""); args = [s[0], n, *s[1:]]
        for r in range(3): print("COUNT", DEV, n, name, "plain", run(args, 400, False), flush=True)
        print("COUNT", DEV, n, name, "strace", run(args, 50, True), flush=True)
clean()
