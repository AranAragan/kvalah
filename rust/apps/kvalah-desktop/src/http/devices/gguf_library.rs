use kvalah_core::{ErrorCode, Sha256Digest};
use kvalah_inference::gguf;
use kvalah_storage::Directory;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Seek},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

const STORE: &str = "gguf-library-v1";
const MODEL: &str = "model.gguf";
const RECORD: &str = "record.json";
const MAX_BYTES: u64 = 256 << 30;
const LIMIT: usize = 512;
const BUFFER: usize = 256 << 10;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    pub(super) id: Sha256Digest,
    pub(super) name: String,
    pub(super) bytes: u64,
}

pub(super) struct Library {
    path: PathBuf,
    directory: Directory,
}

struct Cancellable<R> {
    input: R,
    stop: CancellationToken,
}

impl<R: Read> Read for Cancellable<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.stop.is_cancelled() {
            return Err(io::Error::other("GGUF operation cancelled"));
        }
        self.input.read(buffer)
    }
}

impl Library {
    pub(super) fn open(profile: &Path, data: &Directory) -> io::Result<Self> {
        Ok(Self {
            path: profile.join(STORE),
            directory: data.child(STORE, true).map_err(io::Error::other)?,
        })
    }

    fn names(&self) -> io::Result<Vec<(String, &'static str)>> {
        self.directory
            .entries_bounded(LIMIT + 32)
            .map_err(io::Error::other)
    }

    pub(super) fn entries(&self) -> io::Result<Vec<Model>> {
        let mut models = Vec::new();
        for (name, kind) in self.names()? {
            if kind == "directory"
                && let Ok(id) = name.parse()
            {
                models.push(self.find(id)?.0);
            }
        }
        models.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then(left.id.as_bytes().cmp(right.id.as_bytes()))
        });
        Ok(models)
    }

    fn find(&self, id: Sha256Digest) -> io::Result<(Model, Directory)> {
        let dir = self
            .directory
            .child(&id.to_string(), false)
            .map_err(io::Error::other)?;
        let bytes = dir
            .read(RECORD, 4096)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("GGUF ownership record missing"))?;
        let model: Model = serde_json::from_slice(&bytes)?;
        if model.id != id || !(24..=MAX_BYTES).contains(&model.bytes) {
            return Err(io::Error::other("invalid GGUF ownership record"));
        }
        Ok((model, dir))
    }

    fn discard(&self, name: &str) -> io::Result<()> {
        let dir = self
            .directory
            .child(name, false)
            .map_err(io::Error::other)?;
        if dir
            .entries_bounded(2)
            .map_err(io::Error::other)?
            .iter()
            .any(|(entry, kind)| *kind != "file" || !matches!(entry.as_str(), MODEL | RECORD))
        {
            return Err(io::Error::other(
                "unexpected file in GGUF staging directory",
            ));
        }
        dir.remove(MODEL).map_err(io::Error::other)?;
        dir.remove(RECORD).map_err(io::Error::other)?;
        drop(dir);
        self.directory
            .remove_empty_directory(name)
            .map_err(io::Error::other)
    }

    fn recover(&self) -> io::Result<()> {
        for (name, kind) in self.names()? {
            if kind == "directory"
                && name
                    .strip_prefix(".gguf-stage-")
                    .or_else(|| name.strip_prefix(".gguf-removed-"))
                    .is_some_and(|suffix| {
                        suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                    })
            {
                self.discard(&name)?;
            }
        }
        Ok(())
    }

    pub(super) fn import(
        &self,
        source: &Path,
        expected: Option<Sha256Digest>,
        stop: CancellationToken,
    ) -> io::Result<Model> {
        if !source.is_absolute()
            || !source
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("gguf"))
        {
            return Err(io::Error::other("select a GGUF file"));
        }
        let file = source
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| io::Error::other("invalid GGUF file name"))?;
        let name = source
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("GGUF")
            .chars()
            .filter(|ch| !ch.is_control())
            .take(120)
            .collect::<String>();
        let source_dir = Directory::open(
            source
                .parent()
                .ok_or_else(|| io::Error::other("GGUF source directory missing"))?,
        )
        .map_err(io::Error::other)?;
        let mut input = source_dir.open_file(file).map_err(io::Error::other)?;
        let size = gguf::inspect_open_file(&mut input)?;
        input.rewind()?;
        if size > MAX_BYTES
            || self.directory.available_space().map_err(io::Error::other)?
                < u128::from(size) + (256_u128 << 20)
        {
            return Err(io::Error::other(
                "insufficient disk space or GGUF exceeds size limit",
            ));
        }
        self.recover()?;
        let staging = format!(
            ".gguf-stage-{}",
            super::super::hex(&super::super::random::<16>()?)
        );
        self.directory
            .create_directory(&staging)
            .map_err(io::Error::other)?;
        let result = (|| {
            let staged = self
                .directory
                .child(&staging, false)
                .map_err(io::Error::other)?;
            let (id, bytes) = staged
                .stage_file(
                    MODEL,
                    Cancellable {
                        input,
                        stop: stop.clone(),
                    },
                    size,
                )
                .map_err(io::Error::other)?;
            if bytes != size || expected.is_some_and(|expected| expected != id) {
                return Err(io::Error::other("GGUF SHA-256 or size mismatch"));
            }
            if gguf::inspect_open_file(&mut staged.open_file(MODEL).map_err(io::Error::other)?)?
                != size
                || stop.is_cancelled()
            {
                return Err(io::Error::other("invalid or cancelled GGUF import"));
            }
            match self.directory.child(&id.to_string(), false) {
                Ok(_) => return self.verify(id, stop.clone()),
                Err(err) if err.code == ErrorCode::NotFound => (),
                Err(err) => return Err(io::Error::other(err)),
            }
            if self.entries()?.len() >= LIMIT {
                return Err(io::Error::other("GGUF library is full"));
            }
            let model = Model { id, name, bytes };
            let record = serde_json::to_vec(&model)?;
            staged
                .stage_file(RECORD, record.as_slice(), 4096)
                .map_err(io::Error::other)?;
            drop(staged);
            self.directory
                .publish_directory(&staging, &id.to_string())
                .map_err(io::Error::other)?;
            Ok(model)
        })();
        if self.directory.child(&staging, false).is_ok() {
            self.discard(&staging)?;
        }
        result
    }

    pub(super) fn verify(&self, id: Sha256Digest, stop: CancellationToken) -> io::Result<Model> {
        let (model, dir) = self.find(id)?;
        let mut file = dir.open_file(MODEL).map_err(io::Error::other)?;
        if gguf::inspect_open_file(&mut file)? != model.bytes {
            return Err(io::Error::other("GGUF size mismatch"));
        }
        file.rewind()?;
        let mut input = Cancellable { input: file, stop }.take(model.bytes + 1);
        let mut hash = Sha256::new();
        let mut buffer = vec![0; BUFFER];
        let mut bytes = 0_u64;
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            bytes += read as u64;
            hash.update(&buffer[..read]);
        }
        if bytes != model.bytes || Sha256Digest::from_bytes(hash.finalize().into()) != id {
            return Err(io::Error::other("GGUF SHA-256 mismatch"));
        }
        Ok(model)
    }

    pub(super) fn path(&self, id: Sha256Digest) -> io::Result<PathBuf> {
        let canonical = self.path.canonicalize()?;
        let current = Directory::open(&canonical).map_err(io::Error::other)?;
        if current.identity().map_err(io::Error::other)?
            != self.directory.identity().map_err(io::Error::other)?
        {
            return Err(io::Error::other("GGUF library moved"));
        }
        let stored = canonical.join(id.to_string()).join(MODEL);
        if stored.canonicalize()? != stored {
            return Err(io::Error::other("GGUF model link not allowed"));
        }
        Ok(stored)
    }

    pub(super) fn remove(&self, id: Sha256Digest) -> io::Result<()> {
        self.recover()?;
        let (_, directory) = self.find(id)?;
        if directory
            .entries_bounded(2)
            .map_err(io::Error::other)?
            .iter()
            .any(|(entry, kind)| *kind != "file" || !matches!(entry.as_str(), MODEL | RECORD))
        {
            return Err(io::Error::other("unmanaged model directory members"));
        }
        drop(directory);
        let tombstone = format!(
            ".gguf-removed-{}",
            super::super::hex(&super::super::random::<16>()?)
        );
        self.directory
            .publish_directory(&id.to_string(), &tombstone)
            .map_err(io::Error::other)?;
        self.discard(&tombstone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_and_removes_only_the_owned_copy() {
        let home = kvalah_platform::private_tempdir().unwrap();
        let dir = Directory::open(home.path()).unwrap();
        let library = Library::open(home.path(), &dir).unwrap();
        let input = home.path().join("model.gguf");
        let mut payload = Vec::new();
        payload.extend(b"GGUF");
        payload.extend(3_u32.to_le_bytes());
        payload.extend(1_u64.to_le_bytes());
        payload.extend(0_u64.to_le_bytes());
        payload.extend([7; 128]);
        std::fs::write(&input, &payload).unwrap();
        assert!(
            library
                .import(
                    &input,
                    Some(Sha256Digest::from_bytes([0; 32])),
                    CancellationToken::new()
                )
                .is_err()
        );
        assert!(library.entries().unwrap().is_empty());
        let model = library
            .import(&input, None, CancellationToken::new())
            .unwrap();
        assert_eq!(
            library
                .import(&input, None, CancellationToken::new())
                .unwrap()
                .id,
            model.id
        );
        assert_eq!(
            library
                .verify(model.id, CancellationToken::new())
                .unwrap()
                .bytes,
            payload.len() as u64
        );
        payload[32] ^= 1;
        std::fs::write(library.path(model.id).unwrap(), &payload).unwrap();
        assert!(library.verify(model.id, CancellationToken::new()).is_err());
        library.remove(model.id).unwrap();
        assert!(library.entries().unwrap().is_empty());
        assert!(input.is_file());
    }
}
