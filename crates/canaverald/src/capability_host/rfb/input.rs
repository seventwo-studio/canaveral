use super::protocol::Size;
use canaveral_capability::{Keys, Pointer, Text};
use canaveral_domain::ErrorCode;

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

pub(super) fn text(text: Text) -> Result<Events, ErrorCode> {
    if text.text.len() > MAX_TEXT {
        return Err(ErrorCode::CapabilityLimitExceeded);
    }
    if !text.text.bytes().all(|byte| matches!(byte, b' '..=b'~')) {
        return Err(ErrorCode::InvalidRequest);
    }
    let mut bytes = Vec::with_capacity(text.text.len() * 16);
    for byte in text.text.bytes() {
        key_event(&mut bytes, u32::from(byte), true);
        key_event(&mut bytes, u32::from(byte), false);
    }
    Ok(Events {
        bytes,
        count: 2 * text.text.len() as u32,
    })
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
    use std::collections::BTreeSet;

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
            text(Text { text: "é".into() }),
            Err(ErrorCode::InvalidRequest)
        ));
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
