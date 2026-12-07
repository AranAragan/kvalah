use kvalah_transport::{
    Client, Diagnostic, Limits,
    lifecycle::{State, retry_delay},
    response_error,
};
use proptest::prelude::*;
use std::time::Duration;

proptest! {
    #[test] fn arbitrary_payload_is_bounded(status in 100u16..600, body in proptest::collection::vec(any::<u8>(),0..256)) {
        let decision=response_error(status,&body);
        prop_assert_eq!(decision.is_none(),status<300);
        if let Some(error)=decision {prop_assert_eq!(error.http_status,Some(status));}
    }
    #[test] fn retry_delays_cap_even_on_untrusted_retry_after(n in any::<u8>(),jitter in any::<u16>(),secs in any::<u64>()) {
        let delay=retry_delay(n,jitter,Some(Duration::from_secs(secs)));
        prop_assert!(delay<=Duration::from_secs(60));
    }
}
#[test]
fn deny_non_enrolled_endpoints_and_limits() {
    let pin = "00".repeat(32);
    for url in [
        "http://localhost",
        "https://user@localhost",
        "https://localhost/path",
        "https://localhost/?test",
        "https://localhost/#x",
    ] {
        assert!(Client::new(url, &pin, Limits::default()).is_err(), "{url}");
    }
    assert!(Client::new("https://127.0.0.1", "not-a-pin", Limits::default()).is_err());
    assert!(
        Client::new(
            "https://127.0.0.1",
            &pin,
            Limits {
                header_bytes: 8,
                ..Limits::default()
            }
        )
        .is_err()
    );
}
#[test]
fn wire_reasons_and_worker_state() {
    let e = response_error(
        401,
        br#"{"error":{"code":"BAD_SIGNATURE","correlation_id":"one"}}"#,
    )
    .unwrap();
    assert_eq!(e.category, Diagnostic::InvalidSignature);
    assert_eq!(e.code, "BAD_SIGNATURE");
    assert_eq!(e.correlation_id.as_deref(), Some("one"));
    assert!(e.terminal());
    let e = response_error(429, b"n/a").unwrap();
    assert_eq!(e.category, Diagnostic::RateLimited);
    assert_eq!(e.code, "INTERNAL");
    let e = response_error(503, &vec![0; 65537]).unwrap();
    assert_eq!(e.code, "TOO_LARGE");
    assert_eq!(State::Terminated.worker_state(), "ERROR_RECOVERABLE");
    assert_eq!(State::Connected.worker_state(), "IDLE");
}
