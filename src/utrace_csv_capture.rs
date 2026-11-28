//! Bounded decode for Unreal CSV profiler capture events.
//!
//! `CsvProfiler.BeginCapture`, `EndCapture`, `Metadata` and `Event` carry
//! capture bookkeeping and free-form text. Field offsets, widths and string
//! encodings come from the trace's own declaration and are resolved once per
//! declared event type into a [`CsvCaptureRoute`]; per-event decoding never
//! looks fields up by name.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::utrace::{EventTypeInfo, FieldInfo, Protocol5AuxFields, TraceError, TraceErrorKind};

/// Retained capture rows. A CSV profiler run normally records one capture.
const MAX_CAPTURES: usize = 64;
/// Retained metadata rows (a capture typically writes a few dozen).
const MAX_METADATA_ENTRIES: usize = 256;
/// Retained CSV event rows.
const MAX_EVENT_ENTRIES: usize = 512;
/// Raw aux bytes kept per decoded string (2,048 UTF-16 units); longer strings
/// are truncated. Engine command lines in capture metadata exceed 1 KiB.
const MAX_STRING_BYTES: usize = 4 * 1_024;
/// Decoded UTF-8 bytes retained across all metadata keys and values.
const MAX_METADATA_STRING_BYTES: usize = 64 * 1_024;
/// Decoded UTF-8 bytes retained across all event texts.
const MAX_EVENT_STRING_BYTES: usize = 64 * 1_024;

/// Integer interpretation of a declared fixed field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IntSign {
    Signed,
    Unsigned,
}

/// A declared fixed-size integer field (1, 2, 4 or 8 bytes, little endian).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct IntField {
    offset: u16,
    width: u8,
    sign: IntSign,
}

impl IntField {
    fn resolve(event: &EventTypeInfo, name: &str) -> Option<Self> {
        let field = declared_field(event, name)?.1;
        let width = match field.size {
            1 => 1,
            2 => 2,
            4 => 4,
            8 => 8,
            _ => return None,
        };
        let sign = if field.type_name.starts_with("int") {
            IntSign::Signed
        } else if field.type_name.starts_with("uint") {
            IntSign::Unsigned
        } else {
            return None;
        };
        Some(Self {
            offset: field.offset,
            width,
            sign,
        })
    }

    /// Little-endian bits, zero-extended to 64 bits.
    fn read_bits(self, data: &[u8]) -> Option<u64> {
        let start = usize::from(self.offset);
        let bytes = data.get(start..start.checked_add(usize::from(self.width))?)?;
        let mut buffer = [0_u8; 8];
        buffer[..bytes.len()].copy_from_slice(bytes);
        Some(u64::from_le_bytes(buffer))
    }

    /// Value widened to `i128` honouring the declared signedness.
    fn read_wide(self, data: &[u8]) -> Option<i128> {
        let bits = self.read_bits(data)?;
        Some(match self.sign {
            IntSign::Unsigned => i128::from(bits),
            IntSign::Signed => {
                let shift = 64 - u32::from(self.width) * 8;
                i128::from(((bits << shift) as i64) >> shift)
            }
        })
    }
}

/// Wire encoding of a declared string field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StringEncoding {
    Ansi,
    Wide,
}

/// A declared string field carried as aux data at a fixed aux index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct StringField {
    aux_index: u8,
    encoding: StringEncoding,
}

impl StringField {
    fn resolve(event: &EventTypeInfo, name: &str) -> Option<Self> {
        let (index, field) = declared_field(event, name)?;
        let encoding = match field.type_name.as_str() {
            "ansi_string" => StringEncoding::Ansi,
            "wide_string" => StringEncoding::Wide,
            _ => return None,
        };
        // Aux headers carry a 5-bit field index.
        let aux_index = u8::try_from(index).ok().filter(|index| *index < 32)?;
        Some(Self {
            aux_index,
            encoding,
        })
    }
}

fn declared_field<'a>(event: &'a EventTypeInfo, name: &str) -> Option<(usize, &'a FieldInfo)> {
    event
        .fields
        .iter()
        .enumerate()
        .find(|(_, field)| field.name == name)
}

/// Fixed-part size from the declaration: aux data starts after it.
fn fixed_size(event: &EventTypeInfo) -> u32 {
    event
        .fields
        .iter()
        .map(|field| u32::from(field.offset) + u32::from(field.size))
        .max()
        .unwrap_or(0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BeginCaptureLayout {
    fixed_size: u32,
    cycle: Option<IntField>,
    render_thread_id: Option<IntField>,
    rhi_thread_id: Option<IntField>,
    enable_counts: Option<IntField>,
    file_name: Option<StringField>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EndCaptureLayout {
    fixed_size: u32,
    cycle: Option<IntField>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MetadataLayout {
    fixed_size: u32,
    key: Option<StringField>,
    value: Option<StringField>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CsvEventLayout {
    fixed_size: u32,
    cycle: Option<IntField>,
    category_index: Option<IntField>,
    text: Option<StringField>,
}

/// Per-declared-type route for CSV capture events, resolved once from the
/// declaration. Fields the declaration lacks (or declares with an unusable
/// type) resolve to `None` and decode as absent instead of failing the trace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CsvCaptureRoute {
    BeginCapture(BeginCaptureLayout),
    EndCapture(EndCaptureLayout),
    Metadata(MetadataLayout),
    Event(CsvEventLayout),
}

impl CsvCaptureRoute {
    /// Resolve a `CsvProfiler` event declaration; `None` for other events.
    pub(crate) fn resolve(event: &EventTypeInfo) -> Option<Self> {
        let fixed_size = fixed_size(event);
        Some(match event.event.as_str() {
            "BeginCapture" => Self::BeginCapture(BeginCaptureLayout {
                fixed_size,
                cycle: IntField::resolve(event, "Cycle"),
                render_thread_id: IntField::resolve(event, "RenderThreadId"),
                rhi_thread_id: IntField::resolve(event, "RHIThreadId"),
                enable_counts: IntField::resolve(event, "EnableCounts"),
                file_name: StringField::resolve(event, "FileName"),
            }),
            "EndCapture" => Self::EndCapture(EndCaptureLayout {
                fixed_size,
                cycle: IntField::resolve(event, "Cycle"),
            }),
            "Metadata" => Self::Metadata(MetadataLayout {
                fixed_size,
                key: StringField::resolve(event, "Key"),
                value: StringField::resolve(event, "Value"),
            }),
            "Event" => Self::Event(CsvEventLayout {
                fixed_size,
                cycle: IntField::resolve(event, "Cycle"),
                category_index: IntField::resolve(event, "CategoryIndex"),
                text: StringField::resolve(event, "Text"),
            }),
            _ => return None,
        })
    }

    const fn fixed_size(self) -> u32 {
        match self {
            Self::BeginCapture(layout) => layout.fixed_size,
            Self::EndCapture(layout) => layout.fixed_size,
            Self::Metadata(layout) => layout.fixed_size,
            Self::Event(layout) => layout.fixed_size,
        }
    }

    const fn path(self) -> &'static str {
        match self {
            Self::BeginCapture(_) => "CsvProfiler.BeginCapture",
            Self::EndCapture(_) => "CsvProfiler.EndCapture",
            Self::Metadata(_) => "CsvProfiler.Metadata",
            Self::Event(_) => "CsvProfiler.Event",
        }
    }
}

/// One CSV profiler capture (`BeginCapture`, paired with `EndCapture` when seen).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CsvCaptureSummary {
    pub thread_id: u16,
    pub begin_cycle: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<CsvCaptureEnd>,
    pub file_name: Option<String>,
    pub render_thread_id: Option<u32>,
    pub rhi_thread_id: Option<u32>,
    pub enable_counts: Option<bool>,
}

/// The `EndCapture` that closed a capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct CsvCaptureEnd {
    pub thread_id: u16,
    pub cycle: Option<u64>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct CsvCaptureDashboard {
    pub begin_count: u64,
    pub end_count: u64,
    /// `EndCapture` events seen while no capture was open.
    pub unmatched_ends: u64,
    /// Strings cut at the per-string byte cap.
    pub truncated_strings: u64,
    /// At most `MAX_CAPTURES` rows, in begin order.
    pub entries: Vec<CsvCaptureSummary>,
}

impl CsvCaptureDashboard {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.begin_count == 0 && self.end_count == 0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CsvMetadataEntry {
    pub thread_id: u16,
    pub key: Option<String>,
    pub value: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct CsvMetadataDashboard {
    pub count: u64,
    /// Decoded UTF-8 bytes held by `entries`.
    pub retained_string_bytes: u64,
    /// Strings cut at the per-string byte cap.
    pub truncated_strings: u64,
    /// At most `MAX_METADATA_ENTRIES` rows, in trace order, within the
    /// retained-string byte budget.
    pub entries: Vec<CsvMetadataEntry>,
}

impl CsvMetadataDashboard {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CsvEventEntry {
    pub thread_id: u16,
    pub cycle: Option<u64>,
    pub category_index: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub text: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct CsvEventDashboard {
    pub count: u64,
    /// Decoded UTF-8 bytes held by `entries`.
    pub retained_string_bytes: u64,
    /// Strings cut at the per-string byte cap.
    pub truncated_strings: u64,
    /// At most `MAX_EVENT_ENTRIES` rows, in trace order, within the
    /// retained-string byte budget.
    pub entries: Vec<CsvEventEntry>,
}

impl CsvEventDashboard {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OpenCapture {
    Retained(usize),
    /// Open, but past the retained-row cap.
    Unretained,
}

/// Aggregates CSV capture bookkeeping, metadata and events with bounded retention.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CsvCaptureProvider {
    captures: CsvCaptureDashboard,
    open_capture: Option<OpenCapture>,
    metadata: CsvMetadataDashboard,
    events: CsvEventDashboard,
}

impl CsvCaptureProvider {
    pub(crate) fn record_event(
        &mut self,
        route: CsvCaptureRoute,
        data: &[u8],
        thread_id: u16,
        base_offset: u64,
    ) -> Result<(), TraceError> {
        let fixed_size = usize::try_from(route.fixed_size()).unwrap_or(usize::MAX);
        if data.len() < fixed_size {
            return Err(TraceError::new(
                TraceErrorKind::MalformedData,
                base_offset,
                route.path(),
                format!(
                    "event payload of {} bytes is shorter than its declared {fixed_size} byte fixed part",
                    data.len()
                ),
            ));
        }
        match route {
            CsvCaptureRoute::BeginCapture(layout) => {
                self.record_begin(layout, data, thread_id, base_offset)
            }
            CsvCaptureRoute::EndCapture(layout) => {
                self.record_end(layout, data, thread_id);
                Ok(())
            }
            CsvCaptureRoute::Metadata(layout) => {
                self.record_metadata(layout, data, thread_id, base_offset)
            }
            CsvCaptureRoute::Event(layout) => {
                self.record_csv_event(layout, data, thread_id, base_offset)
            }
        }
    }

    fn record_begin(
        &mut self,
        layout: BeginCaptureLayout,
        data: &[u8],
        thread_id: u16,
        base_offset: u64,
    ) -> Result<(), TraceError> {
        self.captures.begin_count = self.captures.begin_count.saturating_add(1);
        let retain = self.captures.entries.len() < MAX_CAPTURES;
        let [file_name] = read_strings(
            data,
            layout.fixed_size,
            [layout.file_name],
            retain,
            base_offset,
        )?;
        if !retain {
            self.open_capture = Some(OpenCapture::Unretained);
            return Ok(());
        }
        let file_name = file_name.map(|text| {
            if text.truncated {
                self.captures.truncated_strings = self.captures.truncated_strings.saturating_add(1);
            }
            text.text
        });
        self.open_capture = Some(OpenCapture::Retained(self.captures.entries.len()));
        self.captures.entries.push(CsvCaptureSummary {
            thread_id,
            begin_cycle: layout.cycle.and_then(|field| field.read_bits(data)),
            end: None,
            file_name,
            render_thread_id: read_u32(layout.render_thread_id, data),
            rhi_thread_id: read_u32(layout.rhi_thread_id, data),
            enable_counts: layout
                .enable_counts
                .and_then(|field| field.read_bits(data))
                .map(|bits| bits != 0),
        });
        Ok(())
    }

    fn record_end(&mut self, layout: EndCaptureLayout, data: &[u8], thread_id: u16) {
        self.captures.end_count = self.captures.end_count.saturating_add(1);
        match self.open_capture.take() {
            Some(OpenCapture::Retained(index)) => {
                if let Some(capture) = self.captures.entries.get_mut(index) {
                    capture.end = Some(CsvCaptureEnd {
                        thread_id,
                        cycle: layout.cycle.and_then(|field| field.read_bits(data)),
                    });
                }
            }
            Some(OpenCapture::Unretained) => {}
            None => {
                self.captures.unmatched_ends = self.captures.unmatched_ends.saturating_add(1);
            }
        }
    }

    fn record_metadata(
        &mut self,
        layout: MetadataLayout,
        data: &[u8],
        thread_id: u16,
        base_offset: u64,
    ) -> Result<(), TraceError> {
        self.metadata.count = self.metadata.count.saturating_add(1);
        let retain = self.metadata.entries.len() < MAX_METADATA_ENTRIES
            && retained_bytes(self.metadata.retained_string_bytes) < MAX_METADATA_STRING_BYTES;
        let [key, value] = read_strings(
            data,
            layout.fixed_size,
            [layout.key, layout.value],
            retain,
            base_offset,
        )?;
        if !retain {
            return Ok(());
        }
        let bytes = text_len(key.as_ref()).saturating_add(text_len(value.as_ref()));
        let total = retained_bytes(self.metadata.retained_string_bytes).saturating_add(bytes);
        if total > MAX_METADATA_STRING_BYTES {
            return Ok(());
        }
        let truncated = [key.as_ref(), value.as_ref()]
            .into_iter()
            .flatten()
            .filter(|text| text.truncated)
            .count();
        self.metadata.truncated_strings = self
            .metadata
            .truncated_strings
            .saturating_add(u64::try_from(truncated).unwrap_or(u64::MAX));
        self.metadata.retained_string_bytes = u64::try_from(total).unwrap_or(u64::MAX);
        self.metadata.entries.push(CsvMetadataEntry {
            thread_id,
            key: key.map(|text| text.text),
            value: value.map(|text| text.text),
        });
        Ok(())
    }

    fn record_csv_event(
        &mut self,
        layout: CsvEventLayout,
        data: &[u8],
        thread_id: u16,
        base_offset: u64,
    ) -> Result<(), TraceError> {
        self.events.count = self.events.count.saturating_add(1);
        let retain = self.events.entries.len() < MAX_EVENT_ENTRIES
            && retained_bytes(self.events.retained_string_bytes) < MAX_EVENT_STRING_BYTES;
        let [text] = read_strings(data, layout.fixed_size, [layout.text], retain, base_offset)?;
        if !retain {
            return Ok(());
        }
        let total = retained_bytes(self.events.retained_string_bytes)
            .saturating_add(text_len(text.as_ref()));
        if total > MAX_EVENT_STRING_BYTES {
            return Ok(());
        }
        if text.as_ref().is_some_and(|text| text.truncated) {
            self.events.truncated_strings = self.events.truncated_strings.saturating_add(1);
        }
        self.events.retained_string_bytes = u64::try_from(total).unwrap_or(u64::MAX);
        self.events.entries.push(CsvEventEntry {
            thread_id,
            cycle: layout.cycle.and_then(|field| field.read_bits(data)),
            category_index: layout
                .category_index
                .and_then(|field| field.read_wide(data))
                .and_then(|value| i32::try_from(value).ok()),
            category: None,
            text: text.map(|text| text.text),
        });
        Ok(())
    }

    /// Move retained rows into the dashboard, resolving event category names
    /// from the CSV category catalog already summarised there.
    pub(crate) fn apply_to_dashboard(self, dashboard: &mut crate::utrace::CsvDashboard) {
        let mut events = self.events;
        if !events.entries.is_empty() {
            let names = dashboard
                .top_categories
                .iter()
                .map(|category| (category.index, category.name.as_str()))
                .collect::<BTreeMap<_, _>>();
            for entry in &mut events.entries {
                entry.category = entry
                    .category_index
                    .and_then(|index| names.get(&index))
                    .map(|name| (*name).to_owned());
            }
        }
        dashboard.captures = self.captures;
        dashboard.metadata = self.metadata;
        dashboard.events = events;
    }
}

fn read_u32(field: Option<IntField>, data: &[u8]) -> Option<u32> {
    field
        .and_then(|field| field.read_wide(data))
        .and_then(|value| u32::try_from(value).ok())
}

fn retained_bytes(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn text_len(text: Option<&BoundedText>) -> usize {
    text.map_or(0, |text| text.text.len())
}

/// A decoded string limited to `MAX_STRING_BYTES` raw aux bytes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct BoundedText {
    text: String,
    truncated: bool,
}

/// Raw aux bytes for one string field, capped at `MAX_STRING_BYTES`.
#[derive(Default)]
struct BoundedBytes {
    bytes: Vec<u8>,
    truncated: bool,
}

impl BoundedBytes {
    fn push(&mut self, payload: &[u8]) {
        let room = MAX_STRING_BYTES.saturating_sub(self.bytes.len());
        let take = payload.len().min(room);
        self.bytes.extend_from_slice(&payload[..take]);
        if take < payload.len() {
            self.truncated = true;
        }
    }

    fn decode(self, encoding: StringEncoding) -> BoundedText {
        let text = match encoding {
            StringEncoding::Ansi => {
                let bytes = self.bytes.strip_suffix(&[0]).unwrap_or(&self.bytes);
                bytes.iter().map(|byte| char::from(*byte)).collect()
            }
            StringEncoding::Wide => {
                // A truncated or odd-length payload loses its trailing partial
                // code unit; lone surrogates decode to U+FFFD.
                let mut units = self
                    .bytes
                    .chunks_exact(2)
                    .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
                    .collect::<Vec<_>>();
                if units.last() == Some(&0) {
                    units.pop();
                }
                String::from_utf16_lossy(&units)
            }
        };
        BoundedText {
            text,
            truncated: self.truncated,
        }
    }
}

/// Walk the event's aux blocks once, validating their framing, and decode
/// the requested string fields when `retain` is set. A declared string field
/// with no aux block decodes as the empty string (the engine omits aux data
/// for empty strings); an undeclared field decodes as `None`.
fn read_strings<const N: usize>(
    data: &[u8],
    fixed_size: u32,
    fields: [Option<StringField>; N],
    retain: bool,
    base_offset: u64,
) -> Result<[Option<BoundedText>; N], TraceError> {
    let mut buffers: [Option<BoundedBytes>; N] =
        std::array::from_fn(|index| fields[index].map(|_| BoundedBytes::default()));
    let fixed_size = usize::try_from(fixed_size).unwrap_or(usize::MAX);
    let mut aux = Protocol5AuxFields::new(data, fixed_size, base_offset);
    while let Some((aux_index, payload)) = aux.next_field()? {
        if !retain {
            continue;
        }
        for (field, buffer) in fields.iter().zip(buffers.iter_mut()) {
            if let (Some(field), Some(buffer)) = (field, buffer.as_mut()) {
                if field.aux_index == aux_index {
                    buffer.push(payload);
                }
            }
        }
    }
    let mut decoded: [Option<BoundedText>; N] = std::array::from_fn(|_| None);
    if retain {
        for ((slot, field), buffer) in decoded.iter_mut().zip(fields).zip(buffers) {
            if let (Some(field), Some(buffer)) = (field, buffer) {
                *slot = Some(buffer.decode(field.encoding));
            }
        }
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utrace::{CsvCategorySummary, CsvDashboard, FieldFamily};

    fn field(name: &str, offset: u16, size: u16, type_name: &str) -> FieldInfo {
        FieldInfo {
            name: name.to_owned(),
            offset,
            size,
            family: FieldFamily::Regular,
            type_name: type_name.to_owned(),
            ref_uid: None,
        }
    }

    fn declare(name: &str, fields: Vec<FieldInfo>) -> EventTypeInfo {
        EventTypeInfo {
            uid: 1,
            logger: "CsvProfiler".to_owned(),
            event: name.to_owned(),
            flags: Default::default(),
            fields,
        }
    }

    fn route(event: &EventTypeInfo) -> CsvCaptureRoute {
        CsvCaptureRoute::resolve(event).expect("route resolves")
    }

    fn begin_capture_event(file_name_type: &str) -> EventTypeInfo {
        declare(
            "BeginCapture",
            vec![
                field("Cycle", 0, 8, "uint64"),
                field("RenderThreadId", 8, 4, "uint32"),
                field("RHIThreadId", 12, 4, "uint32"),
                field("EnableCounts", 16, 1, "uint8"),
                field("FileName", 17, 0, file_name_type),
            ],
        )
    }

    fn end_capture_event() -> EventTypeInfo {
        declare("EndCapture", vec![field("Cycle", 0, 8, "uint64")])
    }

    fn metadata_event(string_type: &str) -> EventTypeInfo {
        declare(
            "Metadata",
            vec![
                field("Key", 0, 0, string_type),
                field("Value", 0, 0, string_type),
            ],
        )
    }

    fn csv_event(text_type: &str) -> EventTypeInfo {
        declare(
            "Event",
            vec![
                field("Cycle", 0, 8, "uint64"),
                field("CategoryIndex", 8, 4, "int32"),
                field("Text", 12, 0, text_type),
            ],
        )
    }

    fn wide(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    /// Append one aux block (uid 1 = AuxData) for `field_index`.
    fn push_aux(data: &mut Vec<u8>, field_index: u8, payload: &[u8]) {
        let size = u32::try_from(payload.len()).unwrap();
        let pack = 1_u32 | (u32::from(field_index) << 8) | (size << 13);
        data.extend_from_slice(&pack.to_le_bytes());
        data.extend_from_slice(payload);
    }

    fn terminate(data: &mut Vec<u8>) {
        data.push(3);
    }

    fn begin_payload(cycle: u64, file_name: &[u8]) -> Vec<u8> {
        let mut data = cycle.to_le_bytes().to_vec();
        data.extend_from_slice(&11_u32.to_le_bytes());
        data.extend_from_slice(&12_u32.to_le_bytes());
        data.push(1);
        push_aux(&mut data, 4, file_name);
        terminate(&mut data);
        data
    }

    fn metadata_payload(key: &[u8], value: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        push_aux(&mut data, 0, key);
        push_aux(&mut data, 1, value);
        terminate(&mut data);
        data
    }

    fn event_payload(cycle: u64, category: i32, text: &[u8]) -> Vec<u8> {
        let mut data = cycle.to_le_bytes().to_vec();
        data.extend_from_slice(&category.to_le_bytes());
        push_aux(&mut data, 2, text);
        terminate(&mut data);
        data
    }

    fn dashboard(provider: CsvCaptureProvider) -> CsvDashboard {
        let mut dashboard = CsvDashboard {
            top_categories: vec![CsvCategorySummary {
                index: 3,
                name: "HexBenchmark".to_owned(),
                stats: 0,
                declared_stats: 0,
                inline_stats: 0,
            }],
            ..CsvDashboard::default()
        };
        provider.apply_to_dashboard(&mut dashboard);
        dashboard
    }

    #[test]
    fn decodes_paired_capture_with_wide_file_name() {
        let begin = route(&begin_capture_event("wide_string"));
        let end = route(&end_capture_event());
        let mut provider = CsvCaptureProvider::default();
        provider
            .record_event(begin, &begin_payload(100, &wide("plan_profile.csv")), 2, 0)
            .unwrap();
        provider
            .record_event(end, &250_u64.to_le_bytes(), 2, 0)
            .unwrap();

        let csv = dashboard(provider);
        assert_eq!(csv.captures.begin_count, 1);
        assert_eq!(csv.captures.end_count, 1);
        assert_eq!(csv.captures.unmatched_ends, 0);
        assert_eq!(
            csv.captures.entries,
            vec![CsvCaptureSummary {
                thread_id: 2,
                begin_cycle: Some(100),
                end: Some(CsvCaptureEnd {
                    thread_id: 2,
                    cycle: Some(250),
                }),
                file_name: Some("plan_profile.csv".to_owned()),
                render_thread_id: Some(11),
                rhi_thread_id: Some(12),
                enable_counts: Some(true),
            }]
        );
    }

    #[test]
    fn decodes_ansi_file_name() {
        let begin = route(&begin_capture_event("ansi_string"));
        let mut provider = CsvCaptureProvider::default();
        provider
            .record_event(begin, &begin_payload(5, b"capture.csv\0"), 0, 0)
            .unwrap();
        let csv = dashboard(provider);
        assert_eq!(
            csv.captures.entries[0].file_name.as_deref(),
            Some("capture.csv")
        );
        assert_eq!(csv.captures.entries[0].end, None);
    }

    #[test]
    fn counts_end_capture_without_begin() {
        let begin = route(&begin_capture_event("wide_string"));
        let end = route(&end_capture_event());
        let mut provider = CsvCaptureProvider::default();
        provider
            .record_event(end, &1_u64.to_le_bytes(), 0, 0)
            .unwrap();
        provider
            .record_event(begin, &begin_payload(2, &wide("a.csv")), 0, 0)
            .unwrap();
        provider
            .record_event(end, &3_u64.to_le_bytes(), 0, 0)
            .unwrap();
        provider
            .record_event(end, &4_u64.to_le_bytes(), 0, 0)
            .unwrap();

        let csv = dashboard(provider);
        assert_eq!(csv.captures.begin_count, 1);
        assert_eq!(csv.captures.end_count, 3);
        assert_eq!(csv.captures.unmatched_ends, 2);
        assert_eq!(
            csv.captures.entries[0].end.and_then(|end| end.cycle),
            Some(3)
        );
    }

    #[test]
    fn decodes_metadata_in_wide_and_ansi() {
        let mut provider = CsvCaptureProvider::default();
        provider
            .record_event(
                route(&metadata_event("wide_string")),
                &metadata_payload(&wide("Platform"), &wide("Windows")),
                1,
                0,
            )
            .unwrap();
        provider
            .record_event(
                route(&metadata_event("ansi_string")),
                &metadata_payload(b"BuildVersion", b"5.6\0"),
                1,
                0,
            )
            .unwrap();
        let csv = dashboard(provider);
        assert_eq!(csv.metadata.count, 2);
        assert_eq!(
            csv.metadata
                .entries
                .iter()
                .map(|entry| (entry.key.as_deref(), entry.value.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                (Some("Platform"), Some("Windows")),
                (Some("BuildVersion"), Some("5.6")),
            ]
        );
        assert_eq!(
            csv.metadata.retained_string_bytes,
            u64::try_from("PlatformWindowsBuildVersion5.6".len()).unwrap()
        );
    }

    #[test]
    fn decodes_event_text_and_resolves_category() {
        let mut provider = CsvCaptureProvider::default();
        let wide_route = route(&csv_event("wide_string"));
        provider
            .record_event(
                wide_route,
                &event_payload(900, 3, &wide("HexBenchmark/Segment 0 Passed")),
                4,
                0,
            )
            .unwrap();
        provider
            .record_event(
                route(&csv_event("ansi_string")),
                &event_payload(901, 7, b"FlushAsyncLoading"),
                4,
                0,
            )
            .unwrap();
        provider
            .record_event(wide_route, &event_payload(902, -1, &wide("Neg")), 4, 0)
            .unwrap();
        let csv = dashboard(provider);
        assert_eq!(csv.events.count, 3);
        assert_eq!(
            csv.events.entries[0],
            CsvEventEntry {
                thread_id: 4,
                cycle: Some(900),
                category_index: Some(3),
                category: Some("HexBenchmark".to_owned()),
                text: Some("HexBenchmark/Segment 0 Passed".to_owned()),
            }
        );
        assert_eq!(csv.events.entries[1].category, None);
        assert_eq!(
            csv.events.entries[1].text.as_deref(),
            Some("FlushAsyncLoading")
        );
        assert_eq!(csv.events.entries[2].category_index, Some(-1));
    }

    #[test]
    fn concatenates_fragmented_aux_blocks() {
        let mut data = 1_u64.to_le_bytes().to_vec();
        data.extend_from_slice(&0_i32.to_le_bytes());
        push_aux(&mut data, 2, &wide("Flush"));
        push_aux(&mut data, 2, &wide("Async"));
        terminate(&mut data);
        let mut provider = CsvCaptureProvider::default();
        provider
            .record_event(route(&csv_event("wide_string")), &data, 0, 0)
            .unwrap();
        let csv = dashboard(provider);
        assert_eq!(csv.events.entries[0].text.as_deref(), Some("FlushAsync"));
    }

    #[test]
    fn tolerates_declaration_missing_optional_fields() {
        // No RHIThreadId, no EnableCounts, and FileName declared as a
        // non-string type: decode what is declared, leave the rest absent.
        let event = declare(
            "BeginCapture",
            vec![
                field("Cycle", 0, 8, "uint64"),
                field("RenderThreadId", 8, 4, "uint32"),
                field("FileName", 12, 4, "uint32"),
            ],
        );
        let mut data = 77_u64.to_le_bytes().to_vec();
        data.extend_from_slice(&9_u32.to_le_bytes());
        data.extend_from_slice(&0_u32.to_le_bytes());
        let mut provider = CsvCaptureProvider::default();
        provider.record_event(route(&event), &data, 0, 0).unwrap();

        // Event with no Text field at all, and Metadata without a Value.
        let event_no_text = declare(
            "Event",
            vec![
                field("Cycle", 0, 8, "uint64"),
                field("CategoryIndex", 8, 4, "int32"),
            ],
        );
        let mut data = 5_u64.to_le_bytes().to_vec();
        data.extend_from_slice(&3_i32.to_le_bytes());
        provider
            .record_event(route(&event_no_text), &data, 0, 0)
            .unwrap();
        let metadata_key_only = declare("Metadata", vec![field("Key", 0, 0, "wide_string")]);
        let mut data = Vec::new();
        push_aux(&mut data, 0, &wide("Key"));
        terminate(&mut data);
        provider
            .record_event(route(&metadata_key_only), &data, 0, 0)
            .unwrap();

        let csv = dashboard(provider);
        let capture = &csv.captures.entries[0];
        assert_eq!(capture.begin_cycle, Some(77));
        assert_eq!(capture.render_thread_id, Some(9));
        assert_eq!(capture.rhi_thread_id, None);
        assert_eq!(capture.enable_counts, None);
        assert_eq!(capture.file_name, None);
        assert_eq!(csv.events.entries[0].text, None);
        assert_eq!(
            csv.events.entries[0].category.as_deref(),
            Some("HexBenchmark")
        );
        assert_eq!(csv.metadata.entries[0].key.as_deref(), Some("Key"));
        assert_eq!(csv.metadata.entries[0].value, None);
    }

    #[test]
    fn declared_string_without_aux_block_is_empty() {
        let mut data = 1_u64.to_le_bytes().to_vec();
        data.extend_from_slice(&0_i32.to_le_bytes());
        let mut provider = CsvCaptureProvider::default();
        provider
            .record_event(route(&csv_event("wide_string")), &data, 0, 0)
            .unwrap();
        let csv = dashboard(provider);
        assert_eq!(csv.events.entries[0].text.as_deref(), Some(""));
    }

    #[test]
    fn rejects_truncated_fixed_payload() {
        let mut provider = CsvCaptureProvider::default();
        let error = provider
            .record_event(route(&begin_capture_event("wide_string")), &[0; 10], 0, 40)
            .unwrap_err();
        assert_eq!(error.kind(), TraceErrorKind::MalformedData);
        assert_eq!(error.offset(), 40);
        assert!(error.detail().contains("fixed part"));
    }

    #[test]
    fn rejects_truncated_aux_block() {
        let mut data = event_payload(1, 0, &wide("FlushAsyncLoading"));
        data.truncate(data.len() - 6);
        let mut provider = CsvCaptureProvider::default();
        let error = provider
            .record_event(route(&csv_event("wide_string")), &data, 0, 0)
            .unwrap_err();
        assert_eq!(error.kind(), TraceErrorKind::MalformedData);
        assert!(error.detail().contains("aux payload"));

        let mut header_only = 1_u64.to_le_bytes().to_vec();
        header_only.extend_from_slice(&0_i32.to_le_bytes());
        header_only.extend_from_slice(&[1, 2]);
        let error = provider
            .record_event(route(&csv_event("wide_string")), &header_only, 0, 0)
            .unwrap_err();
        assert!(error.detail().contains("truncated aux header"));
    }

    #[test]
    fn wide_string_with_odd_length_or_lone_surrogate_stays_readable() {
        let mut odd = wide("Ok");
        odd.push(b'!');
        let mut surrogate = wide("A");
        surrogate.extend_from_slice(&0xd800_u16.to_le_bytes());
        let mut provider = CsvCaptureProvider::default();
        let wide_route = route(&csv_event("wide_string"));
        provider
            .record_event(wide_route, &event_payload(1, 0, &odd), 0, 0)
            .unwrap();
        provider
            .record_event(wide_route, &event_payload(2, 0, &surrogate), 0, 0)
            .unwrap();
        let csv = dashboard(provider);
        assert_eq!(csv.events.entries[0].text.as_deref(), Some("Ok"));
        assert_eq!(csv.events.entries[1].text.as_deref(), Some("A\u{fffd}"));
    }

    #[test]
    fn retention_stays_bounded() {
        let wide_route = route(&csv_event("wide_string"));
        let long = wide(&"x".repeat(MAX_STRING_BYTES));
        let mut provider = CsvCaptureProvider::default();
        let total = MAX_EVENT_ENTRIES + 100;
        for index in 0..total {
            let cycle = u64::try_from(index).unwrap();
            provider
                .record_event(wide_route, &event_payload(cycle, 0, &long), 0, 0)
                .unwrap();
        }
        let metadata_route = route(&metadata_event("wide_string"));
        for _ in 0..MAX_METADATA_ENTRIES + 10 {
            provider
                .record_event(metadata_route, &metadata_payload(&long, &wide("v")), 0, 0)
                .unwrap();
        }
        let begin_route = route(&begin_capture_event("wide_string"));
        let end_route = route(&end_capture_event());
        for index in 0..MAX_CAPTURES + 5 {
            let cycle = u64::try_from(index).unwrap();
            provider
                .record_event(begin_route, &begin_payload(cycle, &wide("f.csv")), 0, 0)
                .unwrap();
            provider
                .record_event(end_route, &cycle.to_le_bytes(), 0, 0)
                .unwrap();
        }

        let csv = dashboard(provider);
        assert_eq!(csv.events.count, u64::try_from(total).unwrap());
        assert!(csv.events.entries.len() <= MAX_EVENT_ENTRIES);
        assert!(retained_bytes(csv.events.retained_string_bytes) <= MAX_EVENT_STRING_BYTES);
        // Each oversized wide payload is cut to MAX_STRING_BYTES raw bytes.
        assert!(
            csv.events
                .entries
                .iter()
                .all(|entry| entry.text.as_ref().unwrap().len() == MAX_STRING_BYTES / 2)
        );
        assert_eq!(
            csv.events.truncated_strings,
            u64::try_from(csv.events.entries.len()).unwrap()
        );

        assert_eq!(
            csv.metadata.count,
            u64::try_from(MAX_METADATA_ENTRIES + 10).unwrap()
        );
        assert!(csv.metadata.entries.len() <= MAX_METADATA_ENTRIES);
        assert!(retained_bytes(csv.metadata.retained_string_bytes) <= MAX_METADATA_STRING_BYTES);

        assert_eq!(
            csv.captures.begin_count,
            u64::try_from(MAX_CAPTURES + 5).unwrap()
        );
        assert_eq!(csv.captures.end_count, csv.captures.begin_count);
        assert_eq!(csv.captures.unmatched_ends, 0);
        assert_eq!(csv.captures.entries.len(), MAX_CAPTURES);
    }

    #[test]
    fn resolves_only_capture_events() {
        assert!(CsvCaptureRoute::resolve(&declare("BeginExclusiveStat", Vec::new())).is_none());
        assert!(CsvCaptureRoute::resolve(&declare("BeginStat", Vec::new())).is_none());
    }
}
