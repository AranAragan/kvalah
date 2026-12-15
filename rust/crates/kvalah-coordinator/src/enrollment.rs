use super::*;
use icu_normalizer::ComposingNormalizer;
use kvalah_core::{DeviceId, SessionId, Sha256Digest};
use kvalah_protocol::dto::{Backend, Registration, RuntimeCheck};
use ring::hmac;
use serde::Deserialize;
use serde_json::{Map, json};

const PAIR_MS: u64 = 600_000;
const CHALLENGE_MS: u64 = 120_000;

pub(crate) struct Device {
    pub key: String,
    pub state: Registration,
    pub session: Option<String>,
    pub heartbeat: Option<u64>,
    pub status: Value,
    pub metrics: Value,
    pub caps: Value,
}

impl Device {
    pub(crate) fn network_quality(&self, at: u64) -> kvalah_scheduler::NetworkQuality {
        network_quality(
            &self.metrics["network_link"],
            self.heartbeat.map(|t| at.saturating_sub(t)),
        )
    }

    pub fn get(conn: &Connection, id: &DeviceId, pending: bool) -> Result<Self> {
        let row = conn.query_row(
            "SELECT public_key,state,session_id,last_heartbeat,status,metrics,capabilities FROM devices WHERE id=?",
            [id.as_str()], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get(2)?,
                r.get(3)?, r.get::<_,Option<String>>(4)?, r.get::<_,Option<String>>(5)?,
                r.get::<_,Option<String>>(6)?)))
            .optional().map_err(sql_error)?;
        let (key, state, session, heartbeat, status, metrics, caps) =
            row.ok_or_else(|| err(ErrorCode::Unauthorized, "unknown device"))?;
        let state = match state.as_str() {
            "active" => Registration::Active,
            "pending" if pending => Registration::Pending,
            "pending" => {
                return Err(err(
                    ErrorCode::PendingApproval,
                    "waiting for administrator approval",
                ));
            }
            "revoked" => return Err(err(ErrorCode::Revoked, "device access was revoked")),
            _ => return Err(err(ErrorCode::Unauthorized, "unknown registration state")),
        };
        let parse = |field: Option<String>| {
            field
                .as_deref()
                .map(decode)
                .transpose()
                .map(|v| v.unwrap_or_default())
        };
        Ok(Self {
            key,
            state,
            session,
            heartbeat,
            status: parse(status)?,
            metrics: parse(metrics)?,
            caps: parse(caps)?,
        })
    }

    pub fn check_session(&self, requested: Option<&str>) -> Result<&str> {
        let active = self.session.as_deref().ok_or_else(|| {
            err(
                ErrorCode::SessionRequired,
                "start a session for this registered device",
            )
        })?;
        if requested != Some(active) {
            return Err(err(
                ErrorCode::SessionSuperseded,
                "another session of this installation is active",
            ));
        }
        Ok(active)
    }
}

#[derive(Deserialize)]
pub(crate) struct PairComplete {
    challenge: String,
    device_id: DeviceId,
    public_key: String,
    alias: String,
    code_mac: String,
    signature: String,
    #[serde(default)]
    capabilities: Value,
    #[serde(default)]
    runtime_version: Value,
}

fn clean_alias(input: &str) -> Result<String> {
    let cleaned: String = ComposingNormalizer::new_nfkc()
        .normalize(input)
        .chars()
        .filter(|c| !matches!(c, '\u{0}'..='\u{1f}' | '<' | '>' | '"' | '\'' | '`' | '\\'))
        .collect();
    let value = text(&json!(cleaned.trim()), 40);
    if value.is_empty() {
        return Err(err(ErrorCode::InvalidSchema, "device alias is required"));
    }
    Ok(value)
}

impl Coordinator {
    pub async fn create_pairing(&self, alias: Option<&str>) -> Result<Value> {
        const SYMBOLS: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
        let code: String = random::<10>()?
            .iter()
            .map(|b| SYMBOLS[*b as usize % SYMBOLS.len()] as char)
            .collect();
        let digest = sha256(code.as_bytes()).to_string();
        let formatted = format!("{}-{}", &code[..5], &code[5..]);
        let id = hex_id::<6>("pair-")?;
        let at = self.now();
        let expires = at.saturating_add(PAIR_MS);
        let alias = alias.map(clean_alias).transpose()?;
        self.write(move |tx| {
            tx.execute("INSERT INTO pairing_codes(id,code_hash,alias_hint,created_at,expires_at) VALUES(?,?,?,?,?)",
                       params![id,digest,alias,at,expires]).map_err(sql_error)?;
            audit(tx, at, "pairing.create", &json!({"id": id}))?;
            event(tx, at, ("info", "pairing.created"), (None,None,None), &json!({"id":id,"expires_at":expires}))?;
            Ok(json!({"id":id,"code":formatted,"expires_at":expires}))
        }).await
    }

    pub(crate) fn pair_start(&self) -> Result<Value> {
        let challenge = STANDARD.encode(random::<24>()?);
        let at = self.now();
        let mut challenges = self
            .challenges
            .lock()
            .map_err(|_| err(ErrorCode::Unavailable, "pairing unavailable"))?;
        challenges.retain(|_, expiration| *expiration >= at);
        if challenges.len() >= 4096 {
            return Err(err(
                ErrorCode::RateLimited,
                "pairing challenge capacity reached",
            ));
        }
        challenges.insert(challenge.clone(), at.saturating_add(CHALLENGE_MS));
        Ok(
            json!({"challenge":challenge,"project_id":self.identity.project,
                  "coordinator_key":self.identity.public,"protocol_version":"2.0"}),
        )
    }

    pub(crate) async fn pair_complete(&self, pair: PairComplete) -> Result<Value> {
        let at = self.now();
        let valid = self
            .challenges
            .lock()
            .map_err(|_| err(ErrorCode::Unavailable, "pairing unavailable"))?
            .remove(&pair.challenge)
            .is_some_and(|expiration| expiration >= at);
        if !valid {
            return Err(err(ErrorCode::PairingExpired, "pairing challenge expired"));
        }
        let id = pair.device_id;
        if !id
            .as_str()
            .strip_prefix("dev-")
            .is_some_and(|s| hex_width(s, 32))
        {
            return Err(err(ErrorCode::InvalidSchema, "bad device_id"));
        }
        let key = PublicIdentity::from_spki_b64(&pair.public_key)
            .map_err(|_| err(ErrorCode::InvalidSchema, "bad public key"))?;
        let alias = clean_alias(&pair.alias)?;
        let preimage = format!(
            "KC2-PAIR\n{}\n{}\n{}\n{}",
            pair.challenge, pair.code_mac, pair.public_key, id
        );
        key.verify(preimage.as_bytes(), &pair.signature)?;
        let mac = STANDARD.decode(&pair.code_mac).unwrap_or_default();
        let message = format!("{}|{}", pair.challenge, pair.public_key);
        let project = self.identity.project.clone();
        let public = self.identity.public.clone();
        self.write(move |tx| {
            let mut lookup = tx.prepare("SELECT id,code_hash FROM pairing_codes WHERE used_at IS NULL AND expires_at>? ORDER BY created_at DESC,id").map_err(sql_error)?;
            let open = lookup.query_map([at], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))
                .map_err(sql_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(sql_error)?;
            if open.is_empty() {
                return Err(err(ErrorCode::PairingExpired, "no active pairing code"));
            }
            let found = open.iter().find(|(_, stored)| stored.parse::<Sha256Digest>().is_ok_and(|digest| {
                let key = hmac::Key::new(hmac::HMAC_SHA256, digest.as_bytes());
                hmac::verify(&key, message.as_bytes(), &mac).is_ok()
            }));
            let Some((code_id, _)) = found else {
                tx.execute("UPDATE pairing_codes SET attempts=attempts+1,expires_at=CASE WHEN attempts>=4 THEN ? ELSE expires_at END WHERE used_at IS NULL AND expires_at>?", params![at,at]).map_err(sql_error)?;
                event(tx, at, ("warn","pairing.failed"), (None,Some(id.as_str()),None), &Value::Null)?;
                return Ok(Err(err(ErrorCode::Unauthorized, "pairing code is wrong")));
            };
            let conflict: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM devices WHERE (id=? AND public_key<>?) OR (public_key=? AND id<>?))",
                params![id.as_str(),pair.public_key,pair.public_key,id.as_str()],|r|r.get(0)).map_err(sql_error)?;
            if conflict {
                return Err(err(ErrorCode::Conflict, "device identity is already enrolled"));
            }
            let caps = sanitize_capabilities(&pair.capabilities);
            tx.execute("UPDATE pairing_codes SET used_at=?,device_id=? WHERE id=?",params![at,id.as_str(),code_id]).map_err(sql_error)?;
            tx.execute("INSERT INTO devices(id,public_key,alias,state,created_at,capabilities,runtime_version) VALUES(?,?,?,'pending',?,?,?)
                ON CONFLICT(id) DO UPDATE SET state='pending',alias=excluded.alias,revoked_at=NULL,session_id=NULL,session_started=NULL,last_heartbeat=NULL,capabilities=excluded.capabilities,runtime_version=excluded.runtime_version",
                params![id.as_str(),pair.public_key,alias,at,record(&caps)?,text(&pair.runtime_version,40)]).map_err(sql_error)?;
            tx.execute("DELETE FROM kvalah_coordinator_heartbeat_v1 WHERE device_id=?", [id.as_str()]).map_err(sql_error)?;
            let duplicate: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM devices WHERE alias=? AND id<>? AND state<>'revoked')",
                params![alias,id.as_str()],|r|r.get(0)).map_err(sql_error)?;
            let fingerprint = key.fingerprint();
            event(tx, at, ("info","device.paired"), (None,Some(id.as_str()),None),
                &json!({"alias":alias,"key_fingerprint":fingerprint,"duplicate_alias":duplicate}))?;
            Ok(Ok(json!({"device_id":id,"state":"pending","project_id":project,"coordinator_key":public,
                         "key_fingerprint":fingerprint,"duplicate_alias":duplicate})))
        }).await?
    }

    pub async fn approve_device(&self, id: DeviceId) -> Result<Value> {
        let at = self.now();
        self.write(move |tx| {
            let changed = tx.execute("UPDATE devices SET state='active',approved_at=? WHERE id=? AND state IN ('pending','active')",
                params![at,id.as_str()]).map_err(sql_error)?;
            if changed != 1 { Device::get(tx,&id,true)?; return Err(err(ErrorCode::Conflict,"device approval changed")); }
            audit(tx, at, "device.approve", &json!({"id": id}))?;
            event(tx, at, ("info","device.approved"), (None,Some(id.as_str()),None), &Value::Null)?;
            Ok(json!({"id":id,"state":"active"}))
        }).await
    }

    pub async fn revoke_device(&self, id: DeviceId) -> Result<Value> {
        let at = self.now();
        let storage = self.storage_delivery.clone();
        self.write(move |tx| {
            let changed = tx.execute("UPDATE devices SET state='revoked',revoked_at=?,revoke_reason='admin',session_id=NULL WHERE id=?",
                params![at,id.as_str()]).map_err(sql_error)?;
            if changed != 1 { return Err(err(ErrorCode::NotFound, "device not found")); }
            tx.execute("UPDATE assignments SET state='open' WHERE state='leased' AND id IN (SELECT assignment_id FROM tasks WHERE device_id=? AND state='leased')",[id.as_str()]).map_err(sql_error)?;
            tx.execute("UPDATE tasks SET state='revoked',reason='device revoked' WHERE device_id=? AND state='leased'",[id.as_str()]).map_err(sql_error)?;
            tx.execute("DELETE FROM kvalah_coordinator_heartbeat_v1 WHERE device_id=?", [id.as_str()]).map_err(sql_error)?;
            audit(tx, at, "device.revoke", &json!({"id": id}))?;
            event(tx, at, ("warn","device.revoked"), (None,Some(id.as_str()),None), &Value::Null)?;
            storage.close_device(&id);
            Ok(json!({"ok":true}))
        }).await
    }

    pub async fn drain_device(&self, id: DeviceId, drain: bool) -> Result<Value> {
        let at = self.now();
        let storage = self.storage_delivery.clone();
        self.write(move |tx| {
            Device::get(tx,&id,true)?;
            tx.execute("UPDATE devices SET status=json_set(coalesce(status,'{}'),'$.drain',json(?)) WHERE id=?",
                params![if drain {"true"} else {"false"},id.as_str()]).map_err(sql_error)?;
            let code=if drain {"device.drain"} else {"device.undrain"};
            audit(tx,at,code,&json!({"id":id}))?;
            event(tx,at,("info",code),(None,Some(id.as_str()),None),&Value::Null)?;
            if drain {
                storage.close_device(&id);
            }
            Ok(json!({"ok":true}))
        }).await
    }

    pub async fn rename_device(&self, id: DeviceId, alias: &str) -> Result<Value> {
        let alias = clean_alias(alias)?;
        let now = self.now();
        self.write(move |tx| {
            let affected = tx
                .execute(
                    "UPDATE devices SET alias=? WHERE id=?",
                    params![alias, id.as_str()],
                )
                .map_err(sql_error)?;
            if affected != 1 {
                return Err(err(ErrorCode::NotFound, "device not found"));
            }
            audit(tx, now, "device.rename", &json!({"id":id,"alias":alias}))?;
            Ok(json!({"ok":true}))
        })
        .await
    }

    pub async fn device_report(&self, id: DeviceId) -> Result<Value> {
        let at = self.now();
        self.read(move |tx| {
            let d=Device::get(tx,&id,true)?;
            Ok(json!({"id":id,"state":d.state,"status":d.status,"metrics":d.metrics,"capabilities":d.caps,
                "heartbeat_age_ms":d.heartbeat.and_then(|stamp| at.checked_sub(stamp)),"session_id":d.session}))
        }).await
    }

    pub(crate) async fn new_session(&self, id: DeviceId) -> Result<Value> {
        let at = self.now();
        let storage = self.storage_delivery.clone();
        let sid: SessionId = hex_id::<12>("ses-")?.parse()?;
        self.write(move |tx| {
            let d = Device::get(tx,&id,true)?;
            if d.session.is_some() && d.heartbeat.and_then(|t| at.checked_sub(t)).is_some_and(|age| age<30_000) {
                event(tx, at, ("warn","device.session_superseded"),(None,Some(id.as_str()),None),&Value::Null)?;
            }
            tx.execute("UPDATE devices SET session_id=?,session_started=?,last_heartbeat=? WHERE id=?",
                params![sid.as_str(),at,at,id.as_str()]).map_err(sql_error)?;
            tx.execute("DELETE FROM kvalah_coordinator_heartbeat_v1 WHERE device_id=?", [id.as_str()]).map_err(sql_error)?;
            // Legacy Worker restores its existing outbox before its next claim. Only
            // the same key can acquire a signed session for this immutable device ID.
            tx.execute("UPDATE kvalah_coordinator_task_session_v1 SET session_id=? WHERE task_id IN
                (SELECT task_id FROM tasks WHERE device_id=? AND state='leased' AND lease_expires_at>?)",
                params![sid.as_str(),id.as_str(),at]).map_err(sql_error)?;
            storage.close_device(&id);
            Ok(json!({"session_id":sid,"state":d.state,"server_time":at,"heartbeat_s":10}))
        }).await
    }

    pub(crate) async fn heartbeat(
        &self,
        id: DeviceId,
        body: Value,
        signed_at: u64,
    ) -> Result<Value> {
        let at = self.now();
        self.write(move |tx| {
            let d=Device::get(tx,&id,true)?;
            let sid=d.check_session(body["session_id"].as_str())?;
            let fresh = tx.execute("INSERT INTO kvalah_coordinator_heartbeat_v1 VALUES(?,?,?)
                ON CONFLICT(device_id) DO UPDATE SET signed_at=excluded.signed_at,session_id=excluded.session_id
                WHERE signed_at<=excluded.signed_at",params![id.as_str(),sid,signed_at]).map_err(sql_error)?;
            if fresh == 0 {
                return Ok(json!({"ok":true,"state":d.state,"server_time":at}));
            }
            let status=&body["status"];
            let status=if status.is_object() { json!({"state":text(&status["state"],40),
                "pause_reason":status["pause_reason"].as_str().map(|_| text(&status["pause_reason"],60)),
                "eligible":status["eligible"]==true,
                "blocking_reason":status["blocking_reason"].as_str().map(|_| text(&status["blocking_reason"],60)),
                "drain":d.status["drain"]==true}) } else { d.status };
            let mut metrics=sanitize_metrics(&body["metrics"]);
            if let Some(map)=metrics.as_object_mut() {
                map.insert("fusion_transport_age_ms".into(),json!(if signed_at<=at.saturating_add(2000) {Some(at.saturating_sub(signed_at)+2000)} else {None}));
            }
            let caps=body["capabilities"].is_object().then(|| record(&sanitize_capabilities(&body["capabilities"]))).transpose()?;
            let version=body["runtime_version"].as_str().filter(|s|!s.is_empty()).map(|_|text(&body["runtime_version"],160));
            tx.execute("UPDATE devices SET last_heartbeat=?,status=?,metrics=?,capabilities=coalesce(?,capabilities),runtime_version=coalesce(?,runtime_version) WHERE id=?",
                params![at,record(&status)?,record(&metrics)?,caps,version,id.as_str()]).map_err(sql_error)?;
            Ok(json!({"ok":true,"state":d.state,"server_time":at}))
        }).await
    }
}

pub(crate) fn network_quality(link: &Value, age: Option<u64>) -> kvalah_scheduler::NetworkQuality {
    let number = |key| link[key].as_u64();
    kvalah_scheduler::NetworkQuality {
        age_ms: age.unwrap_or(u64::MAX),
        samples: usize::try_from(number("rtt_samples").unwrap_or(0)).unwrap_or(0),
        rtt_p95_ms: number("rtt_p95_ms"),
        rtt_p99_ms: number("rtt_p99_ms"),
        jitter_p95_ms: number("jitter_p95_ms"),
        goodput_bytes_s: number("goodput_bytes_s"),
        interrupted: number("interrupted_requests").unwrap_or(0),
        retries: number("retried_requests").unwrap_or(0),
        parts: number("successful_parts").unwrap_or(0),
        recovery_ms: number("last_recovery_ms"),
    }
}

const MEASUREMENTS: &[&str] = &[
    "fusion_opt_in",
    "fusion_duty_pct",
    "fusion_temp_limit",
    "fusion_cache_bytes",
    "fusion_resident_bytes",
    "fusion_worker_limit_bytes",
    "fusion_masked_training",
    "fusion_ram_reserve_bytes",
    "fusion_vram_reserve_bytes",
    "traffic_remaining",
    "ram_available_bytes",
    "ram_free_bytes",
    "ram_sample_age_ms",
    "gpu_sample_age_ms",
    "temperature_c",
    "vram_free_bytes",
    "vram_used_bytes",
    "vram_total_bytes",
    "gpu_utilization_pct",
    "power_w",
    "disk_free_bytes",
    "resident_model",
    "swap_in_bytes_per_sec",
    "swap_out_bytes_per_sec",
];

fn read_hash(input: &Value) -> Option<Sha256Digest> {
    input.as_str().and_then(|s| s.parse().ok())
}

fn cuda_uuid(input: &Value) -> Option<&str> {
    input.as_str().filter(|id| crate::api::uuid(id))
}

pub(crate) fn sanitize_metrics(value: &Value) -> Value {
    let Some(input) = value.as_object() else {
        return Value::Null;
    };
    let mut output = Map::new();
    for key in MEASUREMENTS
        .iter()
        .copied()
        .chain(input.keys().take(40).map(String::as_str))
    {
        if key.len() <= 40
            && key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            && let Some(value) = input
                .get(key)
                .filter(|v| v.is_null() || v.as_f64().is_some_and(f64::is_finite))
        {
            output.insert(key.into(), value.clone());
        }
    }
    for name in [
        "resident_model_digest",
        "evaluation_resident_digest",
        "resident_runtime_fingerprint",
    ] {
        if let Some(value) = input.get(name) {
            output.insert(name.into(), json!(read_hash(value)));
        }
    }
    if let Some(value) = input.get("cuda_device_uuid") {
        output.insert("cuda_device_uuid".into(), json!(cuda_uuid(value)));
    }
    if let Some(link) = input.get("network_link").and_then(Value::as_object) {
        let measurements = [
            ("rtt_samples", 64),
            ("rtt_p50_ms", 60_000),
            ("rtt_p95_ms", 60_000),
            ("rtt_p99_ms", 60_000),
            ("rtt_history_oldest_age_ms", 86_400_000),
            ("rtt_history_latest_age_ms", 86_400_000),
            ("jitter_p95_ms", 60_000),
            ("goodput_bytes_s", 10_000_000_000),
            ("interrupted_requests", 1_000_000_000),
            ("retried_requests", 1_000_000_000),
            ("successful_parts", 1_000_000_000),
            ("last_recovery_ms", 120_000),
        ];
        let bounded = measurements
            .into_iter()
            .filter_map(|(name, limit)| {
                let n = link.get(name)?.as_u64().filter(|&n| n <= limit)?;
                Some((name.into(), json!(n)))
            })
            .collect::<Map<_, _>>();
        output.insert("network_link".into(), Value::Object(bounded));
    }
    if let Some(version) = input.get("fusion_telemetry_version") {
        output.insert(
            "fusion_telemetry_version".into(),
            if version == 1 { json!(1) } else { Value::Null },
        );
    }
    let storage = &value["storage_delivery"];
    if let Some(id) = storage["id"].as_str().filter(|id| crate::api::uuid(id))
        && let Some(phase) = storage["phase"].as_str().filter(|phase| {
            matches!(
                *phase,
                "downloading"
                    | "committed"
                    | "interrupted"
                    | "cancelled"
                    | "waiting_budget"
                    | "blocked_budget"
            )
        })
    {
        let count = |key| {
            storage[key]
                .as_u64()
                .filter(|n| *n <= kvalah_core::MAX_SAFE_INTEGER)
        };
        let budget = &storage["budget"];
        let number = |key: &str| {
            budget[key]
                .as_u64()
                .filter(|n| *n <= kvalah_core::MAX_SAFE_INTEGER)
        };
        let budget = number("required_bytes")
            .zip(number("remaining_bytes"))
            .zip(number("deadline"))
            .map(|((required, remaining), deadline)| {
                json!({"required_bytes":required,"remaining_bytes":remaining,"deadline":deadline,
                    "reset_at":number("reset_at"),"reason":budget["reason"].as_str()
                        .filter(|reason| matches!(*reason, "TRAFFIC_CAP" | "DISK_SPACE"))})
            });
        let error = storage["error"]
            .as_str()
            .and_then(|code| code.parse::<ErrorCode>().ok());
        output.insert(
            "storage_delivery".into(),
            json!({"id":id,"phase":phase,
            "generation":count("generation"),"received_bytes":count("received_bytes"),
            "durable_bytes":count("durable_bytes"),"budget":budget,"error":error}),
        );
    }
    let unified = &value["unified_memory"];
    if unified["version"] == 1 {
        let available = unified["available_bytes"].as_u64();
        let total = unified["total_bytes"].as_u64();
        let reserve = unified["reserve_bytes"].as_u64();
        let pressure = unified["pressure"]
            .as_str()
            .filter(|s| matches!(*s, "normal" | "warning" | "critical"));
        let available = available.filter(|&n| total.is_none_or(|t| n <= t));
        output.insert(
            "unified_memory".into(),
            json!({"version":1,"available_bytes":available,"total_bytes":total,
            "reserve_bytes":reserve,"pressure":pressure,"source":text(&unified["source"],60)}),
        );
    }
    Value::Object(output)
}

pub(crate) fn sanitize_capabilities(value: &Value) -> Value {
    if !value.is_object() {
        return Value::Null;
    }
    let variants = value["variants"]
        .as_array()
        .into_iter()
        .flatten()
        .take(8)
        .map(|v| {
            json!({
                "profile_id":text(&v["profile_id"],60),"variant_id":text(&v["variant_id"],40),
                "files_digest":read_hash(&v["files_digest"])
            })
        })
        .collect::<Vec<_>>();
    let check = serde_json::from_value::<RuntimeCheck>(value["runtime_check"].clone())
        .ok()
        .and_then(|mut r| {
            r.evidence = r.evidence.into_dev8_runtime()?;
            (r.checked_at.get() > 0 && r.app_version == r.evidence.runtime.kvalah).then_some(r)
        });
    let rt =
        serde_json::from_value::<kvalah_protocol::dto::RuntimeIdentity>(value["runtime"].clone())
            .ok();
    let context = value["preflight_max_length"]
        .as_u64()
        // Preserve a measured short Fusion window, without increasing it to
        // the 256-token minimum of the legacy assignment path.
        .filter(|n| {
            matches!(n, 256 | 512)
                || (matches!(n, 64 | 128)
                    && value["fusion_reliable_v1"] == true
                    && value["preflight_ok"] == true
                    && variants.iter().any(|v| {
                        v["files_digest"].is_string()
                            && matches!(
                                (value["backend"].as_str(), v["variant_id"].as_str()),
                                (Some("cuda"), Some("cuda-nf4")) | (Some("mlx"), Some("mlx-4bit"))
                            )
                    }))
        });
    let mut out = json!({"backend":text(&value["backend"],20),"device_name":text(&value["device_name"],60),
        "precision":text(&value["precision"],60),"runtime":rt,"runtime_version":value["runtime_version"].as_str().map(|_|text(&value["runtime_version"],160)),
        "memory_total_bytes":value["memory_total_bytes"].as_f64(),"memory_free_bytes":value["memory_free_bytes"].as_f64(),
        "unified_memory":value["unified_memory"]==true,"fusion_evaluation_v1":value["fusion_evaluation_v1"]==true,
        "runtime_check":check,"fusion_reliable_v1":value["fusion_reliable_v1"]==true,"preflight_ok":value["preflight_ok"]==true,
        "preflight_max_length":context,"preflight_peak_bytes":value["preflight_peak_bytes"].as_u64().filter(|n| (1..=kvalah_core::MAX_SAFE_INTEGER).contains(n)),"variants":variants});
    if value["preflight_ok"] == true
        && value["fusion_reliable_v1"] == true
        && let Some(recorded) = value["preflight_recorded_at"]
            .as_u64()
            .filter(|n| (1..=kvalah_core::MAX_SAFE_INTEGER).contains(n))
    {
        out["preflight_sha256"] = json!(read_hash(&value["preflight_sha256"]));
        out["preflight_recorded_at"] = json!(recorded);
    }
    if value["storage_delivery_v1"] == true {
        out["storage_delivery_v1"] = json!(true);
    }
    if let Some(uuid) = cuda_uuid(&value["cuda_device_uuid"]) {
        out["cuda_device_uuid"] = json!(uuid);
    }
    if value["backend"] == "cuda" {
        let binding = &value["evaluation_hardware"];
        if kvalah_fusion::evaluation::valid_cuda_hardware(binding) {
            out["evaluation_hardware"] = binding.clone();
        } else if let Some(binding) =
            cuda_uuid(&value["cuda_device_uuid"]).and_then(kvalah_fusion::evaluation::cuda_hardware)
        {
            out["evaluation_hardware"] = binding;
        }
    }
    if let Some(build) = value["app_build"].as_str().filter(|s| {
        !s.is_empty()
            && s.len() <= 80
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
    }) {
        out["app_build"] = json!(build);
    }
    out
}

pub(crate) fn backend(value: &Value) -> Option<Backend> {
    serde_json::from_value(value["backend"].clone()).ok()
}

#[cfg(test)]
mod short_context_regression {
    use super::*;
    #[test]
    fn preserve_measured_short_context_without_promotion() {
        for (backend, variant_id) in [("cuda", "cuda-nf4"), ("mlx", "mlx-4bit")] {
            let mut caps = json!({"backend":backend,"preflight_max_length":64,
                "fusion_reliable_v1":true,"preflight_ok":true,
                "variants":[{"variant_id":variant_id,"files_digest":"a".repeat(64)}]});
            for n in [64, 128, 256, 512] {
                caps["preflight_max_length"] = json!(n);
                assert_eq!(sanitize_capabilities(&caps)["preflight_max_length"], n);
            }
            for n in [0, 32, 63, 65, 129, 513] {
                caps["preflight_max_length"] = json!(n);
                assert!(sanitize_capabilities(&caps)["preflight_max_length"].is_null());
            }
            caps["preflight_max_length"] = json!(64);
            for field in ["preflight_ok", "fusion_reliable_v1", "variants", "backend"] {
                let mut invalid = caps.clone();
                invalid[field] = Value::Null;
                assert!(sanitize_capabilities(&invalid)["preflight_max_length"].is_null());
            }
            caps["variants"][0]["files_digest"] = json!("bad");
            assert!(sanitize_capabilities(&caps)["preflight_max_length"].is_null());
        }
    }
}
