import { describe, expect, it } from "vitest";
import { analysisToDataReadyMs } from "./analysis-timing";
import { UTRACE_SPAN, type UtraceSpanRecord } from "./perf-span-types";

function span(name: UtraceSpanRecord["name"], start: number, duration: number): UtraceSpanRecord {
  return {
    trace_id: "capture", span_id: name, name, domain: "wasm",
    start_time_unix_ms: start, duration_ms: duration, status: "ok", attributes: {},
  };
}

describe("analysis data readiness", () => {
  it("includes ingestion waits, counts overlapping work once, and excludes final serialization and paint", () => {
    const spans = [
      span(UTRACE_SPAN.wasmInitialize, 0, 100),
      span(UTRACE_SPAN.sessionStart, 100, 5),
      span(UTRACE_SPAN.sessionPush, 120, 50),
      span(UTRACE_SPAN.sessionPush, 200, 50),
      span(UTRACE_SPAN.sessionFinish, 260, 240),
      span(UTRACE_SPAN.sessionFinishCpuAggregation, 270, 130),
      span(UTRACE_SPAN.sessionFinishCpuTimeline, 280, 150),
      span(UTRACE_SPAN.sessionFinishJson, 450, 50),
      span(UTRACE_SPAN.dashboardPaint, 530, 30),
    ];
    expect(analysisToDataReadyMs(spans)).toBe(350);
    expect(analysisToDataReadyMs(spans.toReversed())).toBe(350);
  });

  it("rejects incomplete, failed, or ambiguous captures", () => {
    const start = span(UTRACE_SPAN.sessionStart, 100, 1);
    const end = span(UTRACE_SPAN.sessionFinishJson, 200, 10);
    for (const spans of [[], [start], [start, start, end], [start, { ...end, status: "error" as const }]]) {
      expect(() => analysisToDataReadyMs(spans)).toThrow("expected exactly one successful");
    }
    for (const invalidEnd of [
      { ...end, trace_id: "another-capture" },
      { ...end, start_time_unix_ms: 50 },
      { ...end, start_time_unix_ms: NaN },
    ]) {
      expect(() => analysisToDataReadyMs([start, invalidEnd])).toThrow("invalid analysis timing endpoints");
    }
  });
});
