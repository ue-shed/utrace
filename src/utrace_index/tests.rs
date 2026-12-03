//! Index tests that need no local captures.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use super::build::{WriteInput, write_index};
use super::format::{
    Manifest, SourceRecord, checksum, decode_directory_entry, decode_manifest, encode_manifest,
};
use super::*;
use crate::utrace::{CpuTimelineQuery, GpuTimelineIntervalKind};
use crate::utrace_digest::TimestampedAnnotations;
use crate::utrace_gpu_timeline::{
    GpuTimelineIndexBuilder, GpuTimelineIntervalView, GpuTimelineSink,
};
use crate::utrace_monotonic_timeline::persist::test_support::{
    index_from_events, index_from_events_with_metadata, page_entries,
};
use crate::utrace_monotonic_timeline::persist::{
    NextPage, PAGE_FORMAT_VERSION, RunEnd, ScopeVisitor, WalkFrame, for_each_interval_in_memory,
    walk_pages,
};
use crate::utrace_monotonic_timeline::{CpuMonotonicTimelineIndex, CpuTimerRef};
use crate::utrace_timeline::SinkAppetite;
use crate::utrace_timer_stats::{CpuTimerStatsQuery, CpuTimerStatsResult, TimerGrouping};

const COMPARISON_WORK: &str = include_str!("../../tests/fixtures/tiny/comparison-work.utrace.hex");
const NORMAL_PROLOGUE_WORK: &str =
    include_str!("../../tests/fixtures/tiny/normal-prologue-work.utrace.hex");

fn fixture_bytes(hex: &str) -> Vec<u8> {
    let digits = hex
        .lines()
        .flat_map(|line| line.split_once('#').map_or(line, |(hex, _)| hex).chars())
        .filter(|ch| !ch.is_whitespace())
        .map(|ch| ch.to_digit(16).expect("hex digit") as u8)
        .collect::<Vec<_>>();
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| (pair[0] << 4) | pair[1])
        .collect()
}

fn temp_dir(name: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "utrace-index-test-{}-{nonce}-{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn annotations() -> TimestampedAnnotations {
    TimestampedAnnotations {
        bookmarks: vec![(5, "first".into()), (50_000, "second".into())],
        bookmarks_dropped: 0,
        log_messages: vec![(7, 1, "hello 1".into()), (60_000, 1, "hello 2".into())],
        log_messages_dropped: 0,
        log_points: vec![(
            1,
            "LogTest".into(),
            crate::utrace::LogVerbosity::Warning,
            "hello %d".into(),
        )],
    }
}

fn write_with(
    timeline: &CpuMonotonicTimelineIndex,
    options: BuildOptions,
    gpu: Option<&crate::utrace::GpuTimelineMemoryIndex>,
) -> Vec<u8> {
    let info = timeline.info();
    let source = SourceRecord {
        name: "synthetic.utrace".into(),
        bytes: info.source_bytes,
        fingerprint: info.source_fingerprint,
        sample_hash: 0,
    };
    let annotations = annotations();
    let mut bytes = Vec::new();
    write_index(
        &WriteInput {
            source: &source,
            timeline,
            thread_names: [(2_u32, "GameThread")].into_iter().collect(),
            frames: &[],
            annotations: &annotations,
            dashboard_interval_count: info.indexed_interval_count,
            gpu,
            digest: None,
            dashboard: None,
            inventory: None,
        },
        options,
        &mut bytes,
    )
    .unwrap();
    bytes
}

fn write(timeline: &CpuMonotonicTimelineIndex, codec: Codec) -> Vec<u8> {
    write_with(
        timeline,
        BuildOptions {
            codec,
            ..BuildOptions::default()
        },
        None,
    )
}

type Index<'a> = TraceIndex<CountingSource<MemorySource<&'a [u8]>>>;

fn open(bytes: &[u8]) -> Index<'_> {
    TraceIndex::open(CountingSource::new(MemorySource(bytes))).unwrap()
}

fn assert_window_parity(full: &Index<'_>, windowed: &Index<'_>) {
    assert!(!windowed.manifest().kept_windows.is_empty());
    let ranges = windowed.manifest().kept_windows.iter().flat_map(|&window| {
        let inner = (window.end_cycle - window.start_cycle > 2)
            .then(|| CycleRange::new(window.start_cycle + 1, window.end_cycle - 1));
        std::iter::once(window).chain(inner)
    });
    for range in ranges {
        for thread_id in
            std::iter::once(None).chain(full.threads().iter().map(|thread| Some(thread.thread_id)))
        {
            for (limit, search) in [(1, None), (100, None), (100, Some("keep".to_owned()))] {
                let query = IntervalQuery {
                    range: Some(range),
                    thread_id,
                    search: search.clone(),
                    limit,
                    ..IntervalQuery::default()
                };
                assert_eq!(
                    full.intervals(&query).unwrap(),
                    windowed.intervals(&query).unwrap(),
                    "{query:?}"
                );
                assert_eq!(
                    full.overview(&query).unwrap().timeline,
                    windowed.overview(&query).unwrap().timeline,
                    "{query:?}"
                );
                let timers = CpuTimerStatsQuery {
                    start_cycle: Some(range.start_cycle),
                    end_cycle: Some(range.end_cycle),
                    thread_id,
                    search,
                    limit: Some(limit),
                    group_by: TimerGrouping::Identity,
                };
                assert_eq!(
                    full.timer_stats(&timers).unwrap(),
                    windowed.timer_stats(&timers).unwrap(),
                    "{timers:?}"
                );
            }
            if let Some(thread_id) = thread_id {
                let tree = CallTreeQuery {
                    range,
                    thread_id,
                    max_depth: 8,
                    max_children: 8,
                    max_nodes: 100,
                };
                assert_eq!(
                    full.call_tree(&tree).unwrap(),
                    windowed.call_tree(&tree).unwrap(),
                    "{tree:?}"
                );
            }
        }
        assert_eq!(
            full.logs(Some(range), 100).unwrap(),
            windowed.logs(Some(range), 100).unwrap()
        );
    }
}

#[test]
fn explicit_windows_prune_catalogs_and_keep_balanced_queries() {
    use crate::utrace::LogVerbosity;
    use crate::utrace_progress::ProgressiveFrameTiming;

    let timeline = index_from_events_with_metadata(
        &[
            (1, "Parent"),
            (2, "Render"),
            (3, "Dropped"),
            (4, "GPU only"),
            (5, "Unused"),
            (6, "Open"),
        ],
        &[
            (21, 2, Some("kept rendered name")),
            (22, 3, Some("in the gap")),
            (23, 5, Some("never referenced")),
        ],
        &[
            (2, 1, Some(CpuTimerRef::Spec(1))),
            (2, 8, Some(CpuTimerRef::Metadata(21))),
            (2, 12, None),
            (2, 14, Some(CpuTimerRef::Spec(2))),
            (2, 20, None),
            (2, 20, Some(CpuTimerRef::Metadata(22))),
            (2, 21, None),
            (2, 30_000, Some(CpuTimerRef::Spec(3))),
            (2, 30_001, None),
            (2, 49_999, Some(CpuTimerRef::Metadata(21))),
            (2, 50_000, None),
            (2, 50_000, Some(CpuTimerRef::Metadata(21))),
            (2, 50_100, None),
            (2, 50_101, Some(CpuTimerRef::Spec(2))),
            (2, 50_101, None),
            (2, 70_000, None),
            (3, 900, Some(CpuTimerRef::Spec(3))),
            (3, 901, None),
            (7, 5, Some(CpuTimerRef::Spec(6))),
        ],
        b"window test",
    );
    let annotations = TimestampedAnnotations {
        bookmarks: vec![(30_000, "in the gap".into())],
        bookmarks_dropped: 0,
        log_messages: vec![
            (10, 50, "kept at start".into()),
            (20, 40, "excluded at end".into()),
            (51_000, 50, "also kept".into()),
        ],
        log_messages_dropped: 0,
        log_points: [(30, "Unused"), (40, "Gap"), (50, "Kept")]
            .map(|(id, name)| (id, name.to_owned(), LogVerbosity::Warning, "%s".to_owned()))
            .to_vec(),
    };
    let mut builder = GpuTimelineIndexBuilder::new(1_000_000).capturing_all(true);
    for (name, start, frame, spec_id) in [
        ("drop", 30_000, Some(8), Some(5)),
        ("timestamp overlap", 15, Some(7), Some(4)),
        ("same gpu frame", 100_000, Some(7), None),
    ] {
        builder.record(
            GpuTimelineIntervalView {
                queue_id: 0,
                kind: GpuTimelineIntervalKind::Work,
                spec_id,
                name,
                start_timestamp: start,
                end_timestamp: start + 2,
                duration: 2,
            },
            frame,
        );
    }
    let gpu = builder.finish();
    let frames = [(7, 5, 15), (8, 30_000, 40_000)].map(|(frame_number, begin_cycle, end_cycle)| {
        ProgressiveFrameTiming {
            frame_number,
            frame_type: 0,
            begin_cycle,
            end_cycle,
            duration_cycles: end_cycle - begin_cycle,
            duration_seconds: None,
            gpu_submitted_work_count: 0,
            gpu_submitted_work_cycles: 0,
        }
    });
    let input = WriteInput {
        source: &SourceRecord {
            name: "sparse.utrace".into(),
            bytes: 11,
            fingerprint: 0,
            sample_hash: 0,
        },
        timeline: &timeline,
        thread_names: [(2, "GameThread")].into_iter().collect(),
        frames: &frames,
        annotations: &annotations,
        dashboard_interval_count: timeline.info().indexed_interval_count,
        gpu: Some(&gpu),
        digest: None,
        dashboard: None,
        inventory: None,
    };
    let mut full_bytes = Vec::new();
    let mut windowed_bytes = Vec::new();
    let mut lean_bytes = Vec::new();
    let options = BuildOptions {
        windows: WindowSelection::Explicit(vec![
            CycleRange::new(50_000, 51_001),
            CycleRange::new(16, 20),
            CycleRange::new(10, 16),
            CycleRange::new(12, 17),
        ]),
        page_merge: 8,
        ..BuildOptions::default()
    };
    write_index(&input, BuildOptions::default(), &mut full_bytes).unwrap();
    write_index(&input, options.clone(), &mut windowed_bytes).unwrap();
    write_index(
        &input,
        BuildOptions {
            embed_scopes: false,
            ..options
        },
        &mut lean_bytes,
    )
    .unwrap();
    let full = open(&full_bytes);
    let windowed = open(&windowed_bytes);
    let lean = open(&lean_bytes);
    let count = |index: &Index<'_>, kind| index.manifest().section(kind).unwrap().item_count;
    assert_eq!(count(&full, SectionKind::LogPoints), 2);
    assert_eq!(count(&full, SectionKind::SpecCatalog), 5);
    assert_eq!(
        windowed.manifest().kept_windows,
        [CycleRange::new(10, 20), CycleRange::new(50_000, 51_001)]
    );
    assert_eq!(
        windowed
            .catalog()
            .unwrap()
            .spec_names()
            .map(|(id, _)| id)
            .collect::<Vec<_>>(),
        [1, 2, 4]
    );
    assert_eq!(
        windowed
            .rendered_names([21, 22, 23])
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        [(21, "kept rendered name".to_owned())]
    );
    assert_eq!(count(&windowed, SectionKind::LogPoints), 1);
    assert_eq!(count(&windowed, SectionKind::LogMessages), 2);
    assert_eq!(count(&windowed, SectionKind::GpuNames), 2);
    let gpu = windowed
        .gpu_intervals(&GpuQuery {
            limit: 10,
            ..GpuQuery::default()
        })
        .unwrap();
    assert_eq!(
        gpu.intervals
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        ["timestamp overlap", "same gpu frame"]
    );
    assert_eq!(windowed.gpu_frame(7, 10).unwrap().interval_count, 2);
    assert_eq!(windowed.gpu_frame(8, 10).unwrap().interval_count, 0);
    assert_eq!(windowed.frames().unwrap(), full.frames().unwrap());
    assert_eq!(
        windowed.bookmarks(None, 100).unwrap(),
        full.bookmarks(None, 100).unwrap()
    );
    assert!(
        windowed
            .directory()
            .unwrap()
            .iter()
            .all(|page| { !(page.begin_cycle < 20 && page.end_cycle >= 50_000) })
    );
    assert_window_parity(&full, &windowed);
    assert_window_parity(&full, &lean);
    for kind in [
        SectionKind::ScopeBlobs,
        SectionKind::ScopeDirectory,
        SectionKind::PostingsDirectory,
        SectionKind::PostingsData,
    ] {
        assert!(lean.manifest().section(kind).is_none());
    }
    let scope = ScopeSelector::SpecId(2);
    let instances = InstanceQuery {
        scope: scope.clone(),
        range: None,
        thread_id: None,
        limit: 10,
        max_ancestors: 0,
    };
    let butterfly = ButterflyQuery {
        scope,
        range: None,
        thread_id: None,
        limit: 10,
    };
    let err = "index was built without scope tables (--no-scopes)";
    assert!(matches!(lean.instances(&instances), Err(IndexError::NotFound(text)) if text == err));
    assert!(matches!(lean.butterfly(&butterfly), Err(IndexError::NotFound(text)) if text == err));
    assert!(windowed.instances(&instances).unwrap().instance_count > 0);
}

#[test]
fn pages_split_at_idle_gaps_with_or_without_merging() {
    let mut events = vec![(2, 0, Some(CpuTimerRef::Spec(1)))];
    for base in [0, 4_700, 15_000] {
        for offset in 1..=3_000 {
            events.push((2, base + offset, Some(CpuTimerRef::Spec(2))));
            events.push((2, base + offset, None));
        }
    }
    events.push((2, 18_005, None));
    let timeline = index_from_events(&[(1, "Parent"), (2, "Child")], &events, b"presliced");
    for page_merge in [1, 8] {
        let bytes = write_with(
            &timeline,
            BuildOptions {
                page_merge,
                ..BuildOptions::default()
            },
            None,
        );
        let index = open(&bytes);
        let pages = index.directory().unwrap();
        assert!(pages.len() >= 3);
        for page in pages {
            assert!(page.end_cycle - page.begin_cycle < 5_000);
            assert!(!(page.begin_cycle <= 3_000 && page.end_cycle >= 4_701));
            assert!(!(page.begin_cycle <= 7_700 && page.end_cycle >= 15_001));
        }
        assert_eq!(disk_intervals(&index), memory_intervals(&timeline));
        assert_queries_match(
            &timeline,
            &index,
            &[
                CycleRange::new(2_999, 3_700),
                CycleRange::new(8_500, 11_000),
            ],
        );
    }
}

/// Every interval of every thread, walked from index pages.
fn disk_intervals<S: RangeSource>(
    index: &TraceIndex<S>,
) -> Vec<(u16, CpuTimerRef, u64, u64, bool)> {
    struct Collect<'a>(u16, &'a mut Vec<(u16, CpuTimerRef, u64, u64, bool)>);
    impl ScopeVisitor for Collect<'_> {
        fn close(&mut self, _: &[WalkFrame], frame: &WalkFrame, end: u64, terminated: bool) {
            self.1
                .push((self.0, frame.timer, frame.begin, end, terminated));
        }
    }
    let end = index.info().end_cycle.unwrap_or(0);
    let mut out = Vec::new();
    for thread in index.threads() {
        let ordinals = index.thread_pages(thread).collect::<Vec<_>>();
        let mut pages = index.load_pages(&ordinals).unwrap().pages.into_iter();
        walk_pages::<_, IndexError>(
            |_| {
                Ok(pages
                    .next()
                    .map_or(NextPage::Stop(RunEnd::Flush), NextPage::Page))
            },
            0,
            end,
            &mut Collect(thread.thread_id, &mut out),
        )
        .unwrap();
    }
    out
}

fn memory_intervals(
    timeline: &CpuMonotonicTimelineIndex,
) -> Vec<(u16, CpuTimerRef, u64, u64, bool)> {
    let mut out = Vec::new();
    for_each_interval_in_memory(timeline, |thread, timer, begin, end, terminated| {
        out.push((thread, timer, begin, end, terminated));
    });
    out
}

fn assert_queries_match(
    timeline: &CpuMonotonicTimelineIndex,
    index: &Index<'_>,
    ranges: &[CycleRange],
) {
    for &range in ranges {
        for thread_id in [None, Some(2), Some(3)] {
            let query = CpuTimelineQuery {
                start_cycle: Some(range.start_cycle),
                end_cycle: Some(range.end_cycle),
                thread_id,
                search: None,
                limit: Some(10_000),
            };
            let interval_query = IntervalQuery {
                range: Some(range),
                thread_id,
                search: None,
                limit: 10_000,
                approximate_count: false,
            };
            match (
                timeline.query_half_open(&query, false),
                index.intervals(&interval_query),
            ) {
                (Ok(expected), Ok(actual)) => {
                    assert_eq!(expected, actual, "intervals {range:?} {thread_id:?}");
                }
                (Err(_), Err(_)) => {}
                (left, right) => panic!("{range:?}: {left:?} vs {right:?}"),
            }
            for limit in [3, 10_000] {
                let mut query = query.clone();
                query.limit = Some(limit);
                let overview = index.overview(&IntervalQuery {
                    limit,
                    ..interval_query.clone()
                });
                match (timeline.query_half_open(&query, true), overview) {
                    (Ok(expected), Ok(actual)) => {
                        assert_eq!(expected, actual.timeline, "overview {range:?} {limit}");
                    }
                    (Err(_), Err(_)) => {}
                    (left, right) => panic!("overview {range:?}: {left:?} vs {right:?}"),
                }
            }
            for group_by in [TimerGrouping::Identity, TimerGrouping::Timer] {
                let query = CpuTimerStatsQuery {
                    group_by,
                    start_cycle: Some(range.start_cycle),
                    end_cycle: Some(range.end_cycle),
                    thread_id,
                    search: None,
                    limit: Some(10_000),
                };
                match (timeline.aggregate_timers(&query), index.timer_stats(&query)) {
                    (Ok(expected), Ok(actual)) => assert_eq!(expected, actual),
                    (Err(_), Err(_)) => {}
                    (left, right) => panic!("{range:?}: {left:?} vs {right:?}"),
                }
            }
        }
    }
}

/// One long outer scope over thousands of short children, on two threads,
/// with metadata timers carrying rendered names.
fn long_scope_timeline() -> CpuMonotonicTimelineIndex {
    let mut events = Vec::new();
    for thread in [2_u16, 3] {
        events.push((thread, 0, Some(CpuTimerRef::Spec(1))));
        for child in 0..20_000_u64 {
            events.push((thread, child * 4 + 1, Some(CpuTimerRef::Spec(2))));
            if child % 7 == 0 {
                let metadata = 100 + (child % 3_000) as u32;
                events.push((thread, child * 4 + 2, Some(CpuTimerRef::Metadata(metadata))));
                events.push((thread, child * 4 + 2, None));
            }
            events.push((thread, child * 4 + 3, None));
        }
        events.push((thread, 100_000, None));
    }
    // Never ends: reported as unterminated at the trace end.
    events.push((3, 100_010, Some(CpuTimerRef::Spec(3))));
    events.push((3, 100_020, Some(CpuTimerRef::Spec(2))));
    events.push((3, 100_030, None));
    let metadata = (100..3_100_u32)
        .map(|id| (id, 4, None))
        .collect::<Vec<(u32, u32, Option<&str>)>>();
    let names = (100..3_100_u32)
        .map(|id| format!("Load object {id}"))
        .collect::<Vec<_>>();
    let metadata = metadata
        .iter()
        .zip(&names)
        .map(|((id, spec, _), name)| (*id, *spec, Some(name.as_str())))
        .collect::<Vec<_>>();
    index_from_events_with_metadata(
        &[(1, "outer"), (2, "child"), (3, "open"), (4, "load")],
        &metadata,
        &events,
        b"long",
    )
}

#[test]
fn committed_tiny_traces_round_trip_through_verify() {
    for (name, hex) in [
        ("comparison-work.utrace", COMPARISON_WORK),
        ("normal-prologue-work.utrace", NORMAL_PROLOGUE_WORK),
    ] {
        let dir = temp_dir("tiny");
        let path = dir.join(name);
        std::fs::write(&path, fixture_bytes(hex)).unwrap();
        let report = verify_trace(
            &path,
            &VerifyOptions {
                scopes: vec!["Work".into()],
                ..VerifyOptions::default()
            },
        )
        .unwrap();
        assert!(report.passed, "{name}: {:#?}", report.checks);
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.name.contains("plan/supply"))
        );
        let output = dir.join("explicit.utidx");
        let built = build_index(&path, &output, BuildOptions::default()).unwrap();
        assert_eq!(built.begin_count, built.dashboard_interval_count);
        let index = TraceIndex::open(FileSource::open(&output).unwrap()).unwrap();
        index.check_source(&path, SourceCheckMode::Full).unwrap();
        assert!(index.json_section(SectionKind::Digest).unwrap().is_some());
        assert!(
            index
                .json_section(SectionKind::Dashboard)
                .unwrap()
                .is_some()
        );
        assert!(
            index
                .json_section(SectionKind::Inventory)
                .unwrap()
                .is_some()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn ranges_starting_inside_a_long_scope_match_memory() {
    let timeline = long_scope_timeline();
    for codec in [Codec::Deflate, Codec::Lz4, Codec::Raw] {
        let bytes = write(&timeline, codec);
        let index = open(&bytes);
        assert!(index.manifest().page_count > 4);
        assert_eq!(disk_intervals(&index), memory_intervals(&timeline));
        assert_queries_match(
            &timeline,
            &index,
            &[
                CycleRange::new(50_001, 50_100),
                CycleRange::new(50_001, 50_001),
                CycleRange::new(32_769, 65_540),
                CycleRange::new(99_999, 100_050),
                CycleRange::new(0, 100_031),
                CycleRange::new(0, 3),
                CycleRange::new(200_000, 300_000),
            ],
        );
        // The outer scope is found from a range in its middle, with its
        // full duration and no enclosing scope.
        let outer = index
            .instances(&InstanceQuery {
                scope: ScopeSelector::Name("outer".into()),
                range: Some(CycleRange::new(50_000, 50_010)),
                thread_id: None,
                limit: 5,
                max_ancestors: 4,
            })
            .unwrap();
        assert_eq!(outer.instance_count, 2);
        assert_eq!(outer.instances[0].duration_cycles, 100_000);
        assert_eq!(outer.instances[0].depth, 0);
        assert!(outer.instances[0].ancestors.is_empty());
        // Unclosed `open` scope was dropped; its child is promoted to root.
        assert!(
            index
                .instances(&InstanceQuery {
                    scope: ScopeSelector::Name("open".into()),
                    range: None,
                    thread_id: Some(3),
                    limit: 5,
                    max_ancestors: 4,
                })
                .is_err()
        );
        let butterfly = index
            .butterfly(&ButterflyQuery {
                scope: ScopeSelector::Name("outer".into()),
                range: Some(CycleRange::new(40_000, 40_400)),
                thread_id: Some(2),
                limit: 10,
            })
            .unwrap();
        assert_eq!(butterfly.instance_count, 1);
        assert_eq!(butterfly.inclusive_cycles, 400);
        assert_eq!(butterfly.callers[0].spec_id, None);
        assert_eq!(butterfly.callees[0].name, "child");
        assert_eq!(butterfly.callees[0].count, 100);
        assert_eq!(butterfly.callees[0].inclusive_cycles, 200);
        assert_eq!(butterfly.self_cycles, 200);
        // Child instances: the longest is the 10-cycle child that ran inside
        // the dropped `open` scope, now attributed at root with no ancestors.
        let children = index
            .instances(&InstanceQuery {
                scope: ScopeSelector::Name("child".into()),
                range: None,
                thread_id: None,
                limit: 3,
                max_ancestors: 4,
            })
            .unwrap();
        assert_eq!(children.instance_count, children.scope.trace_instance_count);
        assert!(children.truncated);
        assert!(children.instances[0].ancestors.is_empty());
        assert_eq!(children.instances[0].duration_cycles, 10);
        assert_eq!(children.instances[1].ancestors, vec!["outer".to_owned()]);
    }
}

#[test]
fn frequent_scopes_use_pages_and_agree_with_scope_rows() {
    let timeline = long_scope_timeline();
    let rows = write_with(
        &timeline,
        BuildOptions {
            scope_row_cap: 50_000,
            ..BuildOptions::default()
        },
        None,
    );
    let paged = write(&timeline, Codec::Deflate);
    let rows = open(&rows);
    let paged = open(&paged);
    for scope in ["outer", "child", "load"] {
        for range in [
            None,
            Some(CycleRange::new(40_000, 40_400)),
            Some(CycleRange::new(99_990, 100_040)),
        ] {
            for thread_id in [None, Some(3)] {
                let query = InstanceQuery {
                    scope: ScopeSelector::Name(scope.into()),
                    range,
                    thread_id,
                    limit: 50,
                    max_ancestors: 8,
                };
                let left = rows.instances(&query).unwrap();
                let right = paged.instances(&query).unwrap();
                assert_eq!(left.instances, right.instances, "{scope} {range:?}");
                assert_eq!(left.instance_count, right.instance_count);
                assert_eq!(left.total_duration_cycles, right.total_duration_cycles);
                let butterfly = ButterflyQuery {
                    scope: ScopeSelector::Name(scope.into()),
                    range,
                    thread_id,
                    limit: 50,
                };
                let left = rows.butterfly(&butterfly).unwrap();
                let right = paged.butterfly(&butterfly).unwrap();
                assert_eq!(
                    left.instance_count, right.instance_count,
                    "{scope} {range:?}"
                );
                assert_eq!(left.inclusive_cycles, right.inclusive_cycles);
                assert_eq!(left.self_cycles, right.self_cycles, "{scope} {range:?}");
                assert_eq!(left.callers, right.callers);
                assert_eq!(left.callees, right.callees);
            }
        }
    }
    // The whole-trace caller totals reuse the decoded scope block and payload
    // from the previous requests.
    let before = rows.source().stats();
    let profile = rows.profile();
    let result = rows
        .butterfly(&ButterflyQuery {
            scope: ScopeSelector::Name("child".into()),
            range: None,
            thread_id: None,
            limit: 1,
        })
        .unwrap();
    assert!(result.instance_count > 0);
    let read = rows.source().stats().since(before);
    assert_eq!(read, ReadStats::default());
    assert_eq!(rows.profile(), profile);
}

#[test]
fn rendered_names_load_only_for_shown_rows_and_searches() {
    let timeline = long_scope_timeline();
    let bytes = write(&timeline, Codec::Deflate);
    let index = open(&bytes);
    let query = CpuTimelineQuery {
        start_cycle: Some(4_000),
        end_cycle: Some(4_100),
        thread_id: Some(2),
        search: None,
        limit: Some(100),
    };
    let expected = timeline.query_half_open(&query, false).unwrap();
    let actual = index
        .intervals(&IntervalQuery {
            range: Some(CycleRange::new(4_000, 4_100)),
            thread_id: Some(2),
            search: None,
            limit: 100,
            approximate_count: false,
        })
        .unwrap();
    assert_eq!(expected, actual);
    assert!(
        actual
            .intervals
            .iter()
            .any(|interval| interval.rendered_name.as_deref() == Some("Load object 1101"))
    );
    // A small query reads a few metadata blocks, never the whole catalog.
    let blocks = index
        .manifest()
        .section(SectionKind::MetadataBlocks)
        .unwrap()
        .item_count;
    assert!(blocks >= 2, "{blocks}");
    let search = CpuTimelineQuery {
        search: Some("object 2999".into()),
        start_cycle: Some(0),
        end_cycle: Some(100_031),
        ..query
    };
    let expected = timeline.query_half_open(&search, false).unwrap();
    let actual = index
        .intervals(&IntervalQuery {
            range: Some(CycleRange::new(0, 100_031)),
            thread_id: Some(2),
            search: Some("object 2999".into()),
            limit: 100,
            approximate_count: false,
        })
        .unwrap();
    assert_eq!(expected, actual);
    assert!(actual.interval_count > 0);
}

#[test]
fn overview_levels_answer_wide_ranges_exactly_and_cheaply() {
    // 40,000 short scopes and a few long ones on two threads.
    let mut events = Vec::new();
    for thread in [2_u16, 3] {
        for block in 0..40_u64 {
            let base = block * 10_000;
            events.push((thread, base, Some(CpuTimerRef::Spec(1))));
            for leaf in 0..500_u64 {
                let at = base + 1 + leaf * 19;
                events.push((thread, at, Some(CpuTimerRef::Spec(2))));
                events.push((thread, at + 1 + (leaf % 13), None));
            }
            events.push((thread, base + 9_990, None));
        }
    }
    let timeline = index_from_events(&[(1, "frame"), (2, "leaf")], &events, b"levels");
    let bytes = write(&timeline, Codec::Deflate);
    let index = open(&bytes);
    assert!(!index.manifest().levels.is_empty());
    let pages = index
        .manifest()
        .section(SectionKind::Pages)
        .unwrap()
        .stored_len;
    for (range, limit) in [
        (CycleRange::new(0, 400_000), 50),
        (CycleRange::new(0, 400_000), 80),
        (CycleRange::new(123_456, 345_678), 40),
        (CycleRange::new(5, 15), 3),
    ] {
        let before = index.source().stats();
        let actual = index
            .overview(&IntervalQuery {
                range: Some(range),
                thread_id: None,
                search: None,
                limit,
                approximate_count: false,
            })
            .unwrap();
        let read = index.source().stats().since(before);
        let expected = timeline
            .query_half_open(
                &CpuTimelineQuery {
                    start_cycle: Some(range.start_cycle),
                    end_cycle: Some(range.end_cycle),
                    thread_id: None,
                    search: None,
                    limit: Some(limit),
                },
                true,
            )
            .unwrap();
        assert_eq!(expected, actual.timeline, "{range:?}");
        if range.end_cycle - range.start_cycle > 100_000 {
            assert!(
                matches!(actual.source, OverviewSource::Level { .. }),
                "{:?}",
                actual.source
            );
            assert!(read.bytes < pages / 2, "{read:?} of {pages}");
        }
    }
}

#[test]
fn deep_stack_across_page_boundaries_matches_memory() {
    let depth = page_entries() as u64 * 2 + 300;
    let mut events = Vec::new();
    for level in 0..depth {
        events.push((2, level, Some(CpuTimerRef::Spec(1))));
    }
    for leaf in 0..(page_entries() as u64) {
        let at = depth + leaf * 2;
        events.push((2, at, Some(CpuTimerRef::Spec(2))));
        events.push((2, at + 1, None));
    }
    let unwind = depth + page_entries() as u64 * 2;
    for level in 0..depth {
        events.push((2, unwind + level, None));
    }
    let timeline = index_from_events(&[(1, "nested"), (2, "leaf")], &events, b"deep");
    for merge in [1, 2] {
        let bytes = write_with(
            &timeline,
            BuildOptions {
                page_merge: merge,
                ..BuildOptions::default()
            },
            None,
        );
        let index = open(&bytes);
        assert_eq!(disk_intervals(&index), memory_intervals(&timeline));
        let boundaries = index
            .directory()
            .unwrap()
            .iter()
            .map(|page| page.begin_cycle)
            .collect::<Vec<_>>();
        let mut ranges = vec![CycleRange::new(0, unwind + depth + 1)];
        for begin in boundaries {
            ranges.push(CycleRange::new(begin.saturating_sub(2), begin + 2));
        }
        assert_queries_match(&timeline, &index, &ranges);
        let leaves = index
            .instances(&InstanceQuery {
                scope: ScopeSelector::Name("leaf".into()),
                range: Some(CycleRange::new(depth, depth + 20)),
                thread_id: None,
                limit: 2,
                max_ancestors: 32,
            })
            .unwrap();
        assert_eq!(leaves.instance_count, 10);
        assert_eq!(leaves.instances[0].depth as u64, depth);
        assert_eq!(leaves.instances[0].ancestors.len(), 32);
        assert!(leaves.instances[0].ancestors_truncated);
        let nested = index
            .butterfly(&ButterflyQuery {
                scope: ScopeSelector::Name("nested".into()),
                range: None,
                thread_id: None,
                limit: 10,
            })
            .unwrap();
        assert_eq!(nested.instance_count, depth);
        let callers = nested
            .callers
            .iter()
            .map(|row| (row.spec_id, row.count))
            .collect::<Vec<_>>();
        assert!(callers.contains(&(Some(1), depth - 1)));
        assert!(callers.contains(&(None, 1)));
        let tree = index
            .call_tree(&CallTreeQuery {
                range: CycleRange::new(depth, depth + 10),
                thread_id: 2,
                max_depth: 3,
                max_children: 2,
                max_nodes: 10,
            })
            .unwrap();
        assert!(tree.truncated);
        assert_eq!(tree.roots[0].name, "nested");
        assert_eq!(tree.inclusive_cycles, 10);
    }
}

#[test]
fn empty_and_reversed_ranges_are_handled_like_memory() {
    let timeline = long_scope_timeline();
    let bytes = write(&timeline, Codec::Deflate);
    let index = open(&bytes);
    assert_queries_match(
        &timeline,
        &index,
        &[CycleRange::new(10, 10), CycleRange::new(20, 10)],
    );
    let empty = CycleRange::new(10, 10);
    assert!(matches!(
        index.instances(&InstanceQuery {
            scope: ScopeSelector::Name("child".into()),
            range: Some(empty),
            thread_id: None,
            limit: 1,
            max_ancestors: 1,
        }),
        Err(IndexError::InvalidQuery(_))
    ));
    assert!(matches!(
        index.butterfly(&ButterflyQuery {
            scope: ScopeSelector::Name("child".into()),
            range: Some(empty),
            thread_id: None,
            limit: 1,
        }),
        Err(IndexError::InvalidQuery(_))
    ));
    assert!(matches!(
        index.call_tree(&CallTreeQuery {
            range: empty,
            thread_id: 2,
            max_depth: 1,
            max_children: 1,
            max_nodes: 1,
        }),
        Err(IndexError::InvalidQuery(_))
    ));
    assert!(matches!(
        index.instances(&InstanceQuery {
            scope: ScopeSelector::Name("absent".into()),
            range: None,
            thread_id: None,
            limit: 1,
            max_ancestors: 1,
        }),
        Err(IndexError::NotFound(_))
    ));
    let bookmarks = index.bookmarks(Some(CycleRange::new(0, 10)), 10).unwrap();
    assert_eq!(bookmarks.bookmark_count, 1);
    assert_eq!(bookmarks.bookmarks[0].message, "first");
    let logs = index.logs(Some(CycleRange::new(10, 70_000)), 10).unwrap();
    assert_eq!(logs.message_count, 1);
    assert_eq!(logs.messages[0].format, "hello %d");
    assert_eq!(logs.messages[0].message, "hello 2");
}

#[test]
fn gpu_intervals_match_the_in_memory_gpu_index() {
    let mut builder = GpuTimelineIndexBuilder::new(1_000_000).capturing_all(true);
    let names = ["Draw", "Dispatch", "Copy"];
    for sequence in 0..6_000_u64 {
        let queue = (sequence % 3) as u32;
        let frame = (sequence % 5 != 0).then_some((sequence / 100) as u32);
        let start = 1_000 + sequence * 7 + u64::from(queue);
        let end = start + 3 + sequence % 11;
        if builder.note(frame, start, end) == SinkAppetite::WantsRecord {
            builder.record(
                GpuTimelineIntervalView {
                    queue_id: queue,
                    kind: if sequence % 4 == 0 {
                        GpuTimelineIntervalKind::Breadcrumb
                    } else {
                        GpuTimelineIntervalKind::Work
                    },
                    spec_id: (sequence % 2 == 0).then_some(sequence as u32 % 9),
                    name: names[sequence as usize % 3],
                    start_timestamp: start,
                    end_timestamp: end,
                    duration: end - start,
                },
                frame,
            );
        }
    }
    let gpu = builder.finish();
    let timeline = long_scope_timeline();
    let bytes = write_with(&timeline, BuildOptions::default(), Some(&gpu));
    let index = open(&bytes);
    for frame in gpu.frame_numbers().collect::<Vec<_>>() {
        for limit in [5, 10_000] {
            assert_eq!(
                gpu.query(frame, Some(limit)),
                index.gpu_frame(frame, limit).unwrap(),
                "frame {frame}"
            );
        }
    }
    let (_, captured) = gpu.captured();
    let range = CycleRange::new(10_000, 12_000);
    let expected = captured
        .iter()
        .filter(|interval| interval.queue_id == 1)
        .filter(|interval| {
            interval.start_timestamp < range.end_cycle && interval.end_timestamp > range.start_cycle
        })
        .count() as u64;
    let result = index
        .gpu_intervals(&GpuQuery {
            range: Some(range),
            queue_id: Some(1),
            limit: 5,
        })
        .unwrap();
    assert_eq!(result.interval_count, expected);
    assert!(result.truncated);
    assert_eq!(result.intervals.len(), 5);
    assert!(result.intervals.iter().all(|row| row.queue_id == 1));
    let all = index.gpu_intervals(&GpuQuery::default()).unwrap();
    assert_eq!(all.interval_count, captured.len() as u64);
}

#[test]
fn plan_supply_session_matches_the_direct_reader_in_small_steps() {
    let timeline = long_scope_timeline();
    let bytes = write(&timeline, Codec::Deflate);
    let index = open(&bytes);
    let requests = [
        IndexRequest::Manifest,
        IndexRequest::Intervals(IntervalQuery {
            range: Some(CycleRange::new(40_000, 40_200)),
            thread_id: None,
            search: None,
            limit: 20,
            approximate_count: false,
        }),
        IndexRequest::Overview(IntervalQuery {
            range: None,
            thread_id: None,
            search: None,
            limit: 25,
            approximate_count: false,
        }),
        IndexRequest::TimerStats(CpuTimerStatsQuery {
            start_cycle: Some(30_000),
            end_cycle: Some(60_000),
            ..CpuTimerStatsQuery::default()
        }),
        IndexRequest::Instances(InstanceQuery {
            scope: ScopeSelector::Name("child".into()),
            range: Some(CycleRange::new(1_000, 9_000)),
            thread_id: None,
            limit: 4,
            max_ancestors: 4,
        }),
        IndexRequest::Butterfly(ButterflyQuery {
            scope: ScopeSelector::Name("outer".into()),
            range: Some(CycleRange::new(1_000, 9_000)),
            thread_id: None,
            limit: 4,
        }),
        IndexRequest::CallTree(CallTreeQuery {
            range: CycleRange::new(1_000, 2_000),
            thread_id: 2,
            max_depth: 3,
            max_children: 3,
            max_nodes: 20,
        }),
        IndexRequest::Bookmarks {
            range: None,
            limit: 5,
        },
        IndexRequest::Logs {
            range: None,
            limit: 5,
        },
    ];
    let mut session = IndexSession::new(bytes.len() as u64);
    let mut stats = ReadStats::default();
    for request in &requests {
        let expected = index.execute(request).unwrap();
        let mut rounds = 0;
        let actual = loop {
            match session.run(request).unwrap() {
                Step::Done(response) => break response,
                Step::Need(needed) => {
                    rounds += 1;
                    assert!(rounds < 50, "session does not converge");
                    assert_eq!(session.run(request).unwrap(), Step::Need(needed.clone()));
                    assert_eq!(session.stats(), stats);
                    // Supply only the first requested range per round.
                    let range = needed[0];
                    let start = range.offset as usize;
                    session.supply(
                        range.offset,
                        bytes[start..start + range.len as usize].to_vec(),
                    );
                    stats.requests += 1;
                    stats.round_trips += 1;
                    stats.bytes += range.len;
                }
            }
        };
        assert_eq!(expected, actual, "{request:?}");
        assert_eq!(session.stats(), stats);
    }
    assert!(stats.round_trips > requests.len() as u64);
    assert!(session.manifest().is_some());
}

#[test]
fn session_merges_overlapping_nested_and_touching_supplies() {
    let timeline = index_from_events(
        &[(1, "work")],
        &[(2, 10, Some(CpuTimerRef::Spec(1))), (2, 20, None)],
        b"overlap",
    );
    let bytes = write(&timeline, Codec::Deflate);
    let query = IndexRequest::Intervals(IntervalQuery::default());
    let expected = open(&bytes).execute(&query).unwrap();
    let tail = bytes.len() - super::format::TRAILER_LEN;
    let mut session = IndexSession::new(bytes.len() as u64);
    let ranges = [
        tail..bytes.len(),
        tail..tail + 1,
        tail + 2..tail + 4,
        0..tail / 2,
        tail / 2..tail - 2,
        tail - 5..tail + 6,
    ];
    let supplied_bytes = ranges.iter().map(|range| range.len() as u64).sum();
    for range in &ranges {
        session.supply(range.start as u64, bytes[range.clone()].to_vec());
    }
    assert_eq!(session.run(&query).unwrap(), Step::Done(expected));
    assert_eq!(
        session.stats(),
        ReadStats {
            requests: ranges.len() as u64,
            round_trips: 1,
            bytes: supplied_bytes,
        }
    );
}

#[test]
fn session_keeps_decoded_pages_when_the_following_metadata_read_needs_a_retry() {
    let timeline = index_from_events_with_metadata(
        &[(1, "work")],
        &[(10, 1, Some("rendered name"))],
        &[(2, 10, Some(CpuTimerRef::Metadata(10))), (2, 20, None)],
        b"retry",
    );
    let bytes = write(&timeline, Codec::Deflate);
    let request = IndexRequest::Intervals(IntervalQuery {
        limit: 10,
        ..IntervalQuery::default()
    });
    let mut session = IndexSession::new(bytes.len() as u64);
    let index = open(&bytes);
    let mut stats = ReadStats::default();
    let mut decoded_before_retry = None;
    let mut saw_batch = false;
    for _ in 0..10 {
        match session.run(&request).unwrap() {
            Step::Need(ranges) => {
                saw_batch |= ranges.len() > 1;
                if let Some(profile) = session.read_profile()
                    && profile.page_decode_ms > 0.0
                {
                    decoded_before_retry = Some(profile.page_decode_ms);
                    assert_eq!(session.run(&request).unwrap(), Step::Need(ranges.clone()));
                    assert_eq!(
                        session.read_profile().unwrap().page_decode_ms,
                        profile.page_decode_ms
                    );
                }
                for range in ranges {
                    let start = range.offset as usize;
                    session.supply(
                        range.offset,
                        bytes[start..start + range.len as usize].to_vec(),
                    );
                    stats.requests += 1;
                    stats.bytes += range.len;
                }
                stats.round_trips += 1;
            }
            Step::Done(result) => {
                assert!(saw_batch);
                assert_eq!(result, index.execute(&request).unwrap());
                assert_eq!(session.stats(), stats);
                assert_eq!(
                    session.read_profile().unwrap().page_decode_ms,
                    decoded_before_retry.expect("a metadata round follows page decoding")
                );
                return;
            }
        }
    }
    panic!("session did not finish");
}

#[test]
fn auto_build_reuses_rebuilds_and_falls_back_to_the_cache() {
    let dir = temp_dir("auto");
    let cache = dir.join("cache");
    let trace = dir.join("work.utrace");
    std::fs::write(&trace, fixture_bytes(COMPARISON_WORK)).unwrap();
    let options = LocateOptions {
        cache_dir: Some(cache.clone()),
        ..LocateOptions::default()
    };
    let mut reasons = Vec::new();
    let first = open_for_trace(&trace, &options, |reason, _| reasons.push(reason.clone())).unwrap();
    assert_eq!(first.built.as_ref().unwrap().reason, BuildReason::Missing);
    assert!(!first.built.as_ref().unwrap().used_cache_directory);
    assert_eq!(first.path, default_index_path(&trace));
    drop(first);
    let second = open_for_trace(&trace, &options, |_, _| panic!("no rebuild")).unwrap();
    assert!(second.built.is_none());
    drop(second);
    // A different trace at the same path makes the index stale.
    std::fs::write(&trace, fixture_bytes(NORMAL_PROLOGUE_WORK)).unwrap();
    let third = open_for_trace(&trace, &options, |_, _| {}).unwrap();
    assert_eq!(third.built.as_ref().unwrap().reason, BuildReason::Stale);
    drop(third);
    // A version-1 index is rebuilt, not an error.
    std::fs::write(&trace, fixture_bytes(COMPARISON_WORK)).unwrap();
    std::fs::write(default_index_path(&trace), version_one_index()).unwrap();
    let fourth = open_for_trace(&trace, &options, |_, _| {}).unwrap();
    assert_eq!(
        fourth.built.as_ref().unwrap().reason,
        BuildReason::OtherFormatVersion(1)
    );
    drop(fourth);
    // An unwritable destination falls back to the cache directory.
    std::fs::remove_file(default_index_path(&trace)).unwrap();
    std::fs::create_dir(default_index_path(&trace)).unwrap();
    let fifth = open_for_trace(&trace, &options, |_, _| {}).unwrap();
    let built = fifth.built.as_ref().unwrap();
    assert!(built.used_cache_directory);
    assert!(fifth.path.starts_with(&cache));
    drop(fifth);
    let sixth = open_for_trace(&trace, &options, |_, _| panic!("cache index is fresh")).unwrap();
    assert!(sixth.path.starts_with(&cache));
    drop(sixth);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn read_only_trace_directories_use_the_cache() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("readonly");
    let traces = dir.join("traces");
    std::fs::create_dir(&traces).unwrap();
    let trace = traces.join("work.utrace");
    std::fs::write(&trace, fixture_bytes(COMPARISON_WORK)).unwrap();
    std::fs::set_permissions(&traces, std::fs::Permissions::from_mode(0o555)).unwrap();
    let options = LocateOptions {
        cache_dir: Some(dir.join("cache")),
        ..LocateOptions::default()
    };
    let opened = open_for_trace(&trace, &options, |_, _| {});
    std::fs::set_permissions(&traces, std::fs::Permissions::from_mode(0o755)).unwrap();
    let opened = opened.unwrap();
    assert!(opened.built.unwrap().used_cache_directory);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A minimal file with a version-1 trailer.
fn version_one_index() -> Vec<u8> {
    let mut bytes = b"UTRCIDX\0".to_vec();
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&16_u64.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.extend_from_slice(b"UTRCIDXE");
    bytes
}

#[test]
fn old_indexes_are_rejected_cleanly() {
    assert!(matches!(
        TraceIndex::open(MemorySource(version_one_index())),
        Err(IndexError::UnsupportedVersion(1))
    ));
    let mut v2 = version_one_index();
    let version = v2.len() - 16;
    v2[version..version + 4].copy_from_slice(&2_u32.to_le_bytes());
    assert!(matches!(
        TraceIndex::open(MemorySource(v2)),
        Err(IndexError::UnsupportedVersion(2))
    ));
}

#[test]
fn stale_sources_are_rejected_for_explicit_indexes() {
    let dir = temp_dir("stale");
    let trace = dir.join("stale.utrace");
    std::fs::write(&trace, fixture_bytes(COMPARISON_WORK)).unwrap();
    let output = dir.join("explicit.utidx");
    build_index(&trace, &output, BuildOptions::default()).unwrap();
    let index = TraceIndex::open(FileSource::open(&output).unwrap()).unwrap();
    index
        .check_source(&trace, SourceCheckMode::Sampled)
        .unwrap();
    let mut changed = fixture_bytes(COMPARISON_WORK);
    let middle = changed.len() / 2;
    changed[middle] ^= 0x55;
    std::fs::write(&trace, &changed).unwrap();
    for mode in [SourceCheckMode::Sampled, SourceCheckMode::Full] {
        match index.check_source(&trace, mode) {
            Err(IndexError::Stale(stale)) => {
                assert_eq!(stale.expected_bytes, stale.actual_bytes);
                assert_ne!(stale.expected_hash, stale.actual_hash);
            }
            other => panic!("expected a stale error, got {other:?}"),
        }
    }
    drop(index);
    let _ = std::fs::remove_dir_all(&dir);
}

fn exercise<S: RangeSource>(index: &TraceIndex<S>) {
    let _ = index.intervals(&IntervalQuery::default());
    let _ = index.overview(&IntervalQuery {
        limit: 10,
        ..IntervalQuery::default()
    });
    let _ = index.timer_stats(&CpuTimerStatsQuery::default());
    let _ = index.instances(&InstanceQuery {
        scope: ScopeSelector::Name("child".into()),
        range: Some(CycleRange::new(0, 50_000)),
        thread_id: None,
        limit: 3,
        max_ancestors: 3,
    });
    let _ = index.butterfly(&ButterflyQuery {
        scope: ScopeSelector::Contains("o".into()),
        range: None,
        thread_id: Some(2),
        limit: 3,
    });
    let _ = index.call_tree(&CallTreeQuery {
        range: CycleRange::new(0, 1_000_000),
        thread_id: 2,
        max_depth: 4,
        max_children: 4,
        max_nodes: 20,
    });
    let _ = index.frames();
    let _ = index.bookmarks(None, 5);
    let _ = index.logs(None, 5);
    let _ = index.gpu_intervals(&GpuQuery::default());
}

#[test]
fn truncated_and_corrupted_indexes_fail_without_panicking() {
    let mut events = Vec::new();
    for scope in 0..1_200_u64 {
        events.push((2, scope * 10, Some(CpuTimerRef::Spec(1))));
        events.push((
            2,
            scope * 10 + 1,
            Some(CpuTimerRef::Metadata(scope as u32 % 50)),
        ));
        events.push((2, scope * 10 + 2, None));
        events.push((2, scope * 10 + 5, None));
    }
    let names = (0..50_u32)
        .map(|id| format!("name {id}"))
        .collect::<Vec<_>>();
    let metadata = names
        .iter()
        .enumerate()
        .map(|(id, name)| (id as u32, 2, Some(name.as_str())))
        .collect::<Vec<_>>();
    let timeline = index_from_events_with_metadata(
        &[(1, "outer"), (2, "child")],
        &metadata,
        &events,
        b"small",
    );
    let lossy = BuildOptions {
        codec: Codec::Raw,
        ..lossy_options()
    };
    let variants = [Codec::Deflate, Codec::Lz4, Codec::Raw]
        .into_iter()
        .map(|codec| write(&timeline, codec))
        .chain([write_with(&timeline, lossy, None)]);
    for bytes in variants {
        for cut in [
            0,
            1,
            16,
            31,
            bytes.len() / 3,
            bytes.len() / 2,
            bytes.len() - 1,
        ] {
            assert!(
                TraceIndex::open(MemorySource(&bytes[..cut])).is_err(),
                "truncated to {cut} bytes"
            );
        }
        // Damage to the pages, spec catalog and directory must be reported.
        let pristine = TraceIndex::open(MemorySource(bytes.as_slice())).unwrap();
        let pages = pristine.manifest().section(SectionKind::Pages).unwrap();
        let mut guarded = vec![(pages.offset, pages.offset + pages.stored_len)];
        for kind in [SectionKind::SpecCatalog, SectionKind::PageDirectory] {
            let section = pristine.manifest().section(kind).unwrap();
            guarded.push((section.offset, section.offset + section.stored_len));
        }
        // Every byte of the tail (manifest, trailer, sections) and every
        // fifth byte before it; queries are slow in debug builds.
        let tail = bytes.len().saturating_sub(4_096);
        let mut damaged_queries = 0;
        for position in (0..bytes.len()).filter(|position| *position >= tail || position % 5 == 0) {
            let mut damaged = bytes.clone();
            damaged[position] ^= 0xa5;
            if let Ok(index) = TraceIndex::open(MemorySource(damaged.as_slice())) {
                exercise(&index);
                damaged_queries += 1;
                let at = position as u64;
                if guarded.iter().any(|(start, end)| at >= *start && at < *end) {
                    assert!(
                        index.intervals(&IntervalQuery::default()).is_err(),
                        "damage at {position} went unnoticed"
                    );
                }
            }
        }
        assert!(damaged_queries > 0);
    }
}

#[test]
fn checksums_catch_every_single_word_change() {
    let data = (0..1_000_u32)
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    let reference = checksum(&data);
    for position in (0..data.len()).step_by(3) {
        let mut changed = data.clone();
        changed[position] ^= 0x01;
        assert_ne!(checksum(&changed), reference, "{position}");
    }
    assert_ne!(checksum(&data[..data.len() - 1]), reference);
}

#[test]
fn deflate_requires_exact_input_and_output_lengths() {
    use super::format::{inflate, try_compress};

    let raw = vec![b'a'; 24 * 1024];
    let stored = try_compress(&raw, Codec::Deflate).unwrap().unwrap();
    assert_eq!(
        inflate(Codec::Deflate, stored.clone(), raw.len(), "test").unwrap(),
        raw
    );
    assert!(inflate(Codec::Deflate, stored.clone(), raw.len() - 1, "test").is_err());
    assert!(inflate(Codec::Deflate, stored.clone(), raw.len() + 1, "test").is_err());
    assert!(
        inflate(
            Codec::Deflate,
            stored[..stored.len() - 1].to_vec(),
            raw.len(),
            "test"
        )
        .is_err()
    );
    let mut trailing = stored;
    trailing.push(0);
    assert!(inflate(Codec::Deflate, trailing, raw.len(), "test").is_err());
}

#[test]
fn file_provided_counts_are_bounded_before_allocation() {
    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        page_version: u32::from(PAGE_FORMAT_VERSION),
        blob_codec: Codec::Deflate,
        builder: "test".into(),
        source: SourceRecord {
            name: "x".into(),
            bytes: 1,
            fingerprint: 2,
            sample_hash: 3,
        },
        cycle_frequency: None,
        begin_cycle: None,
        end_cycle: None,
        begin_count: 0,
        completed_scope_count: 0,
        dashboard_interval_count: 0,
        page_count: 0,
        entry_count: 0,
        page_merge: 1,
        scope_row_cap: 8_192,
        sections: Vec::new(),
        threads: Vec::new(),
        levels: Vec::new(),
        kept_windows: Vec::new(),
        cycle_quantum: None,
        scope_elision: None,
    };
    let bytes = encode_manifest(&manifest);
    assert_eq!(decode_manifest(&bytes, 1_000).unwrap(), manifest);
    let len = bytes.len();
    lossy_manifest_tail_round_trips(&manifest);
    assert_eq!(decode_manifest(&bytes[..len - 4], 1_000).unwrap(), manifest);
    let mut windowed = manifest.clone();
    windowed.kept_windows = vec![CycleRange::new(10, 20), CycleRange::new(20, 30)];
    assert_eq!(
        decode_manifest(&encode_manifest(&windowed), 1_000).unwrap(),
        windowed
    );
    for windows in [
        vec![CycleRange::new(20, 20)],
        vec![CycleRange::new(20, 10)],
        vec![CycleRange::new(10, 20), CycleRange::new(19, 30)],
        vec![CycleRange::new(30, 40), CycleRange::new(10, 20)],
    ] {
        windowed.kept_windows = windows;
        assert!(decode_manifest(&encode_manifest(&windowed), 1_000).is_err());
    }
    // Section, thread, level and window counts are the last four u32 fields.
    for (field, value) in [
        (len - 16, u32::MAX),
        (len - 16, 1_000),
        (len - 12, 60_000),
        (len - 12, u32::MAX),
        (len - 8, 17),
        (len - 8, 3),
        (len - 4, 4_097),
        (len - 4, 1),
    ] {
        let mut patched = bytes.clone();
        patched[field..field + 4].copy_from_slice(&value.to_le_bytes());
        assert!(
            decode_manifest(&patched, 1_000).is_err(),
            "{field} = {value}"
        );
    }
    // A directory entry claiming a huge page is rejected before any read.
    let mut entry = Vec::new();
    for value in [0_u64, 0, 16] {
        entry.extend_from_slice(&value.to_le_bytes());
    }
    for value in [100_u32, u32::MAX] {
        entry.extend_from_slice(&value.to_le_bytes());
    }
    entry.extend_from_slice(&0_u64.to_le_bytes());
    for value in [1_u32, 1, 1, 0] {
        entry.extend_from_slice(&value.to_le_bytes());
    }
    let mut cursor = super::format::Cursor::new(&entry);
    assert!(decode_directory_entry(&mut cursor, 1_000, Codec::Deflate).is_err());
}

/// The lossy tail follows the kept windows: exact manifests end before it,
/// and older v3 manifests (ending at levels or windows) still decode.
fn lossy_manifest_tail_round_trips(exact: &Manifest) {
    use std::num::NonZeroU64;
    let exact_bytes = encode_manifest(exact);
    for (quantum, elision) in [
        (Some(250), None),
        (None, Some((50, 0))),
        (Some(10), Some((50, 1_234))),
    ] {
        let mut lossy = exact.clone();
        lossy.kept_windows = vec![CycleRange::new(10, 20)];
        lossy.cycle_quantum = quantum.and_then(NonZeroU64::new);
        lossy.scope_elision = elision.map(|(min, count)| ScopeElision {
            min_cycles: NonZeroU64::new(min).unwrap(),
            elided_scope_count: count,
        });
        let bytes = encode_manifest(&lossy);
        assert_eq!(decode_manifest(&bytes, 1_000).unwrap(), lossy);
        assert_eq!(lossy.page_quantum().get(), quantum.unwrap_or(1));
        let reduction = lossy.reduction().unwrap();
        assert_eq!(reduction.quantum.get(), quantum.unwrap_or(1));
        // Without the 24-byte tail it is the windowed exact manifest.
        let mut windowed = lossy.clone();
        windowed.cycle_quantum = None;
        windowed.scope_elision = None;
        assert_eq!(
            decode_manifest(&bytes[..bytes.len() - 24], 1_000).unwrap(),
            windowed
        );
        assert!(windowed.reduction().is_none());
        // A partial tail is damage.
        assert!(decode_manifest(&bytes[..bytes.len() - 8], 1_000).is_err());
        let json = serde_json::to_value(&lossy).unwrap();
        assert_eq!(json.get("cycle_quantum").is_some(), quantum.is_some());
        assert_eq!(json.get("scope_elision").is_some(), elision.is_some());
    }
    let json = serde_json::to_value(exact).unwrap();
    assert!(json.get("cycle_quantum").is_none() && json.get("scope_elision").is_none());
    // Quantum 0 or beyond the limit, and elided scopes without a minimum.
    let tail = |quantum: u64, min: u64, elided: u64| {
        let mut bytes = exact_bytes.clone();
        for value in [quantum, min, elided] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes
    };
    assert!(decode_manifest(&tail(0, 5, 0), 1_000).is_err());
    assert!(decode_manifest(&tail((1 << 40) + 1, 5, 0), 1_000).is_err());
    assert!(decode_manifest(&tail(1, 0, 3), 1_000).is_err());
    // A tail that reduces nothing decodes as exact.
    assert_eq!(decode_manifest(&tail(1, 0, 0), 1_000).unwrap(), *exact);
}

/// Records every range a reader asks for.
struct Recording<'a> {
    bytes: &'a [u8],
    log: Mutex<Vec<(u64, usize)>>,
}

impl RangeSource for Recording<'_> {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read_range(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.log.lock().unwrap().push((offset, len));
        MemorySource(self.bytes).read_range(offset, len)
    }
}

#[test]
fn byte_range_accounting_matches_what_queries_need() {
    let timeline = long_scope_timeline();
    let bytes = write(&timeline, Codec::Deflate);
    let index = open(&bytes);
    let opened = index.source().stats();
    let manifest_len = u32::from_le_bytes(
        bytes[bytes.len() - 24..bytes.len() - 20]
            .try_into()
            .unwrap(),
    );
    assert_eq!(opened.requests, 2);
    assert_eq!(opened.round_trips, 2);
    assert_eq!(opened.bytes, 32 + u64::from(manifest_len));

    // Opening touches no page, section or blob bytes.
    let recording = Recording {
        bytes: &bytes,
        log: Mutex::new(Vec::new()),
    };
    let recorded = TraceIndex::open(&recording).unwrap();
    let open_ranges = recording.log.lock().unwrap().clone();
    let first_section = recorded
        .manifest()
        .sections
        .iter()
        .map(|section| section.offset + section.stored_len)
        .max()
        .unwrap();
    for (offset, _) in open_ranges {
        assert!(offset >= first_section, "open read {offset}");
    }

    // A range query reads the spec catalog and directory once, in one round
    // trip, then exactly the pages of its window, then the metadata blocks
    // of rows it shows.
    // No metadata timer in this range, so no names are read.
    let query = IntervalQuery {
        range: Some(CycleRange::new(50_001, 50_008)),
        thread_id: Some(2),
        search: None,
        limit: 10,
        approximate_count: false,
    };
    index.intervals(&query).unwrap();
    let first = index.source().stats().since(opened);
    let manifest = index.manifest();
    let core = [SectionKind::SpecCatalog, SectionKind::PageDirectory]
        .iter()
        .map(|kind| manifest.section(*kind).unwrap().stored_len)
        .sum::<u64>();
    let thread = manifest
        .threads
        .iter()
        .find(|thread| thread.thread_id == 2)
        .unwrap();
    let window = index.window(thread, 50_001, 50_008).unwrap();
    let page_bytes = window
        .clone()
        .map(|ordinal| u64::from(index.directory().unwrap()[ordinal].blob.stored_len))
        .sum::<u64>();
    assert_eq!(first.requests, 2 + window.len() as u64);
    assert_eq!(first.round_trips, 2);
    assert_eq!(first.bytes, core + page_bytes);
    let before = index.source().stats();
    index.intervals(&query).unwrap();
    let second = index.source().stats().since(before);
    assert_eq!(second, ReadStats::default());
}

#[test]
fn decoded_page_cache_fetches_only_distinct_misses_in_requested_order() {
    let bytes = write(&long_scope_timeline(), Codec::Deflate);
    let index = open(&bytes);
    let first = index.load_pages(&[0]).unwrap();
    let before = index.source().stats();
    let mixed = index.load_pages(&[1, 0, 1]).unwrap();
    let read = index.source().stats().since(before);
    assert_eq!(read.requests, 1);
    assert_eq!(read.round_trips, 1);
    assert_eq!(
        read.bytes,
        u64::from(index.directory().unwrap()[1].blob.stored_len)
    );
    assert!(std::sync::Arc::ptr_eq(&mixed.pages[1], &first.pages[0]));
    assert!(std::sync::Arc::ptr_eq(&mixed.pages[0], &mixed.pages[2]));
    let before = index.source().stats();
    let profile = index.profile();
    let cached = index.load_pages(&[1, 0]).unwrap();
    assert!(std::sync::Arc::ptr_eq(&mixed.pages[0], &cached.pages[0]));
    assert_eq!(index.source().stats(), before);
    assert_eq!(index.profile(), profile);
}

#[test]
fn decoded_cache_evicts_the_least_recently_used_entry_by_weight() {
    use std::sync::Arc;

    let mut cache = super::cache::DecodeCache::new(6_000);
    cache.insert(1, Arc::new(vec![0_u8; 2_000]), 2_000);
    cache.insert(2, Arc::new(vec![0_u8; 2_000]), 2_000);
    assert!(cache.get(1).is_some());
    cache.insert(3, Arc::new(vec![0_u8; 2_000]), 2_000);
    assert!(cache.get(2).is_none());
    assert!(cache.get(1).is_some());
    assert!(cache.get(3).is_some());
    cache.insert(4, Arc::new(vec![0_u8; 7_000]), 7_000);
    assert!(cache.get(4).is_none());
    assert!(cache.get(1).is_some());
    assert!(cache.get(3).is_some());
}

#[test]
fn inactive_threads_read_no_pages_and_long_closed_scopes_span_middle() {
    let timeline = index_from_events(
        &[(1, "work")],
        &[
            (2, 10, Some(CpuTimerRef::Spec(1))),
            (2, 20, None),
            (2, 20, Some(CpuTimerRef::Spec(1))),
            (2, 20, None),
            (3, 5, Some(CpuTimerRef::Spec(1))),
            (3, 110, None),
            // Thread 5 opens a scope that never closes: dropped, adds no time.
            (5, 5, Some(CpuTimerRef::Spec(1))),
            (4, 100, Some(CpuTimerRef::Spec(1))),
            (4, 110, None),
        ],
        b"inactive",
    );
    assert_eq!(timeline.unterminated_scopes_dropped(), 1);
    let bytes = write(&timeline, Codec::Deflate);
    let index = open(&bytes);
    index.directory().unwrap();
    let middle = CycleRange::new(30, 50);
    for thread_id in [2, 4] {
        let before = index.source().stats();
        let result = index
            .intervals(&IntervalQuery {
                range: Some(middle),
                thread_id: Some(thread_id),
                ..IntervalQuery::default()
            })
            .unwrap();
        assert!(result.intervals.is_empty());
        assert_eq!(index.source().stats(), before);
    }
    let before = index.source().stats();
    let result = index
        .intervals(&IntervalQuery {
            range: Some(middle),
            ..IntervalQuery::default()
        })
        .unwrap();
    assert_eq!(index.source().stats().since(before).requests, 1);
    assert_eq!(result.interval_count, 1);
    assert_eq!(result.intervals[0].thread_id, 3);
    assert_eq!(result.intervals[0].end_cycle, middle.end_cycle);
    assert_queries_match(
        &timeline,
        &index,
        &[
            middle,
            CycleRange::new(19, 20),
            CycleRange::new(19, 21),
            CycleRange::new(20, 20),
            CycleRange::new(20, 21),
            CycleRange::new(90, 100),
            CycleRange::new(100, 110),
        ],
    );
}

#[test]
fn overview_upper_bound_uses_no_boundary_page_reads() {
    let bytes = write(&long_scope_timeline(), Codec::Deflate);
    let query = IntervalQuery {
        range: Some(CycleRange::new(20_000, 60_000)),
        limit: 1,
        ..IntervalQuery::default()
    };
    let recording = Recording {
        bytes: &bytes,
        log: Mutex::default(),
    };
    let index = TraceIndex::open(&recording).unwrap();
    let pages = index.manifest().section(SectionKind::Pages).unwrap();
    let page_reads = || {
        recording
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|(offset, _)| (pages.offset..pages.offset + pages.stored_len).contains(offset))
            .count()
    };
    let approx_query = IntervalQuery {
        approximate_count: true,
        ..query.clone()
    };
    let approximate = index.overview(&approx_query).unwrap();
    assert!(matches!(approximate.source, OverviewSource::Level { .. }));
    assert_eq!(page_reads(), 0);
    let reads = recording.log.lock().unwrap().len();
    let profile = index.profile();
    assert_eq!(index.overview(&approx_query).unwrap(), approximate);
    assert_eq!(recording.log.lock().unwrap().len(), reads);
    assert_eq!(index.profile(), profile);
    let exact = index.overview(&query).unwrap();
    assert!(page_reads() > 0);
    assert_eq!(exact.source, approximate.source);
    assert_eq!(exact.timeline.intervals, approximate.timeline.intervals);
    assert!(approximate.timeline.interval_count > exact.timeline.interval_count);
    assert!(approximate.timeline.truncated);

    let narrow = IntervalQuery {
        range: Some(CycleRange::new(20_000, 20_004)),
        limit: 100,
        ..approx_query
    };
    let fallback = index.overview(&narrow).unwrap();
    assert_eq!(fallback.source, OverviewSource::Pages);
    assert_eq!(
        fallback,
        index
            .overview(&IntervalQuery {
                approximate_count: false,
                ..narrow
            })
            .unwrap()
    );
}

#[test]
fn frequent_instance_continuations_fetch_multiple_pages_per_round() {
    let mut events = vec![
        (2, 0, Some(CpuTimerRef::Spec(3))),
        (2, 0, Some(CpuTimerRef::Spec(1))),
    ];
    let end = (page_entries() * 20) as u64;
    for cycle in (1..end).step_by(2) {
        events.push((2, cycle, Some(CpuTimerRef::Spec(2))));
        events.push((2, cycle + 1, None));
    }
    events.push((2, end + 1, None));
    let thread_end = end + (page_entries() * 2) as u64;
    for cycle in (end + 2..thread_end).step_by(2) {
        events.push((2, cycle, Some(CpuTimerRef::Spec(2))));
        events.push((2, cycle + 1, None));
    }
    events.push((2, thread_end + 1, None));
    let timeline = index_from_events(
        &[(1, "long"), (2, "filler"), (3, "ambient")],
        &events,
        b"continuation",
    );
    let bytes = write(&timeline, Codec::Deflate);
    let source = Recording {
        bytes: &bytes,
        log: Mutex::default(),
    };
    let index = TraceIndex::open(CountingSource::new(&source)).unwrap();
    let query = InstanceQuery {
        scope: ScopeSelector::SpecId(1),
        range: Some(CycleRange::new(1, 2)),
        thread_id: Some(2),
        limit: 10,
        max_ancestors: 4,
    };
    let before = index.source().stats();
    let found = index.instances(&query).unwrap();
    let read = index.source().stats().since(before);
    assert_eq!(found.instance_count, 1);
    assert_eq!(found.instances[0].begin_cycle, 0);
    assert_eq!(found.instances[0].end_cycle, end + 1);
    assert!(found.instances[0].terminated);
    assert!(read.requests >= 20);
    assert!(read.round_trips <= 10, "{read:?}");
    let directory = index.directory().unwrap();
    let trailing = directory
        .iter()
        .filter(|page| page.begin_cycle > end + 1)
        .collect::<Vec<_>>();
    assert!(!trailing.is_empty());
    let log = source.log.lock().unwrap();
    assert!(
        trailing
            .iter()
            .all(|page| !log.contains(&page.blob.range()))
    );
    drop(log);
    let before = index.source().stats();
    assert_eq!(index.instances(&query).unwrap(), found);
    assert_eq!(
        index.source().stats().since(before).requests,
        1,
        "only postings bytes remain uncached"
    );
}

/// A capture shaped like a short benchmark run: a steady regime, a slow
/// regime, and one outlier frame, on a named game thread with a worker.
fn synthetic_run_trace() -> Vec<u8> {
    use crate::utrace_test_trace::{B, Batch, TraceBuilder};
    const GAME: u16 = 2;
    const WORKER: u16 = 3;
    // 10 MHz: 1 ms is 10,000 cycles.
    const MS: u64 = 10_000;
    let mut trace = TraceBuilder::new();
    trace.thread_name(GAME, "GameThread");
    trace.thread_name(WORKER, "Foreground Worker #0");
    // Deterministic jitter, so pages compress like real ones rather than to
    // nothing.
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut jitter = move |range: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % range.max(1)
    };
    let mut cycle = B;
    for frame in 0..120_u64 {
        let duration = match frame {
            90 => 140 * MS,
            40..=69 => 33 * MS,
            _ => 16 * MS + (frame % 5) * MS / 10,
        };
        let begin = cycle;
        let end = begin + duration;
        trace.frame(GAME, true, begin);
        // Outer spans the frame; Child calls fill most of it; slow frames
        // add a Long call.
        let mut game = Batch::default().enter(begin + 10, 1);
        let children = 400_u64;
        let work = duration * 7 / 10;
        let step = work / children;
        for child in 0..children {
            let at = begin + 100 + child * step + jitter(step / 8);
            game = game.enter(at, 2).leave(at + step / 2 + jitter(step / 4));
        }
        let mut at = begin + 200 + work;
        if duration > 30 * MS {
            game = game.enter(at, 3).leave(at + duration / 5);
            at += duration / 5 + 10;
        }
        let _ = at;
        game = game.leave(end - 50);
        trace.batch(GAME, game);
        let mut worker = Batch::default();
        for task in 0..100_u64 {
            let at = begin + 500 + task * (duration / 120) + jitter(duration / 400);
            worker = worker
                .enter(at, 5)
                .leave(at + duration / 400 + jitter(duration / 400));
        }
        trace.batch(WORKER, worker);
        trace.frame(GAME, false, end);
        cycle = end + 20;
    }
    trace.build()
}

#[test]
fn auto_windows_preserve_full_capture_summaries_and_window_queries() {
    let dir = temp_dir("auto-windows");
    let trace = dir.join("synthetic-run.utrace");
    std::fs::write(&trace, synthetic_run_trace()).unwrap();
    let mut decoded = super::build::decode_trace(&trace, true).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let options = BuildOptions {
        windows: WindowSelection::AutoDigest,
        slim_dashboard: true,
        ..BuildOptions::default()
    };
    let mut full = Vec::new();
    let mut windowed = Vec::new();
    write_index(
        &decoded.write_input(),
        BuildOptions {
            windows: WindowSelection::All,
            ..options.clone()
        },
        &mut full,
    )
    .unwrap();
    write_index(&decoded.write_input(), options.clone(), &mut windowed).unwrap();
    let full = open(&full);
    let windowed = open(&windowed);
    assert!(windowed.manifest().kept_windows.len() > 1);
    assert_eq!(
        windowed.manifest().kept_windows,
        decoded
            .digest
            .as_ref()
            .unwrap()
            .windows
            .iter()
            .map(|window| CycleRange::new(window.start_cycle, window.end_cycle))
            .collect::<Vec<_>>(),
    );
    assert!(windowed.manifest().entry_count < full.manifest().entry_count);
    assert_eq!(windowed.frames().unwrap(), full.frames().unwrap());
    for section in [
        SectionKind::Digest,
        SectionKind::Dashboard,
        SectionKind::Inventory,
    ] {
        let expected = full.json_section(section).unwrap();
        assert!(expected.is_some());
        assert_eq!(windowed.json_section(section).unwrap(), expected);
    }
    assert_window_parity(&full, &windowed);
    assert!(matches!(
        write_index(
            &decoded.write_input(),
            BuildOptions { embed_digest: false, ..options.clone() },
            io::sink()
        ),
        Err(IndexError::InvalidQuery(message)) if message.contains("--no-digest")
    ));
    decoded.digest.as_mut().unwrap().windows.clear();
    assert!(matches!(
        write_index(&decoded.write_input(), options, io::sink()),
        Err(IndexError::InvalidQuery(message)) if message.contains("selected no windows")
    ));
}

/// The web end-to-end tests read this index by HTTP range requests and as a
/// local file. Regenerate it with
/// `UTRACE_UPDATE_WEB_BUNDLE=1 cargo test --lib web_index_fixture`.
#[test]
fn web_index_fixture_matches_the_builder() {
    let dir = temp_dir("web-index-fixture");
    let trace_path = dir.join("synthetic-run.utrace");
    std::fs::write(&trace_path, synthetic_run_trace()).unwrap();
    let index_path = dir.join("synthetic-run.utidx");
    build_index(&trace_path, &index_path, BuildOptions::default()).unwrap();
    let fresh = std::fs::read(&index_path).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let committed_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("web/e2e/fixtures/index/synthetic-run.utidx");
    if std::env::var_os("UTRACE_UPDATE_WEB_BUNDLE").is_some() {
        std::fs::create_dir_all(committed_path.parent().unwrap()).unwrap();
        std::fs::write(&committed_path, &fresh).unwrap();
    }
    let committed = std::fs::read(&committed_path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}; regenerate with UTRACE_UPDATE_WEB_BUNDLE=1",
            committed_path.display()
        )
    });
    // The builder string carries the crate version, so compare what the
    // index answers rather than its bytes.
    let fresh = TraceIndex::open(MemorySource(fresh)).unwrap();
    let committed = TraceIndex::open(MemorySource(committed)).unwrap();
    let stale = "synthetic-run.utidx is stale; regenerate with UTRACE_UPDATE_WEB_BUNDLE=1";
    let mut expected = fresh.manifest().clone();
    let mut actual = committed.manifest().clone();
    expected.builder.clear();
    actual.builder.clear();
    // Sections move when the builder string changes length.
    for section in expected
        .sections
        .iter_mut()
        .chain(actual.sections.iter_mut())
    {
        section.offset = 0;
    }
    assert_eq!(actual, expected, "{stale}");
    assert_eq!(
        committed.frames().unwrap(),
        fresh.frames().unwrap(),
        "{stale}"
    );
    let without_tool = |index: &TraceIndex<MemorySource<Vec<u8>>>| {
        let mut digest: serde_json::Value =
            serde_json::from_str(&index.json_section(SectionKind::Digest).unwrap().unwrap())
                .unwrap();
        digest["capture"]["tool"] = serde_json::Value::Null;
        digest
    };
    assert_eq!(without_tool(&committed), without_tool(&fresh), "{stale}");
    let frame = fresh.frames().unwrap()[10];
    let range = Some(CycleRange::new(frame.begin_cycle, frame.end_cycle));
    let overview = IntervalQuery {
        range,
        thread_id: None,
        search: None,
        limit: 100,
        approximate_count: false,
    };
    assert_eq!(
        committed.overview(&overview).unwrap(),
        fresh.overview(&overview).unwrap(),
        "{stale}"
    );
    // The fixture has what the web tests rely on: findings, every frame and
    // enough pages that one frame reads a small part of the index.
    let digest = without_tool(&fresh);
    assert!(
        !digest["findings"]["findings"]
            .as_array()
            .unwrap()
            .is_empty(),
        "the synthetic run should produce at least one finding"
    );
    assert_eq!(fresh.frames().unwrap().len(), 120);
    assert!(fresh.manifest().page_count >= 4);
}

/// A run bundle of the same synthetic capture whose manifest names the index
/// above, for the web test of a bundle that drills in through its index.
/// Regenerated with the index (`UTRACE_UPDATE_WEB_BUNDLE=1`).
#[test]
fn web_bundle_fixture_names_the_index() {
    use crate::utrace_bundle::{BundleOptions, IndexFile, build_bundle, write_bundle};

    let source = synthetic_run_trace();
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/e2e/fixtures/index");
    let index_bytes = std::fs::metadata(fixtures.join("synthetic-run.utidx"))
        .map(|metadata| metadata.len())
        .unwrap_or_else(|error| {
            panic!("synthetic-run.utidx: {error}; regenerate with UTRACE_UPDATE_WEB_BUNDLE=1")
        });
    let mut bundle = build_bundle(
        &source,
        &BundleOptions {
            digest: Default::default(),
            packet_compression: Default::default(),
            source_name: "synthetic-run.utrace".to_owned(),
        },
    )
    .unwrap();
    bundle.manifest.files.index = Some(IndexFile {
        path: "../synthetic-run.utidx",
        bytes: index_bytes,
        format_version: FORMAT_VERSION,
    });
    let directory = fixtures.join("bundle");
    if std::env::var_os("UTRACE_UPDATE_WEB_BUNDLE").is_some() {
        write_bundle(&directory, &bundle).unwrap();
    }
    let read = |name: &str| {
        std::fs::read(directory.join(name)).unwrap_or_else(|error| {
            panic!("bundle/{name}: {error}; regenerate with UTRACE_UPDATE_WEB_BUNDLE=1")
        })
    };
    let stale = "the synthetic bundle is stale; regenerate with UTRACE_UPDATE_WEB_BUNDLE=1";
    let mut committed: serde_json::Value = serde_json::from_slice(&read("bundle.json")).unwrap();
    let mut expected = serde_json::to_value(&bundle.manifest).unwrap();
    committed["tool"]["version"] = serde_json::Value::Null;
    expected["tool"]["version"] = serde_json::Value::Null;
    assert_eq!(committed, expected, "{stale}");
    assert_eq!(read("digest.json"), bundle.digest_json, "{stale}");
    assert_eq!(read("slice.utrace"), bundle.slice, "{stale}");
}

#[test]
fn session_supply_replaces_stale_bytes_while_preserving_neighbors() {
    let timeline = long_scope_timeline();
    let bytes = write(&timeline, Codec::Deflate);
    let mut session = IndexSession::new(bytes.len() as u64);
    let Step::Need(ranges) = session.open().unwrap() else {
        panic!("opening an empty session must request the trailer");
    };
    let trailer = ranges[0];
    // Supply a trailer with corrupted magic first, then replace it with the
    // real trailer without calling release_buffers().
    let mut bad = bytes[trailer.offset as usize..(trailer.offset + trailer.len) as usize].to_vec();
    bad[24] ^= 0xff;
    session.supply(trailer.offset, bad);
    assert!(session.open().is_err());

    // Supply a wider slice covering the trailer (preceded by valid bytes), then
    // overwrite just the trailer slice with the real bytes to prove incoming
    // bytes take precedence over stale buffered bytes.
    let prefix_start = trailer.offset.saturating_sub(16);
    let mut wide = bytes[prefix_start as usize..(trailer.offset + trailer.len) as usize].to_vec();
    wide[16 + 24] ^= 0xff;
    session.supply(prefix_start, wide);
    assert!(session.open().is_err());
    session.supply(
        trailer.offset,
        bytes[trailer.offset as usize..(trailer.offset + trailer.len) as usize].to_vec(),
    );
    let Step::Need(manifest_ranges) = session.open().unwrap() else {
        panic!("valid trailer must now request the manifest");
    };
    for range in manifest_ranges {
        session.supply(
            range.offset,
            bytes[range.offset as usize..(range.offset + range.len) as usize].to_vec(),
        );
    }
    assert!(matches!(session.open().unwrap(), Step::Done(())));
}

#[test]
fn gpu_frame_keeps_backward_timestamp_breadcrumbs() {
    let mut builder = GpuTimelineIndexBuilder::new(100_000).capturing_all(true);
    // Fill two GPU pages (> 2,048 rows) on queue 0 so the backward breadcrumb
    // lands on a later page whose `first_start` exceeds the frame's raw max `end`.
    for i in 0..2_100_u64 {
        let start = 1_000 + i * 10;
        let end = start + 5;
        let frame = (i < 5).then_some(1);
        if builder.note(frame, start, end) == SinkAppetite::WantsRecord {
            builder.record(
                GpuTimelineIntervalView {
                    queue_id: 0,
                    kind: GpuTimelineIntervalKind::Work,
                    spec_id: Some(1),
                    name: "Work",
                    start_timestamp: start,
                    end_timestamp: end,
                    duration: end - start,
                },
                frame,
            );
        }
    }
    // Backward breadcrumb in frame 1: start (30_000) > end (1_020).
    let back_start = 30_000;
    let back_end = 1_020;
    if builder.note(Some(1), back_start, back_end) == SinkAppetite::WantsRecord {
        builder.record(
            GpuTimelineIntervalView {
                queue_id: 0,
                kind: GpuTimelineIntervalKind::Breadcrumb,
                spec_id: Some(2),
                name: "BackwardCrumb",
                start_timestamp: back_start,
                end_timestamp: back_end,
                duration: 0,
            },
            Some(1),
        );
    }
    let gpu = builder.finish();
    let timeline = long_scope_timeline();
    let bytes = write_with(&timeline, BuildOptions::default(), Some(&gpu));
    let index = open(&bytes);
    let expected = gpu.query(1, Some(100));
    let actual = index.gpu_frame(1, 100).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual.interval_count, 6);
    assert!(
        actual
            .intervals
            .iter()
            .any(|row| row.name == "BackwardCrumb" && row.start_timestamp == back_start)
    );
}

#[test]
fn gap_splitting_amortizes_deep_nested_stacks() {
    let depth = 500_u64;
    let mut events = Vec::with_capacity((depth * 2) as usize);
    for i in 0..depth {
        events.push((2, 10 + i, Some(CpuTimerRef::Spec(1))));
    }
    // Close each scope with a huge gap (> 1.5s at 1000 Hz = 1500 cycles).
    for i in 0..depth {
        events.push((2, 10_000 + i * 5_000, None));
    }
    let timeline = index_from_events(&[(1, "nested")], &events, b"deep-gap");
    let bytes = write(&timeline, Codec::Deflate);
    let index = open(&bytes);
    let dir = index.directory().unwrap();
    let total_checkpoint_entries: u64 = dir.iter().map(|page| u64::from(page.stack_depth)).sum();
    // Amortized checkpoint cost must stay linear in total entries, not O(depth^2).
    assert!(
        total_checkpoint_entries <= depth * 2,
        "checkpoint entries {total_checkpoint_entries} grew quadratically across {} pages",
        dir.len()
    );
}

#[test]
fn windowed_gpu_filter_keeps_unrelated_clock_and_uses_reader_overlap_for_backward_crumbs() {
    // 1) Unrelated GPU clock (timestamps 10..20 while CPU is 10_000..20_000): keep GPU rows.
    let timeline = index_from_events(
        &[(1, "work")],
        &[(2, 10_000, Some(CpuTimerRef::Spec(1))), (2, 20_000, None)],
        b"unrelated-gpu-clock",
    );
    let mut unrelated_gpu = GpuTimelineIndexBuilder::new(1_000).capturing_all(true);
    if unrelated_gpu.note(Some(500), 10, 20) == SinkAppetite::WantsRecord {
        unrelated_gpu.record(
            GpuTimelineIntervalView {
                queue_id: 0,
                kind: GpuTimelineIntervalKind::Work,
                spec_id: Some(1),
                name: "UnrelatedClockWork",
                start_timestamp: 10,
                end_timestamp: 20,
                duration: 10,
            },
            Some(500),
        );
    }
    let unrelated_gpu = unrelated_gpu.finish();
    let opts = BuildOptions {
        windows: WindowSelection::Explicit(vec![CycleRange::new(12_000, 14_000)]),
        ..BuildOptions::default()
    };
    let bytes = write_with(&timeline, opts, Some(&unrelated_gpu));
    let index = open(&bytes);
    assert_eq!(index.gpu_frame(500, 10).unwrap().interval_count, 1);

    // 2) CPU-calibrated GPU clock with a backward breadcrumb (start=200, end=100)
    //    against window [150, 160): reader overlap treats it as [200, 200), so it is excluded.
    let timeline2 = index_from_events(
        &[(1, "work")],
        &[(2, 50, Some(CpuTimerRef::Spec(1))), (2, 300, None)],
        b"calibrated-gpu-backward",
    );
    let mut calibrated_gpu = GpuTimelineIndexBuilder::new(1_000).capturing_all(true);
    for (start, end, name) in [(152, 158, "InWindow"), (200, 100, "BackwardOutside")] {
        if calibrated_gpu.note(None, start, end) == SinkAppetite::WantsRecord {
            calibrated_gpu.record(
                GpuTimelineIntervalView {
                    queue_id: 0,
                    kind: GpuTimelineIntervalKind::Breadcrumb,
                    spec_id: Some(1),
                    name,
                    start_timestamp: start,
                    end_timestamp: end,
                    duration: end.saturating_sub(start),
                },
                None,
            );
        }
    }
    let calibrated_gpu = calibrated_gpu.finish();
    let opts2 = BuildOptions {
        windows: WindowSelection::Explicit(vec![CycleRange::new(150, 160)]),
        ..BuildOptions::default()
    };
    let bytes2 = write_with(&timeline2, opts2, Some(&calibrated_gpu));
    let index2 = open(&bytes2);
    let gpu_all = index2
        .gpu_intervals(&GpuQuery {
            range: None,
            queue_id: None,
            limit: 100,
        })
        .unwrap();
    assert_eq!(gpu_all.interval_count, 1);
    assert_eq!(gpu_all.intervals[0].name, "InWindow");
}

#[test]
fn directory_rejects_inconsistent_stack_depth() {
    let timeline = long_scope_timeline();
    // Build raw so we can tamper with PageDirectory directly and recompute its checksum.
    let mut bytes = write(&timeline, Codec::Raw);
    let index = open(&bytes);
    let manifest = index.manifest().clone();
    let dir_section = manifest.section(SectionKind::PageDirectory).unwrap();
    let dir_entries = index.directory().unwrap();
    // Find a page whose stack_depth > 0 and corrupt it to 0.
    let target = dir_entries
        .iter()
        .position(|entry| entry.stack_depth > 0)
        .expect("long_scope_timeline has an open scope across page boundary");
    let offset = dir_section.offset as usize + target * 56 + 48;
    bytes[offset..offset + 4].copy_from_slice(&0_u32.to_le_bytes());
    let new_sum = super::format::checksum(
        &bytes[dir_section.offset as usize..(dir_section.offset + dir_section.stored_len) as usize],
    );
    // Rewrite manifest with updated PageDirectory section checksum.
    let mut updated = manifest;
    updated
        .sections
        .iter_mut()
        .find(|s| s.kind == SectionKind::PageDirectory)
        .unwrap()
        .checksum = new_sum;
    let trailer =
        super::format::decode_trailer(&bytes[bytes.len() - 32..], bytes.len() as u64).unwrap();
    let manifest_region = super::format::encode_manifest_region(&updated);
    let manifest_offset = trailer.manifest_offset as usize;
    bytes.truncate(manifest_offset);
    bytes.extend_from_slice(&manifest_region);
    bytes.extend_from_slice(&super::format::encode_trailer(
        manifest_offset as u64,
        manifest_region.len(),
    ));
    let tampered = open(&bytes);
    assert!(matches!(
        tampered.directory(),
        Err(IndexError::Malformed { .. })
    ));
}

#[test]
fn verify_trace_handles_windowed_and_no_scopes_builds() {
    let dir = temp_dir("verify-windowed-no-scopes");
    let trace_path = dir.join("synthetic.utrace");
    std::fs::write(&trace_path, synthetic_run_trace()).unwrap();
    let full = build_index(
        &trace_path,
        &dir.join("full.utidx"),
        BuildOptions::default(),
    )
    .unwrap();
    assert!(full.frame_count >= 10);
    let opened = TraceIndex::open(FileSource::open(&dir.join("full.utidx")).unwrap()).unwrap();
    let frames = opened.frames().unwrap();
    let w = CycleRange::new(frames[10].begin_cycle, frames[12].end_cycle);

    let report = super::verify::verify_trace(
        &trace_path,
        &super::verify::VerifyOptions {
            build: Some(BuildOptions {
                windows: WindowSelection::Explicit(vec![w]),
                embed_scopes: false,
                ..BuildOptions::default()
            }),
            scopes: vec!["Outer".to_owned()],
            max_frames: Some(5),
        },
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(report.passed, "{report:#?}");
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.name.contains("skipped (--no-scopes)"))
    );
}

/// Thread 2 (GameThread, cycles at 1 kHz so one cycle is 1 ms):
/// `Outer [1, 101)` holding `Short [10, 12) > Leaf [10, 11)`,
/// `Long [21, 63) > Leaf [30, 31)` and `Tiny [70, 72)`, `Tiny [80, 81)`;
/// then `Open [202, ...)` never ends, holding `Leaf [203, 204)`.
/// Thread 3: metadata timers of `Meta`, `[5, 6)` and `[10, 40)`.
fn lossy_timeline() -> CpuMonotonicTimelineIndex {
    use CpuTimerRef::{Metadata, Spec};
    let events = [
        (2, 1, Some(Spec(1))),
        (2, 10, Some(Spec(2))),
        (2, 10, Some(Spec(3))),
        (2, 11, None),
        (2, 12, None),
        (2, 21, Some(Spec(4))),
        (2, 30, Some(Spec(3))),
        (2, 31, None),
        (2, 63, None),
        (2, 70, Some(Spec(6))),
        (2, 72, None),
        (2, 80, Some(Spec(6))),
        (2, 81, None),
        (2, 101, None),
        (2, 202, Some(Spec(5))),
        (2, 203, Some(Spec(3))),
        (2, 204, None),
        (3, 5, Some(Metadata(9))),
        (3, 6, None),
        (3, 10, Some(Metadata(9))),
        (3, 40, None),
    ];
    index_from_events_with_metadata(
        &[
            (1, "Outer"),
            (2, "Short"),
            (3, "Leaf"),
            (4, "Long"),
            (5, "Open"),
            (6, "Tiny"),
            (7, "Meta"),
        ],
        &[(9, 7, Some("Meta 9"))],
        &events,
        b"lossy",
    )
}

/// `--min-scope-us 5000 --time-resolution-us 4000` at 1 kHz: 5 and 4 cycles.
fn lossy_detail() -> DetailReduction {
    DetailReduction {
        min_scope_ns: std::num::NonZeroU64::new(5_000_000),
        time_resolution_ns: std::num::NonZeroU64::new(4_000_000),
    }
}

fn lossy_options() -> BuildOptions {
    BuildOptions {
        detail: lossy_detail(),
        ..BuildOptions::default()
    }
}

fn instances_of(index: &Index<'_>, name: &str) -> InstancesResult {
    index
        .instances(&InstanceQuery {
            scope: ScopeSelector::Name(name.into()),
            range: None,
            thread_id: None,
            limit: 100,
            max_ancestors: 8,
        })
        .unwrap()
}

#[test]
fn lossy_builds_drop_short_scopes_quantize_cycles_and_keep_elided_totals() {
    let timeline = lossy_timeline();
    let bytes = write_with(&timeline, lossy_options(), None);
    let index = open(&bytes);
    let manifest = index.manifest();
    assert_eq!(manifest.cycle_quantum.map(|q| q.get()), Some(4));
    let elision = manifest.scope_elision.unwrap();
    assert_eq!(
        (elision.min_cycles.get(), elision.elided_scope_count),
        (5, 7)
    );
    // The manifest still describes the source (minus the dropped unclosed Open scope).
    assert_eq!(manifest.begin_count, 10);
    assert_eq!(manifest.begin_cycle, Some(0));
    assert_eq!(manifest.end_cycle, Some(204));
    assert_eq!(
        manifest
            .threads
            .iter()
            .map(|thread| (
                thread.thread_id,
                thread.begin_count,
                thread.completed_scope_count
            ))
            .collect::<Vec<_>>(),
        vec![(2, 2, 2), (3, 1, 1)]
    );

    let all = index
        .intervals(&IntervalQuery {
            limit: 100,
            ..IntervalQuery::default()
        })
        .unwrap();
    assert_eq!(
        all.intervals
            .iter()
            .map(|row| (
                row.thread_id,
                row.name.as_str(),
                row.start_cycle,
                row.end_cycle
            ))
            .collect::<Vec<_>>(),
        vec![
            (2, "Outer", 0, 100),
            (3, "Meta", 8, 40),
            (2, "Long", 20, 60),
        ]
    );
    assert_eq!(all.intervals[1].rendered_name.as_deref(), Some("Meta 9"));
    // The same answers as the in-memory timeline after the same reduction.
    let memory = timeline.reduced(manifest.reduction().unwrap(), &manifest.kept_windows);
    let query = CpuTimelineQuery {
        start_cycle: Some(0),
        end_cycle: Some(205),
        limit: Some(100),
        ..CpuTimelineQuery::default()
    };
    assert_eq!(memory.query_half_open(&query, false).unwrap(), all);
    // In the stored pages, elided time is the parent's self time.
    let query = CpuTimerStatsQuery {
        group_by: TimerGrouping::Timer,
        ..CpuTimerStatsQuery::default()
    };
    let stored = index.stored_timer_stats(&query).unwrap();
    let row = |result: &CpuTimerStatsResult, name: &str| {
        result
            .timers
            .iter()
            .find(|row| row.name == name)
            .map(|row| {
                (
                    row.overlap_count,
                    row.clipped_inclusive_cycles,
                    row.clipped_self_cycles,
                )
            })
    };
    assert_eq!(row(&stored, "Outer"), Some((1, 100, 60)));
    assert_eq!(row(&stored, "Tiny"), None);
    assert!(!stored.approximate);
    // With the summaries, elided scopes count again and leave their
    // parents' self time; kept times stay quantized.
    let timers = index.timer_stats(&query).unwrap();
    assert!(timers.approximate);
    assert_eq!(row(&timers, "Outer"), Some((1, 100, 55)));
    assert_eq!(row(&timers, "Long"), Some((1, 40, 39)));
    assert_eq!(row(&timers, "Short"), Some((1, 2, 1)));
    assert_eq!(row(&timers, "Leaf"), Some((3, 3, 3)));
    assert_eq!(row(&timers, "Tiny"), Some((2, 3, 3)));
    assert_eq!(row(&timers, "Open"), None);
    assert_eq!(timers.interval_count, stored.interval_count + 7);
    assert_eq!(
        serde_json::to_value(&timers).unwrap()["approximate"],
        serde_json::json!(true)
    );
    assert!(
        serde_json::to_value(&stored)
            .unwrap()
            .get("approximate")
            .is_none()
    );

    // Scope tables: stored instances plus elided totals, per spec.
    for (name, stored, elided, elided_cycles) in [
        ("Outer", 1, 0, 0),
        ("Short", 0, 1, 2),
        ("Leaf", 0, 3, 3),
        ("Tiny", 0, 2, 3),
        ("Meta", 1, 1, 1),
    ] {
        let result = instances_of(&index, name);
        assert_eq!(result.instance_count, stored, "{name}");
        assert_eq!(result.instances.len() as u64, stored, "{name}");
        assert_eq!(result.scope.trace_instance_count, stored, "{name}");
        assert_eq!(result.scope.elided_instance_count, elided, "{name}");
        assert_eq!(result.scope.elided_duration_cycles, elided_cycles, "{name}");
        let json = serde_json::to_value(&result.scope).unwrap();
        assert_eq!(json.get("elided_instance_count").is_some(), elided > 0);
        for range in [None, Some(CycleRange::new(0, 300))] {
            let butterfly = index
                .butterfly(&ButterflyQuery {
                    scope: ScopeSelector::Name(name.into()),
                    range,
                    thread_id: None,
                    limit: 10,
                })
                .unwrap();
            assert_eq!(butterfly.instance_count, stored, "{name} {range:?}");
            assert_eq!(butterfly.scope.elided_instance_count, elided);
            let ranged = index
                .instances(&InstanceQuery {
                    scope: ScopeSelector::Name(name.into()),
                    range: range.or(Some(CycleRange::new(0, 1_000))),
                    thread_id: Some(2),
                    limit: 5,
                    max_ancestors: 4,
                })
                .unwrap();
            assert!(ranged.instance_count <= stored, "{name}");
        }
    }
    let meta = instances_of(&index, "Meta");
    assert_eq!(
        (
            meta.instances[0].begin_cycle,
            meta.instances[0].duration_cycles
        ),
        (8, 32)
    );
    let long = instances_of(&index, "Long");
    assert_eq!(long.instances[0].ancestors, vec!["Outer".to_owned()]);
    assert_eq!(
        index
            .butterfly(&ButterflyQuery {
                scope: ScopeSelector::Name("Outer".into()),
                range: None,
                thread_id: None,
                limit: 10,
            })
            .unwrap()
            .callees
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Long"]
    );
    // An all-elided spec is listed by substring too, and on a call tree it
    // contributes nothing.
    let tree = index
        .call_tree(&CallTreeQuery {
            range: CycleRange::new(0, 300),
            thread_id: 2,
            max_depth: 8,
            max_children: 8,
            max_nodes: 100,
        })
        .unwrap();
    assert_eq!(tree.node_count, 2);
    let contains = index
        .instances(&InstanceQuery {
            scope: ScopeSelector::Contains("tin".into()),
            range: None,
            thread_id: None,
            limit: 10,
            max_ancestors: 0,
        })
        .unwrap();
    assert_eq!(contains.scope.names, vec!["Tiny".to_owned()]);
    assert_eq!(contains.scope.elided_instance_count, 2);
}

#[test]
fn lossy_builds_combine_with_windows_and_no_scopes() {
    let timeline = lossy_timeline();
    let windowed = write_with(
        &timeline,
        BuildOptions {
            windows: WindowSelection::Explicit(vec![CycleRange::new(15, 50)]),
            ..lossy_options()
        },
        None,
    );
    let windowed = open(&windowed);
    // Only elided scopes overlapping the window (on exact cycles) count:
    // `Leaf [30, 31)`. `Open` begins after the window and is not stored.
    assert_eq!(
        windowed
            .manifest()
            .scope_elision
            .unwrap()
            .elided_scope_count,
        1
    );
    assert_eq!(
        instances_of(&windowed, "Leaf").scope.elided_instance_count,
        1
    );
    assert!(matches!(
        windowed.instances(&InstanceQuery {
            scope: ScopeSelector::Name("Tiny".into()),
            range: None,
            thread_id: None,
            limit: 1,
            max_ancestors: 0,
        }),
        Err(IndexError::NotFound(_))
    ));
    let names = windowed
        .intervals(&IntervalQuery {
            range: Some(CycleRange::new(15, 50)),
            limit: 100,
            ..IntervalQuery::default()
        })
        .unwrap()
        .intervals
        .into_iter()
        .map(|row| (row.name, row.start_cycle, row.end_cycle))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        // Scopes still open at the range end are reported up to it.
        vec![
            ("Outer".to_owned(), 0, 50),
            ("Meta".to_owned(), 8, 40),
            ("Long".to_owned(), 20, 50),
        ]
    );

    let no_scopes = write_with(
        &timeline,
        BuildOptions {
            embed_scopes: false,
            ..lossy_options()
        },
        None,
    );
    let no_scopes = open(&no_scopes);
    assert_eq!(
        no_scopes
            .manifest()
            .scope_elision
            .unwrap()
            .elided_scope_count,
        7
    );
    assert!(
        no_scopes
            .manifest()
            .section(SectionKind::ScopeDirectory)
            .is_none()
    );
    assert!(matches!(
        no_scopes.instances(&InstanceQuery {
            scope: ScopeSelector::Name("Outer".into()),
            range: None,
            thread_id: None,
            limit: 1,
            max_ancestors: 0,
        }),
        Err(IndexError::NotFound(_))
    ));
    assert_eq!(
        no_scopes
            .intervals(&IntervalQuery {
                limit: 100,
                ..IntervalQuery::default()
            })
            .unwrap()
            .interval_count,
        3
    );

    // Quantization alone stores every scope and records no elision.
    let quantized = write_with(
        &timeline,
        BuildOptions {
            detail: DetailReduction {
                min_scope_ns: None,
                ..lossy_detail()
            },
            ..BuildOptions::default()
        },
        None,
    );
    let quantized = open(&quantized);
    assert!(quantized.manifest().scope_elision.is_none());
    assert_eq!(quantized.manifest().cycle_quantum.map(|q| q.get()), Some(4));
    assert_eq!(instances_of(&quantized, "Tiny").instance_count, 2);
    // A frequency-less trace cannot be reduced.
    use crate::utrace_monotonic_timeline::{
        CpuMonotonicTimelineBuilder, CpuMonotonicTimelineSink, CpuTimelineCatalogSink,
    };
    let mut builder = CpuMonotonicTimelineBuilder::new();
    builder.register_spec(1, "a");
    builder.append_begin(2, 1, CpuTimerRef::Spec(1));
    builder.append_end(2, 2);
    let unclocked = builder.finish(
        crate::utrace_timeline::SourceIdentity::from_bytes(b"x"),
        None,
    );
    let source = SourceRecord {
        name: "x".into(),
        bytes: 1,
        fingerprint: 0,
        sample_hash: 0,
    };
    let annotations = annotations();
    let result = write_index(
        &WriteInput {
            source: &source,
            timeline: &unclocked,
            thread_names: Default::default(),
            frames: &[],
            annotations: &annotations,
            dashboard_interval_count: 1,
            gpu: None,
            digest: None,
            dashboard: None,
            inventory: None,
        },
        lossy_options(),
        io::sink(),
    );
    assert!(
        matches!(result, Err(IndexError::InvalidQuery(message)) if message.contains("cycle frequency"))
    );
}

/// Thread 2 at 1 kHz: `Root [0, 30_000)` holding, every 10 cycles, a
/// kept `Work [i, i + 6)` holding a dropped `Tick [i + 1, i + 2)`, and a
/// dropped `Gap [i + 7, i + 9)` holding a dropped `Tick [i + 7, i + 8)`
/// (about 12,000 entries kept, over one page). Thread 3: one dropped
/// root `Tick [5, 6)` beside a kept `Work [10, 40)`.
fn summary_timeline() -> CpuMonotonicTimelineIndex {
    use CpuTimerRef::Spec;
    let mut events = vec![(2_u16, 0_u64, Some(Spec(1)))];
    for index in 0..3_000_u64 {
        let base = 10 * index;
        events.extend([
            (2, base, Some(Spec(2))),
            (2, base + 1, Some(Spec(3))),
            (2, base + 2, None),
            (2, base + 6, None),
            (2, base + 7, Some(Spec(4))),
            (2, base + 7, Some(Spec(3))),
            (2, base + 8, None),
            (2, base + 9, None),
        ]);
    }
    events.push((2, 30_000, None));
    events.extend([
        (3, 5, Some(Spec(3))),
        (3, 6, None),
        (3, 10, Some(Spec(2))),
        (3, 40, None),
    ]);
    index_from_events(
        &[(1, "Root"), (2, "Work"), (3, "Tick"), (4, "Gap")],
        &events,
        b"summaries",
    )
}

fn min_scope(min_scope_ns: u64) -> DetailReduction {
    DetailReduction {
        min_scope_ns: std::num::NonZeroU64::new(min_scope_ns),
        time_resolution_ns: None,
    }
}

fn stats_by_name(result: &CpuTimerStatsResult) -> BTreeMap<String, (u64, u64, u64, u64)> {
    result
        .timers
        .iter()
        .map(|row| {
            (
                row.name.clone(),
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

#[test]
fn whole_range_timers_with_summaries_equal_exact_timers() {
    let timeline = summary_timeline();
    // 3 ms at 1 kHz drops every Tick and Gap, keeps Root and Work.
    for (page_merge, codec) in [(1, Codec::Deflate), (2, Codec::Raw), (3, Codec::Lz4)] {
        let bytes = write_with(
            &timeline,
            BuildOptions {
                detail: min_scope(3_000_000),
                page_merge,
                codec,
                ..BuildOptions::default()
            },
            None,
        );
        let index = open(&bytes);
        assert_eq!(
            index.manifest().scope_elision.unwrap().elided_scope_count,
            9_001
        );
        assert!(index.manifest().page_count > 1);
        for (group_by, thread_id) in [
            (TimerGrouping::Timer, None),
            (TimerGrouping::Identity, None),
            (TimerGrouping::Timer, Some(2)),
            (TimerGrouping::Identity, Some(3)),
        ] {
            let query = CpuTimerStatsQuery {
                group_by,
                start_cycle: Some(0),
                end_cycle: Some(30_001),
                thread_id,
                limit: Some(100),
                ..CpuTimerStatsQuery::default()
            };
            let exact = timeline.aggregate_timers(&query).unwrap();
            let corrected = index.timer_stats(&query).unwrap();
            assert!(corrected.approximate);
            assert_eq!(stats_by_name(&corrected), stats_by_name(&exact));
            assert_eq!(corrected.interval_count, exact.interval_count);
            assert_eq!(corrected.distinct_timer_count, exact.distinct_timer_count);
            // Without summaries, the drop shows as Work's self time.
            let stored = index.stored_timer_stats(&query).unwrap();
            assert!(!stored.approximate);
            assert_ne!(stats_by_name(&stored), stats_by_name(&exact));
        }
        // A search keeps summary-only timers by name and still corrects
        // the self time of kept timers it matches.
        let query = CpuTimerStatsQuery {
            group_by: TimerGrouping::Timer,
            start_cycle: Some(0),
            end_cycle: Some(30_001),
            search: Some("i".into()),
            limit: Some(100),
            ..CpuTimerStatsQuery::default()
        };
        let exact = stats_by_name(&timeline.aggregate_timers(&query).unwrap());
        let corrected = stats_by_name(&index.timer_stats(&query).unwrap());
        assert_eq!(corrected, exact);
        assert_eq!(
            corrected.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["Tick"]
        );

        // A sub-range is an estimate: Work's 300 calls in [10_000, 13_000),
        // with Tick prorated from the pages around it.
        let query = CpuTimerStatsQuery {
            group_by: TimerGrouping::Timer,
            start_cycle: Some(10_000),
            end_cycle: Some(13_000),
            thread_id: Some(2),
            limit: Some(100),
            ..CpuTimerStatsQuery::default()
        };
        let exact = stats_by_name(&timeline.aggregate_timers(&query).unwrap());
        let corrected = stats_by_name(&index.timer_stats(&query).unwrap());
        assert_eq!(corrected["Work"].0, exact["Work"].0);
        for name in ["Tick", "Gap"] {
            let (expected, actual) = (exact[name].0 as f64, corrected[name].0 as f64);
            assert!(
                (actual - expected).abs() <= expected * 0.02,
                "{name} {actual} {expected}"
            );
        }
        let (expected, actual) = (exact["Work"].3 as f64, corrected["Work"].3 as f64);
        assert!(
            (actual - expected).abs() <= expected * 0.02,
            "{actual} {expected}"
        );
    }
}

#[test]
fn ranged_scope_queries_use_summary_elided_totals() {
    let timeline = summary_timeline();
    let bytes = write_with(
        &timeline,
        BuildOptions {
            detail: min_scope(3_000_000),
            ..BuildOptions::default()
        },
        None,
    );
    let index = open(&bytes);
    let scope = |range: Option<CycleRange>, thread_id: Option<u16>| {
        let instances = index
            .instances(&InstanceQuery {
                scope: ScopeSelector::Name("Tick".into()),
                range,
                thread_id,
                limit: 5,
                max_ancestors: 0,
            })
            .unwrap()
            .scope;
        let butterfly = index
            .butterfly(&ButterflyQuery {
                scope: ScopeSelector::Name("Tick".into()),
                range,
                thread_id,
                limit: 5,
            })
            .unwrap()
            .scope;
        assert_eq!(instances, butterfly);
        (
            instances.elided_instance_count,
            instances.elided_duration_cycles,
            instances.elided_approximate,
        )
    };
    // Whole capture: the scope records' exact totals.
    assert_eq!(scope(None, None), (6_001, 6_001, false));
    // Whole thread, or a range covering every page: summaries, unprorated.
    assert_eq!(scope(None, Some(3)), (1, 1, false));
    assert_eq!(scope(None, Some(2)), (6_000, 6_000, false));
    assert_eq!(
        scope(Some(CycleRange::new(0, 40_000)), None),
        (6_001, 6_001, false)
    );
    // A sub-range gets about its share, marked approximate.
    let (count, cycles, approximate) = scope(Some(CycleRange::new(10_000, 13_000)), Some(2));
    assert!(approximate);
    assert!(count.abs_diff(600) <= 12 && cycles == count, "{count}");
    let json = serde_json::to_value(
        index
            .instances(&InstanceQuery {
                scope: ScopeSelector::Name("Tick".into()),
                range: Some(CycleRange::new(10_000, 13_000)),
                thread_id: None,
                limit: 5,
                max_ancestors: 0,
            })
            .unwrap()
            .scope,
    )
    .unwrap();
    assert_eq!(json["elided_approximate"], serde_json::json!(true));
}

#[test]
fn summaries_follow_windows_no_scopes_and_skip_exact_builds() {
    let timeline = summary_timeline();
    let exact = open_owned(write_with(&timeline, BuildOptions::default(), None));
    for kind in [SectionKind::ElisionDirectory, SectionKind::ElisionSummaries] {
        assert!(exact.manifest().section(kind).is_none());
    }
    // Quantization alone drops nothing and stores no summaries.
    let quantized = open_owned(write_with(
        &timeline,
        BuildOptions {
            detail: DetailReduction {
                min_scope_ns: None,
                time_resolution_ns: std::num::NonZeroU64::new(2_000_000),
            },
            ..BuildOptions::default()
        },
        None,
    ));
    assert!(
        quantized
            .manifest()
            .section(SectionKind::ElisionDirectory)
            .is_none()
    );
    let query = CpuTimerStatsQuery {
        group_by: TimerGrouping::Timer,
        start_cycle: Some(0),
        end_cycle: Some(30_001),
        limit: Some(100),
        ..CpuTimerStatsQuery::default()
    };
    assert!(!quantized.timer_stats(&query).unwrap().approximate);

    // Without scope tables, timers still get the summaries.
    let no_scopes = open_owned(write_with(
        &timeline,
        BuildOptions {
            detail: min_scope(3_000_000),
            embed_scopes: false,
            ..BuildOptions::default()
        },
        None,
    ));
    assert!(
        no_scopes
            .manifest()
            .section(SectionKind::ScopeDirectory)
            .is_none()
    );
    assert_eq!(
        stats_by_name(&no_scopes.timer_stats(&query).unwrap()),
        stats_by_name(&timeline.aggregate_timers(&query).unwrap())
    );

    // With windows, summaries hold the dropped scopes overlapping them.
    let windowed = open_owned(write_with(
        &timeline,
        BuildOptions {
            detail: min_scope(3_000_000),
            windows: WindowSelection::Explicit(vec![
                CycleRange::new(1_000, 2_000),
                CycleRange::new(20_000, 25_000),
            ]),
            page_merge: 2,
            ..BuildOptions::default()
        },
        None,
    ));
    let manifest = windowed.manifest();
    let ordinals = (0..manifest.page_count as usize).collect::<Vec<_>>();
    let summarized = windowed
        .elision_summaries(&ordinals)
        .unwrap()
        .into_iter()
        .map(|page| {
            page.summary()
                .dropped
                .iter()
                .map(|(_, totals)| totals.count)
                .sum::<u64>()
        })
        .sum::<u64>();
    assert_eq!(
        summarized,
        manifest.scope_elision.unwrap().elided_scope_count
    );
    assert_eq!(summarized, 3 * 600);
    let query = CpuTimerStatsQuery {
        group_by: TimerGrouping::Timer,
        start_cycle: Some(20_000),
        end_cycle: Some(25_000),
        thread_id: Some(2),
        limit: Some(100),
        ..CpuTimerStatsQuery::default()
    };
    let exact = stats_by_name(&timeline.aggregate_timers(&query).unwrap());
    let corrected = stats_by_name(&windowed.timer_stats(&query).unwrap());
    for name in ["Work", "Tick", "Gap"] {
        let (expected, actual) = (exact[name].0 as f64, corrected[name].0 as f64);
        assert!(
            (actual - expected).abs() <= expected * 0.02,
            "{name} {actual} {expected}"
        );
    }
}

fn open_owned(bytes: Vec<u8>) -> TraceIndex<MemorySource<Vec<u8>>> {
    TraceIndex::open(MemorySource(bytes)).unwrap()
}

#[test]
fn exact_and_rounding_to_exact_options_write_identical_bytes() {
    let timeline = long_scope_timeline();
    let exact = write_with(&timeline, BuildOptions::default(), None);
    // At 1 kHz, 400 us rounds to 0 cycles and 1,400 us to one cycle: both
    // reduce nothing, so the exact writer runs unchanged.
    let rounded = write_with(
        &timeline,
        BuildOptions {
            detail: DetailReduction {
                min_scope_ns: std::num::NonZeroU64::new(400_000),
                time_resolution_ns: std::num::NonZeroU64::new(1_400_000),
            },
            ..BuildOptions::default()
        },
        None,
    );
    assert_eq!(exact, rounded);
    let index = open(&exact);
    assert!(index.manifest().cycle_quantum.is_none());
    assert!(index.manifest().scope_elision.is_none());
    // Exact manifests end with the kept window count, as before lossy
    // builds; the manifest is followed only by the 32-byte trailer.
    let manifest_end = exact.len() - 32;
    assert_eq!(&exact[manifest_end - 4..manifest_end], &0_u32.to_le_bytes());
    // A lossy build of the same timeline differs and is smaller.
    let lossy = write_with(&timeline, lossy_options(), None);
    assert!(lossy.len() < exact.len());
    let lossy = open(&lossy);
    assert_eq!(instances_of(&lossy, "outer").instance_count, 2);
    assert_eq!(instances_of(&lossy, "child").instance_count, 1);
}

#[test]
fn verify_trace_handles_lossy_builds() {
    let dir = temp_dir("verify-lossy");
    let trace_path = dir.join("synthetic.utrace");
    std::fs::write(&trace_path, synthetic_run_trace()).unwrap();
    // 10 MHz: 20 us is 200 cycles, which splits the `Child` calls; 1 us is
    // 10 cycles.
    let detail = DetailReduction {
        min_scope_ns: std::num::NonZeroU64::new(20_000),
        time_resolution_ns: std::num::NonZeroU64::new(1_000),
    };
    let full = build_index(
        &trace_path,
        &dir.join("lossy.utidx"),
        BuildOptions {
            detail,
            ..BuildOptions::default()
        },
    )
    .unwrap();
    let elided = full.elided_scope_count.unwrap();
    assert!(elided > 0 && elided < full.completed_scope_count);
    let opened = TraceIndex::open(FileSource::open(&dir.join("lossy.utidx")).unwrap()).unwrap();
    let child = opened
        .instances(&InstanceQuery {
            scope: ScopeSelector::Name("Child".into()),
            range: None,
            thread_id: None,
            limit: 1,
            max_ancestors: 0,
        })
        .unwrap();
    assert!(child.instance_count > 0 && child.scope.elided_instance_count > 0);
    let frames = opened.frames().unwrap();
    let window = CycleRange::new(frames[10].begin_cycle, frames[12].end_cycle);
    for build in [
        BuildOptions {
            detail,
            ..BuildOptions::default()
        },
        BuildOptions {
            detail: DetailReduction {
                min_scope_ns: None,
                ..detail
            },
            codec: Codec::Lz4,
            ..BuildOptions::default()
        },
        BuildOptions {
            detail,
            windows: WindowSelection::Explicit(vec![window]),
            ..BuildOptions::default()
        },
        BuildOptions {
            detail,
            embed_scopes: false,
            ..BuildOptions::default()
        },
    ] {
        let report = super::verify::verify_trace(
            &trace_path,
            &super::verify::VerifyOptions {
                build: Some(build.clone()),
                scopes: vec!["Child".to_owned(), "Outer".to_owned()],
                max_frames: Some(20),
            },
        )
        .unwrap();
        assert!(report.passed, "{build:?}: {report:#?}");
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.name.contains("every kept interval")),
            "{report:#?}"
        );
        if build.detail.min_scope_ns.is_some() {
            assert!(
                report
                    .checks
                    .iter()
                    .any(|check| check.name.contains("elided scope counts") && check.compared > 1),
                "{report:#?}"
            );
            let summary_checks = report
                .checks
                .iter()
                .filter(|check| check.name.starts_with("elision summaries"))
                .map(|check| check.name.as_str())
                .collect::<Vec<_>>();
            let expected = if build.windows == WindowSelection::All {
                3
            } else {
                2
            };
            assert_eq!(summary_checks.len(), expected, "{report:#?}");
        }
        if build.embed_scopes && build.windows == WindowSelection::All {
            assert!(
                report
                    .checks
                    .iter()
                    .any(|check| check.name.contains("instances of Name(\"Child\")")),
                "{report:#?}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

mod review;
