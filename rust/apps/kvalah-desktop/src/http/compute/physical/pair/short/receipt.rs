use super::*;
use kvalah_memory_lab::short_campaign::ScoredRows;
use serde::Serialize;

// The independently preserved local MT01 CUDA predictions for the frozen inputs.
// Only the trusted Desktop reads this file from the host authority.
const REFERENCE: &str = "78ef2d86ebda2309c8b18bd49e99feb9f41f9922b6ad9ea65b06d11ee1d40c9a";
const OBSERVED: &str = "kvalah.mt012.short-observed/1";
const ACCEPTED: &str = "kvalah.mt012.short-accepted/1";
const CAMPAIGN_OBSERVED: &str = "kvalah.mt013.campaign-observed/1";
const CAMPAIGN_ACCEPTED: &str = "kvalah.mt013.campaign-accepted/1";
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
    let prefix = if selection.is_campaign() {
        "mt013-campaign"
    } else {
        "mt012-short"
    };
    Ok(format!("{prefix}-{stage}-{generation}.json"))
}

fn receipt_limit(selection: Selection) -> u64 {
    if selection.is_campaign() {
        512 * 1024
    } else {
        MAX_RECEIPT
    }
}

fn format(selection: Selection, accepted: bool) -> &'static str {
    match (selection.is_campaign(), accepted) {
        (false, false) => OBSERVED,
        (false, true) => ACCEPTED,
        (true, false) => CAMPAIGN_OBSERVED,
        (true, true) => CAMPAIGN_ACCEPTED,
    }
}

fn decode(raw: &[u8], selection: Selection, accepted: bool) -> io::Result<Receipt> {
    let receipt: Receipt = serde_json::from_slice(raw)?;
    ensure(
        receipt.binding.selection == selection
            && receipt.format == format(selection, accepted)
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
    ensure(
        lab::digest(&raw) == REFERENCE,
        "independent short CUDA reference digest",
    )?;
    let frozen: Value = serde_json::from_slice(&raw)?;
    plan.pages
        .iter()
        .map(|page| {
            let reference = &frozen[&page.row];
            ensure(
                reference["hits"] == page.positions.len(),
                "short reference uses a different page plan",
            )?;
            Ok(serde_json::from_value(
                reference["logits"]["score-local"].clone(),
            )?)
        })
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
            io::Error::other("score-short-four requires an accepted score-short calculation")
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
    )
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
        format: format(binding.selection, false).into(),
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
            if selection.is_campaign() {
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

/// Called by the outer supervisor after successful exit, Job drain and settlement.
pub(in super::super) fn publish(
    authority: &Directory,
    profile: &Directory,
    binding: &Binding,
) -> io::Result<()> {
    let raw = authority
        .read(
            &name(binding.selection, "observed", &binding.generation)?,
            receipt_limit(binding.selection),
        )
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let mut record = decode(&raw, binding.selection, false)?;
    current(profile, binding, &record)?;
    record.format = format(binding.selection, true).into();
    record.accepted_at = Some(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs(),
    );
    authority
        .create(
            &name(binding.selection, "accepted", &binding.generation)?,
            &bounded_receipt(record)?,
        )
        .map_err(io::Error::other)
}

pub(in super::super) fn replay(
    authority: &Directory,
    profile: &Directory,
    binding: &Binding,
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
    Ok(Some(json!({
        "format": format(binding.selection,true),
        "generation": binding.generation,
        "sha256": lab::digest(&raw),
        "row_count": record.scored.rows.len(),
        "replayed": true,
        "gpu_dispatched": false,
        "network_opened": false,
    })))
}
