use crate::{Observer, Phase, Result, err, files, io_error, noop};
use kvalah_core::{ErrorCode, Sha256Digest};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    fs::File,
    path::{Path, PathBuf},
};

const MARKER: &str = "kvalah-lab-storage.json";
const LOCK: &str = "storage-writer.lock";

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Node,
    Rust,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Selector {
    pub format: String,
    pub profile_id: String,
    pub backend: Backend,
    pub generation: u64,
    pub watermark: Option<Sha256Digest>,
}

#[derive(Debug, Clone)]
pub struct Profile {
    path: PathBuf,
    id: String,
}

impl Profile {
    /// Initialize a dedicated, previously nonexistent laboratory directory.
    pub fn create(path: &Path, backend: Backend) -> Result<Self> {
        create_private_directory(path)?;
        Self::initialize_new_dir(path, backend, None)
    }

    pub(crate) fn initialize_new_dir(
        path: &Path,
        backend: Backend,
        watermark: Option<Sha256Digest>,
    ) -> Result<Self> {
        let path = path.canonicalize().map_err(io_error)?;
        let dir = files::root(&path)?;
        let id = files::random_name("lab")?;
        let marker = Selector {
            format: "kvalah-lab-storage/1".into(),
            profile_id: id.clone(),
            backend,
            generation: 1,
            watermark,
        };
        // The lock's identity is stable even across a killed writer. It is
        // neither removed to handle stale owners nor replaced by handoff.
        files::create_file(&dir, LOCK)?
            .sync_all()
            .map_err(io_error)?;
        write_marker(&dir, &marker)?;
        Ok(Self { path, id })
    }

    pub fn open(path: &Path) -> Result<Self> {
        let dir = files::root(path)?;
        let marker = read_marker(&dir)?;
        let path = path.canonicalize().map_err(io_error)?;
        Ok(Self {
            path,
            id: marker.profile_id,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn selector(&self) -> Result<Selector> {
        let marker = read_marker(&files::root(&self.path)?)?;
        if marker.profile_id != self.id {
            return Err(err(ErrorCode::Stale, "profile identity changed"));
        }
        Ok(marker)
    }

    pub fn writer(&self, backend: Backend) -> Result<WriterLease> {
        let root = files::root(&self.path)?;
        let identity = files::regular(&root, LOCK)?;
        let mut options = cap_std::fs::OpenOptions::new();
        use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
        options.read(true).write(true).follow(FollowSymlinks::No);
        let lock = root.open_with(LOCK, &options).map_err(io_error)?.into_std();
        if identity.metadata().map_err(io_error)?.len() != 0
            || lock.metadata().map_err(io_error)?.len() != 0
        {
            return Err(err(
                ErrorCode::HashMismatch,
                "writer lock is not an empty regular file",
            ));
        }
        lock.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => err(
                ErrorCode::Conflict,
                "an authoritative writer holds the profile lock",
            ),
            std::fs::TryLockError::Error(e) => io_error(e),
        })?;
        let selected = read_marker(&root)?;
        if selected.profile_id != self.id || selected.backend != backend {
            return Err(err(ErrorCode::Stale, "this backend is not selected"));
        }
        Ok(WriterLease {
            profile: self.clone(),
            root,
            lock: Some(lock),
            selected,
        })
    }
}

fn read_marker(root: &cap_std::fs::Dir) -> Result<Selector> {
    let bytes = files::read_bounded(root, MARKER, 4096)?;
    let selected: Selector = serde_json::from_slice(&bytes)
        .map_err(|_| err(ErrorCode::InvalidSchema, "invalid laboratory selector"))?;
    if selected.format != "kvalah-lab-storage/1"
        || !selected
            .profile_id
            .strip_prefix("lab-")
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        || selected.generation == 0
    {
        return Err(err(
            ErrorCode::InvalidSchema,
            "unrecognized laboratory selector",
        ));
    }
    Ok(selected)
}

fn write_marker(root: &cap_std::fs::Dir, marker: &Selector) -> Result<()> {
    let bytes = serde_json::to_vec(marker)
        .map_err(|_| err(ErrorCode::InvalidSchema, "cannot encode selector"))?;
    files::replace(root, MARKER, &bytes)
}

pub struct WriterLease {
    profile: Profile,
    root: cap_std::fs::Dir,
    lock: Option<File>,
    selected: Selector,
}

impl WriterLease {
    pub fn verify(&self) -> Result<()> {
        if self.lock.is_none() {
            return Err(err(ErrorCode::Stale, "writer lease was released"));
        }
        let current = self.profile.selector()?;
        if current != self.selected {
            return Err(err(ErrorCode::Stale, "writer generation changed"));
        }
        Ok(())
    }

    pub fn selector(&self) -> &Selector {
        &self.selected
    }
    pub fn path(&self) -> &Path {
        self.profile.path()
    }
    pub(crate) fn root(&self) -> &cap_std::fs::Dir {
        &self.root
    }
    pub(crate) fn release(&mut self) {
        self.lock.take();
    }

    pub(crate) fn handoff(
        &self,
        backend: Backend,
        watermark: Sha256Digest,
        observe: &Observer,
    ) -> Result<Selector> {
        self.verify()?;
        let mut next = self.selected.clone();
        next.generation = next
            .generation
            .checked_add(1)
            .ok_or_else(|| err(ErrorCode::TooLarge, "writer generation exhausted"))?;
        next.backend = backend;
        next.watermark = Some(watermark);
        observe(Phase::BeforeWriterMarker)?;
        write_marker(&self.root, &next)?;
        observe(Phase::AfterWriterMarker)?;
        Ok(next)
    }

    /// Commit Node→Rust selection after a supervised Node process has
    /// quiesced, closed every connection and surrendered its writer lease.
    pub fn handoff_closed_node(self, expected: Sha256Digest) -> Result<Selector> {
        if self.selected.backend != Backend::Node {
            return Err(err(
                ErrorCode::InvalidTransition,
                "expected a closed Node writer",
            ));
        }
        crate::actor::handoff_closed_node(&self, expected, &noop)
    }

    pub fn closed_node_watermark(&self) -> Result<Sha256Digest> {
        if self.selected.backend != Backend::Node {
            return Err(err(
                ErrorCode::InvalidTransition,
                "expected a closed Node writer",
            ));
        }
        crate::actor::closed_node_watermark(self)
    }
}

pub(crate) fn create_private_directory(path: &Path) -> Result<()> {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let mut builder = builder;
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(io_error)
}
