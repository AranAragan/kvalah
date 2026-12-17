//! Enrolled Coordinator HTTPS v2, with independent control and transfer capacity.
pub mod adaptive;
mod client;
pub mod duplex;
mod error;
pub mod lifecycle;
pub mod server;
mod tls;
pub use tls::{paired_receipt_key, parse_certificate_pin};
pub mod traffic;
pub use client::{Channel, Client, Limits, PART_READ_LIMIT, Reply, RequestBody, Timings};
pub use error::{Diagnostic, Phase, TransportError, response_error};
pub use hyper::http::{HeaderMap, Method, Request};
pub use tokio_util::sync::CancellationToken;

/// Bind the stored identity to precisely the bytes that Hyper will send.
pub fn signed_request(
    store: &(impl kvalah_security::SecretStore + ?Sized),
    request: &kvalah_security::Kc2Request<'_>,
) -> Result<Request<RequestBody>, TransportError> {
    let signature = store
        .sign_request(request)
        .map_err(|e| TransportError::new(Diagnostic::InvalidSignature, e.code.name()))?;
    Request::builder()
        .method(request.method)
        .uri(request.target)
        .header("x-kc-device", request.device.as_str())
        .header("x-kc-ts", request.timestamp.get())
        .header("x-kc-nonce", request.nonce)
        .header("x-kc-sig", signature)
        .body(RequestBody::bytes(bytes::Bytes::copy_from_slice(
            request.body,
        )))
        .map_err(|_| TransportError::schema())
}
