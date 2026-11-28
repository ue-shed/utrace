//! Synthetic-trace tests for the slicer. Each trace is built byte by byte so
//! the cases do not depend on local captures.

use std::path::PathBuf;

use super::*;
use crate::utrace::{
    CpuTimelineQuery, FrameMarkerKind, build_cpu_timeline_index, coverage, dashboard, inspect,
    inventory, query_cpu_timeline_index,
};
use crate::utrace_test_trace::{B, Batch, MYSTERY, TraceBuilder};

/// The scenario every structural test slices: see the comments per thread.
fn scenario() -> Vec<u8> {
    let mut trace = TraceBuilder::new();
    // Thread 2: Long [90, 3500] spans both windows. Outer [100, 900] spans
    // the W1 boundary; its first child is outside, its second inside.
    // Dropped [1000, 2000] has nested children and lies between windows; it
    // is split over batches so one batch keeps nothing.
    trace.frame(2, true, B + 450).frame(2, false, B + 650);
    trace.batch(
        2,
        Batch::default()
            .enter(B + 90, 3)
            .enter(B + 100, 1)
            .enter(B + 150, 2)
            .leave(B + 200)
            .enter(B + 520, 2)
            .leave(B + 530),
    );
    trace.frame(2, true, B + 700).frame(2, false, B + 800);
    trace.batch(
        2,
        Batch::default()
            .leave(B + 900)
            .enter(B + 1000, 4)
            .enter(B + 1100, 2),
    );
    trace.batch(
        2,
        Batch::default()
            .enter(B + 1150, 2)
            .leave(B + 1180)
            .leave(B + 1200)
            .leave(B + 2000),
    );
    trace.metadata(3, 77);
    trace.batch(
        2,
        Batch::default()
            .enter(B + 3010, 2)
            .leave(B + 3020)
            .leave(B + 3500),
    );
    trace.frame(2, true, B + 3050).frame(2, false, B + 3200);
    // Thread 3: timed points, an unclassified event, a metadata scope inside
    // W2 and a scope after every window.
    trace.counter(3, B + 550, 1).counter(3, B + 700, 2);
    trace.normal(3, MYSTERY, true, &5_u32.to_le_bytes(), None);
    trace.batch(
        3,
        Batch::default()
            .enter_metadata(B + 3040, 77)
            .leave(B + 3060),
    );
    trace.batch(3, Batch::default().enter(B + 10_000, 5).leave(B + 11_000));
    // Thread 5: no activity in any window.
    trace.batch(5, Batch::default().enter(B + 12_000, 5).leave(B + 13_000));
    // Thread 4: two scopes never closed, one before the windows end and one
    // after.
    trace.batch(4, Batch::default().enter(B + 50, 5));
    trace.batch(4, Batch::default().enter(B + 20_000, 5));
    trace.build()
}

fn windows(ranges: &[(u64, u64)]) -> Vec<SliceWindow> {
    ranges
        .iter()
        .map(|&(start, end)| SliceWindow {
            start_cycle: B + start,
            end_cycle: B + end,
        })
        .collect()
}

fn slice(source: &[u8], windows: Vec<SliceWindow>) -> TraceSlice {
    slice_trace(
        source,
        &SliceOptions {
            windows,
            packet_compression: PacketCompression::None,
        },
    )
    .expect("slice")
}

fn temp_index(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "utrace-slice-unit-{}-{name}-{:?}.idx",
        std::process::id(),
        std::thread::current().id()
    ))
}

type Interval = (u16, String, u64, u64);

fn intervals(source: &[u8], name: &str) -> Vec<Interval> {
    let path = temp_index(name);
    build_cpu_timeline_index(source, &path, 1_000).expect("index");
    let result = query_cpu_timeline_index(
        &path,
        &CpuTimelineQuery {
            start_cycle: Some(0),
            end_cycle: Some(u64::MAX),
            limit: Some(1_000),
            ..CpuTimelineQuery::default()
        },
    )
    .expect("query");
    let _ = std::fs::remove_file(&path);
    let mut intervals = result
        .intervals
        .into_iter()
        .map(|interval| {
            (
                interval.thread_id,
                interval.rendered_name.unwrap_or(interval.name),
                interval.start_cycle - B,
                interval.end_cycle - B,
            )
        })
        .collect::<Vec<_>>();
    intervals.sort();
    intervals
}

fn overlapping(all: &[Interval], windows: &[SliceWindow]) -> Vec<Interval> {
    all.iter()
        .filter(|interval| {
            windows.iter().any(|window| {
                B + interval.2 < window.end_cycle && B + interval.3 >= window.start_cycle
            })
        })
        .cloned()
        .collect()
}

#[test]
fn scenario_opens_with_every_reader() {
    let source = scenario();
    let sliced = slice(&source, windows(&[(500, 600), (3000, 3100)]));
    for bytes in [&source, &sliced.bytes] {
        inspect(bytes).expect("inspect");
        inventory(bytes).expect("inventory");
        coverage(bytes, None).expect("coverage");
        dashboard(bytes).expect("dashboard");
    }
    let path = temp_index("opens");
    build_cpu_timeline_index(&sliced.bytes, &path, 1_000).expect("timeline index");
    let _ = std::fs::remove_file(path);
}

#[test]
fn cpu_scopes_follow_the_overlap_rule() {
    let source = scenario();
    let windows = windows(&[(500, 600), (3000, 3100)]);
    let sliced = slice(&source, windows.clone());
    let full = intervals(&source, "full");
    let kept = intervals(&sliced.bytes, "slice");

    // Boundary-spanning, two-window and in-window scopes, true timestamps.
    assert_eq!(
        kept,
        vec![
            (2, "Child".to_owned(), 520, 530),
            (2, "Child".to_owned(), 3010, 3020),
            (2, "Long".to_owned(), 90, 3500),
            (2, "Outer".to_owned(), 100, 900),
            (3, "Tagged".to_owned(), 3040, 3060),
        ]
    );
    // Exactly the full trace's overlapping intervals, nothing else.
    assert_eq!(kept, overlapping(&full, &windows));
    let report = &sliced.report;
    // Outer, Child, Long, Child, metadata scope.
    assert_eq!(report.cpu.scopes_kept, 5);
    // Child (150), Dropped and its two nested children, Idle on threads 3, 5.
    assert_eq!(report.cpu.scopes_dropped, 6);
    assert_eq!(report.cpu.open_scopes_kept, 1);
    assert_eq!(report.cpu.open_scopes_dropped, 1);
    assert_eq!(report.cpu.reencode_mismatches, 0);
    assert_eq!(report.cpu.metadata_records_kept, 1);
    assert_eq!(report.cpu.metadata_records_moved_to_front, 1);
    // The batch holding only Dropped's grandchild is gone, as are the batches
    // of the idle scopes and of thread 4's late open scope.
    assert_eq!(report.cpu.batches_in, 9);
    assert_eq!(report.cpu.batches_out, 5);
    // Thread 5 had nothing in any window and writes no stream at all.
    let threads = inspect(&sliced.bytes).expect("inspect").packets.threads;
    assert!(threads.iter().all(|thread| thread.thread_id != 5));
}

#[test]
fn frames_points_and_unknown_events_are_kept_by_rule() {
    let source = scenario();
    let windows = windows(&[(500, 600), (3000, 3100)]);
    let sliced = slice(&source, windows);
    let frames = dashboard(&sliced.bytes).expect("dashboard").frames;
    let cycles = frames
        .iter()
        .map(|marker| (marker.kind == FrameMarkerKind::Begin, marker.cycle - B))
        .collect::<Vec<_>>();
    // Frames overlapping a window keep both markers; [700, 800] is dropped.
    assert_eq!(
        cycles,
        vec![(true, 450), (false, 650), (true, 3050), (false, 3200)]
    );
    let counter = sliced
        .report
        .event_types
        .iter()
        .find(|event| event.event == "SetValueInt")
        .expect("counter row");
    assert_eq!((counter.kept, counter.dropped), (1, 1));
    assert_eq!(sliced.report.fallback_event_types, vec!["Game.Mystery"]);
    let full_dispatch = dashboard(&source).unwrap().dispatch.unwrap();
    let slice_dispatch = dashboard(&sliced.bytes).unwrap().dispatch.unwrap();
    assert!(full_dispatch.synced_event_count > slice_dispatch.synced_event_count);
    // Kept serials are renumbered, so the slice has no serial gaps.
    assert_eq!(slice_dispatch.gap_count, 0);
    assert_eq!(slice_dispatch.missing_serial_count, 0);
}

#[test]
fn empty_window_keeps_definitions_and_open_scopes_only() {
    let source = scenario();
    let sliced = slice(&source, windows(&[(50_000, 60_000)]));
    let report = &sliced.report;
    assert_eq!(report.cpu.scopes_kept, 0);
    // Thread 4's scope opened at 50 and never closed, so it is still open
    // during the window; the one opened at 20000 is too.
    assert_eq!(report.cpu.open_scopes_kept, 2);
    assert!(intervals(&sliced.bytes, "empty").is_empty());
    let frames = dashboard(&sliced.bytes).expect("dashboard").frames;
    assert!(frames.is_empty());
    assert!(sliced.bytes.len() < source.len());
}

#[test]
fn lz4_packets_round_trip() {
    let source = scenario();
    let windows = windows(&[(500, 600), (3000, 3100)]);
    let plain = slice(&source, windows.clone());
    let compressed = slice_trace(
        &source,
        &SliceOptions {
            windows,
            packet_compression: PacketCompression::Lz4,
        },
    )
    .expect("lz4 slice");
    assert_eq!(
        intervals(&plain.bytes, "plain"),
        intervals(&compressed.bytes, "lz4")
    );
}

#[test]
fn invalid_windows_are_rejected() {
    let source = scenario();
    for windows in [Vec::new(), windows(&[(10, 10)]), windows(&[(20, 10)])] {
        let result = slice_trace(
            &source,
            &SliceOptions {
                windows,
                packet_compression: PacketCompression::None,
            },
        );
        assert!(matches!(result, Err(SliceError::InvalidWindows(_))));
    }
}

#[test]
fn truncated_or_corrupt_input_returns_errors_without_panicking() {
    let source = scenario();
    let windows = windows(&[(500, 600)]);
    let options = SliceOptions {
        windows,
        packet_compression: PacketCompression::None,
    };
    let mut errors = 0;
    for end in 0..source.len() {
        if slice_trace(&source[..end], &options).is_err() {
            errors += 1;
        }
    }
    // Cuts inside the header or inside a packet must fail; cuts on a packet
    // boundary are shorter valid traces.
    assert!(
        errors > source.len() / 2,
        "{errors} of {} prefixes failed",
        source.len()
    );
    assert!(slice_trace(&source[..10], &options).is_err());
    let mut corrupt = source.clone();
    for index in (8..corrupt.len()).step_by(7) {
        corrupt[index] ^= 0x5a;
        let _ = slice_trace(&corrupt, &options);
    }
    assert!(slice_trace(b"not a trace", &options).is_err());
}
