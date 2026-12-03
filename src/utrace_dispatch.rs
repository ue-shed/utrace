//! Offline serial-ordered dispatch for Protocol 5+ normal events.
//!
//! Mirrors Unreal's `FProtocol5Stage::OnDataNormal` / `DispatchNormalEvents` /
//! `DetectSerialGaps` for complete files: parse per-thread, peel leading
//! `no_sync` events, then min-heap merge by serial.
//!
//! Unreal orders its heap by modular distance from one origin that stays fixed
//! for the whole merge (`FSerialDistancePredicate`). Offline, the merge spans
//! the complete capture, so every pending head is placed on one unwrapped
//! 64-bit [`SerialPosition`] axis instead: a head's position is the next
//! expected serial's position plus its forward 24-bit distance from that
//! serial. Positions taken at different times stay comparable and keep
//! increasing across any number of 24-bit wraps. The order is exact provided
//! each thread's first synced event lies within one serial epoch of the
//! capture origin and each later synced event lies within one epoch of the
//! dispatch position when its thread is re-queued, which Unreal's streaming
//! merge also assumes.
//!
//! Gap accounting measures the same axis: a gap is a run of serial positions
//! between two consecutively dispatched synced events that no event in the
//! capture carries. `missing_serial_count` is therefore the number of serials
//! the writer allocated inside the captured range that are absent from the
//! file.
//!
//! Gap classification:
//! - `sync_count >= 3`: gaps are reported as `genuine` (offline analogue of
//!   Unreal's three-sync settle).
//! - `sync_count < 3`: gaps are reported as `provisional`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::atomic::{AtomicU64, AtomicUsize};

use serde::Serialize;

use crate::Reader;
use crate::utrace::{EventTypeInfo, TraceError, TraceErrorKind, event_data_size};
use crate::utrace_framing::{
    NormalEventLayout, decode_known_scope_cycle, normal_event_layouts, parse_protocol5_normal_event,
};

const SERIAL_BITS: u32 = 24;
const SERIAL_MASK: u32 = (1 << SERIAL_BITS) - 1;
const SERIAL_RANGE: u32 = 1 << SERIAL_BITS;
const SERIAL_BITMAP_WORDS: usize = (SERIAL_RANGE / 64) as usize;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
pub struct TraceSerial(u32);

impl TraceSerial {
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub(crate) const fn from_raw(raw: u32) -> Self {
        Self(raw & SERIAL_MASK)
    }

    #[must_use]
    pub fn raw(self) -> u32 {
        self.0 & SERIAL_MASK
    }

    pub(crate) fn distance_from(self, origin: Self) -> u32 {
        self.raw().wrapping_sub(origin.raw()) & SERIAL_MASK
    }
}

/// A serial on an unwrapped axis anchored at the dispatch origin.
///
/// The low 24 bits always equal the raw serial, so positions are only built by
/// stepping forward from a known position.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct SerialPosition(u64);

impl SerialPosition {
    fn origin(serial: TraceSerial) -> Self {
        Self(u64::from(serial.raw()))
    }

    fn serial(self) -> TraceSerial {
        TraceSerial(u32::try_from(self.0 & u64::from(SERIAL_MASK)).unwrap())
    }

    fn successor(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// The first position at or after `self` whose raw serial is `serial`.
    fn forward_to(self, serial: TraceSerial) -> Self {
        Self(
            self.0
                .saturating_add(u64::from(serial.distance_from(self.serial()))),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SerialDispatchHint {
    pub(crate) origin: Option<TraceSerial>,
    pub(crate) synced_events: usize,
}

/// Incrementally prepares the only capture-wide fact required before serial
/// dispatch. Progressive sessions already frame every normal event, so keeping
/// this fixed 2 MiB bitmap avoids framing the complete capture again at finish.
///
/// The bitmap is atomic so threads framed in parallel can share it; the
/// exclusive `note` path uses plain loads and stores.
pub(crate) struct SerialDispatchPreparation {
    serial_bits: Vec<AtomicU64>,
    synced_events: AtomicUsize,
}

impl SerialDispatchPreparation {
    pub(crate) fn new() -> Self {
        Self {
            serial_bits: (0..SERIAL_BITMAP_WORDS)
                .map(|_| AtomicU64::new(0))
                .collect(),
            synced_events: AtomicUsize::new(0),
        }
    }

    pub(crate) fn note(&mut self, raw_serial: Option<u32>) {
        let Some(raw_serial) = raw_serial else {
            return;
        };
        let (word, bit) = serial_bit(raw_serial);
        *self.serial_bits[word].get_mut() |= bit;
        let synced_events = self.synced_events.get_mut();
        *synced_events = synced_events.saturating_add(1);
    }

    /// Mark a serial while other threads frame their streams concurrently.
    /// Callers count their synced events locally and report them once with
    /// [`Self::count_shared`], keeping the shared counter uncontended.
    #[cfg(feature = "utrace-parallel")]
    pub(crate) fn note_shared(&self, raw_serial: u32) {
        let (word, bit) = serial_bit(raw_serial);
        self.serial_bits[word].fetch_or(bit, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(feature = "utrace-parallel")]
    pub(crate) fn count_shared(&self, synced_events: usize) {
        self.synced_events
            .fetch_add(synced_events, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn finish(self) -> Result<SerialDispatchHint, TraceError> {
        let synced_events = self.synced_events.into_inner();
        ensure_single_serial_epoch(synced_events)?;
        let serial_bits = self
            .serial_bits
            .into_iter()
            .map(AtomicU64::into_inner)
            .collect::<Vec<_>>();
        Ok(SerialDispatchHint {
            origin: circular_run_start_bitmap(&serial_bits).map(TraceSerial),
            synced_events,
        })
    }
}

fn serial_bit(raw_serial: u32) -> (usize, u64) {
    let raw = usize::try_from(raw_serial & SERIAL_MASK).unwrap();
    (raw / 64, 1_u64 << (raw % 64))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SerialGapKind {
    Genuine,
    Provisional,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SerialGap {
    pub after_serial: u32,
    pub missing_count: u32,
    pub kind: SerialGapKind,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct SerialDispatchSummary {
    pub serial_ordered: bool,
    pub synced_event_count: u64,
    pub unsynced_event_count: u64,
    pub dispatched_event_count: u64,
    /// Runs of serials, inside the captured serial range, that no synced event
    /// in the file carries.
    pub gap_count: u64,
    /// Serials the writer allocated inside the captured range (first to last
    /// dispatched serial, unwrapped) that are absent from the file. A complete
    /// capture with contiguous serials reports zero.
    pub missing_serial_count: u64,
    pub sync_count: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<SerialGap>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DispatchedNormalEvent {
    pub thread_id: u16,
    pub uid: u16,
    pub data: Vec<u8>,
    pub scope_cycle: Option<u64>,
    pub serial: Option<TraceSerial>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ThreadEvent {
    uid: u16,
    data_start: u32,
    data_end: u32,
    scope_cycle: Option<u64>,
    /// `None` means well-known or `no_sync` (UE Ignored).
    serial: Option<TraceSerial>,
}

struct ThreadCursor<'a> {
    reader: Reader<'a>,
    stream: &'a [u8],
    scope_cycles: Vec<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DispatchedNormalEventView<'a> {
    pub thread_id: u16,
    pub uid: u16,
    pub data: &'a [u8],
    pub scope_cycle: Option<u64>,
    pub serial: Option<TraceSerial>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HeapEntry {
    position: SerialPosition,
    thread_index: usize,
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by unwrapped serial position. Every entry shares one axis,
        // whichever dispatch position it was queued at.
        other
            .position
            .cmp(&self.position)
            .then_with(|| other.thread_index.cmp(&self.thread_index))
    }
}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<'a> ThreadCursor<'a> {
    fn new(stream: &'a [u8]) -> Self {
        Self {
            reader: Reader::new(stream),
            stream,
            scope_cycles: Vec::new(),
        }
    }

    fn next_event(
        &mut self,
        layouts: &[Option<NormalEventLayout>],
    ) -> Result<Option<ThreadEvent>, TraceError> {
        while self.reader.remaining() > 0 {
            let parsed = parse_protocol5_normal_event(&mut self.reader, layouts)?;
            if parsed.uid == 3 {
                continue;
            }
            let data = &self.stream[parsed.data_start..parsed.data_end];
            match parsed.uid {
                6 | 8 => {
                    if let Some(cycle) = decode_known_scope_cycle(parsed.uid, data) {
                        self.scope_cycles.push(cycle);
                    }
                }
                7 | 9 => {
                    self.scope_cycles.pop();
                }
                _ => {}
            }
            let scope_cycle = (parsed.uid >= 16)
                .then(|| self.scope_cycles.last().copied())
                .flatten();
            let mut data_end = parsed.data_end;
            if parsed.has_aux {
                let mut aux_chain = 0_u32;
                loop {
                    aux_chain = aux_chain.saturating_add(1);
                    if aux_chain > 64_000 {
                        return Err(TraceError::new(
                            TraceErrorKind::ResourceLimit,
                            self.reader.tell(),
                            "Events.Aux",
                            "aux event chain exceeded 64000 events",
                        ));
                    }
                    let aux = parse_protocol5_normal_event(&mut self.reader, layouts)?;
                    data_end = aux.total_end;
                    match aux.uid {
                        1 => {}
                        3 => break,
                        uid => {
                            return Err(TraceError::new(
                                TraceErrorKind::MalformedData,
                                u64::try_from(aux.offset).unwrap_or(u64::MAX),
                                "Events.Aux",
                                format!("expected AuxData/AuxDataTerminal, got uid {uid}"),
                            ));
                        }
                    }
                }
            }
            return Ok(Some(ThreadEvent {
                uid: parsed.uid,
                data_start: u32::try_from(parsed.data_start).map_err(|_| {
                    TraceError::new(
                        TraceErrorKind::ResourceLimit,
                        u64::try_from(parsed.data_start).unwrap_or(u64::MAX),
                        "Events.Data",
                        "normal event data offset exceeds u32",
                    )
                })?,
                data_end: u32::try_from(data_end).map_err(|_| {
                    TraceError::new(
                        TraceErrorKind::ResourceLimit,
                        u64::try_from(data_end).unwrap_or(u64::MAX),
                        "Events.Data",
                        "normal event data end exceeds u32",
                    )
                })?,
                scope_cycle,
                serial: parsed.serial.map(TraceSerial),
            }));
        }
        Ok(None)
    }
}

/// Visit one normal stream in its physical order.
///
/// Protocol 5 appends events to a thread-local stream. Consumers whose state is
/// entirely thread-local can therefore process different streams in parallel
/// while retaining the exact event order within each stream.
pub(crate) fn visit_normal_thread_events<'a>(
    thread_id: u16,
    stream: &'a [u8],
    registry: &BTreeMap<u16, &EventTypeInfo>,
    mut visit: impl FnMut(DispatchedNormalEventView<'a>) -> Result<(), TraceError>,
) -> Result<(), TraceError> {
    let layouts = normal_event_layouts(registry);
    let mut cursor = ThreadCursor::new(stream);
    while let Some(event) = cursor.next_event(&layouts)? {
        let data_start = usize::try_from(event.data_start).unwrap();
        let data_end = usize::try_from(event.data_end).unwrap();
        let data = stream.get(data_start..data_end).ok_or_else(|| {
            TraceError::new(
                TraceErrorKind::MalformedData,
                u64::from(event.data_start),
                "Events.Data",
                "normal event descriptor points outside its thread stream",
            )
        })?;
        visit(DispatchedNormalEventView {
            thread_id,
            uid: event.uid,
            data,
            scope_cycle: event.scope_cycle,
            serial: event.serial,
        })?;
    }
    Ok(())
}

/// Dispatch normal events from all threads in global serial order.
pub fn dispatch_normal_events(
    streams: &BTreeMap<u16, Vec<u8>>,
    registry: &BTreeMap<u16, &EventTypeInfo>,
    sync_count: u64,
) -> Result<(Vec<DispatchedNormalEvent>, SerialDispatchSummary), TraceError> {
    let mut out = Vec::new();
    let summary = dispatch_normal_events_with(streams, registry, sync_count, |event| {
        let event_info = registry.get(&event.uid).copied();
        out.push(DispatchedNormalEvent {
            thread_id: event.thread_id,
            uid: event.uid,
            data: owned_event_data(event.data, event_info),
            scope_cycle: event.scope_cycle,
            serial: event.serial,
        });
        Ok(())
    })?;
    Ok((out, summary))
}

pub(crate) fn dispatch_normal_events_with<'a, S: AsRef<[u8]>>(
    streams: &'a BTreeMap<u16, S>,
    registry: &BTreeMap<u16, &EventTypeInfo>,
    sync_count: u64,
    visit: impl FnMut(DispatchedNormalEventView<'a>) -> Result<(), TraceError>,
) -> Result<SerialDispatchSummary, TraceError> {
    dispatch_normal_events_with_hint(streams, registry, sync_count, None, visit)
}

pub(crate) fn dispatch_normal_events_with_hint<'a, S: AsRef<[u8]>>(
    streams: &'a BTreeMap<u16, S>,
    registry: &BTreeMap<u16, &EventTypeInfo>,
    sync_count: u64,
    preparation: Option<SerialDispatchHint>,
    mut visit: impl FnMut(DispatchedNormalEventView<'a>) -> Result<(), TraceError>,
) -> Result<SerialDispatchSummary, TraceError> {
    let layouts = normal_event_layouts(registry);
    let origin = match preparation {
        Some(preparation) => {
            ensure_single_serial_epoch(preparation.synced_events)?;
            preparation.origin
        }
        None => serial_origin_from_streams(streams, &layouts)?,
    };
    let mut thread_ids = Vec::new();
    let mut cursors = Vec::new();
    for (thread_id, stream) in streams {
        if *thread_id <= 1 {
            continue;
        }
        thread_ids.push(*thread_id);
        cursors.push(ThreadCursor::new(stream.as_ref()));
    }
    let mut pending = cursors
        .iter_mut()
        .map(|cursor| cursor.next_event(&layouts))
        .collect::<Result<Vec<_>, _>>()?;
    let mut summary = SerialDispatchSummary {
        serial_ordered: true,
        sync_count,
        ..SerialDispatchSummary::default()
    };

    // Peel leading unsynchronized events from every thread.
    for thread_index in 0..cursors.len() {
        while pending[thread_index].is_some_and(|event| event.serial.is_none()) {
            let event = pending[thread_index]
                .take()
                .expect("pending event was checked");
            visit_taken(
                cursors[thread_index].stream,
                &mut visit,
                &mut summary,
                thread_ids[thread_index],
                event,
            )?;
            pending[thread_index] = cursors[thread_index].next_event(&layouts)?;
        }
    }

    // After peeling, every remaining head is synced; with no origin there are
    // no synced events and nothing remains.
    let Some(origin) = origin else {
        return Ok(summary);
    };
    let mut next = SerialPosition::origin(origin);
    let mut heap = BinaryHeap::new();
    for (thread_index, event) in pending.iter().enumerate() {
        if let Some(serial) = event.and_then(|event| event.serial) {
            heap.push(HeapEntry {
                position: next.forward_to(serial),
                thread_index,
            });
        }
    }

    let gap_kind = if sync_count >= 3 {
        SerialGapKind::Genuine
    } else {
        SerialGapKind::Provisional
    };
    let mut last_dispatched = None;

    while let Some(top) = heap.pop() {
        // `top` holds the smallest pending serial. Per-thread serials only
        // increase, so every serial between `next` and it is absent from the
        // capture; gap accounting records that hole.
        let thread_index = top.thread_index;
        let mut position = top.position;
        loop {
            let event = pending[thread_index]
                .take()
                .expect("queued threads and run continuations hold a pending event");
            if event.serial.is_some() {
                record_gap(&mut summary, last_dispatched, position, gap_kind);
                last_dispatched = Some(last_dispatched.map_or(position, |last| position.max(last)));
                next = next.max(position.successor());
            }
            visit_taken(
                cursors[thread_index].stream,
                &mut visit,
                &mut summary,
                thread_ids[thread_index],
                event,
            )?;
            pending[thread_index] = cursors[thread_index].next_event(&layouts)?;
            let Some(event) = pending[thread_index] else {
                break;
            };
            // Unsynchronized events continue their thread's run; a synced
            // event continues it only when it carries exactly the next serial.
            let Some(serial) = event.serial else {
                continue;
            };
            position = next.forward_to(serial);
            if position != next {
                heap.push(HeapEntry {
                    position,
                    thread_index,
                });
                break;
            }
        }
    }
    Ok(summary)
}

fn ensure_single_serial_epoch(synced_events: usize) -> Result<(), TraceError> {
    if synced_events >= usize::try_from(SERIAL_RANGE).unwrap() {
        return Err(TraceError::new(
            TraceErrorKind::UnsupportedFormat,
            0,
            "Events.Serial",
            "offline dispatch cannot disambiguate a complete 24-bit serial epoch",
        ));
    }
    Ok(())
}

fn visit_taken<'a>(
    stream: &'a [u8],
    visit: &mut impl FnMut(DispatchedNormalEventView<'a>) -> Result<(), TraceError>,
    summary: &mut SerialDispatchSummary,
    thread_id: u16,
    event: ThreadEvent,
) -> Result<(), TraceError> {
    if event.serial.is_some() {
        summary.synced_event_count += 1;
    } else {
        summary.unsynced_event_count += 1;
    }
    summary.dispatched_event_count = summary.dispatched_event_count.saturating_add(1);
    let data_start = usize::try_from(event.data_start).unwrap();
    let data_end = usize::try_from(event.data_end).unwrap();
    let data = stream.get(data_start..data_end).ok_or_else(|| {
        TraceError::new(
            TraceErrorKind::MalformedData,
            u64::from(event.data_start),
            "Events.Data",
            "normal event descriptor points outside its thread stream",
        )
    })?;
    visit(DispatchedNormalEventView {
        thread_id,
        uid: event.uid,
        data,
        scope_cycle: event.scope_cycle,
        serial: event.serial,
    })
}

fn owned_event_data(data: &[u8], event: Option<&EventTypeInfo>) -> Vec<u8> {
    let mut owned = data.to_vec();
    let Some(event) = event else {
        return owned;
    };
    let mut cursor = event_data_size(event);
    while cursor < owned.len() {
        match owned[cursor] {
            2 => owned[cursor] = 1,
            6 => {
                owned[cursor] = 3;
                break;
            }
            1 => {}
            3 => break,
            _ => break,
        }
        if owned.len().saturating_sub(cursor) < 4 {
            break;
        }
        let pack = u32::from_le_bytes(owned[cursor..cursor + 4].try_into().unwrap());
        let size = usize::try_from(pack >> 13).unwrap();
        let Some(next) = cursor
            .checked_add(4)
            .and_then(|start| start.checked_add(size))
        else {
            break;
        };
        cursor = next;
    }
    owned
}

/// Find the serial origin without retaining one descriptor per event.
///
/// Protocol 5 serials occupy a fixed 24-bit domain, so a 2 MiB bitmap is both
/// bounded and substantially smaller than buffering millions of serials. The
/// dispatch pass then reparses each thread while holding only one pending event
/// per thread.
fn serial_origin_from_streams<S: AsRef<[u8]>>(
    streams: &BTreeMap<u16, S>,
    layouts: &[Option<NormalEventLayout>],
) -> Result<Option<TraceSerial>, TraceError> {
    let word_count = usize::try_from(SERIAL_RANGE / 64).unwrap();
    let mut serial_bits = vec![0_u64; word_count];
    let mut synced_events = 0_usize;

    for (thread_id, stream) in streams {
        if *thread_id <= 1 {
            continue;
        }
        let mut cursor = ThreadCursor::new(stream.as_ref());
        while let Some(event) = cursor.next_event(layouts)? {
            let Some(serial) = event.serial else {
                continue;
            };
            synced_events = synced_events.checked_add(1).ok_or_else(|| {
                TraceError::new(
                    TraceErrorKind::ResourceLimit,
                    0,
                    "Events.Serial",
                    "normal event count exceeds addressable memory",
                )
            })?;
            let raw = usize::try_from(serial.raw()).unwrap();
            serial_bits[raw / 64] |= 1_u64 << (raw % 64);
        }
    }

    ensure_single_serial_epoch(synced_events)?;
    Ok(circular_run_start_bitmap(&serial_bits).map(TraceSerial))
}

fn circular_run_start_bitmap(words: &[u64]) -> Option<u32> {
    let mut first = None;
    let mut previous = None;
    let mut best_gap = 0_u32;
    let mut best_next = None;

    for (word_index, encoded_word) in words.iter().copied().enumerate() {
        let mut word = encoded_word;
        while word != 0 {
            let bit_index = word.trailing_zeros();
            let value = u32::try_from(word_index)
                .unwrap()
                .saturating_mul(64)
                .saturating_add(bit_index);
            first.get_or_insert(value);
            best_next.get_or_insert(value);
            if let Some(left) = previous {
                let gap = value.wrapping_sub(left) & SERIAL_MASK;
                if gap > best_gap {
                    best_gap = gap;
                    best_next = Some(value);
                }
            }
            previous = Some(value);
            word &= word - 1;
        }
    }

    let first = first?;
    let last = previous.unwrap_or(first);
    let wrap_gap = first.wrapping_add(SERIAL_RANGE).wrapping_sub(last) & SERIAL_MASK;
    if wrap_gap > best_gap {
        Some(first)
    } else {
        best_next
    }
}

#[cfg(test)]
fn circular_run_start(values: &[u32]) -> Option<u32> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.len() == 1 {
        return Some(sorted[0]);
    }

    let mut best_gap = 0_u32;
    let mut best_next = sorted[0];
    for window in sorted.windows(2) {
        let gap = window[1].wrapping_sub(window[0]) & SERIAL_MASK;
        if gap > best_gap {
            best_gap = gap;
            best_next = window[1];
        }
    }
    // Wrap edge: last -> first.
    let wrap_gap = sorted[0]
        .wrapping_add(SERIAL_RANGE)
        .wrapping_sub(sorted[sorted.len() - 1])
        & SERIAL_MASK;
    if wrap_gap > best_gap {
        best_next = sorted[0];
    }
    Some(best_next)
}

fn record_gap(
    summary: &mut SerialDispatchSummary,
    last: Option<SerialPosition>,
    position: SerialPosition,
    kind: SerialGapKind,
) {
    let Some(last) = last else {
        return;
    };
    // A position at or behind the last dispatched one is a duplicated serial,
    // not a hole.
    let missing = position.0.saturating_sub(last.0).saturating_sub(1);
    if missing == 0 {
        return;
    }
    summary.gap_count = summary.gap_count.saturating_add(1);
    summary.missing_serial_count = summary.missing_serial_count.saturating_add(missing);
    if summary.gaps.len() < 64 {
        summary.gaps.push(SerialGap {
            after_serial: last.successor().serial().raw(),
            missing_count: u32::try_from(missing).unwrap_or(u32::MAX),
            kind,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utrace::EventFlags;

    fn synced_event(uid: u16, name: &str) -> EventTypeInfo {
        EventTypeInfo {
            uid,
            logger: "Test".to_owned(),
            event: name.to_owned(),
            flags: EventFlags {
                important: false,
                maybe_has_aux: false,
                no_sync: false,
                definition: false,
            },
            fields: vec![crate::utrace::FieldInfo {
                name: "Value".to_owned(),
                offset: 0,
                size: 1,
                family: crate::utrace::FieldFamily::Regular,
                type_name: "uint8".to_owned(),
                ref_uid: None,
            }],
        }
    }

    fn no_sync_event(uid: u16, name: &str) -> EventTypeInfo {
        let mut event = synced_event(uid, name);
        event.flags.no_sync = true;
        event
    }

    fn synced_event_with_aux(uid: u16, name: &str) -> EventTypeInfo {
        let mut event = synced_event(uid, name);
        event.flags.maybe_has_aux = true;
        event
    }

    fn encode_uid(uid: u16) -> Vec<u8> {
        let shifted = uid << 1;
        if shifted < 128 {
            vec![shifted as u8]
        } else {
            vec![(shifted as u8) | 1, (shifted >> 8) as u8]
        }
    }

    fn push_synced(stream: &mut Vec<u8>, uid: u16, serial: u32, payload: u8) {
        stream.extend(encode_uid(uid));
        stream.push((serial & 0xff) as u8);
        stream.push(((serial >> 8) & 0xff) as u8);
        stream.push(((serial >> 16) & 0xff) as u8);
        stream.push(payload);
    }

    fn push_unsynced(stream: &mut Vec<u8>, uid: u16, payload: u8) {
        stream.extend(encode_uid(uid));
        stream.push(payload);
    }

    fn push_synced_with_aux(
        stream: &mut Vec<u8>,
        uid: u16,
        serial: u32,
        payload: u8,
        aux_payload: &[u8],
    ) {
        push_synced(stream, uid, serial, payload);
        let pack = (u32::try_from(aux_payload.len()).unwrap() << 13) | 2;
        stream.extend_from_slice(&pack.to_le_bytes());
        stream.extend_from_slice(aux_payload);
        stream.extend(encode_uid(3));
    }

    #[test]
    fn dispatches_cross_thread_events_by_serial_not_thread_id() {
        let events = [
            synced_event(16, "A"),
            synced_event(17, "B"),
            synced_event(18, "C"),
        ];
        let registry = events
            .iter()
            .map(|event| (event.uid, event))
            .collect::<BTreeMap<_, _>>();

        let mut stream_5 = Vec::new();
        push_synced(&mut stream_5, 17, 2, 0x22);
        let mut stream_10 = Vec::new();
        push_synced(&mut stream_10, 16, 1, 0x11);
        push_synced(&mut stream_10, 18, 3, 0x33);

        let streams = [(5_u16, stream_5), (10_u16, stream_10)]
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        let (dispatched, summary) = dispatch_normal_events(&streams, &registry, 3).unwrap();
        assert_eq!(
            dispatched
                .iter()
                .map(|event| (
                    event.serial.map(TraceSerial::raw),
                    event.thread_id,
                    event.data[0]
                ))
                .collect::<Vec<_>>(),
            vec![(Some(1), 10, 0x11), (Some(2), 5, 0x22), (Some(3), 10, 0x33),]
        );
        assert!(summary.serial_ordered);
        assert_eq!(summary.gap_count, 0);
        assert_eq!(summary.synced_event_count, 3);
    }

    #[test]
    fn prepared_serial_origin_matches_offline_origin_scan() {
        let events = [
            synced_event(16, "A"),
            synced_event_with_aux(17, "B"),
            no_sync_event(18, "C"),
        ];
        let registry = events
            .iter()
            .map(|event| (event.uid, event))
            .collect::<BTreeMap<_, _>>();
        let mut stream_5 = Vec::new();
        push_synced_with_aux(&mut stream_5, 17, SERIAL_MASK, 0x22, &[0xaa, 0xbb]);
        push_synced(&mut stream_5, 16, 2, 0x44);
        let mut stream_10 = Vec::new();
        push_synced(&mut stream_10, 16, SERIAL_MASK - 1, 0x11);
        push_unsynced(&mut stream_10, 18, 0x33);
        push_synced(&mut stream_10, 16, 0, 0x55);
        let streams = [(5_u16, stream_5), (10_u16, stream_10)]
            .into_iter()
            .collect::<BTreeMap<_, _>>();

        let mut preparation = SerialDispatchPreparation::new();
        preparation.note(Some(SERIAL_MASK));
        preparation.note(Some(2));
        preparation.note(Some(SERIAL_MASK - 1));
        preparation.note(None);
        preparation.note(Some(0));
        let hint = preparation.finish().unwrap();
        let mut prepared = Vec::new();
        let prepared_summary =
            dispatch_normal_events_with_hint(&streams, &registry, 3, Some(hint), |event| {
                prepared.push((
                    event.thread_id,
                    event.uid,
                    event.serial.map(TraceSerial::raw),
                    event.data.to_vec(),
                ));
                Ok(())
            })
            .unwrap();
        let mut offline = Vec::new();
        let offline_summary = dispatch_normal_events_with(&streams, &registry, 3, |event| {
            offline.push((
                event.thread_id,
                event.uid,
                event.serial.map(TraceSerial::raw),
                event.data.to_vec(),
            ));
            Ok(())
        })
        .unwrap();

        assert_eq!(prepared, offline);
        assert_eq!(prepared_summary, offline_summary);
    }

    #[cfg(feature = "utrace-parallel")]
    #[test]
    fn shared_serial_preparation_matches_exclusive_notes() {
        let serials = [SERIAL_MASK - 1, SERIAL_MASK, 0, 1, 5, 0x40_0000];
        let mut exclusive = SerialDispatchPreparation::new();
        for serial in serials {
            exclusive.note(Some(serial));
        }
        exclusive.note(None);
        let shared = SerialDispatchPreparation::new();
        std::thread::scope(|scope| {
            for chunk in serials.chunks(2) {
                let shared = &shared;
                scope.spawn(move || {
                    for serial in chunk {
                        shared.note_shared(*serial);
                    }
                    shared.count_shared(chunk.len());
                });
            }
        });
        assert_eq!(shared.finish().unwrap(), exclusive.finish().unwrap());
    }

    #[test]
    fn borrowed_dispatch_exposes_normal_aux_without_copying() {
        let events = [synced_event_with_aux(16, "WithAux")];
        let registry = events
            .iter()
            .map(|event| (event.uid, event))
            .collect::<BTreeMap<_, _>>();
        let mut stream = Vec::new();
        push_synced_with_aux(&mut stream, 16, 1, 0xaa, &[0x11, 0x22, 0x33]);
        let streams = [(5_u16, stream)].into_iter().collect::<BTreeMap<_, _>>();

        let mut borrowed = Vec::new();
        let mut borrowed_range = None;
        dispatch_normal_events_with(&streams, &registry, 3, |event| {
            borrowed_range = Some((event.data.as_ptr() as usize, event.data.len()));
            borrowed.push(event.data.to_vec());
            Ok(())
        })
        .unwrap();
        let stream = &streams[&5];
        let stream_start = stream.as_ptr() as usize;
        let stream_end = stream_start + stream.len();
        let (borrowed_start, borrowed_len) = borrowed_range.unwrap();
        assert!(borrowed_start >= stream_start);
        assert!(borrowed_start + borrowed_len <= stream_end);
        assert_eq!(borrowed[0][0], 0xaa);
        assert_eq!(borrowed[0][1], 2, "normal-stream AuxData uid stays encoded");
        assert_eq!(*borrowed[0].last().unwrap(), 6);
        let aux = crate::utrace::parse_protocol5_aux(&borrowed[0], 1, 0).unwrap();
        assert_eq!(aux.get(&0).unwrap(), &[0x11, 0x22, 0x33]);

        let (owned, _) = dispatch_normal_events(&streams, &registry, 3).unwrap();
        assert_eq!(owned[0].data[1], 1, "public owned output stays canonical");
        assert_eq!(*owned[0].data.last().unwrap(), 3);
    }

    #[test]
    fn dispatches_across_24bit_serial_wrap() {
        let events = [
            synced_event(16, "A"),
            synced_event(17, "B"),
            synced_event(18, "C"),
        ];
        let registry = events
            .iter()
            .map(|event| (event.uid, event))
            .collect::<BTreeMap<_, _>>();

        // Heads 0xfffffe and 0: wrap-aware origin must be 0xfffffe, not 0.
        let mut stream_a = Vec::new();
        push_synced(&mut stream_a, 16, 0xfffffe, 0xfe);
        push_synced(&mut stream_a, 17, 0xffffff, 0xff);
        let mut stream_b = Vec::new();
        push_synced(&mut stream_b, 18, 0, 0x00);

        let streams = [(5_u16, stream_a), (9_u16, stream_b)]
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        let (dispatched, summary) = dispatch_normal_events(&streams, &registry, 3).unwrap();
        assert_eq!(
            dispatched
                .iter()
                .map(|event| event.serial.map(TraceSerial::raw))
                .collect::<Vec<_>>(),
            vec![Some(0xfffffe), Some(0xffffff), Some(0)]
        );
        assert_eq!(summary.gap_count, 0);
    }

    #[test]
    fn reports_wrap_edge_gap_and_provisional_without_three_syncs() {
        let events = [synced_event(16, "A"), synced_event(17, "B")];
        let registry = events
            .iter()
            .map(|event| (event.uid, event))
            .collect::<BTreeMap<_, _>>();
        let mut stream = Vec::new();
        push_synced(&mut stream, 16, 0xffffff, 1);
        push_synced(&mut stream, 17, 1, 2); // missing serial 0 across wrap
        let streams = [(5_u16, stream)].into_iter().collect::<BTreeMap<_, _>>();

        let (_, provisional) = dispatch_normal_events(&streams, &registry, 1).unwrap();
        assert_eq!(provisional.gap_count, 1);
        assert_eq!(provisional.gaps[0].after_serial, 0);
        assert_eq!(provisional.gaps[0].missing_count, 1);
        assert_eq!(provisional.gaps[0].kind, SerialGapKind::Provisional);

        let (_, genuine) = dispatch_normal_events(&streams, &registry, 3).unwrap();
        assert_eq!(genuine.gaps[0].kind, SerialGapKind::Genuine);
    }

    #[test]
    fn reports_genuine_serial_gap_when_serial_missing() {
        let events = [synced_event(16, "A"), synced_event(17, "B")];
        let registry = events
            .iter()
            .map(|event| (event.uid, event))
            .collect::<BTreeMap<_, _>>();
        let mut stream = Vec::new();
        push_synced(&mut stream, 16, 10, 1);
        push_synced(&mut stream, 17, 12, 2);
        let streams = [(5_u16, stream)].into_iter().collect::<BTreeMap<_, _>>();
        let (dispatched, summary) = dispatch_normal_events(&streams, &registry, 3).unwrap();
        assert_eq!(dispatched.len(), 2);
        assert_eq!(summary.gap_count, 1);
        assert_eq!(summary.gaps[0].after_serial, 11);
        assert_eq!(summary.gaps[0].missing_count, 1);
        assert_eq!(summary.missing_serial_count, 1);
        assert_eq!(summary.gaps[0].kind, SerialGapKind::Genuine);
    }

    #[test]
    fn peels_leading_no_sync_events_before_serial_merge() {
        let events = [no_sync_event(16, "Meta"), synced_event(17, "Synced")];
        let registry = events
            .iter()
            .map(|event| (event.uid, event))
            .collect::<BTreeMap<_, _>>();
        let mut stream_a = Vec::new();
        push_unsynced(&mut stream_a, 16, 0xaa);
        push_synced(&mut stream_a, 17, 1, 0x01);
        let mut stream_b = Vec::new();
        push_synced(&mut stream_b, 17, 0, 0x00);
        let streams = [(8_u16, stream_a), (9_u16, stream_b)]
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        let (dispatched, summary) = dispatch_normal_events(&streams, &registry, 1).unwrap();
        assert_eq!(dispatched[0].serial, None);
        assert_eq!(dispatched[0].data[0], 0xaa);
        assert_eq!(
            dispatched[1..]
                .iter()
                .map(|event| event.serial.map(TraceSerial::raw))
                .collect::<Vec<_>>(),
            vec![Some(0), Some(1)]
        );
        assert_eq!(summary.unsynced_event_count, 1);
        assert_eq!(summary.synced_event_count, 2);
    }

    #[test]
    fn circular_run_start_prefers_post_wrap_cluster() {
        assert_eq!(circular_run_start(&[0, 0xfffffe]), Some(0xfffffe));
        assert_eq!(circular_run_start(&[1, 2, 3]), Some(1));
        assert_eq!(circular_run_start(&[0xffffff, 0, 1]), Some(0xffffff));
        assert_eq!(
            circular_run_start(&[0, 0x200000, 0x400000, 0x600000, 0x800000, 0x900000]),
            Some(0)
        );
    }

    #[test]
    fn bitmap_origin_matches_sorted_reference() {
        let values = [0, 1, 17, 63, 64, 0x200000, 0x900000, 0xfffffe, 0xffffff];
        let mut words = vec![0_u64; usize::try_from(SERIAL_RANGE / 64).unwrap()];
        for value in values {
            let index = usize::try_from(value).unwrap();
            words[index / 64] |= 1_u64 << (index % 64);
        }
        assert_eq!(
            circular_run_start_bitmap(&words),
            circular_run_start(&values)
        );
    }

    #[test]
    fn streaming_gap_summary_counts_beyond_retained_samples() {
        let events = [synced_event(16, "A")];
        let registry = events
            .iter()
            .map(|event| (event.uid, event))
            .collect::<BTreeMap<_, _>>();
        let mut stream = Vec::new();
        for serial in (0..140).step_by(2) {
            push_synced(&mut stream, 16, serial, 1);
        }
        let streams = [(5_u16, stream)].into_iter().collect::<BTreeMap<_, _>>();

        let (_, summary) = dispatch_normal_events(&streams, &registry, 3).unwrap();
        assert_eq!(summary.gap_count, 69);
        assert_eq!(summary.missing_serial_count, 69);
        assert_eq!(summary.gaps.len(), 64);
    }

    #[test]
    fn gap_detection_does_not_close_a_non_wrapping_capture_into_a_ring() {
        let events = [synced_event(16, "A")];
        let registry = events
            .iter()
            .map(|event| (event.uid, event))
            .collect::<BTreeMap<_, _>>();
        let mut stream = Vec::new();
        for serial in [5, 6, 7] {
            push_synced(&mut stream, 16, serial, 1);
        }
        let streams = [(5_u16, stream)].into_iter().collect::<BTreeMap<_, _>>();
        let (_, summary) = dispatch_normal_events(&streams, &registry, 3).unwrap();
        assert_eq!(summary.gap_count, 0, "7 -> 5 is the ring edge, not a hole");
        assert_eq!(summary.missing_serial_count, 0);
    }

    /// Dispatch `threads` (thread id, serials in stream order) and return the
    /// dispatched (serial, thread id) sequence with the summary.
    fn dispatch_serials(
        threads: &[(u16, Vec<u32>)],
        sync_count: u64,
    ) -> (Vec<(u32, u16)>, SerialDispatchSummary) {
        let events = [synced_event(16, "A")];
        let registry = events
            .iter()
            .map(|event| (event.uid, event))
            .collect::<BTreeMap<_, _>>();
        let streams = threads
            .iter()
            .map(|(thread_id, serials)| {
                let mut stream = Vec::new();
                for serial in serials {
                    push_synced(&mut stream, 16, *serial, 0);
                }
                (*thread_id, stream)
            })
            .collect::<BTreeMap<_, _>>();
        let mut order = Vec::new();
        let summary = dispatch_normal_events_with(&streams, &registry, sync_count, |event| {
            order.push((event.serial.unwrap().raw(), event.thread_id));
            Ok(())
        })
        .unwrap();
        (order, summary)
    }

    #[test]
    fn requeued_thread_is_ordered_against_a_thread_already_waiting() {
        // Thread 5 waits on serial 5 while thread 6 runs 1..=4. Measuring the
        // requeued head (6) from the advanced dispatch position instead of the
        // shared origin would put it ahead of 5 and report a phantom gap.
        let (order, summary) = dispatch_serials(&[(5, vec![0, 5]), (6, vec![1, 2, 3, 4, 6])], 1);
        assert_eq!(
            order.iter().map(|(serial, _)| *serial).collect::<Vec<_>>(),
            (0..=6).collect::<Vec<_>>()
        );
        assert_eq!(order[5], (5, 5));
        assert_eq!(summary.gap_count, 0);
        assert_eq!(summary.missing_serial_count, 0);
        assert!(summary.gaps.is_empty(), "no provisional gaps either");
    }

    #[test]
    fn interleaved_threads_dispatch_in_serial_order_across_a_wrap() {
        let start = SERIAL_MASK - 40;
        let serials = (0..96_u32)
            .map(|step| start.wrapping_add(step) & SERIAL_MASK)
            .collect::<Vec<_>>();
        // Deal serials to four threads in an irregular, deterministic pattern
        // so every thread is requeued while others advance.
        let mut threads = [2_u16, 3, 7, 11].map(|thread_id| (thread_id, Vec::new()));
        let mut state = 0x2545_f491_u32;
        for serial in &serials {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            threads[usize::try_from(state % 4).unwrap()].1.push(*serial);
        }
        assert!(threads.iter().all(|(_, serials)| !serials.is_empty()));
        let (order, summary) = dispatch_serials(&threads, 3);
        assert_eq!(
            order.iter().map(|(serial, _)| *serial).collect::<Vec<_>>(),
            serials
        );
        assert_eq!(summary.gap_count, 0);
        assert_eq!(summary.missing_serial_count, 0);
    }

    #[test]
    fn serial_order_and_gaps_hold_across_several_wraps() {
        // Positions span four 24-bit epochs with gaps. Raw serials leave
        // (0xd20010, 0x10) empty in every epoch, the largest hole, so the
        // origin is 0x10.
        let positions = (0..4_u64)
            .flat_map(|epoch| (0..16_u64).map(move |step| (epoch << 24) + 0x10 + step * 0xe_0000))
            .collect::<Vec<_>>();
        let mut threads = [(2_u16, Vec::new()), (3, Vec::new()), (4, Vec::new())];
        for (index, position) in positions.iter().enumerate() {
            let serial = u32::try_from(position & u64::from(SERIAL_MASK)).unwrap();
            threads[(index * 7 / 3) % 3].1.push(serial);
        }
        let (order, summary) = dispatch_serials(&threads, 3);
        assert_eq!(
            order.iter().map(|(serial, _)| *serial).collect::<Vec<_>>(),
            positions
                .iter()
                .map(|position| u32::try_from(position & u64::from(SERIAL_MASK)).unwrap())
                .collect::<Vec<_>>()
        );
        let span = positions.last().unwrap() - positions[0] + 1;
        assert_eq!(
            summary.gap_count,
            u64::try_from(positions.len() - 1).unwrap()
        );
        assert_eq!(
            summary.missing_serial_count,
            span - u64::try_from(positions.len()).unwrap()
        );
    }

    #[test]
    fn gap_accounting_counts_only_serials_absent_from_every_thread() {
        let (order, summary) = dispatch_serials(&[(5, vec![10, 14]), (6, vec![11, 15, 20])], 3);
        assert_eq!(
            order.iter().map(|(serial, _)| *serial).collect::<Vec<_>>(),
            vec![10, 11, 14, 15, 20]
        );
        assert_eq!(summary.gap_count, 2);
        assert_eq!(summary.missing_serial_count, 6);
        assert_eq!(
            summary.gaps,
            vec![
                SerialGap {
                    after_serial: 12,
                    missing_count: 2,
                    kind: SerialGapKind::Genuine,
                },
                SerialGap {
                    after_serial: 16,
                    missing_count: 4,
                    kind: SerialGapKind::Genuine,
                },
            ]
        );
    }

    #[test]
    fn duplicated_serial_is_dispatched_once_without_a_gap() {
        let (order, summary) = dispatch_serials(&[(5, vec![1, 2, 3]), (6, vec![2, 4])], 3);
        assert_eq!(order.len(), 5);
        assert_eq!(
            order.iter().map(|(serial, _)| *serial).collect::<Vec<_>>(),
            vec![1, 2, 3, 2, 4],
            "the late duplicate is dispatched once, in its thread's order"
        );
        assert_eq!(summary.synced_event_count, 5);
    }

    #[test]
    fn rejects_an_ambiguous_complete_serial_epoch() {
        ensure_single_serial_epoch(usize::try_from(SERIAL_RANGE - 1).unwrap()).unwrap();
        let error = ensure_single_serial_epoch(usize::try_from(SERIAL_RANGE).unwrap())
            .expect_err("a second serial epoch is ambiguous in an offline merge");
        assert_eq!(error.kind(), TraceErrorKind::UnsupportedFormat);
        assert_eq!(error.path(), "Events.Serial");
    }
}
