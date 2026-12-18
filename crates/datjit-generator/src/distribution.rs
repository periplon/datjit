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
    let mut roll = rng.gen_range(0.0..total);
    let mut last_positive = 0usize;
    for (i, &w) in weights.iter().enumerate() {
        if !w.is_finite() || w <= 0.0 {
            continue;
        }
        last_positive = i;
        if roll < w {
            return i;
        }
        roll -= w;
    }
    last_positive
}

/// Sample a single `f64` from the given distribution, optionally clamped to a range.
///
/// All invalid or degenerate parameters fall back safely rather than panicking.
pub fn sample_distribution(
    dist: &Distribution,
    range: Option<(f64, f64)>,
    rng: &mut impl Rng,
) -> f64 {
    let raw = match dist {
        Distribution::Uniform => {
            let (lo, hi) = range.unwrap_or((0.0, 1000.0));
            if !lo.is_finite() || !hi.is_finite() {
                0.0
            } else if hi <= lo || !(hi - lo).is_finite() {
                lo
            } else {
                rng.gen_range(lo..=hi)
            }
        }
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
            let exponent = if s.is_finite() && *s > 1.0 { *s } else { 1.5 };
            let elements = n.filter(|&v| v >= 2).unwrap_or(1000);
            rand_distr::Zipf::new(elements, exponent)
                .map(|d| d.sample(rng))
                .unwrap_or(1.0)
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
        Distribution::Categorical(probs) => return sample_weighted_index(probs, rng) as f64,
        Distribution::Weighted(entries) => {
            let weights: Vec<f64> = entries.iter().map(|(_, w)| *w).collect();
            return sample_weighted_index(&weights, rng) as f64;
        }
    };

    match dist {
        Distribution::Categorical(_) | Distribution::Weighted(_) | Distribution::Uniform => raw,
        _ => {
            if let Some((lo, hi)) = range {
                if lo.is_finite() && hi.is_finite() && lo <= hi {
                    raw.clamp(lo, hi)
                } else {
                    raw
                }
            } else {
                raw
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeededRng;

    fn rng() -> SeededRng {
        SeededRng::new(42)
    }

    #[test]
    fn test_uniform_default_and_custom_range() {
        let mut r = rng();
        for _ in 0..100 {
            let v = sample_distribution(&Distribution::Uniform, None, &mut r);
            assert!((0.0..=1000.0).contains(&v));
            let v2 = sample_distribution(&Distribution::Uniform, Some((10.0, 20.0)), &mut r);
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
            .map(|_| sample_distribution(&Distribution::Normal { mu, sigma }, None, &mut r))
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
            .map(|_| sample_distribution(&Distribution::LogNormal { mu, sigma }, None, &mut r))
            .collect();
        let mean = samples.iter().sum::<f64>() / n as f64;
        let expected_mean = (mu + sigma * sigma / 2.0).exp();
        assert!((mean - expected_mean).abs() < expected_mean * 0.1);

        // Auto-fit when mu=0, sigma=1 and range is provided
        let fitted: Vec<f64> = (0..500)
            .map(|_| {
                sample_distribution(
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
            .map(|_| sample_distribution(&Distribution::Exponential { lambda: 0.5 }, None, &mut r))
            .collect();
        let exp_mean = exp_samples.iter().sum::<f64>() / exp_samples.len() as f64;
        assert!((exp_mean - 2.0).abs() < 0.2);

        let g = sample_distribution(&Distribution::Geometric { p: 0.5 }, None, &mut r);
        assert!(g >= 0.0);

        for _ in 0..100 {
            let z = sample_distribution(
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
                sample_distribution(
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
            Distribution::Categorical(vec![]),
            Distribution::Categorical(vec![0.0, -1.0]),
            Distribution::Weighted(vec![]),
            Distribution::Weighted(vec![("a".into(), 0.0)]),
            Distribution::Uniform,
        ];
        for dist in &bad_cases {
            let v = sample_distribution(dist, Some((100.0, 10.0)), &mut r);
            assert!(v.is_finite(), "non-finite sample for {dist:?}: {v}");
        }
    }

    #[test]
    fn test_categorical_and_weighted_proportions() {
        let mut r = rng();
        let probs = vec![50.0, 30.0, 20.0];
        let mut counts = [0usize; 3];
        for _ in 0..10_000 {
            let idx = sample_distribution(&Distribution::Categorical(probs.clone()), None, &mut r)
                as usize;
            counts[idx] += 1;
        }
        assert!((counts[0] as f64 / 10_000.0 - 0.50).abs() < 0.05);
        assert!((counts[1] as f64 / 10_000.0 - 0.30).abs() < 0.05);

        let entries = vec![("high".to_string(), 70.0), ("low".to_string(), 30.0)];
        let mut wcounts = [0usize; 2];
        for _ in 0..10_000 {
            let idx = sample_distribution(&Distribution::Weighted(entries.clone()), None, &mut r)
                as usize;
            wcounts[idx] += 1;
        }
        assert!((wcounts[0] as f64 / 10_000.0 - 0.70).abs() < 0.05);
    }
}
