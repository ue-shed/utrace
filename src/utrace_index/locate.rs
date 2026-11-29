//! Find a fresh index for a trace, or build one, with no setup step.
//!
//! An index lives next to its trace as `<trace>.utidx`. When that directory
//! cannot be written, it goes to a per-user cache directory instead:
//! `$UASSET_INDEX_DIR` if set, otherwise `%LOCALAPPDATA%\uasset\utrace-index`
//! on Windows and `$XDG_CACHE_HOME/uasset/utrace-index` (or
//! `~/.cache/uasset/utrace-index`) elsewhere, named after the trace file and
//! a hash of its absolute path. Lookups try next to the trace first, then the
//! cache. An index that is missing, stale, damaged or of another format
//! version is rebuilt.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;

use super::IndexError;
use super::build::{BuildOptions, BuildReport, decode_trace, default_index_path, write_index_file};
use super::reader::{SourceCheck, SourceCheckMode, TraceIndex};
use super::source::{CountingSource, FileSource};
use crate::utrace::SourceFingerprint;

/// Why an index was (re)built.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "detail")]
#[non_exhaustive]
pub enum BuildReason {
    Missing,
    Stale,
    OtherFormatVersion(u32),
    Unreadable(String),
}

/// What happened when a trace's index was opened.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AutoBuild {
    pub reason: BuildReason,
    pub index_path: String,
    /// True when the trace's directory could not be written.
    pub used_cache_directory: bool,
    pub elapsed_ms: f64,
    pub report: BuildReport,
}

/// An index ready to answer questions about a trace.
pub struct OpenedIndex {
    pub index: TraceIndex<CountingSource<FileSource>>,
    pub path: PathBuf,
    pub check: SourceCheck,
    pub built: Option<AutoBuild>,
}

#[derive(Clone, Debug)]
pub struct LocateOptions {
    pub source_check: SourceCheckMode,
    pub build: BuildOptions,
    /// Fallback directory; [`default_cache_dir`] when `None`.
    pub cache_dir: Option<PathBuf>,
}

impl Default for LocateOptions {
    fn default() -> Self {
        Self {
            source_check: SourceCheckMode::Sampled,
            build: BuildOptions::default(),
            cache_dir: None,
        }
    }
}

/// The per-user directory for indexes of traces in unwritable directories.
#[must_use]
pub fn default_cache_dir() -> Option<PathBuf> {
    let from = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(dir) = from("UASSET_INDEX_DIR") {
        return Some(PathBuf::from(dir));
    }
    let base = if cfg!(windows) {
        from("LOCALAPPDATA").map(PathBuf::from)
    } else {
        from("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| from("HOME").map(|home| PathBuf::from(home).join(".cache")))
    }?;
    Some(base.join("uasset").join("utrace-index"))
}

/// Where a trace's index is looked for: next to it, then in `cache_dir`.
#[must_use]
pub fn index_locations(trace: &Path, cache_dir: Option<&Path>) -> (PathBuf, Option<PathBuf>) {
    let beside = default_index_path(trace);
    let cache = cache_dir.map(|dir| {
        let absolute = std::path::absolute(trace).unwrap_or_else(|_| trace.to_path_buf());
        let mut hash = SourceFingerprint::new();
        hash.update(absolute.to_string_lossy().as_bytes());
        let name = trace.file_name().map_or_else(
            || "trace".into(),
            |name| name.to_string_lossy().into_owned(),
        );
        dir.join(format!("{name}-{:016x}.utidx", hash.finish().fingerprint))
    });
    (beside, cache)
}

fn reason_for(error: &IndexError) -> BuildReason {
    match error {
        IndexError::Stale(_) => BuildReason::Stale,
        IndexError::UnsupportedVersion(version) => BuildReason::OtherFormatVersion(*version),
        error => BuildReason::Unreadable(error.to_string()),
    }
}

fn open_checked(
    path: &Path,
    trace: &Path,
    mode: SourceCheckMode,
) -> Result<(TraceIndex<CountingSource<FileSource>>, SourceCheck), IndexError> {
    let index = TraceIndex::open(CountingSource::new(FileSource::open(path)?))?;
    let check = index.check_source(trace, mode)?;
    Ok((index, check))
}

/// Open a fresh index for `trace`, building one when there is none.
/// `notify` is told before a build starts, with the reason and destination.
pub fn open_for_trace(
    trace: &Path,
    options: &LocateOptions,
    mut notify: impl FnMut(&BuildReason, &Path),
) -> Result<OpenedIndex, IndexError> {
    if !trace.is_file() {
        return Err(IndexError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("trace {} does not exist", trace.display()),
        )));
    }
    let cache_dir = options.cache_dir.clone().or_else(default_cache_dir);
    let (beside, cache) = index_locations(trace, cache_dir.as_deref());
    let mut reason = BuildReason::Missing;
    for candidate in std::iter::once(&beside).chain(cache.as_ref()) {
        if !candidate.exists() {
            continue;
        }
        match open_checked(candidate, trace, options.source_check) {
            Ok((index, check)) => {
                return Ok(OpenedIndex {
                    index,
                    path: candidate.clone(),
                    check,
                    built: None,
                });
            }
            Err(error) => reason = reason_for(&error),
        }
    }
    notify(&reason, &beside);
    let started = Instant::now();
    let decoded = decode_trace(trace, options.build.embed_digest)?;
    let input = decoded.write_input();
    let (path, used_cache_directory, mut report) =
        match write_index_file(&input, options.build.clone(), &beside) {
            Ok(report) => (beside, false, report),
            Err(beside_error) => {
                let Some(cache) = cache else {
                    return Err(beside_error);
                };
                if let Some(parent) = cache.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let report = write_index_file(&input, options.build.clone(), &cache)?;
                (cache, true, report)
            }
        };
    report.decode_ms = decoded.decode_ms;
    report.finish_ms = decoded.finish_ms;
    let (index, check) = open_checked(&path, trace, options.source_check)?;
    Ok(OpenedIndex {
        index,
        check,
        built: Some(AutoBuild {
            reason,
            index_path: path.to_string_lossy().into_owned(),
            used_cache_directory,
            elapsed_ms: started.elapsed().as_secs_f64() * 1_000.0,
            report,
        }),
        path,
    })
}
