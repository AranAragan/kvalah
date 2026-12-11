use super::*;
use std::io::{BufReader, Read};

#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct LegacyOutcome {
    pub oversized: usize,
    pub invalid: usize,
    pub incomplete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<LegacyFailure>,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct LegacyFailure {
    operation: &'static str,
    record_id: Option<String>,
    error_kind: String,
    os_code: Option<i32>,
}

impl LegacyFailure {
    fn new(operation: &'static str, record_id: Option<&str>, error: &Error) -> Self {
        Self {
            operation,
            record_id: record_id.map(str::to_owned),
            error_kind: format!("{:?}", error.kind()),
            os_code: error.raw_os_error(),
        }
    }
}

impl LegacyOutcome {
    pub fn needs_recovery(&self) -> bool {
        self.oversized > 0 || self.invalid > 0 || self.incomplete || self.failure.is_some()
    }
}

#[derive(Default)]
struct Frame {
    bytes: Vec<u8>,
    oversized: bool,
    quoted: bool,
    escape: bool,
    nesting: Vec<u8>,
}

impl Frame {
    fn boundary(&self, byte: u8) -> bool {
        !self.quoted && self.nesting.is_empty() && matches!(byte, b',' | b']')
    }

    fn push(&mut self, byte: u8, limit: usize) -> bool {
        if self.bytes.len() < limit {
            self.bytes.push(byte);
        } else {
            self.oversized = true;
        }
        if self.quoted {
            if self.escape {
                self.escape = false;
            } else if byte == b'\\' {
                self.escape = true;
            } else if byte == b'"' {
                self.quoted = false;
            }
        } else {
            match byte {
                b'"' => self.quoted = true,
                b'{' | b'[' if self.nesting.len() == 128 => return false,
                b'{' => self.nesting.push(b'}'),
                b'[' => self.nesting.push(b']'),
                b'}' | b']' if self.nesting.pop() != Some(byte) => return false,
                _ => {}
            }
        }
        true
    }

    fn next(&mut self) {
        self.bytes.clear();
        self.oversized = false;
    }
}

fn scan(
    source: impl Read,
    limit: usize,
    cancel: impl Fn() -> bool,
    mut accept: impl FnMut(Value) -> std::result::Result<bool, LegacyFailure>,
) -> LegacyOutcome {
    let mut source = BufReader::with_capacity(64 << 10, source.take(MAX_CHAT_BYTES + 1));
    let mut chunk = [0; 32 << 10];
    let mut frame = Frame::default();
    let mut outcome = LegacyOutcome::default();
    let mut opened = false;
    let mut closed = false;
    let mut after_comma = false;
    'outer: loop {
        if cancel() {
            outcome.incomplete = true;
            break;
        }
        let n = match source.read(&mut chunk) {
            Ok(n) => n,
            Err(error) => {
                outcome
                    .failure
                    .get_or_insert_with(|| LegacyFailure::new("source_read", None, &error));
                break;
            }
        };
        if n == 0 {
            break;
        }
        for &byte in &chunk[..n] {
            if byte.is_ascii_whitespace()
                && (!opened || closed || (frame.bytes.is_empty() && !frame.oversized))
            {
                continue;
            }
            if !opened {
                if byte != b'[' {
                    break 'outer;
                }
                opened = true;
                continue;
            }
            if closed {
                outcome.invalid += 1;
                break 'outer;
            }
            if !frame.boundary(byte) {
                if !frame.push(byte, limit) {
                    break 'outer;
                }
                continue;
            }
            if frame.oversized {
                outcome.oversized += 1;
            } else if !frame.bytes.is_empty() {
                match serde_json::from_slice::<Value>(&frame.bytes).map(&mut accept) {
                    Ok(Ok(true)) => {}
                    Ok(Err(failure)) => {
                        outcome.failure.get_or_insert(failure);
                    }
                    Ok(Ok(false)) | Err(_) => outcome.invalid += 1,
                }
            } else if byte != b']' || after_comma {
                outcome.invalid += 1;
            }
            frame.next();
            after_comma = byte == b',';
            closed = !after_comma;
        }
    }
    outcome.incomplete |= !closed;
    outcome
}

impl ChatStore {
    pub fn migrate_legacy(&self, cancel: impl Fn() -> bool) -> Result<LegacyOutcome> {
        let outcome = self.migrate_legacy_partial(cancel);
        if let Some(failure) = &outcome.failure {
            return Err(Error::other(format!(
                "legacy migration: {} ({})",
                failure.operation, failure.error_kind
            )));
        }
        Ok(outcome)
    }

    pub fn migrate_legacy_partial(&self, cancel: impl Fn() -> bool) -> LegacyOutcome {
        let failed_open = |failure| LegacyOutcome {
            incomplete: true,
            failure: Some(failure),
            ..LegacyOutcome::default()
        };
        let file = match self.profile.open_file("chats.json") {
            Ok(file) => file,
            Err(error) if error.code == kvalah_core::ErrorCode::NotFound => {
                return LegacyOutcome::default();
            }
            Err(error) => {
                return failed_open(LegacyFailure::new(
                    "source_open",
                    None,
                    &Error::other(error),
                ));
            }
        };
        match file.metadata() {
            Ok(metadata) if metadata.len() > MAX_CHAT_BYTES => {
                return LegacyOutcome {
                    incomplete: true,
                    ..LegacyOutcome::default()
                };
            }
            Err(error) => return failed_open(LegacyFailure::new("source_metadata", None, &error)),
            Ok(_) => {}
        }
        let mut out = scan(file, READ_LIMIT as usize, cancel, |record| {
            let Some(id) = record["id"].as_str().filter(|id| valid_id(id)) else {
                return Ok(false);
            };
            if !record["messages"].is_array() {
                return Ok(false);
            }
            for archive in [false, true] {
                match self.open_record(id, archive) {
                    Ok(_) => return Ok(true),
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(LegacyFailure::new("destination_open", Some(id), &error));
                    }
                }
            }
            self.create_record(&record)
                .map(|()| true)
                .map_err(|error| LegacyFailure::new("destination_publish", Some(id), &error))
        });
        if !out.needs_recovery() {
            match self.profile.open_file("chats.json.migrated") {
                Ok(_) => {}
                Err(error) if error.code == kvalah_core::ErrorCode::NotFound => {
                    if let Err(error) = self.profile.rename("chats.json", "chats.json.migrated") {
                        out.failure = Some(LegacyFailure::new(
                            "source_finalize",
                            None,
                            &Error::other(error),
                        ));
                    }
                }
                Err(error) => {
                    out.failure = Some(LegacyFailure::new(
                        "source_finalize",
                        None,
                        &Error::other(error),
                    ))
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separated_array_frames_outlive_oversize_and_invalid_entries() {
        let data = format!(
            r#"[{{"id":"first"}},{{"p":"{}"}},{{bad:true}},{{"id":"last"}}]"#,
            "x".repeat(17 << 20)
        );
        let mut found = Vec::new();
        let result = scan(
            data.as_bytes(),
            READ_LIMIT as usize,
            || false,
            |record| {
                found.push(record["id"].as_str().unwrap().to_owned());
                Ok(true)
            },
        );
        assert_eq!(found, ["first", "last"]);
        assert_eq!(
            (result.oversized, result.invalid, result.incomplete),
            (1, 1, false)
        );
        assert!(scan(data.as_bytes(), 64, || true, |_| unreachable!()).incomplete);
    }
}
