//! Exact CPU timeline storage modeled after TraceServices `TMonotonicTimeline`.
//!
//! Each thread owns append-only, page-addressable columns. Cycles and begin
//! bits are parallel columns; timer identities are stored only for begins.

use std::borrow::{Borrow, Cow};
use std::collections::BinaryHeap;
use std::mem::size_of;

use rustc_hash::FxHashMap;
use serde::Serialize;

use crate::utrace::{CpuTimelineInterval, CpuTimelineQuery, CpuTimelineQueryResult};
use crate::utrace_timeline::{CpuTimelineIndexInfo, SourceIdentity, TimelineIndexError};
use crate::utrace_timer_stats::{
    CpuTimerStatsQuery, CpuTimerStatsResult, CpuTimerStatsRow, MAX_AGGREGATED_TIMER_IDENTITIES,
    MAX_TIMER_STATS_ROWS, TimerCorrections, TimerStatsAccumulator, round_estimate, rounded_share,
};

pub(crate) mod persist;

const PAGE_ENTRIES: usize = 8_192;
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum CpuTimerRef {
    Spec(u32),
    Metadata(u32),
}

pub(crate) trait CpuTimelineCatalogSink {
    fn register_spec(&mut self, spec_id: u32, name: &str);
    fn register_metadata(&mut self, metadata_id: u32, spec_id: u32, rendered_name: Option<&str>);
}

pub(crate) trait CpuMonotonicTimelineSink {
    fn append_begin(&mut self, thread_id: u16, cycle: u64, timer: CpuTimerRef);
    fn append_end(&mut self, thread_id: u16, cycle: u64);
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct CpuMonotonicTimelineStats {
    pub thread_count: u64,
    pub page_count: u64,
    pub entry_count: u64,
    pub begin_count: u64,
    pub completed_scope_count: u64,
    pub event_count: u64,
    pub payload_bytes: u64,
    pub uncompressed_payload_bytes: u64,
    pub allocated_bytes: u64,
    pub column_allocated_bytes: u64,
    pub page_allocated_bytes: u64,
    pub catalog_allocated_bytes: u64,
    pub bytes_per_begin: u64,
}

#[derive(Clone, Debug)]
pub struct CpuMonotonicTimelineIndex {
    info: CpuTimelineIndexInfo,
    stats: CpuMonotonicTimelineStats,
    unterminated_scopes_dropped: u64,
    thread_unterminated_dropped: FxHashMap<u16, u64>,
    specs: Vec<SpecCatalogRecord>,
    metadata: Vec<MetadataCatalogRecord>,
    strings: Vec<u8>,
    threads: FxHashMap<u16, ThreadTimeline>,
}

impl CpuMonotonicTimelineIndex {
    #[must_use]
    pub fn info(&self) -> &CpuTimelineIndexInfo {
        &self.info
    }

    #[must_use]
    pub fn stats(&self) -> &CpuMonotonicTimelineStats {
        &self.stats
    }

    #[must_use]
    pub(crate) fn unterminated_scopes_dropped(&self) -> u64 {
        self.unterminated_scopes_dropped
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub(crate) fn thread_unterminated_scopes_dropped(&self, thread_id: u16) -> u64 {
        self.thread_unterminated_dropped
            .get(&thread_id)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn for_each_thread_entry(
        &self,
        thread_id: u16,
        mut visit: impl FnMut(u64, Option<CpuTimerRef>),
    ) {
        let Some(timeline) = self.threads.get(&thread_id) else {
            return;
        };
        for page in &timeline.pages {
            page.for_each_entry(|_idx, cycle, timer| {
                visit(cycle, timer);
                true
            });
        }
    }

    fn view(&self) -> TimelineView<'_> {
        TimelineView {
            info: &self.info,
            strings: &self.strings,
            threads: &self.threads,
            specs: Catalog::Sorted(&self.specs),
            metadata: Catalog::Sorted(&self.metadata),
            incomplete: self.stats.completed_scope_count < self.stats.begin_count,
        }
    }
    pub fn query(
        &self,
        query: &CpuTimelineQuery,
    ) -> Result<CpuTimelineQueryResult, TimelineIndexError> {
        self.view().query(query, false)
    }
    /// Range query with half-open `[start, end)` overlap, as the trace index
    /// answers it.
    pub(crate) fn query_half_open(
        &self,
        query: &CpuTimelineQuery,
        overview: bool,
    ) -> Result<CpuTimelineQueryResult, TimelineIndexError> {
        self.view().query_with(query, overview, true)
    }
    /// Retain the longest visible spans when drawing a bounded overview.
    pub fn query_overview(
        &self,
        query: &CpuTimelineQuery,
    ) -> Result<CpuTimelineQueryResult, TimelineIndexError> {
        self.view().query(query, true)
    }
    pub fn aggregate_timers(
        &self,
        query: &CpuTimerStatsQuery,
    ) -> Result<CpuTimerStatsResult, TimelineIndexError> {
        self.view().aggregate_timers(query)
    }
    /// [`Self::aggregate_timers`] without the response row cap, for
    /// verification.
    pub(crate) fn aggregate_timers_uncapped(
        &self,
        query: &CpuTimerStatsQuery,
    ) -> Result<CpuTimerStatsResult, TimelineIndexError> {
        self.view().aggregate_timers_with(query, None, usize::MAX)
    }
}

enum Catalog<'a, T> {
    Sorted(&'a [T]),
    Building(&'a FxHashMap<u32, T>),
}
struct TimelineView<'a, P = Page> {
    info: &'a CpuTimelineIndexInfo,
    strings: &'a [u8],
    threads: &'a FxHashMap<u16, ThreadTimeline<P>>,
    specs: Catalog<'a, SpecCatalogRecord>,
    metadata: Catalog<'a, MetadataCatalogRecord>,
    incomplete: bool,
}
impl<P: Borrow<Page>> TimelineView<'_, P> {
    pub fn query(
        &self,
        query: &CpuTimelineQuery,
        overview: bool,
    ) -> Result<CpuTimelineQueryResult, TimelineIndexError> {
        self.query_with(query, overview, false)
    }

    /// `half_open`: keep scopes with `begin < end_cycle && end > start_cycle`
    /// (the timer statistics rule) instead of the inclusive browser rule.
    pub(crate) fn query_with(
        &self,
        query: &CpuTimelineQuery,
        overview: bool,
        half_open: bool,
    ) -> Result<CpuTimelineQueryResult, TimelineIndexError> {
        let start_cycle = query.start_cycle.or(self.info.begin_cycle).unwrap_or(0);
        let end_cycle = query
            .end_cycle
            .or(self.info.end_cycle)
            .unwrap_or(start_cycle);
        if start_cycle > end_cycle {
            return Err(TimelineIndexError::InvalidQuery(
                "timeline start_cycle must not exceed end_cycle".to_owned(),
            ));
        }
        let limit = query.limit.unwrap_or(500).clamp(1, 10_000);
        let needle = query.search.as_ref().map(|value| value.to_lowercase());
        let mut hits = BinaryHeap::with_capacity(limit);
        let mut interval_count = 0_u64;
        for (&thread_id, timeline) in self.threads {
            if query.thread_id.is_some_and(|wanted| wanted != thread_id) {
                continue;
            }
            timeline.enumerate(start_cycle, end_cycle, |timer_ref, begin, end, _| {
                if half_open && !(begin < end_cycle && end > start_cycle) {
                    return;
                }
                if needle.as_deref().is_some_and(|needle| {
                    let timer = self.resolve_timer(timer_ref);
                    let name = self.timer_name(timer);
                    let rendered_name = timer
                        .rendered_name
                        .and_then(|reference| text_at(self.strings, reference));
                    !name.to_lowercase().contains(needle)
                        && !rendered_name.is_some_and(|name| name.to_lowercase().contains(needle))
                }) {
                    return;
                }
                interval_count = interval_count.saturating_add(1);
                push_hit(
                    &mut hits,
                    limit,
                    overview,
                    (start_cycle, end_cycle),
                    (thread_id, timer_ref, begin, end),
                );
            });
        }
        Ok(self.finish_query(hits, interval_count, start_cycle, end_cycle, limit))
    }

    /// Finish a query from candidate intervals found elsewhere (the trace
    /// index's overview levels), with the same bounded selection and output.
    /// `end` is already clipped to `end_cycle` for scopes open at the end.
    pub(crate) fn query_candidates(
        &self,
        candidates: impl IntoIterator<Item = (u16, CpuTimerRef, u64, u64)>,
        interval_count: u64,
        start_cycle: u64,
        end_cycle: u64,
        limit: usize,
        overview: bool,
    ) -> CpuTimelineQueryResult {
        let limit = limit.clamp(1, 10_000);
        let mut hits = BinaryHeap::with_capacity(limit);
        for candidate in candidates {
            push_hit(
                &mut hits,
                limit,
                overview,
                (start_cycle, end_cycle),
                candidate,
            );
        }
        self.finish_query(hits, interval_count, start_cycle, end_cycle, limit)
    }

    fn finish_query(
        &self,
        hits: BinaryHeap<QueryHit>,
        interval_count: u64,
        start_cycle: u64,
        end_cycle: u64,
        limit: usize,
    ) -> CpuTimelineQueryResult {
        let mut intervals: Vec<CpuTimelineInterval> = hits
            .into_sorted_vec()
            .into_iter()
            .map(|hit| {
                let timer = self.resolve_timer(hit.timer);
                let name = self.timer_name(timer);
                let duration = hit.end_cycle.saturating_sub(hit.start_cycle);
                CpuTimelineInterval {
                    thread_id: hit.thread_id,
                    spec_id: timer.spec_id,
                    name: name.into_owned(),
                    start_cycle: hit.start_cycle,
                    end_cycle: hit.end_cycle,
                    duration,
                    duration_seconds: self
                        .info
                        .cycle_frequency
                        .map(|frequency| duration as f64 / frequency as f64),
                    metadata_id: timer.metadata_id,
                    rendered_name: timer
                        .rendered_name
                        .and_then(|reference| text_at(self.strings, reference))
                        .map(str::to_owned),
                }
            })
            .collect();
        intervals.sort_by_key(|interval| {
            (
                interval.start_cycle,
                interval.end_cycle,
                interval.thread_id,
                interval.spec_id,
            )
        });
        CpuTimelineQueryResult {
            index: self.info.clone(),
            begin_cycle: start_cycle,
            end_cycle,
            duration_seconds: self
                .info
                .cycle_frequency
                .map(|frequency| end_cycle.saturating_sub(start_cycle) as f64 / frequency as f64),
            interval_count,
            truncated: interval_count > u64::try_from(limit).unwrap_or(u64::MAX),
            intervals,
        }
    }

    pub fn aggregate_timers(
        &self,
        query: &CpuTimerStatsQuery,
    ) -> Result<CpuTimerStatsResult, TimelineIndexError> {
        self.aggregate_timers_with(query, None, MAX_TIMER_STATS_ROWS)
    }

    /// [`Self::aggregate_timers`], plus `corrections` for scopes a lossy
    /// index dropped, returning at most `max_rows` rows (verification lifts
    /// the public cap). The result is marked approximate when any applied.
    pub(crate) fn aggregate_timers_with(
        &self,
        query: &CpuTimerStatsQuery,
        corrections: Option<&TimerCorrections>,
        max_rows: usize,
    ) -> Result<CpuTimerStatsResult, TimelineIndexError> {
        let start_cycle = query.start_cycle.or(self.info.begin_cycle).unwrap_or(0);
        let end_cycle = query
            .end_cycle
            .or(self.info.end_cycle)
            .unwrap_or(start_cycle);
        if start_cycle >= end_cycle {
            return Err(TimelineIndexError::InvalidQuery(
                "timer stats start_cycle must precede end_cycle".to_owned(),
            ));
        }
        let limit = query.limit.unwrap_or(5_000).clamp(1, max_rows);
        let needle = query.search.as_ref().map(|value| value.to_lowercase());
        let mut aggregates = FxHashMap::<CpuTimerRef, TimerStatsAccumulator>::default();
        let mut interval_count = 0_u64;
        let mut exceeded_identity_limit = false;
        for (&thread_id, timeline) in self.threads {
            if query.thread_id.is_some_and(|wanted| wanted != thread_id) {
                continue;
            }
            timeline.enumerate(start_cycle, end_cycle, |timer_ref, begin, end, children| {
                if exceeded_identity_limit || begin >= end_cycle || end <= start_cycle {
                    return;
                }
                if needle.as_deref().is_some_and(|needle| {
                    let timer = self.resolve_timer(timer_ref);
                    let name = self.timer_name(timer);
                    let rendered_name = timer
                        .rendered_name
                        .and_then(|reference| text_at(self.strings, reference));
                    !name.to_lowercase().contains(needle)
                        && !rendered_name.is_some_and(|name| name.to_lowercase().contains(needle))
                }) {
                    return;
                }
                let timer_ref = match query.group_by {
                    crate::utrace_timer_stats::TimerGrouping::Identity => timer_ref,
                    crate::utrace_timer_stats::TimerGrouping::Timer => {
                        let timer = self.resolve_timer(timer_ref);
                        // Preserve unresolved identities until their catalog record arrives.
                        if self.spec(timer.spec_id).is_some()
                            || matches!(timer_ref, CpuTimerRef::Spec(_))
                        {
                            CpuTimerRef::Spec(timer.spec_id)
                        } else {
                            timer_ref
                        }
                    }
                };
                if !aggregates.contains_key(&timer_ref)
                    && aggregates.len() >= MAX_AGGREGATED_TIMER_IDENTITIES
                {
                    exceeded_identity_limit = true;
                    return;
                }
                interval_count = interval_count.saturating_add(1);
                let clipped_begin = begin.max(start_cycle);
                let clipped_end = end.min(end_cycle);
                let accumulator = aggregates.entry(timer_ref).or_default();
                accumulator.overlap_count = accumulator.overlap_count.saturating_add(1);
                if begin >= start_cycle {
                    accumulator.begin_count = accumulator.begin_count.saturating_add(1);
                }
                let clipped = clipped_end.saturating_sub(clipped_begin);
                accumulator.clipped_inclusive_cycles =
                    accumulator.clipped_inclusive_cycles.saturating_add(clipped);
                accumulator.clipped_self_cycles = accumulator
                    .clipped_self_cycles
                    .saturating_add(clipped.saturating_sub(children));
            });
        }
        let approximate = corrections.is_some_and(|corrections| !corrections.is_empty());
        if let Some(corrections) = corrections.filter(|_| !exceeded_identity_limit) {
            exceeded_identity_limit = self.apply_corrections(
                &mut aggregates,
                &mut interval_count,
                corrections,
                needle.as_deref(),
            );
        }
        if exceeded_identity_limit {
            return Err(TimelineIndexError::ResourceLimit(format!(
                "timer stats range exceeds {MAX_AGGREGATED_TIMER_IDENTITIES} distinct timer identities; narrow the range or add a filter"
            )));
        }
        let distinct_timer_count = u64::try_from(aggregates.len()).unwrap_or(u64::MAX);
        let mut timers = aggregates
            .into_iter()
            .map(|(timer_ref, aggregate)| {
                let timer = self.resolve_timer(timer_ref);
                CpuTimerStatsRow {
                    spec_id: timer.spec_id,
                    metadata_id: timer.metadata_id,
                    name: self.timer_name(timer).into_owned(),
                    rendered_name: timer
                        .rendered_name
                        .and_then(|reference| text_at(self.strings, reference))
                        .map(str::to_owned),
                    overlap_count: aggregate.overlap_count,
                    begin_count: aggregate.begin_count,
                    clipped_inclusive_cycles: aggregate.clipped_inclusive_cycles,
                    clipped_inclusive_seconds: self.info.cycle_frequency.map(|frequency| {
                        aggregate.clipped_inclusive_cycles as f64 / frequency as f64
                    }),
                    clipped_self_cycles: aggregate.clipped_self_cycles,
                    clipped_self_seconds: self
                        .info
                        .cycle_frequency
                        .map(|frequency| aggregate.clipped_self_cycles as f64 / frequency as f64),
                }
            })
            .collect::<Vec<_>>();
        timers.sort_by(|left, right| {
            right
                .clipped_inclusive_cycles
                .cmp(&left.clipped_inclusive_cycles)
                .then_with(|| right.overlap_count.cmp(&left.overlap_count))
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.spec_id.cmp(&right.spec_id))
                .then_with(|| left.metadata_id.cmp(&right.metadata_id))
        });
        let response_truncated = timers.len() > limit;
        timers.truncate(limit);
        let mut index = self.info.clone();
        index.truncated |= self.incomplete;
        let truncated = index.truncated || response_truncated;
        Ok(CpuTimerStatsResult {
            index,
            begin_cycle: start_cycle,
            end_cycle,
            duration_seconds: self
                .info
                .cycle_frequency
                .map(|frequency| end_cycle.saturating_sub(start_cycle) as f64 / frequency as f64),
            interval_count,
            distinct_timer_count,
            truncated,
            approximate,
            timers,
        })
    }

    /// Add dropped scopes to their timers (keyed `Spec`, named by the spec
    /// catalog, filtered by the search on that name) and take their hidden
    /// time off the self time of every row of the enclosing spec, in
    /// proportion to each row's self time. Returns true when the identity
    /// limit was exceeded.
    fn apply_corrections(
        &self,
        aggregates: &mut FxHashMap<CpuTimerRef, TimerStatsAccumulator>,
        interval_count: &mut u64,
        corrections: &TimerCorrections,
        needle: Option<&str>,
    ) -> bool {
        if !corrections.hidden.is_empty() {
            let mut rows = FxHashMap::<u32, Vec<CpuTimerRef>>::default();
            for timer_ref in aggregates.keys() {
                rows.entry(self.resolve_timer(*timer_ref).spec_id)
                    .or_default()
                    .push(*timer_ref);
            }
            for (spec, hidden) in &corrections.hidden {
                let Some(timers) = rows.get_mut(spec) else {
                    continue;
                };
                timers.sort_unstable_by_key(|timer| {
                    (
                        std::cmp::Reverse(aggregates[timer].clipped_self_cycles),
                        *timer,
                    )
                });
                let total = timers
                    .iter()
                    .map(|timer| u128::from(aggregates[timer].clipped_self_cycles))
                    .sum::<u128>();
                if total == 0 {
                    continue;
                }
                // Take the whole correction, up to the self time there is, in
                // proportion to each row's self time. Rounding the running
                // sum keeps the shares summing to the correction exactly,
                // and no share exceeds its row's self time.
                let correction = u128::from(round_estimate(*hidden)).min(total);
                let mut before = 0_u128;
                let mut taken = 0_u128;
                for timer in timers.iter() {
                    let accumulator = aggregates.get_mut(timer).expect("row exists");
                    before += u128::from(accumulator.clipped_self_cycles);
                    let through = rounded_share(correction, before, total);
                    let share = u64::try_from(through - taken)
                        .unwrap_or(u64::MAX)
                        .min(accumulator.clipped_self_cycles);
                    accumulator.clipped_self_cycles -= share;
                    taken = through;
                }
            }
        }
        for (spec, dropped) in &corrections.dropped {
            let count = round_estimate(dropped.count);
            let inclusive = round_estimate(dropped.inclusive_cycles);
            let timer_ref = CpuTimerRef::Spec(*spec);
            // A prorated share under half a call adds no row of its own.
            if (count == 0 && !aggregates.contains_key(&timer_ref))
                || (count == 0 && inclusive == 0)
            {
                continue;
            }
            let timer = ResolvedTimer {
                spec_id: *spec,
                name: self.spec(*spec).map(|spec| spec.name),
                metadata_id: None,
                rendered_name: None,
            };
            if needle.is_some_and(|needle| !self.timer_name(timer).to_lowercase().contains(needle))
            {
                continue;
            }
            if !aggregates.contains_key(&timer_ref)
                && aggregates.len() >= MAX_AGGREGATED_TIMER_IDENTITIES
            {
                return true;
            }
            *interval_count = interval_count.saturating_add(count);
            let accumulator = aggregates.entry(timer_ref).or_default();
            accumulator.overlap_count = accumulator.overlap_count.saturating_add(count);
            accumulator.begin_count = accumulator.begin_count.saturating_add(count);
            accumulator.clipped_inclusive_cycles = accumulator
                .clipped_inclusive_cycles
                .saturating_add(inclusive);
            accumulator.clipped_self_cycles = accumulator
                .clipped_self_cycles
                .saturating_add(round_estimate(dropped.self_cycles).min(inclusive));
        }
        false
    }

    fn resolve_timer(&self, timer: CpuTimerRef) -> ResolvedTimer {
        match timer {
            CpuTimerRef::Spec(spec_id) => ResolvedTimer {
                spec_id,
                name: self.spec(spec_id).map(|spec| spec.name),
                metadata_id: None,
                rendered_name: None,
            },
            CpuTimerRef::Metadata(metadata_id) => {
                let metadata = self.metadata(metadata_id);
                ResolvedTimer {
                    spec_id: metadata.map_or(u32::MAX, |metadata| metadata.spec_id),
                    name: metadata
                        .and_then(|metadata| self.spec(metadata.spec_id))
                        .map(|spec| spec.name),
                    metadata_id: Some(metadata_id),
                    rendered_name: metadata.and_then(|metadata| metadata.rendered_name),
                }
            }
        }
    }

    fn timer_name<'a>(&'a self, timer: ResolvedTimer) -> Cow<'a, str> {
        timer
            .name
            .and_then(|reference| text_at(self.strings, reference))
            .map(Cow::Borrowed)
            .unwrap_or_else(|| Cow::Owned(format!("#{}", timer.spec_id)))
    }

    fn spec(&self, id: u32) -> Option<&SpecCatalogRecord> {
        match self.specs {
            Catalog::Sorted(rows) => rows
                .binary_search_by_key(&id, |row| row.id)
                .ok()
                .map(|i| &rows[i]),
            Catalog::Building(rows) => rows.get(&id),
        }
    }
    fn metadata(&self, id: u32) -> Option<&MetadataCatalogRecord> {
        match self.metadata {
            Catalog::Sorted(rows) => rows
                .binary_search_by_key(&id, |row| row.id)
                .ok()
                .map(|i| &rows[i]),
            Catalog::Building(rows) => rows.get(&id),
        }
    }
}

/// Keep the `limit` best hits: earliest first, or longest visible span
/// first in overview mode.
fn push_hit(
    hits: &mut BinaryHeap<QueryHit>,
    limit: usize,
    overview: bool,
    (start_cycle, end_cycle): (u64, u64),
    (thread_id, timer, begin, end): (u16, CpuTimerRef, u64, u64),
) {
    let hit = QueryHit {
        priority: if overview {
            u64::MAX - end.min(end_cycle).saturating_sub(begin.max(start_cycle))
        } else {
            0
        },
        start_cycle: begin,
        end_cycle: end,
        thread_id,
        timer,
    };
    if hits.len() < limit {
        hits.push(hit);
    } else if hits.peek().is_some_and(|latest| hit < *latest) {
        *hits.peek_mut().expect("bounded heap is full") = hit;
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct QueryHit {
    priority: u64,
    start_cycle: u64,
    end_cycle: u64,
    thread_id: u16,
    timer: CpuTimerRef,
}

#[derive(Clone, Copy, Debug)]
struct ResolvedTimer {
    spec_id: u32,
    name: Option<StringRef>,
    metadata_id: Option<u32>,
    rendered_name: Option<StringRef>,
}

#[derive(Clone, Copy, Debug)]
struct SpecCatalogRecord {
    id: u32,
    name: StringRef,
}

#[derive(Clone, Copy, Debug)]
struct MetadataCatalogRecord {
    id: u32,
    spec_id: u32,
    rendered_name: Option<StringRef>,
}

#[derive(Clone, Copy, Debug)]
struct StringRef {
    offset: u32,
    len: u32,
}

#[derive(Clone, Copy, Debug)]
struct OpenScope {
    start_cycle: u64,
    timer: CpuTimerRef,
}

#[derive(Clone, Debug)]
pub(crate) struct Page {
    begin_cycle: u64,
    end_cycle: u64,
    initial_stack: Vec<OpenScope>,
    begin_bits: Vec<u64>,
    metadata_bits: Vec<u64>,
    columns: PageColumns,
}

#[derive(Clone, Debug)]
enum PageColumns {
    Open {
        cycles: Vec<u64>,
        timer_ids: Vec<u32>,
    },
    Encoded {
        entry_count: usize,
        unsigned_cycles: bool,
        cycles: Vec<u8>,
        timer_ids: Vec<u8>,
    },
}

impl Page {
    fn new(cycle: u64, initial_stack: &[OpenScope]) -> Self {
        Self {
            begin_cycle: cycle,
            end_cycle: cycle,
            initial_stack: initial_stack.to_vec(),
            begin_bits: Vec::with_capacity(PAGE_ENTRIES / 64),
            metadata_bits: Vec::with_capacity(PAGE_ENTRIES / 128),
            columns: PageColumns::Open {
                cycles: Vec::with_capacity(PAGE_ENTRIES),
                timer_ids: Vec::with_capacity(PAGE_ENTRIES / 2),
            },
        }
    }

    fn start_entry(&mut self, cycle: u64) -> usize {
        self.end_cycle = self.end_cycle.max(cycle);
        let entry_index = self.entry_count();
        if entry_index.is_multiple_of(64) {
            self.begin_bits.push(0);
        }
        entry_index
    }

    fn entry_count(&self) -> usize {
        match &self.columns {
            PageColumns::Open { cycles, .. } => cycles.len(),
            PageColumns::Encoded { entry_count, .. } => *entry_count,
        }
    }

    fn is_full(&self) -> bool {
        // Amortize each stack checkpoint over at least that many entries.
        // Deep nesting must not make retained checkpoint storage quadratic.
        self.entry_count() >= PAGE_ENTRIES && self.entry_count() >= self.initial_stack.len()
    }

    fn append_begin(&mut self, cycle: u64, timer: CpuTimerRef) {
        let entry_index = self.start_entry(cycle);
        self.begin_bits[entry_index / 64] |= 1_u64 << (entry_index % 64);
        let PageColumns::Open { cycles, timer_ids } = &mut self.columns else {
            unreachable!("encoded pages are immutable");
        };
        let timer_index = timer_ids.len();
        if timer_index % 64 == 0 {
            self.metadata_bits.push(0);
        }
        let timer_id = match timer {
            CpuTimerRef::Spec(id) => id,
            CpuTimerRef::Metadata(id) => {
                self.metadata_bits[timer_index / 64] |= 1_u64 << (timer_index % 64);
                id
            }
        };
        cycles.push(cycle);
        timer_ids.push(timer_id);
    }

    fn append_end(&mut self, cycle: u64) {
        self.start_entry(cycle);
        let PageColumns::Open { cycles, .. } = &mut self.columns else {
            unreachable!("encoded pages are immutable");
        };
        cycles.push(cycle);
    }

    fn encode(&mut self) {
        if matches!(self.columns, PageColumns::Encoded { .. }) {
            return;
        }
        let PageColumns::Open { cycles, timer_ids } = std::mem::replace(
            &mut self.columns,
            PageColumns::Encoded {
                entry_count: 0,
                unsigned_cycles: true,
                cycles: Vec::new(),
                timer_ids: Vec::new(),
            },
        ) else {
            return;
        };
        let entry_count = cycles.len();
        debug_assert!(
            cycles
                .first()
                .is_none_or(|cycle| *cycle == self.begin_cycle)
        );
        let mut encoded_cycles = Vec::with_capacity(entry_count.saturating_mul(3));
        let unsigned_cycles = cycles.windows(2).all(|pair| pair[0] <= pair[1]);
        let mut previous_cycle = self.begin_cycle;
        for cycle in cycles.into_iter().skip(1) {
            let delta = if unsigned_cycles {
                cycle - previous_cycle
            } else {
                zigzag_delta(cycle, previous_cycle)
            };
            append_varint(&mut encoded_cycles, delta);
            previous_cycle = cycle;
        }
        let mut encoded_timer_ids = Vec::with_capacity(timer_ids.len().saturating_mul(3));
        let mut previous_id = 0_u32;
        for timer_id in timer_ids {
            append_varint(
                &mut encoded_timer_ids,
                zigzag_delta(u64::from(timer_id), u64::from(previous_id)),
            );
            previous_id = timer_id;
        }
        encoded_cycles.shrink_to_fit();
        encoded_timer_ids.shrink_to_fit();
        self.columns = PageColumns::Encoded {
            entry_count,
            unsigned_cycles,
            cycles: encoded_cycles,
            timer_ids: encoded_timer_ids,
        };
    }

    fn is_begin(&self, index: usize) -> bool {
        self.begin_bits
            .get(index / 64)
            .is_some_and(|word| (word & (1_u64 << (index % 64))) != 0)
    }

    fn timer_ref(&self, timer_index: usize, id: u32) -> CpuTimerRef {
        if self
            .metadata_bits
            .get(timer_index / 64)
            .is_some_and(|word| (word & (1_u64 << (timer_index % 64))) != 0)
        {
            CpuTimerRef::Metadata(id)
        } else {
            CpuTimerRef::Spec(id)
        }
    }

    fn for_each_entry(&self, mut visit: impl FnMut(usize, u64, Option<CpuTimerRef>) -> bool) {
        match &self.columns {
            PageColumns::Open { cycles, timer_ids } => {
                let mut timer_index = 0;
                for (entry_index, &cycle) in cycles.iter().enumerate() {
                    let timer = self.is_begin(entry_index).then(|| {
                        let id = timer_ids[timer_index];
                        let timer = self.timer_ref(timer_index, id);
                        timer_index += 1;
                        timer
                    });
                    if !visit(entry_index, cycle, timer) {
                        break;
                    }
                }
            }
            PageColumns::Encoded {
                entry_count,
                unsigned_cycles,
                cycles,
                timer_ids,
            } => {
                let mut cycle_cursor = 0;
                let mut timer_cursor = 0;
                let mut cycle = self.begin_cycle;
                let mut timer_id = 0_u64;
                let mut timer_index = 0;
                for entry_index in 0..*entry_count {
                    if entry_index != 0 {
                        let Some(next) = read_varint(cycles, &mut cycle_cursor)
                            .and_then(|delta| apply_cycle_delta(cycle, delta, *unsigned_cycles))
                        else {
                            break;
                        };
                        cycle = next;
                    }
                    let decoded_timer = if self.is_begin(entry_index) {
                        let Some(delta) = read_varint(timer_ids, &mut timer_cursor) else {
                            break;
                        };
                        timer_id = apply_zigzag_delta(timer_id, delta);
                        let timer = self
                            .timer_ref(timer_index, u32::try_from(timer_id).unwrap_or(u32::MAX));
                        timer_index += 1;
                        Some(timer)
                    } else {
                        None
                    };
                    if !visit(entry_index, cycle, decoded_timer) {
                        break;
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
struct ThreadTimeline<P = Page> {
    pages: Vec<P>,
    stack: Vec<OpenScope>,
    /// `(page_index, entry_index)` parallel to `stack` so unclosed begins can
    /// be stripped at `finish` without affecting closed scopes.
    open_entry_locs: Vec<(usize, usize)>,
    completed_scope_count: u64,
}

impl<P> Default for ThreadTimeline<P> {
    fn default() -> Self {
        Self {
            pages: Vec::new(),
            stack: Vec::new(),
            open_entry_locs: Vec::new(),
            completed_scope_count: 0,
        }
    }
}

impl ThreadTimeline {
    fn page_for_append(&mut self, cycle: u64, kept_windows: &[(u64, u64)]) -> &mut Page {
        if self.pages.last().is_none_or(Page::is_full) {
            if self.pages.last().is_some() {
                self.finalize_last_page(kept_windows);
            }
            self.pages.push(Page::new(cycle, &self.stack));
        }
        self.pages.last_mut().expect("timeline page was appended")
    }

    /// Encode the last page, or cull it when it falls strictly outside
    /// `kept_windows` and cannot close any scope that overlapped an earlier
    /// window. Only still-open `begin` entries on that page (if any) survive.
    fn finalize_last_page(&mut self, kept_windows: &[(u64, u64)]) {
        let Some(page_index) = self.pages.len().checked_sub(1) else {
            return;
        };
        if kept_windows.is_empty() {
            self.pages[page_index].encode();
            return;
        }
        let page = &self.pages[page_index];
        let overlaps_any = kept_windows
            .iter()
            .any(|&(start, end)| page.begin_cycle < end && page.end_cycle >= start);
        if overlaps_any {
            self.pages[page_index].encode();
            return;
        }
        // Check whether any scope open at the start of this page could have
        // overlapped an earlier window (so its End on this page must stay).
        let may_close_window_scope = page.initial_stack.iter().any(|open| {
            kept_windows
                .iter()
                .any(|&(_, end)| end <= page.begin_cycle && open.start_cycle < end)
        });
        if may_close_window_scope {
            self.pages[page_index].encode();
            return;
        }
        // Keep:
        // 1. Any `End` that closed a scope from `initial_stack` (so earlier
        //    kept `Begin`s stay balanced in `reduce_pages` / `retained_entries`).
        // 2. Any `Begin` on this page that is still open on `self.stack` (so it
        //    can reach into a future window).
        let first_on_page = self
            .open_entry_locs
            .partition_point(|&(p, _)| p < page_index);
        if page.initial_stack.is_empty() && first_on_page == self.open_entry_locs.len() {
            // Every scope on this page began and ended inside this page: drop it.
            self.pages.pop();
            return;
        }
        let old_page = self.pages.pop().expect("page_index is valid");
        let kept_locs = &mut self.open_entry_locs[first_on_page..];
        let mut depth = old_page.initial_stack.len();
        let mut min_depth = depth;
        let mut rebuilt: Option<Page> = None;
        let mut loc_i = 0_usize;
        let mut new_entry_idx = 0_usize;
        old_page.for_each_entry(|entry_index, entry_cycle, timer| {
            match timer {
                Some(timer) => {
                    depth += 1;
                    if loc_i < kept_locs.len() && kept_locs[loc_i].1 == entry_index {
                        let target = rebuilt
                            .get_or_insert_with(|| Page::new(entry_cycle, &old_page.initial_stack));
                        target.append_begin(entry_cycle, timer);
                        kept_locs[loc_i] = (page_index, new_entry_idx);
                        new_entry_idx += 1;
                        loc_i += 1;
                    }
                }
                None => {
                    if depth > 0 {
                        depth -= 1;
                        if depth < min_depth {
                            min_depth = depth;
                            let target = rebuilt.get_or_insert_with(|| {
                                Page::new(entry_cycle, &old_page.initial_stack)
                            });
                            target.append_end(entry_cycle);
                            new_entry_idx += 1;
                        }
                    }
                }
            }
            true
        });
        if let Some(mut rebuilt) = rebuilt {
            rebuilt.encode();
            self.pages.push(rebuilt);
        }
    }

    fn append_begin(&mut self, cycle: u64, timer: CpuTimerRef, kept_windows: &[(u64, u64)]) {
        let page = self.page_for_append(cycle, kept_windows);
        let entry_index = page.entry_count();
        page.append_begin(cycle, timer);
        let page_index = self.pages.len() - 1;
        self.stack.push(OpenScope {
            start_cycle: cycle,
            timer,
        });
        self.open_entry_locs.push((page_index, entry_index));
    }

    fn append_end(&mut self, cycle: u64, kept_windows: &[(u64, u64)]) {
        let Some(_) = self.stack.last() else {
            return;
        };
        let page = self.page_for_append(cycle, kept_windows);
        page.append_end(cycle);
        self.stack.pop();
        self.open_entry_locs.pop();
        self.completed_scope_count = self.completed_scope_count.saturating_add(1);
    }

    /// Remove begins that never received a matching end before this thread's
    /// stream ended. Closed children remain at the depth they would have had
    /// without the unclosed scope; traces with no unclosed scopes do no work.
    fn strip_unclosed_scopes(&mut self) -> u64 {
        let dropped = self.open_entry_locs.len() as u64;
        if dropped == 0 {
            return 0;
        }
        let locs = std::mem::take(&mut self.open_entry_locs);
        self.stack.clear();
        let old_pages = std::mem::take(&mut self.pages);
        let mut new_pages = Vec::with_capacity(old_pages.len());
        let mut loc_cursor = 0_usize;
        for (page_index, mut page) in old_pages.into_iter().enumerate() {
            // Unclosed scopes opened on earlier pages always form a prefix of
            // this page's `initial_stack` because the stack is LIFO.
            if loc_cursor > 0 {
                let remove = loc_cursor.min(page.initial_stack.len());
                page.initial_stack.drain(..remove);
            }
            let page_loc_start = loc_cursor;
            while locs.get(loc_cursor).is_some_and(|&(p, _)| p == page_index) {
                loc_cursor += 1;
            }
            if loc_cursor == page_loc_start {
                new_pages.push(page);
                continue;
            }
            let skip_entries = &locs[page_loc_start..loc_cursor];
            let mut skip_i = 0_usize;
            let mut rebuilt: Option<Page> = None;
            page.for_each_entry(|entry_index, cycle, timer| {
                if skip_entries
                    .get(skip_i)
                    .is_some_and(|&(_, idx)| idx == entry_index)
                {
                    skip_i += 1;
                    return true;
                }
                let target = rebuilt.get_or_insert_with(|| Page::new(cycle, &page.initial_stack));
                match timer {
                    Some(timer) => target.append_begin(cycle, timer),
                    None => target.append_end(cycle),
                }
                true
            });
            if let Some(rebuilt) = rebuilt {
                new_pages.push(rebuilt);
            }
        }
        self.pages = new_pages;
        dropped
    }
}

impl<P: Borrow<Page>> ThreadTimeline<P> {
    /// Emits `(timer, begin, end, children)` for every interval overlapping
    /// the range, where `children` is the time of its direct children clipped
    /// to the range. Children are always emitted before their parent.
    fn enumerate(
        &self,
        start_cycle: u64,
        end_cycle: u64,
        mut emit: impl FnMut(CpuTimerRef, u64, u64, u64),
    ) {
        let Some(_) = self.pages.first() else {
            return;
        };
        let page_index = self
            .pages
            .partition_point(|page| page.borrow().begin_cycle <= start_cycle)
            .saturating_sub(1);
        let clipped =
            |begin: u64, end: u64| end.min(end_cycle).saturating_sub(begin.max(start_cycle));
        let mut stack = self.pages[page_index]
            .borrow()
            .initial_stack
            .iter()
            .map(|open| (open.timer, open.start_cycle, 0_u64))
            .collect::<Vec<_>>();
        'pages: for page in &self.pages[page_index..] {
            let mut continue_page = true;
            page.borrow().for_each_entry(|_entry_index, cycle, timer| {
                if cycle > end_cycle {
                    continue_page = false;
                    return false;
                }
                if let Some(timer) = timer {
                    stack.push((timer, cycle, 0));
                } else if let Some((timer, begin_cycle, children)) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.2 = parent.2.saturating_add(clipped(begin_cycle, cycle));
                    }
                    if cycle >= start_cycle {
                        emit(timer, begin_cycle, cycle, children);
                    }
                }
                true
            });
            if !continue_page {
                break 'pages;
            }
        }
        // Innermost first, so open children also precede their parent.
        while let Some((timer, begin_cycle, children)) = stack.pop() {
            if let Some(parent) = stack.last_mut() {
                parent.2 = parent.2.saturating_add(clipped(begin_cycle, end_cycle));
            }
            if begin_cycle <= end_cycle {
                emit(timer, begin_cycle, end_cycle, children);
            }
        }
    }
}

pub(crate) enum CpuTimelineBuild {
    Ready(Box<CpuMonotonicTimelineBuilder>),
    #[cfg(feature = "utrace-parallel")]
    Parallel(Vec<(u64, u64)>),
}

pub(crate) struct CpuMonotonicTimelineBuilder {
    begin_count: u64,
    begin_cycle: Option<u64>,
    end_cycle: Option<u64>,
    kept_windows: Vec<(u64, u64)>,
    specs: FxHashMap<u32, SpecCatalogRecord>,
    metadata: FxHashMap<u32, MetadataCatalogRecord>,
    strings: Vec<u8>,
    threads: FxHashMap<u16, ThreadTimeline>,
}

impl CpuMonotonicTimelineBuilder {
    fn info(&self, cycle_frequency: Option<u64>) -> CpuTimelineIndexInfo {
        CpuTimelineIndexInfo {
            source_bytes: 0,
            source_fingerprint: 0,
            cycle_frequency,
            total_interval_count: self.begin_count,
            indexed_interval_count: self.threads.values().map(|t| t.completed_scope_count).sum(),
            truncated: true,
            begin_cycle: self.begin_cycle,
            end_cycle: self.end_cycle,
        }
    }
    fn view<'a>(&'a self, info: &'a CpuTimelineIndexInfo) -> TimelineView<'a> {
        TimelineView {
            info,
            strings: &self.strings,
            threads: &self.threads,
            specs: Catalog::Building(&self.specs),
            metadata: Catalog::Building(&self.metadata),
            incomplete: true,
        }
    }
    pub(crate) fn query(
        &self,
        query: &CpuTimelineQuery,
        frequency: Option<u64>,
    ) -> Result<CpuTimelineQueryResult, TimelineIndexError> {
        self.view(&self.info(frequency)).query(query, true)
    }
    pub(crate) fn aggregate_timers(
        &self,
        query: &CpuTimerStatsQuery,
        frequency: Option<u64>,
    ) -> Result<CpuTimerStatsResult, TimelineIndexError> {
        self.view(&self.info(frequency)).aggregate_timers(query)
    }
    /// Merge disjoint physical-thread pages without copying their columns.
    #[cfg(feature = "utrace-parallel")]
    pub(crate) fn merge_threads(&mut self, other: Self) {
        debug_assert!(other.specs.is_empty() && other.metadata.is_empty());
        self.begin_count = self.begin_count.saturating_add(other.begin_count);
        if let Some(cycle) = other.begin_cycle {
            self.begin_cycle = Some(self.begin_cycle.map_or(cycle, |begin| begin.min(cycle)));
        }
        if let Some(cycle) = other.end_cycle {
            self.end_cycle = Some(self.end_cycle.map_or(cycle, |end| end.max(cycle)));
        }
        for (thread_id, timeline) in other.threads {
            assert!(
                self.threads.insert(thread_id, timeline).is_none(),
                "CPU timeline shards must own distinct threads"
            );
        }
    }

    pub(crate) fn new() -> Self {
        Self::with_kept_windows(Vec::new())
    }

    pub(crate) fn with_kept_windows(kept_windows: Vec<(u64, u64)>) -> Self {
        Self {
            begin_count: 0,
            begin_cycle: None,
            end_cycle: None,
            kept_windows,
            specs: FxHashMap::default(),
            metadata: FxHashMap::default(),
            strings: Vec::new(),
            threads: FxHashMap::default(),
        }
    }

    pub(crate) fn finish(
        mut self,
        source: SourceIdentity,
        cycle_frequency: Option<u64>,
    ) -> CpuMonotonicTimelineIndex {
        let mut unterminated_scopes_dropped = 0_u64;
        let mut thread_unterminated_dropped = FxHashMap::default();
        for (&thread_id, timeline) in &mut self.threads {
            let dropped = timeline.strip_unclosed_scopes();
            if dropped > 0 {
                unterminated_scopes_dropped = unterminated_scopes_dropped.saturating_add(dropped);
                thread_unterminated_dropped.insert(thread_id, dropped);
            }
            if !self.kept_windows.is_empty() && !timeline.pages.is_empty() {
                timeline.finalize_last_page(&self.kept_windows);
            }
            for page in &mut timeline.pages {
                page.encode();
            }
        }
        self.begin_count = self.begin_count.saturating_sub(unterminated_scopes_dropped);
        if unterminated_scopes_dropped > 0 {
            self.threads
                .retain(|_, timeline| !timeline.pages.is_empty());
        }
        let mut specs = self.specs.into_values().collect::<Vec<_>>();
        specs.sort_unstable_by_key(|spec| spec.id);
        specs.shrink_to_fit();
        let mut metadata = self.metadata.into_values().collect::<Vec<_>>();
        metadata.sort_unstable_by_key(|metadata| metadata.id);
        metadata.shrink_to_fit();
        self.strings.shrink_to_fit();
        let catalog_allocated_bytes = (specs.capacity() * size_of::<SpecCatalogRecord>()
            + metadata.capacity() * size_of::<MetadataCatalogRecord>()
            + self.strings.capacity()) as u64;
        let stats = timeline_stats(
            &self.threads,
            self.begin_count,
            specs.len().saturating_add(metadata.len()) as u64,
            catalog_allocated_bytes,
        );
        CpuMonotonicTimelineIndex {
            info: CpuTimelineIndexInfo {
                source_bytes: source.source_bytes,
                source_fingerprint: source.fingerprint,
                cycle_frequency,
                total_interval_count: self.begin_count,
                indexed_interval_count: stats.completed_scope_count,
                truncated: false,
                begin_cycle: self.begin_cycle,
                end_cycle: self.end_cycle,
            },
            stats,
            unterminated_scopes_dropped,
            thread_unterminated_dropped,
            specs,
            metadata,
            strings: self.strings,
            threads: self.threads,
        }
    }
}

impl CpuTimelineCatalogSink for CpuMonotonicTimelineBuilder {
    fn register_spec(&mut self, spec_id: u32, name: &str) {
        if self.specs.contains_key(&spec_id) {
            return;
        }
        let name = append_text(&mut self.strings, name);
        self.specs
            .insert(spec_id, SpecCatalogRecord { id: spec_id, name });
    }

    fn register_metadata(&mut self, metadata_id: u32, spec_id: u32, rendered_name: Option<&str>) {
        if let Some(existing) = self.metadata.get_mut(&metadata_id) {
            if existing.rendered_name.is_none() {
                existing.rendered_name =
                    rendered_name.map(|name| append_text(&mut self.strings, name));
            }
            return;
        }
        let rendered_name = rendered_name.map(|name| append_text(&mut self.strings, name));
        self.metadata.insert(
            metadata_id,
            MetadataCatalogRecord {
                id: metadata_id,
                spec_id,
                rendered_name,
            },
        );
    }
}

impl CpuMonotonicTimelineSink for CpuMonotonicTimelineBuilder {
    fn append_begin(&mut self, thread_id: u16, cycle: u64, timer: CpuTimerRef) {
        self.threads
            .entry(thread_id)
            .or_default()
            .append_begin(cycle, timer, &self.kept_windows);
        self.begin_count = self.begin_count.saturating_add(1);
        self.begin_cycle = Some(self.begin_cycle.map_or(cycle, |begin| begin.min(cycle)));
        self.end_cycle = Some(self.end_cycle.map_or(cycle, |end| end.max(cycle)));
    }

    fn append_end(&mut self, thread_id: u16, cycle: u64) {
        self.threads
            .entry(thread_id)
            .or_default()
            .append_end(cycle, &self.kept_windows);
        self.end_cycle = Some(self.end_cycle.map_or(cycle, |end| end.max(cycle)));
    }
}

/// Storage facts of finished (encoded) threads.
fn timeline_stats(
    threads: &FxHashMap<u16, ThreadTimeline>,
    begin_count: u64,
    event_count: u64,
    catalog_allocated_bytes: u64,
) -> CpuMonotonicTimelineStats {
    let entry_count = threads
        .values()
        .flat_map(|timeline| &timeline.pages)
        .map(|page| page.entry_count() as u64)
        .sum::<u64>();
    let completed_scope_count = threads
        .values()
        .map(|timeline| timeline.completed_scope_count)
        .sum::<u64>();
    let page_count = threads
        .values()
        .map(|timeline| timeline.pages.len() as u64)
        .sum::<u64>();
    let payload_bytes = threads.values().map(thread_payload_bytes).sum::<u64>();
    let uncompressed_payload_bytes = entry_count
        .saturating_mul(8)
        .saturating_add(begin_count.saturating_mul(4))
        .saturating_add(
            threads
                .values()
                .flat_map(|timeline| &timeline.pages)
                .map(|page| {
                    ((page.begin_bits.len() + page.metadata_bits.len()) * size_of::<u64>()) as u64
                })
                .sum::<u64>(),
        );
    let column_allocated_bytes = threads
        .values()
        .map(thread_column_allocated_bytes)
        .sum::<u64>();
    let page_allocated_bytes = threads
        .values()
        .map(thread_page_allocated_bytes)
        .sum::<u64>();
    let allocated_bytes = column_allocated_bytes
        .saturating_add(page_allocated_bytes)
        .saturating_add(catalog_allocated_bytes);
    CpuMonotonicTimelineStats {
        thread_count: threads.len() as u64,
        page_count,
        entry_count,
        begin_count,
        completed_scope_count,
        event_count,
        payload_bytes,
        uncompressed_payload_bytes,
        allocated_bytes,
        column_allocated_bytes,
        page_allocated_bytes,
        catalog_allocated_bytes,
        bytes_per_begin: payload_bytes
            .saturating_add(begin_count.saturating_sub(1))
            .checked_div(begin_count)
            .unwrap_or(0),
    }
}

fn thread_payload_bytes(timeline: &ThreadTimeline) -> u64 {
    timeline
        .pages
        .iter()
        .map(|page| {
            let columns = match &page.columns {
                PageColumns::Open { cycles, timer_ids } => {
                    cycles.len() * size_of::<u64>() + timer_ids.len() * size_of::<u32>()
                }
                PageColumns::Encoded {
                    cycles, timer_ids, ..
                } => cycles.len() + timer_ids.len(),
            };
            (columns
                + page.begin_bits.len() * size_of::<u64>()
                + page.metadata_bits.len() * size_of::<u64>()) as u64
        })
        .sum()
}

fn thread_column_allocated_bytes(timeline: &ThreadTimeline) -> u64 {
    timeline
        .pages
        .iter()
        .map(|page| {
            let columns = match &page.columns {
                PageColumns::Open { cycles, timer_ids } => {
                    cycles.capacity() * size_of::<u64>() + timer_ids.capacity() * size_of::<u32>()
                }
                PageColumns::Encoded {
                    cycles, timer_ids, ..
                } => cycles.capacity() + timer_ids.capacity(),
            };
            (columns
                + page.begin_bits.capacity() * size_of::<u64>()
                + page.metadata_bits.capacity() * size_of::<u64>()) as u64
        })
        .sum()
}

fn thread_page_allocated_bytes(timeline: &ThreadTimeline) -> u64 {
    let pages = timeline.pages.capacity() * size_of::<Page>()
        + timeline.stack.capacity() * size_of::<OpenScope>();
    let stacks = timeline
        .pages
        .iter()
        .map(|page| page.initial_stack.capacity() * size_of::<OpenScope>())
        .sum::<usize>();
    (pages + stacks) as u64
}

fn append_text(strings: &mut Vec<u8>, value: &str) -> StringRef {
    let offset = u32::try_from(strings.len()).expect("trace string arena is bounded below 4 GiB");
    let len = u32::try_from(value.len()).expect("individual trace strings are bounded below 4 GiB");
    strings.extend_from_slice(value.as_bytes());
    StringRef { offset, len }
}

fn text_at(strings: &[u8], reference: StringRef) -> Option<&str> {
    let start = reference.offset as usize;
    let end = start.checked_add(reference.len as usize)?;
    std::str::from_utf8(strings.get(start..end)?).ok()
}

fn append_varint(output: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        output.push((value as u8) | 0x80);
        value >>= 7;
    }
    output.push(value as u8);
}

fn read_varint(input: &[u8], cursor: &mut usize) -> Option<u64> {
    let mut value = 0_u64;
    for shift in (0..=63).step_by(7) {
        let byte = *input.get(*cursor)?;
        *cursor += 1;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// Signed deltas use the two's-complement difference so all u64 values
/// round-trip, including transitions across the ends of the counter range.
pub(crate) fn zigzag_delta(value: u64, previous: u64) -> u64 {
    let delta = value.wrapping_sub(previous) as i64;
    ((delta as u64) << 1) ^ ((delta >> 63) as u64)
}

pub(crate) fn apply_zigzag_delta(previous: u64, encoded: u64) -> u64 {
    let delta = (encoded >> 1) ^ 0_u64.wrapping_sub(encoded & 1);
    previous.wrapping_add(delta)
}

fn apply_cycle_delta(previous: u64, delta: u64, unsigned: bool) -> Option<u64> {
    if unsigned {
        previous.checked_add(delta)
    } else {
        Some(apply_zigzag_delta(previous, delta))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_nesting_keeps_checkpoint_storage_linear_and_queries_exact() {
        let depth = PAGE_ENTRIES * 6;
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(1, "nested");
        for cycle in 0..depth as u64 {
            builder.append_begin(2, cycle, CpuTimerRef::Spec(1));
        }
        for cycle in depth as u64..(depth * 2) as u64 {
            builder.append_end(2, cycle);
        }
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), None);
        let checkpoint_entries = index.threads[&2]
            .pages
            .iter()
            .map(|page| page.initial_stack.len())
            .sum::<usize>();
        assert!(checkpoint_entries <= index.stats().entry_count as usize * 2);
        assert_eq!(index.stats().completed_scope_count, depth as u64);
        let query = index
            .query(&CpuTimelineQuery {
                start_cycle: Some(depth as u64),
                end_cycle: Some(depth as u64 + 1),
                limit: Some(5),
                ..CpuTimelineQuery::default()
            })
            .unwrap();
        assert_eq!(query.interval_count, depth as u64);
        assert_eq!(query.intervals.len(), 5);
        assert!(query.truncated);
        assert_eq!(query.intervals[0].start_cycle, 0);
        assert_eq!(query.intervals[4].start_cycle, 4);
    }

    #[test]
    fn deferred_names_preserve_missing_catalog_entries_and_text_filters() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(1, "scope");
        builder.register_metadata(2, 1, Some("Frame 7"));
        for (index, timer) in [
            CpuTimerRef::Spec(99),
            CpuTimerRef::Metadata(2),
            CpuTimerRef::Metadata(3),
        ]
        .into_iter()
        .enumerate()
        {
            let start = index as u64 * 10;
            builder.append_begin(2, start, timer);
            builder.append_end(2, start + 5);
        }
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), None);
        let all = index.query(&CpuTimelineQuery::default()).unwrap();
        assert_eq!(all.interval_count, 3);
        assert_eq!(all.intervals[0].name, "#99");
        assert_eq!(all.intervals[2].name, format!("#{}", u32::MAX));
        for (search, expected) in [("FRAME 7", 1), ("#99", 1), ("absent", 0)] {
            let query = index
                .query(&CpuTimelineQuery {
                    search: Some(search.into()),
                    ..CpuTimelineQuery::default()
                })
                .unwrap();
            let timers = index
                .aggregate_timers(&CpuTimerStatsQuery {
                    search: Some(search.into()),
                    ..CpuTimerStatsQuery::default()
                })
                .unwrap();
            assert_eq!(query.interval_count, expected);
            assert_eq!(timers.interval_count, expected);
        }
    }

    #[test]
    fn nested_scopes_query_from_parallel_columns() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(1, "outer");
        builder.register_spec(2, "inner");
        builder.append_begin(2, 10, CpuTimerRef::Spec(1));
        builder.append_begin(2, 20, CpuTimerRef::Spec(2));
        builder.append_end(2, 30);
        builder.append_end(2, 40);
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), Some(10));
        let result = index
            .query(&CpuTimelineQuery {
                start_cycle: Some(15),
                end_cycle: Some(35),
                ..CpuTimelineQuery::default()
            })
            .unwrap();
        assert_eq!(result.interval_count, 2);
        assert_eq!(result.intervals[0].name, "outer");
        assert_eq!(result.intervals[0].end_cycle, 35);
        assert_eq!(result.intervals[1].name, "inner");
        assert_eq!(result.intervals[1].end_cycle, 30);
        assert_eq!(index.stats().payload_bytes, 21);
        assert_eq!(index.stats().uncompressed_payload_bytes, 56);
    }

    #[test]
    fn completed_pages_remain_queryable_after_finish() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(1, "scope");
        for scope in 0..=(PAGE_ENTRIES / 2) {
            let begin = (scope * 2) as u64;
            builder.append_begin(7, begin, CpuTimerRef::Spec(1));
            builder.append_end(7, begin + 1);
        }
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), None);
        assert_eq!(index.stats().entry_count, PAGE_ENTRIES as u64 + 2);
        let result = index
            .query(&CpuTimelineQuery {
                start_cycle: Some(PAGE_ENTRIES as u64 - 2),
                end_cycle: Some(PAGE_ENTRIES as u64 + 1),
                thread_id: Some(7),
                ..CpuTimelineQuery::default()
            })
            .unwrap();
        assert_eq!(result.interval_count, 2);
    }

    #[test]
    fn signed_varint_delta_round_trips_both_directions() {
        for (previous, value) in [(0, 10), (10, 10), (10, 3), (3, u32::MAX as u64)] {
            assert_eq!(
                apply_zigzag_delta(previous, zigzag_delta(value, previous)),
                value
            );
        }
    }

    #[test]
    fn bounded_query_keeps_earliest_scope_across_threads() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(1, "late");
        builder.register_spec(2, "early");
        builder.append_begin(10, 100, CpuTimerRef::Spec(1));
        builder.append_end(10, 110);
        builder.append_begin(2, 10, CpuTimerRef::Spec(2));
        builder.append_end(2, 20);
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), None);
        let result = index
            .query(&CpuTimelineQuery {
                limit: Some(1),
                ..CpuTimelineQuery::default()
            })
            .unwrap();
        assert_eq!(result.interval_count, 2);
        assert_eq!(result.intervals[0].name, "early");
        assert!(result.truncated);
    }

    #[test]
    fn timer_stats_clip_overlapping_scopes_to_the_selected_range() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(1, "outer");
        builder.register_spec(2, "inner");
        builder.append_begin(2, 10, CpuTimerRef::Spec(1));
        builder.append_begin(2, 20, CpuTimerRef::Spec(2));
        builder.append_end(2, 30);
        builder.append_end(2, 40);
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), Some(10));

        let result = index
            .aggregate_timers(&CpuTimerStatsQuery {
                start_cycle: Some(15),
                end_cycle: Some(35),
                ..CpuTimerStatsQuery::default()
            })
            .unwrap();

        assert_eq!(result.interval_count, 2);
        assert_eq!(result.distinct_timer_count, 2);
        assert!(!result.truncated);
        assert_eq!(result.timers[0].name, "outer");
        assert_eq!(result.timers[0].overlap_count, 1);
        assert_eq!(result.timers[0].begin_count, 0);
        assert_eq!(result.timers[0].clipped_inclusive_cycles, 20);
        assert_eq!(result.timers[1].name, "inner");
        assert_eq!(result.timers[1].begin_count, 1);
        assert_eq!(result.timers[1].clipped_inclusive_cycles, 10);
    }

    #[test]
    fn timer_stats_self_time_subtracts_clipped_direct_children() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(1, "outer");
        builder.register_spec(2, "inner");
        builder.register_spec(3, "leaf");
        // outer [10, 100) > inner [20, 60) > leaf [30, 40); inner [70, 80);
        // then outer [200, ...) > inner [210, ...) both still open.
        builder.append_begin(2, 10, CpuTimerRef::Spec(1));
        builder.append_begin(2, 20, CpuTimerRef::Spec(2));
        builder.append_begin(2, 30, CpuTimerRef::Spec(3));
        builder.append_end(2, 40);
        builder.append_end(2, 60);
        builder.append_begin(2, 70, CpuTimerRef::Spec(2));
        builder.append_end(2, 80);
        builder.append_end(2, 100);
        builder.append_begin(2, 200, CpuTimerRef::Spec(1));
        builder.append_begin(2, 210, CpuTimerRef::Spec(2));
        builder.append_end(2, 400);
        builder.append_end(2, 400);
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), Some(10));
        let stats = |start, end, search: Option<&str>| {
            let result = index
                .aggregate_timers(&CpuTimerStatsQuery {
                    start_cycle: Some(start),
                    end_cycle: Some(end),
                    search: search.map(str::to_owned),
                    ..CpuTimerStatsQuery::default()
                })
                .unwrap();
            let mut rows = result
                .timers
                .iter()
                .map(|row| {
                    (
                        row.name.clone(),
                        row.clipped_inclusive_cycles,
                        row.clipped_self_cycles,
                    )
                })
                .collect::<Vec<_>>();
            rows.sort();
            rows
        };
        assert_eq!(
            stats(0, 150, None),
            vec![
                ("inner".to_owned(), 50, 40),
                ("leaf".to_owned(), 10, 10),
                ("outer".to_owned(), 90, 40),
            ]
        );
        // Clipped to [35, 75): outer 40, inner 25 + 5, leaf 5.
        assert_eq!(
            stats(35, 75, None),
            vec![
                ("inner".to_owned(), 30, 25),
                ("leaf".to_owned(), 5, 5),
                ("outer".to_owned(), 40, 10),
            ]
        );
        // A search hides children from the rows, not from self time.
        assert_eq!(
            stats(0, 150, Some("outer")),
            vec![("outer".to_owned(), 90, 40)]
        );
        // Open scopes are clipped at the range end, children before parents.
        assert_eq!(
            stats(150, 300, None),
            vec![("inner".to_owned(), 90, 90), ("outer".to_owned(), 100, 10)]
        );
    }

    #[test]
    fn timer_stats_exclude_touching_boundaries_and_reject_empty_ranges() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(1, "work");
        for (begin, end) in [(0, 10), (10, 20), (20, 30)] {
            builder.append_begin(2, begin, CpuTimerRef::Spec(1));
            builder.append_end(2, end);
        }
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), Some(10));
        let result = index
            .aggregate_timers(&CpuTimerStatsQuery {
                start_cycle: Some(10),
                end_cycle: Some(20),
                ..CpuTimerStatsQuery::default()
            })
            .unwrap();
        assert_eq!(result.interval_count, 1);
        assert_eq!(result.timers[0].overlap_count, 1);
        assert_eq!(result.timers[0].begin_count, 1);
        assert_eq!(result.timers[0].clipped_inclusive_cycles, 10);
        assert!(matches!(
            index.aggregate_timers(&CpuTimerStatsQuery {
                start_cycle: Some(10),
                end_cycle: Some(10),
                ..CpuTimerStatsQuery::default()
            }),
            Err(TimelineIndexError::InvalidQuery(_))
        ));
    }

    #[test]
    fn timer_stats_bound_identities_after_applying_filters() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        for id in 0..=MAX_AGGREGATED_TIMER_IDENTITIES as u32 {
            builder.register_spec(id, if id == 0 { "selected" } else { "other" });
            builder.append_begin(2, u64::from(id) * 2, CpuTimerRef::Spec(id));
            builder.append_end(2, u64::from(id) * 2 + 1);
        }
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), None);
        assert!(matches!(
            index.aggregate_timers(&CpuTimerStatsQuery::default()),
            Err(TimelineIndexError::ResourceLimit(_))
        ));
        let result = index
            .aggregate_timers(&CpuTimerStatsQuery {
                search: Some("SELECTED".to_owned()),
                thread_id: Some(2),
                ..CpuTimerStatsQuery::default()
            })
            .unwrap();
        assert_eq!(result.interval_count, 1);
        assert_eq!(result.timers[0].name, "selected");
    }

    #[test]
    fn timer_grouping_combines_metadata_instances_without_losing_time() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(7, "Load object");
        let count = MAX_AGGREGATED_TIMER_IDENTITIES as u32 + 1;
        for id in 0..count {
            builder.register_metadata(id, 7, None);
            builder.append_begin(2, u64::from(id) * 2, CpuTimerRef::Metadata(id));
            builder.append_end(2, u64::from(id) * 2 + 1);
        }
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), Some(10));
        let result = index
            .aggregate_timers(&CpuTimerStatsQuery {
                group_by: crate::utrace_timer_stats::TimerGrouping::Timer,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(result.distinct_timer_count, 1);
        assert_eq!(result.timers[0].overlap_count, u64::from(count));
        assert_eq!(result.timers[0].clipped_inclusive_cycles, u64::from(count));
        assert_eq!(result.timers[0].metadata_id, None);
        assert!(!result.truncated);
    }

    #[test]
    fn overview_retains_late_visible_work_instead_of_only_the_first_events() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(1, "tiny");
        builder.register_spec(2, "late work");
        for cycle in 0..20 {
            builder.append_begin(2, cycle * 2, CpuTimerRef::Spec(1));
            builder.append_end(2, cycle * 2 + 1);
        }
        builder.append_begin(2, 100, CpuTimerRef::Spec(2));
        builder.append_end(2, 200);
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), Some(10));
        let query = CpuTimelineQuery {
            limit: Some(2),
            ..Default::default()
        };
        let exact = index.query(&query).unwrap();
        assert!(exact.intervals.iter().all(|row| row.name == "tiny"));
        let overview = index.query_overview(&query).unwrap();
        assert_eq!(overview.interval_count, 21);
        assert!(overview.truncated);
        assert_eq!(overview.intervals[1].name, "late work");
    }

    #[test]
    fn timer_stats_drop_unterminated_source_scopes() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(1, "open");
        builder.append_begin(2, 10, CpuTimerRef::Spec(1));
        builder.append_begin(3, 20, CpuTimerRef::Spec(1));
        builder.append_end(3, 30);
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), Some(10));
        assert_eq!(index.unterminated_scopes_dropped(), 1);
        let result = index
            .aggregate_timers(&CpuTimerStatsQuery::default())
            .unwrap();
        assert!(!result.truncated);
        assert!(!result.index.truncated);
        assert_eq!(result.timers[0].overlap_count, 1);
    }

    #[test]
    fn timer_stats_sort_before_bounding_response_rows() {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        builder.register_spec(1, "small");
        builder.register_spec(2, "large");
        builder.append_begin(2, 0, CpuTimerRef::Spec(1));
        builder.append_end(2, 2);
        builder.append_begin(2, 3, CpuTimerRef::Spec(2));
        builder.append_end(2, 20);
        let index = builder.finish(SourceIdentity::from_bytes(b"trace"), None);

        let result = index
            .aggregate_timers(&CpuTimerStatsQuery {
                limit: Some(1),
                ..CpuTimerStatsQuery::default()
            })
            .unwrap();

        assert_eq!(result.distinct_timer_count, 2);
        assert!(result.truncated);
        assert_eq!(result.timers.len(), 1);
        assert_eq!(result.timers[0].name, "large");
        assert_eq!(result.timers[0].clipped_inclusive_cycles, 17);
    }
}
