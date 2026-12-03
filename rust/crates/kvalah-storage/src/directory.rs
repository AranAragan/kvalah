//! Handle-relative operations shared by the laboratory Desktop profile and CAS.
use crate::{Result, err, files, io_error};
use cap_std::fs::Dir;
use kvalah_core::ErrorCode;
use std::path::{Component, Path};

pub struct Directory(Dir);

fn member(name: &str) -> Result<&str> {
    let mut parts = Path::new(name).components();
    if !matches!(parts.next(), Some(Component::Normal(p)) if p == name)
        || parts.next().is_some()
        || name.contains(['/', '\\', ':', '\0'])
    {
        return Err(err(ErrorCode::InvalidSchema, "invalid directory member"));
    }
    Ok(name)
}

impl Directory {
    pub fn open_file(&self, name: &str) -> Result<std::fs::File> {
        files::regular(&self.0, member(name)?)
    }
    pub fn lock_file(&self, name: &str) -> Result<std::fs::File> {
        let name = member(name)?;
        match files::create_file(&self.0, name) {
            Err(error) if error.code == ErrorCode::Conflict => files::regular(&self.0, name),
            other => other,
        }
    }
    pub fn open(path: &Path) -> Result<Self> {
        files::root(path).map(Self)
    }

    pub fn child(&self, name: &str, create: bool) -> Result<Self> {
        let name = member(name)?;
        if create {
            files::ensure_dir(&self.0, name).map(Self)
        } else {
            files::subdir(&self.0, Path::new(name)).map(Self)
        }
    }
    pub fn create_directory(&self, name: &str) -> Result<()> {
        self.0.create_dir(member(name)?).map_err(io_error)
    }

    pub fn entries(&self) -> Result<Vec<(String, &'static str)>> {
        let mut names = Vec::new();
        for entry in self.0.entries().map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let ty = entry.file_type().map_err(io_error)?;
            let kind = if ty.is_symlink() {
                "link"
            } else if ty.is_dir() {
                "directory"
            } else {
                "file"
            };
            if let Some(name) = entry.file_name().to_str() {
                names.push((name.to_owned(), kind));
            }
        }
        Ok(names)
    }

    pub fn read(&self, name: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        match files::read_bounded(&self.0, member(name)?, limit) {
            Err(e) if e.code == ErrorCode::NotFound => Ok(None),
            value => value.map(Some),
        }
    }

    pub fn replace(&self, name: &str, bytes: &[u8]) -> Result<()> {
        files::replace(&self.0, member(name)?, bytes)
    }

    /// The caller has checked the current bytes. If publication must wait, a
    /// retry is allowed only while the original checked contents still match.
    pub fn replace_checked(&self, name: &str, previous: &[u8], bytes: &[u8]) -> Result<()> {
        let name = member(name)?;
        files::replace_retrying(&self.0, name, bytes, || {
            if self.read(name, previous.len() as u64)?.as_deref() != Some(previous) {
                return Err(err(
                    ErrorCode::Conflict,
                    "file changed while waiting to publish",
                ));
            }
            Ok(())
        })
    }

    pub fn create(&self, name: &str, bytes: &[u8]) -> Result<()> {
        use std::io::Write;
        let name = member(name)?;
        let staging = files::random_name("creating")?;
        let mut file = files::create_file(&self.0, &staging)?;
        let result = (|| {
            file.write_all(bytes).map_err(io_error)?;
            file.sync_all().map_err(io_error)?;
            drop(file);
            self.0
                .hard_link(&staging, &self.0, name)
                .map_err(io_error)?;
            files::sync_directory(&self.0)
        })();
        let cleanup = self.0.remove_file(&staging).map_err(io_error);
        result.and(cleanup)
    }

    pub fn create_verified(
        &self,
        name: &str,
        mut source: impl std::io::Read,
        expected: kvalah_core::Sha256Digest,
        limit: u64,
    ) -> Result<()> {
        let name = member(name)?;
        let staging = files::random_name("verified")?;
        let mut dest = files::create_file(&self.0, &staging)?;
        let copied = files::stream(&mut source, &mut dest, limit).and_then(|(sha, _)| {
            if sha != expected {
                return Err(err(
                    ErrorCode::HashMismatch,
                    "exported file differs from the verified source",
                ));
            }
            dest.sync_all().map_err(io_error)
        });
        drop(dest);
        let published = copied.and_then(|()| {
            self.0
                .hard_link(&staging, &self.0, name)
                .map_err(io_error)?;
            files::sync_directory(&self.0)
        });
        published.and(self.0.remove_file(&staging).map_err(io_error))
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        match self.0.remove_file(member(name)?) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_error(e)),
            Ok(()) => files::sync_directory(&self.0),
        }
    }

    pub fn remove_empty_directory(&self, name: &str) -> Result<()> {
        self.0.remove_dir(member(name)?).map_err(io_error)?;
        files::sync_directory(&self.0)
    }

    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.0
            .rename(member(from)?, &self.0, member(to)?)
            .map_err(io_error)?;
        files::sync_directory(&self.0)
    }
}
