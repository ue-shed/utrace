/**
 * Typed model of `bundle.json` (schema `utrace-run-bundle`), written by
 * `uasset utrace bundle`. Mirrors `src/utrace_bundle.rs`; the contract is
 * `docs/utrace-run-bundle.md`.
 */
import type { AnalysisRange, SelectedWindow } from "./digest";
import {
  expectArray,
  expectNumber,
  expectObject,
  expectString,
  FormatError,
} from "./validate";

export const BUNDLE_SCHEMA = "utrace-run-bundle";
export const SUPPORTED_BUNDLE_VERSIONS = [1] as const;

export type BundleFileRef = {
  /** Relative to the manifest. */
  path: string;
  /** Size of the plain (uncompressed) file. */
  bytes: number;
  /** `fnv1a64:<hex>` over the plain file. */
  fingerprint: string;
};

export type CpuSliceReport = {
  scopes_kept: number;
  scopes_dropped: number;
  open_scopes_kept: number;
  open_scopes_dropped: number;
  unmatched_leaves_dropped: number;
  records_in: number;
  records_kept: number;
  [key: string]: number;
};

export type BundleManifest = {
  schema: typeof BUNDLE_SCHEMA;
  schema_version: number;
  tool: { name: string; version: string };
  source: { file_name: string; bytes: number; fingerprint: string };
  cycle_frequency: number;
  range: AnalysisRange;
  windows: SelectedWindow[];
  files: {
    digest: BundleFileRef & { schema: string; schema_version: number };
    slice: BundleFileRef & { packet_compression: string };
    /**
     * Optional `.utidx` index of the whole source. A viewer reads it by byte
     * ranges, so it carries no fingerprint of its own (checking one would
     * mean downloading it); its manifest names the source fingerprint.
     */
    index?: { path: string; bytes: number; format_version?: number };
  };
  slice: {
    kept_windows: { start_cycle: number; end_cycle: number }[];
    kept_ms: number;
    events_kept: number;
    events_dropped: number;
    cpu: CpuSliceReport;
    transport_events_dropped: number;
    unwrapped_scope_events_kept: number;
    gpu_zero_timestamps_dropped: number;
    fallback_event_types: string[];
    not_preserved: string[];
  };
};

function fileRef(value: unknown, path: string): BundleFileRef {
  const entry = expectObject(value, path);
  const relative = expectString(entry.path, `${path}.path`);
  if (relative === "" || relative.startsWith("/") || /^[a-z]+:/i.test(relative)) {
    throw new FormatError(
      "parse",
      `${path}.path must be a relative file name, found "${relative}".`,
    );
  }
  expectNumber(entry.bytes, `${path}.bytes`);
  expectString(entry.fingerprint, `${path}.fingerprint`);
  return entry as unknown as BundleFileRef;
}

export function parseBundleManifest(value: unknown): BundleManifest {
  const root = expectObject(value, "bundle.json");
  const schema = typeof root.schema === "string" ? root.schema : undefined;
  if (schema !== BUNDLE_SCHEMA) {
    throw new FormatError(
      "schema",
      schema
        ? `This is not a run bundle manifest: expected schema "${BUNDLE_SCHEMA}" but found "${schema}".`
        : `This is not a run bundle manifest: it has no "schema" field. Open the bundle.json written by \`uasset utrace bundle\`.`,
    );
  }
  const version = expectNumber(root.schema_version, "bundle.json schema_version");
  if (!(SUPPORTED_BUNDLE_VERSIONS as readonly number[]).includes(version)) {
    throw new FormatError(
      "version",
      `Run bundle schema version ${version} is not supported by this viewer (supported: ${SUPPORTED_BUNDLE_VERSIONS.join(", ")}). Update the web app or regenerate the bundle with a matching uasset.`,
    );
  }
  const source = expectObject(root.source, "bundle.json source");
  expectString(source.fingerprint, "bundle.json source.fingerprint");
  expectNumber(source.bytes, "bundle.json source.bytes");
  if (typeof source.file_name !== "string") source.file_name = "capture.utrace";
  expectNumber(root.cycle_frequency, "bundle.json cycle_frequency");
  const range = expectObject(root.range, "bundle.json range");
  expectNumber(range.start_cycle, "bundle.json range.start_cycle");
  expectNumber(range.end_cycle, "bundle.json range.end_cycle");
  const windows = expectArray(root.windows, "bundle.json windows");
  for (const [index, window] of windows.entries()) {
    const entry = expectObject(window, `bundle.json windows[${index}]`);
    expectNumber(entry.start_cycle, `bundle.json windows[${index}].start_cycle`);
    expectNumber(entry.end_cycle, `bundle.json windows[${index}].end_cycle`);
    if (!Array.isArray(entry.reasons)) entry.reasons = [];
    if (!Array.isArray(entry.frames)) entry.frames = [];
  }
  const files = expectObject(root.files, "bundle.json files");
  fileRef(files.digest, "bundle.json files.digest");
  fileRef(files.slice, "bundle.json files.slice");
  if (files.index != null) {
    const index = expectObject(files.index, "bundle.json files.index");
    expectString(index.path, "bundle.json files.index.path");
    expectNumber(index.bytes, "bundle.json files.index.bytes");
  }
  const slice = expectObject(root.slice, "bundle.json slice");
  expectArray(slice.kept_windows, "bundle.json slice.kept_windows");
  if (!Array.isArray(slice.not_preserved)) slice.not_preserved = [];
  if (!Array.isArray(slice.fallback_event_types)) slice.fallback_event_types = [];
  if (typeof root.tool !== "object" || root.tool == null)
    root.tool = { name: "unknown", version: "unknown" };
  return root as unknown as BundleManifest;
}
