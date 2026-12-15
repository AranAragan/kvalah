//! CPU optimizer for the pinned four-step Qwen trajectory.
//! The only durable restart point is the last sealed parent. A failed exchange
//! drops the whole uncommitted state, including both moments and the cursor.
use super::super::{ensure, hash, io};

pub const ELEMENTS: usize = 4 * 896 * 8;
pub const BYTES: usize = ELEMENTS * 4;

pub struct Adam {
    b: Vec<f32>,
    m: Vec<f32>,
    v: Vec<f32>,
    cursor: u32,
}
fn tensor(bytes: &[u8], limit: f32) -> io::Result<Vec<f32>> {
    ensure(bytes.len() == BYTES, "invalid FP32 shape")?;
    let data: Vec<_> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|x| f32::from_le_bytes(*x))
        .collect();
    ensure(
        data.iter().all(|x| x.abs() < limit),
        "nonfinite or excessive FP32 magnitude",
    )?;
    Ok(data)
}
pub fn bytes(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}
impl Adam {
    pub fn new(parent: &[u8], expected: &str) -> io::Result<Self> {
        ensure(
            parent.len() == BYTES && hash(parent) == expected,
            "wrong parent",
        )?;
        Ok(Self {
            b: tensor(parent, 2.)?,
            m: vec![0.; ELEMENTS],
            v: vec![0.; ELEMENTS],
            cursor: 0,
        })
    }
    pub fn state(&self) -> (&[f32], &[f32], &[f32]) {
        (&self.b, &self.m, &self.v)
    }
    pub fn step(&mut self, step: u32, gradient: &[u8]) -> io::Result<()> {
        ensure(
            step == self.cursor + 1 && step <= 4,
            "replayed or skipped Adam step",
        )?;
        let grad = tensor(gradient, 1e15)?;
        let norm = grad
            .iter()
            .map(|x| f64::from(*x).powi(2))
            .sum::<f64>()
            .sqrt() as f32;
        ensure(norm.is_finite(), "gradient norm overflow")?;
        let scale = norm.max(1.);
        let dc1 = (1. - 0.9f64.powi(step as i32)) as f32;
        let dc2 = (1. - 0.999f64.powi(step as i32)) as f32;
        // Build new vectors before publication. Even a bad last coordinate
        // must leave the previous cursor and all three arrays intact.
        let (mut b, mut m, mut v) = (self.b.clone(), self.m.clone(), self.v.clone());
        for (((b, m), v), g) in b.iter_mut().zip(&mut m).zip(&mut v).zip(grad) {
            let g = g / scale;
            *m = 0.9 * *m + 0.1 * g;
            *v = 0.999 * *v + 0.001 * g * g;
            *b -= 0.004 * (*m / dc1) / ((*v / dc2).sqrt() + 1e-8);
            ensure(
                b.abs() < 2. && m.is_finite() && v.is_finite(),
                "invalid Adam result",
            )?;
        }
        *self = Self {
            b,
            m,
            v,
            cursor: step,
        };
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn start() -> Adam {
        let a = vec![0; BYTES];
        Adam::new(&a, &hash(&a)).unwrap()
    }
    #[test]
    fn cpu_only_clip_reset_and_restart() {
        let mut a = start();
        let mut g = vec![0f32; ELEMENTS];
        g[..2].copy_from_slice(&[3., 4.]);
        let g = bytes(&g);
        a.step(1, &g).unwrap();
        let (b, m, v) = a.state();
        assert!((f64::from(b[0]) + 0.004 * 0.6 / (0.6 + 1e-8)).abs() < 1e-9);
        assert!((m[0] - 0.06).abs() < 1e-8 && (v[1] - 0.00064).abs() < 1e-9);
        assert_eq!(b[2], 0.);
        assert!(a.step(1, &g).is_err() && a.step(3, &g).is_err());
        a.step(2, &g).unwrap();
        let mut restarted = start();
        for i in 1..=4 {
            restarted.step(i, &g).unwrap();
            if i > 2 {
                a.step(i, &g).unwrap();
            }
        }
        assert_eq!(a.state(), restarted.state());
        assert!(a.step(5, &g).is_err());
        let p = bytes(a.state().0);
        let reset = Adam::new(&p, &hash(&p)).unwrap();
        assert_eq!(reset.state().0, a.state().0);
        assert!(
            reset
                .state()
                .1
                .iter()
                .chain(reset.state().2)
                .all(|x| *x == 0.)
        );
    }
    #[test]
    fn bad_gradients_do_not_advance_cursor() {
        let mut a = start();
        assert!(Adam::new(&vec![0; BYTES], "").is_err());
        for n in [0, 1, BYTES - 1, BYTES + 1] {
            assert!(a.step(1, &vec![0; n]).is_err());
        }
        for x in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX, 1e15] {
            let mut g = vec![0.; ELEMENTS];
            g[ELEMENTS - 1] = x;
            assert!(a.step(1, &bytes(&g)).is_err());
        }
        a.step(1, &vec![0; BYTES]).unwrap();
        assert_eq!(a.state(), start().state());
    }
}
