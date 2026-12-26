"""Every type a signature covered by the 1.0 promise names must have a name in
it (docs/API.md, section 20).

Reads rustdoc's JSON of the workspace (nightly) and walks what the store-io
crate's root, `submit`, `observe` and `evidence` export: functions, public
fields and variants, inherent methods, and the methods reached through
`Deref`. Prints each type of our own crates found in a signature and not
exported, unless ALLOWED says why, and each covered enum or literal struct
closed to growth that is not in CLOSED, and each of their variants whose
fields are fixed that is not in FIXED. Exits 1 if there is any. It sees the
build of the system it runs on: run it on Windows and on Linux.

    python dev/tools/api_names.py [--target-dir DIR]
"""
import glob
import json
import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
TARGET = sys.argv[sys.argv.index("--target-dir") + 1] if "--target-dir" in sys.argv else os.path.join(ROOT, "target", "api")

ALIAS = "a bound on the parameter of an alias that fixes it: callers never name it"
BACKEND = "NativePlatform is a name to give the engine crate; what it holds is the backend's"
DEREF = "what a root type derefs to: its methods are covered, its name is not"
ALLOWED = {
    "store_io_core::set::Flag": ALIAS,
    "store_io_platform::Platform": ALIAS,
    "store_io_platform::Queue": ALIAS,
    "store_io_engine::directory::Directory": DEREF,
    "store_io_engine::multi::StoreSet": DEREF,
    "store_io_engine::store::Store": DEREF,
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
}

for old in glob.glob(os.path.join(TARGET, "doc", "store_io*.json")):
    os.remove(old)
env = dict(os.environ, RUSTDOCFLAGS="-Z unstable-options --output-format json", CARGO_TARGET_DIR=TARGET)
subprocess.run(["cargo", "+nightly", "doc", "-q", "--workspace", "--no-deps", "--all-features"], cwd=ROOT, env=env, check=True)
D = os.path.join(TARGET, "doc")
J={}
for f in glob.glob(D+'/*.json'):
    n=os.path.basename(f)[:-5]
    if n.startswith('store_io'): J[n]=json.load(open(f,encoding='utf8'))
idx={}   # canonical path -> (crate,id)
for c,j in J.items():
    for i,p in j['paths'].items():
        if p['crate_id']==0: idx['::'.join(p['path'])]=(c,i)
def item(c,i): return J[c]['index'].get(str(i))
def canon(c,i):
    p=J[c]['paths'].get(str(i)); return '::'.join(p['path']) if p else None
exported={}  # canonical -> public name
queue=[]
unresolved=[]
def export(c,i,name):
    k=canon(c,i)
    it=item(c,i)
    if it is None:
        if k and k in idx: c,i=idx[k]; it=item(c,i)
        else: unresolved.append((name,k)); return
    if k is None: k=f'{c}#{i}'
    if k in exported: return
    exported[k]=name; queue.append((c,i,name))
def walk(c,mid,pre,skip):
    for i in item(c,mid)['inner']['module']['items']:
        it=item(c,i)
        kind=next(iter(it['inner']))
        if it['visibility']!='public': continue
        if kind=='use':
            u=it['inner']['use']
            if u['name'] in skip: continue
            assert not u['is_glob'],u
            export(c,u['id'],pre+u['name'])
        elif kind=='module': walk(c,i,pre+it['name']+'::',skip)
        else: export(c,i,pre+it['name'])
walk('store_io',J['store_io']['root'],'store_io::',{'engine'})
used={}
def types(c,x,where):
    """every resolved path in a JSON fragment"""
    if isinstance(x,dict):
        for key in ('resolved_path','trait'):
            v=x.get(key)
            if isinstance(v,dict) and 'id' in v and 'path' in v: note(c,v,where)
        for k,v in x.items():
            if k in('docs','attrs','links','span'): continue
            types(c,v,where)
    elif isinstance(x,list):
        for v in x: types(c,v,where)
def note(c,v,where):
    k=canon(c,v['id'])
    if k is None: k='<private> '+v['path']
    used.setdefault(k,set()).add(where)
seen=set()
IGN={'Debug','Clone','Copy','PartialEq','Eq','Hash','Ord','PartialOrd','StructuralPartialEq'}
while queue:
    c,i,name=queue.pop()
    if (c,i) in seen: continue
    seen.add((c,i)); it=item(c,i); kind,inn=next(iter(it['inner'].items()))
    if kind in('function','constant','static'): types(c,inn,name); continue
    if kind=='type_alias':
        types(c,inn['type'],name)
        t=inn['type'].get('resolved_path')
        if t:
            k=canon(c,t['id'])
            if k in idx and k not in exported: exported[k]=name; queue.append((*idx[k],name))
        continue
    if kind=='trait':
        types(c,inn['bounds'],name); types(c,inn['generics'],name)
        for m in inn['items']: types(c,item(c,m)['inner'],name+'::'+str(item(c,m)['name']))
        continue
    if kind=='struct':
        ks=inn['kind']
        fl=ks['plain']['fields'] if isinstance(ks,dict) and 'plain' in ks else [f for f in ks['tuple'] if f is not None] if isinstance(ks,dict) else []
        for f in fl:
            ff=item(c,f)
            if ff and ff['visibility']=='public': types(c,ff['inner'],name+'.'+str(ff['name']))
    if kind=='enum':
        for v in inn['variants']:
            vk=item(c,v)['inner']['variant']['kind']
            ids=(vk.get('tuple') or vk.get('struct',{}).get('fields') or []) if isinstance(vk,dict) else []
            for f in ids:
                if f is not None: types(c,item(c,f)['inner'],name+'::'+item(c,v)['name'])
    types(c,inn.get('generics',{}),name)
    for im in inn.get('impls',[]):
        x=item(c,im)
        if not x: continue
        x=x['inner']['impl']
        if x['is_synthetic'] or x['blanket_impl']: continue
        if x['trait'] is None:
            for m in x['items']:
                mi=item(c,m)
                if mi['visibility']=='public': types(c,mi['inner'],name+'::'+mi['name'])
        else:
            t=x['trait']['path'].split('::')[-1]
            if t in IGN: continue
            types(c,x['trait'].get('args'),f'impl {t} for {name}')
            for m in x['items']:
                mi=item(c,m)
                if 'assoc_type' in mi['inner']:
                    types(c,mi['inner'],f'<{name} as {t}>::{mi["name"]}')
                    if t=='Deref':
                        r=mi['inner']['assoc_type']['type'].get('resolved_path')
                        k=canon(c,r['id']) if r else None
                        if k in idx and k not in exported: exported['deref '+k]=name; queue.append((*idx[k],name+'(Deref)'))
bad = len(unresolved)
for name, k in unresolved:
    print("not found:", name, k)
for k, where in sorted(used.items()):
    if not k.startswith(("store_io", "<")) or k in exported or k in ALLOWED:
        continue
    if all(w.startswith("<store_io::NativePlatform as") for w in where):
        continue  # BACKEND
    bad += 1
    print("no public name:", k)
    for w in sorted(where)[:8]:
        print("    in", w)
fixed = set()
for c, i in sorted(seen):
    it = item(c, i)
    kind, inn = next(iter(it["inner"].items()))
    name = exported.get(canon(c, i))
    if kind not in ("enum", "struct") or name is None:
        continue
    if kind == "enum":
        for v in inn["variants"]:
            x = item(c, v)
            if x["inner"]["variant"]["kind"] != "plain" and "non_exhaustive" not in json.dumps(x["attrs"]):
                fixed.add(name + "::" + x["name"])
    if "non_exhaustive" in json.dumps(it["attrs"]) or name in CLOSED:
        continue
    ks = inn.get("kind")
    literal = isinstance(ks, dict) and (
        ("plain" in ks and not ks["plain"]["has_stripped_fields"]) or ("tuple" in ks and all(ks["tuple"])))
    if kind == "enum" or literal:
        bad += 1
        print("closed to growth:", name)
for v in sorted(fixed - set(FIXED)):
    bad += 1
    print("fixed fields:", v)
for v in sorted(set(FIXED) - fixed):
    bad += 1
    print("in FIXED, and is not:", v)
print(f"{len(exported)} items exported, {bad} bad")
sys.exit(1 if bad else 0)
