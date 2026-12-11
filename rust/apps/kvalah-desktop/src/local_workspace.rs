use kvalah_storage::Directory;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const MARKER: &str = ".kvalah-workspace";
const FORMAT: &[u8] = b"kvalah-local-chat/1\n";

pub fn recognized(dir: &Directory) -> kvalah_core::Result<bool> {
    Ok(dir.read(MARKER, 256)?.as_deref() == Some(FORMAT))
}

pub fn open(root: &Path) -> io::Result<PathBuf> {
    if !root.is_absolute() {
        return Err(io::Error::other("an absolute local workspace is required"));
    }
    if !root.exists() {
        fs::create_dir_all(root)?;
    }
    if fs::symlink_metadata(root)?.file_type().is_symlink() {
        return Err(io::Error::other(
            "the local workspace cannot be a symbolic link",
        ));
    }
    let root = root.canonicalize()?;
    let dir = Directory::open(&root).map_err(io::Error::other)?;
    if dir.read(MARKER, 256).map_err(io::Error::other)?.is_none()
        && dir
            .entries_bounded(4)
            .map_err(io::Error::other)?
            .iter()
            .any(|(name, _)| name != ".workspace-bootstrap")
    {
        return Err(io::Error::other("choose an empty directory for local chat"));
    }
    let bootstrap = dir
        .lock_file(".workspace-bootstrap")
        .map_err(io::Error::other)?;
    bootstrap
        .try_lock()
        .map_err(|_| io::Error::other("the local workspace is opening"))?;
    match dir.read(MARKER, 256).map_err(io::Error::other)? {
        Some(value) if value == FORMAT => {}
        Some(_) => return Err(io::Error::other("incompatible local workspace")),
        None => {
            if dir
                .entries_bounded(4)
                .map_err(io::Error::other)?
                .iter()
                .any(|(name, _)| name != ".workspace-bootstrap")
            {
                return Err(io::Error::other("choose an empty directory for local chat"));
            }
            dir.create(MARKER, FORMAT).map_err(io::Error::other)?;
        }
    }
    dir.child("workspace", true).map_err(io::Error::other)?;
    let store = dir.child("rust-storage", true).map_err(io::Error::other)?;
    // The local launcher does not acquire or reuse an enrolled identity.
    // An explicitly imported M1-A history may be opened separately.
    if store.child("compute-v2", false).is_ok() || store.child("credentials", false).is_ok() {
        return Err(io::Error::other(
            "the local workspace contains a non-local profile",
        ));
    }
    Ok(root.join("rust-storage"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_does_not_claim_a_preexisting_profile() {
        let scratch = tempfile::tempdir().unwrap();
        let old = scratch.path().join("old");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("settings.json"), b"original").unwrap();
        assert!(open(&old).is_err());
        assert_eq!(fs::read(old.join("settings.json")).unwrap(), b"original");
        assert!(!old.join(MARKER).exists());
        let local = scratch.path().join("local");
        assert_eq!(open(&local).unwrap(), open(&local).unwrap());
    }
}
