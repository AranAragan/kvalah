#![no_main]

use kvalah_protocol::tensors::{Layout, header_from_bytes, verify_file};
use libfuzzer_sys::fuzz_target;
use std::io::Cursor;

fuzz_target!(|input: &[u8]| {
    for layout in [Layout::Legacy, Layout::Fusion] {
        if header_from_bytes(input, layout, 64 * 1024).is_ok() && input.len() <= 64 * 1024 {
            let _ = verify_file(&mut Cursor::new(input), input.len() as u64, layout, None);
        }
    }
});
