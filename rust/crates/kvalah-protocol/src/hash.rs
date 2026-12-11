use crate::canonical::{Limits, canonical_json};
use kvalah_core::{ErrorCode, KvalahError, Result, Sha256Digest};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read, path::Path};

pub fn sha256(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest::from_bytes(Sha256::digest(bytes).into())
}

pub fn sha256_reader(mut reader: impl Read) -> std::io::Result<Sha256Digest> {
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let amount = match reader.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if amount == 0 {
            return Ok(Sha256Digest::from_bytes(hash.finalize().into()));
        }
        hash.update(&buffer[..amount]);
    }
}

pub fn sha256_file(file: impl AsRef<Path>) -> std::io::Result<Sha256Digest> {
    sha256_reader(File::open(file)?)
}

pub fn hash_json(input: &[u8], limits: Limits) -> Result<Sha256Digest> {
    Ok(sha256(&canonical_json(input, limits)?))
}

pub(crate) fn io_failure(error: std::io::Error) -> KvalahError {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => ErrorCode::NotFound,
        std::io::ErrorKind::UnexpectedEof => ErrorCode::InvalidTensor,
        _ => ErrorCode::Unavailable,
    };
    KvalahError::new(code, error.to_string())
}
