//! Frame-time statistics and regime (change-point) detection.
//!
//! Method, kept deliberately simple and deterministic:
//!
//! 1. Work on `y = ln(frame time)`, so a step from 100 to 110 ms weighs the
//!    same as one from 600 to 660 ms. Values are fixed-point integers, so the
//!    result never depends on float summation order.
//! 2. Track two series: the level `y` and the roughness
//!    `r[i] = |y[i] - y[i-1]|`. A chaotic stretch can share its median with a
//!    steady one; it differs in roughness.
//! 3. Cost of a segment is the sum of absolute deviations from the median, in
//!    both series (a piecewise-constant L1 fit). A single outlier costs the
//!    same whichever segment holds it (one level value, two roughness values
//!    that never become a median of `min_len` frames), so isolating it never
//!    lowers the cost: one bad frame cannot create a regime. Regimes also need
//!    `MIN_REGIME_FRAMES` frames, so a short burst cannot either.
//! 4. Binary segmentation: repeatedly split the segment whose best split
//!    lowers the cost the most beyond its own penalty. A split must lower the
//!    cost by more than `PENALTY_SIGMAS * sigma * sqrt(len)`, where `sigma` is
//!    the segment's robust frame-to-frame noise (median roughness / 0.954,
//!    floored at 2%), so noisy stretches need a much larger change to split
//!    than steady ones. The two sides must also differ materially: median
//!    level by at least 5%, or median roughness by at least 0.1 (ten points
//!    of relative jitter).
//! 5. Stop at `max_regimes`; report whether a further split was refused.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use super::model::FrameStats;

/// Minimum frames in any regime. A burst of up to three bad frames gives at
/// most four large roughness values, too few to move the median of eight.
pub(super) const MIN_REGIME_FRAMES: usize = 8;
/// Required cost reduction, in noise-sigmas times sqrt(segment length).
const PENALTY_SIGMAS: f64 = 3.0;
/// Noise floor in ln units (about 2% jitter).
const MIN_SIGMA: f64 = 0.02;
/// Minimum median step between neighbouring regimes, in ln units (~5%).
const MIN_STEP: f64 = 0.048_790_164;
/// Minimum median roughness step between neighbouring regimes, in ln units.
const MIN_ROUGHNESS_STEP: f64 = 0.1;
/// Successive-difference sigma above which a regime is reported as variable.
const VARIABLE_JITTER: f64 = 0.2;
const FIXED_POINT: f64 = 1_000_000.0;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct RegimeSplit {
    /// First frame index of each regime, ascending, starting at 0.
    pub(super) starts: Vec<usize>,
    pub(super) capped: bool,
}

pub(super) fn detect_regimes(durations: &[u64], max_regimes: usize) -> RegimeSplit {
    if durations.is_empty() {
        return RegimeSplit {
            starts: Vec::new(),
            capped: false,
        };
    }
    let values = durations
        .iter()
        .map(|duration| fixed_ln(*duration))
        .collect::<Vec<_>>();
    let roughness = roughness(&values);
    let min_len = MIN_REGIME_FRAMES.max(durations.len().div_ceil(50));
    let max_regimes = max_regimes.max(1);
    let mut segments = vec![(0_usize, values.len())];
    let mut capped = false;
    loop {
        let mut best: Option<(usize, usize, f64)> = None;
        for (index, &(start, end)) in segments.iter().enumerate() {
            let Some((split, excess)) =
                best_split(&values[start..end], &roughness[start..end], min_len)
            else {
                continue;
            };
            if best.is_none_or(|(_, _, best_excess)| excess > best_excess) {
                best = Some((index, start + split, excess));
            }
        }
        let Some((index, split, _)) = best else {
            break;
        };
        if segments.len() >= max_regimes {
            capped = true;
            break;
        }
        let (start, end) = segments[index];
        segments[index] = (start, split);
        segments.insert(index + 1, (split, end));
    }
    RegimeSplit {
        starts: segments.into_iter().map(|(start, _)| start).collect(),
        capped,
    }
}

/// Best accepted split of one segment as (offset, cost reduction beyond the
/// penalty), or `None` when no split clears the penalty and the step rule.
fn best_split(values: &[i64], roughness: &[i64], min_len: usize) -> Option<(usize, f64)> {
    let len = values.len();
    if len < 2 * min_len {
        return None;
    }
    let (level_prefix, level_suffix) = split_costs(values);
    let (rough_prefix, rough_suffix) = split_costs(roughness);
    let whole = level_prefix[len] + rough_prefix[len];
    let mut best: Option<(usize, i64)> = None;
    for split in min_len..=len - min_len {
        let gain = whole
            - level_prefix[split]
            - level_suffix[split]
            - rough_prefix[split]
            - rough_suffix[split];
        if best.is_none_or(|(_, best_gain)| gain > best_gain) {
            best = Some((split, gain));
        }
    }
    let (split, gain) = best?;
    let gain = gain as f64 / FIXED_POINT;
    // The first roughness value crosses into the previous segment; skip it.
    let sigma = (median(&roughness[1..]) as f64 / FIXED_POINT / 0.954).max(MIN_SIGMA);
    let penalty = PENALTY_SIGMAS * sigma * (len as f64).sqrt();
    let step = |series: &[i64]| {
        (median(&series[..split]) - median(&series[split..])).abs() as f64 / FIXED_POINT
    };
    let material = step(values) >= MIN_STEP || step(roughness) >= MIN_ROUGHNESS_STEP;
    (gain > penalty && material).then_some((split, gain - penalty))
}

/// Prefix and suffix L1 costs: `prefix[k]` covers `[0, k)`, `suffix[k]`
/// covers `[k, len)`.
fn split_costs(values: &[i64]) -> (Vec<i64>, Vec<i64>) {
    let prefix = prefix_l1_costs(values.iter().copied());
    let mut suffix = prefix_l1_costs(values.iter().rev().copied());
    suffix.reverse();
    (prefix, suffix)
}

/// `|y[i] - y[i-1]|`, with the first value repeating the second.
fn roughness(values: &[i64]) -> Vec<i64> {
    let mut roughness = Vec::with_capacity(values.len());
    let first = values.get(1).map_or(0, |second| (second - values[0]).abs());
    roughness.push(first);
    roughness.extend(values.windows(2).map(|pair| (pair[1] - pair[0]).abs()));
    roughness
}

/// `costs[k]` is the L1 cost of the first `k` values around their median,
/// maintained with two heaps so the whole pass is O(n log n).
fn prefix_l1_costs(values: impl Iterator<Item = i64>) -> Vec<i64> {
    let mut low = BinaryHeap::<i64>::new();
    let mut high = BinaryHeap::<Reverse<i64>>::new();
    let (mut low_sum, mut high_sum) = (0_i64, 0_i64);
    let mut costs = vec![0];
    for value in values {
        if low.peek().is_none_or(|top| value <= *top) {
            low.push(value);
            low_sum += value;
        } else {
            high.push(Reverse(value));
            high_sum += value;
        }
        if low.len() > high.len() + 1 {
            let moved = low.pop().expect("low is non-empty");
            low_sum -= moved;
            high.push(Reverse(moved));
            high_sum += moved;
        } else if high.len() > low.len() {
            let Reverse(moved) = high.pop().expect("high is non-empty");
            high_sum -= moved;
            low.push(moved);
            low_sum += moved;
        }
        let median = *low.peek().expect("low holds the median");
        let cost = (median * low.len() as i64 - low_sum) + (high_sum - median * high.len() as i64);
        costs.push(cost);
    }
    costs
}

fn fixed_ln(duration: u64) -> i64 {
    ((duration.max(1) as f64).ln() * FIXED_POINT).round() as i64
}

fn median(values: &[i64]) -> i64 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[(sorted.len() - 1) / 2]
}

/// Robust jitter of a run of frame durations: median absolute successive
/// difference of ln(frame time), scaled to a Gaussian sigma.
pub(super) fn jitter(durations: &[u64]) -> f64 {
    if durations.len() < 2 {
        return 0.0;
    }
    let values = durations
        .iter()
        .map(|duration| fixed_ln(*duration))
        .collect::<Vec<_>>();
    median(&roughness(&values)[1..]) as f64 / FIXED_POINT / 0.954
}

pub(super) fn is_variable(jitter: f64) -> bool {
    jitter > VARIABLE_JITTER
}

/// Nearest-rank percentile of an ascending slice (`fraction` in 0..=1).
pub(super) fn nearest_rank(sorted: &[u64], fraction: f64) -> u64 {
    debug_assert!(!sorted.is_empty());
    let rank = (fraction * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

pub(super) fn frame_stats(durations: &[u64], frequency: u64) -> Option<FrameStats> {
    if durations.is_empty() {
        return None;
    }
    let to_ms = |cycles: u64| super::cycles_to_ms(cycles as f64, frequency);
    let mut sorted = durations.to_vec();
    sorted.sort_unstable();
    let total = sorted.iter().map(|value| u128::from(*value)).sum::<u128>();
    let mean_cycles = total as f64 / sorted.len() as f64;
    Some(FrameStats {
        count: sorted.len(),
        mean_ms: super::cycles_to_ms(mean_cycles, frequency),
        min_ms: to_ms(sorted[0]),
        p50_ms: to_ms(nearest_rank(&sorted, 0.50)),
        p95_ms: to_ms(nearest_rank(&sorted, 0.95)),
        p99_ms: to_ms(nearest_rank(&sorted, 0.99)),
        max_ms: to_ms(sorted[sorted.len() - 1]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg_noise(seed: &mut u64) -> f64 {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((*seed >> 33) as f64 / (1_u64 << 31) as f64) * 2.0 - 1.0
    }

    fn noisy(base: f64, relative: f64, count: usize, seed: &mut u64) -> Vec<u64> {
        (0..count)
            .map(|_| (base * (1.0 + relative * lcg_noise(seed))) as u64)
            .collect()
    }

    #[test]
    fn steady_series_is_one_regime() {
        let mut seed = 7;
        let series = noisy(1_450_000.0, 0.03, 120, &mut seed);
        assert_eq!(detect_regimes(&series, 6).starts, vec![0]);
    }

    #[test]
    fn step_change_splits_at_the_step() {
        let mut seed = 11;
        let mut series = noisy(1_450_000.0, 0.03, 40, &mut seed);
        series.extend(noisy(6_500_000.0, 0.03, 60, &mut seed));
        assert_eq!(detect_regimes(&series, 6).starts, vec![0, 40]);
    }

    #[test]
    fn single_outlier_does_not_split() {
        let mut series = vec![1_000_000_u64; 100];
        series[50] = 20_000_000;
        assert_eq!(detect_regimes(&series, 6).starts, vec![0]);
        let mut seed = 3;
        let mut noisy_series = noisy(1_000_000.0, 0.05, 100, &mut seed);
        noisy_series[10] = 30_000_000;
        noisy_series[70] = 15_000_000;
        assert_eq!(detect_regimes(&noisy_series, 6).starts, vec![0]);
    }

    #[test]
    fn noisy_series_is_not_over_split() {
        let mut seed = 99;
        let series = noisy(330_000.0, 0.25, 3_000, &mut seed);
        assert_eq!(detect_regimes(&series, 6).starts, vec![0]);
    }

    #[test]
    fn steady_chaotic_steady_finds_three_regimes() {
        let mut seed = 5;
        let mut series = noisy(1_450_000.0, 0.04, 30, &mut seed);
        // Chaotic: 0.3 to 2.3 seconds, no internal structure.
        series.extend((0..20).map(|_| (13_000_000.0 + 10_000_000.0 * lcg_noise(&mut seed)) as u64));
        series.extend(noisy(6_500_000.0, 0.03, 45, &mut seed));
        // A chaotic frame can land near the steady level, so the second
        // boundary may move by a frame or two.
        let starts = detect_regimes(&series, 6).starts;
        assert_eq!(starts.len(), 3, "{starts:?}");
        assert_eq!(starts[1], 30);
        assert!((48..=52).contains(&starts[2]), "{starts:?}");
    }

    #[test]
    fn regime_count_is_capped() {
        let mut series = Vec::new();
        // A staircase of eight 30% steps.
        for level in 0..8_i32 {
            series.extend(std::iter::repeat_n(
                (1_000_000.0 * 1.3_f64.powi(level)) as u64,
                20,
            ));
        }
        let split = detect_regimes(&series, 3);
        assert_eq!(split.starts.len(), 3);
        assert!(split.capped);
        let uncapped = detect_regimes(&series, 16);
        assert_eq!(uncapped.starts.len(), 8);
        assert!(!uncapped.capped);
    }

    #[test]
    fn empty_and_short_series() {
        assert!(detect_regimes(&[], 6).starts.is_empty());
        assert_eq!(detect_regimes(&[5, 500, 5], 6).starts, vec![0]);
    }

    #[test]
    fn prefix_costs_match_brute_force() {
        let values = [5_i64, 1, 9, 3, 3, 7, 2, 8];
        let costs = prefix_l1_costs(values.iter().copied());
        for k in 1..=values.len() {
            let m = median(&values[..k]);
            let brute = values[..k].iter().map(|v| (v - m).abs()).sum::<i64>();
            assert_eq!(costs[k], brute, "prefix {k}");
        }
    }

    #[test]
    fn nearest_rank_percentiles() {
        let sorted = (1..=100).collect::<Vec<u64>>();
        assert_eq!(nearest_rank(&sorted, 0.95), 95);
        assert_eq!(nearest_rank(&sorted, 0.5), 50);
        assert_eq!(nearest_rank(&[7], 0.99), 7);
    }
}
