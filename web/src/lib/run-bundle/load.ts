/**
 * Reading run bundles from a URL or from local files.
 *
 * Every failure becomes a `FormatError` with a kind and a message that names
 * the file and says what to do. Files may be gzipped (detected by magic
 * bytes, decompressed with `DecompressionStream`); sizes and fingerprints in
 * the manifest describe the plain files and are always checked.
 */
import { parseDigest, type TraceDigest } from "./digest";
import { fnv1a64 } from "./fnv";
import { parseBundleManifest, type BundleFileRef, type BundleManifest } from "./manifest";
import { FormatError } from "./validate";
import type { IndexSource } from "../utrace-index/client";

export { FormatError } from "./validate";
export type { BundleProblemKind } from "./validate";

export type LoadedBytes = {
  /** Where the bytes came from: a URL or a local file name. */
  origin: string;
  bytes: Uint8Array;
  compressed: boolean;
};

export type ByteProgress = (loaded: number, total: number | undefined) => void;

export type BundleRole = "manifest" | "digest" | "slice";

/** Where a bundle's files come from. */
export type BundleSource = {
  kind: "url" | "local";
  /** Human description for headings and messages. */
  label: string;
  read(
    role: BundleRole,
    ref: Pick<BundleFileRef, "path"> | null,
    onProgress?: ByteProgress,
    signal?: AbortSignal,
  ): Promise<LoadedBytes>;
  /** Where to read an index named by the manifest, by byte ranges. */
  indexSource(path: string): IndexSource | undefined;
};

const GZIP_MAGIC = [0x1f, 0x8b] as const;

export function isGzip(bytes: Uint8Array): boolean {
  return bytes.length >= 2 && bytes[0] === GZIP_MAGIC[0] && bytes[1] === GZIP_MAGIC[1];
}

export async function gunzip(bytes: Uint8Array, origin: string): Promise<Uint8Array> {
  if (typeof DecompressionStream === "undefined") {
    throw new FormatError(
      "decompress",
      `${origin} is gzipped, but this browser has no DecompressionStream. Decompress it first or use a current browser.`,
    );
  }
  try {
    const stream = new Blob([bytes as BlobPart]).stream().pipeThrough(new DecompressionStream("gzip"));
    return new Uint8Array(await new Response(stream).arrayBuffer());
  } catch (error) {
    throw new FormatError(
      "decompress",
      `${origin} looks gzipped but could not be decompressed (${error instanceof Error ? error.message : String(error)}). The file may be truncated.`,
    );
  }
}

async function plain(origin: string, bytes: Uint8Array): Promise<LoadedBytes> {
  return isGzip(bytes)
    ? { origin, bytes: await gunzip(bytes, origin), compressed: true }
    : { origin, bytes, compressed: false };
}

const ROLE_FILE: Record<BundleRole, string> = {
  manifest: "bundle.json",
  digest: "digest.json",
  slice: "slice.utrace",
};

// ---- URL source -----------------------------------------------------------

async function readBody(
  response: Response,
  onProgress: ByteProgress | undefined,
): Promise<Uint8Array> {
  const header = response.headers.get("content-length");
  // A Content-Encoding response reports the encoded length; progress then
  // runs past 100%, so only trust the header for identity encoding.
  const encoded = response.headers.get("content-encoding");
  const total = header && !encoded ? Number(header) : undefined;
  if (!response.body || !onProgress) {
    const bytes = new Uint8Array(await response.arrayBuffer());
    onProgress?.(bytes.length, bytes.length);
    return bytes;
  }
  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let loaded = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    chunks.push(value);
    loaded += value.length;
    onProgress(loaded, total);
  }
  const bytes = new Uint8Array(loaded);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.length;
  }
  return bytes;
}

export function resolveBundleUrl(manifestUrl: string, relative: string): string {
  return new URL(relative, manifestUrl).toString();
}

/**
 * Files are fetched relative to the manifest. A missing file is retried with
 * `.gz` appended, so an upload that gzipped and renamed the files still opens.
 */
export function urlBundleSource(
  manifestUrl: string,
  fetchImpl: typeof fetch = (input, init) => fetch(input, init),
): BundleSource {
  const attempt = async (url: string, signal?: AbortSignal) => {
    try {
      return await fetchImpl(url, { signal, credentials: "omit" });
    } catch (error) {
      if (signal?.aborted) throw error;
      throw new FormatError(
        "network",
        `Could not fetch ${url}. The server is unreachable, or it does not allow cross-origin requests from this page (CORS: the response needs an Access-Control-Allow-Origin header).`,
      );
    }
  };
  return {
    kind: "url",
    label: manifestUrl,
    indexSource: (path) => ({ kind: "url", url: resolveBundleUrl(manifestUrl, path) }),
    async read(role, ref, onProgress, signal) {
      const url =
        role === "manifest" ? manifestUrl : resolveBundleUrl(manifestUrl, ref?.path ?? ROLE_FILE[role]);
      const candidates = url.endsWith(".gz") ? [url] : [url, `${url}.gz`];
      for (const candidate of candidates) {
        const response = await attempt(candidate, signal);
        if (response.status === 404 || response.status === 410) continue;
        if (!response.ok) {
          throw new FormatError(
            "fetch",
            `Fetching ${candidate} failed with HTTP ${response.status}${response.statusText ? ` ${response.statusText}` : ""}.`,
          );
        }
        return plain(candidate, await readBody(response, onProgress));
      }
      throw new FormatError(
        "missing",
        role === "manifest"
          ? `No run bundle manifest at ${url} (HTTP 404). Check the bundle URL.`
          : `The bundle's ${ROLE_FILE[role]} is missing: neither ${candidates.join(" nor ")} exists (HTTP 404). Upload it next to bundle.json.`,
      );
    },
  };
}

// ---- Local source ---------------------------------------------------------

function baseName(file: File): string {
  const relative = (file as File & { webkitRelativePath?: string }).webkitRelativePath;
  const name = relative || file.name;
  return name.slice(name.lastIndexOf("/") + 1);
}

/** Matches the manifest's file names (and `.gz` variants) against chosen files. */
export function localBundleSource(files: readonly File[]): BundleSource {
  const byName = new Map<string, File>();
  for (const file of files) byName.set(baseName(file).toLowerCase(), file);
  const find = (name: string) => {
    const lower = name.slice(name.lastIndexOf("/") + 1).toLowerCase();
    return byName.get(lower) ?? byName.get(`${lower}.gz`);
  };
  const chosen = [...byName.keys()].sort().join(", ") || "nothing";
  return {
    kind: "local",
    label: files.length === 1 ? baseName(files[0]) : `${files.length} local files`,
    indexSource(path) {
      const lower = path.slice(path.lastIndexOf("/") + 1).toLowerCase();
      const file = byName.get(lower);
      return file ? { kind: "file", file } : undefined;
    },
    async read(role, ref, onProgress) {
      const name = role === "manifest" ? ROLE_FILE.manifest : (ref?.path ?? ROLE_FILE[role]);
      const file = find(name);
      if (!file) {
        throw new FormatError(
          "missing",
          role === "manifest"
            ? `No bundle.json among the chosen files (${chosen}). Choose bundle.json, digest.json and slice.utrace together, or their folder.`
            : `The bundle's ${name} was not among the chosen files (${chosen}). Choose it together with bundle.json.`,
        );
      }
      const bytes = new Uint8Array(await file.arrayBuffer());
      onProgress?.(bytes.length, bytes.length);
      return plain(baseName(file), bytes);
    },
  };
}

/** Files under a dropped folder, one level of nesting deep is enough for a bundle. */
export async function filesFromDataTransfer(transfer: DataTransfer): Promise<File[]> {
  const entries = [...transfer.items]
    .map((item) => item.webkitGetAsEntry?.())
    .filter((entry): entry is FileSystemEntry => entry != null);
  if (!entries.some((entry) => entry.isDirectory)) return [...transfer.files];
  const files: File[] = [];
  const visit = async (entry: FileSystemEntry, depth: number): Promise<void> => {
    if (entry.isFile) {
      files.push(
        await new Promise<File>((resolve, reject) =>
          (entry as FileSystemFileEntry).file(resolve, reject),
        ),
      );
    } else if (entry.isDirectory && depth < 2) {
      const reader = (entry as FileSystemDirectoryEntry).createReader();
      for (;;) {
        const batch = await new Promise<FileSystemEntry[]>((resolve, reject) =>
          reader.readEntries(resolve, reject),
        );
        if (batch.length === 0) break;
        for (const child of batch) await visit(child, depth + 1);
      }
    }
  };
  for (const entry of entries) await visit(entry, 0);
  return files;
}

// ---- Parsing and verification --------------------------------------------

function parseJson(loaded: LoadedBytes, what: string): unknown {
  try {
    return JSON.parse(new TextDecoder().decode(loaded.bytes));
  } catch {
    throw new FormatError("parse", `${loaded.origin} is not valid JSON, so it cannot be a ${what}.`);
  }
}

export async function loadManifest(
  source: BundleSource,
  signal?: AbortSignal,
): Promise<BundleManifest> {
  return parseBundleManifest(parseJson(await source.read("manifest", null, undefined, signal), "run bundle manifest"));
}

/** Check a plain file against the manifest's size and fingerprint. */
export function verifyFile(
  loaded: LoadedBytes,
  ref: BundleFileRef,
  role: "digest" | "slice",
): void {
  const actual = fnv1a64(loaded.bytes);
  if (loaded.bytes.length === ref.bytes && actual === ref.fingerprint) return;
  throw new FormatError(
    "fingerprint",
    `${loaded.origin} does not belong to this bundle: the manifest expects ${ref.bytes.toLocaleString("en-US")} bytes with fingerprint ${ref.fingerprint}, but the ${role} file${loaded.compressed ? " (after decompression)" : ""} has ${loaded.bytes.length.toLocaleString("en-US")} bytes with ${actual}. The files probably come from different runs; regenerate or re-upload the bundle together.`,
  );
}

export async function loadDigest(
  source: BundleSource,
  manifest: BundleManifest,
  signal?: AbortSignal,
): Promise<TraceDigest> {
  const loaded = await source.read("digest", manifest.files.digest, undefined, signal);
  verifyFile(loaded, manifest.files.digest, "digest");
  const digest = parseDigest(parseJson(loaded, "digest"));
  if (digest.capture.source_fingerprint !== manifest.source.fingerprint) {
    throw new FormatError(
      "mismatch",
      `The digest describes capture ${digest.capture.source_fingerprint}, but the manifest names ${manifest.source.fingerprint}.`,
    );
  }
  return digest;
}

/** The verified slice as a `File` the WASM session can stream. */
export async function loadSlice(
  source: BundleSource,
  manifest: BundleManifest,
  onProgress?: ByteProgress,
  signal?: AbortSignal,
): Promise<{ file: File; compressed: boolean }> {
  const loaded = await source.read("slice", manifest.files.slice, onProgress, signal);
  verifyFile(loaded, manifest.files.slice, "slice");
  const stem = manifest.source.file_name.replace(/\.utrace$/i, "");
  return {
    file: new File([loaded.bytes as BlobPart], `${stem}.slice.utrace`, {
      type: "application/octet-stream",
    }),
    compressed: loaded.compressed,
  };
}

export function problemTitle(error: unknown): string {
  if (!(error instanceof FormatError)) return "Could not open this bundle";
  switch (error.kind) {
    case "network":
      return "Bundle server unreachable";
    case "fetch":
      return "Bundle download failed";
    case "missing":
      return "Bundle file missing";
    case "schema":
      return "Not a run bundle";
    case "version":
      return "Unsupported bundle version";
    case "fingerprint":
    case "mismatch":
      return "Bundle files do not match";
    case "decompress":
      return "Could not decompress a bundle file";
    case "size":
    case "parse":
      return "Bundle file is malformed";
  }
}
