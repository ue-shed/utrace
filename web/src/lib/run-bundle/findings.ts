/**
 * Presenting digest findings: labels, the facts worth a line each, and where
 * to look. Pure functions so the wording is unit-tested.
 */
import type { Finding, TraceDigest } from "./digest";

/** A place to open: a cycle window, optionally with scopes to select. */
export type FindingLook = {
  startCycle: number;
  endCycle: number;
  thread?: string;
  scopes: string[];
  regime?: number;
  /** One line: thread · scopes · duration at time (regime). */
  summary: string;
  buttonLabel: string;
  /** Shown above the tracks once opened. */
  label: string;
};

export type FindingDetails = {
  /** The digest's statement, with regimes numbered as the chart numbers them. */
  statement: string;
  /** " / frame" or " / s" after a score. */
  perUnit: string;
  facts: string[];
  scopes: { name: string; value: string; note: string }[];
  scopesCaption: string;
  /** Narrower places worth opening, such as a regime's typical frame. */
  extraLooks: FindingLook[];
};

const KIND_LABELS: Record<string, string> = {
  regime_shift: "Regime shift",
  dominant_scope: "Dominant scope",
  deep_recursion: "Deep recursion",
  waiting: "Waiting",
  idle_workers: "Idle workers",
  outlier_frames: "Outlier frames",
  log_repetition: "Log repetition",
};

export function findingKindLabel(kind: string): string {
  return KIND_LABELS[kind] ?? kind.replace(/_/g, " ").replace(/^./, (first) => first.toUpperCase());
}

/** The digest counts regimes from 0 ("regime #4"); the chart labels them R1, R2, … */
export function regimeLabel(regime: number): string {
  return `R${regime + 1}`;
}

/**
 * Digest statements count regimes and frames from 0; the run view counts
 * both from 1 (R1, "frame 1"), as its window cards always have.
 */
export function renumberRegimes(text: string): string {
  return text
    .replace(/\bregimes? #(\d+)/g, (_, index: string) => regimeLabel(Number(index)))
    .replace(/\bframe (\d+)\b/g, (_, index: string) => `frame ${Number(index) + 1}`);
}

function ms(value: number, digits?: number): string {
  const places = digits ?? (Math.abs(value) >= 100 ? 1 : Math.abs(value) >= 10 ? 2 : 3);
  return `${value.toLocaleString("en-US", { maximumFractionDigits: places, minimumFractionDigits: 0 })} ms`;
}

function percent(share: number): string {
  return `${Math.round(share * 100)}%`;
}

function duration(digest: TraceDigest, startCycle: number, endCycle: number): string {
  const frequency = digest.capture.cycle_frequency;
  if (!(frequency > 0)) return `${(endCycle - startCycle).toLocaleString()} cycles`;
  const seconds = (endCycle - startCycle) / frequency;
  return seconds >= 1 ? `${seconds.toFixed(2)} s` : ms(seconds * 1000, 1);
}

function at(digest: TraceDigest, cycle: number): string {
  const frequency = digest.capture.cycle_frequency;
  return frequency > 0 ? `${((cycle - digest.range.start_cycle) / frequency).toFixed(2)} s` : `cycle ${cycle}`;
}

function wholeRange(digest: TraceDigest, startCycle: number, endCycle: number): boolean {
  return startCycle <= digest.range.start_cycle && endCycle >= digest.range.end_cycle;
}

function lookAt(
  digest: TraceDigest,
  input: { startCycle: number; endCycle: number; thread?: string; scopes?: string[]; regime?: number },
  label: string,
  buttonLabel?: string,
): FindingLook {
  const parts: string[] = [];
  if (input.thread) parts.push(input.thread);
  const scopes = input.scopes ?? [];
  if (scopes.length) parts.push(scopes.length > 2 ? `${scopes.slice(0, 2).join(", ")} +${scopes.length - 2}` : scopes.join(", "));
  const span = wholeRange(digest, input.startCycle, input.endCycle)
    ? `the whole range (${duration(digest, input.startCycle, input.endCycle)})`
    : `${duration(digest, input.startCycle, input.endCycle)} at ${at(digest, input.startCycle)}`;
  parts.push(input.regime != null ? `${span} in ${regimeLabel(input.regime)}` : span);
  return {
    startCycle: input.startCycle,
    endCycle: input.endCycle,
    thread: input.thread,
    scopes,
    regime: input.regime,
    summary: parts.join(" · "),
    buttonLabel: buttonLabel ?? (scopes.length ? "Look at the scope" : "Open this window"),
    label,
  };
}

export function findingLook(finding: Finding, digest: TraceDigest): FindingLook {
  return lookAt(
    digest,
    {
      startCycle: finding.look.start_cycle,
      endCycle: finding.look.end_cycle,
      thread: finding.look.thread,
      scopes: finding.look.scopes,
      regime: finding.look.regime,
    },
    renumberRegimes(finding.statement),
  );
}

/** The digest window that holds a regime's typical frame, if it kept one. */
function typicalFrameLook(digest: TraceDigest, regime: number, scopes: string[], thread?: string): FindingLook | undefined {
  const window = digest.windows.find((candidate) =>
    candidate.reasons.some(
      (reason) => reason.kind === "regime_representative" && (reason as { regime?: number }).regime === regime,
    ),
  );
  if (!window) return undefined;
  return lookAt(
    digest,
    { startCycle: window.start_cycle, endCycle: window.end_cycle, thread, scopes, regime },
    `Typical frame of ${regimeLabel(regime)}`,
    `Typical ${regimeLabel(regime)} frame`,
  );
}

type ScopeMove = {
  scope: string;
  change: string;
  self_delta_ms: number;
  baseline?: { self_ms: number; calls: number };
  candidate?: { self_ms: number; calls: number };
};

function signed(value: number): string {
  return `${value >= 0 ? "+" : "−"}${ms(Math.abs(value))}`;
}

export function describeFinding(finding: Finding, digest: TraceDigest): FindingDetails {
  const field = <T>(name: string) => finding[name] as T;
  const facts: string[] = [];
  const scopes: FindingDetails["scopes"] = [];
  let scopesCaption = "";
  const extraLooks: FindingLook[] = [];
  const unit = field<string | undefined>("unit") ?? (field<{ unit?: string }>("comparison")?.unit);
  const perUnit = unit === "per_second" ? " / s" : " / frame";
  switch (finding.kind) {
    case "regime_shift": {
      const from = field<number>("from_regime");
      const to = field<number>("to_regime");
      const comparison = field<{
        mean_frame_change_ms?: number;
        baseline?: { mean_frame_ms?: number; frames?: number };
        candidate?: { mean_frame_ms?: number; frames?: number };
        attribution?: { thread: string; scopes: ScopeMove[]; other_scopes_ms: number; untraced_ms: number };
      }>("comparison");
      facts.push(
        `Median frame ${ms(field<number>("from_median_ms"))} in ${regimeLabel(from)} → ${ms(field<number>("to_median_ms"))} in ${regimeLabel(to)}${field<boolean>("adjacent") ? "" : " (variable regimes between them skipped)"}`,
      );
      if (comparison?.mean_frame_change_ms != null && comparison.attribution) {
        facts.push(
          `Mean frame moved ${signed(comparison.mean_frame_change_ms)} on ${comparison.attribution.thread}; listed scopes explain ${signed(comparison.attribution.scopes.reduce((sum, row) => sum + row.self_delta_ms, 0))}, other scopes ${signed(comparison.attribution.other_scopes_ms)}, untraced ${signed(comparison.attribution.untraced_ms)}`,
        );
        scopesCaption = `Self time per frame, ${regimeLabel(from)} → ${regimeLabel(to)}`;
        for (const row of comparison.attribution.scopes.slice(0, 6)) {
          scopes.push({
            name: row.scope,
            value: signed(row.self_delta_ms),
            note: `${row.change}${row.baseline && row.candidate ? ` · ${ms(row.baseline.self_ms)} → ${ms(row.candidate.self_ms)}` : row.candidate ? ` · ${ms(row.candidate.self_ms)}` : ""}`,
          });
        }
      }
      const thread = comparison?.attribution?.thread;
      const topScopes = comparison?.attribution?.scopes.slice(0, 1).map((row) => row.scope) ?? [];
      for (const regime of [from, to]) {
        const look = typicalFrameLook(digest, regime, topScopes, thread);
        if (look) extraLooks.push(look);
      }
      break;
    }
    case "dominant_scope": {
      facts.push(
        `${ms(field<number>("self_ms"))}${perUnit} of self time, ${percent(field<number>("share_of_traced"))} of ${field<string>("thread")}'s traced time`,
      );
      const regimes = field<{ regime: number; share: number }[]>("regimes") ?? [];
      if (regimes.length > 1) {
        facts.push(`Crossed the threshold in ${regimes.map((row) => `${regimeLabel(row.regime)} (${percent(row.share)})`).join(", ")}`);
      }
      const regime = field<number | undefined>("regime");
      if (regime != null) {
        const look = typicalFrameLook(digest, regime, [field<string>("scope")], field<string>("thread"));
        if (look) extraLooks.push(look);
      }
      break;
    }
    case "deep_recursion": {
      facts.push(
        `${field<number>("depth")}${field<boolean>("depth_is_lower_bound") ? "+" : ""} nested calls at once; the outermost lasts ${ms(field<number>("outermost_ms"))}`,
      );
      break;
    }
    case "waiting": {
      facts.push(`${percent(field<number>("waiting_share"))} of traced time waiting, ${ms(field<number>("waiting_ms"))}${perUnit}`);
      const saturated = field<{ thread: string; busy_share: number } | undefined>("saturated");
      if (saturated) facts.push(`${saturated.thread} is ${percent(saturated.busy_share)} busy in the same span`);
      scopesCaption = `Waiting scopes${perUnit}`;
      for (const row of field<{ name: string; ms: number }[]>("top_waiting_scopes") ?? []) {
        scopes.push({ name: row.name, value: ms(row.ms), note: "" });
      }
      break;
    }
    case "idle_workers": {
      const saturated = field<{ thread: string; busy_share: number }>("saturated");
      facts.push(
        `${field<number>("worker_threads")} worker threads keep ${field<number>("busy_cores").toFixed(2)} cores busy while ${saturated.thread} is ${percent(saturated.busy_share)} busy`,
      );
      const regimes = field<{ regime: number; busy_cores: number }[]>("regimes") ?? [];
      if (regimes.length) {
        facts.push(`Busy worker cores by regime: ${regimes.map((row) => `${regimeLabel(row.regime)} ${row.busy_cores.toFixed(2)}`).join(", ")}`);
      }
      break;
    }
    case "outlier_frames": {
      const regime = field<number>("regime");
      facts.push(
        `${field<number>("outlier_frames")} of ${field<number>("regime_frames")} frames in ${regimeLabel(regime)} take at least twice its ${ms(field<number>("regime_median_ms"))} median`,
      );
      for (const worst of (field<{ frame: number; frame_ms: number; ratio: number; start_cycle: number; end_cycle: number }[]>("worst") ?? []).slice(0, 3)) {
        extraLooks.push(
          lookAt(
            digest,
            { startCycle: worst.start_cycle, endCycle: worst.end_cycle, regime },
            `Outlier frame ${worst.frame + 1}: ${ms(worst.frame_ms)}, ${worst.ratio.toFixed(1)}× the ${regimeLabel(regime)} median`,
            `Frame ${worst.frame + 1} · ${ms(worst.frame_ms, 1)}`,
          ),
        );
      }
      break;
    }
    case "log_repetition": {
      const perFrame = field<number | undefined>("per_frame");
      facts.push(
        `${field<number>("count").toLocaleString()} messages, ${field<number>("per_second").toFixed(0)}/s${perFrame != null ? `, ${perFrame.toFixed(1)} per frame` : ""}`,
      );
      const multiple = field<{ factor: number; of: { kind?: string; scope?: string } } | undefined>("multiple");
      if (multiple) {
        facts.push(
          `Exactly ${multiple.factor}× the ${multiple.of.kind === "scope_calls" ? `calls of ${multiple.of.scope ?? "a scope"}` : "game frames"} in every regime`,
        );
      }
      break;
    }
  }
  return {
    statement: renumberRegimes(finding.statement),
    perUnit,
    facts,
    scopes,
    scopesCaption,
    extraLooks,
  };
}
