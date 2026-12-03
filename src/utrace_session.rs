//! Incremental UTrace packet transport and dashboard session lifecycle.
//!
//! Provider/event projection still occurs at `finish`; packet framing and LZ4
//! decoding are incremental and never retain the complete capture byte stream.

use rustc_hash::FxHashMap;
use std::collections::{BTreeMap, VecDeque};

use crate::Reader;
use crate::utrace::{
    BookmarkSpec, CpuTimelineMemoryIndex, DashboardOptions, DecodedStreams, EventTypeInfo,
    FrameMarkerKind, GpuTimelineMemoryIndex, InventoryObservations, InventorySample, PacketSummary,
    ProgressiveCpuTimelineDecoder, SourceFingerprint, ThreadPacketSummary, TimelineIndexBuild,
    TimelineIndexRequest, TraceDashboard, TraceError, TraceErrorKind, TraceHeader, TraceInventory,
    TracePrologue, TraceThreadInfo, dashboard_from_decoded,
    dashboard_from_decoded_with_memory_timeline_index, dashboard_from_decoded_with_timeline_index,
    decode_bookmark_spec, decode_frame_marker, decode_new_event, decode_new_trace,
    decode_thread_info, inventory_from_observations, read_aux_bytes, read_pointer_field,
    read_u64_field,
};
use crate::utrace_dispatch::SerialDispatchPreparation;
use crate::utrace_framing::{
    NormalEventLayout, decode_known_scope_cycle, parse_protocol5_normal_event,
};
use crate::utrace_monotonic_timeline::CpuTimelineBuild;
use crate::utrace_progress::{
    DashboardBootstrap, DashboardPatch, DecodePhase, DecodeProgress, FrameTimingDashboard,
    ProgressiveFrameTiming,
};
use crate::utrace_streams::{StreamBuffer, StreamDecodeConfig, StreamMap};

mod live_event;
use live_event::{LiveEvent, LiveEventKind};

pub(crate) const MAX_PUSH_CHUNK_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_INPUT_BYTES: usize = 1024 * 1024 * 1024;
const MAX_BOOTSTRAP_THREADS: usize = 4096;
const MAX_LIVE_BOOKMARKS: usize = 65_536;
const MAX_PROGRESSIVE_GPU_QUEUES: usize = 64;
const MAX_PROGRESSIVE_OPEN_GPU_WORK_PER_QUEUE: usize = 256;
const MAX_PENDING_PROGRESSIVE_GPU_WORK: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProgressiveFinishPhase {
    TransportFinalize,
    Inventory,
    EventRegistry,
    ImportantEvents,
    ProviderImportantEvents,
    NormalEventDispatch,
    CpuAggregation,
    ProviderFinalize,
    CpuTimelineFinalize,
    GpuTimelineFinalize,
}

#[derive(Clone, Copy, Debug)]
struct ProgressiveGpuOpenWork {
    gpu_timestamp_top: u64,
    cpu_timestamp: u64,
}

#[derive(Clone, Copy, Debug)]
struct ProgressiveGpuCompletedWork {
    cpu_timestamp: u64,
    duration_cycles: u64,
}

#[derive(Clone, Copy, Debug)]
enum ProgressiveScopeAction {
    Push(u64),
    Pop,
}

#[derive(Clone, Debug)]
struct ProgressiveInventorySample {
    thread_id: u16,
    stream_offset: usize,
    data: Vec<u8>,
}

#[derive(Clone, Debug)]
struct ProgressiveFrameSlot {
    begin_cycle: u64,
    end_cycle: Option<u64>,
    /// Index into `progressive_frames` once this slot has been ended at least once.
    published_index: Option<usize>,
}

/// Decoded transport handed to callers that own their provider passes.
pub(crate) struct SessionTransport {
    pub(crate) header: TraceHeader,
    pub(crate) decoded: DecodedStreams,
    pub(crate) frame_timing: FrameTimingDashboard,
    pub(crate) source_identity: crate::utrace_timeline::SourceIdentity,
}

enum CpuTimelineDecode {
    Disabled,
    Eager(Box<ProgressiveCpuTimelineDecoder>),
    #[cfg(feature = "utrace-parallel")]
    Parallel(Vec<(u64, u64)>),
}

/// Result of a bookmarks-only streaming decode that retains no normal thread streams.
pub(crate) struct BookmarksOnlySessionResult {
    pub(crate) cycle_frequency: Option<u64>,
    pub(crate) thread_info: Vec<TraceThreadInfo>,
    pub(crate) frame_timing: FrameTimingDashboard,
    pub(crate) inventory: TraceInventory,
    pub(crate) annotations: crate::utrace_digest::TimestampedAnnotations,
    pub(crate) source_identity: crate::utrace_timeline::SourceIdentity,
}

struct LiveBookmarkRecord {
    cycle: u64,
    point: u64,
    format_args: Option<Vec<u8>>,
}

pub struct ProgressiveDashboardSession {
    options: DashboardOptions,
    stream_config: StreamDecodeConfig,
    bookmarks_only: bool,
    header: Option<TraceHeader>,
    pending: Vec<u8>,
    pending_offset: u64,
    summary: PacketSummary,
    threads: BTreeMap<u16, ThreadPacketSummary>,
    streams: BTreeMap<u16, StreamBuffer>,
    lz4_scratch: Vec<u8>,
    decoded_stream_bytes: u64,
    finished: bool,
    important_cursors: BTreeMap<u16, usize>,
    normal_cursors: BTreeMap<u16, usize>,
    bootstrap_registry: BTreeMap<u16, EventTypeInfo>,
    normal_layouts: Vec<Option<NormalEventLayout>>,
    live_event_kinds: Vec<Option<LiveEventKind>>,
    bootstrap_prologue: Option<TracePrologue>,
    bootstrap_threads: Vec<TraceThreadInfo>,
    bootstrap_threads_truncated: bool,
    live_bookmark_specs: FxHashMap<u64, BookmarkSpec>,
    live_bookmarks: Vec<LiveBookmarkRecord>,
    live_bookmarks_dropped: u64,
    inventory_observed: FxHashMap<u16, u64>,
    inventory_known_observed: FxHashMap<u16, u64>,
    inventory_samples: FxHashMap<u16, ProgressiveInventorySample>,
    /// Insights `FFrameProvider` parity: each `BeginFrame` pushes a slot; each
    /// `EndFrame` updates the latest slot for that `FrameType` (and may extend an
    /// already-closed frame). See TraceServices `Frames.cpp`.
    frames_by_type: BTreeMap<u8, Vec<ProgressiveFrameSlot>>,
    progressive_frames: Vec<ProgressiveFrameTiming>,
    // Conservative bounds also cover frames whose repeated EndFrame moved back.
    // Work outside this range cannot match any published frame.
    progressive_frame_bounds: Option<(u64, u64)>,
    progressive_frame_count: u64,
    progressive_frame_revision: u64,
    progressive_gpu_open_work: BTreeMap<u32, VecDeque<ProgressiveGpuOpenWork>>,
    pending_progressive_gpu_work: VecDeque<ProgressiveGpuCompletedWork>,
    source_fingerprint: SourceFingerprint,
    serial_dispatch_preparation: SerialDispatchPreparation,
    progressive_cpu_timeline: CpuTimelineDecode,
    normal_scope_cycles: BTreeMap<u16, Vec<u64>>,
}

impl ProgressiveDashboardSession {
    #[must_use]
    pub fn new(options: DashboardOptions) -> Self {
        Self::with_cpu_timeline(options, CpuTimelineDecode::Disabled)
    }

    #[must_use]
    pub fn new_with_eager_cpu_timeline(options: DashboardOptions) -> Self {
        Self::with_cpu_timeline(
            options,
            CpuTimelineDecode::Eager(Box::new(ProgressiveCpuTimelineDecoder::new())),
        )
    }

    #[cfg(not(feature = "utrace-parallel"))]
    #[must_use]
    pub(crate) fn new_with_eager_cpu_timeline_windows(
        options: DashboardOptions,
        kept_windows: Vec<(u64, u64)>,
    ) -> Self {
        Self::with_cpu_timeline(
            options,
            CpuTimelineDecode::Eager(Box::new(ProgressiveCpuTimelineDecoder::with_kept_windows(
                kept_windows,
            ))),
        )
    }

    /// Keep live frame markers incremental, then build exact CPU pages on
    /// independent physical threads alongside provider analysis at finish.
    /// Timeline columns and the metadata catalog are joined before returning.
    #[cfg(feature = "utrace-parallel")]
    #[must_use]
    pub fn new_with_parallel_cpu_timeline(options: DashboardOptions) -> Self {
        Self::with_cpu_timeline(options, CpuTimelineDecode::Parallel(Vec::new()))
    }

    #[cfg(feature = "utrace-parallel")]
    #[must_use]
    pub(crate) fn new_with_parallel_cpu_timeline_windows(
        options: DashboardOptions,
        kept_windows: Vec<(u64, u64)>,
    ) -> Self {
        Self::with_cpu_timeline(options, CpuTimelineDecode::Parallel(kept_windows))
    }

    #[must_use]
    pub fn with_stream_config(mut self, stream_config: StreamDecodeConfig) -> Self {
        self.stream_config = stream_config;
        self
    }

    #[must_use]
    pub(crate) fn new_bookmarks_only(stream_config: StreamDecodeConfig) -> Self {
        let mut session =
            Self::with_cpu_timeline(DashboardOptions::default(), CpuTimelineDecode::Disabled);
        session.stream_config = stream_config;
        session.bookmarks_only = true;
        session
    }

    fn with_cpu_timeline(options: DashboardOptions, cpu_timeline: CpuTimelineDecode) -> Self {
        Self {
            options,
            stream_config: StreamDecodeConfig::memory(),
            bookmarks_only: false,
            header: None,
            pending: Vec::new(),
            pending_offset: 0,
            summary: PacketSummary::default(),
            threads: BTreeMap::new(),
            streams: BTreeMap::new(),
            lz4_scratch: Vec::new(),
            decoded_stream_bytes: 0,
            finished: false,
            important_cursors: BTreeMap::new(),
            normal_cursors: BTreeMap::new(),
            bootstrap_registry: BTreeMap::new(),
            normal_layouts: Vec::new(),
            live_event_kinds: Vec::new(),
            bootstrap_prologue: None,
            bootstrap_threads: Vec::new(),
            bootstrap_threads_truncated: false,
            live_bookmark_specs: FxHashMap::default(),
            live_bookmarks: Vec::new(),
            live_bookmarks_dropped: 0,
            inventory_observed: FxHashMap::default(),
            inventory_known_observed: FxHashMap::default(),
            inventory_samples: FxHashMap::default(),
            frames_by_type: BTreeMap::new(),
            progressive_frames: Vec::new(),
            progressive_frame_bounds: None,
            progressive_frame_count: 0,
            progressive_frame_revision: 0,
            progressive_gpu_open_work: BTreeMap::new(),
            pending_progressive_gpu_work: VecDeque::new(),
            source_fingerprint: SourceFingerprint::new(),
            serial_dispatch_preparation: SerialDispatchPreparation::new(),
            progressive_cpu_timeline: cpu_timeline,
            normal_scope_cycles: BTreeMap::new(),
        }
    }

    pub fn push_chunk(&mut self, chunk: &[u8]) -> Result<(), TraceError> {
        if self.finished {
            return Err(TraceError::new(
                TraceErrorKind::MalformedData,
                self.pending_offset,
                "Session",
                "cannot push input after finish",
            ));
        }
        if chunk.len() > MAX_PUSH_CHUNK_BYTES {
            return Err(TraceError::new(
                TraceErrorKind::ResourceLimit,
                self.pending_offset,
                "Session.Chunk",
                format!(
                    "chunk is {} bytes; maximum is {MAX_PUSH_CHUNK_BYTES}",
                    chunk.len()
                ),
            ));
        }
        self.source_fingerprint.update(chunk);
        self.pending.extend_from_slice(chunk);
        self.decode_available()
    }

    pub fn finish(self) -> Result<TraceDashboard, TraceError> {
        let options = self.options;
        let frame_timing = self.frame_timing_dashboard();
        let (header, decoded, _, _) = self.finish_decoding()?;
        let mut dashboard = dashboard_from_decoded(header, decoded, options)?;
        dashboard.frame_timing = Some(frame_timing);
        Ok(dashboard)
    }

    pub fn finish_with_inventory(self) -> Result<(TraceDashboard, TraceInventory), TraceError> {
        let options = self.options;
        let frame_timing = self.frame_timing_dashboard();
        let (header, decoded, inventory_observations, _) = self.finish_decoding()?;
        let inventory = inventory_from_observations(header.clone(), inventory_observations)?;
        let mut dashboard = dashboard_from_decoded(header, decoded, options)?;
        dashboard.frame_timing = Some(frame_timing);
        Ok((dashboard, inventory))
    }

    pub fn finish_with_inventory_and_timeline_index(
        self,
        request: Option<TimelineIndexRequest>,
    ) -> Result<(TraceDashboard, TraceInventory, Option<TimelineIndexBuild>), TraceError> {
        let options = self.options;
        let source_identity = self.source_fingerprint.finish();
        let frame_timing = self.frame_timing_dashboard();
        let (header, decoded, inventory_observations, _) = self.finish_decoding()?;
        let inventory = inventory_from_observations(header.clone(), inventory_observations)?;
        let (mut dashboard, timeline_index) = dashboard_from_decoded_with_timeline_index(
            header,
            decoded,
            options,
            request.map(|request| (request, source_identity)),
        )?;
        dashboard.frame_timing = Some(frame_timing);
        Ok((dashboard, inventory, timeline_index))
    }

    pub fn finish_with_inventory_and_memory_timeline_index(
        self,
    ) -> Result<
        (
            TraceDashboard,
            TraceInventory,
            CpuTimelineMemoryIndex,
            GpuTimelineMemoryIndex,
        ),
        TraceError,
    > {
        let options = self.options;
        let source_identity = self.source_fingerprint.finish();
        let frame_timing = self.frame_timing_dashboard();
        let (header, decoded, inventory_observations, _) = self.finish_decoding()?;
        let inventory = inventory_from_observations(header.clone(), inventory_observations)?;
        let (mut dashboard, timeline_index, gpu_timeline_index) =
            dashboard_from_decoded_with_memory_timeline_index(
                header,
                decoded,
                options,
                source_identity,
            )?;
        dashboard.frame_timing = Some(frame_timing);
        Ok((dashboard, inventory, timeline_index, gpu_timeline_index))
    }

    pub fn finish_with_inventory_and_monotonic_timeline_index(
        self,
    ) -> Result<
        (
            TraceDashboard,
            TraceInventory,
            crate::utrace::CpuMonotonicTimelineIndex,
            GpuTimelineMemoryIndex,
        ),
        TraceError,
    > {
        self.finish_with_inventory_and_monotonic_timeline_index_profiled(&mut |_| {})
    }

    pub(crate) fn finish_with_inventory_and_monotonic_timeline_index_profiled(
        self,
        phase_complete: &mut dyn FnMut(ProgressiveFinishPhase),
    ) -> Result<
        (
            TraceDashboard,
            TraceInventory,
            crate::utrace::CpuMonotonicTimelineIndex,
            GpuTimelineMemoryIndex,
        ),
        TraceError,
    > {
        let finished = self.finish_monotonic(
            phase_complete,
            false,
            None::<
                fn(
                    &TraceHeader,
                    &DecodedStreams,
                    &FrameTimingDashboard,
                    crate::utrace_timeline::SourceIdentity,
                ),
            >,
        )?;
        Ok((finished.0, finished.1, finished.2, finished.3))
    }

    /// Finish for the trace index: every GPU interval is kept, and `observe`
    /// reads the decoded streams, frame timings and source identity on a
    /// second thread while
    /// the dashboard pass runs (bookmarks, logs and the digest).
    pub(crate) fn finish_for_trace_index<R: Send>(
        self,
        observe: impl FnOnce(
            &TraceHeader,
            &DecodedStreams,
            &FrameTimingDashboard,
            crate::utrace_timeline::SourceIdentity,
        ) -> R
        + Send,
    ) -> Result<
        (
            TraceDashboard,
            TraceInventory,
            crate::utrace::CpuMonotonicTimelineIndex,
            GpuTimelineMemoryIndex,
            R,
        ),
        TraceError,
    > {
        let (dashboard, inventory, timeline, gpu, observed) =
            self.finish_monotonic(&mut |_| {}, true, Some(observe))?;
        Ok((
            dashboard,
            inventory,
            timeline,
            gpu,
            observed.expect("observer was supplied"),
        ))
    }

    #[allow(clippy::type_complexity)]
    fn finish_monotonic<R: Send>(
        self,
        phase_complete: &mut dyn FnMut(ProgressiveFinishPhase),
        gpu_capture_all: bool,
        observe: Option<
            impl FnOnce(
                &TraceHeader,
                &DecodedStreams,
                &FrameTimingDashboard,
                crate::utrace_timeline::SourceIdentity,
            ) -> R
            + Send,
        >,
    ) -> Result<
        (
            TraceDashboard,
            TraceInventory,
            crate::utrace::CpuMonotonicTimelineIndex,
            GpuTimelineMemoryIndex,
            Option<R>,
        ),
        TraceError,
    > {
        let options = self.options;
        let source_identity = self.source_fingerprint.finish();
        let frame_timing = self.frame_timing_dashboard();
        let (header, decoded, inventory_observations, progressive_cpu_timeline) =
            self.finish_decoding()?;
        phase_complete(ProgressiveFinishPhase::TransportFinalize);
        let inventory = inventory_from_observations(header.clone(), inventory_observations)?;
        phase_complete(ProgressiveFinishPhase::Inventory);
        let timeline_build = progressive_cpu_timeline.ok_or_else(|| {
            TraceError::new(
                TraceErrorKind::MalformedData,
                0,
                "TimelineIndex",
                "CPU timeline was not enabled for this session",
            )
        })?;
        let dashboard_pass = |header: TraceHeader| {
            crate::utrace::dashboard_from_decoded_with_monotonic_timeline_index_profiled(
                header,
                &decoded,
                options,
                source_identity,
                timeline_build,
                gpu_capture_all,
                phase_complete,
            )
        };
        let (dashboard, observed) = match observe {
            None => (dashboard_pass(header)?, None),
            Some(observe) => std::thread::scope(|scope| {
                let observer =
                    scope.spawn(|| observe(&header, &decoded, &frame_timing, source_identity));
                let dashboard = dashboard_pass(header.clone());
                let observed = observer
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                dashboard.map(|dashboard| (dashboard, Some(observed)))
            })?,
        };
        let (mut dashboard, timeline_index, gpu_timeline_index) = dashboard;
        dashboard.frame_timing = Some(frame_timing);
        Ok((
            dashboard,
            inventory,
            timeline_index,
            gpu_timeline_index,
            observed,
        ))
    }

    #[must_use]
    pub fn bootstrap(
        &self,
        total_bytes: Option<u64>,
    ) -> Option<(DecodeProgress, DashboardBootstrap)> {
        let header = self.header.clone()?;
        Some((
            self.progress(total_bytes, DecodePhase::Reading),
            DashboardBootstrap {
                header,
                prologue: self.bootstrap_prologue.clone(),
                thread_info: self.bootstrap_threads.clone(),
                declared_event_types: u64::try_from(self.bootstrap_registry.len()).unwrap(),
                packets: self.packet_snapshot(),
                thread_info_truncated: self.bootstrap_threads_truncated,
            },
        ))
    }

    #[must_use]
    pub fn transport_patch(&self, total_bytes: Option<u64>) -> (DecodeProgress, DashboardPatch) {
        self.transport_patch_for_phase(total_bytes, DecodePhase::Reading)
    }

    #[must_use]
    pub fn analyzing_patch(&self, total_bytes: Option<u64>) -> (DecodeProgress, DashboardPatch) {
        self.transport_patch_for_phase(total_bytes, DecodePhase::Analyzing)
    }

    fn transport_patch_for_phase(
        &self,
        total_bytes: Option<u64>,
        phase: DecodePhase,
    ) -> (DecodeProgress, DashboardPatch) {
        (
            self.progress(total_bytes, phase),
            DashboardPatch::Transport {
                packets: self.packet_snapshot(),
            },
        )
    }

    #[must_use]
    pub fn complete_progress(&self, total_bytes: Option<u64>) -> DecodeProgress {
        self.progress(total_bytes, DecodePhase::Complete)
    }

    #[must_use]
    pub fn frame_patch(&self, total_bytes: Option<u64>) -> (DecodeProgress, DashboardPatch) {
        let total_frame_count = self.progressive_frame_count;
        let truncated = total_frame_count > u64::try_from(self.progressive_frames.len()).unwrap();
        let frames = self.progressive_frames.clone();
        (
            self.progress(total_bytes, DecodePhase::Reading),
            DashboardPatch::Frames {
                total_frame_count,
                truncated,
                frames,
            },
        )
    }

    #[must_use]
    pub fn frame_revision(&self) -> u64 {
        self.progressive_frame_revision
    }

    pub fn query_live_timeline(
        &self,
        query: &crate::utrace::CpuTimelineQuery,
    ) -> Result<crate::utrace::CpuTimelineQueryResult, crate::utrace::TimelineIndexError> {
        match &self.progressive_cpu_timeline {
            CpuTimelineDecode::Eager(decoder) => decoder.query(
                query,
                self.bootstrap_prologue
                    .as_ref()
                    .map(|p| p.cycle_frequency)
                    .filter(|f| *f > 0),
            ),
            _ => Err(crate::utrace::TimelineIndexError::InvalidQuery(
                "live timeline is not enabled".into(),
            )),
        }
    }
    pub fn query_live_timers(
        &self,
        query: &crate::utrace_timer_stats::CpuTimerStatsQuery,
    ) -> Result<crate::utrace_timer_stats::CpuTimerStatsResult, crate::utrace::TimelineIndexError>
    {
        match &self.progressive_cpu_timeline {
            CpuTimelineDecode::Eager(decoder) => decoder.aggregate_timers(
                query,
                self.bootstrap_prologue
                    .as_ref()
                    .map(|p| p.cycle_frequency)
                    .filter(|f| *f > 0),
            ),
            _ => Err(crate::utrace::TimelineIndexError::InvalidQuery(
                "live timeline is not enabled".into(),
            )),
        }
    }

    /// Transport-only finish for callers that run their own provider passes
    /// over the decoded streams (the digest). Frame timing is the same
    /// exhaustive progressive list that `finish` attaches to the dashboard.
    pub(crate) fn finish_transport(self) -> Result<SessionTransport, TraceError> {
        let source_identity = self.source_fingerprint.finish();
        let frame_timing = self.frame_timing_dashboard();
        let (header, decoded, _, _) = self.finish_decoding()?;
        Ok(SessionTransport {
            header,
            decoded,
            frame_timing,
            source_identity,
        })
    }

    pub(crate) fn finish_bookmarks_only(self) -> Result<BookmarksOnlySessionResult, TraceError> {
        let source_identity = self.source_fingerprint.finish();
        let frame_timing = self.frame_timing_dashboard();
        let bookmark_specs = self.live_bookmark_specs;
        let raw_bookmarks = self.live_bookmarks;
        let bookmarks_dropped = self.live_bookmarks_dropped;
        let session = Self {
            live_bookmark_specs: FxHashMap::default(),
            live_bookmarks: Vec::new(),
            live_bookmarks_dropped: 0,
            ..self
        };
        let (header, decoded, inventory_observations, _) = session.finish_decoding()?;
        let inventory = inventory_from_observations(header, inventory_observations)?;
        let (cycle_frequency, thread_info) = match decoded.session_metadata {
            Some(meta) => (
                meta.prologue
                    .map(|p| p.cycle_frequency)
                    .filter(|&freq| freq > 0),
                meta.threads,
            ),
            None => (None, Vec::new()),
        };
        let mut bookmarks = raw_bookmarks
            .into_iter()
            .map(|record| {
                let format = bookmark_specs
                    .get(&record.point)
                    .map_or("", |spec| spec.format_string.as_str());
                let message = record
                    .format_args
                    .and_then(|args| {
                        crate::utrace_format_args::render_format_message(format, &args)
                    })
                    .unwrap_or_else(|| format.to_owned());
                (record.cycle, message)
            })
            .collect::<Vec<_>>();
        bookmarks.sort_by_key(|(cycle, _)| *cycle);
        Ok(BookmarksOnlySessionResult {
            cycle_frequency,
            thread_info,
            frame_timing,
            inventory,
            annotations: crate::utrace_digest::TimestampedAnnotations {
                bookmarks,
                bookmarks_dropped,
                log_messages: Vec::new(),
                log_messages_dropped: 0,
                log_points: Vec::new(),
            },
            source_identity,
        })
    }

    fn frame_timing_dashboard(&self) -> FrameTimingDashboard {
        FrameTimingDashboard {
            total_frame_count: self.progressive_frame_count,
            frames: self.progressive_frames.clone(),
        }
    }

    fn finish_decoding(
        mut self,
    ) -> Result<
        (
            TraceHeader,
            DecodedStreams,
            InventoryObservations,
            Option<CpuTimelineBuild>,
        ),
        TraceError,
    > {
        self.finished = true;
        self.decode_available()?;
        let header = self.header.ok_or_else(|| {
            TraceError::new(
                TraceErrorKind::MalformedData,
                self.pending_offset,
                "Header.Magic",
                "input ended before the trace header was complete",
            )
        })?;
        if !self.pending.is_empty() {
            return Err(TraceError::new(
                TraceErrorKind::MalformedData,
                self.pending_offset,
                if self.pending.len() < 2 {
                    "Packet.PacketSize"
                } else if self.pending.len() < 4 {
                    "Packet.ThreadId"
                } else {
                    "Packet.Data"
                },
                "input ended in a partial packet",
            ));
        }
        self.summary.threads = self.threads.into_values().collect();
        self.summary.thread_count = self.summary.threads.len();
        let progressive_cpu_timeline = match self.progressive_cpu_timeline {
            CpuTimelineDecode::Disabled => None,
            CpuTimelineDecode::Eager(decoder) => {
                Some(CpuTimelineBuild::Ready(Box::new(decoder.finish())))
            }
            #[cfg(feature = "utrace-parallel")]
            CpuTimelineDecode::Parallel(windows) => Some(CpuTimelineBuild::Parallel(windows)),
        };
        let inventory_observations = InventoryObservations {
            events: self.bootstrap_registry.into_values().collect(),
            observed: self.inventory_observed.into_iter().collect(),
            known_observed: self.inventory_known_observed.into_iter().collect(),
            samples_by_uid: self
                .inventory_samples
                .into_iter()
                .map(|(uid, sample)| {
                    (
                        uid,
                        InventorySample {
                            thread_id: sample.thread_id,
                            data: sample.data,
                        },
                    )
                })
                .collect(),
        };
        let serial_dispatch_hint = Some(self.serial_dispatch_preparation.finish()?);
        let mut streams = StreamMap::new();
        for (thread_id, buffer) in self.streams {
            streams.insert(thread_id, buffer.finish()?);
        }
        Ok((
            header,
            DecodedStreams {
                // A bounded live bootstrap must never replace the full final catalog.
                session_metadata: (!self.bootstrap_threads_truncated).then_some(
                    crate::utrace::SessionMetadata {
                        prologue: self.bootstrap_prologue,
                        threads: self.bootstrap_threads,
                    },
                ),
                summary: self.summary,
                streams,
                serial_dispatch_hint,
            },
            inventory_observations,
            progressive_cpu_timeline,
        ))
    }

    fn decode_available(&mut self) -> Result<(), TraceError> {
        if self.header.is_none() {
            let Some(header_len) = complete_header_len(&self.pending)? else {
                return Ok(());
            };
            let mut reader = Reader::new(&self.pending[..header_len]);
            let header = super::utrace::read_header(&mut reader)?;
            self.header = Some(header);
            self.consume(header_len)?;
        }

        let mut consumed = 0_usize;
        loop {
            let remaining = &self.pending[consumed..];
            if remaining.len() < 4 {
                break;
            }
            let packet_size = usize::from(u16::from_le_bytes([remaining[0], remaining[1]]));
            if packet_size < 4 {
                return Err(TraceError::new(
                    TraceErrorKind::MalformedData,
                    self.pending_offset + u64::try_from(consumed).unwrap(),
                    "Packet.PacketSize",
                    format!("packet size {packet_size} is smaller than FTidPacketBase"),
                ));
            }
            if remaining.len() < packet_size {
                break;
            }
            self.decode_packet(consumed, packet_size)?;
            consumed += packet_size;
        }
        self.consume(consumed)
    }

    fn decode_packet(&mut self, packet_start: usize, packet_size: usize) -> Result<(), TraceError> {
        let packet_end = packet_start
            .checked_add(packet_size)
            .expect("packet end fits because the pending slice contains it");
        let packet = &self.pending[packet_start..packet_end];
        let packet_offset = self.pending_offset + u64::try_from(packet_start).unwrap();
        let thread_word = u16::from_le_bytes([packet[2], packet[3]]);
        let thread_id = thread_word & 0x3fff;
        let encoded = (thread_word & 0x8000) != 0;
        self.summary.count += 1;
        self.summary.raw_bytes += u64::try_from(packet_size).expect("u16 packet size fits u64");

        if thread_id == 0x3fff {
            if packet_size != 4 {
                return Err(TraceError::new(
                    TraceErrorKind::MalformedData,
                    packet_offset,
                    "Packet.Sync",
                    format!("sync packet size must be 4, got {packet_size}"),
                ));
            }
            self.summary.sync_count += 1;
            return Ok(());
        }

        let decoded_len = if encoded {
            if packet_size < 6 {
                return Err(TraceError::new(
                    TraceErrorKind::MalformedData,
                    packet_offset,
                    "Packet.DecodedSize",
                    format!("encoded packet size {packet_size} is smaller than FTidPacketEncoded"),
                ));
            }
            let decoded_size = usize::from(u16::from_le_bytes([packet[4], packet[5]]));
            let compressed_size = packet_size - 6;
            self.summary.compressed_payload_bytes += u64::try_from(compressed_size).unwrap();
            self.summary.compressed_decoded_bytes += u64::try_from(decoded_size).unwrap();
            let thread = self
                .threads
                .entry(thread_id)
                .or_insert_with(|| ThreadPacketSummary {
                    thread_id,
                    ..Default::default()
                });
            thread.compressed_payload_bytes += u64::try_from(compressed_size).unwrap();
            thread.compressed_decoded_bytes += u64::try_from(decoded_size).unwrap();
            decoded_size
        } else {
            packet_size - 4
        };

        let next_total = self
            .decoded_stream_bytes
            .checked_add(u64::try_from(decoded_len).unwrap())
            .ok_or_else(|| {
                TraceError::new(
                    TraceErrorKind::ResourceLimit,
                    packet_offset,
                    "Packet.Data",
                    "decoded stream byte count overflow",
                )
            })?;
        if let Some(limit) = self.stream_config.max_decoded_bytes
            && next_total > limit
        {
            return Err(TraceError::new(
                TraceErrorKind::ResourceLimit,
                packet_offset,
                "Packet.Data",
                format!("decoded streams exceed {limit} bytes"),
            ));
        }
        self.decoded_stream_bytes = next_total;
        self.summary.decoded_bytes += u64::try_from(decoded_len).unwrap();
        let thread = self
            .threads
            .entry(thread_id)
            .or_insert_with(|| ThreadPacketSummary {
                thread_id,
                ..Default::default()
            });
        thread.packet_count += 1;
        thread.raw_bytes += u64::try_from(packet_size).unwrap();
        thread.decoded_bytes += u64::try_from(decoded_len).unwrap();
        let storage = self.stream_config.storage;
        let discard_normal = self.bookmarks_only && thread_id > 1;
        let stream = self.streams.entry(thread_id).or_insert_with(|| {
            if discard_normal {
                StreamBuffer::new_discard_tail()
            } else {
                StreamBuffer::new(storage, true)
            }
        });
        if encoded {
            stream.append_lz4(
                &packet[6..],
                decoded_len,
                packet_offset,
                &mut self.lz4_scratch,
            )?;
        } else {
            stream.append_slice(&packet[4..], packet_offset)?;
        }
        if thread_id <= 1 {
            let registry_len = self.bootstrap_registry.len();
            self.decode_bootstrap_events(thread_id)?;
            if self.bootstrap_registry.len() > registry_len {
                let normal_threads = self
                    .streams
                    .keys()
                    .copied()
                    .filter(|candidate| *candidate > 1)
                    .collect::<Vec<_>>();
                for normal_thread in normal_threads {
                    self.decode_normal_frame_events(normal_thread)?;
                }
            }
        } else {
            self.decode_normal_frame_events(thread_id)?;
        }
        Ok(())
    }

    fn consume(&mut self, count: usize) -> Result<(), TraceError> {
        self.pending.drain(..count);
        self.pending_offset = self
            .pending_offset
            .checked_add(u64::try_from(count).unwrap())
            .ok_or_else(|| {
                TraceError::new(
                    TraceErrorKind::ResourceLimit,
                    self.pending_offset,
                    "Session.Offset",
                    "input offset overflow",
                )
            })?;
        Ok(())
    }

    fn decode_bootstrap_events(&mut self, thread_id: u16) -> Result<(), TraceError> {
        let stream = self.streams.get(&thread_id).expect("stream was inserted");
        let start_cursor = *self.important_cursors.get(&thread_id).unwrap_or(&0);
        let mut cursor = start_cursor;
        let unread = stream.unconsumed(start_cursor);
        let mut frame_markers = Vec::new();
        let mut cpu_specs = Vec::new();
        while unread.len().saturating_sub(cursor - start_cursor) >= 4 {
            let rel = cursor - start_cursor;
            let event_offset = cursor;
            let uid = u16::from_le_bytes([unread[rel], unread[rel + 1]]);
            let size = usize::from(u16::from_le_bytes([unread[rel + 2], unread[rel + 3]]));
            let Some(event_end) = event_offset
                .checked_add(4)
                .and_then(|start| start.checked_add(size))
            else {
                return Err(TraceError::new(
                    TraceErrorKind::ResourceLimit,
                    u64::try_from(event_offset).unwrap(),
                    "Events.Size",
                    "important event end overflow",
                ));
            };
            let rel_end = rel + 4 + size;
            if rel_end > unread.len() {
                break;
            }
            let data = &unread[rel + 4..rel_end];
            if uid == 0 {
                let protocol = self
                    .header
                    .as_ref()
                    .expect("header decoded before packets")
                    .protocol;
                let declaration =
                    decode_new_event(data, protocol, u64::try_from(event_offset + 4).unwrap())?;
                // UID is a u16, so this table cannot exceed 65,536 entries.
                let uid = usize::from(declaration.uid);
                if self.normal_layouts.len() <= uid {
                    self.normal_layouts.resize(uid + 1, None);
                    self.live_event_kinds.resize(uid + 1, None);
                }
                self.normal_layouts[uid] = Some(NormalEventLayout::from(&declaration));
                self.live_event_kinds[uid] = Some(LiveEventKind::from(&declaration));
                self.bootstrap_registry.insert(declaration.uid, declaration);
            } else if let Some(event) = self.bootstrap_registry.get(&uid) {
                match (event.logger.as_str(), event.event.as_str()) {
                    ("CpuProfiler", "EventSpec") => {
                        cpu_specs.push(crate::utrace::decode_cpu_event_spec(
                            event,
                            data,
                            u64::try_from(event_offset + 4).unwrap(),
                        )?);
                    }
                    ("$Trace", "NewTrace") => {
                        self.bootstrap_prologue = Some(decode_new_trace(
                            event,
                            data,
                            u64::try_from(event_offset + 4).unwrap(),
                        )?);
                    }
                    ("$Trace", "ThreadInfo") => {
                        let info = decode_thread_info(
                            event,
                            data,
                            u64::try_from(event_offset + 4).unwrap(),
                        )?;
                        if self.bootstrap_threads.len() < MAX_BOOTSTRAP_THREADS {
                            self.bootstrap_threads.push(info);
                        } else {
                            self.bootstrap_threads_truncated = true;
                        }
                    }
                    ("Misc", "BeginFrame" | "EndFrame") => {
                        let kind = if event.event == "BeginFrame" {
                            FrameMarkerKind::Begin
                        } else {
                            FrameMarkerKind::End
                        };
                        let marker = decode_frame_marker(
                            event,
                            data,
                            u64::try_from(event_offset + 4).unwrap(),
                            thread_id,
                            kind,
                        )?;
                        frame_markers.push(marker);
                    }
                    ("Misc", "BookmarkSpec") if self.bookmarks_only => {
                        let spec = decode_bookmark_spec(
                            event,
                            data,
                            u64::try_from(event_offset + 4).unwrap(),
                        )?;
                        self.live_bookmark_specs.insert(spec.bookmark_point, spec);
                    }
                    ("Misc", "Bookmark") if self.bookmarks_only => {
                        if self.live_bookmarks.len() >= MAX_LIVE_BOOKMARKS {
                            self.live_bookmarks_dropped += 1;
                        } else {
                            let base = u64::try_from(event_offset + 4).unwrap();
                            let point = read_pointer_field(event, data, "BookmarkPoint", base)?;
                            let cycle = read_u64_field(event, data, "Cycle", base)?;
                            let format_args = read_aux_bytes(event, data, "FormatArgs", base)?
                                .map(|args| args.into_owned());
                            self.live_bookmarks.push(LiveBookmarkRecord {
                                cycle,
                                point,
                                format_args,
                            });
                        }
                    }
                    _ => {}
                }
            }
            if self.bootstrap_registry.contains_key(&uid) {
                *self.inventory_observed.entry(uid).or_default() += 1;
                let should_replace = self.inventory_samples.get(&uid).is_none_or(|sample| {
                    (thread_id, event_offset) < (sample.thread_id, sample.stream_offset)
                });
                if should_replace {
                    self.inventory_samples.insert(
                        uid,
                        ProgressiveInventorySample {
                            thread_id,
                            stream_offset: event_offset,
                            data: data.to_vec(),
                        },
                    );
                }
            } else {
                *self.inventory_known_observed.entry(uid).or_default() += 1;
            }
            cursor = event_end;
        }
        self.important_cursors.insert(thread_id, cursor);
        if let Some(stream) = self.streams.get_mut(&thread_id) {
            stream.advance_cursor(cursor);
        }
        if let CpuTimelineDecode::Eager(decoder) = &mut self.progressive_cpu_timeline {
            for spec in cpu_specs {
                decoder.register_spec(spec.id, &spec.name);
            }
        }
        for marker in frame_markers {
            self.record_frame_marker(marker);
        }
        self.bootstrap_threads
            .sort_by_key(|thread| thread.thread_id);
        Ok(())
    }

    fn decode_normal_frame_events(&mut self, thread_id: u16) -> Result<(), TraceError> {
        let mut cursor = *self.normal_cursors.get(&thread_id).unwrap_or(&0);
        let result = self.decode_normal_frame_events_from(thread_id, &mut cursor);
        self.normal_cursors.insert(thread_id, cursor);
        if let Some(stream) = self.streams.get_mut(&thread_id) {
            stream.advance_cursor(cursor);
        }
        result
    }

    fn decode_normal_frame_events_from(
        &mut self,
        thread_id: u16,
        next_cursor: &mut usize,
    ) -> Result<(), TraceError> {
        loop {
            let cursor = *next_cursor;
            let parsed = {
                let Some(stream) = self.streams.get(&thread_id) else {
                    return Ok(());
                };
                let unread = stream.unconsumed(cursor);
                if unread.is_empty() {
                    return Ok(());
                }
                // Layouts are resolved when declarations arrive; framing never
                // scans field definitions in this per-event loop.
                let mut reader = Reader::new(unread);
                let event = match parse_protocol5_normal_event(&mut reader, &self.normal_layouts) {
                    Ok(event) => event,
                    Err(_) => return Ok(()),
                };
                let mut total_end = event.total_end;
                let kind = self
                    .live_event_kinds
                    .get(usize::from(event.uid))
                    .copied()
                    .flatten();
                let needs_cpu_timeline =
                    matches!(self.progressive_cpu_timeline, CpuTimelineDecode::Eager(_))
                        && matches!(kind, Some(LiveEventKind::CpuBatch));
                let sample_offset = cursor + event.offset;
                let needs_inventory_sample = kind.is_some()
                    && self.inventory_samples.get(&event.uid).is_none_or(|sample| {
                        (thread_id, sample_offset) < (sample.thread_id, sample.stream_offset)
                    });
                let mut data = needs_inventory_sample
                    .then(|| unread[event.data_start..event.data_end].to_vec());
                if event.has_aux {
                    loop {
                        let Ok(aux) =
                            parse_protocol5_normal_event(&mut reader, &self.normal_layouts)
                        else {
                            return Ok(());
                        };
                        total_end = aux.total_end;
                        match aux.uid {
                            1 => {
                                if let Some(data) = data.as_mut() {
                                    let mut raw = unread[aux.offset..aux.total_end].to_vec();
                                    raw[0] = 1;
                                    data.extend_from_slice(&raw);
                                }
                            }
                            3 => {
                                if let Some(data) = data.as_mut() {
                                    data.push(3);
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                let eager_timeline =
                    matches!(self.progressive_cpu_timeline, CpuTimelineDecode::Eager(_));
                let scope_cycle = eager_timeline
                    .then(|| {
                        self.normal_scope_cycles
                            .get(&thread_id)
                            .and_then(|cycles| cycles.last().copied())
                    })
                    .flatten();
                let main_data = &unread[event.data_start..event.data_end];
                let scope_action = match (eager_timeline, event.uid) {
                    (true, 6 | 8) => decode_known_scope_cycle(event.uid, main_data)
                        .map(ProgressiveScopeAction::Push),
                    (true, 7 | 9) => Some(ProgressiveScopeAction::Pop),
                    _ => None,
                };
                let provider_event =
                    match kind.filter(|kind| kind.needs_provider(self.bookmarks_only)) {
                        Some(kind) => kind.decode(
                            self.bootstrap_registry
                                .get(&event.uid)
                                .expect("live event is declared"),
                            &unread[event.data_start..total_end],
                            u64::try_from(cursor).unwrap(),
                            thread_id,
                        )?,
                        None => None,
                    };
                (
                    provider_event,
                    needs_cpu_timeline.then_some((event.data_start, total_end, scope_cycle)),
                    data,
                    total_end,
                    event.uid,
                    kind.is_some(),
                    needs_inventory_sample,
                    sample_offset,
                    event.serial,
                    scope_action,
                )
            };
            let (
                event,
                cpu_data,
                data,
                consumed,
                uid,
                is_declared,
                needs_inventory_sample,
                sample_offset,
                serial,
                scope_action,
            ) = parsed;
            *next_cursor = cursor + consumed;
            self.serial_dispatch_preparation.note(serial);
            match scope_action {
                Some(ProgressiveScopeAction::Push(cycle)) => self
                    .normal_scope_cycles
                    .entry(thread_id)
                    .or_default()
                    .push(cycle),
                Some(ProgressiveScopeAction::Pop) => {
                    if let Some(cycles) = self.normal_scope_cycles.get_mut(&thread_id) {
                        cycles.pop();
                    }
                }
                None => {}
            }
            if is_declared {
                *self.inventory_observed.entry(uid).or_default() += 1;
                if needs_inventory_sample {
                    self.inventory_samples.insert(
                        uid,
                        ProgressiveInventorySample {
                            thread_id,
                            stream_offset: sample_offset,
                            data: data.expect("sample data was requested"),
                        },
                    );
                }
            } else {
                *self.inventory_known_observed.entry(uid).or_default() += 1;
            }
            if let Some((rel_start, rel_end, scope_cycle)) = cpu_data {
                let event = self
                    .bootstrap_registry
                    .get(&uid)
                    .expect("CPU event is declared");
                let prologue_start_cycle = self
                    .bootstrap_prologue
                    .as_ref()
                    .map(|prologue| prologue.start_cycle);
                let cycle_frequency = self
                    .bootstrap_prologue
                    .as_ref()
                    .map(|prologue| prologue.cycle_frequency);
                let data = &self
                    .streams
                    .get(&thread_id)
                    .expect("normal stream exists")
                    .unconsumed(cursor)[rel_start..rel_end];
                let CpuTimelineDecode::Eager(decoder) = &mut self.progressive_cpu_timeline else {
                    unreachable!("eager timeline was requested");
                };
                decoder.record_event_batch(
                    event,
                    data,
                    thread_id,
                    scope_cycle.or(prologue_start_cycle),
                    cycle_frequency,
                )?;
            }
            if let Some(event) = event {
                self.record_live_event(event);
            }
        }
    }

    fn record_frame_marker(&mut self, marker: crate::utrace::FrameMarker) {
        match marker.kind {
            FrameMarkerKind::Begin => {
                self.frames_by_type
                    .entry(marker.frame_type)
                    .or_default()
                    .push(ProgressiveFrameSlot {
                        begin_cycle: marker.cycle,
                        end_cycle: None,
                        published_index: None,
                    });
            }
            FrameMarkerKind::End => {
                let frame_type = marker.frame_type;
                let Some((begin_cycle, published_index, duration_cycles)) =
                    self.frames_by_type.get_mut(&frame_type).and_then(|frames| {
                        let slot = frames.last_mut()?;
                        // Insights ignores EndFrame when no BeginFrame has been seen yet
                        // (handled by the Option above). It always writes EndTime onto the
                        // latest frame, even when that frame was already closed.
                        if marker.cycle < slot.begin_cycle {
                            return None;
                        }
                        slot.end_cycle = Some(marker.cycle);
                        Some((
                            slot.begin_cycle,
                            slot.published_index,
                            marker.cycle - slot.begin_cycle,
                        ))
                    })
                else {
                    return;
                };
                let duration_seconds = self
                    .bootstrap_prologue
                    .as_ref()
                    .map(|prologue| prologue.cycle_frequency)
                    .filter(|frequency| *frequency > 0)
                    .map(|frequency| duration_cycles as f64 / frequency as f64);

                let bounds = self
                    .progressive_frame_bounds
                    .get_or_insert((begin_cycle, marker.cycle));
                bounds.0 = bounds.0.min(begin_cycle);
                bounds.1 = bounds.1.max(marker.cycle);

                if let Some(published_index) = published_index {
                    let frame = &mut self.progressive_frames[published_index];
                    frame.end_cycle = marker.cycle;
                    frame.duration_cycles = duration_cycles;
                    frame.duration_seconds = duration_seconds;
                    self.progressive_frame_revision =
                        self.progressive_frame_revision.saturating_add(1);
                    return;
                }

                let mut frame = ProgressiveFrameTiming {
                    frame_number: self.progressive_frame_count,
                    frame_type,
                    begin_cycle,
                    end_cycle: marker.cycle,
                    duration_cycles,
                    duration_seconds,
                    gpu_submitted_work_count: 0,
                    gpu_submitted_work_cycles: 0,
                };
                self.progressive_frame_count += 1;
                self.apply_pending_progressive_gpu_work(&mut frame);
                let published_index = self.progressive_frames.len();
                self.progressive_frames.push(frame);
                if let Some(slot) = self
                    .frames_by_type
                    .get_mut(&frame_type)
                    .and_then(|frames| frames.last_mut())
                {
                    slot.published_index = Some(published_index);
                }
                self.progressive_frame_revision = self.progressive_frame_revision.saturating_add(1);
            }
        }
    }

    fn record_live_event(&mut self, event: LiveEvent) {
        match event {
            LiveEvent::NewTrace(prologue) => {
                let frequency = prologue.cycle_frequency;
                self.bootstrap_prologue = Some(prologue);
                if frequency > 0 {
                    for frame in &mut self.progressive_frames {
                        frame.duration_seconds =
                            Some(frame.duration_cycles as f64 / frequency as f64);
                    }
                    self.progressive_frame_revision += 1;
                }
            }
            LiveEvent::ThreadInfo(info) => {
                if self.bootstrap_threads.len() < MAX_BOOTSTRAP_THREADS {
                    self.bootstrap_threads.push(info);
                } else {
                    self.bootstrap_threads_truncated = true;
                }
            }
            LiveEvent::CpuSpec { id, name } => {
                if let CpuTimelineDecode::Eager(decoder) = &mut self.progressive_cpu_timeline {
                    decoder.register_spec(id, &name);
                }
            }
            LiveEvent::CpuMetadata { id, spec_id } => {
                if let CpuTimelineDecode::Eager(decoder) = &mut self.progressive_cpu_timeline {
                    decoder.register_metadata(id, spec_id);
                }
            }
            LiveEvent::Frame(marker) => self.record_frame_marker(marker),
            LiveEvent::GpuBeginWork {
                queue_id,
                gpu_timestamp_top,
                cpu_timestamp,
            } => {
                let works = if let Some(works) = self.progressive_gpu_open_work.get_mut(&queue_id) {
                    works
                } else {
                    if self.progressive_gpu_open_work.len() >= MAX_PROGRESSIVE_GPU_QUEUES {
                        return;
                    }
                    self.progressive_gpu_open_work.entry(queue_id).or_default()
                };
                if works.len() >= MAX_PROGRESSIVE_OPEN_GPU_WORK_PER_QUEUE {
                    works.pop_front();
                }
                works.push_back(ProgressiveGpuOpenWork {
                    gpu_timestamp_top,
                    cpu_timestamp,
                });
            }
            LiveEvent::GpuEndWork {
                queue_id,
                gpu_timestamp_bop,
            } => {
                let Some(open) = self
                    .progressive_gpu_open_work
                    .get_mut(&queue_id)
                    .and_then(VecDeque::pop_back)
                else {
                    return;
                };
                if gpu_timestamp_bop < open.gpu_timestamp_top {
                    return;
                }
                self.record_progressive_gpu_work(ProgressiveGpuCompletedWork {
                    cpu_timestamp: open.cpu_timestamp,
                    duration_cycles: gpu_timestamp_bop - open.gpu_timestamp_top,
                });
            }
            LiveEvent::BookmarkSpec(spec) => {
                self.live_bookmark_specs.insert(spec.bookmark_point, spec);
            }
            LiveEvent::Bookmark {
                cycle,
                point,
                format_args,
            } => {
                if self.live_bookmarks.len() >= MAX_LIVE_BOOKMARKS {
                    self.live_bookmarks_dropped += 1;
                } else {
                    self.live_bookmarks.push(LiveBookmarkRecord {
                        cycle,
                        point,
                        format_args,
                    });
                }
            }
        }
    }

    fn record_progressive_gpu_work(&mut self, work: ProgressiveGpuCompletedWork) {
        let frame = self
            .progressive_frame_bounds
            .filter(|&(begin, end)| (begin..=end).contains(&work.cpu_timestamp))
            .and_then(|_| {
                self.progressive_frames.iter_mut().rev().find(|frame| {
                    work.cpu_timestamp >= frame.begin_cycle && work.cpu_timestamp <= frame.end_cycle
                })
            });
        if let Some(frame) = frame {
            frame.gpu_submitted_work_count = frame.gpu_submitted_work_count.saturating_add(1);
            frame.gpu_submitted_work_cycles = frame
                .gpu_submitted_work_cycles
                .saturating_add(work.duration_cycles);
            self.progressive_frame_revision = self.progressive_frame_revision.saturating_add(1);
            return;
        }
        if self.pending_progressive_gpu_work.len() >= MAX_PENDING_PROGRESSIVE_GPU_WORK {
            self.pending_progressive_gpu_work.pop_front();
        }
        self.pending_progressive_gpu_work.push_back(work);
    }

    fn apply_pending_progressive_gpu_work(&mut self, frame: &mut ProgressiveFrameTiming) {
        self.pending_progressive_gpu_work.retain(|work| {
            if work.cpu_timestamp >= frame.begin_cycle && work.cpu_timestamp <= frame.end_cycle {
                frame.gpu_submitted_work_count = frame.gpu_submitted_work_count.saturating_add(1);
                frame.gpu_submitted_work_cycles = frame
                    .gpu_submitted_work_cycles
                    .saturating_add(work.duration_cycles);
                false
            } else {
                true
            }
        });
    }

    fn packet_snapshot(&self) -> PacketSummary {
        let mut packets = self.summary.clone();
        packets.threads = self.threads.values().cloned().collect();
        packets.thread_count = packets.threads.len();
        packets
    }

    fn progress(&self, total_bytes: Option<u64>, phase: DecodePhase) -> DecodeProgress {
        DecodeProgress {
            bytes_consumed: self.pending_offset + u64::try_from(self.pending.len()).unwrap(),
            total_bytes,
            packets_observed: self.summary.count,
            phase,
        }
    }
}

pub(crate) type DashboardSession = ProgressiveDashboardSession;

fn complete_header_len(bytes: &[u8]) -> Result<Option<usize>, TraceError> {
    if bytes.len() < 4 {
        return Ok(None);
    }
    match &bytes[..4] {
        b"2CRT" => {
            if bytes.len() < 6 {
                return Ok(None);
            }
            let metadata = usize::from(u16::from_le_bytes([bytes[4], bytes[5]]));
            let length = 8_usize.checked_add(metadata).ok_or_else(|| {
                TraceError::new(
                    TraceErrorKind::ResourceLimit,
                    4,
                    "Header.MetadataSize",
                    "header size overflow",
                )
            })?;
            Ok((bytes.len() >= length).then_some(length))
        }
        b"ECRT" | b"TRC2" | b"TRCE" => Ok((bytes.len() >= 6).then_some(6)),
        [1, 0, 0, 0] => Ok(Some(2)),
        _ => Ok(Some(4)),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn minimal_trace() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"2CRT");
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        bytes.extend_from_slice(&[4, 7]);
        bytes.extend_from_slice(&4_u16.to_le_bytes());
        bytes.extend_from_slice(&0x3fff_u16.to_le_bytes());
        bytes.extend_from_slice(&4_u16.to_le_bytes());
        bytes.extend_from_slice(&0x3fff_u16.to_le_bytes());
        bytes
    }

    fn declaration_with_flags(uid: u16, event: &str, flags: u8) -> Vec<u8> {
        let logger = "Misc";
        let fields = [(0_u16, 8_u16, 0x03_u8, "Cycle"), (8, 1, 0x00, "FrameType")];
        let mut data = Vec::new();
        data.extend_from_slice(&uid.to_le_bytes());
        data.push(2);
        data.push(flags);
        data.push(u8::try_from(logger.len()).unwrap());
        data.push(u8::try_from(event.len()).unwrap());
        for (offset, size, kind, name) in fields {
            data.extend_from_slice(&[0, 0]);
            data.extend_from_slice(&offset.to_le_bytes());
            data.extend_from_slice(&size.to_le_bytes());
            data.push(kind);
            data.push(u8::try_from(name.len()).unwrap());
        }
        data.extend_from_slice(logger.as_bytes());
        data.extend_from_slice(event.as_bytes());
        data.extend_from_slice(b"CycleFrameType");
        important_event(0, &data)
    }

    fn declaration(uid: u16, event: &str) -> Vec<u8> {
        declaration_with_flags(uid, event, 1)
    }

    fn important_event(uid: u16, data: &[u8]) -> Vec<u8> {
        let mut event = Vec::new();
        event.extend_from_slice(&uid.to_le_bytes());
        event.extend_from_slice(&u16::try_from(data.len()).unwrap().to_le_bytes());
        event.extend_from_slice(data);
        event
    }

    fn trace_with_frame() -> Vec<u8> {
        let mut begin = 100_u64.to_le_bytes().to_vec();
        begin.push(0);
        let mut end = 250_u64.to_le_bytes().to_vec();
        end.push(0);
        let payload = [
            declaration(16, "BeginFrame"),
            declaration(17, "EndFrame"),
            important_event(16, &begin),
            important_event(17, &end),
        ]
        .concat();
        let mut trace = b"2CRT\0\0\x04\x07".to_vec();
        trace.extend_from_slice(&u16::try_from(payload.len() + 4).unwrap().to_le_bytes());
        trace.extend_from_slice(&0_u16.to_le_bytes());
        trace.extend_from_slice(&payload);
        trace
    }

    fn trace_with_normal_frame() -> Vec<u8> {
        let declarations = [
            declaration_with_flags(16, "BeginFrame", 4),
            declaration_with_flags(17, "EndFrame", 4),
        ]
        .concat();
        let mut normal = Vec::new();
        normal.push(32);
        normal.extend_from_slice(&100_u64.to_le_bytes());
        normal.push(0);
        normal.push(34);
        normal.extend_from_slice(&250_u64.to_le_bytes());
        normal.push(0);
        let mut trace = b"2CRT\0\0\x04\x07".to_vec();
        trace.extend_from_slice(&u16::try_from(declarations.len() + 4).unwrap().to_le_bytes());
        trace.extend_from_slice(&0_u16.to_le_bytes());
        trace.extend_from_slice(&declarations);
        trace.extend_from_slice(&u16::try_from(normal.len() + 4).unwrap().to_le_bytes());
        trace.extend_from_slice(&2_u16.to_le_bytes());
        trace.extend_from_slice(&normal);
        trace
    }

    fn protocol7_declaration(
        uid: u16,
        flags: u8,
        logger: &str,
        event: &str,
        fields: &[(u16, u16, u8, &str)],
    ) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&uid.to_le_bytes());
        data.push(u8::try_from(fields.len()).unwrap());
        data.push(flags);
        data.push(u8::try_from(logger.len()).unwrap());
        data.push(u8::try_from(event.len()).unwrap());
        for &(offset, size, type_info, name) in fields {
            data.extend_from_slice(&[0, 0]); // regular field, padding
            data.extend_from_slice(&offset.to_le_bytes());
            data.extend_from_slice(&size.to_le_bytes());
            data.push(type_info);
            data.push(u8::try_from(name.len()).unwrap());
        }
        data.extend_from_slice(logger.as_bytes());
        data.extend_from_slice(event.as_bytes());
        for &(_, _, _, name) in fields {
            data.extend_from_slice(name.as_bytes());
        }
        important_event(0, &data)
    }

    fn raw_aux(field_index: u8, payload: &[u8]) -> Vec<u8> {
        let pack =
            2_u32 | (u32::from(field_index) << 8) | (u32::try_from(payload.len()).unwrap() << 13);
        let mut data = pack.to_le_bytes().to_vec();
        data.extend_from_slice(payload);
        data
    }

    fn push_varint(data: &mut Vec<u8>, mut value: u64) {
        while value >= 0x80 {
            data.push((value as u8) | 0x80);
            value >>= 7;
        }
        data.push(value as u8);
    }

    fn trace_with_cpu_batch() -> Vec<u8> {
        let declarations = [
            protocol7_declaration(
                16,
                0x07, // Important | MaybeHasAux | NoSync
                "CpuProfiler",
                "EventSpec",
                &[(0, 4, 0x02, "Id"), (4, 0, 0x88, "Name")],
            ),
            protocol7_declaration(
                17,
                0x06, // MaybeHasAux | NoSync
                "CpuProfiler",
                "EventBatchV3",
                &[(0, 0, 0x80, "Data")],
            ),
        ]
        .concat();

        let mut spec = Vec::new();
        spec.extend_from_slice(&7_u32.to_le_bytes());
        let spec_aux_pack = 1_u32 | (1 << 8) | (5 << 13);
        spec.extend_from_slice(&spec_aux_pack.to_le_bytes());
        spec.extend_from_slice(b"Work\0");
        spec.push(3);

        let mut batch_payload = Vec::new();
        push_varint(&mut batch_payload, (100 << 2) | 0b01);
        push_varint(&mut batch_payload, 7 << 1);
        push_varint(&mut batch_payload, 50 << 2);
        let mut batch = vec![34]; // uid 17
        batch.extend_from_slice(&raw_aux(0, &batch_payload));
        batch.push(6);

        let normal = batch;
        let declarations = [declarations, important_event(16, &spec)].concat();
        let mut trace = b"2CRT\0\0\x04\x07".to_vec();
        trace.extend_from_slice(&u16::try_from(declarations.len() + 4).unwrap().to_le_bytes());
        trace.extend_from_slice(&0_u16.to_le_bytes());
        trace.extend_from_slice(&declarations);
        trace.extend_from_slice(&u16::try_from(normal.len() + 4).unwrap().to_le_bytes());
        trace.extend_from_slice(&2_u16.to_le_bytes());
        trace.extend_from_slice(&normal);
        trace
    }

    fn decode_in_chunks(
        bytes: &[u8],
        chunk_sizes: impl IntoIterator<Item = usize>,
    ) -> TraceDashboard {
        let mut session = DashboardSession::new(DashboardOptions::default());
        let mut offset = 0;
        for size in chunk_sizes {
            if offset == bytes.len() {
                break;
            }
            let end = offset.saturating_add(size).min(bytes.len());
            session.push_chunk(&bytes[offset..end]).unwrap();
            offset = end;
        }
        if offset < bytes.len() {
            session.push_chunk(&bytes[offset..]).unwrap();
        }
        session.finish().unwrap()
    }

    fn index_path(label: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("uasset-parser-session-{label}-{nonce}.utix"))
    }

    #[test]
    fn dashboard_is_invariant_across_adversarial_chunk_boundaries() {
        let bytes = minimal_trace();
        let expected = decode_in_chunks(&bytes, [bytes.len()]);
        let one_byte = decode_in_chunks(&bytes, std::iter::repeat_n(1, bytes.len()));
        let irregular = decode_in_chunks(&bytes, [3, 2, 4, 1, 5, 2]);
        let packet_aligned = decode_in_chunks(&bytes, [8, 4, 4]);
        assert_eq!(one_byte, expected);
        assert_eq!(irregular, expected);
        assert_eq!(packet_aligned, expected);
    }

    #[test]
    fn progressive_inventory_matches_standalone_inventory() {
        let bytes = trace_with_normal_frame();
        let expected = crate::utrace::inventory(&bytes).unwrap();
        let mut session = ProgressiveDashboardSession::new(DashboardOptions::default());
        for chunk in bytes.chunks(3) {
            session.push_chunk(chunk).unwrap();
        }
        let (_, actual) = session.finish_with_inventory().unwrap();

        assert_eq!(actual, expected);
    }

    #[test]
    fn eagerly_builds_exact_cpu_pages_across_single_byte_chunks() {
        let bytes = trace_with_cpu_batch();
        let mut session =
            ProgressiveDashboardSession::new_with_eager_cpu_timeline(DashboardOptions::default());
        for byte in &bytes {
            session.push_chunk(std::slice::from_ref(byte)).unwrap();
        }
        let (_, _, index, _) = session
            .finish_with_inventory_and_monotonic_timeline_index()
            .unwrap();

        let stats = index.stats();
        assert_eq!(stats.begin_count, 1);
        assert_eq!(stats.completed_scope_count, 1);
        let timeline = index
            .query(&crate::utrace::CpuTimelineQuery::default())
            .unwrap();
        assert_eq!(timeline.intervals.len(), 1);
        assert_eq!(timeline.intervals[0].name, "Work");
        assert_eq!(timeline.intervals[0].start_cycle, 100);
        assert_eq!(timeline.intervals[0].end_cycle, 150);
    }

    #[test]
    fn finish_rejects_each_partial_packet_header_position() {
        let bytes = minimal_trace();
        for truncated_len in [9, 10, 11] {
            let mut session = DashboardSession::new(DashboardOptions::default());
            session.push_chunk(&bytes[..truncated_len]).unwrap();
            let error = session.finish().unwrap_err();
            assert_eq!(error.kind(), TraceErrorKind::MalformedData);
            assert!(error.path().starts_with("Packet."));
        }
    }

    #[cfg(feature = "utrace-parallel")]
    #[test]
    fn parallel_timeline_matches_eager_across_threads_and_chunk_boundaries() {
        let mut bytes = trace_with_cpu_batch();
        let normal_start = 8 + usize::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        let mut normal_packet = bytes[normal_start..].to_vec();
        for thread in [3_u16, 127, 4095] {
            normal_packet[2..4].copy_from_slice(&thread.to_le_bytes());
            bytes.extend_from_slice(&normal_packet);
        }
        let mut eager =
            ProgressiveDashboardSession::new_with_eager_cpu_timeline(DashboardOptions::default());
        eager.push_chunk(&bytes).unwrap();
        let (expected_dashboard, expected_inventory, expected_index, _) = eager
            .finish_with_inventory_and_monotonic_timeline_index()
            .unwrap();
        assert_eq!(expected_index.stats().thread_count, 4);
        assert_eq!(expected_index.stats().completed_scope_count, 4);
        for chunk_size in [1, 3, 11, bytes.len()] {
            // Exercise nested Rayon scheduling with one worker as well as
            // concurrent physical-thread decoders.
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(if chunk_size == 1 { 1 } else { 2 })
                .build()
                .unwrap();
            let mut parallel = ProgressiveDashboardSession::new_with_parallel_cpu_timeline(
                DashboardOptions::default(),
            );
            for chunk in bytes.chunks(chunk_size) {
                parallel.push_chunk(chunk).unwrap();
            }
            let (dashboard, inventory, index, _) = pool
                .install(|| parallel.finish_with_inventory_and_monotonic_timeline_index())
                .unwrap();
            assert_eq!(dashboard, expected_dashboard);
            assert_eq!(inventory, expected_inventory);
            assert_eq!(index.stats(), expected_index.stats());
            assert_eq!(
                index
                    .query(&crate::utrace::CpuTimelineQuery::default())
                    .unwrap(),
                expected_index
                    .query(&crate::utrace::CpuTimelineQuery::default())
                    .unwrap()
            );
            assert_eq!(
                index
                    .aggregate_timers(&crate::utrace::CpuTimerStatsQuery::default())
                    .unwrap(),
                expected_index
                    .aggregate_timers(&crate::utrace::CpuTimerStatsQuery::default())
                    .unwrap()
            );
        }
    }

    #[cfg(feature = "utrace-parallel")]
    #[test]
    fn parallel_timeline_propagates_malformed_cpu_batches() {
        let mut bytes = trace_with_cpu_batch();
        let last_varint_byte = bytes.len() - 2;
        bytes[last_varint_byte] |= 0x80;
        let mut session = ProgressiveDashboardSession::new_with_parallel_cpu_timeline(
            DashboardOptions::default(),
        );
        session.push_chunk(&bytes).unwrap();
        assert!(
            session
                .finish_with_inventory_and_monotonic_timeline_index()
                .is_err()
        );
    }

    #[test]
    fn rejects_chunks_over_the_named_session_limit() {
        let mut session = DashboardSession::new(DashboardOptions::default());
        let error = session
            .push_chunk(&vec![0; MAX_PUSH_CHUNK_BYTES + 1])
            .unwrap_err();
        assert_eq!(error.kind(), TraceErrorKind::ResourceLimit);
        assert_eq!(error.path(), "Session.Chunk");
    }

    #[test]
    fn retains_frame_timing_for_the_completed_dashboard() {
        let bytes = trace_with_frame();
        let mut session = ProgressiveDashboardSession::new(DashboardOptions {
            max_frames: Some(1),
            ..DashboardOptions::default()
        });
        for byte in &bytes {
            session.push_chunk(std::slice::from_ref(byte)).unwrap();
        }
        let (_, patch) = session.frame_patch(Some(u64::try_from(bytes.len()).unwrap()));
        let DashboardPatch::Frames {
            total_frame_count,
            truncated,
            frames,
        } = patch
        else {
            panic!("expected frame patch");
        };
        assert_eq!(total_frame_count, 1);
        assert!(!truncated);
        assert_eq!(frames[0].begin_cycle, 100);
        assert_eq!(frames[0].end_cycle, 250);
        assert_eq!(frames[0].duration_cycles, 150);

        let dashboard = session.finish().unwrap();
        assert_eq!(
            dashboard
                .frame_timing
                .expect("completed dashboard retains streamed frame timing")
                .frames,
            frames,
        );
    }

    #[test]
    fn emits_frame_timing_from_normal_stream_before_finish() {
        let bytes = trace_with_normal_frame();
        let mut session = ProgressiveDashboardSession::new(DashboardOptions::default());
        session.push_chunk(&bytes).unwrap();
        let (_, patch) = session.frame_patch(Some(u64::try_from(bytes.len()).unwrap()));
        let DashboardPatch::Frames { frames, .. } = patch else {
            panic!("expected frame patch");
        };
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].duration_cycles, 150);
    }

    #[test]
    fn attributes_progressive_gpu_work_to_its_cpu_submission_frame() {
        let mut session = ProgressiveDashboardSession::new(DashboardOptions::default());
        session.record_frame_marker(crate::utrace::FrameMarker {
            kind: FrameMarkerKind::Begin,
            cycle: 100,
            frame_type: 0,
            thread_id: 2,
        });
        session.record_progressive_gpu_work(ProgressiveGpuCompletedWork {
            cpu_timestamp: 150,
            duration_cycles: 40,
        });
        session.record_frame_marker(crate::utrace::FrameMarker {
            kind: FrameMarkerKind::End,
            cycle: 200,
            frame_type: 0,
            thread_id: 2,
        });
        session.record_progressive_gpu_work(ProgressiveGpuCompletedWork {
            cpu_timestamp: 175,
            duration_cycles: 60,
        });

        let (_, patch) = session.frame_patch(None);
        let DashboardPatch::Frames { frames, .. } = patch else {
            panic!("expected frame patch");
        };
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].gpu_submitted_work_count, 2);
        assert_eq!(frames[0].gpu_submitted_work_cycles, 100);
        assert_eq!(session.frame_revision(), 2);
    }

    #[test]
    fn borrowed_live_gpu_events_resume_across_every_packet_split() {
        let declarations = [
            protocol7_declaration(
                300,
                6,
                "GpuProfiler",
                "EventBeginWork",
                &[
                    (16, 4, 2, "QueueId"),
                    (0, 8, 3, "GPUTimestampTOP"),
                    (8, 8, 3, "CPUTimestamp"),
                    (20, 0, 0x80, "Extra"),
                ],
            ),
            protocol7_declaration(
                301,
                4,
                "GpuProfiler",
                "EventEndWork",
                &[(8, 4, 2, "QueueId"), (0, 8, 3, "GPUTimestampBOP")],
            ),
        ]
        .concat();
        let mut normal = vec![0x59, 2]; // Sparse, two-byte UID 300.
        normal.extend_from_slice(&500_u64.to_le_bytes());
        normal.extend_from_slice(&150_u64.to_le_bytes());
        normal.extend_from_slice(&7_u32.to_le_bytes());
        normal.extend_from_slice(&raw_aux(3, &[3, 6, 32]));
        normal.push(6);
        normal.extend_from_slice(&[0x5b, 2]); // UID 301.
        normal.extend_from_slice(&560_u64.to_le_bytes());
        normal.extend_from_slice(&7_u32.to_le_bytes());
        for split in 0..=normal.len() {
            let mut trace = trace_with_normal_frame();
            for (thread, payload) in [
                (0_u16, declarations.as_slice()),
                (2, &normal[..split]),
                (2, &normal[split..]),
            ] {
                trace.extend_from_slice(&u16::try_from(payload.len() + 4).unwrap().to_le_bytes());
                trace.extend_from_slice(&thread.to_le_bytes());
                trace.extend_from_slice(payload);
            }
            let mut session = ProgressiveDashboardSession::new(DashboardOptions::default());
            for chunk in trace.chunks(3) {
                session.push_chunk(chunk).unwrap();
            }
            let (_, patch) = session.frame_patch(None);
            let DashboardPatch::Frames { frames, .. } = patch else {
                panic!("expected frames");
            };
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].gpu_submitted_work_count, 1, "split {split}");
            assert_eq!(frames[0].gpu_submitted_work_cycles, 60, "split {split}");
            assert_eq!(session.inventory_observed[&300], 1);
            assert_eq!(session.inventory_observed[&301], 1);
        }
    }

    #[test]
    fn frame_pairing_matches_insights_begin_stack_and_end_extends_latest() {
        let mut session = ProgressiveDashboardSession::new(DashboardOptions::default());
        let mark = |kind, cycle, frame_type| crate::utrace::FrameMarker {
            kind,
            cycle,
            frame_type,
            thread_id: 2,
        };

        // Begin, Begin, End → Insights closes only the latest open frame.
        session.record_frame_marker(mark(FrameMarkerKind::Begin, 100, 0));
        session.record_frame_marker(mark(FrameMarkerKind::Begin, 150, 0));
        session.record_frame_marker(mark(FrameMarkerKind::End, 200, 0));
        assert_eq!(session.progressive_frames.len(), 1);
        assert_eq!(session.progressive_frames[0].begin_cycle, 150);
        assert_eq!(session.progressive_frames[0].end_cycle, 200);
        assert_eq!(session.progressive_frames[0].duration_cycles, 50);

        // Duplicate End extends the latest frame (Insights FFrameProvider).
        session.record_frame_marker(mark(FrameMarkerKind::End, 260, 0));
        assert_eq!(session.progressive_frames.len(), 1);
        assert_eq!(session.progressive_frames[0].end_cycle, 260);
        assert_eq!(session.progressive_frames[0].duration_cycles, 110);

        // Further Ends keep updating the latest slot; the earlier Begin stays
        // unpublished (Insights leaves it EndTime=infinity).
        session.record_frame_marker(mark(FrameMarkerKind::End, 400, 0));
        assert_eq!(session.progressive_frames.len(), 1);
        assert_eq!(session.progressive_frames[0].end_cycle, 400);
        assert_eq!(session.progressive_frames[0].duration_cycles, 250);
    }

    #[test]
    fn progressive_gpu_lookup_preserves_overlaps_and_repeated_frame_ends() {
        let mut session = ProgressiveDashboardSession::new(DashboardOptions::default());
        let mark = |kind, cycle, frame_type| crate::utrace::FrameMarker {
            kind,
            cycle,
            frame_type,
            thread_id: 2,
        };
        for (begin, end, kind) in [(100, 200, 0), (90, 180, 1)] {
            session.record_frame_marker(mark(FrameMarkerKind::Begin, begin, kind));
            session.record_frame_marker(mark(FrameMarkerKind::End, end, kind));
        }
        let work = |cpu_timestamp| ProgressiveGpuCompletedWork {
            cpu_timestamp,
            duration_cycles: 1,
        };
        // Newer published frames win overlaps, even if their begin is earlier.
        session.record_progressive_gpu_work(work(150));
        assert_eq!(session.progressive_frames[1].gpu_submitted_work_count, 1);
        session.record_frame_marker(mark(FrameMarkerKind::End, 120, 1));
        session.record_progressive_gpu_work(work(150));
        assert_eq!(session.progressive_frames[0].gpu_submitted_work_count, 1);
        session.record_progressive_gpu_work(work(250));
        session.record_progressive_gpu_work(work(50));
        assert_eq!(session.pending_progressive_gpu_work.len(), 2);
        session.record_frame_marker(mark(FrameMarkerKind::End, 300, 0));
        session.record_progressive_gpu_work(work(300));
        assert_eq!(session.progressive_frames[0].gpu_submitted_work_count, 2);
        // A later publication consumes only matching pending work, in place.
        session.record_frame_marker(mark(FrameMarkerKind::Begin, 240, 2));
        session.record_frame_marker(mark(FrameMarkerKind::End, 260, 2));
        assert_eq!(session.progressive_frames[2].gpu_submitted_work_count, 1);
        assert_eq!(session.pending_progressive_gpu_work.len(), 1);
        assert_eq!(session.pending_progressive_gpu_work[0].cpu_timestamp, 50);
    }

    #[test]
    fn game_and_render_frame_types_pair_independently() {
        let mut session = ProgressiveDashboardSession::new(DashboardOptions::default());
        let mark = |kind, cycle, frame_type| crate::utrace::FrameMarker {
            kind,
            cycle,
            frame_type,
            thread_id: 2,
        };
        session.record_frame_marker(mark(FrameMarkerKind::Begin, 10, 0));
        session.record_frame_marker(mark(FrameMarkerKind::Begin, 20, 1));
        session.record_frame_marker(mark(FrameMarkerKind::End, 40, 0));
        session.record_frame_marker(mark(FrameMarkerKind::End, 35, 1));
        assert_eq!(session.progressive_frames.len(), 2);
        assert_eq!(session.progressive_frames[0].frame_type, 0);
        assert_eq!(session.progressive_frames[0].duration_cycles, 30);
        assert_eq!(session.progressive_frames[1].frame_type, 1);
        assert_eq!(session.progressive_frames[1].duration_cycles, 15);
    }

    #[test]
    fn session_built_index_matches_the_standalone_index() {
        let bytes = minimal_trace();
        let standalone_path = index_path("standalone");
        let session_path = index_path("session");
        crate::utrace::build_cpu_timeline_index(&bytes, &standalone_path, 1).unwrap();

        let mut session = ProgressiveDashboardSession::new(DashboardOptions::default());
        for chunk in bytes.chunks(3) {
            session.push_chunk(chunk).unwrap();
        }
        let (dashboard, _inventory, outcome) = session
            .finish_with_inventory_and_timeline_index(Some(TimelineIndexRequest {
                output: session_path.clone(),
                max_intervals: 1,
            }))
            .unwrap();
        assert_eq!(dashboard, decode_in_chunks(&bytes, [bytes.len()]));
        let outcome = outcome.expect("requested index outcome");
        assert_eq!(outcome.result.unwrap().source_bytes, bytes.len() as u64);
        assert_eq!(
            std::fs::read(&session_path).unwrap(),
            std::fs::read(&standalone_path).unwrap(),
        );
        std::fs::remove_file(standalone_path).unwrap();
        std::fs::remove_file(session_path).unwrap();
    }

    #[test]
    fn index_write_failure_does_not_fail_the_dashboard() {
        let bytes = minimal_trace();
        let missing_parent = index_path("missing-parent").join("never-created.utix");
        let mut session = ProgressiveDashboardSession::new(DashboardOptions::default());
        session.push_chunk(&bytes).unwrap();
        let (dashboard, _inventory, outcome) = session
            .finish_with_inventory_and_timeline_index(Some(TimelineIndexRequest {
                output: missing_parent,
                max_intervals: 1,
            }))
            .unwrap();
        assert_eq!(dashboard, decode_in_chunks(&bytes, [bytes.len()]));
        assert!(outcome.expect("requested index outcome").result.is_err());
    }
}
