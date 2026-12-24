//! Replay the applied reads in a full arm from the native capture.
use super::{
    Direction, PEERS, Transcript, consumed_row, ensure, id, index, invalid, peer_role,
    verify_transcript,
};
use crate::{
    LEN,
    campaign::{self, Cache},
    hash, hex, parse_id,
    short_campaign::{CudaReceiptAnchor, SCORE_REFERENCE, anchored_cuda_receipt},
    short_pages::{Role, Selection},
    signed_pages::CAMPAIGN_PROOF_LIMIT,
    vector, verify_page_proof,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Anchors {
    receipt: CudaReceiptAnchor,
    broker_pin: String,
    cache: Cache,
    providers: BTreeMap<Role, Provider>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Provider {
    pin: String,
    run: String,
    exporter_binding: String,
    transcript_sha256: String,
}

#[derive(Serialize)]
pub struct Report {
    receipt_sha256: String,
    generation: String,
    desktop: String,
    route: String,
    cache: Cache,
    pages: usize,
    local_positions: usize,
    providers: BTreeMap<Role, Usage>,
}

#[derive(Serialize)]
struct Usage {
    #[serde(flatten)]
    wire: Direction,
    payload_bytes: usize,
    repeated_payload_bytes: usize,
    cache_references: usize,
    applied_positions: usize,
}

struct ProviderPages<'a> {
    rows: Vec<Vec<&'a Value>>,
    locations: BTreeMap<&'a str, (usize, usize)>,
    positions: usize,
}

fn provider_pages(pages: &[Value], role: Role) -> io::Result<ProviderPages<'_>> {
    let mut result = ProviderPages {
        rows: Vec::with_capacity(pages.len()),
        locations: BTreeMap::new(),
        positions: 0,
    };
    for (ordinal, page) in pages.iter().enumerate() {
        let mut seen = BTreeMap::new();
        let mut reads = Vec::new();
        for (position, item) in positions(page)?.iter().enumerate() {
            if item["role"] != role.name() {
                continue;
            }
            result.positions += 1;
            let read = &item["read"];
            let object = id(&item["object"])?;
            if let Some(original) = seen.insert(object, read) {
                ensure(
                    original == read,
                    "positions on one page cite different reads",
                )?;
            } else {
                result
                    .locations
                    .entry(object)
                    .or_insert((ordinal, position));
                reads.push(read);
            }
        }
        result.rows.push(reads);
    }
    Ok(result)
}

fn positions(page: &Value) -> io::Result<&[Value]> {
    page["positions"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| invalid("missing full-arm page positions"))
}

fn replay_provider(
    rows: &[Vec<&Value>],
    transcript: &Transcript,
    generation: &str,
    provider: &Provider,
    cache: Cache,
) -> io::Result<usize> {
    let objects = rows
        .iter()
        .map(|row| row.iter().map(|read| id(&read["object"])).collect())
        .collect::<io::Result<Vec<Vec<_>>>>()?;
    let schedule = campaign::schedule_rows(objects, cache);
    ensure(
        transcript.binds_receiver(&provider.pin, &provider.exporter_binding, &schedule.fetch),
        "signed full-arm reads differ from the ordered misses for this provider",
    )?;
    let mut hits = 0;
    for (row, expected) in rows.iter().zip(schedule.uses) {
        for (read, step) in row.iter().zip(expected) {
            ensure(
                read["generation"] == generation
                    && read["run"] == provider.run
                    && read["binding"] == provider.exporter_binding
                    && index(&read["sequence"]) == Some(step.sequence)
                    && read["cache_hit"].as_bool() == Some(step.cache_hit),
                "full-arm reference does not match the live provider cache history",
            )?;
            hits += usize::from(step.cache_hit);
        }
    }
    Ok(hits)
}

/// Read only the original accepted result, broker pages and provider transcripts.
pub fn review(
    expected: &Anchors,
    mut read: impl FnMut(&str, u64) -> io::Result<Vec<u8>>,
) -> io::Result<Report> {
    ensure(
        expected.receipt.selection == Selection::ScoreFour
            && expected.receipt.reference == SCORE_REFERENCE
            && expected.providers.keys().copied().eq(PEERS)
            && expected.providers.values().all(|peer| {
                peer.run.len() == 16
                    && peer
                        .run
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    && [&peer.pin, &peer.exporter_binding, &peer.transcript_sha256]
                        .into_iter()
                        .all(|pin| parse_id(pin).is_ok_and(|raw| hex(&raw) == *pin))
            }),
        "incomplete full-arm provider scope",
    )?;
    let raw = read("ACCEPTED-RECEIPT.json", 512 * 1024)?;
    let (receipt_sha256, scored) = anchored_cuda_receipt(&raw, &expected.receipt)?;
    let accepted: Value = serde_json::from_slice(&raw)?;
    for (role, peer) in &expected.providers {
        ensure(
            accepted["binding"]["peers"][role.name()] == peer.pin,
            "provider pin differs from the original full-arm binding",
        )?;
    }
    let leaf = read("broker.der", 2048)?;
    let seal = read("page-seal.json", CAMPAIGN_PROOF_LIMIT)?;
    ensure(
        hex(&hash(&leaf)) == expected.broker_pin && accepted["page_seal"] == hex(&hash(&seal)),
        "broker identity or sealed pages differ from the accepted result",
    )?;
    let proof = verify_page_proof(&leaf, &seal)?;
    let generation = &expected.receipt.generation;
    let route = &expected.receipt.route;
    ensure(
        proof["broker"] == true
            && proof["generation"] == *generation
            && proof["route"] == *route
            && proof["selection"] == "score-four",
        "full-arm page proof belongs to another launch",
    )?;
    let pages = proof["pages"]
        .as_array()
        .ok_or_else(|| invalid("missing full-arm sealed pages"))?;
    let catalog = campaign::proof_catalog(Selection::ScoreFour, pages)?;
    scored.kernel_intervals_ns()?;
    let mut bodies = Vec::with_capacity(pages.len());
    let mut local_positions = 0;
    for (ordinal, ((page, bound), row)) in pages.iter().zip(catalog).zip(&scored.rows).enumerate() {
        let bytes = read(&format!("page-{ordinal}"), (192 * LEN) as u64)?;
        ensure(
            bytes.len() == bound.positions * LEN
                && index(&page["bytes"]) == Some(bytes.len())
                && hex(&hash(&bytes)) == bound.sha256,
            "captured full-arm page bytes differ from the frozen page",
        )?;
        for (offset, item) in positions(page)?.iter().enumerate() {
            let object = id(&item["object"])?;
            vector(&bytes[offset * LEN..(offset + 1) * LEN], &parse_id(object)?)?;
            let read = &item["read"];
            ensure(
                index(&item["position"]) == Some(offset) && read["object"] == object,
                "applied fragment differs from the frozen page position",
            )?;
            if peer_role(&item["role"])? == Role::Msi {
                ensure(
                    read["local_verified"] == true,
                    "missing local fragment verification",
                )?;
                local_positions += 1;
            }
        }
        consumed_row(&proof, page, row, generation, route, Selection::ScoreFour)?;
        bodies.push(bytes);
    }
    let mut providers = BTreeMap::new();
    let mut bindings = BTreeSet::new();
    for (role, peer) in &expected.providers {
        let usage = provider_pages(pages, *role)?;
        let raw = read(&format!("{}.ndjson", role.name()), 8 * 1024 * 1024)?;
        ensure(
            hex(&hash(&raw)) == peer.transcript_sha256,
            "captured full-arm transcript differs from its independent anchor",
        )?;
        let transcript = verify_transcript(&raw, &peer.pin, |object| {
            let &(page, position) = usage
                .locations
                .get(object)
                .ok_or_else(|| invalid("signed full-arm G has no applied fragment"))?;
            let received = read(&format!("{}/{object}", role.name()), LEN as u64)?;
            ensure(
                received.as_slice() == &bodies[page][position * LEN..(position + 1) * LEN],
                "full-arm receiver body differs from the fragment applied on the page",
            )?;
            Ok(received)
        })?;
        ensure(
            bindings.insert(transcript.exporter_binding().to_owned()),
            "full-arm providers reused a TLS session binding",
        )?;
        campaign::check_reads(*role, expected.cache, &transcript.reads)?;
        let cache_references =
            replay_provider(&usage.rows, &transcript, generation, peer, expected.cache)?;
        let wire = transcript.direction();
        let unique_reads = transcript.reads.iter().collect::<BTreeSet<_>>().len();
        providers.insert(
            *role,
            Usage {
                payload_bytes: wire.reads * LEN,
                repeated_payload_bytes: (wire.reads - unique_reads) * LEN,
                wire,
                cache_references,
                applied_positions: usage.positions,
            },
        );
    }
    Ok(Report {
        receipt_sha256,
        generation: generation.clone(),
        desktop: expected.receipt.desktop.clone(),
        route: route.clone(),
        cache: expected.cache,
        pages: pages.len(),
        local_positions,
        providers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replay_binds_the_second_read_and_cache_hit_to_its_origin() -> io::Result<()> {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let mut peer = Provider {
            pin: "c".repeat(64),
            run: "d".repeat(16),
            exporter_binding: "e".repeat(64),
            transcript_sha256: "f".repeat(64),
        };
        let transcript = Transcript {
            pin: peer.pin.clone(),
            binding: peer.exporter_binding.clone(),
            reads: vec![a.clone(), b.clone()],
            tls: [120, 6411],
        };
        let record = |object: &str, sequence, cache_hit| {
            json!({
                "generation":"17","run":"d".repeat(16),"binding":"e".repeat(64),
                "object":object,"sequence":sequence,"cache_hit":cache_hit
            })
        };
        let first = record(&a, 0, false);
        let second = record(&b, 1, false);
        let hit = record(&b, 1, true);
        let replay = |later: &Value, peer: &Provider, cache| {
            replay_provider(
                &[vec![&first, &second], vec![later]],
                &transcript,
                "17",
                peer,
                cache,
            )
        };
        assert_eq!(replay(&hit, &peer, Cache::Verified)?, 1);
        assert!(replay(&hit, &peer, Cache::Cold).is_err());
        for (field, value) in [
            ("sequence", json!(0)),
            ("cache_hit", json!(false)),
            ("generation", json!("18")),
            ("run", json!("1".repeat(16))),
        ] {
            let mut changed = hit.clone();
            changed[field] = value;
            assert!(replay(&changed, &peer, Cache::Verified).is_err(), "{field}");
        }
        peer.exporter_binding = "5".repeat(64);
        assert!(replay(&hit, &peer, Cache::Verified).is_err());
        Ok(())
    }

    #[test]
    fn repeated_positions_do_not_inflate_cache_references() -> io::Result<()> {
        let object = "a".repeat(64);
        let original = json!({"role":"rog","object":object,"read":{"sequence":1,"object":object}});
        let pages = [json!({"positions":[original, original]})];
        let planned = provider_pages(&pages, Role::Rog)?;
        assert_eq!(planned.positions, 2);
        assert_eq!(planned.rows[0].len(), 1);
        let mut conflicting = pages;
        conflicting[0]["positions"][1]["read"]["sequence"] = json!(2);
        assert!(provider_pages(&conflicting, Role::Rog).is_err());
        Ok(())
    }
}
