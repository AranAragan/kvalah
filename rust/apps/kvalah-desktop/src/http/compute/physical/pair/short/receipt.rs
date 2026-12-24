use super::*;
use kvalah_memory_lab::short_campaign::{
    SCORE_REFERENCE as REFERENCE, ScoredRows, frozen_logits, frozen_score_reference, receipt_format,
};
use serde::Serialize;

const MAX_RECEIPT: u64 = 32768;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Prior {
    generation: String,
    sha256: String,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Binding {
    pub generation: String,
    profile: String,
    identity: String,
    consent: String,
    config: String,
    route: String,
    desktop: String,
    input: String,
    model: String,
    memory: String,
    protocol: String,
    selection: Selection,
    peers: BTreeMap<Role, String>,
}

pub(in super::super) fn binding(
    profile: &Directory,
    recipe: &Spec,
    config: &str,
    session: &lab::Session,
) -> io::Result<Binding> {
    let selection = Selection::parse(&recipe.packet.mode, recipe.packet.n)?;
    let route_bytes = route_bytes(profile, selection)?;
    let route_pin = lab::digest(&route_bytes);
    let route: Route = serde_json::from_slice(&route_bytes)?;
    ensure(
        session.anchored
            && recipe.route_sha256.as_deref() == Some(&route_pin)
            && fragment::digest_file(&std::env::current_exe()?)? == route.desktop,
        "short score binding differs from the authorized Desktop or route",
    )?;
    Ok(Binding {
        generation: session.generation.to_string(),
        profile: session.binding.clone(),
        identity: session.identity.clone(),
        consent: session.receipt.clone(),
        config: config.into(),
        route: route_pin,
        desktop: route.desktop,
        input: recipe.packet.files["rows.json"].clone(),
        model: recipe.packet.files["model.safetensors"].clone(),
        memory: recipe.packet.files["memory.safetensors"].clone(),
        protocol: recipe.packet.protocol.clone(),
        selection,
        peers: route
            .peers
            .into_iter()
            .map(|(role, peer)| (role, peer.peer))
            .collect(),
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    format: String,
    binding: Binding,
    reference: String,
    page_seal: String,
    scored: ScoredRows,
    accepted_at: Option<u64>,
}

fn name(selection: Selection, stage: &str, generation: &str) -> io::Result<String> {
    ensure(
        generation
            .parse::<u64>()
            .is_ok_and(|n| n > 0 && n.to_string() == generation),
        "invalid short receipt generation",
    )?;
    let prefix = match selection {
        Selection::ScoreFour => "mt013-campaign",
        Selection::ScoreUiQualificationV1 => "mt013-ui-qualification",
        Selection::ScoreShortCacheV1 => "mt013-cache-qualification",
        _ => "mt012-short",
    };
    Ok(format!("{prefix}-{stage}-{generation}.json"))
}

fn receipt_limit(selection: Selection) -> u64 {
    if selection.catalog_file().is_some() {
        512 * 1024
    } else {
        MAX_RECEIPT
    }
}

fn decode(raw: &[u8], selection: Selection, accepted: bool) -> io::Result<Receipt> {
    let receipt: Receipt = serde_json::from_slice(raw)?;
    ensure(
        receipt.binding.selection == selection
            && receipt.format == receipt_format(selection, accepted)
            && receipt.reference == REFERENCE
            && receipt.scored.rows.len() == receipt.binding.selection.indices().len()
            && receipt.scored.pid > 0
            && !receipt.scored.session.is_empty()
            && receipt.scored.terminal["steps"] == receipt.scored.rows.len()
            && receipt.scored.terminal["pid"] == receipt.scored.pid
            && receipt.scored.terminal["frozen"] == true
            && accepted == receipt.accepted_at.is_some(),
        "invalid short score receipt",
    )?;
    receipt.scored.verify_frames()?;
    Ok(receipt)
}

pub(super) fn references(
    authority: &Directory,
    plan: &short_pages::Plan,
) -> io::Result<Vec<[f64; 4]>> {
    let raw = authority
        .read("mt012-loc1-predictions.json", 512 * 1024)
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::other("independent short CUDA reference is absent from the host authority")
        })?;
    let frozen = frozen_score_reference(&raw)
        .map_err(|_| io::Error::other("independent short CUDA reference digest"))?;
    plan.pages
        .iter()
        .map(|page| frozen_logits(&frozen, &page.row, page.positions.len()))
        .collect()
}

pub(super) fn require_prior(
    authority: &Directory,
    prior: &Prior,
    route: &Route,
    packet: &super::super::memory::Packet,
    session: Option<&lab::Session>,
) -> io::Result<()> {
    let raw = authority
        .read(
            &name(Selection::ScoreShort, "accepted", &prior.generation)?,
            MAX_RECEIPT,
        )
        .map_err(io::Error::other)?
        .ok_or_else(|| {
            io::Error::other("short continuation requires an accepted score-short calculation")
        })?;
    let record = decode(&raw, Selection::ScoreShort, true)?;
    let previous = record.binding;
    ensure(
        lab::digest(&raw) == prior.sha256
            && previous.generation == prior.generation
            && previous.selection == Selection::ScoreShort
            && previous.input == Selection::ScoreShort.input()
            && previous.desktop == route.desktop
            && previous.model == packet.files["model.safetensors"]
            && previous.memory == packet.files["memory.safetensors"]
            && previous.protocol == packet.protocol
            && [Role::Mac, Role::Rog].into_iter().all(|role| {
                route
                    .peers
                    .get(&role)
                    .is_some_and(|node| previous.peers.get(&role) == Some(&node.peer))
            })
            && session.is_none_or(|current| {
                current.anchored
                    && current.generation.to_string() != previous.generation
                    && current.identity == previous.identity
                    && record
                        .accepted_at
                        .is_some_and(|accepted| accepted <= current.issued)
            }),
        "accepted score-short receipt is not the predecessor of this grant",
    )?;
    check_prior_use(authority, prior, session)
}

fn prior_used(prior: &Prior) -> String {
    format!("mt013-short-predecessor-used-{}.json", prior.generation)
}

fn check_prior_use(
    authority: &Directory,
    prior: &Prior,
    session: Option<&lab::Session>,
) -> io::Result<()> {
    let saved = authority
        .read(&prior_used(prior), 64)
        .map_err(io::Error::other)?;
    ensure(
        saved.is_none_or(|entry| session.is_some_and(|active| entry == active.receipt.as_bytes())),
        "score-short predecessor already spent by another grant",
    )
}

pub(super) fn consume_prior(
    authority: &Directory,
    prior: &Prior,
    session: &lab::Session,
) -> io::Result<()> {
    match authority.create(&prior_used(prior), session.receipt.as_bytes()) {
        Ok(()) => Ok(()),
        Err(error) => {
            let installed = authority
                .read(&prior_used(prior), 64)
                .map_err(io::Error::other)?;
            match installed {
                Some(entry) => ensure(
                    entry == session.receipt.as_bytes(),
                    "score-short predecessor already spent by another grant",
                ),
                None => Err(io::Error::other(error)),
            }
        }
    }
}

pub(in super::super) fn write_scored(
    authority: &Directory,
    profile: &Directory,
    binding: Binding,
    scored: ScoredRows,
) -> io::Result<()> {
    let seal = page_seal(profile, binding.selection)?;
    let key = name(binding.selection, "observed", &binding.generation)?;
    let receipt = Receipt {
        format: receipt_format(binding.selection, false).into(),
        binding,
        reference: REFERENCE.into(),
        page_seal: lab::digest(&seal),
        scored,
        accepted_at: None,
    };
    authority
        .create(&key, &bounded_receipt(receipt)?)
        .map_err(io::Error::other)
}

fn current(profile: &Directory, binding: &Binding, record: &Receipt) -> io::Result<()> {
    let seal = page_seal(profile, binding.selection)?;
    ensure(
        &record.binding == binding
            && record.page_seal == lab::digest(&seal)
            && required(profile, "consumed")? == binding.generation.as_bytes()
            && required(profile, "terminal")? == binding.generation.as_bytes(),
        "short receipt differs from the terminal generation or signed page proof",
    )
}

fn page_seal(profile: &Directory, selection: Selection) -> io::Result<Vec<u8>> {
    profile
        .read(
            "short-pages-sealed.json",
            if selection.catalog_file().is_some() {
                CAMPAIGN_PROOF_LIMIT
            } else {
                MAX_PROOF
            },
        )
        .map_err(io::Error::other)?
        .ok_or_else(invalid)
}

fn bounded_receipt(receipt: Receipt) -> io::Result<Vec<u8>> {
    let raw = serde_json::to_vec(&receipt)?;
    ensure(
        raw.len() as u64 <= receipt_limit(receipt.binding.selection),
        "protected receipt exceeds its read bound",
    )?;
    Ok(raw)
}

fn capture_accepted(profile: &Directory, binding: &Binding, raw: &[u8]) -> io::Result<()> {
    use crate::memory_evidence::CAPTURE_ACCEPTED_RECEIPT;

    let capture = profile
        .child(&super::capture::directory_name(&binding.generation), false)
        .map_err(io::Error::other)?;
    let request = capture
        .read("LAUNCH-REQUEST.json", 8192)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let request: Value = serde_json::from_slice(&request)?;
    ensure(
        request["event"] == "protected_launch_requested"
            && request["binding"] == serde_json::to_value(binding)?,
        "accepted receipt and native capture use different launch bindings",
    )?;
    let already_written = || -> io::Result<bool> {
        match capture
            .read(CAPTURE_ACCEPTED_RECEIPT, receipt_limit(binding.selection))
            .map_err(io::Error::other)?
        {
            None => Ok(false),
            Some(bytes) => {
                ensure(
                    bytes == raw,
                    "native capture contains a conflicting accepted receipt",
                )?;
                Ok(true)
            }
        }
    };
    if !already_written()?
        && let Err(error) = capture.create(CAPTURE_ACCEPTED_RECEIPT, raw)
        && !already_written()?
    {
        return Err(io::Error::other(error));
    }
    Ok(())
}

/// Called by the outer supervisor after successful exit, Job drain and settlement.
pub(in super::super) fn publish(
    authority: &Directory,
    profile: &Directory,
    binding: &Binding,
    capture: bool,
) -> io::Result<String> {
    let raw = authority
        .read(
            &name(binding.selection, "observed", &binding.generation)?,
            receipt_limit(binding.selection),
        )
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let mut record = decode(&raw, binding.selection, false)?;
    current(profile, binding, &record)?;
    record.format = receipt_format(binding.selection, true).into();
    record.accepted_at = Some(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs(),
    );
    let session = record.scored.session.clone();
    let accepted = bounded_receipt(record)?;
    authority
        .create(
            &name(binding.selection, "accepted", &binding.generation)?,
            &accepted,
        )
        .map_err(io::Error::other)?;
    if capture && let Err(error) = capture_accepted(profile, binding, &accepted) {
        eprintln!("accepted CUDA receipt is durable, capture copy failed: {error}");
    }
    Ok(session)
}

pub(in super::super) fn replay(
    authority: &Directory,
    profile: &Directory,
    binding: &Binding,
    capture: bool,
) -> io::Result<Option<Value>> {
    let Some(raw) = authority
        .read(
            &name(binding.selection, "accepted", &binding.generation)?,
            receipt_limit(binding.selection),
        )
        .map_err(io::Error::other)?
    else {
        return Ok(None);
    };
    let record = decode(&raw, binding.selection, true)?;
    current(profile, binding, &record)?;
    if capture {
        capture_accepted(profile, binding, &raw)?;
    }
    Ok(Some(json!({
        "format": receipt_format(binding.selection,true),
        "generation": binding.generation,
        "sha256": lab::digest(&raw),
        "row_count": record.scored.rows.len(),
        "replayed": true,
        "gpu_dispatched": false,
        "network_opened": false,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_receipt_is_exact_idempotent_and_bound_to_the_original_request() -> io::Result<()> {
        use crate::memory_evidence::CAPTURE_ACCEPTED_RECEIPT;

        let scratch = tempfile::tempdir()?;
        let profile = Directory::open(scratch.path()).map_err(io::Error::other)?;
        let binding = Binding {
            generation: "17".into(),
            profile: "profile".into(),
            identity: "identity".into(),
            consent: "consent".into(),
            config: "config".into(),
            route: "route".into(),
            desktop: "desktop".into(),
            input: "input".into(),
            model: "model".into(),
            memory: "memory".into(),
            protocol: "protocol".into(),
            selection: Selection::ScoreFour,
            peers: BTreeMap::new(),
        };
        let name = super::super::capture::directory_name(&binding.generation);
        profile.create_directory(&name).map_err(io::Error::other)?;
        let capture = profile.child(&name, false).map_err(io::Error::other)?;
        let durable = b"{\"original_receipt\":true}\n";
        assert!(capture_accepted(&profile, &binding, durable).is_err());
        let mut request = json!({"event":"protected_launch_requested","binding":binding});
        let write_request = |request: &Value| -> io::Result<()> {
            capture
                .replace("LAUNCH-REQUEST.json", &serde_json::to_vec(request)?)
                .map_err(io::Error::other)
        };
        let correct_route = request["binding"]["route"].clone();
        request["binding"]["route"] = json!("foreign");
        write_request(&request)?;
        assert!(capture_accepted(&profile, &binding, durable).is_err());
        assert!(
            capture
                .read(CAPTURE_ACCEPTED_RECEIPT, 512)
                .map_err(io::Error::other)?
                .is_none()
        );

        request["binding"]["route"] = correct_route;
        write_request(&request)?;
        capture_accepted(&profile, &binding, durable)?;
        capture_accepted(&profile, &binding, durable)?;
        assert!(capture_accepted(&profile, &binding, b"other receipt").is_err());
        assert_eq!(
            capture
                .read(CAPTURE_ACCEPTED_RECEIPT, 512)
                .map_err(io::Error::other)?
                .as_deref(),
            Some(durable.as_slice()),
        );
        Ok(())
    }

    #[test]
    fn predecessor_is_claimed_by_exactly_one_continuation() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let authority = Directory::open(scratch.path()).map_err(io::Error::other)?;
        let prior = Prior {
            generation: u64::MAX.to_string(),
            sha256: lab::digest(b"accepted input"),
        };
        let first = lab::Session {
            generation: 3,
            expires: 600,
            active: None,
            issued: 300,
            binding: lab::digest(b"profile"),
            identity: lab::digest(b"enrolled"),
            receipt: lab::digest(b"first"),
            anchored: true,
        };
        check_prior_use(&authority, &prior, None)?;
        consume_prior(&authority, &prior, &first)?;
        let reopened = Directory::open(scratch.path()).map_err(io::Error::other)?;
        check_prior_use(&reopened, &prior, Some(&first))?;
        consume_prior(&reopened, &prior, &first)?;
        let second = lab::Session {
            generation: 4,
            receipt: lab::digest(b"second"),
            ..first
        };
        assert!(check_prior_use(&reopened, &prior, None).is_err());
        assert!(check_prior_use(&reopened, &prior, Some(&second)).is_err());
        assert!(consume_prior(&reopened, &prior, &second).is_err());
        Ok(())
    }
}
