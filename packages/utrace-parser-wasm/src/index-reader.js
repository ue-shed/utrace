import initWasm, { UtraceIndexSession } from "./wasm-index/utrace_index_wasm.js";
import { ByteRangeSource } from "./range-source.js";

export { UtraceIndexSession };
export { ByteRangeSource, RangeSourceError, bufferBackend, coalesce, fileBackend, urlBackend } from "./range-source.js";

let initialization;

/** Initialize the index WASM module. Browsers load the bundled binary by default. */
export function initIndexReader(module) {
  initialization ??= initWasm(module === undefined ? undefined : { module_or_path: module })
    .then(() => undefined)
    .catch((error) => {
      initialization = undefined;
      throw error;
    });
  return initialization;
}

function readBudget(maxBytes) {
  if (maxBytes === Infinity) return undefined;
  if (!Number.isSafeInteger(maxBytes) || maxBytes < 0) throw new RangeError("invalid maxBytes");
  return { remaining: maxBytes, limit: maxBytes };
}

const openClient = Symbol();
const MAX_ROUNDS = 256;
const DEFAULT_QUERY_BYTES = 24 * 1024 * 1024;

/** Open and validate the index. The opening budget includes the HTTP suffix read. */
export function openUtraceIndex(backend, options) {
  return UtraceIndexClient[openClient](backend, options);
}

/** Serializes queries on the underlying plan/supply session. */
export class UtraceIndexClient {
  #session;
  #source;
  #maxBytes;
  #closed = new AbortController();
  #queue = Promise.resolve();

  static async [openClient](backend, options = {}) {
    const { signal, filename = backend.label, wasm, maxBytes = DEFAULT_QUERY_BYTES, ...rangeOptions } = options;
    const budget = readBudget(maxBytes);
    signal?.throwIfAborted();
    const source = new ByteRangeSource(backend, rangeOptions);
    await initIndexReader(wasm);
    const size = await source.open(signal, budget);
    const client = new UtraceIndexClient(new UtraceIndexSession(filename, size), source, maxBytes);
    try {
      await client.#drive('{"kind":"manifest"}', "manifest", signal, budget);
      return client;
    } catch (error) {
      client.release();
      throw error;
    }
  }

  constructor(session, source, maxBytes) {
    this.#session = session;
    this.#source = source;
    this.#maxBytes = maxBytes;
  }

  manifest(options) { return this.#request("manifest", undefined, options); }
  frames(options) { return this.#request("frames", undefined, options); }
  /** Set approximate_count to allow an upper-bound total from overview levels. */
  overview(query, options) { return this.#request("overview", query, options); }
  intervals(query, options) { return this.#request("intervals", query, options); }
  timerStats(query, options) { return this.#request("timer_stats", query, options); }
  instances(query, options) { return this.#request("instances", query, options); }
  butterfly(query, options) { return this.#request("butterfly", query, options); }
  callTree(query, options) { return this.#request("call_tree", query, options); }
  bookmarks(query, options) { return this.#request("bookmarks", query, options); }
  logs(query, options) { return this.#request("logs", query, options); }
  gpuIntervals(query, options) { return this.#request("gpu_intervals", query, options); }
  gpuFrame(query, options) { return this.#request("gpu_frame", query, options); }
  digest(options) { return this.#request("digest", undefined, options, "json"); }
  dashboard(options) { return this.#request("dashboard", undefined, options, "json"); }
  inventory(options) { return this.#request("inventory", undefined, options, "json"); }

  /** Cumulative I/O, including opening the index. */
  io() { return { ...this.#source.io }; }

  /** Abort queued and active queries, drop the cache, and free the WASM session. */
  release() {
    if (this.#closed.signal.aborted) return;
    this.#closed.abort(new Error("index client released"));
    this.#session.free();
    // Retain only the counters after disposing of the backend and its cache.
    this.#source = { io: this.#source.io };
  }

  async #request(kind, query, options = {}, responseKind = kind) {
    const request = JSON.stringify({ ...query, kind });
    const { signal, maxBytes = this.#maxBytes } = options;
    const budget = readBudget(maxBytes);
    const activeSignal = signal ? AbortSignal.any([this.#closed.signal, signal]) : this.#closed.signal;
    activeSignal.throwIfAborted();
    const run = this.#queue.then(() => this.#drive(request, responseKind, activeSignal, budget));
    this.#queue = run.catch(() => undefined);
    return run;
  }

  async #drive(request, responseKind, signal, budget) {
    signal?.throwIfAborted();
    let previous;
    try {
      for (let round = 0; round <= MAX_ROUNDS; round += 1) {
        const output = this.#session.run(request);
        const step = JSON.parse(output);
        if (step.type === "done" && step.kind === responseKind) {
          return step.kind === "manifest"
            ? { ...step.result, source_fingerprint: step.source_fingerprint }
            : step.result;
        }
        if (step.type !== "need") throw new Error(`unexpected index response for ${responseKind}`);
        if (round === MAX_ROUNDS) throw new Error(`index request did not finish in ${MAX_ROUNDS} rounds`);
        if (output === previous || !step.ranges.length) throw new Error("index session made no progress");
        previous = output;
        const bytes = await this.#source.read(step.ranges, { signal, budget });
        signal?.throwIfAborted();
        step.ranges.forEach(({ offset }, index) => this.#session.supply(offset, bytes[index]));
      }
    } catch (error) {
      if (!this.#closed.signal.aborted) this.#session.release();
      throw typeof error === "string" ? new Error(error) : error;
    }
  }
}
