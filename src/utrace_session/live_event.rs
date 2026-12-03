//! Resolve the small live-chart subset once, then decode borrowed event payloads.

use crate::utrace::{
    BookmarkSpec, EventTypeInfo, FrameMarker, FrameMarkerKind, TraceError, decode_bookmark_spec,
    decode_frame_marker, read_aux_bytes, read_pointer_field, read_u32_field, read_u64_field,
};

#[derive(Clone, Copy)]
pub(super) enum LiveEventKind {
    Other,
    NewTrace,
    ThreadInfo,
    CpuSpec,
    CpuMetadata,
    CpuBatch,
    Frame(FrameMarkerKind),
    GpuBeginWork,
    GpuEndWork,
    BookmarkSpec,
    Bookmark,
}

pub(super) enum LiveEvent {
    NewTrace(crate::utrace::TracePrologue),
    ThreadInfo(crate::utrace::TraceThreadInfo),
    CpuSpec {
        id: u32,
        name: String,
    },
    CpuMetadata {
        id: u32,
        spec_id: u32,
    },
    Frame(FrameMarker),
    GpuBeginWork {
        queue_id: u32,
        gpu_timestamp_top: u64,
        cpu_timestamp: u64,
    },
    GpuEndWork {
        queue_id: u32,
        gpu_timestamp_bop: u64,
    },
    BookmarkSpec(BookmarkSpec),
    Bookmark {
        cycle: u64,
        point: u64,
        format_args: Option<Vec<u8>>,
    },
}

impl From<&EventTypeInfo> for LiveEventKind {
    fn from(event: &EventTypeInfo) -> Self {
        match (event.logger.as_str(), event.event.as_str()) {
            ("$Trace", "NewTrace") => Self::NewTrace,
            ("$Trace", "ThreadInfo") => Self::ThreadInfo,
            ("CpuProfiler", "EventSpec") => Self::CpuSpec,
            ("CpuProfiler", "Metadata") => Self::CpuMetadata,
            ("CpuProfiler", "EventBatchV3") => Self::CpuBatch,
            ("Misc", "BeginFrame") => Self::Frame(FrameMarkerKind::Begin),
            ("Misc", "EndFrame") => Self::Frame(FrameMarkerKind::End),
            ("GpuProfiler", "EventBeginWork") => Self::GpuBeginWork,
            ("GpuProfiler", "EventEndWork") => Self::GpuEndWork,
            ("Misc", "BookmarkSpec") => Self::BookmarkSpec,
            ("Misc", "Bookmark") => Self::Bookmark,
            _ => Self::Other,
        }
    }
}

impl LiveEventKind {
    pub(super) fn needs_provider(self, collect_bookmarks: bool) -> bool {
        match self {
            Self::Other | Self::CpuBatch => false,
            Self::BookmarkSpec | Self::Bookmark => collect_bookmarks,
            _ => true,
        }
    }

    pub(super) fn decode(
        self,
        event: &EventTypeInfo,
        data: &[u8],
        base_offset: u64,
        thread_id: u16,
    ) -> Result<Option<LiveEvent>, TraceError> {
        Ok(Some(match self {
            Self::NewTrace => {
                LiveEvent::NewTrace(crate::utrace::decode_new_trace(event, data, base_offset)?)
            }
            Self::ThreadInfo => {
                LiveEvent::ThreadInfo(crate::utrace::decode_thread_info(event, data, base_offset)?)
            }
            Self::CpuSpec => {
                let spec = crate::utrace::decode_cpu_event_spec(event, data, base_offset)?;
                LiveEvent::CpuSpec {
                    id: spec.id,
                    name: spec.name,
                }
            }
            Self::CpuMetadata => LiveEvent::CpuMetadata {
                id: read_u32_field(event, data, "Id", base_offset)?,
                spec_id: read_u32_field(event, data, "SpecId", base_offset)?,
            },
            Self::Frame(kind) => LiveEvent::Frame(decode_frame_marker(
                event,
                data,
                base_offset,
                thread_id,
                kind,
            )?),
            Self::GpuBeginWork => LiveEvent::GpuBeginWork {
                queue_id: read_u32_field(event, data, "QueueId", base_offset)?,
                gpu_timestamp_top: read_u64_field(event, data, "GPUTimestampTOP", base_offset)?,
                cpu_timestamp: read_u64_field(event, data, "CPUTimestamp", base_offset)?,
            },
            Self::GpuEndWork => LiveEvent::GpuEndWork {
                queue_id: read_u32_field(event, data, "QueueId", base_offset)?,
                gpu_timestamp_bop: read_u64_field(event, data, "GPUTimestampBOP", base_offset)?,
            },
            Self::BookmarkSpec => {
                LiveEvent::BookmarkSpec(decode_bookmark_spec(event, data, base_offset)?)
            }
            Self::Bookmark => LiveEvent::Bookmark {
                point: read_pointer_field(event, data, "BookmarkPoint", base_offset)?,
                cycle: read_u64_field(event, data, "Cycle", base_offset)?,
                format_args: read_aux_bytes(event, data, "FormatArgs", base_offset)?
                    .map(|args| args.into_owned()),
            },
            Self::Other | Self::CpuBatch => return Ok(None),
        }))
    }
}
