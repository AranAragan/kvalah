//! Local, file-based reducer driver for differential and historical tests.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey, pkcs8::DecodePrivateKey};
use kvalah_core::{ErrorCode, KvalahError, Result, Sha256Digest};
use kvalah_fusion::{aggregation as stream, experts, mesh};
use kvalah_protocol::{
    hash::sha256,
    tensors::{self, Layout, TensorSpec},
};
use kvalah_security::PublicIdentity;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::Cell,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Deserialize)]
struct Artifact {
    path: PathBuf,
    sha256: Sha256Digest,
}

#[derive(Deserialize)]
struct StreamUpdate {
    id: String,
    device: String,
    tokens: u64,
    file: Artifact,
    mask: Option<Vec<String>>,
}

#[derive(Default)]
struct FileIo {
    read: Cell<u64>,
    written: Cell<u64>,
}

struct Metered<'a, T> {
    stream: T,
    measured: &'a FileIo,
}

impl<T: Read> Read for Metered<'_, T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let n = self.stream.read(bytes)?;
        self.measured.read.set(self.measured.read.get() + n as u64);
        Ok(n)
    }
}

impl<T: Seek> Seek for Metered<'_, T> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.stream.seek(from)
    }
}

impl<T: Write> Write for Metered<'_, T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.stream.write(bytes)?;
        self.measured
            .written
            .set(self.measured.written.get() + n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[derive(Deserialize)]
struct ExpertUpdate {
    identity: experts::UpdateIdentity,
    path: PathBuf,
}

#[derive(Deserialize)]
struct ExpertRequest {
    expert: experts::Expert,
    round: experts::Round,
    base: PathBuf,
    assignments: Vec<experts::Assignment>,
    previous: Option<experts::OptimizerState>,
    max_norm: f64,
}
#[derive(Deserialize)]
struct MeshRequest {
    plan: Value,
    global_key: String,
    at: kvalah_core::Timestamp,
    base: PathBuf,
}
impl MeshRequest {
    fn open(&self) -> Result<mesh::Plan> {
        mesh::Plan::open(
            &self.plan,
            &PublicIdentity::from_spki_b64(&self.global_key)?,
            self.at,
        )
    }
}
#[derive(Deserialize)]
struct MeshBundle {
    envelope: Value,
    path: PathBuf,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Job {
    Compute {
        base: Artifact,
        updates: Vec<StreamUpdate>,
        round: stream::ComputeRound,
        output: PathBuf,
    },
    File {
        base: Artifact,
        updates: Vec<StreamUpdate>,
        schema: Vec<TensorSpec>,
        frozen: Sha256Digest,
        min_devices: usize,
        max_norm: f64,
        required_coverage: Option<Vec<String>>,
        output: PathBuf,
    },
    Expert {
        request: Box<ExpertRequest>,
        updates: Vec<ExpertUpdate>,
        output: PathBuf,
    },
    RegionalSums {
        request: Box<ExpertRequest>,
        updates: Vec<ExpertUpdate>,
        region: String,
    },
    ReduceRegions {
        request: Box<ExpertRequest>,
        partials: Vec<experts::PartialReduction>,
        output: PathBuf,
    },
    MeshCollect {
        request: MeshRequest,
        region: String,
        public_key: String,
        fixture_signer: String,
        updates: Vec<ExpertUpdate>,
        output: PathBuf,
    },
    MeshMerge {
        request: MeshRequest,
        bundles: Vec<MeshBundle>,
        previous: Option<experts::OptimizerState>,
        output: PathBuf,
    },
}

fn fail(code: ErrorCode, message: &'static str) -> KvalahError {
    KvalahError::new(code, message)
}

fn disk(_: io::Error) -> KvalahError {
    fail(ErrorCode::DiskSpace, "local reducer file operation failed")
}

fn plain(path: &Path) -> Result<File> {
    let metadata = fs::symlink_metadata(path).map_err(disk)?;
    if !metadata.is_file() || metadata.is_symlink() {
        return Err(fail(
            ErrorCode::InvalidTensor,
            "expected a regular local artifact",
        ));
    }
    File::open(path).map_err(disk)
}

fn file(item: Artifact, measured: &FileIo) -> Result<stream::Source<Metered<'_, File>>> {
    let stream = plain(&item.path)?;
    let bytes = stream.metadata().map_err(disk)?.len();
    Ok(stream::Source {
        reader: Metered { stream, measured },
        bytes,
        sha256: item.sha256,
    })
}

fn stream_updates(
    items: Vec<StreamUpdate>,
    measured: &FileIo,
) -> Result<Vec<stream::Update<Metered<'_, File>>>> {
    if items.len() > 16 {
        return Err(fail(
            ErrorCode::InvalidSchema,
            "too many streaming contributors",
        ));
    }
    items
        .into_iter()
        .map(|i| {
            Ok(stream::Update {
                id: i.id,
                device: i.device,
                tokens: i.tokens,
                file: file(i.file, measured)?,
                mask: i.mask,
            })
        })
        .collect()
}

fn read_tensor(path: &Path) -> Result<Vec<u8>> {
    const MAX: usize = 64 * 1024 * 1024;
    let mut contents = Vec::new();
    let reader = plain(path)?;
    if reader.metadata().map_err(disk)?.len() > MAX as u64 {
        return Err(fail(
            ErrorCode::TooLarge,
            "in-memory fixture exceeds the limit",
        ));
    }
    reader
        .take((MAX + 1) as u64)
        .read_to_end(&mut contents)
        .map_err(disk)?;
    if contents.len() > MAX {
        return Err(fail(
            ErrorCode::TooLarge,
            "in-memory fixture exceeds the limit",
        ));
    }
    Ok(contents)
}

fn stage(path: &Path) -> Result<tempfile::NamedTempFile> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            fail(
                ErrorCode::InvalidSchema,
                "explicit local output directory required",
            )
        })?;
    tempfile::NamedTempFile::new_in(parent).map_err(disk)
}

fn publish(temp: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    temp.as_file().sync_all().map_err(disk)?;
    temp.persist_noclobber(path).map_err(|_| {
        fail(
            ErrorCode::Conflict,
            "output already exists or could not be published",
        )
    })?;
    Ok(())
}

fn stream_job(
    path: &Path,
    schema: &[TensorSpec],
    layout: Layout,
    run: impl FnOnce(&FileIo, &mut Metered<'_, &mut File>) -> Result<stream::Reduction>,
) -> Result<Value> {
    let mut temp = stage(path)?;
    let measured = FileIo::default();
    let mut sink = Metered {
        stream: temp.as_file_mut(),
        measured: &measured,
    };
    let observation = run(&measured, &mut sink)?;
    let started = Instant::now();
    let verified = tensors::verify_file(&mut sink, observation.bytes, layout, Some(schema))?;
    let verify_output_ms = started.elapsed().as_secs_f64() * 1000.0;
    if verified.frozen != observation.frozen {
        return Err(fail(
            ErrorCode::FrozenAChanged,
            "reducer changed frozen tensors",
        ));
    }
    publish(temp, path)?;
    Ok(
        json!({"status":"PASS", "sha256": verified.sha256, "reduction": observation,
        "file_metrics":{"read_bytes":measured.read.get(),"write_bytes":measured.written.get(),
        "verify_output_ms":verify_output_ms}}),
    )
}

impl ExpertRequest {
    fn request<'a>(&'a self, base: &'a [u8]) -> experts::Request<'a> {
        experts::Request {
            expert: &self.expert,
            round: &self.round,
            base,
            assignments: &self.assignments,
            previous: self.previous.as_ref(),
            max_norm: self.max_norm,
        }
    }
}

fn expert_updates(items: &[ExpertUpdate]) -> Result<Vec<Vec<u8>>> {
    if items.len() > 16 {
        return Err(fail(
            ErrorCode::InvalidSchema,
            "too many in-memory contributors",
        ));
    }
    items.iter().map(|i| read_tensor(&i.path)).collect()
}

fn views<'a>(items: &'a [ExpertUpdate], bytes: &'a [Vec<u8>]) -> Vec<experts::Update<'a>> {
    items
        .iter()
        .zip(bytes)
        .map(|(i, payload)| experts::Update {
            identity: &i.identity,
            payload,
        })
        .collect()
}

fn output_expert(path: &Path, output: experts::Aggregated) -> Result<Value> {
    let mut temp = stage(path)?;
    temp.write_all(&output.payload).map_err(disk)?;
    publish(temp, path)?;
    Ok(
        json!({"status":"PASS", "sha256":sha256(&output.payload), "state":output.state, "metrics":output.metrics}),
    )
}

fn execute(job: Job) -> Result<Value> {
    match job {
        Job::Compute {
            base,
            updates,
            round,
            output,
        } => stream_job(
            &output,
            &round.profile.specs(),
            Layout::Legacy,
            |measured, sink| {
                stream::compute(
                    file(base, measured)?,
                    stream_updates(updates, measured)?,
                    sink,
                    &round,
                )
            },
        ),
        Job::File {
            base,
            updates,
            schema,
            frozen,
            min_devices,
            max_norm,
            required_coverage,
            output,
        } => stream_job(&output, &schema, Layout::Fusion, |measured, sink| {
            stream::file_backed(
                file(base, measured)?,
                stream_updates(updates, measured)?,
                sink,
                &stream::FusionRound {
                    schema: &schema,
                    frozen,
                    min_devices,
                    max_delta_norm: max_norm,
                    required_coverage: required_coverage.as_deref(),
                },
            )
        }),
        Job::Expert {
            request,
            updates,
            output,
        } => {
            let base = read_tensor(&request.base)?;
            let bytes = expert_updates(&updates)?;
            output_expert(
                &output,
                experts::aggregate(request.request(&base), views(&updates, &bytes))?,
            )
        }
        Job::RegionalSums {
            request,
            updates,
            region,
        } => {
            let base = read_tensor(&request.base)?;
            let bytes = expert_updates(&updates)?;
            let partial =
                experts::regional_sums(request.request(&base), views(&updates, &bytes), &region)?;
            Ok(json!({"status":"PASS", "partial":partial}))
        }
        Job::ReduceRegions {
            request,
            partials,
            output,
        } => {
            let base = read_tensor(&request.base)?;
            output_expert(
                &output,
                experts::reduce_regions(request.request(&base), partials)?,
            )
        }
        Job::MeshCollect {
            request,
            region,
            public_key,
            fixture_signer,
            updates,
            output,
        } => {
            let plan = request.open()?;
            let base = read_tensor(&request.base)?;
            let raw = STANDARD
                .decode(fixture_signer)
                .map_err(|_| fail(ErrorCode::BadSignature, "invalid test key"))?;
            let signer = SigningKey::from_pkcs8_der(&raw)
                .map_err(|_| fail(ErrorCode::BadSignature, "invalid test key"))?;
            let data = expert_updates(&updates)?;
            let bundle = plan.collect(
                &region,
                &PublicIdentity::from_spki_b64(&public_key)?,
                &base,
                views(&updates, &data),
                request.at,
                |m| {
                    let raw = serde_json::to_vec(m)
                        .map_err(|_| fail(ErrorCode::InvalidSchema, "invalid test manifest"))?;
                    let bytes =
                        kvalah_protocol::canonical::canonical_json(&raw, Default::default())?;
                    Ok(STANDARD.encode(signer.sign(&bytes).to_bytes()))
                },
            )?;
            let mut file = stage(&output)?;
            file.write_all(&bundle.bytes).map_err(disk)?;
            publish(file, &output)?;
            Ok(json!({"status":"PASS","envelope":bundle.envelope}))
        }
        Job::MeshMerge {
            request,
            bundles,
            previous,
            output,
        } => {
            let plan = request.open()?;
            if bundles.len() > 16 {
                return Err(fail(
                    ErrorCode::InvalidSchema,
                    "too many regional fixture files",
                ));
            }
            let bundles = bundles
                .into_iter()
                .map(|b| {
                    Ok(mesh::Bundle {
                        envelope: b.envelope,
                        bytes: read_tensor(&b.path)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            output_expert(
                &output,
                plan.merge(
                    &read_tensor(&request.base)?,
                    previous.as_ref(),
                    &bundles,
                    request.at,
                )?,
            )
        }
    }
}

fn main() -> io::Result<()> {
    const MAX: u64 = 8 * 1024 * 1024;
    let mut read = BufReader::new(io::stdin().lock());
    let mut out = io::stdout().lock();
    loop {
        let mut line = Vec::new();
        if (&mut read).take(MAX + 1).read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.len() as u64 > MAX {
            return Err(io::Error::other("reducer fixture frame too large"));
        }
        let job = serde_json::from_slice::<Job>(&line)
            .map_err(|_| fail(ErrorCode::InvalidSchema, "invalid reducer fixture"));
        let usage_before = kvalah_platform::process_usage().ok();
        let start = Instant::now();
        let result = job.and_then(execute);
        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        let usage_after = kvalah_platform::process_usage().ok();
        let mut value = match result {
            Ok(value) => value,
            Err(error) => json!({"status":"REJECTED", "code":error.code, "message":error.message}),
        };
        value["process_metrics"] = json!({"wall_ms":wall_ms,
            "cpu_us":usage_before.as_ref().zip(usage_after.as_ref()).map(|(before,after)|after.cpu_us.saturating_sub(before.cpu_us)),
            "peak_rss_bytes":usage_after.map(|r|r.peak_rss_bytes)});
        writeln!(out, "{value}")?;
        out.flush()?;
    }
    Ok(())
}
