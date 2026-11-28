import { For, Show, createMemo, createSignal, onCleanup, onMount } from "solid-js";
import { fitLabel, type FrameSeriesPoint, type WindowView } from "../../../lib/run-bundle/view";

export type ChartRegime = {
  index: number;
  t0: number;
  t1: number;
  /** Full description, used as the tooltip and when the band is wide. */
  label: string;
  /** Shorter forms for narrower bands, longest first. */
  shortLabels: string[];
  variable: boolean;
};

export type ChartWindow = WindowView & { t0: number; t1: number };

const LEFT = 52;
const RIGHT = 14;
const TOP = 30;
const HEIGHT = 238;
const BASE = HEIGHT - 44;

function niceStep(span: number, target: number): number {
  const raw = span / Math.max(1, target);
  const power = 10 ** Math.floor(Math.log10(raw));
  const unit = raw / power;
  return (unit >= 5 ? 10 : unit >= 2 ? 5 : unit >= 1 ? 2 : 1) * power;
}

/**
 * Whole-run frame time from the digest: frames as contiguous columns over
 * real time, regimes shaded behind them, and the slice windows marked.
 */
export function DigestFrameChart(props: {
  points: FrameSeriesPoint[];
  rangeSeconds: number;
  regimes: ChartRegime[];
  windows: ChartWindow[];
  p95Ms?: number;
  activeWindow?: number;
  onSelectWindow: (index: number) => void;
  /** When set, clicking a frame opens it. */
  onSelectFrame?: (point: FrameSeriesPoint) => void;
  /** When set, dragging across the chart opens that span (seconds). */
  onSelectRange?: (t0: number, t1: number) => void;
  /** A span to mark, such as the window of the finding under the pointer. */
  highlight?: { t0: number; t1: number };
}) {
  let svg!: SVGSVGElement;
  const [width, setWidth] = createSignal(900);
  const [hover, setHover] = createSignal<FrameSeriesPoint>();
  const [brush, setBrush] = createSignal<{ x0: number; x1: number }>();
  let dragStart: number | undefined;
  onMount(() => {
    const observer = new ResizeObserver((entries) => {
      const next = entries[0]?.contentRect.width;
      if (next) setWidth(next);
    });
    observer.observe(svg);
    onCleanup(() => observer.disconnect());
  });
  const plotWidth = () => Math.max(40, width() - LEFT - RIGHT);
  const span = () => Math.max(1e-9, props.rangeSeconds);
  const x = (seconds: number) => LEFT + (seconds / span()) * plotWidth();
  const [fullScale, setFullScale] = createSignal(false);
  /**
   * A loading hitch many times the p99 would flatten every other frame, so
   * the scale stops near the slow tail; clipped frames are marked and the
   * full scale is one click away.
   */
  const scale = createMemo(() => {
    const values = props.points.map((point) => point.ms).sort((a, b) => a - b);
    const max = Math.max(1, values[values.length - 1] ?? 1);
    const at = (fraction: number) => values[Math.min(values.length - 1, Math.max(0, Math.ceil(fraction * values.length) - 1))] ?? max;
    const cap = Math.max(at(0.99) * 1.15, at(0.95) * 1.5, at(0.5) * 3);
    const capped = values.length > 20 && max > cap * 1.5;
    return { max, cap, capped, above: capped ? values.filter((value) => value > cap).length : 0 };
  });
  const clipped = () => scale().capped && !fullScale();
  const yMax = createMemo(() => (clipped() ? scale().cap : scale().max * 1.08));
  const clippedMarks = createMemo(() => {
    if (!clipped()) return [];
    const seen = new Set<number>();
    return props.points.filter((point) => {
      if (point.ms <= yMax()) return false;
      const column = Math.round(x(point.t) / 4);
      if (seen.has(column)) return false;
      seen.add(column);
      return true;
    });
  });
  const y = (ms: number) => BASE - (Math.min(ms, yMax()) / yMax()) * (BASE - TOP);
  // Each frame is a column from its begin to the next frame's begin; when
  // frames outnumber pixels, a column keeps the worst frame it covers.
  const area = createMemo(() => {
    const points = props.points;
    if (!points.length) return "";
    const columns = Math.floor(plotWidth());
    if (points.length <= columns) {
      let path = "";
      points.forEach((point, index) => {
        const end = index + 1 < points.length ? points[index + 1].t : point.t + point.ms / 1000;
        const x0 = x(point.t);
        const x1 = Math.max(x0 + 0.75, x(end));
        path += `M${x0.toFixed(1)},${BASE}V${y(point.ms).toFixed(1)}H${x1.toFixed(1)}V${BASE}Z`;
      });
      return path;
    }
    const worst = new Float64Array(columns);
    for (const point of points) {
      const column = Math.min(columns - 1, Math.max(0, Math.floor(x(point.t) - LEFT)));
      if (point.ms > worst[column]) worst[column] = point.ms;
    }
    let path = "";
    worst.forEach((ms, column) => {
      if (ms > 0) path += `M${LEFT + column},${BASE}V${y(ms).toFixed(1)}h1V${BASE}Z`;
    });
    return path;
  });
  const ticks = createMemo(() => {
    const step = niceStep(span(), Math.max(2, Math.floor(plotWidth() / 90)));
    const values: number[] = [];
    for (let value = 0; value <= span() + 1e-9; value += step) values.push(value);
    return values;
  });
  const yTicks = createMemo(() => {
    const step = niceStep(yMax(), 3);
    const values: number[] = [];
    for (let value = 0; value <= yMax(); value += step) values.push(value);
    return values;
  });
  const localX = (clientX: number) => clientX - svg.getBoundingClientRect().left;
  const secondsAt = (x: number) => Math.max(0, Math.min(span(), ((x - LEFT) / plotWidth()) * span()));
  const interactive = () => props.onSelectFrame != null || props.onSelectRange != null;
  const onPointerDown = (event: PointerEvent) => {
    if (!interactive() || event.button !== 0) return;
    dragStart = localX(event.clientX);
    svg.setPointerCapture?.(event.pointerId);
  };
  const onPointerUp = (event: PointerEvent) => {
    if (dragStart == null) return;
    const start = dragStart;
    const end = localX(event.clientX);
    dragStart = undefined;
    setBrush(undefined);
    if (Math.abs(end - start) < 5) {
      const point = pointAt(event.clientX);
      if (point) props.onSelectFrame?.(point);
    } else if (props.onSelectRange) {
      const [a, b] = start < end ? [start, end] : [end, start];
      props.onSelectRange(secondsAt(a), secondsAt(b));
    }
  };
  const pointAt = (clientX: number) => {
    const rect = svg.getBoundingClientRect();
    const seconds = ((clientX - rect.left - LEFT) / plotWidth()) * span();
    const points = props.points;
    let low = 0;
    let high = points.length;
    while (low < high) {
      const middle = (low + high) >>> 1;
      if (points[middle].t <= seconds) low = middle + 1;
      else high = middle;
    }
    return points[Math.max(0, low - 1)];
  };
  return (
    <div class="digest-frame-chart">
      <Show when={scale().capped}>
        <div class="digest-scale-note" data-chart-scale>
          <Show
            when={clipped()}
            fallback={<span class="muted">Full scale to {scale().max.toFixed(0)} ms.</span>}
          >
            <span class="muted">
              Scale stops at {scale().cap.toFixed(0)} ms;{" "}
              {scale().above === 1 ? "1 frame above it is" : `${scale().above} frames above it are`} marked ▼
              (worst {scale().max.toFixed(0)} ms).
            </span>
          </Show>
          <button type="button" class="btn compact ghost" onClick={() => setFullScale((value) => !value)}>
            {clipped() ? "Show full scale" : "Fit the slow tail"}
          </button>
        </div>
      </Show>
      <div class="digest-chart-readout" aria-live="polite">
        <Show
          when={hover()}
          fallback={
            <span class="muted">
              {interactive()
                ? "Hover for a frame · click a frame or drag across frames to open them at full detail"
                : "Hover for a frame · click a window band (W1…) to open it at full detail"}
            </span>
          }
        >
          {(point) => (
            <output>
              Frame {point().frame + 1} · {point().t.toFixed(2)} s ·{" "}
              <b>{point().ms.toFixed(2)} ms</b>
              <Show when={point().regime >= 0}> · regime {point().regime + 1}</Show>
            </output>
          )}
        </Show>
      </div>
      <svg
        ref={svg}
        class="digest-chart-svg"
        width="100%"
        height={HEIGHT}
        role="img"
        aria-label="Frame time across the analysis range, with regimes shaded and slice windows marked"
        classList={{ interactive: interactive() }}
        onPointerMove={(event) => {
          setHover(pointAt(event.clientX));
          if (dragStart != null && props.onSelectRange) {
            setBrush({ x0: dragStart, x1: localX(event.clientX) });
          }
        }}
        onPointerLeave={() => setHover(undefined)}
        onPointerDown={onPointerDown}
        onPointerUp={onPointerUp}
        onPointerCancel={() => {
          dragStart = undefined;
          setBrush(undefined);
        }}
      >
        <For each={props.regimes}>
          {(regime) => (
            <g data-regime={regime.index}>
              <rect
                x={x(regime.t0)}
                y={TOP - 4}
                width={Math.max(0, x(regime.t1) - x(regime.t0))}
                height={BASE - TOP + 4}
                class="digest-regime-band"
                classList={{
                  odd: regime.index % 2 === 1,
                  variable: regime.variable,
                }}
              />
              <rect
                x={x(regime.t0)}
                y="4"
                width={Math.max(0, x(regime.t1) - x(regime.t0) - 1)}
                height="16"
                class="digest-regime-tab"
                classList={{ variable: regime.variable }}
              />
              <Show
                when={fitLabel(x(regime.t1) - x(regime.t0), [
                  regime.label,
                  ...regime.shortLabels,
                ])}
              >
                {(label) => (
                  <text x={x(regime.t0) + 4} y="16" class="digest-regime-label">
                    {label()}
                  </text>
                )}
              </Show>
              <title>{regime.label}</title>
            </g>
          )}
        </For>
        <For each={yTicks()}>
          {(value) => (
            <>
              <line x1={LEFT} x2={LEFT + plotWidth()} y1={y(value)} y2={y(value)} class="digest-grid" />
              <text x={LEFT - 6} y={y(value) + 4} text-anchor="end" class="digest-axis-label">
                {value.toLocaleString("en-US", { maximumFractionDigits: 1 })}
              </text>
            </>
          )}
        </For>
        <text x={LEFT - 6} y={TOP - 8} text-anchor="end" class="digest-axis-label">
          ms
        </text>
        <path d={area()} class="digest-frame-area" />
        <For each={clippedMarks()}>
          {(point) => (
            <path
              d={`M${(x(point.t) - 4).toFixed(1)},${TOP - 2}h8l-4,6z`}
              class="digest-clipped-mark"
            >
              <title>{`Frame ${point.frame + 1}: ${point.ms.toFixed(1)} ms, above the scale`}</title>
            </path>
          )}
        </For>
        <Show when={props.highlight}>
          {(band) => (
            <rect
              x={x(band().t0)}
              y={TOP - 4}
              width={Math.max(3, x(band().t1) - x(band().t0))}
              height={BASE - TOP + 4}
              class="digest-highlight-band"
              data-chart-highlight
            />
          )}
        </Show>
        <Show when={interactive() && hover()}>
          {(point) => (
            <line
              x1={x(point().t)}
              x2={x(point().t)}
              y1={TOP - 4}
              y2={BASE}
              class="digest-hover-line"
            />
          )}
        </Show>
        <Show when={brush()}>
          {(current) => (
            <rect
              x={Math.min(current().x0, current().x1)}
              y={TOP - 4}
              width={Math.abs(current().x1 - current().x0)}
              height={BASE - TOP + 4}
              class="digest-brush"
            />
          )}
        </Show>
        <Show when={props.p95Ms != null && props.p95Ms! < yMax()}>
          <line
            x1={LEFT}
            x2={LEFT + plotWidth()}
            y1={y(props.p95Ms!)}
            y2={y(props.p95Ms!)}
            class="digest-p95"
          />
          <text x={LEFT + plotWidth() - 4} y={y(props.p95Ms!) - 4} text-anchor="end" class="digest-p95-label">
            p95 {props.p95Ms!.toFixed(1)} ms
          </text>
        </Show>
        <For each={props.windows}>
          {(window) => {
            const left = () => x(window.t0);
            const bandWidth = () => Math.max(4, x(window.t1) - left());
            return (
              <g
                class="digest-window"
                classList={{ active: props.activeWindow === window.index }}
                role="button"
                tabindex="0"
                aria-label={`${window.label}: ${window.headline}. Open at full detail.`}
                data-chart-window={window.index}
                onPointerDown={(event) => event.stopPropagation()}
                onPointerUp={(event) => event.stopPropagation()}
                onClick={() => props.onSelectWindow(window.index)}
                onKeyDown={(event) => {
                  if (event.key === "Enter" || event.key === " ") {
                    event.preventDefault();
                    props.onSelectWindow(window.index);
                  }
                }}
              >
                <rect x={left()} y={TOP - 4} width={bandWidth()} height={BASE - TOP + 4} class="digest-window-band" />
                <rect x={left()} y={BASE + 3} width={bandWidth()} height="4" class="digest-window-tick" />
                <text x={left() + bandWidth() / 2} y={BASE + 18} text-anchor="middle" class="digest-window-label">
                  {window.label}
                </text>
                <title>{`${window.label} · ${window.durationMs.toFixed(1)} ms\n${window.reasons.join("\n")}`}</title>
              </g>
            );
          }}
        </For>
        <line x1={LEFT} x2={LEFT + plotWidth()} y1={BASE} y2={BASE} class="digest-axis" />
        <For each={ticks()}>
          {(value) => (
            <text x={x(value)} y={HEIGHT - 8} text-anchor="middle" class="digest-axis-label">
              {value.toLocaleString("en-US", { maximumFractionDigits: 2 })} s
            </text>
          )}
        </For>
      </svg>
    </div>
  );
}
