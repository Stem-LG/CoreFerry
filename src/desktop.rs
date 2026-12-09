//! The Linux desktop's entry for a Mac app: GNOME (and other shells) name a window and give it an
//! icon by the `.desktop` file whose name is the window's app_id. CoreFerry writes one for each app
//! it shows, with the app's own icon taken from the guest, so the app also launches from the app
//! grid.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result};

/// The app_id of `app`'s windows, which names its desktop entry.
pub fn app_id(app: &str) -> String {
    let clean: String = app.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    format!("coreferry.{clean}")
}

/// JXA that prints the app's icon as a base64 PNG, 256 px.
const ICON_JS: &str = r#"
ObjC.import('AppKit')
function run(argv) {
    const ws = $.NSWorkspace.sharedWorkspace
    const path = ws.fullPathForApplication(argv[0])
    if (!path || path.isNil()) throw new Error('no app named ' + argv[0])
    const icon = ws.iconForFile(path)
    icon.size = $.NSMakeSize(256, 256)
    const cg = icon.CGImageForProposedRectContextHints($(), $(), $())
    const rep = $.NSBitmapImageRep.alloc.initWithCGImage(cg)
    const png = rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $({}))
    return png.base64EncodedStringWithOptions(0).js
}
"#;

/// Writes `app`'s desktop entry and icon where they are missing or out of date. Runs ssh, so call
/// it off the event loop.
pub fn ensure(ssh: &str, app: &str) -> Result<()> {
    let id = app_id(app);
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("no HOME")?;
    let icon = data.join(format!("icons/hicolor/256x256/apps/{id}.png"));
    if !icon.exists() {
        let png = fetch_icon(ssh, app)?;
        std::fs::create_dir_all(icon.parent().unwrap())?;
        std::fs::write(&icon, png)?;
    }
    // Run from CoreFerry's AppImage, through the bundled loader: `run`, which starts it.
    let exe = match std::env::var_os("FERRY_EXE") {
        Some(e) => PathBuf::from(e),
        None => std::env::current_exe()?,
    };
    let entry = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={app}\n\
         Comment={app} from the macOS VM (CoreFerry)\n\
         Exec=\"{exe}\" \"{app}\"\n\
         Icon={icon}\n\
         StartupWMClass={id}\n\
         Categories=CoreFerry;\n\
         X-CoreFerry-App={app}\n",
        exe = exe.display(),
        icon = icon.display(),
    );
    let path = data.join(format!("applications/{id}.desktop"));
    if std::fs::read_to_string(&path).ok().as_deref() != Some(entry.as_str()) {
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, entry)?;
    }
    Ok(())
}

fn fetch_icon(ssh: &str, app: &str) -> Result<Vec<u8>> {
    let mut child = Command::new("ssh")
        .args(["-T", ssh, "osascript", "-l", "JavaScript", "-", &crate::shell_quote(app)])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting ssh for the app's icon")?;
    child.stdin.take().unwrap().write_all(ICON_JS.as_bytes())?;
    let out = child.wait_with_output()?;
    anyhow::ensure!(out.status.success(), "icon of {app}: {}", String::from_utf8_lossy(&out.stderr).trim());
    decode_base64(String::from_utf8_lossy(&out.stdout).trim()).context("icon of {app}: not base64")
}

fn decode_base64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let bytes: Vec<u8> = s.bytes().filter(|&c| c != b'=' && !c.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        out.extend_from_slice(&n.to_be_bytes()[1..chunk.len()]);
    }
    Some(out)
}
