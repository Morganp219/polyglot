//! Keyboard shortcuts as text, so custom keybindings can be saved in settings.
//!
//! The format is portable: `Cmd` is Cmd on macOS and Ctrl elsewhere (egui's `COMMAND`),
//! `Ctrl` is the real Control key, then `Alt`, `Shift` and an egui key name: `Cmd+Shift+P`.

use eframe::egui::{Key, KeyboardShortcut, Modifiers};

pub fn to_string(s: &KeyboardShortcut) -> String {
    let m = s.modifiers;
    let mut out = String::new();
    // Off macOS, Ctrl *is* the command key, so a Ctrl that comes with command is just "Cmd".
    if m.ctrl && !(m.command && !cfg!(target_os = "macos")) {
        out.push_str("Ctrl+");
    }
    if m.command || m.mac_cmd {
        out.push_str("Cmd+");
    }
    if m.alt {
        out.push_str("Alt+");
    }
    if m.shift {
        out.push_str("Shift+");
    }
    out.push_str(s.logical_key.name());
    out
}

pub fn parse(s: &str) -> Option<KeyboardShortcut> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // The key itself may be "+" ("Cmd++"), so split off the last part by hand.
    let (mods, key) = match s.rfind('+') {
        Some(i) if i + 1 == s.len() && i > 0 => (&s[..i.saturating_sub(1)], "+"),
        Some(i) => (&s[..i], &s[i + 1..]),
        None => ("", s),
    };
    let key = Key::from_name(key).or_else(|| Key::from_name(&key.to_uppercase()))?;
    let mut m = Modifiers::NONE;
    for part in mods.split('+').filter(|p| !p.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "cmd" | "command" | "super" | "meta" => {
                m.command = true;
                m.mac_cmd |= Modifiers::COMMAND.mac_cmd;
                m.ctrl |= Modifiers::COMMAND.ctrl;
            }
            "ctrl" | "control" => m.ctrl = true,
            "alt" | "option" | "opt" => m.alt = true,
            "shift" => m.shift = true,
            _ => return None,
        }
    }
    Some(KeyboardShortcut::new(m, key))
}

/// The shortcut a key press makes, as it would be recorded in the keybindings editor.
/// Plain letters without modifiers are refused (they would make typing impossible),
/// but F-keys and other special keys may stand alone.
pub fn from_press(key: Key, mods: Modifiers) -> Option<KeyboardShortcut> {
    // Holding a modifier on its own is not a shortcut yet: wait for the real key.
    if is_modifier(key) {
        return None;
    }
    let mut m = Modifiers::NONE;
    if mods.command || mods.mac_cmd {
        m = Modifiers::COMMAND;
    }
    if mods.ctrl && (cfg!(target_os = "macos") || !mods.command) {
        m.ctrl = true;
    }
    m.alt = mods.alt;
    m.shift = mods.shift;
    let modified = m.command || m.ctrl || m.alt;
    let standalone = matches!(
        key,
        Key::F1 | Key::F2 | Key::F3 | Key::F4 | Key::F5 | Key::F6 | Key::F7 | Key::F8 | Key::F9 | Key::F10 | Key::F11 | Key::F12
            | Key::F13 | Key::F14 | Key::F15 | Key::F16 | Key::F17 | Key::F18 | Key::F19 | Key::F20
    );
    if !modified && !standalone {
        return None;
    }
    Some(KeyboardShortcut::new(m, key))
}

fn is_modifier(key: Key) -> bool {
    matches!(key.name(), "ShiftLeft" | "ShiftRight" | "ControlLeft" | "ControlRight" | "AltLeft" | "AltRight" | "SuperLeft" | "SuperRight")
}

/// How specific a shortcut is: more modifiers must be matched first.
pub fn specificity(s: &KeyboardShortcut) -> u8 {
    let m = s.modifiers;
    m.command as u8 + (m.ctrl && !m.command) as u8 + m.alt as u8 + m.shift as u8
}

/// Two shortcuts that would fire on the same key press.
pub fn same(a: &KeyboardShortcut, b: &KeyboardShortcut) -> bool {
    a.logical_key == b.logical_key && to_string(a) == to_string(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for s in ["Cmd+Shift+P", "Ctrl+`", "Alt+Up", "F12", "Cmd+Alt+[", "Ctrl+Shift+Cmd+Right", "Cmd+="] {
            let k = parse(s).unwrap_or_else(|| panic!("parse {s}"));
            let back = to_string(&k);
            assert_eq!(parse(&back).map(|k| to_string(&k)), Some(back.clone()), "{s} -> {back}");
            assert_eq!(parse(&back).map(|k| k.logical_key), Some(k.logical_key));
        }
        assert_eq!(parse("Cmd+Shift+P"), Some(KeyboardShortcut::new(Modifiers::COMMAND | Modifiers::SHIFT, Key::P)));
        assert_eq!(parse("Cmd+p"), Some(KeyboardShortcut::new(Modifiers::COMMAND, Key::P)));
        assert_eq!(parse("Hyper+P"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn recording() {
        assert_eq!(from_press(Key::A, Modifiers::NONE), None);
        assert_eq!(from_press(Key::AltLeft, Modifiers::CTRL), None);
        assert_eq!(from_press(Key::A, Modifiers::SHIFT), None);
        assert!(from_press(Key::F5, Modifiers::NONE).is_some());
        let s = from_press(Key::K, Modifiers::COMMAND).unwrap();
        assert_eq!(to_string(&s), "Cmd+K");
    }
}
