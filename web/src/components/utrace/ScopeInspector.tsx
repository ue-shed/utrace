import { For, Show, createMemo, createResource, createSignal, onCleanup } from "solid-js";
import type { ScopeQueries } from "../../lib/timing-data";
import { isAbort } from "../../lib/utrace-index/client";
import type { EdgeRow, ScopeInstance, ScopeSelector } from "../../lib/utrace-index/types";
import type { TimerRange } from "./TimerStatistics";

/**
 * The scope to inspect: by timer id, by exact name (from a finding), or every
 * scope whose name contains some text (typed by the person).
 */
export type ScopeTarget =
  | { specId: number; name?: string; contains?: undefined }
  | { specId?: undefined; name: string; contains?: undefined }
  | { specId?: undefined; name?: undefined; contains: string };

const INSTANCE_LIMIT = 50;
const EDGE_LIMIT = 40;

function selector(target: ScopeTarget): ScopeSelector {
  if (target.specId != null) return { spec_id: target.specId };
  if (target.name != null) return { name: target.name };
  return { contains: target.contains };
}

/**
 * Instances of one scope, longest first with their call stacks, and its
 * callers and callees, over the selected range or the whole capture.
 */
export function ScopeInspector(props: {
  scopes: ScopeQueries;
  target: ScopeTarget | null;
  range: TimerRange | null;
  cycleFrequency?: number;
  /** Cycle that "0 s" means in instance times. */
  originCycle?: number;
  threadNames: Map<number, string>;
  onJump: (instance: ScopeInstance) => void;
  onSelectScope: (target: ScopeTarget) => void;
}) {
  const [wholeCapture, setWholeCapture] = createSignal(false);
  const [search, setSearch] = createSignal("");
  const coversRange = () => !wholeCapture() && props.range != null;
  const request = createMemo(() => {
    const target = props.target;
    if (!target) return false;
    const range = coversRange() ? props.range! : undefined;
    return {
      scope: selector(target),
      start_cycle: range?.start_cycle,
      end_cycle: range?.end_cycle,
      thread: range?.thread,
      key: JSON.stringify([selector(target), range?.start_cycle, range?.end_cycle, range?.thread]),
    };
  });
  let controller: AbortController | undefined;
  onCleanup(() => controller?.abort());
  const [answer, { refetch }] = createResource(request, async (query) => {
    controller?.abort();
    controller = new AbortController();
    const signal = controller.signal;
    // Instances first: they also resolve a name to its timer ids.
    const instances = await props.scopes.instances({ ...query, limit: INSTANCE_LIMIT }, { signal });
    const butterfly = await props.scopes.butterfly({ ...query, limit: EDGE_LIMIT }, { signal });
    return { key: query.key, instances, butterfly };
  });
  const current = () => {
    const value = answer.error ? undefined : answer();
    const query = request();
    return value && query && value.key === query.key ? value : undefined;
  };
  const ms = (cycles: number) => {
    const frequency = props.cycleFrequency ?? 0;
    return frequency > 0 ? (cycles * 1000) / frequency : undefined;
  };
  const formatMs = (cycles: number) => {
    const value = ms(cycles);
    return value == null ? `${cycles.toLocaleString()} cy` : `${value.toLocaleString("en-US", { maximumFractionDigits: value < 10 ? 3 : 1 })} ms`;
  };
  const at = (cycle: number) => {
    const frequency = props.cycleFrequency ?? 0;
    if (frequency <= 0 || props.originCycle == null) return `cycle ${cycle}`;
    return `${((cycle - props.originCycle) / frequency).toFixed(3)} s`;
  };
  const title = () => {
    const names = current()?.instances.scope.names;
    if (names?.length) return names.length === 1 ? names[0] : `${names[0]} (+${names.length - 1} more)`;
    const target = props.target;
    if (!target) return "";
    return target.name ?? (target.contains != null ? `Scopes containing “${target.contains}”` : `timer ${target.specId}`);
  };
  const edgeTarget = (row: EdgeRow): ScopeTarget | undefined =>
    row.spec_id != null ? { specId: row.spec_id, name: row.name } : undefined;

  const searchForm = (
    <form
      class="scope-inspector-search"
      onSubmit={(event) => {
        event.preventDefault();
        const text = search().trim();
        if (text) props.onSelectScope({ contains: text });
      }}
    >
      <input
        type="search"
        placeholder="Inspect a scope by name…"
        aria-label="Scope name"
        value={search()}
        onInput={(event) => setSearch(event.currentTarget.value)}
      />
      <button type="submit" class="btn compact" disabled={!search().trim()}>
        Inspect
      </button>
    </form>
  );
  return (
    <div class="scope-inspector" data-scope-inspector aria-busy={answer.loading}>
      {searchForm}
      <Show
        when={props.target}
        fallback={
          <p class="workspace-empty-note">
            Select a timer in the Timers table or a span on the tracks to see its instances, call
            stacks, callers and callees.
          </p>
        }
      >
        <header class="scope-inspector-head">
          <div>
            <p class="eyebrow">Scope</p>
            <h3 data-scope-title>{title()}</h3>
          </div>
          <div class="scope-inspector-scope" role="group" aria-label="Instances from">
            <button
              type="button"
              class="btn compact"
              classList={{ ghost: !coversRange() }}
              aria-pressed={coversRange()}
              disabled={!props.range}
              onClick={() => setWholeCapture(false)}
            >
              Selected range
            </button>
            <button
              type="button"
              class="btn compact"
              classList={{ ghost: coversRange() }}
              aria-pressed={!coversRange()}
              onClick={() => setWholeCapture(true)}
            >
              Whole capture
            </button>
          </div>
        </header>
        <Show when={answer.error && !isAbort(answer.error)}>
          <div class="banner error" role="alert">
            Scope query failed: {answer.error instanceof Error ? answer.error.message : String(answer.error)}
            <button class="btn compact" onClick={() => void refetch()}>
              Retry
            </button>
          </div>
        </Show>
        <Show when={answer.loading && !current()}>
          <p class="muted" role="status">
            Reading scope instances…
          </p>
        </Show>
        <Show when={current()}>
          {(value) => (
            <>
              <dl class="scope-inspector-summary">
                <div>
                  <dt>Instances</dt>
                  <dd data-scope-instance-count>{value().instances.instance_count.toLocaleString()}</dd>
                </div>
                <div>
                  <dt>Inclusive</dt>
                  <dd>{formatMs(value().butterfly.inclusive_cycles)}</dd>
                </div>
                <div>
                  <dt>Self</dt>
                  <dd>{formatMs(value().butterfly.self_cycles)}</dd>
                </div>
                <div>
                  <dt>Longest</dt>
                  <dd>{value().instances.instances[0] ? formatMs(value().instances.instances[0].duration_cycles) : "—"}</dd>
                </div>
              </dl>
              <p class="muted scope-inspector-note">
                {coversRange()
                  ? "Instances overlapping the selected range; time is clipped to it."
                  : "Every instance in the capture."}{" "}
                Click an instance to show it on the timeline.
              </p>
              <div class="scope-inspector-grid">
                <section aria-label="Instances">
                  <h4>
                    Longest instances
                    <Show when={value().instances.truncated}>
                      <span class="muted">
                        {" "}
                        · {value().instances.instances.length} of {value().instances.instance_count.toLocaleString()}
                      </span>
                    </Show>
                  </h4>
                  <ol class="scope-instance-list">
                    <For each={value().instances.instances}>
                      {(instance) => (
                        <li class="scope-instance">
                          <button
                            type="button"
                            class="scope-instance-jump"
                            data-scope-instance
                            onClick={() => props.onJump(instance)}
                            title="Show this instance on the timeline"
                          >
                            <span class="scope-instance-head">
                              <b>{formatMs(instance.duration_cycles)}</b>
                              <span>{props.threadNames.get(instance.thread_id) ?? `thread ${instance.thread_id}`}</span>
                              <span class="muted">at {at(instance.begin_cycle)}</span>
                              <Show when={instance.depth > 0}>
                                <span class="muted">depth {instance.depth}</span>
                              </Show>
                              <Show when={!instance.terminated}>
                                <span class="scope-instance-flag">never ended</span>
                              </Show>
                              <span class="scope-instance-go" aria-hidden="true">
                                Show ↗
                              </span>
                            </span>
                            <span class="scope-instance-stack">
                              <Show when={instance.ancestors_truncated || instance.ancestors.length > 3}>
                                <span class="muted">… › </span>
                              </Show>
                              <For each={instance.ancestors.slice(-3)}>
                                {(name) => <span class="scope-stack-frame">{name} › </span>}
                              </For>
                              <b>{instance.name}</b>
                            </span>
                          </button>
                          <Show when={instance.ancestors.length > 3}>
                            <details class="scope-stack-details">
                              <summary>
                                Full call stack · {instance.ancestors.length + 1}
                                {instance.ancestors_truncated ? "+" : ""} frames
                              </summary>
                              <ol class="scope-stack">
                                <Show when={instance.ancestors_truncated}>
                                  <li class="muted">… outer frames not kept</li>
                                </Show>
                                <For each={instance.ancestors}>{(name) => <li>{name}</li>}</For>
                                <li>
                                  <b>{instance.name}</b>
                                </li>
                              </ol>
                            </details>
                          </Show>
                        </li>
                      )}
                    </For>
                  </ol>
                </section>
                <EdgeTable
                  title="Called from"
                  rows={value().butterfly.callers}
                  total={value().butterfly.caller_count}
                  truncated={value().butterfly.callers_truncated}
                  formatMs={formatMs}
                  emptyName="(top of thread)"
                  onSelect={(row) => {
                    const next = edgeTarget(row);
                    if (next) props.onSelectScope(next);
                  }}
                />
                <EdgeTable
                  title="Calls"
                  rows={value().butterfly.callees}
                  total={value().butterfly.callee_count}
                  truncated={value().butterfly.callees_truncated}
                  formatMs={formatMs}
                  emptyName="—"
                  onSelect={(row) => {
                    const next = edgeTarget(row);
                    if (next) props.onSelectScope(next);
                  }}
                />
              </div>
            </>
          )}
        </Show>
      </Show>
    </div>
  );
}

function EdgeTable(props: {
  title: string;
  rows: EdgeRow[];
  total: number;
  truncated: boolean;
  formatMs: (cycles: number) => string;
  emptyName: string;
  onSelect: (row: EdgeRow) => void;
}) {
  return (
    <section aria-label={props.title} data-scope-edges={props.title}>
      <h4>
        {props.title}
        <span class="muted">
          {" "}
          · {props.total.toLocaleString()}
          {props.truncated ? `, ${props.rows.length} listed` : ""}
        </span>
      </h4>
      <Show when={props.rows.length} fallback={<p class="muted">None in this range.</p>}>
        <table class="scope-edge-table">
          <thead>
            <tr>
              <th>Scope</th>
              <th class="num">Calls</th>
              <th class="num">Time</th>
            </tr>
          </thead>
          <tbody>
            <For each={props.rows}>
              {(row) => (
                <tr>
                  <td>
                    <Show when={row.spec_id != null} fallback={<span class="muted">{row.name || props.emptyName}</span>}>
                      <button type="button" class="timer-name-button" onClick={() => props.onSelect(row)}>
                        {row.name}
                      </button>
                    </Show>
                  </td>
                  <td class="num">{row.count.toLocaleString()}</td>
                  <td class="num">{props.formatMs(row.inclusive_cycles)}</td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
      </Show>
    </section>
  );
}
