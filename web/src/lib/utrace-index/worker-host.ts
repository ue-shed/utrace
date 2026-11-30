/**
 * Index sessions inside the WASM Worker.
 *
 * The Worker owns each `UtraceIndexSession` and its byte source, and drives
 * the plan/supply loop: run the request, fetch the ranges the session names,
 * supply them, run again. Requests on one session run one at a time, so a
 * later request reuses the earlier one's cached ranges instead of racing it.
 */
import {
  ByteRangeSource,
  RangeSourceError,
  fileBackend,
  ioSince,
  urlBackend,
  type ByteRange,
  type RangeIo,
} from "./range-source";

export type IndexSourceInput = { kind: "url"; url: string } | { kind: "file"; file: File };

/** The part of the WASM session the host drives. */
export type WasmIndexSession = {
  run: (request: string) => string;
  supply: (offset: number, bytes: Uint8Array) => void;
  release: () => void;
  stats: () => string;
  free: () => void;
};

export type WasmIndexSessionConstructor = new (filename: string, indexBytes: number) => WasmIndexSession;

/** I/O of one request, reported with its answer. */
export type IndexRequestIo = RangeIo & {
  /** Session rounds, including those served from the cache. */
  sessionRounds: number;
  /** Ranges the session asked for. */
  ranges: number;
};

type HostedSession = {
  session: WasmIndexSession;
  source: ByteRangeSource;
  queue: Promise<unknown>;
  size: number;
};

const MAX_ROUNDS = 256;
const MAX_INDEX_SESSIONS = 4;
const sessions = new Map<number, HostedSession>();

function needPrefix(json: string): boolean {
  return json.startsWith('{"type":"need"');
}

export async function openIndexSession(
  Session: WasmIndexSessionConstructor,
  id: number,
  input: IndexSourceInput,
  signal: AbortSignal,
): Promise<{ size: number; label: string; manifest: string; io: IndexRequestIo }> {
  closeIndexSession(id);
  if (sessions.size >= MAX_INDEX_SESSIONS) {
    throw new Error(`browser index session limit (${MAX_INDEX_SESSIONS}) reached; close an index before opening another`);
  }
  const backend = input.kind === "url" ? urlBackend(input.url) : fileBackend(input.file);
  const source = new ByteRangeSource(backend);
  let size: number;
  try {
    size = await source.open(signal);
  } catch (error) {
    throw tagged(error);
  }
  const name = input.kind === "url" ? decodeURIComponent(new URL(input.url).pathname.split("/").pop() || "index.utidx") : input.file.name;
  const hosted: HostedSession = { session: new Session(name, size), source, queue: Promise.resolve(), size };
  sessions.set(id, hosted);
  try {
    // Opening is the manifest request; the URL tail usually already holds it.
    const opened = await drive(hosted, JSON.stringify({ kind: "manifest" }), signal, undefined);
    // The suffix read counts towards opening.
    opened.io.requests = source.io.requests;
    opened.io.bytes = source.io.bytes;
    opened.io.rounds = source.io.rounds;
    opened.io.ms = source.io.ms;
    return { size, label: backend.label, manifest: opened.json, io: opened.io };
  } catch (error) {
    closeIndexSession(id);
    throw error;
  }
}

export function closeIndexSession(id: number): void {
  const hosted = sessions.get(id);
  if (!hosted) return;
  sessions.delete(id);
  hosted.session.free();
}

/** Run one request to completion, queued behind earlier requests on the session. */
export function runIndexRequest(
  id: number,
  request: string,
  signal: AbortSignal,
  maxBytes: number | undefined,
): Promise<{ json: string; io: IndexRequestIo }> {
  const hosted = sessions.get(id);
  if (!hosted) return Promise.reject(new Error("unknown index session"));
  const run = hosted.queue.then(() => {
    // Drop requests abandoned while they waited.
    signal.throwIfAborted();
    if (sessions.get(id) !== hosted) throw new Error("index session closed");
    return drive(hosted, request, signal, maxBytes);
  });
  hosted.queue = run.catch(() => undefined);
  return run;
}

async function drive(
  hosted: HostedSession,
  request: string,
  signal: AbortSignal,
  maxBytes: number | undefined,
): Promise<{ json: string; io: IndexRequestIo }> {
  const before = hosted.source.io;
  const budget = maxBytes != null ? { remaining: maxBytes, limit: maxBytes } : undefined;
  let sessionRounds = 0;
  let rangeCount = 0;
  let previous = "";
  try {
    for (;;) {
      signal.throwIfAborted();
      const output = hosted.session.run(request);
      if (!needPrefix(output)) {
        return { json: output, io: { ...ioSince(hosted.source.io, before), sessionRounds, ranges: rangeCount } };
      }
      const { ranges } = JSON.parse(output) as { ranges: ByteRange[] };
      // The same ranges after supplying them means the bytes did not help;
      // stop instead of looping.
      if (output === previous) throw new Error("index session made no progress with the supplied bytes");
      previous = output;
      if (++sessionRounds > MAX_ROUNDS) throw new Error(`index request did not finish in ${MAX_ROUNDS} rounds`);
      rangeCount += ranges.length;
      const bytes = await hosted.source.read(ranges, { signal, budget });
      signal.throwIfAborted();
      ranges.forEach((range, index) => hosted.session.supply(range.offset, bytes[index]));
    }
  } catch (error) {
    hosted.session.release();
    throw tagged(error);
  }
}

/** Keep a range error's kind across the Worker boundary, which keeps only messages. */
function tagged(error: unknown): unknown {
  if (!(error instanceof RangeSourceError)) return error;
  return new Error(`[${error.kind}${error.neededBytes != null ? `:${error.neededBytes}` : ""}] ${error.message}`);
}

export function indexSessionIo(id: number): RangeIo | undefined {
  return sessions.get(id)?.source.io;
}
