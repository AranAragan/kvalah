//! Metal may compile an MLX operation on first use. Keep its module cache
//! outside both the input pack and the interpreter's shared cache.
use super::*;

fn frontend(base: &Path, suffix: &str) -> io::Result<PathBuf> {
    let nonce = suffix.strip_prefix("kvalah-ne02-").ok_or_else(invalid)?;
    check(
        hex(nonce, 32)
            && base.is_absolute()
            && base.file_name().is_some_and(|v| v == "C")
            && base.components().all(|v| {
                !matches!(
                    v,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            }),
    )?;
    Ok(base
        .join(suffix)
        .join("org.python.python")
        .join("com.apple.metalfe"))
}
fn rules(base: &Path, suffix: &str) -> io::Result<String> {
    let dir = frontend(base, suffix)?;
    let cache = json!(base.to_str().ok_or_else(invalid)?);
    // MTLCompilerService needs the child to issue a sandbox extension to
    // the pre-created compiler directory. Match that exact leaf only.
    let allowed = json!(dir.to_str().ok_or_else(invalid)?);
    Ok(format!(
        "(allow file-read* file-write* (subpath {allowed}))(allow file-issue-extension (require-all (extension-class \"com.apple.app-sandbox.read-write\")(literal {allowed})))(deny file-read-data file-write* (require-all (subpath {cache})(require-not (subpath {allowed}))))(deny file-map-executable (subpath {cache}))"
    ))
}

#[cfg(target_os = "macos")]
mod darwin {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, MetadataExt},
    };
    pub(in super::super) struct Scratch {
        base: PathBuf,
        suffix: String,
        device: u64,
        inode: u64,
        cleanup: bool,
    }

    fn mkdir(path: &Path, uid: u32) -> io::Result<fs::Metadata> {
        fs::DirBuilder::new().mode(0o700).create(path)?;
        let m = path.symlink_metadata()?;
        check(
            m.is_dir()
                && m.uid() == uid
                && m.mode() & 0o777 == 0o700
                && path.canonicalize()? == path
                && fs::read_dir(path)?.next().is_none(),
        )?;
        Ok(m)
    }
    impl Scratch {
        pub(in super::super) fn new() -> io::Result<Self> {
            // getconf supplies the unsuffixed parent. Only the sandboxed
            // interpreter receives the nonce. Never use an operator path.
            let output = Command::new("/usr/bin/getconf")
                .arg("DARWIN_USER_CACHE_DIR")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .output()?;
            check(output.status.success() && output.stdout.len() < 4096)?;
            let raw = std::str::from_utf8(&output.stdout)
                .map_err(|_| invalid())?
                .trim();
            let base = Path::new(raw).canonicalize()?;
            let uid = PathBuf::from(std::env::var_os("HOME").ok_or_else(invalid)?)
                .symlink_metadata()?
                .uid();
            let meta = base.symlink_metadata()?;
            check(
                base.starts_with("/private/var/folders")
                    && base.components().count() == 7
                    && meta.is_dir()
                    && meta.uid() == uid
                    && meta.mode() & 0o022 == 0,
            )?;
            let mut nonce = [0u8; 16];
            getrandom::fill(&mut nonce).map_err(|_| invalid())?;
            let suffix = format!("kvalah-ne02-{:032x}", u128::from_be_bytes(nonce));
            let leaf = frontend(&base, &suffix)?;
            let m = mkdir(&base.join(&suffix), uid)?;
            let scratch = Self {
                base,
                suffix,
                device: m.dev(),
                inode: m.ino(),
                cleanup: true,
            };
            mkdir(leaf.parent().ok_or_else(invalid)?, uid)?;
            mkdir(&leaf, uid)?;
            Ok(scratch)
        }
        pub(in super::super) fn configure(
            &self,
            cmd: &mut Command,
            policy: &mut String,
        ) -> io::Result<()> {
            self.verify()?;
            policy.push_str(&rules(&self.base, &self.suffix)?);
            cmd.env("DIRHELPER_USER_DIR_SUFFIX", &self.suffix);
            Ok(())
        }
        fn verify(&self) -> io::Result<PathBuf> {
            let path = self.base.join(&self.suffix);
            let m = path.symlink_metadata()?;
            check(
                m.is_dir()
                    && path.canonicalize()? == path
                    && m.dev() == self.device
                    && m.ino() == self.inode,
            )?;
            Ok(path)
        }
        pub(in super::super) fn dispatch(&mut self) {
            // A missing terminal proof leaves the private directory intact.
            self.cleanup = false;
        }
        pub(in super::super) fn retire(&mut self) -> io::Result<()> {
            let path = self.verify()?;
            self.cleanup = false;
            fs::remove_dir_all(&path)?;
            check(!path.try_exists()?)
        }
    }
    #[cfg(test)]
    #[test]
    fn metal_cache_quiescence_preserves_unresolved_or_changed_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap().join("C");
        fs::create_dir(&base).unwrap();
        let make = |name: &str| {
            let suffix = name.to_owned();
            let dir = base.join(name);
            fs::create_dir(&dir).unwrap();
            let m = dir.symlink_metadata().unwrap();
            Scratch {
                base: base.clone(),
                suffix,
                device: m.dev(),
                inode: m.ino(),
                cleanup: true,
            }
        };
        let mut unresolved = make("unresolved");
        unresolved.dispatch();
        drop(unresolved);
        assert!(base.join("unresolved").exists());

        let mut altered = make("altered");
        fs::rename(base.join("altered"), base.join("kept")).unwrap();
        fs::create_dir(base.join("altered")).unwrap();
        assert!(altered.retire().is_err());
        drop(altered);
        assert!(base.join("altered").exists() && base.join("kept").exists());

        let mut done = make("done");
        done.dispatch();
        done.retire().unwrap();
        assert!(!base.join("done").exists());
        drop(make("never-started"));
        assert!(!base.join("never-started").exists());
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if self.cleanup {
                let _ = self.retire();
            }
        }
    }
}
#[cfg(target_os = "macos")]
pub(super) use darwin::Scratch;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metal_compiler_service_can_only_receive_the_exact_frontend() {
        let base = std::env::temp_dir().join("C");
        let suffix = "kvalah-ne02-34ab12ab12ab12ab12ab12ab12ab12ab";
        let leaf = frontend(&base, suffix).unwrap();
        let policy = rules(&base, suffix).unwrap();
        let grant = format!(
            "(allow file-issue-extension (require-all (extension-class \"com.apple.app-sandbox.read-write\")(literal {})))",
            json!(leaf)
        );
        assert_eq!(policy.matches("file-issue-extension").count(), 1);
        assert!(policy.contains(&grant));
        assert!(!policy.contains("gpuarchiver"));
        assert_eq!(policy.matches("extension-class").count(), 1);
    }

    #[test]
    fn metal_cache_scope_is_one_fresh_frontend() {
        let base = std::env::temp_dir().join("C");
        let suffix = "kvalah-ne02-12ab12ab12ab12ab12ab12ab12ab12ab";
        let leaf = frontend(&base, suffix).unwrap();
        let policy = rules(&base, suffix).unwrap();
        assert_eq!(
            leaf,
            base.join(suffix)
                .join("org.python.python/com.apple.metalfe")
        );
        assert_eq!(policy.matches("(allow ").count(), 2);
        assert!(policy.starts_with(&format!(
            "(allow file-read* file-write* (subpath {}))",
            json!(leaf)
        )));
        assert!(policy.contains(&format!("(require-not (subpath {}))", json!(leaf))));
        assert!(policy.contains(&format!(
            "(deny file-map-executable (subpath {}))",
            json!(base)
        )));
        for bad in [
            "",
            "..",
            "kvalah-ne02-",
            "kvalah-ne02-../../x",
            "kvalah-ne02-12ab12ab12ab12ab12ab12ab12ab12a/",
            "kvalah-ne02-12ab12ab12ab12ab12ab12ab12ab12a\"",
        ] {
            assert!(rules(&base, bad).is_err());
        }
        assert!(rules(Path::new("C"), suffix).is_err());
        assert!(rules(&base.join("../C"), suffix).is_err());
        assert!(rules(&base.join("other"), suffix).is_err());
    }
}
