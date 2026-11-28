import { describe, expect, it } from "vitest";
import type { Finding, TraceDigest } from "./digest";
import { describeFinding, findingKindLabel, findingLook, renumberRegimes } from "./findings";
import { parseDigest } from "./digest";
import { digestJson } from "./test-fixtures";

const tinyDigest = () => parseDigest(digestJson());

function digestWith(findings: Finding[]): TraceDigest {
  const digest = structuredClone(tinyDigest());
  digest.findings = { findings };
  return digest;
}

const base = (digest: TraceDigest) => ({
  severity: "high",
  score_ms: 12.5,
  thresholds: [{ name: "deep_recursion_min_depth", test: "at_least", limit: 16, observed: 40 }],
  falsified_by: "A slice showing fewer nested calls.",
  look: {
    thread: "GameThread",
    scopes: ["Work"],
    regime: 0,
    start_cycle: digest.range.start_cycle,
    end_cycle: digest.range.start_cycle + (digest.range.end_cycle - digest.range.start_cycle) / 4,
    window: "",
  },
});

describe("findings", () => {
  it("numbers regimes the way the chart does", () => {
    expect(renumberRegimes("Work holds 40% of GameThread self time in regime #0")).toBe(
      "Work holds 40% of GameThread self time in R1",
    );
    expect(renumberRegimes("36 of 3523 frames in regime #0 take 2x; worst is frame 0 at 2378.6 ms")).toBe(
      "36 of 3523 frames in R1 take 2x; worst is frame 1 at 2378.6 ms",
    );
    expect(findingKindLabel("deep_recursion")).toBe("Deep recursion");
    expect(findingKindLabel("future_kind")).toBe("Future kind");
  });

  it("describes where to look with thread, scopes, duration and regime", () => {
    const digest = digestWith([]);
    const finding = {
      ...base(digest),
      kind: "deep_recursion",
      statement: "Work nests inside itself 40 deep on GameThread in regime #0",
      depth: 40,
      depth_is_lower_bound: false,
      outermost_ms: 25,
    } as Finding;
    const look = findingLook(finding, digest);
    expect(look.scopes).toEqual(["Work"]);
    expect(look.summary).toMatch(/^GameThread · Work · .+ at 0\.00 s in R1$/);
    expect(look.label).toBe("Work nests inside itself 40 deep on GameThread in R1");
    expect(describeFinding(finding, digest).facts).toEqual([
      "40 nested calls at once; the outermost lasts 25 ms",
    ]);
  });

  it("offers each outlier frame as its own place to look", () => {
    const digest = digestWith([]);
    const finding = {
      ...base(digest),
      kind: "outlier_frames",
      statement: "2 frames in regime #0 are outliers",
      regime: 0,
      regime_median_ms: 10,
      regime_frames: 100,
      outlier_frames: 2,
      worst: [
        { frame: 4, frame_ms: 41, ratio: 4.1, start_cycle: 10, end_cycle: 20 },
        { frame: 9, frame_ms: 30, ratio: 3, start_cycle: 30, end_cycle: 40 },
      ],
      probes: [],
    } as Finding;
    const details = describeFinding(finding, digest);
    expect(details.extraLooks.map((look) => look.buttonLabel)).toEqual(["Frame 5 · 41 ms", "Frame 10 · 30 ms"]);
    expect(details.extraLooks[0]).toMatchObject({ startCycle: 10, endCycle: 20, scopes: [] });
  });

  it("lists the attributed scopes of a regime shift", () => {
    const digest = digestWith([]);
    const finding = {
      ...base(digest),
      kind: "regime_shift",
      statement: "regime #0 to regime #1",
      from_regime: 0,
      to_regime: 1,
      adjacent: true,
      from_median_ms: 10,
      to_median_ms: 20,
      comparison: {
        unit: "per_frame",
        mean_frame_change_ms: 10,
        attribution: {
          thread: "GameThread",
          other_scopes_ms: 1,
          untraced_ms: 0.5,
          scopes: [
            { scope: "Work", change: "gained", self_delta_ms: 8.5, baseline: { self_ms: 1, calls: 1 }, candidate: { self_ms: 9.5, calls: 1 } },
          ],
        },
      },
    } as Finding;
    const details = describeFinding(finding, digest);
    expect(details.statement).toBe("R1 to R2");
    expect(details.scopes).toEqual([{ name: "Work", value: "+8.5 ms", note: "gained · 1 ms → 9.5 ms" }]);
    expect(details.facts[0]).toBe("Median frame 10 ms in R1 → 20 ms in R2");
  });
});
