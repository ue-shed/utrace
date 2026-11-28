import { createSignal, onCleanup } from "solid-js";

/** Keyboard and pointer resizing without installing global pointer listeners. */
export function WorkspaceSplitter(props: {
  height: number;
  onHeight: (height: number) => void;
}) {
  const [origin, setOrigin] = createSignal<{
    y: number;
    height: number;
  } | null>(null);
  const resize = (height: number) =>
    props.onHeight(Math.min(720, Math.max(180, height)));
  onCleanup(() => setOrigin(null));
  return (
    <div
      class="workspace-splitter"
      role="separator"
      tabindex={0}
      aria-label="Resize timing view"
      aria-orientation="horizontal"
      aria-valuemin={180}
      aria-valuemax={720}
      aria-valuenow={props.height}
      onKeyDown={(event) => {
        if (event.key === "ArrowUp" || event.key === "ArrowDown") {
          event.preventDefault();
          resize(props.height + (event.key === "ArrowDown" ? 32 : -32));
        }
        if (event.key === "Home" || event.key === "End") {
          event.preventDefault();
          resize(event.key === "Home" ? 180 : 720);
        }
      }}
      onPointerDown={(event) => {
        if (event.button !== 0) return;
        event.currentTarget.setPointerCapture(event.pointerId);
        setOrigin({ y: event.clientY, height: props.height });
      }}
      onPointerMove={(event) => {
        const start = origin();
        if (start) resize(start.height + event.clientY - start.y);
      }}
      onPointerUp={(event) => {
        setOrigin(null);
        event.currentTarget.releasePointerCapture(event.pointerId);
      }}
      onPointerCancel={() => setOrigin(null)}
      onLostPointerCapture={() => setOrigin(null)}
    >
      <span />
    </div>
  );
}
