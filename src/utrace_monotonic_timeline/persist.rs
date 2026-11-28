//! Bridge between the in-memory monotonic timeline and the experimental
//! on-disk trace index (`crate::utrace_index`).
//!
//! The on-disk pages are the same encoded page columns the browser session
//! keeps in memory. Reading a subset of pages back yields ordinary [`Page`]
//! values, so disk queries run the exact range query and timer aggregation
//! code used in memory over only the pages they loaded.

use rustc_hash::{FxHashMap, FxHashSet};
use uasset_parser::{ArchiveLimits, Reader};

use super::{
    Catalog, CpuMonotonicTimelineIndex, CpuTimerRef, MetadataCatalogRecord, OpenScope, Page,
    PageColumns, SpecCatalogRecord, StringRef, ThreadTimeline, TimelineView, append_varint,
    apply_zigzag_delta, text_at, zigzag_delta,
};
use crate::utrace::{CpuTimelineQuery, CpuTimelineQueryResult};
use crate::utrace_timeline::{CpuTimelineIndexInfo, TimelineIndexError};
use crate::utrace_timer_stats::{CpuTimerStatsQuery, CpuTimerStatsResult};

/// Upper bound on entries in one stored page. Pages normally hold 8192
/// entries; deep stacks can extend a page to at least its checkpoint depth.
pub(crate) const MAX_PAGE_ENTRIES: u32 = 1 << 22;
/// Upper bound on the open stack saved at the start of one page.
pub(crate) const MAX_PAGE_STACK_DEPTH: u32 = 1 << 20;
const PAGE_BODY_FIXED_BYTES: usize = 20;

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
    pub(crate) completed_scope_count: u64,
    pub(crate) pages: &'a [Page],
}

/// Summary of one page needed by the directory and scope postings.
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

    pub(crate) fn strings(&self) -> &'a [u8] {
        &self.index.strings
    }

    /// `(id, name offset, name length)` sorted by id.
    pub(crate) fn specs(&self) -> impl Iterator<Item = (u32, u32, u32)> + 'a {
        self.index
            .specs
            .iter()
            .map(|spec| (spec.id, spec.name.offset, spec.name.len))
    }

    /// `(id, spec id, rendered name)` sorted by id.
    pub(crate) fn metadata(&self) -> impl Iterator<Item = (u32, u32, Option<(u32, u32)>)> + 'a {
        self.index.metadata.iter().map(|metadata| {
            (
                metadata.id,
                metadata.spec_id,
                metadata.rendered_name.map(|name| (name.offset, name.len)),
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
                completed_scope_count: timeline.completed_scope_count,
                pages: &timeline.pages,
            })
            .collect::<Vec<_>>();
        threads.sort_unstable_by_key(|thread| thread.thread_id);
        threads
    }

    /// Resolve a timer to the spec id its catalog record names. Unresolved
    /// metadata maps to `u32::MAX`, matching in-memory query output.
    pub(crate) fn resolve_spec(&self, timer: CpuTimerRef) -> u32 {
        self.index.view().resolve_timer(timer).spec_id
    }
}

/// Facts the directory stores about a page.
pub(crate) fn page_facts(page: &Page) -> Result<PageFacts, PageDecodeError> {
    let entry_count = u32::try_from(page.entry_count())
        .ok()
        .filter(|count| *count <= MAX_PAGE_ENTRIES)
        .ok_or_else(|| PageDecodeError("page entry count exceeds the format limit".into()))?;
    let begin_count = page
        .begin_bits
        .iter()
        .map(|word| word.count_ones())
        .sum::<u32>();
    let stack_depth = u32::try_from(page.initial_stack.len())
        .ok()
        .filter(|depth| *depth <= MAX_PAGE_STACK_DEPTH)
        .ok_or_else(|| PageDecodeError("page stack depth exceeds the format limit".into()))?;
    Ok(PageFacts {
        begin_cycle: page.begin_cycle,
        end_cycle: page.end_cycle,
        entry_count,
        begin_count,
        stack_depth,
    })
}

/// Timers open at the page start followed by every timer begun in it.
pub(crate) fn for_each_page_timer(page: &Page, mut visit: impl FnMut(CpuTimerRef, bool)) {
    for open in &page.initial_stack {
        visit(open.timer, false);
    }
    page.for_each_entry(|_, _, timer| {
        if let Some(timer) = timer {
            visit(timer, true);
        }
        true
    });
}

/// Serialize a page body. Begin and end cycles live in the directory.
pub(crate) fn encode_page_body(page: &Page, out: &mut Vec<u8>) {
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
        cycles,
        timer_ids,
    } = &page.columns
    else {
        unreachable!("page columns were encoded above");
    };
    let begin_count = page
        .begin_bits
        .iter()
        .map(|word| word.count_ones())
        .sum::<u32>();
    let u32_of = |value: usize| u32::try_from(value).expect("page sizes are bounded by facts");
    out.extend_from_slice(&u32_of(*entry_count).to_le_bytes());
    out.extend_from_slice(&begin_count.to_le_bytes());
    out.extend_from_slice(&u32_of(page.initial_stack.len()).to_le_bytes());
    out.extend_from_slice(&u32_of(cycles.len()).to_le_bytes());
    out.extend_from_slice(&u32_of(timer_ids.len()).to_le_bytes());
    let mut previous = 0_u64;
    for open in &page.initial_stack {
        append_varint(out, zigzag_delta(open.start_cycle, previous));
        previous = open.start_cycle;
        append_varint(out, timer_tag(open.timer));
    }
    for word in &page.begin_bits {
        out.extend_from_slice(&word.to_le_bytes());
    }
    for word in &page.metadata_bits {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(cycles);
    out.extend_from_slice(timer_ids);
}

/// Decode a page body read back from disk. Every count is validated against
/// the format limits and the remaining body bytes before allocating.
pub(crate) fn decode_page_body(
    body: &[u8],
    begin_cycle: u64,
    end_cycle: u64,
) -> Result<Page, PageDecodeError> {
    let limits = ArchiveLimits {
        max_array_elements: MAX_PAGE_ENTRIES as usize,
        max_string_code_units: 0,
        max_allocation_bytes: body.len().max(PAGE_BODY_FIXED_BYTES) * 16,
    };
    let mut reader = Reader::with_limits(body, limits);
    let entry_count = reader.read_u32("Page.EntryCount")?;
    let begin_count = reader.read_u32("Page.BeginCount")?;
    let stack_depth = reader.read_u32("Page.StackDepth")?;
    let cycles_len = reader.read_u32("Page.CyclesLen")? as usize;
    let timer_ids_len = reader.read_u32("Page.TimerIdsLen")? as usize;
    if entry_count > MAX_PAGE_ENTRIES
        || begin_count > entry_count
        || stack_depth > MAX_PAGE_STACK_DEPTH
    {
        return Err(PageDecodeError(
            "page counts exceed the format limits".into(),
        ));
    }
    // Each stack entry needs at least two varint bytes.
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
    let begin_words = (entry_count as usize).div_ceil(64);
    let metadata_words = (begin_count as usize).div_ceil(64);
    let begin_bits = read_words(&mut reader, begin_words, "Page.BeginBits")?;
    let metadata_bits = read_words(&mut reader, metadata_words, "Page.MetadataBits")?;
    if begin_bits.iter().map(|word| word.count_ones()).sum::<u32>() != begin_count {
        return Err(PageDecodeError(
            "page begin bitmap disagrees with its begin count".into(),
        ));
    }
    let cycles = reader.read_bytes(cycles_len, "Page.Cycles")?.to_vec();
    let timer_ids = reader.read_bytes(timer_ids_len, "Page.TimerIds")?.to_vec();
    if reader.remaining() != 0 {
        return Err(PageDecodeError("page body has trailing bytes".into()));
    }
    Ok(Page {
        begin_cycle,
        end_cycle,
        initial_stack,
        begin_bits,
        metadata_bits,
        columns: PageColumns::Encoded {
            entry_count: entry_count as usize,
            cycles,
            timer_ids,
        },
    })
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
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(PageDecodeError(
        "page varint is longer than 10 bytes".into(),
    ))
}

fn timer_tag(timer: CpuTimerRef) -> u64 {
    match timer {
        CpuTimerRef::Spec(id) => u64::from(id) << 1,
        CpuTimerRef::Metadata(id) => (u64::from(id) << 1) | 1,
    }
}

fn timer_from_tag(tag: u64) -> Result<CpuTimerRef, PageDecodeError> {
    let id = u32::try_from(tag >> 1)
        .map_err(|_| PageDecodeError("page stack timer id exceeds u32".into()))?;
    Ok(if tag & 1 == 0 {
        CpuTimerRef::Spec(id)
    } else {
        CpuTimerRef::Metadata(id)
    })
}

/// `(metadata id, spec id, rendered name offset and length)`.
pub(crate) type MetadataRow = (u32, u32, Option<(u32, u32)>);

/// Catalogs read back from an index, in the in-memory record layout.
#[derive(Clone, Debug, Default)]
pub(crate) struct LoadedCatalog {
    specs: Vec<SpecCatalogRecord>,
    metadata: Vec<MetadataCatalogRecord>,
    strings: Vec<u8>,
}

impl LoadedCatalog {
    /// `specs` and `metadata` must be sorted by id; string references are
    /// checked against `strings` so lookups never index out of range.
    pub(crate) fn new(
        specs: Vec<(u32, u32, u32)>,
        metadata: Vec<MetadataRow>,
        strings: Vec<u8>,
    ) -> Result<Self, PageDecodeError> {
        let check = |offset: u32, len: u32| {
            (offset as usize)
                .checked_add(len as usize)
                .is_some_and(|end| end <= strings.len())
        };
        if specs.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || metadata.windows(2).any(|pair| pair[0].0 >= pair[1].0)
        {
            return Err(PageDecodeError(
                "catalog ids are not strictly sorted".into(),
            ));
        }
        if specs.iter().any(|(_, offset, len)| !check(*offset, *len))
            || metadata
                .iter()
                .filter_map(|(_, _, name)| *name)
                .any(|(offset, len)| !check(offset, len))
        {
            return Err(PageDecodeError(
                "catalog string reference is out of range".into(),
            ));
        }
        Ok(Self {
            specs: specs
                .into_iter()
                .map(|(id, offset, len)| SpecCatalogRecord {
                    id,
                    name: StringRef { offset, len },
                })
                .collect(),
            metadata: metadata
                .into_iter()
                .map(|(id, spec_id, name)| MetadataCatalogRecord {
                    id,
                    spec_id,
                    rendered_name: name.map(|(offset, len)| StringRef { offset, len }),
                })
                .collect(),
            strings,
        })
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

    /// Metadata ids whose spec is in `specs`.
    pub(crate) fn metadata_ids_of(&self, specs: &FxHashSet<u32>) -> FxHashSet<u32> {
        self.metadata
            .iter()
            .filter(|row| specs.contains(&row.spec_id))
            .map(|row| row.id)
            .collect()
    }

    /// Resolved spec id only, without allocating a name.
    pub(crate) fn resolve_spec(&self, timer: CpuTimerRef) -> u32 {
        match timer {
            CpuTimerRef::Spec(id) => id,
            CpuTimerRef::Metadata(id) => self
                .metadata
                .binary_search_by_key(&id, |row| row.id)
                .map_or(u32::MAX, |index| self.metadata[index].spec_id),
        }
    }

    /// Display name of a spec id, `#id` when the catalog has no record.
    pub(crate) fn spec_name(&self, spec_id: u32) -> String {
        self.specs
            .binary_search_by_key(&spec_id, |row| row.id)
            .ok()
            .and_then(|index| text_at(&self.strings, self.specs[index].name))
            .map_or_else(|| format!("#{spec_id}"), str::to_owned)
    }

    fn view<'a>(
        &'a self,
        info: &'a CpuTimelineIndexInfo,
        threads: &'a FxHashMap<u16, ThreadTimeline>,
        incomplete: bool,
    ) -> TimelineView<'a> {
        TimelineView {
            info,
            strings: &self.strings,
            threads,
            specs: Catalog::Sorted(&self.specs),
            metadata: Catalog::Sorted(&self.metadata),
            incomplete,
        }
    }
}

/// A contiguous run of one thread's pages loaded from disk.
pub(crate) struct PartialThread {
    pub(crate) thread_id: u16,
    pub(crate) pages: Vec<Page>,
}

/// Run the in-memory range query over pages loaded from disk. Each thread's
/// pages must start at the page containing the range start and include every
/// page that begins at or before the range end.
pub(crate) fn query_loaded(
    catalog: &LoadedCatalog,
    info: &CpuTimelineIndexInfo,
    incomplete: bool,
    threads: Vec<PartialThread>,
    query: &CpuTimelineQuery,
    overview: bool,
) -> Result<CpuTimelineQueryResult, TimelineIndexError> {
    let threads = partial_threads(threads);
    catalog
        .view(info, &threads, incomplete)
        .query(query, overview)
}

/// Run the in-memory timer aggregation over pages loaded from disk.
pub(crate) fn aggregate_loaded(
    catalog: &LoadedCatalog,
    info: &CpuTimelineIndexInfo,
    incomplete: bool,
    threads: Vec<PartialThread>,
    query: &CpuTimerStatsQuery,
) -> Result<CpuTimerStatsResult, TimelineIndexError> {
    let threads = partial_threads(threads);
    catalog
        .view(info, &threads, incomplete)
        .aggregate_timers(query)
}

fn partial_threads(threads: Vec<PartialThread>) -> FxHashMap<u16, ThreadTimeline> {
    threads
        .into_iter()
        .map(|thread| {
            (
                thread.thread_id,
                ThreadTimeline {
                    pages: thread.pages,
                    stack: Vec::new(),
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
pub(crate) enum NextPage {
    Page(Page),
    Stop(RunEnd),
}

/// Walk a run of consecutive pages of one thread, closing scopes at their
/// leave events. An entry after `end_cycle` stops the walk and reports open
/// scopes clipped to `end_cycle`. `next_page` sees the open stack, so callers
/// can fetch a continuation page only while a scope they need is still open.
pub(crate) fn walk_pages<E>(
    mut next_page: impl FnMut(&[WalkFrame]) -> Result<NextPage, E>,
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

/// Every interval of every thread of an in-memory index, in walk order, as
/// `(thread, timer, begin, end, terminated)`. Used by equivalence checks.
pub(crate) fn for_each_interval_in_memory(
    index: &CpuMonotonicTimelineIndex,
    mut visit: impl FnMut(u16, CpuTimerRef, u64, u64, bool),
) {
    let end_cycle = index.info.end_cycle.unwrap_or(0);
    for thread in index.export().threads() {
        let mut pages = thread.pages.iter().cloned();
        struct Emit<'a, F: FnMut(u16, CpuTimerRef, u64, u64, bool)>(u16, &'a mut F);
        impl<F: FnMut(u16, CpuTimerRef, u64, u64, bool)> ScopeVisitor for Emit<'_, F> {
            fn close(&mut self, _: &[WalkFrame], frame: &WalkFrame, end: u64, terminated: bool) {
                (self.1)(self.0, frame.timer, frame.begin, end, terminated);
            }
        }
        let _ = walk_pages::<()>(
            |_| {
                Ok(pages
                    .next()
                    .map_or(NextPage::Stop(RunEnd::Flush), NextPage::Page))
            },
            0,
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

    /// Build an in-memory index from explicit `(thread, cycle, Some(spec) | None)`
    /// enter/leave events and a spec catalog.
    pub(crate) fn index_from_events(
        specs: &[(u32, &str)],
        events: &[(u16, u64, Option<CpuTimerRef>)],
        source: &[u8],
    ) -> CpuMonotonicTimelineIndex {
        let mut builder = CpuMonotonicTimelineBuilder::new();
        for (id, name) in specs {
            builder.register_spec(*id, name);
        }
        for (thread, cycle, timer) in events {
            match timer {
                Some(timer) => builder.append_begin(*thread, *cycle, *timer),
                None => builder.append_end(*thread, *cycle),
            }
        }
        builder.finish(SourceIdentity::from_bytes(source), Some(1_000))
    }

    pub(crate) fn page_entries() -> usize {
        super::super::PAGE_ENTRIES
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::index_from_events;
    use super::*;

    #[test]
    fn page_bodies_round_trip_and_reject_damage() {
        let mut events = vec![(2_u16, 0_u64, Some(CpuTimerRef::Spec(1)))];
        for cycle in 1..20_000_u64 {
            events.push((
                2,
                cycle * 2,
                Some(if cycle % 3 == 0 {
                    CpuTimerRef::Metadata(7)
                } else {
                    CpuTimerRef::Spec(2)
                }),
            ));
            events.push((2, cycle * 2 + 1, None));
        }
        let index = index_from_events(&[(1, "outer"), (2, "inner")], &events, b"x");
        let threads = index.export().threads();
        assert!(threads[0].pages.len() > 2);
        for page in threads[0].pages {
            let mut body = Vec::new();
            encode_page_body(page, &mut body);
            let decoded = decode_page_body(&body, page.begin_cycle, page.end_cycle).unwrap();
            assert_eq!(decoded.initial_stack.len(), page.initial_stack.len());
            let mut left = Vec::new();
            page.for_each_entry(|_, cycle, timer| {
                left.push((cycle, timer));
                true
            });
            let mut right = Vec::new();
            decoded.for_each_entry(|_, cycle, timer| {
                right.push((cycle, timer));
                true
            });
            assert_eq!(left, right);
            for cut in [0, 1, 7, body.len() / 2, body.len() - 1] {
                assert!(decode_page_body(&body[..cut], 0, 0).is_err());
            }
            let mut huge = body.clone();
            huge[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(decode_page_body(&huge, 0, 0).is_err());
            let mut deep = body.clone();
            deep[8..12].copy_from_slice(&(MAX_PAGE_STACK_DEPTH - 1).to_le_bytes());
            assert!(decode_page_body(&deep, 0, 0).is_err());
        }
    }
}
