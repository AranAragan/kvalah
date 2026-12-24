//! Isolated MT01 lab endpoint. This never accepts a path, prompt or program from the wire.
#![forbid(unsafe_code)]
#[cfg(target_os = "android")]
mod android_campaign;
pub mod android_control;
mod android_quota;
pub use android_quota::{QuotaAnchors, QuotaReview, verify_quota as verify_android_quota};
pub mod android_wire;
pub mod archived_quality;
pub mod attempt_evidence;
pub mod attempt_outcome;
pub mod broker_evidence;
pub mod campaign;
pub mod campaign_evidence;
pub mod campaign_pairs;
pub mod campaign_readiness;
pub mod ci_evidence;
pub mod ci_topology;
pub mod cuda_evidence;
mod fixture_replay;
pub use fixture_replay::verify as verify_fragment_fixture;
mod fragment;
pub mod git_ancestry;
pub mod host_quota;
mod identity;
pub mod isolation_chain;
pub mod native_parity;
pub mod offload_accounting;
pub mod offload_routing;
pub mod pilot_inputs;
pub mod pilot_score;
pub mod receiver_evidence;
pub mod registered_storage;
#[cfg(windows)]
mod short_broker;
pub mod stop_evidence;
pub use fragment::{
    CampaignReads, QualificationReads, ReadGrant, ReadSequence, SingleFragment,
    UiQualificationReads,
};
#[cfg(windows)]
pub use short_broker::{BROKER_FAILURE_FILE, BrokerRequest, PeerProof};
mod signed_pages;
pub use signed_pages::{CAMPAIGN_PROOF_LIMIT, SHORT_PROOF_LIMIT, verify_page_proof};
pub mod short_campaign;
pub mod short_pages;
pub mod traffic_evidence;
pub mod ui_evidence;
pub mod ui_qualification;
#[cfg(windows)]
pub use fragment::FragmentReceiver;
pub use fragment::ResponsePhase;
use identity::Identity;
use kvalah_transport::duplex::{Pair, WireQuota, poll_io};
pub use receiver_evidence::{FragmentRead, verify_fragment_read};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
};
use std::time::{Duration, Instant};
use x509_parser::prelude::{FromDer, X509Certificate};

const LEN: usize = 1536 * 2;
pub const FRAGMENT_BYTES: usize = LEN;
const MAX_FILES: usize = 32768;
const OPS: u32 = 65536;
// Room for requests, replies, TLS records and the handshake on the bounded protocol.
pub const STORAGE_WIRE_WINDOW: u64 = wire_window(OPS);

const fn wire_window(commands: u32) -> u64 {
    1024 * 1024 + commands as u64 * (2 * LEN as u64 + 512)
}

/// Allow the existing handshake and per-command overhead only for the planned
/// request window. Neither the total hard cap nor WireQuota is widened.
pub fn planned_wire_window(commands: u32) -> io::Result<u64> {
    check((1..=OPS).contains(&commands))?;
    Ok(wire_window(commands))
}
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
        data.len() == LEN
            && hash(data) == *id
            && data.as_chunks::<2>().0.iter().all(|x| x[1] & 0x7c != 0x7c),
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
#[derive(Clone, Copy)]
pub enum StorageAction {
    Setup,
    Read,
    Write,
}

struct StorageLink<'a, G> {
    pair: Pair,
    guard: &'a mut G,
    action: StorageAction,
}

impl<G: FnMut(StorageAction) -> io::Result<()>> Read for StorageLink<'_, G> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        poll_io(
            &mut || (self.guard)(self.action),
            Instant::now() + Duration::from_secs(180),
            || self.pair.read(bytes),
        )
    }
}

impl<G: FnMut(StorageAction) -> io::Result<()>> Write for StorageLink<'_, G> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        poll_io(
            &mut || (self.guard)(self.action),
            Instant::now() + Duration::from_secs(15),
            || self.pair.write(bytes),
        )
    }

    fn flush(&mut self) -> io::Result<()> {
        poll_io(
            &mut || (self.guard)(self.action),
            Instant::now() + Duration::from_secs(15),
            || self.pair.flush(),
        )
    }
}

fn serve(
    mut link: StorageLink<'_, impl FnMut(StorageAction) -> io::Result<()>>,
    me: Identity,
    context: Hash,
    mut store: Store,
    fragment: Option<&ReadGrant>,
) -> io::Result<()> {
    (link.guard)(StorageAction::Setup)?;
    link.write_all(&(me.cert.len() as u16).to_be_bytes())?;
    link.write_all(&me.cert)?;
    link.flush()?;
    let mut written = 0;
    let mut served = 0;
    for seq in 0..OPS {
        let q = receive::<74>(&mut link)?;
        let (op, id) = header(&q, seq, &context)?;
        if let Some(fragment) = fragment {
            fragment.permits(seq, op, id)?;
        }
        link.action = match op {
            b'H' | b'G' => StorageAction::Read,
            b'P' => StorageAction::Write,
            _ => StorageAction::Setup,
        };
        (link.guard)(link.action)?;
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
                (link.guard)(link.action)?;
                let new = store.put(&id, &data)?;
                written += usize::from(new);
                1 + u8::from(new)
            }
            _ => 1,
        };
        let sig = me
            .signer
            .sign(
                &SystemRandom::new(),
                &signed(&link.pair.binding(), &q, status),
            )
            .map_err(|_| bad())?;
        // Construct one bounded record rather than flushing status, signature
        // and body as separate small writes.
        let data = reply.as_deref().unwrap_or_default();
        let mut response = Vec::with_capacity(2 + sig.as_ref().len() + data.len());
        response.extend_from_slice(&[status, sig.as_ref().len() as u8]);
        response.extend_from_slice(sig.as_ref());
        response.extend_from_slice(data);
        link.write_all(&response)?;
        link.flush()?;
        link.action = StorageAction::Setup;
        if let Some(fragment) = fragment {
            check(status == 1)?;
            println!(
                "{}",
                json!({
                    "fragment_source":true, "run":fragment.run(), "sequence":seq,
                    "object":hex(&id), "bytes":data.len(), "binding":hex(&link.pair.binding()),
                    "served":served, "tls":link.pair.traffic(), "end":op==b'X',
                })
            );
        }
        if seq % 32 == 0 || op == b'X' {
            println!(
                "{}",
                json!({"operations":seq+1,"written":written,"served":served,
                "cache_rows":store.count,"tls":link.pair.traffic(),"end":op==b'X'})
            );
        }
        if op == b'X' {
            return Ok(());
        }
    }
    Err(bad())
}

// One bounded issue window. The wire format is unchanged. Every item is
// verified separately in order, including the session binding and sequence.
fn window(line: &str, seq: u32) -> io::Result<(&str, Vec<Hash>)> {
    check(line.ends_with('\n'))?;
    let (op, rest) = line.trim_end().split_once(' ').ok_or_else(bad)?;
    check(matches!(op, "H" | "P" | "G" | "X"))?;
    let ids = rest
        .split(' ')
        .map(parse_id)
        .collect::<io::Result<Vec<_>>>()?;
    check(
        (1..=16).contains(&ids.len())
            && seq + ids.len() as u32 <= OPS
            && (op != "X" || ids.len() == 1),
    )?;
    for (i, id) in ids.iter().enumerate() {
        check(!ids[..i].contains(id))?;
    }
    Ok((op, ids))
}

#[cfg(test)]
mod window_tests {
    use super::*;
    #[test]
    fn finite_ordered_commands_only() {
        let ids = (0..17).map(|i| format!("{i:064x}")).collect::<Vec<_>>();
        let command = |op: &str, n: usize| format!("{op} {}\n", ids[..n].join(" "));
        assert!(window(&command("P", 16), OPS - 16).is_ok());
        assert!(window(&command("H", 17), 0).is_err());
        assert!(window(&command("G", 2), OPS - 1).is_err());
        assert!(window(&command("X", 2), 0).is_err());
        assert!(window(&format!("P {0} {0}\n", ids[0]), 0).is_err());
        assert!(window(command("H", 1).trim_end(), 0).is_err());
    }
}
#[derive(Debug)]
struct PeerEnded(io::ErrorKind);

impl std::fmt::Display for PeerEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.0)
    }
}
impl std::error::Error for PeerEnded {}

fn peer_io(error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::TimedOut
        | io::ErrorKind::WouldBlock => io::Error::new(error.kind(), PeerEnded(error.kind())),
        _ => error,
    }
}

/// Only failures originating in an established peer read may select a replica.
pub fn observed_peer_end(error: &io::Error) -> Option<io::ErrorKind> {
    error
        .get_ref()?
        .downcast_ref::<PeerEnded>()
        .map(|failure| failure.0)
}

fn read_client_commands(
    mut input: impl BufRead,
    commands: &SyncSender<io::Result<String>>,
    stopping: &AtomicBool,
) {
    loop {
        let mut line = String::new();
        match input.by_ref().take(1050).read_line(&mut line) {
            Ok(0) => break,
            Ok(_) if line == "cancel\n" => {
                stopping.store(true, Ordering::Release);
                break;
            }
            Ok(_) if commands.send(Ok(line)).is_ok() => {}
            Err(error) => {
                let _ = commands.send(Err(error));
                break;
            }
            _ => break,
        }
    }
}

fn check_client_stop(stopping: &AtomicBool) -> io::Result<()> {
    if stopping.load(Ordering::Acquire) {
        return Err(io::Error::other("local memory client cancelled"));
    }
    Ok(())
}

fn next_client_command(commands: &Receiver<io::Result<String>>) -> io::Result<String> {
    commands
        .recv_timeout(Duration::from_secs(180))
        .map_err(|error| match error {
            RecvTimeoutError::Disconnected => io::ErrorKind::UnexpectedEof,
            RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
        })?
}

#[cfg(test)]
mod client_stop_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn local_cancel_is_never_an_authorized_replica_reason() {
        let (sender, commands) = mpsc::sync_channel(2);
        let stopping = AtomicBool::new(false);
        read_client_commands(
            Cursor::new(b"G first\ncancel\nG late\n"),
            &sender,
            &stopping,
        );
        assert_eq!(next_client_command(&commands).unwrap(), "G first\n");
        assert!(commands.try_recv().is_err());
        let error = check_client_stop(&stopping).unwrap_err();
        assert!(observed_peer_end(&peer_io(error)).is_none());
    }

    #[test]
    fn response_progress_records_actual_boundaries_without_filling_missing_bytes() {
        let mut progress_log = Vec::new();
        let mut split = Cursor::new([1, 2]).chain(Cursor::new([3, 4]));
        let actual = receive_observed::<4>(&mut split, |progress| {
            progress_log.push(progress);
            Ok(())
        })
        .unwrap();
        assert_eq!(actual, [1, 2, 3, 4]);
        assert_eq!(
            progress_log,
            [ReceiveProgress::First(2), ReceiveProgress::Complete(4)]
        );

        for (input, expected) in [
            (b"".as_slice(), vec![ReceiveProgress::Interrupted(0)]),
            (
                b"12".as_slice(),
                vec![ReceiveProgress::First(2), ReceiveProgress::Interrupted(2)],
            ),
        ] {
            progress_log.clear();
            let error = receive_observed::<4>(&mut Cursor::new(input), |progress| {
                progress_log.push(progress);
                Ok(())
            })
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
            assert_eq!(progress_log, expected);
        }
    }

    #[test]
    fn response_progress_preserves_the_original_read_failure() {
        let error = receive_observed::<2>(&mut Cursor::new(b""), |progress| {
            assert_eq!(progress, ReceiveProgress::Interrupted(0));
            Err(io::ErrorKind::BrokenPipe.into())
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn local_eof_preserves_a_queued_final_command() {
        let (sender, commands) = mpsc::sync_channel(1);
        let stopping = AtomicBool::new(false);
        read_client_commands(Cursor::new(b"X close\n"), &sender, &stopping);
        assert_eq!(next_client_command(&commands).unwrap(), "X close\n");
        assert!(check_client_stop(&stopping).is_ok());
    }
}

struct FragmentObservation<'a> {
    run: &'a str,
    generation: &'a str,
    started: Instant,
}

impl FragmentObservation<'_> {
    fn record(&self, output: &mut impl Write, phase: &str, bytes: usize) -> io::Result<()> {
        let at = u64::try_from(self.started.elapsed().as_nanos()).map_err(io::Error::other)?;
        #[cfg(windows)]
        let qpc = Some(kvalah_platform::appcontainer::monotonic_ns()?);
        #[cfg(not(windows))]
        let qpc: Option<u64> = None;
        let record = json!({
            "fragment_response_progress":phase,
            "pid":std::process::id(),"run":self.run,"generation":self.generation,
            "sequence":0,"elapsed_ns":at,"application_bytes":bytes,"qpc_ns":qpc,
        });
        writeln!(output, "{record}")
            .and_then(|_| output.flush())
            .map_err(io::Error::other)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReceiveProgress {
    First(usize),
    Complete(usize),
    Interrupted(usize),
}

fn receive_observed<const N: usize>(
    reader: &mut impl Read,
    mut observe: impl FnMut(ReceiveProgress) -> io::Result<()>,
) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    let mut received = 0;
    while received < N {
        let error = match reader.read(&mut bytes[received..]) {
            Ok(0) => io::ErrorKind::UnexpectedEof.into(),
            Ok(count) => {
                let first = received == 0;
                received += count;
                if first {
                    observe(ReceiveProgress::First(received))?;
                }
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => error,
        };
        // Preserve the transport error even if diagnostic output has closed.
        let _ = observe(ReceiveProgress::Interrupted(received));
        return Err(error);
    }
    observe(ReceiveProgress::Complete(received))?;
    Ok(bytes)
}

fn observed_header(
    reader: &mut impl Read,
    output: &mut impl Write,
    observer: &FragmentObservation<'_>,
) -> io::Result<[u8; 2]> {
    receive_observed(reader, |progress| match progress {
        ReceiveProgress::First(bytes) => observer.record(output, "reply_head_read", bytes),
        ReceiveProgress::Interrupted(bytes) => {
            observer.record(output, "reply_head_interrupted", bytes)
        }
        ReceiveProgress::Complete(_) => Ok(()),
    })
}

fn observed_body(
    reader: &mut impl Read,
    output: &mut impl Write,
    observer: &FragmentObservation<'_>,
) -> io::Result<[u8; LEN]> {
    receive_observed(reader, |progress| {
        let (phase, bytes) = match progress {
            ReceiveProgress::First(bytes) => ("first_body_read", bytes),
            ReceiveProgress::Interrupted(bytes) => ("reply_body_interrupted", bytes),
            ReceiveProgress::Complete(bytes) => ("reply_frame_complete", bytes),
        };
        observer.record(output, phase, bytes)
    })
}

fn client(
    mut link: StorageLink<'_, impl FnMut(StorageAction) -> io::Result<()>>,
    pin: &str,
    context: Hash,
    mut received: Store,
    input: &Receiver<io::Result<String>>,
    output: &mut impl Write,
    isolation: Option<FragmentObservation<'_>>,
) -> io::Result<()> {
    let strict_read = isolation.is_some();
    let n = u16::from_be_bytes(receive(&mut link)?) as usize;
    check((200..=1024).contains(&n))?;
    let mut cert = vec![0; n];
    link.read_exact(&mut cert)?;
    check(hash(&cert) == parse_id(pin)?)?;
    let (rest, c) = X509Certificate::from_der(&cert).map_err(|_| bad())?;
    check(rest.is_empty())?;
    let public = c.public_key().subject_public_key.data.as_ref();
    let peer = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, public);
    writeln!(
        output,
        "{}",
        json!({"paired":pin,"certificate":hex(&cert),"binding":hex(&link.pair.binding()),"tls":link.pair.traffic()})
    )?;
    output.flush()?;
    let mut first = 0;
    let mut upload_store = None;
    while first < OPS {
        let line = next_client_command(input)?;
        // A local QA-only command sends an ordinary G request. The receiver
        // closes its own connection after a partial body, before any write.
        let (fault, line) = if let Some(value) = line.strip_prefix("test-short-read ") {
            (true, format!("G {value}"))
        } else {
            (false, line)
        };
        let (op, ids) = window(&line, first)?;
        check(!fault || ids.len() == 1)?;
        check(!strict_read || (!fault && matches!(op, "G" | "X")))?;
        if op == "P" && upload_store.is_none() {
            upload_store = Some(Store::open("fragments".into())?);
        }
        let mut commands = Vec::with_capacity(ids.len());
        let mut bytes = Vec::with_capacity(ids.len() * (LEN + 74));
        let t = Instant::now();
        for (n, id) in ids.iter().enumerate() {
            let seq = first + n as u32;
            let q = head(seq, op.as_bytes()[0], &context, id);
            bytes.extend_from_slice(&q);
            if op == "P" {
                let source = upload_store.as_ref().ok_or_else(bad)?;
                bytes.extend_from_slice(&source.get(id)?.ok_or_else(bad)?);
            }
            commands.push((seq, q, id));
        }
        link.write_all(&bytes)?;
        link.flush()?;
        let observation = isolation.as_ref().filter(|_| first == 0 && op == "G");
        if let Some(observed) = observation {
            observed.record(output, "authenticated_request_flushed", 0)?;
        }
        for (seq, q, id) in commands {
            let observation = observation.filter(|_| seq == 0);
            let [status, sig_len] = if let Some(observed) = observation {
                observed_header(&mut link, output, observed).map_err(peer_io)?
            } else {
                receive(&mut link).map_err(peer_io)?
            };
            check((sig_len as usize) <= 72 && (status <= 1 || (op == "P" && status == 2)))?;
            let mut sig = vec![0; sig_len as usize];
            link.read_exact(&mut sig).map_err(peer_io)?;
            peer.verify(&signed(&link.pair.binding(), &q, status), &sig)
                .map_err(|_| bad())?;
            check(!strict_read || status == 1)?;
            let body = if status == 1 && op == "G" {
                if fault {
                    let partial = receive::<{ LEN / 2 }>(&mut link).map_err(peer_io)?;
                    writeln!(
                        output,
                        "{}",
                        json!({"test_partial":partial.len(),"seq":seq,
                        "id":hex(id),"tls":link.pair.traffic()})
                    )?;
                    output.flush()?;
                    return Err(peer_io(io::ErrorKind::ConnectionAborted.into()));
                }
                let b = if let Some(observed) = observation {
                    observed_body(&mut link, output, observed).map_err(peer_io)?
                } else {
                    receive::<LEN>(&mut link).map_err(peer_io)?
                };
                (link.guard)(StorageAction::Read)?;
                vector(&b, id)?;
                if received.put(id, &b)? {
                    "stored"
                } else {
                    "existing"
                }
            } else {
                "none"
            };
            writeln!(
                output,
                "{}",
                json!({"op":op,"seq":seq,"id":hex(id),"status":status,"signature":hex(&sig),
                "body":body,"elapsed_us":t.elapsed().as_micros(),"tls":link.pair.traffic(),
                "first":first,"count":ids.len()})
            )?;
            output.flush()?;
        }
        if op == "X" {
            return Ok(());
        }
        first += ids.len() as u32;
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
    admission: (Arc<WireQuota>, Option<&ReadGrant>),
    guard: &mut impl FnMut(StorageAction) -> io::Result<()>,
) -> io::Result<()> {
    storage_observed(
        endpoint,
        peer,
        rendezvous,
        pin,
        protocol,
        admission,
        (guard, |_| {}),
    )
}

/// Reports the binding after successful mTLS exporter confirmation and before any G or X.
pub fn storage_observed(
    endpoint: SocketAddrV4,
    peer: Ipv4Addr,
    rendezvous: bool,
    pin: &str,
    protocol: &str,
    admission: (Arc<WireQuota>, Option<&ReadGrant>),
    (guard, observed): (
        &mut impl FnMut(StorageAction) -> io::Result<()>,
        impl FnOnce(String),
    ),
) -> io::Result<()> {
    let (quota, fragment) = admission;
    guard(StorageAction::Setup)?;
    let context = parse_id(protocol)?;
    let me = Identity::load(false)?;
    let store = Store::open("fragments".into())?;
    if let Some(fragment) = fragment {
        fragment.validate()?;
        let required = fragment.unique();
        check(
            !(rendezvous && matches!(fragment, ReadGrant::Single(_)))
                && store.count == required.len(),
        )?;
        for id in required {
            check(store.get(&parse_id(id)?)?.is_some())?;
        }
    }
    let pair = Pair::open_bounded(
        endpoint,
        Some(peer),
        rendezvous,
        me.cert.clone(),
        me.key.to_vec(),
        pin,
        (&mut || guard(StorageAction::Setup), quota),
    )?;
    observed(hex(&pair.binding()));
    serve(
        StorageLink {
            pair,
            guard,
            action: StorageAction::Setup,
        },
        me,
        context,
        store,
        fragment,
    )
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireReceipt {
    pub run: String,
    pub consent: String,
    pub peer: String,
    pub protocol: String,
    pub rx: u64,
    pub tx: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SignedWireReceipt {
    receipt: WireReceipt,
    signature: Vec<u8>,
}

fn usage_message(receipt: &WireReceipt) -> io::Result<Vec<u8>> {
    let mut message = b"Kvalah-MT01-wire-receipt/v1\0".to_vec();
    message.extend_from_slice(&serde_json::to_vec(receipt)?);
    Ok(message)
}

pub fn verify_wire_receipt(cert: &[u8], envelope: &[u8]) -> io::Result<WireReceipt> {
    check(envelope.len() <= 2048)?;
    let wire: SignedWireReceipt = serde_json::from_slice(envelope)?;
    let (tail, cert) = X509Certificate::from_der(cert).map_err(|_| bad())?;
    check(tail.is_empty() && wire.signature.len() <= 72)?;
    let public = cert.public_key().subject_public_key.data.as_ref();
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, public)
        .verify(&usage_message(&wire.receipt)?, &wire.signature)
        .map_err(|_| bad())?;
    Ok(wire.receipt)
}

#[cfg(test)]
mod wire_receipt_tests {
    use super::*;
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};

    #[test]
    fn wire_receipt_binds_counts_and_session_to_the_enrolled_identity() -> io::Result<()> {
        let rng = SystemRandom::new();
        let scheme = &ECDSA_P256_SHA256_ASN1_SIGNING;
        let private = EcdsaKeyPair::generate_pkcs8(scheme, &rng).map_err(|_| bad())?;
        let key = EcdsaKeyPair::from_pkcs8(scheme, private.as_ref(), &rng).map_err(|_| bad())?;
        let cert = identity::certificate(&key)?;
        let receipt = WireReceipt {
            run: "a".repeat(16),
            consent: "19".into(),
            peer: "b".repeat(64),
            protocol: "c".repeat(64),
            rx: 1869,
            tx: 1650,
        };
        let signature = key
            .sign(&rng, &usage_message(&receipt)?)
            .map_err(|_| bad())?;
        let mut wire = SignedWireReceipt {
            receipt,
            signature: signature.as_ref().to_vec(),
        };
        let verified = verify_wire_receipt(&cert, &serde_json::to_vec(&wire)?)?;
        assert_eq!(
            (verified.rx, verified.tx, verified.consent.as_str()),
            (1869, 1650, "19")
        );
        wire.receipt.rx -= 1;
        assert!(verify_wire_receipt(&cert, &serde_json::to_vec(&wire)?).is_err());
        wire.receipt.rx += 1;
        wire.receipt.consent = "20".into();
        assert!(verify_wire_receipt(&cert, &serde_json::to_vec(&wire)?).is_err());
        Ok(())
    }
}

fn android_control(mut input: impl Read, mut heartbeat: impl FnMut()) -> io::Result<()> {
    let mut byte = [0];
    loop {
        input.read_exact(&mut byte)?;
        match byte[0] {
            b'+' => heartbeat(),
            b'-' => return Ok(()),
            _ => return Err(io::Error::other("invalid Android control byte")),
        }
    }
}

fn android_transfer_open(stopping: &AtomicBool) -> io::Result<()> {
    if stopping.load(Ordering::Acquire) {
        Err(io::Error::other("Android memory server stopped locally"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod android_stop_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn android_cooperative_stop_refuses_further_io() {
        let signal = AtomicBool::new(false);
        assert!(android_transfer_open(&signal).is_ok());
        let mut beats = 0;
        let mut input = Cursor::new(b"++-+");
        android_control(&mut input, || beats += 1).unwrap();
        signal.store(true, Ordering::Release);
        assert_eq!(beats, 2);
        assert_eq!(input.position(), 3);
        assert!(android_transfer_open(&signal).is_err());
    }

    #[test]
    fn lost_or_invalid_android_control_is_not_acknowledged_stop() {
        for input in [b"+".as_slice(), b"+?".as_slice()] {
            assert!(android_control(Cursor::new(input), || {}).is_err());
        }
    }
}

pub fn cli() -> io::Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if let [flag, fixture, expected, cache] = args.as_slice()
        && flag == "verify-fragment-fixture"
    {
        return fixture_replay::command(Path::new(fixture), expected, Path::new(cache));
    }
    if args.as_slice() == ["android-quota-account"] {
        return android_quota::command();
    }
    #[cfg(target_os = "android")]
    {
        use android_campaign::Purpose::{Campaign, UiQualification};
        match args.as_slice() {
            [flag, generation, observed_ms, remaining] if flag == "campaign-mobile-ready" => {
                return android_campaign::ready(Campaign, generation, observed_ms, remaining);
            }
            [flag, generation, observed_ms, remaining] if flag == "ui-mobile-ready" => {
                return android_campaign::ready(
                    UiQualification,
                    generation,
                    observed_ms,
                    remaining,
                );
            }
            [flag, pin, limit] if flag == "campaign-mobile-check" || flag == "ui-mobile-check" => {
                let purpose = if flag == "ui-mobile-check" {
                    UiQualification
                } else {
                    Campaign
                };
                return android_campaign::check_start(
                    purpose,
                    pin,
                    limit.parse().map_err(|_| bad())?,
                );
            }
            _ => {}
        }
    }
    #[cfg(windows)]
    if args.as_slice() == ["assemble-short"] {
        return short_broker::assemble_short();
    }
    #[cfg(windows)]
    if args.as_slice() == ["pull-isolated-fragment"] {
        return fragment::receive_isolated();
    }
    #[cfg(windows)]
    if let [flag, object, nonce, denied @ ..] = args.as_slice()
        && flag == "read-proof"
    {
        return isolated_read_proof(object, nonce, denied);
    }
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
        "serve"
        | "serve-campaign"
        | "serve-short-read"
        | "serve-cache-qualification"
        | "serve-ui-qualification"
            if cfg!(target_os = "android") =>
        {
            Some(peer.parse::<Ipv4Addr>().map_err(|_| bad())?)
        }
        "pull" if !cfg!(target_os = "android") && peer == "-" => None,
        _ => return Err(bad()),
    };
    let android_stop = Arc::new(AtomicBool::new(false));
    if cfg!(target_os = "android") {
        // EOF or an invalid byte is a lost owner. A deliberate Stop lets the
        // guarded server unwind and report its final local wire count.
        let stopping = Arc::clone(&android_stop);
        std::thread::spawn(move || {
            if android_control(io::stdin().lock(), || {
                BEAT.store(
                    CLOCK.get_or_init(Instant::now).elapsed().as_secs(),
                    Ordering::Release,
                );
            })
            .is_err()
            {
                std::process::exit(75);
            }
            stopping.store(true, Ordering::Release);
        });
    }
    std::thread::spawn(|| {
        let t = CLOCK.get_or_init(Instant::now);
        loop {
            std::thread::sleep(Duration::from_millis(250));
            let now = t.elapsed().as_secs();
            if now >= 900 {
                std::process::exit(77);
            }
            if cfg!(target_os = "android")
                && now.saturating_sub(BEAT.load(std::sync::atomic::Ordering::Acquire)) >= 3
            {
                std::process::exit(76);
            }
        }
    });
    if let Some(worker) = worker {
        #[cfg(target_os = "android")]
        let trace = android_campaign::WireTrace::start()?;
        let store = Store::open("fragments".into())?;
        let [limit] = tail else {
            return Err(bad());
        };
        let maximum: u64 = limit.parse().map_err(|_| bad())?;
        check(maximum <= STORAGE_WIRE_WINDOW)?;
        let quota = WireQuota::new(maximum)?;
        #[cfg(target_os = "android")]
        let (prepared, fresh_start) =
            if matches!(mode.as_str(), "serve-campaign" | "serve-ui-qualification") {
                let purpose = if mode == "serve-campaign" {
                    android_campaign::Purpose::Campaign
                } else {
                    android_campaign::Purpose::UiQualification
                };
                let (grant, times) = android_campaign::consume(purpose, pin, maximum)?;
                (Some((grant, times.execution_until)), Some(times))
            } else if mode == "serve-short-read" {
                let raw = read_limited(Path::new("mt013-short-reads.json"), 2048)?;
                let grant = fragment::phone_short_grant(&raw, maximum)?;
                (
                    Some((grant, Instant::now() + Duration::from_secs(900))),
                    None,
                )
            } else if mode == "serve-cache-qualification" {
                let raw = read_limited(Path::new("mt013-cache-qualification.json"), 2048)?;
                let grant = fragment::phone_cache_qualification(&raw, maximum)?;
                let mut used = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(format!("mt013-cache-qualification-used-{}", grant.run()))?;
                used.write_all(grant.subject()?.as_bytes())?;
                used.sync_all()?;
                (
                    Some((grant, Instant::now() + Duration::from_secs(900))),
                    None,
                )
            } else {
                (None, None)
            };
        #[cfg(not(target_os = "android"))]
        let prepared: Option<(ReadGrant, Instant)> = None;
        #[cfg(target_os = "android")]
        let listening = std::cell::Cell::new(false);
        let result = (|| {
            let mut ready = || {
                #[cfg(target_os = "android")]
                if let Some(times) = &fresh_start
                    && !listening.get()
                {
                    times.check_before_listen()?;
                }
                if prepared
                    .as_ref()
                    .is_some_and(|(_, expiry)| Instant::now() >= *expiry)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Android campaign consent expired",
                    ));
                }
                android_transfer_open(&android_stop)
            };
            ready()?;
            #[cfg(target_os = "android")]
            let pair = Pair::accept_bounded_observed(
                endpoint,
                worker,
                me.cert.clone(),
                me.key.to_vec(),
                pin,
                (&mut ready, Arc::clone(&quota)),
                &|event| {
                    if matches!(
                        event,
                        kvalah_transport::duplex::DeliveryEvent::Stage("listening")
                    ) {
                        listening.set(true);
                    }
                    trace.observe(event);
                },
            )?;
            #[cfg(target_os = "android")]
            trace.bind(pair.binding());
            #[cfg(not(target_os = "android"))]
            let pair = Pair::open_bounded(
                endpoint,
                Some(worker),
                false,
                me.cert.clone(),
                me.key.to_vec(),
                pin,
                (&mut ready, Arc::clone(&quota)),
            )?;
            serve(
                StorageLink {
                    pair,
                    guard: &mut |_| ready(),
                    action: StorageAction::Setup,
                },
                me,
                context,
                store,
                prepared.as_ref().map(|(grant, _)| grant),
            )
        })();
        let (rx, tx) = quota.traffic();
        println!("{}", json!({"wire_closed":true,"wire_rx":rx,"wire_tx":tx}));
        if android_stop.load(Ordering::Acquire) {
            println!("{}", json!({"native_stop":"local_stop"}));
        }
        #[cfg(target_os = "android")]
        if let Some((grant, _)) = &prepared
            && trace.finish(grant, maximum, rx, tx, &result).is_err()
        {
            println!("{}", json!({"native_wire_receipt_unavailable":true}));
        }
        result
    } else {
        let (send, input) = mpsc::sync_channel(1);
        let stopping = Arc::new(AtomicBool::new(false));
        let pipe = Arc::clone(&stopping);
        std::thread::spawn(move || read_client_commands(io::stdin().lock(), &send, &pipe));
        let mut guard = |_| check_client_stop(&stopping);
        let (run, ticket) = match tail {
            [run] => (run, None),
            [run, limit, consent] => {
                let max: u64 = limit.parse().map_err(|_| bad())?;
                check(max <= STORAGE_WIRE_WINDOW)?;
                check(
                    consent
                        .parse::<u64>()
                        .is_ok_and(|value| value > 0 && value.to_string() == *consent),
                )?;
                (run, Some((WireQuota::new(max)?, consent)))
            }
            _ => return Err(bad()),
        };
        check(run.len() == 16 && run.bytes().all(|c| c.is_ascii_hexdigit()))?;
        let result = (|| {
            let pair = if let Some((quota, _)) = &ticket {
                Pair::open_bounded(
                    endpoint,
                    worker,
                    false,
                    me.cert.clone(),
                    me.key.to_vec(),
                    pin,
                    (&mut || guard(StorageAction::Setup), quota.clone()),
                )?
            } else {
                Pair::open_polled(
                    endpoint,
                    worker,
                    false,
                    me.cert.clone(),
                    me.key.to_vec(),
                    pin,
                    &mut || guard(StorageAction::Setup),
                )?
            };
            // A transfer accepts downloaded bytes only into a new receive directory.
            let dest = PathBuf::from(format!("received-{run}"));
            fs::create_dir(&dest)?;
            client(
                StorageLink {
                    pair,
                    guard: &mut guard,
                    action: StorageAction::Setup,
                },
                pin,
                context,
                Store::open(dest)?,
                &input,
                &mut io::stdout().lock(),
                None,
            )
        })();
        if let Some((quota, consent)) = ticket {
            let (rx, tx) = quota.traffic();
            let receipt = WireReceipt {
                run: run.clone(),
                consent: consent.clone(),
                peer: pin.clone(),
                protocol: root.clone(),
                rx,
                tx,
            };
            let signature = me
                .signer
                .sign(&SystemRandom::new(), &usage_message(&receipt)?)
                .map_err(|_| bad())?;
            println!(
                "{}",
                json!({"wire_usage": SignedWireReceipt {
                    receipt, signature: signature.as_ref().to_vec(),
                }})
            );
        }
        result
    }
}

/// The launcher checks the Windows token and Job before release. The helper
/// itself supplies read and denial evidence after entering the child process.
#[cfg(windows)]
fn isolated_read_proof(object: &str, nonce: &str, denied: &[String]) -> io::Result<()> {
    let id = parse_id(object)?;
    parse_id(nonce)?;
    let me = Identity::load(false)?;
    let allowed = PathBuf::from("approved");
    check(allowed.symlink_metadata()?.is_dir())?;
    let bytes = Store::open(allowed)?.get(&id)?.ok_or_else(bad)?;
    let denials = deny_files(denied)?;
    let payload = serde_json::to_vec(&json!({
        "pid":std::process::id(), "nonce":nonce, "role":"read-helper",
        "read_fragment":{"bytes":bytes.len(),"sha256":hex(&hash(&bytes))},
        "denials":denials,
    }))?;
    let message = [b"Kvalah-MT01-read-proof/v1\0".as_slice(), &payload].concat();
    let signature = me
        .signer
        .sign(&SystemRandom::new(), &message)
        .map_err(|_| bad())?;
    println!(
        "{}",
        json!({"receipt":hex(&payload),"signature":hex(signature.as_ref())})
    );
    Ok(())
}

#[cfg(windows)]
fn deny_files(denied: &[String]) -> io::Result<Vec<serde_json::Value>> {
    let [original, alternative, unrelated, other_fragment] = denied else {
        return Err(bad());
    };
    let mut denials = Vec::new();
    for (role, path) in [
        ("full_source", original),
        ("alternate_path", alternative),
        ("unrelated_file", unrelated),
        ("wrong_fragment", other_fragment),
    ] {
        check(Path::new(path).is_absolute())?;
        let error = File::open(path).err().ok_or_else(bad)?;
        check(error.kind() == io::ErrorKind::PermissionDenied && error.raw_os_error() == Some(5))?;
        denials.push(json!({"role":role,"source":"win32","code":5}));
    }
    Ok(denials)
}

static CLOCK: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
static BEAT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
mod tests;
