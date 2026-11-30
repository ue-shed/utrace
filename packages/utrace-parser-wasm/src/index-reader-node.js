import { readFile } from "node:fs/promises";
import { initIndexReader as init, openUtraceIndex as open } from "./index-reader.js";

export * from "./index-reader.js";

let initialization;

export function initIndexReader(module) {
  initialization ??= init(module ?? readFile(new URL("./wasm-index/utrace_index_wasm_bg.wasm", import.meta.url)))
    .catch((error) => {
      initialization = undefined;
      throw error;
    });
  return initialization;
}

export async function openUtraceIndex(backend, options) {
  options?.signal?.throwIfAborted();
  await initIndexReader(options?.wasm);
  return open(backend, options);
}
