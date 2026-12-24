//! Verify registered baseline ancestry from archived Git commit objects.

use base64::{Engine, engine::general_purpose::STANDARD};
use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY};
use serde::{Deserialize, Serialize};
use std::io;

pub const MT_BASE: (&str, &str) = (
    "6f5a309e41b1094f004c5987243c2198d3a617a8",
    "ab39c7e0dec68704944461d1f14eaee0cc2b78e9",
);
pub const NATIVE_BASE: (&str, &str) = (
    "1174b35f88b1a908d39f987961ecfc78605efa30",
    "d6e4aadeeb2da91425510833bf298791e4cdefa0",
);
pub const MAX_COMMITS: usize = 512;
pub const MAX_OBJECT_BYTES: usize = 128 * 1024;
pub const MEMBER: &str = "compatibility-ancestry.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub schema: u8,
    pub mt: Vec<String>,
    pub native_engine: Vec<String>,
}

pub struct Commit<'a> {
    pub id: String,
    pub tree: &'a str,
    pub parents: Vec<&'a str>,
}

pub fn is_oid(hex: &str) -> bool {
    hex.len() == 40
        && hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn header_oid<'a>(line: &'a [u8], prefix: &[u8]) -> io::Result<&'a str> {
    line.strip_prefix(prefix)
        .and_then(|value| std::str::from_utf8(value).ok())
        .filter(|value| is_oid(value))
        .ok_or_else(|| invalid("compatibility Git commit contains a malformed object ID"))
}
pub fn commit(raw: &[u8]) -> io::Result<Commit<'_>> {
    if raw.len() > MAX_OBJECT_BYTES {
        return Err(invalid("compatibility Git commit exceeds the object limit"));
    }
    let header_end = raw
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .ok_or_else(|| invalid("compatibility Git object is missing commit headers"))?;
    let mut header = raw[..header_end].split(|byte| *byte == b'\n');
    let tree = header_oid(header.next().unwrap_or_default(), b"tree ")?;
    let parents = header
        .take_while(|line| line.starts_with(b"parent "))
        .map(|line| header_oid(line, b"parent "))
        .collect::<io::Result<Vec<_>>>()?;
    Ok(Commit {
        id: object_id("commit", raw),
        tree,
        parents,
    })
}

pub(crate) fn object_id(kind: &str, raw: &[u8]) -> String {
    // Git's object-address format. Evidence members are pinned separately with SHA-256.
    let mut digest = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    digest.update(format!("{kind} {}\0", raw.len()).as_bytes());
    digest.update(raw);
    super::hex(digest.finish().as_ref())
}

fn chain(encoded: &[String], subject: (&str, &str), baseline: (&str, &str)) -> io::Result<()> {
    if encoded.is_empty() || encoded.len() > MAX_COMMITS {
        return Err(invalid(
            "compatibility Git ancestry has an invalid chain length",
        ));
    }
    let mut allowed = vec![subject.0.to_owned()];
    let mut seen = std::collections::BTreeSet::new();
    for (step, object) in encoded.iter().enumerate() {
        if object.len() > MAX_OBJECT_BYTES.div_ceil(3) * 4 {
            return Err(invalid(
                "compatibility Git commit exceeds the encoded object limit",
            ));
        }
        let raw = STANDARD
            .decode(object)
            .map_err(|_| invalid("compatibility Git commit is not canonical base64"))?;
        let commit = commit(&raw)?;
        if !allowed.contains(&commit.id) || !seen.insert(commit.id.clone()) {
            return Err(invalid(
                "compatibility Git ancestry has a missing, replaced or repeated parent",
            ));
        }
        if step == 0 && commit.tree != subject.1 {
            return Err(invalid(
                "compatibility Git ancestry belongs to a different tree",
            ));
        }
        if step + 1 == encoded.len() {
            return if commit.id == baseline.0 && commit.tree == baseline.1 {
                Ok(())
            } else {
                Err(invalid(
                    "compatibility Git ancestry does not reach the registered baseline",
                ))
            };
        }
        allowed = commit.parents.into_iter().map(str::to_owned).collect();
    }
    unreachable!("nonempty compatibility ancestry");
}

pub fn verify(raw: &[u8], subject: (&str, &str)) -> io::Result<()> {
    if !is_oid(subject.0) || !is_oid(subject.1) {
        return Err(invalid(
            "compatibility scope needs an exact Git revision and tree",
        ));
    }
    let snapshot: Snapshot = serde_json::from_slice(raw)?;
    if snapshot.schema != 1 {
        return Err(invalid("unsupported compatibility Git ancestry schema"));
    }
    chain(&snapshot.mt, subject, MT_BASE)
        .map_err(|error| io::Error::other(format!("MT baseline: {error}")))?;
    chain(&snapshot.native_engine, subject, NATIVE_BASE)
        .map_err(|error| io::Error::other(format!("Native Engine baseline: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(tree: &str, parents: &[&str]) -> (String, String) {
        let mut raw = format!("tree {tree}\n");
        for parent in parents {
            raw.push_str(&format!("parent {parent}\n"));
        }
        raw.push_str("author offline <offline@example.test> 0 +0000\n\nfixture\n");
        (commit(raw.as_bytes()).unwrap().id, STANDARD.encode(raw))
    }

    #[test]
    fn requires_actual_parent_links_and_correct_tree() {
        let tree = "a".repeat(40);
        let other_tree = "b".repeat(40);
        let (base, bottom) = object(&tree, &[]);
        let (other, stray) = object(&other_tree, &[]);
        let (middle, center) = object(&tree, &[&other, &base]);
        let (head, first) = object(&tree, &[&middle]);
        let subject = (head.as_str(), tree.as_str());
        let baseline = (base.as_str(), tree.as_str());
        let original = [first, center, bottom];
        assert!(chain(&original, subject, baseline).is_ok());
        assert!(chain(&original, (&head, &other_tree), baseline).is_err());
        assert!(chain(&original, subject, (&base, &other_tree)).is_err());
        assert!(chain(&original, subject, (&other, &other_tree)).is_err());
        assert!(chain(&original[1..], subject, baseline).is_err());
        let mut missing = original.to_vec();
        missing.remove(1);
        assert!(chain(&missing, subject, baseline).is_err());
        let mut replaced = original.clone();
        replaced[2] = stray;
        assert!(chain(&replaced, subject, baseline).is_err());
        let mut repeated = original.clone();
        repeated[1] = original[0].clone();
        assert!(chain(&repeated, subject, baseline).is_err());
    }
}
