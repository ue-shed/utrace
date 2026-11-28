//! `uasset utrace diff`: compare two digests, a baseline and a candidate.
//!
//! Regimes are detected per run and do not line up across runs, so whole
//! analysis ranges are compared. Scopes are matched by thread name plus scope
//! name, never by capture-local ids; per-worker tables are replaced by the
//! all-workers table because work moves between workers. Anything that cannot
//! be matched (threads named by capture-local id, threads on one side only,
//! scopes absent from a bounded table) is reported as not comparable instead
//! of being treated as zero. The comparison itself is the one the regime-shift
//! finding uses.

use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};

use super::compare::{
    MATERIALITY_RULE, NotComparable, RateUnit, RowCoverage, ScopeChange, ScopeMove, ScopeValue,
    Side, SpanComparison, SpanSide, ThreadSide, compare_spans, is_material,
};
use super::model::{
    ALL_WORKERS, DIGEST_SCHEMA, DIGEST_SCHEMA_VERSION, FrameStats, RowEvidence, ThreadNameSource,
    ThreadRole, TimerTable,
};
use super::round_ms;
use super::scopes::ScopeClass;

pub const DIFF_SCHEMA: &str = "utrace-digest-diff";
pub const DIFF_SCHEMA_VERSION: u32 = 1;

const WHOLE_RANGE_NOTE: &str = "regimes are detected per run and do not line up across runs, so whole analysis ranges are compared";
const WORKERS_NOTE: &str =
    "per-worker tables are not matched; workers are compared as one table (all workers)";

#[derive(Deserialize)]
struct Header {
    schema: String,
    schema_version: u32,
}

#[derive(Deserialize)]
struct DigestFile {
    capture: CaptureView,
    range: RangeView,
    frames: FramesView,
    threads: Vec<ThreadView>,
    workers: WorkersView,
}

#[derive(Deserialize)]
struct CaptureView {
    source_fingerprint: String,
    #[serde(default)]
    session: Option<SessionView>,
}

#[derive(Deserialize)]
struct SessionView {
    build_version: String,
    changelist: u32,
}

#[derive(Deserialize)]
struct RangeView {
    duration_ms: f64,
    start: BoundView,
    end: BoundView,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum BoundSource {
    ExplicitCycle,
    Bookmark,
    FirstGameFrameBegin,
    LastGameFrameEnd,
    CpuEventExtent,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct BoundView {
    source: BoundSource,
    #[serde(default)]
    query: Option<String>,
}

impl BoundView {
    /// The rule that chose this bound; bookmark bounds include their query.
    fn rule(&self) -> (BoundSource, Option<&str>) {
        match self.source {
            BoundSource::Bookmark => (self.source, self.query.as_deref()),
            source => (source, None),
        }
    }

    fn kind(&self) -> String {
        match (self.source, &self.query) {
            (BoundSource::Bookmark, Some(query)) => format!("bookmark {query:?}"),
            (BoundSource::ExplicitCycle, _) => "explicit cycle".to_owned(),
            (BoundSource::FirstGameFrameBegin, _) => "first game frame".to_owned(),
            (BoundSource::LastGameFrameEnd, _) => "last game frame".to_owned(),
            (BoundSource::CpuEventExtent, _) => "CPU event extent".to_owned(),
            _ => "unknown bound".to_owned(),
        }
    }
}

#[derive(Deserialize)]
struct FramesView {
    count: usize,
    #[serde(default)]
    stats: Option<FrameStats>,
}

#[derive(Deserialize)]
struct ThreadView {
    thread: String,
    role: ThreadRole,
    name_source: ThreadNameSource,
    range: TimerTable,
}

#[derive(Deserialize)]
struct WorkersView {
    all_workers: WorkerRowsView,
}

#[derive(Deserialize)]
struct WorkerRowsView {
    range: TimerTable,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum DiffError {
    /// The file is not valid JSON or not shaped like a digest.
    Parse {
        side: Side,
        message: String,
    },
    NotADigest {
        side: Side,
        schema: String,
    },
    Version {
        side: Side,
        found: u32,
    },
    /// The two analysis ranges were chosen by different rules.
    RangeKind {
        baseline: String,
        candidate: String,
    },
}

fn side_name(side: Side) -> &'static str {
    match side {
        Side::Baseline => "baseline",
        _ => "candidate",
    }
}

impl fmt::Display for DiffError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { side, message } => {
                write!(formatter, "{} digest: {message}", side_name(*side))
            }
            Self::NotADigest { side, schema } => write!(
                formatter,
                "{} is not a {DIGEST_SCHEMA} document (schema {schema:?})",
                side_name(*side)
            ),
            Self::Version { side, found } => write!(
                formatter,
                "{} digest has schema version {found}; this tool compares version {DIGEST_SCHEMA_VERSION} digests only, so regenerate it with this build",
                side_name(*side)
            ),
            Self::RangeKind {
                baseline,
                candidate,
            } => write!(
                formatter,
                "the digests cover different kinds of range ({baseline} vs {candidate}); digest both runs with the same range flags"
            ),
        }
    }
}

impl std::error::Error for DiffError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum ComparedSpan {
    WholeRange,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DiffSide {
    pub source_fingerprint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    pub frames: usize,
    pub duration_ms: f64,
}

/// Frame-time distributions and the materiality verdict on p99.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FrameTimeChange {
    pub baseline: FrameStats,
    pub candidate: FrameStats,
    pub mean_delta_ms: f64,
    pub p50_delta_ms: f64,
    pub p99_delta_ms: f64,
    pub p99_delta_fraction: f64,
    /// `MATERIALITY_RULE` applied to p99: the contract's verdict.
    pub material: bool,
    /// The same rule applied to the mean and the median. p99 of a short run
    /// is close to its worst frame, so a run can shift without moving it.
    pub mean_material: bool,
    pub p50_material: bool,
    pub rule: &'static str,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DigestDiff {
    pub schema: &'static str,
    pub schema_version: u32,
    pub baseline: DiffSide,
    pub candidate: DiffSide,
    /// The range rule both digests used, e.g. `bookmark "Measuring"`.
    pub range_start: String,
    pub range_end: String,
    pub compared: ComparedSpan,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_time: Option<FrameTimeChange>,
    pub comparison: SpanComparison,
    pub notes: Vec<&'static str>,
}

fn parse(side: Side, bytes: &[u8]) -> Result<DigestFile, DiffError> {
    let error = |error: serde_json::Error| DiffError::Parse {
        side,
        message: error.to_string(),
    };
    let header = serde_json::from_slice::<Header>(bytes).map_err(error)?;
    if header.schema != DIGEST_SCHEMA {
        return Err(DiffError::NotADigest {
            side,
            schema: header.schema,
        });
    }
    if header.schema_version != DIGEST_SCHEMA_VERSION {
        return Err(DiffError::Version {
            side,
            found: header.schema_version,
        });
    }
    serde_json::from_slice(bytes).map_err(error)
}

fn coverage(evidence: RowEvidence) -> RowCoverage {
    match evidence {
        RowEvidence::Exact => RowCoverage::Exhaustive,
        RowEvidence::CompleteAboveThreshold { min_ms, .. } => {
            RowCoverage::AboveThreshold { min_ms }
        }
        _ => RowCoverage::Bounded,
    }
}

fn table_side<'a>(thread: &'a str, role: ThreadRole, table: &'a TimerTable) -> ThreadSide<'a> {
    ThreadSide {
        thread,
        role,
        traced_ms: table.traced_ms,
        waiting_ms: table.waiting_ms,
        looking_for_work_ms: table.looking_for_work_ms,
        coverage: coverage(table.evidence),
        rows: table
            .rows
            .iter()
            .map(|row| ScopeValue {
                name: &row.name,
                class: ScopeClass::classify(&row.name),
                calls: row.calls,
                self_ms: row.self_ms,
            })
            .collect(),
    }
}

fn span_side<'a>(
    side: Side,
    digest: &'a DigestFile,
    not_comparable: &mut Vec<NotComparable>,
) -> SpanSide<'a> {
    let mut threads = Vec::new();
    for thread in &digest.threads {
        if thread.role == ThreadRole::Worker {
            continue;
        }
        if thread.name_source == ThreadNameSource::CaptureLocalId {
            not_comparable.push(NotComparable::UnnamedThread {
                side,
                thread: thread.thread.clone(),
            });
            continue;
        }
        threads.push(table_side(&thread.thread, thread.role, &thread.range));
    }
    let workers = &digest.workers.all_workers.range;
    if !workers.rows.is_empty() || workers.traced_ms > 0.0 {
        threads.push(table_side(ALL_WORKERS, ThreadRole::Worker, workers));
    }
    SpanSide {
        frames: digest.frames.count,
        span_ms: digest.range.duration_ms,
        mean_frame_ms: digest.frames.stats.map(|stats| stats.mean_ms),
        threads,
    }
}

fn diff_side(digest: &DigestFile) -> DiffSide {
    DiffSide {
        source_fingerprint: digest.capture.source_fingerprint.clone(),
        build: digest
            .capture
            .session
            .as_ref()
            .map(|session| format!("{} CL {}", session.build_version, session.changelist)),
        frames: digest.frames.count,
        duration_ms: digest.range.duration_ms,
    }
}

/// Compare a baseline digest with a candidate digest, both as JSON bytes.
pub fn diff_digests(baseline: &[u8], candidate: &[u8]) -> Result<DigestDiff, DiffError> {
    let base = parse(Side::Baseline, baseline)?;
    let cand = parse(Side::Candidate, candidate)?;
    let kinds = |digest: &DigestFile| (digest.range.start.kind(), digest.range.end.kind());
    let (base_kind, cand_kind) = (kinds(&base), kinds(&cand));
    let same_rules = base.range.start.rule() == cand.range.start.rule()
        && base.range.end.rule() == cand.range.end.rule();
    if !same_rules
        || base.range.start.source == BoundSource::Unknown
        || base.range.end.source == BoundSource::Unknown
    {
        return Err(DiffError::RangeKind {
            baseline: format!("{} to {}", base_kind.0, base_kind.1),
            candidate: format!("{} to {}", cand_kind.0, cand_kind.1),
        });
    }
    let mut unnamed = Vec::new();
    let base_side = span_side(Side::Baseline, &base, &mut unnamed);
    let cand_side = span_side(Side::Candidate, &cand, &mut unnamed);
    let mut comparison = compare_spans(&base_side, &cand_side);
    unnamed.append(&mut comparison.not_comparable);
    comparison.not_comparable = unnamed;
    let frame_time = match (base.frames.stats, cand.frames.stats) {
        (Some(baseline), Some(candidate)) => {
            let p99 = candidate.p99_ms - baseline.p99_ms;
            Some(FrameTimeChange {
                baseline,
                candidate,
                mean_delta_ms: round_ms(candidate.mean_ms - baseline.mean_ms),
                p50_delta_ms: round_ms(candidate.p50_ms - baseline.p50_ms),
                p99_delta_ms: round_ms(p99),
                p99_delta_fraction: if baseline.p99_ms > 0.0 {
                    round_ms(p99 / baseline.p99_ms)
                } else {
                    0.0
                },
                material: is_material(baseline.p99_ms, candidate.p99_ms),
                mean_material: is_material(baseline.mean_ms, candidate.mean_ms),
                p50_material: is_material(baseline.p50_ms, candidate.p50_ms),
                rule: MATERIALITY_RULE,
            })
        }
        _ => None,
    };
    Ok(DigestDiff {
        schema: DIFF_SCHEMA,
        schema_version: DIFF_SCHEMA_VERSION,
        baseline: diff_side(&base),
        candidate: diff_side(&cand),
        range_start: base_kind.0,
        range_end: base_kind.1,
        compared: ComparedSpan::WholeRange,
        frame_time,
        comparison,
        notes: vec![WHOLE_RANGE_NOTE, WORKERS_NOTE],
    })
}

/// Rows shown per list in the text output; JSON keeps everything computed.
const TEXT_OTHER_THREADS: usize = 4;

fn change_text(change: ScopeChange) -> &'static str {
    match change {
        ScopeChange::New => "new",
        ScopeChange::Vanished => "vanished",
        ScopeChange::Gained => "gained",
        ScopeChange::Lost => "lost",
        ScopeChange::CallsMultiplied => "calls multiplied",
        ScopeChange::CallsCollapsed => "calls collapsed",
    }
}

fn rate_text(scope: &ScopeMove, unit: &str) -> String {
    let side = |rate: Option<super::compare::ScopeRate>| {
        rate.map_or_else(|| "-".to_owned(), |rate| format!("{:.2}", rate.self_ms))
    };
    let calls = |rate: Option<super::compare::ScopeRate>| match rate {
        None => "0".to_owned(),
        Some(rate) if rate.calls < 1.0 => format!("{:.3}", rate.calls),
        Some(rate) => format!("{:.1}", rate.calls),
    };
    let mut text = format!(
        "self {} -> {} {unit}, calls {} -> {}",
        side(scope.baseline),
        side(scope.candidate),
        calls(scope.baseline),
        calls(scope.candidate)
    );
    if let Some(ratio) = scope.calls_ratio {
        let _ = write!(text, " (x{ratio:.2})");
    }
    if let Some(below) = scope.absent_below_ms {
        let _ = write!(text, " (absent side < {below:.3})");
    }
    text
}

/// Text rendering of one comparison, shared by the diff and digest text.
pub(super) fn comparison_text(out: &mut String, comparison: &SpanComparison, indent: &str) {
    let unit = match comparison.unit {
        RateUnit::PerFrame => "ms/frame",
        _ => "ms/s",
    };
    if let Some(bounding) = &comparison.bounding_thread {
        let _ = writeln!(
            out,
            "{indent}bounding thread: {} (busy {:.0}% of the {} span)",
            bounding.thread,
            bounding.busy_share * 100.0,
            side_name(bounding.side)
        );
    }
    if let Some(attribution) = &comparison.attribution {
        let _ = writeln!(
            out,
            "{indent}mean frame time {:+.2} {unit} on {}, attributed:",
            attribution.frame_change_ms, attribution.thread
        );
        for scope in &attribution.scopes {
            let _ = writeln!(
                out,
                "{indent}  {:>+9.2}  {} [{}] {}",
                scope.self_delta_ms,
                scope.scope,
                change_text(scope.change),
                rate_text(scope, unit)
            );
        }
        for (value, label) in [
            (attribution.other_scopes_ms, "other scopes"),
            (attribution.untraced_ms, "untraced time"),
            (attribution.span_edge_ms, "span edges outside whole frames"),
        ] {
            let _ = writeln!(out, "{indent}  {value:>+9.2}  ({label})");
        }
    }
    let shown = comparison.other_threads.len().min(TEXT_OTHER_THREADS);
    if shown > 0 {
        let _ = writeln!(out, "{indent}other threads:");
    }
    for thread in comparison.other_threads.iter().take(shown) {
        let moves = thread
            .moves
            .iter()
            .map(|scope| {
                format!(
                    "{} {:+.2} [{}]",
                    scope.scope,
                    scope.self_delta_ms,
                    change_text(scope.change)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "{indent}  {}: {moves}", thread.thread);
    }
    if comparison.other_threads.len() > shown {
        let _ = writeln!(
            out,
            "{indent}  ... {} more threads in JSON",
            comparison.other_threads.len() - shown
        );
    }
    if !comparison.call_changes.is_empty() {
        let _ = writeln!(out, "{indent}call-count changes (self time not material):");
        for scope in &comparison.call_changes {
            let _ = writeln!(
                out,
                "{indent}  {} on {}: {}",
                scope.scope,
                scope.thread,
                rate_text(scope, unit)
            );
        }
    }
    if !comparison.not_comparable.is_empty() {
        let _ = writeln!(out, "{indent}not comparable:");
    }
    // Bounded tables are summarised on one line; JSON lists each.
    let mut bounded = Vec::new();
    let mut bounded_scopes = 0;
    for item in &comparison.not_comparable {
        if let NotComparable::BoundedTable { thread, scopes, .. } = item {
            if !bounded.contains(&thread.as_str()) {
                bounded.push(thread.as_str());
            }
            bounded_scopes += scopes;
        }
    }
    if !bounded.is_empty() {
        let _ = writeln!(
            out,
            "{indent}  {bounded_scopes} scopes on {} are absent from one side's top-N table, so their change stays in the remainder; digest with --rows complete",
            bounded.join(", ")
        );
    }
    {
        for item in &comparison.not_comparable {
            let text = match item {
                NotComparable::UnnamedThread { side, thread } => format!(
                    "{thread} ({}) has no ThreadInfo name and cannot be matched",
                    side_name(*side)
                ),
                NotComparable::ThreadMissing { missing_on, thread } => {
                    format!("{thread} is missing on the {} side", side_name(*missing_on))
                }
                NotComparable::BoundedTable { .. } => continue,
                NotComparable::NoFrames { side } => format!(
                    "the {} side has no whole frames; values are per second",
                    side_name(*side)
                ),
            };
            let _ = writeln!(out, "{indent}  {text}");
        }
    }
}

#[must_use]
pub fn render_diff_text(diff: &DigestDiff) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "UTrace digest diff ({DIFF_SCHEMA} v{DIFF_SCHEMA_VERSION})"
    );
    for (label, side) in [
        ("baseline ", &diff.baseline),
        ("candidate", &diff.candidate),
    ] {
        let _ = writeln!(
            out,
            "{label}: {}{}, {} frames, {:.1} s",
            side.source_fingerprint,
            side.build
                .as_ref()
                .map_or_else(String::new, |build| format!(" ({build})")),
            side.frames,
            side.duration_ms / 1_000.0
        );
    }
    let _ = writeln!(
        out,
        "range: {} to {} in both; {WHOLE_RANGE_NOTE}",
        diff.range_start, diff.range_end
    );
    match &diff.frame_time {
        Some(frame) => {
            let _ = writeln!(
                out,
                "\nframe time: mean {:.1} -> {:.1} ms ({:+.1}), p50 {:.1} -> {:.1} ({:+.1}), p99 {:.1} -> {:.1} ({:+.1}, {:+.1}%)",
                frame.baseline.mean_ms,
                frame.candidate.mean_ms,
                frame.mean_delta_ms,
                frame.baseline.p50_ms,
                frame.candidate.p50_ms,
                frame.p50_delta_ms,
                frame.baseline.p99_ms,
                frame.candidate.p99_ms,
                frame.p99_delta_ms,
                frame.p99_delta_fraction * 100.0
            );
            let also = match (frame.mean_material, frame.p50_material) {
                (true, true) => "; mean and p50 moved materially",
                (true, false) => "; mean moved materially",
                (false, true) => "; p50 moved materially",
                (false, false) => "",
            };
            let _ = writeln!(
                out,
                "verdict: {}{also} ({})",
                if frame.material {
                    "p99 moved materially"
                } else {
                    "no material p99 change"
                },
                frame.rule
            );
        }
        None => {
            let _ = writeln!(
                out,
                "\nframe time: not available (a digest has no whole frames)"
            );
        }
    }
    out.push('\n');
    comparison_text(&mut out, &diff.comparison, "");
    let _ = writeln!(out, "\nnote: {WORKERS_NOTE}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn table(rows: &[(&str, u64, f64)], evidence: Value, frames: usize) -> Value {
        let traced = rows.iter().map(|row| row.2).sum::<f64>();
        let waiting = rows
            .iter()
            .filter(|row| ScopeClass::classify(row.0) == ScopeClass::Waiting)
            .map(|row| row.2)
            .sum::<f64>();
        json!({
            "frames": frames,
            "calls": rows.iter().map(|row| row.1).sum::<u64>(),
            "traced_ms": traced,
            "busy_ms": traced - waiting,
            "waiting_ms": waiting,
            "looking_for_work_ms": 0.0,
            "evidence": evidence,
            "rows": rows.iter().map(|(name, calls, self_ms)| json!({
                "name": name, "calls": calls, "incl_ms": self_ms, "self_ms": self_ms
            })).collect::<Vec<_>>(),
        })
    }

    fn digest(frame_ms: f64, game_rows: &[(&str, u64, f64)], version: u32) -> Vec<u8> {
        let frames = 10;
        let exact = json!({"grade": "exact"});
        let value = json!({
            "schema": "utrace-digest",
            "schema_version": version,
            "capture": {"source_fingerprint": "fnv1a64:0", "source_bytes": 1},
            "range": {
                "start_cycle": 0, "end_cycle": 1, "duration_ms": frame_ms * frames as f64,
                "start": {"source": "bookmark", "query": "Measuring", "message": "x", "cycle": 0},
                "end": {"source": "bookmark", "query": "Results", "message": "y", "cycle": 1},
            },
            "frames": {
                "count": frames,
                "stats": {"count": frames, "mean_ms": frame_ms, "min_ms": frame_ms,
                          "p50_ms": frame_ms, "p95_ms": frame_ms, "p99_ms": frame_ms,
                          "max_ms": frame_ms},
            },
            "threads": [
                {"thread": "GameThread", "role": "game", "name_source": "thread_info",
                 "range": table(game_rows, exact.clone(), frames)},
                {"thread": "thread 7", "role": "other", "name_source": "capture_local_id",
                 "range": table(&[("X", 1, 1.0)], exact.clone(), frames)},
                {"thread": "Foreground Worker #0", "role": "worker", "name_source": "thread_info",
                 "range": table(&[("Job", 1, 1.0)], exact.clone(), frames)},
            ],
            "workers": {"all_workers": {"thread": "all workers",
                "range": table(&[("Job", 10, 50.0)], exact, frames)}},
        });
        serde_json::to_vec(&value).unwrap()
    }

    #[test]
    fn a_digest_against_itself_moves_nothing() {
        let bytes = digest(100.0, &[("Tick", 10, 600.0), ("Physics", 50, 400.0)], 2);
        let diff = diff_digests(&bytes, &bytes).unwrap();
        let frame = diff.frame_time.as_ref().unwrap();
        assert!(!frame.material && !frame.mean_material && !frame.p50_material);
        assert_eq!(frame.p99_delta_ms, 0.0);
        let attribution = diff.comparison.attribution.as_ref().unwrap();
        assert!(attribution.scopes.is_empty());
        assert_eq!(attribution.frame_change_ms, 0.0);
        assert!(diff.comparison.other_threads.is_empty());
        assert!(diff.comparison.call_changes.is_empty());
        // Only the unnamed thread is reported, once per side.
        assert_eq!(diff.comparison.not_comparable.len(), 2);
        assert!(diff.comparison.not_comparable.iter().all(|item| matches!(
            item,
            NotComparable::UnnamedThread { thread, .. } if thread == "thread 7"
        )));
        let text = render_diff_text(&diff);
        assert!(text.contains("verdict: no material p99 change ("), "{text}");
    }

    #[test]
    fn regressions_are_attributed_by_thread_and_scope_name() {
        let base = digest(100.0, &[("Tick", 10, 600.0), ("Physics", 50, 400.0)], 2);
        let cand = digest(
            130.0,
            &[
                ("Tick", 10, 600.0),
                ("Physics", 50, 500.0),
                ("Broadcast", 400, 200.0),
            ],
            2,
        );
        let diff = diff_digests(&base, &cand).unwrap();
        let frame = diff.frame_time.as_ref().unwrap();
        assert!(frame.material && frame.mean_material && frame.p50_material);
        assert_eq!(frame.p99_delta_ms, 30.0);
        let attribution = diff.comparison.attribution.as_ref().unwrap();
        assert_eq!(attribution.thread, "GameThread");
        let scopes = attribution
            .scopes
            .iter()
            .map(|scope| (scope.scope.as_str(), scope.change))
            .collect::<Vec<_>>();
        assert_eq!(
            scopes,
            vec![
                ("Broadcast", ScopeChange::New),
                ("Physics", ScopeChange::Gained)
            ]
        );
        let total = attribution.listed_ms
            + attribution.other_scopes_ms
            + attribution.untraced_ms
            + attribution.span_edge_ms;
        assert!((total - attribution.frame_change_ms).abs() < 0.005);
        assert_eq!(attribution.frame_change_ms, 30.0);
        // Per-worker rows are never matched; the all-workers table is.
        assert!(
            diff.comparison
                .other_threads
                .iter()
                .all(|thread| thread.thread != "Foreground Worker #0")
        );
    }

    #[test]
    fn incompatible_digests_are_refused() {
        let current = digest(100.0, &[("Tick", 10, 1000.0)], 2);
        let old = digest(100.0, &[("Tick", 10, 1000.0)], 1);
        assert!(matches!(
            diff_digests(&old, &current),
            Err(DiffError::Version {
                side: Side::Baseline,
                found: 1
            })
        ));
        assert!(matches!(
            diff_digests(
                &current,
                b"{\"schema\":\"utrace-run-bundle\",\"schema_version\":1}"
            ),
            Err(DiffError::NotADigest {
                side: Side::Candidate,
                ..
            })
        ));
        assert!(matches!(
            diff_digests(&current, b"not json"),
            Err(DiffError::Parse { .. })
        ));
        let mut other_range: Value = serde_json::from_slice(&current).unwrap();
        other_range["range"]["start"] = json!({"source": "first_game_frame_begin", "cycle": 0});
        let other_range = serde_json::to_vec(&other_range).unwrap();
        let error = diff_digests(&current, &other_range).unwrap_err();
        assert!(matches!(error, DiffError::RangeKind { .. }));
        assert!(
            error.to_string().contains("bookmark \"Measuring\""),
            "{error}"
        );
        // A different bookmark query is a different range rule too.
        let mut other_query: Value = serde_json::from_slice(&current).unwrap();
        other_query["range"]["end"]["query"] = json!("Done");
        let other_query = serde_json::to_vec(&other_query).unwrap();
        assert!(matches!(
            diff_digests(&current, &other_query),
            Err(DiffError::RangeKind { .. })
        ));
    }

    #[test]
    fn bounded_tables_are_reported_not_zeroed() {
        let mut base: Value =
            serde_json::from_slice(&digest(100.0, &[("Tick", 10, 1000.0)], 2)).unwrap();
        base["threads"][0]["range"]["evidence"] =
            json!({"grade": "bounded_top_n", "emitted": 1, "total": 5});
        let base = serde_json::to_vec(&base).unwrap();
        let cand = digest(110.0, &[("Tick", 10, 1000.0), ("Hidden", 10, 100.0)], 2);
        let diff = diff_digests(&base, &cand).unwrap();
        let attribution = diff.comparison.attribution.as_ref().unwrap();
        assert!(attribution.scopes.is_empty());
        assert_eq!(attribution.other_scopes_ms, 10.0);
        assert!(
            diff.comparison
                .not_comparable
                .contains(&NotComparable::BoundedTable {
                    bounded_on: Side::Baseline,
                    thread: "GameThread".to_owned(),
                    scopes: 1
                })
        );
    }
}
