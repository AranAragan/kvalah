//! Offline test driver. Reads one bounded synthetic request or a historical
//! verification request on stdin. Never opens a credential file.
use kvalah_core::{DeviceId, ErrorCode, KvalahError, Result, Timestamp};
use kvalah_security::{
    IsolatedReplayStore, Kc2Request, PublicIdentity, RegisteredDevice, SecretStore,
    SyntheticSecretStore, WorkerRecord, parse_kc2_message, verify_envelope,
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::io::{self, Read};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Verify {
        key: String,
        envelope: Box<RawValue>,
    },
    Matrix(Box<MatrixInput>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MatrixInput {
    key: String,
    fixture_pkcs8: String,
    device: DeviceId,
    timestamp: Timestamp,
    nonce: String,
    method: String,
    target: String,
    body: String,
    session: kvalah_core::SessionId,
    node_request_signature: String,
    node_record_signature: String,
    record: Box<RawValue>,
}

fn process(input: Input) -> Result<Value> {
    match input {
        Input::Verify { key, envelope } => {
            let key = PublicIdentity::from_spki_b64(&key)?;
            let proof = verify_envelope(envelope.get().as_bytes(), &key)?;
            Ok(
                json!({"payload_sha256":kvalah_protocol::hash::sha256(proof.canonical_payload()),"fingerprint":key.fingerprint()}),
            )
        }
        Input::Matrix(input) => {
            let MatrixInput {
                key,
                fixture_pkcs8,
                device,
                timestamp,
                nonce,
                method,
                target,
                body,
                session,
                node_request_signature,
                node_record_signature,
                record,
            } = *input;
            let fixture_pkcs8 = zeroize::Zeroizing::new(fixture_pkcs8);
            let store = SyntheticSecretStore::from_pkcs8_b64(device.clone(), &fixture_pkcs8)?;
            let key = PublicIdentity::from_spki_b64(&key)?;
            if key.digest() != store.identity().digest() {
                return Err(KvalahError::new(ErrorCode::BadSignature, "key mismatch"));
            }
            let req = Kc2Request {
                method: &method,
                target: &target,
                body: body.as_bytes(),
                device: &device,
                timestamp,
                nonce: &nonce,
            };
            let signed_bytes = req.signing_bytes()?;
            parse_kc2_message(&signed_bytes)?;
            let rust_request_signature = store.sign_request(&req)?;
            for sig in [&node_request_signature, &rust_request_signature] {
                req.authenticate(
                    sig,
                    RegisteredDevice {
                        id: &device,
                        key: &key,
                    },
                    timestamp,
                    &IsolatedReplayStore::new(1),
                )?
                .check_session(Some(&session))?;
            }
            let worker_record = WorkerRecord::parse(record.get().as_bytes())?;
            let rust_record_signature = store.sign_record(&worker_record)?;
            for sig in [&node_record_signature, &rust_record_signature] {
                let wire = serde_json::to_vec(&json!({"record":record,"signature":sig})).unwrap();
                verify_envelope(&wire, &key)?;
            }
            Ok(
                json!({"rust_request_signature": rust_request_signature,"rust_record_signature":rust_record_signature,
                "signed_sha256":kvalah_protocol::hash::sha256(&signed_bytes),
                "key_sha256":key.digest(),"fingerprint":key.fingerprint()}),
            )
        }
    }
}

fn main() {
    let mut raw = zeroize::Zeroizing::new(Vec::new());
    const MAX: u64 = (4 << 20) + 1024;
    let result = match io::stdin().take(MAX + 1).read_to_end(&mut raw) {
        Ok(_) if raw.len() as u64 <= MAX => serde_json::from_slice(&raw)
            .map_err(|_| KvalahError::new(ErrorCode::InvalidSchema, "invalid fixture input"))
            .and_then(process),
        _ => Err(KvalahError::new(
            ErrorCode::TooLarge,
            "oversize fixture input",
        )),
    };
    match result {
        Ok(value) => println!("{}", json!({"ok":true,"value":value})),
        Err(e) => println!("{}", json!({"ok":false,"code":e.code.name()})),
    }
}
