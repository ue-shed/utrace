/**
 * The committed tiny run bundle (generated from
 * `tests/fixtures/tiny/comparison-work.utrace.hex`; `tests/tiny_corpus.rs`
 * keeps it in sync), for unit tests. Imported as raw text so the bytes the
 * fingerprints describe are exact.
 */
import manifestText from "../../../e2e/fixtures/tiny-bundle/bundle.json?raw";
import digestText from "../../../e2e/fixtures/tiny-bundle/digest.json?raw";
import sliceHex from "../../../e2e/fixtures/tiny-bundle/slice.utrace.hex?raw";

export function hexBytes(text: string): Uint8Array {
  const digits = text.replace(/#.*$/gm, "").replace(/\s/g, "");
  const bytes = new Uint8Array(digits.length / 2);
  for (let index = 0; index < bytes.length; index += 1) {
    bytes[index] = Number.parseInt(digits.slice(index * 2, index * 2 + 2), 16);
  }
  return bytes;
}

export const manifestBytes = new TextEncoder().encode(manifestText);
export const digestBytes = new TextEncoder().encode(digestText);
export const sliceBytes = hexBytes(sliceHex);
export const manifestJson = () => JSON.parse(manifestText);
export const digestJson = () => JSON.parse(digestText);

export async function gzip(bytes: Uint8Array): Promise<Uint8Array> {
  const stream = new Blob([bytes as BlobPart]).stream().pipeThrough(new CompressionStream("gzip"));
  return new Uint8Array(await new Response(stream).arrayBuffer());
}
