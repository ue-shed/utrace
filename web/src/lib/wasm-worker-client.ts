import { ParseRequestError, type TimedResult } from "./api";
import type { WasmCommand, WasmResponse, WorkerTiming } from "./wasm-worker";
import { UTRACE_SPAN } from "./perf-span-types";
import {
  beginUtraceSpan,
  endUtraceSpan,
  recordRemoteUtraceSpans,
  type UtraceSpanHandle,
} from "./perf-spans";
import type {
  UtraceDashboard,
  UtraceGpuTimelineQuery,
  UtraceProgressEvent,
  UtraceTimerStatsQuery,
  UtraceTimelineQuery,
} from "./types";
import type { UtraceDashboardQuery } from "./api";

type WasmOperation = "uasset-inspect" | "utrace-inventory" | "utrace-dashboard" | "utrace-dashboard-bundle";

declare const utraceSessionIdBrand: unique symbol;

/** Opaque handle for a retained browser-side UTrace session. */
export type UtraceSessionId = string & {
  readonly [utraceSessionIdBrand]: "UtraceSessionId";
};

type Pending = {
  resolve: (value: { json: string; timing: WorkerTiming }) => void;
  reject: (reason: Error) => void;
  sentAt: number;
  parentSpan?: UtraceSpanHandle;
  roundTripSpan: UtraceSpanHandle;
  onProgress?: (json: string, timing: WorkerTiming) => void;
};

let worker: Worker | null = null;
let workerGeneration = 0;

/** Changes whenever the Worker is replaced, which drops every session in it. */
export function currentWorkerGeneration(): number {
  return workerGeneration;
}
let preparation: Promise<void> | null = null;
let nextId = 1;
const pending = new Map<number, Pending>();

function getWorker(): Worker {
  if (worker) return worker;
  workerGeneration += 1;
  worker = new Worker(new URL("./wasm-worker.ts", import.meta.url), { type: "module" });
  worker.onmessage = (event: MessageEvent<WasmResponse>) => {
    const entry = pending.get(event.data.id);
    if (!entry) return;
    recordRemoteUtraceSpans({ spans: event.data.timing.spans, parent: entry.parentSpan });
    if ("kind" in event.data) {
      try {
        entry.onProgress?.(event.data.json, event.data.timing);
      } catch (error) {
        pending.delete(event.data.id);
        endUtraceSpan(entry.roundTripSpan, { error });
        entry.reject(error instanceof Error ? error : new Error(String(error)));
      }
      return;
    }
    pending.delete(event.data.id);
    if (event.data.ok) {
      endUtraceSpan(entry.roundTripSpan, {
        attributes: { "worker.response_bytes": event.data.json.length },
      });
      entry.resolve({
        json: event.data.json,
        timing: {
          ...event.data.timing,
          worker_round_trip_ms: performance.now() - entry.sentAt,
        },
      });
    }
    else {
      const error = new Error(event.data.error ?? "WASM parser worker failed");
      endUtraceSpan(entry.roundTripSpan, { error });
      entry.reject(error);
    }
  };
  worker.onerror = (event) => {
    const error = new Error(event.message || "WASM parser worker crashed");
    for (const entry of pending.values()) {
      endUtraceSpan(entry.roundTripSpan, { error });
      entry.reject(error);
    }
    pending.clear();
    worker?.terminate();
    worker = null;
    preparation = null;
  };
  return worker;
}

export function cancelWasmParsing(): void {
  worker?.terminate();
  worker = null;
  preparation = null;
  const error = new Error("WASM parsing cancelled");
  for (const entry of pending.values()) {
    endUtraceSpan(entry.roundTripSpan, { error });
    entry.reject(error);
  }
  pending.clear();
}

/** Best-effort preparation while the viewer is empty; file loading still awaits initialization. */
export function prepareUtraceWasm(): Promise<void> {
  if (preparation) return preparation;
  const preparingWorker = getWorker();
  const span = beginUtraceSpan({ name: UTRACE_SPAN.prepare, domain: "browser" });
  preparation = workerCall({ message: { kind: "utrace-prepare" }, parentSpan: span }).then(
    () => { endUtraceSpan(span); },
    (error: unknown) => {
      endUtraceSpan(span, { error });
      if (worker === preparingWorker && pending.size === 0) cancelWasmParsing();
    },
  );
  return preparation;
}

export async function parseWithWasm<T>(request: { kind: WasmOperation; file: File; options?: Record<string, number | undefined> }): Promise<TimedResult<T>> {
  const started = performance.now();
  const readStarted = performance.now();
  const bytes = await request.file.arrayBuffer();
  const inputReadMs = performance.now() - readStarted;
  const id = nextId++;
  const result = await new Promise<{ json: string; timing: WorkerTiming }>((resolve, reject) => {
    const sentAt = performance.now();
    const roundTripSpan = beginUtraceSpan({
      name: UTRACE_SPAN.workerRoundTrip,
      domain: "browser",
      attributes: { "worker.request_kind": request.kind },
    });
    pending.set(id, { resolve, reject, sentAt, roundTripSpan });
    getWorker().postMessage({
      id,
      kind: request.kind,
      filename: request.file.name,
      bytes,
      options: request.options ?? {},
    }, [bytes]);
  });
  const jsonStarted = performance.now();
  try {
    return {
      data: JSON.parse(result.json) as T,
      timing: {
        backend: "wasm",
        client_ms: performance.now() - started,
        json_parse_ms: performance.now() - jsonStarted,
        input_read_ms: inputReadMs,
        ...result.timing,
      },
    };
  } catch {
    throw new ParseRequestError(422, { error: "WASM parser returned non-JSON output" });
  }
}

/**
 * Send one command to the Worker. With `signal`, an abort rejects at once and
 * asks the Worker to stop the request (index requests stop their fetches).
 */
export async function workerCall(
  input: {
    message: WasmCommand;
    transfers?: Transferable[];
    parentSpan?: UtraceSpanHandle;
    onProgress?: (json: string, timing: WorkerTiming) => void;
    signal?: AbortSignal;
  },
): Promise<{ json: string; timing: WorkerTiming }> {
  input.signal?.throwIfAborted();
  const id = nextId++;
  return new Promise((resolve, reject) => {
    const requestKind = input.message.kind;
    const roundTripSpan = beginUtraceSpan({
      name: UTRACE_SPAN.workerRoundTrip,
      domain: "browser",
      parent: input.parentSpan,
      attributes: { "worker.request_kind": requestKind },
    });
    const signal = input.signal;
    const onAbort = () => {
      if (!pending.delete(id)) return;
      const reason = signal?.reason ?? new DOMException("aborted", "AbortError");
      endUtraceSpan(roundTripSpan, { error: reason });
      worker?.postMessage({ kind: "utrace-index-abort", target: id, id: nextId++ });
      reject(reason);
    };
    signal?.addEventListener("abort", onAbort, { once: true });
    pending.set(id, {
      resolve: (value) => {
        signal?.removeEventListener("abort", onAbort);
        resolve(value);
      },
      reject: (reason) => {
        signal?.removeEventListener("abort", onAbort);
        reject(reason);
      },
      sentAt: performance.now(),
      parentSpan: input.parentSpan,
      roundTripSpan,
      onProgress: input.onProgress,
    });
    getWorker().postMessage({ ...input.message, id }, input.transfers ?? []);
  });
}

export async function parseUtraceProgressWithWasm(
  input: {
    file: File;
    options: UtraceDashboardQuery;
    onEvent: (event: UtraceProgressEvent) => void;
    onSession?: (sessionId: UtraceSessionId) => void;
    signal?: AbortSignal;
    parentSpan?: UtraceSpanHandle;
  },
): Promise<TimedResult<UtraceDashboard> & { sessionId: UtraceSessionId }> {
  input.signal?.throwIfAborted();
  const started = performance.now();
  const sessionId = nextId++;
  let parseMs = 0;
  let jsonParseMs = 0;
  let finalDashboard: UtraceDashboard | undefined;
  const dispatch = (json: string) => {
    const jsonSpan = beginUtraceSpan({
      name: UTRACE_SPAN.jsonDecode,
      domain: "browser",
      parent: input.parentSpan,
      attributes: { "json.bytes": json.length },
    });
    const jsonStarted = performance.now();
    const decoded = JSON.parse(json) as UtraceProgressEvent | UtraceProgressEvent[];
    jsonParseMs += performance.now() - jsonStarted;
    endUtraceSpan(jsonSpan, {
      attributes: { "json.event_count": Array.isArray(decoded) ? decoded.length : 1 },
    });
    for (const event of Array.isArray(decoded) ? decoded : [decoded]) {
      input.onEvent(event);
      if (event.type === "complete") finalDashboard = event.dashboard;
    }
  };
  const sessionWorker = getWorker();
  const startupTiming = (await workerCall({
    message: {
      kind: "utrace-progress-start",
      session_id: sessionId,
      filename: input.file.name,
      total_bytes: input.file.size,
      options: input.options,
    },
    parentSpan: input.parentSpan,
  })).timing;
  input.onSession?.(String(sessionId) as UtraceSessionId);
  const fileSpan = beginUtraceSpan({
    name: UTRACE_SPAN.fileStream,
    domain: "browser",
    parent: input.parentSpan,
    attributes: {
      "utrace.filename": input.file.name,
      "utrace.file_bytes": input.file.size,
    },
  });
  let fileSpanEnded = false;
  const endFileSpan = (input: { error?: unknown } = {}) => {
    if (fileSpanEnded) return;
    fileSpanEnded = true;
    endUtraceSpan(fileSpan, {
      ...input,
      attributes: { "utrace.chunk_count": chunkCount },
    });
  };
  let chunkCount = 0;
  const abort = async () => {
    if (worker !== sessionWorker) return;
    await workerCall({
      message: { kind: "utrace-progress-cancel", session_id: sessionId },
      parentSpan: input.parentSpan,
    }).catch(() => undefined);
  };
  const abortListener = () => void abort();
  input.signal?.addEventListener("abort", abortListener, { once: true });
  try {
    input.signal?.throwIfAborted();
    await workerCall({
      message: { kind: "utrace-progress-read", session_id: sessionId, file: input.file },
      parentSpan: input.parentSpan,
      onProgress: (json, timing) => {
        input.signal?.throwIfAborted();
        chunkCount += 1;
        parseMs += timing.parse_ms;
        dispatch(json);
      },
    });
    input.signal?.throwIfAborted();
    endFileSpan();
    const analyzing = await workerCall({
      message: {
        kind: "utrace-progress-analyzing",
        session_id: sessionId,
      },
      parentSpan: input.parentSpan,
    });
    input.signal?.throwIfAborted();
    dispatch(analyzing.json);
    const result = await workerCall({
      message: { kind: "utrace-progress-finish", session_id: sessionId },
      parentSpan: input.parentSpan,
    });
    input.signal?.throwIfAborted();
    parseMs += result.timing.parse_ms;
    dispatch(result.json);
    if (!finalDashboard) throw new ParseRequestError(422, { error: "WASM progressive session ended without completion" });
  } catch (error) {
    endFileSpan({ error });
    await abort();
    throw error;
  } finally {
    input.signal?.removeEventListener("abort", abortListener);
  }
  return {
    data: finalDashboard,
    sessionId: String(sessionId) as UtraceSessionId,
    timing: {
      backend: "wasm",
      client_ms: performance.now() - started,
      json_parse_ms: jsonParseMs,
      parse_ms: parseMs,
      worker_startup_ms: startupTiming.worker_startup_ms,
      wasm_threads: startupTiming.wasm_threads,
    },
  };
}

function numericSessionId(sessionId: string): number {
  const parsedSessionId = Number(sessionId);
  if (!Number.isSafeInteger(parsedSessionId) || parsedSessionId < 0) {
    throw new ParseRequestError(422, { error: "invalid browser timeline session" });
  }
  return parsedSessionId;
}

/** Release one retained session without disturbing other captures in the Worker. */
export async function releaseUtraceSessionWithWasm(
  sessionId: UtraceSessionId | string,
): Promise<void> {
  await workerCall({
    message: {
      kind: "utrace-progress-release",
      session_id: numericSessionId(sessionId),
    },
  });
}

export async function queryUtraceTimelineWithWasm(
  input: {
    sessionId: string;
    options: {
      start_cycle?: number;
      end_cycle?: number;
      thread?: number;
      search?: string;
      limit?: number;
    };
    parentSpan?: UtraceSpanHandle;
  },
): Promise<TimedResult<UtraceTimelineQuery>> {
  const parsedSessionId = Number(input.sessionId);
  if (!Number.isSafeInteger(parsedSessionId) || parsedSessionId < 0) {
    throw new ParseRequestError(422, { error: "invalid browser timeline session" });
  }
  const started = performance.now();
  const result = await workerCall({
    message: {
      kind: "utrace-progress-query",
      session_id: parsedSessionId,
      options: input.options,
    },
    parentSpan: input.parentSpan,
  });
  const jsonSpan = beginUtraceSpan({
    name: UTRACE_SPAN.jsonDecode,
    domain: "browser",
    parent: input.parentSpan,
    attributes: { "json.bytes": result.json.length, "utrace.operation": "timeline" },
  });
  const jsonStarted = performance.now();
  try {
    const data = JSON.parse(result.json) as UtraceTimelineQuery;
    const jsonParseMs = performance.now() - jsonStarted;
    endUtraceSpan(jsonSpan);
    return {
      data,
      timing: {
        backend: "wasm",
        client_ms: performance.now() - started,
        json_parse_ms: jsonParseMs,
        ...result.timing,
      },
      sessionId: input.sessionId,
    };
  } catch (error) {
    endUtraceSpan(jsonSpan, { error });
    throw new ParseRequestError(422, { error: "WASM timeline query returned non-JSON output" });
  }
}

export async function queryUtraceTimerStatsWithWasm(
  input: {
    sessionId: string;
    options: {
      start_cycle?: number;
      end_cycle?: number;
      thread?: number;
      search?: string;
      limit?: number;
      group_by?: "identity" | "timer";
    };
    parentSpan?: UtraceSpanHandle;
  },
): Promise<TimedResult<UtraceTimerStatsQuery>> {
  const parsedSessionId = numericSessionId(input.sessionId);
  const started = performance.now();
  const result = await workerCall({
    message: {
      kind: "utrace-progress-timer-stats",
      session_id: parsedSessionId,
      options: input.options,
    },
    parentSpan: input.parentSpan,
  });
  const jsonStarted = performance.now();
  try {
    return {
      data: JSON.parse(result.json) as UtraceTimerStatsQuery,
      timing: {
        backend: "wasm",
        client_ms: performance.now() - started,
        json_parse_ms: performance.now() - jsonStarted,
        ...result.timing,
      },
      sessionId: input.sessionId,
    };
  } catch {
    throw new ParseRequestError(422, { error: "WASM timer stats query returned non-JSON output" });
  }
}

export async function queryUtraceGpuTimelineWithWasm(
  input: {
    sessionId: string;
    options: { frame_number: number; limit?: number };
    parentSpan?: UtraceSpanHandle;
  },
): Promise<TimedResult<UtraceGpuTimelineQuery>> {
  const parsedSessionId = Number(input.sessionId);
  if (!Number.isSafeInteger(parsedSessionId) || parsedSessionId < 0) {
    throw new ParseRequestError(422, { error: "invalid browser timeline session" });
  }
  const started = performance.now();
  const result = await workerCall({
    message: {
      kind: "utrace-progress-gpu-query",
      session_id: parsedSessionId,
      options: input.options,
    },
    parentSpan: input.parentSpan,
  });
  const jsonSpan = beginUtraceSpan({
    name: UTRACE_SPAN.jsonDecode,
    domain: "browser",
    parent: input.parentSpan,
    attributes: { "json.bytes": result.json.length, "utrace.operation": "gpu_timeline" },
  });
  const jsonStarted = performance.now();
  try {
    const data = JSON.parse(result.json) as UtraceGpuTimelineQuery;
    const jsonParseMs = performance.now() - jsonStarted;
    endUtraceSpan(jsonSpan);
    return {
      data,
      timing: {
        backend: "wasm",
        client_ms: performance.now() - started,
        json_parse_ms: jsonParseMs,
        ...result.timing,
      },
      sessionId: input.sessionId,
    };
  } catch (error) {
    endUtraceSpan(jsonSpan, { error });
    throw new ParseRequestError(422, { error: "WASM GPU timeline query returned non-JSON output" });
  }
}
