//! True streaming trace slicer (M3): zero temporary per-thread stream files.
//!
//! - Pass 0 (important-only, skips all normal-thread decompression) collects
//!   `important_streams` (threads 0 and 1), event declarations, and prologue.
//! - Pass 1 streams normal-thread events directly into `Scan`, buffering only
//!   tiny cross-thread paired events (`Frame`, `Gpu*`, `Region*`) to replay in
//!   unwrapped serial order before freezing `SerialRenumbering`.
//! - Pass 2 streams normal-thread events directly into per-thread `Rewrite`
//!   state and writes `slice.utrace`.

use std::collections::BTreeMap;

use crate::utrace::{
    TraceError, TraceErrorKind, decode_new_trace, read_aux_bytes, read_u32_field_with_layout,
    read_u64_field_with_layout,
};
use crate::utrace_dispatch::TraceSerial;
use crate::utrace_framing::decode_known_scope_cycle;
use crate::utrace_transport::{
    PacketEventSink, StreamTraceOptions, StreamedNormalEvent, stream_trace,
};

use super::classify::SliceEventKind;
use super::cpu::CpuThreadWriter;
use super::writer::{
    AUX_TERMINAL_RAW, PacketWriter, SerialRenumbering, SliceByteBreakdown, ThreadOutput,
    push_aux_field, push_event_header,
};
use super::{
    EventRef, Scan, SliceContext, SliceError, SliceOptions, SliceReport, SliceWindow, ThreadPlan,
    TraceSlice, TypeCounters, WindowSet, finish_report,
};

#[derive(Default)]
struct ImportantOnlySink {
    header_bytes: Vec<u8>,
    prologue_start: Option<u64>,
    cycle_frequency: Option<u64>,
}

impl PacketEventSink for ImportantOnlySink {
    fn on_header(
        &mut self,
        header: &crate::utrace::TraceHeader,
        header_bytes: &[u8],
    ) -> Result<(), TraceError> {
        if header.protocol < 5 {
            return Err(TraceError::new(
                TraceErrorKind::UnsupportedFormat,
                0,
                "Header.ProtocolVersion",
                format!(
                    "slicing needs protocol 5 or newer, found {}",
                    header.protocol
                ),
            ));
        }
        self.header_bytes = header_bytes.to_vec();
        Ok(())
    }

    fn wants_thread(&self, _thread_id: u16) -> bool {
        // `$Trace.NewTrace` may arrive in an early normal-thread packet; once
        // seen, skip decompressing all remaining normal-thread packets.
        self.prologue_start.is_none()
    }

    fn on_important_event(
        &mut self,
        _thread_id: u16,
        uid: u16,
        stream_offset: usize,
        data: &[u8],
        registry: &BTreeMap<u16, crate::utrace::EventTypeInfo>,
    ) -> Result<(), TraceError> {
        if let Some(event) = registry.get(&uid)
            && event.logger == "$Trace"
            && event.event == "NewTrace"
            && self.prologue_start.is_none()
        {
            let prologue = decode_new_trace(event, data, (stream_offset + 4) as u64)?;
            self.prologue_start = Some(prologue.start_cycle);
            self.cycle_frequency =
                (prologue.cycle_frequency > 0).then_some(prologue.cycle_frequency);
        }
        Ok(())
    }

    fn on_normal_event(
        &mut self,
        view: StreamedNormalEvent<'_>,
        registry: &BTreeMap<u16, crate::utrace::EventTypeInfo>,
    ) -> Result<(), TraceError> {
        if self.prologue_start.is_none()
            && let Some(event) = registry.get(&view.uid)
            && event.logger == "$Trace"
            && event.event == "NewTrace"
        {
            let prologue = decode_new_trace(event, view.data, 0)?;
            self.prologue_start = Some(prologue.start_cycle);
            self.cycle_frequency =
                (prologue.cycle_frequency > 0).then_some(prologue.cycle_frequency);
        }
        Ok(())
    }
}

const NO_U32: u32 = u32::MAX;

#[repr(u8)]
#[derive(Clone, Copy)]
enum DeferredGpuKind {
    BreadcrumbBegin,
    BreadcrumbEnd,
    WorkBegin,
    WorkEnd,
    Stats,
}

/// Compact 32-byte representation for cross-thread GPU events deferred until
/// Pass 1 finishes so they can be replayed in serial order without per-event
/// heap allocations.
#[derive(Clone, Copy)]
struct DeferredGpuEvent {
    timestamp: u64,
    data_start: u32,
    ordinal: u32,
    serial: u32,
    queue: u32,
    thread_id: u16,
    kind: DeferredGpuKind,
}

struct DeferredCrossThread {
    event: EventRef,
    uid: u16,
    serial: Option<TraceSerial>,
    scope_cycle: Option<u64>,
    data: Vec<u8>,
}

struct ScanStreamingSink<'c, 'a> {
    context: &'c SliceContext<'a>,
    scan: Scan<'c, 'a>,
    deferred: Vec<DeferredCrossThread>,
    deferred_gpu: Vec<DeferredGpuEvent>,
}

fn is_cross_thread_paired(kind: SliceEventKind) -> bool {
    matches!(
        kind,
        SliceEventKind::Frame { .. }
            | SliceEventKind::RegionByName { .. }
            | SliceEventKind::RegionBeginWithId { .. }
            | SliceEventKind::RegionEndWithId { .. }
    )
}

impl PacketEventSink for ScanStreamingSink<'_, '_> {
    fn on_normal_event(
        &mut self,
        view: StreamedNormalEvent<'_>,
        _registry: &BTreeMap<u16, crate::utrace::EventTypeInfo>,
    ) -> Result<(), TraceError> {
        let data_start = u32::try_from(view.data_start).map_err(|_| {
            TraceError::new(
                TraceErrorKind::ResourceLimit,
                view.data_start as u64,
                "Events.Data",
                "normal event data offset exceeds u32",
            )
        })?;
        let ordinal = view
            .serial
            .map(|serial| self.scan.serials.next_ordinal_with_raw(serial.raw()));
        let event_ref = EventRef {
            thread_id: view.thread_id,
            data_start,
            ordinal,
        };
        if view.uid >= 16
            && let Ok((info, kind)) = self.context.event(view.uid)
        {
            match kind {
                SliceEventKind::GpuBreadcrumb {
                    begin,
                    queue,
                    timestamp,
                } => {
                    let queue =
                        read_u32_field_with_layout(info, view.data, "QueueId", 0, Some(queue))?;
                    let timestamp = read_u64_field_with_layout(
                        info,
                        view.data,
                        "GPUTimestamp",
                        0,
                        Some(timestamp),
                    )?;
                    self.deferred_gpu.push(DeferredGpuEvent {
                        timestamp,
                        data_start,
                        ordinal: ordinal.unwrap_or(NO_U32),
                        serial: view.serial.map_or(NO_U32, TraceSerial::raw),
                        queue,
                        thread_id: view.thread_id,
                        kind: if begin {
                            DeferredGpuKind::BreadcrumbBegin
                        } else {
                            DeferredGpuKind::BreadcrumbEnd
                        },
                    });
                    return Ok(());
                }
                SliceEventKind::GpuWork {
                    begin,
                    queue,
                    timestamp,
                } => {
                    let queue =
                        read_u32_field_with_layout(info, view.data, "QueueId", 0, Some(queue))?;
                    let timestamp = read_u64_field_with_layout(
                        info,
                        view.data,
                        "GPUTimestamp",
                        0,
                        Some(timestamp),
                    )?;
                    self.deferred_gpu.push(DeferredGpuEvent {
                        timestamp,
                        data_start,
                        ordinal: ordinal.unwrap_or(NO_U32),
                        serial: view.serial.map_or(NO_U32, TraceSerial::raw),
                        queue,
                        thread_id: view.thread_id,
                        kind: if begin {
                            DeferredGpuKind::WorkBegin
                        } else {
                            DeferredGpuKind::WorkEnd
                        },
                    });
                    return Ok(());
                }
                SliceEventKind::GpuStats { queue } => {
                    let queue =
                        read_u32_field_with_layout(info, view.data, "QueueId", 0, Some(queue))?;
                    self.deferred_gpu.push(DeferredGpuEvent {
                        timestamp: 0,
                        data_start,
                        ordinal: ordinal.unwrap_or(NO_U32),
                        serial: view.serial.map_or(NO_U32, TraceSerial::raw),
                        queue,
                        thread_id: view.thread_id,
                        kind: DeferredGpuKind::Stats,
                    });
                    return Ok(());
                }
                _ if is_cross_thread_paired(kind) => {
                    self.deferred.push(DeferredCrossThread {
                        event: event_ref,
                        uid: view.uid,
                        serial: view.serial,
                        scope_cycle: view.scope_cycle,
                        data: view.data.to_vec(),
                    });
                    return Ok(());
                }
                _ => {}
            }
        }
        self.scan
            .visit_with_event(event_ref, view.uid, view.data, view.scope_cycle)
    }
}

struct StreamingWrapperOut {
    raw: Vec<u8>,
    uid: u16,
    cycle: Option<u64>,
    emitted: bool,
}

struct ThreadRewriteState {
    kept: Vec<(u32, u32)>,
    kept_idx: usize,
    front: Vec<u32>,
    front_idx: usize,
    plan_cpu: super::cpu::CpuThreadPlan,
    wrappers: Vec<StreamingWrapperOut>,
    pending_scope: bool,
    source_scope_cycles: Vec<u64>,
    output_scope_cycles: Vec<u64>,
    key: u32,
    cpu: CpuThreadWriter,
    main: ThreadOutput,
    moved: ThreadOutput,
}

impl ThreadRewriteState {
    fn from_plan(plan: ThreadPlan) -> Self {
        Self {
            kept: plan.kept,
            kept_idx: 0,
            front: plan.front,
            front_idx: 0,
            plan_cpu: plan.cpu,
            wrappers: Vec::new(),
            pending_scope: false,
            source_scope_cycles: Vec::new(),
            output_scope_cycles: Vec::new(),
            key: 0,
            cpu: CpuThreadWriter::default(),
            main: ThreadOutput::default(),
            moved: ThreadOutput::default(),
        }
    }
}

struct RewriteStreamingSink<'r, 'a> {
    context: &'r SliceContext<'a>,
    serials: &'r SerialRenumbering,
    report: &'r mut SliceReport,
    type_counters: Vec<TypeCounters>,
    wrapper_bytes: u64,
    plans: BTreeMap<u16, ThreadPlan>,
    threads: BTreeMap<u16, ThreadRewriteState>,
    batch: Vec<u8>,
    event_bytes: Vec<u8>,
}

impl PacketEventSink for RewriteStreamingSink<'_, '_> {
    fn on_normal_event(
        &mut self,
        view: StreamedNormalEvent<'_>,
        _registry: &BTreeMap<u16, crate::utrace::EventTypeInfo>,
    ) -> Result<(), TraceError> {
        let context = self.context;
        let state = self.threads.entry(view.thread_id).or_insert_with(|| {
            ThreadRewriteState::from_plan(self.plans.remove(&view.thread_id).unwrap_or_default())
        });

        if view.uid == 3 {
            self.report.transport_events_dropped += 1;
            return Ok(());
        }

        let rel_data_start = view.data_start - view.stream_offset;
        let payload = &view.raw_event[rel_data_start..view.main_data_end];
        match view.uid {
            4 | 6 | 8 => {
                let cycle = decode_known_scope_cycle(view.uid, payload);
                if view.uid != 4 {
                    state.source_scope_cycles.extend(cycle);
                }
                state.wrappers.push(StreamingWrapperOut {
                    raw: view.raw_event.to_vec(),
                    uid: view.uid,
                    cycle,
                    emitted: false,
                });
                state.pending_scope = true;
                return Ok(());
            }
            5 | 7 | 9 => {
                if view.uid != 5 {
                    state.source_scope_cycles.pop();
                }
                state.pending_scope = false;
                if state.wrappers.pop().is_some_and(|wrapper| wrapper.emitted) {
                    if view.uid != 5 {
                        state.output_scope_cycles.pop();
                    }
                    state.main.begin_unit(state.key);
                    state.main.bytes.extend_from_slice(view.raw_event);
                    self.wrapper_bytes += view.raw_event.len() as u64;
                } else {
                    self.report.transport_events_dropped += 1;
                }
                return Ok(());
            }
            0..=15 => {
                self.report.transport_events_dropped += 1;
                return Ok(());
            }
            _ => {}
        }

        let was_pending = std::mem::take(&mut state.pending_scope);
        let (info, kind) = context.event(view.uid)?;
        let data_start = u32::try_from(view.data_start).map_err(|_| {
            TraceError::new(
                TraceErrorKind::ResourceLimit,
                view.data_start as u64,
                "Events.Data",
                "normal event data offset exceeds u32",
            )
        })?;
        let header = &view.raw_event[..rel_data_start];
        let source_len = view.raw_event.len() as u64;

        let is_front = if state.front.get(state.front_idx) == Some(&data_start) {
            state.front_idx += 1;
            true
        } else {
            false
        };
        let kept_entry = if state
            .kept
            .get(state.kept_idx)
            .is_some_and(|&(offset, _)| offset == data_start)
        {
            let entry = state.kept[state.kept_idx];
            state.kept_idx += 1;
            Some(entry)
        } else {
            None
        };
        let is_kept = kept_entry.is_some();
        let serials = self.serials;
        let new_serial = if is_kept || kind == SliceEventKind::CpuBatch {
            view.serial
                .map(|_| {
                    kept_entry
                        .and_then(|(_, ordinal)| serials.renumber(ordinal))
                        .ok_or_else(|| {
                            TraceError::new(
                                TraceErrorKind::MalformedData,
                                0,
                                "Events.Serial",
                                "kept event serial was not recorded in dispatch order",
                            )
                        })
                })
                .transpose()?
        } else {
            None
        };

        self.event_bytes.clear();
        let keep = if kind == SliceEventKind::CpuBatch {
            let source_base = state
                .source_scope_cycles
                .last()
                .copied()
                .or(context.prologue_start)
                .unwrap_or(0);
            let output_base = match state.wrappers.last() {
                Some(wrapper) if was_pending && !wrapper.emitted && wrapper.uid != 4 => {
                    wrapper.cycle
                }
                _ => None,
            }
            .or_else(|| state.output_scope_cycles.last().copied())
            .or(context.prologue_start)
            .unwrap_or(0);
            self.batch.clear();
            let written = match read_aux_bytes(info, view.data, "Data", 0)? {
                Some(data) => state.cpu.reencode_batch(
                    &data,
                    context.clock(source_base),
                    context.clock(output_base),
                    &state.plan_cpu,
                    &mut self.batch,
                    &mut self.report.cpu,
                )?,
                None => 0,
            };
            if written > 0 || view.serial.is_some() {
                push_event_header(&mut self.event_bytes, header, new_serial);
                self.event_bytes.extend_from_slice(payload);
                if !self.batch.is_empty() {
                    push_aux_field(
                        &mut self.event_bytes,
                        context.batch_data_field[usize::from(view.uid)],
                        &self.batch,
                    );
                }
                self.event_bytes.push(AUX_TERMINAL_RAW);
                self.report.cpu.batches_out += 1;
                true
            } else {
                false
            }
        } else if is_front || is_kept {
            push_event_header(&mut self.event_bytes, header, new_serial);
            self.event_bytes.extend_from_slice(view.data);
            true
        } else {
            false
        };

        let counters = &mut self.type_counters[usize::from(view.uid)];
        counters.input_bytes += source_len;
        if !keep {
            counters.dropped += 1;
            return Ok(());
        }
        counters.kept += 1;
        counters.output_bytes += self.event_bytes.len() as u64;
        if is_front {
            state.moved.begin_unit(0);
            state.moved.bytes.extend_from_slice(&self.event_bytes);
            return Ok(());
        }
        if was_pending
            && let Some(wrapper) = state.wrappers.last_mut().filter(|wrapper| !wrapper.emitted)
        {
            wrapper.emitted = true;
            if wrapper.uid != 4 {
                state.output_scope_cycles.extend(wrapper.cycle);
            }
            state.main.begin_unit(state.key);
            state.main.bytes.extend_from_slice(&wrapper.raw);
            self.wrapper_bytes += wrapper.raw.len() as u64;
        }
        if let Some(serial) = new_serial {
            state.key = serial;
        }
        state.main.begin_unit(state.key);
        state.main.bytes.extend_from_slice(&self.event_bytes);
        Ok(())
    }
}

/// Stream-slice `source` to `options.windows` with zero temp stream files.
pub(super) fn slice_trace_streaming(
    source: &[u8],
    options: &SliceOptions,
    max_decoded_bytes: Option<u64>,
) -> Result<TraceSlice, SliceError> {
    let windows = WindowSet::new(&options.windows)?;

    // Pass 0: important streams only (skips normal-thread decompression).
    let mut pass0 = ImportantOnlySink::default();
    let transport0 = stream_trace(
        source,
        StreamTraceOptions {
            max_decoded_bytes,
            retain_important: true,
        },
        &mut pass0,
    )?;
    let events = transport0.events;
    let important = transport0.important_streams;
    let header_bytes = pass0.header_bytes;
    let cycle_frequency = pass0.cycle_frequency;
    let context = SliceContext::new(&events, pass0.prologue_start, cycle_frequency);

    // Pass 1: stream normal events into Scan, deferring only tiny cross-thread pairs.
    let mut pass1 = ScanStreamingSink {
        context: &context,
        scan: Scan::new(&context, &windows),
        deferred: Vec::new(),
        deferred_gpu: Vec::new(),
    };
    let transport1 = stream_trace(
        source,
        StreamTraceOptions {
            max_decoded_bytes,
            retain_important: false,
        },
        &mut pass1,
    )?;
    let origin = transport1.serial_hint.origin;
    let mut deferred = pass1.deferred;
    deferred.sort_by_key(|item| {
        let dist = item.serial.map(|s| match origin {
            Some(origin) => s.distance_from(origin),
            None => s.raw(),
        });
        (dist, item.event.thread_id, item.event.data_start)
    });
    for item in deferred {
        pass1
            .scan
            .visit_with_event(item.event, item.uid, &item.data, item.scope_cycle)?;
    }
    let mut deferred_gpu = pass1.deferred_gpu;
    deferred_gpu.sort_by_key(|item| {
        let dist = if item.serial == NO_U32 {
            None
        } else {
            let s = TraceSerial::from_raw(item.serial);
            Some(match origin {
                Some(origin) => s.distance_from(origin),
                None => s.raw(),
            })
        };
        (dist, item.thread_id, item.data_start)
    });
    for item in deferred_gpu {
        let event = EventRef {
            thread_id: item.thread_id,
            data_start: item.data_start,
            ordinal: (item.ordinal != NO_U32).then_some(item.ordinal),
        };
        match item.kind {
            DeferredGpuKind::BreadcrumbBegin => {
                pass1
                    .scan
                    .visit_gpu_breadcrumb(event, true, item.queue, item.timestamp);
            }
            DeferredGpuKind::BreadcrumbEnd => {
                pass1
                    .scan
                    .visit_gpu_breadcrumb(event, false, item.queue, item.timestamp);
            }
            DeferredGpuKind::WorkBegin => {
                pass1
                    .scan
                    .visit_gpu_work(event, true, item.queue, item.timestamp);
            }
            DeferredGpuKind::WorkEnd => {
                pass1
                    .scan
                    .visit_gpu_work(event, false, item.queue, item.timestamp);
            }
            DeferredGpuKind::Stats => {
                pass1.scan.visit_gpu_stats(event, item.queue);
            }
        }
    }
    let (plans, mut serials, mut report) = pass1.scan.finish();
    serials.freeze_by_origin(origin);

    // Pass 2: stream normal events into per-thread Rewrite state.
    let mut pass2 = RewriteStreamingSink {
        context: &context,
        serials: &serials,
        report: &mut report,
        type_counters: vec![TypeCounters::default(); context.kinds.len()],
        wrapper_bytes: 0,
        plans,
        threads: BTreeMap::new(),
        batch: Vec::new(),
        event_bytes: Vec::new(),
    };
    let transport2 = stream_trace(
        source,
        StreamTraceOptions {
            max_decoded_bytes,
            retain_important: false,
        },
        &mut pass2,
    )?;

    let first_normal_thread = pass2.threads.keys().copied().next();
    let mut normal = BTreeMap::new();
    let mut moved = ThreadOutput::default();
    for (thread_id, state) in pass2.threads {
        if !state.moved.bytes.is_empty() {
            moved.append(state.moved);
        }
        if !state.main.bytes.is_empty() {
            normal.insert(thread_id, state.main);
        }
    }
    if let Some(first) = first_normal_thread {
        if let Some(output) = normal.remove(&first) {
            moved.append(output);
        }
        if !moved.bytes.is_empty() {
            normal.insert(first, moved);
        }
    }

    let type_counters = pass2.type_counters;
    let wrapper_bytes = pass2.wrapper_bytes;
    let definitions = important.values().map(|stream| stream.len() as u64).sum();
    let (bytes, framing, savings) = PacketWriter::new(&header_bytes, options.packet_compression)
        .write_streams(&important, &normal, transport2.summary.sync_count)?;

    report.windows = windows
        .merged
        .iter()
        .map(|&(start_cycle, end_cycle)| SliceWindow {
            start_cycle,
            end_cycle,
        })
        .collect();
    report.input_bytes = source.len() as u64;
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
