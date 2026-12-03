//! Run bundles: one small, uploadable directory per benchmark run.
//!
//! [`build_bundle`] digests a capture, slices the windows the digest selected,
//! and describes both outputs in a versioned manifest. The source is read
//! once by the caller and borrowed by both passes. [`write_bundle`] writes
//! the three plain files into a directory; whoever uploads them can gzip
//! them, and the web run view accepts either form.
//!
//! The manifest is the entry point for readers: it names the other two files
//! relative to itself, pins each to its byte size and fingerprint, repeats
//! the analysis range and window reasons so a reader can describe the slice
//! before the digest arrives, and carries the parts of the slice report that
//! say what the slice does not reproduce. See `docs/utrace-run-bundle.md`.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::utrace::{DashboardOptions, SourceIdentity};
use crate::utrace_digest::{
    AnalysisRange, DIGEST_SCHEMA, DIGEST_SCHEMA_VERSION, DigestError, DigestOptions,
    DigestTransport, SelectedWindow, TraceDigest, digest_from_parts,
};
use crate::utrace_slice::{
    CpuSliceReport, PacketCompression, SliceError, SliceOptions, SliceReport, SliceWindow,
    slice_trace_from_decoded,
};
use crate::utrace_streams::StreamDecodeConfig;

/// Schema identifier embedded in every manifest.
pub const BUNDLE_SCHEMA: &str = "utrace-run-bundle";
/// Bumped whenever a manifest field is renamed, removed, or changes meaning.
pub const BUNDLE_SCHEMA_VERSION: u32 = 1;
/// File names inside a bundle directory. The manifest stores the other two
/// relative to itself, so readers must resolve them from the manifest.
pub const MANIFEST_FILE: &str = "bundle.json";
pub const DIGEST_FILE: &str = "digest.json";
pub const SLICE_FILE: &str = "slice.utrace";
pub const INDEX_FILE: &str = "index.utidx";

#[derive(Clone, Debug, PartialEq)]
pub struct BundleOptions {
    pub digest: DigestOptions,
    pub packet_compression: PacketCompression,
    /// File name recorded as the source; directories are stripped.
    pub source_name: String,
}

/// A built bundle held in memory, ready to write.
#[derive(Clone, Debug)]
pub struct RunBundle {
    pub manifest: BundleManifest,
    pub digest: TraceDigest,
    /// Exactly the bytes the manifest's digest size and fingerprint describe.
    pub digest_json: Vec<u8>,
    pub slice: Vec<u8>,
    /// The full slice report; the manifest keeps the parts readers need.
    pub slice_report: SliceReport,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum BundleError {
    Digest(DigestError),
    Slice(SliceError),
    /// The digest selected no windows (the range holds no completed Game
    /// frames), so there is nothing to slice.
    NoWindows,
    Serialize(serde_json::Error),
}

impl fmt::Display for BundleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Digest(error) => write!(formatter, "{error}"),
            Self::Slice(error) => write!(formatter, "{error}"),
            Self::NoWindows => formatter.write_str(
                "the digest selected no windows (no completed Game frames in the range), so there is nothing to slice",
            ),
            Self::Serialize(error) => write!(formatter, "failed to serialize bundle: {error}"),
        }
    }
}

impl std::error::Error for BundleError {}

impl From<DigestError> for BundleError {
    fn from(error: DigestError) -> Self {
        Self::Digest(error)
    }
}

impl From<SliceError> for BundleError {
    fn from(error: SliceError) -> Self {
        Self::Slice(error)
    }
}

impl From<serde_json::Error> for BundleError {
    fn from(error: serde_json::Error) -> Self {
        Self::Serialize(error)
    }
}

/// `bundle.json`: ties the digest and the slice to one source capture.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BundleManifest {
    pub schema: &'static str,
    pub schema_version: u32,
    pub tool: ToolInfo,
    pub source: SourceInfo,
    pub cycle_frequency: u64,
    pub range: AnalysisRange,
    /// The digest's windows in time order, with every reason each was kept.
    pub windows: Vec<SelectedWindow>,
    pub files: BundleFiles,
    pub slice: SliceSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unterminated_cpu_scopes_dropped: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ToolInfo {
    pub name: &'static str,
    pub version: &'static str,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SourceInfo {
    pub file_name: String,
    pub bytes: u64,
    /// `fnv1a64:<hex>` over the whole source, as in the digest.
    pub fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BundleFiles {
    pub digest: DigestFile,
    pub slice: SliceFile,
    /// The whole-capture index, when the bundle was written with one. A
    /// viewer reads it by byte ranges, so it carries no fingerprint of its
    /// own; its manifest records the source fingerprint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<IndexFile>,
}

/// A `.utidx` index of the whole source beside the bundle.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct IndexFile {
    pub path: &'static str,
    pub bytes: u64,
    pub format_version: u32,
}

/// Sizes and fingerprints describe the plain (uncompressed) file.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DigestFile {
    pub path: &'static str,
    pub bytes: u64,
    pub fingerprint: String,
    pub schema: &'static str,
    pub schema_version: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SliceFile {
    pub path: &'static str,
    pub bytes: u64,
    pub fingerprint: String,
    pub packet_compression: PacketCompression,
}

/// What a reader needs to trust the slice: which cycles it covers and what
/// it does not reproduce exactly.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SliceSummary {
    /// Windows as the slicer merged them (touching windows become one).
    pub kept_windows: Vec<SliceWindow>,
    /// Sum of kept window durations.
    pub kept_ms: f64,
    pub events_kept: u64,
    pub events_dropped: u64,
    pub cpu: CpuSliceReport,
    pub transport_events_dropped: u64,
    pub unwrapped_scope_events_kept: u64,
    pub gpu_zero_timestamps_dropped: u64,
    pub fallback_event_types: Vec<String>,
    pub not_preserved: Vec<String>,
}

fn fingerprint(bytes: &[u8]) -> String {
    format!(
        "fnv1a64:{:016x}",
        SourceIdentity::from_bytes(bytes).fingerprint
    )
}

/// Digest `source`, slice the digest's windows, and describe both.
pub fn build_bundle(source: &[u8], options: &BundleOptions) -> Result<RunBundle, BundleError> {
    build_bundle_with_config(source, options, StreamDecodeConfig::memory())
}

/// Digest `source`, slice the digest's windows, and describe both in a single
/// transport decode pass with explicit stream storage and byte-limit settings.
pub fn build_bundle_with_config(
    source: &[u8],
    options: &BundleOptions,
    stream_config: StreamDecodeConfig,
) -> Result<RunBundle, BundleError> {
    #[cfg(not(target_arch = "wasm32"))]
    let (digest, slice) = if stream_config.storage
        == crate::utrace_streams::StreamStorage::TempFiles
    {
        let digest =
            crate::utrace_digest::digest_with_config(source, &options.digest, stream_config)?;
        if digest.windows.is_empty() {
            return Err(BundleError::NoWindows);
        }
        let slice = crate::utrace_slice::slice_trace_with_config(
            source,
            &SliceOptions {
                windows: digest
                    .windows
                    .iter()
                    .map(|window| SliceWindow {
                        start_cycle: window.start_cycle,
                        end_cycle: window.end_cycle,
                    })
                    .collect(),
                packet_compression: options.packet_compression,
            },
            stream_config,
        )?;
        (digest, slice)
    } else {
        let mut session = crate::utrace_session::DashboardSession::new(DashboardOptions::default())
            .with_stream_config(stream_config);
        for chunk in source.chunks(crate::utrace_session::MAX_PUSH_CHUNK_BYTES) {
            session.push_chunk(chunk).map_err(DigestError::from)?;
        }
        let transport = session.finish_transport().map_err(DigestError::from)?;
        let digest = digest_from_parts(
            &DigestTransport {
                header: &transport.header,
                decoded: &transport.decoded,
                frame_timing: &transport.frame_timing,
                source_identity: transport.source_identity,
            },
            &options.digest,
        )?;
        if digest.windows.is_empty() {
            return Err(BundleError::NoWindows);
        }
        let header_len = usize::try_from(transport.header.packet_stream_offset).unwrap();
        let slice = slice_trace_from_decoded(
            &source[..header_len],
            source.len() as u64,
            &transport.header,
            &transport.decoded,
            &SliceOptions {
                windows: digest
                    .windows
                    .iter()
                    .map(|window| SliceWindow {
                        start_cycle: window.start_cycle,
                        end_cycle: window.end_cycle,
                    })
                    .collect(),
                packet_compression: options.packet_compression,
            },
        )?;
        drop(transport);
        (digest, slice)
    };
    #[cfg(target_arch = "wasm32")]
    let (digest, slice) = {
        let mut session = crate::utrace_session::DashboardSession::new(DashboardOptions::default())
            .with_stream_config(stream_config);
        for chunk in source.chunks(crate::utrace_session::MAX_PUSH_CHUNK_BYTES) {
            session.push_chunk(chunk).map_err(DigestError::from)?;
        }
        let transport = session.finish_transport().map_err(DigestError::from)?;
        let digest = digest_from_parts(
            &DigestTransport {
                header: &transport.header,
                decoded: &transport.decoded,
                frame_timing: &transport.frame_timing,
                source_identity: transport.source_identity,
            },
            &options.digest,
        )?;
        if digest.windows.is_empty() {
            return Err(BundleError::NoWindows);
        }
        let header_len = usize::try_from(transport.header.packet_stream_offset).unwrap();
        let slice = slice_trace_from_decoded(
            &source[..header_len],
            source.len() as u64,
            &transport.header,
            &transport.decoded,
            &SliceOptions {
                windows: digest
                    .windows
                    .iter()
                    .map(|window| SliceWindow {
                        start_cycle: window.start_cycle,
                        end_cycle: window.end_cycle,
                    })
                    .collect(),
                packet_compression: options.packet_compression,
            },
        )?;
        drop(transport);
        (digest, slice)
    };
    let mut digest_json = serde_json::to_vec(&digest)?;
    digest_json.push(b'\n');

    let frequency = digest.capture.cycle_frequency;
    let report = &slice.report;
    let kept_cycles = report
        .windows
        .iter()
        .map(|window| window.end_cycle - window.start_cycle)
        .sum::<u64>();
    let manifest = BundleManifest {
        schema: BUNDLE_SCHEMA,
        schema_version: BUNDLE_SCHEMA_VERSION,
        tool: ToolInfo {
            name: env!("CARGO_PKG_NAME"),
            version: env!("CARGO_PKG_VERSION"),
        },
        source: SourceInfo {
            file_name: source_file_name(&options.source_name),
            bytes: digest.capture.source_bytes,
            fingerprint: digest.capture.source_fingerprint.clone(),
        },
        cycle_frequency: frequency,
        range: digest.range.clone(),
        windows: digest.windows.clone(),
        files: BundleFiles {
            digest: DigestFile {
                path: DIGEST_FILE,
                bytes: digest_json.len() as u64,
                fingerprint: fingerprint(&digest_json),
                schema: DIGEST_SCHEMA,
                schema_version: DIGEST_SCHEMA_VERSION,
            },
            slice: SliceFile {
                path: SLICE_FILE,
                bytes: slice.bytes.len() as u64,
                fingerprint: fingerprint(&slice.bytes),
                packet_compression: report.packet_compression,
            },
            index: None,
        },
        slice: SliceSummary {
            kept_windows: report.windows.clone(),
            kept_ms: crate::utrace_digest::cycles_to_ms(kept_cycles as f64, frequency),
            events_kept: report.events_kept,
            events_dropped: report.events_dropped,
            cpu: report.cpu.clone(),
            transport_events_dropped: report.transport_events_dropped,
            unwrapped_scope_events_kept: report.unwrapped_scope_events_kept,
            gpu_zero_timestamps_dropped: report.gpu_zero_timestamps_dropped,
            fallback_event_types: report.fallback_event_types.clone(),
            not_preserved: report.not_preserved.clone(),
        },
        unterminated_cpu_scopes_dropped: (digest.decode.unterminated_scopes > 0)
            .then_some(digest.decode.unterminated_scopes),
    };
    Ok(RunBundle {
        manifest,
        digest,
        digest_json,
        slice: slice.bytes,
        slice_report: slice.report,
    })
}

/// The last path component, so a manifest never records a local directory.
fn source_file_name(name: &str) -> String {
    name.rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(name)
        .to_owned()
}

/// Paths written by [`write_bundle`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WrittenBundle {
    pub manifest: PathBuf,
    pub digest: PathBuf,
    pub slice: PathBuf,
    pub manifest_bytes: u64,
}

/// Write the bundle into `directory`, creating it if needed. The manifest is
/// written last, so its presence means the other two files are complete.
pub fn write_bundle(directory: &Path, bundle: &RunBundle) -> io::Result<WrittenBundle> {
    std::fs::create_dir_all(directory)?;
    let digest = directory.join(DIGEST_FILE);
    let slice = directory.join(SLICE_FILE);
    let manifest = directory.join(MANIFEST_FILE);
    // A stale manifest must not describe half-written files.
    if let Err(error) = std::fs::remove_file(&manifest)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    std::fs::write(&digest, &bundle.digest_json)?;
    std::fs::write(&slice, &bundle.slice)?;
    let mut manifest_json =
        serde_json::to_vec_pretty(&bundle.manifest).map_err(io::Error::other)?;
    manifest_json.push(b'\n');
    std::fs::write(&manifest, &manifest_json)?;
    Ok(WrittenBundle {
        manifest,
        digest,
        slice,
        manifest_bytes: manifest_json.len() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_name_drops_directories() {
        assert_eq!(source_file_name("a/b/run.utrace"), "run.utrace");
        assert_eq!(source_file_name(r"C:\runs\run.utrace"), "run.utrace");
        assert_eq!(source_file_name("run.utrace"), "run.utrace");
        assert_eq!(source_file_name("-"), "-");
    }

    #[test]
    fn fingerprint_matches_the_source_identity_format() {
        // FNV-1a 64 of the empty input is the offset basis.
        assert_eq!(fingerprint(b""), "fnv1a64:cbf29ce484222325");
        assert_eq!(fingerprint(b"a"), "fnv1a64:af63dc4c8601ec8c");
    }
}
