//! Human-readable digest summary. JSON is the product; this is for reading.

use std::fmt::Write as _;

use super::findings::{Finding, LookAt, Severity};
use super::model::{
    RangeBound, ThreadRole, TimerTable, TraceDigest, WindowReason, WorkerUtilisation,
};

/// Rows shown per table in the text summary.
const TEXT_ROWS: usize = 5;

#[must_use]
pub fn render_text(digest: &TraceDigest) -> String {
    let mut out = String::new();
    let capture = &digest.capture;
    let _ = writeln!(
        out,
        "UTrace digest ({} v{})",
        digest.schema, digest.schema_version
    );
    let _ = writeln!(
        out,
        "capture: {} bytes, {}, {} cycles/s, {} completed game frames",
        capture.source_bytes,
        capture.source_fingerprint,
        capture.cycle_frequency,
        capture.completed_game_frames
    );
    if let Some(session) = &capture.session {
        let _ = writeln!(
            out,
            "build: {} CL {} ({:?}, {:?}, {})",
            session.build_version,
            session.changelist,
            session.configuration,
            session.target_type,
            session.platform
        );
    }
    let range = &digest.range;
    let _ = writeln!(
        out,
        "range: {}..{} ({:.3} s)\n  start: {}\n  end:   {}",
        range.start_cycle,
        range.end_cycle,
        range.duration_ms / 1_000.0,
        bound_text(&range.start),
        bound_text(&range.end)
    );

    let _ = writeln!(out, "\ngame frames in range: {}", digest.frames.count);
    if let Some(stats) = &digest.frames.stats {
        let _ = writeln!(
            out,
            "  mean {:.1} ms  p50 {:.1}  p95 {:.1}  p99 {:.1}  max {:.1}",
            stats.mean_ms, stats.p50_ms, stats.p95_ms, stats.p99_ms, stats.max_ms
        );
    }

    let _ = writeln!(
        out,
        "\nregimes ({}{}):",
        digest.regimes.method,
        if digest.regimes.capped {
            ", capped"
        } else {
            ""
        }
    );
    for regime in &digest.regimes.regimes {
        let _ = writeln!(
            out,
            "  #{} frames {}..{} ({}), {:.1} s, median {:.1} ms, p95 {:.1}, max {:.1}, jitter {:.3} ({:?}), gpu {:.1} ms/frame",
            regime.index,
            regime.first_frame,
            regime.first_frame + regime.frame_count,
            regime.frame_count,
            regime.duration_ms / 1_000.0,
            regime.frame_time.p50_ms,
            regime.frame_time.p95_ms,
            regime.frame_time.max_ms,
            regime.jitter,
            regime.variability,
            regime.gpu_submitted_work_ms_per_frame
        );
    }

    findings_text(&mut out, &digest.findings.findings);

    let _ = writeln!(out, "\nselected windows (slicer --window):");
    for window in &digest.windows {
        let reasons = window
            .reasons
            .iter()
            .map(reason_text)
            .collect::<Vec<_>>()
            .join("; ");
        let _ = writeln!(
            out,
            "  --window {}  ({:.1} ms) {}",
            window.window, window.duration_ms, reasons
        );
    }

    for role in [ThreadRole::Game, ThreadRole::Render, ThreadRole::Rhi] {
        for thread in digest.threads.iter().filter(|thread| thread.role == role) {
            let _ = writeln!(out, "\n{} self time:", thread.thread);
            if thread.regimes.is_empty() {
                table_text(&mut out, "range", &thread.range);
            }
            for (index, table) in thread.regimes.iter().enumerate() {
                table_text(&mut out, &format!("regime #{index}"), table);
            }
        }
    }

    let workers = &digest.workers;
    let _ = writeln!(out, "\nworkers ({} threads):", workers.worker_threads.len());
    worker_text(&mut out, "range", &workers.range);
    for (index, regime) in workers.regimes.iter().enumerate() {
        worker_text(&mut out, &format!("regime #{index}"), regime);
    }

    let logs = &digest.annotations.logs;
    let _ = writeln!(out, "\nlog messages in range: {}", logs.in_range);
    for row in logs.log_points.iter().take(TEXT_ROWS) {
        let _ = writeln!(
            out,
            "  {:>7}  {} {:?}: {}",
            row.count, row.category, row.verbosity, row.format
        );
    }
    let bookmarks = &digest.annotations.bookmarks;
    let _ = writeln!(out, "bookmarks in range: {}", bookmarks.in_range);
    let decode = &digest.decode;
    let _ = writeln!(
        out,
        "\ndecode: {} scope begins, {} unmatched ends, {} unterminated, {} stack folds, {} tree depth folds, {} tree cap folds",
        decode.cpu_scope_begins,
        decode.unmatched_ends,
        decode.unterminated_scopes,
        decode.stack_overflow_scopes,
        decode.tree_depth_folds,
        decode.tree_node_cap_folds
    );
    out
}

fn findings_text(out: &mut String, findings: &[Finding]) {
    let _ = writeln!(out, "\nfindings ({}):", findings.len());
    if findings.is_empty() {
        let _ = writeln!(out, "  none above the documented thresholds");
    }
    for finding in findings {
        let severity = match finding.severity {
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
        };
        let _ = writeln!(out, "  [{severity}] {}", finding.statement);
        let _ = writeln!(out, "      look: {}", look_text(&finding.look));
    }
}

fn look_text(look: &LookAt) -> String {
    let mut parts = Vec::new();
    if let Some(thread) = &look.thread {
        parts.push(thread.clone());
    }
    if let Some(regime) = look.regime {
        parts.push(format!("regime #{regime}"));
    }
    parts.push(format!("--window {}", look.window));
    if !look.scopes.is_empty() {
        parts.push(format!("scopes: {}", look.scopes.join(", ")));
    }
    parts.join("; ")
}

fn bound_text(bound: &RangeBound) -> String {
    match bound {
        RangeBound::ExplicitCycle { cycle } => format!("explicit cycle {cycle}"),
        RangeBound::Bookmark {
            query,
            message,
            cycle,
        } => format!("bookmark {query:?} -> {message:?} at {cycle}"),
        RangeBound::FirstGameFrameBegin { cycle } => {
            format!("first completed game frame begin {cycle}")
        }
        RangeBound::LastGameFrameEnd { cycle } => format!("last completed game frame end {cycle}"),
        RangeBound::CpuEventExtent { cycle } => format!("CPU event extent {cycle}"),
    }
}

fn reason_text(reason: &WindowReason) -> String {
    match reason {
        WindowReason::RegimeRepresentative {
            regime,
            frame,
            frame_ms,
            regime_median_ms,
        } => format!(
            "regime #{regime} representative frame {frame} ({frame_ms:.1} ms, median {regime_median_ms:.1})"
        ),
        WindowReason::WorstFrame { frame, frame_ms } => {
            format!("worst frame {frame} ({frame_ms:.1} ms)")
        }
        WindowReason::NearP95 {
            frame,
            frame_ms,
            p95_ms,
        } => format!("near-p95 frame {frame} ({frame_ms:.1} ms, p95 {p95_ms:.1})"),
    }
}

fn table_text(out: &mut String, label: &str, table: &TimerTable) {
    let _ = writeln!(
        out,
        "  {label}: {} frames, traced {:.1} ms, waiting {:.1} ms",
        table.frames, table.traced_ms, table.waiting_ms
    );
    let mut rows = table.rows.iter().collect::<Vec<_>>();
    rows.sort_by(|left, right| right.self_ms.total_cmp(&left.self_ms));
    for row in rows.into_iter().take(TEXT_ROWS) {
        match (
            row.self_ms_per_frame,
            row.incl_ms_per_frame,
            row.calls_per_frame,
        ) {
            (Some(self_ms), Some(inclusive_ms), Some(calls)) => {
                let _ = writeln!(
                    out,
                    "    {self_ms:>9.2} self/frame {inclusive_ms:>9.2} incl/frame {calls:>8.1} calls/frame  {}",
                    row.name
                );
            }
            _ => {
                let _ = writeln!(
                    out,
                    "    {:>9.2} self ms {:>9.2} incl ms {:>8} calls  {}",
                    row.self_ms, row.incl_ms, row.calls, row.name
                );
            }
        }
    }
}

fn worker_text(out: &mut String, label: &str, workers: &WorkerUtilisation) {
    let top = workers
        .top_busy_scopes
        .iter()
        .take(3)
        .map(|scope| format!("{} {:.2}", scope.name, scope.cores))
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(
        out,
        "  {label}: busy {:.2} cores, waiting {:.2}, looking for work {:.2}; top: {top}",
        workers.busy_cores, workers.waiting_cores, workers.looking_for_work_cores
    );
}
