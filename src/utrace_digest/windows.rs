//! Choose the few frames worth keeping at full detail.
//!
//! Taking the N longest frames returns near-identical frames from one slow
//! regime, so selection is per regime instead: the frame nearest each
//! regime's median, plus the worst frame in range and the frame nearest the
//! range p95. Picks are de-duplicated by frame, and windows that overlap
//! (adjacent picks) are merged so the slicer never cuts the same span twice.

use super::regimes::nearest_rank;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PickReason {
    RegimeRepresentative { regime: usize, median: u64 },
    Worst,
    NearP95 { p95: u64 },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct FramePick {
    pub(super) frame: usize,
    pub(super) reasons: Vec<PickReason>,
}

/// `regimes` holds `(first_frame, frame_count)` and must tile `durations`.
pub(super) fn pick_frames(durations: &[u64], regimes: &[(usize, usize)]) -> Vec<FramePick> {
    let mut picks = Vec::<FramePick>::new();
    let mut add = |frame: usize, reason: PickReason| match picks
        .iter_mut()
        .find(|pick| pick.frame == frame)
    {
        Some(pick) => pick.reasons.push(reason),
        None => picks.push(FramePick {
            frame,
            reasons: vec![reason],
        }),
    };
    for (regime, &(first, count)) in regimes.iter().enumerate() {
        let Some(frames) = durations
            .get(first..first + count)
            .filter(|f| !f.is_empty())
        else {
            continue;
        };
        let mut sorted = frames.to_vec();
        sorted.sort_unstable();
        let median = nearest_rank(&sorted, 0.5);
        add(
            first + nearest_to(frames, median),
            PickReason::RegimeRepresentative { regime, median },
        );
    }
    if !durations.is_empty() {
        // Earliest frame wins ties so the result is deterministic.
        let worst = durations
            .iter()
            .enumerate()
            .max_by(|(left_index, left), (right_index, right)| {
                left.cmp(right).then(right_index.cmp(left_index))
            })
            .map(|(index, _)| index)
            .expect("durations is non-empty");
        add(worst, PickReason::Worst);
        let mut sorted = durations.to_vec();
        sorted.sort_unstable();
        let p95 = nearest_rank(&sorted, 0.95);
        add(nearest_to(durations, p95), PickReason::NearP95 { p95 });
    }
    picks.sort_by_key(|pick| pick.frame);
    picks
}

fn nearest_to(values: &[u64], target: u64) -> usize {
    values
        .iter()
        .enumerate()
        .min_by_key(|(index, value)| (value.abs_diff(target), *index))
        .map(|(index, _)| index)
        .expect("values is non-empty")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PickedWindow {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) includes_following_frame: bool,
    pub(super) picks: Vec<FramePick>,
}

/// Turn picks into half-open windows `[frame begin, following frame end)` via
/// `bounds`, merging windows that overlap. `bounds` returns the window end and
/// whether a following frame existed.
pub(super) fn windows_for(
    picks: Vec<FramePick>,
    bounds: impl Fn(usize) -> (u64, u64, bool),
) -> Vec<PickedWindow> {
    let mut windows = Vec::<PickedWindow>::new();
    for pick in picks {
        let (start, end, includes_following_frame) = bounds(pick.frame);
        match windows.last_mut() {
            Some(last) if start < last.end => {
                last.end = last.end.max(end);
                last.includes_following_frame &= includes_following_frame;
                last.picks.push(pick);
            }
            _ => windows.push(PickedWindow {
                start,
                end,
                includes_following_frame,
                picks: vec![pick],
            }),
        }
    }
    windows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_per_regime_not_just_the_longest_frames() {
        // Regime 0: fast and steady; regime 1: slow and steady with the ten
        // longest frames of the run.
        let mut durations = vec![100, 101, 99, 100, 102, 98, 100];
        durations.extend([650, 652, 648, 651, 653, 649, 650, 652, 651, 654]);
        let picks = pick_frames(&durations, &[(0, 7), (7, 10)]);
        let frames = picks.iter().map(|pick| pick.frame).collect::<Vec<_>>();
        assert!(frames.iter().any(|frame| *frame < 7), "{frames:?}");
        assert!(frames.iter().any(|frame| *frame >= 7), "{frames:?}");
        assert!(picks.len() <= 4);
    }

    #[test]
    fn worst_and_p95_are_deduplicated_with_representatives() {
        // Five frames: nearest-rank p95 is the max, so worst and p95 coincide.
        let durations = [10, 11, 12, 13, 50];
        let picks = pick_frames(&durations, &[(0, 5)]);
        assert_eq!(picks.len(), 2);
        assert_eq!(picks[0].frame, 2);
        assert_eq!(
            picks[0].reasons,
            vec![PickReason::RegimeRepresentative {
                regime: 0,
                median: 12
            }]
        );
        assert_eq!(picks[1].frame, 4);
        assert_eq!(
            picks[1].reasons,
            vec![PickReason::Worst, PickReason::NearP95 { p95: 50 }]
        );
    }

    #[test]
    fn ties_choose_the_earliest_frame() {
        let picks = pick_frames(&[5, 9, 9, 5], &[(0, 4)]);
        assert_eq!(
            picks.iter().map(|p| p.frame).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn overlapping_windows_merge_and_keep_every_reason() {
        let begins = [0_u64, 10, 20, 30, 40];
        let picks = vec![
            FramePick {
                frame: 1,
                reasons: vec![PickReason::Worst],
            },
            FramePick {
                frame: 2,
                reasons: vec![PickReason::NearP95 { p95: 9 }],
            },
            FramePick {
                frame: 4,
                reasons: vec![PickReason::RegimeRepresentative {
                    regime: 0,
                    median: 1,
                }],
            },
        ];
        let windows = windows_for(picks, |frame| {
            let following = begins.get(frame + 2).copied();
            (
                begins[frame],
                following.unwrap_or(begins[frame] + 10),
                frame + 1 < begins.len(),
            )
        });
        assert_eq!(windows.len(), 2);
        assert_eq!((windows[0].start, windows[0].end), (10, 40));
        assert_eq!(windows[0].picks.len(), 2);
        assert_eq!((windows[1].start, windows[1].end), (40, 50));
        assert!(!windows[1].includes_following_frame);
    }

    #[test]
    fn empty_range_picks_nothing() {
        assert!(pick_frames(&[], &[]).is_empty());
    }
}
