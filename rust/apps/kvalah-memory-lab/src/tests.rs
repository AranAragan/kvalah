
use super::*;
use x509_parser::prelude::{FromDer, X509Certificate};

#[test]
fn sequence_and_corpus_cannot_be_replayed() {
    let id = hash(b"cas");
    let context = hash(b"manifest");
    let h: [u8; 74] = head(1, b'G', &context, &id).try_into().unwrap();
    assert_eq!(header(&h, 1, &context).unwrap(), (b'G', id));
    for pos in [0, 4, 8, 10, 41] {
        let mut copy = h;
        copy[pos] ^= 1;
        assert!(header(&copy, 1, &context).is_err());
    }
    assert!(header(&h, 0, &context).is_err());
    assert!(header(&h, 1, &id).is_err());
    assert!(parse_id("../identity.pk8").is_err());
}

#[test]
fn pin_is_a_signed_lab_leaf_and_receipts_bind_session() {
    let r = SystemRandom::new();
    let alg = &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING;
    let secret = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &r).unwrap();
    let k = ring::signature::EcdsaKeyPair::from_pkcs8(alg, secret.as_ref(), &r).unwrap();
    let der = identity::certificate(&k).unwrap();
    let (rest, x) = X509Certificate::from_der(&der).unwrap();
    assert!(rest.is_empty() && x.verify_signature(None).is_ok());
    assert!(x.key_usage().unwrap().unwrap().value.digital_signature());
    let verifier = UnparsedPublicKey::new(
        &ECDSA_P256_SHA256_ASN1,
        x.public_key().subject_public_key.data.as_ref(),
    );
    let h = head(9, b'H', &hash(b"protocol"), &hash(b"key"));
    let session = hash(&der);
    let msg = signed(&session, &h, 1);
    let sig = k.sign(&r, &msg).unwrap();
    assert!(verifier.verify(&msg, sig.as_ref()).is_ok());
    assert!(
        verifier
            .verify(&signed(&session, &h, 0), sig.as_ref())
            .is_err()
    );
    assert!(
        verifier
            .verify(&signed(&hash(b"new"), &h, 1), sig.as_ref())
            .is_err()
    );
}

#[test]
fn bad_lengths_and_non_finite_vectors_are_rejected_before_write() {
    for data in [vec![], vec![1; LEN - 1], vec![2; LEN + 1], vec![255; LEN]] {
        assert!(vector(&data, &hash(&data)).is_err());
    }
}

#[test]
#[ignore = "private local real-vector fixture"]
fn real_fragment_retry_and_corruption() {
    let dir = PathBuf::from(std::env::var_os("MT_TEST_DIR").unwrap());
    let data = read_limited(&dir.join("row.fp16"), LEN as u64).unwrap();
    let id = hash(&data);
    let root = dir.join("cache");
    assert!(!root.exists());
    let mut store = Store::open(root.clone()).unwrap();
    assert!(store.get(&id).unwrap().is_none());
    assert!(store.put(&id, &data).unwrap());
    let mut reopened = Store::open(root.clone()).unwrap();
    assert!(!reopened.put(&id, &data).unwrap());
    assert_eq!(reopened.count, 1);
    assert_eq!(reopened.get(&id).unwrap().unwrap(), data);
    let mut damaged = data.clone();
    damaged[99] ^= 1;
    assert!(reopened.put(&id, &damaged).is_err());
    fs::write(root.join(hex(&id)), damaged).unwrap();
    assert!(reopened.get(&id).is_err());
}
