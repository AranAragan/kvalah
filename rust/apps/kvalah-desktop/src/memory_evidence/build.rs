//! Offline verification of the exact build images and committed Cargo.lock.
use super::{DOCUMENT_LIMIT, offline_git, read_member, require_kvalah_origin, sha256};
use kvalah_memory_lab::{campaign_evidence::Anchors, ci_evidence::sources};
use kvalah_protocol::hash::sha256_reader;
use kvalah_storage::Directory;
use serde_json::{Value, json};
use std::{ffi::OsString, fs::File, io, io::Read, io::Seek, path::Path};

const SOURCE: &str = "build-source.json";
const ANDROID_NATIVE: &str = "lib/arm64-v8a/libkvmt.so";
const NATIVE_LIMIT: u64 = 64 << 20;

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn image(directory: &Directory, name: &str, expected: &str) -> io::Result<File> {
    let mut file = directory.open_file(name).map_err(io::Error::other)?;
    if file.metadata()?.len() == 0 || sha256_reader(&mut file)?.to_string() != expected {
        return Err(invalid(format!(
            "build image differs from its anchor ({name})"
        )));
    }
    file.rewind()?;
    Ok(file)
}

fn verify_images(directory: &Directory, anchors: &Anchors) -> io::Result<()> {
    let peer = |role| {
        anchors
            .peer_binaries
            .get(role)
            .map(String::as_str)
            .ok_or_else(|| invalid(format!("independent build image pin is missing ({role})")))
    };
    for (file, expected) in [
        ("msi-desktop.exe", anchors.scope.desktop.as_str()),
        ("msi-helper.exe", anchors.scope.helper.as_str()),
        ("rog-desktop.exe", peer("rog")?),
        ("mac-desktop", peer("mac")?),
    ] {
        image(directory, file, expected)?;
    }
    if peer("s21")? != anchors.android_native {
        return Err(invalid(
            "S21 readiness binary differs from its ARM64 native image pin",
        ));
    }
    let file = image(directory, "s21.apk", &anchors.apk)?;
    let mut archive = zip::ZipArchive::new(file).map_err(io::Error::other)?;
    let mut instances = 0;
    for index in 0..archive.len() {
        if archive.by_index(index)?.name()? == ANDROID_NATIVE {
            instances += 1;
        }
    }
    if instances != 1 {
        return Err(invalid(
            "APK must contain exactly one registered ARM64 native image",
        ));
    }
    let member = archive.by_name(ANDROID_NATIVE).map_err(io::Error::other)?;
    let size = member.size();
    let mut bounded = member.take(NATIVE_LIMIT + 1);
    if !(1..=NATIVE_LIMIT).contains(&size)
        || sha256_reader(&mut bounded)?.to_string() != anchors.android_native
        || NATIVE_LIMIT + 1 - bounded.limit() != size
    {
        return Err(invalid("APK ARM64 native image differs from its anchor"));
    }
    Ok(())
}

pub(crate) fn verify(
    evidence: &Directory,
    build: Option<&[u8]>,
    anchors: &Anchors,
) -> io::Result<()> {
    let build: Value =
        serde_json::from_slice(build.ok_or_else(|| invalid("build document is missing"))?)?;
    let directory = evidence
        .child("build-primary", false)
        .map_err(io::Error::other)?;
    let raw = directory
        .read(SOURCE, DOCUMENT_LIMIT)
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("committed Cargo.lock proof is missing"))?;
    if build["primary"]["lockfile_proof_sha256"] != sha256(&raw).to_string() {
        return Err(invalid(
            "Cargo.lock source proof differs from the build document",
        ));
    }
    let proof = serde_json::from_slice(&raw)?;
    if sources::lockfile_sha256(&proof, &anchors.scope.commit, &anchors.scope.tree)?
        != anchors.cargo_lock
    {
        return Err(invalid(
            "committed Cargo.lock differs from the independent anchor",
        ));
    }
    verify_images(&directory, anchors)
}

fn publish(directory: &Directory, name: &str, raw: &[u8]) -> io::Result<()> {
    directory
        .create(name, raw)
        .or_else(|error| {
            if directory.read(name, DOCUMENT_LIMIT)?.as_deref() == Some(raw) {
                Ok(())
            } else {
                Err(error)
            }
        })
        .map_err(io::Error::other)
}

pub(crate) fn stage(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(repository), Some(evidence), Some(anchors), None) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        return Err(invalid(
            "expected checkout, evidence directory and independent build anchors",
        ));
    };
    let repository = Path::new(&repository);
    require_kvalah_origin(repository)?;
    let anchors: Anchors = serde_json::from_slice(&read_member(Path::new(&anchors), 64 * 1024)?)?;
    let evidence = Directory::open(Path::new(&evidence)).map_err(io::Error::other)?;
    let directory = evidence
        .child("build-primary", false)
        .map_err(io::Error::other)?;
    let proof =
        sources::capture_lockfile(&anchors.scope.commit, &anchors.scope.tree, |kind, name| {
            offline_git(repository, &["cat-file", kind, name])
        })?;
    if sources::lockfile_sha256(&proof, &anchors.scope.commit, &anchors.scope.tree)?
        != anchors.cargo_lock
    {
        return Err(invalid(
            "committed Cargo.lock differs from the independent anchor",
        ));
    }
    let raw = serde_json::to_vec(&proof)?;
    let document = serde_json::to_vec_pretty(&json!({
        "scope": anchors.scope,
        "cargo_lock": anchors.cargo_lock,
        "peer_binaries": anchors.peer_binaries,
        "peer_pins": anchors.partner_pins,
        "android_apk": anchors.apk,
        "android_native": anchors.android_native,
        "traffic_probe": anchors.traffic_probe,
        "isolation_probe": anchors.isolation_probe,
        "ui_work": anchors.ui_work,
        "stop_acknowledgements": anchors.stop_acknowledgements,
        "compatibility_fragment_sha256": anchors.compatibility_fragment_sha256,
        "primary": {"lockfile_proof_sha256": sha256(&raw).to_string()},
    }))?;
    let inputs = std::collections::BTreeMap::from([("build".into(), document.clone())]);
    let assessment = kvalah_memory_lab::campaign_evidence::inspect(&anchors, &inputs);
    if assessment.verified_summaries != 1 {
        return Err(invalid(
            "build scope or independent artifact pins are invalid",
        ));
    }
    verify_images(&directory, &anchors)?;
    publish(&directory, SOURCE, &raw)?;
    publish(&evidence, "build.json", &document)?;
    serde_json::to_writer(
        io::stdout().lock(),
        &json!({
            "build_sha256": sha256(&document).to_string(),
            "lockfile_proof_sha256": sha256(&raw).to_string(),
        }),
    )?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn build_images_tie_s21_to_the_anchored_apk_payload() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let pin = |file: &str| sha256(file.as_bytes()).to_string();
        for file in [
            "msi-desktop.exe",
            "msi-helper.exe",
            "rog-desktop.exe",
            "mac-desktop",
        ] {
            std::fs::write(root.path().join(file), file.as_bytes())?;
        }
        let mut apk = zip::ZipWriter::new(File::create(root.path().join("s21.apk"))?);
        apk.start_file(ANDROID_NATIVE, zip::write::SimpleFileOptions::default())?;
        apk.write_all(b"test ARM64 image")?;
        let apk = apk.finish()?;
        drop(apk);
        let native = sha256(b"test ARM64 image").to_string();
        let mut anchors: Anchors = serde_json::from_value(json!({
            "commit": "a".repeat(40), "tree": "b".repeat(40),
            "desktop": pin("msi-desktop.exe"), "helper": pin("msi-helper.exe"),
            "protocol":"test-only", "partnerPins": {}, "cargoLock": "c".repeat(64),
            "apk": kvalah_protocol::hash::sha256_file(root.path().join("s21.apk"))?.to_string(),
            "androidNative": native,
            "peerBinaries": {"rog":pin("rog-desktop.exe"), "mac":pin("mac-desktop"), "s21":native},
        }))?;
        let directory = Directory::open(root.path()).map_err(io::Error::other)?;
        verify_images(&directory, &anchors)?;
        anchors.android_native = "d".repeat(64);
        assert!(verify_images(&directory, &anchors).is_err());
        anchors.peer_binaries.insert("s21".into(), "d".repeat(64));
        assert!(verify_images(&directory, &anchors).is_err());
        Ok(())
    }
}
