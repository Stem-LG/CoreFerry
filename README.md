# CoreFerry (prototype)

Run macOS apps from a VM as individual windows on the Linux desktop, in the spirit of WinBoat. The VM is
x86-64 macOS 26 on QEMU/KVM with [reims-vgpu](https://github.com/steelbrain/reims-vgpu), which gives
the guest hardware-accelerated Metal on the host's Vulkan GPU.

This is an early prototype. Each run shows one app, each of its windows as a Linux window of its own.

## How it works today

- **Frames:** QEMU's VNC server, on `127.0.0.1:5915`. reims-vgpu reads each display back from the GPU into
  QEMU's console. `patches/qemu-vnc-refresh-interval.patch` lets `QEMU_VNC_REFRESH_MS` lower VNC's fixed
  30 ms refresh. That raised the rate from 33 to about 45-55 updates/s.
- **Windows:** `guest/windows.js` runs inside macOS over SSH (`osascript -l JavaScript`). It streams every
  on-screen window's owner, layer and bounds via `CGWindowListCopyWindowInfo`, which needs no permission.
- **Display:** `src/main.rs` draws on Wayland directly with smithay-client-toolkit:
  - each of the app's normal windows becomes an xdg toplevel; focusing one raises its Mac window, and
    closing one closes the Mac window (the agent, below)
  - its menus, pop-overs and sheets become xdg popups of the window they belong to, so they can
    extend past it. The window server lists a pop-over (Safari's Downloads) as a normal window;
    the agent tells which windows are real (Accessibility lists only those). A new window small
    beside the one it lies over shows as a pop-over at once, drawn from the screen until its own
    frames come (the window's frames show it, cut at its edge, until the agent leaves it out of
    them), and a popup that grows or moves (a pop-over opening) is moved in place
  - the app's menu bar becomes a native menu bar above each window (`src/menu.rs`): the agent reads
    the app's menus through Accessibility (titles, shortcuts, checkmarks, submenus, enabled state),
    CoreFerry draws them in the desktop's font and colour scheme, and picking an item has the agent
    press it. Shortcuts are shown as the Linux keys that send them (Ctrl for ⌘). Without the agent,
    the strip is the guest's menu bar, cropped from the VNC screen
  - context menus grab like Linux menus (a click outside closes them, in the guest too), and every
    popup is kept on the Linux screen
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

Options: `--ssh HOST`, `--vnc ADDR`, `--no-ctrl-cmd`, `--no-menubar`, `--radius PX`, `--popup-radius PX`,
`--surfaces SOCKET`, `--no-capture`. The first run of an app writes its desktop entry
(`~/.local/share/applications/coreferry.<App>.desktop`) with the app's icon from the guest, so GNOME
names it and it launches from the app grid.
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

- A window that has just resized is cropped from the VNC screen until its first captured frame of
  the new size arrives.
- The agent captures the window from its display, so it keeps the guest window whole on the
  display, moving it back (Accessibility) when it goes past an edge. A window larger than the guest
  display is cut.
- Menu items that are custom views (a search field, Safari's zoom buttons) show only their titles,
  and menu items have no icons.
- The display is drawn at 1x. Corners use a fixed radius rather than the window's real shape.
- `upstream/` (reims-vgpu checkout, git-ignored) is reference material and the source build.

## Per-window frames

- **Guest:** `guest/agent` (`FerryProbe.app`, a fixed signed loader holding the Screen Recording and
  Accessibility permissions, runs `libferry.dylib` from `agent.swift`). It captures the app's main
  windows with ScreenCaptureKit, one stream per window (main window, menus, pop-overs), and prints
  each finished frame's IOSurface id. Each filter is the window's display with every other window
  of the app's and every other app's left out, cropped to the window, so neither other apps nor the
  app's own overlapping windows show in it. A filter that names the window or its app makes macOS
  replace its traffic lights with a "being shared" capsule. The agent holds its last three frames
  per window so a surface is not drawn into again while the host reads it. Window shadows are left
  out (`ignoreShadowsDisplay`): they fall under the rounded corners. The agent also takes
  `raise <id>` and `close <id>` commands on a FIFO, carried out with Accessibility.
- **Host:** `patches/reims-vgpu-surface-reads.patch` makes reims-vgpu serve reads of single IOSurfaces
  by id on a Unix socket (`REIMS_VGPU_SURFACE_SOCKET` in QEMU's environment, set with
  `reims-ctl set mac --env REIMS_VGPU_SURFACE_SOCKET=$XDG_RUNTIME_DIR/coreferry-surfaces.sock`). A read
  draws the surface's latest texture on the GPU into a BGRA8 texture of its size. The client either
  gets the pixels back over the socket, in 1-8 ms, or names a slot: then the texture is a linear
  dma-buf the read draws into, and its fd is passed over the socket (`SCM_RIGHTS`) whenever the
  slot is made or remade for a new size. A read first waits for the guest command buffers that
  write the surface, as a present of it does; without that, the first frames of a new stream (a
  menu just opened) read blank. reims-vgpu keeps its own reference to textures over the surfaces asked for, because
  WindowServer often destroys its texture before the host asks.
- **ferry-proto:** `src/capture.rs` starts the agent over SSH and reads each window's newest frame,
  skipping the ones it was too slow for. Where the compositor has `zwp_linux_dmabuf_v1`, each window
  has three dma-buf slots (`src/main.rs`): a frame is attached as it is, as a `wl_buffer` on the main
  window's content subsurface (below the menu strip) or on the popup's surface, so no pixel of it
  reaches the CPU on the host. A slot is reused once the compositor releases its buffer. Without
  the protocol, or with `FERRY_NO_DMABUF=1`, the pixels are copied into shm buffers.
- Measured: 90-100 frames/s for Calculator (230x408), 60-100 for Safari (1324x941), against 35-56
  for the VNC path. Frames only come when the window changes.
