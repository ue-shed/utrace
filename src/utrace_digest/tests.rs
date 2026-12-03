use super::annotations::Bookmark;
use super::scopes::{NameId, ScopeAggregate, ScopeAggregator, ScopeClass, Segments};
use super::*;
use crate::utrace_monotonic_timeline::CpuTimerRef;

const GAME: u16 = 2;
const A: CpuTimerRef = CpuTimerRef::Spec(1);
const B: CpuTimerRef = CpuTimerRef::Spec(2);
const C: CpuTimerRef = CpuTimerRef::Spec(3);

fn aggregator(bounds: Vec<u64>) -> ScopeAggregator {
    let mut aggregator = ScopeAggregator::new(
        Segments::new(bounds),
        vec![GAME],
        [(78_u32, 3_u32)].into_iter().collect(),
    );
    aggregator.register_spec(1, "A");
    aggregator.register_spec(2, "B");
    aggregator.register_spec(3, "C");
    aggregator
}

enum Event {
    Begin(u64, CpuTimerRef),
    End(u64),
}

fn run(mut aggregator: ScopeAggregator, events: &[Event]) -> ScopeAggregate {
    for event in events {
        match *event {
            Event::Begin(cycle, timer) => aggregator.begin(GAME, cycle, timer),
            Event::End(cycle) => aggregator.end(GAME, cycle),
        }
    }
    aggregator.finish()
}

/// `(calls, inclusive, self)` of `name` on the game thread in `segment`
/// (`None` sums all segments).
fn totals(aggregate: &ScopeAggregate, name: &str, segment: Option<usize>) -> (u64, u64, u64) {
    let segments = aggregate.segments.count();
    let thread = &aggregate.threads[0].1;
    let local = thread
        .local_names
        .iter()
        .position(|id| aggregate.names.name(*id) == name)
        .unwrap_or_else(|| panic!("{name} was not recorded"));
    let slots = &thread.totals[local * segments..(local + 1) * segments];
    let picked = match segment {
        Some(segment) => vec![slots[segment]],
        None => slots.to_vec(),
    };
    picked.iter().fold((0, 0, 0), |sum, slot| {
        (
            sum.0 + slot.calls,
            sum.1 + slot.inclusive,
            sum.2 + slot.self_cycles,
        )
    })
}

#[test]
fn self_and_inclusive_with_nesting() {
    // A [0,100) contains B [10,40) which contains C [20,30), then B [50,60).
    let aggregate = run(
        aggregator(vec![0, 1_000]),
        &[
            Event::Begin(0, A),
            Event::Begin(10, B),
            Event::Begin(20, C),
            Event::End(30),
            Event::End(40),
            Event::Begin(50, B),
            Event::End(60),
            Event::End(100),
        ],
    );
    assert_eq!(totals(&aggregate, "A", None), (1, 100, 60));
    assert_eq!(totals(&aggregate, "B", None), (2, 40, 30));
    assert_eq!(totals(&aggregate, "C", None), (1, 10, 10));
    let thread = &aggregate.threads[0].1;
    assert_eq!(thread.unterminated(), 0);
    assert_eq!(thread.unmatched_ends, 0);
}

#[test]
fn recursion_counts_only_the_outermost_inclusive_occurrence() {
    // A [0,100) -> A [10,90) -> A [20,30): three calls, inclusive 100.
    let aggregate = run(
        aggregator(vec![0, 1_000]),
        &[
            Event::Begin(0, A),
            Event::Begin(10, A),
            Event::Begin(20, A),
            Event::End(30),
            Event::End(90),
            Event::End(100),
        ],
    );
    assert_eq!(totals(&aggregate, "A", None), (3, 100, 100));
    // The call tree keeps each recursion level as its own path node.
    let tree = aggregate.threads[0]
        .1
        .tree
        .as_ref()
        .expect("game thread tree");
    assert_eq!(tree.nodes.len(), 4);
    let inclusive = (1..4)
        .map(|node| tree.stats(node, 0).inclusive)
        .collect::<Vec<_>>();
    assert_eq!(inclusive, vec![100, 80, 10]);
}

#[test]
fn time_is_split_exactly_at_segment_boundaries() {
    // A [0,100) with B [40,70); segments [0,50) and [50,1000).
    let aggregate = run(
        aggregator(vec![0, 50, 1_000]),
        &[
            Event::Begin(0, A),
            Event::Begin(40, B),
            Event::End(70),
            Event::End(100),
        ],
    );
    assert_eq!(totals(&aggregate, "A", Some(0)), (1, 50, 40));
    assert_eq!(totals(&aggregate, "A", Some(1)), (0, 50, 30));
    assert_eq!(totals(&aggregate, "B", Some(0)), (1, 10, 10));
    assert_eq!(totals(&aggregate, "B", Some(1)), (0, 20, 20));
}

#[test]
fn scopes_outside_the_range_are_ignored() {
    let aggregate = run(
        aggregator(vec![100, 200]),
        &[
            Event::Begin(0, A),
            Event::End(50),
            Event::Begin(150, B),
            Event::End(250),
        ],
    );
    assert_eq!(totals(&aggregate, "A", None), (0, 0, 0));
    assert_eq!(totals(&aggregate, "B", None), (1, 50, 50));
}

#[test]
fn metadata_scopes_resolve_to_their_spec_name_and_unknown_ids_share_a_placeholder() {
    let mut aggregator = aggregator(vec![0, 1_000]);
    aggregator.register_metadata(77, 2);
    let aggregate = run(
        aggregator,
        &[
            Event::Begin(0, CpuTimerRef::Metadata(77)),
            Event::End(10),
            Event::Begin(10, CpuTimerRef::Spec(999)),
            Event::End(15),
            // Pre-seeded from the annotation pass: resolves without a
            // registration in this pass.
            Event::Begin(15, CpuTimerRef::Metadata(78)),
            Event::End(18),
            Event::Begin(18, CpuTimerRef::Metadata(5)),
            Event::End(20),
        ],
    );
    assert_eq!(totals(&aggregate, "B", None), (1, 10, 10));
    assert_eq!(totals(&aggregate, "C", None), (1, 3, 3));
    assert_eq!(totals(&aggregate, scopes::UNRESOLVED_SPEC, None), (1, 5, 5));
    assert_eq!(
        totals(&aggregate, scopes::UNRESOLVED_METADATA, None),
        (1, 2, 2)
    );
    assert_eq!(aggregate.unresolved_begins, 2);
}

#[test]
fn unmatched_ends_and_unterminated_scopes_are_counted() {
    let aggregate = run(
        aggregator(vec![0, 1_000]),
        &[Event::End(5), Event::Begin(10, A), Event::Begin(20, B)],
    );
    let thread = &aggregate.threads[0].1;
    assert_eq!(thread.unmatched_ends, 1);
    assert_eq!(thread.unterminated(), 2);
    assert_eq!(totals(&aggregate, "A", None), (0, 0, 0));
    assert_eq!(totals(&aggregate, "B", None), (0, 0, 0));
}

#[test]
fn unterminated_scopes_add_no_self_time_and_children_promote_to_root() {
    let aggregate = run(
        aggregator(vec![0, 1_000]),
        &[
            Event::Begin(10, A), // never ends
            Event::Begin(100, B),
            Event::End(150),
            Event::Begin(300, C),
            Event::End(340),
        ],
    );
    let thread = &aggregate.threads[0].1;
    assert_eq!(thread.unterminated(), 1);
    // Unclosed A adds zero calls, zero inclusive, zero self time.
    assert_eq!(totals(&aggregate, "A", None), (0, 0, 0));
    // Closed children B and C keep their exact time.
    assert_eq!(totals(&aggregate, "B", None), (1, 50, 50));
    assert_eq!(totals(&aggregate, "C", None), (1, 40, 40));
    // In the call tree, B and C are promoted directly under ROOT_NODE.
    let tree = thread.tree.as_ref().expect("game thread tree");
    assert_eq!(tree.nodes.len(), 3); // root + B + C (A removed)
    for node in &tree.nodes[1..] {
        assert_eq!(node.parent, scopes::ROOT_NODE);
        assert_eq!(node.depth, 1);
    }
}

#[test]
fn call_tree_folds_scopes_beyond_the_depth_limit() {
    let mut events = (0..300)
        .map(|depth| Event::Begin(depth, A))
        .collect::<Vec<_>>();
    events.extend((0..300).map(|index| Event::End(701 + index)));
    let aggregate = run(aggregator(vec![0, 10_000]), &events);
    let tree = aggregate.threads[0]
        .1
        .tree
        .as_ref()
        .expect("game thread tree");
    assert_eq!(tree.nodes.len(), scopes::MAX_TREE_DEPTH + 2);
    assert_eq!(tree.depth_folds, 300 - scopes::MAX_TREE_DEPTH as u64 - 1);
    assert_eq!(totals(&aggregate, "A", None), (300, 1_000, 1_000));
}

#[test]
fn remainder_row_keeps_self_time_sums_honest() {
    let mut names = scopes::NameTable::default();
    let rows = (0..8_u64)
        .map(|index| {
            let name = names.intern(&format!("Scope{index}"));
            (
                name,
                scopes::ScopeTotals {
                    calls: index + 1,
                    inclusive: 1_000 * (8 - index),
                    self_cycles: 100 * (index + 1),
                },
            )
        })
        .collect::<Vec<(NameId, scopes::ScopeTotals)>>();
    let table = tables::timer_table(&names, rows, 4, tables::RowLimit::TopN(2), 1_000);
    // Top 2 by self (Scope7, Scope6) plus top 2 by inclusive (Scope0, Scope1).
    assert_eq!(table.rows.len(), 4);
    assert_eq!(
        table
            .rows
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Scope7", "Scope6", "Scope1", "Scope0"]
    );
    let remainder = table.remainder.as_ref().expect("four rows omitted");
    assert_eq!(remainder.rows, 4);
    assert_eq!(remainder.calls, 3 + 4 + 5 + 6);
    let emitted_self = table.rows.iter().map(|row| row.self_ms).sum::<f64>();
    assert!((emitted_self + remainder.self_ms - table.traced_ms).abs() < 1e-9);
    assert_eq!(table.traced_ms, 3_600.0);
    assert_eq!(table.calls, 36);
    assert_eq!(
        table.evidence,
        RowEvidence::BoundedTopN {
            emitted: 4,
            total: 8
        }
    );
    assert_eq!(table.rows[0].self_ms_per_frame, Some(200.0));
}

#[test]
fn small_tables_are_exact() {
    let mut names = scopes::NameTable::default();
    let name = names.intern("Only");
    let rows = vec![(
        name,
        scopes::ScopeTotals {
            calls: 1,
            inclusive: 5,
            self_cycles: 5,
        },
    )];
    let table = tables::timer_table(&names, rows, 0, tables::RowLimit::TopN(10), 1_000);
    assert_eq!(table.evidence, RowEvidence::Exact);
    assert!(table.remainder.is_none());
    assert_eq!(table.rows[0].self_ms_per_frame, None);
}

#[test]
fn scope_classes_separate_waiting_and_looking_for_work() {
    assert_eq!(ScopeClass::classify("WaitForTasks"), ScopeClass::Waiting);
    assert_eq!(
        ScopeClass::classify("FTaskBase::WaitImpl_StateChangeEvent_WaitFor"),
        ScopeClass::Waiting
    );
    assert_eq!(
        ScopeClass::classify("IDXGIOutput::WaitForVBlank_NoBusyWait"),
        ScopeClass::Waiting
    );
    assert_eq!(
        ScopeClass::classify("TaskWorkerIsLookingForWork"),
        ScopeClass::LookingForWork
    );
    assert_eq!(
        ScopeClass::classify("FWaitingQueue_Unpark_SignalWaitingThread"),
        ScopeClass::Work
    );
    assert_eq!(
        ScopeClass::classify("ExecuteForegroundTask"),
        ScopeClass::Work
    );
}

fn frames() -> Vec<GameFrame> {
    (0..5)
        .map(|index| GameFrame {
            begin: 1_000 + index * 100,
            end: 1_100 + index * 100,
            gpu_cycles: 0,
        })
        .collect()
}

fn bookmarks() -> Vec<Bookmark> {
    [
        (900, "Benchmark Loading"),
        (1_100, "Benchmark Measuring"),
        (1_250, "Benchmark Results"),
        (1_300, "Benchmark Measuring"),
        (1_450, "Benchmark Results"),
    ]
    .into_iter()
    .map(|(cycle, message)| Bookmark {
        cycle,
        message: message.to_owned(),
    })
    .collect()
}

#[test]
fn default_range_spans_first_to_last_game_frame() {
    let range = resolve_range(None, None, &frames(), &bookmarks()).unwrap();
    assert_eq!(
        range.start,
        Some((1_000, RangeBound::FirstGameFrameBegin { cycle: 1_000 }))
    );
    assert_eq!(
        range.end,
        Some((1_500, RangeBound::LastGameFrameEnd { cycle: 1_500 }))
    );
}

#[test]
fn bookmark_range_uses_first_start_match_and_first_later_end_match() {
    let start = RangeBoundRequest::Bookmark("Measuring".to_owned());
    let end = RangeBoundRequest::Bookmark("Results".to_owned());
    let range = resolve_range(Some(&start), Some(&end), &frames(), &bookmarks()).unwrap();
    assert_eq!(range.start_cycle(), 1_100);
    assert_eq!(range.end_cycle(), 1_250);
    match &range.end {
        Some((_, RangeBound::Bookmark { message, query, .. })) => {
            assert_eq!(message, "Benchmark Results");
            assert_eq!(query, "Results");
        }
        other => panic!("unexpected end bound {other:?}"),
    }
    // "Loading" appears only before the explicit start, so no later match.
    let late_start = RangeBoundRequest::Cycle(1_000);
    let loading = RangeBoundRequest::Bookmark("Loading".to_owned());
    assert_eq!(
        resolve_range(Some(&late_start), Some(&loading), &frames(), &bookmarks()),
        Err(RangeError::BookmarkNotFound {
            edge: RangeEdge::End,
            query: "Loading".to_owned()
        })
    );
    let missing = RangeBoundRequest::Bookmark("Nope".to_owned());
    assert!(matches!(
        resolve_range(Some(&missing), None, &frames(), &bookmarks()),
        Err(RangeError::BookmarkNotFound {
            edge: RangeEdge::Start,
            ..
        })
    ));
}

#[test]
fn empty_range_is_rejected() {
    let start = RangeBoundRequest::Cycle(500);
    let end = RangeBoundRequest::Cycle(500);
    assert_eq!(
        resolve_range(Some(&start), Some(&end), &frames(), &[]),
        Err(RangeError::Empty {
            start_cycle: 500,
            end_cycle: 500
        })
    );
}

#[test]
fn capture_without_frames_leaves_the_range_open_for_cpu_extent() {
    let range = resolve_range(None, None, &[], &[]).unwrap();
    assert!(range.start.is_none() && range.end.is_none());
    assert_eq!((range.start_cycle(), range.end_cycle()), (0, u64::MAX));
}

#[test]
fn game_frames_collect_gpu_work_from_frames_that_begin_inside_them() {
    let timing = |frame_type, begin, end, gpu| ProgressiveFrameTiming {
        frame_number: 0,
        frame_type,
        begin_cycle: begin,
        end_cycle: end,
        duration_cycles: end - begin,
        duration_seconds: None,
        gpu_submitted_work_count: 1,
        gpu_submitted_work_cycles: gpu,
    };
    let frames = game_frames(&[
        timing(0, 100, 200, 5),
        timing(1, 110, 210, 7),
        timing(0, 200, 300, 1),
        timing(1, 50, 90, 1_000),
    ]);
    assert_eq!(
        frames
            .iter()
            .map(|frame| frame.gpu_cycles)
            .collect::<Vec<_>>(),
        vec![12, 1]
    );
}

#[test]
fn thread_roles_and_duplicate_names() {
    let mut annotations = Annotations::default();
    for (id, name) in [
        (2, "GameThread"),
        (3, "RenderThread 1"),
        (4, "RHIThread"),
        (5, "Foreground Worker #0"),
        (6, "Foreground Worker #0"),
    ] {
        annotations.thread_names.insert(id, name.to_owned());
    }
    let labels = thread_labels(&annotations, [9_u16].into_iter());
    assert_eq!(labels[&2].role, ThreadRole::Game);
    assert_eq!(labels[&3].role, ThreadRole::Render);
    assert_eq!(labels[&4].role, ThreadRole::Rhi);
    assert_eq!(labels[&5].role, ThreadRole::Worker);
    assert_eq!(labels[&6].name, "Foreground Worker #0 #2");
    assert_eq!(labels[&9].name, "thread 9");
    assert_eq!(labels[&9].source, ThreadNameSource::CaptureLocalId);
}

#[test]
fn complete_rows_keep_every_scope_above_the_share_plus_a_remainder() {
    let mut names = scopes::NameTable::default();
    let mut row = |name: &str, calls: u64, inclusive: u64, self_cycles: u64| {
        (
            names.intern(name),
            scopes::ScopeTotals {
                calls,
                inclusive,
                self_cycles,
            },
        )
    };
    let rows = vec![
        row("Big", 1, 1_000, 1_000),
        row("Edge", 3, 10, 10),
        row("Tiny", 7, 9, 9),
        // Kept by inclusive time although its self time is under the bar.
        row("Parent", 1, 600, 1),
    ];
    // 1e-5 of 1,000,000 cycles: scopes need 10 cycles of self or inclusive.
    let limit = tables::RowLimit::AboveShare {
        min_share: 0.000_01,
        span_cycles: 1_000_000,
    };
    let table = tables::timer_table(&names, rows.clone(), 5, limit, 1_000);
    assert_eq!(
        table
            .rows
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Big", "Edge", "Parent"]
    );
    let remainder = table.remainder.as_ref().expect("Tiny is below the bar");
    assert_eq!((remainder.rows, remainder.calls), (1, 7));
    assert_eq!(remainder.self_ms, 9.0);
    let emitted = table.rows.iter().map(|row| row.self_ms).sum::<f64>();
    assert!((emitted + remainder.self_ms - table.traced_ms).abs() < 1e-9);
    assert_eq!(
        table.evidence,
        RowEvidence::CompleteAboveThreshold {
            min_share: 0.000_01,
            min_ms: 10.0,
            emitted: 3,
            total: 4
        }
    );
    // Everything above the bar: exact.
    let all = tables::RowLimit::AboveShare {
        min_share: 0.000_001,
        span_cycles: 1_000_000,
    };
    let exact = tables::timer_table(&names, rows, 5, all, 1_000);
    assert_eq!(exact.evidence, RowEvidence::Exact);
    assert_eq!(exact.rows.len(), 4);
}

#[test]
fn all_workers_table_sums_worker_threads_and_follows_the_row_mode() {
    let mut aggregator = ScopeAggregator::new(
        Segments::new(vec![0, 1_000]),
        Vec::new(),
        FxHashMap::default(),
    );
    aggregator.register_spec(1, "Job");
    aggregator.register_spec(2, "Other");
    let job = CpuTimerRef::Spec(1);
    for (thread, start, end) in [(10, 0, 30), (11, 0, 20), (11, 20, 25)] {
        let timer = if end == 25 { CpuTimerRef::Spec(2) } else { job };
        aggregator.begin(thread, start, timer);
        aggregator.end(thread, end);
    }
    let aggregate = aggregator.finish();
    let labels = [(10, "Foreground Worker #0"), (11, "Background Worker #0")]
        .into_iter()
        .map(|(id, name)| {
            (
                id,
                tables::ThreadLabel {
                    name: name.to_owned(),
                    role: ThreadRole::Worker,
                    source: ThreadNameSource::ThreadInfo,
                },
            )
        })
        .collect::<FxHashMap<_, _>>();
    let report = |rows| {
        let context = tables::ReportContext {
            frequency: 1_000,
            top_rows: 1,
            rows,
            tree_min_share: 0.01,
            segment_frames: &[2],
            segment_cycles: &[1_000],
            range_frames: 2,
            range_cycles: 1_000,
            regimes: true,
        };
        tables::workers(&aggregate, &labels, &context)
    };
    let top = report(RowMode::Top);
    let all = &top.all_workers;
    assert_eq!(all.thread, ALL_WORKERS);
    assert_eq!(all.range.traced_ms, 55.0);
    assert_eq!(all.range.rows[0].name, "Job");
    assert_eq!(
        (all.range.rows[0].calls, all.range.rows[0].self_ms),
        (2, 50.0)
    );
    assert!(matches!(
        all.range.evidence,
        RowEvidence::BoundedTopN { .. }
    ));
    assert!(all.regimes.is_empty(), "one segment repeats the range");
    let complete = report(RowMode::Complete {
        min_share: COMPLETE_MIN_SHARE,
    });
    assert_eq!(complete.all_workers.range.rows.len(), 2);
    assert_eq!(complete.all_workers.range.evidence, RowEvidence::Exact);
}
