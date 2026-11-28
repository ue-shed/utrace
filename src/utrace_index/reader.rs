//! Range-reading index reader.
//!
//! Opening reads only the tail (trailer and manifest). Catalogs, the page
//! directory, postings and other sections load on first use, and pages load
//! per query. Every read goes through the caller's [`RangeSource`].

use std::cell::{Cell, OnceCell};
use std::path::Path;
use std::time::Instant;

use serde::Serialize;
use uasset_parser::Reader;

use super::IndexError;
use super::format::{
    BOOKMARK_RECORD_LEN, Codec, DIRECTORY_ENTRY_LEN, DirectoryEntry, FRAME_RECORD_LEN,
    LOG_MESSAGE_RECORD_LEN, LOG_POINT_RECORD_LEN, METADATA_RECORD_LEN, Manifest, NO_TEXT,
    POSTINGS_ENTRY_LEN, PostingsEntry, SPEC_RECORD_LEN, SectionEntry, SectionKind, TRAILER_LEN,
    ThreadEntry, checksum, decode_directory_entry, decode_manifest, decode_trailer,
    manifest_limits,
};
use super::model::{
    BookmarkRow, BookmarksResult, CycleRange, FrameRecord, FrameType, LogRow, LogsResult,
    MAX_ROW_LIMIT, cycles_ms,
};
use super::source::{FileSource, RangeSource};
use crate::utrace::{CpuTimelineQuery, CpuTimelineQueryResult, LogVerbosity};
use crate::utrace_monotonic_timeline::Page;
use crate::utrace_monotonic_timeline::persist::{
    LoadedCatalog, PartialThread, aggregate_loaded, decode_page_body, query_loaded,
};
use crate::utrace_timeline::CpuTimelineIndexInfo;
use crate::utrace_timer_stats::{CpuTimerStatsQuery, CpuTimerStatsResult};

/// How the source trace was compared with the identity an index recorded.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SourceCheckMode {
    /// Length plus 17 sampled 4 KiB windows (about 68 KiB read).
    Sampled,
    /// FNV-1a over every byte.
    Full,
    /// No trace was available to compare.
    Skipped,
}

/// Outcome of a successful source check.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SourceCheck {
    pub mode: SourceCheckMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// `(offset, length)` of a string in a section's text blob.
type TextRef = (u32, u32);

/// `(cycle, message)` rows and their text blob.
type LoadedBookmarks = (Vec<(u64, TextRef)>, Vec<u8>);

pub(crate) struct LoadedLogs {
    /// `(verbosity, category, format)` per log point.
    points: Vec<(LogVerbosity, TextRef, TextRef)>,
    messages: Vec<(u64, u32)>,
    text: Vec<u8>,
}

/// Wall time a reader spent in each phase, cumulative since open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct ReadProfile {
    /// Waiting for the range source.
    pub fetch_ms: f64,
    /// Checksumming, LZ4 inflation and page body decoding.
    pub page_decode_ms: f64,
    /// Checksumming, inflating and decoding sections (catalogs, directory).
    pub section_decode_ms: f64,
}

impl ReadProfile {
    #[must_use]
    pub fn since(self, earlier: Self) -> Self {
        Self {
            fetch_ms: self.fetch_ms - earlier.fetch_ms,
            page_decode_ms: self.page_decode_ms - earlier.page_decode_ms,
            section_decode_ms: self.section_decode_ms - earlier.section_decode_ms,
        }
    }
}

/// An opened index. Sections are cached after their first load.
pub struct TraceIndex<S> {
    profile: Cell<ReadProfile>,
    source: S,
    file_len: u64,
    manifest: Manifest,
    info: CpuTimelineIndexInfo,
    catalog: OnceCell<LoadedCatalog>,
    directory: OnceCell<Vec<DirectoryEntry>>,
    postings: OnceCell<Vec<PostingsEntry>>,
    frames: OnceCell<Vec<FrameRecord>>,
    bookmarks: OnceCell<LoadedBookmarks>,
    logs: OnceCell<LoadedLogs>,
}

impl<S: RangeSource> TraceIndex<S> {
    /// Read the trailer and manifest (two requests). No page or section is read.
    pub fn open(source: S) -> Result<Self, IndexError> {
        let file_len = source.len();
        if file_len < super::format::HEADER_LEN + TRAILER_LEN as u64 {
            return Err(IndexError::NotAnIndex);
        }
        // Two exact reads: the trailer, then the manifest it locates. A
        // speculative larger tail read would save a round trip but could
        // touch page bytes in small indexes.
        let tail = source.read_range(file_len - TRAILER_LEN as u64, TRAILER_LEN)?;
        let trailer = decode_trailer(&tail, file_len)?;
        let manifest_bytes =
            source.read_range(trailer.manifest_offset, trailer.manifest_len as usize)?;
        if checksum(&manifest_bytes) != trailer.manifest_checksum {
            return Err(IndexError::malformed(
                "manifest",
                "checksum does not match the trailer",
            ));
        }
        let manifest = decode_manifest(&manifest_bytes, file_len)?;
        let info = CpuTimelineIndexInfo {
            source_bytes: manifest.source.bytes,
            source_fingerprint: manifest.source.fingerprint,
            cycle_frequency: manifest.cycle_frequency,
            total_interval_count: manifest.begin_count,
            indexed_interval_count: manifest.completed_scope_count,
            truncated: false,
            begin_cycle: manifest.begin_cycle,
            end_cycle: manifest.end_cycle,
        };
        Ok(Self {
            profile: Cell::new(ReadProfile::default()),
            source,
            file_len,
            manifest,
            info,
            catalog: OnceCell::new(),
            directory: OnceCell::new(),
            postings: OnceCell::new(),
            frames: OnceCell::new(),
            bookmarks: OnceCell::new(),
            logs: OnceCell::new(),
        })
    }

    /// Cumulative phase timings of this reader.
    pub fn profile(&self) -> ReadProfile {
        self.profile.get()
    }

    fn charge(&self, started: Instant, phase: impl FnOnce(&mut ReadProfile) -> &mut f64) {
        let mut profile = self.profile.get();
        *phase(&mut profile) += started.elapsed().as_secs_f64() * 1_000.0;
        self.profile.set(profile);
    }

    fn fetch(&self, ranges: &[(u64, usize)]) -> std::io::Result<Vec<Vec<u8>>> {
        let started = Instant::now();
        let fetched = self.source.read_ranges(ranges);
        self.charge(started, |profile| &mut profile.fetch_ms);
        fetched
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    pub(crate) fn info(&self) -> &CpuTimelineIndexInfo {
        &self.info
    }

    pub(crate) fn frequency(&self) -> Option<u64> {
        self.manifest.cycle_frequency
    }

    fn incomplete(&self) -> bool {
        self.manifest.completed_scope_count < self.manifest.begin_count
    }

    /// Compare the recorded source identity with the trace at `path`.
    pub fn check_source(
        &self,
        path: &Path,
        mode: SourceCheckMode,
    ) -> Result<SourceCheck, IndexError> {
        let display = path.to_string_lossy().into_owned();
        let (expected_hash, actual_bytes, actual_hash) = match mode {
            SourceCheckMode::Skipped => {
                return Ok(SourceCheck { mode, path: None });
            }
            SourceCheckMode::Sampled => {
                let trace = FileSource::open(path)?;
                (
                    self.manifest.source.sample_hash,
                    trace.len(),
                    super::build::sample_hash(&trace)?,
                )
            }
            SourceCheckMode::Full => {
                let identity = super::build::full_identity(path)?;
                (
                    self.manifest.source.fingerprint,
                    identity.source_bytes,
                    identity.fingerprint,
                )
            }
        };
        if actual_bytes != self.manifest.source.bytes || actual_hash != expected_hash {
            return Err(IndexError::Stale(Box::new(super::StaleSource {
                path: display,
                check: mode,
                expected_bytes: self.manifest.source.bytes,
                actual_bytes,
                expected_hash,
                actual_hash,
            })));
        }
        Ok(SourceCheck {
            mode,
            path: Some(display),
        })
    }

    /// Read, verify and inflate several sections in one round trip. Sections
    /// absent from the manifest come back as `None`.
    fn read_sections(&self, kinds: &[SectionKind]) -> Result<Vec<Option<Vec<u8>>>, IndexError> {
        let entries = kinds
            .iter()
            .map(|kind| self.manifest.section(*kind))
            .collect::<Vec<_>>();
        let ranges = entries
            .iter()
            .flatten()
            .map(|entry| (entry.offset, entry.stored_len as usize))
            .collect::<Vec<_>>();
        let mut stored = if ranges.is_empty() {
            Vec::new()
        } else {
            self.fetch(&ranges)?
        }
        .into_iter();
        entries
            .into_iter()
            .map(|entry| {
                entry
                    .map(|entry| {
                        let bytes = stored.next().ok_or_else(|| {
                            IndexError::malformed("source", "range source returned too few ranges")
                        })?;
                        let started = Instant::now();
                        let inflated = inflate_section(entry, bytes);
                        self.charge(started, |profile| &mut profile.section_decode_ms);
                        inflated
                    })
                    .transpose()
            })
            .collect()
    }

    fn require(kind: SectionKind, bytes: Option<Vec<u8>>) -> Result<Vec<u8>, IndexError> {
        bytes.ok_or_else(|| IndexError::malformed("manifest", format!("missing {kind:?} section")))
    }

    /// Load the catalogs and the page directory together, once.
    pub(crate) fn load_core(&self) -> Result<(&LoadedCatalog, &[DirectoryEntry]), IndexError> {
        if self.catalog.get().is_none() || self.directory.get().is_none() {
            let mut kinds = Vec::new();
            if self.catalog.get().is_none() {
                kinds.extend([
                    SectionKind::Strings,
                    SectionKind::SpecCatalog,
                    SectionKind::MetadataCatalog,
                ]);
            }
            if self.directory.get().is_none() {
                kinds.push(SectionKind::PageDirectory);
            }
            let fetched = self.read_sections(&kinds)?;
            let started = Instant::now();
            let mut sections = fetched.into_iter().zip(kinds);
            if self.catalog.get().is_none() {
                let (strings, _) = sections.next().expect("requested strings");
                let (specs, _) = sections.next().expect("requested specs");
                let (metadata, _) = sections.next().expect("requested metadata");
                let catalog = self.decode_catalog(
                    Self::require(SectionKind::Strings, strings)?,
                    Self::require(SectionKind::SpecCatalog, specs)?,
                    Self::require(SectionKind::MetadataCatalog, metadata)?,
                )?;
                let _ = self.catalog.set(catalog);
            }
            if self.directory.get().is_none() {
                let (directory, kind) = sections.next().expect("requested directory");
                let directory = self.decode_directory(&Self::require(kind, directory)?)?;
                let _ = self.directory.set(directory);
            }
            self.charge(started, |profile| &mut profile.section_decode_ms);
        }
        Ok((
            self.catalog.get().expect("catalog loaded"),
            self.directory.get().expect("directory loaded"),
        ))
    }

    fn decode_catalog(
        &self,
        strings: Vec<u8>,
        specs: Vec<u8>,
        metadata: Vec<u8>,
    ) -> Result<LoadedCatalog, IndexError> {
        let spec_count = fixed_count(&specs, SPEC_RECORD_LEN, "SpecCatalog")?;
        let mut reader = Reader::with_limits(&specs, manifest_limits(specs.len()));
        let mut spec_rows = Vec::with_capacity(spec_count);
        for _ in 0..spec_count {
            spec_rows.push((
                reader.read_u32("Spec.Id")?,
                reader.read_u32("Spec.NameOffset")?,
                reader.read_u32("Spec.NameLen")?,
            ));
        }
        let metadata_count = fixed_count(&metadata, METADATA_RECORD_LEN, "MetadataCatalog")?;
        let mut reader = Reader::with_limits(&metadata, manifest_limits(metadata.len()));
        let mut metadata_rows = Vec::with_capacity(metadata_count);
        for _ in 0..metadata_count {
            let id = reader.read_u32("Metadata.Id")?;
            let spec_id = reader.read_u32("Metadata.SpecId")?;
            let offset = reader.read_u32("Metadata.NameOffset")?;
            let len = reader.read_u32("Metadata.NameLen")?;
            metadata_rows.push((id, spec_id, (offset != NO_TEXT).then_some((offset, len))));
        }
        Ok(LoadedCatalog::new(spec_rows, metadata_rows, strings)?)
    }

    fn decode_directory(&self, bytes: &[u8]) -> Result<Vec<DirectoryEntry>, IndexError> {
        let count = fixed_count(bytes, DIRECTORY_ENTRY_LEN, "PageDirectory")?;
        if count as u64 != self.manifest.page_count {
            return Err(IndexError::malformed(
                "PageDirectory",
                "entry count disagrees with the manifest",
            ));
        }
        let mut reader = Reader::with_limits(bytes, manifest_limits(bytes.len()));
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            entries.push(decode_directory_entry(&mut reader, self.file_len)?);
        }
        Ok(entries)
    }

    pub(crate) fn catalog(&self) -> Result<&LoadedCatalog, IndexError> {
        Ok(self.load_core()?.0)
    }

    pub(crate) fn directory(&self) -> Result<&[DirectoryEntry], IndexError> {
        Ok(self.load_core()?.1)
    }

    pub(crate) fn threads(&self) -> &[ThreadEntry] {
        &self.manifest.threads
    }

    /// Fetch, verify and decode pages by global ordinal in one round trip.
    pub(crate) fn load_pages(&self, ordinals: &[usize]) -> Result<Vec<Page>, IndexError> {
        if ordinals.is_empty() {
            return Ok(Vec::new());
        }
        let directory = self.directory()?;
        let entries = ordinals
            .iter()
            .map(|&ordinal| {
                directory.get(ordinal).copied().ok_or_else(|| {
                    IndexError::malformed("PageDirectory", "page ordinal out of range")
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let ranges = entries
            .iter()
            .map(|entry| (entry.offset, entry.stored_len as usize))
            .collect::<Vec<_>>();
        let stored = self.fetch(&ranges)?;
        if stored.len() != entries.len() {
            return Err(IndexError::malformed(
                "source",
                "range source returned the wrong number of ranges",
            ));
        }
        let started = Instant::now();
        let pages = entries
            .iter()
            .zip(stored)
            .map(|(entry, bytes)| decode_stored_page(entry, bytes))
            .collect();
        self.charge(started, |profile| &mut profile.page_decode_ms);
        pages
    }

    /// Page ordinals of a thread that a range walk over `[start, end]` needs:
    /// the page containing `start` up to the last page beginning at or
    /// before `end`, as the in-memory timeline visits them.
    pub(crate) fn window(
        &self,
        thread: &ThreadEntry,
        start_cycle: u64,
        end_cycle: u64,
    ) -> Result<std::ops::Range<usize>, IndexError> {
        let directory = self.directory()?;
        let first = thread.first_page as usize;
        let pages = directory
            .get(first..first + thread.page_count as usize)
            .ok_or_else(|| IndexError::malformed("Thread", "pages are outside the directory"))?;
        if pages.is_empty() {
            return Ok(first..first);
        }
        let begin = pages
            .partition_point(|page| page.begin_cycle <= start_cycle)
            .saturating_sub(1);
        let end = pages[begin..]
            .iter()
            .position(|page| page.begin_cycle > end_cycle)
            .map_or(pages.len(), |offset| begin + offset.max(1));
        Ok(first + begin..first + end)
    }

    fn range_threads(
        &self,
        thread_filter: Option<u16>,
        start_cycle: u64,
        end_cycle: u64,
    ) -> Result<Vec<PartialThread>, IndexError> {
        let mut windows = Vec::new();
        for thread in &self.manifest.threads {
            if thread_filter.is_some_and(|wanted| wanted != thread.thread_id) {
                continue;
            }
            windows.push((
                thread.thread_id,
                self.window(thread, start_cycle, end_cycle)?,
            ));
        }
        let ordinals = windows
            .iter()
            .flat_map(|(_, window)| window.clone())
            .collect::<Vec<_>>();
        let mut pages = self.load_pages(&ordinals)?.into_iter();
        Ok(windows
            .into_iter()
            .map(|(thread_id, window)| PartialThread {
                thread_id,
                pages: pages.by_ref().take(window.len()).collect(),
            })
            .collect())
    }

    fn query_bounds(&self, start: Option<u64>, end: Option<u64>) -> (u64, u64) {
        let start = start.or(self.info.begin_cycle).unwrap_or(0);
        let end = end.or(self.info.end_cycle).unwrap_or(start);
        (start, end)
    }

    /// CPU intervals in a range, as `CpuMonotonicTimelineIndex::query`
    /// (or `query_overview` when `overview`) returns them.
    pub fn intervals(
        &self,
        query: &CpuTimelineQuery,
        overview: bool,
    ) -> Result<CpuTimelineQueryResult, IndexError> {
        let (start, end) = self.query_bounds(query.start_cycle, query.end_cycle);
        let catalog = self.catalog()?;
        let threads = if start > end {
            Vec::new()
        } else {
            self.range_threads(query.thread_id, start, end)?
        };
        Ok(query_loaded(
            catalog,
            &self.info,
            self.incomplete(),
            threads,
            query,
            overview,
        )?)
    }

    /// Timer statistics for a range, as
    /// `CpuMonotonicTimelineIndex::aggregate_timers` returns them.
    pub fn timer_stats(
        &self,
        query: &CpuTimerStatsQuery,
    ) -> Result<CpuTimerStatsResult, IndexError> {
        let (start, end) = self.query_bounds(query.start_cycle, query.end_cycle);
        let catalog = self.catalog()?;
        let threads = if start >= end {
            Vec::new()
        } else {
            self.range_threads(query.thread_id, start, end)?
        };
        Ok(aggregate_loaded(
            catalog,
            &self.info,
            self.incomplete(),
            threads,
            query,
        )?)
    }

    pub(crate) fn postings_directory(&self) -> Result<&[PostingsEntry], IndexError> {
        if let Some(postings) = self.postings.get() {
            return Ok(postings);
        }
        let bytes = Self::require(
            SectionKind::PostingsDirectory,
            self.read_sections(&[SectionKind::PostingsDirectory])?
                .pop()
                .flatten(),
        )?;
        let count = fixed_count(&bytes, POSTINGS_ENTRY_LEN, "PostingsDirectory")?;
        let data_len = self
            .manifest
            .section(SectionKind::PostingsData)
            .map_or(0, |section| section.raw_len);
        let mut reader = Reader::with_limits(&bytes, manifest_limits(bytes.len()));
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let entry = PostingsEntry {
                spec_id: reader.read_u32("Postings.SpecId")?,
                page_count: reader.read_u32("Postings.PageCount")?,
                offset: reader.read_u64("Postings.Offset")?,
                len: reader.read_u32("Postings.Len")?,
                begin_count: reader.read_u64("Postings.BeginCount")?,
            };
            if entry
                .offset
                .checked_add(u64::from(entry.len))
                .is_none_or(|end| end > data_len)
                || u64::from(entry.page_count) > self.manifest.page_count
            {
                return Err(IndexError::malformed(
                    "PostingsDirectory",
                    "postings location is invalid",
                ));
            }
            entries.push(entry);
        }
        if entries
            .windows(2)
            .any(|pair| pair[0].spec_id >= pair[1].spec_id)
        {
            return Err(IndexError::malformed(
                "PostingsDirectory",
                "spec ids are not sorted",
            ));
        }
        let _ = self.postings.set(entries);
        Ok(self.postings.get().expect("postings loaded"))
    }

    /// Sorted, distinct page ordinals listing any of `entries`, read in one
    /// round trip. The postings data section is stored raw for range reads.
    pub(crate) fn postings_pages(
        &self,
        entries: &[PostingsEntry],
    ) -> Result<Vec<usize>, IndexError> {
        let Some(section) = self.manifest.section(SectionKind::PostingsData) else {
            return Err(IndexError::malformed("manifest", "missing postings data"));
        };
        if section.codec != Codec::Raw {
            return Err(IndexError::malformed(
                "PostingsData",
                "postings data must be stored raw",
            ));
        }
        let ranges = entries
            .iter()
            .filter(|entry| entry.len > 0)
            .map(|entry| (section.offset + entry.offset, entry.len as usize))
            .collect::<Vec<_>>();
        let lists = if ranges.is_empty() {
            Vec::new()
        } else {
            self.fetch(&ranges)?
        };
        let mut pages = Vec::new();
        for (entry, bytes) in entries.iter().filter(|entry| entry.len > 0).zip(lists) {
            let mut cursor = 0;
            let mut ordinal = 0_u64;
            let mut first = true;
            for _ in 0..entry.page_count {
                let delta = read_varint(&bytes, &mut cursor).ok_or_else(|| {
                    IndexError::malformed("PostingsData", "postings list is truncated")
                })?;
                ordinal = if first {
                    delta
                } else {
                    ordinal
                        .checked_add(delta)
                        .filter(|_| delta > 0)
                        .ok_or_else(|| {
                            IndexError::malformed("PostingsData", "postings are not increasing")
                        })?
                };
                first = false;
                if ordinal >= self.manifest.page_count {
                    return Err(IndexError::malformed(
                        "PostingsData",
                        "postings page is out of range",
                    ));
                }
                pages.push(ordinal as usize);
            }
            if cursor != bytes.len() {
                return Err(IndexError::malformed(
                    "PostingsData",
                    "postings list has trailing bytes",
                ));
            }
        }
        pages.sort_unstable();
        pages.dedup();
        Ok(pages)
    }

    /// Every frame of every type, sorted by type then begin cycle.
    pub fn frames(&self) -> Result<&[FrameRecord], IndexError> {
        if let Some(frames) = self.frames.get() {
            return Ok(frames);
        }
        let bytes = self
            .read_sections(&[SectionKind::Frames])?
            .pop()
            .flatten()
            .unwrap_or_default();
        let count = fixed_count(&bytes, FRAME_RECORD_LEN, "Frames")?;
        let mut reader = Reader::with_limits(&bytes, manifest_limits(bytes.len()));
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            let frame_number = reader.read_u64("Frame.Number")?;
            let begin_cycle = reader.read_u64("Frame.BeginCycle")?;
            let end_cycle = reader.read_u64("Frame.EndCycle")?;
            let frame_type = FrameType::from_wire(reader.read_u8("Frame.Type")?);
            reader.skip(7, "Frame.Padding")?;
            let duration_cycles = end_cycle.saturating_sub(begin_cycle);
            frames.push(FrameRecord {
                frame_type,
                frame_number,
                begin_cycle,
                end_cycle,
                duration_cycles,
                duration_ms: cycles_ms(duration_cycles, self.frequency()),
            });
        }
        let _ = self.frames.set(frames);
        Ok(self.frames.get().expect("frames loaded"))
    }

    /// Bookmarks in a range (all when `None`), in cycle order.
    pub fn bookmarks(
        &self,
        range: Option<CycleRange>,
        limit: usize,
    ) -> Result<BookmarksResult, IndexError> {
        if self.bookmarks.get().is_none() {
            let bytes = self
                .read_sections(&[SectionKind::Bookmarks])?
                .pop()
                .flatten()
                .unwrap_or_default();
            let count = self
                .manifest
                .section(SectionKind::Bookmarks)
                .map_or(0, |section| section.item_count);
            let (records, text) = split_records(&bytes, count, BOOKMARK_RECORD_LEN, "Bookmarks")?;
            let mut reader = Reader::with_limits(records, manifest_limits(records.len()));
            let mut rows = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let cycle = reader.read_u64("Bookmark.Cycle")?;
                let offset = reader.read_u32("Bookmark.TextOffset")?;
                let len = reader.read_u32("Bookmark.TextLen")?;
                check_text(text, offset, len, "Bookmark.Text")?;
                rows.push((cycle, (offset, len)));
            }
            let _ = self.bookmarks.set((rows, text.to_vec()));
        }
        let (rows, text) = self.bookmarks.get().expect("bookmarks loaded");
        let limit = limit.clamp(1, MAX_ROW_LIMIT);
        let matching = rows
            .iter()
            .filter(|(cycle, _)| {
                range.is_none_or(|range| *cycle >= range.start_cycle && *cycle < range.end_cycle)
            })
            .collect::<Vec<_>>();
        Ok(BookmarksResult {
            range,
            bookmark_count: matching.len() as u64,
            truncated: matching.len() > limit,
            bookmarks: matching
                .into_iter()
                .take(limit)
                .map(|&(cycle, (offset, len))| BookmarkRow {
                    cycle,
                    message: text_of(text, offset, len),
                })
                .collect(),
        })
    }

    /// Log messages in a range (all when `None`), in cycle order.
    pub fn logs(&self, range: Option<CycleRange>, limit: usize) -> Result<LogsResult, IndexError> {
        if self.logs.get().is_none() {
            let mut sections = self
                .read_sections(&[SectionKind::LogPoints, SectionKind::LogMessages])?
                .into_iter();
            let points = sections.next().flatten().unwrap_or_default();
            let messages = sections.next().flatten().unwrap_or_default();
            let point_count = self
                .manifest
                .section(SectionKind::LogPoints)
                .map_or(0, |section| section.item_count);
            let (records, text) =
                split_records(&points, point_count, LOG_POINT_RECORD_LEN, "LogPoints")?;
            let mut reader = Reader::with_limits(records, manifest_limits(records.len()));
            let mut point_rows = Vec::with_capacity(point_count as usize);
            for _ in 0..point_count {
                let _point = reader.read_u64("LogPoint.Id")?;
                let verbosity = crate::utrace::log_verbosity(reader.read_u8("LogPoint.Verbosity")?);
                reader.skip(7, "LogPoint.Padding")?;
                let category = (
                    reader.read_u32("LogPoint.CategoryOffset")?,
                    reader.read_u32("LogPoint.CategoryLen")?,
                );
                let format = (
                    reader.read_u32("LogPoint.FormatOffset")?,
                    reader.read_u32("LogPoint.FormatLen")?,
                );
                check_text(text, category.0, category.1, "LogPoint.Category")?;
                check_text(text, format.0, format.1, "LogPoint.Format")?;
                point_rows.push((verbosity, category, format));
            }
            let count = fixed_count(&messages, LOG_MESSAGE_RECORD_LEN, "LogMessages")?;
            let mut reader = Reader::with_limits(&messages, manifest_limits(messages.len()));
            let mut message_rows = Vec::with_capacity(count);
            for _ in 0..count {
                let cycle = reader.read_u64("LogMessage.Cycle")?;
                let point = reader.read_u32("LogMessage.Point")?;
                if point as usize >= point_rows.len() {
                    return Err(IndexError::malformed(
                        "LogMessages",
                        "log point index out of range",
                    ));
                }
                message_rows.push((cycle, point));
            }
            let _ = self.logs.set(LoadedLogs {
                points: point_rows,
                messages: message_rows,
                text: text.to_vec(),
            });
        }
        let logs = self.logs.get().expect("logs loaded");
        let limit = limit.clamp(1, MAX_ROW_LIMIT);
        let (first, last) = range.map_or((0, logs.messages.len()), |range| {
            (
                logs.messages
                    .partition_point(|(cycle, _)| *cycle < range.start_cycle),
                logs.messages
                    .partition_point(|(cycle, _)| *cycle < range.end_cycle),
            )
        });
        let last = last.max(first);
        Ok(LogsResult {
            range,
            message_count: (last - first) as u64,
            truncated: last - first > limit,
            messages: logs.messages[first..last]
                .iter()
                .take(limit)
                .map(|&(cycle, point)| {
                    let (verbosity, category, format) = logs.points[point as usize];
                    LogRow {
                        cycle,
                        category: text_of(&logs.text, category.0, category.1),
                        verbosity,
                        format: text_of(&logs.text, format.0, format.1),
                    }
                })
                .collect(),
        })
    }
}

fn inflate_section(entry: &SectionEntry, stored: Vec<u8>) -> Result<Vec<u8>, IndexError> {
    if checksum(&stored) != entry.checksum {
        return Err(IndexError::malformed(
            format!("{:?} section", entry.kind),
            "checksum mismatch",
        ));
    }
    match entry.codec {
        Codec::Raw => Ok(stored),
        Codec::Lz4 => inflate(&stored, entry.raw_len as usize, "section"),
    }
}

fn inflate(stored: &[u8], raw_len: usize, what: &'static str) -> Result<Vec<u8>, IndexError> {
    let mut raw = vec![0_u8; raw_len];
    match lz4_flex::block::decompress_into(stored, &mut raw) {
        Ok(written) if written == raw_len => Ok(raw),
        Ok(_) => Err(IndexError::malformed(what, "LZ4 data has the wrong length")),
        Err(error) => Err(IndexError::malformed(what, error.to_string())),
    }
}

fn decode_stored_page(entry: &DirectoryEntry, stored: Vec<u8>) -> Result<Page, IndexError> {
    if checksum(&stored) != entry.checksum {
        return Err(IndexError::malformed("page", "checksum mismatch"));
    }
    let body = match entry.codec() {
        Codec::Raw => stored,
        Codec::Lz4 => inflate(&stored, entry.raw_len as usize, "page")?,
    };
    let page = decode_page_body(&body, entry.begin_cycle, entry.end_cycle)?;
    Ok(page)
}

fn fixed_count(bytes: &[u8], record_len: usize, what: &'static str) -> Result<usize, IndexError> {
    if bytes.len() % record_len != 0 {
        return Err(IndexError::malformed(
            what,
            "section length is not a whole number of records",
        ));
    }
    Ok(bytes.len() / record_len)
}

fn split_records<'a>(
    bytes: &'a [u8],
    count: u64,
    record_len: usize,
    what: &'static str,
) -> Result<(&'a [u8], &'a [u8]), IndexError> {
    let records = usize::try_from(count)
        .ok()
        .and_then(|count| count.checked_mul(record_len))
        .filter(|len| *len <= bytes.len())
        .ok_or_else(|| IndexError::malformed(what, "record count exceeds the section"))?;
    Ok(bytes.split_at(records))
}

fn check_text(text: &[u8], offset: u32, len: u32, what: &'static str) -> Result<(), IndexError> {
    let end = (offset as usize).checked_add(len as usize);
    if end.is_none_or(|end| end > text.len()) {
        return Err(IndexError::malformed(what, "text reference out of range"));
    }
    Ok(())
}

fn text_of(text: &[u8], offset: u32, len: u32) -> String {
    String::from_utf8_lossy(&text[offset as usize..offset as usize + len as usize]).into_owned()
}

pub(crate) fn read_varint(input: &[u8], cursor: &mut usize) -> Option<u64> {
    let mut value = 0_u64;
    for shift in (0..=63).step_by(7) {
        let byte = *input.get(*cursor)?;
        *cursor += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}
