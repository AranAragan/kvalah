#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    if let Ok(key) = std::str::from_utf8(input) {
        let _ = kvalah_security::PublicIdentity::from_spki_b64(key);
    }
});
