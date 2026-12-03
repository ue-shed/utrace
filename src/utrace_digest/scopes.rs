//! Streaming CPU scope aggregation.
//!
//! The provider pass pairs enters and leaves per thread and forwards them
//! here in per-thread cycle order. Each thread keeps its own open-scope
//! stack, so:
//!
//! - self time accrues to the scope on top of the stack for every gap
//!   between consecutive events on that thread;
//! - inclusive time is added when the outermost open occurrence of a name
//!   closes, so a scope that recurses into itself is not double counted;
//! - calls count every completed occurrence, recursive ones included.
//!
//! Time is split exactly at segment (regime) boundaries. Nothing per interval
//! is retained: memory is bounded by distinct names, call paths and stack
//! depth, each of which is capped.

use std::cell::RefCell;

use rustc_hash::FxHashMap;

use crate::utrace_monotonic_timeline::{
    CpuMonotonicTimelineSink, CpuTimelineCatalogSink, CpuTimerRef,
};

/// Open scopes tracked per thread; deeper scopes fold into their ancestor.
pub(super) const MAX_STACK_DEPTH: usize = 1_024;
/// Call-tree depth; deeper scopes fold into one depth-limit node.
pub(super) const MAX_TREE_DEPTH: usize = 256;
/// Call-tree nodes per thread; new paths beyond it fold into their parent.
pub(super) const MAX_TREE_NODES: usize = 250_000;
/// Self-nesting depth from which the deepest outermost call of a scope is
/// remembered per segment. Shallower recursion is common and not recorded.
pub(super) const RECURSION_RECORD_MIN_DEPTH: u32 = 8;
const NO_NODE: u32 = u32::MAX;
pub(super) const ROOT_NODE: u32 = 0;
const DEPTH_LIMIT_KEY: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) struct NameId(u32);

impl NameId {
    pub(super) fn index(self) -> usize {
        self.0 as usize
    }
}

/// What a thread is doing while a scope is on top of its stack, by the
/// scope-name rules `WAITING_RULE` and `LOOKING_FOR_WORK_RULE`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum ScopeClass {
    Work,
    Waiting,
    LookingForWork,
}

pub(super) const WAITING_RULE: &str = "name starts with Wait or Sleep, or contains ::Wait, _Wait, WaitFor, WaitUntil, ::Sleep or MaxTickRate";
pub(super) const LOOKING_FOR_WORK_RULE: &str = "name contains LookingForWork or LookForWork";

impl ScopeClass {
    pub(super) fn classify(name: &str) -> Self {
        if name.contains("LookingForWork") || name.contains("LookForWork") {
            Self::LookingForWork
        } else if name.starts_with("Wait")
            || name.starts_with("Sleep")
            || [
                "::Wait",
                "_Wait",
                "WaitFor",
                "WaitUntil",
                "::Sleep",
                "MaxTickRate",
            ]
            .iter()
            .any(|pattern| name.contains(pattern))
        {
            Self::Waiting
        } else {
            Self::Work
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct NameTable {
    names: Vec<String>,
    classes: Vec<ScopeClass>,
    by_name: FxHashMap<String, NameId>,
}

impl NameTable {
    pub(super) fn intern(&mut self, name: &str) -> NameId {
        if let Some(id) = self.by_name.get(name) {
            return *id;
        }
        let id = NameId(u32::try_from(self.names.len()).expect("names are bounded by the catalog"));
        self.names.push(name.to_owned());
        self.classes.push(ScopeClass::classify(name));
        self.by_name.insert(name.to_owned(), id);
        id
    }

    pub(super) fn name(&self, id: NameId) -> &str {
        &self.names[id.index()]
    }

    pub(super) fn class(&self, id: NameId) -> ScopeClass {
        self.classes[id.index()]
    }
}

/// Half-open cycle boundaries `[b0, b1), [b1, b2), ...`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Segments {
    bounds: Vec<u64>,
}

impl Segments {
    pub(super) fn new(bounds: Vec<u64>) -> Self {
        assert!(bounds.len() >= 2, "at least one segment");
        assert!(
            bounds.windows(2).all(|pair| pair[0] <= pair[1]),
            "segment bounds ascend"
        );
        Self { bounds }
    }

    pub(super) fn count(&self) -> usize {
        self.bounds.len() - 1
    }

    pub(super) fn bounds(&self) -> &[u64] {
        &self.bounds
    }

    fn index_of(&self, cycle: u64) -> Option<usize> {
        let last = *self.bounds.last().expect("non-empty");
        if cycle < self.bounds[0] || cycle >= last {
            return None;
        }
        Some(self.bounds.partition_point(|bound| *bound <= cycle) - 1)
    }

    fn for_each_overlap(&self, start: u64, end: u64, mut visit: impl FnMut(usize, u64)) {
        let low = start.max(self.bounds[0]);
        let high = end.min(*self.bounds.last().expect("non-empty"));
        if low >= high {
            return;
        }
        let mut segment = self.bounds.partition_point(|bound| *bound <= low) - 1;
        let mut cursor = low;
        while cursor < high {
            let segment_end = self.bounds[segment + 1].min(high);
            if segment_end > cursor {
                visit(segment, segment_end - cursor);
            }
            cursor = segment_end;
            segment += 1;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct ScopeTotals {
    pub(super) calls: u64,
    pub(super) inclusive: u64,
    pub(super) self_cycles: u64,
}

impl ScopeTotals {
    pub(super) fn add(&mut self, other: Self) {
        self.calls += other.calls;
        self.inclusive += other.inclusive;
        self.self_cycles += other.self_cycles;
    }

    pub(super) fn is_empty(self) -> bool {
        self.calls == 0 && self.inclusive == 0 && self.self_cycles == 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum NodeLabel {
    Root,
    Scope(NameId),
    DepthLimit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TreeNode {
    pub(super) parent: u32,
    pub(super) label: NodeLabel,
    pub(super) depth: u16,
}

/// Call-path aggregate. Node statistics are stored per segment.
#[derive(Debug)]
pub(super) struct CallTree {
    pub(super) nodes: Vec<TreeNode>,
    children: FxHashMap<(u32, u32), u32>,
    /// `node * segments + segment`.
    pub(super) stats: Vec<ScopeTotals>,
    pub(super) depth_folds: u64,
    pub(super) node_cap_folds: u64,
    segments: usize,
}

impl CallTree {
    fn new(segments: usize) -> Self {
        Self {
            nodes: vec![TreeNode {
                parent: ROOT_NODE,
                label: NodeLabel::Root,
                depth: 0,
            }],
            children: FxHashMap::default(),
            stats: vec![ScopeTotals::default(); segments],
            depth_folds: 0,
            node_cap_folds: 0,
            segments,
        }
    }

    pub(super) fn stats(&self, node: u32, segment: usize) -> ScopeTotals {
        self.stats[node as usize * self.segments + segment]
    }

    /// Node for `name` entered under `parent`, and whether this occurrence
    /// owns it (adds calls and inclusive time when it closes).
    fn enter(&mut self, parent: u32, name: NameId) -> (u32, bool) {
        let parent_node = self.nodes[parent as usize];
        if parent_node.label == NodeLabel::DepthLimit {
            self.depth_folds += 1;
            return (parent, false);
        }
        let depth = parent_node.depth + 1;
        let (label, key) = if usize::from(depth) > MAX_TREE_DEPTH {
            (NodeLabel::DepthLimit, DEPTH_LIMIT_KEY)
        } else {
            (NodeLabel::Scope(name), name.0)
        };
        if let Some(node) = self.children.get(&(parent, key)) {
            return (*node, true);
        }
        if self.nodes.len() >= MAX_TREE_NODES {
            self.node_cap_folds += 1;
            return (parent, false);
        }
        let node = u32::try_from(self.nodes.len()).expect("bounded by MAX_TREE_NODES");
        self.nodes.push(TreeNode {
            parent,
            label,
            depth,
        });
        self.stats
            .extend(std::iter::repeat_n(ScopeTotals::default(), self.segments));
        self.children.insert((parent, key), node);
        (node, true)
    }

    /// Re-parent any closed children of unclosed nodes directly to `ROOT_NODE`
    /// so unclosed scopes never appear as ancestors in emitted call trees.
    fn drop_unclosed_ancestors(&mut self, unclosed: &[u32]) {
        if unclosed.is_empty() {
            return;
        }
        let mut is_unclosed = vec![false; self.nodes.len()];
        for &node in unclosed {
            if let Some(slot) = is_unclosed.get_mut(node as usize) {
                *slot = true;
            }
        }
        // Only remove nodes that have no closed calls of their own; if a node
        // was also entered and closed earlier, keep the node and its closed
        // stats intact.
        for (node, flag) in is_unclosed.iter_mut().enumerate().skip(1) {
            if !*flag {
                continue;
            }
            let base = node * self.segments;
            let has_closed = self.stats[base..base + self.segments]
                .iter()
                .any(|s| !s.is_empty());
            if has_closed {
                *flag = false;
            }
        }
        if !is_unclosed.iter().any(|&flag| flag) {
            return;
        }
        // Nodes are created parent-before-child, so one forward pass computes
        // every surviving node's new parent and depth.
        let mut remapped = vec![ROOT_NODE; self.nodes.len()];
        let mut new_tree = CallTree::new(self.segments);
        new_tree.depth_folds = self.depth_folds;
        new_tree.node_cap_folds = self.node_cap_folds;
        for old_id in 1..self.nodes.len() {
            let node = self.nodes[old_id];
            let parent_new = remapped[node.parent as usize];
            if is_unclosed[old_id] {
                remapped[old_id] = parent_new;
                continue;
            }
            let new_id = match node.label {
                NodeLabel::Root => ROOT_NODE,
                NodeLabel::Scope(name) => new_tree.enter(parent_new, name).0,
                NodeLabel::DepthLimit => {
                    let depth = new_tree.nodes[parent_new as usize].depth + 1;
                    if let Some(&existing) = new_tree.children.get(&(parent_new, DEPTH_LIMIT_KEY)) {
                        existing
                    } else {
                        let id = u32::try_from(new_tree.nodes.len()).unwrap();
                        new_tree.nodes.push(TreeNode {
                            parent: parent_new,
                            label: NodeLabel::DepthLimit,
                            depth,
                        });
                        new_tree
                            .stats
                            .extend(std::iter::repeat_n(ScopeTotals::default(), self.segments));
                        new_tree.children.insert((parent_new, DEPTH_LIMIT_KEY), id);
                        id
                    }
                }
            };
            remapped[old_id] = new_id;
            let old_base = old_id * self.segments;
            let new_base = new_id as usize * self.segments;
            for seg in 0..self.segments {
                new_tree.stats[new_base + seg].add(self.stats[old_base + seg]);
            }
        }
        *self = new_tree;
    }
}

#[derive(Clone, Debug)]
struct OpenScope {
    local: u32,
    node: u32,
    owns_node: bool,
    start: u64,
    /// Self time accrued while this scope is open, committed only when it ends.
    self_cycles: [u64; super::MAX_REGIMES],
    /// Probe-window self time `(window_index, cycles)`, committed only on end.
    probe_self: Vec<(u32, u64)>,
}

/// Per-thread aggregate. `totals` is indexed `local * segments + segment`.
#[derive(Debug)]
pub(super) struct ThreadAggregate {
    last_cycle: u64,
    stack: Vec<OpenScope>,
    overflow_depth: u32,
    unterminated_dropped: u64,
    locals: FxHashMap<NameId, u32>,
    pub(super) local_names: Vec<NameId>,
    /// Per local name: open occurrences now, and the deepest self-nesting of
    /// the current outermost occurrence.
    nesting: Vec<Nesting>,
    pub(super) totals: Vec<ScopeTotals>,
    /// Deepest self-nesting per `(local, segment)` at or above
    /// `RECURSION_RECORD_MIN_DEPTH`; the segment is where the outermost call
    /// began (clipped to the range).
    pub(super) recursion: FxHashMap<(u32, u32), RecursionRecord>,
    /// Per probe window: self time and calls by local name. Empty when this
    /// thread is not probed.
    pub(super) probe_totals: Vec<FxHashMap<u32, ScopeTotals>>,
    /// First probe window that may still overlap this thread's events.
    probe_cursor: usize,
    pub(super) tree: Option<CallTree>,
    pub(super) unmatched_ends: u64,
    pub(super) stack_overflow_scopes: u64,
}

impl ThreadAggregate {
    fn new(with_tree: bool, segments: usize, probe_windows: usize) -> Self {
        Self {
            last_cycle: 0,
            stack: Vec::new(),
            overflow_depth: 0,
            unterminated_dropped: 0,
            locals: FxHashMap::default(),
            local_names: Vec::new(),
            nesting: Vec::new(),
            totals: Vec::new(),
            recursion: FxHashMap::default(),
            probe_totals: if with_tree {
                vec![FxHashMap::default(); probe_windows]
            } else {
                Vec::new()
            },
            probe_cursor: 0,
            tree: with_tree.then(|| CallTree::new(segments)),
            unmatched_ends: 0,
            stack_overflow_scopes: 0,
        }
    }

    pub(super) fn unterminated(&self) -> u64 {
        self.unterminated_dropped + self.stack.len() as u64 + u64::from(self.overflow_depth)
    }

    pub(super) fn set_unterminated_dropped(&mut self, dropped: u64) {
        self.unterminated_dropped = dropped;
    }

    /// Discard scopes still open at end of thread stream without attributing
    /// their self time, and re-parent any closed children in `CallTree`.
    fn finish_unclosed(&mut self) {
        let dropped = self.stack.len() as u64 + u64::from(self.overflow_depth);
        if dropped == 0 {
            return;
        }
        self.unterminated_dropped += dropped;
        if let Some(tree) = self.tree.as_mut() {
            let unclosed_nodes = self
                .stack
                .iter()
                .filter_map(|open| (open.node != NO_NODE && open.owns_node).then_some(open.node))
                .collect::<Vec<_>>();
            tree.drop_unclosed_ancestors(&unclosed_nodes);
        }
        self.stack.clear();
        self.overflow_depth = 0;
    }

    fn local_for(&mut self, name: NameId, segments: usize) -> usize {
        if let Some(local) = self.locals.get(&name) {
            return *local as usize;
        }
        let local = self.local_names.len();
        self.locals
            .insert(name, u32::try_from(local).expect("bounded by names"));
        self.local_names.push(name);
        self.nesting.push(Nesting::default());
        self.totals
            .extend(std::iter::repeat_n(ScopeTotals::default(), segments));
        local
    }

    /// Accrue self time for the gap since the previous event on this thread
    /// into the top open scope; committed to totals only when that scope ends.
    fn advance(&mut self, cycle: u64, segments: &Segments, probes: &[(u64, u64)]) {
        if cycle <= self.last_cycle {
            return;
        }
        let prev_cycle = self.last_cycle;
        let has_probes = !self.probe_totals.is_empty();
        if has_probes {
            // Events arrive in cycle order per thread, so windows that
            // ended before the previous event never overlap again.
            while probes
                .get(self.probe_cursor)
                .is_some_and(|window| window.1 <= prev_cycle)
            {
                self.probe_cursor += 1;
            }
        }
        if let Some(top) = self.stack.last_mut() {
            if has_probes {
                for (window, &(start, end)) in probes.iter().enumerate().skip(self.probe_cursor) {
                    if start >= cycle {
                        break;
                    }
                    let low = start.max(prev_cycle);
                    let high = end.min(cycle);
                    if low < high {
                        let window = u32::try_from(window).expect("probes bounded");
                        let delta = high - low;
                        if let Some(existing) =
                            top.probe_self.iter_mut().find(|(w, _)| *w == window)
                        {
                            existing.1 += delta;
                        } else {
                            top.probe_self.push((window, delta));
                        }
                    }
                }
            }
            segments.for_each_overlap(prev_cycle, cycle, |segment, cycles| {
                top.self_cycles[segment] += cycles;
            });
        }
        self.last_cycle = cycle;
    }

    fn begin(&mut self, cycle: u64, name: NameId, segments: &Segments, probes: &[(u64, u64)]) {
        self.advance(cycle, segments, probes);
        if self.stack.len() >= MAX_STACK_DEPTH {
            self.overflow_depth += 1;
            self.stack_overflow_scopes += 1;
            return;
        }
        let local = self.local_for(name, segments.count());
        let nesting = &mut self.nesting[local];
        nesting.open += 1;
        nesting.deepest = if nesting.open == 1 {
            1
        } else {
            nesting.deepest.max(nesting.open)
        };
        let parent = self.stack.last().map_or(ROOT_NODE, |open| open.node);
        let (node, owns_node) = match self.tree.as_mut() {
            Some(tree) => tree.enter(parent, name),
            None => (NO_NODE, false),
        };
        self.stack.push(OpenScope {
            local: u32::try_from(local).expect("bounded by names"),
            node,
            owns_node,
            start: cycle,
            self_cycles: [0; super::MAX_REGIMES],
            probe_self: Vec::new(),
        });
    }

    fn end(&mut self, cycle: u64, segments: &Segments, probes: &[(u64, u64)]) {
        self.advance(cycle, segments, probes);
        if self.overflow_depth > 0 {
            self.overflow_depth -= 1;
            return;
        }
        let Some(open) = self.stack.pop() else {
            self.unmatched_ends += 1;
            return;
        };
        let count = segments.count();
        let local = open.local as usize;
        let nesting = &mut self.nesting[local];
        nesting.open -= 1;
        let outermost = nesting.open == 0;
        if outermost && nesting.deepest >= RECURSION_RECORD_MIN_DEPTH {
            let depth = nesting.deepest;
            self.record_recursion(open.local, depth, open.start, cycle, segments);
        }
        if !self.probe_totals.is_empty() {
            let first = probes.partition_point(|&(_, end)| end <= open.start);
            for (window, &(start, end)) in probes.iter().enumerate().skip(first) {
                if start > open.start {
                    break;
                }
                if open.start < end {
                    self.probe_totals[window]
                        .entry(open.local)
                        .or_default()
                        .calls += 1;
                }
            }
            for (window, cycles) in open.probe_self {
                self.probe_totals[window as usize]
                    .entry(open.local)
                    .or_default()
                    .self_cycles += cycles;
            }
        }
        for (segment, &cycles) in open.self_cycles[..count].iter().enumerate() {
            if cycles > 0 {
                self.totals[local * count + segment].self_cycles += cycles;
                if let (Some(tree), true) = (self.tree.as_mut(), open.node != NO_NODE) {
                    tree.stats[open.node as usize * count + segment].self_cycles += cycles;
                }
            }
        }
        if let Some(segment) = segments.index_of(open.start) {
            self.totals[local * count + segment].calls += 1;
            if let (Some(tree), true) = (self.tree.as_mut(), open.owns_node) {
                tree.stats[open.node as usize * count + segment].calls += 1;
            }
        }
        let totals = &mut self.totals;
        let mut tree = self.tree.as_mut().filter(|_| open.owns_node);
        segments.for_each_overlap(open.start, cycle, |segment, cycles| {
            if outermost {
                totals[local * count + segment].inclusive += cycles;
            }
            if let Some(tree) = tree.as_mut() {
                tree.stats[open.node as usize * count + segment].inclusive += cycles;
            }
        });
    }
}

impl ThreadAggregate {
    /// Remember the outermost call `[start, end)` of `local`, which nested
    /// `depth` deep, when it is the deepest (then longest) in its segment.
    fn record_recursion(
        &mut self,
        local: u32,
        depth: u32,
        start: u64,
        end: u64,
        segments: &Segments,
    ) {
        let anchor = start.max(segments.bounds()[0]);
        if anchor >= end {
            return;
        }
        let Some(segment) = segments.index_of(anchor) else {
            return;
        };
        let record = RecursionRecord { depth, start, end };
        let slot = self
            .recursion
            .entry((local, u32::try_from(segment).expect("segments are bounded")))
            .or_insert(record);
        if (depth, end - start) > (slot.depth, slot.end - slot.start) {
            *slot = record;
        }
    }

    /// Name of a local slot.
    pub(super) fn local_name(&self, local: u32) -> NameId {
        self.local_names[local as usize]
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Nesting {
    open: u32,
    deepest: u32,
}

/// The deepest outermost call of one scope in one segment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct RecursionRecord {
    /// Occurrences of the scope open at once, the outermost included.
    pub(super) depth: u32,
    pub(super) start: u64,
    pub(super) end: u64,
}

/// Spec names, and the spec each metadata id renders. Ids are capture-local,
/// so scopes that never resolve share one placeholder name per kind.
#[derive(Debug)]
struct Catalog {
    specs: FxHashMap<u32, NameId>,
    metadata_specs: FxHashMap<u32, u32>,
    unresolved_spec: NameId,
    unresolved_metadata: NameId,
    unresolved_begins: u64,
}

impl Catalog {
    fn new(metadata_specs: FxHashMap<u32, u32>, names: &mut NameTable) -> Self {
        Self {
            specs: FxHashMap::default(),
            metadata_specs,
            unresolved_spec: names.intern(UNRESOLVED_SPEC),
            unresolved_metadata: names.intern(UNRESOLVED_METADATA),
            unresolved_begins: 0,
        }
    }

    fn resolve(&mut self, timer: CpuTimerRef) -> NameId {
        let (spec_id, unresolved) = match timer {
            CpuTimerRef::Spec(spec_id) => (Some(spec_id), self.unresolved_spec),
            CpuTimerRef::Metadata(metadata_id) => (
                self.metadata_specs.get(&metadata_id).copied(),
                self.unresolved_metadata,
            ),
        };
        match spec_id.and_then(|spec_id| self.specs.get(&spec_id)) {
            Some(name) => *name,
            None => {
                self.unresolved_begins += 1;
                unresolved
            }
        }
    }
}

pub(super) const UNRESOLVED_SPEC: &str = "<unresolved spec>";
pub(super) const UNRESOLVED_METADATA: &str = "<unresolved metadata>";

/// Everything the aggregation pass produced.
#[derive(Debug)]
pub(super) struct ScopeAggregate {
    pub(super) names: NameTable,
    pub(super) segments: Segments,
    /// Probe windows, as passed to `ScopeAggregator::set_probes`.
    pub(super) probes: Vec<(u64, u64)>,
    /// By CPU thread id, ascending.
    pub(super) threads: Vec<(u16, ThreadAggregate)>,
    pub(super) begins: u64,
    pub(super) ends: u64,
    pub(super) first_cycle: Option<u64>,
    pub(super) last_cycle: Option<u64>,
    /// Scope begins whose spec or metadata id never resolved to a name.
    pub(super) unresolved_begins: u64,
}

#[derive(Debug)]
pub(super) struct ScopeAggregator {
    segments: Segments,
    names: NameTable,
    catalog: Catalog,
    tree_threads: Vec<u16>,
    /// Sorted, disjoint half-open windows probed on the tree threads.
    probes: Vec<(u64, u64)>,
    threads: FxHashMap<u16, ThreadAggregate>,
    begins: u64,
    ends: u64,
    first_cycle: Option<u64>,
    last_cycle: Option<u64>,
}

impl ScopeAggregator {
    /// `metadata_specs` pre-seeds metadata resolution: the provider pass can
    /// dispatch a metadata registration after scopes that already use it.
    pub(super) fn new(
        segments: Segments,
        tree_threads: Vec<u16>,
        metadata_specs: FxHashMap<u32, u32>,
    ) -> Self {
        let mut names = NameTable::default();
        let catalog = Catalog::new(metadata_specs, &mut names);
        Self {
            segments,
            names,
            catalog,
            tree_threads,
            probes: Vec::new(),
            threads: FxHashMap::default(),
            begins: 0,
            ends: 0,
            first_cycle: None,
            last_cycle: None,
        }
    }

    /// Keep per-scope self time and calls inside each window on the tree
    /// threads. Windows must be sorted and disjoint; set before any event.
    pub(super) fn set_probes(&mut self, probes: Vec<(u64, u64)>) {
        debug_assert!(self.threads.is_empty(), "probes are set before events");
        debug_assert!(probes.windows(2).all(|pair| pair[0].1 <= pair[1].0));
        self.probes = probes;
    }

    pub(super) fn register_spec(&mut self, spec_id: u32, name: &str) {
        if !self.catalog.specs.contains_key(&spec_id) {
            let name = self.names.intern(name);
            self.catalog.specs.insert(spec_id, name);
        }
    }

    pub(super) fn register_metadata(&mut self, metadata_id: u32, spec_id: u32) {
        self.catalog
            .metadata_specs
            .entry(metadata_id)
            .or_insert(spec_id);
    }

    pub(super) fn begin(&mut self, thread_id: u16, cycle: u64, timer: CpuTimerRef) {
        self.begins += 1;
        self.note_cycle(cycle);
        let name = self.catalog.resolve(timer);
        let (segments, probes) = (&self.segments, &self.probes);
        let tree_threads = &self.tree_threads;
        self.threads
            .entry(thread_id)
            .or_insert_with(|| {
                ThreadAggregate::new(
                    tree_threads.contains(&thread_id),
                    segments.count(),
                    probes.len(),
                )
            })
            .begin(cycle, name, segments, probes);
    }

    pub(super) fn end(&mut self, thread_id: u16, cycle: u64) {
        self.ends += 1;
        self.note_cycle(cycle);
        let (segments, probes) = (&self.segments, &self.probes);
        let tree_threads = &self.tree_threads;
        self.threads
            .entry(thread_id)
            .or_insert_with(|| {
                ThreadAggregate::new(
                    tree_threads.contains(&thread_id),
                    segments.count(),
                    probes.len(),
                )
            })
            .end(cycle, segments, probes);
    }

    fn note_cycle(&mut self, cycle: u64) {
        self.first_cycle = Some(self.first_cycle.map_or(cycle, |first| first.min(cycle)));
        self.last_cycle = Some(self.last_cycle.map_or(cycle, |last| last.max(cycle)));
    }

    pub(super) fn finish(self) -> ScopeAggregate {
        let mut threads = self.threads.into_iter().collect::<Vec<_>>();
        threads.sort_by_key(|(thread_id, _)| *thread_id);
        for (_, thread) in &mut threads {
            thread.finish_unclosed();
        }
        ScopeAggregate {
            names: self.names,
            segments: self.segments,
            probes: self.probes,
            threads,
            begins: self.begins,
            ends: self.ends,
            first_cycle: self.first_cycle,
            last_cycle: self.last_cycle,
            unresolved_begins: self.catalog.unresolved_begins,
        }
    }

    pub(super) fn reaggregate_thread_with_events(
        &mut self,
        thread_id: u16,
        dropped_unclosed: u64,
        replay: impl FnOnce(&mut Self) -> Result<(), crate::utrace::TraceError>,
    ) -> Result<(), crate::utrace::TraceError> {
        let with_tree = self.tree_threads.contains(&thread_id);
        self.threads.insert(
            thread_id,
            ThreadAggregate::new(with_tree, self.segments.count(), self.probes.len()),
        );
        replay(self)?;
        if let Some(thread) = self.threads.get_mut(&thread_id) {
            thread.finish_unclosed();
            thread.set_unterminated_dropped(dropped_unclosed);
        }
        Ok(())
    }

    pub(super) fn threads_with_unterminated(&self) -> Vec<u16> {
        let mut out = self
            .threads
            .iter()
            .filter_map(|(&thread_id, thread)| (thread.unterminated() > 0).then_some(thread_id))
            .collect::<Vec<_>>();
        out.sort_unstable();
        out
    }

    pub(super) fn begin_thread_replay(&mut self, thread_id: u16, cycle: u64, timer: CpuTimerRef) {
        let name = self.catalog.resolve(timer);
        let (segments, probes) = (&self.segments, &self.probes);
        let tree_threads = &self.tree_threads;
        self.threads
            .entry(thread_id)
            .or_insert_with(|| {
                ThreadAggregate::new(
                    tree_threads.contains(&thread_id),
                    segments.count(),
                    probes.len(),
                )
            })
            .begin(cycle, name, segments, probes);
    }

    pub(super) fn end_thread_replay(&mut self, thread_id: u16, cycle: u64) {
        let (segments, probes) = (&self.segments, &self.probes);
        let tree_threads = &self.tree_threads;
        self.threads
            .entry(thread_id)
            .or_insert_with(|| {
                ThreadAggregate::new(
                    tree_threads.contains(&thread_id),
                    segments.count(),
                    probes.len(),
                )
            })
            .end(cycle, segments, probes);
    }
}

/// Catalog half of the provider hooks; shares the aggregator with
/// [`EventSink`] because the pass borrows both sinks for its whole duration.
pub(super) struct CatalogSink<'a>(pub(super) &'a RefCell<ScopeAggregator>);

impl CpuTimelineCatalogSink for CatalogSink<'_> {
    fn register_spec(&mut self, spec_id: u32, name: &str) {
        self.0.borrow_mut().register_spec(spec_id, name);
    }

    fn register_metadata(&mut self, metadata_id: u32, spec_id: u32, _rendered_name: Option<&str>) {
        self.0.borrow_mut().register_metadata(metadata_id, spec_id);
    }
}

pub(super) struct EventSink<'a>(pub(super) &'a RefCell<ScopeAggregator>);

impl CpuMonotonicTimelineSink for EventSink<'_> {
    fn append_begin(&mut self, thread_id: u16, cycle: u64, timer: CpuTimerRef) {
        self.0.borrow_mut().begin(thread_id, cycle, timer);
    }

    fn append_end(&mut self, thread_id: u16, cycle: u64) {
        self.0.borrow_mut().end(thread_id, cycle);
    }
}
