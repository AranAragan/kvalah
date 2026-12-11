#![no_main]
use libfuzzer_sys::fuzz_target;
fuzz_target!(|data: &[u8]| {
    if let Ok(value) = kvalah_storage::ChunkPlan::parse(data) {
        assert!(value.part_length(0).is_ok());
        assert!(value.part_length(u64::MAX).is_err());
    }
});
