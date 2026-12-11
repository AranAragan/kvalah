use std::iter::Peekable;
use std::str::Chars;

pub(super) fn decode(text: &str) -> Option<String> {
    if !text.contains('\\') {
        return Some(text.into());
    }
    let mut input = text.chars().peekable();
    let mut units = Vec::new();
    while let Some(ch) = input.next() {
        let ch = if ch == '\\' {
            match input.next()? {
                'x' => {
                    units.push(hex(&mut input, 2)? as u16);
                    continue;
                }
                'u' if input.next_if_eq(&'{').is_some() => {
                    let value = brace_hex(&mut input)?;
                    char::from_u32(value)?
                }
                'u' => {
                    units.push(hex(&mut input, 4)? as u16);
                    continue;
                }
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\u{b}',
                'b' => '\u{8}',
                'f' => '\u{c}',
                '\r' => {
                    input.next_if_eq(&'\n');
                    continue;
                }
                '\n' | '\u{2028}' | '\u{2029}' => continue,
                digit @ '0'..='7' => {
                    let mut value = digit.to_digit(8)?;
                    for _ in 0..2 {
                        if value > 31 {
                            break;
                        }
                        let Some(next) = input.next_if(|x| matches!(x, '0'..='7')) else {
                            break;
                        };
                        value = value * 8 + next.to_digit(8)?;
                    }
                    char::from_u32(value)?
                }
                other => other,
            }
        } else {
            ch
        };
        let mut parts = [0; 2];
        units.extend_from_slice(ch.encode_utf16(&mut parts));
    }
    String::from_utf16(&units).ok()
}

fn hex(input: &mut Peekable<Chars<'_>>, digits: usize) -> Option<u32> {
    let mut value = 0;
    for _ in 0..digits {
        value = value * 16 + input.next()?.to_digit(16)?;
    }
    Some(value)
}

fn brace_hex(input: &mut Peekable<Chars<'_>>) -> Option<u32> {
    let mut value = input.next()?.to_digit(16)?;
    for ch in input.by_ref() {
        if ch == '}' {
            return Some(value);
        }
        value = value.checked_mul(16)?.checked_add(ch.to_digit(16)?)?;
    }
    None
}
