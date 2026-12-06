//! Minimal RFB (VNC) client for QEMU's built-in VNC server: no auth, raw encoding,
//! DesktopSize, and QEMU's extended key event (raw scancodes, so the guest's layout applies).

use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};

pub struct Framebuffer {
    pub width: u32,
    pub height: u32,
    /// 0x00RRGGBB per pixel, row-major — the same layout softbuffer presents.
    pub pixels: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn intersects(&self, o: &Rect) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }
}

const ENC_RAW: i32 = 0;
const ENC_DESKTOP_SIZE: i32 = -223;
const ENC_QEMU_EXT_KEY: i32 = -258;

fn read_u8(s: &mut impl Read) -> Result<u8> {
    let mut b = [0u8; 1];
    s.read_exact(&mut b)?;
    Ok(b[0])
}
fn read_u16(s: &mut impl Read) -> Result<u16> {
    let mut b = [0u8; 2];
    s.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}
fn read_u32(s: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    s.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}
fn skip(s: &mut impl Read, n: usize) -> Result<()> {
    std::io::copy(&mut s.take(n as u64), &mut std::io::sink())?;
    Ok(())
}

/// Sends input to the server. Cheap to clone; each message is written whole under a lock.
#[derive(Clone)]
pub struct Input {
    stream: Arc<Mutex<TcpStream>>,
}

impl Input {
    fn send(&self, msg: &[u8]) {
        let _ = self.stream.lock().unwrap().write_all(msg);
    }
    /// `mask`: bit 0 left, 1 middle, 2 right, 3/4 wheel up/down, 5/6 wheel left/right.
    pub fn pointer(&self, mask: u8, x: i32, y: i32) {
        let (x, y) = (x.clamp(0, 65535) as u16, y.clamp(0, 65535) as u16);
        let mut m = vec![5u8, mask];
        m.extend_from_slice(&x.to_be_bytes());
        m.extend_from_slice(&y.to_be_bytes());
        self.send(&m);
    }
    /// `qnum`: XT scancode, extended (0xE0-prefixed) keys as 0x80 | code — QEMU's "qnum".
    pub fn key(&self, qnum: u32, down: bool) {
        let mut m = vec![255u8, 0];
        m.extend_from_slice(&(down as u16).to_be_bytes());
        m.extend_from_slice(&0u32.to_be_bytes()); // keysym: unused when a keycode is given
        m.extend_from_slice(&qnum.to_be_bytes());
        self.send(&m);
    }
    fn request_update(&self, incremental: bool, w: u16, h: u16) {
        let mut m = vec![3u8, incremental as u8, 0, 0, 0, 0];
        m.extend_from_slice(&w.to_be_bytes());
        m.extend_from_slice(&h.to_be_bytes());
        self.send(&m);
    }
}

/// Connects, then runs the receive loop on a new thread. `on_update` gets each damaged rect.
pub fn connect(
    addr: &str,
    fb: Arc<Mutex<Framebuffer>>,
    on_update: impl Fn(Rect) + Send + 'static,
) -> Result<Input> {
    let mut s = TcpStream::connect(addr).with_context(|| format!("connecting to VNC at {addr}"))?;
    s.set_nodelay(true)?;

    let mut ver = [0u8; 12];
    s.read_exact(&mut ver)?;
    s.write_all(b"RFB 003.008\n")?;
    let n = read_u8(&mut s)? as usize;
    if n == 0 {
        bail!("VNC server refused the connection");
    }
    let mut types = vec![0u8; n];
    s.read_exact(&mut types)?;
    if !types.contains(&1) {
        bail!("VNC server wants authentication ({types:?}); start QEMU with a plain -vnc");
    }
    s.write_all(&[1])?;
    if read_u32(&mut s)? != 0 {
        bail!("VNC security handshake failed");
    }
    s.write_all(&[1])?; // ClientInit: shared
    let (w, h) = (read_u16(&mut s)?, read_u16(&mut s)?);
    skip(&mut s, 16)?; // server pixel format
    let name_len = read_u32(&mut s)? as usize;
    skip(&mut s, name_len)?;

    // 32 bpp, little-endian, true colour, R<<16 G<<8 B: each pixel lands as 0x00RRGGBB.
    let mut pf = vec![0u8, 0, 0, 0, 32, 24, 0, 1];
    for max in [255u16, 255, 255] {
        pf.extend_from_slice(&max.to_be_bytes());
    }
    pf.extend_from_slice(&[16, 8, 0, 0, 0, 0]);
    s.write_all(&pf)?;
    let encs = [ENC_RAW, ENC_DESKTOP_SIZE, ENC_QEMU_EXT_KEY];
    let mut m = vec![2u8, 0];
    m.extend_from_slice(&(encs.len() as u16).to_be_bytes());
    for e in encs {
        m.extend_from_slice(&e.to_be_bytes());
    }
    s.write_all(&m)?;

    {
        let mut f = fb.lock().unwrap();
        f.width = w as u32;
        f.height = h as u32;
        f.pixels = vec![0; w as usize * h as usize];
    }

    let input = Input { stream: Arc::new(Mutex::new(s.try_clone()?)) };
    input.request_update(false, w, h);

    let inp = input.clone();
    std::thread::Builder::new().name("rfb-recv".into()).spawn(move || {
        if let Err(e) = recv_loop(s, fb, inp, on_update) {
            eprintln!("ferry: VNC connection ended: {e:#}");
            std::process::exit(1);
        }
    })?;
    Ok(input)
}

fn recv_loop(
    mut s: TcpStream,
    fb: Arc<Mutex<Framebuffer>>,
    input: Input,
    on_update: impl Fn(Rect),
) -> Result<()> {
    let mut s = std::io::BufReader::with_capacity(1 << 20, &mut s);
    let mut row = Vec::new();
    // FERRY_STATS=1: print how many screen updates arrive per second.
    let stats = std::env::var_os("FERRY_STATS").is_some();
    let (mut updates, mut since) = (0u32, std::time::Instant::now());
    loop {
        match read_u8(&mut s)? {
            0 => {
                if stats {
                    updates += 1;
                    if since.elapsed().as_secs_f64() >= 1.0 {
                        eprintln!("ferry: {:.0} updates/s", updates as f64 / since.elapsed().as_secs_f64());
                        (updates, since) = (0, std::time::Instant::now());
                    }
                }
                skip(&mut s, 1)?;
                let nrects = read_u16(&mut s)?;
                for _ in 0..nrects {
                    let (x, y, w, h) =
                        (read_u16(&mut s)?, read_u16(&mut s)?, read_u16(&mut s)?, read_u16(&mut s)?);
                    let enc = read_u32(&mut s)? as i32;
                    match enc {
                        ENC_RAW => {
                            row.resize(w as usize * 4, 0);
                            for ry in 0..h as usize {
                                s.read_exact(&mut row)?;
                                let mut f = fb.lock().unwrap();
                                let stride = f.width as usize;
                                let start = (y as usize + ry) * stride + x as usize;
                                if let Some(dst) = f.pixels.get_mut(start..start + w as usize) {
                                    for (d, px) in dst.iter_mut().zip(row.chunks_exact(4)) {
                                        *d = u32::from_le_bytes([px[0], px[1], px[2], 0]);
                                    }
                                }
                            }
                            on_update(Rect { x: x as i32, y: y as i32, w: w as i32, h: h as i32 });
                        }
                        ENC_DESKTOP_SIZE => {
                            let mut f = fb.lock().unwrap();
                            f.width = w as u32;
                            f.height = h as u32;
                            f.pixels = vec![0; w as usize * h as usize];
                            drop(f);
                            input.request_update(false, w, h);
                        }
                        ENC_QEMU_EXT_KEY => {} // server acknowledges extended key events
                        other => bail!("unexpected VNC encoding {other}"),
                    }
                }
                let f = fb.lock().unwrap();
                input.request_update(true, f.width as u16, f.height as u16);
            }
            1 => {
                skip(&mut s, 3)?;
                let n = read_u16(&mut s)? as usize;
                skip(&mut s, n * 6)?;
            }
            2 => {} // bell
            3 => {
                skip(&mut s, 3)?;
                let n = read_u32(&mut s)? as usize;
                skip(&mut s, n)?;
            }
            t => bail!("unexpected VNC message type {t}"),
        }
    }
}
