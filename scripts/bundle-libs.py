#!/usr/bin/env python3
"""Copies the shared libraries that the given binaries need into DEST, glibc and its loader
included, so that they run on systems older than the build machine's (any glibc, no GTK 4 or
libadwaita installed): a binary runs as `DEST/ld-linux-x86-64.so.2 --library-path DEST BINARY`.

The graphics driver stack (EGL, GLX, GL, gbm, drm) is left to the system: its drivers come from
the system and must match the system's own copies of these libraries. The Vulkan loader is bundled:
it only reads the system's list of drivers.

With --notices DIR (on an RPM system), it also writes DIR/BUNDLED_LIBRARIES.txt, which names each
library's package, version and licence and where its source is, and copies the packages' licence
files to DIR/licenses/PACKAGE/.

Usage: bundle-libs.py DEST BINARY... [--notices DIR] [--extra LIBRARY...]
"""
import os
import re
import shutil
import subprocess
import sys

SYSTEM = {
    "linux-vdso.so.1",
    "libEGL.so.1", "libGLX.so.0", "libGLdispatch.so.0", "libGL.so.1", "libOpenGL.so.0",
    "libgbm.so.1", "libdrm.so.2",
}


def needed(path):
    """name -> resolved path, for everything `path` loads (ldd walks the whole tree)."""
    out = subprocess.run(["ldd", path], check=True, capture_output=True, text=True).stdout
    libs = {}
    for line in out.splitlines():
        m = re.match(r"\s*(\S+) => (\S+) \(", line)
        if m:
            libs[m.group(1)] = m.group(2)
            continue
        m = re.match(r"\s*(/\S+) \(", line)  # the loader
        if m:
            libs[os.path.basename(m.group(1))] = m.group(1)
    return libs


def main():
    args = sys.argv[1:]
    extra = []
    if "--extra" in args:
        i = args.index("--extra")
        args, extra = args[:i], args[i + 1:]
    notices = None
    if "--notices" in args:
        i = args.index("--notices")
        notices = args[i + 1]
        args = args[:i] + args[i + 2:]
    dest, binaries = args[0], args[1:]
    os.makedirs(dest, exist_ok=True)
    libs = {}
    for b in binaries + extra:
        libs.update(needed(b))
    for e in extra:
        libs[os.path.basename(e)] = e
    for name, path in sorted(libs.items()):
        if name in SYSTEM:
            continue
        if "not found" in path:
            sys.exit(f"{name}: not found")
        shutil.copy2(os.path.realpath(path), os.path.join(dest, name))
    print(f"{dest}: {len(os.listdir(dest))} libraries")
    if notices:
        write_notices(notices, {n: p for n, p in libs.items() if n not in SYSTEM})


def write_notices(out, libs):
    os.makedirs(os.path.join(out, "licenses"), exist_ok=True)
    packages = {}
    for name, path in sorted(libs.items()):
        q = subprocess.run(["rpm", "-qf", "--qf", "%{NAME}\t%{VERSION}-%{RELEASE}\t%{LICENSE}\t%{SOURCERPM}\n",
                            os.path.realpath(path)], check=True, capture_output=True, text=True).stdout
        pkg, ver, lic, srpm = q.splitlines()[0].split("\t")
        packages.setdefault((pkg, ver, lic, srpm), []).append(name)
    with open(os.path.join(out, "BUNDLED_LIBRARIES.txt"), "w") as f:
        f.write("Libraries in this AppImage, unmodified, from Fedora's binary packages. Each package's\n"
                "licence files are in licenses/PACKAGE/. Their corresponding source is the source package\n"
                "named below, from https://src.fedoraproject.org (or https://koji.fedoraproject.org for\n"
                "that exact build); CoreFerry's maintainers will also provide it on request, for three\n"
                "years from the release that included it.\n\n")
        for (pkg, ver, lic, srpm), names in sorted(packages.items()):
            f.write(f"{pkg} {ver}\n  licence: {lic}\n  source:  {srpm}\n  files:   {', '.join(names)}\n\n")
            src = f"/usr/share/licenses/{pkg}"
            if os.path.isdir(src):
                shutil.copytree(src, os.path.join(out, "licenses", pkg), dirs_exist_ok=True)
    print(f"{out}: notices for {len(packages)} packages")


main()
