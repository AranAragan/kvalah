#![no_main]

use kvalah_protocol::canonical::{Limits, canonical_json};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    let limits = Limits {
        input_bytes: 8192,
        output_bytes: 16384,
        depth: 48,
        nodes: 4096,
    };
    if let Ok(canonical) = canonical_json(input, limits) {
        assert!(canonical.len() <= limits.output_bytes);
        if canonical.len() <= limits.input_bytes {
            assert_eq!(canonical_json(&canonical, limits).unwrap(), canonical);
        }
    }
});
