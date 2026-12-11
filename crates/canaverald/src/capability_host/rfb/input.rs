use super::protocol::Size;
use canaveral_capability::{Keys, Pointer, Text};
use canaveral_domain::ErrorCode;
use std::collections::BTreeSet;

pub(super) const MAX_KEYS: usize = 32;
pub(super) const MAX_TEXT: usize = 64;
pub(super) const MAX_INPUT_EVENTS_PER_SECOND: u32 = 128;

const KEY_CODES: &[(&str, u32)] = &[
    ("Backspace", 0xff08),
    ("Tab", 0xff09),
    ("Enter", 0xff0d),
    ("Escape", 0xff1b),
    ("Delete", 0xffff),
    ("Insert", 0xff63),
    ("Home", 0xff50),
    ("End", 0xff57),
    ("PageUp", 0xff55),
    ("PageDown", 0xff56),
    ("ArrowLeft", 0xff51),
    ("ArrowUp", 0xff52),
    ("ArrowRight", 0xff53),
    ("ArrowDown", 0xff54),
    ("ShiftLeft", 0xffe1),
    ("ShiftRight", 0xffe2),
    ("ControlLeft", 0xffe3),
    ("ControlRight", 0xffe4),
    ("AltLeft", 0xffe9),
    ("AltRight", 0xffea),
    ("MetaLeft", 0xffeb),
    ("MetaRight", 0xffec),
    ("CapsLock", 0xffe5),
    ("Space", b' ' as u32),
    ("Backquote", b'`' as u32),
    ("Minus", b'-' as u32),
    ("Equal", b'=' as u32),
    ("BracketLeft", b'[' as u32),
    ("BracketRight", b']' as u32),
    ("Backslash", b'\\' as u32),
    ("Semicolon", b';' as u32),
    ("Quote", b'\'' as u32),
    ("Comma", b',' as u32),
    ("Period", b'.' as u32),
    ("Slash", b'/' as u32),
    ("F1", 0xffbe),
    ("F2", 0xffbf),
    ("F3", 0xffc0),
    ("F4", 0xffc1),
    ("F5", 0xffc2),
    ("F6", 0xffc3),
    ("F7", 0xffc4),
    ("F8", 0xffc5),
    ("F9", 0xffc6),
    ("F10", 0xffc7),
    ("F11", 0xffc8),
    ("F12", 0xffc9),
];

fn keysym(code: &str) -> Option<u32> {
    match code.as_bytes() {
        [b'K', b'e', b'y', letter @ b'A'..=b'Z'] => Some((*letter).to_ascii_lowercase().into()),
        [b'D', b'i', b'g', b'i', b't', digit @ b'0'..=b'9'] => Some((*digit).into()),
        _ => KEY_CODES
            .iter()
            .find_map(|&(key, symbol)| (key == code).then_some(symbol)),
    }
}

pub(super) struct Events {
    pub bytes: Vec<u8>,
    pub count: u32,
}

fn key_event(bytes: &mut Vec<u8>, symbol: u32, pressed: bool) {
    bytes.extend([4, u8::from(pressed), 0, 0]);
    bytes.extend(symbol.to_be_bytes());
}

pub(super) fn keys(keys: Keys) -> Result<Events, ErrorCode> {
    if keys.codes.len() > MAX_KEYS {
        return Err(ErrorCode::CapabilityLimitExceeded);
    }
    let mut bytes = Vec::with_capacity(keys.codes.len() * 8);
    for code in &keys.codes {
        key_event(
            &mut bytes,
            keysym(code).ok_or(ErrorCode::InvalidRequest)?,
            keys.pressed,
        );
    }
    Ok(Events {
        bytes,
        count: keys.codes.len() as u32,
    })
}

const SHIFT: [u32; 2] = [0xffe1, 0xffe2];
const OTHER_MODIFIERS: [u32; 6] = [0xffe3, 0xffe4, 0xffe9, 0xffea, 0xffeb, 0xffec];
const UPPER: &[u8] = b"~!@#$%^&*()_+{}|:\"<>?";
const BASE: &[u8] = b"\x601234567890-=[]\\;',./";

pub(super) enum Input {
    Pointer(Pointer),
    Keys(Keys),
    Text(Text),
}

#[derive(Default)]
pub(super) struct Held {
    keys: BTreeSet<u32>,
    pointer: Option<(u8, [u8; 4])>,
}

impl Held {
    pub fn packet(&mut self, packet: &[u8]) {
        match packet {
            [4, pressed, _, _, a, b, c, d] => {
                let key = u32::from_be_bytes([*a, *b, *c, *d]);
                if *pressed == 0 {
                    self.keys.remove(&key);
                } else {
                    self.keys.insert(key);
                }
            }
            [5, mask, x1, x2, y1, y2] => {
                self.pointer = Some((*mask, [*x1, *x2, *y1, *y2]));
            }
            _ => {}
        }
    }

    pub fn release(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for &key in &self.keys {
            key_event(&mut bytes, key, false);
        }
        if let Some((buttons, coords)) = self.pointer {
            if buttons != 0 {
                bytes.extend([5, 0]);
                bytes.extend(coords);
            }
        }
        bytes
    }

    pub fn encode(&self, input: Input, size: Size) -> Result<Events, ErrorCode> {
        match input {
            Input::Pointer(args) => pointer(args, size),
            Input::Keys(args) => keys(args),
            Input::Text(args) => self.text(args),
        }
    }

    fn text(&self, text: Text) -> Result<Events, ErrorCode> {
        if text.text.len() > MAX_TEXT {
            return Err(ErrorCode::CapabilityLimitExceeded);
        }
        if !text.text.bytes().all(|byte| matches!(byte, b' '..=b'~')) {
            return Err(ErrorCode::InvalidRequest);
        }
        let mut bytes = Vec::new();
        if text.text.is_empty() {
            return Ok(Events { bytes, count: 0 });
        }
        let mut shifts = SHIFT.map(|key| self.keys.contains(&key));
        let original = shifts;
        let other = OTHER_MODIFIERS
            .iter()
            .copied()
            .filter(|key| self.keys.contains(key));
        for key in other.clone() {
            key_event(&mut bytes, key, false);
        }
        for byte in text.text.bytes() {
            let (symbol, shifted) = text_key(byte);
            if shifted && !shifts.iter().any(|held| *held) {
                key_event(&mut bytes, SHIFT[0], true);
                shifts[0] = true;
            } else if !shifted {
                for (held, key) in shifts.iter_mut().zip(SHIFT) {
                    if *held {
                        key_event(&mut bytes, key, false);
                        *held = false;
                    }
                }
            }
            let key = u32::from(symbol);
            let physical = u32::from(symbol.to_ascii_lowercase());
            let held = self.keys.contains(&physical);
            if held {
                key_event(&mut bytes, physical, false);
            }
            key_event(&mut bytes, key, true);
            key_event(&mut bytes, key, false);
            if held {
                key_event(&mut bytes, physical, true);
            }
        }
        for ((current, before), key) in shifts.into_iter().zip(original).zip(SHIFT) {
            if current != before {
                key_event(&mut bytes, key, before);
            }
        }
        for key in other {
            key_event(&mut bytes, key, true);
        }
        Ok(Events {
            count: (bytes.len() / 8) as u32,
            bytes,
        })
    }
}

fn text_key(byte: u8) -> (u8, bool) {
    if byte.is_ascii_uppercase() {
        // QEMU synchronizes Caps Lock from the letter keysym and the held Shift state.
        (byte, true)
    } else if let Some(index) = UPPER.iter().position(|&shifted| shifted == byte) {
        (BASE[index], true)
    } else {
        (byte, false)
    }
}

pub(super) fn pointer(pointer: Pointer, size: Size) -> Result<Events, ErrorCode> {
    let x = u16::try_from(pointer.x).map_err(|_| ErrorCode::InvalidRequest)?;
    let y = u16::try_from(pointer.y).map_err(|_| ErrorCode::InvalidRequest)?;
    if x >= size.width || y >= size.height || pointer.buttons > 0x7f {
        return Err(ErrorCode::InvalidRequest);
    }
    let [x1, x2] = x.to_be_bytes();
    let [y1, y2] = y.to_be_bytes();
    let buttons = pointer.buttons as u8;
    let held = buttons & 0x07;
    let mut bytes = Vec::with_capacity(54);
    bytes.extend([5, held, x1, x2, y1, y2]);
    for wheel in [8, 16, 32, 64] {
        if buttons & wheel != 0 {
            bytes.extend([5, held | wheel, x1, x2, y1, y2, 5, held, x1, x2, y1, y2]);
        }
    }
    Ok(Events {
        count: (bytes.len() / 6) as u32,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_table_round_trips_press_and_release_and_refuses_unmapped_keys() {
        let mut symbols = BTreeSet::new();
        for &(code, expected) in KEY_CODES {
            assert!(symbols.insert(expected));
            for pressed in [false, true] {
                let bytes = keys(Keys {
                    codes: vec![code.into()],
                    pressed,
                })
                .unwrap()
                .bytes;
                assert_eq!(&bytes[..4], &[4, u8::from(pressed), 0, 0]);
                assert_eq!(&bytes[4..], &expected.to_be_bytes());
            }
        }
        for key in b'A'..=b'Z' {
            let code = format!("Key{}", char::from(key));
            assert_eq!(keysym(&code), Some(u32::from(key.to_ascii_lowercase())));
        }
        for digit in b'0'..=b'9' {
            let code = format!("Digit{}", char::from(digit));
            assert_eq!(keysym(&code), Some(u32::from(digit)));
        }
        assert!(matches!(
            keys(Keys {
                codes: vec!["Unidentified".into()],
                pressed: true
            }),
            Err(ErrorCode::InvalidRequest)
        ));
        assert!(matches!(
            Held::default().text(Text { text: "é".into() }),
            Err(ErrorCode::InvalidRequest)
        ));
    }

    #[test]
    fn text_types_shifted_ascii_and_restores_held_modifiers() {
        assert_eq!(UPPER.len(), BASE.len());
        let mut held = Held::default();
        let mut before = Vec::new();
        key_event(&mut before, SHIFT[1], true);
        key_event(&mut before, OTHER_MODIFIERS[0], true);
        for packet in before.as_chunks::<8>().0 {
            held.packet(packet);
        }
        let events = held.text(Text { text: "A!b".into() }).unwrap();
        let mut typed = Vec::new();
        let mut caps_lock = false;
        for packet in events.bytes.as_chunks::<8>().0 {
            let key = u32::from_be_bytes(packet[4..8].try_into().unwrap());
            if (32..=126).contains(&key) && packet[1] != 0 {
                let shift = SHIFT.iter().any(|key| held.keys.contains(key));
                assert!(!held.keys.contains(&OTHER_MODIFIERS[0]));
                let byte = key as u8;
                if byte.is_ascii_alphabetic() && (shift ^ caps_lock) != byte.is_ascii_uppercase() {
                    caps_lock = !caps_lock;
                }
                typed.push(if shift && byte == b'1' {
                    b'!'
                } else if shift ^ caps_lock {
                    byte.to_ascii_uppercase()
                } else {
                    byte.to_ascii_lowercase()
                });
            }
            held.packet(packet);
        }
        assert_eq!(typed, b"A!b");
        assert!(!caps_lock);
        assert_eq!(
            held.keys,
            [SHIFT[1], OTHER_MODIFIERS[0]].into_iter().collect()
        );
    }

    #[test]
    fn scroll_emits_bounded_wheel_pulses_and_preserves_held_buttons() {
        let size = Size::new(4, 4).unwrap();
        let event = pointer(
            Pointer {
                x: 2,
                y: 1,
                buttons: 17,
            },
            size,
        )
        .unwrap();
        assert_eq!(event.count, 3);
        assert_eq!(
            event.bytes,
            [5, 1, 0, 2, 0, 1, 5, 17, 0, 2, 0, 1, 5, 1, 0, 2, 0, 1]
        );
        assert!(pointer(
            Pointer {
                x: 4,
                y: 0,
                buttons: 0
            },
            size
        )
        .is_err());
    }
}
