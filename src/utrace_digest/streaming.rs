//! True streaming digest (M2): two forward passes over the raw `.utrace` slice
//! with bounded per-thread carry-over buffers and zero temp files.
//!
//! - Pass 1 collects frames (with live GPU work), annotations (bookmarks,
//!   prologue, thread names, session, logs, CPU metadata), and CPU specs while
//!   skipping `CpuProfiler.EventBatchV3` payload decoding.
//! - Pass 2 streams `CpuProfiler.EventBatchV3` directly into `ScopeAggregator`.
//! - If any thread had unclosed CPU scopes at EOF, Pass 3 re-streams only those
//!   affected threads through `ProgressiveCpuTimelineDecoder` +
//!   `strip_unclosed_scopes()` so stack depth, nesting, and call trees stay
//!   exact.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::utrace::{
    BookmarkSpec, EventTypeInfo, FrameMarker, FrameMarkerKind, LogCategoryRec, LogMessageSpecRec,
    ProgressiveCpuTimelineDecoder, StreamingCpuBatchDecoder, TraceError, TraceHeader,
    decode_bookmark_spec, decode_cpu_event_spec, decode_frame_marker, decode_log_category,
    decode_log_message_spec, decode_new_trace, decode_session, decode_thread_info, log_verbosity,
    read_aux_bytes, read_pointer_field, read_u32_field, read_u64_field,
};
use crate::utrace_format_args::render_format_message;
use crate::utrace_progress::{FrameTimingDashboard, ProgressiveFrameTiming};
use crate::utrace_timeline::SourceIdentity;
use crate::utrace_transport::{
    PacketEventSink, StreamTraceOptions, StreamedNormalEvent, stream_trace,
};

use super::annotations::{Annotations, Bookmark, LogMessage, LogPointSpec};
use super::model::{ThreadRole, TraceDigest};
use super::scopes::{EventSink, ScopeAggregator, Segments};
use super::{
    DigestError, DigestInputs, DigestOptions, MAX_REGIMES, finalize_digest, findings, game_frames,
    regimes, resolve_range, thread_labels,
};

const MAX_BOOKMARKS: usize = 65_536;
const MAX_LOG_MESSAGES: usize = 2_000_000;
const MAX_METADATA_IDS: usize = 4_000_000;
const MAX_PROGRESSIVE_GPU_QUEUES: usize = 64;
const MAX_PROGRESSIVE_OPEN_GPU_WORK_PER_QUEUE: usize = 256;
const MAX_PENDING_PROGRESSIVE_GPU_WORK: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Pass1Kind {
    Ignored,
    NewTrace,
    ThreadInfo,
    Session,
    BookmarkSpec,
    Bookmark,
    LogCategory,
    LogMessageSpec,
    LogMessage,
    CpuSpec,
    CpuMetadata,
    Frame(FrameMarkerKind),
    GpuBeginWork,
    GpuEndWork,
}

impl Pass1Kind {
    fn of(event: &EventTypeInfo) -> Self {
        match (event.logger.as_str(), event.event.as_str()) {
            ("$Trace", "NewTrace") => Self::NewTrace,
            ("$Trace", "ThreadInfo") => Self::ThreadInfo,
            ("Diagnostics", "Session2") => Self::Session,
            ("Misc", "BookmarkSpec") => Self::BookmarkSpec,
            ("Misc", "Bookmark") => Self::Bookmark,
            ("Logging", "LogCategory") => Self::LogCategory,
            ("Logging", "LogMessageSpec") => Self::LogMessageSpec,
            ("Logging", "LogMessage") => Self::LogMessage,
            ("CpuProfiler", "EventSpec") => Self::CpuSpec,
            ("CpuProfiler", "Metadata") => Self::CpuMetadata,
            ("Misc", "BeginFrame") => Self::Frame(FrameMarkerKind::Begin),
            ("Misc", "EndFrame") => Self::Frame(FrameMarkerKind::End),
            ("GpuProfiler", "EventBeginWork") => Self::GpuBeginWork,
            ("GpuProfiler", "EventEndWork") => Self::GpuEndWork,
            _ => Self::Ignored,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct FrameSlot {
    begin_cycle: u64,
    end_cycle: Option<u64>,
    published_index: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
struct OpenGpuWork {
    gpu_timestamp_top: u64,
    cpu_timestamp: u64,
}

#[derive(Clone, Copy, Debug)]
struct CompletedGpuWork {
    cpu_timestamp: u64,
    duration_cycles: u64,
}

struct RawBookmark {
    cycle: u64,
    point: u64,
    format_args: Option<Vec<u8>>,
}

#[derive(Default)]
struct DigestPass1Sink {
    kinds: Vec<Pass1Kind>,
    annotations: Annotations,
    bookmark_specs: FxHashMap<u64, BookmarkSpec>,
    raw_bookmarks: Vec<RawBookmark>,
    log_categories: FxHashMap<u64, LogCategoryRec>,
    log_specs: FxHashMap<u64, LogMessageSpecRec>,
    cpu_specs: Vec<(u32, String)>,
    frames_by_type: BTreeMap<u8, Vec<FrameSlot>>,
    frames: Vec<ProgressiveFrameTiming>,
    frame_bounds: Option<(u64, u64)>,
    frame_count: u64,
    gpu_open_work: BTreeMap<u32, VecDeque<OpenGpuWork>>,
    pending_gpu_work: VecDeque<CompletedGpuWork>,
}

impl DigestPass1Sink {
    fn kind_for(&self, uid: u16) -> Pass1Kind {
        self.kinds
            .get(usize::from(uid))
            .copied()
            .unwrap_or(Pass1Kind::Ignored)
    }

    fn record(
        &mut self,
        kind: Pass1Kind,
        event: &EventTypeInfo,
        data: &[u8],
        base_offset: u64,
        thread_id: u16,
    ) -> Result<(), TraceError> {
        match kind {
            Pass1Kind::Ignored => {}
            Pass1Kind::NewTrace => {
                if self.annotations.prologue.is_none() {
                    self.annotations.prologue = Some(decode_new_trace(event, data, base_offset)?);
                }
            }
            Pass1Kind::ThreadInfo => {
                let info = decode_thread_info(event, data, base_offset)?;
                self.annotations
                    .thread_names
                    .entry(info.thread_id)
                    .or_insert(info.name);
            }
            Pass1Kind::Session => {
                self.annotations.session = Some(decode_session(event, data, base_offset)?);
            }
            Pass1Kind::BookmarkSpec => {
                let spec = decode_bookmark_spec(event, data, base_offset)?;
                self.bookmark_specs.insert(spec.bookmark_point, spec);
            }
            Pass1Kind::Bookmark => {
                if self.raw_bookmarks.len() >= MAX_BOOKMARKS {
                    self.annotations.bookmarks_dropped += 1;
                } else {
                    let point = read_pointer_field(event, data, "BookmarkPoint", base_offset)?;
                    let cycle = read_u64_field(event, data, "Cycle", base_offset)?;
                    let format_args = read_aux_bytes(event, data, "FormatArgs", base_offset)?
                        .map(|args| args.into_owned());
                    self.raw_bookmarks.push(RawBookmark {
                        cycle,
                        point,
                        format_args,
                    });
                }
            }
            Pass1Kind::LogCategory => {
                let (pointer, category) = decode_log_category(event, data, base_offset)?;
                self.log_categories.insert(pointer, category);
            }
            Pass1Kind::LogMessageSpec => {
                let (log_point, spec) = decode_log_message_spec(event, data, base_offset)?;
                self.log_specs.insert(log_point, spec);
            }
            Pass1Kind::LogMessage => {
                if self.annotations.log_messages.len() >= MAX_LOG_MESSAGES {
                    self.annotations.log_messages_dropped += 1;
                } else {
                    self.annotations.log_messages.push(LogMessage {
                        cycle: read_u64_field(event, data, "Cycle", base_offset)?,
                        log_point: read_pointer_field(event, data, "LogPoint", base_offset)?,
                        format_args: read_aux_bytes(event, data, "FormatArgs", base_offset)?
                            .map(|args| args.into_owned()),
                    });
                }
            }
            Pass1Kind::CpuSpec => {
                let spec = decode_cpu_event_spec(event, data, base_offset)?;
                self.cpu_specs.push((spec.id, spec.name));
            }
            Pass1Kind::CpuMetadata => {
                let metadata_id = read_u32_field(event, data, "Id", base_offset)?;
                if self.annotations.metadata_specs.len() >= MAX_METADATA_IDS
                    && !self.annotations.metadata_specs.contains_key(&metadata_id)
                {
                    self.annotations.metadata_ids_dropped += 1;
                } else {
                    let spec_id = read_u32_field(event, data, "SpecId", base_offset)?;
                    self.annotations
                        .metadata_specs
                        .entry(metadata_id)
                        .or_insert(spec_id);
                }
            }
            Pass1Kind::Frame(frame_kind) => {
                let marker = decode_frame_marker(event, data, base_offset, thread_id, frame_kind)?;
                self.record_frame_marker(marker);
            }
            Pass1Kind::GpuBeginWork => {
                let queue_id = read_u32_field(event, data, "QueueId", base_offset)?;
                let gpu_timestamp_top =
                    read_u64_field(event, data, "GPUTimestampTOP", base_offset)?;
                let cpu_timestamp = read_u64_field(event, data, "CPUTimestamp", base_offset)?;
                let works = if let Some(works) = self.gpu_open_work.get_mut(&queue_id) {
                    works
                } else {
                    if self.gpu_open_work.len() >= MAX_PROGRESSIVE_GPU_QUEUES {
                        return Ok(());
                    }
                    self.gpu_open_work.entry(queue_id).or_default()
                };
                if works.len() >= MAX_PROGRESSIVE_OPEN_GPU_WORK_PER_QUEUE {
                    works.pop_front();
                }
                works.push_back(OpenGpuWork {
                    gpu_timestamp_top,
                    cpu_timestamp,
                });
            }
            Pass1Kind::GpuEndWork => {
                let queue_id = read_u32_field(event, data, "QueueId", base_offset)?;
                let gpu_timestamp_bop =
                    read_u64_field(event, data, "GPUTimestampBOP", base_offset)?;
                let Some(open) = self
                    .gpu_open_work
                    .get_mut(&queue_id)
                    .and_then(VecDeque::pop_back)
                else {
                    return Ok(());
                };
                if gpu_timestamp_bop < open.gpu_timestamp_top {
                    return Ok(());
                }
                self.record_gpu_work(CompletedGpuWork {
                    cpu_timestamp: open.cpu_timestamp,
                    duration_cycles: gpu_timestamp_bop - open.gpu_timestamp_top,
                });
            }
        }
        Ok(())
    }

    fn record_frame_marker(&mut self, marker: FrameMarker) {
        match marker.kind {
            FrameMarkerKind::Begin => {
                self.frames_by_type
                    .entry(marker.frame_type)
                    .or_default()
                    .push(FrameSlot {
                        begin_cycle: marker.cycle,
                        end_cycle: None,
                        published_index: None,
                    });
            }
            FrameMarkerKind::End => {
                let (begin_cycle, existing_published) = {
                    let Some(slot) = self
                        .frames_by_type
                        .get_mut(&marker.frame_type)
                        .and_then(|slots| slots.last_mut())
                    else {
                        return;
                    };
                    if marker.cycle < slot.begin_cycle {
                        return;
                    }
                    slot.end_cycle = Some(marker.cycle);
                    (slot.begin_cycle, slot.published_index)
                };
                let duration_cycles = marker.cycle - begin_cycle;
                if let Some(published_index) = existing_published {
                    let frame = &mut self.frames[published_index];
                    frame.end_cycle = marker.cycle;
                    frame.duration_cycles = duration_cycles;
                    let bounds = self
                        .frame_bounds
                        .get_or_insert((frame.begin_cycle, frame.end_cycle));
                    bounds.0 = bounds.0.min(frame.begin_cycle);
                    bounds.1 = bounds.1.max(frame.end_cycle);
                    return;
                }
                let frame_number = self.frame_count;
                self.frame_count = self.frame_count.saturating_add(1);
                let mut frame = ProgressiveFrameTiming {
                    frame_number,
                    frame_type: marker.frame_type,
                    begin_cycle,
                    end_cycle: marker.cycle,
                    duration_cycles,
                    duration_seconds: None,
                    gpu_submitted_work_cycles: 0,
                    gpu_submitted_work_count: 0,
                };
                self.apply_pending_gpu_work(&mut frame);
                let bounds = self
                    .frame_bounds
                    .get_or_insert((frame.begin_cycle, frame.end_cycle));
                bounds.0 = bounds.0.min(frame.begin_cycle);
                bounds.1 = bounds.1.max(frame.end_cycle);
                let published_index = self.frames.len();
                self.frames.push(frame);
                if let Some(slot) = self
                    .frames_by_type
                    .get_mut(&marker.frame_type)
                    .and_then(|slots| slots.last_mut())
                {
                    slot.published_index = Some(published_index);
                }
            }
        }
    }

    fn record_gpu_work(&mut self, work: CompletedGpuWork) {
        let frame = self
            .frame_bounds
            .filter(|&(begin, end)| (begin..=end).contains(&work.cpu_timestamp))
            .and_then(|_| {
                self.frames.iter_mut().rev().find(|frame| {
                    work.cpu_timestamp >= frame.begin_cycle && work.cpu_timestamp <= frame.end_cycle
                })
            });
        if let Some(frame) = frame {
            frame.gpu_submitted_work_count = frame.gpu_submitted_work_count.saturating_add(1);
            frame.gpu_submitted_work_cycles = frame
                .gpu_submitted_work_cycles
                .saturating_add(work.duration_cycles);
            return;
        }
        if self.pending_gpu_work.len() >= MAX_PENDING_PROGRESSIVE_GPU_WORK {
            self.pending_gpu_work.pop_front();
        }
        self.pending_gpu_work.push_back(work);
    }

    fn apply_pending_gpu_work(&mut self, frame: &mut ProgressiveFrameTiming) {
        self.pending_gpu_work.retain(|work| {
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

    fn finish(mut self) -> (Annotations, FrameTimingDashboard, Vec<(u32, String)>) {
        for raw in self.raw_bookmarks {
            let format = self
                .bookmark_specs
                .get(&raw.point)
                .map_or("", |spec| spec.format_string.as_str());
            let message = raw
                .format_args
                .and_then(|args| render_format_message(format, &args))
                .unwrap_or_else(|| format.to_owned());
            self.annotations.bookmarks.push(Bookmark {
                cycle: raw.cycle,
                message,
            });
        }
        for (log_point, spec) in self.log_specs {
            let category = self
                .log_categories
                .get(&spec.category_pointer)
                .map_or_else(String::new, |category| category.name.clone());
            self.annotations.log_points.insert(
                log_point,
                LogPointSpec {
                    category,
                    verbosity: log_verbosity(spec.verbosity),
                    format: spec.format_string,
                },
            );
        }
        self.annotations
            .bookmarks
            .sort_by_key(|bookmark| bookmark.cycle);
        self.annotations
            .log_messages
            .sort_by_key(|message| message.cycle);
        let frame_timing = FrameTimingDashboard {
            total_frame_count: self.frame_count,
            frames: self.frames,
        };
        (self.annotations, frame_timing, self.cpu_specs)
    }
}

impl PacketEventSink for DigestPass1Sink {
    fn on_new_event(&mut self, event: &EventTypeInfo) -> Result<(), TraceError> {
        let idx = usize::from(event.uid);
        if self.kinds.len() <= idx {
            self.kinds.resize(idx + 1, Pass1Kind::Ignored);
        }
        self.kinds[idx] = Pass1Kind::of(event);
        Ok(())
    }

    fn on_important_event(
        &mut self,
        thread_id: u16,
        uid: u16,
        stream_offset: usize,
        data: &[u8],
        registry: &BTreeMap<u16, EventTypeInfo>,
    ) -> Result<(), TraceError> {
        let kind = self.kind_for(uid);
        if kind == Pass1Kind::Ignored {
            return Ok(());
        }
        if let Some(event) = registry.get(&uid) {
            self.record(kind, event, data, (stream_offset + 4) as u64, thread_id)?;
        }
        Ok(())
    }

    fn on_normal_event(
        &mut self,
        view: StreamedNormalEvent<'_>,
        registry: &BTreeMap<u16, EventTypeInfo>,
    ) -> Result<(), TraceError> {
        let kind = self.kind_for(view.uid);
        if kind == Pass1Kind::Ignored {
            return Ok(());
        }
        if let Some(event) = registry.get(&view.uid) {
            self.record(kind, event, view.data, 0, view.thread_id)?;
        }
        Ok(())
    }
}

struct DigestPass2Sink<'a> {
    cpu_batch_uid: Option<u16>,
    prologue_start: Option<u64>,
    frequency: u64,
    decoder: StreamingCpuBatchDecoder,
    aggregator: &'a RefCell<ScopeAggregator>,
}

impl PacketEventSink for DigestPass2Sink<'_> {
    fn on_new_event(&mut self, event: &EventTypeInfo) -> Result<(), TraceError> {
        if event.logger == "CpuProfiler" && event.event == "EventBatchV3" {
            self.cpu_batch_uid = Some(event.uid);
        }
        Ok(())
    }

    fn on_normal_event(
        &mut self,
        view: StreamedNormalEvent<'_>,
        registry: &BTreeMap<u16, EventTypeInfo>,
    ) -> Result<(), TraceError> {
        if self.cpu_batch_uid != Some(view.uid) {
            return Ok(());
        }
        let Some(event) = registry.get(&view.uid) else {
            return Ok(());
        };
        let mut sink = EventSink(self.aggregator);
        self.decoder.record_event_batch(
            event,
            view.data,
            view.thread_id,
            view.scope_cycle.or(self.prologue_start),
            Some(self.frequency),
            &mut sink,
        )
    }
}

struct AffectedThreadsSink {
    cpu_batch_uid: Option<u16>,
    prologue_start: Option<u64>,
    frequency: u64,
    affected: FxHashSet<u16>,
    decoder: ProgressiveCpuTimelineDecoder,
}

impl PacketEventSink for AffectedThreadsSink {
    fn wants_thread(&self, thread_id: u16) -> bool {
        self.affected.contains(&thread_id)
    }

    fn on_new_event(&mut self, event: &EventTypeInfo) -> Result<(), TraceError> {
        if event.logger == "CpuProfiler" && event.event == "EventBatchV3" {
            self.cpu_batch_uid = Some(event.uid);
        }
        Ok(())
    }

    fn on_normal_event(
        &mut self,
        view: StreamedNormalEvent<'_>,
        registry: &BTreeMap<u16, EventTypeInfo>,
    ) -> Result<(), TraceError> {
        if self.cpu_batch_uid != Some(view.uid) {
            return Ok(());
        }
        let Some(event) = registry.get(&view.uid) else {
            return Ok(());
        };
        self.decoder.record_event_batch(
            event,
            view.data,
            view.thread_id,
            view.scope_cycle.or(self.prologue_start),
            Some(self.frequency),
        )
    }
}

/// Build a digest by streaming directly over `source` with zero temp files.
pub(crate) fn digest_streaming(
    source: &[u8],
    options: &DigestOptions,
    max_decoded_bytes: Option<u64>,
) -> Result<TraceDigest, DigestError> {
    let source_identity = SourceIdentity::from_bytes(source);
    let stream_opts = StreamTraceOptions {
        max_decoded_bytes,
        retain_important: false,
    };

    // Pass 1: frames, annotations, metadata catalog, CPU specs (skips EventBatchV3).
    let mut pass1 = DigestPass1Sink::default();
    let transport1 = stream_trace(source, stream_opts, &mut pass1)?;
    let header: TraceHeader = transport1.header;
    let (mut annotations, frame_timing, cpu_specs) = pass1.finish();

    let frequency = annotations
        .prologue
        .as_ref()
        .map(|prologue| prologue.cycle_frequency)
        .filter(|frequency| *frequency > 0)
        .ok_or(DigestError::MissingCycleFrequency)?;

    let all_frames = game_frames(&frame_timing.frames);
    let range = resolve_range(
        options.start.as_ref(),
        options.end.as_ref(),
        &all_frames,
        &annotations.bookmarks,
    )?;
    let first_in_range = all_frames.partition_point(|frame| frame.begin < range.start_cycle());
    let frames = all_frames[first_in_range..]
        .iter()
        .take_while(|frame| frame.end <= range.end_cycle())
        .copied()
        .collect::<Vec<_>>();
    let durations = frames
        .iter()
        .map(|frame| frame.end - frame.begin)
        .collect::<Vec<_>>();
    let max_regimes = options.max_regimes.clamp(1, MAX_REGIMES);
    let split = regimes::detect_regimes(&durations, max_regimes);

    let mut bounds = vec![range.start_cycle()];
    bounds.extend(
        split
            .starts
            .iter()
            .skip(1)
            .map(|start| frames[*start].begin),
    );
    bounds.push(range.end_cycle());
    let segments = Segments::new(bounds);

    let pre_labels = thread_labels(&annotations, std::iter::empty());
    let tree_threads = pre_labels
        .iter()
        .filter(|(_, label)| {
            matches!(
                label.role,
                ThreadRole::Game | ThreadRole::Render | ThreadRole::Rhi
            )
        })
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    let regime_spans = split
        .starts
        .iter()
        .enumerate()
        .map(|(index, start)| {
            let end = split.starts.get(index + 1).copied().unwrap_or(frames.len());
            (*start, end - start)
        })
        .collect::<Vec<_>>();
    let outliers = findings::plan_outliers(&durations, &regime_spans, frequency);

    let mut aggregator = ScopeAggregator::new(
        segments,
        tree_threads,
        std::mem::take(&mut annotations.metadata_specs),
    );
    for (spec_id, name) in cpu_specs {
        aggregator.register_spec(spec_id, &name);
    }
    aggregator.set_probes(
        outliers
            .probed
            .iter()
            .map(|frame| (frames[*frame].begin, frames[*frame].end))
            .collect(),
    );

    // Pass 2: stream EventBatchV3 directly into ScopeAggregator.
    let prologue_start = annotations.prologue.as_ref().map(|p| p.start_cycle);
    let aggregator = RefCell::new(aggregator);
    let mut pass2 = DigestPass2Sink {
        cpu_batch_uid: None,
        prologue_start,
        frequency,
        decoder: StreamingCpuBatchDecoder::new(),
        aggregator: &aggregator,
    };
    stream_trace(source, stream_opts, &mut pass2)?;
    let cpu_batches = pass2.decoder.finish_batches();

    // Pass 3 (only if any thread had unclosed CPU scopes): re-stream only the
    // affected threads to strip unclosed begins before aggregating them.
    let mut aggregator = aggregator.into_inner();
    let affected = aggregator.threads_with_unterminated();
    if !affected.is_empty() {
        let affected_set = affected.iter().copied().collect::<FxHashSet<_>>();
        let mut pass3 = AffectedThreadsSink {
            cpu_batch_uid: None,
            prologue_start,
            frequency,
            affected: affected_set,
            decoder: ProgressiveCpuTimelineDecoder::new(),
        };
        stream_trace(source, stream_opts, &mut pass3)?;
        let timeline = pass3
            .decoder
            .finish()
            .finish(source_identity, Some(frequency));
        for &thread_id in &affected {
            let dropped = timeline.thread_unterminated_scopes_dropped(thread_id);
            aggregator.reaggregate_thread_with_events(thread_id, dropped, |agg| {
                timeline.for_each_thread_entry(thread_id, |cycle, timer| match timer {
                    Some(timer) => agg.begin_thread_replay(thread_id, cycle, timer),
                    None => agg.end_thread_replay(thread_id, cycle),
                });
                Ok(())
            })?;
        }
    }
    let aggregate = aggregator.finish();

    finalize_digest(
        DigestInputs {
            header: &header,
            source_identity,
            frequency,
            annotations,
            all_frames: &all_frames,
            first_in_range,
            range,
            frames: &frames,
            durations: &durations,
            regime_spans: &regime_spans,
            max_regimes,
            regimes_capped: split.capped,
            outliers: &outliers,
            aggregate,
            cpu_batches,
        },
        options,
    )
}
