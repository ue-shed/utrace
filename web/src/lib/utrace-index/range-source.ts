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
  /** For `budget`: minimum cumulative bytes needed through the refused round. */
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
  open(signal?: AbortSignal, maxTailBytes?: number): Promise<{ size: number; tail?: Uint8Array }>;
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

/** The caller keeps the input unchanged while the index is open. */
export function bufferBackend(bytes: Uint8Array, label = "index.utidx"): RangeBackend {
  return {
    label,
    coalesceGap: 4096,
    async open() {
      return { size: bytes.byteLength };
    },
    async read(offset, len, signal) {
      signal?.throwIfAborted();
      // Uint8Array.from also copies when the caller passed a Node Buffer.
      return Uint8Array.from(bytes.subarray(offset, offset + len));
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
  const short = (received: number) =>
    new RangeSourceError(
      "short-read",
      `${what}: expected ${len} bytes, received ${received}. The connection may have been cut, or the file changed.`,
    );
  const reader = response.body?.getReader();
  if (!reader) throw short(0);
  try {
    const bytes = new Uint8Array(len);
    let offset = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      if (value.length > len - offset) throw short(offset + value.length);
      bytes.set(value, offset);
      offset += value.length;
    }
    if (offset !== len) throw short(offset);
    return bytes;
  } finally {
    reader.releaseLock();
  }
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
  const request = async <T>(range: string, signal: AbortSignal | undefined, consume: (response: Response) => Promise<T>) => {
    signal?.throwIfAborted();
    const controller = new AbortController();
    const forward = () => controller.abort(signal?.reason);
    signal?.addEventListener("abort", forward, { once: true });
    try {
      const response = await fetchImpl(url, {
        headers: { Range: range },
        credentials: "omit",
        signal: controller.signal,
      });
      const result = await consume(response);
      signal?.throwIfAborted();
      return result;
    } catch (error) {
      controller.abort();
      if (signal?.aborted) throw signal.reason ?? error;
      if (error instanceof RangeSourceError) throw error;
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
    async open(signal, maxTailBytes = URL_TAIL_BYTES) {
      const suffix = Math.min(URL_TAIL_BYTES, maxTailBytes);
      if (suffix < 1) throw budgetError({ limit: maxTailBytes, remaining: maxTailBytes }, 1);
      return request(`bytes=-${suffix}`, signal, async (response) => {
        if (response.status === 200) {
          // A server may answer a suffix longer than the file with the whole
          // body; accept that only when the body fits the requested suffix.
          const length = Number(response.headers.get("content-length"));
          if (Number.isSafeInteger(length) && length > 0 && length <= suffix && !encoded(response)) {
            const tail = await readExactly(response, length, url);
            checkValidator(response);
            size = tail.length;
            return { size, tail };
          }
          throw rangeIgnored(url, response);
        }
        if (response.status !== 206) throw httpError(response);
        if (encoded(response)) {
          throw new RangeSourceError(
            "headers",
            `${url} was served with Content-Encoding ${response.headers.get("content-encoding")}; byte ranges of a compressed response do not address the index. Serve .utidx files without HTTP compression.`,
          );
        }
        const range = parseContentRange(response.headers.get("content-range"));
        if (!range || range.total == null) {
          throw new RangeSourceError(
            "headers",
            `${url} answered the range request without a readable Content-Range header, so the index size is unknown. A cross-origin server must send Access-Control-Expose-Headers: Content-Range.`,
          );
        }
        const total = range.total;
        if (range.end !== total - 1 || range.start !== Math.max(0, total - suffix)) {
          throw new RangeSourceError("headers", `${url} returned bytes ${range.start}-${range.end} for a ${suffix}-byte suffix request of a ${total}-byte file.`);
        }
        const tail = await readExactly(response, range.end - range.start + 1, url);
        checkValidator(response);
        size = total;
        return { size, tail };
      });
    },
    async read(offset, len, signal) {
      const end = offset + len - 1;
      return request(`bytes=${offset}-${end}`, signal, async (response) => {
        if (response.status === 200 && (offset !== 0 || len !== size)) throw rangeIgnored(url, response);
        if (response.status !== 200 && response.status !== 206) throw httpError(response);
        if (encoded(response)) throw new RangeSourceError("headers", `${url} returned a compressed byte range.`);
        const header = response.headers.get("content-range");
        const range = parseContentRange(header);
        if (header !== null && (!range || range.start !== offset || range.end !== end)) {
          throw new RangeSourceError("headers", `${url} returned an invalid Content-Range for bytes ${offset}-${end}.`);
        }
        if (range?.total != null && range.total !== size) {
          throw new RangeSourceError("changed", `${url} changed size on the server while it was open.`);
        }
        checkValidator(response);
        return readExactly(response, len, `${url} bytes ${offset}-${end}`);
      });
    },
  };
}

// ---- Coalescing, cache, accounting -------------------------------------------

type Block = { offset: number; bytes: Uint8Array };
type Part = { range: ByteRange; block?: Block };
const MAX_ADJACENT_MERGE_BYTES = 256 * 1024;

export type ReadBudget = { remaining: number; limit: number };

function budgetError(budget: ReadBudget, wanted: number): RangeSourceError {
  const needed = budget.limit - budget.remaining + wanted;
  return new RangeSourceError(
    "budget",
    `This query needs at least ${formatMiB(needed)} of the index, over its ${formatMiB(budget.limit)} budget. Narrow the range or thread, or load it anyway.`,
    needed,
  );
}

/** Index of the first item whose offset is greater than or equal to offset. */
function lowerBound(items: readonly { offset: number }[], offset: number): number {
  let lo = 0;
  let hi = items.length;
  while (lo < hi) {
    const mid = lo + Math.floor((hi - lo) / 2);
    if (items[mid].offset < offset) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

function blockEnd(block: Block): number {
  return block.offset + block.bytes.length;
}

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
  #lru = new Set<Block>();
  #cached = 0;
  #io: RangeIo = { ...EMPTY_IO };
  readonly #cacheBytes: number;
  readonly #maxReadBytes: number;
  private readonly backend: RangeBackend;

  constructor(backend: RangeBackend, options: RangeSourceOptions = {}) {
    this.backend = backend;
    this.label = backend.label;
    this.#cacheBytes = options.cacheBytes ?? 96 * MiB;
    this.#maxReadBytes = options.maxReadBytes ?? 16 * MiB;
    if (!Number.isSafeInteger(this.#cacheBytes) || this.#cacheBytes < 0) throw new RangeError("invalid cacheBytes");
    if (!Number.isSafeInteger(this.#maxReadBytes) || this.#maxReadBytes < 1) throw new RangeError("invalid maxReadBytes");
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

  async open(signal?: AbortSignal, budget?: ReadBudget): Promise<number> {
    signal?.throwIfAborted();
    if (this.#size >= 0) return this.#size;
    const started = performance.now();
    const opened = await this.backend.open(signal, budget?.remaining);
    signal?.throwIfAborted();
    const tailBytes = opened.tail?.length ?? 0;
    if (!Number.isSafeInteger(opened.size) || opened.size < tailBytes) {
      throw new RangeSourceError("headers", "invalid index size");
    }
    if (budget && tailBytes > budget.remaining) throw budgetError(budget, tailBytes);
    if (budget) budget.remaining -= tailBytes;
    this.#io.ms += performance.now() - started;
    this.#io.requests += opened.tail ? 1 : 0;
    this.#io.rounds += opened.tail ? 1 : 0;
    this.#io.bytes += tailBytes;
    this.#size = opened.size;
    if (opened.tail?.length) this.#remember(opened.size - opened.tail.length, opened.tail);
    return opened.size;
  }

  /** First block overlapping or starting after the offset. */
  #lookup(offset: number): number {
    const index = lowerBound(this.#blocks, offset);
    return index > 0 && blockEnd(this.#blocks[index - 1]) > offset ? index - 1 : index;
  }

  #touch(block: Block) {
    if (this.#lru.delete(block)) this.#lru.add(block);
  }

  #remember(offset: number, bytes: Uint8Array) {
    if (bytes.length > this.#cacheBytes) return;
    let start = this.#lookup(offset);
    let end = lowerBound(this.#blocks, offset + bytes.length);
    const first = this.#blocks[start];
    if (first && first.offset <= offset && blockEnd(first) >= offset + bytes.length) {
      this.#touch(first);
      return;
    }
    let from = Math.min(offset, first?.offset ?? offset);
    let to = start < end ? Math.max(offset + bytes.length, blockEnd(this.#blocks[end - 1])) : offset + bytes.length;
    // Limit copies when sequential reads keep extending a run. Larger
    // adjacent blocks can stay separate and still serve one cached range.
    const mergeLimit = Math.min(this.#cacheBytes, this.#maxReadBytes, MAX_ADJACENT_MERGE_BYTES);
    const before = this.#blocks[start - 1];
    if (before && blockEnd(before) === from && to - before.offset <= mergeLimit) {
      start -= 1;
      from = before.offset;
    }
    const after = this.#blocks[end];
    if (after?.offset === to && blockEnd(after) - from <= mergeLimit) {
      end += 1;
      to = blockEnd(after);
    }
    // Replace overlapping blocks if their union cannot fit in the cache.
    let block = { offset, bytes };
    if (to - from <= this.#cacheBytes && to - from !== bytes.length) {
      block = { offset: from, bytes: new Uint8Array(to - from) };
      for (let index = start; index < end; index += 1) {
        const old = this.#blocks[index];
        block.bytes.set(old.bytes, old.offset - from);
      }
      block.bytes.set(bytes, offset - from);
    }
    for (const old of this.#blocks.splice(start, end - start, block)) {
      this.#lru.delete(old);
      this.#cached -= old.bytes.length;
    }
    this.#lru.add(block);
    this.#cached += block.bytes.length;
    while (this.#cached > this.#cacheBytes) {
      const oldest = this.#lru.values().next().value!;
      this.#lru.delete(oldest);
      this.#blocks.splice(lowerBound(this.#blocks, oldest.offset), 1);
      this.#cached -= oldest.bytes.length;
    }
  }

  /** Bytes a round would read: what is not cached, after coalescing. */
  plan(ranges: readonly ByteRange[]): ReadGroup[] {
    this.#validateRanges(ranges);
    return this.#plan(ranges).groups;
  }

  #validateRanges(ranges: readonly ByteRange[]) {
    const size = this.#size < 0 ? Number.MAX_SAFE_INTEGER : this.#size;
    for (const { offset, len } of ranges) {
      if (!Number.isSafeInteger(offset) || !Number.isSafeInteger(len) || offset < 0 || len < 0 || len > size - offset) {
        throw new RangeSourceError("short-read", `the index asked for bytes ${offset}+${len} outside its ${size} bytes`);
      }
    }
  }

  #plan(ranges: readonly ByteRange[], budget?: ReadBudget) {
    const missing: ByteRange[] = [];
    const parts = ranges.map((range) => {
      const parts: Part[] = [];
      const end = range.offset + range.len;
      let offset = range.offset;
      let index = this.#lookup(offset);
      while (offset < end) {
        const block = this.#blocks[index];
        if (block && block.offset <= offset) {
          const len = Math.min(end, blockEnd(block)) - offset;
          parts.push({ range: { offset, len }, block });
          offset += len;
          index += 1;
        } else {
          const len = Math.min(end, block?.offset ?? end) - offset;
          const part = { offset, len };
          parts.push({ range: part });
          missing.push(part);
          offset += len;
        }
      }
      return parts;
    });
    // Deduplicate partially overlapping misses before splitting long reads.
    const unique = coalesce(missing, 0, Infinity);
    if (budget) {
      const minimum = unique.reduce((sum, range) => sum + range.len, 0);
      if (minimum > budget.remaining) throw budgetError(budget, minimum);
    }
    const chunks: ByteRange[] = [];
    for (const { offset, len } of unique) {
      const end = offset + len;
      for (let start = offset; start < end;) {
        const length = Math.min(end - start, this.#maxReadBytes);
        chunks.push({ offset: start, len: length });
        start += length;
      }
    }
    const groups = coalesce(chunks, this.backend.coalesceGap, this.#maxReadBytes, (from, to) => {
      const block = this.#blocks[this.#lookup(from)];
      return !block || block.offset >= to;
    });
    return { groups, parts };
  }

  /**
   * Bytes of every range, reading what is not cached in parallel.
   * `budget.remaining` is checked before any read and reduced by what is read.
   */
  async read(
    ranges: readonly ByteRange[],
    options: { signal?: AbortSignal; budget?: ReadBudget } = {},
  ): Promise<Uint8Array[]> {
    const { signal, budget } = options;
    signal?.throwIfAborted();
    if (this.#size < 0) throw new Error("range source is not open");
    this.#validateRanges(ranges);
    const { groups, parts } = this.#plan(ranges, budget);
    const wanted = groups.reduce((sum, group) => sum + group.len, 0);
    if (budget && wanted > budget.remaining) throw budgetError(budget, wanted);
    let fetched: Uint8Array[] = [];
    if (groups.length) {
      const started = performance.now();
      this.#io.requests += groups.length;
      this.#io.rounds += 1;
      // Reserve the whole round before starting I/O.
      if (budget) budget.remaining -= wanted;
      const roundController = new AbortController();
      const forwardAbort = () => roundController.abort(signal?.reason);
      signal?.addEventListener("abort", forwardAbort, { once: true });
      try {
        fetched = await Promise.all(groups.map(async ({ offset, len }) => {
          const bytes = await this.backend.read(offset, len, roundController.signal);
          this.#io.bytes += bytes.length;
          if (bytes.length !== len) throw new RangeSourceError("short-read", `expected ${len} bytes at ${offset}, got ${bytes.length}`);
          return bytes;
        }));
      } catch (error) {
        roundController.abort(error);
        throw signal?.aborted ? (signal.reason ?? error) : error;
      } finally {
        signal?.removeEventListener("abort", forwardAbort);
        this.#io.ms += performance.now() - started;
      }
      signal?.throwIfAborted();
    }
    const result = parts.map((parts, index) => {
      const range = ranges[index];
      const segments: Uint8Array[] = [];
      for (const { range: part, block } of parts) {
        if (block) {
          this.#touch(block);
          this.#io.cachedBytes += part.len;
          const from = part.offset - block.offset;
          segments.push(block.bytes.subarray(from, from + part.len));
          continue;
        }
        const end = part.offset + part.len;
        let groupIndex = lowerBound(groups, part.offset);
        if (groups[groupIndex]?.offset !== part.offset) groupIndex -= 1;
        for (let offset = part.offset; offset < end; groupIndex += 1) {
          const group = groups[groupIndex];
          const to = Math.min(end, group.offset + group.len);
          segments.push(fetched[groupIndex].subarray(offset - group.offset, to - group.offset));
          offset = to;
        }
      }
      if (segments.length === 1) return segments[0];
      const bytes = new Uint8Array(range.len);
      let offset = 0;
      for (const segment of segments) {
        bytes.set(segment, offset);
        offset += segment.length;
      }
      return bytes;
    });
    groups.forEach((group, index) => this.#remember(group.offset, fetched[index]));
    return result;
  }
}
