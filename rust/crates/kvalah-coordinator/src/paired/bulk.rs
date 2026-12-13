//! Single-writer, fixed-size synthetic benchmark. Only durable prefix bytes count.
//! A reconnect re-hashes the persisted file. No remote paths or total sizes.
use super::*;
use ring::digest::{Context, SHA256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
};

const PART: usize = 1 << 20;
fn block(index: u64) -> Vec<u8> {
    let mut b = vec![0; PART];
    let mut x = index + 5581;
    for chunk in b.as_chunks_mut::<8>().0 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        chunk.copy_from_slice(&x.to_le_bytes());
    }
    b
}
fn checksum(file: &mut File) -> io::Result<String> {
    file.rewind()?;
    let mut h = Context::new(&SHA256);
    let mut buf = vec![0; PART];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(STANDARD.encode(h.finish().as_ref()))
}
pub(super) fn receive(dir: &Path, v: &Value) -> io::Result<Value> {
    let size = num(v, "mib")?;
    ensure(matches!(size, 32 | 128 | 512 | 2048), "size")?;
    let tmp = dir.join(format!("data-{size}.part"));
    let done = tmp.with_extension("verified");
    let complete = done.try_exists()?;
    let path = if complete { &done } else { &tmp };
    let mut f = OpenOptions::new()
        .read(true)
        .write(!complete)
        .create(!complete)
        .truncate(false)
        .open(path)?;
    let len = f.metadata()?.len();
    let next = len / PART as u64;
    ensure(
        next <= size && (!complete || len == size * PART as u64),
        "unexpected file size",
    )?;
    match string(v, "action")? {
        "resume" => {
            if !complete {
                f.set_len(next * PART as u64)?;
                f.sync_all()?;
            }
            Ok(json!({"next":next,"digest":checksum(&mut f)?,"committed":complete}))
        }
        "commit" => {
            ensure(
                len == size * PART as u64 && v["digest"] == checksum(&mut f)?,
                "invalid commit",
            )?;
            if !complete {
                f.sync_all()?;
                drop(f);
                fs::rename(tmp, done)?;
            }
            Ok(json!({"digest":v["digest"],"committed":true}))
        }
        "part" => {
            let i = num(v, "i")?;
            let b = decode(&v["chunk"])?;
            ensure(
                i < size && i <= next && b.len() == PART,
                "non-contiguous part",
            )?;
            if v["digest"] != hash(&b) {
                return Ok(json!({"rejected":true,"next":next}));
            }
            f.seek(SeekFrom::Start(i * PART as u64))?;
            if i == next {
                f.write_all(&b)?;
                f.sync_data()?;
            } else {
                let mut prior = vec![0; PART];
                f.read_exact(&mut prior)?;
                ensure(prior == b, "conflicting duplicate")?
            }
            Ok(json!({"next":next.max(i+1),"duplicate":i<next}))
        }
        _ => Err(reject("unsupported artifact operation")),
    }
}
fn hex_context(c: Context) -> String {
    STANDARD.encode(c.finish().as_ref())
}
pub(super) fn run(dir: &Path, peer: &mut Link) -> io::Result<Value> {
    let mut results = vec![];
    for size in [32, 128, 512, 2048] {
        let t = Instant::now();
        let (rx, tx) = peer.traffic();
        let q = json!({"op":"bulk","action":"resume","mib":size});
        let initial = peer.call(q.clone())?;
        let start = num(&initial, "next")?;
        ensure(start <= size, "invalid cursor")?;
        let mut state = Context::new(&SHA256);
        for i in 0..start {
            state.update(&block(i));
        }
        ensure(
            initial["digest"] == hex_context(state.clone()),
            "prefix digest",
        )?;
        for i in start..size {
            let b = block(i);
            state.update(&b);
            let mut req = json!({"op":"bulk","action":"part","mib":size,"i":i,"digest":hash(&b),"chunk":STANDARD.encode(&b)});
            if i == 0 {
                req["digest"] = json!("bad");
                ensure(
                    peer.call(req.clone())?["rejected"] == true,
                    "corruption accepted",
                )?;
                req["digest"] = json!(hash(&b));
            }
            let ack = peer.call(req.clone())?;
            ensure(ack["next"] == i + 1, "incorrect cursor")?;
            if i == 0 {
                ensure(
                    peer.call(req)?["duplicate"] == true,
                    "duplicate not idempotent",
                )?;
                ensure(
                    peer.call(q.clone())?["digest"] == hex_context(state.clone()),
                    "partial transfer",
                )?;
            }
        }
        let digest = hex_context(state);
        let commit = json!({"op":"bulk","action":"commit","mib":size,"digest":digest});
        let ack = peer.call(commit.clone())?;
        ensure(
            ack["committed"] == true && ack["digest"] == digest && peer.call(commit)? == ack,
            "commit replay",
        )?;
        let (r, w) = peer.traffic();
        results.push(json!({"mib":size,"resume":start,"sha256_base64":digest,"elapsed_ms":t.elapsed().as_millis(),"tls":[r-rx,w-tx]}));
        save(dir, "transfers.json", &json!(results))?;
    }
    Ok(json!({"transfers":results}))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resume_drops_only_unacknowledged_tail() {
        let dir = tempfile::tempdir().unwrap();
        let b = block(0);
        let part =
            json!({"action":"part","mib":32,"i":0,"digest":hash(&b),"chunk":STANDARD.encode(&b)});
        assert_eq!(receive(dir.path(), &part).unwrap()["duplicate"], false);
        let f = OpenOptions::new()
            .write(true)
            .open(dir.path().join("data-32.part"))
            .unwrap();
        f.set_len((PART + 17) as u64).unwrap();
        assert_eq!(
            receive(dir.path(), &json!({"action":"resume","mib":32})).unwrap()["next"],
            1
        );
        assert_eq!(f.metadata().unwrap().len(), PART as u64);
        assert_eq!(receive(dir.path(), &part).unwrap()["duplicate"], true);
        assert!(
            receive(
                dir.path(),
                &json!({"action":"commit","mib":32,"digest":hash(&b)})
            )
            .is_err()
        );
    }
}
