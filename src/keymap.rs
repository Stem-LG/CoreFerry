//! Linux evdev key codes -> QEMU "qnum" (XT set-1 scancode, 0xE0-prefixed keys as 0x80 | code).
//! Physical keys, not characters, so the guest's own keyboard layout applies.

/// `ctrl_is_cmd`: Linux Ctrl sends macOS Command (and Super sends Control), so Ctrl+C/V/W/Q work.
pub fn qnum(evdev: u32, ctrl_is_cmd: bool) -> Option<u32> {
    if ctrl_is_cmd {
        match evdev {
            29 => return Some(0xdb),  // Left Ctrl  -> Left Command
            97 => return Some(0xdc),  // Right Ctrl -> Right Command
            125 => return Some(0x1d), // Left Super -> Left Control
            126 => return Some(0x9d), // Right Super -> Right Control
            _ => {}
        }
    }
    Some(match evdev {
        // Below 84, evdev codes are the XT set-1 scancodes themselves.
        1..=83 => evdev,
        86 => 0x56,  // 102nd key (ISO backslash)
        87 => 0x57,  // F11
        88 => 0x58,  // F12
        96 => 0x9c,  // keypad Enter
        97 => 0x9d,  // Right Ctrl
        98 => 0xb5,  // keypad /
        100 => 0xb8, // Right Alt
        102 => 0xc7, // Home
        103 => 0xc8, // Up
        104 => 0xc9, // Page Up
        105 => 0xcb, // Left
        106 => 0xcd, // Right
        107 => 0xcf, // End
        108 => 0xd0, // Down
        109 => 0xd1, // Page Down
        110 => 0xd2, // Insert
        111 => 0xd3, // Delete
        125 => 0xdb, // Left Super
        126 => 0xdc, // Right Super
        127 => 0xdd, // Menu
        _ => return None,
    })
}
