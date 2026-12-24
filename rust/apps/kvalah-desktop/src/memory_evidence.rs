//! Offline review of MT01.3 artifacts and candidate evidence collection.

pub(crate) mod build;
pub(crate) mod capture_admission;
mod capture_fragment;
mod capture_owner;
pub(crate) mod compatibility;
pub(crate) mod hosted_ci;
pub(crate) mod local_mac;
pub(crate) mod outcome;
pub(crate) mod phone_launch;
pub(crate) mod pilot_inputs;
pub(crate) mod qualification_traffic;
pub(crate) mod quality;
pub(crate) mod readmission;
pub(crate) mod stop_probe;
use kvalah_memory_lab::{
    attempt_evidence::{NativeDiagnostics, native_diagnostics},
    campaign_evidence::{self, Anchors, Inspection, Scope, Status},
    campaign_readiness::{self, SOURCES},
    ci_evidence, isolation_chain, short_campaign,
    short_pages::{PROTOCOL, Role, Selection},
    traffic_evidence::{self, Direction, ProbeAnchor},
    ui_evidence,
};
use kvalah_protocol::hash::sha256;
use kvalah_storage::Directory;
use serde::{Deserialize, Deserializer, Serialize, de};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const PEERS: [&str; 3] = ["rog", "mac", "s21"];
const DOCUMENT_LIMIT: u64 = 8 * 1024 * 1024;
pub(crate) const CAPTURE_DIAGNOSTICS_PREFIX: &str = "NATIVE-DIAGNOSTICS.prefix";
pub(crate) const FRAGMENT_RESPONSE_OBSERVATION: &str = "mt013-fragment-response-observation";
pub(crate) const CAMPAIGN_PREDICTIONS: &str = "CUDA-PREDICTIONS.json";
pub(crate) const CAPTURE_ACCEPTED_RECEIPT: &str = "ACCEPTED-RECEIPT.json";

pub(crate) fn string_map<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    struct UniqueKeys;

    impl<'de> de::Visitor<'de> for UniqueKeys {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an object with unique names and string values")
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
            let mut fields = BTreeMap::new();
            while let Some((name, value)) = input.next_entry()? {
                if fields.insert(name, value).is_some() {
                    return Err(de::Error::custom("duplicate evidence member"));
                }
            }
            Ok(fields)
        }
    }

    deserializer.deserialize_map(UniqueKeys)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Index {
    pub schema: u8,
    pub commit: String,
    pub tree: String,
    pub desktop: String,
    pub helper: String,
    #[serde(deserialize_with = "string_map")]
    pub files: BTreeMap<String, String>,
}

#[derive(Serialize)]
struct ApprovalRequest {
    schema: u8,
    index: String,
    #[serde(flatten)]
    scope: Scope,
}

#[derive(Clone, Copy)]
pub(crate) enum Operation {
    Inspect,
    Prepare,
    Verify,
}

#[derive(Serialize)]
struct Verification {
    verified: bool,
    reason: String,
}

#[derive(Serialize)]
struct PrimaryTraffic {
    verified: bool,
    reason: String,
    directions: Option<BTreeMap<Role, Direction>>,
}

#[derive(Serialize)]
struct ProviderCheck {
    checked_sha256: Option<String>,
    error: Option<String>,
    observed: Option<Direction>,
}

#[derive(PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum InputStatus {
    Missing,
    Rejected,
    PrimaryIncomplete,
    Verified,
}

#[derive(Serialize)]
struct InputCheck {
    source: &'static str,
    status: InputStatus,
    document_sha256: Option<String>,
    reasons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_action: Option<&'static str>,
}

#[derive(Serialize)]
struct InputAssessment {
    verified: usize,
    required: usize,
    sources: Vec<InputCheck>,
}

#[derive(Serialize)]
struct InspectionOutput {
    documents: Inspection,
    inputs: InputAssessment,
    unreadable: BTreeMap<String, String>,
    transcripts: BTreeMap<Role, ProviderCheck>,
    files: BTreeMap<String, String>,
    index_sha256: Option<String>,
    index_valid: bool,
    reviewable_index_inputs: bool,
    approval: Verification,
    #[serde(skip_serializing_if = "Option::is_none")]
    unsigned_request: Option<ApprovalRequest>,
    build_primary: Verification,
    traffic_primary: PrimaryTraffic,
    isolation_primary: Verification,
    quota_primary: Verification,
    ci_primary: Verification,
    compatibility_ancestry: Verification,
    compatibility_fixture: Verification,
    quality_primary: Verification,
    ui_cuda_primary: Verification,
    stop_ack_primary: Verification,
    #[serde(rename = "FULL_RUN_ALLOWED")]
    full_run_allowed: bool,
}

fn assess_inputs(
    documents: &Inspection,
    unreadable: &BTreeMap<String, String>,
    mut primary_failures: BTreeMap<&'static str, Vec<String>>,
) -> InputAssessment {
    let sources: Vec<_> = documents
        .sources
        .iter()
        .map(|document| {
            let source = document.source;
            let mut reasons = primary_failures.remove(source).unwrap_or_default();
            let status = match document.status {
                Status::Missing => {
                    if let Some(error) = unreadable.get(&format!("{source}.json")) {
                        reasons.insert(0, error.clone());
                        InputStatus::Rejected
                    } else {
                        reasons.insert(0, document.reason.clone());
                        InputStatus::Missing
                    }
                }
                Status::Invalid => {
                    reasons.insert(0, document.reason.clone());
                    InputStatus::Rejected
                }
                Status::SummaryVerified if !reasons.is_empty() => InputStatus::PrimaryIncomplete,
                Status::SummaryVerified => InputStatus::Verified,
            };
            let next_action = (status != InputStatus::Verified).then_some(match source {
                "build" => "Collect and compare the exact installed images and Cargo.lock with the independent build anchors",
                "protocol" => "Supply the original registered protocol bytes and the exact commit and tree",
                "isolation" => "Review the captured broker, receivers and CUDA process chain for this qualification",
                "traffic" => "Supply three signed provider transcripts, their independent anchors and the CUDA and settlement records",
                "quality" => "Replay the exact qualification scores against the frozen catalog and closed reference",
                "quota" => "Collect the original four-role ledgers and independently pinned quota calibration",
                "stop" => "Capture the original cancellation, trigger and release data for each registered phase",
                "ui" => "Tie the native Dioxus display and Stop observations to the authorized CUDA intervals",
                "compatibility" => "Verify the source ancestry and replay the independently pinned compatibility fixture",
                "ci" => "Review raw Hosted attempts, exact checkout, required steps and artifact receipts",
                _ => "Review the missing or rejected input for this candidate",
            });
            InputCheck {
                source,
                status,
                document_sha256: document.sha256.clone(),
                reasons,
                next_action,
            }
        })
        .collect();
    let verified = sources
        .iter()
        .filter(|check| check.status == InputStatus::Verified)
        .count();
    InputAssessment {
        verified,
        required: SOURCES.len(),
        sources,
    }
}

pub(crate) fn read_member(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let member = path
        .file_name()
        .and_then(|leaf| leaf.to_str())
        .ok_or_else(|| io::Error::other("invalid evidence anchor filename"))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Directory::open(parent)
        .and_then(|dir| dir.read(member, limit))
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "evidence anchors missing"))
}

fn write_member(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid evidence output filename",
            )
        })?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Directory::open(parent)
        .and_then(|dir| dir.create(name, bytes))
        .map_err(io::Error::other)
}

fn publish_once(directory: &Directory, name: &str, bytes: &[u8]) -> io::Result<()> {
    directory
        .create(name, bytes)
        .or_else(|error| {
            if directory.read(name, DOCUMENT_LIMIT)?.as_deref() == Some(bytes) {
                Ok(())
            } else {
                Err(error)
            }
        })
        .map_err(io::Error::other)
}

fn offline_git(repository: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "offline Git operation failed ({})",
            args.first().copied().unwrap_or_default()
        )));
    }
    Ok(output.stdout)
}

fn require_kvalah_origin(repository: &Path) -> io::Result<()> {
    let origin = offline_git(repository, &["remote", "get-url", "origin"])?;
    if matches!(
        std::str::from_utf8(&origin).ok().map(str::trim),
        Some(
            "https://github.com/AranAragan/kvalah"
                | "https://github.com/AranAragan/kvalah.git"
                | "git@github.com:AranAragan/kvalah.git"
        )
    ) {
        Ok(())
    } else {
        Err(io::Error::other(
            "local Git origin does not match the registered repository",
        ))
    }
}

pub(crate) fn stand_readiness_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let manifest = args
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected stand manifest"))?;
    if args.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unexpected stand manifest argument",
        ));
    }
    let manifest = serde_json::from_slice(&read_member(Path::new(&manifest), 65536)?)?;
    let report = short_campaign::check_configuration_manifest(&manifest);
    serde_json::to_writer(io::stdout().lock(), &report)?;
    println!();
    if !report.missing.is_empty() {
        std::process::exit(3);
    }
    Ok(())
}

fn draft_index(anchors: &Anchors, files: BTreeMap<String, String>) -> Index {
    Index {
        schema: 2,
        commit: anchors.scope.commit.clone(),
        tree: anchors.scope.tree.clone(),
        desktop: anchors.scope.desktop.clone(),
        helper: anchors.scope.helper.clone(),
        files,
    }
}

fn qualified_index(document: &[u8], anchors: &Anchors, files: &BTreeMap<String, String>) -> bool {
    serde_json::from_slice::<Index>(document).is_ok_and(|index| {
        index.schema == 2
            && index.commit == anchors.scope.commit
            && index.tree == anchors.scope.tree
            && index.desktop == anchors.scope.desktop
            && index.helper == anchors.scope.helper
            && index.files.len() == SOURCES.len() + PEERS.len()
            && index.files == *files
    })
}

pub(crate) fn registered_verifier(authority: &Directory) -> io::Result<(Vec<u8>, String)> {
    let registered = |name, limit| {
        authority
            .read(name, limit)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("registered verifier file is missing ({name})"),
                )
            })
    };
    let certificate = registered("mt013-evidence-verifier.der", 2048)?;
    let raw = registered("mt013-evidence-verifier.sha256", 66)?;
    let expected = raw
        .strip_suffix(b"\r\n")
        .or_else(|| raw.strip_suffix(b"\n"))
        .unwrap_or(&raw);
    let certificate_pin = sha256(&certificate).to_string();
    if expected != certificate_pin.as_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "registered verifier certificate differs from its authority pin",
        ));
    }
    Ok((certificate, certificate_pin))
}

fn verify_approval(
    authority: &Directory,
    anchors: &Anchors,
    index: Option<&str>,
    verifier_pin: Option<&str>,
) -> Verification {
    let (leaf, trusted_pin) = match registered_verifier(authority) {
        Ok(entry) => entry,
        Err(error) => {
            return Verification {
                verified: false,
                reason: error.to_string(),
            };
        }
    };
    if verifier_pin != Some(trusted_pin.as_str()) {
        return Verification {
            verified: false,
            reason: "missing or different independent verifier pin".into(),
        };
    }
    let Some(index) = index else {
        return Verification {
            verified: false,
            reason: "no matching evidence index".into(),
        };
    };
    let document = match authority.read(&format!("mt013-evidence-approval-{index}.json"), 8192) {
        Ok(Some(document)) => document,
        Ok(None) => {
            return Verification {
                verified: false,
                reason: "independent approval file missing".into(),
            };
        }
        Err(_) => {
            return Verification {
                verified: false,
                reason: "independent approval file unreadable".into(),
            };
        }
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|value| u64::try_from(value.as_millis()).ok());
    let signed =
        now.and_then(|time| campaign_readiness::approved_evidence(&document, &leaf, time).ok());
    let verified = signed.is_some_and(|proof| {
        proof.index == index
            && proof.commit == anchors.scope.commit
            && proof.tree == anchors.scope.tree
            && proof.desktop == anchors.scope.desktop
            && proof.helper == anchors.scope.helper
            && proof.protocol == anchors.scope.protocol
    });
    Verification {
        verified,
        reason: if verified {
            "signature and scope verified"
        } else {
            "approval signature, lifetime or scope differs"
        }
        .into(),
    }
}

pub(crate) fn provider_transcript(
    directory: &Directory,
    role: Role,
    raw: &[u8],
    anchors: &Anchors,
) -> io::Result<traffic_evidence::Transcript> {
    let name = role.name();
    let unavailable = |reason| io::Error::new(io::ErrorKind::NotFound, reason);
    let pin = anchors
        .partner_pins
        .get(name)
        .ok_or_else(|| unavailable("independent provider pin missing"))?;
    let bodies = directory.child(name, false).map_err(io::Error::other)?;
    traffic_evidence::verify_transcript(raw, pin, |digest| {
        bodies
            .read(digest, 3072)
            .map_err(io::Error::other)?
            .ok_or_else(|| unavailable("received fragment file missing"))
    })
}

pub(crate) fn primary_traffic(
    documents: &BTreeMap<String, Vec<u8>>,
    transcripts: &BTreeMap<Role, traffic_evidence::Transcript>,
    anchors: &Anchors,
    authority: &Directory,
) -> io::Result<BTreeMap<Role, Direction>> {
    let unavailable = |reason| io::Error::new(io::ErrorKind::NotFound, reason);
    let anchors_probe = anchors
        .traffic_probe
        .as_ref()
        .ok_or_else(|| unavailable("independent traffic anchors missing"))?;
    let traffic: serde_json::Value = serde_json::from_slice(
        documents
            .get("traffic")
            .ok_or_else(|| unavailable("traffic document missing"))?,
    )?;
    let build: serde_json::Value = serde_json::from_slice(
        documents
            .get("build")
            .ok_or_else(|| unavailable("build document missing"))?,
    )?;
    let build_probe: ProbeAnchor = serde_json::from_value(build["traffic_probe"].clone())?;
    if &build_probe != anchors_probe {
        return Err(io::Error::other(
            "traffic anchors differ from the anchored build",
        ));
    }
    let raw_reference = read_closed_reference(authority)?;
    let reference = short_campaign::frozen_score_reference(&raw_reference).map_err(|_| {
        io::Error::other("closed CUDA reference bytes differ from the frozen digest")
    })?;
    traffic_evidence::verify_application(
        &traffic,
        &anchors.scope.desktop,
        &anchors.partner_pins,
        anchors_probe,
        transcripts,
        &reference,
    )
}

pub(crate) fn collect_quota_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [Some(evidence), Some(anchors), Some(authority), None] =
        [args.next(), args.next(), args.next(), args.next()]
    else {
        return Err(io::Error::other(
            "expected quota evidence directory, independent anchors and closed reference directory",
        ));
    };
    let evidence = Directory::open(Path::new(&evidence)).map_err(io::Error::other)?;
    let authority = Directory::open(Path::new(&authority)).map_err(io::Error::other)?;
    let anchors: Anchors =
        serde_json::from_slice(&read_member(Path::new(&anchors), DOCUMENT_LIMIT)?)?;
    let read = |name: &str| {
        evidence
            .read(name, DOCUMENT_LIMIT)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("quota collection requires {name}"),
                )
            })
    };
    let documents = ["build", "traffic", "isolation"]
        .into_iter()
        .map(|name| Ok((name.into(), read(&format!("{name}.json"))?)))
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    let transcripts = [Role::Rog, Role::Mac, Role::S21]
        .into_iter()
        .map(|role| {
            let raw = read(&format!("{}.ndjson", role.name()))?;
            Ok((role, provider_transcript(&evidence, role, &raw, &anchors)?))
        })
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    primary_traffic(&documents, &transcripts, &anchors, &authority)?;
    primary_isolation(&evidence, &documents, &transcripts, &anchors)?;
    let raw =
        crate::ownership::lab_traffic::review::collect_primary(&evidence, &anchors, &transcripts)?;
    serde_json::to_writer(
        io::stdout().lock(),
        &serde_json::json!({
            "written":"quota.json","sha256":sha256(&raw).to_string(),"FULL_RUN_ALLOWED":false,
        }),
    )?;
    println!();
    Ok(())
}

fn read_closed_reference(authority: &Directory) -> io::Result<Vec<u8>> {
    authority
        .read("mt012-loc1-predictions.json", 512 * 1024)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "closed CUDA reference is missing from the authority",
            )
        })
}

fn verified_isolation_summary(
    evidence: &Directory,
    documents: &BTreeMap<String, Vec<u8>>,
    transcripts: &BTreeMap<Role, traffic_evidence::Transcript>,
    anchors: &Anchors,
) -> io::Result<serde_json::Value> {
    let unavailable = |reason| io::Error::new(io::ErrorKind::NotFound, reason);
    let anchor = anchors
        .isolation_probe
        .as_ref()
        .ok_or_else(|| unavailable("independent isolation anchors missing"))?;
    let traffic_anchor = anchors
        .traffic_probe
        .as_ref()
        .ok_or_else(|| unavailable("isolation requires the same anchors as primary traffic"))?;
    let load = |source: &str| -> io::Result<serde_json::Value> {
        let raw = documents.get(source).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{source} document missing"),
            )
        })?;
        Ok(serde_json::from_slice(raw)?)
    };
    let build = load("build")?;
    let build_anchor: isolation_chain::IsolationAnchor =
        serde_json::from_value(build["isolation_probe"].clone())?;
    if &build_anchor != anchor
        || anchor.broker.generation != traffic_anchor.generation
        || anchor.broker.route != traffic_anchor.route
        || anchor.broker.certificate_sha256 != traffic_anchor.broker_pin
        || anchor.broker.binary_sha256 != anchors.scope.helper
        || anchor.cuda.receipt.receipt_sha256 != traffic_anchor.accepted_sha256
        || anchor.cuda.receipt.frame_key != traffic_anchor.frame_key
        || anchor.cuda.receipt.desktop != anchors.scope.desktop
        || anchor.receivers.iter().any(|(role, receiver)| {
            anchors.partner_pins.get(role.name()) != Some(&receiver.provider_cert_sha256)
                || receiver.binary_sha256 != anchors.scope.helper
        })
    {
        return Err(io::Error::other(
            "isolation anchors differ from the build, receipt or verified provider scope",
        ));
    }
    let traffic = load("traffic")?;
    let chain = isolation_chain::verify(&traffic, transcripts, anchor, |member, limit| {
        evidence
            .read(member, limit)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing isolation primary file ({member})"),
                )
            })
    })?;
    Ok(chain.summary(&anchors.scope, anchor))
}

pub(crate) fn primary_isolation(
    evidence: &Directory,
    documents: &BTreeMap<String, Vec<u8>>,
    transcripts: &BTreeMap<Role, traffic_evidence::Transcript>,
    anchors: &Anchors,
) -> io::Result<()> {
    let expected = verified_isolation_summary(evidence, documents, transcripts, anchors)?;
    let isolation = documents
        .get("isolation")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "isolation document missing"))?;
    let isolation: serde_json::Value = serde_json::from_slice(isolation)?;
    if isolation != expected {
        return Err(io::Error::other(
            "isolation summary differs from checked processes, reads or release times",
        ));
    }
    Ok(())
}

pub(crate) fn stage_isolation_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [Some(evidence), Some(anchors), Some(authority), None] =
        [args.next(), args.next(), args.next(), args.next()]
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected evidence directory, independent anchors and closed reference directory",
        ));
    };
    let anchors: Anchors = serde_json::from_slice(&read_member(Path::new(&anchors), 128 * 1024)?)?;
    let evidence = Directory::open(Path::new(&evidence)).map_err(io::Error::other)?;
    let authority = Directory::open(Path::new(&authority)).map_err(io::Error::other)?;
    let read = |name: &str| {
        evidence
            .read(name, DOCUMENT_LIMIT)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing isolation input ({name})"),
                )
            })
    };
    let mut documents = BTreeMap::from([
        ("build".into(), read("build.json")?),
        ("traffic".into(), read("traffic.json")?),
    ]);
    let transcripts = [Role::Rog, Role::Mac, Role::S21]
        .into_iter()
        .map(|role| {
            let raw = read(&format!("{}.ndjson", role.name()))?;
            Ok((role, provider_transcript(&evidence, role, &raw, &anchors)?))
        })
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    primary_traffic(&documents, &transcripts, &anchors, &authority)?;
    let summary = verified_isolation_summary(&evidence, &documents, &transcripts, &anchors)?;
    let encoded = serde_json::to_vec_pretty(&summary)?;
    documents.insert("isolation".into(), encoded);
    let report = campaign_evidence::inspect(&anchors, &documents);
    let verified = report
        .sources
        .iter()
        .filter(|row| ["build", "traffic", "isolation"].contains(&row.source))
        .all(|row| row.status == campaign_evidence::Status::SummaryVerified);
    if !verified {
        return Err(io::Error::other(
            "candidate build, traffic or isolation summary has invalid scope",
        ));
    }
    let bytes = &documents["isolation"];
    evidence
        .create("isolation.json", bytes)
        .map_err(io::Error::other)?;
    serde_json::to_writer(
        io::stdout().lock(),
        &serde_json::json!({
            "isolation_sha256":sha256(bytes).to_string(),"protected_processes":5
        }),
    )?;
    println!();
    Ok(())
}

fn hosted_log(dir: &Directory, id: u64) -> io::Result<Vec<u8>> {
    dir.read(&format!("{id}.log"), 64 * 1024 * 1024)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing CI log for job {id}"),
            )
        })
}

pub(crate) fn primary_ui_cuda(
    evidence: &Directory,
    authority: &Directory,
    documents: &BTreeMap<String, Vec<u8>>,
    anchors: &Anchors,
) -> io::Result<()> {
    let missing = |reason| io::Error::new(io::ErrorKind::NotFound, reason);
    let expected = anchors
        .ui_work
        .as_ref()
        .ok_or_else(|| missing("independent UI CUDA anchors missing"))?;
    let build: serde_json::Value = serde_json::from_slice(
        documents
            .get("build")
            .ok_or_else(|| missing("build document missing"))?,
    )?;
    let declared: ui_evidence::work::WorkAnchor = serde_json::from_value(build["ui_work"].clone())?;
    if &declared != expected || expected.cuda.desktop != anchors.scope.desktop {
        return Err(io::Error::other(
            "UI CUDA anchors differ from the admitted build",
        ));
    }
    let ui = serde_json::from_slice(
        documents
            .get("ui")
            .ok_or_else(|| missing("UI document missing"))?,
    )?;
    let read = |name, limit| {
        evidence
            .read(name, limit)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing UI qualification primary file ({name})"),
                )
            })
    };
    let receipt = read("ui-cuda-accepted.json", 512 * 1024)?;
    let catalog = read(
        kvalah_memory_lab::ui_qualification::CATALOG_FILE,
        128 * 1024,
    )?;
    ui_evidence::work::verify(&receipt, &ui, expected)?;
    let display = read("ui-window-trace.json", 256 * 1024)?;
    ui_evidence::display::verify(&display, &ui, expected)?;
    let stop = expected
        .stop
        .as_ref()
        .ok_or_else(|| missing("independent Dioxus Stop anchor missing"))?;
    if expected
        .display
        .as_ref()
        .is_none_or(|display| display.observer_sha256 != stop.observer_sha256)
    {
        return Err(io::Error::other(
            "Dioxus scoring and Stop evidence use different observer builds",
        ));
    }
    let stop_capture = evidence.child("ui-stop", false).map_err(io::Error::other)?;
    ui_evidence::stopped::verify(stop, &ui, |name| {
        stop_capture
            .read(name, 16 * 1024)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("Dioxus Stop primary file missing ({name})"),
                )
            })
    })?;
    short_campaign::verify_qualification_scores(
        &receipt,
        &expected.cuda,
        &read_closed_reference(authority)?,
        Some(&catalog),
    )?;
    Ok(())
}

fn hosted_artifact_inventory(dir: &Directory, run: u64) -> io::Result<Vec<u8>> {
    dir.read(&format!("{run}.json"), DOCUMENT_LIMIT)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing GitHub artifact inventory for run {run}"),
            )
        })
}

pub(crate) fn primary_ci(
    evidence: &Directory,
    raw: Option<&[u8]>,
    scope: &Scope,
) -> io::Result<()> {
    let raw = raw.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "CI document missing"))?;
    let document: serde_json::Value = serde_json::from_slice(raw)?;
    if document["primary"].is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "CI primary evidence inventory missing",
        ));
    }
    let anchors: ci_evidence::Anchors = serde_json::from_value(document["primary"].clone())?;
    if !anchors.repository.eq_ignore_ascii_case("AranAragan/kvalah") || anchors.pr == 0 {
        return Err(io::Error::other(
            "CI primary inventory describes another repository or an invalid PR",
        ));
    }
    if (anchors.commit.as_str(), anchors.tree.as_str())
        != (scope.commit.as_str(), scope.tree.as_str())
    {
        return Err(io::Error::other(
            "CI primary inventory describes another checkout",
        ));
    }
    let read = |member| {
        evidence
            .read(member, DOCUMENT_LIMIT)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing CI primary file ({member})"),
                )
            })
    };
    let ledger = read("ci-ledger.json")?;
    let checkout = read("ci-checkouts.json")?;
    let report = ci_evidence::audit(&ledger, &checkout, &anchors)?;
    ci_evidence::require_complete(&report, &document["jobs"])?;
    let workflow_sources = evidence
        .read(ci_evidence::sources::MEMBER, DOCUMENT_LIMIT)
        .map_err(io::Error::other)?;
    let workflows = ci_evidence::verify_sources(&report, &anchors, workflow_sources.as_deref())?;
    let logs = evidence.child("ci-logs", false).map_err(io::Error::other)?;
    let verified =
        ci_evidence::verify_job_logs(&report, workflows.as_ref(), |id| hosted_log(&logs, id))?;
    let pins = anchors.artifact_inventories.as_deref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "independent CI artifact inventory pins missing",
        )
    })?;
    let artifacts = evidence
        .child("ci-artifacts", false)
        .map_err(io::Error::other)?;
    ci_evidence::artifacts::verify(&report, &verified, pins, |run| {
        hosted_artifact_inventory(&artifacts, run)
    })?;
    Ok(())
}

fn inspect(
    evidence: &Directory,
    authority: &Directory,
    anchors: &Anchors,
    verifier_pin: Option<&str>,
) -> InspectionOutput {
    let mut documents = BTreeMap::new();
    let mut unreadable = BTreeMap::new();
    let mut raw_transcripts = BTreeMap::new();
    let mut files = BTreeMap::new();
    for (name, extension) in SOURCES
        .into_iter()
        .map(|source| (source, "json"))
        .chain(PEERS.into_iter().map(|peer| (peer, "ndjson")))
    {
        let member = format!("{name}.{extension}");
        match evidence.read(&member, DOCUMENT_LIMIT) {
            Ok(Some(bytes)) => {
                let digest = sha256(&bytes).to_string();
                files.insert(name.into(), digest.clone());
                if extension == "json" {
                    documents.insert(name.into(), bytes);
                } else {
                    raw_transcripts.insert(name, (digest, bytes));
                }
            }
            Ok(None) => (),
            Err(error) => {
                unreadable.insert(member, error.to_string());
            }
        }
    }
    let index = match evidence.read("INDEX.json", 16 * 1024) {
        Ok(value) => value,
        Err(error) => {
            unreadable.insert("INDEX.json".into(), error.to_string());
            None
        }
    };
    let index_sha256 = index.as_ref().map(|bytes| sha256(bytes).to_string());
    let index_valid = index
        .as_ref()
        .is_some_and(|raw| qualified_index(raw, anchors, &files));
    let approved_index = index_sha256.as_deref().filter(|_| index_valid);
    let approval = verify_approval(authority, anchors, approved_index, verifier_pin);
    let mut checked = BTreeMap::new();
    let transcripts: BTreeMap<Role, ProviderCheck> = [Role::Rog, Role::Mac, Role::S21]
        .into_iter()
        .map(|role| {
            let Some((digest, bytes)) = raw_transcripts.get(role.name()) else {
                let error = unreadable
                    .get(&format!("{}.ndjson", role.name()))
                    .cloned()
                    .unwrap_or_else(|| "signed provider transcript missing".into());
                return (
                    role,
                    ProviderCheck {
                        checked_sha256: None,
                        error: Some(error),
                        observed: None,
                    },
                );
            };
            let (error, observed) = match provider_transcript(evidence, role, bytes, anchors) {
                Ok(transcript) => {
                    let observed = transcript.direction();
                    checked.insert(role, transcript);
                    (None, Some(observed))
                }
                Err(error) => (Some(error.to_string()), None),
            };
            (
                role,
                ProviderCheck {
                    checked_sha256: Some(digest.clone()),
                    error,
                    observed,
                },
            )
        })
        .collect();
    let traffic_primary = match primary_traffic(&documents, &checked, anchors, authority) {
        Ok(directions) => PrimaryTraffic {
            verified: true,
            reason: "signed reads, CUDA consumption and settlement verified".into(),
            directions: Some(directions),
        },
        Err(error) => PrimaryTraffic {
            verified: false,
            reason: error.to_string(),
            directions: None,
        },
    };
    let build_primary =
        match build::verify(evidence, documents.get("build").map(Vec::as_slice), anchors) {
            Ok(()) => Verification {
                verified: true,
                reason:
                    "original build images and committed Cargo.lock linked to the independent pins"
                        .into(),
            },
            Err(error) => Verification {
                verified: false,
                reason: error.to_string(),
            },
        };
    let isolation_primary = match primary_isolation(evidence, &documents, &checked, anchors) {
        Ok(()) => Verification {
            verified: true,
            reason: "five isolated process identities, fragment reads and empty Jobs verified"
                .into(),
        },
        Err(error) => Verification {
            verified: false,
            reason: error.to_string(),
        },
    };
    let quota_primary = match crate::ownership::lab_traffic::review::primary(
        evidence, &documents, anchors, &checked,
    ) {
        Ok(()) => Verification {
            verified: true,
            reason: "calibration and all four primary ledgers match the authorized short transfer"
                .into(),
        },
        Err(error) => Verification {
            verified: false,
            reason: error.to_string(),
        },
    };
    let ci_primary = match primary_ci(
        evidence,
        documents.get("ci").map(Vec::as_slice),
        &anchors.scope,
    ) {
        Ok(()) => Verification {
            verified: true,
            reason: "required Hosted CI steps, checkout logs and artifact receipts verified".into(),
        },
        Err(error) => Verification {
            verified: false,
            reason: error.to_string(),
        },
    };
    let compatibility_ancestry = match compatibility::primary(
        evidence,
        documents.get("compatibility").map(Vec::as_slice),
        &anchors.scope,
    ) {
        Ok(()) => Verification {
            verified: true,
            reason: "candidate ancestry reaches both registered baseline revisions and trees"
                .into(),
        },
        Err(error) => Verification {
            verified: false,
            reason: error.to_string(),
        },
    };
    let compatibility_fixture = match compatibility::primary_fixture(
        evidence,
        documents.get("compatibility").map(Vec::as_slice),
        anchors.compatibility_fragment_sha256.as_deref(),
    ) {
        Ok(()) => Verification {
            verified: true,
            reason: "closed fragment store, retry and corruption replay verified".into(),
        },
        Err(error) => Verification {
            verified: false,
            reason: error.to_string(),
        },
    };
    let quality_primary = match quality::primary(evidence, authority, &documents, anchors) {
        Ok(()) => Verification {
            verified: true,
            reason: "signed CUDA [0], four closed values and original archived controls verified"
                .into(),
        },
        Err(error) => Verification {
            verified: false,
            reason: error.to_string(),
        },
    };
    let ui_cuda_primary = match primary_ui_cuda(evidence, authority, &documents, anchors) {
        Ok(()) => Verification {
            verified: true,
            reason: "signed CUDA intervals and closed scores match the registered UI run".into(),
        },
        Err(error) => Verification {
            verified: false,
            reason: error.to_string(),
        },
    };
    let stop_ack_primary = match stop_probe::primary_acknowledgements(evidence, &documents, anchors)
    {
        Ok(()) => Verification {
            verified: true,
            reason: "five original Stop ACKs and phase observations match their scope".into(),
        },
        Err(error) => Verification {
            verified: false,
            reason: error.to_string(),
        },
    };
    let documents = campaign_evidence::inspect(anchors, &documents);
    let mut failures = BTreeMap::<_, Vec<_>>::new();
    for (source, check) in [
        ("build", &build_primary),
        ("isolation", &isolation_primary),
        ("quota", &quota_primary),
        ("ci", &ci_primary),
        ("compatibility", &compatibility_ancestry),
        ("compatibility", &compatibility_fixture),
        ("quality", &quality_primary),
        ("ui", &ui_cuda_primary),
        ("stop", &stop_ack_primary),
    ] {
        if !check.verified {
            failures
                .entry(source)
                .or_default()
                .push(check.reason.clone());
        }
    }
    for (role, provider) in &transcripts {
        if let Some(error) = &provider.error {
            failures
                .entry("traffic")
                .or_default()
                .push(format!("{}: {error}", role.name()));
        }
    }
    if !traffic_primary.verified {
        failures
            .entry("traffic")
            .or_default()
            .push(traffic_primary.reason.clone());
    }
    let inputs = assess_inputs(&documents, &unreadable, failures);
    let reviewable_index_inputs = inputs.verified == inputs.required;
    InspectionOutput {
        documents,
        inputs,
        unreadable,
        transcripts,
        files,
        index_sha256,
        index_valid,
        reviewable_index_inputs,
        approval,
        unsigned_request: None,
        build_primary,
        traffic_primary,
        isolation_primary,
        quota_primary,
        ci_primary,
        compatibility_ancestry,
        compatibility_fixture,
        quality_primary,
        ui_cuda_primary,
        stop_ack_primary,
        full_run_allowed: false,
    }
}

fn prepare(
    evidence: &Directory,
    authority: &Directory,
    anchors: &Anchors,
    verifier_pin: Option<&str>,
    mut report: InspectionOutput,
) -> io::Result<InspectionOutput> {
    if report.reviewable_index_inputs
        && report.index_sha256.is_none()
        && !report.unreadable.contains_key("INDEX.json")
    {
        let index = draft_index(anchors, report.files);
        let bytes = serde_json::to_vec_pretty(&index)?;
        let publication = evidence
            .create("INDEX.json", &bytes)
            .map_err(io::Error::other);
        report = inspect(evidence, authority, anchors, verifier_pin);
        if !report.index_valid {
            publication?;
        }
    }
    if report.reviewable_index_inputs
        && report.index_valid
        && let Some(index) = &report.index_sha256
    {
        report.unsigned_request = Some(ApprovalRequest {
            schema: 2,
            index: index.clone(),
            scope: anchors.scope.clone(),
        });
    }
    Ok(report)
}

pub(crate) fn cli(
    operation: Operation,
    mut args: impl Iterator<Item = OsString>,
) -> io::Result<()> {
    let (Some(evidence), Some(anchors), Some(authority)) = (args.next(), args.next(), args.next())
    else {
        return Err(io::Error::other(
            "expected evidence directory, independent anchors, authority directory and optional verifier pin",
        ));
    };
    let verifier_pin = args
        .next()
        .map(|argument| {
            argument
                .into_string()
                .map_err(|_| io::Error::other("invalid verifier pin"))
        })
        .transpose()?;
    if args.next().is_some() {
        return Err(io::Error::other("unexpected evidence inspection argument"));
    }
    let evidence = Directory::open(Path::new(&evidence)).map_err(io::Error::other)?;
    let authority = Directory::open(Path::new(&authority)).map_err(io::Error::other)?;
    let anchors = serde_json::from_slice(&read_member(Path::new(&anchors), 64 * 1024)?)?;
    let verifier_pin = verifier_pin.as_deref();
    let mut report = inspect(&evidence, &authority, &anchors, verifier_pin);
    if matches!(operation, Operation::Prepare) {
        report = prepare(&evidence, &authority, &anchors, verifier_pin, report)?;
    }
    serde_json::to_writer_pretty(&mut io::stdout().lock(), &report)?;
    println!();
    match operation {
        Operation::Prepare if report.unsigned_request.is_none() => Err(io::Error::other(
            "campaign evidence cannot form an independently reviewable index",
        )),
        Operation::Verify
            if !(report.reviewable_index_inputs
                && report.index_valid
                && report.approval.verified) =>
        {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "campaign evidence is not verified",
            ))
        }
        _ => Ok(()),
    }
}

pub(crate) fn hosted_ci_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(ledger), Some(checkout), Some(anchors)) = (args.next(), args.next(), args.next())
    else {
        return Err(io::Error::other(
            "expected CI ledger, checkout observations, anchors and optional log directory, artifact directory and workflow proof",
        ));
    };
    let logs = args.next();
    let artifacts = args.next();
    let workflow = args.next();
    if args.next().is_some() {
        return Err(io::Error::other("unexpected CI evidence argument"));
    }
    let ledger = read_member(Path::new(&ledger), DOCUMENT_LIMIT)?;
    let checkout = read_member(Path::new(&checkout), DOCUMENT_LIMIT)?;
    let anchors: ci_evidence::Anchors =
        serde_json::from_slice(&read_member(Path::new(&anchors), 16 * 1024)?)?;
    if artifacts.is_some() != anchors.artifact_inventories.is_some() {
        return Err(io::Error::other(
            "CI artifact inventories require both external pins and a raw directory",
        ));
    }
    let report = ci_evidence::audit(&ledger, &checkout, &anchors)?;
    let workflow = workflow
        .map(|path| read_member(Path::new(&path), DOCUMENT_LIMIT))
        .transpose()?;
    let workflow_review = ci_evidence::verify_sources(&report, &anchors, workflow.as_deref())?;
    if let Some(logs) = logs {
        let logs = Directory::open(Path::new(&logs)).map_err(io::Error::other)?;
        let verified = ci_evidence::verify_job_logs(&report, workflow_review.as_ref(), |id| {
            hosted_log(&logs, id)
        })?;
        let mut output = serde_json::json!({
            "audit": report, "job_logs_verified": verified.jobs_verified, "log_checks": verified
        });
        if let Some(workflows) = workflow_review {
            output["workflow_sources"] = serde_json::to_value(workflows)?;
        }
        if let Some((artifacts, pins)) = artifacts.zip(anchors.artifact_inventories.as_deref()) {
            let directory = Directory::open(Path::new(&artifacts)).map_err(io::Error::other)?;
            output["artifact_checks"] = serde_json::to_value(ci_evidence::artifacts::verify(
                &report,
                &verified,
                pins,
                |run| hosted_artifact_inventory(&directory, run),
            )?)?;
        }
        serde_json::to_writer_pretty(&mut io::stdout().lock(), &output)?;
    } else {
        serde_json::to_writer_pretty(&mut io::stdout().lock(), &report)?;
    }
    println!();
    Ok(())
}

pub(crate) fn wire_cli(quota: bool, mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(outcome), Some(expected)) = (args.next(), args.next()) else {
        return Err(io::Error::other(
            "expected Android wire outcome and independently pinned anchors",
        ));
    };
    if args.next().is_some() {
        return Err(io::Error::other("unexpected Android outcome argument"));
    }
    let outcome = read_member(Path::new(&outcome), 32 * 1024)?;
    let expected = read_member(Path::new(&expected), 16 * 1024)?;
    let mut stdout = io::stdout().lock();
    if quota {
        let expected = serde_json::from_slice(&expected)?;
        let report = kvalah_memory_lab::verify_android_quota(&outcome, &expected)?;
        serde_json::to_writer_pretty(&mut stdout, &report)?;
    } else {
        let outcome = serde_json::from_slice(&outcome)?;
        let expected = serde_json::from_slice(&expected)?;
        let report = kvalah_memory_lab::android_wire::verify(&outcome, &expected)?;
        serde_json::to_writer_pretty(&mut stdout, &report)?;
    }
    drop(stdout);
    println!();
    Ok(())
}

pub(crate) fn cuda_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(receipt), Some(expected)) = (args.next(), args.next()) else {
        return Err(io::Error::other(
            "expected accepted CUDA receipt and independent anchors",
        ));
    };
    if args.next().is_some() {
        return Err(io::Error::other("unexpected CUDA observation argument"));
    }
    let receipt = read_member(Path::new(&receipt), 512 * 1024)?;
    let expected = serde_json::from_slice(&read_member(Path::new(&expected), 16 * 1024)?)?;
    let report =
        kvalah_memory_lab::short_campaign::verify_cuda_receipt_denials(&receipt, &expected)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

pub(crate) fn ui_qualification_cli(
    stage: bool,
    mut args: impl Iterator<Item = OsString>,
) -> io::Result<()> {
    let paths: Vec<_> = args.by_ref().take(7).collect();
    let [
        registration,
        pin,
        frozen,
        bank,
        catalog,
        reference,
        fragments,
    ] = paths.as_slice()
    else {
        return Err(io::Error::other(
            "expected UI addendum, external SHA-256, frozen rows, bank, catalog, reference and fragments directory",
        ));
    };
    let pin = pin
        .to_str()
        .ok_or_else(|| io::Error::other("invalid UI addendum pin"))?;
    let output = args.next();
    if args.next().is_some() || output.is_some() != stage {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "UI staging requires one new output directory",
        ));
    }
    if stage && pin != kvalah_memory_lab::ui_qualification::REGISTERED_ADDENDUM {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "UI input staging requires the registered addendum",
        ));
    }
    let registration = read_member(Path::new(registration), 64 * 1024)?;
    let frozen = read_member(Path::new(frozen), DOCUMENT_LIMIT)?;
    let bank = read_member(Path::new(bank), 512 * 1024)?;
    let catalog = read_member(Path::new(catalog), 64 * 1024)?;
    let reference = read_member(Path::new(reference), 512 * 1024)?;
    let fragments = Directory::open(Path::new(fragments)).map_err(io::Error::other)?;
    let prepared = kvalah_memory_lab::ui_qualification::prepare(
        &registration,
        pin,
        &frozen,
        &bank,
        &catalog,
        &reference,
        |digest| {
            fragments
                .read(digest, 3072)
                .map_err(io::Error::other)?
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "registered UI fragment missing")
                })
        },
    )?;
    if let Some(output) = output {
        stage_ui_inputs(Path::new(&output), &registration, &prepared)?;
    }
    serde_json::to_writer_pretty(io::stdout().lock(), &prepared)?;
    println!();
    Ok(())
}

fn stage_ui_inputs(
    path: &Path,
    registration: &[u8],
    prepared: &kvalah_memory_lab::ui_qualification::Preparation,
) -> io::Result<()> {
    let name = path
        .file_name()
        .and_then(|file| file.to_str())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid UI evidence directory name",
            )
        })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = Directory::open(parent).map_err(io::Error::other)?;
    parent.create_directory(name).map_err(io::Error::other)?;
    let output = parent.child(name, false).map_err(io::Error::other)?;
    let mut inventory = BTreeMap::new();
    let mut record = |member: &str, bytes: &[u8]| -> io::Result<()> {
        output.create(member, bytes).map_err(io::Error::other)?;
        inventory.insert(member.to_owned(), sha256(bytes).to_string());
        Ok(())
    };
    record("rows.json", &prepared.inputs.rows)?;
    record("ui-registration.json", registration)?;
    record(
        kvalah_memory_lab::ui_qualification::CATALOG_FILE,
        &prepared.inputs.scoped_catalog,
    )?;
    for (&role, reads) in &prepared.inputs.ordered_reads {
        record(
            &format!("{}-reads.json", role.name()),
            &serde_json::to_vec(reads)?,
        )?;
    }
    let manifest = serde_json::to_vec_pretty(&serde_json::json!({
        "schema": 1,
        "kind": "mt013-ui-qualification-inputs",
        "files": inventory,
        "plan": prepared,
        "physical": "NOT_RUN",
    }))?;
    output
        .create("INPUTS.json", &manifest)
        .map_err(io::Error::other)
}

pub(crate) fn cuda_supervisor_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(diagnostics), Some(receipt), Some(anchors)) = (args.next(), args.next(), args.next())
    else {
        return Err(io::Error::other(
            "expected CUDA launcher diagnostics, accepted receipt and external anchors",
        ));
    };
    if args.next().is_some() {
        return Err(io::Error::other(
            "unexpected CUDA launcher verification argument",
        ));
    }
    let diagnostics = read_member(Path::new(&diagnostics), DOCUMENT_LIMIT)?;
    let receipt = read_member(Path::new(&receipt), 512 * 1024)?;
    let anchors = serde_json::from_slice(&read_member(Path::new(&anchors), 16 * 1024)?)?;
    let observation =
        kvalah_memory_lab::cuda_evidence::verify_archived(&diagnostics, &receipt, &anchors)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &observation)?;
    println!();
    Ok(())
}

pub(crate) fn quality_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(receipt), Some(expected), Some(reference)) = (args.next(), args.next(), args.next())
    else {
        return Err(io::Error::other(
            "expected accepted CUDA receipt, independent anchors, closed reference and optional frozen page catalog",
        ));
    };
    let catalog = args.next();
    if args.next().is_some() {
        return Err(io::Error::other("unexpected score verification argument"));
    }
    let receipt = read_member(Path::new(&receipt), 512 * 1024)?;
    let expected = serde_json::from_slice(&read_member(Path::new(&expected), 16 * 1024)?)?;
    let reference = read_member(Path::new(&reference), 512 * 1024)?;
    let catalog = catalog
        .map(|path| read_member(Path::new(&path), 128 * 1024))
        .transpose()?;
    let result = short_campaign::verify_qualification_scores(
        &receipt,
        &expected,
        &reference,
        catalog.as_deref(),
    )?;
    serde_json::to_writer_pretty(io::stdout().lock(), &result)?;
    println!();
    Ok(())
}

pub(crate) fn campaign_scores_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [
        Some(receipt),
        Some(anchors),
        Some(reference),
        Some(catalog),
        Some(predictions),
        None,
    ] = [
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
    ]
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected full accepted receipt, external CUDA anchors, frozen reference, page catalog and original predictions",
        ));
    };
    let receipt = read_member(Path::new(&receipt), 512 * 1024)?;
    let anchors = serde_json::from_slice(&read_member(Path::new(&anchors), 16 * 1024)?)?;
    let reference = read_member(Path::new(&reference), 512 * 1024)?;
    let catalog = read_member(Path::new(&catalog), 64 * 1024)?;
    let predictions = read_member(Path::new(&predictions), 65_536)?;
    let report = short_campaign::verify_campaign_scores(
        &receipt,
        &anchors,
        &reference,
        &catalog,
        &predictions,
    )?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

pub(crate) fn ui_timing_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(receipt), Some(expected)) = (args.next(), args.next()) else {
        return Err(io::Error::other(
            "expected accepted CUDA receipt and independent anchors",
        ));
    };
    if args.next().is_some() {
        return Err(io::Error::other("unexpected UI timing argument"));
    }
    let receipt = read_member(Path::new(&receipt), 512 * 1024)?;
    let expected = serde_json::from_slice(&read_member(Path::new(&expected), 16 * 1024)?)?;
    let bound = short_campaign::verify_ui_timing_bound(&receipt, &expected)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &bound)?;
    println!();
    Ok(())
}

pub(crate) fn presentation_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(csv), Some(anchors)) = (args.next(), args.next()) else {
        return Err(io::Error::other(
            "expected a scoped PresentMon CSV and external presentation anchors",
        ));
    };
    if args.next().is_some() {
        return Err(io::Error::other(
            "unexpected UI presentation evidence argument",
        ));
    }
    let raw = read_member(Path::new(&csv), DOCUMENT_LIMIT)?;
    let anchors = serde_json::from_slice(&read_member(Path::new(&anchors), 16 * 1024)?)?;
    let report = kvalah_memory_lab::ui_evidence::presentation::review(&raw, &anchors)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

pub(crate) fn wire_plan_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(protocol), Some(rows), Some(bank), Some(catalog)) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        return Err(io::Error::other(
            "expected protocol, frozen rows, bank and page catalog",
        ));
    };
    if args.next().is_some() {
        return Err(io::Error::other("unexpected campaign wire plan argument"));
    }
    let protocol = read_member(Path::new(&protocol), 512 * 1024)?;
    let rows = read_member(Path::new(&rows), 1024 * 1024)?;
    let bank = read_member(Path::new(&bank), 512 * 1024)?;
    let catalog = read_member(Path::new(&catalog), 64 * 1024)?;
    let projected =
        kvalah_memory_lab::campaign_pairs::forecast_wire(&protocol, &rows, &bank, &catalog)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &projected)?;
    println!();
    Ok(())
}

pub(crate) fn ui_calibration_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let [Some(report), Some(events), Some(anchors), None] =
        [args.next(), args.next(), args.next(), args.next()]
    else {
        return Err(io::Error::other(
            "expected Dioxus calibration report, event stream and external anchors",
        ));
    };
    let report = read_member(Path::new(&report), 4096)?;
    let events = read_member(Path::new(&events), 64 * 1024)?;
    let anchors = serde_json::from_slice(&read_member(Path::new(&anchors), 4096)?)?;
    let reviewed = ui_evidence::calibration::review(&report, &events, &anchors)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &reviewed)?;
    println!();
    Ok(())
}

pub(crate) fn pairs_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(measurements), Some(expected_digest)) = (args.next(), args.next()) else {
        return Err(io::Error::other(
            "expected independently verified measurements and their SHA-256",
        ));
    };
    if args.next().is_some() {
        return Err(io::Error::other("unexpected campaign comparison argument"));
    }
    let bytes = read_member(Path::new(&measurements), 4 * 1024 * 1024)?;
    if expected_digest.to_str() != Some(sha256(&bytes).to_string().as_str()) {
        return Err(io::Error::other(
            "comparison data differs from independent SHA-256",
        ));
    }
    let measured = serde_json::from_slice(&bytes)?;
    let report = kvalah_memory_lab::campaign_pairs::assess(measured)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

pub(crate) fn campaign_traffic_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(capture), Some(anchors), None) = (args.next(), args.next(), args.next()) else {
        return Err(io::Error::other(
            "expected native full-arm capture and independent traffic anchors",
        ));
    };
    let capture = Directory::open(Path::new(&capture)).map_err(io::Error::other)?;
    let anchors = serde_json::from_slice(&read_member(Path::new(&anchors), 16 * 1024)?)?;
    let report = traffic_evidence::full_arm::review(&anchors, |name, limit| {
        let raw = if let Some((role, member)) = name.split_once('/') {
            capture
                .child(role, false)
                .and_then(|child| child.read(member, limit))
        } else {
            capture.read(name, limit)
        }
        .map_err(io::Error::other)?;
        raw.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing native full-arm evidence ({name})"),
            )
        })
    })?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PhoneLaunchAnchors {
    issued_sha256: String,
    listener_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureAnchors {
    request_sha256: String,
    supervisor_sha256: Option<String>,
    accepted_sha256: Option<String>,
    phone_launch: Option<PhoneLaunchAnchors>,
    owner_stages: Option<capture_owner::Anchors>,
    transfer_admission_sha256: Option<String>,
    transfer_release_sha256: Option<String>,
}

#[derive(Serialize)]
struct CaptureInspection {
    generation: String,
    request_sha256: String,
    supervisor_verified: bool,
    #[serde(skip)]
    supervisor_success: Option<bool>,
    #[serde(skip)]
    supervisor_sha256: Option<String>,
    #[serde(skip)]
    diagnostics_sha256: Option<String>,
    local_job_empty: Option<bool>,
    protected_work_started: Option<bool>,
    full_run_started: Option<bool>,
    protected_cuda_spawn_observed: Option<bool>,
    native_terminal_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    phone_listener_observed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_observation: Option<capture_owner::Observation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_diagnostics: Option<NativeDiagnostics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transfer_admission: Option<capture_admission::Observation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transfer_release_qpc_ns: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    fragment_responses: BTreeMap<String, capture_fragment::Trace>,
    #[serde(skip)]
    fragment_responses_incomplete: bool,
}

impl CaptureInspection {
    fn record_dispatch(&mut self, diagnostics: &[u8], complete: bool, campaign: bool) {
        let mut pending = BTreeSet::new();
        let mut io_observed = self.protected_work_started == Some(true);
        let mut spawn = self.protected_cuda_spawn_observed == Some(true);
        let mut incomplete = !complete;
        let mut response_incomplete =
            !complete || (!diagnostics.is_empty() && !diagnostics.ends_with(b"\n"));
        for line in diagnostics
            .split(|&byte| byte == b'\n')
            .filter(|line| line.trim_ascii_start().starts_with(b"{"))
        {
            let Ok(event) = serde_json::from_slice::<serde_json::Value>(line) else {
                incomplete = true;
                response_incomplete = true;
                continue;
            };
            if event["generation"] != self.generation {
                continue;
            }
            let run = event["run"].as_str().filter(|run| !run.is_empty());
            if event["event"] == FRAGMENT_RESPONSE_OBSERVATION {
                match capture_fragment::record(
                    &mut self.fragment_responses,
                    &event,
                    &self.generation,
                    line,
                ) {
                    Ok(flushed) => io_observed |= flushed,
                    Err(_) => {
                        incomplete = true;
                        response_incomplete = true;
                    }
                }
            } else if event["fragment_tcp_attempt"] == 1 {
                incomplete |= run.is_none_or(|run| !pending.insert(run.to_owned()));
            } else if event["fragment_tcp_connected"].is_boolean()
                || event["fragment_tcp_failed"] == true
            {
                if event["elapsed_ms"].as_u64().is_some()
                    && run.is_some_and(|run| pending.remove(run))
                {
                    // A measured TCP failure still proves the invocation reached product I/O.
                    io_observed = true;
                } else {
                    incomplete = true;
                }
            }
            spawn |= event["event"] == "mt013-cuda-supervisor-spawned"
                && event["pid"].as_u64().is_some_and(|pid| pid > 0);
        }
        self.protected_cuda_spawn_observed = if spawn || !incomplete {
            Some(spawn)
        } else {
            None
        };
        self.protected_work_started = if io_observed || spawn {
            Some(true)
        } else if !incomplete && pending.is_empty() {
            Some(false)
        } else {
            None
        };
        self.full_run_started = self
            .protected_work_started
            .map(|started| campaign && started);
        self.fragment_responses_incomplete = response_incomplete;
    }
}

fn capture_phone_observation(
    capture: &Directory,
    anchor: Option<&PhoneLaunchAnchors>,
    campaign: bool,
    generation: &str,
    request: &serde_json::Value,
) -> io::Result<Option<u64>> {
    let read = |name| {
        capture
            .read(name, phone_launch::RECORD_LIMIT)
            .map_err(io::Error::other)
    };
    match (
        anchor,
        read(phone_launch::ISSUED)?,
        read(phone_launch::LISTENER)?,
    ) {
        (None, None, None) => Ok(None),
        (Some(anchor), Some(issued), Some(listener))
            if campaign
                && sha256(&issued).to_string() == anchor.issued_sha256
                && sha256(&listener).to_string() == anchor.listener_sha256 =>
        {
            let route = request["binding"]["route"].as_str().unwrap_or_default();
            let observed =
                phone_launch::verify(&issued, &listener, generation, route)?.observed_ms();
            if request["requested_unix_ms"]
                .as_u64()
                .is_none_or(|time| time < observed)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "S21 listener observation postdates the protected launch request",
                ));
            }
            Ok(Some(observed))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected both externally anchored S21 records for the same native campaign",
        )),
    }
}

fn load_capture_request(capture: &Directory, expected: &str) -> io::Result<serde_json::Value> {
    let invalid = |reason| io::Error::new(io::ErrorKind::InvalidData, reason);
    let request = capture
        .read("LAUNCH-REQUEST.json", 8192)
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("native launch request is absent"))?;
    if sha256(&request).to_string() != expected {
        return Err(invalid(
            "native launch request differs from its external anchor",
        ));
    }
    let request: serde_json::Value = serde_json::from_slice(&request)?;
    if request["event"] != "protected_launch_requested" {
        return Err(invalid(
            "native capture does not describe a protected launch request",
        ));
    }
    Ok(request)
}

fn inspect_capture(
    capture: &Directory,
    anchors: &CaptureAnchors,
    accepted: Option<&[u8]>,
) -> io::Result<CaptureInspection> {
    let invalid = |reason| io::Error::new(io::ErrorKind::InvalidData, reason);
    let read = |name, limit| capture.read(name, limit).map_err(io::Error::other);
    let request = load_capture_request(capture, &anchors.request_sha256)?;
    let binding = &request["binding"];
    let generation = binding["generation"]
        .as_str()
        .filter(|raw| {
            raw.parse::<u64>()
                .is_ok_and(|value| value > 0 && value.to_string() == *raw)
        })
        .ok_or_else(|| invalid("native capture generation is invalid"))?;
    let selection: Selection = serde_json::from_value(binding["selection"].clone())
        .map_err(|_| invalid("native capture does not describe a frozen selection"))?;
    let ui_qualification = selection == Selection::ScoreUiQualificationV1;
    if ui_qualification
        && (binding["input"] != selection.input() || binding["protocol"] != PROTOCOL)
    {
        return Err(invalid(
            "native capture describes a different UI qualification",
        ));
    }
    let indices = selection.indices();
    let campaign = selection.is_campaign();
    let phone_listener_observed_ms = capture_phone_observation(
        capture,
        anchors.phone_launch.as_ref(),
        campaign,
        generation,
        &request,
    )?;
    let owner_observation = anchors
        .owner_stages
        .as_ref()
        .map(|pins| capture_owner::review(capture, generation, &anchors.request_sha256, pins))
        .transpose()?;
    let owner_drained = owner_observation
        .as_ref()
        .is_some_and(|observed| observed.quiescent_qpc_ns.is_some());
    let transfer_admission = anchors
        .transfer_admission_sha256
        .as_deref()
        .map(|pin| capture_admission::review(capture, binding, &anchors.request_sha256, pin))
        .transpose()?;
    let transfer_release_qpc_ns = anchors
        .transfer_release_sha256
        .as_deref()
        .map(|release_pin| {
            let (admitted, pin) = transfer_admission
                .as_ref()
                .zip(anchors.transfer_admission_sha256.as_deref())
                .ok_or_else(|| {
                    invalid("transfer release requires an independently pinned admission")
                })?;
            let at =
                capture_admission::review_release(capture, generation, admitted, pin, release_pin)?;
            Ok::<_, io::Error>(at.to_string())
        })
        .transpose()?;
    if owner_observation
        .as_ref()
        .zip(transfer_admission.as_ref())
        .is_some_and(|(owner, transfer)| owner.root_pid != transfer.root_pid)
    {
        return Err(invalid(
            "native transfer admission belongs to another process",
        ));
    }

    let mut result = CaptureInspection {
        generation: generation.into(),
        request_sha256: anchors.request_sha256.clone(),
        supervisor_verified: false,
        supervisor_success: None,
        supervisor_sha256: None,
        diagnostics_sha256: None,
        local_job_empty: owner_drained.then_some(true),
        protected_work_started: None,
        full_run_started: None,
        protected_cuda_spawn_observed: None,
        native_terminal_verified: false,
        phone_listener_observed_ms,
        owner_observation,
        native_diagnostics: None,
        transfer_admission,
        transfer_release_qpc_ns,
        fragment_responses: BTreeMap::new(),
        fragment_responses_incomplete: true,
    };
    let Some(supervisor_pin) = &anchors.supervisor_sha256 else {
        if accepted.is_some() || anchors.accepted_sha256.is_some() {
            return Err(invalid(
                "cannot verify acceptance without an anchored supervisor observation",
            ));
        }
        return Ok(result);
    };
    let supervisor = read("SUPERVISOR.json", 8192)?
        .ok_or_else(|| invalid("anchored native supervisor observation is missing"))?;
    if sha256(&supervisor).to_string() != *supervisor_pin {
        return Err(invalid(
            "native supervisor observation differs from its external anchor",
        ));
    }
    let supervisor: serde_json::Value = serde_json::from_slice(&supervisor)?;
    if supervisor["event"] != "protected_supervisor_observation"
        || supervisor["generation"] != generation
        || supervisor
            .get("request_sha256")
            .is_some_and(|request| request.as_str() != Some(anchors.request_sha256.as_str()))
    {
        return Err(invalid(
            "native supervisor observation describes another attempt",
        ));
    }
    let observed = &supervisor["observation"];
    if result.owner_observation.as_ref().is_some_and(|owner| {
        observed["success"]
            .as_bool()
            .is_some_and(|success| owner.exit_success != success)
            || (owner_drained && observed["job_empty"] == false)
    }) {
        return Err(invalid(
            "native owner milestones contradict the supervisor outcome",
        ));
    }
    result.supervisor_verified = true;
    result.supervisor_success = observed["success"].as_bool();
    result.supervisor_sha256 = Some(supervisor_pin.clone());
    let stream = |name, witness: &serde_json::Value| -> io::Result<Vec<u8>> {
        let raw =
            read(name, DOCUMENT_LIMIT)?.ok_or_else(|| invalid("native capture stream missing"))?;
        if witness["sha256"] != sha256(&raw).to_string() || witness["bytes"] != raw.len() {
            return Err(invalid(
                "native capture stream differs from its recorded bytes",
            ));
        }
        Ok(raw)
    };
    if observed["job_empty"] != true {
        if accepted.is_some() || anchors.accepted_sha256.is_some() {
            return Err(invalid(
                "cannot verify acceptance while the local Job outcome is unknown",
            ));
        }
        if !observed["diagnostics_prefix"].is_null() {
            let prefix = stream(CAPTURE_DIAGNOSTICS_PREFIX, &observed["diagnostics_prefix"])?;
            if !prefix.ends_with(b"\n") {
                return Err(invalid("native diagnostics prefix is not record-aligned"));
            }
            result.native_diagnostics =
                native_diagnostics(&prefix, CAPTURE_DIAGNOSTICS_PREFIX, generation);
            result.record_dispatch(&prefix, false, campaign);
        }
        return Ok(result);
    }
    result.local_job_empty = Some(true);
    let frames = stream("NATIVE-FRAMES.ndjson", &observed["signed_frames"])?;
    let diagnostics = stream("NATIVE-DIAGNOSTICS.log", &observed["diagnostics"])?;
    result.diagnostics_sha256 = observed["diagnostics"]["sha256"]
        .as_str()
        .map(str::to_owned);
    if !observed["cuda_launcher"].is_null() {
        stream("CUDA-LAUNCHER-DIAGNOSTICS.log", &observed["cuda_launcher"])?;
    }
    let predictions = if observed["cuda_predictions"].is_null() {
        None
    } else {
        let raw = stream(CAMPAIGN_PREDICTIONS, &observed["cuda_predictions"])?;
        Some(sha256(&raw).to_string())
    };
    result.native_diagnostics =
        native_diagnostics(&diagnostics, "NATIVE-DIAGNOSTICS.log", generation);
    result.record_dispatch(&diagnostics, true, campaign);
    let (raw, pin) = match (accepted, anchors.accepted_sha256.as_deref()) {
        (Some(raw), Some(pin)) => (raw, pin),
        (None, None) => return Ok(result),
        _ => {
            return Err(invalid(
                "expected both the accepted receipt and its external anchor",
            ));
        }
    };
    if result.native_diagnostics.is_some() {
        return Err(invalid(
            "accepted receipt conflicts with native diagnostic failure records",
        ));
    }
    if result.protected_cuda_spawn_observed != Some(true)
        || observed["success"] != true
        || sha256(raw).to_string() != pin
    {
        return Err(invalid(
            "accepted receipt differs from its anchor or the observed launch",
        ));
    }
    let accepted: serde_json::Value = serde_json::from_slice(raw)?;
    if accepted["binding"] != *binding
        || accepted["format"] != short_campaign::receipt_format(selection, true)
        || accepted["accepted_at"]
            .as_u64()
            .is_none_or(|time| time == 0)
    {
        return Err(invalid("accepted receipt belongs to another launch"));
    }
    let rows: short_campaign::ScoredRows = serde_json::from_value(accepted["scored"].clone())?;
    let captured = std::str::from_utf8(&frames)
        .map_err(io::Error::other)?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    if rows.rows.len() != indices.len()
        || rows.terminal["steps"] != indices.len()
        || rows.terminal["pid"] != rows.pid
        || rows.terminal["frozen"] != true
        || rows.frames != captured
    {
        return Err(invalid(
            "signed frame capture is incomplete or differs from the accepted receipt",
        ));
    }
    rows.verify_frames()?;
    if campaign
        && predictions
            .as_ref()
            .is_none_or(|digest| rows.terminal["outputs"]["predictions.json"] != *digest)
    {
        return Err(invalid(
            "full CUDA terminal differs from the captured prediction file",
        ));
    }
    if ui_qualification
        && !rows
            .rows
            .iter()
            .zip(indices)
            .enumerate()
            .all(|(ordinal, (row, index))| row["row"] == ordinal && row["source_index"] == *index)
    {
        return Err(invalid(
            "signed score rows differ from the registered UI selection",
        ));
    }
    result.native_terminal_verified = true;
    Ok(result)
}

pub(crate) fn capture_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(profile), Some(anchors)) = (args.next(), args.next()) else {
        return Err(io::Error::other(
            "expected native capture directory, external anchors and optional accepted receipt",
        ));
    };
    let supplied = args
        .next()
        .map(|path| read_member(Path::new(&path), 512 * 1024))
        .transpose()?;
    if args.next().is_some() {
        return Err(io::Error::other("unexpected native capture argument"));
    }
    let capture = Directory::open(Path::new(&profile)).map_err(io::Error::other)?;
    let anchors: CaptureAnchors =
        serde_json::from_slice(&read_member(Path::new(&anchors), 16 * 1024)?)?;
    let accepted = match supplied {
        None if anchors.accepted_sha256.is_some() => capture
            .read(CAPTURE_ACCEPTED_RECEIPT, 512 * 1024)
            .map_err(io::Error::other)?,
        supplied => supplied,
    };
    let report = inspect_capture(&capture, &anchors, accepted.as_deref())?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

pub(crate) fn replay_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    use kvalah_memory_lab::attempt_evidence::{ArchivedAttempt, replay};
    let Some(attempt) = args.next() else {
        return Err(io::Error::other(
            "expected an archived warm attempt directory",
        ));
    };
    if args.next().is_some() {
        return Err(io::Error::other("unexpected archived attempt argument"));
    }
    let attempt = Directory::open(Path::new(&attempt)).map_err(io::Error::other)?;
    let read = |name, interval| attempt.read(name, interval).map_err(io::Error::other);
    let execution = read("EXECUTION.json", 1 << 20)?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "archived terminal record missing")
    })?;
    let launcher = read("EXECUTION-STARTED.json", 4096)?;
    let frames = read("profile-frames.ndjson", DOCUMENT_LIMIT)?;
    let diagnostic = read("profile-diagnostic.log", DOCUMENT_LIMIT)?;
    let accepted = read("accepted-primary.json", 512 << 10)?;
    let report = replay(ArchivedAttempt {
        execution: &execution,
        launcher_marker: launcher.as_deref(),
        frames: frames.as_deref(),
        diagnostic: diagnostic.as_deref(),
        accepted: accepted.as_deref(),
    })?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intake_anchors() -> Anchors {
        Anchors {
            scope: Scope {
                commit: "1".repeat(40),
                tree: "2".repeat(40),
                desktop: "3".repeat(64),
                helper: "4".repeat(64),
                protocol: campaign_readiness::PROTOCOL_DOCUMENT.into(),
            },
            apk: "5".repeat(64),
            android_native: "6".repeat(64),
            cargo_lock: "7".repeat(64),
            peer_binaries: PEERS
                .into_iter()
                .map(|role| (role.into(), "8".repeat(64)))
                .collect(),
            partner_pins: PEERS
                .into_iter()
                .zip(['a', 'b', 'c'])
                .map(|(role, digit)| (role.into(), digit.to_string().repeat(64)))
                .collect(),
            traffic_probe: None,
            isolation_probe: None,
            ui_work: None,
            stop_acknowledgements: None,
            quality_probe: None,
            compatibility_fragment_sha256: None,
        }
    }

    #[test]
    fn campaign_index_bindings_cover_every_document_and_provider() -> io::Result<()> {
        let anchors = intake_anchors();
        let files: BTreeMap<_, _> = SOURCES
            .into_iter()
            .chain(PEERS)
            .map(|name| (name.to_owned(), sha256(name.as_bytes()).to_string()))
            .collect();
        let index = serde_json::to_vec(&draft_index(&anchors, files.clone()))?;
        assert!(qualified_index(&index, &anchors, &files));

        for name in files.keys() {
            let mut missing = files.clone();
            missing.remove(name);
            let incomplete = serde_json::to_vec(&draft_index(&anchors, missing.clone()))?;
            assert!(!qualified_index(&incomplete, &anchors, &files), "{name}");
            assert!(!qualified_index(&index, &anchors, &missing), "{name}");
            assert!(!qualified_index(&incomplete, &anchors, &missing), "{name}");

            let mut replaced = files.clone();
            replaced.insert(name.clone(), sha256(b"replacement member").to_string());
            assert!(!qualified_index(&index, &anchors, &replaced), "{name}");
        }
        let indexed: serde_json::Value = serde_json::from_slice(&index)?;
        for (field, value) in [
            ("schema", serde_json::json!(1)),
            ("commit", serde_json::json!("b".repeat(40))),
            ("tree", serde_json::json!("c".repeat(40))),
            ("desktop", serde_json::json!("d".repeat(64))),
            ("helper", serde_json::json!("e".repeat(64))),
        ] {
            let mut foreign = indexed.clone();
            foreign[field] = value;
            assert!(
                !qualified_index(&serde_json::to_vec(&foreign)?, &anchors, &files),
                "{field}"
            );
        }
        assert!(!qualified_index(b"{", &anchors, &files));
        Ok(())
    }

    #[test]
    fn incomplete_intake_cannot_create_or_replace_an_index() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let evidence = Directory::open(home.path()).map_err(io::Error::other)?;
        let anchors = intake_anchors();
        let first = inspect(&evidence, &evidence, &anchors, None);
        let blocked = prepare(&evidence, &evidence, &anchors, None, first)?;
        assert_eq!(blocked.documents.verified_summaries, 0);
        assert_eq!(blocked.documents.sources.len(), 10);
        assert_eq!(blocked.inputs.verified, 0);
        assert_eq!(blocked.inputs.required, 10);
        assert!(
            blocked
                .inputs
                .sources
                .iter()
                .all(|input| input.status == InputStatus::Missing)
        );
        let traffic = blocked
            .inputs
            .sources
            .iter()
            .find(|input| input.source == "traffic")
            .unwrap();
        assert!(PEERS.iter().all(|role| {
            traffic
                .reasons
                .iter()
                .any(|reason| reason == &format!("{role}: signed provider transcript missing"))
        }));
        assert!(!blocked.isolation_primary.verified);
        assert!(!blocked.quota_primary.verified);
        assert!(!blocked.ui_cuda_primary.verified);
        assert!(!blocked.stop_ack_primary.verified);
        assert!(!blocked.compatibility_ancestry.verified);
        assert!(!blocked.compatibility_fixture.verified);
        assert_eq!(
            blocked.ui_cuda_primary.reason,
            "independent UI CUDA anchors missing"
        );
        assert_eq!(
            blocked.isolation_primary.reason,
            "independent isolation anchors missing"
        );
        assert!(!blocked.full_run_allowed && blocked.unsigned_request.is_none());
        assert!(!home.path().join("INDEX.json").exists());

        let quota = serde_json::to_vec(&serde_json::json!({
            "scope":anchors.scope,
            "samples":[
                {"event":"forward-roll","before":60,"after":60,"bound":200,
                 "open_before":60,"open_after":60,"day_before":7,"day_after":8},
                {"event":"backward-day","before":60,"after":60,"bound":200,"denied_bytes":0},
                {"event":"restart","before":60,"after":60,"bound":200},
                {"event":"lot-rejected","before":60,"after":60,"bound":200,"denied_bytes":0},
                {"event":"duplicate-receipt","before":60,"after":60,"bound":200},
            ]
        }))?;
        evidence
            .create("quota.json", &quota)
            .map_err(io::Error::other)?;
        let summary = inspect(&evidence, &evidence, &anchors, None);
        assert_eq!(summary.documents.verified_summaries, 1);
        assert_eq!(summary.inputs.verified, 0);
        let quota = summary
            .inputs
            .sources
            .iter()
            .find(|input| input.source == "quota")
            .unwrap();
        assert!(quota.status == InputStatus::PrimaryIncomplete);
        assert_eq!(quota.reasons, [summary.quota_primary.reason.as_str()]);
        assert!(!summary.quota_primary.verified && !summary.reviewable_index_inputs);
        assert_eq!(
            summary.quota_primary.reason,
            "quota document lacks the primary ledger and calibration pins"
        );

        let original = b"prior incomplete index";
        evidence
            .create("INDEX.json", original)
            .map_err(io::Error::other)?;
        let previous = inspect(&evidence, &evidence, &anchors, None);
        let retried = prepare(&evidence, &evidence, &anchors, None, previous)?;
        assert!(!retried.index_valid && retried.unsigned_request.is_none());
        assert_eq!(std::fs::read(home.path().join("INDEX.json"))?, original);
        Ok(())
    }

    #[test]
    fn missing_capture_and_tampered_native_output_are_never_treated_as_completed() -> io::Result<()>
    {
        use serde_json::json;
        let temp = tempfile::tempdir()?;
        let capture = Directory::open(temp.path()).map_err(io::Error::other)?;
        let create = |name, raw| capture.create(name, raw).map_err(io::Error::other);
        let req = serde_json::to_vec(&json!({
            "event":"protected_launch_requested",
            "binding":{"generation":"1","selection":"score-four"},
        }))?;
        create("LAUNCH-REQUEST.json", &req)?;
        let mut anchors = CaptureAnchors {
            request_sha256: sha256(&req).to_string(),
            supervisor_sha256: None,
            accepted_sha256: None,
            phone_launch: None,
            owner_stages: None,
            transfer_admission_sha256: None,
            transfer_release_sha256: None,
        };
        assert!(
            inspect_capture(&capture, &anchors, None)?
                .full_run_started
                .is_none()
        );
        let diagnostics = b"{\"generation\":\"1\",\"run\":\"probe\",\"fragment_tcp_attempt\":1}\n\
                            {\"generation\":\"1\",\"run\":\"probe\",\"elapsed_ms\":3,\"fragment_tcp_failed\":true}\n";
        let signed = b"";
        let supervisor = serde_json::to_vec(&json!({
            "event":"protected_supervisor_observation", "generation":"1",
            "observation":{
                "job_empty":true, "success":false,
                "signed_frames":{"bytes":0,"sha256":sha256(signed).to_string()},
                "diagnostics":{"bytes":diagnostics.len(),"sha256":sha256(diagnostics).to_string()},
            },
        }))?;
        create("SUPERVISOR.json", &supervisor)?;
        create("NATIVE-FRAMES.ndjson", signed)?;
        create("NATIVE-DIAGNOSTICS.log", diagnostics)?;
        anchors.supervisor_sha256 = Some(sha256(&supervisor).to_string());
        let result = inspect_capture(&capture, &anchors, None)?;
        assert_eq!(result.full_run_started, Some(true));
        assert!(!result.native_terminal_verified);
        capture
            .replace("NATIVE-DIAGNOSTICS.log", b"unconfirmed")
            .map_err(io::Error::other)?;
        assert!(inspect_capture(&capture, &anchors, None).is_err());
        Ok(())
    }

    #[test]
    fn dispatch_observation_survives_an_unconfirmed_job() -> io::Result<()> {
        use serde_json::json;
        let temp = tempfile::tempdir()?;
        let capture = Directory::open(temp.path()).map_err(io::Error::other)?;
        let req = serde_json::to_vec(&json!({
            "event":"protected_launch_requested",
            "binding":{"generation":"1","selection":"score-four"},
        }))?;
        capture
            .create("LAUNCH-REQUEST.json", &req)
            .map_err(io::Error::other)?;
        let intent = br#"{"generation":"1","run":"fixture","fragment_tcp_attempt":1}
"#;
        let confirmed =
            br#"{"generation":"1","run":"fixture","fragment_tcp_failed":true,"elapsed_ms":3001}
"#;
        let stale =
            br#"{"generation":"2","run":"fixture","fragment_tcp_connected":true,"elapsed_ms":1}
"#;
        let failures = br#"{"event":"mt013-failure","generation":"1","role":"msi","pid":102,"sequence":0,"mono_ns":"20","phase":"gpu_observation","code":"gpu_refresh_deadline"}
{"event":"mt013-failure","generation":"1","role":"msi","pid":102,"sequence":1,"mono_ns":"40","phase":"release","code":"cleanup_failed"}
{"event":"mt013-failure","generation":"2","role":"msi","pid":102,"sequence":2,"mono_ns":"41","phase":"terminal","code":"stage_refused"}
"#;
        let torn = br#"{"generation":"1","event":"mt013-cuda-supervisor-spawned","pid":102"#;
        let mut result = CaptureInspection {
            generation: "1".into(),
            request_sha256: sha256(&req).to_string(),
            supervisor_verified: false,
            supervisor_success: None,
            supervisor_sha256: None,
            diagnostics_sha256: None,
            local_job_empty: None,
            protected_work_started: None,
            full_run_started: None,
            protected_cuda_spawn_observed: None,
            native_terminal_verified: false,
            phone_listener_observed_ms: None,
            owner_observation: None,
            native_diagnostics: None,
            transfer_admission: None,
            transfer_release_qpc_ns: None,
            fragment_responses: BTreeMap::new(),
            fragment_responses_incomplete: true,
        };
        result.record_dispatch(&[intent.as_slice(), stale.as_slice()].concat(), true, true);
        assert_eq!(result.full_run_started, None);
        result.record_dispatch(torn, true, true);
        assert_eq!(result.full_run_started, None);
        result.record_dispatch(b"", true, true);
        assert_eq!(result.full_run_started, Some(false));

        let prefix = &[intent.as_slice(), confirmed.as_slice(), failures.as_slice()].concat();
        let supervisor = serde_json::to_vec(&json!({
            "event":"protected_supervisor_observation","generation":"1",
            "observation":{"job_empty":null,"success":null,"diagnostics_prefix":{
                "bytes":prefix.len(),"sha256":sha256(prefix).to_string()
            }},
        }))?;
        capture
            .create("SUPERVISOR.json", &supervisor)
            .map_err(io::Error::other)?;
        capture
            .create(CAPTURE_DIAGNOSTICS_PREFIX, prefix)
            .map_err(io::Error::other)?;
        let anchors = CaptureAnchors {
            request_sha256: sha256(&req).to_string(),
            supervisor_sha256: Some(sha256(&supervisor).to_string()),
            accepted_sha256: None,
            phone_launch: None,
            owner_stages: None,
            transfer_admission_sha256: None,
            transfer_release_sha256: None,
        };
        let observed = inspect_capture(&capture, &anchors, None)?;
        assert_eq!(observed.protected_work_started, Some(true));
        assert_eq!(observed.full_run_started, Some(true));
        assert_eq!(observed.local_job_empty, None);
        assert_eq!(observed.protected_cuda_spawn_observed, None);
        assert!(!observed.native_terminal_verified);
        let diagnostic = serde_json::to_value(observed)?["native_diagnostics"].clone();
        assert_eq!(diagnostic["first_failure"]["code"], "gpu_refresh_deadline");
        assert_eq!(
            diagnostic["first_failure"]["evidence"]["file"],
            CAPTURE_DIAGNOSTICS_PREFIX
        );
        assert_eq!(diagnostic["first_failure"]["evidence"]["line"], 3);
        assert_eq!(diagnostic["other_failures"][0]["code"], "cleanup_failed");
        assert_eq!(diagnostic["conflicting_records"], 1);
        assert!(inspect_capture(&capture, &anchors, Some(b"unconfirmed")).is_err());
        capture
            .replace(CAPTURE_DIAGNOSTICS_PREFIX, intent)
            .map_err(io::Error::other)?;
        assert!(inspect_capture(&capture, &anchors, None).is_err());
        Ok(())
    }

    #[test]
    fn authenticated_fragment_dispatch_survives_a_missing_tcp_result() -> io::Result<()> {
        use serde_json::json;

        let temp = tempfile::tempdir()?;
        let capture = Directory::open(temp.path()).map_err(io::Error::other)?;
        let request = serde_json::to_vec(&json!({
            "event":"protected_launch_requested",
            "binding":{"generation":"1","selection":Selection::ScoreFour},
        }))?;
        capture
            .create("LAUNCH-REQUEST.json", &request)
            .map_err(io::Error::other)?;
        let mut record = json!({
            "event":"mt013-fragment-response-observation", "provider":"rog",
            "generation":"1", "run":"read-run", "supervisor_received_qpc_ns":210,
            "observation":{"fragment_response_progress":"authenticated_request_flushed",
                "generation":"1", "run":"read-run", "pid":27,
                "sequence":0, "application_bytes":0, "qpc_ns":200},
        });
        let review = |event: &serde_json::Value| -> io::Result<CaptureInspection> {
            let mut prefix = serde_json::to_vec(event)?;
            prefix.push(b'\n');
            let supervisor = serde_json::to_vec(&json!({
                "event":"protected_supervisor_observation","generation":"1",
                "observation":{"job_empty":null,"diagnostics_prefix":{
                    "bytes":prefix.len(), "sha256":sha256(&prefix).to_string(),
                }},
            }))?;
            capture
                .replace("SUPERVISOR.json", &supervisor)
                .map_err(io::Error::other)?;
            capture
                .replace(CAPTURE_DIAGNOSTICS_PREFIX, &prefix)
                .map_err(io::Error::other)?;
            inspect_capture(
                &capture,
                &CaptureAnchors {
                    request_sha256: sha256(&request).to_string(),
                    supervisor_sha256: Some(sha256(&supervisor).to_string()),
                    accepted_sha256: None,
                    phone_launch: None,
                    owner_stages: None,
                    transfer_admission_sha256: None,
                    transfer_release_sha256: None,
                },
                None,
            )
        };
        let mut observed = review(&record)?;
        assert_eq!(observed.full_run_started, Some(true));
        assert_eq!(observed.local_job_empty, None);
        observed.record_dispatch(b"", false, true);
        assert_eq!(observed.full_run_started, Some(true));
        for (key, value) in [
            ("generation", json!("2")),
            ("run", json!("other-run")),
            ("pid", json!(0)),
            ("application_bytes", json!(3)),
            ("qpc_ns", json!(211)),
        ] {
            let previous = record["observation"][key].clone();
            record["observation"][key] = value;
            assert_eq!(review(&record)?.full_run_started, None, "{key}");
            record["observation"][key] = previous;
        }
        Ok(())
    }

    #[test]
    fn archived_phone_listener_is_bound_and_does_not_claim_msi_dispatch() -> io::Result<()> {
        use serde_json::json;

        let temp = tempfile::tempdir()?;
        let capture = Directory::open(temp.path()).map_err(io::Error::other)?;
        let create = |name, raw| capture.create(name, raw).map_err(io::Error::other);
        let route = "d".repeat(64);
        let request = serde_json::to_vec(&json!({
            "event":"protected_launch_requested", "requested_unix_ms":201,
            "binding":{"generation":"1", "selection":Selection::ScoreFour, "route":route},
        }))?;
        create("LAUNCH-REQUEST.json", &request)?;
        let sources = phone_launch::test_records(&route)?;
        let mut anchors = CaptureAnchors {
            request_sha256: sha256(&request).to_string(),
            supervisor_sha256: None,
            accepted_sha256: None,
            phone_launch: Some(PhoneLaunchAnchors {
                issued_sha256: sha256(&sources.issued).to_string(),
                listener_sha256: sha256(&sources.listener).to_string(),
            }),
            owner_stages: None,
            transfer_admission_sha256: None,
            transfer_release_sha256: None,
        };
        create(phone_launch::ISSUED, &sources.issued)?;
        assert!(inspect_capture(&capture, &anchors, None).is_err());
        create(phone_launch::LISTENER, &sources.listener)?;
        let report = inspect_capture(&capture, &anchors, None)?;
        assert_eq!(report.phone_listener_observed_ms, Some(200));
        assert_eq!(report.full_run_started, None);
        assert!(!report.native_terminal_verified);
        anchors.phone_launch = None;
        assert!(inspect_capture(&capture, &anchors, None).is_err());
        Ok(())
    }

    #[test]
    fn owner_drain_survives_an_unconfirmed_supervisor_without_inventing_release() -> io::Result<()>
    {
        use serde_json::json;

        let temp = tempfile::tempdir()?;
        let capture = Directory::open(temp.path()).map_err(io::Error::other)?;
        let request = serde_json::to_vec(&json!({
            "event":"protected_launch_requested",
            "binding":{"generation":"1","selection":Selection::ScoreShort},
        }))?;
        capture
            .create("LAUNCH-REQUEST.json", &request)
            .map_err(io::Error::other)?;
        let supervisor = serde_json::to_vec(&json!({
            "event":"protected_supervisor_observation", "generation":"1",
            "observation":{"job_empty":null, "success":null},
        }))?;
        capture
            .create("SUPERVISOR.json", &supervisor)
            .map_err(io::Error::other)?;
        let request_pin = sha256(&request).to_string();
        let milestone =
            |name, owner: Option<u64>, exit: Option<bool>, at, request| -> io::Result<String> {
                let raw = serde_json::to_vec(&json!({
                    "schema":1, "stage":name, "generation":"1", "root_pid":19,
                    "request_sha256":request,
                    "owner_generation":owner, "exit_success":exit, "qpc_ns":at,
                }))?;
                capture
                    .replace(&format!("owner-{name}.json"), &raw)
                    .map_err(io::Error::other)?;
                Ok(sha256(&raw).to_string())
            };
        let mut anchors = CaptureAnchors {
            request_sha256: request_pin.clone(),
            supervisor_sha256: Some(sha256(&supervisor).to_string()),
            accepted_sha256: None,
            phone_launch: None,
            owner_stages: Some(capture_owner::Anchors {
                terminal_sha256: milestone("terminal", None, Some(false), "200", &request_pin)?,
                quiescent_sha256: Some(milestone("quiescent", None, None, "250", &request_pin)?),
                settled_sha256: None,
                release_sha256: None,
            }),
            transfer_admission_sha256: None,
            transfer_release_sha256: None,
        };
        let report = inspect_capture(&capture, &anchors, None)?;
        assert_eq!(report.local_job_empty, Some(true));
        assert!(!report.native_terminal_verified);
        assert!(serde_json::to_value(report)?["owner_observation"]["release_qpc_ns"].is_null());

        anchors.owner_stages.as_mut().unwrap().release_sha256 =
            Some(milestone("release", Some(11), None, "300", &request_pin)?);
        assert!(inspect_capture(&capture, &anchors, None).is_err());
        anchors.owner_stages.as_mut().unwrap().settled_sha256 =
            Some(milestone("settled", Some(11), None, "275", &request_pin)?);
        let report = serde_json::to_value(inspect_capture(&capture, &anchors, None)?)?;
        assert_eq!(report["owner_observation"]["release_qpc_ns"], "300");
        for (owner, at) in [(12, "300"), (11, "260")] {
            anchors.owner_stages.as_mut().unwrap().release_sha256 =
                Some(milestone("release", Some(owner), None, at, &request_pin)?);
            assert!(inspect_capture(&capture, &anchors, None).is_err());
        }
        let other_request = "b".repeat(64);
        anchors.owner_stages.as_mut().unwrap().release_sha256 =
            Some(milestone("release", Some(11), None, "300", &other_request)?);
        assert!(inspect_capture(&capture, &anchors, None).is_err());
        Ok(())
    }

    #[test]
    fn native_capture_verifies_registered_ui_receipt_without_counting_a_campaign() -> io::Result<()>
    {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use ring::signature::{Ed25519KeyPair, KeyPair};
        use serde_json::json;

        let temp = tempfile::tempdir()?;
        let capture = Directory::open(temp.path()).map_err(io::Error::other)?;
        let create = |name, raw| capture.create(name, raw).map_err(io::Error::other);
        let selection = Selection::ScoreUiQualificationV1;
        let binding = json!({
            "generation":"1", "selection":selection, "input":selection.input(), "protocol":PROTOCOL,
        });
        let request = serde_json::to_vec(&json!({
            "event":"protected_launch_requested", "binding":binding,
        }))?;
        create("LAUNCH-REQUEST.json", &request)?;

        let signer = Ed25519KeyPair::from_seed_unchecked(&[5; 32]).expect("valid test-only seed");
        let sign = |seq, data: serde_json::Value| -> io::Result<_> {
            let raw = serde_json::to_vec(&json!({
                "session":"fixture", "payload":{"seq":seq, "role":"evaluate", "data":data},
            }))?;
            Ok(json!({
                "key":STANDARD.encode(signer.public_key().as_ref()),
                "receipt":STANDARD.encode(&raw),
                "signature":STANDARD.encode(signer.sign(&raw).as_ref()),
            }))
        };
        let rows: Vec<_> = selection
            .indices()
            .iter()
            .enumerate()
            .map(|(ordinal, index)| json!({"row":ordinal,"source_index":index}))
            .collect();
        let terminal = json!({"steps":rows.len(), "pid":102, "frozen":true});
        let mut frames = vec![sign(
            0,
            json!({"index":0, "pid":102, "data":{"container":true}}),
        )?];
        for (index, row) in rows.iter().enumerate() {
            frames.push(sign(
                index + 1,
                json!({"index":index+1, "pid":102, "data":row}),
            )?);
        }
        frames.push(sign(rows.len() + 1, json!({"terminal":terminal}))?);
        let mut raw_frames = Vec::new();
        for frame in &frames {
            serde_json::to_writer(&mut raw_frames, frame)?;
            raw_frames.push(b'\n');
        }
        let diagnostics =
            b"{\"generation\":\"1\",\"event\":\"mt013-cuda-supervisor-spawned\",\"pid\":102}\n";
        let witness =
            |bytes: &[u8]| json!({"bytes":bytes.len(),"sha256":sha256(bytes).to_string()});
        let supervisor = serde_json::to_vec(&json!({
            "event":"protected_supervisor_observation", "generation":"1",
            "observation":{"job_empty":true, "success":true,
                "signed_frames":witness(&raw_frames), "diagnostics":witness(diagnostics)},
        }))?;
        create("SUPERVISOR.json", &supervisor)?;
        create("NATIVE-FRAMES.ndjson", &raw_frames)?;
        create("NATIVE-DIAGNOSTICS.log", diagnostics)?;

        let mut receipt = json!({
            "binding":binding, "format":short_campaign::receipt_format(selection, true),
            "accepted_at":1, "scored":{
                "session":"fixture", "pid":102, "rows":rows, "terminal":terminal, "frames":frames,
            },
        });
        let raw = serde_json::to_vec(&receipt)?;
        let mut anchors = CaptureAnchors {
            request_sha256: sha256(&request).to_string(),
            supervisor_sha256: Some(sha256(&supervisor).to_string()),
            accepted_sha256: Some(sha256(&raw).to_string()),
            phone_launch: None,
            owner_stages: None,
            transfer_admission_sha256: None,
            transfer_release_sha256: None,
        };
        let observed = inspect_capture(&capture, &anchors, Some(&raw))?;
        assert_eq!(observed.full_run_started, Some(false));
        assert_eq!(observed.protected_work_started, Some(true));
        assert!(observed.native_terminal_verified);

        receipt["format"] = json!(short_campaign::receipt_format(Selection::ScoreFour, true));
        let wrong_format = serde_json::to_vec(&receipt)?;
        anchors.accepted_sha256 = Some(sha256(&wrong_format).to_string());
        assert!(inspect_capture(&capture, &anchors, Some(&wrong_format)).is_err());

        let other_binding = serde_json::to_vec(&json!({
            "event":"protected_launch_requested",
            "binding":{"generation":"1","selection":selection,"input": "0".repeat(64),
                "protocol": PROTOCOL},
        }))?;
        capture
            .replace("LAUNCH-REQUEST.json", &other_binding)
            .map_err(io::Error::other)?;
        anchors.request_sha256 = sha256(&other_binding).to_string();
        anchors.accepted_sha256 = None;
        assert!(inspect_capture(&capture, &anchors, None).is_err());
        Ok(())
    }

    #[test]
    fn string_map_rejects_equal_duplicate_names() {
        let mut valid = serde_json::Deserializer::from_str(r#"{"build":"aaa","protocol":"bbb"}"#);
        assert_eq!(string_map(&mut valid).unwrap().len(), 2);
        let mut duplicate = serde_json::Deserializer::from_str(r#"{"build":"aaa","build":"aaa"}"#);
        assert!(string_map(&mut duplicate).is_err());
    }
}
