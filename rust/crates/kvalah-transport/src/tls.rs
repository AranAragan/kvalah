use crate::{Diagnostic, Phase, TransportError};
use rustls::{
    CertificateError, ClientConfig, CommonState, DigitallySignedStruct, Error, NamedGroup,
    SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use sha2::{Digest, Sha256};
use std::sync::{Arc, OnceLock};
use x509_parser::prelude::{ASN1Time, FromDer, X509Certificate};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeyExchange {
    Preferred,
    Required,
    ClassicalCompatibility,
}

impl KeyExchange {
    pub(crate) fn configured() -> Result<Self, TransportError> {
        match std::env::var("KVALAH_PEER_TLS").as_deref() {
            Ok("hybrid-preferred") | Err(std::env::VarError::NotPresent) => Ok(Self::Preferred),
            Ok("hybrid-required") => Ok(Self::Required),
            Ok("classical-compat") => Ok(Self::ClassicalCompatibility),
            _ => Err(
                TransportError::new(Diagnostic::TlsError, "PEER_TLS_POLICY_INVALID")
                    .during(Phase::Tls),
            ),
        }
    }

    pub(crate) fn versions(self) -> &'static [&'static rustls::SupportedProtocolVersion] {
        const TLS13_ONLY: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];
        if self == Self::Required {
            TLS13_ONLY
        } else {
            rustls::DEFAULT_VERSIONS
        }
    }

    pub(crate) fn check(
        self,
        tls: &CommonState,
        side: &'static str,
        elapsed: std::time::Duration,
    ) -> Result<(), TransportError> {
        let group = tls
            .negotiated_key_exchange_group()
            .map(|group| group.name());
        let hybrid = group == Some(NamedGroup::X25519MLKEM768);
        if std::env::var_os("KVALAH_PEER_TLS_TRACE").is_some() {
            eprintln!(
                "{}",
                serde_json::json!({"event":"peer_tls","side":side,"policy":format!("{self:?}"),
                "group":group.map(|group|format!("{group:?}")),
                "kind":tls.handshake_kind().map(|kind|format!("{kind:?}")), "hybrid":hybrid,
                "handshake_us":elapsed.as_micros(), "compatibility_fallback":self==Self::Preferred&&!hybrid})
            );
        }
        if self == Self::Required && !hybrid {
            return Err(
                TransportError::new(Diagnostic::TlsError, "PEER_TLS_HYBRID_REQUIRED")
                    .during(Phase::Tls),
            );
        }
        Ok(())
    }
}

pub(crate) fn provider(mode: KeyExchange) -> Arc<CryptoProvider> {
    use aws_lc_rs::kx_group::{SECP256R1, SECP384R1, X25519, X25519MLKEM768};
    static PREFERRED: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    static REQUIRED: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    static CLASSICAL: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    match mode {
        KeyExchange::Preferred => PREFERRED.get_or_init(|| {
            let mut provider = aws_lc_rs::default_provider();
            provider.kx_groups = vec![X25519MLKEM768, X25519, SECP256R1, SECP384R1];
            Arc::new(provider)
        }),
        KeyExchange::Required => REQUIRED.get_or_init(|| {
            let mut provider = aws_lc_rs::default_provider();
            provider.kx_groups = vec![X25519MLKEM768];
            Arc::new(provider)
        }),
        KeyExchange::ClassicalCompatibility => CLASSICAL.get_or_init(|| {
            let mut provider = aws_lc_rs::default_provider();
            provider.kx_groups = vec![X25519, SECP256R1, SECP384R1];
            Arc::new(provider)
        }),
    }
    .clone()
}

#[derive(Debug)]
struct CoordinatorIdentity {
    fingerprint: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl CoordinatorIdentity {
    fn check_leaf(
        &self,
        leaf: &CertificateDer<'_>,
        now: UnixTime,
        client: bool,
    ) -> Result<(), Error> {
        // The enrolled SHA-256 of the actual leaf is Kvalah's endpoint identity,
        // including LAN IP changes. It is never obtained from an unauthenticated request.
        if Sha256::digest(leaf.as_ref()).as_slice() != self.fingerprint {
            return Err(Error::General("kvalah:pin_mismatch".into()));
        }
        let bad = || Error::InvalidCertificate(CertificateError::BadEncoding);
        let (rest, cert) = X509Certificate::from_der(leaf.as_ref()).map_err(|_| bad())?;
        if !rest.is_empty() || cert.subject() != cert.issuer() {
            return Err(bad());
        }
        use x509_parser::extensions::ParsedExtension;
        cert.extensions_map().map_err(|_| bad())?;
        for extension in cert.extensions() {
            if matches!(
                extension.parsed_extension(),
                ParsedExtension::ParseError { .. }
            ) {
                return Err(bad());
            }
            if extension.critical
                && !matches!(
                    extension.parsed_extension(),
                    ParsedExtension::BasicConstraints(_)
                        | ParsedExtension::KeyUsage(_)
                        | ParsedExtension::ExtendedKeyUsage(_)
                        | ParsedExtension::SubjectAlternativeName(_)
                )
            {
                return Err(Error::InvalidCertificate(
                    CertificateError::UnhandledCriticalExtension,
                ));
            }
        }
        let now = ASN1Time::from_timestamp(now.as_secs().try_into().map_err(|_| bad())?)
            .map_err(|_| bad())?;
        if now < cert.validity().not_before {
            return Err(Error::InvalidCertificate(CertificateError::NotValidYet));
        }
        if now > cert.validity().not_after {
            return Err(Error::InvalidCertificate(CertificateError::Expired));
        }
        if cert
            .extended_key_usage()
            .map_err(|_| bad())?
            .is_some_and(|eku| {
                !(if client {
                    eku.value.client_auth
                } else {
                    eku.value.server_auth
                }) && !eku.value.any
            })
            || cert
                .key_usage()
                .map_err(|_| bad())?
                .is_some_and(|ku| !ku.value.digital_signature())
        {
            return Err(Error::General("kvalah:certificate_purpose".into()));
        }
        // The dev.8 coordinator generates a self-signed P-256 CA:TRUE leaf.
        // A public-web end-entity chain verifier rejects that enrolled format.
        cert.verify_signature(None)
            .map_err(|_| Error::InvalidCertificate(CertificateError::BadSignature))?;
        Ok(())
    }
}

use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
pub(crate) fn enrolled_client(
    pin: [u8; 32],
    provider: Arc<CryptoProvider>,
) -> Arc<dyn ClientCertVerifier> {
    Arc::new(CoordinatorIdentity {
        fingerprint: pin,
        provider,
    })
}
impl ClientCertVerifier for CoordinatorIdentity {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }
    fn client_auth_mandatory(&self) -> bool {
        true
    }
    fn verify_client_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        if !chain.is_empty() {
            return Err(Error::InvalidCertificate(CertificateError::BadEncoding));
        }
        self.check_leaf(leaf, now, true)?;
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        ServerCertVerifier::verify_tls12_signature(self, msg, cert, sig)
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        ServerCertVerifier::verify_tls13_signature(self, msg, cert, sig)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ServerCertVerifier::supported_verify_schemes(self)
    }
}
impl ServerCertVerifier for CoordinatorIdentity {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.check_leaf(leaf, now, false)?;
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(
            msg,
            cert,
            sig,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            msg,
            cert,
            sig,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Parse the exact certificate fingerprint formats used by KC2 pairing.
pub fn parse_certificate_pin(fingerprint: &str) -> Result<[u8; 32], TransportError> {
    let compact = if fingerprint.len() == 95 && fingerprint.split(':').all(|x| x.len() == 2) {
        fingerprint.replace(':', "")
    } else {
        fingerprint.to_string()
    };
    if compact.len() != 64 || !compact.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(TransportError::schema());
    }
    let mut pin = [0; 32];
    for (i, b) in pin.iter_mut().enumerate() {
        *b = u8::from_str_radix(&compact[i * 2..i * 2 + 2], 16)
            .map_err(|_| TransportError::schema())?;
    }
    Ok(pin)
}

pub(crate) fn client_config(
    fingerprint: &str,
    mode: KeyExchange,
    identity: Option<(
        CertificateDer<'static>,
        rustls::pki_types::PrivateKeyDer<'static>,
    )>,
) -> Result<Arc<ClientConfig>, TransportError> {
    let pin = parse_certificate_pin(fingerprint)?;
    let provider = provider(mode);
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(mode.versions())
        .map_err(|_| TransportError::local(Diagnostic::TlsError))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(CoordinatorIdentity {
            fingerprint: pin,
            provider,
        }));
    let config = match identity {
        None => config.with_no_client_auth(),
        Some((cert, key)) => config
            .with_client_auth_cert(vec![cert], key)
            .map_err(|_| TransportError::local(Diagnostic::TlsError))?,
    };
    Ok(Arc::new(config))
}

/// Return the receipt verification point only after checking the exact
/// registered, self-signed laboratory leaf and its intended TLS purpose.
pub fn paired_receipt_key(der: &[u8], pin: &str, client: bool) -> Option<Vec<u8>> {
    let identity = CoordinatorIdentity {
        fingerprint: parse_certificate_pin(pin).ok()?,
        provider: provider(KeyExchange::Required),
    };
    identity
        .check_leaf(&CertificateDer::from(der), UnixTime::now(), client)
        .ok()?;
    let (_, cert) = X509Certificate::from_der(der).ok()?;
    let bytes = cert.public_key().subject_public_key.data.as_ref();
    (bytes.len() == 65 && bytes[0] == 4).then(|| bytes.to_vec())
}
