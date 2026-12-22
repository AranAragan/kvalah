//! A pending handset consent cannot open a socket before the enrolled MSI approves it.
use crate::{
    CampaignReads, Identity, ReadGrant, bad,
    campaign_readiness::{self, Device, LocalObservation},
    check, hash, hex, planned_wire_window, read_limited,
    short_pages::Role,
};
use kvalah_transport::duplex::DeliveryEvent;
use serde::Deserialize;
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    fs,
    io::{self, Write},
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    scope: String,
    generation: String,
    grant: CampaignReads,
    expires_ms: u64,
    remaining_bytes: u64,
}

fn now_ms() -> io::Result<u64> {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| bad())?
            .as_millis(),
    )
    .map_err(|_| bad())
}

// This is an observation signed by the existing phone identity. It does
// not authorize a transfer or supply settlement to the Android service.
pub(super) struct WireTrace {
    started_at_ms: u64,
    start: Instant,
    stages: RefCell<Vec<(&'static str, u64)>>,
    rejected: Cell<u64>,
}

impl WireTrace {
    pub(super) fn start() -> io::Result<Self> {
        Ok(Self {
            started_at_ms: now_ms()?,
            start: Instant::now(),
            stages: RefCell::new(Vec::new()),
            rejected: Cell::new(0),
        })
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(super) fn observe(&self, event: DeliveryEvent) {
        match event {
            DeliveryEvent::Stage(stage) => {
                let elapsed_ms = self.elapsed_ms();
                self.stages.borrow_mut().push((stage, elapsed_ms));
                println!("{}", json!({"socket_stage":stage,"elapsed_ms":elapsed_ms}));
            }
            DeliveryEvent::RejectedPeer => self.rejected.set(self.rejected.get().saturating_add(1)),
            DeliveryEvent::Connect { .. } => (),
        }
    }

    pub(super) fn finish(
        &self,
        grant: &ReadGrant,
        reserved: u64,
        rx: u64,
        tx: u64,
        result: &io::Result<()>,
    ) -> io::Result<()> {
        let pin = hex(&hash(&Identity::load(false)?.cert));
        let row = json!({
            "schema":1,"run":grant.run(),"subject":grant.subject()?,
            "pid":std::process::id(),"started_at_ms":self.started_at_ms,
            "finished_elapsed_ms":self.elapsed_ms(),"stages":*self.stages.borrow(),
            "rejected_sources":self.rejected.get(),
            "reservation":reserved,"tls_rx":rx,"tls_tx":tx,"ok":result.is_ok(),
            "error":result.as_ref().err().map(|err| json!({
                "kind":format!("{:?}",err.kind()),"os_error":err.raw_os_error(),
            })),
        });
        let seal =
            campaign_readiness::sign_payload(b"KVALAH/MT013/android-wire-trace/1\0", &row, &pin)?;
        let seal: serde_json::Value = serde_json::from_slice(&seal)?;
        println!("{}", json!({"native_wire_receipt":seal}));
        Ok(())
    }
}

fn pending() -> io::Result<(Pending, u64)> {
    let doc: Pending =
        serde_json::from_slice(&read_limited(Path::new("mt013-armed.json"), 48 * 1024)?)?;
    let now = now_ms()?;
    check(doc.expires_ms > now && doc.expires_ms - now <= 900_000)?;
    check(
        doc.grant.role == Role::S21
            && doc
                .generation
                .parse::<u64>()
                .is_ok_and(|value| value != 0 && value.to_string() == doc.generation),
    )?;
    ReadGrant::Campaign(doc.grant.clone()).validate()?;
    let limit = planned_wire_window(u32::try_from(doc.grant.reads.len() + 1).map_err(|_| bad())?)?;
    check(doc.remaining_bytes >= limit)?;
    Ok((doc, limit))
}

fn consumed(generation: &str) -> String {
    format!("mt013-consumed-{generation}")
}

pub(super) fn ready() -> io::Result<()> {
    let (doc, limit) = pending()?;
    check(!Path::new(&consumed(&doc.generation)).try_exists()?)?;
    let pin = hex(&hash(&Identity::load(false)?.cert));
    let binary = std::env::current_exe()?;
    check(fs::metadata(&binary)?.len() <= 64 * 1024 * 1024)?;
    let image = hex(&hash(&fs::read(binary)?));
    let read_grant = ReadGrant::Campaign(doc.grant).subject()?;
    let proof = campaign_readiness::sign_local_observation(LocalObservation {
        role: Role::S21,
        scope: &doc.scope,
        generation: &doc.generation,
        device: Device {
            pin: &pin,
            binary: &image,
            planned_bytes: limit,
            read_grant: Some(&read_grant),
        },
        expires_ms: doc.expires_ms,
        remaining_bytes: doc.remaining_bytes,
        debt_percent_ms: None,
    })?;
    let mut output = io::stdout().lock();
    output.write_all(&proof)?;
    output.write_all(b"\n")
}

fn authorized(msi_pin: &str, reservation: u64) -> io::Result<(Pending, Instant)> {
    let (doc, limit) = pending()?;
    check(reservation == limit)?;
    let grant = ReadGrant::Campaign(doc.grant.clone());
    let bytes = read_limited(Path::new("mt013-start.json"), 8192)?;
    let start = campaign_readiness::mobile_start(&bytes, msi_pin)?;
    let now = now_ms()?;
    check(
        start.scope == doc.scope
            && start.generation == doc.generation
            && start.read_grant == grant.subject()?
            && start.expires_ms <= doc.expires_ms
            && start.expires_ms > now,
    )?;
    Ok((
        doc,
        Instant::now() + Duration::from_millis(start.expires_ms - now),
    ))
}

pub(super) fn check_start(msi_pin: &str, reservation: u64) -> io::Result<()> {
    let (doc, _) = authorized(msi_pin, reservation)?;
    check(!Path::new(&consumed(&doc.generation)).try_exists()?)
}

pub(super) fn consume(msi_pin: &str, reservation: u64) -> io::Result<(ReadGrant, Instant)> {
    let (doc, expiry) = authorized(msi_pin, reservation)?;
    let mut marker = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(consumed(&doc.generation))?;
    marker.write_all(doc.scope.as_bytes())?;
    marker.sync_all()?;
    Ok((ReadGrant::Campaign(doc.grant), expiry))
}
