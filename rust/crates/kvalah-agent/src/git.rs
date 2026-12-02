use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{Error, Result};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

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
    let mut command = Command::new("git");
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
            capture(stdout, 2_000_000),
            capture(stderr, 20_000)
        )
    })
    .await
    .map_err(|_| Error::other("git timeout"))??;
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
    let (ok, root, _) = git(&cwd, &["rev-parse", "--show-toplevel"]).await?;
    if !ok {
        return Ok(json!({"repository":false}));
    }
    let root = PathBuf::from(root.trim());
    if !root.canonicalize()?.starts_with(&cap) {
        return Err(Error::other("repository outside workspace"));
    }
    // Reject a worktree whose administrative files belong to an unrelated repository.
    let (ok, common, _) = git(
        &cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await?;
    if !ok || !Path::new(common.trim()).canonicalize()?.starts_with(&cap) {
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
            let (ok, out, _) = git(&cwd, &args).await?;
            args.insert(1, "--stat");
            let (stat_ok, stat, _) = git(&cwd, &args).await?;
            let (ls_ok, ls, _) = git(&cwd, &["ls-files", "--others", "--exclude-standard"]).await?;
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
