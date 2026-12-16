//! Version 2 has a separate, closed enrollment. No reinterpretation of a
//! historical Job, and no model paths, scripts or role selection on the wire.
use super::*;
mod delivery;
use serde::Serialize;

const DATASET: &str = "5808edcdbabd193d086f3c992285bbe9f71657f8cc848508c345ec7d2351e6a6";
const DESCRIPTORS: [&str; 6] = [
    "c75175d5f89863913af915e6390dc90552487beb3ab14ef1ef87f2cdb566eb86",
    "311eaafca119a1a98028b3205ba96330091e5badfe646c167d58ae48c8310200",
    "366a31924a109d498ba45433435f0d069ec9924acbf8e16a181ad331695362df",
    "e78f6ae56579c667ec1b5201524e9c5607a03ee299e2f8f04eacd84d108d63d6",
    "2712db62a8cf4d122da09fbbe87a97907d297a8850d134e3400a3130babf2255",
    "2dbe84fcb414bfc46bba72713cc74e518ce36b62ea1f751986494824456dcf4e",
];
const WIDTHS: [u8; 6] = [76, 96, 96, 72, 96, 83];
#[cfg(windows)]
const PREFIXES: [&str; 6] = [
    "engine02-prefix",
    "engine02-prefix-1",
    "engine02-next",
    "engine02-next-1",
    "engine02-third",
    "engine02-third-1",
];
fn activation_bytes(shard: usize) -> usize {
    8 * usize::from(WIDTHS[shard]) * 896 * 2
}

#[derive(Deserialize)]
#[serde(tag = "operation", deny_unknown_fields)]
enum Profile {
    #[serde(rename = "en-control/1")]
    Control {
        control: delivery::step::quarantine::Control,
    },
    #[serde(rename = "en-step/1")]
    Step { policy: delivery::step::Policy },
    #[serde(rename = "en-delivery/2")]
    Delivery {
        registration: delivery::Registration,
    },
    #[serde(rename = "en-prefix/2")]
    Prefix {
        python: PathBuf,
        model: PathBuf,
        uuid: String,
        #[serde(default)]
        shard: usize,
        #[serde(default)]
        batch: usize,
    },
}
impl Profile {
    fn scope(&self) -> io::Result<&'static str> {
        match self {
            Self::Delivery { registration } => registration.scope(),
            Self::Control { control } => control.scope(),
            Self::Step { policy } => policy.scope(),
            Self::Prefix {
                python,
                model,
                uuid,
                shard,
                batch,
            } if cfg!(windows)
                && *shard < 2
                && *batch < 3
                && python.is_absolute()
                && model.is_absolute()
                && uuid.starts_with("GPU-") =>
            {
                Ok("en-prefix/2")
            }
            _ => Err(invalid()),
        }
    }
}

pub(super) fn active(path: &Path, raw: &[u8]) -> io::Result<()> {
    let cfg: Profile = serde_json::from_slice(raw)?;
    lab::check(path, &lab::digest(raw), cfg.scope()?, false)?;
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    indices: [u8; 8],
    labels: [[u32; 2]; 8],
    lengths: [u8; 8],
    masks: String,
}
impl Batch {
    // Descriptor 5 crosses the epoch boundary. Its exact pinned order
    // contains seven distinct groups, including a repeated presentation.
    fn verify(&self, shard: usize) -> io::Result<()> {
        if lab::digest(&serde_json::to_vec(self)?) != *DESCRIPTORS.get(shard).ok_or_else(invalid)?
            || self.lengths.iter().max() != WIDTHS.get(shard)
            || self.lengths.iter().any(|&v| v < 2)
            || self
                .labels
                .iter()
                .any(|&[a, b]| !(32..=38).contains(&a) || b != 151645)
            || self
                .indices
                .iter()
                .enumerate()
                .any(|(i, k)| *k >= 65 || (shard != 5 && self.indices[..i].contains(k)))
        {
            return Err(invalid());
        }
        Ok(())
    }
}

pub(super) fn command(
    path: &Path,
    d: &Directory,
    raw: &[u8],
    mode: &OsStr,
    args: &[OsString],
) -> io::Result<()> {
    if !cfg!(feature = "lab-engine")
        || d.read("pair.json", 16384)
            .map_err(io::Error::other)?
            .is_some()
    {
        return Err(invalid());
    }
    let cfg: Profile = serde_json::from_slice(raw)?;
    let scope = cfg.scope()?;
    if mode != "--engine-stop" {
        match &cfg {
            Profile::Delivery { registration } => registration.local_identity(d)?,
            Profile::Step { policy } => policy.identity(d)?,
            Profile::Control { .. } | Profile::Prefix { .. } => {}
        }
    }
    let pin = lab::digest(raw);
    if mode == "--engine-consent" {
        return lab::enroll(path, &pin, scope, args);
    }
    let session = lab::check(path, &pin, scope, mode == "--engine-stop")?;
    if mode == "--engine-stop" && args.is_empty() {
        if d.read("revoked", 64).map_err(io::Error::other)?.is_none() {
            d.create("revoked", b"requested")
                .map_err(io::Error::other)?;
        }
        return Ok(());
    }
    if mode == "--engine-status" && args.is_empty() {
        println!(
            "{}",
            json!({"generation":session.generation,"expires":session.expires,"scope":scope})
        );
        return Ok(());
    }
    if matches!(&cfg, Profile::Control { .. } | Profile::Step { .. })
        && (mode == "--pair-compute" || mode == "--pair-guardian")
    {
        return delivery::step::quarantine::compute(path, d, raw, mode, args);
    }
    let (python, model, uuid, shard) = match cfg {
        Profile::Control { control } if args.is_empty() => {
            return control.run(path, d, pin, session, mode);
        }
        Profile::Control { .. } => return Err(invalid()),
        Profile::Step { policy } if args.is_empty() => {
            return policy.run(path, d, pin, session, mode);
        }
        Profile::Step { .. } => return Err(invalid()),
        Profile::Prefix {
            python,
            model,
            uuid,
            shard,
            batch,
        } => (python, model, uuid, shard + 2 * batch),
        Profile::Delivery { registration } => {
            let ctx = delivery::Context {
                shared: None,
                path,
                d,
                registration,
                pin,
                session,
                leg: 0,
                batch: 0,
                trace: delivery::Trace::new()?,
            };
            return match args {
                [] => ctx.run(mode),
                [other] if mode == "--engine-deliver" => ctx.tandem(other),
                _ => Err(invalid()),
            };
        }
    };
    #[cfg(windows)]
    if (mode == "--pair-compute" || mode == "--pair-guardian")
        && args.len() == 2
        && args[0] == "train"
        && args[1] == "24"
    {
        if mode == "--pair-guardian" {
            return windows::guardian(path, "train", 24);
        }
        if !windows::attached()? {
            return Err(invalid());
        }
        return run_stage(
            path,
            &python,
            &model,
            "train",
            &uuid,
            &[PREFIXES[shard].into(), "24".into(), "39017".into()],
        );
    }
    #[cfg(not(windows))]
    let _ = (python, model, uuid);
    if mode != "--engine-prefix" || !args.is_empty() {
        return Err(invalid());
    }
    let guard = d.lock_file("pair.lock").map_err(io::Error::other)?;
    guard.try_lock().map_err(io::Error::other)?;
    let recheck = || -> io::Result<()> {
        if required(d, "engine02.json")? != raw
            || lab::check(path, &pin, scope, false)?.generation != session.generation
        {
            return Err(invalid());
        }
        Ok(())
    };
    recheck()?;
    if d.read("prefix.json", 16384)
        .map_err(io::Error::other)?
        .is_some()
        || lab::digest(
            &d.read("en02.json", 1 << 20)
                .map_err(io::Error::other)?
                .ok_or_else(invalid)?,
        ) != DATASET
    {
        return Err(invalid());
    }
    recheck()?;
    let mut stage = Stage::spawn(path, "train", 24)?;
    let result = stage.read()?;
    stage.write(json!({"op":"close"}))?;
    drop(stage.input.take());
    if !stage.process.wait()?.success()
        || result["dataset"] != DATASET
        || result["backend"] != "CUDA"
    {
        return Err(invalid());
    }
    recheck()?;
    let packet: Batch = serde_json::from_value(result["en_batch"].clone())?;
    packet.verify(shard)?;
    let data = d
        .read("x02.bin", activation_bytes(shard) as u64)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    if data.len() != activation_bytes(shard)
        || lab::digest(&data) != result["activation"].as_str().ok_or_else(invalid)?
    {
        return Err(invalid());
    }
    let report = json!({"schema":"kvalah.prefix/2","dataset":DATASET,"packet":packet,"activation":result["activation"],
        "backend":result["backend"],"runtime":result["runtime"],"model":result["model"],"tokenizer":result["tokenizer"],"session":session.generation});
    recheck()?;
    d.create("prefix.json", &serde_json::to_vec(&report)?)
        .map_err(io::Error::other)?;
    println!(
        "{}",
        json!({"status":"prefix","bytes":data.len(),"sha256":result["activation"]})
    );
    Ok(())
}
