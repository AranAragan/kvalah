//! Run a public tiny GGUF over two independent CPU RPC engines on loopback.
use kvalah_inference::{
    engine::{EngineTuning, ManagedEngine},
    peer::{
        PeerClient, PeerConfig, PeerFuture, PeerIdentity, PeerListener, PeerProvider, PeerService,
        PeerWorkloads, TunnelClient, WorkloadRequest, error,
    },
    pool::PoolPlan,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const GGUF_SHA256: &str = "270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d";

struct CpuWorkload(SocketAddr);

impl PeerWorkloads for CpuWorkload {
    fn runtime_info(&self) -> Value {
        json!({"models":[],"runtimeVerified":false,"rpc":{"build":"b12651","devices":[{"name":"CPU"}]}})
    }
    fn activity(&self) -> Value {
        json!({"roles":[]})
    }
    fn rpc_address(&self) -> Option<SocketAddr> {
        Some(self.0)
    }
    fn proxy(&self, _: WorkloadRequest) -> PeerFuture {
        Box::pin(async { error(hyper::StatusCode::FORBIDDEN, "CPU RPC fixture only") })
    }
}

fn identity(index: u8) -> PeerIdentity {
    PeerIdentity {
        id: format!("lab-rpc-{index:02}"),
        name: format!("CPU fixture {index}"),
        version: "lab".into(),
        platform: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
    }
}

fn local(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn free_port() -> io::Result<u16> {
    let probe = std::net::TcpListener::bind(local(0))?;
    Ok(probe.local_addr()?.port())
}

struct Worker {
    process: ManagedEngine,
    peer: PeerListener,
    tunnel: TunnelClient,
}

impl Worker {
    async fn start(
        rpc: &Path,
        root: &Path,
        index: u8,
        cancel: CancellationToken,
    ) -> io::Result<Self> {
        let engine_address = local(free_port()?);
        let process = ManagedEngine::start_rpc(
            rpc,
            engine_address.port(),
            false,
            Some(1),
            &["CPU".into()],
            cancel.clone(),
        )?;
        process
            .wait_rpc(engine_address.port(), Duration::from_secs(10))
            .await?;
        let profile = root.join(format!("worker-{index}"));
        fs::create_dir(&profile)?;
        let service = Arc::new(PeerService::open(
            &profile,
            identity(index),
            PeerConfig {
                tasks: false,
                rpc: true,
                provider: PeerProvider::Ollama,
                response_minutes: 10,
            },
            Arc::new(CpuWorkload(engine_address)),
        )?);
        let code = service.pairing_code()?;
        let peer = PeerListener::bind(&[local(0)], service, cancel.clone()).await?;
        let endpoint = peer.endpoints()[0];
        let host = PeerClient::new()?;
        let paired = host
            .pair(endpoint, &identity(99), &code, Some(&identity(index).id))
            .await?;
        assert_eq!(host.info(&paired.peer).await?["rpc"]["running"], true);
        let tunnel = TunnelClient::bind(endpoint, paired.peer.token, cancel).await?;
        Ok(Self {
            process,
            peer,
            tunnel,
        })
    }

    async fn close(self) -> io::Result<()> {
        self.peer.close().await?;
        self.tunnel.close().await?;
        self.process.shutdown().await?;
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [llama, rpc, fixture, out] = args.as_slice() else {
        return Err(io::Error::other(
            "usage: native_cpu_rpc LLAMA_SERVER GGML_RPC_SERVER PUBLIC_GGUF RESULT_JSON",
        ));
    };
    let llama = llama.canonicalize()?;
    let rpc = rpc.canonicalize()?;
    let model = fixture.canonicalize()?;
    let digest: String = Sha256::digest(fs::read(&model)?)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(digest, GGUF_SHA256);
    let temp = kvalah_platform::private_tempdir()?;
    let cancel = CancellationToken::new();
    let left = Worker::start(&rpc, temp.path(), 0, cancel.clone()).await?;
    let right = Worker::start(&rpc, temp.path(), 1, cancel.clone()).await?;
    let port = free_port()?;
    let mut token = [0_u8; 24];
    getrandom::fill(&mut token).map_err(|_| io::Error::other("test key unavailable"))?;
    let key = token
        .into_iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let observed = ManagedEngine::list_devices(
        &llama,
        &[left.tunnel.address(), right.tunnel.address()],
        cancel.clone(),
    )
    .await?;
    let plan: PoolPlan = serde_json::from_value(json!({
        "model":model,"port":port,"ctx":512,"localGpu":false,"alias":"tiny-cpu","apiKey":key,
        "rpc":[left.tunnel.address(),right.tunnel.address()],
    }))?;
    let start = Instant::now();
    let process = ManagedEngine::start_pool(
        &llama,
        plan,
        EngineTuning {
            threads: Some(1),
            verbose: true,
            ..EngineTuning::default()
        },
        cancel,
    )?;
    let workers = [&left, &right];
    let ready = process
        .wait_health(port, &key, || {
            workers
                .iter()
                .map(|w| {
                    let stats = w.tunnel.stats();
                    stats.bytes_up + stats.bytes_down
                })
                .sum()
        })
        .await;
    let ready = match ready {
        Ok(ready) => ready,
        Err(error) => return Err(io::Error::other(format!("{error}: {:?}", process.log(15)))),
    };
    let load_ms = start.elapsed().as_secs_f64() * 1000.0;
    let base = format!("http://127.0.0.1:{port}/completion");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(io::Error::other)?;
    let before = workers.map(|worker| worker.tunnel.stats());
    let start = Instant::now();
    let reply = client
        .post(&base)
        .bearer_auth(&key)
        .json(&json!({
            "prompt":"Once upon a time","n_predict":8,"seed":42,"temperature":0,"cache_prompt":false
        }))
        .send()
        .await
        .map_err(io::Error::other)?;
    assert!(reply.status().is_success());
    let payload: Value = reply.json().await.map_err(io::Error::other)?;
    let response_ms = start.elapsed().as_secs_f64() * 1000.0;
    let assignments: Vec<_> = process
        .placements()
        .into_iter()
        .filter(|line| line.contains("layer ") && line.contains("assigned to device RPC"))
        .collect();
    assert!(
        assignments.iter().any(|line| line.contains("RPC0")),
        "{assignments:?}"
    );
    assert!(
        assignments.iter().any(|line| line.contains("RPC1")),
        "{assignments:?}"
    );
    let measured: Vec<_> = workers
        .iter()
        .zip(before)
        .map(|(w, before)| {
            let after = w.tunnel.stats();
            let up = after.bytes_up - before.bytes_up;
            let down = after.bytes_down - before.bytes_down;
            assert!(up > 0 && down > 0, "no traffic observed from one worker");
            json!({"connections":after.connections,"bytes_up":up,"bytes_down":down})
        })
        .collect();
    assert_eq!(payload["tokens_predicted"], 8);
    right.close().await?;
    let peer_loss = client
        .post(&base)
        .bearer_auth(&key)
        .timeout(Duration::from_secs(8))
        .json(
            &json!({"prompt":"A new request after worker loss","n_predict":4,"cache_prompt":false}),
        )
        .send()
        .await;
    let failure = match peer_loss {
        Ok(response) => {
            assert!(
                !response.status().is_success(),
                "RPC pool served a new request without the full topology"
            );
            json!({"http":response.status().as_u16()})
        }
        Err(e) => {
            assert!(
                !e.is_timeout(),
                "peer loss remained unresolved until test timeout"
            );
            json!({"transport_closed":true})
        }
    };
    let running_after_loss = process.running();
    process.shutdown().await?;
    left.close().await?;
    fs::write(
        out,
        serde_json::to_vec_pretty(&json!({
            "status":"PASS","physical":"NOT RUN","scope":"Native Rust pairing, Peer HTTP, authenticated TCP forwarding and llama.cpp child ownership on loopback",
            "model_sha256":GGUF_SHA256,"llama_build":"b12651","model_placement":assignments,
            "text":payload["content"],"completion_tokens":payload["tokens_predicted"],"timings":payload["timings"],
            "pool_context":ready.context,"model_load_ms":load_ms,"response_ms":response_ms,"tunnels":measured,
            "peer_loss":failure,"pool_alive_when_loss_observed":running_after_loss,"shutdown_confirmed":true,
        "observed_devices":observed,
        }))?,
    )?;
    Ok(())
}
