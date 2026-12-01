#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    let size = input.first().copied().unwrap_or(1).max(1) as usize;
    let mut decoder = kvalah_python::JsonlDecoder::new(4096);
    for part in input.chunks(size) {
        if decoder.push(part, |_| Ok(())).is_err() {
            return;
        }
    }
    let _ = decoder.finish();
});
