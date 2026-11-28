//! Experimental on-disk layout of a UTrace index (`.utidx`), version 1.
//!
//! ```text
//! header   16 B   magic "UTRCIDX\0", format version u32, flags u32
//! pages    ...    CPU page bodies, each raw or LZ4 block compressed
//! sections ...    catalogs, page directory, scope postings, frames, ...
//! manifest ...    source identity, timeline facts, section and thread tables
//! trailer  32 B   manifest offset u64, length u32, checksum u32,
//!                 format version u32, reserved u32, magic "UTRCIDXE"
//! ```
//!
//! A reader opens an index from its tail: the trailer locates the manifest,
//! and the manifest locates every section. Opening reads no page data and no
//! section. All integers are little endian. Unknown section kinds are skipped
//! so later writers can add sections without breaking version-1 readers.

use serde::Serialize;
use uasset_parser::{ArchiveLimits, Reader};

use super::IndexError;

pub(crate) const HEAD_MAGIC: [u8; 8] = *b"UTRCIDX\0";
pub(crate) const TAIL_MAGIC: [u8; 8] = *b"UTRCIDXE";
/// Experimental format version. Readers reject every other version.
pub const FORMAT_VERSION: u32 = 1;
pub(crate) const FLAG_EXPERIMENTAL: u32 = 1;
pub(crate) const HEADER_LEN: u64 = 16;
pub(crate) const TRAILER_LEN: usize = 32;
pub(crate) const MAX_MANIFEST_BYTES: u32 = 16 * 1024 * 1024;
pub(crate) const MAX_SECTION_RAW_BYTES: u64 = 512 * 1024 * 1024;
pub(crate) const MAX_PAGE_RAW_BYTES: u32 = 64 * 1024 * 1024;
pub(crate) const MAX_THREADS: u32 = 65_536;
pub(crate) const MAX_SECTIONS: u32 = 1_024;
pub(crate) const MAX_TEXT_BYTES: u32 = 64 * 1024;
/// LZ4 cannot expand input by more than this factor.
pub(crate) const MAX_LZ4_RATIO: u64 = 255;

pub(crate) const DIRECTORY_ENTRY_LEN: usize = 48;
pub(crate) const POSTINGS_ENTRY_LEN: usize = 28;
pub(crate) const SPEC_RECORD_LEN: usize = 12;
pub(crate) const METADATA_RECORD_LEN: usize = 16;
pub(crate) const FRAME_RECORD_LEN: usize = 32;
pub(crate) const BOOKMARK_RECORD_LEN: usize = 16;
pub(crate) const LOG_POINT_RECORD_LEN: usize = 32;
pub(crate) const LOG_MESSAGE_RECORD_LEN: usize = 12;
pub(crate) const NO_TEXT: u32 = u32::MAX;

/// Source sampling used by the cheap staleness check.
pub(crate) const SAMPLE_WINDOW_BYTES: u64 = 4_096;
pub(crate) const SAMPLE_WINDOWS: u64 = 17;

/// Sections a version-1 writer emits.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SectionKind {
    /// Timer names and rendered metadata names.
    Strings,
    /// `(spec id, name)` sorted by id.
    SpecCatalog,
    /// `(metadata id, spec id, rendered name)` sorted by id.
    MetadataCatalog,
    /// One fixed record per CPU page, threads concatenated in thread order.
    PageDirectory,
    /// Per resolved spec id: where its page list is and how many scopes began.
    PostingsDirectory,
    /// Delta-varint page ordinals per spec id.
    PostingsData,
    /// Frame table from frame markers.
    Frames,
    /// Individual bookmarks with rendered messages.
    Bookmarks,
    /// Log points: category, verbosity and format string.
    LogPoints,
    /// Individual log messages `(cycle, log point)` sorted by cycle.
    LogMessages,
}

impl SectionKind {
    const ALL: [Self; 10] = [
        Self::Strings,
        Self::SpecCatalog,
        Self::MetadataCatalog,
        Self::PageDirectory,
        Self::PostingsDirectory,
        Self::PostingsData,
        Self::Frames,
        Self::Bookmarks,
        Self::LogPoints,
        Self::LogMessages,
    ];

    pub(crate) const fn wire(self) -> u16 {
        match self {
            Self::Strings => 1,
            Self::SpecCatalog => 2,
            Self::MetadataCatalog => 3,
            Self::PageDirectory => 4,
            Self::PostingsDirectory => 5,
            Self::PostingsData => 6,
            Self::Frames => 7,
            Self::Bookmarks => 8,
            Self::LogPoints => 9,
            Self::LogMessages => 10,
        }
    }

    fn from_wire(value: u16) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.wire() == value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Codec {
    Raw,
    Lz4,
}

impl Codec {
    const fn wire(self) -> u16 {
        match self {
            Self::Raw => 0,
            Self::Lz4 => 1,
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
    pub(crate) checksum: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ThreadEntry {
    pub thread_id: u16,
    pub name: String,
    pub first_page: u32,
    pub page_count: u32,
    pub completed_scope_count: u64,
    pub begin_cycle: u64,
    pub end_cycle: u64,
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
    pub experimental: bool,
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
    pub sections: Vec<SectionEntry>,
    pub threads: Vec<ThreadEntry>,
}

impl Manifest {
    pub(crate) fn section(&self, kind: SectionKind) -> Option<&SectionEntry> {
        self.sections.iter().find(|section| section.kind == kind)
    }
}

/// One CPU page as the directory describes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DirectoryEntry {
    pub(crate) begin_cycle: u64,
    pub(crate) end_cycle: u64,
    pub(crate) offset: u64,
    pub(crate) stored_len: u32,
    pub(crate) raw_len: u32,
    pub(crate) entry_count: u32,
    pub(crate) begin_count: u32,
    pub(crate) stack_depth: u32,
    pub(crate) checksum: u32,
}

impl DirectoryEntry {
    pub(crate) fn codec(&self) -> Codec {
        if self.stored_len == self.raw_len {
            Codec::Raw
        } else {
            Codec::Lz4
        }
    }
}

/// Where one spec's page list lives inside the postings data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PostingsEntry {
    pub(crate) spec_id: u32,
    pub(crate) page_count: u32,
    pub(crate) offset: u64,
    pub(crate) len: u32,
    /// Scopes of this spec begun anywhere in the trace.
    pub(crate) begin_count: u64,
}

/// FNV-1a 64, folded to 32 bits, over stored bytes.
pub(crate) fn checksum(bytes: &[u8]) -> u32 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash ^ (hash >> 32)) as u32
}

/// Little-endian append helpers for writers.
pub(crate) trait PutLe {
    fn put_u8(&mut self, value: u8);
    fn put_u16(&mut self, value: u16);
    fn put_u32(&mut self, value: u32);
    fn put_u64(&mut self, value: u64);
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
    fn put_text(&mut self, value: &str) {
        let mut end = value.len().min(MAX_TEXT_BYTES as usize);
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        self.put_u32(end as u32);
        self.extend_from_slice(&value.as_bytes()[..end]);
    }
}

pub(crate) fn encode_header() -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN as usize);
    out.extend_from_slice(&HEAD_MAGIC);
    out.put_u32(FORMAT_VERSION);
    out.put_u32(FLAG_EXPERIMENTAL);
    out
}

pub(crate) fn encode_trailer(manifest_offset: u64, manifest: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(TRAILER_LEN);
    out.put_u64(manifest_offset);
    out.put_u32(u32::try_from(manifest.len()).expect("manifest is bounded"));
    out.put_u32(checksum(manifest));
    out.put_u32(FORMAT_VERSION);
    out.put_u32(0);
    out.extend_from_slice(&TAIL_MAGIC);
    out
}

/// Manifest location read from the trailer.
pub(crate) struct Trailer {
    pub(crate) manifest_offset: u64,
    pub(crate) manifest_len: u32,
    pub(crate) manifest_checksum: u32,
}

pub(crate) fn decode_trailer(bytes: &[u8], file_len: u64) -> Result<Trailer, IndexError> {
    let mut reader = Reader::new(bytes);
    let manifest_offset = reader.read_u64("Trailer.ManifestOffset")?;
    let manifest_len = reader.read_u32("Trailer.ManifestLen")?;
    let manifest_checksum = reader.read_u32("Trailer.ManifestChecksum")?;
    let version = reader.read_u32("Trailer.FormatVersion")?;
    let _reserved = reader.read_u32("Trailer.Reserved")?;
    let magic = reader.read_bytes(8, "Trailer.Magic")?;
    if magic != TAIL_MAGIC {
        return Err(IndexError::NotAnIndex);
    }
    if version != FORMAT_VERSION {
        return Err(IndexError::UnsupportedVersion(version));
    }
    let manifest_end = manifest_offset.checked_add(u64::from(manifest_len));
    if manifest_len > MAX_MANIFEST_BYTES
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
        manifest_checksum,
    })
}

pub(crate) fn encode_manifest(manifest: &Manifest) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_u32(manifest.format_version);
    out.put_u32(if manifest.experimental {
        FLAG_EXPERIMENTAL
    } else {
        0
    });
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
    out.put_u32(manifest.sections.len() as u32);
    for section in &manifest.sections {
        out.put_u16(section.kind.wire());
        out.put_u16(section.codec.wire());
        out.put_u64(section.offset);
        out.put_u64(section.stored_len);
        out.put_u64(section.raw_len);
        out.put_u64(section.item_count);
        out.put_u32(section.checksum);
    }
    out.put_u32(manifest.threads.len() as u32);
    for thread in &manifest.threads {
        out.put_u16(thread.thread_id);
        out.put_text(&thread.name);
        out.put_u32(thread.first_page);
        out.put_u32(thread.page_count);
        out.put_u64(thread.completed_scope_count);
        out.put_u64(thread.begin_cycle);
        out.put_u64(thread.end_cycle);
    }
    out
}

fn read_text(reader: &mut Reader<'_>, path: &'static str) -> Result<String, IndexError> {
    let len = reader.read_u32(path)?;
    if len > MAX_TEXT_BYTES {
        return Err(IndexError::malformed(path, "text is longer than the limit"));
    }
    let bytes = reader.read_bytes(len as usize, path)?;
    String::from_utf8(bytes.to_vec()).map_err(|_| IndexError::malformed(path, "text is not UTF-8"))
}

pub(crate) fn decode_manifest(bytes: &[u8], file_len: u64) -> Result<Manifest, IndexError> {
    let mut reader = Reader::with_limits(bytes, manifest_limits(bytes.len()));
    let format_version = reader.read_u32("Manifest.FormatVersion")?;
    if format_version != FORMAT_VERSION {
        return Err(IndexError::UnsupportedVersion(format_version));
    }
    let flags = reader.read_u32("Manifest.Flags")?;
    let builder = read_text(&mut reader, "Manifest.Builder")?;
    let name = read_text(&mut reader, "Manifest.Source.Name")?;
    let source = SourceRecord {
        name,
        bytes: reader.read_u64("Manifest.Source.Bytes")?,
        fingerprint: reader.read_u64("Manifest.Source.Fingerprint")?,
        sample_hash: reader.read_u64("Manifest.Source.SampleHash")?,
    };
    let cycle_frequency = Some(reader.read_u64("Manifest.CycleFrequency")?).filter(|f| *f > 0);
    let has_range = reader.read_u8("Manifest.HasRange")? != 0;
    let begin_cycle = reader.read_u64("Manifest.BeginCycle")?;
    let end_cycle = reader.read_u64("Manifest.EndCycle")?;
    let begin_count = reader.read_u64("Manifest.BeginCount")?;
    let completed_scope_count = reader.read_u64("Manifest.CompletedScopeCount")?;
    let dashboard_interval_count = reader.read_u64("Manifest.DashboardIntervalCount")?;
    let page_count = reader.read_u64("Manifest.PageCount")?;
    let entry_count = reader.read_u64("Manifest.EntryCount")?;
    let section_count = reader.read_u32("Manifest.SectionCount")?;
    if section_count > MAX_SECTIONS {
        return Err(IndexError::malformed(
            "Manifest.SectionCount",
            "too many sections",
        ));
    }
    let capacity =
        reader.checked_vec_capacity::<SectionEntry>(section_count as usize, 40, "Sections")?;
    let mut sections = Vec::with_capacity(capacity);
    for _ in 0..section_count {
        let kind = reader.read_u16("Section.Kind")?;
        let codec = match reader.read_u16("Section.Codec")? {
            0 => Codec::Raw,
            1 => Codec::Lz4,
            _ => return Err(IndexError::malformed("Section.Codec", "unknown codec")),
        };
        let offset = reader.read_u64("Section.Offset")?;
        let stored_len = reader.read_u64("Section.StoredLen")?;
        let raw_len = reader.read_u64("Section.RawLen")?;
        let item_count = reader.read_u64("Section.ItemCount")?;
        let checksum = reader.read_u32("Section.Checksum")?;
        let end = offset.checked_add(stored_len);
        if offset < HEADER_LEN
            || end.is_none_or(|end| end > file_len)
            || raw_len > MAX_SECTION_RAW_BYTES
            || (codec == Codec::Raw && raw_len != stored_len)
            || (codec == Codec::Lz4 && raw_len > stored_len.saturating_mul(MAX_LZ4_RATIO) + 16)
        {
            return Err(IndexError::malformed(
                "Section",
                "section location or size is invalid",
            ));
        }
        // Sections from a later writer are ignored by this reader.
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
    let thread_count = reader.read_u32("Manifest.ThreadCount")?;
    if thread_count > MAX_THREADS {
        return Err(IndexError::malformed(
            "Manifest.ThreadCount",
            "too many threads",
        ));
    }
    let capacity =
        reader.checked_vec_capacity::<ThreadEntry>(thread_count as usize, 38, "Threads")?;
    let mut threads = Vec::with_capacity(capacity);
    let mut next_page = 0_u64;
    for _ in 0..thread_count {
        let thread_id = reader.read_u16("Thread.Id")?;
        let name = read_text(&mut reader, "Thread.Name")?;
        let first_page = reader.read_u32("Thread.FirstPage")?;
        let thread_page_count = reader.read_u32("Thread.PageCount")?;
        if u64::from(first_page) != next_page {
            return Err(IndexError::malformed(
                "Thread.FirstPage",
                "thread pages are not contiguous",
            ));
        }
        next_page += u64::from(thread_page_count);
        threads.push(ThreadEntry {
            thread_id,
            name,
            first_page,
            page_count: thread_page_count,
            completed_scope_count: reader.read_u64("Thread.CompletedScopeCount")?,
            begin_cycle: reader.read_u64("Thread.BeginCycle")?,
            end_cycle: reader.read_u64("Thread.EndCycle")?,
        });
    }
    if next_page != page_count {
        return Err(IndexError::malformed(
            "Manifest.PageCount",
            "thread pages do not add up to the page count",
        ));
    }
    if reader.remaining() != 0 {
        return Err(IndexError::malformed("Manifest", "trailing manifest bytes"));
    }
    Ok(Manifest {
        format_version,
        experimental: flags & FLAG_EXPERIMENTAL != 0,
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
        sections,
        threads,
    })
}

/// Limits for parsing a buffer whose element counts come from the file.
pub(crate) fn manifest_limits(len: usize) -> ArchiveLimits {
    ArchiveLimits {
        max_array_elements: 64 * 1024 * 1024,
        max_string_code_units: MAX_TEXT_BYTES as usize,
        max_allocation_bytes: len.saturating_mul(4).max(1024),
    }
}

pub(crate) fn encode_directory_entry(entry: &DirectoryEntry, out: &mut Vec<u8>) {
    out.put_u64(entry.begin_cycle);
    out.put_u64(entry.end_cycle);
    out.put_u64(entry.offset);
    out.put_u32(entry.stored_len);
    out.put_u32(entry.raw_len);
    out.put_u32(entry.entry_count);
    out.put_u32(entry.begin_count);
    out.put_u32(entry.stack_depth);
    out.put_u32(entry.checksum);
}

pub(crate) fn decode_directory_entry(
    reader: &mut Reader<'_>,
    file_len: u64,
) -> Result<DirectoryEntry, IndexError> {
    let entry = DirectoryEntry {
        begin_cycle: reader.read_u64("Directory.BeginCycle")?,
        end_cycle: reader.read_u64("Directory.EndCycle")?,
        offset: reader.read_u64("Directory.Offset")?,
        stored_len: reader.read_u32("Directory.StoredLen")?,
        raw_len: reader.read_u32("Directory.RawLen")?,
        entry_count: reader.read_u32("Directory.EntryCount")?,
        begin_count: reader.read_u32("Directory.BeginCount")?,
        stack_depth: reader.read_u32("Directory.StackDepth")?,
        checksum: reader.read_u32("Directory.Checksum")?,
    };
    let end = entry.offset.checked_add(u64::from(entry.stored_len));
    if entry.offset < HEADER_LEN
        || end.is_none_or(|end| end > file_len)
        || entry.raw_len > MAX_PAGE_RAW_BYTES
        || entry.stored_len > entry.raw_len
        || u64::from(entry.raw_len) > u64::from(entry.stored_len) * MAX_LZ4_RATIO + 16
    {
        return Err(IndexError::malformed(
            "Directory",
            "page location or size is invalid",
        ));
    }
    Ok(entry)
}
