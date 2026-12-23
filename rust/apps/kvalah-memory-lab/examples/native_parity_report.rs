use kvalah_memory_lab::native_parity;
use std::{env, io, path::Path};

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [evidence, frozen_fixtures] = args.as_slice() else {
        return Err(io::Error::other(
            "expected evidence and frozen fixture directories",
        ));
    };
    let report = native_parity::review(Path::new(evidence), Path::new(frozen_fixtures))?;
    serde_json::to_writer(io::stdout().lock(), &report)?;
    println!();
    if report.status != "PASS" {
        std::process::exit(1);
    }
    Ok(())
}
