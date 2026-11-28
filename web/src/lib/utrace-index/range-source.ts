/**
 * Byte ranges of a `.utidx` index from a local `File` or an HTTP URL.
 *
 * The index session names the ranges each round needs; this source coalesces
 * near-adjacent ones into one read, issues a round's reads in parallel,
 * keeps a bounded cache of what it fetched, and counts requests, bytes and
 * time. A URL backend insists on `206 Partial Content`: a server that ignores
 * `Range` and starts sending the whole file is stopped at the headers.
 */

export type ByteRange = { offset: number; len: number };

/** I/O counters, cumulative per source or per request. */
export type RangeIo = {
  /** Reads issued: HTTP requests or `File.slice` reads. */
  requests: number;
  /** Rounds that issued at least one read. */
  rounds: number;
  /** Bytes read from the backend (including coalescing gaps). */
  bytes: number;
  /** Bytes of requested ranges served from the cache. */
  cachedBytes: number;
  /** Wall time spent waiting for reads. */
  ms: number;
};

export const EMPTY_IO: RangeIo = Object.freeze({ requests: 0, rounds: 0, bytes: 0, cachedBytes: 0, ms: 0 });

export function ioSince(now: RangeIo, before: RangeIo): RangeIo {
  return {
    requests: now.requests - before.requests,
    rounds: now.rounds - before.rounds,
    bytes: now.bytes - before.bytes,
    cachedBytes: now.cachedBytes - before.cachedBytes,
    ms: now.ms - before.ms,
  };
}

export type RangeErrorKind =
  | "range-ignored"
  | "network"
  | "http"
  | "short-read"
  | "changed"
  | "budget"
  | "headers";

export class RangeSourceError extends Error {
  readonly kind: RangeErrorKind;
  /** For `budget`: bytes the refused round would have read. */
  readonly neededBytes?: number;

  constructor(kind: RangeErrorKind, message: string, neededBytes?: number) {
    super(message);
    this.name = "RangeSourceError";
    this.kind = kind;
    this.neededBytes = neededBytes;
  }
}

/** Where the bytes live. */
export interface RangeBackend {
  readonly label: string;
  /** Gap (bytes) worth reading through to save a separate read. */
  readonly coalesceGap: number;
  /**
   * Learn the size. May return bytes it already has (a URL backend reads the
   * index tail in the same request), which the source caches.
   */
  open(signal?: AbortSignal): Promise<{ size: number; tail?: Uint8Array }>;
  read(offset: number, len: number, signal?: AbortSignal): Promise<Uint8Array>;
}

const MiB = 1024 * 1024;

export function formatMiB(bytes: number): string {
  return bytes >= 10 * MiB ? `${Math.round(bytes / MiB)} MB` : `${(bytes / MiB).toFixed(1)} MB`;
}

// ---- Local file -------------------------------------------------------------

export function fileBackend(file: File | Blob, label = (file as File).name ?? "index"): RangeBackend {
  return {
    label,
    // Local reads are cheap; only merge ranges that touch or nearly do.
    coalesceGap: 4096,
    async open() {
      return { size: file.size };
    },
    async read(offset, len, signal) {
      signal?.throwIfAborted();
      const bytes = new Uint8Array(await file.slice(offset, offset + len).arrayBuffer());
      signal?.throwIfAborted();
      if (bytes.length !== len) {
        throw new RangeSourceError(
          "short-read",
          `${label} ended early: wanted ${len} bytes at ${offset}, got ${bytes.length}. The file may be truncated.`,
        );
      }
      return bytes;
    },
  };
}

// ---- HTTP -------------------------------------------------------------------

/** Bytes of the index tail read when opening a URL (trailer plus manifest). */
export const URL_TAIL_BYTES = 16 * 1024;

type ContentRange = { start: number; end: number; total?: number };

export function parseContentRange(value: string | null): ContentRange | undefined {
  const match = value?.match(/^\s*bytes\s+(\d+)-(\d+)\/(\d+|\*)\s*$/i);
  if (!match) return undefined;
  const start = Number(match[1]);
  const end = Number(match[2]);
  const total = match[3] === "*" ? undefined : Number(match[3]);
  if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || end < start) return undefined;
  if (total != null && (!Number.isSafeInteger(total) || total <= end)) return undefined;
  return { start, end, total };
}

async function readExactly(response: Response, len: number, what: string): Promise<Uint8Array> {
  const bytes = new Uint8Array(await response.arrayBuffer());
  if (bytes.length !== len) {
    throw new RangeSourceError(
      "short-read",
      `${what}: expected ${len} bytes, received ${bytes.length}. The connection may have been cut, or the file changed.`,
    );
  }
  return bytes;
}

function rangeIgnored(url: string, response: Response): RangeSourceError {
  const length = Number(response.headers.get("content-length"));
  const size = Number.isFinite(length) && length > 0 ? ` (${formatMiB(length)})` : "";
  return new RangeSourceError(
    "range-ignored",
    `The server at ${url} ignored the HTTP Range header and started sending the whole index${size}. The download was stopped. Serve the index from a host that answers range requests with 206 Partial Content (most static file servers and object stores do).`,
  );
}

export function urlBackend(
  url: string,
  fetchImpl: typeof fetch = (input, init) => fetch(input, init),
): RangeBackend {
  let size = 0;
  let validator: string | undefined;
  const request = async (range: string, signal?: AbortSignal) => {
    const controller = new AbortController();
    const forward = () => controller.abort(signal?.reason);
    signal?.addEventListener("abort", forward, { once: true });
    try {
      const response = await fetchImpl(url, {
        headers: { Range: range },
        credentials: "omit",
        signal: controller.signal,
      });
      return { response, stop: () => controller.abort() };
    } catch (error) {
      if (signal?.aborted) throw signal.reason ?? error;
      throw new RangeSourceError(
        "network",
        `Could not fetch ${url}. The server is unreachable, or it does not allow cross-origin requests from this page (CORS: it needs Access-Control-Allow-Origin, and Access-Control-Expose-Headers: Content-Range).`,
      );
    } finally {
      signal?.removeEventListener("abort", forward);
    }
  };
  const checkValidator = (response: Response) => {
    const next = response.headers.get("etag") ?? response.headers.get("last-modified") ?? undefined;
    if (validator && next && next !== validator) {
      throw new RangeSourceError(
        "changed",
        `${url} changed on the server while it was open (its ETag or Last-Modified moved). Reload the page to open the new index.`,
      );
    }
    validator ??= next;
  };
  const httpError = (response: Response) =>
    new RangeSourceError(
      "http",
      response.status === 404 || response.status === 410
        ? `No index at ${url} (HTTP ${response.status}). Check the URL.`
        : `Fetching ${url} failed with HTTP ${response.status}${response.statusText ? ` ${response.statusText}` : ""}.`,
    );
  const encoded = (response: Response) => {
    const encoding = response.headers.get("content-encoding");
    return encoding != null && encoding !== "" && encoding.toLowerCase() !== "identity";
  };
  return {
    label: url,
    // About two real pages: worth reading through to save a request.
    coalesceGap: 16 * 1024,
    async open(signal) {
      const { response, stop } = await request(`bytes=-${URL_TAIL_BYTES}`, signal);
      if (response.status === 200) {
        // A server may answer a suffix longer than the file with the whole
        // body; accept that only when the body is small.
        const length = Number(response.headers.get("content-length"));
        if (Number.isFinite(length) && length > 0 && length <= URL_TAIL_BYTES && !encoded(response)) {
          checkValidator(response);
          const tail = await readExactly(response, length, url);
          size = tail.length;
          return { size, tail };
        }
        stop();
        throw rangeIgnored(url, response);
      }
      if (response.status !== 206) {
        stop();
        throw httpError(response);
      }
      if (encoded(response)) {
        stop();
        throw new RangeSourceError(
          "headers",
          `${url} was served with Content-Encoding ${response.headers.get("content-encoding")}; byte ranges of a compressed response do not address the index. Serve .utidx files without HTTP compression.`,
        );
      }
      const range = parseContentRange(response.headers.get("content-range"));
      if (!range || range.total == null) {
        stop();
        throw new RangeSourceError(
          "headers",
          `${url} answered the range request without a readable Content-Range header, so the index size is unknown. A cross-origin server must send Access-Control-Expose-Headers: Content-Range.`,
        );
      }
      checkValidator(response);
      const tail = await readExactly(response, range.end - range.start + 1, url);
      size = range.total;
      if (range.end !== size - 1) {
        throw new RangeSourceError("headers", `${url} returned bytes ${range.start}-${range.end} for a suffix request of a ${size}-byte file.`);
      }
      return { size, tail };
    },
    async read(offset, len, signal) {
      const { response, stop } = await request(`bytes=${offset}-${offset + len - 1}`, signal);
      if (response.status === 200) {
        if (offset === 0 && len === size) {
          checkValidator(response);
          return readExactly(response, len, url);
        }
        stop();
        throw rangeIgnored(url, response);
      }
      if (response.status !== 206) {
        stop();
        throw httpError(response);
      }
      const range = parseContentRange(response.headers.get("content-range"));
      // Without an exposed Content-Range, trust the status and check the length.
      if (range && (range.start !== offset || range.end !== offset + len - 1)) {
        stop();
        throw new RangeSourceError(
          "headers",
          `${url} returned bytes ${range.start}-${range.end} when ${offset}-${offset + len - 1} were requested.`,
        );
      }
      checkValidator(response);
      return readExactly(response, len, `${url} bytes ${offset}-${offset + len - 1}`);
    },
  };
}

// ---- Coalescing, cache, accounting -------------------------------------------

type Block = { offset: number; bytes: Uint8Array; used: number };

export type RangeSourceOptions = {
  /** Most bytes the cache keeps; least recently used blocks go first. */
  cacheBytes?: number;
  /** Largest single coalesced read. */
  maxReadBytes?: number;
};

export type ReadGroup = { offset: number; len: number; members: ByteRange[] };

/**
 * Group ranges into reads: sorted by offset, a range joins the current read
 * when the gap before it is at most `gap`, the read stays within `maxLen`,
 * and `bridgeable` allows reading through the gap (a source refuses gaps it
 * already holds, so no byte is downloaded twice). Overlapping and duplicate
 * ranges share a read.
 */
export function coalesce(
  ranges: readonly ByteRange[],
  gap: number,
  maxLen: number,
  bridgeable: (from: number, to: number) => boolean = () => true,
): ReadGroup[] {
  const sorted = [...ranges].filter((range) => range.len > 0).sort((a, b) => a.offset - b.offset || b.len - a.len);
  const groups: ReadGroup[] = [];
  for (const range of sorted) {
    const last = groups[groups.length - 1];
    const end = range.offset + range.len;
    const lastEnd = last ? last.offset + last.len : 0;
    if (
      last &&
      range.offset <= lastEnd + gap &&
      Math.max(end, lastEnd) - last.offset <= maxLen &&
      (range.offset <= lastEnd || bridgeable(lastEnd, range.offset))
    ) {
      last.len = Math.max(end, last.offset + last.len) - last.offset;
      last.members.push(range);
    } else {
      groups.push({ offset: range.offset, len: range.len, members: [range] });
    }
  }
  return groups;
}

export class ByteRangeSource {
  readonly label: string;
  #size = -1;
  #blocks: Block[] = [];
  #cached = 0;
  #clock = 0;
  #io: RangeIo = { ...EMPTY_IO };
  readonly #cacheBytes: number;
  readonly #maxReadBytes: number;
  private readonly backend: RangeBackend;

  constructor(backend: RangeBackend, options: RangeSourceOptions = {}) {
    this.backend = backend;
    this.label = backend.label;
    this.#cacheBytes = options.cacheBytes ?? 96 * MiB;
    this.#maxReadBytes = options.maxReadBytes ?? 16 * MiB;
  }

  get size(): number {
    if (this.#size < 0) throw new Error("range source is not open");
    return this.#size;
  }

  get io(): RangeIo {
    return { ...this.#io };
  }

  get cachedBytes(): number {
    return this.#cached;
  }

  async open(signal?: AbortSignal): Promise<number> {
    if (this.#size >= 0) return this.#size;
    const started = performance.now();
    const opened = await this.backend.open(signal);
    this.#io.ms += performance.now() - started;
    this.#io.requests += opened.tail ? 1 : 0;
    this.#io.rounds += opened.tail ? 1 : 0;
    this.#io.bytes += opened.tail?.length ?? 0;
    this.#size = opened.size;
    if (opened.tail?.length) this.#remember(opened.size - opened.tail.length, opened.tail);
    return opened.size;
  }

  /** The cached bytes of `range`, if one block holds all of it. */
  #lookup(range: ByteRange): Uint8Array | undefined {
    for (const block of this.#blocks) {
      if (block.offset <= range.offset && range.offset + range.len <= block.offset + block.bytes.length) {
        block.used = ++this.#clock;
        const from = range.offset - block.offset;
        return block.bytes.subarray(from, from + range.len);
      }
    }
    return undefined;
  }

  #remember(offset: number, bytes: Uint8Array) {
    if (bytes.length > this.#cacheBytes) return;
    // A new block replaces any block it contains.
    this.#blocks = this.#blocks.filter((block) => {
      const inside = block.offset >= offset && block.offset + block.bytes.length <= offset + bytes.length;
      if (inside) this.#cached -= block.bytes.length;
      return !inside;
    });
    this.#blocks.push({ offset, bytes, used: ++this.#clock });
    this.#cached += bytes.length;
    if (this.#cached > this.#cacheBytes) {
      this.#blocks.sort((a, b) => b.used - a.used);
      while (this.#cached > this.#cacheBytes && this.#blocks.length > 1) {
        this.#cached -= this.#blocks.pop()!.bytes.length;
      }
    }
  }

  /** Bytes a round would read: what is not cached, after coalescing. */
  plan(ranges: readonly ByteRange[]): ReadGroup[] {
    const missing = ranges.filter((range) => !this.#lookup(range));
    const uncached = (from: number, to: number) =>
      !this.#blocks.some((block) => block.offset < to && block.offset + block.bytes.length > from);
    return coalesce(missing, this.backend.coalesceGap, this.#maxReadBytes, uncached);
  }

  /**
   * Bytes of every range, reading what is not cached in parallel.
   * `budget.remaining` is checked before any read and reduced by what is read.
   */
  async read(
    ranges: readonly ByteRange[],
    options: { signal?: AbortSignal; budget?: { remaining: number; limit: number } } = {},
  ): Promise<Uint8Array[]> {
    const { signal, budget } = options;
    signal?.throwIfAborted();
    const size = this.size;
    for (const range of ranges) {
      if (!Number.isSafeInteger(range.offset) || !Number.isSafeInteger(range.len) || range.offset < 0 || range.len < 0 || range.offset + range.len > size) {
        throw new RangeSourceError("short-read", `the index asked for bytes ${range.offset}+${range.len} outside its ${size} bytes`);
      }
    }
    const groups = this.plan(ranges);
    const wanted = groups.reduce((sum, group) => sum + group.len, 0);
    if (budget && wanted > budget.remaining) {
      throw new RangeSourceError(
        "budget",
        `This query would read ${formatMiB(budget.limit - budget.remaining + wanted)} of the index, over its ${formatMiB(budget.limit)} budget. Narrow the range or thread, or load it anyway.`,
        budget.limit - budget.remaining + wanted,
      );
    }
    if (groups.length) {
      const started = performance.now();
      const fetched = await Promise.all(groups.map((group) => this.backend.read(group.offset, group.len, signal)));
      signal?.throwIfAborted();
      this.#io.ms += performance.now() - started;
      this.#io.requests += groups.length;
      this.#io.rounds += 1;
      this.#io.bytes += wanted;
      if (budget) budget.remaining -= wanted;
      groups.forEach((group, index) => this.#remember(group.offset, fetched[index]));
    }
    const missingSet = new Set(groups.flatMap((group) => group.members));
    return ranges.map((range) => {
      const bytes = this.#lookup(range);
      if (bytes) {
        if (!missingSet.has(range)) this.#io.cachedBytes += range.len;
        return bytes;
      }
      // A block too large for the cache: read it from the fetched group.
      throw new RangeSourceError("short-read", `bytes ${range.offset}+${range.len} were read but are not cached; raise the cache size`);
    });
  }
}
