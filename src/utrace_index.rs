//! Experimental one-time trace index (`.utidx`, format version 1).
//!
//! An index is built once per capture and saved next to it. Afterwards,
//! questions about the capture are answered by reading only the parts of the
//! index they need: a small manifest at the tail, the catalogs, the page
//! directory, scope postings, and the CPU pages that overlap a range.
//!
//! The CPU pages are the encoded pages of the in-memory monotonic timeline
//! (`crate::utrace_monotonic_timeline`), so range queries and timer
//! statistics run the same code as the browser session over the loaded pages.
//! Readers fetch every byte through [`RangeSource`], which a browser can back
//! with HTTP range requests or `File.slice`.
//!
//! The format is experimental: readers accept only [`FORMAT_VERSION`] and
//! the layout may change without migration.

use std::fmt;
use std::io;

use serde::Serialize;

mod build;
mod format;
mod model;
mod query;
mod reader;
mod source;
mod verify;

#[cfg(test)]
mod tests;

pub use build::{BuildOptions, BuildReport, SectionSize, build_index, default_index_path};
pub use format::{Codec, FORMAT_VERSION, Manifest, SectionEntry, SectionKind, ThreadEntry};
pub use model::*;
pub use reader::{ReadProfile, SourceCheck, SourceCheckMode, TraceIndex};
pub use source::{CountingSource, FileSource, MemorySource, RangeSource, ReadStats};
pub use verify::{VerifyOptions, VerifyReport, verify_trace};

use crate::utrace::TraceError;
use crate::utrace_timeline::TimelineIndexError;

/// Why an index could not be built, opened or queried.
#[derive(Debug)]
#[non_exhaustive]
pub enum IndexError {
    Io(io::Error),
    /// The bytes do not end with an index trailer.
    NotAnIndex,
    UnsupportedVersion(u32),
    Malformed {
        what: String,
        detail: String,
    },
    /// The trace next to the index is not the one it was built from.
    Stale(Box<StaleSource>),
    InvalidQuery(String),
    NotFound(String),
    ResourceLimit(String),
    Trace(TraceError),
}

/// Recorded and observed identity of an index's source trace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StaleSource {
    pub path: String,
    pub check: SourceCheckMode,
    pub expected_bytes: u64,
    pub actual_bytes: u64,
    pub expected_hash: u64,
    pub actual_hash: u64,
}

impl IndexError {
    pub(crate) fn malformed(what: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Malformed {
            what: what.into(),
            detail: detail.into(),
        }
    }

    /// Stable snake_case kind for JSON error output.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Io(_) => "io",
            Self::NotAnIndex => "not_an_index",
            Self::UnsupportedVersion(_) => "unsupported_version",
            Self::Malformed { .. } => "malformed",
            Self::Stale(_) => "stale",
            Self::InvalidQuery(_) => "invalid_query",
            Self::NotFound(_) => "not_found",
            Self::ResourceLimit(_) => "resource_limit",
            Self::Trace(_) => "trace",
        }
    }
}

impl fmt::Display for IndexError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::NotAnIndex => formatter.write_str("file is not a UTrace index (.utidx)"),
            Self::UnsupportedVersion(version) => write!(
                formatter,
                "index format version {version} is not supported (this build reads version {FORMAT_VERSION}); rebuild the index"
            ),
            Self::Malformed { what, detail } => {
                write!(formatter, "index is damaged in {what}: {detail}")
            }
            Self::Stale(stale) => write!(
                formatter,
                "index is stale: it was built from a {}-byte trace (hash {:016x}) but {} is {} bytes (hash {:016x}); rebuild it with `uasset utrace index build`",
                stale.expected_bytes,
                stale.expected_hash,
                stale.path,
                stale.actual_bytes,
                stale.actual_hash
            ),
            Self::InvalidQuery(message)
            | Self::NotFound(message)
            | Self::ResourceLimit(message) => formatter.write_str(message),
            Self::Trace(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for IndexError {}

impl From<io::Error> for IndexError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<uasset_parser::ArchiveError> for IndexError {
    fn from(error: uasset_parser::ArchiveError) -> Self {
        Self::malformed(error.path().to_owned(), error.detail().to_owned())
    }
}

impl From<TraceError> for IndexError {
    fn from(error: TraceError) -> Self {
        Self::Trace(error)
    }
}

impl From<crate::utrace_monotonic_timeline::persist::PageDecodeError> for IndexError {
    fn from(error: crate::utrace_monotonic_timeline::persist::PageDecodeError) -> Self {
        Self::malformed("page", error.0)
    }
}

impl From<TimelineIndexError> for IndexError {
    fn from(error: TimelineIndexError) -> Self {
        match error {
            TimelineIndexError::Io(error) => Self::Io(error),
            TimelineIndexError::Malformed(message) => Self::malformed("timeline", message),
            TimelineIndexError::InvalidQuery(message) => Self::InvalidQuery(message),
            TimelineIndexError::ResourceLimit(message) => Self::ResourceLimit(message),
        }
    }
}
