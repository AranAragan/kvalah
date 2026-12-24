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
    /// Open a new file for an owned, live stream. An existing member is never opened.
    pub fn create_stream(&self, name: &str) -> Result<std::fs::File> {
        files::create_file(&self.0, member(name)?)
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

    pub fn try_clone(&self) -> Result<Self> {
        self.0.try_clone().map(Self).map_err(io_error)
    }

    pub fn identity(&self) -> Result<(u64, u64)> {
        use cap_fs_ext::MetadataExt;
        let metadata = self.0.dir_metadata().map_err(io_error)?;
        let identity = (metadata.dev(), metadata.ino());
        if identity.1 == 0 {
            return Err(err(
                ErrorCode::Unavailable,
                "directory identity unavailable",
            ));
        }
        Ok(identity)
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
        self.read_entries(None)
    }

    pub fn entries_bounded(&self, limit: usize) -> Result<Vec<(String, &'static str)>> {
        self.read_entries(Some(limit))
    }

    /// Bounds the retained matching names. Unrelated or temporary members do
    /// not consume the logical collection's capacity.
    pub fn file_names(
        &self,
        limit: usize,
        include: impl Fn(&str) -> bool,
    ) -> Result<(Vec<String>, bool)> {
        let mut names = Vec::new();
        for entry in self.0.entries().map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            if let Some(name) = name.to_str().filter(|name| include(name))
                && entry.file_type().map_err(io_error)?.is_file()
            {
                if names.len() == limit {
                    return Ok((names, true));
                }
                names.push(name.to_owned());
            }
        }
        Ok((names, false))
    }

    fn read_entries(&self, limit: Option<usize>) -> Result<Vec<(String, &'static str)>> {
        let mut names = Vec::new();
        for (index, entry) in self.0.entries().map_err(io_error)?.enumerate() {
            if limit.is_some_and(|limit| index >= limit) {
                return Err(err(
                    ErrorCode::TooLarge,
                    "directory exceeds the member limit",
                ));
            }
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
            } else if limit.is_some() {
                return Err(err(
                    ErrorCode::InvalidSchema,
                    "non-Unicode directory member",
                ));
            }
        }
        Ok(names)
    }

    pub fn available_space(&self) -> Result<u128> {
        let handle = self.0.try_clone().map_err(io_error)?.into_std_file();
        kvalah_platform::volume_space(&handle)
            .map(|space| space.available)
            .map_err(io_error)
    }

    pub fn publish_directory(&self, from: &str, to: &str) -> Result<()> {
        let from = member(from)?;
        let to = member(to)?;
        self.child(from, false)?;
        let handle = self.0.try_clone().map_err(io_error)?.into_std_file();
        kvalah_platform::publish_directory(&handle, from, to).map_err(io_error)?;
        files::sync_directory(&self.0)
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
        self.create_observed(name, bytes, |_| {})
    }

    pub fn create_observed(
        &self,
        name: &str,
        bytes: &[u8],
        mut observe: impl FnMut(&'static str),
    ) -> Result<()> {
        use std::io::Write;
        let name = member(name)?;
        let staging = files::random_name("creating")?;
        let mut file = files::create_file(&self.0, &staging)?;
        let result = (|| {
            observe("temporary");
            file.write_all(bytes).map_err(io_error)?;
            file.sync_all().map_err(io_error)?;
            observe("synced");
            drop(file);
            self.0
                .hard_link(&staging, &self.0, name)
                .map_err(io_error)?;
            observe("linked");
            files::sync_directory(&self.0)
        })();
        let cleanup = self.0.remove_file(&staging).map_err(io_error);
        result.and(cleanup)
    }

    /// Publish two new files in the same directory. Each link is exclusive.
    /// If one link fails after another succeeded, sync the successful link
    /// before returning the error. A successful pair uses one directory sync.
    pub fn create_pair(&self, entries: [(&str, &[u8]); 2]) -> Result<()> {
        use std::io::Write;
        let [(first, first_bytes), (second, second_bytes)] = entries;
        let [first, second] = [member(first)?, member(second)?];
        if first == second {
            return Err(err(
                ErrorCode::InvalidSchema,
                "duplicate publication member",
            ));
        }
        let mut staged = Vec::with_capacity(2);
        let created = (|| {
            for (name, bytes) in [(first, first_bytes), (second, second_bytes)] {
                let temporary = files::random_name("creating")?;
                let mut file = files::create_file(&self.0, &temporary)?;
                staged.push((name, temporary));
                file.write_all(bytes).map_err(io_error)?;
                kvalah_platform::sync_before_atomic_replace(&file).map_err(io_error)?;
            }
            let result = staged.iter().try_for_each(|(name, temporary)| {
                self.0.hard_link(temporary, &self.0, name).map_err(io_error)
            });
            result.and(files::sync_directory(&self.0))
        })();
        let mut cleanup = Ok(());
        for (_, temporary) in staged {
            cleanup = cleanup.and(self.0.remove_file(temporary).map_err(io_error));
        }
        created.and(cleanup)
    }

    /// Stream a new file into a private staging directory. The caller may
    /// publish that directory after validating the synchronized contents.
    pub fn stage_file(
        &self,
        name: &str,
        mut source: impl std::io::Read,
        limit: u64,
    ) -> Result<(kvalah_core::Sha256Digest, u64)> {
        let name = member(name)?;
        let mut dest = files::create_file(&self.0, name)?;
        let result = files::stream(&mut source, &mut dest, limit).and_then(|identity| {
            dest.sync_all().map_err(io_error)?;
            files::sync_directory(&self.0)?;
            Ok(identity)
        });
        drop(dest);
        if result.is_err() {
            self.remove(name)?;
        }
        result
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_atomic_replace_retries_only_the_staged_bytes_and_preserves_a_blocked_record() {
        use std::os::windows::fs::OpenOptionsExt;
        let temp = kvalah_platform::private_tempdir().unwrap();
        let directory = Directory::open(temp.path()).unwrap();
        std::fs::write(temp.path().join("record.json"), b"first").unwrap();
        let lock = || {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1 | 2)
                .open(temp.path().join("record.json"))
                .unwrap()
        };
        let mut held = Some(lock());
        let mut retries = 0;
        files::replace_retrying(&directory.0, "record.json", b"second", || {
            retries += 1;
            assert_eq!(
                directory.read("record.json", 32)?.as_deref(),
                Some(b"first".as_slice())
            );
            held.take();
            Ok(())
        })
        .unwrap();
        assert_eq!(retries, 1);
        assert_eq!(
            directory.read("record.json", 32).unwrap().as_deref(),
            Some(b"second".as_slice())
        );
        let _held = lock();
        assert!(directory.replace("record.json", b"third").is_err());
        assert_eq!(
            directory.read("record.json", 32).unwrap().as_deref(),
            Some(b"second".as_slice())
        );
        assert_eq!(directory.entries().unwrap().len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows_atomic_replace_with_delete_shared_keeps_both_revisions_readable() {
        use std::{io::Read, os::windows::fs::OpenOptionsExt};
        let temp = kvalah_platform::private_tempdir().unwrap();
        let directory = Directory::open(temp.path()).unwrap();
        directory.create("record.json", b"first").unwrap();
        let mut reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2 | 4)
            .open(temp.path().join("record.json"))
            .unwrap();
        directory
            .replace_checked("record.json", b"first", b"second")
            .unwrap();
        let mut original = Vec::new();
        reader.read_to_end(&mut original).unwrap();
        assert_eq!(original, b"first");
        assert_eq!(
            directory.read("record.json", 32).unwrap().unwrap(),
            b"second"
        );
        assert_eq!(directory.entries().unwrap().len(), 1);
    }

    #[test]
    fn pair_publication_preserves_an_existing_destination() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let directory = Directory::open(temp.path()).unwrap();
        directory.create("status", b"existing").unwrap();
        assert!(
            directory
                .create_pair([("plan", b"first"), ("status", b"overwrite")])
                .is_err()
        );
        assert_eq!(directory.read("plan", 64).unwrap().unwrap(), b"first");
        assert_eq!(directory.read("status", 64).unwrap().unwrap(), b"existing");
        assert_eq!(directory.entries().unwrap().len(), 2);
        directory
            .create_pair([("one", b"one"), ("two", b"two")])
            .unwrap();
        assert_eq!(
            Directory::open(temp.path())
                .unwrap()
                .read("two", 64)
                .unwrap()
                .unwrap(),
            b"two"
        );
    }
}
