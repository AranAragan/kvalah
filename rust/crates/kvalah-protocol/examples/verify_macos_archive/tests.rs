use super::*;
use std::io::Write as _;
use zip::{ZipWriter, write::SimpleFileOptions};

const VERSION: &str = "0.10.0-fusion.1.dev.8";
const MAIN: &str = "kvalah.app/Contents/MacOS/kvalah";

type Fixture = BTreeMap<String, (u32, Vec<u8>)>;

fn add(entries: &mut Fixture, name: &str, mode: u32, bytes: impl Into<Vec<u8>>) {
    let mut parent = name;
    while let Some((path, _)) = parent.rsplit_once('/') {
        entries
            .entry(path.to_owned())
            .or_insert((DIRECTORY | 0o755, Vec::new()));
        parent = path;
    }
    entries.insert(name.to_owned(), (mode, bytes.into()));
}

fn tiny_header(cpu: u32, kind: u32) -> Vec<u8> {
    // This fixture checks metadata parsing and is never executed or trusted as signed code.
    let mut result = Vec::new();
    for number in [0xfeed_facf, cpu, 0, kind, 1, 16, 0, 0, 0x1d, 16, 48, 68] {
        result.extend(number.to_le_bytes());
    }
    for number in [
        0xfade_0cc0u32,
        68,
        1,
        0,
        20,
        0xfade_0c02,
        48,
        0x20001,
        2,
        0,
        44,
        0,
        0,
        0,
        0,
        0,
    ] {
        result.extend(number.to_be_bytes());
    }
    result.extend(b"app\0");
    result
}

fn plist_bytes(executable: &str, id: &str, binary: bool) -> io::Result<Vec<u8>> {
    let dictionary = [
        ("CFBundleExecutable", executable),
        ("CFBundlePackageType", "APPL"),
        ("CFBundleIdentifier", id),
        ("CFBundleVersion", "0.10.0"),
        ("CFBundleShortVersionString", "0.10.0"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), plist::Value::String(value.to_owned())))
    .collect();
    let plist = plist::Value::Dictionary(dictionary);
    let mut bytes = Vec::new();
    if binary {
        plist.to_writer_binary(&mut bytes)
    } else {
        plist.to_writer_xml(&mut bytes)
    }
    .map_err(io::Error::other)?;
    Ok(bytes)
}

fn fixture() -> io::Result<Fixture> {
    let mut entries = Fixture::new();
    for (name, suffix) in [
        ("kvalah", ""),
        ("kvalah Helper", ".helper"),
        ("kvalah Helper (GPU)", ".helper.GPU"),
        ("kvalah Helper (Renderer)", ".helper.Renderer"),
    ] {
        let bundle = if suffix.is_empty() {
            ROOT.to_owned()
        } else {
            format!("{FRAMEWORKS}/{name}.app")
        };
        add(
            &mut entries,
            &format!("{bundle}/Contents/Info.plist"),
            REGULAR | 0o644,
            plist_bytes(name, &format!("kvalah.Desktop{suffix}"), !suffix.is_empty())?,
        );
        add(
            &mut entries,
            &format!("{bundle}/Contents/MacOS/{name}"),
            REGULAR | 0o755,
            tiny_header(0x0100_000c, 2),
        );
    }
    add(
        &mut entries,
        "kvalah.app/Contents/Resources/app/package.json",
        REGULAR | 0o644,
        serde_json::to_vec(&serde_json::json!({"version":VERSION}))?,
    );
    let framework = format!("{FRAMEWORKS}/{ELECTRON}");
    add(
        &mut entries,
        &format!("{framework}/Versions/A/Electron Framework"),
        REGULAR | 0o755,
        tiny_header(0x0100_000c, 6),
    );
    add(
        &mut entries,
        &format!("{framework}/Versions/Current"),
        SYMLINK | 0o755,
        b"A",
    );
    for name in ["Electron Framework", "Resources", "Libraries", "Helpers"] {
        if name != "Electron Framework" {
            add(
                &mut entries,
                &format!("{framework}/Versions/A/{name}"),
                DIRECTORY | 0o755,
                [],
            );
        }
        add(
            &mut entries,
            &format!("{framework}/{name}"),
            SYMLINK | 0o755,
            format!("Versions/Current/{name}"),
        );
    }
    Ok(entries)
}

fn write_archive(file: &Path, entries: &Fixture) -> io::Result<()> {
    write_archive_with_system(file, entries, zip::System::Unix)
}

fn write_archive_with_system(
    file: &Path,
    entries: &Fixture,
    system: zip::System,
) -> io::Result<()> {
    let mut archive = ZipWriter::new(File::create(file)?);
    for (name, (mode, bytes)) in entries {
        let options = SimpleFileOptions::default()
            .system(system)
            .unix_permissions(mode & PERMISSIONS);
        match mode & KIND {
            DIRECTORY => archive.add_directory(format!("{name}/"), options)?,
            SYMLINK => archive.add_symlink(name, String::from_utf8_lossy(bytes), options)?,
            _ => {
                archive.start_file(name, options)?;
                archive.write_all(bytes)?;
            }
        }
    }
    archive.finish()?;
    Ok(())
}

fn error(path: &Path, expected: &str) {
    let rejection = inspect(path, VERSION, "arm64", None)
        .err()
        .expect("archive must be rejected");
    assert!(rejection.to_string().contains(expected), "{rejection}");
}

#[test]
fn verifies_bundle_identity_modes_links_and_both_plist_encodings() -> io::Result<()> {
    let scope = tempfile::tempdir()?;
    let path = scope.path().join("app.zip");
    let mut entries = fixture()?;
    write_archive(&path, &entries)?;
    let actual = serde_json::to_value(inspect(&path, VERSION, "arm64", None)?)?;
    assert_eq!(actual["helper_bundles"], 3);
    assert_eq!(actual["symlinks"], 5);
    assert_eq!(actual["mach_o"][MAIN]["mode"], "0o755");
    assert_eq!(actual["mach_o"][MAIN]["signature"]["ad_hoc"], true);

    add(
        &mut entries,
        MAIN,
        REGULAR | 0o644,
        tiny_header(0x0100_000c, 2),
    );
    write_archive(&path, &entries)?;
    error(&path, "missing execute permission");
    add(
        &mut entries,
        MAIN,
        REGULAR | 0o755,
        tiny_header(0x0100_0007, 2),
    );
    write_archive(&path, &entries)?;
    error(&path, "wrong Mach-O architecture");
    add(
        &mut entries,
        MAIN,
        REGULAR | 0o755,
        tiny_header(0x0100_000c, 2),
    );

    add(
        &mut entries,
        "kvalah.app/Contents/Info.plist",
        REGULAR | 0o644,
        plist_bytes("Other", "kvalah.Desktop", false)?,
    );
    write_archive(&path, &entries)?;
    error(&path, "invalid CFBundleExecutable");
    Ok(())
}

#[test]
fn rejects_missing_links_helpers_and_case_collisions() -> io::Result<()> {
    let scope = tempfile::tempdir()?;
    let path = scope.path().join("app.zip");
    let mut entries = fixture()?;
    write_archive_with_system(&path, &entries, zip::System::Dos)?;
    error(&path, "missing Unix type or permissions");
    let current = format!("{FRAMEWORKS}/{ELECTRON}/Versions/Current");
    add(&mut entries, &current, REGULAR | 0o644, b"A");
    write_archive(&path, &entries)?;
    error(&path, "invalid framework Versions/Current");
    add(&mut entries, &current, SYMLINK | 0o755, b"A");
    for name in ["kvalah.app/Contents/Straße", "kvalah.app/Contents/STRASSE"] {
        add(&mut entries, name, REGULAR | 0o644, b"fixture");
    }
    write_archive(&path, &entries)?;
    error(&path, "duplicate ZIP member");
    entries.remove("kvalah.app/Contents/STRASSE");
    let removed = format!("{FRAMEWORKS}/kvalah Helper (Renderer).app");
    entries.retain(|name, _| !name.starts_with(&removed));
    write_archive(&path, &entries)?;
    error(&path, "missing Electron Helper bundle");
    Ok(())
}

#[cfg(unix)]
#[test]
fn verifies_extracted_permissions_content_and_link_type() -> io::Result<()> {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let scope = tempfile::tempdir()?;
    let path = scope.path().join("app.zip");
    let entries = fixture()?;
    write_archive(&path, &entries)?;
    for (name, (mode, bytes)) in &entries {
        let target = scope.path().join(name);
        match mode & KIND {
            DIRECTORY => fs::create_dir(&target)?,
            SYMLINK => {
                symlink(
                    std::str::from_utf8(bytes).map_err(io::Error::other)?,
                    target,
                )?;
                continue;
            }
            _ => fs::write(&target, bytes)?,
        }
        fs::set_permissions(&target, fs::Permissions::from_mode(mode & PERMISSIONS))?;
    }
    let root = scope.path().join(ROOT);
    assert!(inspect(&path, VERSION, "arm64", Some(&root))?.extracted_tree_verified);
    let executable = scope.path().join(MAIN);
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o644))?;
    assert!(inspect(&path, VERSION, "arm64", Some(&root)).is_err());
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
    let mut altered = entries[MAIN].1.clone();
    altered[12] ^= 1;
    fs::write(&executable, altered)?;
    assert!(inspect(&path, VERSION, "arm64", Some(&root)).is_err());
    fs::write(&executable, &entries[MAIN].1)?;
    let link = scope
        .path()
        .join(format!("{FRAMEWORKS}/{ELECTRON}/Versions/Current"));
    fs::remove_file(&link)?;
    fs::write(link, b"A")?;
    assert!(inspect(&path, VERSION, "arm64", Some(&root)).is_err());
    Ok(())
}
