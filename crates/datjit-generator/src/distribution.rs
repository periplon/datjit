//! Panic-free statistical distributions with safe parameter fallbacks and weighted sampling.

use datjit_core::model::decorator::Distribution;
use rand::Rng;
use rand_distr::Distribution as RandDistribution;

/// Sample a weighted index from `weights` without panicking on empty slices or
/// non-positive/non-finite weights.
pub fn sample_weighted_index(weights: &[f64], rng: &mut impl Rng) -> usize {
    if weights.is_empty() {
        return 0;
    }
    let total: f64 = weights
        .iter()
        .copied()
        .filter(|w| w.is_finite() && *w > 0.0)
        .sum();
    if !total.is_finite() || total <= 0.0 {
        return rng.gen_range(0..weights.len());
    }
    let roll = rng.gen_range(0.0..total);
    let weights = weights.iter().copied().enumerate();
    scan(weights.filter(|(_, w)| w.is_finite() && *w > 0.0), roll)
}

/// The index in whose share of the total `roll` lies. All `weights` are positive.
fn scan(weights: impl Iterator<Item = (usize, f64)>, mut roll: f64) -> usize {
    let mut last_positive = 0usize;
    for (i, w) in weights {
        last_positive = i;
        if roll < w {
            return i;
        }
        roll -= w;
    }
    last_positive
}

/// Weights prepared for many draws, each of which gives what [`sample_weighted_index`] would.
#[derive(Debug, Clone)]
pub struct WeightedIndex {
    /// The indices with a positive weight, in ascending order.
    positive: Vec<(usize, f64)>,
    /// Sums of the weights up to and including each of `positive`.
    sums: Vec<f64>,
    /// The number of indices.
    len: usize,
}

impl WeightedIndex {
    /// Prepare `weights`, given with their indices in ascending order. The other indices below
    /// `len` have no weight.
    pub fn new(weights: impl IntoIterator<Item = (usize, f64)>, len: usize) -> Self {
        let positive: Vec<(usize, f64)> = weights
            .into_iter()
            .filter(|(_, w)| w.is_finite() && *w > 0.0)
            .collect();
        let mut total = 0.0;
        let sums = positive
            .iter()
            .map(|(_, w)| {
                total += w;
                total
            })
            .collect();
        Self {
            positive,
            sums,
            len,
        }
    }

    /// The weight of `idx`, or the same for every index if none has a usable one.
    pub fn weight(&self, idx: usize) -> f64 {
        if !self.sums.last().is_some_and(|total| total.is_finite()) {
            return 1.0;
        }
        let at = self.positive.binary_search_by_key(&idx, |(idx, _)| *idx);
        at.map_or(0.0, |at| self.positive[at].1)
    }

    pub fn sample(&self, rng: &mut impl Rng) -> usize {
        if self.len == 0 {
            return 0;
        }
        let total = match self.sums.last() {
            Some(&total) if total.is_finite() => total,
            _ => return rng.gen_range(0..self.len),
        };
        let roll = rng.gen_range(0.0..total);
        // The scan subtracts weights from `roll`, which rounds differently from the sums. Both
        // are off by less than half of `margin`, so further away from a sum they agree.
        let margin = total * f64::EPSILON * 4.0 * self.sums.len() as f64;
        let at = self.sums.partition_point(|&sum| sum <= roll);
        let is_clear = at < self.sums.len()
            && self.sums[at] - roll > margin
            && (at == 0 || roll - self.sums[at - 1] > margin);
        if is_clear {
            self.positive[at].0
        } else {
            scan(self.positive.iter().copied(), roll)
        }
    }
}

/// Draws tried before an out-of-interval sample is moved into the interval.
const MAX_DRAWS: usize = 100;

/// Sample a number from `dist`.
///
/// `range` is the two-sided interval declared by the user; `uniform`, the auto-fitted
/// `lognormal` and `zipf` take their shape from it. Samples outside `accept` are drawn
/// again up to `MAX_DRAWS` times and only then clamped, so values do not pile up at the
/// ends. Invalid parameters fall back to safe defaults rather than panicking.
///
/// Returns `None` for the discrete `Categorical` and `Weighted` shapes.
pub fn sample_distribution(
    dist: &Distribution,
    range: Option<(f64, f64)>,
    accept: (f64, f64),
    rng: &mut impl Rng,
) -> Option<f64> {
    if let Distribution::Uniform = dist {
        let (lo, hi) = range.unwrap_or((0.0, 1000.0));
        return Some(if !lo.is_finite() || !hi.is_finite() {
            0.0
        } else if hi <= lo || !(hi - lo).is_finite() {
            lo
        } else {
            rng.gen_range(lo..=hi)
        });
    }

    let (lo, hi) = accept;
    let mut raw = draw(dist, range, rng)?;
    for _ in 1..MAX_DRAWS {
        if lo > hi || (lo..=hi).contains(&raw) {
            return Some(raw);
        }
        raw = draw(dist, range, rng)?;
    }
    if (lo..=hi).contains(&raw) {
        return Some(raw);
    }
    // A decaying shape that starts at zero cannot reach a high interval: start it there.
    if matches!(
        dist,
        Distribution::Exponential { .. } | Distribution::Geometric { .. }
    ) && lo + raw <= hi
    {
        return Some(lo + raw);
    }
    Some(raw.clamp(lo, hi))
}

fn draw(dist: &Distribution, range: Option<(f64, f64)>, rng: &mut impl Rng) -> Option<f64> {
    Some(match dist {
        Distribution::Normal { mu, sigma } => {
            let m = if mu.is_finite() { *mu } else { 0.0 };
            let s = if sigma.is_finite() && *sigma >= 0.0 {
                *sigma
            } else {
                1.0
            };
            rand_distr::Normal::new(m, s)
                .map(|d| d.sample(rng))
                .unwrap_or(m)
        }
        Distribution::LogNormal { mu, sigma } => {
            let mut m = if mu.is_finite() { *mu } else { 0.0 };
            let mut s = if sigma.is_finite() && *sigma > 0.0 {
                *sigma
            } else {
                1.0
            };
            // Auto-fit LogNormal when default (mu=0, sigma=1) and a positive range is given
            // so ±3σ spans [max(lo, 1), hi].
            if m == 0.0 && s == 1.0 {
                if let Some((range_lo, range_hi)) = range {
                    if range_lo.is_finite() && range_hi.is_finite() && range_hi > range_lo {
                        let lo = range_lo.max(1.0);
                        if range_hi > lo {
                            m = (lo.ln() + range_hi.ln()) / 2.0;
                            s = ((range_hi.ln() - lo.ln()) / 6.0).max(1e-6);
                        }
                    }
                }
            }
            rand_distr::LogNormal::new(m, s)
                .map(|d| d.sample(rng))
                .unwrap_or_else(|_| m.exp())
        }
        Distribution::Exponential { lambda } => {
            let l = if lambda.is_finite() && *lambda > 0.0 {
                *lambda
            } else {
                1.0
            };
            rand_distr::Exp::new(l)
                .map(|d| d.sample(rng))
                .unwrap_or(1.0 / l)
        }
        Distribution::Geometric { p } => {
            let prob = if p.is_finite() && *p > 0.0 && *p < 1.0 {
                *p
            } else {
                0.5
            };
            rand_distr::Geometric::new(prob)
                .map(|d| d.sample(rng) as f64)
                .unwrap_or(0.0)
        }
        Distribution::Zipf { s, n } => {
            let exponent = if s.is_finite() && *s > 0.0 { *s } else { 1.5 };
            let whole_steps = range
                .filter(|(lo, hi)| lo.is_finite() && hi.is_finite() && lo <= hi)
                .map(|(lo, hi)| (hi - lo).floor() as u64 + 1);
            let elements = n.filter(|&v| v >= 1).or(whole_steps).unwrap_or(1000);
            // Rank 1, the most frequent, is the lower bound.
            let first = whole_steps.and(range).map_or(1.0, |(lo, _)| lo);
            rand_distr::Zipf::new(elements, exponent)
                .map(|d| first + d.sample(rng) - 1.0)
                .unwrap_or(first)
        }
        Distribution::Bimodal { peaks } => {
            let (p1, p2) = *peaks;
            let a = if p1.is_finite() { p1 } else { 0.0 };
            let b = if p2.is_finite() { p2 } else { 1.0 };
            let spread = ((b - a).abs() / 6.0).max(0.1);
            let peak = if rng.gen_bool(0.5) { a } else { b };
            rand_distr::Normal::new(peak, spread)
                .map(|d| d.sample(rng))
                .unwrap_or(peak)
        }
        Distribution::Uniform | Distribution::Categorical(_) | Distribution::Weighted(_) => {
            return None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeededRng;

    fn rng() -> SeededRng {
        SeededRng::new(42)
    }

    fn sample(dist: &Distribution, range: Option<(f64, f64)>, rng: &mut SeededRng) -> f64 {
        sample_distribution(dist, range, range.unwrap_or((f64::MIN, f64::MAX)), rng).unwrap()
    }

    #[test]
    fn test_uniform_default_and_custom_range() {
        let mut r = rng();
        for _ in 0..100 {
            let v = sample(&Distribution::Uniform, None, &mut r);
            assert!((0.0..=1000.0).contains(&v));
            let v2 = sample(&Distribution::Uniform, Some((10.0, 20.0)), &mut r);
            assert!((10.0..=20.0).contains(&v2));
        }
    }

    #[test]
    fn test_normal_mean_stddev() {
        let mut r = rng();
        let n = 10_000;
        let mu = 100.0;
        let sigma = 15.0;
        let samples: Vec<f64> = (0..n)
            .map(|_| sample(&Distribution::Normal { mu, sigma }, None, &mut r))
            .collect();

        let mean = samples.iter().sum::<f64>() / n as f64;
        let variance = samples.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n as f64 - 1.0);
        let stddev = variance.sqrt();

        assert!((mean - mu).abs() < 1.5, "mean {mean} too far from {mu}");
        assert!(
            (stddev - sigma).abs() < 2.0,
            "stddev {stddev} too far from {sigma}"
        );
    }

    #[test]
    fn test_lognormal_explicit_and_range_autofit() {
        let mut r = rng();
        let n = 5_000;
        let mu = 2.0;
        let sigma = 0.5;
        let samples: Vec<f64> = (0..n)
            .map(|_| sample(&Distribution::LogNormal { mu, sigma }, None, &mut r))
            .collect();
        let mean = samples.iter().sum::<f64>() / n as f64;
        let expected_mean = (mu + sigma * sigma / 2.0).exp();
        assert!((mean - expected_mean).abs() < expected_mean * 0.1);

        // Auto-fit when mu=0, sigma=1 and range is provided
        let fitted: Vec<f64> = (0..500)
            .map(|_| {
                sample(
                    &Distribution::LogNormal {
                        mu: 0.0,
                        sigma: 1.0,
                    },
                    Some((10.0, 10_000.0)),
                    &mut r,
                )
            })
            .collect();
        let median_ish: f64 = fitted.iter().sum::<f64>() / fitted.len() as f64;
        assert!(
            fitted.iter().all(|v| (10.0..=10_000.0).contains(v)),
            "all fitted values must stay in range"
        );
        // Without auto-fit, LogNormal(0,1) has mean ~1.65 and would clamp almost everything to 10.0.
        assert!(
            median_ish > 50.0,
            "auto-fitted LogNormal mean {median_ish} should span range"
        );
    }

    #[test]
    fn test_exponential_geometric_zipf_bimodal() {
        let mut r = rng();
        let exp_samples: Vec<f64> = (0..5_000)
            .map(|_| sample(&Distribution::Exponential { lambda: 0.5 }, None, &mut r))
            .collect();
        let exp_mean = exp_samples.iter().sum::<f64>() / exp_samples.len() as f64;
        assert!((exp_mean - 2.0).abs() < 0.2);

        let g = sample(&Distribution::Geometric { p: 0.5 }, None, &mut r);
        assert!(g >= 0.0);

        for _ in 0..100 {
            let z = sample(
                &Distribution::Zipf {
                    s: 1.5,
                    n: Some(50),
                },
                None,
                &mut r,
            );
            assert!((1.0..=50.0).contains(&z));
        }

        let bimodal: Vec<f64> = (0..5_000)
            .map(|_| {
                sample(
                    &Distribution::Bimodal {
                        peaks: (20.0, 80.0),
                    },
                    None,
                    &mut r,
                )
            })
            .collect();
        assert!(bimodal.iter().filter(|v| (**v - 20.0).abs() < 15.0).count() > 1000);
        assert!(bimodal.iter().filter(|v| (**v - 80.0).abs() < 15.0).count() > 1000);
    }

    #[test]
    fn test_panic_free_on_invalid_parameters() {
        let mut r = rng();
        // Negative sigma, zero/negative lambda, out-of-bounds p, invalid Zipf, empty/zero weights, inverted range
        let bad_cases = vec![
            Distribution::Normal {
                mu: f64::NAN,
                sigma: -5.0,
            },
            Distribution::LogNormal {
                mu: 0.0,
                sigma: -1.0,
            },
            Distribution::Exponential { lambda: 0.0 },
            Distribution::Exponential { lambda: -2.0 },
            Distribution::Geometric { p: 0.0 },
            Distribution::Geometric { p: 1.0 },
            Distribution::Geometric { p: 2.5 },
            Distribution::Zipf { s: 0.5, n: Some(0) },
            Distribution::Zipf { s: 1.0, n: Some(1) },
            Distribution::Uniform,
        ];
        for dist in &bad_cases {
            let v = sample(dist, Some((100.0, 10.0)), &mut r);
            assert!(v.is_finite(), "non-finite sample for {dist:?}: {v}");
        }
        for weights in [vec![], vec![0.0, -1.0], vec![0.0]] {
            assert!(sample_weighted_index(&weights, &mut r) <= weights.len());
        }
    }

    #[test]
    fn test_categorical_and_weighted_proportions() {
        let mut r = rng();
        let probs = vec![50.0, 30.0, 20.0];
        let mut counts = [0usize; 3];
        for _ in 0..10_000 {
            let idx = sample_weighted_index(&probs, &mut r);
            counts[idx] += 1;
        }
        assert!((counts[0] as f64 / 10_000.0 - 0.50).abs() < 0.05);
        assert!((counts[1] as f64 / 10_000.0 - 0.30).abs() < 0.05);

        let weights = [70.0, 30.0];
        let mut wcounts = [0usize; 2];
        for _ in 0..10_000 {
            let idx = sample_weighted_index(&weights, &mut r);
            wcounts[idx] += 1;
        }
        assert!((wcounts[0] as f64 / 10_000.0 - 0.70).abs() < 0.05);
    }

    #[test]
    fn test_out_of_range_draws_do_not_pile_up_at_the_ends() {
        let mut r = rng();
        let normal = Distribution::Normal {
            mu: 100.0,
            sigma: 20.0,
        };
        let at_end = (0..2_000)
            .map(|_| sample(&normal, Some((0.0, 100.0)), &mut r))
            .filter(|v| *v == 100.0)
            .count();
        assert_eq!(at_end, 0);

        // Out of reach of every draw: shifted for a decaying shape, clamped otherwise.
        let exponential = Distribution::Exponential { lambda: 1.0 };
        let shifted = sample(&exponential, Some((500.0, 600.0)), &mut r);
        assert!(shifted > 500.0 && shifted < 600.0, "{shifted}");
        let far = Distribution::Normal {
            mu: 0.0,
            sigma: 1.0,
        };
        assert_eq!(sample(&far, Some((500.0, 600.0)), &mut r), 500.0);
    }

    #[test]
    fn test_zipf_accepts_small_exponents_and_follows_the_range() {
        let mut r = rng();
        let zipf = Distribution::Zipf { s: 1.0, n: None };
        let mut counts = [0usize; 5];
        for _ in 0..10_000 {
            counts[sample(&zipf, Some((10.0, 14.0)), &mut r) as usize - 10] += 1;
        }
        // Shares of 1/k over five ranks: 43.8%, 21.9%, 14.6%, 10.9%, 8.8%.
        assert!((4_100..4_700).contains(&counts[0]), "{counts:?}");
        assert!((700..1_050).contains(&counts[4]), "{counts:?}");
    }

    #[test]
    fn test_prepared_weights_give_the_draws_of_the_scan() {
        let mut shapes = SeededRng::new(3);
        let odd = [0.0, -1.0, f64::NAN, f64::INFINITY, 1e-300, 1e-15, 1e15];
        for len in [1, 2, 3, 10, 500, 5_000] {
            for odd_share in [0.0, 0.5, 1.0] {
                let weights: Vec<f64> = (0..len)
                    .map(|_| match shapes.gen_bool(odd_share) {
                        true => odd[shapes.gen_range(0..odd.len())],
                        false => shapes.gen_range(0.0..3.0),
                    })
                    .collect();
                let prepared = WeightedIndex::new(weights.iter().copied().enumerate(), len);
                let (mut a, mut b) = (SeededRng::new(9), SeededRng::new(9));
                for _ in 0..2_000 {
                    let expected = sample_weighted_index(&weights, &mut a);
                    assert_eq!(prepared.sample(&mut b), expected, "{weights:?}");
                }
                assert_eq!(a.gen::<u64>(), b.gen::<u64>());
            }
        }
    }
}
