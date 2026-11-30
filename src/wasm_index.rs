//! Browser binding for `.utidx` indexes, built as its own WASM module
//! (feature `wasm-index`) so the main parser module does not grow for
//! visitors who never open an index.
//!
//! [`UtraceIndexSession`] wraps [`IndexSession`], which performs no I/O: the
//! Worker asks `run` to advance a request, fetches the byte ranges it names
//! (HTTP `Range` requests or `File.slice`), hands them to `supply`, and calls
//! `run` again with the same request until it finishes. Requests and results
//! cross the boundary as JSON strings, like the other bindings in this crate.

use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

use crate::utrace_index::{
    ButterflyQuery, ByteRange, CallTreeQuery, CycleRange, DEFAULT_MAX_ANCESTORS, DEFAULT_ROW_LIMIT,
    GpuQuery, IndexError, IndexRequest, IndexResponse, IndexSession, InstanceQuery, IntervalQuery,
    MAX_ROW_LIMIT, ScopeSelector, SectionKind, Step,
};
use crate::utrace_timer_stats::CpuTimerStatsQuery;
use crate::wasm_common::{TimelineQueryInput, TimerStatsQueryInput, UTRACE_SCHEMA_VERSION, json};

/// Largest index the browser will open: offsets must stay exact in an `f64`.
const MAX_INDEX_BYTES: f64 = 9_007_199_254_740_991.0;
/// Supplied bytes held for one request. A request that needs more than this
/// is refused here even if the page skipped its own byte budget.
const MAX_BUFFERED_BYTES: usize = 1024 * 1024 * 1024;
/// Enclosing scopes listed per instance, at most.
const MAX_ANCESTORS: usize = 256;
/// Limit recursion when rendering a browser call tree.
const MAX_CALL_TREE_DEPTH: usize = 64;

/// One request, as the Worker sends it.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum IndexRequestInput {
    Manifest,
    Frames,
    /// Longest visible intervals of a range.
    Overview(OverviewQueryInput),
    /// Earliest intervals of a range.
    Intervals(TimelineQueryInput),
    TimerStats(TimerStatsQueryInput),
    Instances(ScopeQueryInput),
    Butterfly(ScopeQueryInput),
    CallTree(CallTreeQueryInput),
    Bookmarks(RangeInput),
    Logs(RangeInput),
    GpuIntervals(GpuRangeInput),
    GpuFrame(GpuFrameInput),
    Digest,
    Dashboard,
    Inventory,
}

#[derive(Deserialize)]
struct OverviewQueryInput {
    #[serde(flatten)]
    timeline: TimelineQueryInput,
    #[serde(default)]
    approximate_count: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ScopeInput {
    Name(String),
    Contains(String),
    SpecId(u32),
}

#[derive(Deserialize)]
struct ScopeQueryInput {
    scope: ScopeInput,
    start_cycle: Option<u64>,
    end_cycle: Option<u64>,
    thread: Option<u16>,
    limit: Option<usize>,
    max_ancestors: Option<usize>,
}

#[derive(Deserialize)]
struct CallTreeQueryInput {
    start_cycle: u64,
    end_cycle: u64,
    thread: u16,
    max_depth: Option<usize>,
    max_children: Option<usize>,
    max_nodes: Option<usize>,
}

impl CallTreeQueryInput {
    fn into_query(self) -> Result<CallTreeQuery, &'static str> {
        if self.start_cycle >= self.end_cycle {
            return Err("index range end must be after its start");
        }
        Ok(CallTreeQuery {
            range: CycleRange::new(self.start_cycle, self.end_cycle),
            thread_id: self.thread,
            // Use the CLI defaults and the index row cap for browser output.
            max_depth: self.max_depth.unwrap_or(8).min(MAX_CALL_TREE_DEPTH),
            max_children: self.max_children.unwrap_or(8).min(MAX_ROW_LIMIT),
            max_nodes: self.max_nodes.unwrap_or(120).min(MAX_ROW_LIMIT),
        })
    }
}

#[derive(Deserialize, Default)]
struct RangeInput {
    start_cycle: Option<u64>,
    end_cycle: Option<u64>,
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
struct GpuRangeInput {
    start_timestamp: Option<u64>,
    end_timestamp: Option<u64>,
    queue: Option<u32>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct GpuFrameInput {
    frame_number: u32,
    limit: Option<usize>,
}

fn row_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_ROW_LIMIT).clamp(1, MAX_ROW_LIMIT)
}

/// Both bounds or neither; a range must not be empty.
fn cycle_range(start: Option<u64>, end: Option<u64>) -> Result<Option<CycleRange>, JsValue> {
    match (start, end) {
        (None, None) => Ok(None),
        (Some(start), Some(end)) if start < end => Ok(Some(CycleRange::new(start, end))),
        (Some(_), Some(_)) => Err(JsValue::from_str("index range end must be after its start")),
        _ => Err(JsValue::from_str(
            "index range needs both a start and an end, or neither",
        )),
    }
}

impl ScopeInput {
    fn selector(self) -> ScopeSelector {
        match self {
            Self::Name(name) => ScopeSelector::Name(name),
            Self::Contains(text) => ScopeSelector::Contains(text),
            Self::SpecId(id) => ScopeSelector::SpecId(id),
        }
    }
}

impl IndexRequestInput {
    fn into_request(self) -> Result<IndexRequest, JsValue> {
        let interval = |input: TimelineQueryInput, approximate_count| {
            Ok::<_, JsValue>(IntervalQuery {
                range: cycle_range(input.start_cycle, input.end_cycle)?,
                thread_id: input.thread,
                search: input.search.filter(|text| !text.is_empty()),
                limit: row_limit(input.limit),
                approximate_count,
            })
        };
        Ok(match self {
            Self::Manifest => IndexRequest::Manifest,
            Self::Frames => IndexRequest::Frames,
            Self::Overview(input) => {
                IndexRequest::Overview(interval(input.timeline, input.approximate_count)?)
            }
            Self::Intervals(input) => IndexRequest::Intervals(interval(input, false)?),
            Self::TimerStats(input) => {
                // Timer statistics always cover an explicit range: a whole
                // capture would read every page.
                let range = cycle_range(input.start_cycle, input.end_cycle)?
                    .ok_or_else(|| JsValue::from_str("index timer statistics need a range"))?;
                IndexRequest::TimerStats(CpuTimerStatsQuery {
                    group_by: input.group_by,
                    start_cycle: Some(range.start_cycle),
                    end_cycle: Some(range.end_cycle),
                    thread_id: input.thread,
                    search: input.search.filter(|text| !text.is_empty()),
                    limit: Some(row_limit(input.limit)),
                })
            }
            Self::Instances(input) => IndexRequest::Instances(InstanceQuery {
                scope: input.scope.selector(),
                range: cycle_range(input.start_cycle, input.end_cycle)?,
                thread_id: input.thread,
                limit: row_limit(input.limit),
                max_ancestors: input
                    .max_ancestors
                    .unwrap_or(DEFAULT_MAX_ANCESTORS)
                    .min(MAX_ANCESTORS),
            }),
            Self::Butterfly(input) => IndexRequest::Butterfly(ButterflyQuery {
                scope: input.scope.selector(),
                range: cycle_range(input.start_cycle, input.end_cycle)?,
                thread_id: input.thread,
                limit: row_limit(input.limit),
            }),
            Self::CallTree(input) => {
                IndexRequest::CallTree(input.into_query().map_err(JsValue::from_str)?)
            }
            Self::Bookmarks(input) => IndexRequest::Bookmarks {
                range: cycle_range(input.start_cycle, input.end_cycle)?,
                limit: row_limit(input.limit),
            },
            Self::Logs(input) => IndexRequest::Logs {
                range: cycle_range(input.start_cycle, input.end_cycle)?,
                limit: row_limit(input.limit),
            },
            Self::GpuIntervals(input) => IndexRequest::GpuIntervals(GpuQuery {
                range: cycle_range(input.start_timestamp, input.end_timestamp)?,
                queue_id: input.queue,
                limit: row_limit(input.limit),
            }),
            Self::GpuFrame(input) => IndexRequest::GpuFrame {
                frame_number: input.frame_number,
                limit: row_limit(input.limit),
            },
            Self::Digest => IndexRequest::Json(SectionKind::Digest),
            Self::Dashboard => IndexRequest::Json(SectionKind::Dashboard),
            Self::Inventory => IndexRequest::Json(SectionKind::Inventory),
        })
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StepOutput<'a> {
    /// Fetch these ranges, supply them, and run the same request again.
    Need { ranges: &'a [ByteRange] },
    Done {
        schema_version: u32,
        status: &'static str,
        path: &'a str,
        #[serde(flatten)]
        response: &'a IndexResponse,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename = "done")]
struct ManifestOutput<'a> {
    schema_version: u32,
    status: &'static str,
    path: &'a str,
    kind: &'static str,
    source_fingerprint: String,
    result: &'a crate::utrace_index::Manifest,
}

fn index_error(error: IndexError) -> JsValue {
    JsValue::from_str(&error.to_string())
}

/// An index opened and queried with bytes the Worker fetches.
#[wasm_bindgen]
pub struct UtraceIndexSession {
    inner: IndexSession,
    filename: String,
    len: u64,
    buffered: usize,
}

#[wasm_bindgen]
impl UtraceIndexSession {
    /// A session over an index of `index_bytes` bytes. Opening happens on
    /// the first `run`.
    #[wasm_bindgen(constructor)]
    pub fn new(filename: String, index_bytes: f64) -> Result<Self, JsValue> {
        if !index_bytes.is_finite()
            || index_bytes < 0.0
            || index_bytes.fract() != 0.0
            || index_bytes > MAX_INDEX_BYTES
        {
            return Err(JsValue::from_str("invalid index byte count"));
        }
        let len = index_bytes as u64;
        Ok(Self {
            inner: IndexSession::new(len),
            filename,
            len,
            buffered: 0,
        })
    }

    /// Advance `request_json`. Returns `{"type":"need","ranges":[...]}` or
    /// `{"type":"done",...,"kind":...,"result":...}`.
    pub fn run(&mut self, request_json: &str) -> Result<String, JsValue> {
        let input: IndexRequestInput = serde_json::from_str(request_json)
            .map_err(|error| JsValue::from_str(&format!("invalid index request: {error}")))?;
        let request = input.into_request()?;
        let step = self.inner.run(&request).map_err(|error| {
            self.release();
            index_error(error)
        })?;
        match step {
            Step::Need(ranges) => json(&StepOutput::Need { ranges: &ranges }),
            Step::Done(response) => {
                // `run` released the supplied bytes.
                self.buffered = 0;
                match response {
                    // Embedded sections are JSON already; splice them in
                    // instead of escaping megabytes into a string.
                    IndexResponse::Json(section) => Ok(format!(
                        "{{\"type\":\"done\",\"schema_version\":{UTRACE_SCHEMA_VERSION},\"status\":\"ok\",\"path\":{},\"kind\":\"json\",\"result\":{}}}",
                        json(&self.filename)?,
                        section.as_deref().unwrap_or("null"),
                    )),
                    // FNV-1a 64 does not survive a JSON number in
                    // JavaScript; add it as the text bundles use.
                    IndexResponse::Manifest(manifest) => json(&ManifestOutput {
                        kind: "manifest",
                        schema_version: UTRACE_SCHEMA_VERSION,
                        status: "ok",
                        path: &self.filename,
                        source_fingerprint: format!("fnv1a64:{:016x}", manifest.source.fingerprint),
                        result: &manifest,
                    }),
                    response => json(&StepOutput::Done {
                        schema_version: UTRACE_SCHEMA_VERSION,
                        status: "ok",
                        path: &self.filename,
                        response: &response,
                    }),
                }
            }
        }
    }

    /// Hand over the bytes of one requested range.
    pub fn supply(&mut self, offset: f64, bytes: &[u8]) -> Result<(), JsValue> {
        if !offset.is_finite() || offset < 0.0 || offset.fract() != 0.0 || offset > MAX_INDEX_BYTES
        {
            return Err(JsValue::from_str("invalid index offset"));
        }
        let offset = offset as u64;
        let end = offset.checked_add(bytes.len() as u64);
        if end.is_none_or(|end| end > self.len) {
            return Err(JsValue::from_str(
                "supplied bytes run past the end of the index",
            ));
        }
        let buffered = self.buffered.saturating_add(bytes.len());
        if buffered > MAX_BUFFERED_BYTES {
            self.release();
            return Err(JsValue::from_str(&format!(
                "index request needs more than {MAX_BUFFERED_BYTES} bytes at once"
            )));
        }
        self.buffered = buffered;
        self.inner.supply(offset, bytes.to_vec());
        Ok(())
    }

    /// Drop supplied bytes, for example after an abandoned request. Decoded
    /// data stays cached.
    pub fn release(&mut self) {
        self.inner.release_buffers();
        self.buffered = 0;
    }

    /// Supplied I/O so far: `{requests, round_trips, bytes}`.
    pub fn stats(&self) -> Result<String, JsValue> {
        json(&self.inner.stats())
    }
}
