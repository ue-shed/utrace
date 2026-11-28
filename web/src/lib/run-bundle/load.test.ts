import { describe, expect, it } from "vitest";
import {
  FormatError,
  isGzip,
  loadDigest,
  loadManifest,
  loadSlice,
  localBundleSource,
  problemTitle,
  resolveBundleUrl,
  urlBundleSource,
} from "./load";
import { digestBytes, gzip, manifestBytes, sliceBytes } from "./test-fixtures";

type Routes = Record<string, Uint8Array | number | "network">;

function fakeFetch(routes: Routes): { fetch: typeof fetch; requested: string[] } {
  const requested: string[] = [];
  const fetchImpl = (async (input: RequestInfo | URL) => {
    const url = String(input);
    requested.push(url);
    const route = routes[url];
    if (route === "network") throw new TypeError("Failed to fetch");
    if (route == null) return new Response("not found", { status: 404 });
    if (typeof route === "number") return new Response("nope", { status: route, statusText: "Server Error" });
    return new Response(route as BodyInit, {
      status: 200,
      headers: { "content-length": String(route.length) },
    });
  }) as typeof fetch;
  return { fetch: fetchImpl, requested };
}

const BASE = "https://cdn.example/runs/2026-11-28/bundle.json";

async function problem(promise: Promise<unknown>): Promise<FormatError> {
  try {
    await promise;
  } catch (error) {
    if (error instanceof FormatError) return error;
    throw error;
  }
  throw new Error("expected a FormatError");
}

describe("URL bundles", () => {
  it("resolves files relative to the manifest", () => {
    expect(resolveBundleUrl(BASE, "digest.json")).toBe("https://cdn.example/runs/2026-11-28/digest.json");
    expect(resolveBundleUrl("http://h/a/b/bundle.json?x=1", "slice.utrace")).toBe("http://h/a/b/slice.utrace");
  });

  it("loads plain files and verifies them", async () => {
    const { fetch } = fakeFetch({
      [BASE]: manifestBytes,
      "https://cdn.example/runs/2026-11-28/digest.json": digestBytes,
      "https://cdn.example/runs/2026-11-28/slice.utrace": sliceBytes,
    });
    const source = urlBundleSource(BASE, fetch);
    const manifest = await loadManifest(source);
    const digest = await loadDigest(source, manifest);
    expect(digest.frames.count).toBe(3);
    const progress: number[] = [];
    const slice = await loadSlice(source, manifest, (loaded) => progress.push(loaded));
    expect(slice.compressed).toBe(false);
    expect(slice.file.size).toBe(sliceBytes.length);
    expect(slice.file.name).toBe("comparison-work.slice.utrace");
    expect(progress.at(-1)).toBe(sliceBytes.length);
  });

  it("falls back to .gz names and decompresses gzipped files", async () => {
    const { fetch, requested } = fakeFetch({
      [BASE]: await gzip(manifestBytes),
      "https://cdn.example/runs/2026-11-28/digest.json.gz": await gzip(digestBytes),
      "https://cdn.example/runs/2026-11-28/slice.utrace": await gzip(sliceBytes),
    });
    const source = urlBundleSource(BASE, fetch);
    const manifest = await loadManifest(source);
    await loadDigest(source, manifest);
    const slice = await loadSlice(source, manifest);
    expect(slice.compressed).toBe(true);
    expect(new Uint8Array(await slice.file.arrayBuffer())).toEqual(sliceBytes);
    expect(requested).toContain("https://cdn.example/runs/2026-11-28/digest.json.gz");
  });

  it("names the missing file", async () => {
    const { fetch } = fakeFetch({ [BASE]: manifestBytes });
    const source = urlBundleSource(BASE, fetch);
    const manifest = await loadManifest(source);
    const error = await problem(loadDigest(source, manifest));
    expect(error.kind).toBe("missing");
    expect(error.message).toContain("digest.json");
    expect(error.message).toContain("digest.json.gz");
    expect(problemTitle(error)).toBe("Bundle file missing");
    const noManifest = await problem(loadManifest(urlBundleSource(`${BASE}x`, fetch)));
    expect(noManifest.kind).toBe("missing");
  });

  it("explains network and CORS failures and HTTP errors", async () => {
    const network = await problem(loadManifest(urlBundleSource(BASE, fakeFetch({ [BASE]: "network" }).fetch)));
    expect(network.kind).toBe("network");
    expect(network.message).toContain("CORS");
    const server = await problem(loadManifest(urlBundleSource(BASE, fakeFetch({ [BASE]: 500 }).fetch)));
    expect(server.kind).toBe("fetch");
    expect(server.message).toContain("HTTP 500");
  });

  it("rejects a slice from another run", async () => {
    const tampered = sliceBytes.slice();
    tampered[tampered.length - 1] ^= 0xff;
    const { fetch } = fakeFetch({
      [BASE]: manifestBytes,
      "https://cdn.example/runs/2026-11-28/slice.utrace": tampered,
    });
    const source = urlBundleSource(BASE, fetch);
    const manifest = await loadManifest(source);
    const error = await problem(loadSlice(source, manifest));
    expect(error.kind).toBe("fingerprint");
    expect(error.message).toContain(manifest.files.slice.fingerprint);
    expect(problemTitle(error)).toBe("Bundle files do not match");
  });

  it("rejects a digest of a different capture", async () => {
    const digest = JSON.parse(new TextDecoder().decode(digestBytes));
    digest.capture.source_fingerprint = "fnv1a64:0000000000000000";
    const otherDigest = new TextEncoder().encode(`${JSON.stringify(digest)}\n`);
    const manifest = JSON.parse(new TextDecoder().decode(manifestBytes));
    const { fnv1a64 } = await import("./fnv");
    manifest.files.digest.bytes = otherDigest.length;
    manifest.files.digest.fingerprint = fnv1a64(otherDigest);
    const { fetch } = fakeFetch({
      [BASE]: new TextEncoder().encode(JSON.stringify(manifest)),
      "https://cdn.example/runs/2026-11-28/digest.json": otherDigest,
    });
    const source = urlBundleSource(BASE, fetch);
    const error = await problem(loadDigest(source, await loadManifest(source)));
    expect(error.kind).toBe("mismatch");
  });

  it("reports unknown schema versions and non-JSON manifests", async () => {
    const future = JSON.parse(new TextDecoder().decode(manifestBytes));
    future.schema_version = 2;
    const versioned = await problem(
      loadManifest(urlBundleSource(BASE, fakeFetch({ [BASE]: new TextEncoder().encode(JSON.stringify(future)) }).fetch)),
    );
    expect(versioned.kind).toBe("version");
    const html = await problem(
      loadManifest(urlBundleSource(BASE, fakeFetch({ [BASE]: new TextEncoder().encode("<html>") }).fetch)),
    );
    expect(html.kind).toBe("parse");
  });

  it("reports truncated gzip data", async () => {
    const truncated = (await gzip(manifestBytes)).subarray(0, 20);
    expect(isGzip(truncated)).toBe(true);
    const error = await problem(loadManifest(urlBundleSource(BASE, fakeFetch({ [BASE]: truncated }).fetch)));
    expect(error.kind).toBe("decompress");
  });
});

describe("local bundles", () => {
  const file = (name: string, bytes: Uint8Array) => new File([bytes as BlobPart], name);

  it("matches files by name, including .gz variants and folder paths", async () => {
    const digest = file("digest.json.gz", await gzip(digestBytes));
    Object.defineProperty(digest, "webkitRelativePath", { value: "run-42/digest.json.gz" });
    const source = localBundleSource([
      file("bundle.json", manifestBytes),
      digest,
      file("slice.utrace", sliceBytes),
    ]);
    const manifest = await loadManifest(source);
    expect((await loadDigest(source, manifest)).frames.count).toBe(3);
    expect((await loadSlice(source, manifest)).file.size).toBe(sliceBytes.length);
  });

  it("names what is missing", async () => {
    const onlySlice = localBundleSource([file("slice.utrace", sliceBytes)]);
    const error = await problem(loadManifest(onlySlice));
    expect(error.kind).toBe("missing");
    expect(error.message).toContain("bundle.json");
    expect(error.message).toContain("slice.utrace");
    const noSlice = localBundleSource([file("bundle.json", manifestBytes), file("digest.json", digestBytes)]);
    const manifest = await loadManifest(noSlice);
    const missing = await problem(loadSlice(noSlice, manifest));
    expect(missing.message).toContain("slice.utrace was not among the chosen files");
  });
});
