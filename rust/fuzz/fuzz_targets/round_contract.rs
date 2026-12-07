#![no_main]
use kvalah_scheduler::RoundContract;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    if let Ok(value) = serde_json::from_slice::<RoundContract>(input)
        && let Ok(preview) = value.preview()
    {
        let mut reordered = preview.contract().clone();
        reordered.slots.reverse();
        assert!(reordered.confirm(preview.digest()).is_ok());
    }
});
