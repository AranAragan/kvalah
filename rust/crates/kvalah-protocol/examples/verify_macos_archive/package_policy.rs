use super::{invalid, require};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    io::{self, Read},
    path::Path,
};

fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    require(
        fs::symlink_metadata(path)?.is_file(),
        "macOS evidence must be a regular file",
    )?;
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    require(
        bytes.len() as u64 <= limit,
        "macOS evidence exceeds its bound",
    )?;
    Ok(bytes)
}

fn report(path: &Path) -> io::Result<Value> {
    Ok(serde_json::from_slice(&read(path, 8 << 20)?)?)
}

fn distribution(report: &Value) -> io::Result<()> {
    let executables = report["mach_o"]
        .as_object()
        .ok_or_else(|| invalid("macOS archive has no Mach-O inventory"))?;
    let team = executables
        .get("kvalah.app/Contents/MacOS/kvalah")
        .and_then(|binary| binary["signature"]["team_id"].as_str())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| invalid("Developer ID team is missing from the main executable"))?;
    for (name, executable) in executables {
        let signature = &executable["signature"];
        require(
            signature["ad_hoc"] == false
                && signature["team_id"] == team
                && signature["cms_bytes"].as_u64().is_some_and(|n| n > 0),
            format!("Developer ID signature is missing: {name}"),
        )?;
        let file_type = executable["type"]
            .as_u64()
            .ok_or_else(|| invalid(format!("Mach-O file type missing: {name}")))?;
        require(
            file_type != 2 || signature["hardened_runtime"] == true,
            format!("Hardened Runtime is disabled: {name}"),
        )?;
    }
    Ok(())
}

fn entitlements(bytes: &[u8]) -> io::Result<()> {
    let value = plist::Value::from_reader(io::Cursor::new(bytes)).map_err(io::Error::other)?;
    let fields = value
        .as_dictionary()
        .ok_or_else(|| invalid("macOS entitlements dictionary is missing"))?;
    require(
        fields.get("com.apple.security.cs.allow-jit") == Some(&plist::Value::Boolean(true))
            && fields
                .get("com.apple.security.get-task-allow")
                .is_none_or(|value| value == &plist::Value::Boolean(false)),
        "invalid production entitlements",
    )
}

// The packaging driver calls this only after the corresponding OS commands
// succeed. This is the derived JSON report and does not run those commands.
fn finalize(mut archive: Value, mode: &OsString, launch: &OsString) -> io::Result<Value> {
    require(
        mode == "--distribution" || mode == "--development",
        "invalid macOS package verification mode",
    )?;
    require(
        launch.is_empty() || launch == "--launch",
        "invalid macOS launch verification mode",
    )?;
    require(
        archive["extracted_tree_verified"] == true,
        "extracted macOS archive has not been verified",
    )?;
    let report = archive
        .as_object_mut()
        .ok_or_else(|| invalid("macOS archive report is not an object"))?;
    let published = if mode == "--distribution" {
        "PASS"
    } else {
        "NOT RUN"
    };
    for (field, status) in [
        ("signature_verification", "PASS"),
        ("image_verification", "PASS"),
        ("gatekeeper", published),
        ("stapled_notarization", published),
        (
            "launch_services",
            if launch == "--launch" {
                "PASS"
            } else {
                "NOT RUN"
            },
        ),
    ] {
        if report.insert(field.into(), json!(status)).is_some() {
            return Err(invalid("macOS package report was already finalized"));
        }
    }
    Ok(archive)
}

pub(super) fn handle(args: &[OsString]) -> io::Result<bool> {
    match args {
        [command, path] if command == "--check-distribution" => {
            distribution(&report(Path::new(path))?)?
        }
        [command, path] if command == "--check-entitlements" => {
            entitlements(&read(Path::new(path), 256 << 10)?)?
        }
        [command, path, mode, launch] if command == "--finalize" => {
            let completed = finalize(report(Path::new(path))?, mode, launch)?;
            serde_json::to_writer_pretty(io::stdout().lock(), &completed)?;
            println!();
        }
        _ => return Ok(false),
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distribution_requires_the_same_team_and_hardened_executables() {
        let mut report = json!({
            "mach_o": {
                "kvalah.app/Contents/MacOS/kvalah": {"type":2,"signature":{"ad_hoc":false,"cms_bytes":20,"team_id":"fixture","hardened_runtime":true}},
                "kvalah.app/Contents/Frameworks/helper": {"type":2,"signature":{"ad_hoc":false,"cms_bytes":12,"team_id":"fixture","hardened_runtime":true}}
            }
        });
        assert!(distribution(&report).is_ok());
        let name = "kvalah.app/Contents/Frameworks/helper";
        for (field, invalid) in [
            ("team_id", json!("other")),
            ("ad_hoc", json!(true)),
            ("cms_bytes", json!(0)),
            ("hardened_runtime", json!(false)),
        ] {
            let mut changed = report.clone();
            changed["mach_o"][name]["signature"][field] = invalid;
            assert!(distribution(&changed).is_err());
        }
        report["mach_o"][name]["type"] = Value::Null;
        assert!(distribution(&report).is_err());
    }

    #[test]
    fn entitlements_and_finalization_refuse_incomplete_observations() {
        let accepted = br#"<?xml version="1.0"?><plist version="1.0"><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>"#;
        let rejected = br#"<?xml version="1.0"?><plist version="1.0"><dict><key>com.apple.security.cs.allow-jit</key><true/><key>com.apple.security.get-task-allow</key><true/></dict></plist>"#;
        assert!(entitlements(accepted).is_ok());
        assert!(entitlements(rejected).is_err());
        let mode = OsString::from("--development");
        let launch = OsString::from("--launch");
        let result = finalize(json!({"extracted_tree_verified":true}), &mode, &launch).unwrap();
        assert_eq!(result["gatekeeper"], "NOT RUN");
        assert_eq!(result["launch_services"], "PASS");
        assert!(finalize(result, &mode, &launch).is_err());
        assert!(finalize(json!({"extracted_tree_verified":false}), &mode, &launch).is_err());
    }
}
