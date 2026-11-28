declare module "*uasset_parser_wasm.js" {
  export default function init(): Promise<void>;
  export function parse(kind: string, filename: string, bytes: Uint8Array, options: string): string;
}

declare module "*utrace_index_wasm.js" {
  export default function init(): Promise<void>;
  export class UtraceIndexSession {
    constructor(filename: string, indexBytes: number);
    run(request: string): string;
    supply(offset: number, bytes: Uint8Array): void;
    release(): void;
    stats(): string;
    free(): void;
  }
}
