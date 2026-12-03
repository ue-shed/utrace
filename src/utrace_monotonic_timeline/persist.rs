//! Bridge between the in-memory monotonic timeline and the on-disk trace
//! index (`crate::utrace_index`).
//!
//! On-disk pages carry the same encoded page columns the browser session
//! keeps in memory, plus the scope each metadata timer on the page resolves
//! to. Reading a subset of pages back yields ordinary [`Page`] values, so
//! disk queries run the exact range query and timer aggregation code used in
//! memory over only the pages they loaded, without the metadata catalog.

use std::borrow::{Borrow, Cow};
use std::num::NonZeroU64;
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};
use uasset_parser::{ArchiveLimits, Reader};

use super::{
    Catalog, CpuMonotonicTimelineIndex, CpuTimerRef, MetadataCatalogRecord, OpenScope, Page,
    PageColumns, SpecCatalogRecord, StringRef, ThreadTimeline, TimelineView, append_varint,
    apply_cycle_delta, apply_zigzag_delta, read_varint, text_at, zigzag_delta,
};
use crate::utrace::{CpuTimelineQuery, CpuTimelineQueryResult};
use crate::utrace_index::CycleRange;
use crate::utrace_timeline::{CpuTimelineIndexInfo, TimelineIndexError};
use crate::utrace_timer_stats::{CpuTimerStatsQuery, CpuTimerStatsResult, TimerCorrections};

/// Version of the page body layout, stored in every page.
pub(crate) const PAGE_FORMAT_VERSION: u8 = 3;
/// Upper bound on entries in one stored page. Pages normally hold 8192
/// entries (or a small multiple when merged); deep stacks can extend a page
/// to at least its checkpoint depth.
pub(crate) const MAX_PAGE_ENTRIES: u32 = 1 << 22;
/// Upper bound on the open stack saved at the start of one page.
pub(crate) const MAX_PAGE_STACK_DEPTH: u32 = 1 << 20;
/// Spec id of a metadata timer whose metadata record is missing.
pub(crate) const UNRESOLVED_SPEC: u32 = u32::MAX;

/// Errors from decoding one stored page body.
#[derive(Debug)]
pub(crate) struct PageDecodeError(pub(crate) String);

impl From<uasset_parser::ArchiveError> for PageDecodeError {
    fn from(error: uasset_parser::ArchiveError) -> Self {
        Self(error.to_string())
    }
}

/// Read-only view of a finished in-memory timeline for the index writer.
pub(crate) struct TimelineExport<'a> {
    index: &'a CpuMonotonicTimelineIndex,
}

/// One thread's pages, exported in page order.
pub(crate) struct ThreadExport<'a> {
    pub(crate) thread_id: u16,
    pub(crate) pages: &'a [Page],
}

/// Summary of one page needed by the directory.
pub(crate) struct PageFacts {
    pub(crate) begin_cycle: u64,
    pub(crate) end_cycle: u64,
    pub(crate) entry_count: u32,
    pub(crate) begin_count: u32,
    pub(crate) stack_depth: u32,
}

impl CpuMonotonicTimelineIndex {
    pub(crate) fn export(&self) -> TimelineExport<'_> {
        TimelineExport { index: self }
    }
}

impl<'a> TimelineExport<'a> {
    pub(crate) fn info(&self) -> &'a CpuTimelineIndexInfo {
        &self.index.info
    }

    /// `(id, name)` sorted by id.
    pub(crate) fn specs(&self) -> impl Iterator<Item = (u32, &'a str)> + 'a {
        let strings = &self.index.strings;
        self.index
            .specs
            .iter()
            .map(move |spec| (spec.id, text_at(strings, spec.name).unwrap_or_default()))
    }

    /// `(id, spec id, rendered name)` sorted by id.
    pub(crate) fn metadata(&self) -> impl Iterator<Item = (u32, u32, Option<&'a str>)> + 'a {
        let strings = &self.index.strings;
        self.index.metadata.iter().map(move |metadata| {
            (
                metadata.id,
                metadata.spec_id,
                metadata
                    .rendered_name
                    .and_then(|name| text_at(strings, name)),
            )
        })
    }

    /// Threads sorted by id.
    pub(crate) fn threads(&self) -> Vec<ThreadExport<'a>> {
        let mut threads = self
            .index
            .threads
            .iter()
            .map(|(&thread_id, timeline)| ThreadExport {
                thread_id,
                pages: &timeline.pages,
            })
            .collect::<Vec<_>>();
        threads.sort_unstable_by_key(|thread| thread.thread_id);
        threads
    }

    #[cfg(test)]
    /// Resolve a timer to the spec id its catalog record names. Unresolved
    /// metadata maps to [`UNRESOLVED_SPEC`], matching in-memory query output.
    pub(crate) fn resolve_spec(&self, timer: CpuTimerRef) -> u32 {
        match timer {
            CpuTimerRef::Spec(id) => id,
            CpuTimerRef::Metadata(id) => self
                .index
                .metadata
                .binary_search_by_key(&id, |row| row.id)
                .map_or(UNRESOLVED_SPEC, |index| self.index.metadata[index].spec_id),
        }
    }
}

/// Whether [`prepare_pages`] still decides which scopes the windows keep.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WindowEntries {
    /// Keep only scopes that overlap a window, and their ancestors.
    Filter,
    /// The pages hold only kept scopes already: [`reduce_pages`] chose them
    /// on source cycles. Windows only place page splits.
    Retained,
}

/// Repage one thread without merging across window edges or large idle jumps.
/// A kept scope's original enter and leave stay in stream order, with a
/// checkpoint of the retained live stack at every new page.
pub(crate) fn prepare_pages<'a>(
    pages: &'a [Page],
    factor: usize,
    windows: &[CycleRange],
    entries: WindowEntries,
    cycle_frequency: Option<u64>,
) -> Vec<Cow<'a, Page>> {
    // Shorter idle periods are common on worker threads in full captures.
    let gap = cycle_frequency
        .filter(|&frequency| frequency > 0)
        .map(|frequency| frequency.saturating_add(frequency / 2));
    let retained = (!windows.is_empty() && entries == WindowEntries::Filter)
        .then(|| retained_entries(pages, windows));
    let mut result = Vec::new();
    let mut stack = Vec::new();
    let factor = factor.max(1);
    for (chunk_index, chunk) in pages.chunks(factor).enumerate() {
        if retained.is_none() {
            if let [page] = chunk
                && windows.is_empty()
                && gap.is_none_or(|gap| !has_gap(page, gap))
            {
                result.push(Cow::Borrowed(page));
                continue;
            }
            stack.clear();
            stack.extend_from_slice(&chunk[0].initial_stack);
        }
        let mut current: Option<Page> = None;
        let mut previous = None;
        for (index, page) in chunk.iter().enumerate() {
            let keep = retained
                .as_ref()
                .map(|flags| &flags[chunk_index * factor + index]);
            page.for_each_entry(|entry, cycle, timer| {
                if keep.is_some_and(|bits| bits[entry / 64] & (1 << (entry % 64)) == 0) {
                    return true;
                }
                let next = windows.partition_point(|window| window.end_cycle <= cycle);
                let region = 2 * next
                    + usize::from(
                        windows
                            .get(next)
                            .is_some_and(|window| window.start_cycle <= cycle),
                    );
                let should_split = previous.is_some_and(|(last_cycle, last_region)| {
                    last_region != region
                        || gap.is_some_and(|gap| cycle.saturating_sub(last_cycle) >= gap)
                });
                if should_split
                    && current
                        .as_ref()
                        .is_some_and(|page| page.entry_count() >= stack.len())
                {
                    finish_page(&mut current, &mut result);
                }
                previous = Some((cycle, region));
                let page = current.get_or_insert_with(|| Page::new(cycle, &stack));
                match timer {
                    Some(timer) => {
                        page.append_begin(cycle, timer);
                        stack.push(OpenScope {
                            start_cycle: cycle,
                            timer,
                        });
                    }
                    None => {
                        page.append_end(cycle);
                        stack.pop();
                    }
                }
                true
            });
        }
        finish_page(&mut current, &mut result);
    }
    result
}

/// Lossy detail reduction applied to every thread before paging.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Reduction {
    /// Terminated scopes shorter than this (original cycles) are dropped.
    pub(crate) min_cycles: Option<NonZeroU64>,
    /// Every kept cycle is floored to a multiple of this; 1 keeps cycles exact.
    pub(crate) quantum: NonZeroU64,
}

impl Reduction {
    pub(crate) fn is_exact(self) -> bool {
        self.min_cycles.is_none() && self.quantum.get() == 1
    }

    pub(crate) fn quantize(self, cycle: u64) -> u64 {
        cycle - cycle % self.quantum
    }
}

/// Count and summed original duration of dropped scopes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ElidedScopes {
    pub(crate) count: u64,
    pub(crate) total_cycles: u64,
}

impl ElidedScopes {
    pub(crate) fn add(&mut self, count: u64, total_cycles: u64) {
        self.count = self.count.saturating_add(count);
        self.total_cycles = self.total_cycles.saturating_add(total_cycles);
    }
}

/// One thread after [`reduce_pages`].
pub(crate) struct ReducedThread {
    /// Encoded pages holding only the kept entries, at reduced resolution.
    pub(crate) pages: Vec<Page>,
    /// Scopes still open after the last entry, at reduced resolution.
    open: Vec<OpenScope>,
    pub(crate) begin_count: u64,
    pub(crate) completed_scope_count: u64,
    /// Dropped scopes per timer. With kept windows, only dropped scopes that
    /// overlap a window (on original cycles) are counted.
    pub(crate) elided: FxHashMap<CpuTimerRef, ElidedScopes>,
    /// One bit per source entry (per source page), set for both entries of
    /// every dropped scope; `None` without a minimum duration.
    pub(crate) dropped: Option<Vec<Vec<u64>>>,
}

/// Rebuild one thread's pages without the scopes `reduction` drops and with
/// every kept cycle quantized. A scope is dropped iff it ended and lasted
/// less than the minimum on its original cycles; both its entries go, so the
/// remaining stream stays balanced. With kept windows, scopes that overlap
/// no window on their original cycles go too (pass the result to
/// [`prepare_pages`] with [`WindowEntries::Retained`]), so rounding never
/// moves a scope into or out of a window. Stream order is unchanged; new
/// pages follow the normal page-size rule with quantized stack checkpoints.
pub(crate) fn reduce_pages(
    pages: &[Page],
    reduction: Reduction,
    windows: &[CycleRange],
) -> ReducedThread {
    let mut elided = FxHashMap::<CpuTimerRef, ElidedScopes>::default();
    let dropped = reduction.min_cycles.map(|min| {
        #[derive(Clone, Copy)]
        struct Begin {
            page: usize,
            entry: usize,
            cycle: u64,
            timer: CpuTimerRef,
        }
        let mut dropped = pages
            .iter()
            .map(|page| vec![0_u64; page.entry_count().div_ceil(64)])
            .collect::<Vec<_>>();
        let mut stack: Vec<Begin> = Vec::new();
        for (index, page) in pages.iter().enumerate() {
            page.for_each_entry(|entry, cycle, timer| {
                if let Some(timer) = timer {
                    stack.push(Begin {
                        page: index,
                        entry,
                        cycle,
                        timer,
                    });
                } else if let Some(begin) = stack.pop() {
                    let duration = cycle.saturating_sub(begin.cycle);
                    if duration < min.get() {
                        dropped[begin.page][begin.entry / 64] |= 1 << (begin.entry % 64);
                        dropped[index][entry / 64] |= 1 << (entry % 64);
                        if windows.is_empty()
                            || CycleRange::any_overlap(windows, begin.cycle, cycle)
                        {
                            elided.entry(begin.timer).or_default().add(1, duration);
                        }
                    }
                }
                true
            });
        }
        dropped
    });
    let quantize = |open: &OpenScope| OpenScope {
        start_cycle: reduction.quantize(open.start_cycle),
        timer: open.timer,
    };
    let mut stack = pages
        .first()
        .map(|page| page.initial_stack.iter().map(quantize).collect::<Vec<_>>())
        .unwrap_or_default();
    let retained = (!windows.is_empty()).then(|| retained_entries(pages, windows));
    let mut result: Vec<Page> = Vec::new();
    let mut begin_count = 0_u64;
    let mut completed_scope_count = 0_u64;
    for (index, page) in pages.iter().enumerate() {
        let dropped = dropped.as_ref().map(|flags| &flags[index]);
        let retained = retained.as_ref().map(|flags| &flags[index]);
        page.for_each_entry(|entry, cycle, timer| {
            if dropped.is_some_and(|bits| bits[entry / 64] & (1 << (entry % 64)) != 0)
                || retained.is_some_and(|bits| bits[entry / 64] & (1 << (entry % 64)) == 0)
            {
                return true;
            }
            let cycle = reduction.quantize(cycle);
            if result.last().is_none_or(Page::is_full) {
                if let Some(last) = result.last_mut() {
                    last.encode();
                }
                result.push(Page::new(cycle, &stack));
            }
            let page = result.last_mut().expect("reduced page was appended");
            match timer {
                Some(timer) => {
                    page.append_begin(cycle, timer);
                    stack.push(OpenScope {
                        start_cycle: cycle,
                        timer,
                    });
                    begin_count += 1;
                }
                None => {
                    page.append_end(cycle);
                    if stack.pop().is_some() {
                        completed_scope_count += 1;
                    }
                }
            }
            true
        });
    }
    if let Some(last) = result.last_mut() {
        last.encode();
    }
    ReducedThread {
        pages: result,
        open: stack,
        begin_count,
        completed_scope_count,
        elided,
        dropped,
    }
}

/// Dropped scopes of one timer attributed to one stored page.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DroppedTotals {
    pub(crate) count: u64,
    /// Summed exact durations.
    pub(crate) inclusive_cycles: u64,
    /// Summed exact durations minus their direct children's (all dropped too).
    pub(crate) self_cycles: u64,
}

impl DroppedTotals {
    fn add(&mut self, inclusive: u64, self_cycles: u64) {
        self.count = self.count.saturating_add(1);
        self.inclusive_cycles = self.inclusive_cycles.saturating_add(inclusive);
        self.self_cycles = self.self_cycles.saturating_add(self_cycles);
    }
}

/// What a lossy build dropped around one stored page, keyed by spec id and
/// sorted by it. `dropped` lists dropped scopes whose begin is attributed to
/// the page. `hidden` lists, per spec of the nearest kept enclosing scope,
/// the exact time of its directly dropped children that the stored pages
/// show as that scope's self time. Dropped scopes with no kept enclosing
/// scope add to no `hidden` entry.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ElisionSummary {
    pub(crate) dropped: Vec<(u32, DroppedTotals)>,
    pub(crate) hidden: Vec<(u32, u64)>,
}

impl ElisionSummary {
    pub(crate) fn is_empty(&self) -> bool {
        self.dropped.is_empty() && self.hidden.is_empty()
    }
}

/// Summaries of the scopes `reduce_pages` dropped from one thread, one per
/// page in `stored` (the thread's final pages after `prepare_pages`).
///
/// Walks the source stream again with the drop flags. Each counted dropped
/// scope (every one, or with kept windows those overlapping a window, as for
/// the elided totals) is attributed by its quantized begin cycle to the last
/// stored page beginning at or before it, or to the next page when it falls
/// in a gap after that page's end; scopes before the first page go to the
/// first. Attribution uses only the final page spans, so it is the same for
/// any page merge factor, gap split and window cut. A thread with no stored
/// page keeps no summary. Dropped scopes ending at or before `range_start`,
/// where every whole-capture range starts (zero-length scopes at the
/// capture's first cycle), are left out: exact range statistics never count
/// them there.
pub(crate) fn elision_summaries<P: Borrow<Page>>(
    pages: &[Page],
    dropped: &[Vec<u64>],
    stored: &[P],
    reduction: Reduction,
    windows: &[CycleRange],
    range_start: u64,
    resolve: impl Fn(CpuTimerRef) -> u32,
) -> Vec<ElisionSummary> {
    #[derive(Clone, Copy)]
    struct Frame {
        timer: CpuTimerRef,
        begin: u64,
        dropped: bool,
        /// Time of direct children, tracked for dropped frames only.
        children: u64,
    }
    let spans = stored
        .iter()
        .map(|page| (page.borrow().begin_cycle, page.borrow().end_cycle))
        .collect::<Vec<_>>();
    if spans.is_empty() {
        return Vec::new();
    }
    let mut dropped_totals = FxHashMap::<(u32, u32), DroppedTotals>::default();
    let mut hidden = FxHashMap::<(u32, u32), u64>::default();
    let mut stack = pages
        .first()
        .map(|page| {
            page.initial_stack
                .iter()
                .map(|open| Frame {
                    timer: open.timer,
                    begin: open.start_cycle,
                    dropped: false,
                    children: 0,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut cursor = 0_usize;
    let mut attribute = |cycle: u64| -> u32 {
        let cycle = reduction.quantize(cycle);
        while spans.get(cursor + 1).is_some_and(|next| next.0 <= cycle) {
            cursor += 1;
        }
        let page = if cycle > spans[cursor].1 && cursor + 1 < spans.len() {
            cursor + 1
        } else {
            cursor
        };
        page as u32
    };
    for (index, page) in pages.iter().enumerate() {
        let bits = &dropped[index];
        page.for_each_entry(|entry, cycle, timer| {
            if let Some(timer) = timer {
                stack.push(Frame {
                    timer,
                    begin: cycle,
                    dropped: bits[entry / 64] & (1 << (entry % 64)) != 0,
                    children: 0,
                });
                return true;
            }
            let Some(frame) = stack.pop() else {
                return true;
            };
            if !frame.dropped {
                return true;
            }
            let duration = cycle.saturating_sub(frame.begin);
            let counted = cycle > range_start
                && (windows.is_empty() || CycleRange::any_overlap(windows, frame.begin, cycle));
            let page = counted.then(|| attribute(frame.begin));
            if let Some(page) = page {
                dropped_totals
                    .entry((page, resolve(frame.timer)))
                    .or_default()
                    .add(duration, duration.saturating_sub(frame.children));
            }
            match stack.last_mut() {
                Some(parent) if parent.dropped => {
                    parent.children = parent.children.saturating_add(duration);
                }
                Some(parent) => {
                    if let Some(page) = page {
                        let entry = hidden.entry((page, resolve(parent.timer))).or_default();
                        *entry = entry.saturating_add(duration);
                    }
                }
                None => {}
            }
            true
        });
    }
    let mut summaries = vec![ElisionSummary::default(); spans.len()];
    for ((page, spec), totals) in dropped_totals {
        summaries[page as usize].dropped.push((spec, totals));
    }
    for ((page, spec), cycles) in hidden {
        summaries[page as usize].hidden.push((spec, cycles));
    }
    for summary in &mut summaries {
        summary.dropped.sort_unstable_by_key(|(spec, _)| *spec);
        summary.hidden.sort_unstable_by_key(|(spec, _)| *spec);
    }
    summaries
}

impl CpuMonotonicTimelineIndex {
    /// The same timeline after [`reduce_pages`] on every thread with the
    /// build's kept windows, for comparing a lossy index with in-memory
    /// queries. `info` keeps describing the source (as the index manifest
    /// does), except that its begin cycle is quantized like every stored
    /// cycle; `stats` describe what is kept.
    pub(crate) fn reduced(&self, reduction: Reduction, windows: &[CycleRange]) -> Self {
        let mut threads = FxHashMap::default();
        let mut begin_count = 0_u64;
        for (&thread_id, timeline) in &self.threads {
            let reduced = reduce_pages(&timeline.pages, reduction, windows);
            begin_count += reduced.begin_count;
            threads.insert(
                thread_id,
                ThreadTimeline {
                    pages: reduced.pages,
                    stack: reduced.open,
                    open_entry_locs: Vec::new(),
                    completed_scope_count: reduced.completed_scope_count,
                },
            );
        }
        let mut info = self.info.clone();
        info.begin_cycle = info.begin_cycle.map(|cycle| reduction.quantize(cycle));
        let stats = super::timeline_stats(
            &threads,
            begin_count,
            self.stats.event_count,
            self.stats.catalog_allocated_bytes,
        );
        Self {
            info,
            stats,
            unterminated_scopes_dropped: self.unterminated_scopes_dropped,
            thread_unterminated_dropped: self.thread_unterminated_dropped.clone(),
            specs: self.specs.clone(),
            metadata: self.metadata.clone(),
            strings: self.strings.clone(),
            threads,
        }
    }
}

fn finish_page(page: &mut Option<Page>, result: &mut Vec<Cow<'_, Page>>) {
    if let Some(mut page) = page.take() {
        page.encode();
        result.push(Cow::Owned(page));
    }
}

fn has_gap(page: &Page, gap: u64) -> bool {
    // Unsigned deltas bound every forward jump by the page's span.
    if matches!(
        page.columns,
        PageColumns::Encoded {
            unsigned_cycles: true,
            ..
        }
    ) && page.end_cycle - page.begin_cycle < gap
    {
        return false;
    }
    let mut last = page.begin_cycle;
    let mut found = false;
    page.for_each_entry(|_, cycle, _| {
        found = cycle.saturating_sub(last) >= gap;
        last = cycle;
        !found
    });
    found
}

/// Mark both endpoints of overlapping scopes in the original entry stream.
/// An unfinished scope can remain live in any window after its begin.
fn retained_entries(pages: &[Page], windows: &[CycleRange]) -> Vec<Vec<u64>> {
    #[derive(Clone, Copy)]
    struct Begin {
        page: usize,
        entry: usize,
        cycle: u64,
        kept_child: bool,
    }
    let mut retained = pages
        .iter()
        .map(|page| vec![0; page.entry_count().div_ceil(64)])
        .collect::<Vec<_>>();
    let mut stack: Vec<Begin> = Vec::new();
    let mark = |flags: &mut [Vec<u64>], page: usize, entry: usize| {
        flags[page][entry / 64] |= 1 << (entry % 64);
    };
    for (index, page) in pages.iter().enumerate() {
        page.for_each_entry(|entry, cycle, timer| {
            if timer.is_some() {
                stack.push(Begin {
                    page: index,
                    entry,
                    cycle,
                    kept_child: false,
                });
            } else if let Some(begin) = stack.pop()
                && (begin.kept_child || CycleRange::any_overlap(windows, begin.cycle, cycle))
            {
                mark(&mut retained, begin.page, begin.entry);
                mark(&mut retained, index, entry);
                if let Some(parent) = stack.last_mut() {
                    parent.kept_child = true;
                }
            }
            true
        });
    }
    let mut kept_child = false;
    for begin in stack.into_iter().rev() {
        if kept_child
            || begin.kept_child
            || windows
                .last()
                .is_some_and(|window| begin.cycle < window.end_cycle)
        {
            mark(&mut retained, begin.page, begin.entry);
            kept_child = true;
        }
    }
    retained
}

/// Facts the directory stores about a page.
pub(crate) fn page_facts(page: &Page) -> Result<PageFacts, PageDecodeError> {
    let entry_count = u32::try_from(page.entry_count())
        .ok()
        .filter(|count| *count <= MAX_PAGE_ENTRIES)
        .ok_or_else(|| PageDecodeError("page entry count exceeds the format limit".into()))?;
    let stack_depth = u32::try_from(page.initial_stack.len())
        .ok()
        .filter(|depth| *depth <= MAX_PAGE_STACK_DEPTH)
        .ok_or_else(|| PageDecodeError("page stack depth exceeds the format limit".into()))?;
    Ok(PageFacts {
        begin_cycle: page.begin_cycle,
        end_cycle: page.end_cycle,
        entry_count,
        begin_count: begin_count(page),
        stack_depth,
    })
}

/// Timers open at the page start (`false`) followed by every timer begun in
/// it (`true`).
pub(crate) fn for_each_page_timer(page: &Page, mut visit: impl FnMut(CpuTimerRef, bool)) {
    for open in &page.initial_stack {
        visit(open.timer, false);
    }
    for_each_begin_timer(page, |timer| visit(timer, true));
}

fn for_each_begin_timer(page: &Page, mut visit: impl FnMut(CpuTimerRef)) {
    match &page.columns {
        PageColumns::Open { timer_ids, .. } => {
            for (index, &id) in timer_ids.iter().enumerate() {
                visit(page.timer_ref(index, id));
            }
        }
        PageColumns::Encoded { timer_ids, .. } => {
            let mut cursor = 0;
            let mut id = 0;
            let mut index = 0;
            while let Some(delta) = read_varint(timer_ids, &mut cursor) {
                id = apply_zigzag_delta(id, delta);
                visit(page.timer_ref(index, id as u32));
                index += 1;
            }
        }
    }
}

fn begin_count(page: &Page) -> u32 {
    page.begin_bits.iter().map(|word| word.count_ones()).sum()
}

/// Serialize a page body (layout version [`PAGE_FORMAT_VERSION`]). Begin
/// and end cycles live in the directory. Every metadata timer on the page,
/// open at its start or begun in it, is stored with the spec it resolves to.
///
/// With `quantum > 1` every cycle on the page is a multiple of it and the
/// cycle column stores deltas divided by it. A quantum of 1 stores the
/// in-memory column unchanged.
pub(crate) fn encode_page_body(
    page: &Page,
    quantum: NonZeroU64,
    resolve: impl Fn(CpuTimerRef) -> u32,
    out: &mut Vec<u8>,
) -> Result<(), PageDecodeError> {
    let encoded;
    let page = if matches!(page.columns, PageColumns::Encoded { .. }) {
        page
    } else {
        let mut copy = page.clone();
        copy.encode();
        encoded = copy;
        &encoded
    };
    let PageColumns::Encoded {
        entry_count,
        unsigned_cycles,
        cycles,
        ..
    } = &page.columns
    else {
        unreachable!("page columns were encoded above");
    };
    let scaled;
    let cycles = if quantum.get() == 1 {
        cycles.as_slice()
    } else {
        scaled = scale_cycles(page, *unsigned_cycles, quantum)?;
        scaled.as_slice()
    };
    let mut dictionary = FxHashMap::default();
    let mut palette = Vec::new();
    let mut indices = Vec::with_capacity(begin_count(page) as usize);
    let mut metadata_ids = FxHashSet::default();
    for_each_page_timer(page, |timer, began| {
        let id = match timer {
            CpuTimerRef::Metadata(id) => {
                metadata_ids.insert(id);
                id
            }
            CpuTimerRef::Spec(id) => id,
        };
        if began {
            let index = *dictionary.entry(id).or_insert_with(|| {
                let index = palette.len();
                palette.push(id);
                index
            });
            indices.push(index);
        }
    });
    let mut metadata_ids = metadata_ids.into_iter().collect::<Vec<_>>();
    metadata_ids.sort_unstable();
    let u32_of = |value: usize| u32::try_from(value).expect("page sizes are bounded by facts");
    out.push(PAGE_FORMAT_VERSION);
    out.extend_from_slice(&u32_of(*entry_count).to_le_bytes());
    out.extend_from_slice(&u32_of(indices.len()).to_le_bytes());
    out.extend_from_slice(&u32_of(page.initial_stack.len()).to_le_bytes());
    out.extend_from_slice(&u32_of(cycles.len()).to_le_bytes());
    out.extend_from_slice(&u32_of(palette.len()).to_le_bytes());
    out.extend_from_slice(&u32_of(metadata_ids.len()).to_le_bytes());
    out.push(
        if *unsigned_cycles { UNSIGNED_CYCLES } else { 0 }
            | if metadata_ids.is_empty() {
                0
            } else {
                HAS_METADATA
            },
    );
    let mut previous = 0_u64;
    for open in &page.initial_stack {
        append_varint(out, zigzag_delta(open.start_cycle, previous));
        previous = open.start_cycle;
        append_varint(out, timer_tag(open.timer));
    }
    let mut previous = 0_u32;
    for &id in &metadata_ids {
        append_varint(out, u64::from(id - previous));
        previous = id;
        append_varint(out, u64::from(resolve(CpuTimerRef::Metadata(id))));
    }
    for word in &page.begin_bits {
        out.extend_from_slice(&word.to_le_bytes());
    }
    if !metadata_ids.is_empty() {
        for word in &page.metadata_bits {
            out.extend_from_slice(&word.to_le_bytes());
        }
    }
    out.extend_from_slice(cycles);
    let small_palette = palette.len() <= 256;
    for id in palette {
        append_varint(out, u64::from(id));
    }
    if small_palette {
        out.extend(indices.into_iter().map(|index| index as u8));
    } else {
        for index in indices {
            append_varint(out, index as u64);
        }
    }
    Ok(())
}

/// The cycle column with every delta divided by `quantum`: unsigned pages
/// store `(cycle - previous) / q`, others the zigzag delta of `cycle / q`.
fn scale_cycles(
    page: &Page,
    unsigned_cycles: bool,
    quantum: NonZeroU64,
) -> Result<Vec<u8>, PageDecodeError> {
    let quantum = quantum.get();
    if !page.begin_cycle.is_multiple_of(quantum) {
        return Err(PageDecodeError(
            "page begin cycle is not a multiple of the cycle quantum".into(),
        ));
    }
    let mut out = Vec::with_capacity(page.entry_count());
    let mut previous = page.begin_cycle;
    let mut aligned = true;
    page.for_each_entry(|entry, cycle, _| {
        if entry == 0 {
            return true;
        }
        if !cycle.is_multiple_of(quantum) {
            aligned = false;
            return false;
        }
        append_varint(
            &mut out,
            if unsigned_cycles {
                (cycle - previous) / quantum
            } else {
                zigzag_delta(cycle / quantum, previous / quantum)
            },
        );
        previous = cycle;
        true
    });
    if !aligned {
        return Err(PageDecodeError(
            "page cycle is not a multiple of the cycle quantum".into(),
        ));
    }
    Ok(out)
}

/// A page read back from disk with the metadata it resolves.
pub(crate) struct DiskPage {
    pub(crate) page: Arc<Page>,
    /// `(metadata id, spec id)` for every metadata timer on the page.
    pub(crate) metadata: Vec<(u32, u32)>,
}

impl DiskPage {
    pub(crate) fn heap_bytes(&self) -> usize {
        let page = &self.page;
        let columns = match &page.columns {
            PageColumns::Open { cycles, timer_ids } => {
                cycles.capacity() * size_of::<u64>() + timer_ids.capacity() * size_of::<u32>()
            }
            PageColumns::Encoded {
                cycles, timer_ids, ..
            } => cycles.capacity() + timer_ids.capacity(),
        };
        columns
            + size_of::<Page>()
            + 2 * size_of::<usize>()
            + (page.begin_bits.capacity() + page.metadata_bits.capacity()) * size_of::<u64>()
            + page.initial_stack.capacity() * size_of::<OpenScope>()
            + self.metadata.capacity() * size_of::<(u32, u32)>()
    }
}

const PAGE_HEADER_BYTES: usize = 26;
const UNSIGNED_CYCLES: u8 = 1;
const HAS_METADATA: u8 = 2;

/// Decode a page body. Every count is validated against the format limits
/// and the remaining body bytes before allocating. `quantum` is the
/// manifest's cycle quantum (1 when cycles are exact); the decoded page holds
/// absolute cycle deltas either way.
pub(crate) fn decode_page_body(
    body: &[u8],
    begin_cycle: u64,
    end_cycle: u64,
    quantum: NonZeroU64,
) -> Result<DiskPage, PageDecodeError> {
    let quantum = quantum.get();
    if !begin_cycle.is_multiple_of(quantum) {
        return Err(PageDecodeError(
            "page begin cycle is not a multiple of the cycle quantum".into(),
        ));
    }
    let limits = ArchiveLimits {
        max_array_elements: MAX_PAGE_ENTRIES as usize,
        max_string_code_units: 0,
        max_allocation_bytes: body.len().max(PAGE_HEADER_BYTES) * 16,
    };
    let mut reader = Reader::with_limits(body, limits);
    let version = reader.read_u8("Page.Version")?;
    if version != PAGE_FORMAT_VERSION {
        return Err(PageDecodeError(format!(
            "page layout version {version} is not supported"
        )));
    }
    let entry_count = reader.read_u32("Page.EntryCount")?;
    let begin_count = reader.read_u32("Page.BeginCount")?;
    let stack_depth = reader.read_u32("Page.StackDepth")?;
    let cycles_len = reader.read_u32("Page.CyclesLen")? as usize;
    let palette_count = reader.read_u32("Page.PaletteCount")?;
    let pair_count = reader.read_u32("Page.MetadataCount")?;
    let flags = reader.read_u8("Page.Flags")?;
    let unsigned_cycles = flags & UNSIGNED_CYCLES != 0;
    let has_metadata = flags & HAS_METADATA != 0;
    if flags & !(UNSIGNED_CYCLES | HAS_METADATA) != 0
        || has_metadata != (pair_count != 0)
        || palette_count > begin_count
        || (palette_count == 0) != (begin_count == 0)
        || entry_count == 0
        || cycles_len < (entry_count as usize - 1)
        || entry_count > MAX_PAGE_ENTRIES
        || begin_count > entry_count
        || stack_depth > MAX_PAGE_STACK_DEPTH
        || pair_count > begin_count.saturating_add(stack_depth)
    {
        return Err(PageDecodeError(
            "page counts exceed the format limits".into(),
        ));
    }
    // Each stack entry and metadata pair needs at least two varint bytes.
    let stack_capacity =
        reader.checked_vec_capacity::<OpenScope>(stack_depth as usize, 2, "Page.Stack")?;
    let mut initial_stack = Vec::with_capacity(stack_capacity);
    let mut previous = 0_u64;
    for _ in 0..stack_depth {
        let start_cycle = apply_zigzag_delta(previous, read_reader_varint(&mut reader)?);
        previous = start_cycle;
        let timer = timer_from_tag(read_reader_varint(&mut reader)?)?;
        initial_stack.push(OpenScope { start_cycle, timer });
    }
    let pair_capacity =
        reader.checked_vec_capacity::<(u32, u32)>(pair_count as usize, 2, "Page.Metadata")?;
    let mut metadata = Vec::with_capacity(pair_capacity);
    let mut previous = 0_u32;
    for _ in 0..pair_count {
        let id = u32::try_from(read_reader_varint(&mut reader)?)
            .ok()
            .and_then(|delta| previous.checked_add(delta))
            .ok_or_else(|| PageDecodeError("page metadata id overflows".into()))?;
        let spec = u32::try_from(read_reader_varint(&mut reader)?)
            .map_err(|_| PageDecodeError("page metadata spec overflows".into()))?;
        if !metadata.is_empty() && id <= previous {
            return Err(PageDecodeError("page metadata ids are not sorted".into()));
        }
        previous = id;
        metadata.push((id, spec));
    }
    let metadata_has = |id| metadata.binary_search_by_key(&id, |&(id, _)| id).is_ok();
    if initial_stack.iter().any(|open| match open.timer {
        CpuTimerRef::Metadata(id) => !metadata_has(id),
        CpuTimerRef::Spec(_) => false,
    }) {
        return Err(PageDecodeError("page stack metadata is missing".into()));
    }
    let begin_words = (entry_count as usize).div_ceil(64);
    let begin_bits = read_words(&mut reader, begin_words, "Page.BeginBits")?;
    if !padding_is_zero(&begin_bits, entry_count)
        || begin_bits.iter().map(|word| word.count_ones()).sum::<u32>() != begin_count
    {
        return Err(PageDecodeError(
            "page begin bitmap disagrees with its begin count".into(),
        ));
    }
    let metadata_bits = if has_metadata {
        let words = (begin_count as usize).div_ceil(64);
        let bits = read_words(&mut reader, words, "Page.MetadataBits")?;
        if !padding_is_zero(&bits, begin_count) {
            return Err(PageDecodeError(
                "page metadata bitmap has nonzero padding".into(),
            ));
        }
        bits
    } else {
        Vec::new()
    };
    let cycles = reader.read_bytes(cycles_len, "Page.Cycles")?;
    let mut cycle = begin_cycle;
    let mut max_cycle = begin_cycle;
    let mut cursor = 0;
    // Quantized pages store scaled deltas; the in-memory column always holds
    // absolute deltas. It starts at the validated stored length and grows to
    // at most one u64 varint per already-bounded entry.
    let mut absolute = (quantum != 1).then(|| Vec::with_capacity(cycles.len()));
    for _ in 1..entry_count {
        let delta = read_varint(cycles, &mut cursor)
            .ok_or_else(|| PageDecodeError("invalid page cycle delta".into()))?;
        let next = if quantum == 1 {
            apply_cycle_delta(cycle, delta, unsigned_cycles)
        } else if unsigned_cycles {
            delta
                .checked_mul(quantum)
                .and_then(|delta| cycle.checked_add(delta))
        } else {
            apply_zigzag_delta(cycle / quantum, delta).checked_mul(quantum)
        }
        .ok_or_else(|| PageDecodeError("page cycle delta overflows".into()))?;
        if let Some(absolute) = &mut absolute {
            append_varint(
                absolute,
                if unsigned_cycles {
                    next - cycle
                } else {
                    zigzag_delta(next, cycle)
                },
            );
        }
        cycle = next;
        max_cycle = max_cycle.max(cycle);
    }
    if cursor != cycles.len() || max_cycle != end_cycle {
        return Err(PageDecodeError(
            "page cycles disagree with the directory or length".into(),
        ));
    }
    let cycles = absolute.unwrap_or_else(|| cycles.to_vec());
    let capacity = reader.checked_vec_capacity::<u32>(palette_count as usize, 1, "Page.Palette")?;
    let mut palette = Vec::with_capacity(capacity);
    for _ in 0..palette_count {
        let id = u32::try_from(read_reader_varint(&mut reader)?)
            .map_err(|_| PageDecodeError("page palette id exceeds u32".into()))?;
        palette.push(id);
    }
    let capacity =
        reader.checked_vec_capacity::<u8>(begin_count as usize, 1, "Page.TimerIndices")?;
    let mut timer_ids = Vec::with_capacity(capacity);
    let mut previous_id = 0;
    for index in 0..begin_count as usize {
        let palette_index = if palette_count <= 256 {
            usize::from(reader.read_u8("Page.TimerIndex")?)
        } else {
            usize::try_from(read_reader_varint(&mut reader)?)
                .map_err(|_| PageDecodeError("page palette index exceeds usize".into()))?
        };
        let id = *palette
            .get(palette_index)
            .ok_or_else(|| PageDecodeError("page palette index is out of range".into()))?;
        if metadata_bits
            .get(index / 64)
            .is_some_and(|word| word & (1 << (index % 64)) != 0)
            && !metadata_has(id)
        {
            return Err(PageDecodeError("page timer metadata is missing".into()));
        }
        append_varint(&mut timer_ids, zigzag_delta(u64::from(id), previous_id));
        previous_id = u64::from(id);
    }
    if reader.remaining() != 0 {
        return Err(PageDecodeError("page body has trailing bytes".into()));
    }
    Ok(DiskPage {
        page: Arc::new(Page {
            begin_cycle,
            end_cycle,
            initial_stack,
            begin_bits,
            metadata_bits,
            columns: PageColumns::Encoded {
                entry_count: entry_count as usize,
                unsigned_cycles,
                cycles,
                timer_ids,
            },
        }),
        metadata,
    })
}

fn padding_is_zero(words: &[u64], count: u32) -> bool {
    let bits = count % 64;
    bits == 0 || words.last().is_some_and(|word| word >> bits == 0)
}

fn read_words(
    reader: &mut Reader<'_>,
    count: usize,
    path: &'static str,
) -> Result<Vec<u64>, PageDecodeError> {
    let capacity = reader.checked_vec_capacity::<u64>(count, 8, path)?;
    let mut words = Vec::with_capacity(capacity);
    for _ in 0..count {
        words.push(reader.read_u64(path)?);
    }
    Ok(words)
}

fn read_reader_varint(reader: &mut Reader<'_>) -> Result<u64, PageDecodeError> {
    let mut value = 0_u64;
    for shift in (0..=63).step_by(7) {
        let byte = reader.read_u8("Page.Varint")?;
        if shift == 63 && byte > 1 {
            break;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(PageDecodeError("page varint exceeds u64".into()))
}

/// `id << 1 | is_metadata`.
pub(crate) fn timer_tag(timer: CpuTimerRef) -> u64 {
    match timer {
        CpuTimerRef::Spec(id) => u64::from(id) << 1,
        CpuTimerRef::Metadata(id) => (u64::from(id) << 1) | 1,
    }
}

pub(crate) fn timer_from_tag(tag: u64) -> Result<CpuTimerRef, PageDecodeError> {
    let id = u32::try_from(tag >> 1).map_err(|_| PageDecodeError("timer id exceeds u32".into()))?;
    Ok(if tag & 1 == 0 {
        CpuTimerRef::Spec(id)
    } else {
        CpuTimerRef::Metadata(id)
    })
}

/// Metadata id to spec id pairs gathered from loaded pages.
#[derive(Clone, Debug, Default)]
pub(crate) struct Resolver {
    metadata: FxHashMap<u32, u32>,
}

impl Resolver {
    pub(crate) fn from_pairs(pairs: impl Iterator<Item = (u32, u32)>) -> Self {
        Self {
            metadata: pairs.collect(),
        }
    }

    pub(crate) fn extend(&mut self, pairs: &[(u32, u32)]) {
        self.metadata.extend(pairs.iter().copied());
    }

    pub(crate) fn extend_from(&mut self, other: &Self) {
        self.metadata
            .extend(other.metadata.iter().map(|(id, spec)| (*id, *spec)));
    }

    pub(crate) fn resolve(&self, timer: CpuTimerRef) -> u32 {
        match timer {
            CpuTimerRef::Spec(id) => id,
            CpuTimerRef::Metadata(id) => self.metadata.get(&id).copied().unwrap_or(UNRESOLVED_SPEC),
        }
    }

    /// Metadata ids seen, for loading their rendered names.
    pub(crate) fn metadata_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.metadata.keys().copied()
    }
}

/// The spec catalog read back from an index.
#[derive(Clone, Debug, Default)]
pub(crate) struct LoadedCatalog {
    specs: Vec<SpecCatalogRecord>,
    strings: Vec<u8>,
}

impl LoadedCatalog {
    /// `specs` must be sorted by id.
    pub(crate) fn new(specs: Vec<(u32, String)>) -> Result<Self, PageDecodeError> {
        if specs.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
            return Err(PageDecodeError("spec ids are not strictly sorted".into()));
        }
        let mut strings = Vec::new();
        let specs = specs
            .into_iter()
            .map(|(id, name)| SpecCatalogRecord {
                id,
                name: append_string(&mut strings, &name),
            })
            .collect();
        Ok(Self { specs, strings })
    }

    /// Every `(spec id, name)` pair, sorted by id.
    pub(crate) fn spec_names(&self) -> impl Iterator<Item = (u32, &str)> {
        self.specs.iter().map(|spec| {
            (
                spec.id,
                text_at(&self.strings, spec.name).unwrap_or_default(),
            )
        })
    }

    pub(crate) fn has_spec(&self, spec_id: u32) -> bool {
        self.specs
            .binary_search_by_key(&spec_id, |row| row.id)
            .is_ok()
    }

    /// Display name of a spec id, `#id` when the catalog has no record.
    pub(crate) fn spec_name(&self, spec_id: u32) -> String {
        self.specs
            .binary_search_by_key(&spec_id, |row| row.id)
            .ok()
            .and_then(|index| text_at(&self.strings, self.specs[index].name))
            .map_or_else(|| format!("#{spec_id}"), str::to_owned)
    }
}

fn append_string(strings: &mut Vec<u8>, value: &str) -> StringRef {
    let offset = u32::try_from(strings.len()).expect("catalog strings are bounded");
    strings.extend_from_slice(value.as_bytes());
    StringRef {
        offset,
        len: u32::try_from(value.len()).expect("catalog strings are bounded"),
    }
}

/// Metadata records known to one query: specs from its pages, and rendered
/// names when the query needs them before it runs (text search).
pub(crate) struct QueryMetadata {
    records: Vec<MetadataCatalogRecord>,
    strings: Vec<u8>,
}

impl QueryMetadata {
    /// `names` holds rendered names for some of the resolver's metadata ids.
    pub(crate) fn new(
        catalog: &LoadedCatalog,
        resolver: &Resolver,
        names: &FxHashMap<u32, String>,
    ) -> Self {
        let mut strings = catalog.strings.clone();
        let mut records = resolver
            .metadata
            .iter()
            .filter(|(_, spec)| **spec != UNRESOLVED_SPEC)
            .map(|(&id, &spec_id)| MetadataCatalogRecord {
                id,
                spec_id,
                rendered_name: names.get(&id).map(|name| append_string(&mut strings, name)),
            })
            .collect::<Vec<_>>();
        records.sort_unstable_by_key(|record| record.id);
        Self { records, strings }
    }

    fn view<'a, P>(
        &'a self,
        catalog: &'a LoadedCatalog,
        info: &'a CpuTimelineIndexInfo,
        threads: &'a FxHashMap<u16, ThreadTimeline<P>>,
        incomplete: bool,
    ) -> TimelineView<'a, P> {
        TimelineView {
            info,
            strings: &self.strings,
            threads,
            specs: Catalog::Sorted(&catalog.specs),
            metadata: Catalog::Sorted(&self.records),
            incomplete,
        }
    }
}

/// A contiguous run of one thread's pages loaded from disk.
pub(crate) struct PartialThread {
    pub(crate) thread_id: u16,
    pub(crate) pages: Vec<Arc<Page>>,
}

/// Shared inputs of a loaded-page query.
pub(crate) struct LoadedQuery<'a> {
    pub(crate) catalog: &'a LoadedCatalog,
    pub(crate) metadata: &'a QueryMetadata,
    pub(crate) info: &'a CpuTimelineIndexInfo,
    pub(crate) incomplete: bool,
}

impl LoadedQuery<'_> {
    /// The in-memory range query over loaded pages. Each thread's pages must
    /// start at the page containing the range start and include every page
    /// that begins at or before the range end.
    pub(crate) fn intervals(
        &self,
        threads: Vec<PartialThread>,
        query: &CpuTimelineQuery,
        overview: bool,
    ) -> Result<CpuTimelineQueryResult, TimelineIndexError> {
        let threads = partial_threads(threads);
        self.metadata
            .view(self.catalog, self.info, &threads, self.incomplete)
            .query_with(query, overview, true)
    }

    /// The in-memory timer aggregation over loaded pages, plus corrections
    /// for scopes a lossy index dropped.
    pub(crate) fn timers(
        &self,
        threads: Vec<PartialThread>,
        query: &CpuTimerStatsQuery,
        corrections: Option<&TimerCorrections>,
        max_rows: usize,
    ) -> Result<CpuTimerStatsResult, TimelineIndexError> {
        let threads = partial_threads(threads);
        self.metadata
            .view(self.catalog, self.info, &threads, self.incomplete)
            .aggregate_timers_with(query, corrections, max_rows)
    }

    /// The in-memory query output for candidates found without pages.
    pub(crate) fn candidates(
        &self,
        candidates: impl IntoIterator<Item = (u16, CpuTimerRef, u64, u64)>,
        interval_count: u64,
        (start_cycle, end_cycle): (u64, u64),
        limit: usize,
    ) -> CpuTimelineQueryResult {
        let threads = FxHashMap::<u16, ThreadTimeline>::default();
        self.metadata
            .view(self.catalog, self.info, &threads, self.incomplete)
            .query_candidates(
                candidates,
                interval_count,
                start_cycle,
                end_cycle,
                limit,
                true,
            )
    }
}

fn partial_threads(threads: Vec<PartialThread>) -> FxHashMap<u16, ThreadTimeline<Arc<Page>>> {
    threads
        .into_iter()
        .map(|thread| {
            (
                thread.thread_id,
                ThreadTimeline {
                    pages: thread.pages,
                    stack: Vec::new(),
                    open_entry_locs: Vec::new(),
                    completed_scope_count: 0,
                },
            )
        })
        .collect()
}

/// A scope on the walk stack. `children` is the time of its direct children
/// clipped to the walk range.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WalkFrame {
    pub(crate) timer: CpuTimerRef,
    pub(crate) begin: u64,
    pub(crate) children: u64,
}

/// Callbacks for [`walk_pages`]. `ancestors` is outermost first. Every open
/// scope is closed exactly once, whether or not it overlaps the walk range.
pub(crate) trait ScopeVisitor {
    /// A new run of pages starts; drop any per-stack state.
    fn reset(&mut self) {}
    /// A scope opened, or was already open at the start of a run.
    fn open(&mut self, _ancestors: &[WalkFrame], _frame: &WalkFrame) {}
    /// A scope closed at `end`, or was still open when the walk stopped
    /// (`terminated == false`, `end` is then the walk end).
    fn close(&mut self, ancestors: &[WalkFrame], frame: &WalkFrame, end: u64, terminated: bool);
}

/// How a walk over a run of pages ends.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RunEnd {
    /// Report scopes still open, clipped to the walk end (range or trace end).
    Flush,
    /// The next page is not part of the walk; open scopes are not reported.
    Discard,
}

/// The next page of a run, or how the run ends.
pub(crate) enum NextPage<P> {
    Page(P),
    Stop(RunEnd),
}

/// Walk a run of consecutive pages of one thread, closing scopes at their
/// leave events. An entry after `end_cycle` stops the walk and reports open
/// scopes clipped to `end_cycle`. `next_page` sees the open stack, so callers
/// can fetch a continuation page only while a scope they need is still open.
pub(crate) fn walk_pages<P: Borrow<Page>, E>(
    mut next_page: impl FnMut(&[WalkFrame]) -> Result<NextPage<P>, E>,
    start_cycle: u64,
    end_cycle: u64,
    visitor: &mut impl ScopeVisitor,
) -> Result<(), E> {
    let clipped = |begin: u64, end: u64| end.min(end_cycle).saturating_sub(begin.max(start_cycle));
    let mut stack: Vec<WalkFrame> = Vec::new();
    let mut first = true;
    let mut stopped = false;
    visitor.reset();
    let run_end = loop {
        let page = match next_page(&stack)? {
            NextPage::Page(page) => page,
            NextPage::Stop(run_end) => break run_end,
        };
        let page = page.borrow();
        if first {
            first = false;
            for open in &page.initial_stack {
                let frame = WalkFrame {
                    timer: open.timer,
                    begin: open.start_cycle,
                    children: 0,
                };
                visitor.open(&stack, &frame);
                stack.push(frame);
            }
        }
        page.for_each_entry(|_, cycle, timer| {
            if cycle > end_cycle {
                stopped = true;
                return false;
            }
            if let Some(timer) = timer {
                let frame = WalkFrame {
                    timer,
                    begin: cycle,
                    children: 0,
                };
                visitor.open(&stack, &frame);
                stack.push(frame);
            } else if let Some(frame) = stack.pop() {
                if let Some(parent) = stack.last_mut() {
                    parent.children = parent.children.saturating_add(clipped(frame.begin, cycle));
                }
                // Visitors filter by range themselves and may keep state
                // parallel to the stack, so every close is reported.
                visitor.close(&stack, &frame, cycle, true);
            }
            true
        });
        if stopped {
            break RunEnd::Flush;
        }
    };
    if run_end == RunEnd::Flush {
        while let Some(frame) = stack.pop() {
            if let Some(parent) = stack.last_mut() {
                parent.children = parent
                    .children
                    .saturating_add(clipped(frame.begin, end_cycle));
            }
            visitor.close(&stack, &frame, end_cycle, false);
        }
    }
    Ok(())
}

/// Walk every page of one thread from its start, borrowing the pages.
pub(crate) fn walk_thread<P: Borrow<Page>>(
    pages: &[P],
    end_cycle: u64,
    visitor: &mut impl ScopeVisitor,
) {
    let mut pages = pages.iter().map(Borrow::borrow);
    let _ = walk_pages::<_, ()>(
        |_| {
            Ok(pages
                .next()
                .map_or(NextPage::Stop(RunEnd::Flush), NextPage::Page))
        },
        0,
        end_cycle,
        visitor,
    );
}

/// Every interval of every thread of an in-memory index, in walk order, as
/// `(thread, timer, begin, end, terminated)`. Used by equivalence checks.
pub(crate) fn for_each_interval_in_memory(
    index: &CpuMonotonicTimelineIndex,
    mut visit: impl FnMut(u16, CpuTimerRef, u64, u64, bool),
) {
    struct Emit<'a, F: FnMut(u16, CpuTimerRef, u64, u64, bool)>(u16, &'a mut F);
    impl<F: FnMut(u16, CpuTimerRef, u64, u64, bool)> ScopeVisitor for Emit<'_, F> {
        fn close(&mut self, _: &[WalkFrame], frame: &WalkFrame, end: u64, terminated: bool) {
            (self.1)(self.0, frame.timer, frame.begin, end, terminated);
        }
    }
    let end_cycle = index.info.end_cycle.unwrap_or(0);
    for thread in index.export().threads() {
        walk_thread(
            thread.pages,
            end_cycle,
            &mut Emit(thread.thread_id, &mut visit),
        );
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::super::{
        CpuMonotonicTimelineBuilder, CpuMonotonicTimelineSink, CpuTimelineCatalogSink,
    };
    use super::*;
    use crate::utrace_timeline::SourceIdentity;

    /// Build an in-memory index from explicit `(thread, cycle, Some(timer) | None)`
    /// enter/leave events, a spec catalog and a metadata catalog.
    pub(crate) fn index_from_events_with_metadata(
        specs: &[(u32, &str)],
        metadata: &[(u32, u32, Option<&str>)],
        events: &[(u16, u64, Option<CpuTimerRef>)],
        source: &[u8],
    ) -> CpuMonotonicTimelineIndex {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        for (id, name) in specs {
            builder.register_spec(*id, name);
        }
        for (id, spec, rendered) in metadata {
            builder.register_metadata(*id, *spec, *rendered);
        }
        for (thread, cycle, timer) in events {
            match timer {
                Some(timer) => builder.append_begin(*thread, *cycle, *timer),
                None => builder.append_end(*thread, *cycle),
            }
        }
        builder.finish(SourceIdentity::from_bytes(source), Some(1_000))
    }

    pub(crate) fn index_from_events(
        specs: &[(u32, &str)],
        events: &[(u16, u64, Option<CpuTimerRef>)],
        source: &[u8],
    ) -> CpuMonotonicTimelineIndex {
        index_from_events_with_metadata(specs, &[], events, source)
    }

    pub(crate) fn page_entries() -> usize {
        super::super::PAGE_ENTRIES
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::index_from_events_with_metadata;
    use super::*;

    const EXACT: NonZeroU64 = NonZeroU64::MIN;

    fn entries(page: &Page) -> Vec<(u64, Option<CpuTimerRef>)> {
        let mut out = Vec::new();
        page.for_each_entry(|_, cycle, timer| {
            out.push((cycle, timer));
            true
        });
        out
    }

    #[test]
    fn page_round_trips_wide_palette_and_backwards_cycles() {
        let mut page = Page::new(1 << 63, &[]);
        for id in 0..300 {
            page.append_begin((1 << 63) + u64::from(id), CpuTimerRef::Spec(id));
        }
        page.append_end(5);
        page.append_end(u64::MAX);
        page.append_end(4);
        let mut body = Vec::new();
        encode_page_body(&page, EXACT, |_| unreachable!(), &mut body).unwrap();
        assert_eq!(body[25], 0);
        let decoded = decode_page_body(&body, page.begin_cycle, page.end_cycle, EXACT).unwrap();
        assert_eq!(entries(&decoded.page), entries(&page));
        assert!(decoded.page.metadata_bits.is_empty());
        assert!(decode_page_body(&body, page.begin_cycle, page.end_cycle - 1, EXACT).is_err());

        // Damage the last two-byte palette index, retaining its encoded width.
        let len = body.len();
        body[len - 2..].copy_from_slice(&[0xff, 0x7f]);
        assert!(decode_page_body(&body, page.begin_cycle, page.end_cycle, EXACT).is_err());
    }

    #[test]
    fn page_omits_first_cycle_and_clears_metadata_flag() {
        let mut page = Page::new(u64::MAX - 4, &[]);
        page.append_begin(u64::MAX - 4, CpuTimerRef::Spec(1));
        page.append_end(u64::MAX);
        let mut body = Vec::new();
        encode_page_body(&page, EXACT, |_| unreachable!(), &mut body).unwrap();
        assert_eq!(body[25], UNSIGNED_CYCLES);
        assert_eq!(&body[13..17], &1_u32.to_le_bytes());
        assert_eq!(body.len(), PAGE_HEADER_BYTES + 8 + 1 + 1 + 1);
        let decoded = decode_page_body(&body, page.begin_cycle, page.end_cycle, EXACT).unwrap();
        assert_eq!(entries(&decoded.page), entries(&page));
    }

    #[test]
    fn page_bodies_round_trip_and_reject_damage() {
        let mut events = vec![(2_u16, 0_u64, Some(CpuTimerRef::Metadata(8)))];
        for cycle in 1..20_000_u64 {
            events.push((
                2,
                cycle * 2,
                Some(if cycle % 3 == 0 {
                    CpuTimerRef::Metadata(7 + (cycle % 5) as u32)
                } else {
                    CpuTimerRef::Spec(2)
                }),
            ));
            events.push((2, cycle * 2 + 1, None));
        }
        let index = index_from_events_with_metadata(
            &[(1, "outer"), (2, "inner")],
            &[(7, 1, Some("seven")), (8, 2, None), (9, 1, None)],
            &events,
            b"x",
        );
        let export = index.export();
        let threads = export.threads();
        assert!(threads[0].pages.len() > 2);
        for page in threads[0].pages {
            let mut body = Vec::new();
            encode_page_body(page, EXACT, |timer| export.resolve_spec(timer), &mut body).unwrap();
            let decoded = decode_page_body(&body, page.begin_cycle, page.end_cycle, EXACT).unwrap();
            assert_eq!(decoded.page.initial_stack.len(), page.initial_stack.len());
            assert_eq!(entries(page), entries(&decoded.page));
            // Unregistered metadata ids resolve to the unresolved spec.
            assert!(decoded.metadata.contains(&(7, 1)));
            assert!(decoded.metadata.contains(&(10, UNRESOLVED_SPEC)));
            for cut in [0, 1, 7, body.len() / 2, body.len() - 1] {
                assert!(decode_page_body(&body[..cut], 0, 0, EXACT).is_err());
            }
            let mut version = body.clone();
            version[0] = 1;
            assert!(decode_page_body(&version, 0, 0, EXACT).is_err());
            let mut huge = body.clone();
            huge[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(decode_page_body(&huge, 0, 0, EXACT).is_err());
            let mut deep = body.clone();
            deep[9..13].copy_from_slice(&(MAX_PAGE_STACK_DEPTH - 1).to_le_bytes());
            assert!(decode_page_body(&deep, 0, 0, EXACT).is_err());
        }
        // Merged pages hold the same entries.
        let merged = prepare_pages(threads[0].pages, 2, &[], WindowEntries::Filter, None);
        assert_eq!(merged.len(), threads[0].pages.len().div_ceil(2));
        let original = threads[0]
            .pages
            .iter()
            .flat_map(entries)
            .collect::<Vec<_>>();
        let combined = merged
            .iter()
            .flat_map(|page| entries(page))
            .collect::<Vec<_>>();
        assert_eq!(original, combined);
    }

    fn q(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).unwrap()
    }

    fn all_entries(pages: &[Page]) -> Vec<(u64, Option<CpuTimerRef>)> {
        pages.iter().flat_map(entries).collect()
    }

    #[test]
    fn reduction_drops_short_subtrees_keeps_open_scopes_and_quantizes() {
        use CpuTimerRef::Spec;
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
            (2, 101, None),
            (2, 202, Some(Spec(5))),
            (2, 203, Some(Spec(3))),
            (2, 204, None),
        ];
        let index = test_support::index_from_events(
            &[(1, "a"), (2, "b"), (3, "c"), (4, "d"), (5, "f")],
            &events,
            b"x",
        );
        let reduction = Reduction {
            min_cycles: Some(q(5)),
            quantum: q(4),
        };
        let pages = &index.threads[&2].pages;
        let reduced = reduce_pages(pages, reduction, &[]);
        assert_eq!(
            all_entries(&reduced.pages),
            vec![
                (0, Some(Spec(1))),
                (20, Some(Spec(4))),
                (60, None),
                (100, None),
            ]
        );
        assert_eq!((reduced.begin_count, reduced.completed_scope_count), (2, 2));
        assert!(reduced.open.is_empty());
        let mut elided = reduced.elided.into_iter().collect::<Vec<_>>();
        elided.sort_unstable_by_key(|(timer, _)| *timer);
        assert_eq!(
            elided,
            vec![
                (
                    Spec(2),
                    ElidedScopes {
                        count: 1,
                        total_cycles: 2
                    }
                ),
                (
                    Spec(3),
                    ElidedScopes {
                        count: 3,
                        total_cycles: 3
                    }
                ),
            ]
        );
        // With kept windows only dropped scopes overlapping one are counted.
        let windowed = reduce_pages(pages, reduction, &[CycleRange::new(150, 300)]);
        assert_eq!(windowed.elided.len(), 1);
        assert_eq!(windowed.elided[&Spec(3)].count, 1);
        // Quantization alone keeps every entry; a minimum alone keeps cycles.
        let quantized = reduce_pages(
            pages,
            Reduction {
                min_cycles: None,
                quantum: q(4),
            },
            &[],
        );
        assert_eq!(quantized.begin_count, 6);
        assert!(quantized.elided.is_empty());
        assert!(
            all_entries(&quantized.pages)
                .iter()
                .all(|(cycle, _)| cycle % 4 == 0)
        );
        let filtered = reduce_pages(
            pages,
            Reduction {
                min_cycles: Some(q(5)),
                quantum: q(1),
            },
            &[],
        );
        assert_eq!(all_entries(&filtered.pages)[1], (21, Some(Spec(4))));

        let memory = index.reduced(reduction, &[]);
        assert_eq!(memory.info().begin_cycle, Some(0));
        assert_eq!(memory.info().total_interval_count, 6);
        assert_eq!(memory.stats().begin_count, 2);
        assert_eq!(memory.stats().completed_scope_count, 2);
        let mut intervals = Vec::new();
        for_each_interval_in_memory(&memory, |_, timer, begin, end, terminated| {
            intervals.push((timer, begin, end, terminated));
        });
        assert_eq!(
            intervals,
            vec![(Spec(4), 20, 60, true), (Spec(1), 0, 100, true),]
        );
    }

    fn totals(count: u64, inclusive_cycles: u64, self_cycles: u64) -> DroppedTotals {
        DroppedTotals {
            count,
            inclusive_cycles,
            self_cycles,
        }
    }

    fn summaries_for(
        pages: &[Page],
        reduction: Reduction,
        windows: &[CycleRange],
        factor: usize,
    ) -> (Vec<Cow<'static, Page>>, Vec<ElisionSummary>) {
        let reduced = reduce_pages(pages, reduction, windows);
        let stored = prepare_pages(
            &reduced.pages,
            factor,
            windows,
            WindowEntries::Retained,
            None,
        )
        .into_iter()
        .map(|page| Cow::Owned(page.into_owned()))
        .collect::<Vec<_>>();
        let summaries = elision_summaries(
            pages,
            reduced.dropped.as_deref().unwrap(),
            &stored,
            reduction,
            windows,
            0,
            spec_of,
        );
        assert_eq!(summaries.len(), stored.len());
        (stored, summaries)
    }

    /// `Outer [1, 101)` > `Short [10, 13)` > `Leaf [10, 11)` (nested dropped
    /// pair), `Long [21, 63)` > `Leaf [30, 31)` (dropped child of a kept
    /// scope), then a dropped root `Tiny [150, 152)` and `Open [202, ...)`
    /// never ending, holding `Leaf [203, 204)`.
    #[test]
    fn summaries_cover_nested_dropped_roots_and_unterminated_parents() {
        use CpuTimerRef::Spec;
        let events = [
            (2, 1, Some(Spec(1))),
            (2, 10, Some(Spec(2))),
            (2, 10, Some(Spec(3))),
            (2, 11, None),
            (2, 13, None),
            (2, 21, Some(Spec(4))),
            (2, 30, Some(Spec(3))),
            (2, 31, None),
            (2, 63, None),
            (2, 101, None),
            (2, 150, Some(Spec(6))),
            (2, 152, None),
            (2, 202, Some(Spec(5))),
            (2, 203, Some(Spec(3))),
            (2, 204, None),
        ];
        let index = test_support::index_from_events(
            &[(1, "a"), (2, "b"), (3, "c"), (4, "d"), (5, "f"), (6, "g")],
            &events,
            b"x",
        );
        let pages = &index.threads[&2].pages;
        for quantum in [1, 4] {
            let reduction = Reduction {
                min_cycles: Some(q(5)),
                quantum: q(quantum),
            };
            let (stored, summaries) = summaries_for(pages, reduction, &[], 1);
            assert_eq!(stored.len(), 1);
            assert_eq!(
                summaries[0],
                ElisionSummary {
                    // Short's self excludes its dropped child; Leaf adds up
                    // all three dropped instances; the root Tiny counts.
                    dropped: vec![
                        (2, totals(1, 3, 2)),
                        (3, totals(3, 3, 3)),
                        (6, totals(1, 2, 2)),
                    ],
                    // Outer hides Short (not its nested Leaf), Long its Leaf;
                    // the unclosed Open was dropped so its Leaf is a root.
                    hidden: vec![(1, 3), (4, 1)],
                }
            );
        }
        // Exact builds and quantization alone have no summaries to make.
        let reduced = reduce_pages(
            pages,
            Reduction {
                min_cycles: None,
                quantum: q(4),
            },
            &[],
        );
        assert!(reduced.dropped.is_none());
    }

    /// Many short scopes under one kept parent per 20 cycles; every dropped
    /// scope is attributed to the stored page holding (or about to hold) its
    /// neighbours, for any merge factor and with window cuts.
    #[test]
    fn summaries_align_with_merged_windowed_and_large_pages() {
        use CpuTimerRef::Spec;
        let mut events = vec![(2_u16, 3_u64, Some(Spec(1)))];
        for index in 0..30_000_u64 {
            let base = 10 + index * 20;
            events.push((2, base, Some(Spec(2))));
            events.push((2, base + 1, None));
            events.push((2, base + 5, Some(Spec(3))));
            events.push((2, base + 17, None));
        }
        events.push((2, 10 + 30_000 * 20, None));
        let index = test_support::index_from_events(&[(1, "a"), (2, "b"), (3, "c")], &events, b"x");
        let pages = &index.threads[&2].pages;
        let reduction = Reduction {
            min_cycles: Some(q(5)),
            quantum: q(4),
        };
        let windows = [
            CycleRange::new(100_000, 200_000),
            CycleRange::new(300_000, 350_000),
        ];
        for (factor, windows) in [
            (1, &[][..]),
            (2, &[][..]),
            (3, &windows[..]),
            (1, &windows[..]),
        ] {
            let (stored, summaries) = summaries_for(pages, reduction, windows, factor);
            assert!(stored.len() > 2, "{factor} {windows:?}");
            // Pages hold more than 8,192 entries when merged.
            if factor > 1 && windows.is_empty() {
                assert!(stored[0].entry_count() > test_support::page_entries());
            }
            let mut total = 0;
            for (page, summary) in stored.iter().zip(&summaries) {
                // Each kept `c` scope [base + 5, base + 17) follows one
                // dropped `b` [base, base + 1): a page of n kept scopes
                // carries about n dropped ones, hidden in Outer `a`.
                let kept = page.entry_count() as u64 / 2;
                let dropped = summary
                    .dropped
                    .iter()
                    .find(|(spec, _)| *spec == 2)
                    .map_or(0, |(_, totals)| totals.count);
                assert!(dropped.abs_diff(kept) <= 1, "{factor} {dropped} {kept}");
                let hidden = if dropped > 0 {
                    vec![(1, dropped)]
                } else {
                    vec![]
                };
                assert_eq!(summary.hidden, hidden);
                total += dropped;
            }
            let expected = match windows.len() {
                0 => 30_000,
                // Scopes overlapping the windows: 100,000 and 50,000 cycles
                // at one per 20 cycles.
                _ => 5_000 + 2_500,
            };
            assert_eq!(total, expected, "{factor} {windows:?}");
            assert_eq!(
                reduce_pages(pages, reduction, windows).elided[&Spec(2)].count,
                expected
            );
        }
    }

    #[test]
    fn reduction_checkpoints_quantized_stacks_across_page_boundaries() {
        use CpuTimerRef::Spec;
        let mut events = vec![(2_u16, 3_u64, Some(Spec(1)))];
        let mut expected = vec![(0_u64, Some(Spec(1)))];
        for index in 0..6_000_u64 {
            let base = 10 + index * 20;
            events.push((2, base, Some(Spec(2))));
            events.push((2, base + 1, None));
            events.push((2, base + 5, Some(Spec(3))));
            events.push((2, base + 17, None));
            expected.push(((base + 5) / 4 * 4, Some(Spec(3))));
            expected.push(((base + 17) / 4 * 4, None));
        }
        let end = 10 + 6_000 * 20;
        events.push((2, end, None));
        expected.push((end / 4 * 4, None));
        let index = test_support::index_from_events(&[(1, "a"), (2, "b"), (3, "c")], &events, b"x");
        assert!(index.threads[&2].pages.len() > 2);
        let reduction = Reduction {
            min_cycles: Some(q(5)),
            quantum: q(4),
        };
        let reduced = reduce_pages(&index.threads[&2].pages, reduction, &[]);
        assert_eq!(reduced.pages.len(), 2);
        assert_eq!(reduced.pages[0].entry_count(), test_support::page_entries());
        assert_eq!(all_entries(&reduced.pages), expected);
        assert!(reduced.pages[0].initial_stack.is_empty());
        // The first page ends just after a kept scope began inside the
        // still-open outer scope; both are on the next checkpoint.
        assert_eq!(expected[8_191].1, Some(Spec(3)));
        let checkpoint = reduced.pages[1]
            .initial_stack
            .iter()
            .map(|open| (open.start_cycle, open.timer))
            .collect::<Vec<_>>();
        assert_eq!(checkpoint, vec![(0, Spec(1)), (expected[8_191].0, Spec(3))]);
        assert_eq!(reduced.pages[1].begin_cycle, expected[8_192].0);
        for page in &reduced.pages {
            let mut body = Vec::new();
            encode_page_body(page, q(4), spec_of, &mut body).unwrap();
            let decoded = decode_page_body(&body, page.begin_cycle, page.end_cycle, q(4)).unwrap();
            assert_eq!(entries(&decoded.page), entries(page));
            assert_eq!(decoded.page.initial_stack.len(), page.initial_stack.len());
        }
    }

    fn spec_of(timer: CpuTimerRef) -> u32 {
        match timer {
            CpuTimerRef::Spec(id) | CpuTimerRef::Metadata(id) => id,
        }
    }

    #[test]
    fn quantized_unsigned_pages_round_trip_and_reject_damage() {
        let quantum = 1_000;
        let mut page = Page::new(5 * quantum, &[]);
        page.append_begin(5 * quantum, CpuTimerRef::Spec(1));
        page.append_begin(7 * quantum, CpuTimerRef::Spec(2));
        page.append_end(7 * quantum);
        page.append_end(12 * quantum);
        page.append_begin(1_000_000 * quantum, CpuTimerRef::Spec(1));
        page.append_end(1_000_001 * quantum);
        page.encode();
        let mut exact = Vec::new();
        encode_page_body(&page, EXACT, spec_of, &mut exact).unwrap();
        let mut body = Vec::new();
        encode_page_body(&page, q(quantum), spec_of, &mut body).unwrap();
        assert_eq!(body[25], UNSIGNED_CYCLES);
        assert!(body.len() < exact.len());
        let decoded =
            decode_page_body(&body, page.begin_cycle, page.end_cycle, q(quantum)).unwrap();
        assert_eq!(entries(&decoded.page), entries(&page));
        // The decoded column is the in-memory (absolute) encoding.
        let (
            PageColumns::Encoded { cycles, .. },
            PageColumns::Encoded {
                cycles: original, ..
            },
        ) = (&decoded.page.columns, &page.columns)
        else {
            unreachable!("both pages are encoded")
        };
        assert_eq!(cycles, original);
        for (begin, end, quantum) in [
            // Begin not a multiple of the quantum.
            (page.begin_cycle + 1, page.end_cycle + 1, q(quantum)),
            (page.begin_cycle, page.end_cycle, q(quantum - 1)),
            // Deltas that overflow once scaled back.
            (u64::MAX / quantum * quantum, u64::MAX, q(quantum)),
            // Read as exact, the stored deltas disagree with the directory.
            (page.begin_cycle, page.end_cycle, EXACT),
        ] {
            assert!(decode_page_body(&body, begin, end, quantum).is_err());
        }
        for cut in [0, 1, 25, body.len() / 2, body.len() - 1] {
            assert!(
                decode_page_body(&body[..cut], page.begin_cycle, page.end_cycle, q(quantum))
                    .is_err()
            );
        }
        // Cycles that are not multiples of the quantum are not encoded.
        assert!(encode_page_body(&page, q(3_000), spec_of, &mut Vec::new()).is_err());
        let mut unaligned = Page::new(10, &[]);
        unaligned.append_begin(10, CpuTimerRef::Spec(1));
        unaligned.append_end(15);
        assert!(encode_page_body(&unaligned, q(5), spec_of, &mut Vec::new()).is_ok());
        assert!(encode_page_body(&unaligned, q(10), spec_of, &mut Vec::new()).is_err());
    }

    #[test]
    fn quantized_backward_cycle_pages_round_trip_and_reject_overflow() {
        let quantum = 8;
        let top = u64::MAX / quantum * quantum;
        let mut page = Page::new(800, &[]);
        page.append_begin(800, CpuTimerRef::Spec(1));
        page.append_begin(880, CpuTimerRef::Spec(2));
        page.append_end(16);
        page.append_end(top);
        page.append_end(40);
        let mut body = Vec::new();
        encode_page_body(&page, q(quantum), spec_of, &mut body).unwrap();
        assert_eq!(body[25], 0);
        let decoded =
            decode_page_body(&body, page.begin_cycle, page.end_cycle, q(quantum)).unwrap();
        assert_eq!(entries(&decoded.page), entries(&page));
        assert!(decode_page_body(&body, top, u64::MAX, q(quantum)).is_err());
        assert!(decode_page_body(&body, page.begin_cycle, page.end_cycle - 8, q(quantum)).is_err());
        for cut in [3, body.len() / 2, body.len() - 1] {
            assert!(
                decode_page_body(&body[..cut], page.begin_cycle, page.end_cycle, q(quantum))
                    .is_err()
            );
        }
    }

    #[test]
    fn exact_page_bodies_keep_the_existing_layout() {
        let mut page = Page::new(7, &[]);
        page.append_begin(7, CpuTimerRef::Spec(3));
        page.append_end(12);
        page.append_begin(20, CpuTimerRef::Spec(3));
        page.append_end(21);
        let mut body = Vec::new();
        encode_page_body(&page, EXACT, spec_of, &mut body).unwrap();
        let mut expected = vec![PAGE_FORMAT_VERSION];
        for count in [4_u32, 2, 0, 3, 1, 0] {
            expected.extend_from_slice(&count.to_le_bytes());
        }
        expected.push(UNSIGNED_CYCLES);
        expected.extend_from_slice(&0b101_u64.to_le_bytes());
        expected.extend_from_slice(&[5, 8, 1]);
        expected.extend_from_slice(&[3, 0, 0]);
        assert_eq!(body, expected);
    }
}
