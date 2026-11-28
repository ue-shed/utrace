import { For, Show, createMemo } from "solid-js";
import type { Finding, TraceDigest } from "../../../lib/run-bundle/digest";
import {
  describeFinding,
  findingKindLabel,
  findingLook,
  type FindingLook,
} from "../../../lib/run-bundle/findings";

/**
 * The digest's findings, most severe first: what is wrong, the evidence, and
 * one button that opens the place to look.
 */
export function FindingsPanel(props: {
  digest: TraceDigest;
  /** Why looking is not possible, or undefined when it is. */
  lookBlocked: (look: FindingLook) => string | undefined;
  onLook: (look: FindingLook) => void;
  onHover?: (look: FindingLook | undefined) => void;
}) {
  const findings = createMemo(() => props.digest.findings.findings);
  const counts = createMemo(() => {
    const result = { high: 0, medium: 0, low: 0 };
    for (const finding of findings()) {
      if (finding.severity in result) result[finding.severity as keyof typeof result] += 1;
    }
    return result;
  });
  return (
    <section class="run-section run-findings" aria-label="Findings" data-run-findings>
      <div class="workspace-panel-heading">
        <h2>Findings</h2>
        <span class="muted">
          <Show
            when={findings().length}
            fallback={
              props.digest.schema_version < 2
                ? "This digest predates findings (schema version 1)."
                : "No finding passed its thresholds. That is a result, not a gap: the thresholds are conservative."
            }
          >
            {findings().length} candidate problem{findings().length === 1 ? "" : "s"} from the
            exhaustive tables · {counts().high} high · {counts().medium} medium · {counts().low} low
          </Show>
        </span>
      </div>
      <Show when={findings().length}>
        <ol class="finding-list">
          <For each={findings()}>
            {(finding, index) => (
              <FindingCard
                finding={finding}
                index={index()}
                digest={props.digest}
                lookBlocked={props.lookBlocked}
                onLook={props.onLook}
                onHover={props.onHover}
              />
            )}
          </For>
        </ol>
      </Show>
    </section>
  );
}

function FindingCard(props: {
  finding: Finding;
  index: number;
  digest: TraceDigest;
  lookBlocked: (look: FindingLook) => string | undefined;
  onLook: (look: FindingLook) => void;
  onHover?: (look: FindingLook | undefined) => void;
}) {
  const look = createMemo(() => findingLook(props.finding, props.digest));
  const details = createMemo(() => describeFinding(props.finding, props.digest));
  const blocked = () => props.lookBlocked(look());
  const severity = () => props.finding.severity;
  return (
    <li
      class="finding-card"
      classList={{
        high: severity() === "high",
        medium: severity() === "medium",
        low: severity() === "low",
      }}
      data-finding={props.index}
      data-finding-kind={props.finding.kind}
      onPointerEnter={() => props.onHover?.(look())}
      onPointerLeave={() => props.onHover?.(undefined)}
    >
      <div class="finding-head">
        <span class="finding-severity">{severity()}</span>
        <span class="finding-kind">{findingKindLabel(props.finding.kind)}</span>
        <Show when={props.finding.score_ms > 0}>
          <span class="finding-score" title="Frame time the finding implicates">
            {props.finding.score_ms.toLocaleString("en-US", { maximumFractionDigits: 1 })} ms
            {details().perUnit}
          </span>
        </Show>
      </div>
      <p class="finding-statement">{details().statement}</p>
      <Show when={details().facts.length}>
        <ul class="finding-facts">
          <For each={details().facts}>{(fact) => <li>{fact}</li>}</For>
        </ul>
      </Show>
      <Show when={details().scopes.length}>
        <table class="finding-scopes">
          <caption>{details().scopesCaption}</caption>
          <tbody>
            <For each={details().scopes}>
              {(row) => (
                <tr>
                  <td class="finding-scope-name" title={row.name}>
                    {row.name}
                  </td>
                  <td class="num">{row.value}</td>
                  <td class="muted">{row.note}</td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
      </Show>
      <div class="finding-look">
        <div class="finding-look-where">
          <span class="finding-look-label">Look</span>
          <span>{look().summary}</span>
        </div>
        <div class="finding-look-actions">
          <For each={details().extraLooks}>
            {(extra) => (
              <button
                type="button"
                class="btn compact ghost"
                disabled={!!props.lookBlocked(extra)}
                title={props.lookBlocked(extra) ?? extra.summary}
                onClick={() => props.onLook(extra)}
                onPointerEnter={() => props.onHover?.(extra)}
                onPointerLeave={() => props.onHover?.(look())}
              >
                {extra.buttonLabel}
              </button>
            )}
          </For>
          <button
            type="button"
            class="btn compact primary"
            disabled={!!blocked()}
            title={blocked() ?? "Open this window in the timing workspace with the scope selected"}
            onClick={() => props.onLook(look())}
            data-finding-look
          >
            {look().buttonLabel} →
          </button>
        </div>
      </div>
      <Show when={blocked()}>
        <p class="finding-blocked muted">{blocked()}</p>
      </Show>
      <details class="finding-why">
        <summary>Why this is a finding, and what would disprove it</summary>
        <table class="finding-thresholds">
          <thead>
            <tr>
              <th>Threshold</th>
              <th class="num">Observed</th>
              <th class="num">Limit</th>
            </tr>
          </thead>
          <tbody>
            <For each={props.finding.thresholds}>
              {(threshold) => (
                <tr>
                  <td>{threshold.name.replace(/_/g, " ")}</td>
                  <td class="num">{formatValue(threshold.observed)}</td>
                  <td class="num">
                    {threshold.test === "at_most" ? "≤ " : "≥ "}
                    {formatValue(threshold.limit)}
                  </td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
        <p>
          <b>Falsified by:</b> {props.finding.falsified_by}
        </p>
      </details>
    </li>
  );
}

function formatValue(value: number): string {
  return value.toLocaleString("en-US", { maximumFractionDigits: Math.abs(value) < 10 ? 3 : 1 });
}
