use super::Error;
use serde_json::Value;

/// Incremental byte framing. UTF-8 is decoded only after a full bounded line is present.
pub struct JsonlDecoder {
    line: Vec<u8>,
    max: usize,
}
impl JsonlDecoder {
    pub fn new(max: usize) -> Self {
        Self {
            line: Vec::new(),
            max: max.min(4 << 20),
        }
    }
    pub fn push(
        &mut self,
        input: &[u8],
        mut emit: impl FnMut(Value) -> Result<(), Error>,
    ) -> Result<(), Error> {
        for part in input.split_inclusive(|b| *b == b'\n') {
            let complete = part.last() == Some(&b'\n');
            let bytes = if complete {
                &part[..part.len() - 1]
            } else {
                part
            };
            if bytes.len() > self.max.saturating_sub(self.line.len()) {
                return Err(Error::new("TOO_LARGE"));
            }
            self.line.extend_from_slice(bytes);
            if complete {
                let text =
                    std::str::from_utf8(&self.line).map_err(|_| Error::new("SIDECAR_ENCODING"))?;
                if !text.trim().is_empty() {
                    let value = serde_json::from_str::<Value>(text)
                        .map_err(|_| Error::new("INVALID_SCHEMA"))?;
                    if !value.is_object() {
                        return Err(Error::new("INVALID_SCHEMA"));
                    }
                    emit(value)?;
                }
                self.line.clear();
            }
        }
        Ok(())
    }
    pub fn finish(&self) -> Result<(), Error> {
        if self.line.is_empty() {
            Ok(())
        } else {
            Err(Error::new("SIDECAR_TRUNCATED"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    #[test]
    fn chunks_and_limits() {
        let raw = "{\"id\":\"Привет\"}\r\n{\"id\":2}\n".as_bytes();
        for split in 0..=raw.len() {
            let mut d = JsonlDecoder::new(32);
            let mut output = Vec::new();
            for chunk in [&raw[..split], &raw[split..]] {
                d.push(chunk, |v| {
                    output.push(v);
                    Ok(())
                })
                .unwrap();
            }
            assert_eq!(output[0]["id"], "Привет");
            assert_eq!(output[1]["id"], 2);
            d.finish().unwrap();
        }
        for (input, code) in [
            (&b"Bad\n"[..], "INVALID_SCHEMA"),
            (&b"\xff\n"[..], "SIDECAR_ENCODING"),
            (&b"01234"[..], "TOO_LARGE"),
        ] {
            assert_eq!(
                JsonlDecoder::new(4)
                    .push(input, |_| Ok(()))
                    .unwrap_err()
                    .code(),
                code
            );
        }
    }
    proptest! {
        #[test]
        fn arbitrary_chunks_are_bounded(data in proptest::collection::vec(any::<u8>(),0..512),size in 1..23usize) {
            let mut decoder = JsonlDecoder::new(64);
            for chunk in data.chunks(size) {
                if decoder.push(chunk,|_|Ok(())).is_err(){ break; }
                prop_assert!(decoder.line.len()<=64);
            }
        }
    }
}
