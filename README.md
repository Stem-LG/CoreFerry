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

## Known limits

- Windows are cropped from the composited screen, so overlapping guest windows show through. Updates are
  bounded by a full-display GPU readback (about 45-55/s at 2560x1384).
- The display is drawn at 1x. Corners use a fixed radius rather than the window's real shape.
- `upstream/` (reims-vgpu checkout, git-ignored) is reference material and the source build.

## Next: per-window frames

The plan is a guest helper using ScreenCaptureKit (`desktopIndependentWindow`), which captures each window
whole, without occlusion and at its own rate. It sends the frames' IOSurface IDs to the host. A new
reims-vgpu API would export those surfaces as dma-bufs for zero-copy display on Wayland.
