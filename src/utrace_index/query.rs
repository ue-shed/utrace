//! Scope queries that have no in-memory equivalent: every instance of a
//! scope, its callers and callees, and a bounded call tree.
//!
//! Instance and caller/callee queries read only pages the scope postings
//! list: pages where the scope begins or was already open at the page start.
//! Any instance closes in such a page, and any direct child of an instance
//! closes in one, so these pages are complete for both questions.

use std::collections::BinaryHeap;

use rustc_hash::{FxHashMap, FxHashSet};

use super::IndexError;
use super::format::{PostingsEntry, ThreadEntry};
use super::model::{
    ButterflyQuery, ButterflyResult, CallTreeNode, CallTreeQuery, CallTreeResult, CycleRange,
    EdgeRow, InstanceQuery, InstancesResult, MAX_ROW_LIMIT, ScopeInstance, ScopeMatch,
    ScopeSelector, cycles_ms,
};
use super::reader::TraceIndex;
use super::source::RangeSource;
use crate::utrace_monotonic_timeline::CpuTimerRef;
use crate::utrace_monotonic_timeline::persist::{
    LoadedCatalog, NextPage, RunEnd, ScopeVisitor, WalkFrame, walk_pages,
};

/// Hard cap on call tree nodes kept while aggregating one range.
const MAX_TREE_NODES: usize = 1_000_000;
/// Callers or callees listed when a query asks for more than this.
const MAX_EDGE_ROWS: usize = 1_000;

/// Spec ids a selector names and the postings entries listing them.
pub(crate) struct ResolvedScope {
    pub(crate) matched: ScopeMatch,
    pub(crate) entries: Vec<PostingsEntry>,
    pub(crate) targets: TargetSet,
}

/// Timers that resolve to the selected specs, precomputed so the walk tests
/// membership without a catalog lookup per scope.
pub(crate) struct TargetSet {
    specs: FxHashSet<u32>,
    metadata: FxHashSet<u32>,
    /// Unresolved metadata maps to `u32::MAX`; resolve when that is selected.
    unresolved_selected: bool,
}

impl TargetSet {
    fn new(catalog: &LoadedCatalog, specs: FxHashSet<u32>) -> Self {
        Self {
            metadata: catalog.metadata_ids_of(&specs),
            unresolved_selected: specs.contains(&u32::MAX),
            specs,
        }
    }

    fn contains(&self, catalog: &LoadedCatalog, timer: CpuTimerRef) -> bool {
        match timer {
            CpuTimerRef::Spec(id) => self.specs.contains(&id),
            CpuTimerRef::Metadata(id) => {
                self.metadata.contains(&id)
                    || (self.unresolved_selected && catalog.resolve_spec(timer) == u32::MAX)
            }
        }
    }
}

impl<S: RangeSource> TraceIndex<S> {
    pub(crate) fn resolve_scope(
        &self,
        selector: &ScopeSelector,
    ) -> Result<ResolvedScope, IndexError> {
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
        let postings = self.postings_directory()?;
        let entries = spec_ids
            .iter()
            .filter_map(|id| {
                postings
                    .binary_search_by_key(id, |entry| entry.spec_id)
                    .ok()
                    .map(|index| postings[index])
            })
            .collect::<Vec<_>>();
        let matched = ScopeMatch {
            names: spec_ids.iter().map(|id| catalog.spec_name(*id)).collect(),
            trace_begin_count: entries.iter().map(|entry| entry.begin_count).sum(),
            postings_page_count: entries
                .iter()
                .map(|entry| u64::from(entry.page_count))
                .sum(),
            spec_ids: spec_ids.clone(),
        };
        Ok(ResolvedScope {
            matched,
            entries,
            targets: TargetSet::new(catalog, spec_ids.into_iter().collect()),
        })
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

    fn full_range(&self) -> CycleRange {
        let info = self.info();
        CycleRange::new(
            info.begin_cycle.unwrap_or(0),
            info.end_cycle.unwrap_or(0).saturating_add(1),
        )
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
        let range = query.range.unwrap_or_else(|| self.full_range());
        if range.start_cycle >= range.end_cycle {
            return Err(IndexError::InvalidQuery(
                "range start must precede its end".into(),
            ));
        }
        let scope = self.resolve_scope(&query.scope)?;
        let catalog = self.catalog()?;
        let walk_end = self.info().end_cycle.unwrap_or(0);
        let mut visitor = InstanceVisitor {
            catalog,
            targets: &scope.targets,
            range,
            thread_id: 0,
            limit,
            max_ancestors: query.max_ancestors,
            heap: BinaryHeap::new(),
            count: 0,
            total: 0,
        };
        let candidates = self.postings_pages(&scope.entries)?;
        // Plan every thread first so all listed pages arrive in one round trip.
        let directory = self.directory()?;
        let mut plans = Vec::new();
        for thread in self.selected_threads(query.thread_id)? {
            let thread_pages =
                thread.first_page as usize..(thread.first_page + thread.page_count) as usize;
            // An instance overlapping the range closes in a listed page that
            // ends after the range start. Listed pages inside the range cover
            // instances closing there; an instance still open at the range end
            // is on the initial stack of the first listed page after it, and
            // later pages are fetched only while such an instance is open.
            let mut selected = Vec::new();
            for ordinal in candidates
                .iter()
                .copied()
                .filter(|ordinal| thread_pages.contains(ordinal))
            {
                let page = &directory[ordinal];
                if page.begin_cycle >= range.end_cycle {
                    selected.push(ordinal);
                    break;
                }
                if page.end_cycle >= range.start_cycle {
                    selected.push(ordinal);
                }
            }
            plans.push((thread.thread_id, thread_pages, selected));
        }
        let all = plans
            .iter()
            .flat_map(|(_, _, selected)| selected.iter().copied())
            .collect::<Vec<_>>();
        let mut loaded = self.load_pages(&all)?.into_iter();
        for (thread_id, thread_pages, selected) in plans {
            visitor.thread_id = thread_id;
            let pages = loaded.by_ref().take(selected.len()).collect();
            for run in runs(&selected, pages) {
                let last = run.last_ordinal;
                let mut prefetched = run.pages.into_iter();
                let mut next = last + 1;
                walk_pages(
                    |stack: &[WalkFrame]| {
                        if let Some(page) = prefetched.next() {
                            return Ok(NextPage::Page(page));
                        }
                        if next >= thread_pages.end {
                            return Ok(NextPage::Stop(RunEnd::Flush));
                        }
                        let pending = stack.iter().any(|frame| {
                            frame.begin < range.end_cycle
                                && scope.targets.contains(catalog, frame.timer)
                        });
                        if !pending {
                            return Ok(NextPage::Stop(RunEnd::Discard));
                        }
                        let page = self.load_pages(&[next])?.pop().expect("one page requested");
                        next += 1;
                        Ok::<_, IndexError>(NextPage::Page(page))
                    },
                    0,
                    walk_end,
                    &mut visitor,
                )?;
            }
        }
        let frequency = self.frequency();
        let mut instances = visitor
            .heap
            .into_sorted_vec()
            .into_iter()
            .map(|candidate| candidate.into_instance(catalog, frequency))
            .collect::<Vec<_>>();
        instances.truncate(limit);
        Ok(InstancesResult {
            scope: scope.matched,
            range: query.range,
            instance_count: visitor.count,
            total_duration_cycles: visitor.total,
            total_duration_ms: cycles_ms(visitor.total, frequency),
            truncated: visitor.count > instances.len() as u64,
            instances,
        })
    }

    /// Callers and callees of a scope, with time clipped to the range.
    pub fn butterfly(&self, query: &ButterflyQuery) -> Result<ButterflyResult, IndexError> {
        let range = query.range.unwrap_or_else(|| self.full_range());
        if range.start_cycle >= range.end_cycle {
            return Err(IndexError::InvalidQuery(
                "range start must precede its end".into(),
            ));
        }
        let scope = self.resolve_scope(&query.scope)?;
        let catalog = self.catalog()?;
        let mut visitor = ButterflyVisitor {
            catalog,
            targets: &scope.targets,
            range,
            count: 0,
            inclusive: 0,
            self_time: 0,
            callers: FxHashMap::default(),
            callees: FxHashMap::default(),
        };
        let candidates = self.postings_pages(&scope.entries)?;
        let mut plans = Vec::new();
        for thread in self.selected_threads(query.thread_id)? {
            let window = self.window(thread, range.start_cycle, range.end_cycle)?;
            let selected = candidates
                .iter()
                .copied()
                .filter(|ordinal| window.contains(ordinal))
                .collect::<Vec<_>>();
            plans.push((window, selected));
        }
        let all = plans
            .iter()
            .flat_map(|(_, selected)| selected.iter().copied())
            .collect::<Vec<_>>();
        let mut loaded = self.load_pages(&all)?.into_iter();
        for (window, selected) in plans {
            let pages = loaded.by_ref().take(selected.len()).collect();
            for run in runs(&selected, pages) {
                // A run that reaches the window end is clipped there; one
                // followed by an unlisted page cannot hold an open instance.
                let run_end = if run.last_ordinal + 1 == window.end {
                    RunEnd::Flush
                } else {
                    RunEnd::Discard
                };
                let mut pages = run.pages.into_iter();
                walk_pages(
                    |_: &[WalkFrame]| {
                        Ok::<_, IndexError>(
                            pages.next().map_or(NextPage::Stop(run_end), NextPage::Page),
                        )
                    },
                    range.start_cycle,
                    range.end_cycle,
                    &mut visitor,
                )?;
            }
        }
        let limit = query.limit.clamp(1, MAX_EDGE_ROWS);
        let frequency = self.frequency();
        let (caller_count, callers_truncated, callers) =
            edge_rows(visitor.callers, catalog, limit, frequency);
        let (callee_count, callees_truncated, callees) =
            edge_rows(visitor.callees, catalog, limit, frequency);
        Ok(ButterflyResult {
            scope: scope.matched,
            range,
            instance_count: visitor.count,
            inclusive_cycles: visitor.inclusive,
            self_cycles: visitor.self_time,
            inclusive_ms: cycles_ms(visitor.inclusive, frequency),
            self_ms: cycles_ms(visitor.self_time, frequency),
            caller_count,
            callers_truncated,
            callers,
            callee_count,
            callees_truncated,
            callees,
        })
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
        let mut pages = self.load_pages(&ordinals)?.into_iter();
        let mut tree = TreeVisitor {
            catalog,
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

#[derive(Clone, Debug, Eq, PartialEq)]
struct InstanceCandidate {
    duration: u64,
    begin: u64,
    end: u64,
    thread_id: u16,
    spec_id: u32,
    terminated: bool,
    depth: u32,
    ancestors: Vec<u32>,
    ancestors_truncated: bool,
}

impl Ord for InstanceCandidate {
    /// Longer first, then earlier, then thread order.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .duration
            .cmp(&self.duration)
            .then_with(|| self.begin.cmp(&other.begin))
            .then_with(|| self.thread_id.cmp(&other.thread_id))
            .then_with(|| self.depth.cmp(&other.depth))
            .then_with(|| self.spec_id.cmp(&other.spec_id))
    }
}

impl PartialOrd for InstanceCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl InstanceCandidate {
    fn into_instance(self, catalog: &LoadedCatalog, frequency: Option<u64>) -> ScopeInstance {
        ScopeInstance {
            thread_id: self.thread_id,
            spec_id: self.spec_id,
            name: catalog.spec_name(self.spec_id),
            begin_cycle: self.begin,
            end_cycle: self.end,
            duration_cycles: self.duration,
            duration_ms: cycles_ms(self.duration, frequency),
            terminated: self.terminated,
            depth: self.depth,
            ancestors: self
                .ancestors
                .iter()
                .map(|id| catalog.spec_name(*id))
                .collect(),
            ancestors_truncated: self.ancestors_truncated,
        }
    }
}

struct InstanceVisitor<'a> {
    catalog: &'a LoadedCatalog,
    targets: &'a TargetSet,
    range: CycleRange,
    thread_id: u16,
    limit: usize,
    max_ancestors: usize,
    /// Max-heap in longest-first order: the top is the worst kept instance.
    heap: BinaryHeap<InstanceCandidate>,
    count: u64,
    total: u64,
}

impl ScopeVisitor for InstanceVisitor<'_> {
    fn close(&mut self, ancestors: &[WalkFrame], frame: &WalkFrame, end: u64, terminated: bool) {
        if !self.targets.contains(self.catalog, frame.timer) {
            return;
        }
        let spec_id = self.catalog.resolve_spec(frame.timer);
        let in_range = self.range.overlaps(frame.begin, end)
            || (frame.begin == end
                && frame.begin >= self.range.start_cycle
                && frame.begin < self.range.end_cycle);
        if !in_range {
            return;
        }
        let duration = end.saturating_sub(frame.begin);
        self.count += 1;
        self.total = self.total.saturating_add(duration);
        let probe = InstanceCandidate {
            duration,
            begin: frame.begin,
            end,
            thread_id: self.thread_id,
            spec_id,
            terminated,
            depth: ancestors.len() as u32,
            ancestors: Vec::new(),
            ancestors_truncated: false,
        };
        if self.heap.len() >= self.limit && self.heap.peek().is_some_and(|worst| probe >= *worst) {
            return;
        }
        let keep = ancestors.len().min(self.max_ancestors);
        let candidate = InstanceCandidate {
            ancestors: ancestors[ancestors.len() - keep..]
                .iter()
                .map(|ancestor| self.catalog.resolve_spec(ancestor.timer))
                .collect(),
            ancestors_truncated: keep < ancestors.len(),
            ..probe
        };
        if self.heap.len() >= self.limit {
            self.heap.pop();
        }
        self.heap.push(candidate);
    }
}

/// `None` keys are the thread root.
type EdgeMap = FxHashMap<Option<u32>, (u64, u64)>;

struct ButterflyVisitor<'a> {
    catalog: &'a LoadedCatalog,
    targets: &'a TargetSet,
    range: CycleRange,
    count: u64,
    inclusive: u64,
    self_time: u64,
    callers: EdgeMap,
    callees: EdgeMap,
}

impl ScopeVisitor for ButterflyVisitor<'_> {
    fn close(&mut self, ancestors: &[WalkFrame], frame: &WalkFrame, end: u64, _terminated: bool) {
        if !self.range.overlaps(frame.begin, end) {
            return;
        }
        let is_target = self.targets.contains(self.catalog, frame.timer);
        let parent = ancestors.last().map(|parent| parent.timer);
        let parent_is_target =
            parent.is_some_and(|parent| self.targets.contains(self.catalog, parent));
        if !is_target && !parent_is_target {
            return;
        }
        let clipped = self.range.clip(frame.begin, end);
        let parent = parent.map(|parent| self.catalog.resolve_spec(parent));
        if is_target {
            self.count += 1;
            self.inclusive = self.inclusive.saturating_add(clipped);
            self.self_time = self
                .self_time
                .saturating_add(clipped.saturating_sub(frame.children));
            let caller = self.callers.entry(parent).or_default();
            caller.0 += 1;
            caller.1 = caller.1.saturating_add(clipped);
        }
        if parent_is_target {
            let spec_id = self.catalog.resolve_spec(frame.timer);
            let callee = self.callees.entry(Some(spec_id)).or_default();
            callee.0 += 1;
            callee.1 = callee.1.saturating_add(clipped);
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
        let spec_id = self.catalog.resolve_spec(frame.timer);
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
