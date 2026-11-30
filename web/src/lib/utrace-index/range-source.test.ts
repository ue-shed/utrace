import { describe, expect, it } from "vitest";
import {
  ByteRangeSource,
  RangeSourceError,
  URL_TAIL_BYTES,
  bufferBackend,
  coalesce,
  fileBackend,
  parseContentRange,
  urlBackend,
  type RangeBackend,
} from "./range-source";

const bytes = (length: number) => Uint8Array.from({ length }, (_, index) => index % 251);

/** A fetch that honours `Range` over `body`, counting what it serves. */
function rangeServer(
  body: Uint8Array,
  options: { ignoreRange?: boolean; exposeContentRange?: boolean; etag?: () => string } = {},
) {
  const served: { range: string; bytes: number; status: number }[] = [];
  const fetchImpl = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    const range = new Headers(init?.headers).get("range") ?? "";
    const headers = new Headers({ "content-type": "application/octet-stream" });
    const etag = options.etag?.();
    if (etag) headers.set("etag", etag);
    if (options.ignoreRange) {
      headers.set("content-length", String(body.length));
      served.push({ range, bytes: body.length, status: 200 });
      return new Response(body.slice() as BodyInit, { status: 200, headers });
    }
    let start: number;
    let end: number;
    const suffix = range.match(/^bytes=-(\d+)$/);
    const explicit = range.match(/^bytes=(\d+)-(\d+)$/);
    if (suffix) {
      start = Math.max(0, body.length - Number(suffix[1]));
      end = body.length - 1;
    } else if (explicit) {
      start = Number(explicit[1]);
      end = Math.min(body.length - 1, Number(explicit[2]));
    } else {
      throw new Error(`unexpected range ${range}`);
    }
    const slice = body.slice(start, end + 1);
    if (options.exposeContentRange !== false) headers.set("content-range", `bytes ${start}-${end}/${body.length}`);
    headers.set("content-length", String(slice.length));
    served.push({ range, bytes: slice.length, status: 206 });
    return new Response(slice as BodyInit, { status: 206, headers });
  }) as typeof fetch;
  return { fetchImpl, served };
}

describe("coalesce", () => {
  it("merges ranges within the gap and keeps the rest apart", () => {
    const groups = coalesce(
      [
        { offset: 100, len: 10 },
        { offset: 0, len: 10 },
        { offset: 15, len: 5 },
        { offset: 1000, len: 4 },
      ],
      8,
      1 << 20,
    );
    expect(groups.map(({ offset, len }) => [offset, len])).toEqual([
      [0, 20],
      [100, 10],
      [1000, 4],
    ]);
    expect(groups[0].members).toHaveLength(2);
  });

  it("splits a run that would exceed the largest read", () => {
    const groups = coalesce(
      [
        { offset: 0, len: 60 },
        { offset: 60, len: 60 },
      ],
      0,
      100,
    );
    expect(groups).toHaveLength(2);
  });

  it("shares a read between overlapping and duplicate ranges", () => {
    const groups = coalesce(
      [
        { offset: 10, len: 20 },
        { offset: 10, len: 20 },
        { offset: 15, len: 5 },
      ],
      0,
      100,
    );
    expect(groups.map(({ offset, len }) => [offset, len])).toEqual([[10, 20]]);
  });
});

describe("parseContentRange", () => {
  it("reads start, end and total", () => {
    expect(parseContentRange("bytes 5-9/100")).toEqual({ start: 5, end: 9, total: 100 });
    expect(parseContentRange("bytes 5-9/*")).toEqual({ start: 5, end: 9, total: undefined });
  });
  it("rejects malformed and inconsistent values", () => {
    expect(parseContentRange(null)).toBeUndefined();
    expect(parseContentRange("bytes 9-5/100")).toBeUndefined();
    expect(parseContentRange("bytes 0-100/100")).toBeUndefined();
  });
});

describe("ByteRangeSource over HTTP", () => {
  it("learns the size from the tail read and serves later ranges from the cache", async () => {
    const body = bytes(100_000);
    const server = rangeServer(body);
    const source = new ByteRangeSource(urlBackend("https://example.test/a.utidx", server.fetchImpl));
    expect(await source.open()).toBe(100_000);
    expect(server.served).toEqual([{ range: `bytes=-${URL_TAIL_BYTES}`, bytes: URL_TAIL_BYTES, status: 206 }]);
    // Inside the tail: no request.
    const [tail] = await source.read([{ offset: 99_000, len: 100 }]);
    expect(Array.from(tail)).toEqual(Array.from(body.slice(99_000, 99_100)));
    expect(server.served).toHaveLength(1);
    expect(source.io.cachedBytes).toBe(100);
  });

  it("coalesces near-adjacent ranges into one request and reads groups in parallel", async () => {
    const body = bytes(500_000);
    const server = rangeServer(body);
    const source = new ByteRangeSource(urlBackend("https://example.test/a.utidx", server.fetchImpl));
    await source.open();
    const result = await source.read([
      { offset: 0, len: 1000 },
      { offset: 2000, len: 1000 },
      { offset: 300_000, len: 10 },
    ]);
    expect(server.served.slice(1).map((entry) => entry.range)).toEqual(["bytes=0-2999", "bytes=300000-300009"]);
    expect(Array.from(result[1])).toEqual(Array.from(body.slice(2000, 3000)));
    expect(source.io).toMatchObject({ requests: 3, rounds: 2 });
  });

  it("stops at the headers when the server ignores Range", async () => {
    const server = rangeServer(bytes(10 * 1024 * 1024), { ignoreRange: true });
    const source = new ByteRangeSource(urlBackend("https://example.test/big.utidx", server.fetchImpl));
    const error = await source.open().catch((caught: unknown) => caught);
    expect(error).toBeInstanceOf(RangeSourceError);
    expect((error as RangeSourceError).kind).toBe("range-ignored");
    expect((error as Error).message).toMatch(/ignored the HTTP Range header/);
    expect((error as Error).message).toMatch(/\(10 MB\)/);
  });

  it("accepts a whole small file answered with 200", async () => {
    const server = rangeServer(bytes(1000), { ignoreRange: true });
    const source = new ByteRangeSource(urlBackend("https://example.test/tiny.utidx", server.fetchImpl));
    expect(await source.open()).toBe(1000);
    const [all] = await source.read([{ offset: 0, len: 1000 }]);
    expect(all).toHaveLength(1000);
    expect(server.served).toHaveLength(1);
  });

  it("explains a cross-origin server that hides Content-Range", async () => {
    const server = rangeServer(bytes(100_000), { exposeContentRange: false });
    const source = new ByteRangeSource(urlBackend("https://example.test/a.utidx", server.fetchImpl));
    await expect(source.open()).rejects.toThrow(/Access-Control-Expose-Headers: Content-Range/);
  });

  it("notices an index replaced on the server", async () => {
    let etag = "v1";
    const server = rangeServer(bytes(100_000), { etag: () => etag });
    const source = new ByteRangeSource(urlBackend("https://example.test/a.utidx", server.fetchImpl));
    await source.open();
    etag = "v2";
    await expect(source.read([{ offset: 0, len: 10 }])).rejects.toThrow(/changed on the server/);
  });

  it("refuses a round over the byte budget before reading it", async () => {
    const server = rangeServer(bytes(1_000_000));
    const source = new ByteRangeSource(urlBackend("https://example.test/a.utidx", server.fetchImpl));
    await source.open();
    const budget = { remaining: 1000, limit: 1000 };
    const error = await source.read([{ offset: 0, len: 5000 }], { budget }).catch((caught: unknown) => caught);
    expect((error as RangeSourceError).kind).toBe("budget");
    expect((error as RangeSourceError).neededBytes).toBe(5000);
    expect(server.served).toHaveLength(1);
  });

  it("aborts in-flight reads", async () => {
    const server = rangeServer(bytes(100_000));
    const source = new ByteRangeSource(urlBackend("https://example.test/a.utidx", server.fetchImpl));
    await source.open();
    const controller = new AbortController();
    controller.abort();
    await expect(source.read([{ offset: 0, len: 10 }], { signal: controller.signal })).rejects.toThrow();
  });

  it("forwards abort after the response headers arrive", async () => {
    let bodyStarted!: () => void;
    const started = new Promise<void>((resolve) => { bodyStarted = resolve; });
    const backend = urlBackend("https://example.test/a.utidx", async (_url, init) => {
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          init?.signal?.addEventListener("abort", () => controller.error(init.signal?.reason));
        },
        pull() { bodyStarted(); },
      });
      return new Response(stream, { status: 206, headers: { "content-range": "bytes 0-99/100" } });
    });
    const controller = new AbortController();
    const opening = new ByteRangeSource(backend).open(controller.signal);
    await started;
    controller.abort(new Error("stop reading"));
    await expect(opening).rejects.toThrow("stop reading");
  });

  it("refuses an oversized suffix response before reading its body", async () => {
    const backend = urlBackend("https://example.test/a.utidx", async (_url, init) => {
      expect(new Headers(init?.headers).get("range")).toBe("bytes=-64");
      return new Response(null, { status: 206, headers: { "content-range": "bytes 0-999999/1000000" } });
    });
    await expect(new ByteRangeSource(backend).open(undefined, { remaining: 64, limit: 64 }))
      .rejects.toMatchObject({ kind: "headers" });
  });

  it("rejects ranges outside the index", async () => {
    const server = rangeServer(bytes(100_000));
    const source = new ByteRangeSource(urlBackend("https://example.test/a.utidx", server.fetchImpl));
    await source.open();
    await expect(source.read([{ offset: 99_990, len: 20 }])).rejects.toThrow(/outside/);
  });
});

describe("ByteRangeSource over a file", () => {
  it("reads slices and keeps a bounded cache", async () => {
    const body = bytes(64 * 1024);
    const source = new ByteRangeSource(fileBackend(new Blob([body as BlobPart]), "local.utidx"), {
      cacheBytes: 16 * 1024,
    });
    await source.open();
    for (let block = 0; block < 4; block += 1) {
      const [read] = await source.read([{ offset: block * 16 * 1024, len: 8 * 1024 }]);
      expect(read[0]).toBe(body[block * 16 * 1024]);
    }
    expect(source.cachedBytes).toBeLessThanOrEqual(16 * 1024);
    expect(source.io.requests).toBe(4);
  });
});

describe("coalescing around the cache", () => {
  it("never reads cached bytes again to join two missing ranges", async () => {
    const body = bytes(200_000);
    const server = rangeServer(body);
    const source = new ByteRangeSource(urlBackend("https://example.test/a.utidx", server.fetchImpl));
    await source.open();
    await source.read([{ offset: 10_000, len: 1_000 }]);
    await source.read([
      { offset: 5_000, len: 1_000 },
      { offset: 15_000, len: 1_000 },
    ]);
    expect(server.served.slice(2).map((entry) => entry.range)).toEqual(["bytes=5000-5999", "bytes=15000-15999"]);
  });

  it("looks up cached bytes across many blocks inserted out of order", async () => {
    const body = bytes(1600);
    const source = new ByteRangeSource({ ...bufferBackend(body), coalesceGap: 0 });
    await source.open();
    for (let index = 127; index >= 0; index -= 1) {
      await source.read([{ offset: index * 12, len: 4 }]);
    }
    const ranges = [0, 73, 127, 14, 51].map((index) => ({ offset: index * 12 + 1, len: 2 }));
    expect(source.plan(ranges)).toEqual([]);
    expect(await source.read(ranges)).toEqual(ranges.map(({ offset, len }) => body.slice(offset, offset + len)));
    expect(source.io.requests).toBe(128);
    expect(source.cachedBytes).toBe(512);
  });

  it("coalesces partial misses and preserves nested cached bytes", async () => {
    const body = bytes(256);
    const source = new ByteRangeSource(bufferBackend(body));
    await source.open();
    await source.read([{ offset: 40, len: 40 }]);
    const ranges = [{ offset: 20, len: 80 }, { offset: 45, len: 5 }, { offset: 90, len: 30 }];
    expect(source.plan(ranges).map(({ offset, len }) => [offset, len])).toEqual([[20, 20], [80, 40]]);
    expect(await source.read(ranges)).toEqual(ranges.map(({ offset, len }) => body.slice(offset, offset + len)));
    expect(source.cachedBytes).toBe(100);
    expect(source.io).toMatchObject({ bytes: 100, cachedBytes: 45 });
    expect(source.plan([{ offset: 20, len: 100 }])).toEqual([]);
  });

  it("deduplicates overlapping and nested reads that finish together", async () => {
    const body = bytes(256);
    const source = new ByteRangeSource(bufferBackend(body));
    await source.open();
    await Promise.all([
      source.read([{ offset: 20, len: 50 }]),
      source.read([{ offset: 40, len: 50 }]),
      source.read([{ offset: 30, len: 10 }]),
    ]);
    expect(source.cachedBytes).toBe(70);
    expect(await source.read([{ offset: 20, len: 70 }])).toEqual([body.slice(20, 90)]);
    expect(source.io.requests).toBe(3);
  });

  it("evicts by use when the blocks are sorted by offset", async () => {
    const source = new ByteRangeSource(bufferBackend(bytes(128)), { cacheBytes: 20 });
    await source.open();
    const high = { offset: 70, len: 10 };
    const low = { offset: 0, len: 10 };
    const middle = { offset: 40, len: 10 };
    await source.read([high]);
    await source.read([low]);
    await source.read([high]);
    await source.read([middle]);
    expect(source.plan([high, middle])).toEqual([]);
    expect(source.plan([low])).toMatchObject([low]);
    expect(source.cachedBytes).toBe(20);
  });

  it("serves the full round even when reads do not fit in the cache", async () => {
    const body = bytes(100);
    const source = new ByteRangeSource(bufferBackend(body), { cacheBytes: 15, maxReadBytes: 10 });
    await source.open();
    await source.read([{ offset: 0, len: 5 }]);
    expect(await source.read([{ offset: 0, len: 26 }, { offset: 27, len: 0 }]))
      .toEqual([body.slice(0, 26), new Uint8Array()]);
    expect(source.io).toMatchObject({ requests: 4, bytes: 26, cachedBytes: 5 });
    expect(source.cachedBytes).toBeLessThanOrEqual(15);
  });

  it("rejects immediately and aborts sibling reads when one range fails", async () => {
    let siblingAborted = false;
    const backend: RangeBackend = {
      label: "stall-and-fail",
      coalesceGap: 0,
      async open() {
        return { size: 100 };
      },
      read(offset, _len, signal) {
        if (offset === 0) {
          return Promise.reject(new RangeSourceError("http", "boom"));
        }
        return new Promise((_resolve, reject) => {
          signal?.addEventListener("abort", () => {
            siblingAborted = true;
            reject(signal.reason ?? new Error("aborted"));
          }, { once: true });
        });
      },
    };
    const source = new ByteRangeSource(backend);
    await source.open();
    await expect(source.read([{ offset: 0, len: 10 }, { offset: 50, len: 10 }]))
      .rejects.toMatchObject({ kind: "http", message: "boom" });
    expect(siblingAborted).toBe(true);
  });
});
