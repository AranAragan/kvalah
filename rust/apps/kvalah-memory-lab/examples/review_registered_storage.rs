use kvalah_memory_lab::registered_storage::{Verdict, review};
use std::{
    env, fs,
    io::{self, Read, Write},
    path::Path,
    process::ExitCode,
};

fn read(path: &Path) -> io::Result<Vec<u8>> {
    const LIMIT: u64 = 8 << 20;
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("expected a regular Storage evidence file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("Storage evidence file exceeds its bound"));
    }
    Ok(bytes)
}

fn run() -> io::Result<ExitCode> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [worker, coordinator, build, output] = args.as_slice() else {
        return Err(io::Error::other(
            "expected Worker, Coordinator, trusted build provenance and a new output path",
        ));
    };
    let report = review(
        &read(Path::new(worker))?,
        &read(Path::new(coordinator))?,
        &read(Path::new(build))?,
    )?;
    let mut bytes = serde_json::to_vec_pretty(&report)?;
    bytes.push(b'\n');
    fs::File::create_new(output)?.write_all(&bytes)?;
    Ok(if report.scenario_verdict == Verdict::Pass {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn main() -> ExitCode {
    run().unwrap_or_else(|error| {
        eprintln!("{error}");
        ExitCode::FAILURE
    })
}
