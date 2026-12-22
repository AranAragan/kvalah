//! Independent, handle-relative verification of a private evidence archive.
use crate::memory_evidence::string_map;
use kvalah_protocol::hash::{sha256, sha256_reader};
use kvalah_storage::Directory;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

const ENTRY_LIMIT: usize = 4096;
const MEMBER_LIMIT: u64 = 64 << 20;
const TOTAL_LIMIT: u64 = 2 << 30;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn file_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|part| !part.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn file_location(path: &Path) -> io::Result<(Directory, &str)> {
    let parent = file_parent(path);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("invalid evidence filename"))?;
    Ok((Directory::open(parent).map_err(io::Error::other)?, name))
}

fn safe_member(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
        && !name.chars().any(char::is_control)
        && name.split('/').all(|part| {
            if part.is_empty() || part == "." || part == ".." || part.ends_with(['.', ' ']) {
                return false;
            }
            let stem = part
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !(stem.len() == 4
                    && (stem.starts_with("COM") || stem.starts_with("LPT"))
                    && stem.as_bytes()[3].is_ascii_digit())
        })
}

fn digest_reader(input: &mut impl Read, limit: u64) -> io::Result<(String, u64)> {
    let edge = limit
        .checked_add(1)
        .ok_or_else(|| invalid("archive size limit overflow"))?;
    let mut bounded = input.take(edge);
    let digest = sha256_reader(&mut bounded)?;
    let consumed = edge - bounded.limit();
    if consumed > limit {
        return Err(invalid("archive exceeds expected size"));
    }
    Ok((digest.to_string(), consumed))
}

fn parse_checksums(content: &[u8]) -> io::Result<BTreeMap<String, String>> {
    let text = std::str::from_utf8(content).map_err(io::Error::other)?;
    let mut listed = BTreeMap::new();
    for row in text.lines() {
        let (digest, name) = row
            .split_once("  ")
            .ok_or_else(|| invalid("invalid SHA256SUMS row"))?;
        if !safe_member(name)
            || !digest_valid(digest)
            || listed.insert(name.into(), digest.into()).is_some()
        {
            return Err(invalid("bad or duplicate SHA256SUMS member"));
        }
    }
    Ok(listed)
}

fn digest_valid(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn expected_members(expected: &BTreeMap<String, String>) -> io::Result<()> {
    let mut names = BTreeSet::new();
    if expected.is_empty()
        || expected.len() >= ENTRY_LIMIT
        || expected.iter().any(|(name, pin)| {
            !safe_member(name)
                || !digest_valid(pin)
                || name.eq_ignore_ascii_case("SHA256SUMS")
                || !names.insert(name.to_ascii_lowercase())
        })
    {
        return Err(invalid("invalid external archive expectations"));
    }
    for name in &names {
        if name
            .match_indices('/')
            .any(|(end, _)| names.contains(&name[..end]))
        {
            return Err(invalid("external archive path uses a file as a directory"));
        }
    }
    Ok(())
}

fn read_expectations(path: &Path) -> io::Result<BTreeMap<String, String>> {
    let (directory, name) = file_location(path)?;
    let manifest = directory
        .read(name, 4 << 20)
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("external archive manifest missing"))?;
    let mut parser = serde_json::Deserializer::from_slice(&manifest);
    let expected = string_map(&mut parser)?;
    parser.end()?;
    expected_members(&expected)?;
    Ok(expected)
}

fn verify_members<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    expected: &BTreeMap<String, String>,
) -> io::Result<()> {
    expected_members(expected)?;
    if archive.len() != expected.len() + 1 {
        return Err(invalid("archive member count differs"));
    }
    let mut seen = BTreeSet::new();
    let mut total = 0_u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(io::Error::other)?;
        let name = entry.name().map_err(io::Error::other)?.into_owned();
        if !safe_member(&name)
            || entry.is_symlink()
            || entry.is_dir()
            || !seen.insert(name.to_ascii_lowercase())
            || entry.size() > MEMBER_LIMIT
        {
            return Err(invalid("unsafe or duplicated archive member"));
        }
        total = total
            .checked_add(entry.size())
            .ok_or_else(|| invalid("archive size overflow"))?;
        if total > TOTAL_LIMIT {
            return Err(invalid("uncompressed archive exceeds its limit"));
        }
        if name == "SHA256SUMS" {
            let mut checksums = Vec::new();
            if entry.size() > 4 << 20 {
                return Err(invalid("archive checksum manifest exceeds its limit"));
            }
            entry.read_to_end(&mut checksums)?;
            if parse_checksums(&checksums)? != *expected {
                return Err(invalid(
                    "archive SHA256SUMS differs from external expectations",
                ));
            }
        } else {
            let pin = expected
                .get(&name)
                .ok_or_else(|| invalid("unexpected archive member"))?;
            let declared = entry.size();
            if digest_reader(&mut entry, declared)? != (pin.clone(), declared) {
                return Err(invalid("archive member does not match external digest"));
            }
        }
    }
    if !seen.contains("sha256sums") {
        return Err(invalid("missing archive checksum manifest"));
    }
    Ok(())
}

fn extract_and_check(
    archive: &mut ZipArchive<File>,
    expected: &BTreeMap<String, String>,
    target: &Path,
) -> io::Result<()> {
    let (parent, name) = file_location(target)?;
    parent.create_directory(name).map_err(io::Error::other)?;
    let root = parent.child(name, false).map_err(io::Error::other)?;
    for (path, digest) in expected {
        let mut pieces = path.split('/').peekable();
        let mut parent = root.try_clone().map_err(io::Error::other)?;
        while let Some(part) = pieces.next() {
            if pieces.peek().is_some() {
                parent = parent.child(part, true).map_err(io::Error::other)?;
                continue;
            }
            let mut data = Vec::new();
            archive
                .by_name(path)
                .map_err(io::Error::other)?
                .take(MEMBER_LIMIT + 1)
                .read_to_end(&mut data)?;
            if sha256(&data).to_string() != *digest {
                return Err(invalid("archive member changed during extraction"));
            }
            parent.create(part, &data).map_err(io::Error::other)?;
            let mut written = parent.open_file(part).map_err(io::Error::other)?;
            if digest_reader(&mut written, MEMBER_LIMIT)?.0 != *digest {
                return Err(invalid("extracted file differs from external digest"));
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct Verification {
    archive_sha256: String,
    files_verified: usize,
    extracted_and_checked: bool,
}

pub(crate) fn verify_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(archive), Some(expected), Some(hash)) = (args.next(), args.next(), args.next())
    else {
        return Err(invalid(
            "expected archive, external manifest, archive SHA-256 and optional fresh extraction directory",
        ));
    };
    let extract = args.next();
    if args.next().is_some() {
        return Err(invalid("unexpected archive verification argument"));
    }
    let hash = hash
        .into_string()
        .map_err(|_| invalid("invalid archive digest text"))?;
    if !digest_valid(&hash) {
        return Err(invalid("invalid external archive SHA-256"));
    }
    let expected = read_expectations(Path::new(&expected))?;
    let (directory, name) = file_location(Path::new(&archive))?;
    let mut handle = directory.open_file(name).map_err(io::Error::other)?;
    if digest_reader(&mut handle, TOTAL_LIMIT)?.0 != hash {
        return Err(invalid(
            "archive SHA-256 differs from independent expectation",
        ));
    }
    handle.seek(SeekFrom::Start(0))?;
    let mut archive = ZipArchive::new(handle).map_err(io::Error::other)?;
    verify_members(&mut archive, &expected)?;
    if let Some(path) = &extract {
        extract_and_check(&mut archive, &expected, Path::new(path))?;
    }
    let mut handle = archive.into_inner();
    handle.seek(SeekFrom::Start(0))?;
    if digest_reader(&mut handle, TOTAL_LIMIT)?.0 != hash {
        return Err(invalid("archive changed while it was checked"));
    }
    serde_json::to_writer_pretty(
        io::stdout().lock(),
        &Verification {
            archive_sha256: hash,
            files_verified: expected.len(),
            extracted_and_checked: extract.is_some(),
        },
    )?;
    println!();
    Ok(())
}

fn member_bytes(source: &Directory, path: &str) -> io::Result<Vec<u8>> {
    let mut parts = path.split('/').peekable();
    let mut directory = source.try_clone().map_err(io::Error::other)?;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return directory
                .read(part, MEMBER_LIMIT)
                .map_err(io::Error::other)?
                .ok_or_else(|| invalid("expected input file is missing"));
        }
        directory = directory.child(part, false).map_err(io::Error::other)?;
    }
    Err(invalid("expected input path is empty"))
}

fn assemble(
    source: &Directory,
    expected: &BTreeMap<String, String>,
    output: &mut File,
) -> io::Result<(String, u64)> {
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut archive = ZipWriter::new(&mut *output);
    let mut total = 0_u64;
    for (path, digest) in expected {
        let bytes = member_bytes(source, path)?;
        total = total
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| invalid("archive size overflow"))?;
        if total > TOTAL_LIMIT || sha256(&bytes).to_string() != *digest {
            return Err(invalid("archive source differs from external expectations"));
        }
        archive
            .start_file(path, options)
            .map_err(io::Error::other)?;
        archive.write_all(&bytes)?;
    }
    archive
        .start_file("SHA256SUMS", options)
        .map_err(io::Error::other)?;
    for (path, digest) in expected {
        writeln!(archive, "{digest}  {path}")?;
    }
    archive.finish().map_err(io::Error::other)?;
    output.sync_all()?;
    output.seek(SeekFrom::Start(0))?;
    verify_members(
        &mut ZipArchive::new(&mut *output).map_err(io::Error::other)?,
        expected,
    )?;
    output.seek(SeekFrom::Start(0))?;
    digest_reader(output, TOTAL_LIMIT)
}

pub(crate) fn create_cli(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let (Some(source), Some(expected), Some(output)) = (args.next(), args.next(), args.next())
    else {
        return Err(invalid(
            "expected source directory, external manifest and new archive path",
        ));
    };
    if args.next().is_some() {
        return Err(invalid("unexpected archive creation argument"));
    }
    let expected = read_expectations(Path::new(&expected))?;
    let source = Directory::open(Path::new(&source)).map_err(io::Error::other)?;
    let output = Path::new(&output);
    let (directory, name) = file_location(output)?;
    let mut temporary = tempfile::tempfile_in(file_parent(output))?;
    let (digest, size) = assemble(&source, &expected, &mut temporary)?;
    temporary.seek(SeekFrom::Start(0))?;
    directory
        .create_verified(
            name,
            temporary,
            digest.parse().map_err(io::Error::other)?,
            size,
        )
        .map_err(io::Error::other)?;
    serde_json::to_writer_pretty(
        io::stdout().lock(),
        &serde_json::json!({"archive_sha256": digest, "files_written": expected.len(), "bytes": size}),
    )?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn archive(names: &[(&str, &[u8])]) -> ZipArchive<Cursor<Vec<u8>>> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in names {
            writer
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(content).unwrap();
        }
        ZipArchive::new(writer.finish().unwrap()).unwrap()
    }

    #[test]
    fn external_manifest_detects_missing_replaced_and_unexpected_entries() {
        let data = b"receipt";
        let pin = sha256(data).to_string();
        let expected = BTreeMap::from([("wire.json".into(), pin.clone())]);
        let sums = format!("{pin}  wire.json\n");
        let checksum = ("SHA256SUMS", sums.as_bytes());
        let good = [("wire.json", data.as_slice()), checksum];
        verify_members(&mut archive(&good), &expected).unwrap();
        for members in [
            vec![("wire.json", b"changed".as_slice()), checksum],
            vec![checksum],
            vec![("outside.json", data.as_slice()), checksum],
            vec![("../wire.json", data.as_slice()), checksum],
        ] {
            assert!(verify_members(&mut archive(&members), &expected).is_err());
        }
    }
}
