//! Pinned llama.cpp packages shared by the Node fallback and native Desktop.
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

pub const BUILD: &str = "b12651";
const DOWNLOAD_LIMIT: u64 = 4 * 1024 * 1024 * 1024;
const RELEASE_URL: &str = "https://github.com/ggml-org/llama.cpp/releases/download";

#[derive(Clone, Copy, Serialize)]
pub struct Asset {
    filename: &'static str,
    sha256: &'static str,
}

const WINDOWS_X64_CPU: Asset = Asset {
    filename: "llama-b12651-bin-win-cpu-x64.zip",
    sha256: "b2d794fa7587aba29f654d717ff9b73e31caeabf50a7766692903008bbe0855d",
};
const WINDOWS_ARM64_CPU: Asset = Asset {
    filename: "llama-b12651-bin-win-cpu-arm64.zip",
    sha256: "756a62761e476536f007c866d46fa14125f6ca32d98cee6af14685659bd9f244",
};
const WINDOWS_X64_VULKAN: Asset = Asset {
    filename: "llama-b12651-bin-win-vulkan-x64.zip",
    sha256: "e58fa9a137d8046c69334005ad6fb3e904ddc7e56f2a61ad1b844335826ef3f4",
};
const WINDOWS_ARM64_VULKAN: Asset = Asset {
    filename: "llama-b12651-bin-win-vulkan-arm64.zip",
    sha256: "430849ca03a2a891baa90091670df45f29b90c2ec445aab2ad7d830ff423303c",
};
const WINDOWS_X64_CUDA: Asset = Asset {
    filename: "llama-b12651-bin-win-cuda-12.4-x64.zip",
    sha256: "1a6c090f76fab41260b5b7597c6fb1add1fad2efaac692ae2673a22366220a29",
};
const WINDOWS_X64_CUDART: Asset = Asset {
    filename: "cudart-llama-bin-win-cuda-12.4-x64.zip",
    sha256: "8c79a9b226de4b3cacfd1f83d24f962d0773be79f1e7b75c6af4ded7e32ae1d6",
};
const MAC_ARM64: Asset = Asset {
    filename: "llama-b12651-bin-macos-arm64.tar.gz",
    sha256: "264fd872de61679c45ad57e1e21c2a2a54e29b35734ecf3d50f24166447ab8d2",
};
const MAC_X64: Asset = Asset {
    filename: "llama-b12651-bin-macos-x64.tar.gz",
    sha256: "34c19771545479a783d3b68c446383ab703033890c052d3ff0b860a5c9f59e56",
};
const LINUX_X64_CPU: Asset = Asset {
    filename: "llama-b12651-bin-ubuntu-x64.tar.gz",
    sha256: "17b242259181d5b1b1f7719aba27929700a8b0dab39bfaef1b971a992b397b38",
};
const LINUX_ARM64_CPU: Asset = Asset {
    filename: "llama-b12651-bin-ubuntu-arm64.tar.gz",
    sha256: "b4a8d17e16a1b42f6a1395dc5cd6967ec0d98005eb3be85b7eb893b082306ed4",
};
const LINUX_X64_VULKAN: Asset = Asset {
    filename: "llama-b12651-bin-ubuntu-vulkan-x64.tar.gz",
    sha256: "0bbcf2093f15c64c8a9bf54b809c9b2c812b982992dc2fbc9b36720c1d32cf13",
};
const LINUX_ARM64_VULKAN: Asset = Asset {
    filename: "llama-b12651-bin-ubuntu-vulkan-arm64.tar.gz",
    sha256: "138f97d9d448b7a55c4b839366bba6e2ac7fba634f9160c9a4775a2051a1c7cb",
};
const LINUX_X64_CUDA: Asset = Asset {
    filename: "llama-b12651-bin-ubuntu-cuda-12.8-x64.tar.gz",
    sha256: "cb099350c6a025e67eefaa13f2b67b2dcce53e38a0da22476e070d166ef367ea",
};
const LINUX_X64_CUDART: Asset = Asset {
    filename: "cudart-llama-b12651-bin-ubuntu-cuda-12.8-x64.tar.gz",
    sha256: "485df8f0b0ab30c15807d25fd23a821aeaef62a3947722c683429491a5e0d027",
};

pub struct AssetPlan {
    pub backend: &'static str,
    packages: &'static [Asset],
}

impl AssetPlan {
    pub fn select(backend: &str) -> Option<Self> {
        if !matches!(backend, "auto" | "cpu" | "metal" | "cuda" | "vulkan") {
            return None;
        }
        let backend = if backend == "auto" {
            if cfg!(target_os = "macos") {
                "metal"
            } else {
                "vulkan"
            }
        } else {
            backend
        };
        let (backend, packages): (&str, &[Asset]) =
            match (std::env::consts::OS, std::env::consts::ARCH, backend) {
                ("macos", "aarch64", _) => ("metal", &[MAC_ARM64]),
                ("macos", "x86_64", _) => ("metal", &[MAC_X64]),
                ("windows", "x86_64", "vulkan") => ("vulkan", &[WINDOWS_X64_VULKAN]),
                ("windows", "aarch64", "vulkan") => ("vulkan", &[WINDOWS_ARM64_VULKAN]),
                ("windows", "x86_64", "cuda") => ("cuda", &[WINDOWS_X64_CUDA, WINDOWS_X64_CUDART]),
                ("windows", "x86_64", _) => ("cpu", &[WINDOWS_X64_CPU]),
                ("windows", "aarch64", _) => ("cpu", &[WINDOWS_ARM64_CPU]),
                ("linux", "x86_64", "vulkan") => ("vulkan", &[LINUX_X64_VULKAN]),
                ("linux", "aarch64", "vulkan") => ("vulkan", &[LINUX_ARM64_VULKAN]),
                ("linux", "x86_64", "cuda") => ("cuda", &[LINUX_X64_CUDA, LINUX_X64_CUDART]),
                ("linux", "x86_64", _) => ("cpu", &[LINUX_X64_CPU]),
                ("linux", "aarch64", _) => ("cpu", &[LINUX_ARM64_CPU]),
                _ => return None,
            };
        Some(Self { backend, packages })
    }

    pub fn matches_installation(&self, value: &serde_json::Value) -> bool {
        value["build"] == BUILD
            && value["backend"] == self.backend
            && serde_json::to_value(self.packages)
                .is_ok_and(|packages| packages == value["packages"])
    }

    pub fn directory(&self, root: &Path) -> PathBuf {
        root.join(format!("{BUILD}-{}", self.backend))
    }
}

struct Stage(PathBuf);
impl Drop for Stage {
    fn drop(&mut self) {
        // The directory is the uniquely created, direct child of the
        // configured install root. Published builds live in a separate path.
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("String writing");
    }
    output
}

fn staging(root: &Path) -> io::Result<Stage> {
    let mut salt = [0_u8; 16];
    getrandom::fill(&mut salt)
        .map_err(|_| io::Error::other("install staging entropy unavailable"))?;
    let path = root.join(format!(".download-{}", hex(&salt)));
    let directory = fs::DirBuilder::new();
    #[cfg(unix)]
    let directory = {
        use std::os::unix::fs::DirBuilderExt;
        let mut directory = directory;
        directory.mode(0o700);
        directory
    };
    directory.create(&path)?;
    Ok(Stage(path))
}

async fn download(client: &reqwest::Client, asset: Asset, path: &Path) -> io::Result<()> {
    let url = format!("{RELEASE_URL}/{BUILD}/{}", asset.filename);
    let mut reply = client.get(url).send().await.map_err(io::Error::other)?;
    if !reply.status().is_success() || reply.content_length().is_some_and(|n| n > DOWNLOAD_LIMIT) {
        return Err(io::Error::other("pinned llama.cpp download unavailable"));
    }
    let mut hash = Sha256::new();
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    let mut downloaded = 0_u64;
    while let Some(chunk) = reply.chunk().await.map_err(io::Error::other)? {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > DOWNLOAD_LIMIT {
            return Err(io::Error::other(
                "pinned llama.cpp package exceeds size limit",
            ));
        }
        file.write_all(&chunk).await?;
        hash.update(chunk);
    }
    file.sync_all().await?;
    if hex(&hash.finalize()) != asset.sha256 {
        return Err(io::Error::other("pinned llama.cpp checksum mismatch"));
    }
    Ok(())
}

async fn use_cached_asset(source: &Path, asset: Asset, destination: &Path) -> io::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut source = tokio::fs::File::open(source).await?;
    if source.metadata().await?.len() > DOWNLOAD_LIMIT {
        return Err(io::Error::other("cached package exceeds size limit"));
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .await?;
    let mut hash = Sha256::new();
    let mut count = 0_u64;
    let mut block = vec![0; 128 * 1024];
    loop {
        let n = source.read(&mut block).await?;
        if n == 0 {
            break;
        }
        count = count.saturating_add(n as u64);
        if count > DOWNLOAD_LIMIT {
            return Err(io::Error::other("cached package exceeds size limit"));
        }
        file.write_all(&block[..n]).await?;
        hash.update(&block[..n]);
    }
    file.sync_all().await?;
    if hex(&hash.finalize()) != asset.sha256 {
        return Err(io::Error::other("cached llama.cpp checksum mismatch"));
    }
    Ok(())
}

async fn extract(archive: &Path, directory: &Path) -> io::Result<()> {
    let tar = if cfg!(windows) {
        std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
            .join("System32/tar.exe")
    } else {
        ["/usr/bin/tar", "/bin/tar"]
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.is_file())
            .ok_or_else(|| io::Error::other("system tar is unavailable"))?
    };
    let mut command = tokio::process::Command::new(tar);
    command
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(directory)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    let status = tokio::time::timeout(Duration::from_secs(120), command.status()).await??;
    if !status.success() {
        return Err(io::Error::other("pinned llama.cpp extraction failed"));
    }
    Ok(())
}

pub async fn install(
    root: &Path,
    plan: &AssetPlan,
    cached: Option<&Path>,
    cancel: &CancellationToken,
) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    let root = root.canonicalize()?;
    let destination = plan.directory(&root);
    if destination.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "pinned runtime directory already exists",
        ));
    }
    let stage = staging(&root)?;
    let binaries = stage.0.join("binary");
    fs::create_dir(&binaries)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::custom(|redirect| {
            let allowed = redirect.url().scheme() == "https"
                && matches!(
                    redirect.url().host_str(),
                    Some(
                        "github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                    )
                );
            if allowed && redirect.previous().len() < 5 {
                redirect.follow()
            } else {
                redirect.error("unapproved llama.cpp download redirect")
            }
        }))
        .build()
        .map_err(io::Error::other)?;
    let prepare = async {
        for package in plan.packages {
            let file = stage.0.join(package.filename);
            if let Some(source) = cached.filter(|_| plan.packages.len() == 1) {
                use_cached_asset(source, *package, &file).await?;
            } else {
                download(&client, *package, &file).await?;
            }
            extract(&file, &binaries).await?;
        }
        let metadata = serde_json::to_vec_pretty(
            &serde_json::json!({"build":BUILD,"backend":plan.backend,"packages":plan.packages}),
        )?;
        tokio::fs::write(binaries.join("native-install.json"), metadata).await?;
        // Both directories are within the same install root and named builds
        // are never replaced by this publication.
        fs::rename(&binaries, &destination)?;
        Ok::<_, io::Error>(())
    };
    tokio::select! {
        biased;
        _=cancel.cancelled()=>return Err(io::Error::new(io::ErrorKind::Interrupted,"llama.cpp installation cancelled")),
        result=prepare=>result?,
    }
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cached_package_fails_before_publication_on_digest_mismatch() {
        let temp = kvalah_platform::private_tempdir().unwrap();
        let archive = temp.path().join("cached-asset.zip");
        fs::write(&archive, b"fixture with a different digest").unwrap();
        let root = temp.path().join("engine");
        let plan = AssetPlan {
            backend: "cpu",
            packages: &[WINDOWS_X64_CPU],
        };
        let cancel = CancellationToken::new();
        let error = install(&root, &plan, Some(&archive), &cancel)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "cached llama.cpp checksum mismatch");
        assert!(!plan.directory(&root).exists());
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }
}
