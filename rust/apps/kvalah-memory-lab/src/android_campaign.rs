//! A pending handset consent cannot open a socket before the enrolled MSI approves it.
use crate::{
    Identity, ReadGrant, bad,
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
    grant: ReadGrant,
    expires_ms: u64,
    remaining_bytes: u64,
}

#[derive(Clone, Copy)]
pub(super) enum Purpose {
    Campaign,
    UiQualification,
}

impl Purpose {
    fn pending(self) -> &'static str {
        match self {
            Self::Campaign => "mt013-armed.json",
            Self::UiQualification => "mt013-ui-armed.json",
        }
    }

    fn token(self) -> &'static str {
        match self {
            Self::Campaign => "mt013-start.json",
            Self::UiQualification => "mt013-ui-start.json",
        }
    }

    fn consumption(self, generation: &str) -> String {
        match self {
            Self::Campaign => format!("mt013-consumed-{generation}"),
            Self::UiQualification => "mt013-ui-qualification-used-v1".into(),
        }
    }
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
    exporter_binding: Cell<Option<[u8; 32]>>,
}

impl WireTrace {
    pub(super) fn start() -> io::Result<Self> {
        Ok(Self {
            started_at_ms: now_ms()?,
            start: Instant::now(),
            stages: RefCell::new(Vec::new()),
            rejected: Cell::new(0),
            exporter_binding: Cell::new(None),
        })
    }

    pub(super) fn bind(&self, exporter_binding: [u8; 32]) {
        self.exporter_binding.set(Some(exporter_binding));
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
            "exporter_binding":self.exporter_binding.get().map(|bytes| hex(&bytes)),
            "error":result.as_ref().err().map(|err| json!({
                "kind":format!("{:?}",err.kind()),"os_error":err.raw_os_error(),
            })),
        });
        let seal =
            campaign_readiness::sign_payload(campaign_readiness::ANDROID_WIRE_TRACE, &row, &pin)?;
        let seal: serde_json::Value = serde_json::from_slice(&seal)?;
        println!("{}", json!({"native_wire_receipt":seal}));
        Ok(())
    }
}

fn pending(purpose: Purpose) -> io::Result<(Pending, u64)> {
    let doc: Pending =
        serde_json::from_slice(&read_limited(Path::new(purpose.pending()), 48 * 1024)?)?;
    let now = now_ms()?;
    check(doc.expires_ms > now && doc.expires_ms - now <= 900_000)?;
    check(
        doc.generation
            .parse::<u64>()
            .is_ok_and(|value| value != 0 && value.to_string() == doc.generation),
    )?;
    let limit =
        planned_wire_window(u32::try_from(doc.grant.reads().len() + 1).map_err(|_| bad())?)?;
    match (purpose, &doc.grant) {
        (Purpose::Campaign, ReadGrant::Campaign(grant)) if grant.role == Role::S21 => {
            doc.grant.validate()?;
        }
        (Purpose::UiQualification, grant) => crate::fragment::phone_ui_qualification(grant, limit)?,
        _ => return Err(bad()),
    }
    check(doc.remaining_bytes >= limit)?;
    Ok((doc, limit))
}

pub(super) fn ready(
    purpose: Purpose,
    generation: &str,
    observed_ms: &str,
    remaining_bytes: &str,
) -> io::Result<()> {
    let exact_count = |value: &str| {
        value
            .parse::<u64>()
            .ok()
            .filter(|count| count.to_string() == value)
            .ok_or_else(bad)
    };
    let observed_ms = exact_count(observed_ms)?;
    let remaining_bytes = exact_count(remaining_bytes)?;
    let (doc, limit) = pending(purpose)?;
    check(
        doc.generation == generation
            && remaining_bytes >= limit
            && !Path::new(&purpose.consumption(&doc.generation)).try_exists()?,
    )?;
    let pin = hex(&hash(&Identity::load(false)?.cert));
    let binary = std::env::current_exe()?;
    check(fs::metadata(&binary)?.len() <= 64 * 1024 * 1024)?;
    let image = hex(&hash(&fs::read(binary)?));
    let read_grant = doc.grant.subject()?;
    let proof = campaign_readiness::sign_measured_local_observation(
        LocalObservation {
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
            remaining_bytes,
            debt_percent_ms: None,
        },
        observed_ms,
    )?;
    let mut output = io::stdout().lock();
    output.write_all(&proof)?;
    output.write_all(b"\n")
}

pub(super) struct StartTimes {
    pub(super) execution_until: Instant,
    fresh_until: Instant,
    issued_ms: u64,
    fresh_until_ms: u64,
}

impl StartTimes {
    pub(super) fn check_before_listen(&self) -> io::Result<()> {
        let now = now_ms()?;
        if (self.issued_ms..=self.fresh_until_ms).contains(&now)
            && Instant::now() <= self.fresh_until
        {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Android readiness expired before listen",
            ))
        }
    }
}

fn authorized(
    purpose: Purpose,
    msi_pin: &str,
    reservation: u64,
) -> io::Result<(Pending, StartTimes)> {
    let (doc, limit) = pending(purpose)?;
    check(reservation == limit)?;
    let grant = doc.grant.subject()?;
    let bytes = read_limited(Path::new(purpose.token()), 8192)?;
    let checked_at = Instant::now();
    let now = now_ms()?;
    let (scope, generation, subject, expires_ms, issued_ms, fresh_until_ms) = match purpose {
        Purpose::Campaign => {
            let start = campaign_readiness::mobile_start(&bytes, msi_pin, now)?;
            (
                start.scope,
                start.generation,
                start.read_grant,
                start.expires_ms,
                start.issued_ms,
                start.fresh_until_ms,
            )
        }
        Purpose::UiQualification => {
            let start = campaign_readiness::ui_mobile_start(&bytes, msi_pin, now)?;
            (
                start.scope,
                start.generation,
                start.read_grant,
                start.expires_ms,
                start.issued_ms,
                start.fresh_until_ms,
            )
        }
    };
    check(
        scope == doc.scope
            && generation == doc.generation
            && subject == grant
            && expires_ms <= doc.expires_ms
            && expires_ms > now,
    )?;
    Ok((
        doc,
        StartTimes {
            execution_until: checked_at + Duration::from_millis(expires_ms - now),
            fresh_until: checked_at + Duration::from_millis(fresh_until_ms - now),
            issued_ms,
            fresh_until_ms,
        },
    ))
}

pub(super) fn check_start(purpose: Purpose, msi_pin: &str, reservation: u64) -> io::Result<()> {
    let (doc, _) = authorized(purpose, msi_pin, reservation)?;
    check(!Path::new(&purpose.consumption(&doc.generation)).try_exists()?)
}

pub(super) fn consume(
    purpose: Purpose,
    msi_pin: &str,
    reservation: u64,
) -> io::Result<(ReadGrant, StartTimes)> {
    let (doc, times) = authorized(purpose, msi_pin, reservation)?;
    let mut marker = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(purpose.consumption(&doc.generation))?;
    marker.write_all(doc.scope.as_bytes())?;
    marker.sync_all()?;
    Ok((doc.grant, times))
}
