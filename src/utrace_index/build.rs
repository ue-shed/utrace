//! Build an index from a trace: one decode pass, a parallel analysis walk,
//! then a streaming write.

use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use super::IndexError;
use super::elision;
use super::format::{
    BlobRef, Codec, DirectoryEntry, FORMAT_VERSION, LevelEntry, MAX_BLOB_RAW_BYTES,
    MAX_CYCLE_QUANTUM, MAX_KEPT_WINDOWS, MAX_MANIFEST_BYTES, MAX_SECTION_RAW_BYTES, Manifest,
    PutLe, SAMPLE_WINDOW_BYTES, SAMPLE_WINDOWS, ScopeElision, SectionEntry, SectionKind,
    SourceRecord, ThreadEntry, checksum, compress, encode_directory_entry, encode_header,
    encode_manifest_region, encode_trailer, try_compress,
};
use super::gpu::{GPU_PAGE_ROWS, GpuRetention, encode_gpu_page};
use super::model::CycleRange;
use super::parallel;
use super::source::{FileSource, RangeSource};
use crate::utrace::{
    CpuMonotonicTimelineIndex, DashboardOptions, GpuTimelineMemoryIndex, LogVerbosity,
    ProgressiveDashboardSession, SourceFingerprint, SourceIdentity, TraceDashboard, TraceInventory,
};
use crate::utrace_digest::{
    DigestOptions, DigestTransport, TimestampedAnnotations, TraceDigest, digest_from_parts,
    timestamped_annotations,
};
use crate::utrace_monotonic_timeline::persist::{
    ElidedScopes, ElisionSummary, PAGE_FORMAT_VERSION, Reduction, Resolver, ScopeVisitor,
    UNRESOLVED_SPEC, WalkFrame, WindowEntries, elision_summaries, encode_page_body,
    for_each_page_timer, page_facts, prepare_pages, reduce_pages, timer_tag, walk_thread,
};
use crate::utrace_monotonic_timeline::{CpuTimerRef, Page};
pub(crate) use crate::utrace_monotonic_timeline::{
    apply_zigzag_delta as unzigzag, zigzag_delta as zigzag,
};
use crate::utrace_progress::ProgressiveFrameTiming;

const READ_CHUNK_BYTES: usize = 1024 * 1024;
/// Longest instances kept per spec for whole-trace answers.
pub(crate) const TOP_INSTANCES: usize = 32;
/// Rows per overview chunk.
const LEVEL_CHUNK_ROWS: usize = 1_024;
/// Target raw size of one metadata block.
const METADATA_BLOCK_BYTES: usize = 32 * 1024;
/// Overview level `k` (from 1) targets `total / LEVEL_BASE / LEVEL_RATIO^(k-1)`
/// intervals; levels stop below `MIN_LEVEL_ROWS`.
const LEVEL_BASE: u64 = 256;
const LEVEL_RATIO: u64 = 16;
const MIN_LEVEL_ROWS: u64 = 64;
/// Scope records per block, with early splits for large row lists.
pub(crate) const SCOPE_BLOCK_SIZE: usize = 64;
const SCOPE_BLOCK_BYTES: usize = 128 * 1024;
/// Pages compressed together before writing, bounding build memory.
const PAGE_BATCH: usize = 512;

/// Which cycle ranges retain timeline detail.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum WindowSelection {
    #[default]
    All,
    Explicit(Vec<CycleRange>),
    AutoDigest,
}

/// Opt-in lossy reduction of stored CPU scope detail. Durations are in
/// nanoseconds and converted to cycles with the trace's cycle frequency.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DetailReduction {
    /// Drop scopes that ended and lasted less than this (`--min-scope-us`).
    pub min_scope_ns: Option<NonZeroU64>,
    /// Store CPU cycles at this resolution (`--time-resolution-us`).
    pub time_resolution_ns: Option<NonZeroU64>,
}

impl DetailReduction {
    #[must_use]
    pub fn is_exact(&self) -> bool {
        self.min_scope_ns.is_none() && self.time_resolution_ns.is_none()
    }

    /// Cycles for a cycle frequency, rounded to nearest. A resolution of at
    /// most one cycle is exact; a minimum of zero cycles drops nothing.
    pub(crate) fn reduction(
        &self,
        cycle_frequency: Option<u64>,
    ) -> Result<Option<Reduction>, IndexError> {
        if self.is_exact() {
            return Ok(None);
        }
        let frequency = cycle_frequency.filter(|&frequency| frequency > 0).ok_or_else(|| {
            IndexError::InvalidQuery(
                "--min-scope-us and --time-resolution-us need a trace that records its cycle frequency"
                    .into(),
            )
        })?;
        let cycles = |ns: NonZeroU64| {
            let cycles =
                (u128::from(ns.get()) * u128::from(frequency) + 500_000_000) / 1_000_000_000;
            u64::try_from(cycles).unwrap_or(u64::MAX)
        };
        let quantum = self.time_resolution_ns.map_or(1, cycles).max(1);
        if quantum > MAX_CYCLE_QUANTUM {
            return Err(IndexError::InvalidQuery(format!(
                "--time-resolution-us is {quantum} cycles at this trace's clock; the limit is {MAX_CYCLE_QUANTUM}"
            )));
        }
        let reduction = Reduction {
            min_cycles: self.min_scope_ns.map(cycles).and_then(NonZeroU64::new),
            quantum: NonZeroU64::new(quantum).unwrap_or(NonZeroU64::MIN),
        };
        Ok((!reduction.is_exact()).then_some(reduction))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildOptions {
    /// Codec for pages and sections when compression makes them smaller.
    pub codec: Codec,
    /// In-memory timeline pages (8,192 entries each) merged per stored page.
    pub page_merge: usize,
    /// Specs with at most this many instances store every instance.
    pub scope_row_cap: u32,
    /// Compute and embed the digest (a second CPU pass during the build).
    pub embed_digest: bool,
    /// Embed the dashboard JSON for the capture panels.
    pub embed_dashboard: bool,
    /// Keep the dashboard shape but leave the three CPU summary arrays empty.
    pub slim_dashboard: bool,
    /// Windows that retain timeline detail.
    pub windows: WindowSelection,
    /// Store the tables used by scope instance and butterfly queries.
    pub embed_scopes: bool,
    /// Lossy reduction of CPU scope detail; exact by default.
    pub detail: DetailReduction,
    /// Optional cap on total decoded per-thread stream bytes (`None` = unlimited).
    pub max_decoded_bytes: Option<u64>,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            codec: Codec::Deflate,
            page_merge: 1,
            scope_row_cap: 0,
            embed_digest: true,
            embed_dashboard: true,
            slim_dashboard: false,
            windows: WindowSelection::All,
            embed_scopes: true,
            detail: DetailReduction::default(),
            max_decoded_bytes: None,
        }
    }
}

/// Stored and raw bytes of one part of an index.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SectionSize {
    pub name: String,
    pub stored_bytes: u64,
    pub raw_bytes: u64,
    pub items: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BuildReport {
    pub index_path: String,
    pub source_bytes: u64,
    pub index_bytes: u64,
    pub compressed: bool,
    pub page_merge: u32,
    pub thread_count: u64,
    pub page_count: u64,
    pub begin_count: u64,
    pub completed_scope_count: u64,
    pub dashboard_interval_count: u64,
    pub frame_count: u64,
    pub bookmark_count: u64,
    pub log_message_count: u64,
    pub gpu_interval_count: u64,
    pub scope_count: u64,
    pub scopes_with_rows: u64,
    pub instance_rows: u64,
    /// Annotations beyond the collector's retention caps.
    pub bookmarks_dropped: u64,
    pub log_messages_dropped: u64,
    /// Lossy builds with a minimum scope duration: scopes not stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elided_scope_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unterminated_scopes_dropped: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest_error: Option<String>,
    pub sizes: Vec<SectionSize>,
    pub decode_ms: f64,
    pub finish_ms: f64,
    pub analyze_ms: f64,
    pub write_ms: f64,
}

/// `<trace>.utidx` next to the trace.
#[must_use]
pub fn default_index_path(trace: &Path) -> PathBuf {
    let mut name = trace.as_os_str().to_owned();
    name.push(".utidx");
    PathBuf::from(name)
}

/// Everything one decode pass produces for the writer.
pub(crate) struct Decoded {
    pub(crate) source: SourceRecord,
    pub(crate) dashboard: TraceDashboard,
    pub(crate) inventory: TraceInventory,
    pub(crate) timeline: CpuMonotonicTimelineIndex,
    pub(crate) gpu: GpuTimelineMemoryIndex,
    pub(crate) annotations: TimestampedAnnotations,
    pub(crate) digest: Result<TraceDigest, String>,
    pub(crate) decode_ms: f64,
    pub(crate) finish_ms: f64,
}

fn push_trace_file(
    path: &Path,
    session: &mut ProgressiveDashboardSession,
) -> Result<(), IndexError> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(());
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Ok(mmap) = crate::utrace_streams::map_file_readonly(&file) {
            for chunk in mmap.chunks(READ_CHUNK_BYTES) {
                session.push_chunk(chunk)?;
            }
            return Ok(());
        }
    }
    let mut file = file;
    let mut buffer = vec![0_u8; READ_CHUNK_BYTES];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        session.push_chunk(&buffer[..count])?;
    }
    Ok(())
}

fn native_stream_config(
    max_decoded_bytes: Option<u64>,
) -> crate::utrace_streams::StreamDecodeConfig {
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::utrace_streams::StreamDecodeConfig::temp_files(max_decoded_bytes)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = max_decoded_bytes;
        crate::utrace_streams::StreamDecodeConfig::memory()
    }
}

/// Decode a trace file once: stream it through a progressive session with
/// the exact CPU timeline. Annotations and the digest are computed from the
/// decoded streams on a second thread while the dashboard pass runs.
pub(crate) fn decode_trace(path: &Path, embed_digest: bool) -> Result<Decoded, IndexError> {
    decode_trace_with_options(path, embed_digest, None, Vec::new())
}

pub(crate) fn decode_trace_with_options(
    path: &Path,
    embed_digest: bool,
    max_decoded_bytes: Option<u64>,
    kept_windows: Vec<(u64, u64)>,
) -> Result<Decoded, IndexError> {
    let started = Instant::now();
    let sample_hash = sample_hash(&FileSource::open(path)?)?;
    let stream_config = native_stream_config(max_decoded_bytes);
    #[cfg(feature = "utrace-parallel")]
    let mut session = ProgressiveDashboardSession::new_with_parallel_cpu_timeline_windows(
        DashboardOptions::default(),
        kept_windows,
    )
    .with_stream_config(stream_config);
    #[cfg(not(feature = "utrace-parallel"))]
    let mut session = ProgressiveDashboardSession::new_with_eager_cpu_timeline_windows(
        DashboardOptions::default(),
        kept_windows,
    )
    .with_stream_config(stream_config);
    push_trace_file(path, &mut session)?;
    let decode_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let started = Instant::now();
    let (dashboard, inventory, timeline, gpu, (annotations, digest)) = session
        .finish_for_trace_index(|header, decoded, frame_timing, source_identity| {
            // The digest and the annotation pass each read the streams; run
            // them side by side, next to the dashboard pass.
            std::thread::scope(|scope| {
                let digest = scope.spawn(|| {
                    if !embed_digest {
                        return Err("not requested (--no-digest)".to_owned());
                    }
                    digest_from_parts(
                        &DigestTransport {
                            header,
                            decoded,
                            frame_timing,
                            source_identity,
                        },
                        &DigestOptions::default(),
                    )
                    .map_err(|error| error.to_string())
                });
                let annotations = timestamped_annotations(header, decoded);
                let digest = digest
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                (annotations, digest)
            })
        })?;
    let finish_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let info = timeline.info();
    Ok(Decoded {
        source: SourceRecord {
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            bytes: info.source_bytes,
            fingerprint: info.source_fingerprint,
            sample_hash,
        },
        dashboard,
        inventory,
        timeline,
        gpu,
        annotations: annotations?,
        digest,
        decode_ms,
        finish_ms,
    })
}

fn is_bookmarks_only(options: &BuildOptions) -> bool {
    !options.embed_dashboard
        && !options.embed_digest
        && !options.embed_scopes
        && matches!(
            &options.windows,
            WindowSelection::Explicit(windows)
                if !windows.is_empty() && windows.iter().all(|w| w.end_cycle <= 1)
        )
}

fn build_bookmarks_only_index(
    trace: &Path,
    output: &Path,
    options: BuildOptions,
) -> Result<BuildReport, IndexError> {
    let started = Instant::now();
    let sample_hash = sample_hash(&FileSource::open(trace)?)?;
    let stream_config = native_stream_config(options.max_decoded_bytes);
    let mut session = ProgressiveDashboardSession::new_bookmarks_only(stream_config);
    push_trace_file(trace, &mut session)?;
    let decode_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let started = Instant::now();
    let result = session.finish_bookmarks_only()?;
    let timeline = crate::utrace_monotonic_timeline::CpuMonotonicTimelineBuilder::new()
        .finish(result.source_identity, result.cycle_frequency);
    let finish_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let source = SourceRecord {
        name: trace
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        bytes: result.source_identity.source_bytes,
        fingerprint: result.source_identity.fingerprint,
        sample_hash,
    };
    let digest_err: Result<TraceDigest, String> = Err("not requested (--no-digest)".to_owned());
    let input = WriteInput {
        source: &source,
        timeline: &timeline,
        thread_names: result
            .thread_info
            .iter()
            .map(|thread| (thread.thread_id, thread.name.as_str()))
            .collect(),
        frames: result.frame_timing.frames.as_slice(),
        annotations: &result.annotations,
        dashboard_interval_count: 0,
        gpu: None,
        digest: Some(&digest_err),
        dashboard: None,
        inventory: Some(&result.inventory),
    };
    let mut report = write_index_file(&input, options, output)?;
    report.decode_ms = decode_ms;
    report.finish_ms = finish_ms;
    Ok(report)
}

/// Build `output` from the trace at `trace`. The index is written to a
/// temporary file next to `output` and renamed into place.
pub fn build_index(
    trace: &Path,
    output: &Path,
    options: BuildOptions,
) -> Result<BuildReport, IndexError> {
    if options.windows == WindowSelection::AutoDigest && !options.embed_digest {
        return Err(IndexError::InvalidQuery(
            "--auto-windows requires a digest; remove --no-digest".into(),
        ));
    }
    if is_bookmarks_only(&options) {
        return build_bookmarks_only_index(trace, output, options);
    }
    let cull_windows = match &options.windows {
        WindowSelection::Explicit(_) => {
            let mut merged = kept_windows(&options, None)?;
            merged
                .drain(..)
                .map(|range| (range.start_cycle, range.end_cycle))
                .collect()
        }
        _ => Vec::new(),
    };
    let decoded = decode_trace_with_options(
        trace,
        options.embed_digest,
        options.max_decoded_bytes,
        cull_windows,
    )?;
    let mut report = write_index_file(&decoded.write_input(), options, output)?;
    report.decode_ms = decoded.decode_ms;
    report.finish_ms = decoded.finish_ms;
    Ok(report)
}

/// Write an index to a temporary file and rename it into place.
pub(crate) fn write_index_file(
    input: &WriteInput<'_>,
    options: BuildOptions,
    output: &Path,
) -> Result<BuildReport, IndexError> {
    let started = Instant::now();
    let mut temporary = output.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    let file = File::create(&temporary)?;
    let written = write_index(input, options, BufWriter::new(file));
    let mut report = match written {
        Ok(report) => report,
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
    };
    if let Err(error) = std::fs::rename(&temporary, output) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    report.index_path = output.to_string_lossy().into_owned();
    report.write_ms = started.elapsed().as_secs_f64() * 1_000.0 - report.analyze_ms;
    Ok(report)
}

/// Everything the writer serializes. Optional parts are absent in tests that
/// build an index from a synthetic timeline.
pub(crate) struct WriteInput<'a> {
    pub(crate) source: &'a SourceRecord,
    pub(crate) timeline: &'a CpuMonotonicTimelineIndex,
    pub(crate) thread_names: FxHashMap<u32, &'a str>,
    pub(crate) frames: &'a [ProgressiveFrameTiming],
    pub(crate) annotations: &'a TimestampedAnnotations,
    pub(crate) dashboard_interval_count: u64,
    pub(crate) gpu: Option<&'a GpuTimelineMemoryIndex>,
    pub(crate) digest: Option<&'a Result<TraceDigest, String>>,
    pub(crate) dashboard: Option<&'a TraceDashboard>,
    pub(crate) inventory: Option<&'a TraceInventory>,
}

impl Decoded {
    pub(crate) fn write_input(&self) -> WriteInput<'_> {
        WriteInput {
            source: &self.source,
            timeline: &self.timeline,
            thread_names: self
                .dashboard
                .thread_info
                .iter()
                .map(|thread| (thread.thread_id, thread.name.as_str()))
                .collect(),
            frames: self
                .dashboard
                .frame_timing
                .as_ref()
                .map_or(&[], |timing| timing.frames.as_slice()),
            annotations: &self.annotations,
            dashboard_interval_count: self.dashboard.cpu.batches.intervals,
            gpu: Some(&self.gpu),
            digest: Some(&self.digest),
            dashboard: Some(&self.dashboard),
            inventory: Some(&self.inventory),
        }
    }
}

fn kept_windows(
    options: &BuildOptions,
    digest: Option<&Result<TraceDigest, String>>,
) -> Result<Vec<CycleRange>, IndexError> {
    let mut windows = match &options.windows {
        WindowSelection::All => return Ok(Vec::new()),
        WindowSelection::Explicit(windows) => windows.clone(),
        WindowSelection::AutoDigest => {
            if !options.embed_digest {
                return Err(IndexError::InvalidQuery(
                    "--auto-windows requires a digest; remove --no-digest".into(),
                ));
            }
            let digest = digest
                .ok_or_else(|| IndexError::InvalidQuery("no digest for --auto-windows".into()))?
                .as_ref()
                .map_err(|error| {
                    IndexError::InvalidQuery(format!("cannot select digest windows: {error}"))
                })?;
            digest
                .windows
                .iter()
                .map(|row| CycleRange::new(row.start_cycle, row.end_cycle))
                .collect()
        }
    };
    if windows.is_empty() {
        return Err(IndexError::InvalidQuery(match options.windows {
            WindowSelection::AutoDigest => "the digest selected no windows".into(),
            _ => "at least one window is required".into(),
        }));
    }
    windows.sort_unstable_by_key(|range| (range.start_cycle, range.end_cycle));
    let mut merged: Vec<CycleRange> = Vec::new();
    for window in windows {
        if window.start_cycle >= window.end_cycle {
            return Err(IndexError::InvalidQuery(
                "window start must precede its end".into(),
            ));
        }
        if let Some(last) = merged.last_mut()
            && window.start_cycle <= last.end_cycle
        {
            last.end_cycle = last.end_cycle.max(window.end_cycle);
        } else {
            if merged.len() >= MAX_KEPT_WINDOWS as usize {
                return Err(IndexError::ResourceLimit("too many kept windows".into()));
            }
            merged.push(window);
        }
    }
    Ok(merged)
}

struct Positioned<W> {
    inner: W,
    position: u64,
}

impl<W: Write> Positioned<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.inner.write_all(bytes)?;
        self.position += bytes.len() as u64;
        Ok(())
    }

    fn section(
        &mut self,
        kind: SectionKind,
        stored: &[u8],
        raw_len: usize,
        item_count: u64,
        codec: Codec,
    ) -> Result<SectionEntry, IndexError> {
        if raw_len as u64 > MAX_SECTION_RAW_BYTES {
            return Err(IndexError::ResourceLimit(format!(
                "{kind:?} exceeds the section size limit"
            )));
        }
        let entry = SectionEntry {
            kind,
            codec: if stored.len() < raw_len {
                codec
            } else {
                Codec::Raw
            },
            offset: self.position,
            stored_len: stored.len() as u64,
            raw_len: raw_len as u64,
            item_count,
            checksum: checksum(stored),
        };
        self.write(stored)?;
        Ok(entry)
    }

    /// Write one independently addressed blob of a region.
    fn blob(&mut self, stored: &[u8], raw_len: usize) -> Result<BlobRef, IndexError> {
        if raw_len > MAX_BLOB_RAW_BYTES as usize || stored.len() > raw_len {
            return Err(IndexError::ResourceLimit(
                "index blob exceeds the size limit".into(),
            ));
        }
        let blob = BlobRef {
            offset: self.position,
            stored_len: stored.len() as u32,
            raw_len: raw_len as u32,
            checksum: checksum(stored),
        };
        self.write(stored)?;
        Ok(blob)
    }

    /// Close a region opened at `start`. Regions are stored raw as a whole;
    /// their blobs carry their own codec and checksum.
    fn region(&self, kind: SectionKind, start: u64, items: u64) -> SectionEntry {
        SectionEntry {
            kind,
            codec: Codec::Raw,
            offset: start,
            stored_len: self.position - start,
            raw_len: self.position - start,
            item_count: items,
            checksum: 0,
        }
    }
}

/// Instance facts gathered by the analysis walk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct InstanceFacts {
    pub(crate) thread_id: u16,
    pub(crate) begin: u64,
    pub(crate) end: u64,
    pub(crate) depth: u32,
    /// Spec of the enclosing scope; `None` at the thread root.
    pub(crate) parent: Option<u32>,
    /// Direct children time, unclipped.
    pub(crate) children: u64,
    pub(crate) has_children: bool,
    pub(crate) terminated: bool,
}

impl InstanceFacts {
    pub(crate) fn duration(&self) -> u64 {
        self.end.saturating_sub(self.begin)
    }
}

/// Longest-first order shared by every instance list: longer, then
/// earlier, then thread, then depth.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Longest(pub(crate) InstanceFacts);

impl Ord for Longest {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .0
            .duration()
            .cmp(&self.0.duration())
            .then_with(|| self.0.begin.cmp(&other.0.begin))
            .then_with(|| self.0.thread_id.cmp(&other.0.thread_id))
            .then_with(|| self.0.depth.cmp(&other.0.depth))
    }
}

impl PartialOrd for Longest {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Default)]
struct SpecStats {
    count: u64,
    total: u64,
    children: u64,
    /// Max-heap in longest-first order: the top is the worst kept.
    top: BinaryHeap<Longest>,
    rows: Vec<InstanceFacts>,
}

impl SpecStats {
    fn add(&mut self, facts: InstanceFacts, keep_row: bool) {
        self.count += 1;
        self.total = self.total.saturating_add(facts.duration());
        self.children = self.children.saturating_add(facts.children);
        let candidate = Longest(facts);
        if self.top.len() < TOP_INSTANCES {
            self.top.push(candidate);
        } else if self.top.peek().is_some_and(|worst| candidate < *worst) {
            self.top.pop();
            self.top.push(candidate);
        }
        if keep_row {
            self.rows.push(facts);
        }
    }

    fn merge(&mut self, other: Self) {
        self.count += other.count;
        self.total = self.total.saturating_add(other.total);
        self.children = self.children.saturating_add(other.children);
        for candidate in other.top {
            if self.top.len() < TOP_INSTANCES {
                self.top.push(candidate);
            } else if self.top.peek().is_some_and(|worst| candidate < *worst) {
                self.top.pop();
                self.top.push(candidate);
            }
        }
        self.rows.extend(other.rows);
    }
}

/// `thread, begin (zigzag delta), duration, depth, parent+1, children,
/// flags (has children, terminated)`.
pub(crate) fn encode_instance(out: &mut Vec<u8>, facts: &InstanceFacts, previous_begin: u64) {
    out.put_varint(u64::from(facts.thread_id));
    out.put_varint(zigzag(facts.begin, previous_begin));
    out.put_varint(facts.duration());
    out.put_varint(u64::from(facts.depth));
    out.put_varint(facts.parent.map_or(0, |parent| u64::from(parent) + 1));
    out.put_varint(facts.children);
    out.put_varint(u64::from(facts.has_children) | (u64::from(facts.terminated) << 1));
}

struct EncodedScopeBlock {
    first_spec: u32,
    last_spec: u32,
    rows: u32,
    raw_len: usize,
    stored: Vec<u8>,
}

type CallerEdges = FxHashMap<u32, Vec<(Option<u32>, u64, u64)>>;
type CalleeEdges = FxHashMap<u32, Vec<(u32, u64, u64)>>;

/// Elided scopes per spec; `Some` exactly when a minimum duration applied.
type ElidedBySpec = Option<FxHashMap<u32, ElidedScopes>>;

fn encode_scope_blocks(
    scopes: &[(u32, SpecStats)],
    callers: &CallerEdges,
    callees: &CalleeEdges,
    elided: &ElidedBySpec,
    codec: Codec,
) -> Result<Vec<EncodedScopeBlock>, IndexError> {
    let mut blocks = Vec::new();
    let mut raw = Vec::new();
    let mut payload = Vec::new();
    let mut first_spec = 0;
    let mut last_spec = 0;
    let mut rows = 0;
    let mut flush = |raw: Vec<u8>, first_spec, last_spec, rows| -> Result<(), IndexError> {
        let raw_len = raw.len();
        let stored = compress(raw, codec)?;
        blocks.push(EncodedScopeBlock {
            first_spec,
            last_spec,
            rows,
            raw_len,
            stored,
        });
        Ok(())
    };
    for (spec, stats) in scopes {
        payload.clear();
        encode_scope(
            &mut payload,
            stats,
            callers.get(spec).map_or(&[], Vec::as_slice),
            callees.get(spec).map_or(&[], Vec::as_slice),
            elided
                .as_ref()
                .map(|elided| elided.get(spec).copied().unwrap_or_default()),
        );
        // Spec delta and length each use at most five bytes at these bounds.
        let record_len = payload.len().saturating_add(10);
        if record_len > MAX_BLOB_RAW_BYTES as usize {
            return Err(IndexError::ResourceLimit(
                "scope exceeds the blob size limit".into(),
            ));
        }
        if rows != 0 && raw.len() + record_len > SCOPE_BLOCK_BYTES {
            flush(std::mem::take(&mut raw), first_spec, last_spec, rows)?;
            rows = 0;
        }
        if rows == 0 {
            first_spec = *spec;
            last_spec = *spec;
        }
        raw.put_varint(u64::from(spec - last_spec));
        raw.put_varint(payload.len() as u64);
        raw.extend_from_slice(&payload);
        last_spec = *spec;
        rows += 1;
    }
    if rows != 0 {
        flush(raw, first_spec, last_spec, rows)?;
    }
    Ok(blocks)
}

/// `count, has rows, [elided count, elided cycles], total, children, top
/// instances (unless derivable from rows), callers, callees, rows`. The
/// elided pair is present only when the manifest records a minimum scope
/// duration; `count` and everything after it describe stored instances.
fn encode_scope(
    out: &mut Vec<u8>,
    stats: &SpecStats,
    callers: &[(Option<u32>, u64, u64)],
    callees: &[(u32, u64, u64)],
    elided: Option<ElidedScopes>,
) {
    let has_rows = !stats.rows.is_empty();
    out.put_varint(stats.count);
    out.put_u8(u8::from(has_rows));
    if let Some(elided) = elided {
        out.put_varint(elided.count);
        out.put_varint(elided.total_cycles);
    }
    out.put_varint(stats.total);
    out.put_varint(stats.children);
    if !has_rows || stats.rows.len() > TOP_INSTANCES {
        let mut previous = 0;
        for Longest(facts) in stats.top.clone().into_sorted_vec() {
            encode_instance(out, &facts, previous);
            previous = facts.begin;
        }
    }
    out.put_varint(callers.len() as u64);
    for &(parent, count, inclusive) in callers {
        out.put_varint(parent.map_or(0, |id| u64::from(id) + 1));
        out.put_varint(count);
        out.put_varint(inclusive);
    }
    out.put_varint(callees.len() as u64);
    for &(child, count, inclusive) in callees {
        out.put_varint(u64::from(child));
        out.put_varint(count);
        out.put_varint(inclusive);
    }
    let mut previous = 0;
    for facts in &stats.rows {
        encode_instance(out, facts, previous);
        previous = facts.begin;
    }
}

const BUCKETS: usize = 64 * 8 + 1;

fn bucket_of(duration: u64) -> usize {
    if duration == 0 {
        return 0;
    }
    let octave = 63 - duration.leading_zeros() as usize;
    let fraction = if octave >= 3 {
        ((duration >> (octave - 3)) & 7) as usize
    } else {
        ((duration << (3 - octave)) & 7) as usize
    };
    1 + octave * 8 + fraction
}

/// Smallest duration in a bucket.
fn bucket_floor(bucket: usize) -> u64 {
    if bucket == 0 {
        return 0;
    }
    let octave = (bucket - 1) / 8;
    let fraction = ((bucket - 1) % 8) as u64;
    if octave >= 3 {
        (8 + fraction) << (octave - 3)
    } else {
        (8 + fraction) >> (3 - octave)
    }
}

/// One interval kept for the overview levels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LevelRow {
    pub(crate) thread_id: u16,
    pub(crate) timer: CpuTimerRef,
    pub(crate) spec_id: u32,
    pub(crate) begin: u64,
    /// `u64::MAX` for a scope that never ended.
    pub(crate) end: u64,
}

/// Per-thread result of the analysis walk.
#[derive(Default)]
struct ThreadAnalysis {
    stats: FxHashMap<u32, SpecStats>,
    edges: FxHashMap<(Option<u32>, u32), (u64, u64)>,
    histogram: Vec<u64>,
    level_rows: Vec<LevelRow>,
}

struct Analyzer<'a> {
    thread_id: u16,
    resolver: &'a Resolver,
    row_specs: &'a FxHashSet<u32>,
    embed_scopes: bool,
    /// Collect level rows at least this long (second pass); histogram only
    /// when `None`.
    level_floor: Option<u64>,
    /// `(spec, has children)` parallel to the walk stack.
    stack: Vec<(u32, bool)>,
    out: ThreadAnalysis,
}

impl ScopeVisitor for Analyzer<'_> {
    fn reset(&mut self) {
        self.stack.clear();
    }

    fn open(&mut self, _ancestors: &[WalkFrame], frame: &WalkFrame) {
        let spec = self.resolver.resolve(frame.timer);
        if let Some(parent) = self.stack.last_mut() {
            parent.1 = true;
        }
        self.stack.push((spec, false));
    }

    fn close(&mut self, ancestors: &[WalkFrame], frame: &WalkFrame, end: u64, terminated: bool) {
        let Some((spec, has_children)) = self.stack.pop() else {
            return;
        };
        let duration = end.saturating_sub(frame.begin);
        if let Some(floor) = self.level_floor {
            // Scopes that never ended belong to every level.
            if !terminated || duration >= floor {
                self.out.level_rows.push(LevelRow {
                    thread_id: self.thread_id,
                    timer: frame.timer,
                    spec_id: spec,
                    begin: frame.begin,
                    end: if terminated { end } else { u64::MAX },
                });
            }
            return;
        }
        if terminated {
            self.out.histogram[bucket_of(duration)] += 1;
        }
        if !self.embed_scopes {
            return;
        }
        let parent = self.stack.last().map(|(parent, _)| *parent);
        let facts = InstanceFacts {
            thread_id: self.thread_id,
            begin: frame.begin,
            end,
            depth: ancestors.len() as u32,
            parent,
            children: frame.children,
            has_children,
            terminated,
        };
        self.out
            .stats
            .entry(spec)
            .or_default()
            .add(facts, self.row_specs.contains(&spec));
        let edge = self.out.edges.entry((parent, spec)).or_default();
        edge.0 += 1;
        edge.1 = edge.1.saturating_add(duration);
    }
}

#[derive(Default)]
struct PageUsage {
    begin_counts: FxHashMap<u32, u64>,
    specs: FxHashSet<u32>,
    metadata: FxHashSet<u32>,
    posting_specs: Vec<Vec<u32>>,
}

/// Serialize a decoded trace. Pages stream straight to `out`.
pub(crate) fn write_index<W: Write>(
    input: &WriteInput<'_>,
    options: BuildOptions,
    out: W,
) -> Result<BuildReport, IndexError> {
    let analyze_started = Instant::now();
    let workers = parallel::workers();
    let export = input.timeline.export();
    let info = export.info();
    let kept_windows = kept_windows(&options, input.digest)?;
    let end_cycle = info.end_cycle.unwrap_or(0);
    let codec = options.codec;
    let reduction = options.detail.reduction(info.cycle_frequency)?;
    let quantum = reduction.map_or(NonZeroU64::MIN, |reduction| reduction.quantum);
    let resolver = Resolver::from_pairs(export.metadata().map(|(id, spec, _)| (id, spec)));
    let threads = export.threads();
    // Lossy builds rebuild each thread's pages first; everything after this
    // runs unchanged over whichever pages are stored.
    let reduced = reduction.map(|reduction| {
        parallel::map(&threads, workers, |thread| {
            reduce_pages(thread.pages, reduction, &kept_windows)
        })
    });
    let source_pages: Vec<&[Page]> = match &reduced {
        Some(reduced) => reduced
            .iter()
            .map(|thread| thread.pages.as_slice())
            .collect(),
        None => threads.iter().map(|thread| thread.pages).collect(),
    };
    let thread_pages = parallel::map(&source_pages, workers, |pages| {
        prepare_pages(
            pages,
            options.page_merge,
            &kept_windows,
            // Lossy builds chose the windows' scopes on source cycles.
            if reduced.is_some() {
                WindowEntries::Retained
            } else {
                WindowEntries::Filter
            },
            info.cycle_frequency,
        )
    });
    let elided: ElidedBySpec = reduction
        .and_then(|reduction| reduction.min_cycles)
        .map(|_| {
            let mut by_spec = FxHashMap::<u32, ElidedScopes>::default();
            for thread in reduced.iter().flatten() {
                for (timer, elided) in &thread.elided {
                    by_spec
                        .entry(resolver.resolve(*timer))
                        .or_default()
                        .add(elided.count, elided.total_cycles);
                }
            }
            by_spec
        });
    let thread_indices = (0..threads.len()).collect::<Vec<_>>();
    // Lossy builds with a minimum duration summarize what each final page
    // lost, after paging so the summaries align with the stored pages.
    let summaries: Option<Vec<Vec<ElisionSummary>>> = reduction
        .filter(|reduction| reduction.min_cycles.is_some())
        .zip(reduced.as_ref())
        .map(|(reduction, reduced)| {
            parallel::map(&thread_indices, workers, |&index| {
                elision_summaries(
                    threads[index].pages,
                    reduced[index]
                        .dropped
                        .as_deref()
                        .expect("a minimum duration marks dropped entries"),
                    &thread_pages[index],
                    reduction,
                    &kept_windows,
                    reduction.quantize(info.begin_cycle.unwrap_or(0)),
                    |timer| resolver.resolve(timer),
                )
            })
        });

    // Collect begin counts and each page's distinct specs in one timer-column pass.
    let page_usage = parallel::map(&thread_pages, workers, |pages| {
        let mut usage = PageUsage::default();
        let mut page_specs = FxHashSet::default();
        for page in pages {
            for_each_page_timer(page, |timer, began| {
                let spec = resolver.resolve(timer);
                if let CpuTimerRef::Metadata(id) = timer {
                    usage.metadata.insert(id);
                }
                if options.embed_scopes {
                    page_specs.insert(spec);
                    if began {
                        *usage.begin_counts.entry(spec).or_default() += 1;
                    }
                } else {
                    usage.specs.insert(spec);
                }
            });
            if options.embed_scopes {
                usage.specs.extend(page_specs.iter().copied());
                usage.posting_specs.push(page_specs.drain().collect());
            }
        }
        usage
    });
    let mut begin_counts = FxHashMap::<u32, u64>::default();
    let mut used_specs = FxHashSet::default();
    let mut used_metadata = FxHashSet::default();
    for usage in &page_usage {
        used_specs.extend(usage.specs.iter().copied());
        used_metadata.extend(usage.metadata.iter().copied());
        for (spec, count) in &usage.begin_counts {
            *begin_counts.entry(*spec).or_default() += count;
        }
    }
    let row_specs = begin_counts
        .iter()
        .filter(|(_, count)| **count <= u64::from(options.scope_row_cap))
        .map(|(spec, _)| *spec)
        .collect::<FxHashSet<_>>();

    // Pass 2: walk every thread for scope statistics, edges and durations.
    let analyses = parallel::map(&thread_indices, workers, |&index| {
        let mut analyzer = Analyzer {
            thread_id: threads[index].thread_id,
            resolver: &resolver,
            row_specs: &row_specs,
            embed_scopes: options.embed_scopes,
            level_floor: None,
            stack: Vec::new(),
            out: ThreadAnalysis {
                histogram: vec![0; BUCKETS],
                ..ThreadAnalysis::default()
            },
        };
        walk_thread(&thread_pages[index], end_cycle, &mut analyzer);
        analyzer.out
    });
    let mut stats = FxHashMap::<u32, SpecStats>::default();
    let mut edges = FxHashMap::<(Option<u32>, u32), (u64, u64)>::default();
    let mut histogram = vec![0_u64; BUCKETS];
    for analysis in analyses {
        for (spec, spec_stats) in analysis.stats {
            stats.entry(spec).or_default().merge(spec_stats);
        }
        for (edge, (count, inclusive)) in analysis.edges {
            let entry = edges.entry(edge).or_default();
            entry.0 += count;
            entry.1 = entry.1.saturating_add(inclusive);
        }
        for (total, count) in histogram.iter_mut().zip(analysis.histogram) {
            *total += count;
        }
    }
    // A spec whose every instance was elided still gets a scope record and
    // keeps its name, so it stays queryable with its elided totals.
    if options.embed_scopes
        && let Some(elided) = &elided
    {
        for (spec, elided) in elided {
            if elided.count > 0 {
                stats.entry(*spec).or_default();
                used_specs.insert(*spec);
            }
        }
    }
    // Timers known only from elision summaries keep their names too.
    for summary in summaries.iter().flatten().flatten() {
        used_specs.extend(
            summary
                .dropped
                .iter()
                .map(|(spec, _)| *spec)
                .filter(|spec| *spec != UNRESOLVED_SPEC),
        );
    }

    // Overview level thresholds from the duration histogram.
    let total_terminated = histogram.iter().sum::<u64>();
    let mut thresholds = Vec::new();
    let mut target = total_terminated / LEVEL_BASE;
    while target >= MIN_LEVEL_ROWS && thresholds.len() < 8 {
        let mut suffix = 0;
        let mut floor = None;
        for bucket in (0..BUCKETS).rev() {
            if suffix + histogram[bucket] > target {
                break;
            }
            suffix += histogram[bucket];
            floor = Some(bucket);
        }
        let Some(bucket) = floor else { break };
        let threshold = bucket_floor(bucket).max(1);
        if thresholds.last().is_some_and(|last| *last >= threshold) {
            target /= LEVEL_RATIO;
            continue;
        }
        thresholds.push(threshold);
        target /= LEVEL_RATIO;
    }
    let level_rows = match thresholds.first() {
        Some(&floor) => {
            let collected = parallel::map(&thread_indices, workers, |&index| {
                let mut analyzer = Analyzer {
                    thread_id: threads[index].thread_id,
                    resolver: &resolver,
                    row_specs: &row_specs,
                    embed_scopes: false,
                    level_floor: Some(floor),
                    stack: Vec::new(),
                    out: ThreadAnalysis::default(),
                };
                walk_thread(&thread_pages[index], end_cycle, &mut analyzer);
                analyzer.out.level_rows
            });
            let mut rows = collected.into_iter().flatten().collect::<Vec<_>>();
            rows.sort_unstable_by_key(|row| {
                (row.begin, row.thread_id, row.end, timer_tag(row.timer))
            });
            rows
        }
        None => Vec::new(),
    };
    let analyze_ms = analyze_started.elapsed().as_secs_f64() * 1_000.0;

    let mut out = Positioned {
        inner: out,
        position: 0,
    };
    out.write(&encode_header())?;

    // CPU pages, compressed in parallel batches.
    let mut directory = Vec::new();
    let mut manifest_threads = Vec::new();
    let mut page_raw = 0_u64;
    let mut entry_count = 0_u64;
    let pages_start = out.position;
    for (index, thread) in threads.iter().enumerate() {
        let first_page = u32::try_from(directory.len())
            .map_err(|_| IndexError::ResourceLimit("index exceeds u32::MAX pages".into()))?;
        let pages = &thread_pages[index];
        for batch in pages.chunks(PAGE_BATCH) {
            let encoded = parallel::map(batch, workers, |page| {
                let facts = page_facts(page)?;
                let mut body = Vec::new();
                encode_page_body(page, quantum, |timer| resolver.resolve(timer), &mut body)?;
                let raw_len = body.len();
                let stored = compress(body, codec)?;
                Ok::<_, IndexError>((facts, raw_len, stored))
            });
            for result in encoded {
                let (facts, raw_len, stored) = result?;
                let blob = out.blob(&stored, raw_len)?;
                page_raw += raw_len as u64;
                entry_count += u64::from(facts.entry_count);
                directory.push(DirectoryEntry {
                    begin_cycle: facts.begin_cycle,
                    end_cycle: facts.end_cycle,
                    blob,
                    entry_count: facts.entry_count,
                    begin_count: facts.begin_count,
                    stack_depth: facts.stack_depth,
                });
            }
        }
        let thread_directory = &directory[first_page as usize..];
        manifest_threads.push(ThreadEntry {
            thread_id: thread.thread_id,
            name: input
                .thread_names
                .get(&u32::from(thread.thread_id))
                .map_or_else(String::new, |name| (*name).to_owned()),
            first_page,
            page_count: thread_directory.len() as u32,
            begin_count: thread_directory
                .iter()
                .map(|page| u64::from(page.begin_count))
                .sum(),
            completed_scope_count: thread_directory
                .iter()
                .map(|page| u64::from(page.entry_count - page.begin_count))
                .sum(),
            begin_cycle: thread_directory.first().map_or(0, |page| page.begin_cycle),
            end_cycle: thread_directory.last().map_or(0, |page| page.end_cycle),
        });
    }
    let mut sections = vec![out.region(SectionKind::Pages, pages_start, directory.len() as u64)];
    let mut sizes = vec![SectionSize {
        name: "Pages".into(),
        stored_bytes: out.position - pages_start,
        raw_bytes: page_raw,
        items: directory.len() as u64,
    }];

    // Elision summaries: blocks of consecutive pages, read only by range
    // timer statistics and ranged scope totals.
    let mut elision_directory = None;
    if let Some(summaries) = &summaries {
        let summaries = summaries.concat();
        if summaries.len() != directory.len() {
            return Err(IndexError::ResourceLimit(
                "elision summaries disagree with the stored pages".into(),
            ));
        }
        let summaries_start = out.position;
        let mut raw_total = 0_u64;
        let blocks = elision::encode_blocks(&summaries);
        let mut bytes = Vec::with_capacity(blocks.len() * elision::ELISION_DIRECTORY_ENTRY_LEN);
        for chunk in blocks.chunks(PAGE_BATCH) {
            let compressed =
                parallel::map(chunk, workers, |(_, _, raw)| compress(raw.clone(), codec));
            for ((first, count, raw), stored) in chunk.iter().zip(compressed) {
                let blob = out.blob(&stored?, raw.len())?;
                raw_total += raw.len() as u64;
                bytes.put_u32(*first);
                bytes.put_u32(*count);
                blob.encode(&mut bytes);
            }
        }
        sections.push(out.region(
            SectionKind::ElisionSummaries,
            summaries_start,
            blocks.len() as u64,
        ));
        sizes.push(SectionSize {
            name: "ElisionSummaries".into(),
            stored_bytes: out.position - summaries_start,
            raw_bytes: raw_total,
            items: blocks.len() as u64,
        });
        elision_directory = Some((bytes, blocks.len() as u64));
    }

    // Metadata blocks: rendered names, loaded only for shown rows.
    let blocks_start = out.position;
    let mut block_index = Vec::new();
    let mut block = Vec::new();
    let mut block_rows = 0_u32;
    let mut block_first = 0_u32;
    let mut block_last = 0_u32;
    let mut previous_id = 0_u32;
    let mut metadata_raw = 0_u64;
    let mut block_count = 0_u64;
    let mut flush_block = |out: &mut Positioned<W>,
                           block: &mut Vec<u8>,
                           rows: &mut u32,
                           first: u32,
                           last: u32|
     -> Result<(), IndexError> {
        if *rows == 0 {
            return Ok(());
        }
        let raw_len = block.len();
        let stored = compress(std::mem::take(block), codec)?;
        let blob = out.blob(&stored, raw_len)?;
        metadata_raw += raw_len as u64;
        block_count += 1;
        block_index.put_u32(first);
        block_index.put_u32(last);
        block_index.put_u32(*rows);
        blob.encode(&mut block_index);
        *rows = 0;
        Ok(())
    };
    for (id, spec, rendered) in export.metadata() {
        if !used_metadata.contains(&id) {
            continue;
        }
        if block_rows == 0 {
            block_first = id;
            previous_id = id;
        }
        block.put_varint(u64::from(id - previous_id));
        previous_id = id;
        block.put_varint(u64::from(spec));
        match rendered {
            Some(name) => {
                block.put_varint(name.len() as u64 + 1);
                block.extend_from_slice(name.as_bytes());
            }
            None => block.put_varint(0),
        }
        block_rows += 1;
        block_last = id;
        if block.len() >= METADATA_BLOCK_BYTES {
            flush_block(
                &mut out,
                &mut block,
                &mut block_rows,
                block_first,
                block_last,
            )?;
        }
    }
    flush_block(
        &mut out,
        &mut block,
        &mut block_rows,
        block_first,
        block_last,
    )?;
    sections.push(out.region(SectionKind::MetadataBlocks, blocks_start, block_count));
    sizes.push(SectionSize {
        name: "MetadataBlocks".into(),
        stored_bytes: out.position - blocks_start,
        raw_bytes: metadata_raw,
        items: block_count,
    });

    // Scope blobs: totals, longest instances, call edges, instance rows.
    let mut callers = CallerEdges::default();
    let mut callees = CalleeEdges::default();
    for ((parent, child), (count, inclusive)) in &edges {
        callers
            .entry(*child)
            .or_default()
            .push((*parent, *count, *inclusive));
        if let Some(parent) = parent {
            callees
                .entry(*parent)
                .or_default()
                .push((*child, *count, *inclusive));
        }
    }
    let mut scopes = stats.into_iter().collect::<Vec<_>>();
    scopes.sort_unstable_by_key(|(id, _)| *id);
    let scope_count = scopes.len() as u64;
    let scopes_with_rows = scopes
        .iter()
        .filter(|(_, stats)| !stats.rows.is_empty())
        .count() as u64;
    let instance_rows = scopes
        .iter()
        .map(|(_, stats)| stats.rows.len() as u64)
        .sum();
    for (_, stats) in &mut scopes {
        stats
            .rows
            .sort_unstable_by_key(|row| (row.begin, row.thread_id, row.depth));
    }
    for rows in callers.values_mut() {
        rows.sort_unstable_by_key(|(parent, ..)| *parent);
    }
    for rows in callees.values_mut() {
        rows.sort_unstable_by_key(|(child, ..)| *child);
    }
    let scope_start = out.position;
    let mut scope_directory = Vec::new();
    let mut scope_raw = 0_u64;
    let mut scope_block_count = 0_u64;
    let groups = scopes.chunks(SCOPE_BLOCK_SIZE).collect::<Vec<_>>();
    for batch in groups.chunks(workers * 2) {
        let blocks = parallel::map(batch, workers, |group| {
            encode_scope_blocks(group, &callers, &callees, &elided, codec)
        });
        for group in blocks {
            for block in group? {
                let blob = out.blob(&block.stored, block.raw_len)?;
                scope_raw += block.raw_len as u64;
                scope_block_count += 1;
                scope_directory.put_u32(block.first_spec);
                scope_directory.put_u32(block.last_spec);
                scope_directory.put_u32(block.rows);
                blob.encode(&mut scope_directory);
            }
        }
    }
    if options.embed_scopes {
        sections.push(out.region(SectionKind::ScopeBlobs, scope_start, scope_block_count));
        sizes.push(SectionSize {
            name: "ScopeBlobs".into(),
            stored_bytes: out.position - scope_start,
            raw_bytes: scope_raw,
            items: scope_block_count,
        });
    }
    drop(scopes);

    // Overview level chunks.
    let levels_start = out.position;
    let mut level_directory = Vec::new();
    let mut levels = Vec::new();
    let mut level_raw = 0_u64;
    let mut chunk_count = 0_u64;
    for (level, &threshold) in thresholds.iter().enumerate() {
        let rows = level_rows
            .iter()
            .filter(|row| row.end == u64::MAX || row.end.saturating_sub(row.begin) >= threshold)
            .copied()
            .collect::<Vec<_>>();
        levels.push(LevelEntry {
            threshold_cycles: threshold,
            row_count: rows.len() as u64,
        });
        for chunk in rows.chunks(LEVEL_CHUNK_ROWS) {
            let mut raw = Vec::new();
            raw.put_varint(chunk.len() as u64);
            let mut previous = 0;
            for row in chunk {
                raw.put_varint(zigzag(row.begin, previous));
                previous = row.begin;
                raw.put_varint(if row.end == u64::MAX {
                    0
                } else {
                    row.end - row.begin + 1
                });
                raw.put_varint(u64::from(row.thread_id));
                raw.put_varint(timer_tag(row.timer));
                if matches!(row.timer, CpuTimerRef::Metadata(_)) {
                    raw.put_varint(u64::from(row.spec_id));
                }
            }
            let raw_len = raw.len();
            let stored = compress(raw, codec)?;
            let blob = out.blob(&stored, raw_len)?;
            level_raw += raw_len as u64;
            chunk_count += 1;
            level_directory.put_u32(level as u32);
            level_directory.put_u32(chunk.len() as u32);
            level_directory.put_u64(chunk[0].begin);
            level_directory.put_u64(chunk.iter().map(|row| row.end).max().unwrap_or(0));
            blob.encode(&mut level_directory);
        }
    }
    sections.push(out.region(SectionKind::LevelChunks, levels_start, chunk_count));
    sizes.push(SectionSize {
        name: "LevelChunks".into(),
        stored_bytes: out.position - levels_start,
        raw_bytes: level_raw,
        items: chunk_count,
    });

    // GPU intervals per queue, sorted by start timestamp.
    let mut gpu_directory = Vec::new();
    let mut gpu_frames = Vec::new();
    let mut gpu_names = Vec::new();
    let mut gpu_interval_count = 0_u64;
    let mut gpu_name_count = 0_u64;
    let mut gpu_frame_count = 0_u64;
    let gpu_start = out.position;
    let mut gpu_raw = 0_u64;
    let mut gpu_page_count = 0_u64;
    if let Some(gpu) = input.gpu {
        let (names, captured) = gpu.captured();
        let retention = GpuRetention::new(
            captured,
            &kept_windows,
            info.begin_cycle.zip(info.end_cycle),
            input.frames,
        );
        let mut name_ids = FxHashMap::default();
        let mut by_queue = FxHashMap::<u32, Vec<u32>>::default();
        // `(begin, end, page_end, count)` where `page_end` covers backward-timestamp
        // breadcrumbs (`start > end`) so page filtering never drops them.
        let mut frames = FxHashMap::<u32, (u64, u64, u64, u64)>::default();
        for (sequence, interval) in captured.iter().enumerate() {
            if !retention.keeps(interval) {
                continue;
            }
            gpu_interval_count += 1;
            name_ids.entry(interval.name_id).or_insert(0);
            used_specs.extend(interval.spec_id);
            let sequence = u32::try_from(sequence)
                .map_err(|_| IndexError::ResourceLimit("too many GPU intervals".into()))?;
            by_queue
                .entry(interval.queue_id)
                .or_default()
                .push(sequence);
            if let Some(frame) = interval.frame {
                let entry = frames.entry(frame).or_insert((u64::MAX, 0, 0, 0));
                entry.0 = entry.0.min(interval.start_timestamp);
                entry.1 = entry.1.max(interval.end_timestamp);
                entry.2 = entry
                    .2
                    .max(interval.end_timestamp.max(interval.start_timestamp));
                entry.3 += 1;
            }
        }
        // Preserve source name order and rewrite ids when encoding pages.
        for (id, name) in names.iter().enumerate() {
            if let Some(compact) = name_ids.get_mut(&(id as u32)) {
                *compact = gpu_name_count as u32;
                gpu_name_count += 1;
                gpu_names.put_text(name);
            }
        }
        let mut queues = by_queue.into_iter().collect::<Vec<_>>();
        queues.sort_unstable_by_key(|(queue, _)| *queue);
        for (queue, mut sequences) in queues {
            sequences.sort_unstable_by_key(|sequence| {
                (captured[*sequence as usize].start_timestamp, *sequence)
            });
            for page in sequences.chunks(GPU_PAGE_ROWS) {
                let raw = encode_gpu_page(page, captured, |id| name_ids[&id]);
                let raw_len = raw.len();
                let stored = compress(raw, codec)?;
                let blob = out.blob(&stored, raw_len)?;
                gpu_raw += raw_len as u64;
                gpu_page_count += 1;
                let first = &captured[page[0] as usize];
                gpu_directory.put_u32(queue);
                gpu_directory.put_u32(page.len() as u32);
                gpu_directory.put_u64(first.start_timestamp);
                gpu_directory.put_u64(
                    page.iter()
                        .map(|sequence| {
                            let interval = &captured[*sequence as usize];
                            interval.end_timestamp.max(interval.start_timestamp)
                        })
                        .max()
                        .unwrap_or(0),
                );
                blob.encode(&mut gpu_directory);
            }
        }
        let mut frames = frames.into_iter().collect::<Vec<_>>();
        frames.sort_unstable_by_key(|(frame, _)| *frame);
        gpu_frame_count = frames.len() as u64;
        for (frame, (begin, end, page_end, count)) in frames {
            gpu_frames.put_u32(frame);
            gpu_frames.put_u32(0);
            gpu_frames.put_u64(begin);
            gpu_frames.put_u64(end);
            gpu_frames.put_u64(page_end);
            gpu_frames.put_u64(count);
        }
    }
    sections.push(out.region(SectionKind::GpuPages, gpu_start, gpu_page_count));
    sizes.push(SectionSize {
        name: "GpuPages".into(),
        stored_bytes: out.position - gpu_start,
        raw_bytes: gpu_raw,
        items: gpu_page_count,
    });

    // Whole sections.
    let mut spec_catalog = Vec::new();
    let mut spec_count = 0;
    for (id, name) in export.specs() {
        if !used_specs.contains(&id) {
            continue;
        }
        spec_catalog.put_u32(id);
        spec_catalog.put_text(name);
        spec_count += 1;
    }
    let mut whole = vec![
        (SectionKind::SpecCatalog, spec_catalog, spec_count),
        (SectionKind::MetadataBlockIndex, block_index, block_count),
        (
            SectionKind::PageDirectory,
            {
                let mut bytes = Vec::with_capacity(directory.len() * 56);
                for entry in &directory {
                    encode_directory_entry(entry, &mut bytes);
                }
                bytes
            },
            directory.len() as u64,
        ),
        (SectionKind::LevelDirectory, level_directory, chunk_count),
        (SectionKind::GpuNames, gpu_names, gpu_name_count),
        (SectionKind::GpuDirectory, gpu_directory, gpu_page_count),
        (SectionKind::GpuFrames, gpu_frames, gpu_frame_count),
    ];
    if options.embed_scopes {
        whole.push((
            SectionKind::ScopeDirectory,
            scope_directory,
            scope_block_count,
        ));
    }
    if let Some((bytes, blocks)) = elision_directory {
        whole.push((SectionKind::ElisionDirectory, bytes, blocks));
    }

    // Postings for frequent specs only.
    let mut postings = FxHashMap::<u32, Vec<u32>>::default();
    let mut ordinal = 0_u32;
    for usage in page_usage {
        for specs in usage.posting_specs {
            for spec in specs {
                if !row_specs.contains(&spec) {
                    postings.entry(spec).or_default().push(ordinal);
                }
            }
            ordinal += 1;
        }
    }
    let mut posting_specs = postings.keys().copied().collect::<Vec<_>>();
    posting_specs.sort_unstable();
    let mut postings_directory = Vec::new();
    let mut postings_data = Vec::new();
    for spec in &posting_specs {
        let pages = &postings[spec];
        let offset = postings_data.len() as u64;
        let mut previous = 0_u32;
        for (index, page) in pages.iter().enumerate() {
            let delta = if index == 0 { *page } else { page - previous };
            postings_data.put_varint(u64::from(delta));
            previous = *page;
        }
        postings_directory.put_u32(*spec);
        postings_directory.put_u32(pages.len() as u32);
        postings_directory.put_u64(offset);
        postings_directory.put_u32((postings_data.len() as u64 - offset) as u32);
        postings_directory.put_u64(begin_counts.get(spec).copied().unwrap_or(0));
    }
    if options.embed_scopes {
        whole.push((
            SectionKind::PostingsDirectory,
            postings_directory,
            posting_specs.len() as u64,
        ));
    }

    let mut frames = input.frames.to_vec();
    frames.sort_by_key(|frame| (frame.frame_type, frame.begin_cycle, frame.frame_number));
    let mut frame_bytes = Vec::with_capacity(frames.len() * 48);
    for frame in &frames {
        frame_bytes.put_u64(frame.frame_number);
        frame_bytes.put_u64(frame.begin_cycle);
        frame_bytes.put_u64(frame.end_cycle);
        frame_bytes.put_u64(frame.gpu_submitted_work_count);
        frame_bytes.put_u64(frame.gpu_submitted_work_cycles);
        frame_bytes.put_u8(frame.frame_type);
        frame_bytes.extend_from_slice(&[0; 7]);
    }
    whole.push((SectionKind::Frames, frame_bytes, frames.len() as u64));

    let annotations = input.annotations;
    let mut bookmarks = annotations.bookmarks.iter().collect::<Vec<_>>();
    bookmarks.sort_by_key(|(cycle, _)| *cycle);
    let mut records = Vec::new();
    let mut text = Vec::new();
    for (cycle, message) in &bookmarks {
        records.put_u64(*cycle);
        let (offset, len) = append_text(&mut text, message)?;
        records.put_u32(offset);
        records.put_u32(len);
    }
    records.extend_from_slice(&text);
    whole.push((SectionKind::Bookmarks, records, bookmarks.len() as u64));

    let kept_messages = annotations.log_messages.iter().filter(|(cycle, ..)| {
        kept_windows.is_empty()
            || kept_windows
                .get(kept_windows.partition_point(|window| window.end_cycle <= *cycle))
                .is_some_and(|window| window.start_cycle <= *cycle)
    });
    let used_points = kept_messages
        .clone()
        .map(|(_, point, _)| *point)
        .collect::<FxHashSet<_>>();
    let mut points = annotations
        .log_points
        .iter()
        .filter(|(point, ..)| used_points.contains(point))
        .collect::<Vec<_>>();
    points.sort_by_key(|(point, ..)| *point);
    let point_index = points
        .iter()
        .enumerate()
        .map(|(index, (point, ..))| (*point, index as u32))
        .collect::<FxHashMap<_, _>>();
    let mut records = Vec::new();
    let mut text = Vec::new();
    for (point, category, verbosity, format) in &points {
        records.put_u64(*point);
        records.put_u8(verbosity_wire(*verbosity));
        records.extend_from_slice(&[0; 7]);
        let (offset, len) = append_text(&mut text, category)?;
        records.put_u32(offset);
        records.put_u32(len);
        let (offset, len) = append_text(&mut text, format)?;
        records.put_u32(offset);
        records.put_u32(len);
    }
    records.extend_from_slice(&text);
    whole.push((SectionKind::LogPoints, records, points.len() as u64));
    let mut messages = kept_messages
        .filter_map(|(cycle, point, message)| {
            point_index
                .get(point)
                .map(|index| (*cycle, *index, message))
        })
        .collect::<Vec<_>>();
    messages.sort_by_key(|(cycle, ..)| *cycle);
    let mut records = Vec::with_capacity(messages.len() * 20);
    let mut text = Vec::new();
    for (cycle, index, message) in &messages {
        records.put_u64(*cycle);
        records.put_u32(*index);
        let (offset, len) = append_text(&mut text, message)?;
        records.put_u32(offset);
        records.put_u32(len);
    }
    records.extend_from_slice(&text);
    whole.push((SectionKind::LogMessages, records, messages.len() as u64));

    let mut digest_error = None;
    if let Some(digest) = input.digest {
        match digest {
            Ok(digest) if options.embed_digest => {
                whole.push((SectionKind::Digest, json_bytes(digest)?, 1));
            }
            Ok(_) => {}
            Err(error) => digest_error = Some(error.clone()),
        }
    }
    if let Some(dashboard) = input.dashboard.filter(|_| options.embed_dashboard) {
        whole.push((
            SectionKind::Dashboard,
            dashboard_bytes(dashboard, options.slim_dashboard)?,
            1,
        ));
    }
    if let Some(inventory) = input.inventory {
        whole.push((SectionKind::Inventory, json_bytes(inventory)?, 1));
    }

    let stored = parallel::map(&whole, workers, |(kind, raw, _)| {
        if raw.len() as u64 > MAX_SECTION_RAW_BYTES {
            return Err(IndexError::ResourceLimit(format!(
                "{kind:?} exceeds the section size limit"
            )));
        }
        try_compress(raw, codec)
    });
    for ((kind, raw, items), stored) in whole.into_iter().zip(stored) {
        let raw_len = raw.len();
        let stored = stored?.unwrap_or(raw);
        let entry = out.section(kind, &stored, raw_len, items, codec)?;
        sizes.push(SectionSize {
            name: format!("{kind:?}"),
            stored_bytes: entry.stored_len,
            raw_bytes: entry.raw_len,
            items,
        });
        sections.push(entry);
    }
    // Stored raw so a reader can fetch one spec's list with a range read.
    if options.embed_scopes {
        let postings_entry = out.section(
            SectionKind::PostingsData,
            &postings_data,
            postings_data.len(),
            posting_specs.len() as u64,
            Codec::Raw,
        )?;
        sizes.push(SectionSize {
            name: "PostingsData".into(),
            stored_bytes: postings_entry.stored_len,
            raw_bytes: postings_entry.raw_len,
            items: posting_specs.len() as u64,
        });
        sections.push(postings_entry);
    }

    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        page_version: u32::from(PAGE_FORMAT_VERSION),
        builder: format!("utrace-parser {}", env!("CARGO_PKG_VERSION")),
        source: input.source.clone(),
        cycle_frequency: info.cycle_frequency,
        // Stored cycles are quantized; so is the trace start every range
        // defaults to.
        begin_cycle: info
            .begin_cycle
            .map(|cycle| reduction.map_or(cycle, |reduction| reduction.quantize(cycle))),
        end_cycle: info.end_cycle,
        begin_count: info.total_interval_count,
        completed_scope_count: info.indexed_interval_count,
        dashboard_interval_count: input.dashboard_interval_count,
        page_count: directory.len() as u64,
        entry_count,
        page_merge: options.page_merge.max(1) as u32,
        scope_row_cap: options.scope_row_cap,
        blob_codec: codec,
        sections,
        threads: manifest_threads,
        levels,
        kept_windows,
        cycle_quantum: (quantum.get() > 1).then_some(quantum),
        scope_elision: reduction
            .and_then(|reduction| reduction.min_cycles)
            .map(|min_cycles| ScopeElision {
                min_cycles,
                elided_scope_count: elided
                    .iter()
                    .flat_map(FxHashMap::values)
                    .map(|elided| elided.count)
                    .fold(0, u64::saturating_add),
            }),
    };
    let manifest_offset = out.position;
    let manifest_region = encode_manifest_region(&manifest);
    if manifest_region.len() > MAX_MANIFEST_BYTES as usize {
        return Err(IndexError::ResourceLimit(
            "index manifest exceeds the size limit".into(),
        ));
    }
    out.write(&manifest_region)?;
    out.write(&encode_trailer(manifest_offset, manifest_region.len()))?;
    out.inner.flush()?;
    sizes.push(SectionSize {
        name: "Manifest+header+trailer".into(),
        stored_bytes: manifest_region.len() as u64 + 16 + 32,
        raw_bytes: manifest_region.len() as u64 + 16 + 32,
        items: manifest.threads.len() as u64,
    });
    Ok(BuildReport {
        index_path: String::new(),
        source_bytes: input.source.bytes,
        index_bytes: out.position,
        compressed: codec != Codec::Raw,
        page_merge: manifest.page_merge,
        thread_count: manifest.threads.len() as u64,
        page_count: manifest.page_count,
        begin_count: manifest.begin_count,
        completed_scope_count: manifest.completed_scope_count,
        dashboard_interval_count: manifest.dashboard_interval_count,
        frame_count: frames.len() as u64,
        bookmark_count: bookmarks.len() as u64,
        log_message_count: messages.len() as u64,
        gpu_interval_count,
        scope_count,
        scopes_with_rows,
        instance_rows,
        bookmarks_dropped: annotations.bookmarks_dropped,
        log_messages_dropped: annotations.log_messages_dropped,
        elided_scope_count: manifest
            .scope_elision
            .map(|elision| elision.elided_scope_count),
        unterminated_scopes_dropped: {
            let dropped = input.timeline.unterminated_scopes_dropped();
            (dropped > 0).then_some(dropped)
        },
        digest_error,
        sizes,
        decode_ms: 0.0,
        finish_ms: 0.0,
        analyze_ms,
        write_ms: 0.0,
    })
}

fn json_bytes(value: &impl Serialize) -> Result<Vec<u8>, IndexError> {
    serde_json::to_vec(value)
        .map_err(|error| IndexError::ResourceLimit(format!("cannot serialize section: {error}")))
}

pub(crate) fn dashboard_bytes(
    dashboard: &TraceDashboard,
    slim: bool,
) -> Result<Vec<u8>, IndexError> {
    if !slim {
        return json_bytes(dashboard);
    }
    let mut dashboard = dashboard.clone();
    dashboard.cpu.specs.clear();
    dashboard.cpu.scopes.clear();
    dashboard.cpu.threads.clear();
    json_bytes(&dashboard)
}

fn append_text(text: &mut Vec<u8>, value: &str) -> Result<(u32, u32), IndexError> {
    let failure = || IndexError::ResourceLimit("index text table exceeds the size limit".into());
    let offset = u32::try_from(text.len()).map_err(|_| failure())?;
    let len = u32::try_from(value.len()).map_err(|_| failure())?;
    offset.checked_add(len).ok_or_else(failure)?;
    text.extend_from_slice(value.as_bytes());
    Ok((offset, len))
}

fn verbosity_wire(verbosity: LogVerbosity) -> u8 {
    match verbosity {
        LogVerbosity::NoLogging => 0,
        LogVerbosity::Fatal => 1,
        LogVerbosity::Error => 2,
        LogVerbosity::Warning => 3,
        LogVerbosity::Display => 4,
        LogVerbosity::Log => 5,
        LogVerbosity::Verbose => 6,
        LogVerbosity::VeryVerbose => 7,
        LogVerbosity::Unknown => 15,
    }
}

/// FNV-1a over the source length and 17 evenly spaced 4 KiB windows.
pub(crate) fn sample_hash(source: &impl RangeSource) -> io::Result<u64> {
    let len = source.len();
    let mut fingerprint = SourceFingerprint::new();
    fingerprint.update(&len.to_le_bytes());
    let window = SAMPLE_WINDOW_BYTES.min(len);
    let span = len - window;
    let mut ranges = (0..SAMPLE_WINDOWS)
        .map(|index| (span * index / (SAMPLE_WINDOWS - 1), window as usize))
        .collect::<Vec<_>>();
    ranges.dedup();
    for bytes in source.read_ranges(&ranges)? {
        fingerprint.update(&bytes);
    }
    Ok(fingerprint.finish().fingerprint)
}

/// FNV-1a over every byte of a file, as the session computes it.
pub(crate) fn full_identity(path: &Path) -> io::Result<SourceIdentity> {
    let mut file = File::open(path)?;
    let mut buffer = vec![0_u8; READ_CHUNK_BYTES];
    let mut fingerprint = SourceFingerprint::new();
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(fingerprint.finish());
        }
        fingerprint.update(&buffer[..count]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_buckets_are_monotonic_and_floors_bound_them() {
        // Level membership uses `duration >= floor`, so floors must never
        // exceed the durations in their bucket; buckets only steer how many
        // rows a level gets.
        let mut previous = 0;
        for duration in (0..5_000_u64).chain([1 << 20, (1 << 20) + 1, u64::MAX / 3]) {
            let bucket = bucket_of(duration);
            assert!(bucket >= previous, "{duration}");
            assert!(bucket_floor(bucket) <= duration, "{duration}");
            if duration >= 8 && bucket + 1 < BUCKETS {
                assert!(bucket_floor(bucket + 1) > duration, "{duration}");
            }
            previous = bucket;
        }
    }

    #[test]
    fn instance_rows_round_trip() {
        let rows = [
            InstanceFacts {
                thread_id: 3,
                begin: 100,
                end: 150,
                depth: 2,
                parent: Some(7),
                children: 20,
                has_children: true,
                terminated: true,
            },
            InstanceFacts {
                thread_id: 1,
                begin: 40,
                end: 40,
                depth: 0,
                parent: None,
                children: 0,
                has_children: false,
                terminated: false,
            },
        ];
        let mut bytes = Vec::new();
        let mut previous = 0;
        for row in &rows {
            encode_instance(&mut bytes, row, previous);
            previous = row.begin;
        }
        let mut cursor = super::super::format::Cursor::new(&bytes);
        let decoded =
            super::super::query::decode_instances(&mut cursor, rows.len() as u64).unwrap();
        assert_eq!(decoded, rows);
        cursor.finish("Test.Instances").unwrap();
    }
}
