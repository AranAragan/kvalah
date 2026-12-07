use kvalah_core::{ErrorCode, MAX_SAFE_INTEGER, Sha256Digest};
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    dto::{DeviceCapabilities, Field, Heartbeat, OffloadMessage, decode},
    hash::{sha256, sha256_reader},
    signing::{coordinator_request_target, verify_ed25519_spki},
    tensors::{Layout, Tensor, header_from_bytes, write_tensors},
};
use proptest::prelude::*;
use std::io::Cursor;

proptest! {
    #[test]
    fn unicode_scalars_escape_and_round_trip(text in any::<String>()) {
        let input = serde_json::to_vec(&text).unwrap();
        let rendered = canonical_json(&input, Limits::default()).unwrap();
        prop_assert_eq!(serde_json::from_slice::<String>(&rendered).unwrap(), text);
        prop_assert_eq!(canonical_json(&rendered, Limits::default()).unwrap(), rendered);
    }

    #[test]
    fn serialize_finite_f64_losslessly(bits in any::<u64>()) {
        let number = f64::from_bits(bits);
        prop_assume!(number.is_finite());
        let input = number.to_string();
        let output = canonical_json(input.as_bytes(), Limits::default()).unwrap();
        let roundtrip = std::str::from_utf8(&output).unwrap().parse::<f64>().unwrap();
        prop_assert_eq!(roundtrip.to_bits(), if number == 0.0 { 0 } else { number.to_bits() });
    }

    #[test]
    fn streaming_hash_matches_byte_hash(bytes in proptest::collection::vec(any::<u8>(),0..8192)) {
        let digest = sha256(&bytes);
        prop_assert_eq!(sha256_reader(Cursor::new(&bytes)).unwrap(), digest);
        prop_assert_eq!(digest.to_string().parse::<Sha256Digest>().unwrap(), digest);
    }

    #[test]
    fn malformed_payloads_are_bounded(bytes in proptest::collection::vec(any::<u8>(),0..2048)) {
        let limits = Limits { input_bytes:2048, output_bytes:4096, depth:32, nodes:1024 };
        if let Ok(output) = canonical_json(&bytes, limits) {
            prop_assert!(output.len() <= limits.output_bytes);
        }
        let _ = header_from_bytes(&bytes, Layout::Legacy, 2048);
        let _ = header_from_bytes(&bytes, Layout::Fusion, 2048);
        let _ = decode::<OffloadMessage>(&bytes, limits);
        let _ = decode::<DeviceCapabilities>(&bytes, limits);
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let _ = verify_ed25519_spki(text, &bytes, text);
            let _ = coordinator_request_target(text);
        }
    }

    #[test]
    fn offsets_cover_the_file_and_fail_on_truncation(words in proptest::collection::vec(any::<i16>(),0..257)) {
        let bytes: Vec<_> = words.iter().flat_map(|n| f32::from(*n).to_le_bytes()).collect();
        let shape = [words.len() as u64];
        let mut written = vec![];
        write_tensors(&mut written, &[Tensor {name:"shape.A",shape:&shape,data:&bytes}], Layout::Legacy, None, 4096).unwrap();
        let header = header_from_bytes(&written, Layout::Legacy, 4096).unwrap();
        let range = &header.tensors[0];
        prop_assert_eq!(&written[range.start as usize..], bytes.as_slice());
        prop_assert!(header_from_bytes(&written[..written.len()-1], Layout::Legacy, 4096).is_err());
    }

    #[test]
    fn dto_safe_integer_boundary_and_nullable_fields(index in proptest::sample::select(vec![0,1,MAX_SAFE_INTEGER,MAX_SAFE_INTEGER+1,u64::MAX])) {
        let json = format!(r#"{{"epoch":0,"index":{index}}}"#);
        prop_assert_eq!(decode::<kvalah_core::TrainCursor>(json.as_bytes(), Limits::default()).is_ok(), index <= MAX_SAFE_INTEGER);
        let heart = decode::<Heartbeat>(br#"{"session_id":"fixture","capabilities":null}"#, Limits::default()).unwrap();
        prop_assert!(matches!(heart.status,Field::Absent));
        prop_assert!(matches!(heart.capabilities,Field::Null));
    }
}

#[test]
fn unpaired_surrogates_have_js_output_and_depth_is_limited() {
    let limits = Limits::default();
    let input = br#"{"\ue000":"\ud800","\ud83d\ude00":"\uDC00","k":2,"k":-0}"#;
    let encoded = canonical_json(input, limits).unwrap();
    assert_eq!(
        std::str::from_utf8(&encoded).unwrap(),
        r#"{"k":0,"😀":"\udc00","":"\ud800"}"#
    );
    let input = "[".repeat(300) + "null" + &"]".repeat(300);
    assert_eq!(
        canonical_json(input.as_bytes(), limits).unwrap_err().code,
        ErrorCode::TooLarge
    );
    assert_eq!(
        canonical_json(
            b"1e-6",
            Limits {
                output_bytes: 3,
                ..limits
            }
        )
        .unwrap_err()
        .code,
        ErrorCode::TooLarge
    );
}

#[test]
fn rfc8032_empty_message_cross_verifies_in_both_directions() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};
    let seed: Sha256Digest = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"
        .parse()
        .unwrap();
    let key = SigningKey::from_bytes(seed.as_bytes());
    let public = STANDARD.encode(key.verifying_key().to_public_key_der().unwrap());
    let signature = STANDARD.encode(key.sign(b"").to_bytes());
    let golden = include_str!("../../../tests/fixtures/golden.json");
    let observations: serde_json::Value = serde_json::from_str(golden).unwrap();
    assert!(
        observations["observations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| { row["id"] == "signature.rfc8032" && row["outcome"]["value"] == true })
    );
    let cases: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/cases.json")).unwrap();
    let row = cases
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "signature.rfc8032")
        .unwrap();
    assert_eq!(row["key"], public);
    assert_eq!(row["signature"], signature);
    verify_ed25519_spki(&public, b"", &signature).unwrap();
    assert_eq!(
        verify_ed25519_spki(&public, b"changed", &signature)
            .unwrap_err()
            .code,
        ErrorCode::BadSignature
    );
}
