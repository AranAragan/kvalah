//! Isolated MT01 lab endpoint. This never accepts a path, prompt or program from the wire.
#![forbid(unsafe_code)]
mod identity;
use identity::Identity;
use kvalah_transport::duplex::Pair;
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use x509_parser::prelude::{FromDer, X509Certificate};

const LEN: usize = 1536 * 2;
const MAX_FILES: usize = 32768;
const OPS: u32 = 65536;
const MAGIC: &[u8] = b"KVM01";
type Hash = [u8; 32];
fn bad() -> io::Error {
    io::Error::other("memory lab rejected")
}
fn check(ok: bool) -> io::Result<()> {
    if ok { Ok(()) } else { Err(bad()) }
}
fn hash(data: &[u8]) -> Hash {
    Sha256::digest(data).into()
}
fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}
fn parse_id(text: &str) -> io::Result<Hash> {
    check(text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()))?;
    kvalah_transport::parse_certificate_pin(text).map_err(|_| bad())
}
fn save(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options.open(path)?;
    out.write_all(data)?;
    out.sync_all()
}
fn read_limited(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    check(path.symlink_metadata()?.is_file())?;
    let mut result = Vec::new();
    File::open(path)?.take(cap + 1).read_to_end(&mut result)?;
    check(result.len() as u64 <= cap)?;
    Ok(result)
}
fn vector(data: &[u8], id: &Hash) -> io::Result<()> {
    check(
        data.len() == LEN && hash(data) == *id && data.chunks_exact(2).all(|x| x[1] & 0x7c != 0x7c),
    )
}

struct Store {
    root: PathBuf,
    count: usize,
}
impl Store {
    fn open(root: PathBuf) -> io::Result<Self> {
        if !root.try_exists()? {
            fs::create_dir(&root)?;
        }
        check(root.symlink_metadata()?.is_dir())?;
        let mut count = 0;
        for entry in fs::read_dir(&root)? {
            let e = entry?;
            check(e.file_type()?.is_file() && e.metadata()?.len() <= LEN as u64)?;
            count += 1;
            check(count <= MAX_FILES)?;
        }
        Ok(Self { root, count })
    }
    fn get(&self, id: &Hash) -> io::Result<Option<Vec<u8>>> {
        let p = self.root.join(hex(id));
        if !p.try_exists()? {
            return Ok(None);
        }
        let b = read_limited(&p, LEN as u64)?;
        vector(&b, id)?;
        Ok(Some(b))
    }
    fn put(&mut self, id: &Hash, data: &[u8]) -> io::Result<bool> {
        vector(data, id)?;
        if self.get(id)?.is_some() {
            return Ok(false);
        }
        check(self.count < MAX_FILES)?;
        let dest = self.root.join(hex(id));
        // A crash before rename leaves just a bounded private partial file.
        let temp = dest.with_extension("part");
        if temp.try_exists()? {
            check(temp.symlink_metadata()?.is_file() && temp.metadata()?.len() <= LEN as u64)?;
            fs::remove_file(&temp)?;
            self.count = self.count.checked_sub(1).ok_or_else(bad)?;
        }
        save(&temp, data)?;
        fs::rename(temp, dest)?;
        #[cfg(unix)]
        File::open(&self.root)?.sync_all()?;
        self.count += 1;
        check(self.get(id)?.is_some())?;
        Ok(true)
    }
}

fn head(seq: u32, op: u8, context: &Hash, id: &Hash) -> Vec<u8> {
    [MAGIC, &seq.to_be_bytes(), &[op], context, id].concat()
}
fn signed(binding: &Hash, request: &[u8], status: u8) -> Vec<u8> {
    [
        b"Kvalah-MT01-ack/v1".as_slice(),
        binding,
        request,
        &[status],
    ]
    .concat()
}
fn receive<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    r.read_exact(&mut b)?;
    Ok(b)
}
fn header(data: &[u8; 74], seq: u32, context: &Hash) -> io::Result<(u8, Hash)> {
    let id = data[42..].try_into().map_err(|_| bad())?;
    let op = data[9];
    check(
        matches!(op, b'H' | b'G' | b'P' | b'X') && data.as_slice() == head(seq, op, context, &id),
    )?;
    Ok((op, id))
}
fn serve(
    mut link: Pair,
    me: Identity,
    context: Hash,
    mut store: Store,
    guard: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    guard()?;
    link.write_all(&(me.cert.len() as u16).to_be_bytes())?;
    link.write_all(&me.cert)?;
    link.flush()?;
    let mut written = 0;
    let mut served = 0;
    for seq in 0..OPS {
        let q = receive::<74>(&mut link)?;
        let (op, id) = header(&q, seq, &context)?;
        guard()?;
        let mut reply = None;
        let status = match op {
            b'H' => u8::from(store.get(&id)?.is_some()),
            b'G' => {
                reply = store.get(&id)?;
                served += usize::from(reply.is_some());
                u8::from(reply.is_some())
            }
            b'P' => {
                let data = receive::<LEN>(&mut link)?;
                guard()?;
                let new = store.put(&id, &data)?;
                written += usize::from(new);
                1 + u8::from(new)
            }
            _ => 1,
        };
        let sig = me
            .signer
            .sign(&SystemRandom::new(), &signed(&link.binding(), &q, status))
            .map_err(|_| bad())?;
        link.write_all(&[status, sig.as_ref().len() as u8])?;
        link.write_all(sig.as_ref())?;
        if let Some(b) = reply {
            link.write_all(&b)?;
        }
        link.flush()?;
        if seq % 32 == 0 || op == b'X' {
            println!(
                "{}",
                json!({"operations":seq+1,"written":written,"served":served,
                "cache_rows":store.count,"tls":link.traffic(),"end":op==b'X'})
            );
        }
        if op == b'X' {
            return Ok(());
        }
    }
    Err(bad())
}

fn client(
    mut link: Pair,
    pin: &str,
    context: Hash,
    store: Store,
    mut received: Store,
) -> io::Result<()> {
    let n = u16::from_be_bytes(receive(&mut link)?) as usize;
    check((200..=1024).contains(&n))?;
    let mut cert = vec![0; n];
    link.read_exact(&mut cert)?;
    check(hash(&cert) == parse_id(pin)?)?;
    let (rest, c) = X509Certificate::from_der(&cert).map_err(|_| bad())?;
    check(rest.is_empty())?;
    let public = c.public_key().subject_public_key.data.as_ref();
    let peer = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, public);
    println!(
        "{}",
        json!({"paired":pin,"certificate":hex(&cert),"binding":hex(&link.binding()),"tls":link.traffic()})
    );
    let mut stdin = io::stdin().lock();
    for seq in 0..OPS {
        let t = Instant::now();
        let mut line = String::new();
        stdin.by_ref().take(96).read_line(&mut line)?;
        check(line.ends_with('\n'))?;
        let (op, id) = line.trim().split_once(' ').ok_or_else(bad)?;
        check(matches!(op, "G" | "P" | "H" | "X"))?;
        let id = parse_id(id)?;
        let q = head(seq, op.as_bytes()[0], &context, &id);
        let sent = t.elapsed();
        link.write_all(&q)?;
        if op == "P" {
            link.write_all(&store.get(&id)?.ok_or_else(bad)?)?;
        }
        link.flush()?;
        let [status, sig_len] = receive(&mut link)?;
        check((sig_len as usize) <= 72 && (status <= 1 || (op == "P" && status == 2)))?;
        let mut sig = vec![0; sig_len as usize];
        link.read_exact(&mut sig)?;
        peer.verify(&signed(&link.binding(), &q, status), &sig)
            .map_err(|_| bad())?;
        let body = if status == 1 && op == "G" {
            let b = receive::<LEN>(&mut link)?;
            vector(&b, &id)?;
            if received.put(&id, &b)? {
                "stored"
            } else {
                "existing"
            }
        } else {
            "none"
        };
        println!(
            "{}",
            json!({"op":op,"seq":seq,"id":hex(&id),"status":status,"signature":hex(&sig),
            "body":body,"elapsed_us":(t.elapsed()-sent).as_micros(),"tls":link.traffic()})
        );
        if op == "X" {
            return Ok(());
        }
    }
    Err(bad())
}

/// A locally admitted storage peer serving exactly one enrolled MSI.
pub fn storage(
    endpoint: SocketAddrV4,
    peer: Ipv4Addr,
    rendezvous: bool,
    pin: &str,
    protocol: &str,
    guard: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    guard()?;
    let context = parse_id(protocol)?;
    let me = Identity::load(false)?;
    let store = Store::open("fragments".into())?;
    let pair = Pair::open(
        endpoint,
        Some(peer),
        rendezvous,
        me.cert.clone(),
        me.key.to_vec(),
        pin,
    )?;
    serve(pair, me, context, store, guard)
}

pub fn cli() -> io::Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if let [flag] = args.as_slice()
        && matches!(flag.as_str(), "init" | "pin")
    {
        let me = Identity::load(flag == "init")?;
        println!("{}", hex(&hash(&me.cert)));
        return Ok(());
    }
    let [mode, endpoint, peer, pin, root, tail @ ..] = args.as_slice() else {
        return Err(bad());
    };
    let endpoint: SocketAddrV4 = endpoint.parse().map_err(|_| bad())?;
    let context = parse_id(root)?;
    let me = Identity::load(false)?;
    let worker = match mode.as_str() {
        "serve" if cfg!(target_os = "android") => {
            Some(peer.parse::<Ipv4Addr>().map_err(|_| bad())?)
        }
        "pull" if !cfg!(target_os = "android") && peer == "-" => None,
        _ => return Err(bad()),
    };
    if cfg!(target_os = "android") {
        check(tail.is_empty())?;
        // A missing heartbeat, EOF or the finite lifetime closes a blocked TLS read too.
        std::thread::spawn(|| {
            let mut buf = [0; 1];
            let mut input = io::stdin().lock();
            loop {
                if input.read_exact(&mut buf).is_err() || buf[0] != b'+' {
                    std::process::exit(75);
                }
                BEAT.store(
                    CLOCK.get_or_init(Instant::now).elapsed().as_secs(),
                    std::sync::atomic::Ordering::Release,
                );
            }
        });
    }
    std::thread::spawn(|| {
        let t = CLOCK.get_or_init(Instant::now);
        loop {
            std::thread::sleep(Duration::from_millis(250));
            let now = t.elapsed().as_secs();
            if now >= 900
                || (cfg!(target_os = "android")
                    && now.saturating_sub(BEAT.load(std::sync::atomic::Ordering::Acquire)) >= 3)
            {
                std::process::exit(76);
            }
        }
    });
    let store = Store::open("fragments".into())?;
    let pair = Pair::open(
        endpoint,
        worker,
        false,
        me.cert.clone(),
        me.key.to_vec(),
        pin,
    )?;
    if worker.is_some() {
        serve(pair, me, context, store, &mut || Ok(()))
    } else {
        // Downloaded bytes never come from the source staging directory.
        // A delivery gets a fresh directory even when a previous run succeeded.
        let [run] = tail else {
            return Err(bad());
        };
        check(run.len() == 16 && run.bytes().all(|c| c.is_ascii_hexdigit()))?;
        let dest = PathBuf::from(format!("received-{run}"));
        fs::create_dir(&dest)?;
        client(pair, pin, context, store, Store::open(dest)?)
    }
}
static CLOCK: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
static BEAT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
mod tests;
