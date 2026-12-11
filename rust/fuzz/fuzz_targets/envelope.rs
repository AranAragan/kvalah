#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    static KEY: std::sync::LazyLock<kvalah_security::PublicIdentity> =
        std::sync::LazyLock::new(|| {
            kvalah_security::PublicIdentity::from_spki_b64(
                "MCowBQYDK2VwAyEA11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=",
            )
            .expect("public RFC 8032 vector")
        });
    let _ = kvalah_security::verify_envelope(input, &KEY);
});
