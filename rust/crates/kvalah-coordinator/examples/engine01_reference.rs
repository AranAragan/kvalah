//! Independent test harness. Reads exactly one parent and four little-endian
//! gradient tensors, then emits B, m and v after every step. No GPU or Python.
use kvalah_coordinator::paired::engine01::adam::{Adam, BYTES, bytes};
use std::io::{self, Read, Write};

fn main() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut out = io::stdout().lock();
    let mut data = vec![0; BYTES];
    input.read_exact(&mut data)?;
    let parent = ring::digest::digest(&ring::digest::SHA256, &data)
        .as_ref()
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect::<String>();
    let mut a = Adam::new(&data, &parent)?;
    for step in 1..=4 {
        input.read_exact(&mut data)?;
        a.step(step, &data)?;
        let (b, m, v) = a.state();
        for x in [b, m, v] {
            out.write_all(&bytes(x))?;
        }
    }
    if input.read(&mut data[..1])? != 0 {
        return Err(io::Error::other("unexpected trailing bytes"));
    }
    out.flush()
}
