//! Bridge between the in-memory monotonic timeline and the on-disk trace
//! index (`crate::utrace_index`).
//!
//! On-disk pages carry the same encoded page columns the browser session
//! keeps in memory, plus the scope each metadata timer on the page resolves
//! to. Reading a subset of pages back yields ordinary [`Page`] values, so
//! disk queries run the exact range query and timer aggregation code used in
//! memory over only the pages they loaded, without the metadata catalog.

use std::borrow::{Borrow, Cow};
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
use crate::utrace_timer_stats::{CpuTimerStatsQuery, CpuTimerStatsResult};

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

/// Repage one thread without merging across window edges or large idle jumps.
/// A kept scope's original enter and leave stay in stream order, with a
/// checkpoint of the retained live stack at every new page.
pub(crate) fn prepare_pages<'a>(
    pages: &'a [Page],
    factor: usize,
    windows: &[CycleRange],
    cycle_frequency: Option<u64>,
) -> Vec<Cow<'a, Page>> {
    // Shorter idle periods are common on worker threads in full captures.
    let gap = cycle_frequency
        .filter(|&frequency| frequency > 0)
        .map(|frequency| frequency.saturating_add(frequency / 2));
    let retained = (!windows.is_empty()).then(|| retained_entries(pages, windows));
    let mut result = Vec::new();
    let mut stack = Vec::new();
    let factor = factor.max(1);
    for (chunk_index, chunk) in pages.chunks(factor).enumerate() {
        if retained.is_none() {
            if let [page] = chunk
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
pub(crate) fn encode_page_body(
    page: &Page,
    resolve: impl Fn(CpuTimerRef) -> u32,
    out: &mut Vec<u8>,
) {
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
/// and the remaining body bytes before allocating.
pub(crate) fn decode_page_body(
    body: &[u8],
    begin_cycle: u64,
    end_cycle: u64,
) -> Result<DiskPage, PageDecodeError> {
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
    for _ in 1..entry_count {
        cycle = read_varint(cycles, &mut cursor)
            .and_then(|delta| apply_cycle_delta(cycle, delta, unsigned_cycles))
            .ok_or_else(|| PageDecodeError("invalid page cycle delta".into()))?;
        max_cycle = max_cycle.max(cycle);
    }
    if cursor != cycles.len() || max_cycle != end_cycle {
        return Err(PageDecodeError(
            "page cycles disagree with the directory or length".into(),
        ));
    }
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
                cycles: cycles.to_vec(),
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

    /// The in-memory timer aggregation over loaded pages.
    pub(crate) fn timers(
        &self,
        threads: Vec<PartialThread>,
        query: &CpuTimerStatsQuery,
    ) -> Result<CpuTimerStatsResult, TimelineIndexError> {
        let threads = partial_threads(threads);
        self.metadata
            .view(self.catalog, self.info, &threads, self.incomplete)
            .aggregate_timers(query)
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
        encode_page_body(&page, |_| unreachable!(), &mut body);
        assert_eq!(body[25], 0);
        let decoded = decode_page_body(&body, page.begin_cycle, page.end_cycle).unwrap();
        assert_eq!(entries(&decoded.page), entries(&page));
        assert!(decoded.page.metadata_bits.is_empty());
        assert!(decode_page_body(&body, page.begin_cycle, page.end_cycle - 1).is_err());

        // Damage the last two-byte palette index, retaining its encoded width.
        let len = body.len();
        body[len - 2..].copy_from_slice(&[0xff, 0x7f]);
        assert!(decode_page_body(&body, page.begin_cycle, page.end_cycle).is_err());
    }

    #[test]
    fn page_omits_first_cycle_and_clears_metadata_flag() {
        let mut page = Page::new(u64::MAX - 4, &[]);
        page.append_begin(u64::MAX - 4, CpuTimerRef::Spec(1));
        page.append_end(u64::MAX);
        let mut body = Vec::new();
        encode_page_body(&page, |_| unreachable!(), &mut body);
        assert_eq!(body[25], UNSIGNED_CYCLES);
        assert_eq!(&body[13..17], &1_u32.to_le_bytes());
        assert_eq!(body.len(), PAGE_HEADER_BYTES + 8 + 1 + 1 + 1);
        let decoded = decode_page_body(&body, page.begin_cycle, page.end_cycle).unwrap();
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
            encode_page_body(page, |timer| export.resolve_spec(timer), &mut body);
            let decoded = decode_page_body(&body, page.begin_cycle, page.end_cycle).unwrap();
            assert_eq!(decoded.page.initial_stack.len(), page.initial_stack.len());
            assert_eq!(entries(page), entries(&decoded.page));
            // Unregistered metadata ids resolve to the unresolved spec.
            assert!(decoded.metadata.contains(&(7, 1)));
            assert!(decoded.metadata.contains(&(10, UNRESOLVED_SPEC)));
            for cut in [0, 1, 7, body.len() / 2, body.len() - 1] {
                assert!(decode_page_body(&body[..cut], 0, 0).is_err());
            }
            let mut version = body.clone();
            version[0] = 1;
            assert!(decode_page_body(&version, 0, 0).is_err());
            let mut huge = body.clone();
            huge[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(decode_page_body(&huge, 0, 0).is_err());
            let mut deep = body.clone();
            deep[9..13].copy_from_slice(&(MAX_PAGE_STACK_DEPTH - 1).to_le_bytes());
            assert!(decode_page_body(&deep, 0, 0).is_err());
        }
        // Merged pages hold the same entries.
        let merged = prepare_pages(threads[0].pages, 2, &[], None);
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
}
