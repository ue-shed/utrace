/**
 * A `.utidx` index opened in the WASM Worker, read through byte ranges.
 *
 * `IndexHandle.open` reads the index tail; every query then reads only the
 * ranges it needs. Answers carry what they read (`io`), and the handle keeps
 * running totals so the page can show requests and bytes.
 */
import { currentWorkerGeneration, workerCall } from "../wasm-worker-client";
import type { WorkerTiming } from "../wasm-worker";
import { EMPTY_IO, type RangeIo } from "./range-source";
import type { IndexRequestIo } from "./worker-host";
import {
  RESPONSE_KIND,
  type IndexManifest,
  type IndexRequest,
  type IndexResultFor,
} from "./types";

export type IndexSource = { kind: "url"; url: string } | { kind: "file"; file: File };

export type IndexAnswer<T> = { data: T; io: IndexRequestIo; ms: number };

/** Default bytes one query may read before it is refused (see `maxBytes`). */
export const DEFAULT_QUERY_BYTES = 24 * 1024 * 1024;

export type IndexErrorKind = "budget" | "range-ignored" | "network" | "http" | "headers" | "changed" | "short-read" | "index";

/** A failed index read or query, with the kind the Worker reported. */
export class IndexQueryError extends Error {
  readonly kind: IndexErrorKind;
  readonly neededBytes?: number;

  constructor(kind: IndexErrorKind, message: string, neededBytes?: number) {
    super(message);
    this.name = "IndexQueryError";
    this.kind = kind;
    this.neededBytes = neededBytes;
  }
}

export function indexError(error: unknown): unknown {
  if (!(error instanceof Error) || error.name === "AbortError") return error;
  const match = error.message.match(/^\[([a-z-]+)(?::(\d+))?\] ([\s\S]*)$/);
  if (match) return new IndexQueryError(match[1] as IndexErrorKind, match[3], match[2] ? Number(match[2]) : undefined);
  return new IndexQueryError("index", error.message);
}

export function isAbort(error: unknown): boolean {
  return error instanceof DOMException ? error.name === "AbortError" : error instanceof Error && error.name === "AbortError";
}

function addIo(total: RangeIo, io: RangeIo): RangeIo {
  return {
    requests: total.requests + io.requests,
    rounds: total.rounds + io.rounds,
    bytes: total.bytes + io.bytes,
    cachedBytes: total.cachedBytes + io.cachedBytes,
    ms: total.ms + io.ms,
  };
}

let nextSessionId = 1_000_000;

export class IndexHandle {
  #sessionId: number;
  #generation: number;
  #closed = false;
  #io: RangeIo;
  #listeners = new Set<(io: RangeIo) => void>();

  readonly source: IndexSource;
  readonly label: string;
  readonly size: number;
  readonly manifest: IndexManifest;
  /** `fnv1a64:<hex>` of the capture the index was built from. */
  readonly sourceFingerprint: string;
  /** What opening read, and how long it took. */
  readonly openIo: IndexRequestIo;
  readonly openMs: number;

  private constructor(
    source: IndexSource,
    opened: {
      label: string;
      size: number;
      manifest: IndexManifest;
      fingerprint: string;
      io: IndexRequestIo;
      sessionId: number;
      generation: number;
    },
    openMs: number,
  ) {
    this.source = source;
    this.label = opened.label;
    this.size = opened.size;
    this.manifest = opened.manifest;
    this.sourceFingerprint = opened.fingerprint;
    this.openIo = opened.io;
    this.openMs = openMs;
    this.#sessionId = opened.sessionId;
    this.#generation = opened.generation;
    this.#io = { ...opened.io };
  }

  static async open(source: IndexSource, signal?: AbortSignal): Promise<IndexHandle> {
    const started = performance.now();
    const opened = await IndexHandle.#openSession(source, signal);
    return new IndexHandle(source, opened, performance.now() - started);
  }

  static async #openSession(source: IndexSource, signal?: AbortSignal) {
    const sessionId = nextSessionId++;
    let result: { json: string; timing: WorkerTiming };
    try {
      result = await workerCall({ message: { kind: "utrace-index-open", session_id: sessionId, source }, signal });
    } catch (error) {
      throw indexError(error);
    }
    const parsed = JSON.parse(result.json) as { kind: string; result: IndexManifest; source_fingerprint: string };
    if (parsed.kind !== "manifest") throw new IndexQueryError("index", "index open returned no manifest");
    return {
      sessionId,
      generation: currentWorkerGeneration(),
      label: result.timing.index_label ?? (source.kind === "url" ? source.url : source.file.name),
      size: result.timing.index_size ?? 0,
      manifest: parsed.result,
      fingerprint: parsed.source_fingerprint,
      io: result.timing.index_io ?? { ...EMPTY_IO, sessionRounds: 0, ranges: 0 },
    };
  }

  get io(): RangeIo {
    return { ...this.#io };
  }

  /** Called with the running totals after every request. */
  onIo(listener: (io: RangeIo) => void): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  hasSection(kind: string): boolean {
    return this.manifest.sections.some((section) => section.kind === kind);
  }

  sectionBytes(kind: string): number | undefined {
    return this.manifest.sections.find((section) => section.kind === kind)?.stored_len;
  }

  /**
   * Answer one request. `maxBytes` bounds what it may read (default
   * `DEFAULT_QUERY_BYTES`; `Infinity` for no bound); over it, the request
   * fails with kind `budget` before reading anything more.
   */
  async request<R extends IndexRequest>(
    request: R,
    options: { signal?: AbortSignal; maxBytes?: number } = {},
  ): Promise<IndexAnswer<IndexResultFor<R["kind"]>>> {
    if (this.#closed) throw new IndexQueryError("index", "the index was closed");
    // A replaced Worker lost the session: reopen it (one small read).
    if (this.#generation !== currentWorkerGeneration()) {
      const reopened = await IndexHandle.#openSession(this.source, options.signal);
      this.#sessionId = reopened.sessionId;
      this.#generation = reopened.generation;
      this.#record(reopened.io);
    }
    const started = performance.now();
    const maxBytes = options.maxBytes ?? DEFAULT_QUERY_BYTES;
    let result: { json: string; timing: WorkerTiming };
    try {
      result = await workerCall({
        message: {
          kind: "utrace-index-run",
          session_id: this.#sessionId,
          request: JSON.stringify(request),
          max_bytes: Number.isFinite(maxBytes) ? maxBytes : undefined,
        },
        signal: options.signal,
      });
    } catch (error) {
      throw indexError(error);
    }
    const io = result.timing.index_io ?? { ...EMPTY_IO, sessionRounds: 0, ranges: 0 };
    this.#record(io);
    const parsed = JSON.parse(result.json) as { kind: string; result: unknown };
    const expected = RESPONSE_KIND[request.kind];
    if (parsed.kind !== expected) {
      throw new IndexQueryError("index", `index answered a ${request.kind} request with ${parsed.kind}`);
    }
    return { data: parsed.result as IndexResultFor<R["kind"]>, io, ms: performance.now() - started };
  }

  #record(io: RangeIo) {
    this.#io = addIo(this.#io, io);
    for (const listener of this.#listeners) listener(this.io);
  }

  close(): void {
    if (this.#closed) return;
    this.#closed = true;
    this.#listeners.clear();
    if (this.#generation === currentWorkerGeneration()) {
      void workerCall({ message: { kind: "utrace-index-close", session_id: this.#sessionId } }).catch(() => undefined);
    }
  }
}
