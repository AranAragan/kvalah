#[path = "../../apps/kvalah-memory-lab/src/ci_topology.rs"]
mod ci_topology;

use std::{env, io, path::Path};

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [policy, root] = args.as_slice() else {
        return Err(io::Error::other(
            "expected a topology version and the checkout directory",
        ));
    };
    let policy = match policy.to_str() {
        Some("legacy") => ci_topology::QueuePolicy::Legacy,
        Some("queued") => ci_topology::QueuePolicy::TwoQueues,
        Some("queued-rust-parity") => ci_topology::QueuePolicy::QueuedRustParity,
        Some("queued-rust-offload") => ci_topology::QueuePolicy::QueuedRustOffload,
        Some("queued-rust-package") => ci_topology::QueuePolicy::QueuedRustPackage,
        Some("queued-rust-fusion") => ci_topology::QueuePolicy::QueuedRustFusion,
        Some("queued-rust-mac-archive") => ci_topology::QueuePolicy::QueuedRustMacArchive,
        Some("queued-rust-offload-accounting") => {
            ci_topology::QueuePolicy::QueuedRustOffloadAccounting
        }
        Some("queued-rust-native-parity") => ci_topology::QueuePolicy::QueuedRustNativeParity,
        Some("queued-rust-offload-routing") => ci_topology::QueuePolicy::QueuedRustOffloadRouting,
        Some("queued-rust-native-runtime") => ci_topology::QueuePolicy::QueuedRustNativeRuntime,
        Some("queued-rust-native-build-evidence") => {
            ci_topology::QueuePolicy::QueuedRustNativeBuildEvidence
        }
        Some("queued-rust-fusion-shard") => ci_topology::QueuePolicy::QueuedRustFusionShard,
        Some("queued-rust-quality-fixtures") => ci_topology::QueuePolicy::QueuedRustQualityFixtures,
        _ => return Err(io::Error::other("unrecognized topology policy")),
    };
    let counts = ci_topology::verify(Path::new(root), policy)?;
    let mut items = counts.iter();
    if let Some((name, count)) = items.next() {
        print!("{{\"{name}\":{count}");
        for (name, count) in items {
            print!(",\"{name}\":{count}");
        }
        println!("}}");
    }
    Ok(())
}
