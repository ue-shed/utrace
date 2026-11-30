//! Requests, and a plan/supply session for callers that fetch bytes
//! themselves (a browser over HTTP range requests or `File.slice`).
//!
//! [`IndexSession`] performs no I/O. [`IndexSession::run`] either finishes a
//! request or returns the byte ranges it needs next; the caller fetches them,
//! hands them to [`IndexSession::supply`], and calls `run` again with the same
//! request. Each round advances one dependent stage (catalog and directory,
//! then postings or blobs, then pages), and decoded catalogs stay cached for
//! later requests, so typical requests finish in two to four rounds.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::rc::Rc;

use serde::Serialize;

use super::IndexError;
use super::format::{Manifest, SectionKind};
use super::model::{
    BookmarksResult, ButterflyQuery, ButterflyResult, CallTreeQuery, CallTreeResult, CycleRange,
    FrameRecord, GpuQuery, GpuRangeResult, InstanceQuery, InstancesResult, IntervalQuery,
    LogsResult, OverviewResult,
};
use super::reader::TraceIndex;
use super::source::{RangeSource, ReadStats};
use crate::utrace::{CpuTimelineQueryResult, GpuTimelineDashboard};
use crate::utrace_timer_stats::{CpuTimerStatsQuery, CpuTimerStatsResult};

/// One question for an index.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum IndexRequest {
    Manifest,
    Frames,
    Intervals(IntervalQuery),
    Overview(IntervalQuery),
    TimerStats(CpuTimerStatsQuery),
    Instances(InstanceQuery),
    Butterfly(ButterflyQuery),
    CallTree(CallTreeQuery),
    Bookmarks {
        range: Option<CycleRange>,
        limit: usize,
    },
    Logs {
        range: Option<CycleRange>,
        limit: usize,
    },
    GpuIntervals(GpuQuery),
    GpuFrame {
        frame_number: u32,
        limit: usize,
    },
    /// An embedded JSON section: digest, dashboard or inventory.
    Json(SectionKind),
}

/// The answer to an [`IndexRequest`].
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "result")]
#[non_exhaustive]
pub enum IndexResponse {
    Manifest(Box<Manifest>),
    Frames(Vec<FrameRecord>),
    Intervals(CpuTimelineQueryResult),
    Overview(OverviewResult),
    TimerStats(CpuTimerStatsResult),
    Instances(InstancesResult),
    Butterfly(ButterflyResult),
    CallTree(CallTreeResult),
    Bookmarks(BookmarksResult),
    Logs(LogsResult),
    GpuIntervals(GpuRangeResult),
    GpuFrame(GpuTimelineDashboard),
    /// The section's JSON text; `None` when the index has no such section.
    Json(Option<String>),
}

impl<S: RangeSource> TraceIndex<S> {
    /// Answer one request, reading through this index's source.
    pub fn execute(&self, request: &IndexRequest) -> Result<IndexResponse, IndexError> {
        Ok(match request {
            IndexRequest::Manifest => IndexResponse::Manifest(Box::new(self.manifest().clone())),
            IndexRequest::Frames => IndexResponse::Frames(self.frames()?.to_vec()),
            IndexRequest::Intervals(query) => IndexResponse::Intervals(self.intervals(query)?),
            IndexRequest::Overview(query) => IndexResponse::Overview(self.overview(query)?),
            IndexRequest::TimerStats(query) => IndexResponse::TimerStats(self.timer_stats(query)?),
            IndexRequest::Instances(query) => IndexResponse::Instances(self.instances(query)?),
            IndexRequest::Butterfly(query) => IndexResponse::Butterfly(self.butterfly(query)?),
            IndexRequest::CallTree(query) => IndexResponse::CallTree(self.call_tree(query)?),
            IndexRequest::Bookmarks { range, limit } => {
                IndexResponse::Bookmarks(self.bookmarks(*range, *limit)?)
            }
            IndexRequest::Logs { range, limit } => IndexResponse::Logs(self.logs(*range, *limit)?),
            IndexRequest::GpuIntervals(query) => {
                IndexResponse::GpuIntervals(self.gpu_intervals(query)?)
            }
            IndexRequest::GpuFrame {
                frame_number,
                limit,
            } => IndexResponse::GpuFrame(self.gpu_frame(*frame_number, *limit)?),
            IndexRequest::Json(kind) => IndexResponse::Json(self.json_section(*kind)?),
        })
    }
}

/// A byte range a session needs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct ByteRange {
    pub offset: u64,
    pub len: u64,
}

/// Progress of a session call.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Step<T> {
    /// Fetch these ranges, supply them, and call again.
    Need(Vec<ByteRange>),
    Done(T),
}

#[derive(Default)]
struct SupplyState {
    len: u64,
    /// Disjoint, non-touching intervals of supplied bytes by start offset.
    buffers: BTreeMap<u64, Vec<u8>>,
    /// Ranges asked for but not supplied, from the failed read.
    missing: Vec<(u64, usize)>,
    stats: ReadStats,
    supplied_this_round: bool,
}

impl SupplyState {
    fn find(&self, offset: u64, len: usize) -> Option<&[u8]> {
        if len == 0 {
            return Some(&[]);
        }
        let (start, bytes) = self.buffers.range(..=offset).next_back()?;
        let from = usize::try_from(offset - start).ok()?;
        let to = from.checked_add(len)?;
        bytes.get(from..to)
    }

    fn supply(&mut self, offset: u64, bytes: Vec<u8>) {
        let len = bytes.len() as u64;
        let Some(end) = offset.checked_add(len) else {
            return;
        };
        if len == 0 || end > self.len {
            return;
        }
        self.stats.requests += 1;
        self.stats.bytes += len;
        if !std::mem::replace(&mut self.supplied_this_round, true) {
            self.stats.round_trips += 1;
        }

        // Incoming bytes take precedence over any cached bytes in [offset, end),
        // while preserving cached bytes strictly before `offset` or after `end`.
        // A buffer touching or overlapping the start is truncated and extended
        // in place, so increasing adjacent supplies grow it geometrically
        // instead of recopying it each time.
        let mut merged_start = offset;
        let mut prefix = None;
        let mut suffix = Vec::new();
        let touching = self
            .buffers
            .range(..=offset)
            .next_back()
            .filter(|(start, previous)| **start + previous.len() as u64 >= offset)
            .map(|(&start, _)| start);
        if let Some(start) = touching {
            let mut previous = self.buffers.remove(&start).expect("buffer found above");
            if start + previous.len() as u64 > end {
                suffix.extend_from_slice(&previous[(end - start) as usize..]);
            }
            previous.truncate((offset - start) as usize);
            merged_start = start;
            prefix = Some(previous);
        }
        let following = self
            .buffers
            .range(offset..=end)
            .map(|(&next, _)| next)
            .collect::<Vec<_>>();
        for next in following {
            let buffer = self.buffers.remove(&next).expect("buffer listed above");
            if next + buffer.len() as u64 > end {
                suffix.extend_from_slice(&buffer[(end - next) as usize..]);
            }
        }

        let mut merged = match prefix {
            Some(mut prefix) if !prefix.is_empty() => {
                prefix.extend_from_slice(&bytes);
                prefix
            }
            _ => bytes,
        };
        merged.extend_from_slice(&suffix);
        self.buffers.insert(merged_start, merged);
    }
}

/// A range source backed by supplied buffers. A read of anything not
/// supplied records the missing ranges and fails with `WouldBlock`.
#[derive(Clone)]
struct SupplySource(Rc<RefCell<SupplyState>>);

impl RangeSource for SupplySource {
    fn len(&self) -> u64 {
        self.0.borrow().len
    }

    fn read_range(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        Ok(self.read_ranges(&[(offset, len)])?.remove(0))
    }

    fn read_ranges(&self, ranges: &[(u64, usize)]) -> io::Result<Vec<Vec<u8>>> {
        let mut state = self.0.borrow_mut();
        let found = ranges
            .iter()
            .map(|&(offset, len)| state.find(offset, len))
            .collect::<Vec<_>>();
        if found.iter().any(Option::is_none) {
            state.missing = ranges
                .iter()
                .zip(&found)
                .filter(|(_, bytes)| bytes.is_none())
                .map(|(range, _)| *range)
                .collect();
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "index bytes not supplied yet",
            ));
        }
        Ok(found.into_iter().flatten().map(<[u8]>::to_vec).collect())
    }
}

/// An index opened and queried with bytes the caller fetches.
pub struct IndexSession {
    state: Rc<RefCell<SupplyState>>,
    index: Option<TraceIndex<SupplySource>>,
}

impl IndexSession {
    /// A session over an index of `index_len` bytes.
    #[must_use]
    pub fn new(index_len: u64) -> Self {
        Self {
            state: Rc::new(RefCell::new(SupplyState {
                len: index_len,
                ..SupplyState::default()
            })),
            index: None,
        }
    }

    /// Hand over bytes starting at `offset` (normally one requested range).
    /// Empty ranges and ranges outside the index are ignored.
    pub fn supply(&mut self, offset: u64, bytes: Vec<u8>) {
        self.state.borrow_mut().supply(offset, bytes);
    }

    /// Supplied ranges and bytes, with all supplies between attempts counted
    /// as a single round trip.
    #[must_use]
    pub fn stats(&self) -> ReadStats {
        self.state.borrow().stats
    }

    #[cfg(test)]
    pub(super) fn read_profile(&self) -> Option<super::reader::ReadProfile> {
        self.index.as_ref().map(TraceIndex::profile)
    }

    /// Drop supplied bytes. Decoded data stays cached.
    pub fn release_buffers(&mut self) {
        let mut state = self.state.borrow_mut();
        state.buffers.clear();
        state.supplied_this_round = false;
    }

    pub fn manifest(&self) -> Option<&Manifest> {
        self.index.as_ref().map(TraceIndex::manifest)
    }

    /// Turn a failed attempt into the ranges to fetch, or the real error.
    fn pending(&self, error: IndexError) -> Result<Vec<ByteRange>, IndexError> {
        let missing = std::mem::take(&mut self.state.borrow_mut().missing);
        match error {
            IndexError::Io(io) if io.kind() == io::ErrorKind::WouldBlock && !missing.is_empty() => {
                Ok(missing
                    .into_iter()
                    .map(|(offset, len)| ByteRange {
                        offset,
                        len: len as u64,
                    })
                    .collect())
            }
            error => Err(error),
        }
    }

    /// Read the trailer and manifest.
    pub fn open(&mut self) -> Result<Step<()>, IndexError> {
        self.state.borrow_mut().supplied_this_round = false;
        if self.index.is_some() {
            return Ok(Step::Done(()));
        }
        match TraceIndex::open(SupplySource(Rc::clone(&self.state))) {
            Ok(index) => {
                self.index = Some(index);
                Ok(Step::Done(()))
            }
            Err(error) => Ok(Step::Need(self.pending(error)?)),
        }
    }

    /// Advance `request` with the bytes supplied so far. Opens the index
    /// first when needed. Supplied bytes are released when it finishes.
    pub fn run(&mut self, request: &IndexRequest) -> Result<Step<IndexResponse>, IndexError> {
        if let Step::Need(ranges) = self.open()? {
            return Ok(Step::Need(ranges));
        }
        let attempt = self
            .index
            .as_ref()
            .expect("index was opened")
            .execute(request);
        match attempt {
            Ok(response) => {
                self.release_buffers();
                Ok(Step::Done(response))
            }
            Err(error) => Ok(Step::Need(self.pending(error)?)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SupplyState;

    /// Adjacent supplies in increasing order extend the preceding buffer in
    /// place, so the total copying stays linear in the bytes supplied.
    #[test]
    fn adjacent_supplies_extend_the_preceding_buffer_in_place() {
        const CHUNK: usize = 64;
        const CHUNKS: usize = 4_096;
        let source = (0..CHUNK * CHUNKS)
            .map(|byte| (byte % 251) as u8)
            .collect::<Vec<_>>();
        let mut state = SupplyState {
            len: source.len() as u64,
            ..SupplyState::default()
        };
        let mut moves = 0;
        let mut last = std::ptr::null();
        for (index, chunk) in source.chunks(CHUNK).enumerate() {
            state.supply((index * CHUNK) as u64, chunk.to_vec());
            let buffer = state.buffers.get(&0).expect("one merged buffer");
            if buffer.as_ptr() != last {
                moves += 1;
                last = buffer.as_ptr();
            }
        }
        assert_eq!(state.buffers.len(), 1);
        assert_eq!(state.buffers[&0], source);
        // Geometric growth reallocates about log2(CHUNKS) times; recopying
        // the prefix on every supply moves the buffer almost every time.
        assert!(moves <= 2 * CHUNKS.ilog2() as usize, "{moves} moves");
    }

    /// Overlapping, bridging and nested supplies agree with a byte-by-byte
    /// model where the latest supply wins, and buffers stay disjoint and
    /// non-touching.
    #[test]
    fn supplies_match_a_latest_wins_model() {
        const LEN: usize = 512;
        let mut state = SupplyState {
            len: LEN as u64,
            ..SupplyState::default()
        };
        let mut model = [None::<u8>; LEN];
        let mut seed = 0x9e37_79b9_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as usize
        };
        for round in 0..2_000_u32 {
            let offset = next() % LEN;
            let len = 1 + next() % 48.min(LEN - offset);
            let bytes = (0..len)
                .map(|at| (round as usize * 7 + at) as u8)
                .collect::<Vec<_>>();
            for (at, byte) in bytes.iter().enumerate() {
                model[offset + at] = Some(*byte);
            }
            state.supply(offset as u64, bytes);
            let mut covered = [None::<u8>; LEN];
            let mut previous_end = None;
            for (&start, buffer) in &state.buffers {
                assert!(previous_end.is_none_or(|end| end < start), "round {round}");
                for (at, byte) in buffer.iter().enumerate() {
                    covered[start as usize + at] = Some(*byte);
                }
                previous_end = Some(start + buffer.len() as u64);
            }
            assert_eq!(covered, model, "round {round}");
        }
    }
}
