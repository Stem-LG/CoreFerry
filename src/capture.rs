//! Per-window frames: the guest agent names each finished ScreenCaptureKit frame's IOSurface, and
//! reims-vgpu reads that surface's pixels on the host by id, over its surface socket
//! (`REIMS_VGPU_SURFACE_SOCKET` in QEMU's environment). No pixels cross the guest's network.
//!
//! Two threads: one reads the agent's lines and keeps only the latest frame named; the other reads
//! the latest named surface whenever there is a new one, so a slow read skips frames rather than
//! falling behind.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};

use anyhow::{Context as _, Result};

use crate::rfb::Framebuffer;

/// The latest captured frame of the app's main window.
pub struct WindowFrame {
    /// The guest's window id it shows.
    pub window: u64,
    /// Pixels 0x00RRGGBB, `fb.width` x `fb.height`.
    pub fb: Framebuffer,
}

/// A frame the agent named: (window id, surface id).
type Named = Option<(u64, u32)>;

/// Starts the agent in the guest for `app` and the reader of its frames on `socket`. `on_frame`
/// runs on the reader's thread after each new frame is in `out`. Returns once both are started.
pub fn start(
    ssh: &str,
    app: &str,
    socket: &str,
    out: Arc<Mutex<Option<WindowFrame>>>,
    on_frame: impl Fn() + Send + 'static,
) -> Result<()> {
    let conn = UnixStream::connect(socket).with_context(|| format!("connecting to {socket}"))?;

    // The agent runs as FerryProbe.app (which holds the Screen Recording permission) through
    // `open`, so launchd is its parent; its stdout is a FIFO this ssh session reads. When the
    // session ends the FIFO's reader goes, and the agent dies of SIGPIPE at its next frame.
    let script = format!(
        "f=$(mktemp -u /tmp/ferry-agent.XXXXXX); mkfifo \"$f\" && \
         open -n --stdout \"$f\" --stderr /tmp/ferry-agent.err ~/CoreFerry/FerryProbe.app --args --stream {app} && \
         exec cat \"$f\"",
        app = crate::shell_quote(app)
    );
    let mut child = Command::new("ssh")
        .args(["-T", ssh, &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("starting ssh for the capture agent")?;
    let stdout = child.stdout.take().unwrap();

    let named: Arc<(Mutex<(Named, bool)>, Condvar)> = Arc::new((Mutex::new((None, false)), Condvar::new()));

    let lines = Arc::clone(&named);
    std::thread::Builder::new().name("agent".into()).spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let mut f = line.split_whitespace();
            if f.next() != Some("frame") {
                continue;
            }
            let (Some(Ok(window)), Some(Ok(surface))) = (f.next().map(str::parse), f.next().map(str::parse)) else {
                continue;
            };
            let (lock, cv) = &*lines;
            lock.lock().unwrap().0 = Some((window, surface));
            cv.notify_one();
        }
        eprintln!("ferry: capture agent ended");
        let (lock, cv) = &*lines;
        lock.lock().unwrap().1 = true;
        cv.notify_one();
        let _ = child.kill();
    })?;

    std::thread::Builder::new().name("surface-reads".into()).spawn(move || {
        let mut conn = conn;
        let mut bytes = Vec::new();
        let stats = std::env::var_os("FERRY_STATS").is_some();
        let (mut count, mut since) = (0u32, std::time::Instant::now());
        loop {
            let (window, surface) = {
                let (lock, cv) = &*named;
                let mut g = lock.lock().unwrap();
                loop {
                    if let Some(n) = g.0.take() {
                        break n;
                    }
                    if g.1 {
                        return;
                    }
                    g = cv.wait(g).unwrap();
                }
            };
            match read_surface(&mut conn, surface, &mut bytes) {
                Ok(Some((w, h))) => {
                    let pixels = bytes
                        .chunks_exact(4)
                        .map(|p| u32::from_le_bytes([p[0], p[1], p[2], 0]))
                        .collect();
                    *out.lock().unwrap() =
                        Some(WindowFrame { window, fb: Framebuffer { width: w, height: h, pixels } });
                    on_frame();
                    count += 1;
                    if stats && since.elapsed().as_secs() >= 1 {
                        eprintln!("ferry: {count} window frames/s ({w}x{h})");
                        (count, since) = (0, std::time::Instant::now());
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!("ferry: surface socket: {e}");
                    return;
                }
            }
        }
    })?;
    Ok(())
}

/// One read of surface `id` over the surface socket: its size and its BGRA pixels in `bytes`, or
/// None where the host has no such surface or refused the read.
fn read_surface(conn: &mut UnixStream, id: u32, bytes: &mut Vec<u8>) -> std::io::Result<Option<(u32, u32)>> {
    conn.write_all(&id.to_le_bytes())?;
    let mut head = [0u8; 12];
    conn.read_exact(&mut head)?;
    let word = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
    let (status, w, h) = (word(0), word(4), word(8));
    if status != 0 {
        return Ok(None);
    }
    bytes.resize(w as usize * h as usize * 4, 0);
    conn.read_exact(bytes)?;
    Ok(Some((w, h)))
}
