//! Index tests that need no local captures.

use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use rustc_hash::FxHashMap;

use super::build::{WriteInput, write_index};
use super::format::{
    Manifest, SourceRecord, decode_directory_entry, decode_manifest, encode_manifest,
};
use super::*;
use crate::utrace::CpuTimelineQuery;
use crate::utrace_digest::TimestampedAnnotations;
use crate::utrace_monotonic_timeline::persist::test_support::{index_from_events, page_entries};
use crate::utrace_monotonic_timeline::persist::{
    NextPage, RunEnd, ScopeVisitor, WalkFrame, for_each_interval_in_memory, walk_pages,
};
use crate::utrace_monotonic_timeline::{CpuMonotonicTimelineIndex, CpuTimerRef};
use crate::utrace_timer_stats::{CpuTimerStatsQuery, TimerGrouping};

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
        .chunks_exact(2)
        .map(|pair| (pair[0] << 4) | pair[1])
        .collect()
}

fn temp_path(name: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "utrace-index-test-{}-{nonce}-{name}",
        std::process::id()
    ))
}

fn no_annotations() -> TimestampedAnnotations {
    TimestampedAnnotations {
        bookmarks: vec![(5, "first".into()), (50_000, "second".into())],
        bookmarks_dropped: 0,
        log_messages: vec![(7, 1), (60_000, 1)],
        log_messages_dropped: 0,
        log_points: vec![(
            1,
            "LogTest".into(),
            crate::utrace::LogVerbosity::Warning,
            "hello %d".into(),
        )],
    }
}

fn write(timeline: &CpuMonotonicTimelineIndex, compress: bool) -> Vec<u8> {
    let info = timeline.info();
    let source = SourceRecord {
        name: "synthetic.utrace".into(),
        bytes: info.source_bytes,
        fingerprint: info.source_fingerprint,
        sample_hash: 0,
    };
    let annotations = no_annotations();
    let mut bytes = Vec::new();
    write_index(
        &WriteInput {
            source: &source,
            timeline,
            thread_names: FxHashMap::default(),
            frames: &[],
            annotations: &annotations,
            dashboard_interval_count: info.indexed_interval_count,
        },
        BuildOptions { compress },
        &mut bytes,
    )
    .unwrap();
    bytes
}

fn open(bytes: &[u8]) -> TraceIndex<CountingSource<MemorySource<&[u8]>>> {
    TraceIndex::open(CountingSource::new(MemorySource(bytes))).unwrap()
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
        let ordinals = (thread.first_page as usize
            ..(thread.first_page + thread.page_count) as usize)
            .collect::<Vec<_>>();
        let mut pages = index.load_pages(&ordinals).unwrap().into_iter();
        walk_pages::<IndexError>(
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
    index: &TraceIndex<CountingSource<MemorySource<&[u8]>>>,
    ranges: &[(Option<u64>, Option<u64>)],
) {
    for &(start, end) in ranges {
        for thread_id in [None, Some(2), Some(3)] {
            let query = CpuTimelineQuery {
                start_cycle: start,
                end_cycle: end,
                thread_id,
                search: None,
                limit: Some(10_000),
            };
            for overview in [false, true] {
                let expected = if overview {
                    timeline.query_overview(&query)
                } else {
                    timeline.query(&query)
                };
                match (expected, index.intervals(&query, overview)) {
                    (Ok(expected), Ok(actual)) => {
                        assert_eq!(
                            expected, actual,
                            "intervals {start:?}..{end:?} {thread_id:?}"
                        );
                    }
                    (Err(_), Err(_)) => {}
                    (left, right) => panic!("{start:?}..{end:?}: {left:?} vs {right:?}"),
                }
            }
            for group_by in [TimerGrouping::Identity, TimerGrouping::Timer] {
                let query = CpuTimerStatsQuery {
                    group_by,
                    start_cycle: start,
                    end_cycle: end,
                    thread_id,
                    search: None,
                    limit: Some(10_000),
                };
                match (timeline.aggregate_timers(&query), index.timer_stats(&query)) {
                    (Ok(expected), Ok(actual)) => assert_eq!(expected, actual),
                    (Err(_), Err(_)) => {}
                    (left, right) => panic!("{start:?}..{end:?}: {left:?} vs {right:?}"),
                }
            }
        }
    }
}

/// One long outer scope over thousands of short children, on two threads.
fn long_scope_timeline() -> CpuMonotonicTimelineIndex {
    let mut events = Vec::new();
    for thread in [2_u16, 3] {
        events.push((thread, 0, Some(CpuTimerRef::Spec(1))));
        for child in 0..20_000_u64 {
            events.push((thread, child * 4 + 1, Some(CpuTimerRef::Spec(2))));
            if child % 7 == 0 {
                events.push((thread, child * 4 + 2, Some(CpuTimerRef::Metadata(9))));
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
    index_from_events(&[(1, "outer"), (2, "child"), (3, "open")], &events, b"long")
}

#[test]
fn committed_tiny_traces_round_trip_through_verify() {
    for (name, hex, scope) in [
        ("comparison-work.utrace", COMPARISON_WORK, "Work"),
        ("normal-prologue-work.utrace", NORMAL_PROLOGUE_WORK, "Work"),
    ] {
        let path = temp_path(name);
        std::fs::write(&path, fixture_bytes(hex)).unwrap();
        let report = verify_trace(
            &path,
            &VerifyOptions {
                scopes: vec![scope.into()],
                max_frames: None,
            },
        )
        .unwrap();
        assert!(report.passed, "{name}: {:#?}", report.checks);
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.name.contains("instances"))
        );
        assert!(
            report
                .checks
                .iter()
                .all(|check| check.compared > 0 || check.name.contains("callers"))
        );

        let output = temp_path(&format!("{name}.utidx"));
        let built = build_index(&path, &output, BuildOptions::default()).unwrap();
        assert_eq!(built.begin_count, built.dashboard_interval_count);
        let index = TraceIndex::open(FileSource::open(&output).unwrap()).unwrap();
        assert_eq!(
            index
                .check_source(&path, SourceCheckMode::Full)
                .unwrap()
                .mode,
            SourceCheckMode::Full
        );
        let instances = index
            .instances(&InstanceQuery {
                scope: ScopeSelector::Name(scope.into()),
                range: None,
                thread_id: None,
                limit: 10,
                max_ancestors: 4,
            })
            .unwrap();
        assert_eq!(instances.instance_count, built.completed_scope_count);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&output);
    }
}

#[test]
fn ranges_starting_inside_a_long_scope_match_memory() {
    let timeline = long_scope_timeline();
    for compress in [true, false] {
        let bytes = write(&timeline, compress);
        let index = open(&bytes);
        assert!(index.manifest().page_count > 4);
        assert_eq!(disk_intervals(&index), memory_intervals(&timeline));
        assert_queries_match(
            &timeline,
            &index,
            &[
                (Some(50_001), Some(50_100)),
                (Some(50_001), Some(50_001)),
                (Some(32_769), Some(65_540)),
                (Some(99_999), Some(100_050)),
                (None, None),
                (Some(0), Some(3)),
                (Some(200_000), Some(300_000)),
            ],
        );
        // The outer scope is found from a range in its middle, with its full
        // duration and no enclosing scope.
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
        // Unterminated scopes are reported at the trace end.
        let open_scope = index
            .instances(&InstanceQuery {
                scope: ScopeSelector::Name("open".into()),
                range: None,
                thread_id: Some(3),
                limit: 5,
                max_ancestors: 4,
            })
            .unwrap();
        assert_eq!(open_scope.instance_count, 1);
        assert!(!open_scope.instances[0].terminated);
        assert_eq!(open_scope.instances[0].end_cycle, 100_030);
        // Children of the outer scope, clipped to the range.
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
        // Instances counted over the whole trace agree with the begin count.
        let children = index
            .instances(&InstanceQuery {
                scope: ScopeSelector::Name("child".into()),
                range: None,
                thread_id: None,
                limit: 3,
                max_ancestors: 4,
            })
            .unwrap();
        assert_eq!(children.instance_count, children.scope.trace_begin_count);
        assert!(children.truncated);
        assert_eq!(children.instances.len(), 3);
        // The longest is the 10-cycle child inside the never-ending `open`.
        assert_eq!(children.instances[0].ancestors, vec!["open".to_owned()]);
        assert_eq!(children.instances[0].duration_cycles, 10);
        assert_eq!(children.instances[1].ancestors, vec!["outer".to_owned()]);
    }
}

#[test]
fn deep_stack_across_page_boundaries_matches_memory() {
    let depth = page_entries() as u64 * 2 + 300;
    let mut events = Vec::new();
    for level in 0..depth {
        events.push((2, level, Some(CpuTimerRef::Spec(1))));
    }
    // Leaves at the deepest level straddle several page boundaries.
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
    let bytes = write(&timeline, true);
    let index = open(&bytes);
    assert!(index.manifest().page_count >= 4);
    assert!(
        index
            .directory()
            .unwrap()
            .iter()
            .any(|page| page.stack_depth as u64 > page_entries() as u64)
    );
    assert_eq!(disk_intervals(&index), memory_intervals(&timeline));
    let boundaries = index
        .directory()
        .unwrap()
        .iter()
        .map(|page| page.begin_cycle)
        .collect::<Vec<_>>();
    let mut ranges = vec![(None, None)];
    for begin in boundaries {
        ranges.push((Some(begin.saturating_sub(2)), Some(begin + 2)));
    }
    assert_queries_match(&timeline, &index, &ranges);
    let leaves = index
        .instances(&InstanceQuery {
            scope: ScopeSelector::Name("leaf".into()),
            range: None,
            thread_id: None,
            limit: 2,
            max_ancestors: 32,
        })
        .unwrap();
    assert_eq!(leaves.instance_count, page_entries() as u64);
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
    assert_eq!(
        nested
            .callees
            .iter()
            .find(|row| row.name == "leaf")
            .unwrap()
            .count,
        page_entries() as u64
    );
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

#[test]
fn empty_and_reversed_ranges_are_handled_like_memory() {
    let timeline = long_scope_timeline();
    let bytes = write(&timeline, true);
    let index = open(&bytes);
    assert_queries_match(
        &timeline,
        &index,
        &[(Some(10), Some(10)), (Some(20), Some(10))],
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
}

#[test]
fn stale_sources_are_rejected() {
    let trace = temp_path("stale.utrace");
    std::fs::write(&trace, fixture_bytes(COMPARISON_WORK)).unwrap();
    let output = temp_path("stale.utidx");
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
    changed.push(0);
    std::fs::write(&trace, &changed).unwrap();
    assert!(matches!(
        index.check_source(&trace, SourceCheckMode::Sampled),
        Err(IndexError::Stale(_))
    ));
    let _ = std::fs::remove_file(&trace);
    let _ = std::fs::remove_file(&output);
}

fn exercise<S: RangeSource>(index: &TraceIndex<S>) {
    let _ = index.intervals(&CpuTimelineQuery::default(), false);
    let _ = index.timer_stats(&CpuTimerStatsQuery::default());
    let _ = index.instances(&InstanceQuery {
        scope: ScopeSelector::Name("child".into()),
        range: None,
        thread_id: None,
        limit: 3,
        max_ancestors: 3,
    });
    let _ = index.butterfly(&ButterflyQuery {
        scope: ScopeSelector::Contains("o".into()),
        range: None,
        thread_id: None,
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
}

#[test]
fn truncated_and_corrupted_indexes_fail_without_panicking() {
    let mut events = Vec::new();
    for scope in 0..3_000_u64 {
        events.push((2, scope * 10, Some(CpuTimerRef::Spec(1))));
        events.push((2, scope * 10 + 1, Some(CpuTimerRef::Spec(2))));
        events.push((2, scope * 10 + 2, None));
        events.push((2, scope * 10 + 5, None));
    }
    let timeline = index_from_events(&[(1, "outer"), (2, "child")], &events, b"small");
    for compress in [true, false] {
        let bytes = write(&timeline, compress);
        for cut in [
            0,
            1,
            16,
            31,
            bytes.len() / 3,
            bytes.len() / 2,
            bytes.len() - 1,
        ] {
            let truncated = &bytes[..cut];
            assert!(
                TraceIndex::open(MemorySource(truncated)).is_err(),
                "truncated to {cut} bytes"
            );
        }
        // Bytes a whole-range interval query depends on: every page and the
        // catalog and directory sections. Damage there must be reported.
        let pristine = TraceIndex::open(MemorySource(bytes.as_slice())).unwrap();
        let mut guarded = pristine
            .directory()
            .unwrap()
            .iter()
            .map(|page| (page.offset, page.offset + u64::from(page.stored_len)))
            .collect::<Vec<_>>();
        for kind in [
            SectionKind::Strings,
            SectionKind::SpecCatalog,
            SectionKind::MetadataCatalog,
            SectionKind::PageDirectory,
        ] {
            let section = pristine.manifest().section(kind).unwrap();
            guarded.push((section.offset, section.offset + section.stored_len));
        }
        let mut damaged_queries = 0;
        for position in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[position] ^= 0xa5;
            if let Ok(index) = TraceIndex::open(MemorySource(damaged.as_slice())) {
                exercise(&index);
                damaged_queries += 1;
                let at = position as u64;
                if guarded.iter().any(|(start, end)| at >= *start && at < *end) {
                    assert!(
                        index
                            .intervals(&CpuTimelineQuery::default(), false)
                            .is_err(),
                        "damage at {position} went unnoticed"
                    );
                }
            }
        }
        assert!(damaged_queries > 0);
    }
}

#[test]
fn file_provided_counts_are_bounded_before_allocation() {
    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        experimental: true,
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
        sections: Vec::new(),
        threads: Vec::new(),
    };
    let bytes = encode_manifest(&manifest);
    assert_eq!(decode_manifest(&bytes, 1_000).unwrap(), manifest);
    let len = bytes.len();
    for (field, value) in [
        (len - 8, u32::MAX),
        (len - 8, 1_000),
        (len - 4, 60_000),
        (len - 4, u32::MAX),
    ] {
        let mut patched = bytes.clone();
        patched[field..field + 4].copy_from_slice(&value.to_le_bytes());
        assert!(decode_manifest(&patched, 1_000).is_err());
    }
    // A directory entry claiming a huge page is rejected before any read.
    let mut entry = Vec::new();
    for value in [0_u64, 0, 16] {
        entry.extend_from_slice(&value.to_le_bytes());
    }
    for value in [100_u32, u32::MAX, 1, 1, 1, 0] {
        entry.extend_from_slice(&value.to_le_bytes());
    }
    let mut reader = uasset_parser::Reader::new(&entry);
    assert!(decode_directory_entry(&mut reader, 1_000).is_err());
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
    let bytes = write(&timeline, true);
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

    // Opening touches no page bytes.
    let recording = Recording {
        bytes: &bytes,
        log: Mutex::new(Vec::new()),
    };
    let recorded = TraceIndex::open(&recording).unwrap();
    let open_ranges = recording.log.lock().unwrap().clone();
    let pages = recorded.directory().unwrap().to_vec();
    for (offset, len) in open_ranges {
        for page in &pages {
            let overlaps = offset < page.offset + u64::from(page.stored_len)
                && page.offset < offset + len as u64;
            assert!(!overlaps, "open read page bytes at {offset}+{len}");
        }
    }

    // A range query reads the catalogs and directory once, in one round trip,
    // then exactly the pages of its window in a second.
    let query = CpuTimelineQuery {
        start_cycle: Some(50_001),
        end_cycle: Some(50_100),
        thread_id: Some(2),
        search: None,
        limit: Some(10),
    };
    index.intervals(&query, false).unwrap();
    let first = index.source().stats().since(opened);
    let manifest = index.manifest();
    let core = [
        SectionKind::Strings,
        SectionKind::SpecCatalog,
        SectionKind::MetadataCatalog,
        SectionKind::PageDirectory,
    ]
    .iter()
    .map(|kind| manifest.section(*kind).unwrap().stored_len)
    .sum::<u64>();
    let thread = manifest
        .threads
        .iter()
        .find(|thread| thread.thread_id == 2)
        .unwrap();
    let window = index.window(thread, 50_001, 50_100).unwrap();
    let page_bytes = window
        .clone()
        .map(|ordinal| u64::from(index.directory().unwrap()[ordinal].stored_len))
        .sum::<u64>();
    assert_eq!(first.round_trips, 2);
    assert_eq!(first.requests, 4 + window.len() as u64);
    assert_eq!(first.bytes, core + page_bytes);
    // Cached catalogs: a repeat reads only its pages.
    let before = index.source().stats();
    index.intervals(&query, false).unwrap();
    let second = index.source().stats().since(before);
    assert_eq!(second.round_trips, 1);
    assert_eq!(second.bytes, page_bytes);
}
