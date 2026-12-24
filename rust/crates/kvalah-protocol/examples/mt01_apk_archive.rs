//! Assemble and inspect the MT01 QA APK payload around the SDK signing tools.
use kvalah_protocol::hash::sha256_reader;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Seek},
    path::Path,
};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

const MANIFEST: &str = "AndroidManifest.xml";
const RESOURCES: &str = "resources.arsc";
const DEX: &str = "classes.dex";
const NATIVE: &str = "lib/arm64-v8a/libkvmt.so";
const COLD: &str = "assets/mt013-reads-0.json";
const CACHED: &str = "assets/mt013-reads-512.json";
const UI_READS: &str = "assets/mt013-ui-s21-reads.json";
const UI_READS_DIGEST: &str = "004ce85b2246224f81dd7f274a444b3572014d837ca3f7c241cf3613853a5470";
const SIGNATURES: [&str; 3] = [
    "META-INF/MT-LAB.SF",
    "META-INF/MT-LAB.EC",
    "META-INF/MANIFEST.MF",
];

#[derive(Serialize)]
struct Inventory {
    size: u64,
    sha256: String,
    entries: BTreeMap<String, String>,
}

fn require(valid: bool, reason: &'static str) -> io::Result<()> {
    valid
        .then_some(())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, reason))
}

fn regular(path: &Path) -> io::Result<File> {
    require(
        fs::symlink_metadata(path)?.is_file(),
        "APK input is not a regular file",
    )?;
    File::open(path)
}

#[derive(Clone, Copy)]
struct Assets {
    campaign: bool,
    ui: bool,
}

fn assets(root: &Path) -> io::Result<Assets> {
    let have_cold = root.join(COLD).try_exists()?;
    let have_cached = root.join(CACHED).try_exists()?;
    require(
        have_cold == have_cached,
        "both registered campaign read lists are required",
    )?;
    let ui_path = root.join(UI_READS);
    let have_ui = ui_path.try_exists()?;
    if have_ui {
        let raw = regular(&ui_path)?;
        require(
            raw.metadata()?.len() <= 8192 && sha256_reader(raw)?.to_string() == UI_READS_DIGEST,
            "APK UI read list differs from the registered S21 scope",
        )?;
    }
    Ok(Assets {
        campaign: have_cold,
        ui: have_ui,
    })
}

fn payload(assets: Assets) -> impl Iterator<Item = (&'static str, &'static str)> {
    [(DEX, "dex/classes.dex"), (NATIVE, NATIVE)]
        .into_iter()
        .chain(
            [(COLD, COLD), (CACHED, CACHED)]
                .into_iter()
                .filter(move |_| assets.campaign),
        )
        .chain(assets.ui.then_some((UI_READS, UI_READS)))
}

fn arm64_header(mut reader: impl Read) -> io::Result<[u8; 20]> {
    let mut header = [0; 20];
    reader.read_exact(&mut header)?;
    require(
        header[..7] == *b"\x7fELF\x02\x01\x01"
            && matches!(u16::from_le_bytes([header[16], header[17]]), 2 | 3)
            && u16::from_le_bytes([header[18], header[19]]) == 183,
        "QA APK native payload must be an ARM64 ELF executable",
    )?;
    Ok(header)
}

fn inventory<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    expected: BTreeSet<&str>,
) -> io::Result<BTreeMap<String, String>> {
    archive.validate_header_consistency()?;
    require(
        archive.len() == expected.len(),
        "APK file inventory differs from the QA package",
    )?;
    let entries: BTreeMap<_, _> = (0..archive.len())
        .map(|index| {
            let entry = archive.by_index(index)?;
            let name = entry.name()?.into_owned();
            require(
                expected.contains(name.as_str()) && entry.name_raw() == name.as_bytes(),
                "APK member name differs from the QA package",
            )?;
            require(entry.is_file(), "APK payload includes a link or directory")?;
            if name == RESOURCES {
                require(
                    entry.size() == 40,
                    "APK resource table differs from the QA package",
                )?;
            }
            if name == COLD || name == CACHED {
                require(
                    entry.size() <= 48 * 1024,
                    "APK campaign asset exceeds its bound",
                )?;
            }
            if name == UI_READS {
                require(entry.size() <= 8192, "APK UI read list exceeds its bound")?;
            }
            if matches!(name.as_str(), DEX | NATIVE | COLD | CACHED | UI_READS) {
                require(
                    entry.compression() == CompressionMethod::Stored,
                    "APK payload compression differs",
                )?;
            }
            let expected_length = entry.size();
            let mut reader = Counted {
                inner: entry.take(expected_length.saturating_add(1)),
                bytes_read: 0,
            };
            let digest = if name == NATIVE {
                let header = arm64_header(&mut reader)?;
                sha256_reader(header.as_slice().chain(&mut reader))?
            } else {
                sha256_reader(&mut reader)?
            };
            require(
                reader.bytes_read == expected_length,
                "APK member length differs from its header",
            )?;
            Ok((name, digest.to_string()))
        })
        .collect::<io::Result<_>>()?;
    require(
        entries.len() == expected.len(),
        "APK contains repeated members",
    )?;
    Ok(entries)
}

struct Counted<R> {
    inner: R,
    bytes_read: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let size = self.inner.read(bytes)?;
        self.bytes_read += size as u64;
        Ok(size)
    }
}

fn pack(root: &Path) -> io::Result<()> {
    let assets = assets(root)?;
    let mut base = regular(&root.join("base.apk"))?;
    let initial = inventory(
        &mut ZipArchive::new(&mut base)?,
        [MANIFEST, RESOURCES].into(),
    )?;
    base.rewind()?;
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    io::copy(&mut base, temporary.as_file_mut())?;
    let mut archive = ZipWriter::new_append(temporary.as_file_mut())?;
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, path) in payload(assets) {
        let mut input = regular(&root.join(path))?;
        if name == NATIVE {
            arm64_header(&mut input)?;
            input.rewind()?;
        }
        if name == COLD || name == CACHED {
            require(
                input.metadata()?.len() <= 48 * 1024,
                "APK campaign asset exceeds its bound",
            )?;
        }
        archive.start_file(name, stored)?;
        io::copy(&mut input, &mut archive)?;
    }
    archive.finish()?.sync_all()?;
    let names = [MANIFEST, RESOURCES]
        .into_iter()
        .chain(payload(assets).map(|(name, _)| name))
        .collect();
    let packed = inventory(&mut ZipArchive::new(temporary.as_file_mut())?, names)?;
    require(
        initial
            .iter()
            .all(|(name, digest)| packed.get(name) == Some(digest)),
        "SDK base APK entries changed",
    )?;
    temporary
        .persist_noclobber(root.join("unsigned.apk"))
        .map_err(|error| error.error)?;
    Ok(())
}

fn verify(root: &Path) -> io::Result<Inventory> {
    let assets = assets(root)?;
    let mut file = regular(&root.join("MT01.apk"))?;
    let size = file.metadata()?.len();
    let sha256 = sha256_reader(&mut file)?.to_string();
    file.rewind()?;
    let named = [MANIFEST, RESOURCES]
        .into_iter()
        .chain(SIGNATURES)
        .chain(payload(assets).map(|(name, _)| name))
        .collect();
    let entries = inventory(&mut ZipArchive::new(&mut file)?, named)?;
    for (name, path) in payload(assets) {
        require(
            entries[name] == sha256_reader(regular(&root.join(path))?)?.to_string(),
            "signed QA APK payload differs from the staged input",
        )?;
    }
    Ok(Inventory {
        size,
        sha256,
        entries,
    })
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [operation, root] = args.as_slice() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected pack or verify and the private APK build directory",
        ));
    };
    let root = Path::new(root);
    if operation == OsStr::new("pack") {
        pack(root)
    } else if operation == OsStr::new("verify") {
        serde_json::to_writer(io::stdout().lock(), &verify(root)?)?;
        println!();
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unknown QA APK operation",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvalah_protocol::hash::{sha256, sha256_file};
    use std::io::{SeekFrom, Write};

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) -> io::Result<()> {
        let mut zip = ZipWriter::new(File::create_new(path)?);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, bytes) in entries {
            zip.start_file(*name, stored)?;
            zip.write_all(bytes)?;
        }
        zip.finish()?;
        Ok(())
    }

    fn staged_inputs(root: &Path) -> io::Result<[u8; 24]> {
        let mut elf = [0; 24];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[16..18].copy_from_slice(&3_u16.to_le_bytes());
        elf[18..20].copy_from_slice(&183_u16.to_le_bytes());
        fs::create_dir(root.join("dex"))?;
        fs::create_dir_all(root.join("lib/arm64-v8a"))?;
        fs::write(root.join("dex/classes.dex"), b"dex fixture")?;
        fs::write(root.join(NATIVE), elf)?;
        Ok(elf)
    }

    #[test]
    fn packing_preserves_the_base_and_requires_both_read_lists() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let elf = staged_inputs(root)?;
        let base = root.join("base.apk");
        write_zip(&base, &[(MANIFEST, b"manifest"), (RESOURCES, &[0; 40])])?;
        let base_digest = sha256_file(&base)?;
        fs::create_dir(root.join("assets"))?;
        fs::write(root.join(COLD), b"cold")?;
        assert!(pack(root).is_err());
        assert!(!root.join("unsigned.apk").exists());
        fs::write(root.join(CACHED), b"cached")?;
        fs::write(root.join(UI_READS), b"unregistered UI reads")?;
        assert!(pack(root).is_err());
        assert!(!root.join("unsigned.apk").exists());
        fs::remove_file(root.join(UI_READS))?;
        pack(root)?;
        let unsigned = root.join("unsigned.apk");
        let unsigned_digest = sha256_file(&unsigned)?;
        let mut zip = ZipArchive::new(File::open(&unsigned)?)?;
        let digests = inventory(
            &mut zip,
            [MANIFEST, RESOURCES, DEX, NATIVE, COLD, CACHED].into(),
        )?;
        assert_eq!(digests[NATIVE], sha256(&elf).to_string());
        assert_eq!(digests[COLD], sha256(b"cold").to_string());
        drop(zip);
        assert!(pack(root).is_err());
        assert_eq!(sha256_file(&unsigned)?, unsigned_digest);
        assert_eq!(sha256_file(&base)?, base_digest);
        Ok(())
    }

    #[test]
    fn replay_detects_changed_native_bytes_crc_and_unexpected_members() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let elf = staged_inputs(root)?;
        let apk = root.join("MT01.apk");
        let entries: [(&str, &[u8]); 7] = [
            (MANIFEST, b"manifest"),
            (RESOURCES, &[0; 40]),
            (DEX, b"dex fixture"),
            (NATIVE, &elf),
            (SIGNATURES[0], b"structural fixture"),
            (SIGNATURES[1], b"structural fixture"),
            (SIGNATURES[2], b"structural fixture"),
        ];
        write_zip(&apk, &entries)?;
        assert_eq!(verify(root)?.entries.len(), entries.len());
        let mut changed = elf;
        changed[23] = 1;
        fs::write(root.join(NATIVE), changed)?;
        assert!(verify(root).is_err());
        fs::write(root.join(NATIVE), elf)?;
        let corrupt_at = ZipArchive::new(File::open(&apk)?)?
            .by_name(DEX)?
            .data_start()
            .ok_or_else(|| io::Error::other("missing test DEX offset"))?;
        let mut modified = File::options().write(true).open(&apk)?;
        modified.seek(SeekFrom::Start(corrupt_at))?;
        modified.write_all(b"x")?;
        drop(modified);
        assert!(verify(root).is_err());

        let extra = tempfile::tempdir()?;
        staged_inputs(extra.path())?;
        let expanded: Vec<_> = entries
            .into_iter()
            .chain([("unlisted.txt", b"extra".as_slice())])
            .collect();
        write_zip(&extra.path().join("MT01.apk"), &expanded)?;
        assert!(verify(extra.path()).is_err());
        Ok(())
    }
}
