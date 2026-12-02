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
            if method == Method::DELETE {
                assert_eq!(route(&method, path), Route::Unknown);
            } else if let Some(suffix) = path.strip_prefix("/v2/fusion/") {
                assert_eq!(route(&method, path), expected_fusion(&method, suffix));
            }
        }
    }
});

fn expected_fusion<'a>(method: &Method, suffix: &'a str) -> Route<'a> {
    let parts: Vec<_> = suffix.split('/').collect();
    let uuid = |id: &str| {
        let parts: Vec<_> = id.split('-').collect();
        parts.iter().map(|part| part.len()).eq([8, 4, 4, 4, 12])
            && parts.iter().all(|part| lower_hex(part))
    };
    let digest = |hash: &str| hash.len() == 64 && lower_hex(hash);
    use Route::*;
    match (method.as_str(), parts.as_slice()) {
        ("GET", ["assignment"]) => FusionGrant,
        ("GET", ["parts", id, hash]) if uuid(id) && digest(hash) => FusionGrantPart(id, hash),
        ("PUT", ["results", id]) if uuid(id) => FusionGrantResult(id),
        ("POST", ["evaluation", "claim"]) => EvaluationClaim,
        ("POST", ["work", "claim"]) => TrainingClaim,
        ("POST", ["work", "calibration"]) => TrainingCalibration,
        ("GET", ["evaluation", id, "status"]) if uuid(id) => Evaluation(id, "status"),
        ("POST", ["evaluation", id, action]) if uuid(id) => match *action {
            "renew" => Evaluation(id, "renew"),
            "release" => Evaluation(id, "release"),
            "receipt" => Evaluation(id, "receipt"),
            _ => Unknown,
        },
        ("GET", ["evaluation", id, "parts", hash]) if uuid(id) && digest(hash) => {
            EvaluationPart(id, hash)
        }
        ("GET", ["work", id, "status"]) if uuid(id) => Training(id, "status"),
        ("GET", ["work", id, "parts", hash]) if uuid(id) && digest(hash) => TrainingPart(id, hash),
        ("POST", ["work", id, "upload", "begin"]) if uuid(id) => Training(id, "begin"),
        ("POST", ["work", id, "upload", "complete"]) if uuid(id) => Training(id, "complete"),
        ("POST", ["work", id, "renew"]) if uuid(id) => Training(id, "renew"),
        ("POST", ["work", id, "release"]) if uuid(id) => Training(id, "release"),
        ("PUT", ["work", id, "upload", "parts", index])
            if uuid(id) && index.bytes().all(|c| c.is_ascii_digit()) =>
        {
            index
                .parse()
                .map_or(Unknown, |index| TrainingUploadPart(id, index))
        }
        _ => Unknown,
    }
}

fn lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}
