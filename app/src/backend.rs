//! What the window drives, all blocking (run it with `gio::spawn_blocking`):
//! - the VM, through reims-ctl (`start [--headless]`, `stop`, `set`, `list --json`, `show`);
//! - Mac apps: each shown by ferry-proto in a systemd user unit of its own,
//!   `coreferry-app-<App>.service`, so it lives on when this window closes;
//! - the guest's app list and icons, and its stats, over ssh.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::settings::{Settings, cache_dir};

pub type Result<T> = std::result::Result<T, String>;

/// Runs a command, returning its stdout, or its stderr (or a description) as the error.
fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd.stdin(Stdio::null()).output().map_err(|e| format!("{:?}: {e}", cmd.get_program()))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { format!("{:?} failed: {}", cmd.get_program(), out.status) } else { err })
    }
}

// ---------------------------------------------------------------------------------------------
// The VM

/// reims-ctl's path: the setting, else PATH, else `~/.cargo/bin`.
pub fn reims_ctl(s: &Settings) -> PathBuf {
    if !s.reims_ctl.is_empty() {
        return PathBuf::from(&s.reims_ctl);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("reims-ctl");
            if p.is_file() {
                return p;
            }
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".cargo/bin/reims-ctl")
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VmStatus {
    pub exists: bool,
    pub running: bool,
    /// QEMU's process.
    pub pid: Option<u32>,
    /// Started with no window (for apps alone).
    pub headless: bool,
    /// Every VM reims-ctl knows.
    pub names: Vec<String>,
}

pub fn status(s: &Settings) -> Result<VmStatus> {
    let out = run(Command::new(reims_ctl(s)).args(["list", "--json"]))?;
    let list: Vec<serde_json::Value> = serde_json::from_str(&out).map_err(|e| e.to_string())?;
    let mut st = VmStatus {
        names: list.iter().filter_map(|v| v["name"].as_str().map(String::from)).collect(),
        ..VmStatus::default()
    };
    if let Some(v) = list.iter().find(|v| v["name"] == s.vm.as_str()) {
        st.exists = true;
        st.running = v["state"] == "running";
        st.pid = v["pid"].as_u64().map(|p| p as u32);
    }
    if st.running {
        let show = run(Command::new(reims_ctl(s)).args(["show", &s.vm])).unwrap_or_default();
        st.headless = show.lines().any(|l| l.trim_start().starts_with("state") && l.contains("headless"));
    }
    Ok(st)
}

pub fn start(s: &Settings, headless: bool) -> Result<()> {
    let mut cmd = Command::new(reims_ctl(s));
    cmd.arg("start");
    if headless {
        cmd.arg("--headless");
    }
    run(cmd.arg(&s.vm)).map(drop)
}

pub fn stop(s: &Settings, force: bool) -> Result<()> {
    let mut cmd = Command::new(reims_ctl(s));
    cmd.arg("stop");
    if force {
        cmd.arg("--force");
    }
    run(cmd.arg(&s.vm)).map(drop)
}

/// The VM's settings that the settings dialog edits.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VmConfig {
    pub cpus: u32,
    /// In GiB.
    pub memory: u32,
    pub resolution: String,
    pub audio: bool,
    pub disk: Option<PathBuf>,
}

pub fn config(s: &Settings) -> Result<VmConfig> {
    let out = run(Command::new(reims_ctl(s)).args(["show", &s.vm]))?;
    let mut c = VmConfig::default();
    let mut dir = None;
    for line in out.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once(char::is_whitespace) else { continue };
        let value = value.trim();
        match key {
            "cpus" => c.cpus = value.parse().unwrap_or(0),
            "memory" => c.memory = value.trim_end_matches(['G', 'g']).parse().unwrap_or(0),
            "audio" => c.audio = value.starts_with("on"),
            "directory" => dir = Some(expand_home(value)),
            "display" => {
                c.resolution = value
                    .split_whitespace()
                    .find(|w| w.contains('x') && w.split('x').all(|n| n.trim_end_matches(',').parse::<u32>().is_ok()))
                    .map(|w| w.trim_end_matches(',').to_string())
                    .unwrap_or_default()
            }
            "disk" => c.disk = dir.as_ref().map(|d: &PathBuf| d.join(value.split_whitespace().next().unwrap_or(""))),
            _ => {}
        }
    }
    Ok(c)
}

fn expand_home(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(rest),
        None => PathBuf::from(p),
    }
}

/// Applies the VM settings that changed (they take effect at its next start).
pub fn set_config(s: &Settings, old: &VmConfig, new: &VmConfig) -> Result<bool> {
    let mut args = vec!["set".to_string(), s.vm.clone()];
    if new.cpus != old.cpus {
        args.push(format!("--cpus={}", new.cpus));
    }
    if new.memory != old.memory {
        args.push(format!("--memory={}G", new.memory));
    }
    if new.resolution != old.resolution && !new.resolution.is_empty() {
        args.push(format!("--resolution={}", new.resolution));
    }
    if new.audio != old.audio {
        args.push(format!("--audio={}", new.audio));
    }
    if args.len() == 2 {
        return Ok(false);
    }
    run(Command::new(reims_ctl(s)).args(&args)).map(|_| true)
}

// ---------------------------------------------------------------------------------------------
// The guest

fn ssh(s: &Settings) -> Command {
    let mut c = Command::new("ssh");
    c.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=4", &s.ssh]);
    c
}

/// Whether macOS has booted to a desktop session apps can show in.
pub fn guest_ready(s: &Settings) -> bool {
    run(ssh(s).arg("pgrep -xq Dock && pgrep -xq WindowServer")).is_ok()
}

/// The guest's apps, by name, from its application folders.
pub fn list_apps(s: &Settings) -> Result<Vec<String>> {
    let out = run(ssh(s).arg(
        "for d in /Applications /Applications/Utilities /System/Applications /System/Applications/Utilities; \
         do ls -d \"$d\"/*.app 2>/dev/null; done",
    ))?;
    let mut apps: Vec<String> = out
        .lines()
        .filter_map(|l| Path::new(l).file_stem().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    apps.sort_by_key(|a| a.to_lowercase());
    apps.dedup();
    let _ = std::fs::create_dir_all(cache_dir());
    let _ = std::fs::write(cache_dir().join("apps.json"), serde_json::to_vec(&apps).unwrap_or_default());
    Ok(apps)
}

/// The app list as last read from the guest, for while it is off.
pub fn cached_apps() -> Vec<String> {
    std::fs::read(cache_dir().join("apps.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn icon_path(app: &str) -> PathBuf {
    cache_dir().join("icons").join(format!("{}.png", unit_name(app)))
}

/// JXA printing `name<TAB>base64 PNG` for each app named in argv, 64 points.
const ICONS_JS: &str = r#"
ObjC.import('AppKit')
function run(argv) {
    const ws = $.NSWorkspace.sharedWorkspace
    const out = []
    for (const name of argv) {
        const path = ws.fullPathForApplication(name)
        if (!path || path.isNil()) continue
        const icon = ws.iconForFile(path)
        icon.size = $.NSMakeSize(64, 64)
        const cg = icon.CGImageForProposedRectContextHints($(), $(), $())
        const rep = $.NSBitmapImageRep.alloc.initWithCGImage(cg)
        const png = rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $({}))
        out.push(name + '\t' + png.base64EncodedStringWithOptions(0).js)
    }
    return out.join('\n')
}
"#;

/// Fetches the icons of `apps` that are not cached yet; returns those it wrote.
pub fn fetch_icons(s: &Settings, apps: &[String]) -> Vec<String> {
    let missing: Vec<&String> = apps.iter().filter(|a| !icon_path(a).exists()).collect();
    if missing.is_empty() {
        return Vec::new();
    }
    let mut cmd = ssh(s);
    let mut remote = String::from("osascript -l JavaScript -");
    for a in &missing {
        remote.push(' ');
        remote.push_str(&shell_quote(a));
    }
    cmd.arg(remote).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else { return Vec::new() };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(ICONS_JS.as_bytes());
    }
    let Ok(out) = child.wait_with_output() else { return Vec::new() };
    let _ = std::fs::create_dir_all(cache_dir().join("icons"));
    let mut wrote = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((name, b64)) = line.split_once('\t') else { continue };
        let png = gtk::glib::base64_decode(b64);
        if std::fs::write(icon_path(name), png).is_ok() {
            wrote.push(name.to_string());
        }
    }
    wrote
}

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

// ---------------------------------------------------------------------------------------------
// App sessions

/// The systemd unit name part for `app`.
fn unit_name(app: &str) -> String {
    app.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

fn unit(app: &str) -> String {
    format!("coreferry-app-{}.service", unit_name(app))
}

const DESCRIPTION: &str = "CoreFerry: ";

/// The apps CoreFerry shows now.
pub fn sessions() -> Vec<String> {
    let out = run(Command::new("systemctl").args([
        "--user", "list-units", "coreferry-app-*", "--plain", "--no-legend", "--state=active,activating",
    ]))
    .unwrap_or_default();
    // UNIT LOAD ACTIVE SUB DESCRIPTION…
    out.lines()
        .filter_map(|l| l.split_once(DESCRIPTION).map(|(_, app)| app.trim().to_string()))
        .collect()
}

/// ferry-proto: next to this binary; out of an AppImage, a copy under `~/.local/share`, as the
/// AppImage's mount goes when this window closes and the apps it started live on.
pub fn ferry_binary() -> Result<PathBuf> {
    let exe = self_exe();
    // In the AppImage: ferry-proto, its libraries and `run`, copied out of the AppImage so that the
    // apps' windows outlive it, and refreshed when the AppImage brings a different ferry-proto.
    let bundled = exe.parent().and_then(|d| d.parent()).map(|d| d.join("libexec/ferry-proto"));
    let Some(bundled) = bundled.filter(|d| d.join("run").is_file()) else {
        let beside = exe.with_file_name("ferry-proto");
        if !beside.is_file() {
            return Err(format!("ferry-proto is missing beside {}", exe.display()));
        }
        return Ok(beside);
    };
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .ok_or("no home directory")?;
    let dir = data.join("coreferry/ferry-proto");
    let same = std::fs::read(dir.join("ferry-proto")).ok() == std::fs::read(bundled.join("ferry-proto")).ok()
        && dir.join("run").is_file();
    if !same {
        let tmp = data.join("coreferry/ferry-proto.new");
        let _ = std::fs::remove_dir_all(&tmp);
        copy_dir(&bundled, &tmp).map_err(|e| format!("copying ferry-proto: {e}"))?;
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::rename(&tmp, &dir).map_err(|e| e.to_string())?;
        // The copy of earlier versions, a lone binary.
        let _ = std::fs::remove_dir_all(data.join("coreferry/bin"));
    }
    Ok(dir.join("run"))
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dest = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &dest)?;
        } else {
            std::fs::copy(e.path(), &dest)?;
        }
    }
    Ok(())
}

/// This program's binary. In the AppImage it runs through the bundled loader, which is what
/// `current_exe` names there, so AppRun gives the binary in COREFERRY_EXE.
pub fn self_exe() -> PathBuf {
    std::env::var_os("COREFERRY_EXE")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_default()
}

/// Shows `app` (launching it in the guest where it is not running) in Linux windows of its own.
pub fn open_app(s: &Settings, app: &str) -> Result<()> {
    // Already shown: nothing to do.
    if run(Command::new("systemctl").args(["--user", "is-active", "--quiet", &unit(app)])).is_ok() {
        return Ok(());
    }
    let ferry = ferry_binary()?;
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--collect", "--quiet"])
        .arg(format!("--unit={}", unit(app)))
        .arg(format!("--description={DESCRIPTION}{app}"));
    for var in ["WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DISPLAY", "XDG_DATA_HOME", "PATH"] {
        if let Ok(v) = std::env::var(var) {
            cmd.arg(format!("--setenv={var}={v}"));
        }
    }
    cmd.arg(ferry).arg(app).args(["--ssh", &s.ssh, "--radius", &s.radius.to_string()]);
    if !s.vnc.is_empty() {
        cmd.args(["--vnc", &s.vnc]);
    }
    if !s.surfaces.is_empty() {
        cmd.args(["--surfaces", &s.surfaces]);
    }
    if !s.ctrl_is_cmd {
        cmd.arg("--no-ctrl-cmd");
    }
    if !s.menubar {
        cmd.arg("--no-menubar");
    }
    run(&mut cmd).map(drop)
}

/// Closes `app`'s Linux windows, and quits it in the guest where the settings say so.
pub fn close_app(s: &Settings, app: &str) -> Result<()> {
    let _ = run(Command::new("systemctl").args(["--user", "stop", &unit(app)]));
    if s.quit_app_on_close {
        // The agent asks it to quit as the Dock does: no Automation prompt.
        run(ssh(s).arg(format!(
            "open -g -n ~/CoreFerry/FerryProbe.app --args --quit {}",
            shell_quote(app)
        )))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Stats

/// QEMU's use of this host, from /proc.
#[derive(Clone, Debug, Default)]
pub struct HostSample {
    /// utime + stime, in seconds.
    pub cpu_seconds: f64,
    pub rss_bytes: u64,
    /// Since QEMU started.
    pub uptime: Duration,
}

pub fn host_sample(pid: u32) -> Option<HostSample> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the command's closing parenthesis: state is field 3.
    let rest = &stat[stat.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let utime: f64 = f.get(11)?.parse().ok()?;
    let stime: f64 = f.get(12)?.parse().ok()?;
    let start: f64 = f.get(19)?.parse().ok()?;
    let boot_uptime: f64 = std::fs::read_to_string("/proc/uptime").ok()?.split_whitespace().next()?.parse().ok()?;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let rss_kb: u64 = status
        .lines()
        .find(|l| l.starts_with("VmRSS:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    Some(HostSample {
        cpu_seconds: (utime + stime) / tick,
        rss_bytes: rss_kb * 1024,
        uptime: Duration::from_secs_f64((boot_uptime - start / tick).max(0.0)),
    })
}

pub fn host_cpus() -> u32 {
    std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1)
}

pub fn host_memory_bytes() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| m.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()))
        .map(|kb| kb * 1024)
        .unwrap_or(0)
}

pub fn host_memory_gib() -> u32 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| m.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()))
        .map(|kb| (kb / 1024 / 1024) as u32)
        .unwrap_or(16)
}

/// What macOS says of itself, read every few seconds over one ssh connection.
#[derive(Clone, Debug, Default)]
pub struct GuestStats {
    pub load: Option<String>,
    pub memory_free_percent: Option<u32>,
    pub disk: Option<String>,
    pub version: Option<String>,
    pub connected: bool,
}

/// Starts (or keeps) the guest stats reader: a thread holding one ssh session that prints the
/// stats every 3 s, writing them to `out`. It ends with the session; call again to restart.
pub fn watch_guest(s: &Settings, out: Arc<Mutex<GuestStats>>) {
    let s = s.clone();
    std::thread::spawn(move || {
        let script = "echo V $(sw_vers -productName) $(sw_vers -productVersion); \
            while :; do \
              echo L $(sysctl -n vm.loadavg | tr -d '{}'); \
              echo M $(memory_pressure -Q 2>/dev/null | awk '/percentage/ {print $NF}' | tr -d %); \
              echo D $(df -h / | awk 'NR==2 {print $4\" free of \"$2}'); \
              sleep 3; done";
        let child = ssh(&s).arg(script).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
        let Ok(mut child) = child else { return };
        let Some(stdout) = child.stdout.take() else { return };
        for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
            let mut g = out.lock().unwrap();
            g.connected = true;
            let (tag, value) = line.split_at(line.len().min(2));
            let value = value.trim().to_string();
            match tag.trim() {
                "V" => g.version = Some(value),
                "L" => g.load = Some(value),
                "M" => g.memory_free_percent = value.parse().ok(),
                "D" => g.disk = Some(value),
                _ => {}
            }
        }
        let _ = child.wait();
        out.lock().unwrap().connected = false;
    });
}

/// Human sizes.
pub fn bytes(n: u64) -> String {
    let n = n as f64;
    if n >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} GB", n / 1024.0 / 1024.0 / 1024.0)
    } else {
        format!("{:.0} MB", n / 1024.0 / 1024.0)
    }
}

pub fn duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        _ => format!("{} h {} min", s / 3600, s / 60 % 60),
    }
}

/// The VM's disk image's size on this host.
pub fn disk_usage(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).ok().map(|m| m.blocks() * 512)
}
