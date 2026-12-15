//! Batch allocation for a signed, frozen-parent round. The per-host monitor is
//! still the only authority for admission. Estimates cannot issue permits.
use super::*;
use std::collections::VecDeque;
use std::time::Duration;

#[derive(Clone, Copy, Debug)]
pub(super) struct Recipe {
    pub mode: char,
    pub k: u64,
    pub hosts: usize,
    pub apple_pair: bool,
    pub symbolic: bool,
    pub native: bool,
}
impl Recipe {
    pub fn parse(job: &Job, hosts: usize) -> io::Result<Self> {
        ensure((1..=3).contains(&hosts), "invalid host count")?;
        let symbolic = job.prompt == "ns-042";
        let mut recipe = Self {
            mode: 'B',
            k: 4,
            hosts,
            apple_pair: job.task == "engine01-2m",
            symbolic,
            native: job.engine01()
                && super::super::engine01::Plan::parse(job)?.algorithm
                    == super::super::engine01::Algorithm::RustAdam,
        };
        if let Some(s) = job.prompt.strip_prefix("perf-") {
            recipe.apple_pair = s.ends_with("-mac");
            let s = s.strip_suffix("-mac").unwrap_or(s);
            let (mode, k) = s
                .split_once('-')
                .ok_or_else(|| reject("performance recipe"))?;
            recipe.mode = mode.chars().next().ok_or_else(|| reject("mode"))?;
            recipe.k = k.parse().map_err(|_| reject("local steps"))?;
            ensure(
                mode.len() == 1
                    && (!recipe.apple_pair || hosts == 2)
                    && match recipe.mode {
                        'A' | 'P' => hosts == 1 && recipe.k == 4,
                        'B' => recipe.k == 4,
                        'C'..='F' | 'H' => hosts >= 2 && recipe.k == 4,
                        'G' => matches!(recipe.k, 4 | 8 | 12 | 24 | 48),
                        'I' => hosts >= 2 && recipe.k == 12,
                        _ => false,
                    },
                "invalid mode or local steps",
            )?;
        }
        Ok(recipe)
    }
    pub fn rounds(self) -> u64 {
        48 / self.k
    }
    pub fn mlx(self, index: usize) -> bool {
        index == 2 || index == 1 && self.apple_pair
    }
    pub fn independent(self) -> bool {
        matches!(self.mode, 'E' | 'F' | 'H' | 'I')
    }
    pub fn overlap(self) -> bool {
        matches!(self.mode, 'F' | 'H' | 'I')
    }
    pub fn variable(self) -> bool {
        matches!(self.mode, 'D'..='F' | 'H' | 'I')
    }
    pub fn auto(self) -> bool {
        matches!(self.mode, 'H' | 'I')
    }
    fn pilot(self) -> [u64; 3] {
        match (self.mode, self.hosts) {
            ('C', 3) => [8, 2, 2],
            ('C', 2) => [10, 2, 0],
            (_, 2) if self.variable() => [2 * self.k, self.k, 0],
            _ => [self.k; 3],
        }
    }
    pub fn validate(self, x: [u64; 3]) -> io::Result<()> {
        ensure(
            x.iter().all(|n| *n <= 48 && n % 2 == 0)
                && x.iter().sum::<u64>() == 3 * self.k
                && if self.variable() {
                    x[0] > 0
                        && x[self.hosts..].iter().all(|n| *n == 0)
                        && (self.auto() || x[..self.hosts].iter().all(|n| *n > 0))
                } else {
                    x == self.pilot()
                },
            "allocation outside enrolled recipe",
        )
    }
}
pub(super) fn indices(k: u64, counts: [u64; 3], s: usize, r: u64) -> io::Result<Vec<u64>> {
    ensure(
        matches!(k, 4 | 8 | 12 | 24 | 48)
            && r < 48 / k
            && s < 3
            && counts.iter().all(|x| *x <= 48)
            && counts.iter().sum::<u64>() == 3 * k,
        "indices",
    )?;
    let first = 8 * counts[..s].iter().sum::<u64>();
    Ok((first..first + counts[s] * 8)
        .map(|p| 24 * r * k + p / (8 * k) + 3 * (p % (8 * k)))
        .collect())
}

#[derive(Clone, Default)]
struct Profile {
    samples: VecDeque<f64>,
    cost: f64,
    overhead: f64,
    rest: f64,
    ready: Option<Instant>,
    seen: Option<Instant>,
    free: u64,
    ram: u64,
    remaining: u64,
    margin: u64,
    target: u64,
    outliers: usize,
    delayed: usize,
    total: usize,
}
fn median(series: &VecDeque<f64>) -> f64 {
    let mut v = series.iter().copied().collect::<Vec<_>>();
    v.sort_by(f64::total_cmp);
    v.get(v.len() / 2).copied().unwrap_or_default()
}
impl Profile {
    fn observe(&mut self, receipt: &Value, now: Instant) -> io::Result<()> {
        let steps = num(receipt, "step")?;
        let sample = &receipt["_sample"];
        let active = num(&sample["payload"], "active_ms")?;
        let rest = num(sample, "rest_ms")?;
        ensure(
            (1..=48).contains(&steps) && (1..=120000).contains(&active) && rest <= 1200000,
            "telemetry bounds",
        )?;
        let span = num(receipt, "service_us")? as f64 / 1000.;
        let times = &sample["stage_us"];
        let wait = (num_idx(times, 2)?.saturating_sub(num_idx(times, 1)?)) as f64 / 1000.;
        let observed = active as f64 / steps as f64;
        let transport = (span - wait - active as f64).max(0.);
        self.total += 1;
        if self.samples.is_empty()
            || self
                .seen
                .is_none_or(|t| now.saturating_duration_since(t) > Duration::from_secs(180))
        {
            self.samples.clear();
            self.cost = observed;
            self.overhead = transport;
        } else {
            let m = median(&self.samples);
            let robust = observed.clamp(m * 0.5, m * 2.);
            if robust != observed {
                self.outliers += 1
            }
            if span > wait + 1.6 * (self.cost * steps as f64 + self.overhead) {
                self.delayed += 1
            }
            self.cost = 0.65 * self.cost + 0.35 * robust;
            self.overhead = 0.75 * self.overhead + 0.25 * transport.min(3. * self.overhead + 20.);
        }
        if self.samples.len() == 7 {
            self.samples.pop_front();
        }
        self.samples.push_back(observed);
        self.free = num(sample, "free_bytes")?;
        self.ram = num(sample, "ram_available")?;
        let budget = &sample["budget"];
        self.remaining = num(budget, "wall_ms")?;
        self.target = num(budget, "gpu_target_pct")?;
        ensure(
            (1..=100).contains(&self.target),
            "invalid declared duty cycle",
        )?;
        self.margin = self
            .free
            .saturating_sub(num(budget, "memory_floor")?)
            .min(self.ram.saturating_sub(num(budget, "ram_floor")?));
        self.seen = Some(now);
        self.ready = Some(now + Duration::from_millis(rest));
        self.rest = rest as f64;
        Ok(())
    }
    fn wait(&self, now: Instant) -> f64 {
        self.ready.map_or(0., |t| {
            t.saturating_duration_since(now).as_secs_f64() * 1000.
        })
    }
    fn fresh(&self, now: Instant) -> bool {
        self.seen
            .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(180))
            && self.margin > 0
            && self.remaining_ms(now) > 0.
    }
    fn remaining_ms(&self, now: Instant) -> f64 {
        self.remaining as f64
            - self.seen.map_or(0., |t| {
                now.saturating_duration_since(t).as_secs_f64() * 1000.
            })
    }
    fn forecast(&self, n: u64, now: Instant, individual: bool) -> f64 {
        if n == 0 {
            return 0.;
        }
        let jitter = if self.total == 0 {
            0.
        } else {
            self.delayed as f64 / self.total as f64
        };
        self.cost * n as f64 * (1. + 0.25 * jitter)
            + self.overhead
            + if individual { self.wait(now) } else { 0. }
    }
    fn report(&self, now: Instant) -> Value {
        let med = median(&self.samples);
        let mad = median(&self.samples.iter().map(|x| (x - med).abs()).collect());
        json!({"warm":self.fresh(now),"median_ms":med,"mad_ms":mad,"ewma_ms":self.cost,"observations":self.total,
         "remaining_ms":self.remaining_ms(now).max(0.),"headroom_bytes":self.margin,
         "gpu_target_pct":self.target,"outliers":self.outliers,"slow":self.delayed,"ready_in_ms":self.wait(now),"rest_ms":self.rest,
         "service_overhead_ms":self.overhead,"free_bytes":self.free,"ram":self.ram,
         "rate":(self.cost>0.).then(||8000./self.cost),"effective":(self.cost>0.).then(||8000./(self.cost+self.overhead+self.wait(now)))})
    }
}
fn num_idx(v: &Value, i: usize) -> io::Result<u64> {
    v[i].as_u64()
        .ok_or_else(|| reject("missing stage measurements"))
}

#[derive(Default, Clone)]
pub(super) struct Scheduler {
    profiles: [Profile; 3],
    commit_ms: f64,
}
impl Scheduler {
    pub fn charge_commit(&mut self, ms: f64) {
        self.commit_ms += 0.25 * ms;
    }
    pub fn update(
        &mut self,
        parts: &[Value],
        start: Instant,
        n: usize,
        commit_ms: f64,
    ) -> io::Result<()> {
        for (i, p) in parts.iter().take(n).enumerate() {
            if p["skipped"] == true {
                continue;
            }
            let end = num(p, "returned_us")?;
            ensure(end < 600_000_000, "invalid local clock")?;
            self.profiles[i].observe(p, start + Duration::from_micros(end))?;
        }
        self.commit_ms = 0.75 * self.commit_ms + 0.25 * commit_ms;
        Ok(())
    }
    pub fn choose(&self, c: Recipe, now: Instant) -> io::Result<([u64; 3], Value)> {
        let mut selected = c.pilot();
        let mut best = [None::<(f64, [u64; 3])>; 8];
        if c.variable() && self.profiles[0].seen.is_some() {
            ensure(self.profiles[0].fresh(now), "expired coordinator profile")?;
            for a in 1..=3 * c.k {
                for b in 0..=3 * c.k - a {
                    let choice = [a, b, 3 * c.k - a - b];
                    if c.validate(choice).is_err() {
                        continue;
                    }
                    let mut critical = 0f64;
                    let mut mask = 0usize;

                    let mut eligible = true;
                    for (i, &n) in choice.iter().enumerate() {
                        if n == 0 {
                            continue;
                        }
                        let p = &self.profiles[i];
                        if !p.fresh(now)
                            || p.forecast(n, now, true) + self.commit_ms >= p.remaining_ms(now)
                        {
                            eligible = false;
                            break;
                        }
                        mask |= 1 << i;
                        critical = critical.max(p.forecast(n, now, c.independent()));
                    }
                    if !eligible {
                        continue;
                    }
                    let ms = critical + self.commit_ms;
                    if best[mask].is_none_or(|(v, _)| ms < v) {
                        best[mask] = Some((ms, choice))
                    }
                }
            }
            if let Some((_, x)) = best.iter().flatten().min_by(|a, b| a.0.total_cmp(&b.0)) {
                selected = *x
            } else {
                return Err(reject("no eligible schedule"));
            }
        }
        c.validate(selected)?;
        let profiles = self.profiles[..c.hosts]
            .iter()
            .map(|p| p.report(now))
            .collect::<Vec<_>>();
        Ok((
            selected,
            json!({"steps":selected,"k":c.k,"profiles":profiles,"predictions_ms_by_mask":best,"commit_ms":self.commit_ms}),
        ))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn recipe(mode: char, hosts: usize) -> Recipe {
        Recipe {
            mode,
            hosts,
            k: 4,
            apple_pair: false,
            symbolic: false,
            native: false,
        }
    }
    fn active(ms: u64, rest: u64) -> Value {
        json!({"service_us":ms*1000,"returned_us":ms*1000,"step":4,"_sample":{"budget":{"wall_ms":4000000,"ram_floor":2000000000,"memory_floor":1500000000,"gpu_target_pct":10},"stage_us":[0,0,0,ms*1000],"free_bytes":3000000000u64,"ram_available":4000000000u64,"payload":{"active_ms":ms},"rest_ms":rest}})
    }
    #[test]
    fn integer_clocks_and_participation() {
        let start = Instant::now();
        let mut s = Scheduler::default();
        let all = recipe('E', 3);
        assert!(all.validate([7, 4, 1]).is_err());
        let auto = recipe('H', 3);
        let p = [active(148, 1300), active(477, 4300), active(640, 5800)];
        assert_eq!(s.choose(all, start).unwrap().0, [4; 3]);
        s.update(&p, start, 3, 1.).unwrap();
        let (x, v) = s.choose(auto, start + Duration::from_secs(8)).unwrap();
        assert_eq!(x, [8, 2, 2]);
        for i in [1, 3, 5, 7] {
            assert!(!v["predictions_ms_by_mask"][i].is_null());
        }
        assert_eq!(
            s.choose(auto, start + Duration::from_secs(2)).unwrap().0,
            [12, 0, 0]
        );
        let bounded = s.choose(all, start + Duration::from_secs(2)).unwrap().0;
        assert!(bounded[1] > 0 && bounded[2] > 0);
        assert!(s.choose(all, start + Duration::from_secs(200)).is_err());
    }
    #[test]
    fn budget_exhaustion_and_no_memory_prohibit_a_new_assignment() {
        let now = Instant::now();
        let mut s = Scheduler::default();
        let a = active(160, 0);
        let mut b = active(160, 0);
        b["_sample"]["budget"]["wall_ms"] = json!(2);
        s.update(&[a.clone(), b], now, 2, 1.).unwrap();
        assert_eq!(s.choose(recipe('H', 2), now).unwrap().0, [12, 0, 0]);
        assert!(s.choose(recipe('E', 2), now).is_err());
        let mut stopped = a;
        stopped["_sample"]["free_bytes"] = json!(1);
        s.update(&[stopped], now, 1, 1.).unwrap();
        assert!(s.choose(recipe('H', 2), now).is_err());
    }
    #[test]
    fn long_tail_does_not_replace_calibration() {
        let t = Instant::now();
        let mut p = Profile::default();
        for _ in 0..5 {
            p.observe(&active(160, 1500), t).unwrap();
        }
        p.observe(&active(16000, 144000), t).unwrap();
        assert_eq!(p.outliers, 1);
        assert!(p.cost < 55.);
        assert_eq!(median(&p.samples), 40.);
        assert!(p.observe(&json!({"step":0}), t).is_err());
    }
    #[test]
    fn each_example_once_including_all_horizons() {
        for k in [4, 8, 12, 24, 48] {
            let mut order = vec![];
            for r in 0..48 / k {
                for s in 0..3 {
                    let v = indices(k, [k; 3], s, r).unwrap();
                    assert_eq!(
                        v,
                        (0..8 * k)
                            .map(|i| r * k * 24 + s as u64 + 3 * i)
                            .collect::<Vec<_>>()
                    );
                    order.extend(v);
                }
            }
            order.sort_unstable();
            assert_eq!(order, (0..1152).collect::<Vec<_>>());
        }
        for a in 1..=12 {
            for b in 0..=12 - a {
                let x = [a, b, 12 - a - b];
                let mut ids = vec![];
                for s in 0..3 {
                    ids.extend(indices(4, x, s, 0).unwrap());
                }
                ids.sort_unstable();
                assert_eq!(ids, (0..96).collect::<Vec<_>>());
            }
        }
    }
    #[test]
    fn enroll_only_bounded_recipes() {
        let mut j = Job {
            task: "cohort-2".into(),
            seed: 39017,
            experiment: "qualify".into(),
            generation: 1,
            prompt: "perf-D-4-mac".into(),
            limit: 1,
        };
        assert!(Recipe::parse(&j, 2).unwrap().mlx(1));
        for prompt in [
            "perf-D-0",
            "perf-X-4",
            "perf-A-4",
            "perf-H-48",
            "perf-C-8",
            "perf-B-4-other",
        ] {
            j.prompt = prompt.into();
            assert!(Recipe::parse(&j, 2).is_err());
        }
    }
}
