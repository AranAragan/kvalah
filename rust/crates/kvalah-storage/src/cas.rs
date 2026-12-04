use crate::{Observer, Phase, Result, err, files, io_error, noop};
use cap_std::fs::Dir;
use kvalah_core::{ErrorCode, Sha256Digest};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

const MAX_OBJECT: u64 = 32 * 1024 * 1024 * 1024;
const MAX_INVENTORY: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub sha256: Sha256Digest,
    pub bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct Reachability {
    pub present: Vec<Sha256Digest>,
    pub missing: Vec<Sha256Digest>,
    pub orphans: Vec<Sha256Digest>,
    pub staging_files: usize,
}

pub struct Cas {
    root: Dir,
    staging: Dir,
    flat: bool,
}

/// Read-only capability for the application serving scoped artifacts.
pub struct ReadCas(pub(crate) Cas);

impl ReadCas {
    pub fn open_verified(&self, artifact: Artifact) -> Result<File> {
        self.0.open_verified(artifact)
    }

    pub fn download(&self, artifact: Artifact, sink: impl Write) -> Result<()> {
        self.0.download(artifact, sink)
    }

    pub fn open_digest(&self, hash: Sha256Digest, limit: u64) -> Result<File> {
        let mut file = self.0.object(hash)?;
        let bytes = file.metadata().map_err(io_error)?.len();
        if bytes > limit {
            return Err(err(ErrorCode::TooLarge, "artifact exceeds its scope"));
        }
        verify(
            &mut file,
            Artifact {
                sha256: hash,
                bytes,
            },
        )?;
        Ok(file)
    }

    pub fn read_part(&self, layout: &crate::StreamLayout, index: usize) -> Result<Vec<u8>> {
        layout.read_part(&mut self.0.object(layout.sha256)?, index)
    }
}

impl Cas {
    pub fn open(path: &Path) -> Result<Self> {
        Self::from_dir(files::root(path)?)
    }

    pub(crate) fn from_dir(root: Dir) -> Result<Self> {
        let staging = files::ensure_dir(&root, "tmp")?;
        Ok(Self {
            root,
            staging,
            flat: false,
        })
    }

    pub(crate) fn from_flat_dir(root: Dir) -> Result<Self> {
        let mut cas = Self::from_dir(root)?;
        cas.flat = true;
        Ok(cas)
    }

    fn object(&self, digest: Sha256Digest) -> Result<File> {
        let name = digest.to_string();
        if self.flat {
            return files::regular(&self.root, &name);
        }
        let prefix = files::subdir(&self.root, Path::new(&name[..2]))?;
        files::regular(&prefix, &name)
    }

    /// Verify before yielding a handle to the same opened file. A replaced
    /// directory entry cannot substitute a different handle after validation.
    pub fn open_verified(&self, artifact: Artifact) -> Result<File> {
        let mut file = self.object(artifact.sha256)?;
        verify(&mut file, artifact)?;
        Ok(file)
    }

    pub fn download(&self, artifact: Artifact, mut sink: impl Write) -> Result<()> {
        let mut file = self.open_verified(artifact)?;
        let (digest, bytes) = files::stream(&mut file, &mut sink, artifact.bytes)?;
        if digest != artifact.sha256 || bytes != artifact.bytes {
            return Err(err(ErrorCode::HashMismatch, "content changed during read"));
        }
        Ok(())
    }

    pub fn publish(&self, artifact: Artifact, mut content: impl Read) -> Result<bool> {
        self.publish_observed(artifact, &mut content, &noop)
    }

    pub(crate) fn publish_observed(
        &self,
        artifact: Artifact,
        mut content: impl Read,
        observe: &Observer,
    ) -> Result<bool> {
        if artifact.bytes > MAX_OBJECT {
            return Err(err(
                ErrorCode::TooLarge,
                "CAS object exceeds the file limit",
            ));
        }
        let temporary = files::random_name("part")?;
        let mut file = files::create_file(&self.staging, &temporary)?;
        let result = (|| {
            let (actual, size) = files::stream(&mut content, &mut file, artifact.bytes)?;
            if actual != artifact.sha256 || size != artifact.bytes {
                return Err(err(
                    ErrorCode::HashMismatch,
                    "staged CAS hash or length differs",
                ));
            }
            verify(&mut file, artifact)?;
            observe(Phase::BeforeFileSync)?;
            file.sync_all().map_err(io_error)?;
            observe(Phase::AfterFileSync)?;
            let name = artifact.sha256.to_string();
            let bucket = if self.flat {
                self.root.try_clone().map_err(io_error)?
            } else {
                files::ensure_dir(&self.root, &name[..2])?
            };
            observe(Phase::BeforePublication)?;
            let published = match self.staging.hard_link(&temporary, &bucket, &name) {
                Ok(()) => true,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    verify(&mut files::regular(&bucket, &name)?, artifact)?;
                    false
                }
                Err(e) => return Err(io_error(e)),
            };
            files::sync_directory(&bucket)?;
            observe(Phase::AfterPublication)?;
            Ok(published)
        })();
        drop(file);
        self.staging.remove_file(&temporary).map_err(io_error)?;
        result
    }

    pub(crate) fn reserve_flat(&self, artifact: Artifact, quota: u64) -> Result<()> {
        let limit = || {
            err(
                ErrorCode::DiskSpace,
                "Fusion checkpoint storage quota is exhausted",
            )
        };
        match self.open_verified(artifact) {
            Ok(_) => return Ok(()),
            Err(e) if e.code == ErrorCode::NotFound => (),
            Err(e) => return Err(e),
        }
        let mut total = artifact.bytes;
        for (i, entry) in self.root.entries().map_err(io_error)?.enumerate() {
            let entry = entry.map_err(io_error)?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| err(ErrorCode::InvalidSchema, "invalid checkpoint path"))?;
            if name == "tmp" {
                continue;
            }
            let _: Sha256Digest = name.parse()?;
            let size = files::regular(&self.root, &name)?
                .metadata()
                .map_err(io_error)?
                .len();
            total = total.checked_add(size).ok_or_else(limit)?;
            if total > quota || i >= MAX_INVENTORY {
                return Err(limit());
            }
        }
        if total > quota {
            return Err(limit());
        }
        Ok(())
    }

    pub fn inspect(&self, references: &HashSet<Sha256Digest>) -> Result<Reachability> {
        let mut present = HashSet::new();
        for entry in self.root.entries().map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| err(ErrorCode::InvalidSchema, "invalid CAS directory name"))?;
            if name == "tmp" {
                continue;
            }
            if name.len() != 2 || !name.bytes().all(lower_hex) {
                return Err(err(ErrorCode::InvalidSchema, "unknown CAS bucket"));
            }
            let bucket = files::subdir(&self.root, Path::new(&name))?;
            for leaf in bucket.entries().map_err(io_error)? {
                if present.len() >= MAX_INVENTORY {
                    return Err(err(ErrorCode::TooLarge, "CAS inventory limit reached"));
                }
                let leaf = leaf
                    .map_err(io_error)?
                    .file_name()
                    .into_string()
                    .map_err(|_| err(ErrorCode::InvalidSchema, "invalid CAS object name"))?;
                let digest = leaf.parse()?;
                if !leaf.starts_with(&name) {
                    return Err(err(
                        ErrorCode::HashMismatch,
                        "CAS object is in the wrong bucket",
                    ));
                }
                files::regular(&bucket, &leaf)?;
                present.insert(digest);
            }
        }
        let mut staging_files = 0usize;
        for entry in self
            .staging
            .entries()
            .map_err(io_error)?
            .take(MAX_INVENTORY + 1)
        {
            entry.map_err(io_error)?;
            staging_files += 1;
        }
        if staging_files > MAX_INVENTORY {
            return Err(err(ErrorCode::TooLarge, "staging directory limit reached"));
        }
        let ordered = |items: Vec<Sha256Digest>| {
            let mut items = items;
            items.sort_by_key(|d| *d.as_bytes());
            items
        };
        Ok(Reachability {
            present: ordered(present.intersection(references).copied().collect()),
            missing: ordered(references.difference(&present).copied().collect()),
            orphans: ordered(present.difference(references).copied().collect()),
            staging_files,
        })
    }
}

fn lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

pub(crate) fn verify(file: &mut File, artifact: Artifact) -> Result<()> {
    verify_profiled(file, artifact, None)
}

pub(crate) fn verify_profiled(
    file: &mut File,
    artifact: Artifact,
    timings: Option<&mut crate::stream_store::StreamTimings>,
) -> Result<()> {
    if artifact.bytes > MAX_OBJECT || file.metadata().map_err(io_error)?.len() != artifact.bytes {
        return Err(err(ErrorCode::HashMismatch, "content length differs"));
    }
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let (digest, bytes) = files::stream_profiled(file, &mut io::sink(), artifact.bytes, timings)?;
    if digest != artifact.sha256 || bytes != artifact.bytes {
        return Err(err(ErrorCode::HashMismatch, "content digest differs"));
    }
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    Ok(())
}
