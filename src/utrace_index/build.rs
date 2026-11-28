//! Build an index from a trace: one decode pass, a parallel analysis walk,
//! then a streaming write.

use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use super::IndexError;
use super::format::{
    BlobRef, Codec, DirectoryEntry, FORMAT_VERSION, LevelEntry, Manifest, PutLe,
    SAMPLE_WINDOW_BYTES, SAMPLE_WINDOWS, SectionEntry, SectionKind, SourceRecord, ThreadEntry,
    checksum, deflate, encode_directory_entry, encode_header, encode_manifest_region,
    encode_trailer,
};
use super::parallel;
use super::source::{FileSource, RangeSource};
use crate::utrace::{
    CpuMonotonicTimelineIndex, DashboardOptions, GpuTimelineIntervalKind, GpuTimelineMemoryIndex,
    LogVerbosity, ProgressiveDashboardSession, SourceFingerprint, SourceIdentity, TraceDashboard,
    TraceInventory,
};
use crate::utrace_digest::{
    DigestOptions, DigestTransport, TimestampedAnnotations, TraceDigest, digest_from_parts,
    timestamped_annotations,
};
use crate::utrace_monotonic_timeline::CpuTimerRef;
use crate::utrace_monotonic_timeline::Page;
use crate::utrace_monotonic_timeline::persist::{
    PAGE_FORMAT_VERSION, ScopeVisitor, TimelineExport, WalkFrame, encode_page_body,
    for_each_page_timer, merge_pages, page_facts, timer_tag, walk_thread,
};
use crate::utrace_progress::ProgressiveFrameTiming;

const READ_CHUNK_BYTES: usize = 1024 * 1024;
/// Longest instances kept per spec for whole-trace answers.
pub(crate) const TOP_INSTANCES: usize = 32;
/// Rows per overview chunk and per GPU page.
const LEVEL_CHUNK_ROWS: usize = 1_024;
const GPU_PAGE_ROWS: usize = 2_048;
/// Target raw size of one metadata block.
const METADATA_BLOCK_BYTES: usize = 32 * 1024;
/// Overview level `k` (from 1) targets `total / LEVEL_BASE / LEVEL_RATIO^(k-1)`
/// intervals; levels stop below `MIN_LEVEL_ROWS`.
const LEVEL_BASE: u64 = 256;
const LEVEL_RATIO: u64 = 16;
const MIN_LEVEL_ROWS: u64 = 64;
/// Scope directory records per block.
const SCOPE_DIRECTORY_BLOCK: usize = 256;
/// Pages compressed together before writing, bounding build memory.
const PAGE_BATCH: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuildOptions {
    /// LZ4-compress pages and sections when that makes them smaller.
    pub compress: bool,
    /// In-memory timeline pages (8,192 entries each) merged per stored page.
    pub page_merge: usize,
    /// Specs with at most this many instances store every instance.
    pub scope_row_cap: u32,
    /// Compute and embed the digest (a second CPU pass during the build).
    pub embed_digest: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            compress: true,
            page_merge: 1,
            scope_row_cap: 8_192,
            embed_digest: true,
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

/// Decode a trace file once: stream it through a progressive session with
/// the exact CPU timeline. Annotations and the digest are computed from the
/// decoded streams on a second thread while the dashboard pass runs.
pub(crate) fn decode_trace(path: &Path, embed_digest: bool) -> Result<Decoded, IndexError> {
    let started = Instant::now();
    let sample_hash = sample_hash(&FileSource::open(path)?)?;
    #[cfg(feature = "utrace-parallel")]
    let mut session =
        ProgressiveDashboardSession::new_with_parallel_cpu_timeline(DashboardOptions::default());
    #[cfg(not(feature = "utrace-parallel"))]
    let mut session =
        ProgressiveDashboardSession::new_with_eager_cpu_timeline(DashboardOptions::default());
    let mut file = File::open(path)?;
    let mut buffer = vec![0_u8; READ_CHUNK_BYTES];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        session.push_chunk(&buffer[..count])?;
    }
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

/// Build `output` from the trace at `trace`. The index is written to a
/// temporary file next to `output` and renamed into place.
pub fn build_index(
    trace: &Path,
    output: &Path,
    options: BuildOptions,
) -> Result<BuildReport, IndexError> {
    let decoded = decode_trace(trace, options.embed_digest)?;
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

    /// Write a whole section, LZ4-compressed when allowed and smaller.
    fn section(
        &mut self,
        kind: SectionKind,
        raw: &[u8],
        item_count: u64,
        compress: bool,
    ) -> io::Result<SectionEntry> {
        let stored = deflate(raw, compress);
        let entry = SectionEntry {
            kind,
            codec: if stored.len() < raw.len() {
                Codec::Lz4
            } else {
                Codec::Raw
            },
            offset: self.position,
            stored_len: stored.len() as u64,
            raw_len: raw.len() as u64,
            item_count,
            checksum: checksum(&stored),
        };
        self.write(&stored)?;
        Ok(entry)
    }

    /// Write one independently addressed blob of a region.
    fn blob(&mut self, stored: &[u8], raw_len: usize) -> io::Result<BlobRef> {
        let blob = BlobRef {
            offset: self.position,
            stored_len: u32::try_from(stored.len()).expect("blobs are bounded"),
            raw_len: u32::try_from(raw_len).expect("blobs are bounded"),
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
    rows: Vec<u8>,
    row_count: u64,
    previous_begin: u64,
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
            encode_instance(&mut self.rows, &facts, self.previous_begin);
            self.previous_begin = facts.begin;
            self.row_count += 1;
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
        if other.row_count > 0 {
            // Rows are delta-coded against the previous row; re-anchor the
            // other thread's first row by re-encoding its stream.
            let mut cursor = 0;
            let mut previous = 0;
            while cursor < other.rows.len() {
                let facts = decode_instance_raw(&other.rows, &mut cursor, &mut previous)
                    .expect("rows written by this build decode");
                encode_instance(&mut self.rows, &facts, self.previous_begin);
                self.previous_begin = facts.begin;
            }
            self.row_count += other.row_count;
        }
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

fn decode_instance_raw(
    bytes: &[u8],
    cursor: &mut usize,
    previous_begin: &mut u64,
) -> Option<InstanceFacts> {
    let mut next = || super::reader::read_varint(bytes, cursor);
    let thread_id = u16::try_from(next()?).ok()?;
    let begin = unzigzag(*previous_begin, next()?);
    *previous_begin = begin;
    let duration = next()?;
    let depth = u32::try_from(next()?).ok()?;
    let parent = match next()? {
        0 => None,
        value => Some(u32::try_from(value - 1).ok()?),
    };
    let children = next()?;
    let flags = next()?;
    Some(InstanceFacts {
        thread_id,
        begin,
        end: begin.checked_add(duration)?,
        depth,
        parent,
        children,
        has_children: flags & 1 != 0,
        terminated: flags & 2 != 0,
    })
}

pub(crate) fn zigzag(value: u64, previous: u64) -> u64 {
    if value >= previous {
        (value - previous) << 1
    } else {
        ((previous - value) << 1) | 1
    }
}

pub(crate) fn unzigzag(previous: u64, encoded: u64) -> u64 {
    if encoded & 1 == 0 {
        previous.wrapping_add(encoded >> 1)
    } else {
        previous.wrapping_sub(encoded >> 1)
    }
}

/// Number of duration histogram buckets: eight per octave.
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
    export: &'a TimelineExport<'a>,
    row_specs: &'a FxHashSet<u32>,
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
        let spec = self.export.resolve_spec(frame.timer);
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
    let end_cycle = info.end_cycle.unwrap_or(0);
    let compress = options.compress;
    let merged;
    let threads = export.threads();
    let thread_pages: Vec<&[Page]> = if options.page_merge > 1 {
        merged = parallel::map(&threads, workers, |thread| {
            merge_pages(thread.pages, options.page_merge)
        });
        merged.iter().map(Vec::as_slice).collect()
    } else {
        threads.iter().map(|thread| thread.pages).collect()
    };
    let thread_indices = (0..threads.len()).collect::<Vec<_>>();

    // Pass 1: begin counts and the specs listed by each page.
    let page_specs = parallel::map(&thread_indices, workers, |&index| {
        let mut counts = FxHashMap::<u32, u64>::default();
        let mut pages = Vec::with_capacity(thread_pages[index].len());
        for page in thread_pages[index] {
            let mut specs = Vec::new();
            for_each_page_timer(page, |timer, began| {
                let spec = export.resolve_spec(timer);
                specs.push(spec);
                if began {
                    *counts.entry(spec).or_default() += 1;
                }
            });
            specs.sort_unstable();
            specs.dedup();
            pages.push(specs);
        }
        (counts, pages)
    });
    let mut begin_counts = FxHashMap::<u32, u64>::default();
    for (counts, _) in &page_specs {
        for (spec, count) in counts {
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
            export: &export,
            row_specs: &row_specs,
            level_floor: None,
            stack: Vec::new(),
            out: ThreadAnalysis {
                histogram: vec![0; BUCKETS],
                ..ThreadAnalysis::default()
            },
        };
        walk_thread(thread_pages[index], end_cycle, &mut analyzer);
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
                    export: &export,
                    row_specs: &row_specs,
                    level_floor: Some(floor),
                    stack: Vec::new(),
                    out: ThreadAnalysis::default(),
                };
                walk_thread(thread_pages[index], end_cycle, &mut analyzer);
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
        let pages = thread_pages[index];
        for batch in pages.chunks(PAGE_BATCH) {
            let encoded = parallel::map(batch, workers, |page| {
                let facts = page_facts(page)?;
                let mut body = Vec::new();
                encode_page_body(page, |timer| export.resolve_spec(timer), &mut body);
                let stored = deflate(&body, compress);
                Ok::<_, IndexError>((facts, body.len(), stored))
            });
            for result in encoded {
                let (facts, raw_len, stored) = result?;
                if raw_len > super::format::MAX_BLOB_RAW_BYTES as usize {
                    return Err(IndexError::ResourceLimit(
                        "page exceeds the size limit".into(),
                    ));
                }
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
            completed_scope_count: thread.completed_scope_count,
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
     -> io::Result<()> {
        if *rows == 0 {
            return Ok(());
        }
        let stored = deflate(block, compress);
        let blob = out.blob(&stored, block.len())?;
        metadata_raw += block.len() as u64;
        block_count += 1;
        block_index.put_u32(first);
        block_index.put_u32(last);
        block_index.put_u32(*rows);
        blob.encode(&mut block_index);
        block.clear();
        *rows = 0;
        Ok(())
    };
    for (id, spec, rendered) in export.metadata() {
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
    let mut callers = FxHashMap::<u32, Vec<(Option<u32>, u64, u64)>>::default();
    let mut callees = FxHashMap::<u32, Vec<(u32, u64, u64)>>::default();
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
    let mut spec_ids = stats.keys().copied().collect::<Vec<_>>();
    spec_ids.sort_unstable();
    let scope_blobs = parallel::map(&spec_ids, workers, |spec| {
        let spec_stats = &stats[spec];
        let mut blob = Vec::new();
        blob.put_varint(spec_stats.count);
        blob.put_varint(spec_stats.total);
        blob.put_varint(spec_stats.children);
        let mut top = spec_stats.top.clone().into_sorted_vec();
        top.truncate(TOP_INSTANCES);
        blob.put_varint(top.len() as u64);
        let mut previous = 0;
        for Longest(facts) in &top {
            encode_instance(&mut blob, facts, previous);
            previous = facts.begin;
        }
        let mut spec_callers = callers.get(spec).cloned().unwrap_or_default();
        spec_callers.sort_unstable_by_key(|(parent, ..)| parent.map_or(0, |id| u64::from(id) + 1));
        blob.put_varint(spec_callers.len() as u64);
        for (parent, count, inclusive) in spec_callers {
            blob.put_varint(parent.map_or(0, |id| u64::from(id) + 1));
            blob.put_varint(count);
            blob.put_varint(inclusive);
        }
        let mut spec_callees = callees.get(spec).cloned().unwrap_or_default();
        spec_callees.sort_unstable_by_key(|(child, ..)| *child);
        blob.put_varint(spec_callees.len() as u64);
        for (child, count, inclusive) in spec_callees {
            blob.put_varint(u64::from(child));
            blob.put_varint(count);
            blob.put_varint(inclusive);
        }
        let has_rows = row_specs.contains(spec);
        blob.put_u8(u8::from(has_rows));
        if has_rows {
            blob.put_varint(spec_stats.row_count);
            blob.extend_from_slice(&spec_stats.rows);
        }
        let stored = deflate(&blob, compress);
        (stored, blob.len(), has_rows)
    });
    let scope_start = out.position;
    let mut scope_directory = Vec::new();
    let mut scope_raw = 0_u64;
    let mut scopes_with_rows = 0_u64;
    let mut instance_rows = 0_u64;
    for (spec, (stored, raw_len, has_rows)) in spec_ids.iter().zip(scope_blobs) {
        let blob = out.blob(&stored, raw_len)?;
        scope_raw += raw_len as u64;
        let spec_stats = &stats[spec];
        let big = !has_rows;
        scopes_with_rows += u64::from(has_rows);
        if has_rows {
            instance_rows += spec_stats.row_count;
        }
        let mut record = Vec::with_capacity(40);
        record.put_u32(*spec);
        record.put_u32(u32::from(has_rows) | (u32::from(big) << 1));
        record.put_u64(spec_stats.count);
        blob.encode(&mut record);
        scope_directory.push((*spec, record));
    }
    // The scope directory is paged too: a small block index, and blocks of
    // directory records stored with the blobs.
    let mut scope_index = Vec::new();
    for block in scope_directory.chunks(SCOPE_DIRECTORY_BLOCK) {
        let raw = block
            .iter()
            .flat_map(|(_, record)| record.iter().copied())
            .collect::<Vec<_>>();
        let stored = deflate(&raw, compress);
        let blob = out.blob(&stored, raw.len())?;
        scope_raw += raw.len() as u64;
        scope_index.put_u32(block[0].0);
        scope_index.put_u32(block[block.len() - 1].0);
        scope_index.put_u32(block.len() as u32);
        blob.encode(&mut scope_index);
    }
    let scope_directory = scope_index;
    sections.push(out.region(SectionKind::ScopeBlobs, scope_start, spec_ids.len() as u64));
    sizes.push(SectionSize {
        name: "ScopeBlobs".into(),
        stored_bytes: out.position - scope_start,
        raw_bytes: scope_raw,
        items: spec_ids.len() as u64,
    });

    // Overview level chunks.
    let levels_start = out.position;
    let mut level_directory = Vec::new();
    let mut levels = Vec::new();
    let mut level_raw = 0_u64;
    let mut chunk_count = 0_u64;
    for (level, &threshold) in thresholds.iter().enumerate() {
        let rows = level_rows
            .iter()
            .filter(|row| row.end == u64::MAX || row.end - row.begin >= threshold)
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
            let stored = deflate(&raw, compress);
            let blob = out.blob(&stored, raw.len())?;
            level_raw += raw.len() as u64;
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
    let gpu_name_count = input.gpu.map_or(0, |gpu| gpu.captured().0.len() as u64);
    let mut gpu_queue_count = 0_u64;
    let gpu_start = out.position;
    let mut gpu_raw = 0_u64;
    let mut gpu_page_count = 0_u64;
    if let Some(gpu) = input.gpu {
        let (names, captured) = gpu.captured();
        gpu_interval_count = captured.len() as u64;
        for name in names {
            gpu_names.put_text(name);
        }
        let mut by_queue = FxHashMap::<u32, Vec<u32>>::default();
        let mut frames = FxHashMap::<u32, (u64, u64, u64)>::default();
        for (sequence, interval) in captured.iter().enumerate() {
            by_queue
                .entry(interval.queue_id)
                .or_default()
                .push(sequence as u32);
            if let Some(frame) = interval.frame {
                let entry = frames.entry(frame).or_insert((u64::MAX, 0, 0));
                entry.0 = entry.0.min(interval.start_timestamp);
                entry.1 = entry.1.max(interval.end_timestamp);
                entry.2 += 1;
            }
        }
        let mut queues = by_queue.into_iter().collect::<Vec<_>>();
        queues.sort_unstable_by_key(|(queue, _)| *queue);
        gpu_queue_count = queues.len() as u64;
        for (queue, mut sequences) in queues {
            sequences.sort_unstable_by_key(|sequence| {
                (captured[*sequence as usize].start_timestamp, *sequence)
            });
            for page in sequences.chunks(GPU_PAGE_ROWS) {
                let mut raw = Vec::new();
                raw.put_varint(page.len() as u64);
                let mut previous = 0;
                for &sequence in page {
                    let interval = &captured[sequence as usize];
                    raw.put_varint(u64::from(sequence));
                    raw.put_varint(zigzag(interval.start_timestamp, previous));
                    previous = interval.start_timestamp;
                    raw.put_varint(zigzag(interval.end_timestamp, interval.start_timestamp));
                    raw.put_varint(interval.duration);
                    raw.put_u8(match interval.kind {
                        GpuTimelineIntervalKind::Work => 0,
                        GpuTimelineIntervalKind::Breadcrumb => 1,
                    });
                    raw.put_varint(interval.spec_id.map_or(0, |id| u64::from(id) + 1));
                    raw.put_varint(u64::from(interval.name_id));
                    raw.put_varint(interval.frame.map_or(0, |frame| u64::from(frame) + 1));
                }
                let stored = deflate(&raw, compress);
                let blob = out.blob(&stored, raw.len())?;
                gpu_raw += raw.len() as u64;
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
        for (frame, (begin, end, count)) in frames {
            gpu_frames.put_u32(frame);
            gpu_frames.put_u32(0);
            gpu_frames.put_u64(begin);
            gpu_frames.put_u64(end);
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
        (
            SectionKind::ScopeDirectory,
            scope_directory,
            spec_ids.len() as u64,
        ),
        (SectionKind::LevelDirectory, level_directory, chunk_count),
        (SectionKind::GpuNames, gpu_names, gpu_name_count),
        (SectionKind::GpuDirectory, gpu_directory, gpu_page_count),
        (SectionKind::GpuFrames, gpu_frames, gpu_queue_count),
    ];

    // Postings for frequent specs only.
    let big_specs = begin_counts
        .iter()
        .filter(|(_, count)| **count > u64::from(options.scope_row_cap))
        .map(|(spec, _)| *spec)
        .collect::<FxHashSet<_>>();
    let mut postings = FxHashMap::<u32, Vec<u32>>::default();
    let mut ordinal = 0_u32;
    for (_, pages) in &page_specs {
        for specs in pages {
            for spec in specs {
                if big_specs.contains(spec) {
                    postings.entry(*spec).or_default().push(ordinal);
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
    whole.push((
        SectionKind::PostingsDirectory,
        postings_directory,
        posting_specs.len() as u64,
    ));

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
        let (offset, len) = append_text(&mut text, message);
        records.put_u32(offset);
        records.put_u32(len);
    }
    records.extend_from_slice(&text);
    whole.push((SectionKind::Bookmarks, records, bookmarks.len() as u64));

    let mut points = annotations.log_points.iter().collect::<Vec<_>>();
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
        let (offset, len) = append_text(&mut text, category);
        records.put_u32(offset);
        records.put_u32(len);
        let (offset, len) = append_text(&mut text, format);
        records.put_u32(offset);
        records.put_u32(len);
    }
    records.extend_from_slice(&text);
    whole.push((SectionKind::LogPoints, records, points.len() as u64));
    let mut messages = annotations
        .log_messages
        .iter()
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
        let (offset, len) = append_text(&mut text, message);
        records.put_u32(offset);
        records.put_u32(len);
    }
    records.extend_from_slice(&text);
    whole.push((SectionKind::LogMessages, records, messages.len() as u64));

    let mut digest_error = None;
    if let Some(digest) = input.digest {
        match digest {
            Ok(digest) => whole.push((SectionKind::Digest, json_bytes(digest)?, 1)),
            Err(error) => digest_error = Some(error.clone()),
        }
    }
    if let Some(dashboard) = input.dashboard {
        whole.push((SectionKind::Dashboard, json_bytes(dashboard)?, 1));
    }
    if let Some(inventory) = input.inventory {
        whole.push((SectionKind::Inventory, json_bytes(inventory)?, 1));
    }

    let compressed = parallel::map(&whole, workers, |(_, raw, _)| deflate(raw, compress));
    for ((kind, raw, items), stored) in whole.iter().zip(compressed) {
        let entry = SectionEntry {
            kind: *kind,
            codec: if stored.len() < raw.len() {
                Codec::Lz4
            } else {
                Codec::Raw
            },
            offset: out.position,
            stored_len: stored.len() as u64,
            raw_len: raw.len() as u64,
            item_count: *items,
            checksum: checksum(&stored),
        };
        out.write(&stored)?;
        sizes.push(SectionSize {
            name: format!("{kind:?}"),
            stored_bytes: entry.stored_len,
            raw_bytes: entry.raw_len,
            items: *items,
        });
        sections.push(entry);
    }
    // Stored raw so a reader can fetch one spec's list with a range read.
    let postings_entry = out.section(
        SectionKind::PostingsData,
        &postings_data,
        posting_specs.len() as u64,
        false,
    )?;
    sizes.push(SectionSize {
        name: "PostingsData".into(),
        stored_bytes: postings_entry.stored_len,
        raw_bytes: postings_entry.raw_len,
        items: posting_specs.len() as u64,
    });
    sections.push(postings_entry);

    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        page_version: u32::from(PAGE_FORMAT_VERSION),
        builder: format!("utrace-parser {}", env!("CARGO_PKG_VERSION")),
        source: input.source.clone(),
        cycle_frequency: info.cycle_frequency,
        begin_cycle: info.begin_cycle,
        end_cycle: info.end_cycle,
        begin_count: info.total_interval_count,
        completed_scope_count: info.indexed_interval_count,
        dashboard_interval_count: input.dashboard_interval_count,
        page_count: directory.len() as u64,
        entry_count,
        page_merge: options.page_merge.max(1) as u32,
        scope_row_cap: options.scope_row_cap,
        sections,
        threads: manifest_threads,
        levels,
    };
    let manifest_offset = out.position;
    let manifest_region = encode_manifest_region(&manifest);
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
        compressed: options.compress,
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
        scope_count: spec_ids.len() as u64,
        scopes_with_rows,
        instance_rows,
        bookmarks_dropped: annotations.bookmarks_dropped,
        log_messages_dropped: annotations.log_messages_dropped,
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

fn append_text(text: &mut Vec<u8>, value: &str) -> (u32, u32) {
    let offset = text.len() as u32;
    text.extend_from_slice(value.as_bytes());
    (offset, value.len() as u32)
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
        let mut cursor = 0;
        let mut previous = 0;
        for row in &rows {
            assert_eq!(
                decode_instance_raw(&bytes, &mut cursor, &mut previous).as_ref(),
                Some(row)
            );
        }
    }
}
