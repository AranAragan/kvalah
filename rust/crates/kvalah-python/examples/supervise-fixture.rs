use kvalah_python::{
    Config, Supervisor,
    identity::{checked_probe, hash_package},
};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, Read},
    path::PathBuf,
    time::{Duration, Instant},
};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().collect();
    if args.get(1).map(String::as_str) == Some("identity") {
        let mut src = String::new();
        io::stdin().take(1 << 20).read_to_string(&mut src)?;
        let data: Value = serde_json::from_str(&src)?;
        println!(
            "{}",
            json!(checked_probe(&data["probe"], &args[2], &args[3], &args[4]))
        );
        return Ok(());
    }
    if args.len() != 6 {
        return Err("expected PYTHON PACKAGE_ROOT SCRATCH KIND COUNT".into());
    }
    let python = &args[1];
    let package = PathBuf::from(&args[2]);
    let scratch = PathBuf::from(&args[3]);
    let real = args[4] == "real";
    let count = args[5].parse::<usize>()?;
    let mut c = Config::new(python.into(), package.clone());
    c.test_backend = true;
    c.test_tokenizer_dir = Some(scratch.clone());
    let budget = Duration::from_secs(100);
    let start = Instant::now();
    let sc = Supervisor::spawn(c)?;
    let spawned_ms = start.elapsed().as_secs_f64() * 1e3;
    let probe = sc.call("probe", json!({"backend":"mock"}), budget)?;
    let ready_ms = start.elapsed().as_secs_f64() * 1e3;
    let (evidence, tokenized, probe_public) = if real {
        let hash = hash_package(&package.join("kvalah_compute"))?;
        if probe["package_sha256"] != hash {
            return Err("package hash mismatch".into());
        }
        let evidence = checked_probe(&probe, python, "mock", "rust02-fixture")
            .ok_or("invalid actual runtime")?;
        let out = scratch.join("rust-output.json");
        sc.call("tokenize",json!({"model_dir":scratch,"rows_path":scratch.join("rows.json"),"out_path":out,"max_length":64}),budget)?;
        let rows: Value = serde_json::from_slice(&fs::read(out)?)?;
        let mut filtered = probe.clone();
        filtered.as_object_mut().unwrap().remove("executable");
        filtered.as_object_mut().unwrap().remove("prefix");
        (evidence, rows, filtered)
    } else {
        (Value::Null, Value::Null, probe)
    };
    for _ in 0..10 {
        sc.call("release_model", json!({}), budget)?;
    }
    let before = kvalah_platform::process_usage()?;
    let mut timing = Vec::new();
    let series = Instant::now();
    for _ in 0..count {
        let one = Instant::now();
        if sc.call("release_model", json!({}), budget)? != json!({"resident":false}) {
            return Err("unexpected release response".into());
        }
        timing.push(one.elapsed().as_secs_f64() * 1e3);
    }
    let elapsed = series.elapsed().as_secs_f64();
    let after = kvalah_platform::process_usage()?;
    let quitting = Instant::now();
    sc.shutdown(Duration::from_secs(2))?;
    println!(
        "{}",
        json!({"spawn_ms":spawned_ms,"ready_ms":ready_ms,"shutdown_ms":quitting.elapsed().as_secs_f64()*1e3,
        "elapsed_s":elapsed,"parent_cpu_us":after.cpu_us-before.cpu_us,"parent_peak_rss_bytes":after.peak_rss_bytes,
        "release_ms":timing,"evidence":evidence,"probe":probe_public,"tokenized":tokenized})
    );
    Ok(())
}
