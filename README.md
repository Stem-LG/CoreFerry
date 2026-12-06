# CoreFerry (prototype)

Run macOS apps from a VM as individual windows on the Linux desktop, in the spirit of WinBoat. The VM is
x86-64 macOS 26 on QEMU/KVM with [reims-vgpu](https://github.com/steelbrain/reims-vgpu), which gives
the guest hardware-accelerated Metal on the host's Vulkan GPU.

This is an early prototype. Each run shows one app.

## How it works today

- **Frames:** QEMU's VNC server, on `127.0.0.1:5915`. reims-vgpu reads each display back from the GPU into
  QEMU's console. `patches/qemu-vnc-refresh-interval.patch` lets `QEMU_VNC_REFRESH_MS` lower VNC's fixed
  30 ms refresh. That raised the rate from 33 to about 45-55 updates/s.
- **Windows:** `guest/windows.js` runs inside macOS over SSH (`osascript -l JavaScript`). It streams every
  on-screen window's owner, layer and bounds via `CGWindowListCopyWindowInfo`, which needs no permission.
- **Display:** `src/main.rs` draws on Wayland directly with smithay-client-toolkit:
  - the app's main window becomes an xdg toplevel, with anti-aliased rounded corners (`src/paint.rs`)
  - its menus and pop-overs (higher-layer windows of the same process) become xdg popups, so they can
    extend past the window
  - the app's part of the macOS menu bar becomes a strip above the window
- **Input:** pointer and raw evdev scancodes go back over VNC (`src/rfb.rs`, `src/keymap.rs`). QEMU's
  extended key event carries the scancodes, so the guest's keyboard layout applies. Ctrl is sent as ⌘.
- **Moving windows:** when macOS starts moving its window under a drag, the drag is handed to the
  compositor (`xdg_toplevel.move`).

## Running

Requirements:
- a reims-vgpu VM named `mac`, started with `-vnc 127.0.0.1:15` in its extra args
- an SSH alias `mac-vm` with key login to the guest user

Run it as its own systemd unit so it outlives the shell that started it:

```sh
cargo build --release
systemd-run --user --collect -E WAYLAND_DISPLAY=$WAYLAND_DISPLAY target/release/ferry-proto "Calculator"
```

Options: `--ssh HOST`, `--vnc ADDR`, `--no-ctrl-cmd`, `--no-menubar`, `--radius PX`, `--popup-radius PX`.
Set `FERRY_STATS=1` to log the update rate.

## System Integrity Protection is off in the VM

CoreFerry turns off SIP (System Integrity Protection) in the macOS VM, so the guest agent can be given
the permissions it needs, such as Screen Recording and later Accessibility, with no clicks in System
Settings. With SIP off, root can write those grants into macOS's privacy database (TCC). The VM is a
sandbox you run for its apps, so CoreFerry trades SIP's protection inside the guest for setup with no
prompts. The Linux host is not affected.

- `scripts/disable-sip.sh [VM]` (host, VM stopped) sets `csr-active-config` to `0x0fef` in the VM's
  OpenCore image, which applies it at every boot. `reims-ctl update-opencore`, or a change of graphics,
  makes a new image and turns SIP back on, so run the script again after either. Pass `0` as the second
  argument to turn SIP back on.
- `guest/agent/grant.sh <App.app> [service]` (guest, as root) writes a TCC grant bound to the app's code
  signature.

The development VM also has a passwordless sudo rule for its user (`/etc/sudoers.d/coreferry`), so the
host can run these steps over SSH.

## Known limits

- Windows are cropped from the composited screen, so overlapping guest windows show through. Updates are
  bounded by a full-display GPU readback (about 45-55/s at 2560x1384).
- The display is drawn at 1x. Corners use a fixed radius rather than the window's real shape.
- `upstream/` (reims-vgpu checkout, git-ignored) is reference material and the source build.

## Next: per-window frames

The plan is a guest helper using ScreenCaptureKit (`desktopIndependentWindow`), which captures each window
whole, without occlusion and at its own rate. It sends the frames' IOSurface IDs to the host. A new
reims-vgpu API would export those surfaces as dma-bufs for zero-copy display on Wayland.

Checked so far with `guest/agent` (`FerryProbe.app`, a fixed signed loader, runs `libferry.dylib`,
whose code is in `probe.swift`):
- ScreenCaptureKit captures a single window in the VM: Calculator's 230x408 window at about 57 frames/s.
- The frames alternate between two IOSurfaces whose IDs stay the same for the whole stream.
- reims-vgpu on the host sees those same IDs. With a log line added where it makes a texture from an
  IOSurface, it shows a new 230x408 texture for surface 19 or 31 on every frame, so the host can find
  each frame's pixels on its own GPU by IOSurface ID.
