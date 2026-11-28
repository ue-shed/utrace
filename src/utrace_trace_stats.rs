//! Bounded decode for TraceLog self-statistics (`$Trace.BandwidthStats`,
//! `$Trace.MemoryStats`) and RenderTrace command-list creation
//! (`RenderTrace.CommandListCreatedMessage`).
//!
//! Field layouts come from the trace's own declaration and are resolved once
//! per declared event type into a [`TraceStatsRoute`]. The per-event path only
//! slices bytes at the cached offsets. A field the declaration lacks (or
//! declares with an unsupported shape) is reported in `missing_fields` and its
//! outputs stay `None`; it never fails the trace. A payload too short for the
//! resolved layout is counted in `truncated_events` and skipped.

use serde::Serialize;

use crate::utrace::{EventTypeInfo, FieldFamily};

/// Sample points retained per series. When the buffer fills, every other
/// point is dropped and the sampling stride doubles, so the retained points
/// stay spread across the whole capture instead of clustering at the start.
const MAX_SAMPLE_POINTS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NumericKind {
    Unsigned,
    Signed,
    Float,
}

/// One fixed-size numeric field, resolved from the event declaration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NumericField {
    offset: u16,
    width: u8,
    kind: NumericKind,
}

impl NumericField {
    fn resolve(event: &EventTypeInfo, name: &str) -> Option<Self> {
        let field = event.fields.iter().find(|field| field.name == name)?;
        if field.family != FieldFamily::Regular {
            return None;
        }
        let width = u8::try_from(field.size).ok()?;
        let type_name = field.type_name.as_str();
        let kind = if type_name.starts_with("uint") {
            NumericKind::Unsigned
        } else if type_name.starts_with("int") {
            NumericKind::Signed
        } else if type_name.starts_with("float") {
            NumericKind::Float
        } else {
            return None;
        };
        let valid_width = match kind {
            NumericKind::Float => matches!(width, 4 | 8),
            NumericKind::Unsigned | NumericKind::Signed => matches!(width, 1 | 2 | 4 | 8),
        };
        valid_width.then_some(Self {
            offset: field.offset,
            width,
            kind,
        })
    }

    /// Resolves a field that must hold an unsigned integer of any width.
    fn unsigned(event: &EventTypeInfo, name: &str) -> Option<Self> {
        Self::resolve(event, name).filter(|field| field.kind == NumericKind::Unsigned)
    }

    fn end(self) -> u32 {
        u32::from(self.offset) + u32::from(self.width)
    }

    fn bytes(self, data: &[u8]) -> Option<&[u8]> {
        let start = usize::from(self.offset);
        data.get(start..start + usize::from(self.width))
    }

    fn read_raw(self, data: &[u8]) -> Option<u64> {
        let bytes = self.bytes(data)?;
        let mut buffer = [0_u8; 8];
        buffer[..bytes.len()].copy_from_slice(bytes);
        Some(u64::from_le_bytes(buffer))
    }

    /// Reads an unsigned field. Only meaningful for fields resolved through
    /// [`NumericField::unsigned`].
    fn read_u64(self, data: &[u8]) -> Option<u64> {
        self.read_raw(data)
    }

    fn read_f64(self, data: &[u8]) -> Option<f64> {
        match self.kind {
            NumericKind::Unsigned => self.read_raw(data).map(|value| value as f64),
            NumericKind::Signed => {
                let shift = 64 - 8 * u32::from(self.width);
                self.read_raw(data)
                    .map(|value| (((value << shift) as i64) >> shift) as f64)
            }
            NumericKind::Float => {
                let bytes = self.bytes(data)?;
                match bytes.len() {
                    4 => Some(f64::from(f32::from_le_bytes(bytes.try_into().ok()?))),
                    8 => Some(f64::from_le_bytes(bytes.try_into().ok()?)),
                    _ => None,
                }
            }
        }
    }
}

/// Minimum payload length covering every resolved field.
fn payload_len(fields: &[Option<NumericField>]) -> u32 {
    fields
        .iter()
        .flatten()
        .map(|field| field.end())
        .max()
        .unwrap_or(0)
}

fn missing_fields(fields: &[(&'static str, Option<NumericField>)]) -> Vec<&'static str> {
    fields
        .iter()
        .filter(|(_, field)| field.is_none())
        .map(|(name, _)| *name)
        .collect()
}

fn covers(data: &[u8], payload_len: u32) -> bool {
    usize::try_from(payload_len).is_ok_and(|len| data.len() >= len)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BandwidthLayout {
    cycle: Option<NumericField>,
    delta_bytes_sent: Option<NumericField>,
    delta_bytes_emitted: Option<NumericField>,
    payload_len: u32,
}

impl BandwidthLayout {
    fn missing_fields(&self) -> Vec<&'static str> {
        missing_fields(&[
            ("Cycle", self.cycle),
            ("DeltaBytesSent", self.delta_bytes_sent),
            ("DeltaBytesEmitted", self.delta_bytes_emitted),
        ])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MemoryLayout {
    cycle: Option<NumericField>,
    block_pool_usage: Option<NumericField>,
    memory_used: Option<NumericField>,
    block_pool_allocated: Option<NumericField>,
    fixed_buffer_allocated: Option<NumericField>,
    cache_allocated: Option<NumericField>,
    shared_allocated: Option<NumericField>,
    payload_len: u32,
}

impl MemoryLayout {
    fn missing_fields(&self) -> Vec<&'static str> {
        missing_fields(&[
            ("Cycle", self.cycle),
            ("BlockPoolUsage", self.block_pool_usage),
            ("MemoryUsed", self.memory_used),
            ("BlockPoolAllocated", self.block_pool_allocated),
            ("FixedBufferAllocated", self.fixed_buffer_allocated),
            ("CacheAllocated", self.cache_allocated),
            ("SharedAllocated", self.shared_allocated),
        ])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CommandListLayout {
    timestamp: Option<NumericField>,
    immediate: Option<NumericField>,
    payload_len: u32,
}

impl CommandListLayout {
    fn missing_fields(&self) -> Vec<&'static str> {
        missing_fields(&[
            ("Timestamp", self.timestamp),
            ("bImmediate", self.immediate),
        ])
    }
}

/// Dashboard route for the events this module owns, with field layouts
/// resolved once from the declaration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TraceStatsRoute {
    Bandwidth(BandwidthLayout),
    Memory(MemoryLayout),
    CommandListCreated(CommandListLayout),
}

impl TraceStatsRoute {
    /// Route for `$Trace.BandwidthStats`.
    pub(crate) fn bandwidth(event: &EventTypeInfo) -> Self {
        let cycle = NumericField::unsigned(event, "Cycle");
        let delta_bytes_sent = NumericField::unsigned(event, "DeltaBytesSent");
        let delta_bytes_emitted = NumericField::unsigned(event, "DeltaBytesEmitted");
        Self::Bandwidth(BandwidthLayout {
            cycle,
            delta_bytes_sent,
            delta_bytes_emitted,
            payload_len: payload_len(&[cycle, delta_bytes_sent, delta_bytes_emitted]),
        })
    }

    /// Route for `$Trace.MemoryStats`.
    pub(crate) fn memory(event: &EventTypeInfo) -> Self {
        let cycle = NumericField::unsigned(event, "Cycle");
        // Declared as float32 by current engines; any numeric shape is accepted.
        let block_pool_usage = NumericField::resolve(event, "BlockPoolUsage");
        let memory_used = NumericField::unsigned(event, "MemoryUsed");
        let block_pool_allocated = NumericField::unsigned(event, "BlockPoolAllocated");
        let fixed_buffer_allocated = NumericField::unsigned(event, "FixedBufferAllocated");
        let cache_allocated = NumericField::unsigned(event, "CacheAllocated");
        let shared_allocated = NumericField::unsigned(event, "SharedAllocated");
        Self::Memory(MemoryLayout {
            cycle,
            block_pool_usage,
            memory_used,
            block_pool_allocated,
            fixed_buffer_allocated,
            cache_allocated,
            shared_allocated,
            payload_len: payload_len(&[
                cycle,
                block_pool_usage,
                memory_used,
                block_pool_allocated,
                fixed_buffer_allocated,
                cache_allocated,
                shared_allocated,
            ]),
        })
    }

    /// Route for `RenderTrace.CommandListCreatedMessage`.
    pub(crate) fn command_list_created(event: &EventTypeInfo) -> Self {
        let timestamp = NumericField::unsigned(event, "Timestamp");
        let immediate = NumericField::unsigned(event, "bImmediate");
        Self::CommandListCreated(CommandListLayout {
            timestamp,
            immediate,
            payload_len: payload_len(&[timestamp, immediate]),
        })
    }
}

/// TraceLog self-statistics and RenderTrace command-list creation.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TraceStatsDashboard {
    pub bandwidth: TraceBandwidthSummary,
    pub memory: TraceMemoryStatsSummary,
    pub render_command_lists: RenderCommandListSummary,
}

/// `$Trace.BandwidthStats`: bytes TraceLog sent to its output and emitted
/// into its buffers, reported as per-sample deltas.
///
/// `$Trace` stats cycles are TraceLog-relative timestamps (the same base as
/// `$Trace.ThreadTiming` base timestamps), not the absolute CPU cycles used by
/// frame markers.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TraceBandwidthSummary {
    pub events: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub truncated_events: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_fields: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_cycle: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_cycle: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes_sent: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes_emitted: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_delta_bytes_sent: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_delta_bytes_emitted: Option<u64>,
    /// Every `sample_stride`-th event is retained in `sample_points`.
    pub sample_stride: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample_points: Vec<TraceBandwidthSamplePoint>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TraceBandwidthSamplePoint {
    pub cycle: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta_bytes_sent: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta_bytes_emitted: Option<u64>,
}

/// Min, max, and latest observed value of one sampled field.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct TraceStatRange<T> {
    pub min: T,
    pub max: T,
    pub latest: T,
}

impl<T: Copy + PartialOrd> TraceStatRange<T> {
    fn record(range: &mut Option<Self>, value: T) {
        match range {
            Some(range) => {
                if value < range.min {
                    range.min = value;
                }
                if value > range.max {
                    range.max = value;
                }
                range.latest = value;
            }
            None => {
                *range = Some(Self {
                    min: value,
                    max: value,
                    latest: value,
                });
            }
        }
    }
}

/// `$Trace.MemoryStats`: TraceLog's own memory footprint. Cycles use the
/// same TraceLog-relative base as [`TraceBandwidthSummary`].
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TraceMemoryStatsSummary {
    pub samples: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub truncated_events: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_fields: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_cycle: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_cycle: Option<u64>,
    /// Raw declared value; current engines declare it as `float32`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_pool_usage: Option<TraceStatRange<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_used: Option<TraceStatRange<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_pool_allocated: Option<TraceStatRange<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fixed_buffer_allocated: Option<TraceStatRange<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_allocated: Option<TraceStatRange<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_allocated: Option<TraceStatRange<u64>>,
    /// Every `sample_stride`-th event is retained in `sample_points`.
    pub sample_stride: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample_points: Vec<TraceMemoryStatsSamplePoint>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TraceMemoryStatsSamplePoint {
    pub cycle: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_pool_usage: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_pool_allocated: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fixed_buffer_allocated: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_allocated: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_allocated: Option<u64>,
}

/// `RenderTrace.CommandListCreatedMessage`: command-list creation counts.
/// Timestamps are the engine's absolute CPU cycles as declared.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RenderCommandListSummary {
    pub created: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub truncated_events: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_fields: Vec<&'static str>,
    /// `None` when the declaration has no `bImmediate` field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub immediate: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_timestamp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_timestamp: Option<u64>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Bounded, evenly strided retention of sample points.
#[derive(Clone, Debug, PartialEq)]
struct StridedSamples<T> {
    points: Vec<T>,
    stride: u64,
    offered: u64,
}

impl<T> Default for StridedSamples<T> {
    fn default() -> Self {
        Self {
            points: Vec::new(),
            stride: 1,
            offered: 0,
        }
    }
}

impl<T> StridedSamples<T> {
    fn offer(&mut self, make: impl FnOnce() -> T) {
        let index = self.offered;
        self.offered = self.offered.saturating_add(1);
        if index % self.stride != 0 {
            return;
        }
        if self.points.len() >= MAX_SAMPLE_POINTS {
            // Keep points at even positions: they sit on multiples of the
            // doubled stride.
            let mut position = 0_usize;
            self.points.retain(|_| {
                let keep = position % 2 == 0;
                position += 1;
                keep
            });
            self.stride = self.stride.saturating_mul(2);
            if index % self.stride != 0 {
                return;
            }
        }
        self.points.push(make());
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct BandwidthState {
    layout: Option<BandwidthLayout>,
    summary: TraceBandwidthSummary,
    samples: StridedSamples<TraceBandwidthSamplePoint>,
}

impl BandwidthState {
    fn record(&mut self, layout: BandwidthLayout, data: &[u8]) {
        self.layout.get_or_insert(layout);
        let summary = &mut self.summary;
        if !covers(data, layout.payload_len) {
            summary.truncated_events = summary.truncated_events.saturating_add(1);
            return;
        }
        summary.events = summary.events.saturating_add(1);
        let cycle = layout.cycle.and_then(|field| field.read_u64(data));
        let sent = layout
            .delta_bytes_sent
            .and_then(|field| field.read_u64(data));
        let emitted = layout
            .delta_bytes_emitted
            .and_then(|field| field.read_u64(data));
        if let Some(cycle) = cycle {
            summary.first_cycle.get_or_insert(cycle);
            summary.last_cycle = Some(cycle);
        }
        if let Some(sent) = sent {
            let total = summary.total_bytes_sent.get_or_insert(0);
            *total = total.saturating_add(sent);
            let peak = summary.peak_delta_bytes_sent.get_or_insert(sent);
            *peak = (*peak).max(sent);
        }
        if let Some(emitted) = emitted {
            let total = summary.total_bytes_emitted.get_or_insert(0);
            *total = total.saturating_add(emitted);
            let peak = summary.peak_delta_bytes_emitted.get_or_insert(emitted);
            *peak = (*peak).max(emitted);
        }
        // Points without a cycle cannot be placed on a timeline.
        if let Some(cycle) = cycle {
            self.samples.offer(|| TraceBandwidthSamplePoint {
                cycle,
                delta_bytes_sent: sent,
                delta_bytes_emitted: emitted,
            });
        }
    }

    fn summary(self) -> TraceBandwidthSummary {
        let mut summary = self.summary;
        summary.missing_fields = self
            .layout
            .map(|layout| layout.missing_fields())
            .unwrap_or_default();
        summary.sample_stride = self.samples.stride;
        summary.sample_points = self.samples.points;
        summary
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct MemoryState {
    layout: Option<MemoryLayout>,
    summary: TraceMemoryStatsSummary,
    samples: StridedSamples<TraceMemoryStatsSamplePoint>,
}

impl MemoryState {
    fn record(&mut self, layout: MemoryLayout, data: &[u8]) {
        self.layout.get_or_insert(layout);
        let summary = &mut self.summary;
        if !covers(data, layout.payload_len) {
            summary.truncated_events = summary.truncated_events.saturating_add(1);
            return;
        }
        summary.samples = summary.samples.saturating_add(1);
        let read = |field: Option<NumericField>| field.and_then(|field| field.read_u64(data));
        let cycle = read(layout.cycle);
        let block_pool_usage = layout
            .block_pool_usage
            .and_then(|field| field.read_f64(data));
        let memory_used = read(layout.memory_used);
        let block_pool_allocated = read(layout.block_pool_allocated);
        let fixed_buffer_allocated = read(layout.fixed_buffer_allocated);
        let cache_allocated = read(layout.cache_allocated);
        let shared_allocated = read(layout.shared_allocated);
        if let Some(cycle) = cycle {
            summary.first_cycle.get_or_insert(cycle);
            summary.last_cycle = Some(cycle);
        }
        if let Some(value) = block_pool_usage {
            TraceStatRange::record(&mut summary.block_pool_usage, value);
        }
        for (range, value) in [
            (&mut summary.memory_used, memory_used),
            (&mut summary.block_pool_allocated, block_pool_allocated),
            (&mut summary.fixed_buffer_allocated, fixed_buffer_allocated),
            (&mut summary.cache_allocated, cache_allocated),
            (&mut summary.shared_allocated, shared_allocated),
        ] {
            if let Some(value) = value {
                TraceStatRange::record(range, value);
            }
        }
        if let Some(cycle) = cycle {
            self.samples.offer(|| TraceMemoryStatsSamplePoint {
                cycle,
                block_pool_usage,
                memory_used,
                block_pool_allocated,
                fixed_buffer_allocated,
                cache_allocated,
                shared_allocated,
            });
        }
    }

    fn summary(self) -> TraceMemoryStatsSummary {
        let mut summary = self.summary;
        summary.missing_fields = self
            .layout
            .map(|layout| layout.missing_fields())
            .unwrap_or_default();
        summary.sample_stride = self.samples.stride;
        summary.sample_points = self.samples.points;
        summary
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct CommandListState {
    layout: Option<CommandListLayout>,
    summary: RenderCommandListSummary,
}

impl CommandListState {
    fn record(&mut self, layout: CommandListLayout, data: &[u8]) {
        self.layout.get_or_insert(layout);
        let summary = &mut self.summary;
        if !covers(data, layout.payload_len) {
            summary.truncated_events = summary.truncated_events.saturating_add(1);
            return;
        }
        summary.created = summary.created.saturating_add(1);
        if let Some(timestamp) = layout.timestamp.and_then(|field| field.read_u64(data)) {
            summary.first_timestamp.get_or_insert(timestamp);
            summary.last_timestamp = Some(timestamp);
        }
        if let Some(immediate) = layout.immediate.and_then(|field| field.read_u64(data)) {
            let count = summary.immediate.get_or_insert(0);
            if immediate != 0 {
                *count = count.saturating_add(1);
            }
        }
    }

    fn summary(self) -> RenderCommandListSummary {
        let mut summary = self.summary;
        summary.missing_fields = self
            .layout
            .map(|layout| layout.missing_fields())
            .unwrap_or_default();
        summary
    }
}

/// Aggregates the events routed through [`TraceStatsRoute`].
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TraceStatsProvider {
    bandwidth: BandwidthState,
    memory: MemoryState,
    command_lists: CommandListState,
}

impl TraceStatsProvider {
    pub(crate) fn record(&mut self, route: TraceStatsRoute, data: &[u8]) {
        match route {
            TraceStatsRoute::Bandwidth(layout) => self.bandwidth.record(layout, data),
            TraceStatsRoute::Memory(layout) => self.memory.record(layout, data),
            TraceStatsRoute::CommandListCreated(layout) => self.command_lists.record(layout, data),
        }
    }

    pub(crate) fn dashboard(self) -> TraceStatsDashboard {
        TraceStatsDashboard {
            bandwidth: self.bandwidth.summary(),
            memory: self.memory.summary(),
            render_command_lists: self.command_lists.summary(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utrace::FieldInfo;

    fn event(logger: &str, name: &str, fields: &[(&str, u16, u16, &str)]) -> EventTypeInfo {
        EventTypeInfo {
            uid: 1,
            logger: logger.to_owned(),
            event: name.to_owned(),
            flags: Default::default(),
            fields: fields
                .iter()
                .map(|(field_name, offset, size, type_name)| FieldInfo {
                    name: (*field_name).to_owned(),
                    offset: *offset,
                    size: *size,
                    family: FieldFamily::Regular,
                    type_name: (*type_name).to_owned(),
                    ref_uid: None,
                })
                .collect(),
        }
    }

    fn bandwidth_event() -> EventTypeInfo {
        event(
            "$Trace",
            "BandwidthStats",
            &[
                ("Cycle", 0, 8, "uint64"),
                ("DeltaBytesSent", 8, 4, "uint32"),
                ("DeltaBytesEmitted", 12, 4, "uint32"),
            ],
        )
    }

    fn bandwidth_payload(cycle: u64, sent: u32, emitted: u32) -> Vec<u8> {
        let mut data = cycle.to_le_bytes().to_vec();
        data.extend_from_slice(&sent.to_le_bytes());
        data.extend_from_slice(&emitted.to_le_bytes());
        data
    }

    fn memory_event(include_shared: bool) -> EventTypeInfo {
        let mut fields = vec![
            ("Cycle", 0, 8, "uint64"),
            ("BlockPoolUsage", 8, 4, "float32"),
            ("MemoryUsed", 12, 8, "uint64"),
            ("BlockPoolAllocated", 20, 8, "uint64"),
            ("FixedBufferAllocated", 28, 4, "uint32"),
            ("CacheAllocated", 32, 4, "uint32"),
        ];
        if include_shared {
            fields.push(("SharedAllocated", 36, 4, "uint32"));
        }
        event("$Trace", "MemoryStats", &fields)
    }

    fn memory_payload(cycle: u64, usage: f32, used: u64, shared: Option<u32>) -> Vec<u8> {
        let mut data = cycle.to_le_bytes().to_vec();
        data.extend_from_slice(&usage.to_le_bytes());
        data.extend_from_slice(&used.to_le_bytes());
        data.extend_from_slice(&(used * 2).to_le_bytes());
        data.extend_from_slice(&64_u32.to_le_bytes());
        data.extend_from_slice(&128_u32.to_le_bytes());
        if let Some(shared) = shared {
            data.extend_from_slice(&shared.to_le_bytes());
        }
        data
    }

    fn command_list_event() -> EventTypeInfo {
        event(
            "RenderTrace",
            "CommandListCreatedMessage",
            &[
                ("Timestamp", 0, 8, "uint64"),
                ("CmdListID", 8, 8, "uint64"),
                ("bImmediate", 16, 1, "uint8"),
            ],
        )
    }

    fn command_list_payload(timestamp: u64, id: u64, immediate: bool) -> Vec<u8> {
        let mut data = timestamp.to_le_bytes().to_vec();
        data.extend_from_slice(&id.to_le_bytes());
        data.push(u8::from(immediate));
        data
    }

    #[test]
    fn decodes_bandwidth_memory_and_command_lists() {
        let bandwidth = TraceStatsRoute::bandwidth(&bandwidth_event());
        let memory = TraceStatsRoute::memory(&memory_event(true));
        let command_list = TraceStatsRoute::command_list_created(&command_list_event());
        let mut provider = TraceStatsProvider::default();

        provider.record(bandwidth, &bandwidth_payload(100, 10, 40));
        provider.record(bandwidth, &bandwidth_payload(200, 30, 20));
        provider.record(memory, &memory_payload(150, 0.5, 1_000, Some(7)));
        provider.record(memory, &memory_payload(250, 0.25, 3_000, Some(9)));
        provider.record(memory, &memory_payload(350, 0.75, 2_000, Some(8)));
        provider.record(command_list, &command_list_payload(500, 1, true));
        provider.record(command_list, &command_list_payload(600, 2, false));

        let dashboard = provider.dashboard();
        let bandwidth = &dashboard.bandwidth;
        assert_eq!(bandwidth.events, 2);
        assert_eq!(bandwidth.truncated_events, 0);
        assert!(bandwidth.missing_fields.is_empty());
        assert_eq!(bandwidth.first_cycle, Some(100));
        assert_eq!(bandwidth.last_cycle, Some(200));
        assert_eq!(bandwidth.total_bytes_sent, Some(40));
        assert_eq!(bandwidth.total_bytes_emitted, Some(60));
        assert_eq!(bandwidth.peak_delta_bytes_sent, Some(30));
        assert_eq!(bandwidth.peak_delta_bytes_emitted, Some(40));
        assert_eq!(bandwidth.sample_stride, 1);
        assert_eq!(
            bandwidth.sample_points,
            vec![
                TraceBandwidthSamplePoint {
                    cycle: 100,
                    delta_bytes_sent: Some(10),
                    delta_bytes_emitted: Some(40),
                },
                TraceBandwidthSamplePoint {
                    cycle: 200,
                    delta_bytes_sent: Some(30),
                    delta_bytes_emitted: Some(20),
                },
            ]
        );

        let memory = &dashboard.memory;
        assert_eq!(memory.samples, 3);
        assert_eq!(memory.first_cycle, Some(150));
        assert_eq!(memory.last_cycle, Some(350));
        assert_eq!(
            memory.memory_used,
            Some(TraceStatRange {
                min: 1_000,
                max: 3_000,
                latest: 2_000,
            })
        );
        assert_eq!(
            memory.block_pool_allocated,
            Some(TraceStatRange {
                min: 2_000,
                max: 6_000,
                latest: 4_000,
            })
        );
        assert_eq!(
            memory.block_pool_usage,
            Some(TraceStatRange {
                min: 0.25,
                max: 0.75,
                latest: 0.75,
            })
        );
        assert_eq!(
            memory.fixed_buffer_allocated.map(|range| range.max),
            Some(64)
        );
        assert_eq!(memory.cache_allocated.map(|range| range.latest), Some(128));
        assert_eq!(
            memory.shared_allocated,
            Some(TraceStatRange {
                min: 7,
                max: 9,
                latest: 8,
            })
        );
        assert_eq!(memory.sample_points.len(), 3);
        assert_eq!(memory.sample_points[1].memory_used, Some(3_000));

        let lists = &dashboard.render_command_lists;
        assert_eq!(lists.created, 2);
        assert_eq!(lists.immediate, Some(1));
        assert_eq!(lists.first_timestamp, Some(500));
        assert_eq!(lists.last_timestamp, Some(600));

        let json = serde_json::to_value(&dashboard).unwrap();
        assert_eq!(json["bandwidth"]["total_bytes_emitted"], 60);
        assert_eq!(json["memory"]["memory_used"]["max"], 3_000);
        assert!(json["bandwidth"].get("truncated_events").is_none());
        assert!(json["bandwidth"].get("missing_fields").is_none());
    }

    #[test]
    fn tolerates_declaration_missing_optional_fields() {
        let memory = TraceStatsRoute::memory(&memory_event(false));
        let bandwidth = TraceStatsRoute::bandwidth(&event(
            "$Trace",
            "BandwidthStats",
            &[
                ("Cycle", 0, 8, "uint64"),
                // Retyped field: byte counts must be unsigned integers.
                ("DeltaBytesSent", 8, 4, "float32"),
                ("DeltaBytesEmitted", 12, 4, "uint32"),
            ],
        ));
        let command_list = TraceStatsRoute::command_list_created(&event(
            "RenderTrace",
            "CommandListCreatedMessage",
            &[("Timestamp", 0, 8, "uint64"), ("CmdListID", 8, 8, "uint64")],
        ));
        let mut provider = TraceStatsProvider::default();
        provider.record(memory, &memory_payload(10, 0.5, 100, None));
        provider.record(bandwidth, &bandwidth_payload(10, 5, 6));
        let mut list_payload = 77_u64.to_le_bytes().to_vec();
        list_payload.extend_from_slice(&3_u64.to_le_bytes());
        provider.record(command_list, &list_payload);

        let dashboard = provider.dashboard();
        assert_eq!(dashboard.memory.samples, 1);
        assert_eq!(dashboard.memory.truncated_events, 0);
        assert_eq!(dashboard.memory.missing_fields, vec!["SharedAllocated"]);
        assert_eq!(dashboard.memory.shared_allocated, None);
        assert_eq!(
            dashboard.memory.memory_used.map(|range| range.latest),
            Some(100)
        );
        assert_eq!(dashboard.memory.sample_points[0].shared_allocated, None);

        assert_eq!(dashboard.bandwidth.events, 1);
        assert_eq!(dashboard.bandwidth.missing_fields, vec!["DeltaBytesSent"]);
        assert_eq!(dashboard.bandwidth.total_bytes_sent, None);
        assert_eq!(dashboard.bandwidth.total_bytes_emitted, Some(6));

        let lists = &dashboard.render_command_lists;
        assert_eq!(lists.created, 1);
        assert_eq!(lists.missing_fields, vec!["bImmediate"]);
        assert_eq!(lists.immediate, None);
        assert_eq!(lists.first_timestamp, Some(77));
    }

    #[test]
    fn counts_truncated_payloads_without_failing() {
        let bandwidth = TraceStatsRoute::bandwidth(&bandwidth_event());
        let memory = TraceStatsRoute::memory(&memory_event(true));
        let command_list = TraceStatsRoute::command_list_created(&command_list_event());
        let mut provider = TraceStatsProvider::default();

        let full = bandwidth_payload(10, 1, 2);
        provider.record(bandwidth, &full[..full.len() - 1]);
        provider.record(bandwidth, &full);
        let memory_full = memory_payload(10, 0.5, 100, Some(1));
        provider.record(memory, &memory_full[..12]);
        let list_full = command_list_payload(5, 1, true);
        provider.record(command_list, &list_full[..list_full.len() - 1]);
        provider.record(command_list, &[]);

        let dashboard = provider.dashboard();
        assert_eq!(dashboard.bandwidth.truncated_events, 1);
        assert_eq!(dashboard.bandwidth.events, 1);
        assert_eq!(dashboard.bandwidth.total_bytes_sent, Some(1));
        assert_eq!(dashboard.memory.truncated_events, 1);
        assert_eq!(dashboard.memory.samples, 0);
        assert_eq!(dashboard.memory.memory_used, None);
        assert!(dashboard.memory.sample_points.is_empty());
        assert_eq!(dashboard.render_command_lists.truncated_events, 2);
        assert_eq!(dashboard.render_command_lists.created, 0);
        assert_eq!(dashboard.render_command_lists.first_timestamp, None);
    }

    #[test]
    fn sample_retention_stays_bounded_and_spread() {
        let bandwidth = TraceStatsRoute::bandwidth(&bandwidth_event());
        let mut provider = TraceStatsProvider::default();
        let events = 10_000_u64;
        for index in 0..events {
            provider.record(bandwidth, &bandwidth_payload(index, 1, 2));
        }
        let summary = provider.dashboard().bandwidth;
        assert_eq!(summary.events, events);
        assert_eq!(summary.total_bytes_sent, Some(events));
        assert_eq!(summary.total_bytes_emitted, Some(events * 2));
        assert!(summary.sample_points.len() <= MAX_SAMPLE_POINTS);
        assert!(summary.sample_points.len() > MAX_SAMPLE_POINTS / 2);
        assert!(summary.sample_stride.is_power_of_two());
        assert!(summary.sample_stride > 1);
        for (position, point) in summary.sample_points.iter().enumerate() {
            assert_eq!(point.cycle, position as u64 * summary.sample_stride);
        }
        let last = summary.sample_points.last().unwrap().cycle;
        assert!(last + summary.sample_stride >= events);
    }

    #[test]
    fn reads_signed_and_narrow_fields() {
        let event = event(
            "$Trace",
            "MemoryStats",
            &[
                ("Cycle", 0, 4, "uint32"),
                ("BlockPoolUsage", 4, 2, "int16"),
                ("MemoryUsed", 6, 2, "uint16"),
            ],
        );
        let route = TraceStatsRoute::memory(&event);
        let mut data = 9_u32.to_le_bytes().to_vec();
        data.extend_from_slice(&(-3_i16).to_le_bytes());
        data.extend_from_slice(&500_u16.to_le_bytes());
        let mut provider = TraceStatsProvider::default();
        provider.record(route, &data);
        let memory = provider.dashboard().memory;
        assert_eq!(memory.first_cycle, Some(9));
        assert_eq!(memory.block_pool_usage.map(|range| range.min), Some(-3.0));
        assert_eq!(memory.memory_used.map(|range| range.max), Some(500));
    }
}
