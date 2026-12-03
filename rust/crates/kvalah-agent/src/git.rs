use kvalah_storage::Directory;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{Error, Result};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

const GIT_STDOUT_LIMIT: usize = 2_000_000;

// On macOS /usr/bin/git launches the selected developer tool for every invocation.
// Resolve that same selection once. Keep PATH precedence, including custom Git installs.
#[cfg(target_os = "macos")]
async fn git_program() -> &'static Path {
    use std::os::unix::fs::PermissionsExt;
    static RESOLVED: tokio::sync::OnceCell<Option<PathBuf>> = tokio::sync::OnceCell::const_new();
    let available = |path: &Path| {
        path.metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    RESOLVED
        .get_or_init(|| async {
            for entry in std::env::split_paths(&std::env::var_os("PATH")?) {
                if !entry.is_absolute() {
                    return None;
                }
                let candidate = entry.join("git");
                if !available(&candidate) {
                    continue;
                }
                if candidate != Path::new("/usr/bin/git") {
                    return None;
                }
                let result = tokio::time::timeout(
                    Duration::from_secs(2),
                    Command::new("/usr/bin/xcrun")
                        .args(["--find", "git"])
                        .kill_on_drop(true)
                        .output(),
                )
                .await
                .ok()?
                .ok()?;
                let path = PathBuf::from(std::str::from_utf8(&result.stdout).ok()?.trim());
                return (result.status.success() && path.is_absolute() && available(&path))
                    .then_some(path);
            }
            None
        })
        .await
        .as_deref()
        .filter(|path| available(path))
        .unwrap_or_else(|| Path::new("git"))
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Status,
    Diff {
        file: Option<String>,
        staged: bool,
        max_chars: usize,
    },
    Commit {
        message: String,
        files: Vec<String>,
    },
}

async fn capture(mut stream: impl AsyncRead + Unpin, max: usize) -> Result<String> {
    let mut output = Vec::new();
    let mut buf = [0; 8192];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        output.extend_from_slice(&buf[..n.min(max - output.len())]);
    }
    Ok(String::from_utf8_lossy(&output).into_owned())
}

async fn git(root: &Path, args: &[&str]) -> Result<(bool, String, String)> {
    let trace = (std::env::var("KVALAH_B09_PROFILE").as_deref() == Ok("1")).then(Instant::now);
    #[cfg(target_os = "macos")]
    let program = git_program().await;
    #[cfg(not(target_os = "macos"))]
    let program = "git";
    let mut command = Command::new(program);
    command
        .current_dir(root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.quotepath=false",
            "-c",
            "user.name=kvalah",
            "-c",
            "user.email=kvalah@localhost",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "--literal-pathspecs",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if args
        .first()
        .is_some_and(|arg| arg.starts_with("--git-dir=") || arg == &"init")
    {
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_TEMPLATE_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
    }
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::other("missing git stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::other("missing git stderr"))?;
    let (status, out, err) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::try_join!(
            child.wait(),
            capture(stdout, GIT_STDOUT_LIMIT),
            capture(stderr, 20_000)
        )
    })
    .await
    .map_err(|_| Error::other("git timeout"))??;
    if let Some(start) = trace {
        let (scope, args) = if args.first().is_some_and(|v| v.starts_with("--git-dir=")) {
            ("checkpoint", args.get(2..).unwrap_or_default())
        } else {
            ("project", args)
        };
        let op = args
            .first()
            .copied()
            .filter(|op| {
                matches!(
                    *op,
                    "rev-parse"
                        | "ls-files"
                        | "ls-tree"
                        | "status"
                        | "diff"
                        | "add"
                        | "commit"
                        | "restore"
                        | "merge-base"
                        | "init"
                )
            })
            .unwrap_or("other");
        eprintln!(
            "{}",
            json!({"event":"b09_git","scope":scope,"op":op,"elapsed_us":start.elapsed().as_micros(),"success":status.success()})
        );
    }
    Ok((status.success(), out, err))
}

fn names_valid(names: &[String]) -> bool {
    names.len() <= 256
        && names.iter().all(|name| {
            !name.is_empty()
                && name.len() <= 4096
                && !name.contains(['\0', ':'])
                && Path::new(name)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        })
}

pub(crate) struct Shadow {
    directory: PathBuf,
    project: PathBuf,
}

fn git_path(path: &Path) -> String {
    let p = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(s) = p.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{s}");
        }
        if let Some(s) = p.strip_prefix(r"\\?\") {
            return s.into();
        }
    }
    p.into_owned()
}

fn safe_shadow_config(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut section = false;
    let mut bare = false;
    for line in text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with(['#', ';']))
    {
        if line == "[core]" {
            section = true;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return false;
        };
        let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
        if !section {
            return false;
        }
        let allowed = match key.as_str() {
            "repositoryformatversion" => value == "0",
            "bare" => {
                bare = value == "true";
                bare
            }
            "filemode" | "ignorecase" | "symlinks" | "logallrefupdates" | "precomposeunicode" => {
                matches!(value, "true" | "false")
            }
            _ => false,
        };
        if !allowed {
            return false;
        }
    }
    bare
}

impl Shadow {
    pub(crate) async fn open(
        profile: &Path,
        chat_id: &str,
        project: &Path,
        allow_legacy: bool,
    ) -> Result<Self> {
        if !crate::store::valid_id(chat_id) {
            return Err(Error::other("bad chat id"));
        }
        let profile = profile.canonicalize()?;
        let project = project.canonicalize()?;
        let root = Directory::open(&profile)
            .and_then(|dir| dir.child("shadow", true))
            .map_err(Error::other)?;
        let name = format!("{chat_id}.git");
        let repo = root.child(&name, true).map_err(Error::other)?;
        let directory = profile.join("shadow").join(&name);
        let has_head = repo.read("HEAD", 4096).map_err(Error::other)?.is_some();
        if !has_head {
            if !repo.entries().map_err(Error::other)?.is_empty() {
                return Err(Error::other("incomplete private Git checkpoint directory"));
            }
            let path = git_path(&directory);
            let (ok, _, error) =
                git(&profile, &["init", "--bare", "-q", "--template=", &path]).await?;
            if !ok {
                return Err(Error::other(format!(
                    "Git checkpoint initialization failed: {}",
                    crate::context::prefix(&error, 500)
                )));
            }
            let info = repo.child("info", true).map_err(Error::other)?;
            let excluded = b".kvalah/\nnode_modules/\n.venv/\nvenv/\n__pycache__/\n";
            if info.read("exclude", 8192).map_err(Error::other)?.is_some() {
                info.replace("exclude", excluded).map_err(Error::other)?;
            } else {
                info.create("exclude", excluded).map_err(Error::other)?;
            }
        }
        if !repo
            .read("config", 16384)
            .map_err(Error::other)?
            .as_deref()
            .is_some_and(safe_shadow_config)
        {
            return Err(Error::other(
                "Private Git checkpoint configuration is unsupported",
            ));
        }
        if let Ok(info) = repo
            .child("objects", false)
            .and_then(|dir| dir.child("info", false))
            && info
                .read("alternates", 4096)
                .map_err(Error::other)?
                .is_some()
        {
            return Err(Error::other("Private Git checkpoint has external objects"));
        }
        let owner = crate::workspace::digest(git_path(&project).as_bytes());
        match repo.read("kvalah-owner", 80).map_err(Error::other)? {
            Some(previous) if previous == owner.as_bytes() => {}
            Some(_) => {
                return Err(Error::other(
                    "Checkpoint belongs to a different project path",
                ));
            }
            None if !has_head || allow_legacy => repo
                .create("kvalah-owner", owner.as_bytes())
                .map_err(Error::other)?,
            None => return Err(Error::other("Checkpoint project ownership is unverified")),
        }
        Ok(Self { directory, project })
    }

    async fn invoke(&self, args: &[&str]) -> Result<String> {
        let directory = format!("--git-dir={}", git_path(&self.directory));
        let project = format!("--work-tree={}", git_path(&self.project));
        let mut command = vec![directory.as_str(), project.as_str()];
        command.extend_from_slice(args);
        let (ok, stdout, stderr) = git(&self.project, &command).await?;
        if !ok {
            return Err(Error::other(format!(
                "Git checkpoint operation failed: {}",
                crate::context::prefix(&stderr, 800)
            )));
        }
        if stdout.len() >= 2_000_000 {
            return Err(Error::other("Git checkpoint exceeds output limit"));
        }
        Ok(stdout)
    }

    async fn verified_tree(&self, commit: &str) -> Result<()> {
        let listing = self.invoke(&["ls-tree", "-rz", commit]).await?;
        let mut checked = 0;
        for item in listing.split_terminator('\0') {
            let Some((meta, name)) = item.split_once('\t') else {
                return Err(Error::other("Invalid Git checkpoint tree"));
            };
            let mode = meta.split_whitespace().next().unwrap_or("");
            if !matches!(mode, "100644" | "100755") || !names_valid(&[name.to_owned()]) {
                return Err(Error::other(
                    "Private checkpoint contains an unsupported file entry",
                ));
            }
            checked += 1;
            if checked > 5000 {
                return Err(Error::other(
                    "Private checkpoint exceeds 5000 tracked files",
                ));
            }
        }
        Ok(())
    }

    async fn verify_staged_checkpoint(&self) -> Result<()> {
        let listing = self.invoke(&["ls-files", "--stage", "-z"]).await?;
        if listing.len() >= GIT_STDOUT_LIMIT || (!listing.is_empty() && !listing.ends_with('\0')) {
            return Err(Error::other("Incomplete Git checkpoint index"));
        }
        for (index, item) in listing.split_terminator('\0').enumerate() {
            let (metadata, name) = item
                .split_once('\t')
                .ok_or_else(|| Error::other("Invalid Git checkpoint index"))?;
            let mut fields = metadata.split_whitespace();
            if index >= 5000
                || !matches!(fields.next(), Some("100644" | "100755"))
                || !fields.next().is_some_and(valid_commit)
                || fields.next() != Some("0")
                || fields.next().is_some()
                || !names_valid(&[name.to_owned()])
            {
                return Err(Error::other(
                    "Private checkpoint contains an unsupported index entry",
                ));
            }
        }
        Ok(())
    }

    fn loose_head(&self) -> Option<String> {
        let repo = Directory::open(&self.directory).ok()?;
        let data = repo.read("HEAD", 4096).ok()??;
        let head = std::str::from_utf8(&data).ok()?.trim();
        if valid_commit(head) {
            return Some(head.to_owned());
        }
        let name = head.strip_prefix("ref: refs/heads/")?;
        if !names_valid(&[name.to_owned()]) {
            return None;
        }
        let mut directory = repo.child("refs", false).ok()?.child("heads", false).ok()?;
        let mut names = name.split('/').peekable();
        let leaf = loop {
            let part = names.next()?;
            if names.peek().is_none() {
                break part;
            }
            directory = directory.child(part, false).ok()?;
        };
        let commit = String::from_utf8(directory.read(leaf, 128).ok()??).ok()?;
        valid_commit(commit.trim()).then(|| commit.trim().to_owned())
    }

    pub(crate) async fn snapshot(&self, label: &str) -> Result<String> {
        self.invoke(&["add", "-A", "--", "."]).await?;
        self.verify_staged_checkpoint().await?;
        self.invoke(&["commit", "-q", "--allow-empty", "--no-verify", "-m", label])
            .await?;
        // Read the checked loose ref after Git updates it. Repositories with
        // another ref layout still resolve HEAD through Git.
        if let Some(head) = self.loose_head() {
            return Ok(head);
        }
        let head = self.invoke(&["rev-parse", "HEAD"]).await?.trim().to_owned();
        if !valid_commit(&head) {
            return Err(Error::other("Invalid Git checkpoint id"));
        }
        Ok(head)
    }

    pub(crate) async fn restore(&self, commit: &str) -> Result<Value> {
        if !valid_commit(commit) {
            return Err(Error::other("Invalid Git checkpoint id"));
        }
        self.invoke(&["merge-base", "--is-ancestor", commit, "HEAD"])
            .await?;
        self.verified_tree(commit).await?;
        let before = self
            .snapshot(&format!(
                "before rewind to {}",
                &commit[..commit.len().min(10)]
            ))
            .await?;
        let status = self
            .invoke(&[
                "diff",
                "--name-status",
                "--no-renames",
                "-z",
                commit,
                &before,
                "--",
                ".",
            ])
            .await?;
        let mut fields = status.split_terminator('\0');
        let mut files = vec![];
        while let Some(mode) = fields.next() {
            let name = fields
                .next()
                .ok_or_else(|| Error::other("Invalid checkpoint file list"))?;
            if !names_valid(&[name.into()]) {
                return Err(Error::other("Invalid checkpoint file path"));
            }
            if files.len() < 300 {
                files.push(format!("{mode}\t{name}"));
            }
        }
        self.invoke(&[
            "restore",
            &format!("--source={commit}"),
            "--staged",
            "--worktree",
            "--",
            ".",
        ])
        .await?;
        Ok(json!({"restored":commit,"safety":before,"files":files}))
    }
}

fn valid_commit(id: &str) -> bool {
    (7..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

async fn repository_paths(cwd: &Path) -> Result<Option<(PathBuf, PathBuf)>> {
    let (ok, output, _) = git(
        cwd,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ],
    )
    .await?;
    if ok {
        let mut lines = output.lines();
        if let (Some(root), Some(common), None) = (lines.next(), lines.next(), lines.next()) {
            let root = PathBuf::from(root);
            let common = PathBuf::from(common);
            if root.is_absolute() && common.is_absolute() {
                return Ok(Some((root, common)));
            }
        }
    }
    // Preserve the existing interpretation of nonstandard path output and old Git versions.
    let (ok, root, _) = git(cwd, &["rev-parse", "--show-toplevel"]).await?;
    if !ok {
        return Ok(None);
    }
    let (ok, common, _) = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await?;
    if !ok {
        return Err(Error::other("git metadata outside workspace"));
    }
    Ok(Some((
        PathBuf::from(root.trim()),
        PathBuf::from(common.trim()),
    )))
}

pub async fn execute(workspace: &Path, subdir: &Path, op: Operation) -> Result<Value> {
    let cap = workspace.canonicalize()?;
    if !subdir
        .components()
        .all(|p| matches!(p, Component::Normal(_)))
    {
        return Err(Error::other("outside workspace"));
    }
    let cwd = cap.join(subdir).canonicalize()?;
    if !cwd.starts_with(&cap) {
        return Err(Error::other("outside workspace"));
    }
    let Some((root, common)) = repository_paths(&cwd).await? else {
        return Ok(json!({"repository":false}));
    };
    if !root.canonicalize()?.starts_with(&cap) {
        return Err(Error::other("repository outside workspace"));
    }
    // Reject a worktree whose administrative files belong to an unrelated repository.
    if !common.canonicalize()?.starts_with(&cap) {
        return Err(Error::other("git metadata outside workspace"));
    }
    match op {
        Operation::Status => {
            let (ok, out, _) = git(
                &cwd,
                &["status", "--short", "--branch", "--untracked-files=normal"],
            )
            .await?;
            if !ok {
                return Err(Error::other("git status failed"));
            }
            let mut lines = out.lines();
            let branch = lines.next().unwrap_or("").trim_start_matches("## ");
            let changes: Vec<_> = lines.take(301).collect();
            Ok(
                json!({"repository":true,"root":root,"branch":branch,"changes":&changes[..changes.len().min(300)],"truncated":changes.len()>300}),
            )
        }
        Operation::Diff {
            file,
            staged,
            max_chars,
        } => {
            let files: Vec<_> = file.into_iter().collect();
            if !names_valid(&files) {
                return Err(Error::other("invalid git path"));
            }
            let mut args = vec!["diff", "--no-color", "--no-ext-diff", "--no-textconv"];
            if staged {
                args.push("--cached")
            }
            args.push("--");
            args.extend(files.iter().map(String::as_str));
            let mut stat_args = args.clone();
            stat_args.insert(1, "--stat");
            let ((ok, out, _), (stat_ok, stat, _), (ls_ok, ls, _)) = tokio::try_join!(
                git(&cwd, &args),
                git(&cwd, &stat_args),
                git(&cwd, &["ls-files", "--others", "--exclude-standard"]),
            )?;
            if !(ok && stat_ok && ls_ok) {
                return Err(Error::other("git diff failed"));
            }
            let count = max_chars.min(30000);
            Ok(
                json!({"repository":true,"staged":staged,"diff":out.chars().take(count).collect::<String>(),"stat":stat.trim().chars().take(4000).collect::<String>(),
                "truncated":out.chars().count()>count,"untracked":ls.lines().take(100).collect::<Vec<_>>() }),
            )
        }
        Operation::Commit { message, files } => {
            if !names_valid(&files) || message.trim().is_empty() || message.len() > 8192 {
                return Err(Error::other("invalid commit"));
            }
            let mut add = vec!["add", "--"];
            if files.is_empty() {
                add.push(".")
            } else {
                add.extend(files.iter().map(String::as_str))
            }
            if !git(&cwd, &add).await?.0 {
                return Err(Error::other("git add failed"));
            }
            let (ok, out, _) = git(&cwd, &["commit", "-m", &message]).await?;
            if !ok {
                return Err(Error::other("git commit failed"));
            }
            let (ok, head, _) = git(&cwd, &["rev-parse", "--short", "HEAD"]).await?;
            if !ok {
                return Err(Error::other("cannot read new commit"));
            }
            Ok(
                json!({"committed":true,"commit":head.trim(),"output":out.chars().take(2000).collect::<String>()}),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checkpoint_ref_and_verified_tree_match_the_staged_files() {
        let local = tempfile::tempdir().unwrap();
        let project = local.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("example.txt"), "first snapshot").unwrap();
        let shadow = Shadow::open(local.path(), "fixture-chat", &project, false)
            .await
            .unwrap();
        let first = shadow.snapshot("checkpoint fixture").await.unwrap();
        assert_eq!(
            shadow.invoke(&["rev-parse", "HEAD"]).await.unwrap().trim(),
            first
        );
        assert_eq!(
            shadow.invoke(&["show", "HEAD:example.txt"]).await.unwrap(),
            "first snapshot"
        );
        shadow.verified_tree(&first).await.unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("example.txt", project.join("link")).unwrap();
            assert!(shadow.snapshot("invalid index mode").await.is_err());
            assert_eq!(
                shadow.invoke(&["rev-parse", "HEAD"]).await.unwrap().trim(),
                first
            );
        }
    }
}
