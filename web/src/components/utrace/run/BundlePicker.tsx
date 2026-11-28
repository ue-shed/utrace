import { Show, createSignal } from "solid-js";
import { filesFromDataTransfer } from "../../../lib/run-bundle/load";

/** Open a bundle or a capture index from local files, a dropped folder, or a URL. */
export function BundlePicker(props: {
  compact?: boolean;
  initialUrl?: string;
  onFiles: (files: File[]) => void;
  onUrl: (url: string) => void;
}) {
  const [dragging, setDragging] = createSignal(false);
  const [url, setUrl] = createSignal(props.initialUrl ?? "");
  const [open, setOpen] = createSignal(false);
  let filesInput: HTMLInputElement | undefined;
  let folderInput: HTMLInputElement | undefined;
  const take = (list: FileList | null | undefined) => {
    const files = list ? [...list] : [];
    if (files.length) props.onFiles(files);
  };
  const body = (
    <div class="bundle-picker" classList={{ compact: !!props.compact }} data-bundle-picker>
      <div
        class="dropzone bundle-drop"
        classList={{ dragging: dragging() }}
        onDragEnter={(event) => {
          event.preventDefault();
          setDragging(true);
        }}
        onDragOver={(event) => event.preventDefault()}
        onDragLeave={() => setDragging(false)}
        onDrop={async (event) => {
          event.preventDefault();
          setDragging(false);
          if (!event.dataTransfer) return;
          const files = await filesFromDataTransfer(event.dataTransfer);
          if (files.length) props.onFiles(files);
        }}
      >
        <p class="dropzone-kicker">Local files</p>
        <h2 class="dropzone-label">Drop a .utidx index, or a bundle folder</h2>
        <p class="dropzone-hint">
          A capture index, or bundle.json, digest.json and slice.utrace (plain or .gz). Files stay
          on this device.
        </p>
        <div class="bundle-picker-buttons">
          <button type="button" class="btn compact" onClick={() => filesInput?.click()}>
            Choose files…
          </button>
          <button type="button" class="btn compact ghost" onClick={() => folderInput?.click()}>
            Choose folder…
          </button>
        </div>
        <input
          ref={filesInput}
          type="file"
          multiple
          hidden
          aria-label="Bundle files"
          data-bundle-files
          accept=".utidx,.json,.utrace,.gz,application/json,application/gzip"
          onChange={(event) => {
            take(event.currentTarget.files);
            event.currentTarget.value = "";
          }}
        />
        <input
          ref={(element) => {
            folderInput = element;
            element.setAttribute("webkitdirectory", "");
          }}
          type="file"
          hidden
          aria-label="Bundle folder"
          data-bundle-folder
          onChange={(event) => {
            take(event.currentTarget.files);
            event.currentTarget.value = "";
          }}
        />
      </div>
      <form
        class="bundle-url-form"
        onSubmit={(event) => {
          event.preventDefault();
          const value = url().trim();
          if (value) props.onUrl(value);
        }}
      >
        <label>
          Index or bundle URL
          <input
            type="url"
            inputmode="url"
            placeholder="https://…/capture.utidx or …/bundle.json"
            value={url()}
            aria-label="Index or bundle URL"
            onInput={(event) => setUrl(event.currentTarget.value)}
          />
        </label>
        <button class="btn compact primary" type="submit" disabled={!url().trim()}>
          Open URL
        </button>
      </form>
    </div>
  );
  return (
    <Show when={props.compact} fallback={body}>
      <div class="bundle-picker-popover">
        <button class="btn ghost compact" aria-expanded={open()} onClick={() => setOpen((value) => !value)}>
          Open another
        </button>
        <Show when={open()}>
          <div class="bundle-picker-panel">{body}</div>
        </Show>
      </div>
    </Show>
  );
}
