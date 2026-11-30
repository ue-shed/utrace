//! Scope queries: every instance of a scope, its callers and callees, and a
//! bounded call tree.
//!
//! Each scope has a blob with its whole-trace totals, its longest instances
//! and its call edges, so whole-trace questions read one small blob. Scopes
//! with at most `scope_row_cap` instances also store every instance, which
//! answers range and thread questions without pages. Frequent scopes list
//! the pages where they begin or are open at the page start; any instance,
//! and any direct child of one, closes in such a page, so range questions
//! about them read only those pages inside the range. Pages are otherwise
//! fetched only for what a result shows (the ancestors of listed instances)
//! or needs (the children of instances with children, for callees).

use std::cell::RefCell;
use std::collections::BinaryHeap;
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use super::IndexError;
use super::build::{InstanceFacts, Longest, SCOPE_BLOCK_SIZE, TOP_INSTANCES, unzigzag};
use super::format::{BLOB_REF_LEN, BlobRef, Cursor, SectionKind, ThreadEntry};
use super::model::{
    ButterflyQuery, ButterflyResult, CallTreeNode, CallTreeQuery, CallTreeResult, CycleRange,
    EdgeRow, InstanceQuery, InstancesResult, MAX_ROW_LIMIT, ScopeInstance, ScopeMatch,
    ScopeSelector, cycles_ms,
};
use super::reader::{TraceIndex, fixed_count};
use super::source::RangeSource;
use crate::utrace_monotonic_timeline::persist::{
    ElidedScopes, LoadedCatalog, NextPage, Resolver, RunEnd, ScopeVisitor, WalkFrame, walk_pages,
};
use crate::utrace_timer_stats::round_estimate;

/// Hard cap on call tree nodes kept while aggregating one range.
const MAX_TREE_NODES: usize = 1_000_000;
/// Callers or callees listed when a query asks for more than this.
const MAX_EDGE_ROWS: usize = 1_000;
/// Maximum number of continuation pages fetched before checking the stack again.
const MAX_CONTINUATION_PAGES: usize = 128;

/// One spec in the scope directory.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ScopeEntry {
    pub(crate) spec_id: u32,
    pub(crate) has_rows: bool,
    /// Stored instances.
    pub(crate) count: u64,
    /// Instances dropped by a lossy build; zero when none were.
    pub(crate) elided: ElidedScopes,
}

/// One block of the scope directory.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ScopeBlock {
    first_spec: u32,
    last_spec: u32,
    rows: u32,
    blob: BlobRef,
}

/// Bounded payload locations within an inflated scope block.
pub(super) struct ScopeBlockContents {
    bytes: Vec<u8>,
    entries: Vec<(u32, std::ops::Range<usize>)>,
}

impl ScopeBlockContents {
    fn decode(block: ScopeBlock, bytes: Vec<u8>) -> Result<(Self, usize), IndexError> {
        let mut cursor = Cursor::new(&bytes);
        let capacity = cursor.capacity::<(u32, std::ops::Range<usize>)>(
            u64::from(block.rows),
            2,
            "ScopeBlock",
        )?;
        let mut entries = Vec::with_capacity(capacity);
        let mut spec = block.first_spec;
        for row in 0..block.rows {
            let delta = cursor.varint_u32("Scope.SpecDelta")?;
            if (row == 0) != (delta == 0) {
                return Err(IndexError::malformed(
                    "ScopeBlock",
                    "spec ids are not strictly sorted",
                ));
            }
            spec = spec
                .checked_add(delta)
                .filter(|spec| *spec <= block.last_spec)
                .ok_or_else(|| {
                    IndexError::malformed("ScopeBlock", "spec id is outside the block")
                })?;
            let len = cursor.varint_u32("Scope.Length")? as usize;
            let start = bytes.len() - cursor.reader.remaining() as usize;
            cursor.reader.read_bytes(len, "Scope.Payload")?;
            entries.push((spec, start..start + len));
        }
        if spec != block.last_spec {
            return Err(IndexError::malformed(
                "ScopeBlock",
                "last spec disagrees with the index",
            ));
        }
        cursor.finish("ScopeBlock")?;
        let heap_bytes =
            bytes.capacity() + entries.capacity() * size_of::<(u32, std::ops::Range<usize>)>();
        Ok((Self { bytes, entries }, heap_bytes))
    }
}

/// Where one frequent spec's page list lives inside the postings data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PostingsEntry {
    pub(crate) spec_id: u32,
    pub(crate) page_count: u32,
    pub(crate) offset: u64,
    pub(crate) len: u32,
    pub(crate) begin_count: u64,
}

/// A decoded scope blob.
pub(crate) struct ScopeBlob {
    pub(crate) spec_id: u32,
    pub(crate) count: u64,
    pub(crate) elided: ElidedScopes,
    pub(crate) total: u64,
    pub(crate) children: u64,
    pub(crate) top: Vec<InstanceFacts>,
    pub(crate) callers: Vec<(Option<u32>, u64, u64)>,
    pub(crate) callees: Vec<(u32, u64, u64)>,
    pub(crate) rows: Option<Vec<InstanceFacts>>,
}

impl ScopeBlob {
    fn heap_bytes(&self) -> usize {
        (self.top.capacity() + self.rows.as_ref().map_or(0, Vec::capacity))
            * size_of::<InstanceFacts>()
            + self.callers.capacity() * size_of::<(Option<u32>, u64, u64)>()
            + self.callees.capacity() * size_of::<(u32, u64, u64)>()
    }
}

/// Spec ids a selector names and how each is stored.
pub(crate) struct ResolvedScope {
    pub(crate) matched: ScopeMatch,
    blobs: Vec<Arc<ScopeBlob>>,
}

pub(super) fn decode_instances(
    cursor: &mut Cursor<'_>,
    count: u64,
) -> Result<Vec<InstanceFacts>, IndexError> {
    let capacity = cursor.capacity::<InstanceFacts>(count, 7, "Scope.Instances")?;
    let mut rows = Vec::with_capacity(capacity);
    let mut previous = 0;
    for _ in 0..count {
        let thread_id = u16::try_from(cursor.varint("Instance.Thread")?)
            .map_err(|_| IndexError::malformed("Instance.Thread", "thread id exceeds u16"))?;
        let begin = unzigzag(previous, cursor.varint("Instance.Begin")?);
        previous = begin;
        let duration = cursor.varint("Instance.Duration")?;
        let depth = cursor.varint_u32("Instance.Depth")?;
        let parent = optional_id(cursor.varint("Instance.Parent")?, "Instance.Parent")?;
        let children = cursor.varint("Instance.Children")?;
        let flags = cursor.varint("Instance.Flags")?;
        rows.push(InstanceFacts {
            thread_id,
            begin,
            end: begin
                .checked_add(duration)
                .ok_or_else(|| IndexError::malformed("Instance.Duration", "end overflows"))?,
            depth,
            parent,
            children,
            has_children: flags & 1 != 0,
            terminated: flags & 2 != 0,
        });
    }
    Ok(rows)
}

pub(crate) fn optional_id(value: u64, what: &'static str) -> Result<Option<u32>, IndexError> {
    match value {
        0 => Ok(None),
        value => u32::try_from(value - 1)
            .map(Some)
            .map_err(|_| IndexError::malformed(what, "id exceeds u32")),
    }
}

/// `elision`: the manifest records a minimum scope duration, so records
/// carry elided totals and may describe a spec with no stored instance.
fn decode_scope_header(
    spec_id: u32,
    cursor: &mut Cursor<'_>,
    elision: bool,
) -> Result<ScopeEntry, IndexError> {
    let count = cursor.varint("Scope.Count")?;
    let flags = cursor.u8("Scope.Flags")?;
    let elided = if elision {
        ElidedScopes {
            count: cursor.varint("Scope.ElidedCount")?,
            total_cycles: cursor.varint("Scope.ElidedCycles")?,
        }
    } else {
        ElidedScopes::default()
    };
    let has_rows = flags != 0;
    if flags > 1
        || (count == 0 && (elided.count == 0 || has_rows))
        || (elided.count == 0 && elided.total_cycles != 0)
    {
        return Err(IndexError::malformed(
            "Scope",
            "invalid instance count or flags",
        ));
    }
    Ok(ScopeEntry {
        spec_id,
        has_rows,
        count,
        elided,
    })
}

fn decode_scope_blob(spec_id: u32, bytes: &[u8], elision: bool) -> Result<ScopeBlob, IndexError> {
    let mut cursor = Cursor::new(bytes);
    let ScopeEntry {
        count,
        has_rows,
        elided,
        ..
    } = decode_scope_header(spec_id, &mut cursor, elision)?;
    let total = cursor.varint("Scope.Total")?;
    let children = cursor.varint("Scope.Children")?;
    let derive_top = has_rows && count <= TOP_INSTANCES as u64;
    let mut top = if derive_top {
        Vec::new()
    } else {
        decode_instances(&mut cursor, count.min(TOP_INSTANCES as u64))?
    };
    let caller_count = cursor.varint("Scope.CallerCount")?;
    let capacity = cursor.capacity::<(Option<u32>, u64, u64)>(caller_count, 3, "Scope.Callers")?;
    let mut callers = Vec::with_capacity(capacity);
    for _ in 0..caller_count {
        callers.push((
            optional_id(cursor.varint("Caller.Spec")?, "Caller.Spec")?,
            cursor.varint("Caller.Count")?,
            cursor.varint("Caller.Time")?,
        ));
    }
    let callee_count = cursor.varint("Scope.CalleeCount")?;
    let capacity = cursor.capacity::<(u32, u64, u64)>(callee_count, 3, "Scope.Callees")?;
    let mut callees = Vec::with_capacity(capacity);
    for _ in 0..callee_count {
        callees.push((
            cursor.varint_u32("Callee.Spec")?,
            cursor.varint("Callee.Count")?,
            cursor.varint("Callee.Time")?,
        ));
    }
    let rows = if has_rows {
        let rows = decode_instances(&mut cursor, count)?;
        if derive_top {
            top = rows.clone();
            top.sort_unstable_by_key(|row| Longest(*row));
        }
        Some(rows)
    } else {
        None
    };
    cursor.finish("ScopeBlob")?;
    Ok(ScopeBlob {
        spec_id,
        count,
        elided,
        total,
        children,
        top,
        callers,
        callees,
        rows,
    })
}

/// An instance being considered for a longest-first list.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Candidate {
    facts: InstanceFacts,
    spec_id: u32,
    /// Nearest enclosing specs, outermost first, once known.
    ancestors: Option<(Vec<u32>, bool)>,
}

impl Candidate {
    fn new(facts: InstanceFacts, spec_id: u32) -> Self {
        Self {
            facts,
            spec_id,
            ancestors: None,
        }
    }

    fn into_instance(self, catalog: &LoadedCatalog, frequency: Option<u64>) -> ScopeInstance {
        let (ancestors, ancestors_truncated) = self.ancestors.unwrap_or_default();
        let duration = self.facts.duration();
        ScopeInstance {
            thread_id: self.facts.thread_id,
            spec_id: self.spec_id,
            name: catalog.spec_name(self.spec_id),
            begin_cycle: self.facts.begin,
            end_cycle: self.facts.end,
            duration_cycles: duration,
            duration_ms: cycles_ms(duration, frequency),
            terminated: self.facts.terminated,
            depth: self.facts.depth,
            ancestors: ancestors.iter().map(|id| catalog.spec_name(*id)).collect(),
            ancestors_truncated,
        }
    }
}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        Longest(self.facts)
            .cmp(&Longest(other.facts))
            .then_with(|| self.spec_id.cmp(&other.spec_id))
    }
}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Keep the `limit` best candidates (a max-heap whose top is the worst).
fn keep(heap: &mut BinaryHeap<Candidate>, limit: usize, candidate: Candidate) {
    if heap.len() < limit {
        heap.push(candidate);
    } else if heap.peek().is_some_and(|worst| candidate < *worst) {
        heap.pop();
        heap.push(candidate);
    }
}

fn nearest_ancestors(
    resolver: &Resolver,
    ancestors: &[WalkFrame],
    max_ancestors: usize,
) -> (Vec<u32>, bool) {
    let keep = ancestors.len().min(max_ancestors);
    (
        ancestors[ancestors.len() - keep..]
            .iter()
            .map(|ancestor| resolver.resolve(ancestor.timer))
            .collect(),
        keep < ancestors.len(),
    )
}

/// `None` keys are the thread root.
type EdgeMap = FxHashMap<Option<u32>, (u64, u64)>;

fn add_edge(edges: &mut EdgeMap, key: Option<u32>, count: u64, inclusive: u64) {
    let edge = edges.entry(key).or_default();
    edge.0 += count;
    edge.1 = edge.1.saturating_add(inclusive);
}

impl<S: RangeSource> TraceIndex<S> {
    fn scope_index(&self) -> Result<&[ScopeBlock], IndexError> {
        if let Some(blocks) = self.scope_index.get() {
            return Ok(blocks);
        }
        let bytes = self
            .read_section(SectionKind::ScopeDirectory)?
            .unwrap_or_default();
        let count = fixed_count(&bytes, 12 + BLOB_REF_LEN, "ScopeDirectory")?;
        let mut cursor = Cursor::new(&bytes);
        let mut blocks: Vec<ScopeBlock> = Vec::with_capacity(count);
        for _ in 0..count {
            let block = ScopeBlock {
                first_spec: cursor.u32("ScopeBlock.FirstSpec")?,
                last_spec: cursor.u32("ScopeBlock.LastSpec")?,
                rows: cursor.u32("ScopeBlock.Rows")?,
                blob: BlobRef::decode(
                    &mut cursor.reader,
                    self.file_len(),
                    self.manifest().blob_codec,
                )?,
            };
            if block.first_spec > block.last_spec
                || block.rows == 0
                || block.rows as usize > SCOPE_BLOCK_SIZE
                || blocks
                    .last()
                    .is_some_and(|last| last.last_spec >= block.first_spec)
            {
                return Err(IndexError::malformed(
                    "ScopeDirectory",
                    "scope blocks are not sorted",
                ));
            }
            blocks.push(block);
        }
        let _ = self.scope_index.set(blocks);
        Ok(self.scope_index.get().expect("scope index loaded"))
    }

    /// Read only the blocks that can contain the requested specs.
    fn selected_scope_blobs(&self, spec_ids: &[u32]) -> Result<Vec<Arc<ScopeBlob>>, IndexError> {
        let blocks = self.scope_index()?;
        let mut wanted = spec_ids
            .iter()
            .filter_map(|id| {
                let index = blocks.partition_point(|block| block.last_spec < *id);
                blocks
                    .get(index)
                    .filter(|block| block.first_spec <= *id)
                    .copied()
            })
            .collect::<Vec<_>>();
        wanted.dedup();
        let elision = self.manifest().scope_elision.is_some();
        self.decode_scope_blocks(
            &wanted,
            |id| spec_ids.binary_search(&id).is_ok(),
            |spec, bytes| {
                let mut cache = self.scope_blobs.borrow_mut();
                if let Some(blob) = cache.get(spec) {
                    return Ok(blob);
                }
                let blob = Arc::new(decode_scope_blob(spec, bytes, elision)?);
                cache.insert(spec, Arc::clone(&blob), blob.heap_bytes());
                Ok(blob)
            },
        )
    }

    /// Every scope's header for verification, without decoding the row lists.
    pub(crate) fn all_scope_entries(&self) -> Result<Vec<ScopeEntry>, IndexError> {
        let mut entries = Vec::new();
        let elision = self.manifest().scope_elision.is_some();
        for blocks in self.scope_index()?.chunks(32) {
            let batch = self.decode_scope_blocks(
                blocks,
                |_| true,
                |spec, bytes| decode_scope_header(spec, &mut Cursor::new(bytes), elision),
            )?;
            entries.extend(batch);
        }
        Ok(entries)
    }

    fn decode_scope_blocks<T>(
        &self,
        blocks: &[ScopeBlock],
        select: impl Fn(u32) -> bool,
        mut decode: impl FnMut(u32, &[u8]) -> Result<T, IndexError>,
    ) -> Result<Vec<T>, IndexError> {
        let blocks = self.load_cached(
            &self.scope_blocks,
            blocks,
            |block| Ok(block.blob),
            ScopeBlockContents::decode,
            "scope block",
            |profile| &mut profile.section_decode_ms,
        )?;
        let mut entries = Vec::new();
        for block in blocks {
            for (spec, payload) in &block.entries {
                let spec = *spec;
                if select(spec) {
                    entries.push(decode(spec, &block.bytes[payload.clone()])?);
                }
            }
        }
        Ok(entries)
    }

    pub(crate) fn resolve_scope(
        &self,
        selector: &ScopeSelector,
    ) -> Result<ResolvedScope, IndexError> {
        if self
            .manifest()
            .section(SectionKind::ScopeDirectory)
            .is_none()
        {
            return Err(IndexError::NotFound(
                "index was built without scope tables (--no-scopes)".into(),
            ));
        }
        let catalog = self.catalog()?;
        let mut spec_ids = match selector {
            ScopeSelector::SpecId(id) => vec![*id],
            ScopeSelector::Name(name) => catalog
                .spec_names()
                .filter(|(_, candidate)| candidate == name)
                .map(|(id, _)| id)
                .collect(),
            ScopeSelector::Contains(needle) => {
                let needle = needle.to_lowercase();
                catalog
                    .spec_names()
                    .filter(|(_, candidate)| candidate.to_lowercase().contains(&needle))
                    .map(|(id, _)| id)
                    .collect()
            }
        };
        spec_ids.sort_unstable();
        spec_ids.dedup();
        if spec_ids.is_empty() {
            return Err(IndexError::NotFound(format!(
                "no CPU scope matches {selector:?}"
            )));
        }
        if spec_ids.len() > MAX_ROW_LIMIT {
            return Err(IndexError::ResourceLimit(format!(
                "{} scopes match {selector:?}; use a more specific name",
                spec_ids.len()
            )));
        }
        let blobs = self.selected_scope_blobs(&spec_ids)?;
        Ok(ResolvedScope {
            matched: ScopeMatch {
                names: spec_ids.iter().map(|id| catalog.spec_name(*id)).collect(),
                trace_instance_count: blobs
                    .iter()
                    .map(|blob| blob.count)
                    .fold(0, u64::saturating_add),
                elided_instance_count: blobs
                    .iter()
                    .map(|blob| blob.elided.count)
                    .fold(0, u64::saturating_add),
                elided_duration_cycles: blobs
                    .iter()
                    .map(|blob| blob.elided.total_cycles)
                    .fold(0, u64::saturating_add),
                specs_with_instance_rows: blobs.iter().filter(|blob| blob.rows.is_some()).count()
                    as u64,
                elided_approximate: false,
                spec_ids,
            },
            blobs,
        })
    }

    /// [`Self::resolve_scope`] for a query limited to a range or thread. On
    /// a lossy index with elision summaries, the elided totals become those
    /// of the summaries of the pages the range touches on the selected
    /// threads, prorated for pages partly inside the range, instead of the
    /// whole-capture totals in the scope records.
    pub(crate) fn resolve_ranged_scope(
        &self,
        selector: &ScopeSelector,
        range: Option<CycleRange>,
        thread_id: Option<u16>,
    ) -> Result<ResolvedScope, IndexError> {
        let mut scope = self.resolve_scope(selector)?;
        if range.is_none() && thread_id.is_none() {
            return Ok(scope);
        }
        let range = range.unwrap_or_else(|| self.full_range());
        if let Some(elision) =
            self.range_elision(thread_id, range, Some(&scope.matched.spec_ids))?
        {
            let dropped = elision.corrections.dropped.values();
            let (count, cycles) = dropped.fold((0.0, 0.0), |(count, cycles), estimate| {
                (count + estimate.count, cycles + estimate.inclusive_cycles)
            });
            scope.matched.elided_instance_count = round_estimate(count);
            scope.matched.elided_duration_cycles = round_estimate(cycles);
            scope.matched.elided_approximate = elision.prorated;
        }
        Ok(scope)
    }

    fn postings_directory(&self) -> Result<&[PostingsEntry], IndexError> {
        if let Some(postings) = self.postings.get() {
            return Ok(postings);
        }
        let bytes = self
            .read_section(SectionKind::PostingsDirectory)?
            .unwrap_or_default();
        let count = fixed_count(&bytes, 28, "PostingsDirectory")?;
        let data_len = self
            .manifest()
            .section(SectionKind::PostingsData)
            .map_or(0, |section| section.raw_len);
        let mut cursor = Cursor::new(&bytes);
        let mut entries: Vec<PostingsEntry> = Vec::with_capacity(count);
        for _ in 0..count {
            let entry = PostingsEntry {
                spec_id: cursor.u32("Postings.SpecId")?,
                page_count: cursor.u32("Postings.PageCount")?,
                offset: cursor.u64("Postings.Offset")?,
                len: cursor.u32("Postings.Len")?,
                begin_count: cursor.u64("Postings.BeginCount")?,
            };
            if entry
                .offset
                .checked_add(u64::from(entry.len))
                .is_none_or(|end| end > data_len)
                || u64::from(entry.page_count) > self.manifest().page_count
                || entries
                    .last()
                    .is_some_and(|last| last.spec_id >= entry.spec_id)
            {
                return Err(IndexError::malformed(
                    "PostingsDirectory",
                    "postings entry is invalid",
                ));
            }
            entries.push(entry);
        }
        let _ = self.postings.set(entries);
        Ok(self.postings.get().expect("postings loaded"))
    }

    /// Sorted, distinct page ordinals listing any of the frequent `specs`,
    /// read in one round trip.
    fn postings_pages(&self, specs: &[u32]) -> Result<Vec<usize>, IndexError> {
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        let directory = self.postings_directory()?;
        let entries = specs
            .iter()
            .filter_map(|id| {
                directory
                    .binary_search_by_key(id, |entry| entry.spec_id)
                    .ok()
                    .map(|index| directory[index])
            })
            .filter(|entry| entry.len > 0)
            .collect::<Vec<_>>();
        let Some(section) = self.manifest().section(SectionKind::PostingsData) else {
            return Err(IndexError::malformed("manifest", "missing postings data"));
        };
        let ranges = entries
            .iter()
            .map(|entry| (section.offset + entry.offset, entry.len as usize))
            .collect::<Vec<_>>();
        let lists = self.fetch(&ranges)?;
        let mut pages = Vec::new();
        for (entry, bytes) in entries.iter().zip(lists) {
            let mut cursor = Cursor::new(&bytes);
            let mut ordinal = 0_u64;
            for index in 0..entry.page_count {
                let delta = cursor.varint("Postings.Page")?;
                ordinal = if index == 0 {
                    delta
                } else if delta == 0 {
                    return Err(IndexError::malformed(
                        "PostingsData",
                        "postings are not increasing",
                    ));
                } else {
                    ordinal.saturating_add(delta)
                };
                if ordinal >= self.manifest().page_count {
                    return Err(IndexError::malformed(
                        "PostingsData",
                        "postings page is out of range",
                    ));
                }
                pages.push(ordinal as usize);
            }
            cursor.finish("PostingsData")?;
        }
        pages.sort_unstable();
        pages.dedup();
        Ok(pages)
    }

    fn selected_threads(&self, thread_id: Option<u16>) -> Result<Vec<&ThreadEntry>, IndexError> {
        let threads = self
            .threads()
            .iter()
            .filter(|thread| thread_id.is_none_or(|wanted| wanted == thread.thread_id))
            .collect::<Vec<_>>();
        if let Some(wanted) = thread_id
            && threads.is_empty()
        {
            return Err(IndexError::NotFound(format!(
                "thread {wanted} has no CPU scopes in this index"
            )));
        }
        Ok(threads)
    }

    fn trace_end(&self) -> u64 {
        self.info().end_cycle.unwrap_or(0)
    }

    /// Every instance of a scope, longest first, bounded by `limit`.
    pub fn instances(&self, query: &InstanceQuery) -> Result<InstancesResult, IndexError> {
        self.instances_bounded(query, query.limit.clamp(1, MAX_ROW_LIMIT))
    }

    /// As [`Self::instances`] with an unchecked row limit, for verification.
    pub(crate) fn instances_bounded(
        &self,
        query: &InstanceQuery,
        limit: usize,
    ) -> Result<InstancesResult, IndexError> {
        if let Some(range) = query.range
            && range.start_cycle >= range.end_cycle
        {
            return Err(IndexError::InvalidQuery(
                "range start must precede its end".into(),
            ));
        }
        let scope = self.resolve_ranged_scope(&query.scope, query.range, query.thread_id)?;
        let catalog = self.catalog()?;
        let blobs = scope.blobs;
        let unfiltered = query.range.is_none() && query.thread_id.is_none();
        let mut count = 0_u64;
        let mut total = 0_u64;
        let mut heap = BinaryHeap::<Candidate>::new();
        let mut frequent = Vec::new();
        // Specs whose every instance was elided have nothing stored to list.
        for blob in blobs.iter().filter(|blob| blob.count > 0) {
            if unfiltered && limit <= TOP_INSTANCES {
                count = count.saturating_add(blob.count);
                total = total.saturating_add(blob.total);
                for facts in &blob.top {
                    keep(&mut heap, limit, Candidate::new(*facts, blob.spec_id));
                }
            } else if let Some(rows) = &blob.rows {
                for facts in rows {
                    if query
                        .thread_id
                        .is_some_and(|thread| thread != facts.thread_id)
                        || query
                            .range
                            .is_some_and(|range| !range.overlaps(facts.begin, facts.end))
                    {
                        continue;
                    }
                    count += 1;
                    total = total.saturating_add(facts.duration());
                    keep(&mut heap, limit, Candidate::new(*facts, blob.spec_id));
                }
            } else {
                frequent.push(blob.spec_id);
            }
        }
        if !frequent.is_empty() {
            let walked =
                self.walk_frequent_instances(query, &frequent, limit, query.max_ancestors)?;
            count = count.saturating_add(walked.count);
            total = total.saturating_add(walked.total);
            for candidate in walked.heap {
                keep(&mut heap, limit, candidate);
            }
        }
        let mut shown = heap.into_sorted_vec();
        shown.truncate(limit);
        self.fill_ancestors(&mut shown, query.max_ancestors)?;
        let frequency = self.frequency();
        let instances = shown
            .into_iter()
            .map(|candidate| candidate.into_instance(catalog, frequency))
            .collect::<Vec<_>>();
        Ok(InstancesResult {
            scope: scope.matched,
            range: query.range,
            instance_count: count,
            total_duration_cycles: total,
            total_duration_ms: cycles_ms(total, frequency),
            truncated: count > instances.len() as u64,
            instances,
        })
    }

    /// Instances of frequent specs from their listed pages.
    fn walk_frequent_instances(
        &self,
        query: &InstanceQuery,
        specs: &[u32],
        limit: usize,
        max_ancestors: usize,
    ) -> Result<WalkedInstances, IndexError> {
        let candidates = self.postings_pages(specs)?;
        let directory = self.directory()?;
        let range = query.range;
        let range_end = range.map_or(u64::MAX, |range| range.end_cycle);
        let range_start = range.map_or(0, |range| range.start_cycle);
        let mut plans = Vec::new();
        for thread in self.selected_threads(query.thread_id)? {
            let thread_pages = self.thread_pages(thread);
            // An instance overlapping the range closes in a listed page that
            // ends after the range start. Listed pages inside the range cover
            // instances closing there; one still open at the range end is on
            // the initial stack of the first listed page after it, and later
            // pages are fetched only while such an instance is open. An
            // instance still open when the thread's last page ends lasts
            // through the capture end, so that page is kept even when its
            // last event precedes the range.
            let mut selected = Vec::new();
            let mut skipped_last = None;
            for ordinal in candidates
                .iter()
                .copied()
                .filter(|ordinal| thread_pages.contains(ordinal))
            {
                let page = &directory[ordinal];
                if page.begin_cycle >= range_end {
                    selected.push(ordinal);
                    break;
                }
                if page.end_cycle >= range_start {
                    selected.push(ordinal);
                } else {
                    skipped_last = Some(ordinal);
                }
            }
            if let Some(last) = skipped_last
                && last + 1 == thread_pages.end
                && thread.begin_count != thread.completed_scope_count
            {
                selected.push(last);
            }
            plans.push((thread.thread_id, thread_pages, selected));
        }
        let all = plans
            .iter()
            .flat_map(|(_, _, selected)| selected.iter().copied())
            .collect::<Vec<_>>();
        let loaded = self.load_pages(&all)?;
        let resolver = RefCell::new(loaded.resolver);
        let targets = specs.iter().copied().collect::<FxHashSet<_>>();
        let mut pages = loaded.pages.into_iter();
        let mut visitor = InstanceVisitor {
            resolver: &resolver,
            targets: &targets,
            range,
            thread_id: 0,
            limit,
            max_ancestors,
            heap: BinaryHeap::new(),
            count: 0,
            total: 0,
        };
        for (thread_id, thread_pages, selected) in plans {
            visitor.thread_id = thread_id;
            let thread_loaded = pages.by_ref().take(selected.len()).collect::<Vec<_>>();
            for run in runs(&selected, thread_loaded) {
                let mut prefetched = run.pages.into_iter();
                let mut continuation = Vec::new().into_iter();
                let mut next = run.last_ordinal + 1;
                let mut batch_size = 2;
                walk_pages(
                    |stack: &[WalkFrame]| {
                        if let Some(page) = prefetched.next() {
                            return Ok(NextPage::Page(page));
                        }
                        if continuation.len() == 0 && next >= thread_pages.end {
                            return Ok(NextPage::Stop(RunEnd::Flush));
                        }
                        let pending = stack.iter().any(|frame| {
                            frame.begin < range_end
                                && targets.contains(&resolver.borrow().resolve(frame.timer))
                        });
                        if !pending {
                            return Ok(NextPage::Stop(RunEnd::Discard));
                        }
                        if continuation.len() == 0 {
                            let cap = (next + batch_size).min(thread_pages.end);
                            // A continuing target is on the page's saved stack
                            // and therefore in its postings. Stop batching at
                            // the first gap or empty stack.
                            let mut posting =
                                candidates.partition_point(|&ordinal| ordinal <= next);
                            let mut end = next + 1;
                            while end < cap
                                && candidates.get(posting) == Some(&end)
                                && directory[end].stack_depth != 0
                            {
                                end += 1;
                                posting += 1;
                            }
                            let ordinals = (next..end).collect::<Vec<_>>();
                            let loaded = self.load_pages(&ordinals)?;
                            resolver.borrow_mut().extend_from(&loaded.resolver);
                            continuation = loaded.pages.into_iter();
                            next = end;
                            batch_size = (batch_size * 2).min(MAX_CONTINUATION_PAGES);
                        }
                        Ok::<_, IndexError>(NextPage::Page(
                            continuation.next().expect("continuation page loaded"),
                        ))
                    },
                    0,
                    self.trace_end(),
                    &mut visitor,
                )?;
            }
        }
        Ok(visitor.detach())
    }

    /// Find the enclosing scopes of listed instances that came from scope
    /// rows, reading only the page or two where each begins.
    fn fill_ancestors(
        &self,
        shown: &mut [Candidate],
        max_ancestors: usize,
    ) -> Result<(), IndexError> {
        let directory = self.directory()?;
        let mut spans = Vec::new();
        for (index, candidate) in shown.iter().enumerate() {
            if candidate.ancestors.is_some() {
                continue;
            }
            let Some(thread) = self
                .threads()
                .iter()
                .find(|thread| thread.thread_id == candidate.facts.thread_id)
            else {
                continue;
            };
            let thread_pages = self.thread_pages(thread);
            let pages = &directory[thread_pages.clone()];
            let begin = candidate.facts.begin;
            let first = pages
                .partition_point(|page| page.begin_cycle < begin)
                .saturating_sub(1);
            let last = pages[first..]
                .iter()
                .position(|page| page.begin_cycle > begin)
                .map_or(pages.len(), |offset| first + offset.max(1));
            spans.push((index, thread_pages.start + first..thread_pages.start + last));
        }
        let mut ordinals = spans
            .iter()
            .flat_map(|(_, span)| span.clone())
            .collect::<Vec<_>>();
        ordinals.sort_unstable();
        ordinals.dedup();
        let loaded = self.load_pages(&ordinals)?;
        let by_ordinal = ordinals
            .iter()
            .copied()
            .zip(loaded.pages.iter().map(Arc::as_ref))
            .collect::<FxHashMap<_, _>>();
        for (index, span) in spans {
            let candidate = &shown[index];
            let mut finder = AncestorFinder {
                resolver: &loaded.resolver,
                begin: candidate.facts.begin,
                depth: candidate.facts.depth as usize,
                spec_id: candidate.spec_id,
                max_ancestors,
                found: None,
            };
            let mut pages = span.map(|ordinal| by_ordinal[&ordinal]);
            walk_pages(
                |_: &[WalkFrame]| {
                    Ok::<_, IndexError>(
                        pages
                            .next()
                            .map_or(NextPage::Stop(RunEnd::Discard), NextPage::Page),
                    )
                },
                0,
                self.trace_end(),
                &mut finder,
            )?;
            shown[index].ancestors = Some(finder.found.unwrap_or_default());
        }
        Ok(())
    }

    /// Callers and callees of a scope, with time clipped to the range.
    pub fn butterfly(&self, query: &ButterflyQuery) -> Result<ButterflyResult, IndexError> {
        if let Some(range) = query.range
            && range.start_cycle >= range.end_cycle
        {
            return Err(IndexError::InvalidQuery(
                "range start must precede its end".into(),
            ));
        }
        let scope = self.resolve_ranged_scope(&query.scope, query.range, query.thread_id)?;
        let blobs = scope.blobs;
        let mut count = 0_u64;
        let mut inclusive = 0_u64;
        let mut callers = EdgeMap::default();
        let mut callees = EdgeMap::default();
        let range = query.range.unwrap_or_else(|| self.full_range());
        // Without a range every instance counts, unclipped.
        let whole = query.range.is_none();
        if whole && query.thread_id.is_none() {
            // Whole trace: every answer is in the scope blobs.
            let mut children = 0_u64;
            for blob in &blobs {
                count = count.saturating_add(blob.count);
                inclusive = inclusive.saturating_add(blob.total);
                children = children.saturating_add(blob.children);
                for (parent, edge_count, time) in &blob.callers {
                    add_edge(&mut callers, *parent, *edge_count, *time);
                }
                for (child, edge_count, time) in &blob.callees {
                    add_edge(&mut callees, Some(*child), *edge_count, *time);
                }
            }
            return Ok(self.butterfly_result(
                scope.matched,
                range,
                (count, inclusive, inclusive.saturating_sub(children)),
                callers,
                callees,
                query.limit,
            ));
        }
        // Instances with rows answer counts, time and callers directly; pages
        // are walked only for children of instances that have them, and for
        // frequent specs.
        let frequent = blobs
            .iter()
            .filter(|blob| blob.rows.is_none() && blob.count > 0)
            .map(|blob| blob.spec_id)
            .collect::<FxHashSet<_>>();
        let all = scope
            .matched
            .spec_ids
            .iter()
            .copied()
            .collect::<FxHashSet<_>>();
        let walk_end = range.end_cycle.min(self.trace_end());
        let threads = self.selected_threads(query.thread_id)?;
        let mut windows = FxHashMap::default();
        for thread in &threads {
            windows.insert(
                thread.thread_id,
                self.window(thread, range.start_cycle, walk_end)?,
            );
        }
        let directory = self.directory()?;
        let mut wanted = FxHashSet::<usize>::default();
        for blob in &blobs {
            let Some(rows) = &blob.rows else { continue };
            for facts in rows {
                let Some(window) = windows.get(&facts.thread_id) else {
                    continue;
                };
                if !(whole || range.overlaps(facts.begin, facts.end)) {
                    continue;
                }
                let clipped = if whole {
                    facts.duration()
                } else {
                    range.clip(facts.begin, facts.end)
                };
                count += 1;
                inclusive = inclusive.saturating_add(clipped);
                add_edge(&mut callers, facts.parent, 1, clipped);
                if facts.has_children {
                    let from = facts.begin.max(range.start_cycle);
                    let to = facts.end.min(walk_end);
                    let pages = &directory[window.clone()];
                    let first = pages
                        .partition_point(|page| page.begin_cycle <= from)
                        .saturating_sub(1);
                    let last = pages
                        .partition_point(|page| page.begin_cycle <= to)
                        .max(first + 1);
                    wanted.extend(window.start + first..window.start + last);
                }
            }
        }
        let postings = self.postings_pages(&frequent.iter().copied().collect::<Vec<_>>())?;
        for ordinal in postings {
            if windows.values().any(|window| window.contains(&ordinal)) {
                wanted.insert(ordinal);
            }
        }
        let mut ordinals = wanted.into_iter().collect::<Vec<_>>();
        ordinals.sort_unstable();
        let loaded = self.load_pages(&ordinals)?;
        let mut visitor = ButterflyVisitor {
            resolver: &loaded.resolver,
            frequent: &frequent,
            all: &all,
            range,
            whole,
            count: 0,
            inclusive: 0,
            callers: EdgeMap::default(),
            callees: EdgeMap::default(),
        };
        let mut pages = loaded.pages.into_iter();
        let mut position = 0;
        for thread in &threads {
            let window = &windows[&thread.thread_id];
            let start = position;
            while position < ordinals.len() && window.contains(&ordinals[position]) {
                position += 1;
            }
            let thread_ordinals = &ordinals[start..position];
            let thread_pages = pages
                .by_ref()
                .take(thread_ordinals.len())
                .collect::<Vec<_>>();
            for run in runs(thread_ordinals, thread_pages) {
                // A run that reaches the window end is clipped there; one
                // followed by an unlisted page cannot hold an open target.
                let run_end = if run.last_ordinal + 1 == window.end {
                    RunEnd::Flush
                } else {
                    RunEnd::Discard
                };
                let mut run_pages = run.pages.into_iter();
                walk_pages(
                    |_: &[WalkFrame]| {
                        Ok::<_, IndexError>(
                            run_pages
                                .next()
                                .map_or(NextPage::Stop(run_end), NextPage::Page),
                        )
                    },
                    range.start_cycle,
                    walk_end,
                    &mut visitor,
                )?;
            }
        }
        count += visitor.count;
        inclusive = inclusive.saturating_add(visitor.inclusive);
        for (key, (edge_count, time)) in visitor.callers {
            add_edge(&mut callers, key, edge_count, time);
        }
        for (key, (edge_count, time)) in visitor.callees {
            add_edge(&mut callees, key, edge_count, time);
        }
        // Self time is inclusive time less the clipped time of direct
        // children, which is exactly the callee total.
        let children = callees.values().map(|(_, time)| *time).sum::<u64>();
        Ok(self.butterfly_result(
            scope.matched,
            range,
            (count, inclusive, inclusive.saturating_sub(children)),
            callers,
            callees,
            query.limit,
        ))
    }

    fn butterfly_result(
        &self,
        matched: ScopeMatch,
        range: CycleRange,
        (count, inclusive, self_time): (u64, u64, u64),
        callers: EdgeMap,
        callees: EdgeMap,
        limit: usize,
    ) -> ButterflyResult {
        let catalog = self.catalog().expect("catalog was loaded by the query");
        let limit = limit.clamp(1, MAX_EDGE_ROWS);
        let frequency = self.frequency();
        let (caller_count, callers_truncated, callers) =
            edge_rows(callers, catalog, limit, frequency);
        let (callee_count, callees_truncated, callees) =
            edge_rows(callees, catalog, limit, frequency);
        ButterflyResult {
            scope: matched,
            range,
            instance_count: count,
            inclusive_cycles: inclusive,
            self_cycles: self_time,
            inclusive_ms: cycles_ms(inclusive, frequency),
            self_ms: cycles_ms(self_time, frequency),
            caller_count,
            callers_truncated,
            callers,
            callee_count,
            callees_truncated,
            callees,
        }
    }

    /// Call tree of one thread over a range, grouped by timer per call path.
    pub fn call_tree(&self, query: &CallTreeQuery) -> Result<CallTreeResult, IndexError> {
        let range = query.range;
        if range.start_cycle >= range.end_cycle {
            return Err(IndexError::InvalidQuery(
                "range start must precede its end".into(),
            ));
        }
        let thread = *self
            .selected_threads(Some(query.thread_id))?
            .first()
            .expect("selected thread exists");
        let catalog = self.catalog()?;
        let window = self.window(thread, range.start_cycle, range.end_cycle)?;
        let ordinals = window.clone().collect::<Vec<_>>();
        let loaded = self.load_pages(&ordinals)?;
        let mut pages = loaded.pages.into_iter();
        let mut tree = TreeVisitor {
            catalog,
            resolver: &loaded.resolver,
            range,
            nodes: vec![TreeNode::root()],
            lookup: FxHashMap::default(),
            stack: Vec::new(),
            overflow: false,
        };
        walk_pages(
            |_: &[WalkFrame]| {
                Ok::<_, IndexError>(
                    pages
                        .next()
                        .map_or(NextPage::Stop(RunEnd::Flush), NextPage::Page),
                )
            },
            range.start_cycle,
            range.end_cycle,
            &mut tree,
        )?;
        if tree.overflow {
            return Err(IndexError::ResourceLimit(format!(
                "call tree exceeds {MAX_TREE_NODES} distinct call paths; narrow the range"
            )));
        }
        Ok(tree.into_result(query, thread, self.frequency()))
    }

    /// Unbounded per-spec call tree totals `(count, inclusive, self)` for
    /// verification against timer statistics.
    pub(crate) fn call_tree_spec_totals(
        &self,
        range: CycleRange,
        thread_id: u16,
    ) -> Result<FxHashMap<u32, (u64, u64, u64)>, IndexError> {
        let result = self.call_tree(&CallTreeQuery {
            range,
            thread_id,
            max_depth: usize::MAX,
            max_children: usize::MAX,
            max_nodes: usize::MAX,
        })?;
        let mut totals = FxHashMap::default();
        let mut stack = result.roots.iter().collect::<Vec<_>>();
        while let Some(node) = stack.pop() {
            let entry = totals.entry(node.spec_id).or_insert((0, 0, 0));
            entry.0 += node.count;
            entry.1 += node.inclusive_cycles;
            entry.2 += node.self_cycles;
            stack.extend(node.children.iter());
        }
        Ok(totals)
    }
}

struct Run<P> {
    last_ordinal: usize,
    pages: Vec<P>,
}

/// Split sorted ordinals and their pages into runs of consecutive ordinals.
fn runs<P>(ordinals: &[usize], pages: Vec<P>) -> Vec<Run<P>> {
    let mut runs: Vec<Run<P>> = Vec::new();
    for (&ordinal, page) in ordinals.iter().zip(pages) {
        match runs.last_mut() {
            Some(run) if run.last_ordinal + 1 == ordinal => {
                run.last_ordinal = ordinal;
                run.pages.push(page);
            }
            _ => runs.push(Run {
                last_ordinal: ordinal,
                pages: vec![page],
            }),
        }
    }
    runs
}

/// Instances of frequent specs found by walking their pages.
struct InstanceVisitor<'a> {
    resolver: &'a RefCell<Resolver>,
    targets: &'a FxHashSet<u32>,
    range: Option<CycleRange>,
    thread_id: u16,
    limit: usize,
    max_ancestors: usize,
    heap: BinaryHeap<Candidate>,
    count: u64,
    total: u64,
}

/// What an instance walk found, detached from the walk's borrows.
struct WalkedInstances {
    heap: BinaryHeap<Candidate>,
    count: u64,
    total: u64,
}

impl InstanceVisitor<'_> {
    fn detach(self) -> WalkedInstances {
        WalkedInstances {
            heap: self.heap,
            count: self.count,
            total: self.total,
        }
    }
}

impl ScopeVisitor for InstanceVisitor<'_> {
    fn close(&mut self, ancestors: &[WalkFrame], frame: &WalkFrame, end: u64, terminated: bool) {
        let resolver = self.resolver.borrow();
        let spec_id = resolver.resolve(frame.timer);
        if !self.targets.contains(&spec_id)
            || self
                .range
                .is_some_and(|range| !range.overlaps(frame.begin, end))
        {
            return;
        }
        let facts = InstanceFacts {
            thread_id: self.thread_id,
            begin: frame.begin,
            end,
            depth: ancestors.len() as u32,
            parent: ancestors
                .last()
                .map(|parent| resolver.resolve(parent.timer)),
            children: frame.children,
            has_children: false,
            terminated,
        };
        self.count += 1;
        self.total = self.total.saturating_add(facts.duration());
        let probe = Candidate::new(facts, spec_id);
        if self.heap.len() >= self.limit && self.heap.peek().is_some_and(|worst| probe >= *worst) {
            return;
        }
        let candidate = Candidate {
            ancestors: Some(nearest_ancestors(&resolver, ancestors, self.max_ancestors)),
            ..probe
        };
        keep(&mut self.heap, self.limit, candidate);
    }
}

/// Records the stack under one instance when it opens.
struct AncestorFinder<'a> {
    resolver: &'a Resolver,
    begin: u64,
    depth: usize,
    spec_id: u32,
    max_ancestors: usize,
    found: Option<(Vec<u32>, bool)>,
}

impl ScopeVisitor for AncestorFinder<'_> {
    fn open(&mut self, ancestors: &[WalkFrame], frame: &WalkFrame) {
        if self.found.is_none()
            && frame.begin == self.begin
            && ancestors.len() == self.depth
            && self.resolver.resolve(frame.timer) == self.spec_id
        {
            self.found = Some(nearest_ancestors(
                self.resolver,
                ancestors,
                self.max_ancestors,
            ));
        }
    }

    fn close(&mut self, _: &[WalkFrame], _: &WalkFrame, _: u64, _: bool) {}
}

struct ButterflyVisitor<'a> {
    resolver: &'a Resolver,
    /// Specs without rows: their instances are counted by the walk.
    frequent: &'a FxHashSet<u32>,
    /// Every selected spec: their direct children are callees.
    all: &'a FxHashSet<u32>,
    range: CycleRange,
    whole: bool,
    count: u64,
    inclusive: u64,
    callers: EdgeMap,
    callees: EdgeMap,
}

impl ScopeVisitor for ButterflyVisitor<'_> {
    fn close(&mut self, ancestors: &[WalkFrame], frame: &WalkFrame, end: u64, _terminated: bool) {
        if !(self.whole || self.range.overlaps(frame.begin, end)) {
            return;
        }
        let spec_id = self.resolver.resolve(frame.timer);
        let parent = ancestors
            .last()
            .map(|parent| self.resolver.resolve(parent.timer));
        let clipped = if self.whole {
            end.saturating_sub(frame.begin)
        } else {
            self.range.clip(frame.begin, end)
        };
        if self.frequent.contains(&spec_id) {
            self.count += 1;
            self.inclusive = self.inclusive.saturating_add(clipped);
            add_edge(&mut self.callers, parent, 1, clipped);
        }
        if parent.is_some_and(|parent| self.all.contains(&parent)) {
            add_edge(&mut self.callees, Some(spec_id), 1, clipped);
        }
    }
}

fn edge_rows(
    edges: EdgeMap,
    catalog: &LoadedCatalog,
    limit: usize,
    frequency: Option<u64>,
) -> (u64, bool, Vec<EdgeRow>) {
    let total = edges.len() as u64;
    let mut rows = edges
        .into_iter()
        .map(|(spec_id, (count, inclusive))| EdgeRow {
            spec_id,
            name: spec_id.map_or_else(|| "<thread root>".to_owned(), |id| catalog.spec_name(id)),
            count,
            inclusive_cycles: inclusive,
            inclusive_ms: cycles_ms(inclusive, frequency),
        })
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| {
        right
            .inclusive_cycles
            .cmp(&left.inclusive_cycles)
            .then_with(|| right.count.cmp(&left.count))
            .then_with(|| left.spec_id.cmp(&right.spec_id))
    });
    let truncated = rows.len() > limit;
    rows.truncate(limit);
    (total, truncated, rows)
}

#[derive(Clone, Debug)]
struct TreeNode {
    spec_id: u32,
    count: u64,
    inclusive: u64,
    self_time: u64,
    children: Vec<u32>,
}

impl TreeNode {
    fn root() -> Self {
        Self {
            spec_id: u32::MAX,
            count: 0,
            inclusive: 0,
            self_time: 0,
            children: Vec::new(),
        }
    }
}

struct TreeVisitor<'a> {
    catalog: &'a LoadedCatalog,
    resolver: &'a Resolver,
    range: CycleRange,
    nodes: Vec<TreeNode>,
    lookup: FxHashMap<(u32, u32), u32>,
    /// Node of each open scope, parallel to the walk stack.
    stack: Vec<u32>,
    overflow: bool,
}

impl ScopeVisitor for TreeVisitor<'_> {
    fn reset(&mut self) {
        self.stack.clear();
    }

    fn open(&mut self, _ancestors: &[WalkFrame], frame: &WalkFrame) {
        let parent = self.stack.last().copied().unwrap_or(0);
        let spec_id = self.resolver.resolve(frame.timer);
        let node = match self.lookup.get(&(parent, spec_id)) {
            Some(node) => *node,
            None if self.nodes.len() >= MAX_TREE_NODES => {
                self.overflow = true;
                parent
            }
            None => {
                let node = self.nodes.len() as u32;
                self.nodes.push(TreeNode {
                    spec_id,
                    ..TreeNode::root()
                });
                self.nodes[parent as usize].children.push(node);
                self.lookup.insert((parent, spec_id), node);
                node
            }
        };
        self.stack.push(node);
    }

    fn close(&mut self, _ancestors: &[WalkFrame], frame: &WalkFrame, end: u64, _terminated: bool) {
        let Some(node) = self.stack.pop() else {
            return;
        };
        if !self.range.overlaps(frame.begin, end) {
            return;
        }
        let clipped = self.range.clip(frame.begin, end);
        let node = &mut self.nodes[node as usize];
        node.count += 1;
        node.inclusive = node.inclusive.saturating_add(clipped);
        node.self_time = node
            .self_time
            .saturating_add(clipped.saturating_sub(frame.children));
    }
}

impl TreeVisitor<'_> {
    fn into_result(
        self,
        query: &CallTreeQuery,
        thread: &ThreadEntry,
        frequency: Option<u64>,
    ) -> CallTreeResult {
        let node_count = self.nodes[1..].iter().filter(|node| node.count > 0).count() as u64;
        let mut budget = query.max_nodes;
        let (roots, omitted, _) = self.emit(0, 0, query, &mut budget, frequency);
        let inclusive = self.nodes[0]
            .children
            .iter()
            .map(|child| self.nodes[*child as usize].inclusive)
            .sum::<u64>();
        let returned_nodes = (query.max_nodes - budget) as u64;
        CallTreeResult {
            range: query.range,
            thread_id: thread.thread_id,
            thread_name: thread.name.clone(),
            inclusive_cycles: inclusive,
            inclusive_ms: cycles_ms(inclusive, frequency),
            node_count,
            returned_nodes,
            truncated: omitted > 0 || returned_nodes < node_count,
            roots,
        }
    }

    /// Children of `node`, heaviest first, within the depth, width and node
    /// budgets. Returns the emitted children, how many were omitted, and
    /// their omitted inclusive time.
    fn emit(
        &self,
        node: u32,
        depth: usize,
        query: &CallTreeQuery,
        budget: &mut usize,
        frequency: Option<u64>,
    ) -> (Vec<CallTreeNode>, u64, u64) {
        let mut children = self.nodes[node as usize]
            .children
            .iter()
            .map(|child| (*child, &self.nodes[*child as usize]))
            .filter(|(_, child)| child.count > 0)
            .collect::<Vec<_>>();
        children.sort_by(|left, right| {
            right
                .1
                .inclusive
                .cmp(&left.1.inclusive)
                .then_with(|| left.1.spec_id.cmp(&right.1.spec_id))
        });
        let mut emitted = Vec::new();
        let mut omitted = 0_u64;
        let mut omitted_inclusive = 0_u64;
        for (index, (child_id, child)) in children.into_iter().enumerate() {
            if depth >= query.max_depth || index >= query.max_children || *budget == 0 {
                omitted += 1;
                omitted_inclusive = omitted_inclusive.saturating_add(child.inclusive);
                continue;
            }
            *budget -= 1;
            let (grandchildren, child_omitted, child_omitted_inclusive) =
                self.emit(child_id, depth + 1, query, budget, frequency);
            emitted.push(CallTreeNode {
                spec_id: child.spec_id,
                name: self.catalog.spec_name(child.spec_id),
                count: child.count,
                inclusive_cycles: child.inclusive,
                self_cycles: child.self_time,
                inclusive_ms: cycles_ms(child.inclusive, frequency),
                self_ms: cycles_ms(child.self_time, frequency),
                children: grandchildren,
                omitted_children: child_omitted,
                omitted_inclusive_cycles: child_omitted_inclusive,
            });
        }
        (emitted, omitted, omitted_inclusive)
    }
}
