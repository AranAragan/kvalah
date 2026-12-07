#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    if let Some((code, body)) = input.split_first_chunk::<2>() {
        let _ = kvalah_transport::response_error(u16::from_be_bytes(*code), body);
    }
});
