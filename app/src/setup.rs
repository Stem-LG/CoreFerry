//! First-run setup, all blocking (run it off the main loop):
//! 1. create a reims-ctl VM for CoreFerry (its display on a VNC port, its frames on a socket, SIP
//!    off in its OpenCore image) and download macOS's recovery;
//! 2. the user installs macOS in the VM's window and makes their account;
//! 3. one command typed in the Mac's Terminal (`curl …|sudo sh`, typed by CoreFerry over VNC or by
//!    the user) fetches a script from a one-shot server here that turns SSH on with CoreFerry's key,
//!    lets that account sudo without a password, signs it in at boot, and keeps the Mac awake;
//! 4. over SSH: CoreFerry's agent (prebuilt) goes in, with its Screen Recording and Accessibility
//!    permissions.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::backend::{self, Result, shell_quote};
use crate::settings::{Settings, config_dir};

/// Setup's progress, kept so it resumes where it stopped.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SetupState {
    pub vm: String,
    /// created → installing → connected → ready
    pub stage: String,
    pub vnc_display: u32,
    pub ssh_port: u16,
    pub user: String,
}

impl SetupState {
    pub fn load() -> SetupState {
        std::fs::read(config_dir().join("setup.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
    pub fn save(&self) {
        let _ = std::fs::create_dir_all(config_dir());
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            let _ = std::fs::write(config_dir().join("setup.json"), json);
        }
    }
    pub fn ssh_host(&self) -> String {
        format!("coreferry-{}", self.vm)
    }
    pub fn surfaces(&self) -> String {
        let run = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
        format!("{run}/coreferry-surfaces-{}.sock", self.vm)
    }
}

// ---------------------------------------------------------------------------------------------
// Checks

pub struct Check {
    pub title: &'static str,
    pub ok: bool,
    pub detail: String,
}

pub fn checks(s: &Settings) -> Vec<Check> {
    let reims = backend::reims_ctl(s);
    let have = |cmd: &str| Command::new("sh").args(["-c", &format!("command -v {cmd}")]).output().is_ok_and(|o| o.status.success());
    let kvm = std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok();
    let free = free_bytes(&reims_data_dir());
    vec![
        Check {
            title: "reims-ctl",
            ok: reims.is_file(),
            detail: if reims.is_file() {
                reims.display().to_string()
            } else {
                "Not found: install reims-vgpu (github.com/steelbrain/reims-vgpu)".into()
            },
        },
        Check {
            title: "KVM",
            ok: kvm,
            detail: if kvm { "/dev/kvm is usable".into() } else { "/dev/kvm is missing or not yours to use".into() },
        },
        Check {
            title: "Disk Space",
            ok: free.is_none_or(|f| f >= 80 << 30),
            detail: match free {
                Some(f) => format!("{} free for the VM (80 GB or more advised)", backend::bytes(f)),
                None => "Unknown".into(),
            },
        },
        Check {
            title: "Tools",
            ok: have("mcopy") && have("fdisk") && have("ssh") && have("ssh-keygen") && have("python3"),
            detail: "mtools, fdisk, OpenSSH and Python 3".into(),
        },
    ]
}

fn reims_data_dir() -> PathBuf {
    home().join(".local/share/reims-ctl")
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn free_bytes(path: &Path) -> Option<u64> {
    let mut p = path.to_path_buf();
    while !p.exists() {
        p = p.parent()?.to_path_buf();
    }
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0).then(|| st.f_bavail as u64 * st.f_frsize as u64)
}

// ---------------------------------------------------------------------------------------------
// The VM

/// CoreFerry's files beside its binary: `../share/coreferry` (installed, AppImage), else the
/// repository (a build in `target/`).
pub fn data_dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    let installed = exe.parent().and_then(|d| d.parent()).map(|d| d.join("share/coreferry"));
    if let Some(d) = installed.filter(|d| d.is_dir()) {
        return d;
    }
    exe.ancestors().find(|d| d.join("scripts/disable-sip.sh").is_file()).map(Path::to_path_buf).unwrap_or_default()
}

/// A VNC display no VM of reims-ctl's uses yet (from 15).
fn free_vnc_display(s: &Settings) -> u32 {
    let reims = backend::reims_ctl(s);
    let st = backend::status(s).unwrap_or_default();
    let mut used = Vec::new();
    for name in &st.names {
        if let Ok(out) = Command::new(&reims).args(["show", name]).output() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(i) = text.find("-vnc 127.0.0.1:") {
                let n: String = text[i + 15..].chars().take_while(|c| c.is_ascii_digit()).collect();
                used.extend(n.parse::<u32>());
            }
        }
    }
    (15..).find(|d| !used.contains(d)).unwrap()
}

/// Runs reims-ctl, sending each line it prints to `progress`.
fn reims_streaming(s: &Settings, args: &[String], progress: &(dyn Fn(String) + Sync)) -> Result<()> {
    let mut child = Command::new(backend::reims_ctl(s))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let err = child.stderr.take().unwrap();
    let last_err = Arc::new(Mutex::new(String::new()));
    let tail = last_err.clone();
    let errs = std::thread::spawn(move || {
        // Progress bars redraw with \r: each redraw is a line here.
        for chunk in BufReader::new(err).split(b'\r').map_while(|l| l.ok()) {
            for line in String::from_utf8_lossy(&chunk).lines() {
                if !line.trim().is_empty() {
                    *tail.lock().unwrap() = line.trim().to_string();
                }
            }
        }
    });
    let out = child.stdout.take().unwrap();
    for chunk in BufReader::new(out).split(b'\r').map_while(|l| l.ok()) {
        for line in String::from_utf8_lossy(&chunk).lines() {
            if !line.trim().is_empty() {
                progress(line.trim().to_string());
            }
        }
    }
    let _ = errs.join();
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        let e = last_err.lock().unwrap().clone();
        Err(if e.is_empty() { format!("reims-ctl {} failed", args[0]) } else { e })
    }
}

pub struct NewVm {
    pub name: String,
    pub cpus: u32,
    pub memory: u32,
    pub disk: u32,
}

/// Creates the VM (downloading macOS's recovery, about 1 GB), sets it up for CoreFerry and turns
/// SIP off in its OpenCore image.
pub fn create_vm(s: &Settings, vm: &NewVm, progress: &(dyn Fn(String) + Sync)) -> Result<SetupState> {
    let display = free_vnc_display(s);
    progress("Downloading macOS’s installer from Apple…".into());
    reims_streaming(
        s,
        &[
            "create".into(),
            vm.name.clone(),
            "--macos=tahoe".into(),
            format!("--cpus={}", vm.cpus),
            format!("--memory={}G", vm.memory),
            format!("--disk-size={}G", vm.disk),
        ],
        progress,
    )?;
    let mut state = SetupState { vm: vm.name.clone(), stage: "created".into(), vnc_display: display, ..Default::default() };
    progress("Setting the VM up for CoreFerry…".into());
    reims_streaming(
        s,
        &[
            "set".into(),
            vm.name.clone(),
            format!("--extra-args=-vnc 127.0.0.1:{display}"),
            "--env=QEMU_VNC_REFRESH_MS=16".into(),
            format!("--env=REIMS_VGPU_SURFACE_SOCKET={}", state.surfaces()),
        ],
        progress,
    )?;
    state.ssh_port = ssh_port(s, &vm.name).unwrap_or(2222);
    progress("Turning System Integrity Protection off…".into());
    let script = data_dir().join("scripts/disable-sip.sh");
    let out = Command::new("sh").arg(&script).arg(&vm.name).output().map_err(|e| format!("{}: {e}", script.display()))?;
    if !out.status.success() {
        return Err(format!("SIP: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    state.save();
    Ok(state)
}

/// The host port reims-ctl forwards to the guest's SSH.
fn ssh_port(s: &Settings, vm: &str) -> Option<u16> {
    let out = Command::new(backend::reims_ctl(s)).args(["show", vm]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let i = text.find("ssh on 127.0.0.1:")?;
    text[i + 17..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().ok()
}

// ---------------------------------------------------------------------------------------------
// The key, ssh's config

pub fn key_path() -> PathBuf {
    config_dir().join("id_ed25519")
}

fn ssh_config_path() -> PathBuf {
    config_dir().join("ssh_config")
}

pub fn ensure_key() -> Result<String> {
    let key = key_path();
    if !key.exists() {
        let _ = std::fs::create_dir_all(config_dir());
        let out = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "coreferry", "-f"])
            .arg(&key)
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
    }
    std::fs::read_to_string(key.with_extension("pub")).map(|k| k.trim().to_string()).map_err(|e| e.to_string())
}

/// Writes the VM's host (`coreferry-<vm>`) to CoreFerry's ssh config, and has `~/.ssh/config`
/// include it, so every `ssh coreferry-<vm>` (ferry-proto's among them) reaches it.
pub fn write_ssh_config(state: &SetupState) -> Result<()> {
    let path = ssh_config_path();
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    let host = state.ssh_host();
    // Drop this host's old block.
    let mut kept = String::new();
    let mut skip = false;
    for line in text.lines() {
        if line.starts_with("Host ") {
            skip = line[5..].trim() == host;
        }
        if !skip {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    text = kept;
    text.push_str(&format!(
        "Host {host}\n  HostName 127.0.0.1\n  Port {}\n  User {}\n  IdentityFile {}\n  IdentitiesOnly yes\n  \
         StrictHostKeyChecking accept-new\n  UserKnownHostsFile {}\n  ServerAliveInterval 15\n",
        state.ssh_port,
        state.user,
        key_path().display(),
        config_dir().join("known_hosts").display(),
    ));
    std::fs::write(&path, text).map_err(|e| e.to_string())?;

    let ssh_dir = home().join(".ssh");
    let _ = std::fs::create_dir_all(&ssh_dir);
    let user_config = ssh_dir.join("config");
    let current = std::fs::read_to_string(&user_config).unwrap_or_default();
    let include = format!("Include {}", path.display());
    if !current.lines().any(|l| l.trim() == include) {
        // Include must come before any Host block to apply everywhere.
        let new = format!("# CoreFerry's VMs\n{include}\n\n{current}");
        std::fs::write(&user_config, new).map_err(|e| e.to_string())?;
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&user_config, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The bootstrap: one command in the Mac's Terminal

/// macOS's auto-login password file: the password XORed with a fixed key, padded to 12 bytes.
fn kcpassword(password: &str) -> Vec<u8> {
    const KEY: [u8; 11] = [0x7d, 0x89, 0x52, 0x23, 0xd2, 0xbc, 0xdd, 0xea, 0xa3, 0xb9, 0x1f];
    let mut p = password.as_bytes().to_vec();
    p.push(0);
    while p.len() % 12 != 0 {
        p.push(0);
    }
    p.iter().enumerate().map(|(i, b)| b ^ KEY[i % KEY.len()]).collect()
}

fn bootstrap_script(public_key: &str, password: Option<&str>, port: u16, token: &str) -> String {
    let autologin = match password {
        Some(pw) if !pw.is_empty() => format!(
            "echo '{}' | base64 -D > /etc/kcpassword\nchmod 600 /etc/kcpassword\n\
             defaults write /Library/Preferences/com.apple.loginwindow autoLoginUser \"$U\"\n",
            gtk::glib::base64_encode(&kcpassword(pw))
        ),
        _ => String::new(),
    };
    format!(
        r#"#!/bin/sh
# CoreFerry's setup of this Mac, run once as root (curl …|sudo sh).
set -e
U="${{SUDO_USER:?run with sudo}}"
H=$(dscl . -read "/Users/$U" NFSHomeDirectory | awk '{{print $2}}')
echo "CoreFerry: setting up $U…"
# SSH with CoreFerry's key.
mkdir -p "$H/.ssh"
grep -qxF '{key}' "$H/.ssh/authorized_keys" 2>/dev/null || echo '{key}' >> "$H/.ssh/authorized_keys"
chown -R "$U" "$H/.ssh"; chmod 700 "$H/.ssh"; chmod 600 "$H/.ssh/authorized_keys"
dseditgroup -o edit -a "$U" -t user com.apple.access_ssh 2>/dev/null || true
launchctl enable system/com.openssh.sshd
launchctl bootstrap system /System/Library/LaunchDaemons/ssh.plist 2>/dev/null || launchctl kickstart -k system/com.openssh.sshd || true
# sudo without a password, for CoreFerry's later work.
echo "$U ALL=(ALL) NOPASSWD: ALL" > /etc/sudoers.d/coreferry
chmod 440 /etc/sudoers.d/coreferry
# Sign in at boot.
{autologin}# Stay awake: apps show only while macOS runs its display.
pmset -a sleep 0 displaysleep 0 disksleep 0 >/dev/null
sudo -u "$U" defaults -currentHost write com.apple.screensaver idleTime 0
curl -fs "http://10.0.2.2:{port}/done/{token}/$U" >/dev/null || true
echo "CoreFerry: done. You can close this window."
"#,
        key = public_key,
    )
}

/// The one-shot server the Mac's command reaches (the host is 10.0.2.2 from QEMU's user network):
/// `GET /s` serves the script, `GET /done/<token>/<user>` reports the account. Returns its port and
/// where the account lands.
pub struct Bootstrap {
    pub port: u16,
    pub user: Arc<Mutex<Option<String>>>,
    pub fetched: Arc<Mutex<bool>>,
}

pub fn serve_bootstrap(password: Option<String>) -> Result<Bootstrap> {
    let public_key = ensure_key()?;
    let listener = (8765..8800)
        .find_map(|p| TcpListener::bind(("127.0.0.1", p)).ok())
        .ok_or("no free port for the setup server")?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let token: String = format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    let script = bootstrap_script(&public_key, password.as_deref(), port, &token);
    let user = Arc::new(Mutex::new(None));
    let fetched = Arc::new(Mutex::new(false));
    let (u, f) = (user.clone(), fetched.clone());
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3600);
        for conn in listener.incoming() {
            if Instant::now() > deadline {
                break;
            }
            let Ok(mut conn) = conn else { continue };
            let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
            // The request's head, whole (closing on unread bytes would reset the connection).
            let mut req = Vec::new();
            let mut buf = [0u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") && req.len() < 8192 {
                match conn.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let req = String::from_utf8_lossy(&req).into_owned();
            let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
            let path = path.as_str();
            let reply = |conn: &mut TcpStream, body: &str| {
                let _ = write!(conn, "HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = conn.flush();
                let _ = conn.shutdown(std::net::Shutdown::Write);
            };
            if path == "/s" {
                *f.lock().unwrap() = true;
                reply(&mut conn, &script);
            } else if let Some(rest) = path.strip_prefix(&format!("/done/{token}/")) {
                *u.lock().unwrap() = Some(rest.to_string());
                reply(&mut conn, "ok\n");
                break;
            } else {
                let _ = write!(conn, "HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = conn.shutdown(std::net::Shutdown::Write);
            }
        }
    });
    Ok(Bootstrap { port, user, fetched })
}

pub fn bootstrap_command(port: u16) -> String {
    format!("curl -s 10.0.2.2:{port}/s|sudo sh")
}

// ---------------------------------------------------------------------------------------------
// Typing into the Mac over VNC (QEMU's scancode extension: keys by their place, US layout)

/// A US keyboard's key (QEMU qnum scancode) for `c`, and whether it takes Shift.
fn key_for(c: char) -> Option<(u32, bool)> {
    const ROWS: [(&str, &str, u32); 4] = [
        ("`1234567890-=", "~!@#$%^&*()_+", 0),
        ("qwertyuiop[]\\", "QWERTYUIOP{}|", 0),
        ("asdfghjkl;'", "ASDFGHJKL:\"", 0),
        ("zxcvbnm,./", "ZXCVBNM<>?", 0),
    ];
    const CODES: [&[u32]; 4] = [
        &[0x29, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d],
        &[0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x2b],
        &[0x1e, 0x1f, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28],
        &[0x2c, 0x2d, 0x2e, 0x2f, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35],
    ];
    if c == ' ' {
        return Some((0x39, false));
    }
    for (row, (plain, shifted, _)) in ROWS.iter().enumerate() {
        if let Some(i) = plain.chars().position(|p| p == c) {
            return Some((CODES[row][i], false));
        }
        if let Some(i) = shifted.chars().position(|p| p == c) {
            return Some((CODES[row][i], true));
        }
    }
    None
}

const SHIFT: u32 = 0x2a;
const CMD: u32 = 0xdb;
const ENTER: u32 = 0x1c;

struct Vnc(TcpStream);

impl Vnc {
    fn connect(display: u32) -> Result<Vnc> {
        let mut s = TcpStream::connect(("127.0.0.1", 5900 + display as u16)).map_err(|e| format!("the VM's display: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut buf = [0u8; 12];
        s.read_exact(&mut buf).map_err(|e| e.to_string())?;
        s.write_all(b"RFB 003.008\n").map_err(|e| e.to_string())?;
        let mut n = [0u8; 1];
        s.read_exact(&mut n).map_err(|e| e.to_string())?;
        let mut types = vec![0u8; n[0] as usize];
        s.read_exact(&mut types).map_err(|e| e.to_string())?;
        if !types.contains(&1) {
            return Err("the VM's display asks for a password".into());
        }
        s.write_all(&[1]).map_err(|e| e.to_string())?;
        let mut result = [0u8; 4];
        s.read_exact(&mut result).map_err(|e| e.to_string())?;
        s.write_all(&[1]).map_err(|e| e.to_string())?; // shared
        let mut init = [0u8; 24];
        s.read_exact(&mut init).map_err(|e| e.to_string())?;
        let name_len = u32::from_be_bytes([init[20], init[21], init[22], init[23]]) as usize;
        let mut name = vec![0u8; name_len];
        s.read_exact(&mut name).map_err(|e| e.to_string())?;
        // SetEncodings: raw, and QEMU's extended key events (-258).
        let mut msg = vec![2, 0, 0, 2];
        msg.extend(0i32.to_be_bytes());
        msg.extend((-258i32).to_be_bytes());
        s.write_all(&msg).map_err(|e| e.to_string())?;
        Ok(Vnc(s))
    }

    fn key(&mut self, code: u32, down: bool) -> Result<()> {
        let mut msg = vec![255, 0];
        msg.extend((down as u16).to_be_bytes());
        msg.extend(0u32.to_be_bytes());
        msg.extend(code.to_be_bytes());
        self.0.write_all(&msg).map_err(|e| e.to_string())?;
        std::thread::sleep(Duration::from_millis(12));
        Ok(())
    }

    fn tap(&mut self, code: u32, shift: bool) -> Result<()> {
        if shift {
            self.key(SHIFT, true)?;
        }
        self.key(code, true)?;
        self.key(code, false)?;
        if shift {
            self.key(SHIFT, false)?;
        }
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<()> {
        for c in text.chars() {
            let (code, shift) = key_for(c).ok_or_else(|| format!("cannot type {c:?}"))?;
            self.tap(code, shift)?;
        }
        Ok(())
    }
}

/// Opens Terminal (Spotlight: ⌘Space) and types the setup command, then the password at sudo's
/// prompt. A US keyboard layout in macOS is assumed.
pub fn type_bootstrap(display: u32, port: u16, password: &str) -> Result<()> {
    let mut v = Vnc::connect(display)?;
    v.key(CMD, true)?;
    v.tap(0x39, false)?;
    v.key(CMD, false)?;
    std::thread::sleep(Duration::from_millis(900));
    v.text("terminal")?;
    std::thread::sleep(Duration::from_millis(700));
    v.tap(ENTER, false)?;
    std::thread::sleep(Duration::from_secs(3));
    v.text(&bootstrap_command(port))?;
    v.tap(ENTER, false)?;
    if !password.is_empty() {
        std::thread::sleep(Duration::from_millis(1500));
        v.text(password)?;
        v.tap(ENTER, false)?;
    }
    Ok(())
}

/// Whether `password` can be typed (US layout, printable ASCII).
pub fn typeable(password: &str) -> bool {
    password.chars().all(|c| key_for(c).is_some())
}

// ---------------------------------------------------------------------------------------------
// Finishing over SSH

fn ssh(host: &str) -> Command {
    let mut c = Command::new("ssh");
    c.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", host]);
    c
}

fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd.stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// With SSH up: CoreFerry's agent and its permissions.
pub fn finish(state: &SetupState, progress: &(dyn Fn(String) + Sync)) -> Result<()> {
    write_ssh_config(state)?;
    let host = state.ssh_host();
    progress("Connecting over SSH…".into());
    let mut tries = 0;
    while run(ssh(&host).arg("sudo -n true")).is_err() {
        tries += 1;
        if tries > 24 {
            return Err("SSH to the Mac does not answer, or sudo asks for a password".into());
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    progress("Installing CoreFerry’s agent…".into());
    let bundle = data_dir().join("guest/prebuilt/coreferry-guest.tar.gz");
    let mut child = ssh(&host)
        .arg("mkdir -p ~/CoreFerry && tar xzf - -C ~/CoreFerry")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let bytes = std::fs::read(&bundle).map_err(|e| format!("{}: {e}", bundle.display()))?;
    child.stdin.take().unwrap().write_all(&bytes).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    progress("Giving the agent its permissions…".into());
    for service in ["kTCCServiceScreenCapture", "kTCCServiceAccessibility"] {
        run(ssh(&host).arg(format!(
            "sudo -n sh ~/CoreFerry/agent/grant.sh ~/CoreFerry/FerryProbe.app {}",
            shell_quote(service)
        )))
        .map_err(|e| format!("{service}: {e}"))?;
    }
    progress("Done".into());
    Ok(())
}

/// Polls until `f` holds or `timeout` passes.
pub fn wait_for(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kcpassword_matches_macos() {
        // macOS writes "password" as these 12 bytes.
        assert_eq!(kcpassword("password"), vec![0x0d, 0xe8, 0x21, 0x50, 0xa5, 0xd3, 0xaf, 0x8e, 0xa3, 0xb9, 0x1f, 0x7d]);
    }

    #[test]
    fn bootstrap_serves_its_script_and_hears_back() {
        let dir = std::env::temp_dir().join(format!("coreferry-test-{}", std::process::id()));
        // SAFETY: the only test that touches the environment.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &dir) };
        let b = serve_bootstrap(Some("pässword".into())).unwrap();
        let get = |path: &str| {
            let mut c = TcpStream::connect(("127.0.0.1", b.port)).unwrap();
            write!(c, "GET {path} HTTP/1.0\r\n\r\n").unwrap();
            let mut out = String::new();
            c.read_to_string(&mut out).unwrap();
            out
        };
        let script = get("/s");
        assert!(script.contains("NOPASSWD") && script.contains("kcpassword") && script.contains("ssh-ed25519"));
        let body = &script[script.find("\r\n\r\n").unwrap() + 4..];
        let path = dir.join("bootstrap.sh");
        std::fs::write(&path, body).unwrap();
        assert!(Command::new("sh").arg("-n").arg(&path).status().unwrap().success(), "the script parses");
        let token = body.split("/done/").nth(1).unwrap().split('/').next().unwrap().to_string();
        assert!(get("/done/wrong/alice").starts_with("HTTP/1.0 404"));
        get(&format!("/done/{token}/alice"));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(b.user.lock().unwrap().as_deref(), Some("alice"));
        assert!(*b.fetched.lock().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_is_typeable() {
        assert!(typeable(&bootstrap_command(8765)));
    }
}
