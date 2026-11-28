//! Exhaustive slice equivalence against a real capture.
//!
//! Ignored by default because it needs a local multi-hundred-megabyte trace:
//!
//! ```text
//! UTRACE_SLICE_CAPTURE=path/to/capture.utrace \
//!   cargo test --release --test utrace_slice_equivalence -- --ignored --nocapture
//! ```
//!
//! Optional: `UTRACE_SLICE_WINDOWS=start:end,start:end` overrides the window
//! choice, `UTRACE_SLICE_OUTPUT=path` keeps the written slice.
//!
//! Without overrides the windows are the longest game frame plus the frame
//! after it, and two consecutive game frames from the middle of the capture.
//! The test builds CPU timeline indexes for both files and compares every
//! interval overlapping the windows (thread, spec, name, rendered name,
//! metadata id, start and end cycle, with multiplicity), checks that the slice
//! holds no interval outside the windows, and compares frame markers.
#![cfg(feature = "utrace")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use utrace_parser::utrace::{
    CpuTimelineInterval, FrameMarker, FrameMarkerKind, build_cpu_timeline_index, dashboard,
    visit_cpu_timeline_index,
};
use utrace_parser::utrace_slice::{PacketCompression, SliceOptions, SliceWindow, slice_trace};

type IntervalKey = (u16, u32, String, Option<String>, Option<u32>, u64, u64);

fn key(interval: CpuTimelineInterval) -> IntervalKey {
    (
        interval.thread_id,
        interval.spec_id,
        interval.name,
        interval.rendered_name,
        interval.metadata_id,
        interval.start_cycle,
        interval.end_cycle,
    )
}

/// Every interval of an index that overlaps some window, with multiplicity.
fn collect(index: &Path, windows: &[SliceWindow]) -> BTreeMap<IntervalKey, u64> {
    let low = windows
        .iter()
        .map(|window| window.start_cycle)
        .min()
        .unwrap_or(0);
    let high = windows
        .iter()
        .map(|window| window.end_cycle)
        .max()
        .unwrap_or(1)
        - 1;
    let mut out = BTreeMap::new();
    let info = visit_cpu_timeline_index(index, low, high, |interval| {
        if overlaps(windows, interval.start_cycle, interval.end_cycle) {
            *out.entry(key(interval)).or_default() += 1;
        }
    })
    .expect("read timeline index");
    assert!(!info.truncated, "timeline index must not be truncated");
    out
}

fn overlaps(windows: &[SliceWindow], start: u64, end: u64) -> bool {
    windows
        .iter()
        .any(|window| start < window.end_cycle && end >= window.start_cycle)
}

fn in_window(windows: &[SliceWindow], cycle: u64) -> bool {
    windows
        .iter()
        .any(|window| window.start_cycle <= cycle && cycle < window.end_cycle)
}

fn parse_windows(value: &str) -> Vec<SliceWindow> {
    value
        .split(',')
        .map(|window| {
            let (start, end) = window.split_once(':').expect("start:end");
            SliceWindow {
                start_cycle: start.parse().expect("start cycle"),
                end_cycle: end.parse().expect("end cycle"),
            }
        })
        .collect()
}

fn default_windows(source: &[u8]) -> Vec<SliceWindow> {
    let full = dashboard(source).expect("dashboard of the full capture");
    let frames = full
        .frame_timing
        .expect("capture has frame timing")
        .frames
        .into_iter()
        .filter(|frame| frame.frame_type == 0)
        .collect::<Vec<_>>();
    assert!(frames.len() >= 6, "need at least six game frames");
    let longest = (0..frames.len() - 1)
        .max_by_key(|index| frames[*index].duration_cycles)
        .expect("frames");
    let worst = SliceWindow {
        start_cycle: frames[longest].begin_cycle,
        end_cycle: frames[longest + 1].end_cycle,
    };
    let mut middle = frames.len() / 2;
    if middle.abs_diff(longest) < 3 {
        middle = (longest + frames.len() / 3) % (frames.len() - 1);
    }
    let ordinary = SliceWindow {
        start_cycle: frames[middle].begin_cycle,
        end_cycle: frames[middle + 1].end_cycle,
    };
    println!(
        "worst frame {} lasts {} cycles; ordinary frames start at index {middle}",
        longest, frames[longest].duration_cycles
    );
    vec![worst, ordinary]
}

fn marker_key(marker: &FrameMarker) -> (bool, u64, u8, u16) {
    (
        marker.kind == FrameMarkerKind::Begin,
        marker.cycle,
        marker.frame_type,
        marker.thread_id,
    )
}

fn temp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("utrace-slice-{}-{name}", std::process::id()))
}

#[test]
#[ignore = "needs a local capture in UTRACE_SLICE_CAPTURE"]
fn slice_keeps_every_window_interval_and_nothing_else() {
    let capture =
        PathBuf::from(std::env::var_os("UTRACE_SLICE_CAPTURE").expect("set UTRACE_SLICE_CAPTURE"));
    let source = std::fs::read(&capture).expect("read capture");
    let windows = match std::env::var("UTRACE_SLICE_WINDOWS") {
        Ok(value) => parse_windows(&value),
        Err(_) => default_windows(&source),
    };
    for window in &windows {
        println!("window {}:{}", window.start_cycle, window.end_cycle);
    }
    let slice = slice_trace(
        &source,
        &SliceOptions {
            windows: windows.clone(),
            packet_compression: PacketCompression::None,
        },
    )
    .expect("slice capture");
    let report = &slice.report;
    println!(
        "slice {} -> {} bytes; cpu scopes kept {} dropped {}; unresolved-in-source {}",
        report.input_bytes,
        report.output_bytes,
        report.cpu.scopes_kept,
        report.cpu.scopes_dropped,
        report.cpu.metadata_scopes_unresolved_in_source
    );
    assert_eq!(report.cpu.reencode_mismatches, 0);
    if let Some(path) = std::env::var_os("UTRACE_SLICE_OUTPUT") {
        std::fs::write(path, &slice.bytes).expect("write slice");
    }

    let full_index = temp_path("full.idx");
    let slice_index = temp_path("slice.idx");
    let full_info =
        build_cpu_timeline_index(&source, &full_index, 1_000_000_000).expect("full index");
    let slice_info =
        build_cpu_timeline_index(&slice.bytes, &slice_index, 1_000_000_000).expect("slice index");
    assert_eq!(
        slice_info.total_interval_count,
        slice_info.indexed_interval_count
    );
    drop(source);

    let full = collect(&full_index, &windows);
    let sliced = collect(&slice_index, &windows);

    // The slice must hold nothing that misses every window.
    let mut outside = 0_u64;
    let mut whole_count = 0_u64;
    visit_cpu_timeline_index(&slice_index, 0, u64::MAX, |interval| {
        whole_count += 1;
        if !overlaps(&windows, interval.start_cycle, interval.end_cycle) {
            outside += 1;
        }
    })
    .expect("read slice index");

    let full_count = full.values().sum::<u64>();
    let slice_count = sliced.values().sum::<u64>();
    let mut missing = 0_u64;
    for (interval, count) in &full {
        let have = sliced.get(interval).copied().unwrap_or(0);
        if have < *count {
            missing += count - have;
            if missing <= 5 {
                println!("missing from slice: {interval:?}");
            }
        }
    }
    let mut extra = 0_u64;
    let mut extra_without_metadata = 0_u64;
    for (interval, count) in &sliced {
        let have = full.get(interval).copied().unwrap_or(0);
        if *count > have {
            extra += count - have;
            if interval.4.is_none() {
                extra_without_metadata += count - have;
                println!("extra non-metadata interval in slice: {interval:?}");
            }
        }
    }
    println!(
        "full index {} intervals; slice index {} intervals",
        full_info.total_interval_count, slice_info.total_interval_count
    );
    println!(
        "overlapping windows: full {full_count}, slice {slice_count}; missing {missing}, extra {extra}"
    );
    println!("slice intervals overlapping no window: {outside} of {whole_count}");

    // Frame markers inside the windows match, and every other slice marker is
    // a real marker of the full trace (the partner of an overlapping frame).
    let full_dashboard = dashboard(&std::fs::read(&capture).expect("reread")).expect("dashboard");
    let slice_dashboard = dashboard(&slice.bytes).expect("slice dashboard");
    let full_markers = full_dashboard
        .frames
        .iter()
        .map(marker_key)
        .collect::<Vec<_>>();
    let slice_markers = slice_dashboard
        .frames
        .iter()
        .map(marker_key)
        .collect::<Vec<_>>();
    let inside = |markers: &[(bool, u64, u8, u16)]| {
        let mut inside = markers
            .iter()
            .filter(|marker| in_window(&windows, marker.1))
            .copied()
            .collect::<Vec<_>>();
        inside.sort_unstable();
        inside
    };
    let full_inside = inside(&full_markers);
    let slice_inside = inside(&slice_markers);
    let partners = slice_markers
        .iter()
        .filter(|marker| !in_window(&windows, marker.1))
        .collect::<Vec<_>>();
    let partners_real = partners.iter().all(|marker| full_markers.contains(marker));
    println!(
        "frame markers in windows: full {}, slice {}; partners outside windows {} (all real: {partners_real})",
        full_inside.len(),
        slice_inside.len(),
        partners.len()
    );

    let _ = std::fs::remove_file(&full_index);
    let _ = std::fs::remove_file(&slice_index);

    assert_eq!(missing, 0, "slice lost intervals that overlap a window");
    assert_eq!(extra_without_metadata, 0);
    assert_eq!(
        extra, report.cpu.metadata_scopes_unresolved_in_source,
        "only scopes the full-trace reader cannot name may be extra"
    );
    assert_eq!(outside, 0, "slice holds intervals outside every window");
    assert_eq!(full_inside, slice_inside, "frame markers in windows differ");
    assert!(partners_real);
}
