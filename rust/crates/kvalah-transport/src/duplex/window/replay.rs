//! Deterministic protocol test. No production timer or machine clock changes.
//! Replay is a sensitivity test: a block's ACK uses the observed part mean.
//! Probes sample the same delay trace at the corresponding payload offset.
use super::*;
use tokio::time::sleep;

struct Wire<'a> {
    part: Part,
    data: &'a [u8],
    at: usize,
    ack: Duration,
    delays: &'a [u64],
    replies: VecDeque<(Instant, VecDeque<u8>)>,
    records: Vec<u8>,
}
impl Write for Wire<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (kind, pos, n) = self.part.parse(buf[..HEADER].try_into().unwrap())?;
        assert_eq!(pos, self.at);
        self.records.extend_from_slice(buf);
        let (reply, delay) = if kind == DATA {
            self.at += usize::from(n);
            assert_eq!(&buf[HEADER..], &self.data[pos..self.at]);
            if self.at != self.data.len() && !self.at.is_multiple_of(BLOCK) {
                return Ok(buf.len());
            }
            (self.part.frame(ACK, self.at, 0), self.ack)
        } else {
            assert_eq!(kind, PROBE);
            (
                self.part.frame(REPLY, pos, n),
                Duration::from_micros(self.delays[pos * self.delays.len() / self.data.len()]),
            )
        };
        self.replies
            .push_back((Instant::now() + delay, reply.into()));
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Read for Wire<'_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let (due, reply) = self.replies.front_mut().unwrap();
        if *due > Instant::now() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let n = b.len().min(7).min(reply.len());
        for x in &mut b[..n] {
            *x = reply.pop_front().unwrap();
        }
        if reply.is_empty() {
            self.replies.pop_front();
        }
        Ok(n)
    }
}
impl Stream for Wire<'_> {
    fn poll_bytes(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.read(b)
    }
}
struct DuplexTape {
    frames: std::io::Cursor<Vec<u8>>,
}
impl Read for DuplexTape {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.frames.read(b)
    }
}
impl Write for DuplexTape {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
async fn exercise(
    path: &str,
    delays: &[(u64, Vec<u64>)],
    mut source: impl Read,
    pin: &str,
    size: usize,
) {
    let mut before = Duration::ZERO;
    let mut after = Duration::ZERO;
    let mut counters = [0usize; 3];
    // Replay complete boundaries only. Both clocks cover identical bytes.
    let mut data = vec![0; size];
    for (index, (ack, echoes)) in delays.iter().enumerate() {
        // Restart both identical buckets for each independent part.
        if index % 16 == 0 {
            eprintln!("replay starts {path} {index}");
        }
        let old = TrafficController::automatic();
        source.read_exact(&mut data).unwrap();
        let part = Part::new(pin, 2, index, data.len()).unwrap();
        let start = Instant::now();
        let mut offset = 0;
        while offset < data.len() {
            let n = (old.rate_bytes_s() / 2).clamp(4096, 128 << 10) as usize;
            let end = (offset + n).min(data.len());
            let began = Instant::now();
            let rtt = Duration::from_micros(echoes[offset * echoes.len() / data.len()]);
            let sent = end - offset;
            while offset < end {
                let frame = (end - offset).min(old.frame_bytes());
                old.send(frame).await;
                offset += frame;
            }
            sleep(Duration::from_micros(*ack)).await;
            sleep(rtt).await;
            old.observe_control(rtt);
            old.observe_delivery(sent as u64, began.elapsed());
            counters[0] += 1;
        }
        before += start.elapsed();
        let start = Instant::now();
        let new = TrafficController::automatic();
        let mut wire = Wire {
            part,
            data: &data,
            at: 0,
            ack: Duration::from_micros(*ack),
            delays: echoes,
            replies: VecDeque::new(),
            records: Vec::new(),
        };
        let mut feedback = Feedback::new(&new, path).unwrap();
        let mut metrics = Metrics::default();
        let mut pump = Pump {
            s: &mut wire,
            tx: Sender::new(part),
            metrics: &mut metrics,
            feedback: &mut feedback,
            origin: start,
        };
        let mut calls = 0;
        pump.send(&data, false, &mut |phase, pos, _| {
            calls += 1;
            assert!(calls < 50000, "stuck at {index} {phase} {pos}");
            Ok(())
        })
        .await
        .unwrap();
        after += start.elapsed();
        assert!(wire.replies.is_empty());
        assert_eq!(wire.at, size);
        assert_eq!(metrics.acks, size.div_ceil(BLOCK));
        let mut dest = vec![0; size];
        let mut tape = DuplexTape {
            frames: std::io::Cursor::new(wire.records),
        };
        assert!(
            part.receive(&mut tape, &mut dest, &mut Metrics::default(), |_, _, _| Ok(
                ()
            ))
            .unwrap()
        );
        assert!(dest == data);
        counters[1] += metrics.acks;
        counters[2] += metrics.probes.len();
    }
    println!(
        "protocol-replay {}",
        json!({"path":path,"parts":delays.len(),"bytes":size*delays.len(),"before_us":before.as_micros(),"after_us":after.as_micros(),"responses":counters})
    );
}

#[tokio::test(start_paused = true)]
async fn replay_fragmented_replies_through_both_endpoints() {
    // Public CI exercises framing only with the repository's own license.
    let Some(dir) = std::env::var_os("NE02_PRIVATE_TRACES") else {
        let text = include_bytes!("../../../../../../LICENSE");
        exercise(
            "slot1",
            &[(65000, vec![120000, 3700])],
            &text[..],
            &"a".repeat(64),
            text.len(),
        )
        .await;
        return;
    };
    let t = std::fs::read(std::path::Path::new(&dir).join("delay.json")).unwrap();
    let list: std::collections::BTreeMap<String, Vec<(u64, Vec<u64>)>> =
        serde_json::from_slice(&t).unwrap();
    let pin = Sha256::digest(&t)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    for (path, samples) in list {
        let root = std::env::var_os("KVALAH_ENGINE02_APPROVED_SUBSET").unwrap();
        let weights =
            std::fs::File::open(std::path::Path::new(&root).join("tail.safetensors")).unwrap();
        assert!(samples.len() <= 747 && !samples.is_empty());
        exercise(&path, &samples, weights, &pin, PART).await;
    }
}
