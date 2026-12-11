use base64::{Engine, engine::general_purpose::STANDARD};
use kvalah_core::Sha256Digest;
use kvalah_storage::Directory;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Error, ErrorKind, Result};
use std::path::{Component, Path};

const MAX_BYTES: u64 = 16 << 20;
pub(crate) fn digest(bytes: &[u8]) -> String {
    Sha256Digest::from_bytes(Sha256::digest(bytes).into()).to_string()
}
pub struct Workspace {
    root: Directory,
}

fn invalid() -> Error {
    Error::new(
        ErrorKind::PermissionDenied,
        "workspace path is not permitted",
    )
}

impl Workspace {
    pub(crate) fn from_directory(directory: Directory) -> Self {
        Self { root: directory }
    }

    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            root: Directory::open(path).map_err(Error::other)?,
        })
    }
    pub(crate) fn dir(&self, path: &Path, create: bool) -> Result<Option<Directory>> {
        let mut parent = None;
        for part in path.components() {
            let Component::Normal(name) = part else {
                return Err(invalid());
            };
            let name = name.to_str().ok_or_else(invalid)?;
            parent = Some(
                parent
                    .as_ref()
                    .unwrap_or(&self.root)
                    .child(name, create)
                    .map_err(Error::other)?,
            );
        }
        Ok(parent)
    }
    fn parent<'a>(&self, path: &'a Path, create: bool) -> Result<(Option<Directory>, &'a str)> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(invalid)?;
        Ok((self.dir(path.parent().ok_or_else(invalid)?, create)?, name))
    }
    pub fn read(&self, path: &Path) -> Result<Value> {
        let bytes = self
            .read_bytes(path, 2_000_000)?
            .ok_or_else(|| Error::new(ErrorKind::NotFound, "file not found"))?;
        Ok(json!({"base64":STANDARD.encode(&bytes),"sha256":digest(&bytes)}))
    }
    pub fn read_bytes(&self, path: &Path, max: u64) -> Result<Option<Vec<u8>>> {
        let (parent, name) = self.parent(path, false)?;
        parent
            .as_ref()
            .unwrap_or(&self.root)
            .read(name, max)
            .map_err(Error::other)
    }
    pub(crate) fn root(&self) -> &Directory {
        &self.root
    }
    pub fn create_project(&self, path: &Path) -> Result<Value> {
        let (parent, name) = self.parent(path, true)?;
        if !name.starts_with("project-")
            || path
                .parent()
                .and_then(Path::file_name)
                .is_none_or(|s| s != "projects")
        {
            return Err(invalid());
        }
        parent
            .as_ref()
            .unwrap_or(&self.root)
            .create_directory(name)
            .map_err(Error::other)?;
        Ok(Value::Null)
    }
    pub fn list(&self, path: &Path) -> Result<Value> {
        let dir = self.dir(path, false)?;
        let mut all = dir
            .as_ref()
            .unwrap_or(&self.root)
            .entries()
            .map_err(Error::other)?;
        all.sort_by(|a, b| a.0.cmp(&b.0));
        let total = all.len();
        let entries: Vec<_> = all
            .into_iter()
            .take(200)
            .map(|(name, kind)| json!({"name":name,"type":kind}))
            .collect();
        Ok(json!({"entries":entries,"total":total,"truncated":total>200}))
    }
    /// Node supplies the last user-authorized preimage. Retain byte-exact data
    /// for binary undo, BOM and line endings. Only this Desktop writer modifies
    /// its lab workspace; creation additionally checks absence at publication.
    pub fn change(&self, path: &Path, expected: Option<&str>, next: Option<&str>) -> Result<Value> {
        let bytes = next
            .map(|s| STANDARD.decode(s).map_err(Error::other))
            .transpose()?;
        self.change_bytes(path, expected, bytes.as_deref())
    }
    pub fn change_bytes(
        &self,
        path: &Path,
        expected: Option<&str>,
        bytes: Option<&[u8]>,
    ) -> Result<Value> {
        if bytes.is_some_and(|b| b.len() as u64 > MAX_BYTES) {
            return Err(Error::other("file exceeds edit limit"));
        }
        let (parent, name) = self.parent(path, expected.is_none() && bytes.is_some())?;
        let dir = parent.as_ref().unwrap_or(&self.root);
        let before = dir.read(name, MAX_BYTES).map_err(Error::other)?;
        let actual = before.as_ref().map(|b| digest(b));
        if actual.as_deref() != expected {
            return Err(Error::other("file changed since approved read"));
        }
        match (before.as_deref(), bytes) {
            (None, Some(next)) => dir.create(name, next),
            (Some(previous), Some(next)) => dir.replace_checked(name, previous, next),
            (Some(_), None) => dir.remove(name),
            (None, None) => return Err(Error::new(ErrorKind::NotFound, "file not found")),
        }
        .map_err(Error::other)?;
        Ok(Value::Null)
    }

    pub(crate) fn create_reports(
        &self,
        first: (&Path, &[u8]),
        second: (&Path, &[u8]),
    ) -> Result<()> {
        if first.0.parent() != second.0.parent()
            || first.1.len() as u64 > MAX_BYTES
            || second.1.len() as u64 > MAX_BYTES
        {
            return Err(invalid());
        }
        let (parent, first_name) = self.parent(first.0, true)?;
        let second_name = second
            .0
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(invalid)?;
        parent
            .as_ref()
            .unwrap_or(&self.root)
            .create_pair([(first_name, first.1), (second_name, second.1)])
            .map_err(Error::other)
    }
}
