//! Versioned EN delivery framing. Control and cumulative receipt stay on
//! the authenticated stream. A receipt grants credit, never durable storage.
use super::Pair;
use crate::traffic::TrafficController;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    time::Duration,
};
use tokio::time::Instant;

pub const VERSION: &str = "kvalah.en.window/1";
pub const BLOCK: usize = 32 * 1024;
const WINDOW: usize = 4 * BLOCK;
const FRAME: usize = 8192;
const HEADER: usize = 23;
const PART: usize = 512 * 1024;
const PULSE: Duration = Duration::from_millis(300);
const TIMEOUT: Duration = Duration::from_secs(12);
const DATA: u8 = 1;
const ACK: u8 = 2;
const PROBE: u8 = 3;
const REPLY: u8 = 4;
const RENEW: u8 = 5;
fn valid(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "delivery frame rejected",
        ))
    }
}
#[derive(Clone, Copy)]
pub struct Part {
    tag: [u8; 16],
    len: usize,
}
impl Part {
    pub fn new(grant: &str, object: usize, index: usize, len: usize) -> io::Result<Self> {
        valid(
            (1..=PART).contains(&len)
                && object < 4
                && index < 1024
                && grant.len() == 64
                && grant.bytes().all(|b| b.is_ascii_hexdigit()),
        )?;
        let mut h = Sha256::new();
        h.update(VERSION);
        h.update(grant);
        h.update([object as u8]);
        h.update((index as u32).to_be_bytes());
        h.update((len as u32).to_be_bytes());
        let mut tag = [0; 16];
        tag.copy_from_slice(&h.finalize()[..16]);
        Ok(Self { tag, len })
    }
    fn frame(&self, kind: u8, at: usize, arg: u16) -> [u8; HEADER] {
        let mut b = [0; HEADER];
        b[0] = kind;
        b[1..17].copy_from_slice(&self.tag);
        b[17..21].copy_from_slice(&(at as u32).to_be_bytes());
        b[21..].copy_from_slice(&arg.to_be_bytes());
        b
    }
    fn parse(&self, b: &[u8; HEADER]) -> io::Result<(u8, usize, u16)> {
        let at = u32::from_be_bytes(b[17..21].try_into().unwrap()) as usize;
        valid(b[1..17] == self.tag && at <= self.len)?;
        Ok((b[0], at, u16::from_be_bytes([b[21], b[22]])))
    }
    fn boundary(&self, pos: usize) -> usize {
        self.len.min((pos / BLOCK + 1) * BLOCK)
    }
    pub fn renew(&self, s: &mut Pair) -> io::Result<()> {
        let frame = self.frame(RENEW, 0, 0);
        s.write_all(&frame)?;
        s.flush()?;
        let mut b = [0; HEADER];
        s.read_exact(&mut b)?;
        valid(b == frame)
    }
}

#[derive(Default)]
pub struct Metrics {
    pub frames: usize,
    pub acks: usize,
    pub pace_us: u128,
    pub write_us: u128,
    pub flush_us: u128,
    pub read_us: u128,
    pub blocked_us: u128,
    pub probes: Vec<u128>,
    pub marks: Vec<Value>,
}
impl Metrics {
    pub fn summary(&self) -> Value {
        json!({"frame_count":self.frames,"acks":self.acks,"pace_us":self.pace_us,
  "write_us":self.write_us,"flush_us":self.flush_us,"read_us":self.read_us,
  "blocked_us":self.blocked_us,"control_us":self.probes,"marks":self.marks})
    }
    fn put(&mut self, stream: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
        let t = Instant::now();
        stream.write_all(bytes)?;
        self.write_us += t.elapsed().as_micros();
        let t = Instant::now();
        stream.flush()?;
        self.flush_us += t.elapsed().as_micros();
        Ok(())
    }
    fn mark(&mut self, origin: Instant, at: usize, kind: &str) {
        if self.marks.len() < 128 {
            self.marks.push(json!([
                origin.elapsed().as_micros(),
                at,
                kind,
                self.pace_us,
                self.write_us,
                self.flush_us,
                self.read_us,
                self.blocked_us
            ]));
        }
    }
}
#[derive(Clone, Copy)]
struct Pending {
    kind: u8,
    at: usize,
    serial: u16,
    when: Instant,
}
struct Sender {
    part: Part,
    sent: usize,
    acked: usize,
    serial: u16,
    queue: VecDeque<Pending>,
    probe: Option<Instant>,
    buf: [u8; HEADER],
    used: usize,
}
impl Sender {
    fn new(part: Part) -> Self {
        Self {
            part,
            sent: 0,
            acked: 0,
            serial: 0,
            queue: VecDeque::new(),
            probe: None,
            buf: [0; HEADER],
            used: 0,
        }
    }
    fn room(&self) -> usize {
        (self.part.boundary(self.sent) - self.sent).min(WINDOW - (self.sent - self.acked))
    }
    fn wrote(&mut self, n: usize) -> io::Result<()> {
        valid(n > 0 && n <= self.room())?;
        self.sent += n;
        if self.sent == self.part.len || self.sent.is_multiple_of(BLOCK) {
            self.queue.push_back(Pending {
                kind: ACK,
                at: self.sent,
                serial: 0,
                when: Instant::now(),
            });
        }
        Ok(())
    }
    fn reply(&mut self, b: &[u8; HEADER]) -> io::Result<Pending> {
        let (kind, at, seq) = self.part.parse(b)?;
        let front = *self.queue.front().ok_or(io::ErrorKind::InvalidData)?;
        valid((kind, at, seq) == (front.kind, front.at, front.serial))?;
        if kind == ACK {
            valid(at > self.acked && at <= self.sent)?;
            self.acked = at;
        }
        self.queue.pop_front();
        Ok(front)
    }
    fn pulse(
        &mut self,
        s: &mut impl Write,
        metrics: &mut Metrics,
        origin: Instant,
    ) -> io::Result<()> {
        if self.sent == self.part.len
            || self.probe.is_some_and(|t| t.elapsed() < PULSE)
            || self.queue.iter().any(|q| q.kind == REPLY)
        {
            return Ok(());
        }
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or(io::ErrorKind::InvalidData)?;
        let p = Pending {
            kind: REPLY,
            at: self.sent,
            serial: self.serial,
            when: Instant::now(),
        };
        self.probe = Some(p.when);
        metrics.put(s, &self.part.frame(PROBE, p.at, p.serial))?;
        metrics.mark(origin, self.sent, "probe");
        self.queue.push_back(p);
        Ok(())
    }
}

// Goodput samples span multiple parts on fast links. Don't silently turn
// a rejected slow sample into credit in a new measurement interval.
pub struct Feedback<'a> {
    traffic: &'a TrafficController,
    source: &'a str,
    at: Instant,
    bytes: u64,
    _active: crate::traffic::TransferActivity,
}
impl<'a> Feedback<'a> {
    pub fn new(traffic: &'a TrafficController, source: &'a str) -> io::Result<Self> {
        valid(matches!(source, "slot1" | "slot2"))?;
        let active = traffic
            .track_body_for(source)
            .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(Self {
            traffic,
            source,
            at: Instant::now(),
            bytes: 0,
            _active: active,
        })
    }
    fn credit(&mut self, n: usize) {
        self.bytes += n as u64;
        let elapsed = self.at.elapsed();
        if elapsed >= Duration::from_millis(250) {
            self.traffic
                .observe_delivery_from(self.source, self.bytes, elapsed);
            self.at = Instant::now();
            self.bytes = 0;
        }
    }
}
type Observe<'a> = dyn FnMut(&'static str, usize, usize) -> io::Result<()> + 'a;
trait Stream: Read + Write {
    fn poll_bytes(&mut self, out: &mut [u8]) -> io::Result<usize>;
}
impl Stream for Pair {
    fn poll_bytes(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.stream.poll_bytes(out)
    }
}
struct Pump<'a, 'b, T> {
    s: &'a mut T,
    tx: Sender,
    metrics: &'a mut Metrics,
    feedback: &'a mut Feedback<'b>,
    origin: Instant,
}
impl<T: Stream> Pump<'_, '_, T> {
    fn progress(&mut self, observe: &mut Observe<'_>) -> io::Result<()> {
        let tx = &mut self.tx;
        observe("data_ack", tx.sent, tx.acked)?;
        while let Some(p) = tx.queue.front() {
            if p.when.elapsed() >= TIMEOUT {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let read = Instant::now();
            let out = self.s.poll_bytes(&mut tx.buf[tx.used..]);
            self.metrics.read_us += read.elapsed().as_micros();
            match out {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Ok(n) => tx.used += n,
                Err(e) => return Err(e),
            }
            if tx.used != HEADER {
                continue;
            }
            let prior = tx.acked;
            let bytes = tx.buf;
            let got = tx.reply(&bytes)?;
            tx.used = 0;
            if got.kind == REPLY {
                let rtt = got.when.elapsed();
                self.feedback
                    .traffic
                    .observe_control_from(self.feedback.source, rtt);
                if self.metrics.probes.len() < 128 {
                    self.metrics.probes.push(rtt.as_micros());
                }
                self.metrics.mark(self.origin, got.at, "reply");
            } else {
                self.metrics.acks += 1;
                self.feedback.credit(tx.acked - prior);
                self.metrics.mark(self.origin, got.at, "ack");
                observe("data_ack", tx.sent, tx.acked)?;
            }
        }
        observe("echo_write", tx.sent, tx.acked)?;
        tx.pulse(self.s, self.metrics, self.origin)
    }
    async fn send(
        &mut self,
        data: &[u8],
        first_ack: bool,
        observe: &mut Observe<'_>,
    ) -> io::Result<()> {
        valid(data.len() == self.tx.part.len)?;
        let t = self.feedback.traffic;
        let source = self.feedback.source;
        let mut chunk = Vec::with_capacity(FRAME + HEADER);
        while self.tx.sent < data.len() || !self.tx.queue.is_empty() {
            self.progress(observe)?;
            let room = self.tx.room();
            if self.tx.sent == data.len() && self.tx.queue.is_empty() {
                break;
            }
            if room == 0 || (first_ack && self.tx.sent >= BLOCK && self.tx.acked == 0) {
                let wait = Instant::now();
                tokio::time::sleep(Duration::from_millis(2)).await;
                self.metrics.blocked_us += wait.elapsed().as_micros();
                continue;
            }
            let n = room.min(t.frame_bytes()).min(FRAME);
            let reservation = t.send_to(source, n);
            tokio::pin!(reservation);
            loop {
                let wait = Instant::now();
                let ready = tokio::time::timeout(Duration::from_millis(25), &mut reservation)
                    .await
                    .is_ok();
                self.metrics.pace_us += wait.elapsed().as_micros();
                if ready {
                    break;
                }
                // Poll even during the baseline drain. Keep the same queued token request.
                self.progress(observe)?;
            }
            let tx = &mut self.tx;
            observe("data", tx.sent, tx.acked)?;
            chunk.clear();
            chunk.extend_from_slice(&tx.part.frame(DATA, tx.sent, n as u16));
            chunk.extend_from_slice(&data[tx.sent..tx.sent + n]);
            self.metrics.put(self.s, &chunk)?;
            self.metrics.frames += 1;
            tx.wrote(n)?;
            if tx.sent == data.len() || tx.sent.is_multiple_of(BLOCK) {
                self.metrics.mark(self.origin, tx.sent, "sent");
            }
        }
        valid(self.tx.acked == data.len() && self.tx.used == 0)
    }
}
impl Part {
    pub fn transmit(
        &self,
        stream: &mut Pair,
        data: &[u8],
        feedback: &mut Feedback<'_>,
        metrics: &mut Metrics,
        cut_at_first_ack: bool,
        mut observe: impl FnMut(&'static str, usize, usize) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut pump = Pump {
            s: stream,
            tx: Sender::new(*self),
            metrics,
            feedback,
            origin: Instant::now(),
        };
        let runtime = tokio::runtime::Handle::current();
        tokio::task::block_in_place(|| {
            runtime.block_on(pump.send(data, cut_at_first_ack, &mut observe))
        })
    }
    /// Returns false only for authenticated handoff at a clean part boundary.
    pub fn receive(
        &self,
        s: &mut (impl Read + Write),
        out: &mut [u8],
        m: &mut Metrics,
        mut observe: impl FnMut(&'static str, usize, usize) -> io::Result<()>,
    ) -> io::Result<bool> {
        valid(out.len() == self.len)?;
        let origin = Instant::now();
        let (mut at, mut acked, mut probe) = (0, 0, 0u16);
        while at < out.len() {
            observe("read_data", at, acked)?;
            let mut b = [0; HEADER];
            let t = Instant::now();
            s.read_exact(&mut b)?;
            m.read_us += t.elapsed().as_micros();
            let (kind, offset, arg) = self.parse(&b)?;
            valid(at == offset)?;
            match kind {
                RENEW if at == 0 && arg == 0 && probe == 0 => {
                    observe("renewal_negotiation", 0, 0)?;
                    m.put(s, &b)?;
                    return Ok(false);
                }
                PROBE => {
                    valid(probe.checked_add(1) == Some(arg) && arg <= 8192)?;
                    probe = arg;
                    observe("echo_write", at, acked)?;
                    m.mark(origin, at, "probe");
                    m.put(s, &self.frame(REPLY, at, probe))?;
                    m.mark(origin, at, "reply");
                }
                DATA => {
                    let n = usize::from(arg);
                    valid(n > 0 && n <= FRAME && at + n <= self.boundary(at))?;
                    let t = Instant::now();
                    s.read_exact(&mut out[at..at + n])?;
                    m.read_us += t.elapsed().as_micros();
                    m.frames += 1;
                    at += n;
                    if at == out.len() || at % BLOCK == 0 {
                        observe("send_ack", at, acked)?;
                        m.mark(origin, at, "received");
                        m.put(s, &self.frame(ACK, at, 0))?;
                        acked = at;
                        m.acks += 1;
                        m.mark(origin, at, "ack");
                        observe("send_ack", at, acked)?;
                    }
                }
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        Ok(true)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn part() -> Part {
        Part::new(&"a".repeat(64), 2, 3, PART).unwrap()
    }
    #[test]
    fn window_excludes_wrong_session_credit_and_replay() {
        let p = part();
        let mut a = Sender::new(p);
        for _ in 0..4 {
            a.wrote(BLOCK).unwrap();
        }
        assert_eq!(a.room(), 0);
        assert!(a.wrote(1).is_err());
        for b in [
            p.frame(ACK, 2 * BLOCK, 0),
            p.frame(ACK, 0, 0),
            p.frame(ACK, BLOCK, 1),
            p.frame(REPLY, BLOCK, 0),
            Part::new(&"b".repeat(64), 2, 3, PART)
                .unwrap()
                .frame(ACK, BLOCK, 0),
        ] {
            assert!(a.reply(&b).is_err());
            assert_eq!(a.acked, 0);
        }
        let ok = p.frame(ACK, BLOCK, 0);
        a.reply(&ok).unwrap();
        assert!(a.reply(&ok).is_err());
        assert_eq!(a.room(), BLOCK);
    }
    #[test]
    fn truncated_and_out_of_bound_records_fail_closed() {
        use std::io::Cursor;
        let p = part();
        let cases = [
            p.frame(DATA, 0, 0),
            p.frame(DATA, 0, 8193),
            p.frame(DATA, 1, 1),
            p.frame(PROBE, 0, 2),
            p.frame(ACK, 0, 0),
            p.frame(RENEW, 0, 1),
            p.frame(7, 0, 0),
        ];
        let mut dest = vec![0; PART];
        for b in cases {
            for len in 0..=HEADER {
                let mut cursor = Cursor::new(b[..len].to_vec());
                assert!(
                    p.receive(
                        &mut cursor,
                        &mut dest,
                        &mut Metrics::default(),
                        |_, _, _| Ok(())
                    )
                    .is_err()
                );
            }
        }
        assert!(Part::new("", 0, 0, 1).is_err());
        for len in [0, PART + 1, usize::MAX] {
            assert!(Part::new(&"a".repeat(64), 0, 0, len).is_err());
        }
    }
    #[test]
    fn a_control_probe_does_not_spend_data_credit() {
        let p = part();
        let mut tx = Sender::new(p);
        let mut buf = Vec::new();
        tx.pulse(&mut buf, &mut Metrics::default(), Instant::now())
            .unwrap();
        assert_eq!(buf.len(), HEADER);
        assert_eq!(tx.room(), BLOCK);
        let mut b = p.frame(REPLY, 0, 1);
        b[1] ^= 1;
        assert!(tx.reply(&b).is_err());
        tx.reply(&p.frame(REPLY, 0, 1)).unwrap();
        assert_eq!((tx.sent, tx.acked), (0, 0));
    }
}

#[cfg(test)]
mod replay;
