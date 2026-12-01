use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{
    Signer, SigningKey,
    pkcs8::{EncodePrivateKey, EncodePublicKey},
};
use kvalah_core::{AssignmentId, DeviceId, ErrorCode, KvalahError, Result, SessionId, Timestamp};
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::sha256,
};
use kvalah_security::*;
use proptest::prelude::*;
use serde_json::{Value, json};

const DEVICE: &str = "dev-11111111111111111111111111111111";
const NONCE: &str = "fefefefefefefefefefefefefefefefe";
fn ts(n: u64) -> Timestamp {
    n.try_into().unwrap()
}
// Deterministic public test material, constructed afresh for this fixture only.
fn fixture(seed: u8) -> (SigningKey, PublicIdentity, SyntheticSecretStore) {
    let key = SigningKey::from_bytes(&[seed; 32]);
    let pk = STANDARD.encode(key.verifying_key().to_public_key_der().unwrap().as_bytes());
    let fixture = SyntheticSecretStore::from_pkcs8_b64(
        DEVICE.parse().unwrap(),
        &STANDARD.encode(key.to_pkcs8_der().unwrap().as_bytes()),
    )
    .unwrap();
    (key, PublicIdentity::from_spki_b64(&pk).unwrap(), fixture)
}
fn code<T>(result: Result<T>) -> ErrorCode {
    result.err().expect("expected rejected fixture").code
}

#[test]
fn request_auth_binds_raw_bytes_identity_and_session() {
    let (_, key, signer) = fixture(1);
    let (_, wrongkey, _) = fixture(2);
    let dev: DeviceId = DEVICE.parse().unwrap();
    let other: DeviceId = "dev-other".parse().unwrap();
    let ses: SessionId = "ses-test".parse().unwrap();
    let request = Kc2Request {
        method: "post",
        target: "/v2/devices/heartbeat",
        device: &dev,
        nonce: NONCE,
        timestamp: ts(200_000),
        body: br#"{"session_id":"ses-test"}"#,
    };
    let sig = signer.sign_request(&request).unwrap();
    let reg = || RegisteredDevice {
        id: &dev,
        key: &key,
    };
    let store = IsolatedReplayStore::new(1);
    assert_eq!(
        code(request.authenticate(
            &sig,
            RegisteredDevice {
                id: &dev,
                key: &wrongkey
            },
            ts(200_000),
            &store
        )),
        ErrorCode::BadSignature
    );
    assert_eq!(
        code(request.authenticate(
            &sig,
            RegisteredDevice {
                id: &other,
                key: &key
            },
            ts(200_000),
            &store
        )),
        ErrorCode::Unauthorized
    );
    let changed = Kc2Request {
        body: br#"{"session_id":"ses-tesT"}"#,
        ..request
    };
    assert_eq!(
        code(changed.authenticate(&sig, reg(), ts(200_000), &store)),
        ErrorCode::BadSignature
    );
    for at in [79_999, 320_001] {
        assert_eq!(
            code(request.authenticate(&sig, reg(), ts(at), &store)),
            ErrorCode::ClockSkew
        );
    }
    let claim = request
        .authenticate(&sig, reg(), ts(320_000), &store)
        .unwrap();
    assert_eq!(claim.device(), &dev);
    assert!(claim.check_session(Some(&ses)).is_ok());
    assert_eq!(code(claim.check_session(None)), ErrorCode::SessionRequired);
    assert_eq!(
        code(claim.check_session(Some(&"ses-other".parse().unwrap()))),
        ErrorCode::SessionSuperseded
    );
    assert_eq!(
        code(request.authenticate(&sig, reg(), ts(320_000), &store)),
        ErrorCode::Replay
    );
    let too_large = vec![0; 8 * 1024 * 1024 + 1];
    assert_eq!(
        code(
            Kc2Request {
                body: &too_large,
                ..request
            }
            .signing_bytes()
        ),
        ErrorCode::TooLarge
    );
    assert_eq!(
        code(signer.sign_request(&Kc2Request {
            device: &other,
            ..request
        })),
        ErrorCode::ForbiddenScope
    );
}

#[test]
fn replay_global_capacity_expiry_boundary_and_fail_closed() {
    let store = IsolatedReplayStore::new(1);
    let a = "dev-a".parse().unwrap();
    let b = "dev-b".parse().unwrap();
    let second = "01010101010101010101010101010101";
    store.claim(NONCE, &a, ts(100)).unwrap();
    assert_eq!(code(store.claim(NONCE, &b, ts(101))), ErrorCode::Replay);
    assert_eq!(
        code(store.claim(second, &b, ts(101))),
        ErrorCode::Unavailable
    );
    assert_eq!(code(store.claim(NONCE, &b, ts(241100))), ErrorCode::Replay);
    store.claim(second, &b, ts(241101)).unwrap();
    assert_eq!(code(store.claim(NONCE, &a, ts(100))), ErrorCode::ClockSkew);
    assert_eq!(
        code(store.claim("bad", &a, ts(99))),
        ErrorCode::BadSignature
    );
}

fn envelope(field: &str, value: &Value, key: &SigningKey) -> Vec<u8> {
    let bytes = serde_json::to_vec(value).unwrap();
    let sig = key.sign(&canonical_json(&bytes, Limits::default()).unwrap());
    serde_json::to_vec(&json!({field:value,"signature":STANDARD.encode(sig.to_bytes())})).unwrap()
}

#[test]
fn scoped_signed_manifest_requires_exact_operation_assignment_device_and_lifetime() {
    use kvalah_protocol::dto::{Backend, EvaluationOperation};
    let (private, public, _) = fixture(1);
    let item = json!({"format":"kvalah-expert-fusion/v1","kind":"evaluation-only","device_id":DEVICE,
        "protocol_version":1,"backend":"mlx","evaluation_id":"run-1","operation":"evaluate","assignment_id":"eval-1","model_sha256":sha256(b"fixture"),"expiration":200,"lease_expires_at":195});
    let verified = verify_envelope(&envelope("manifest", &item, &private), &public).unwrap();
    let dev = DEVICE.parse().unwrap();
    let id: AssignmentId = "eval-1".parse().unwrap();
    let scope = EvaluationScope {
        device: &dev,
        assignment: &id,
        evaluation_id: "run-1",
        operation: EvaluationOperation::Evaluate,
        backend: &Backend::Mlx,
        model: sha256(b"fixture"),
    };
    verified.authorize_evaluation(&scope, ts(194)).unwrap();
    assert_eq!(
        code(verified.authorize_evaluation(&scope, ts(195))),
        ErrorCode::LeaseExpired
    );
    let other = "eval-2".parse().unwrap();
    assert_eq!(
        code(verified.authorize_evaluation(
            &EvaluationScope {
                assignment: &other,
                ..scope
            },
            ts(10)
        )),
        ErrorCode::ForbiddenScope
    );
    assert_eq!(
        code(verified.authorize_evaluation(
            &EvaluationScope {
                operation: EvaluationOperation::Preflight,
                ..scope
            },
            ts(10)
        )),
        ErrorCode::ForbiddenScope
    );
    assert_eq!(
        code(verified.authorize_evaluation(
            &EvaluationScope {
                device: &"another".parse().unwrap(),
                ..scope
            },
            ts(10)
        )),
        ErrorCode::ModelUnverified
    );
    let mut wrong = item.clone();
    wrong["format"] = json!("unknown/v2");
    assert_eq!(
        code(verify_envelope(
            &envelope("manifest", &wrong, &private),
            &public
        )),
        ErrorCode::InvalidSchema
    );
    assert_eq!(
        code(verify_envelope(&vec![b' '; (4 << 20) + 1], &public)),
        ErrorCode::TooLarge
    );
}

#[test]
fn storage_scope_binds_all_resource_identifiers_and_enrolled_key() {
    let (private, pk, _) = fixture(1);
    let key = STANDARD.encode(
        private
            .verifying_key()
            .to_public_key_der()
            .unwrap()
            .as_bytes(),
    );
    let device = DEVICE.parse().unwrap();
    let task = "task-1".parse().unwrap();
    let digest = sha256(b"artifact");
    let body = json!({"format":"kvalah-expert-fusion/v1","kind":"storage-read","task":"task-1","artifact":digest,
        "peer":"peer", "fingerprint":"pin", "device":DEVICE,"device_key":key,"expires":120000});
    let env = verify_envelope(&envelope("manifest", &body, &private), &pk).unwrap();
    let scope = StorageScope {
        device: &device,
        device_key: &pk,
        assignment: &task,
        artifact: digest,
        peer: "peer",
        peer_fingerprint: "pin",
    };
    env.authorize_storage(&scope, ts(1)).unwrap();
    assert_eq!(
        code(env.authorize_storage(
            &StorageScope {
                artifact: sha256(b"other"),
                ..scope
            },
            ts(1)
        )),
        ErrorCode::ForbiddenScope
    );
    assert_eq!(
        code(env.authorize_storage(
            &StorageScope {
                peer_fingerprint: "other",
                ..scope
            },
            ts(1)
        )),
        ErrorCode::ForbiddenScope
    );
    assert_eq!(
        code(env.authorize_storage(&scope, ts(120000))),
        ErrorCode::ForbiddenScope
    );
}

#[test]
fn rejects_invalid_crypto_encoding_and_context() {
    let (_, key, store) = fixture(1);
    let record=WorkerRecord::parse(serde_json::to_vec(&json!({"device_id":DEVICE,"assignment_id":"a","evaluation_id":"e","status":"COMPLETE"})).unwrap().as_slice()).unwrap();
    let sig = store.sign_record(&record).unwrap();
    for bad in ["***", "", &sig[..70], &"A".repeat(89)] {
        assert_eq!(code(key.verify(b"fixture", bad)), ErrorCode::BadSignature);
    }
    for bad in ["", "!!!", "AA=="] {
        assert_eq!(
            code(PublicIdentity::from_spki_b64(bad)),
            ErrorCode::BadSignature
        );
        assert_eq!(
            code(SyntheticSecretStore::from_pkcs8_b64(
                DEVICE.parse().unwrap(),
                bad
            )),
            ErrorCode::BadSignature
        );
    }
    assert_eq!(
        code(PublicIdentity::from_spki_b64(&"A".repeat(193))),
        ErrorCode::TooLarge
    );
    assert_eq!(
        code(WorkerRecord::parse(br#"{"kind":"assignment"}"#)),
        ErrorCode::ForbiddenScope
    );
    let wrong = WorkerRecord::parse(
        br#"{"device_id":"dev-other","evaluation_id":"e","assignment_id":"a","status":"COMPLETE"}"#,
    )
    .unwrap();
    assert_eq!(code(store.sign_record(&wrong)), ErrorCode::ForbiddenScope);
}

proptest! {
    #[test]
    fn canonical_kc2_roundtrip_and_line_boundaries(nonce in "[a-f0-9]{32}", body in proptest::collection::vec(any::<u8>(),0..512), at in 0..1_000_000u64) {
        let id=DEVICE.parse().unwrap();
        let req=Kc2Request{method:"post",target:"/v2/devices/heartbeat?query=%D1%8F",device:&id,nonce:&nonce,body:&body,timestamp:ts(at)};
        let mut wire=req.signing_bytes().unwrap();
        let parsed=parse_kc2_message(&wire).unwrap();
        prop_assert_eq!(parsed.body_hash,sha256(&body));
        prop_assert_eq!(parsed.nonce,&nonce);
        prop_assert_eq!(parsed.method,"POST");
        prop_assert_eq!(parsed.timestamp,ts(at));
        wire.push(b'\n');
        prop_assert!(parse_kc2_message(&wire).is_err());
    }
}

#[test]
fn errors_never_contain_private_input() {
    let text = "sensitive-synthetic-placeholder";
    let e: KvalahError = SyntheticSecretStore::from_pkcs8_b64(DEVICE.parse().unwrap(), text)
        .err()
        .unwrap();
    assert!(!e.to_string().contains(text));
}

#[test]
fn http_headers_bind_session_in_binary_upload_and_reject_ambiguity() {
    let (_, key, store) = fixture(9);
    let device = DEVICE.parse().unwrap();
    let session = "ses-a".parse().unwrap();
    let body = [0, 255, 117];
    let target = "/v2/updates/upd-1/content?session_id=ses%2Da";
    let req = Kc2Request {
        method: "PUT",
        target,
        device: &device,
        body: &body,
        timestamp: ts(99),
        nonce: NONCE,
    };
    let sig = store.sign_request(&req).unwrap();
    let mut fields = vec![
        ("X-KC-SIG", sig.as_str()),
        ("x-kc-ts", "99"),
        ("X-KC-Nonce", NONCE),
        ("x-kc-device", DEVICE),
    ];
    let headers = Kc2Headers::parse(&fields).unwrap();
    let auth = headers
        .request("PUT", target, &body)
        .authenticate(
            headers.signature,
            RegisteredDevice {
                id: &device,
                key: &key,
            },
            ts(99),
            &IsolatedReplayStore::new(1),
        )
        .unwrap();
    auth.check_query_session(Some(&session)).unwrap();
    assert_eq!(
        code(auth.check_query_session(Some(&"ses-b".parse().unwrap()))),
        ErrorCode::SessionSuperseded
    );
    fields.push(("x-kc-sig", sig.as_str()));
    assert_eq!(code(Kc2Headers::parse(&fields)), ErrorCode::BadSignature);
    assert_eq!(code(Kc2Headers::parse(&[])), ErrorCode::Unauthorized);
    fields.pop();
    fields[1].1 = "invalid";
    assert_eq!(code(Kc2Headers::parse(&fields)), ErrorCode::ClockSkew);
}

#[test]
fn signed_record_domain_is_confined_and_ambiguous_envelopes_are_rejected() {
    let (private, key, store) = fixture(4);
    let mut body =
        json!({"assignment_id":"a","evaluation_id":"e","device_id":DEVICE,"status":"COMPLETE"});
    body["format"] = json!("kvalah-expert-fusion/v1");
    assert_eq!(
        code(WorkerRecord::parse(&serde_json::to_vec(&body).unwrap())),
        ErrorCode::ForbiddenScope
    );
    let mut wire: Value = serde_json::from_slice(&envelope("manifest", &body, &private)).unwrap();
    wire["record"] = body;
    assert_eq!(
        code(verify_envelope(&serde_json::to_vec(&wire).unwrap(), &key)),
        ErrorCode::InvalidSchema
    );
    let calibration = json!({"method":"fusion-evaluation-cold-warm-v1","device_id":DEVICE,
        "profile":{"purpose":"fusion-evaluation","device_id":DEVICE}});
    let record = WorkerRecord::parse(&serde_json::to_vec(&calibration).unwrap()).unwrap();
    let sig = store.sign_record(&record).unwrap();
    let wire = serde_json::to_vec(&json!({"record":calibration,"signature":sig})).unwrap();
    assert_eq!(
        verify_envelope(&wire, &key).unwrap().kind(),
        &EnvelopeKind::Record
    );
}

#[test]
fn worker_and_coordinator_keep_their_oracle_target_semantics() {
    let (_, key, store) = fixture(3);
    let device = DEVICE.parse().unwrap();
    let raw = Kc2Request {
        method: "GET",
        target: "/v2/devices/state?",
        device: &device,
        body: &[],
        nonce: NONCE,
        timestamp: ts(10),
    };
    let sent = store.sign_request(&raw).unwrap();
    assert!(
        std::str::from_utf8(&raw.signing_bytes().unwrap())
            .unwrap()
            .contains("/v2/devices/state?\n")
    );
    assert_eq!(
        code(raw.authenticate(
            &sent,
            RegisteredDevice {
                id: &device,
                key: &key
            },
            ts(10),
            &IsolatedReplayStore::new(1)
        )),
        ErrorCode::BadSignature
    );
}
