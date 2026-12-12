use serde::{Deserialize, Serialize};

pub const STREAM_TAIL_BYTES: usize = 4096;

/// Text held by the host and sent on the authenticated output channel.
/// Deliberately omits Debug so it cannot enter diagnostic format strings.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StreamTail {
    pub text: String,
    pub truncated: bool,
}

impl StreamTail {
    pub fn within_limit(&self) -> bool {
        self.text.len() <= STREAM_TAIL_BYTES
    }

    pub fn is_escaped(&self) -> bool {
        if !self.within_limit() {
            return false;
        }
        let mut chars = self.text.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                let Some(rest) = chars.as_str().strip_prefix("u{") else {
                    return false;
                };
                let Some((hex, after)) = rest.split_once('}') else {
                    return false;
                };
                let Some(value) = u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) else {
                    return false;
                };
                if !terminal_control(value)
                    || !value
                        .escape_unicode()
                        .skip(3)
                        .take(hex.len())
                        .eq(hex.chars())
                    || value.escape_unicode().len() != hex.len() + 4
                {
                    return false;
                }
                chars = after.chars();
            } else if terminal_control(ch) {
                return false;
            }
        }
        true
    }

    /// Keep terminal controls and invisible Unicode formatting characters
    /// out of text rendered by an operator client.
    pub fn escape_controls(&mut self) {
        use std::fmt::Write;
        let mut escaped = String::new();
        let mut size = 0;
        let mut begin = self.text.len();
        for (index, ch) in self.text.char_indices().rev() {
            size += if terminal_control(ch) {
                ch.escape_unicode().len()
            } else {
                ch.len_utf8()
            };
            if size > STREAM_TAIL_BYTES {
                self.truncated = true;
                break;
            }
            begin = index;
        }
        for ch in self.text[begin..].chars() {
            if terminal_control(ch) {
                let _ = write!(escaped, "{}", ch.escape_unicode());
            } else {
                escaped.push(ch);
            }
        }
        self.text = escaped;
    }
}

fn terminal_control(ch: char) -> bool {
    ch == '\\'
        || ch.is_control()
        || matches!(ch,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}'
            | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}' | '\u{e0100}'..='\u{e01ef}')
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MemberOutput {
    pub member: String,
    pub stdout: StreamTail,
    pub stderr: StreamTail,
}

impl MemberOutput {
    pub fn within_limit(&self) -> bool {
        self.member.len() <= 63
            && self
                .member
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_lowercase)
            && self
                .member
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            && self.stdout.within_limit()
            && self.stderr.within_limit()
    }
}
