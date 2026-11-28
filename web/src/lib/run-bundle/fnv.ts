/**
 * FNV-1a 64 over bytes, matching `SourceFingerprint` in the Rust crate
 * (`src/utrace_timeline.rs`). Four 16-bit limbs keep every intermediate below
 * 2^53, so a 20 MB slice hashes in tens of milliseconds without BigInt.
 */
export class Fnv1a64 {
  // Offset basis 0xcbf29ce484222325, little-endian 16-bit limbs.
  private h0 = 0x2325;
  private h1 = 0x8422;
  private h2 = 0x9ce4;
  private h3 = 0xcbf2;

  update(bytes: Uint8Array): this {
    let h0 = this.h0;
    let h1 = this.h1;
    let h2 = this.h2;
    let h3 = this.h3;
    for (let index = 0; index < bytes.length; index += 1) {
      h0 ^= bytes[index];
      // Multiply by the prime 0x00000100_000001b3 = 2^40 + 0x1b3 (mod 2^64).
      const t0 = h0 * 0x1b3;
      const t1 = h1 * 0x1b3;
      const t2 = h2 * 0x1b3;
      const t3 = h3 * 0x1b3;
      // 2^40 = limb 2 shifted by 8 bits.
      const c0 = t0;
      const c1 = t1 + (c0 >>> 16);
      const c2 = t2 + (h0 << 8) + Math.floor(c1 / 65536);
      const c3 = t3 + (h1 << 8) + Math.floor(c2 / 65536);
      h0 = c0 & 0xffff;
      h1 = c1 & 0xffff;
      h2 = c2 & 0xffff;
      h3 = c3 & 0xffff;
    }
    this.h0 = h0;
    this.h1 = h1;
    this.h2 = h2;
    this.h3 = h3;
    return this;
  }

  /** `fnv1a64:<16 hex digits>`, the fingerprint format bundles use. */
  digest(): string {
    const hex = (limb: number) => limb.toString(16).padStart(4, "0");
    return `fnv1a64:${hex(this.h3)}${hex(this.h2)}${hex(this.h1)}${hex(this.h0)}`;
  }
}

export function fnv1a64(bytes: Uint8Array): string {
  return new Fnv1a64().update(bytes).digest();
}
