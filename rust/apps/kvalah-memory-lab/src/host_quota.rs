//! Binds a provider's two durable quota records to the existing pinned TLS identity.
use crate::{campaign_readiness, hex, parse_id};
use serde::{Deserialize, Serialize};
use std::io;

const DOMAIN: &[u8] = b"Kvalah-MT013-provider-quota/v1\0";

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderReceipt {
    pub reservation_sha256: String,
    pub settlement_sha256: String,
    pub exporter_binding: Option<String>,
}

impl ProviderReceipt {
    fn validate(&self) -> io::Result<()> {
        for id in [&self.reservation_sha256, &self.settlement_sha256]
            .into_iter()
            .chain(self.exporter_binding.as_ref())
        {
            if hex(&parse_id(id)?) != *id {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "noncanonical provider quota digest",
                ));
            }
        }
        Ok(())
    }
}

pub fn sign(receipt: &ProviderReceipt, provider_pin: &str) -> io::Result<Vec<u8>> {
    receipt.validate()?;
    campaign_readiness::sign_payload(DOMAIN, receipt, provider_pin)
}

pub fn verify(raw: &[u8], provider_pin: &str) -> io::Result<ProviderReceipt> {
    if raw.len() > 8192 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "provider quota receipt exceeds its limit",
        ));
    }
    let envelope = serde_json::from_slice(raw)?;
    let payload = campaign_readiness::signed_payload(&envelope, provider_pin, DOMAIN)?;
    let receipt: ProviderReceipt = serde_json::from_slice(&payload)?;
    receipt.validate()?;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use ring::{
        rand::SystemRandom,
        signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
    };
    use serde_json::json;

    #[test]
    fn signed_quota_receipt_rejects_a_replaced_digest_or_provider() -> io::Result<()> {
        let rng = SystemRandom::new();
        let scheme = &ECDSA_P256_SHA256_ASN1_SIGNING;
        let key = EcdsaKeyPair::generate_pkcs8(scheme, &rng).map_err(|_| crate::bad())?;
        let key = EcdsaKeyPair::from_pkcs8(scheme, key.as_ref(), &rng).map_err(|_| crate::bad())?;
        let leaf = crate::identity::certificate(&key)?;
        let pin = hex(&crate::hash(&leaf));
        let receipt = ProviderReceipt {
            reservation_sha256: "1".repeat(64),
            settlement_sha256: "2".repeat(64),
            exporter_binding: Some("3".repeat(64)),
        };
        let payload = serde_json::to_vec(&receipt)?;
        let signature = key
            .sign(&rng, &[DOMAIN, &payload].concat())
            .map_err(|_| crate::bad())?;
        let signed = |payload: &[u8]| {
            serde_json::to_vec(&json!({
                "leaf":STANDARD.encode(&leaf),"payload":STANDARD.encode(payload),
                "signature":STANDARD.encode(signature.as_ref()),
            }))
        };
        assert_eq!(verify(&signed(&payload)?, &pin)?, receipt);
        assert!(verify(&signed(&payload)?, &"9".repeat(64)).is_err());
        let mut edited = receipt;
        edited.exporter_binding = Some("6".repeat(64));
        assert!(verify(&signed(&serde_json::to_vec(&edited)?)?, &pin).is_err());
        Ok(())
    }
}
