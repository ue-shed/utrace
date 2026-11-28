//! Build an index from a trace: one decode pass, then a streaming write.

use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use rustc_hash::FxHashMap;
use serde::Serialize;

use super::IndexError;
use super::format::{
    Codec, DirectoryEntry, FORMAT_VERSION, Manifest, NO_TEXT, PutLe, SAMPLE_WINDOW_BYTES,
    SAMPLE_WINDOWS, SectionEntry, SectionKind, SourceRecord, ThreadEntry, checksum,
    encode_directory_entry, encode_header, encode_manifest, encode_trailer,
};
use super::source::{FileSource, RangeSource};
use crate::utrace::{
    CpuMonotonicTimelineIndex, DashboardOptions, LogVerbosity, ProgressiveDashboardSession,
    SourceFingerprint, SourceIdentity, TraceDashboard,
};
use crate::utrace_digest::{TimestampedAnnotations, timestamped_annotations};
use crate::utrace_monotonic_timeline::persist::{
    encode_page_body, for_each_page_timer, page_facts,
};
use crate::utrace_progress::ProgressiveFrameTiming;

const READ_CHUNK_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuildOptions {
    /// LZ4-compress pages and sections when that makes them smaller.
    pub compress: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self { compress: true }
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
    pub thread_count: u64,
    pub page_count: u64,
    pub begin_count: u64,
    pub completed_scope_count: u64,
    pub dashboard_interval_count: u64,
    pub frame_count: u64,
    pub bookmark_count: u64,
    pub log_message_count: u64,
    /// Annotations beyond the collector's retention caps.
    pub bookmarks_dropped: u64,
    pub log_messages_dropped: u64,
    pub sizes: Vec<SectionSize>,
    pub decode_ms: f64,
    pub finish_ms: f64,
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
    pub(crate) timeline: CpuMonotonicTimelineIndex,
    pub(crate) annotations: TimestampedAnnotations,
    pub(crate) decode_ms: f64,
    pub(crate) finish_ms: f64,
}

/// Decode a trace file once: stream it through a progressive session with
/// the exact CPU timeline, collect annotations, and finish the dashboard.
pub(crate) fn decode_trace(path: &Path) -> Result<Decoded, IndexError> {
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
    let mut annotations = None;
    let (dashboard, _inventory, timeline, _gpu) = session
        .finish_with_monotonic_timeline_index_observed(&mut |_| {}, &mut |header, decoded| {
            annotations = Some(timestamped_annotations(header, decoded)?);
            Ok(())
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
        timeline,
        annotations: annotations.expect("stream observer ran"),
        decode_ms,
        finish_ms,
    })
}

/// Build `output` from the trace at `trace`. The index is written to a
/// temporary file and renamed into place.
pub fn build_index(
    trace: &Path,
    output: &Path,
    options: BuildOptions,
) -> Result<BuildReport, IndexError> {
    let decoded = decode_trace(trace)?;
    let started = Instant::now();
    let mut temporary = output.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let file = File::create(&temporary)?;
    let written = write_index(&decoded.write_input(), options, BufWriter::new(file));
    let mut report = match written {
        Ok(report) => report,
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
    };
    std::fs::rename(&temporary, output)?;
    report.index_path = output.to_string_lossy().into_owned();
    report.decode_ms = decoded.decode_ms;
    report.finish_ms = decoded.finish_ms;
    report.write_ms = started.elapsed().as_secs_f64() * 1_000.0;
    Ok(report)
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

    /// Write a section, LZ4-compressed when allowed and smaller.
    fn section(
        &mut self,
        kind: SectionKind,
        raw: &[u8],
        item_count: u64,
        compress: bool,
    ) -> io::Result<SectionEntry> {
        let compressed = compress.then(|| lz4_flex::block::compress(raw));
        let (codec, stored) = match &compressed {
            Some(compressed) if compressed.len() < raw.len() => (Codec::Lz4, compressed.as_slice()),
            _ => (Codec::Raw, raw),
        };
        let entry = SectionEntry {
            kind,
            codec,
            offset: self.position,
            stored_len: stored.len() as u64,
            raw_len: raw.len() as u64,
            item_count,
            checksum: checksum(stored),
        };
        self.write(stored)?;
        Ok(entry)
    }
}

/// Everything the writer serializes.
pub(crate) struct WriteInput<'a> {
    pub(crate) source: &'a SourceRecord,
    pub(crate) timeline: &'a CpuMonotonicTimelineIndex,
    pub(crate) thread_names: FxHashMap<u32, &'a str>,
    pub(crate) frames: &'a [ProgressiveFrameTiming],
    pub(crate) annotations: &'a TimestampedAnnotations,
    pub(crate) dashboard_interval_count: u64,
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
        }
    }
}

/// Serialize a decoded trace. Pages stream straight to `out`.
pub(crate) fn write_index<W: Write>(
    input: &WriteInput<'_>,
    options: BuildOptions,
    out: W,
) -> Result<BuildReport, IndexError> {
    let export = input.timeline.export();
    let info = export.info();
    let mut out = Positioned {
        inner: out,
        position: 0,
    };
    out.write(&encode_header())?;
    let thread_names = &input.thread_names;
    let mut directory = Vec::new();
    let mut threads = Vec::new();
    let mut postings = FxHashMap::<u32, Vec<u32>>::default();
    let mut begin_counts = FxHashMap::<u32, u64>::default();
    let mut body = Vec::new();
    let mut page_specs = Vec::new();
    let mut page_stored = 0_u64;
    let mut page_raw = 0_u64;
    let mut entry_count = 0_u64;
    for thread in export.threads() {
        let first_page = u32::try_from(directory.len())
            .map_err(|_| IndexError::ResourceLimit("index exceeds u32::MAX pages".into()))?;
        for page in thread.pages {
            let ordinal = directory.len() as u32;
            let facts = page_facts(page)?;
            body.clear();
            encode_page_body(page, &mut body);
            let raw_len = u32::try_from(body.len())
                .ok()
                .filter(|len| *len <= super::format::MAX_PAGE_RAW_BYTES)
                .ok_or_else(|| IndexError::ResourceLimit("page exceeds the size limit".into()))?;
            let compressed = options
                .compress
                .then(|| lz4_flex::block::compress(&body))
                .filter(|compressed| compressed.len() < body.len());
            let stored = compressed.as_deref().unwrap_or(&body);
            directory.push(DirectoryEntry {
                begin_cycle: facts.begin_cycle,
                end_cycle: facts.end_cycle,
                offset: out.position,
                stored_len: stored.len() as u32,
                raw_len,
                entry_count: facts.entry_count,
                begin_count: facts.begin_count,
                stack_depth: facts.stack_depth,
                checksum: checksum(stored),
            });
            out.write(stored)?;
            page_stored += stored.len() as u64;
            page_raw += u64::from(raw_len);
            entry_count += u64::from(facts.entry_count);
            page_specs.clear();
            for_each_page_timer(page, |timer, began| {
                let spec_id = export.resolve_spec(timer);
                page_specs.push(spec_id);
                if began {
                    *begin_counts.entry(spec_id).or_default() += 1;
                }
            });
            page_specs.sort_unstable();
            page_specs.dedup();
            for spec_id in &page_specs {
                postings.entry(*spec_id).or_default().push(ordinal);
            }
        }
        let pages = &directory[first_page as usize..];
        threads.push(ThreadEntry {
            thread_id: thread.thread_id,
            name: thread_names
                .get(&u32::from(thread.thread_id))
                .map_or_else(String::new, |name| (*name).to_owned()),
            first_page,
            page_count: pages.len() as u32,
            completed_scope_count: thread.completed_scope_count,
            begin_cycle: pages.first().map_or(0, |page| page.begin_cycle),
            end_cycle: pages.last().map_or(0, |page| page.end_cycle),
        });
    }

    let compress = options.compress;
    let mut sections = Vec::new();
    sections.push(out.section(SectionKind::Strings, export.strings(), 0, compress)?);
    let mut specs = Vec::new();
    let mut spec_count = 0;
    for (id, offset, len) in export.specs() {
        specs.put_u32(id);
        specs.put_u32(offset);
        specs.put_u32(len);
        spec_count += 1;
    }
    sections.push(out.section(SectionKind::SpecCatalog, &specs, spec_count, compress)?);
    let mut metadata = Vec::new();
    let mut metadata_count = 0;
    for (id, spec_id, name) in export.metadata() {
        metadata.put_u32(id);
        metadata.put_u32(spec_id);
        let (offset, len) = name.unwrap_or((NO_TEXT, 0));
        metadata.put_u32(offset);
        metadata.put_u32(len);
        metadata_count += 1;
    }
    sections.push(out.section(
        SectionKind::MetadataCatalog,
        &metadata,
        metadata_count,
        compress,
    )?);
    let mut directory_bytes = Vec::with_capacity(directory.len() * 48);
    for entry in &directory {
        encode_directory_entry(entry, &mut directory_bytes);
    }
    sections.push(out.section(
        SectionKind::PageDirectory,
        &directory_bytes,
        directory.len() as u64,
        compress,
    )?);

    let mut spec_ids = postings.keys().copied().collect::<Vec<_>>();
    spec_ids.sort_unstable();
    let mut postings_directory = Vec::new();
    let mut postings_data = Vec::new();
    for spec_id in &spec_ids {
        let pages = &postings[spec_id];
        let offset = postings_data.len() as u64;
        let mut previous = 0_u32;
        for (index, page) in pages.iter().enumerate() {
            let delta = if index == 0 { *page } else { page - previous };
            append_varint(&mut postings_data, u64::from(delta));
            previous = *page;
        }
        postings_directory.put_u32(*spec_id);
        postings_directory.put_u32(pages.len() as u32);
        postings_directory.put_u64(offset);
        postings_directory.put_u32((postings_data.len() as u64 - offset) as u32);
        postings_directory.put_u64(begin_counts.get(spec_id).copied().unwrap_or(0));
    }
    sections.push(out.section(
        SectionKind::PostingsDirectory,
        &postings_directory,
        spec_ids.len() as u64,
        compress,
    )?);
    // Stored raw so a reader can fetch one spec's list with a range read.
    sections.push(out.section(
        SectionKind::PostingsData,
        &postings_data,
        spec_ids.len() as u64,
        false,
    )?);

    let mut frames = input.frames.to_vec();
    frames.sort_by_key(|frame| (frame.frame_type, frame.begin_cycle, frame.frame_number));
    let mut frame_bytes = Vec::with_capacity(frames.len() * 32);
    for frame in &frames {
        frame_bytes.put_u64(frame.frame_number);
        frame_bytes.put_u64(frame.begin_cycle);
        frame_bytes.put_u64(frame.end_cycle);
        frame_bytes.put_u8(frame.frame_type);
        frame_bytes.extend_from_slice(&[0; 7]);
    }
    sections.push(out.section(
        SectionKind::Frames,
        &frame_bytes,
        frames.len() as u64,
        compress,
    )?);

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
    sections.push(out.section(
        SectionKind::Bookmarks,
        &records,
        bookmarks.len() as u64,
        compress,
    )?);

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
    sections.push(out.section(
        SectionKind::LogPoints,
        &records,
        points.len() as u64,
        compress,
    )?);
    let mut messages = annotations
        .log_messages
        .iter()
        .filter_map(|(cycle, point)| point_index.get(point).map(|index| (*cycle, *index)))
        .collect::<Vec<_>>();
    messages.sort_by_key(|(cycle, _)| *cycle);
    let mut records = Vec::with_capacity(messages.len() * 12);
    for (cycle, index) in &messages {
        records.put_u64(*cycle);
        records.put_u32(*index);
    }
    sections.push(out.section(
        SectionKind::LogMessages,
        &records,
        messages.len() as u64,
        compress,
    )?);

    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        experimental: true,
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
        sections,
        threads,
    };
    let manifest_offset = out.position;
    let manifest_bytes = encode_manifest(&manifest);
    out.write(&manifest_bytes)?;
    out.write(&encode_trailer(manifest_offset, &manifest_bytes))?;
    out.inner.flush()?;

    let mut sizes = vec![SectionSize {
        name: "pages".into(),
        stored_bytes: page_stored,
        raw_bytes: page_raw,
        items: directory.len() as u64,
    }];
    sizes.extend(manifest.sections.iter().map(|section| SectionSize {
        name: format!("{:?}", section.kind),
        stored_bytes: section.stored_len,
        raw_bytes: section.raw_len,
        items: section.item_count,
    }));
    sizes.push(SectionSize {
        name: "manifest+header+trailer".into(),
        stored_bytes: manifest_bytes.len() as u64 + 16 + 32,
        raw_bytes: manifest_bytes.len() as u64 + 16 + 32,
        items: manifest.threads.len() as u64,
    });
    Ok(BuildReport {
        index_path: String::new(),
        source_bytes: input.source.bytes,
        index_bytes: out.position,
        compressed: options.compress,
        thread_count: manifest.threads.len() as u64,
        page_count: manifest.page_count,
        begin_count: manifest.begin_count,
        completed_scope_count: manifest.completed_scope_count,
        dashboard_interval_count: manifest.dashboard_interval_count,
        frame_count: frames.len() as u64,
        bookmark_count: bookmarks.len() as u64,
        log_message_count: messages.len() as u64,
        sizes,
        bookmarks_dropped: annotations.bookmarks_dropped,
        log_messages_dropped: annotations.log_messages_dropped,
        decode_ms: 0.0,
        finish_ms: 0.0,
        write_ms: 0.0,
    })
}

fn append_text(text: &mut Vec<u8>, value: &str) -> (u32, u32) {
    let offset = text.len() as u32;
    text.extend_from_slice(value.as_bytes());
    (offset, value.len() as u32)
}

fn append_varint(output: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        output.push((value as u8) | 0x80);
        value >>= 7;
    }
    output.push(value as u8);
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
