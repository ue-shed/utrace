//! GPU intervals per queue, with range and per-frame queries.
//!
//! Every GPU interval the dashboard pass decodes is stored, in or out of a
//! GPU frame. Pages hold one queue's intervals sorted by start timestamp.
//! Timestamps are the trace's GPU timestamps, as `GpuTimelineInterval`
//! reports them.

use super::IndexError;
use super::build::{unzigzag, zigzag};
use super::format::{BLOB_REF_LEN, BlobRef, Cursor, PutLe, SectionKind};
use super::model::{CycleRange, GpuIntervalRow, GpuQuery, GpuRangeResult, MAX_ROW_LIMIT};
use super::query::optional_id;
use super::reader::{TraceIndex, fixed_count};
use super::source::RangeSource;
use crate::utrace::{GpuTimelineDashboard, GpuTimelineInterval, GpuTimelineIntervalKind};
use crate::utrace_gpu_timeline::CapturedGpuInterval;
use crate::utrace_progress::ProgressiveFrameTiming;
use rustc_hash::{FxHashMap, FxHashSet};

/// Which GPU intervals a windowed build keeps.
///
/// GPU timestamps are compared with CPU windows only on queues whose
/// intervals mostly start inside the CPU capture, which is the evidence that
/// the queue shares the CPU clock; other queues keep every interval. On the
/// remaining queues an interval is kept when it overlaps a window or a CPU
/// frame that overlaps a window. GPU frames are kept whole: every interval of
/// a frame with one kept interval is kept, so per-frame queries are exact.
pub(crate) struct GpuRetention {
    /// `None` keeps everything (no windows).
    windows: Option<Vec<CycleRange>>,
    clocked_queues: FxHashSet<u32>,
    frames: FxHashSet<u32>,
}

impl GpuRetention {
    pub(crate) fn new(
        captured: &[CapturedGpuInterval],
        kept_windows: &[CycleRange],
        cpu_bounds: Option<(u64, u64)>,
        cpu_frames: &[ProgressiveFrameTiming],
    ) -> Self {
        if kept_windows.is_empty() {
            return Self {
                windows: None,
                clocked_queues: FxHashSet::default(),
                frames: FxHashSet::default(),
            };
        }
        let mut ranges = kept_windows.to_vec();
        ranges.extend(
            cpu_frames
                .iter()
                .filter(|frame| frame.begin_cycle < frame.end_cycle)
                .filter(|frame| {
                    CycleRange::any_overlap(kept_windows, frame.begin_cycle, frame.end_cycle)
                })
                .map(|frame| CycleRange::new(frame.begin_cycle, frame.end_cycle)),
        );
        ranges.sort_unstable_by_key(|range| (range.start_cycle, range.end_cycle));
        let mut windows = Vec::<CycleRange>::with_capacity(ranges.len());
        for range in ranges {
            match windows.last_mut() {
                Some(last) if range.start_cycle <= last.end_cycle => {
                    last.end_cycle = last.end_cycle.max(range.end_cycle);
                }
                _ => windows.push(range),
            }
        }
        // `(intervals, intervals starting inside the CPU capture)` per queue.
        let mut starts = FxHashMap::<u32, (u64, u64)>::default();
        for interval in captured {
            let entry = starts.entry(interval.queue_id).or_default();
            entry.0 += 1;
            entry.1 += u64::from(
                cpu_bounds
                    .is_some_and(|(begin, end)| (begin..=end).contains(&interval.start_timestamp)),
            );
        }
        let clocked_queues = starts
            .into_iter()
            .filter(|(_, (count, inside))| inside * 2 > *count)
            .map(|(queue, _)| queue)
            .collect::<FxHashSet<_>>();
        let mut retention = Self {
            windows: Some(windows),
            clocked_queues,
            frames: FxHashSet::default(),
        };
        let frames = captured
            .iter()
            .filter(|interval| retention.keeps_by_time(interval))
            .filter_map(|interval| interval.frame)
            .collect();
        retention.frames = frames;
        retention
    }

    fn keeps_by_time(&self, interval: &CapturedGpuInterval) -> bool {
        let Some(windows) = &self.windows else {
            return true;
        };
        !self.clocked_queues.contains(&interval.queue_id)
            || CycleRange::any_overlap(
                windows,
                interval.start_timestamp,
                interval.end_timestamp.max(interval.start_timestamp),
            )
    }

    pub(crate) fn keeps(&self, interval: &CapturedGpuInterval) -> bool {
        self.keeps_by_time(interval)
            || interval
                .frame
                .is_some_and(|frame| self.frames.contains(&frame))
    }

    pub(crate) fn keeps_frame(&self, frame: u32) -> bool {
        self.windows.is_none() || self.frames.contains(&frame)
    }
}

pub(crate) const GPU_PAGE_ROWS: usize = 2_048;
const GPU_DURATION_DELTAS: u8 = 1;

pub(crate) fn encode_gpu_page(
    sequences: &[u32],
    captured: &[CapturedGpuInterval],
    name_id: impl Fn(u32) -> u32,
) -> Vec<u8> {
    let intervals = || {
        sequences
            .iter()
            .map(|&sequence| &captured[sequence as usize])
    };
    let duration_deltas = intervals()
        .any(|row| row.duration != row.end_timestamp.saturating_sub(row.start_timestamp));
    let mut out = Vec::new();
    out.put_varint(sequences.len() as u64);
    out.put_u8(if duration_deltas {
        GPU_DURATION_DELTAS
    } else {
        0
    });
    let mut previous = 0;
    for &sequence in sequences {
        let sequence = u64::from(sequence);
        out.put_varint(zigzag(sequence, previous));
        previous = sequence;
    }
    let mut previous = captured[sequences[0] as usize].start_timestamp;
    for row in intervals() {
        out.put_varint(zigzag(row.start_timestamp, previous));
        previous = row.start_timestamp;
    }
    for row in intervals() {
        out.put_varint(zigzag(row.end_timestamp, row.start_timestamp));
    }
    if duration_deltas {
        for row in intervals() {
            let span = row.end_timestamp.saturating_sub(row.start_timestamp);
            out.put_varint(zigzag(row.duration, span));
        }
    }
    for chunk in sequences.chunks(8) {
        let kinds = chunk
            .iter()
            .enumerate()
            .fold(0, |bits, (index, &sequence)| {
                let is_breadcrumb =
                    captured[sequence as usize].kind == GpuTimelineIntervalKind::Breadcrumb;
                bits | (u8::from(is_breadcrumb) << index)
            });
        out.put_u8(kinds);
    }
    for row in intervals() {
        out.put_varint(row.spec_id.map_or(0, |id| u64::from(id) + 1));
    }
    for row in intervals() {
        out.put_varint(u64::from(name_id(row.name_id)));
    }
    for run in sequences
        .chunk_by(|&left, &right| captured[left as usize].frame == captured[right as usize].frame)
    {
        let frame = captured[run[0] as usize].frame;
        out.put_varint(frame.map_or(0, |frame| u64::from(frame) + 1));
        out.put_varint(run.len() as u64);
    }
    out
}

#[derive(Clone, Copy, Debug)]
struct GpuPage {
    queue_id: u32,
    rows: u32,
    first_start: u64,
    max_end: u64,
    blob: BlobRef,
}

/// The GPU directory, names and frame table.
pub(crate) struct GpuDirectory {
    pages: Vec<GpuPage>,
    names: Vec<String>,
    /// `(frame, begin timestamp, end timestamp, page selection end, interval count)` by frame.
    frames: Vec<(u32, u64, u64, u64, u64)>,
}

/// One stored GPU interval with its record order.
struct GpuRecord {
    sequence: u32,
    queue_id: u32,
    name_id: u32,
    kind: GpuTimelineIntervalKind,
    spec_id: Option<u32>,
    start: u64,
    end: u64,
    duration: u64,
    frame_number: Option<u32>,
}

impl<S: RangeSource> TraceIndex<S> {
    fn gpu(&self) -> Result<&GpuDirectory, IndexError> {
        if let Some(directory) = self.gpu_directory.get() {
            return Ok(directory);
        }
        let mut sections = self
            .read_sections(&[
                SectionKind::GpuDirectory,
                SectionKind::GpuNames,
                SectionKind::GpuFrames,
            ])?
            .into_iter();
        let directory = sections.next().flatten().unwrap_or_default();
        let names = sections.next().flatten().unwrap_or_default();
        let frames = sections.next().flatten().unwrap_or_default();
        let count = fixed_count(&directory, 24 + BLOB_REF_LEN, "GpuDirectory")?;
        let mut cursor = Cursor::new(&directory);
        let mut pages = Vec::with_capacity(count);
        for _ in 0..count {
            let page = GpuPage {
                queue_id: cursor.u32("GpuPage.Queue")?,
                rows: cursor.u32("GpuPage.Rows")?,
                first_start: cursor.u64("GpuPage.FirstStart")?,
                max_end: cursor.u64("GpuPage.MaxEnd")?,
                blob: BlobRef::decode(
                    &mut cursor.reader,
                    self.file_len(),
                    self.manifest().blob_codec,
                )?,
            };
            if page.rows == 0
                || page.rows as usize > GPU_PAGE_ROWS
                || page.first_start > page.max_end
            {
                return Err(IndexError::malformed(
                    "GpuDirectory",
                    "invalid page row count or time range",
                ));
            }
            pages.push(page);
        }
        let name_count = self
            .manifest()
            .section(SectionKind::GpuNames)
            .map_or(0, |section| section.item_count);
        let mut cursor = Cursor::new(&names);
        let capacity = cursor.capacity::<String>(name_count, 4, "GpuNames")?;
        let mut name_list = Vec::with_capacity(capacity);
        for _ in 0..name_count {
            name_list.push(cursor.text("GpuName")?);
        }
        cursor.finish("GpuNames")?;
        let frame_count = fixed_count(&frames, 40, "GpuFrames")?;
        let declared_frames = self
            .manifest()
            .section(SectionKind::GpuFrames)
            .map_or(0, |section| section.item_count);
        if frame_count as u64 != declared_frames {
            return Err(IndexError::malformed(
                "GpuFrames",
                "frame count disagrees with the manifest",
            ));
        }
        let mut cursor = Cursor::new(&frames);
        let mut frame_list = Vec::with_capacity(frame_count);
        for _ in 0..frame_count {
            let frame = cursor.u32("GpuFrame.Number")?;
            let _reserved = cursor.u32("GpuFrame.Reserved")?;
            let begin = cursor.u64("GpuFrame.Begin")?;
            let end = cursor.u64("GpuFrame.End")?;
            let page_end = cursor.u64("GpuFrame.PageEnd")?;
            let count = cursor.u64("GpuFrame.Count")?;
            if page_end < begin || page_end < end {
                return Err(IndexError::malformed(
                    "GpuFrames",
                    "frame page bound precedes begin or end timestamp",
                ));
            }
            frame_list.push((frame, begin, end, page_end, count));
        }
        if frame_list.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
            return Err(IndexError::malformed("GpuFrames", "frames are not sorted"));
        }
        let _ = self.gpu_directory.set(GpuDirectory {
            pages,
            names: name_list,
            frames: frame_list,
        });
        Ok(self.gpu_directory.get().expect("GPU directory loaded"))
    }

    fn gpu_records(&self, pages: &[GpuPage]) -> Result<Vec<GpuRecord>, IndexError> {
        let directory = self.gpu()?;
        let raw = self.fetch_blobs(
            &pages.iter().map(|page| page.blob).collect::<Vec<_>>(),
            "GPU page",
        )?;
        let mut records = Vec::new();
        for (page, bytes) in pages.iter().zip(raw) {
            records.extend(decode_gpu_page(page, &bytes, directory.names.len())?);
        }
        Ok(records)
    }

    /// GPU intervals overlapping a half-open range of GPU timestamps,
    /// earliest first.
    pub fn gpu_intervals(&self, query: &GpuQuery) -> Result<GpuRangeResult, IndexError> {
        let directory = self.gpu()?;
        // Without a range every stored row counts, including a zero-length one
        // at timestamp zero, which no half-open overlap test would accept.
        let overlaps = |start: u64, end: u64| {
            query
                .range
                .is_none_or(|range| start < range.end_cycle && end > range.start_cycle)
        };
        let pages = directory
            .pages
            .iter()
            .filter(|page| query.queue_id.is_none_or(|queue| queue == page.queue_id))
            .filter(|page| overlaps(page.first_start, page.max_end))
            .copied()
            .collect::<Vec<_>>();
        let mut queues = directory
            .pages
            .iter()
            .map(|page| page.queue_id)
            .collect::<Vec<_>>();
        queues.dedup();
        let mut rows = self
            .gpu_records(&pages)?
            .into_iter()
            .filter(|row| overlaps(row.start, row.end.max(row.start)))
            .collect::<Vec<_>>();
        let interval_count = rows.len() as u64;
        rows.sort_by_key(|row| (row.start, row.end, row.queue_id, row.sequence));
        let limit = query.limit.clamp(1, MAX_ROW_LIMIT);
        rows.truncate(limit);
        Ok(GpuRangeResult {
            range: query.range,
            queue_count: queues.len() as u64,
            interval_count,
            truncated: interval_count > rows.len() as u64,
            intervals: rows
                .into_iter()
                .map(|row| GpuIntervalRow {
                    queue_id: row.queue_id,
                    kind: row.kind,
                    spec_id: row.spec_id,
                    name: directory.names[row.name_id as usize].clone(),
                    start_timestamp: row.start,
                    end_timestamp: row.end,
                    duration: row.duration,
                    frame_number: row.frame_number,
                })
                .collect(),
        })
    }

    /// The GPU intervals of one GPU frame in record order, as
    /// `GpuTimelineMemoryIndex::query` returns them.
    pub fn gpu_frame(
        &self,
        frame_number: u32,
        limit: usize,
    ) -> Result<GpuTimelineDashboard, IndexError> {
        let directory = self.gpu()?;
        let limit = limit.clamp(1, MAX_ROW_LIMIT);
        let Ok(index) = directory
            .frames
            .binary_search_by_key(&frame_number, |frame| frame.0)
        else {
            return Ok(GpuTimelineDashboard {
                frame_number,
                ..GpuTimelineDashboard::default()
            });
        };
        let (_, begin, end, page_end, count) = directory.frames[index];
        let pages = directory
            .pages
            .iter()
            .filter(|page| page.first_start <= page_end && page.max_end >= begin)
            .copied()
            .collect::<Vec<_>>();
        let mut records = self
            .gpu_records(&pages)?
            .into_iter()
            .filter(|record| record.frame_number == Some(frame_number))
            .collect::<Vec<_>>();
        records.sort_by_key(|record| record.sequence);
        records.truncate(limit);
        Ok(GpuTimelineDashboard {
            frame_number,
            begin_timestamp: begin,
            end_timestamp: end,
            interval_count: count,
            truncated: count > limit as u64,
            intervals: records
                .into_iter()
                .map(|record| GpuTimelineInterval {
                    queue_id: record.queue_id,
                    kind: record.kind,
                    spec_id: record.spec_id,
                    name: directory.names[record.name_id as usize].clone(),
                    start_timestamp: record.start,
                    end_timestamp: record.end,
                    duration: record.duration,
                })
                .collect(),
        })
    }

    /// GPU frame numbers with intervals.
    pub(crate) fn gpu_frame_numbers(&self) -> Result<Vec<u32>, IndexError> {
        Ok(self.gpu()?.frames.iter().map(|frame| frame.0).collect())
    }
}

fn decode_gpu_page(
    page: &GpuPage,
    bytes: &[u8],
    names: usize,
) -> Result<Vec<GpuRecord>, IndexError> {
    let mut cursor = Cursor::new(bytes);
    let count = cursor.varint("GpuPage.Count")?;
    if count != u64::from(page.rows) || count == 0 || count > GPU_PAGE_ROWS as u64 {
        return Err(IndexError::malformed(
            "GpuPage",
            "invalid row count or directory mismatch",
        ));
    }
    let flags = cursor.u8("GpuPage.Flags")?;
    if flags & !GPU_DURATION_DELTAS != 0 {
        return Err(IndexError::malformed("GpuPage", "unknown flags"));
    }
    let has_durations = flags & GPU_DURATION_DELTAS != 0;
    let capacity =
        cursor.capacity::<GpuRecord>(count, 5 + usize::from(has_durations), "GpuPage.Columns")?;
    let bitmap_len = capacity.div_ceil(8);
    let min_bytes = capacity * (5 + usize::from(has_durations)) + bitmap_len + 2;
    if cursor.reader.remaining() < min_bytes as u64 {
        return Err(IndexError::malformed(
            "GpuPage",
            "columns exceed the page length",
        ));
    }

    let mut records = Vec::with_capacity(capacity);
    let mut previous = 0;
    for _ in 0..capacity {
        let sequence = unzigzag(previous, cursor.varint("Gpu.Sequence")?);
        previous = sequence;
        let sequence = u32::try_from(sequence)
            .map_err(|_| IndexError::malformed("Gpu.Sequence", "exceeds u32"))?;
        records.push(GpuRecord {
            sequence,
            queue_id: page.queue_id,
            name_id: 0,
            kind: GpuTimelineIntervalKind::Work,
            spec_id: None,
            start: 0,
            end: 0,
            duration: 0,
            frame_number: None,
        });
    }
    let mut previous = page.first_start;
    for (index, record) in records.iter_mut().enumerate() {
        let start = unzigzag(previous, cursor.varint("Gpu.Start")?);
        if start < previous || (index == 0 && start != previous) {
            return Err(IndexError::malformed(
                "Gpu.Start",
                "timestamps are unsorted or disagree with the directory",
            ));
        }
        record.start = start;
        previous = start;
    }
    let mut max_end = 0;
    for record in &mut records {
        let start = record.start;
        let end = unzigzag(start, cursor.varint("Gpu.End")?);
        record.end = end;
        record.duration = end.saturating_sub(start);
        max_end = max_end.max(start).max(end);
    }
    if max_end != page.max_end {
        return Err(IndexError::malformed(
            "Gpu.End",
            "timestamps disagree with the directory",
        ));
    }
    if has_durations {
        for record in &mut records {
            record.duration = unzigzag(record.duration, cursor.varint("Gpu.Duration")?);
        }
    }
    let kinds = cursor.reader.read_bytes(bitmap_len, "Gpu.Kinds")?;
    let padding = capacity % 8;
    if padding != 0 && kinds[bitmap_len - 1] >> padding != 0 {
        return Err(IndexError::malformed(
            "Gpu.Kinds",
            "bitmap has nonzero padding",
        ));
    }
    for (index, record) in records.iter_mut().enumerate() {
        if kinds[index / 8] & (1 << (index % 8)) != 0 {
            record.kind = GpuTimelineIntervalKind::Breadcrumb;
        }
        record.spec_id = optional_id(cursor.varint("Gpu.Spec")?, "Gpu.Spec")?;
    }
    for record in &mut records {
        let name_id = cursor.varint_u32("Gpu.Name")?;
        if name_id as usize >= names {
            return Err(IndexError::malformed("Gpu.Name", "name out of range"));
        }
        record.name_id = name_id;
    }
    let mut remaining = records.as_mut_slice();
    while !remaining.is_empty() {
        let frame = optional_id(cursor.varint("Gpu.Frame")?, "Gpu.Frame")?;
        let len = cursor.varint_u32("Gpu.FrameRunLength")? as usize;
        if len == 0 || len > remaining.len() {
            return Err(IndexError::malformed(
                "Gpu.Frame",
                "invalid frame run length",
            ));
        }
        let (run, rest) = remaining.split_at_mut(len);
        for record in run {
            record.frame_number = frame;
        }
        remaining = rest;
    }
    cursor.finish("GpuPage")?;
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_columns_handle_duration_adjustments_and_reject_invalid_runs() {
        let mut captured = [
            CapturedGpuInterval {
                queue_id: 2,
                kind: GpuTimelineIntervalKind::Breadcrumb,
                spec_id: Some(u32::MAX),
                name_id: 0,
                start_timestamp: 90,
                end_timestamp: 88,
                duration: 7,
                frame: Some(3),
            },
            CapturedGpuInterval {
                queue_id: 2,
                kind: GpuTimelineIntervalKind::Work,
                spec_id: None,
                name_id: 1,
                start_timestamp: 70,
                end_timestamp: 80,
                duration: 7,
                frame: Some(3),
            },
        ];
        let page = GpuPage {
            queue_id: 2,
            rows: 2,
            first_start: 70,
            max_end: 90,
            blob: BlobRef::default(),
        };
        let mut body = encode_gpu_page(&[1, 0], &captured, |id| id);
        assert_eq!(body[1], GPU_DURATION_DELTAS);
        let decoded = decode_gpu_page(&page, &body, 2).unwrap();
        for (record, sequence) in decoded.iter().zip([1, 0]) {
            let expected = &captured[sequence];
            assert_eq!(record.sequence as usize, sequence);
            assert_eq!(record.spec_id, expected.spec_id);
            assert_eq!(record.name_id, expected.name_id);
            assert_eq!(record.kind, expected.kind);
            assert_eq!(record.end, expected.end_timestamp);
            assert_eq!(record.duration, expected.duration);
            assert_eq!(record.frame_number, expected.frame);
        }

        *body.last_mut().unwrap() = 3;
        assert!(decode_gpu_page(&page, &body, 2).is_err());
        *body.last_mut().unwrap() = 0;
        assert!(decode_gpu_page(&page, &body, 2).is_err());

        captured[0].duration = 0;
        captured[1].duration = 10;
        let body = encode_gpu_page(&[1, 0], &captured, |id| id);
        assert_eq!(body[1], 0);
        let decoded = decode_gpu_page(&page, &body, 2).unwrap();
        assert_eq!(decoded[0].duration, 10);
        assert_eq!(decoded[1].duration, 0);
    }
}
