//! Assemble authorized pages inside the no-capability broker process.
use crate::{
    CampaignReads, LEN, QualificationReads, ReadGrant, UiQualificationReads, bad, campaign, check,
    deny_files, hash, head, hex, parse_id, read_limited,
    short_pages::{Plan, Role, Selection, StoreReadObservation},
    signed,
    signed_pages::{CAMPAIGN_PROOF_LIMIT, SignedPageProof, page_message},
    ui_qualification, verify_fragment_read,
};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};
use x509_parser::prelude::{FromDer, X509Certificate};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PeerProof {
    pub run: String,
    pub pin: String,
    pub generation: String,
    pub receiver: String,
    pub transcript: Vec<Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerRequest {
    pub selection: Selection,
    pub generation: String,
    pub route: String,
    pub denied: [String; 4],
    pub peers: BTreeMap<Role, PeerProof>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campaign_cache: Option<campaign::Cache>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_registration: Option<String>,
}

pub fn plain(path: &Path, directory: bool) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    check(meta.file_attributes() & 0x400 == 0 && meta.is_dir() == directory)?;
    check(directory || meta.is_file())
}

fn certified_reads(
    plan: &Plan,
    role: Role,
    expected: &PeerProof,
    root: &Path,
    campaign_cache: Option<campaign::Cache>,
) -> io::Result<Vec<Value>> {
    let objects = match campaign_cache {
        Some(cache) => campaign::schedule(plan, role, cache)?.fetch,
        None => plan.reads(role),
    };
    let maximum = if campaign_cache.is_some() {
        objects.len() + 16
    } else {
        25
    };
    check(!objects.is_empty() && expected.transcript.len() <= maximum)?;
    let one = |key: &str| {
        let mut found = expected
            .transcript
            .iter()
            .filter(|item| item.get(key).is_some());
        let value = found.next().ok_or_else(bad)?;
        check(found.next().is_none())?;
        Ok::<_, io::Error>(value)
    };
    let leaf = root.join("receiver.der");
    plain(&leaf, false)?;
    let leaf = read_limited(&leaf, 1024)?;
    check(hex(&hash(&leaf)) == expected.receiver)?;
    let report = verify_fragment_read(&leaf, &serde_json::to_vec(one("fragment_read")?)?)?;
    report.verify_first_store_read(objects.first().ok_or_else(bad)?)?;
    check(
        report.run == expected.run
            && report.generation == expected.generation
            && report.protocol == crate::short_pages::PROTOCOL
            && report.peer == expected.pin
            && report.bytes == objects.len() * LEN,
    )?;
    if let Some(cache) = campaign_cache {
        let grant = match plan.selection {
            Selection::ScoreFour => ReadGrant::Campaign(CampaignReads {
                run: expected.run.clone(),
                role,
                cache,
                reads: objects.clone(),
            }),
            Selection::ScoreUiQualificationV1 => ReadGrant::UiQualification(UiQualificationReads {
                run: expected.run.clone(),
                role,
                ui_qualification: ui_qualification::REGISTERED_ADDENDUM.into(),
                reads: objects.clone(),
            }),
            Selection::ScoreShortCacheV1 => ReadGrant::Qualification(QualificationReads {
                run: expected.run.clone(),
                role,
                cache_qualification: 1,
                reads: objects.clone(),
            }),
            _ => return Err(bad()),
        };
        grant.validate()?;
        check(report.objects.is_none() && report.object == grant.subject()?)?;
    } else {
        check(report.objects.as_deref() == Some(objects.as_slice()))?;
    }
    let pair = one("paired")?;
    let binding = parse_id(&report.binding)?;
    check(pair["binding"] == report.binding && pair["paired"] == report.peer)?;
    let certificate = pair["certificate"].as_str().ok_or_else(bad)?;
    let cert = unhex(certificate, 1024)?;
    check(hex(&hash(&cert)) == expected.pin)?;
    let (rest, parsed) = X509Certificate::from_der(&cert).map_err(|_| bad())?;
    check(rest.is_empty())?;
    let peer = UnparsedPublicKey::new(
        &ECDSA_P256_SHA256_ASN1,
        parsed.public_key().subject_public_key.data.as_ref(),
    );
    let acks: Vec<_> = expected
        .transcript
        .iter()
        .filter(|v| v.get("op").is_some())
        .collect();
    check(acks.len() == objects.len() + 1)?;
    let context = parse_id(crate::short_pages::PROTOCOL)?;
    for (n, ack) in acks.iter().enumerate() {
        let (op, object) = match objects.get(n) {
            Some(id) => ("G", parse_id(id)?),
            None => ("X", [0; 32]),
        };
        check(
            ack["seq"].as_u64() == Some(n as u64)
                && ack["op"] == op
                && ack["id"] == hex(&object)
                && ack["status"] == 1,
        )?;
        check(if op == "G" {
            ack["body"] == "stored"
                || (plan.selection != Selection::ScoreShortCacheV1 && ack["body"] == "existing")
        } else {
            ack["body"] == "none" && ack["tls"] == json!([report.rx, report.tx])
        })?;
        let q = head(n as u32, op.as_bytes()[0], &context, &object);
        let sig = unhex(ack["signature"].as_str().ok_or_else(bad)?, 72)?;
        peer.verify(&signed(&binding, &q, 1), &sig)
            .map_err(|_| bad())?;
    }
    Ok(acks[..objects.len()]
        .iter()
        .map(|item| {
            json!({"run":expected.run, "generation":expected.generation,
               "sequence":item["seq"], "object":item["id"], "binding":report.binding})
        })
        .collect())
}

fn unhex(text: &str, max: usize) -> io::Result<Vec<u8>> {
    check(text.len().is_multiple_of(2) && text.len() <= max * 2 && text.is_ascii())?;
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| bad()))
        .collect()
}

fn atomic_part(path: PathBuf, data: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

pub const BROKER_FAILURE_FILE: &str = "broker-failure.json";

pub(crate) fn assemble_short() -> io::Result<()> {
    let mut phase = "request";
    let result = assemble_pages(&mut phase);
    if let Err(error) = &result {
        let observed = json!({
            "pid": std::process::id(),
            "phase": phase,
            "error_kind": format!("{:?}", error.kind()),
            "os_error": error.raw_os_error(),
        });
        if let Ok(raw) = serde_json::to_vec(&observed) {
            let _ = atomic_part(PathBuf::from(BROKER_FAILURE_FILE), &raw);
        }
    }
    result
}

fn assemble_pages(phase: &mut &'static str) -> io::Result<()> {
    let raw = read_limited(Path::new("short-broker.json"), CAMPAIGN_PROOF_LIMIT)?;
    let request: BrokerRequest = serde_json::from_slice(&raw)?;
    let ui = request.selection == Selection::ScoreUiQualificationV1;
    check(
        request.ui_registration.as_deref() == ui.then_some(ui_qualification::REGISTERED_ADDENDUM),
    )?;
    let capacity = request
        .campaign_cache
        .map_or(0, |cache| u32::from(u16::from(cache)));
    check(request.selection.cache(capacity)? == request.campaign_cache)?;
    check(request.selection.catalog_file().is_some() || raw.len() <= 64 * 1024)?;
    let generation = request.generation.parse::<u64>().map_err(|_| bad())?;
    check(generation != 0 && generation.to_string() == request.generation)?;
    parse_id(&request.route)?;
    *phase = "denial-controls";
    let denials = deny_files(&request.denied)?;
    *phase = "frozen-inputs";
    let input = Path::new("inputs");
    plain(input, true)?;
    let catalog = if let Some(filename) = request.selection.catalog_file() {
        let path = input.join(filename);
        plain(&path, false)?;
        Some(read_limited(&path, 64 * 1024)?)
    } else {
        None
    };
    let plan = request.selection.plan(
        &read_limited(&input.join("rows.json"), request.selection.input_limit())?,
        &read_limited(&input.join("bank.json"), 512 * 1024)?,
        catalog.as_deref(),
    )?;
    *phase = "provider-transcripts";
    let objects_root = Path::new("handoff");
    plain(objects_root, true)?;
    let mut sources = BTreeMap::new();
    let mut schedules = BTreeMap::new();
    for role in Role::ALL {
        let expected = plan.reads(role);
        if expected.is_empty() {
            check(
                !request.peers.contains_key(&role)
                    && !objects_root.join(role.name()).try_exists()?,
            )?;
            continue;
        }
        let root = objects_root.join(role.name());
        plain(&root, true)?;
        if role != Role::Msi {
            sources.insert(
                role,
                certified_reads(
                    &plan,
                    role,
                    request.peers.get(&role).ok_or_else(bad)?,
                    &root,
                    request.campaign_cache,
                )?,
            );
            if let Some(cache) = request.campaign_cache {
                schedules.insert(role, campaign::schedule(&plan, role, cache)?);
            }
        }
    }
    *phase = "page-assembly";
    let out = Path::new("pages-staged");
    fs::create_dir(out)?;
    let mut prepared = Vec::new();
    let mut offsets = BTreeMap::<Role, usize>::new();
    let mut first_store_read = None;
    for (local_index, page) in plan.pages.iter().enumerate() {
        let bytes = page.assemble(|role, id| {
            let object = hex(&id);
            let path = objects_root.join(role.name()).join(&object);
            plain(&path, false)?;
            let read = || read_limited(&path, LEN as u64);
            if first_store_read.is_some() {
                return read();
            }
            let (bytes, observation) = StoreReadObservation::measure(&object, read)?;
            first_store_read = Some(observation);
            Ok(bytes)
        })?;
        let mut provenance = Vec::new();
        let mut by_role = BTreeMap::new();
        for role in Role::ALL {
            let ids = page.ordered_reads(role);
            if ids.is_empty() {
                continue;
            }
            let records = if role == Role::Msi {
                ids.iter()
                    .map(|id| json!({"object":id,"local_verified":true}))
                    .collect::<Vec<_>>()
            } else if let Some(schedule) = schedules.get(&role) {
                let expected = schedule.uses.get(local_index).ok_or_else(bad)?;
                let signed = sources.get(&role).ok_or_else(bad)?;
                check(expected.len() == ids.len())?;
                expected
                    .iter()
                    .zip(ids)
                    .map(|(step, id)| {
                        let mut read = signed.get(step.sequence).ok_or_else(bad)?.clone();
                        check(read["object"] == id)?;
                        read["cache_hit"] = json!(step.cache_hit);
                        Ok(read)
                    })
                    .collect::<io::Result<Vec<_>>>()?
            } else {
                let start = offsets.entry(role).or_default();
                let limit = *start + ids.len();
                let all = sources.get(&role).ok_or_else(bad)?;
                let records = all.get(*start..limit).ok_or_else(bad)?.to_vec();
                *start = limit;
                check(records.iter().zip(ids).all(|(row, id)| row["object"] == id))?;
                records
            };
            by_role.insert(role, records);
        }
        for (position, entry) in page.positions.iter().enumerate() {
            let read = by_role[&entry.role]
                .iter()
                .find(|row| row["object"] == entry.object)
                .ok_or_else(bad)?;
            provenance.push(
                json!({"position":position,"role":entry.role,"object":entry.object,"read":read}),
            );
        }
        atomic_part(out.join(format!("page-{local_index}")), &bytes)?;
        prepared.push(
            json!({"i":local_index,"source_index":page.source_index,"row":page.row,
                             "row_digest":page.digest,"bytes":bytes.len(),"positions":provenance}),
        );
    }
    for (role, list) in sources {
        if let Some(schedule) = schedules.get(&role) {
            check(schedule.fetch.len() == list.len())?;
        } else {
            check(offsets.get(&role) == Some(&list.len()))?;
        }
    }
    let proof = json!({"broker":true,"pid":std::process::id(),"generation":request.generation,
                       "route":request.route,"selection":request.selection,"denials":denials,"pages":prepared,
                       "first_store_read":first_store_read.ok_or_else(bad)?});
    *phase = "signed-page-publication";
    let signer = crate::Identity::load(false)?;
    let signature = signer
        .signer
        .sign(&SystemRandom::new(), &page_message(&proof)?)
        .map_err(|_| bad())?;
    atomic_part(
        out.join("proof.json"),
        &serde_json::to_vec(&SignedPageProof {
            receipt: proof.clone(),
            signature: signature.as_ref().to_vec(),
        })?,
    )?;
    fs::rename(out, "pages-ready")?;
    if request.selection.catalog_file().is_some() {
        eprintln!(
            "{}",
            json!({"broker":true,"pid":std::process::id(),"pages":plan.pages.len(),
            "generation":request.generation,"route":request.route})
        );
    } else {
        eprintln!("{proof}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signed_pages::verify_page_proof;
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};

    #[test]
    fn page_signature_rejects_changes_to_session_route_and_body() -> io::Result<()> {
        let random = SystemRandom::new();
        let algorithm = &ECDSA_P256_SHA256_ASN1_SIGNING;
        let private = EcdsaKeyPair::generate_pkcs8(algorithm, &random).map_err(|_| bad())?;
        let key =
            EcdsaKeyPair::from_pkcs8(algorithm, private.as_ref(), &random).map_err(|_| bad())?;
        let cert = crate::identity::certificate(&key)?;
        let receipt = json!({
            "generation":u64::MAX.to_string(),"route":"first",
            "pages":[{"row_digest":"frozen-page"}]
        });
        let signature = key
            .sign(&random, &page_message(&receipt)?)
            .map_err(|_| bad())?;
        let mut seal = SignedPageProof {
            receipt: receipt.clone(),
            signature: signature.as_ref().to_vec(),
        };
        assert_eq!(
            verify_page_proof(&cert, &serde_json::to_vec(&seal)?)?,
            receipt
        );
        for field in ["generation", "route", "pages"] {
            seal.receipt = receipt.clone();
            seal.receipt[field] = json!("substituted");
            assert!(verify_page_proof(&cert, &serde_json::to_vec(&seal)?).is_err());
        }
        seal.receipt = receipt;
        seal.signature[0] ^= 1;
        assert!(verify_page_proof(&cert, &serde_json::to_vec(&seal)?).is_err());
        Ok(())
    }
}
