pub use canaveral_domain::container_output::{MemberOutput, StreamTail, STREAM_TAIL_BYTES};

#[cfg(any(target_os = "linux", test))]
mod ring {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Default)]
    pub(crate) struct Ring {
        bytes: VecDeque<u8>,
        truncated: bool,
    }

    impl Ring {
        pub(crate) fn push(&mut self, bytes: &[u8]) {
            let input_drop = bytes.len().saturating_sub(STREAM_TAIL_BYTES);
            let input = &bytes[input_drop..];
            let stored_drop = (self.bytes.len() + input.len()).saturating_sub(STREAM_TAIL_BYTES);
            self.truncated |= input_drop != 0 || stored_drop != 0;
            self.bytes.drain(..stored_drop);
            self.bytes.extend(input);
        }

        #[cfg(target_os = "linux")]
        pub(crate) fn mark_truncated(&mut self) {
            self.truncated = true;
        }

        pub(crate) fn snapshot(&self) -> StreamTail {
            let bytes: Vec<_> = self.bytes.iter().copied().collect();
            let start = if self.truncated {
                bytes
                    .iter()
                    .position(|byte| byte & 0xc0 != 0x80)
                    .unwrap_or(bytes.len())
            } else {
                0
            };
            let bytes = &bytes[start..];
            let last = bytes
                .iter()
                .rposition(|byte| byte & 0xc0 != 0x80)
                .unwrap_or(bytes.len());
            let end = match std::str::from_utf8(&bytes[last..]) {
                Err(error) if error.error_len().is_none() => last,
                _ => bytes.len(),
            };
            let text = String::from_utf8_lossy(&bytes[..end]);
            let mut offset = text.len().saturating_sub(STREAM_TAIL_BYTES);
            while !text.is_char_boundary(offset) {
                offset += 1;
            }
            StreamTail {
                text: text[offset..].to_owned(),
                truncated: self.truncated || offset != 0 || end != bytes.len(),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn ring_keeps_only_the_last_bytes_across_wraps_and_large_writes() {
            let mut ring = Ring::default();
            ring.push(&vec![b'a'; STREAM_TAIL_BYTES + 42]);
            ring.push(b"tail");
            assert_eq!(ring.bytes.len(), STREAM_TAIL_BYTES);
            let tail = ring.snapshot();
            assert!(tail.truncated);
            assert_eq!(
                tail.text,
                format!("{}tail", "a".repeat(STREAM_TAIL_BYTES - 4))
            );
        }

        #[test]
        fn truncation_respects_split_utf8_and_limits_invalid_text() {
            let mut ring = Ring::default();
            ring.push("é".as_bytes());
            ring.push(&vec![b'a'; STREAM_TAIL_BYTES - 3]);
            ring.push(&[0xE2, 0x82]);
            assert_eq!(ring.snapshot().text, "a".repeat(STREAM_TAIL_BYTES - 3));
            let mut ring = Ring::default();
            ring.push(&[0xE2, 0x82]);
            assert!(ring.snapshot().text.is_empty());
            ring.push(&[0xAC]);
            assert_eq!(ring.snapshot().text, "€");
            ring.push(&vec![0xff; STREAM_TAIL_BYTES]);
            let tail = ring.snapshot();
            assert!(tail.within_limit());
            assert!(tail.truncated);
            assert!(tail.text.ends_with('�'));
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use ring::Ring;

#[cfg(test)]
#[test]
fn terminal_output_escapes_control_characters() {
    let mut tail = StreamTail {
        text: "\x1b[2J\u{009b}0m\r\n\u{202e}hello".into(),
        truncated: false,
    };
    tail.escape_controls();
    assert_eq!(tail.text, "\\u{1b}[2J\\u{9b}0m\\u{d}\\u{a}\\u{202e}hello");
}

#[cfg(test)]
#[test]
fn invisible_and_literal_escapes_are_unambiguous_and_bounded() {
    let hidden = [
        '\u{e0000}',
        '\u{e007f}',
        '\u{ad}',
        '\u{180e}',
        '\u{fff9}',
        '\u{fffb}',
        '\u{34f}',
        '\u{180f}',
        '\u{fe0f}',
        '\u{e01ef}',
    ];
    for ch in hidden {
        let mut tail = StreamTail {
            text: ch.to_string(),
            truncated: false,
        };
        assert!(!tail.is_escaped());
        tail.escape_controls();
        assert_eq!(tail.text, ch.escape_unicode().to_string());
        assert!(tail.is_escaped());
    }
    let mut tail = StreamTail {
        text: "a".repeat(STREAM_TAIL_BYTES - 2) + "\x1b\\",
        truncated: false,
    };
    assert!(tail.within_limit());
    tail.escape_controls();
    assert!(tail.truncated && tail.is_escaped());
    assert_eq!(
        tail.text,
        "a".repeat(STREAM_TAIL_BYTES - 12) + "\\u{1b}\\u{5c}"
    );
    let mut literal = StreamTail {
        text: "\\u{1b}".into(),
        truncated: false,
    };
    literal.escape_controls();
    assert_eq!(literal.text, "\\u{5c}u{1b}");
}
