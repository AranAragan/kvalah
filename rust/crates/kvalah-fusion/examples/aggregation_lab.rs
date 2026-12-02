//! Local, file-based reducer driver for differential and historical tests.

use kvalah_core::{ErrorCode, KvalahError, Result, Sha256Digest};
use kvalah_fusion::{aggregation as stream, experts};
use kvalah_protocol::{
    hash::sha256,
    tensors::{self, Layout, TensorSpec},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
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

fn file(item: Artifact) -> Result<stream::Source<File>> {
    let reader = plain(&item.path)?;
    let bytes = reader.metadata().map_err(disk)?.len();
    Ok(stream::Source {
        reader,
        bytes,
        sha256: item.sha256,
    })
}

fn stream_updates(items: Vec<StreamUpdate>) -> Result<Vec<stream::Update<File>>> {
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
                file: file(i.file)?,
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
    run: impl FnOnce(&mut File) -> Result<stream::Reduction>,
) -> Result<Value> {
    let mut temp = stage(path)?;
    let observation = run(temp.as_file_mut())?;
    let verified =
        tensors::verify_file(temp.as_file_mut(), observation.bytes, layout, Some(schema))?;
    if verified.frozen != observation.frozen {
        return Err(fail(
            ErrorCode::FrozenAChanged,
            "reducer changed frozen tensors",
        ));
    }
    publish(temp, path)?;
    Ok(json!({"status":"PASS", "sha256": verified.sha256, "reduction": observation}))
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
        } => stream_job(&output, &round.profile.specs(), Layout::Legacy, |sink| {
            stream::compute(file(base)?, stream_updates(updates)?, sink, &round)
        }),
        Job::File {
            base,
            updates,
            schema,
            frozen,
            min_devices,
            max_norm,
            required_coverage,
            output,
        } => stream_job(&output, &schema, Layout::Fusion, |sink| {
            stream::file_backed(
                file(base)?,
                stream_updates(updates)?,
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
        let result = serde_json::from_slice::<Job>(&line)
            .map_err(|_| fail(ErrorCode::InvalidSchema, "invalid reducer fixture"))
            .and_then(execute);
        let value = match result {
            Ok(value) => value,
            Err(error) => json!({"status":"REJECTED", "code":error.code, "message":error.message}),
        };
        writeln!(out, "{value}")?;
        out.flush()?;
    }
    Ok(())
}
