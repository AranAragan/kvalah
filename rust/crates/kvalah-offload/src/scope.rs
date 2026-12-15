use crate::filter::{SKIP_DIRS, SecretFilter};
use crate::{Control, Error, MAX_ENTRIES, MAX_FILES, MAX_SCAN_BYTES, Result};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

const MAX_PATH_BYTES: usize = 4_096;
const MAX_DEPTH: usize = 48;
const BLOCK: usize = 64 * 1024;

pub(crate) struct Scope {
    directory: Dir,
    device: u64,
    inode: u64,
}

pub(crate) struct Walk {
    pub(crate) paths: Vec<String>,
    pub(crate) truncated: bool,
    entries: usize,
}

#[derive(Default)]
pub(crate) struct Budget {
    read: u64,
}

impl Budget {
    pub(crate) fn fits(&self, worst_case: u64) -> bool {
        self.read <= MAX_SCAN_BYTES.saturating_sub(worst_case) && worst_case <= MAX_SCAN_BYTES
    }
    pub(crate) fn merge(&mut self, other: Self) {
        self.read += other.read;
    }
}

pub(crate) struct Text {
    pub(crate) text: String,
    pub(crate) bytes: u64,
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

impl Scope {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let open = || -> Result<Self> {
            // Resolve the parent of an explicit grant (for example /var on
            // macOS). Open the granted directory itself without following a
            // link, even if its entry changes while the parent is being opened.
            let declared = path.components().collect::<PathBuf>();
            let member = declared.file_name();
            let parent = if member.is_some() {
                declared
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or(Path::new("."))
            } else {
                declared.as_path()
            };
            let canonical = std::fs::canonicalize(parent).map_err(read_error)?;
            let mut components = canonical.components().peekable();
            let mut volume = PathBuf::new();
            while matches!(
                components.peek(),
                Some(Component::Prefix(_) | Component::RootDir)
            ) {
                if let Some(component) = components.next() {
                    volume.push(component.as_os_str());
                }
            }
            if volume.as_os_str().is_empty() {
                return Err(Error::InvalidWorkspace);
            }
            let mut directory =
                Dir::open_ambient_dir(volume, cap_std::ambient_authority()).map_err(read_error)?;
            for component in components {
                let Component::Normal(name) = component else {
                    return Err(Error::InvalidWorkspace);
                };
                directory = checked_directory(&directory, Path::new(name), None)?;
            }
            if let Some(name) = member {
                directory = checked_directory(&directory, Path::new(name), None)?;
            }
            let opened = directory.dir_metadata().map_err(read_error)?;
            if linked(&opened) || opened.ino() == 0 {
                return Err(Error::InvalidWorkspace);
            }
            Ok(Self {
                directory,
                device: opened.dev(),
                inode: opened.ino(),
            })
        };
        open().map_err(|_| Error::InvalidWorkspace)
    }

    pub(crate) fn binding(&self) -> String {
        use sha2::{Digest, Sha256};

        let mut hash = Sha256::new();
        hash.update(b"kvalah-local-offload-workspace/v1");
        hash.update(self.device.to_le_bytes());
        hash.update(self.inode.to_le_bytes());
        crate::operations::hex_digest(&hash.finalize())
    }

    pub(crate) fn normalize(&self, input: &str, filter: &SecretFilter) -> Result<String> {
        if input.len() > MAX_PATH_BYTES
            || input.starts_with(['/', '\\'])
            || input.chars().any(char::is_control)
        {
            return Err(Error::InvalidPath);
        }
        let components = input.split(|c| c == '/' || (cfg!(windows) && c == '\\'));
        let mut path = String::new();
        for (depth, component) in components
            .filter(|c| !c.is_empty() && *c != ".")
            .enumerate()
        {
            if !valid_member(component) || depth == MAX_DEPTH {
                return Err(Error::InvalidPath);
            }
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(component);
        }
        if path.is_empty() {
            return Err(Error::InvalidPath);
        }
        if filter.denied_path(&path) {
            return Err(Error::DeniedPath);
        }
        Ok(path)
    }

    pub(crate) fn walk(
        &self,
        filter: &SecretFilter,
        control: &Control,
        matches: impl Fn(&str, &str) -> bool,
    ) -> Result<Walk> {
        let mut walk = Walk {
            paths: Vec::new(),
            truncated: false,
            entries: 0,
        };
        self.visit(&self.directory, "", filter, control, &matches, &mut walk)?;
        // JavaScript sorts strings by UTF-16 code units.
        walk.paths
            .sort_unstable_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        Ok(walk)
    }

    fn visit(
        &self,
        directory: &Dir,
        parent: &str,
        filter: &SecretFilter,
        control: &Control,
        matches: &impl Fn(&str, &str) -> bool,
        walk: &mut Walk,
    ) -> Result<()> {
        let stream = match directory.entries() {
            Ok(stream) => stream,
            Err(e) if parent.is_empty() => return Err(read_error(e)),
            Err(_) => {
                walk.truncated = true;
                return Ok(());
            }
        };
        for entry in stream {
            control.check()?;
            if walk.paths.len() == MAX_FILES || walk.entries >= MAX_ENTRIES {
                walk.truncated = true;
                break;
            }
            walk.entries += 1;
            let Ok(entry) = entry else {
                walk.truncated = true;
                continue;
            };
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| valid_member(name)) else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                walk.truncated = true;
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let path = if parent.is_empty() {
                name.to_owned()
            } else {
                format!("{parent}/{name}")
            };
            if path.len() > MAX_PATH_BYTES {
                walk.truncated = true;
                continue;
            }
            if filter.denied_path(&path) {
                continue;
            }
            if kind.is_dir() {
                if SKIP_DIRS.contains(&name.to_ascii_lowercase().as_str()) {
                    continue;
                }
                if path.split('/').count() >= MAX_DEPTH {
                    walk.truncated = true;
                    continue;
                }
                match checked_directory(directory, Path::new(name), Some(self.device)) {
                    Ok(child) => self.visit(&child, &path, filter, control, matches, walk)?,
                    Err(Error::Link | Error::NotFound) => (),
                    Err(_) => walk.truncated = true,
                }
            } else if kind.is_file() && matches(&path, name) {
                walk.paths.push(path);
            }
        }
        Ok(())
    }

    /// Relative names originate exclusively from normalize() or the walker.
    pub(crate) fn read_text(
        &self,
        relative: &str,
        max_bytes: u64,
        filter: &SecretFilter,
        control: &Control,
        budget: &mut Budget,
    ) -> Result<Text> {
        control.check()?;
        let identity = control.measure(|s| &s.paths);
        let mut components = relative.split('/').peekable();
        let mut directory = self.directory.try_clone().map_err(read_error)?;
        let name = loop {
            let name = components.next().ok_or(Error::InvalidPath)?;
            if components.peek().is_none() {
                break name;
            }
            control.check()?;
            directory = checked_directory(&directory, Path::new(name), Some(self.device))?;
        };
        let before = directory.symlink_metadata(name).map_err(read_error)?;
        validate_file(&before, self.device)?;

        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            // Do not block opening a FIFO substituted for the regular entry.
            options.custom_flags(libc::O_NONBLOCK);
        }
        let mut file = directory.open_with(name, &options).map_err(read_error)?;
        let checked = file.metadata().map_err(read_error)?;
        validate_file(&checked, self.device)?;
        if !same_entry(&before, &checked) {
            return Err(Error::Changed);
        }

        let bytes = checked.len();
        if bytes > max_bytes {
            return Err(Error::TooLarge);
        }
        if budget.read + bytes > MAX_SCAN_BYTES {
            return Err(Error::Budget);
        }
        drop(identity);
        let reading = control.measure(|s| &s.read);
        let mut data = Vec::new();
        data.try_reserve_exact(bytes as usize)
            .map_err(|_| Error::Budget)?;
        let mut block = [0; BLOCK];
        while (data.len() as u64) < bytes {
            control.check()?;
            let wanted = BLOCK.min(bytes as usize - data.len());
            let n = match file.read(&mut block[..wanted]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => other.map_err(read_error)?,
            };
            budget.read += n as u64;
            if n == 0 {
                return Err(Error::Changed);
            }
            data.extend_from_slice(&block[..n]);
        }
        drop(reading);
        let recheck = control.measure(|s| &s.paths);
        let after = file.metadata().map_err(read_error)?;
        validate_file(&after, self.device)?;
        if after.len() != bytes || checked.modified().ok() != after.modified().ok() {
            return Err(Error::Changed);
        }
        drop(recheck);
        if data.contains(&0) {
            return Err(Error::Binary);
        }
        let text = String::from_utf8(data).map_err(|_| Error::Binary)?;
        control.check()?;
        let _filter = control.measure(|s| &s.filter);
        if filter.contains_secret(&text) {
            return Err(Error::Sensitive);
        }
        control.check()?;
        Ok(Text {
            text,
            bytes,
            device: checked.dev(),
            inode: checked.ino(),
        })
    }
}

fn valid_member(name: &str) -> bool {
    if name.is_empty()
        || matches!(name, "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return false;
    }
    if cfg!(windows) {
        let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
        let numbered = stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"));
        if name.contains([':', '~', '*', '?', '"', '<', '>', '|'])
            || name.ends_with(['.', ' '])
            || matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || numbered.is_some_and(|tail| {
                matches!(
                    tail,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        {
            return false;
        }
    }
    true
}

fn read_error(error: io::Error) -> Error {
    match error.kind() {
        io::ErrorKind::NotFound => Error::NotFound,
        io::ErrorKind::PermissionDenied => Error::DeniedPath,
        _ => Error::ReadFailed,
    }
}

fn linked(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        meta.is_symlink() || meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

fn same_entry(before: &Metadata, after: &Metadata) -> bool {
    before.ino() != 0 && before.ino() == after.ino() && before.dev() == after.dev()
}

fn checked_directory(parent: &Dir, name: &Path, device: Option<u64>) -> Result<Dir> {
    let before = parent.symlink_metadata(name).map_err(read_error)?;
    if linked(&before) || device.is_some_and(|d| d != before.dev()) {
        return Err(Error::Link);
    }
    if !before.is_dir() {
        return Err(Error::NotRegular);
    }
    let dir = parent.open_dir_nofollow(name).map_err(read_error)?;
    let opened = dir.dir_metadata().map_err(read_error)?;
    if linked(&opened) || !opened.is_dir() || !same_entry(&before, &opened) {
        return Err(Error::Link);
    }
    Ok(dir)
}

fn validate_file(meta: &Metadata, device: u64) -> Result<()> {
    if linked(meta) || meta.dev() != device || meta.nlink() != 1 {
        return Err(Error::Link);
    }
    if !meta.is_file() {
        return Err(Error::NotRegular);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn trailing_separator_does_not_follow_a_root_symlink() {
        let fixture = tempfile::tempdir().unwrap();
        let real = fixture.path().join("real");
        let alias = fixture.path().join("alias");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let with_slash = PathBuf::from(format!("{}/", alias.display()));
        assert!(matches!(
            Scope::open(&with_slash),
            Err(Error::InvalidWorkspace)
        ));
    }

    #[test]
    fn authorized_workspace_can_have_a_symlinked_parent() {
        let fixture = tempfile::tempdir().unwrap();
        let parent = fixture.path().join("parent");
        let workspace = parent.join("workspace");
        let alias = fixture.path().join("alias");
        std::fs::create_dir_all(&workspace).unwrap();
        std::os::unix::fs::symlink(&parent, &alias).unwrap();
        assert!(Scope::open(&alias.join("workspace")).is_ok());
    }
}
