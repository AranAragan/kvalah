//! Verification of an independent evidence approval and current device observations.
use crate::{bad, check, hash, hex, parse_id, short_pages::Role, ui_qualification};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    time::{SystemTime, UNIX_EPOCH},
};
use x509_parser::prelude::{FromDer, X509Certificate};

const APPROVAL: &[u8] = b"KVALAH/MT013/approved-evidence/2\0";
const OBSERVATION: &[u8] = b"KVALAH/MT01/current-readiness/1\0";
const MOBILE_START: &[u8] = b"KVALAH/MT013/mobile-start/2\0";
pub const MAX_OBSERVATION_AGE_MS: u64 = 5_000;
const UI_MOBILE_START: &[u8] = b"KVALAH/MT013/ui-mobile-start/1\0";
pub(crate) const ANDROID_WIRE_TRACE: &[u8] = b"KVALAH/MT013/android-wire-trace/1\0";
pub const PROTOCOL_DOCUMENT: &str =
    "057df68f3a00023da813abe16a644f265abcc87633069a37894a9f7ee4b66bff";
pub const SOURCES: [&str; 10] = [
    "build",
    "protocol",
    "isolation",
    "traffic",
    "quality",
    "quota",
    "stop",
    "ui",
    "compatibility",
    "ci",
];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceApproval {
    pub schema: u8,
    pub index: String,
    pub commit: String,
    pub tree: String,
    pub desktop: String,
    pub helper: String,
    pub protocol: String,
    pub issued_ms: u64,
    pub expires_ms: u64,
}

#[derive(Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Signed {
    leaf: String,
    payload: String,
    signature: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MobileStart {
    pub scope: String,
    pub generation: String,
    pub read_grant: String,
    pub expires_ms: u64,
    pub issued_ms: u64,
    pub fresh_until_ms: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UiMobileStart {
    pub scope: String,
    pub generation: String,
    pub read_grant: String,
    pub expires_ms: u64,
    pub issued_ms: u64,
    pub fresh_until_ms: u64,
}

pub(super) fn sign_payload(
    domain: &[u8],
    payload: &impl Serialize,
    pin: &str,
) -> io::Result<Vec<u8>> {
    let local = crate::Identity::load(false)?;
    check(hash(&local.cert) == parse_id(pin)?)?;
    let payload = serde_json::to_vec(payload)?;
    let signature = local
        .signer
        .sign(&SystemRandom::new(), &[domain, &payload].concat())
        .map_err(|_| bad())?;
    Ok(serde_json::to_vec(&Signed {
        leaf: STANDARD.encode(local.cert),
        payload: STANDARD.encode(payload),
        signature: STANDARD.encode(signature.as_ref()),
    })?)
}

fn wall_time_ms() -> io::Result<u64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| bad())?;
    u64::try_from(now.as_millis()).map_err(|_| bad())
}

pub fn issue_mobile_start(start: &MobileStart, pin: &str) -> io::Result<Vec<u8>> {
    start.validate(wall_time_ms()?)?;
    sign_payload(MOBILE_START, start, pin)
}

pub fn issue_ui_mobile_start(start: &UiMobileStart, pin: &str) -> io::Result<Vec<u8>> {
    start.validate(wall_time_ms()?)?;
    sign_payload(UI_MOBILE_START, start, pin)
}

pub fn mobile_start(raw: &[u8], pin: &str, now_ms: u64) -> io::Result<MobileStart> {
    let seal: Signed = serde_json::from_slice(raw)?;
    let start: MobileStart = serde_json::from_slice(&signed_payload(&seal, pin, MOBILE_START)?)?;
    start.validate(now_ms)?;
    Ok(start)
}

impl MobileStart {
    fn validate(&self, now_ms: u64) -> io::Result<()> {
        check_start_scope(&self.scope, &self.generation, &self.read_grant)?;
        check_start_time(self.issued_ms, self.fresh_until_ms, self.expires_ms, now_ms)
    }
}

impl UiMobileStart {
    fn validate(&self, now_ms: u64) -> io::Result<()> {
        check_start_scope(&self.scope, &self.generation, &self.read_grant)?;
        check_start_time(self.issued_ms, self.fresh_until_ms, self.expires_ms, now_ms)
    }
}

fn check_start_scope(scope: &str, generation: &str, read_grant: &str) -> io::Result<()> {
    check(valid_generation(generation))?;
    for value in [scope, read_grant] {
        check(hex(&parse_id(value)?) == value)?;
    }
    Ok(())
}

fn check_start_time(
    issued_ms: u64,
    fresh_until_ms: u64,
    expires_ms: u64,
    now_ms: u64,
) -> io::Result<()> {
    check(
        issued_ms <= now_ms
            && now_ms <= fresh_until_ms
            && fresh_until_ms - issued_ms <= MAX_OBSERVATION_AGE_MS
            && fresh_until_ms < expires_ms,
    )
}

/// A qualification token authorizes its own start boundary only while the
/// observations used to issue it are still fresh.
pub fn ui_mobile_start(raw: &[u8], pin: &str, now_ms: u64) -> io::Result<UiMobileStart> {
    let seal: Signed = serde_json::from_slice(raw)?;
    let start: UiMobileStart =
        serde_json::from_slice(&signed_payload(&seal, pin, UI_MOBILE_START)?)?;
    start.validate(now_ms)?;
    Ok(start)
}

fn decode(value: &str, max: usize) -> io::Result<Vec<u8>> {
    check(value.len() <= max.div_ceil(3) * 4)?;
    let data = STANDARD.decode(value).map_err(|_| bad())?;
    check(!data.is_empty() && data.len() <= max && STANDARD.encode(&data) == value)?;
    Ok(data)
}

pub(crate) fn signed_payload(signature: &Signed, pin: &str, domain: &[u8]) -> io::Result<Vec<u8>> {
    let leaf = decode(&signature.leaf, 2048)?;
    check(hash(&leaf) == parse_id(pin)?)?;
    let message = decode(&signature.payload, 4096)?;
    let (left, cert) = X509Certificate::from_der(&leaf).map_err(|_| bad())?;
    check(left.is_empty())?;
    let sig = decode(&signature.signature, 72)?;
    UnparsedPublicKey::new(
        &ECDSA_P256_SHA256_ASN1,
        cert.public_key().subject_public_key.data.as_ref(),
    )
    .verify(&[domain, &message].concat(), &sig)
    .map_err(|_| bad())?;
    Ok(message)
}

pub fn approved_evidence(
    raw: &[u8],
    verifier_der: &[u8],
    now_ms: u64,
) -> io::Result<EvidenceApproval> {
    let approval: Signed = serde_json::from_slice(raw)?;
    let approval: EvidenceApproval = serde_json::from_slice(&signed_payload(
        &approval,
        &hex(&hash(verifier_der)),
        APPROVAL,
    )?)?;
    check(
        approval.schema == 2
            && approval.protocol == PROTOCOL_DOCUMENT
            && approval.issued_ms > 0
            && approval.issued_ms <= now_ms
            && now_ms < approval.expires_ms,
    )?;
    let (remaining, verifier) = X509Certificate::from_der(verifier_der).map_err(|_| bad())?;
    let validity = verifier.validity();
    check(
        remaining.is_empty()
            && i128::from(approval.issued_ms) >= i128::from(validity.not_before.timestamp()) * 1000
            && i128::from(approval.expires_ms) <= i128::from(validity.not_after.timestamp()) * 1000,
    )?;
    for value in [&approval.commit, &approval.tree] {
        check(
            value.len() == 40
                && value
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        )?;
    }
    for value in [&approval.index, &approval.desktop, &approval.helper] {
        check(hex(&parse_id(value)?) == *value)?;
    }
    Ok(approval)
}

pub struct Grant<'a> {
    pub generation: &'a str,
    pub profile: &'a str,
    pub identity: &'a str,
    pub consent: &'a str,
    pub config: &'a str,
    pub route: &'a str,
    pub issued: u64,
    pub expires: u64,
    pub input: &'a str,
    pub desktop: &'a str,
    pub limits: &'a str,
}

fn validate_grant(grant: &Grant<'_>) -> io::Result<()> {
    check(valid_generation(grant.generation))?;
    for value in [
        grant.profile,
        grant.identity,
        grant.consent,
        grant.config,
        grant.route,
        grant.input,
        grant.desktop,
        grant.limits,
    ] {
        check(hex(&parse_id(value)?) == value)?;
    }
    Ok(())
}

pub fn session_scope(grant: &Grant<'_>, build: &EvidenceApproval) -> io::Result<String> {
    validate_grant(grant)?;
    check(grant.input == crate::short_pages::FROZEN_ROWS && grant.desktop == build.desktop)?;
    let fields = serde_json::to_vec(&(
        grant.generation,
        grant.profile,
        grant.identity,
        grant.consent,
        grant.config,
        grant.route,
        grant.issued,
        grant.expires,
        "score-four",
        crate::campaign::ROWS,
        grant.input,
        grant.desktop,
        grant.limits,
        &build.commit,
        &build.tree,
        &build.helper,
    ))?;
    Ok(hex(&hash(&fields)))
}

/// Source and instrument bindings from the hash-pinned qualification route.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UiCandidate {
    pub commit: String,
    pub tree: String,
    pub helper: String,
    pub observer: String,
}

pub fn ui_session_scope(grant: &Grant<'_>, candidate: &UiCandidate) -> io::Result<String> {
    validate_grant(grant)?;
    check(grant.input == ui_qualification::SUBSET)?;
    for value in [&candidate.commit, &candidate.tree] {
        check(
            value.len() == 40
                && value
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        )?;
    }
    for value in [&candidate.helper, &candidate.observer] {
        check(hex(&parse_id(value)?) == *value)?;
    }
    let fields = serde_json::to_vec(&(
        ui_qualification::EXECUTOR_SCOPE,
        PROTOCOL_DOCUMENT,
        ui_qualification::REGISTERED_ADDENDUM,
        ui_qualification::SCOPED_CATALOG,
        grant.generation,
        grant.profile,
        grant.identity,
        grant.consent,
        grant.config,
        grant.route,
        grant.issued,
        grant.expires,
        grant.input,
        grant.desktop,
        grant.limits,
        candidate,
    ))?;
    Ok(hex(&hash(&fields)))
}

pub struct Device<'a> {
    pub pin: &'a str,
    pub binary: &'a str,
    pub planned_bytes: u64,
    pub read_grant: Option<&'a str>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Readiness {
    schema: u8,
    observations: Vec<Signed>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    role: Role,
    scope: String,
    binary: String,
    observed_ms: u64,
    expires_ms: u64,
    resource_holder: Option<String>,
    remaining_bytes: u64,
    generation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    planned_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    debt_percent_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_grant: Option<String>,
}

/// Measured by the device authority under its resource lock and live consent.
pub struct LocalObservation<'a> {
    pub role: Role,
    pub scope: &'a str,
    pub generation: &'a str,
    pub device: Device<'a>,
    pub expires_ms: u64,
    pub remaining_bytes: u64,
    pub debt_percent_ms: Option<u64>,
}

/// This API uses only the existing current-directory identity. It neither grants
/// a session nor exports the identity's private key.
pub fn sign_local_observation(sample: LocalObservation<'_>) -> io::Result<Vec<u8>> {
    sign_measured_local_observation(sample, wall_time_ms()?)
}

pub(crate) fn sign_measured_local_observation(
    sample: LocalObservation<'_>,
    observed_ms: u64,
) -> io::Result<Vec<u8>> {
    let now_ms = wall_time_ms()?;
    let (row, pin) = measured_observation(sample, observed_ms, now_ms)?;
    sign_payload(OBSERVATION, &row, pin)
}

fn measured_observation<'a>(
    sample: LocalObservation<'a>,
    observed_ms: u64,
    now_ms: u64,
) -> io::Result<(Observation, &'a str)> {
    check(
        valid_generation(sample.generation)
            && observed_ms <= now_ms
            && now_ms - observed_ms <= MAX_OBSERVATION_AGE_MS
            && sample.expires_ms > now_ms
            && sample.expires_ms - observed_ms <= 1_500_000
            && sample.device.planned_bytes > 0
            && sample.remaining_bytes >= sample.device.planned_bytes,
    )?;
    parse_id(sample.scope)?;
    parse_id(sample.device.binary)?;
    if let Some(grant) = sample.device.read_grant {
        parse_id(grant)?;
    }
    let row = Observation {
        role: sample.role,
        scope: sample.scope.into(),
        binary: sample.device.binary.into(),
        observed_ms,
        expires_ms: sample.expires_ms,
        resource_holder: None,
        remaining_bytes: sample.remaining_bytes,
        generation: sample.generation.into(),
        planned_bytes: Some(sample.device.planned_bytes),
        debt_percent_ms: sample.debt_percent_ms,
        read_grant: sample.device.read_grant.map(str::to_owned),
    };
    Ok((row, sample.device.pin))
}

fn valid_generation(raw: &str) -> bool {
    raw.parse::<u64>()
        .is_ok_and(|generation| generation != 0 && generation.to_string() == raw)
}

/// Packages the original signed envelopes. The caller must verify the full
/// scope and freshness before publishing a readiness file.
pub fn pack_observations(records: [&[u8]; 4]) -> io::Result<Vec<u8>> {
    let observations = records
        .into_iter()
        .map(|record| {
            check(!record.is_empty() && record.len() <= 8192)?;
            Ok(serde_json::from_slice(record)?)
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(serde_json::to_vec(&Readiness {
        schema: 1,
        observations,
    })?)
}

/// Bind the bundle's S21 envelope to the observation returned by the
/// enrolled phone for this start. The normal readiness verifier still
/// verifies every signature, grant and deadline.
pub fn match_prepared_phone(bundle: &[u8], prepared: &[u8]) -> io::Result<()> {
    check(!prepared.is_empty() && prepared.len() <= 8192 && bundle.len() <= 65536)?;
    let readiness: Readiness = serde_json::from_slice(bundle)?;
    let prepared: Signed = serde_json::from_slice(prepared)?;
    let observation: Observation = serde_json::from_slice(&decode(&prepared.payload, 4096)?)?;
    if observation.role != Role::S21
        || readiness.schema != 1
        || readiness.observations.len() != Role::ALL.len()
        || readiness
            .observations
            .iter()
            .filter(|record| *record == &prepared)
            .count()
            != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the current S21 observation is not the signed observation in this readiness bundle",
        ));
    }
    Ok(())
}

pub fn verify_readiness(
    raw: &[u8],
    grant: &Grant<'_>,
    build: &EvidenceApproval,
    devices: BTreeMap<Role, Device<'_>>,
    now_ms: u64,
) -> io::Result<MobileStart> {
    let scope = session_scope(grant, build)?;
    let (issued_ms, expires_ms) = observation_window(grant, now_ms)?;
    check(build.issued_ms <= issued_ms && expires_ms <= build.expires_ms)?;
    verify_observations(raw, grant, devices, now_ms, scope, (issued_ms, expires_ms))
}

/// Verify four signed observations and derive a proof for the registered qualification.
pub fn verify_ui_readiness(
    raw: &[u8],
    grant: &Grant<'_>,
    candidate: &UiCandidate,
    devices: BTreeMap<Role, Device<'_>>,
    now_ms: u64,
) -> io::Result<UiMobileStart> {
    let scope = ui_session_scope(grant, candidate)?;
    let window = observation_window(grant, now_ms)?;
    let mut total = 0_u64;
    for role in [Role::Rog, Role::Mac, Role::S21] {
        let peer = devices.get(&role).ok_or_else(bad)?;
        let planned = ui_qualification::provider_wire_bound(role)?;
        check(peer.planned_bytes == planned && peer.read_grant.is_some())?;
        total = total.checked_add(planned).ok_or_else(bad)?;
    }
    let local = devices.get(&Role::Msi).ok_or_else(bad)?;
    check(local.planned_bytes == total && local.read_grant.is_none())?;
    let verified = verify_observations(raw, grant, devices, now_ms, scope, window)?;
    Ok(UiMobileStart {
        scope: verified.scope,
        generation: verified.generation,
        read_grant: verified.read_grant,
        expires_ms: verified.expires_ms,
        issued_ms: verified.issued_ms,
        fresh_until_ms: verified.fresh_until_ms,
    })
}

fn observation_window(grant: &Grant<'_>, now_ms: u64) -> io::Result<(u64, u64)> {
    let issued_ms = grant.issued.checked_mul(1000).ok_or_else(bad)?;
    let expires_ms = grant.expires.checked_mul(1000).ok_or_else(bad)?;
    check(issued_ms <= now_ms && now_ms < expires_ms && expires_ms - issued_ms <= 1_500_000)?;
    Ok((issued_ms, expires_ms))
}

fn verify_observations(
    raw: &[u8],
    grant: &Grant<'_>,
    mut devices: BTreeMap<Role, Device<'_>>,
    now_ms: u64,
    scope: String,
    (issued_ms, expires_ms): (u64, u64),
) -> io::Result<MobileStart> {
    check(devices.keys().copied().eq(Role::ALL))?;
    let msi = devices.get(&Role::Msi).ok_or_else(bad)?;
    check(msi.pin == grant.identity && msi.binary == grant.desktop && msi.planned_bytes > 0)?;
    let evidence: Readiness = serde_json::from_slice(raw)?;
    check(evidence.schema == 1 && evidence.observations.len() == Role::ALL.len())?;
    let mut mobile = None;
    let mut fresh_until_ms = expires_ms - 1;
    for signed in &evidence.observations {
        // The untrusted role selects only a previously enrolled pin. Its content is
        // used solely after verification against that pinned device identity.
        let body = decode(&signed.payload, 4096)?;
        let row: Observation = serde_json::from_slice(&body)?;
        let device = devices.remove(&row.role).ok_or_else(bad)?;
        signed_payload(signed, device.pin, OBSERVATION)?;
        check(
            row.scope == scope
                && row.binary == device.binary
                && row.resource_holder.is_none()
                && row.observed_ms >= issued_ms
                && row.observed_ms <= now_ms
                && now_ms - row.observed_ms <= MAX_OBSERVATION_AGE_MS
                && row.expires_ms > now_ms
                && row.expires_ms <= expires_ms
                && row.planned_bytes == Some(device.planned_bytes)
                && device.planned_bytes > 0
                && row.remaining_bytes >= device.planned_bytes
                && row.read_grant.as_deref() == device.read_grant
                && valid_generation(&row.generation),
        )?;
        if row.role == Role::Msi {
            check(row.generation == grant.generation && row.debt_percent_ms == Some(0))?;
        } else {
            check(row.debt_percent_ms.is_none())?;
        }
        fresh_until_ms = fresh_until_ms
            .min(row.observed_ms.saturating_add(MAX_OBSERVATION_AGE_MS))
            .min(row.expires_ms - 1);
        if row.role == Role::S21 {
            mobile = Some(row);
        }
    }
    check(devices.is_empty())?;
    let row = mobile.ok_or_else(bad)?;
    Ok(MobileStart {
        scope,
        generation: row.generation,
        read_grant: row.read_grant.ok_or_else(bad)?,
        expires_ms: row.expires_ms,
        issued_ms: now_ms,
        fresh_until_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::{
        rand::SystemRandom,
        signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
    };

    fn signing_key() -> io::Result<(Vec<u8>, EcdsaKeyPair)> {
        let random = SystemRandom::new();
        let alg = &ECDSA_P256_SHA256_ASN1_SIGNING;
        let raw = EcdsaKeyPair::generate_pkcs8(alg, &random).map_err(|_| bad())?;
        let signer = EcdsaKeyPair::from_pkcs8(alg, raw.as_ref(), &random).map_err(|_| bad())?;
        Ok((crate::identity::certificate(&signer)?, signer))
    }

    fn signed(
        domain: &[u8],
        payload: &impl Serialize,
        leaf: &[u8],
        signer: &EcdsaKeyPair,
    ) -> io::Result<Signed> {
        let body = serde_json::to_vec(payload)?;
        let signature = signer
            .sign(&SystemRandom::new(), &[domain, &body].concat())
            .map_err(|_| bad())?;
        Ok(Signed {
            leaf: STANDARD.encode(leaf),
            payload: STANDARD.encode(body),
            signature: STANDARD.encode(signature.as_ref()),
        })
    }

    #[test]
    fn pinned_approval_does_not_accept_a_client_self_signed_index() -> io::Result<()> {
        let (trusted, key) = signing_key()?;
        let (foreign, client) = signing_key()?;
        let now_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| bad())?
                .as_millis(),
        )
        .map_err(|_| bad())?;
        let approval = EvidenceApproval {
            schema: 2,
            index: "1".repeat(64),
            commit: "2".repeat(40),
            tree: "3".repeat(40),
            desktop: "4".repeat(64),
            helper: "5".repeat(64),
            protocol: PROTOCOL_DOCUMENT.into(),
            issued_ms: now_ms,
            expires_ms: now_ms + 10_000,
        };
        let good = serde_json::to_vec(&signed(APPROVAL, &approval, &trusted, &key)?)?;
        assert_eq!(
            approved_evidence(&good, &trusted, now_ms)?.index,
            approval.index
        );
        let forged = serde_json::to_vec(&signed(APPROVAL, &approval, &foreign, &client)?)?;
        assert!(approved_evidence(&forged, &trusted, now_ms).is_err());
        assert!(approved_evidence(&good, &trusted, approval.expires_ms).is_err());
        assert!(approved_evidence(&good, &trusted, now_ms - 1).is_err());
        Ok(())
    }

    #[test]
    fn measured_readiness_preserves_capture_time_and_rejects_stale_samples() -> io::Result<()> {
        let pin = "4".repeat(64);
        let sample = || LocalObservation {
            role: Role::S21,
            scope: &pin,
            generation: "21",
            device: Device {
                pin: &pin,
                binary: &pin,
                planned_bytes: 32,
                read_grant: Some(&pin),
            },
            expires_ms: 40_000,
            remaining_bytes: 64,
            debt_percent_ms: None,
        };
        let (valid, _) = measured_observation(sample(), 10_000, 15_000)?;
        assert_eq!(valid.observed_ms, 10_000);
        assert_eq!(valid.remaining_bytes, 64);
        assert!(measured_observation(sample(), 10_000, 15_001).is_err());
        assert!(measured_observation(sample(), 15_001, 15_000).is_err());
        assert!(measured_observation(sample(), 39_000, 40_000).is_err());
        Ok(())
    }

    #[test]
    fn usb_prepared_observation_cannot_be_replaced_by_another_generation_on_the_same_pin()
    -> io::Result<()> {
        let (leaf, key) = signing_key()?;
        let encode = |role, generation: &str| -> io::Result<Vec<u8>> {
            let observation = Observation {
                role,
                generation: generation.into(),
                scope: "1".repeat(64),
                binary: "2".repeat(64),
                observed_ms: 10_000,
                expires_ms: 15_000,
                resource_holder: None,
                remaining_bytes: 500,
                planned_bytes: Some(400),
                debt_percent_ms: None,
                read_grant: Some("3".repeat(64)),
            };
            Ok(serde_json::to_vec(&signed(
                OBSERVATION,
                &observation,
                &leaf,
                &key,
            )?)?)
        };
        let msi = encode(Role::Msi, "2")?;
        let rog = encode(Role::Rog, "3")?;
        let mac = encode(Role::Mac, "4")?;
        let prepared = encode(Role::S21, "5")?;
        let prior = encode(Role::S21, "6")?;
        let bundle = pack_observations([&msi, &rog, &mac, &prepared])?;
        match_prepared_phone(&bundle, &prepared)?;
        assert!(match_prepared_phone(&bundle, &prior).is_err());
        assert!(match_prepared_phone(&bundle, &rog).is_err());
        let duplicate = pack_observations([&msi, &prepared, &mac, &prepared])?;
        assert!(match_prepared_phone(&duplicate, &prepared).is_err());
        Ok(())
    }

    #[test]
    fn expired_admission_refuses_android_listener_before_bind() -> io::Result<()> {
        use kvalah_transport::duplex::{DeliveryEvent, Pair, WireQuota};
        use std::{cell::RefCell, net::Ipv4Addr};

        let random = SystemRandom::new();
        let algorithm = &ECDSA_P256_SHA256_ASN1_SIGNING;
        let raw = EcdsaKeyPair::generate_pkcs8(algorithm, &random).map_err(|_| bad())?;
        let signer =
            EcdsaKeyPair::from_pkcs8(algorithm, raw.as_ref(), &random).map_err(|_| bad())?;
        let certificate = crate::identity::certificate(&signer)?;
        let pin = hex(&hash(&certificate));
        let quota = WireQuota::new(512)?;
        let steps = RefCell::new(Vec::new());
        let mut checks = 0;
        let result = Pair::accept_bounded_observed(
            "192.168.254.1:45891".parse().unwrap(),
            Ipv4Addr::new(192, 168, 254, 2),
            certificate,
            raw.as_ref().to_vec(),
            &pin,
            (
                &mut || {
                    checks += 1;
                    if checks == 1 {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::TimedOut.into())
                    }
                },
                quota.clone(),
            ),
            &|event| {
                let DeliveryEvent::Stage(stage) = event else {
                    panic!("expired start reached transport");
                };
                assert_ne!(stage, "bind", "expired start reached the bind boundary");
                steps.borrow_mut().push(stage);
            },
        );
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::TimedOut));
        assert_eq!(checks, 2);
        assert_eq!(steps.into_inner(), ["tls_identity", "tls_server_config"]);
        assert_eq!(quota.traffic(), (0, 0));
        Ok(())
    }

    #[test]
    fn phone_campaign_refuses_signed_start_without_observation_window() -> io::Result<()> {
        let (certificate, signer) = signing_key()?;
        let pin = hex(&hash(&certificate));
        let v1 = serde_json::json!({
            "scope": "4".repeat(64),
            "generation": "21",
            "read_grant": "5".repeat(64),
            "expires_ms": 90_000,
        });
        let old_domain = b"KVALAH/MT013/mobile-start/1\0";
        let seal = serde_json::to_vec(&signed(old_domain, &v1, &certificate, &signer)?)?;
        assert!(mobile_start(&seal, &pin, 14_000).is_err());
        let missing_window =
            serde_json::to_vec(&signed(MOBILE_START, &v1, &certificate, &signer)?)?;
        assert!(mobile_start(&missing_window, &pin, 14_000).is_err());
        Ok(())
    }

    #[test]
    fn phone_ui_token_requires_its_own_domain_and_current_observations() -> io::Result<()> {
        let (certificate, signer) = signing_key()?;
        let (foreign, _) = signing_key()?;
        let pin = hex(&hash(&certificate));
        let start = UiMobileStart {
            scope: "4".repeat(64),
            generation: "21".into(),
            read_grant: "5".repeat(64),
            expires_ms: 90_000,
            issued_ms: 13_000,
            fresh_until_ms: 17_000,
        };
        let encode = |domain, start: &UiMobileStart| {
            serde_json::to_vec(&signed(domain, start, &certificate, &signer)?)
                .map_err(io::Error::from)
        };
        let good = encode(UI_MOBILE_START, &start)?;
        assert_eq!(ui_mobile_start(&good, &pin, 13_000)?.scope, start.scope);
        assert_eq!(ui_mobile_start(&good, &pin, 17_000)?.generation, "21");
        assert!(ui_mobile_start(&good, &pin, 17_001).is_err());
        assert!(ui_mobile_start(&good, &pin, 12_999).is_err());
        assert!(ui_mobile_start(&good, &hex(&hash(&foreign)), 14_000).is_err());
        assert!(mobile_start(&good, &pin, 14_000).is_err());
        let wrong_domain = encode(MOBILE_START, &start)?;
        assert!(ui_mobile_start(&wrong_domain, &pin, 14_000).is_err());
        let too_long = UiMobileStart {
            fresh_until_ms: 18_001,
            ..start
        };
        assert!(ui_mobile_start(&encode(UI_MOBILE_START, &too_long)?, &pin, 14_000).is_err());
        Ok(())
    }

    #[test]
    fn a_valid_observation_set_rejects_each_substitution_independently() -> io::Result<()> {
        let keys = Role::ALL
            .into_iter()
            .map(|role| Ok((role, signing_key()?)))
            .collect::<io::Result<BTreeMap<_, _>>>()?;
        let pins = keys
            .iter()
            .map(|(&role, (der, _))| (role, hex(&hash(der))))
            .collect::<BTreeMap<_, _>>();
        let build = EvidenceApproval {
            schema: 2,
            index: "1".repeat(64),
            commit: "2".repeat(40),
            tree: "3".repeat(40),
            desktop: "4".repeat(64),
            helper: "5".repeat(64),
            protocol: PROTOCOL_DOCUMENT.into(),
            issued_ms: 1_000,
            expires_ms: 100_000,
        };
        let pin = "6".repeat(64);
        let grant = Grant {
            generation: "18446744073709551615",
            profile: &pin,
            identity: &pins[&Role::Msi],
            consent: &pin,
            config: &pin,
            route: &pin,
            issued: 10,
            expires: 100,
            input: crate::short_pages::FROZEN_ROWS,
            desktop: &build.desktop,
            limits: &pin,
        };
        let expected = || {
            Role::ALL
                .into_iter()
                .map(|role| {
                    (
                        role,
                        Device {
                            pin: &pins[&role],
                            binary: if role == Role::Msi {
                                &build.desktop
                            } else {
                                &pin
                            },
                            planned_bytes: 20,
                            read_grant: (role != Role::Msi).then_some(pin.as_str()),
                        },
                    )
                })
                .collect()
        };
        let perform = |alter: &dyn Fn(&mut Observation), omit| {
            let mut rows = Vec::new();
            for role in Role::ALL {
                if Some(role) == omit {
                    continue;
                }
                let mut row = Observation {
                    role,
                    scope: session_scope(&grant, &build)?,
                    binary: if role == Role::Msi {
                        build.desktop.clone()
                    } else {
                        pin.clone()
                    },
                    observed_ms: 13_000,
                    expires_ms: 90_000,
                    resource_holder: None,
                    remaining_bytes: 21,
                    generation: if role == Role::Msi {
                        grant.generation.into()
                    } else {
                        "10".into()
                    },
                    planned_bytes: Some(20),
                    debt_percent_ms: (role == Role::Msi).then_some(0),
                    read_grant: (role != Role::Msi).then_some(pin.clone()),
                };
                alter(&mut row);
                let (der, key) = &keys[&role];
                rows.push(serde_json::to_vec(&signed(OBSERVATION, &row, der, key)?)?);
            }
            let assembled = match rows.as_slice() {
                [msi, rog, mac, s21] => pack_observations([msi, rog, mac, s21])?,
                _ => return Err(bad()),
            };
            verify_readiness(&assembled, &grant, &build, expected(), 14_000)
        };
        let current = perform(&|_| {}, None)?;
        assert_eq!(current.issued_ms, 14_000);
        assert_eq!(current.fresh_until_ms, 18_000);
        let oldest = perform(
            &|row| {
                if row.role == Role::Rog {
                    row.observed_ms = 11_000;
                }
            },
            None,
        )?;
        assert_eq!(oldest.fresh_until_ms, 16_000);
        let soonest = perform(
            &|row| {
                if row.role == Role::Mac {
                    row.expires_ms = 14_400;
                }
            },
            None,
        )?;
        assert_eq!(soonest.fresh_until_ms, 14_399);
        assert_eq!(soonest.expires_ms, 90_000);
        let (cert, signer) = &keys[&Role::Msi];
        let start = serde_json::to_vec(&signed(MOBILE_START, &oldest, cert, signer)?)?;
        let pin_msi = &pins[&Role::Msi];
        assert!(mobile_start(&start, pin_msi, 13_999).is_err());
        assert!(mobile_start(&start, pin_msi, 14_000).is_ok());
        assert!(mobile_start(&start, pin_msi, 16_000).is_ok());
        assert!(mobile_start(&start, pin_msi, 16_001).is_err());
        assert!(mobile_start(&start, &pins[&Role::S21], 14_000).is_err());
        assert!(ui_mobile_start(&start, pin_msi, 14_000).is_err());
        for role in Role::ALL {
            assert!(perform(&|_| {}, Some(role)).is_err());
        }
        let changes: &[fn(&mut Observation)] = &[
            |r| r.scope = "wrong scope".into(),
            |r| r.binary = "wrong binary".into(),
            |r| r.observed_ms = 8_999,
            |r| r.expires_ms = 14_000,
            |r| r.remaining_bytes = 19,
            |r| r.planned_bytes = Some(19),
            |r| r.resource_holder = Some("busy".into()),
            |r| r.role = Role::Msi,
            |r| r.generation = "18446744073709551616".into(),
        ];
        for change in changes {
            assert!(perform(change, None).is_err());
        }
        Ok(())
    }

    #[test]
    fn ui_observations_require_the_registered_route_budgets_and_five_second_window()
    -> io::Result<()> {
        let keys = Role::ALL
            .into_iter()
            .map(|role| Ok((role, signing_key()?)))
            .collect::<io::Result<BTreeMap<_, _>>>()?;
        let pins = keys
            .iter()
            .map(|(&role, (der, _))| (role, hex(&hash(der))))
            .collect::<BTreeMap<_, _>>();
        let pin = "6".repeat(64);
        let candidate = UiCandidate {
            commit: "1".repeat(40),
            tree: "2".repeat(40),
            helper: "3".repeat(64),
            observer: "4".repeat(64),
        };
        let grant = Grant {
            generation: "18446744073709551615",
            profile: &pin,
            identity: &pins[&Role::Msi],
            consent: &pin,
            config: &pin,
            route: &pin,
            issued: 10,
            expires: 100,
            input: ui_qualification::SUBSET,
            desktop: &pin,
            limits: &pin,
        };
        let budgets: BTreeMap<_, _> = [Role::Rog, Role::Mac, Role::S21]
            .into_iter()
            .map(|role| Ok((role, ui_qualification::provider_wire_bound(role)?)))
            .collect::<io::Result<_>>()?;
        let local = budgets.values().sum();
        let planned = |role| {
            if role == Role::Msi {
                local
            } else {
                budgets[&role]
            }
        };
        let scope = ui_session_scope(&grant, &candidate)?;
        let observations = |alter: &dyn Fn(&mut Observation), missed: Option<Role>| {
            let mut proofs = Vec::new();
            for role in Role::ALL {
                if missed == Some(role) {
                    continue;
                }
                let mut row = Observation {
                    role,
                    scope: scope.clone(),
                    binary: pin.clone(),
                    observed_ms: 13_000,
                    expires_ms: 90_000,
                    resource_holder: None,
                    remaining_bytes: planned(role),
                    generation: if role == Role::Msi {
                        grant.generation.into()
                    } else {
                        "21".into()
                    },
                    planned_bytes: Some(planned(role)),
                    debt_percent_ms: (role == Role::Msi).then_some(0),
                    read_grant: (role != Role::Msi).then(|| pin.clone()),
                };
                alter(&mut row);
                let (der, key) = &keys[&role];
                proofs.push(signed(OBSERVATION, &row, der, key)?);
            }
            serde_json::to_vec(&Readiness {
                schema: 1,
                observations: proofs,
            })
            .map_err(io::Error::from)
        };
        let expected = || {
            Role::ALL
                .into_iter()
                .map(|role| {
                    (
                        role,
                        Device {
                            pin: &pins[&role],
                            binary: &pin,
                            planned_bytes: planned(role),
                            read_grant: (role != Role::Msi).then_some(pin.as_str()),
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>()
        };
        let good = observations(&|_| {}, None)?;
        let qualified = verify_ui_readiness(&good, &grant, &candidate, expected(), 18_000)?;
        assert_eq!(qualified.scope, ui_session_scope(&grant, &candidate)?);
        assert_eq!(qualified.generation, "21");
        assert_eq!(qualified.read_grant, pin);
        assert_eq!(qualified.issued_ms, 18_000);
        assert_eq!(qualified.expires_ms, 90_000);
        assert_eq!(qualified.fresh_until_ms, 18_000);
        let earlier_provider_expiry = observations(
            &|row| {
                if row.role == Role::Rog {
                    row.expires_ms = 16_000;
                }
            },
            None,
        )?;
        let proof = verify_ui_readiness(
            &earlier_provider_expiry,
            &grant,
            &candidate,
            expected(),
            15_000,
        )?;
        assert_eq!(proof.fresh_until_ms, 15_999);
        assert!(proof.validate(16_000).is_err());
        assert!(verify_ui_readiness(&good, &grant, &candidate, expected(), 18_001).is_err());
        assert!(verify_ui_readiness(&good, &grant, &candidate, expected(), 12_999).is_err());

        let changed_observer = UiCandidate {
            observer: "8".repeat(64),
            commit: candidate.commit.clone(),
            tree: candidate.tree.clone(),
            helper: candidate.helper.clone(),
        };
        assert!(verify_ui_readiness(&good, &grant, &changed_observer, expected(), 18_000).is_err());
        let mut wrong_plan = expected();
        wrong_plan
            .get_mut(&Role::S21)
            .ok_or_else(bad)?
            .planned_bytes -= 1;
        assert!(verify_ui_readiness(&good, &grant, &candidate, wrong_plan, 18_000).is_err());
        let missing = observations(&|_| {}, Some(Role::Mac))?;
        assert!(verify_ui_readiness(&missing, &grant, &candidate, expected(), 18_000).is_err());
        let changes: &[fn(&mut Observation)] = &[
            |row| row.scope = "9".repeat(64),
            |row| row.binary = "9".repeat(64),
            |row| row.resource_holder = Some("previous generation".into()),
            |row| row.remaining_bytes -= 1,
            |row| row.expires_ms = 18_000,
            |row| row.read_grant = Some("9".repeat(64)),
            |row| row.generation = "0".into(),
        ];
        for change in changes {
            let wrong = observations(change, None)?;
            assert!(verify_ui_readiness(&wrong, &grant, &candidate, expected(), 18_000).is_err());
        }
        Ok(())
    }
}
