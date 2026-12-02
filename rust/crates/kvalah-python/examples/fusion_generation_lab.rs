use kvalah_python::{Config, FusionGeneration, Supervisor};
use serde_json::{Value, json};
use std::{
    io::{self, Read},
    path::PathBuf,
    time::{Duration, Instant},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [python, package, model, directory, unix_guard] = arguments.as_slice() else {
        return Err("expected Python, package, synthetic model, job directory, Unix guard".into());
    };
    let mut request = Vec::new();
    io::stdin().take(16_384).read_to_end(&mut request)?;
    let request: FusionGeneration = serde_json::from_slice(&request)?;
    let mut config = Config::new(python.clone(), package.clone());
    config.test_backend = true;
    config.test_worker_dir = directory.parent().map(ToOwned::to_owned);
    config.fusion_model_dir = Some(model.clone());
    config.test_unix_guard = cfg!(unix).then(|| unix_guard.clone());
    let supervisor = Supervisor::spawn(config)?;
    let outcome = run(&supervisor, directory, &request);
    supervisor.shutdown(Duration::from_secs(2))?;
    println!("{}", outcome?);
    Ok(())
}

fn run(
    supervisor: &Supervisor,
    directory: &std::path::Path,
    request: &FusionGeneration,
) -> Result<Value, Box<dyn std::error::Error>> {
    let error = supervisor
        .begin("fusion_generate", json!({}))
        .err()
        .ok_or("raw dispatch enabled")?;
    assert_eq!(error.code(), "FORBIDDEN");
    let mut work = match supervisor.begin_fusion_generation(directory, request) {
        Ok(work) => work,
        Err(error) => return Ok(json!({"error": error.code(),"phase":"admission"})),
    };
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut permits = Vec::new();
    let mut text_events = 0;
    loop {
        for event in supervisor.take_events() {
            assert_eq!(event["id"], work.id);
            if event["type"] == "permit_request" {
                let step = event["step"].as_u64().ok_or("invalid permit step")?;
                work.permit_step(step)?;
                permits.push(step);
            } else if event["type"] == "fusion_text" {
                text_events += 1;
            }
        }
        if let Some(result) = work.try_reply() {
            return Ok(match result {
                Ok(result) => json!({"result":result,"permits":permits,"text_events":text_events}),
                Err(error) => json!({"error":error.code(),"phase":"sidecar","permits":permits,
                                     "fixture_logs":supervisor.take_logs()}),
            });
        }
        if Instant::now() >= deadline {
            work.cancel();
            return Err("synthetic Fusion generation timed out".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
