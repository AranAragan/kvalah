use kvalah_memory_lab::offload_accounting;
use serde::Serialize;
use std::{
    env,
    fs::File,
    io::{self, BufReader},
    path::Path,
};

fn output(value: impl Serialize) -> io::Result<()> {
    serde_json::to_writer(io::stdout().lock(), &value)?;
    println!();
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let invalid = || {
        io::Error::other(
            "expected paired or study and a receipt file, plan and a configuration SHA, or review with both",
        )
    };
    match args.as_slice() {
        [mode, file] if mode == "paired" || mode == "study" => {
            let rows =
                offload_accounting::read_rows(BufReader::new(File::open(Path::new(file))?), true)?;
            if mode == "paired" {
                output(offload_accounting::measure(&rows)?)
            } else {
                output(offload_accounting::study(&rows)?)
            }
        }
        [mode, configuration] if mode == "plan" => output(offload_accounting::plan(
            configuration.to_str().ok_or_else(invalid)?,
        )?),
        [mode, configuration, file] if mode == "review" => {
            let rows =
                offload_accounting::read_rows(BufReader::new(File::open(Path::new(file))?), false)?;
            output(offload_accounting::review(
                configuration.to_str().ok_or_else(invalid)?,
                &rows,
            )?)
        }
        _ => Err(invalid()),
    }
}
