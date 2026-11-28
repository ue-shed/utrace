import {
  For,
  Show,
  createMemo,
  createSignal,
  onCleanup,
  onMount,
} from "solid-js";
import type { FrameSelection } from "../../lib/frame-selection";
import { createSegmentedScale } from "../../lib/segmented-scale";
import type { FrameTimingSummary } from "../../lib/types";
import type { FramePoint, FrameSeries } from "../Charts";

/** A kept time window drawn as its own segment of the axis (slices only). */
export type NavigatorSegment = { start: number; end: number; label: string };

/** The pointer and the bars share the same time scale, including downsampled data. */
export function FrameNavigatorPlot(props: {
  frames: FrameTimingSummary[];
  points: FramePoint[];
  series: FrameSeries[];
  cycleFrequency?: number;
  selection?: FrameSelection | null;
  onChange?: (selection: FrameSelection | null) => void;
  onCommit?: (selection: FrameSelection | null) => void;
  onClear?: () => void;
  /** Draw only these windows, side by side, with explicit gaps between them. */
  segments?: NavigatorSegment[];
  clearLabel?: string;
}) {
  let svg!: SVGSVGElement;
  const [fitPeaks, setFitPeaks] = createSignal(false);
  const [width, setWidth] = createSignal(1000);
  const [drag, setDrag] = createSignal<{ anchor: number; end: number }>();
  const [dragBounds, setDragBounds] = createSignal<[number, number]>();
  const [hover, setHover] = createSignal<FrameTimingSummary>();
  const frames = createMemo(() =>
    [...props.frames].sort((a, b) => a.begin_cycle - b.begin_cycle),
  );
  const begin = () => dragBounds()?.[0] ?? frames()[0]?.begin_cycle ?? 0;
  const end = () =>
    dragBounds()?.[1] ?? frames().at(-1)?.end_cycle ?? begin() + 1;
  const plotWidth = () => Math.max(1, width() - 66);
  const segmented = createMemo(() =>
    props.segments?.length
      ? createSegmentedScale(props.segments, 48, plotWidth(), 22)
      : undefined,
  );
  const x = (cycle: number) => {
    const scale = segmented();
    if (scale) return scale.toX(cycle);
    return 48 + ((cycle - begin()) / Math.max(1, end() - begin())) * plotWidth();
  };
  const peak = createMemo(() =>
    Math.max(
      1,
      ...props.points.flatMap((p) => props.series.map((s) => p[s.key])),
    ),
  );
  const maximum = () =>
    !fitPeaks() && props.series.every((s) => s.key.endsWith("_ms"))
      ? Math.min(peak(), 50)
      : peak();
  const y = (value: number) => 112 - Math.min(value / maximum(), 1) * 94;
  const frameAt = (clientX: number) => {
    const rect = svg.getBoundingClientRect();
    const scale = segmented();
    const cycle = scale
      ? scale.toCycle(clientX - rect.left)
      : begin() +
        Math.max(0, Math.min(1, (clientX - rect.left - 48) / plotWidth())) *
          (end() - begin());
    const rows = frames();
    let low = 0,
      high = rows.length;
    while (low < high) {
      const middle = (low + high) >>> 1;
      if (rows[middle].begin_cycle <= cycle) low = middle + 1;
      else high = middle;
    }
    return rows[Math.max(0, low - 1)];
  };
  const selection = () => {
    const current = drag();
    return current
      ? {
          startFrame: Math.min(current.anchor, current.end),
          endFrame: Math.max(current.anchor, current.end),
        }
      : props.selection;
  };
  const selected = createMemo(() => {
    const range = selection();
    if (!range) return;
    const rows = frames().filter(
      (f) =>
        f.frame_number >= range.startFrame && f.frame_number <= range.endFrame,
    );
    if (!rows.length) return;
    return { left: x(rows[0].begin_cycle), right: x(rows.at(-1)!.end_cycle) };
  });
  const cancel = () => {
    if (drag()) {
      setDrag(undefined);
      setDragBounds(undefined);
      props.onChange?.(props.selection ?? null);
    }
  };
  const commit = (next: FrameSelection) => {
    props.onChange?.(next);
    props.onCommit?.(next);
  };
  onMount(() => {
    const observer = new ResizeObserver((entries) =>
      setWidth(entries[0].contentRect.width),
    );
    observer.observe(svg);
    onCleanup(() => observer.disconnect());
  });
  return (
    <div class="frame-navigator-plot">
      <div class="frame-plot-help">
        <For each={props.series}>
          {(series) => <span style={{ color: series.color }}>{series.name}</span>}
        </For>
        <span>Drag on the chart to select · Click a frame · Esc to clear</span>
        <Show when={hover()}>
          {(frame) => (
            <output>
              Frame {frame().frame_number} ·{" "}
              {props.cycleFrequency
                ? (
                    (frame().duration_cycles * 1000) /
                    props.cycleFrequency
                  ).toFixed(2) + " ms"
                : frame().duration_cycles.toLocaleString() + " cycles"}
            </output>
          )}
        </Show>
        <button
          class="btn ghost compact"
          aria-pressed={fitPeaks()}
          onClick={() => setFitPeaks((value) => !value)}
        >
          {fitPeaks() ? "50 ms scale" : "Fit peaks"}
        </button>
        <button
          class="btn ghost compact"
          disabled={!props.selection}
          onClick={props.onClear}
        >
          {props.clearLabel ?? "Full capture"}
        </button>
      </div>
      <svg
        ref={svg}
        class="frame-brush-chart"
        width="100%"
        height="140"
        role="group"
        tabindex="0"
        aria-label="Frame timing chart. Drag to select a range; arrow keys select adjacent frames; Shift extends the selection; Escape clears."
        onPointerDown={(event) => {
          if (event.button !== 0) return;
          const frame = frameAt(event.clientX);
          if (!frame) return;
          event.preventDefault();
          svg.focus();
          svg.setPointerCapture(event.pointerId);
          setDragBounds([begin(), end()]);
          setDrag({ anchor: frame.frame_number, end: frame.frame_number });
        }}
        onPointerMove={(event) => {
          const frame = frameAt(event.clientX);
          setHover(frame);
          if (drag() && frame)
            setDrag({ anchor: drag()!.anchor, end: frame.frame_number });
        }}
        onPointerUp={(event) => {
          if (!drag()) return;
          const next = selection()!;
          setDrag(undefined);
          setDragBounds(undefined);
          svg.releasePointerCapture(event.pointerId);
          commit(next);
        }}
        onPointerCancel={cancel}
        onLostPointerCapture={cancel}
        onPointerLeave={() => {
          if (!drag()) setHover(undefined);
        }}
        onKeyDown={(event) => {
          if (event.key === "Escape") {
            event.preventDefault();
            cancel();
            props.onClear?.();
            return;
          }
          if (!["ArrowLeft", "ArrowRight", "Home", "End"].includes(event.key))
            return;
          event.preventDefault();
          const rows = frames();
          if (!rows.length) return;
          const current = props.selection;
          const index = rows.findIndex(
            (f) => f.frame_number === current?.endFrame,
          );
          const nextIndex =
            event.key === "Home"
              ? 0
              : event.key === "End"
                ? rows.length - 1
                : Math.max(
                    0,
                    Math.min(
                      rows.length - 1,
                      index + (event.key === "ArrowRight" ? 1 : -1),
                    ),
                  );
          const number = rows[nextIndex].frame_number;
          commit({
            startFrame:
              event.shiftKey && current
                ? Math.min(current.startFrame, number)
                : number,
            endFrame:
              event.shiftKey && current
                ? Math.max(current.startFrame, number)
                : number,
          });
        }}
      >
        <For each={[0, 0.5, 1]}>
          {(fraction) => (
            <>
              <line
                x1="48"
                x2={width() - 18}
                y1={y(maximum() * fraction)}
                y2={y(maximum() * fraction)}
                stroke="#35424c"
              />
              <text
                x="42"
                y={y(maximum() * fraction) + 4}
                text-anchor="end"
                fill="#a8b6c2"
                font-size="10"
              >
                {(maximum() * fraction).toLocaleString(undefined, {
                  maximumFractionDigits: 1,
                })}
              </text>
            </>
          )}
        </For>
        <For each={props.series}>
          {(series) => (
            <path
              d={props.points
                .map(
                  (point) =>
                    `M${x(point.begin_cycle)},112V${y(point[series.key])}`,
                )
                .join("")}
              stroke={series.color}
              stroke-width="2"
              fill="none"
            />
          )}
        </For>
        <Show when={peak() > maximum()}>
          <text x="50" y="10" fill="#e1aa4e" font-size="10">
            Peaks clipped at {maximum()} ms · hover for exact duration
          </text>
        </Show>
        <Show when={segmented()}>
          {(scale) => (
            <>
              <For each={scale().gaps}>
                {(gap) => (
                  <g data-navigator-gap>
                    <rect
                      x={gap.x0 + 2}
                      y="12"
                      width={Math.max(1, gap.x1 - gap.x0 - 4)}
                      height="101"
                      fill="url(#navigator-gap-hatch)"
                    />
                    <title>
                      Not kept: {props.cycleFrequency
                        ? `${((gap.endCycle - gap.startCycle) / props.cycleFrequency).toFixed(2)} s`
                        : `${(gap.endCycle - gap.startCycle).toLocaleString()} cycles`}{" "}
                      between windows was not sliced
                    </title>
                  </g>
                )}
              </For>
              <For each={scale().segments}>
                {(segment, index) => (
                  <text
                    data-navigator-segment
                    x={segment.x0 + 2}
                    y="133"
                    fill="#a8b6c2"
                    font-size="10"
                  >
                    {props.segments?.[index()]?.label ?? ""}
                  </text>
                )}
              </For>
            </>
          )}
        </Show>
        <defs>
          <pattern
            id="navigator-gap-hatch"
            width="6"
            height="6"
            patternUnits="userSpaceOnUse"
            patternTransform="rotate(45)"
          >
            <rect width="6" height="6" fill="#151a20" />
            <line x1="0" y1="0" x2="0" y2="6" stroke="#3b4652" stroke-width="2" />
          </pattern>
        </defs>
        <For each={segmented() ? [] : [0, 0.2, 0.4, 0.6, 0.8, 1]}>
          {(fraction) => (
            <text
              x={48 + fraction * plotWidth()}
              y="133"
              text-anchor={fraction === 1 ? "end" : "start"}
              fill="#a8b6c2"
              font-size="10"
            >
              {props.cycleFrequency
                ? (
                    ((end() - begin()) * fraction) /
                    props.cycleFrequency
                  ).toFixed(1) + " s"
                : Math.round((end() - begin()) * fraction).toLocaleString() +
                  " cy"}
            </text>
          )}
        </For>
        <Show when={selected()}>
          {(range) => (
            <rect
              data-frame-selection
              x={range().left}
              y="12"
              width={Math.max(2, range().right - range().left)}
              height="101"
              fill="#61bded"
              fill-opacity="0.2"
              stroke="#61bded"
            />
          )}
        </Show>
      </svg>
    </div>
  );
}
