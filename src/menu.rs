//! The app's menu bar, native: the guest agent reads the app's menus through Accessibility
//! (`menubar` and `menu` lines, see guest/agent/agent.swift), and CoreFerry draws them here in the
//! desktop's font and colour scheme, as a strip above each window and xdg popups below it. Picking
//! an item has the agent press it in the app. No pixels of the macOS menu bar are involved.

use pangocairo::{cairo, pango};

/// One item of a menu, as the agent reads it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Item {
    /// Its index in the macOS menu (alternates included), for the path the agent presses.
    pub index: usize,
    pub title: String,
    pub enabled: bool,
    pub separator: bool,
    /// Its key equivalent, as the keys pressed on Linux (`Ctrl+Shift+N`).
    pub shortcut: String,
    pub checked: bool,
    pub submenu: bool,
}

/// The items of a `menu` line's JSON, without the alternates (shown by macOS only while a
/// modifier is held).
pub fn parse_items(json: &str, ctrl_is_cmd: bool) -> Vec<Item> {
    let Ok(serde_json::Value::Array(list)) = serde_json::from_str(json) else { return Vec::new() };
    let mut items: Vec<Item> = list
        .iter()
        .enumerate()
        .filter(|(_, v)| !v.get("alt").and_then(|a| a.as_bool()).unwrap_or(false))
        .map(|(index, v)| {
            let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            let b = |k: &str| v.get(k).and_then(|x| x.as_bool()).unwrap_or(false);
            let m = v.get("m").and_then(|x| x.as_i64()).unwrap_or(0);
            let key = match (s("k"), v.get("g").and_then(|x| x.as_i64())) {
                (k, _) if !k.is_empty() => Some(k),
                (_, Some(g)) => glyph(g).map(str::to_string),
                _ => None,
            };
            Item {
                index,
                title: s("t"),
                enabled: b("e"),
                separator: b("sep"),
                shortcut: key.map(|k| shortcut(&k, m, ctrl_is_cmd)).unwrap_or_default(),
                checked: b("x"),
                submenu: b("s"),
            }
        })
        .collect();
    // No separator at either end, nor two together (what hid between them were alternates).
    items.dedup_by(|b, a| a.separator && b.separator);
    while items.first().is_some_and(|i| i.separator) {
        items.remove(0);
    }
    while items.last().is_some_and(|i| i.separator) {
        items.pop();
    }
    items
}

/// A key equivalent as the keys pressed on Linux. `m` is Accessibility's modifier mask: 1 Shift,
/// 2 Option, 4 Control, 8 no Command. With `ctrl_is_cmd`, Linux Ctrl is Command and Super is
/// Control (`keymap`).
fn shortcut(key: &str, m: i64, ctrl_is_cmd: bool) -> String {
    let (cmd, control) = if ctrl_is_cmd { ("Ctrl", "Super") } else { ("Super", "Ctrl") };
    let mut parts = Vec::new();
    if m & 4 != 0 {
        parts.push(control);
    }
    if m & 2 != 0 {
        parts.push("Alt");
    }
    if m & 1 != 0 {
        parts.push("Shift");
    }
    if m & 8 == 0 {
        parts.push(cmd);
    }
    let key = match key {
        " " => "Space".to_string(),
        k => k.to_uppercase(),
    };
    parts.push(&key);
    parts.join("+")
}

/// The names of the glyphs Accessibility gives for keys with no character (`kMenu…Glyph`).
fn glyph(g: i64) -> Option<&'static str> {
    Some(match g {
        0x02 => "Tab",
        0x04 | 0x0B => "Enter",
        0x17 => "Backspace",
        0x1B => "Esc",
        0x0A => "Delete",
        0x64 => "Left",
        0x65 => "Right",
        0x68 => "Up",
        0x6A => "Down",
        0x66 => "Home",
        0x67 => "End",
        0x62 => "Page Up",
        0x6B => "Page Down",
        0x6F..=0x7E => return fkey(g - 0x6E),
        0x09 => "Space",
        _ => return None,
    })
}

fn fkey(n: i64) -> Option<&'static str> {
    ["F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "F13", "F14", "F15"]
        .get(n as usize - 1)
        .copied()
}

/// The desktop's look: its interface font and whether it prefers dark.
pub struct Style {
    font: pango::FontDescription,
    pub dark: bool,
}

impl Style {
    /// GNOME's settings, where `gsettings` answers; Adwaita's defaults otherwise.
    pub fn from_desktop() -> Style {
        let get = |key: &str| {
            std::process::Command::new("gsettings")
                .args(["get", "org.gnome.desktop.interface", key])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_matches('\'').to_string())
                .filter(|s| !s.is_empty())
        };
        let font = get("font-name").unwrap_or_else(|| "Adwaita Sans 11".into());
        let dark = get("color-scheme").is_some_and(|s| s.contains("dark"));
        Style { font: pango::FontDescription::from_string(&font), dark }
    }

    fn fg(&self, alpha: f64) -> (f64, f64, f64, f64) {
        if self.dark { (1.0, 1.0, 1.0, alpha) } else { (0.0, 0.0, 0.0, 0.8 * alpha) }
    }

    fn layout(&self, cr: &cairo::Context, text: &str, bold: bool) -> pango::Layout {
        let layout = pangocairo::functions::create_layout(cr);
        let mut font = self.font.clone();
        if bold {
            font.set_weight(pango::Weight::Bold);
        }
        layout.set_font_description(Some(&font));
        layout.set_text(text);
        layout
    }

    /// The pixel size of `text`.
    fn measure(&self, text: &str, bold: bool) -> (i32, i32) {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 1, 1).expect("cairo surface");
        let cr = cairo::Context::new(&surface).expect("cairo context");
        self.layout(&cr, text, bold).pixel_size()
    }
}

fn set(cr: &cairo::Context, (r, g, b, a): (f64, f64, f64, f64)) {
    cr.set_source_rgba(r, g, b, a);
}

fn rounded(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    use std::f64::consts::PI;
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -PI / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, PI / 2.0);
    cr.arc(x + r, y + h - r, r, PI / 2.0, PI);
    cr.arc(x + r, y + r, r, PI, 3.0 * PI / 2.0);
    cr.close_path();
}

/// Draws with `f` on a `w` x `h` surface and returns its pixels, 0xAARRGGBB premultiplied (as
/// wl_shm's ARGB8888 is).
fn paint(w: i32, h: i32, f: impl FnOnce(&cairo::Context)) -> Vec<u32> {
    let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, w, h).expect("cairo surface");
    {
        let cr = cairo::Context::new(&surface).expect("cairo context");
        f(&cr);
    }
    surface.flush();
    let stride = surface.stride() as usize;
    let data = surface.data().expect("cairo data");
    let mut out = Vec::with_capacity((w * h) as usize);
    for y in 0..h as usize {
        let row = &data[y * stride..y * stride + w as usize * 4];
        out.extend(row.chunks_exact(4).map(|p| u32::from_ne_bytes([p[0], p[1], p[2], p[3]])));
    }
    out
}

/// The menu bar's titles laid out on the strip: (menu bar index, title, x0, x1). The Apple menu
/// (index 0) is the guest's, not the app's, and is left out; the app's own menu is bold.
pub struct Strip {
    pub items: Vec<(usize, String, i32, i32)>,
    pub width: i32,
}

const STRIP_PAD: i32 = 10;
const STRIP_GAP: i32 = 4;

impl Strip {
    pub fn new(style: &Style, titles: &[String]) -> Strip {
        let mut x = 8;
        let mut items = Vec::new();
        for (i, t) in titles.iter().enumerate().skip(1) {
            let (w, _) = style.measure(t, i == 1);
            items.push((i, t.clone(), x, x + w + 2 * STRIP_PAD));
            x += w + 2 * STRIP_PAD + STRIP_GAP;
        }
        Strip { items, width: x + 8 }
    }

    /// The menu bar index of the title at `x`.
    pub fn at(&self, x: i32) -> Option<usize> {
        self.items.iter().find(|(_, _, x0, x1)| x >= *x0 && x < *x1).map(|(i, ..)| *i)
    }

    pub fn span(&self, index: usize) -> Option<(i32, i32)> {
        self.items.iter().find(|(i, ..)| *i == index).map(|(_, _, x0, x1)| (*x0, *x1))
    }

    /// The strip's pixels, `w` x `h`, with the title of `open` (its menu open) or `hover` lit.
    pub fn draw(&self, style: &Style, w: i32, h: i32, open: Option<usize>, hover: Option<usize>) -> Vec<u32> {
        paint(w, h, |cr| {
            let bg = if style.dark { (0.18, 0.18, 0.196, 1.0) } else { (0.92, 0.92, 0.93, 1.0) };
            set(cr, bg);
            cr.paint().ok();
            for (i, title, x0, x1) in &self.items {
                let lit = open == Some(*i) || (open.is_none() && hover == Some(*i));
                if lit {
                    set(cr, style.fg(if open == Some(*i) { 0.16 } else { 0.08 }));
                    rounded(cr, *x0 as f64, 3.0, (*x1 - *x0) as f64, h as f64 - 6.0, 6.0);
                    cr.fill().ok();
                }
                let layout = style.layout(cr, title, *i == 1);
                let (_, th) = layout.pixel_size();
                set(cr, style.fg(1.0));
                cr.move_to((*x0 + STRIP_PAD) as f64, ((h - th) / 2) as f64);
                pangocairo::functions::show_layout(cr, &layout);
            }
        })
    }
}

const MENU_PAD: i32 = 6;
const ROW_H: i32 = 32;
const SEP_H: i32 = 13;
const ITEM_PAD: i32 = 12;
const CHECK_W: i32 = 24;
const ARROW_W: i32 = 22;
const SHORTCUT_GAP: i32 = 36;
pub const MENU_RADIUS: f64 = 12.0;

/// A menu laid out: its size, and each item's rows (its index in `items`, y0, y1).
pub struct MenuLayout {
    pub w: i32,
    pub h: i32,
    pub rows: Vec<(usize, i32, i32)>,
    checks: bool,
}

impl MenuLayout {
    pub fn new(style: &Style, items: &[Item]) -> MenuLayout {
        let checks = items.iter().any(|i| i.checked);
        let arrows = items.iter().any(|i| i.submenu);
        let (mut title_w, mut key_w) = (0, 0);
        for i in items.iter().filter(|i| !i.separator) {
            title_w = title_w.max(style.measure(&i.title, false).0);
            if !i.shortcut.is_empty() {
                key_w = key_w.max(style.measure(&i.shortcut, false).0);
            }
        }
        let w = MENU_PAD * 2
            + ITEM_PAD * 2
            + if checks { CHECK_W } else { 0 }
            + title_w
            + if key_w > 0 { SHORTCUT_GAP + key_w } else { 0 }
            + if arrows { ARROW_W } else { 0 };
        let mut y = MENU_PAD;
        let mut rows = Vec::new();
        for (n, i) in items.iter().enumerate() {
            let h = if i.separator { SEP_H } else { ROW_H };
            rows.push((n, y, y + h));
            y += h;
        }
        MenuLayout { w: w.max(180), h: (y + MENU_PAD).max(2 * MENU_PAD + 1), rows, checks }
    }

    /// The item at `y`, where it is one that can be picked or opened.
    pub fn at(&self, items: &[Item], y: i32) -> Option<usize> {
        self.rows
            .iter()
            .find(|(n, y0, y1)| y >= *y0 && y < *y1 && !items[*n].separator)
            .map(|(n, ..)| *n)
    }

    pub fn row(&self, n: usize) -> Option<(i32, i32)> {
        self.rows.iter().find(|(m, ..)| *m == n).map(|(_, y0, y1)| (*y0, *y1))
    }

    /// The menu's pixels, with item `hover` lit.
    pub fn draw(&self, style: &Style, items: &[Item], hover: Option<usize>) -> Vec<u32> {
        let (w, h) = (self.w as f64, self.h as f64);
        paint(self.w, self.h, |cr| {
            // Adwaita's popover: a rounded card with a hairline edge.
            let bg = if style.dark { (0.212, 0.212, 0.227, 1.0) } else { (1.0, 1.0, 1.0, 1.0) };
            rounded(cr, 0.5, 0.5, w - 1.0, h - 1.0, MENU_RADIUS);
            set(cr, bg);
            cr.fill_preserve().ok();
            set(cr, if style.dark { (1.0, 1.0, 1.0, 0.08) } else { (0.0, 0.0, 0.0, 0.14) });
            cr.set_line_width(1.0);
            cr.stroke().ok();
            for &(n, y0, y1) in &self.rows {
                let item = &items[n];
                if item.separator {
                    set(cr, style.fg(0.12));
                    let y = (y0 + y1) as f64 / 2.0;
                    cr.rectangle((MENU_PAD + ITEM_PAD) as f64, y.floor(), w - 2.0 * (MENU_PAD + ITEM_PAD) as f64, 1.0);
                    cr.fill().ok();
                    continue;
                }
                if hover == Some(n) && item.enabled {
                    set(cr, style.fg(0.1));
                    rounded(cr, MENU_PAD as f64, y0 as f64, w - 2.0 * MENU_PAD as f64, (y1 - y0) as f64, 6.0);
                    cr.fill().ok();
                }
                let alpha = if item.enabled { 1.0 } else { 0.5 };
                let mut x = MENU_PAD + ITEM_PAD;
                if self.checks {
                    if item.checked {
                        set(cr, style.fg(alpha));
                        cr.set_line_width(2.0);
                        let (cx, cy) = (x as f64 + 2.0, (y0 + y1) as f64 / 2.0);
                        cr.move_to(cx, cy);
                        cr.line_to(cx + 4.0, cy + 4.0);
                        cr.line_to(cx + 12.0, cy - 5.0);
                        cr.stroke().ok();
                    }
                    x += CHECK_W;
                }
                let layout = style.layout(cr, &item.title, false);
                let (_, th) = layout.pixel_size();
                let ty = (y0 + (y1 - y0 - th) / 2) as f64;
                set(cr, style.fg(alpha));
                cr.move_to(x as f64, ty);
                pangocairo::functions::show_layout(cr, &layout);
                let mut right = self.w - MENU_PAD - ITEM_PAD;
                if item.submenu {
                    set(cr, style.fg(alpha * 0.8));
                    cr.set_line_width(1.6);
                    let (ax, ay) = ((right - 6) as f64, (y0 + y1) as f64 / 2.0);
                    cr.move_to(ax - 3.0, ay - 5.0);
                    cr.line_to(ax + 2.0, ay);
                    cr.line_to(ax - 3.0, ay + 5.0);
                    cr.stroke().ok();
                    right -= ARROW_W;
                }
                if !item.shortcut.is_empty() {
                    let layout = style.layout(cr, &item.shortcut, false);
                    let (kw, _) = layout.pixel_size();
                    set(cr, style.fg(alpha * 0.55));
                    cr.move_to((right - kw) as f64, ty);
                    pangocairo::functions::show_layout(cr, &layout);
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_drop_alternates_and_stray_separators() {
        let json = r#"[{"t":"New Window","e":true,"k":"N","m":0},{"t":"New Private Window","e":true,"k":"N","m":1},
            {"t":"Close Window","e":true,"k":"W","m":0},{"t":"Close Window","e":true,"k":"W","m":1,"alt":true},
            {"t":"","e":false,"sep":true},{"t":"","e":false,"sep":true},{"t":"Find","e":true,"s":true},
            {"t":"","e":false,"sep":true}]"#;
        let items = parse_items(json, true);
        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, ["New Window", "New Private Window", "Close Window", "", "Find"]);
        assert_eq!(items[1].shortcut, "Shift+Ctrl+N");
        assert_eq!(items[4].index, 6);
        assert!(items[4].submenu);
    }

    #[test]
    fn shortcuts_name_linux_keys() {
        assert_eq!(shortcut("t", 2, true), "Alt+Ctrl+T");
        assert_eq!(shortcut("d", 24, true), "D"); // Control? no: 8 = no Command, 16 = Fn
        assert_eq!(shortcut("q", 0, false), "Super+Q");
        assert_eq!(shortcut("f", 4, true), "Super+Ctrl+F");
    }
}

/// Renders the strip and a menu to `$FERRY_PREVIEW` (a PPM over grey), to look at the drawing.
#[cfg(test)]
#[test]
fn preview() {
    let Some(out) = std::env::var_os("FERRY_PREVIEW") else { return };
    let style = Style::from_desktop();
    let titles: Vec<String> =
        ["Apple", "Safari", "File", "Edit", "View", "History", "Bookmarks", "Window", "Help"].map(String::from).to_vec();
    let strip = Strip::new(&style, &titles);
    let json = std::fs::read_to_string(std::env::var("FERRY_PREVIEW_MENU").unwrap()).unwrap();
    let items = parse_items(&json, true);
    let layout = MenuLayout::new(&style, &items);
    let (sw, sh) = (strip.width.max(layout.w + 40), 30);
    let (w, h) = (sw, sh + 10 + layout.h);
    let mut canvas = vec![0xff80_8080u32; (w * h) as usize];
    let s = strip.draw(&style, sw, sh, Some(2), None);
    canvas[..(sw * sh) as usize].copy_from_slice(&s);
    let m = layout.draw(&style, &items, Some(2));
    for y in 0..layout.h {
        for x in 0..layout.w {
            let p = m[(y * layout.w + x) as usize];
            let a = p >> 24;
            let d = &mut canvas[((sh + 10 + y) * w + 20 + x) as usize];
            let mix = |sh: u32| (((p >> sh) & 0xff) + ((*d >> sh) & 0xff) * (255 - a) / 255).min(255);
            *d = 0xff00_0000 | mix(16) << 16 | mix(8) << 8 | mix(0);
        }
    }
    let mut ppm = format!("P6 {w} {h} 255\n").into_bytes();
    for p in canvas {
        ppm.extend([(p >> 16) as u8, (p >> 8) as u8, p as u8]);
    }
    std::fs::write(out, ppm).unwrap();
}
