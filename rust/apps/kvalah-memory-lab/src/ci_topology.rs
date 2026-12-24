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

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum QueuePolicy {
    Legacy,
    TwoQueues,
    QueuedRustParity,
    QueuedRustOffload,
    QueuedRustPackage,
    QueuedRustFusion,
    QueuedRustMacArchive,
    QueuedRustOffloadAccounting,
    QueuedRustNativeParity,
    QueuedRustOffloadRouting,
    QueuedRustNativeRuntime,
    QueuedRustNativeBuildEvidence,
    QueuedRustFusionShard,
    QueuedRustQualityFixtures,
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
        _ => (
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

fn check_offload_triggers(header: &[&str], content: &str) -> io::Result<()> {
    let triggers = section(header, 0, "on")?;
    for event in ["push", "pull_request"] {
        let filters = section(triggers, 2, event)?;
        let paths = section(filters, 4, "paths")?;
        let actual = paths
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .map(|line| line.strip_prefix("- '")?.strip_suffix('\''))
            .collect::<Option<Vec<_>>>();
        require(
            scalar(filters, 4, "paths-ignore")?.is_none()
                && actual.as_deref()
                    == Some(&[
                        OFFLOAD,
                        "rust/**",
                        "offload/**",
                        "compute/**",
                        "compute-link.mjs",
                        "docs/intelligence/**",
                    ]),
            "Offload trigger paths differ",
        )?;
    }
    require(
        scalar(section(triggers, 2, "push")?, 4, "branches")?
            == Some(
                "[main, feature/rust-offload-mcp-01, codex/rust-offload-02, 'codex/kvalah-ns-*']",
            )
            && !content.contains("github.head_ref")
            && !content.contains("github.ref_name"),
        "Offload branch coverage differs",
    )
}

fn named_step<'a>(lines: &'a [&'a str], name: &str) -> io::Result<&'a [&'a str]> {
    let label = format!("      - name: {name}");
    let mut matching = lines.iter().enumerate().filter(|(_, line)| **line == label);
    let (start, _) = matching
        .next()
        .ok_or_else(|| invalid(format!("workflow step is missing: {name}")))?;
    require(matching.next().is_none(), "ambiguous workflow step")?;
    let rest = &lines[start + 1..];
    let end = rest
        .iter()
        .position(|line| line.starts_with("      - "))
        .unwrap_or(rest.len());
    Ok(&rest[..end])
}

fn required_script<'a>(lines: &'a [&'a str], name: &str) -> io::Result<Vec<&'a str>> {
    let step = named_step(lines, name)?;
    require(
        scalar(step, 8, "if")?.is_none()
            && scalar(step, 8, "continue-on-error")?.is_none()
            && scalar(step, 8, "shell")?.is_none()
            && scalar(step, 8, "run")? == Some("|"),
        "workflow can skip its native proof",
    )?;
    Ok(step
        .iter()
        .filter_map(|line| line.strip_prefix("          "))
        .map(str::trim)
        .collect())
}

const OFFLOAD_PAIRED_PYTHON: &str = "python -B rust/tests/offload/test_paired_usage.py";
const OFFLOAD_PAIRED_RUST: &str = "cargo +1.100.1 test --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --lib offload_accounting::tests";
const OFFLOAD_TOPOLOGY_LEGACY: &str = r#""$topology" queued-rust-offload "$GITHUB_WORKSPACE""#;
const OFFLOAD_TOPOLOGY_ACCOUNTING: &str =
    r#""$topology" queued-rust-offload-accounting "$GITHUB_WORKSPACE""#;

const OFFLOAD_TOPOLOGY_NATIVE_PARITY: &str =
    r#""$topology" queued-rust-native-parity "$GITHUB_WORKSPACE""#;

const OFFLOAD_TOPOLOGY_ROUTING: &str =
    r#""$topology" queued-rust-offload-routing "$GITHUB_WORKSPACE""#;
const CI_TOPOLOGY_ROUTING: &str =
    r#""$RUNNER_TEMP/kvalah-workflow-topology" queued-rust-offload-routing "$GITHUB_WORKSPACE""#;
const OFFLOAD_TOPOLOGY_RUNTIME: &str =
    r#""$topology" queued-rust-native-runtime "$GITHUB_WORKSPACE""#;
const CI_TOPOLOGY_RUNTIME: &str =
    r#""$RUNNER_TEMP/kvalah-workflow-topology" queued-rust-native-runtime "$GITHUB_WORKSPACE""#;
const OFFLOAD_TOPOLOGY_BUILD: &str =
    r#""$topology" queued-rust-native-build-evidence "$GITHUB_WORKSPACE""#;
const CI_TOPOLOGY_BUILD: &str = r#""$RUNNER_TEMP/kvalah-workflow-topology" queued-rust-native-build-evidence "$GITHUB_WORKSPACE""#;
const OFFLOAD_TOPOLOGY_SHARD: &str = r#""$topology" queued-rust-fusion-shard "$GITHUB_WORKSPACE""#;
const CI_TOPOLOGY_SHARD: &str =
    r#""$RUNNER_TEMP/kvalah-workflow-topology" queued-rust-fusion-shard "$GITHUB_WORKSPACE""#;
const OFFLOAD_TOPOLOGY_QUALITY: &str =
    r#""$topology" queued-rust-quality-fixtures "$GITHUB_WORKSPACE""#;
const CI_TOPOLOGY_QUALITY: &str =
    r#""$RUNNER_TEMP/kvalah-workflow-topology" queued-rust-quality-fixtures "$GITHUB_WORKSPACE""#;
pub(crate) const FUSION_SHARD_NATIVE: &str = "Native Fusion shard smoke";
pub(crate) const FUSION_SHARD_COMMAND: &str =
    r#"env PATH= "$CARGO_TARGET_DIR/release/examples/shard_smoke" fusion-shard-smoke.json small"#;
const FUSION_SHARD_BUILD: &str = "cargo +1.89.0 build --release --locked --manifest-path rust/Cargo.toml -p kvalah-fusion --example shard_smoke";
const NATIVE_BUILD_EVIDENCE: &str =
    r#"--record-desktop-build "$PWD" "$RUST01_CANDIDATE" "${{ matrix.target }}" \"#;
const NATIVE_RUNTIME_TEST: &str = "cargo +1.100.1 test --locked --manifest-path rust/Cargo.toml -p kvalah-protocol --example verify_native_runtime";
const NATIVE_RUNTIME_RUN: &str = r"cargo +1.100.1 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-protocol --example verify_native_runtime -- \";
const NATIVE_PRIVATE_UI_SCORE: &str = r"--skip short_campaign::tests::registered_ui_score_review_requires_every_scoped_page_and_exact_score \";
const NATIVE_PRIVATE_QUALITY: &str =
    r"--skip archived_quality::tests::archived_trials_and_bias_controls_replay_without_the_model \";
const NATIVE_PRIVATE_QUALITY_STAGE: &str = r"--skip memory_evidence::quality::tests::archived_qualification_stages_quality_and_rejects_relabelled_controls \";
const OFFLOAD_ROUTING_CAPTURE: &str = r#"python -X utf8 -B rust/tests/offload/verify_auto.py "$binary" "$evidence/auto.json" "$OFFLOAD_SHA" --capture-only"#;
const OFFLOAD_ROUTING_REVIEW: &str = r"cargo +1.100.1 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example check_offload_routing -- \";
const OFFLOAD_ROUTING_EVIDENCE: &str = r#""$evidence/auto.json" "$OFFLOAD_SHA" --binary "$binary" > "$evidence/auto-rust-review.json""#;
const OFFLOAD_AST_LINUX_ARGUMENTS: &str = r#"if [ "$RUNNER_OS" = Linux ]; then set -- --real --coverage-output "$evidence/typescript-coverage.json"; fi"#;
const OFFLOAD_AST_BENCHMARK: &str = r#"python -X utf8 -B rust/tests/offload/bench_ast.py --binary "$binary" --source-sha "$OFFLOAD_SHA" --pairs 12 --cold-pairs 4 "$@" --output "$evidence/ast-benchmark.json""#;
const STORAGE_TEST: &str = "cargo +1.100.1 test --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --lib registered_storage::tests";
const UPDATE_SMOKE: &str = r#"node scripts/mac-update-smoke.mjs release "$RUNNER_TEMP/kvalah-macos-zip/release/examples/verify_macos_archive""#;

fn check_offload_proof(lines: &[&str], policy: QueuePolicy) -> io::Result<()> {
    require(
        scalar(lines, 4, "if")?.is_none() && scalar(lines, 4, "continue-on-error")?.is_none(),
        "Offload job can skip its native proof",
    )?;
    let install = required_script(lines, "Install test oracle and pinned tools")?;
    let contracts = required_script(lines, "Native Desktop Offload contracts and shared IPC")?;
    let (topology, accounting) = if policy >= QueuePolicy::QueuedRustQualityFixtures {
        (OFFLOAD_TOPOLOGY_QUALITY, OFFLOAD_PAIRED_RUST)
    } else if policy >= QueuePolicy::QueuedRustFusionShard {
        (OFFLOAD_TOPOLOGY_SHARD, OFFLOAD_PAIRED_RUST)
    } else if policy >= QueuePolicy::QueuedRustNativeBuildEvidence {
        (OFFLOAD_TOPOLOGY_BUILD, OFFLOAD_PAIRED_RUST)
    } else if policy >= QueuePolicy::QueuedRustNativeRuntime {
        (OFFLOAD_TOPOLOGY_RUNTIME, OFFLOAD_PAIRED_RUST)
    } else if policy >= QueuePolicy::QueuedRustOffloadRouting {
        (OFFLOAD_TOPOLOGY_ROUTING, OFFLOAD_PAIRED_RUST)
    } else if policy >= QueuePolicy::QueuedRustNativeParity {
        (OFFLOAD_TOPOLOGY_NATIVE_PARITY, OFFLOAD_PAIRED_RUST)
    } else if policy >= QueuePolicy::QueuedRustOffloadAccounting {
        (OFFLOAD_TOPOLOGY_ACCOUNTING, OFFLOAD_PAIRED_RUST)
    } else {
        (OFFLOAD_TOPOLOGY_LEGACY, OFFLOAD_PAIRED_PYTHON)
    };
    for (step, expected) in [
        (
            install,
            &[
                "set -euo pipefail",
                r#"test "$(git rev-parse HEAD)" = "$OFFLOAD_SHA""#,
                "rustup toolchain install 1.100.1 --profile minimal --component rustfmt --component clippy",
                r#"topology="$RUNNER_TEMP/kvalah-offload-topology""#,
                r#"if [ "$RUNNER_OS" = Windows ]; then topology="$topology.exe"; fi"#,
                r#"rustc +1.100.1 --edition=2024 -D warnings rust/tests/offload/check_workflow_topology.rs -o "$topology""#,
                topology,
                "npm ci --prefix offload --ignore-scripts --no-audit --no-fund",
                "python -m pip install --only-binary=:all: -r rust/tests/offload/requirements.txt",
            ][..],
        ),
        (
            contracts,
            &[
                "set -euo pipefail",
                "cargo +1.100.1 build --locked --manifest-path rust/Cargo.toml -p kvalah-desktop -p kvalah-offload-mcp",
                "desktop=rust/target/debug/kvalah-desktop",
                "mcp=rust/target/debug/kvalah-offload-mcp",
                r#"if [ "$RUNNER_OS" = Windows ]; then desktop="$desktop.exe"; mcp="$mcp.exe"; fi"#,
                "evidence=rust/target/offload-l2-evidence",
                accounting,
                "node --test rust/tests/offload/pr11-gpu-selection.test.mjs",
                r#"KVALAH_TEST_SHA="$OFFLOAD_SHA" KVALAH_RECORD_REGRESSION=1 node rust/tests/offload/delegation-sdk.mjs "$desktop" "$mcp" "$evidence/delegation-sdk.json""#,
                r#"KVALAH_TEST_SHA="$OFFLOAD_SHA" KVALAH_OFFLOAD_TEST_IPC=1 KVALAH_OFFLOAD_TEST_CROSS_USER=1 node rust/tests/offload/delegation-sdk.mjs "$desktop" "$mcp" "$evidence/shared-sdk.json""#,
                r#"KVALAH_TEST_SHA="$OFFLOAD_SHA" node rust/tests/offload/shared-load.mjs "$desktop" "$mcp" "$evidence/shared-load.json""#,
                r"cargo +1.100.1 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-memory-lab --example check_offload_gates -- \",
                r#""$evidence" "$OFFLOAD_SHA" "$RUNNER_OS" "$desktop" "$mcp" > "$evidence/mandatory-contracts.json""#,
            ][..],
        ),
    ] {
        require(
            step == expected,
            "mandatory Offload command sequence differs",
        )?;
    }
    require(
        lines.contains(&"          if-no-files-found: error")
            && lines.contains(&"          path: rust/target/offload-l2-evidence/"),
        "Offload requires its primary evidence artifact",
    )
}

fn check_fusion_shard(body: &[&str]) -> io::Result<()> {
    require(
        scalar(body, 4, "if")?.is_none() && scalar(body, 4, "continue-on-error")?.is_none(),
        "Compute CPU can skip its native shard smoke",
    )?;
    let script = required_script(body, FUSION_SHARD_NATIVE)?;
    require(
        script
            == [
                "set -euo pipefail",
                "rustup toolchain install 1.89.0 --profile minimal --no-self-update",
                r#"export CARGO_TARGET_DIR="$RUNNER_TEMP/kvalah-fusion-shard""#,
                FUSION_SHARD_BUILD,
                r#"printf 'KVALAH_FUSION_SHARD_CHECKOUT %s %s\n' "$(git rev-parse HEAD)" "$(git rev-parse 'HEAD^{tree}')""#,
                FUSION_SHARD_COMMAND,
            ]
            && body.contains(&"      - run: node scripts/fusion-stream-smoke.mjs fusion-stream-smoke.jsonl short")
            && !body.iter().any(|line| line.contains("node scripts/fusion-shard-smoke.mjs")),
        "Compute CPU must run the native shard fixture and retain the stream smoke",
    )?;
    let upload = named_step(body, "Upload CPU test log")?;
    require(
        scalar(upload, 8, "if")? == Some("always()")
            && scalar(upload, 8, "continue-on-error")?.is_none()
            && upload
                .iter()
                .any(|line| line.starts_with("        uses: actions/upload-artifact@"))
            && upload.windows(5).any(|lines| {
                lines
                    == [
                        "          path: |",
                        "            compute-cpu-test.log",
                        "            fusion-stream-smoke.jsonl",
                        "            fusion-shard-smoke.json",
                        "          if-no-files-found: error",
                    ]
            }),
        "Compute CPU upload must retain the original log and both smoke reports",
    )
}

fn check_mac_package(lines: &[&str]) -> io::Result<()> {
    let script = required_script(lines, "Write macOS package hashes")?;
    require(
        script
            == [
                "set -euo pipefail",
                "sums=(release/*-mac-arm64.verified.sha256)",
                r#"test "${#sums[@]}" = 1"#,
                r#"test -f "${sums[0]}""#,
                "rustup toolchain install 1.89.0 --profile minimal --no-self-update",
                r"cargo +1.89.0 run --quiet --locked --manifest-path rust/Cargo.toml -p kvalah-protocol --example macos_package_provenance -- \",
                r#"release "${sums[0]}" rust/Cargo.lock "$(git rev-parse HEAD)" "$(git rev-parse 'HEAD^{tree}')" \"#,
                "> release/macos-arm64-source.json",
                r#"cp "${sums[0]}" release/macos-arm64-SHA256SUMS.txt"#,
            ],
        "macOS package hashes require exact Rust provenance verification",
    )?;
    for name in [
        "Upload ARM64 test packages",
        "Upload ARM64 package verification evidence",
    ] {
        let upload = named_step(lines, name)?;
        require(
            scalar(upload, 8, "if")?.is_none()
                && scalar(upload, 8, "continue-on-error")?.is_none()
                && upload
                    .iter()
                    .any(|line| line.starts_with("        uses: actions/upload-artifact@"))
                && upload.contains(&"          if-no-files-found: error")
                && upload.contains(&"            release/macos-arm64-SHA256SUMS.txt")
                && upload.contains(&"            release/macos-arm64-source.json"),
            "macOS package provenance artifacts are incomplete",
        )?;
        if name == "Upload ARM64 test packages" {
            require(
                upload.contains(&"            release/*-mac-arm64.zip")
                    && upload.contains(&"            release/*-mac-arm64.dmg"),
                "macOS ZIP or DMG artifact is missing",
            )?;
        }
    }
    Ok(())
}

fn check_macos_archive_test(lines: &[&str]) -> io::Result<()> {
    let step = named_step(lines, "Test macOS ZIP validation")?;
    require(
        scalar(step, 8, "if")? == Some("matrix.node == 24")
            && scalar(step, 8, "continue-on-error")?.is_none()
            && scalar(step, 8, "run")?
                == Some(
                    "cargo +1.89.0 test --locked --manifest-path rust/Cargo.toml -p kvalah-protocol --example verify_macos_archive",
                ),
        "macOS archive regression must run the locked Rust tests on Node 24",
    )
}

fn check_macos_archive_use(lines: &[&str]) -> io::Result<()> {
    let build = required_script(
        lines,
        "Build ARM64 DMG and ZIP and launch from the extracted archive",
    )?;
    require(
        build
            == [
                "set -euo pipefail",
                "rustup toolchain install 1.89.0 --profile minimal --no-self-update",
                r#"export CARGO_TARGET_DIR="$RUNNER_TEMP/kvalah-macos-zip""#,
                "cargo +1.89.0 build --release --locked --manifest-path rust/Cargo.toml -p kvalah-protocol --example verify_macos_archive",
                r#"export KVALAH_CI_MAC_ZIP_RUST_BIN="$CARGO_TARGET_DIR/release/examples/verify_macos_archive""#,
                r#"test -x "$KVALAH_CI_MAC_ZIP_RUST_BIN""#,
                "npm run dist:mac -- arm64",
            ],
        "ARM64 package verification requires the compiled Rust ZIP checker",
    )?;
    let evidence = named_step(lines, "Upload ARM64 package verification evidence")?;
    require(
        evidence.contains(&"            release/*-mac-arm64.verification.json"),
        "ARM64 package verification report must be retained",
    )
}

fn check_fusion_recovery(lines: &[&str]) -> io::Result<()> {
    let script = required_script(
        lines,
        "Fusion reducers and evaluation protocol differential",
    )?;
    require(
        script.first() == Some(&"set -euo pipefail")
            && script.ends_with(&[
                r"KVALAH_RUST06_REDUCER=1 node --disable-warning=ExperimentalWarning rust/tests/rust05/mixed-matrix.mjs \",
                r#""$examples/coordinator_lab$ext" "$examples/worker_lab$ext" "$KVALAH_RUST02_PYTHON" "$RUST01_EVIDENCE/mixed-compute-reducer.json""#,
                r#"witness="$RUST01_EVIDENCE/mixed-compute-reducer.json""#,
                r#"case "$RUNNER_OS" in Windows) platform=win32 ;; Linux) platform=linux ;; macOS) platform=darwin ;; *) exit 1 ;; esac"#,
                r#"case "$RUNNER_ARCH" in X64) architecture=x64 ;; ARM64) architecture=arm64 ;; *) exit 1 ;; esac"#,
                r#"if [ "$RUNNER_OS" = macOS ]; then checksum="$(shasum -a 256 "$witness")"; else checksum="$(sha256sum "$witness")"; fi"#,
                r"cargo run --quiet --release --locked --manifest-path rust/Cargo.toml -p kvalah-fusion --example review_drained_recovery -- \",
                r#""$witness" "$RUST01_CANDIDATE" "$platform" "$architecture" "${checksum%% *}" \"#,
                r#"> "$RUST01_EVIDENCE/mixed-compute-reducer-rust.json""#,
            ]),
        "Fusion reducer must verify the exact persisted recovery witness in Rust",
    )
}

fn check_native_parity(lines: &[&str]) -> io::Result<()> {
    let build = required_script(lines, "Locked build and style")?;
    let replay = required_script(lines, "Node and Rust fixture replay")?;
    let supervisor = required_script(
        lines,
        "Signed transport, isolated Python and private Electron IPC",
    )?;
    require(
        supervisor.windows(3).any(|window| window == [
            "(cd rust && cargo test --locked -p kvalah-python --example b06_summary)",
            r#"node rust/crates/kvalah-python/tests/matrix.mjs "$bin/examples/supervise-fixture$ext" "$KVALAH_RUST02_PYTHON" "$RUST01_EVIDENCE/supervisor.json" --bench"#,
            r#""$bin/examples/b06_summary$ext" "$RUST01_EVIDENCE/supervisor.json" > "$RUST01_EVIDENCE/b06-gates.json""#,
        ]),
        "Supervisor B06 must run its native tests and compare the recorded process pairs in Rust",
    )?;
    require(
        build.contains(&r#"(cd rust && cargo build --workspace --examples --release --locked) 2>&1 | tee "$RUST01_EVIDENCE/examples.log""#)
            && replay == [
                "CTL: ${{ matrix.binary }}",
                "set -euo pipefail",
                r#"node --test rust/tests/parity/compare.test.mjs | tee "$RUST01_EVIDENCE/comparator.log""#,
                r#"node rust/tests/parity/run.mjs integrity | tee "$RUST01_EVIDENCE/integrity.json""#,
                "for profile in debug release; do",
                r#"binary="rust/target/$profile/$CTL""#,
                r#"if [ "$RUNNER_OS" = macOS ]; then"#,
                r#"lipo -archs "$binary" | tee "$RUST01_EVIDENCE/$profile-binary-arch.txt""#,
                r#"test "$(lipo -archs "$binary")" = arm64"#,
                "fi",
                r#"node rust/tests/parity/run.mjs replay "$binary" "$RUST01_EVIDENCE/$profile-parity.json""#,
                r#""$binary" candidate rust/tests/fixtures/cases.json > "$RUST01_EVIDENCE/$profile-observations.json""#,
                "done",
                "git diff --exit-code HEAD -- rust/Cargo.lock",
                "review=rust/target/release/examples/native_parity_report",
                r#"if [ "$RUNNER_OS" = Windows ]; then review="$review.exe"; fi"#,
                r#""$review" "$RUST01_EVIDENCE" rust/tests/fixtures | tee "$RUST01_EVIDENCE/required-checks.json""#,
            ],
        "Native fixture replay must run the Rust verdict over the original cases and primary records",
    )
}

fn check_native_runtime(body: &[&str]) -> io::Result<()> {
    require(
        required_script(body, "Verify native architecture and candidate")?
            == [
                "EXPECTED_HOST: ${{ matrix.target }}",
                "set -euo pipefail",
                r#"mkdir -p "$RUST01_EVIDENCE""#,
                "{",
                r#"printf 'commit=%s\n' "$(git rev-parse HEAD)""#,
                r#"printf 'tree=%s\n' "$(git rev-parse 'HEAD^{tree}')""#,
                r#"printf 'machine=%s\n' "$(uname -m)""#,
                r#"printf 'runner_os=%s\nrunner_arch=%s\n' "$RUNNER_OS" "$RUNNER_ARCH""#,
                r#"printf 'run_id=%s\nrun_attempt=%s\n' "$GITHUB_RUN_ID" "$GITHUB_RUN_ATTEMPT""#,
                r#"} | tee "$RUST01_EVIDENCE/platform.txt""#,
                r#"(cd rust && rustup show && rustc -vV && cargo -V) 2>&1 | tee "$RUST01_EVIDENCE/toolchain.log""#,
                r#"node_version="$(node --version)""#,
                r#"node_arch="$(node -p process.arch)""#,
                NATIVE_RUNTIME_TEST,
                NATIVE_RUNTIME_RUN,
                r#""$PWD" "$RUST01_CANDIDATE" "$EXPECTED_HOST" "$RUST01_EVIDENCE/platform.txt" \"#,
                r#""$RUST01_EVIDENCE/toolchain.log" "$node_version" "$node_arch" | tee "$RUST01_EVIDENCE/runtime.json""#,
            ],
        "Native CI must verify the observed checkout, architecture, toolchain and lockfile in Rust",
    )
}

fn check_native_workspace_tests(body: &[&str], policy: QueuePolicy) -> io::Result<()> {
    let test = required_script(body, "Locked Rust workspace tests")?;
    let mut required = vec![
        r"(cd rust && cargo test --workspace --locked -- --include-ignored \",
        r"--skip tests::real_fragment_retry_and_corruption \",
        r"--skip campaign::tests::frozen_campaign_uses_only_bound_misses_and_signed_read_references \",
        r"--skip campaign::tests::qualification_uses_the_original_peer_reads_in_frozen_page_order \",
        r"--skip short_campaign::tests::registered_ui_pages_bind_in_frozen_order \",
        NATIVE_PRIVATE_UI_SCORE,
        r"--skip fragment::receiver::prepare_offline_broker_witnesses \",
        r"--skip http::compute::physical::pair::short::native_broker_replays_archived_short_readings \",
        r"--skip http::compute::physical::pair::short::cuda::tests::native_cuda_mailbox_observes_owned_process_io_and_terminal \",
    ];
    if policy >= QueuePolicy::QueuedRustQualityFixtures {
        required.extend([NATIVE_PRIVATE_QUALITY, NATIVE_PRIVATE_QUALITY_STAGE]);
    }
    required.extend([
        r#"--skip traffic_evidence::tests::archived_fragments_reach_the_application_boundary_under_test_only_frames) 2>&1 | tee "$RUST01_EVIDENCE/rust-tests.log""#,
        r#"(cd rust && cargo test -p kvalah-core -p kvalah-protocol -p kvalah-ctl --locked) 2>&1 | tee "$RUST01_EVIDENCE/original-tests.log""#,
    ]);
    require(
        test.into_iter()
            .filter(|line| !line.starts_with('#'))
            .eq(required),
        "Native CI workspace tests must run the public cases and exclude only closed fixtures",
    )
}

fn check_migrated_acceptance_entrypoints(
    file: &str,
    job: &str,
    body: &[&str],
    policy: QueuePolicy,
) -> io::Result<()> {
    let native_runtime = policy >= QueuePolicy::QueuedRustNativeRuntime;
    let build_evidence = policy >= QueuePolicy::QueuedRustNativeBuildEvidence;
    match (file, job) {
        (CI, "test") => require(
            required_script(body, "Verify acceptance workflow topology")?
                == [
                    "rustup toolchain install 1.89.0 --profile minimal --no-self-update",
                    r#"rustc +1.89.0 --edition=2024 -D warnings rust/tests/offload/check_workflow_topology.rs -o "$RUNNER_TEMP/kvalah-workflow-topology""#,
                    if policy >= QueuePolicy::QueuedRustQualityFixtures {
                        CI_TOPOLOGY_QUALITY
                    } else if policy >= QueuePolicy::QueuedRustFusionShard {
                        CI_TOPOLOGY_SHARD
                    } else if build_evidence {
                        CI_TOPOLOGY_BUILD
                    } else if native_runtime {
                        CI_TOPOLOGY_RUNTIME
                    } else {
                        CI_TOPOLOGY_ROUTING
                    },
                ],
            "CI must invoke the exact Rust topology policy",
        ),
        (CI, "compute-cpu") if policy >= QueuePolicy::QueuedRustFusionShard => {
            check_fusion_shard(body)
        }
        (CI, "mac-update") => {
            let smoke = named_step(
                body,
                "Update an installed copy with the real helper, open and codesign",
            )?;
            require(
                scalar(smoke, 8, "if")?.is_none()
                    && scalar(smoke, 8, "continue-on-error")?.is_none()
                    && scalar(smoke, 8, "run")? == Some(UPDATE_SMOKE),
                "macOS update smoke must invoke the candidate Rust package checker",
            )
        }
        (WORKSPACE, "verify") => require(
            required_script(body, "Desktop, Worker, Coordinator and UI tests")?.last()
                == Some(&STORAGE_TEST),
            "Workspace must run the native Storage reconciliation tests",
        ),
        (OFFLOAD, "offload") => {
            let script = required_script(body, "Native stdio acceptance and paired performance")?;
            if native_runtime {
                require(
                    script.ends_with(&[
                        "set --",
                        OFFLOAD_AST_LINUX_ARGUMENTS,
                        OFFLOAD_AST_BENCHMARK,
                        "git diff --exit-code -- rust/Cargo.lock offload compute-link.mjs",
                    ]),
                    "Offload must run paired AST workloads on every platform and retain Linux coverage",
                )?;
            }
            require(
                script.first() == Some(&"set -euo pipefail")
                    && script.windows(3).any(|calls| {
                        calls
                            == [
                                OFFLOAD_ROUTING_CAPTURE,
                                OFFLOAD_ROUTING_REVIEW,
                                OFFLOAD_ROUTING_EVIDENCE,
                            ]
                    }),
                "Offload routing acceptance requires original capture and the Rust verdict",
            )
        }
        (NATIVE, "native") => {
            if native_runtime {
                check_native_runtime(body)?;
                check_native_workspace_tests(body, policy)?;
            }
            if build_evidence {
                let archive = required_script(body, "Preserve the tested native Desktop build")?;
                let windows_budget = [
                    "          - os: windows-2025",
                    "            target: x86_64-pc-windows-msvc",
                    "            binary: kvalah-ctl.exe",
                    "            execution_minutes: 90",
                ];
                require(
                    body.windows(windows_budget.len())
                        .any(|rows| rows == windows_budget)
                        && archive
                            == [
                                "set -euo pipefail",
                                "executable=kvalah-desktop",
                                r#"if [ "$RUNNER_OS" = Windows ]; then executable=kvalah-desktop.exe; fi"#,
                                r#"tar -czf "$RUST01_EVIDENCE/desktop-test-build.tar.gz" \"#,
                                r#"-C "$PWD/rust/target/release" "$executable" -C "$PWD" LICENSE LICENSE-MIT"#,
                                NATIVE_RUNTIME_RUN,
                                NATIVE_BUILD_EVIDENCE,
                                r#"> "$RUST01_EVIDENCE/desktop-test-build.json""#,
                            ],
                    "Native CI must retain the measured Windows budget and Rust build evidence",
                )?;
            }
            let msrv = named_step(body, "Native ARM64 Rust 1.89.0 build")?;
            let old_budget = [
                "          - os: macos-26",
                "            target: aarch64-apple-darwin",
                "            binary: kvalah-ctl",
                "            node_arch: arm64",
                "            execution_minutes: 70",
            ];
            let budget = if native_runtime {
                &[
                    "          - os: macos-26",
                    "            target: aarch64-apple-darwin",
                    "            binary: kvalah-ctl",
                    "            execution_minutes: 70",
                ][..]
            } else {
                &old_budget[..]
            };
            require(
                scalar(body, 4, "timeout-minutes")? == Some("${{ matrix.execution_minutes }}")
                    && body.windows(budget.len()).any(|row| row == budget)
                    && scalar(msrv, 8, "if")? == Some(
                        "${{ !cancelled() && matrix.target == 'aarch64-apple-darwin' && steps.locked_build.outcome == 'success' }}",
                    )
                    && scalar(msrv, 8, "continue-on-error")?.is_none()
                    && msrv.contains(&"            set -euo pipefail")
                    && msrv.contains(
                        &"            time cargo +1.89.0 build --workspace --locked --target-dir target/msrv",
                    )
                    && msrv.contains(
                        &"            time cargo +1.89.0 test --workspace --locked --target-dir target/msrv",
                    ),
                "ARM64 Native must keep its execution budget and both fail-closed MSRV commands",
            )
        }
        _ => Ok(()),
    }
}

pub(crate) fn verify_workflow(file: &str, content: &str, policy: QueuePolicy) -> io::Result<usize> {
    let lines: Vec<_> = content.lines().collect();
    let jobs_start = lines
        .iter()
        .position(|line| *line == "jobs:")
        .ok_or_else(|| invalid("missing workflow jobs"))?;
    let header = &lines[..jobs_start];
    check_triggers(header)?;
    if policy >= QueuePolicy::QueuedRustOffload && file == OFFLOAD {
        check_offload_triggers(header, content)?;
    }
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
        if policy >= QueuePolicy::QueuedRustParity && file == CI && job == "mlx-parity" {
            check_mlx_parity(body)?;
        }
        if policy >= QueuePolicy::QueuedRustOffload && file == OFFLOAD && job == "offload" {
            check_offload_proof(body, policy)?;
        }
        if policy >= QueuePolicy::QueuedRustPackage && file == CI && job == "mac-update" {
            check_mac_package(body)?;
        }
        if policy >= QueuePolicy::QueuedRustFusion && file == NATIVE && job == "native" {
            check_fusion_recovery(body)?;
        }
        if policy >= QueuePolicy::QueuedRustNativeParity && file == NATIVE && job == "native" {
            check_native_parity(body)?;
        }
        if policy >= QueuePolicy::QueuedRustMacArchive && file == CI {
            match job {
                "test" => check_macos_archive_test(body)?,
                "mac-update" => check_macos_archive_use(body)?,
                _ => {}
            }
        }
        if policy >= QueuePolicy::QueuedRustOffloadRouting {
            check_migrated_acceptance_entrypoints(file, job, body, policy)?;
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

/// All policies require the same checkout, names, runtimes and job count.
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
    const OFFLOAD_SOURCE: &str = include_str!("../../../../.github/workflows/offload-native.yml");

    #[test]
    fn macos_archive_policy_requires_native_tests_checker_and_report() -> io::Result<()> {
        assert_eq!(
            verify_workflow(CI, CI_SOURCE, QueuePolicy::QueuedRustMacArchive)?,
            6
        );
        for weakened in [
            CI_SOURCE.replace(
                "run: cargo +1.89.0 test --locked --manifest-path rust/Cargo.toml -p kvalah-protocol --example verify_macos_archive",
                "run: python3 -m unittest discover -s test -p 'test_mac_archive.py'",
            ),
            CI_SOURCE.replace("export KVALAH_CI_MAC_ZIP_RUST_BIN=", "export UNUSED_CHECKER="),
            CI_SOURCE.replace("test -x", "test -e"),
            CI_SOURCE.replace("            release/*-mac-arm64.verification.json", ""),
        ] {
            assert_ne!(CI_SOURCE, weakened);
            assert!(verify_workflow(CI, &weakened, QueuePolicy::QueuedRustMacArchive).is_err());
        }
        Ok(())
    }

    #[test]
    fn native_fusion_requires_the_actual_recovery_witness() -> io::Result<()> {
        assert_eq!(
            verify_workflow(NATIVE, NATIVE_SOURCE, QueuePolicy::QueuedRustFusion)?,
            7
        );
        for weakened in [
            NATIVE_SOURCE.replace(
                "--example review_drained_recovery",
                "--example accept_status",
            ),
            NATIVE_SOURCE.replace("KVALAH_RUST06_REDUCER=1", "KVALAH_RUST06_REDUCER=0"),
            NATIVE_SOURCE.replace(r#""$platform" "$architecture""#, r#""linux" "x64""#),
            NATIVE_SOURCE.replace("mixed-compute-reducer-rust.json", "unchecked.json"),
        ] {
            assert_ne!(NATIVE_SOURCE, weakened);
            assert!(verify_workflow(NATIVE, &weakened, QueuePolicy::QueuedRustFusion).is_err());
        }
        Ok(())
    }

    #[test]
    fn arm64_packaging_requires_the_native_verdict_and_both_artifacts() -> io::Result<()> {
        assert_eq!(
            verify_workflow(CI, CI_SOURCE, QueuePolicy::QueuedRustPackage)?,
            6
        );
        let packages = "      - name: Upload ARM64 test packages";
        for weakened in [
            CI_SOURCE.replace("--example macos_package_provenance", "--example unchecked"),
            CI_SOURCE.replace("rust/Cargo.lock", "rust/ui/Cargo.lock"),
            CI_SOURCE.replacen("            release/*-mac-arm64.dmg", "", 1),
            CI_SOURCE.replace(
                packages,
                &format!("{packages}\n        if: runner.os != 'macOS'"),
            ),
            CI_SOURCE.replacen("            release/macos-arm64-source.json", "", 1),
        ] {
            assert_ne!(CI_SOURCE, weakened);
            assert!(verify_workflow(CI, &weakened, QueuePolicy::QueuedRustPackage).is_err());
        }
        Ok(())
    }

    #[test]
    fn offload_requires_the_same_triggers_primary_steps_and_native_verdict() -> io::Result<()> {
        let accounting =
            OFFLOAD_SOURCE.replace(OFFLOAD_TOPOLOGY_QUALITY, OFFLOAD_TOPOLOGY_ACCOUNTING);
        let legacy = accounting
            .replace(OFFLOAD_PAIRED_RUST, OFFLOAD_PAIRED_PYTHON)
            .replace(OFFLOAD_TOPOLOGY_ACCOUNTING, OFFLOAD_TOPOLOGY_LEGACY);
        assert_eq!(
            verify_workflow(OFFLOAD, &legacy, QueuePolicy::QueuedRustOffload)?,
            3
        );
        assert_eq!(
            verify_workflow(
                OFFLOAD,
                &accounting,
                QueuePolicy::QueuedRustOffloadAccounting
            )?,
            3
        );
        assert!(
            verify_workflow(OFFLOAD, &legacy, QueuePolicy::QueuedRustOffloadAccounting).is_err()
        );
        let contracts = "      - name: Native Desktop Offload contracts and shared IPC";
        for weakened in [
            OFFLOAD_SOURCE.replacen("      - 'rust/**'", "      - 'rig/**'", 1),
            OFFLOAD_SOURCE.replacen(
                contracts,
                &format!("{contracts}\n        if: runner.os != 'macOS'"),
                1,
            ),
            OFFLOAD_SOURCE.replace("--example check_offload_gates", "--example skipped"),
            OFFLOAD_SOURCE.replace("only-binary=:all:", "only-binary=:none:"),
            OFFLOAD_SOURCE.replace("if-no-files-found: error", "if-no-files-found: warn"),
            OFFLOAD_SOURCE.replace("\"$desktop\" \"$mcp\" >", ">"),
            OFFLOAD_SOURCE.replace(OFFLOAD_PAIRED_RUST, "true"),
        ] {
            assert_ne!(OFFLOAD_SOURCE, weakened);
            assert!(
                verify_workflow(OFFLOAD, &weakened, QueuePolicy::QueuedRustQualityFixtures)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn actual_workflow_commands_use_the_same_migrated_policy() -> io::Result<()> {
        let ci = CI_SOURCE.replace("\r\n", "\n");
        let offload = OFFLOAD_SOURCE.replace("\r\n", "\n");
        let native = NATIVE_SOURCE.replace("\r\n", "\n");
        let workspace = include_str!("../../../../.github/workflows/workspace-cutover.yml")
            .replace("\r\n", "\n");
        let policy = QueuePolicy::QueuedRustQualityFixtures;
        for (file, source, count) in [
            (CI, &ci, 6),
            (NATIVE, &native, 7),
            (OFFLOAD, &offload, 3),
            (WORKSPACE, &workspace, 3),
        ] {
            assert_eq!(verify_workflow(file, source, policy)?, count);
        }
        let historical_native = native
            .replace(
                NATIVE_PRIVATE_QUALITY,
                "# Closed quality controls added later.",
            )
            .replace(
                NATIVE_PRIVATE_QUALITY_STAGE,
                "# Closed qualification added later.",
            );
        assert_eq!(
            verify_workflow(
                NATIVE,
                &historical_native,
                QueuePolicy::QueuedRustFusionShard
            )?,
            7
        );
        assert!(verify_workflow(NATIVE, &historical_native, policy).is_err());
        for (file, changed) in [
            (CI, ci.replace(CI_TOPOLOGY_QUALITY, CI_TOPOLOGY_SHARD)),
            (CI, ci.replace(FUSION_SHARD_COMMAND, "true")),
            (CI, ci.replace(FUSION_SHARD_BUILD, "true")),
            (CI, ci.replace("            fusion-shard-smoke.json\n", "")),
            (
                CI,
                ci.replace(
                    "      - name: Native Fusion shard smoke\n",
                    "      - name: Native Fusion shard smoke\n        if: false\n",
                ),
            ),
            (
                CI,
                ci.replace(UPDATE_SMOKE, "node scripts/mac-update-smoke.mjs release"),
            ),
            (
                OFFLOAD,
                offload.replace(OFFLOAD_TOPOLOGY_QUALITY, OFFLOAD_TOPOLOGY_SHARD),
            ),
            (OFFLOAD, offload.replace(OFFLOAD_ROUTING_REVIEW, "true")),
            (
                OFFLOAD,
                offload.replace(OFFLOAD_AST_LINUX_ARGUMENTS, "true"),
            ),
            (OFFLOAD, offload.replace(OFFLOAD_AST_BENCHMARK, "true")),
            (WORKSPACE, workspace.replace(STORAGE_TEST, "true")),
            (
                NATIVE,
                native.replace("execution_minutes: 90", "execution_minutes: 80"),
            ),
            (
                NATIVE,
                native.replace(NATIVE_BUILD_EVIDENCE, "node legacy-build-report.mjs"),
            ),
            (
                NATIVE,
                native.replace("execution_minutes: 70", "execution_minutes: 60"),
            ),
            (
                NATIVE,
                native.replace(
                    "time cargo +1.89.0 test --workspace --locked --target-dir target/msrv",
                    "true",
                ),
            ),
            (
                NATIVE,
                native.replace(NATIVE_RUNTIME_RUN, "node discarded-runtime-check.mjs"),
            ),
            (
                NATIVE,
                native.replace(NATIVE_PRIVATE_UI_SCORE, "# omitted private fixture split"),
            ),
            (
                NATIVE,
                native.replace(NATIVE_PRIVATE_QUALITY, "# omitted closed quality split"),
            ),
            (
                NATIVE,
                native.replace(
                    NATIVE_PRIVATE_QUALITY_STAGE,
                    r"--skip memory_evidence::quality \",
                ),
            ),
            (
                NATIVE,
                native.replace(
                    NATIVE_PRIVATE_UI_SCORE,
                    r"--skip short_campaign::tests::registered_ui \",
                ),
            ),
            (
                NATIVE,
                native.replace(
                    "      - name: Verify native architecture and candidate\n",
                    "      - name: Verify native architecture and candidate\n        if: false\n",
                ),
            ),
        ] {
            assert_ne!(
                changed,
                match file {
                    CI => &ci,
                    OFFLOAD => &offload,
                    NATIVE => &native,
                    WORKSPACE => &workspace,
                    _ => unreachable!(),
                }
                .as_str()
            );
            assert!(verify_workflow(file, &changed, policy).is_err());
        }
        Ok(())
    }

    #[test]
    fn native_fixture_replay_requires_primary_records_and_rust_verdict() -> io::Result<()> {
        assert_eq!(
            verify_workflow(NATIVE, NATIVE_SOURCE, QueuePolicy::QueuedRustNativeParity)?,
            7
        );
        let native = NATIVE_SOURCE.replace("\r\n", "\n");
        assert_eq!(
            verify_workflow(
                NATIVE,
                &native.replace('\n', "\r\n"),
                QueuePolicy::QueuedRustNativeParity
            )?,
            7
        );
        for weakened in [
            native.replace("native_parity_report", "skipped"),
            native.replace("examples/b06_summary", "examples/skipped"),
            native.replace("candidate rust/tests/fixtures/cases.json", "help"),
            native.replace(
                "      - name: Node and Rust fixture replay\n",
                "      - name: Node and Rust fixture replay\n        if: false\n",
            ),
            native.replace(
                "git diff --exit-code HEAD -- rust/Cargo.lock\n          review=",
                "review=",
            ),
        ] {
            assert_ne!(native, weakened);
            assert!(
                verify_workflow(NATIVE, &weakened, QueuePolicy::QueuedRustNativeParity).is_err()
            );
        }
        Ok(())
    }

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
