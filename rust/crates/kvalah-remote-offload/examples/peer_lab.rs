//! Explicit single-use synthetic lab. One HTTPS endpoint and two independently
//! generated process-local identities. Only their public enrollment travels out
//! of band. No user workspace, plugin, worker registration or command input.
use ed25519_dalek::SigningKey;
use kvalah_governor::{Governor, Ledger, Moment, Network, Policy, Sensors};
use kvalah_offload::{
    Control, Workspace,
    egress::{TransferConsent, TransferRequest},
};
use kvalah_protocol::{dto::Backend, hash::sha256};
use kvalah_remote_offload::{channel::*, *};
use kvalah_scheduler::{DeviceSnapshot, MemoryPressure, Workload};
use kvalah_security::PublicIdentity;
use kvalah_transport::{CancellationToken, Client, Limits, server::LocalServer};
use rusqlite::Connection;
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::net::TcpListener;
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}
fn moment(t: Instant) -> Moment {
    let wall_ms = now();
    Moment {
        wall_ms,
        monotonic_ms: t.elapsed().as_millis() as u64,
        day: (wall_ms / 86_400_000) as u32,
        minute: ((wall_ms / 60_000) % 1440) as u16,
    }
}
fn entropy() -> [u8; 32] {
    let mut b = [0; 32];
    getrandom::fill(&mut b).unwrap();
    b
}
fn random() -> String {
    sha256(&entropy()).to_string()[..32].into()
}
fn opts() -> Limits {
    Limits {
        body_bytes: BODY_LIMIT,
        ..Limits::default()
    }
}
fn event(v: serde_json::Value) {
    println!("{v}");
    std::io::stdout().flush().unwrap()
}
struct Permit<'a>(&'a str, &'a str);
impl TransferConsent for Permit<'_> {
    fn authorize(&self, t: &TransferRequest<'_>) -> bool {
        t.worker == self.0 && t.path == "packet.txt" && t.digest == self.1 && t.bytes <= 65536
    }
}
fn frame() -> Vec<u8> {
    let mut n = [0; 4];
    std::io::stdin().read_exact(&mut n).unwrap();
    let size = u32::from_be_bytes(n) as usize;
    assert!((1..=8192).contains(&size));
    let mut data = vec![0; size];
    std::io::stdin().read_exact(&mut data).unwrap();
    data
}
fn sample(stamp: u64) -> std::io::Result<Sensors> {
    let a = kvalah_platform::host_activity();
    #[cfg(windows)]
    let (ram, pressure) = {
        let m = kvalah_platform::windows_sensors::memory()?;
        (
            m.available_bytes,
            if m.low {
                MemoryPressure::Warning
            } else {
                MemoryPressure::Normal
            },
        )
    };
    #[cfg(not(windows))]
    let (ram, pressure) = {
        use kvalah_platform::UnifiedPressure;
        let m = kvalah_platform::unified_memory()?;
        (
            m.available_bytes,
            match m.pressure {
                UnifiedPressure::Normal => MemoryPressure::Normal,
                UnifiedPressure::Warning => MemoryPressure::Warning,
                UnifiedPressure::Critical => MemoryPressure::Critical,
            },
        )
    };
    Ok(Sensors {
        ram_observed_at: Some(stamp),
        ram_available_bytes: Some(ram),
        memory_pressure: Some(pressure),
        idle_s: a.idle_seconds.value(),
        on_battery: a.on_battery.value(),
        battery_pct: a.battery_percent.value(),
        game: a.game.value(),
        fullscreen: a.fullscreen.value().unwrap_or_default(),
        ..Default::default()
    })
}
fn outbound(endpoint: &str, pin: &str, ip: Ipv4Addr, cert: Vec<u8>, key: Vec<u8>) -> Arc<Client> {
    if ip.is_loopback() {
        assert!(endpoint.starts_with("https://127.0.0.1:"))
    }
    Client::new_mutual(
        endpoint,
        pin,
        opts(),
        (!ip.is_loopback()).then_some(ip),
        cert.into(),
        rustls::pki_types::PrivatePkcs8KeyDer::from(key).into(),
    )
    .unwrap()
}
fn unavailable() -> hyper::Response<bytes::Bytes> {
    hyper::Response::builder()
        .status(503)
        .body(bytes::Bytes::new())
        .unwrap()
}
async fn main_lab() {
    let args: Vec<_> = std::env::args().collect();
    let key = SignerId::new(SigningKey::from_bytes(&entropy())).unwrap();
    let pk = key.identity().spki_base64().unwrap();
    let root = kvalah_platform::private_tempdir().unwrap();
    let dir = root.path();
    let scope = dir.join("authorized");
    fs::create_dir(&scope).unwrap();
    let workspace = Workspace::open(&scope, &[]).unwrap();
    let at = Instant::now();
    let dbfile = dir.join("state.db");
    let mut journal = Journal::new(Connection::open(&dbfile).unwrap()).unwrap();
    let ip: Ipv4Addr = args[2].parse().unwrap();
    let stop = CancellationToken::new();

    if args[1] == "origin-synthetic" {
        let (client, client_key) = (frame(), frame());
        event(json!({"event":"issuer","spki":pk,"clientPin":sha256(&client).to_string()}));
        let path = std::path::Path::new(&args[3]);
        while !path.exists() && at.elapsed() < Duration::from_secs(100) {
            tokio::time::sleep(Duration::from_millis(200)).await
        }
        if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() < 1024) {
            event(json!({"event":"bootstrap_unavailable"}));
            return;
        }
        let Some(config) = fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        else {
            event(json!({"event":"invalid_enrollment"}));
            return;
        };
        if config["blocked"] == true {
            event(json!({"event":"peer_unavailable"}));
            return;
        }
        let wk = PublicIdentity::from_spki_b64(config["spki"].as_str().unwrap()).unwrap();
        let endpoint = config["endpoint"].as_str().unwrap();
        let pin = config["pin"].as_str().unwrap();
        let cl = outbound(endpoint, pin, ip, client, client_key);
        let peer = Peer::new(cl, stop);
        let send = Instant::now();
        let cap = peer.direct_offer(key.identity(), &wk, now).await.unwrap();
        let offer_us = send.elapsed().as_micros();
        let wid = wk.digest().to_string();
        let prep = Instant::now();
        let packet = format!("Synthetic QA row {}\n", random()).repeat(256);
        let expected = sha256(packet.as_bytes()).to_string();
        fs::write(scope.join("packet.txt"), &packet).unwrap();
        let ctl = Control::new(Duration::from_secs(5));
        let export = workspace
            .export_text("packet.txt", &wid, &Permit(&wid, &expected), &ctl)
            .unwrap();
        let prep_us = prep.elapsed().as_micros();
        let start = Instant::now();
        let digest = sha256(export.as_bytes()).to_string();
        let local_us = start.elapsed().as_micros();
        assert_eq!(expected, digest);
        let g = Grant {
            id: random(),
            generation: 1,
            nonce: random(),
            expires: now() + 90000,
            result_limit: 4096,
            wall_ms: 10000,
        };
        let assign = Assignment::issue(&key, export, g, cap, now()).unwrap();
        let task = sha256(assign.wire()).to_string();
        let delivery = Instant::now();
        let receipt = peer
            .direct_send(&assign, &mut journal, now())
            .await
            .unwrap();
        let first_us = delivery.elapsed().as_micros();
        let verification = Instant::now();
        let first = journal.commit(&assign, &wk, &receipt, &key, now()).unwrap();
        assert!(first.fresh);
        assert_eq!(first.output.as_deref(), Some(digest.as_str()));
        let commit_us = verification.elapsed().as_micros();
        // ACK deliberately withheld. Reopen the original durable journal.
        drop(journal);
        let mut saved = Journal::new(Connection::open(&dbfile).unwrap()).unwrap();
        let retry = Instant::now();
        let prior = peer.direct_reconcile(&assign, &key, now()).await.unwrap();
        assert_eq!(receipt, prior);
        let again = saved.commit(&assign, &wk, &prior, &key, now()).unwrap();
        assert!(!again.fresh);
        assert_eq!(again.ack, first.ack);
        peer.direct_ack(&assign, &again.ack).await.unwrap();
        event(
            json!({"event":"committed","task":task,"localUs":local_us,"prepareUs":prep_us,"offerUs":offer_us,"remoteUs":first_us,"verifyCommitUs":commit_us,"recoveryUs":retry.elapsed().as_micros(),"elapsedUs":send.elapsed().as_micros(),"digest":digest,"bytes":packet.len(),"commits":1,"duplicates":1,"receipt":serde_json::from_slice::<serde_json::Value>(&receipt).unwrap(),"ack":serde_json::from_slice::<serde_json::Value>(&again.ack).unwrap(),"assignment":serde_json::from_slice::<serde_json::Value>(assign.wire()).unwrap()}),
        );
        return;
    }
    if args[1] == "listen-synthetic" {
        let peer: Ipv4Addr = args[3].parse().unwrap();
        let origin = PublicIdentity::from_spki_b64(&args[4]).unwrap();
        let policy = Policy {
            pause_on_games: kvalah_platform::game_supported(),
            ..Policy::default()
        };
        let policy_digest = sha256(&serde_json::to_vec(&policy).unwrap()).to_string();
        let local = Capability::cpu(policy_digest.clone(), true);
        let mut governor = Governor::new(policy.clone(), Ledger::default()).unwrap();
        governor.enable_locally(true);
        let before = sample(now()).unwrap();
        governor.set_sensors(before.clone());
        let decision = governor.observe_admission(moment(at));
        if !decision.run {
            event(json!({"event":"denied","denial":decision.reason}));
            return;
        }
        let bind = TcpListener::bind((ip, 0)).await.unwrap();
        let addr = bind.local_addr().unwrap();
        let cert = frame();
        let pin = sha256(&cert).to_string();
        let key_tls = rustls::pki_types::PrivatePkcs8KeyDer::from(frame()).into();
        let client_pin = kvalah_transport::parse_certificate_pin(&args[6]).unwrap();
        let binding = Enrollment::new(&origin, client_pin, stop.clone());
        let server =
            LocalServer::new_mutual(bind, cert.into(), key_tls, opts(), peer, client_pin).unwrap();
        let key = Arc::new(key);
        let workspace = Arc::new(workspace);
        let control = Arc::new(Mutex::new(
            Journal::new(Connection::open(&dbfile).unwrap()).unwrap(),
        ));
        let pair = Arc::new(Mutex::new(Some((governor, journal))));
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = finished.clone();
        let cloned = pair.clone();
        let close = stop.clone();
        let run=tokio::spawn(server.serve(move|req|{
            let (key,origin,local,workspace,control,slot,done,enrollment,dbfile,policy)=(key.clone(),origin.clone(),local.clone(),workspace.clone(),control.clone(),cloned.clone(),done.clone(),binding.clone(),dbfile.clone(),policy.clone());
            async move {
            tokio::task::spawn_blocking(move||{
            let begin=Instant::now();
            if is_stop(&req){
                let Ok(mut second)=control.try_lock() else{return unavailable()};
                let mut w=Worker{signer:&key,origin:&origin,local,store:&mut second};
                return serve_stop(&mut w,req,&enrollment,now());
            }
            let Some(mut active)=slot.lock().unwrap().take() else{return unavailable()};
            let (governor,journal)=&mut active;
            let measured=now();
            let sensors=sample(measured).unwrap();
            governor.set_sensors(sensors.clone());
            let decision=governor.observe_admission(moment(at));
                let space = kvalah_platform::volume_space(&fs::File::open(&dbfile).unwrap())
        .unwrap()
        .available;
    let d = DeviceSnapshot {
        approved: true,
        drained: false,
        consent: true,
        allowed_workloads: vec![Workload::Offload],
        heartbeat_at: Some(measured),
        transport_age_ms: Some(now().saturating_sub(measured)),
        backend: Some(Backend::NativeCpu),
        runtime: None,
        runtime_observed_at: None,
        model: None,
        calibration_key: None,
        preflight_ok: decision.run,
        preflight_context: None,
        ram_sample_age_ms: Some(now().saturating_sub(measured)),
        gpu_sample_age_ms: None,
        ram_available: sensors.ram_available_bytes,
        ram_reserve: Some(policy.ram_reserve_bytes()),
        vram_free: None,
        vram_reserve: None,
        worker_limit: None,
        memory_pressure: sensors.memory_pressure.unwrap(),
        temperature_c: None,
        temperature_limit_c: None,
        disk_available: Some(space.try_into().unwrap()),
        traffic_remaining: Some(governor.traffic_remaining(Some(Network::Lan))),
        cpu_budget_pct: Some(policy.cpu_target_pct),
        gpu_duty_pct: None,
        governor_allowed: decision.run,
        busy: governor.resources_held(),
    };
            let local_scope=Control::new(Duration::from_secs(10));
            let mut worker=Worker{signer:&key,origin:&origin,local:local.clone(),store:journal};
            let mut host=Host{governor,device:&d,workspace:&workspace,clock:&||moment(at),control:&local_scope};
            let size=req.body().len();
            let stage=match req.uri().path().rsplit('/').next(){Some("offer")=>"offer",Some("execute")=>"execute",Some("reconcile")=>"reconcile",Some("ack")=>"ack",_=>"other"};
            let resp=serve_direct(&mut worker,req,&mut host,&enrollment);
            if stage=="ack"&&resp.status()==200{done.store(true,std::sync::atomic::Ordering::Release);}
            event(json!({"event":"worker","stage":stage,"ms":now(),"status":resp.status().as_u16(),"idle":sensors.idle_s,"onBattery":sensors.on_battery,"ram":sensors.ram_available_bytes,"admission":decision.run,"reason":decision.reason,"bytes":size,"handlingUs":begin.elapsed().as_micros(),"busy":governor.resources_held()}));
            // A panic leaves the slot empty and the journal fenced.
            *slot.lock().unwrap()=Some(active);
            resp
            }).await.unwrap_or_else(|_|unavailable())
            }
        },close));
        event(json!({"event":"enroll","pin":pin,"spki":pk,"endpoint":format!("https://{addr}")}));
        while at.elapsed() < Duration::from_secs(82)
            && !finished.load(std::sync::atomic::Ordering::Acquire)
            && !run.is_finished()
        {
            tokio::time::sleep(Duration::from_millis(180)).await
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        stop.cancel();
        run.await.unwrap().unwrap();
        event(
            json!({"event":"worker_done","acknowledged":finished.load(std::sync::atomic::Ordering::Acquire)}),
        );
        return;
    }
    if args[1] == "serve-synthetic" {
        let peer: Ipv4Addr = args[3].parse().unwrap();
        let wk = PublicIdentity::from_spki_b64(&args[4]).unwrap();
        let wid = wk.digest().to_string();
        let cap = Capability::cpu(args[5].clone(), true);
        let bind = TcpListener::bind((ip, 0)).await.unwrap();
        let addr = bind.local_addr().unwrap();
        let cert = frame();
        let pin = sha256(&cert).to_string();
        let key_tls = rustls::pki_types::PrivatePkcs8KeyDer::from(frame()).into();
        let client_pin = kvalah_transport::parse_certificate_pin(&args[6]).unwrap();
        let binding = Enrollment::new(&wk, client_pin, stop.clone());
        let server =
            LocalServer::new_mutual(bind, cert.into(), key_tls, opts(), peer, client_pin).unwrap();
        let prep = Instant::now();
        let packet = format!("Synthetic QA row {}\n", random()).repeat(256);
        let expected = sha256(packet.as_bytes()).to_string();
        fs::write(scope.join("packet.txt"), &packet).unwrap();
        let ctl = Control::new(Duration::from_secs(5));
        let export = workspace
            .export_text("packet.txt", &wid, &Permit(&wid, &expected), &ctl)
            .unwrap();
        let prep_us = prep.elapsed().as_micros();
        let start = Instant::now();
        let digest = sha256(export.as_bytes()).to_string();
        let local_us = start.elapsed().as_micros();
        assert_eq!(expected, digest);
        let g = Grant {
            id: random(),
            generation: 1,
            nonce: random(),
            expires: now() + 90000,
            result_limit: 4096,
            wall_ms: 10000,
        };
        let assign = Assignment::issue(&key, export, g, cap, now()).unwrap();
        let task = sha256(assign.wire()).to_string();
        let slot = Arc::new(Mutex::new(
            Slot::open(key, wk, assign, journal, now()).unwrap(),
        ));
        let serve = slot.clone();
        let close = stop.clone();
        let run=tokio::spawn(server.serve(move|req|{
       let slot=serve.clone();let binding=binding.clone();async move{
           let started=Instant::now();let size=req.body().len();
           let path=req.uri().path().chars().filter(|ch|ch.is_ascii_alphanumeric()||*ch=='/').take(40).collect::<String>();
           let mut guard=slot.lock().unwrap();
           let resp=guard.handle(req,now(),&binding);
           event(json!({"event":"request","path":path,"requestBytes":size,"responseBytes":resp.body().len(),"status":resp.status().as_u16(),"handlingUs":started.elapsed().as_micros(),"commits":guard.commits,"duplicates":guard.duplicates}));
           resp
       }
    },close));
        event(
            json!({"event":"enroll","pin":pin,"spki":pk,"endpoint":format!("https://{addr}"),"expected":expected,"task":task,"prepUs":prep_us,"localUs":local_us}),
        );
        while at.elapsed() < Duration::from_secs(94)
            && slot.lock().unwrap().duplicates == 0
            && !run.is_finished()
        {
            tokio::time::sleep(Duration::from_millis(200)).await
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        stop.cancel();
        run.await.unwrap().unwrap();
        let s = slot.lock().unwrap();
        event(json!({"event":"origin_done","commits":s.commits,"duplicates":s.duplicates}));
        return;
    }
    assert_eq!(args[1], "worker-synthetic");
    let (client, client_key) = (frame(), frame());
    let policy = Policy {
        pause_on_games: kvalah_platform::game_supported(),
        ..Policy::default()
    };
    let policy_digest = sha256(&serde_json::to_vec(&policy).unwrap()).to_string();
    let local = Capability::cpu(policy_digest.clone(), true);
    let mut governor = Governor::new(policy.clone(), Ledger::default()).unwrap();
    governor.enable_locally(true);
    let before = sample(now()).unwrap();
    governor.set_sensors(before.clone());
    let decision = governor.observe_admission(moment(at));
    event(
        json!({"event":"ready","spki":pk,"clientPin":sha256(&client).to_string(),"policy":policy_digest,"idle":before.idle_s,"battery":before.on_battery,"memory":before.ram_available_bytes,"admission":decision.run,"denial":decision.reason}),
    );
    if !decision.run {
        return;
    }
    let path = std::path::Path::new(&args[3]);
    while !path.exists() && at.elapsed() < Duration::from_secs(100) {
        tokio::time::sleep(Duration::from_millis(200)).await
    }
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() < 1024) {
        event(json!({"event":"bootstrap_unavailable"}));
        return;
    }
    let Some(config) = fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
    else {
        event(json!({"event":"invalid_enrollment"}));
        return;
    };
    let origin = PublicIdentity::from_spki_b64(config["spki"].as_str().unwrap()).unwrap();
    let endpoint = config["endpoint"].as_str().unwrap();
    let pin = config["pin"].as_str().unwrap();
    let cl = outbound(endpoint, pin, ip, client, client_key);
    let peer = Peer::new(cl, stop);
    let send = Instant::now();
    governor.set_sensors(sample(now()).unwrap());
    assert!(
        governor
            .transfer_decision(moment(at), BODY_LIMIT as u64)
            .run
    );
    let delivery = match peer.claim(&key, &origin, &local, now).await {
        Ok(delivery) => delivery,
        Err(refusal) => {
            event(
                json!({"event":"claim_rejected","reason":format!("{refusal:?}"),"elapsedMs":send.elapsed().as_millis()}),
            );
            return;
        }
    };
    let claim_us = send.elapsed().as_micros();
    let wire = &delivery.assignment;
    let input = &delivery.input;
    let ctl = Control::new(Duration::from_secs(10));
    let mut w = Worker {
        signer: &key,
        origin: &origin,
        local: local.clone(),
        store: &mut journal,
    };
    let pending = match w.receive_once(wire, now()).unwrap() {
        Redelivery::New(p) => *p,
        Redelivery::Receipt(r) => {
            let ack = peer.deliver(&r).await.unwrap();
            w.acknowledge(wire, &ack).unwrap();
            event(json!({"event":"reconciled_without_execution"}));
            return;
        }
        Redelivery::Existing(state) => {
            event(json!({"event":"existing","state":state}));
            return;
        }
    };
    if let Some(cancel) = peer.cancellation(wire).await.unwrap() {
        w.cancel(wire, &cancel, now()).unwrap()
    }
    let start = Instant::now();
    let measured = now();
    let sensors = sample(measured).unwrap();
    governor.set_sensors(sensors.clone());
    let decision = governor.observe_admission(moment(at));
    let space = kvalah_platform::volume_space(&fs::File::open(&dbfile).unwrap())
        .unwrap()
        .available;
    let d = DeviceSnapshot {
        approved: true,
        drained: false,
        consent: true,
        allowed_workloads: vec![Workload::Offload],
        heartbeat_at: Some(measured),
        transport_age_ms: Some(claim_us as u64 / 1000),
        backend: Some(Backend::NativeCpu),
        runtime: None,
        runtime_observed_at: None,
        model: None,
        calibration_key: None,
        preflight_ok: decision.run,
        preflight_context: None,
        ram_sample_age_ms: Some(0),
        gpu_sample_age_ms: None,
        ram_available: sensors.ram_available_bytes,
        ram_reserve: Some(policy.ram_reserve_bytes()),
        vram_free: None,
        vram_reserve: None,
        worker_limit: None,
        memory_pressure: sensors.memory_pressure.unwrap(),
        temperature_c: None,
        temperature_limit_c: None,
        disk_available: Some(space.try_into().unwrap()),
        traffic_remaining: Some(governor.traffic_remaining(Some(Network::Lan))),
        cpu_budget_pct: Some(policy.cpu_target_pct),
        gpu_duty_pct: None,
        governor_allowed: decision.run,
        busy: governor.resources_held(),
    };
    event(
        json!({"event":"admitted","run":decision.run,"denial":decision.reason,"idle":sensors.idle_s,"task":sha256(wire).to_string(),"bytes":input.len(),"claimUs":claim_us,"sampleUs":start.elapsed().as_micros()}),
    );
    let run = Instant::now();
    let receipt = w
        .execute(
            pending,
            input,
            &mut Host {
                governor: &mut governor,
                device: &d,
                workspace: &workspace,
                clock: &|| moment(at),
                control: &ctl,
            },
        )
        .unwrap();
    let execute_us = run.elapsed().as_micros();
    assert!(!governor.resources_held());
    let r = Instant::now();
    let lost = peer.deliver(&receipt).await.unwrap();
    let receipt_us = r.elapsed().as_micros();
    // Drop the first reply before local reconciliation. Reopen durable state
    // without a second call to execute.
    drop(journal);
    let mut reopened = Journal::new(Connection::open(&dbfile).unwrap()).unwrap();
    assert_eq!(reopened.after_restart().unwrap(), 0);
    let mut recovered = Worker {
        signer: &key,
        origin: &origin,
        local,
        store: &mut reopened,
    };
    let persisted = recovered.resend(wire).unwrap();
    assert_eq!(persisted, receipt);
    let ack = peer.deliver(&persisted).await.unwrap();
    assert_eq!(lost, ack);
    recovered.acknowledge(wire, &ack).unwrap();
    assert_eq!(reopened.state(wire).unwrap().as_deref(), Some("reconciled"));
    let packet: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
    event(
        json!({"event":"reconciled","digest":sha256(input).to_string(),"bytes":input.len(),"receipt":packet,"assignment":serde_json::from_slice::<serde_json::Value>(wire).unwrap(),"ack":serde_json::from_slice::<serde_json::Value>(&ack).unwrap(),"released":true,"executeInclStoreUs":execute_us,"receiptUs":receipt_us,"resendInclReopenUs":r.elapsed().as_micros()-receipt_us,"elapsedUs":send.elapsed().as_micros()}),
    );
}
#[tokio::main(flavor = "current_thread")]
async fn main() {
    tokio::time::timeout(Duration::from_secs(156), main_lab())
        .await
        .unwrap()
}
