#![no_main]

use kvalah_protocol::{
    canonical::Limits,
    dto::{EvaluationContract, OffloadMessage, SidecarMessage, decode},
    signing::{coordinator_request_target, verify_ed25519_spki},
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    let limits = Limits {
        input_bytes: 8192,
        output_bytes: 16384,
        depth: 48,
        nodes: 4096,
    };
    if let Ok(message) = decode::<OffloadMessage>(input, limits) {
        let _ = message.validate();
    }
    let _ = decode::<SidecarMessage>(input, limits);
    let _ = decode::<EvaluationContract>(input, limits);
    if input.len() <= 8192
        && let Ok(text) = std::str::from_utf8(input)
    {
        let _ = coordinator_request_target(text);
    }
    let mut fields = input.splitn(3, |byte| *byte == 0);
    if let (Some(key), Some(signature), Some(message)) =
        (fields.next(), fields.next(), fields.next())
        && let (Ok(key), Ok(signature)) = (std::str::from_utf8(key), std::str::from_utf8(signature))
    {
        let _ = verify_ed25519_spki(key, message, signature);
    }
});
