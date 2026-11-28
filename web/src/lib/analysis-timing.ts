import { UTRACE_SPAN, type UtraceSpanRecord } from "./perf-span-types";

/** Elapsed analysis latency for one capture, including I/O waits and aggregation.
 * Both endpoints use the parser worker's clock. Final JSON serialization and
 * browser rendering are outside this interval; concurrent work is counted once.
 */
export function analysisToDataReadyMs(spans: readonly UtraceSpanRecord[]): number {
  const endpoint = (name: UtraceSpanRecord["name"]): UtraceSpanRecord => {
    const matches = spans.filter((span) => span.name === name);
    if (matches.length !== 1 || matches[0]!.status !== "ok") {
      throw new Error(`expected exactly one successful ${name} span`);
    }
    return matches[0]!;
  };
  const start = endpoint(UTRACE_SPAN.sessionStart);
  const serialization = endpoint(UTRACE_SPAN.sessionFinishJson);
  const elapsed = serialization.start_time_unix_ms - start.start_time_unix_ms;
  if (
    start.trace_id !== serialization.trace_id ||
    !Number.isFinite(elapsed) || elapsed < 0
  ) {
    throw new Error("invalid analysis timing endpoints");
  }
  return elapsed;
}
