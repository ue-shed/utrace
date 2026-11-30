//! Range-reading index reader.
//!
//! Opening reads only the trailer and manifest. The spec catalog and page
//! directory load together on first use; metadata names, scope blobs,
//! overview chunks and GPU pages load per query. Every read goes through the
//! caller's [`RangeSource`].

use std::cell::{Cell, OnceCell, RefCell};
use std::hash::Hash;
use std::path::Path;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use serde::Serialize;

use super::IndexError;
use super::cache::DecodeCache;
use super::format::{
    BLOB_REF_LEN, BlobRef, Cursor, DIRECTORY_ENTRY_LEN, DirectoryEntry, Manifest, SectionEntry,
    SectionKind, TRAILER_LEN, ThreadEntry, checksum, decode_directory_entry,
    decode_manifest_region, decode_trailer, inflate, inflate_blob,
};
use super::model::{
    BookmarkRow, BookmarksResult, CycleRange, FrameRecord, FrameType, IntervalQuery, LogRow,
    LogsResult, MAX_ROW_LIMIT, cycles_ms,
};
use super::source::{FileSource, RangeSource};
use crate::utrace::{CpuTimelineQuery, CpuTimelineQueryResult, LogVerbosity};
use crate::utrace_monotonic_timeline::Page;
use crate::utrace_monotonic_timeline::persist::{
    DiskPage, ElisionSummary, LoadedCatalog, LoadedQuery, PartialThread, QueryMetadata, Resolver,
    decode_page_body,
};
use crate::utrace_timeline::CpuTimelineIndexInfo;
use crate::utrace_timer_stats::{CpuTimerStatsQuery, CpuTimerStatsResult, MAX_TIMER_STATS_ROWS};

/// Maximum uncompressed bytes decoded in one batch before fetching or inflating.
#[cfg(target_arch = "wasm32")]
const MAX_BATCH_RAW_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(not(target_arch = "wasm32"))]
const MAX_BATCH_RAW_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum estimated decoded heap bytes retained by one batch load.
#[cfg(target_arch = "wasm32")]
const MAX_BATCH_DECODED_BYTES: usize = 256 * 1024 * 1024;
#[cfg(not(target_arch = "wasm32"))]
const MAX_BATCH_DECODED_BYTES: usize = 512 * 1024 * 1024;

/// How the source trace was compared with the identity an index recorded.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SourceCheckMode {
    /// Length plus 17 sampled 4 KiB windows (about 68 KiB read).
    Sampled,
    /// FNV-1a over every byte.
    Full,
    /// No trace was available or a check was not wanted.
    Skipped,
}

/// Outcome of a successful source check.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SourceCheck {
    pub mode: SourceCheckMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Phase timer for [`ReadProfile`]. `std::time::Instant` panics on
/// `wasm32-unknown-unknown`, where the browser measures time itself, so the
/// profile reads zero there.
#[derive(Clone, Copy)]
pub(crate) struct Stopwatch {
    #[cfg(not(target_arch = "wasm32"))]
    started: std::time::Instant,
}

impl Stopwatch {
    pub(crate) fn start() -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            started: std::time::Instant::now(),
        }
    }

    pub(crate) fn elapsed_ms(self) -> f64 {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.started.elapsed().as_secs_f64() * 1_000.0
        }
        #[cfg(target_arch = "wasm32")]
        {
            0.0
        }
    }
}

/// Wall time a reader spent in each phase, cumulative since open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct ReadProfile {
    /// Waiting for the range source.
    pub fetch_ms: f64,
    /// Checksumming, LZ4 inflation and page body decoding.
    pub page_decode_ms: f64,
    /// Checksumming, inflating and decoding sections and other blobs.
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

/// `(offset, length)` of a string in a section's text blob.
type TextRef = (u32, u32);
/// `(cycle, message)` rows and their text blob.
type LoadedBookmarks = (Vec<(u64, TextRef)>, Vec<u8>);

pub(crate) struct LoadedLogs {
    /// `(verbosity, category, format)` per log point.
    points: Vec<(LogVerbosity, TextRef, TextRef)>,
    /// `(cycle, log point index, rendered message)`.
    messages: Vec<(u64, u32, TextRef)>,
    point_text: Vec<u8>,
    message_text: Vec<u8>,
}

/// One block of the metadata catalog.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MetadataBlock {
    first_id: u32,
    last_id: u32,
    rows: u32,
    blob: BlobRef,
}

/// Pages loaded for a query, with the metadata they resolve.
pub(crate) struct LoadedPages {
    pub(crate) pages: Vec<Arc<Page>>,
    pub(crate) resolver: Resolver,
}

/// An opened index with retained sections and byte-budgeted decoded data.
pub struct TraceIndex<S> {
    profile: Cell<ReadProfile>,
    source: S,
    file_len: u64,
    manifest: Manifest,
    info: CpuTimelineIndexInfo,
    catalog: OnceCell<LoadedCatalog>,
    directory: OnceCell<Vec<DirectoryEntry>>,
    metadata_blocks: OnceCell<Vec<MetadataBlock>>,
    pub(crate) scope_index: OnceCell<Vec<super::query::ScopeBlock>>,
    pub(crate) postings: OnceCell<Vec<super::query::PostingsEntry>>,
    pub(crate) level_directory: OnceCell<Vec<super::overview::LevelChunk>>,
    pub(crate) gpu_directory: OnceCell<super::gpu::GpuDirectory>,
    pub(crate) elision_directory: OnceCell<Vec<super::elision::ElisionBlock>>,
    frames: OnceCell<Vec<FrameRecord>>,
    bookmarks: OnceCell<LoadedBookmarks>,
    logs: OnceCell<LoadedLogs>,
    pages: RefCell<DecodeCache<usize, DiskPage>>,
    pub(super) scope_blocks:
        RefCell<DecodeCache<super::query::ScopeBlock, super::query::ScopeBlockContents>>,
    pub(super) scope_blobs: RefCell<DecodeCache<u32, super::query::ScopeBlob>>,
    pub(super) level_chunks:
        RefCell<DecodeCache<super::overview::LevelChunk, super::overview::LevelChunkContents>>,
    pub(super) elision_blocks:
        RefCell<DecodeCache<super::elision::ElisionBlock, Vec<ElisionSummary>>>,
}

impl<S: RangeSource> TraceIndex<S> {
    /// Read the trailer and manifest (two requests). No page or section is
    /// read.
    pub fn open(source: S) -> Result<Self, IndexError> {
        let file_len = source.len();
        if file_len < super::format::HEADER_LEN + TRAILER_LEN as u64 {
            return Err(IndexError::NotAnIndex);
        }
        let tail = source.read_range(file_len - TRAILER_LEN as u64, TRAILER_LEN)?;
        let trailer = decode_trailer(&tail, file_len)?;
        let region = source.read_range(trailer.manifest_offset, trailer.manifest_len as usize)?;
        let manifest = decode_manifest_region(&region, file_len)?;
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
            metadata_blocks: OnceCell::new(),
            scope_index: OnceCell::new(),
            postings: OnceCell::new(),
            level_directory: OnceCell::new(),
            gpu_directory: OnceCell::new(),
            elision_directory: OnceCell::new(),
            frames: OnceCell::new(),
            bookmarks: OnceCell::new(),
            logs: OnceCell::new(),
            pages: RefCell::new(DecodeCache::new(32 * 1024 * 1024)),
            scope_blocks: RefCell::new(DecodeCache::new(8 * 1024 * 1024)),
            scope_blobs: RefCell::new(DecodeCache::new(8 * 1024 * 1024)),
            level_chunks: RefCell::new(DecodeCache::new(16 * 1024 * 1024)),
            elision_blocks: RefCell::new(DecodeCache::new(8 * 1024 * 1024)),
        })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    /// Cumulative phase timings of this reader.
    pub fn profile(&self) -> ReadProfile {
        self.profile.get()
    }

    pub(crate) fn file_len(&self) -> u64 {
        self.file_len
    }

    pub(crate) fn charge(
        &self,
        started: Stopwatch,
        phase: impl FnOnce(&mut ReadProfile) -> &mut f64,
    ) {
        let mut profile = self.profile.get();
        *phase(&mut profile) += started.elapsed_ms();
        self.profile.set(profile);
    }

    pub(crate) fn fetch(&self, ranges: &[(u64, usize)]) -> std::io::Result<Vec<Vec<u8>>> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        let started = Stopwatch::start();
        let fetched = self.source.read_ranges(ranges);
        self.charge(started, |profile| &mut profile.fetch_ms);
        let fetched = fetched?;
        if fetched.len() != ranges.len()
            || fetched
                .iter()
                .zip(ranges)
                .any(|(bytes, (_, len))| bytes.len() != *len)
        {
            return Err(std::io::Error::other(
                "range source returned the wrong ranges",
            ));
        }
        Ok(fetched)
    }

    /// Fetch and inflate blobs in one round trip.
    pub(crate) fn fetch_blobs(
        &self,
        blobs: &[BlobRef],
        what: &'static str,
    ) -> Result<Vec<Vec<u8>>, IndexError> {
        let mut total_raw = 0_u64;
        for blob in blobs {
            total_raw = total_raw
                .checked_add(u64::from(blob.raw_len))
                .filter(|&sum| sum <= MAX_BATCH_RAW_BYTES)
                .ok_or_else(|| {
                    IndexError::ResourceLimit(format!(
                        "{what} batch exceeds {MAX_BATCH_RAW_BYTES} decoded bytes"
                    ))
                })?;
        }
        let ranges = blobs.iter().map(BlobRef::range).collect::<Vec<_>>();
        let stored = self.fetch(&ranges)?;
        let started = Stopwatch::start();
        let raw = blobs
            .iter()
            .zip(stored)
            .map(|(blob, bytes)| inflate_blob(blob, bytes, self.manifest.blob_codec, what))
            .collect();
        self.charge(started, |profile| &mut profile.section_decode_ms);
        raw
    }

    /// Fetch and decode distinct misses together, keeping hits alive even
    /// if loading this batch evicts them from the cache.
    pub(super) fn load_cached<K: Copy + Eq + Hash, V>(
        &self,
        cache: &RefCell<DecodeCache<K, V>>,
        keys: &[K],
        locate: impl Fn(K) -> Result<BlobRef, IndexError>,
        decode: impl Fn(K, Vec<u8>) -> Result<(V, usize), IndexError>,
        what: &'static str,
        phase: impl FnOnce(&mut ReadProfile) -> &mut f64,
    ) -> Result<Vec<Arc<V>>, IndexError> {
        let mut batch = FxHashMap::default();
        let mut misses = Vec::new();
        let mut ranges = Vec::new();
        let mut total_raw = 0_u64;
        {
            let mut cache = cache.borrow_mut();
            for &key in keys {
                if let std::collections::hash_map::Entry::Vacant(slot) = batch.entry(key) {
                    let hit = cache.get(key);
                    if hit.is_none() {
                        let blob = locate(key)?;
                        total_raw = total_raw
                            .checked_add(u64::from(blob.raw_len))
                            .filter(|&sum| sum <= MAX_BATCH_RAW_BYTES)
                            .ok_or_else(|| {
                                IndexError::ResourceLimit(format!(
                                    "{what} batch exceeds {MAX_BATCH_RAW_BYTES} decoded bytes"
                                ))
                            })?;
                        misses.push((key, blob));
                        ranges.push(blob.range());
                    }
                    slot.insert(hit);
                }
            }
        }
        if !misses.is_empty() {
            let stored = self.fetch(&ranges)?;
            let started = Stopwatch::start();
            let mut cache = cache.borrow_mut();
            let mut decoded_bytes = 0_usize;
            for ((key, blob), bytes) in misses.into_iter().zip(stored) {
                let raw = inflate_blob(&blob, bytes, self.manifest.blob_codec, what)?;
                let (value, heap_bytes) = decode(key, raw)?;
                decoded_bytes = decoded_bytes
                    .checked_add(heap_bytes.saturating_add(size_of::<V>()))
                    .filter(|&sum| sum <= MAX_BATCH_DECODED_BYTES)
                    .ok_or_else(|| {
                        IndexError::ResourceLimit(format!(
                            "{what} batch exceeds {MAX_BATCH_DECODED_BYTES} decoded memory bytes"
                        ))
                    })?;
                let value = Arc::new(value);
                cache.insert(key, Arc::clone(&value), heap_bytes);
                batch.insert(key, Some(value));
            }
            self.charge(started, phase);
        }
        Ok(keys
            .iter()
            .map(|key| Arc::clone(batch[key].as_ref().expect("batch loaded")))
            .collect())
    }

    pub(crate) fn info(&self) -> &CpuTimelineIndexInfo {
        &self.info
    }

    pub(crate) fn frequency(&self) -> Option<u64> {
        self.manifest.cycle_frequency
    }

    pub(crate) fn incomplete(&self) -> bool {
        self.manifest.completed_scope_count < self.manifest.begin_count
    }

    /// `[begin, end + 1)`: the whole trace as a half-open range.
    pub(crate) fn full_range(&self) -> CycleRange {
        CycleRange::new(
            self.info.begin_cycle.unwrap_or(0),
            self.info.end_cycle.unwrap_or(0).saturating_add(1),
        )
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

    /// Read, verify and inflate several whole sections in one round trip.
    /// Sections absent from the manifest come back as `None`.
    pub(crate) fn read_sections(
        &self,
        kinds: &[SectionKind],
    ) -> Result<Vec<Option<Vec<u8>>>, IndexError> {
        let entries = kinds
            .iter()
            .map(|kind| self.manifest.section(*kind))
            .collect::<Vec<_>>();
        let ranges = entries
            .iter()
            .flatten()
            .map(|entry| (entry.offset, entry.stored_len as usize))
            .collect::<Vec<_>>();
        let mut stored = self.fetch(&ranges)?.into_iter();
        let started = Stopwatch::start();
        let sections = entries
            .into_iter()
            .map(|entry| {
                entry
                    .map(|entry| {
                        let bytes = stored.next().ok_or_else(|| {
                            IndexError::malformed("source", "range source returned too few ranges")
                        })?;
                        inflate_section(entry, bytes)
                    })
                    .transpose()
            })
            .collect();
        self.charge(started, |profile| &mut profile.section_decode_ms);
        sections
    }

    pub(crate) fn read_section(&self, kind: SectionKind) -> Result<Option<Vec<u8>>, IndexError> {
        Ok(self.read_sections(&[kind])?.pop().flatten())
    }

    pub(crate) fn require(
        kind: SectionKind,
        bytes: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, IndexError> {
        bytes.ok_or_else(|| IndexError::malformed("manifest", format!("missing {kind:?} section")))
    }

    /// Load the spec catalog and the page directory together, once.
    pub(crate) fn load_core(&self) -> Result<(&LoadedCatalog, &[DirectoryEntry]), IndexError> {
        if self.catalog.get().is_none() || self.directory.get().is_none() {
            // Lossy indexes' small summary directory rides along, saving a
            // round for range timer statistics.
            let fetched = self.read_sections(&[
                SectionKind::SpecCatalog,
                SectionKind::PageDirectory,
                SectionKind::ElisionDirectory,
            ])?;
            let started = Stopwatch::start();
            let mut fetched = fetched.into_iter();
            let specs = Self::require(SectionKind::SpecCatalog, fetched.next().flatten())?;
            let directory = Self::require(SectionKind::PageDirectory, fetched.next().flatten())?;
            if self.catalog.get().is_none() {
                let _ = self.catalog.set(self.decode_catalog(&specs)?);
            }
            if self.directory.get().is_none() {
                let _ = self.directory.set(self.decode_directory(&directory)?);
            }
            if let Some(elision) = fetched.next().flatten() {
                self.set_elision_directory(&elision)?;
            }
            self.charge(started, |profile| &mut profile.section_decode_ms);
        }
        Ok((
            self.catalog.get().expect("catalog loaded"),
            self.directory.get().expect("directory loaded"),
        ))
    }

    fn decode_catalog(&self, bytes: &[u8]) -> Result<LoadedCatalog, IndexError> {
        let count = self
            .manifest
            .section(SectionKind::SpecCatalog)
            .map_or(0, |section| section.item_count);
        let mut cursor = Cursor::new(bytes);
        let capacity = cursor.capacity::<(u32, String)>(count, 8, "SpecCatalog")?;
        let mut specs = Vec::with_capacity(capacity);
        for _ in 0..count {
            specs.push((cursor.u32("Spec.Id")?, cursor.text("Spec.Name")?));
        }
        cursor.finish("SpecCatalog")?;
        Ok(LoadedCatalog::new(specs)?)
    }

    fn decode_directory(&self, bytes: &[u8]) -> Result<Vec<DirectoryEntry>, IndexError> {
        let count = fixed_count(bytes, DIRECTORY_ENTRY_LEN, "PageDirectory")?;
        if count as u64 != self.manifest.page_count {
            return Err(IndexError::malformed(
                "PageDirectory",
                "entry count disagrees with the manifest",
            ));
        }
        let mut cursor = Cursor::new(bytes);
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            entries.push(decode_directory_entry(
                &mut cursor,
                self.file_len,
                self.manifest.blob_codec,
            )?);
        }
        for thread in &self.manifest.threads {
            let pages = entries.get(self.thread_pages(thread)).ok_or_else(|| {
                IndexError::malformed("PageDirectory", "thread pages are outside the directory")
            })?;
            let mut page_begins = 0_u64;
            let mut running_depth = 0_u64;
            for page in pages {
                if u64::from(page.stack_depth) != running_depth {
                    return Err(IndexError::malformed(
                        "PageDirectory",
                        "page stack depth disagrees with preceding pages",
                    ));
                }
                let begins = u64::from(page.begin_count);
                let closes = u64::from(page.entry_count - page.begin_count);
                page_begins = page_begins.checked_add(begins).ok_or_else(|| {
                    IndexError::malformed("PageDirectory", "thread begin count overflows")
                })?;
                running_depth = running_depth
                    .checked_add(begins)
                    .and_then(|depth| depth.checked_sub(closes))
                    .ok_or_else(|| {
                        IndexError::malformed(
                            "PageDirectory",
                            "page closes exceed open stack depth",
                        )
                    })?;
            }
            if page_begins != thread.begin_count
                || running_depth != thread.begin_count - thread.completed_scope_count
            {
                return Err(IndexError::malformed(
                    "PageDirectory",
                    "thread counts disagree with its pages",
                ));
            }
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

    pub(crate) fn thread_pages(&self, thread: &ThreadEntry) -> std::ops::Range<usize> {
        thread.first_page as usize..(thread.first_page + thread.page_count) as usize
    }

    /// Load pages by global ordinal, fetching any misses in one round trip.
    pub(crate) fn load_pages(&self, ordinals: &[usize]) -> Result<LoadedPages, IndexError> {
        let mut resolver = Resolver::default();
        if ordinals.is_empty() {
            return Ok(LoadedPages {
                pages: Vec::new(),
                resolver,
            });
        }
        let directory = self.directory()?;
        let decoded = self.load_cached(
            &self.pages,
            ordinals,
            |ordinal| {
                directory
                    .get(ordinal)
                    .map(|entry| entry.blob)
                    .ok_or_else(|| {
                        IndexError::malformed("PageDirectory", "page ordinal out of range")
                    })
            },
            |ordinal, body| {
                let entry = &directory[ordinal];
                let page = decode_page_body(
                    &body,
                    entry.begin_cycle,
                    entry.end_cycle,
                    self.manifest.page_quantum(),
                )?;
                let heap_bytes = page.heap_bytes();
                Ok((page, heap_bytes))
            },
            "page",
            |profile| &mut profile.page_decode_ms,
        )?;
        let pages = decoded
            .iter()
            .map(|page| {
                resolver.extend(&page.metadata);
                Arc::clone(&page.page)
            })
            .collect();
        Ok(LoadedPages { pages, resolver })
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
            .get(self.thread_pages(thread))
            .ok_or_else(|| IndexError::malformed("Thread", "pages are outside the directory"))?;
        // Keep equality at the boundaries, since the walk itself is
        // inclusive and its callers apply their own overlap rules.
        if pages.is_empty()
            || thread.begin_cycle > end_cycle
            || (thread.end_cycle < start_cycle
                && thread.begin_count == thread.completed_scope_count)
        {
            return Ok(first..first);
        }
        let mut begin = pages
            .partition_point(|page| page.begin_cycle <= start_cycle)
            .saturating_sub(1);
        // A page ending before the range is needed only to carry open scopes
        // forward. The next checkpoint tells us when the gap has no live scopes.
        if pages[begin].end_cycle < start_cycle
            && pages
                .get(begin + 1)
                .is_some_and(|next| next.stack_depth == 0)
        {
            begin += 1;
            if pages[begin].begin_cycle > end_cycle {
                return Ok(first + begin..first + begin);
            }
        }
        let end = pages[begin..]
            .iter()
            .position(|page| page.begin_cycle > end_cycle)
            .map_or(pages.len(), |offset| begin + offset.max(1));
        Ok(first + begin..first + end)
    }

    /// Pages of every selected thread for a walk over `[start, end]`.
    pub(crate) fn range_threads(
        &self,
        thread_filter: Option<u16>,
        start_cycle: u64,
        end_cycle: u64,
    ) -> Result<(Vec<PartialThread>, Resolver), IndexError> {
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
        let loaded = self.load_pages(&ordinals)?;
        let mut pages = loaded.pages.into_iter();
        Ok((
            windows
                .into_iter()
                .map(|(thread_id, window)| PartialThread {
                    thread_id,
                    pages: pages.by_ref().take(window.len()).collect(),
                })
                .collect(),
            loaded.resolver,
        ))
    }

    /// CPU intervals overlapping a half-open range, earliest first. Equal to
    /// the in-memory timeline's half-open query.
    pub fn intervals(&self, query: &IntervalQuery) -> Result<CpuTimelineQueryResult, IndexError> {
        self.page_intervals(query, false)
    }

    /// The range query over pages, in list or overview order.
    pub(crate) fn page_intervals(
        &self,
        query: &IntervalQuery,
        overview: bool,
    ) -> Result<CpuTimelineQueryResult, IndexError> {
        let range = query.range.unwrap_or_else(|| self.full_range());
        let catalog = self.catalog()?;
        let (threads, resolver) = if range.start_cycle > range.end_cycle {
            (Vec::new(), Resolver::default())
        } else {
            self.range_threads(query.thread_id, range.start_cycle, range.end_cycle)?
        };
        let timeline_query = CpuTimelineQuery {
            start_cycle: Some(range.start_cycle),
            end_cycle: Some(range.end_cycle),
            thread_id: query.thread_id,
            search: query.search.clone(),
            limit: Some(query.limit),
        };
        let searching = query.search.is_some();
        let names = if searching {
            self.rendered_names(resolver.metadata_ids())?
        } else {
            FxHashMap::default()
        };
        let metadata = QueryMetadata::new(catalog, &resolver, &names);
        let mut result = LoadedQuery {
            catalog,
            metadata: &metadata,
            info: &self.info,
            incomplete: self.incomplete(),
        }
        .intervals(threads, &timeline_query, overview)?;
        if !searching {
            self.patch_interval_names(&mut result)?;
        }
        Ok(result)
    }

    /// Give result rows the rendered names of their metadata timers.
    pub(crate) fn patch_interval_names(
        &self,
        result: &mut CpuTimelineQueryResult,
    ) -> Result<(), IndexError> {
        let names = self.rendered_names(
            result
                .intervals
                .iter()
                .filter_map(|interval| interval.metadata_id),
        )?;
        for interval in &mut result.intervals {
            if let Some(id) = interval.metadata_id {
                interval.rendered_name = names.get(&id).cloned();
            }
        }
        Ok(())
    }

    /// Timer statistics for a half-open range, as
    /// `CpuMonotonicTimelineIndex::aggregate_timers` returns them.
    ///
    /// On a lossy index with elision summaries, the summaries of the pages
    /// the range touches on the selected threads are added (prorated for
    /// pages partly inside it) and the result is marked approximate.
    pub fn timer_stats(
        &self,
        query: &CpuTimerStatsQuery,
    ) -> Result<CpuTimerStatsResult, IndexError> {
        self.timer_stats_with(query, true, MAX_TIMER_STATS_ROWS)
    }

    /// Timer statistics of the stored scopes only, as the in-memory
    /// timeline after the build's reduction answers them.
    pub(crate) fn stored_timer_stats(
        &self,
        query: &CpuTimerStatsQuery,
    ) -> Result<CpuTimerStatsResult, IndexError> {
        self.timer_stats_with(query, false, MAX_TIMER_STATS_ROWS)
    }

    /// [`Self::timer_stats`] without the response row cap, for verification.
    pub(crate) fn timer_stats_uncapped(
        &self,
        query: &CpuTimerStatsQuery,
    ) -> Result<CpuTimerStatsResult, IndexError> {
        self.timer_stats_with(query, true, usize::MAX)
    }

    fn timer_stats_with(
        &self,
        query: &CpuTimerStatsQuery,
        summaries: bool,
        max_rows: usize,
    ) -> Result<CpuTimerStatsResult, IndexError> {
        let full = self.full_range();
        let start = query.start_cycle.unwrap_or(full.start_cycle);
        let end = query.end_cycle.unwrap_or(full.end_cycle);
        let catalog = self.catalog()?;
        let (threads, resolver) = if start >= end {
            (Vec::new(), Resolver::default())
        } else {
            self.range_threads(query.thread_id, start, end)?
        };
        let elision = if summaries && start < end {
            self.range_elision(
                query.thread_id,
                CycleRange {
                    start_cycle: start,
                    end_cycle: end,
                },
                None,
            )?
        } else {
            None
        };
        let query = CpuTimerStatsQuery {
            start_cycle: Some(start),
            end_cycle: Some(end),
            ..query.clone()
        };
        let searching = query.search.is_some();
        let names = if searching {
            self.rendered_names(resolver.metadata_ids())?
        } else {
            FxHashMap::default()
        };
        let metadata = QueryMetadata::new(catalog, &resolver, &names);
        let mut result = LoadedQuery {
            catalog,
            metadata: &metadata,
            info: &self.info,
            incomplete: self.incomplete(),
        }
        .timers(
            threads,
            &query,
            elision.as_ref().map(|elision| &elision.corrections),
            max_rows,
        )?;
        if !searching {
            let names =
                self.rendered_names(result.timers.iter().filter_map(|row| row.metadata_id))?;
            for row in &mut result.timers {
                if let Some(id) = row.metadata_id {
                    row.rendered_name = names.get(&id).cloned();
                }
            }
        }
        Ok(result)
    }

    fn metadata_blocks(&self) -> Result<&[MetadataBlock], IndexError> {
        if let Some(blocks) = self.metadata_blocks.get() {
            return Ok(blocks);
        }
        let bytes = self
            .read_section(SectionKind::MetadataBlockIndex)?
            .unwrap_or_default();
        let count = fixed_count(&bytes, 12 + BLOB_REF_LEN, "MetadataBlockIndex")?;
        let mut cursor = Cursor::new(&bytes);
        let mut blocks = Vec::with_capacity(count);
        for _ in 0..count {
            let block = MetadataBlock {
                first_id: cursor.u32("MetadataBlock.FirstId")?,
                last_id: cursor.u32("MetadataBlock.LastId")?,
                rows: cursor.u32("MetadataBlock.Rows")?,
                blob: BlobRef::decode(&mut cursor.reader, self.file_len, self.manifest.blob_codec)?,
            };
            if block.first_id > block.last_id
                || blocks
                    .last()
                    .is_some_and(|last: &MetadataBlock| last.last_id >= block.first_id)
            {
                return Err(IndexError::malformed(
                    "MetadataBlockIndex",
                    "blocks are not sorted",
                ));
            }
            blocks.push(block);
        }
        let _ = self.metadata_blocks.set(blocks);
        Ok(self.metadata_blocks.get().expect("blocks loaded"))
    }

    /// Rendered names of metadata ids, reading only the blocks that hold
    /// them (one round trip after the block index).
    pub(crate) fn rendered_names(
        &self,
        ids: impl IntoIterator<Item = u32>,
    ) -> Result<FxHashMap<u32, String>, IndexError> {
        let mut ids = ids.into_iter().collect::<Vec<_>>();
        if ids.is_empty() {
            return Ok(FxHashMap::default());
        }
        ids.sort_unstable();
        ids.dedup();
        let blocks = self.metadata_blocks()?;
        let mut wanted = Vec::new();
        for id in &ids {
            let index = blocks.partition_point(|block| block.last_id < *id);
            if blocks.get(index).is_some_and(|block| block.first_id <= *id)
                && wanted.last() != Some(&index)
            {
                wanted.push(index);
            }
        }
        let raw = self.fetch_blobs(
            &wanted
                .iter()
                .map(|index| blocks[*index].blob)
                .collect::<Vec<_>>(),
            "metadata block",
        )?;
        let started = Stopwatch::start();
        let mut names = FxHashMap::default();
        for (index, bytes) in wanted.iter().zip(raw) {
            let block = blocks[*index];
            let mut cursor = Cursor::new(&bytes);
            let mut id = block.first_id;
            for row in 0..block.rows {
                let delta = cursor.varint_u32("Metadata.Id")?;
                id = if row == 0 {
                    block.first_id.checked_add(delta)
                } else {
                    id.checked_add(delta)
                }
                .ok_or_else(|| IndexError::malformed("Metadata.Id", "id overflows"))?;
                let _spec = cursor.varint_u32("Metadata.Spec")?;
                let len = cursor.varint("Metadata.NameLen")?;
                if len > 0 {
                    let len = usize::try_from(len - 1)
                        .map_err(|_| IndexError::malformed("Metadata.Name", "too long"))?;
                    let name = cursor.reader.read_bytes(len, "Metadata.Name")?;
                    if ids.binary_search(&id).is_ok() {
                        names.insert(id, String::from_utf8_lossy(name).into_owned());
                    }
                }
            }
            cursor.finish("MetadataBlock")?;
        }
        self.charge(started, |profile| &mut profile.section_decode_ms);
        Ok(names)
    }

    /// Every frame of every type, sorted by type then begin cycle.
    pub fn frames(&self) -> Result<&[FrameRecord], IndexError> {
        if let Some(frames) = self.frames.get() {
            return Ok(frames);
        }
        let bytes = self.read_section(SectionKind::Frames)?.unwrap_or_default();
        let count = fixed_count(&bytes, 48, "Frames")?;
        let mut cursor = Cursor::new(&bytes);
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            let frame_number = cursor.u64("Frame.Number")?;
            let begin_cycle = cursor.u64("Frame.BeginCycle")?;
            let end_cycle = cursor.u64("Frame.EndCycle")?;
            let gpu_submitted_work_count = cursor.u64("Frame.GpuWorkCount")?;
            let gpu_submitted_work_cycles = cursor.u64("Frame.GpuWorkCycles")?;
            let frame_type = FrameType::from_wire(cursor.u8("Frame.Type")?);
            cursor.reader.skip(7, "Frame.Padding")?;
            let duration_cycles = end_cycle.saturating_sub(begin_cycle);
            frames.push(FrameRecord {
                frame_type,
                frame_number,
                begin_cycle,
                end_cycle,
                duration_cycles,
                duration_ms: cycles_ms(duration_cycles, self.frequency()),
                gpu_submitted_work_count,
                gpu_submitted_work_cycles,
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
                .read_section(SectionKind::Bookmarks)?
                .unwrap_or_default();
            let count = self.item_count(SectionKind::Bookmarks);
            let (records, text) = split_records(&bytes, count, 16, "Bookmarks")?;
            let mut cursor = Cursor::new(records);
            let mut rows = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let cycle = cursor.u64("Bookmark.Cycle")?;
                let reference = (
                    cursor.u32("Bookmark.TextOffset")?,
                    cursor.u32("Bookmark.TextLen")?,
                );
                check_text(text, reference, "Bookmark.Text")?;
                rows.push((cycle, reference));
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
                .map(|&(cycle, reference)| BookmarkRow {
                    cycle,
                    message: text_of(text, reference),
                })
                .collect(),
        })
    }

    fn item_count(&self, kind: SectionKind) -> u64 {
        self.manifest
            .section(kind)
            .map_or(0, |section| section.item_count)
    }

    /// Log messages in a range (all when `None`), in cycle order.
    pub fn logs(&self, range: Option<CycleRange>, limit: usize) -> Result<LogsResult, IndexError> {
        if self.logs.get().is_none() {
            let mut sections = self
                .read_sections(&[SectionKind::LogPoints, SectionKind::LogMessages])?
                .into_iter();
            let points = sections.next().flatten().unwrap_or_default();
            let messages = sections.next().flatten().unwrap_or_default();
            let point_count = self.item_count(SectionKind::LogPoints);
            let (records, point_text) = split_records(&points, point_count, 32, "LogPoints")?;
            let mut cursor = Cursor::new(records);
            let mut point_rows = Vec::with_capacity(point_count as usize);
            for _ in 0..point_count {
                let _point = cursor.u64("LogPoint.Id")?;
                let verbosity = crate::utrace::log_verbosity(cursor.u8("LogPoint.Verbosity")?);
                cursor.reader.skip(7, "LogPoint.Padding")?;
                let category = (
                    cursor.u32("LogPoint.CategoryOffset")?,
                    cursor.u32("LogPoint.CategoryLen")?,
                );
                let format = (
                    cursor.u32("LogPoint.FormatOffset")?,
                    cursor.u32("LogPoint.FormatLen")?,
                );
                check_text(point_text, category, "LogPoint.Category")?;
                check_text(point_text, format, "LogPoint.Format")?;
                point_rows.push((verbosity, category, format));
            }
            let message_count = self.item_count(SectionKind::LogMessages);
            let (records, message_text) =
                split_records(&messages, message_count, 20, "LogMessages")?;
            let mut cursor = Cursor::new(records);
            let mut message_rows = Vec::with_capacity(message_count as usize);
            for _ in 0..message_count {
                let cycle = cursor.u64("LogMessage.Cycle")?;
                let point = cursor.u32("LogMessage.Point")?;
                let text = (
                    cursor.u32("LogMessage.TextOffset")?,
                    cursor.u32("LogMessage.TextLen")?,
                );
                if point as usize >= point_rows.len() {
                    return Err(IndexError::malformed(
                        "LogMessages",
                        "log point index out of range",
                    ));
                }
                check_text(message_text, text, "LogMessage.Text")?;
                message_rows.push((cycle, point, text));
            }
            if message_rows.windows(2).any(|pair| pair[0].0 > pair[1].0) {
                return Err(IndexError::malformed(
                    "LogMessages",
                    "messages are not sorted by cycle",
                ));
            }
            let _ = self.logs.set(LoadedLogs {
                points: point_rows,
                messages: message_rows,
                point_text: point_text.to_vec(),
                message_text: message_text.to_vec(),
            });
        }
        let logs = self.logs.get().expect("logs loaded");
        let limit = limit.clamp(1, MAX_ROW_LIMIT);
        let (first, last) = range.map_or((0, logs.messages.len()), |range| {
            (
                logs.messages
                    .partition_point(|(cycle, ..)| *cycle < range.start_cycle),
                logs.messages
                    .partition_point(|(cycle, ..)| *cycle < range.end_cycle),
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
                .map(|&(cycle, point, text)| {
                    let (verbosity, category, format) = logs.points[point as usize];
                    LogRow {
                        cycle,
                        category: text_of(&logs.point_text, category),
                        verbosity,
                        format: text_of(&logs.point_text, format),
                        message: text_of(&logs.message_text, text),
                    }
                })
                .collect(),
        })
    }

    /// An embedded JSON section (digest, dashboard or inventory), read only
    /// on request. `None` when the index has no such section.
    pub fn json_section(&self, kind: SectionKind) -> Result<Option<String>, IndexError> {
        if !matches!(
            kind,
            SectionKind::Digest | SectionKind::Dashboard | SectionKind::Inventory
        ) {
            return Err(IndexError::InvalidQuery(format!(
                "{kind:?} is not a JSON section"
            )));
        }
        self.read_section(kind)?
            .map(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|_| IndexError::malformed(format!("{kind:?}"), "not UTF-8"))
            })
            .transpose()
    }
}

fn inflate_section(entry: &SectionEntry, stored: Vec<u8>) -> Result<Vec<u8>, IndexError> {
    if checksum(&stored) != entry.checksum {
        return Err(IndexError::malformed(
            format!("{:?} section", entry.kind),
            "checksum mismatch",
        ));
    }
    inflate(entry.codec, stored, entry.raw_len as usize, "section")
}

pub(crate) fn fixed_count(
    bytes: &[u8],
    record_len: usize,
    what: &'static str,
) -> Result<usize, IndexError> {
    if !bytes.len().is_multiple_of(record_len) {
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

fn check_text(text: &[u8], (offset, len): TextRef, what: &'static str) -> Result<(), IndexError> {
    let end = (offset as usize).checked_add(len as usize);
    if end.is_none_or(|end| end > text.len()) {
        return Err(IndexError::malformed(what, "text reference out of range"));
    }
    Ok(())
}

fn text_of(text: &[u8], (offset, len): TextRef) -> String {
    String::from_utf8_lossy(&text[offset as usize..offset as usize + len as usize]).into_owned()
}
