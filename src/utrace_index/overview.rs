//! Zoomed-out timeline overviews that read an amount bounded by the answer.
//!
//! Overview level `k` holds every interval at least `threshold_k` long (and
//! every interval that never ended), sorted by begin and stored in chunks.
//! For a range and a limit `L`, levels are tried from the coarsest: when at
//! least `L` of a level's intervals overlapping the range are visible for at
//! least `threshold_k` inside it, they include the exact `L` longest visible
//! intervals, because any interval missing from the level is shorter than
//! the threshold. The answer is then identical to the in-memory overview.
//! Otherwise the next finer level is tried, and finally the range's pages.
//! Whole pages contribute their closing count from the directory. Exact
//! counts walk boundary pages, while upper-bound counts use the directory
//! for every page.

use rustc_hash::FxHashMap;

use super::IndexError;
use super::build::unzigzag;
use super::format::{BLOB_REF_LEN, BlobRef, Cursor, SectionKind};
use super::model::{CycleRange, IntervalQuery, OverviewResult, OverviewSource};
use super::reader::{TraceIndex, fixed_count};
use super::source::RangeSource;
use crate::utrace_monotonic_timeline::CpuTimerRef;
use crate::utrace_monotonic_timeline::persist::{
    LoadedQuery, NextPage, QueryMetadata, Resolver, RunEnd, ScopeVisitor, WalkFrame,
    timer_from_tag, walk_pages,
};

/// One chunk of an overview level.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct LevelChunk {
    level: u32,
    rows: u32,
    first_begin: u64,
    max_end: u64,
    blob: BlobRef,
}

/// A decoded level row; `end == u64::MAX` for a scope that never ended.
struct LevelRow {
    thread_id: u16,
    timer: CpuTimerRef,
    begin: u64,
    end: u64,
}

/// Rows and their metadata mappings from one decoded level chunk.
pub(super) struct LevelChunkContents {
    rows: Vec<LevelRow>,
    metadata: Vec<(u32, u32)>,
}

impl LevelChunkContents {
    fn decode(chunk: LevelChunk, bytes: Vec<u8>) -> Result<(Self, usize), IndexError> {
        let mut cursor = Cursor::new(&bytes);
        let count = cursor.varint("Level.Count")?;
        if count != u64::from(chunk.rows) {
            return Err(IndexError::malformed(
                "LevelChunk",
                "row count disagrees with the directory",
            ));
        }
        let mut rows = Vec::with_capacity(cursor.capacity::<LevelRow>(count, 4, "LevelChunk")?);
        let mut pairs = Vec::new();
        let mut previous = 0;
        for _ in 0..count {
            let begin = unzigzag(previous, cursor.varint("Level.Begin")?);
            previous = begin;
            let length = cursor.varint("Level.Length")?;
            let thread_id = u16::try_from(cursor.varint("Level.Thread")?)
                .map_err(|_| IndexError::malformed("Level.Thread", "exceeds u16"))?;
            let timer = timer_from_tag(cursor.varint("Level.Timer")?)?;
            if let CpuTimerRef::Metadata(id) = timer {
                pairs.push((id, cursor.varint_u32("Level.Spec")?));
            }
            rows.push(LevelRow {
                thread_id,
                timer,
                begin,
                end: match length {
                    0 => u64::MAX,
                    length => begin.saturating_add(length - 1),
                },
            });
        }
        cursor.finish("LevelChunk")?;
        let heap_bytes =
            rows.capacity() * size_of::<LevelRow>() + pairs.capacity() * size_of::<(u32, u32)>();
        Ok((
            Self {
                rows,
                metadata: pairs,
            },
            heap_bytes,
        ))
    }
}

impl<S: RangeSource> TraceIndex<S> {
    fn level_directory(&self) -> Result<&[LevelChunk], IndexError> {
        if let Some(chunks) = self.level_directory.get() {
            return Ok(chunks);
        }
        let bytes = self
            .read_section(SectionKind::LevelDirectory)?
            .unwrap_or_default();
        let count = fixed_count(&bytes, 24 + BLOB_REF_LEN, "LevelDirectory")?;
        let mut cursor = Cursor::new(&bytes);
        let mut chunks = Vec::with_capacity(count);
        for _ in 0..count {
            let chunk = LevelChunk {
                level: cursor.u32("Level.Index")?,
                rows: cursor.u32("Level.Rows")?,
                first_begin: cursor.u64("Level.FirstBegin")?,
                max_end: cursor.u64("Level.MaxEnd")?,
                blob: BlobRef::decode(
                    &mut cursor.reader,
                    self.file_len(),
                    self.manifest().blob_codec,
                )?,
            };
            if chunk.level as usize >= self.manifest().levels.len() {
                return Err(IndexError::malformed("LevelDirectory", "unknown level"));
            }
            chunks.push(chunk);
        }
        let _ = self.level_directory.set(chunks);
        Ok(self.level_directory.get().expect("levels loaded"))
    }

    /// The longest visible intervals of a range, as the in-memory
    /// `query_overview` returns them under half-open overlap.
    pub fn overview(&self, query: &IntervalQuery) -> Result<OverviewResult, IndexError> {
        let range = query.range.unwrap_or_else(|| self.full_range());
        let limit = query.limit.clamp(1, 10_000);
        if query.search.is_none() && range.start_cycle < range.end_cycle {
            let levels = &self.manifest().levels;
            for level in (0..levels.len()).rev() {
                let threshold = levels[level].threshold_cycles;
                let chunks = self
                    .level_directory()?
                    .iter()
                    .filter(|chunk| {
                        chunk.level as usize == level
                            && chunk.first_begin < range.end_cycle
                            && chunk.max_end > range.start_cycle
                    })
                    .copied()
                    .collect::<Vec<_>>();
                let mut resolver = Resolver::default();
                let chunks = self.load_cached(
                    &self.level_chunks,
                    &chunks,
                    |chunk| Ok(chunk.blob),
                    LevelChunkContents::decode,
                    "overview chunk",
                    |profile| &mut profile.section_decode_ms,
                )?;
                let rows_read = chunks.iter().map(|chunk| chunk.rows.len() as u64).sum();
                let candidates = chunks
                    .iter()
                    .flat_map(|chunk| chunk.rows.iter())
                    .filter(|row| query.thread_id.is_none_or(|thread| thread == row.thread_id))
                    .filter(|row| row.begin < range.end_cycle && row.end > range.start_cycle)
                    .map(|row| {
                        let end = if row.end == u64::MAX {
                            range.end_cycle
                        } else {
                            row.end.min(range.end_cycle)
                        };
                        (row.thread_id, row.timer, row.begin, end)
                    })
                    .collect::<Vec<_>>();
                let visible = candidates
                    .iter()
                    .filter(|(_, _, begin, end)| {
                        end.saturating_sub((*begin).max(range.start_cycle)) >= threshold
                    })
                    .count();
                if visible < limit {
                    continue;
                }
                let interval_count =
                    self.interval_count(range, query.thread_id, query.approximate_count)?;
                let candidate_count = candidates.len();
                for chunk in &chunks {
                    resolver.extend(&chunk.metadata);
                }
                let catalog = self.catalog()?;
                let metadata = QueryMetadata::new(catalog, &resolver, &FxHashMap::default());
                let mut timeline = LoadedQuery {
                    catalog,
                    metadata: &metadata,
                    info: self.info(),
                    incomplete: self.incomplete(),
                }
                .candidates(
                    candidates,
                    interval_count,
                    (range.start_cycle, range.end_cycle),
                    limit,
                );
                timeline.truncated =
                    interval_count > timeline.intervals.len() as u64 || candidate_count > limit;
                self.patch_interval_names(&mut timeline)?;
                return Ok(OverviewResult {
                    source: OverviewSource::Level {
                        level: level as u32,
                        threshold_cycles: threshold,
                        rows_read,
                    },
                    timeline,
                });
            }
        }
        Ok(OverviewResult {
            source: OverviewSource::Pages,
            timeline: self.page_intervals(
                &IntervalQuery {
                    range: Some(range),
                    limit,
                    ..query.clone()
                },
                true,
            )?,
        })
    }

    /// Intervals overlapping `range`. Walk boundary pages for an exact count,
    /// or count all their closes and the stack after the final page for an
    /// upper bound.
    pub(crate) fn interval_count(
        &self,
        range: CycleRange,
        thread_filter: Option<u16>,
        approximate: bool,
    ) -> Result<u64, IndexError> {
        let directory = self.directory()?;
        let mut total = 0_u64;
        let mut walks = Vec::new();
        for thread in self.threads() {
            if thread_filter.is_some_and(|wanted| wanted != thread.thread_id) {
                continue;
            }
            let window = self.window(thread, range.start_cycle, range.end_cycle)?;
            if window.is_empty() {
                continue;
            }
            let inside = |ordinal: usize| {
                let page = &directory[ordinal];
                page.begin_cycle > range.start_cycle && page.end_cycle < range.end_cycle
            };
            let last = window.end - 1;
            for ordinal in window.clone() {
                if approximate || inside(ordinal) {
                    let page = &directory[ordinal];
                    total = total
                        .checked_add(u64::from(page.entry_count - page.begin_count))
                        .ok_or_else(|| {
                            IndexError::malformed("Overview", "interval count overflows u64")
                        })?;
                } else {
                    walks.push((ordinal, ordinal == last));
                }
            }
            if approximate || inside(last) {
                // Still open at the range end: the stack at the end of the
                // last page, which is the next page's saved stack.
                let thread_end = self.thread_pages(thread).end;
                let open = if last + 1 < thread_end {
                    u64::from(directory[last + 1].stack_depth)
                } else {
                    thread.begin_count - thread.completed_scope_count
                };
                total = total.checked_add(open).ok_or_else(|| {
                    IndexError::malformed("Overview", "interval count overflows u64")
                })?;
            }
        }
        if walks.is_empty() {
            return Ok(total);
        }
        let ordinals = walks
            .iter()
            .map(|(ordinal, _)| *ordinal)
            .collect::<Vec<_>>();
        let loaded = self.load_pages(&ordinals)?;
        for ((_, last), page) in walks.iter().zip(loaded.pages) {
            let mut counter = Counter { range, count: 0 };
            let mut pages = std::iter::once(page);
            let run_end = if *last {
                RunEnd::Flush
            } else {
                RunEnd::Discard
            };
            walk_pages(
                |_: &[WalkFrame]| {
                    Ok::<_, IndexError>(
                        pages.next().map_or(NextPage::Stop(run_end), NextPage::Page),
                    )
                },
                range.start_cycle,
                range.end_cycle,
                &mut counter,
            )?;
            total = total
                .checked_add(counter.count)
                .ok_or_else(|| IndexError::malformed("Overview", "interval count overflows u64"))?;
        }
        Ok(total)
    }
}

struct Counter {
    range: CycleRange,
    count: u64,
}

impl ScopeVisitor for Counter {
    fn close(&mut self, _: &[WalkFrame], frame: &WalkFrame, end: u64, _: bool) {
        if self.range.overlaps(frame.begin, end) {
            self.count += 1;
        }
    }
}
