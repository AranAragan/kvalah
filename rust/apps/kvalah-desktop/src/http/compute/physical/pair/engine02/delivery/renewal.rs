//! A grant may be replaced, never extended. No retry after an unknown exit,
//! ambiguous receipt, deadline, disk error or failure to write a checkpoint.
use super::*;

const INTERRUPTED: &str = "interrupted-weight-once.json";

fn insufficient(left: u64, bytes: u64, rate: u64, high_us: u64) -> bool {
    let transfer = bytes.div_ceil(rate.max(1)).max(high_us.div_ceil(1_000_000));
    // The local check reserves five seconds. Round down the remaining time
    // and up the measured cost through the next pull (including durability).
    left <= transfer.saturating_add(5)
}

fn body_error(kind: io::ErrorKind, phase: &str) -> bool {
    matches!(
        kind,
        io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
    ) && matches!(
        phase,
        "data" | "data_ack" | "read_data" | "send_ack" | "echo_wait" | "echo_write"
    )
}

fn remaining(g: &Grant, object: usize, index: usize) -> io::Result<u64> {
    let layout = g.layout.get(object).ok_or_else(invalid)?;
    check(index < layout.parts.len())?;
    let tail = layout
        .bytes
        .checked_sub(
            (index as u64)
                .checked_mul(AUTOMATIC_START_PART_BYTES)
                .ok_or_else(invalid)?,
        )
        .ok_or_else(invalid)?;
    g.layout[object + 1..].iter().try_fold(tail, |bytes, l| {
        bytes.checked_add(l.bytes).ok_or_else(invalid)
    })
}

impl Context<'_> {
    pub(super) fn previous_cost(&self) -> io::Result<u64> {
        if self.leg <= 1 {
            return Ok(0);
        }
        let raw = required(self.d, &format!("leg-{}-terminal.json", self.leg - 1))?;
        let prior: Value = serde_json::from_slice(&raw)?;
        check(prior["leg"] == self.leg - 1)?;
        // A local observation can only make us yield an existing grant sooner.
        prior["part_high_us"].as_u64().ok_or_else(invalid)
    }

    pub(super) fn part_at_risk(&self, left: u64, bytes: u64, rate: u64) -> bool {
        insufficient(
            left.min(self.trace.monotonic_left()),
            bytes,
            rate,
            self.trace.part_high_us.get(),
        )
    }

    pub(super) fn rotate(&self, g: &Grant, pin: &str, i: usize, index: usize) -> io::Result<()> {
        self.active(g.deadline)?;
        self.trace.phase("renewal_boundary");
        self.checkpoint(g, pin, i, index, false)?;
        Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "lease checkpoint",
        ))
    }

    fn checkpoint(
        &self,
        g: &Grant,
        pin: &str,
        i: usize,
        index: usize,
        interrupt: bool,
    ) -> io::Result<()> {
        let record = json!({"deadline":g.deadline,"grant":pin,"object":i,"index":index,
           "remaining":remaining(g,i,index)?,"at":now()?,"pid":std::process::id(),
           "batch":self.batch,"interrupted":interrupt});
        if interrupt {
            // Exclusive creation across all batches, children and sessions.
            self.d
                .create(INTERRUPTED, &encode(&record)?)
                .map_err(io::Error::other)?;
        }
        self.save("renew.json", &record)
    }

    /// The transfer has already returned an error. This handler never retries
    /// reads on a partially consumed TLS stream or authorizes a result.
    pub(super) fn transfer_result<T>(
        &self,
        g: &Grant,
        pin: &str,
        result: io::Result<T>,
    ) -> io::Result<T> {
        if let Err(ref err) = result
            && self.registration.recovery
            && (3..supervisor::MAX_LEGS).contains(&self.leg)
            && let Some(part) = self.trace.in_flight.get()
            && part.object == 2
            && part.index + 1 < g.layout[2].parts.len()
            && body_error(err.kind(), self.trace.phase_name())
        {
            self.active(g.deadline)?;
            // Preserve the second transport error. A previous marker forbids
            // another interruption checkpoint, even in a later batch.
            if self
                .d
                .read(INTERRUPTED, 16384)
                .map_err(io::Error::other)?
                .is_none()
            {
                self.checkpoint(g, pin, part.object, part.index, true)?;
            }
        }
        result
    }

    pub(super) fn check_renewal(
        &self,
        g: &Grant,
        record: &Value,
        raw: &[u8],
        terminal: &Value,
    ) -> io::Result<()> {
        let number = |k: &str| {
            record[k]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(invalid)
        };
        let object = number("object")?;
        let index = number("index")?;
        check(
            record["remaining"] == remaining(g, object, index)?
                && terminal["success"] == false
                && record["at"]
                    .as_u64()
                    .is_some_and(|at| at >= g.issued.saturating_sub(5) && at < g.deadline),
        )?;
        if record["interrupted"] == false {
            return check(
                terminal["stage"] == "renewal_boundary"
                    && terminal["io_kind"] == "ConnectionAborted",
            );
        }
        let part = &terminal["in_flight"];
        check(
            record["interrupted"] == true
                && (3..supervisor::MAX_LEGS).contains(&self.leg)
                && object == 2
                && index + 1 < g.layout[2].parts.len()
                && part["object"] == object
                && part["index"] == index
                && required(self.d, INTERRUPTED)? == raw
                && matches!(
                    terminal["stage"].as_str(),
                    Some(
                        "data" | "data_ack" | "read_data" | "send_ack" | "echo_wait" | "echo_write"
                    )
                )
                && matches!(
                    terminal["io_kind"].as_str(),
                    Some(
                        "TimedOut"
                            | "WouldBlock"
                            | "UnexpectedEof"
                            | "ConnectionReset"
                            | "ConnectionAborted"
                            | "BrokenPipe"
                    )
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn read_guard_includes_observed_part_time() {
        assert!(insufficient(30, 524288, 80000, 32_000_000));
        assert!(insufficient(37, 524288, 80000, 32_000_000));
        assert!(!insufficient(38, 524288, 80000, 32_000_000));
        assert!(insufficient(14, 524288, 56000, 0));
        assert!(insufficient(35, 524288, 80000, 60_000_000));
        assert!(insufficient(1, u64::MAX, 0, 0));
    }
    #[test]
    fn only_a_transport_error_inside_a_body_can_checkpoint() {
        use io::ErrorKind::*;
        for (kind, phase) in [
            (TimedOut, "data_ack"),
            (WouldBlock, "echo_wait"),
            (UnexpectedEof, "echo_wait"),
        ] {
            assert!(body_error(kind, phase));
        }
        for phase in [
            "store",
            "expired",
            "receipt",
            "ack",
            "grant",
            "local_authority",
            "verify_object",
            "renewal_negotiation",
            "pull",
            "clock_uncertain",
        ] {
            assert!(!body_error(TimedOut, phase));
        }
        for kind in [InvalidData, PermissionDenied, InvalidInput, Other] {
            assert!(!body_error(kind, "data_ack"));
        }
    }

    #[test]
    #[cfg(feature = "lab-engine")]
    #[ignore = "requires local signed v2.1 timeout records, never sent to CI"]
    fn interrupted_weight_witness_is_single_use_and_conflict_closed() {
        let path = PathBuf::from(std::env::var_os("KVALAH_ENGINE02_INTERRUPTED").unwrap());
        assert!(path.is_absolute());
        let scratch = tempfile::tempdir().unwrap();
        let d = Directory::open(scratch.path()).unwrap();
        // Copy only the authenticated lab records necessary for offline replay.
        // Never open a socket, copy credentials, or enroll the replay.
        for key in ["leg-3-grant.json", "leg-4-grant.json", "leg-4-opening.json"] {
            d.create(key, &std::fs::read(path.join(key)).unwrap())
                .unwrap();
        }
        let raw = std::fs::read(path.join("engine02.json")).unwrap();
        let Profile::Delivery { registration } = serde_json::from_slice(&raw).unwrap() else {
            panic!()
        };
        let signed = std::fs::read(path.join("leg-4-grant.json")).unwrap();
        let g: Grant = serde_json::from_slice::<Signed>(&signed)
            .unwrap()
            .verify(registration.local(), false)
            .unwrap();
        let ctx = Context {
            shared: None,
            path: scratch.path(),
            d: &d,
            registration,
            pin: lab::digest(&raw),
            session: lab::Session {
                generation: g.generation,
                expires: g.deadline,
            },
            leg: g.leg,
            batch: g.round,
            trace: Trace::new().unwrap(),
        };
        let mut end: Value =
            serde_json::from_slice(&std::fs::read(path.join("leg-4-terminal.json")).unwrap())
                .unwrap();
        let pid = end["pid"].as_u64().unwrap() as u32;
        let checkpoint: Value =
            serde_json::from_slice(&std::fs::read(path.join("leg-3-renew.json")).unwrap()).unwrap();
        let index = checkpoint["index"].as_u64().unwrap() as usize;
        assert!(end["io_kind"] == "TimedOut" && end["stage"] == "data_ack");
        assert!(ctx.witness(pid, false).is_err());
        let marker = json!({"at":end["at"],"pid":pid,"grant":lab::digest(&signed),"batch":g.round,
            "object":2,"index":index,"deadline":g.deadline,"remaining":remaining(&g,2,index).unwrap(),
            "interrupted":true});
        assert!(remaining(&g, 2, g.layout[2].parts.len()).is_err());
        assert!(remaining(&g, usize::MAX, 0).is_err());
        assert!(
            ctx.check_renewal(&g, &marker, &encode(&marker).unwrap(), &end)
                .is_err()
        );
        // Replay the new local marker using the observed timeout and boundary.
        // No byte count is inferred for the lost part.
        end["in_flight"] = json!({"object":2,"index":index});
        ctx.save("terminal.json", &end).unwrap();
        ctx.save("renew.json", &marker).unwrap();
        assert!(ctx.witness(pid, false).is_err());
        d.create(INTERRUPTED, &encode(&marker).unwrap()).unwrap();
        assert!(d.create(INTERRUPTED, &encode(&marker).unwrap()).is_err());
        assert_eq!(ctx.witness(pid, false).unwrap().0, "renew");
        assert!(ctx.witness(pid, true).is_err());
        assert!(ctx.witness(pid.wrapping_add(1), false).is_err());
        let mut bad = marker.clone();
        bad["remaining"] = json!(0);
        assert!(
            ctx.check_renewal(&g, &bad, &encode(&bad).unwrap(), &end)
                .is_err()
        );
        ctx.save("break.json", &checkpoint).unwrap();
        assert!(ctx.witness(pid, false).is_err());
    }
}
