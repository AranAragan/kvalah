#![no_main]
use http::Method;
use kvalah_coordinator::{Route, route};
use kvalah_protocol::signing::coordinator_request_target;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    if let Ok(raw) = std::str::from_utf8(input)
        && let Ok(target) = coordinator_request_target(raw)
    {
        let path = target.split_once('?').map_or(&*target, |(path, _)| path);
        for method in [Method::GET, Method::PUT, Method::POST, Method::DELETE] {
            if path.starts_with("/v2/fusion/") || method == Method::DELETE {
                assert_eq!(route(&method, path), Route::Unknown);
            }
        }
    }
});
