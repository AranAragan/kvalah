use caseless::Caseless as _;
use kvalah_protocol::hash::sha256_reader;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::{self, BufReader, Cursor, Read, Seek, SeekFrom},
    path::Path,
};
use unicode_normalization::UnicodeNormalization as _;
use zip::ZipArchive;

#[path = "verify_macos_archive/macho.rs"]
mod macho;
#[path = "verify_macos_archive/package_policy.rs"]
mod package_policy;
#[path = "verify_macos_archive/package_smoke.rs"]
mod package_smoke;
#[path = "verify_macos_archive/package_update.rs"]
mod package_update;
#[cfg(test)]
#[path = "verify_macos_archive/tests.rs"]
mod tests;

const ROOT: &str = "kvalah.app";
const FRAMEWORKS: &str = "kvalah.app/Contents/Frameworks";
const ELECTRON: &str = "Electron Framework.framework";
const KIND: u32 = 0o170000;
const DIRECTORY: u32 = 0o040000;
const REGULAR: u32 = 0o100000;
const SYMLINK: u32 = 0o120000;
const PERMISSIONS: u32 = 0o7777;
const METADATA_LIMIT: u64 = 1 << 20;

#[derive(Clone, Copy)]
struct Entry {
    mode: u32,
    size: u64,
    #[cfg(unix)]
    crc: u32,
}

#[derive(Serialize)]
struct Executable {
    mode: String,
    #[serde(flatten)]
    binary: macho::Binary,
}

#[derive(Serialize)]
struct Report<'a> {
    zip: &'a str,
    sha256: String,
    app_version: &'a str,
    architecture: &'a str,
    members: usize,
    symlinks: usize,
    helper_bundles: usize,
    extracted_tree_verified: bool,
    mach_o: BTreeMap<String, Executable>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn require(condition: bool, message: impl Into<String>) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(invalid(message))
    }
}

fn fold(path: &str) -> String {
    path.nfc().default_case_fold().collect()
}

fn forbidden(path: &str) -> bool {
    path.contains(['\\', ':']) || path.chars().any(char::is_control)
}

fn valid_member(path: &str) -> bool {
    !forbidden(path) && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn link_in_bundle(member: &str, target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') || forbidden(target) {
        return false;
    }
    let mut depth = member.split('/').count() - 1;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." if depth > 1 => depth -= 1,
            ".." => return false,
            _ => depth += 1,
        }
    }
    depth > 0
}

fn unix_attributes(central: &mut File, offset: u64) -> io::Result<(bool, u32)> {
    central.seek(SeekFrom::Start(offset))?;
    let mut header = [0; 46];
    central.read_exact(&mut header)?;
    require(header[..4] == *b"PK\x01\x02", "invalid ZIP central header")?;
    Ok((
        header[5] == 3,
        u32::from(u16::from_le_bytes([header[40], header[41]])),
    ))
}

fn small_entry(
    archive: &mut ZipArchive<BufReader<File>>,
    entries: &BTreeMap<String, Entry>,
    name: &str,
) -> io::Result<Vec<u8>> {
    require(
        entries
            .get(name)
            .is_some_and(|entry| entry.mode & KIND == REGULAR && entry.size <= METADATA_LIMIT),
        format!("missing or invalid metadata file: {name}"),
    )?;
    let mut bytes = Vec::new();
    archive
        .by_name(name)?
        .take(METADATA_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    require(
        bytes.len() as u64 <= METADATA_LIMIT,
        "oversized bundle metadata",
    )?;
    Ok(bytes)
}

fn bundle_info(
    archive: &mut ZipArchive<BufReader<File>>,
    entries: &BTreeMap<String, Entry>,
    binaries: &BTreeMap<String, Executable>,
    version: &str,
) -> io::Result<usize> {
    let children = entries.keys().filter_map(|name| {
        let child = name.strip_prefix(FRAMEWORKS)?.strip_prefix('/')?;
        (!child.contains('/')).then_some((child, name.as_str()))
    });
    let (bundles, frameworks): (Vec<_>, Vec<_>) = children
        .filter(|(name, _)| name.ends_with(".app") || name.ends_with(".framework"))
        .partition(|(name, _)| name.ends_with(".app"));
    for helper in [
        "kvalah Helper.app",
        "kvalah Helper (GPU).app",
        "kvalah Helper (Renderer).app",
    ] {
        require(
            bundles.iter().any(|&(name, _)| name == helper),
            "missing Electron Helper bundle",
        )?;
    }
    let mut identifiers = BTreeSet::new();
    let short_version = version.split(['-', '+']).next().unwrap_or_default();
    for (name, bundle) in std::iter::once((ROOT, ROOT)).chain(bundles.iter().copied()) {
        let expected = name
            .strip_suffix(".app")
            .expect("all bundle names end in .app");
        let bytes = small_entry(archive, entries, &format!("{bundle}/Contents/Info.plist"))?;
        let plist = plist::Value::from_reader(Cursor::new(bytes)).map_err(io::Error::other)?;
        let properties = plist
            .as_dictionary()
            .ok_or_else(|| invalid("expected a bundle property dictionary"))?;
        let value = |key| {
            properties
                .get(key)
                .and_then(plist::Value::as_string)
                .unwrap_or_default()
        };
        require(
            value("CFBundleExecutable") == expected && value("CFBundlePackageType") == "APPL",
            format!("invalid CFBundleExecutable or CFBundlePackageType: {bundle}"),
        )?;
        let binary = format!("{bundle}/Contents/MacOS/{expected}");
        require(
            binaries
                .get(&binary)
                .is_some_and(|file| file.binary.kind == 2),
            format!("bundle executable missing or not Mach-O: {binary}"),
        )?;
        let identifier = value("CFBundleIdentifier");
        let valid = if bundle == ROOT {
            identifier == "kvalah.Desktop"
        } else {
            identifier.starts_with("kvalah.Desktop.helper")
        };
        require(
            valid && identifiers.insert(identifier.to_owned()),
            format!("unexpected or duplicate bundle identifier: {bundle}"),
        )?;
        if bundle == ROOT {
            for key in ["CFBundleVersion", "CFBundleShortVersionString"] {
                require(
                    value(key) == short_version,
                    format!("wrong {key}: {}", value(key)),
                )?;
            }
        }
    }
    require(
        frameworks.iter().any(|&(name, _)| name == ELECTRON),
        "Electron Framework is missing",
    )?;
    Ok(bundles.len())
}

fn framework_links(
    entries: &BTreeMap<String, Entry>,
    links: &BTreeMap<String, String>,
    binaries: &BTreeMap<String, Executable>,
) -> io::Result<()> {
    for framework in entries.keys().filter(|name| {
        name.ends_with(".framework")
            && name
                .rsplit_once('/')
                .is_some_and(|(parent, _)| parent == FRAMEWORKS)
    }) {
        let name = framework.rsplit('/').next().unwrap_or_default();
        let executable = name.strip_suffix(".framework").unwrap_or_default();
        let current = links
            .get(&format!("{framework}/Versions/Current"))
            .filter(|name| !name.contains('/') && valid_member(name))
            .ok_or_else(|| {
                invalid(format!(
                    "invalid framework Versions/Current link: {framework}"
                ))
            })?;
        let directory = format!("{framework}/Versions/{current}");
        require(
            entries.contains_key(&directory),
            format!("missing framework version: {framework}"),
        )?;
        require(
            binaries.contains_key(&format!("{directory}/{executable}")),
            format!("missing framework Mach-O: {framework}"),
        )?;
        let extra = ["Helpers", "Libraries"]
            .into_iter()
            .filter(|_| name == ELECTRON);
        for item in [executable, "Resources"].into_iter().chain(extra) {
            require(
                links.get(&format!("{framework}/{item}"))
                    == Some(&format!("Versions/Current/{item}"))
                    && entries.contains_key(&format!("{directory}/{item}")),
                format!("lost framework symlink or target: {framework}/{item}"),
            )?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn check_extracted(
    root: &Path,
    entries: &BTreeMap<String, Entry>,
    links: &BTreeMap<String, String>,
) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    require(
        fs::symlink_metadata(root)?.is_dir(),
        "extracted application is missing",
    )?;
    let root = root.canonicalize()?;
    for (name, entry) in entries {
        let target = if name == ROOT {
            root.clone()
        } else {
            let relative = name
                .strip_prefix("kvalah.app/")
                .expect("checked bundle path");
            let target = root.join(relative);
            require(
                target
                    .parent()
                    .expect("bundle member has a parent")
                    .canonicalize()?
                    .starts_with(&root),
                format!("parent leaves extracted application: {name}"),
            )?;
            target
        };
        let meta = fs::symlink_metadata(&target)?;
        require(
            meta.mode() & KIND == entry.mode & KIND,
            format!("Unix file type changed after extraction: {name}"),
        )?;
        if entry.mode & KIND == SYMLINK {
            require(
                fs::read_link(&target)?.as_os_str() == Path::new(&links[name]).as_os_str()
                    && target.canonicalize()?.starts_with(&root),
                format!("symlink target changed or leaves extracted application: {name}"),
            )?;
            continue;
        }
        require(
            meta.mode() & PERMISSIONS == entry.mode & PERMISSIONS,
            format!("Unix permissions changed after extraction: {name}"),
        )?;
        if entry.mode & KIND == REGULAR {
            let mut crc = crc32fast::Hasher::new();
            let mut bytes = 0;
            let mut file = File::open(&target)?;
            let mut buffer = [0; 64 * 1024];
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                crc.update(&buffer[..count]);
                bytes += count as u64;
            }
            require(
                bytes == entry.size && crc.finalize() == entry.crc,
                format!("file contents changed after extraction: {name}"),
            )?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_extracted(
    _root: &Path,
    _entries: &BTreeMap<String, Entry>,
    _links: &BTreeMap<String, String>,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "extracted tree verification requires Unix modes and links",
    ))
}

fn inspect<'a>(
    file: &'a Path,
    version: &'a str,
    architecture: &'a str,
    extracted: Option<&Path>,
) -> io::Result<Report<'a>> {
    let cpu = match architecture {
        "arm64" => 0x0100_000c,
        "x64" => 0x0100_0007,
        _ => return Err(invalid("invalid macOS package architecture")),
    };
    require(
        fs::symlink_metadata(file)?.is_file(),
        "expected a regular macOS ZIP",
    )?;
    let mut central = File::open(file)?;
    let mut archive = ZipArchive::new(BufReader::new(File::open(file)?))?;
    require(!archive.has_duplicate_names(), "duplicate ZIP member")?;
    let mut entries = BTreeMap::new();
    let mut paths = BTreeSet::new();
    let mut links = BTreeMap::new();
    let mut binaries = BTreeMap::new();
    for index in 0..archive.len() {
        let mut member = archive.by_index(index)?;
        let name = member.name()?.trim_end_matches('/').to_owned();
        require(
            valid_member(&name) && !member.name_raw().contains(&0),
            format!("invalid ZIP member path: {name}"),
        )?;
        let root = name.split('/').next().unwrap_or_default();
        require(
            matches!(root, ROOT | "__MACOSX") && paths.insert(fold(&name)),
            format!("unexpected or duplicate ZIP member: {name}"),
        )?;
        let (unix, mode) = unix_attributes(&mut central, member.central_header_start())?;
        if root == "__MACOSX" {
            require(
                mode & KIND != SYMLINK,
                format!("unexpected metadata symlink: {name}"),
            )?;
        } else {
            let kind = mode & KIND;
            require(
                unix && matches!(kind, REGULAR | DIRECTORY | SYMLINK),
                format!("missing Unix type or permissions: {name}"),
            )?;
            let size = member.size();
            match kind {
                SYMLINK => {
                    require(
                        (1..=4096).contains(&size),
                        format!("invalid ZIP symlink size: {name}"),
                    )?;
                    let mut target = String::new();
                    member.by_ref().take(4097).read_to_string(&mut target)?;
                    require(
                        target.len() as u64 == size && link_in_bundle(&name, &target),
                        format!("symlink leaves ZIP application: {name}"),
                    )?;
                    links.insert(name.clone(), target);
                }
                REGULAR => {
                    if let Some(binary) = macho::inspect(&mut member, size)
                        .map_err(|error| invalid(format!("{name}: {error}")))?
                    {
                        require(
                            binary.cpu_type == cpu,
                            format!("wrong Mach-O architecture: {name}"),
                        )?;
                        require(
                            binary.kind != 2 || mode & 0o100 != 0,
                            format!("missing execute permission in ZIP: {name}"),
                        )?;
                        require(
                            binary.signature.is_some(),
                            format!("Mach-O is unsigned: {name}"),
                        )?;
                        binaries.insert(
                            name.clone(),
                            Executable {
                                mode: format!("0o{:o}", mode & PERMISSIONS),
                                binary,
                            },
                        );
                    }
                }
                _ => {}
            }
            entries.insert(
                name.clone(),
                Entry {
                    mode,
                    size,
                    #[cfg(unix)]
                    crc: member.crc32(),
                },
            );
        }
        io::copy(&mut member, &mut io::sink())
            .map_err(|error| invalid(format!("{name}: {error}")))?;
    }
    require(
        entries
            .get(ROOT)
            .is_some_and(|entry| entry.mode & KIND == DIRECTORY),
        "ZIP has no top-level kvalah.app directory",
    )?;
    let folded_links: BTreeSet<_> = links.keys().map(|name| fold(name)).collect();
    for name in entries.keys() {
        let mut parent = name.as_str();
        while let Some((path, _)) = parent.rsplit_once('/') {
            require(
                !folded_links.contains(&fold(path)),
                format!("ZIP writes through a symlink: {name}"),
            )?;
            parent = path;
        }
    }
    let helper_bundles = bundle_info(&mut archive, &entries, &binaries, version)?;
    framework_links(&entries, &links, &binaries)?;
    let packaged = small_entry(
        &mut archive,
        &entries,
        "kvalah.app/Contents/Resources/app/package.json",
    )?;
    let packaged: serde_json::Value = serde_json::from_slice(&packaged)?;
    require(
        packaged["version"].as_str() == Some(version),
        "application package.json version differs",
    )?;
    if let Some(root) = extracted {
        check_extracted(root, &entries, &links)?;
    }
    let mut raw = archive.into_inner();
    raw.rewind()?;
    let digest = sha256_reader(&mut raw)?;
    let filename = file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("invalid archive file name"))?;
    Ok(Report {
        zip: filename,
        sha256: digest.to_string(),
        app_version: version,
        architecture,
        members: entries.len(),
        symlinks: links.len(),
        helper_bundles,
        extracted_tree_verified: extracted.is_some(),
        mach_o: binaries,
    })
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if package_policy::handle(&args)? {
        return Ok(());
    }
    let (file, version, architecture, extracted) = match args.as_slice() {
        [file, version, architecture] => (file, version, architecture, None),
        [file, version, architecture, option, extracted] if option == "--extracted" => {
            (file, version, architecture, Some(Path::new(extracted)))
        }
        _ => {
            return Err(invalid(
                "expected ZIP, version, architecture and optional --extracted PATH",
            ));
        }
    };
    let version = version
        .to_str()
        .ok_or_else(|| invalid("invalid requested version"))?;
    let architecture = architecture
        .to_str()
        .ok_or_else(|| invalid("invalid requested architecture"))?;
    let report = inspect(Path::new(file), version, architecture, extracted)?;
    serde_json::to_writer_pretty(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}
