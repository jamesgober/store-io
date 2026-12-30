"""What the 1.0 promise covers (docs/API.md, section 20), as the compiler
sees it: every item the store-io crate exports without the feature `engine`,
with its signature, for Windows, Linux and macOS, in dev/api.txt.

Reads rustdoc's JSON of the workspace (nightly, with the three targets
installed) and walks what the crate's root, `submit`, `observe` and
`evidence` export: functions, public fields and variants, methods, and
traits. Exits 1 if

- the listing and dev/api.txt differ: a change of the API is written down
  (`--write`) in the commit that makes it;
- a signature names a type of ours that has no public name in the crate and
  is not in ALLOWED;
- an enum or a literal struct is closed to growth and not in CLOSED, or a
  variant's fields are fixed and it is not in FIXED;
- a method takes a platform, which only the feature `engine` can name;
- a public method of the engine's Store, StoreSet or Directory has no
  method of that name on the crate's own type.

    python dev/tools/api_names.py [--write] [--toolchain NAME] [--target-dir DIR]
"""
import glob
import json
import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def arg(name, default):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default


OUT = arg("--target-dir", os.path.join(ROOT, "target", "api"))
TOOLCHAIN = arg("--toolchain", "nightly")
RUSTC = "64a965e90"  # what nightly-2026-05-12 is, as CI has it
LIST = os.path.join(ROOT, "dev", "api.txt")
TARGETS = {
    "windows": "x86_64-pc-windows-msvc",
    "linux": "x86_64-unknown-linux-gnu",
    "macos": "aarch64-apple-darwin",
}

ALIAS = "a bound on the parameter of an alias that fixes it: callers never name it"
NATIVE = "the backend an alias is fixed to: callers never name it"
ALLOWED = {
    "store_io_core::set::Flag": ALIAS,
    "store_io_platform::Platform": ALIAS,
    "store_io_platform::Queue": ALIAS,
    "store_io_win::platform::WinPlatform": NATIVE,
    "store_io_posix::platform::PosixPlatform": NATIVE,
    "store_io_posix::mac_platform::PosixPlatform": NATIVE,
}
# Closed on purpose: docs/API.md, section 20, says why each never grows.
CLOSED = {
    "store_io::ScanItem", "store_io::evidence::Tri",
    "store_io::CertId", "store_io::OsError", "store_io::ByteRange",
}
# A variant whose fields are all it will ever have; what comes later goes into
# the struct that carries it, or into a new variant.
CTX = "its ctx or first can grow"
HELD = "the struct that carries it can grow"
ONE = "one value, whose type says it all"
FIXED = {
    "store_io::Error::Corruption": CTX,
    "store_io::Error::DurabilityUnknown": CTX,
    "store_io::Error::Io": CTX,
    "store_io::Error::NoSpace": CTX,
    "store_io::Error::NotWritten": CTX,
    "store_io::Error::Poisoned": CTX,
    "store_io::Healed::Page": ONE,
    "store_io::HealthUnread::CannotAsk": ONE,
    "store_io::HealthUnread::Failed": ONE,
    "store_io::NodePlacement::Failed": HELD,
    "store_io::NodePlacement::Placed": HELD,
    "store_io::ReceiptLabel::Attested": ONE,
    "store_io::ReceiptLabel::Certified": ONE,
    "store_io::ReceiptLabel::Overridden": ONE,
    "store_io::ReserveTag::Caller": ONE,
    "store_io::ScanItem::Data": "a range's bytes and where they start",
    "store_io::ShadowLoss::Lost": HELD,
    "store_io::ShadowLoss::PossiblyLost": HELD,
    "store_io::SinkError::Io": ONE,
    "store_io::SinkError::Other": ONE,
    "store_io::Unavailable::ContainerShort": HELD,
    "store_io::evidence::DeviceNode::Linux": HELD,
    "store_io::evidence::DeviceNode::Mac": HELD,
    "store_io::evidence::DeviceNode::Sim": HELD,
    "store_io::evidence::DeviceNode::Windows": HELD,
    "store_io::submit::Done::Read": HELD,
    "store_io::submit::Done::Synced": ONE,
    "store_io::submit::Done::Written": ONE,
    "store_io::evidence::SyncProgram::Found": ONE,
}
# The crate's own types over an engine type: each forwards every method.
WRAPS = {
    "store_io_engine::store::Store": "store_io::Store",
    "store_io_engine::multi::StoreSet": "store_io::StoreSet",
    "store_io_engine::directory::Directory": "store_io::Directory",
}
# Compiler-made impls a caller can rely on.
AUTO = {"Send", "Sync", "Unpin"}
SKIP_IMPL = {"StructuralPartialEq", "Freeze", "UnsafeUnpin", "UnwindSafe", "RefUnwindSafe"}


def inner(it):
    return next(iter(it["inner"].items()))


def open_ended(it):
    return "non_exhaustive" in json.dumps(it["attrs"])


class Api:
    """One target's build."""

    def __init__(self, target):
        env = dict(os.environ, CARGO_TARGET_DIR=OUT,
                   RUSTDOCFLAGS="-Z unstable-options --output-format json")
        docs = os.path.join(OUT, target, "doc")
        for old in glob.glob(os.path.join(docs, "store_io*.json")):
            os.remove(old)
        subprocess.run(
            ["cargo", "+" + TOOLCHAIN, "doc", "-q", "--workspace", "--lib", "--no-deps",
             "--features", "store-io/observe", "--target", target],
            cwd=ROOT, env=env, check=True)
        self.j = {}
        for f in glob.glob(os.path.join(docs, "store_io*.json")):
            with open(f, encoding="utf8") as h:
                self.j[os.path.basename(f)[:-5]] = json.load(h)
        self.where = {}  # canonical path -> (crate, id)
        for c, j in self.j.items():
            for i, p in j["paths"].items():
                if p["crate_id"] == 0:
                    self.where["::".join(p["path"])] = (c, i)
        self.names = {}  # canonical path -> public name
        self.used = {}  # canonical path -> where a signature names it
        self.lines, self.bad, self.fixed, self.methods = set(), [], set(), {}
        queue = []
        self.exports(self.j["store_io"]["root"], "store_io::", queue)
        # Every name first, so that a signature is written with public ones.
        seen = set()
        for c, i, name in queue:
            self.alias_name(c, i, name)
        for c, i, name in queue:
            it = self.item(c, i)
            kind, inn = inner(it)
            self.one(c, it, name)
            t = inn["type"].get("resolved_path") if kind == "type_alias" else None
            k = self.canon(c, t["id"]) if t else None
            if k in self.where and k not in seen and self.names.get(k) == name:
                seen.add(k)
                self.one(*self.at(k), name)
        self.check()

    def item(self, c, i):
        return self.j[c]["index"].get(str(i))

    def at(self, k):
        c, i = self.where[k]
        return c, self.item(c, i)

    def canon(self, c, i):
        p = self.j[c]["paths"].get(str(i))
        return "::".join(p["path"]) if p else None

    def exports(self, module, pre, queue):
        for i in self.item("store_io", module)["inner"]["module"]["items"]:
            it = self.item("store_io", i)
            kind, inn = inner(it)
            if it["visibility"] != "public":
                continue
            if kind == "module":
                self.exports(i, pre + it["name"] + "::", queue)
                continue
            c, name = "store_io", pre + (inn["name"] if kind == "use" else it["name"])
            if kind == "use":
                assert not inn["is_glob"], name
                i = inn["id"]
            k = self.canon(c, i)
            if self.item(c, i) is None:
                if k not in self.where:
                    self.bad.append(f"not found: {name} ({k})")
                    continue
                c, i = self.where[k]
            if k in self.names:
                self.lines.add(f"use {name} = {self.names[k]}")
                continue
            self.names[k] = name
            queue.append((c, i, name))

    def alias_name(self, c, i, name):
        kind, inn = inner(self.item(c, i))
        t = inn["type"].get("resolved_path") if kind == "type_alias" else None
        if t and self.canon(c, t["id"]) in self.where:
            self.names.setdefault(self.canon(c, t["id"]), name)

    # --- one item ---------------------------------------------------------

    def one(self, c, it, name):
        kind, inn = inner(it)
        show = lambda t, w=name: self.show(c, t, w)
        if kind == "function":
            self.lines.add(self.fn(c, it, name))
        elif kind in ("constant", "static"):
            self.lines.add(f"const {name}: {show(inn['type'])}")
        elif kind == "type_alias":
            self.lines.add(f"type {name}{self.generics(c, inn['generics'], name)} = {show(inn['type'])}")
        elif kind == "trait":
            bounds = " + ".join(self.bound(c, b, name) for b in inn["bounds"])
            self.lines.add(f"trait {name}{self.generics(c, inn['generics'], name)}: {bounds}")
            for m in inn["items"]:
                mi = self.item(c, m)
                has = mi["inner"].get("function", {}).get("has_body")
                self.lines.add(self.fn(c, mi, f"{name}::{mi['name']}") + ("  (has a default)" if has else "  (required)"))
        elif kind in ("struct", "enum"):
            self.type(c, it, kind, inn, name)
        else:
            self.bad.append(f"no way to list {name}: {kind}")

    def type(self, c, it, kind, inn, name):
        opened = open_ended(it)
        self.lines.add(f"{kind} {name}{self.generics(c, inn['generics'], name)}" + ("  (can grow)" if opened else ""))
        literal = False
        if kind == "struct":
            ks = inn["kind"]
            if isinstance(ks, dict):
                ids = ks["plain"]["fields"] if "plain" in ks else [f for f in ks["tuple"] if f is not None]
                literal = not ks["plain"]["has_stripped_fields"] if "plain" in ks else all(ks["tuple"])
                for f in ids:
                    f = self.item(c, f)
                    if f and f["visibility"] == "public":
                        self.lines.add(f"{name}.{f['name']}: {self.show(c, f['inner']['struct_field'], name + '.' + f['name'])}")
        else:
            for v in inn["variants"]:
                v = self.item(c, v)
                full, vk = f"{name}::{v['name']}", v["inner"]["variant"]["kind"]
                body = ""
                if vk != "plain":
                    if not open_ended(v):
                        self.fixed.add(full)
                    ids = vk["tuple"] if "tuple" in vk else vk["struct"]["fields"]
                    fs = [self.item(c, f) for f in ids if f is not None]
                    ts = [self.show(c, f["inner"]["struct_field"], full) for f in fs]
                    body = "(" + ", ".join(ts) + ")" if "tuple" in vk else (
                        " { " + ", ".join(f"{f['name']}: {t}" for f, t in zip(fs, ts)) + " }")
                self.lines.add(full + body + ("  (can grow)" if vk != "plain" and open_ended(v) else ""))
        if not opened and (kind == "enum" or literal) and name not in CLOSED:
            self.bad.append(f"closed to growth: {name}")
        for im in inn["impls"]:
            im = self.item(c, im)
            if im:
                self.impl(c, im["inner"]["impl"], name)

    def impl(self, c, x, name):
        if x["trait"] is None:
            # Methods of one instance alone (`MissingSet<Reason>`, say).
            args = (x["for"]["resolved_path"].get("args") or {}).get("angle_bracketed", {}).get("args", [])
            only = any("generic" not in a["type"] for a in args if "type" in a)
            on = f"  (on {self.show(c, x['for'], name)})" if only else ""
            for m in x["items"]:
                mi = self.item(c, m)
                if mi["visibility"] != "public":
                    continue
                if "function" in mi["inner"]:
                    self.methods.setdefault(name, set()).add(mi["name"])
                    self.lines.add(self.fn(c, mi, f"{name}::{mi['name']}") + on)
                    f = mi["inner"]["function"]
                    if self.bare(c, f["sig"], self.platforms(c, x["generics"]) | self.platforms(c, f["generics"])):
                        self.bad.append(f"takes a platform, which no caller can name: {name}::{mi['name']}")
                else:
                    self.lines.add(f"const {name}::{mi['name']}: {self.show(c, mi['inner']['assoc_const']['type'], name)}")
            return
        t = x["trait"]["path"].split("::")[-1]
        if x["blanket_impl"] or t in SKIP_IMPL or (x["is_synthetic"] and t not in AUTO):
            return
        where = f"impl {t} for {name}"
        args = self.args(c, x["trait"].get("args"), where)
        self.lines.add(f"impl {'!' if x['is_negative'] else ''}{t}{args} for {self.show(c, x['for'], where)}"
                       + self.wheres(c, x["generics"], where))
        if t == "Deref":
            self.bad.append(f"a Deref: {name}: every method it reaches is in the promise")
        for m in x["items"]:
            mi = self.item(c, m)
            if "assoc_type" in mi["inner"]:
                at = f"<{name} as {t}>::{mi['name']}"
                self.lines.add(f"type {at} = {self.show(c, mi['inner']['assoc_type']['type'], at)}")

    def platforms(self, c, g):
        """The parameters `g` bounds by the platform layer's own trait."""
        named = lambda k: any(self.canon(c, b["trait_bound"]["trait"]["id"]) == "store_io_platform::Platform"
                              for b in k.get("bounds", []) if "trait_bound" in b)
        return {p["name"] for p in g["params"] if named(p["kind"].get("type", {}))}

    def bare(self, c, t, params):
        """Whether `t` uses one of `params` outside a type of ours."""
        if isinstance(t, list):
            return any(self.bare(c, x, params) for x in t)
        if not isinstance(t, dict):
            return False
        if t.get("generic") in params and isinstance(t["generic"], str):
            return True
        p = t.get("resolved_path")
        if p and (self.canon(c, p["id"]) or "").startswith("store_io"):
            return False
        return any(self.bare(c, x, params) for x in t.values())

    # --- signatures, as text ----------------------------------------------

    def fn(self, c, it, name):
        f = it["inner"]["function"]
        sig, h = f["sig"], f["header"]
        ins = ", ".join(f"{a}: {self.show(c, t, name)}" for a, t in sig["inputs"])
        out = f" -> {self.show(c, sig['output'], name)}" if sig["output"] else ""
        pre = "".join(k + " " for k in ("const", "async", "unsafe") if h.get("is_" + k))
        return f"{pre}fn {name}{self.generics(c, f['generics'], name)}({ins}){out}{self.wheres(c, f['generics'], name)}"

    def generics(self, c, g, w):
        ps = []
        for p in g["params"]:
            kind, k = next(iter(p["kind"].items()))
            if kind == "type":
                if k.get("is_synthetic"):
                    continue
                b = " + ".join(self.bound(c, x, w) for x in k["bounds"])
                ps.append(p["name"] + (": " + b if b else ""))
            else:
                ps.append(p["name"])
        return f"<{', '.join(ps)}>" if ps else ""

    def wheres(self, c, g, w):
        out = []
        for p in g["where_predicates"]:
            b = p.get("bound_predicate")
            if b:
                out.append(f"{self.show(c, b['type'], w)}: " + " + ".join(self.bound(c, x, w) for x in b["bounds"]))
            else:
                out.append(json.dumps(p, sort_keys=True))
        return " where " + ", ".join(out) if out else ""

    def bound(self, c, b, w):
        if "trait_bound" in b:
            m = {"none": "", "maybe": "?", "maybe_const": "~const "}[b["trait_bound"]["modifier"]]
            return m + self.path(c, b["trait_bound"]["trait"], w)
        return b.get("outlives") or json.dumps(b, sort_keys=True)

    def path(self, c, p, w):
        k = self.canon(c, p["id"]) or "<private> " + p["path"]
        self.used.setdefault(k, set()).add(w)
        shown = "<native>" if ALLOWED.get(k) == NATIVE else self.names.get(k, k)
        return shown + self.args(c, p.get("args"), w)

    def args(self, c, a, w):
        if not a:
            return ""
        if "parenthesized" in a:
            a = a["parenthesized"]
            out = f" -> {self.show(c, a['output'], w)}" if a["output"] else ""
            return "(" + ", ".join(self.show(c, t, w) for t in a["inputs"]) + ")" + out
        out = []
        for x in a["angle_bracketed"]["args"]:
            if x == "infer":
                out.append("_")
            elif "type" in x:
                out.append(self.show(c, x["type"], w))
            else:
                out.append(x["lifetime"] if "lifetime" in x else x["const"]["expr"])
        for x in a["angle_bracketed"]["constraints"]:
            b = x["binding"]
            out.append(x["name"] + (" = " + self.show(c, b["equality"]["type"], w) if "equality" in b
                                    else ": " + " + ".join(self.bound(c, y, w) for y in b["constraint"])))
        return f"<{', '.join(out)}>" if out else ""

    def show(self, c, t, w):
        if t == "infer":
            return "_"
        kind, x = next(iter(t.items()))
        if kind in ("primitive", "generic"):
            return x
        if kind == "resolved_path":
            return self.path(c, x, w)
        if kind == "borrowed_ref":
            life = x["lifetime"] + " " if x["lifetime"] else ""
            return f"&{life}{'mut ' if x['is_mutable'] else ''}{self.show(c, x['type'], w)}"
        if kind == "raw_pointer":
            return f"*{'mut' if x['is_mutable'] else 'const'} {self.show(c, x['type'], w)}"
        if kind == "slice":
            return f"[{self.show(c, x, w)}]"
        if kind == "array":
            return f"[{self.show(c, x['type'], w)}; {x['len']}]"
        if kind == "tuple":
            return "(" + ", ".join(self.show(c, y, w) for y in x) + ")"
        if kind == "impl_trait":
            return "impl " + " + ".join(self.bound(c, b, w) for b in x)
        if kind == "dyn_trait":
            ts = [self.path(c, y["trait"], w) for y in x["traits"]] + ([x["lifetime"]] if x["lifetime"] else [])
            return "dyn " + " + ".join(ts)
        if kind == "qualified_path":
            tr = self.path(c, x["trait"], w) if x["trait"] else "_"
            return f"<{self.show(c, x['self_type'], w)} as {tr}>::{x['name']}{self.args(c, x['args'], w)}"
        raise SystemExit(f"no way to write a {kind} (in {w}): {x}")

    # --- the rules ---------------------------------------------------------

    def check(self):
        for k, w in sorted(self.used.items()):
            if k.startswith(("store_io", "<")) and k not in self.names and k not in ALLOWED:
                self.bad.append(f"no public name: {k} (in {', '.join(sorted(w)[:4])})")
        self.bad += [f"fixed fields: {v}" for v in sorted(self.fixed - set(FIXED))]
        self.bad += [f"in FIXED, and is not: {v}" for v in sorted(set(FIXED) - self.fixed)]
        for k, name in WRAPS.items():
            c, it = self.at(k)
            for im in it["inner"]["struct"]["impls"]:
                im = self.item(c, im)["inner"]["impl"]
                for m in (self.item(c, i) for i in im["items"] if im["trait"] is None):
                    if m["visibility"] == "public" and m["name"] not in self.methods[name]:
                        self.bad.append(f"not on {name}: {k}::{m['name']}")


if RUSTC not in subprocess.check_output(["rustc", "+" + TOOLCHAIN, "-V"], text=True):
    print(f"note: {TOOLCHAIN} is not the nightly CI compares with ({RUSTC}): a difference may be the compiler's")
apis = {os_: Api(t) for os_, t in TARGETS.items()}
listing = []
for line in sorted(set().union(*(a.lines for a in apis.values()))):
    on = [o for o, a in apis.items() if line in a.lines]
    listing.append(line + ("" if len(on) == len(apis) else f"  [{', '.join(on)} only]"))
bad = sorted({b for a in apis.values() for b in a.bad})
for b in bad:
    print(b)
text = "\n".join(listing) + "\n"
if "--write" in sys.argv:
    with open(LIST, "w", encoding="utf8", newline="\n") as h:
        h.write(text)
else:
    try:
        with open(LIST, encoding="utf8") as h:
            was = h.read().splitlines()
    except FileNotFoundError:
        was = []
    old, new = set(was), set(listing)
    for line in sorted(old - new):
        print("- " + line)
    for line in sorted(new - old):
        print("+ " + line)
    if old != new:
        bad.append("dev/api.txt")
        print("dev/api.txt is not this API: if the change is meant, run with --write and commit it")
print(f"{len(listing)} lines, {len(bad)} bad")
sys.exit(1 if bad else 0)
