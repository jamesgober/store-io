#!/usr/bin/env python3
"""What the library's own code never does, checked in its sources.

- No timed wait and no timer: a wait ends with what it waits for. A caller
  who wants a limit watches `Store::oldest_outstanding`.
- No environment variable: what decides durability is an argument the caller
  gave, and the report says it.
- No call that shows a file longer than what was written to it, and no flush
  that leaves out the device.

Looked at: every source of the published crates but the simulator and the
conformance suite, without comments, strings and test code (an item under
`#[cfg(test)]` or `#[cfg(all(test, ..))]`, and a module file declared so).
What is allowed all the same is in ALLOWED, with its reason and how often.

Usage: python3 dev/tools/rules.py [--self-test]
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
SKIP = {"store-io-sim", "store-io-conformance"}
RULES = [
    ("a timed wait", r"(?<!self\.)(?<!\bfn )\b(sleep|sleep_ms|sleep_until|nanosleep|clock_nanosleep|usleep|Sleep|SleepEx"
                     r"|park_timeout\w*|wait_timeout\w*|recv_timeout|recv_deadline)\s*\("),
    ("a timer", r"\b(timerfd_\w+|timer_create|setitimer|SetTimer|\w*WaitableTimer\w*"
                r"|\w*ThreadpoolTimer\w*|IORING_OP_(LINK_)?TIMEOUT)\b"),
    ("the environment", r"\b(env\s*::\s*(var|vars|var_os|vars_os|set_var|remove_var)"
                        r"|option_env\s*!|getenv|GetEnvironmentVariable\w*)\b"),
    ("a file end without data", r"\b(SetFileValidData|FileValidDataLengthInformation)\b"),
    ("a flush that leaves out the device", r"\b(FLUSH_FLAGS_NO_SYNC|FLUSH_FLAGS_FILE_DATA_ONLY)\b"),
]
# (file, the call, how often): why.
ALLOWED = {
    ("crates/store-io-engine/src/directory.rs", "sleep", 1):
        "a remove that meets a replace of another process: 50 looks at most, "
        "a millisecond apart; nothing tells it when the other is done",
    ("crates/store-io-posix/src/pool.rs", "sleep", 1):
        "a spin lock's holder with a lower priority gets to run",
}
TEST = re.compile(r"#\[cfg\((?:test\)|all\(test\b)")


def blank(m):
    return re.sub(r"[^\n]", " ", m.group(0))


# Comments (nested ones do not occur here), raw strings, strings, characters.
TOKENS = re.compile(r'//[^\n]*|/\*.*?\*/|b?r(#*)".*?"\1|b?"(?:\\.|[^"\\])*"'
                    r"|b?'(?:\\[^\n]+?|[^'\\\n])'", re.S)


def plain(text):
    """The text with comments, strings and test items blanked, and the names
    of the module files declared under a test attribute."""
    s = TOKENS.sub(blank, text)
    test_mods = []
    while m := TEST.search(s):
        # The item: to its `;`, or to the end of its first block, whichever
        # comes first outside brackets.
        i, depth = s.index("]", m.start()) + 1, 0
        while i < len(s):
            c = s[i]
            if c in "([{":
                depth += 1
            elif c in ")]}":
                depth -= 1
                if depth == 0 and c == "}":
                    break
            elif c in ";," and depth == 0:
                break
            i += 1
        item = s[m.start():i + 1]
        if d := re.search(r"\bmod\s+(\w+)\s*;", item):
            test_mods.append(d.group(1))
        s = s[:m.start()] + re.sub(r"[^\n]", " ", item) + s[i + 1:]
    return s, test_mods


def found(text):
    """(line, rule, the call) of each thing not allowed in a source."""
    s, _ = plain(text)
    for what, pattern in RULES:
        for m in re.finditer(pattern, s):
            yield s.count("\n", 0, m.start()) + 1, what, re.split(r"[\s(]", m.group(0))[0]


def sources():
    roots = [os.path.join(ROOT, "src")]
    crates = os.path.join(ROOT, "crates")
    roots += [os.path.join(crates, c, "src") for c in sorted(os.listdir(crates)) if c not in SKIP]
    texts, tests = {}, set()
    for top in roots:
        for d, _, names in os.walk(top):
            for n in sorted(names):
                if n.endswith(".rs"):
                    path = os.path.join(d, n)
                    with open(path, encoding="utf-8") as f:
                        texts[path] = f.read()
                    base = d if n in ("lib.rs", "main.rs", "mod.rs") else path[:-3]
                    for m in plain(texts[path])[1]:
                        tests |= {os.path.join(base, m + ".rs"), os.path.join(base, m, "mod.rs")}
    return {os.path.relpath(p, ROOT).replace(os.sep, "/"): t
            for p, t in texts.items() if p not in tests}


# The words of a report's JSON text (`to_json`): a promise, so each is listed
# in docs/API.md.
JSON_SRC = ("crates/store-io-core/src/json.rs", "crates/store-io-engine/src/json.rs",
            "crates/store-io-format/src/meta.rs")


# Words in the sources that no release has written or will write: the names
# behind them go in 1.0.
UNWRITTEN = {"known-bug"}


def unlisted():
    """(file, word) of each word a report can hold that the API reference's
    section on it does not name."""
    with open(os.path.join(ROOT, "docs", "API.md"), encoding="utf-8") as f:
        doc = f.read().split("### The report as JSON", 1)[1].split("\n## ", 1)[0]
    named = set()
    for w in re.findall(r"`([^`\n]+)`", doc):
        named |= {w, *w.split(".")}
    for path in JSON_SRC:
        with open(os.path.join(ROOT, path), encoding="utf-8") as f:
            text = f.read().split("#[cfg(test)]\nmod tests", 1)[0].split("#[cfg(test)]\n#[allow", 1)[0]
        if path.endswith("meta.rs"):
            text = text.split("fn word(", 1)[1].split("\n    }\n", 1)[0]
        text = re.sub(r"//[^\n]*|env!\([^)]*\)", "", text)
        words = set(re.findall(r'"([a-z][a-z0-9_.-]*)"', text))
        if not words:
            yield path, "(no words found: this check reads nothing)"
        for w in sorted(words - named - UNWRITTEN):
            yield path, w


def self_test():
    bad = ["fn f() { std::thread::sleep(D); }", "let g = c.wait_timeout_while(g, D, |x| *x);",
           "let v = std::env::var_os(\"X\");", "unsafe { SetFileValidData(h, n) };",
           "#[cfg(test)]\nmod tests { fn t() {} }\nfn f() { park_timeout(D) }",
           "#[cfg(test)]\nuse x::y;\nfn f() { rx.recv_timeout(D) }",
           "let a = '\"'; sleep(D); let b = '\"';", "NtFlush(h, FLUSH_FLAGS_NO_SYNC)",
           "sqe.op = IORING_OP_TIMEOUT;", "#[cfg(not(test))]\nfn f() { sleep(D) }"]
    good = ["// thread::sleep(D)\nfn f() {}", "let s = \"env::var(X)\";", "let r = r#\"sleep(1)\"#;",
            "#[cfg(test)]\nmod tests { fn t() { sleep(D); if a { b(); } sleep(D) } }",
            "#[cfg(all(test, not(loom)))]\nfn t() { sleep(D) }", "/* sleep(D) */",
            "let t = platform.sleep_clock();", "fn sleep(&self) {}",
            "self.sleep(st, need, bed);", "g = c.wait(g);", "env!(\"CARGO_PKG_VERSION\")"]
    wrong = [t for t in bad if not list(found(t))] + [t for t in good if list(found(t))]
    for t in wrong:
        print(f"wrong: {t!r}")
    return wrong


def main():
    if self_test():
        sys.exit(1)
    if sys.argv[1:] == ["--self-test"]:
        return
    texts = sources()
    left = {(f, call): n for (f, call, n) in ALLOWED}
    bad = 0
    for f, text in texts.items():
        for line, what, call in found(text):
            if left.get((f, call), 0) > 0:
                left[(f, call)] -= 1
                continue
            print(f"{f}:{line}: {what}: {call}")
            bad += 1
    for (f, call), n in left.items():
        if n:
            print(f"{f}: {call} is allowed {n} time(s) more than it is there")
            bad += 1
    for f, w in unlisted():
        print(f"{f}: {w}: not in docs/API.md, The report as JSON")
        bad += 1
    print(f"{len(texts)} files, {bad} bad")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
