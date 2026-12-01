use kvalah_core::{ErrorCode, KvalahError, Result};
use std::{collections::BTreeMap, str};

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub input_bytes: usize,
    pub output_bytes: usize,
    pub depth: usize,
    pub nodes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            input_bytes: 16 << 20,
            output_bytes: 24 << 20,
            depth: 128,
            nodes: 2 << 20,
        }
    }
}

// Strings need code units because JSON.parse accepts an escaped unpaired surrogate.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct JsString(pub(crate) Vec<u16>);

impl JsString {
    pub(crate) fn text(&self) -> Result<String> {
        String::from_utf16(&self.0).map_err(|_| invalid("expected Unicode scalar values"))
    }

    pub(crate) fn array_index(&self) -> Option<u32> {
        if self.0.is_empty()
            || self.0.len() > 10
            || self.0.len() > 1 && self.0[0] == u16::from(b'0')
        {
            return None;
        }
        let mut value = 0_u32;
        for &unit in &self.0 {
            let digit = u8::try_from(unit)
                .ok()?
                .checked_sub(b'0')
                .filter(|n| *n < 10)?;
            value = value.checked_mul(10)?.checked_add(u32::from(digit))?;
        }
        (value != u32::MAX).then_some(value)
    }
}

impl From<&str> for JsString {
    fn from(value: &str) -> Self {
        Self(value.encode_utf16().collect())
    }
}

#[derive(Debug)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    Number(f64),
    String(JsString),
    Array(Vec<Value>),
    Object(Vec<(JsString, Value)>),
}

pub fn canonical_json(input: &[u8], limits: Limits) -> Result<Vec<u8>> {
    stringify(
        &parse(input, limits)?,
        ObjectOrder::Utf16,
        limits.output_bytes,
    )
}

pub(crate) fn parse(input: &[u8], limits: Limits) -> Result<Value> {
    if input.len() > limits.input_bytes {
        return Err(too_large("JSON input exceeds its byte limit"));
    }
    let text = str::from_utf8(input).map_err(|_| invalid("JSON requires valid UTF-8"))?;
    let mut parser = Parser {
        text,
        at: 0,
        limits,
        remaining: limits.nodes,
    };
    let value = parser.value(0)?;
    parser.skip_whitespace();
    if parser.at != input.len() {
        return Err(invalid("trailing JSON data"));
    }
    Ok(value)
}

fn invalid(message: &'static str) -> KvalahError {
    KvalahError::new(ErrorCode::InvalidSchema, message)
}

fn too_large(message: &'static str) -> KvalahError {
    KvalahError::new(ErrorCode::TooLarge, message)
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
    limits: Limits,
    remaining: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, byte: u8) -> Result<()> {
        self.eat(byte)
            .then_some(())
            .ok_or_else(|| invalid("expected JSON delimiter"))
    }

    fn value(&mut self, depth: usize) -> Result<Value> {
        // Cap even caller-supplied limits to keep recursive parsing and writing bounded.
        if depth > self.limits.depth.min(256) || self.remaining == 0 {
            return Err(too_large("JSON exceeds depth or node budget"));
        }
        self.remaining -= 1;
        self.skip_whitespace();
        match self.peek() {
            Some(b'"') => self.string().map(Value::String),
            Some(b'{') => self.object(depth + 1),
            Some(b'[') => self.array(depth + 1),
            Some(b't') => self.literal("true", Value::Bool(true)),
            Some(b'f') => self.literal("false", Value::Bool(false)),
            Some(b'n') => self.literal("null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number().map(Value::Number),
            _ => Err(invalid("expected JSON value")),
        }
    }

    fn literal(&mut self, literal: &'static str, value: Value) -> Result<Value> {
        if self.text[self.at..].starts_with(literal) {
            self.at += literal.len();
            Ok(value)
        } else {
            Err(invalid("invalid JSON literal"))
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value> {
        self.expect(b'{')?;
        self.skip_whitespace();
        let mut fields = Vec::<(JsString, Value)>::new();
        let mut indexes = BTreeMap::<JsString, usize>::new();
        if self.eat(b'}') {
            return Ok(Value::Object(fields));
        }
        loop {
            self.skip_whitespace();
            let key = self.string()?;
            self.skip_whitespace();
            self.expect(b':')?;
            let value = self.value(depth)?;
            // JSON.parse retains the last value and the first insertion position.
            if let Some(&index) = indexes.get(&key) {
                fields[index].1 = value;
            } else {
                indexes.insert(key.clone(), fields.len());
                fields.push((key, value));
            }
            self.skip_whitespace();
            if self.eat(b'}') {
                return Ok(Value::Object(fields));
            }
            self.expect(b',')?;
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value> {
        self.expect(b'[')?;
        self.skip_whitespace();
        let mut items = Vec::new();
        if self.eat(b']') {
            return Ok(Value::Array(items));
        }
        loop {
            items.push(self.value(depth)?);
            self.skip_whitespace();
            if self.eat(b']') {
                return Ok(Value::Array(items));
            }
            self.expect(b',')?;
        }
    }

    fn string(&mut self) -> Result<JsString> {
        self.expect(b'"')?;
        let mut units = Vec::new();
        loop {
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(JsString(units));
                }
                Some(b'\\') => {
                    self.at += 1;
                    units.push(self.escape()?);
                }
                Some(0..=31) | None => {
                    return Err(invalid("unescaped control or unterminated string"));
                }
                Some(byte @ 32..=127) => {
                    units.push(u16::from(byte));
                    self.at += 1;
                }
                _ => {
                    let ch = self.text[self.at..]
                        .chars()
                        .next()
                        .ok_or_else(|| invalid("invalid string"))?;
                    units.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
                    self.at += ch.len_utf8();
                }
            }
        }
    }

    fn escape(&mut self) -> Result<u16> {
        let byte = self
            .peek()
            .ok_or_else(|| invalid("incomplete JSON escape"))?;
        self.at += 1;
        match byte {
            b'"' | b'/' | b'\\' => Ok(u16::from(byte)),
            b'b' => Ok(8),
            b'f' => Ok(12),
            b'n' => Ok(10),
            b'r' => Ok(13),
            b't' => Ok(9),
            b'u' => {
                let mut unit = 0;
                for _ in 0..4 {
                    let d = self
                        .peek()
                        .and_then(|c| char::from(c).to_digit(16))
                        .ok_or_else(|| invalid("invalid JSON Unicode escape"))?;
                    unit = (unit << 4) | d as u16;
                    self.at += 1;
                }
                Ok(unit)
            }
            _ => Err(invalid("invalid JSON escape")),
        }
    }

    fn digits(&mut self) -> bool {
        let start = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        self.at > start
    }

    fn number(&mut self) -> Result<f64> {
        let start = self.at;
        self.eat(b'-');
        if !self.eat(b'0') && !self.digits() {
            return Err(invalid("missing number digits"));
        }
        if self.eat(b'.') && !self.digits() {
            return Err(invalid("missing fraction digits"));
        }
        if self.eat(b'e') || self.eat(b'E') {
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            if !self.digits() {
                return Err(invalid("missing exponent digits"));
            }
        }
        self.text[start..self.at]
            .parse()
            .map_err(|_| invalid("invalid binary64 number"))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ObjectOrder {
    Utf16,
    Javascript,
}

pub(crate) fn stringify(value: &Value, order: ObjectOrder, limit: usize) -> Result<Vec<u8>> {
    let mut writer = Writer {
        data: Vec::new(),
        limit,
        order,
    };
    writer.value(value)?;
    Ok(writer.data)
}

struct Writer {
    data: Vec<u8>,
    limit: usize,
    order: ObjectOrder,
}

impl Writer {
    fn push(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.len() > self.limit.saturating_sub(self.data.len()) {
            return Err(too_large("canonical JSON exceeds its output limit"));
        }
        self.data.extend_from_slice(bytes);
        Ok(())
    }

    fn string(&mut self, string: &JsString) -> Result<()> {
        self.push(b"\"")?;
        for unit in char::decode_utf16(string.0.iter().copied()) {
            match unit {
                Ok('"') => self.push(b"\\\"")?,
                Ok('\\') => self.push(b"\\\\")?,
                Ok('\x08') => self.push(b"\\b")?,
                Ok('\t') => self.push(b"\\t")?,
                Ok('\n') => self.push(b"\\n")?,
                Ok('\x0c') => self.push(b"\\f")?,
                Ok('\r') => self.push(b"\\r")?,
                Ok(ch @ '\0'..='\x1f') => self.unicode_escape(ch as u16)?,
                Ok(ch) => self.push(ch.encode_utf8(&mut [0; 4]).as_bytes())?,
                Err(error) => self.unicode_escape(error.unpaired_surrogate())?,
            }
        }
        self.push(b"\"")
    }

    fn unicode_escape(&mut self, value: u16) -> Result<()> {
        let hex = b"0123456789abcdef";
        let mut bytes = *b"\\u0000";
        for (out, shift) in bytes[2..].iter_mut().zip([12, 8, 4, 0]) {
            *out = hex[usize::from((value >> shift) & 15)];
        }
        self.push(&bytes)
    }

    fn value(&mut self, value: &Value) -> Result<()> {
        match value {
            Value::Null => self.push(b"null"),
            Value::Bool(true) => self.push(b"true"),
            Value::Bool(false) => self.push(b"false"),
            Value::Number(n) if !n.is_finite() => self.push(b"null"),
            Value::Number(n) if *n == 0.0 => self.push(b"0"),
            Value::Number(n) => self.push(ryu_js::Buffer::new().format(*n).as_bytes()),
            Value::String(text) => self.string(text),
            Value::Array(items) => {
                self.push(b"[")?;
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        self.push(b",")?;
                    }
                    self.value(item)?;
                }
                self.push(b"]")
            }
            Value::Object(fields) => {
                let mut ordered: Vec<_> = fields.iter().collect();
                match self.order {
                    ObjectOrder::Utf16 => ordered.sort_unstable_by(|a, b| a.0.cmp(&b.0)),
                    // Stable sort keeps the insertion order of non-integer keys.
                    ObjectOrder::Javascript => {
                        ordered.sort_by_key(|field| field.0.array_index().unwrap_or(u32::MAX))
                    }
                }
                self.push(b"{")?;
                for (index, (key, item)) in ordered.into_iter().enumerate() {
                    if index != 0 {
                        self.push(b",")?;
                    }
                    self.string(key)?;
                    self.push(b":")?;
                    self.value(item)?;
                }
                self.push(b"}")
            }
        }
    }
}
