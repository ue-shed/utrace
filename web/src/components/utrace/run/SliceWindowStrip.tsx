import { For, Show } from "solid-js";
import type { WindowView } from "../../../lib/run-bundle/view";

/**
 * The slice's windows as the primary navigation: where they are, why each was
 * kept, and a way to step between them. Time outside them was not kept.
 */
export function SliceWindowStrip(props: {
  windows: WindowView[];
  keptMs: number;
  rangeMs: number;
  activeIndex?: number;
  edgeFrames: number;
  notice: string | null;
  disabled?: boolean;
  onSelect: (index: number) => void;
}) {
  const step = (delta: number) => {
    const current = props.activeIndex ?? -1;
    const next = Math.max(0, Math.min(props.windows.length - 1, current + delta));
    props.onSelect(current < 0 ? 0 : next);
  };
  return (
    <section class="slice-strip" aria-label="Slice windows" data-slice-strip>
      <div class="slice-strip-head">
        <span class="slice-badge">Slice</span>
        <p>
          <strong>
            {props.windows.length} window{props.windows.length === 1 ? "" : "s"}
          </strong>{" "}
          keep {(props.keptMs / 1000).toFixed(2)} s of the{" "}
          {(props.rangeMs / 1000).toFixed(2)} s analysis range at full detail.
          Time between windows was not kept; it is drawn as a hatched break,
          never as idle time.
          <Show when={props.edgeFrames > 0}>
            {" "}
            {props.edgeFrames} frame{props.edgeFrames === 1 ? "" : "s"} touching
            a window edge {props.edgeFrames === 1 ? "is" : "are"} hidden because
            {props.edgeFrames === 1 ? " its" : " their"} work was only partly
            kept.
          </Show>
        </p>
        <div class="slice-strip-step">
          <button
            class="btn ghost compact"
            aria-label="Previous window"
            disabled={props.disabled || (props.activeIndex ?? 0) <= 0}
            onClick={() => step(-1)}
          >
            ← Window
          </button>
          <button
            class="btn ghost compact"
            aria-label="Next window"
            disabled={
              props.disabled ||
              (props.activeIndex ?? -1) >= props.windows.length - 1
            }
            onClick={() => step(1)}
          >
            Window →
          </button>
        </div>
      </div>
      <ol class="slice-window-list">
        <For each={props.windows}>
          {(window) => (
            <li>
              <button
                type="button"
                class="slice-window-chip"
                classList={{ active: props.activeIndex === window.index }}
                aria-pressed={props.activeIndex === window.index}
                disabled={props.disabled}
                title={window.reasons.join("\n")}
                onClick={() => props.onSelect(window.index)}
                data-slice-window={window.index}
              >
                <b>{window.label}</b>
                <span>{window.headline}</span>
                <em>{window.durationMs.toFixed(1)} ms</em>
              </button>
            </li>
          )}
        </For>
      </ol>
      <Show when={props.notice}>
        <p class="workspace-notice" role="status">
          {props.notice}
        </p>
      </Show>
    </section>
  );
}
