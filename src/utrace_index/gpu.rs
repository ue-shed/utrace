//! GPU intervals per queue, with range and per-frame queries.
//!
//! Every GPU interval the dashboard pass decodes is stored, in or out of a
//! GPU frame. Pages hold one queue's intervals sorted by start timestamp.
//! Timestamps are the trace's GPU timestamps, as `GpuTimelineInterval`
//! reports them.

use super::IndexError;
use super::build::unzigzag;
use super::format::{BLOB_REF_LEN, BlobRef, Cursor, SectionKind};
use super::model::{CycleRange, GpuIntervalRow, GpuQuery, GpuRangeResult, MAX_ROW_LIMIT};
use super::reader::{TraceIndex, fixed_count};
use super::source::RangeSource;
use crate::utrace::{GpuTimelineDashboard, GpuTimelineInterval, GpuTimelineIntervalKind};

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
    /// `(frame, begin timestamp, end timestamp, interval count)` by frame.
    frames: Vec<(u32, u64, u64, u64)>,
}

/// One stored GPU interval with its record order.
struct GpuRecord {
    sequence: u32,
    row: GpuIntervalRow,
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
            pages.push(GpuPage {
                queue_id: cursor.u32("GpuPage.Queue")?,
                rows: cursor.u32("GpuPage.Rows")?,
                first_start: cursor.u64("GpuPage.FirstStart")?,
                max_end: cursor.u64("GpuPage.MaxEnd")?,
                blob: BlobRef::decode(&mut cursor.reader, self.file_len())?,
            });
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
        let frame_count = fixed_count(&frames, 32, "GpuFrames")?;
        let mut cursor = Cursor::new(&frames);
        let mut frame_list = Vec::with_capacity(frame_count);
        for _ in 0..frame_count {
            let frame = cursor.u32("GpuFrame.Number")?;
            let _reserved = cursor.u32("GpuFrame.Reserved")?;
            frame_list.push((
                frame,
                cursor.u64("GpuFrame.Begin")?,
                cursor.u64("GpuFrame.End")?,
                cursor.u64("GpuFrame.Count")?,
            ));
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
            let mut cursor = Cursor::new(&bytes);
            let count = cursor.varint("GpuPage.Count")?;
            if count != u64::from(page.rows) {
                return Err(IndexError::malformed(
                    "GpuPage",
                    "row count disagrees with the directory",
                ));
            }
            let mut previous = 0;
            for _ in 0..count {
                let sequence = cursor.varint_u32("Gpu.Sequence")?;
                let start = unzigzag(previous, cursor.varint("Gpu.Start")?);
                previous = start;
                let end = unzigzag(start, cursor.varint("Gpu.End")?);
                let duration = cursor.varint("Gpu.Duration")?;
                let kind = match cursor.u8("Gpu.Kind")? {
                    0 => GpuTimelineIntervalKind::Work,
                    1 => GpuTimelineIntervalKind::Breadcrumb,
                    _ => return Err(IndexError::malformed("Gpu.Kind", "unknown kind")),
                };
                let spec_id = match cursor.varint("Gpu.Spec")? {
                    0 => None,
                    value => Some(
                        u32::try_from(value - 1)
                            .map_err(|_| IndexError::malformed("Gpu.Spec", "exceeds u32"))?,
                    ),
                };
                let name_id = cursor.varint("Gpu.Name")? as usize;
                let name = directory
                    .names
                    .get(name_id)
                    .ok_or_else(|| IndexError::malformed("Gpu.Name", "name out of range"))?
                    .clone();
                let frame_number = match cursor.varint("Gpu.Frame")? {
                    0 => None,
                    value => Some(
                        u32::try_from(value - 1)
                            .map_err(|_| IndexError::malformed("Gpu.Frame", "exceeds u32"))?,
                    ),
                };
                records.push(GpuRecord {
                    sequence,
                    row: GpuIntervalRow {
                        queue_id: page.queue_id,
                        kind,
                        spec_id,
                        name,
                        start_timestamp: start,
                        end_timestamp: end,
                        duration,
                        frame_number,
                    },
                });
            }
            cursor.finish("GpuPage")?;
        }
        Ok(records)
    }

    /// GPU intervals overlapping a half-open range of GPU timestamps,
    /// earliest first.
    pub fn gpu_intervals(&self, query: &GpuQuery) -> Result<GpuRangeResult, IndexError> {
        let directory = self.gpu()?;
        let range = query.range.unwrap_or(CycleRange::new(0, u64::MAX));
        let pages = directory
            .pages
            .iter()
            .filter(|page| query.queue_id.is_none_or(|queue| queue == page.queue_id))
            .filter(|page| page.first_start < range.end_cycle && page.max_end > range.start_cycle)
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
            .filter(|record| {
                let row = &record.row;
                row.start_timestamp < range.end_cycle
                    && row.end_timestamp.max(row.start_timestamp) > range.start_cycle
            })
            .collect::<Vec<_>>();
        let interval_count = rows.len() as u64;
        rows.sort_by_key(|record| {
            (
                record.row.start_timestamp,
                record.row.end_timestamp,
                record.row.queue_id,
                record.sequence,
            )
        });
        let limit = query.limit.clamp(1, MAX_ROW_LIMIT);
        rows.truncate(limit);
        Ok(GpuRangeResult {
            range: query.range,
            queue_count: queues.len() as u64,
            interval_count,
            truncated: interval_count > rows.len() as u64,
            intervals: rows.into_iter().map(|record| record.row).collect(),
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
        let (_, begin, end, count) = directory.frames[index];
        let pages = directory
            .pages
            .iter()
            .filter(|page| page.first_start <= end && page.max_end >= begin)
            .copied()
            .collect::<Vec<_>>();
        let mut records = self
            .gpu_records(&pages)?
            .into_iter()
            .filter(|record| record.row.frame_number == Some(frame_number))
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
                    queue_id: record.row.queue_id,
                    kind: record.row.kind,
                    spec_id: record.row.spec_id,
                    name: record.row.name,
                    start_timestamp: record.row.start_timestamp,
                    end_timestamp: record.row.end_timestamp,
                    duration: record.row.duration,
                })
                .collect(),
        })
    }

    /// GPU frame numbers with intervals.
    pub(crate) fn gpu_frame_numbers(&self) -> Result<Vec<u32>, IndexError> {
        Ok(self.gpu()?.frames.iter().map(|frame| frame.0).collect())
    }
}
