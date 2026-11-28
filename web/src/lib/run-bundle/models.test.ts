import { describe, expect, it } from "vitest";
import { parseDigest, regimeOfFrame } from "./digest";
import { fnv1a64, Fnv1a64 } from "./fnv";
import { parseBundleManifest } from "./manifest";
import { digestBytes, digestJson, manifestJson, sliceBytes } from "./test-fixtures";
import { FormatError } from "./validate";

function kindOf(action: () => unknown): string | undefined {
  try {
    action();
  } catch (error) {
    return error instanceof FormatError ? error.kind : "other";
  }
  return undefined;
}

describe("fnv1a64", () => {
  it("matches the Rust source fingerprint", () => {
    expect(fnv1a64(new Uint8Array())).toBe("fnv1a64:cbf29ce484222325");
    expect(fnv1a64(new TextEncoder().encode("a"))).toBe("fnv1a64:af63dc4c8601ec8c");
    expect(fnv1a64(new TextEncoder().encode("foobar"))).toBe("fnv1a64:85944171f73967e8");
  });

  it("hashes in chunks the same as in one pass", () => {
    const bytes = new Uint8Array(4096).map((_, index) => (index * 7919) & 0xff);
    const chunked = new Fnv1a64().update(bytes.subarray(0, 1000)).update(bytes.subarray(1000));
    expect(chunked.digest()).toBe(fnv1a64(bytes));
  });

  it("fingerprints the committed slice and digest as the manifest says", () => {
    const manifest = parseBundleManifest(manifestJson());
    expect(fnv1a64(sliceBytes)).toBe(manifest.files.slice.fingerprint);
    expect(fnv1a64(digestBytes)).toBe(manifest.files.digest.fingerprint);
    expect(digestBytes.length).toBe(manifest.files.digest.bytes);
  });
});

describe("bundle manifest", () => {
  it("reads the committed tiny bundle", () => {
    const manifest = parseBundleManifest(manifestJson());
    expect(manifest.schema_version).toBe(1);
    expect(manifest.source.file_name).toBe("comparison-work.utrace");
    expect(manifest.windows).toHaveLength(1);
    expect(manifest.windows[0].reasons.map((reason) => reason.kind)).toEqual([
      "regime_representative",
      "worst_frame",
      "near_p95",
    ]);
    expect(manifest.files.digest.path).toBe("digest.json");
    expect(manifest.files.slice.path).toBe("slice.utrace");
    expect(manifest.slice.not_preserved.length).toBeGreaterThan(0);
  });

  it("rejects other documents, unknown versions and unsafe paths", () => {
    expect(kindOf(() => parseBundleManifest(digestJson()))).toBe("schema");
    expect(kindOf(() => parseBundleManifest({ hello: 1 }))).toBe("schema");
    expect(kindOf(() => parseBundleManifest({ ...manifestJson(), schema_version: 2 }))).toBe(
      "version",
    );
    const absolute = manifestJson();
    absolute.files.slice.path = "https://elsewhere.example/slice.utrace";
    expect(kindOf(() => parseBundleManifest(absolute))).toBe("parse");
    const missing = manifestJson();
    delete missing.files;
    expect(kindOf(() => parseBundleManifest(missing))).toBe("parse");
  });

  it("describes the version problem in words", () => {
    try {
      parseBundleManifest({ ...manifestJson(), schema_version: 9 });
    } catch (error) {
      expect((error as Error).message).toContain("version 9 is not supported");
    }
  });
});

describe("digest model", () => {
  it("reads the committed digest", () => {
    const digest = parseDigest(digestJson());
    expect(digest.capture.cycle_frequency).toBe(1_000_000);
    expect(digest.frames.count).toBe(3);
    expect(digest.threads[0].thread).toBe("GameThread");
    expect(digest.threads[0].regimes).toEqual([]);
    expect(digest.threads[0].range.rows[0]).toMatchObject({ name: "Work", calls: 3, self_ms: 300 });
    expect([...regimeOfFrame(digest)]).toEqual([0, 0, 0]);
  });

  it("rejects wrong schemas, versions and inconsistent frame tables", () => {
    expect(kindOf(() => parseDigest(manifestJson()))).toBe("schema");
    expect(kindOf(() => parseDigest({ ...digestJson(), schema_version: 3 }))).toBe("version");
    const broken = digestJson();
    broken.frames.duration_ms.pop();
    expect(kindOf(() => parseDigest(broken))).toBe("parse");
    expect(kindOf(() => parseDigest("nope"))).toBe("parse");
  });

  it("reads version 2 findings and the all-workers table, and still reads version 1", () => {
    const digest = parseDigest(digestJson());
    expect(digest.schema_version).toBe(2);
    expect(digest.findings.findings.map((finding) => finding.kind)).toEqual(["dominant_scope"]);
    expect(digest.findings.findings[0].look.window).toBe("100:300100");
    expect(digest.workers.all_workers?.thread).toBe("all workers");
    expect(digest.workers.all_workers?.regimes).toEqual([]);
    const v1 = digestJson();
    v1.schema_version = 1;
    delete v1.findings;
    delete v1.workers.all_workers;
    const old = parseDigest(v1);
    expect(old.findings.findings).toEqual([]);
    expect(old.workers.all_workers).toBeUndefined();
  });

  it("assigns frames to regimes", () => {
    const digest = parseDigest(digestJson());
    digest.frames.count = 5;
    digest.regimes.regimes = [
      { ...digest.regimes.regimes[0], index: 0, first_frame: 0, frame_count: 2 },
      { ...digest.regimes.regimes[0], index: 1, first_frame: 2, frame_count: 3 },
    ];
    expect([...regimeOfFrame(digest)]).toEqual([0, 0, 1, 1, 1]);
  });
});
