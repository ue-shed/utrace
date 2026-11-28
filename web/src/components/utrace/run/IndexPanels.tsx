import { For, Show } from "solid-js";
import { formatBytes } from "../../../lib/format";
import type { IndexHandle } from "../../../lib/utrace-index/client";
import type { RangeIo } from "../../../lib/utrace-index/range-source";
import type { IndexBookmarks } from "../../../lib/utrace-index/types";

/** Requests and bytes, the way the run header reports index reads. */
export function ioSummary(io: RangeIo): string {
  return `${io.requests.toLocaleString()} request${io.requests === 1 ? "" : "s"} · ${formatBytes(io.bytes)}`;
}

export function IndexInfoPanel(props: { handle: IndexHandle }) {
  const manifest = () => props.handle.manifest;
  const sections = () => [...manifest().sections].sort((a, b) => b.stored_len - a.stored_len);
  return (
    <div class="run-two-col" data-index-info>
      <section class="panel run-panel">
        <h2>Capture index</h2>
        <dl class="kv">
          <dt>Capture</dt>
          <dd>
            {manifest().source.name} · {formatBytes(manifest().source.bytes)}
          </dd>
          <dt>Fingerprint</dt>
          <dd class="mono">{props.handle.sourceFingerprint}</dd>
          <dt>Index</dt>
          <dd>
            {props.handle.label} · {formatBytes(props.handle.size)} · format {manifest().format_version}
          </dd>
          <dt>Built by</dt>
          <dd>{manifest().builder}</dd>
          <dt>CPU scopes</dt>
          <dd>
            {manifest().completed_scope_count.toLocaleString()} ended of {manifest().begin_count.toLocaleString()} begun ·{" "}
            {manifest().page_count.toLocaleString()} pages · {manifest().threads.length} threads
          </dd>
          <dt>Read so far</dt>
          <dd>{ioSummary(props.handle.io)}</dd>
        </dl>
      </section>
      <section class="panel run-panel">
        <h2>Sections</h2>
        <p class="muted">Each is read only when a question needs it.</p>
        <table class="run-index-sections">
          <thead>
            <tr>
              <th>Section</th>
              <th class="num">Stored</th>
              <th class="num">Items</th>
            </tr>
          </thead>
          <tbody>
            <For each={sections()}>
              {(section) => (
                <tr>
                  <td>{section.kind.replace(/_/g, " ")}</td>
                  <td class="num">{formatBytes(section.stored_len)}</td>
                  <td class="num">{section.item_count.toLocaleString()}</td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
      </section>
    </div>
  );
}

/** Bookmarks from the index; each opens the frame it falls in. */
export function BookmarkList(props: {
  bookmarks: IndexBookmarks;
  secondsAt: (cycle: number) => number;
  onOpen: (cycle: number) => void;
}) {
  return (
    <section class="run-section" aria-label="Bookmarks" data-index-bookmarks>
      <div class="workspace-panel-heading">
        <h2>Bookmarks</h2>
        <span class="muted">
          {props.bookmarks.bookmark_count.toLocaleString()} in the capture
          {props.bookmarks.truncated ? `, first ${props.bookmarks.bookmarks.length} listed` : ""} · times from the
          analysis range start (negative: before it, while loading) · click one to open the frame it falls in
        </span>
      </div>
      <Show when={props.bookmarks.bookmarks.length} fallback={<p class="muted">No bookmarks.</p>}>
        <ol class="run-bookmark-list">
          <For each={props.bookmarks.bookmarks}>
            {(bookmark) => (
              <li>
                <button type="button" class="run-bookmark" onClick={() => props.onOpen(bookmark.cycle)}>
                  <span class="mono" classList={{ "run-bookmark-before": props.secondsAt(bookmark.cycle) < 0 }}>
                    {props.secondsAt(bookmark.cycle).toFixed(3)} s
                  </span>
                  <span>{bookmark.message}</span>
                </button>
              </li>
            )}
          </For>
        </ol>
      </Show>
    </section>
  );
}
