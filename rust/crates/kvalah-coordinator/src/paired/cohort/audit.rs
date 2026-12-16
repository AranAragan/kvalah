//! Independent, read-only replay of one A0 contribution. No use of Adam::step.
//! Reconstruct all three arrays. In addition to exact canonical FP32 digests,
//! check each element against an FP64 evaluation of the same transition.
use super::{ensure, hash, io, reject};
const N: usize = 4 * 896 * 8;
#[derive(Clone, Copy, Default)]
struct Cell {
    b: f32,
    m: f32,
    v: f32,
}
pub struct Chain {
    state: Vec<Cell>,
    cursor: u32,
}
pub struct Norms {
    pub before: f64,
    pub after: f64,
}
fn vector(bytes: &[u8], limit: f32) -> io::Result<Vec<f32>> {
    ensure(bytes.len() == 4 * N, "wrong FP32 size")?;
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|a| {
            let x = f32::from_le_bytes(*a);
            if x.abs() < limit {
                Ok(x)
            } else {
                Err(reject("invalid scalar"))
            }
        })
        .collect()
}
fn near(candidate: f32, oracle: f64) -> bool {
    (f64::from(candidate) - oracle).abs() <= 2e-7 + 2e-5 * oracle.abs()
}
impl Chain {
    pub fn start(parent: &[u8], expected: &str) -> io::Result<Self> {
        let state = vector(parent, 2.)?
            .into_iter()
            .map(|b| Cell {
                b,
                ..Cell::default()
            })
            .collect();
        ensure(hash(parent) == expected, "optimizer parent mismatch")?;
        Ok(Self { state, cursor: 0 })
    }
    /// A failed check cannot advance the accepted state.
    pub fn verify(
        &mut self,
        step: u32,
        raw: &[u8],
        child: &str,
        moments: [&str; 2],
    ) -> io::Result<Norms> {
        ensure(step == self.cursor + 1 && step <= 4, "optimizer sequence")?;
        let g = vector(raw, 1e15)?;
        let norm = g
            .iter()
            .fold(0., |sum, &v| sum + f64::from(v) * f64::from(v))
            .sqrt();
        ensure(norm.is_finite() && norm > 0., "empty gradient")?;
        let scale = norm.max(1.);
        let mut updated = Vec::with_capacity(N);
        let mut changed = false;
        let mut clipped_sq = 0.;
        let fix_m = 1. - 0.9f64.powi(step as i32);
        let fix_v = 1. - 0.999f64.powi(step as i32);
        for (prior, raw) in self.state.iter().zip(g) {
            let x = f64::from(raw) / scale;
            let m64 = 0.9 * f64::from(prior.m) + 0.1 * x;
            let v64 = 0.999 * f64::from(prior.v) + 0.001 * x * x;
            let b64 = f64::from(prior.b) - 0.004 * m64 / fix_m / ((v64 / fix_v).sqrt() + 1e-8);
            let u = raw / (scale as f32);
            clipped_sq += f64::from(u) * f64::from(u);
            let m = 0.1 * u + 0.9 * prior.m;
            let v = (0.001 * u) * u + 0.999 * prior.v;
            let b = prior.b - (0.004 * (m / fix_m as f32)) / ((v / fix_v as f32).sqrt() + 1e-8);
            ensure(
                b.abs() < 2. && v >= 0. && near(b, b64) && near(m, m64) && near(v, v64),
                "Adam independent precision",
            )?;
            changed |= b != prior.b;
            updated.push(Cell { b, m, v });
        }
        let after = clipped_sq.sqrt();
        ensure(
            changed && (after - norm.min(1.)).abs() <= 2e-7,
            "Adam clipping or unchanged update",
        )?;
        for (column, pin) in [child, moments[0], moments[1]].into_iter().enumerate() {
            let bytes = updated
                .iter()
                .flat_map(|x| [x.b, x.m, x.v][column].to_le_bytes())
                .collect::<Vec<_>>();
            ensure(hash(&bytes) == pin, "unverified optimizer value")?;
        }
        self.state = updated;
        self.cursor = step;
        Ok(Norms {
            before: norm,
            after,
        })
    }
}
