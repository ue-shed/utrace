//! Storage abstraction for decoded per-thread UTrace streams.
//!
//! On wasm and in unit tests, streams stay in heap `Vec<u8>` buffers with a
//! bounded byte cap. On native builds, large streams can spill to OS temporary
//! files and be memory-mapped for read-only provider passes, keeping peak RSS
//! bounded even on multi-gigabyte captures.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Deref;

#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
#[cfg(not(target_arch = "wasm32"))]
use std::io::{self, BufWriter, Write};

#[cfg(not(target_arch = "wasm32"))]
use crate::utrace::TraceErrorKind;
use crate::utrace::{TraceError, decompress_lz4_into_stream};

/// Streams smaller than this stay in memory even in `TempFiles` mode so idle
/// threads and small test captures never touch the filesystem.
#[cfg(not(target_arch = "wasm32"))]
const SPILL_THRESHOLD_BYTES: usize = 64 * 1024;
#[cfg(not(target_arch = "wasm32"))]
const WRITE_BUFFER_BYTES: usize = 64 * 1024;
const TAIL_DRAIN_THRESHOLD: usize = 4 * 1024;

/// Map an immutable file read-only.
///
/// This is the single `unsafe` call site in the crate; callers must ensure the
/// underlying file is not mutated or truncated while the mapping is live.
#[cfg(not(target_arch = "wasm32"))]
#[allow(unsafe_code)]
pub fn map_file_readonly(file: &File) -> io::Result<memmap2::Mmap> {
    // SAFETY: Used only on read-only capture inputs or private, flushed temp
    // files owned by `MappedStream` that are never written to again.
    unsafe { memmap2::Mmap::map(file) }
}

/// Where decoded per-thread streams live during and after packet transport.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum StreamStorage {
    /// Keep all decoded per-thread streams in memory (wasm and default tests).
    #[default]
    Memory,
    /// Spill large per-thread streams to temporary files and memory-map them
    /// for reading.
    #[cfg(not(target_arch = "wasm32"))]
    TempFiles,
}

/// Transport storage and decoded-byte cap for native or in-memory decoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamDecodeConfig {
    pub storage: StreamStorage,
    /// Total decoded bytes allowed across all thread streams (`None` = unlimited).
    pub max_decoded_bytes: Option<u64>,
}

impl StreamDecodeConfig {
    /// In-memory storage with the default 1 GiB cap.
    #[must_use]
    pub const fn memory() -> Self {
        Self {
            storage: StreamStorage::Memory,
            max_decoded_bytes: Some(crate::utrace_session::MAX_INPUT_BYTES as u64),
        }
    }

    /// Disk-backed temporary file storage with an optional decoded-byte cap.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub const fn temp_files(max_decoded_bytes: Option<u64>) -> Self {
        Self {
            storage: StreamStorage::TempFiles,
            max_decoded_bytes,
        }
    }
}

impl Default for StreamDecodeConfig {
    fn default() -> Self {
        Self::memory()
    }
}

/// A read-only memory-mapped temporary file backing one thread's decoded stream.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct MappedStream {
    // Field drop order is declaration order: `mmap` MUST drop before `_file`
    // so Windows releases the mapping before the delete-on-close handle closes.
    mmap: Option<memmap2::Mmap>,
    _file: File,
}

#[cfg(not(target_arch = "wasm32"))]
impl MappedStream {
    fn as_slice(&self) -> &[u8] {
        self.mmap.as_deref().unwrap_or(&[])
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl fmt::Debug for MappedStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MappedStream")
            .field("len", &self.as_slice().len())
            .finish()
    }
}

/// Read-only decoded byte stream for a single trace thread.
pub(crate) enum DecodedStream {
    Memory(Vec<u8>),
    #[cfg(not(target_arch = "wasm32"))]
    Mapped(MappedStream),
}

impl DecodedStream {
    #[must_use]
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Memory(bytes) => bytes.as_slice(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Mapped(mapped) => mapped.as_slice(),
        }
    }
}

impl Default for DecodedStream {
    fn default() -> Self {
        Self::Memory(Vec::new())
    }
}

impl From<Vec<u8>> for DecodedStream {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Memory(bytes)
    }
}

impl Deref for DecodedStream {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for DecodedStream {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for DecodedStream {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for DecodedStream {}

impl fmt::Debug for DecodedStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(bytes) => formatter
                .debug_tuple("DecodedStream::Memory")
                .field(&bytes.len())
                .finish(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Mapped(mapped) => formatter
                .debug_tuple("DecodedStream::Mapped")
                .field(mapped)
                .finish(),
        }
    }
}

/// Map from protocol thread id to its decoded byte stream.
pub(crate) type StreamMap = BTreeMap<u16, DecodedStream>;

/// Writable per-thread stream buffer used while decoding transport packets.
pub(crate) enum StreamBuffer {
    Memory(Vec<u8>),
    #[cfg(not(target_arch = "wasm32"))]
    TempFile(TempFileStreamBuffer),
    /// Keeps only the unconsumed tail for forward-only streaming (bookmarks-only).
    DiscardTail(DiscardTailStreamBuffer),
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct TempFileStreamBuffer {
    writer: Option<BufWriter<File>>,
    total_len: usize,
    tail_offset: usize,
    tail: Vec<u8>,
    keep_tail: bool,
}

pub(crate) struct DiscardTailStreamBuffer {
    total_len: usize,
    tail_offset: usize,
    tail: Vec<u8>,
}

impl StreamBuffer {
    pub(crate) fn new(storage: StreamStorage, keep_tail: bool) -> Self {
        let _ = keep_tail;
        match storage {
            StreamStorage::Memory => Self::Memory(Vec::new()),
            #[cfg(not(target_arch = "wasm32"))]
            StreamStorage::TempFiles => Self::TempFile(TempFileStreamBuffer {
                writer: None,
                total_len: 0,
                tail_offset: 0,
                tail: Vec::new(),
                keep_tail,
            }),
        }
    }

    pub(crate) fn new_discard_tail() -> Self {
        Self::DiscardTail(DiscardTailStreamBuffer {
            total_len: 0,
            tail_offset: 0,
            tail: Vec::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Memory(bytes) => bytes.len(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::TempFile(buffer) => buffer.total_len,
            Self::DiscardTail(buffer) => buffer.total_len,
        }
    }

    /// Returns the unread slice starting at stream offset `cursor`.
    pub(crate) fn unconsumed(&self, cursor: usize) -> &[u8] {
        match self {
            Self::Memory(bytes) => {
                if cursor >= bytes.len() {
                    &[]
                } else {
                    &bytes[cursor..]
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            Self::TempFile(buffer) => {
                debug_assert!(
                    cursor >= buffer.tail_offset,
                    "cursor {cursor} moved backwards before tail_offset {}",
                    buffer.tail_offset
                );
                let relative = cursor - buffer.tail_offset;
                if relative >= buffer.tail.len() {
                    &[]
                } else {
                    &buffer.tail[relative..]
                }
            }
            Self::DiscardTail(buffer) => {
                debug_assert!(
                    cursor >= buffer.tail_offset,
                    "cursor {cursor} moved backwards before tail_offset {}",
                    buffer.tail_offset
                );
                let relative = cursor - buffer.tail_offset;
                if relative >= buffer.tail.len() {
                    &[]
                } else {
                    &buffer.tail[relative..]
                }
            }
        }
    }

    /// Notify the buffer that incremental parsing has consumed up to `new_cursor`.
    pub(crate) fn advance_cursor(&mut self, new_cursor: usize) {
        match self {
            Self::Memory(_) => {}
            #[cfg(not(target_arch = "wasm32"))]
            Self::TempFile(buffer) => {
                if buffer.writer.is_some() && new_cursor > buffer.tail_offset {
                    let drop_len = (new_cursor - buffer.tail_offset).min(buffer.tail.len());
                    if drop_len == buffer.tail.len() {
                        buffer.tail.clear();
                        buffer.tail_offset = new_cursor;
                    } else if drop_len >= TAIL_DRAIN_THRESHOLD {
                        buffer.tail.drain(..drop_len);
                        buffer.tail_offset += drop_len;
                    }
                }
            }
            Self::DiscardTail(buffer) => {
                if new_cursor > buffer.tail_offset {
                    let drop_len = (new_cursor - buffer.tail_offset).min(buffer.tail.len());
                    if drop_len == buffer.tail.len() {
                        buffer.tail.clear();
                        buffer.tail_offset = new_cursor;
                    } else if drop_len >= TAIL_DRAIN_THRESHOLD {
                        buffer.tail.drain(..drop_len);
                        buffer.tail_offset += drop_len;
                    }
                }
            }
        }
    }

    pub(crate) fn append_slice(
        &mut self,
        bytes: &[u8],
        packet_offset: u64,
    ) -> Result<(), TraceError> {
        let _ = packet_offset;
        match self {
            Self::Memory(stream) => {
                stream.extend_from_slice(bytes);
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            Self::TempFile(buffer) => buffer.append_slice(bytes, packet_offset),
            Self::DiscardTail(buffer) => {
                buffer.tail.extend_from_slice(bytes);
                buffer.total_len += bytes.len();
                Ok(())
            }
        }
    }

    pub(crate) fn append_lz4(
        &mut self,
        compressed: &[u8],
        decoded_len: usize,
        packet_offset: u64,
        scratch: &mut Vec<u8>,
    ) -> Result<(), TraceError> {
        let _ = scratch;
        match self {
            Self::Memory(stream) => {
                decompress_lz4_into_stream(stream, compressed, decoded_len, packet_offset)
            }
            #[cfg(not(target_arch = "wasm32"))]
            Self::TempFile(buffer) => {
                if buffer.writer.is_none()
                    && buffer.total_len.saturating_add(decoded_len) <= SPILL_THRESHOLD_BYTES
                {
                    decompress_lz4_into_stream(
                        &mut buffer.tail,
                        compressed,
                        decoded_len,
                        packet_offset,
                    )?;
                    buffer.total_len += decoded_len;
                    return Ok(());
                }
                scratch.clear();
                decompress_lz4_into_stream(scratch, compressed, decoded_len, packet_offset)?;
                buffer.append_slice(scratch, packet_offset)
            }
            Self::DiscardTail(buffer) => {
                decompress_lz4_into_stream(
                    &mut buffer.tail,
                    compressed,
                    decoded_len,
                    packet_offset,
                )?;
                buffer.total_len += decoded_len;
                Ok(())
            }
        }
    }

    pub(crate) fn finish(self) -> Result<DecodedStream, TraceError> {
        match self {
            Self::Memory(stream) => Ok(DecodedStream::Memory(stream)),
            #[cfg(not(target_arch = "wasm32"))]
            Self::TempFile(buffer) => buffer.finish(),
            Self::DiscardTail(_) => Ok(DecodedStream::Memory(Vec::new())),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl TempFileStreamBuffer {
    fn append_slice(&mut self, bytes: &[u8], packet_offset: u64) -> Result<(), TraceError> {
        if self.writer.is_none()
            && self.total_len.saturating_add(bytes.len()) <= SPILL_THRESHOLD_BYTES
        {
            self.tail.extend_from_slice(bytes);
            self.total_len += bytes.len();
            return Ok(());
        }
        if self.writer.is_none() {
            let file = tempfile::tempfile().map_err(|error| temp_io_error(packet_offset, error))?;
            let mut writer = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);
            if !self.tail.is_empty() {
                writer
                    .write_all(&self.tail)
                    .map_err(|error| temp_io_error(packet_offset, error))?;
            }
            if !self.keep_tail {
                self.tail.clear();
                self.tail.shrink_to_fit();
                self.tail_offset = self.total_len;
            }
            self.writer = Some(writer);
        }
        let writer = self.writer.as_mut().expect("writer initialized above");
        writer
            .write_all(bytes)
            .map_err(|error| temp_io_error(packet_offset, error))?;
        if self.keep_tail {
            self.tail.extend_from_slice(bytes);
        } else {
            self.tail_offset = self.total_len + bytes.len();
        }
        self.total_len += bytes.len();
        Ok(())
    }

    fn finish(mut self) -> Result<DecodedStream, TraceError> {
        let Some(mut writer) = self.writer.take() else {
            return Ok(DecodedStream::Memory(self.tail));
        };
        self.tail.clear();
        self.tail.shrink_to_fit();
        writer
            .flush()
            .map_err(|error| temp_io_error(self.total_len as u64, error))?;
        let file = writer
            .into_inner()
            .map_err(|error| temp_io_error(self.total_len as u64, error.into_error()))?;
        if self.total_len == 0 {
            return Ok(DecodedStream::Memory(Vec::new()));
        }
        let mmap = map_file_readonly(&file)
            .map_err(|error| temp_io_error(self.total_len as u64, error))?;
        Ok(DecodedStream::Mapped(MappedStream {
            mmap: Some(mmap),
            _file: file,
        }))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn temp_io_error(offset: u64, error: io::Error) -> TraceError {
    TraceError::new(
        TraceErrorKind::ResourceLimit,
        offset,
        "Packet.Data",
        format!("decoded stream temp file failed: {error}"),
    )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn temp_file_stream_spills_maps_and_drops_cleanly() {
        let mut buffer = StreamBuffer::new(StreamStorage::TempFiles, true);
        let chunk = vec![0xAB_u8; 32 * 1024];
        buffer.append_slice(&chunk, 0).unwrap();
        assert_eq!(buffer.unconsumed(0).len(), 32 * 1024);
        buffer.advance_cursor(16 * 1024);
        // Still below spill threshold, so it remains in memory.
        assert_eq!(buffer.unconsumed(16 * 1024).len(), 16 * 1024);

        // Push past SPILL_THRESHOLD_BYTES.
        buffer.append_slice(&chunk, 32 * 1024).unwrap();
        buffer.append_slice(&chunk, 64 * 1024).unwrap();
        assert_eq!(buffer.len(), 96 * 1024);
        assert_eq!(buffer.unconsumed(16 * 1024).len(), 80 * 1024);
        buffer.advance_cursor(96 * 1024);
        assert!(buffer.unconsumed(96 * 1024).is_empty());

        let decoded = buffer.finish().unwrap();
        assert!(matches!(decoded, DecodedStream::Mapped(_)));
        assert_eq!(decoded.len(), 96 * 1024);
        assert!(decoded.iter().all(|&b| b == 0xAB));
        drop(decoded);
    }

    #[test]
    fn discard_tail_drops_consumed_bytes() {
        let mut buffer = StreamBuffer::new_discard_tail();
        buffer.append_slice(&[1, 2, 3, 4, 5, 6], 0).unwrap();
        assert_eq!(buffer.unconsumed(0), &[1, 2, 3, 4, 5, 6]);
        buffer.advance_cursor(6);
        assert!(buffer.unconsumed(6).is_empty());
        buffer.append_slice(&[7, 8], 6).unwrap();
        assert_eq!(buffer.unconsumed(6), &[7, 8]);
        let decoded = buffer.finish().unwrap();
        assert!(decoded.is_empty());
    }
}
