//! Byte-range sources an index reader asks for data.
//!
//! The reader never assumes the whole index is in memory. Every read names an
//! absolute offset and length, so the same reader can sit on a local file, an
//! in-memory buffer, `File.slice` in a browser, or HTTP range requests.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// A random-access byte source.
pub trait RangeSource {
    /// Total length of the source in bytes.
    fn len(&self) -> u64;

    /// True when the source holds no bytes.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read exactly `len` bytes at `offset`.
    fn read_range(&self, offset: u64, len: usize) -> io::Result<Vec<u8>>;

    /// Read several ranges that the caller needs together. A remote source can
    /// issue these in parallel or coalesce neighbours; each range counts as one
    /// request and the whole call as one round trip.
    fn read_ranges(&self, ranges: &[(u64, usize)]) -> io::Result<Vec<Vec<u8>>> {
        ranges
            .iter()
            .map(|&(offset, len)| self.read_range(offset, len))
            .collect()
    }
}

fn check_range(total: u64, offset: u64, len: usize) -> io::Result<()> {
    let end = u64::try_from(len)
        .ok()
        .and_then(|len| offset.checked_add(len))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflows u64"))?;
    if end > total {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("range {offset}..{end} is beyond the {total}-byte source"),
        ));
    }
    Ok(())
}

/// A local file read with positioned reads.
#[derive(Debug)]
pub struct FileSource {
    file: Mutex<File>,
    len: u64,
}

impl FileSource {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file: Mutex::new(file),
            len,
        })
    }
}

impl RangeSource for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_range(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        check_range(self.len, offset, len)?;
        let mut file = self
            .file
            .lock()
            .map_err(|_| io::Error::other("index file lock was poisoned"))?;
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0_u8; len];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }
}

/// An index already held in memory.
#[derive(Clone, Debug)]
pub struct MemorySource<B>(pub B);

impl<B: AsRef<[u8]>> RangeSource for MemorySource<B> {
    fn len(&self) -> u64 {
        self.0.as_ref().len() as u64
    }

    fn read_range(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        check_range(self.len(), offset, len)?;
        let start = usize::try_from(offset).map_err(io::Error::other)?;
        Ok(self.0.as_ref()[start..start + len].to_vec())
    }
}

/// Requests, round trips and bytes a reader has asked for so far.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct ReadStats {
    /// Individual byte ranges.
    pub requests: u64,
    /// Calls that a remote source would serve as one round trip.
    pub round_trips: u64,
    pub bytes: u64,
}

impl ReadStats {
    #[must_use]
    pub fn since(self, earlier: Self) -> Self {
        Self {
            requests: self.requests - earlier.requests,
            round_trips: self.round_trips - earlier.round_trips,
            bytes: self.bytes - earlier.bytes,
        }
    }
}

/// Wraps a source and records every request made through it.
#[derive(Debug, Default)]
pub struct CountingSource<S> {
    inner: S,
    requests: AtomicU64,
    round_trips: AtomicU64,
    bytes: AtomicU64,
}

impl<S> CountingSource<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            requests: AtomicU64::new(0),
            round_trips: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        }
    }

    #[must_use]
    pub fn stats(&self) -> ReadStats {
        ReadStats {
            requests: self.requests.load(Ordering::Relaxed),
            round_trips: self.round_trips.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
        }
    }

    pub fn inner(&self) -> &S {
        &self.inner
    }
}

impl<S: RangeSource> RangeSource for CountingSource<S> {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_range(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.round_trips.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(len as u64, Ordering::Relaxed);
        self.inner.read_range(offset, len)
    }

    fn read_ranges(&self, ranges: &[(u64, usize)]) -> io::Result<Vec<Vec<u8>>> {
        self.requests
            .fetch_add(ranges.len() as u64, Ordering::Relaxed);
        self.round_trips.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(
            ranges.iter().map(|&(_, len)| len as u64).sum(),
            Ordering::Relaxed,
        );
        self.inner.read_ranges(ranges)
    }
}

impl<S: RangeSource + ?Sized> RangeSource for &S {
    fn len(&self) -> u64 {
        (**self).len()
    }

    fn read_range(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        (**self).read_range(offset, len)
    }

    fn read_ranges(&self, ranges: &[(u64, usize)]) -> io::Result<Vec<Vec<u8>>> {
        (**self).read_ranges(ranges)
    }
}
