use kvalah_daemon::{Operation, serve};
use kvalah_python::{Config, Supervisor};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn fixed_corpus(dir: &Path) -> std::io::Result<()> {
    for (name, bytes) in [
        ("rows.json", include_str!("../fixtures/rows.json")),
        ("tokenizer.json", include_str!("../fixtures/tokenizer.json")),
        (
            "tokenizer_config.json",
            include_str!("../fixtures/tokenizer_config.json"),
        ),
    ] {
        std::fs::write(dir.join(name), bytes)?;
    }
    Ok(())
}

fn diagnostics(
    op: Operation,
    cancelled: &AtomicBool,
    executable: &Path,
    package: &Path,
) -> Result<Value, String> {
    if cancelled.load(Ordering::Acquire) {
        return Err("CANCELLED".into());
    }
    let temp = kvalah_platform::private_tempdir().map_err(|_| "TEMP_UNAVAILABLE")?;
    let dir = temp.path();
    let mut cfg = Config::new(executable.into(), package.into());
    let (cmd, args) = match op {
        Operation::Probe => (
            "probe",
            json!({"backend":if cfg!(target_os = "macos") {"mlx"} else {"cuda"}}),
        ),
        Operation::TestTokenize => {
            fixed_corpus(dir).map_err(|_| "TEMP_UNAVAILABLE")?;
            cfg.test_tokenizer_dir = Some(dir.to_owned());
            (
                "tokenize",
                json!({"model_dir":dir,"rows_path":dir.join("rows.json"),"out_path":dir.join("output.json"),"max_length":64}),
            )
        }
    };
    let supervisor = Supervisor::spawn(cfg).map_err(|err| err.code().to_owned())?;
    let result = supervisor
        .begin(cmd, args)
        .and_then(|r| r.wait_cancel(Duration::from_secs(25), cancelled));
    supervisor
        .shutdown(Duration::from_millis(400))
        .map_err(|err| err.code().to_owned())?;
    let data = result.map_err(|err| err.code().to_owned())?;
    match op {
        Operation::Probe => {
            let digest = kvalah_python::identity::hash_package(&package.join("kvalah_compute"))
                .map_err(|_| "RUNTIME_MISMATCH")?;
            if data["sidecar"] != "0.4.0"
                || data["package_sha256"] != digest
                || data["fusion_protocol"] != 1
            {
                return Err("RUNTIME_MISMATCH".into());
            }
            let evidence = kvalah_python::identity::checked_probe(
                &data,
                executable.to_str().ok_or("RUNTIME_MISMATCH")?,
                if cfg!(target_os = "macos") {
                    "mlx"
                } else {
                    "cuda"
                },
                "0.10.0-fusion.1.dev.8-hotfix.1",
            );
            if data["backend_ok"] == true && evidence.is_none() {
                return Err("RUNTIME_MISMATCH".into());
            }
            let mut selected = serde_json::Map::new();
            selected.insert("runtime_identity".into(), evidence.unwrap_or(Value::Null));
            selected.insert("daemon_arch".into(), json!(std::env::consts::ARCH));
            selected.insert(
                "machine".into(),
                json!(data["machine"].as_str().filter(|s| !s.is_empty())),
            );
            for name in [
                "python",
                "sidecar",
                "platform",
                "package_sha256",
                "backend_ok",
                "torch",
                "mlx",
                "precision",
                "quantization",
            ] {
                if let Some(value) = data.get(name) {
                    selected.insert(name.into(), value.clone());
                }
            }
            if let Some(code) = data.pointer("/backend_error/code") {
                selected.insert("backend_error_code".into(), code.clone());
            }
            Ok(Value::Object(selected))
        }
        Operation::TestTokenize => {
            if data["rows"] != 1 || data["excluded"] != 0 {
                return Err("TOKENIZATION_MISMATCH".into());
            }
            let output = dir.join("output.json");
            if std::fs::metadata(&output)
                .map_err(|_| "TOKENIZATION_FAILED")?
                .len()
                > 16384
            {
                return Err("FRAME_TOO_LARGE".into());
            }
            let payload: Value =
                serde_json::from_slice(&std::fs::read(output).map_err(|_| "TOKENIZATION_FAILED")?)
                    .map_err(|_| "TOKENIZATION_FAILED")?;
            Ok(
                json!({"fixture":"diagnostic-ru-en","input_ids":payload["rows"][0]["input_ids"],"target_mask":payload["rows"][0]["target_mask"],"tokenizer_hash":data["tokenizer_hash"]}),
            )
        }
    }
}

fn main() -> std::io::Result<()> {
    let paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if !(paths.is_empty() || (paths.len() == 2 && paths.iter().all(|p| p.is_absolute()))) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "expected absolute Python and package paths",
        ));
    }
    serve(
        std::io::stdin(),
        std::io::stdout(),
        |op, cancelled| match paths.as_slice() {
            [python, package] => diagnostics(op, cancelled, python, package),
            _ => Err("SETUP_REQUIRED".into()),
        },
    )
}
