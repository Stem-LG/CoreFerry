# Credits and third-party notices

CoreFerry stands on other projects' work. This file credits them and says how their licences apply to
what CoreFerry's repository and AppImage contain.

## What CoreFerry builds on

| Project | Licence | How CoreFerry uses it |
|---|---|---|
| [reims-vgpu](https://github.com/steelbrain/reims-vgpu) by steelbrain | GPL-2.0-or-later OR LGPL-3.0-or-later | The foundation: `reims-ctl` makes, starts and stops the macOS VM on QEMU, and reims-vgpu's GPU gives macOS hardware-accelerated Metal on Vulkan. CoreFerry runs it as a separate program and talks to it over a Unix socket (per-window frames as dma-bufs); none of its code is in CoreFerry's binaries. |
| [QEMU](https://www.qemu.org) | GPL-2.0 (the file patched here: MIT) | The VM itself, as reims-vgpu builds it. CoreFerry reads the guest's screen and sends its input over QEMU's VNC server. |
| [OpenCore](https://github.com/acidanthera/OpenCorePkg) | BSD-3-Clause | Boots macOS in reims-ctl's VMs. `scripts/disable-sip.sh` changes one NVRAM value in a VM's OpenCore config; no OpenCore code is in this repository. |
| [WinBoat](https://github.com/winboat-org/winboat) | MIT | The inspiration: a VM's apps as native Linux windows, with a friendly app to manage it. No WinBoat code is used. |
| [WSM](https://github.com/mxhm11cr/WSM) | Apache-2.0 | CoreFerry's sibling project. Its first-run setup shaped CoreFerry's: macOS's auto-login file (`/etc/kcpassword`), skipping macOS's first-run hurdles, SSH with a key of the app's own, a resumable setup. CoreFerry's code for it is its own. |

## Code in this repository under other licences

- `patches/reims-vgpu-surface-reads.patch` changes reims-vgpu: it is under reims-vgpu's licence,
  GPL-2.0-or-later OR LGPL-3.0-or-later, at your option.
- `patches/qemu-vnc-refresh-interval.patch` changes QEMU's `ui/vnc.c`, which is under the MIT licence
  (Copyright 2006 Anthony Liguori, 2006 Fabrice Bellard, 2009 Red Hat, Inc.): the patch is too.

These patches are applied to reims-vgpu's own checkout when it is built. CoreFerry's programs neither
contain nor link either project.

## What the AppImage contains

- **CoreFerry's binaries** (`coreferry`, `ferry-proto`), built with 89 Rust crates, all under permissive
  licences: MIT, Apache-2.0, Zlib, Unicode-3.0 or the Unlicense, most of them dual-licensed. Their
  licence texts and notices are in `THIRD_PARTY_LICENSES.txt` (in the repository, and in the AppImage
  at `usr/share/coreferry/`); `scripts/third-party-licenses.py` regenerates it. Among them:
  [gtk4-rs and libadwaita-rs](https://gtk-rs.org) (MIT), [Smithay's client toolkit](https://github.com/Smithay/client-toolkit)
  (MIT), [serde](https://serde.rs) (MIT OR Apache-2.0), [anyhow](https://github.com/dtolnay/anyhow)
  (MIT OR Apache-2.0).
- **The AppImage runtime** from [AppImage/type2-runtime](https://github.com/AppImage/type2-runtime)
  (MIT, Copyright 2004-23 probonopd), unmodified apart from blanked update and signature fields. It
  is statically built with libfuse (LGPL-2.1), squashfuse (BSD-2-Clause), zstd and zlib; their source,
  and the runtime's build scripts to rebuild it, are in that repository.
- **The guest agent**, prebuilt (`guest/prebuilt/coreferry-guest.tar.gz`): CoreFerry's own code, built
  from `guest/agent/` on macOS with Apple's compilers.

- **Shared libraries**, unmodified, from Fedora's packages, so that the AppImage runs on any
  distribution: GTK 4, libadwaita, GLib, Pango, cairo, HarfBuzz, glibc, libstdc++ and what they load
  (LGPL-2.1-or-later and LGPL-3.0, GPL-3.0 with the GCC runtime exception, MIT, BSD, Apache-2.0 and
  others). `usr/share/coreferry/BUNDLED_LIBRARIES.txt` in the AppImage names each one's package,
  version, licence and source package; their licence files are beside it in `licenses/`. The
  graphics drivers (EGL, GL, gbm, drm) stay the system's.

## macOS

CoreFerry contains no part of macOS. Setup downloads Apple's installer from Apple's servers through
reims-ctl, and the user installs it, accepting Apple's software license agreement. Apple's licence
allows running macOS only on Apple-branded hardware; whether and how to run it is the user's
responsibility.

## Licence compatibility

CoreFerry's own code (everything not listed above) is under the GNU General Public License,
version 3 or later (`LICENSE`). That fits everything it uses:
- the crates in its binaries are under MIT, Apache-2.0, Zlib, Unicode-3.0 or the Unlicense, all of
  which GPL-3.0 works may include; their notices travel with the binaries in
  `THIRD_PARTY_LICENSES.txt`;
- reims-vgpu (GPL-2.0-or-later OR LGPL-3.0-or-later) and QEMU run as separate programs that
  CoreFerry neither contains nor links; the patches to them keep those projects' own licences, as
  above;
- the AppImage runtime (MIT, with LGPL-2.1 libfuse inside) is a separate program the AppImage starts
  with, aggregated alongside CoreFerry;
- the bundled libraries are linked dynamically, unmodified, and stay replaceable (they are files in
  the AppImage, loaded by path); their licences allow use by GPL-3.0 programs, and their source is
  named in `BUNDLED_LIBRARIES.txt`.
