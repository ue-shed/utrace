//! Equivalence checks between an index and the paths it replaces.
//!
//! `verify_trace` decodes a capture once, writes its index to memory with
//! and without compression, and compares the index's answers with:
//! - the in-memory monotonic timeline: every interval of every thread, range
//!   queries, overviews and timer statistics for every game frame and for
//!   special and sliding ranges;
//! - `cpu.batches.intervals` from the dashboard pass;
//! - an independent recomputation of scope instances and callers/callees
//!   from a second, separate decode of the trace (the digest's CPU stream);
//! - the in-memory GPU timeline index for every GPU frame;
//! - `utrace digest` output for the embedded digest;
//! - the direct reader for every request driven through the plan/supply
//!   session in small steps.
//!
//! Lossy builds (`--min-scope-us`, `--time-resolution-us`) are compared with
//! the in-memory timeline after the same reduction, and checked
//! independently of that reduction: the stored interval streams against the
//! exact timeline filtered and quantized directly, the elided totals of every
//! scope against the exact timeline, and scope queries against the second
//! decode with the same filter. Their elision summaries are checked against
//! the exact timeline: whole-range timer statistics with summaries, summed
//! dropped counts, and the measured error on sub-ranges.

use std::path::Path;
use std::time::Instant;

use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use super::IndexError;
use super::build::{BuildOptions, Decoded, dashboard_bytes, decode_trace, write_index};
use super::format::{Codec, SectionKind};
use super::gpu::GpuRetention;
use super::model::{
    ButterflyQuery, CallTreeQuery, CycleRange, FrameType, GpuQuery, InstanceQuery, IntervalQuery,
    OverviewSource, ScopeSelector,
};
use super::reader::TraceIndex;
use super::session::{IndexRequest, IndexSession, Step};
use super::source::{CountingSource, MemorySource, RangeSource};
use crate::utrace::{
    CpuTimelineQuery, DashboardOptions, GpuTimelineDashboard, GpuTimelineMemoryIndex,
    read_event_registry, stream_cpu_scope_events,
};
use crate::utrace_monotonic_timeline::persist::{
    ElidedScopes, NextPage, Reduction, RunEnd, ScopeVisitor, WalkFrame,
    for_each_interval_in_memory, walk_pages, walk_thread,
};
use crate::utrace_monotonic_timeline::{
    CpuMonotonicTimelineIndex, CpuMonotonicTimelineSink, CpuTimelineCatalogSink, CpuTimerRef,
};
use crate::utrace_progress::ProgressiveFrameTiming;
use crate::utrace_timer_stats::{CpuTimerStatsQuery, CpuTimerStatsResult, TimerGrouping};

#[derive(Clone, Debug, Default)]
pub struct VerifyOptions {
    /// Exact scope names checked against the independent recomputation. The
    /// most frequent-but-paged scope is added automatically.
    pub scopes: Vec<String>,
    /// Compare range queries for at most this many game frames (all if None).
    pub max_frames: Option<usize>,
    /// Build options for the compressed index under test.
    pub build: Option<BuildOptions>,
}

#[derive(Clone, Debug, Serialize)]
pub struct VerifyCheck {
    pub name: String,
    pub compared: u64,
    pub mismatches: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct VerifyReport {
    pub passed: bool,
    pub index_bytes: u64,
    pub checks: Vec<VerifyCheck>,
    pub elapsed_ms: f64,
}

#[derive(Default)]
pub(super) struct Checks(pub(super) Vec<VerifyCheck>);

impl Checks {
    fn record(&mut self, name: impl Into<String>, compared: u64, mismatches: u64, detail: String) {
        self.0.push(VerifyCheck {
            name: name.into(),
            compared,
            mismatches,
            detail,
        });
    }
}

type MemoryIndex<'a> = TraceIndex<CountingSource<MemorySource<&'a [u8]>>>;

pub fn verify_trace(path: &Path, options: &VerifyOptions) -> Result<VerifyReport, IndexError> {
    let started = Instant::now();
    let build = options.build.clone().unwrap_or_default();
    let decoded = decode_trace(path, build.embed_digest)?;
    let mut bytes = Vec::new();
    write_index(&decoded.write_input(), build.clone(), &mut bytes)?;
    let mut raw_bytes = Vec::new();
    write_index(
        &decoded.write_input(),
        BuildOptions {
            codec: Codec::Raw,
            ..build.clone()
        },
        &mut raw_bytes,
    )?;
    let index = TraceIndex::open(CountingSource::new(MemorySource(bytes.as_slice())))?;
    let raw_index = TraceIndex::open(CountingSource::new(MemorySource(raw_bytes.as_slice())))?;
    let mut checks = Checks(Vec::new());

    let manifest = index.manifest();
    let dashboard_intervals = decoded.dashboard.cpu.batches.intervals;
    let windowed = !manifest.kept_windows.is_empty();
    let reduction = manifest.reduction();
    // Windowed and lossy indexes store a subset of the completed scopes.
    let stored_completed = manifest
        .threads
        .iter()
        .map(|thread| thread.completed_scope_count)
        .sum::<u64>();
    let subset = windowed || reduction.is_some();
    checks.record(
        if subset {
            "stored interval count <= dashboard cpu.batches.intervals"
        } else {
            "total interval count = dashboard cpu.batches.intervals"
        },
        1,
        u64::from(if subset {
            stored_completed > dashboard_intervals
        } else {
            manifest.completed_scope_count != dashboard_intervals
        }),
        format!(
            "index {} completed of {} begun ({stored_completed} stored); dashboard {}",
            manifest.completed_scope_count, manifest.begin_count, dashboard_intervals
        ),
    );

    // Range queries compare with the in-memory timeline after the build's
    // reduction and window selection; the walk and elided checks do not use
    // the reduction.
    let reduced =
        reduction.map(|reduction| decoded.timeline.reduced(reduction, &manifest.kept_windows));
    let memory = reduced.as_ref().unwrap_or(&decoded.timeline);
    let longest = exhaustive_walk(&decoded, &index, &raw_index, &mut checks)?;
    elided_totals(&decoded, &index, &mut checks)?;
    let ranges = if windowed {
        windowed_ranges(&manifest.kept_windows)
    } else {
        special_ranges(&decoded, longest)
    };
    range_queries(memory, &index, &ranges, options, &mut checks)?;
    elision_summary_checks(&decoded, memory, &index, &ranges, options, &mut checks)?;
    overviews(memory, &index, &ranges, &mut checks)?;
    scope_queries(
        path,
        &decoded,
        &index,
        &raw_index,
        &ranges,
        options,
        &mut checks,
    )?;
    let info = decoded.timeline.info();
    gpu_checks(
        &decoded.gpu,
        decoded.write_input().frames,
        info.begin_cycle.zip(info.end_cycle),
        &manifest.kept_windows,
        &index,
        &mut checks,
    )?;
    embedded_sections(path, &decoded, &index, build, &mut checks)?;
    session_checks(&bytes, &index, &ranges, options, &mut checks)?;

    let passed = checks.0.iter().all(|check| check.mismatches == 0);
    Ok(VerifyReport {
        passed,
        index_bytes: bytes.len() as u64,
        checks: checks.0,
        elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
    })
}

/// Order-sensitive digest of an interval stream.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct StreamHash {
    count: u64,
    hash: u64,
}

impl StreamHash {
    fn add(&mut self, timer: CpuTimerRef, begin: u64, end: u64, terminated: bool) {
        let tag = crate::utrace_monotonic_timeline::persist::timer_tag(timer);
        for value in [tag, begin, end, u64::from(terminated)] {
            self.hash = (self.hash ^ value)
                .wrapping_mul(0x0000_0100_0000_01b3)
                .rotate_left(17);
        }
        self.count += 1;
    }
}

/// Compare every interval of every thread between memory and both indexes.
/// Returns the longest completed interval `(begin, end)`.
fn exhaustive_walk(
    decoded: &Decoded,
    index: &MemoryIndex<'_>,
    raw_index: &MemoryIndex<'_>,
    checks: &mut Checks,
) -> Result<(u64, u64), IndexError> {
    let manifest = index.manifest();
    let kept_windows = &manifest.kept_windows;
    let min_cycles = manifest
        .scope_elision
        .map_or(0, |elision| elision.min_cycles.get());
    let quantum = manifest.page_quantum().get();
    let mut memory = FxHashMap::<u16, StreamHash>::default();
    let mut longest = (0_u64, 0_u64);
    for_each_interval_in_memory(
        &decoded.timeline,
        |thread, timer, begin, end, terminated| {
            if terminated && end - begin > longest.1 - longest.0 {
                longest = (begin, end);
            }
            // Lossy builds keep unterminated scopes and those at least the
            // minimum long, with stored cycles floored to the quantum.
            if terminated && end.saturating_sub(begin) < min_cycles {
                return;
            }
            // Windows select scopes on source cycles, before rounding.
            if !kept_windows.is_empty() && !CycleRange::any_overlap(kept_windows, begin, end) {
                return;
            }
            let begin = begin - begin % quantum;
            let end = if terminated { end - end % quantum } else { end };
            memory
                .entry(thread)
                .or_default()
                .add(timer, begin, end, terminated);
        },
    );
    struct Hasher<'a>(&'a mut StreamHash);
    impl ScopeVisitor for Hasher<'_> {
        fn close(&mut self, _: &[WalkFrame], frame: &WalkFrame, end: u64, terminated: bool) {
            self.0.add(frame.timer, frame.begin, end, terminated);
        }
    }
    let end_cycle = decoded.timeline.info().end_cycle.unwrap_or(0);
    let mut mismatches = 0;
    let mut intervals = 0;
    for candidate in [index, raw_index] {
        for thread in candidate.threads() {
            let ordinals = candidate.thread_pages(thread).collect::<Vec<_>>();
            let mut pages = candidate.load_pages(&ordinals)?.pages.into_iter();
            let mut disk = StreamHash::default();
            walk_pages(
                |_: &[WalkFrame]| {
                    Ok::<_, IndexError>(
                        pages
                            .next()
                            .map_or(NextPage::Stop(RunEnd::Flush), NextPage::Page),
                    )
                },
                0,
                end_cycle,
                &mut Hasher(&mut disk),
            )?;
            intervals += disk.count;
            if memory.get(&thread.thread_id).copied().unwrap_or_default() != disk {
                mismatches += 1;
            }
        }
    }
    let memory_threads = memory.values().filter(|hash| hash.count > 0).count();
    if memory_threads != index.threads().iter().filter(|t| t.page_count > 0).count() {
        mismatches += 1;
    }
    checks.record(
        if min_cycles > 0 || quantum > 1 {
            "every kept interval of every thread (exact memory filtered and quantized vs compressed and raw index)"
        } else {
            "every interval of every thread (memory vs compressed and raw index)"
        },
        intervals,
        mismatches,
        format!(
            "{} threads, {} stored pages",
            index.threads().len(),
            index.manifest().page_count
        ),
    );
    Ok(longest)
}

/// Lossy builds with a minimum scope duration: every spec's elided count and
/// time against the exact timeline, and every elided spec still queryable.
fn elided_totals(
    decoded: &Decoded,
    index: &MemoryIndex<'_>,
    checks: &mut Checks,
) -> Result<(), IndexError> {
    let manifest = index.manifest();
    let Some(elision) = manifest.scope_elision else {
        return Ok(());
    };
    let min_cycles = elision.min_cycles.get();
    let kept_windows = &manifest.kept_windows;
    let specs = decoded
        .timeline
        .export()
        .metadata()
        .map(|(id, spec, _)| (id, spec))
        .collect::<FxHashMap<_, _>>();
    let mut expected = FxHashMap::<u32, ElidedScopes>::default();
    for_each_interval_in_memory(&decoded.timeline, |_, timer, begin, end, terminated| {
        let duration = end.saturating_sub(begin);
        if !terminated
            || duration >= min_cycles
            || (!kept_windows.is_empty() && !CycleRange::any_overlap(kept_windows, begin, end))
        {
            return;
        }
        let spec = match timer {
            CpuTimerRef::Spec(id) => id,
            CpuTimerRef::Metadata(id) => specs.get(&id).copied().unwrap_or(u32::MAX),
        };
        expected.entry(spec).or_default().add(1, duration);
    });
    let total = expected.values().map(|elided| elided.count).sum::<u64>();
    let mut mismatches = u64::from(total != elision.elided_scope_count);
    let mut detail = format!(
        "{total} scopes under {min_cycles} cycles elided over {} specs",
        expected.len()
    );
    if manifest.section(SectionKind::ScopeDirectory).is_some() {
        let mut actual = FxHashMap::<u32, ElidedScopes>::default();
        for entry in index.all_scope_entries()? {
            if entry.elided.count > 0 {
                actual.insert(entry.spec_id, entry.elided);
            }
        }
        if actual != expected {
            mismatches += 1;
            let differing = expected
                .iter()
                .find(|(spec, elided)| actual.get(spec) != Some(elided))
                .map(|(spec, _)| *spec)
                .or_else(|| {
                    actual
                        .keys()
                        .find(|spec| !expected.contains_key(spec))
                        .copied()
                });
            detail.push_str(&format!("; first differing spec {differing:?}"));
        }
        // Elided specs stay queryable, stored or not, and keep any name the
        // source gives them; unnamed specs answer by number.
        let catalog = index.catalog()?;
        let named = decoded
            .timeline
            .export()
            .specs()
            .map(|(id, _)| id)
            .collect::<FxHashSet<_>>();
        let mut elided_specs = expected
            .iter()
            .filter(|(spec, _)| **spec != u32::MAX)
            .collect::<Vec<_>>();
        elided_specs.sort_unstable_by_key(|(spec, _)| **spec);
        for (&spec, elided) in elided_specs.into_iter().take(64) {
            let result = index.instances(&InstanceQuery {
                scope: ScopeSelector::SpecId(spec),
                range: None,
                thread_id: None,
                limit: 1,
                max_ancestors: 0,
            })?;
            if (named.contains(&spec) && !catalog.has_spec(spec))
                || result.scope.elided_instance_count != elided.count
                || result.scope.elided_duration_cycles != elided.total_cycles
            {
                mismatches += 1;
            }
        }
    }
    checks.record(
        "elided scope counts and time per spec = exact timeline",
        expected.len() as u64 + 1,
        mismatches,
        detail,
    );
    Ok(())
}

/// Per-timer `(count, inclusive, self)` of a timer statistics result grouped
/// by timer, without unresolved metadata.
fn timer_totals(result: &CpuTimerStatsResult) -> FxHashMap<u32, (u64, u64, u64)> {
    let mut totals = FxHashMap::<u32, (u64, u64, u64)>::default();
    for row in &result.timers {
        if row.spec_id == u32::MAX {
            continue;
        }
        let entry = totals.entry(row.spec_id).or_default();
        entry.0 += row.overlap_count;
        entry.1 += row.clipped_inclusive_cycles;
        entry.2 += row.clipped_self_cycles;
    }
    totals
}

/// Add `|exact - estimate|` and the exact value per column (count, inclusive,
/// self) for every timer in either result, with zero for a missing row.
pub(super) fn add_timer_errors(
    exact: &FxHashMap<u32, (u64, u64, u64)>,
    estimate: &FxHashMap<u32, (u64, u64, u64)>,
    errors: &mut [[u64; 2]; 3],
) {
    let only_estimated = estimate.keys().filter(|spec| !exact.contains_key(spec));
    for spec in exact.keys().chain(only_estimated) {
        let exact_row = exact.get(spec).copied().unwrap_or_default();
        let estimate_row = estimate.get(spec).copied().unwrap_or_default();
        let exact_values = [exact_row.0, exact_row.1, exact_row.2];
        let estimate_values = [estimate_row.0, estimate_row.1, estimate_row.2];
        for column in 0..3 {
            errors[column][0] += exact_values[column].abs_diff(estimate_values[column]);
            errors[column][1] += exact_values[column];
        }
    }
}

/// Kept scopes per `(thread, spec)` of the reduced timeline, and kept scopes
/// whose kept parent has that spec: the bound on timestamp quantization
/// error is one quantum per kept instance for inclusive time, plus one per
/// kept direct child for self time.
#[derive(Default)]
struct KeptCounts {
    instances: FxHashMap<(u16, u32), u64>,
    children: FxHashMap<(u16, u32), u64>,
}

fn kept_counts(reduced: &CpuMonotonicTimelineIndex, end_cycle: u64) -> KeptCounts {
    struct Count<'a> {
        thread_id: u16,
        specs: &'a FxHashMap<u32, u32>,
        out: KeptCounts,
    }
    impl Count<'_> {
        fn spec(&self, timer: CpuTimerRef) -> u32 {
            match timer {
                CpuTimerRef::Spec(id) => id,
                CpuTimerRef::Metadata(id) => self.specs.get(&id).copied().unwrap_or(u32::MAX),
            }
        }
    }
    impl ScopeVisitor for Count<'_> {
        fn close(&mut self, ancestors: &[WalkFrame], frame: &WalkFrame, _: u64, _: bool) {
            let spec = self.spec(frame.timer);
            *self
                .out
                .instances
                .entry((self.thread_id, spec))
                .or_default() += 1;
            if let Some(parent) = ancestors.last() {
                let parent = self.spec(parent.timer);
                *self
                    .out
                    .children
                    .entry((self.thread_id, parent))
                    .or_default() += 1;
            }
        }
    }
    let export = reduced.export();
    let specs = export
        .metadata()
        .map(|(id, spec, _)| (id, spec))
        .collect::<FxHashMap<_, _>>();
    let mut count = Count {
        thread_id: 0,
        specs: &specs,
        out: KeptCounts::default(),
    };
    for thread in export.threads() {
        count.thread_id = thread.thread_id;
        walk_thread(thread.pages, end_cycle, &mut count);
    }
    count.out
}

/// Lossy builds with elision summaries:
/// - every whole thread, and the whole capture as their sum (full-capture
///   builds only): timer statistics with summaries = the exact timeline's,
///   per timer, count exactly and inclusive and self time within the
///   quantization bound (zero without `--time-resolution-us`);
/// - every summary's dropped count summed = the exact timeline's elided
///   scopes on threads that kept at least one page (the rest have no page
///   to carry a summary) and ending after the capture start, compared with
///   the manifest's elided count;
/// - sub-ranges: the error of corrected statistics against exact, measured
///   and reported, not checked (prorating has no useful bound).
fn elision_summary_checks(
    decoded: &Decoded,
    reduced: &CpuMonotonicTimelineIndex,
    index: &MemoryIndex<'_>,
    ranges: &Ranges,
    options: &VerifyOptions,
    checks: &mut Checks,
) -> Result<(), IndexError> {
    let manifest = index.manifest();
    let Some(elision) = manifest.scope_elision else {
        return Ok(());
    };
    if !index.has_elision_summaries() {
        checks.record(
            "elision summaries present on a lossy index",
            1,
            1,
            String::new(),
        );
        return Ok(());
    }
    let quantum = manifest.page_quantum().get();
    let exact = &decoded.timeline;
    let whole = index.full_range();
    let game = game_thread(index);
    let stats = |thread_id: Option<u16>, range: CycleRange| CpuTimerStatsQuery {
        group_by: TimerGrouping::Timer,
        start_cycle: Some(range.start_cycle),
        end_cycle: Some(range.end_cycle),
        thread_id,
        search: None,
        limit: Some(10_000),
    };

    // (a) Whole ranges, per thread so no result reaches the row cap; the
    // whole capture is their sum. Threads that kept no page have no summary
    // for their elided scopes and are left out.
    if manifest.kept_windows.is_empty() {
        let kept = kept_counts(reduced, whole.end_cycle);
        let bound = |counts: &FxHashMap<(u16, u32), u64>, thread_id: u16, spec: u32| {
            counts
                .get(&(thread_id, spec))
                .copied()
                .unwrap_or(0)
                .saturating_mul(quantum - 1)
        };
        let mut compared = 0_u64;
        let mut mismatches = 0_u64;
        let mut first = String::new();
        let mut worst_self = 0_u64;
        let mut pageless = 0_u64;
        let mut capped = Vec::new();
        // Per spec over the whole capture: exact, corrected, and the bounds.
        let mut whole_capture = FxHashMap::<u32, [(u64, u64, u64); 2]>::default();
        let mut whole_bounds = FxHashMap::<u32, (u64, u64)>::default();
        let mut compare = |label: &str,
                           spec: u32,
                           expected: (u64, u64, u64),
                           actual: (u64, u64, u64),
                           (inclusive_bound, self_bound): (u64, u64)| {
            compared += 1;
            let self_error = expected.2.abs_diff(actual.2);
            worst_self = worst_self.max(self_error);
            if expected.0 != actual.0
                || expected.1.abs_diff(actual.1) > inclusive_bound
                || self_error > self_bound
            {
                mismatches += 1;
                if first.is_empty() {
                    first = format!(
                        "; first: {label} spec {spec} exact {expected:?} corrected {actual:?}"
                    );
                }
            }
        };
        for thread in &manifest.threads {
            let query = stats(Some(thread.thread_id), whole);
            if thread.page_count == 0 {
                pageless += exact.aggregate_timers(&query)?.interval_count;
                continue;
            }
            let query = CpuTimerStatsQuery {
                limit: Some(usize::MAX),
                ..query
            };
            let exact_result = exact.aggregate_timers_uncapped(&query)?;
            let corrected_result = index.timer_stats_uncapped(&query)?;
            if exact_result.truncated || corrected_result.truncated {
                capped.push(thread.thread_id);
                continue;
            }
            let expected = timer_totals(&exact_result);
            let actual = timer_totals(&corrected_result);
            let specs = expected
                .keys()
                .chain(actual.keys())
                .copied()
                .collect::<FxHashSet<_>>();
            for spec in specs {
                let expected = expected.get(&spec).copied().unwrap_or_default();
                let actual = actual.get(&spec).copied().unwrap_or_default();
                let inclusive_bound = bound(&kept.instances, thread.thread_id, spec);
                let self_bound = inclusive_bound + bound(&kept.children, thread.thread_id, spec);
                compare(
                    &format!("thread {}", thread.thread_id),
                    spec,
                    expected,
                    actual,
                    (inclusive_bound, self_bound),
                );
                let sums = whole_capture.entry(spec).or_default();
                for (sum, row) in sums.iter_mut().zip([expected, actual]) {
                    sum.0 += row.0;
                    sum.1 += row.1;
                    sum.2 += row.2;
                }
                let bounds = whole_bounds.entry(spec).or_default();
                bounds.0 += inclusive_bound;
                bounds.1 += self_bound;
            }
        }
        for (spec, [expected, actual]) in whole_capture {
            compare("whole capture", spec, expected, actual, whole_bounds[&spec]);
        }
        if !capped.is_empty() {
            mismatches += capped.len() as u64;
            first.push_str(&format!("; threads at the row cap: {capped:?}"));
        }
        checks.record(
            "elision summaries: whole-thread and whole-capture timer stats = exact timeline",
            compared,
            mismatches,
            format!(
                "count exact; inclusive within (quantum - 1) per kept instance, self also per kept child (quantum {quantum}); largest self difference {worst_self} cycles; {pageless} scopes on threads without pages left out{first}"
            ),
        );
    }

    // (b) Summed dropped counts.
    let ordinals = (0..manifest.page_count as usize).collect::<Vec<_>>();
    let mut summarized = 0_u64;
    for chunk in ordinals.chunks(4_096) {
        for page in index.elision_summaries(chunk)? {
            summarized += page
                .summary()
                .dropped
                .iter()
                .map(|(_, totals)| totals.count)
                .sum::<u64>();
        }
    }
    let with_pages = manifest
        .threads
        .iter()
        .filter(|thread| thread.page_count > 0)
        .map(|thread| thread.thread_id)
        .collect::<FxHashSet<_>>();
    let min_cycles = elision.min_cycles.get();
    let windows = &manifest.kept_windows;
    let mut expected = 0_u64;
    let mut pageless = 0_u64;
    // Zero-length scopes at the start of every whole range: no range
    // statistic counts them, so no summary carries them.
    let mut at_start = 0_u64;
    for_each_interval_in_memory(exact, |thread_id, _, begin, end, terminated| {
        if terminated
            && end.saturating_sub(begin) < min_cycles
            && (windows.is_empty() || CycleRange::any_overlap(windows, begin, end))
        {
            if end <= whole.start_cycle {
                at_start += 1;
            } else if with_pages.contains(&thread_id) {
                expected += 1;
            } else {
                pageless += 1;
            }
        }
    });
    checks.record(
        "elision summaries: dropped counts summed = exact elided scopes",
        1,
        u64::from(
            summarized != expected
                || summarized + pageless + at_start != elision.elided_scope_count,
        ),
        format!(
            "{summarized} in summaries; exact {expected} on threads with pages + {pageless} on threads without + {at_start} zero-length at the capture start; manifest elided {}",
            elision.elided_scope_count
        ),
    );

    // (c) Sub-ranges, measured.
    let frame_count = options
        .max_frames
        .unwrap_or(usize::MAX)
        .min(ranges.frames.len());
    let mut sub_ranges = ranges
        .frames
        .iter()
        .take(frame_count)
        .step_by(10)
        .copied()
        .collect::<Vec<_>>();
    sub_ranges.extend(ranges.named.iter().map(|(_, range)| *range));
    sub_ranges.extend(ranges.ten_seconds);
    let mut errors = [[0_u64; 2]; 3];
    let mut stored_errors = [[0_u64; 2]; 3];
    let mut compared = 0_u64;
    let mut worst = (0.0_f64, String::new());
    for range in sub_ranges
        .into_iter()
        .filter(|range| range.start_cycle < range.end_cycle)
    {
        for thread_id in [None, game] {
            let query = stats(thread_id, range);
            let expected = timer_totals(&exact.aggregate_timers(&query)?);
            let actual = timer_totals(&index.timer_stats(&query)?);
            let stored = timer_totals(&index.stored_timer_stats(&query)?);
            compared += 1;
            let mut range_errors = [[0_u64; 2]; 3];
            add_timer_errors(&expected, &actual, &mut range_errors);
            add_timer_errors(&expected, &stored, &mut stored_errors);
            for (sum, range) in errors.iter_mut().zip(range_errors) {
                sum[0] += range[0];
                sum[1] += range[1];
            }
            let range_self = range_errors[2];
            let share = range_self[0] as f64 / range_self[1].max(1) as f64;
            if share > worst.0 {
                worst = (share, format!("{range:?} thread {thread_id:?}"));
            }
        }
    }
    let percent = |[error, total]: [u64; 2]| 100.0 * error as f64 / total.max(1) as f64;
    checks.record(
        "elision summaries: sub-range timer stats vs exact (measured, not checked)",
        compared,
        0,
        format!(
            "sum |error| / exact total, corrected (stored only): count {:.2}% ({:.2}%), inclusive {:.2}% ({:.2}%), self {:.2}% ({:.2}%); worst range self error {:.2}% at {}",
            percent(errors[0]),
            percent(stored_errors[0]),
            percent(errors[1]),
            percent(stored_errors[1]),
            percent(errors[2]),
            percent(stored_errors[2]),
            100.0 * worst.0,
            worst.1
        ),
    );
    Ok(())
}

struct Ranges {
    whole: CycleRange,
    frames: Vec<CycleRange>,
    named: Vec<(&'static str, CycleRange)>,
    ten_seconds: Option<CycleRange>,
    sliding: Vec<CycleRange>,
}

fn windowed_ranges(windows: &[CycleRange]) -> Ranges {
    let first = windows
        .first()
        .copied()
        .unwrap_or_else(|| CycleRange::new(0, 1));
    Ranges {
        whole: first,
        frames: windows.to_vec(),
        named: windows
            .iter()
            .copied()
            .map(|w| ("kept window", w))
            .collect(),
        ten_seconds: windows.first().copied(),
        sliding: Vec::new(),
    }
}

fn special_ranges(decoded: &Decoded, longest: (u64, u64)) -> Ranges {
    let info = decoded.timeline.info();
    let begin = info.begin_cycle.unwrap_or(0);
    let end = info.end_cycle.unwrap_or(0);
    let whole = CycleRange::new(begin, end.saturating_add(1));
    let frequency = info.cycle_frequency.unwrap_or(1_000).max(1_000);
    let frames = decoded
        .dashboard
        .frame_timing
        .as_ref()
        .map(|timing| {
            timing
                .frames
                .iter()
                .filter(|frame| FrameType::from_wire(frame.frame_type) == FrameType::Game)
                .filter(|frame| frame.end_cycle > frame.begin_cycle)
                .map(|frame| CycleRange::new(frame.begin_cycle, frame.end_cycle))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let ten_start = begin.saturating_add(frequency.saturating_mul(5));
    let ten_seconds = (ten_start < end)
        .then(|| CycleRange::new(ten_start, ten_start.saturating_add(frequency * 10).min(end)));
    let mid = longest.0 + (longest.1 - longest.0) / 2;
    let ms = frequency / 1_000;
    let named = vec![
        ("whole trace", whole),
        ("starts mid longest scope", CycleRange::new(mid, mid + ms)),
        ("empty range", CycleRange::new(mid, mid)),
        ("before trace", CycleRange::new(0, begin.saturating_sub(1))),
        ("after trace", CycleRange::new(end + 1, end + 1_000)),
        ("reversed", CycleRange::new(mid + 10, mid)),
    ];
    let mut sliding = Vec::new();
    let span = end.saturating_sub(begin).max(1);
    for fraction in [2_u64, 5, 13, 40] {
        let width = span / fraction;
        for step in 0..3 {
            let start = begin + step * span / 3;
            sliding.push(CycleRange::new(
                start,
                start.saturating_add(width).min(end + 1),
            ));
        }
    }
    Ranges {
        whole,
        frames,
        named,
        ten_seconds,
        sliding,
    }
}

fn game_thread(index: &MemoryIndex<'_>) -> Option<u16> {
    index
        .threads()
        .iter()
        .find(|thread| thread.name == "GameThread")
        .map(|thread| thread.thread_id)
}

fn timeline_query(range: CycleRange, thread_id: Option<u16>, limit: usize) -> CpuTimelineQuery {
    CpuTimelineQuery {
        start_cycle: Some(range.start_cycle),
        end_cycle: Some(range.end_cycle),
        thread_id,
        search: None,
        limit: Some(limit),
    }
}

fn range_queries(
    memory: &CpuMonotonicTimelineIndex,
    index: &MemoryIndex<'_>,
    ranges: &Ranges,
    options: &VerifyOptions,
    checks: &mut Checks,
) -> Result<(), IndexError> {
    let frame_count = options
        .max_frames
        .unwrap_or(usize::MAX)
        .min(ranges.frames.len());
    let mut all = ranges
        .frames
        .iter()
        .take(frame_count)
        .map(|range| ("frame", *range))
        .collect::<Vec<_>>();
    all.extend(ranges.named.iter().copied());
    all.extend(ranges.ten_seconds.map(|range| ("10 seconds", range)));
    let game = game_thread(index);
    let mut interval_mismatches = Vec::new();
    let mut stats_mismatches = Vec::new();
    let mut compared_intervals = 0_u64;
    for (position, (label, range)) in all.iter().enumerate() {
        let threads = if position % 16 == 0 {
            vec![None, game]
        } else {
            vec![None]
        };
        for thread_id in threads {
            let query = timeline_query(*range, thread_id, 10_000);
            let expected = memory.query_half_open(&query, false);
            let actual = index.intervals(&IntervalQuery {
                range: Some(*range),
                thread_id,
                search: None,
                limit: 10_000,
                approximate_count: false,
            });
            match (expected, actual) {
                (Ok(expected), Ok(actual)) => {
                    compared_intervals += expected.interval_count;
                    if expected != actual {
                        interval_mismatches.push(format!("{label} {range:?}"));
                    }
                }
                (Err(_), Err(_)) => {}
                _ => interval_mismatches.push(format!("{label}: one side failed")),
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
                match (
                    memory.aggregate_timers(&query),
                    index.stored_timer_stats(&query),
                ) {
                    (Ok(expected), Ok(actual)) => {
                        if expected != actual {
                            stats_mismatches.push(format!("{label} {range:?}"));
                        }
                    }
                    (Err(_), Err(_)) => {}
                    _ => stats_mismatches.push(format!("{label}: one side failed")),
                }
            }
        }
    }
    // Text search loads rendered names before the query runs.
    let mut search_mismatches = 0;
    for needle in ["frame", "tick", "a"] {
        let range = ranges.ten_seconds.unwrap_or(ranges.whole);
        let mut query = timeline_query(range, None, 500);
        query.search = Some(needle.into());
        let expected = memory.query_half_open(&query, false)?;
        let actual = index.intervals(&IntervalQuery {
            range: Some(range),
            thread_id: None,
            search: Some(needle.into()),
            limit: 500,
            approximate_count: false,
        })?;
        search_mismatches += u64::from(expected != actual);
    }
    checks.record(
        "interval queries (every game frame + special ranges + search)",
        all.len() as u64 + 3,
        interval_mismatches.len() as u64 + search_mismatches,
        format!(
            "{compared_intervals} intervals matched; first mismatches: {:?}",
            interval_mismatches.iter().take(3).collect::<Vec<_>>()
        ),
    );
    checks.record(
        "timer statistics (identity and timer grouping, same ranges)",
        all.len() as u64 * 2,
        stats_mismatches.len() as u64,
        format!(
            "first mismatches: {:?}",
            stats_mismatches.iter().take(3).collect::<Vec<_>>()
        ),
    );

    if let Some(thread_id) = game {
        let mut mismatches = 0;
        let mut compared = 0;
        let mut detail = String::new();
        let mut tree_ranges = ranges
            .frames
            .iter()
            .step_by(25)
            .copied()
            .collect::<Vec<_>>();
        tree_ranges.extend(ranges.ten_seconds);
        for range in tree_ranges {
            let totals = index.call_tree_spec_totals(range, thread_id)?;
            let stats = memory.aggregate_timers(&CpuTimerStatsQuery {
                group_by: TimerGrouping::Timer,
                start_cycle: Some(range.start_cycle),
                end_cycle: Some(range.end_cycle),
                thread_id: Some(thread_id),
                search: None,
                limit: Some(10_000),
            })?;
            compared += 1;
            let expected = stats
                .timers
                .iter()
                .filter(|row| row.metadata_id.is_none())
                .map(|row| {
                    (
                        row.spec_id,
                        (
                            row.overlap_count,
                            row.clipped_inclusive_cycles,
                            row.clipped_self_cycles,
                        ),
                    )
                })
                .collect::<FxHashMap<_, _>>();
            let actual = totals
                .into_iter()
                .filter(|(spec, _)| expected.contains_key(spec) || *spec != u32::MAX)
                .filter(|(spec, _)| *spec != u32::MAX)
                .collect::<FxHashMap<_, _>>();
            if expected != actual {
                mismatches += 1;
                if detail.is_empty() {
                    detail = format!("range {range:?}");
                }
            }
        }
        checks.record(
            "call tree per-timer totals = timer statistics (GameThread)",
            compared,
            mismatches,
            detail,
        );
    }
    Ok(())
}

fn overviews(
    memory: &CpuMonotonicTimelineIndex,
    index: &MemoryIndex<'_>,
    ranges: &Ranges,
    checks: &mut Checks,
) -> Result<(), IndexError> {
    let mut compared = 0;
    let mut mismatches = Vec::new();
    let mut from_levels = 0;
    let mut cases = vec![ranges.whole];
    cases.extend(ranges.ten_seconds);
    cases.extend(ranges.sliding.iter().copied());
    cases.extend(ranges.frames.iter().step_by(50).copied());
    cases.extend(ranges.named.iter().map(|(_, range)| *range));
    for range in cases {
        for (limit, thread_id) in [(2_500, None), (100, None), (500, game_thread(index))] {
            let expected = memory.query_half_open(&timeline_query(range, thread_id, limit), true);
            let actual = index.overview(&IntervalQuery {
                range: Some(range),
                thread_id,
                search: None,
                limit,
                approximate_count: false,
            });
            compared += 1;
            match (expected, actual) {
                (Ok(expected), Ok(actual)) => {
                    if matches!(actual.source, OverviewSource::Level { .. }) {
                        from_levels += 1;
                    }
                    if expected != actual.timeline {
                        mismatches.push(format!("{range:?} limit {limit}"));
                    }
                }
                (Err(_), Err(_)) => {}
                _ => mismatches.push(format!("{range:?}: one side failed")),
            }
        }
    }
    checks.record(
        "overview = in-memory overview (whole, 10 s, sliding, frames)",
        compared,
        mismatches.len() as u64,
        format!(
            "{from_levels} answered from overview levels; first mismatches: {:?}",
            mismatches.iter().take(3).collect::<Vec<_>>()
        ),
    );
    Ok(())
}

/// `(duration, begin, thread, depth, spec, nearest ancestors, terminated)`,
/// ordered like index instance results.
type OracleInstance = (u64, u64, u16, u32, u32, Vec<u32>, bool);

#[derive(Default, Debug, PartialEq, Eq)]
struct OracleButterfly {
    count: u64,
    inclusive: u64,
    self_time: u64,
    callers: FxHashMap<Option<u32>, (u64, u64)>,
    callees: FxHashMap<Option<u32>, (u64, u64)>,
}

#[derive(Clone, Copy)]
struct ClosedScope {
    thread: u16,
    spec: u32,
    begin: u64,
    end: u64,
    terminated: bool,
}

/// One checked scope over every checked range.
struct ScopeOracle {
    targets: FxHashSet<u32>,
    thread: Option<u16>,
    instances: Vec<Vec<OracleInstance>>,
    butterflies: Vec<OracleButterfly>,
}

/// Independent scope instance and caller/callee computation from a second
/// CPU event stream (the digest's path), not from index pages.
struct StreamOracle {
    catalog: FxHashMap<u32, u32>,
    /// The lossy build's filter and quantum, applied as scopes close.
    reduction: Option<Reduction>,
    ranges: Vec<CycleRange>,
    max_ancestors: usize,
    end_cycle: u64,
    stacks: FxHashMap<u16, Vec<(u32, u64, Vec<u64>)>>,
    scopes: Vec<ScopeOracle>,
}

impl StreamOracle {
    fn resolve(&self, timer: CpuTimerRef) -> u32 {
        match timer {
            CpuTimerRef::Spec(id) => id,
            CpuTimerRef::Metadata(id) => self.catalog.get(&id).copied().unwrap_or(u32::MAX),
        }
    }

    fn close(&mut self, scope: ClosedScope, children: &[u64], ancestors: &[u32]) {
        let ClosedScope {
            thread,
            spec,
            begin,
            end,
            terminated,
        } = scope;
        for checked in &mut self.scopes {
            if checked.thread.is_some_and(|wanted| wanted != thread) {
                continue;
            }
            let target = checked.targets.contains(&spec);
            let parent_target = ancestors
                .last()
                .is_some_and(|parent| checked.targets.contains(parent));
            for (index, range) in self.ranges.iter().enumerate() {
                let whole = index == 0;
                if target && (whole || range.overlaps(begin, end)) {
                    let keep = ancestors.len().min(self.max_ancestors);
                    checked.instances[index].push((
                        end - begin,
                        begin,
                        thread,
                        u32::try_from(ancestors.len()).unwrap_or(u32::MAX),
                        spec,
                        ancestors[ancestors.len() - keep..].to_vec(),
                        terminated,
                    ));
                }
                if !(whole || range.overlaps(begin, end)) {
                    continue;
                }
                let clipped = if whole {
                    end - begin
                } else {
                    range.clip(begin, end)
                };
                let butterfly = &mut checked.butterflies[index];
                if target {
                    butterfly.count += 1;
                    butterfly.inclusive += clipped;
                    butterfly.self_time += clipped.saturating_sub(children[index]);
                    let caller = butterfly
                        .callers
                        .entry(ancestors.last().copied())
                        .or_default();
                    caller.0 += 1;
                    caller.1 += clipped;
                }
                if parent_target {
                    let callee = butterfly.callees.entry(Some(spec)).or_default();
                    callee.0 += 1;
                    callee.1 += clipped;
                }
            }
        }
    }

    fn finish(&mut self) {
        let mut stacks = std::mem::take(&mut self.stacks)
            .into_iter()
            .collect::<Vec<_>>();
        stacks.sort_by_key(|(thread, _)| *thread);
        for (thread, mut stack) in stacks {
            while let Some((spec, begin, children)) = stack.pop() {
                let begin = self
                    .reduction
                    .map_or(begin, |reduction| reduction.quantize(begin));
                let ancestors = stack.iter().map(|(spec, ..)| *spec).collect::<Vec<_>>();
                for (index, range) in self.ranges.iter().enumerate() {
                    if let Some(parent) = stack.last_mut() {
                        parent.2[index] += range.clip(begin, self.end_cycle);
                    }
                }
                let scope = ClosedScope {
                    thread,
                    spec,
                    begin,
                    end: self.end_cycle,
                    terminated: false,
                };
                self.close(scope, &children, &ancestors);
            }
        }
    }
}

struct NoCatalog;

impl CpuTimelineCatalogSink for NoCatalog {
    fn register_spec(&mut self, _spec_id: u32, _name: &str) {}
    fn register_metadata(&mut self, _metadata_id: u32, _spec_id: u32, _rendered: Option<&str>) {}
}

impl CpuMonotonicTimelineSink for StreamOracle {
    fn append_begin(&mut self, thread_id: u16, cycle: u64, timer: CpuTimerRef) {
        let spec = self.resolve(timer);
        let ranges = self.ranges.len();
        self.stacks
            .entry(thread_id)
            .or_default()
            .push((spec, cycle, vec![0; ranges]));
    }

    fn append_end(&mut self, thread_id: u16, cycle: u64) {
        let Some(stack) = self.stacks.get_mut(&thread_id) else {
            return;
        };
        let Some((spec, begin, children)) = stack.pop() else {
            return;
        };
        let (begin, cycle) = match self.reduction {
            None => (begin, cycle),
            // Too short to store: neither listed nor counted in the time of
            // the enclosing scope's children.
            Some(reduction)
                if reduction
                    .min_cycles
                    .is_some_and(|min| cycle.saturating_sub(begin) < min.get()) =>
            {
                return;
            }
            Some(reduction) => (reduction.quantize(begin), reduction.quantize(cycle)),
        };
        for (index, range) in self.ranges.iter().enumerate() {
            if let Some(parent) = stack.last_mut() {
                parent.2[index] += range.clip(begin, cycle);
            }
        }
        let ancestors = stack.iter().map(|(spec, ..)| *spec).collect::<Vec<_>>();
        let scope = ClosedScope {
            thread: thread_id,
            spec,
            begin,
            end: cycle,
            terminated: true,
        };
        self.close(scope, &children, &ancestors);
    }
}

fn scope_queries(
    path: &Path,
    decoded: &Decoded,
    index: &MemoryIndex<'_>,
    raw_index: &MemoryIndex<'_>,
    ranges: &Ranges,
    options: &VerifyOptions,
    checks: &mut Checks,
) -> Result<(), IndexError> {
    if index
        .manifest()
        .section(SectionKind::ScopeDirectory)
        .is_none()
    {
        let probe = options
            .scopes
            .first()
            .cloned()
            .map(ScopeSelector::Name)
            .unwrap_or(ScopeSelector::SpecId(0));
        let rejected = matches!(
            index.instances(&InstanceQuery {
                scope: probe,
                range: None,
                thread_id: None,
                limit: 1,
                max_ancestors: 0,
            }),
            Err(IndexError::NotFound(_))
        );
        checks.record(
            "scope queries skipped (--no-scopes)",
            1,
            u64::from(!rejected),
            "scope tables omitted by build option".into(),
        );
        return Ok(());
    }
    if !index.manifest().kept_windows.is_empty() {
        let mut compared = 0_u64;
        let mut mismatches = 0_u64;
        if let Some(entry) = index.all_scope_entries()?.first() {
            let query = InstanceQuery {
                scope: ScopeSelector::SpecId(entry.spec_id),
                range: Some(ranges.whole),
                thread_id: None,
                limit: 20,
                max_ancestors: 16,
            };
            compared += 1;
            if index.instances(&query)? != raw_index.instances(&query)? {
                mismatches += 1;
            }
            let butterfly = ButterflyQuery {
                scope: ScopeSelector::SpecId(entry.spec_id),
                range: Some(ranges.whole),
                thread_id: None,
                limit: 100,
            };
            compared += 1;
            if index.butterfly(&butterfly)? != raw_index.butterfly(&butterfly)? {
                mismatches += 1;
            }
        }
        checks.record(
            "windowed scope queries (compressed vs raw index)",
            compared,
            mismatches,
            format!("{} kept windows", index.manifest().kept_windows.len()),
        );
        return Ok(());
    }
    let info = decoded.timeline.info();
    let catalog = index.catalog()?;
    // Scopes to check: the requested names, plus the least frequent scope
    // too frequent for instance rows, so the page path is exercised.
    let mut scopes = Vec::new();
    for name in &options.scopes {
        let resolved = index.resolve_scope(&ScopeSelector::Name(name.clone()))?;
        scopes.push((
            ScopeSelector::Name(name.clone()),
            resolved.matched.spec_ids,
            None,
        ));
    }
    if let Some(frequent) = index
        .all_scope_entries()?
        .iter()
        .filter(|entry| !entry.has_rows && entry.count > 0 && catalog.has_spec(entry.spec_id))
        .min_by_key(|entry| entry.count)
    {
        scopes.push((
            ScopeSelector::SpecId(frequent.spec_id),
            vec![frequent.spec_id],
            None,
        ));
    }
    if let (Some(first), Some(thread)) = (scopes.first().cloned(), game_thread(index)) {
        scopes.push((first.0, first.1, Some(thread)));
    }
    if scopes.is_empty() {
        return Ok(());
    }
    let mut labelled = vec![("whole trace", ranges.whole)];
    labelled.extend(ranges.ten_seconds.map(|range| ("10 s range", range)));
    if let Some((selector, ..)) = scopes.first() {
        let all = index.instances_bounded(
            &InstanceQuery {
                scope: selector.clone(),
                range: None,
                thread_id: None,
                limit: usize::MAX,
                max_ancestors: 0,
            },
            usize::MAX,
        )?;
        let mut begins = all
            .instances
            .iter()
            .map(|instance| instance.begin_cycle)
            .collect::<Vec<_>>();
        begins.sort_unstable();
        if let Some(&median) = begins.get(begins.len() / 2) {
            let half = info.cycle_frequency.unwrap_or(1).saturating_mul(5);
            labelled.push((
                "10 s around the median instance",
                CycleRange::new(median.saturating_sub(half), median.saturating_add(half)),
            ));
            if let Some(frame) = ranges
                .frames
                .iter()
                .find(|frame| frame.start_cycle <= median && median < frame.end_cycle)
            {
                labelled.push(("game frame of the median instance", *frame));
            }
        }
    }
    let check_ranges = labelled.iter().map(|(_, range)| *range).collect::<Vec<_>>();

    // Second, independent decode of the capture into a CPU event stream.
    let bytes = std::fs::read(path)?;
    let mut session = crate::utrace_session::DashboardSession::new(DashboardOptions::default());
    for chunk in bytes.chunks(crate::utrace_session::MAX_PUSH_CHUNK_BYTES) {
        session.push_chunk(chunk)?;
    }
    drop(bytes);
    let transport = session.finish_transport()?;
    let events = read_event_registry(&transport.header, &transport.decoded.streams)?;
    let mut oracle = StreamOracle {
        catalog: decoded
            .timeline
            .export()
            .metadata()
            .map(|(id, spec, _)| (id, spec))
            .collect(),
        reduction: index.manifest().reduction(),
        ranges: check_ranges.clone(),
        max_ancestors: 64,
        end_cycle: info.end_cycle.unwrap_or(0),
        stacks: FxHashMap::default(),
        scopes: scopes
            .iter()
            .map(|(_, targets, thread)| ScopeOracle {
                targets: targets.iter().copied().collect(),
                thread: *thread,
                instances: vec![Vec::new(); check_ranges.len()],
                butterflies: check_ranges
                    .iter()
                    .map(|_| OracleButterfly::default())
                    .collect(),
            })
            .collect(),
    };
    stream_cpu_scope_events(
        &transport.header,
        &transport.decoded,
        &events,
        &mut NoCatalog,
        &mut oracle,
    )?;
    oracle.finish();
    for ((selector, _, thread), checked) in scopes.iter().zip(&mut oracle.scopes) {
        let label = match thread {
            Some(thread) => format!("{selector:?} on thread {thread}"),
            None => format!("{selector:?}"),
        };
        for (position, (range_label, range)) in labelled.iter().enumerate() {
            let query_range = (position > 0).then_some(*range);
            let mut expected = std::mem::take(&mut checked.instances[position]);
            expected.sort_by(|left, right| {
                right
                    .0
                    .cmp(&left.0)
                    .then_with(|| left.1.cmp(&right.1))
                    .then_with(|| left.2.cmp(&right.2))
                    .then_with(|| left.3.cmp(&right.3))
                    .then_with(|| left.4.cmp(&right.4))
            });
            let name_of = |id: u32| catalog.spec_name(id);
            for limit in [usize::MAX, 20] {
                let actual = index.instances_bounded(
                    &InstanceQuery {
                        scope: selector.clone(),
                        range: query_range,
                        thread_id: *thread,
                        limit,
                        max_ancestors: 64,
                    },
                    limit,
                )?;
                let actual_rows = actual
                    .instances
                    .iter()
                    .map(|instance| {
                        (
                            instance.duration_cycles,
                            instance.begin_cycle,
                            instance.thread_id,
                            instance.depth,
                            instance.spec_id,
                            instance.ancestors.clone(),
                            instance.terminated,
                        )
                    })
                    .collect::<Vec<_>>();
                let expected_rows = expected
                    .iter()
                    .take(limit)
                    .map(|row| {
                        (
                            row.0,
                            row.1,
                            row.2,
                            row.3,
                            row.4,
                            row.5.iter().map(|id| name_of(*id)).collect::<Vec<_>>(),
                            row.6,
                        )
                    })
                    .collect::<Vec<_>>();
                let total = expected.iter().map(|row| row.0).sum::<u64>();
                let mismatch = expected_rows != actual_rows
                    || actual.instance_count != expected.len() as u64
                    || actual.total_duration_cycles != total;
                checks.record(
                    format!(
                        "instances of {label} vs independent stream ({range_label}, {})",
                        if limit == 20 { "top 20" } else { "all" }
                    ),
                    expected.len() as u64,
                    u64::from(mismatch),
                    format!(
                        "{} instances, longest {} cycles",
                        expected.len(),
                        expected.first().map_or(0, |row| row.0)
                    ),
                );
            }
            let butterfly = index.butterfly(&ButterflyQuery {
                scope: selector.clone(),
                range: query_range,
                thread_id: *thread,
                limit: 1_000,
            })?;
            let expected = &checked.butterflies[position];
            let to_map = |rows: &[super::model::EdgeRow]| {
                rows.iter()
                    .map(|row| (row.spec_id, (row.count, row.inclusive_cycles)))
                    .collect::<FxHashMap<_, _>>()
            };
            let actual = OracleButterfly {
                count: butterfly.instance_count,
                inclusive: butterfly.inclusive_cycles,
                self_time: butterfly.self_cycles,
                callers: to_map(&butterfly.callers),
                callees: to_map(&butterfly.callees),
            };
            checks.record(
                format!("callers/callees of {label} vs independent stream ({range_label})"),
                expected.callers.len() as u64 + expected.callees.len() as u64,
                u64::from(
                    *expected != actual
                        || butterfly.callers_truncated
                        || butterfly.callees_truncated,
                ),
                format!(
                    "{} instances, {} callers, {} callees",
                    expected.count,
                    expected.callers.len(),
                    expected.callees.len()
                ),
            );
        }
    }
    Ok(())
}

/// GPU parity against the in-memory GPU index, restricted to the intervals
/// and frames the build's window selection keeps.
pub(super) fn gpu_checks(
    memory: &GpuTimelineMemoryIndex,
    frames: &[ProgressiveFrameTiming],
    cpu_bounds: Option<(u64, u64)>,
    kept_windows: &[CycleRange],
    index: &MemoryIndex<'_>,
    checks: &mut Checks,
) -> Result<(), IndexError> {
    let (_, captured) = memory.captured();
    let retention = GpuRetention::new(captured, kept_windows, cpu_bounds, frames);
    let mut compared = 0;
    let mut mismatches = 0;
    let mut first = String::new();
    let index_frames = index.gpu_frame_numbers()?;
    let mut expected_frames = 0_usize;
    for frame in memory.frame_numbers().collect::<Vec<_>>() {
        let actual = index.gpu_frame(frame, 10_000)?;
        compared += 1;
        let expected = if retention.keeps_frame(frame) {
            expected_frames += 1;
            let expected = memory.query(frame, Some(10_000));
            if expected.truncated && expected.interval_count <= 10_000 {
                // The in-memory index hit its global cap; nothing to compare.
                continue;
            }
            expected
        } else {
            GpuTimelineDashboard {
                frame_number: frame,
                ..GpuTimelineDashboard::default()
            }
        };
        if expected != actual {
            mismatches += 1;
            if first.is_empty() {
                first = format!("frame {frame}");
            }
        }
    }
    if index_frames.len() != expected_frames {
        mismatches += 1;
        first.push_str(" frame sets differ");
    }
    checks.record(
        "GPU frame intervals = in-memory GPU timeline index",
        compared,
        mismatches,
        first,
    );
    // Range queries against a direct scan of every kept interval.
    let kept = captured
        .iter()
        .filter(|interval| retention.keeps(interval))
        .collect::<Vec<_>>();
    let (low, high) = kept.iter().fold((u64::MAX, 0), |(low, high), interval| {
        (
            low.min(interval.start_timestamp),
            high.max(interval.end_timestamp),
        )
    });
    let mut range_mismatches = 0;
    let mut range_compared = 0;
    if !kept.is_empty() {
        let span = high.saturating_sub(low).max(1);
        for (from, width) in [(0, span + 1), (span / 3, span / 10), (span / 2, span / 200)] {
            let range = CycleRange::new(low + from, low + from + width);
            for queue in [None, kept.first().map(|interval| interval.queue_id)] {
                let expected = kept
                    .iter()
                    .filter(|interval| queue.is_none_or(|queue| queue == interval.queue_id))
                    .filter(|interval| {
                        interval.start_timestamp < range.end_cycle
                            && interval.end_timestamp.max(interval.start_timestamp)
                                > range.start_cycle
                    })
                    .count() as u64;
                let actual = index.gpu_intervals(&GpuQuery {
                    range: Some(range),
                    queue_id: queue,
                    limit: 100,
                })?;
                range_compared += 1;
                let sorted = actual
                    .intervals
                    .windows(2)
                    .all(|pair| pair[0].start_timestamp <= pair[1].start_timestamp);
                range_mismatches += u64::from(actual.interval_count != expected || !sorted);
            }
        }
    }
    let total = index
        .gpu_intervals(&GpuQuery {
            range: None,
            queue_id: None,
            limit: 1,
        })?
        .interval_count;
    range_compared += 1;
    range_mismatches += u64::from(total != kept.len() as u64);
    checks.record(
        "GPU range counts = direct scan of every kept GPU interval",
        range_compared,
        range_mismatches,
        format!("{} of {} GPU intervals kept", kept.len(), captured.len()),
    );
    Ok(())
}

fn embedded_sections(
    path: &Path,
    decoded: &Decoded,
    index: &MemoryIndex<'_>,
    build: BuildOptions,
    checks: &mut Checks,
) -> Result<(), IndexError> {
    let embedded = index.json_section(SectionKind::Digest)?;
    let expected = if build.embed_digest {
        let bytes = std::fs::read(path)?;
        crate::utrace_digest::digest(&bytes, &crate::utrace_digest::DigestOptions::default())
            .ok()
            .map(|digest| serde_json::to_string(&digest).unwrap_or_default())
    } else {
        None
    };
    checks.record(
        "embedded digest = `utrace digest` output",
        1,
        u64::from(embedded != expected),
        if expected.is_none() {
            "the trace has no digest".into()
        } else {
            String::new()
        },
    );
    // Compared as text: serde_json does not round-trip every float exactly.
    let dashboard = index.json_section(SectionKind::Dashboard)?;
    let inventory = index.json_section(SectionKind::Inventory)?;
    let intervals = dashboard
        .as_deref()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        .and_then(|value| value["cpu"]["batches"]["intervals"].as_u64());
    let inventory_matches =
        inventory.is_some() && inventory == serde_json::to_string(&decoded.inventory).ok();
    let dashboard_matches = if build.embed_dashboard {
        let expected = dashboard_bytes(&decoded.dashboard, build.slim_dashboard)?;
        intervals == Some(decoded.dashboard.cpu.batches.intervals)
            && dashboard
                .as_deref()
                .is_some_and(|json| json.as_bytes() == expected)
    } else {
        dashboard.is_none()
    };
    checks.record(
        "embedded dashboard and inventory parse and match the build",
        2,
        u64::from(!dashboard_matches) + u64::from(!inventory_matches),
        format!(
            "dashboard {}, inventory {}",
            if dashboard_matches { "ok" } else { "differs" },
            if inventory_matches { "ok" } else { "differs" }
        ),
    );
    let frames = index.frames()?;
    let timing = decoded
        .dashboard
        .frame_timing
        .as_ref()
        .map_or(&[][..], |timing| timing.frames.as_slice());
    let mut by_key = timing
        .iter()
        .map(|frame| {
            (
                (frame.frame_type, frame.frame_number, frame.begin_cycle),
                (
                    frame.gpu_submitted_work_count,
                    frame.gpu_submitted_work_cycles,
                ),
            )
        })
        .collect::<FxHashMap<_, _>>();
    let mut frame_mismatches = u64::from(frames.len() != timing.len());
    for frame in frames {
        let key = (
            frame.frame_type.wire(),
            frame.frame_number,
            frame.begin_cycle,
        );
        if by_key.remove(&key)
            != Some((
                frame.gpu_submitted_work_count,
                frame.gpu_submitted_work_cycles,
            ))
        {
            frame_mismatches += 1;
        }
    }
    checks.record(
        "frame table with GPU submit counters = session frame timing",
        timing.len() as u64,
        frame_mismatches,
        String::new(),
    );
    let kept_windows = &index.manifest().kept_windows;
    let logs = index.logs(None, 10_000)?;
    let mut expected = decoded
        .annotations
        .log_messages
        .iter()
        .filter(|(cycle, _, _)| {
            kept_windows.is_empty()
                || kept_windows
                    .iter()
                    .any(|window| *cycle >= window.start_cycle && *cycle < window.end_cycle)
        })
        .map(|(cycle, _, message)| (*cycle, message.clone()))
        .collect::<Vec<_>>();
    expected.sort_by_key(|(cycle, _)| *cycle);
    let actual = logs
        .messages
        .iter()
        .map(|row| (row.cycle, row.message.clone()))
        .collect::<Vec<_>>();
    let log_mismatch = logs.message_count != expected.len() as u64
        || actual.as_slice() != &expected[..actual.len().min(expected.len())];
    let rendered = actual
        .iter()
        .zip(&logs.messages)
        .filter(|((_, message), row)| *message != row.format)
        .count();
    checks.record(
        "log messages = annotation pass, with rendered text",
        logs.message_count,
        u64::from(log_mismatch),
        format!(
            "{rendered} of the first {} differ from their format string",
            actual.len()
        ),
    );
    Ok(())
}

/// Drive requests through the plan/supply session, supplying exactly the
/// ranges it asks for, and compare with the direct reader.
fn session_checks(
    bytes: &[u8],
    index: &MemoryIndex<'_>,
    ranges: &Ranges,
    options: &VerifyOptions,
    checks: &mut Checks,
) -> Result<(), IndexError> {
    let mut requests = vec![
        IndexRequest::Manifest,
        IndexRequest::Frames,
        IndexRequest::Overview(IntervalQuery {
            range: None,
            thread_id: None,
            search: None,
            limit: 2_500,
            approximate_count: false,
        }),
        IndexRequest::Bookmarks {
            range: None,
            limit: 50,
        },
        IndexRequest::Logs {
            range: None,
            limit: 50,
        },
        IndexRequest::GpuIntervals(GpuQuery {
            range: None,
            queue_id: None,
            limit: 50,
        }),
        IndexRequest::Json(SectionKind::Digest),
    ];
    if let Some(frame) = ranges.frames.get(ranges.frames.len() / 2) {
        requests.push(IndexRequest::Intervals(IntervalQuery {
            range: Some(*frame),
            thread_id: None,
            search: None,
            limit: 50,
            approximate_count: false,
        }));
        if let Some(thread_id) = game_thread(index) {
            requests.push(IndexRequest::CallTree(CallTreeQuery {
                range: *frame,
                thread_id,
                max_depth: 6,
                max_children: 6,
                max_nodes: 80,
            }));
        }
    }
    if let Some(range) = ranges.ten_seconds {
        requests.push(IndexRequest::TimerStats(CpuTimerStatsQuery {
            start_cycle: Some(range.start_cycle),
            end_cycle: Some(range.end_cycle),
            limit: Some(50),
            ..CpuTimerStatsQuery::default()
        }));
    }
    if index
        .manifest()
        .section(SectionKind::ScopeDirectory)
        .is_some()
    {
        for name in &options.scopes {
            requests.push(IndexRequest::Instances(InstanceQuery {
                scope: ScopeSelector::Name(name.clone()),
                range: ranges.ten_seconds,
                thread_id: None,
                limit: 20,
                max_ancestors: 16,
            }));
            requests.push(IndexRequest::Butterfly(ButterflyQuery {
                scope: ScopeSelector::Name(name.clone()),
                range: None,
                thread_id: None,
                limit: 20,
            }));
        }
    }
    let mut session = IndexSession::new(bytes.len() as u64);
    let mut mismatches = 0;
    let mut rounds = 0;
    for request in &requests {
        let expected = index.execute(request)?;
        let actual = loop {
            match session.run(request)? {
                Step::Done(response) => break response,
                Step::Need(needed) => {
                    rounds += 1;
                    for range in needed {
                        let start = range.offset as usize;
                        session.supply(
                            range.offset,
                            bytes[start..start + range.len as usize].to_vec(),
                        );
                    }
                }
            }
        };
        let same = serde_json::to_string(&expected).ok() == serde_json::to_string(&actual).ok();
        mismatches += u64::from(!same);
    }
    let memory_source = MemorySource(bytes);
    checks.record(
        "plan/supply session answers = direct reader",
        requests.len() as u64,
        mismatches,
        format!(
            "{} rounds for {} requests over a {}-byte index",
            rounds,
            requests.len(),
            memory_source.len()
        ),
    );
    Ok(())
}
