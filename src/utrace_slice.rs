//! Time-window slicing of UTrace captures.
//!
//! [`slice_trace`] turns a full `.utrace` plus a list of half-open cycle
//! windows into a much smaller file that is itself a valid `.utrace`, so every
//! existing reader (CLI, WASM session, web viewer) opens it unchanged.
//!
//! What a slice contains:
//! - The header, metadata blob and both important streams (thread ids 0 and
//!   1: declarations, specs, thread info) are copied whole.
//! - CPU scopes are kept exactly when their `[enter, leave]` interval overlaps
//!   a window; their enter and leave records keep their true cycles. Anything
//!   nested in a dropped scope is outside every window too, so nesting stays
//!   valid. See [`cpu`] for the encoding and the open-scope/coroutine rules.
//! - CPU metadata records are kept only when a kept scope references them.
//! - GPU breadcrumbs and work, regions, CSV stats, frames and named CPU
//!   events (timed by their scope wrapper) are kept as whole pairs when their
//!   interval overlaps a window; GPU waits likewise.
//! - Timed point events (counters, logs, bookmarks, fences, ...) are kept when
//!   their timestamp falls in a window.
//! - Definitions and state events are always kept, and unclassified event
//!   types are kept whole and listed in the report.
//!
//! The source is read in two passes. Pass one replays normal events in the
//! reader's serial dispatch order and decides what to keep. Pass two rewrites
//! each thread stream in physical order: it re-encodes CPU batches, renumbers
//! the kept synced events to a gapless serial sequence (so the dispatcher sees
//! no holes), and moves referenced CPU metadata to the front of its thread so
//! definitions precede every use regardless of what was dropped around them.

mod classify;
mod cpu;
mod writer;

use std::collections::BTreeMap;
use std::fmt;

use rustc_hash::FxHashMap;
use serde::Serialize;

use crate::Reader;
use crate::utrace::{
    EventTypeInfo, FixedFieldLayout, TraceError, TraceErrorKind, event_data_size,
    optional_aux_text, parse_protocol5_aux, read_aux_bytes, read_event_registry, read_header,
    read_known_important_events, read_u32_field_with_layout, read_u64_field_with_layout,
};
use crate::utrace_dispatch::dispatch_normal_events_with;
use crate::utrace_framing::{
    NormalEventLayout, decode_known_scope_cycle, decode_known_scope_leave_cycle,
    normal_event_layouts, parse_protocol5_normal_event,
};

pub use classify::SliceEventClass;
pub use cpu::CpuSliceReport;
pub use writer::{PacketCompression, SliceByteBreakdown};

#[cfg(not(target_arch = "wasm32"))]
mod streaming;

use classify::{ByteCategory, SliceEventKind, byte_category, classify};
use cpu::{BatchClock, CpuThreadPlan, CpuThreadScan, CpuThreadWriter, MetadataUse, preamble_slack};
use writer::{
    AUX_TERMINAL_RAW, PacketWriter, SerialRenumbering, ThreadOutput, push_aux_field,
    push_event_header,
};

/// A half-open window `[start_cycle, end_cycle)` in trace cycles.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct SliceWindow {
    pub start_cycle: u64,
    pub end_cycle: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SliceOptions {
    pub windows: Vec<SliceWindow>,
    pub packet_compression: PacketCompression,
}

/// A written slice and what went into it.
#[derive(Clone, Debug)]
pub struct TraceSlice {
    pub bytes: Vec<u8>,
    pub report: SliceReport,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum SliceError {
    /// The requested windows are empty or inverted.
    InvalidWindows(String),
    /// The source trace could not be read.
    Trace(TraceError),
}

impl fmt::Display for SliceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWindows(detail) => write!(formatter, "invalid slice windows: {detail}"),
            Self::Trace(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for SliceError {}

impl From<TraceError> for SliceError {
    fn from(error: TraceError) -> Self {
        Self::Trace(error)
    }
}

/// Everything the slicer kept, dropped, or could not preserve exactly.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SliceReport {
    pub windows: Vec<SliceWindow>,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub packet_compression: PacketCompression,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_frequency: Option<u64>,
    pub output_breakdown: SliceByteBreakdown,
    pub events_kept: u64,
    pub events_dropped: u64,
    pub event_types: Vec<SliceEventTypeReport>,
    pub cpu: CpuSliceReport,
    pub pairs: Vec<PairFamilyReport>,
    /// Untimed GPU stats outside any open GPU work, kept when the queue's last
    /// timestamp is in a window.
    pub gpu_stats_without_work: u64,
    /// GPU begin/end events with a zero timestamp, which readers ignore.
    pub gpu_zero_timestamps_dropped: u64,
    /// Scope-timed events not directly wrapped by a scope; kept as untimed.
    pub unwrapped_scope_events_kept: u64,
    /// Known transport events (uids below 16) outside a kept wrapper.
    pub transport_events_dropped: u64,
    /// Event types that fell into the conservative fallback (kept whole).
    pub fallback_event_types: Vec<String>,
    /// Plain-language notes on what the slice does not reproduce exactly.
    pub not_preserved: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SliceEventTypeReport {
    pub uid: u16,
    pub logger: String,
    pub event: String,
    pub class: SliceEventClass,
    pub kept: u64,
    pub dropped: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PairFamily {
    Frame,
    GpuBreadcrumb,
    GpuWork,
    GpuWait,
    Region,
    CsvStat,
    /// Named events timed by their `EnterScope_T`/`LeaveScope_T` wrapper.
    ScopedEvent,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct PairFamilyReport {
    pub family: Option<PairFamily>,
    pub kept: u64,
    pub dropped: u64,
    /// Begins never closed, kept because they began before a window ended.
    pub open_kept: u64,
    pub open_dropped: u64,
    /// Ends with no matching begin (readers ignore them); dropped.
    pub unmatched_ends_dropped: u64,
}

const PAIR_FAMILIES: [PairFamily; 7] = [
    PairFamily::Frame,
    PairFamily::GpuBreadcrumb,
    PairFamily::GpuWork,
    PairFamily::GpuWait,
    PairFamily::Region,
    PairFamily::CsvStat,
    PairFamily::ScopedEvent,
];

/// Sorted, merged windows with the overlap rules used for every decision.
#[derive(Clone, Debug)]
pub(crate) struct WindowSet {
    merged: Vec<(u64, u64)>,
}

impl WindowSet {
    fn new(windows: &[SliceWindow]) -> Result<Self, SliceError> {
        if windows.is_empty() {
            return Err(SliceError::InvalidWindows(
                "at least one window is required".to_owned(),
            ));
        }
        let mut sorted = windows.to_vec();
        sorted.sort();
        let mut merged = Vec::<(u64, u64)>::new();
        for window in sorted {
            if window.start_cycle >= window.end_cycle {
                return Err(SliceError::InvalidWindows(format!(
                    "window {}:{} must have start < end",
                    window.start_cycle, window.end_cycle
                )));
            }
            match merged.last_mut() {
                Some(last) if window.start_cycle <= last.1 => last.1 = last.1.max(window.end_cycle),
                _ => merged.push((window.start_cycle, window.end_cycle)),
            }
        }
        Ok(Self { merged })
    }

    fn first_ending_after(&self, cycle: u64) -> Option<(u64, u64)> {
        let index = self.merged.partition_point(|window| window.1 <= cycle);
        self.merged.get(index).copied()
    }

    /// A timestamp lies in `[start, end)` of some window.
    fn contains(&self, cycle: u64) -> bool {
        self.first_ending_after(cycle)
            .is_some_and(|window| window.0 <= cycle)
    }

    /// The closed interval `[start, end]` overlaps some window: it starts
    /// before the window ends and ends at or after the window starts.
    fn overlaps(&self, start: u64, end: u64) -> bool {
        let (start, end) = (start.min(end), start.max(end));
        self.first_ending_after(start)
            .is_some_and(|window| window.0 <= end)
    }

    /// An interval that never closed overlaps every window ending after it began.
    fn overlaps_open(&self, start: u64) -> bool {
        self.merged.last().is_some_and(|window| start < window.1)
    }
}

/// Slice `source` to the given windows.
pub fn slice_trace(source: &[u8], options: &SliceOptions) -> Result<TraceSlice, SliceError> {
    slice_trace_with_config(
        source,
        options,
        crate::utrace_streams::StreamDecodeConfig {
            storage: crate::utrace_streams::StreamStorage::Memory,
            max_decoded_bytes: None,
        },
    )
}

/// Slice `source` to the given windows with explicit decoded-stream storage and
/// decoded-byte limits.
pub fn slice_trace_with_config(
    source: &[u8],
    options: &SliceOptions,
    stream_config: crate::utrace_streams::StreamDecodeConfig,
) -> Result<TraceSlice, SliceError> {
    #[cfg(not(target_arch = "wasm32"))]
    if stream_config.storage == crate::utrace_streams::StreamStorage::TempFiles {
        return streaming::slice_trace_streaming(source, options, stream_config.max_decoded_bytes);
    }
    let _ = WindowSet::new(&options.windows)?;
    let mut reader = Reader::new(source);
    let header = read_header(&mut reader)?;
    if header.protocol < 5 {
        return Err(SliceError::Trace(TraceError::new(
            TraceErrorKind::UnsupportedFormat,
            0,
            "Header.ProtocolVersion",
            format!(
                "slicing needs protocol 5 or newer, found {}",
                header.protocol
            ),
        )));
    }
    let header_len = usize::try_from(header.packet_stream_offset).unwrap();
    let decoded = crate::utrace::read_packets_with_config(&mut reader, stream_config)?;
    slice_trace_from_decoded(
        &source[..header_len],
        source.len() as u64,
        &header,
        &decoded,
        options,
    )
}

/// Slice an already-decoded trace transport, sharing a single decode pass with
/// `utrace_bundle`.
pub(crate) fn slice_trace_from_decoded(
    header_bytes: &[u8],
    source_bytes: u64,
    header: &crate::utrace::TraceHeader,
    decoded: &crate::utrace::DecodedStreams,
    options: &SliceOptions,
) -> Result<TraceSlice, SliceError> {
    let windows = WindowSet::new(&options.windows)?;
    if header.protocol < 5 {
        return Err(SliceError::Trace(TraceError::new(
            TraceErrorKind::UnsupportedFormat,
            0,
            "Header.ProtocolVersion",
            format!(
                "slicing needs protocol 5 or newer, found {}",
                header.protocol
            ),
        )));
    }
    let events = read_event_registry(header, &decoded.streams)?;
    let importants = read_known_important_events(header, &decoded.streams, &events, None)?;
    let prologue = importants.prologue.as_ref();
    let cycle_frequency = prologue
        .map(|prologue| prologue.cycle_frequency)
        .filter(|frequency| *frequency > 0);
    let context = SliceContext::new(
        &events,
        prologue.map(|prologue| prologue.start_cycle),
        cycle_frequency,
    );

    // Pass one: decide in the reader's dispatch order.
    let mut scan = Scan::new(&context, &windows);
    let registry = events
        .iter()
        .map(|event| (event.uid, event))
        .collect::<BTreeMap<_, _>>();
    dispatch_normal_events_with(
        &decoded.streams,
        &registry,
        decoded.summary.sync_count,
        |view| {
            let stream = decoded
                .streams
                .get(&view.thread_id)
                .expect("dispatched thread has a stream");
            let data_start = view.data.as_ptr() as usize - stream.as_ptr() as usize;
            scan.visit(
                view.thread_id,
                view.uid,
                view.data,
                u32::try_from(data_start).expect("dispatch bounds data offsets to u32"),
                view.serial.map(|serial| serial.raw()),
                view.scope_cycle,
            )
        },
    )?;
    let (plans, mut serials, mut report) = scan.finish();
    serials.freeze();

    // Pass two: rewrite each normal thread stream in physical order.
    let mut rewrite = Rewrite {
        context: &context,
        serials: &serials,
        report: &mut report,
        type_counters: vec![TypeCounters::default(); context.kinds.len()],
        wrapper_bytes: 0,
        moved: ThreadOutput::default(),
    };
    let mut normal = BTreeMap::new();
    let mut plans = plans;
    for (&thread_id, stream) in &decoded.streams {
        if thread_id <= 1 {
            continue;
        }
        let plan = plans.remove(&thread_id).unwrap_or_default();
        let output = rewrite.thread(stream, plan)?;
        if !output.bytes.is_empty() {
            normal.insert(thread_id, output);
        }
    }
    let type_counters = std::mem::take(&mut rewrite.type_counters);
    let wrapper_bytes = rewrite.wrapper_bytes;
    // The dispatcher drains leading unsynced events thread by thread, lowest
    // id first, so the first normal thread's prefix precedes every use.
    let mut moved = std::mem::take(&mut rewrite.moved);
    if let Some(first) = decoded
        .streams
        .keys()
        .copied()
        .find(|thread_id| *thread_id > 1)
    {
        if let Some(output) = normal.remove(&first) {
            moved.append(output);
        }
        if !moved.bytes.is_empty() {
            normal.insert(first, moved);
        }
    }

    let important = decoded
        .streams
        .iter()
        .filter(|(thread_id, _)| **thread_id <= 1)
        .map(|(thread_id, stream)| (*thread_id, stream.as_slice().to_vec()))
        .collect::<BTreeMap<_, _>>();
    let definitions = important.values().map(|stream| stream.len() as u64).sum();
    let (bytes, framing, savings) = PacketWriter::new(header_bytes, options.packet_compression)
        .write_streams(&important, &normal, decoded.summary.sync_count)?;

    report.windows = windows
        .merged
        .iter()
        .map(|&(start_cycle, end_cycle)| SliceWindow {
            start_cycle,
            end_cycle,
        })
        .collect();
    report.input_bytes = source_bytes;
    report.output_bytes = bytes.len() as u64;
    report.packet_compression = options.packet_compression;
    report.cycle_frequency = cycle_frequency;
    report.output_breakdown = SliceByteBreakdown {
        header: header_bytes.len() as u64,
        definitions,
        packet_framing: framing,
        compression_savings: savings,
        other: wrapper_bytes,
        ..SliceByteBreakdown::default()
    };
    finish_report(&mut report, &context, &events, &type_counters);
    Ok(TraceSlice { bytes, report })
}

/// Declarations resolved once for both passes.
struct SliceContext<'a> {
    events_by_uid: Vec<Option<&'a EventTypeInfo>>,
    kinds: Vec<SliceEventKind>,
    layouts: Vec<Option<NormalEventLayout>>,
    /// Aux field index of `CpuProfiler.EventBatchV3.Data`, per uid.
    batch_data_field: Vec<u8>,
    prologue_start: Option<u64>,
    slack: u64,
}

impl<'a> SliceContext<'a> {
    fn new(
        events: &'a [EventTypeInfo],
        prologue_start: Option<u64>,
        frequency: Option<u64>,
    ) -> Self {
        let max_uid = events.iter().map(|event| event.uid).max().unwrap_or(0);
        let len = usize::from(max_uid) + 1;
        let mut events_by_uid = vec![None; len];
        let mut kinds = vec![SliceEventKind::Keep(SliceEventClass::Fallback); len];
        let mut batch_data_field = vec![0; len];
        for event in events {
            let uid = usize::from(event.uid);
            events_by_uid[uid] = Some(event);
            kinds[uid] = classify(event);
            if let Some(index) = event.fields.iter().position(|field| field.name == "Data") {
                batch_data_field[uid] = u8::try_from(index).unwrap_or(u8::MAX);
            }
        }
        let registry = events
            .iter()
            .map(|event| (event.uid, event))
            .collect::<BTreeMap<_, _>>();
        Self {
            events_by_uid,
            kinds,
            layouts: normal_event_layouts(&registry),
            batch_data_field,
            prologue_start,
            slack: preamble_slack(frequency),
        }
    }

    const fn clock(&self, base_cycle: u64) -> BatchClock {
        BatchClock {
            base_cycle,
            slack: self.slack,
        }
    }

    fn event(&self, uid: u16) -> Result<(&'a EventTypeInfo, SliceEventKind), TraceError> {
        let index = usize::from(uid);
        match self.events_by_uid.get(index).copied().flatten() {
            Some(event) => Ok((event, self.kinds[index])),
            None => Err(TraceError::new(
                TraceErrorKind::MalformedData,
                0,
                "Events.Uid",
                format!("normal event uid {uid} has no declaration"),
            )),
        }
    }
}

/// A normal event identified by its thread and payload offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EventRef {
    thread_id: u16,
    data_start: u32,
    /// Dispatch ordinal of a synced event; `None` for unsynced events.
    ordinal: Option<u32>,
}

/// Marks a kept event without a dispatch ordinal.
const NO_ORDINAL: u32 = u32::MAX;

/// An event waiting for the other half of its interval.
#[derive(Clone, Copy, Debug)]
struct OpenEvent {
    event: EventRef,
    cycle: u64,
}

#[derive(Debug)]
struct OpenWrapper {
    clock: ScopeClock,
    enter_cycle: Option<u64>,
    scoped: Option<EventRef>,
}

/// Time base of a scope wrapper's timestamps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScopeClock {
    /// `EnterScope`/`LeaveScope` carry no timestamp.
    Untimed,
    /// `_TA` scopes carry absolute cycles.
    Absolute,
    /// `_TB` scopes carry cycles relative to the trace's `StartCycle`.
    SinceStart,
}

impl ScopeClock {
    const fn for_uid(uid: u16) -> Self {
        match uid {
            6 | 7 => Self::Absolute,
            8 | 9 => Self::SinceStart,
            _ => Self::Untimed,
        }
    }
}

/// A scope-timed event, decided once the trace start cycle is known.
#[derive(Clone, Copy, Debug)]
struct ScopedCandidate {
    event: EventRef,
    clock: ScopeClock,
    enter: u64,
    leave: Option<u64>,
}

#[derive(Debug, Default)]
struct ThreadScan {
    /// `(payload offset, dispatch ordinal or NO_ORDINAL)` of kept events.
    kept: Vec<(u32, u32)>,
    front: Vec<u32>,
    cpu: CpuThreadScan,
    wrappers: Vec<OpenWrapper>,
    pending_scope: bool,
}

#[derive(Debug, Default)]
struct ThreadPlan {
    kept: Vec<(u32, u32)>,
    front: Vec<u32>,
    cpu: CpuThreadPlan,
}

#[derive(Debug, Default)]
struct MetadataDefinitions {
    first: Option<EventRef>,
    extra: Vec<EventRef>,
    referenced: bool,
}

#[derive(Debug)]
struct OpenWork {
    begin: OpenEvent,
    stats: Vec<EventRef>,
}

#[derive(Debug, Default)]
struct GpuQueueScan {
    breadcrumbs: Vec<OpenEvent>,
    work: Vec<OpenWork>,
    last_timestamp: Option<u64>,
}

struct Scan<'c, 'a> {
    context: &'c SliceContext<'a>,
    windows: &'c WindowSet,
    threads: FxHashMap<u16, ThreadScan>,
    serials: SerialRenumbering,
    metadata: FxHashMap<u32, MetadataDefinitions>,
    metadata_uses: Vec<MetadataUse>,
    gpu_queues: FxHashMap<u32, GpuQueueScan>,
    regions_by_name: FxHashMap<String, Vec<OpenEvent>>,
    regions_by_id: FxHashMap<u64, OpenEvent>,
    csv_open: FxHashMap<(u16, u64), Vec<OpenEvent>>,
    frames_open: FxHashMap<u8, OpenEvent>,
    scoped_candidates: Vec<ScopedCandidate>,
    /// `$Trace.NewTrace` start cycle when it is written in a normal stream.
    trace_start: Option<u64>,
    report: SliceReport,
    pairs: BTreeMap<PairFamily, PairFamilyReport>,
}

impl<'c, 'a> Scan<'c, 'a> {
    fn new(context: &'c SliceContext<'a>, windows: &'c WindowSet) -> Self {
        Self {
            context,
            windows,
            threads: FxHashMap::default(),
            serials: SerialRenumbering::new(),
            metadata: FxHashMap::default(),
            metadata_uses: Vec::new(),
            gpu_queues: FxHashMap::default(),
            regions_by_name: FxHashMap::default(),
            regions_by_id: FxHashMap::default(),
            csv_open: FxHashMap::default(),
            frames_open: FxHashMap::default(),
            scoped_candidates: Vec::new(),
            trace_start: None,
            report: SliceReport::default(),
            pairs: PAIR_FAMILIES
                .iter()
                .map(|family| {
                    (
                        *family,
                        PairFamilyReport {
                            family: Some(*family),
                            ..PairFamilyReport::default()
                        },
                    )
                })
                .collect(),
        }
    }

    fn keep(&mut self, event: EventRef) {
        self.threads
            .entry(event.thread_id)
            .or_default()
            .kept
            .push((event.data_start, event.ordinal.unwrap_or(NO_ORDINAL)));
        if let Some(ordinal) = event.ordinal {
            self.serials.keep(ordinal);
        }
    }

    fn keep_if(&mut self, keep: bool, event: EventRef) {
        if keep {
            self.keep(event);
        }
    }

    /// Keep or drop both halves of a completed pair.
    fn resolve_pair(&mut self, family: PairFamily, begin: OpenEvent, end: OpenEvent) {
        let keep = self.windows.overlaps(begin.cycle, end.cycle);
        let counters = self
            .pairs
            .get_mut(&family)
            .expect("all families are tracked");
        if keep {
            counters.kept += 1;
            self.keep(begin.event);
            self.keep(end.event);
        } else {
            counters.dropped += 1;
        }
    }

    fn resolve_open(&mut self, family: PairFamily, begin: OpenEvent) -> bool {
        let keep = self.windows.overlaps_open(begin.cycle);
        let counters = self
            .pairs
            .get_mut(&family)
            .expect("all families are tracked");
        if keep {
            counters.open_kept += 1;
            self.keep(begin.event);
        } else {
            counters.open_dropped += 1;
        }
        keep
    }

    fn unmatched_end(&mut self, family: PairFamily) {
        self.pairs
            .get_mut(&family)
            .expect("all families are tracked")
            .unmatched_ends_dropped += 1;
    }

    fn visit(
        &mut self,
        thread_id: u16,
        uid: u16,
        data: &[u8],
        data_start: u32,
        serial: Option<u32>,
        scope_cycle: Option<u64>,
    ) -> Result<(), TraceError> {
        let event = EventRef {
            thread_id,
            data_start,
            ordinal: serial.map(|_| self.serials.next_ordinal()),
        };
        self.visit_with_event(event, uid, data, scope_cycle)
    }

    fn visit_with_event(
        &mut self,
        event: EventRef,
        uid: u16,
        data: &[u8],
        scope_cycle: Option<u64>,
    ) -> Result<(), TraceError> {
        let thread_id = event.thread_id;
        match uid {
            4 | 6 | 8 => {
                let thread = self.threads.entry(thread_id).or_default();
                thread.wrappers.push(OpenWrapper {
                    clock: ScopeClock::for_uid(uid),
                    enter_cycle: decode_known_scope_cycle(uid, data),
                    scoped: None,
                });
                thread.pending_scope = true;
                return Ok(());
            }
            5 | 7 | 9 => {
                let thread = self.threads.entry(thread_id).or_default();
                thread.pending_scope = false;
                if let Some(wrapper) = thread.wrappers.pop() {
                    self.resolve_wrapper(wrapper, decode_known_scope_leave_cycle(uid, data));
                }
                return Ok(());
            }
            0..=15 => return Ok(()),
            _ => {}
        }
        let was_pending = {
            let thread = self.threads.entry(thread_id).or_default();
            std::mem::take(&mut thread.pending_scope)
        };
        let (info, kind) = self.context.event(uid)?;
        match kind {
            SliceEventKind::Keep(_) => self.keep(event),
            SliceEventKind::TraceStart { start_cycle } => {
                self.keep(event);
                let start =
                    read_u64_field_with_layout(info, data, "StartCycle", 0, Some(start_cycle))?;
                self.trace_start.get_or_insert(start);
            }
            SliceEventKind::CpuBatch => self.scan_cpu_batch(info, event, data, scope_cycle)?,
            SliceEventKind::CpuMetadata { id } => {
                let metadata_id = read_u32_field_with_layout(info, data, "Id", 0, Some(id))?;
                let entry = self.metadata.entry(metadata_id).or_default();
                if entry.first.is_none() {
                    entry.first = Some(event);
                } else {
                    entry.extra.push(event);
                }
            }
            SliceEventKind::Point { cycle } => {
                let cycle = read_u64_field_with_layout(info, data, "Cycle", 0, Some(cycle))?;
                self.keep_if(self.windows.contains(cycle), event);
            }
            SliceEventKind::ScopeTimed => {
                let thread = self.threads.entry(thread_id).or_default();
                match thread.wrappers.last_mut() {
                    Some(wrapper) if was_pending => wrapper.scoped = Some(event),
                    _ => {
                        self.report.unwrapped_scope_events_kept += 1;
                        self.keep(event);
                    }
                }
            }
            SliceEventKind::Frame {
                begin,
                cycle,
                frame_type,
            } => {
                let cycle = read_u64_field_with_layout(info, data, "Cycle", 0, Some(cycle))?;
                let frame_type = fixed_u8(info, data, "FrameType", frame_type)?;
                let marker = OpenEvent { event, cycle };
                if begin {
                    if let Some(previous) = self.frames_open.insert(frame_type, marker) {
                        // A begin that was never ended stands as a point.
                        self.keep_if(self.windows.contains(previous.cycle), previous.event);
                    }
                } else if let Some(open) = self.frames_open.remove(&frame_type) {
                    self.resolve_pair(PairFamily::Frame, open, marker);
                } else {
                    // Readers attach a stray end to the latest frame; keep it
                    // when it is itself inside a window.
                    self.unmatched_end(PairFamily::Frame);
                    self.keep_if(self.windows.contains(cycle), event);
                }
            }
            SliceEventKind::GpuBreadcrumb {
                begin,
                queue,
                timestamp,
            } => {
                let queue = read_u32_field_with_layout(info, data, "QueueId", 0, Some(queue))?;
                let timestamp =
                    read_u64_field_with_layout(info, data, "GPUTimestamp", 0, Some(timestamp))?;
                self.visit_gpu_breadcrumb(event, begin, queue, timestamp);
            }
            SliceEventKind::GpuWork {
                begin,
                queue,
                timestamp,
            } => {
                let queue = read_u32_field_with_layout(info, data, "QueueId", 0, Some(queue))?;
                let timestamp =
                    read_u64_field_with_layout(info, data, "GPUTimestamp", 0, Some(timestamp))?;
                self.visit_gpu_work(event, begin, queue, timestamp);
            }
            SliceEventKind::GpuWait { start, end } => {
                let start = read_u64_field_with_layout(info, data, "StartTime", 0, Some(start))?;
                let end = read_u64_field_with_layout(info, data, "EndTime", 0, Some(end))?;
                let keep = self.windows.overlaps(start, end);
                let counters = self
                    .pairs
                    .get_mut(&PairFamily::GpuWait)
                    .expect("all families are tracked");
                if keep {
                    counters.kept += 1;
                } else {
                    counters.dropped += 1;
                }
                self.keep_if(keep, event);
            }
            SliceEventKind::GpuStats { queue } => {
                let queue = read_u32_field_with_layout(info, data, "QueueId", 0, Some(queue))?;
                self.visit_gpu_stats(event, queue);
            }
            SliceEventKind::RegionByName { begin, cycle } => {
                let cycle = read_u64_field_with_layout(info, data, "Cycle", 0, Some(cycle))?;
                let aux = parse_protocol5_aux(data, event_data_size(info), 0)?;
                let name = optional_aux_text(info, &aux, "RegionName")?.unwrap_or_default();
                let marker = OpenEvent { event, cycle };
                if begin {
                    self.regions_by_name.entry(name).or_default().push(marker);
                } else if let Some(open) = self
                    .regions_by_name
                    .get_mut(&name)
                    .and_then(|stack| stack.pop())
                {
                    self.resolve_pair(PairFamily::Region, open, marker);
                } else {
                    self.unmatched_end(PairFamily::Region);
                }
            }
            SliceEventKind::RegionBeginWithId { cycle_and_id } => {
                let cycle =
                    read_u64_field_with_layout(info, data, "CycleAndId", 0, Some(cycle_and_id))?;
                if let Some(previous) = self.regions_by_id.insert(cycle, OpenEvent { event, cycle })
                {
                    // Readers overwrite a reused id; the old begin never closes.
                    self.resolve_open(PairFamily::Region, previous);
                }
            }
            SliceEventKind::RegionEndWithId { cycle, region_id } => {
                let cycle = read_u64_field_with_layout(info, data, "Cycle", 0, Some(cycle))?;
                let region_id =
                    read_u64_field_with_layout(info, data, "RegionId", 0, Some(region_id))?;
                match self.regions_by_id.remove(&region_id) {
                    Some(open) => {
                        self.resolve_pair(PairFamily::Region, open, OpenEvent { event, cycle });
                    }
                    None => self.unmatched_end(PairFamily::Region),
                }
            }
            SliceEventKind::CsvStat {
                begin,
                stat_id,
                cycle,
            } => {
                let stat_id = read_u64_field_with_layout(info, data, "StatId", 0, Some(stat_id))?;
                let cycle = read_u64_field_with_layout(info, data, "Cycle", 0, Some(cycle))?;
                let marker = OpenEvent { event, cycle };
                let stack = self.csv_open.entry((thread_id, stat_id)).or_default();
                if begin {
                    stack.push(marker);
                } else if let Some(open) = stack.pop() {
                    self.resolve_pair(PairFamily::CsvStat, open, marker);
                } else {
                    self.unmatched_end(PairFamily::CsvStat);
                }
            }
        }
        Ok(())
    }

    fn scan_cpu_batch(
        &mut self,
        info: &EventTypeInfo,
        event: EventRef,
        data: &[u8],
        scope_cycle: Option<u64>,
    ) -> Result<(), TraceError> {
        if event.ordinal.is_some() {
            // Synced batches keep their serial slot even when emptied.
            self.keep(event);
        }
        let Some(batch) = read_aux_bytes(info, data, "Data", 0)? else {
            return Ok(());
        };
        let base_cycle = scope_cycle.or(self.context.prologue_start).unwrap_or(0);
        let metadata = &self.metadata;
        let is_defined = |metadata_id: u32| {
            metadata
                .get(&metadata_id)
                .is_some_and(|definitions| definitions.first.is_some())
        };
        self.threads
            .entry(event.thread_id)
            .or_default()
            .cpu
            .scan_batch(
                &batch,
                self.context.clock(base_cycle),
                self.windows,
                &is_defined,
                &mut self.metadata_uses,
                &mut self.report.cpu,
            )?;
        self.record_metadata_uses();
        Ok(())
    }

    fn record_metadata_uses(&mut self) {
        for usage in self.metadata_uses.drain(..) {
            self.metadata
                .entry(usage.metadata_id)
                .or_default()
                .referenced = true;
        }
    }

    /// Untimed or undecodable wrappers give no time, so their event is kept;
    /// timed ones wait for the trace start cycle, which may be dispatched later.
    fn resolve_wrapper(&mut self, wrapper: OpenWrapper, leave: Option<u64>) {
        let Some(event) = wrapper.scoped else {
            return;
        };
        match (wrapper.clock, wrapper.enter_cycle) {
            (ScopeClock::Untimed, _) | (_, None) => {
                self.report.unwrapped_scope_events_kept += 1;
                self.keep(event);
            }
            (clock, Some(enter)) => self.scoped_candidates.push(ScopedCandidate {
                event,
                clock,
                enter,
                leave,
            }),
        }
    }

    fn resolve_scoped_candidates(&mut self) {
        let start = self
            .trace_start
            .or(self.context.prologue_start)
            .unwrap_or(0);
        for candidate in std::mem::take(&mut self.scoped_candidates) {
            let to_cycle = |value: u64| match candidate.clock {
                ScopeClock::SinceStart => start.saturating_add(value),
                ScopeClock::Absolute | ScopeClock::Untimed => value,
            };
            let begin = OpenEvent {
                event: candidate.event,
                cycle: to_cycle(candidate.enter),
            };
            match candidate.leave {
                Some(leave) => {
                    let keep = self.windows.overlaps(begin.cycle, to_cycle(leave));
                    let counters = self
                        .pairs
                        .get_mut(&PairFamily::ScopedEvent)
                        .expect("all families are tracked");
                    if keep {
                        counters.kept += 1;
                    } else {
                        counters.dropped += 1;
                    }
                    self.keep_if(keep, candidate.event);
                }
                None => {
                    self.resolve_open(PairFamily::ScopedEvent, begin);
                }
            }
        }
    }

    pub(super) fn visit_gpu_breadcrumb(
        &mut self,
        event: EventRef,
        begin: bool,
        queue: u32,
        timestamp: u64,
    ) {
        if timestamp == 0 {
            // Readers ignore these before touching the open stack.
            self.report.gpu_zero_timestamps_dropped += 1;
            return;
        }
        let state = self.gpu_queues.entry(queue).or_default();
        state.last_timestamp = Some(timestamp);
        let marker = OpenEvent {
            event,
            cycle: timestamp,
        };
        if begin {
            state.breadcrumbs.push(marker);
        } else if let Some(open) = state.breadcrumbs.pop() {
            self.resolve_pair(PairFamily::GpuBreadcrumb, open, marker);
        } else {
            self.unmatched_end(PairFamily::GpuBreadcrumb);
        }
    }

    pub(super) fn visit_gpu_work(
        &mut self,
        event: EventRef,
        begin: bool,
        queue: u32,
        timestamp: u64,
    ) {
        let state = self.gpu_queues.entry(queue).or_default();
        if timestamp != 0 {
            state.last_timestamp = Some(timestamp);
        }
        let marker = OpenEvent {
            event,
            cycle: timestamp,
        };
        if begin {
            state.work.push(OpenWork {
                begin: marker,
                stats: Vec::new(),
            });
        } else if let Some(open) = state.work.pop() {
            let keep = self.windows.overlaps(open.begin.cycle, timestamp);
            self.resolve_pair(PairFamily::GpuWork, open.begin, marker);
            for stats in open.stats {
                self.keep_if(keep, stats);
            }
        } else {
            self.unmatched_end(PairFamily::GpuWork);
        }
    }

    pub(super) fn visit_gpu_stats(&mut self, event: EventRef, queue: u32) {
        let state = self.gpu_queues.entry(queue).or_default();
        match state.work.last_mut() {
            Some(work) => work.stats.push(event),
            None => {
                let keep = state
                    .last_timestamp
                    .is_none_or(|cycle| self.windows.contains(cycle));
                self.report.gpu_stats_without_work += 1;
                self.keep_if(keep, event);
            }
        }
    }

    fn finish(mut self) -> (BTreeMap<u16, ThreadPlan>, SerialRenumbering, SliceReport) {
        // Intervals still open at end of trace.
        let thread_ids = self.threads.keys().copied().collect::<Vec<_>>();
        let mut any_coroutines = false;
        let mut plans = BTreeMap::new();
        for thread_id in thread_ids {
            let thread = self.threads.get_mut(&thread_id).expect("thread exists");
            let wrappers = std::mem::take(&mut thread.wrappers);
            any_coroutines |= thread.cpu.has_coroutines();
            let cpu =
                thread
                    .cpu
                    .finish(self.windows, &mut self.metadata_uses, &mut self.report.cpu);
            plans.insert(
                thread_id,
                ThreadPlan {
                    cpu,
                    ..ThreadPlan::default()
                },
            );
            for wrapper in wrappers {
                self.resolve_wrapper(wrapper, None);
            }
        }
        self.resolve_scoped_candidates();
        self.record_metadata_uses();
        for (_, queue) in std::mem::take(&mut self.gpu_queues) {
            for open in queue.breadcrumbs {
                self.resolve_open(PairFamily::GpuBreadcrumb, open);
            }
            for work in queue.work {
                let keep = self.resolve_open(PairFamily::GpuWork, work.begin);
                for stats in work.stats {
                    self.keep_if(keep, stats);
                }
            }
        }
        for open in std::mem::take(&mut self.regions_by_name)
            .into_values()
            .flatten()
            .chain(std::mem::take(&mut self.regions_by_id).into_values())
        {
            self.resolve_open(PairFamily::Region, open);
        }
        for open in std::mem::take(&mut self.csv_open).into_values().flatten() {
            self.resolve_open(PairFamily::CsvStat, open);
        }
        for open in std::mem::take(&mut self.frames_open).into_values() {
            self.resolve_open(PairFamily::Frame, open);
        }
        self.finish_metadata(any_coroutines);

        for (thread_id, thread) in &mut self.threads {
            let plan = plans.entry(*thread_id).or_default();
            plan.kept = std::mem::take(&mut thread.kept);
            plan.kept.sort_unstable();
            plan.kept.dedup();
            plan.front = std::mem::take(&mut thread.front);
            plan.front.sort_unstable();
        }
        self.report.pairs = self.pairs.into_values().collect();
        (plans, self.serials, self.report)
    }

    fn finish_metadata(&mut self, any_coroutines: bool) {
        let metadata = std::mem::take(&mut self.metadata);
        for (_, definitions) in metadata {
            let all = definitions
                .first
                .into_iter()
                .chain(definitions.extra.iter().copied());
            let count = u64::try_from(all.clone().count()).unwrap();
            if !(definitions.referenced || any_coroutines) {
                self.report.cpu.metadata_records_dropped += count;
                continue;
            }
            self.report.cpu.metadata_records_kept += count;
            let movable = !any_coroutines
                && definitions.extra.is_empty()
                && definitions
                    .first
                    .is_some_and(|first| first.ordinal.is_none());
            if movable {
                let first = definitions.first.expect("movable definition exists");
                self.threads
                    .entry(first.thread_id)
                    .or_default()
                    .front
                    .push(first.data_start);
                self.report.cpu.metadata_records_moved_to_front += 1;
            } else {
                if !definitions.extra.is_empty() {
                    self.report.cpu.metadata_ids_redefined += 1;
                }
                for definition in all {
                    self.keep(definition);
                }
            }
        }
    }
}

fn fixed_u8(
    event: &EventTypeInfo,
    data: &[u8],
    name: &str,
    layout: FixedFieldLayout,
) -> Result<u8, TraceError> {
    data.get(usize::from(layout.offset))
        .copied()
        .ok_or_else(|| {
            TraceError::new(
                TraceErrorKind::MalformedData,
                u64::from(layout.offset),
                format!("{}.{name}", event.event),
                "fixed field extends past event payload",
            )
        })
}

#[derive(Clone, Copy, Debug, Default)]
struct TypeCounters {
    kept: u64,
    dropped: u64,
    input_bytes: u64,
    output_bytes: u64,
}

/// An enter wrapper seen in pass two, emitted only with its scoped event.
#[derive(Debug)]
struct WrapperOut {
    start: usize,
    end: usize,
    uid: u16,
    cycle: Option<u64>,
    emitted: bool,
}

struct Rewrite<'r, 'a> {
    context: &'r SliceContext<'a>,
    serials: &'r SerialRenumbering,
    report: &'r mut SliceReport,
    type_counters: Vec<TypeCounters>,
    wrapper_bytes: u64,
    /// Metadata definitions lifted out of their threads, written first.
    moved: ThreadOutput,
}

impl Rewrite<'_, '_> {
    /// New serial for a kept event that carries one in the source.
    fn new_serial(
        &self,
        source_serial: Option<u32>,
        kept: Option<(u32, u32)>,
    ) -> Result<Option<u32>, TraceError> {
        source_serial
            .map(|_| {
                kept.and_then(|(_, ordinal)| self.serials.renumber(ordinal))
                    .ok_or_else(|| {
                        TraceError::new(
                            TraceErrorKind::MalformedData,
                            0,
                            "Events.Serial",
                            "kept event serial was not recorded in dispatch order",
                        )
                    })
            })
            .transpose()
    }

    fn thread(&mut self, stream: &[u8], plan: ThreadPlan) -> Result<ThreadOutput, TraceError> {
        let context = self.context;
        let mut main = ThreadOutput::default();
        let mut reader = Reader::new(stream);
        let mut kept = plan.kept.iter().copied().peekable();
        let mut front_kept = plan.front.iter().copied().peekable();
        let mut wrappers = Vec::<WrapperOut>::new();
        let mut pending_scope = false;
        let mut source_scope_cycles = Vec::<u64>::new();
        let mut output_scope_cycles = Vec::<u64>::new();
        let mut key = 0_u32;
        let mut cpu = CpuThreadWriter::default();
        let mut batch = Vec::new();
        let mut event_bytes = Vec::new();

        while reader.remaining() > 0 {
            let parsed = parse_protocol5_normal_event(&mut reader, &context.layouts)?;
            if parsed.uid == 3 {
                self.report.transport_events_dropped += 1;
                continue;
            }
            let mut end = parsed.total_end;
            if parsed.has_aux {
                end = consume_aux_chain(&mut reader, &context.layouts)?;
            }
            let payload = &stream[parsed.data_start..parsed.data_end];
            match parsed.uid {
                4 | 6 | 8 => {
                    let cycle = decode_known_scope_cycle(parsed.uid, payload);
                    if parsed.uid != 4 {
                        source_scope_cycles.extend(cycle);
                    }
                    wrappers.push(WrapperOut {
                        start: parsed.offset,
                        end,
                        uid: parsed.uid,
                        cycle,
                        emitted: false,
                    });
                    pending_scope = true;
                    continue;
                }
                5 | 7 | 9 => {
                    if parsed.uid != 5 {
                        source_scope_cycles.pop();
                    }
                    pending_scope = false;
                    if wrappers.pop().is_some_and(|wrapper| wrapper.emitted) {
                        if parsed.uid != 5 {
                            output_scope_cycles.pop();
                        }
                        main.begin_unit(key);
                        main.bytes.extend_from_slice(&stream[parsed.offset..end]);
                        self.wrapper_bytes += (end - parsed.offset) as u64;
                    } else {
                        self.report.transport_events_dropped += 1;
                    }
                    continue;
                }
                0..=15 => {
                    self.report.transport_events_dropped += 1;
                    continue;
                }
                _ => {}
            }
            let was_pending = std::mem::take(&mut pending_scope);
            let (info, kind) = context.event(parsed.uid)?;
            let data_start = u32::try_from(parsed.data_start).map_err(|_| {
                TraceError::new(
                    TraceErrorKind::ResourceLimit,
                    parsed.data_start as u64,
                    "Events.Data",
                    "normal event data offset exceeds u32",
                )
            })?;
            let header = &stream[parsed.offset..parsed.data_start];
            let source_len = (end - parsed.offset) as u64;
            let is_front = front_kept.next_if_eq(&data_start).is_some();
            let kept_entry = kept.next_if(|(offset, _)| *offset == data_start);
            let is_kept = kept_entry.is_some();
            let new_serial = if is_kept || kind == SliceEventKind::CpuBatch {
                self.new_serial(parsed.serial, kept_entry)?
            } else {
                None
            };

            event_bytes.clear();
            let keep = if kind == SliceEventKind::CpuBatch {
                let source_base = source_scope_cycles
                    .last()
                    .copied()
                    .or(context.prologue_start)
                    .unwrap_or(0);
                let output_base = match wrappers.last() {
                    Some(wrapper) if was_pending && !wrapper.emitted && wrapper.uid != 4 => {
                        wrapper.cycle
                    }
                    _ => None,
                }
                .or_else(|| output_scope_cycles.last().copied())
                .or(context.prologue_start)
                .unwrap_or(0);
                batch.clear();
                let written =
                    match read_aux_bytes(info, &stream[parsed.data_start..end], "Data", 0)? {
                        Some(data) => cpu.reencode_batch(
                            &data,
                            context.clock(source_base),
                            context.clock(output_base),
                            &plan.cpu,
                            &mut batch,
                            &mut self.report.cpu,
                        )?,
                        None => 0,
                    };
                if written > 0 || parsed.serial.is_some() {
                    push_event_header(&mut event_bytes, header, new_serial);
                    event_bytes.extend_from_slice(payload);
                    if !batch.is_empty() {
                        push_aux_field(
                            &mut event_bytes,
                            context.batch_data_field[usize::from(parsed.uid)],
                            &batch,
                        );
                    }
                    event_bytes.push(AUX_TERMINAL_RAW);
                    self.report.cpu.batches_out += 1;
                    true
                } else {
                    false
                }
            } else if is_front || is_kept {
                push_event_header(&mut event_bytes, header, new_serial);
                event_bytes.extend_from_slice(&stream[parsed.data_start..end]);
                true
            } else {
                false
            };

            let counters = &mut self.type_counters[usize::from(parsed.uid)];
            counters.input_bytes += source_len;
            if !keep {
                counters.dropped += 1;
                continue;
            }
            counters.kept += 1;
            counters.output_bytes += event_bytes.len() as u64;
            if is_front {
                self.moved.begin_unit(0);
                self.moved.bytes.extend_from_slice(&event_bytes);
                continue;
            }
            if was_pending {
                if let Some(wrapper) = wrappers.last_mut().filter(|wrapper| !wrapper.emitted) {
                    wrapper.emitted = true;
                    if wrapper.uid != 4 {
                        output_scope_cycles.extend(wrapper.cycle);
                    }
                    main.begin_unit(key);
                    main.bytes
                        .extend_from_slice(&stream[wrapper.start..wrapper.end]);
                    self.wrapper_bytes += (wrapper.end - wrapper.start) as u64;
                }
            }
            if let Some(serial) = new_serial {
                key = serial;
            }
            main.begin_unit(key);
            main.bytes.extend_from_slice(&event_bytes);
        }
        Ok(main)
    }
}

/// Consume `AuxData` blocks up to the terminal, returning the chain end.
fn consume_aux_chain(
    reader: &mut Reader<'_>,
    layouts: &[Option<NormalEventLayout>],
) -> Result<usize, TraceError> {
    const MAX_AUX_CHAIN: u32 = 64_000;
    for _ in 0..MAX_AUX_CHAIN {
        let aux = parse_protocol5_normal_event(reader, layouts)?;
        match aux.uid {
            1 => {}
            3 => return Ok(aux.total_end),
            uid => {
                return Err(TraceError::new(
                    TraceErrorKind::MalformedData,
                    aux.offset as u64,
                    "Events.Aux",
                    format!("expected AuxData/AuxDataTerminal, got uid {uid}"),
                ));
            }
        }
    }
    Err(TraceError::new(
        TraceErrorKind::ResourceLimit,
        reader.tell(),
        "Events.Aux",
        "aux event chain exceeded 64000 events",
    ))
}

fn finish_report(
    report: &mut SliceReport,
    context: &SliceContext<'_>,
    events: &[EventTypeInfo],
    counters: &[TypeCounters],
) {
    let mut unpaired = Vec::new();
    for event in events {
        let counter = counters
            .get(usize::from(event.uid))
            .copied()
            .unwrap_or_default();
        if counter.kept == 0 && counter.dropped == 0 {
            continue;
        }
        let class = context.kinds[usize::from(event.uid)].class();
        report.events_kept += counter.kept;
        report.events_dropped += counter.dropped;
        match byte_category(event) {
            ByteCategory::Cpu => report.output_breakdown.cpu += counter.output_bytes,
            ByteCategory::Gpu => report.output_breakdown.gpu += counter.output_bytes,
            ByteCategory::Other => report.output_breakdown.other += counter.output_bytes,
        }
        if class == SliceEventClass::Fallback {
            report
                .fallback_event_types
                .push(format!("{}.{}", event.logger, event.event));
        }
        if classify::is_unpaired_begin_end_family(event) && counter.dropped > 0 {
            unpaired.push(format!("{}.{}", event.logger, event.event));
        }
        report.event_types.push(SliceEventTypeReport {
            uid: event.uid,
            logger: event.logger.clone(),
            event: event.event.clone(),
            class,
            kept: counter.kept,
            dropped: counter.dropped,
            input_bytes: counter.input_bytes,
            output_bytes: counter.output_bytes,
        });
    }
    report
        .event_types
        .sort_by_key(|event| std::cmp::Reverse(event.input_bytes));
    let cpu = &report.cpu;
    let mut notes = Vec::new();
    if !unpaired.is_empty() {
        notes.push(format!(
            "begin/end events sliced as timed points, so partners outside the windows are dropped: {}",
            unpaired.join(", ")
        ));
    }
    if cpu.rebased_scopes_not_preserved > 0 {
        notes.push(format!(
            "{} kept CPU scopes are shifted by the reader's preamble rebase in the source; the slice keeps their recorded start",
            cpu.rebased_scopes_not_preserved
        ));
    }
    if cpu.reencode_mismatches > 0 {
        notes.push(format!(
            "{} re-encoded CPU records may decode to a different cycle",
            cpu.reencode_mismatches
        ));
    }
    if cpu.metadata_ids_redefined > 0 {
        notes.push(format!(
            "{} CPU metadata ids are defined more than once; their records stay in place, so which definition a scope sees can differ",
            cpu.metadata_ids_redefined
        ));
    }
    if cpu.metadata_scopes_unresolved_in_source > 0 {
        notes.push(format!(
            "{} kept CPU metadata scopes begin before their metadata record in the source's dispatch order; the slice defines metadata first",
            cpu.metadata_scopes_unresolved_in_source
        ));
    }
    if cpu.coroutine_threads_kept_whole > 0 {
        notes.push(format!(
            "{} threads with CPU coroutine records are kept whole, with all CPU metadata",
            cpu.coroutine_threads_kept_whole
        ));
    }
    if report.gpu_stats_without_work > 0 {
        notes.push(format!(
            "{} GPU stats events outside open GPU work were kept by their queue's last timestamp",
            report.gpu_stats_without_work
        ));
    }
    if !report.fallback_event_types.is_empty() {
        notes.push(format!(
            "{} unclassified event types were kept whole",
            report.fallback_event_types.len()
        ));
    }
    notes.push(
        "provider totals (scope counts, counter histories, log counts, metadata-stack save/restore context) describe only the kept windows".to_owned(),
    );
    report.not_preserved.extend(notes);
}

#[cfg(test)]
mod tests;
