//! Claude Code 2.1.358 command argument grammar, shared with composer hints.
//! The command *name* uses JavaScript whitespace. Within the argument tail,
//! only space, tab, CR, and LF separate words. Shell punctuation is data.

const BACKSLASH: u16 = b'\\' as u16;
const SINGLE: u16 = b'\'' as u16;
const DOUBLE: u16 = b'"' as u16;

pub(crate) fn is_word(unit: u16) -> bool {
    u8::try_from(unit).is_ok_and(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn closing_quote(input: &[u16], start: usize) -> Option<usize> {
    let quote = input[start];
    let mut cursor = start + 1;
    while cursor < input.len() {
        if input[cursor] == quote {
            return Some(cursor);
        }
        // Within double quotes a backslash protects the next quote, but both
        // units are retained. Single quotes treat every backslash literally.
        cursor += if quote == DOUBLE && input[cursor] == BACKSLASH {
            2
        } else {
            1
        };
    }
    None
}

/// Preserve exact UTF-16 units, including unpaired surrogates. A quoted empty
/// word counts as an argument and adjacent quoted/unquoted spans concatenate.
pub(crate) fn split(input: &[u16]) -> Vec<Vec<u16>> {
    // The hint and expansion entry points reject tails that are entirely
    // JavaScript whitespace, even when a non-ASCII space would be literal in
    // a longer argument. U+0085 is whitespace in Rust but not JavaScript.
    if input.iter().all(|&unit| {
        unit == 0xfeff
            || (unit != 0x85 && char::from_u32(u32::from(unit)).is_some_and(char::is_whitespace))
    }) {
        return Vec::new();
    }
    let mut words = Vec::new();
    let mut current = Vec::new();
    let mut started = false;
    let mut cursor = 0;
    while let Some(&unit) = input.get(cursor) {
        match unit {
            9 | 10 | 13 | 32 => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
                cursor += 1;
                continue;
            }
            SINGLE | DOUBLE => {
                if let Some(end) = closing_quote(input, cursor) {
                    current.extend_from_slice(&input[cursor + 1..end]);
                    cursor = end;
                } else if !started {
                    // A leading unfinished quote keeps its delimiter and the
                    // rest of the line. An apostrophe in "don't" stays local.
                    current.extend_from_slice(&input[cursor..]);
                    words.push(current);
                    return words;
                } else {
                    current.push(unit);
                }
            }
            BACKSLASH => match input.get(cursor + 1).copied() {
                Some(10) => {
                    cursor += 2;
                    continue;
                }
                Some(next) if !is_word(next) => {
                    current.push(next);
                    cursor += 1;
                }
                _ => current.push(unit),
            },
            _ => current.push(unit),
        }
        started = true;
        cursor += 1;
    }
    if started {
        words.push(current);
    }
    words
}
