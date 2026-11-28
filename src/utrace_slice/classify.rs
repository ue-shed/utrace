//! Per-declaration slice routing. Each declared event type is resolved once
//! into a [`SliceEventKind`] with its fixed-field layouts taken from the
//! trace's own `NewEvent` declaration, so the per-event loops never compare
//! logger or event names.

use serde::Serialize;

use crate::utrace::{EventTypeInfo, FixedFieldLayout, fixed_field_layout};

/// How the slicer treats every event of one declared type.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SliceEventClass {
    /// Catalog or state event that later events depend on; always kept.
    Definition,
    /// `CpuProfiler.EventBatchV3`; re-encoded with only the kept scope records.
    CpuScopeBatch,
    /// `CpuProfiler.Metadata`; kept when a kept CPU scope references it.
    CpuMetadata,
    /// Begin/end pair kept whole when its interval overlaps a window.
    IntervalPair,
    /// Event with its own timestamp; kept when the timestamp is in a window.
    TimedPoint,
    /// Untimed event timed by the timestamped scope that wraps it.
    ScopeTimed,
    /// Untimed GPU queue statistics attributed to the enclosing GPU work.
    GpuQueueContext,
    /// Known, but depends on capture-wide history; kept whole.
    KeptWhole,
    /// Not classified; kept whole and listed in the report.
    Fallback,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SliceEventKind {
    /// Always kept; the class says why (definition, kept whole or fallback).
    Keep(SliceEventClass),
    /// `$Trace.NewTrace` written in a normal stream; kept, and its start
    /// cycle anchors `_TB` scope timestamps.
    TraceStart {
        start_cycle: FixedFieldLayout,
    },
    CpuBatch,
    CpuMetadata {
        id: FixedFieldLayout,
    },
    Point {
        cycle: FixedFieldLayout,
    },
    ScopeTimed,
    Frame {
        begin: bool,
        cycle: FixedFieldLayout,
        frame_type: FixedFieldLayout,
    },
    GpuBreadcrumb {
        begin: bool,
        queue: FixedFieldLayout,
        timestamp: FixedFieldLayout,
    },
    GpuWork {
        begin: bool,
        queue: FixedFieldLayout,
        timestamp: FixedFieldLayout,
    },
    GpuWait {
        start: FixedFieldLayout,
        end: FixedFieldLayout,
    },
    GpuStats {
        queue: FixedFieldLayout,
    },
    RegionByName {
        begin: bool,
        cycle: FixedFieldLayout,
    },
    RegionBeginWithId {
        cycle_and_id: FixedFieldLayout,
    },
    RegionEndWithId {
        cycle: FixedFieldLayout,
        region_id: FixedFieldLayout,
    },
    CsvStat {
        begin: bool,
        stat_id: FixedFieldLayout,
        cycle: FixedFieldLayout,
    },
}

impl SliceEventKind {
    pub(super) const fn class(self) -> SliceEventClass {
        match self {
            Self::Keep(class) => class,
            Self::TraceStart { .. } => SliceEventClass::Definition,
            Self::CpuBatch => SliceEventClass::CpuScopeBatch,
            Self::CpuMetadata { .. } => SliceEventClass::CpuMetadata,
            Self::Point { .. } => SliceEventClass::TimedPoint,
            Self::ScopeTimed => SliceEventClass::ScopeTimed,
            Self::Frame { .. }
            | Self::GpuBreadcrumb { .. }
            | Self::GpuWork { .. }
            | Self::GpuWait { .. }
            | Self::RegionByName { .. }
            | Self::RegionBeginWithId { .. }
            | Self::RegionEndWithId { .. }
            | Self::CsvStat { .. } => SliceEventClass::IntervalPair,
            Self::GpuStats { .. } => SliceEventClass::GpuQueueContext,
        }
    }
}

/// Byte category used for the output size breakdown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ByteCategory {
    Cpu,
    Gpu,
    Other,
}

pub(super) fn byte_category(event: &EventTypeInfo) -> ByteCategory {
    match event.logger.as_str() {
        "CpuProfiler" | "Cpu" => ByteCategory::Cpu,
        "GpuProfiler" => ByteCategory::Gpu,
        _ => ByteCategory::Other,
    }
}

/// Resolve one declaration. Missing or mis-sized fields degrade to the
/// conservative fallback instead of guessing offsets.
pub(super) fn classify(event: &EventTypeInfo) -> SliceEventKind {
    classify_known(event).unwrap_or(SliceEventKind::Keep(SliceEventClass::Fallback))
}

fn layout(event: &EventTypeInfo, name: &str, size: u16) -> Option<FixedFieldLayout> {
    fixed_field_layout(event, name).filter(|field| field.size == size)
}

/// A u64 timestamp field under one of the names Unreal loggers use.
fn timestamp_layout(event: &EventTypeInfo) -> Option<FixedFieldLayout> {
    layout(event, "Cycle", 8).or_else(|| layout(event, "Timestamp", 8))
}

const KEEP_DEFINITION: SliceEventKind = SliceEventKind::Keep(SliceEventClass::Definition);
const KEEP_WHOLE: SliceEventKind = SliceEventKind::Keep(SliceEventClass::KeptWhole);

fn classify_known(event: &EventTypeInfo) -> Option<SliceEventKind> {
    if event.flags.important || event.flags.definition {
        return Some(KEEP_DEFINITION);
    }
    let kind = match (event.logger.as_str(), event.event.as_str()) {
        ("CpuProfiler", "EventBatchV3") => {
            fixed_field_layout(event, "Data")?;
            SliceEventKind::CpuBatch
        }
        ("CpuProfiler", "Metadata") => SliceEventKind::CpuMetadata {
            id: layout(event, "Id", 4)?,
        },
        // Thread lifetime markers and specs are state for later events.
        ("CpuProfiler", "EndThread" | "EventSpec" | "MetadataSpec") => KEEP_DEFINITION,
        ("$Trace", "NewTrace") => SliceEventKind::TraceStart {
            start_cycle: layout(event, "StartCycle", 8)?,
        },
        ("$Trace", "BandwidthStats" | "MemoryStats") => SliceEventKind::Point {
            cycle: layout(event, "Cycle", 8)?,
        },
        ("$Trace", _) | ("Trace", _) | ("Diagnostics", _) | ("MetadataStack", _) => KEEP_DEFINITION,
        ("Misc", "BeginFrame" | "EndFrame") => SliceEventKind::Frame {
            begin: event.event == "BeginFrame",
            cycle: layout(event, "Cycle", 8)?,
            frame_type: layout(event, "FrameType", 1)?,
        },
        ("Misc", "RegionBegin" | "RegionEnd") => SliceEventKind::RegionByName {
            begin: event.event == "RegionBegin",
            cycle: layout(event, "Cycle", 8)?,
        },
        ("Misc", "RegionBeginWithId") => SliceEventKind::RegionBeginWithId {
            cycle_and_id: layout(event, "CycleAndId", 8)?,
        },
        ("Misc", "RegionEndWithId") => SliceEventKind::RegionEndWithId {
            cycle: layout(event, "Cycle", 8)?,
            region_id: layout(event, "RegionId", 8)?,
        },
        ("Misc", "Bookmark") => SliceEventKind::Point {
            cycle: layout(event, "Cycle", 8)?,
        },
        ("Misc", _) => match timestamp_layout(event) {
            Some(cycle) => SliceEventKind::Point { cycle },
            None => KEEP_DEFINITION,
        },
        ("GpuProfiler", "EventBeginBreadcrumb" | "EventEndBreadcrumb") => {
            let begin = event.event == "EventBeginBreadcrumb";
            SliceEventKind::GpuBreadcrumb {
                begin,
                queue: layout(event, "QueueId", 4)?,
                timestamp: layout(
                    event,
                    if begin {
                        "GPUTimestampTOP"
                    } else {
                        "GPUTimestampBOP"
                    },
                    8,
                )?,
            }
        }
        ("GpuProfiler", "EventBeginWork" | "EventEndWork") => {
            let begin = event.event == "EventBeginWork";
            SliceEventKind::GpuWork {
                begin,
                queue: layout(event, "QueueId", 4)?,
                timestamp: layout(
                    event,
                    if begin {
                        "GPUTimestampTOP"
                    } else {
                        "GPUTimestampBOP"
                    },
                    8,
                )?,
            }
        }
        ("GpuProfiler", "EventWait") => SliceEventKind::GpuWait {
            start: layout(event, "StartTime", 8)?,
            end: layout(event, "EndTime", 8)?,
        },
        ("GpuProfiler", "EventStats") => SliceEventKind::GpuStats {
            queue: layout(event, "QueueId", 4)?,
        },
        ("GpuProfiler", "SignalFence" | "WaitFence") => SliceEventKind::Point {
            cycle: layout(event, "CPUTimestamp", 8)?,
        },
        // Frame numbers and queue/spec declarations carry no time but set the
        // state later GPU events are attributed to.
        ("GpuProfiler", _) => KEEP_DEFINITION,
        ("Counters", "SetValueInt" | "SetValueFloat") => SliceEventKind::Point {
            cycle: layout(event, "Cycle", 8)?,
        },
        ("Counters", _) => KEEP_DEFINITION,
        ("Logging", "LogMessage") => SliceEventKind::Point {
            cycle: layout(event, "Cycle", 8)?,
        },
        ("Logging", _) => KEEP_DEFINITION,
        ("CsvProfiler", "BeginStat" | "EndStat") => SliceEventKind::CsvStat {
            begin: event.event == "BeginStat",
            stat_id: layout(event, "StatId", 8)?,
            cycle: layout(event, "Cycle", 8)?,
        },
        ("CsvProfiler", "CustomStatInt" | "CustomStatFloat" | "Event") => SliceEventKind::Point {
            cycle: layout(event, "Cycle", 8)?,
        },
        // Capture brackets, metadata and stat definitions.
        ("CsvProfiler", _) => KEEP_DEFINITION,
        // Named CPU events are written inside EnterScope_T/LeaveScope_T.
        ("Cpu", _) => SliceEventKind::ScopeTimed,
        // Begin/end families here are matched by handle or id; they are kept
        // as timed points and reported, since the pairing is not modeled.
        (
            "LoadTime" | "IoStore" | "PlatformFile" | "TaskTrace" | "SlateTrace" | "RenderTrace",
            _,
        ) => match timestamp_layout(event) {
            Some(cycle) => SliceEventKind::Point { cycle },
            None => KEEP_DEFINITION,
        },
        // Allocation tracking and stats batches need the whole history.
        ("Memory" | "LLM" | "Stats", _) => KEEP_WHOLE,
        _ => return None,
    };
    Some(kind)
}

/// Families whose begin/end pairing is not modeled and that are therefore
/// sliced as timed points; matching ends or begins outside the windows are lost.
pub(super) fn is_unpaired_begin_end_family(event: &EventTypeInfo) -> bool {
    matches!(
        event.logger.as_str(),
        "LoadTime" | "IoStore" | "PlatformFile" | "TaskTrace"
    ) && (event.event.starts_with("Begin")
        || event.event.starts_with("End")
        || event.event.contains("Start")
        || event.event.contains("Finish"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utrace::{EventFlags, FieldFamily, FieldInfo};

    fn event(
        logger: &str,
        name: &str,
        important: bool,
        fields: &[(&str, u16, u16)],
    ) -> EventTypeInfo {
        EventTypeInfo {
            uid: 16,
            logger: logger.to_owned(),
            event: name.to_owned(),
            flags: EventFlags {
                important,
                ..EventFlags::default()
            },
            fields: fields
                .iter()
                .map(|(name, offset, size)| FieldInfo {
                    name: (*name).to_owned(),
                    offset: *offset,
                    size: *size,
                    family: FieldFamily::Regular,
                    type_name: "u64".to_owned(),
                    ref_uid: None,
                })
                .collect(),
        }
    }

    #[test]
    fn layouts_come_from_declarations_and_unknowns_fall_back() {
        let marker = classify(&event(
            "Misc",
            "BeginFrame",
            false,
            &[("FrameType", 0, 1), ("Cycle", 1, 8)],
        ));
        let SliceEventKind::Frame {
            begin: true, cycle, ..
        } = marker
        else {
            panic!("frame marker was not classified: {marker:?}");
        };
        assert_eq!(cycle.offset, 1);

        assert_eq!(
            classify(&event("Game", "Thing", false, &[("Cycle", 0, 8)])).class(),
            SliceEventClass::Fallback
        );
        // A declared field with an unexpected width is not trusted.
        assert_eq!(
            classify(&event("Counters", "SetValueInt", false, &[("Cycle", 0, 4)])).class(),
            SliceEventClass::Fallback
        );
        assert_eq!(
            classify(&event("Logging", "LogCategory", true, &[])).class(),
            SliceEventClass::Definition
        );
        assert_eq!(
            classify(&event("Memory", "Alloc", false, &[])).class(),
            SliceEventClass::KeptWhole
        );
    }
}
