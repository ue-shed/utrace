//! On-disk layout of a UTrace index (`.utidx`), format version 3.
//!
//! ```text
//! header   16 B   magic "UTRCIDX\0", format version u32, flags u32
//! regions  ...    CPU pages, then other paged regions (metadata blocks,
//!                 scope blobs, overview chunks, GPU pages)
//! sections ...    catalogs and directories, each read whole
//! manifest ...    checksum u64, then source identity, timeline facts,
//!                 section, thread and overview level tables, kept
//!                 windows, and (lossy builds only) the detail reduction
//! trailer  32 B   manifest offset u64, length u32, flags u32,
//!                 format version u32, page layout version u32, "UTRCIDXE"
//! ```
//!
//! A reader opens an index from its tail: the trailer locates the manifest,
//! and the manifest locates every section. Version 1 and 2 indexes keep their
//! format version at the same distance from the end, so they are recognised
//! and rejected (or rebuilt) without being parsed. All integers are little
//! endian. Unknown section kinds are skipped.
//!
//! Lossy builds (`--min-scope-us`, `--time-resolution-us`) end the manifest
//! with the cycle quantum, the minimum scope duration in cycles and the
//! number of elided scopes. With a quantum `q > 1` every stored CPU cycle is
//! a multiple of `q` and page cycle columns store deltas divided by `q`; with
//! a minimum, scope records carry the count and total time of elided
//! instances. Exact builds write neither, so their bytes are unchanged.

use std::num::NonZeroU64;

use serde::Serialize;
use uasset_parser::{ArchiveLimits, Reader};

use super::IndexError;
use super::model::CycleRange;
use crate::utrace_monotonic_timeline::persist::{
    MAX_PAGE_ENTRIES, MAX_PAGE_STACK_DEPTH, PAGE_FORMAT_VERSION, Reduction,
};

pub(crate) const HEAD_MAGIC: [u8; 8] = *b"UTRCIDX\0";
pub(crate) const TAIL_MAGIC: [u8; 8] = *b"UTRCIDXE";
/// Format version. Readers reject every other version.
pub const FORMAT_VERSION: u32 = 3;
pub(crate) const HEADER_LEN: u64 = 16;
pub(crate) const TRAILER_LEN: usize = 32;
pub(crate) const MAX_MANIFEST_BYTES: u32 = 16 * 1024 * 1024;
pub(crate) const MAX_SECTION_RAW_BYTES: u64 = 1024 * 1024 * 1024;
pub(crate) const MAX_BLOB_RAW_BYTES: u32 = 64 * 1024 * 1024;
pub(crate) const MAX_THREADS: u32 = 65_536;
pub(crate) const MAX_SECTIONS: u32 = 1_024;
pub(crate) const MAX_LEVELS: u32 = 16;
pub(crate) const MAX_KEPT_WINDOWS: u32 = 4_096;
pub(crate) const MAX_TEXT_BYTES: u32 = 64 * 1024;
/// Largest stored cycle quantum (about six minutes at 3 GHz).
pub(crate) const MAX_CYCLE_QUANTUM: u64 = 1 << 40;

pub(crate) const DIRECTORY_ENTRY_LEN: usize = 56;
pub(crate) const BLOB_REF_LEN: usize = 24;

/// Source sampling used by the cheap staleness check.
pub(crate) const SAMPLE_WINDOW_BYTES: u64 = 4_096;
pub(crate) const SAMPLE_WINDOWS: u64 = 17;

/// Sections a version-3 writer emits.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SectionKind {
    /// Region: CPU pages, addressed by the page directory.
    Pages,
    /// `(spec id, name)` sorted by id.
    SpecCatalog,
    /// Index of metadata blocks: first id and blob reference per block.
    MetadataBlockIndex,
    /// Region: blocks of `(metadata id, spec id, rendered name)`.
    MetadataBlocks,
    /// One fixed record per CPU page, threads concatenated in thread order.
    PageDirectory,
    /// Spec id ranges and references for scope blocks.
    ScopeDirectory,
    /// Region: per-spec totals, longest instances, call edges and, for
    /// specs with few instances, every instance.
    ScopeBlobs,
    /// Pages listing each frequent spec (more instances than the row cap).
    PostingsDirectory,
    /// Delta-varint page ordinals per frequent spec, stored raw.
    PostingsData,
    /// Overview levels: chunk table per level.
    LevelDirectory,
    /// Region: overview chunks of long intervals sorted by begin.
    LevelChunks,
    /// Frame table from frame markers, with per-frame GPU submit counters.
    Frames,
    /// Individual bookmarks with rendered messages.
    Bookmarks,
    /// Log points: category, verbosity and format string.
    LogPoints,
    /// Individual log messages with rendered text, sorted by cycle.
    LogMessages,
    /// GPU interval names.
    GpuNames,
    /// One record per GPU page, queues concatenated.
    GpuDirectory,
    /// Region: GPU intervals per queue sorted by start timestamp.
    GpuPages,
    /// GPU frames: timestamp span and interval count per frame number.
    GpuFrames,
    /// The digest (`uasset utrace digest` JSON).
    Digest,
    /// The dashboard object the web panels read, JSON.
    Dashboard,
    /// The trace inventory, JSON.
    Inventory,
    /// Lossy builds with a minimum scope duration: first page ordinal, page
    /// count and blob reference per block of elision summaries.
    ElisionDirectory,
    /// Region: per stored CPU page, the dropped scopes and the time they
    /// left in kept scopes' self time, in blocks of consecutive pages.
    ElisionSummaries,
}

impl SectionKind {
    const ALL: [Self; 24] = [
        Self::Pages,
        Self::SpecCatalog,
        Self::MetadataBlockIndex,
        Self::MetadataBlocks,
        Self::PageDirectory,
        Self::ScopeDirectory,
        Self::ScopeBlobs,
        Self::PostingsDirectory,
        Self::PostingsData,
        Self::LevelDirectory,
        Self::LevelChunks,
        Self::Frames,
        Self::Bookmarks,
        Self::LogPoints,
        Self::LogMessages,
        Self::GpuNames,
        Self::GpuDirectory,
        Self::GpuPages,
        Self::GpuFrames,
        Self::Digest,
        Self::Dashboard,
        Self::Inventory,
        Self::ElisionDirectory,
        Self::ElisionSummaries,
    ];

    pub(crate) const fn wire(self) -> u16 {
        match self {
            Self::Pages => 1,
            Self::SpecCatalog => 2,
            Self::MetadataBlockIndex => 3,
            Self::MetadataBlocks => 4,
            Self::PageDirectory => 5,
            Self::ScopeDirectory => 6,
            Self::ScopeBlobs => 7,
            Self::PostingsDirectory => 8,
            Self::PostingsData => 9,
            Self::LevelDirectory => 10,
            Self::LevelChunks => 11,
            Self::Frames => 12,
            Self::Bookmarks => 13,
            Self::LogPoints => 14,
            Self::LogMessages => 15,
            Self::GpuNames => 16,
            Self::GpuDirectory => 17,
            Self::GpuPages => 18,
            Self::GpuFrames => 19,
            Self::Digest => 20,
            Self::Dashboard => 21,
            Self::Inventory => 22,
            Self::ElisionDirectory => 23,
            Self::ElisionSummaries => 24,
        }
    }

    fn from_wire(value: u16) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.wire() == value)
    }

    /// Regions are containers of individually addressed blobs; they are
    /// never read whole and carry no section checksum.
    pub(crate) const fn is_region(self) -> bool {
        matches!(
            self,
            Self::Pages
                | Self::MetadataBlocks
                | Self::ScopeBlobs
                | Self::LevelChunks
                | Self::GpuPages
                | Self::ElisionSummaries
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Codec {
    Raw,
    Lz4,
    Deflate,
}

impl Codec {
    const fn wire(self) -> u16 {
        match self {
            Self::Raw => 0,
            Self::Lz4 => 1,
            Self::Deflate => 2,
        }
    }

    fn from_wire(value: u16, path: &'static str) -> Result<Self, IndexError> {
        match value {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Lz4),
            2 => Ok(Self::Deflate),
            _ => Err(IndexError::malformed(path, "unknown codec")),
        }
    }

    fn valid_lengths(self, stored: u64, raw: u64) -> bool {
        match self {
            Self::Raw => stored == raw,
            Self::Lz4 => {
                stored > 0 && stored < raw && raw <= stored.saturating_mul(255).saturating_add(16)
            }
            Self::Deflate => {
                stored > 0 && stored < raw && raw <= stored.saturating_mul(1032).saturating_add(16)
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SectionEntry {
    pub kind: SectionKind,
    pub codec: Codec,
    pub offset: u64,
    pub stored_len: u64,
    pub raw_len: u64,
    pub item_count: u64,
    #[serde(skip)]
    pub(crate) checksum: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ThreadEntry {
    pub thread_id: u16,
    pub name: String,
    pub first_page: u32,
    pub page_count: u32,
    pub begin_count: u64,
    pub completed_scope_count: u64,
    pub begin_cycle: u64,
    pub end_cycle: u64,
}

/// One overview level: every interval at least `threshold_cycles` long,
/// plus every interval that never ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct LevelEntry {
    pub threshold_cycles: u64,
    pub row_count: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SourceRecord {
    pub name: String,
    pub bytes: u64,
    /// FNV-1a over every source byte, as the `timeline index` sidecar uses.
    pub fingerprint: u64,
    /// FNV-1a over the length and 17 evenly spaced 4 KiB windows.
    pub sample_hash: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Manifest {
    pub format_version: u32,
    pub page_version: u32,
    pub blob_codec: Codec,
    pub builder: String,
    pub source: SourceRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_frequency: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub begin_cycle: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_cycle: Option<u64>,
    /// Scopes begun in the source.
    pub begin_count: u64,
    /// Scopes that ended in the source.
    pub completed_scope_count: u64,
    /// `cpu.batches.intervals` from the dashboard pass of the same build.
    pub dashboard_interval_count: u64,
    pub page_count: u64,
    pub entry_count: u64,
    /// In-memory timeline pages merged into one stored page.
    pub page_merge: u32,
    /// Specs with at most this many instances store every instance.
    pub scope_row_cap: u32,
    pub sections: Vec<SectionEntry>,
    pub threads: Vec<ThreadEntry>,
    pub levels: Vec<LevelEntry>,
    /// Sorted, disjoint half-open detail windows. Empty means full capture.
    pub kept_windows: Vec<CycleRange>,
    /// Lossy builds only: every stored CPU cycle is floored to a multiple of
    /// this (always at least 2). Absent means cycles are exact.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_quantum: Option<NonZeroU64>,
    /// Lossy builds only: scopes shorter than a minimum were dropped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_elision: Option<ScopeElision>,
}

/// Terminated CPU scopes shorter than `min_cycles` (measured on exact
/// cycles) are not stored; scope records keep their count and total time.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct ScopeElision {
    pub min_cycles: NonZeroU64,
    /// Elided scopes counted in the scope records: every one, or with kept
    /// windows those that overlap a window.
    pub elided_scope_count: u64,
}

impl Manifest {
    pub(crate) fn section(&self, kind: SectionKind) -> Option<&SectionEntry> {
        self.sections.iter().find(|section| section.kind == kind)
    }

    /// Quantum of stored CPU cycles, 1 when they are exact.
    pub(crate) fn page_quantum(&self) -> NonZeroU64 {
        self.cycle_quantum.unwrap_or(NonZeroU64::MIN)
    }

    /// The reduction the stored CPU pages went through, if any.
    pub(crate) fn reduction(&self) -> Option<Reduction> {
        let reduction = Reduction {
            min_cycles: self.scope_elision.map(|elision| elision.min_cycles),
            quantum: self.page_quantum(),
        };
        (!reduction.is_exact()).then_some(reduction)
    }
}

/// One CPU page as the directory describes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DirectoryEntry {
    pub(crate) begin_cycle: u64,
    pub(crate) end_cycle: u64,
    pub(crate) blob: BlobRef,
    pub(crate) entry_count: u32,
    pub(crate) begin_count: u32,
    pub(crate) stack_depth: u32,
}

/// Location of one independently stored blob: raw when `stored == raw`,
/// otherwise compressed with the manifest blob codec.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct BlobRef {
    pub(crate) offset: u64,
    pub(crate) stored_len: u32,
    pub(crate) raw_len: u32,
    pub(crate) checksum: u64,
}

impl BlobRef {
    pub(crate) fn codec(&self, blob_codec: Codec) -> Codec {
        if self.stored_len == self.raw_len {
            Codec::Raw
        } else {
            blob_codec
        }
    }

    pub(crate) fn range(&self) -> (u64, usize) {
        (self.offset, self.stored_len as usize)
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        out.put_u64(self.offset);
        out.put_u32(self.stored_len);
        out.put_u32(self.raw_len);
        out.put_u64(self.checksum);
    }

    pub(crate) fn decode(
        reader: &mut Reader<'_>,
        file_len: u64,
        blob_codec: Codec,
    ) -> Result<Self, IndexError> {
        let blob = Self {
            offset: reader.read_u64("Blob.Offset")?,
            stored_len: reader.read_u32("Blob.StoredLen")?,
            raw_len: reader.read_u32("Blob.RawLen")?,
            checksum: reader.read_u64("Blob.Checksum")?,
        };
        let end = blob.offset.checked_add(u64::from(blob.stored_len));
        if blob.offset < HEADER_LEN
            || end.is_none_or(|end| end > file_len)
            || blob.raw_len > MAX_BLOB_RAW_BYTES
            || !blob
                .codec(blob_codec)
                .valid_lengths(u64::from(blob.stored_len), u64::from(blob.raw_len))
        {
            return Err(IndexError::malformed(
                "blob",
                "blob location or size is invalid",
            ));
        }
        Ok(blob)
    }
}

/// Word-at-a-time 64-bit checksum. Each step is a bijection of the state,
/// so any change confined to one 8-byte word always changes the result.
pub(crate) fn checksum(bytes: &[u8]) -> u64 {
    const MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut state = 0x243f_6a88_85a3_08d3_u64 ^ bytes.len() as u64;
    let (words, rest) = bytes.as_chunks::<8>();
    for &word in words {
        let word = u64::from_le_bytes(word);
        state = (state ^ word).wrapping_mul(MULTIPLIER).rotate_left(29);
    }
    if !rest.is_empty() {
        let mut last = [0_u8; 8];
        last[..rest.len()].copy_from_slice(rest);
        state = (state ^ u64::from_le_bytes(last))
            .wrapping_mul(MULTIPLIER)
            .rotate_left(29);
    }
    state ^ (state >> 31)
}

/// Little-endian append helpers for writers.
pub(crate) trait PutLe {
    fn put_u8(&mut self, value: u8);
    fn put_u16(&mut self, value: u16);
    fn put_u32(&mut self, value: u32);
    fn put_u64(&mut self, value: u64);
    fn put_varint(&mut self, value: u64);
    fn put_text(&mut self, value: &str);
}

impl PutLe for Vec<u8> {
    fn put_u8(&mut self, value: u8) {
        self.push(value);
    }
    fn put_u16(&mut self, value: u16) {
        self.extend_from_slice(&value.to_le_bytes());
    }
    fn put_u32(&mut self, value: u32) {
        self.extend_from_slice(&value.to_le_bytes());
    }
    fn put_u64(&mut self, value: u64) {
        self.extend_from_slice(&value.to_le_bytes());
    }
    fn put_varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.push((value as u8) | 0x80);
            value >>= 7;
        }
        self.push(value as u8);
    }
    fn put_text(&mut self, value: &str) {
        let mut end = value.len().min(MAX_TEXT_BYTES as usize);
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        self.put_u32(end as u32);
        self.extend_from_slice(&value.as_bytes()[..end]);
    }
}

/// Bounded cursor over a decoded section or blob.
pub(crate) struct Cursor<'a> {
    pub(crate) reader: Reader<'a>,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self {
            reader: Reader::with_limits(bytes, decode_limits(bytes.len())),
        }
    }

    pub(crate) fn varint(&mut self, path: &'static str) -> Result<u64, IndexError> {
        let mut value = 0_u64;
        for shift in (0..=63).step_by(7) {
            let byte = self.reader.read_u8(path)?;
            if shift == 63 && byte > 1 {
                break;
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(IndexError::malformed(path, "varint exceeds u64"))
    }

    pub(crate) fn varint_u32(&mut self, path: &'static str) -> Result<u32, IndexError> {
        u32::try_from(self.varint(path)?)
            .map_err(|_| IndexError::malformed(path, "value exceeds u32"))
    }

    pub(crate) fn u8(&mut self, path: &'static str) -> Result<u8, IndexError> {
        Ok(self.reader.read_u8(path)?)
    }

    pub(crate) fn u16(&mut self, path: &'static str) -> Result<u16, IndexError> {
        Ok(self.reader.read_u16(path)?)
    }

    pub(crate) fn u32(&mut self, path: &'static str) -> Result<u32, IndexError> {
        Ok(self.reader.read_u32(path)?)
    }

    pub(crate) fn u64(&mut self, path: &'static str) -> Result<u64, IndexError> {
        Ok(self.reader.read_u64(path)?)
    }

    pub(crate) fn text(&mut self, path: &'static str) -> Result<String, IndexError> {
        let len = self.reader.read_u32(path)?;
        if len > MAX_TEXT_BYTES {
            return Err(IndexError::malformed(path, "text is longer than the limit"));
        }
        let bytes = self.reader.read_bytes(len as usize, path)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| IndexError::malformed(path, "text is not UTF-8"))
    }

    /// Capacity for `count` elements of at least `minimum` bytes each, checked
    /// against the bytes remaining.
    pub(crate) fn capacity<T>(
        &self,
        count: u64,
        minimum: usize,
        path: &'static str,
    ) -> Result<usize, IndexError> {
        let count = usize::try_from(count)
            .map_err(|_| IndexError::malformed(path, "count exceeds usize"))?;
        Ok(self
            .reader
            .checked_vec_capacity::<T>(count, minimum, path)?)
    }

    pub(crate) fn finish(&self, path: &'static str) -> Result<(), IndexError> {
        if self.reader.remaining() != 0 {
            return Err(IndexError::malformed(path, "trailing bytes"));
        }
        Ok(())
    }
}

/// Limits for parsing a buffer whose element counts come from the file.
pub(crate) fn decode_limits(len: usize) -> ArchiveLimits {
    ArchiveLimits {
        max_array_elements: 64 * 1024 * 1024,
        max_string_code_units: MAX_TEXT_BYTES as usize,
        max_allocation_bytes: len.saturating_mul(16).max(1024),
    }
}

pub(crate) fn encode_header() -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN as usize);
    out.extend_from_slice(&HEAD_MAGIC);
    out.put_u32(FORMAT_VERSION);
    out.put_u32(0);
    out
}

/// The manifest region is its checksum followed by the manifest body.
pub(crate) fn encode_trailer(manifest_offset: u64, manifest_region_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(TRAILER_LEN);
    out.put_u64(manifest_offset);
    out.put_u32(u32::try_from(manifest_region_len).expect("manifest is bounded"));
    out.put_u32(0);
    out.put_u32(FORMAT_VERSION);
    out.put_u32(u32::from(PAGE_FORMAT_VERSION));
    out.extend_from_slice(&TAIL_MAGIC);
    out
}

/// Manifest location read from the trailer.
pub(crate) struct Trailer {
    pub(crate) manifest_offset: u64,
    pub(crate) manifest_len: u32,
}

pub(crate) fn decode_trailer(bytes: &[u8], file_len: u64) -> Result<Trailer, IndexError> {
    let mut cursor = Cursor::new(bytes);
    let manifest_offset = cursor.u64("Trailer.ManifestOffset")?;
    let manifest_len = cursor.u32("Trailer.ManifestLen")?;
    let _flags = cursor.u32("Trailer.Flags")?;
    let version = cursor.u32("Trailer.FormatVersion")?;
    let page_version = cursor.u32("Trailer.PageVersion")?;
    let magic = cursor.reader.read_bytes(8, "Trailer.Magic")?;
    if magic != TAIL_MAGIC {
        return Err(IndexError::NotAnIndex);
    }
    if version != FORMAT_VERSION {
        return Err(IndexError::UnsupportedVersion(version));
    }
    if page_version != u32::from(PAGE_FORMAT_VERSION) {
        return Err(IndexError::malformed(
            "trailer",
            "unsupported page layout version",
        ));
    }
    let manifest_end = manifest_offset.checked_add(u64::from(manifest_len));
    if !(8..=MAX_MANIFEST_BYTES).contains(&manifest_len)
        || manifest_offset < HEADER_LEN
        || manifest_end.is_none_or(|end| end > file_len - TRAILER_LEN as u64)
    {
        return Err(IndexError::malformed(
            "trailer",
            "manifest location is outside the file",
        ));
    }
    Ok(Trailer {
        manifest_offset,
        manifest_len,
    })
}

/// Manifest body preceded by its checksum.
pub(crate) fn encode_manifest_region(manifest: &Manifest) -> Vec<u8> {
    let body = encode_manifest(manifest);
    let mut out = Vec::with_capacity(body.len() + 8);
    out.put_u64(checksum(&body));
    out.extend_from_slice(&body);
    out
}

pub(crate) fn decode_manifest_region(region: &[u8], file_len: u64) -> Result<Manifest, IndexError> {
    let (sum, body) = region
        .split_at_checked(8)
        .ok_or_else(|| IndexError::malformed("manifest", "missing checksum"))?;
    if u64::from_le_bytes(sum.try_into().expect("eight bytes")) != checksum(body) {
        return Err(IndexError::malformed(
            "manifest",
            "checksum does not match its contents",
        ));
    }
    decode_manifest(body, file_len)
}

pub(crate) fn encode_manifest(manifest: &Manifest) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_u32(manifest.format_version);
    out.put_u32(manifest.page_version);
    out.put_text(&manifest.builder);
    out.put_text(&manifest.source.name);
    out.put_u64(manifest.source.bytes);
    out.put_u64(manifest.source.fingerprint);
    out.put_u64(manifest.source.sample_hash);
    out.put_u64(manifest.cycle_frequency.unwrap_or(0));
    let has_range = manifest.begin_cycle.is_some() && manifest.end_cycle.is_some();
    out.put_u8(u8::from(has_range));
    out.put_u64(manifest.begin_cycle.unwrap_or(0));
    out.put_u64(manifest.end_cycle.unwrap_or(0));
    out.put_u64(manifest.begin_count);
    out.put_u64(manifest.completed_scope_count);
    out.put_u64(manifest.dashboard_interval_count);
    out.put_u64(manifest.page_count);
    out.put_u64(manifest.entry_count);
    out.put_u32(manifest.page_merge);
    out.put_u32(manifest.scope_row_cap);
    out.put_u16(manifest.blob_codec.wire());
    out.put_u32(manifest.sections.len() as u32);
    for section in &manifest.sections {
        out.put_u16(section.kind.wire());
        out.put_u16(section.codec.wire());
        out.put_u64(section.offset);
        out.put_u64(section.stored_len);
        out.put_u64(section.raw_len);
        out.put_u64(section.item_count);
        out.put_u64(section.checksum);
    }
    out.put_u32(manifest.threads.len() as u32);
    for thread in &manifest.threads {
        out.put_u16(thread.thread_id);
        out.put_text(&thread.name);
        out.put_u32(thread.first_page);
        out.put_u32(thread.page_count);
        out.put_u64(thread.begin_count);
        out.put_u64(thread.completed_scope_count);
        out.put_u64(thread.begin_cycle);
        out.put_u64(thread.end_cycle);
    }
    out.put_u32(manifest.levels.len() as u32);
    for level in &manifest.levels {
        out.put_u64(level.threshold_cycles);
        out.put_u64(level.row_count);
    }
    out.put_u32(manifest.kept_windows.len() as u32);
    for window in &manifest.kept_windows {
        out.put_u64(window.start_cycle);
        out.put_u64(window.end_cycle);
    }
    // Exact builds end here, as every earlier v3 manifest does.
    if manifest.cycle_quantum.is_some() || manifest.scope_elision.is_some() {
        out.put_u64(manifest.page_quantum().get());
        out.put_u64(
            manifest
                .scope_elision
                .map_or(0, |elision| elision.min_cycles.get()),
        );
        out.put_u64(
            manifest
                .scope_elision
                .map_or(0, |elision| elision.elided_scope_count),
        );
    }
    out
}

pub(crate) fn decode_manifest(bytes: &[u8], file_len: u64) -> Result<Manifest, IndexError> {
    let mut cursor = Cursor::new(bytes);
    let format_version = cursor.u32("Manifest.FormatVersion")?;
    if format_version != FORMAT_VERSION {
        return Err(IndexError::UnsupportedVersion(format_version));
    }
    let page_version = cursor.u32("Manifest.PageVersion")?;
    if page_version != u32::from(PAGE_FORMAT_VERSION) {
        return Err(IndexError::malformed(
            "Manifest.PageVersion",
            format!("page layout version {page_version} is not supported"),
        ));
    }
    let builder = cursor.text("Manifest.Builder")?;
    let name = cursor.text("Manifest.Source.Name")?;
    let source = SourceRecord {
        name,
        bytes: cursor.u64("Manifest.Source.Bytes")?,
        fingerprint: cursor.u64("Manifest.Source.Fingerprint")?,
        sample_hash: cursor.u64("Manifest.Source.SampleHash")?,
    };
    let cycle_frequency = Some(cursor.u64("Manifest.CycleFrequency")?).filter(|f| *f > 0);
    let has_range = cursor.u8("Manifest.HasRange")? != 0;
    let begin_cycle = cursor.u64("Manifest.BeginCycle")?;
    let end_cycle = cursor.u64("Manifest.EndCycle")?;
    let begin_count = cursor.u64("Manifest.BeginCount")?;
    let completed_scope_count = cursor.u64("Manifest.CompletedScopeCount")?;
    let dashboard_interval_count = cursor.u64("Manifest.DashboardIntervalCount")?;
    let page_count = cursor.u64("Manifest.PageCount")?;
    let entry_count = cursor.u64("Manifest.EntryCount")?;
    let page_merge = cursor.u32("Manifest.PageMerge")?;
    let scope_row_cap = cursor.u32("Manifest.ScopeRowCap")?;
    let blob_codec = Codec::from_wire(cursor.u16("Manifest.BlobCodec")?, "Manifest.BlobCodec")?;
    let section_count = cursor.u32("Manifest.SectionCount")?;
    if section_count > MAX_SECTIONS {
        return Err(IndexError::malformed(
            "Manifest.SectionCount",
            "too many sections",
        ));
    }
    let capacity = cursor.capacity::<SectionEntry>(u64::from(section_count), 44, "Sections")?;
    let mut sections = Vec::with_capacity(capacity);
    for _ in 0..section_count {
        let kind = cursor.u16("Section.Kind")?;
        let codec = Codec::from_wire(cursor.u16("Section.Codec")?, "Section.Codec")?;
        let offset = cursor.u64("Section.Offset")?;
        let stored_len = cursor.u64("Section.StoredLen")?;
        let raw_len = cursor.u64("Section.RawLen")?;
        let item_count = cursor.u64("Section.ItemCount")?;
        let checksum = cursor.u64("Section.Checksum")?;
        let end = offset.checked_add(stored_len);
        let region = SectionKind::from_wire(kind).is_some_and(SectionKind::is_region);
        if offset < HEADER_LEN
            || end.is_none_or(|end| end > file_len)
            || (!region && raw_len > MAX_SECTION_RAW_BYTES)
            || (region && codec != Codec::Raw)
            || !codec.valid_lengths(stored_len, raw_len)
        {
            return Err(IndexError::malformed(
                "Section",
                "section location or size is invalid",
            ));
        }
        if let Some(kind) = SectionKind::from_wire(kind) {
            sections.push(SectionEntry {
                kind,
                codec,
                offset,
                stored_len,
                raw_len,
                item_count,
                checksum,
            });
        }
    }
    let thread_count = cursor.u32("Manifest.ThreadCount")?;
    if thread_count > MAX_THREADS {
        return Err(IndexError::malformed(
            "Manifest.ThreadCount",
            "too many threads",
        ));
    }
    let capacity = cursor.capacity::<ThreadEntry>(u64::from(thread_count), 46, "Threads")?;
    let mut threads = Vec::with_capacity(capacity);
    let mut next_page = 0_u64;
    for _ in 0..thread_count {
        let thread_id = cursor.u16("Thread.Id")?;
        let name = cursor.text("Thread.Name")?;
        let first_page = cursor.u32("Thread.FirstPage")?;
        let thread_page_count = cursor.u32("Thread.PageCount")?;
        if u64::from(first_page) != next_page {
            return Err(IndexError::malformed(
                "Thread.FirstPage",
                "thread pages are not contiguous",
            ));
        }
        if threads
            .last()
            .is_some_and(|last: &ThreadEntry| last.thread_id >= thread_id)
        {
            return Err(IndexError::malformed("Thread.Id", "threads are not sorted"));
        }
        next_page += u64::from(thread_page_count);
        let begin_count = cursor.u64("Thread.BeginCount")?;
        let completed_scope_count = cursor.u64("Thread.CompletedScopeCount")?;
        if completed_scope_count > begin_count {
            return Err(IndexError::malformed(
                "Thread.CompletedScopeCount",
                "more scopes ended than began",
            ));
        }
        threads.push(ThreadEntry {
            thread_id,
            name,
            first_page,
            page_count: thread_page_count,
            begin_count,
            completed_scope_count,
            begin_cycle: cursor.u64("Thread.BeginCycle")?,
            end_cycle: cursor.u64("Thread.EndCycle")?,
        });
    }
    if next_page != page_count {
        return Err(IndexError::malformed(
            "Manifest.PageCount",
            "thread pages do not add up to the page count",
        ));
    }
    let level_count = cursor.u32("Manifest.LevelCount")?;
    if level_count > MAX_LEVELS {
        return Err(IndexError::malformed(
            "Manifest.LevelCount",
            "too many levels",
        ));
    }
    let capacity = cursor.capacity::<LevelEntry>(u64::from(level_count), 16, "Levels")?;
    let mut levels = Vec::with_capacity(capacity);
    for _ in 0..level_count {
        levels.push(LevelEntry {
            threshold_cycles: cursor.u64("Level.Threshold")?,
            row_count: cursor.u64("Level.RowCount")?,
        });
    }
    // Earlier v3 indexes ended with the level table.
    let mut kept_windows: Vec<CycleRange> = Vec::new();
    if cursor.reader.remaining() != 0 {
        let count = cursor.u32("Manifest.KeptWindowCount")?;
        if count > MAX_KEPT_WINDOWS {
            return Err(IndexError::malformed(
                "Manifest.KeptWindows",
                "too many windows",
            ));
        }
        let capacity =
            cursor.capacity::<CycleRange>(u64::from(count), 16, "Manifest.KeptWindows")?;
        kept_windows.reserve_exact(capacity);
        for _ in 0..count {
            let start = cursor.u64("KeptWindow.StartCycle")?;
            let end = cursor.u64("KeptWindow.EndCycle")?;
            if start >= end
                || kept_windows
                    .last()
                    .is_some_and(|previous| previous.end_cycle > start)
            {
                return Err(IndexError::malformed(
                    "Manifest.KeptWindows",
                    "windows must be nonempty, sorted and non-overlapping",
                ));
            }
            kept_windows.push(CycleRange::new(start, end));
        }
    }
    // Earlier and exact v3 indexes end with the kept windows.
    let mut cycle_quantum = None;
    let mut scope_elision = None;
    if cursor.reader.remaining() != 0 {
        let quantum = cursor.u64("Manifest.CycleQuantum")?;
        if !(1..=MAX_CYCLE_QUANTUM).contains(&quantum) {
            return Err(IndexError::malformed(
                "Manifest.CycleQuantum",
                "cycle quantum is outside the supported range",
            ));
        }
        cycle_quantum = NonZeroU64::new(quantum).filter(|quantum| quantum.get() > 1);
        let min_cycles = cursor.u64("Manifest.MinScopeCycles")?;
        let elided_scope_count = cursor.u64("Manifest.ElidedScopeCount")?;
        scope_elision = match NonZeroU64::new(min_cycles) {
            Some(min_cycles) => Some(ScopeElision {
                min_cycles,
                elided_scope_count,
            }),
            None if elided_scope_count != 0 => {
                return Err(IndexError::malformed(
                    "Manifest.ElidedScopeCount",
                    "scopes were elided without a minimum duration",
                ));
            }
            None => None,
        };
    }
    cursor.finish("Manifest")?;
    Ok(Manifest {
        format_version,
        page_version,
        builder,
        source,
        cycle_frequency,
        begin_cycle: has_range.then_some(begin_cycle),
        end_cycle: has_range.then_some(end_cycle),
        begin_count,
        completed_scope_count,
        dashboard_interval_count,
        page_count,
        entry_count,
        page_merge,
        scope_row_cap,
        blob_codec,
        sections,
        threads,
        levels,
        kept_windows,
        cycle_quantum,
        scope_elision,
    })
}

pub(crate) fn encode_directory_entry(entry: &DirectoryEntry, out: &mut Vec<u8>) {
    out.put_u64(entry.begin_cycle);
    out.put_u64(entry.end_cycle);
    entry.blob.encode(out);
    out.put_u32(entry.entry_count);
    out.put_u32(entry.begin_count);
    out.put_u32(entry.stack_depth);
    out.put_u32(0);
}

pub(crate) fn decode_directory_entry(
    cursor: &mut Cursor<'_>,
    file_len: u64,
    blob_codec: Codec,
) -> Result<DirectoryEntry, IndexError> {
    let begin_cycle = cursor.u64("Directory.BeginCycle")?;
    let end_cycle = cursor.u64("Directory.EndCycle")?;
    let blob = BlobRef::decode(&mut cursor.reader, file_len, blob_codec)?;
    let entry = DirectoryEntry {
        begin_cycle,
        end_cycle,
        blob,
        entry_count: cursor.u32("Directory.EntryCount")?,
        begin_count: cursor.u32("Directory.BeginCount")?,
        stack_depth: cursor.u32("Directory.StackDepth")?,
    };
    let _reserved = cursor.u32("Directory.Reserved")?;
    if entry.entry_count == 0
        || entry.entry_count > MAX_PAGE_ENTRIES
        || entry.stack_depth > MAX_PAGE_STACK_DEPTH
        || entry.begin_count > entry.entry_count
        || entry.begin_cycle > entry.end_cycle
    {
        return Err(IndexError::malformed(
            "Directory",
            "page counts or cycles are inconsistent",
        ));
    }
    Ok(entry)
}

/// Inflate a stored blob, verifying its checksum first.
pub(crate) fn inflate_blob(
    blob: &BlobRef,
    stored: Vec<u8>,
    blob_codec: Codec,
    what: &'static str,
) -> Result<Vec<u8>, IndexError> {
    if stored.len() != blob.stored_len as usize || checksum(&stored) != blob.checksum {
        return Err(IndexError::malformed(what, "checksum mismatch"));
    }
    inflate(blob.codec(blob_codec), stored, blob.raw_len as usize, what)
}

pub(crate) fn inflate(
    codec: Codec,
    stored: Vec<u8>,
    raw_len: usize,
    what: &'static str,
) -> Result<Vec<u8>, IndexError> {
    if codec == Codec::Raw {
        return Ok(stored);
    }
    let mut raw = vec![0_u8; raw_len];
    match codec {
        Codec::Lz4 => {
            let written = lz4_flex::block::decompress_into(&stored, &mut raw)
                .map_err(|error| IndexError::malformed(what, error.to_string()))?;
            if written == raw_len {
                return Ok(raw);
            }
        }
        Codec::Deflate => {
            use flate2::{Decompress, FlushDecompress, Status};

            let mut decoder = Decompress::new(false);
            let status = decoder
                .decompress(&stored, &mut raw, FlushDecompress::Finish)
                .map_err(|error| IndexError::malformed(what, error.to_string()))?;
            if status == Status::StreamEnd
                && decoder.total_in() == stored.len() as u64
                && decoder.total_out() == raw_len as u64
            {
                return Ok(raw);
            }
        }
        Codec::Raw => unreachable!(),
    }
    Err(IndexError::malformed(
        what,
        "compressed data has the wrong length",
    ))
}

/// Compress when the result is smaller and meets the reader's size bounds.
pub(crate) fn compress(raw: Vec<u8>, codec: Codec) -> Result<Vec<u8>, IndexError> {
    Ok(try_compress(&raw, codec)?.unwrap_or(raw))
}

pub(crate) fn try_compress(raw: &[u8], codec: Codec) -> Result<Option<Vec<u8>>, IndexError> {
    let compressed = match codec {
        Codec::Raw => return Ok(None),
        Codec::Lz4 => lz4_flex::block::compress(raw),
        Codec::Deflate => {
            use std::io::Write;

            let mut encoder =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(raw)?;
            encoder.finish()?
        }
    };
    Ok(codec
        .valid_lengths(compressed.len() as u64, raw.len() as u64)
        .then_some(compressed))
}
