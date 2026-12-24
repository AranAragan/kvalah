//! Offline replay of signed reads, sealed pages and CUDA consumption.
pub mod full_arm;

use crate::{
    LEN, hash, head, hex, parse_id,
    short_campaign::{self, CudaObservation, ScoredRows, VerifiedRead},
    short_pages::{PROTOCOL, Role, Selection},
    signed, vector, verify_page_proof,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};
use x509_parser::prelude::{FromDer, X509Certificate};

const PEERS: [Role; 3] = [Role::Rog, Role::Mac, Role::S21];
const TIMESTAMPS: [&str; 4] = ["received_at_ms", "use_at_ms", "terminal_ms", "release_ms"];

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn ensure(predicate: bool, reason: &'static str) -> io::Result<()> {
    if predicate {
        Ok(())
    } else {
        Err(invalid(reason))
    }
}

fn text<'a>(value: &'a Value, field: &str) -> io::Result<&'a str> {
    value[field]
        .as_str()
        .ok_or_else(|| invalid("missing traffic identity field"))
}

fn count(value: &Value) -> Option<u64> {
    value.as_u64().filter(|value| *value < (1_u64 << 53))
}

fn index(value: &Value) -> Option<usize> {
    count(value).and_then(|value| usize::try_from(value).ok())
}

fn id(value: &Value) -> io::Result<&str> {
    let value = value
        .as_str()
        .ok_or_else(|| invalid("missing fragment digest"))?;
    ensure(hex(&parse_id(value)?) == value, "noncanonical digest")?;
    Ok(value)
}

fn hex_body(text: &str, maximum: usize) -> io::Result<Vec<u8>> {
    ensure(
        !text.is_empty()
            && text.len().is_multiple_of(2)
            && text.len() <= maximum * 2
            && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "invalid transcript encoding",
    )?;
    (0..text.len())
        .step_by(2)
        .map(|offset| u8::from_str_radix(&text[offset..offset + 2], 16).map_err(io::Error::other))
        .collect()
}

fn bytes(value: &Value, maximum: usize) -> io::Result<Vec<u8>> {
    let encoded = value
        .as_str()
        .ok_or_else(|| invalid("missing encoded traffic evidence"))?;
    ensure(
        encoded.len() <= maximum.div_ceil(3) * 4,
        "encoded traffic evidence exceeds its limit",
    )?;
    let raw = STANDARD.decode(encoded).map_err(io::Error::other)?;
    ensure(
        !raw.is_empty() && raw.len() <= maximum && STANDARD.encode(&raw) == encoded,
        "noncanonical traffic evidence encoding",
    )?;
    Ok(raw)
}

fn tls(value: &Value) -> io::Result<[u64; 2]> {
    let pair: [u64; 2] = serde_json::from_value(value.clone())?;
    ensure(
        pair.iter().all(|&n| n < (1_u64 << 53)),
        "traffic meter overflow",
    )?;
    Ok(pair)
}

#[derive(Debug)]
pub struct Transcript {
    pin: String,
    binding: String,
    reads: Vec<String>,
    tls: [u64; 2],
}

impl Transcript {
    pub fn exporter_binding(&self) -> &str {
        &self.binding
    }

    pub(crate) fn binds_receiver(&self, pin: &str, binding: &str, reads: &[String]) -> bool {
        self.pin == pin && self.binding == binding && self.reads == reads
    }

    pub fn direction(&self) -> Direction {
        Direction {
            reads: self.reads.len(),
            tls_rx: self.tls[0],
            tls_tx: self.tls[1],
        }
    }
}

pub fn verify_transcript(
    raw: &[u8],
    pin: &str,
    mut read_body: impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> io::Result<Transcript> {
    ensure(
        raw.len() <= 8 * 1024 * 1024,
        "signed transcript exceeds its limit",
    )?;
    let lines = std::str::from_utf8(raw).map_err(io::Error::other)?;
    let mut lines = lines.trim_end().lines();
    let open: Value = serde_json::from_str(
        lines
            .next()
            .ok_or_else(|| invalid("missing peer session"))?,
    )?;
    let certificate = hex_body(text(&open, "certificate")?, 2048)?;
    ensure(
        hex(&hash(&certificate)) == pin && open["paired"] == pin,
        "transcript certificate differs from pin",
    )?;
    let (rest, leaf) = X509Certificate::from_der(&certificate).map_err(io::Error::other)?;
    ensure(
        rest.is_empty() && leaf.verify_signature(None).is_ok(),
        "invalid transcript certificate",
    )?;
    let key = UnparsedPublicKey::new(
        &ECDSA_P256_SHA256_ASN1,
        leaf.public_key().subject_public_key.data.as_ref(),
    );
    let binding = id(&open["binding"])?;
    let context = parse_id(PROTOCOL)?;
    let mut meter = tls(&open["tls"])?;
    let mut reads = Vec::new();
    let mut closed = false;
    let mut last_window = (0, 0, None);
    for (sequence, line) in lines.enumerate() {
        ensure(
            !closed && sequence < 65536,
            "data after terminal X or too many operations",
        )?;
        let event: Value = serde_json::from_str(line)?;
        ensure(
            index(&event["seq"]) == Some(sequence)
                && count(&event["elapsed_us"]).is_some()
                && count(&event["status"]) == Some(1),
            "invalid signed G/X sequence or status",
        )?;
        let op = match event["op"].as_str() {
            Some("G") => b'G',
            Some("X") => b'X',
            _ => return Err(invalid("qualification expects only G/X")),
        };
        let first = match event.get("first") {
            Some(value) => {
                index(value).ok_or_else(|| invalid("invalid transcript window start"))?
            }
            None => sequence,
        };
        let length = match event.get("count") {
            Some(value) => {
                index(value).ok_or_else(|| invalid("invalid transcript window count"))?
            }
            None => 1,
        };
        ensure(
            (1..=16).contains(&length) && first <= sequence && sequence - first < length,
            "invalid G/X window",
        )?;
        if first == sequence {
            ensure(
                last_window.0 + last_window.1 == sequence,
                "previous G/X window is incomplete",
            )?;
            last_window = (first, length, Some(op));
        } else {
            ensure(
                last_window == (first, length, Some(op)),
                "operations disagree within a window",
            )?;
        }
        let later = tls(&event["tls"])?;
        ensure(
            later.iter().zip(meter).all(|(&new, old)| {
                if first == sequence {
                    new > old
                } else {
                    new >= old
                }
            }),
            "nonmonotonic TLS counters",
        )?;
        meter = later;
        let object = id(&event["id"])?;
        let digest = parse_id(object)?;
        let signature = hex_body(text(&event, "signature")?, 72)?;
        let request = head(sequence as u32, op, &context, &digest);
        key.verify(&signed(&parse_id(binding)?, &request, 1), &signature)
            .map_err(|_| invalid("invalid signed G/X receipt"))?;
        if op == b'X' {
            ensure(length == 1 && digest == [0; 32], "invalid terminal X")?;
            closed = true;
        } else {
            vector(&read_body(object)?, &digest)?;
            reads.push(object.to_owned());
        }
    }
    ensure(
        closed && !reads.is_empty(),
        "signed G followed by terminal X is required",
    )?;
    Ok(Transcript {
        pin: pin.into(),
        binding: binding.into(),
        reads,
        tls: meter,
    })
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeAnchor {
    pub generation: String,
    pub route: String,
    pub broker_pin: String,
    pub accepted_sha256: String,
    pub settlement_sha256: String,
    pub timeline_sha256: String,
    pub session: String,
    pub frame_key: String,
}

pub(crate) fn check_pinned(value: &Value, limit: usize, pin: &str) -> io::Result<Vec<u8>> {
    let raw = bytes(value, limit)?;
    ensure(
        hex(&hash(&raw)) == pin,
        "traffic evidence bytes differ from their anchor",
    )?;
    Ok(raw)
}

fn peer_role(value: &Value) -> io::Result<Role> {
    Ok(serde_json::from_value(value.clone())?)
}

fn consumed_row(
    proof: &Value,
    page: &Value,
    row: &Value,
    generation: &str,
    route: &str,
    mode: Selection,
) -> io::Result<()> {
    let mut seen = BTreeSet::new();
    let mut reads = Vec::new();
    for position in page["positions"]
        .as_array()
        .ok_or_else(|| invalid("missing sealed positions"))?
    {
        let role = peer_role(&position["role"])?;
        let object = text(&position["read"], "object")?;
        if seen.insert((role, object)) {
            reads.push(VerifiedRead {
                role,
                object: object.into(),
                generation: generation.into(),
                bytes: LEN,
            });
        }
    }
    let field = |name| index(&row[name]).ok_or_else(|| invalid("invalid CUDA observed position"));
    let observation = CudaObservation {
        generation: generation.into(),
        route: route.into(),
        selection: mode,
        row: field("row")?,
        source_index: field("source_index")?,
        row_hash: text(row, "row_hash")?.into(),
        digest: text(row, "digest")?.into(),
        read_bytes: field("read_bytes")?,
        hits: field("hits")?,
        page_tensor_device: text(row, "page_tensor_device")?.into(),
        compute_device: text(row, "compute_device")?.into(),
        logits: serde_json::from_value(row["logits"].clone())?,
    };
    short_campaign::admit_cuda_use(proof, &reads, &observation)?;
    short_campaign::verify_consumed_fragment(page, row)
}

fn verify_pages(
    application: &Value,
    proof: &Value,
    anchor: &ProbeAnchor,
    transcripts: &BTreeMap<Role, Transcript>,
    rows: &[Value],
    mode: Selection,
) -> io::Result<()> {
    let pages = proof["pages"]
        .as_array()
        .ok_or_else(|| invalid("missing sealed pages"))?;
    let bodies = application["pages"]
        .as_array()
        .ok_or_else(|| invalid("missing consumed pages"))?;
    ensure(
        pages.len() == 3 && bodies.len() == pages.len() && rows.len() == pages.len(),
        "expected three consumed and scored pages",
    )?;
    let mut used: BTreeMap<Role, BTreeSet<usize>> = PEERS
        .into_iter()
        .map(|role| (role, BTreeSet::new()))
        .collect();
    let mut runs = BTreeMap::new();
    let mut cache_references = BTreeMap::<Role, usize>::new();
    let mut last_kernel_end = 0_u64;
    for (ordinal, ((page, encoded), row)) in pages.iter().zip(bodies).zip(rows).enumerate() {
        let body = check_pinned(encoded, 192 * LEN, text(page, "row_digest")?)?;
        let positions = page["positions"]
            .as_array()
            .ok_or_else(|| invalid("missing sealed positions"))?;
        ensure(
            index(&page["bytes"]) == Some(body.len()) && body.len() == positions.len() * LEN,
            "sealed page length disagrees with consumed bytes",
        )?;
        let mut within_page = BTreeMap::new();
        for (position, entry) in positions.iter().enumerate() {
            let object = id(&entry["object"])?;
            vector(
                &body[position * LEN..(position + 1) * LEN],
                &parse_id(object)?,
            )?;
            let read = &entry["read"];
            ensure(
                index(&entry["position"]) == Some(position) && read["object"] == object,
                "fragment bytes differ from the consumed position",
            )?;
            let role = peer_role(&entry["role"])?;
            if role == Role::Msi {
                ensure(
                    read["local_verified"] == true,
                    "missing local fragment verification",
                )?;
                continue;
            }
            let transcript = transcripts
                .get(&role)
                .ok_or_else(|| invalid("missing provider transcript"))?;
            let sequence =
                index(&read["sequence"]).ok_or_else(|| invalid("missing signed read sequence"))?;
            let run = text(read, "run")?;
            ensure(
                read["generation"] == anchor.generation
                    && read["binding"] == transcript.binding
                    && transcript.reads.get(sequence).map(String::as_str) == Some(object)
                    && run.len() == 16
                    && run.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "page position is not backed by its provider's signed G",
            )?;
            ensure(
                *runs.entry(role).or_insert(run) == run,
                "provider run changed between pages",
            )?;
            if let Some(prior) = within_page.insert((role, object), read) {
                ensure(
                    prior == read,
                    "repeated position points to a different signed read",
                )?;
                continue;
            }
            let used = used
                .get_mut(&role)
                .ok_or_else(|| invalid("unexpected provider role"))?;
            let hit = used.contains(&sequence);
            ensure(
                match mode {
                    Selection::ScoreShortCacheV1 => read["cache_hit"].as_bool() == Some(hit),
                    _ => !hit && read.get("cache_hit").is_none(),
                } && (hit || sequence == used.len()),
                "cache provenance or signed read order disagrees",
            )?;
            used.insert(sequence);
            if hit {
                *cache_references.entry(role).or_default() += 1;
            }
        }
        let started = text(row, "kernel_started_ns")?
            .parse::<u64>()
            .map_err(io::Error::other)?;
        let finished = text(row, "kernel_finished_ns")?
            .parse::<u64>()
            .map_err(io::Error::other)?;
        ensure(
            index(&row["row"]) == Some(ordinal) && last_kernel_end <= started && started < finished,
            "CUDA timing or row order disagrees",
        )?;
        consumed_row(proof, page, row, &anchor.generation, &anchor.route, mode)?;
        last_kernel_end = finished;
    }
    ensure(
        PEERS
            .iter()
            .all(|role| used[role].len() == transcripts[role].reads.len()),
        "a signed G was not applied to a page",
    )?;
    if mode == Selection::ScoreShortCacheV1 {
        // This evidence is for the registered qualification of [1,2,3].
        // A repeated position within one page was already excluded above.
        let expected = [(Role::Rog, 13, 1), (Role::Mac, 15, 0), (Role::S21, 12, 3)];
        ensure(
            expected.into_iter().all(|(role, reads, hits)| {
                used[&role].len() == reads
                    && cache_references.get(&role).copied().unwrap_or(0) == hits
            }),
            "cache qualification disagrees with the registered per-provider read and reuse counts",
        )?;
    }
    Ok(())
}

#[derive(Serialize)]
pub struct Direction {
    pub reads: usize,
    pub tls_rx: u64,
    pub tls_tx: u64,
}

/// Reconstructs the bound traffic proof without contacting a device.
pub fn verify_application(
    document: &Value,
    desktop: &str,
    pins: &BTreeMap<String, String>,
    anchor: &ProbeAnchor,
    transcripts: &BTreeMap<Role, Transcript>,
    reference: &Value,
) -> io::Result<BTreeMap<Role, Direction>> {
    ensure(
        index(&document["rows_scored"]) == Some(3)
            && anchor
                .generation
                .parse::<u64>()
                .is_ok_and(|n| n > 0 && n.to_string() == anchor.generation)
            && !anchor.session.is_empty()
            && transcripts.len() == PEERS.len(),
        "incomplete traffic scope",
    )?;
    let mut bindings = BTreeSet::new();
    for role in PEERS {
        let transcript = transcripts
            .get(&role)
            .ok_or_else(|| invalid("missing signed provider transcript"))?;
        ensure(
            pins.get(role.name()) == Some(&transcript.pin)
                && bindings.insert(transcript.binding.as_str()),
            "provider pin or duplicated TLS binding",
        )?;
    }
    let app = &document["application"];
    let accepted: Value = serde_json::from_slice(&check_pinned(
        &app["accepted"],
        32768,
        &anchor.accepted_sha256,
    )?)?;
    let binding = &accepted["binding"];
    ensure(
        binding["generation"] == anchor.generation
            && binding["route"] == anchor.route
            && binding["desktop"] == desktop
            && PEERS
                .iter()
                .all(|role| binding["peers"][role.name()] == pins[role.name()]),
        "accepted result scope differs",
    )?;
    let leaf = check_pinned(&app["broker_leaf"], 2048, &anchor.broker_pin)?;
    let raw = check_pinned(&app["page_seal"], 128 * 1024, id(&accepted["page_seal"])?)?;
    let proof = verify_page_proof(&leaf, &raw)?;
    let (mode, format) = match binding["selection"].as_str() {
        Some("score-short-four") => (Selection::ScoreShortFour, "kvalah.mt012.short-accepted/1"),
        Some("score-short-cache-v1") => (
            Selection::ScoreShortCacheV1,
            "kvalah.mt013.cache-qualification-accepted/1",
        ),
        _ => return Err(invalid("unexpected traffic qualification mode")),
    };
    ensure(
        proof["generation"] == anchor.generation
            && proof["route"] == anchor.route
            && proof["selection"] == binding["selection"]
            && proof["broker"] == true
            && accepted["format"] == format
            && count(&accepted["accepted_at"]).is_some(),
        "page seal scope differs",
    )?;
    let scored: ScoredRows = serde_json::from_value(accepted["scored"].clone())?;
    ensure(
        scored.pid > 0
            && scored.session == anchor.session
            && scored.rows.len() == 3
            && scored.terminal["steps"] == 3
            && scored.terminal["pid"] == scored.pid
            && scored.terminal["frozen"] == true
            && scored
                .frames
                .iter()
                .all(|frame| frame["key"] == anchor.frame_key),
        "CUDA result identity or terminal differs",
    )?;
    scored.verify_frames()?;
    for row in &scored.rows {
        let hash = text(row, "row_hash")?;
        let hits = index(&row["hits"]).ok_or_else(|| invalid("missing CUDA position count"))?;
        let actual: [f64; 4] = serde_json::from_value(row["logits"].clone())?;
        ensure(
            actual == short_campaign::frozen_logits(reference, hash, hits)?,
            "CUDA result differs from the independent frozen scores",
        )?;
    }
    verify_pages(app, &proof, anchor, transcripts, &scored.rows, mode)?;
    let settled: Value = serde_json::from_slice(&check_pinned(
        &app["settled"],
        65536,
        &anchor.settlement_sha256,
    )?)?;
    ensure(
        ["owner", "fence", "budget_pending"]
            .iter()
            .all(|key| settled.get(key).is_some_and(Value::is_null)),
        "traffic ownership is unsettled",
    )?;
    let directions = PEERS
        .into_iter()
        .map(|role| {
            let transcript = &transcripts[&role];
            let key = format!("short/{}/{}", anchor.generation, role.name());
            let operation = &settled["traffic"]["operations"][key];
            let charged = transcript.tls[0]
                .checked_add(transcript.tls[1])
                .ok_or_else(|| invalid("TLS counter overflow"))?;
            ensure(
                count(&operation["reserved"]).is_some_and(|budget| charged <= budget)
                    && count(&operation["settled"]) == Some(charged),
                "settlement differs from signed transport",
            )?;
            Ok((role, transcript.direction()))
        })
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    let timeline: Value = serde_json::from_slice(&check_pinned(
        &app["timeline"],
        8192,
        &anchor.timeline_sha256,
    )?)?;
    let witnesses = timeline["roles"]
        .as_array()
        .ok_or_else(|| invalid("missing traffic timeline witnesses"))?;
    let probes = document["shared_probe"]
        .as_array()
        .ok_or_else(|| invalid("missing traffic usage claims"))?;
    ensure(
        timeline["generation"] == anchor.generation
            && timeline["route"] == anchor.route
            && witnesses.len() == PEERS.len()
            && probes.len() == PEERS.len(),
        "traffic timeline scope differs",
    )?;
    for role in PEERS {
        let mut advertised = probes.iter().filter(|item| item["role"] == role.name());
        let probe = advertised
            .next()
            .ok_or_else(|| invalid("missing traffic usage claim"))?;
        let mut found = witnesses.iter().filter(|item| item["role"] == role.name());
        let witness = found
            .next()
            .ok_or_else(|| invalid("missing timeline use"))?;
        let page = index(&probe["page"]).ok_or_else(|| invalid("invalid used page"))?;
        let offset = index(&probe["position"]).ok_or_else(|| invalid("invalid used position"))?;
        let position = &proof["pages"][page]["positions"][offset];
        let transcript = &transcripts[&role];
        ensure(
            advertised.next().is_none()
                && found.next().is_none()
                && position["role"] == role.name()
                && probe["pin"] == transcript.pin
                && probe["use_digest"] == position["object"]
                && witness["page"] == probe["page"]
                && witness["position"] == probe["position"]
                && witness["binding"] == transcript.binding
                && witness["sequence"] == position["read"]["sequence"]
                && TIMESTAMPS.iter().all(|field| {
                    count(&witness[*field]).is_some() && witness[*field] == probe[*field]
                })
                && TIMESTAMPS
                    .windows(2)
                    .all(|fields| count(&witness[fields[0]]) <= count(&witness[fields[1]])),
            "claimed CUDA use differs from the witness or its signed G",
        )?;
    }
    Ok(directions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use serde_json::json;
    use std::{fs, path::Path};

    fn file(root: &Path, name: &str) -> io::Result<Vec<u8>> {
        fs::read(root.join(name))
    }

    // Exercise the production verifier on hosted runners without copying a private
    // capture or loading any enrolled key. This is a protocol test only.
    #[test]
    fn signed_read_requires_the_bound_session_body_and_terminal() -> io::Result<()> {
        use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};

        let rng = SystemRandom::new();
        let scheme = &ECDSA_P256_SHA256_ASN1_SIGNING;
        let private = EcdsaKeyPair::generate_pkcs8(scheme, &rng).map_err(|_| crate::bad())?;
        let key =
            EcdsaKeyPair::from_pkcs8(scheme, private.as_ref(), &rng).map_err(|_| crate::bad())?;
        let cert = crate::identity::certificate(&key)?;
        let pin = hex(&hash(&cert));
        let binding = hash(b"traffic transcript unit test");
        let context = parse_id(PROTOCOL)?;
        let body = vec![0_u8; LEN];
        let object = hash(&body);
        let open = json!({
            "certificate":hex(&cert), "paired":pin, "binding":hex(&binding), "tls":[10,20]
        });
        let receipt = |seq: u32, op: u8, id: &[u8; 32]| -> io::Result<Value> {
            let request = head(seq, op, &context, id);
            let signature = key
                .sign(&rng, &signed(&binding, &request, 1))
                .map_err(|_| crate::bad())?;
            Ok(json!({
                "seq":seq, "op":char::from(op), "id":hex(id), "status":1,
                "elapsed_us":seq+1, "tls":[4000+seq,200+seq],
                "signature":hex(signature.as_ref())
            }))
        };
        let read = receipt(0, b'G', &object)?;
        let close = receipt(1, b'X', &[0; 32])?;
        let raw = format!("{open}\n{read}\n{close}\n");
        let transcript = verify_transcript(raw.as_bytes(), &pin, |id| {
            assert_eq!(id, hex(&object));
            Ok(body.clone())
        })?;
        assert_eq!(transcript.reads, [hex(&object)]);
        let truncated = format!("{open}\n{read}\n");
        assert!(verify_transcript(truncated.as_bytes(), &pin, |_| Ok(body.clone())).is_err());
        let mut changed = open;
        changed["binding"] = json!(hex(&hash(b"another session")));
        let replay = format!("{changed}\n{read}\n{close}\n");
        assert!(verify_transcript(replay.as_bytes(), &pin, |_| panic!("unverified read")).is_err());
        let mut damaged = body;
        damaged[0] ^= 1;
        assert!(verify_transcript(raw.as_bytes(), &pin, |_| Ok(damaged.clone())).is_err());
        Ok(())
    }

    fn resign_rows(record: &mut Value, key: &Ed25519KeyPair, key_b64: &str) -> io::Result<()> {
        let mut scored: ScoredRows = serde_json::from_value(record["scored"].clone())?;
        scored.session = "synthetic-traffic-regression".into();
        for (sequence, frame) in scored.frames.iter_mut().enumerate() {
            let mut envelope: Value =
                serde_json::from_slice(&bytes(&frame["receipt"], 32 * 1024)?)?;
            envelope["session"] = json!(scored.session);
            if let Some(row) = sequence.checked_sub(1).and_then(|i| scored.rows.get(i)) {
                envelope["payload"]["data"]["data"] = row.clone();
            }
            let payload = serde_json::to_vec(&envelope)?;
            *frame = json!({
                "key": key_b64,
                "receipt": STANDARD.encode(&payload),
                "signature": STANDARD.encode(key.sign(&payload).as_ref()),
            });
        }
        record["scored"] = serde_json::to_value(scored)?;
        Ok(())
    }

    fn bind_accepted(
        document: &mut Value,
        record: &Value,
        anchor: &mut ProbeAnchor,
    ) -> io::Result<()> {
        let accepted = serde_json::to_vec(record)?;
        anchor.accepted_sha256 = hex(&hash(&accepted));
        document["application"]["accepted"] = json!(STANDARD.encode(accepted));
        Ok(())
    }

    fn sealed_probe_rows(proof: &Value) -> io::Result<Vec<Value>> {
        PEERS
            .into_iter()
            .map(|role| {
                let use_of_second = proof["pages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .find_map(|(page, row)| {
                        row["positions"]
                            .as_array()?
                            .iter()
                            .enumerate()
                            .find(|(_, pos)| {
                                pos["role"] == role.name()
                                    && pos["read"]["sequence"] == 1
                                    && pos["read"]["cache_hit"] == false
                            })
                            .map(|(position, row)| (page, position, row))
                    });
                let (page, position, row) =
                    use_of_second.ok_or_else(|| invalid("archived second provider G missing"))?;
                Ok(json!({
                    "role": role, "page": page, "position": position,
                    "use_digest": row["object"],
                    "binding": row["read"]["binding"], "sequence": 1,
                    "received_at_ms": 100, "use_at_ms": 200,
                    "terminal_ms": 300, "release_ms": 400,
                }))
            })
            .collect()
    }

    #[test]
    #[ignore = "requires the private unchanged 6a66f8b traffic archive and frozen reference"]
    fn archived_fragments_reach_the_application_boundary_under_test_only_frames() -> io::Result<()>
    {
        let archive = std::env::var_os("MT013_ARCHIVED_TRAFFIC_ROOT")
            .ok_or_else(|| invalid("private archive location missing"))?;
        let reference = std::env::var_os("MT013_REFERENCE_FILE")
            .ok_or_else(|| invalid("private reference location missing"))?;
        let archive = Path::new(&archive);
        let warm = archive.join("warm-d38a8616a9764493");
        let inbox = archive.join("unsigned-intake-private");
        let reference = short_campaign::frozen_score_reference(&fs::read(reference)?)?;
        let raw_accepted = file(&warm, "accepted-primary.json")?;
        let mut accepted: Value = serde_json::from_slice(&raw_accepted)?;
        let archived: ScoredRows = serde_json::from_value(accepted["scored"].clone())?;
        archived.verify_frames()?;
        let desktop = text(&accepted["binding"], "desktop")?.to_owned();
        let pins: BTreeMap<String, String> =
            serde_json::from_value(accepted["binding"]["peers"].clone())?;
        let mut transcripts = BTreeMap::new();
        for role in PEERS {
            let file_name = format!("{}.ndjson", role.name());
            let raw = file(&inbox, &file_name)?;
            let bodies = inbox.join(role.name());
            let transcript = verify_transcript(&raw, &pins[role.name()], |id| file(&bodies, id))?;
            let mut lines = raw.split(|&byte| byte == b'\n');
            let first = lines
                .next()
                .ok_or_else(|| invalid("missing fixture open"))?;
            let mut item: Value =
                serde_json::from_slice(lines.next().ok_or_else(|| invalid("missing fixture G"))?)?;
            item["signature"] = json!("00");
            let mut changed = first.to_vec();
            changed.push(b'\n');
            serde_json::to_writer(&mut changed, &item)?;
            changed.push(b'\n');
            for line in lines {
                changed.extend_from_slice(line);
                changed.push(b'\n');
            }
            assert!(
                verify_transcript(&changed, &pins[role.name()], |id| file(&bodies, id)).is_err()
            );
            transcripts.insert(role, transcript);
        }

        let seal = file(&warm, "profile-short-pages-sealed.json")?;
        let leaf = file(&warm, "broker-receiver.der")?;
        let settled = file(&warm, "MSI-AUTHORITY-AFTER-PRIVATE.json")?;
        let proof = verify_page_proof(&leaf, &seal)?;
        let witnesses = sealed_probe_rows(&proof)?;
        let generation = text(&accepted["binding"], "generation")?.to_owned();
        let route = text(&accepted["binding"], "route")?.to_owned();
        let timeline = serde_json::to_vec(&json!({
            "generation": generation, "route": route, "roles": witnesses,
        }))?;
        let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| invalid("test frame key generation failed"))?;
        let key = Ed25519KeyPair::from_pkcs8(key.as_ref())
            .map_err(|_| invalid("test frame key was rejected"))?;
        let frame_key = STANDARD.encode(key.public_key().as_ref());
        let mut anchor = ProbeAnchor {
            generation,
            route,
            broker_pin: hex(&hash(&leaf)),
            accepted_sha256: hex(&hash(&raw_accepted)),
            settlement_sha256: hex(&hash(&settled)),
            timeline_sha256: hex(&hash(&timeline)),
            session: archived.session,
            frame_key: text(&archived.frames[0], "key")?.to_owned(),
        };
        let pages = (0..3)
            .map(|n| Ok(STANDARD.encode(file(&warm, &format!("received-private-page-{n}"))?)))
            .collect::<io::Result<Vec<_>>>()?;
        let probes = witnesses
            .iter()
            .map(|witness| {
                let mut probe = witness.clone();
                let role = text(&probe, "role")?.to_owned();
                probe["pin"] = json!(pins[&role]);
                Ok(probe)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut document = json!({
            "rows_scored": 3, "shared_probe": probes,
            "application": {
                "accepted": STANDARD.encode(raw_accepted),
                "broker_leaf": STANDARD.encode(leaf), "page_seal": STANDARD.encode(seal),
                "pages": pages, "settled": STANDARD.encode(settled),
                "timeline": STANDARD.encode(timeline),
            },
        });
        assert!(
            verify_application(
                &document,
                &desktop,
                &pins,
                &anchor,
                &transcripts,
                &reference
            )
            .is_err(),
            "historical frame lacks a native range-read witness"
        );

        // The replacement frames and presentation timeline exist only in this test.
        // The current firmware and desktop authority never see the test signing key.
        anchor.frame_key = frame_key.clone();
        anchor.session = "synthetic-traffic-regression".into();
        for (index, row) in accepted["scored"]["rows"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .enumerate()
        {
            let at = 10 + 10 * index;
            row["fragment_read"] = json!({
                "position": 0, "offset": 0, "bytes": LEN,
                "sha256": proof["pages"][index]["positions"][0]["object"],
                "started_ns": at.to_string(), "finished_ns": (at + 1).to_string(),
            });
            row["kernel_started_ns"] = json!((at + 2).to_string());
            row["kernel_finished_ns"] = json!((at + 3).to_string());
        }
        resign_rows(&mut accepted, &key, &frame_key)?;
        bind_accepted(&mut document, &accepted, &mut anchor)?;
        let directions = verify_application(
            &document,
            &desktop,
            &pins,
            &anchor,
            &transcripts,
            &reference,
        )?;
        assert_eq!(PEERS.map(|role| directions[&role].reads), [13, 15, 12]);

        let mut changed = document.clone();
        changed["shared_probe"][0]["use_digest"] = json!("0".repeat(64));
        assert!(
            verify_application(&changed, &desktop, &pins, &anchor, &transcripts, &reference)
                .is_err()
        );
        let mut changed = document.clone();
        changed["application"]["pages"][1] = changed["application"]["pages"][0].clone();
        assert!(
            verify_application(&changed, &desktop, &pins, &anchor, &transcripts, &reference)
                .is_err()
        );
        accepted["scored"]["rows"][0]["fragment_read"]["offset"] = json!(3072);
        resign_rows(&mut accepted, &key, &frame_key)?;
        bind_accepted(&mut document, &accepted, &mut anchor)?;
        assert!(
            verify_application(
                &document,
                &desktop,
                &pins,
                &anchor,
                &transcripts,
                &reference
            )
            .is_err()
        );
        Ok(())
    }
}
