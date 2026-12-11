#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    let _ = kvalah_daemon::read_request(&mut std::io::Cursor::new(input));
});
