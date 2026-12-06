//! Per-window frames: the guest agent names each finished ScreenCaptureKit frame's IOSurface, and
//! reims-vgpu reads that surface on the host by id, over its surface socket
//! (`REIMS_VGPU_SURFACE_SOCKET` in QEMU's environment). No pixels cross the guest's network.
//!
//! The agent streams each of the app's windows (main window, menus, pop-overs) on its own. Two
//! threads: one reads the agent's lines and keeps only the latest frame named for each window; the
//! other reads those surfaces whenever there are new ones, so a slow read skips frames rather than
//! falling behind.
//!
//! **Zero copy.** Where the compositor takes linear ARGB8888 dma-bufs and reims-vgpu makes them, a
//! read draws the surface on the GPU into one of a few dma-buf slots per window, which the
//! compositor shows as it is ([`Frame::DmaBuf`]): no pixel reaches the CPU. A slot is busy from its
//! read until the compositor releases its buffer ([`Capture::release`]). Otherwise the pixels come
//! back over the socket ([`Frame::Pixels`]).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};

use anyhow::{Context as _, Result};

use crate::rfb::Framebuffer;

/// The latest captured frame of each of the app's windows, by guest window id, where it came as
/// pixels: 0xAARRGGBB, premultiplied. Outside the window's own shape (its rounded corners) they
/// are transparent.
pub type WindowFrames = HashMap<u64, Framebuffer>;

/// A new frame of a guest window.
pub enum Frame {
    /// Its pixels are in [`WindowFrames`].
    Pixels { window: u64 },
    /// It was drawn into dma-buf slot `slot`: BGRA8 (DRM ARGB8888), linear, premultiplied. `fd` is
    /// the slot's dma-buf where the slot was made (again) for this frame; the slot is busy until
    /// [`Capture::release`].
    DmaBuf { window: u64, slot: u32, size: (u32, u32), stride: u32, fd: Option<OwnedFd> },
    /// Another line of the agent's (`menubar …`, `menu …`): the app's menus (`menu`).
    Agent(String),
}

/// How many dma-buf slots a window may have: one shown, one the compositor may still read, one
/// being drawn.
const SLOTS_PER_WINDOW: usize = 3;
/// The slot of a request for the pixels in the answer.
const PIXELS: u32 = u32::MAX;

#[derive(Default)]
struct Shared {
    /// The frames the agent named and the host has not read yet: surface id by window id.
    named: HashMap<u64, u32>,
    /// The agent ended.
    done: bool,
    /// Each window's dma-buf slots: (every slot it has, those free).
    slots: HashMap<u64, (Vec<u32>, Vec<u32>)>,
    next_slot: u32,
}

/// The running capture; dropping it leaves it running.
#[derive(Clone)]
pub struct Capture {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    /// The agent's stdin, through ssh: its commands.
    commands: Arc<Mutex<std::process::ChildStdin>>,
}

impl Capture {
    /// Has the agent raise guest window `window` (make it the app's key window, the app active).
    pub fn raise(&self, window: u64) {
        self.command(&format!("raise {window}"));
    }

    /// Has the agent close guest window `window` (its close button).
    pub fn close(&self, window: u64) {
        self.command(&format!("close {window}"));
    }

    /// Sends the agent a command line (`menu 2`, `press 2.3`).
    pub fn command(&self, line: &str) {
        let mut w = self.commands.lock().unwrap();
        if let Err(e) = writeln!(w, "{line}").and_then(|_| w.flush()) {
            eprintln!("ferry: capture agent: {e}");
        }
    }

    /// Slot `slot` of `window` is free again: the compositor let go of its buffer.
    pub fn release(&self, window: u64, slot: u32) {
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap();
        if let Some((_, free)) = g.slots.get_mut(&window) {
            if !free.contains(&slot) {
                free.push(slot);
            }
        }
        cv.notify_one();
    }
}

/// Starts the agent in the guest for `app` and the reader of its frames on `socket`. With
/// `dma_buf`, frames come as dma-bufs where reims-vgpu makes them. `on_frame` runs on the reader's
/// thread for each new frame. Returns once both are started.
pub fn start(
    ssh: &str,
    app: &str,
    socket: &str,
    dma_buf: bool,
    out: Arc<Mutex<WindowFrames>>,
    on_frame: impl Fn(Frame) + Send + Sync + 'static,
) -> Result<Capture> {
    let on_frame = Arc::new(on_frame);
    let conn = UnixStream::connect(socket).with_context(|| format!("connecting to {socket}"))?;

    // The agent runs as FerryProbe.app (which holds the Screen Recording and Accessibility
    // permissions) through `open`, so launchd is its parent; its stdout and stdin are FIFOs this
    // ssh session reads and writes. The FIFOs' ends here open before `open` runs: the agent's
    // launch opens its stdout FIFO and waits for a reader. The agent opens the commands FIFO
    // itself, read-write, so neither side waits for the other there. When the session ends the FIFO's reader goes, and the agent
    // dies of SIGPIPE at its next frame.
    let script = format!(
        "f=$(mktemp -u /tmp/ferry-agent.XXXXXX); mkfifo \"$f\" \"$f.in\" && \
         {{ cat \"$f\" & r=$!; cat <&0 >\"$f.in\" & \
           open -n --stdout \"$f\" --stderr /tmp/ferry-agent.err ~/CoreFerry/FerryProbe.app \
             --args --stream {app} --commands \"$f.in\"; wait $r; }}",
        app = crate::shell_quote(app)
    );
    let mut child = Command::new("ssh")
        .args(["-T", ssh, &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("starting ssh for the capture agent")?;
    let stdout = child.stdout.take().unwrap();
    let commands = Arc::new(Mutex::new(child.stdin.take().unwrap()));

    let capture = Capture { shared: Arc::new((Mutex::new(Shared::default()), Condvar::new())), commands };

    let lines = capture.clone();
    let on_line = on_frame.clone();
    std::thread::Builder::new().name("agent".into()).spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let mut f = line.split_whitespace();
            if f.next() != Some("frame") {
                on_line(Frame::Agent(line));
                continue;
            }
            let (Some(Ok(window)), Some(Ok(surface))) = (f.next().map(str::parse), f.next().map(str::parse)) else {
                continue;
            };
            let (lock, cv) = &*lines.shared;
            lock.lock().unwrap().named.insert(window, surface);
            cv.notify_one();
        }
        eprintln!("ferry: capture agent ended");
        let (lock, cv) = &*lines.shared;
        lock.lock().unwrap().done = true;
        cv.notify_one();
        let _ = child.kill();
    })?;

    let reads = capture.clone();
    std::thread::Builder::new().name("surface-reads".into()).spawn(move || {
        let mut conn = conn;
        let mut dma_buf = dma_buf;
        let mut bytes = Vec::new();
        let stats = std::env::var_os("FERRY_STATS").is_some();
        let (mut count, mut since) = (0u32, std::time::Instant::now());
        loop {
            // The windows with a new frame, each with a free slot where frames come as dma-bufs: a
            // window whose slots are all busy waits for a release.
            let batch: Vec<(u64, u32, u32)> = {
                let (lock, cv) = &*reads.shared;
                let mut g = lock.lock().unwrap();
                loop {
                    let mut batch = Vec::new();
                    let windows: Vec<u64> = g.named.keys().copied().collect();
                    for window in windows {
                        let slot = if dma_buf {
                            let next = g.next_slot;
                            let (all, free) = g.slots.entry(window).or_default();
                            match free.pop() {
                                Some(slot) => slot,
                                None if all.len() < SLOTS_PER_WINDOW => {
                                    all.push(next);
                                    g.next_slot += 1;
                                    next
                                }
                                None => continue,
                            }
                        } else {
                            PIXELS
                        };
                        let surface = g.named.remove(&window).unwrap();
                        batch.push((window, surface, slot));
                    }
                    if !batch.is_empty() {
                        break batch;
                    }
                    if g.done {
                        return;
                    }
                    g = cv.wait(g).unwrap();
                }
            };
            for (window, surface, slot) in batch {
                let read = read_surface(&mut conn, surface, slot, &mut bytes);
                match read {
                    Ok(Answer::Pixels(w, h)) => {
                        let pixels = bytes
                            .chunks_exact(4)
                            .map(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
                            .collect();
                        out.lock().unwrap().insert(window, Framebuffer { width: w, height: h, pixels });
                        on_frame(Frame::Pixels { window });
                    }
                    Ok(Answer::DmaBuf(size, stride, fd)) => {
                        on_frame(Frame::DmaBuf { window, slot, size, stride, fd });
                    }
                    Ok(Answer::Refused) if slot != PIXELS => {
                        eprintln!("ferry: reims-vgpu makes no dma-bufs; reading pixels instead");
                        dma_buf = false;
                        reads.release(window, slot);
                        continue;
                    }
                    Ok(Answer::Missing | Answer::Refused) => {
                        if slot != PIXELS {
                            reads.release(window, slot);
                        }
                        continue;
                    }
                    Err(e) => {
                        eprintln!("ferry: surface socket: {e}");
                        return;
                    }
                }
                count += 1;
                if stats && since.elapsed().as_secs() >= 1 {
                    let mode = if dma_buf { "dma-buf" } else { "pixels" };
                    eprintln!("ferry: {count} window frames/s ({mode})");
                    (count, since) = (0, std::time::Instant::now());
                }
            }
        }
    })?;
    Ok(capture)
}

enum Answer {
    Pixels(u32, u32),
    DmaBuf((u32, u32), u32, Option<OwnedFd>),
    /// No such surface, or one that shows nothing.
    Missing,
    /// reims-vgpu refused the read (or the dma-buf).
    Refused,
}

/// One read of surface `id` into `slot` over the surface socket (reims-vgpu's `surface_read`).
fn read_surface(conn: &mut UnixStream, id: u32, slot: u32, bytes: &mut Vec<u8>) -> std::io::Result<Answer> {
    let mut request = [0u8; 8];
    request[..4].copy_from_slice(&id.to_le_bytes());
    request[4..].copy_from_slice(&slot.to_le_bytes());
    conn.write_all(&request)?;
    let (head, fd) = recv_head(conn)?;
    let (status, w, h, stride) = (head[0], head[1], head[2], head[3]);
    match status {
        0 if slot == PIXELS => {
            bytes.resize(w as usize * h as usize * 4, 0);
            conn.read_exact(bytes)?;
            Ok(Answer::Pixels(w, h))
        }
        0 => Ok(Answer::DmaBuf((w, h), stride, fd)),
        1 | 3 => Ok(Answer::Missing),
        _ => Ok(Answer::Refused),
    }
}

/// An answer's head, five u32s, and the fd passed with it where there is one.
fn recv_head(conn: &UnixStream) -> std::io::Result<([u32; 5], Option<OwnedFd>)> {
    let mut bytes = [0u8; 20];
    let mut got = 0;
    let mut fd = None;
    while got < bytes.len() {
        let mut iov = libc::iovec { iov_base: bytes[got..].as_mut_ptr().cast(), iov_len: bytes.len() - got };
        let mut control = [0u64; 4];
        // SAFETY: a msghdr of zeros is valid; its buffers are set to live memory.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&control) as _;
        // SAFETY: `msg` names live buffers.
        let n = unsafe { libc::recvmsg(conn.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        got += n as usize;
        // SAFETY: walking the control messages recvmsg filled in.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let raw = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>());
                    fd = Some(OwnedFd::from_raw_fd(raw));
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
    }
    let word = |i: usize| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
    Ok(([word(0), word(1), word(2), word(3), word(4)], fd))
}
