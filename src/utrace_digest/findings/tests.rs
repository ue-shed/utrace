//! Each finding kind on synthetic aggregates, just above and just below its
//! thresholds. Needs no local captures.

use rustc_hash::FxHashMap;

use super::*;
use crate::utrace::LogVerbosity;
use crate::utrace_digest::annotations::{LogMessage, LogPointSpec};
use crate::utrace_digest::model::{RowMode, ThreadNameSource};
use crate::utrace_digest::regimes;
use crate::utrace_digest::scopes::{ScopeAggregator, Segments};
use crate::utrace_digest::tables::ReportContext;
use crate::utrace_digest::thread_role;
use crate::utrace_monotonic_timeline::CpuTimerRef;

/// One cycle per microsecond.
const FREQ: u64 = 1_000_000;
const MS: u64 = 1_000;
const GAME: u16 = 2;
const RENDER: u16 = 3;
const LOG_POINT: u64 = 1;

#[derive(Clone, Copy, Debug)]
enum Ev {
    Begin(u64, &'static str),
    End(u64),
}

struct Scenario {
    /// Frame durations in ms; frames are contiguous from cycle 0.
    frame_ms: Vec<u64>,
    /// First frame of each regime.
    regimes: Vec<usize>,
    threads: Vec<(u16, &'static str)>,
    /// Per thread, in cycle order.
    events: Vec<(u16, Ev)>,
    log_cycles: Vec<u64>,
}

impl Scenario {
    fn new(frame_ms: Vec<u64>, regimes: Vec<usize>) -> Self {
        Self {
            frame_ms,
            regimes,
            threads: vec![(GAME, "GameThread")],
            events: Vec::new(),
            log_cycles: Vec::new(),
        }
    }

    fn frames(&self) -> Vec<(u64, u64)> {
        let mut begin = 0;
        self.frame_ms
            .iter()
            .map(|ms| {
                let frame = (begin, begin + ms * MS);
                begin = frame.1;
                frame
            })
            .collect()
    }

    fn begin(&mut self, thread: u16, cycle: u64, name: &'static str) {
        self.events.push((thread, Ev::Begin(cycle, name)));
    }

    fn end(&mut self, thread: u16, cycle: u64) {
        self.events.push((thread, Ev::End(cycle)));
    }

    /// A scope `[start, end)` with no children.
    fn call(&mut self, thread: u16, start: u64, end: u64, name: &'static str) {
        self.begin(thread, start, name);
        self.end(thread, end);
    }

    /// `Tick` over every frame on `thread`, with `children(frame, begin)`
    /// emitted inside it.
    fn ticks(&mut self, thread: u16, mut children: impl FnMut(&mut Self, usize, u64)) {
        for (index, (begin, end)) in self.frames().into_iter().enumerate() {
            self.begin(thread, begin, "Tick");
            children(self, index, begin);
            self.end(thread, end);
        }
    }

    fn run(&self) -> FindingSection {
        let frames = self
            .frames()
            .into_iter()
            .map(|(begin, end)| GameFrame {
                begin,
                end,
                gpu_cycles: 0,
            })
            .collect::<Vec<_>>();
        let durations = frames.iter().map(|f| f.end - f.begin).collect::<Vec<_>>();
        let range = (0, frames.last().map_or(0, |frame| frame.end));
        let spans = self
            .regimes
            .iter()
            .enumerate()
            .map(|(index, first)| {
                let end = self.regimes.get(index + 1).copied().unwrap_or(frames.len());
                (*first, end - first)
            })
            .collect::<Vec<_>>();
        let mut bounds = vec![range.0];
        bounds.extend(
            self.regimes
                .iter()
                .skip(1)
                .map(|first| frames[*first].begin),
        );
        bounds.push(range.1);
        let tree_threads = self
            .threads
            .iter()
            .filter(|(_, name)| {
                matches!(
                    thread_role(name),
                    ThreadRole::Game | ThreadRole::Render | ThreadRole::Rhi
                )
            })
            .map(|(id, _)| *id)
            .collect();
        let mut aggregator = ScopeAggregator::new(
            Segments::new(bounds.clone()),
            tree_threads,
            FxHashMap::default(),
        );
        let outliers = plan_outliers(&durations, &spans, FREQ);
        aggregator.set_probes(
            outliers
                .probed
                .iter()
                .map(|frame| (frames[*frame].begin, frames[*frame].end))
                .collect(),
        );
        let mut specs = FxHashMap::<&str, u32>::default();
        for (_, event) in &self.events {
            if let Ev::Begin(_, name) = event {
                let next = u32::try_from(specs.len()).unwrap();
                let id = *specs.entry(name).or_insert(next);
                aggregator.register_spec(id, name);
            }
        }
        for (thread, event) in &self.events {
            match *event {
                Ev::Begin(cycle, name) => {
                    aggregator.begin(*thread, cycle, CpuTimerRef::Spec(specs[name]));
                }
                Ev::End(cycle) => aggregator.end(*thread, cycle),
            }
        }
        let aggregate = aggregator.finish();
        let labels = self
            .threads
            .iter()
            .map(|(id, name)| {
                (
                    *id,
                    ThreadLabel {
                        name: (*name).to_owned(),
                        role: thread_role(name),
                        source: ThreadNameSource::ThreadInfo,
                    },
                )
            })
            .collect::<FxHashMap<_, _>>();
        let ms = |cycles: u64| cycles as f64 * 1_000.0 / FREQ as f64;
        let regime_models = spans
            .iter()
            .enumerate()
            .map(|(index, &(first, count))| {
                let run = &durations[first..first + count];
                let jitter = regimes::jitter(run);
                Regime {
                    index,
                    first_frame: first,
                    frame_count: count,
                    start_cycle: bounds[index],
                    end_cycle: bounds[index + 1],
                    duration_ms: ms(bounds[index + 1] - bounds[index]),
                    frame_time: regimes::frame_stats(run, FREQ).unwrap(),
                    jitter,
                    variability: if regimes::is_variable(jitter) {
                        Variability::Variable
                    } else {
                        Variability::Steady
                    },
                    gpu_submitted_work_ms_per_frame: 0.0,
                }
            })
            .collect::<Vec<_>>();
        let segment_cycles = bounds
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect::<Vec<_>>();
        let segment_frames = spans.iter().map(|(_, count)| *count).collect::<Vec<_>>();
        let context = ReportContext {
            frequency: FREQ,
            top_rows: 10,
            rows: RowMode::Top,
            tree_min_share: 0.01,
            segment_frames: &segment_frames,
            segment_cycles: &segment_cycles,
            range_frames: frames.len(),
            range_cycles: range.1 - range.0,
            regimes: true,
        };
        let mut annotations = Annotations::default();
        annotations.log_points.insert(
            LOG_POINT,
            LogPointSpec {
                category: "LogTest".to_owned(),
                verbosity: LogVerbosity::Warning,
                format: "%s".to_owned(),
            },
        );
        annotations.log_messages = self
            .log_cycles
            .iter()
            .map(|cycle| LogMessage {
                cycle: *cycle,
                log_point: LOG_POINT,
                format_args: None,
            })
            .collect();
        // The same entry point the digest pass uses.
        from_pass(&DigestPass {
            range,
            frames: &frames,
            durations: &durations,
            regime_spans: &spans,
            regimes: &regime_models,
            aggregate: &aggregate,
            labels: &labels,
            context: &context,
            outliers: &outliers,
            annotations: &annotations,
        })
    }
}

fn of_kind(section: &FindingSection, kind: fn(&FindingDetail) -> bool) -> Vec<&Finding> {
    section
        .findings
        .iter()
        .filter(|finding| kind(&finding.detail))
        .collect()
}

fn regime_shift(slow_ms: u64, broadcast_ms: u64) -> FindingSection {
    let mut frame_ms = vec![100; 10];
    frame_ms.extend(vec![slow_ms; 10]);
    let mut scenario = Scenario::new(frame_ms, vec![0, 10]);
    scenario.ticks(GAME, |scenario, frame, begin| {
        if frame >= 10 {
            scenario.call(
                GAME,
                begin + 10 * MS,
                begin + (10 + broadcast_ms) * MS,
                "Broadcast",
            );
        }
    });
    scenario.run()
}

#[test]
fn regime_shift_attributes_the_step_and_adds_up() {
    let section = regime_shift(150, 50);
    let shifts = of_kind(&section, |d| matches!(d, FindingDetail::RegimeShift { .. }));
    assert_eq!(shifts.len(), 1);
    let finding = shifts[0];
    assert_eq!(finding.severity, Severity::High);
    let FindingDetail::RegimeShift {
        from_regime,
        to_regime,
        adjacent,
        comparison,
        ..
    } = &finding.detail
    else {
        unreachable!()
    };
    assert_eq!((*from_regime, *to_regime, *adjacent), (0, 1, true));
    let attribution = comparison.attribution.as_ref().unwrap();
    assert_eq!(attribution.thread, "GameThread");
    assert_eq!(attribution.frame_change_ms, 50.0);
    assert_eq!(attribution.scopes.len(), 1);
    assert_eq!(attribution.scopes[0].scope, "Broadcast");
    assert_eq!(attribution.scopes[0].change, ScopeChange::New);
    assert_eq!(attribution.scopes[0].self_delta_ms, 50.0);
    // Listed scopes plus the explicit remainder equal the frame-time change.
    let total = attribution.listed_ms
        + attribution.other_scopes_ms
        + attribution.untraced_ms
        + attribution.span_edge_ms;
    assert!(
        (total - attribution.frame_change_ms).abs() < 0.005,
        "{attribution:?}"
    );
    assert_eq!(finding.look.thread.as_deref(), Some("GameThread"));
    assert_eq!(finding.look.scopes, vec!["Broadcast".to_owned()]);
    assert_eq!(finding.look.regime, Some(1));
    assert!(
        finding.statement.contains("Broadcast +50.0 new"),
        "{}",
        finding.statement
    );
    assert!(
        finding
            .thresholds
            .iter()
            .any(|check| check.name == "material_min_fraction" && check.observed == 0.5)
    );
}

#[test]
fn regime_shift_needs_a_material_median_step() {
    // 5% is material, 4.9% is not (the comparison contract's rule).
    let fired = |slow_ms| {
        !of_kind(&regime_shift(slow_ms, 0), |d| {
            matches!(d, FindingDetail::RegimeShift { .. })
        })
        .is_empty()
    };
    assert!(fired(105));
    assert!(!fired(104));
    // Medium below 20% of the faster mean.
    let section = regime_shift(110, 10);
    let shifts = of_kind(&section, |d| matches!(d, FindingDetail::RegimeShift { .. }));
    assert_eq!(shifts[0].severity, Severity::Medium);
}

#[test]
fn regime_shift_skips_variable_regimes_between_steady_ones() {
    // Steady 100 ms, chaotic, steady 150 ms: one finding, 0 -> 2.
    let mut frame_ms = vec![100; 10];
    frame_ms.extend([300, 40, 900, 60, 500, 30, 1200, 80, 400, 50]);
    frame_ms.extend(vec![150; 10]);
    let mut scenario = Scenario::new(frame_ms, vec![0, 10, 20]);
    scenario.ticks(GAME, |_, _, _| {});
    let section = scenario.run();
    let shifts = of_kind(&section, |d| matches!(d, FindingDetail::RegimeShift { .. }));
    assert_eq!(shifts.len(), 1);
    assert!(matches!(
        shifts[0].detail,
        FindingDetail::RegimeShift {
            from_regime: 0,
            to_regime: 2,
            adjacent: false,
            ..
        }
    ));
}

fn dominant(big_ms: u64) -> FindingSection {
    let mut scenario = Scenario::new(vec![100; 10], vec![0]);
    let rest = (100 - big_ms) as f64 / 5.0;
    scenario.ticks(GAME, |scenario, _, begin| {
        scenario.call(GAME, begin, begin + big_ms * MS, "Big");
        let mut at = begin + big_ms * MS;
        for name in ["A", "B", "C", "D", "E"] {
            let end = at + (rest * MS as f64) as u64;
            scenario.call(GAME, at, end, name);
            at = end;
        }
    });
    scenario.run()
}

#[test]
fn dominant_scope_fires_at_its_share_threshold() {
    let section = dominant(20);
    let hits = of_kind(&section, |d| {
        matches!(d, FindingDetail::DominantScope { .. })
    });
    assert_eq!(hits.len(), 1);
    let FindingDetail::DominantScope {
        scope,
        share_of_traced,
        self_ms,
        ..
    } = &hits[0].detail
    else {
        unreachable!()
    };
    assert_eq!(scope, "Big");
    assert_eq!(*share_of_traced, 0.2);
    assert_eq!(*self_ms, 20.0);
    assert_eq!(hits[0].severity, Severity::Medium);
    assert!(
        of_kind(&dominant(19), |d| matches!(
            d,
            FindingDetail::DominantScope { .. }
        ))
        .is_empty()
    );
    let high = dominant(30);
    assert_eq!(high.findings[0].severity, Severity::High);
}

fn recursion(depth: u64, outer_ms: u64) -> FindingSection {
    let mut scenario = Scenario::new(vec![100; 10], vec![0]);
    scenario.ticks(GAME, |scenario, frame, begin| {
        if frame == 0 {
            for level in 0..depth {
                scenario.begin(GAME, begin + level, "Recurse");
            }
            for level in (0..depth).rev() {
                scenario.end(GAME, begin + outer_ms * MS - level);
            }
        }
    });
    scenario.run()
}

#[test]
fn deep_recursion_needs_depth_and_time() {
    let is_recursion = |d: &FindingDetail| matches!(d, FindingDetail::DeepRecursion { .. });
    let section = recursion(16, 60);
    let hits = of_kind(&section, is_recursion);
    assert_eq!(hits.len(), 1);
    let FindingDetail::DeepRecursion {
        scope,
        depth,
        outermost_ms,
        start_cycle,
        end_cycle,
        ..
    } = &hits[0].detail
    else {
        unreachable!()
    };
    assert_eq!((scope.as_str(), *depth), ("Recurse", 16));
    assert_eq!(*outermost_ms, 60.0);
    assert_eq!((*start_cycle, *end_cycle), (0, 60 * MS));
    assert_eq!(hits[0].look.window, format!("0:{}", 60 * MS));
    assert_eq!(hits[0].severity, Severity::Medium);
    assert!(of_kind(&recursion(15, 60), is_recursion).is_empty());
    // 5% of the 100 ms median is the time floor.
    assert_eq!(of_kind(&recursion(16, 5), is_recursion).len(), 1);
    assert!(of_kind(&recursion(16, 4), is_recursion).is_empty());
    // At least a median frame long: high.
    assert_eq!(
        of_kind(&recursion(40, 100), is_recursion)[0].severity,
        Severity::High
    );
}

fn waiting(game_wait_ms: u64, render_wait_ms: Option<u64>) -> FindingSection {
    let mut scenario = Scenario::new(vec![100; 10], vec![0]);
    scenario.ticks(GAME, |scenario, _, begin| {
        if game_wait_ms > 0 {
            scenario.call(GAME, begin, begin + game_wait_ms * MS, "WaitForTasks");
        }
    });
    if let Some(render_wait_ms) = render_wait_ms {
        scenario.threads.push((RENDER, "RenderThread 0"));
        scenario.ticks(RENDER, |scenario, _, begin| {
            scenario.call(RENDER, begin, begin + render_wait_ms * MS, "WaitForTasks");
        });
    }
    scenario.run()
}

#[test]
fn waiting_fires_for_the_frame_thread_at_its_share_threshold() {
    let is_waiting = |d: &FindingDetail| matches!(d, FindingDetail::Waiting { .. });
    let section = waiting(40, None);
    let hits = of_kind(&section, is_waiting);
    assert_eq!(hits.len(), 1);
    let FindingDetail::Waiting {
        thread,
        waiting_share,
        frame_thread,
        saturated,
        top_waiting_scopes,
        ..
    } = &hits[0].detail
    else {
        unreachable!()
    };
    assert_eq!(thread, "GameThread");
    assert_eq!(*waiting_share, 0.4);
    assert!(*frame_thread);
    assert!(saturated.is_none());
    assert_eq!(top_waiting_scopes[0].name, "WaitForTasks");
    assert_eq!(hits[0].severity, Severity::Medium);
    assert!(hits[0].statement.contains("paced by something untraced"));
    assert!(of_kind(&waiting(39, None), is_waiting).is_empty());
}

#[test]
fn render_waiting_is_reported_only_beside_a_saturated_thread() {
    let is_waiting = |d: &FindingDetail| matches!(d, FindingDetail::Waiting { .. });
    // Game saturated, render waits half its time.
    let section = waiting(0, Some(50));
    let hits = of_kind(&section, is_waiting);
    assert_eq!(hits.len(), 1);
    let FindingDetail::Waiting {
        thread, saturated, ..
    } = &hits[0].detail
    else {
        unreachable!()
    };
    assert_eq!(thread, "RenderThread 0");
    assert_eq!(saturated.as_ref().unwrap().thread, "GameThread");
    assert_eq!(hits[0].severity, Severity::Low);
    // Game waiting too, so nothing is saturated: only the game thread.
    let section = waiting(45, Some(50));
    let threads = of_kind(&section, is_waiting)
        .iter()
        .map(|finding| finding.look.thread.clone().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(threads, vec!["GameThread".to_owned()]);
}

fn workers(threads: usize, job_ms: u64) -> FindingSection {
    let mut scenario = Scenario::new(vec![100; 10], vec![0]);
    scenario.ticks(GAME, |_, _, _| {});
    let names = [
        "Foreground Worker #0",
        "Foreground Worker #1",
        "Background Worker #0",
        "Background Worker #1",
    ];
    for (index, name) in names.iter().take(threads).enumerate() {
        scenario.threads.push((10 + index as u16, name));
    }
    for (begin, _) in scenario.frames() {
        scenario.call(10, begin, begin + job_ms * MS, "Job");
    }
    scenario.run()
}

#[test]
fn idle_workers_fire_beside_a_saturated_thread() {
    let is_idle = |d: &FindingDetail| matches!(d, FindingDetail::IdleWorkers { .. });
    let section = workers(4, 40);
    let hits = of_kind(&section, is_idle);
    assert_eq!(hits.len(), 1);
    let FindingDetail::IdleWorkers {
        regime,
        worker_threads,
        busy_cores,
        saturated,
        ..
    } = &hits[0].detail
    else {
        unreachable!()
    };
    assert_eq!(*regime, None, "the whole range qualifies");
    assert_eq!((*worker_threads, *busy_cores), (4, 0.4));
    assert_eq!(saturated.thread, "GameThread");
    assert!(of_kind(&workers(4, 41), is_idle).is_empty());
    assert!(of_kind(&workers(3, 0), is_idle).is_empty());
}

fn outlier(slow_ms: u64) -> FindingSection {
    let mut frame_ms = vec![100; 20];
    frame_ms[10] = slow_ms;
    let mut scenario = Scenario::new(frame_ms, vec![0]);
    scenario.ticks(GAME, |scenario, frame, begin| {
        if frame == 10 {
            scenario.call(GAME, begin + MS, begin + (slow_ms - 100) * MS, "Hitch");
        }
    });
    scenario.run()
}

#[test]
fn outlier_frames_are_listed_and_probed() {
    let is_outlier = |d: &FindingDetail| matches!(d, FindingDetail::OutlierFrames { .. });
    let section = outlier(200);
    let hits = of_kind(&section, is_outlier);
    assert_eq!(hits.len(), 1);
    let FindingDetail::OutlierFrames {
        outlier_frames,
        worst,
        probes,
        ..
    } = &hits[0].detail
    else {
        unreachable!()
    };
    assert_eq!(*outlier_frames, 1);
    assert_eq!((worst[0].frame, worst[0].ratio), (10, 2.0));
    assert_eq!(probes.len(), 1);
    let attribution = probes[0].comparison.attribution.as_ref().unwrap();
    assert_eq!(attribution.scopes[0].scope, "Hitch");
    assert_eq!(attribution.scopes[0].change, ScopeChange::New);
    // 1 of 20 frames is above the 1% share: medium.
    assert_eq!(hits[0].severity, Severity::Medium);
    assert_eq!(
        hits[0].look.window,
        format!("{}:{}", 1_000 * MS, 1_200 * MS)
    );
    assert!(of_kind(&outlier(199), is_outlier).is_empty());
}

#[test]
fn log_rate_threshold() {
    let logs = |count: u64| {
        let mut scenario = Scenario::new(vec![100; 10], vec![0]);
        scenario.ticks(GAME, |_, _, _| {});
        scenario.log_cycles = (0..count).map(|index| index * 9 * MS).collect();
        scenario.run()
    };
    let is_log = |d: &FindingDetail| matches!(d, FindingDetail::LogRepetition { .. });
    let section = logs(100);
    let hits = of_kind(&section, is_log);
    assert_eq!(hits.len(), 1);
    let FindingDetail::LogRepetition {
        count,
        per_second,
        multiple,
        ..
    } = &hits[0].detail
    else {
        unreachable!()
    };
    assert_eq!((*count, *per_second), (100, 100.0));
    assert!(multiple.is_none(), "one regime cannot establish a multiple");
    assert_eq!(hits[0].severity, Severity::Low);
    assert!(of_kind(&logs(99), is_log).is_empty());
}

fn log_multiple_scenario(extra_log: bool) -> FindingSection {
    // Three steady regimes; Spawn runs 2, 3, then 1 times per frame and the
    // log fires twice per Spawn call.
    let mut frame_ms = vec![100; 10];
    frame_ms.extend(vec![150; 10]);
    frame_ms.extend(vec![100; 10]);
    let mut scenario = Scenario::new(frame_ms, vec![0, 10, 20]);
    let mut logs = Vec::new();
    scenario.ticks(GAME, |scenario, frame, begin| {
        let spawns = match frame {
            0..10 => 2,
            10..20 => 3,
            _ => 1,
        };
        for index in 0..spawns {
            let start = begin + (1 + 10 * index) * MS;
            scenario.call(GAME, start, start + 5 * MS, "Spawn");
            logs.extend([start + MS, start + 2 * MS]);
        }
    });
    if extra_log {
        logs.push(scenario.frames()[25].0 + 50 * MS);
    }
    scenario.log_cycles = logs;
    scenario.run()
}

#[test]
fn log_multiples_must_hold_exactly_in_every_regime() {
    let is_log = |d: &FindingDetail| matches!(d, FindingDetail::LogRepetition { .. });
    let section = log_multiple_scenario(false);
    let hits = of_kind(&section, is_log);
    assert_eq!(hits.len(), 1);
    let FindingDetail::LogRepetition { multiple, .. } = &hits[0].detail else {
        unreachable!()
    };
    let multiple = multiple.as_ref().expect("an exact multiple");
    assert_eq!((multiple.factor, multiple.regimes), (2, 3));
    let MultipleOf::ScopeCalls { scopes, .. } = &multiple.of else {
        panic!("expected scope calls, got {:?}", multiple.of)
    };
    assert_eq!(scopes[0].scope, "Spawn");
    assert_eq!(scopes[0].thread, "GameThread");
    assert_eq!(hits[0].severity, Severity::Medium);
    assert_eq!(hits[0].look.scopes, vec!["Spawn".to_owned()]);
    // One message more in one regime: no multiple is claimed.
    let section = log_multiple_scenario(true);
    let FindingDetail::LogRepetition { multiple, .. } = &of_kind(&section, is_log)[0].detail else {
        unreachable!()
    };
    assert!(multiple.is_none());
}

#[test]
fn quiet_steady_capture_has_no_findings() {
    let mut scenario = Scenario::new(vec![100; 30], vec![0]);
    scenario.ticks(GAME, |scenario, _, begin| {
        for (index, name) in ["A", "B", "C", "D", "E", "F"].iter().enumerate() {
            let start = begin + index as u64 * 16 * MS;
            scenario.call(GAME, start, start + 16 * MS, name);
        }
    });
    let section = scenario.run();
    assert!(section.findings.is_empty(), "{:#?}", section.findings);
}

#[test]
fn findings_are_ordered_by_severity_then_score() {
    let section = regime_shift(150, 50);
    let order = section
        .findings
        .windows(2)
        .all(|pair| (pair[0].severity, pair[0].score_ms) >= (pair[1].severity, pair[1].score_ms));
    assert!(order);
}
