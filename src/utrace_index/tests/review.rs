//! Edge cases in windowed and lossy indexes raised in review of the v3 format.

use super::*;
use crate::utrace::GpuTimelineMemoryIndex;
use crate::utrace_progress::ProgressiveFrameTiming;

/// Thread 1: a long closed instance on a thread that is otherwise idle is
/// listed by ranged queries in the middle, while an unclosed scope on another
/// thread is dropped and adds no intervals.
#[test]
fn open_instance_after_the_threads_last_event_is_listed_from_postings() {
    let timeline = index_from_events(
        &[(1, "open")],
        &[
            (2, 10, Some(CpuTimerRef::Spec(1))),
            (2, 60, None),
            (3, 20, Some(CpuTimerRef::Spec(1))),
            (3, 50, None),
            // Never ends: dropped at finish.
            (4, 10, Some(CpuTimerRef::Spec(1))),
        ],
        b"open-after-last-event",
    );
    assert_eq!(timeline.unterminated_scopes_dropped(), 1);
    let paged = write(&timeline, Codec::Deflate);
    let rows = write_with(
        &timeline,
        BuildOptions {
            scope_row_cap: 1_000,
            ..BuildOptions::default()
        },
        None,
    );
    let (paged, rows) = (open(&paged), open(&rows));
    for range in [
        CycleRange::new(25, 35),
        CycleRange::new(5, 15),
        CycleRange::new(45, 50),
    ] {
        for thread_id in [None, Some(2)] {
            let query = InstanceQuery {
                scope: ScopeSelector::Name("open".into()),
                range: Some(range),
                thread_id,
                limit: 10,
                max_ancestors: 8,
            };
            let left = rows.instances(&query).unwrap();
            let right = paged.instances(&query).unwrap();
            assert!(
                left.instances
                    .iter()
                    .any(|instance| instance.thread_id == 2),
                "{range:?} {thread_id:?}"
            );
            assert_eq!(left.instances, right.instances, "{range:?} {thread_id:?}");
            assert_eq!(left.instance_count, right.instance_count);
            assert_eq!(left.total_duration_cycles, right.total_duration_cycles);
            let butterfly = ButterflyQuery {
                scope: ScopeSelector::Name("open".into()),
                range: Some(range),
                thread_id,
                limit: 10,
            };
            let left = rows.butterfly(&butterfly).unwrap();
            let right = paged.butterfly(&butterfly).unwrap();
            assert_eq!(left.instance_count, right.instance_count, "{range:?}");
            assert_eq!(left.inclusive_cycles, right.inclusive_cycles, "{range:?}");
        }
    }
}

/// `(queue, frame, start, end, name)` GPU work intervals.
fn gpu_index(intervals: &[(u32, Option<u32>, u64, u64, &str)]) -> GpuTimelineMemoryIndex {
    let mut builder = GpuTimelineIndexBuilder::new(1_000).capturing_all(true);
    for &(queue_id, frame, start, end, name) in intervals {
        if builder.note(frame, start, end) == SinkAppetite::WantsRecord {
            builder.record(
                GpuTimelineIntervalView {
                    queue_id,
                    kind: GpuTimelineIntervalKind::Work,
                    spec_id: None,
                    name,
                    start_timestamp: start,
                    end_timestamp: end,
                    duration: end - start,
                },
                frame,
            );
        }
    }
    builder.finish()
}

fn cpu_frames(bounds: &[(u64, u64)]) -> Vec<ProgressiveFrameTiming> {
    bounds
        .iter()
        .enumerate()
        .map(
            |(number, &(begin_cycle, end_cycle))| ProgressiveFrameTiming {
                frame_number: number as u64,
                frame_type: 0,
                begin_cycle,
                end_cycle,
                duration_cycles: end_cycle - begin_cycle,
                duration_seconds: None,
                gpu_submitted_work_count: 0,
                gpu_submitted_work_cycles: 0,
            },
        )
        .collect()
}

fn write_windowed_gpu(
    timeline: &CpuMonotonicTimelineIndex,
    frames: &[ProgressiveFrameTiming],
    gpu: &GpuTimelineMemoryIndex,
    windows: &[CycleRange],
) -> Vec<u8> {
    let info = timeline.info();
    let annotations = annotations();
    let mut bytes = Vec::new();
    write_index(
        &WriteInput {
            source: &SourceRecord {
                name: "gpu-windows.utrace".into(),
                bytes: info.source_bytes,
                fingerprint: info.source_fingerprint,
                sample_hash: 0,
            },
            timeline,
            thread_names: [(2_u32, "GameThread")].into_iter().collect(),
            frames,
            annotations: &annotations,
            dashboard_interval_count: info.indexed_interval_count,
            gpu: Some(gpu),
            digest: None,
            dashboard: None,
            inventory: None,
        },
        BuildOptions {
            windows: WindowSelection::Explicit(windows.to_vec()),
            ..BuildOptions::default()
        },
        &mut bytes,
    )
    .unwrap();
    bytes
}

/// CPU frames `[0, 500)` and `[500, 1000)` on a timeline spanning both.
fn two_frame_timeline() -> (CpuMonotonicTimelineIndex, Vec<ProgressiveFrameTiming>) {
    let timeline = index_from_events(
        &[(1, "frame")],
        &[
            (2, 0, Some(CpuTimerRef::Spec(1))),
            (2, 499, None),
            (2, 500, Some(CpuTimerRef::Spec(1))),
            (2, 999, None),
        ],
        b"two-frames",
    );
    (timeline, cpu_frames(&[(0, 500), (500, 1_000)]))
}

fn gpu_names(index: &Index<'_>, queue_id: Option<u32>) -> Vec<String> {
    index
        .gpu_intervals(&GpuQuery {
            range: None,
            queue_id,
            limit: 100,
        })
        .unwrap()
        .intervals
        .into_iter()
        .map(|interval| interval.name)
        .collect()
}

/// Thread 3: one queue whose timestamps share the CPU clock does not make
/// another queue's coincidental timestamp comparable with CPU windows.
#[test]
fn gpu_queues_on_another_clock_keep_their_detail_in_windowed_builds() {
    let (timeline, frames) = two_frame_timeline();
    let gpu = gpu_index(&[
        (0, None, 150, 160, "InWindow"),
        (0, None, 700, 710, "OutsideWindow"),
        // Queue 1 counts from its own origin; one timestamp happens to land
        // inside the CPU capture but outside the window.
        (1, None, 1_000_000, 1_000_010, "Other0"),
        (1, None, 1_000_020, 1_000_030, "Other1"),
        (1, None, 800, 810, "OtherCoincidence"),
    ]);
    let bytes = write_windowed_gpu(&timeline, &frames, &gpu, &[CycleRange::new(100, 200)]);
    let index = open(&bytes);
    assert_eq!(gpu_names(&index, Some(0)), ["InWindow"]);
    assert_eq!(
        gpu_names(&index, Some(1)),
        ["OtherCoincidence", "Other0", "Other1"]
    );
}

/// Thread 4: GPU work of a CPU frame that overlaps a window is kept even
/// when that work runs outside the window.
#[test]
fn windowed_builds_keep_gpu_work_of_overlapping_cpu_frames() {
    let (timeline, frames) = two_frame_timeline();
    let gpu = gpu_index(&[
        (0, Some(0), 400, 420, "Frame0Work"),
        (0, Some(1), 900, 920, "Frame1Work"),
    ]);
    let bytes = write_windowed_gpu(&timeline, &frames, &gpu, &[CycleRange::new(100, 300)]);
    let index = open(&bytes);
    let kept = index.gpu_frame(0, 100).unwrap();
    assert_eq!(kept, gpu.query(0, Some(100)));
    assert_eq!(kept.interval_count, 1);
    assert_eq!(index.gpu_frame(1, 100).unwrap().interval_count, 0);
    assert_eq!(gpu_names(&index, None), ["Frame0Work"]);
}

/// Thread 5: the verifier expects exactly the GPU frames the window keeps,
/// and flags a kept frame that is missing or an excluded frame that is stored.
#[test]
fn gpu_verification_follows_the_window_selection() {
    let (timeline, frames) = two_frame_timeline();
    let gpu = gpu_index(&[
        (0, Some(0), 150, 170, "Frame0Work"),
        (0, Some(1), 900, 920, "Frame1Work"),
    ]);
    let bounds = timeline.info().begin_cycle.zip(timeline.info().end_cycle);
    let mismatches = |bytes: &[u8], windows: &[CycleRange]| {
        let mut checks = super::super::verify::Checks::default();
        super::super::verify::gpu_checks(&gpu, &frames, bounds, windows, &open(bytes), &mut checks)
            .unwrap();
        assert!(!checks.0.is_empty());
        checks.0.iter().map(|check| check.mismatches).sum::<u64>()
    };
    let window = [CycleRange::new(100, 200)];
    let windowed = write_windowed_gpu(&timeline, &frames, &gpu, &window);
    assert_eq!(mismatches(&windowed, &window), 0);
    // An index holding frame 1 instead of frame 0, and one holding both.
    let other = [CycleRange::new(800, 950)];
    let wrong = write_windowed_gpu(&timeline, &frames, &gpu, &other);
    assert!(mismatches(&wrong, &window) > 0);
    let full = write_with(&timeline, BuildOptions::default(), Some(&gpu));
    assert!(mismatches(&full, &window) > 0);
    assert_eq!(mismatches(&full, &[]), 0);
}

/// Follow-up to thread 5: a zero-length GPU interval at timestamp zero is
/// stored, so an unbounded query lists it and the verifier's total count
/// accepts the index.
#[test]
fn unbounded_gpu_queries_include_a_zero_length_interval_at_zero() {
    let (timeline, frames) = two_frame_timeline();
    let gpu = gpu_index(&[
        (0, Some(0), 0, 0, "AtZero"),
        (0, Some(0), 150, 170, "Frame0Work"),
    ]);
    let full = write_with(&timeline, BuildOptions::default(), Some(&gpu));
    let index = open(&full);
    assert_eq!(gpu_names(&index, None), ["AtZero", "Frame0Work"]);
    let bounds = timeline.info().begin_cycle.zip(timeline.info().end_cycle);
    let mut checks = super::super::verify::Checks::default();
    super::super::verify::gpu_checks(&gpu, &frames, bounds, &[], &index, &mut checks).unwrap();
    let mismatches = checks.0.iter().map(|check| check.mismatches).sum::<u64>();
    assert_eq!(mismatches, 0, "{:#?}", checks.0);
}

/// Thread 6: window membership is decided on source cycles, then retained
/// entries are stored at the requested resolution. In the `Work` fixture
/// (1 MHz, calls `[100, 100100)`, `[100100, 200100)`, `[200100, 300100)`),
/// the window `[150000, 190000)` holds only the second call; flooring to
/// 125,000 cycles moves it out to `[0, 125000)` and the third call in to
/// `[125000, 250000)`.
#[test]
fn windows_select_scopes_on_source_cycles_before_rounding() {
    let dir = temp_dir("window-before-rounding");
    let path = dir.join("comparison-work.utrace");
    std::fs::write(&path, fixture_bytes(COMPARISON_WORK)).unwrap();
    let build = BuildOptions {
        windows: WindowSelection::Explicit(vec![CycleRange::new(150_000, 190_000)]),
        detail: DetailReduction {
            min_scope_ns: None,
            time_resolution_ns: std::num::NonZeroU64::new(125_000_000),
        },
        ..BuildOptions::default()
    };
    let output = dir.join("windowed.utidx");
    build_index(&path, &output, build.clone()).unwrap();
    let index = TraceIndex::open(FileSource::open(&output).unwrap()).unwrap();
    let instances = index
        .instances(&InstanceQuery {
            scope: ScopeSelector::Name("Work".into()),
            range: None,
            thread_id: None,
            limit: 10,
            max_ancestors: 0,
        })
        .unwrap();
    let report = verify_trace(
        &path,
        &VerifyOptions {
            scopes: vec!["Work".into()],
            build: Some(build),
            ..VerifyOptions::default()
        },
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let stored = instances
        .instances
        .iter()
        .map(|instance| (instance.begin_cycle, instance.end_cycle))
        .collect::<Vec<_>>();
    assert_eq!(stored, [(0, 125_000)]);
    assert!(report.passed, "{:#?}", report.checks);
}

/// Thread 7: elided totals of a spec the source never names are verified
/// through the numeric query; only named specs must keep their name. The
/// `Work` fixture registers its calls' spec 7 as spec 8 here.
#[test]
fn verify_accepts_elided_totals_of_unnamed_specs() {
    let mut bytes = fixture_bytes(COMPARISON_WORK);
    let registration = [7, 0, 0, 0, 1, 0xa1, 0, 0, b'W', b'o', b'r', b'k'];
    let at = bytes
        .windows(registration.len())
        .position(|window| window == registration)
        .expect("Work spec registration");
    bytes[at] = 8;
    let dir = temp_dir("unnamed-elided-spec");
    let path = dir.join("unnamed-work.utrace");
    std::fs::write(&path, &bytes).unwrap();
    let build = BuildOptions {
        detail: DetailReduction {
            min_scope_ns: std::num::NonZeroU64::new(150_000_000),
            time_resolution_ns: None,
        },
        ..BuildOptions::default()
    };
    let output = dir.join("lossy.utidx");
    build_index(&path, &output, build.clone()).unwrap();
    let index = TraceIndex::open(FileSource::open(&output).unwrap()).unwrap();
    let unnamed = index
        .instances(&InstanceQuery {
            scope: ScopeSelector::SpecId(7),
            range: None,
            thread_id: None,
            limit: 1,
            max_ancestors: 0,
        })
        .unwrap();
    let report = verify_trace(
        &path,
        &VerifyOptions {
            build: Some(build),
            ..VerifyOptions::default()
        },
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(unnamed.scope.elided_instance_count, 3);
    assert_eq!(unnamed.scope.elided_duration_cycles, 300_000);
    assert!(report.passed, "{:#?}", report.checks);
}

/// Thread 8: a timer only in the estimate (proration can add one whose
/// calls all lie outside the range) counts fully towards the sub-range
/// error, as does a timer missing from the estimate.
#[test]
fn sub_range_errors_cover_timers_on_either_side() {
    let exact = [(1, (2, 20, 10)), (2, (1, 5, 5))].into_iter().collect();
    let estimate = [(1, (3, 24, 9)), (3, (4, 40, 30))].into_iter().collect();
    let mut errors = [[0; 2]; 3];
    super::super::verify::add_timer_errors(&exact, &estimate, &mut errors);
    // Count: |2-3| + |1-0| + |0-4|; inclusive: 4 + 5 + 40; self: 1 + 5 + 30.
    assert_eq!(errors, [[6, 3], [49, 25], [36, 15]]);
}

/// Thread 9: the self time hidden by dropped children is taken off every
/// identity of the enclosing spec in full. Three metadata identities of
/// `Meta` each hold a kept `Long [b, b+10)` and a dropped `Short [b+10, b+14)`,
/// so each stores 4 cycles of self time that the exact timeline does not have.
#[test]
fn self_time_corrections_are_conserved_across_identities() {
    use CpuTimerRef::{Metadata, Spec};
    let mut events = Vec::new();
    for (index, metadata) in [9, 10, 11].into_iter().enumerate() {
        let base = 100 * index as u64;
        events.extend([
            (2_u16, base, Some(Metadata(metadata))),
            (2, base, Some(Spec(2))),
            (2, base + 10, None),
            (2, base + 10, Some(Spec(3))),
            (2, base + 14, None),
            (2, base + 14, None),
        ]);
    }
    let timeline = index_from_events_with_metadata(
        &[(1, "Meta"), (2, "Long"), (3, "Short")],
        &[
            (9, 1, Some("Meta 9")),
            (10, 1, Some("Meta 10")),
            (11, 1, Some("Meta 11")),
        ],
        &events,
        b"three-identities",
    );
    let bytes = write_with(
        &timeline,
        BuildOptions {
            detail: min_scope(5_000_000),
            ..BuildOptions::default()
        },
        None,
    );
    let index = open(&bytes);
    for group_by in [TimerGrouping::Identity, TimerGrouping::Timer] {
        let query = CpuTimerStatsQuery {
            group_by,
            start_cycle: Some(0),
            end_cycle: Some(1_000),
            limit: Some(100),
            ..CpuTimerStatsQuery::default()
        };
        let exact = timeline.aggregate_timers(&query).unwrap();
        let corrected = index.timer_stats(&query).unwrap();
        assert_eq!(rows(&corrected), rows(&exact), "{group_by:?}");
    }
}

/// `(spec, metadata)` to `(overlap count, begin count, inclusive, self)`.
type IdentityRows = BTreeMap<(u32, Option<u32>), (u64, u64, u64, u64)>;

/// Timer rows by identity, which names alone do not tell apart.
fn rows(result: &CpuTimerStatsResult) -> IdentityRows {
    result
        .timers
        .iter()
        .map(|row| {
            (
                (row.spec_id, row.metadata_id),
                (
                    row.overlap_count,
                    row.begin_count,
                    row.clipped_inclusive_cycles,
                    row.clipped_self_cycles,
                ),
            )
        })
        .collect()
}

/// The proportional share used by the correction rounds half up, never
/// exceeds the part, and survives products beyond `u128`.
#[test]
fn rounded_shares_stay_within_the_part() {
    use crate::utrace_timer_stats::rounded_share;
    assert_eq!(rounded_share(12, 4, 12), 4);
    assert_eq!(rounded_share(12, 8, 12), 8);
    assert_eq!(rounded_share(5, 1, 2), 3);
    assert_eq!(rounded_share(10, 0, 7), 0);
    let huge = u128::MAX / 3;
    assert_eq!(rounded_share(huge, huge, huge), huge);
    assert!(rounded_share(huge, huge / 2, huge) <= huge);
}

/// Thread 10: a dropped call stays in the kept window that holds it, even
/// when its thread stores pages only in another window. Thread 2 drops
/// `Short [10, 11)` and keeps `Kept [110, 120)`; thread 3 keeps a page in
/// the first window. Windows `[0, 20)` and `[100, 130)`.
///
/// Known limitation: summaries are per stored page, and thread 2 has no
/// page in `[0, 20)`, so the call is summarized on its `[110, 120)` page.
/// Fixing it needs a window field in the summary rows or anchor pages.
#[test]
#[ignore = "known limitation: a dropped call whose thread has no page in its window is summarized in a neighbouring window"]
fn elision_summaries_stay_in_the_window_of_the_dropped_call() {
    use CpuTimerRef::Spec;
    let timeline = index_from_events(
        &[(1, "Short"), (2, "Kept")],
        &[
            (2, 10, Some(Spec(1))),
            (2, 11, None),
            (2, 110, Some(Spec(2))),
            (2, 120, None),
            (3, 5, Some(Spec(2))),
            (3, 15, None),
        ],
        b"window-attribution",
    );
    let bytes = write_with(
        &timeline,
        BuildOptions {
            windows: WindowSelection::Explicit(vec![
                CycleRange::new(0, 20),
                CycleRange::new(100, 130),
            ]),
            detail: min_scope(5_000_000),
            ..BuildOptions::default()
        },
        None,
    );
    let index = open(&bytes);
    let short = |range: CycleRange, thread_id: Option<u16>| {
        let query = CpuTimerStatsQuery {
            group_by: TimerGrouping::Timer,
            start_cycle: Some(range.start_cycle),
            end_cycle: Some(range.end_cycle),
            thread_id,
            limit: Some(100),
            ..CpuTimerStatsQuery::default()
        };
        let timers = index
            .timer_stats(&query)
            .unwrap()
            .timers
            .iter()
            .find(|row| row.name == "Short")
            .map_or(0, |row| row.overlap_count);
        let instances = index
            .instances(&InstanceQuery {
                scope: ScopeSelector::Name("Short".into()),
                range: Some(range),
                thread_id,
                limit: 10,
                max_ancestors: 0,
            })
            .unwrap()
            .scope
            .elided_instance_count;
        (timers, instances)
    };
    for thread_id in [None, Some(2)] {
        assert_eq!(short(CycleRange::new(100, 130), thread_id), (0, 0));
        assert_eq!(short(CycleRange::new(0, 20), thread_id), (1, 1));
        assert_eq!(short(CycleRange::new(0, 130), thread_id), (1, 1));
    }
}

/// Thread 11: a dropped zero-length scope at the capture's first cycle is
/// outside every whole-range timer query on the exact path, and so is it in
/// the corrected counts of a lossy index. Thread 2 has `Tick [0, 0)` and
/// `Tick [10, 20)`, inside `Root [0, 40)`; a resolution of 3 cycles is also
/// tried, where the stored capture start rounds down to 0 anyway.
#[test]
fn zero_length_dropped_scope_at_the_capture_start_matches_exact_counts() {
    use CpuTimerRef::Spec;
    for (offset, quantum_ns) in [
        (0, None),
        (7, None),
        (7, std::num::NonZeroU64::new(3_000_000)),
    ] {
        let timeline = index_from_events(
            &[(1, "Root"), (2, "Tick")],
            &[
                (2, offset, Some(Spec(1))),
                (2, offset, Some(Spec(2))),
                (2, offset, None),
                (2, offset + 10, Some(Spec(2))),
                (2, offset + 12, None),
                (2, offset + 40, None),
            ],
            b"zero-length-at-start",
        );
        let bytes = write_with(
            &timeline,
            BuildOptions {
                detail: DetailReduction {
                    min_scope_ns: std::num::NonZeroU64::new(5_000_000),
                    time_resolution_ns: quantum_ns,
                },
                ..BuildOptions::default()
            },
            None,
        );
        let index = open(&bytes);
        let whole = index.full_range();
        for thread_id in [None, Some(2)] {
            let query = CpuTimerStatsQuery {
                group_by: TimerGrouping::Timer,
                start_cycle: Some(whole.start_cycle),
                end_cycle: Some(whole.end_cycle),
                thread_id,
                limit: Some(100),
                ..CpuTimerStatsQuery::default()
            };
            let exact = timeline.aggregate_timers(&query).unwrap();
            let corrected = index.timer_stats(&query).unwrap();
            let counts = |result: &CpuTimerStatsResult| {
                result
                    .timers
                    .iter()
                    .map(|row| (row.name.clone(), row.overlap_count))
                    .collect::<BTreeMap<_, _>>()
            };
            assert_eq!(
                counts(&corrected),
                counts(&exact),
                "offset {offset} quantum {quantum_ns:?} {thread_id:?}"
            );
            assert_eq!(corrected.interval_count, exact.interval_count);
        }
        // The build still dropped both calls.
        assert_eq!(
            index.manifest().scope_elision.unwrap().elided_scope_count,
            2
        );
    }
}

/// Thread 11 through `index verify`: a trace whose first event opens and
/// closes a scope at the same cycle verifies with `--min-scope-us`.
#[test]
fn verify_accepts_a_zero_length_dropped_scope_at_the_capture_start() {
    use crate::utrace_test_trace::{B, Batch, TraceBuilder};
    const GAME: u16 = 2;
    let mut trace = TraceBuilder::new();
    trace.thread_name(GAME, "GameThread");
    trace.batch(
        GAME,
        Batch::default()
            .enter(B, 2)
            .leave(B)
            .enter(B, 1)
            .enter(B + 10, 2)
            .leave(B + 20)
            .leave(B + 10_000),
    );
    let dir = temp_dir("zero-length-at-start");
    let path = dir.join("zero-length.utrace");
    std::fs::write(&path, trace.build()).unwrap();
    let report = verify_trace(
        &path,
        &VerifyOptions {
            build: Some(BuildOptions {
                detail: min_scope(5_000),
                ..BuildOptions::default()
            }),
            ..VerifyOptions::default()
        },
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(report.passed, "{:#?}", report.checks);
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.detail.contains("1 zero-length at the capture start")),
        "{:#?}",
        report.checks
    );
}
