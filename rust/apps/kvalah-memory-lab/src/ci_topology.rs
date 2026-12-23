//! Shared identities and queue checks for the existing 19 Hosted jobs.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};

const CANDIDATE: &str = "${{ github.event.pull_request.head.sha || github.sha }}";
const MATRIX_OS: &str = "${{ matrix.os }}";
const CI: &str = ".github/workflows/ci.yml";
const NATIVE: &str = ".github/workflows/rust01.yml";
const OFFLOAD: &str = ".github/workflows/offload-native.yml";
const WORKSPACE: &str = ".github/workflows/workspace-cutover.yml";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum QueuePolicy {
    Legacy,
    TwoQueues,
    QueuedRustParity,
}

#[derive(Clone, Copy)]
pub struct MacJob {
    pub workflow: &'static str,
    pub job: &'static str,
    pub name: &'static str,
    pub runner: &'static str,
    pub queue: &'static str,
}

const NATIVE_QUEUE: &str = "kvalah-hosted-mac-native-v1";
const INTEGRATION_QUEUE: &str = "kvalah-hosted-mac-integration-v1";

pub const MAC_JOBS: [MacJob; 6] = [
    MacJob {
        workflow: NATIVE,
        job: "native",
        name: "Native aarch64-apple-darwin",
        runner: "macos-26",
        queue: NATIVE_QUEUE,
    },
    MacJob {
        workflow: WORKSPACE,
        job: "verify",
        name: "verify (macos-26)",
        runner: "macos-26",
        queue: NATIVE_QUEUE,
    },
    MacJob {
        workflow: OFFLOAD,
        job: "offload",
        name: "offload (macos-26)",
        runner: "macos-26",
        queue: NATIVE_QUEUE,
    },
    MacJob {
        workflow: CI,
        job: "mlx-parity",
        name: "FP32 PyTorch and MLX parity (macOS ARM64 CPU)",
        runner: "macos-latest",
        queue: INTEGRATION_QUEUE,
    },
    MacJob {
        workflow: NATIVE,
        job: "macos-cpu-rpc",
        name: "Darwin ARM64 RPC with CPU-only llama.cpp",
        runner: "macos-26",
        queue: INTEGRATION_QUEUE,
    },
    MacJob {
        workflow: CI,
        job: "mac-update",
        name: "macOS ARM64 packaging and self-update smoke",
        runner: "macos-15",
        queue: INTEGRATION_QUEUE,
    },
];

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn require(ok: bool, reason: &'static str) -> io::Result<()> {
    if ok { Ok(()) } else { Err(invalid(reason)) }
}

fn key(line: &str, indent: usize) -> Option<(&str, &str)> {
    if line.bytes().take_while(|byte| *byte == b' ').count() != indent {
        return None;
    }
    let (key, value) = line.get(indent..)?.split_once(':')?;
    (!key.is_empty()
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)))
    .then_some((key, value.trim()))
}

fn section<'a>(lines: &'a [&'a str], indent: usize, label: &str) -> io::Result<&'a [&'a str]> {
    let mut fields = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| key(line, indent).is_some_and(|(k, _)| k == label));
    let Some((start, _)) = fields.next() else {
        return Err(invalid(format!("missing {label} section")));
    };
    require(fields.next().is_none(), "duplicate workflow section")?;
    let body = &lines[start + 1..];
    let end = body
        .iter()
        .position(|line| key(line, indent).is_some())
        .unwrap_or(body.len());
    Ok(&body[..end])
}

fn scalar<'a>(lines: &'a [&'a str], indent: usize, label: &str) -> io::Result<Option<&'a str>> {
    let mut matches = lines
        .iter()
        .filter_map(|line| key(line, indent))
        .filter_map(|(field, raw)| (field == label).then_some(raw));
    let value = matches.next();
    require(matches.next().is_none(), "duplicate workflow scalar")?;
    Ok(value)
}

fn matrix<'a>(lines: &'a [&'a str], label: &str) -> io::Result<Vec<&'a str>> {
    let strategy = section(lines, 4, "strategy")?;
    require(
        scalar(strategy, 6, "fail-fast")? == Some("false"),
        "matrix stops on an unrelated job failure",
    )?;
    let values = section(strategy, 6, "matrix")?;
    let list = scalar(values, 8, label)?
        .and_then(|raw| raw.strip_prefix('[')?.strip_suffix(']'))
        .ok_or_else(|| invalid("workflow matrix list differs"))?;
    Ok(list.split(',').map(str::trim).collect())
}

fn names<'a>(job: &str, lines: &'a [&'a str]) -> io::Result<Vec<(String, &'a str)>> {
    let runner = scalar(lines, 4, "runs-on")?.ok_or_else(|| invalid("job runner missing"))?;
    let name = scalar(lines, 4, "name")?.unwrap_or(job);
    if name.contains("matrix.node") {
        require(runner == "ubuntu-latest", "Node matrix runner differs")?;
        return Ok(matrix(lines, "node")?
            .into_iter()
            .map(|node| (name.replace("${{ matrix.node }}", node), runner))
            .collect());
    }
    if name.contains("matrix.target") {
        let strategy = section(lines, 4, "strategy")?;
        require(
            runner == MATRIX_OS && scalar(strategy, 6, "fail-fast")? == Some("false"),
            "native matrix runner or failure policy differs",
        )?;
        let includes = section(section(strategy, 6, "matrix")?, 8, "include")?;
        return includes
            .windows(2)
            .filter_map(|pair| {
                pair[0]
                    .strip_prefix("          - os: ")
                    .map(|os| (os, pair[1]))
            })
            .map(|(os, target)| {
                let target = key(target, 12)
                    .filter(|(field, _)| *field == "target")
                    .map(|(_, value)| value)
                    .ok_or_else(|| invalid("native matrix target missing"))?;
                require(
                    matches!(
                        (os, target),
                        ("macos-26", "aarch64-apple-darwin")
                            | ("windows-2025", "x86_64-pc-windows-msvc")
                            | ("ubuntu-24.04", "x86_64-unknown-linux-gnu")
                    ),
                    "native matrix architecture or runner differs",
                )?;
                Ok((name.replace("${{ matrix.target }}", target), os))
            })
            .collect();
    }
    if runner == MATRIX_OS {
        return Ok(matrix(lines, "os")?
            .into_iter()
            .map(|runner| (format!("{name} ({runner})"), runner))
            .collect());
    }
    Ok(vec![(name.into(), runner)])
}

fn pinned_actions(text: &str) -> io::Result<()> {
    let actions: Vec<_> = text
        .lines()
        .filter_map(|line| {
            line.trim_start_matches([' ', '\t', '-'])
                .strip_prefix("uses:")
                .and_then(|value| value.split_ascii_whitespace().next())
        })
        .collect();
    require(!actions.is_empty(), "workflow has no pinned actions")?;
    require(
        actions.into_iter().all(|action| {
            action.starts_with("./")
                || action.split_once('@').is_some_and(|(name, revision)| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-/".contains(&byte))
                        && revision.len() == 40
                        && revision
                            .bytes()
                            .all(|byte| matches!(byte, b'0'..=b'9'|b'a'..=b'f'))
                })
        }),
        "external workflow action is not pinned",
    )
}

fn check_queue(policy: QueuePolicy, file: &str, job: &str, lines: &[&str]) -> io::Result<()> {
    let mac = MAC_JOBS
        .iter()
        .find(|entry| (entry.workflow, entry.job) == (file, job));
    if policy == QueuePolicy::Legacy || mac.is_none() {
        return require(
            scalar(lines, 4, "concurrency")?.is_none(),
            "unexpected job concurrency",
        );
    }
    let mac = mac.ok_or_else(|| invalid("missing Mac queue rule"))?;
    let expected = if scalar(lines, 4, "runs-on")? == Some(MATRIX_OS) {
        "${{ matrix.os == 'macos-26' && '<queue>' || format('kvalah-hosted-<job>-{0}-{1}-{2}', github.run_id, github.run_attempt, matrix.os) }}"
            .replace("<queue>", mac.queue)
            .replace("<job>", job)
    } else {
        mac.queue.to_owned()
    };
    let rules = section(lines, 4, "concurrency")?;
    require(
        scalar(rules, 6, "group")? == Some(expected.as_str())
            && scalar(rules, 6, "queue")? == Some("max")
            && scalar(rules, 6, "cancel-in-progress")?.is_none(),
        "Mac jobs must use their shared, non-cancelling queue",
    )
}

fn check_triggers(header: &[&str]) -> io::Result<()> {
    let triggers = section(header, 0, "on")?;
    let push = section(triggers, 2, "push")?;
    let pull = section(triggers, 2, "pull_request")?;
    let inline = scalar(push, 4, "branches")?.unwrap_or_default();
    let main = inline
        .trim_matches(['[', ']'])
        .split(',')
        .any(|name| name.trim().trim_matches(['\'', '"']) == "main")
        || push.iter().any(|line| line.trim() == "- main");
    require(
        main && scalar(pull, 4, "branches")?.is_none()
            && scalar(pull, 4, "branches-ignore")?.is_none()
            && scalar(triggers, 2, "workflow_dispatch")?.is_some()
            && scalar(triggers, 2, "pull_request_target")?.is_none(),
        "PR, main push or manual workflow trigger differs",
    )
}

fn check_workflow_group(header: &[&str], file: &str, policy: QueuePolicy) -> io::Result<()> {
    let namespace = match file {
        CI => "ci",
        OFFLOAD => "offload-native",
        _ => {
            return require(
                scalar(header, 0, "concurrency")?.is_none(),
                "unexpected workflow-wide queue",
            );
        }
    };
    let (reference, cancel) = match policy {
        QueuePolicy::Legacy => (
            "${{ (github.event_name != 'push') && (github.event.pull_request.head.sha || github.sha) || github.ref }}",
            "${{ !(github.event_name != 'push') }}",
        ),
        QueuePolicy::TwoQueues | QueuePolicy::QueuedRustParity => (
            "${{ (github.event_name == 'push' && github.ref != 'refs/heads/main') && github.ref || (github.event.pull_request.head.sha || github.sha) }}",
            "${{ github.event_name == 'push' && github.ref != 'refs/heads/main' }}",
        ),
    };
    let expected = format!("{namespace}-{reference}");
    let gates = section(header, 0, "concurrency")?;
    require(
        scalar(gates, 2, "group")? == Some(expected.as_str())
            && scalar(gates, 2, "cancel-in-progress")? == Some(cancel)
            && scalar(gates, 2, "queue")?.is_none(),
        "workflow cancellation does not match the selected exact-candidate policy",
    )
}

fn check_checkout(lines: &[&str], file: &str) -> io::Result<()> {
    let mut steps = lines.iter().enumerate().filter_map(|(n, line)| {
        line.starts_with("      - uses: actions/checkout@")
            .then_some(n)
    });
    let start = steps
        .next()
        .ok_or_else(|| invalid("job lacks candidate checkout"))?;
    require(
        steps.next().is_none(),
        "job has ambiguous candidate checkout",
    )?;
    let block = &lines[start + 1..];
    let end = block
        .iter()
        .position(|line| line.starts_with("      - "))
        .unwrap_or(block.len());
    let reference = match file {
        NATIVE => "${{ env.RUST01_CANDIDATE }}",
        OFFLOAD => "${{ env.OFFLOAD_SHA }}",
        _ => CANDIDATE,
    };
    require(
        scalar(&block[..end], 10, "ref")? == Some(reference)
            && scalar(&block[..end], 10, "persist-credentials")? == Some("false"),
        "job checks out the wrong revision or persists credentials",
    )
}

fn check_mlx_parity(lines: &[&str]) -> io::Result<()> {
    let label =
        "      - name: Compare the production optimizer steps and verify the Darwin footprint API";
    let mut matching = lines.iter().enumerate().filter(|(_, line)| **line == label);
    let (start, _) = matching
        .next()
        .ok_or_else(|| invalid("missing CPU parity step"))?;
    require(matching.next().is_none(), "CPU parity step is ambiguous")?;
    let rest = &lines[start + 1..];
    let end = rest
        .iter()
        .position(|line| line.starts_with("      - "))
        .unwrap_or(rest.len());
    let (commands, artifacts) = rest.split_at(end);
    require(
        scalar(commands, 8, "if")?.is_none() && scalar(commands, 8, "continue-on-error")?.is_none(),
        "CPU parity can skip the Rust decision",
    )?;
    let commands = commands.iter().map(|line| line.trim()).collect::<Vec<_>>();
    let required = [
        "set -euo pipefail",
        r#"test "$(uname -m)" = arm64"#,
        "rustup toolchain install 1.89.0 --profile minimal --no-self-update",
        r"python -B compute/python/tests/check_expert_parity.py --mlx-device cpu --numeric-only \",
        "--out fusion-fp32-mac.json --witness fusion-fp32-witness.json",
        r"cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-fusion --example fp32_fixture_verify -- \",
        "fusion-fp32-witness.json fusion-darwin-footprint.txt > fusion-fp32-rust-acceptance.json",
    ];
    let mut after = 0;
    for line in required {
        let index = commands[after..]
            .iter()
            .position(|command| *command == line)
            .ok_or_else(|| invalid("mandatory CPU parity command differs"))?;
        after += index + 1;
    }
    for file in [
        "fusion-fp32-mac.json",
        "fusion-darwin-footprint.txt",
        "fusion-fp32-witness.json",
        "fusion-fp32-rust-acceptance.json",
    ] {
        require(
            artifacts.iter().any(|line| line.trim() == file),
            "CPU parity requires the original and native artifacts",
        )?;
    }
    Ok(())
}

fn verify_workflow(file: &str, content: &str, policy: QueuePolicy) -> io::Result<usize> {
    let lines: Vec<_> = content.lines().collect();
    let jobs_start = lines
        .iter()
        .position(|line| *line == "jobs:")
        .ok_or_else(|| invalid("missing workflow jobs"))?;
    let header = &lines[..jobs_start];
    check_triggers(header)?;
    check_workflow_group(header, file, policy)?;
    let jobs = &lines[jobs_start + 1..];
    if file == NATIVE || file == OFFLOAD {
        let env = section(header, 0, "env")?;
        let candidate = if file == NATIVE {
            "RUST01_CANDIDATE"
        } else {
            "OFFLOAD_SHA"
        };
        require(
            scalar(env, 2, candidate)? == Some(CANDIDATE),
            "workflow candidate binding differs",
        )?;
    }
    let mut labels = BTreeSet::new();
    let mut keys = BTreeSet::new();
    for (job, _) in jobs.iter().filter_map(|line| key(line, 2)) {
        require(keys.insert(job), "duplicate workflow job")?;
        let body = section(jobs, 2, job)?;
        check_queue(policy, file, job, body)?;
        check_checkout(body, file)?;
        if policy == QueuePolicy::QueuedRustParity && file == CI && job == "mlx-parity" {
            check_mlx_parity(body)?;
        }
        for (name, runner) in names(job, body)? {
            let mac = MAC_JOBS
                .iter()
                .find(|entry| entry.workflow == file && entry.name == name);
            require(
                mac.map_or(!runner.starts_with("macos"), |entry| {
                    entry.job == job && entry.runner == runner
                }),
                "macOS check changed job or runner label",
            )?;
            require(labels.insert(name), "duplicate logical job")?;
        }
        if file == NATIVE && job == "windows-msrv" {
            require(
                scalar(body, 4, "runs-on")? == Some("windows-2025"),
                "Windows MSRV runner differs",
            )?;
            for (phase, title) in [
                ("build", "Windows MSRV locked workspace build"),
                ("test", "Windows MSRV locked workspace tests"),
            ] {
                let label = format!("      - name: {title}");
                let command = format!(
                    "          (cd rust && time cargo +1.89.0 {phase} --workspace --locked --target-dir target/msrv)"
                );
                let start = body
                    .iter()
                    .position(|line| *line == label)
                    .ok_or_else(|| invalid("Windows MSRV build or test step is missing"))?;
                let step = &body[start + 1..];
                let end = step
                    .iter()
                    .position(|line| line.starts_with("      - "))
                    .unwrap_or(step.len());
                let actions = &step[..end];
                require(
                    actions.contains(&"          set -euo pipefail")
                        && actions.iter().any(|line| line.starts_with(&command)),
                    "Windows MSRV build or test command differs",
                )?;
            }
        }
    }
    let expected: BTreeSet<_> = EXPECTED_JOBS
        .iter()
        .filter(|(workflow, _)| *workflow == file)
        .map(|(_, name)| *name)
        .collect();
    require(
        labels.iter().map(String::as_str).collect::<BTreeSet<_>>() == expected,
        "workflow logical roster differs",
    )?;
    Ok(labels.len())
}

/// Both policies require the same checkout, names, runtimes and job count.
/// This reads workflow files only and cannot grant acceptance.
pub fn verify(root: &Path, policy: QueuePolicy) -> io::Result<BTreeMap<&'static str, usize>> {
    for directory in [".github/workflows", "offload/.github/workflows"] {
        for entry in fs::read_dir(root.join(directory))? {
            let path = entry?.path();
            if path
                .extension()
                .and_then(|part| part.to_str())
                .is_some_and(|part| matches!(part, "yml" | "yaml"))
            {
                let content = fs::read_to_string(&path)?;
                pinned_actions(&content)
                    .map_err(|error| invalid(format!("{}: {error}", path.display())))?;
            }
        }
    }
    [
        ("ci", CI),
        ("rust01", NATIVE),
        ("offload-native", OFFLOAD),
        ("workspace-cutover", WORKSPACE),
    ]
    .into_iter()
    .map(|(label, file)| {
        let content = fs::read_to_string(root.join(file))?;
        verify_workflow(file, &content, policy)
            .map(|jobs| (label, jobs))
            .map_err(|error| invalid(format!("{file}: {error}")))
    })
    .collect()
}

pub(crate) const EXPECTED_JOBS: [(&str, &str); 19] = [
    (
        ".github/workflows/offload-native.yml",
        "offload (ubuntu-24.04)",
    ),
    (".github/workflows/offload-native.yml", "offload (macos-26)"),
    (
        ".github/workflows/offload-native.yml",
        "offload (windows-2025)",
    ),
    (
        ".github/workflows/ci.yml",
        "FP32 PyTorch and MLX parity (macOS ARM64 CPU)",
    ),
    (".github/workflows/ci.yml", "Compute CPU integration"),
    (".github/workflows/ci.yml", "Test (Node 24)"),
    (".github/workflows/ci.yml", "Test (Node 22)"),
    (
        ".github/workflows/ci.yml",
        "macOS ARM64 packaging and self-update smoke",
    ),
    (
        ".github/workflows/ci.yml",
        "Packaging smoke build (Linux, unpacked)",
    ),
    (
        ".github/workflows/workspace-cutover.yml",
        "verify (ubuntu-24.04)",
    ),
    (
        ".github/workflows/workspace-cutover.yml",
        "verify (windows-2025)",
    ),
    (
        ".github/workflows/workspace-cutover.yml",
        "verify (macos-26)",
    ),
    (
        ".github/workflows/rust01.yml",
        "Darwin ARM64 RPC with CPU-only llama.cpp",
    ),
    (
        ".github/workflows/rust01.yml",
        "Native aarch64-apple-darwin",
    ),
    (
        ".github/workflows/rust01.yml",
        "Native x86_64-unknown-linux-gnu",
    ),
    (
        ".github/workflows/rust01.yml",
        "Native x86_64-pc-windows-msvc",
    ),
    (".github/workflows/rust01.yml", "dependencies"),
    (
        ".github/workflows/rust01.yml",
        "Windows x64 Rust 1.89.0 build and tests",
    ),
    (".github/workflows/rust01.yml", "fuzz"),
];

#[cfg(test)]
mod tests {
    use super::*;

    const CI_SOURCE: &str = include_str!("../../../../.github/workflows/ci.yml");
    const NATIVE_SOURCE: &str = include_str!("../../../../.github/workflows/rust01.yml");

    #[test]
    fn queued_cpu_parity_requires_rust_and_raw_artifacts() -> io::Result<()> {
        assert_eq!(
            verify_workflow(CI, CI_SOURCE, QueuePolicy::QueuedRustParity)?,
            6
        );
        for weakened in [
            CI_SOURCE.replace(" --numeric-only", ""),
            CI_SOURCE.replace(
                "            fusion-fp32-rust-acceptance.json",
                "            other.json",
            ),
            CI_SOURCE.replace(
                "          cargo +1.89.0 run",
                "          true || cargo +1.89.0 run",
            ),
        ] {
            assert_ne!(CI_SOURCE, weakened);
            assert!(verify_workflow(CI, &weakened, QueuePolicy::QueuedRustParity).is_err());
        }
        Ok(())
    }

    #[test]
    fn each_macos_job_keeps_its_independent_runner_and_non_cancelling_queue() -> io::Result<()> {
        assert_eq!(verify_workflow(CI, CI_SOURCE, QueuePolicy::TwoQueues)?, 6);
        assert_eq!(
            verify_workflow(NATIVE, NATIVE_SOURCE, QueuePolicy::TwoQueues)?,
            7
        );
        assert!(verify_workflow(CI, CI_SOURCE, QueuePolicy::Legacy).is_err());
        for changed in [
            CI_SOURCE.replacen("queue: max", "queue: single", 1),
            CI_SOURCE.replacen("runs-on: macos-15", "runs-on: macos-26", 1),
            CI_SOURCE.replacen("kvalah-hosted-mac-integration-v1", "kvalah-extra-queue", 1),
            CI_SOURCE.replacen(
                "    needs: [test, compute-cpu]",
                "    concurrency: unrelated\n    needs: [test, compute-cpu]",
                1,
            ),
        ] {
            assert!(verify_workflow(CI, &changed, QueuePolicy::TwoQueues).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_clean_candidate_cannot_skip_the_actual_windows_msrv_commands() {
        for phase in ["build", "test"] {
            let original = format!("(cd rust && time cargo +1.89.0 {phase} --workspace --locked");
            let changed = NATIVE_SOURCE.replacen(
                &original,
                &format!("(cd rust && time cargo +1.89.0 {phase} --workspace"),
                1,
            );
            assert_ne!(NATIVE_SOURCE, changed);
            assert!(verify_workflow(NATIVE, &changed, QueuePolicy::TwoQueues).is_err());
        }
    }
}
