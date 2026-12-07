//! `coreferry setup …` and `coreferry install`: setup without the window, for scripts and AI agents
//! (see INSTALL-AGENT.md). Each step prints what it does; failures exit non-zero.

use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use crate::settings::Settings;
use crate::setup::{self, NewVm, SetupState};

const USAGE: &str = "\
usage:
  coreferry install                      put this AppImage in ~/AppImages, with its desktop entry
  coreferry setup check                  check this computer
  coreferry setup create [--name N] [--cpus N] [--memory GB] [--disk GB]
                                         make the VM and download macOS's installer
  coreferry setup open-installer         start the VM in its window, to install macOS by hand
  coreferry setup connect [--type] [--password-file FILE]
                                         once macOS is installed and at its desktop: serve the
                                         setup command, type it in the Mac (--type, US keyboard),
                                         wait for it, then install CoreFerry's agent
  coreferry setup finish                 install the agent again (SSH already works)
  coreferry setup status                 print the setup's state
The password (for signing in at startup and sudo) comes from --password-file or $COREFERRY_MAC_PASSWORD.";

/// Runs a command-line verb and returns its exit code, or None where the arguments are the
/// window's own.
pub fn main(args: &[String]) -> Option<i32> {
    let r = match args.first().map(String::as_str) {
        Some("install") => install(),
        Some("setup") => setup_cmd(&args[1..]),
        Some("help" | "--help" | "-h") => {
            println!("{USAGE}\n\nThe window: coreferry [--start-desktop | --start-apps | --shut-down | --open APP | --close APP]");
            Ok(())
        }
        _ => return None,
    };
    Some(match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("coreferry: {e}");
            1
        }
    })
}

fn opt(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn say(line: String) {
    println!("{line}");
    let _ = std::io::stdout().flush();
}

fn setup_cmd(args: &[String]) -> Result<(), String> {
    let s = Settings::load();
    match args.first().map(String::as_str) {
        Some("check") => {
            let checks = setup::checks(&s);
            for c in &checks {
                println!("{} {:<11} {}", if c.ok { "ok  " } else { "FAIL" }, c.title, c.detail);
            }
            if checks.iter().any(|c| !c.ok && c.title != "Disk Space") {
                return Err("this computer is not ready".into());
            }
            Ok(())
        }
        Some("create") => {
            let host_cpus = crate::backend::host_cpus();
            let host_mem = crate::backend::host_memory_gib();
            let num = |name: &str, default: u32| -> Result<u32, String> {
                opt(args, name).map(|v| v.parse().map_err(|_| format!("{name} takes a number"))).unwrap_or(Ok(default))
            };
            let vm = NewVm {
                name: opt(args, "--name").unwrap_or_else(|| "coreferry".into()),
                cpus: num("--cpus", (host_cpus / 2).clamp(2, 8))?,
                memory: num("--memory", (host_mem / 2).clamp(4, 12))?,
                disk: num("--disk", 128)?,
            };
            let state = setup::create_vm(&s, &vm, &say)?;
            println!(
                "created {} (VNC display :{}, ssh port {}). Next: coreferry setup open-installer",
                state.vm, state.vnc_display, state.ssh_port
            );
            Ok(())
        }
        Some("open-installer") => {
            let st = state()?;
            crate::backend::start(&vm_settings(&s, &st), false)?;
            println!(
                "{}'s window is open. In it: Disk Utility → erase the empty disk as APFS \"Macintosh HD\"; \
                 Reinstall macOS Tahoe onto it (about an hour, a few restarts); then the setup screens, making \
                 an account with a US keyboard. At the macOS desktop: coreferry setup connect",
                st.vm
            );
            Ok(())
        }
        Some("connect") => {
            let mut st = state()?;
            let password = match opt(args, "--password-file") {
                Some(f) => Some(std::fs::read_to_string(&f).map_err(|e| format!("{f}: {e}"))?.trim_end_matches('\n').to_string()),
                None => std::env::var("COREFERRY_MAC_PASSWORD").ok(),
            }
            .filter(|p| !p.is_empty());
            let b = setup::serve_bootstrap(password.clone())?;
            let cmd = setup::bootstrap_command(b.port);
            if args.iter().any(|a| a == "--type") {
                let pw = password.as_deref().ok_or("--type needs the password (--password-file or $COREFERRY_MAC_PASSWORD)")?;
                if !setup::typeable(pw) {
                    return Err("the password has characters that cannot be typed: run the command by hand".into());
                }
                say("typing the setup command in the Mac's Terminal…".into());
                setup::type_bootstrap(st.vnc_display, b.port, pw)?;
            } else {
                println!("In the Mac's Terminal, run:\n\n    {cmd}\n\nand enter the account's password at sudo's prompt.");
            }
            say("waiting for the Mac (up to 30 minutes)…".into());
            let mut user = None;
            setup::wait_for(Duration::from_secs(1800), || {
                user = b.user.lock().unwrap().clone();
                user.is_some()
            });
            st.user = user.ok_or("the Mac did not run the setup command")?;
            st.stage = "connected".into();
            st.save();
            say(format!("connected as {}", st.user));
            finish(&s, &mut st)
        }
        Some("finish") => {
            let s = Settings::load();
            let mut st = state()?;
            finish(&s, &mut st)
        }
        Some("status") => {
            let st = SetupState::load();
            println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

fn state() -> Result<SetupState, String> {
    let st = SetupState::load();
    if st.vm.is_empty() {
        return Err("no VM made by setup yet: coreferry setup create".into());
    }
    Ok(st)
}

fn vm_settings(s: &Settings, st: &SetupState) -> Settings {
    Settings {
        vm: st.vm.clone(),
        ssh: st.ssh_host(),
        vnc: format!("127.0.0.1:{}", 5900 + st.vnc_display),
        surfaces: st.surfaces(),
        ..s.clone()
    }
}

fn finish(s: &Settings, st: &mut SetupState) -> Result<(), String> {
    setup::finish(st, &say)?;
    vm_settings(s, st).save();
    st.stage = "ready".into();
    st.save();
    println!("{} is ready: CoreFerry uses it now. Open apps from the CoreFerry window, or: coreferry --open Safari", st.vm);
    Ok(())
}

/// Copies the running AppImage to `~/AppImages/CoreFerry.AppImage` and writes its desktop entry and
/// icon, so it launches from the app grid.
fn install() -> Result<(), String> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("no HOME")?);
    let source = std::env::var_os("APPIMAGE").map(PathBuf::from).ok_or("run this from the AppImage")?;
    let dir = home.join("AppImages");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let target = dir.join("CoreFerry.AppImage");
    if source.canonicalize().ok() != target.canonicalize().ok() {
        let tmp = dir.join(".CoreFerry.AppImage.part");
        std::fs::copy(&source, &tmp).map_err(|e| format!("{}: {e}", target.display()))?;
        std::fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
    }
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;

    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
    let icons = data.join("icons/hicolor/scalable/apps");
    std::fs::create_dir_all(&icons).map_err(|e| e.to_string())?;
    let svg = setup::data_dir().join("../icons/hicolor/scalable/apps/app.corethic.CoreFerry.svg");
    let svg = if svg.is_file() { svg } else { setup::data_dir().join("app/data/app.corethic.CoreFerry.svg") };
    std::fs::copy(&svg, icons.join("app.corethic.CoreFerry.svg")).map_err(|e| format!("icon: {e}"))?;
    let apps = data.join("applications");
    std::fs::create_dir_all(&apps).map_err(|e| e.to_string())?;
    let exec = target.display().to_string().replace(' ', "\\s");
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=CoreFerry\nComment=Run macOS, or single Mac apps, as Linux windows\n\
         Exec={exec}\nIcon=app.corethic.CoreFerry\nCategories=System;Emulator;\nKeywords=mac;macos;vm;virtual machine;apps;\n\
         StartupNotify=true\nStartupWMClass=app.corethic.CoreFerry\nActions=start-desktop;start-apps;shut-down;\n\n\
         [Desktop Action start-desktop]\nName=Start macOS\nExec={exec} --start-desktop\n\n\
         [Desktop Action start-apps]\nName=Start macOS for Apps Only\nExec={exec} --start-apps\n\n\
         [Desktop Action shut-down]\nName=Shut Down macOS\nExec={exec} --shut-down\n"
    );
    std::fs::write(apps.join("app.corethic.CoreFerry.desktop"), entry).map_err(|e| e.to_string())?;
    let _ = std::process::Command::new("update-desktop-database").arg(&apps).status();
    println!("installed {} with its desktop entry: CoreFerry is in the app grid", target.display());
    Ok(())
}
