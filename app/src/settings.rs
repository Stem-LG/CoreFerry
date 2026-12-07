//! CoreFerry's settings, kept in `$XDG_CONFIG_HOME/coreferry/settings.json`. The VM's own settings
//! (CPUs, memory, …) are reims-ctl's: see `backend::VmConfig`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The reims-ctl VM that runs macOS.
    pub vm: String,
    /// The ssh host (an alias of `~/.ssh/config`) that reaches the guest.
    pub ssh: String,
    /// reims-ctl's path; empty to look in PATH and `~/.cargo/bin`.
    pub reims_ctl: String,
    /// Linux's Ctrl acts as ⌘ in Mac apps.
    pub ctrl_is_cmd: bool,
    /// A Mac app's menus show as a menu bar above its windows.
    pub menubar: bool,
    /// The corner radius of a Mac app's windows, in pixels.
    pub radius: u32,
    /// Shut macOS down when the last app closes, where it was started for apps alone.
    pub stop_when_idle: bool,
    /// Quit the Mac app too when its CoreFerry session is closed from here.
    pub quit_app_on_close: bool,
    /// The VM's VNC address and frame socket, for ferry-proto; empty for its defaults
    /// (127.0.0.1:5915, `$XDG_RUNTIME_DIR/coreferry-surfaces.sock`).
    pub vnc: String,
    pub surfaces: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            vm: "mac".into(),
            ssh: "mac-vm".into(),
            reims_ctl: String::new(),
            ctrl_is_cmd: true,
            menubar: true,
            radius: 26,
            stop_when_idle: false,
            quit_app_on_close: true,
            vnc: String::new(),
            surfaces: String::new(),
        }
    }
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("coreferry")
}

pub fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("coreferry")
}

impl Settings {
    pub fn load() -> Settings {
        std::fs::read(config_dir().join("settings.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let dir = config_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            let _ = std::fs::write(dir.join("settings.json"), json);
        }
    }
}
