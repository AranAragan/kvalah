//! An allow-listed, immutable subset. Header and manifest pins cover every
//! tensor name, BF16 shape, range and per-tensor checksum. Never mmap a path
//! supplied by a peer. The adapter verifies the bytes it actually consumes.
use super::super::{QWEN, Value, ensure, hash, io, json, reject};
use std::{io::Read, path::Path};
pub const FILE: &str = "e38bbf8f5ae41a09e66b5e39a28456b8901bb683c9188e172aecc79fc8cbe974";
pub const MANIFEST: &str = "fe415542494d1ea4ab84fc3d33de93515ab3f3e7a4919a1192139740805d13cc";
const SIZE: u64 = 391_575_856;
const KEYS: &str = "39c7fc567c2d2ecdff6c6cdd676e0a9a72b00bb47158f112a09854b04e9e6608";
pub fn fingerprint(prompt: &str) -> Option<&str> {
    prompt.strip_prefix("engine01-tail-").filter(|x| {
        x.len() == 64
            && x.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}
fn open(root: &Path, name: &str, max: u64) -> io::Result<std::fs::File> {
    let p = root.join(name);
    ensure(
        p.symlink_metadata()?.is_file() && p.canonicalize()?.parent() == Some(root),
        "unsafe tail path",
    )?;
    let f = std::fs::File::open(p)?;
    ensure(f.metadata()?.len() <= max, "oversized artifact")?;
    Ok(f)
}
fn metadata(root: &Path, name: &str, pin: &str) -> io::Result<Value> {
    let mut raw = Vec::new();
    open(root, name, 131072)?
        .take(131073)
        .read_to_end(&mut raw)?;
    ensure(
        raw.len() <= 131072 && hash(&raw) == pin,
        "invalid manifest digest",
    )?;
    Ok(serde_json::from_slice(&raw)?)
}
pub fn ranges(h: &Value, bytes: u64) -> io::Result<()> {
    let obj = h.as_object().ok_or_else(|| reject("missing tensors"))?;
    ensure(
        obj.len() == 51 && h["__metadata__"] == json!({"format":"pt","source":QWEN,"cut":"20"}),
        "unexpected subset",
    )?;
    let mut offset = 0u64;
    for (name, v) in obj {
        if name == "__metadata__" {
            continue;
        }
        let shape = v["shape"].as_array().ok_or_else(|| reject("shape"))?;
        ensure(
            v["dtype"] == "BF16" && (1..=2).contains(&shape.len()),
            "weight dtype",
        )?;
        let length = shape
            .iter()
            .try_fold(2u64, |n, k| n.checked_mul(k.as_u64()?))
            .ok_or_else(|| reject("tensor overflow"))?;
        let end = offset
            .checked_add(length)
            .ok_or_else(|| reject("offset overflow"))?;
        ensure(
            length > 0 && end <= bytes && v["data_offsets"] == json!([offset, end]),
            "non-contiguous range",
        )?;
        offset = end;
    }
    ensure(offset == bytes, "missing bytes")
}
const TRAIN: &str = "f25c90c0da9d6ec9560b855929fbf8412c9fc25c6c90f3a7eed2e1343c872d92";
const FROZEN: &str = "66cd019f9ecc5b8ccbbc5f1d14a1b772351bb495dfa7275a6aa4c0af7c9f67e9";
const TOKENIZER: &str = "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539";

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

// These pins cover the authorized target, padding, order and mask descriptors.
// The job separately pins the full document including every activation hash.
fn manifest(scope: &str, producer: &str, packets: &Value) -> io::Result<Value> {
    let descriptor = match scope {
        "all" => "3251c8af38f110e0a6ac2a0e049f5755407dc978fab335ee145eba5c08dbc652",
        "apple_pair" => "d359e1c5252d9d2a14a016d78d7ac0336cd1de4c3099c1691b9298e4c8c69dec",
        "apple" => "c24e3c04f0f2ff2784ca46c796ae6213af3bf78607e30e30ec05b5a91e927dde",
        _ => return Err(reject("unsupported boundary scope")),
    };
    ensure(hex(producer, 40), "missing producer revision")?;
    let mut rows = packets.clone();
    let obj = rows
        .as_object_mut()
        .ok_or_else(|| reject("invalid packet map"))?;
    ensure(
        obj.len() == if scope == "all" { 144 } else { 49 },
        "wrong packet count",
    )?;
    for row in obj.values_mut() {
        let h = row.as_object_mut().and_then(|r| r.remove("sha"));
        ensure(
            h.as_ref()
                .and_then(Value::as_str)
                .is_some_and(|v| hex(v, 64)),
            "activation pin",
        )?;
    }
    ensure(
        hash(&serde_json::to_vec(&rows)?) == descriptor,
        "unapproved labels, mask or order",
    )?;
    Ok(json!({"cut":20,"dataset":TRAIN,"frozen":FROZEN,"ids":KEYS,
        "mask":"causal-right-pad-position-0","packets":packets,"producer":producer,
        "rope":1_000_000,"scope":scope,"seed":39017,"source":QWEN,"subset":FILE,"tokenizer":TOKENIZER}))
}

/// Derive only the requested partition from a locally audited, sealed export.
/// The caller checks the approved report digest before parsing it.
pub fn partition(report: &Value, scope: &str, producer: &str) -> io::Result<Vec<u8>> {
    let stages = &report["result"]["runs"][0]["rounds"];
    ensure(
        report["state"] == "completed"
            && report["job"]["prompt"] == "engine01-export"
            && stages.as_array().is_some_and(|r| r.len() == 12),
        "incomplete export",
    )?;
    let mut packets = serde_json::Map::new();
    for round in stages.as_array().ok_or_else(|| reject("rounds"))? {
        for part in round["shards"].as_array().ok_or_else(|| reject("shards"))? {
            ensure(part["frozen"] == FROZEN, "frozen tensors changed")?;
            for packet in part["packets"]
                .as_array()
                .ok_or_else(|| reject("absent export"))?
            {
                let i = packet["indices"][0]
                    .as_u64()
                    .ok_or_else(|| reject("packet id"))?;
                ensure(
                    packets.insert(i.to_string(), packet.clone()).is_none(),
                    "duplicate packet",
                )?;
            }
        }
    }
    let full = Value::Object(packets);
    let approved = manifest("all", producer, &full)?;
    if scope == "all" {
        return Ok(serde_json::to_vec(&approved)?);
    }
    let mut selected = serde_json::Map::new();
    for (id, packet) in full.as_object().ok_or_else(|| reject("packet map"))? {
        let i = id.parse::<u64>().map_err(|_| reject("packet id"))?;
        if i == 0 || i % 3 == if scope == "apple_pair" { 1 } else { 2 } {
            selected.insert(id.clone(), packet.clone());
        }
    }
    Ok(serde_json::to_vec(&manifest(
        scope,
        producer,
        &Value::Object(selected),
    )?)?)
}

pub fn verify(
    root: &Path,
    pin: &str,
    apple: bool,
    mut poll: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let dir = root.canonicalize()?;
    let root = &dir;
    ensure(
        !root.join("model.safetensors").try_exists()? && !root.join("tickets.json").try_exists()?,
        "full model in partial profile",
    )?;
    let m = metadata(root, "manifest.json", MANIFEST)?;
    ensure(
        m["sha256"] == FILE && m["source"] == QWEN && m["cut"] == 20,
        "model pin",
    )?;
    ranges(&m["tensors"], 391_570_176)?;
    let mut f = open(root, "tail.safetensors", SIZE)?;
    let mut state = ring::digest::Context::new(&ring::digest::SHA256);
    let mut b = vec![0; 1 << 20];
    let mut size = 0;
    loop {
        if size % (32 << 20) == 0 {
            poll()?;
        }
        let n = f.read(&mut b)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        ensure(size <= SIZE, "changed model size")?;
        state.update(&b[..n]);
    }
    let hex: String = state
        .finish()
        .as_ref()
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect();
    ensure(size == SIZE && hex == FILE, "partial model digest")?;
    let data = metadata(root, "boundary.json", pin)?;
    let scope = data["scope"].as_str().ok_or_else(|| reject("scope"))?;
    let producer = data["producer"]
        .as_str()
        .ok_or_else(|| reject("producer"))?;
    ensure(
        data == manifest(scope, producer, &data["packets"])?,
        "boundary metadata",
    )?;
    let entries = data["packets"]
        .as_object()
        .ok_or_else(|| reject("missing boundary"))?;
    ensure(
        data["source"] == QWEN
            && data["cut"] == 20
            && data["ids"] == KEYS
            && data["subset"] == FILE
            && if apple {
                data["scope"] == "apple" || data["scope"] == "apple_pair"
            } else {
                data["scope"] == "all"
            }
            && entries.len() == if apple { 49 } else { 144 },
        "boundary contract",
    )?;
    for (name, packet) in entries {
        let i: usize = name.parse().map_err(|_| reject("packet index"))?;
        ensure(
            i < 1152
                && i.to_string() == *name
                && (i % 24) < 3
                && (!apple || i == 0 || i % 3 == if data["scope"] == "apple_pair" { 1 } else { 2 }),
            "wrong shard",
        )?;
        let n = packet["n"]
            .as_u64()
            .ok_or_else(|| reject("packet length"))?;
        ensure(
            (2..=96).contains(&n)
                && packet["indices"] == json!((0..8).map(|k| i + 3 * k).collect::<Vec<_>>()),
            "wrong positions",
        )?;
        let bytes = 8 * n * 896 * 2;
        let mut v = vec![];
        open(root, &format!("x{i}.bin"), bytes)?
            .take(bytes + 1)
            .read_to_end(&mut v)?;
        ensure(
            v.len() == bytes as usize && packet["sha"] == hash(&v),
            "activation digest",
        )?;
        if i % 12 < 3 {
            poll()?;
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Value {
        let mut h = json!({"__metadata__":{"cut":"20","format":"pt","source":QWEN}});
        for i in 0..50 {
            h[format!("x{i:02}")] = json!({"shape":[1],"dtype":"BF16","data_offsets":[i*2,i*2+2]});
        }
        h
    }
    #[test]
    fn bounded_header_rejects_overflow_gaps_and_overlap() {
        let a = sample();
        ranges(&a, 100).unwrap();
        assert!(ranges(&a, 99).is_err() && ranges(&a, 101).is_err());
        for (k, v) in [
            ("shape", json!([u64::MAX, 2])),
            ("shape", json!([0])),
            ("dtype", json!("F16")),
            ("data_offsets", json!([0, 2])),
            ("data_offsets", json!([3, 5])),
        ] {
            let mut bad = a.clone();
            bad["x01"][k] = v;
            assert!(ranges(&bad, 100).is_err());
        }
        let mut wrong = a.clone();
        wrong["__metadata__"]["cut"] = json!("19");
        assert!(ranges(&wrong, 100).is_err());
        let b = serde_json::to_vec(&a).unwrap();
        for n in (0..b.len()).step_by(7) {
            if let Ok(v) = serde_json::from_slice::<Value>(&b[..n]) {
                assert!(ranges(&v, 100).is_err());
            }
        }
    }
    #[test]
    fn untrusted_descriptor_or_export_is_never_a_delivery() {
        assert!(partition(&json!({}), "all", &"a".repeat(40)).is_err());
        let mut rows = serde_json::Map::new();
        for i in 0..49 {
            rows.insert(
                i.to_string(),
                json!({"sha":FILE,"lengths":[1,2],"masks":KEYS}),
            );
        }
        for scope in ["all", "other", "apple_pair", "apple"] {
            assert!(manifest(scope, &"a".repeat(40), &Value::Object(rows.clone())).is_err());
        }
        assert!(!hex(&"A".repeat(40), 40));
    }
    #[test]
    fn fingerprint_cannot_be_a_path() {
        assert!(fingerprint("engine01-tail-../weights").is_none());
        assert!(fingerprint(&format!("engine01-tail-{FILE}")).is_some());
        assert!(fingerprint("engine01-tail-").is_none());
    }
}
