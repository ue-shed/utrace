//! Turn the streaming aggregate into bounded, comparable output tables.

use rustc_hash::FxHashMap;

use super::model::{
    CallTreeDigest, CallTreeNode, CallTreeNodeKind, NamedTime, RowEvidence, ThreadNameSource,
    ThreadRole, ThreadTimers, TimerRemainder, TimerRow, TimerTable, TreeEvidence, WorkerSection,
    WorkerUtilisation,
};
use super::scopes::{
    LOOKING_FOR_WORK_RULE, MAX_TREE_DEPTH, NameId, NameTable, NodeLabel, ROOT_NODE, ScopeAggregate,
    ScopeClass, ScopeTotals, ThreadAggregate, WAITING_RULE,
};
use super::{cycles_to_ms, per_frame_ms, round_ms};

/// Emitted call-tree nodes per thread and regime, after share pruning.
pub(super) const MAX_EMITTED_TREE_NODES: usize = 2_000;
/// Scopes listed per worker utilisation entry.
const WORKER_TOP_SCOPES: usize = 5;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ThreadLabel {
    pub(super) name: String,
    pub(super) role: ThreadRole,
    pub(super) source: ThreadNameSource,
}

pub(super) struct ReportContext<'a> {
    pub(super) frequency: u64,
    /// Row limit for game, render and RHI threads; other threads get half.
    pub(super) top_rows: usize,
    pub(super) tree_min_share: f64,
    /// Per segment; when `regimes` is false the single segment is the range.
    pub(super) segment_frames: &'a [usize],
    pub(super) segment_cycles: &'a [u64],
    pub(super) range_frames: usize,
    pub(super) range_cycles: u64,
    pub(super) regimes: bool,
}

/// Rows of one thread over one span, before bounding.
fn span_rows(
    thread: &ThreadAggregate,
    segments: usize,
    span: Option<usize>,
) -> Vec<(NameId, ScopeTotals)> {
    thread
        .local_names
        .iter()
        .enumerate()
        .filter_map(|(local, name)| {
            let slots = &thread.totals[local * segments..(local + 1) * segments];
            let totals = match span {
                Some(segment) => slots[segment],
                None => slots.iter().fold(ScopeTotals::default(), |mut sum, slot| {
                    sum.add(*slot);
                    sum
                }),
            };
            (!totals.is_empty()).then_some((*name, totals))
        })
        .collect()
}

pub(super) fn timer_table(
    names: &NameTable,
    mut rows: Vec<(NameId, ScopeTotals)>,
    frames: usize,
    top_rows: usize,
    frequency: u64,
) -> TimerTable {
    let mut table = TimerTable {
        frames,
        calls: 0,
        traced_ms: 0.0,
        busy_ms: 0.0,
        waiting_ms: 0.0,
        looking_for_work_ms: 0.0,
        evidence: RowEvidence::Exact,
        rows: Vec::new(),
        remainder: None,
    };
    let (mut traced, mut busy, mut waiting, mut looking) = (0_u64, 0_u64, 0_u64, 0_u64);
    for (name, totals) in &rows {
        table.calls += totals.calls;
        traced += totals.self_cycles;
        match names.class(*name) {
            ScopeClass::Work => busy += totals.self_cycles,
            ScopeClass::Waiting => waiting += totals.self_cycles,
            ScopeClass::LookingForWork => looking += totals.self_cycles,
        }
    }
    table.traced_ms = cycles_to_ms(traced as f64, frequency);
    table.busy_ms = cycles_to_ms(busy as f64, frequency);
    table.waiting_ms = cycles_to_ms(waiting as f64, frequency);
    table.looking_for_work_ms = cycles_to_ms(looking as f64, frequency);

    let by_name = |left: &(NameId, ScopeTotals), right: &(NameId, ScopeTotals)| {
        names.name(left.0).cmp(names.name(right.0))
    };
    let mut keep = vec![false; rows.len()];
    rows.sort_by(|left, right| {
        right
            .1
            .inclusive
            .cmp(&left.1.inclusive)
            .then_with(|| by_name(left, right))
    });
    keep.iter_mut().take(top_rows).for_each(|slot| *slot = true);
    let mut tagged = rows.into_iter().zip(keep).collect::<Vec<_>>();
    tagged.sort_by(|(left, _), (right, _)| {
        right
            .1
            .self_cycles
            .cmp(&left.1.self_cycles)
            .then_with(|| right.1.inclusive.cmp(&left.1.inclusive))
            .then_with(|| by_name(left, right))
    });
    tagged
        .iter_mut()
        .take(top_rows)
        .for_each(|(_, keep)| *keep = true);

    let total = tagged.len();
    let mut remainder = TimerRemainder {
        rows: 0,
        calls: 0,
        self_ms: 0.0,
        self_ms_per_frame: None,
    };
    let mut remainder_self = 0_u64;
    for ((name, totals), keep) in tagged {
        if keep {
            table.rows.push(TimerRow {
                name: names.name(name).to_owned(),
                calls: totals.calls,
                incl_ms: cycles_to_ms(totals.inclusive as f64, frequency),
                self_ms: cycles_to_ms(totals.self_cycles as f64, frequency),
                calls_per_frame: (frames > 0)
                    .then(|| round_ms(totals.calls as f64 / frames as f64)),
                incl_ms_per_frame: per_frame_ms(totals.inclusive, frames, frequency),
                self_ms_per_frame: per_frame_ms(totals.self_cycles, frames, frequency),
            });
        } else {
            remainder.rows += 1;
            remainder.calls += totals.calls;
            remainder_self += totals.self_cycles;
        }
    }
    if remainder.rows > 0 {
        remainder.self_ms = cycles_to_ms(remainder_self as f64, frequency);
        remainder.self_ms_per_frame = per_frame_ms(remainder_self, frames, frequency);
        table.evidence = RowEvidence::BoundedTopN {
            emitted: table.rows.len(),
            total,
        };
        table.remainder = Some(remainder);
    }
    table
}

pub(super) fn thread_timers(
    aggregate: &ScopeAggregate,
    labels: &FxHashMap<u16, ThreadLabel>,
    context: &ReportContext<'_>,
) -> Vec<ThreadTimers> {
    let segments = aggregate.segments.count();
    let mut threads = aggregate
        .threads
        .iter()
        .filter_map(|(thread_id, thread)| {
            let range_rows = span_rows(thread, segments, None);
            if range_rows.is_empty() {
                return None;
            }
            let label = &labels[thread_id];
            let top_rows = match label.role {
                ThreadRole::Game | ThreadRole::Render | ThreadRole::Rhi => context.top_rows,
                _ => context.top_rows.div_ceil(2),
            };
            let range = timer_table(
                &aggregate.names,
                range_rows,
                context.range_frames,
                top_rows,
                context.frequency,
            );
            let regimes = if context.regimes && segments > 1 {
                (0..segments)
                    .map(|segment| {
                        timer_table(
                            &aggregate.names,
                            span_rows(thread, segments, Some(segment)),
                            context.segment_frames[segment],
                            top_rows,
                            context.frequency,
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };
            Some(ThreadTimers {
                thread: label.name.clone(),
                role: label.role,
                name_source: label.source,
                range,
                regimes,
            })
        })
        .collect::<Vec<_>>();
    threads.sort_by(|left, right| {
        role_order(left.role)
            .cmp(&role_order(right.role))
            .then_with(|| right.range.traced_ms.total_cmp(&left.range.traced_ms))
            .then_with(|| left.thread.cmp(&right.thread))
    });
    threads
}

pub(super) fn role_order(role: ThreadRole) -> u8 {
    match role {
        ThreadRole::Game => 0,
        ThreadRole::Render => 1,
        ThreadRole::Rhi => 2,
        ThreadRole::Worker => 3,
        _ => 4,
    }
}

pub(super) fn call_trees(
    aggregate: &ScopeAggregate,
    labels: &FxHashMap<u16, ThreadLabel>,
    context: &ReportContext<'_>,
) -> Vec<CallTreeDigest> {
    if !context.regimes {
        return Vec::new();
    }
    let segments = aggregate.segments.count();
    let mut trees = Vec::new();
    for (thread_id, thread) in &aggregate.threads {
        let Some(tree) = thread.tree.as_ref() else {
            continue;
        };
        let label = &labels[thread_id];
        for segment in 0..segments {
            let traced = span_rows(thread, segments, Some(segment))
                .iter()
                .map(|(_, totals)| totals.self_cycles)
                .sum::<u64>();
            if traced == 0 {
                continue;
            }
            let frames = context.segment_frames[segment];
            let threshold = (context.tree_min_share * traced as f64).ceil().max(1.0) as u64;
            let mut children = FxHashMap::<u32, Vec<u32>>::default();
            for (index, node) in tree.nodes.iter().enumerate().skip(1) {
                let index = index as u32;
                if tree.stats(index, segment).inclusive >= threshold {
                    children.entry(node.parent).or_default().push(index);
                }
            }
            let node_name = |node: u32| match tree.nodes[node as usize].label {
                NodeLabel::Scope(name) => aggregate.names.name(name).to_owned(),
                NodeLabel::DepthLimit => format!("[scopes deeper than {MAX_TREE_DEPTH}]"),
                NodeLabel::Root => String::new(),
            };
            for list in children.values_mut() {
                list.sort_by(|left, right| {
                    tree.stats(*right, segment)
                        .inclusive
                        .cmp(&tree.stats(*left, segment).inclusive)
                        .then_with(|| node_name(*left).cmp(&node_name(*right)))
                });
            }
            let mut nodes = Vec::new();
            let mut truncated = false;
            // Iterative depth-first walk: (node, parent index in `nodes`).
            let mut pending = children
                .get(&ROOT_NODE)
                .map(|roots| roots.iter().rev().map(|node| (*node, None)).collect())
                .unwrap_or_else(Vec::new);
            while let Some((node, parent)) = pending.pop() {
                if nodes.len() >= MAX_EMITTED_TREE_NODES {
                    truncated = true;
                    break;
                }
                let stats = tree.stats(node, segment);
                let kept_children = children.get(&node).map_or(&[][..], Vec::as_slice);
                let kept_inclusive = kept_children
                    .iter()
                    .map(|child| tree.stats(*child, segment).inclusive)
                    .sum::<u64>();
                let pruned = stats
                    .inclusive
                    .saturating_sub(stats.self_cycles)
                    .saturating_sub(kept_inclusive);
                let tree_node = &tree.nodes[node as usize];
                let index = nodes.len();
                nodes.push(CallTreeNode {
                    parent,
                    depth: usize::from(tree_node.depth) - 1,
                    kind: match tree_node.label {
                        NodeLabel::DepthLimit => CallTreeNodeKind::DepthLimit,
                        _ => CallTreeNodeKind::Scope,
                    },
                    name: node_name(node),
                    calls: stats.calls,
                    incl_ms: cycles_to_ms(stats.inclusive as f64, context.frequency),
                    self_ms: cycles_to_ms(stats.self_cycles as f64, context.frequency),
                    pruned_children_ms: cycles_to_ms(pruned as f64, context.frequency),
                    incl_ms_per_frame: per_frame_ms(stats.inclusive, frames, context.frequency),
                    self_ms_per_frame: per_frame_ms(stats.self_cycles, frames, context.frequency),
                });
                pending.extend(
                    kept_children
                        .iter()
                        .rev()
                        .map(|child| (*child, Some(index))),
                );
            }
            trees.push(CallTreeDigest {
                thread: label.name.clone(),
                role: label.role,
                regime: segment,
                frames,
                traced_ms: cycles_to_ms(traced as f64, context.frequency),
                min_share: context.tree_min_share,
                depth_limit: MAX_TREE_DEPTH,
                aggregated_nodes: tree.nodes.len() - 1,
                evidence: if truncated {
                    TreeEvidence::TruncatedLowerBound {
                        emitted_node_cap: MAX_EMITTED_TREE_NODES,
                    }
                } else {
                    TreeEvidence::PrunedByShare
                },
                nodes,
            });
        }
    }
    trees.sort_by(|left, right| {
        role_order(left.role)
            .cmp(&role_order(right.role))
            .then_with(|| left.thread.cmp(&right.thread))
            .then_with(|| left.regime.cmp(&right.regime))
    });
    trees
}

pub(super) fn workers(
    aggregate: &ScopeAggregate,
    labels: &FxHashMap<u16, ThreadLabel>,
    context: &ReportContext<'_>,
) -> WorkerSection {
    let segments = aggregate.segments.count();
    let worker_threads = aggregate
        .threads
        .iter()
        .filter(|(thread_id, _)| labels[thread_id].role == ThreadRole::Worker)
        .map(|(_, thread)| thread)
        .collect::<Vec<_>>();
    let mut names = aggregate
        .threads
        .iter()
        .filter(|(thread_id, _)| labels[thread_id].role == ThreadRole::Worker)
        .map(|(thread_id, _)| labels[thread_id].name.clone())
        .collect::<Vec<_>>();
    names.sort();
    let utilisation = |span: Option<usize>, cycles: u64| {
        let mut by_name = FxHashMap::<NameId, u64>::default();
        for thread in &worker_threads {
            for (name, totals) in span_rows(thread, segments, span) {
                *by_name.entry(name).or_default() += totals.self_cycles;
            }
        }
        worker_utilisation(&aggregate.names, by_name, cycles, context.frequency)
    };
    WorkerSection {
        waiting_rule: WAITING_RULE,
        looking_for_work_rule: LOOKING_FOR_WORK_RULE,
        worker_threads: names,
        range: utilisation(None, context.range_cycles),
        regimes: if context.regimes {
            (0..segments)
                .map(|segment| utilisation(Some(segment), context.segment_cycles[segment]))
                .collect()
        } else {
            Vec::new()
        },
    }
}

fn worker_utilisation(
    names: &NameTable,
    by_name: FxHashMap<NameId, u64>,
    span_cycles: u64,
    frequency: u64,
) -> WorkerUtilisation {
    let cores = |cycles: u64| {
        if span_cycles == 0 {
            0.0
        } else {
            round_ms(cycles as f64 / span_cycles as f64)
        }
    };
    let (mut busy, mut waiting, mut looking) = (0_u64, 0_u64, 0_u64);
    let mut busy_scopes = Vec::new();
    let mut waiting_scopes = Vec::new();
    for (name, cycles) in by_name {
        match names.class(name) {
            ScopeClass::Work => {
                busy += cycles;
                busy_scopes.push((name, cycles));
            }
            ScopeClass::Waiting => {
                waiting += cycles;
                waiting_scopes.push((name, cycles));
            }
            ScopeClass::LookingForWork => {
                looking += cycles;
                waiting_scopes.push((name, cycles));
            }
        }
    }
    let top = |mut scopes: Vec<(NameId, u64)>| {
        scopes.sort_by(|left, right| {
            right
                .1
                .cmp(&left.1)
                .then_with(|| names.name(left.0).cmp(names.name(right.0)))
        });
        scopes
            .into_iter()
            .take(WORKER_TOP_SCOPES)
            .map(|(name, cycles)| NamedTime {
                name: names.name(name).to_owned(),
                self_ms: cycles_to_ms(cycles as f64, frequency),
                cores: cores(cycles),
            })
            .collect()
    };
    WorkerUtilisation {
        duration_ms: cycles_to_ms(span_cycles as f64, frequency),
        busy_ms: cycles_to_ms(busy as f64, frequency),
        busy_cores: cores(busy),
        waiting_ms: cycles_to_ms(waiting as f64, frequency),
        waiting_cores: cores(waiting),
        looking_for_work_ms: cycles_to_ms(looking as f64, frequency),
        looking_for_work_cores: cores(looking),
        top_busy_scopes: top(busy_scopes),
        top_waiting_scopes: top(waiting_scopes),
    }
}
