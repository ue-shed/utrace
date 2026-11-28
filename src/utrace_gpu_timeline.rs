//! Bounded in-memory GPU timeline index for repeated browser queries.

use std::collections::BTreeMap;

use rustc_hash::FxHashMap;

use crate::utrace::{GpuTimelineDashboard, GpuTimelineInterval, GpuTimelineIntervalKind};
use crate::utrace_timeline::SinkAppetite;

pub const DEFAULT_MAX_GPU_INDEXED_INTERVALS: usize = 1_000_000;
pub const MAX_GPU_QUERY_INTERVALS: usize = 10_000;
const MAX_GPU_INDEXED_FRAMES: usize = 100_000;
const NONE_SPEC_ID: u32 = u32::MAX;

pub(crate) trait GpuTimelineSink {
    fn note(
        &mut self,
        active_frame: Option<u32>,
        start_timestamp: u64,
        end_timestamp: u64,
    ) -> SinkAppetite;

    fn record(&mut self, interval: GpuTimelineIntervalView<'_>, active_frame: Option<u32>);
}

/// Borrowed provider output; only retained UI rows and new interned names allocate.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GpuTimelineIntervalView<'a> {
    pub queue_id: u32,
    pub kind: GpuTimelineIntervalKind,
    pub spec_id: Option<u32>,
    pub name: &'a str,
    pub start_timestamp: u64,
    pub end_timestamp: u64,
    pub duration: u64,
}

impl From<GpuTimelineIntervalView<'_>> for GpuTimelineInterval {
    fn from(interval: GpuTimelineIntervalView<'_>) -> Self {
        Self {
            queue_id: interval.queue_id,
            kind: interval.kind,
            spec_id: interval.spec_id,
            name: interval.name.to_owned(),
            start_timestamp: interval.start_timestamp,
            end_timestamp: interval.end_timestamp,
            duration: interval.duration,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct StoredGpuInterval {
    queue_id: u32,
    kind: GpuTimelineIntervalKind,
    spec_id: u32,
    name_id: u32,
    start_timestamp: u64,
    end_timestamp: u64,
    duration: u64,
}

#[derive(Clone, Debug, Default)]
struct StoredGpuFrame {
    begin_timestamp: Option<u64>,
    end_timestamp: Option<u64>,
    interval_count: u64,
    truncated: bool,
    intervals: Vec<StoredGpuInterval>,
}

/// One GPU interval kept by a capture-all builder, in record order.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CapturedGpuInterval {
    pub(crate) queue_id: u32,
    pub(crate) kind: GpuTimelineIntervalKind,
    pub(crate) spec_id: Option<u32>,
    pub(crate) name_id: u32,
    pub(crate) start_timestamp: u64,
    pub(crate) end_timestamp: u64,
    pub(crate) duration: u64,
    /// GPU frame active on the queue when the interval was recorded.
    pub(crate) frame: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct GpuTimelineMemoryIndex {
    globally_truncated: bool,
    strings: Vec<String>,
    frames: BTreeMap<u32, StoredGpuFrame>,
    captured: Vec<CapturedGpuInterval>,
}

impl GpuTimelineMemoryIndex {
    /// Interned names and every interval, when built with `capturing_all`.
    pub(crate) fn captured(&self) -> (&[String], &[CapturedGpuInterval]) {
        (&self.strings, &self.captured)
    }

    /// Frame numbers this bounded index holds.
    pub(crate) fn frame_numbers(&self) -> impl Iterator<Item = u32> + '_ {
        self.frames.keys().copied()
    }

    #[must_use]
    pub fn query(&self, frame_number: u32, limit: Option<usize>) -> GpuTimelineDashboard {
        let limit = limit.unwrap_or(500).clamp(1, MAX_GPU_QUERY_INTERVALS);
        let Some(frame) = self.frames.get(&frame_number) else {
            return GpuTimelineDashboard {
                frame_number,
                truncated: self.globally_truncated,
                ..GpuTimelineDashboard::default()
            };
        };
        let begin_timestamp = frame.begin_timestamp.unwrap_or(0);
        let intervals = frame
            .intervals
            .iter()
            .take(limit)
            .map(|record| GpuTimelineInterval {
                queue_id: record.queue_id,
                kind: record.kind,
                spec_id: (record.spec_id != NONE_SPEC_ID).then_some(record.spec_id),
                name: self.strings[usize::try_from(record.name_id).unwrap()].clone(),
                start_timestamp: record.start_timestamp,
                end_timestamp: record.end_timestamp,
                duration: record.duration,
            })
            .collect::<Vec<_>>();
        GpuTimelineDashboard {
            frame_number,
            begin_timestamp,
            end_timestamp: frame.end_timestamp.unwrap_or(begin_timestamp),
            interval_count: frame.interval_count,
            truncated: frame.truncated
                || frame.interval_count > u64::try_from(limit).unwrap_or(u64::MAX),
            intervals,
        }
    }
}

pub(crate) struct GpuTimelineIndexBuilder {
    /// Also keep every interval, in or out of a frame and beyond the cap.
    captured: Option<Vec<CapturedGpuInterval>>,
    /// Whether the frame index accepted the interval last noted.
    frame_accepted: bool,
    max_intervals: usize,
    indexed_intervals: usize,
    globally_truncated: bool,
    strings: Vec<String>,
    string_ids: FxHashMap<String, u32>,
    frames: BTreeMap<u32, StoredGpuFrame>,
}

impl GpuTimelineIndexBuilder {
    pub(crate) fn new(max_intervals: usize) -> Self {
        Self {
            captured: None,
            frame_accepted: false,
            max_intervals,
            indexed_intervals: 0,
            globally_truncated: false,
            strings: Vec::new(),
            string_ids: FxHashMap::default(),
            frames: BTreeMap::new(),
        }
    }

    #[must_use]
    pub(crate) fn capturing_all(mut self, capture: bool) -> Self {
        self.captured = capture.then(Vec::new);
        self
    }

    pub(crate) fn finish(self) -> GpuTimelineMemoryIndex {
        GpuTimelineMemoryIndex {
            globally_truncated: self.globally_truncated,
            strings: self.strings,
            frames: self.frames,
            captured: self.captured.unwrap_or_default(),
        }
    }

    fn intern(&mut self, value: &str) -> u32 {
        if let Some(&id) = self.string_ids.get(value) {
            return id;
        }
        let id = u32::try_from(self.strings.len()).unwrap();
        self.strings.push(value.to_owned());
        self.string_ids.insert(value.to_owned(), id);
        id
    }
}

impl GpuTimelineSink for GpuTimelineIndexBuilder {
    fn note(
        &mut self,
        active_frame: Option<u32>,
        start_timestamp: u64,
        end_timestamp: u64,
    ) -> SinkAppetite {
        let appetite = self.frame_appetite(active_frame, start_timestamp, end_timestamp);
        self.frame_accepted = appetite == SinkAppetite::WantsRecord;
        if self.captured.is_some() {
            SinkAppetite::WantsRecord
        } else {
            appetite
        }
    }

    fn record(&mut self, interval: GpuTimelineIntervalView<'_>, active_frame: Option<u32>) {
        let name_id = self.intern(interval.name);
        if let Some(captured) = self.captured.as_mut() {
            captured.push(CapturedGpuInterval {
                queue_id: interval.queue_id,
                kind: interval.kind,
                spec_id: interval.spec_id,
                name_id,
                start_timestamp: interval.start_timestamp,
                end_timestamp: interval.end_timestamp,
                duration: interval.duration,
                frame: active_frame,
            });
        }
        if !self.frame_accepted {
            return;
        }
        self.record_in_frame(interval, active_frame, name_id);
    }
}

impl GpuTimelineIndexBuilder {
    fn frame_appetite(
        &mut self,
        active_frame: Option<u32>,
        start_timestamp: u64,
        end_timestamp: u64,
    ) -> SinkAppetite {
        let Some(frame_number) = active_frame else {
            return SinkAppetite::Full;
        };
        if !self.frames.contains_key(&frame_number) && self.frames.len() >= MAX_GPU_INDEXED_FRAMES {
            self.globally_truncated = true;
            return SinkAppetite::Full;
        }
        let frame = self.frames.entry(frame_number).or_default();
        frame.begin_timestamp = Some(
            frame
                .begin_timestamp
                .map_or(start_timestamp, |begin| begin.min(start_timestamp)),
        );
        frame.end_timestamp = Some(
            frame
                .end_timestamp
                .map_or(end_timestamp, |end| end.max(end_timestamp)),
        );
        frame.interval_count = frame.interval_count.saturating_add(1);
        if self.indexed_intervals >= self.max_intervals {
            self.globally_truncated = true;
            frame.truncated = true;
            return SinkAppetite::Full;
        }
        SinkAppetite::WantsRecord
    }

    fn record_in_frame(
        &mut self,
        interval: GpuTimelineIntervalView<'_>,
        active_frame: Option<u32>,
        name_id: u32,
    ) {
        let frame_number = active_frame.expect("GPU sink requested a record without a frame");
        self.frames
            .get_mut(&frame_number)
            .expect("GPU sink frame was registered by note")
            .intervals
            .push(StoredGpuInterval {
                queue_id: interval.queue_id,
                kind: interval.kind,
                spec_id: interval.spec_id.unwrap_or(NONE_SPEC_ID),
                name_id,
                start_timestamp: interval.start_timestamp,
                end_timestamp: interval.end_timestamp,
                duration: interval.duration,
            });
        self.indexed_intervals += 1;
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GpuTimelineCollector {
    frame_number: u32,
    limit: usize,
    begin_timestamp: Option<u64>,
    end_timestamp: Option<u64>,
    interval_count: u64,
    truncated: bool,
    intervals: Vec<GpuTimelineInterval>,
}

impl GpuTimelineCollector {
    pub(crate) fn new(frame_number: u32, limit: usize) -> Self {
        Self {
            frame_number,
            limit,
            begin_timestamp: None,
            end_timestamp: None,
            interval_count: 0,
            truncated: false,
            intervals: Vec::new(),
        }
    }

    pub(crate) fn into_dashboard(self) -> GpuTimelineDashboard {
        let begin_timestamp = self.begin_timestamp.unwrap_or(0);
        GpuTimelineDashboard {
            frame_number: self.frame_number,
            begin_timestamp,
            end_timestamp: self.end_timestamp.unwrap_or(begin_timestamp),
            interval_count: self.interval_count,
            truncated: self.truncated,
            intervals: self.intervals,
        }
    }
}

impl GpuTimelineSink for GpuTimelineCollector {
    fn note(
        &mut self,
        active_frame: Option<u32>,
        start_timestamp: u64,
        end_timestamp: u64,
    ) -> SinkAppetite {
        if active_frame != Some(self.frame_number) {
            return SinkAppetite::Full;
        }
        self.begin_timestamp = Some(
            self.begin_timestamp
                .map_or(start_timestamp, |begin| begin.min(start_timestamp)),
        );
        self.end_timestamp = Some(
            self.end_timestamp
                .map_or(end_timestamp, |end| end.max(end_timestamp)),
        );
        self.interval_count = self.interval_count.saturating_add(1);
        if self.intervals.len() >= self.limit {
            self.truncated = true;
            return SinkAppetite::Full;
        }
        SinkAppetite::WantsRecord
    }

    fn record(&mut self, interval: GpuTimelineIntervalView<'_>, active_frame: Option<u32>) {
        debug_assert_eq!(active_frame, Some(self.frame_number));
        self.intervals.push(interval.into());
    }
}

pub(crate) struct GpuTimelineFanout<'a> {
    collector: &'a mut GpuTimelineCollector,
    index: &'a mut dyn GpuTimelineSink,
    collector_wants_record: bool,
    index_wants_record: bool,
}

impl<'a> GpuTimelineFanout<'a> {
    pub(crate) fn new(
        collector: &'a mut GpuTimelineCollector,
        index: &'a mut dyn GpuTimelineSink,
    ) -> Self {
        Self {
            collector,
            index,
            collector_wants_record: false,
            index_wants_record: false,
        }
    }
}

impl GpuTimelineSink for GpuTimelineFanout<'_> {
    fn note(
        &mut self,
        active_frame: Option<u32>,
        start_timestamp: u64,
        end_timestamp: u64,
    ) -> SinkAppetite {
        self.collector_wants_record =
            self.collector
                .note(active_frame, start_timestamp, end_timestamp)
                == SinkAppetite::WantsRecord;
        self.index_wants_record = self
            .index
            .note(active_frame, start_timestamp, end_timestamp)
            == SinkAppetite::WantsRecord;
        if self.collector_wants_record || self.index_wants_record {
            SinkAppetite::WantsRecord
        } else {
            SinkAppetite::Full
        }
    }

    fn record(&mut self, interval: GpuTimelineIntervalView<'_>, active_frame: Option<u32>) {
        match (self.collector_wants_record, self.index_wants_record) {
            (true, true) => {
                self.collector.record(interval, active_frame);
                self.index.record(interval, active_frame);
            }
            (true, false) => self.collector.record(interval, active_frame),
            (false, true) => self.index.record(interval, active_frame),
            (false, false) => debug_assert!(false, "record called without a GPU sink appetite"),
        }
    }
}

pub(crate) enum GpuTimelineSinks<'a> {
    Collector(&'a mut GpuTimelineCollector),
    Index(&'a mut dyn GpuTimelineSink),
    Both(GpuTimelineFanout<'a>),
}

impl GpuTimelineSink for GpuTimelineSinks<'_> {
    fn note(
        &mut self,
        active_frame: Option<u32>,
        start_timestamp: u64,
        end_timestamp: u64,
    ) -> SinkAppetite {
        match self {
            Self::Collector(sink) => sink.note(active_frame, start_timestamp, end_timestamp),
            Self::Index(sink) => sink.note(active_frame, start_timestamp, end_timestamp),
            Self::Both(sink) => sink.note(active_frame, start_timestamp, end_timestamp),
        }
    }

    fn record(&mut self, interval: GpuTimelineIntervalView<'_>, active_frame: Option<u32>) {
        match self {
            Self::Collector(sink) => sink.record(interval, active_frame),
            Self::Index(sink) => sink.record(interval, active_frame),
            Self::Both(sink) => sink.record(interval, active_frame),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        builder: &mut GpuTimelineIndexBuilder,
        frame_number: u32,
        name: &str,
        start_timestamp: u64,
        end_timestamp: u64,
    ) {
        if builder.note(Some(frame_number), start_timestamp, end_timestamp)
            == SinkAppetite::WantsRecord
        {
            builder.record(
                GpuTimelineIntervalView {
                    queue_id: 3,
                    kind: GpuTimelineIntervalKind::Breadcrumb,
                    spec_id: Some(7),
                    name,
                    start_timestamp,
                    end_timestamp,
                    duration: end_timestamp - start_timestamp,
                },
                Some(frame_number),
            );
        }
    }

    #[test]
    fn queries_one_frame_without_exposing_other_frames() {
        let mut builder = GpuTimelineIndexBuilder::new(10);
        record(&mut builder, 4, "Frame four", 10, 20);
        record(&mut builder, 5, "Frame five", 30, 50);
        let result = builder.finish().query(5, Some(10));

        assert_eq!(result.frame_number, 5);
        assert_eq!(result.begin_timestamp, 30);
        assert_eq!(result.end_timestamp, 50);
        assert_eq!(result.interval_count, 1);
        assert_eq!(result.intervals[0].name, "Frame five");
        assert!(!result.truncated);
    }

    #[test]
    fn reports_index_and_query_bounds() {
        let mut builder = GpuTimelineIndexBuilder::new(2);
        record(&mut builder, 9, "One", 10, 20);
        record(&mut builder, 9, "Two", 20, 30);
        record(&mut builder, 9, "Three", 30, 40);
        let index = builder.finish();
        let bounded = index.query(9, Some(1));

        assert_eq!(bounded.interval_count, 3);
        assert_eq!(bounded.intervals.len(), 1);
        assert!(bounded.truncated);
    }

    #[test]
    fn fanout_owns_retained_names_and_preserves_independent_limits() {
        let mut index = GpuTimelineIndexBuilder::new(3);
        let mut collector = GpuTimelineCollector::new(7, 1);
        {
            let mut sinks = GpuTimelineFanout::new(&mut collector, &mut index);
            for (frame, start) in [(7, 10), (7, 20), (8, 30), (8, 40)] {
                let name = String::from("Repeated name");
                if sinks.note(Some(frame), start, start + 5) == SinkAppetite::WantsRecord {
                    sinks.record(
                        GpuTimelineIntervalView {
                            queue_id: 3,
                            kind: GpuTimelineIntervalKind::Breadcrumb,
                            spec_id: Some(11),
                            name: &name,
                            start_timestamp: start,
                            end_timestamp: start + 5,
                            duration: 5,
                        },
                        Some(frame),
                    );
                }
            }
        }
        assert_eq!(index.strings.len(), 1);
        let index = index.finish();
        let selected = collector.into_dashboard();
        assert_eq!(selected.intervals, index.query(7, Some(1)).intervals);
        assert_eq!(selected.interval_count, 2);
        assert!(selected.truncated);
        let other = index.query(8, Some(10));
        assert_eq!(other.interval_count, 2);
        assert_eq!(other.intervals.len(), 1);
        assert_eq!(other.intervals[0].name, "Repeated name");
        assert!(other.truncated);
    }
}
