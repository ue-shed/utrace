import { For, Show, createMemo, createSignal } from "solid-js";
import type { TraceDigest } from "../../../lib/run-bundle/digest";
import {
  callTreeFor,
  callTreeRows,
  defaultExpanded,
  formatMs,
  percent,
  type TimerMode,
  type TimerScope,
} from "../../../lib/run-bundle/view";
import { ScopeAndModeControls } from "./RunTimerTables";

/** Pruned call-path trees for the game, render and RHI threads, per regime. */
export function RunCallTrees(props: { digest: TraceDigest }) {
  const threads = createMemo(() => {
    const seen: string[] = [];
    for (const tree of props.digest.call_trees)
      if (!seen.includes(tree.thread)) seen.push(tree.thread);
    return seen;
  });
  const regimes = createMemo(() =>
    Math.max(1, ...props.digest.call_trees.map((tree) => tree.regime + 1)),
  );
  const [thread, setThread] = createSignal<string>();
  const [scope, setScope] = createSignal<TimerScope>({ kind: "regime", index: 0 });
  const [mode, setMode] = createSignal<TimerMode>("per_frame");
  const [query, setQuery] = createSignal("");
  const currentThread = () => thread() ?? threads()[0];
  const regimeIndex = () => {
    const chosen = scope();
    return chosen.kind === "regime" ? chosen.index : 0;
  };
  const tree = createMemo(() => {
    const name = currentThread();
    return name ? callTreeFor(props.digest, name, regimeIndex()) : undefined;
  });
  // Expansion is per tree; switching thread or regime starts from the default.
  const [expandedByTree, setExpandedByTree] = createSignal(new Map<string, Set<number>>());
  const treeKey = () => `${currentThread()}\u0000${regimeIndex()}`;
  const expanded = createMemo(() => {
    const current = tree();
    if (!current) return new Set<number>();
    return expandedByTree().get(treeKey()) ?? defaultExpanded(current);
  });
  const toggle = (index: number) => {
    const next = new Set(expanded());
    if (next.has(index)) next.delete(index);
    else next.add(index);
    const map = new Map(expandedByTree());
    map.set(treeKey(), next);
    setExpandedByTree(map);
  };
  const setAll = (open: boolean) => {
    const current = tree();
    if (!current) return;
    const map = new Map(expandedByTree());
    map.set(treeKey(), open ? new Set(current.nodes.map((_, index) => index)) : new Set());
    setExpandedByTree(map);
  };
  const rows = createMemo(() => {
    const current = tree();
    return current ? callTreeRows(current, expanded(), mode(), query()) : [];
  });
  const unit = () => (mode() === "per_frame" ? " / frame" : "");
  return (
    <div class="run-call-trees" data-run-call-trees>
      <Show
        when={threads().length > 0}
        fallback={<p class="chart-empty">The digest has no call trees (no game, render or RHI thread).</p>}
      >
        <div class="run-controls">
          <div class="toggle-group" role="group" aria-label="Call tree thread">
            <For each={threads()}>
              {(name) => (
                <button
                  type="button"
                  class="toggle-btn"
                  classList={{ active: currentThread() === name }}
                  aria-pressed={currentThread() === name}
                  onClick={() => setThread(name)}
                >
                  {name}
                </button>
              )}
            </For>
          </div>
          <ScopeAndModeControls
            regimes={regimes()}
            scope={scope()}
            onScope={setScope}
            mode={mode()}
            onMode={setMode}
            allowRange={false}
          />
          <label class="datatable-filter">
            Find
            <input
              value={query()}
              placeholder="scope name…"
              onInput={(event) => setQuery(event.currentTarget.value)}
            />
          </label>
          <button class="btn ghost compact" onClick={() => setAll(true)}>
            Expand all
          </button>
          <button class="btn ghost compact" onClick={() => setAll(false)}>
            Collapse
          </button>
        </div>
        <Show when={tree()} fallback={<p class="chart-empty">No tree for this thread and regime.</p>}>
          {(current) => (
            <>
              <p class="run-evidence" classList={{ exact: current().evidence.grade === "pruned_by_share" }}>
                {current().frames.toLocaleString()} frames · {formatMs(current().traced_ms)} ms
                traced · {current().aggregated_nodes.toLocaleString()} call paths aggregated.{" "}
                {current().evidence.grade === "pruned_by_share"
                  ? `Every path at or above ${percent(current().min_share, 1, 1)} of traced time is shown; smaller children are summed into “smaller children” rows.`
                  : "The node cap was reached before the share threshold, so times shown are lower bounds."}
              </p>
              <div class="table-wrap run-tree-wrap">
                <table class="datatable run-tree" role="treegrid" aria-label="Call tree">
                  <thead>
                    <tr>
                      <th>Scope</th>
                      <th>Incl. ms{unit()}</th>
                      <th>Self ms{unit()}</th>
                      <th>Calls{unit()}</th>
                      <th>Share</th>
                    </tr>
                  </thead>
                  <tbody>
                    <For each={rows()}>
                      {(row) => (
                        <Show
                          when={!row.pruned}
                          fallback={
                            <tr class="run-tree-pruned" data-tree-pruned>
                              <td>
                                <span class="run-tree-cell" style={{ "padding-left": `${row.depth * 0.9}rem` }}>
                                  <span class="run-tree-leaf" aria-hidden="true" />
                                  smaller children (each below {percent(current().min_share, 1, 1)})
                                </span>
                              </td>
                              <td class="mono">{formatMs(row.inclMs)}</td>
                              <td />
                              <td />
                              <td class="mono">{percent(row.share)}</td>
                            </tr>
                          }
                        >
                          <tr
                            classList={{ "tree-match": row.match }}
                            aria-level={row.depth + 1}
                            aria-expanded={row.hasChildren ? row.expanded : undefined}
                          >
                            <td>
                              <span class="run-tree-cell" style={{ "padding-left": `${row.depth * 0.9}rem` }}>
                                <Show
                                  when={row.hasChildren}
                                  fallback={<span class="run-tree-leaf" aria-hidden="true" />}
                                >
                                  <button
                                    class="run-tree-toggle"
                                    aria-label={`${row.expanded ? "Collapse" : "Expand"} ${row.name}`}
                                    onClick={() => toggle(row.index)}
                                  >
                                    {row.expanded ? "▾" : "▸"}
                                  </button>
                                </Show>
                                <span classList={{ muted: row.kind === "depth_limit" }}>
                                  {row.kind === "depth_limit"
                                    ? `(deeper than ${current().depth_limit} levels)`
                                    : row.name}
                                </span>
                              </span>
                            </td>
                            <td class="mono">{formatMs(row.inclMs)}</td>
                            <td class="mono">{formatMs(row.selfMs)}</td>
                            <td class="mono">{formatMs(row.calls, mode() === "per_frame" ? 2 : 0)}</td>
                            <td class="mono">
                              <span class="run-share-bar" style={{ "--share": `${Math.min(100, row.share * 100)}%` }}>
                                {percent(row.share)}
                              </span>
                            </td>
                          </tr>
                        </Show>
                      )}
                    </For>
                  </tbody>
                </table>
              </div>
            </>
          )}
        </Show>
      </Show>
    </div>
  );
}
