use serde::Deserialize;
use std::path::{Component, Path, PathBuf};
#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Read,
    Write,
}
#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Directory,
    File,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    path: PathBuf,
    mode: Mode,
    kind: Kind,
}
fn normalized(p: &Path) -> bool {
    p.is_absolute()
        && !p
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
}
// All arguments are canonicalized by the platform adapter. Approval and re-resolution
// happen at the UI boundary. An existing grant never implies broader access.
pub fn allowed(root: &Path, target: &Path, requested: Mode, grants: &[Grant]) -> bool {
    normalized(root)
        && normalized(target)
        && (target.starts_with(root)
            || grants.iter().any(|g| {
                normalized(&g.path)
                    && (g.mode == Mode::Write || requested == Mode::Read)
                    && (target == g.path
                        || g.kind == Kind::Directory && target.starts_with(&g.path))
            }))
}
