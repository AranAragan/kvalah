//! Verify one receiver's original capture using an independent anchor.
use kvalah_memory_lab::{CAMPAIGN_PROOF_LIMIT, broker_evidence, receiver_evidence};
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

fn read(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "receiver input exceeds its bound",
        ));
    }
    Ok(bytes)
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let [mode, observations, certificate, seal, anchor] = args.as_slice()
        && mode == "--broker"
    {
        let verified = broker_evidence::verify(
            &read(Path::new(observations), 4096)?,
            &read(Path::new(certificate), 1024)?,
            &read(Path::new(seal), CAMPAIGN_PROOF_LIMIT as usize)?,
            &serde_json::from_slice(&read(Path::new(anchor), 8192)?)?,
        )?;
        serde_json::to_writer(io::stdout().lock(), &verified)?;
        println!();
        return Ok(());
    }
    if let [mode, record, certificate, pin] = args.as_slice()
        && mode == "--history"
    {
        let pin = pin.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "receiver certificate pin is not UTF-8",
            )
        })?;
        let signed = receiver_evidence::verify_pinned_fragment_read(
            &read(Path::new(certificate), 1024)?,
            &read(Path::new(record), 8192)?,
            pin,
        )?;
        serde_json::to_writer(io::stdout().lock(), &signed)?;
        println!();
        return Ok(());
    }
    let [observe, certificate, anchor] = args.as_slice() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected receiver-observations.ndjson, receiver.der and an independent anchor.json",
        ));
    };
    let report = receiver_evidence::verify(
        &read(Path::new(observe), 16 * 1024)?,
        &read(Path::new(certificate), 1024)?,
        &serde_json::from_slice(&read(Path::new(anchor), 128 * 1024)?)?,
    )?;
    serde_json::to_writer(io::stdout().lock(), &report)?;
    println!();
    Ok(())
}
