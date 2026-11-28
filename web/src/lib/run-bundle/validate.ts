/** Problems a bundle reader reports; each maps to one clear message. */
export type BundleProblemKind =
  | "fetch"
  | "network"
  | "missing"
  | "schema"
  | "version"
  | "parse"
  | "size"
  | "fingerprint"
  | "mismatch"
  | "decompress";

export class FormatError extends Error {
  readonly kind: BundleProblemKind;
  constructor(kind: BundleProblemKind, message: string) {
    super(message);
    this.name = "FormatError";
    this.kind = kind;
  }
}

export function expectObject(value: unknown, path: string): Record<string, unknown> {
  if (value == null || typeof value !== "object" || Array.isArray(value)) {
    throw new FormatError("parse", `${path} is missing or is not an object.`);
  }
  return value as Record<string, unknown>;
}

export function expectArray(value: unknown, path: string): unknown[] {
  if (!Array.isArray(value)) {
    throw new FormatError("parse", `${path} is missing or is not an array.`);
  }
  return value;
}

export function expectNumber(value: unknown, path: string): number {
  if (typeof value !== "number" || !Number.isFinite(value)) {
    throw new FormatError("parse", `${path} is missing or is not a number.`);
  }
  return value;
}

export function expectString(value: unknown, path: string): string {
  if (typeof value !== "string") {
    throw new FormatError("parse", `${path} is missing or is not a string.`);
  }
  return value;
}
