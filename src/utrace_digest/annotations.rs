//! Light pre-pass over the decoded streams: everything the digest needs before
//! CPU aggregation can start (cycle frequency, thread names, bookmarks that
//! may define the range) plus log messages, without decoding CPU batches.

use std::collections::BTreeMap;

use rustc_hash::FxHashMap;

use crate::utrace::{
    BookmarkSpec, DecodedStreams, EventTypeInfo, LogCategoryRec, LogMessageSpecRec, LogVerbosity,
    SessionInfo, TraceError, TraceHeader, TracePrologue, decode_bookmark_spec, decode_log_category,
    decode_log_message_spec, decode_new_trace, decode_session, decode_thread_info, log_verbosity,
    read_aux_bytes, read_pointer_field, read_protocol5_important_events, read_u32_field,
    read_u64_field,
};
use crate::utrace_format_args::render_format_message;

/// Retained bookmark events. Benchmarks emit tens to hundreds.
const MAX_BOOKMARKS: usize = 65_536;
/// Retained `(cycle, log point)` pairs, 16 bytes each.
const MAX_LOG_MESSAGES: usize = 2_000_000;
/// Retained CPU metadata id to spec id pairs.
const MAX_METADATA_IDS: usize = 4_000_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AnnotationEventKind {
    Ignored,
    NewTrace,
    ThreadInfo,
    Session,
    BookmarkSpec,
    Bookmark,
    LogCategory,
    LogMessageSpec,
    LogMessage,
    CpuMetadata,
}

impl AnnotationEventKind {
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
            ("CpuProfiler", "Metadata") => Self::CpuMetadata,
            _ => Self::Ignored,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Bookmark {
    pub(super) cycle: u64,
    pub(super) message: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct LogMessage {
    pub(super) cycle: u64,
    pub(super) log_point: u64,
    /// Typed `FormatArgs` bytes, rendered against the log point's format.
    pub(super) format_args: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct LogPointSpec {
    pub(super) category: String,
    pub(super) verbosity: LogVerbosity,
    pub(super) format: String,
}

#[derive(Debug, Default)]
pub(super) struct Annotations {
    pub(super) prologue: Option<TracePrologue>,
    /// `$Trace.ThreadInfo` names by trace thread id (first registration wins).
    pub(super) thread_names: BTreeMap<u32, String>,
    pub(super) session: Option<SessionInfo>,
    /// Sorted by cycle.
    pub(super) bookmarks: Vec<Bookmark>,
    pub(super) bookmarks_dropped: u64,
    pub(super) log_messages: Vec<LogMessage>,
    pub(super) log_messages_dropped: u64,
    pub(super) log_points: FxHashMap<u64, LogPointSpec>,
    /// CPU metadata id to spec id, first registration wins (as in the
    /// monotonic timeline catalog).
    pub(super) metadata_specs: FxHashMap<u32, u32>,
    pub(super) metadata_ids_dropped: u64,
}

#[derive(Default)]
struct Collector {
    out: Annotations,
    bookmark_specs: FxHashMap<u64, BookmarkSpec>,
    log_categories: FxHashMap<u64, LogCategoryRec>,
    log_specs: FxHashMap<u64, LogMessageSpecRec>,
}

pub(super) fn collect(
    header: &TraceHeader,
    decoded: &DecodedStreams,
    events: &[EventTypeInfo],
) -> Result<Annotations, TraceError> {
    let mut collector = Collector::default();
    if header.protocol < 5 {
        return Ok(collector.out);
    }
    let registry = events
        .iter()
        .map(|event| (event.uid, event))
        .collect::<BTreeMap<_, _>>();
    let kinds = events
        .iter()
        .map(|event| (event.uid, AnnotationEventKind::of(event)))
        .collect::<FxHashMap<_, _>>();
    for thread_id in [0_u16, 1_u16] {
        let Some(stream) = decoded.streams.get(&thread_id) else {
            continue;
        };
        for raw in read_protocol5_important_events(stream)? {
            if let (Some(event), Some(kind)) = (registry.get(&raw.uid), kinds.get(&raw.uid)) {
                collector.record(*kind, event, raw.data, raw.offset + 4)?;
            }
        }
    }
    crate::utrace_dispatch::dispatch_normal_events_with_hint(
        &decoded.streams,
        &registry,
        decoded.summary.sync_count,
        decoded.serial_dispatch_hint,
        |raw| {
            let kind = kinds
                .get(&raw.uid)
                .copied()
                .unwrap_or(AnnotationEventKind::Ignored);
            if kind == AnnotationEventKind::Ignored {
                return Ok(());
            }
            let event = registry.get(&raw.uid).expect("kind implies a declaration");
            collector.record(kind, event, raw.data, 0)
        },
    )?;
    Ok(collector.finish())
}

impl Collector {
    fn record(
        &mut self,
        kind: AnnotationEventKind,
        event: &EventTypeInfo,
        data: &[u8],
        base_offset: u64,
    ) -> Result<(), TraceError> {
        match kind {
            AnnotationEventKind::Ignored => {}
            AnnotationEventKind::NewTrace => {
                if self.out.prologue.is_none() {
                    self.out.prologue = Some(decode_new_trace(event, data, base_offset)?);
                }
            }
            AnnotationEventKind::ThreadInfo => {
                let info = decode_thread_info(event, data, base_offset)?;
                self.out
                    .thread_names
                    .entry(info.thread_id)
                    .or_insert(info.name);
            }
            AnnotationEventKind::Session => {
                self.out.session = Some(decode_session(event, data, base_offset)?);
            }
            AnnotationEventKind::BookmarkSpec => {
                let spec = decode_bookmark_spec(event, data, base_offset)?;
                self.bookmark_specs.insert(spec.bookmark_point, spec);
            }
            AnnotationEventKind::Bookmark => {
                if self.out.bookmarks.len() >= MAX_BOOKMARKS {
                    self.out.bookmarks_dropped += 1;
                    return Ok(());
                }
                let point = read_pointer_field(event, data, "BookmarkPoint", base_offset)?;
                let cycle = read_u64_field(event, data, "Cycle", base_offset)?;
                let format = self
                    .bookmark_specs
                    .get(&point)
                    .map_or("", |spec| spec.format_string.as_str());
                let args = read_aux_bytes(event, data, "FormatArgs", base_offset)?;
                let message = args
                    .and_then(|args| render_format_message(format, &args))
                    .unwrap_or_else(|| format.to_owned());
                self.out.bookmarks.push(Bookmark { cycle, message });
            }
            AnnotationEventKind::LogCategory => {
                let (pointer, category) = decode_log_category(event, data, base_offset)?;
                self.log_categories.insert(pointer, category);
            }
            AnnotationEventKind::LogMessageSpec => {
                let (log_point, spec) = decode_log_message_spec(event, data, base_offset)?;
                self.log_specs.insert(log_point, spec);
            }
            AnnotationEventKind::CpuMetadata => {
                let metadata_id = read_u32_field(event, data, "Id", base_offset)?;
                if self.out.metadata_specs.len() >= MAX_METADATA_IDS
                    && !self.out.metadata_specs.contains_key(&metadata_id)
                {
                    self.out.metadata_ids_dropped += 1;
                    return Ok(());
                }
                let spec_id = read_u32_field(event, data, "SpecId", base_offset)?;
                self.out
                    .metadata_specs
                    .entry(metadata_id)
                    .or_insert(spec_id);
            }
            AnnotationEventKind::LogMessage => {
                if self.out.log_messages.len() >= MAX_LOG_MESSAGES {
                    self.out.log_messages_dropped += 1;
                    return Ok(());
                }
                self.out.log_messages.push(LogMessage {
                    cycle: read_u64_field(event, data, "Cycle", base_offset)?,
                    log_point: read_pointer_field(event, data, "LogPoint", base_offset)?,
                    format_args: read_aux_bytes(event, data, "FormatArgs", base_offset)?
                        .map(|args| args.into_owned()),
                });
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Annotations {
        // Categories can be declared after the specs that reference them.
        for (log_point, spec) in self.log_specs {
            let category = self
                .log_categories
                .get(&spec.category_pointer)
                .map_or_else(String::new, |category| category.name.clone());
            self.out.log_points.insert(
                log_point,
                LogPointSpec {
                    category,
                    verbosity: log_verbosity(spec.verbosity),
                    format: spec.format_string,
                },
            );
        }
        self.out.bookmarks.sort_by_key(|bookmark| bookmark.cycle);
        self.out.log_messages.sort_by_key(|message| message.cycle);
        self.out
    }
}
