//! CoreFerry prototype: shows one macOS app from the VM as its own Wayland window.
//!
//! Frames: QEMU's VNC server (reims-vgpu reads each display back into QEMU's console).
//! Geometry: guest/windows.js, run inside macOS over ssh, streams the on-screen windows.
//! The app's main window becomes an xdg toplevel with rounded, transparent corners; its menus and
//! pop-overs (windows on higher layers owned by the same process) become xdg popups, which may
//! extend past the window; the app's part of the macOS menu bar is attached above the window.
//! Input: pointer and raw scancodes go back over VNC, mapped to guest screen coordinates.
//!
//! Usage: ferry-proto <App Name> [--ssh HOST] [--vnc ADDR] [--no-ctrl-cmd] [--no-menubar]
//!                    [--radius PX] [--popup-radius PX]

mod capture;
mod desktop;
mod keymap;
mod paint;
mod rfb;

use anyhow::{Context as _, Result};
use paint::CornerMask;
use rfb::{Framebuffer, Rect};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_registry,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{self, EventLoop},
        calloop_wayland_source::WaylandSource,
        client::{
            globals::registry_queue_init,
            protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
            Connection, QueueHandle,
        },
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
    WindowFrame,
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

/// What one Wayland surface needs for presenting: its buffer and frame pacing.
#[derive(Default)]
struct Present {
    buffer: Option<Buffer>,
    size: (u32, u32),
    configured: bool,
    frame_pending: bool,
    dirty: bool,
}

struct MainWin {
    window: Window,
    p: Present,
    guest: GuestWindow,
}

struct PopupWin {
    popup: Popup,
    p: Present,
    guest: GuestWindow,
}

enum Target {
    Main,
    Popup(u64),
}

struct State {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    xdg_shell: XdgShell,
    shm: Shm,
    pool: SlotPool,
    conn: Connection,
    qh: QueueHandle<State>,

    opts: Opts,
    fb: Arc<Mutex<Framebuffer>>,
    /// The main window's own frames, where capture runs (`capture`).
    window_frame: Arc<Mutex<Option<capture::WindowFrame>>>,
    input: rfb::Input,
    window_mask: CornerMask,
    popup_mask: CornerMask,
    strip_mask: CornerMask,

    main: Option<MainWin>,
    popups: HashMap<u64, PopupWin>,
    missing_since: Option<Instant>,
    loop_handle: calloop::LoopHandle<'static, State>,
    /// The main window is minimized in macOS, and so on Linux.
    minimized: bool,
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
    /// While a button is held on the main window: the guest window's origin at the press, which
    /// maps the pointer until release (so a guest-side move can't feed back into the mapping),
    /// and the press's serial, for handing a move over to the compositor.
    press: Option<((i32, i32), u32)>,
    last_pos: (f64, f64),
    held_keys: HashSet<u32>,
    scroll_acc: (f64, f64),
    exit: bool,
}

impl State {
    fn strip_h(&self) -> i32 {
        if self.opts.menubar { MENUBAR_H } else { 0 }
    }

    /// The main surface's size: the menu strip on top, the Mac window below it.
    fn main_size(&self) -> Option<(u32, u32)> {
        let g = &self.main.as_ref()?.guest.rect;
        let w = if self.opts.menubar { g.w.max(self.menu_w as i32) } else { g.w };
        Some((w as u32, (g.h + self.strip_h()) as u32))
    }

    /// Maps a point on one of our surfaces to the guest's screen, or None where it shows nothing.
    fn to_guest(&self, target: &Target, x: f64, y: f64) -> Option<(i32, i32)> {
        let (x, y) = (x.floor() as i32, y.floor() as i32);
        match target {
            Target::Main => {
                let g = &self.main.as_ref()?.guest.rect;
                if y < self.strip_h() {
                    return Some((x, y)); // the menu strip is the guest's menu bar from x = 0
                }
                let wy = y - self.strip_h();
                let (ox, oy) = self.press.map_or((g.x, g.y), |(o, _)| o);
                (x < g.w).then_some((ox + x, oy + wy))
            }
            Target::Popup(id) => {
                let g = &self.popups.get(id)?.guest.rect;
                Some((g.x + x, g.y + y))
            }
        }
    }

    fn target_of(&self, s: &wl_surface::WlSurface) -> Option<Target> {
        if self.main.as_ref().is_some_and(|m| m.window.wl_surface() == s) {
            return Some(Target::Main);
        }
        self.popups.iter().find(|(_, p)| p.popup.wl_surface() == s).map(|(id, _)| Target::Popup(*id))
    }

    fn activate_in_guest(&self) {
        guest_spawn(&self.opts.ssh, &format!("open -a {}", shell_quote(&self.opts.app)));
    }

    fn release_all_keys(&mut self) {
        for k in self.held_keys.drain() {
            self.input.key(k, false);
        }
    }

    fn on_windows(&mut self, qh: &QueueHandle<Self>, wins: Vec<GuestWindow>, hidden: Vec<u64>) {
        // The window was minimized in macOS (its minimize button): minimize the Linux window and
        // keep it; focusing it again activates the app, which brings the window back.
        if let Some(m) = &mut self.main {
            if !wins.iter().any(|w| w.id == m.guest.id) && hidden.contains(&m.guest.id) {
                if !self.minimized {
                    self.minimized = true;
                    m.window.set_minimized();
                    self.popups.clear();
                }
                return;
            }
        }
        self.minimized = false;
        // The main window: the one we track if it's still there, else the app's frontmost.
        let tracked_id = self.main.as_ref().map(|m| m.guest.id);
        let next = wins
            .iter()
            .find(|w| Some(w.id) == tracked_id)
            .or_else(|| wins.iter().find(|w| w.layer == 0 && w.app == self.opts.app))
            .cloned();
        let Some(next) = next else {
            if self.main.is_some() {
                // The window closed (the app may still run, as Mac apps do with no windows):
                // take the Linux window down now, and exit unless a new window shows up soon.
                eprintln!("ferry: {}'s window closed", self.opts.app);
                self.popups.clear();
                self.main = None;
                self.missing_since = Some(Instant::now());
                let timer = calloop::timer::Timer::from_duration(Duration::from_millis(1500));
                let _ = self.loop_handle.insert_source(timer, |_, _, st: &mut State| {
                    if st.main.is_none() && st.missing_since.is_some() {
                        st.exit = true;
                    }
                    calloop::timer::TimeoutAction::Drop
                });
            }
            return;
        };
        self.missing_since = None;
        self.app_frontmost = wins.iter().find(|w| w.layer == 0).is_some_and(|w| w.pid == next.pid);

        match &mut self.main {
            Some(m) if m.guest.id == next.id => {
                if m.guest.rect != next.rect {
                    let (old, new) = (m.guest.rect, next.rect);
                    m.guest = next.clone();
                    // macOS started moving its window under a held left button (a drag on its
                    // title bar or any other draggable background): move the Linux window instead.
                    let moved = (old.x, old.y) != (new.x, new.y) && (old.w, old.h) == (new.w, new.h);
                    if moved && self.buttons & 1 != 0 {
                        if let Some((_, serial)) = self.press {
                            self.hand_off_move(serial);
                        }
                    }
                    self.mark_dirty(Target::Main);
                }
            }
            Some(m) => {
                eprintln!("ferry: following {} window {} at {:?}", next.app, next.id, next.rect);
                m.guest = next.clone();
                self.popups.clear();
                self.mark_dirty(Target::Main);
            }
            None => {
                let surface = self.compositor.create_surface(qh);
                let window = self.xdg_shell.create_window(surface, WindowDecorations::RequestClient, qh);
                window.set_title(self.opts.app.clone());
                window.set_app_id(desktop::app_id(&self.opts.app));
                window.commit();
                eprintln!("ferry: showing {} window {} at {:?}", next.app, next.id, next.rect);
                self.main = Some(MainWin { window, p: Present::default(), guest: next.clone() });
            }
        }

        // Popups: the app's other windows (menus, pop-overs, tooltips, dialogs), except
        // layer-0 windows already inside the main window's crop (sheets).
        let main_rect = next.rect;
        let inside = |r: &Rect| {
            r.x >= main_rect.x && r.y >= main_rect.y && r.x + r.w <= main_rect.x + main_rect.w
                && r.y + r.h <= main_rect.y + main_rect.h
        };
        let wanted: Vec<GuestWindow> = wins
            .into_iter()
            .filter(|w| w.pid == next.pid && w.id != next.id && !(w.layer == 0 && inside(&w.rect)))
            .collect();
        let main_ready = self.main.as_ref().is_some_and(|m| m.p.configured);
        // A menu hanging from the menu bar means the open menus belong to the menu strip.
        self.menubar_mode = self.opts.menubar
            && wanted.iter().any(|w| w.layer > 0 && w.rect.y <= MENUBAR_H + 2);
        self.popups.retain(|id, p| wanted.iter().any(|w| w.id == *id && w.rect == p.guest.rect));
        if main_ready {
            for w in wanted {
                if !self.popups.contains_key(&w.id) {
                    if let Some(p) = self.make_popup(qh, w.clone()) {
                        self.popups.insert(w.id, p);
                    }
                }
            }
        }
    }

    fn make_popup(&self, qh: &QueueHandle<Self>, guest: GuestWindow) -> Option<PopupWin> {
        let main = self.main.as_ref()?;
        let (mw, mh) = self.main_size()?;
        // Where the popup's top-left goes on the main surface. A menu dropped from the guest's
        // menu bar (and its submenus) is placed against our menu strip, whose origin is the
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
        pos.set_constraint_adjustment(ConstraintAdjustment::None);
        let popup = Popup::new(main.window.xdg_surface(), &pos, qh, &self.compositor, &self.xdg_shell).ok()?;
        Some(PopupWin { popup, p: Present::default(), guest })
    }

    fn mark_dirty(&mut self, t: Target) {
        let p = match &t {
            Target::Main => self.main.as_mut().map(|m| &mut m.p),
            Target::Popup(id) => self.popups.get_mut(id).map(|p| &mut p.p),
        };
        let Some(p) = p else { return };
        p.dirty = true;
        if p.configured && !p.frame_pending {
            self.draw(t);
        }
    }

    /// Whether the main window draws from its own captured frames rather than the VNC screen.
    fn main_captured(&self) -> bool {
        let Some(m) = &self.main else { return false };
        self.window_frame.lock().unwrap().as_ref().is_some_and(|f| {
            f.window == m.guest.id && (f.fb.width as i32, f.fb.height as i32) == (m.guest.rect.w, m.guest.rect.h)
        })
    }

    fn on_frame(&mut self, damage: Rect) {
        let strip = self.strip_h();
        let captured = self.main_captured();
        if let Some(m) = &self.main {
            let menubar_live = strip > 0 && self.app_frontmost && damage.y < strip;
            if (!captured && damage.intersects(&m.guest.rect)) || menubar_live {
                self.mark_dirty(Target::Main);
            }
        }
        let hit: Vec<u64> =
            self.popups.iter().filter(|(_, p)| damage.intersects(&p.guest.rect)).map(|(id, _)| *id).collect();
        for id in hit {
            self.mark_dirty(Target::Popup(id));
        }
    }

    fn draw(&mut self, t: Target) {
        let fb = self.fb.clone();
        let fb = fb.lock().unwrap();

        // Refresh the menu strip from the guest's menu bar while our app owns it.
        if matches!(t, Target::Main) && self.opts.menubar && self.app_frontmost && fb.width > 0 {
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
            Target::Main => {
                let Some(size) = self.main_size() else { return };
                (size, self.main.as_ref().unwrap().window.wl_surface().clone())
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
        let main_id = self.main.as_ref().map(|m| m.guest.id);
        let guest_rect = match &t {
            Target::Main => self.main.as_ref().unwrap().guest.rect,
            Target::Popup(id) => self.popups[id].guest.rect,
        };
        let present = match &t {
            Target::Main => &mut self.main.as_mut().unwrap().p,
            Target::Popup(id) => &mut self.popups.get_mut(id).unwrap().p,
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
            Target::Main => {
                let g = guest_rect;
                if strip > 0 && !self.menubar.is_empty() {
                    let sw = (w as usize).min(self.menubar_w);
                    for y in 0..strip {
                        for x in 0..sw {
                            px[y * w as usize + x] = self.menubar[y * self.menubar_w + x] | 0xff00_0000;
                        }
                    }
                    paint::round(px, w as usize, 0, 0, sw, strip, &self.strip_mask, [true, true, false, false]);
                }
                let captured = self.window_frame.lock().unwrap();
                match captured.as_ref().filter(|f| {
                    Some(f.window) == main_id && (f.fb.width as i32, f.fb.height as i32) == (g.w, g.h)
                }) {
                    // The window's own frame: whole, even where other guest windows cover it.
                    Some(f) => paint::blit(px, w as usize, 0, strip, &f.fb, Rect { x: 0, y: 0, w: g.w, h: g.h },
                                           Some(&self.window_mask), [true; 4]),
                    None => paint::blit(px, w as usize, 0, strip, &fb, g, Some(&self.window_mask), [true; 4]),
                }
            }
            Target::Popup(_) => {
                let g = guest_rect;
                paint::blit(px, w as usize, 0, 0, &fb, g, Some(&self.popup_mask), [true; 4]);
            }
        }
        drop(fb);

        surface.damage_buffer(0, 0, w as i32, h as i32);
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        let present = match &t {
            Target::Main => &mut self.main.as_mut().unwrap().p,
            Target::Popup(id) => &mut self.popups.get_mut(id).unwrap().p,
        };
        present.buffer.as_ref().unwrap().attach_to(&surface).expect("attach");
        surface.commit();
        present.frame_pending = true;
        present.dirty = false;
    }

    fn on_pointer(&mut self, events: &[PointerEvent]) {
        for ev in events {
            let Some(target) = self.target_of(&ev.surface) else { continue };
            let (x, y) = ev.position;
            match ev.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(p) = &self.pointer {
                        let _ = p.set_cursor(&self.conn, CursorIcon::Default);
                    }
                    self.send_pointer(&target, x, y);
                }
                PointerEventKind::Leave { .. } => {}
                PointerEventKind::Motion { .. } => {
                    if matches!(target, Target::Main) {
                        self.last_pos = (x, y);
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
                    let on_window = matches!(target, Target::Main) && y >= self.strip_h() as f64;
                    if pressed && self.buttons == 0 && on_window {
                        if let Some(m) = &self.main {
                            self.press = Some(((m.guest.rect.x, m.guest.rect.y), serial));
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
    fn hand_off_move(&mut self, serial: u32) {
        let (x, y) = self.last_pos;
        self.buttons = 0;
        self.send_pointer(&Target::Main, x, y); // button up, at the press-time mapping
        self.press = None;
        if let (Some(m), Some(seat)) = (&self.main, &self.seat) {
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
        let p = match &t {
            Target::Main => self.main.as_mut().map(|m| &mut m.p),
            Target::Popup(id) => self.popups.get_mut(id).map(|p| &mut p.p),
        };
        let Some(p) = p else { return };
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
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = true;
    }
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window, _: WindowConfigure, _: u32) {
        // The Mac window decides the size; we draw at that size whatever the compositor suggests.
        if let Some(m) = &mut self.main {
            m.p.configured = true;
        }
        self.mark_dirty(Target::Main);
    }
}

impl PopupHandler for State {
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, popup: &Popup, _: PopupConfigure) {
        let Some(id) = self.popups.iter().find(|(_, p)| &p.popup == popup).map(|(id, _)| *id) else { return };
        self.popups.get_mut(&id).unwrap().p.configured = true;
        self.mark_dirty(Target::Popup(id));
    }
    fn done(&mut self, _: &Connection, _: &QueueHandle<Self>, popup: &Popup) {
        self.popups.retain(|_, p| &p.popup != popup);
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
                if state.target_of(&surface).is_some() && !state.focused {
                    state.focused = true;
                    state.activate_in_guest();
                }
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                if state.target_of(&surface).is_some() {
                    state.focused = false;
                    state.release_all_keys();
                    if !state.popups.is_empty() {
                        // Close the guest's open menu: nothing else would dismiss it.
                        state.input.key(0x01, true);
                        state.input.key(0x01, false);
                    }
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
    let window_frame = Arc::new(Mutex::new(None));
    if let Some(socket) = &opts.surfaces {
        let frame_tx = tx.clone();
        match capture::start(&opts.ssh, &opts.app, socket, window_frame.clone(), move || {
            let _ = frame_tx.send(Msg::WindowFrame);
        }) {
            Ok(()) => eprintln!("ferry: per-window frames from {socket}"),
            Err(e) => eprintln!("ferry: no per-window frames ({e:#}); drawing from the VM's screen"),
        }
    }
    spawn_watcher(&opts.ssh, &opts.app, tx)?;

    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let (globals, queue) = registry_queue_init(&conn)?;
    let qh = queue.handle();
    WaylandSource::new(conn.clone(), queue).insert(event_loop.handle()).map_err(|e| anyhow::anyhow!("{e}"))?;
    event_loop
        .handle()
        .insert_source(rx, |ev, _, state: &mut State| {
            if let calloop::channel::Event::Msg(m) = ev {
                match m {
                    Msg::Frame(r) => state.on_frame(r),
                    Msg::WindowFrame => state.mark_dirty(Target::Main),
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
        compositor: CompositorState::bind(&globals, &qh).context("wl_compositor")?,
        xdg_shell: XdgShell::bind(&globals, &qh).context("xdg_wm_base")?,
        shm,
        pool,
        conn,
        qh,
        window_mask: CornerMask::new(opts.radius),
        popup_mask: CornerMask::new(opts.popup_radius),
        strip_mask: CornerMask::new(10),
        opts,
        fb,
        window_frame,
        input,
        main: None,
        popups: HashMap::new(),
        missing_since: None,
        loop_handle: event_loop.handle(),
        minimized: false,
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
        last_pos: (0.0, 0.0),
        held_keys: HashSet::new(),
        scroll_acc: (0.0, 0.0),
        exit: false,
    };
    while !state.exit {
        event_loop.dispatch(Duration::from_millis(100), &mut state)?;
    }
    Ok(())
}
