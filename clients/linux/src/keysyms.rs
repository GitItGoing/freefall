//! Key names (the brain's `press` grammar) to X keysyms, and pointer buttons
//! to X button numbers and evdev codes. Pure, so it is tested on any OS.
//!
//! XTest (X11 drive mode) needs a keycode: the backend looks the keysym up
//! in the keyboard map. The RemoteDesktop portal (Wayland drive mode) takes
//! the keysym itself.

use freefall_client_core::lines::Button;

const NAMED: &[(&str, u32)] = &[
    // The brain names keys the macOS way: "delete" is backspace.
    ("delete", 0xff08),
    ("backspace", 0xff08),
    ("tab", 0xff09),
    ("return", 0xff0d),
    ("enter", 0xff0d),
    ("ret", 0xff0d),
    ("↩", 0xff0d),
    ("escape", 0xff1b),
    ("esc", 0xff1b),
    ("bksp", 0xff08),
    ("forwarddelete", 0xffff),
    // The brain sends the line as the model wrote it, so every alias in its
    // key table (src/freefall/act/keys.py) is a name here too.
    ("del", 0xffff),
    ("home", 0xff50),
    ("left", 0xff51),
    ("arrowleft", 0xff51),
    ("up", 0xff52),
    ("arrowup", 0xff52),
    ("right", 0xff53),
    ("arrowright", 0xff53),
    ("down", 0xff54),
    ("arrowdown", 0xff54),
    ("pageup", 0xff55),
    ("page_up", 0xff55),
    ("pgup", 0xff55),
    ("pagedown", 0xff56),
    ("page_down", 0xff56),
    ("pgdn", 0xff56),
    ("end", 0xff57),
    ("insert", 0xff63),
    ("help", 0xff6a),
    ("space", 0x0020),
    ("spacebar", 0x0020),
    ("plus", 0x002b),
    ("minus", 0x002d),
    ("equal", 0x003d),
    ("equals", 0x003d),
    ("comma", 0x002c),
    ("period", 0x002e),
    ("slash", 0x002f),
    ("backslash", 0x005c),
    ("semicolon", 0x003b),
    ("quote", 0x0027),
    ("backtick", 0x0060),
    ("grave", 0x0060),
    ("capslock", 0xffe5),
    ("shift", 0xffe1),
    ("⇧", 0xffe1),
    ("rightshift", 0xffe2),
    ("control", 0xffe3),
    ("ctrl", 0xffe3),
    ("ctl", 0xffe3),
    ("⌃", 0xffe3),
    ("rightcontrol", 0xffe4),
    ("rightctrl", 0xffe4),
    ("option", 0xffe9),
    ("alt", 0xffe9),
    ("opt", 0xffe9),
    ("⌥", 0xffe9),
    ("rightoption", 0xffea),
    ("rightalt", 0xffea),
    // cmd is the Super key, as on Windows. With `platform: "linux"` the brain
    // plans ctrl shortcuts instead.
    ("cmd", 0xffeb),
    ("win", 0xffeb),
    ("super", 0xffeb),
    ("command", 0xffeb),
    ("meta", 0xffeb),
    ("⌘", 0xffeb),
    ("rightcmd", 0xffec),
    ("rightwin", 0xffec),
    ("mute", 0x1008ff12),
    ("volumedown", 0x1008ff11),
    ("volumeup", 0x1008ff13),
];

pub const ESCAPE: u32 = 0xff1b;

/// Modifier keysyms: drive input must not start while the user holds one.
/// The last two are AltGr (ISO_Level3_Shift and Mode_switch), which changes
/// what every other key types (upstream #2224).
pub const MODIFIERS: [u32; 10] = [
    0xffe1, 0xffe2, 0xffe3, 0xffe4, 0xffe9, 0xffea, 0xffeb, 0xffec, 0xfe03, 0xff7e,
];

/// Shift, Control, Alt and Super: with one of these down a key is a shortcut,
/// not text.
pub fn is_modifier(keysym: u32) -> bool {
    MODIFIERS.contains(&keysym)
}

/// The X keyboard as the core protocol reports it (`GetKeyboardMapping`), with
/// the state that decides what a key types.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KeyMap {
    pub min_keycode: u8,
    pub per_keycode: u8,
    pub syms: Vec<u32>,
    /// The active layout: 0 is the first one configured.
    pub group: u8,
    pub caps_lock: bool,
}

/// The character a keysym types, for the characters `char_keysym` makes.
pub fn keysym_char(sym: u32) -> Option<char> {
    match sym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(sym),
        0x0100_0100..=0x0110_ffff => char::from_u32(sym - 0x0100_0000),
        _ => None,
    }
}

/// Two columns that are one letter's lower and upper case: Caps Lock swaps them.
fn is_letter_pair(low: u32, high: u32) -> bool {
    match (keysym_char(low), keysym_char(high)) {
        (Some(l), Some(h)) => l != h && l.to_uppercase().eq(std::iter::once(h)),
        _ => false,
    }
}

/// The plain and Shift columns for a key that is to type `sym`: a letter gets
/// both its cases, so Caps Lock changes it as it does any other letter key.
pub fn key_pair(sym: u32) -> [u32; 2] {
    let Some(c) = keysym_char(sym) else { return [sym, sym] };
    let one = |mut it: Box<dyn Iterator<Item = char>>| it.next().filter(|_| it.next().is_none()).and_then(char_keysym);
    let low = one(Box::new(c.to_lowercase())).unwrap_or(sym);
    let high = one(Box::new(c.to_uppercase())).unwrap_or(sym);
    if is_letter_pair(low, high) && (sym == low || sym == high) {
        [low, high]
    } else {
        [sym, sym]
    }
}

/// Whether `sym` needs Shift on a key with these columns; None: not on it.
fn needs_shift([low, high]: [u32; 2], sym: u32, caps: bool) -> Option<bool> {
    let shift = match sym {
        0 => return None,
        s if s == low => false,
        s if s == high => true,
        _ => return None,
    };
    Some(shift != (caps && is_letter_pair(low, high)))
}

impl KeyMap {
    /// Whether `sym` on a borrowed key ([`key_pair`]) needs Shift.
    pub fn pair_shift(&self, pair: [u32; 2], sym: u32, text: bool) -> Option<bool> {
        needs_shift(pair, sym, text && self.caps_lock)
    }

    fn chunks(&self) -> impl Iterator<Item = (u8, &[u32])> {
        self.syms
            .chunks(self.per_keycode.max(1) as usize)
            .enumerate()
            .map(|(i, c)| (self.min_keycode.saturating_add(i as u8), c))
    }

    /// The two columns (plain, with Shift) a key types from in the active
    /// layout. The core protocol lists two layouts; a third or fourth has
    /// none here, and its characters go through a borrowed key.
    fn levels(&self, chunk: &[u32]) -> Option<[u32; 2]> {
        let at = |i: usize| chunk.get(i).copied().unwrap_or(0);
        match self.group {
            0 => Some([at(0), at(1)]),
            // A key with one layout only is the same in the second.
            1 if (at(2), at(3)) == (0, 0) => Some([at(0), at(1)]),
            1 => Some([at(2), at(3)]),
            _ => None,
        }
    }

    /// The key that types `sym` now, and whether it needs Shift; plain keys
    /// first. `text`: a character to type, so Caps Lock counts; a shortcut's
    /// key is pressed as it is.
    pub fn find(&self, sym: u32, text: bool) -> Option<(u8, bool)> {
        self.chunks()
            .filter_map(|(code, chunk)| {
                let shift = needs_shift(self.levels(chunk)?, sym, text && self.caps_lock)?;
                Some((code, shift))
            })
            .min_by_key(|(_, shift)| *shift)
    }

    /// Every key with `sym` in any column (modifier keys sit in one).
    pub fn codes(&self, sym: u32) -> Vec<u8> {
        self.chunks()
            .filter(|(_, chunk)| sym != 0 && chunk.contains(&sym))
            .map(|(code, _)| code)
            .collect()
    }

    /// The key of a modifier: one that is nothing else without Shift first.
    pub fn modifier(&self, sym: u32) -> Option<u8> {
        self.chunks()
            .filter(|(_, chunk)| sym != 0 && chunk.contains(&sym))
            .min_by_key(|(_, chunk)| chunk[0] != sym)
            .map(|(code, _)| code)
    }

    /// Whether `code` still types what we lent it, and nothing else.
    pub fn carries(&self, code: u8, pair: [u32; 2]) -> bool {
        self.chunks()
            .find(|(c, _)| *c == code)
            .is_some_and(|(_, chunk)| chunk.contains(&pair[0]) && chunk.iter().all(|s| *s == 0 || pair.contains(s)))
    }

    /// Take `codes` out of the map: keys we lent a character are not the
    /// user's.
    pub fn blank(&mut self, codes: &[u8]) {
        let per = self.per_keycode.max(1) as usize;
        for code in codes {
            let from = code.saturating_sub(self.min_keycode) as usize * per;
            if let Some(chunk) = self.syms.get_mut(from..from + per) {
                chunk.fill(0);
            }
        }
    }

    /// Keycodes no key uses, the highest first.
    pub fn spare(&self) -> Vec<u8> {
        let mut out: Vec<u8> = self
            .chunks()
            .filter(|(_, chunk)| chunk.iter().all(|s| *s == 0))
            .map(|(code, _)| code)
            .collect();
        out.reverse();
        out
    }
}

/// A keysym for one character: Latin-1 maps to itself, the rest of Unicode
/// to 0x0100_0000 + code point (the X convention).
pub fn char_keysym(c: char) -> Option<u32> {
    let cp = c as u32;
    match c {
        '\n' => Some(0xff0d),
        '\t' => Some(0xff09),
        _ if c.is_control() => None,
        _ if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) => Some(cp),
        _ => Some(0x0100_0000 + cp),
    }
}

pub fn keysym(key: &str) -> Result<u32, String> {
    let k = key.to_ascii_lowercase();
    if let Some((_, sym)) = NAMED.iter().find(|(n, _)| *n == k) {
        return Ok(*sym);
    }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u32>().ok())
        && (1..=12).contains(&n)
    {
        return Ok(0xffbe + n - 1);
    }
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => char_keysym(c).ok_or(format!("unsupported Linux key: {key}")),
        _ => Err(format!("unsupported Linux key: {key}")),
    }
}

/// X core pointer button numbers. Scroll is 4/5 (vertical) and 6/7 (horizontal).
pub fn x_button(b: Button) -> u8 {
    match b {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 3,
    }
}

/// Wheel lines (positive up or left, as `PlannedEvent::Scroll`) as X button
/// clicks: 4 up, 5 down, 6 left, 7 right. A click is one notch, three lines
/// (`LINES_PER_NOTCH`, the brain's 120 px `NOTCH_PX`), rounded to the nearest
/// notch, at least one for any non-zero distance and at most 100.
pub fn scroll_buttons(dx: i64, dy: i64) -> Vec<(u8, u32)> {
    use freefall_client_core::plan::LINES_PER_NOTCH;
    let notches = |lines: i64| {
        let n = lines.unsigned_abs().saturating_add(LINES_PER_NOTCH as u64 / 2) / LINES_PER_NOTCH as u64;
        n.clamp(1, 100) as u32
    };
    let mut out = Vec::new();
    if dy != 0 {
        out.push((if dy > 0 { 4 } else { 5 }, notches(dy)));
    }
    if dx != 0 {
        out.push((if dx > 0 { 6 } else { 7 }, notches(dx)));
    }
    out
}

/// linux/input-event-codes.h BTN_LEFT, BTN_RIGHT, BTN_MIDDLE (the RemoteDesktop portal).
pub fn evdev_button(b: Button) -> i32 {
    match b {
        Button::Left => 0x110,
        Button::Right => 0x111,
        Button::Middle => 0x112,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// us and ru, as the X server lists them: us plain, us Shift, ru plain, ru Shift.
    fn two_layouts() -> KeyMap {
        let ef = 0x0100_0444; // Cyrillic ef, on the A key
        KeyMap {
            min_keycode: 8,
            per_keycode: 4,
            syms: [
                [0, 0, 0, 0],                     // 8: spare
                [0x61, 0x41, ef, 0x0100_0424],    // 9: a A
                [0x31, 0x21, 0x31, 0x21],         // 10: 1 !
                [0xffe1, 0, 0, 0],                // 11: Shift
                [0, 0, 0, 0],                     // 12: spare
                [0xffe9, 0xffe7, 0xffe9, 0xffe7], // 13: Alt, Meta with Shift
            ]
            .concat(),
            group: 0,
            caps_lock: false,
        }
    }

    #[test]
    fn a_character_is_found_in_the_layout_in_use_only() {
        let mut m = two_layouts();
        let ef = char_keysym('\u{444}').unwrap();
        assert_eq!(m.find(0x61, true), Some((9, false)));
        assert_eq!(m.find(0x41, true), Some((9, true)));
        assert_eq!(
            m.find(ef, true),
            None,
            "the other layout is not active: it would type a"
        );
        m.group = 1;
        assert_eq!(m.find(ef, true), Some((9, false)));
        assert_eq!(m.find(0x61, true), None, "a would come out as ef");
        assert_eq!(m.find(0x21, true), Some((10, true)));
        assert_eq!(
            m.find(0xffe1, false),
            Some((11, false)),
            "a key of one layout works in both"
        );
        m.group = 2;
        assert_eq!(m.find(0x61, true), None, "a third layout is not in the core map");
    }

    #[test]
    fn caps_lock_swaps_shift_for_letters_of_text_only() {
        let mut m = two_layouts();
        m.caps_lock = true;
        assert_eq!(m.find(0x61, true), Some((9, true)), "a needs Shift now");
        assert_eq!(m.find(0x41, true), Some((9, false)));
        assert_eq!(m.find(0x31, true), Some((10, false)), "digits do not change");
        assert_eq!(m.find(0x61, false), Some((9, false)), "Ctrl+A stays Ctrl+A");
    }

    #[test]
    fn a_borrowed_letter_carries_both_cases() {
        let sym = |c| char_keysym(c).unwrap();
        for c in ['é', 'É'] {
            assert_eq!(key_pair(sym(c)), [sym('é'), sym('É')]);
        }
        assert_eq!(key_pair(sym('п')), [sym('п'), sym('П')]);
        for c in ['日', '👍', '1', 'ß', '€'] {
            assert_eq!(
                key_pair(sym(c)),
                [sym(c), sym(c)],
                "{c}: no other case of one character"
            );
        }
        assert_eq!(key_pair(0xff0d), [0xff0d, 0xff0d]);
        let mut m = two_layouts();
        let e = key_pair(sym('é'));
        assert_eq!(m.pair_shift(e, sym('é'), true), Some(false));
        assert_eq!(m.pair_shift(e, sym('É'), true), Some(true));
        m.caps_lock = true;
        assert_eq!(m.pair_shift(e, sym('é'), true), Some(true));
        assert_eq!(m.pair_shift(e, sym('É'), true), Some(false));
        assert_eq!(m.pair_shift(e, sym('x'), true), None);
        assert_eq!(m.pair_shift(key_pair(sym('日')), sym('日'), true), Some(false));
    }

    #[test]
    fn spare_keys_and_modifiers_in_any_column() {
        let m = two_layouts();
        assert_eq!(m.spare(), [12, 8]);
        assert!(m.carries(10, [0x31, 0x21]));
        assert!(!m.carries(10, [0x31, 0x31]) && !m.carries(12, [0x31, 0x21]) && !m.carries(200, [0x31, 0x21]));
        let mut lent = two_layouts();
        lent.blank(&[10, 200]);
        assert_eq!((lent.spare(), lent.find(0x31, true)), (vec![12, 10, 8], None));
        assert_eq!(m.codes(0xffe7), [13]);
        // Ctrl+C in a third layout needs the real Ctrl.
        let mut third = two_layouts();
        third.group = 2;
        third.syms[4..8].copy_from_slice(&[0x62, 0xffe1, 0, 0]);
        assert_eq!(
            third.modifier(0xffe1),
            Some(11),
            "Shift itself, not a key with it as second"
        );
        assert_eq!(third.modifier(0xffe9), Some(13));
        assert_eq!((third.modifier(0xffe3), third.modifier(0)), (None, None));
        assert!(m.codes(0).is_empty(), "an empty column is no key");
        assert_eq!(m.find(0, true), None);
        assert_eq!(KeyMap::default().find(0x61, true), None);
    }

    #[test]
    fn every_key_name_the_brain_accepts_is_a_key_here() {
        // The brain validates against its own table and sends the line as
        // written, so a name missing here ends the task (`press del`).
        let table = include_str!("../../../src/freefall/act/keys.py");
        let names = |from: &str| -> Vec<String> {
            let body = table.split_once(from).unwrap().1.split_once("\n}").unwrap().0;
            body.lines()
                .filter_map(|l| {
                    l.trim()
                        .strip_prefix('"')?
                        .split_once("\":")
                        .map(|(k, _)| k.replace("\\\\", "\\"))
                })
                .collect()
        };
        let mut all = names("KEY_CODES: dict[str, int] = {");
        all.extend(names("ALIASES: dict[str, str] = {"));
        assert!(all.len() > 100, "{}", all.len());
        for k in all.iter().filter(|k| *k != "fn") {
            assert!(keysym(k).is_ok(), "{k}");
        }
        assert_eq!(keysym("del"), Ok(0xffff));
        assert_eq!(keysym("delete"), Ok(0xff08));
    }

    #[test]
    fn names_chars_and_buttons() {
        assert_eq!(keysym("Return"), Ok(0xff0d));
        assert_eq!(keysym("delete"), Ok(0xff08), "macOS delete is backspace");
        assert_eq!(keysym("forwarddelete"), Ok(0xffff));
        assert_eq!(keysym("cmd"), Ok(0xffeb));
        assert_eq!(keysym("f12"), Ok(0xffc9));
        assert_eq!(keysym("a"), Ok(0x61));
        assert_eq!(keysym("/"), Ok(0x2f));
        assert!(keysym("f13").is_err());
        assert!(keysym("hyper").is_err());
        assert_eq!(char_keysym('é'), Some(0xe9));
        assert_eq!(char_keysym('€'), Some(0x0100_20ac));
        assert_eq!(char_keysym('\u{7}'), None);
        // Lines, positive up and left; a click is a notch of three lines.
        assert_eq!(scroll_buttons(0, 9), vec![(4, 3)]);
        assert_eq!(scroll_buttons(-2, -1), vec![(5, 1), (7, 1)]);
        assert_eq!(scroll_buttons(-5, 0), vec![(7, 2)]);
        assert_eq!(scroll_buttons(0, i64::MIN), vec![(5, 100)]);
        assert_eq!(x_button(Button::Right), 3);
        assert_eq!(evdev_button(Button::Left), 0x110);
        assert!(MODIFIERS.contains(&keysym("ctrl").unwrap()));
    }
}
