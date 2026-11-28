//! Equivalence checks between an index and the in-memory paths it replaces.
//!
//! `verify_trace` decodes a capture once, writes its index to memory, and
//! compares the index's answers with:
//! - the in-memory monotonic timeline (every interval of every thread, range
//!   queries and timer statistics for every game frame and special ranges);
//! - `cpu.batches.intervals` from the dashboard pass;
//! - an independent recomputation of scope instances and callers/callees
//!   from a second, separate CPU event stream over the trace.

use std::path::Path;
use std::time::Instant;

use rustc_hash::FxHashMap;
use serde::Serialize;

use super::IndexError;
use super::build::{BuildOptions, Decoded, decode_trace, write_index};
use super::model::{ButterflyQuery, CycleRange, FrameType, InstanceQuery, ScopeSelector};
use super::reader::TraceIndex;
use super::source::{CountingSource, MemorySource};
use crate::utrace::{
    CpuTimelineQuery, DashboardOptions, read_event_registry, stream_cpu_scope_events,
};
use crate::utrace_monotonic_timeline::persist::{
    NextPage, RunEnd, ScopeVisitor, WalkFrame, for_each_interval_in_memory, walk_pages,
};
use crate::utrace_monotonic_timeline::{
    CpuMonotonicTimelineSink, CpuTimelineCatalogSink, CpuTimerRef,
};
use crate::utrace_timer_stats::{CpuTimerStatsQuery, TimerGrouping};

#[derive(Clone, Debug, Default)]
pub struct VerifyOptions {
    /// Exact scope names checked against the independent recomputation.
    pub scopes: Vec<String>,
    /// Compare range queries for at most this many game frames (all if None).
    pub max_frames: Option<usize>,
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

struct Checks(Vec<VerifyCheck>);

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

pub fn verify_trace(path: &Path, options: &VerifyOptions) -> Result<VerifyReport, IndexError> {
    let started = Instant::now();
    let decoded = decode_trace(path)?;
    let mut bytes = Vec::new();
    write_index(
        &decoded.write_input(),
        BuildOptions { compress: true },
        &mut bytes,
    )?;
    let mut raw_bytes = Vec::new();
    write_index(
        &decoded.write_input(),
        BuildOptions { compress: false },
        &mut raw_bytes,
    )?;
    let index = TraceIndex::open(CountingSource::new(MemorySource(bytes.as_slice())))?;
    let raw_index = TraceIndex::open(MemorySource(raw_bytes.as_slice()))?;
    let mut checks = Checks(Vec::new());

    let manifest = index.manifest();
    let dashboard_intervals = decoded.dashboard.cpu.batches.intervals;
    checks.record(
        "total interval count = dashboard cpu.batches.intervals",
        1,
        u64::from(manifest.completed_scope_count != dashboard_intervals),
        format!(
            "index {} completed of {} begun; dashboard {}",
            manifest.completed_scope_count, manifest.begin_count, dashboard_intervals
        ),
    );

    let longest = exhaustive_walk(&decoded, &index, &raw_index, &mut checks)?;
    let ranges = special_ranges(&decoded, longest);
    range_queries(&decoded, &index, &ranges, options, &mut checks)?;
    scope_queries(path, &decoded, &index, &ranges, options, &mut checks)?;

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
        let tag = match timer {
            CpuTimerRef::Spec(id) => u64::from(id) << 1,
            CpuTimerRef::Metadata(id) => (u64::from(id) << 1) | 1,
        };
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
    index: &TraceIndex<CountingSource<MemorySource<&[u8]>>>,
    raw_index: &TraceIndex<MemorySource<&[u8]>>,
    checks: &mut Checks,
) -> Result<(u64, u64), IndexError> {
    let mut memory = FxHashMap::<u16, StreamHash>::default();
    let mut longest = (0_u64, 0_u64);
    for_each_interval_in_memory(
        &decoded.timeline,
        |thread, timer, begin, end, terminated| {
            memory
                .entry(thread)
                .or_default()
                .add(timer, begin, end, terminated);
            if terminated && end - begin > longest.1 - longest.0 {
                longest = (begin, end);
            }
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
    for (label, threads) in [("lz4", index.threads()), ("raw", raw_index.threads())] {
        for thread in threads {
            let ordinals = (thread.first_page as usize
                ..(thread.first_page + thread.page_count) as usize)
                .collect::<Vec<_>>();
            let pages = if label == "lz4" {
                index.load_pages(&ordinals)?
            } else {
                raw_index.load_pages(&ordinals)?
            };
            let mut pages = pages.into_iter();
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
        "every interval of every thread (memory vs LZ4 and raw index)",
        intervals,
        mismatches,
        format!("{} threads", index.threads().len()),
    );
    Ok(longest)
}

struct Ranges {
    frames: Vec<CycleRange>,
    named: Vec<(&'static str, Option<u64>, Option<u64>)>,
    ten_seconds: Option<CycleRange>,
}

fn special_ranges(decoded: &Decoded, longest: (u64, u64)) -> Ranges {
    let info = decoded.timeline.info();
    let begin = info.begin_cycle.unwrap_or(0);
    let end = info.end_cycle.unwrap_or(0);
    let frequency = info.cycle_frequency.unwrap_or(1);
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
    let ms = (frequency / 1_000).max(1);
    let mut named = vec![
        ("whole trace", None, None),
        ("starts mid longest scope", Some(mid), Some(mid + ms)),
        ("empty range", Some(mid), Some(mid)),
        ("before trace", Some(0), Some(begin.saturating_sub(1))),
        ("after trace", Some(end + 1), Some(end + 1_000)),
        ("reversed", Some(mid + 10), Some(mid)),
    ];
    if let Some(range) = ten_seconds {
        named.push(("10 seconds", Some(range.start_cycle), Some(range.end_cycle)));
    }
    Ranges {
        frames,
        named,
        ten_seconds,
    }
}

fn range_queries(
    decoded: &Decoded,
    index: &TraceIndex<CountingSource<MemorySource<&[u8]>>>,
    ranges: &Ranges,
    options: &VerifyOptions,
    checks: &mut Checks,
) -> Result<(), IndexError> {
    let memory = &decoded.timeline;
    let frame_count = options
        .max_frames
        .unwrap_or(usize::MAX)
        .min(ranges.frames.len());
    let mut all = ranges
        .frames
        .iter()
        .take(frame_count)
        .map(|range| ("frame", Some(range.start_cycle), Some(range.end_cycle)))
        .collect::<Vec<_>>();
    all.extend(ranges.named.iter().copied());
    let game_thread = index
        .threads()
        .iter()
        .find(|thread| thread.name == "GameThread")
        .map(|thread| thread.thread_id);
    let mut interval_mismatches = Vec::new();
    let mut stats_mismatches = Vec::new();
    let mut compared_intervals = 0_u64;
    for (position, (label, start, end)) in all.iter().enumerate() {
        let threads = if position % 16 == 0 {
            vec![None, game_thread]
        } else {
            vec![None]
        };
        for thread_id in threads {
            for overview in [false, true] {
                if overview && position % 8 != 0 {
                    continue;
                }
                let query = CpuTimelineQuery {
                    start_cycle: *start,
                    end_cycle: *end,
                    thread_id,
                    search: None,
                    limit: Some(10_000),
                };
                let expected = if overview {
                    memory.query_overview(&query)
                } else {
                    memory.query(&query)
                };
                let actual = index.intervals(&query, overview);
                match (expected, actual) {
                    (Ok(expected), Ok(actual)) => {
                        compared_intervals += expected.interval_count;
                        if expected != actual {
                            interval_mismatches.push(format!("{label} {start:?}..{end:?}"));
                        }
                    }
                    (Err(_), Err(_)) => {}
                    _ => interval_mismatches.push(format!("{label}: one side failed")),
                }
            }
            for group_by in [TimerGrouping::Identity, TimerGrouping::Timer] {
                let query = CpuTimerStatsQuery {
                    group_by,
                    start_cycle: *start,
                    end_cycle: *end,
                    thread_id,
                    search: None,
                    limit: Some(10_000),
                };
                match (memory.aggregate_timers(&query), index.timer_stats(&query)) {
                    (Ok(expected), Ok(actual)) => {
                        if expected != actual {
                            stats_mismatches.push(format!("{label} {start:?}..{end:?}"));
                        }
                    }
                    (Err(_), Err(_)) => {}
                    _ => stats_mismatches.push(format!("{label}: one side failed")),
                }
            }
        }
    }
    checks.record(
        "range interval queries (every game frame + special ranges)",
        all.len() as u64,
        interval_mismatches.len() as u64,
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

    // Call tree per-spec totals must equal timer statistics on one thread.
    if let Some(thread_id) = game_thread {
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
                .filter(|(spec, _)| *spec != u32::MAX)
                .collect::<FxHashMap<_, _>>();
            if expected != actual {
                mismatches += 1;
                if detail.is_empty() {
                    let mut keys = expected
                        .keys()
                        .chain(actual.keys())
                        .copied()
                        .collect::<Vec<_>>();
                    keys.sort_unstable();
                    keys.dedup();
                    detail = keys
                        .into_iter()
                        .filter(|key| expected.get(key) != actual.get(key))
                        .take(3)
                        .map(|key| {
                            format!(
                                "spec {key}: stats {:?} tree {:?}",
                                expected.get(&key),
                                actual.get(&key)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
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

/// `(duration, begin, thread, depth, spec, nearest ancestors, terminated)`,
/// ordered like index instance results.
type OracleInstance = (u64, u64, u16, u32, u32, Vec<u32>, bool);

#[derive(Clone, Copy)]
struct ClosedScope {
    thread: u16,
    spec: u32,
    begin: u64,
    end: u64,
    terminated: bool,
}

/// Independent scope instance and caller/callee computation from a second
/// CPU event stream (the digest's path), not from index pages.
#[derive(Default)]
struct StreamOracle {
    catalog: FxHashMap<u32, u32>,
    targets: Vec<u32>,
    ranges: Vec<CycleRange>,
    max_ancestors: usize,
    stacks: FxHashMap<u16, Vec<(u32, u64, Vec<u64>)>>,
    instances: Vec<Vec<OracleInstance>>,
    butterflies: Vec<OracleButterfly>,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct OracleButterfly {
    count: u64,
    inclusive: u64,
    self_time: u64,
    callers: FxHashMap<Option<u32>, (u64, u64)>,
    callees: FxHashMap<Option<u32>, (u64, u64)>,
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
        let target = self.targets.contains(&spec);
        let parent_target = ancestors
            .last()
            .is_some_and(|parent| self.targets.contains(parent));
        for (index, range) in self.ranges.clone().into_iter().enumerate() {
            if target {
                let overlap = range.overlaps(begin, end)
                    || (begin == end && begin >= range.start_cycle && begin < range.end_cycle);
                if overlap {
                    let keep = ancestors.len().min(self.max_ancestors);
                    self.instances[index].push((
                        end - begin,
                        begin,
                        thread,
                        u32::try_from(ancestors.len()).unwrap_or(u32::MAX),
                        spec,
                        ancestors[ancestors.len() - keep..].to_vec(),
                        terminated,
                    ));
                }
            }
            if !range.overlaps(begin, end) {
                continue;
            }
            let clipped = range.clip(begin, end);
            let butterfly = &mut self.butterflies[index];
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

impl CpuTimelineCatalogSink for StreamOracle {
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
    index: &TraceIndex<CountingSource<MemorySource<&[u8]>>>,
    ranges: &Ranges,
    options: &VerifyOptions,
    checks: &mut Checks,
) -> Result<(), IndexError> {
    if options.scopes.is_empty() {
        return Ok(());
    }
    let info = decoded.timeline.info();
    let whole = CycleRange::new(
        info.begin_cycle.unwrap_or(0),
        info.end_cycle.unwrap_or(0).saturating_add(1),
    );
    let mut labelled = vec![("whole trace", whole)];
    labelled.extend(ranges.ten_seconds.map(|range| ("10 s range", range)));
    labelled.extend(
        ranges
            .frames
            .get(ranges.frames.len() / 2)
            .map(|range| ("one game frame", *range)),
    );
    // Ranges where the first scope actually occurs: 10 s around its median
    // instance, and the game frame containing that instance.
    if let Some(first) = options.scopes.first() {
        let all = index.instances_bounded(
            &InstanceQuery {
                scope: ScopeSelector::Name(first.clone()),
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
    let catalog = index.catalog()?;
    let mut spec_ids = Vec::new();
    for name in &options.scopes {
        let resolved = index.resolve_scope(&ScopeSelector::Name(name.clone()))?;
        spec_ids.push(resolved.matched.spec_ids);
    }
    // Second, independent decode of the capture into a CPU event stream.
    let bytes = std::fs::read(path)?;
    let mut session = crate::utrace_session::DashboardSession::new(DashboardOptions::default());
    for chunk in bytes.chunks(crate::utrace_session::MAX_PUSH_CHUNK_BYTES) {
        session.push_chunk(chunk)?;
    }
    drop(bytes);
    let transport = session.finish_transport()?;
    let events = read_event_registry(&transport.header, &transport.decoded.streams)?;
    let metadata = decoded
        .timeline
        .export()
        .metadata()
        .map(|(id, spec, _)| (id, spec))
        .collect::<FxHashMap<_, _>>();
    let end_cycle = info.end_cycle.unwrap_or(0);
    for (name, targets) in options.scopes.iter().zip(spec_ids) {
        let mut oracle = StreamOracle {
            catalog: metadata.clone(),
            targets: targets.clone(),
            ranges: check_ranges.clone(),
            max_ancestors: 64,
            instances: vec![Vec::new(); check_ranges.len()],
            butterflies: check_ranges
                .iter()
                .map(|_| OracleButterfly::default())
                .collect(),
            ..StreamOracle::default()
        };
        let mut catalog_sink = StreamOracle::default();
        stream_cpu_scope_events(
            &transport.header,
            &transport.decoded,
            &events,
            &mut catalog_sink,
            &mut oracle,
        )?;
        // Scopes still open at the end of the stream close at the trace end.
        let mut stacks = std::mem::take(&mut oracle.stacks)
            .into_iter()
            .collect::<Vec<_>>();
        stacks.sort_by_key(|(thread, _)| *thread);
        for (thread, mut stack) in stacks {
            while let Some((spec, begin, children)) = stack.pop() {
                let ancestors = stack.iter().map(|(spec, ..)| *spec).collect::<Vec<_>>();
                for (index, range) in check_ranges.iter().enumerate() {
                    if let Some(parent) = stack.last_mut() {
                        parent.2[index] += range.clip(begin, end_cycle.min(range.end_cycle));
                    }
                }
                let scope = ClosedScope {
                    thread,
                    spec,
                    begin,
                    end: end_cycle,
                    terminated: false,
                };
                oracle.close(scope, &children, &ancestors);
            }
        }
        for (position, range) in check_ranges.iter().enumerate() {
            let query_range = (position > 0).then_some(*range);
            let mut expected = std::mem::take(&mut oracle.instances[position]);
            expected.sort_by(|left, right| {
                right
                    .0
                    .cmp(&left.0)
                    .then_with(|| left.1.cmp(&right.1))
                    .then_with(|| left.2.cmp(&right.2))
                    .then_with(|| left.3.cmp(&right.3))
                    .then_with(|| left.4.cmp(&right.4))
            });
            let actual = index.instances_bounded(
                &InstanceQuery {
                    scope: ScopeSelector::Name(name.clone()),
                    range: query_range,
                    thread_id: None,
                    limit: usize::MAX,
                    max_ancestors: 64,
                },
                usize::MAX,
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
                        instance
                            .ancestors
                            .iter()
                            .map(|name| {
                                catalog
                                    .spec_names()
                                    .find(|(_, candidate)| candidate == name)
                                    .map_or(u32::MAX, |(id, _)| id)
                            })
                            .collect::<Vec<_>>(),
                        instance.terminated,
                    )
                })
                .collect::<Vec<_>>();
            let expected_named = expected
                .iter()
                .map(|row| {
                    let mut row = row.clone();
                    // Compare ancestors by name, as the result reports them.
                    row.5 = row
                        .5
                        .iter()
                        .map(|id| {
                            let name = catalog.spec_name(*id);
                            catalog
                                .spec_names()
                                .find(|(_, candidate)| *candidate == name)
                                .map_or(u32::MAX, |(id, _)| id)
                        })
                        .collect();
                    row
                })
                .collect::<Vec<_>>();
            checks.record(
                format!(
                    "instances of {name:?} vs independent stream ({})",
                    labelled[position].0
                ),
                expected.len() as u64,
                u64::from(expected_named != actual_rows),
                format!(
                    "{} instances, longest {} cycles",
                    expected.len(),
                    expected.first().map_or(0, |row| row.0)
                ),
            );
            let butterfly = index.butterfly(&ButterflyQuery {
                scope: ScopeSelector::Name(name.clone()),
                range: query_range,
                thread_id: None,
                limit: 1_000,
            })?;
            let expected = &oracle.butterflies[position];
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
                format!(
                    "callers/callees of {name:?} vs independent stream ({})",
                    labelled[position].0
                ),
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
