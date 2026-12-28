//! Text to PC/AT scan codes (set 1, US layout), for typing into a guest
//! from scripts and tests.
//!
//! Special keys are written in braces: `{enter}`, `{tab}`, `{esc}`,
//! `{bs}`, `{del}`, `{up}`, `{down}`, `{left}`, `{right}`, `{home}`,
//! `{end}`, `{pgup}`, `{pgdn}`, `{f1}`..`{f12}`; `{{` types a brace.

/// (scan code, unshifted, shifted) for the printable keys.
const PRINTABLE: &[(u8, char, char)] = &[
    (0x02, '1', '!'),
    (0x03, '2', '@'),
    (0x04, '3', '#'),
    (0x05, '4', '$'),
    (0x06, '5', '%'),
    (0x07, '6', '^'),
    (0x08, '7', '&'),
    (0x09, '8', '*'),
    (0x0A, '9', '('),
    (0x0B, '0', ')'),
    (0x0C, '-', '_'),
    (0x0D, '=', '+'),
    (0x10, 'q', 'Q'),
    (0x11, 'w', 'W'),
    (0x12, 'e', 'E'),
    (0x13, 'r', 'R'),
    (0x14, 't', 'T'),
    (0x15, 'y', 'Y'),
    (0x16, 'u', 'U'),
    (0x17, 'i', 'I'),
    (0x18, 'o', 'O'),
    (0x19, 'p', 'P'),
    (0x1A, '[', '{'),
    (0x1B, ']', '}'),
    (0x1E, 'a', 'A'),
    (0x1F, 's', 'S'),
    (0x20, 'd', 'D'),
    (0x21, 'f', 'F'),
    (0x22, 'g', 'G'),
    (0x23, 'h', 'H'),
    (0x24, 'j', 'J'),
    (0x25, 'k', 'K'),
    (0x26, 'l', 'L'),
    (0x27, ';', ':'),
    (0x28, '\'', '"'),
    (0x29, '`', '~'),
    (0x2B, '\\', '|'),
    (0x2C, 'z', 'Z'),
    (0x2D, 'x', 'X'),
    (0x2E, 'c', 'C'),
    (0x2F, 'v', 'V'),
    (0x30, 'b', 'B'),
    (0x31, 'n', 'N'),
    (0x32, 'm', 'M'),
    (0x33, ',', '<'),
    (0x34, '.', '>'),
    (0x35, '/', '?'),
    (0x39, ' ', ' '),
];

/// Scan code and whether Shift is needed for a printable character.
pub fn char_scancode(c: char) -> Option<(u8, bool)> {
    PRINTABLE.iter().find_map(|&(code, lo, hi)| {
        if c == lo {
            Some((code, false))
        } else if c == hi {
            Some((code, true))
        } else {
            None
        }
    })
}

/// Scan code and extended flag of a named special key.
pub fn named_key(name: &str) -> Option<(u8, bool)> {
    let n = name.to_ascii_lowercase();
    if let Some(f) = n.strip_prefix('f').and_then(|d| d.parse::<u8>().ok()) {
        return match f {
            1..=10 => Some((0x3A + f, false)),
            11 => Some((0x57, false)),
            12 => Some((0x58, false)),
            _ => None,
        };
    }
    Some(match n.as_str() {
        "enter" | "return" => (0x1C, false),
        "tab" => (0x0F, false),
        "esc" | "escape" => (0x01, false),
        "bs" | "backspace" => (0x0E, false),
        "space" => (0x39, false),
        "up" => (0x48, true),
        "down" => (0x50, true),
        "left" => (0x4B, true),
        "right" => (0x4D, true),
        "home" => (0x47, true),
        "end" => (0x4F, true),
        "pgup" => (0x49, true),
        "pgdn" => (0x51, true),
        "ins" | "insert" => (0x52, true),
        "del" | "delete" => (0x53, true),
        _ => return None,
    })
}

/// Make and break codes of one key press.
pub fn stroke(code: u8, extended: bool, shift: bool) -> Vec<u8> {
    let mut v = Vec::new();
    if shift {
        v.push(0x2A);
    }
    if extended {
        v.push(0xE0);
    }
    v.push(code);
    if extended {
        v.push(0xE0);
    }
    v.push(code | 0x80);
    if shift {
        v.push(0xAA);
    }
    v
}

/// Converts text into key strokes (one entry per key press).
pub fn type_text(text: &str) -> Result<Vec<Vec<u8>>, String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            if chars.peek() == Some(&'{') {
                chars.next();
                let (code, shift) = char_scancode('{').unwrap();
                out.push(stroke(code, false, shift));
                continue;
            }
            let name: String = chars.by_ref().take_while(|&c| c != '}').collect();
            // {shift+NAME}: the named key with Shift held, such as {shift+f10}.
            let (key, shift) = match name.strip_prefix("shift+") {
                Some(k) => (k, true),
                None => (name.as_str(), false),
            };
            let (code, ext) = named_key(key).ok_or_else(|| format!("unknown key {{{name}}}"))?;
            if shift {
                // Shift pressed and released in strokes of their own, so the
                // guest sees it held, as a hotkey needs.
                out.push(vec![0x2A]);
                out.push(stroke(code, ext, false));
                out.push(vec![0xAA]);
            } else {
                out.push(stroke(code, ext, false));
            }
        } else if c == '\n' {
            out.push(stroke(0x1C, false, false));
        } else {
            let (code, shift) =
                char_scancode(c).ok_or_else(|| format!("cannot type {c:?} (US layout)"))?;
            out.push(stroke(code, false, shift));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_and_special_keys() {
        let k = type_text("aB {tab}{down}=").unwrap();
        assert_eq!(k[0], [0x1E, 0x9E]);
        assert_eq!(k[1], [0x2A, 0x30, 0xB0, 0xAA]);
        assert_eq!(k[2], [0x39, 0xB9]);
        assert_eq!(k[3], [0x0F, 0x8F]);
        assert_eq!(k[4], [0xE0, 0x50, 0xE0, 0xD0]);
        assert_eq!(k[5], [0x0D, 0x8D]);
        assert_eq!(named_key("F12"), Some((0x58, false)));
        assert!(type_text("{nope}").is_err());
        assert_eq!(type_text("{shift+F10}").unwrap(), vec![vec![0x2A], vec![0x44, 0xC4], vec![0xAA]]);
    }
}
