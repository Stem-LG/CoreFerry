//! CoreFerry prototype: shows one macOS app from the VM as Wayland windows of its own.
//!
//! Frames: each window's own, captured in the guest (`capture`), else QEMU's VNC server
//! (reims-vgpu reads each display back into QEMU's console).
//! Geometry: guest/windows.js, run inside macOS over ssh, streams the on-screen windows.
//! Each of the app's normal windows becomes an xdg toplevel; its menus, pop-overs and sheets
//! become xdg popups of the window they belong to, which may extend past it; the app's part of the
//! macOS menu bar is attached above each window.
//! Input: pointer and raw scancodes go back over VNC, mapped to guest screen coordinates.
//!
//! Usage: ferry-proto <App Name> [--ssh HOST] [--vnc ADDR] [--no-ctrl-cmd] [--no-menubar]
//!                    [--radius PX] [--popup-radius PX]

mod capture;
mod desktop;
mod keymap;
mod menu;
mod paint;
mod rfb;

use anyhow::{Context as _, Result};
use paint::CornerMask;
use rfb::{Framebuffer, Rect};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData, Surface},
    delegate_registry,
    dmabuf::{DmabufFeedback, DmabufHandler, DmabufState},
    subcompositor::SubcompositorState,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{self, EventLoop},
        calloop_wayland_source::WaylandSource,
        client::{
            globals::registry_queue_init,
            protocol::{wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_subsurface, wl_surface},
            Connection, Proxy as _, QueueHandle,
        },
        protocols::wp::linux_dmabuf::zv1::client::{zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1},
        protocols::xdg::shell::client::xdg_positioner::{Anchor, ConstraintAdjustment, Gravity},
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{
            CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer, BTN_LEFT,
            BTN_MIDDLE, BTN_RIGHT,
        },
        Capability, SeatHandler, SeatState,
    },
    shell::{
        xdg::{
            popup::{Popup, PopupConfigure, PopupHandler},
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
            XdgPositioner, XdgShell, XdgSurface,
        },
        WaylandSurface,
    },
    shm::{
        slot::{Buffer, SlotPool},
        Shm, ShmHandler,
    },
};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WATCHER_JS: &str = include_str!("../guest/windows.js");
/// The guest's menu bar height (macOS 26 at 1x).
const MENUBAR_H: i32 = 30;

#[derive(Clone, Debug, PartialEq)]
struct GuestWindow {
    id: u64,
    pid: i64,
    app: String,
    layer: i64,
    rect: Rect,
}

enum Msg {
    Frame(Rect),
    /// The on-screen windows, and the app's windows that are not on screen (minimized).
    Windows(Vec<GuestWindow>, Vec<u64>),
    /// A new captured frame of a guest window.
    Captured(capture::Frame),
}

struct Opts {
    app: String,
    ssh: String,
    vnc: String,
    ctrl_is_cmd: bool,
    menubar: bool,
    radius: u32,
    popup_radius: u32,
    /// reims-vgpu's surface socket, for per-window frames; None draws windows from VNC alone.
    surfaces: Option<String>,
}

fn parse_args() -> Result<Opts> {
    let mut args = std::env::args().skip(1);
    let mut o = Opts {
        app: String::new(),
        ssh: "mac-vm".into(),
        vnc: "127.0.0.1:5915".into(),
        ctrl_is_cmd: true,
        menubar: true,
        radius: 26,
        popup_radius: 12,
        surfaces: std::env::var("XDG_RUNTIME_DIR").ok().map(|d| format!("{d}/coreferry-surfaces.sock")),
    };
    while let Some(a) = args.next() {
        match a.as_str() {
            "--ssh" => o.ssh = args.next().context("--ssh needs a host")?,
            "--vnc" => o.vnc = args.next().context("--vnc needs an address")?,
            "--no-ctrl-cmd" => o.ctrl_is_cmd = false,
            "--no-menubar" => o.menubar = false,
            "--radius" => o.radius = args.next().context("--radius needs pixels")?.parse()?,
            "--popup-radius" => o.popup_radius = args.next().context("--popup-radius needs pixels")?.parse()?,
            "--surfaces" => o.surfaces = Some(args.next().context("--surfaces needs a socket path")?),
            "--no-capture" => o.surfaces = None,
            _ if o.app.is_empty() => o.app = a,
            _ => anyhow::bail!("unexpected argument {a:?}"),
        }
    }
    anyhow::ensure!(!o.app.is_empty(), "usage: ferry-proto <App Name> [--ssh HOST] [--vnc ADDR] [--no-ctrl-cmd] [--no-menubar] [--radius PX] [--popup-radius PX] [--surfaces SOCKET | --no-capture]");
    Ok(o)
}

/// Runs a one-off command in the guest without waiting for it.
fn guest_spawn(ssh: &str, cmd: &str) {
    let _ = Command::new("ssh").args([ssh, cmd]).stdin(Stdio::null()).spawn();
}

pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Streams the guest's window list into the event loop until the ssh session ends.
fn spawn_watcher(ssh: &str, app: &str, tx: calloop::channel::Sender<Msg>) -> Result<()> {
    let mut child = Command::new("ssh")
        .args(["-T", ssh, "osascript", "-l", "JavaScript"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("starting ssh for the window watcher")?;
    let script = format!("const APP = {};\n{WATCHER_JS}", serde_json::Value::String(app.to_string()));
    child.stdin.take().unwrap().write_all(script.as_bytes())?; // dropped: EOF ends the script
    let stdout = child.stdout.take().unwrap();
    std::thread::Builder::new().name("watcher".into()).spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
            let Some(items) = v.get("wins").and_then(|w| w.as_array()) else { continue };
            let hidden: Vec<u64> = v
                .get("hidden")
                .and_then(|h| h.as_array())
                .map(|h| h.iter().filter_map(|i| i.as_u64()).collect())
                .unwrap_or_default();
            let wins = items
                .iter()
                .filter_map(|w| {
                    let n = |k: &str| w.get(k).and_then(|v| v.as_i64());
                    Some(GuestWindow {
                        id: n("id")? as u64,
                        pid: n("pid")?,
                        app: w.get("app")?.as_str()?.to_string(),
                        layer: n("layer")?,
                        rect: Rect { x: n("x")? as i32, y: n("y")? as i32, w: n("w")? as i32, h: n("h")? as i32 },
                    })
                })
                .collect();
            if tx.send(Msg::Windows(wins, hidden)).is_err() {
                break;
            }
        }
        eprintln!("ferry: window watcher ended");
        let _ = child.kill();
        std::process::exit(1);
    })?;
    Ok(())
}

/// Whether `r` lies whole within `outer`.
fn inside(r: &Rect, outer: &Rect) -> bool {
    r.x >= outer.x && r.y >= outer.y && r.x + r.w <= outer.x + outer.w && r.y + r.h <= outer.y + outer.h
}

/// What one Wayland surface needs for presenting: its buffer and frame pacing.
#[derive(Default)]
struct Present {
    buffer: Option<Buffer>,
    size: (u32, u32),
    configured: bool,
    frame_pending: bool,
    dirty: bool,
    /// When its guest window first showed: until its first captured frame comes (or
    /// `CAPTURE_GRACE` passes), it is not drawn from the VNC screen, where a menu still fading in
    /// shows what lies behind it.
    born: Option<Instant>,
    /// A redraw is set for the grace's end.
    grace_timer: bool,
}

/// How long a new window waits for its first captured frame before drawing from the VNC screen.
const CAPTURE_GRACE: Duration = Duration::from_millis(600);

/// One of the app's normal windows, as an xdg toplevel.
struct TopWin {
    window: Window,
    p: Present,
    guest: GuestWindow,
    /// The Mac window's own frames, as dma-bufs, on a subsurface below the menu strip.
    content: (wl_subsurface::WlSubsurface, wl_surface::WlSurface),
    /// The Mac window is minimized, and so is this one.
    minimized: bool,
}

/// A guest window's dma-buf frames on Wayland (`capture::Frame::DmaBuf`).
#[derive(Default)]
struct DmaWin {
    /// Each slot's buffer, its size, and its dma-buf (kept while the buffer lives).
    buffers: HashMap<u32, (wl_buffer::WlBuffer, (u32, u32), std::os::fd::OwnedFd)>,
    /// The slot shown, and its size.
    shown: Option<(u32, (u32, u32))>,
    /// The shown slot's buffer was released while still shown: free the slot once it is replaced.
    released_early: bool,
}

/// DRM_FORMAT_ARGB8888: B, G, R, A bytes, as reims-vgpu's BGRA8 dma-bufs are.
const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
/// DRM_FORMAT_MOD_LINEAR.
const DRM_MOD_LINEAR: u64 = 0;

struct PopupWin {
    popup: Popup,
    p: Present,
    guest: GuestWindow,
    /// The guest id of the toplevel it hangs from.
    parent: u64,
    /// It grabbed the pointer and keyboard, as a menu does: a click outside closes it.
    grabbed: bool,
}

/// One open menu of the native menu bar (`menu`): level 0 hangs from a toplevel's strip, each
/// next one from an item of the one before.
struct OpenMenu {
    /// The menu bar index, then each item's index (alternates counted), as the agent's paths are.
    path: Vec<usize>,
    /// The toplevel whose strip it hangs from.
    top: u64,
    popup: Popup,
    items: Vec<menu::Item>,
    layout: menu::MenuLayout,
    /// The lit item, by its place in `items`.
    hover: Option<usize>,
    configured: bool,
    buffer: Option<Buffer>,
}

fn path_str(path: &[usize]) -> String {
    path.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(".")
}

/// The guest's window layer of menus (kCGPopUpMenuWindowLevel): context menus among them.
const MENU_LAYER: i64 = 101;

/// A surface we draw: a toplevel or a popup, by its guest window's id.
#[derive(Clone, Copy, PartialEq)]
enum Target {
    Top(u64),
    Popup(u64),
}

struct State {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    xdg_shell: XdgShell,
    subcompositor: SubcompositorState,
    /// The compositor's dma-buf protocol, where it has one CoreFerry uses.
    dmabuf: Option<DmabufState>,
    shm: Shm,
    pool: SlotPool,
    conn: Connection,
    qh: QueueHandle<State>,

    opts: Opts,
    fb: Arc<Mutex<Framebuffer>>,
    /// The app's windows' own frames, where capture runs (`capture`) and they come as pixels.
    window_frames: Arc<Mutex<capture::WindowFrames>>,
    /// The capture, where it runs: its dma-buf slots are released through it.
    capture: Option<capture::Capture>,
    /// The windows' dma-buf frames, by guest window id.
    dma: HashMap<u64, DmaWin>,
    /// Which window's slot each dma-buf `wl_buffer` is.
    dma_buffers: HashMap<smithay_client_toolkit::reexports::client::backend::ObjectId, (u64, u32)>,
    input: rfb::Input,
    window_mask: CornerMask,
    popup_mask: CornerMask,
    strip_mask: CornerMask,

    tops: HashMap<u64, TopWin>,
    popups: HashMap<u64, PopupWin>,
    /// The toplevel that last had the keyboard: the open menus of the menu bar hang from it.
    focused_top: Option<u64>,

    /// The native menu bar, once the agent has told its titles; else the strip is the guest's
    /// menu bar, cropped from the VNC screen.
    menu_style: menu::Style,
    menu_titles: Vec<String>,
    strip: Option<menu::Strip>,
    /// Each menu's items as last read, by path, so a menu opens at once.
    menu_cache: HashMap<String, Vec<menu::Item>>,
    open_menus: Vec<OpenMenu>,
    /// A menu asked for and not yet read: its toplevel, path and level.
    pending_menu: Option<(u64, Vec<usize>, usize)>,
    /// The strip title under the pointer: its toplevel and menu bar index.
    strip_hover: Option<(u64, usize)>,
    /// The last button press's serial and time: menus grab with it.
    last_press: Option<(u32, Instant)>,
    /// Captured menus whose grab the compositor refused: shown without one.
    no_grab: HashSet<u64>,
    /// The app's real windows, as the agent tells them (Accessibility's list): its other
    /// normal-layer windows are pop-overs and sheets, shown as popups. None until it tells.
    real_windows: Option<HashSet<u64>>,
    /// When each guest window was first seen: one the agent has not classed yet waits a moment.
    first_seen: HashMap<u64, Instant>,
    /// The last window list, to class it again when the agent's list comes.
    last_windows: Option<(Vec<GuestWindow>, Vec<u64>)>,
    started: Instant,
    missing_since: Option<Instant>,
    /// The app has shown a window since ferry started: until then it may still be launching
    /// (slowly, on a guest that has just booted).
    shown_any: bool,
    loop_handle: calloop::LoopHandle<'static, State>,
    /// Our app is the guest's frontmost, so the guest's menu bar shows its menus.
    app_frontmost: bool,
    /// The open menus hang from the guest's menu bar (so from our menu strip).
    menubar_mode: bool,
    /// Last copy of the guest's menu bar taken while our app was frontmost (MENUBAR_H rows).
    menubar: Vec<u32>,
    menubar_w: usize,
    menu_w: usize,

    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<ThemedPointer>,
    focused: bool,
    buttons: u8,
    /// While a button is held on a toplevel: which, its guest window's origin at the press, which
    /// maps the pointer until release (so a guest-side move can't feed back into the mapping),
    /// and the press's serial, for handing a move over to the compositor.
    press: Option<(u64, (i32, i32), u32)>,
    /// The pointer's last place on a toplevel.
    last_pos: (u64, f64, f64),
    held_keys: HashSet<u32>,
    scroll_acc: (f64, f64),
    exit: bool,
}

impl State {
    fn strip_h(&self) -> i32 {
        if self.opts.menubar { MENUBAR_H } else { 0 }
    }

    /// A toplevel's size: the menu strip on top, the Mac window below it.
    fn top_size(&self, id: u64) -> Option<(u32, u32)> {
        let g = &self.tops.get(&id)?.guest.rect;
        let w = if self.opts.menubar { g.w.max(self.menu_w as i32) } else { g.w };
        Some((w as u32, (g.h + self.strip_h()) as u32))
    }

    /// The `Present` of a surface we draw.
    fn present_mut(&mut self, t: Target) -> Option<&mut Present> {
        match t {
            Target::Top(id) => self.tops.get_mut(&id).map(|m| &mut m.p),
            Target::Popup(id) => self.popups.get_mut(&id).map(|p| &mut p.p),
        }
    }

    /// Maps a point on one of our surfaces to the guest's screen, or None where it shows nothing.
    fn to_guest(&self, target: &Target, x: f64, y: f64) -> Option<(i32, i32)> {
        let (x, y) = (x.floor() as i32, y.floor() as i32);
        match target {
            Target::Top(id) => {
                let g = &self.tops.get(id)?.guest.rect;
                if y < self.strip_h() {
                    return Some((x, y)); // the menu strip is the guest's menu bar from x = 0
                }
                let wy = y - self.strip_h();
                let (ox, oy) = self.press.filter(|(t, _, _)| t == id).map_or((g.x, g.y), |(_, o, _)| o);
                (x < g.w).then_some((ox + x, oy + wy))
            }
            Target::Popup(id) => {
                let g = &self.popups.get(id)?.guest.rect;
                Some((g.x + x, g.y + y))
            }
        }
    }

    fn target_of(&self, s: &wl_surface::WlSurface) -> Option<Target> {
        if let Some((id, _)) = self.tops.iter().find(|(_, m)| m.window.wl_surface() == s || &m.content.1 == s) {
            return Some(Target::Top(*id));
        }
        self.popups.iter().find(|(_, p)| p.popup.wl_surface() == s).map(|(id, _)| Target::Popup(*id))
    }

    /// Makes guest window `id` the app's key window and the app the guest's active one, as our
    /// toplevel showing it took the keyboard.
    fn activate_in_guest(&self, id: u64) {
        match &self.capture {
            Some(c) => c.raise(id),
            None => guest_spawn(&self.opts.ssh, &format!("open -a {}", shell_quote(&self.opts.app))),
        }
    }

    fn release_all_keys(&mut self) {
        for k in self.held_keys.drain() {
            self.input.key(k, false);
        }
    }

    /// Classes the last window list again (the agent's list of real windows changed, or a
    /// window waited long enough for it).
    fn reclass(&mut self) {
        if let Some((wins, hidden)) = self.last_windows.clone() {
            let qh = self.qh.clone();
            self.on_windows(&qh, wins, hidden);
        }
    }

    /// Whether guest window `w` (normal layer) is one of the app's real windows: yes, no (a
    /// pop-over or sheet), or not known yet (None: new, and the agent has not classed it).
    fn is_real(&self, w: &GuestWindow) -> Option<bool> {
        let Some(real) = &self.real_windows else {
            // The agent has not told yet: wait for it a moment as it starts, unless there is none.
            let waiting = self.capture.is_some() && self.started.elapsed() < Duration::from_secs(2);
            if waiting {
                let timer = calloop::timer::Timer::from_duration(Duration::from_millis(2010) - self.started.elapsed());
                let _ = self.loop_handle.insert_source(timer, |_, _, st: &mut State| {
                    st.reclass();
                    calloop::timer::TimeoutAction::Drop
                });
            }
            return (!waiting).then_some(true);
        };
        if real.contains(&w.id) {
            return Some(true);
        }
        let young = self.first_seen.get(&w.id).is_some_and(|t| t.elapsed() < Duration::from_millis(250));
        // A new window small beside the window it lies over is that window's pop-over: it shows
        // at once, as the window's own frames already show it (until the agent leaves it out of
        // them) cut at the window's edge. Should the agent tell of it as a real window, it becomes
        // a toplevel.
        let area = |r: &Rect| r.w as i64 * r.h as i64;
        let popover = w.layer == 0
            && self.tops.values().any(|t| t.guest.rect.intersects(&w.rect) && area(&w.rect) * 5 <= area(&t.guest.rect) * 2);
        (!young || popover).then_some(false)
    }

    fn on_windows(&mut self, qh: &QueueHandle<Self>, wins: Vec<GuestWindow>, hidden: Vec<u64>) {
        self.last_windows = Some((wins.clone(), hidden.clone()));
        self.first_seen.retain(|id, _| wins.iter().any(|w| w.id == *id));
        let mut new = false;
        for w in &wins {
            self.first_seen.entry(w.id).or_insert_with(|| {
                new = true;
                Instant::now()
            });
        }
        if new && self.real_windows.is_some() {
            // Class the new windows again once the agent has had time to tell of them.
            let timer = calloop::timer::Timer::from_duration(Duration::from_millis(260));
            let _ = self.loop_handle.insert_source(timer, |_, _, st: &mut State| {
                st.reclass();
                calloop::timer::TimeoutAction::Drop
            });
        }
        // The app's process: its windows' (the app's own name may also own helper processes).
        let Some(pid) = wins
            .iter()
            .find(|w| w.layer == 0 && w.app == self.opts.app)
            .or_else(|| wins.iter().find(|w| w.app == self.opts.app))
            .map(|w| w.pid)
            .or_else(|| self.tops.values().next().map(|m| m.guest.pid))
        else {
            return self.on_no_windows(&hidden);
        };
        let ours: Vec<&GuestWindow> = wins.iter().filter(|w| w.pid == pid).collect();
        // The app's normal windows. A sheet is one too, but it hangs centred from the top of the
        // window it belongs to: it becomes a popup of that window.
        let normal: Vec<&GuestWindow> = ours
            .iter()
            .copied()
            .filter(|w| w.layer == 0 && w.rect.w > 40 && w.rect.h > 40 && self.is_real(w) == Some(true))
            .collect();
        let sheet_of = |c: &GuestWindow| {
            normal
                .iter()
                .find(|p| {
                    p.id != c.id
                        && inside(&c.rect, &p.rect)
                        && (2 * c.rect.x + c.rect.w - 2 * p.rect.x - p.rect.w).abs() <= 4
                        && c.rect.y - p.rect.y < 140
                })
                .map(|p| p.id)
        };
        let top_wins: Vec<GuestWindow> = normal.iter().filter(|w| sheet_of(w).is_none()).map(|w| (*w).clone()).collect();

        // Minimized in macOS (its minimize button): minimize the Linux window and keep it; its
        // focus raises the Mac window again.
        for (id, m) in self.tops.iter_mut() {
            if hidden.contains(id) && !top_wins.iter().any(|w| w.id == *id) && !m.minimized {
                m.minimized = true;
                m.window.set_minimized();
            }
        }
        // Gone: the window closed (or went to another Space).
        let gone: Vec<u64> = self
            .tops
            .keys()
            .filter(|id| !top_wins.iter().any(|w| w.id == **id) && !hidden.contains(id))
            .copied()
            .collect();
        for id in gone {
            eprintln!("ferry: {}'s window {id} closed", self.opts.app);
            self.tops.remove(&id);
            self.popups.retain(|_, p| p.parent != id);
            if self.focused_top == Some(id) {
                self.focused_top = None;
            }
        }
        if top_wins.is_empty() {
            return self.on_no_windows(&hidden);
        }
        self.missing_since = None;
        self.window_frames.lock().unwrap().retain(|id, _| wins.iter().any(|w| w.id == *id));
        let gone: Vec<u64> = self.dma.keys().filter(|id| !wins.iter().any(|w| w.id == **id)).copied().collect();
        for id in gone {
            for (buffer, _, _) in self.dma.remove(&id).unwrap().buffers.into_values() {
                self.dma_buffers.remove(&buffer.id());
                buffer.destroy();
            }
        }
        self.app_frontmost = wins.iter().find(|w| w.layer == 0).is_some_and(|w| w.pid == pid);

        for next in &top_wins {
            match self.tops.get_mut(&next.id) {
                Some(m) => {
                    m.minimized = false;
                    if m.guest.rect != next.rect {
                        let (old, new) = (m.guest.rect, next.rect);
                        m.guest = next.clone();
                        // macOS started moving its window under a held left button (a drag on its
                        // title bar or any other draggable background): move the Linux window
                        // instead.
                        let moved = (old.x, old.y) != (new.x, new.y) && (old.w, old.h) == (new.w, new.h);
                        if moved && self.buttons & 1 != 0 {
                            if let Some((top, _, serial)) = self.press.filter(|(t, _, _)| *t == next.id) {
                                self.hand_off_move(top, serial);
                            }
                        }
                        self.mark_dirty(Target::Top(next.id));
                    }
                }
                None => {
                    let surface = self.compositor.create_surface(qh);
                    let window = self.xdg_shell.create_window(surface, WindowDecorations::RequestClient, qh);
                    window.set_title(self.opts.app.clone());
                    window.set_app_id(desktop::app_id(&self.opts.app));
                    window.commit();
                    eprintln!("ferry: showing {} window {} at {:?}", next.app, next.id, next.rect);
                    self.shown_any = true;
                    let content = self.subcompositor.create_subsurface(window.wl_surface().clone(), qh);
                    content.0.set_position(0, self.strip_h());
                    content.0.set_desync();
                    self.tops.insert(
                        next.id,
                        TopWin { window, p: Present { born: Some(Instant::now()), ..Present::default() }, guest: next.clone(), content, minimized: false },
                    );
                }
            }
        }

        // Popups: the app's other windows (menus, pop-overs, tooltips, sheets), each hanging from
        // the toplevel it belongs to.
        // A menu hanging from the menu bar means the open menus belong to the menu strip.
        self.menubar_mode =
            self.opts.menubar && ours.iter().any(|w| w.layer > 0 && w.rect.y <= MENUBAR_H + 2);
        let front_top = self.focused_top.filter(|id| self.tops.contains_key(id)).unwrap_or(top_wins[0].id);
        let wanted: Vec<(GuestWindow, u64)> = ours
            .iter()
            .filter(|w| {
                !top_wins.iter().any(|t| t.id == w.id)
                    && (w.layer > 0 || sheet_of(w).is_some() || self.is_real(w) == Some(false))
            })
            .map(|w| {
                let parent = sheet_of(w)
                    .or_else(|| {
                        // A menu of the menu bar hangs from the focused window; anything else from
                        // the frontmost window it lies over.
                        (!(self.menubar_mode && w.layer > 0))
                            .then(|| top_wins.iter().find(|t| t.rect.intersects(&w.rect)).map(|t| t.id))
                            .flatten()
                    })
                    .unwrap_or(front_top);
                ((*w).clone(), parent)
            })
            .collect();
        self.popups.retain(|id, p| wanted.iter().any(|(w, parent)| w.id == *id && *parent == p.parent));
        // One that moved or resized (a pop-over growing as it opens) moves in place.
        let moved: Vec<GuestWindow> = wanted
            .iter()
            .filter(|(w, _)| self.popups.get(&w.id).is_some_and(|p| p.guest.rect != w.rect))
            .map(|(w, _)| w.clone())
            .collect();
        for w in moved {
            let p = &self.popups[&w.id];
            let pos = (p.popup.xdg_popup().version() >= 3).then(|| self.popup_positioner(&w, p.parent)).flatten();
            match pos {
                Some(pos) => {
                    let p = self.popups.get_mut(&w.id).unwrap();
                    p.popup.reposition(&pos, 0);
                    p.guest = w;
                }
                None => {
                    self.popups.remove(&w.id);
                }
            }
        }
        for (w, parent) in wanted {
            if !self.popups.contains_key(&w.id) && self.tops.get(&parent).is_some_and(|m| m.p.configured) {
                if let Some(p) = self.make_popup(qh, w.clone(), parent) {
                    self.popups.insert(w.id, p);
                }
            }
        }
    }

    /// The app shows no window: wait a moment for a new one (Mac apps run on with none), then exit;
    /// a minute where it has shown none yet (it may be launching).
    fn on_no_windows(&mut self, hidden: &[u64]) {
        if self.tops.values().any(|m| m.minimized && hidden.contains(&m.guest.id)) {
            return; // minimized ones are still the app's windows
        }
        if !self.tops.is_empty() {
            self.tops.clear();
        }
        self.popups.clear();
        if self.missing_since.is_none() {
            self.missing_since = Some(Instant::now());
            let wait = if self.shown_any { Duration::from_millis(1500) } else { Duration::from_secs(60) };
            let timer = calloop::timer::Timer::from_duration(wait);
            let _ = self.loop_handle.insert_source(timer, |_, _, st: &mut State| {
                if st.tops.is_empty() && st.missing_since.is_some() {
                    st.exit = true;
                }
                calloop::timer::TimeoutAction::Drop
            });
        }
    }

    fn make_popup(&self, qh: &QueueHandle<Self>, guest: GuestWindow, parent: u64) -> Option<PopupWin> {
        let main = self.tops.get(&parent)?;
        let pos = self.popup_positioner(&guest, parent)?;
        // A menu (a context menu, a pop-up button's) or a pop-over that opened at a click grabs
        // as a Linux menu does: a click anywhere outside it closes it.
        let grab = (guest.layer == MENU_LAYER || (guest.layer == 0 && self.is_real(&guest) == Some(false)))
            && !self.no_grab.contains(&guest.id)
            && self.last_press.is_some_and(|(_, at)| at.elapsed() < Duration::from_millis(1500));
        let _ = qh;
        let (popup, grabbed) = self.new_popup(main.window.xdg_surface(), &pos, grab)?;
        Some(PopupWin { popup, p: Present { born: Some(Instant::now()), ..Present::default() }, guest, parent, grabbed })
    }

    /// Where guest window `guest` shows, as a popup of toplevel `parent`.
    fn popup_positioner(&self, guest: &GuestWindow, parent: u64) -> Option<XdgPositioner> {
        let main = self.tops.get(&parent)?;
        let (mw, mh) = self.top_size(parent)?;
        // Where the popup's top-left goes on the parent's surface. A menu dropped from the
        // guest's menu bar (and its submenus) is placed against our menu strip, whose origin is the
        // guest screen's; anything else is placed relative to the Mac window.
        let (px, py) = if self.menubar_mode && guest.layer > 0 {
            (guest.rect.x, guest.rect.y)
        } else {
            (guest.rect.x - main.guest.rect.x, guest.rect.y - main.guest.rect.y + self.strip_h())
        };
        // The anchor must lie on the parent; the offset carries the rest.
        let ax = px.clamp(0, mw as i32 - 1);
        let ay = py.clamp(0, mh as i32 - 1);
        let pos = XdgPositioner::new(&self.xdg_shell).ok()?;
        pos.set_size(guest.rect.w, guest.rect.h);
        pos.set_anchor_rect(ax, ay, 1, 1);
        pos.set_anchor(Anchor::TopLeft);
        pos.set_gravity(Gravity::BottomRight);
        pos.set_offset(px - ax, py - ay);
        // Kept on the Linux screen: where it lands does not change where its clicks go in the
        // guest (they map from the popup's own corner).
        pos.set_constraint_adjustment(
            ConstraintAdjustment::SlideX | ConstraintAdjustment::SlideY | ConstraintAdjustment::FlipX | ConstraintAdjustment::FlipY,
        );
        // A popup moved in place keeps its place relative to the parent as the parent moves.
        if pos.version() >= 3 {
            pos.set_reactive();
        }
        Some(pos)
    }

    fn mark_dirty(&mut self, t: Target) {
        let Some(p) = self.present_mut(t) else { return };
        p.dirty = true;
        if p.configured && !p.frame_pending {
            self.draw(t);
        }
    }

    /// Whether guest window `g` draws from its own captured frame rather than the VNC screen: one
    /// of its current size.
    fn captured(&self, g: &GuestWindow) -> bool {
        self.dma_shown(g)
            || self
                .window_frames
                .lock()
                .unwrap()
                .get(&g.id)
                .is_some_and(|f| (f.width as i32, f.height as i32) == (g.rect.w, g.rect.h))
    }

    /// Whether guest window `g` shows a dma-buf frame of its current size.
    fn dma_shown(&self, g: &GuestWindow) -> bool {
        self.dma
            .get(&g.id)
            .and_then(|d| d.shown)
            .is_some_and(|(_, (w, h))| (w as i32, h as i32) == (g.rect.w, g.rect.h))
    }

    /// A new captured frame of a guest window: shown at once where it is a dma-buf, else redrawn.
    fn on_captured(&mut self, frame: capture::Frame) {
        let id = match frame {
            capture::Frame::Agent(line) => return self.on_agent_line(&line),
            capture::Frame::Pixels { window } => window,
            capture::Frame::DmaBuf { window, slot, size, stride, fd } => {
                if !self.show_dma(window, slot, size, stride, fd) {
                    if let Some(c) = &self.capture {
                        c.release(window, slot);
                    }
                }
                return;
            }
        };
        if self.tops.contains_key(&id) {
            self.mark_dirty(Target::Top(id));
        } else if self.popups.contains_key(&id) {
            self.mark_dirty(Target::Popup(id));
        }
    }

    /// Shows dma-buf slot `slot` of guest window `window` on the surface that shows the window
    /// (its toplevel's content subsurface, or its popup): whether it did. The slot is the
    /// compositor's from here until its buffer's release.
    fn show_dma(&mut self, window: u64, slot: u32, size: (u32, u32), stride: u32,
                fd: Option<std::os::fd::OwnedFd>) -> bool {
        let qh = self.qh.clone();
        let (surface, rect, is_main) = if let Some(m) = self.tops.get(&window) {
            (m.content.1.clone(), m.guest.rect, true)
        } else if let Some(p) = self.popups.get(&window).filter(|p| p.p.configured) {
            (p.popup.wl_surface().clone(), p.guest.rect, false)
        } else {
            return false;
        };
        if (size.0 as i32, size.1 as i32) != (rect.w, rect.h) {
            return false; // a frame of the window's old size: the VNC crop shows it meanwhile
        }
        let d = self.dma.entry(window).or_default();
        if let Some(fd) = fd {
            let Some(params) = self.dmabuf.as_ref().and_then(|s| s.create_params(&qh).ok()) else { return false };
            use std::os::fd::AsFd as _;
            params.add(fd.as_fd(), 0, 0, stride, DRM_MOD_LINEAR);
            let (buffer, _) = params.create_immed(size.0 as i32, size.1 as i32, DRM_FORMAT_ARGB8888,
                                                  zwp_linux_buffer_params_v1::Flags::empty(), &qh);
            self.dma_buffers.insert(buffer.id(), (window, slot));
            if let Some((old, _, _)) = d.buffers.insert(slot, (buffer, size, fd)) {
                self.dma_buffers.remove(&old.id());
                old.destroy();
            }
        }
        let Some((buffer, _, _)) = d.buffers.get(&slot) else { return false };
        let was_shown = d.shown.is_some();
        if let Some((old, _)) = d.shown.filter(|&(old, _)| old != slot) {
            if std::mem::take(&mut d.released_early) {
                if let Some(c) = &self.capture {
                    c.release(window, old);
                }
            }
        }
        d.released_early = false;
        d.shown = Some((slot, size));
        surface.attach(Some(buffer), 0, 0);
        surface.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
        surface.commit();
        if is_main && !was_shown {
            // The toplevel's surface stops drawing the window: it shows on the subsurface now.
            self.mark_dirty(Target::Top(window));
        }
        true
    }

    /// Takes guest window `window`'s dma-buf frame off `surface` (its size changed, or it went).
    fn hide_dma(&mut self, window: u64, surface: &wl_surface::WlSurface) {
        if let Some(d) = self.dma.get_mut(&window) {
            if let Some((slot, _)) = d.shown.take() {
                if std::mem::take(&mut d.released_early) {
                    if let Some(c) = &self.capture {
                        c.release(window, slot);
                    }
                }
                surface.attach(None, 0, 0);
                surface.commit();
            }
        }
    }

    fn on_frame(&mut self, damage: Rect) {
        let strip = self.strip_h();
        let menubar_live = strip > 0 && self.app_frontmost && damage.y < strip && self.strip.is_none();
        let hit: Vec<u64> = self
            .tops
            .values()
            .filter(|m| menubar_live || (damage.intersects(&m.guest.rect) && !self.captured(&m.guest)))
            .map(|m| m.guest.id)
            .collect();
        for id in hit {
            self.mark_dirty(Target::Top(id));
        }
        let hit: Vec<u64> = self
            .popups
            .iter()
            .filter(|(_, p)| damage.intersects(&p.guest.rect) && !self.captured(&p.guest))
            .map(|(id, _)| *id)
            .collect();
        for id in hit {
            self.mark_dirty(Target::Popup(id));
        }
    }

    fn draw(&mut self, t: Target) {
        let fb = self.fb.clone();
        let fb = fb.lock().unwrap();

        // Refresh the menu strip from the guest's menu bar while our app owns it.
        if matches!(t, Target::Top(_)) && self.opts.menubar && self.app_frontmost && fb.width > 0 && self.strip.is_none() {
            let w = fb.width as usize;
            self.menubar.clear();
            self.menubar.extend_from_slice(&fb.pixels[..w * MENUBAR_H as usize]);
            self.menubar_w = w;
            let extent = paint::menu_extent(&self.menubar, w, MENUBAR_H as usize);
            if extent.abs_diff(self.menu_w) > 8 {
                self.menu_w = extent;
            }
        }

        let (size, surface) = match &t {
            Target::Top(id) => {
                let Some(size) = self.top_size(*id) else { return };
                (size, self.tops[id].window.wl_surface().clone())
            }
            Target::Popup(id) => {
                let Some(p) = self.popups.get(id) else { return };
                ((p.guest.rect.w as u32, p.guest.rect.h as u32), p.popup.wl_surface().clone())
            }
        };
        let (w, h) = size;
        if w == 0 || h == 0 {
            return;
        }
        let strip = self.strip_h() as usize;
        let (guest_id, guest_rect, guest_layer) = match &t {
            Target::Top(id) => (*id, self.tops[id].guest.rect, self.tops[id].guest.layer),
            Target::Popup(id) => (*id, self.popups[id].guest.rect, self.popups[id].guest.layer),
        };
        // The window's own captured frame, where there is one of its size: whole, even where other
        // guest windows cover it.
        let frames = self.window_frames.clone();
        let frames = frames.lock().unwrap();
        let own = frames
            .get(&guest_id)
            .filter(|f| (f.width as i32, f.height as i32) == (guest_rect.w, guest_rect.h));
        // A frame shown as a dma-buf is the compositor's to draw: nothing here.
        let guest = GuestWindow { id: guest_id, pid: 0, app: String::new(), layer: 0, rect: guest_rect };
        let on_dma = self.dma_shown(&guest);
        // A captured frame carries the window's shape in its alpha; the VNC crop is rounded here.
        let draw_window = |px: &mut [u32], dy: usize, mask: &CornerMask| match own {
            _ if on_dma => {}
            Some(f) => paint::copy(px, w as usize, 0, dy, f),
            None => paint::blit(px, w as usize, 0, dy, &fb, guest_rect, Some(mask), [true; 4]),
        };
        if on_dma && matches!(t, Target::Popup(_)) {
            // The popup's surface shows the dma-buf itself.
            return;
        }
        // A new window whose capture has not sent its first frame yet: a popup shows nothing
        // until it does, a toplevel only its menu strip; a redraw is set for the grace's end.
        let born = self.present_mut(t).and_then(|p| p.born);
        // A pop-over (a popup of the window layer) draws from the screen meanwhile: the window's
        // own frames already show it, cut at the window's edge.
        let popover = matches!(t, Target::Popup(_)) && guest_layer == 0;
        let waiting = self.capture.is_some()
            && !popover
            && own.is_none()
            && !on_dma
            && born.is_some_and(|b| b.elapsed() < CAPTURE_GRACE);
        if waiting {
            let p = self.present_mut(t).unwrap();
            if !p.grace_timer {
                p.grace_timer = true;
                let left = CAPTURE_GRACE.saturating_sub(born.unwrap().elapsed());
                let timer = calloop::timer::Timer::from_duration(left);
                let _ = self.loop_handle.insert_source(timer, move |_, _, st: &mut State| {
                    if let Some(p) = st.present_mut(t) {
                        p.grace_timer = false;
                    }
                    st.mark_dirty(t);
                    calloop::timer::TimeoutAction::Drop
                });
            }
            if matches!(t, Target::Popup(_)) {
                return;
            }
        }
        let draw_window = |px: &mut [u32], dy: usize, mask: &CornerMask| if !waiting { draw_window(px, dy, mask) };
        if !on_dma {
            // A dma-buf frame of an old size: the window is drawn here until a new one comes.
            match &t {
                Target::Top(id) => {
                    let content = self.tops[id].content.1.clone();
                    self.hide_dma(guest_id, &content);
                }
                Target::Popup(_) => {
                    if let Some(d) = self.dma.get_mut(&guest_id) {
                        // The shm buffer below replaces it.
                        if let (Some((slot, _)), true) = (d.shown.take(), std::mem::take(&mut d.released_early)) {
                            if let Some(c) = &self.capture {
                                c.release(guest_id, slot);
                            }
                        }
                    }
                }
            }
        }
        let present = match t {
            Target::Top(id) => &mut self.tops.get_mut(&id).unwrap().p,
            Target::Popup(id) => &mut self.popups.get_mut(&id).unwrap().p,
        };
        if present.size != size {
            present.buffer = None;
            present.size = size;
        }
        let stride = w as i32 * 4;
        let buffer = present.buffer.get_or_insert_with(|| {
            self.pool.create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888).expect("buffer").0
        });
        let canvas = match self.pool.canvas(buffer) {
            Some(c) => c,
            None => {
                // The compositor still holds the last buffer: draw into a second one.
                let (b, c) =
                    self.pool.create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888).expect("buffer");
                *buffer = b;
                c
            }
        };
        // SAFETY: the shm pool is page-aligned, so the canvas is u32-aligned and fully covered.
        let (pre, px, _) = unsafe { canvas.align_to_mut::<u32>() };
        assert!(pre.is_empty());
        px.fill(0);

        match &t {
            Target::Top(_) => {
                let g = guest_rect;
                if let (true, Some(st), Target::Top(id)) = (strip > 0, &self.strip, &t) {
                    let open = self.open_menus.first().filter(|m| m.top == *id).map(|m| m.path[0]);
                    let hover = self.strip_hover.filter(|(t, _)| t == id).map(|(_, i)| i);
                    let sw = w as usize;
                    let pixels = st.draw(&self.menu_style, sw as i32, strip as i32, open, hover);
                    px[..sw * strip].copy_from_slice(&pixels);
                    paint::round(px, sw, 0, 0, sw, strip, &self.strip_mask, [true, true, false, false]);
                } else if strip > 0 && !self.menubar.is_empty() {
                    let sw = (w as usize).min(self.menubar_w);
                    for y in 0..strip {
                        for x in 0..sw {
                            px[y * w as usize + x] = self.menubar[y * self.menubar_w + x] | 0xff00_0000;
                        }
                    }
                    paint::round(px, w as usize, 0, 0, sw, strip, &self.strip_mask, [true, true, false, false]);
                }
                let _ = g;
                draw_window(px, strip, &self.window_mask);
            }
            Target::Popup(_) => {
                draw_window(px, 0, &self.popup_mask);
            }
        }
        drop(frames);
        drop(fb);

        surface.damage_buffer(0, 0, w as i32, h as i32);
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        let present = self.present_mut(t).unwrap();
        present.buffer.as_ref().unwrap().attach_to(&surface).expect("attach");
        surface.commit();
        present.frame_pending = true;
        present.dirty = false;
    }

    // MARK: native menu bar

    /// A line of the agent's other than a frame: the menu bar's titles, or a menu's items.
    fn on_agent_line(&mut self, line: &str) {
        let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
        match kind {
            "menubar" if self.opts.menubar => {
                let titles: Vec<String> = serde_json::from_str(rest).unwrap_or_default();
                if titles.len() < 2 || titles == self.menu_titles {
                    return;
                }
                self.close_menus(0);
                self.menu_cache.clear();
                let strip = menu::Strip::new(&self.menu_style, &titles);
                self.menu_w = strip.width as usize;
                self.strip = Some(strip);
                // Read every menu now, so each opens at once.
                if let Some(c) = &self.capture {
                    for i in 1..titles.len() {
                        c.command(&format!("menu {i}"));
                    }
                }
                self.menu_titles = titles;
                let tops: Vec<u64> = self.tops.keys().copied().collect();
                for id in tops {
                    self.mark_dirty(Target::Top(id));
                }
            }
            "windows" => {
                let ids: Vec<u64> = serde_json::from_str(rest).unwrap_or_default();
                self.real_windows = Some(ids.into_iter().collect());
                self.reclass();
            }
            "menu" => {
                let (path, json) = rest.split_once(' ').unwrap_or((rest, "[]"));
                let items = menu::parse_items(json, self.opts.ctrl_is_cmd);
                self.menu_cache.insert(path.to_string(), items.clone());
                if let Some((top, p, level)) = self.pending_menu.clone() {
                    if path_str(&p) == path && level == self.open_menus.len() {
                        self.pending_menu = None;
                        self.open_menu(top, p, level, false);
                        return;
                    }
                }
                // An open menu read again as it opened: show what it holds now.
                if let Some(level) = self.open_menus.iter().position(|m| path_str(&m.path) == path) {
                    if self.open_menus[level].items != items {
                        let (top, p) = (self.open_menus[level].top, self.open_menus[level].path.clone());
                        let same_size = {
                            let l = menu::MenuLayout::new(&self.menu_style, &items);
                            (l.w, l.h) == (self.open_menus[level].layout.w, self.open_menus[level].layout.h)
                        };
                        if same_size {
                            let m = &mut self.open_menus[level];
                            m.layout = menu::MenuLayout::new(&self.menu_style, &items);
                            m.items = items;
                            self.open_menus.truncate(level + 1);
                            self.draw_menu(level);
                        } else {
                            self.open_menu(top, p, level, false);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// A popup of `parent` placed by `pos`, grabbing with the last press where `grab`.
    fn new_popup(&self, parent: &smithay_client_toolkit::reexports::protocols::xdg::shell::client::xdg_surface::XdgSurface,
                 pos: &XdgPositioner, grab: bool) -> Option<(Popup, bool)> {
        let surface = Surface::new(&self.compositor, &self.qh).ok()?;
        let popup = Popup::from_surface(Some(parent), pos, &self.qh, surface, &self.xdg_shell).ok()?;
        let mut grabbed = false;
        if let (true, Some(seat), Some((serial, _))) = (grab, &self.seat, self.last_press) {
            popup.xdg_popup().grab(seat, serial);
            grabbed = true;
        }
        popup.wl_surface().commit();
        Some((popup, grabbed))
    }

    /// Opens the menu at `path` as level `level` (closing those at and past it), hanging from
    /// toplevel `top`'s strip or from the item of the level before. It shows the items last read
    /// at once and reads them again (`refresh`); a menu never read opens once it is.
    fn open_menu(&mut self, top: u64, path: Vec<usize>, level: usize, refresh: bool) {
        self.close_menus(level);
        let key = path_str(&path);
        if refresh {
            if let Some(c) = &self.capture {
                c.command(&format!("menu {key}"));
            }
        }
        let Some(items) = self.menu_cache.get(&key).cloned() else {
            self.pending_menu = Some((top, path, level));
            return;
        };
        if items.is_empty() {
            return;
        }
        let layout = menu::MenuLayout::new(&self.menu_style, &items);
        let Ok(pos) = XdgPositioner::new(&self.xdg_shell) else { return };
        pos.set_size(layout.w, layout.h);
        let parent = if level == 0 {
            let Some((x0, x1)) = self.strip.as_ref().and_then(|s| s.span(path[0])) else { return };
            let Some(t) = self.tops.get(&top) else { return };
            pos.set_anchor_rect(x0, 0, x1 - x0, self.strip_h());
            pos.set_anchor(Anchor::BottomLeft);
            pos.set_gravity(Gravity::BottomRight);
            pos.set_offset(0, 2);
            pos.set_constraint_adjustment(ConstraintAdjustment::SlideX | ConstraintAdjustment::FlipY | ConstraintAdjustment::ResizeY);
            t.window.xdg_surface().clone()
        } else {
            let Some(prev) = self.open_menus.get(level - 1) else { return };
            let n = prev.hover.unwrap_or(0);
            let (y0, y1) = prev.layout.row(n).unwrap_or((0, 1));
            pos.set_anchor_rect(0, y0, prev.layout.w, y1 - y0);
            pos.set_anchor(Anchor::TopRight);
            pos.set_gravity(Gravity::BottomRight);
            pos.set_offset(-4, -6);
            pos.set_constraint_adjustment(ConstraintAdjustment::FlipX | ConstraintAdjustment::SlideY | ConstraintAdjustment::ResizeY);
            prev.popup.xdg_surface().clone()
        };
        let Some((popup, _)) = self.new_popup(&parent, &pos, true) else { return };
        self.open_menus.push(OpenMenu { path, top, popup, items, layout, hover: None, configured: false, buffer: None });
        if level == 0 {
            self.mark_dirty(Target::Top(top));
        }
    }

    /// Closes the open menus at level `level` and past it.
    fn close_menus(&mut self, level: usize) {
        if self.pending_menu.as_ref().is_some_and(|(_, _, l)| *l >= level) {
            self.pending_menu = None;
        }
        if self.open_menus.len() <= level {
            return;
        }
        let top = self.open_menus[0].top;
        self.open_menus.truncate(level);
        if level == 0 {
            self.mark_dirty(Target::Top(top));
        }
    }

    fn draw_menu(&mut self, level: usize) {
        let Some(m) = self.open_menus.get_mut(level) else { return };
        if !m.configured {
            return;
        }
        let pixels = m.layout.draw(&self.menu_style, &m.items, m.hover);
        let (w, h) = (m.layout.w, m.layout.h);
        let Ok((buffer, canvas)) = self.pool.create_buffer(w, h, w * 4, wl_shm::Format::Argb8888) else { return };
        for (dst, p) in canvas.chunks_exact_mut(4).zip(&pixels) {
            dst.copy_from_slice(&p.to_ne_bytes());
        }
        let surface = m.popup.wl_surface();
        if buffer.attach_to(surface).is_ok() {
            surface.damage_buffer(0, 0, w, h);
            surface.commit();
        }
        m.buffer = Some(buffer);
    }

    /// Presses the item `n` of open menu `level`: its submenu opens, else the agent presses it.
    fn pick(&mut self, level: usize, n: usize) {
        let Some(m) = self.open_menus.get(level) else { return };
        let item = &m.items[n];
        if !item.enabled || item.separator {
            return;
        }
        let mut path = m.path.clone();
        path.push(item.index);
        if item.submenu {
            let top = m.top;
            self.open_menu(top, path, level + 1, true);
            return;
        }
        if let Some(c) = &self.capture {
            c.command(&format!("press {}", path_str(&path)));
        }
        self.close_menus(0);
    }

    /// Lights item `n` of open menu `level`, opening its submenu where it has one.
    fn hover_menu(&mut self, level: usize, n: Option<usize>) {
        let Some(m) = self.open_menus.get_mut(level) else { return };
        if m.hover == n {
            return;
        }
        m.hover = n;
        let sub = n.map(|n| &m.items[n]).filter(|i| i.submenu && i.enabled).map(|i| {
            let mut p = m.path.clone();
            p.push(i.index);
            p
        });
        let top = m.top;
        self.draw_menu(level);
        match sub {
            Some(p) if self.open_menus.get(level + 1).is_none_or(|c| c.path != p) => self.open_menu(top, p, level + 1, true),
            Some(_) => {}
            None => self.close_menus(level + 1),
        }
    }

    fn menu_pointer(&mut self, level: usize, ev: &PointerEvent) {
        let (x, y) = (ev.position.0 as i32, ev.position.1 as i32);
        let Some(m) = self.open_menus.get(level) else { return };
        let inside = x >= 0 && x < m.layout.w;
        let n = if inside { m.layout.at(&m.items, y) } else { None };
        match ev.kind {
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                if let Some(p) = &self.pointer {
                    let _ = p.set_cursor(&self.conn, CursorIcon::Default);
                }
                self.hover_menu(level, n)
            }
            PointerEventKind::Leave { .. } => {
                // Keep the item whose submenu is open lit; else nothing is.
                if self.open_menus.len() == level + 1 {
                    self.hover_menu(level, None);
                }
            }
            PointerEventKind::Release { button: BTN_LEFT | BTN_RIGHT, .. } => {
                if let Some(n) = n {
                    self.pick(level, n);
                }
            }
            _ => {}
        }
    }

    /// The pointer over toplevel `top`'s native strip.
    fn strip_pointer(&mut self, top: u64, x: f64, ev: &PointerEvent) {
        let at = self.strip.as_ref().and_then(|s| s.at(x as i32));
        let open = self.open_menus.first().map(|m| (m.top, m.path[0]));
        match ev.kind {
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                if let Some(p) = &self.pointer {
                    let _ = p.set_cursor(&self.conn, CursorIcon::Default);
                }
                let hover = at.map(|i| (top, i));
                if hover != self.strip_hover {
                    self.strip_hover = hover;
                    self.mark_dirty(Target::Top(top));
                }
                // A menu is open: moving along the strip opens the one under the pointer.
                if let (Some((t, i)), Some(a)) = (open, at) {
                    if t == top && i != a {
                        self.open_menu(top, vec![a], 0, true);
                    }
                }
            }
            PointerEventKind::Leave { .. } => {
                if self.strip_hover.take().is_some() {
                    self.mark_dirty(Target::Top(top));
                }
            }
            PointerEventKind::Press { button: BTN_LEFT, .. } => match at {
                Some(a) if open == Some((top, a)) => self.close_menus(0),
                Some(a) => self.open_menu(top, vec![a], 0, true),
                None => self.close_menus(0),
            },
            _ => {}
        }
    }

    /// A key while native menus are open: they take it (arrows, Enter, Escape) rather than the
    /// guest.
    fn menu_key(&mut self, key: u32) {
        let Some(level) = self.open_menus.len().checked_sub(1) else { return };
        let m = &self.open_menus[level];
        let pickable: Vec<usize> = (0..m.items.len()).filter(|&n| !m.items[n].separator && m.items[n].enabled).collect();
        let pos = m.hover.and_then(|h| pickable.iter().position(|&n| n == h));
        const ESC: u32 = 1;
        const ENTER: u32 = 28;
        const KP_ENTER: u32 = 96;
        const UP: u32 = 103;
        const LEFT: u32 = 105;
        const RIGHT: u32 = 106;
        const DOWN: u32 = 108;
        match key {
            ESC => self.close_menus(level),
            UP | DOWN if !pickable.is_empty() => {
                let next = match (key, pos) {
                    (DOWN, Some(p)) => (p + 1) % pickable.len(),
                    (UP, Some(p)) => (p + pickable.len() - 1) % pickable.len(),
                    (DOWN, None) => 0,
                    _ => pickable.len() - 1,
                };
                let n = pickable[next];
                let m = &mut self.open_menus[level];
                m.hover = Some(n);
                self.close_menus(level + 1);
                self.draw_menu(level);
            }
            ENTER | KP_ENTER => {
                if let Some(n) = m.hover {
                    self.pick(level, n);
                }
            }
            RIGHT => match m.hover.map(|n| m.items[n].submenu) {
                Some(true) => {
                    let n = m.hover.unwrap();
                    self.pick(level, n);
                    if let Some(c) = self.open_menus.get_mut(level + 1) {
                        c.hover = c.items.iter().position(|i| !i.separator && i.enabled);
                    }
                    self.draw_menu(level + 1);
                }
                _ => self.step_strip(1),
            },
            LEFT if level > 0 => self.close_menus(level),
            LEFT => self.step_strip(-1),
            _ => {}
        }
    }

    /// Opens the strip's menu `dir` places from the open one.
    fn step_strip(&mut self, dir: i32) {
        let (Some(first), Some(strip)) = (self.open_menus.first(), &self.strip) else { return };
        let (top, cur) = (first.top, first.path[0]);
        let ids: Vec<usize> = strip.items.iter().map(|(i, ..)| *i).collect();
        let Some(p) = ids.iter().position(|&i| i == cur) else { return };
        let next = ids[(p as i32 + dir).rem_euclid(ids.len() as i32) as usize];
        self.open_menu(top, vec![next], 0, true);
    }

    fn on_pointer(&mut self, events: &[PointerEvent]) {
        for ev in events {
            if let PointerEventKind::Press { serial, .. } = ev.kind {
                self.last_press = Some((serial, Instant::now()));
            }
            if let Some(level) = self.open_menus.iter().position(|m| m.popup.wl_surface() == &ev.surface) {
                self.menu_pointer(level, ev);
                continue;
            }
            let Some(target) = self.target_of(&ev.surface) else { continue };
            let (x, y) = ev.position;
            // The native strip is ours: the guest never sees the pointer there.
            if let Target::Top(id) = target {
                let on_strip = self.tops.get(&id).is_some_and(|m| m.window.wl_surface() == &ev.surface)
                    && y < self.strip_h() as f64;
                if self.strip.is_some() && on_strip {
                    self.strip_pointer(id, x, ev);
                    continue;
                }
                if self.strip_hover.is_some_and(|(t, _)| t == id) {
                    self.strip_hover = None;
                    self.mark_dirty(Target::Top(id));
                }
            }
            // The main window's content subsurface sits below the menu strip.
            let y = if self.tops.values().any(|m| m.content.1 == ev.surface) { y + self.strip_h() as f64 } else { y };
            match ev.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(p) = &self.pointer {
                        let _ = p.set_cursor(&self.conn, CursorIcon::Default);
                    }
                    self.send_pointer(&target, x, y);
                }
                PointerEventKind::Leave { .. } => {}
                PointerEventKind::Motion { .. } => {
                    if let Target::Top(id) = target {
                        self.last_pos = (id, x, y);
                    }
                    self.send_pointer(&target, x, y)
                }
                PointerEventKind::Press { button, serial, .. } | PointerEventKind::Release { button, serial, .. } => {
                    let pressed = matches!(ev.kind, PointerEventKind::Press { .. });
                    let bit = match button {
                        BTN_LEFT => 1,
                        BTN_MIDDLE => 2,
                        BTN_RIGHT => 4,
                        _ => continue,
                    };
                    if let (Target::Top(id), true) = (target, pressed && self.buttons == 0 && y >= self.strip_h() as f64) {
                        if let Some(m) = self.tops.get(&id) {
                            self.press = Some((id, (m.guest.rect.x, m.guest.rect.y), serial));
                        }
                    }
                    if pressed { self.buttons |= bit } else { self.buttons &= !bit }
                    self.send_pointer(&target, x, y);
                    if self.buttons == 0 {
                        self.press = None;
                    }
                }
                PointerEventKind::Axis { horizontal, vertical, .. } => {
                    let steps = |a: smithay_client_toolkit::seat::pointer::AxisScroll| {
                        if a.value120 != 0 { a.value120 as f64 / 120.0 } else { a.absolute / 15.0 }
                    };
                    self.scroll_acc.0 += steps(horizontal);
                    self.scroll_acc.1 += steps(vertical);
                    let Some((gx, gy)) = self.to_guest(&target, x, y) else { continue };
                    let b = self.buttons;
                    let click = |bit: u8| {
                        self.input.pointer(b | bit, gx, gy);
                        self.input.pointer(b, gx, gy);
                    };
                    // VNC buttons 4/5 scroll up/down, 6/7 left/right; Wayland's positive is down/right.
                    while self.scroll_acc.1 >= 1.0 { click(16); self.scroll_acc.1 -= 1.0; }
                    while self.scroll_acc.1 <= -1.0 { click(8); self.scroll_acc.1 += 1.0; }
                    while self.scroll_acc.0 >= 1.0 { click(64); self.scroll_acc.0 -= 1.0; }
                    while self.scroll_acc.0 <= -1.0 { click(32); self.scroll_acc.0 += 1.0; }
                }
            }
        }
    }

    /// Ends the guest's drag where it started and lets the compositor move the Linux window,
    /// using the still-held press's serial.
    fn hand_off_move(&mut self, top: u64, serial: u32) {
        let (_, x, y) = self.last_pos;
        self.buttons = 0;
        self.send_pointer(&Target::Top(top), x, y); // button up, at the press-time mapping
        self.press = None;
        if let (Some(m), Some(seat)) = (self.tops.get(&top), &self.seat) {
            m.window.move_(seat, serial);
        }
    }

    fn send_pointer(&self, target: &Target, x: f64, y: f64) {
        if let Some((gx, gy)) = self.to_guest(target, x, y) {
            self.input.pointer(self.buttons, gx, gy);
        }
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, factor: i32) {
        if factor != 1 {
            eprintln!("ferry: output scale {factor}: the prototype draws at 1x, so the window is scaled up");
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        let Some(t) = self.target_of(surface) else { return };
        let Some(p) = self.present_mut(t) else { return };
        p.frame_pending = false;
        if p.dirty {
            self.draw(t);
        }
    }
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for State {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        let Some(id) = self.tops.iter().find(|(_, m)| &m.window == window).map(|(id, _)| *id) else { return };
        // The Mac window closes; its toplevel goes when the guest's window list drops it, and
        // the app's last one ends CoreFerry. Without the agent, close the Linux side only.
        match &self.capture {
            Some(c) => c.close(id),
            None => self.exit = true,
        }
    }
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window, _: WindowConfigure, _: u32) {
        // The Mac window decides the size; we draw at that size whatever the compositor suggests.
        let Some(id) = self.tops.iter().find(|(_, m)| &m.window == window).map(|(id, _)| *id) else { return };
        self.tops.get_mut(&id).unwrap().p.configured = true;
        self.mark_dirty(Target::Top(id));
    }
}

impl PopupHandler for State {
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, popup: &Popup, cfg: PopupConfigure) {
        if std::env::var_os("FERRY_DEBUG").is_some() {
            let id = self.popups.iter().find(|(_, p)| &p.popup == popup).map(|(id, p)| (*id, p.guest.rect));
            eprintln!("ferry: popup {id:?} configured at {:?} size {}x{}", cfg.position, cfg.width, cfg.height);
        }
        if let Some(level) = self.open_menus.iter().position(|m| &m.popup == popup) {
            self.open_menus[level].configured = true;
            self.draw_menu(level);
            return;
        }
        let Some(id) = self.popups.iter().find(|(_, p)| &p.popup == popup).map(|(id, _)| *id) else { return };
        self.popups.get_mut(&id).unwrap().p.configured = true;
        self.mark_dirty(Target::Popup(id));
    }
    fn done(&mut self, _: &Connection, qh: &QueueHandle<Self>, popup: &Popup) {
        // A native menu: a click outside closed it (and those it opened).
        if let Some(level) = self.open_menus.iter().position(|m| &m.popup == popup) {
            self.close_menus(level);
            return;
        }
        let Some(id) = self.popups.iter().find(|(_, p)| &p.popup == popup).map(|(id, _)| *id) else { return };
        let p = self.popups.remove(&id).unwrap();
        if !p.grabbed {
            return;
        }
        if p.p.born.is_some_and(|b| b.elapsed() < Duration::from_millis(250)) {
            // The compositor refused the grab at once (no recent press of ours): show it
            // without one.
            self.no_grab.insert(id);
            if let Some(again) = self.make_popup(qh, p.guest, p.parent) {
                self.popups.insert(id, again);
            }
        } else {
            // A click outside it: close the guest's menu, as a click elsewhere in macOS would.
            self.input.key(0x01, true);
            self.input.key(0x01, false);
        }
    }
}

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.seat.get_or_insert(seat);
    }
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, cap: Capability) {
        self.seat.get_or_insert(seat.clone());
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = Some(seat.get_keyboard(qh, KbdData));
        }
        if cap == Capability::Pointer && self.pointer.is_none() {
            let cursor_surface = self.compositor.create_surface(qh);
            self.pointer = self
                .seat_state
                .get_pointer_with_theme::<_, ()>(qh, &seat, self.shm.wl_shm(), cursor_surface, ThemeSpec::default())
                .ok();
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Keyboard {
            if let Some(k) = self.keyboard.take() {
                k.release();
            }
        }
        if cap == Capability::Pointer {
            self.pointer = None;
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

/// User data for our wl_keyboard: we read raw evdev key codes, with no xkb keymap.
struct KbdData;

impl smithay_client_toolkit::dispatch2::Dispatch2<wl_keyboard::WlKeyboard, State> for KbdData {
    fn event(&self, state: &mut State, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &Connection,
             _: &QueueHandle<State>) {
        use smithay_client_toolkit::reexports::client::WEnum;
        match event {
            wl_keyboard::Event::Enter { surface, .. } => {
                if state.open_menus.iter().any(|m| m.popup.wl_surface() == &surface) {
                    state.focused = true;
                } else if let Some(Target::Popup(_)) = state.target_of(&surface) {
                    state.focused = true;
                } else if let Some(Target::Top(id)) = state.target_of(&surface) {
                    if !state.focused || state.focused_top != Some(id) {
                        state.activate_in_guest(id);
                    }
                    state.focused = true;
                    state.focused_top = Some(id);
                }
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                let ours = state.target_of(&surface).is_some()
                    || state.open_menus.iter().any(|m| m.popup.wl_surface() == &surface);
                if ours {
                    state.focused = false;
                    state.release_all_keys();
                    // The keyboard left CoreFerry, not just moved to one of its menus (which takes
                    // it as it opens): close the guest's open menu, as nothing else would.
                    let timer = calloop::timer::Timer::from_duration(Duration::from_millis(120));
                    let _ = state.loop_handle.insert_source(timer, |_, _, st: &mut State| {
                        if !st.focused {
                            st.close_menus(0);
                            if !st.popups.is_empty() {
                                st.input.key(0x01, true);
                                st.input.key(0x01, false);
                            }
                        }
                        calloop::timer::TimeoutAction::Drop
                    });
                }
            }
            wl_keyboard::Event::Key { key, state: WEnum::Value(ks), .. } if !state.open_menus.is_empty() => {
                if ks == wl_keyboard::KeyState::Pressed {
                    state.menu_key(key);
                }
            }
            wl_keyboard::Event::Key { key, state: WEnum::Value(ks), .. } => {
                // No repeat events exist at this level: macOS repeats a held key itself.
                let Some(q) = keymap::qnum(key, state.opts.ctrl_is_cmd) else { return };
                let down = ks == wl_keyboard::KeyState::Pressed;
                if down { state.held_keys.insert(q); } else { state.held_keys.remove(&q); }
                state.input.key(q, down);
            }
            _ => {} // keymap (its fd is closed on drop), modifiers, repeat info
        }
    }
}

impl PointerHandler for State {
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        self.on_pointer(events);
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        self.dmabuf.as_mut().expect("dma-buf protocol")
    }
    fn dmabuf_feedback(&mut self, _: &Connection, _: &QueueHandle<Self>,
                       _: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, _: DmabufFeedback) {}
    fn created(&mut self, _: &Connection, _: &QueueHandle<Self>,
               _: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, _: wl_buffer::WlBuffer) {}
    fn failed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1) {
        eprintln!("ferry: the compositor refused a dma-buf");
    }
    fn released(&mut self, _: &Connection, _: &QueueHandle<Self>, buffer: &wl_buffer::WlBuffer) {
        if let (Some(&(window, slot)), Some(c)) = (self.dma_buffers.get(&buffer.id()), &self.capture) {
            // The slot shown stays busy: it is released when the next frame replaces it.
            match self.dma.get_mut(&window) {
                Some(d) if d.shown.is_some_and(|(s, _)| s == slot) => d.released_early = true,
                _ => c.release(window, slot),
            }
        }
    }
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(State);
smithay_client_toolkit::delegate_dispatch2!(State);

fn main() -> Result<()> {
    let opts = parse_args()?;
    let mut event_loop: EventLoop<State> = EventLoop::try_new()?;
    let (tx, rx) = calloop::channel::channel::<Msg>();

    let fb = Arc::new(Mutex::new(Framebuffer { width: 0, height: 0, pixels: Vec::new() }));
    let frame_tx = tx.clone();
    let input = rfb::connect(&opts.vnc, fb.clone(), move |r| {
        let _ = frame_tx.send(Msg::Frame(r));
    })?;
    eprintln!("ferry: connected to the VM's display at {}", opts.vnc);
    guest_spawn(&opts.ssh, &format!("open -a {}", shell_quote(&opts.app)));
    {
        let (ssh, app) = (opts.ssh.clone(), opts.app.clone());
        std::thread::spawn(move || {
            if let Err(e) = desktop::ensure(&ssh, &app) {
                eprintln!("ferry: no desktop entry for {app}: {e:#}");
            }
        });
    }
    let window_frames = Arc::new(Mutex::new(capture::WindowFrames::new()));

    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let (globals, queue) = registry_queue_init(&conn)?;
    let qh = queue.handle();
    let dmabuf = if std::env::var_os("FERRY_NO_DMABUF").is_some() {
        None
    } else {
        Some(DmabufState::new(&globals, &qh)).filter(|d| d.version().is_some())
    };
    let mut capture = None;
    if let Some(socket) = &opts.surfaces {
        let frame_tx = tx.clone();
        match capture::start(&opts.ssh, &opts.app, socket, dmabuf.is_some(), window_frames.clone(), move |f| {
            let _ = frame_tx.send(Msg::Captured(f));
        }) {
            Ok(c) => {
                eprintln!("ferry: per-window frames from {socket}");
                capture = Some(c);
            }
            Err(e) => eprintln!("ferry: no per-window frames ({e:#}); drawing from the VM's screen"),
        }
    }
    spawn_watcher(&opts.ssh, &opts.app, tx)?;
    WaylandSource::new(conn.clone(), queue).insert(event_loop.handle()).map_err(|e| anyhow::anyhow!("{e}"))?;
    event_loop
        .handle()
        .insert_source(rx, |ev, _, state: &mut State| {
            if let calloop::channel::Event::Msg(m) = ev {
                match m {
                    Msg::Frame(r) => state.on_frame(r),
                    Msg::Captured(f) => state.on_captured(f),
                    Msg::Windows(w, hidden) => {
                        let qh = state.qh.clone();
                        state.on_windows(&qh, w, hidden)
                    }
                }
            }
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let shm = Shm::bind(&globals, &qh).context("wl_shm")?;
    let pool = SlotPool::new(4 << 20, &shm)?;
    let mut state = State {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        subcompositor: SubcompositorState::bind(
            CompositorState::bind(&globals, &qh).context("wl_compositor")?.wl_compositor().clone(),
            &globals,
            &qh,
        )
        .context("wl_subcompositor")?,
        compositor: CompositorState::bind(&globals, &qh).context("wl_compositor")?,
        xdg_shell: XdgShell::bind(&globals, &qh).context("xdg_wm_base")?,
        dmabuf,
        shm,
        pool,
        conn,
        qh,
        window_mask: CornerMask::new(opts.radius),
        popup_mask: CornerMask::new(opts.popup_radius),
        strip_mask: CornerMask::new(10),
        opts,
        fb,
        window_frames,
        capture,
        dma: HashMap::new(),
        dma_buffers: HashMap::new(),
        input,
        tops: HashMap::new(),
        popups: HashMap::new(),
        focused_top: None,
        menu_style: menu::Style::from_desktop(),
        menu_titles: Vec::new(),
        strip: None,
        menu_cache: HashMap::new(),
        open_menus: Vec::new(),
        pending_menu: None,
        strip_hover: None,
        last_press: None,
        no_grab: HashSet::new(),
        real_windows: None,
        first_seen: HashMap::new(),
        last_windows: None,
        started: Instant::now(),
        missing_since: None,
        shown_any: false,
        loop_handle: event_loop.handle(),
        app_frontmost: false,
        menubar_mode: false,
        menubar: Vec::new(),
        menubar_w: 0,
        menu_w: 0,
        seat: None,
        keyboard: None,
        pointer: None,
        focused: false,
        buttons: 0,
        press: None,
        last_pos: (0, 0.0, 0.0),
        held_keys: HashSet::new(),
        scroll_acc: (0.0, 0.0),
        exit: false,
    };
    while !state.exit {
        event_loop.dispatch(Duration::from_millis(100), &mut state)?;
    }
    Ok(())
}
