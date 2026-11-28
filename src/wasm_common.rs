//! JSON conventions shared by the browser bindings (`wasm`, `wasm_index`):
//! query inputs arrive as JSON text and results leave as JSON text.

use serde::Serialize;
use wasm_bindgen::JsValue;

pub(crate) const UTRACE_SCHEMA_VERSION: u32 = 2;

pub(crate) fn json(value: &impl Serialize) -> Result<String, JsValue> {
    serde_json::to_string(value).map_err(|error| JsValue::from_str(&error.to_string()))
}

/// A CPU interval query over an optional cycle range.
#[derive(serde::Deserialize, Default)]
pub(crate) struct TimelineQueryInput {
    pub(crate) start_cycle: Option<u64>,
    pub(crate) end_cycle: Option<u64>,
    pub(crate) thread: Option<u16>,
    pub(crate) search: Option<String>,
    pub(crate) limit: Option<usize>,
}

/// A timer statistics query over an optional cycle range.
#[derive(serde::Deserialize, Default)]
pub(crate) struct TimerStatsQueryInput {
    #[serde(default)]
    pub(crate) group_by: crate::utrace_timer_stats::TimerGrouping,
    pub(crate) start_cycle: Option<u64>,
    pub(crate) end_cycle: Option<u64>,
    pub(crate) thread: Option<u16>,
    pub(crate) search: Option<String>,
    pub(crate) limit: Option<usize>,
}
