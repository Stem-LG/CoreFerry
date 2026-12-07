#!/usr/bin/env python3
"""Writes the licences of every crate built into CoreFerry's binaries (coreferry, ferry-proto), with
their own license files' text, for shipping beside the binaries (the AppImage carries it).

usage: python3 scripts/third-party-licenses.py OUT
"""
import json
import os
import subprocess
import sys

out_path = sys.argv[1]
meta = json.loads(subprocess.check_output(
    ['cargo', 'metadata', '--format-version', '1', '--filter-platform', 'x86_64-unknown-linux-gnu'],
))
packages = {p['id']: p for p in meta['packages']}
nodes = {n['id']: n for n in meta['resolve']['nodes']}
members = set(meta['workspace_members'])

# The crates linked into the binaries: normal dependencies, transitively.
seen, stack = set(), list(members)
while stack:
    pid = stack.pop()
    if pid in seen:
        continue
    seen.add(pid)
    for dep in nodes[pid]['deps']:
        if any(k['kind'] is None for k in dep['dep_kinds']):
            stack.append(dep['pkg'])

crates = sorted((packages[p] for p in seen - members), key=lambda p: (p['name'], p['version']))
parts = [
    "CoreFerry's binaries are built with these Rust crates, each under its own licence, whose terms\n"
    "and notices follow.\n\n",
]
for p in crates:
    parts.append(f"  {p['name']} {p['version']}: {p.get('license') or p.get('license_file') or 'see below'}\n")
for p in crates:
    root = os.path.dirname(p['manifest_path'])
    files = sorted(
        f for f in os.listdir(root)
        if f.upper().startswith(('LICENSE', 'LICENCE', 'COPYING', 'NOTICE', 'UNLICENSE'))
        and os.path.isfile(os.path.join(root, f))
    )
    parts.append(f"\n{'=' * 78}\n{p['name']} {p['version']}  ({p.get('license') or ''})\n")
    if p.get('repository'):
        parts.append(f"{p['repository']}\n")
    if p.get('authors'):
        parts.append(f"Authors: {', '.join(p['authors'])}\n")
    if not files:
        parts.append("(The crate ships no license file; its licence is the SPDX expression above.)\n")
    for f in files:
        with open(os.path.join(root, f), encoding='utf-8', errors='replace') as fh:
            parts.append(f"\n--- {f} ---\n\n{fh.read().strip()}\n")
with open(out_path, 'w', encoding='utf-8') as fh:
    fh.write(''.join(parts))
print(f"{len(crates)} crates -> {out_path}")
